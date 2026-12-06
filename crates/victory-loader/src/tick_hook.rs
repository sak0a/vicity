//! The title's game tick calls code of ours first (`VICTORY_ANTILAG2=1` or
//! `VICTORY_TICK_METER=1`; nothing is patched without one of them), so that
//! AMD Anti-Lag 2 can hold the frame's start right before the pads are read,
//! and the tick meter can time each tick to our Present of its frame
//! (`victory_gpu::antilag`).
//!
//! What the title does (game_scarlett_master.exe 1.0.2.1, image offsets):
//! `frame_game_state_ingame_tick_q(state)` +0x812620 is one frame of the
//! game in play, on the title's update thread, called by its state machine
//! with the state object alone. It runs the tick's job graph (the pads are
//! read in it, then the game updates), waits for the render thread and
//! builds the frame's draws. The loading screen does not come through it.
//! (The name, the place and the first five bytes are jaxe's, for the same
//! build: `jaxe-game\src\hooks.rs`, `ingame_tick`;
//! `D:\victory-runs\research\hdr-antilag-fable-1206.md`, 2b. The longer head
//! compared here was read from our image.)
//!
//! The patch: the tick's first two instructions (`push rsi ; sub rsp, 30h`,
//! five bytes) become a jump to code of ours that calls the callback, then
//! runs those instructions and jumps back. The tick's first 17 bytes are
//! compared first; another build is left alone and said so in one line.

use std::sync::OnceLock;

pub use crate::title_quality::Patched;

/// The tick's offset in the image.
pub const TICK_AT: usize = 0x81_2620;
/// `push rsi ; sub rsp, 30h`: the bytes replaced.
pub const PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x30];
/// Its first bytes as compared: the prologue, `mov rsi, rcx ; call +0x450920
/// ; test al, al ; jz +45h`.
pub const HEAD: [u8; 17] = [0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xce, 0xe8, 0xf3, 0xe2, 0xc3, 0xff, 0x84, 0xc0, 0x74, 0x45];

/// `rel32` from the end of an instruction at `end` to `to`.
fn rel(end: usize, to: usize) -> Option<[u8; 4]> {
    Some(i32::try_from(to as i64 - end as i64).ok()?.to_le_bytes())
}

/// The stub at `stub`: `push rcx ; push rdx ; push r8 ; push r9 ; sub rsp,
/// 28h ; mov rax, callback ; call rax ; add rsp, 28h ; pop r9 ; pop r8 ; pop
/// rdx ; pop rcx`, the prologue, `jmp` back behind it. (At the entry the
/// stack is 8 off 16; four pushes and 28h make the call's aligned. The tick
/// takes `rcx` alone; the other three argument registers are kept too, in
/// case.)
fn stub(stub: usize, function: usize, callback: usize) -> Option<Vec<u8>> {
    let mut code = vec![0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x28, 0x48, 0xb8];
    code.extend((callback as u64).to_le_bytes());
    code.extend([0xff, 0xd0, 0x48, 0x83, 0xc4, 0x28, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59]);
    code.extend(PROLOGUE);
    code.push(0xe9);
    let end = stub + code.len() + 4;
    code.extend(rel(end, function + PROLOGUE.len())?);
    Some(code)
}

/// Applies the patch to the image of `size` bytes at `base`, the function
/// at `at` whose first bytes are `head` (starting with [`PROLOGUE`]): it
/// calls `callback()` first.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet; `callback` is an
/// `extern "system" fn()` that lives as long as the image and does not
/// unwind.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize, at: usize, head: &[u8], callback: usize) -> Patched {
    use crate::constant_ring::{matches, write_code};
    if !head.starts_with(&PROLOGUE) {
        return Patched::Failed("the head compared does not start with the prologue replaced");
    }
    // SAFETY: as the caller says.
    match unsafe { matches(base, size, at, head) } {
        Err(why) => return Patched::Failed(why),
        Ok(false) => return Patched::Differs,
        Ok(true) => {}
    }
    let function = base + at;
    let Some(stub_at) = crate::console_insn::near(function) else {
        return Patched::Failed("no room for code near the title's");
    };
    let (Some(code), Some(to_stub)) = (stub(stub_at, function, callback), rel(function + 5, stub_at)) else {
        return Patched::Failed("out of reach");
    };
    let mut jump = vec![0xe9];
    jump.extend(to_stub);
    // SAFETY: our own fresh code memory, which nothing runs yet; then the
    // function's two whole instructions (compared above).
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub_at as *mut u8, code.len());
        if let Err(why) = write_code(function, &jump) {
            return Patched::Failed(why);
        }
    }
    Patched::Done
}

static STATE: OnceLock<Result<(), &'static str>> = OnceLock::new();

/// `None`: not asked for; else whether the tick calls our code (or why not).
pub fn hooked() -> Option<Result<(), &'static str>> {
    STATE.get().copied()
}

/// Applies the patch if `asked` (the caller reads `VICTORY_ANTILAG2` and
/// `VICTORY_TICK_METER`), saying what was done in one line. Whether it was
/// placed is returned too.
///
/// # Safety
/// As [`apply`].
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize, asked: bool, callback: usize) -> Option<Result<(), &'static str>> {
    if !asked {
        return None;
    }
    // SAFETY: as the caller says.
    let done = unsafe { apply(base, size, TICK_AT, &HEAD, callback) };
    let site = format_args!("{TICK_AT:#x}");
    let state = match done {
        Patched::Done => {
            tracing::info!(%site, "tick hook: the title's game tick at title+site calls ours first (VICTORY_ANTILAG2, VICTORY_TICK_METER)");
            Ok(())
        }
        Patched::Differs => {
            tracing::warn!(%site, "tick hook: not placed, the title's bytes there are not the ones expected (another build?); no Anti-Lag 2, no tick meter");
            Err("the game's tick is not the one expected (another build?)")
        }
        Patched::Failed(why) => {
            tracing::warn!(%site, why, "tick hook: not placed; no Anti-Lag 2, no tick meter");
            Err(why)
        }
    };
    let _ = STATE.set(state);
    Some(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_head_is_the_ticks() {
        assert!(HEAD.starts_with(&PROLOGUE));
        // mov rsi, rcx: the state is kept in rsi.
        assert_eq!(&HEAD[5..8], &[0x48, 0x89, 0xce]);
        // The call goes to +0x450920.
        assert_eq!(HEAD[8], 0xe8);
        let to = (TICK_AT + 13) as i64 + i64::from(i32::from_le_bytes(HEAD[9..13].try_into().unwrap()));
        assert_eq!(to, 0x45_0920);
    }

    #[test]
    fn the_stub_calls_then_goes_on() {
        let code = stub(0x1000, 0x5000, 0x1122_3344_5566_7788).unwrap();
        assert_eq!(&code[..12], &[0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x28, 0x48, 0xb8]);
        assert_eq!(u64::from_le_bytes(code[12..20].try_into().unwrap()), 0x1122_3344_5566_7788);
        assert_eq!(&code[20..32], &[0xff, 0xd0, 0x48, 0x83, 0xc4, 0x28, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59]);
        assert_eq!(&code[32..37], &PROLOGUE);
        assert_eq!(code[37], 0xe9);
        let end = 0x1000 + code.len();
        assert_eq!(end as i64 + i64::from(i32::from_le_bytes(code[38..42].try_into().unwrap())), 0x5005);
    }

    #[cfg(windows)]
    #[test]
    fn the_patched_function_calls_ours_then_runs_with_its_arguments() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        extern "system" fn ours() {
            CALLS.fetch_add(1, SeqCst);
        }
        // A fake function with the tick's prologue that returns rcx + rdx +
        // r8 + r9 (`push rsi ; sub rsp, 30h ; mov rsi, rcx ; lea rax,
        // [rsi+rdx] ; add rax, r8 ; add rax, r9 ; add rsp, 30h ; pop rsi ;
        // ret`).
        let body: &'static [u8] = &[
            0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xce, 0x48, 0x8d, 0x04, 0x16, 0x4c, 0x01, 0xc0, 0x4c, 0x01, 0xc8, 0x48, 0x83, 0xc4,
            0x30, 0x5e, 0xc3,
        ];
        // SAFETY: fresh memory of our own, written and run inside it.
        unsafe {
            let image = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
            assert!(!image.is_null());
            let base = image as usize;
            let run: extern "system" fn(usize, usize, usize, usize) -> usize = std::mem::transmute(image.add(0x100));
            let callback: extern "system" fn() = ours;
            // Other bytes there: refused, nothing written.
            assert_eq!(apply(base, 0x10000, 0x100, body, callback as usize), Patched::Differs);
            assert_eq!(*image.add(0x100), 0);
            std::ptr::copy_nonoverlapping(body.as_ptr(), image.add(0x100), body.len());
            assert_eq!(run(1, 2, 3, 4), 10);
            assert_eq!(CALLS.load(SeqCst), 0);
            assert_eq!(apply(base, 0x10000, 0x100, body, callback as usize), Patched::Done);
            assert_eq!(*image.add(0x100), 0xe9);
            assert_eq!(run(1, 2, 3, 4), 10, "ours ran first, the function after with all its arguments");
            assert_eq!(run(10, 20, 30, 40), 100);
            assert_eq!(CALLS.load(SeqCst), 2);
            // Patched once: the head is a jump now.
            assert_eq!(apply(base, 0x10000, 0x100, body, callback as usize), Patched::Differs);
            // Outside the image: refused.
            assert!(matches!(apply(base, 0x110, 0x100, body, callback as usize), Patched::Failed(_)));
            VirtualFree(image.cast(), 0, MEM_RELEASE);
        }
    }
}
