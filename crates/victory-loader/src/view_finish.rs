//! The title's view finish job no longer turns for ever on an object its
//! frame's instance map does not hold (`VICTORY_VIEW_FINISH_FIX=1`, off by
//! default): the Chapter 1 binoculars hang. After larp cf2ef8f (PR 103),
//! checked against our image, placed one call further in.
//!
//! What the title does (game_scarlett_master.exe 1.0.2.1, image offsets): the
//! view finish job `frameheap_view_finish_fill_items(vis)` +0x31890 walks the
//! view's CPU instance list (+0x8563f08, 16 bytes a view: a u32 count at +4,
//! the entries at +8; 24-byte entries, the object at +0, the entity at +8)
//! and, for each entity with an item for the view, calls `fill(.., object,
//! item, ..)` +0x50eb750 (its one caller, +0x3195d; the result unused). That
//! one makes the object's key (its pool's index the byte at +0x30, the pools'
//! descriptors at +0xabbe7c0: base +0, u32 stride +8, generations +0x28; key
//! = index (17 bits) | pool << 17 | generation << 5 in the top ten bits; no
//! object: 0x1ffff) and looks it up in the frame's instance map (u32 count
//! of groups at +0x876fc48, the groups' address at +0x876fc50; 0x90-byte
//! groups of 16 control bytes, the hash's low 7 bits, then 16 eight-byte
//! slots whose u32 key comes first) with a probe that only ends when it finds
//! the key. After the binoculars scene a few objects reach it that were never
//! put in the map: the probe turns for ever, no frame begins, and the title's
//! watchdog ends the process (larp issues 55 and 66).
//!
//! The patch: the first four pushes of `fill` (8 bytes) become a jump to a
//! stub of ours that asks code of ours whether the probe would end (the
//! title's key, the title's probe, over every group once). If it would, the
//! stub runs the pushes and goes on into the title's code, unchanged; if not,
//! it returns at once, so that entry is not drawn in this view this frame
//! (larp leaves the same entries out of the list). Each case is logged (the
//! first 32, then powers of two). Every byte compared first (the function's
//! head, the key, the map's globals, the hash, the probe, the one call);
//! with any one different (another build) nothing is patched, and the
//! offset is said.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::resolution::Site;

/// `fill`: `push r15 ; push r14 ; push r13 ; push r12` (moved: 8 bytes)
/// `| push rsi ; push rdi ; push rbp ; push rbx ; sub rsp, 28h ; mov rsi, r8 ;
/// mov r8, rdx`.
pub const FILL_AT: usize = 0x50e_b750;
pub const FILL_HEAD: [u8; 22] =
    [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x4c, 0x89, 0xc6, 0x49, 0x89, 0xd0];
pub const MOVED: usize = 8;

/// The title's layout, as `fill` reads it.
pub const POOL_AT: usize = 0x30;
pub const POOLS: usize = 0xabb_e7c0;
pub const POOL_STRIDE_AT: usize = 8;
pub const POOL_GENERATIONS_AT: usize = 0x28;
pub const MAP: usize = 0x876_fc48;
pub const MAP_GROUPS_AT: usize = 8;
pub const GROUP: usize = 0x90;
pub const SLOT_KEYS_AT: usize = 0x10;
/// The key of an entry without an object.
pub const NO_OBJECT: u32 = 0x1ffff;

/// What is compared before anything is written (each names the layout above).
pub const CHECKS: [Site; 9] = [
    Site { at: FILL_AT, what: "fill's head", bytes: &FILL_HEAD },
    // movzx ecx, byte [r8+30h] ; lea rax, [+0xabbe7c0] ; xor edx, edx ; mov r10, [rax+rcx*8]
    Site {
        at: 0x50e_b771,
        what: "the object's pool",
        bytes: &[0x41, 0x0f, 0xb6, 0x48, 0x30, 0x48, 0x8d, 0x05, 0x43, 0x30, 0xad, 0x05, 0x31, 0xd2, 0x4c, 0x8b, 0x14, 0xc8],
    },
    // sub rax, [r10] ; mov r11d, [r10+8] ; div r11 ; mov rdx, [r10+28h] ; and eax, 1ffffh ; mov edx, [rdx+rax*4]
    Site {
        at: 0x50e_b78c,
        what: "the object's index and generation",
        bytes: &[
            0x49, 0x2b, 0x02, 0x45, 0x8b, 0x5a, 0x08, 0x49, 0xf7, 0xf3, 0x49, 0x8b, 0x52, 0x28, 0x25, 0xff, 0xff, 0x01, 0x00, 0x8b, 0x14, 0x82,
        ],
    },
    // mov r10d, [+0x876fc48]
    Site { at: 0x50e_b7b1, what: "the map's count", bytes: &[0x44, 0x8b, 0x15, 0x90, 0x44, 0x68, 0x03] },
    // imul eax, eax, 85ebca6bh
    Site { at: 0x50e_b7d7, what: "the hash", bytes: &[0x69, 0xc0, 0x6b, 0xca, 0xeb, 0x85] },
    // imul edx, edx, 0c2b2ae35h
    Site { at: 0x50e_b7e7, what: "the hash", bytes: &[0x69, 0xd2, 0x35, 0xae, 0xb2, 0xc2] },
    // mov rdx, [+0x876fc50]
    Site { at: 0x50e_b7f4, what: "the map's groups", bytes: &[0x48, 0x8b, 0x15, 0x55, 0x44, 0x68, 0x03] },
    // and eax, r10d ; lea rbx, [rax+rax*8] ; shl rbx, 4 ; vpcmpeqb xmm1, xmm0, [rdx+rbx]
    Site {
        at: 0x50e_b80f,
        what: "the probe",
        bytes: &[0x44, 0x21, 0xd0, 0x48, 0x8d, 0x1c, 0xc0, 0x48, 0xc1, 0xe3, 0x04, 0xc5, 0xf9, 0x74, 0x0c, 0x1a],
    },
    // mov r8, rdi ; call fill (the job's call; the result unused after it)
    Site { at: 0x3_195a, what: "the job's call of fill", bytes: &[0x49, 0x89, 0xf8, 0xe8, 0xee, 0x9d, 0x0b, 0x05] },
];

/// Whether `VICTORY_VIEW_FINISH_FIX` asks for it (`1`, `on`, `true`).
pub fn asked() -> bool {
    parse(std::env::var("VICTORY_VIEW_FINISH_FIX").ok().as_deref())
}

pub fn parse(set: Option<&str>) -> bool {
    matches!(set.map(str::trim), Some("1" | "on" | "true"))
}

/// The map's hash of a key (as `fill`).
pub fn hash(key: u32) -> u32 {
    let mut h = (key ^ key >> 16).wrapping_mul(0x85eb_ca6b);
    h = (h ^ h >> 13).wrapping_mul(0xc2b2_ae35);
    h ^ h >> 16
}

/// The key `fill` makes of an object at index `index` of pool `pool` whose
/// index has generation `generation`.
pub fn key(index: u32, pool: u8, generation: u32) -> u32 {
    index & 0x1ffff | (u32::from(pool) & 0x1f) << 17 | generation << 5 & 0xffc0_0000
}

/// Whether the title's probe for `key` ends: some group of the `n` at
/// `groups` (n a power of two) holds it under its tag, looked at in the
/// probe's order, each group once.
///
/// # Safety
/// `groups` holds `n` groups of [`GROUP`] bytes.
pub unsafe fn map_holds(n: u32, groups: usize, key: u32) -> bool {
    let h = hash(key);
    let tag = (h & 0x7f) as u8;
    let mask = n.wrapping_sub(1);
    let mut group = h >> 7 & mask;
    for _ in 0..n {
        let at = groups + GROUP * group as usize;
        for i in 0..16 {
            // SAFETY: inside the group, by the contract.
            let (control, slot) = unsafe {
                ((at as *const u8).add(i).read_volatile(), ((at + SLOT_KEYS_AT + 8 * i) as *const u32).read_unaligned())
            };
            if control == tag && slot == key {
                return true;
            }
        }
        group = group.wrapping_add(1) & mask;
    }
    false
}

/// The image's base, set before the patch is written.
static BASE: AtomicUsize = AtomicUsize::new(0);
/// Entries left out since the start.
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// How many entries were left out since the start (0 without the patch).
pub fn left_out() -> u64 {
    LEFT_OUT.load(Ordering::Relaxed)
}

/// The key `fill` makes for `object` in the image at `base`; `None` where
/// the title would fault there (it does not turn): let it go on as before.
///
/// # Safety
/// `object` is 0 or the object the job passes; the image at `base` is the
/// title's.
unsafe fn object_key(base: usize, object: usize) -> Option<u32> {
    if object == 0 {
        return Some(NO_OBJECT);
    }
    // SAFETY: what `fill` reads next, in its order.
    unsafe {
        let pool = ((object + POOL_AT) as *const u8).read();
        let descriptor = ((base + POOLS + 8 * pool as usize) as *const usize).read_volatile();
        if descriptor == 0 {
            return None;
        }
        let first = (descriptor as *const usize).read();
        let stride = ((descriptor + POOL_STRIDE_AT) as *const u32).read() as usize;
        let generations = ((descriptor + POOL_GENERATIONS_AT) as *const usize).read();
        if stride == 0 || generations == 0 {
            return None;
        }
        let index = (object.wrapping_sub(first) / stride) as u32 & 0x1ffff;
        let generation = ((generations + 4 * index as usize) as *const u32).read();
        Some(key(index, pool, generation))
    }
}

/// Called by the stub at `fill`'s entry with its `object`: 1 to go on into
/// the title's code, 0 to return (the map does not hold the object's key,
/// so the title's probe would never end).
extern "system" fn probe_ends(object: usize) -> u32 {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return 1;
    }
    // SAFETY: the title's globals and the object it passes, read as `fill`
    // is about to read them.
    unsafe {
        let n = ((base + MAP) as *const u32).read_volatile();
        let groups = ((base + MAP + MAP_GROUPS_AT) as *const usize).read_volatile();
        if n == 0 || groups == 0 || !n.is_power_of_two() {
            return 1;
        }
        let Some(key) = object_key(base, object) else {
            return 1;
        };
        if map_holds(n, groups, key) {
            return 1;
        }
        let case = LEFT_OUT.fetch_add(1, Ordering::Relaxed) + 1;
        if case <= 32 || case.is_power_of_two() {
            let entries = ((base + MAP + 4) as *const u32).read_volatile();
            tracing::warn!(
                "view finish: the frame's instance map does not hold object {object:#x} (key {key:#010x}; map {n} groups, \
                 {entries} entries): left out of this view this frame so the title's finish job does not turn for ever \
                 (case {case}, VICTORY_VIEW_FINISH_FIX)"
            );
        }
        0
    }
}

/// `rel32` from the end of an instruction at `end` to `to`.
fn rel(end: usize, to: usize) -> Option<[u8; 4]> {
    Some(i32::try_from(to as i64 - end as i64).ok()?.to_le_bytes())
}

/// The stub at `place` for the function at `function` whose first `moved`
/// bytes are `prologue`: `push rcx ; push rdx ; push r8 ; push r9 ; sub rsp,
/// 28h ; mov rcx, rdx ; mov rax, ours ; call rax ; add rsp, 28h ; pop r9 ;
/// pop r8 ; pop rdx ; pop rcx ; test eax, eax ; jnz +1 ; ret`, the prologue,
/// `jmp` back behind it. (At the entry the stack is 8 off 16; four pushes
/// and 28h make the call's aligned. The four argument registers are put
/// back, the stack arguments not touched.)
fn stub(place: usize, function: usize, prologue: &[u8], ours: usize) -> Option<Vec<u8>> {
    let mut code = vec![0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xd1, 0x48, 0xb8];
    code.extend((ours as u64).to_le_bytes());
    code.extend([0xff, 0xd0, 0x48, 0x83, 0xc4, 0x28, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, 0x85, 0xc0, 0x75, 0x01, 0xc3]);
    code.extend(prologue);
    code.push(0xe9);
    let end = place + code.len() + 4;
    code.extend(rel(end, function + prologue.len())?);
    Some(code)
}

/// What became of the patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Patched {
    Done,
    /// The bytes at this offset are not the ones expected: nothing written.
    Differs(usize),
    /// Nothing written, for this reason.
    Failed(&'static str),
}

/// Applies the patch to the image of `size` bytes at `base`: `checks`
/// compared, then the function at `at`, whose first `moved` bytes are whole
/// instructions of `checks`' first, calls `ours` first.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet; `ours` is an
/// `extern "system" fn(usize) -> u32` that lives as long as the image and
/// does not unwind.
#[cfg(windows)]
pub unsafe fn apply_with(base: usize, size: usize, checks: &[Site], at: usize, moved: usize, ours: usize) -> Patched {
    use crate::constant_ring::{matches, write_code};
    for check in checks {
        // SAFETY: as the caller says.
        match unsafe { matches(base, size, check.at, check.bytes) } {
            Err(why) => return Patched::Failed(why),
            Ok(false) => return Patched::Differs(check.at),
            Ok(true) => {}
        }
    }
    let Some(head) = checks.iter().find(|c| c.at == at).filter(|c| c.bytes.len() >= moved && moved >= 5) else {
        return Patched::Failed("the function's head is not among the bytes compared");
    };
    let function = base + at;
    let Some(place) = crate::console_insn::near(function) else {
        return Patched::Failed("no room for code near the title's");
    };
    let (Some(code), Some(to_stub)) = (stub(place, function, &head.bytes[..moved], ours), rel(function + 5, place)) else {
        return Patched::Failed("out of reach");
    };
    let mut jump = vec![0xe9];
    jump.extend(to_stub);
    jump.resize(moved, 0xcc);
    BASE.store(base, Ordering::Release);
    // SAFETY: our own fresh code memory, which nothing runs yet; then the
    // function's first whole instructions (compared above).
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), place as *mut u8, code.len());
        if let Err(why) = write_code(function, &jump) {
            return Patched::Failed(why);
        }
    }
    Patched::Done
}

/// Applies the patch if `VICTORY_VIEW_FINISH_FIX` asks for it, saying what
/// was done (one line).
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize) -> Option<Patched> {
    if !asked() {
        return None;
    }
    let ours: extern "system" fn(usize) -> u32 = probe_ends;
    // SAFETY: as the caller says; ours is of that signature and aborts
    // rather than unwind.
    let done = unsafe { apply_with(base, size, &CHECKS, FILL_AT, MOVED, ours as usize) };
    match &done {
        Patched::Done => tracing::info!(
            site = format_args!("{FILL_AT:#x}"),
            "view finish: an object the frame's instance map lacks is left out instead of the finish job turning for ever \
             (VICTORY_VIEW_FINISH_FIX)"
        ),
        Patched::Differs(at) => tracing::warn!(
            "view finish: not patched, the title's bytes at title+{at:#x} are not the ones expected (another build?) \
             (VICTORY_VIEW_FINISH_FIX)"
        ),
        Patched::Failed(why) => tracing::warn!(site = format_args!("{FILL_AT:#x}"), "view finish: not patched, {why} (VICTORY_VIEW_FINISH_FIX)"),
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
        assert!(parse(Some("1")));
        assert!(parse(Some("true")));
    }

    /// The compared bytes name the layout the patch reads.
    #[test]
    fn the_checks_name_the_layout() {
        let target = |site: &Site, disp_at: usize, end: usize| {
            let d = i32::from_le_bytes(site.bytes[disp_at..disp_at + 4].try_into().unwrap());
            (site.at + end) as i64 + i64::from(d)
        };
        assert_eq!(CHECKS[1].bytes[4] as usize, POOL_AT);
        assert_eq!(target(&CHECKS[1], 8, 12), POOLS as i64);
        assert_eq!(CHECKS[2].bytes[6] as usize, POOL_STRIDE_AT);
        assert_eq!(CHECKS[2].bytes[13] as usize, POOL_GENERATIONS_AT);
        assert_eq!(target(&CHECKS[3], 3, 7), MAP as i64);
        assert_eq!(u32::from_le_bytes(CHECKS[4].bytes[2..6].try_into().unwrap()), 0x85eb_ca6b);
        assert_eq!(u32::from_le_bytes(CHECKS[5].bytes[2..6].try_into().unwrap()), 0xc2b2_ae35);
        assert_eq!(target(&CHECKS[6], 3, 7), (MAP + MAP_GROUPS_AT) as i64);
        // lea rbx, [rax+rax*8] ; shl rbx, 4: 0x90-byte groups.
        assert_eq!(9 << CHECKS[7].bytes[10], GROUP);
        assert_eq!(target(&CHECKS[8], 4, 8), FILL_AT as i64);
        // Whole instructions moved: four two-byte pushes.
        assert_eq!(&FILL_HEAD[..MOVED], &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54]);
    }

    #[test]
    fn the_key_is_the_titles() {
        assert_eq!(key(5, 4, 0), 5 | 4 << 17);
        assert_eq!(key(0x2_0001, 0x25, 0), 1 | 5 << 17);
        assert_eq!(key(7, 1, 0x3ff << 17), 7 | 1 << 17 | 0xffc0_0000);
        // The finalizer of MurmurHash3.
        assert_eq!(hash(0), 0);
        assert_ne!(hash(1), hash(2));
    }

    /// A made-up map: a key put where the title's inserter would put it is
    /// found; one put nowhere is not, after every group once; one in a later
    /// group (past a full one) is found.
    #[test]
    fn the_probe_finds_what_the_map_holds_and_ends() {
        let n = 8u32;
        let mut map = vec![0x80u8; GROUP * n as usize];
        let put = |map: &mut Vec<u8>, group: u32, slot: usize, key: u32| {
            let at = GROUP * group as usize;
            map[at + slot] = (hash(key) & 0x7f) as u8;
            map[at + SLOT_KEYS_AT + 8 * slot..at + SLOT_KEYS_AT + 8 * slot + 4].copy_from_slice(&key.to_le_bytes());
        };
        let held = key(3, 1, 0);
        put(&mut map, hash(held) >> 7 & (n - 1), 2, held);
        let later = key(9, 4, 1 << 17);
        put(&mut map, (hash(later) >> 7).wrapping_add(3) & (n - 1), 15, later);
        // SAFETY: n groups of GROUP bytes.
        unsafe {
            assert!(map_holds(n, map.as_ptr() as usize, held));
            assert!(map_holds(n, map.as_ptr() as usize, later));
            assert!(!map_holds(n, map.as_ptr() as usize, key(4, 1, 0)));
            assert!(!map_holds(n, map.as_ptr() as usize, NO_OBJECT));
        }
    }

    #[test]
    fn the_stub_asks_then_returns_or_goes_on() {
        let prologue = &FILL_HEAD[..MOVED];
        let code = stub(0x1000, 0x5000, prologue, 0x1122_3344_5566_7788).unwrap();
        assert_eq!(&code[..15], &[0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xd1, 0x48, 0xb8]);
        assert_eq!(u64::from_le_bytes(code[15..23].try_into().unwrap()), 0x1122_3344_5566_7788);
        assert_eq!(&code[23..40], &[0xff, 0xd0, 0x48, 0x83, 0xc4, 0x28, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, 0x85, 0xc0, 0x75, 0x01, 0xc3]);
        assert_eq!(&code[40..48], prologue);
        assert_eq!(code[48], 0xe9);
        let end = 0x1000 + code.len();
        assert_eq!(end as i64 + i64::from(i32::from_le_bytes(code[49..53].try_into().unwrap())), 0x5000 + MOVED as i64);
    }

    #[cfg(windows)]
    #[test]
    fn the_patched_function_is_left_or_run_with_all_its_arguments() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        extern "system" fn ours(object: usize) -> u32 {
            u32::from(object != 0xdead)
        }
        // A fake function with fill's first four pushes that returns rcx +
        // rdx + r8 + r9 + its fifth argument (`lea rax, [rcx+rdx] ; add rax,
        // r8 ; add rax, r9 ; add rax, [rsp+48h] ; pop r12 ; pop r13 ; pop r14
        // ; pop r15 ; ret`).
        let mut body = FILL_HEAD[..MOVED].to_vec();
        body.extend([
            0x48, 0x8d, 0x04, 0x11, 0x4c, 0x01, 0xc0, 0x4c, 0x01, 0xc8, 0x48, 0x03, 0x44, 0x24, 0x48, 0x41, 0x5c, 0x41, 0x5d, 0x41, 0x5e, 0x41,
            0x5f, 0xc3,
        ]);
        let head: &'static [u8] = Box::leak(body.clone().into_boxed_slice());
        let checks = [Site { at: 0x100, what: "fill's head", bytes: head }];
        // SAFETY: fresh memory of our own, written and run inside it.
        unsafe {
            let image = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
            assert!(!image.is_null());
            let base = image as usize;
            let run: extern "system" fn(usize, usize, usize, usize, usize) -> usize = std::mem::transmute(image.add(0x100));
            // Other bytes there: refused, nothing written.
            assert_eq!(apply_with(base, 0x10000, &checks, 0x100, MOVED, ours as usize), Patched::Differs(0x100));
            assert_eq!(*image.add(0x100), 0);
            std::ptr::copy_nonoverlapping(body.as_ptr(), image.add(0x100), body.len());
            assert_eq!(run(1, 2, 3, 4, 5), 15);
            assert_eq!(apply_with(base, 0x10000, &checks, 0x100, MOVED, ours as usize), Patched::Done);
            // The patched bytes: a jump, int3 for the rest of the pushes.
            assert_eq!(*image.add(0x100), 0xe9);
            assert_eq!(std::slice::from_raw_parts(image.add(0x105), 3), &[0xcc, 0xcc, 0xcc]);
            assert_eq!(run(1, 2, 3, 4, 5), 15, "held: the title's code with all its arguments");
            assert_eq!(run(1, 0xdead, 3, 4, 5), 0, "not held: returned at once");
            assert_eq!(run(10, 20, 30, 40, 50), 150);
            assert_eq!(apply_with(base, 0x10000, &checks, 0x100, MOVED, ours as usize), Patched::Differs(0x100));
            VirtualFree(image.cast(), 0, MEM_RELEASE);
        }
        BASE.store(0, Ordering::Release);
    }
}
