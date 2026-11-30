//! Reliable subchannel region parsing and multi-fragment transfer reassembly.
//!
//! Region layout after the header when RELIABLE is set:
//!   ubit(3) subchannel, then per stream (0 = messages, 1 = files):
//!     bit data-follows; if set: bit multi;
//!       if multi: ubit(18) `start_fragment` | ubit(3) `num_fragments`
//!     if `start_fragment` == 0:
//!       single: bit compressed [-> ubit(26) size], varint32 nbytes
//!       multi:  bit `is_file` [-> ubit(32) id, string name], bit compressed [-> ubit(26)],
//!               ubit(26) nbytes
//!     `num_fragments` * 256 bytes (the last fragment trimmed)

use std::collections::BTreeMap;

use super::bits::BitReader;
use super::compress;
use crate::Result;
use crate::error::bail;

/// The netchannel's reliable subchannels, numbered in 3 bits.
pub const SUBCHANNEL_BITS: usize = 3;
pub const SUBCHANNELS: u8 = 1 << SUBCHANNEL_BITS;
pub const FRAGMENT_SIZE: usize = 256;
/// A multi-fragment block: the number of its first fragment and how many it carries.
pub const START_FRAGMENT_BITS: usize = 18;
pub const FRAGMENT_COUNT_BITS: usize = 3;
/// A file transfer's id and file name (`MAX_OSPATH`), skipped.
const TRANSFER_ID_BITS: usize = 32;
const MAX_FILE_NAME: usize = 260;
/// A transfer's sizes (`MAX_FILE_SIZE_BITS`).
pub const SIZE_BITS: usize = 26;
const MAX_TRANSFER: usize = 4 << 20;
/// Index of the message stream in `Reassembler::streams` (1 is the file stream).
const STREAM_MESSAGES: usize = 0;

#[derive(Debug, Default)]
struct Transfer {
    nbytes: usize,
    total_frags: usize,
    /// The fragments that came, by number: memory is taken for what was sent, not for the
    /// size declared.
    frags: BTreeMap<usize, Vec<u8>>,
    /// Declared size after decompression, for compressed transfers.
    uncompressed: Option<usize>,
}

impl Transfer {
    fn active(&self) -> bool {
        self.total_frags > 0
    }

    fn complete(&self) -> bool {
        self.active() && self.frags.len() == self.total_frags
    }

    /// The transfer's fragments joined, inflated if it came compressed. Leaves no transfer begun.
    fn take(&mut self) -> Result<Vec<u8>> {
        let done = std::mem::take(self);
        let mut out = Vec::with_capacity(done.nbytes);
        for frag in done.frags.values() {
            out.extend_from_slice(frag);
        }
        let Some(size) = done.uncompressed else { return Ok(out) };
        let inflated = compress::inflate_transfer(&out)?;
        if inflated.len() != size {
            bail!("cannot inflate a transfer to {size} bytes: got {}", inflated.len());
        }
        Ok(inflated)
    }
}

#[derive(Debug, Default)]
pub struct Reassembler {
    streams: [Transfer; 2],
}

#[derive(Debug)]
pub struct Region {
    pub subchannel: u8,
    /// Completed message-stream payloads (the file stream is discarded).
    pub completed: Vec<Vec<u8>>,
    /// Bit offset where the unreliable messages start.
    pub end_bit: usize,
}

pub fn latch_subchannel(data: &[u8], body_offset: usize) -> Option<u8> {
    BitReader::at(data, body_offset * 8).read_bits(SUBCHANNEL_BITS).ok().map(|v| v as u8)
}

impl Reassembler {
    pub fn feed(&mut self, data: &[u8], body_offset: usize) -> Result<Region> {
        let mut br = BitReader::at(data, body_offset * 8);
        let subchannel = br.read_bits(SUBCHANNEL_BITS)? as u8;
        let mut completed = Vec::new();
        for (idx, st) in self.streams.iter_mut().enumerate() {
            if !br.read_bit()? {
                continue;
            }
            if let Some(done) = read_block(&mut br, st)?
                && idx == STREAM_MESSAGES
            {
                completed.push(done);
            }
        }
        Ok(Region { subchannel, completed, end_bit: br.pos() })
    }
}

fn read_block(br: &mut BitReader<'_>, st: &mut Transfer) -> Result<Option<Vec<u8>>> {
    let multi = br.read_bit()?;
    let (start_frag, mut num_frags) = if multi {
        (br.read_bits(START_FRAGMENT_BITS)? as usize, br.read_bits(FRAGMENT_COUNT_BITS)? as usize)
    } else {
        (0, 0)
    };
    if start_frag == 0 {
        *st = Transfer::default();
        // Only a multi-fragment block can be a file, whose id and name come first.
        if multi && br.read_bit()? {
            br.read_bits(TRANSFER_ID_BITS)?;
            br.read_string(MAX_FILE_NAME)?;
        }
        if br.read_bit()? {
            st.uncompressed = Some(br.read_bits(SIZE_BITS)? as usize);
        }
        if multi {
            st.nbytes = br.read_bits(SIZE_BITS)? as usize;
        } else {
            st.nbytes = br.read_varint32()? as usize;
            num_frags = st.nbytes.div_ceil(FRAGMENT_SIZE);
            if st.nbytes == 0 {
                // An empty single block carries nothing to deliver.
                *st = Transfer::default();
                return Ok(None);
            }
        }
        let nbytes = st.nbytes;
        if nbytes > MAX_TRANSFER {
            *st = Transfer::default();
            bail!("cannot take a transfer of {nbytes} bytes: over the cap");
        }
        st.total_frags = nbytes.div_ceil(FRAGMENT_SIZE);
    }
    if !st.active() {
        bail!("cannot continue a transfer never begun");
    }
    if start_frag + num_frags > st.total_frags {
        *st = Transfer::default();
        bail!("cannot place fragments {start_frag}+{num_frags} past the transfer's end");
    }
    let mut length = num_frags * FRAGMENT_SIZE;
    if num_frags > 0 && start_frag + num_frags == st.total_frags {
        let trim = st.nbytes % FRAGMENT_SIZE;
        if trim != 0 {
            length -= FRAGMENT_SIZE - trim;
        }
    }
    let chunk = br.read_bytes(length)?;
    for (i, frag) in chunk.chunks(FRAGMENT_SIZE).enumerate() {
        st.frags.insert(start_frag + i, frag.to_vec());
    }
    if !st.complete() {
        return Ok(None);
    }
    st.take().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bits::BitWriter;

    fn single_block(sub: u8, body: &[u8]) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(u32::from(sub), 3);
        w.write_bit(true);
        w.write_bit(false);
        w.write_bit(false);
        w.write_varint32(body.len() as u32);
        w.write_bytes(body);
        w.write_bit(false);
        w.write_bits(0xab, 8); // unreliable tail
        w.into_bytes()
    }

    fn multi_fragment(sub: u8, start: usize, num: usize, total: usize, chunk: &[u8]) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(u32::from(sub), 3);
        w.write_bit(true);
        w.write_bit(true);
        w.write_bits(start as u32, 18);
        w.write_bits(num as u32, 3);
        if start == 0 {
            w.write_bit(false);
            w.write_bit(false);
            w.write_bits(total as u32, 26);
        }
        w.write_bytes(chunk);
        w.write_bit(false);
        w.into_bytes()
    }

    #[test]
    fn single_block_completes_and_reports_tail() {
        let pkt = single_block(5, b"hello world");
        let mut r = Reassembler::default();
        let region = r.feed(&pkt, 0).unwrap();
        assert_eq!(region.subchannel, 5);
        assert_eq!(region.completed, vec![b"hello world".to_vec()]);
        let mut tail = BitReader::at(&pkt, region.end_bit);
        assert_eq!(tail.read_u8().unwrap(), 0xab);
    }

    #[test]
    fn multi_fragment_out_of_order() {
        let total = 600;
        let payload: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let mut r = Reassembler::default();
        let first = multi_fragment(1, 0, 1, total, &payload[..256]);
        assert!(r.feed(&first, 0).unwrap().completed.is_empty(), "incomplete after the first fragment");
        let last = multi_fragment(1, 2, 1, total, &payload[512..]);
        assert!(r.feed(&last, 0).unwrap().completed.is_empty(), "incomplete without the middle fragment");
        let resent_last = multi_fragment(1, 2, 1, total, &payload[512..]);
        assert!(r.feed(&resent_last, 0).unwrap().completed.is_empty(), "a resend must not complete with a hole");
        let middle = multi_fragment(1, 1, 1, total, &payload[256..512]);
        assert_eq!(r.feed(&middle, 0).unwrap().completed, vec![payload]);
    }

    #[test]
    fn continuation_without_start_is_an_error() {
        let pkt = multi_fragment(0, 1, 1, 0, &[0u8; 256]);
        assert!(Reassembler::default().feed(&pkt, 0).is_err());
    }

    #[test]
    fn fragments_past_transfer_end_are_an_error() {
        // A 300-byte transfer has two fragments; the first block claims three.
        let pkt = multi_fragment(0, 0, 3, 300, &[0u8; 768]);
        assert!(Reassembler::default().feed(&pkt, 0).is_err());
    }

    #[test]
    fn empty_single_block_delivers_nothing() {
        let region = Reassembler::default().feed(&single_block(0, b""), 0).unwrap();
        assert!(region.completed.is_empty(), "{:?}", region.completed);
    }

    #[test]
    fn compressed_single_block() {
        let body = b"compressed compressed compressed".repeat(10);
        let mut framed = b"SNAP".to_vec();
        framed.extend_from_slice(&snap::raw::Encoder::new().compress_vec(&body).unwrap());
        let mut w = BitWriter::new();
        w.write_bits(0, 3);
        w.write_bit(true);
        w.write_bit(false);
        w.write_bit(true);
        w.write_bits(body.len() as u32, 26);
        w.write_varint32(framed.len() as u32);
        w.write_bytes(&framed);
        w.write_bit(false);
        let region = Reassembler::default().feed(&w.into_bytes(), 0).unwrap();
        assert_eq!(region.completed, vec![body]);
    }

    /// The start of a one-fragment block with the given flags, up to its size.
    fn opening(file: Option<&str>, uncompressed: Option<u32>, nbytes: usize) -> BitWriter {
        let mut w = BitWriter::new();
        w.write_bits(2, SUBCHANNEL_BITS);
        w.write_bit(true);
        w.write_bit(true);
        w.write_bits(0, START_FRAGMENT_BITS);
        w.write_bits(1, FRAGMENT_COUNT_BITS);
        w.write_bit(file.is_some());
        if let Some(name) = file {
            w.write_bits(77, TRANSFER_ID_BITS);
            w.write_bytes(name.as_bytes());
            w.write_bits(0, 8);
        }
        w.write_bit(uncompressed.is_some());
        if let Some(size) = uncompressed {
            w.write_bits(size, SIZE_BITS);
        }
        w.write_bits(nbytes as u32, SIZE_BITS);
        w
    }

    #[test]
    fn a_transfer_declared_over_the_cap_is_refused() {
        let w = opening(None, None, MAX_TRANSFER + 1);
        let err = Reassembler::default().feed(&w.into_bytes(), 0).unwrap_err();
        assert!(err.to_string().contains("over the cap"), "{err}");
    }

    #[test]
    fn a_file_header_is_read_past() {
        let mut w = opening(Some("maps/x.bsp"), None, 5);
        w.write_bytes(b"hello");
        w.write_bit(false);
        let region = Reassembler::default().feed(&w.into_bytes(), 0).unwrap();
        assert_eq!(region.completed, [b"hello".to_vec()]);
    }

    #[test]
    fn a_transfer_must_inflate_to_the_size_it_declared() {
        let data = vec![7; 200];
        let packed = compress::snappy_transfer(&data);
        for (declared, ok) in [(200, true), (199, false)] {
            let mut w = opening(None, Some(declared), packed.len());
            w.write_bytes(&packed);
            w.write_bit(false);
            let got = Reassembler::default().feed(&w.into_bytes(), 0);
            assert_eq!(got.is_ok(), ok, "declared {declared}");
            if ok {
                assert_eq!(got.unwrap().completed, std::slice::from_ref(&data));
            }
        }
    }

    #[test]
    fn the_subchannel_can_be_read_from_a_region_that_does_not_parse() {
        assert_eq!(latch_subchannel(&[0b101], 0), Some(5));
        assert_eq!(latch_subchannel(&[], 0), None);
    }

    /// A client of the relay is anyone with the password: what it declares costs no memory.
    #[test]
    fn a_fragment_far_into_a_large_transfer_takes_no_memory_for_the_rest() {
        let mut r = Reassembler::default();
        let frags = MAX_TRANSFER / FRAGMENT_SIZE;
        let first = multi_fragment(0, 0, 1, MAX_TRANSFER, &[1; FRAGMENT_SIZE]);
        assert_eq!(r.feed(&first, 0).unwrap().completed.len(), 0);
        let last = multi_fragment(0, frags - 1, 1, 0, &[2; FRAGMENT_SIZE]);
        assert_eq!(r.feed(&last, 0).unwrap().completed.len(), 0);
        let held: usize = r.streams.iter().flat_map(|st| st.frags.values()).map(Vec::capacity).sum();
        assert_eq!(held, 2 * FRAGMENT_SIZE);
    }

    /// Found by fuzzing: no fragments, at the very end of a transfer whose last one is short.
    #[test]
    fn a_block_of_no_fragments_at_the_end_of_a_transfer_is_nothing() {
        let mut r = Reassembler::default();
        let first = multi_fragment(1, 0, 1, 300, &[7; 256]);
        assert_eq!(r.feed(&first, 0).unwrap().completed.len(), 0);
        let empty = multi_fragment(1, 2, 0, 0, &[]);
        assert_eq!(r.feed(&empty, 0).unwrap().completed.len(), 0);
        let last = multi_fragment(1, 1, 1, 0, &[8; 44]);
        let done = r.feed(&last, 0).unwrap().completed;
        assert_eq!(done.len(), 1, "the transfer is still whole");
        assert_eq!(done[0].len(), 300);
    }
}
