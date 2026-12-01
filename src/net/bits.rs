//! LSB-first bit reader and writer, matching Valve's `bf_read` / `bf_write`.

use std::ops::Range;

use crate::Result;
use crate::error::bail;

/// A bit stream packed from bit 0: `bytes` holds exactly `nbits` bits, the last byte
/// possibly partial, its bits past the end zero. Only `BitWriter`, `slice`, `read_remaining`
/// and the constructors here build one, which keeps the two fields consistent.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct BitBuf {
    bytes: Vec<u8>,
    nbits: usize,
}

impl BitBuf {
    /// Whole bytes as a bit stream.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        let nbits = bytes.len() * 8;
        BitBuf { bytes, nbits }
    }

    /// What a `bitbuffer::BitWriteStream` wrote: `nbits` bits into `bytes`.
    pub(crate) fn from_stream(bytes: Vec<u8>, nbits: usize) -> Self {
        debug_assert_eq!(bytes.len(), nbits.div_ceil(8), "bytes for {nbits} bits");
        debug_assert!(nbits.is_multiple_of(8) || bytes[nbits / 8] >> (nbits % 8) == 0, "zeros past the end");
        BitBuf { bytes, nbits }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn nbits(&self) -> usize {
        self.nbits
    }
}

#[derive(Debug)]
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    pub fn at(data: &'a [u8], pos: usize) -> Self {
        BitReader { data, pos }
    }

    /// The current bit position.
    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn bits_left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    pub fn read_bits(&mut self, n: usize) -> Result<u32> {
        if n > 32 || n > self.bits_left() {
            bail!("cannot read {n} bits: past the end");
        }
        let val = word_at(self.data, self.pos) & ((1 << n) - 1);
        self.pos += n;
        Ok(val as u32)
    }

    pub fn read_bit(&mut self) -> Result<bool> {
        Ok(self.read_bits(1)? == 1)
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_bits(8)? as u8)
    }

    pub fn read_i32(&mut self) -> Result<i32> {
        Ok(self.read_bits(32)? as i32)
    }

    pub fn skip(&mut self, n: usize) -> Result<()> {
        if n > self.bits_left() {
            bail!("cannot skip {n} bits: past the end");
        }
        self.pos += n;
        Ok(())
    }

    /// The bits in `range`, repacked to start at bit 0.
    pub fn slice(data: &'a [u8], range: Range<usize>) -> BitBuf {
        let mut bytes = Vec::new();
        append_bits(&mut bytes, data, range.clone());
        BitBuf { bytes, nbits: range.len() }
    }

    pub fn read_varint32(&mut self) -> Result<u32> {
        let mut result: u32 = 0;
        for shift in (0..35).step_by(7) {
            let b = self.read_u8()?;
            result |= u32::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(result);
            }
        }
        bail!("cannot read a varint32: too long")
    }

    pub fn read_string(&mut self, max: usize) -> Result<String> {
        let mut out = Vec::new();
        while out.len() < max {
            let c = self.read_u8()?;
            if c == 0 {
                break;
            }
            out.push(c);
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    pub fn read_bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        if n.checked_mul(8).is_none_or(|bits| bits > self.bits_left()) {
            bail!("cannot read {n} bytes: past the end");
        }
        let mut out = Vec::new();
        append_bits(&mut out, self.data, self.pos..self.pos + n * 8);
        self.pos += n * 8;
        Ok(out)
    }

    /// Every remaining bit, repacked to start at bit 0.
    pub fn read_remaining(&mut self) -> BitBuf {
        let nbits = self.bits_left();
        let buf = Self::slice(self.data, self.pos..self.pos + nbits);
        self.pos += nbits;
        buf
    }
}

/// The 57 or more bits of `data` from bit `pos` on, zeros past its end.
#[inline]
fn word_at(data: &[u8], pos: usize) -> u64 {
    let at = pos >> 3;
    let word = if let Some(w) = data.get(at..at + 8) {
        u64::from_le_bytes(w.try_into().unwrap_or_default())
    } else {
        let mut w = [0u8; 8];
        let rest = data.get(at..).unwrap_or_default();
        w[..rest.len()].copy_from_slice(rest);
        u64::from_le_bytes(w)
    };
    word >> (pos & 7)
}

/// Appends the bits of `data` in `range` to `out`, packed from bit 0 of a new byte, the bits
/// past the range in the last byte zero. Bits past the end of `data` are zeros.
fn append_bits(out: &mut Vec<u8>, data: &[u8], range: Range<usize>) {
    let nbytes = range.len().div_ceil(8);
    let at = range.start >> 3;
    let end = out.len() + nbytes;
    if range.start.is_multiple_of(8) {
        out.extend_from_slice(data.get(at..data.len().min(at + nbytes)).unwrap_or_default());
    } else {
        let shift = range.start & 7;
        out.reserve(nbytes);
        // Seven bytes from each eight read, while eight are there.
        let mut i = 0;
        while i + 7 <= nbytes
            && let Some(w) = data.get(at + i..at + i + 8)
        {
            let w = u64::from_le_bytes(w.try_into().unwrap_or_default()) >> shift;
            out.extend_from_slice(&w.to_le_bytes()[..7]);
            i += 7;
        }
        while i < nbytes {
            out.push(word_at(data, range.start + i * 8) as u8);
            i += 1;
        }
    }
    out.resize(end, 0);
    if !range.len().is_multiple_of(8) {
        out[end - 1] &= (1u8 << (range.len() % 8)) - 1;
    }
}

#[derive(Debug, Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    nbits: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write_bits(&mut self, val: u32, n: usize) {
        debug_assert!(n <= 32, "write_bits({n})");
        let used = self.nbits & 7;
        let val = (u64::from(val) & ((1 << n) - 1)) << used;
        let bytes = val.to_le_bytes();
        // The low byte goes into the last one when that has room.
        let from = usize::from(used > 0);
        if used > 0
            && let Some(last) = self.bytes.last_mut()
        {
            *last |= bytes[0];
        }
        self.nbits += n;
        let grow = self.nbits.div_ceil(8) - self.bytes.len();
        self.bytes.extend_from_slice(&bytes[from..from + grow]);
    }

    pub fn write_bit(&mut self, b: bool) {
        self.write_bits(u32::from(b), 1);
    }

    pub fn write_u8(&mut self, v: u8) {
        self.write_bits(u32::from(v), 8);
    }

    pub fn write_i32(&mut self, v: i32) {
        self.write_bits(v as u32, 32);
    }

    pub fn write_bytes(&mut self, data: &[u8]) {
        self.write_range(data, 0..data.len() * 8);
    }

    pub fn write_string(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
        self.write_u8(0);
    }

    /// Appends all bits of another stream.
    pub fn write_buf(&mut self, buf: &BitBuf) {
        self.write_range(&buf.bytes, 0..buf.nbits);
    }

    /// Appends the bits of `data` in `range`, which must lie within it.
    pub(crate) fn write_range(&mut self, data: &[u8], range: Range<usize>) {
        // Up to a byte boundary a few bits at a time, then whole bytes.
        let used = self.nbits & 7;
        let lead = if used == 0 { 0 } else { (8 - used).min(range.len()) };
        if lead > 0 {
            self.write_bits(word_at(data, range.start) as u32 & ((1 << lead) - 1), lead);
        }
        let rest = range.start + lead..range.end;
        self.nbits += rest.len();
        append_bits(&mut self.bytes, data, rest);
    }

    pub fn write_varint32(&mut self, mut v: u32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                self.write_u8(b | 0x80);
            } else {
                self.write_u8(b);
                return;
            }
        }
    }

    pub fn nbits(&self) -> usize {
        self.nbits
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn finish(self) -> BitBuf {
        BitBuf { bytes: self.bytes, nbits: self.nbits }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_mixed_widths() {
        let mut w = BitWriter::new();
        w.write_bits(5, 3);
        w.write_bit(true);
        w.write_i32(-12345);
        w.write_varint32(300);
        w.write_string("hello");
        w.write_bits(0x2abcd, 18);
        let bytes = w.into_bytes();
        let mut r = BitReader::new(&bytes);
        assert_eq!(r.read_bits(3).unwrap(), 5);
        assert!(r.read_bit().unwrap());
        assert_eq!(r.read_i32().unwrap(), -12345);
        assert_eq!(r.read_varint32().unwrap(), 300);
        assert_eq!(r.read_string(64).unwrap(), "hello");
        assert_eq!(r.read_bits(18).unwrap(), 0x2abcd);
    }

    #[test]
    fn lsb_first_layout() {
        let mut w = BitWriter::new();
        w.write_bits(1, 1);
        w.write_bits(0b101, 3);
        assert_eq!(w.into_bytes(), vec![0b1011]);
    }

    #[test]
    fn read_remaining_realigns() {
        let mut w = BitWriter::new();
        w.write_bits(0b101, 3);
        w.write_u8(0xAB);
        w.write_u8(0xCD);
        w.write_bits(0b11, 2);
        let bytes = w.into_bytes();
        let mut r = BitReader::at(&bytes, 3);
        let rest = r.read_remaining();
        let out = rest.bytes();
        assert_eq!(rest.nbits(), bytes.len() * 8 - 3);
        assert_eq!(out[0], 0xAB);
        assert_eq!(out[1], 0xCD);
        assert_eq!(out[2] & 0b11, 0b11);
    }

    #[test]
    fn past_end_errors() {
        let data = [0xffu8];
        let mut r = BitReader::new(&data);
        assert!(r.read_bits(9).is_err());
        assert_eq!(r.read_bits(8).unwrap(), 0xff);
        assert!(r.read_bit().is_err());
        assert!(BitReader::new(&data).read_bytes(usize::MAX).is_err(), "no overflow in the length check");
    }

    /// Bit `i` of `data`.
    fn bit(data: &[u8], i: usize) -> bool {
        data[i / 8] >> (i % 8) & 1 == 1
    }

    #[test]
    fn whole_words_match_a_bit_at_a_time() {
        let data: Vec<u8> = (0..40u32).map(|i| (i.wrapping_mul(0x9e37_79b9) >> 13) as u8).collect();
        for lead in 0..9 {
            for start in [0, 1, 5, 8, 13] {
                for len in [0, 1, 7, 8, 9, 31, 32, 33, 56, 57, 64, 100, 200] {
                    let range = start..start + len;
                    let mut w = BitWriter::new();
                    w.write_bits(0x1ff, lead);
                    w.write_range(&data, range.clone());
                    let got = w.finish();
                    let mut want = BitWriter::new();
                    want.write_bits(0x1ff, lead);
                    for i in range.clone() {
                        want.write_bit(bit(&data, i));
                    }
                    assert_eq!(got, want.finish(), "lead {lead}, range {range:?}");
                    let sliced = BitReader::slice(&data, range.clone());
                    assert_eq!(sliced.nbits(), len);
                    assert!((0..len).all(|i| bit(sliced.bytes(), i) == bit(&data, start + i)));
                    let mut r = BitReader::at(&data, start);
                    for n in [len.min(32), len.saturating_sub(32).min(32)] {
                        let v = r.read_bits(n).unwrap();
                        let at = r.pos() - n;
                        assert!((0..n).all(|i| (v >> i & 1 == 1) == bit(&data, at + i)), "read {n} at {at}");
                    }
                }
            }
        }
        let mut r = BitReader::at(&data, 3);
        let bytes = r.read_bytes(20).unwrap();
        assert!((0..160).all(|i| bit(&bytes, i) == bit(&data, 3 + i)));
        assert_eq!(r.read_remaining(), BitReader::slice(&data, 163..data.len() * 8));
    }

    #[test]
    fn write_buf_appends_unaligned() {
        let mut a = BitWriter::new();
        a.write_bits(0b101, 3);
        let mut w = BitWriter::new();
        w.write_bit(true);
        w.write_buf(&a.finish());
        let b = w.finish();
        assert_eq!(b.nbits(), 4);
        assert_eq!(b.bytes(), &[0b1011]);
    }
}
