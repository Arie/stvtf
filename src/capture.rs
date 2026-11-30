//! Raw inbound datagram captures, for offline replay and tests.
//!
//! Format: b"STVMAPC1" then records `u64 t_us | u8 kind | u32 len | data`.
//! kind 1 = inbound datagram, kind 2 = session start (data = u32 challenge).
//! Only inbound traffic is recorded, so the password (sent outbound) never is.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use crate::Result;
use crate::decode::Tables;
use crate::error::{Context, bail};
use crate::output::Line;
use crate::session::{self, Options};

pub(crate) const MAGIC: &[u8; 8] = b"STVMAPC1";
/// A record's header: receive time (u64 microseconds), kind (u8), data length (u32).
const KIND_AT: usize = 8;
const LEN_AT: usize = 9;
const RECORD_HEADER: usize = 13;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Kind {
    Datagram = 1,
    Session = 2,
}

/// What a failed write of a capture was doing.
const WRITING: &str = "write the capture";

/// Writes a capture during a live session.
#[derive(Debug)]
pub(crate) struct Recorder {
    out: BufWriter<File>,
    start: Instant,
}

impl Recorder {
    /// Creates a new capture file; an existing file is never overwritten.
    pub fn create(path: &Path) -> Result<Self> {
        let file = File::create_new(path).with_context(|| format!("create capture {}", path.display()))?;
        let mut out = BufWriter::new(file);
        out.write_all(MAGIC)?;
        Ok(Recorder { out, start: Instant::now() })
    }

    /// A capture written to `file`, whatever it is.
    #[cfg(test)]
    pub(crate) fn to(file: File) -> Self {
        Recorder { out: BufWriter::new(file), start: Instant::now() }
    }

    fn record(&mut self, kind: Kind, data: &[u8]) -> std::io::Result<()> {
        let t = u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX);
        // A datagram's length always fits.
        let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        self.out.write_all(&t.to_le_bytes())?;
        self.out.write_all(&[kind as u8])?;
        self.out.write_all(&len.to_le_bytes())?;
        self.out.write_all(data)
    }

    pub fn session(&mut self, challenge: u32) -> Result<()> {
        let written = self.record(Kind::Session, &challenge.to_le_bytes()).and_then(|()| self.out.flush());
        written.context(WRITING)
    }

    pub fn datagram(&mut self, data: &[u8]) -> Result<()> {
        self.record(Kind::Datagram, data).context(WRITING)
    }
}

/// One record, borrowing its data from the capture bytes.
#[derive(Debug)]
pub struct Record<'a> {
    /// Microseconds since recording started.
    pub t_us: u64,
    /// The raw kind byte; unknown kinds are skipped on replay.
    pub kind: u8,
    /// The datagram, or the challenge for a session record.
    pub data: &'a [u8],
}

impl Record<'_> {
    /// A session record's challenge; None when the data is not 4 bytes.
    pub(crate) fn challenge(&self) -> Option<u32> {
        self.data.try_into().ok().map(u32::from_le_bytes)
    }
}

/// Splits a capture into its records.
pub fn read(bytes: &[u8]) -> Result<Vec<Record<'_>>> {
    let Some(mut r) = bytes.strip_prefix(MAGIC) else { bail!("cannot read a file that is not an stvtf capture") };
    let mut out = Vec::new();
    while let Some(header) = r.get(..RECORD_HEADER) {
        let t_us = u64::from_le_bytes(header[..KIND_AT].try_into()?);
        let kind = header[KIND_AT];
        let len = u32::from_le_bytes(header[LEN_AT..RECORD_HEADER].try_into()?) as usize;
        let rest = &r[RECORD_HEADER..];
        // A truncated tail is what a killed run leaves behind.
        let Some(data) = rest.get(..len) else { break };
        out.push(Record { t_us, kind, data });
        r = &rest[len..];
    }
    Ok(out)
}

/// Decodes a capture without a network, one session per recorded connection.
pub fn replay(records: &[Record<'_>], tables: &Tables, opt: &Options, emit: &mut dyn FnMut(Line)) -> Result<()> {
    let mut sessions: Vec<(u32, Vec<&[u8]>)> = Vec::new();
    for rec in records {
        if rec.kind == Kind::Session as u8 {
            let challenge = rec.challenge().context("read the session's 4-byte challenge")?;
            sessions.push((challenge, Vec::new()));
        } else if rec.kind == Kind::Datagram as u8
            && let Some(last) = sessions.last_mut()
        {
            last.1.push(rec.data);
        }
    }
    for (challenge, datagrams) in sessions {
        session::replay(challenge, &datagrams, tables, opt, emit)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: u8, data: &[u8]) -> Vec<u8> {
        let mut v = 7u64.to_le_bytes().to_vec();
        v.push(kind);
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn reads_records_and_tolerates_a_truncated_tail() {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(record(2, &5u32.to_le_bytes()));
        bytes.extend(record(1, b"datagram"));
        let mut cut = record(1, b"cut short");
        cut.truncate(cut.len() - 3);
        bytes.extend(cut);
        let recs = read(&bytes).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[1].data, b"datagram");
        assert_eq!(recs[1].t_us, 7);
    }

    #[test]
    fn rejects_other_files() {
        assert!(read(b"NOTSTVMAP").is_err());
        assert!(read(b"STV").is_err());
    }

    #[test]
    fn short_session_record_is_an_error_not_a_panic() {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(record(2, &[1]));
        let recs = read(&bytes).unwrap();
        let tables = crate::builds::tables(crate::builds::CURRENT, None).unwrap();
        assert!(replay(&recs, &tables, &Options::default(), &mut |_| {}).is_err());
    }

    #[test]
    fn recorder_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("precious.cap");
        std::fs::write(&path, b"precious").unwrap();
        assert!(Recorder::create(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"precious");
    }

    #[test]
    fn what_is_recorded_reads_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("recorded.cap");
        let mut r = Recorder::create(&path).unwrap();
        r.session(0x0102_0304).unwrap();
        r.datagram(b"one").unwrap();
        r.datagram(b"").unwrap();
        drop(r);
        let bytes = std::fs::read(&path).unwrap();
        let recs = read(&bytes).unwrap();
        let got: Vec<(u8, &[u8])> = recs.iter().map(|r| (r.kind, r.data)).collect();
        assert_eq!(
            got,
            [
                (Kind::Session as u8, [4, 3, 2, 1].as_slice()),
                (Kind::Datagram as u8, b"one".as_slice()),
                (Kind::Datagram as u8, b"".as_slice())
            ]
        );
        assert!(recs.windows(2).all(|w| w[0].t_us <= w[1].t_us), "time only moves on");
    }
}
