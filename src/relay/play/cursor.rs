//! A demo being read and decoded, frame by frame.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use super::tuning::{NOT_A_FRAME, RECENT};
use crate::Result;
use crate::decode::{Decoder, Lifecycle, Span, Tables};
use crate::demo::{self, Next, Packet};
use crate::error::{Context, bail};
use crate::net::bits::{BitBuf, BitReader, BitWriter};
use crate::net::messages::{self, NET_SIGNONSTATE, TYPE_BITS};
use crate::relay::hub::{Hub, Part};
use crate::sync::lock;

/// The `SendTable` CRC of this build's class tables, which a game client builds its classes from.
static OUR_CRC: LazyLock<Option<u32>> = LazyLock::new(|| {
    let b = crate::builds::builtin(crate::builds::CURRENT)?;
    Tables::from_demo_bytes(b.tables).ok().map(|t| t.sendtable_crc())
});

/// A demo being played: where in the file, and its decoded state.
pub(super) struct Cursor {
    pub(super) path: PathBuf,
    /// The server's count of map loads and the map, from the signon: two demos with the same are
    /// of one load of one server.
    pub(super) server: Option<(i32, String)>,
    pub(super) reader: demo::Reader<File>,
    pub(super) dec: Decoder,
    /// The next packet, read but not played.
    pub(super) next: Option<Packet>,
    /// A frame's server tick less its demo tick, as of the last frame.
    pub(super) offset: i64,
    /// A frame came: the entities are there.
    pub(super) started: bool,
    /// The server tick of the first frame.
    pub(super) first: Option<i64>,
    /// The demo's stop packet was read: no more frames come.
    pub(super) ended: bool,
    /// The last frames decoded, by server tick, cut after their last message.
    pub(super) recent: VecDeque<(u32, BitBuf)>,
    /// The match itself was paused (`svc_SetPause` in the demo) as of the last frame decoded: a
    /// client that jumps here, past the frame that said so, is told.
    pub(super) paused: bool,
    /// Where `next` starts in the file.
    pub(super) next_pos: u64,
    /// Every string table change since the signon, in order: what a checkpoint starts from.
    pub(super) tables: Vec<Arc<BitBuf>>,
    /// Where the recording game looked as of the last frame decoded.
    pub(super) view: [f32; 3],
}

/// Whether a demo that failed to open with `e` may open later: it is not there yet, or not
/// written far enough.
pub(super) fn may_open_yet(e: &crate::Error) -> bool {
    use std::io::ErrorKind::{NotFound, UnexpectedEof};
    e.is_not_yet() || matches!(e.io_kind(), Some(NotFound | UnexpectedEof))
}

impl Cursor {
    /// Opens a demo and reads it up to its first frame, passing its signon to `hub`.
    pub(super) fn open(path: &Path, hub: &Mutex<Hub>) -> Result<Cursor> {
        Self::open_with(path, Some(hub))
    }

    /// [`Cursor::open`], giving the signon to nobody: the clients have the demo's already (a jump
    /// in it), or it is decoded on the side.
    pub(super) fn open_detached(path: &Path) -> Result<Cursor> {
        Self::open_with(path, None)
    }

    fn open_with(path: &Path, hub: Option<&Mutex<Hub>>) -> Result<Cursor> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut reader = demo::Reader::new(file)?;
        let (signon, snapshot, tables, next) = read_signon(path, &mut reader)?;
        if Some(tables.sendtable_crc()) != *OUR_CRC {
            bail!("cannot play a demo of a TF2 build with other class tables to a game client");
        }
        let mut dec = Decoder::new(&tables, 0.0)?;
        dec.scene_mut().keep_world();
        let server = feed_signon(&mut dec, signon, snapshot.as_deref(), hub);
        Ok(Cursor {
            path: path.to_owned(),
            server,
            reader,
            dec,
            next,
            offset: 0,
            started: false,
            first: None,
            ended: false,
            recent: VecDeque::default(),
            paused: false,
            next_pos: 0,
            tables: Vec::new(),
            view: [0.0; 3],
        })
    }

    /// The next packet, read ahead; None when the demo has no more yet.
    pub(super) fn peek(&mut self) -> Option<&Packet> {
        if self.next.is_none() && !self.ended {
            self.next_pos = self.reader.position();
            self.next = match self.reader.next_packet() {
                Ok(Next::Packet(p)) => Some(p),
                Ok(Next::More) => None,
                Ok(Next::Stop) => {
                    self.ended = true;
                    None
                }
                // A demo cut off in a broken packet (a recording stopped short, say) ends there.
                Err(e) => {
                    tracing::info!("relay: {} ends in an unreadable packet: {e:#}", self.path.display());
                    self.ended = true;
                    None
                }
            };
        }
        self.next.as_ref()
    }

    /// The data of the packet read ahead, if it is a frame.
    pub(super) fn next_frame(&self) -> Option<&[u8]> {
        match &self.next {
            Some(Packet::Message { data, .. }) => Some(data),
            _ => None,
        }
    }

    /// The server tick of the next frame: its own `net_Tick`, or else its demo tick plus the
    /// offset of the last frame (a pause changes that offset: an STV demo has no frames while the
    /// server is paused). None when no packet is there yet, [`NOT_A_FRAME`] for a packet that is
    /// not a frame.
    pub(super) fn next_tick(&mut self) -> Option<i64> {
        let offset = self.offset;
        self.peek()?;
        Some(match &self.next {
            Some(Packet::Message { tick, data }) => {
                let guess = i64::from(*tick) + offset;
                self.dec.frame_tick(data).map_or(guess, i64::from)
            }
            _ => NOT_A_FRAME,
        })
    }

    /// Decodes the next packet; a frame's stream and what decoding found, or None for a packet
    /// that is not one.
    pub(super) fn decode(&mut self) -> Option<(BitBuf, Lifecycle)> {
        let Some(Packet::Message { tick, data }) = self.next.take() else { return None };
        // The reader is no further than the packet read ahead.
        self.view = self.reader.view;
        let bits = BitBuf::from_bytes(data);
        let life = self.dec.feed(bits.bytes(), bits.nbits());
        let (bits, life) = without_signon(life.bits(&bits), &life);
        self.dec.take_output();
        self.offset = i64::from(self.dec.server_tick()) - i64::from(tick);
        self.started = true;
        self.first.get_or_insert(i64::from(self.dec.server_tick()));
        for span in life.spans.iter().filter(|s| u32::from(s.id) == messages::SVC_SETPAUSE) {
            if let Ok(p) = BitReader::at(bits.bytes(), span.bits.start + TYPE_BITS).read_bit() {
                self.paused = p;
            }
        }
        self.tables.extend(crate::relay::server_msg::table_changes(&bits, &life).map(Arc::new));
        self.recent.push_back((self.dec.server_tick(), life.cut(&bits)));
        if self.recent.len() > RECENT {
            self.recent.pop_front();
        }
        Some((bits, life))
    }

    /// Passes over the packet read ahead.
    pub(super) fn skip_next(&mut self) {
        self.next = None;
    }

    /// Where playback is: the server tick of the last frame.
    pub(super) fn tick(&self) -> i64 {
        i64::from(self.dec.server_tick())
    }
}

/// A demo's signon packets, read up to its first frame, its string tables as recording started,
/// its data tables, and that frame if it is written.
type Signon = (Vec<Vec<u8>>, Option<Vec<u8>>, Tables, Option<Packet>);

fn read_signon(path: &Path, reader: &mut demo::Reader<File>) -> Result<Signon> {
    let mut signon = Vec::new();
    let mut snapshot = None;
    let mut tables = None;
    let mut synced = false;
    let next = loop {
        match reader.next_packet()? {
            Next::Packet(Packet::Signon { data, .. }) => signon.push(data),
            Next::Packet(Packet::DataTables { .. }) => tables = Some(tables_of(path, reader)?),
            Next::Packet(Packet::StringTables { data, .. }) => snapshot = Some(data),
            Next::Packet(p @ Packet::Message { .. }) => break Some(p),
            Next::Packet(Packet::SyncTick { .. }) => synced = true,
            Next::Packet(_) => {}
            // A live demo can be read before its first frame is written; its signon is all
            // there once the sync tick that ends it is.
            Next::More if tables.is_some() && synced => break None,
            Next::More => return Err(crate::Error::not_yet(path)),
            Next::Stop => bail!("cannot find frames in {}", path.display()),
        }
    };
    let tables = tables.context("cannot find the demo's data tables")?;
    Ok((signon, snapshot, tables, next))
}

/// Decodes the `signon` packets, and passes them to `hub` if any, with the spawn count a game
/// client takes; then the same for what the string tables had beyond that when recording started
/// (`snapshot`). Returns the server's count of map loads and the map.
fn feed_signon(
    dec: &mut Decoder,
    signon: Vec<Vec<u8>>,
    snapshot: Option<&[u8]>,
    hub: Option<&Mutex<Hub>>,
) -> Option<(i32, String)> {
    let mut spawncount = None;
    let mut server = None;
    for data in signon {
        let bits = BitBuf::from_bytes(data);
        let life = dec.feed(bits.bytes(), bits.nbits());
        let bits = life.bits(&bits).clone();
        if let Some(info) = &life.server_info {
            server = Some(info.clone());
        }
        let Some(hub) = hub else { continue };
        if let Some((count, _)) = &life.server_info {
            spawncount = Some(*count);
        }
        let (bits, life) = match spawncount {
            Some(count) => with_spawncount(&bits, &life, count),
            None => (bits, life),
        };
        let mut h = lock(hub);
        h.upstream_stream(&bits, Part::Reliable, &life);
        h.upstream_flush();
    }
    if let Some(bits) = snapshot.and_then(|d| dec.scene().snapshot_stream(d)) {
        let life = dec.feed(bits.bytes(), bits.nbits());
        if let Some(hub) = hub {
            let mut h = lock(hub);
            h.upstream_stream(life.bits(&bits), Part::Reliable, &life);
            h.upstream_flush();
        }
    }
    server
}

/// A signon stream with its `net_SignonState`s at `count`, the `ServerInfo`'s: a game client
/// refuses any other ("Received wrong spawn count"), and an STV demo's differ from its
/// `ServerInfo`'s.
fn with_spawncount(bits: &BitBuf, life: &Lifecycle, count: i32) -> (BitBuf, Lifecycle) {
    let mut w = BitWriter::new();
    let mut spans = Vec::with_capacity(life.spans.len());
    for span in &life.spans {
        let msg = BitReader::slice(bits.bytes(), span.bits.clone());
        let msg = match crate::relay::server_msg::signon_state(span.id, &msg) {
            Some(s) => messages::signonstate(s, count),
            None => msg,
        };
        let start = w.nbits();
        w.write_buf(&msg);
        spans.push(Span { id: span.id, bits: start..w.nbits() });
    }
    let fixed = Lifecycle {
        signon: life.signon.clone(),
        server_info: life.server_info.clone(),
        tick: life.tick,
        spans,
        ..Lifecycle::default()
    };
    (w.finish(), fixed)
}

/// A frame's stream without the server's `net_SignonState`s (a changelevel, say): a client's
/// signon is the relay's. A `net_Disconnect` ends a stream, and is cut with what follows it. One
/// in what the decoder could not parse (an `UNPARSED` span) goes through.
fn without_signon(bits: &BitBuf, life: &Lifecycle) -> (BitBuf, Lifecycle) {
    let (bits, life) = without(bits, life, |s| u32::from(s.id) == NET_SIGNONSTATE);
    (bits, Lifecycle { signon: Vec::new(), ..life })
}

/// A frame's stream without the director's camera cues.
pub(super) fn without_cues(dec: &Decoder, bits: &BitBuf, life: &Lifecycle) -> (BitBuf, Lifecycle) {
    without(bits, life, |s| dec.writer().is_director_cue(bits.bytes(), s))
}

/// What a client watching a player's own demo is told with every full update: its game takes it
/// for that player, so it must not predict the player's moves, and it looks where they did
/// (`view`).
pub(super) fn as_the_player(view: [f32; 3]) -> [BitBuf; 2] {
    [messages::set_convar("sv_client_predict", "0"), messages::fix_angle(view)]
}

/// A frame of a player's own demo for clients watching it: looking where the player did (`view`),
/// and without the commands the server gave the player's game.
pub(super) fn for_watchers(bits: &BitBuf, life: &Lifecycle, view: [f32; 3]) -> (BitBuf, Lifecycle) {
    let (bits, mut life) = without(bits, life, |s| u32::from(s.id) == messages::NET_STRINGCMD);
    let mut w = BitWriter::new();
    let end = life.spans.last().map_or(0, |s| s.bits.end);
    w.write_range(bits.bytes(), 0..end);
    w.write_buf(&messages::fix_angle(view));
    life.spans.push(Span { id: messages::SVC_FIXANGLE as u8, bits: end..w.nbits() });
    life.stream = None;
    (w.finish(), life)
}

/// A frame's stream with `entities` in place of its own entity message.
pub(super) fn with_entities(bits: &BitBuf, life: &Lifecycle, entities: &BitBuf) -> BitBuf {
    let mut w = BitWriter::new();
    for span in &life.spans {
        if u32::from(span.id) == messages::SVC_PACKETENTITIES {
            w.write_buf(entities);
        } else {
            w.write_range(bits.bytes(), span.bits.clone());
        }
    }
    w.finish()
}

/// A frame for a client staying at the frame it has: no entities, tick, effects on entities or
/// table changes (TF2 misplaces one after a lost one; they go before its next entities).
pub(super) fn without_entities(bits: &BitBuf, life: &Lifecycle) -> BitBuf {
    without(bits, life, |s| {
        matches!(
            u32::from(s.id),
            messages::SVC_PACKETENTITIES
                | messages::SVC_UPDATESTRINGTABLE
                | messages::NET_TICK
                | messages::SVC_TEMPENTITIES
                | messages::SVC_SOUNDS
                | messages::SVC_ENTITYMESSAGE
                | messages::SVC_BSPDECAL
        )
    })
    .0
}

/// A stream without the messages `drop` picks.
fn without(bits: &BitBuf, life: &Lifecycle, drop: impl Fn(&Span) -> bool) -> (BitBuf, Lifecycle) {
    if !life.spans.iter().any(&drop) {
        return (bits.clone(), life.clone());
    }
    let mut w = BitWriter::new();
    let mut spans = Vec::with_capacity(life.spans.len());
    for span in life.spans.iter().filter(|s| !drop(s)) {
        let start = w.nbits();
        w.write_range(bits.bytes(), span.bits.clone());
        spans.push(Span { id: span.id, bits: start..w.nbits() });
    }
    (w.finish(), Lifecycle { spans, stream: None, ..life.clone() })
}

/// Copies of shared string table changes, as owned messages.
pub(super) fn owned(tables: &[Arc<BitBuf>]) -> Vec<BitBuf> {
    tables.iter().map(|t| (**t).clone()).collect()
}

/// The tables of the demo at `path`, read up to where `reader` is: just past its data tables.
fn tables_of(path: &Path, reader: &demo::Reader<File>) -> Result<Tables> {
    let mut prefix = vec![0u8; reader.position() as usize];
    File::open(path)?.read_exact(&mut prefix)?;
    Tables::from_demo_bytes(&prefix)
}
