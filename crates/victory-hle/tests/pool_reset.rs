//! What the calls that give a page pool's free pages back do, measured on a
//! section made the way `xmem.rs` makes the title's page pool: pagefile
//! backed, `SEC_RESERVE`, committed through our own view of the whole
//! section, and shown to the "title" by `MapViewOfFile3` over a
//! placeholder. No game and no card.
//!
//! Run by hand, with little else running (the numbers of available memory
//! are the whole PC's):
//! `cargo test -p victory-hle --test pool_reset -- --ignored --nocapture`
//!
//! Each case has its own 64 MiB of the section, written through our view
//! (the first 8 bytes of every 4 KiB page: every page dirty), then:
//! - a: `VirtualAlloc(MEM_RESET)` through our view;
//! - b: `MEM_RESET` and `VirtualUnlock` through our view
//!   (`VICTORY_POOL_GIVE_BACK=2`);
//! - c: `VirtualUnlock` alone;
//! - d: `DiscardVirtualMemory`;
//! - e: `VirtualFree(MEM_DECOMMIT)` (the docs say it must fail on a section);
//! - f: as b, with the title's view read first (the page in two working-set
//!   entries), then b again through the title's view;
//! - g: as b, then written again and unlocked: the new bytes must be there.
//!
//! The table: what the call returned and took, our view's and the title
//! view's pages in the working set before and after, the process's working
//! set, the PC's available memory right after and a second later, and what
//! reading the pages back gives (the bytes written, zeros, other).
//! Only the calls the give-back uses are asserted to succeed.
#![cfg(windows)]

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NOT_LOCKED, GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, DiscardVirtualMemory, FILE_MAP_WRITE, MEM_COMMIT, MEM_DECOMMIT, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, MEM_RESET, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, MapViewOfFile3, PAGE_NOACCESS, PAGE_READWRITE, SEC_RESERVE, UnmapViewOfFile, VirtualAlloc,
    VirtualAlloc2, VirtualFree, VirtualUnlock,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, K32QueryWorkingSetEx, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const MIB: usize = 1 << 20;
const CHUNK: usize = 64 * MIB;
const SMALL: usize = 4096;

/// Pages of `[at, at + len)` in the process's working set, in bytes.
fn resident(at: usize, len: usize) -> usize {
    let mut asked: Vec<[usize; 2]> = (at..at + len).step_by(SMALL).map(|a| [a, 0]).collect();
    // SAFETY: our own process; `asked` holds that many entries of two words.
    let ok = unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) };
    assert_ne!(ok, 0, "K32QueryWorkingSetEx");
    asked.iter().filter(|a| a[1] & 1 != 0).count() * SMALL
}

/// The process's working set and the PC's available memory, in bytes.
fn memory() -> (u64, u64) {
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (c.WorkingSetSize as u64, m.ullAvailPhys)
}

/// Writes `tag` and the offset into the first 8 bytes of every 4 KiB page.
fn fill(at: usize, len: usize, tag: u64) {
    for o in (0..len).step_by(SMALL) {
        // SAFETY: committed read-write bytes of a view this test owns.
        unsafe { ((at + o) as *mut u64).write_volatile(tag ^ o as u64) };
    }
}

/// Reads every 4 KiB page back: bytes as `tag` wrote them, zeros, other.
fn read_back(at: usize, len: usize, tag: u64) -> [usize; 3] {
    let mut n = [0; 3];
    for o in (0..len).step_by(SMALL) {
        // SAFETY: as in `fill`.
        let v = unsafe { ((at + o) as *const u64).read_volatile() };
        n[if v == tag ^ o as u64 {
            0
        } else if v == 0 {
            1
        } else {
            2
        }] += SMALL;
    }
    n
}

/// One row of the table.
struct Row {
    case: &'static str,
    result: String,
    us: u128,
    ours: (usize, usize),
    title: (usize, usize),
    working: i64,
    available: (i64, i64),
    back: [usize; 3],
}

fn mb(v: usize) -> String {
    format!("{:.0}", v as f64 / MIB as f64)
}

fn smb(v: i64) -> String {
    format!("{:+.0}", v as f64 / MIB as f64)
}

/// Runs `call` on a chunk filled with `tag` (ours at `at`, the title's at
/// `title`), measuring around it; `call` returns what it says of the calls.
fn case(name: &'static str, at: usize, title: usize, tag: u64, read_title: bool, call: impl FnOnce() -> String) -> Row {
    fill(at, CHUNK, tag);
    if read_title {
        let _ = read_back(title, CHUNK, tag);
    }
    let ours_before = resident(at, CHUNK);
    let title_before = resident(title, CHUNK);
    let (working, available) = memory();
    let started = std::time::Instant::now();
    let result = call();
    let us = started.elapsed().as_micros();
    let ours_after = resident(at, CHUNK);
    let title_after = resident(title, CHUNK);
    let (working_after, available_after) = memory();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let (_, available_later) = memory();
    let back = read_back(at, CHUNK, tag);
    Row {
        case: name,
        result,
        us,
        ours: (ours_before, ours_after),
        title: (title_before, title_after),
        working: working_after as i64 - working as i64,
        available: (available_after as i64 - available as i64, available_later as i64 - available as i64),
        back,
    }
}

/// "ok", or "error N" with the last error.
fn said(ok: bool) -> String {
    if ok {
        "ok".into()
    } else {
        // SAFETY: plain call.
        format!("error {}", unsafe { GetLastError() })
    }
}

fn reset(at: usize, len: usize) -> bool {
    // SAFETY: committed pages of a view of a pagefile-backed section.
    !unsafe { VirtualAlloc(at as *const c_void, len, MEM_RESET, PAGE_READWRITE) }.is_null()
}

/// `VirtualUnlock` on unlocked memory: TRUE, or FALSE with `ERROR_NOT_LOCKED`
/// (expected; the pages leave the working set all the same).
fn unlock(at: usize, len: usize) -> (bool, String) {
    // SAFETY: committed pages of a view this test owns.
    let done = unsafe { VirtualUnlock(at as *const c_void, len) } != 0;
    // SAFETY: plain call.
    let error = unsafe { GetLastError() };
    if done {
        (true, "ok".into())
    } else if error == ERROR_NOT_LOCKED {
        (true, "FALSE, not locked (expected)".into())
    } else {
        (false, format!("error {error}"))
    }
}

#[test]
#[ignore = "a measurement of the PC it runs on; uses 448 MB of RAM"]
fn page_pool_give_back_calls() {
    const CASES: usize = 7;
    let len = CASES * CHUNK;
    // SAFETY: plain section creation, as `XMemAllocatePhysicalPages` does.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE | SEC_RESERVE,
            (len as u64 >> 32) as u32,
            len as u32,
            std::ptr::null(),
        )
    };
    assert!(!handle.is_null(), "CreateFileMappingW");
    // Our own view of the whole section (`Section::window`), committed.
    // SAFETY: the whole of a section this test owns.
    let ours = unsafe { MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, len) }.Value as usize;
    assert_ne!(ours, 0, "MapViewOfFile");
    // SAFETY: a view of a reserved section.
    assert!(!unsafe { VirtualAlloc(ours as *const c_void, len, MEM_COMMIT, PAGE_READWRITE) }.is_null(), "commit");
    // The title's view: over a placeholder (`XMemVirtualAlloc`, `show`).
    // SAFETY: a placeholder of our choosing, then the section over all of it.
    let title = unsafe {
        let placeholder = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        );
        assert!(!placeholder.is_null(), "placeholder");
        let view = MapViewOfFile3(
            handle,
            GetCurrentProcess(),
            placeholder,
            0,
            len,
            MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            std::ptr::null_mut(),
            0,
        );
        assert_eq!(view.Value, placeholder, "MapViewOfFile3 over the placeholder");
        view.Value as usize
    };
    let chunk = |k: usize| (ours + k * CHUNK, title + k * CHUNK);
    let mut rows = Vec::new();
    let mut used_ok = true;

    let (a, at) = chunk(0);
    rows.push(case("a: MEM_RESET", a, at, 0xa1, false, || {
        let ok = reset(a, CHUNK);
        used_ok &= ok;
        said(ok)
    }));
    let (b, bt) = chunk(1);
    rows.push(case("b: MEM_RESET + VirtualUnlock", b, bt, 0xb2, false, || {
        let ok = reset(b, CHUNK);
        let (unlocked, text) = unlock(b, CHUNK);
        used_ok &= ok && unlocked;
        format!("{}; {text}", said(ok))
    }));
    let (c, ct) = chunk(2);
    rows.push(case("c: VirtualUnlock", c, ct, 0xc3, false, || {
        let (unlocked, text) = unlock(c, CHUNK);
        used_ok &= unlocked;
        text
    }));
    let (d, dt) = chunk(3);
    rows.push(case("d: DiscardVirtualMemory", d, dt, 0xd4, false, || {
        // SAFETY: committed read-write pages of a view this test owns.
        let error = unsafe { DiscardVirtualMemory(d as *mut c_void, CHUNK) };
        if error == 0 { "ok".into() } else { format!("error {error}") }
    }));
    let (e, et) = chunk(4);
    rows.push(case("e: VirtualFree(MEM_DECOMMIT)", e, et, 0xe5, false, || {
        // SAFETY: a view of a section: the call is expected to refuse.
        let done = unsafe { VirtualFree(e as *mut c_void, CHUNK, MEM_DECOMMIT) } != 0;
        let text = said(done);
        if done {
            // (Committed again, so that reading back does not fault.)
            // SAFETY: a view of a reserved section.
            unsafe { VirtualAlloc(e as *const c_void, CHUNK, MEM_COMMIT, PAGE_READWRITE) };
        }
        text
    }));
    let (f, ft) = chunk(5);
    rows.push(case("f: title view read, then b through ours", f, ft, 0xf6, true, || {
        let ok = reset(f, CHUNK);
        let (unlocked, text) = unlock(f, CHUNK);
        used_ok &= ok && unlocked;
        format!("{}; {text}", said(ok))
    }));
    // f2: the same pages, now through the title's view too.
    fill(f, CHUNK, 0xf7);
    let _ = read_back(ft, CHUNK, 0xf7);
    let (f_ours, f_title) = (resident(f, CHUNK), resident(ft, CHUNK));
    let (working, available) = memory();
    let started = std::time::Instant::now();
    let both = reset(f, CHUNK) && reset(ft, CHUNK);
    let (u1, _) = unlock(f, CHUNK);
    let (u2, text) = unlock(ft, CHUNK);
    let us = started.elapsed().as_micros();
    let (working_after, available_after) = memory();
    let (ours_after, title_after) = (resident(f, CHUNK), resident(ft, CHUNK));
    std::thread::sleep(std::time::Duration::from_secs(1));
    let (_, available_later) = memory();
    rows.push(Row {
        case: "f2: title view read, b through both views",
        result: format!("{}; {text}", said(both && u1 && u2)),
        us,
        ours: (f_ours, ours_after),
        title: (f_title, title_after),
        working: working_after as i64 - working as i64,
        available: (available_after as i64 - available as i64, available_later as i64 - available as i64),
        back: read_back(f, CHUNK, 0xf7),
    });
    let (g, gt) = chunk(6);
    rows.push(case("g: b, then written again and unlocked", g, gt, 0x17, false, || {
        let ok = reset(g, CHUNK);
        let (unlocked, _) = unlock(g, CHUNK);
        fill(g, CHUNK, 0x17);
        let (again, text) = unlock(g, CHUNK);
        used_ok &= ok && unlocked && again;
        format!("{}; {text}", said(ok))
    }));

    eprintln!(
        "\n{:<44} | {:<34} | {:>8} | {:>13} | {:>13} | {:>8} | {:>14} | {:>15}",
        "case (64 MiB each)", "result", "us", "ours MB", "title MB", "WS MB", "avail MB +0/+1s", "back old/0/other"
    );
    for r in &rows {
        eprintln!(
            "{:<44} | {:<34} | {:>8} | {:>5} -> {:>4} | {:>5} -> {:>4} | {:>8} | {:>6} / {:>5} | {:>4} / {:>3} / {:>3}",
            r.case,
            r.result,
            r.us,
            mb(r.ours.0),
            mb(r.ours.1),
            mb(r.title.0),
            mb(r.title.1),
            smb(r.working),
            smb(r.available.0),
            smb(r.available.1),
            mb(r.back[0]),
            mb(r.back[1]),
            mb(r.back[2]),
        );
    }
    eprintln!("(\"back\" reads every page again after the measurement: it faults them in.)");

    // SAFETY: views and a handle this test owns.
    unsafe {
        UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: ours as *mut c_void });
        UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: title as *mut c_void });
        CloseHandle(handle);
    }
    assert!(used_ok, "MEM_RESET and VirtualUnlock (TRUE or ERROR_NOT_LOCKED) must succeed on a view of a pagefile-backed section");
}
