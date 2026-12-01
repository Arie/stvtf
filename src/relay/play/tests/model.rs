//! A model of a game client on a bad line, and a relay fuzzed against it: random seeks, pauses,
//! requests for a full update and changes of the line, with what a game client cannot take
//! checked on every packet. A failure names its seed.

use std::collections::VecDeque;
use std::net::SocketAddr;

use super::*;
use crate::net::messages::{SVC_BSPDECAL, SVC_ENTITYMESSAGE, SVC_PACKETENTITIES, SVC_SOUNDS};
use crate::net::netchan::{self, OutHeader};

/// The frames a game client keeps (`MAX_CLIENT_FRAMES`).
const CLIENT_FRAMES: usize = 128;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// One time in `n`.
    fn one_in(&mut self, n: u64) -> bool {
        self.next().is_multiple_of(n)
    }

    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 10_000) as f64 / 10_000.0 < p
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[(self.next() % of.len() as u64) as usize]
    }
}

/// The line between relay and client: what part of the datagrams each way is lost, and what part
/// of those toward the client is overtaken by the next.
#[derive(Clone, Copy, Debug)]
struct Line {
    down: f64,
    up: f64,
    reorder: f64,
}

/// A game client, as far as the relay must care: it speaks the channel's protocol (acks, reliable
/// transfers in parts), keeps its last frames and acks the latest, and decodes what it is sent
/// with no more than it was sent.
struct GameClient {
    rx: Receiver,
    addr: SocketAddr,
    challenge: u32,
    seq: i32,
    reliable_state: u8,
    /// Its own decoder: it has the signon, and then only what arrives.
    own: Cursor,
    frames: VecDeque<u32>,
    /// It asked for a full update (`cl_fullupdate`, or after a frame it could not take): it acks
    /// -1 and passes over deltas until one comes.
    asking: bool,
    fulls: usize,
    deltas: usize,
    /// A datagram overtaken by the next.
    held: Option<Vec<u8>>,
    /// The last entities it took, and how they came.
    took: VecDeque<String>,
    /// The names in its `instancebaseline` table, in the order it has them. A game puts a new
    /// entry at the end of its table whatever index the change names, and never renames one.
    baselines: Vec<String>,
}

impl GameClient {
    fn new(b: &Bench, demo: &std::path::Path) -> Self {
        // Long enough for the loopback to deliver what was just sent: the same run each time.
        b.client.set_read_timeout(Some(Duration::from_micros(300))).unwrap();
        GameClient {
            baselines: Vec::new(),
            rx: Receiver::new(Some(b.challenge)),
            addr: b.addr,
            challenge: b.challenge,
            seq: 1,
            reliable_state: 0,
            own: Cursor::open_detached(demo).unwrap(),
            frames: VecDeque::new(),
            asking: true,
            fulls: 0,
            deltas: 0,
            held: None,
            took: VecDeque::new(),
        }
    }

    /// Takes the datagrams that came over `line`, then sends its own packet back.
    fn turn(&mut self, b: &Bench, relay: &Relay, line: Line, rng: &mut Rng) -> Result<(), String> {
        let mut buf = vec![0u8; crate::net::MAX_DATAGRAM];
        let mut came = Vec::new();
        while let Ok(len) = b.client.recv(&mut buf) {
            if rng.chance(line.down) {
                continue;
            }
            let datagram = buf[..len].to_vec();
            if self.held.is_none() && rng.chance(line.reorder) {
                self.held = Some(datagram);
                continue;
            }
            came.push(datagram);
            came.extend(self.held.take());
        }
        for datagram in came {
            let Some(pkt) = self.rx.feed(&datagram, Instant::now()) else { continue };
            if pkt.reliable_ok
                && let Some(sub) = pkt.subchannel
            {
                self.reliable_state ^= 1 << sub;
            }
            for s in &pkt.streams {
                self.take(&s.bits, s.reliable)?;
            }
        }
        if !rng.chance(line.up) {
            let tick = if self.asking { -1 } else { self.frames.back().map_or(-1, |t| *t as i32) };
            let header = OutHeader {
                sequence: self.seq,
                ack: self.rx.in_seq,
                challenge: self.challenge,
                reliable_state: self.reliable_state,
            };
            let packet = netchan::build_packet(&header, None, Some(&messages::tick(tick)));
            relay.hub().datagram(self.addr, &packet, Instant::now());
        }
        self.seq += 1;
        Ok(())
    }

    /// Takes one stream of messages, reliable or not. An error is what a game client stops or
    /// crashes on.
    fn take(&mut self, bits: &BitBuf, reliable: bool) -> Result<(), String> {
        let entities = self.own.dec.entities(bits.bytes());
        let tick = self.own.dec.frame_tick(bits.bytes());
        if entities.is_some() {
            self.took.push_back(format!("{tick:?} {entities:?}{}", if reliable { " reliably" } else { "" }));
            if self.took.len() > 12 {
                self.took.pop_front();
            }
        }
        if let Some(Entities::Delta(base)) = entities
            && !self.asking
            && !self.frames.contains(&base)
        {
            return Err(format!("a delta to {tick:?} from {base}, the client has {:?}", self.frames));
        }
        // Its baseline table as a game keeps it: a change that names an entry past the end adds
        // it at the end, and one for an entry it has leaves the name as it is.
        let (entries, classes) = self.own.dec.baselines_asked_for_tests(bits.bytes());
        for (i, text) in entries {
            if usize::from(i) > self.baselines.len() {
                return Err(format!(
                    "a table change names baseline {i} ({text:?}), the client has {}: it lacks a change before this one",
                    self.baselines.len()
                ));
            }
            if usize::from(i) == self.baselines.len() {
                self.baselines.push(text.ok_or_else(|| format!("baseline {i} is new and has no name"))?);
            }
        }
        // Waiting for a full update, it passes over a delta's entities, not its table changes.
        if self.asking && matches!(entities, Some(Entities::Delta(_))) {
            return Ok(());
        }
        if let Some(class) = classes.iter().find(|c| !self.baselines.contains(&c.to_string())) {
            return Err(format!("an entity of class {class} at {tick:?}, the client has no baseline for it"));
        }
        let errors = self.own.dec.parse_errors();
        let life = self.own.dec.feed(bits.bytes(), bits.nbits());
        if life.lost_frame || self.own.dec.parse_errors() > errors || self.own.dec.panicked() {
            return Err(format!("the client cannot read the stream of {tick:?} ({entities:?})"));
        }
        let effects = life
            .spans
            .iter()
            .filter(|s| matches!(u32::from(s.id), SVC_TEMPENTITIES | SVC_SOUNDS | SVC_ENTITYMESSAGE | SVC_BSPDECAL))
            .count();
        if effects > 0 && !life.spans.iter().any(|s| u32::from(s.id) == SVC_PACKETENTITIES) {
            return Err(format!("{effects} sounds or effects with no entities, at {tick:?}"));
        }
        match (entities, tick) {
            (Some(Entities::Full), Some(tick)) => {
                self.frames.clear();
                self.frames.push_back(tick);
                self.asking = false;
                self.fulls += 1;
            }
            (Some(Entities::Delta(base)), Some(tick)) => {
                self.frames.retain(|t| *t >= base);
                self.frames.push_back(tick);
                if self.frames.len() > CLIENT_FRAMES {
                    self.frames.pop_front();
                }
                self.deltas += 1;
            }
            _ => {}
        }
        Ok(())
    }
}

/// The first and last frame ticks of the demo at `path`.
fn span_of(path: &std::path::Path) -> (u32, u32) {
    let mut c = Cursor::open_detached(path).unwrap();
    let (mut first, mut last) = (None, 0);
    loop {
        match c.next_tick() {
            Some(NOT_A_FRAME) => c.skip_next(),
            Some(_) => {
                drop(c.decode());
                last = c.dec.server_tick();
                first.get_or_insert(last);
            }
            None => return (first.unwrap_or(last), last),
        }
    }
}

/// Plays the demo at `path` to a [`GameClient`] for `turns`, with what `seed` picks happening on
/// the way. The error names what the client could not take, and when.
#[allow(clippy::too_many_lines, reason = "one loop: what happens, a step, the client's turn")]
fn fuzz(path: &std::path::Path, span: (u32, u32), seed: u64, turns: usize) -> Result<(usize, usize), String> {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut b = bench_with_one_in();
    b.client_state().set_phase(Phase::WaitingFull, Instant::now());
    let mut c = Cursor::open_detached(path).unwrap();
    while !c.started {
        match c.next_tick() {
            Some(NOT_A_FRAME) => c.skip_next(),
            Some(_) => drop(c.decode()),
            None => panic!("the demo ended"),
        }
    }
    // The client signed on just now: it has the tables as they are here.
    let baselines = c.dec.table_names_for_tests("instancebaseline").unwrap_or_default();
    let (lo, hi) = (span.0 + 20, span.1.saturating_sub(200).max(span.0 + 40));
    let (relay, c, mut want) = relay_playing(&mut b, c, lo);
    relay.hub().start_playing();
    let mut p = Player::new(&relay);
    p.cur = Some(c);
    let mut client = GameClient::new(&b, path);
    client.baselines = baselines.into_values().map(Option::unwrap_or_default).collect();
    let mut line = Line { down: 0.0, up: 0.0, reorder: 0.0 };
    let mut log: VecDeque<String> = VecDeque::new();
    let note = |log: &mut VecDeque<String>, turn: usize, what: String| {
        log.push_back(format!("{turn}: {what}"));
        if log.len() > 30 {
            log.pop_front();
        }
    };
    let (mut storm, mut paused_for) = (0, 0);
    for turn in 0..turns {
        let now = Instant::now();
        if storm > 0 || rng.one_in(60) {
            storm = if storm > 0 {
                storm - 1
            } else if rng.one_in(4) {
                rng.next() % 6
            } else {
                0
            };
            want.tick = lo + (rng.next() % u64::from(hi - lo)) as u32;
            want.at = now;
            note(&mut log, turn, format!("seek {}", want.tick));
        }
        if rng.one_in(150) && !want.paused {
            want.paused = true;
            paused_for = 2 + rng.next() % 6;
            note(&mut log, turn, "pause".into());
        } else if want.paused {
            paused_for -= 1;
            if paused_for == 0 {
                want.paused = false;
                want.at = now;
                note(&mut log, turn, "play".into());
            }
        }
        if rng.one_in(300) {
            client.asking = true;
            note(&mut log, turn, "the client asks for a full update".into());
        }
        if rng.one_in(120) {
            line = Line {
                down: rng.pick(&[0.0, 0.0, 0.03, 0.1, 0.3]),
                up: rng.pick(&[0.0, 0.0, 0.05, 0.5]),
                reorder: rng.pick(&[0.0, 0.0, 0.2]),
            };
            note(&mut log, turn, format!("{line:?}"));
        }
        if rng.one_in(40) {
            // Time passes: an unacked full update is overdue, a request for one is a new one.
            let late = now.checked_sub(Duration::from_secs(2)).unwrap();
            for c in relay.hub().clients.values_mut() {
                c.keyed = c.keyed.map(|_| late);
                c.since = late;
            }
            note(&mut log, turn, "two seconds pass".into());
        }
        // Playback goes on to the next frame, with no clock to wait for.
        if !want.paused
            && let Some(cur) = &mut p.cur
        {
            match cur.next_tick() {
                Some(next) if next != NOT_A_FRAME && next > i64::from(want.tick) && next < i64::from(hi) => {
                    want.tick = next as u32;
                    want.at = now;
                }
                Some(next) if next >= i64::from(hi) => {
                    want.tick = lo;
                    want.at = now;
                    note(&mut log, turn, "back to the start".into());
                }
                _ => {}
            }
        }
        p.step(&want).map_err(|e| format!("seed {seed} turn {turn}: the player: {e}"))?;
        relay.hub().service(Instant::now());
        if std::env::var("STVTF_FUZZ_TRACE").is_ok() && turn < 60 {
            let hub = relay.hub();
            let c = hub.clients.values().next().unwrap();
            eprintln!(
                "{turn}: want {} cur {:?} relay {:?} acked {:?} keyed {} rel {} sent {:?} | client {:?} asking {}",
                want.tick,
                p.cur.as_ref().map(Cursor::tick),
                c.phase,
                c.acked,
                c.keyed.is_some(),
                c.sending_reliably(),
                c.frames,
                client.frames,
                client.asking
            );
        }
        if let Err(e) = client.turn(&b, &relay, line, &mut rng) {
            let hub = relay.hub();
            let c = hub.clients.values().next().unwrap();
            return Err(format!(
                "seed {seed} turn {turn} of {}: {e}\nit took {:?}\nthe relay has it {:?}, acked {:?}, keyed {}, sent {:?}\n{}",
                path.display(),
                client.took,
                c.phase,
                c.acked,
                c.keyed.is_some(),
                c.frames.iter().rev().take(6).collect::<Vec<_>>(),
                log.iter().cloned().collect::<Vec<_>>().join("\n")
            ));
        }
    }
    if client.deltas <= turns / 20 {
        let hub = relay.hub();
        let c = hub.clients.values().next().unwrap();
        return Err(format!(
            "seed {seed} of {}: only {} deltas and {} full updates\nit took {:?}\nthe relay has it {:?}, acked {:?}, keyed {}, {} lost, reliable data waiting {}\n{}",
            path.display(),
            client.deltas,
            client.fulls,
            client.took,
            c.phase,
            c.acked,
            c.keyed.is_some(),
            c.keys_lost,
            c.sending_reliably(),
            log.iter().cloned().collect::<Vec<_>>().join("\n")
        ));
    }
    Ok((client.fulls, client.deltas))
}

/// Runs seeds `from..to` over the demo at `path`, and panics on the first the client could not
/// follow.
fn fuzz_seeds(path: &std::path::Path, seeds: std::ops::Range<u64>, turns: usize) {
    // `STVTF_FUZZ_DEMO` picks the demos whose name has it.
    if std::env::var("STVTF_FUZZ_DEMO").is_ok_and(|d| !path.to_string_lossy().contains(&d)) {
        return;
    }
    let span = span_of(path);
    // Too short to seek in (a capture that ends as its map loads).
    if span.1 - span.0 < 600 {
        eprintln!("{}: skipped, {} ticks", path.display(), span.1 - span.0);
        return;
    }
    for seed in seeds {
        match fuzz(path, span, seed, turns) {
            Ok((fulls, deltas)) => {
                assert!(
                    deltas > turns / 20,
                    "seed {seed} of {}: only {deltas} deltas and {fulls} full updates",
                    path.display()
                );
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// How many seeds and turns the long runs take: `STVTF_FUZZ="seeds turns [first seed]"`.
fn long_run() -> (std::ops::Range<u64>, usize) {
    let set = std::env::var("STVTF_FUZZ").unwrap_or_default();
    let mut n = set.split_whitespace().map(|n| n.parse::<u64>().unwrap());
    let (seeds, turns, first) = (n.next().unwrap_or(200), n.next().unwrap_or(3000), n.next().unwrap_or(1000));
    (first..first + seeds, turns as usize)
}

/// A test for each seed named, of `run`, in a module named for what they test: the harness runs
/// them side by side.
macro_rules! each_seed {
    ($(#[$doc:meta])* $name:ident, $run:expr, $($test:ident = $seed:literal),+) => {
        $(#[$doc])*
        mod $name {
            $(
                #[test]
                fn $test() {
                    let run: fn(std::ops::Range<u64>) = $run;
                    run($seed..$seed + 1);
                }
            )+
        }
    };
}

each_seed!(
    /// A game client on a line that loses, reorders and stalls follows a demo through seeks,
    /// pauses and full updates without ever being sent what it cannot take.
    a_game_client_on_a_bad_line_follows_a_demo_through_seeks_and_pauses,
    |seeds| super::fuzz_seeds(&crate::testing::fixture("pl_upward.dem"), seeds, 1500),
    seed_1 = 1,
    seed_2 = 2,
    seed_3 = 3,
    seed_4 = 4,
    seed_5 = 5,
    seed_6 = 6
);

/// A recording of a live server, made once for the tests that play it.
fn live_recording() -> &'static std::path::Path {
    static LIVE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    LIVE.get_or_init(|| {
        let opt = crate::Options { snapshot_hz: 0.0, ..crate::Options::default() };
        crate::demo::record_capture_for_tests("bots_cp_badlands.cap", &opt).1
    })
}

each_seed!(
    /// The same over a recording of a live server, whose frames build on one a few ticks back.
    a_game_client_on_a_bad_line_follows_a_live_recording,
    |seeds| super::fuzz_seeds(super::live_recording(), seeds, 1500),
    seed_1 = 1,
    seed_2 = 2,
    seed_3 = 3,
    seed_4 = 4,
    seed_5 = 5,
    seed_6 = 6
);
/// Many more seeds, by hand: `STVTF_FUZZ="500 4000" cargo test --release --lib model -- --ignored`.
#[test]
#[ignore = "a long fuzz run"]
fn a_game_client_follows_many_more_seeds() {
    let (seeds, turns) = long_run();
    // `STVTF_FUZZ_FILE` is a demo of your own, in place of the fixtures: a recording the rig kept.
    if let Ok(file) = std::env::var("STVTF_FUZZ_FILE") {
        return fuzz_seeds(std::path::Path::new(&file), seeds, turns);
    }
    let opt = crate::Options { snapshot_hz: 0.0, ..crate::Options::default() };
    fuzz_seeds(&crate::testing::fixture("pl_upward.dem"), seeds.clone(), turns);
    for cap in ["bots_cp_badlands.cap", "bots_map_change.cap", "bots_engineers.cap"] {
        fuzz_seeds(&crate::demo::record_capture_for_tests(cap, &opt).1, seeds.clone(), turns);
    }
    for demo in ["pov_koth_viaduct.dem", "tc_hydro.dem", "pass_stadium.dem"] {
        fuzz_seeds(&crate::testing::fixture(demo), seeds.clone(), turns);
    }
}
