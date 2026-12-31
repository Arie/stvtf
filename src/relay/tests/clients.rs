use super::*;

#[test]
fn the_accept_goes_again_when_a_client_asks_again() {
    let mut b = Bench::new("", 1);
    b.connect();
    b.client_state().cursor = 3;
    b.connect();
    assert_eq!(b.client_state().cursor, 3, "the same connection, not a new one");
}

/// The challenge an address is given changes every half minute; a client's own stays.
#[test]
fn a_client_in_is_read_and_let_in_again_long_after_its_challenge_was_given() {
    let mut b = Bench::new("", 1);
    b.connect();
    let later = Instant::now() + Duration::from_mins(10);
    let header = OutHeader { sequence: 1, ack: 0, challenge: b.challenge, reliable_state: 0 };
    let packet = netchan::build_packet(&header, None, Some(&messages::signonstate(Signon::Connected, -1)));
    b.hub.datagram(b.addr, &packet, later);
    assert_eq!(b.client_state().rx.in_seq, 1, "read");
    // It asks to connect again: with a new challenge it is a new connection, as its packets
    // will carry that one.
    b.client_state().cursor = 3;
    b.challenge = b.hub.admission.challenge(b.addr, later);
    let connect = b.connect_packet("", handshake::PROTOCOL_VERSION);
    b.hub.datagram(b.addr, &connect, later);
    assert_eq!(b.reply()[4], b'B');
    assert_eq!((b.client_state().cursor, b.client_state().challenge), (0, b.challenge));
}

#[test]
fn a_connect_of_another_protocol_is_refused_saying_ours() {
    let mut b = Bench::new("", 1);
    let packet = b.connect_packet("", handshake::PROTOCOL_VERSION + 1);
    let reply = b.connect_with(&packet);
    assert_eq!(reply[4], b'9');
    let text = String::from_utf8_lossy(&reply);
    assert!(text.contains(&format!("protocol {}", handshake::PROTOCOL_VERSION)), "{text}");
    assert!(b.hub.clients.is_empty());
}

#[test]
fn a_goodbye_frees_the_slot() {
    let mut b = Bench::new("", 1);
    b.connect();
    b.client_sends(1, &messages::goodbye());
    assert!(b.hub.clients.is_empty());
}

#[test]
fn a_client_not_heard_from_times_out() {
    let mut b = Bench::new("", 1);
    b.connect();
    let now = Instant::now();
    b.client_state().set_phase(Phase::Active, now);
    b.hub.service(now);
    assert_eq!(b.hub.clients.len(), 1);
    b.hub.service(now + CLIENT_TIMEOUT);
    assert!(b.hub.clients.is_empty());
}

/// A game client loading a map sends nothing: in its signon, or told to reconnect, it has longer.
#[test]
fn a_client_loading_a_map_is_given_longer() {
    for reconnecting in [false, true] {
        let mut b = Bench::new("", 1);
        b.connect();
        let now = Instant::now();
        if reconnecting {
            b.client_state().set_phase(Phase::Active, now);
            b.hub.reconnect_all();
        }
        b.hub.service(now + CLIENT_TIMEOUT);
        assert_eq!(b.hub.clients.len(), 1, "reconnecting {reconnecting}");
        b.hub.service((now + SIGNON_TIMEOUT).checked_sub(Duration::from_millis(1)).unwrap());
        assert_eq!(b.hub.clients.len(), 1, "reconnecting {reconnecting}");
        b.hub.service(now + SIGNON_TIMEOUT);
        assert!(b.hub.clients.is_empty(), "reconnecting {reconnecting}");
    }
}

#[test]
fn a_hud_reset_is_told_from_other_messages() {
    let span = |m: &BitBuf, id: u32| Span { id: u8::try_from(id).unwrap(), bits: 0..m.nbits() };
    let reset = reset_hud();
    assert!(is_reset_hud(reset.bytes(), &span(&reset, SVC_USERMESSAGE)));
    let pause = set_pause(true);
    assert!(!is_reset_hud(pause.bytes(), &span(&pause, SVC_SETPAUSE)));
}

#[test]
fn the_spectators_panel_is_hidden_and_shown_as_the_game_does() {
    use tf_demo_parser::demo::message::usermessage::UserMessage;
    for show in [false, true] {
        let m = vgui_menu("specgui", show);
        let mut s = tf_demo_parser::Stream::from(bitbuffer::BitReadBuffer::new_owned(
            m.bytes().to_vec(),
            bitbuffer::LittleEndian,
        ));
        assert_eq!(s.read_int::<u32>(TYPE_BITS).unwrap(), SVC_USERMESSAGE);
        let u: UserMessage<'_> = s.read().unwrap();
        let said = format!("{u:?}");
        assert!(said.contains("VGuiMenu") && said.contains("specgui"), "{said}");
        assert_eq!(s.bits_left(), m.bytes().len() * 8 - m.nbits(), "nothing after it");
        assert_eq!(m.nbits(), TYPE_BITS + 8 + 11 + 10 * 8, "its name, whether to show it, and no keys");
    }
}

#[test]
fn reset_hud_reads_as_the_games_own() {
    use tf_demo_parser::demo::message::usermessage::UserMessage;
    let m = reset_hud();
    let mut s =
        tf_demo_parser::Stream::from(bitbuffer::BitReadBuffer::new_owned(m.bytes().to_vec(), bitbuffer::LittleEndian));
    assert_eq!(s.read_int::<u32>(TYPE_BITS).unwrap(), SVC_USERMESSAGE);
    let u: UserMessage<'_> = s.read().unwrap();
    assert!(matches!(u, UserMessage::ResetHUD(_)), "{u:?}");
    assert_eq!(s.bits_left(), m.bytes().len() * 8 - m.nbits(), "nothing after it");
}

#[test]
fn a_client_in_the_game_hears_from_us_at_least_every_keepalive() {
    let mut b = Bench::new("", 1);
    b.connect();
    let now = Instant::now();
    let c = b.client_state();
    c.set_phase(Phase::Active, now);
    c.last_sent = now;
    let seq = c.out_seq;
    b.hub.service(now);
    assert_eq!(b.client_state().out_seq, seq, "not yet");
    b.hub.service(now + KEEPALIVE * 2);
    assert_eq!(b.client_state().out_seq, seq + 1);
    assert!(netchan::verify_checksum(&b.reply()));
}

/// Paused playback sends no frames to carry a reliable transfer along.
#[test]
fn a_client_sent_no_frames_gets_its_reliable_data_between_keepalives() {
    let mut b = Bench::new("", 1);
    b.connect();
    let now = Instant::now();
    let c = b.client_state();
    c.set_phase(Phase::Active, now);
    (c.last_sent, c.last_data) = (now, now);
    c.queue.push(messages::tick(0));
    let seq = c.out_seq;
    b.hub.service(now + KEEPALIVE / 2);
    assert_eq!(b.client_state().out_seq, seq, "frames may still come");
    b.client_state().last_sent = now + crate::relay::tuning::NO_DATA * 2;
    b.hub.service(now + crate::relay::tuning::NO_DATA * 2);
    assert_eq!(b.client_state().out_seq, seq + 1);
    assert_eq!(b.client_state().queue.len(), 0);
}

/// A client acks -1 until the full update reaches it, so only an ack -1 well after that
/// is a request for another.
#[test]
fn a_client_asks_for_another_full_update_only_after_the_grace() {
    let mut b = Bench::new("", 1);
    b.connect();
    let now = Instant::now();
    b.client_state().set_phase(Phase::Active, now);
    b.client_sends(1, &messages::tick(messages::FULL_UPDATE_TICK));
    assert_eq!(b.client_state().phase, Phase::Active);
    b.client_state().since = now.checked_sub(FULL_UPDATE_GRACE * 2).unwrap();
    b.client_sends(2, &messages::tick(messages::FULL_UPDATE_TICK));
    assert_eq!(b.client_state().phase, Phase::WaitingFull);
}

#[test]
fn the_server_is_asked_for_a_full_update_when_needed_and_not_too_often() {
    let mut b = Bench::new("", 1);
    let relay = |hub: Hub| Relay {
        sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
        port: 0,
        hub: Mutex::new(hub),
        taken_over: Mutex::new(None),
    };
    b.connect();
    let now = Instant::now();
    b.client_state().set_phase(Phase::Active, now);
    let mut hub_of = relay(b.hub);
    assert!(!hub_of.want_full_update(), "nobody needs one");
    let wants = hub_of.hub.get_mut().unwrap();
    wants.clients.get_mut(&b.addr).unwrap().set_phase(Phase::WaitingFull, now);
    wants.last_full = Some(now);
    assert!(!hub_of.want_full_update(), "the server just sent one");
    hub_of.hub.get_mut().unwrap().last_full = now.checked_sub(FULL_UPDATE_GAP * 2);
    assert!(hub_of.want_full_update());
}

#[test]
fn a_client_joining_soon_after_a_full_update_gets_the_datagrams_since() {
    let mut b = Bench::new("", 2);
    b.connect();
    let tail = {
        let mut w = BitWriter::new();
        w.write_bits(0b101_010, TYPE_BITS);
        w.finish()
    };
    b.hub.since_full = Some(vec![tail.clone(), tail]);
    let seq = b.client_state().out_seq;
    let now = Instant::now();
    b.hub.start_entities(b.addr, now);
    assert_eq!(b.client_state().phase, Phase::Active);
    assert_eq!(b.client_state().out_seq, seq + 2);
    assert!(netchan::verify_checksum(&b.reply()));
}

#[test]
fn a_client_joining_long_after_a_full_update_waits_for_the_next() {
    let mut b = Bench::new("", 1);
    b.connect();
    b.hub.start_entities(b.addr, Instant::now());
    assert_eq!(b.client_state().phase, Phase::WaitingFull);
}

/// A thread that panicked must not leave the other running: the process would live on as a relay
/// that plays nothing, or serves no one, and never be restarted.
#[test]
fn a_panic_upstream_or_among_the_clients_ends_the_other() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let until = |ended: &AtomicBool| {
        while !ended.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    for upstream_panics in [true, false] {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let both = std::panic::catch_unwind(|| {
                if upstream_panics {
                    crate::relay::serve::side_by_side(until, |_| panic!("upstream"));
                } else {
                    crate::relay::serve::side_by_side(|_| panic!("clients"), until);
                }
            });
            let _ = tx.send(both.is_err());
        });
        let ended = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(ended, Ok(true), "upstream panics: {upstream_panics}");
    }
}

/// The upstream of a relay stops at `stop`.
#[test]
fn the_upstream_of_a_relay_is_told_to_stop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let relay = Relay::bind(&RelayConfig::new("127.0.0.1:0")).unwrap();
    let stop = AtomicBool::new(false);
    let started = Instant::now();
    relay.serving(&stop, |told| {
        assert!(!told.load(Ordering::Relaxed));
        stop.store(true, Ordering::Relaxed);
        while !told.load(Ordering::Relaxed) && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(told.load(Ordering::Relaxed));
    });
}

/// The bench's client, in the game, says it got every packet so far and none of the reliable
/// data in them.
fn acks_no_reliable_data(b: &mut Bench, sequence: i32, at: Instant) {
    let ack = b.client_state().out_seq;
    let header = OutHeader { sequence, ack, challenge: b.challenge, reliable_state: 0 };
    let packet = netchan::build_packet(&header, None, Some(&messages::tick(0)));
    b.hub.datagram(b.addr, &packet, at);
}

/// A client that goes on sending packets but never acks its reliable data would have it queued
/// without end: it is dropped once that lasted as long as it may be silent.
#[test]
fn a_client_that_never_acks_its_reliable_data_is_dropped() {
    let mut b = Bench::new("", 1);
    b.connect();
    let now = Instant::now();
    let c = b.client_state();
    c.gate = None;
    c.set_phase(Phase::Active, now);
    c.queue.push(messages::tick(0));
    let limit = CLIENT_TIMEOUT.as_secs() as u32;
    let mut dropped_after = None;
    for s in 0..limit + 3 {
        let at = now + Duration::from_secs(1) * s;
        b.hub.service(at);
        if b.hub.clients.is_empty() {
            dropped_after = Some(s);
            break;
        }
        acks_no_reliable_data(&mut b, s as i32 + 1, at);
    }
    assert!(dropped_after.is_some_and(|s| s >= limit), "dropped after {dropped_after:?} s");
    assert!(sent_to(&b).iter().any(|m| matches!(m, ClientMsg::Disconnect(_))), "it is told");
}

/// One that acks a block now and then is not: only what waits for it counts then.
#[test]
fn a_client_with_too_much_reliable_data_waiting_is_dropped() {
    use crate::relay::tuning::MAX_QUEUED;
    let mut b = Bench::new("", 1);
    b.connect();
    let now = Instant::now();
    let c = b.client_state();
    c.gate = None;
    c.set_phase(Phase::Active, now);
    c.queue.push(BitBuf::from_bytes(vec![0; MAX_QUEUED]));
    b.hub.service(now);
    assert_eq!(b.hub.clients.len(), 1);
    b.client_state().queue.push(messages::tick(0));
    b.hub.service(now);
    assert!(b.hub.clients.is_empty());
}
