//! What the room shows the clients besides the demo, and what they were given of it: kept beams,
//! notes, voice, light and names, and the laser that beams are drawn with.

use std::path::{Path, PathBuf};
use std::time::Instant;

use super::beams::Kept;
use super::cursor::Cursor;
use super::{Playback, light, names, notes, voice};
use crate::decode::ModelsSent;
use crate::relay::hub::Hub;

/// The extras the clients were given.
pub(super) struct Extras {
    /// The kept beams shown: when each was last sent, and how many may be sent now.
    pub(super) kept: Kept,
    /// The notes the clients were given.
    pub(super) notes: notes::Shown,
    pub(super) names: names::Shown,
    /// The next frame number of each speaker's voice, and the slots voices have.
    pub(super) voice: voice::Sequences,
    /// The light the clients were given.
    pub(super) light: light::Shown,
    /// The model index at which the clients were given the laser that beams are drawn with, if
    /// they were: they have it there until the next signon.
    pub(super) laser: Option<u16>,
    /// What the clients' `modelprecache` has had since their signon.
    pub(super) models: ModelsSent,
    /// A demo whose match loads its own laser after the start: the relay's is not loaded for it.
    pub(super) match_laser: Option<PathBuf>,
    /// The clients' clock when their last beam runs out.
    pub(super) beams_until: f64,
}

impl Extras {
    pub(super) fn new(now: Instant) -> Self {
        Extras {
            kept: Kept::new(now),
            notes: notes::Shown::default(),
            names: names::Shown::default(),
            voice: voice::Sequences::default(),
            light: light::Shown::default(),
            laser: None,
            models: ModelsSent::default(),
            match_laser: None,
            beams_until: 0.0,
        }
    }

    /// The clients sign on to the demo at `path`: they have none of it, nor the relay's laser.
    pub(super) fn start(&mut self, path: &Path) {
        if self.match_laser.as_ref().is_some_and(|p| *p != path) {
            self.match_laser = None;
        }
        self.laser = None;
        self.models = ModelsSent::default();
        self.notes = notes::Shown::default();
        self.names = names::Shown::default();
        self.light = light::Shown::default();
        self.beams_until = 0.0;
    }

    /// Shows the clients in `hub` what `playback` has besides the demo `cur`: kept beams (not
    /// while they wait for a full update, `rekeyed`), notes, voice, light and names. Their clock
    /// is `clock`.
    pub(super) fn show(
        &mut self,
        cur: Option<&Cursor>,
        hub: &mut Hub,
        playback: &Playback,
        rekeyed: bool,
        clock: Option<(f64, Instant)>,
    ) {
        let (beams, notes, voice, light, (version, names)) =
            (playback.beams(), playback.notes(), playback.take_voice(), playback.light(), playback.names());
        self.show_kept(cur, hub, &beams, rekeyed, clock);
        self.show_notes(cur, hub, &notes);
        self.send_voice(cur, hub, &voice);
        self.show_light(cur, hub, light);
        self.show_names(cur, hub, version, &names);
    }
}
