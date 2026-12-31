//! Entry points for the fuzz targets in `fuzz/`, which `cargo fuzz` builds with `cfg(fuzzing)`.
//! The parsers are private, and in any other build this module does not exist.

use std::borrow::Cow;
use std::sync::LazyLock;
use std::time::Instant;

use crate::decode::{Decoder, Tables};
use crate::net::bits::BitBuf;
use crate::net::handshake;
use crate::net::netchan::{self, FLAG_CHALLENGE, FLAG_RELIABLE, Kind};
use crate::net::receiver::Receiver;
use crate::{capture, decode, demo as dem, relay};

mod play;

pub use self::play::{BaseDemo, base_demo, handover, handover_seeds, index, index_pace, index_seeds};

const CHALLENGE: u32 = 7;
/// In a piece's first byte: the piece goes as it is, not sealed around the rest.
const RAW: u8 = 1;
/// In a piece's first byte: the sealed packet is reliable.
const RELIABLE: u8 = 2;
/// The header [`sealed`] puts before the body: up to `reliable_state`, then the challenge.
const SEALED_HEADER: usize = netchan::HEADER_MIN + size_of::<u32>();

/// Leaves a panic in the demo parser (a dependency) to the guards that turn it into an error:
/// libFuzzer's hook would abort on it. Only a panic elsewhere goes on to that hook.
pub fn pass_parser_panics() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let abort = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let file = info.location().map_or("", |l| l.file());
            if !file.contains("tf-demo-parser") && !file.contains("bitbuffer") {
                abort(info);
            }
        }));
    });
}

/// Splits an input into pieces, each led by its length, so that one input can be many packets.
fn pieces(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let (len, rest) = data.split_first_chunk::<2>()?;
        let len = usize::from(u16::from_le_bytes(*len)).min(rest.len());
        let (piece, rest) = rest.split_at(len);
        data = rest;
        Some(piece)
    })
}

/// A channel packet around `body`, with a checksum and challenge that pass, numbered `sequence`.
fn sealed(challenge: u32, sequence: i32, reliable: bool, body: &[u8]) -> Vec<u8> {
    let mut p = sequence.to_le_bytes().to_vec();
    p.extend_from_slice(&[0; 4]);
    p.push(FLAG_CHALLENGE | if reliable { FLAG_RELIABLE } else { 0 });
    p.extend_from_slice(&[0; 3]);
    p.extend_from_slice(&challenge.to_le_bytes());
    p.extend_from_slice(body);
    netchan::reseal(&mut p);
    p
}

/// The packet a piece stands for: itself, or the rest of it sealed as packet `sequence`.
fn packet(challenge: u32, sequence: i32, piece: &[u8]) -> Cow<'_, [u8]> {
    match piece.split_first() {
        Some((&kind, body)) if kind & RAW == 0 => Cow::Owned(sealed(challenge, sequence, kind & RELIABLE != 0, body)),
        _ => Cow::Borrowed(piece),
    }
}

/// Connectionless packets: what a watch reads while connecting, and what a relay reads from its
/// clients.
pub fn out_of_band(data: &[u8]) {
    let _ = handshake::parse_from_client(data);
    let _ = handshake::parse_challenge(data, 0);
    let _ = handshake::parse_a2s_version(data);
}

/// Any packets, raw or sealed to pass the checksum: joining, inflating and reliable transfers.
pub fn channel(data: &[u8]) {
    let mut rx = Receiver::new(Some(CHALLENGE));
    let now = Instant::now();
    for (n, piece) in pieces(data).enumerate() {
        let _ = rx.feed(&packet(CHALLENGE, n as i32 + 1, piece), now);
    }
}

/// What a client sends a relay in its channel.
pub fn client_messages(data: &[u8]) {
    let _ = relay::client_messages(&BitBuf::from_bytes(data.to_vec()));
}

/// Any packets at a relay with one client in, which is what anyone on the internet can do.
pub fn relay_hub(data: &[u8]) {
    let mut bench = relay::FuzzBench::new();
    for (n, piece) in pieces(data).enumerate() {
        bench.datagram(&packet(bench.challenge(), n as i32 + 1, piece));
    }
    bench.service();
}

static TABLES: LazyLock<Tables> =
    LazyLock::new(|| crate::builds::tables(crate::builds::CURRENT, None).expect("internal error: no tables built in"));

/// Message streams into a new decoder, as they come out of a channel.
pub fn decoder(data: &[u8]) {
    pass_parser_panics();
    let mut decoder =
        Decoder::new(&TABLES, crate::DEFAULT_SNAPSHOT_HZ).expect("internal error: the built-in tables do not decode");
    for piece in pieces(data) {
        let _ = decoder.feed(piece, piece.len() * 8);
    }
}

/// A demo file: its header and packets, the data tables in them, and the decoder over it all.
/// What is in a frame is the `decoder` target's.
pub fn demo(data: &[u8]) {
    pass_parser_panics();
    let _ = decode::demo_file(data, crate::DEFAULT_SNAPSHOT_HZ, &mut |_| {});
    let _ = Tables::from_demo_bytes(data);
    if let Ok(mut reader) = dem::Reader::new(std::io::Cursor::new(data)) {
        while let Ok(dem::Next::Packet(_)) = reader.next_packet() {}
    }
}

/// A demo packet is a seed of its own up to this size.
const SMALL_PACKET: usize = 2048;
/// How many of a demo's first packets are looked at for seeds.
const SEED_PACKETS: usize = 80;

/// Inputs for [`demo`] from a real demo: its small packets, its start up to the data tables, and
/// a few of its data tables alone. Each is a demo with the real header; a whole demo is too long
/// to change a byte at a time.
pub fn demo_seeds(demo_bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut r =
        dem::Reader::new(std::io::Cursor::new(demo_bytes)).expect("internal error: the seed demo does not read");
    let header = &demo_bytes[..dem::HEADER_LEN];
    let (mut small, mut seeds) = (header.to_vec(), Vec::new());
    let mut at = dem::HEADER_LEN;
    for _ in 0..SEED_PACKETS {
        let Ok(dem::Next::Packet(p)) = r.next_packet() else { break };
        let end = r.position() as usize;
        if end - at <= SMALL_PACKET {
            small.extend_from_slice(&demo_bytes[at..end]);
            seeds.push([header, &demo_bytes[at..end]].concat());
        }
        if matches!(p, dem::Packet::DataTables { .. }) {
            seeds.push(demo_bytes[..end].to_vec());
        }
        at = end;
    }
    seeds.push(small);
    let tables = Tables::from_demo_bytes(demo_bytes).expect("internal error: the seed demo has no data tables");
    seeds.push([header, &tables.few_as_packet()].concat());
    seeds
}

/// Inputs for [`channel`] and [`decoder`] from a real capture: the fuzzer starts from traffic that
/// gets far, not from nothing. Returns `(channel, decoder)`.
pub fn seeds(capture_bytes: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let records = capture::read(capture_bytes).expect("internal error: the seed capture does not read");
    let challenge = records[0].challenge().expect("internal error: the seed capture has no session first");
    let mut rx = Receiver::new(Some(challenge));
    let now = Instant::now();
    let prefixed = |p: &[u8]| {
        let len = u16::try_from(p.len()).unwrap_or(u16::MAX);
        [&len.to_le_bytes(), &p[..usize::from(len)]].concat()
    };
    let (mut channel, mut streams) = (Vec::new(), Vec::new());
    for r in records.iter().skip(1).filter(|r| r.kind == capture::Kind::Datagram as u8).take(400) {
        if netchan::classify(r.data) != Kind::InBand {
            continue;
        }
        // Without the header: `channel` seals the body with a checksum and challenge of its own.
        let body = netchan::decode_header(r.data).map_or(SEALED_HEADER, |h| h.body_offset).min(r.data.len());
        let reliable = netchan::decode_header(r.data).is_ok_and(|h| h.reliable());
        channel.push(prefixed(&[&[if reliable { RELIABLE } else { 0 }], &r.data[body..]].concat()));
        if let Some(got) = rx.feed(r.data, now) {
            for s in got.streams.iter().filter(|s| s.bits.nbits() >= 16) {
                streams.push(s.bits.bytes().to_vec());
            }
        }
    }
    // Packets in a row, for transfers of several.
    channel.push(channel.iter().take(30).flatten().copied().collect());
    // Every stream up to each point: entities need what came before them.
    let stream_seeds = (1..=streams.len())
        .step_by(20)
        .map(|n| streams[..n].iter().flat_map(|s| prefixed(s)).collect())
        .chain(streams.iter().map(|s| prefixed(s)))
        .collect();
    (channel, stream_seeds)
}
