//! Round 15, E2: the recording half of a list's prelude
//! (`super::HostList::prelude`) on a thread of its own
//! (`VICTORY_PRELUDE_HELPER`, on; `0`: recorded on the submitting thread, as
//! before).
//!
//! The planning half stays on the submitting thread, in list order: it reads
//! each texture's real state and stores the state the list leaves it in,
//! which the next list's prelude starts from, sets which side of each depth
//! twin is behind, takes what the old host copies give (`PreludeUpload::card`)
//! and the store's prefills. What it hands over is vectors only: the
//! barriers, the twin copies, the uploads with their old copies. The helper
//! takes the prelude's list (from `super::preludes`, or the list's own),
//! records them and closes it, while the submitting thread goes on with the
//! next lists' steps; the submitting thread waits for all of it
//! ([`Turn::join`]) before the submission's lists go to the card.
//!
//! One helper thread, its jobs one after another: the preludes of a
//! submission share one allocator (`super::preludes`), which one list at a
//! time may record with. For the same reason a prelude the submitting thread
//! records itself (one with a store prefill, whose buffer its list holds, or
//! with `VICTORY_PASS_STAMPS`) waits first for those handed over
//! ([`Turn::settle`]).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, mpsc};

use windows::Win32::Graphics::Direct3D12::ID3D12CommandList;

/// Whether preludes are recorded on the helper (`VICTORY_PRELUDE_HELPER`; on).
pub(crate) fn on() -> bool {
    crate::toggled!("VICTORY_PRELUDE_HELPER")
}

/// A recorded prelude: where it goes among the submission's lists, and the
/// closed list (or what failed).
pub(crate) struct Done {
    pub(crate) slot: usize,
    pub(crate) list: Result<ID3D12CommandList, String>,
}
// SAFETY: a D3D12 command list (free-threaded), closed, which only the
// submitting thread uses from here on.
unsafe impl Send for Done {}

type Work = Box<dyn FnOnce() + Send>;

/// The helper's queue, the thread made at the first job; `None` if it could
/// not be made (then preludes are recorded on the submitting thread).
fn queue() -> Option<&'static Mutex<mpsc::Sender<Work>>> {
    static QUEUE: OnceLock<Option<Mutex<mpsc::Sender<Work>>>> = OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let (send, take) = mpsc::channel::<Work>();
            let made = std::thread::Builder::new().name("victory-prelude".into()).spawn(move || {
                crate::cores::pool_thread("victory-prelude");
                while let Ok(work) = take.recv() {
                    work();
                }
            });
            match made {
                Ok(_) => Some(Mutex::new(send)),
                Err(e) => {
                    tracing::warn!(error = %e, "no prelude helper thread: preludes are recorded on the submitting thread");
                    None
                }
            }
        })
        .as_ref()
}

/// Since the start: nanoseconds the helper spent recording (what the
/// submitting thread did before), the submitting thread waited for it at the
/// joins; preludes recorded on the helper; recorded on the submitting thread
/// with the helper on (a prefill, the pass stamps), and nanoseconds that one
/// waited for the helper before it ([`Turn::settle`]).
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const RECORDED_NS: usize = 0;
const WAITED_NS: usize = 1;
const ON_HELPER: usize = 2;
const ON_LANE: usize = 3;
const SETTLED_NS: usize = 4;

/// A prelude was recorded on the submitting thread with the helper on.
pub(crate) fn on_lane() {
    COUNTS[ON_LANE].fetch_add(1, Relaxed);
}

/// The preludes of one submission handed to the helper.
#[derive(Default)]
pub(crate) struct Turn {
    reply: Option<(mpsc::Sender<Done>, mpsc::Receiver<Done>)>,
    /// Handed over and not yet back.
    pending: usize,
    /// Back already ([`Turn::settle`]).
    done: Vec<Done>,
}

impl Turn {
    pub(crate) fn new() -> Turn {
        Turn::default()
    }

    /// Hands `record` (the recording of the prelude that goes at `slot`) to
    /// the helper. Without a helper thread it is recorded here and now (and
    /// still comes back at the join).
    pub(crate) fn send(&mut self, slot: usize, record: impl FnOnce() -> Result<ID3D12CommandList, String> + Send + 'static) {
        let Some(queue) = queue() else {
            self.done.push(Done { slot, list: record() });
            return;
        };
        let (reply, _) = self.reply.get_or_insert_with(mpsc::channel);
        let reply = reply.clone();
        let work: Work = Box::new(move || {
            let began = std::time::Instant::now();
            let list = record();
            COUNTS[RECORDED_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
            COUNTS[ON_HELPER].fetch_add(1, Relaxed);
            let _ = reply.send(Done { slot, list });
        });
        self.pending += 1;
        if let Err(mpsc::SendError(work)) = queue.lock().unwrap_or_else(|e| e.into_inner()).send(work) {
            // (The helper thread is gone: recorded here, its answer waiting
            // in the reply.)
            work();
        }
    }

    /// Waits for what was handed over, keeping it for [`Turn::join`]: before
    /// the submitting thread records a prelude itself (one allocator, one
    /// list recording at a time). `Err`: how many never came back (the
    /// helper stopped).
    pub(crate) fn settle(&mut self) -> Result<(), usize> {
        if self.pending == 0 {
            return Ok(());
        }
        let began = std::time::Instant::now();
        let out = self.wait();
        COUNTS[SETTLED_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        out
    }

    /// Before the submission's lists go to the card: every prelude handed
    /// over, recorded and closed. `Err`: how many never came back.
    pub(crate) fn join(&mut self) -> Result<Vec<Done>, usize> {
        let began = std::time::Instant::now();
        let out = self.wait();
        COUNTS[WAITED_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        out.map(|()| std::mem::take(&mut self.done))
    }

    fn wait(&mut self) -> Result<(), usize> {
        // Our sender goes first: if the helper thread died with jobs unrun,
        // their senders went with them, and the wait ends instead of
        // hanging. (The next job of the turn makes a new reply.)
        let Some((_, back)) = self.reply.take() else {
            return Ok(());
        };
        while self.pending > 0 {
            match back.recv() {
                Ok(done) => {
                    self.pending -= 1;
                    self.done.push(done);
                }
                Err(_) => return Err(std::mem::take(&mut self.pending)),
            }
        }
        Ok(())
    }

    /// Whether anything was handed over since the last join.
    pub(crate) fn used(&self) -> bool {
        self.pending > 0 || !self.done.is_empty()
    }
}

/// For the submitting thread's line of the lists' steps: what the helper
/// took off it, per frame, since the last call.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn text(frames: f64) -> String {
    static LAST: Mutex<[u64; 5]> = Mutex::new([0; 5]);
    let now: [u64; 5] = std::array::from_fn(|i| COUNTS[i].load(Relaxed));
    let d: [f64; 5] = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::array::from_fn(|i| now[i].saturating_sub(last[i]) as f64 / frames.max(1.0));
        *last = now;
        d
    };
    format!(
        "preludes recorded on a helper (VICTORY_PRELUDE_HELPER={}): {:.1} a frame, {:.2} ms of recording taken off the submitting \
         thread, {:.2} ms it waited for the helper before sending, {:.1} recorded on it after all (a store prefill or the pass \
         stamps) after waiting {:.2} ms for the helper",
        u8::from(on()),
        d[ON_HELPER],
        d[RECORDED_NS] / 1e6,
        d[WAITED_NS] / 1e6,
        d[ON_LANE],
        d[SETTLED_NS] / 1e6,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is handed over comes back at the join, every one with its slot,
    /// recorded one after another in the order handed over; a settle keeps
    /// what came back for the join.
    #[test]
    fn handed_preludes_come_back_at_the_join_in_order() {
        if queue().is_none() {
            return;
        }
        let order = std::sync::Arc::new(Mutex::new(Vec::new()));
        let mut turn = Turn::new();
        for slot in [3usize, 5, 9] {
            let order = order.clone();
            turn.send(slot, move || {
                order.lock().unwrap().push(slot);
                Err(format!("test {slot}"))
            });
        }
        assert!(turn.used());
        turn.settle().unwrap();
        let order2 = order.clone();
        turn.send(11, move || {
            order2.lock().unwrap().push(11);
            Err("test 11".into())
        });
        let done = turn.join().unwrap();
        let mut slots: Vec<usize> = done.iter().map(|d| d.slot).collect();
        slots.sort_unstable();
        assert_eq!(slots, [3, 5, 9, 11]);
        assert!(done.iter().all(|d| d.list.as_ref().err().is_some_and(|e| e == &format!("test {}", d.slot))));
        assert_eq!(*order.lock().unwrap(), [3, 5, 9, 11]);
        assert!(!turn.used());
        // Nothing handed over: a join waits for nothing.
        assert!(Turn::new().join().unwrap().is_empty());
    }
}
