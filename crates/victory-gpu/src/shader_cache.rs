//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator's
//! version ([`victory_shader::TRANSLATOR_VERSION`]) and by its settings.
//! A rebuild that leaves the version keeps every translation: the store
//! grows by the shaders a change made translate, not by a whole new set
//! each build (16 GB of sets of earlier builds had piled up when the key
//! was the translator's source). Entries go through `victory-pipeline`'s
//! content-addressed cache, which writes them atomically; an entry that
//! does not read back is translated again.
//!
//! Each entry also names the build of the translator that made it (the
//! BLAKE3 of its sources, `build.rs`). One of an earlier build is served
//! as it is, and counted; `victory shaders` ([`precompile`]) translates it
//! again, keeps the new one and says how many came out different (then
//! the version should have been bumped). `VICTORY_SHADER_FRESH=1` does the
//! same in a run; `VICTORY_SHADER_KEY=source` keys by the translator's
//! source as before (a separate set for each build).
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too, and [`FORMAT`] bumped.
//! (Except the diagnostics' loop limits, `HostShader::loop_limits`: a tail
//! only a translation that has them writes, under a key of its own,
//! `VICTORY_LOOP_CUTS`; every other entry is as it was. Likewise the record
//! of hardware ray tracing, `HostShader::ray_queries`: written only when it
//! is not the default, which only happens under the key of `VICTORY_HW_RT=1`,
//! after the loop limits and a 0 word. A count of loop limits is never 0, so
//! the word tells the two tails apart, and a decoder from before refuses
//! such an entry: it is translated again.)

use crate::ShaderPublication;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// The encoding of entries ([`encode`]), part of the key.
const FORMAT: u32 = 2;

use victory_pipeline::{Cache, CacheKey};
use victory_shader::emit::{HostShader, RayQueries, StaticSampler, UserData};
use victory_shader::resource::RootIndexedView;
use victory_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
/// Stale entries observed, successful fresh comparisons, and changed outputs.
/// A comparison is recorded even if a competing reader prevents publication.
static STALE: AtomicU64 = AtomicU64::new(0);
static REFRESHED: AtomicU64 = AtomicU64::new(0);
static CHANGED: AtomicU64 = AtomicU64::new(0);

/// The build of the translator (the BLAKE3 of its sources, `build.rs`).
const SOURCE: &str = env!("VICTORY_TRANSLATOR");

/// How cached translations are keyed (`VICTORY_SHADER_KEY`).
fn keyed_by_source() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_SHADER_KEY").is_ok_and(|v| v == "source"))
}

/// Whether a run translates entries of an earlier build again
/// (`VICTORY_SHADER_FRESH=1`; [`precompile`] always does).
fn refresh_in_runs() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHADER_FRESH").is_some_and(|v| v == "1"))
}

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "no shader cache"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// Since the start: entries of an earlier build of the translator met,
/// successful comparisons against a fresh translation, and comparisons
/// whose output changed. Comparisons count even when publication fails.
pub fn stale_counts() -> (u64, u64, u64) {
    (STALE.load(Ordering::Relaxed), REFRESHED.load(Ordering::Relaxed), CHANGED.load(Ordering::Relaxed))
}

/// Keep this table in sync with the reads in victory-shader/src. Its
/// host, RT, numeric and per-program controls are keyed separately.
fn emitter_switches(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<u8> {
    // Older entries did not distinguish mesh splitting, size-from-table or
    // early depth. Even an old default-address entry may contain either form.
    let mut bytes = b"effective emitter switches v1".to_vec();
    for name in [
        "VICTORY_WAVE_DEEP_SKIPS", "VICTORY_WAVE_OWN_BITS", "VICTORY_LDS_FLAGS",
        "VICTORY_F16_MODE", "VICTORY_HELPER_OWN", "VICTORY_FIRST_HALF",
        "VICTORY_BVH_FENCES", "VICTORY_BVH_BOUNDS", "VICTORY_BVH_INVERTED_MISS",
        "VICTORY_CUBE_ARRAYS", "VICTORY_MESH_SPLIT", "VICTORY_SIZE_FROM_TABLE",
        "VICTORY_EARLY_DEPTH",
    ] {
        bytes.push(u8::from(get(name).is_none_or(|v| v != "0")));
    }
    for name in ["VICTORY_F16_NEAREST", "VICTORY_CS_DERIVATIVES", "VICTORY_FIRSTLANE_OWN"] {
        bytes.push(u8::from(get(name).is_some_and(|v| v == "1")));
    }
    for name in ["VICTORY_STRICT_JOINS", "VICTORY_MESH_OUTPUT_STRICT"] {
        bytes.push(u8::from(get(name).is_some()));
    }
    for (name, special) in [("VICTORY_WAVE_LOCAL", "idiom"), ("VICTORY_WAVE_WIDE", "1")] {
        bytes.push(match get(name) {
            Some(v) if v == "0" => 0,
            Some(v) if v == special => 2,
            _ => 1,
        });
    }
    bytes.push(match get("VICTORY_F32_DENORM").as_deref().and_then(|v| v.to_str()).map(str::trim) {
        Some("ftz") => 1,
        Some("preserve") => 2,
        _ => 0,
    });
    bytes
}

/// What identifies a translation beside its container: the translator's
/// version (or with `VICTORY_SHADER_KEY=source` its sources), the form of
/// entries, the settings it runs with, and what it was told of the host.
/// Not our executable: a rebuild of anything else used to translate every
/// shader again.
fn build() -> [u8; 32] {
    // The view heap's null slot differs by host GPU: a translation cached
    // without the clamp must not be served (`host_settings` below).
    crate::descriptor::host::probe_view_limit();
    // Hardware ray tracing (`VICTORY_HW_RT=1`): the translator's gate is set
    // (`hwrt::manager`) before the first key, so no key made before it can
    // name a translation made after it (lifted under the key without).
    if crate::hwrt::requested() {
        let _ = crate::hwrt::active();
    }
    static FIXED: OnceLock<Vec<u8>> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        // The limit of loops that walk a ray-tracing structure.
        let traversal = victory_shader::emit::traversal_loop_limit();
        tracing::info!(
            "VICTORY_BVH_LOOP_LIMIT: compute loops that run the ray-tracing node test stop after {traversal} iterations"
        );
        let mut bytes = if keyed_by_source() {
            SOURCE.as_bytes().to_vec()
        } else {
            format!("version {}", victory_shader::TRANSLATOR_VERSION).into_bytes()
        };
        bytes.extend_from_slice(&FORMAT.to_le_bytes());
        bytes.extend_from_slice(&limit.to_le_bytes());
        // So is the traversal loops' own (`VICTORY_BVH_LOOP_LIMIT`; 0: off).
        bytes.extend_from_slice(&victory_shader::emit::bvh_loop_limit().unwrap_or(0).to_le_bytes());
        // Which group barriers wait is part of the translation too.
        bytes.push(victory_shader::emit::group_sync());
        bytes.extend_from_slice(&emitter_switches(|name| std::env::var_os(name)));
        // And which clean-up passes ran over the translated code.
        bytes.extend_from_slice(&victory_shader::emit::shader_opt().to_le_bytes());
        // Renderer port 5 (`VICTORY_PORT_CBV=1`): constant buffers read as raw
        // bytes. Only when on, so the translations cached without it keep
        // their key.
        if victory_shader::emit::constants_raw() {
            bytes.extend_from_slice(b"VICTORY_PORT_CBV=1");
        }
        // The node test's second half looked up again (`VICTORY_BVH_PAGE_REUSE=0`),
        // likewise only when set.
        if !victory_shader::emit::bvh_page_reuse() {
            bytes.extend_from_slice(b"VICTORY_BVH_PAGE_REUSE=0");
        }
        // The form of legacy products (`VICTORY_LEGACY_MUL`), likewise only
        // when set: a set of translations of its own per form.
        if let Some(form) = victory_shader::emit::legacy_mul_key() {
            bytes.extend_from_slice(b"VICTORY_LEGACY_MUL=");
            bytes.extend_from_slice(form.as_bytes());
        }
        bytes
    });
    let mut hash = blake3::Hasher::new();
    hash.update(fixed);
    let rt = RtKey {
        hw_rt: victory_shader::emit::hw_rt(),
        no_lift: !victory_shader::emit::hw_rt_lift(),
        miss: victory_shader::emit::bvh_miss(),
        // (hardware ray tracing only: what else decides what is lifted)
        heap: victory_shader::emit::host_heap_tlas(),
        programs: victory_shader::emit::hw_rt_programs(),
        proceed: victory_shader::emit::hw_rt_proceed_limit(),
    };
    hash.update(&host_key(
        victory_shader::emit::host_settings(),
        victory_shader::emit::count_loop_cuts(),
        victory_shader::emit::count_cuts(),
        rt,
    ));
    *hash.finalize().as_bytes()
}

/// The switches of hardware ray tracing, as the translator sees them
/// ([`host_key`]). The default is all off.
#[derive(Clone, Copy, Default)]
struct RtKey {
    /// `VICTORY_HW_RT=1` on a host with inline ray tracing
    /// (`victory_shader::emit::hw_rt`).
    hw_rt: bool,
    /// `VICTORY_HW_RT_LIFT=0`.
    no_lift: bool,
    /// The node test misses (`VICTORY_BVH_MISS=1`, or with `hw_rt` unless
    /// the title's builder runs beside it, `hw_rt_beside`).
    miss: bool,
    /// With `hw_rt`: loops that pick their structure from the heap lift
    /// (`victory_shader::emit::host_heap_tlas`).
    heap: bool,
    /// With `hw_rt`: `VICTORY_HW_RT_PROGRAMS`.
    programs: Option<&'static str>,
    /// With `hw_rt`: the bound on a lifted loop's `Proceed` iterations
    /// (`VICTORY_HW_RT_PROCEED_LIMIT`).
    proceed: u32,
}

/// The form of hardware ray tracing's lifted programs: raised when a change
/// of the lift changes what it emits (an entry of an older form must not be
/// served). Keyed only with `hw_rt`. 1: the commit condition read from EXEC
/// (`hw-rt` H0). 2: a lifted loop's `Proceed` iterations bounded.
const HW_RT_FORM: u32 = 2;

/// The part of [`build`]'s key that is set with the host, after the fixed
/// part. (A blake3 hash of the two parts is the hash of their bytes one
/// after the other, so this is the key it was before as one piece.)
fn host_key(settings: [u32; 4], loop_cuts: bool, cuts: bool, rt: RtKey) -> Vec<u8> {
    let mut bytes = Vec::new();
    for value in settings {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    // Diagnostics: the lanes loop limits stop counted (`VICTORY_RT_STAMPS`
    // in the programs that run the node test, `VICTORY_LOOP_CUTS` in every
    // compute program, set with the host). Only when on, so the other
    // translations keep their key; never in a build without the
    // `diagnostics` feature.
    if loop_cuts {
        bytes.extend_from_slice(b"loop cuts counted in every compute program");
    } else if cuts {
        bytes.extend_from_slice(b"loop cuts counted");
    }
    // Hardware ray tracing: loops lifted to `RayQuery` and the node test's
    // miss form. Only when on, so every other translation keeps its key
    // (`host_settings` stays four values for that reason).
    if rt.hw_rt {
        bytes.extend_from_slice(b"VICTORY_HW_RT=1");
        if rt.no_lift {
            bytes.extend_from_slice(b"VICTORY_HW_RT_LIFT=0");
        }
        bytes.extend_from_slice(b" form");
        bytes.extend_from_slice(&HW_RT_FORM.to_le_bytes());
        // (the software walk kept beside the lifted loops, the title's
        // builder running: `hw_rt_beside`)
        bytes.push(if rt.miss { b'm' } else { b'w' });
        if rt.no_lift {
            return bytes;
        }
        bytes.push(u8::from(rt.heap));
        if let Some(list) = rt.programs {
            bytes.extend_from_slice(b"VICTORY_HW_RT_PROGRAMS=");
            bytes.extend_from_slice(list.as_bytes());
        }
        bytes.extend_from_slice(b"proceed limit");
        bytes.extend_from_slice(&rt.proceed.to_le_bytes());
    } else if rt.miss {
        bytes.extend_from_slice(b"VICTORY_BVH_MISS=1");
    }
    bytes
}

/// What tells one set of translations from another ([`build`]).
pub(crate) fn translation() -> [u8; 32] {
    build()
}

/// Hex encoding of the current shader translation build key (probing the host
/// first so GPU capabilities are included, as [`precompile`] does).
pub fn translation_hex() -> String {
    let _ = crate::host::host();
    blake3::Hash::from(build()).to_hex().to_string()
}

/// Reports the disk outcome of this lookup, refreshing stale entries.
/// Probe the host first because its capabilities affect translation.
pub fn precompile(container: &[u8]) -> Result<ShaderPublication, String> {
    let _ = crate::host::host();
    let Some(cache) = CACHE.get() else {
        return Ok(ShaderPublication::Unstored("shader cache unavailable".into()));
    };
    let translate = |c: &[u8]| victory_shader::emit::translate(c).map_err(|e| e.to_string());
    cached_by(cache, &build(), SOURCE, container, translate, true).map(|(_, publication)| publication)
}

/// The title's batch culling programs, by the first 16 hex digits of their
/// containers' BLAKE3 (`flashrec::culls` names them too), that get a floor
/// under their stores with `VICTORY_CULL_STORE_FLOOR=1` ([`cull_floor`]).
///
/// What they do: each dispatch is given one raw unordered-access view of the
/// title's whole 174 MB heap ([`CULL_VIEW`]) and writes all it makes through
/// it, at byte addresses it works out from job records it reads through
/// other views. The view bounds nothing.
///
/// What went wrong elsewhere (upstream PR #24, staticman256, RX 9070 XT, not
/// seen here yet): every few minutes of play a burst of these adds landed in
/// the heap's first 262 KiB instead, where the title keeps its descriptor
/// records and the nodes of its frame allocator's lists; a count added to a
/// node's pointer moved it, and the title faulted in its own code some
/// frames later (access violations at +0x4e9b54a among others). The records
/// were checked at submission and were sound (their targets lay 90 to 115 MB
/// in), so the address goes wrong between our copies and the card, and
/// where is not known: the floor is a guard, not a fix. 24 of 36 crashed
/// runs there were of this kind or the sampler one
/// (`descriptor::host::sampler_in_views`).
const CULLS: [(&str, &str); 4] = [
    ("17af15c4015cb4b6", "prop"),
    ("55679a0547649d0b", "tree"),
    ("89d08e561897d4e5", "tree_imposter"),
    ("fdd56d97a806bcca", "prop_nocull"),
];

/// The byte of the title's bindless table at which the descriptor of that
/// view sits (a raw unordered-access view of the whole heap). It is the only
/// view the culling programs load from that byte (`host/card_steps.rs` says
/// the same of the frame capture).
const CULL_VIEW: u32 = 5920;

/// Culling programs translated with the floor since the start.
static CULLS_FLOORED: AtomicU64 = AtomicU64::new(0);

/// With `VICTORY_CULL_STORE_FLOOR=1` (off by default), the floor in bytes:
/// in the culling programs ([`CULLS`]) a lane whose byte of the whole-heap
/// view lies below it skips its store or atomic through that view
/// (`victory_shader::emit::with_store_floor`), wherever the write would have
/// gone (title memory in place on the card as much as a host copy). The
/// floor is `VICTORY_CULL_FLOOR_MB` MiB (16 unless set, at most 2047).
///
/// It is a line drawn between what was seen (strays within 262 KiB of the
/// start, the records' own places 90 MB in and more), not a bound the title
/// gives: a stray above it is not caught, and culling output the title
/// should ever place below it would be dropped with the strays (plants and
/// props gone there): lower the floor then. Other programs that write
/// through the same view are left alone.
fn cull_floor() -> Option<u32> {
    static FLOOR: OnceLock<Option<u32>> = OnceLock::new();
    *FLOOR.get_or_init(|| {
        if !std::env::var("VICTORY_CULL_STORE_FLOOR").is_ok_and(|v| v.trim() == "1") {
            return None;
        }
        let mb = std::env::var("VICTORY_CULL_FLOOR_MB").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(16).min(2047);
        (mb != 0).then_some(mb << 20)
    })
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| victory_shader::emit::translate(c).map_err(|e| e.to_string());
    // The title's batch culling programs with a floor under their stores
    // through the whole-heap view (`VICTORY_CULL_STORE_FLOOR=1`,
    // [`cull_floor`]). Translated anew each run and not cached, as the
    // diagnostic below: an entry made without the floor, or with another
    // one, is never served for them. (The pipeline library names a
    // pipeline by its DXIL, so no old pipeline is served either.)
    if let Some(floor) = cull_floor() {
        let hash = &blake3::hash(container).to_hex()[..16];
        if let Some(&(_, name)) = CULLS.iter().find(|c| c.0 == hash) {
            let (shader, stores) = victory_shader::emit::with_store_floor(CULL_VIEW, floor, || translate(container));
            let given = CULLS_FLOORED.fetch_add(1, Ordering::Relaxed) + 1;
            match (&shader, stores) {
                (Err(_), _) => {}
                // (The translation changed and the view is no longer told
                // by its table byte: the title is not kept from it.)
                (Ok(_), 0) => tracing::warn!(
                    hash,
                    name,
                    "VICTORY_CULL_STORE_FLOOR: no store of this culling program goes through the view at byte 5920 of its table: nothing keeps it from the first bytes of the title's heap"
                ),
                (Ok(_), stores) if given <= 8 => tracing::info!(
                    hash,
                    name,
                    stores,
                    floor_mb = floor >> 20,
                    given,
                    "VICTORY_CULL_STORE_FLOOR: this culling program's stores through its view of the title's whole heap are skipped below the floor"
                ),
                (Ok(_), _) => {}
            }
            return shader;
        }
    }
    // A diagnostic (`VICTORY_ZERO_MIP_LOADS=<hash>,…`): the programs named
    // read zeros from every level they load (the title's culling programs:
    // nothing in front of anything in their depth pyramid). Translated
    // anew each run, not cached.
    if let Ok(names) = std::env::var("VICTORY_ZERO_MIP_LOADS") {
        let hash = &blake3::hash(container).to_hex()[..16];
        if names.split(',').any(|n| n.trim().eq_ignore_ascii_case(hash)) {
            tracing::warn!(hash, "VICTORY_ZERO_MIP_LOADS: this program's level reads give zeros");
            return victory_shader::emit::with_zero_mip_loads(|| translate(container));
        }
    }
    match CACHE.get() {
        Some(cache) => cached(cache, &build(), container, translate, refresh_in_runs()),
        None => translate(container),
    }
}

/// `refresh`: an entry an earlier build of the translator made is
/// translated again (and replaced) rather than served.
fn cached(
    cache: &Cache,
    build: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
    refresh: bool,
) -> Result<HostShader, String> {
    cached_by(cache, build, SOURCE, container, translate, refresh).map(|(shader, _)| shader)
}

/// [`cached`] with the build of the translator given (`source`).
fn cached_by(
    cache: &Cache,
    build: &[u8; 32],
    source: &str,
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
    refresh: bool,
) -> Result<(HostShader, ShaderPublication), String> {
    let input = [&build[..], container].concat();
    let key = CacheKey::from_parts("shader.dxil", 1, &input);
    let path = cache.path_for(&key);
    let previous = std::fs::read(&path).ok().and_then(|bytes| decode(&bytes));
    let old = match previous {
        Some((shader, made_by)) => {
            let stale = made_by != source.as_bytes();
            if stale {
                STALE.fetch_add(1, Ordering::Relaxed);
            }
            if stale && !refresh {
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| tracing::info!("serving translations of the same version from an earlier build; victory shaders refreshes them"));
            }
            if !stale || !refresh {
                HITS.fetch_add(1, Ordering::Relaxed);
                return Ok((shader, ShaderPublication::Hit));
            }
            Some(shader)
        }
        None => None,
    };
    MISSES.fetch_add(1, Ordering::Relaxed);
    let shader = translate(container)?;
    if let Some(old) = old {
        REFRESHED.fetch_add(1, Ordering::Relaxed);
        if old != shader {
            CHANGED.fetch_add(1, Ordering::Relaxed);
        }
    }
    let publication = match cache.store(&key, &encode(&shader, source)) {
        Ok(()) => ShaderPublication::Stored,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "using translated shader without saving it");
            ShaderPublication::Unstored(format!("saving {}: {error}", path.display()))
        }
    };
    Ok((shader, publication))
}

const MAGIC: &[u8; 4] = b"VSH2";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists, after the build of the
/// translator that made the entry (`source`, length-prefixed).
fn encode(s: &HostShader, source: &str) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    word(&mut out, source.len() as u32);
    out.extend(source.as_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    // (Only when there are any: see the module's note.)
    if !s.loop_limits.is_empty() {
        word(&mut out, s.loop_limits.len() as u32);
        for &limit in &s.loop_limits {
            word(&mut out, limit);
        }
    }
    // (Only when not the default, after a 0 word: see the module's note.)
    let rq = &s.ray_queries;
    if *rq != RayQueries::default() {
        word(&mut out, 0);
        word(&mut out, rq.tlas_srvs.len() as u32);
        for &(tlas, table, dword) in &rq.tlas_srvs {
            for v in [u32::from(tlas), u32::from(table), dword] {
                word(&mut out, v);
            }
        }
        for pair in [rq.found, rq.lifted] {
            word(&mut out, u32::from(pair[0]) | (u32::from(pair[1]) << 16));
        }
        // (0: none; else the length and 1)
        match &rq.why {
            None => word(&mut out, 0),
            Some(why) => {
                word(&mut out, why.len() as u32 + 1);
                out.extend(why.as_bytes());
            }
        }
    }
    out
}

/// The shader and the build of the translator that made it.
fn decode(bytes: &[u8]) -> Option<(HostShader, Vec<u8>)> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        /// The next word, not taken.
        fn next_word(&self) -> Option<u32> {
            Some(u32::from_le_bytes(self.0.get(..4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let made_by = r.list()?;
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    // The diagnostics' loop limits, when there are any (a count, never 0).
    let mut loop_limits = Vec::new();
    if let Some(n) = r.next_word().filter(|&n| n != 0) {
        r.word()?;
        for _ in 0..n {
            loop_limits.push(r.word()?);
        }
    }
    // The ray queries, when not the default (after a 0 word).
    let mut ray_queries = RayQueries::default();
    if !r.0.is_empty() {
        if r.word()? != 0 {
            return None;
        }
        let n = r.word()? as usize;
        for _ in 0..n {
            let tlas = u8::try_from(r.word()?).ok()?;
            let table = u8::try_from(r.word()?).ok()?;
            ray_queries.tlas_srvs.push((tlas, table, r.word()?));
        }
        let pair = |w: u32| [w as u16, (w >> 16) as u16];
        ray_queries.found = pair(r.word()?);
        ray_queries.lifted = pair(r.word()?);
        ray_queries.why = match r.word()? {
            0 => None,
            n => Some(String::from_utf8(r.take(n as usize - 1)?.to_vec()).ok()?),
        };
        // (not one `encode` writes)
        if ray_queries == RayQueries::default() {
            return None;
        }
    }
    r.0.is_empty().then_some((
        HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        loop_limits,
        ray_queries,
        },
        made_by,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shader() -> HostShader {
        HostShader {
            stage: HwStage::Ps,
            dxil: b"DXBC and the rest".to_vec(),
            user_data: vec![UserData {
                index: 8,
                slot: 1,
                root: RootType::Table,
                dword: 0,
            }],
            samplers: vec![[0x400, 0xc0_0000, 0x18f0_0000, 0]],
            static_samplers: vec![StaticSampler::from_words([
                0x400,
                0xc0_0000,
                0x18f0_0000,
                0,
            ])],
            root_cbvs: vec![2],
            root_srvs: vec![0, 3],
            root_uavs: vec![1],
            root_indexed_views: vec![RootIndexedView {
                table_slot: 1,
                constant_slot: 2,
                constant_dword: 3,
                byte_offset: 32,
                shift: 5,
            }],
            loop_limits: Vec::new(),
            ray_queries: Default::default(),
        }
    }

    #[test]
    fn translations_come_back_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert_eq!(cached(&cache, &build, container, translate, false), Ok(shader()));
        assert_eq!(cached(&cache, &build, container, translate, false), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the second came from disk");

        // Another build translates again.
        assert_eq!(cached(&cache, &[8; 32], container, translate, false), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 2);

        // A damaged entry is a miss, translated and stored again.
        for e in walk(dir.path()) {
            std::fs::write(e, b"VSH2 broken").unwrap();
        }
        assert_eq!(cached(&cache, &build, container, translate, false), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);
        assert_eq!(cached(&cache, &build, container, translate, false), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);

        // Failures are not stored.
        let fail = |_: &[u8]| Err::<HostShader, _>("unsupported".to_owned());
        assert!(cached(&cache, &build, b"other", fail, false).is_err());
    }

    #[test]
    fn blocked_hash_directory_preserves_the_translation_and_reports_store_failure() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [1u8; 32];
        let container = b"synthetic container".as_slice();
        let input = [&build[..], container].concat();
        let path = cache.path_for(&CacheKey::from_parts("shader.dxil", 1, &input));
        std::fs::write(path.parent().unwrap(), b"blocked").unwrap();

        let (fresh, status) = cached_by(&cache, &build, "source", container, |_| Ok(shader()), true).unwrap();
        assert_eq!(fresh, shader());
        assert!(matches!(status, ShaderPublication::Unstored(_)));
        assert_eq!(cached(&cache, &build, container, |_| Ok(shader()), false), Ok(shader()));
        assert!(!path.is_file());
    }

    fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                files.extend(walk(&e.path()));
            } else {
                files.push(e.path());
            }
        }
        files
    }

    #[test]
    fn entries_round_trip_and_reject_damage() {
        let bytes = encode(&shader(), "made by");
        assert_eq!(decode(&bytes), Some((shader(), b"made by".to_vec())));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode(&[bytes.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(b"VSH0"), None);
        // Entries of the encoding before the translator's build was in them.
        let mut v1 = bytes.clone();
        v1[3] = b'1';
        assert_eq!(decode(&v1), None);
    }

    /// A translation that says its loops' limits (`VICTORY_LOOP_CUTS`) has
    /// them in a tail; one without is encoded as before.
    #[test]
    fn loop_limits_ride_in_a_tail_of_their_own() {
        let plain = encode(&shader(), "made by");
        let mut counted = shader();
        counted.loop_limits = vec![256, 4096];
        let bytes = encode(&counted, "made by");
        assert_eq!(&bytes[..plain.len()], plain.as_slice());
        assert_eq!(bytes.len(), plain.len() + 12);
        assert_eq!(decode(&bytes), Some((counted, b"made by".to_vec())));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        // An empty tail is not one this encoding writes.
        assert_eq!(decode(&[plain.as_slice(), &[0; 4]].concat()), None);
    }

    fn ray_queries() -> RayQueries {
        RayQueries {
            tlas_srvs: vec![(230, 1, 4), (231, 2, 0)],
            found: [3, 0xABCD],
            lifted: [2, 0xFFFF],
            why: Some("bvh32: a reason".to_owned()),
        }
    }

    /// A translation with hardware ray tracing's record (only under the key
    /// of `VICTORY_HW_RT=1`) has it in a tail after a 0 word, with or
    /// without loop limits before it; one without is encoded as before.
    #[test]
    fn ray_queries_ride_in_a_tail_after_a_0_word() {
        let plain = encode(&shader(), "made by");
        for limits in [Vec::new(), vec![256, 4096]] {
            let mut before = shader();
            before.loop_limits = limits.clone();
            let before = encode(&before, "made by");
            for why in [None, Some(String::new()), Some("bvh64: a reason".to_owned())] {
                let mut s = shader();
                s.loop_limits = limits.clone();
                s.ray_queries = RayQueries { why, ..ray_queries() };
                let bytes = encode(&s, "made by");
                assert_eq!(&bytes[..before.len()], before.as_slice(), "the entry as before, then the tail");
                assert_eq!(&bytes[before.len()..before.len() + 4], &[0; 4], "the marker");
                assert_eq!(decode(&bytes), Some((s, b"made by".to_vec())));
                assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
                assert_eq!(decode(&[bytes.as_slice(), &[0]].concat()), None);
            }
            // Only the lifted count: still a record.
            let mut s = shader();
            s.loop_limits = limits.clone();
            s.ray_queries.lifted = [0, 1];
            assert_eq!(decode(&encode(&s, "made by")), Some((s, b"made by".to_vec())));
        }
        // A default record is not one `encode` writes.
        let default = [plain.as_slice(), &[0; 4], &[0; 4], &[0; 4], &[0; 4], &[0; 4]].concat();
        assert_eq!(decode(&default), None);
        // A table slot past a byte is damage.
        let mut s = shader();
        s.ray_queries = ray_queries();
        let mut bytes = encode(&s, "made by");
        bytes[plain.len() + 8 + 1] = 1;
        assert_eq!(decode(&bytes), None);
    }

    /// An entry written before hardware ray tracing (with and without loop
    /// limits), byte by byte: it still decodes, with the default record, and
    /// is encoded again to the same bytes.
    #[test]
    fn entries_from_before_the_ray_queries_still_decode() {
        let words = |ws: &[u32]| ws.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
        let mut old = b"VSH2".to_vec();
        old.extend(words(&[3]));
        old.extend(b"old");
        // stage 7 (compute), 2 bytes of DXIL
        old.extend(words(&[7, 2]));
        old.extend(b"DX");
        // user data, samplers, static samplers, three root slot lists, indexed views
        old.extend(words(&[0, 0, 0, 0, 0, 0, 0]));
        let want = HostShader {
            stage: HwStage::Cs,
            dxil: b"DX".to_vec(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            loop_limits: Vec::new(),
            ray_queries: RayQueries::default(),
        };
        assert_eq!(decode(&old), Some((want.clone(), b"old".to_vec())));
        assert_eq!(encode(&want, "old"), old);
        let limited = [old.as_slice(), &words(&[1, 512])].concat();
        let want = HostShader { loop_limits: vec![512], ..want };
        assert_eq!(decode(&limited), Some((want.clone(), b"old".to_vec())));
        assert_eq!(encode(&want, "old"), limited);
    }

    /// With hardware ray tracing off, the part of the key set with the host
    /// is the bytes it was before (so every translation cached keeps its
    /// key); each switch that is on adds bytes of its own.
    #[test]
    fn the_key_is_as_before_with_hardware_ray_tracing_off() {
        let settings: [u32; 4] = [64, 1_000_000, 2, 0x1F];
        for (loop_cuts, cuts) in [(false, false), (false, true), (true, false), (true, true)] {
            // (as `build` hashed them before)
            let mut before = Vec::new();
            for value in settings {
                before.extend_from_slice(&value.to_le_bytes());
            }
            if loop_cuts {
                before.extend_from_slice(b"loop cuts counted in every compute program");
            } else if cuts {
                before.extend_from_slice(b"loop cuts counted");
            }
            let off = host_key(settings, loop_cuts, cuts, RtKey::default());
            assert_eq!(off, before, "loop_cuts={loop_cuts} cuts={cuts}");
            // `VICTORY_HW_RT_LIFT=0` alone is nothing: it acts only with `hw_rt`.
            let lift_0 = RtKey { no_lift: true, ..RtKey::default() };
            assert_eq!(host_key(settings, loop_cuts, cuts, lift_0), before);
            let on = [
                RtKey { hw_rt: true, miss: true, ..RtKey::default() },
                RtKey { hw_rt: true, no_lift: true, miss: true, ..RtKey::default() },
                RtKey { miss: true, ..RtKey::default() },
            ]
            .map(|rt| host_key(settings, loop_cuts, cuts, rt));
            for (k, key) in on.iter().enumerate() {
                assert!(key.starts_with(&before) && key.len() > before.len(), "{k}");
            }
            assert!(on[0] != on[1] && on[1] != on[2] && on[0] != on[2]);
        }
        // The hash of the fixed part and this one is the hash of the same
        // bytes given in pieces, as `build` gave them before.
        let mut pieces = blake3::Hasher::new();
        pieces.update(b"fixed");
        for value in settings {
            pieces.update(&value.to_le_bytes());
        }
        pieces.update(b"loop cuts counted");
        let mut whole = blake3::Hasher::new();
        whole.update(b"fixed");
        whole.update(&host_key(settings, false, true, RtKey::default()));
        assert_eq!(pieces.finalize(), whole.finalize());
        // Only `hwrt`'s manager turns inline ray tracing on, and only with
        // `VICTORY_HW_RT=1`: off in the tests.
        assert!(!victory_shader::emit::host_inline_rt());
        assert!(!victory_shader::emit::hw_rt());
    }

    /// Hardware ray tracing: beside the title's builder (the walk kept), the
    /// heap's structures and the list of programs each make translations of
    /// their own.
    #[test]
    fn each_hardware_ray_tracing_form_has_its_own_key() {
        let settings: [u32; 4] = [64, 1_000_000, 2, 0x1F];
        let keys = [
            RtKey { hw_rt: true, miss: true, ..RtKey::default() },
            RtKey { hw_rt: true, ..RtKey::default() },
            RtKey { hw_rt: true, heap: true, ..RtKey::default() },
            RtKey { hw_rt: true, programs: Some("CS_RaytraceVBuffer_"), ..RtKey::default() },
            RtKey { hw_rt: true, programs: Some("CS_RaytraceVBuffer_,CS_ScreenProbes_"), ..RtKey::default() },
            RtKey { hw_rt: true, proceed: 1024, ..RtKey::default() },
        ]
        .map(|rt| host_key(settings, false, false, rt));
        for a in 0..keys.len() {
            for b in a + 1..keys.len() {
                assert_ne!(keys[a], keys[b], "{a} {b}");
            }
        }
        // With `hw_rt` off, the others are nothing.
        let off = host_key(settings, false, false, RtKey::default());
        let rest = RtKey { heap: true, programs: Some("CS_RaytraceVBuffer_"), proceed: 1024, ..RtKey::default() };
        assert_eq!(host_key(settings, false, false, rest), off);
    }

    #[test]
    fn effective_settings_ignore_defaults_and_runtime_diagnostics() {
        let key = |setting, value: &str| emitter_switches(|name| (name == setting).then(|| value.into()));
        let default = emitter_switches(|_| None);
        for (name, value) in [("VICTORY_EARLY_DEPTH", "1"), ("VICTORY_F16_NEAREST", "0"),
            ("VICTORY_D3D12_ADAPTER", "1"), ("VICTORY_SHADER_CENSUS", "1")] {
            assert_eq!(key(name, value), default);
        }
        for name in ["VICTORY_EARLY_DEPTH", "VICTORY_SIZE_FROM_TABLE", "VICTORY_MESH_SPLIT"] {
            assert_ne!(key(name, "0"), default);
        }
        let no_lift = RtKey { hw_rt: true, no_lift: true, ..RtKey::default() };
        assert_eq!(host_key([0; 4], false, false, no_lift), host_key([0; 4], false, false,
            RtKey { programs: Some("example"), proceed: 5, heap: true, ..no_lift }));
    }

    #[cfg(windows)]
    #[test]
    fn refresh_returns_new_output_while_reader_blocks_replacement() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        cached_by(&cache, &[1; 32], "old", b"input", |_| Ok(shader()), true).unwrap();
        let file = walk(dir.path()).pop().unwrap();
        let reader = std::fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        let translate = |_: &[u8]| {
            let mut fresh = shader();
            fresh.dxil = b"fresh".to_vec();
            Ok(fresh)
        };
        let fresh = cached_by(&cache, &[1; 32], "new", b"input", translate, true).unwrap();
        assert_eq!(fresh.0.dxil, b"fresh");
        assert!(matches!(fresh.1, ShaderPublication::Unstored(_)));
        assert_eq!(decode(&std::fs::read(&file).unwrap()).unwrap().1, b"old");
        drop(reader);
        cached_by(&cache, &[1; 32], "new", b"input", translate, true).unwrap();
        assert_eq!(decode(&std::fs::read(&file).unwrap()).unwrap().1, b"new");
    }

    #[test]
    fn overlapping_refreshes_return_their_own_translation() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        cached_by(&cache, &[1; 32], "old", b"input", |_| Ok(shader()), true).unwrap();
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let cache = &cache;
            let ready = &ready;
            let jobs = ["one", "two"].map(|source| scope.spawn(move || {
                cached_by(cache, &[1; 32], source, b"input", |_| {
                    ready.wait();
                    let mut result = shader();
                    result.dxil = source.as_bytes().to_vec();
                    Ok(result)
                }, true)
            }));
            for (source, job) in ["one", "two"].into_iter().zip(jobs) {
                assert_eq!(job.join().unwrap().unwrap().0.dxil, source.as_bytes());
            }
        });
        let file = walk(dir.path()).pop().unwrap();
        let (result, stamp) = decode(&std::fs::read(file).unwrap()).unwrap();
        assert!(matches!(stamp.as_slice(), b"one" | b"two"));
        assert_eq!(result.dxil, stamp);
    }

    /// An entry an earlier build of the translator made, under the same
    /// version: served as it is; when refreshing translated again in its
    /// place, and a different result counted.
    #[test]
    fn entries_of_an_earlier_translator_are_served_or_refreshed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [9u8; 32];
        let container = b"a container of an earlier build".as_slice();
        let runs = AtomicU64::new(0);
        let old = || {
            let mut s = shader();
            s.dxil = b"the old translation".to_vec();
            s
        };
        let first = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(old())
        };
        assert_eq!(cached_by(&cache, &build, "build a", container, first, false), Ok((old(), ShaderPublication::Stored)));
        let now = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        let (stale, refreshed, changed) = stale_counts();
        // The next build, same version: the old translation, not translated.
        assert_eq!(cached_by(&cache, &build, "build b", container, now, false), Ok((old(), ShaderPublication::Hit)));
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        // Refreshing: translated again and kept.
        assert_eq!(cached_by(&cache, &build, "build b", container, now, true), Ok((shader(), ShaderPublication::Stored)));
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        // Now the entry is this build's: served when refreshing too.
        assert_eq!(cached_by(&cache, &build, "build b", container, now, true), Ok((shader(), ShaderPublication::Hit)));
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        // (Other tests count too; these at least.)
        let (s, r, c) = stale_counts();
        assert!(s >= stale + 2 && r > refreshed && c > changed, "{s} {r} {c}");
    }
}
