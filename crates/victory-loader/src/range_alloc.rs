//! The title's 16-bit range allocator made safe for long sessions
//! (`VICTORY_RANGE_ALLOC_FIX=1`, off by default). After VIctory-xmem a8df01c
//! (range_allocator.rs), checked against our image.
//!
//! What the title does (game_scarlett_master.exe 1.0.2.1, image offsets): a
//! node array (address at +0x908f020, 20-byte nodes, u16 links), set up by
//! +0x5ba9270 with `n` slots: nodes `0..2n` are the slots' list heads, the
//! free nodes follow from `2n` (u16 at +0x908f02e), and the last two nodes
//! (`count - 2` at +0x908f030 and `count - 1` at +0x908f032) are the two
//! lists' sentinels.
//!
//! - `slot_ensure(this, size, slot)` +0xbc0380 reads a slot's two sizes
//!   without the allocator's lock (the recursive token at +0x76b8e70, taken
//!   by +0x4b40 and given back by +0x4d9dab0), then calls the slot's free and
//!   alloc helpers (+0xbc04d0, +0xbc0530, +0xbc05b0, +0xbc0670), each of which
//!   takes and gives back the lock around itself, and tail-calls +0xbc0750.
//!   Two workers on the same slot can both see it too small and both rebuild
//!   it, writing over a live node: the lists close into a cycle (a walk that
//!   never ends: the watchdog's end at +0x2215c35) or keep a link of -1.
//!   The patch: the function is detoured to ours, which takes the same lock,
//!   calls the title's (the lock is recursive, so its helpers take it again
//!   as before) and gives it back: the check and the rebuild are one step.
//! - `is_free_node(cx)` +0xad52d0 answers `cx >= first_free && cx != [+0x908f030]
//!   && cx != [+0x908f032]`, so a link of 0xffff (-1) passes as a free node
//!   and is followed. The patch: its `je` at +0xad52e2 (0x74) becomes `jbe`
//!   (0x76), so every index from the first sentinel up (both sentinels,
//!   0xffff, anything past the array) answers "not free". The free nodes all
//!   lie below the first sentinel (+0x5ba9270), so none of them changes.
//!
//! Every byte compared first (both functions' heads, the helper's use of the
//! lock, the lock's two functions, the one call of `slot_ensure`); with any one
//! different (another build) nothing is patched, and the offset is said.

use crate::resolution::Site;
use crate::title_buffers::Function;

/// `slot_ensure`: `push rsi ; push rdi ; push rbp ; push rbx ; sub rsp, 28h`
/// (moved: 8 bytes, nothing relative) `| mov ebp, [r8+4] ; mov rdi, r8`.
pub const SLOT_ENSURE: Function = Function {
    name: "range_slot_ensure",
    at: 0xbc_0380,
    head: &[0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x41, 0x8b, 0x68, 0x04, 0x4c, 0x89, 0xc7],
    moved: 8,
};

/// The allocator's recursive lock and its two functions.
pub const LOCK_OBJ: usize = 0x76b_8e70;
pub const LOCK_FN: usize = 0x4b40;
pub const UNLOCK_FN: usize = 0x4d9_dab0;

/// The `je` of `is_free_node` that becomes `jbe`, and the bytes it sits in.
pub const FREE_NODE_JUMP: usize = 0xad_52e2;
pub const JE: u8 = 0x74;
pub const JBE: u8 = 0x76;

/// What is compared before anything is written.
pub const CHECKS: [Site; 5] = [
    // xor eax, eax ; cmp [first_free], cx ; ja +13h ; cmp [sentinel_a], cx ; je +0ah
    Site {
        at: 0xad_52d0,
        what: "is_free_node",
        bytes: &[
            0x31, 0xc0, 0x66, 0x39, 0x0d, 0x55, 0x9d, 0x5b, 0x08, 0x77, 0x13, 0x66, 0x39, 0x0d, 0x4e, 0x9d, 0x5b, 0x08, 0x74, 0x0a,
        ],
    },
    // slot_free_a: lea rcx, [+0x76b8e70] ; call +0x4b40 (the lock this patch takes)
    Site { at: 0xbc_04d8, what: "slot_free_a's lock", bytes: &[0x48, 0x8d, 0x0d, 0x91, 0x89, 0xaf, 0x06, 0xe8, 0x5c, 0x46, 0x44, 0xff] },
    // The lock: push r15 ; push r14 ; push rsi ; push rdi ; push rbp ; push rbx ; sub rsp, 28h ; mov ebp, [rcx+1ch]
    Site {
        at: LOCK_FN,
        what: "the lock's take",
        bytes: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x8b, 0x69, 0x1c],
    },
    // mov rax, [rcx] ; dec dword [rcx+10h] ; jnz +2ah
    Site { at: UNLOCK_FN, what: "the lock's give back", bytes: &[0x48, 0x8b, 0x01, 0xff, 0x49, 0x10, 0x75, 0x2a] },
    // The one call of slot_ensure: call +0xbc0380
    Site { at: 0x82_cd41, what: "the call of slot_ensure", bytes: &[0xe8, 0x3a, 0x36, 0x39, 0x00] },
];

/// Whether `VICTORY_RANGE_ALLOC_FIX` asks for it (`1`, `on`, `true`).
pub fn asked() -> bool {
    parse(std::env::var("VICTORY_RANGE_ALLOC_FIX").ok().as_deref())
}

pub fn parse(set: Option<&str>) -> bool {
    matches!(set.map(str::trim), Some("1" | "on" | "true"))
}

/// The lock's address and its two functions (absolute), and the trampoline
/// to the title's `slot_ensure`; set before the detour is written.
#[cfg(windows)]
static LOCK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(windows)]
static TAKE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(windows)]
static GIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(windows)]
static TITLE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// In place of `slot_ensure(this, size, slot)`: the title's, with the
/// allocator's lock held across it.
#[cfg(windows)]
extern "system" fn slot_ensure_locked(a: usize, b: usize, c: usize, d: usize) -> usize {
    use std::sync::atomic::Ordering::Acquire;
    // SAFETY: all four set (to the title's functions, verified by their
    // bytes) before the detour that leads here was written.
    unsafe {
        let take: extern "system" fn(usize) = std::mem::transmute(TAKE.load(Acquire));
        let give: extern "system" fn(usize) = std::mem::transmute(GIVE.load(Acquire));
        let title: extern "system" fn(usize, usize, usize, usize) -> usize = std::mem::transmute(TITLE.load(Acquire));
        let lock = LOCK.load(Acquire);
        take(lock);
        let result = title(a, b, c, d);
        give(lock);
        result
    }
}

/// What became of the patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Patched {
    Done,
    /// The bytes at this offset are not the ones expected: nothing written.
    Differs(usize),
    /// Nothing written, for this reason.
    Failed(String),
    /// The detour is in place, the jump was not changed, for this reason.
    Partly(String),
}

/// Applies both patches to the image of `size` bytes at `base`, all compared
/// first: `checks`, `function`'s head and the `je` at `jump`; `lock`,
/// `take`, `give` are offsets in the image.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply_with(
    base: usize,
    size: usize,
    checks: &[Site],
    function: &Function,
    jump: usize,
    (lock, take, give): (usize, usize, usize),
) -> Patched {
    use crate::constant_ring::{matches, write_code};
    use std::sync::atomic::Ordering::Release;
    for check in checks {
        // SAFETY: as the caller says.
        match unsafe { matches(base, size, check.at, check.bytes) } {
            Err(why) => return Patched::Failed(format!("{}: {why}", check.what)),
            Ok(false) => return Patched::Differs(check.at),
            Ok(true) => {}
        }
    }
    // SAFETY: as the caller says.
    match unsafe { matches(base, size, jump, &[JE]) } {
        Err(why) => return Patched::Failed(format!("is_free_node's je: {why}")),
        Ok(false) => return Patched::Differs(jump),
        Ok(true) => {}
    }
    if [lock, take, give].iter().any(|at| *at >= size) {
        return Patched::Failed("the lock outside the image".into());
    }
    LOCK.store(base + lock, Release);
    TAKE.store(base + take, Release);
    GIVE.store(base + give, Release);
    let ours: extern "system" fn(usize, usize, usize, usize) -> usize = slot_ensure_locked;
    // SAFETY: as the caller says (the head is compared there too); ours is
    // a function of that signature that lives as long as the process. The
    // trampoline is stored before any title thread runs.
    let trampolines =
        unsafe { crate::title_buffers::apply(base, size, std::slice::from_ref(function), &[(function.name, ours as usize)]) };
    match trampolines {
        Ok(t) => TITLE.store(t[0], Release),
        Err(crate::title_buffers::Refused::Differs(_)) => return Patched::Differs(function.at),
        Err(why) => return Patched::Failed(format!("{why:?}")),
    }
    // SAFETY: the one byte compared above, in the title's code.
    match unsafe { write_code(base + jump, &[JBE]) } {
        Ok(()) => Patched::Done,
        Err(why) => Patched::Partly(why.into()),
    }
}

/// Applies the patches if `VICTORY_RANGE_ALLOC_FIX` asks for them, saying
/// what was done (one line).
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize) -> Option<Patched> {
    if !asked() {
        return None;
    }
    // SAFETY: as the caller says.
    let done = unsafe { apply_with(base, size, &CHECKS, &SLOT_ENSURE, FREE_NODE_JUMP, (LOCK_OBJ, LOCK_FN, UNLOCK_FN)) };
    match &done {
        Patched::Done => tracing::info!(
            slot_ensure = format_args!("{:#x}", SLOT_ENSURE.at),
            is_free_node = format_args!("{FREE_NODE_JUMP:#x}"),
            "range allocator: slot_ensure runs under the allocator's lock, is_free_node refuses -1 (VICTORY_RANGE_ALLOC_FIX)"
        ),
        Patched::Differs(at) => tracing::warn!(
            "range allocator: not patched, the title's bytes at title+{at:#x} are not the ones expected (another build?) \
             (VICTORY_RANGE_ALLOC_FIX)"
        ),
        Patched::Failed(why) => tracing::warn!("range allocator: not patched, {why} (VICTORY_RANGE_ALLOC_FIX)"),
        Patched::Partly(why) => tracing::warn!(
            "range allocator: slot_ensure runs under the lock, but is_free_node at title+{FREE_NODE_JUMP:#x} was not \
             changed: {why} (VICTORY_RANGE_ALLOC_FIX)"
        ),
    }
    Some(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_parsing() {
        assert!(!parse(None));
        assert!(!parse(Some("0")));
        assert!(!parse(Some("off")));
        assert!(parse(Some("1")));
        assert!(parse(Some(" on ")));
    }

    /// The jump sits where the comparison says, and only its opcode changes.
    #[test]
    fn the_jump_is_the_je_of_is_free_node() {
        let site = &CHECKS[0];
        assert_eq!(site.bytes[FREE_NODE_JUMP - site.at], JE);
        assert_eq!(site.bytes[FREE_NODE_JUMP - site.at + 1], 0x0a);
        // Both compares are `cmp word [rip+d], cx` (66 39 0d): ja, then je.
        assert_eq!(&site.bytes[2..5], &[0x66, 0x39, 0x0d]);
        assert_eq!(site.bytes[9], 0x77);
        assert_eq!(&site.bytes[11..14], &[0x66, 0x39, 0x0d]);
        // The lock the helper takes is LOCK_OBJ, by the helper's lea
        // (+0xbc04d8, 7 bytes) and its call (+0xbc04df, 5 bytes).
        let helper = &CHECKS[1];
        let lea = i32::from_le_bytes(helper.bytes[3..7].try_into().unwrap());
        assert_eq!((helper.at + 7) as i64 + i64::from(lea), LOCK_OBJ as i64);
        let call = i32::from_le_bytes(helper.bytes[8..12].try_into().unwrap());
        assert_eq!((helper.at + 12) as i64 + i64::from(call), LOCK_FN as i64);
        // The one call leads to slot_ensure.
        let caller = &CHECKS[4];
        let to = i32::from_le_bytes(caller.bytes[1..5].try_into().unwrap());
        assert_eq!((caller.at + 5) as i64 + i64::from(to), SLOT_ENSURE.at as i64);
        // Whole instructions moved: push x4 (1 each), sub rsp, 28h (4).
        assert_eq!(SLOT_ENSURE.moved, 1 + 1 + 1 + 1 + 4);
    }

    /// The semantics of the changed jump on a model of `is_free_node`:
    /// before, -1 passes; after, nothing from the first sentinel up does,
    /// and every free node below it answers as before.
    #[test]
    fn jbe_refuses_minus_one_and_keeps_the_free_nodes() {
        let (first_free, sentinel_a, sentinel_b) = (16u16, 1000u16, 1001u16);
        let before = |cx: u16| !(first_free > cx) && sentinel_a != cx && sentinel_b != cx;
        let after = |cx: u16| !(first_free > cx) && !(sentinel_a <= cx) && sentinel_b != cx;
        assert!(before(0xffff));
        assert!(!after(0xffff));
        for cx in 0..=u16::MAX {
            if cx < sentinel_a {
                assert_eq!(before(cx), after(cx), "{cx}");
            } else {
                assert!(!after(cx), "{cx}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_patch_compares_then_writes_and_locks_around_the_titles() {
        use std::sync::Mutex;
        use std::sync::atomic::Ordering::SeqCst;
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        static SEEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        extern "system" fn take(_: usize) {
            SEEN.lock().unwrap().push("take");
        }
        extern "system" fn give(_: usize) {
            SEEN.lock().unwrap().push("give");
        }
        // A fake image: at 0x100 a function with slot_ensure's first eight
        // bytes that returns rcx + rdx + r8 (`push rsi ; push rdi ; push rbp
        // ; push rbx ; sub rsp, 28h ; lea rax, [rcx+rdx] ; add rax, r8 ; add
        // rsp, 28h ; pop rbx ; pop rbp ; pop rdi ; pop rsi ; ret`); at 0x200
        // a made-up is_free_node; take and give are ours (made absolute below).
        let mut body = SLOT_ENSURE.head[..8].to_vec();
        body.extend([0x48, 0x8d, 0x04, 0x11, 0x4c, 0x01, 0xc0, 0x48, 0x83, 0xc4, 0x28, 0x5b, 0x5d, 0x5f, 0x5e, 0xc3]);
        let head: &'static [u8] = Box::leak(body.clone().into_boxed_slice());
        let f = Function { name: "range_slot_ensure", at: 0x100, head, moved: 8 };
        let free_node: &'static [u8] = &[0x31, 0xc0, 0x66, 0x39, 0x0d, 0, 0, 0, 0, 0x74, 0x0a];
        let checks = [Site { at: 0x200, what: "is_free_node", bytes: free_node }];
        // SAFETY: fresh memory of our own, written and run inside it.
        unsafe {
            let image = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
            assert!(!image.is_null());
            let base = image as usize;
            std::ptr::copy_nonoverlapping(body.as_ptr(), image.add(0x100), body.len());
            let run: extern "system" fn(usize, usize, usize) -> usize = std::mem::transmute(image.add(0x100));
            assert_eq!(run(1, 2, 3), 6);
            // Other bytes at the check: refused, nothing written.
            assert_eq!(apply_with(base, 0x10000, &checks, &f, 0x209, (0x300, 0x400, 0x500)), Patched::Differs(0x200));
            assert_eq!(*image.add(0x100), 0x56);
            std::ptr::copy_nonoverlapping(free_node.as_ptr(), image.add(0x200), free_node.len());
            // The jump not where it is said: refused, nothing written.
            assert_eq!(apply_with(base, 0x10000, &checks, &f, 0x208, (0x300, 0x400, 0x500)), Patched::Differs(0x208));
            assert_eq!(*image.add(0x100), 0x56);
            assert_eq!(apply_with(base, 0x10000, &checks, &f, 0x209, (0x300, 0x400, 0x500)), Patched::Done);
            // The patched bytes: jbe in place of je, the rest as it was.
            let mut want = free_node.to_vec();
            want[9] = JBE;
            assert_eq!(std::slice::from_raw_parts(image.add(0x200), want.len()), &want[..]);
            assert_eq!(*image.add(0x100), 0xe9, "slot_ensure begins with the jump to ours");
            // Ours with take and give of our own: the title's runs between them.
            TAKE.store(take as usize, SeqCst);
            GIVE.store(give as usize, SeqCst);
            assert_eq!(run(10, 20, 30), 60);
            assert_eq!(*SEEN.lock().unwrap(), ["take", "give"]);
            // Patched: it differs now, and nothing more is done.
            assert!(matches!(apply_with(base, 0x10000, &checks, &f, 0x209, (0x300, 0x400, 0x500)), Patched::Differs(_)));
            VirtualFree(image.cast(), 0, MEM_RELEASE);
        }
    }
}
