//! Series X SDR profiles for the title's PC FidelityFX dispatch: the stock
//! 3840x2160 output (the default), or a 2560x1440 one (`VICTORY_OUTPUT`).
use anyhow::{Context, Result, ensure};
use victory_loader::PreparedImage;

pub(crate) const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const SDR_MODE: u32 = 0x0615_c100;
const STOCK_SDR_MODE: [u8; 16] = [0, 15, 0, 0, 112, 8, 0, 0, 60, 0, 0, 0, 1, 0, 0, 0];

/// The output sizes the FSR presets can upscale to: the stock one, and the
/// one of a 2560x1440 screen.
pub(super) const STOCK_OUTPUT: [u32; 2] = [3840, 2160];
pub(super) const OUTPUT_1440P: [u32; 2] = [2560, 1440];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FsrPreset {
    /// The scene at the output's size: FSR as anti-aliasing only.
    NativeAa,
    Quality,
    Balanced,
    Performance,
}

impl FsrPreset {
    pub(super) fn requested() -> Result<Option<Self>> {
        match std::env::var("VICTORY_FSR_4K") {
            Err(std::env::VarError::NotPresent) => Ok(None),
            Ok(name) if name == "0" => Ok(None),
            Ok(name) => Self::from_name(&name.trim().to_ascii_lowercase())
                .map(Some)
                .with_context(|| {
                    format!("VICTORY_FSR_4K={name}: expected nativeaa, quality, balanced, performance or 0")
                }),
            Err(error) => Err(error.into()),
        }
    }

    /// The profile the overlay's menu chose for the next start
    /// (`fsr_profile`); `None` for off or nothing chosen.
    pub(super) fn saved() -> Option<Self> {
        let name = victory_hle::modules::fidelityfx::saved_setting("fsr_profile")?;
        Self::from_name(&name.trim().to_ascii_lowercase())
    }

    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "nativeaa" | "native" | "native-aa" | "aa" => Some(Self::NativeAa),
            "quality" => Some(Self::Quality),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::NativeAa => "nativeaa",
            Self::Quality => "quality",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    // AMD SDK FFX_UPSCALE_QUALITY_MODE values and ratios.
    pub(super) fn mode(self) -> u8 {
        match self {
            Self::NativeAa => 0,
            Self::Quality => 1,
            Self::Balanced => 2,
            Self::Performance => 3,
        }
    }

    pub(super) fn render_scale(self) -> f32 {
        match self {
            Self::NativeAa => 1.0,
            Self::Quality => 2.0 / 3.0,
            Self::Balanced => 1.0 / 1.7,
            Self::Performance => 0.5,
        }
    }

    /// The scene's size at the stock 3840x2160 output.
    #[cfg(test)]
    pub(super) fn render_size(self) -> [u32; 2] {
        self.render_size_at(STOCK_OUTPUT)
    }

    /// The scene's size at `output`, as the title's FidelityFX render size
    /// method (+0x28ef680) makes it: each side times the scale in single
    /// precision, cut to a whole number (`vcvttss2si`).
    pub(super) fn render_size_at(self, output: [u32; 2]) -> [u32; 2] {
        output.map(|size| (size as f32 * self.render_scale()) as u32)
    }
}

/// `VICTORY_OUTPUT` for the PC FSR path: unset is the stock 3840x2160;
/// 2560x1440 (a 1440p screen's size, the picture shown 1:1 with
/// `VICTORY_BORDERLESS=1`) or 3840x2160. Any other size is refused, said
/// why: only these two are known to start with the profiles' patches.
pub(super) fn asked_output() -> Result<[u32; 2]> {
    parse_output(std::env::var("VICTORY_OUTPUT").ok().as_deref())
}

pub(super) fn parse_output(value: Option<&str>) -> Result<[u32; 2]> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(STOCK_OUTPUT);
    };
    match victory_loader::resolution::parse_output(value).map(|(w, h)| [w, h]) {
        Some(size) if size == STOCK_OUTPUT || size == OUTPUT_1440P => Ok(size),
        _ => anyhow::bail!(
            "VICTORY_OUTPUT={value}: with the PC FSR upscaler (VICTORY_FSR_4K) the output is 2560x1440 or 3840x2160"
        ),
    }
}

/// The image cache's folder for `preset` at `output` (the 4K one's name is
/// the one it always had).
pub(super) fn cache_name(preset: FsrPreset, output: [u32; 2]) -> String {
    if output == STOCK_OUTPUT {
        format!("images/fsr-{}-4k-sdr", preset.name())
    } else {
        format!("images/fsr-{}-{}x{}-sdr", preset.name(), output[0], output[1])
    }
}

/// `VICTORY_FSR_NATIVE_4K_TEMPORAL=1`: Native AA at the 4K output pairs the
/// title's temporal scene scale with its own (1.0), as before the fix; off
/// by default (see [`prepare_fsr`]).
fn native_4k_temporal() -> bool {
    std::env::var("VICTORY_FSR_NATIVE_4K_TEMPORAL").is_ok_and(|v| v.trim() == "1")
}

/// The title's own temporal pass's scene scale (`mov dword [rcx+90h], 2/3`
/// at +0x28f1e78, its immediate): the stock image pairs it with the
/// FidelityFX path's scale (2/3 each).
const TEMPORAL_SCALE: u32 = 0x028f_1e7e;

pub(super) fn prepare_fsr(image: &mut PreparedImage, preset: FsrPreset, output: [u32; 2]) -> Result<()> {
    ensure!(
        output == STOCK_OUTPUT || output == OUTPUT_1440P,
        "FSR output {}x{} is not one of the known ones",
        output[0],
        output[1]
    );
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "FSR at 4K is unavailable for this retail game build"
    );
    ensure!(
        *field::<16>(image, SDR_MODE)? == STOCK_SDR_MODE,
        "Unexpected Series X SDR mode"
    );
    ensure!(
        *field::<4>(image, 0x0615_d95c)? == (2.0f32 / 3.0).to_le_bytes(),
        "Unexpected Series X FSR scene scale"
    );
    ensure!(
        *field::<8>(image, 0x007e_9421)? == [0xb8, 6, 0, 0, 0, 0x0f, 0x45, 0xc1],
        "Unexpected Series X temporal renderer selection"
    );
    ensure!(
        *field::<14>(image, 0x028e_f69a)?
            == [
                0x0f, 0xb6, 0xc0, 0x41, 0x89, 0x86, 0x90, 0, 0, 0, 0x84, 0xc0, 0x75, 0x0a
            ],
        "Unexpected Series X FSR render size selection"
    );
    const NATIVE_LOAD: u32 = 0x028e_f6a8;
    const QUALITY_LOAD: u32 = 0x028e_f6b2;
    if preset != FsrPreset::Quality {
        ensure!(
            *field::<10>(image, NATIVE_LOAD)?
                == [0xc5, 0xfa, 0x10, 0x05, 0x28, 0x78, 0x6d, 0x03, 0xeb, 0x08]
                && *field::<8>(image, QUALITY_LOAD)?
                    == [0xc5, 0xfa, 0x10, 0x05, 0xa2, 0xe2, 0x86, 0x03],
            "Unexpected Series X FSR scale instructions"
        );
    }
    // The temporal scale is changed only where the stock pairing would not
    // hold: every profile at 1440p (as jaxe's 1440p output does). The 4K
    // profiles of before leave it at 2/3, as they always did, and so does
    // Native AA at 4K unless `VICTORY_FSR_NATIVE_4K_TEMPORAL=1`
    // ([`native_4k_temporal`]): paired there (1.0), every start died in the
    // title's init about 4 s in (`int3`, exit 0x80000003, its crash report
    // "Game Init", frame 0) with 0x1fe0000 and 0x10000 in its registers, the
    // bytes and alignment of one 3840x2160 RGBA8 surface in 64 KiB tiles
    // (`ui_surface_bytes`): most likely a pool sized for the stock 2/3
    // scene, refused a 4K one (the three gate runs of 5 Dec, 04:11 to
    // 04:13, and no 4K Native AA start ever lived). At 1440p the paired scene
    // is 2560x1440, the stock 4K scene's size. Upstream's Native at 4K leaves
    // the scale alone too.
    let pair_temporal = output != STOCK_OUTPUT || (preset == FsrPreset::NativeAa && native_4k_temporal());
    if pair_temporal {
        ensure!(
            *field::<4>(image, TEMPORAL_SCALE)? == (2.0f32 / 3.0).to_le_bytes(),
            "Unexpected Series X temporal scene scale"
        );
    }
    if output == OUTPUT_1440P {
        // Checks first, writes nothing on a mismatch.
        output_1440p::check(image)?;
    }
    // The original selector has already run its capability check. An
    // explicit FSR session uses renderer 7 every time it queries this.
    *field::<8>(image, 0x007e_9421)? = [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90];
    // Record the SDK mode and jump to the scaled-scene branch.
    *field::<14>(image, 0x028e_f69a)? = [
        0xb8,
        preset.mode(),
        0,
        0,
        0,
        0x41,
        0x89,
        0x86,
        0x90,
        0,
        0,
        0,
        0xeb,
        0x0a,
    ];
    if preset != FsrPreset::Quality {
        // The jump makes the native-scale instruction unreachable. Reuse
        // its RIP operand bytes for a private literal, leaving the constants
        // used by other passes unchanged.
        let local_scale = NATIVE_LOAD + 4;
        *field::<4>(image, local_scale)? = preset.render_scale().to_le_bytes();
        let displacement = local_scale as i32 - (QUALITY_LOAD as i32 + 8);
        *field::<4>(image, QUALITY_LOAD + 4)? = displacement.to_le_bytes();
    }
    if pair_temporal {
        *field::<4>(image, TEMPORAL_SCALE)? = preset.render_scale().to_le_bytes();
    }
    if output == OUTPUT_1440P {
        output_1440p::write(image)?;
    }
    let temporal_scale = if pair_temporal { preset.render_scale() } else { 2.0 / 3.0 };
    tracing::info!(
        renderer = 7,
        preset = preset.name(),
        quality = preset.mode(),
        expected_render = ?preset.render_size_at(output),
        output = ?output,
        display_mode = ?STOCK_OUTPUT,
        legacy_ui = output != STOCK_OUTPUT,
        temporal_scale,
        "Selected Series X FSR (VICTORY_FSR_4K, VICTORY_OUTPUT)"
    );
    Ok(())
}

/// A 2560x1440 output with the PC FSR path, the way jaxe's `native_1440p`
/// makes it (eikkapine/jaxe, `apps/jaxe/src/native_1440p.rs`): the title's
/// video settings as Series S's preset has them (the legacy UI flag 1, the
/// legacy UI size 3840x2160), with a 2560x1440 output, and the pool the UI
/// targets are made in grown to hold them. The SDR display mode stays the
/// stock 3840x2160 (as Series S keeps it with its 1080p output).
///
/// Why not only the output size (`victory_loader::resolution`'s
/// `VICTORY_OUTPUT` patch, which the own-upscaler path uses): with Series
/// X's preset (legacy flag 0, no legacy size) and a 1440p output the title
/// lays its menus and HUD out on a 2560x1440 stage with their 4K-sized
/// content, 1.5 times too large (jaxe's finding). With the legacy flag the
/// UI is laid out on the 3840x2160 size it is authored for and scaled onto
/// the 1440p targets.
///
/// The stock bytes of the settings copy are known by their BLAKE3 hash only
/// (jaxe's), every other field by its bytes; each is compared before
/// anything is written.
mod output_1440p {
    use super::{PreparedImage, Result, ensure, field};

    /// The UI pool's size in the UI setup at +0x247ad10: `mov ecx,
    /// 0x4000000`, the Series X value.
    pub(super) const UI_POOL: u32 = 0x0247_ad4a;
    pub(super) const STOCK_UI_POOL: [u8; 5] = [0xb9, 0, 0, 0, 4];
    /// The settings collection's copy (+0x1d70750), which every settings
    /// store goes through: its last store of the video block and the
    /// `vzeroupper` after it (11 bytes). The video settings start at
    /// collection +0x450: the legacy UI flag at +0x638 (byte), the legacy
    /// UI size at +0x63c/+0x640, the output size at +0x654/+0x658.
    pub(super) const SETTINGS_COPY: u32 = 0x01d7_0b98;
    pub(super) const STOCK_SETTINGS_COPY: &str = "9d8829e6720f7624fd7004b8905ccfd6e1d9c6610ec186100f8350e091344038";
    pub(super) const SETTINGS_COPY_LEN: usize = 11;
    /// Padding (`int3`) between two functions, inside the mapped code.
    pub(super) const SETTINGS_CAVE: u32 = 0x055f_f285;
    pub(super) const SETTINGS_CAVE_LEN: usize = 59;
    const LEGACY_UI: (u32, u32) = (3840, 2160);
    const OUTPUT: (u32, u32) = (2560, 1440);

    /// Bytes of one RGBA8 UI surface in 64 KiB tiles of 128x128 pixels.
    pub(super) fn ui_surface_bytes(width: u32, height: u32) -> u32 {
        width.div_ceil(128) * height.div_ceil(128) * 0x1_0000
    }

    /// The pool: two 3840x2160 legacy surfaces and two 2560x1440 targets,
    /// rounded up to 2 MiB, so the title's check that less than 2 MiB of it
    /// is left over (`int3` at +0x247af2d) holds: 0x5e00000 (94 MiB, jaxe's
    /// value). The stock 64 MiB has no room for the legacy surfaces.
    pub(super) fn ui_pool_bytes() -> u32 {
        (ui_surface_bytes(LEGACY_UI.0, LEGACY_UI.1) * 2 + ui_surface_bytes(OUTPUT.0, OUTPUT.1) * 2).next_multiple_of(2 << 20)
    }

    /// The cave's code: the copy's store again, the three settings as Series
    /// S has them with a 2560x1440 output, and the jump back after the site.
    pub(super) fn cave_bytes() -> Result<Vec<u8>> {
        let pair = |(w, h): (u32, u32)| (u64::from(h) << 32 | u64::from(w)).to_le_bytes();
        let mut cave = Vec::with_capacity(SETTINGS_CAVE_LEN);
        cave.extend_from_slice(&[0xc5, 0xfe, 0x7f, 0x86, 0x38, 0x06, 0, 0]); // vmovdqu [rsi+0x638], ymm0
        cave.extend_from_slice(&[0xc6, 0x86, 0x38, 0x06, 0, 0, 0x01]); // mov byte [rsi+0x638], 1
        cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, legacy size
        cave.extend_from_slice(&pair(LEGACY_UI));
        cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x3c, 0x06, 0, 0]); // mov [rsi+0x63c], rax
        cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, output size
        cave.extend_from_slice(&pair(OUTPUT));
        cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x54, 0x06, 0, 0]); // mov [rsi+0x654], rax
        cave.extend_from_slice(&[0xc5, 0xf8, 0x77]); // vzeroupper
        let back = i64::from(SETTINGS_COPY) + SETTINGS_COPY_LEN as i64 - (i64::from(SETTINGS_CAVE) + cave.len() as i64 + 5);
        cave.push(0xe9); // jmp back
        cave.extend_from_slice(&i32::try_from(back)?.to_le_bytes());
        ensure!(cave.len() <= SETTINGS_CAVE_LEN, "settings cave code too long");
        Ok(cave)
    }

    /// `jmp cave` and NOPs over the copy's last store.
    pub(super) fn site_bytes() -> Result<[u8; SETTINGS_COPY_LEN]> {
        let mut site = [0x90; SETTINGS_COPY_LEN];
        site[0] = 0xe9;
        let to = i64::from(SETTINGS_CAVE) - (i64::from(SETTINGS_COPY) + 5);
        site[1..5].copy_from_slice(&i32::try_from(to)?.to_le_bytes());
        Ok(site)
    }

    pub(super) fn check(image: &mut PreparedImage) -> Result<()> {
        ensure!(*field::<5>(image, UI_POOL)? == STOCK_UI_POOL, "unexpected Series X UI pool size");
        let site = *field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)?;
        ensure!(blake3::hash(&site).to_hex().as_str() == STOCK_SETTINGS_COPY, "unexpected settings copy");
        ensure!(field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?.iter().all(|b| *b == 0xcc), "settings cave is not free padding");
        cave_bytes()?;
        Ok(())
    }

    /// After [`check`].
    pub(super) fn write(image: &mut PreparedImage) -> Result<()> {
        let pool = field::<5>(image, UI_POOL)?;
        pool[1..].copy_from_slice(&ui_pool_bytes().to_le_bytes());
        let code = cave_bytes()?;
        field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?[..code.len()].copy_from_slice(&code);
        *field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)? = site_bytes()?;
        Ok(())
    }
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image
        .info
        .rva_to_file_offset(rva)
        .context("Display profile field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("Incomplete display profile field")?
        .try_into()
        .context("Invalid display profile field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scene's size for each profile at each output, as the title's
    /// render size method computes it.
    #[test]
    fn the_render_sizes_of_each_profile_and_output() {
        for (preset, at_4k, at_1440p) in [
            (FsrPreset::NativeAa, [3840, 2160], [2560, 1440]),
            (FsrPreset::Quality, [2560, 1440], [1706, 960]),
            (FsrPreset::Balanced, [2258, 1270], [1505, 847]),
            (FsrPreset::Performance, [1920, 1080], [1280, 720]),
        ] {
            assert_eq!(preset.render_size_at(STOCK_OUTPUT), at_4k, "{preset:?}");
            assert_eq!(preset.render_size(), at_4k, "{preset:?}");
            assert_eq!(preset.render_size_at(OUTPUT_1440P), at_1440p, "{preset:?}");
        }
    }

    #[test]
    fn the_profile_names() {
        for name in ["nativeaa", "native", "native-aa", "aa"] {
            assert_eq!(FsrPreset::from_name(name), Some(FsrPreset::NativeAa));
        }
        for preset in [FsrPreset::NativeAa, FsrPreset::Quality, FsrPreset::Balanced, FsrPreset::Performance] {
            assert_eq!(FsrPreset::from_name(preset.name()), Some(preset));
        }
        assert_eq!(FsrPreset::NativeAa.mode(), 0);
        assert_eq!(FsrPreset::from_name("ultra"), None);
    }

    #[test]
    fn the_output_setting_parses() {
        assert_eq!(parse_output(None).unwrap(), STOCK_OUTPUT);
        assert_eq!(parse_output(Some("  ")).unwrap(), STOCK_OUTPUT);
        assert_eq!(parse_output(Some("2560x1440")).unwrap(), OUTPUT_1440P);
        assert_eq!(parse_output(Some(" 2560X1440 ")).unwrap(), OUTPUT_1440P);
        assert_eq!(parse_output(Some("3840x2160")).unwrap(), STOCK_OUTPUT);
        for refused in ["1920x1080", "1280x720", "1600x900", "1440p", "x"] {
            let error = parse_output(Some(refused)).unwrap_err().to_string();
            assert!(error.contains("2560x1440 or 3840x2160"), "{refused}: {error}");
        }
        assert_eq!(cache_name(FsrPreset::Quality, STOCK_OUTPUT), "images/fsr-quality-4k-sdr");
        assert_eq!(cache_name(FsrPreset::NativeAa, OUTPUT_1440P), "images/fsr-nativeaa-2560x1440-sdr");
    }

    /// The UI pool holds two legacy surfaces and two 1440p targets with less
    /// than 2 MiB over (jaxe's 0x5e00000); the cave jumps back right after
    /// the patched site, and the site jumps to the cave.
    #[test]
    fn the_1440p_settings_code() {
        use output_1440p::*;
        assert_eq!(ui_surface_bytes(3840, 2160), 30 * 17 * 0x1_0000);
        assert_eq!(ui_pool_bytes(), 0x05e0_0000);
        let used = ui_surface_bytes(3840, 2160) * 2 + ui_surface_bytes(2560, 1440) * 2;
        assert!(ui_pool_bytes() - used < 0x20_0000);
        let mut pool = STOCK_UI_POOL;
        pool[1..].copy_from_slice(&ui_pool_bytes().to_le_bytes());
        assert_eq!(pool, [0xb9, 0x00, 0x00, 0xe0, 0x05]);
        let code = cave_bytes().unwrap();
        assert!(code.len() <= SETTINGS_CAVE_LEN);
        let back = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        assert_eq!(code[code.len() - 5], 0xe9);
        assert_eq!((SETTINGS_CAVE + code.len() as u32).wrapping_add_signed(back), SETTINGS_COPY + SETTINGS_COPY_LEN as u32);
        // The output size written: 2560x1440 at +0x654, the legacy 3840x2160 at +0x63c.
        let at = |needle: &[u8]| code.windows(needle.len()).position(|w| w == needle);
        let output = (u64::from(1440u32) << 32 | 2560).to_le_bytes();
        let legacy = (u64::from(2160u32) << 32 | 3840).to_le_bytes();
        assert!(at(&output).is_some() && at(&legacy).is_some());
        let site = site_bytes().unwrap();
        assert_eq!(site[0], 0xe9);
        let to = i32::from_le_bytes(site[1..5].try_into().unwrap());
        assert_eq!((SETTINGS_COPY + 5).wrapping_add_signed(to), SETTINGS_CAVE);
        assert!(site[5..].iter().all(|&b| b == 0x90));
    }

    #[test]
    fn fsr_presets_leave_the_stock_scanout_and_settings_viewport() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for (preset, size) in [
            // (Native AA at 4K leaves it too: paired, the title died in its init.)
            (FsrPreset::NativeAa, [3840, 2160]),
            (FsrPreset::Quality, [2560, 1440]),
            (FsrPreset::Balanced, [2258, 1270]),
            (FsrPreset::Performance, [1920, 1080]),
        ] {
            let mut image = victory_loader::prepare(&bytes).unwrap();
            let scanout = *field::<5>(&mut image, 0x0247_ad4a).unwrap();
            let settings = *field::<8>(&mut image, 0x0580_48d4).unwrap();
            let temporal = *field::<4>(&mut image, TEMPORAL_SCALE).unwrap();
            prepare_fsr(&mut image, preset, STOCK_OUTPUT).unwrap();
            assert_eq!(*field::<16>(&mut image, SDR_MODE).unwrap(), STOCK_SDR_MODE);
            assert_eq!(*field::<5>(&mut image, 0x0247_ad4a).unwrap(), scanout);
            assert_eq!(*field::<8>(&mut image, 0x0580_48d4).unwrap(), settings);
            // The 4K profiles of before leave the temporal scale alone.
            assert_eq!(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap(), temporal);
            assert_eq!(
                *field::<4>(&mut image, 0x007e_9422).unwrap(),
                7u32.to_le_bytes()
            );
            assert_eq!(
                *field::<4>(&mut image, 0x028e_f69b).unwrap(),
                u32::from(preset.mode()).to_le_bytes()
            );
            assert_eq!(preset.render_size(), size);
            let disp = i32::from_le_bytes(*field::<4>(&mut image, 0x028e_f6b6).unwrap());
            let reference = 0x028e_f6ba_u32.wrapping_add_signed(disp);
            let scale = f32::from_le_bytes(*field::<4>(&mut image, reference).unwrap());
            assert_eq!([3840.0, 2160.0].map(|w| (w * scale) as u32), size);
        }
    }

    /// With the retail image: every profile at 1440p patches the settings
    /// copy, the cave and the pool, and pairs the temporal scale.
    #[test]
    fn fsr_presets_at_1440p() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for preset in [FsrPreset::NativeAa, FsrPreset::Quality, FsrPreset::Balanced, FsrPreset::Performance] {
            let mut image = victory_loader::prepare(&bytes).unwrap();
            prepare_fsr(&mut image, preset, OUTPUT_1440P).unwrap();
            assert_eq!(*field::<16>(&mut image, SDR_MODE).unwrap(), STOCK_SDR_MODE);
            assert_eq!(*field::<5>(&mut image, output_1440p::UI_POOL).unwrap(), [0xb9, 0x00, 0x00, 0xe0, 0x05]);
            assert_eq!(
                *field::<{ output_1440p::SETTINGS_COPY_LEN }>(&mut image, output_1440p::SETTINGS_COPY).unwrap(),
                output_1440p::site_bytes().unwrap()
            );
            assert_eq!(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap(), preset.render_scale().to_le_bytes());
            // Patched once, it is no longer the stock image: refused.
            assert!(prepare_fsr(&mut image, preset, OUTPUT_1440P).is_err());
        }
    }
}
