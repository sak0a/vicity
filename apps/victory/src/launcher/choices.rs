//! What the launcher's window chooses, and the settings a run gets for it:
//! those of `scripts/play.ps1` (a test holds the two to each other).

use std::collections::BTreeMap;
use std::path::Path;

use victory_hle::modules::gameinput::controls::Controls;

pub(super) type Set = &'static [(&'static str, &'static str)];

const BASE: Set = &[
    ("VICTORY_TEXTURE_NO_WAIT", "1"),
    ("VICTORY_RELAY", "2"),
    ("VICTORY_WIDE_BACK", "1"),
    ("VICTORY_CARD_REHASH_RUNS", "1"),
    ("VICTORY_JOIN_COPIES", "1"),
    ("VICTORY_INDIRECT_WINDOW", "1"),
    ("VICTORY_RELAY_COPY", "1"),
    ("VICTORY_CARD_STEPS", "2"),
    ("VICTORY_INDIRECT_BATCH", "2"),
    ("VICTORY_MAP_THREADS", "1"),
    ("VICTORY_TITLE_PRIORITIES", "0"),
    ("VICTORY_CARD_AWAKE", "1"),
    ("VICTORY_SHOW_AFTER", "1"),
    ("VICTORY_AMBIENT", "0.8"),
    ("VICTORY_TABLE_TEMPLATES", "0"),
    ("VICTORY_FRAME_INTERVAL_MS", "33.333"),
];
const SAFE: Set = &[("VICTORY_UNDER_WIDE", "0"), ("VICTORY_LAND_ECHO", "0")];
const NOT_SAFE: Set = &[("VICTORY_THIN", "1"), ("VICTORY_JOIN_PARTS", "8"), ("VICTORY_UPLOAD_AHEAD", "1")];
const RAY_TRACING: Set = &[("VICTORY_BVH_BUILDER", "1")];
/// Hardware ray tracing as hand play has it (`D:\victory-runs\play-mission.ps1
/// -Rt hw`, play.ps1 `-HwRtFull`): the card's ray tracing in place of the
/// title's builder, the three memory switches measured with it, and the two
/// forward switches every hand-played run has. The adapter pin is its own
/// choice ([`Choices::adapter`]).
pub(super) const HW_RT: Set = &[
    ("VICTORY_HW_RT", "1"),
    ("VICTORY_POOL_GIVE_BACK", "2"),
    ("VICTORY_ALLOCATOR_POOL", "1"),
    ("VICTORY_DSTORAGE_IO", "direct"),
    ("VICTORY_PLACED_FORWARD", "1"),
    ("VICTORY_CARD_STEPS_FORWARD", "1"),
];
const BORDERLESS: Set = &[("VICTORY_BORDERLESS", "1")];
const SKIP_INTRO: Set = &[("VICTORY_SKIP_BINK", "intro")];
const DUALSENSE: Set = &[("VICTORY_DUALSENSE", "1")];
const DUALSHOCK: Set = &[("VICTORY_DUALSHOCK", "1")];
/// The in-game stats a run starts with (not play.ps1's: its `-More`).
const FPS_COUNTER: Set = &[("VICTORY_FPS_COUNTER", "1")];
const STATS_DETAIL: Set = &[("VICTORY_HUD", "detail")];
const STATS_PANEL: Set = &[("VICTORY_PANEL", "1")];
const FRAMEGEN: Set = &[("VICTORY_FSR_FRAMEGEN", "1")];
const FAST: Set = &[
    ("VICTORY_PORT_GUARD", "1"),
    ("VICTORY_PORT_JOURNAL", "1"),
    ("VICTORY_PORT_DESCRIPTORS", "1"),
    ("VICTORY_PORT_CONSTANTS", "1"),
    ("VICTORY_CARD_BUFFERS_MIN_MB", "1"),
    ("VICTORY_UP_QUEUE", "1"),
    ("VICTORY_JOIN_BARRIERS", "1"),
    ("VICTORY_WIDE_SPIN", "200"),
    ("VICTORY_THIN_THREADS", "12"),
    ("VICTORY_PLACED_ORDER", "1"),
    ("VICTORY_GPU_ONLY", "1"),
    ("VICTORY_ASYNC_ALIAS", "1"),
    ("VICTORY_PIPELINE_WAIT_MS", "50"),
    ("VICTORY_PIPELINE_BOOK", "1"),
    ("VICTORY_DSTORAGE_PRIORITY", "below"),
    ("VICTORY_PICKED_WRITES", "2"),
    ("VICTORY_PRECISE_BARRIERS", "1"),
    ("VICTORY_TITLE_CBV_ALIGN", "256"),
    ("VICTORY_TITLE_RING_PAGES", "64"),
    ("VICTORY_TITLE_PUMP_RETIRE", "1"),
    ("VICTORY_TITLE_PUMP_POLL", "1"),
    ("VICTORY_TITLE_PUMP_WAIT_US", "1500"),
    ("VICTORY_TITLE_POLL_MID", "1"),
    ("VICTORY_SEND_STAGE", "1"),
    ("VICTORY_TITLE_SUBMIT_MERGE", "1"),
];
const GPU_OPT: Set = &[
    ("VICTORY_JOIN_BARRIERS_MORE", "1"),
    ("VICTORY_JOIN_CLAMP_BARRIERS", "1"),
    ("VICTORY_TARGET_BARRIERS", "1"),
    ("VICTORY_CARD_BUFFERS_MIN_KB", "256"),
    ("VICTORY_LEGACY_MUL", "data"),
    ("VICTORY_SUBMIT_PREP", "full"),
];
const FAST_SOFT: Set =
    &[("VICTORY_INDIRECT_BATCH_WIDE", "1"), ("VICTORY_CLAMP_SCAN", "1"), ("VICTORY_JOIN_SEND", "1")];
/// The script's `-Cbv` and `-Memory`, which the launcher does not offer.
#[cfg(test)]
const CBV: Set = &[("VICTORY_PORT_CBV", "1")];
const STREAM: Set = &[("VICTORY_TITLE_STREAM_RING", "32"), ("VICTORY_TITLE_TEX_JOB_CAPS", "2")];
const SOFT: Set =
    &[("VICTORY_SOFT_PAGES", "1"), ("VICTORY_SOFT_TITLE_MAPS", "2"), ("VICTORY_SOFT_WRITE_PAGES", "1")];
#[cfg(test)]
const MEMORY: Set = &[("VICTORY_POOL_BLOCK_MB", "32"), ("VICTORY_POOL_EVACUATE", "1")];
/// The script's `-Tearing`, which the launcher does not offer (typed in:
/// `VICTORY_TEARING=1`).
#[cfg(test)]
const TEARING: Set = &[("VICTORY_TEARING", "1")];
/// Of a diagnostics build, with and without the fast set.
const DRED: &str = "VICTORY_D3D12_DRED";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Choices {
    pub exe: String,
    /// The runtime build that runs the game (and prepares its shaders): a
    /// `victory*.exe`; empty for this executable.
    pub victory: String,
    /// An index of [`PROFILES`].
    pub fsr: usize,
    /// An index of [`OUTPUTS`]: the PC FSR upscaler's output (with a
    /// [`PROFILES`] other than the first).
    pub output: usize,
    pub fsr4: bool,
    pub framegen: bool,
    /// Frame generation by FSR 3.1 where FSR 4's is offered too.
    pub framegen_3: bool,
    /// Milliseconds, as `VICTORY_FRAME_INTERVAL_MS` takes them.
    pub cap: String,
    pub series_s: bool,
    pub borderless: bool,
    /// An index of [`RT_MODES`]: off, the title's own (`VICTORY_BVH_BUILDER`)
    /// or the card's ([`HW_RT`]).
    pub rt: u8,
    /// `VICTORY_HW_RT_BLAS_MB` with hardware ray tracing (the memory for its
    /// geometry); empty for the runtime's own.
    pub blas_mb: String,
    /// `VICTORY_D3D12_ADAPTER` (part of a name, or an index); empty for the
    /// layer's own pick.
    pub adapter: String,
    pub fast: bool,
    pub stream: bool,
    pub soft: bool,
    pub gpu_opt: bool,
    /// `VICTORY_INPLACE`: 0 = off, 1 = windows, 2 = windows + title buffers.
    pub inplace: u8,
    /// Index of [`THREAD_PROFILES`] (`VICTORY_THIN_THREADS` / `VICTORY_WIDE_THREADS`).
    pub threads: usize,
    pub log: bool,
    /// Skip only the game's 4K startup intro movie (leaves in-game cutscenes intact).
    pub skip_intro: bool,
    pub first_person: bool,
    pub foot_fov: usize,
    pub vehicle_fov: usize,
    /// The PS5 build's pad effects ([`PADS`]): 0 = off, 1 = DualSense
    /// (`VICTORY_DUALSENSE`), 2 = DualShock 4 light bar (`VICTORY_DUALSHOCK`).
    pub pad: u8,
    /// An index of [`STATS_MODES`]: what the game shows in its upper left
    /// corner from the start (F3 goes through them while playing): nothing,
    /// the small fps counter (`VICTORY_FPS_COUNTER`), the detailed stats
    /// (`VICTORY_HUD=detail`) or the stats panel (`VICTORY_PANEL`).
    pub stats: u8,
    /// An index of [`PREPARES`]: what is done before each start, with the
    /// runtime build and the settings of the run.
    pub prepare: u8,
    /// Everything the pad, keyboard and mouse give the game written to a
    /// file in [`Choices::rec_dir`] (`VICTORY_INPUT_RECORD`).
    pub record: bool,
    /// Where recordings go; empty for `%LOCALAPPDATA%\revictory\rec`.
    pub rec_dir: String,
    /// The folder of the measurement scripts' marker files (`build-ok`,
    /// `stop`, `user-playing`); empty: none are looked at or made.
    pub coordination_dir: String,
    /// Refuse to start where the rendering adapter does not own the
    /// desktop's primary output.
    pub display_check: bool,
    /// `NAME=value` settings with `;` between them, over all others.
    pub extra: String,
}

pub(super) const PROFILES: [(&str, &str); 5] = [
    ("off", "Game's own upscaler"),
    ("nativeaa", "FSR Native AA (no upscaling)"),
    ("quality", "FSR Quality (2/3 scale)"),
    ("balanced", "FSR Balanced (0.59 scale)"),
    ("performance", "FSR Performance (1/2 scale)"),
];
/// The PC FSR upscaler's output (`VICTORY_OUTPUT`): the stock 4K, or 1440p
/// (Series S's video settings, fsr_4k.rs).
pub(super) const OUTPUTS: [(&str, &str); 2] =
    [("3840x2160", "FSR output 4K (3840x2160)"), ("2560x1440", "FSR output 1440p (2560x1440)")];
pub(super) const CAPS: [(&str, &str); 4] =
    [("33.333", "30 fps"), ("25.000", "40 fps"), ("16.667", "60 fps"), ("0.000", "Uncapped")];
pub(super) const INPLACE_MODES: [&str; 3] = ["Off", "Windows (1)", "Windows + Buffers (2)"];
/// Saved keys and labels of the ray tracing modes.
pub(super) const RT_MODES: [(&str, &str); 3] =
    [("off", "Off"), ("title", "The game's own (on the processor)"), ("hardware", "Hardware (the card's)")];
/// Saved keys and labels of what is done before each start (`1` was the
/// only one before the warm alone came).
pub(super) const PREPARES: [(&str, &str); 3] =
    [("0", "Nothing"), ("warm", "Warm the pipelines used"), ("1", "Translate shaders, then warm")];
/// Saved keys and display labels for the PlayStation pad effects.
pub(super) const PADS: [(&str, &str); 3] =
    [("off", "Off"), ("dualsense", "DualSense"), ("dualshock", "DualShock 4")];
/// Saved keys and display labels of the in-game stats.
/// In F3's order (the saved key is what a file keeps, not the place).
pub(super) const STATS_MODES: [(&str, &str); 4] =
    [("off", "Off"), ("counter", "FPS counter"), ("detail", "Detailed stats"), ("panel", "Full stats panel")];
/// Saved keys and display labels for the CPU-scaled worker thread stepper.
/// The last is play.ps1's: `-Fast`'s 12 list threads, the copy threads left
/// to the runtime.
pub(super) const THREAD_PROFILES: [(&str, &str); 6] = [
    ("auto", "Auto"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("max", "Max"),
    ("script", "As play.ps1"),
];
/// Of [`THREAD_PROFILES`]: play.ps1's.
pub(super) const SCRIPT_THREADS: usize = 5;
/// The keys of the launcher's own file and of the menu's it shares, which
/// a preset may name too (with `name`, `note` and the short forms `cap` and
/// `ray_tracing`).
pub(super) const KEYS: [&str; 36] = [
    "exe", "victory", "framegen_3", "series_s", "borderless", "rt", "hw_rt_blas_mb", "adapter", "fast", "stream",
    "soft", "gpu_opt", "inplace", "threads", "log", "skip_intro", "pad", "stats", "prepare", "record", "rec_dir",
    "coordination_dir", "display_check", "output", "extra", "fsr_profile", "fsr_version", "fsr_framegen",
    "first_person", "foot_fov", "vehicle_fov", "frame_interval_ms", "name", "note", "cap", "ray_tracing",
];

/// Logical CPU count used to auto-scale worker threads.
pub(super) fn logical_cpus() -> usize {
    std::thread::available_parallelism().map_or(16, usize::from)
}

/// CPU-scaled `(thin, wide)` worker thread counts for profile `idx` on `logical` CPUs.
pub(super) fn threads_for(idx: usize, logical: usize) -> (usize, usize) {
    let n = logical.max(2);
    match idx {
        1 => ((n * 3 / 8).clamp(2, 8), (n / 5).clamp(1, 4)),        // Low
        2 => ((n / 2).clamp(3, 12), (n / 4).clamp(2, 6)),           // Medium
        3 => ((n * 3 / 4).clamp(4, 16), (n * 3 / 8).clamp(2, 10)),  // High
        4 => (n.clamp(4, 20), (n / 2).clamp(2, 12)),                // Max
        _ => ((n * 3 / 4).clamp(4, 16), (n / 3).clamp(2, 10)),      // Auto
    }
}

/// Effective `(thin, wide)` worker thread counts for profile index `idx` on this PC.
pub(super) fn thread_counts(idx: usize) -> (usize, usize) {
    threads_for(idx, logical_cpus())
}

impl Default for Choices {
    fn default() -> Self {
        Choices {
            exe: String::new(),
            victory: String::new(),
            fsr: 0,
            output: 0,
            fsr4: true,
            framegen: false,
            framegen_3: false,
            cap: CAPS[0].0.into(),
            series_s: false,
            borderless: false,
            rt: 0,
            blas_mb: String::new(),
            adapter: String::new(),
            fast: true,
            stream: true,
            soft: true,
            gpu_opt: false,
            inplace: 0,
            threads: 0,
            log: true,
            skip_intro: false,
            first_person: false,
            foot_fov: 0,
            vehicle_fov: 0,
            pad: 0,
            stats: 0,
            prepare: 0,
            record: false,
            rec_dir: String::new(),
            coordination_dir: String::new(),
            display_check: true,
            extra: String::new(),
        }
    }
}

/// A frame cap as a preset may write it: `30`, `40`, `60`, `0`/`off`, or
/// milliseconds as `VICTORY_FRAME_INTERVAL_MS` takes them (with a point).
fn cap_of(v: &str) -> Option<String> {
    let v = v.trim().to_ascii_lowercase();
    Some(match v.as_str() {
        "0" | "off" | "uncapped" | "none" => "0.000".into(),
        "30" => "33.333".into(),
        "40" => "25.000".into(),
        "60" => "16.667".into(),
        _ if v.contains('.') && v.parse::<f64>().is_ok() => v,
        _ => match v.parse::<f64>() {
            Ok(fps) if fps > 0.0 => format!("{:.3}", 1000.0 / fps),
            _ => return None,
        },
    })
}

/// `key=value` lines.
pub(super) fn lines(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

/// `text` with `key` set to `value`, its other lines as they are.
pub(super) fn with_line(text: &str, key: &str, value: &str) -> String {
    let mut out: Vec<&str> =
        text.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key)).collect();
    let line = format!("{key}={value}");
    out.push(&line);
    out.join("\n") + "\n"
}

impl Choices {
    /// From the launcher's own file and the in-game menu's (`overlay.txt`),
    /// which holds what both can change.
    pub(super) fn read(own: &str, menu: &str) -> Choices {
        let (own, menu) = (lines(own), lines(menu));
        let mut c = Choices::default();
        let on = |key: &str, unset: bool| own.get(key).map_or(unset, |v| v == "1");
        let text = |key: &str| own.get(key).cloned().unwrap_or_default();
        c.first_person = menu.get("first_person").is_some_and(|v| v == "1");
        c.foot_fov = victory_core::camera::index(victory_core::camera::FOOT, menu.get("foot_fov").map(String::as_str));
        c.vehicle_fov = victory_core::camera::index(victory_core::camera::VEHICLE, menu.get("vehicle_fov").map(String::as_str));
        c.exe = text("exe");
        c.victory = text("victory");
        c.extra = text("extra");
        c.blas_mb = text("hw_rt_blas_mb");
        c.adapter = text("adapter");
        c.rec_dir = text("rec_dir");
        c.coordination_dir = text("coordination_dir");
        c.framegen_3 = on("framegen_3", c.framegen_3);
        c.series_s = on("series_s", c.series_s);
        c.borderless = on("borderless", c.borderless);
        // (`ray_tracing=1`: the title's own, as the launcher kept it before
        // the modes.)
        match own.get("rt").and_then(|key| RT_MODES.iter().position(|(k, _)| k == key)) {
            Some(pos) => c.rt = pos as u8,
            None if on("ray_tracing", false) => c.rt = 1,
            None => {}
        }
        c.fast = on("fast", c.fast);
        c.stream = on("stream", c.stream);
        c.soft = on("soft", c.soft);
        c.gpu_opt = on("gpu_opt", c.gpu_opt);
        if let Some(v) = own.get("inplace").and_then(|v| v.parse::<u8>().ok()) {
            c.inplace = v.min(2);
        }
        if let Some(key) = own.get("threads")
            && let Some(pos) = THREAD_PROFILES.iter().position(|(k, _)| k == key)
        {
            c.threads = pos;
        }
        c.log = on("log", c.log);
        c.skip_intro = on("skip_intro", c.skip_intro);
        if let Some(pos) = own.get("pad").and_then(|key| PADS.iter().position(|(k, _)| k == key)) {
            c.pad = pos as u8;
        }
        if let Some(pos) = own.get("stats").and_then(|key| STATS_MODES.iter().position(|(k, _)| k == key)) {
            c.stats = pos as u8;
        }
        if let Some(pos) = own.get("prepare").and_then(|key| PREPARES.iter().position(|(k, _)| k == key)) {
            c.prepare = pos as u8;
        }
        c.record = on("record", c.record);
        c.display_check = on("display_check", c.display_check);
        if let Some(output) = own.get("output")
            && let Some(pos) = OUTPUTS.iter().position(|(k, _)| k == output)
        {
            c.output = pos;
        }
        if let Some(profile) = menu.get("fsr_profile") {
            c.fsr = PROFILES.iter().position(|(k, _)| k == profile).unwrap_or(0);
        }
        c.fsr4 = menu.get("fsr_version").map_or(c.fsr4, |v| v == "4");
        c.framegen = menu.get("fsr_framegen").map_or(c.framegen, |v| v == "1");
        if let Some(cap) = menu.get("frame_interval_ms").filter(|v| v.parse::<f64>().is_ok()) {
            c.cap = cap.clone();
        }
        // A preset's short form (`cap=30`), over the menu's.
        if let Some(cap) = own.get("cap").and_then(|v| cap_of(v)) {
            c.cap = cap;
        }
        c
    }

    /// The launcher's own file.
    pub(super) fn own(&self) -> String {
        let bit = |b: bool| if b { "1" } else { "0" };
        let inplace = self.inplace.min(2).to_string();
        let threads = THREAD_PROFILES.get(self.threads).map_or("auto", |(k, _)| *k);
        let pad = PADS.get(usize::from(self.pad)).map_or("off", |(k, _)| *k);
        let all = [
            ("exe", self.exe.as_str()),
            ("victory", self.victory.as_str()),
            ("framegen_3", bit(self.framegen_3)),
            ("series_s", bit(self.series_s)),
            ("borderless", bit(self.borderless)),
            ("rt", RT_MODES.get(usize::from(self.rt)).map_or("off", |(k, _)| *k)),
            ("hw_rt_blas_mb", self.blas_mb.as_str()),
            ("adapter", self.adapter.as_str()),
            ("fast", bit(self.fast)),
            ("stream", bit(self.stream)),
            ("soft", bit(self.soft)),
            ("gpu_opt", bit(self.gpu_opt)),
            ("inplace", inplace.as_str()),
            ("threads", threads),
            ("log", bit(self.log)),
            ("skip_intro", bit(self.skip_intro)),
            ("pad", pad),
            ("stats", STATS_MODES.get(usize::from(self.stats)).map_or("off", |(k, _)| *k)),
            ("prepare", PREPARES.get(usize::from(self.prepare)).map_or("0", |(k, _)| *k)),
            ("record", bit(self.record)),
            ("rec_dir", self.rec_dir.as_str()),
            ("coordination_dir", self.coordination_dir.as_str()),
            ("display_check", bit(self.display_check)),
            ("output", OUTPUTS.get(self.output).map_or(OUTPUTS[0].0, |(k, _)| *k)),
            ("extra", &one_line(&self.extra)),
        ];
        all.iter().map(|(k, v)| format!("{k}={}\n", v.replace(['\r', '\n'], " "))).collect()
    }

    /// The menu's file with what both can change.
    pub(super) fn menu(&self, old: &str) -> String {
        let mut text = with_line(old, "fsr_profile", PROFILES[self.fsr].0);
        text = with_line(&text, "fsr_version", if self.fsr4 { "4" } else { "3" });
        text = with_line(&text, "fsr_framegen", if self.framegen { "1" } else { "0" });
        text = with_line(&text, "first_person", if self.first_person { "1" } else { "0" });
        text = with_line(&text, "foot_fov", victory_core::camera::FOOT[self.foot_fov]);
        text = with_line(&text, "vehicle_fov", victory_core::camera::VEHICLE[self.vehicle_fov]);
        with_line(&text, "frame_interval_ms", &self.cap)
    }

    /// The settings of a run (as `play.ps1` sets them for the same choices).
    pub(super) fn settings(&self, diagnostics: bool) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut put = |set: Set| out.extend(set.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())));
        put(BASE);
        // (The safe mode of play.ps1 is all three of these off.)
        put(if self.safe() { SAFE } else { NOT_SAFE });
        match self.rt {
            1 => put(RAY_TRACING),
            2 => put(HW_RT),
            _ => {}
        }
        if self.borderless {
            put(BORDERLESS);
        }
        if self.skip_intro {
            put(SKIP_INTRO);
        }
        match self.pad {
            1 => put(DUALSENSE),
            2 => put(DUALSHOCK),
            _ => {}
        }
        match self.stats {
            1 => put(FPS_COUNTER),
            2 => put(STATS_DETAIL),
            3 => put(STATS_PANEL),
            _ => {}
        }
        if self.fast {
            put(FAST);
            if self.soft {
                put(FAST_SOFT);
            }
        }
        if self.stream {
            put(STREAM);
        }
        if self.soft {
            put(SOFT);
        }
        if self.gpu_opt {
            put(GPU_OPT);
        }
        let fsr_on = self.fsr != 0 && !self.series_s;
        if self.framegen && fsr_on {
            put(FRAMEGEN);
        }
        if self.gpu_opt {
            out.remove("VICTORY_CARD_BUFFERS_MIN_MB");
        }
        let mut set = |k: &str, v: &str| out.insert(k.to_owned(), v.to_owned());
        // (play.ps1's threads: FAST's 12 list threads as they are.)
        if self.fast && self.threads != SCRIPT_THREADS {
            let (thin, wide) = thread_counts(self.threads);
            set("VICTORY_THIN_THREADS", &thin.to_string());
            set("VICTORY_WIDE_THREADS", &wide.to_string());
        }
        if self.rt == 2 && let Some(mb) = self.blas_mb.trim().parse::<u32>().ok().filter(|&mb| mb > 0) {
            set("VICTORY_HW_RT_BLAS_MB", &mb.to_string());
        }
        if !self.adapter.trim().is_empty() {
            set("VICTORY_D3D12_ADAPTER", self.adapter.trim());
        }
        if self.inplace > 0 {
            set("VICTORY_INPLACE", &self.inplace.min(2).to_string());
        }
        if diagnostics {
            set(DRED, if self.fast { "faults" } else { "light" });
        }
        // (Named always, so what the menu saved for a next start does not
        // go before what is chosen here. FSR 4K is Series X only.)
        set("VICTORY_FSR_4K", if fsr_on { PROFILES[self.fsr].0 } else { "0" });
        // The upscaler's output, only with it (the default, 4K, unnamed).
        if fsr_on && self.output != 0 {
            set("VICTORY_OUTPUT", OUTPUTS.get(self.output).map_or(OUTPUTS[0].0, |(k, _)| *k));
        }
        set("VICTORY_FSR_VERSION", if self.fsr4 { "4" } else { "3" });
        if !(self.framegen && fsr_on) {
            set("VICTORY_FSR_FRAMEGEN", "0");
        }
        if self.framegen_3 {
            set("VICTORY_FRAMEGEN_VERSION", "3");
        }
        set("VICTORY_FOOT_FOV", victory_core::camera::FOOT[self.foot_fov]);
        set("VICTORY_VEHICLE_FOV", victory_core::camera::VEHICLE[self.vehicle_fov]);
        set("VICTORY_FIRST_PERSON", if self.first_person { "1" } else { "0" });
        set("VICTORY_FRAME_INTERVAL_MS", &self.cap);
        out.extend(extra(&self.extra));
        out
    }

    pub(super) fn safe(&self) -> bool {
        !self.fast && !self.stream && !self.soft && !self.gpu_opt
    }
}

/// The keyboard and mouse controls kept in `path` (`controls.txt`, which the
/// game reads when it starts); the defaults where it has none.
pub(super) fn read_controls(path: &Path) -> Controls {
    Controls::parse(&std::fs::read_to_string(path).unwrap_or_default()).0
}

/// Keeps `c` in `path`: our lines changed, every other line as it was.
pub(super) fn write_controls(path: &Path, c: &Controls) -> std::io::Result<()> {
    let old = std::fs::read_to_string(path).unwrap_or_default();
    std::fs::write(path, c.write_into(&old))
}

/// The settings typed in, one a line or with `;` between them, as one line
/// (`NAME=value; NAME=value`) for the launcher's file.
pub(super) fn one_line(text: &str) -> String {
    text.split([';', '\n']).map(str::trim).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("; ")
}

/// The settings typed in: `VICTORY_` names only, the rest is left out.
pub(super) fn extra(text: &str) -> BTreeMap<String, String> {
    text.split([';', '\n'])
        .filter_map(|part| part.split_once('='))
        .map(|(k, v)| (k.trim().to_uppercase(), v.trim().to_owned()))
        .filter(|(k, _)| k.strip_prefix("VICTORY_").is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `VICTORY_NAME = 'value'` of play.ps1's code.
    fn script() -> std::collections::BTreeSet<(String, String)> {
        let text = include_str!("../../../../scripts/play.ps1");
        let code: String = text.lines().filter(|l| !l.trim_start().starts_with('#')).map(|l| format!("{l}\n")).collect();
        let mut out = std::collections::BTreeSet::new();
        for part in code.split("VICTORY_").skip(1) {
            let name: String = part.chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_').collect();
            let rest = part[name.len()..].trim_start();
            if let Some(value) = rest.strip_prefix('=').map(str::trim_start).and_then(|r| r.strip_prefix('\'')) {
                let value = value.split('\'').next().unwrap_or("");
                out.insert((format!("VICTORY_{name}"), value.to_owned()));
            }
        }
        out
    }

    #[test]
    fn the_settings_are_those_of_the_script() {
        let mut ours: std::collections::BTreeSet<(String, String)> = [
            BASE, SAFE, NOT_SAFE, RAY_TRACING, HW_RT, BORDERLESS, SKIP_INTRO, DUALSENSE, DUALSHOCK, FRAMEGEN, FAST, FAST_SOFT, GPU_OPT, CBV, STREAM,
            SOFT, MEMORY, TEARING,
        ]
        .iter()
        .flat_map(|set| set.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())))
        .collect();
        ours.insert((DRED.into(), "light".into()));
        ours.insert((DRED.into(), "faults".into()));
        assert_eq!(ours, script());
    }

    #[test]
    fn what_is_chosen_is_kept() {
        let c = Choices {
            exe: r"C:\a b\game.exe".into(),
            victory: r"D:\builds\victory-plain.exe".into(),
            fsr: 2,
            output: 1,
            fsr4: false,
            framegen: true,
            framegen_3: true,
            cap: "16.667".into(),
            series_s: true,
            borderless: true,
            rt: 2,
            blas_mb: "1200".into(),
            adapter: "RX 9070".into(),
            fast: false,
            stream: false,
            soft: false,
            gpu_opt: true,
            inplace: 2,
            threads: 4,
            log: false,
            skip_intro: true,
            first_person: true,
            foot_fov: 2,
            vehicle_fov: 5,
            pad: 2,
            stats: 1,
            prepare: 1,
            record: true,
            rec_dir: r"D:\victory-runs\rec".into(),
            coordination_dir: r"D:\victory-runs".into(),
            display_check: false,
            extra: "VICTORY_A=1; VICTORY_B=2=3".into(),
        };
        let menu = c.menu("cheats=1\nfsr_profile=quality\n");
        assert!(menu.contains("cheats=1\n"), "the menu's other settings stay: {menu}");
        assert_eq!(Choices::read(&c.own(), &menu), c);
        assert_eq!(Choices::read("", ""), Choices::default());
    }

    #[test]
    fn the_controls_are_kept_with_the_lines_of_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controls.txt");
        // No file: the defaults; a first save writes every setting.
        assert_eq!(read_controls(&path), Controls::default());
        let mut c = Controls::default();
        let jump = Controls::index("a").unwrap();
        let map = Controls::index("view").unwrap();
        assert_eq!(c.set_first(jump, b'M'), Some(map));
        c.mouse_sens = 2.25;
        c.mouse_look = false;
        write_controls(&path, &c).unwrap();
        assert_eq!(read_controls(&path), c);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\na=M,Enter\n") && text.contains("\nview=\n") && text.contains("\nmouse_look=0\n"), "{text}");
        // Lines written by hand stay where they are.
        std::fs::write(&path, format!("# mine\nsomething_else=1\n{text}")).unwrap();
        c.invert_y = true;
        write_controls(&path, &c).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\nsomething_else=1\n"), "{text}");
        assert_eq!(text.matches("invert_y=").count(), 1);
        assert_eq!(read_controls(&path), c);
    }

    #[test]
    fn what_a_run_gets() {
        let c = Choices { fsr: 2, framegen: true, ..Choices::default() };
        let s = c.settings(false);
        assert_eq!(s["VICTORY_FSR_4K"], "quality");
        assert_eq!(s["VICTORY_FSR_VERSION"], "4");
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "1");
        assert!(!s.contains_key("VICTORY_OUTPUT"), "4K, as before: unnamed");
        assert_eq!(s["VICTORY_JOIN_SEND"], "1");
        assert_eq!(s["VICTORY_CARD_BUFFERS_MIN_MB"], "1");
        assert!(!s.contains_key("VICTORY_CARD_BUFFERS_MIN_KB"));
        assert!(!s.contains_key("VICTORY_LEGACY_MUL"));
        assert!(!s.contains_key("VICTORY_TARGET_BARRIERS"));
        assert!(!s.contains_key("VICTORY_JOIN_BARRIERS_MORE"));
        assert!(!s.contains_key("VICTORY_JOIN_CLAMP_BARRIERS"));
        assert!(!s.contains_key(DRED));
        // Extra GPU optimizations toggle replaces MIN_MB with MIN_KB=256 and sets the extra switches.
        let opt = Choices { gpu_opt: true, ..Choices::default() }.settings(false);
        assert_eq!(opt["VICTORY_JOIN_BARRIERS_MORE"], "1");
        assert_eq!(opt["VICTORY_JOIN_CLAMP_BARRIERS"], "1");
        assert_eq!(opt["VICTORY_TARGET_BARRIERS"], "1");
        assert_eq!(opt["VICTORY_CARD_BUFFERS_MIN_KB"], "256");
        assert_eq!(opt["VICTORY_LEGACY_MUL"], "data");
        assert_eq!(opt["VICTORY_SUBMIT_PREP"], "full");
        assert!(!opt.contains_key("VICTORY_CARD_BUFFERS_MIN_MB"));
        // In-place memory & CPU-scaled worker thread profiles.
        assert!(!s.contains_key("VICTORY_INPLACE"));
        let ip = Choices { inplace: 1, threads: 4, ..Choices::default() }.settings(false);
        assert_eq!(ip["VICTORY_INPLACE"], "1");
        let (max_thin, max_wide) = thread_counts(4);
        assert_eq!(ip["VICTORY_THIN_THREADS"], max_thin.to_string());
        assert_eq!(ip["VICTORY_WIDE_THREADS"], max_wide.to_string());
        // Scaling across smaller and larger CPUs for every preset.
        assert_eq!(threads_for(0, 8), (6, 2));
        assert_eq!(threads_for(1, 8), (3, 1));
        assert_eq!(threads_for(4, 8), (8, 4));
        assert_eq!(threads_for(0, 16), (12, 5));
        assert_eq!(threads_for(2, 16), (8, 4));
        assert_eq!(threads_for(4, 16), (16, 8));
        assert_eq!(threads_for(0, 32), (16, 10));
        assert_eq!(threads_for(4, 32), (20, 12));
        // Skip intro sets VICTORY_SKIP_BINK=intro (and stays unset when off).
        assert!(!s.contains_key("VICTORY_SKIP_BINK"));
        let skipped = Choices { skip_intro: true, ..Choices::default() }.settings(false);
        assert_eq!(skipped["VICTORY_SKIP_BINK"], "intro");
        // The pad effects: one switch each, neither when off.
        assert!(!s.contains_key("VICTORY_DUALSENSE") && !s.contains_key("VICTORY_DUALSHOCK"));
        let ds = Choices { pad: 1, ..Choices::default() }.settings(false);
        assert_eq!(ds["VICTORY_DUALSENSE"], "1");
        assert!(!ds.contains_key("VICTORY_DUALSHOCK"));
        let ds4 = Choices { pad: 2, ..Choices::default() }.settings(false);
        assert_eq!(ds4["VICTORY_DUALSHOCK"], "1");
        assert!(!ds4.contains_key("VICTORY_DUALSENSE"));
        // The in-game stats: one switch each, neither when off; typed in, the
        // extra settings' value instead of ours.
        let none = ["VICTORY_FPS_COUNTER", "VICTORY_HUD", "VICTORY_PANEL"];
        assert!(none.iter().all(|k| !s.contains_key(*k)));
        for (stats, key, value) in [(1, "VICTORY_FPS_COUNTER", "1"), (2, "VICTORY_HUD", "detail"), (3, "VICTORY_PANEL", "1")] {
            let set = Choices { stats, ..Choices::default() }.settings(false);
            assert_eq!(set[key], value);
            assert!(none.iter().filter(|k| **k != key).all(|k| !set.contains_key(*k)), "{set:?}");
        }
        let typed = Choices { stats: 1, extra: "VICTORY_FPS_COUNTER=0".into(), ..Choices::default() }.settings(false);
        assert_eq!(typed["VICTORY_FPS_COUNTER"], "0");
        // Saved by key: a file of before the detailed stats reads the same.
        assert_eq!(Choices::read("stats=panel\n", "").stats, 3);
        assert_eq!(Choices::read("stats=detail\n", "").stats, 2);
        assert_eq!(Choices::read("stats=huge\n", "").stats, 0);
        let detail = Choices { stats: 2, ..Choices::default() };
        assert!(detail.own().contains("stats=detail\n"));
        assert_eq!(Choices::read(&detail.own(), "").stats, 2);
        // Series S mode forces FSR 4K and frame generation off (FSR 4K is Series X only).
        let ss = Choices { series_s: true, fsr: 1, framegen: true, ..Choices::default() }.settings(false);
        assert_eq!((ss["VICTORY_FSR_4K"].as_str(), ss["VICTORY_FSR_FRAMEGEN"].as_str()), ("0", "0"));
        // Native AA at 1440p; the output only with the upscaler.
        let aa = Choices { fsr: 1, output: 1, ..Choices::default() }.settings(false);
        assert_eq!((aa["VICTORY_FSR_4K"].as_str(), aa["VICTORY_OUTPUT"].as_str()), ("nativeaa", "2560x1440"));
        let off = Choices { fsr: 0, output: 1, ..Choices::default() }.settings(false);
        assert!(!off.contains_key("VICTORY_OUTPUT"));
        // Frame generation needs the upscaler.
        let s = Choices { framegen: true, ..Choices::default() }.settings(true);
        assert_eq!((s["VICTORY_FSR_4K"].as_str(), s["VICTORY_FSR_FRAMEGEN"].as_str()), ("0", "0"));
        assert_eq!(s[DRED], "faults");
        let safe = Choices { fast: false, stream: false, soft: false, ..Choices::default() }.settings(false);
        assert_eq!(safe["VICTORY_LAND_ECHO"], "0");
        assert!(!safe.contains_key("VICTORY_THIN"));
        // What is typed in goes over the rest; only our settings.
        let typed = Choices { extra: "victory_relay = 1; PATH=x; VICTORY_=2; VICTORY_A B=1".into(), ..Choices::default() };
        let s = typed.settings(false);
        assert_eq!(s["VICTORY_RELAY"], "1");
        assert!(s.keys().all(|k| k.starts_with("VICTORY_")));
        assert_eq!(extra(&typed.extra).len(), 1);
    }

    #[test]
    fn hardware_ray_tracing_is_that_of_hand_play() {
        // What D:\victory-runs\play-mission.ps1 -Rt hw hands play.ps1 beside
        // the picture and the frame cap (its -More), the adapter pin aside.
        let mission: std::collections::BTreeSet<(&str, &str)> = [
            ("VICTORY_HW_RT", "1"),
            ("VICTORY_POOL_GIVE_BACK", "2"),
            ("VICTORY_ALLOCATOR_POOL", "1"),
            ("VICTORY_DSTORAGE_IO", "direct"),
            ("VICTORY_PLACED_FORWARD", "1"),
            ("VICTORY_CARD_STEPS_FORWARD", "1"),
        ]
        .into();
        assert_eq!(HW_RT.iter().copied().collect::<std::collections::BTreeSet<_>>(), mission);
        // play.ps1 -HwRtFull sets the same, in its block.
        let text = include_str!("../../../../scripts/play.ps1");
        let block = text.split("if ($HwRtFull) {").nth(1).and_then(|b| b.split('}').next()).expect("the -HwRtFull block");
        for (k, v) in HW_RT.iter().filter(|(k, _)| *k != "VICTORY_HW_RT") {
            assert!(block.contains(&format!("$settings.{k} = '{v}'")), "{k}={v} not in play.ps1 -HwRtFull");
        }
        assert!(text.contains("if ($HwRt -or $HwRtFull) { $settings.VICTORY_HW_RT = '1' }"));
        // The hardware mode is all of it, with the budget and the pin; the
        // title's builder is not set; off is none of it.
        let hw = Choices { rt: 2, blas_mb: "1200".into(), adapter: " RX 9070 ".into(), ..Choices::default() }.settings(false);
        for (k, v) in HW_RT {
            assert_eq!(hw[*k], *v, "{k}");
        }
        assert_eq!((hw["VICTORY_HW_RT_BLAS_MB"].as_str(), hw["VICTORY_D3D12_ADAPTER"].as_str()), ("1200", "RX 9070"));
        assert!(!hw.contains_key("VICTORY_BVH_BUILDER"));
        let off = Choices::default().settings(false);
        assert!(HW_RT.iter().all(|(k, _)| !off.contains_key(*k)) && !off.contains_key("VICTORY_D3D12_ADAPTER"));
        // A budget is only with the hardware mode, and only a number.
        let title = Choices { rt: 1, blas_mb: "1200".into(), ..Choices::default() }.settings(false);
        assert_eq!(title["VICTORY_BVH_BUILDER"], "1");
        assert!(!title.contains_key("VICTORY_HW_RT_BLAS_MB") && !title.contains_key("VICTORY_HW_RT"));
        let junk = Choices { rt: 2, blas_mb: "lots".into(), ..Choices::default() }.settings(false);
        assert!(!junk.contains_key("VICTORY_HW_RT_BLAS_MB"));
    }

    #[test]
    fn short_forms_and_old_keys_are_read() {
        let cap = |v: &str| Choices::read(&format!("cap={v}\n"), "frame_interval_ms=25.000\n").cap;
        assert_eq!([cap("30"), cap("40"), cap("60"), cap("off"), cap("0"), cap("50"), cap("20.5")], [
            "33.333", "25.000", "16.667", "0.000", "0.000", "20.000", "20.5"
        ]);
        // Nothing understood: the menu's.
        assert_eq!(cap("fast"), "25.000");
        // Before the modes and the warm alone: ray_tracing=1, prepare=1.
        let old = Choices::read("ray_tracing=1\nprepare=1\n", "");
        assert_eq!((old.rt, old.prepare), (1, 2));
        assert_eq!(Choices::read("ray_tracing=1\nrt=hardware\nprepare=warm\n", "").rt, 2);
        assert_eq!(Choices::read("prepare=warm\n", "").prepare, 1);
        // play.ps1's threads: its 12 list threads, the copy threads the runtime's.
        let script = Choices { threads: SCRIPT_THREADS, ..Choices::default() };
        assert_eq!(Choices::read(&script.own(), "").threads, SCRIPT_THREADS);
        let s = script.settings(false);
        assert_eq!(s["VICTORY_THIN_THREADS"], "12");
        assert!(!s.contains_key("VICTORY_WIDE_THREADS"));
        // The extra settings, typed one a line, kept on one.
        assert_eq!(one_line(" VICTORY_A=1\r\n\nVICTORY_B=2 ;VICTORY_C=3\n"), "VICTORY_A=1; VICTORY_B=2; VICTORY_C=3");
    }
}
