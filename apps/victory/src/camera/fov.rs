//! First-person finalize hook adapted from Aki (reqlay), larpcity/larp#1871,
//! 35c5dee8 (GPL-3.0-or-later). The title consumes this value before it builds
//! matrices, including those sampled by the velocity pass and frame generator.

use super::{AtomicUsize, Function, Ordering, apply};
use std::cell::RefCell;

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Camera {
    // Outstanding finalize calls on this thread, including nested calls.
    calls: Vec<(usize, usize, bool)>,
    // Last observed neutral FOV by (foot/vehicle, camera address).
    hip: [Option<(usize, f32)>; 2],
    // Undo our previous output before the same object's next update.
    previous: Option<(usize, f32, f32)>,
}
thread_local! { static STATE: RefCell<Camera> = RefCell::default(); }

fn scaled(native: f32, hip: f32, horizontal: f32) -> f32 {
    let half_tan = |deg: f32| (deg.to_radians() * 0.5).tan();
    let ratio = half_tan(native) / half_tan(hip);
    (2.0 * (half_tan(horizontal) * (9.0 / 16.0) * ratio).atan())
        .to_degrees()
        .clamp(1.0, 145.0)
}

extern "system" fn entered(cam: usize, slot: *mut usize) {
    if cam == 0 {
        return;
    }
    STATE.with_borrow_mut(|state| {
        let field = (cam + 0x70) as *mut f32;
        // SAFETY: RCX is the live modular camera. Only undo our own last value.
        if let Some((owner, native, written)) = state.previous.take()
            && owner == cam
            && unsafe { field.read_unaligned() } == written
        {
            unsafe { field.write_unaligned(native) };
        }
        if !victory_hle::first_person()
            || (victory_hle::camera_fov(false).is_none() && victory_hle::camera_fov(true).is_none())
        {
            state.hip = [None; 2];
            return;
        }
        let Some(vehicle) = victory_hle::player_in_vehicle(BASE.load(Ordering::Acquire)) else {
            return;
        };
        if victory_hle::camera_fov(vehicle).is_none() {
            return;
        }
        // SAFETY: the stub supplies this invocation's return-address slot. The
        // return stub gives it back after finalize and keeps its return registers.
        unsafe {
            state.calls.push((slot.read(), cam, vehicle));
            slot.write(after as *const () as usize);
        }
    });
}

extern "system" fn returned(_: usize, slot: *mut usize) {
    STATE.with_borrow_mut(|state| {
        let Some((ret, cam, vehicle)) = state.calls.pop() else {
            std::process::abort()
        };
        // SAFETY: reserved by after; cam is the object whose finalize just returned.
        unsafe {
            slot.write(ret);
            if !victory_hle::first_person() {
                return;
            }
            let Some(target) = victory_hle::camera_fov(vehicle) else {
                return;
            };
            let field = (cam + 0x70) as *mut f32;
            let native = field.read_unaligned();
            if !(1.0..=130.0).contains(&native) {
                return;
            }
            let mult = ((cam + 0x4464) as *const f32).read_unaligned();
            let look_x = ((cam + 0x1b20) as *const f32).read_unaligned();
            let hip = &mut state.hip[usize::from(vehicle)];
            if hip.is_some_and(|(owner, _)| owner != cam) {
                *hip = None;
            }
            // Wait for a neutral sample if enabled while aiming. Keep the
            // baseline through sprint kicks that leave look sensitivity alone.
            if hip.is_none()
                && (mult - 1.0).abs() < 0.03
                && (look_x - 1.0).abs() < 0.04
                && (35.0..=95.0).contains(&native)
            {
                *hip = Some((cam, native));
            }
            if let Some((_, neutral)) = *hip {
                let output = scaled(native, neutral, target);
                field.write_unaligned(output);
                state.previous = Some((cam, native, output));
            }
        }
    });
}

#[unsafe(naked)]
extern "C" fn entry() {
    camera_stub!(entered, "jmp qword ptr [rip + {original}]", original = sym ORIGINAL)
}

// A return pops the address and leaves RSP aligned. Reserve one slot,
// preserving flags, so finish has the same stack shape as an entry stub.
#[unsafe(naked)]
extern "C" fn after() {
    core::arch::naked_asm!("push rax", "jmp {finish}", finish = sym finish)
}

#[unsafe(naked)]
extern "C" fn finish() {
    camera_stub!(returned, "ret")
}

pub(super) unsafe fn install(base: usize, size: usize) {
    const FINALIZE: Function = Function {
        name: "camera_finalize",
        at: 0x420_c260,
        head: &[0x56, 0x53, 0x48, 0x81, 0xec, 0x98, 0, 0, 0],
        moved: 9,
    };
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller checked the original image hash before title execution.
    match unsafe {
        apply(
            base,
            size,
            &[FINALIZE],
            &[(FINALIZE.name, entry as *const () as usize)],
        )
    } {
        Ok(original) => ORIGINAL.store(original[0], Ordering::Release),
        Err(error) => tracing::warn!(?error, "first-person FOV unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_relative_zoom_and_sprint() {
        let tan = |angle: f32| (angle.to_radians() * 0.5).tan();
        let base = scaled(50., 50., 100.);
        assert!((tan(base) - tan(100.) * 9. / 16.).abs() < 1e-5);
        for native in [20., 60.] {
            assert!(
                (tan(scaled(native, 50., 100.)) / tan(base) - tan(native) / tan(50.)).abs() < 1e-5
            );
        }
    }
}
