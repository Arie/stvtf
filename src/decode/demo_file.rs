//! A `.dem` run through the decoder.

use tf_demo_parser::demo::parser::DemoTicker;

use super::decoder::{SnapshotClock, snapshot_every};
use super::extract::Extractor;
use crate::Result;
use crate::error::invalid;
use crate::output::Line;

/// Runs `parse`, which hands a file's bytes to the demo parser. The parser is a dependency: a
/// panic in it is an error of the call, not the end of the process (as in `Decoder::feed`).
pub(super) fn contained<T>(parse: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(parse))
        .unwrap_or_else(|_| Err(invalid!("cannot read the demo: its parser failed")))
}

/// Runs a demo file through the same extractor a live session uses, passing events and
/// snapshots (at most `snapshot_hz` per second; 0 disables them) to `emit`.
pub fn demo_file(bytes: &[u8], snapshot_hz: f32, emit: &mut dyn FnMut(Line)) -> Result<()> {
    let demo = tf_demo_parser::Demo::new(bytes);
    let mut ticker = contained(|| {
        let parser = tf_demo_parser::DemoParser::new_with_analyser(demo.get_stream(), Extractor::default());
        Ok(parser.ticker()?.1)
    })?;
    let mut snapshots = SnapshotClock::default();
    let mut lines = Vec::new();
    // `emit` is called outside the guard: a panic in it is the caller's own.
    while contained(|| packet(&mut ticker, &mut snapshots, snapshot_hz, &mut lines))? {
        lines.drain(..).for_each(&mut *emit);
    }
    Ok(())
}

/// Decodes the next packet into `lines`. False at the end of the demo.
fn packet(
    ticker: &mut DemoTicker<'_, Extractor>,
    snapshots: &mut SnapshotClock,
    snapshot_hz: f32,
    lines: &mut Vec<Line>,
) -> Result<bool> {
    if !ticker.tick()? {
        return Ok(false);
    }
    let x = ticker.state();
    x.announce();
    lines.extend(x.drain());
    let now = x.server_tick;
    if now > 0 && snapshots.due(now, snapshot_every(snapshot_hz, x.interval())) {
        lines.push(Line::Snapshot(x.snapshot()));
    }
    Ok(true)
}
