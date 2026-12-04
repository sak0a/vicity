//! Round 15, E3: the buffers of lists' uploads ([`super::HostList::upload`]:
//! the source of a texture copy from title memory, the zeros of a texture
//! or of a level given memory) kept when the list that held them is reset,
//! for the next upload of the same size class, instead of one committed
//! buffer made and freed per copy (42,492 of them in 407 s of play).
//! `VICTORY_UPLOAD_POOL` (on; `0`: made each time and freed at the reset, as
//! before), at most `VICTORY_UPLOAD_POOL_MB` (64) kept.
//!
//! What a kept buffer held is not zeroed: every byte the card reads of an
//! upload is written for that upload first. Each caller writes the whole
//! `size` it asked for before the list runs and the card reads within it
//! from its start: the zeros of `texture::zeros` and `texture::card_writes`
//! (`write_bytes` over all of it), the copy source of `list.rs`
//! (`defer_fill_buffer` of all of it, a fill step of the submission, on the
//! CPU or with `card_steps` on the card, the same step the lists' scratch
//! chunks rely on, which have been reused unzeroed since run 60). The bytes
//! past `size` in a buffer of its rounded-up class are never named.
//!
//! When a buffer may be given again: only at the reset (or park) of the list
//! that held it, which comes after that list's last submission ran
//! ([`super::HostList::reset`]), and only if the list was its last holder
//! ([`super::references`] 1): a step, a slot or another list that still
//! names it keeps it out of the pool, and it is freed when that lets go.
//! A list dropped without a reset frees its buffers, as before.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// Whether lists' upload buffers are kept for the next upload
/// (`VICTORY_UPLOAD_POOL`, on; `0`: as before).
pub(crate) fn on() -> bool {
    crate::toggled!("VICTORY_UPLOAD_POOL")
}

/// The most bytes kept (`VICTORY_UPLOAD_POOL_MB`, 64; said once). The pool
/// only holds what lists gave back and nobody took yet: at most this much
/// more of the PC's memory than before, for at most [`IDLE_MS`], and nothing
/// under memory pressure ([`idle`]). Where uploads come in numbers (the
/// streaming of textures) it is taken from as fast as it fills.
fn most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_UPLOAD_POOL_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(64);
        tracing::info!(
            "lists' upload buffers (VICTORY_UPLOAD_POOL={}): kept at the list's reset for the next upload of the same size \
             class (powers of two from 64 KiB to 16 MiB), up to {mb} MB (VICTORY_UPLOAD_POOL_MB), each at most 10 s",
            u8::from(on())
        );
        mb << 20
    })
}

/// The least and the largest size class kept: a committed buffer takes
/// 64 KiB at least anyway; larger uploads are made each time.
const LEAST: u64 = 64 << 10;
const LARGEST: u64 = 16 << 20;

/// How long a buffer stays in the pool untaken before it is freed.
const IDLE_MS: u64 = 10_000;

/// The size class an upload of `size` bytes takes a buffer of, if one is
/// kept for it: the power of two at or above it, 64 KiB at least.
pub(crate) fn class_of(size: u64) -> Option<u64> {
    let class = size.max(1).checked_next_power_of_two()?.max(LEAST);
    (class <= LARGEST).then_some(class)
}

/// A list's upload buffer of the pool's: the buffer, its mapping, its size
/// class, which kind of memory it is in (`true`: a buffer shared with the
/// card, `Host::later_shared_buffer`, made with `card_steps`; else the
/// upload heap's), and when it came to the pool ([`super::now_ms`]).
pub(crate) struct Kept {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) data: usize,
    pub(crate) class: u64,
    shared: bool,
    at: u64,
}
// SAFETY: a D3D12 resource (free-threaded) and the address of its mapping,
// which only the list that holds it writes.
unsafe impl Send for Kept {}

static POOL: Mutex<Vec<Kept>> = Mutex::new(Vec::new());
/// Bytes in the pool.
static BYTES: AtomicU64 = AtomicU64::new(0);

/// Since the start: buffers made for the pool's classes and the
/// microseconds that took; taken from the pool instead; given to it; turned
/// away as it was full; as something else still held them; freed untaken;
/// uploads larger than the largest class (made each time).
static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const MADE: usize = 0;
const MADE_US: usize = 1;
const TAKEN: usize = 2;
const GIVEN: usize = 3;
const FULL: usize = 4;
const HELD: usize = 5;
const FREED: usize = 6;
const LARGER: usize = 7;

/// An upload larger than [`LARGEST`] was made the old way.
pub(crate) fn larger() {
    COUNTS[LARGER].fetch_add(1, Relaxed);
}

/// A buffer of `class` bytes in the memory `shared` says: a kept one, else
/// one `make` makes (timed).
pub(crate) fn take_or_make(
    class: u64,
    shared: bool,
    make: impl FnOnce(u64) -> Option<(ID3D12Resource, *mut u8)>,
) -> Option<Kept> {
    let kept = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        // The newest of the class (the others go idle first).
        pool.iter().rposition(|k| k.class == class && k.shared == shared).map(|at| pool.swap_remove(at))
    };
    if let Some(kept) = kept {
        BYTES.fetch_sub(class, Relaxed);
        COUNTS[TAKEN].fetch_add(1, Relaxed);
        return Some(kept);
    }
    let began = std::time::Instant::now();
    let (buffer, data) = make(class)?;
    COUNTS[MADE].fetch_add(1, Relaxed);
    COUNTS[MADE_US].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    Some(Kept { buffer, data: data as usize, class, shared, at: 0 })
}

/// A list was reset (its last submission ran) and lets go of `kept`: each
/// goes to the pool if the list was its last holder and there is room, the
/// rest is freed here, as before.
pub(crate) fn give(kept: impl Iterator<Item = Kept>) {
    let now = super::now_ms();
    let pool_on = on();
    let mut freed = Vec::new();
    {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        for mut k in kept {
            if !pool_on {
                freed.push(k);
            } else if super::references(&k.buffer) != 1 {
                COUNTS[HELD].fetch_add(1, Relaxed);
                freed.push(k);
            } else if BYTES.load(Relaxed) + k.class > most() {
                COUNTS[FULL].fetch_add(1, Relaxed);
                freed.push(k);
            } else {
                BYTES.fetch_add(k.class, Relaxed);
                COUNTS[GIVEN].fetch_add(1, Relaxed);
                k.at = now;
                pool.push(k);
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// From the sweep (once a second): frees what lay in the pool untaken for
/// [`IDLE_MS`] at `now` ([`super::now_ms`]), and all of it under memory
/// pressure, on the thread that lets go of objects.
pub(crate) fn idle(now: u64, pressed: bool) {
    let gone: Vec<Kept> = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.is_empty() {
            return;
        }
        let (gone, kept) = std::mem::take(&mut *pool).into_iter().partition(|k| pressed || now.saturating_sub(k.at) >= IDLE_MS);
        *pool = kept;
        gone
    };
    if gone.is_empty() {
        return;
    }
    let bytes: u64 = gone.iter().map(|k| k.class).sum();
    BYTES.fetch_sub(bytes, Relaxed);
    COUNTS[FREED].fetch_add(gone.len() as u64, Relaxed);
    if pressed {
        tracing::info!("lists' upload pool: {} buffers ({} MB) freed, the PC's memory is short", gone.len(), bytes >> 20);
    }
    super::later(move || drop(gone));
}

/// For the frame line's "copies by kind": the pool's counts since its last
/// call, per frame, with the milliseconds of making the buffers taken
/// instead would have cost (at the mean of those made).
pub(crate) fn text(frames: f64) -> String {
    static LAST: Mutex<[u64; 8]> = Mutex::new([0; 8]);
    let now: [u64; 8] = std::array::from_fn(|i| COUNTS[i].load(Relaxed));
    let d: [u64; 8] = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::array::from_fn(|i| now[i].saturating_sub(last[i]));
        *last = now;
        d
    };
    text_of(&d, &now, frames.max(1.0), on(), BYTES.load(Relaxed))
}

/// [`text`] of `d` (gained over `frames`), the mean making time from all
/// counts `all`, and the pool's state.
fn text_of(d: &[u64; 8], all: &[u64; 8], frames: f64, pool_on: bool, bytes: u64) -> String {
    let per = |v: u64| v as f64 / frames;
    let mean_us = if all[MADE] == 0 { 0.0 } else { all[MADE_US] as f64 / all[MADE] as f64 };
    format!(
        "lists' upload pool (VICTORY_UPLOAD_POOL={}): {:.2} buffers made a frame in {:.2} ms, {:.2} taken from the pool instead \
         (about {:.2} ms of making saved), {:.2} given back, {:.2} turned away as it was full, {:.2} as something else still \
         held them, {:.2} freed untaken, {:.2} larger than 16 MiB made each time; {} MB in it",
        u8::from(pool_on),
        per(d[MADE]),
        per(d[MADE_US]) / 1e3,
        per(d[TAKEN]),
        per(d[TAKEN]) * mean_us / 1e3,
        per(d[GIVEN]),
        per(d[FULL]),
        per(d[HELD]),
        per(d[FREED]),
        per(d[LARGER]),
        bytes >> 20
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploads_take_the_power_of_two_class_from_64_kib_to_16_mib() {
        assert_eq!(class_of(0), Some(64 << 10));
        assert_eq!(class_of(256), Some(64 << 10));
        assert_eq!(class_of(64 << 10), Some(64 << 10));
        assert_eq!(class_of((64 << 10) + 1), Some(128 << 10));
        assert_eq!(class_of(3 << 20), Some(4 << 20));
        assert_eq!(class_of(16 << 20), Some(16 << 20));
        assert_eq!(class_of((16 << 20) + 1), None);
        assert_eq!(class_of(u64::MAX), None);
    }

    /// A buffer comes back to the pool only from its last holder, and is
    /// taken again for its class and memory only, not made; what is not
    /// taken for a while is freed. (A class of this test's own: other tests'
    /// uploads are small.)
    #[test]
    fn a_buffer_given_back_by_its_last_holder_is_taken_again_for_its_class() {
        let Some(host) = crate::host::host() else { return };
        if !on() {
            return;
        }
        const CLASS: u64 = 2 << 20;
        let there = || POOL.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|k| k.class == CLASS && !k.shared).count();
        let before = there();
        let a = take_or_make(CLASS, false, |size| host.upload_buffer(size)).unwrap();
        // Held by something else too: turned away (and freed with it).
        let other = a.buffer.clone();
        give(std::iter::once(a));
        assert_eq!(there(), before);
        drop(other);
        let b = take_or_make(CLASS, false, |size| host.upload_buffer(size)).unwrap();
        give(std::iter::once(b));
        assert_eq!(there(), before + 1);
        // Not for the other memory: that one would be made.
        assert!(take_or_make(CLASS, true, |_| None).is_none());
        // For its class: taken, not made.
        let c = take_or_make(CLASS, false, |_| None).expect("the kept buffer");
        assert_eq!(c.class, CLASS);
        assert_eq!(there(), before);
        give(std::iter::once(c));
        assert_eq!(there(), before + 1);
        idle(super::super::now_ms() + IDLE_MS, false);
        assert_eq!(there(), 0);
    }

    #[test]
    fn the_text_says_what_making_was_saved() {
        let mut d = [0u64; 8];
        d[MADE] = 2;
        d[MADE_US] = 1000;
        d[TAKEN] = 8;
        let mut all = d;
        all[MADE] = 10;
        all[MADE_US] = 5000;
        // 500 us a buffer made; 4 taken a frame: 2 ms saved a frame.
        let t = text_of(&d, &all, 2.0, true, 3 << 20);
        assert!(t.contains("1.00 buffers made a frame in 0.50 ms, 4.00 taken from the pool instead (about 2.00 ms"), "{t}");
        assert!(t.ends_with("3 MB in it"), "{t}");
    }
}
