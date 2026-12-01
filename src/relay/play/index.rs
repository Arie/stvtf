//! Checkpoints through a demo, so a jump decodes at most [`EVERY`] ticks of it instead of all of
//! it from the start (or from where playback is).
//!
//! A checkpoint is what a decoder needs to go on from a frame: the string table changes up to it,
//! a full update of the frame the next one builds on, the frames played since that one, and where
//! the next packet starts in the file. A decoder fed the demo's signon and those has every entity
//! as one that decoded from the start (see `decode::world`), and reads on from there.
//!
//! The checkpoints are made on the side, by a thread decoding the whole demo as soon as playback
//! opens it, and following it as it grows (a live match). Relays playing the same demo share them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use super::cursor::Cursor;
use super::tuning::{NOT_A_FRAME, PAST_INDEXES, RECENT};
use crate::Result;
use crate::decode::{Baselines, Placed};
use crate::net::bits::BitBuf;
use crate::relay::handover::{HandedBits, HandedCheckpoint};
use crate::sync::lock;

/// Server ticks between checkpoints: 30 s on a 66-tick server.
const EVERY: u32 = 2000;
/// How long the indexing thread waits at the end of what is written so far.
const WAIT: Duration = Duration::from_millis(250);

pub(super) struct Checkpoint {
    /// The server tick of the last frame decoded.
    pub(super) tick: u32,
    /// Where the next packet starts in the file.
    pos: u64,
    tables: Vec<Arc<BitBuf>>,
    key: BitBuf,
    /// The frames played since the one `key` is of, by server tick: as the demo has them or, where
    /// they build on an older frame, rewritten as deltas from `key`'s.
    since: Vec<(u32, BitBuf)>,
    first: Option<i64>,
    offset: i64,
    paused: bool,
    /// The last round start, win panel or game over event.
    round: Option<BitBuf>,
    /// Baseline placement.
    placed: Placed,
    /// The stream's own baselines, if it uses any.
    baselines: Option<Baselines>,
}

impl Checkpoint {
    /// As handed to the next process. None with baselines of the stream's own.
    pub(in crate::relay) fn handed(&self) -> Option<HandedCheckpoint> {
        self.baselines.is_none().then(|| HandedCheckpoint {
            tick: self.tick,
            pos: self.pos,
            tables: self.tables.iter().map(|t| HandedBits::of(t)).collect(),
            key: HandedBits::of(&self.key),
            since: self.since.iter().map(|(t, f)| (*t, HandedBits::of(f))).collect(),
            first: self.first,
            offset: self.offset,
            paused: self.paused,
            round: self.round.as_ref().map(HandedBits::of),
            placed: self.placed.clone(),
        })
    }

    /// One handed over by the process before. None if it does not read.
    pub(in crate::relay) fn taken(h: &HandedCheckpoint) -> Option<Checkpoint> {
        Some(Checkpoint {
            tick: h.tick,
            pos: h.pos,
            tables: h.tables.iter().map(|t| t.bits().map(Arc::new)).collect::<Option<_>>()?,
            key: h.key.bits()?,
            since: h.since.iter().map(|(t, f)| Some((*t, f.bits()?))).collect::<Option<_>>()?,
            first: h.first,
            offset: h.offset,
            paused: h.paused,
            round: match &h.round {
                Some(r) => Some(r.bits()?),
                None => None,
            },
            placed: h.placed.clone(),
            baselines: None,
        })
    }

    /// The string table changes up to it, as a client given them would have them.
    pub(super) fn tables(&self) -> Vec<BitBuf> {
        super::cursor::owned(&self.tables)
    }
}

/// A demo's checkpoints, by tick, made by [`Index::start`] on another thread.
pub(super) struct Index {
    pub(super) path: PathBuf,
    marks: Mutex<Vec<Arc<Checkpoint>>>,
    stop: AtomicBool,
    /// It got to the end of what is written, or cannot be read.
    caught_up: AtomicBool,
}

/// The indexes in use, by demo file: relays playing the same demo (rooms on one match) share one.
static INDEXES: LazyLock<Mutex<HashMap<PathBuf, Weak<Index>>>> = LazyLock::new(Mutex::default);

impl Index {
    /// The index of the demo at `path`: the one a relay already has, or a new one. Indexing stops
    /// when the last holder lets go.
    pub(super) fn shared(path: &Path) -> Arc<Index> {
        let mut all = lock(&INDEXES);
        all.retain(|_, w| w.strong_count() > 0);
        if let Some(index) = all.get(path).and_then(Weak::upgrade) {
            return index;
        }
        let index = Self::start(path);
        all.insert(path.to_owned(), Arc::downgrade(&index));
        index
    }

    /// Starts indexing the demo at `path`; it stops when the index is dropped.
    fn start(path: &Path) -> Arc<Index> {
        let index = Arc::new(Index {
            path: path.to_owned(),
            marks: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            caught_up: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&index);
        let path = path.to_owned();
        // In the span of the relay that started it, if one did.
        let span = tracing::Span::current();
        std::thread::spawn(move || {
            let _span = span.entered();
            after_the_rest();
            if let Err(e) = index_demo(&path, &weak, EVERY) {
                tracing::debug!("indexing {}: {e:#}", path.display());
            }
            // Nothing more comes, whether it ended or could not be read.
            if let Some(index) = weak.upgrade() {
                index.caught_up.store(true, Ordering::Relaxed);
            }
        });
        index
    }

    /// The last checkpoint at or before server tick `tick`.
    pub(super) fn before(&self, tick: i64) -> Option<Arc<Checkpoint>> {
        let marks = lock(&self.marks);
        marks.iter().rev().find(|c| i64::from(c.tick) <= tick).cloned()
    }

    fn add(&self, c: Checkpoint) {
        lock(&self.marks).push(Arc::new(c));
    }
}

/// The checkpoints playback uses: of the demo playing, and of the last few played before it
/// (going back into one starts from them).
#[derive(Default)]
pub(super) struct Indexes {
    pub(super) playing: Option<Arc<Index>>,
    pub(super) past: Vec<Arc<Index>>,
}

impl Indexes {
    /// Makes the checkpoints of `demo` the ones playback uses; those it used before are kept a
    /// while.
    pub(super) fn of(&mut self, demo: &Path) {
        if self.playing.as_ref().is_some_and(|i| i.path == demo) {
            return;
        }
        if let Some(was) = self.playing.replace(Index::shared(demo)) {
            self.past.retain(|i| i.path != was.path);
            self.past.push(was);
            if self.past.len() > PAST_INDEXES {
                self.past.remove(0);
            }
        }
    }

    /// The last checkpoint at or before server tick `tick` of the demo playing.
    pub(super) fn before(&self, tick: i64) -> Option<Arc<Checkpoint>> {
        self.playing.as_ref().and_then(|i| i.before(tick))
    }

    /// Those of `demo`, if any were made.
    pub(super) fn made(&self, demo: &Path) -> Option<&Arc<Index>> {
        self.past.iter().chain(&self.playing).find(|i| i.path == demo)
    }

    pub(super) fn clear(&mut self) {
        self.playing = None;
        self.past.clear();
    }
}

/// Checkpoints of a demo, made before its relay plays it.
pub struct Warm(Arc<Index>);

impl Warm {
    /// Starts making the checkpoints of `demo`, or joins a relay that plays it.
    pub fn of(demo: &Path) -> Warm {
        Warm(Index::shared(demo))
    }

    /// Whether indexing has reached the end of what was written.
    pub fn ready(&self) -> bool {
        self.0.caught_up.load(Ordering::Relaxed)
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Gives this thread a low priority: the threads that serve clients go first.
fn after_the_rest() {
    #[cfg(target_os = "linux")]
    let _ = rustix::process::setpriority_process(Some(rustix::thread::gettid()), 10);
}

/// Decodes the demo, a checkpoint every `every` ticks, until it ends or the index is dropped.
fn index_demo(path: &Path, index: &Weak<Index>, every: u32) -> Result<()> {
    let mut c = Cursor::open_detached(path)?;
    let mut last: Option<u32> = None;
    loop {
        let Some(ix) = index.upgrade() else { return Ok(()) };
        if ix.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match c.next_tick() {
            None if c.ended => {
                ix.caught_up.store(true, Ordering::Relaxed);
                return Ok(());
            }
            None => {
                ix.caught_up.store(true, Ordering::Relaxed);
                std::thread::sleep(WAIT);
            }
            Some(NOT_A_FRAME) => c.skip_next(),
            Some(_) => {
                c.decode();
                let tick = c.dec.server_tick();
                if last.is_none_or(|l| tick >= l.saturating_add(every) || tick < l)
                    && let Some(mark) = c.checkpoint()
                {
                    last = Some(tick);
                    ix.add(mark);
                }
            }
        }
    }
}

impl Cursor {
    /// A checkpoint at the last frame decoded, once the next one is there to say which frame it
    /// builds on.
    fn checkpoint(&mut self) -> Option<Checkpoint> {
        self.peek();
        let (key_tick, key) = self.dec.scene().keyframe(Some(self.next_frame()?))?;
        let recent: &[(u32, BitBuf)] = self.recent.make_contiguous();
        let ticks = recent.iter().map(|(t, _)| *t).filter(|t| *t > key_tick);
        let since = ticks.zip(self.dec.scene().catch_up(key_tick, recent)).collect();
        Some(Checkpoint {
            tick: self.dec.server_tick(),
            pos: self.next_pos,
            tables: self.tables.clone(),
            key,
            since,
            first: self.first,
            offset: self.offset,
            paused: self.paused,
            round: self.dec.scene().round_event(),
            placed: self.dec.scene().placed(),
            baselines: self.dec.scene().baselines(),
        })
    }

    /// The demo at `path` decoded as far as `mark`, ready to read on from there.
    pub(super) fn restore(path: &Path, mark: &Checkpoint) -> Result<Cursor> {
        let mut c = Cursor::open_detached(path)?;
        for t in &mark.tables {
            c.dec.feed(t.bytes(), t.nbits());
        }
        c.dec.feed(mark.key.bytes(), mark.key.nbits());
        for (_, f) in &mark.since {
            c.dec.feed(f.bytes(), f.nbits());
        }
        c.dec.take_output();
        c.dec.scene_mut().set_round_event(mark.round.clone());
        c.dec.scene_mut().set_placed(mark.placed.clone());
        // Set after feeding the frames written here, which use no baselines of the stream's own.
        if let Some(b) = &mark.baselines {
            c.dec.set_baselines(b);
        }
        c.reader.seek_to(mark.pos)?;
        c.next = None;
        c.next_pos = mark.pos;
        c.started = true;
        c.first = mark.first;
        c.offset = mark.offset;
        c.paused = mark.paused;
        c.tables.clone_from(&mark.tables);
        c.recent = mark.since.iter().rev().take(RECENT).rev().cloned().collect();
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes every frame of `c`'s demo, from where `c` is to the end.
    fn read_out(mut c: Cursor) -> Cursor {
        while let Some(t) = c.next_tick() {
            if t == NOT_A_FRAME {
                c.skip_next();
            } else {
                c.decode();
            }
        }
        c
    }

    #[test]
    fn relays_on_one_demo_share_its_index() {
        let path = crate::testing::fixture("ctf_turbine.dem");
        let a = Index::shared(&path);
        let b = Index::shared(&path);
        assert!(Arc::ptr_eq(&a, &b));
        drop((a, b));
        let c = Index::shared(&path);
        assert_eq!(Arc::strong_count(&c), 1, "a new one once the last let go");
    }

    #[test]
    fn a_cursor_from_a_checkpoint_is_as_one_from_the_start_there() {
        let path = crate::testing::fixture("pl_upward.dem");
        let index = Arc::new(Index {
            path: path.clone(),
            marks: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            caught_up: AtomicBool::new(false),
        });
        index_demo(&path, &Arc::downgrade(&index), 300).unwrap();
        let marks = index.marks.lock().unwrap().clone();
        let mut whole = Cursor::open_detached(&path).unwrap();
        for mark in marks.iter().skip(1).step_by(3) {
            while whole.dec.server_tick() < mark.tick {
                match whole.next_tick() {
                    None => panic!("the demo ended"),
                    Some(NOT_A_FRAME) => whole.skip_next(),
                    Some(_) => drop(whole.decode()),
                }
            }
            let from = Cursor::restore(&path, mark).unwrap();
            let (a, b) = (from.dec.world_compared(), whole.dec.world_compared());
            for (i, e) in &b {
                assert_eq!(a.get(i), Some(e), "entity {i} at tick {}", mark.tick);
            }
        }
    }

    #[test]
    fn a_demo_warmed_is_ready_once_its_checkpoints_reach_its_end() {
        let warm = Warm::of(&crate::testing::fixture("pl_upward.dem"));
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while !warm.ready() {
            assert!(std::time::Instant::now() < until, "never ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(warm.0.before(i64::MAX).is_some());
    }

    /// Through JSON, as a relay hands it to the next process.
    #[test]
    fn a_checkpoint_handed_over_restores_as_it_was() {
        let path = crate::testing::fixture("pl_upward.dem");
        let index = Arc::new(Index {
            path: path.clone(),
            marks: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            caught_up: AtomicBool::new(false),
        });
        index_demo(&path, &Arc::downgrade(&index), 300).unwrap();
        let mark = index.before(i64::MAX).unwrap();
        let handed = serde_json::to_string(&mark.handed().unwrap()).unwrap();
        let taken = Checkpoint::taken(&serde_json::from_str(&handed).unwrap()).unwrap();
        let (a, b) = (Cursor::restore(&path, &taken).unwrap(), Cursor::restore(&path, &mark).unwrap());
        assert_eq!((a.dec.server_tick(), a.next_pos), (b.dec.server_tick(), b.next_pos));
        assert_eq!(a.dec.world_compared(), b.dec.world_compared());
        // A player's own demo has baselines of its own, which are not handed over.
        let pov = crate::testing::fixture("pov_koth_viaduct.dem");
        let index = Arc::new(Index {
            path: pov.clone(),
            marks: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            caught_up: AtomicBool::new(false),
        });
        index_demo(&pov, &Arc::downgrade(&index), 300).unwrap();
        assert!(index.before(i64::MAX).unwrap().handed().is_none());
    }

    #[test]
    fn a_cursor_from_a_checkpoint_reads_on_as_one_from_the_start() {
        let opt = crate::Options { snapshot_hz: 0.0, ..crate::Options::default() };
        let live = crate::demo::record_capture_for_tests("bots_cp_badlands.cap", &opt).1;
        let demo = crate::testing::fixture("pl_upward.dem");
        // A player's own: its entities enter on baselines of its own, which a checkpoint keeps.
        let pov = crate::testing::fixture("pov_koth_viaduct.dem");
        for path in [demo, live, pov] {
            let index = Arc::new(Index {
                path: path.clone(),
                marks: Mutex::new(Vec::new()),
                stop: AtomicBool::new(false),
                caught_up: AtomicBool::new(false),
            });
            index_demo(&path, &Arc::downgrade(&index), 300).unwrap();
            let marks = index.marks.lock().unwrap().clone();
            assert!(marks.len() >= 3, "{}: {} checkpoints", path.display(), marks.len());
            let whole = read_out(Cursor::open_detached(&path).unwrap());
            // A few, spread out: each reads to the end.
            let step = (marks.len() / 4).max(1);
            for mark in marks.iter().skip(1).step_by(step) {
                let from = Cursor::restore(&path, mark).unwrap();
                assert_eq!(from.dec.server_tick(), mark.tick, "{}", path.display());
                let from = read_out(from);
                assert_eq!(from.dec.server_tick(), whole.dec.server_tick());
                assert!(
                    from.dec.world_compared() == whole.dec.world_compared(),
                    "{} from tick {}",
                    path.display(),
                    mark.tick
                );
            }
        }
    }
}
