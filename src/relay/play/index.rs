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
/// The most checkpoints an index keeps: over eight hours of a 66-tick demo. Past it, or past
/// [`MAX_BYTES`], every second one is dropped and they are made half as often.
const MAX_MARKS: usize = 1024;
/// The most bytes an index's checkpoints hold together.
const MAX_BYTES: usize = 256 << 20;
/// The most checkpoints made because the tick went back, as it does at a map change in a demo.
const MAX_BACK: u32 = 64;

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

    /// About how many bytes it holds. The table changes are shared: only their list counts.
    fn bytes(&self) -> usize {
        let since: usize = self.since.iter().map(|(_, f)| f.bytes().len()).sum();
        size_of::<Checkpoint>()
            + size_of_val(self.tables.as_slice())
            + self.key.bytes().len()
            + since
            + self.round.as_ref().map_or(0, |r| r.bytes().len())
            + self.baselines.as_ref().map_or(0, Baselines::bytes)
    }

    /// The string table changes up to it, as a client given them would have them.
    pub(super) fn tables(&self) -> Vec<BitBuf> {
        super::cursor::owned(&self.tables)
    }
}

/// A demo's checkpoints, by tick, made by [`Index::start`] on another thread.
pub(super) struct Index {
    pub(super) path: PathBuf,
    marks: Mutex<Marks>,
    stop: AtomicBool,
    /// It got to the end of what is written, or cannot be read.
    caught_up: AtomicBool,
}

/// An index's checkpoints, in the order they were made, and the bytes they hold.
struct Marks {
    list: Vec<Arc<Checkpoint>>,
    bytes: usize,
    /// The most it keeps, and the most bytes: [`MAX_MARKS`] and [`MAX_BYTES`], or less under
    /// test.
    most: usize,
    most_bytes: usize,
}

impl Default for Marks {
    fn default() -> Self {
        Marks { list: Vec::new(), bytes: 0, most: MAX_MARKS, most_bytes: MAX_BYTES }
    }
}

impl Marks {
    /// Adds `c`. Past `most` or `most_bytes` every second checkpoint is dropped, and the last
    /// ones too while they still hold too much: whether any was.
    fn add(&mut self, c: Checkpoint) -> bool {
        self.bytes += c.bytes();
        self.list.push(Arc::new(c));
        let full = self.list.len() > self.most || self.bytes > self.most_bytes;
        if full {
            let mut n = 0;
            self.list.retain(|_| {
                n += 1;
                n % 2 == 1
            });
            self.bytes = self.list.iter().map(|c| c.bytes()).sum();
            while self.bytes > self.most_bytes
                && let Some(c) = self.list.pop()
            {
                self.bytes -= c.bytes();
            }
        }
        full
    }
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
            marks: Mutex::default(),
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
            if let Err(e) = index_demo(&path, &weak, EVERY, true) {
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
        marks.list.iter().rev().find(|c| i64::from(c.tick) <= tick).cloned()
    }

    /// Adds a checkpoint; whether some were dropped to make room (see [`Marks::add`]).
    fn add(&self, c: Checkpoint) -> bool {
        lock(&self.marks).add(c)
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

/// At which frames a demo gets a checkpoint: every `every` ticks, and where the tick went back.
struct Pace {
    /// Wider than a tick: doubled often enough, no two ticks are this far apart.
    every: u64,
    /// The tick of the last checkpoint.
    last: Option<u32>,
    /// How many were made because the tick went back.
    back: u32,
}

impl Pace {
    /// Whether a checkpoint is due at a frame of `tick`.
    fn due(&mut self, tick: u32) -> bool {
        let Some(last) = self.last else { return true };
        if tick < last && self.back == MAX_BACK {
            // No more for going back: the next is `every` ticks from here.
            self.last = Some(tick);
            return false;
        }
        tick < last || u64::from(tick) >= u64::from(last) + self.every
    }

    /// One was made at `tick`. If some were `dropped` to make room, they come half as often.
    fn made(&mut self, tick: u32, dropped: bool) {
        self.back += u32::from(self.last.is_some_and(|l| tick < l));
        self.last = Some(tick);
        if dropped {
            self.every = self.every.saturating_mul(2);
        }
    }
}

/// Decodes the demo, a checkpoint every `every` ticks, until it ends or the index is dropped;
/// without `follow`, also at the end of what is written so far. A demo made to have too many
/// checkpoints (its ticks leap, or keep going back) gets them less often.
fn index_demo(path: &Path, index: &Weak<Index>, every: u32, follow: bool) -> Result<()> {
    let mut c = Cursor::open_detached(path)?;
    let mut pace = Pace { every: u64::from(every), last: None, back: 0 };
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
                if !follow {
                    return Ok(());
                }
                std::thread::sleep(WAIT);
            }
            Some(NOT_A_FRAME) => c.skip_next(),
            Some(_) => {
                c.decode();
                let tick = c.dec.server_tick();
                if pace.due(tick)
                    && let Some(mark) = c.checkpoint()
                {
                    let dropped = ix.add(mark);
                    pace.made(tick, dropped);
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

#[cfg(fuzzing)]
pub(crate) mod fuzz;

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

    fn index_of(path: &Path) -> Arc<Index> {
        Arc::new(Index {
            path: path.to_owned(),
            marks: Mutex::default(),
            stop: AtomicBool::new(false),
            caught_up: AtomicBool::new(false),
        })
    }

    /// A checkpoint of `bytes` bytes of frame, as far as the caps count.
    fn mark(tick: u32, bytes: usize) -> Checkpoint {
        Checkpoint {
            tick,
            pos: 0,
            tables: Vec::new(),
            key: BitBuf::from_bytes(vec![0; bytes]),
            since: Vec::new(),
            first: None,
            offset: 0,
            paused: false,
            round: None,
            placed: Placed::default(),
            baselines: None,
        }
    }

    /// Feeds `ticks` as a demo's frames would; how many checkpoints were made, and those kept.
    fn paced(ticks: impl Iterator<Item = u32>, bytes: usize) -> (usize, Marks) {
        let (mut pace, mut marks, mut made) =
            (Pace { every: u64::from(EVERY), last: None, back: 0 }, Marks::default(), 0);
        for tick in ticks {
            if pace.due(tick) {
                made += 1;
                let dropped = marks.add(mark(tick, bytes));
                pace.made(tick, dropped);
                assert!(marks.list.len() <= MAX_MARKS && marks.bytes <= MAX_BYTES);
            }
        }
        (made, marks)
    }

    #[test]
    fn a_demo_as_long_as_they_come_keeps_every_checkpoint() {
        // Six hours at 66 ticks a second.
        let (made, marks) = paced(0..6 * 3600 * 66, 200_000);
        assert_eq!((made, marks.list.len()), (713, 713));
        assert!(marks.list.windows(2).all(|w| w[1].tick - w[0].tick == EVERY));
    }

    #[test]
    fn hostile_ticks_make_a_bounded_number_of_checkpoints() {
        const FRAMES: u32 = 2_000_000;
        // Every frame leaps: a checkpoint each, until they are spread wider than the leaps.
        let (made, marks) = paced((0..FRAMES).map(|n| n.wrapping_mul(EVERY)), 1000);
        assert!(made < 20 * MAX_MARKS, "{made} made");
        assert!(marks.list.len() > MAX_MARKS / 2, "still spread over the demo");
        // Every other frame goes back to the start.
        let (made, _) = paced((0..FRAMES).map(|n| if n % 2 == 0 { n } else { 0 }), 1000);
        assert!(made < 20 * MAX_MARKS, "{made} made");
        // Back and forth across all ticks there are.
        let (made, _) = paced((0..FRAMES).map(|n| if n % 2 == 0 { u32::MAX } else { 0 }), 1000);
        assert!(made < 20 * MAX_MARKS, "{made} made");
        // Large checkpoints: the bytes they hold are capped too, and one too large is not kept.
        let (_, marks) = paced((0..2000).map(|n| n * EVERY), MAX_BYTES / 100);
        assert!(marks.list.len() <= 100 && marks.list.len() > 25, "{} kept", marks.list.len());
        assert!(paced([0].into_iter(), MAX_BYTES + 1).1.list.is_empty());
    }

    /// A real demo with a checkpoint at every frame at first: the cap holds, and those kept
    /// restore as before.
    #[test]
    fn a_demo_with_too_many_checkpoints_keeps_some_that_restore() {
        let path = crate::testing::fixture("tc_hydro.dem");
        let index = index_of(&path);
        index_demo(&path, &Arc::downgrade(&index), 1, true).unwrap();
        let marks = index.marks.lock().unwrap().list.clone();
        assert!(marks.len() <= MAX_MARKS && marks.len() > MAX_MARKS / 2, "{} kept", marks.len());
        assert!(marks.windows(2).all(|w| w[0].tick < w[1].tick));
        let whole = read_out(Cursor::open_detached(&path).unwrap());
        let from = read_out(Cursor::restore(&path, &marks[marks.len() / 2]).unwrap());
        assert_eq!(from.dec.world_compared(), whole.dec.world_compared());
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
        let index = index_of(&path);
        index_demo(&path, &Arc::downgrade(&index), 300, true).unwrap();
        let marks = index.marks.lock().unwrap().list.clone();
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
        let index = index_of(&path);
        index_demo(&path, &Arc::downgrade(&index), 300, true).unwrap();
        let mark = index.before(i64::MAX).unwrap();
        let handed = serde_json::to_string(&mark.handed().unwrap()).unwrap();
        let taken = Checkpoint::taken(&serde_json::from_str(&handed).unwrap()).unwrap();
        let (a, b) = (Cursor::restore(&path, &taken).unwrap(), Cursor::restore(&path, &mark).unwrap());
        assert_eq!((a.dec.server_tick(), a.next_pos), (b.dec.server_tick(), b.next_pos));
        assert_eq!(a.dec.world_compared(), b.dec.world_compared());
        // A player's own demo has baselines of its own, which are not handed over.
        let pov = crate::testing::fixture("pov_koth_viaduct.dem");
        let index = index_of(&pov);
        index_demo(&pov, &Arc::downgrade(&index), 300, true).unwrap();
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
            let index = index_of(&path);
            index_demo(&path, &Arc::downgrade(&index), 300, true).unwrap();
            let marks = index.marks.lock().unwrap().list.clone();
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
