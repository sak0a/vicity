//! The title's buffer calls and its two descriptor table fills reach code of
//! ours (`VICTORY_CARD_CLASS`, off by default; round 29): what each buffer
//! is, said where the title makes it, and what the title's CPU writes, said
//! where it ends a write (`victory_gpu::cardclass` keeps the books).
//!
//! The functions (game_scarlett_master.exe 1.0.2.1, image offsets; names and
//! meanings after larp's `crates/larp-game/src/hooks.rs`, whose detours sit at
//! the same places in the same build):
//!
//! - `gbuf_create_resource(buf, init) -> byte` +0x6dc20: a buffer's memory
//!   (its own allocation when `init` is null or its +0x10 is 0), its resource
//!   object, +0x18 the memory;
//! - `gbuf_ring_fill(ring, flags, factory) -> byte` +0x24959d0: makes a ring's
//!   members through `gbuf_create_resource`, on the calling thread;
//! - `tex_lock(lock) -> byte` +0x5121690: points a lock at a texture's or a
//!   buffer's memory;
//! - `gbuf_ring_lock_write(ring, lock) -> bool` +0x5121550: a ring member's
//!   write lock (then `tex_lock`);
//! - `tex_unlock(lock)` +0x4e8abe0: the end of every write window;
//! - `gbuf_release_parts(parts)` +0x4fafe10: gives a buffer's memory back;
//! - `descriptor_table_fill(block, layout, table)` +0x4d9efd0 and its compute
//!   twin +0x4eec8e0: write a descriptor table whole.
//!
//! The patch, per function: its first whole instructions (pushes, a frame's
//! allocation, plain moves: nothing relative to where they are) go into a
//! trampoline of ours, followed by a jump back behind them; the function's
//! first five bytes become a jump to a gate near it that jumps to a function
//! of ours, which calls the trampoline as the title's own. Every function's
//! first bytes are compared first, and with any one different (another
//! build) none is patched, and that is said.

/// A title function detoured whole.
#[derive(Debug, Clone, Copy)]
pub struct Function {
    pub name: &'static str,
    /// Its offset in the image.
    pub at: usize,
    /// Its first bytes as compared: what is moved, and more.
    pub head: &'static [u8],
    /// How many of them are moved into the trampoline (whole instructions,
    /// five bytes or more, none relative to where it is).
    pub moved: usize,
}

/// game_scarlett_master.exe 1.0.2.1 (bytes read from the image; larp's table
/// says the same).
pub const FUNCTIONS: [Function; 8] = [
    // push r15 ; push r14 ; push rsi | push rdi ; push rbp ; push rbx ; sub rsp, 98h
    Function {
        name: "gbuf_create_resource",
        at: 0x6_dc20,
        head: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x98, 0x00, 0x00, 0x00],
        moved: 5,
    },
    // push r15 ; push r14 ; push r12 | push rsi ; push rdi ; push rbx ; sub rsp, 28h
    Function {
        name: "gbuf_ring_fill",
        at: 0x249_59d0,
        head: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28],
        moved: 6,
    },
    // push r15 ; push r14 ; push r13 | push r12 ; push rsi ; push rdi ; push rbp ; push rbx ; sub rsp, 6f8h
    Function {
        name: "tex_lock",
        at: 0x512_1690,
        head: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0xf8, 0x06, 0x00, 0x00],
        moved: 6,
    },
    // push rsi ; push rdi ; push rbx ; sub rsp, 20h | mov eax, [rip+...]
    Function { name: "gbuf_ring_lock_write", at: 0x512_1550, head: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x8b, 0x05], moved: 7 },
    // mov r8, rcx ; mov rcx, [rcx+10h] | test rcx, rcx ; jnz +1 ; ret
    Function {
        name: "tex_unlock",
        at: 0x4e8_abe0,
        head: &[0x49, 0x89, 0xc8, 0x48, 0x8b, 0x49, 0x10, 0x48, 0x85, 0xc9, 0x75, 0x01, 0xc3],
        moved: 7,
    },
    // push rsi ; sub rsp, 20h | mov rsi, rcx ; mov rcx, [rcx] ; call
    Function {
        name: "gbuf_release_parts",
        at: 0x4fa_fe10,
        head: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x48, 0x8b, 0x09, 0xe8],
        moved: 5,
    },
    // push r15 ; push r14 ; push r13 | push r12 ; push rsi ; push rdi ; push rbp ; push rbx ; sub rsp, 28h ; cmp byte [rdx+0bh], 0
    Function {
        name: "descriptor_table_fill",
        at: 0x4d9_efd0,
        head: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x80, 0x7a, 0x0b, 0x00],
        moved: 6,
    },
    // The same head.
    Function {
        name: "cctx_descriptor_table_fill",
        at: 0x4ee_c8e0,
        head: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x80, 0x7a, 0x0b, 0x00],
        moved: 6,
    },
];

/// A gate: `jmp [rip+0]` and the address (14 bytes).
const GATE: usize = 14;

/// `rel32` from the end of an instruction at `end` to `to`.
fn rel(end: usize, to: usize) -> Option<[u8; 4]> {
    Some(i32::try_from(to as i64 - end as i64).ok()?.to_le_bytes())
}

/// The code for `f` placed at `place` (its image at `base`): the gate to
/// `ours`, then the trampoline (the moved bytes, a jump back behind them);
/// and the bytes that go over the function's first `moved`: a jump to the
/// gate, `int3` for the rest. `None`: out of reach.
fn code(f: &Function, base: usize, place: usize, ours: usize) -> Option<(Vec<u8>, Vec<u8>)> {
    let function = base + f.at;
    let mut stub = vec![0xff, 0x25, 0, 0, 0, 0];
    stub.extend((ours as u64).to_le_bytes());
    stub.extend(&f.head[..f.moved]);
    stub.push(0xe9);
    let end = place + stub.len() + 4;
    stub.extend(rel(end, function + f.moved)?);
    let mut over = vec![0xe9];
    over.extend(rel(function + 5, place)?);
    over.resize(f.moved, 0xcc);
    Some((stub, over))
}

/// Room each function's code takes in the region, rounded.
const ROOM: usize = 64;

/// Why the functions were not detoured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// A function's first bytes are not the ones expected (another build?):
    /// none was patched.
    Differs(&'static str),
    /// No function was patched, for this reason.
    Failed(String),
    /// Some were patched before one could not be (they work as patched; the
    /// rest as the title's): the names patched, and why the next was not.
    Partly(Vec<&'static str>, String),
}

/// Detours every function of `functions` in the image of `size` bytes at
/// `base` to the function of ours `ours` names for it (`extern "system"
/// fn(usize, usize, usize, usize) -> usize`, which calls the title's through
/// the trampoline returned for it). All or none, but for a failure of
/// Windows midway ([`Refused::Partly`]). The trampolines, by function.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet; each of `ours` is
/// a function of ours of that signature that lives as long as the image.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize, functions: &[Function], ours: &[(&str, usize)]) -> Result<Vec<usize>, Refused> {
    use crate::constant_ring::{matches, write_code};
    for f in functions {
        if f.moved < 5 || f.moved > f.head.len() {
            return Err(Refused::Failed(format!("{}: the layout moves {} of {} bytes", f.name, f.moved, f.head.len())));
        }
        if !ours.iter().any(|(name, _)| *name == f.name) {
            return Err(Refused::Failed(format!("{}: no function of ours for it", f.name)));
        }
        // SAFETY: as the caller says.
        match unsafe { matches(base, size, f.at, f.head) } {
            Err(why) => return Err(Refused::Failed(format!("{}: {why}", f.name))),
            Ok(false) => return Err(Refused::Differs(f.name)),
            Ok(true) => {}
        }
    }
    if functions.len() * ROOM > crate::console_insn::STUBS_LEN {
        return Err(Refused::Failed("too many functions for one region".into()));
    }
    let Some(first) = functions.first() else {
        return Ok(Vec::new());
    };
    let Some(region) = crate::console_insn::near(base + first.at) else {
        return Err(Refused::Failed("no room for code near the title's".into()));
    };
    let mut planned = Vec::with_capacity(functions.len());
    for (i, f) in functions.iter().enumerate() {
        let ours = ours.iter().find(|(name, _)| *name == f.name).map_or(0, |o| o.1);
        let place = region + i * ROOM;
        let Some((stub, over)) = code(f, base, place, ours) else {
            return Err(Refused::Failed(format!("{}: out of reach of the region of ours", f.name)));
        };
        // SAFETY: our own fresh code memory (`ROOM` bytes each), which
        // nothing runs yet.
        unsafe { std::ptr::copy_nonoverlapping(stub.as_ptr(), place as *mut u8, stub.len()) };
        planned.push((f, over, place + GATE));
    }
    let mut done: Vec<&'static str> = Vec::new();
    let mut trampolines = Vec::with_capacity(functions.len());
    for (f, over, trampoline) in planned {
        // SAFETY: the function's first whole instructions, compared above.
        if let Err(why) = unsafe { write_code(base + f.at, &over) } {
            let why = format!("{}: {why}", f.name);
            return Err(if done.is_empty() { Refused::Failed(why) } else { Refused::Partly(done, why) });
        }
        done.push(f.name);
        trampolines.push(trampoline);
    }
    Ok(trampolines)
}

/// Reads nothing itself: the switch is `victory_gpu::cardclass`'s. Places
/// the detours and says what was done; the trampolines by name, or why not.
///
/// # Safety
/// As [`apply`].
#[cfg(windows)]
pub unsafe fn apply_said(base: usize, size: usize, ours: &[(&'static str, usize)]) -> Result<Vec<(&'static str, usize)>, String> {
    // SAFETY: as the caller says.
    match unsafe { apply(base, size, &FUNCTIONS, ours) } {
        Ok(trampolines) => {
            let names: Vec<&str> = FUNCTIONS.iter().map(|f| f.name).collect();
            tracing::info!(
                functions = ?names,
                "card classes: the title's buffer calls and table fills are detoured to ours, each one's first bytes found as \
                 expected (VICTORY_CARD_CLASS)"
            );
            Ok(FUNCTIONS.iter().map(|f| f.name).zip(trampolines).collect())
        }
        Err(Refused::Differs(name)) => {
            let at = FUNCTIONS.iter().find(|f| f.name == name).map_or(0, |f| f.at);
            let why = format!("{name} at title+{at:#x} does not begin with the bytes expected (another build?): nothing patched");
            tracing::warn!("card classes: {why} (VICTORY_CARD_CLASS off for this run)");
            Err(why)
        }
        Err(Refused::Failed(why)) => {
            tracing::warn!("card classes: not patched, {why} (VICTORY_CARD_CLASS off for this run)");
            Err(why)
        }
        Err(Refused::Partly(done, why)) => {
            tracing::warn!(
                ?done,
                "card classes: patched in part, then {why}; the patched functions call the title's as before (VICTORY_CARD_CLASS off \
                 for this run)"
            );
            Err(why)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The heads move whole instructions only: the moved bytes end where an
    /// instruction ends (by the encodings written beside each).
    #[test]
    fn the_layout_moves_whole_instructions() {
        // (Instruction lengths from the start, per function.)
        let lengths: [&[usize]; 8] = [
            &[2, 2, 1, 1, 1, 1, 7],
            &[2, 2, 2, 1, 1, 1, 4],
            &[2, 2, 2, 2, 1, 1, 1, 1, 7],
            &[1, 1, 1, 4],
            &[3, 4, 3, 2, 1],
            &[1, 4, 3, 3],
            &[2, 2, 2, 2, 1, 1, 1, 1, 4, 4],
            &[2, 2, 2, 2, 1, 1, 1, 1, 4, 4],
        ];
        for (f, lengths) in FUNCTIONS.iter().zip(lengths) {
            let mut ends = vec![0];
            for l in lengths {
                ends.push(ends.last().unwrap() + l);
            }
            assert!(ends.contains(&f.moved), "{}: {} bytes moved cut an instruction", f.name, f.moved);
            assert!(f.moved >= 5 && f.moved <= f.head.len(), "{}", f.name);
            // (A head may end inside an instruction it only compares.)
            assert!(*ends.last().unwrap() <= f.head.len() && f.head.len() - ends.last().unwrap() < 4, "{}", f.name);
        }
        let names: std::collections::HashSet<&str> = FUNCTIONS.iter().map(|f| f.name).collect();
        assert_eq!(names.len(), FUNCTIONS.len());
    }

    #[test]
    fn the_code_jumps_to_ours_and_back() {
        let f = &FUNCTIONS[5];
        let (base, place, ours) = (0x1_4000_0000usize, 0x1_3f00_0000usize, 0x7ff6_1122_3344usize);
        let (stub, over) = code(f, base, place, ours).unwrap();
        assert_eq!(&stub[..6], &[0xff, 0x25, 0, 0, 0, 0]);
        assert_eq!(u64::from_le_bytes(stub[6..14].try_into().unwrap()), ours as u64);
        assert_eq!(&stub[GATE..GATE + f.moved], &f.head[..f.moved]);
        let jump_end = place + stub.len();
        assert_eq!(stub[stub.len() - 5], 0xe9);
        let back = jump_end as i64 + i64::from(i32::from_le_bytes(stub[stub.len() - 4..].try_into().unwrap()));
        assert_eq!(back as usize, base + f.at + f.moved);
        assert!(stub.len() <= ROOM);
        assert_eq!(over.len(), f.moved);
        assert_eq!(over[0], 0xe9);
        let to = (base + f.at + 5) as i64 + i64::from(i32::from_le_bytes(over[1..5].try_into().unwrap()));
        assert_eq!(to as usize, place);
        // Out of reach: refused.
        assert!(code(f, base, base + (3usize << 31), ours).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_detoured_function_runs_ours_then_the_titles() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
        static SEEN: AtomicUsize = AtomicUsize::new(0);
        extern "system" fn ours(a: usize, b: usize, c: usize, d: usize) -> usize {
            SEEN.store(a, SeqCst);
            // SAFETY: the trampoline, a function of that signature.
            let title: extern "system" fn(usize, usize, usize, usize) -> usize = unsafe { std::mem::transmute(ORIGINAL.load(SeqCst)) };
            title(a, b, c, d) + 1000
        }
        // A fake image: at 0x100 a function with `gbuf_release_parts`'s
        // prologue that returns rcx + rdx + r8 + r9 (`push rsi ; sub rsp,
        // 20h ; lea rax, [rcx+rdx] ; add rax, r8 ; add rax, r9 ; add rsp,
        // 20h ; pop rsi ; ret`).
        let head: &'static [u8] = &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8d, 0x04, 0x11];
        let mut body = head.to_vec();
        body.extend([0x4c, 0x01, 0xc0, 0x4c, 0x01, 0xc8, 0x48, 0x83, 0xc4, 0x20, 0x5e, 0xc3]);
        let f = [Function { name: "sum", at: 0x100, head, moved: 5 }];
        // SAFETY: fresh memory of our own, written and run inside it.
        unsafe {
            let image = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
            assert!(!image.is_null());
            std::ptr::copy_nonoverlapping(body.as_ptr(), image.add(0x100), body.len());
            let run: extern "system" fn(usize, usize, usize, usize) -> usize = std::mem::transmute(image.add(0x100));
            assert_eq!(run(1, 2, 3, 4), 10);
            let mine: extern "system" fn(usize, usize, usize, usize) -> usize = ours;
            // Nothing of ours named for it: refused, nothing written.
            assert!(matches!(apply(image as usize, 0x10000, &f, &[("other", mine as usize)]), Err(Refused::Failed(_))));
            assert_eq!(run(1, 2, 3, 4), 10);
            let trampolines = apply(image as usize, 0x10000, &f, &[("sum", mine as usize)]).unwrap();
            ORIGINAL.store(trampolines[0], SeqCst);
            assert_eq!(run(10, 20, 30, 40), 1100, "ours ran, and the title's through the trampoline");
            assert_eq!(SEEN.load(SeqCst), 10);
            // Patched: its bytes differ now, and nothing more is done.
            assert_eq!(apply(image as usize, 0x10000, &f, &[("sum", mine as usize)]), Err(Refused::Differs("sum")));
            VirtualFree(image.cast(), 0, MEM_RELEASE);
        }
    }
}
