//! The detailed stats' slow frames ([`super::Hud::Detail`]): the game's
//! frame times of the last [`WINDOW`] seconds kept in a ring, and their 1 %
//! low, 0.1 % low and longest, worked out when the HUD's numbers are taken
//! (four times a second, `crate::host` panel), not per frame. A frame costs
//! a push to the ring and, now and then, a pop from its front.

use std::collections::VecDeque;

/// Seconds of frames the lows are of.
pub(crate) const WINDOW: f32 = 30.0;

/// The slow frames of the window: frame times (ms), each with the rate it
/// stands for (1000 / ms).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Lows {
    /// The 99th-percentile frame time: the frame time 99 % of the frames
    /// are at or under (the 1 % low's, as the counter's 1 % low).
    pub(crate) low1_ms: f32,
    /// The 99.9th percentile's.
    pub(crate) low01_ms: f32,
    /// The longest frame.
    pub(crate) longest_ms: f32,
    /// Frames they are of.
    pub(crate) frames: usize,
}

/// The rate of a frame time.
pub(crate) fn fps(ms: f32) -> f32 {
    1e3 / ms.max(0.001)
}

/// The frames of the last [`WINDOW`] seconds.
#[derive(Default)]
pub(crate) struct Window {
    /// When (seconds, the panel's clock) and how long (ms), oldest first.
    times: VecDeque<(f32, f32)>,
    /// Reused for the percentiles.
    scratch: Vec<f32>,
}

impl Window {
    /// A frame of `ms` ended at `t` seconds; those older than the window go.
    pub(crate) fn push(&mut self, t: f32, ms: f32) {
        self.times.push_back((t, ms));
        while self.times.front().is_some_and(|f| t - f.0 > WINDOW) {
            self.times.pop_front();
        }
    }

    /// The lows of the frames in the window; `None` without any.
    pub(crate) fn lows(&mut self) -> Option<Lows> {
        let n = self.times.len();
        if n == 0 {
            return None;
        }
        self.scratch.clear();
        self.scratch.extend(self.times.iter().map(|f| f.1));
        let longest = self.scratch.iter().copied().fold(0.0f32, f32::max);
        // As the counter's quantile (`host/panel.rs`): the frame time at
        // index `n * q` of them in order, the last at most.
        let at = |q: f64| ((n as f64 * q) as usize).min(n - 1);
        let (i99, i999) = (at(0.99), at(0.999));
        let (left, low01, _) = self.scratch.select_nth_unstable_by(i999, f32::total_cmp);
        let low01 = *low01;
        // What is left of the 99.9th holds the 99th (none is larger there).
        let low1 = if i99 < i999 { *left.select_nth_unstable_by(i99, f32::total_cmp).1 } else { low01 };
        Some(Lows { low1_ms: low1, low01_ms: low01, longest_ms: longest, frames: n })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1000 frames of 20 ms over 20 s: every low is 20 ms, 50 fps.
    fn steady() -> Window {
        let mut w = Window::default();
        for i in 0..1000 {
            w.push(i as f32 * 0.02, 20.0);
        }
        w
    }

    #[test]
    fn steady_frames_have_lows_of_their_own_time() {
        let lows = steady().lows().unwrap();
        assert_eq!(lows, Lows { low1_ms: 20.0, low01_ms: 20.0, longest_ms: 20.0, frames: 1000 });
        assert_eq!(fps(lows.low1_ms), 50.0);
        assert_eq!(Window::default().lows(), None);
    }

    /// Over some 1000 frames one slow frame sets the longest, two set the
    /// 0.1 % low, and it takes eleven to set the 1 % low.
    #[test]
    fn the_slowest_frames_set_the_lows() {
        let mut w = steady();
        w.push(20.0, 500.0);
        let lows = w.lows().unwrap();
        // 1001 frames: the 99th percentile is the 991st, the 99.9th the 1000th.
        assert_eq!((lows.low1_ms, lows.low01_ms, lows.longest_ms), (20.0, 20.0, 500.0));
        w.push(20.01, 300.0);
        let lows = w.lows().unwrap();
        assert_eq!((lows.low1_ms, lows.low01_ms, lows.longest_ms), (20.0, 300.0, 500.0));
        for i in 0..9 {
            w.push(20.02 + i as f32 * 0.01, 100.0);
        }
        // 1011 frames, 11 slow: the 99th percentile (index 1000 in order) is
        // a 100 ms one, the 99.9th (1009) the 300 ms one.
        let lows = w.lows().unwrap();
        assert_eq!((lows.low1_ms, lows.low01_ms, lows.longest_ms, lows.frames), (100.0, 300.0, 500.0, 1011));
    }

    /// Frames older than the window go: a long frame 31 s ago counts no more.
    #[test]
    fn old_frames_leave_the_window() {
        let mut w = Window::default();
        w.push(0.0, 900.0);
        for i in 1..=100 {
            w.push(i as f32 * 0.31, 25.0);
        }
        let lows = w.lows().unwrap();
        assert_eq!((lows.longest_ms, lows.frames), (25.0, 97));
        assert!(w.times.front().is_some_and(|f| 31.0 - f.0 <= WINDOW));
    }
}
