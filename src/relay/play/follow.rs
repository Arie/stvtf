//! Playing frames to the clients in the game: as they are when a game client can follow them,
//! else with their entities written anew, or a full update instead.

use std::collections::HashMap;
use std::time::Instant;

use super::Want;
use super::cursor::{for_watchers, with_entities, without_cues, without_entities};
use super::player::Player;
use crate::decode::{Decoder, Entities, Lifecycle};
use crate::net::bits::BitBuf;
use crate::relay::hub::{Hub, Part, Played};

impl Player<'_> {
    /// Plays the next frame to the clients (without the demo's camera cues when the room has its
    /// own camera). One they cannot follow as it is (see [`follows`]) is passed over, and they
    /// get a full update of their own instead.
    pub(super) fn play_frame(&mut self, want: &Want) {
        self.shoot(want);
        let keyed = self.relay.hub().frames_built_on();
        let Some(c) = &mut self.cur else { return };
        c.dec.scene_mut().hold_frames(keyed);
        let base = c.next_frame().and_then(|d| c.dec.entities(d));
        // With baselines of its own every frame is written anew, from what each client acked.
        let floor = if c.dec.scene().own_baselines() { None } else { self.position.floor };
        if !follows(floor, base) {
            tracing::debug!(
                "a frame the clients cannot follow, from {base:?}, they have from {:?}: a full update instead",
                self.position.floor
            );
            // Only its string table changes reach them; its sounds, events and temp entities do
            // not.
            let decoded = c.decode();
            let mut hub = self.relay.hub();
            if let Some((bits, life)) = decoded {
                hub.skim(&bits, &life);
            }
            self.position.rekey(&mut hub);
            return;
        }
        if let Some(Entities::Delta(b)) = base {
            self.position.floor = Some(self.position.floor.map_or(b, |f| f.max(b)));
        }
        let was_paused = c.paused;
        let Some((bits, life)) = c.decode() else { return };
        // The room's camera, not the demo's director's.
        let (bits, life) = if want.camera.is_some() { without_cues(&c.dec, &bits, &life) } else { (bits, life) };
        let (bits, life) = if c.dec.players_own() { for_watchers(&bits, &life, c.view) } else { (bits, life) };
        let mut hub = self.relay.hub();
        let played = played(&c.dec, &bits, &life, &hub);
        hub.play(played);
        hub.upstream_stream(&bits, Part::Unreliable, &life);
        hub.upstream_flush();
        self.position.clock = Some((c.tick() as f64 * f64::from(c.dec.tick_interval()), Instant::now()));
        // The match's own HUD resets (a spawn, a new round) drop the notes too.
        if life.spans.iter().any(|s| crate::relay::server_msg::is_reset_hud(bits.bytes(), s)) {
            hub.reshow_notes(Instant::now());
        }
        // The match paused or went on: the clients are told reliably too.
        if c.paused != was_paused {
            hub.queue_pause(c.paused);
            // Going on after it, the timers redraw at once (as casters' `hud_reloadscheme` has
            // them do).
            if !c.paused
                && let Some(m) = c.dec.writer().update_timer()
            {
                hub.queue_to_active(&m);
            }
        }
    }
}

/// Frame `bits` of `dec`, with its lifecycle `life`, as the clients in `hub` can take it.
pub(super) fn played(dec: &Decoder, bits: &BitBuf, life: &Lifecycle, hub: &Hub) -> Played {
    let stripped = without_entities(bits, life);
    let Some(entities) = dec.entities(bits.bytes()) else {
        // No entities: its table changes go before the next frame's. An ack of the last frame is
        // not an ack of them: the tick after.
        let (tick, from) = (dec.server_tick() + 1, HashMap::new());
        return Played { tick, base: None, from, bare: stripped, rewritten: false, entities: false };
    };
    let base = match entities {
        Entities::Full => None,
        Entities::Delta(base) => Some(base),
    };
    // Written as a delta from each frame a client acked: it has that one for sure. With baselines
    // of its own, a score the room adds to, or a relay camera that moved, the demo's own entities
    // are for no client.
    let scene = dec.scene();
    let rewritten = scene.own_baselines() || scene.score_touched() || scene.shot_touched();
    let from = hub.acked().into_iter().filter(|a| rewritten || base.is_some_and(|b| b != *a));
    let from = from.filter_map(|a| Some((a, with_entities(bits, life, &scene.entities_from(a)?)))).collect();
    Played { tick: dec.server_tick(), base, from, bare: stripped, rewritten, entities: true }
}

/// Whether clients that may have no frame older than `floor` can follow a frame whose entities
/// build on `base`. Never a full update: a game client keeps no frame from before one, and the
/// demo's next delta may build on such a frame (a recording that asked for a full update can have
/// deltas from before it).
pub(super) fn follows(floor: Option<u32>, base: Option<Entities>) -> bool {
    match base {
        None => true,
        Some(Entities::Full) => false,
        Some(Entities::Delta(b)) => floor.is_none_or(|f| b >= f),
    }
}

/// The oldest frame the clients in the game may still have, after `floor`, once those just in got
/// a full update of frame `key` and the frames `since`: the latest frame any of these builds on.
pub(super) fn floor_after(floor: Option<u32>, dec: &Decoder, key: u32, since: &[BitBuf]) -> u32 {
    let base = since
        .iter()
        .filter_map(|f| match dec.entities(f.bytes()) {
            Some(Entities::Delta(b)) => Some(b),
            _ => None,
        })
        .fold(key, u32::max);
    floor.map_or(base, |f| f.max(base))
}
