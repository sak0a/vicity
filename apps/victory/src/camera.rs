//! Native camera selector adapted from Christopher Helmbold (SheppardX),
//! larpcity/larp#86, 93042a52 (GPL-3.0-or-later).

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use victory_loader::title_buffers::{Function, apply};

static FIRST_PERSON_SELECT: AtomicUsize = AtomicUsize::new(0);
static VIEW_STATE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    // Restore only the object whose mode we actually replaced.
    static SAVED: Cell<Option<(usize, u32)>> = const { Cell::new(None) };
}

fn replacement(
    on: bool,
    address: usize,
    current: u32,
    saved: &Cell<Option<(usize, u32)>>,
) -> Option<u32> {
    if saved.get().is_some_and(|(owner, _)| owner != address) {
        saved.set(None);
    }
    if on && current != 2 {
        saved.set(Some((address, current)));
        Some(2)
    } else if !on {
        saved.take().filter(|_| current == 2).map(|(_, mode)| mode)
    } else {
        None
    }
}

extern "system" fn first_person_selecting() {
    let on = victory_hle::first_person();
    SAVED.with(|saved| {
        if !on && saved.get().is_none() {
            return;
        }
        // SAFETY: the exact build's zero-argument accessor, on its camera thread.
        let state = unsafe {
            std::mem::transmute::<usize, extern "system" fn() -> usize>(
                VIEW_STATE.load(Ordering::Acquire),
            )
        }();
        if state == 0 {
            saved.set(None);
            return;
        }
        let field = (state + 0x98) as *mut u32;
        // SAFETY: live mode field identified by the supported build.
        unsafe {
            if let Some(value) = replacement(on, state, field.read_unaligned(), saved) {
                field.write_unaligned(value);
            }
        }
    });
}

// From a Win64 entry stack (RSP = 8 mod 16), save flags and volatile
// registers and provide aligned shadow space. After 0xc8 bytes the
// original return slot is the second argument. RCX stays the first.
macro_rules! camera_stub {
    ($callback:path, $($tail:tt)*) => {
        core::arch::naked_asm!(
        "pushfq",
        "push rax",
        "push rcx",
        "push rdx",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "sub rsp, 0x88",
        "movups [rsp + 0x20], xmm0",
        "movups [rsp + 0x30], xmm1",
        "movups [rsp + 0x40], xmm2",
        "movups [rsp + 0x50], xmm3",
        "movups [rsp + 0x60], xmm4",
        "movups [rsp + 0x70], xmm5",
        "lea rdx, [rsp + 0xc8]",
        "call {callback}",
        "movups xmm0, [rsp + 0x20]",
        "movups xmm1, [rsp + 0x30]",
        "movups xmm2, [rsp + 0x40]",
        "movups xmm3, [rsp + 0x50]",
        "movups xmm4, [rsp + 0x60]",
        "movups xmm5, [rsp + 0x70]",
        "add rsp, 0x88",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdx",
        "pop rcx",
        "pop rax",
        "popfq",
        $($tail)*,
        callback = sym $callback,
        )
    };
}

#[unsafe(naked)]
extern "C" fn first_person_select() {
    camera_stub!(first_person_selecting, "jmp qword ptr [rip + {original}]", original = sym FIRST_PERSON_SELECT)
}

mod fov;

/// # Safety
/// Caller verified the original retail hash and mapped image before title execution.
pub unsafe fn install(base: usize, size: usize) {
    const ACCESSOR: usize = 0x507_3c20;
    const SELECT: Function = Function {
        name: "camera_select",
        at: 0x83_17a0,
        head: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53],
        moved: 7,
    };
    if ACCESSOR >= size {
        return;
    }
    VIEW_STATE.store(base + ACCESSOR, Ordering::Release);
    // SAFETY: apply verifies the full prologue and the wrapper preserves the entry ABI.
    match unsafe {
        apply(
            base,
            size,
            &[SELECT],
            &[(SELECT.name, first_person_select as *const () as usize)],
        )
    } {
        Ok(original) => {
            FIRST_PERSON_SELECT.store(original[0], Ordering::Release);
            // SAFETY: same verified image, still before title execution.
            unsafe { fov::install(base, size) };
        }
        Err(error) => tracing::warn!(?error, "first-person camera unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restores_only_the_held_mode() {
        let saved = Cell::new(None);
        assert_eq!(replacement(true, 1, 4, &saved), Some(2));
        assert_eq!(replacement(true, 1, 2, &saved), None);
        assert_eq!(replacement(false, 1, 2, &saved), Some(4));
        assert_eq!(replacement(true, 1, 7, &saved), Some(2));
        assert_eq!(replacement(false, 2, 2, &saved), None);
    }
}
