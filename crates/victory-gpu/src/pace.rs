//! Frame pacing for the log: the time between each two presents, kept as a
//! histogram, written every 5 s beside the frame-rate line ("frame pacing:
//! ..."), which is a one-second sample and so misses most hitches.
//! `victory gate-report` reads it (docs/gate.md).
//!
//! The presenting thread calls [`presented`] once a present (a clock read,
//! three relaxed atomic adds); the meter's thread calls [`line`].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

/// Histogram buckets of half a millisecond; the last holds all longer.
const BUCKET_US: u64 = 500;
const BUCKETS: usize = 400;
/// Frames longer than these (µs) are counted apart: a 30 fps frame missed,
/// two missed, a stutter anyone sees.
const OVER_US: [u64; 3] = [33_333, 50_000, 100_000];

static BEGAN: OnceLock<Instant> = OnceLock::new();
/// µs since [`BEGAN`] of the last present, plus one (0: none yet).
static LAST: AtomicU64 = AtomicU64::new(0);
static HISTOGRAM: [AtomicU32; BUCKETS] = [const { AtomicU32::new(0) }; BUCKETS];
static OVER: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
static LONGEST: AtomicU64 = AtomicU64::new(0);
static SUM: AtomicU64 = AtomicU64::new(0);

/// A frame was presented.
pub(crate) fn presented() {
    let now = BEGAN.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1;
    let last = LAST.swap(now, Ordering::Relaxed);
    if last == 0 {
        return;
    }
    let us = now.saturating_sub(last);
    HISTOGRAM[((us / BUCKET_US) as usize).min(BUCKETS - 1)].fetch_add(1, Ordering::Relaxed);
    SUM.fetch_add(us, Ordering::Relaxed);
    LONGEST.fetch_max(us, Ordering::Relaxed);
    for (over, at) in OVER.iter().zip(OVER_US) {
        if us > at {
            over.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The upper edge (ms) of the bucket that holds the `q` quantile of
/// `counts`; the longest for the last bucket.
fn quantile_ms(counts: &[u32], q: f64, longest_ms: f64) -> f64 {
    let total: u64 = counts.iter().map(|&c| u64::from(c)).sum();
    let rank = (q * total as f64).ceil().max(1.0) as u64;
    let mut seen = 0;
    for (i, &c) in counts.iter().enumerate() {
        seen += u64::from(c);
        if seen >= rank {
            return if i + 1 == counts.len() { longest_ms } else { ((i as u64 + 1) * BUCKET_US) as f64 / 1e3 };
        }
    }
    longest_ms
}

/// The pacing line, over the frames since the last one: their count, mean,
/// median, p90 and p99 (to half a millisecond, upwards), the longest, and
/// how many took longer than 33.3, 50 and 100 ms.
pub(crate) fn line() {
    let counts: Vec<u32> = HISTOGRAM.iter().map(|b| b.swap(0, Ordering::Relaxed)).collect();
    let over = OVER.each_ref().map(|o| o.swap(0, Ordering::Relaxed));
    let longest = LONGEST.swap(0, Ordering::Relaxed) as f64 / 1e3;
    let sum = SUM.swap(0, Ordering::Relaxed) as f64 / 1e3;
    let frames: u64 = counts.iter().map(|&c| u64::from(c)).sum();
    if frames == 0 {
        return;
    }
    tracing::info!(
        "frame pacing: {frames} frames in {sum:.0} ms, mean {:.1} ms, median {:.1} ms, p90 {:.1} ms, p99 {:.1} ms, longest {longest:.1} ms; \
         over 33.3 ms {}, over 50 ms {}, over 100 ms {} (present to present)",
        sum / frames as f64,
        quantile_ms(&counts, 0.5, longest),
        quantile_ms(&counts, 0.9, longest),
        quantile_ms(&counts, 0.99, longest),
        over[0],
        over[1],
        over[2]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_are_bucket_edges() {
        let mut counts = vec![0u32; BUCKETS];
        // 90 frames of 33.2 ms (bucket 66), 10 of 70.1 ms (bucket 140).
        counts[66] = 90;
        counts[140] = 10;
        assert_eq!(quantile_ms(&counts, 0.5, 70.1), 33.5);
        assert_eq!(quantile_ms(&counts, 0.9, 70.1), 33.5);
        assert_eq!(quantile_ms(&counts, 0.91, 70.1), 70.5);
        counts[BUCKETS - 1] = 1000;
        assert_eq!(quantile_ms(&counts, 0.99, 450.0), 450.0);
    }
}
