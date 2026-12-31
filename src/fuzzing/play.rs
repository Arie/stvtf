//! Entry points over a demo file: its checkpoints, and a relay's clients handed over with one.

use std::path::PathBuf;

use crate::net::bits::{BitReader, BitWriter};
use crate::net::messages::{NET_TICK, TYPE_BITS};
use crate::{demo as dem, relay};

/// How many packets after the signon [`base_demo`] keeps.
const BASE_PACKETS: usize = 60;
const TICK_BITS: usize = 32;
/// Bytes of an input that say what becomes of one packet: what, and a tick.
const OP_LEN: usize = 5;

/// The start of a real demo, taken apart so that [`index`] can put it together otherwise.
pub struct BaseDemo {
    /// The header and the signon.
    start: Vec<u8>,
    /// The packets after it, and of a frame how many bytes of messages it ends in.
    packets: Vec<(Vec<u8>, Option<usize>)>,
    /// Where the demo is written for the code that reads a file: one per process.
    path: PathBuf,
}

/// Takes the demo in `demo_bytes` apart; its class tables must be the current build's.
pub fn base_demo(demo_bytes: &[u8]) -> BaseDemo {
    let mut r =
        dem::Reader::new(std::io::Cursor::new(demo_bytes)).expect("internal error: the base demo does not read");
    let (mut start, mut packets, mut at) = (None, Vec::new(), dem::HEADER_LEN);
    while packets.len() < BASE_PACKETS {
        let Ok(dem::Next::Packet(p)) = r.next_packet() else { break };
        let end = r.position() as usize;
        let frame = match &p {
            dem::Packet::Message { data, .. } => Some(data.len()),
            _ => None,
        };
        if frame.is_some() && start.is_none() {
            start = Some(demo_bytes[..at].to_vec());
        }
        if start.is_some() {
            packets.push((demo_bytes[at..end].to_vec(), frame));
        }
        at = end;
    }
    let path = std::env::temp_dir().join(format!("stvtf-fuzz-{}.dem", std::process::id()));
    BaseDemo { start: start.expect("internal error: the base demo has no frame"), packets, path }
}

impl BaseDemo {
    /// The whole of it, as a file.
    fn written(&self) -> &std::path::Path {
        let whole: Vec<u8> = self.packets.iter().fold(self.start.clone(), |all, (p, _)| [all, p.clone()].concat());
        std::fs::write(&self.path, whole).expect("internal error: cannot write the demo");
        &self.path
    }
}

/// A frame `packet` ending in `len` bytes of messages, the first a `net_Tick`, saying `tick`.
fn with_tick(packet: &[u8], len: usize, tick: u32) -> Vec<u8> {
    let (head, data) = packet.split_at(packet.len() - len);
    if BitReader::new(data).read_bits(TYPE_BITS).ok() != Some(NET_TICK) || data.len() * 8 < TYPE_BITS + TICK_BITS {
        return packet.to_vec();
    }
    let mut w = BitWriter::new();
    w.write_bits(NET_TICK, TYPE_BITS);
    w.write_bits(tick, TICK_BITS);
    w.write_range(data, TYPE_BITS + TICK_BITS..data.len() * 8);
    [head, &w.into_bytes()[..len]].concat()
}

/// A demo that reads, with hostile ticks: the first two bytes say how often a checkpoint is made
/// and how many are kept, then [`OP_LEN`] bytes per packet of `base` say whether it stays, goes,
/// comes twice, or (a frame) says another tick. The demo ends where the input does. Its
/// checkpoints must stay within their caps (see `relay::play::index`).
pub fn index(base: &BaseDemo, data: &[u8]) {
    super::pass_parser_panics();
    let Some(([every, most], ops)) = data.split_first_chunk::<2>() else { return };
    let mut demo = base.start.clone();
    for ((packet, frame), op) in base.packets.iter().zip(ops.chunks_exact(OP_LEN)) {
        let tick = u32::from_le_bytes([op[1], op[2], op[3], op[4]]);
        match (op[0] % 4, frame) {
            (1, Some(len)) => demo.extend(with_tick(packet, *len, tick)),
            (2, _) => {}
            (3, _) => demo.extend([packet.as_slice(), packet].concat()),
            _ => demo.extend(packet),
        }
    }
    std::fs::write(&base.path, demo).expect("internal error: cannot write the demo");
    relay::play_fuzz::index(&base.path, 1 + u32::from(*every), 1 + usize::from(most % 16));
}

/// Inputs for [`index`]: the demo as it is, with ticks that leap, and with ticks going back. A
/// checkpoint every 8 ticks and 4 kept: each is slow to make in a fuzz build.
pub fn index_seeds(base: &BaseDemo) -> Vec<Vec<u8>> {
    let ops = |op: fn(u32) -> (u8, u32)| {
        let ops = (0..base.packets.len() as u32).map(op);
        [7, 3].into_iter().chain(ops.flat_map(|(what, tick)| [&[what][..], &tick.to_le_bytes()].concat())).collect()
    };
    vec![
        ops(|_| (0, 0)),
        ops(|n| (1, n.wrapping_mul(1 << 24))),
        ops(|n| (u8::from(n % 2 == 0), 5)),
        ops(|n| (u8::from(n % 3 == 0), if n % 2 == 0 { u32::MAX } else { 0 })),
    ]
}

/// Any ticks, and a checkpoint of any size at each that is due: the first bytes say how often
/// one is made, and how many and how many bytes are kept; then six bytes per frame, its tick and
/// its checkpoint's size. The caps must hold (see `relay::play::index`).
pub fn index_pace(data: &[u8]) {
    let Some(([every, most, bytes_lo, bytes_hi], frames)) = data.split_first_chunk::<4>() else { return };
    let most_bytes = usize::from(u16::from_le_bytes([*bytes_lo, *bytes_hi]));
    let frames = frames
        .chunks_exact(6)
        .map(|f| (u32::from_le_bytes([f[0], f[1], f[2], f[3]]), usize::from(u16::from_le_bytes([f[4], f[5]]))));
    relay::play_fuzz::pace(frames, 1 + u32::from(*every), 1 + usize::from(*most), most_bytes);
}

/// A relay process's handover, as JSON with any content, taken in by the next (see
/// `relay::fuzz_bench::take_over`); playback goes on in `base`.
pub fn handover(base: &BaseDemo, data: &[u8]) {
    static WRITTEN: std::sync::Once = std::sync::Once::new();
    super::pass_parser_panics();
    WRITTEN.call_once(|| {
        base.written();
    });
    relay::take_over(data, &base.path);
}

/// Inputs for [`handover`]: a client handed over with a checkpoint of `base`, with none, and with
/// packet sequences at the ends of what they can be.
pub fn handover_seeds(base: &BaseDemo) -> Vec<Vec<u8>> {
    let whole = relay::handover_seed(base.written());
    let mut bare: serde_json::Value = serde_json::from_slice(&whole).expect("internal error: the seed is not JSON");
    bare["played"]["checkpoint"] = serde_json::Value::Null;
    let mut far = bare.clone();
    far["clients"][0]["out_seq"] = i32::MAX.into();
    far["clients"][0]["in_seq"] = i32::MIN.into();
    vec![whole, bare.to_string().into_bytes(), far.to_string().into_bytes()]
}
