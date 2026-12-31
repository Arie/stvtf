//! Indexing a demo, and going on from a checkpoint handed over, for `crate::fuzzing`.

use super::*;

/// Packets read on from a checkpoint.
const READ_ON: usize = 32;

fn index_of(path: &Path, most: usize) -> Arc<Index> {
    Arc::new(Index {
        path: path.to_owned(),
        marks: Mutex::new(Marks { most, ..Marks::default() }),
        stop: AtomicBool::new(false),
        caught_up: AtomicBool::new(false),
    })
}

/// Decodes up to [`READ_ON`] packets from where `c` is.
fn read_on(mut c: Cursor) {
    for _ in 0..READ_ON {
        match c.next_tick() {
            None => break,
            Some(NOT_A_FRAME) => c.skip_next(),
            Some(_) => drop(c.decode()),
        }
    }
}

/// Indexes the demo at `path` as far as it is written, a checkpoint every `every` ticks and at
/// most `most` kept, and reads on from the last. Panics if more are kept, or more bytes than
/// [`MAX_BYTES`].
pub(crate) fn index(path: &Path, every: u32, most: usize) {
    let index = index_of(path, most);
    let _ = index_demo(path, &Arc::downgrade(&index), every, false);
    let marks = lock(&index.marks);
    assert!(marks.list.len() <= most, "{} checkpoints kept, at most {most}", marks.list.len());
    assert_eq!(marks.bytes, marks.list.iter().map(|c| c.bytes()).sum::<usize>());
    assert!(marks.bytes <= MAX_BYTES, "{} bytes of checkpoints", marks.bytes);
    if let Some(c) = marks.list.last().and_then(|mark| Cursor::restore(path, mark).ok()) {
        read_on(c);
    }
}

/// Frames of any ticks, each with a checkpoint of some bytes where one is due, one every `every`
/// ticks: panics if more than `most` are kept, or more than `most_bytes` bytes of them.
pub(crate) fn pace(frames: impl Iterator<Item = (u32, usize)>, every: u32, most: usize, most_bytes: usize) {
    let mut pace = Pace { every: u64::from(every), last: None, back: 0 };
    let mut marks = Marks { most, most_bytes, ..Marks::default() };
    for (tick, bytes) in frames {
        if !pace.due(tick) {
            continue;
        }
        let dropped = marks.add(Checkpoint {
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
        });
        pace.made(tick, dropped);
        assert!(marks.list.len() <= most, "{} checkpoints kept, at most {most}", marks.list.len());
        assert!(marks.bytes <= most_bytes, "{} bytes of checkpoints, at most {most_bytes}", marks.bytes);
        assert_eq!(marks.bytes, marks.list.iter().map(|c| c.bytes()).sum::<usize>());
    }
}

/// The last checkpoint of the demo at `path`, one every `every` ticks, as it is handed over.
pub(in crate::relay) fn last_handed(path: &Path, every: u32) -> Option<HandedCheckpoint> {
    let index = index_of(path, MAX_MARKS);
    let _ = index_demo(path, &Arc::downgrade(&index), every, false);
    index.before(i64::MAX)?.handed()
}

/// Goes on in the demo at `path` from a checkpoint handed over, which may hold anything.
pub(in crate::relay) fn go_on_from(path: &Path, handed: &HandedCheckpoint) {
    if let Some(c) = Checkpoint::taken(handed).and_then(|mark| Cursor::restore(path, &mark).ok()) {
        read_on(c);
    }
}
