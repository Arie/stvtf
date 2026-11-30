use std::time::Duration;

use super::{End, Fatal, Next, Options, Session, Tap, drive, finish, replay, replay_paced};
use crate::decode::Lifecycle;
use crate::net::bits::BitBuf;
use crate::net::messages::{self, Signon};
use crate::net::netchan::{self, OutHeader};
use crate::output::{Line, Status};

/// A frame with entities at `tick`, taken by the decoder.
fn frame(tick: i32) -> Lifecycle {
    Lifecycle { tick: Some(tick), entities: true, ..Lifecycle::default() }
}

#[test]
fn a_lost_frame_asks_for_a_full_update_until_one_comes() {
    let opt = Options::default();
    let mut s = Session::new(None, 0, &opt);
    let mut emit = |_| {};
    s.lifecycle(frame(500), &mut emit);
    assert_eq!(s.ack_tick(), 500);
    s.lifecycle(Lifecycle { tick: Some(501), lost_frame: true, ..Lifecycle::default() }, &mut emit);
    assert_eq!(s.ack_tick(), messages::FULL_UPDATE_TICK);
    s.lifecycle(frame(502), &mut emit);
    assert_eq!(s.ack_tick(), messages::FULL_UPDATE_TICK, "a delta does not put the entities right");
    s.lifecycle(Lifecycle { full_update: true, ..frame(503) }, &mut emit);
    assert_eq!(s.ack_tick(), 503);
}

#[test]
fn only_a_frame_whose_entities_were_taken_is_acked() {
    let opt = Options::default();
    let mut s = Session::new(None, 0, &opt);
    let mut emit = |_| {};
    s.lifecycle(Lifecycle { tick: Some(639), ..Lifecycle::default() }, &mut emit);
    assert_eq!(s.ack_tick(), messages::FULL_UPDATE_TICK, "a delta skipped before the first full update");
    s.lifecycle(Lifecycle { full_update: true, ..frame(607) }, &mut emit);
    assert_eq!(s.ack_tick(), 607, "the full update, not the later tick skipped");
    s.lifecycle(Lifecycle { tick: Some(650), ..Lifecycle::default() }, &mut emit);
    assert_eq!(s.ack_tick(), 607, "a packet without entities");
    s.lifecycle(frame(651), &mut emit);
    assert_eq!(s.ack_tick(), 651);
    s.lifecycle(Lifecycle { server_info: Some((1, "cp_a".into())), ..Lifecycle::default() }, &mut emit);
    s.lifecycle(Lifecycle { server_info: Some((2, "cp_b".into())), ..Lifecycle::default() }, &mut emit);
    assert_eq!(s.ack_tick(), messages::FULL_UPDATE_TICK, "a new map has no frame yet");
}

/// Recorded from a live TF2 server (build 11191711): the first full update came after eight
/// deltas of later ticks, which are skipped. Acking the last of those made the server send a
/// delta that builds on it: a decode error and another full update. Both are in the capture, the
/// delta in the same datagram as the end of the full update.
#[test]
fn a_full_update_older_than_skipped_deltas_is_the_frame_acked() {
    let bytes = std::fs::read(crate::testing::fixture("delta_after_late_full_update.cap")).unwrap();
    let records = crate::capture::read(&bytes).unwrap();
    let opt = Options::default();
    let mut s = Session::new(None, records[0].challenge().unwrap(), &opt);
    let tables = crate::builds::tables(crate::builds::CURRENT, None).unwrap();
    let mut dec = crate::decode::Decoder::new(&tables, opt.snapshot_hz).unwrap();
    let mut skipped = 0;
    for r in records.iter().skip(1).filter(|r| netchan::classify(r.data) != netchan::Kind::Oob) {
        s.datagram(r.data, &mut dec, &mut |_| {});
        let Some(first) = s.entity_tick else {
            assert_eq!(s.ack_tick(), messages::FULL_UPDATE_TICK, "no frame to build on yet");
            skipped = s.server_tick;
            continue;
        };
        assert!(first < skipped, "the full update of tick {first} came after tick {skipped}");
        return;
    }
    panic!("no full update in the capture");
}

#[test]
fn only_unfixable_rejections_are_fatal() {
    assert_eq!(Fatal::from_reason("Bad spectator password"), Some(Fatal::BadPassword));
    assert_eq!(Fatal::from_reason("#GameUI_ServerRejectBadPassword"), Some(Fatal::BadPassword));
    assert_eq!(Fatal::from_reason("Server uses different class tables\n"), Some(Fatal::ClassTables));
    assert_eq!(Fatal::from_reason("#GameUI_ServerRejectServerFull"), None);
    assert_eq!(Fatal::from_reason("Kicked: password changed, reconnect"), None);
}

#[test]
fn silence_ends_the_session() {
    let opt = Options { silence: Duration::ZERO, ..Options::default() };
    let mut s = Session::new(None, 0, &opt);
    std::thread::sleep(Duration::from_millis(1));
    s.poll(&mut |_| {});
    assert!(s.broke.is_some_and(|(why, fatal)| why.starts_with("no data") && fatal.is_none()));
}

/// While a map loads the server answers seconds apart. It takes every copy of a reliable
/// message it gets, and flips the subchannel's bit for each: a copy sent on a timer is one
/// more `net_SignonState`, which forces a reconnect, or past `sv_signon_dos_disconnect` (20)
/// drops us ("Connection error"). As in the engine, a copy goes only once it is lost.
#[test]
fn a_reliable_message_goes_again_only_once_the_server_shows_it_lost() {
    let opt = Options::default();
    let challenge = 7;
    let mut s = Session::new(None, challenge, &opt);
    let tables = crate::builds::tables(crate::builds::CURRENT, None).unwrap();
    let mut dec = crate::decode::Decoder::new(&tables, opt.snapshot_hz).unwrap();
    let mut server_seq = 0;
    let mut from_server = |s: &mut Session<'_>, ack: i32, reliable_state: u8| {
        server_seq += 1;
        let header = OutHeader { sequence: server_seq, ack, challenge, reliable_state };
        s.datagram(&netchan::build_packet(&header, None, None), &mut dec, &mut |_| {});
    };
    s.send_reliable(&messages::signonstate(Signon::Spawn, 8), Some(0));
    let carried = s.out_seq - 1;

    std::thread::sleep(Duration::from_millis(50));
    let sent = s.out_seq;
    s.poll(&mut |_| {});
    assert_eq!(s.out_seq, sent, "a slow server is no reason to send it again");
    from_server(&mut s, carried - 1, 0);
    assert_eq!(s.out_seq, sent + 1, "only the reply: the server has not had the packet yet");

    let sent = s.out_seq;
    from_server(&mut s, carried, 0);
    assert_eq!(s.out_seq, sent + 2, "lost: sent again, then the reply");
    let resent = sent;
    assert!(s.pending.is_some());

    let sent = s.out_seq;
    from_server(&mut s, resent - 1, 0);
    assert_eq!(s.out_seq, sent + 1, "past the first copy, not the second: only the reply");

    let last = s.out_seq - 1;
    from_server(&mut s, last, 1);
    assert!(s.pending.is_none(), "acked");
}

#[test]
fn a_change_of_level_is_announced_and_leaves_the_signon_state() {
    let opt = Options::default();
    let mut s = Session::new(None, 0, &opt);
    let mut lines = Vec::new();
    s.advance(Signon::ChangeLevel, &mut |l| lines.push(l));
    assert_eq!(lines, [Line::Status(Status::Changelevel)]);
    assert_eq!(s.state, Signon::Connected);
}

/// A second changelevel keeps the spawncount; its reconnect still needs an answer.
#[test]
fn a_reconnect_after_another_changelevel_is_answered_again() {
    let opt = Options::default();
    let mut s = Session::new(None, 0, &opt);
    let mut emit = |_| {};
    s.lifecycle(Lifecycle { server_info: Some((79, "cp_x".into())), ..Lifecycle::default() }, &mut emit);
    s.state = Signon::Full;
    for _ in 0..2 {
        s.advance(Signon::ChangeLevel, &mut emit);
        s.advance(Signon::Connected, &mut emit);
        assert!(s.pending.take().is_some(), "answered");
        s.advance(Signon::Connected, &mut emit);
        assert!(s.pending.is_none(), "a copy of it is not");
    }
}

#[test]
fn a_new_map_restarts_the_tick_count() {
    let opt = Options::default();
    let mut s = Session::new(None, 0, &opt);
    let mut emit = |_| {};
    let info = |count| Lifecycle { server_info: Some((count, "cp_x".into())), ..Lifecycle::default() };
    s.lifecycle(info(1), &mut emit);
    s.lifecycle(frame(500), &mut emit);
    s.lifecycle(info(1), &mut emit);
    assert_eq!(s.ack_tick(), 500, "the same map again");
    s.lifecycle(info(2), &mut emit);
    assert_eq!((s.server_tick, s.ack_tick()), (0, messages::FULL_UPDATE_TICK));
}

#[test]
fn a_failing_source_ends_the_session_saying_why() {
    let opt = Options::default();
    let mut s = Session::new(None, 0, &opt);
    let mut next = |_: &mut [u8]| Ok(Next::Failed("socket error: gone".to_string()));
    let outcome =
        drive(&mut s, &crate::builds::tables(crate::builds::CURRENT, None).unwrap(), None, &mut next, &mut |_| {})
            .unwrap();
    assert!(matches!(outcome.end, End::Broken(b) if b.reason == "socket error: gone" && !b.streamed));
}

/// `connect` can return with the first packet of the channel already read, when the accept
/// was lost: it counts as if it came next.
#[test]
fn a_packet_read_while_connecting_is_decoded_first() {
    let bytes = std::fs::read(crate::testing::fixture("bots_cp_badlands.cap")).unwrap();
    let records = crate::capture::read(&bytes).unwrap();
    let challenge = records[0].challenge().unwrap();
    let datagrams: Vec<&[u8]> = records[1..].iter().map(|r| r.data).take(200).collect();
    let tables = crate::builds::tables(crate::builds::CURRENT, None).unwrap();
    let opt = Options::default();
    let mut whole = Vec::new();
    replay(challenge, &datagrams, &tables, &opt, &mut |l| whole.push(l)).unwrap();

    let mut s = Session::new(None, challenge, &opt);
    let mut rest = datagrams[1..].iter();
    let mut next = |buf: &mut [u8]| Ok(rest.next().map_or(Next::Stop, |d| Next::recorded(d, buf)));
    let mut lines = Vec::new();
    let outcome = drive(&mut s, &tables, Some(datagrams[0]), &mut next, &mut |l| lines.push(l)).unwrap();
    finish(&s, &outcome, &mut |l| lines.push(l));
    assert!(lines.len() > 1, "{lines:?}");
    assert_eq!(lines, whole);
}

/// A relay may ask for a reconnect before it sent a `ServerInfo`: unanswered, it sends nothing more.
#[test]
fn a_reconnect_asked_before_any_server_info_is_answered() {
    let opt = Options::default();
    let mut s = Session::new(None, 0, &opt);
    let sent = s.out_seq;
    s.advance(Signon::Connected, &mut |_| {});
    assert!(s.pending.is_some() && s.out_seq == sent + 1, "said once");
    assert_eq!(s.state, Signon::Connected);
    // Not again for the ack of it, nor while it is still on its way.
    s.advance(Signon::Connected, &mut |_| {});
    assert_eq!(s.out_seq, sent + 1);
}

struct NoTap;

impl Tap for NoTap {
    fn stream(&self, _: &BitBuf, _: bool, _: &Lifecycle) {}

    fn flush(&self) {}

    fn want_full_update(&self) -> bool {
        false
    }

    fn server_build(&self, _: &str) {}
}

/// An edited or crafted capture: a time before the first record's is due at once.
#[test]
fn a_paced_replay_takes_a_record_timed_before_the_first() {
    let records: [(u64, &[u8]); 2] = [(1_000, b""), (0, b"")];
    let tables = crate::builds::tables(crate::builds::CURRENT, None).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut lines = Vec::new();
    replay_paced(0, &records, &tables, &Options::default(), 1.0, &NoTap, &|| false, &stop, &mut |l| lines.push(l))
        .unwrap();
    assert!(matches!(lines.as_slice(), [Line::Status(Status::Disconnected { .. })]), "{lines:?}");
}
