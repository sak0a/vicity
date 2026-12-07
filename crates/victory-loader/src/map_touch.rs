//! Map camera layout and gestures from larpcity/larp#2490 (Mert Bak,
//! ea397c6), including the map work credited there to TrustNo1 / Darner
//! (GPL-3.0). Runs only at the 1.0.2.1 map update's camera lookup.
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SITE: usize = 0x0232_2ec3;
const GET_CAMERA: usize = 0x0232_4020;
const PAN: usize = 0x022d_aac0;
const ZOOM: usize = 0x022d_af20;
type Motion = fn(bool) -> [f32; 3];
static HOOK: OnceLock<(usize, Motion)> = OnceLock::new();
static LAST: Mutex<Option<(usize, Instant)>> = Mutex::new(None);

pub fn installed() -> bool {
    HOOK.get().is_some()
}

pub fn enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var("VICTORY_DS_TOUCHPAD").as_deref() == Ok("map"));
    *ENABLED
}

#[repr(align(16))]
struct Vector([f32; 4]);

extern "system" fn camera_ready(cam: usize) -> usize {
    let Some(&(base, motion)) = HOOK.get() else {
        return cam;
    };
    // SAFETY: the result of the matched MapInputHandler camera
    // getter is live on this title thread. No title pointer goes to HID.
    let active = unsafe {
        cam != 0
            && cam.is_multiple_of(16)
            && *((cam + 0x148) as *const u32) & 0x400 == 0
            && *((cam + 0x153) as *const u8) == 1
            && *((cam + 0x155) as *const u8) == 1
            && *((cam + 0x1c0) as *const usize) != 0
            && *((cam + 0x450) as *const u32) == 0
            && *((cam + 0x3cc) as *const u8) == 0
    };
    let now = Instant::now();
    let continuous = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let recent = last.is_some_and(|(prev, time)| {
            prev == cam && now.duration_since(time) < Duration::from_millis(150)
        });
        *last = active.then_some((cam, now));
        active && recent
    };
    let [dx, dy, pinch] = motion(continuous);
    if continuous {
        // SAFETY: helper signatures and site verified at install. MapCam's
        // heading and zoom transform sensor travel into map-world units.
        unsafe {
            if dx != 0. || dy != 0. {
                let zoom = *((cam + 0x314) as *const f32);
                let heading = *((cam + 0x238) as *const f32);
                if heading.is_finite() && zoom.is_finite() && zoom > 0.05 {
                    let (sin, cos) = heading.to_radians().sin_cos();
                    let u = -dx.clamp(-0.2, 0.2) * 3200. / zoom;
                    let v = dy.clamp(-0.2, 0.2) * 3200. / zoom;
                    let delta = Vector([u * cos + v * sin, v * cos - u * sin, 0., 0.]);
                    let pan: unsafe extern "system" fn(usize, *const [f32; 4]) -> u8 =
                        std::mem::transmute(base + PAN);
                    pan(cam, &delta.0);
                }
            }
            if pinch != 0. {
                let zoom: unsafe extern "system" fn(usize, f32, *const [f32; 4]) -> u8 =
                    std::mem::transmute(base + ZOOM);
                zoom(
                    cam,
                    1.24_f32.powf((pinch * 9.).clamp(-2., 2.)),
                    &Vector([0.5, 0.5, 0., 0.]).0,
                );
            }
        }
    }
    cam
}

/// # Safety
/// The title image is mapped for the process lifetime and has not started.
pub unsafe fn install(base: usize, size: usize, motion: Motion) {
    if !enabled() {
        return;
    }
    // SAFETY: every read is bounded and the call displacement verified.
    if let Err(why) = unsafe { place(base, size, motion) } {
        tracing::warn!(why, "Sony map gestures unavailable");
    }
}

unsafe fn place(base: usize, size: usize, motion: Motion) -> Result<(), &'static str> {
    use crate::constant_ring::{matches, write_code};
    let mut call = [0xe8, 0, 0, 0, 0];
    call[1..].copy_from_slice(&((GET_CAMERA - SITE - 5) as i32).to_le_bytes());
    // SAFETY: image lifetime and exclusive startup access from install().
    unsafe {
        let signatures: [(usize, &[u8]); 4] = [
            (SITE, call.as_slice()),
            (
                0x0232_2ea0,
                &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54][..],
            ),
            (PAN, &[0x56, 0x48, 0x83, 0xec, 0x60]),
            (
                ZOOM,
                &[0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xb9, 0xc0, 1, 0, 0, 0],
            ),
        ];
        for (rva, signature) in signatures {
            if !matches(base, size, rva, signature)? {
                return Err("map signature differs");
            }
        }
        let site = base + SITE;
        let stub = crate::console_insn::near(site).ok_or("no memory near map update")?;
        // Reserve aligned Windows shadow space. Call the
        // original getter with its register arguments intact, then tail-call
        // camera_ready(camera), which returns the same camera.
        let mut code = vec![0x48, 0x83, 0xec, 0x28, 0xe8];
        let displacement = |end: usize, to: usize| {
            i32::try_from(to as i64 - end as i64)
                .map(i32::to_le_bytes)
                .map_err(|_| "map call out of range")
        };
        code.extend(displacement(stub + code.len() + 4, base + GET_CAMERA)?);
        code.extend([0x48, 0x89, 0xc1, 0x48, 0x83, 0xc4, 0x28, 0x48, 0xb8]);
        code.extend((camera_ready as *const () as usize).to_le_bytes());
        code.extend([0xff, 0xe0]);
        call[1..].copy_from_slice(&displacement(site + 5, stub)?);
        write_code(stub, &code)?;
        // Exclusive startup: the title cannot call the stub until install returns.
        if installed() {
            return Err("map hook already installed");
        }
        write_code(site, &call)?;
        HOOK.set((base, motion))
            .map_err(|_| "map hook already installed")?;
    }
    tracing::info!("Sony touchpad map gestures enabled");
    Ok(())
}
