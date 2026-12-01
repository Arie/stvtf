//! Entry points for the benchmarks in `benches/`, which reach types that are not part of the API.

use std::ops::Range;

use crate::net::bits::{BitReader, BitWriter};
pub use crate::relay::bench::{Frames, Relay};

/// The path of a test fixture.
pub fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures")).join(name)
}

/// Reads `data` from bit `start` to its end, `widths` bits at a time in turn: the values xored.
pub fn read_bits(data: &[u8], start: usize, widths: &[usize]) -> u32 {
    let mut r = BitReader::at(data, start);
    let mut out = 0;
    for &n in widths.iter().cycle() {
        let Ok(v) = r.read_bits(n) else { break };
        out ^= v;
    }
    out
}

/// Reads `n` bytes from bit `start`: the last.
pub fn read_bytes(data: &[u8], start: usize, n: usize) -> u8 {
    BitReader::at(data, start).read_bytes(n).expect("bytes to read")[n - 1]
}

/// Every bit of `data` from bit `start`, repacked: its size in bytes.
pub fn read_remaining(data: &[u8], start: usize) -> usize {
    BitReader::at(data, start).read_remaining().bytes().len()
}

/// The bits of `data` in `range`, repacked: its size in bytes.
pub fn slice(data: &[u8], range: Range<usize>) -> usize {
    BitReader::slice(data, range).bytes().len()
}

/// Writes each value with its width: the bytes written.
pub fn write_bits(values: &[(u32, usize)]) -> usize {
    let mut w = BitWriter::new();
    for &(v, n) in values {
        w.write_bits(v, n);
    }
    w.into_bytes().len()
}

/// Writes `lead` zero bits, then `data`: the bytes written.
pub fn write_bytes(lead: usize, data: &[u8]) -> usize {
    let mut w = BitWriter::new();
    w.write_bits(0, lead);
    w.write_bytes(data);
    w.into_bytes().len()
}

/// Writes `lead` zero bits, then the bits of `data` in `range`: the bytes written.
pub fn write_range(lead: usize, data: &[u8], range: Range<usize>) -> usize {
    let mut w = BitWriter::new();
    w.write_bits(0, lead);
    w.write_range(data, range);
    w.into_bytes().len()
}
