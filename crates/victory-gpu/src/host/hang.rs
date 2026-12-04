//! What stands still when the frames stop: said by the hang watch of
//! `victory-loader` (`VICTORY_HANG_DUMP`, after its dump), through
//! [`crate::hang_report`].
//!
//! Round 12's two hangs at load-in (runs ab49-r12-spread and -all-2, frame
//! 1909) were the card not finishing a submission already on the drawing
//! queue: the send stage idle (all handed submissions sent with their
//! signals), the relay waiting for the host's fence to reach the first
//! flight, the lane waiting for the relay with the submission lock held
//! (lists in the air at their most), the title's thread behind the lane. The
//! dumps could not say what the card was at: no fence value is in them. This
//! says the fences and what is in the air, the hardware ray tracing in it
//! (an acceleration structure built over garbage, or a traversal of a broken
//! one, keeps the card busy for ever as well as an indirect argument does),
//! and the last things done to the host's objects (the trail).
//!
//! `VICTORY_HANG_REMOVE=1` (off by default): then the host device is
//! removed, so that the device-removed data (`VICTORY_D3D12_DRED=light` or
//! `=1`, diagnostics builds) names the list and the command the card stood
//! in, and the run ends there.
//!
//! Nothing here waits for a lock the stuck threads may hold: each is tried,
//! a few times, and said to be held if it stays so.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{HostList, LINE, Late, Line};

/// The last value of the host's fence given to a submission sent ahead
/// (handed to the send stage, or sent at once; settles and waited
/// submissions give values too, not noted here).
pub(super) static HANDED: AtomicU64 = AtomicU64::new(0);

/// Hardware ray tracing recorded in a list ([`HostList::note_rt`]), for
/// this report: kept with the list until it is reset.
#[derive(Clone, Copy, Default)]
pub(crate) struct RtWork {
    /// Waves of bottom-level builds (each one call per structure).
    pub(crate) waves: u32,
    /// Bottom-level builds and refits.
    pub(crate) blas: u32,
    /// Their geometries, triangles (by indices, else vertices) and boxes.
    pub(crate) geoms: u64,
    pub(crate) triangles: u64,
    pub(crate) boxes: u64,
    /// The most triangles of one structure.
    pub(crate) biggest: u64,
    /// Top-level builds and their instances.
    pub(crate) tlas: u32,
    pub(crate) instances: u64,
    /// Dispatches of programs with ray queries (lifted traversal loops), and
    /// their groups; indirect ones apart (their counts are the card's).
    pub(crate) traces: u32,
    pub(crate) trace_groups: u64,
    pub(crate) indirect_traces: u32,
}

impl RtWork {
    fn add(&mut self, o: &RtWork) {
        self.waves += o.waves;
        self.blas += o.blas;
        self.geoms += o.geoms;
        self.triangles += o.triangles;
        self.boxes += o.boxes;
        self.biggest = self.biggest.max(o.biggest);
        self.tlas += o.tlas;
        self.instances += o.instances;
        self.traces += o.traces;
        self.trace_groups += o.trace_groups;
        self.indirect_traces += o.indirect_traces;
    }

    fn is_empty(&self) -> bool {
        self.waves == 0 && self.tlas == 0 && self.traces == 0 && self.indirect_traces == 0
    }

    fn text(&self) -> String {
        if self.is_empty() {
            return "no hardware ray tracing".to_owned();
        }
        format!(
            "{} BLAS waves of {} builds ({} geometries, {} triangles, {} boxes, the biggest {} triangles), {} TLAS builds of {} \
             instances, {} dispatches that trace ({} groups), {} indirect ones",
            self.waves,
            self.blas,
            self.geoms,
            self.triangles,
            self.boxes,
            self.biggest,
            self.tlas,
            self.instances,
            self.traces,
            self.trace_groups,
            self.indirect_traces
        )
    }
}

/// `VICTORY_HANG_REMOVE=1`: the device is removed after the report.
fn remove() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HANG_REMOVE").is_some_and(|v| v == "1"))
}

/// `lock` tried for up to about a second.
fn tried<T>(lock: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    for _ in 0..20 {
        match lock.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    None
}

/// The flights of the line, oldest first: number, fence value, host lists.
fn flights(line: &Line) -> Vec<(u64, u64, Vec<&HostList>)> {
    line.line
        .iter()
        .filter_map(|l| match l {
            Late::Run(f) => Some((f.number, f.fence, f.order.iter().map(|&i| f.lists[i].host()).collect())),
            _ => None,
        })
        .collect()
}

/// A flight's hardware ray tracing and pipelines (each list's tried).
fn flight_work(lists: &[&HostList]) -> (RtWork, usize, std::collections::BTreeSet<String>) {
    let mut work = RtWork::default();
    let mut held = 0;
    let mut pipelines = std::collections::BTreeSet::new();
    for list in lists {
        match list.deferred.try_lock() {
            Ok(d) => work.add(&d.rt),
            Err(TryLockError::Poisoned(p)) => work.add(&p.into_inner().rt),
            Err(TryLockError::WouldBlock) => held += 1,
        }
        if let Ok(names) = list.pipelines.try_lock() {
            pipelines.extend(names.iter().cloned());
        }
    }
    (work, held, pipelines)
}

/// Says in the log what stands still (the module's text); with
/// [`remove`], removes the device and ends the run with the device-removed
/// data. Called on the hang watch's thread.
pub(crate) fn report() {
    let Some(host) = super::host() else {
        tracing::warn!("hang report: no host device made");
        return;
    };
    // SAFETY: plain queries of our fence and device.
    let (done, removed) = unsafe { (host.fence.GetCompletedValue(), host.device.GetDeviceRemovedReason().err()) };
    let handed = HANDED.load(Ordering::Acquire);
    let stage = if super::send_stage::on() {
        match super::send_stage::counts() {
            Some((given, sent, waiting)) => format!(
                "send stage: {given} jobs given, {sent} sent, {waiting} waiting; the last value on the queue {}",
                super::send_stage::sent_fence()
            ),
            None => format!("send stage: its lock held; the last value on the queue {}", super::send_stage::sent_fence()),
        }
    } else {
        "send stage off".to_owned()
    };
    let up = match super::upq::state() {
        Some(Some((completed, sent))) => format!("up queue: its fence at {completed} of {sent} signalled"),
        Some(None) => "up queue not made".to_owned(),
        None => "up queue: its lock held".to_owned(),
    };
    tracing::warn!(
        "hang report: the host's fence is at {done}, the last value given to a submission sent ahead {handed}; {stage}; {up}{}",
        removed.map(|e| format!("; the device is removed: {e}")).unwrap_or_default()
    );
    match tried(&LINE) {
        Some(line) => {
            let flights = flights(&line);
            tracing::warn!(
                "hang report: the line: {} things, {} flights, {} host lists in the air (VICTORY_LATE_MOST {}), the last flight's \
                 value {}, a settle under way {}, {} bottom-of-pipe writes being landed",
                line.line.len(),
                flights.len(),
                line.lists,
                super::late_most(),
                line.target,
                line.settling,
                line.in_hand.len()
            );
            let mut all = RtWork::default();
            for (k, (number, fence, lists)) in flights.iter().enumerate() {
                let (work, held, pipelines) = flight_work(lists);
                all.add(&work);
                // The first one the card has not run is where it stands: all
                // its pipelines; the others' ray tracing only.
                let first = *fence > done && flights[..k].iter().all(|f| f.1 <= done);
                if first {
                    tracing::warn!(
                        "hang report: the first flight not run: submission {number}, value {fence}, {} lists{}: {}; its pipelines \
                         {pipelines:?}",
                        lists.len(),
                        if held > 0 { format!(" ({held} lists' notes held)") } else { String::new() },
                        work.text()
                    );
                } else if !work.is_empty() && k < 48 {
                    tracing::warn!(
                        "hang report: flight of submission {number}, value {fence}{}, {} lists: {}",
                        if *fence <= done { " (run)" } else { "" },
                        lists.len(),
                        work.text()
                    );
                }
            }
            tracing::warn!("hang report: in all the flights: {}", all.text());
        }
        None => tracing::warn!("hang report: the line's lock is held"),
    }
    tracing::warn!("hang report: {}", super::removal_context());
    if !remove() {
        return;
    }
    let Ok(device5) = host.device.cast::<ID3D12Device5>() else {
        tracing::warn!("hang report: VICTORY_HANG_REMOVE=1, and the device cannot be removed (no ID3D12Device5)");
        return;
    };
    tracing::warn!(
        "hang report: the host device is removed now (VICTORY_HANG_REMOVE=1){}",
        if super::dred_on() || super::dred_light() {
            ""
        } else {
            "; without breadcrumbs (VICTORY_D3D12_DRED=light or =1, diagnostics builds) the list and command are not named"
        }
    );
    // SAFETY: a plain call; every later use of the device fails, as at a
    // loss.
    unsafe { device5.RemoveDevice() };
    for _ in 0..100 {
        // SAFETY: a plain query.
        if unsafe { host.device.GetDeviceRemovedReason() }.is_err() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let data = match tried(&LINE) {
        Some(line) => {
            let runs: Vec<&HostList> = flights(&line).into_iter().flat_map(|f| f.2).collect();
            host.removal_data(&runs)
        }
        None => host.removal_data(&[]),
    };
    super::fail(format_args!(
        "the frames stood still and the host device was removed on purpose (VICTORY_HANG_REMOVE=1){}",
        if data.is_empty() { "; no device-removed data".to_owned() } else { data }
    ));
}
