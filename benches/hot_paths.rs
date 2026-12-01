//! The hot paths: the bit reader and writer, decoding a demo, writing a delta, and a relay's
//! hub playing to and signing on its clients. `cargo bench`.

use std::sync::LazyLock;

use divan::{Bencher, black_box};
use stvtf::bench::{self, Frames, Relay};

fn main() {
    divan::main();
}

/// Bytes that look random, the same each run.
fn noise(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// About a large full update.
static DATA: LazyLock<Vec<u8>> = LazyLock::new(|| noise(64 * 1024));

/// The widths entity props are read in, roughly.
const WIDTHS: [usize; 8] = [1, 3, 7, 11, 16, 20, 32, 5];

mod bits {
    use super::{Bencher, DATA, WIDTHS, bench, black_box};

    #[divan::bench(args = [1, 7, 32, 0])]
    fn read_bits(width: usize) -> u32 {
        // 0 reads the mixed widths.
        let widths: &[usize] = if width == 0 { &WIDTHS } else { &[width] };
        bench::read_bits(black_box(&DATA), 3, widths)
    }

    #[divan::bench(args = [0, 3])]
    fn read_bytes(start: usize) -> u8 {
        bench::read_bytes(black_box(&DATA), start, 32 * 1024)
    }

    #[divan::bench(args = [0, 3])]
    fn read_remaining(start: usize) -> usize {
        bench::read_remaining(black_box(&DATA), start)
    }

    #[divan::bench]
    fn slice() -> usize {
        bench::slice(black_box(&DATA), 5..DATA.len() * 8 - 11)
    }

    #[divan::bench]
    fn write_bits(bencher: Bencher<'_, '_>) {
        let values: Vec<(u32, usize)> = DATA
            .chunks(4)
            .zip(WIDTHS.iter().cycle())
            .map(|(c, &n)| (u32::from_le_bytes(c.try_into().unwrap()), n))
            .collect();
        bencher.bench(|| bench::write_bits(black_box(&values)));
    }

    #[divan::bench(args = [0, 3])]
    fn write_bytes(lead: usize) -> usize {
        bench::write_bytes(lead, black_box(&DATA))
    }

    /// Appending a stream at a bit offset, as messages are joined into a datagram.
    #[divan::bench(args = [0, 3])]
    fn write_range(lead: usize) -> usize {
        bench::write_range(lead, black_box(&DATA), 5..DATA.len() * 8)
    }
}

/// `pl_upward.dem`, which the tests use too.
fn upward() -> std::path::PathBuf {
    bench::fixture("pl_upward.dem")
}

mod decode {
    use super::{Bencher, Frames, black_box, upward};

    /// 200 frames a few in.
    #[divan::bench(sample_count = 20, sample_size = 1)]
    fn feed(bencher: Bencher<'_, '_>) {
        bencher.with_inputs(|| Frames::open(&upward(), 8, 200)).bench_local_values(|mut f| {
            let lines = f.feed();
            (f, lines)
        });
    }

    /// The last frame as a delta from the one before, and from the one four before.
    #[divan::bench(args = [1, 4])]
    fn delta(bencher: Bencher<'_, '_>, back: usize) {
        let f = Frames::open(&upward(), 16, 0);
        bencher.bench_local(|| f.delta(black_box(back)));
    }
}

mod relay {
    use super::{Bencher, Relay, upward};

    /// One frame to clients that all acked the frame it builds on.
    #[divan::bench(args = [1, 8, 32])]
    fn play(bencher: Bencher<'_, '_>, clients: usize) {
        let mut r = Relay::playing(&upward(), clients, false);
        bencher.bench_local(|| r.play());
    }

    /// One frame to clients that acked one of four frames before: it is written anew from each.
    #[divan::bench(args = [1, 8, 32])]
    fn play_spread(bencher: Bencher<'_, '_>, clients: usize) {
        let mut r = Relay::playing(&upward(), clients, true);
        bencher.bench_local(|| r.play());
    }

    /// A full update to clients that lost the last one, so it goes reliably.
    #[divan::bench(args = [1, 8, 32])]
    fn keyframe(bencher: Bencher<'_, '_>, clients: usize) {
        let mut r = Relay::playing(&upward(), clients, false);
        bencher.bench_local(|| r.keyframe());
    }

    /// Clients connecting: each one's datagram that starts its signon, which queues it the
    /// backlog and sends the first of it.
    #[divan::bench(args = [1, 8, 32])]
    fn signon(bencher: Bencher<'_, '_>, clients: usize) {
        let mut r = Relay::signon(&upward(), clients);
        bencher.bench_local(|| {
            r.connect();
            r.queued()
        });
    }
}
