use super::*;
use crate::net::netchan::{self, OutHeader};

/// A game client that loses datagrams, as one over the internet does: it keeps the frames it got
/// and acks the last, and a delta from a frame it lacks would crash it. It speaks the channel's
/// protocol: the relay learns what it has from its packets alone.
struct LossyClient {
    rx: Receiver,
    seq: i32,
    reliable_state: u8,
    /// Its own decoder, for when the relay sends entities of its own: the relay's decoder, which
    /// never read those, cannot read their changes.
    own: Option<Cursor>,
    frames: std::collections::BTreeSet<u32>,
    got: usize,
    /// The id of the split packet its last datagram was a part of.
    part_of: Option<Vec<u8>>,
    fulls: usize,
    deltas: usize,
    /// Reliable transfers that came whole.
    transfers: usize,
}

impl LossyClient {
    fn new(b: &Bench, own: Option<Cursor>) -> Self {
        LossyClient {
            rx: Receiver::new(Some(b.challenge)),
            seq: 1,
            reliable_state: 0,
            own,
            frames: std::collections::BTreeSet::default(),
            got: 0,
            part_of: None,
            fulls: 0,
            deltas: 0,
            transfers: 0,
        }
    }

    /// Takes what it was sent since last time, all but every `lose`th datagram, and sends
    /// `relay` a packet: its acks of the relay's packets and transfer blocks, and of the last
    /// frame it has.
    fn take(&mut self, b: &Bench, relay: &Relay, reader: &Cursor, lose: usize) {
        b.client.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
        let mut buf = vec![0u8; crate::net::MAX_DATAGRAM];
        while let Ok(len) = b.client.recv(&mut buf) {
            // Every `lose`th packet is lost, one in parts with all its parts.
            let part_of = (netchan::classify(&buf[..len]) == netchan::Kind::Split).then(|| buf[4..8].to_vec());
            if part_of.is_none() || part_of != self.part_of {
                self.got += 1;
            }
            self.part_of = part_of;
            if self.got.is_multiple_of(lose) {
                continue;
            }
            let Some(pkt) = self.rx.feed(&buf[..len], Instant::now()) else { continue };
            if pkt.reliable_ok
                && let Some(sub) = pkt.subchannel
            {
                self.reliable_state ^= 1 << sub;
            }
            self.transfers += pkt.streams.iter().filter(|s| s.reliable).count();
            for s in &pkt.streams {
                let reader = self.own.as_ref().unwrap_or(reader);
                let Some(tick) = reader.dec.frame_tick(s.bits.bytes()) else { continue };
                let entities = reader.dec.entities(s.bits.bytes());
                if let Some(own) = &mut self.own {
                    assert!(!own.dec.feed(s.bits.bytes(), s.bits.nbits()).lost_frame, "a frame the client cannot take");
                }
                match entities {
                    None => continue,
                    Some(Entities::Full) => {
                        self.frames.clear();
                        self.fulls += 1;
                    }
                    Some(Entities::Delta(base)) => {
                        assert!(
                            self.frames.contains(&base),
                            "a delta to {tick} from {base}, the client has {:?}",
                            self.frames
                        );
                        self.frames.retain(|t| *t >= base);
                        self.deltas += 1;
                    }
                }
                self.frames.insert(tick);
            }
        }
        let tick = self.frames.last().map_or(messages::FULL_UPDATE_TICK, |t| t.cast_signed());
        let header = OutHeader {
            sequence: self.seq,
            ack: self.rx.in_seq,
            challenge: b.challenge,
            reliable_state: self.reliable_state,
        };
        self.seq += 1;
        let packet = netchan::build_packet(&header, None, Some(&messages::tick(tick)));
        relay.hub().datagram(b.addr, &packet, Instant::now());
    }
}

/// Any datagram may be lost: a client's entities are a delta from the frame it acked, never from
/// one it may lack, and it is given a full update when there is none to write them from.
#[test]
fn a_client_that_loses_datagrams_is_never_sent_a_delta_from_a_frame_it_lacks() {
    loses_datagrams(None);
}

/// Nor with the relay's camera on its way along a path, each frame written for it.
#[test]
fn a_client_that_loses_datagrams_follows_a_camera_on_its_path() {
    loses_datagrams(Some(&super::super::shot_tests::across(60.0)));
}

fn loses_datagrams(camera: Option<&super::super::Camera>) {
    for lose in [3, 7, 20] {
        let mut b = bench_with_one_in();
        b.client_state().set_phase(Phase::WaitingFull, Instant::now());
        let c = upward_until(four_frames_kept);
        let (relay, c, want) = relay_playing(&mut b, c, 0);
        let want = Want { camera: camera.cloned(), ..want };
        relay.hub().start_playing();
        let mut p = Player::new(&relay);
        p.cur = Some(c);
        let own = camera.is_some().then(|| Cursor::open_detached(&want.demo).unwrap());
        let mut client = LossyClient::new(&b, own);
        for _ in 0..400 {
            // A full update for one that waits for it, as the player's loop gives it.
            if relay.hub().wants_keyframe() {
                let _ = p.send_keyframe(0.015);
            } else {
                // The next frame, skipping packets that are not frames.
                while p.cur.as_mut().unwrap().next_tick() == Some(NOT_A_FRAME) {
                    p.cur.as_mut().unwrap().skip_next();
                }
                p.play_frame(&want);
            }
            // Read as the player's own decoder reads them: it has the baselines of now.
            client.take(&b, &relay, p.cur.as_ref().unwrap(), lose);
        }
        assert!(client.deltas > 150, "losing every {lose}th: {} full updates, {} deltas", client.fulls, client.deltas);
        assert!(client.fulls < 40, "not a full update for every loss: {}", client.fulls);
        assert!(client.transfers > 0, "its reliable data came through, lost blocks sent again");
        let man = p.cur.as_ref().unwrap().dec.scene().cameraman();
        assert_eq!(man.is_some(), camera.is_some());
        if let Some(own) = &client.own {
            assert!(own.dec.world_dump().contains_key(&man.unwrap()), "the client has the cameraman");
        }
    }
}

/// How many temp entities, sounds, entity messages and decals `sent` has.
fn effects(sent: &[Vec<u8>]) -> usize {
    use crate::net::messages::{SVC_BSPDECAL, SVC_ENTITYMESSAGE, SVC_SOUNDS, SVC_TEMPENTITIES};
    let is = |id: &&u8| matches!(u32::from(**id), SVC_TEMPENTITIES | SVC_SOUNDS | SVC_ENTITYMESSAGE | SVC_BSPDECAL);
    sent.iter().map(|ids| ids.iter().filter(is).count()).sum()
}

/// Plays 60 frames to a client just sent a full update, which it acks or not, and returns the
/// messages of the frames after that update.
fn frames_after_a_full_update(acks: bool) -> Vec<Vec<u8>> {
    let mut b = bench_with_one_in();
    b.client_state().set_phase(Phase::WaitingFull, Instant::now());
    let c = upward_until(four_frames_kept);
    let mut reader = upward_until(four_frames_kept);
    let (relay, c, want) = relay_playing(&mut b, c, 0);
    relay.hub().start_playing();
    let mut p = Player::new(&relay);
    p.cur = Some(c);
    let _ = p.send_keyframe(0.015);
    sent_unreliably(&b, &mut reader);
    for _ in 0..60 {
        if acks {
            for c in relay.hub().clients.values_mut() {
                let last = *c.frames.back().unwrap();
                c.frames.retain(|t| *t >= last);
                (c.acked, c.keyed) = (Some(last), None);
            }
        }
        while p.cur.as_mut().unwrap().next_tick() == Some(NOT_A_FRAME) {
            p.cur.as_mut().unwrap().skip_next();
        }
        p.play_frame(&want);
    }
    sent_unreliably(&b, &mut reader)
}

/// No sounds or effects before a client acks its full update: it has other entities, or none.
#[test]
fn a_client_that_has_not_acked_its_full_update_gets_no_sounds_or_effects() {
    let acked = frames_after_a_full_update(true);
    assert!(effects(&acked) > 0, "the demo's frames have sounds and effects: {acked:?}");
    let unacked = frames_after_a_full_update(false);
    assert!(unacked.len() > 5, "{unacked:?}");
    assert_eq!(effects(&unacked), 0, "{unacked:?}");
}

/// After an unacked full update the next goes reliably; after an ack, as a datagram again.
#[test]
fn a_client_that_lost_its_full_update_gets_the_next_reliably() {
    let mut b = bench_with_one_in();
    b.client_state().set_phase(Phase::WaitingFull, Instant::now());
    let c = upward_until(four_frames_kept);
    let mut reader = upward_until(four_frames_kept);
    let (relay, c, _) = relay_playing(&mut b, c, 0);
    relay.hub().start_playing();
    let mut p = Player::new(&relay);
    p.cur = Some(c);
    let entities =
        |sent: &[Vec<u8>]| sent.iter().flatten().filter(|id| u32::from(**id) == messages::SVC_PACKETENTITIES).count();
    let _ = p.send_keyframe(0.015);
    assert_eq!(entities(&sent_unreliably(&b, &mut reader)), 1, "the first as a datagram");

    // It went unacked.
    let late = Instant::now() + crate::relay::tuning::KEY_WAIT * 2;
    for c in relay.hub().clients.values_mut() {
        c.got_all_reliably();
    }
    relay.hub().rekey_unacked(late);
    assert!(relay.hub().wants_keyframe());
    let _ = p.send_keyframe(0.015);
    assert_eq!(entities(&sent_unreliably(&b, &mut reader)), 0, "none as a datagram");
    let mut hub = relay.hub();
    let c = hub.clients.values_mut().next().unwrap();
    assert!(c.outgoing.as_ref().is_some_and(|o| o.data().len() > 2000), "a full update in the transfer");
    // Not overdue while the transfer is on its way.
    assert!(!c.key_overdue(late + crate::relay::tuning::KEY_WAIT * 4));
    // Acked: the next one is a datagram again.
    let tick = *c.frames.back().unwrap();
    c.got_all_reliably();
    c.ack(tick);
    assert_eq!(c.keys_lost, 0);
}

/// A full update's frame is kept until it is acked, so the next frame is a delta from it.
#[test]
fn a_full_update_acked_late_is_still_built_on() {
    let mut b = bench_with_one_in();
    b.client_state().set_phase(Phase::WaitingFull, Instant::now());
    let c = upward_until(four_frames_kept);
    let mut reader = upward_until(four_frames_kept);
    let (relay, c, want) = relay_playing(&mut b, c, 0);
    relay.hub().start_playing();
    let mut p = Player::new(&relay);
    p.cur = Some(c);
    relay.hub().clients.values_mut().next().unwrap().keys_lost = 1;
    let _ = p.send_keyframe(0.015);
    let key = *relay.hub().clients.values().next().unwrap().frames.back().unwrap();
    // Four seconds of frames while the transfer is on its way.
    for _ in 0..270 {
        while p.cur.as_mut().unwrap().next_tick() == Some(NOT_A_FRAME) {
            p.cur.as_mut().unwrap().skip_next();
        }
        p.play_frame(&want);
    }
    sent_unreliably(&b, &mut reader);
    {
        let mut hub = relay.hub();
        let c = hub.clients.values_mut().next().unwrap();
        assert_eq!((c.phase, c.acked), (Phase::Active, None), "it still waits for the transfer");
        c.got_all_reliably();
        c.ack(key);
    }
    while p.cur.as_mut().unwrap().next_tick() == Some(NOT_A_FRAME) {
        p.cur.as_mut().unwrap().skip_next();
    }
    p.play_frame(&want);
    let sent = sent_unreliably(&b, &mut reader);
    let entities = sent.iter().flatten().filter(|id| u32::from(**id) == messages::SVC_PACKETENTITIES).count();
    assert_eq!(entities, 1, "the next frame's entities, from the full update: {sent:?}");
    assert_eq!(relay.hub().clients.values().next().unwrap().phase, Phase::Active);
}

/// A table change goes with each frame until one is acked (`GetClassBaseline failed`).
#[test]
fn a_table_change_goes_with_every_frame_until_one_is_acked() {
    let mut b = bench_with_one_in();
    b.client_state().set_phase(Phase::WaitingFull, Instant::now());
    let c = upward_until(four_frames_kept);
    let mut reader = upward_until(four_frames_kept);
    let (relay, c, want) = relay_playing(&mut b, c, 0);
    relay.hub().start_playing();
    let mut p = Player::new(&relay);
    p.cur = Some(c);
    let _ = p.send_keyframe(0.015);
    let ack = |relay: &Relay| {
        for c in relay.hub().clients.values_mut() {
            c.got_all_reliably();
            let last = *c.frames.back().unwrap();
            c.ack(last);
        }
    };
    let mut frame = |p: &mut Player<'_>| {
        while p.cur.as_mut().unwrap().next_tick() == Some(NOT_A_FRAME) {
            p.cur.as_mut().unwrap().skip_next();
        }
        p.play_frame(&want);
        sent_within(&b, &mut reader, Duration::from_millis(2)).concat()
    };
    let table = |ids: &[u8]| ids.iter().filter(|id| u32::from(**id) == messages::SVC_UPDATESTRINGTABLE).count();
    // Play on, acking each frame, to one with a table change.
    ack(&relay);
    let mut with = Vec::new();
    for _ in 0..3000 {
        with = frame(&mut p);
        if table(&with) > 0 {
            break;
        }
        ack(&relay);
    }
    let changes = table(&with);
    assert!(changes > 0, "the demo has a table change");
    // Lost: the next frames bring it again, and no more once one of those is acked.
    let next = frame(&mut p);
    assert!(table(&next) >= changes, "{next:?} after {with:?}");
    let again = frame(&mut p);
    assert!(table(&again) >= changes, "{again:?}");
    ack(&relay);
    let mut quiet = false;
    for _ in 0..20 {
        let ids = frame(&mut p);
        ack(&relay);
        quiet |= table(&ids) == 0;
    }
    assert!(quiet, "acked: frames without it");
    assert_eq!(relay.hub().clients.values().next().unwrap().tables_unacked.len(), 0);
}

/// Frames without entities carry no table change: alone after a lost one, TF2 misplaces it
/// (`GetDynamicBaseline: FindStringIndex failed`).
#[test]
fn a_client_without_entities_gets_no_table_change_alone() {
    let mut b = bench_with_one_in();
    b.client_state().set_phase(Phase::WaitingFull, Instant::now());
    let c = upward_until(four_frames_kept);
    let mut reader = upward_until(four_frames_kept);
    let (relay, c, want) = relay_playing(&mut b, c, 0);
    relay.hub().start_playing();
    let mut p = Player::new(&relay);
    p.cur = Some(c);
    let _ = p.send_keyframe(0.015);
    let mut frame = |p: &mut Player<'_>| {
        while p.cur.as_mut().unwrap().next_tick() == Some(NOT_A_FRAME) {
            p.cur.as_mut().unwrap().skip_next();
        }
        p.play_frame(&want);
        sent_within(&b, &mut reader, Duration::from_millis(2)).concat()
    };
    let table = |ids: &[u8]| ids.iter().filter(|id| u32::from(**id) == messages::SVC_UPDATESTRINGTABLE).count();
    let unacked = |relay: &Relay| relay.hub().clients.values().next().unwrap().tables_unacked.len();
    // Its full update stays unacked, up to a frame with a table change.
    let entities = |ids: &[u8]| ids.iter().any(|id| u32::from(*id) == messages::SVC_PACKETENTITIES);
    let mut changes = 0;
    for _ in 0..3000 {
        for c in relay.hub().clients.values_mut() {
            c.keyed = Some(Instant::now());
        }
        let ids = frame(&mut p);
        // The demo's own full updates go to it whole.
        if entities(&ids) {
            continue;
        }
        assert_eq!(table(&ids), 0, "a table change alone: {ids:?}");
        changes = unacked(&relay);
        if changes > 0 {
            break;
        }
    }
    assert!(changes > 0, "the demo has a table change");
    // It acks the full update: the change comes before its next entities.
    for c in relay.hub().clients.values_mut() {
        c.got_all_reliably();
        let key = *c.frames.back().unwrap();
        c.ack(key);
    }
    let ids = frame(&mut p);
    assert!(entities(&ids), "{ids:?}");
    assert!(table(&ids) >= changes, "{ids:?}");
}
