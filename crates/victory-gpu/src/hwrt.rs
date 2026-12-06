//! Hardware ray-tracing support (DXR 1.1: native BLAS/TLAS builds via
//! `ID3D12Device5` / `ID3D12GraphicsCommandList4` and SM 6.6 `RayQuery`
//! execution on the host GPU's RT cores).
//!
//! Gated behind `VICTORY_HW_RT=1`. When enabled and the host GPU supports
//! `D3D12_RAYTRACING_TIER_1_1`, VIctory intercepts `XboxBvhBuilder.dll` via
//! HLE, builds native host BLASes and TLASes keyed by console GPU VA, remaps
//! TLAS `D3D12_RAYTRACING_INSTANCE_DESC::AccelerationStructure` addresses on
//! the GPU with a tiny compute shader, and hands host TLAS GPU VAs to lifted
//! `RayQuery` trace shaders.
//!
//! Ported from Leslie-d-a/VIctory-NVIDIA-HWRT 61e389e0 + 5f55bca8 (hwrt branch
//! 7fdb87fa); original by dakisback2/VIctory-Nvidia-Linux ecc49d5b and 72f8316a
//! (GPL-3.0). Adapted to this tree: its descriptor views, residency books and
//! counters.
//!
//! Taken into ReVIctory (GPL-3.0-or-later) from the mandy fork as Callimann8
//! ported it there (3fdfbaa4, 9cedb84c, 3a38a050, 923a4e98), names changed
//! from `leonida` to `victory`. What differs here:
//! - Two ways to run. Replacing (`VICTORY_HW_RT=1` alone, mandy's): the
//!   title's builder DLL is ours (`victory-hle`'s `xboxbvh`), the structures
//!   exist only on the host, and a traversal loop left unlifted misses.
//!   Beside ([`beside`]: `VICTORY_HW_RT=1` with `VICTORY_BVH_BUILDER=1`): the
//!   title's builder runs as before and the host builds its structures from
//!   the same calls at the same place in the list (`victory-hle`'s
//!   `bvh_probe` wrappers call [`build_batched2`], [`copy_as`] and
//!   [`rehydrate_batched2`] after the DLL); lifted loops trace the host's,
//!   the others keep their software walk; nothing is written into title
//!   memory (postbuild answers stay the DLL's).
//! - Descriptor-heap views of host structures are not made: a loop that picks
//!   its structure from the heap is not lifted (`victory_shader`'s
//!   `host_heap_tlas`), so only root-table structures are bound
//!   (`crate::draw`, slots `SLOT_TLAS_BASE..=SLOT_TLAS_MAX`).
//! - Lines every five seconds ([`report_line`]): per frame, and the card's
//!   time of the host's structure work with `VICTORY_RT_STAMPS=1` in the
//!   diagnostics build (`crate::host::rtstamps`, kind `HostBuild`).
//!
//! What the card is given is made safe at each build (#3706, a device removal
//! after minutes with no command of the title's among those it stopped):
//! - indices are copied on the card and a triangle naming a vertex at or past
//!   `VertexCount` becomes `0,0,0` (`clamp_ib`), at every build and refit,
//!   whatever the CPU could read of the title's buffer, and a geometry that
//!   cannot be given keeps its place as an inactive one, so `GeometryIndex`
//!   stays the title's (idea from mrvdkpro/VIctory-NativeRT);
//! - positions that are not finite or farther than 1e10 become NaN, which DXR
//!   takes for an inactive triangle (`copy_vb`, and [`sane_position`] for the
//!   vertices decoded here) (idea from mrvdkpro/VIctory-NativeRT);
//! - every build has scratch and instance memory of its own, used again only
//!   once the list that used it has run its last time ([`LeasePool`]), and a
//!   TLAS keeps the BLASes it may name until it is built again or let go
//!   (idea from akimfomin/VIctory-NVIDIA-Lab issue #8 (TuxBox #455)).

// The `XboxBvhBuilder` entry points take the title's pointers as the DLL's do
// (`victory-hle`'s `xboxbvh` calls them from its exports), as `descriptor.rs`.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, s};

use crate::host::{HostList, host, retire, retire_resource};
use crate::object::{E_INVALIDARG, HRESULT, S_OK, This};

/// Structures and decoded inputs cut from blocks made ahead.
mod blocks;
use blocks::{Blocks, Placed};

/// Hardware ray tracing: `placed` kept until `list` is reset (after its last
/// execution): its range is not given to another meanwhile.
fn keep_placed(list: &HostList, placed: &Arc<Placed>) {
    list.hold(Box::new(placed.clone()));
}

/// The longest buffer made on a translating thread since the last report
/// line, microseconds ([`made_here`]).
static MADE_LONGEST: AtomicU64 = AtomicU64::new(0);

/// A buffer (a block, one of its own, a lease) made on the thread that
/// prepares the builds, in `took`: counted in [`CPU`] 1 and 2 and
/// [`MADE_LONGEST`].
fn made_here(took: std::time::Duration) {
    let us = took.as_micros() as u64;
    CPU[1].fetch_add(us, Ordering::Relaxed);
    CPU[2].fetch_add(1, Ordering::Relaxed);
    MADE_LONGEST.fetch_max(us, Ordering::Relaxed);
}

/// The bytes of a block of structures and of one of decoded inputs.
const STRUCTURE_BLOCK: u64 = 64 << 20;
const INPUT_BLOCK: u64 = 32 << 20;

/// `VICTORY_HW_RT=1` (off by default; a trial): hardware ray tracing asked
/// for. Whether it runs is [`active`]: only on a card with DXR 1.1; on any
/// other the title keeps its own `XboxBvhBuilder.dll` and the translator its
/// software walk (`victory_shader::emit::hw_rt` is told the card's support
/// when the host is made). With `VICTORY_BVH_BUILDER=1` too it runs
/// [`beside`] the title's builder (mandy turned the builder off then).
pub fn requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT").is_some_and(|v| v == "1"))
}

/// Hardware ray tracing beside the title's own structure builder
/// (`VICTORY_HW_RT=1` and `VICTORY_BVH_BUILDER=1`): the DLL stays the
/// title's, the host builds its structures from the same calls
/// (`victory-hle`'s `bvh_probe`), loops not lifted keep their software walk
/// (`victory_shader::emit::hw_rt_beside`), and nothing of ours is written
/// into title memory. Both worlds alive: the same dispatch can be compared
/// lifted and not (`VICTORY_HW_RT_PROGRAMS`).
pub fn beside() -> bool {
    requested() && victory_shader::emit::hw_rt_beside()
}

/// Whether the title's `XboxBvhBuilder.dll` is replaced by ours
/// (`victory-hle`'s `xboxbvh`): hardware ray tracing asked for, not
/// [`beside`]. Asked at registry time, before the host is made: on a card
/// without DXR 1.1 the exports then do nothing (the title's rays miss).
pub fn replaces_builder() -> bool {
    requested() && !beside()
}

/// Says once what the switches beside `VICTORY_HW_RT=1` come to, when it runs.
fn note_switches() {
    let lift = victory_shader::emit::hw_rt_lift();
    let programs = victory_shader::emit::hw_rt_programs();
    tracing::info!(
        mode = if beside() { "beside the title's builder (VICTORY_BVH_BUILDER=1)" } else { "in place of the title's builder" },
        lift,
        programs = programs.unwrap_or("all"),
        refit = blas_refit_enabled(),
        blas_mb = match blas_mb_switch() {
            None => "10% of the card".to_string(),
            Some(BlasMb::Fixed(b)) => (b >> 20).to_string(),
            Some(BlasMb::Room) => format!(
                "room: what the card leaves under {BLAS_ROOM_LINE}% of its budget, at least 10% of the card, at most {} MB",
                BLAS_ROOM_MOST >> 20
            ),
        },
        blas_keep_frames = blas_keep_frames(),
        rebuild_check = rebuild_check(),
        scratch_tight_mb = lease_spare_tight() >> 20,
        proceed_limit = victory_shader::emit::hw_rt_proceed_limit(),
        check = check_mode(),
        wave = wave_most(),
        time_box_ms = prep_box_us() as f64 / 1000.0,
        transforms = if tx_live() { "read live by the card (VICTORY_HW_RT_TX_LIVE=1)" } else { "taken at the title's call" },
        "hardware RT (VICTORY_HW_RT=1): on"
    );
    if tx_live() {
        tracing::warn!(
            "VICTORY_HW_RT_TX_LIVE=1 (diagnostic): geometry transforms read by the card from the title memory copy as \
             the build runs, not taken and checked at the title's call"
        );
    }
    if check_mode() {
        tracing::warn!(
            "VICTORY_HW_RT_CHECK=1 (diagnostic): every BLAS build checked on the CPU and run alone between barriers, \
             evicted structures masked at submission; slower"
        );
    }
    if beside() {
        if !lift {
            tracing::info!(
                "hardware RT beside, VICTORY_HW_RT_LIFT=0: host structures built beside the title's and traced by nobody; every program keeps its software walk"
            );
        }
        return;
    }
    if std::env::var_os("VICTORY_BVH_MISS").is_some_and(|v| v != "1") {
        tracing::warn!(
            "VICTORY_BVH_MISS=0 overridden: with VICTORY_HW_RT=1 the console structures are never written, so loops left on the software walk miss every node"
        );
    }
    if !lift {
        tracing::warn!(
            "VICTORY_HW_RT_LIFT=0 (diagnostic): structures built as usual, no traversal loop lifted, every ray misses"
        );
    } else if programs.is_some() {
        tracing::warn!(
            "VICTORY_HW_RT_PROGRAMS without VICTORY_BVH_BUILDER=1: the programs not named miss every ray (no console structure is built)"
        );
    }
}

/// Whether per-frame dynamic BLAS `PERFORM_UPDATE` refits are enabled
/// (on by default when `VICTORY_HW_RT=1`; set `VICTORY_HW_RT_REFIT=0` to
/// force full BLAS rebuilds).
fn blas_refit_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_REFIT").is_none_or(|v| v != "0"))
}

/// Queries the host D3D12 device's DXR raytracing tier.
pub(crate) fn raytracing_tier(device: &ID3D12Device) -> D3D12_RAYTRACING_TIER {
    let mut opts5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: plain CheckFeatureSupport query for OPTIONS5.
    let ok = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut opts5).cast(),
            size_of_val(&opts5) as u32,
        )
    }
    .is_ok();
    if ok {
        opts5.RaytracingTier
    } else {
        D3D12_RAYTRACING_TIER_NOT_SUPPORTED
    }
}

/// The highest shader model the host device takes.
fn shader_model(device: &ID3D12Device) -> D3D_SHADER_MODEL {
    let mut sm = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL_6_6 };
    // SAFETY: plain CheckFeatureSupport query; the device lowers the model asked for to its own.
    let ok = unsafe {
        device.CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, (&raw mut sm).cast(), size_of_val(&sm) as u32)
    }
    .is_ok();
    if ok { sm.HighestShaderModel } else { D3D_SHADER_MODEL(0) }
}

/// Whether the host GPU can run the hardware path: DXR tier 1.1 (`RayQuery`),
/// `ID3D12Device5`, and shader model 6.6 (the translator's programs). The
/// command lists are `ID3D12GraphicsCommandList4` where it is used; a list
/// without it records no structure work (`execute_op`). Whether the path runs
/// is [`active`], which also needs the manager made.
pub(crate) fn supported(device: &ID3D12Device) -> bool {
    raytracing_tier(device).0 >= D3D12_RAYTRACING_TIER_1_1.0
        && device.cast::<ID3D12Device5>().is_ok()
        && shader_model(device).0 >= D3D_SHADER_MODEL_6_6.0
}

/// Whether hardware ray tracing runs: asked for ([`requested`]), and the host
/// GPU has DXR 1.1 (the host is made here if it was not yet).
pub fn active() -> bool {
    requested() && manager().is_some()
}

// ---------------------------------------------------------------------------
// Xbox GDK / D3D12 DXR ABI structs (verified against XboxBvhBuilder.dll)
// ---------------------------------------------------------------------------

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBuildInputs {
    /// 0 = TOP_LEVEL, 1 = BOTTOM_LEVEL.
    pub kind: u32,
    pub flags: u32,
    pub num_descs: u32,
    /// 0 = ARRAY, 1 = ARRAY_OF_POINTERS.
    pub descs_layout: u32,
    /// `InstanceDescs` (GPU VA) for TLAS, or `pGeometryDescs` / `ppGeometryDescs` for BLAS.
    pub descs: u64,
}
const _: () = assert!(size_of::<XboxBuildInputs>() == 0x18);

/// `D3D12_RAYTRACING_GEOMETRY_DESC` (56 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxGeometryDesc {
    /// 0 = TRIANGLES, 1 = PROCEDURAL_PRIMITIVE_AABBS.
    pub kind: u32,
    pub flags: u32,
    /// Triangles or AABBs payload (48 bytes).
    pub data: [u64; 6],
}
const _: () = assert!(size_of::<XboxGeometryDesc>() == 0x38);

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBuildDesc {
    pub dest_va: u64,
    pub inputs: XboxBuildInputs,
    pub source_va: u64,
    pub scratch_va: u64,
}
const _: () = assert!(size_of::<XboxBuildDesc>() == 0x30);

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxPostbuildDesc {
    pub dest_buffer: u64,
    pub info_type: u32,
    pub _pad: u32,
}
const _: () = assert!(size_of::<XboxPostbuildDesc>() == 0x10);

/// `D3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2` (80 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBatchedBuildDesc2 {
    pub desc: XboxBuildDesc,
    pub num_postbuild_info_descs: u32,
    pub _pad: u32,
    pub postbuild_info_descs: *const XboxPostbuildDesc,
    pub stream_desc: [u64; 2],
}
const _: () = assert!(size_of::<XboxBatchedBuildDesc2>() == 0x50);

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XboxPrebuildInfo {
    pub result_data_max_size: u64,
    pub scratch_data_size: u64,
    pub update_scratch_data_size: u64,
}
const _: () = assert!(size_of::<XboxPrebuildInfo>() == 0x18);

// ---------------------------------------------------------------------------
// Owned recording ops (safe across `VICTORY_THIN=1` worker threads)
// ---------------------------------------------------------------------------

/// Hardware ray tracing: a geometry's 3x4 transform as taken at the title's
/// call ([`take_transform`]). The title keeps those 48 bytes only until its
/// own submission has run (they lie in memory it hands out again, it seems:
/// three structures' transforms in one 4.7 KB stretch, 2026-12-03); a build
/// that waits, and a recipe built again after an eviction, read them later.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TitleTx {
    /// No transform (its address 0).
    None,
    /// `VICTORY_HW_RT_TX_LIVE=1`: the old way, the card reads the title
    /// memory copy at the address when the build runs.
    Live,
    /// The 12 values read and checked at the call, handed to the build
    /// through the stage.
    Taken([u32; 12]),
    /// Read at the call and not sane, or not readable: the geometry is
    /// given inactive.
    Bad(TxBad),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxBad {
    NotReadable,
    NotFinite,
    PastBound,
}

/// The most a value of a transform's 3x3 part may be, and of its
/// translation (the reviewer's bounds, `hwrt-hang2.md`). Vertices are kept
/// within 1e10 ([`too_far`]): a vertex so transformed stays within some
/// 3e16, far from the 3.4e38 of a float, so the builder's boxes stay
/// finite. And a scale past a million or a place past ten thousand
/// kilometres is no model of a world some tens of kilometres wide: bytes
/// that are not a transform (memory handed out again) fail it, since a
/// random word's exponent puts it past 1e6 about four times in ten, and
/// each of the 12 is tested.
const TX_MOST_LINEAR: f32 = 1e6;
const TX_MOST_TRANSLATION: f32 = 1e7;

/// Transforms since the start: 0 taken at the title's call, 1 not readable
/// there, 2 not finite, 3 past [`TX_MOST_LINEAR`] or [`TX_MOST_TRANSLATION`],
/// 4 handed to a build, 5 of those whose bytes in title memory differed
/// from what was taken (the title had written them again), 6 of those not
/// readable any more.
static TX: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// `VICTORY_HW_RT_TX_LIVE=1` (off by default; for an A/B run): a geometry's
/// transform read by the card from the title memory copy at its address as
/// the build runs, as before 2026-12-03, not taken at the title's call.
fn tx_live() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_TX_LIVE").is_some_and(|v| v == "1"))
}

/// Whether the 12 words of a 3x4 transform (rows of x, y, z, translation)
/// are sane: `None`, else why not.
fn tx_problem(words: &[u32; 12]) -> Option<TxBad> {
    let v = words.map(f32::from_bits);
    if v.iter().any(|x| !x.is_finite()) {
        return Some(TxBad::NotFinite);
    }
    let past = v.iter().enumerate().any(|(i, x)| {
        let most = if i % 4 == 3 { TX_MOST_TRANSLATION } else { TX_MOST_LINEAR };
        x.abs() > most
    });
    past.then_some(TxBad::PastBound)
}

/// The transform at title address `at` as the title's call gives it
/// ([`TitleTx`]); counted in [`TX`].
fn take_transform(at: u64) -> TitleTx {
    if at == 0 {
        return TitleTx::None;
    }
    if tx_live() {
        return TitleTx::Live;
    }
    TX[0].fetch_add(1, Ordering::Relaxed);
    let Some(bytes) = read_title(at, 48) else {
        TX[1].fetch_add(1, Ordering::Relaxed);
        return TitleTx::Bad(TxBad::NotReadable);
    };
    let words: [u32; 12] = std::array::from_fn(|i| word(&bytes, i * 4));
    match tx_problem(&words) {
        None => TitleTx::Taken(words),
        Some(why) => {
            let n = TX[if why == TxBad::NotFinite { 2 } else { 3 }].fetch_add(1, Ordering::Relaxed);
            if n < 8 {
                tracing::warn!(
                    "hardware RT: a geometry's transform at {at:#x} {} at the title's call, the geometry given inactive: {:?}",
                    if why == TxBad::NotFinite { "not finite" } else { "past the bound" },
                    words.map(f32::from_bits)
                );
            }
            TitleTx::Bad(why)
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum OwnedGeometry {
    Triangles {
        flags: u32,
        transform3x4: u64,
        /// What was at `transform3x4` at the title's call.
        tx: TitleTx,
        index_format: u32,
        vertex_format: u32,
        index_count: u32,
        vertex_count: u32,
        index_buffer: u64,
        vertex_buffer: u64,
        vertex_stride: u64,
    },
    Aabbs {
        flags: u32,
        count: u64,
        start_address: u64,
        stride: u64,
    },
}

#[derive(Clone)]
pub(crate) struct OwnedBuild {
    pub dest_va: u64,
    pub source_va: u64,
    pub is_tlas: bool,
    pub is_rehydrate: bool,
    pub flags: u32,
    pub num_descs: u32,
    pub instance_descs_va: u64,
    pub geometries: Vec<OwnedGeometry>,
    pub postbuild: Vec<(u64, u32)>,
    /// Hardware ray tracing, `VICTORY_HW_RT_REBUILD_CHECK`: what the title
    /// memory its inputs were read from held when this request was last
    /// prepared ([`InputMark`]); `None` until then. Kept with the request
    /// as a recipe ([`BlasLru`]): a rebuild after an eviction is given only
    /// while every mark holds ([`rebuild_verdict`]).
    pub marks: Option<Arc<[InputMark]>>,
}

pub(crate) enum HwRtOp {
    Build(Vec<OwnedBuild>),
    Copy { dest: u64, src: u64, mode: u32 },
}

/// Converts a slice of `XboxGeometryDesc` (array or array-of-pointers) into
/// owned geometry descriptions.
///
/// # Safety
/// `inputs` must point to valid geometry descriptors for `inputs.num_descs`.
unsafe fn read_geometries(inputs: &XboxBuildInputs) -> Vec<OwnedGeometry> {
    if inputs.kind != 1 || inputs.num_descs == 0 || inputs.descs == 0 {
        return Vec::new();
    }
    let n = inputs.num_descs as usize;
    let mut out = Vec::with_capacity(n);
    // A null pointer keeps its place (`GeometryIndex`): it becomes an
    // inactive geometry of the kind of the others, given at the end.
    let mut nulls = Vec::new();
    for i in 0..n {
        let g = if inputs.descs_layout == 1 {
            // SAFETY: ARRAY_OF_POINTERS layout.
            let ptr = unsafe { *(inputs.descs as *const *const XboxGeometryDesc).add(i) };
            if ptr.is_null() {
                nulls.push(out.len());
                out.push(OwnedGeometry::Triangles {
                    flags: 0,
                    transform3x4: 0,
                    tx: TitleTx::None,
                    index_format: 0,
                    vertex_format: 0,
                    index_count: 0,
                    vertex_count: 0,
                    index_buffer: 0,
                    vertex_buffer: 0,
                    vertex_stride: 0,
                });
                continue;
            }
            // SAFETY: non-null geometry descriptor pointer.
            unsafe { ptr.read_unaligned() }
        } else {
            // SAFETY: contiguous ARRAY layout.
            unsafe { (inputs.descs as *const XboxGeometryDesc).add(i).read_unaligned() }
        };
        if g.kind == 0 {
            let transform3x4 = g.data[0];
            let index_format = g.data[1] as u32;
            let vertex_format = (g.data[1] >> 32) as u32;
            let index_count = g.data[2] as u32;
            let vertex_count = (g.data[2] >> 32) as u32;
            let index_buffer = g.data[3];
            let vertex_buffer = g.data[4];
            let vertex_stride = g.data[5];
            out.push(OwnedGeometry::Triangles {
                flags: g.flags & 0x3,
                transform3x4,
                // (Hardware ray tracing: the 48 bytes as the call has them.)
                tx: take_transform(transform3x4),
                index_format,
                vertex_format,
                index_count,
                vertex_count,
                index_buffer,
                vertex_buffer,
                vertex_stride,
            });
        } else {
            out.push(OwnedGeometry::Aabbs {
                flags: g.flags & 0x3,
                count: g.data[0],
                start_address: g.data[1],
                stride: g.data[2],
            });
        }
    }
    if out.iter().any(|g| matches!(g, OwnedGeometry::Aabbs { .. })) {
        for i in nulls {
            out[i] = OwnedGeometry::Aabbs { flags: 0, count: 0, start_address: 0, stride: 0 };
        }
    }
    out
}

/// Masks console build flags to PC-valid `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS`.
fn pc_build_flags(flags: u32, want_compaction: bool) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS {
    // PC bits: ALLOW_UPDATE(0x1) | ALLOW_COMPACTION(0x2) | PREFER_FAST_TRACE(0x4)
    //        | PREFER_FAST_BUILD(0x8) | MINIMIZE_MEMORY(0x10) | PERFORM_UPDATE(0x20)
    let mut f = flags & 0x3F;
    if want_compaction {
        f |= D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0 as u32;
    }
    // D3D12 forbids both PREFER_FAST_TRACE and PREFER_FAST_BUILD together.
    if (f & 0x4) != 0 && (f & 0x8) != 0 {
        f &= !0x8;
    }
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(f as i32)
}

/// The title builder's own geometry formats (worked out from
/// `XboxBvhBuilder.dll::LoadTriangles`):
/// - `IndexFormat == 53` (`DXGI_FORMAT_R16_TYPELESS`): meshlet-compressed index buffer.
/// - `VertexFormat == 16` (`DXGI_FORMAT_R32G32_FLOAT`): 24-24-16 quantized 3D
///   positions (8 bytes/vertex) with a 32-byte `(bias.xyz, swizzle, scale.xyz)`
///   header at `VertexBuffer.StartAddress - 0x20`.
const TITLE_MESHLET_IFMT: u32 = 53;
const TITLE_QUANT24_VFMT: u32 = 16;

fn pc_vertex_format(console_fmt: u32) -> DXGI_FORMAT {
    match crate::resource::pc_format(console_fmt) {
        // D3D12 DXR forbids 4-component float32 and typeless vertex formats;
        // XYZ layout is identical to R32G32B32_FLOAT (and XY to R32G32_FLOAT)
        // with the original stride. the title's quant24 (16) is decoded to float3.
        1 | 2 | 5 | TITLE_QUANT24_VFMT => DXGI_FORMAT_R32G32B32_FLOAT,
        15 => DXGI_FORMAT_R32G32_FLOAT,
        f => DXGI_FORMAT(f as i32),
    }
}

/// Returns the required byte alignment for a DXR 1.1 supported `VertexFormat`,
/// or `None` if `fmt` is not a valid DXR triangle vertex format.
fn dxr_vertex_align(fmt: DXGI_FORMAT) -> Option<u64> {
    match fmt {
        DXGI_FORMAT_R32G32B32_FLOAT
        | DXGI_FORMAT_R32G32_FLOAT
        | DXGI_FORMAT_R10G10B10A2_UNORM => Some(4),
        DXGI_FORMAT_R16G16B16A16_FLOAT
        | DXGI_FORMAT_R16G16_FLOAT
        | DXGI_FORMAT_R16G16B16A16_SNORM
        | DXGI_FORMAT_R16G16_SNORM
        | DXGI_FORMAT_R16G16B16A16_UNORM
        | DXGI_FORMAT_R16G16_UNORM => Some(2),
        DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R8G8_UNORM
        | DXGI_FORMAT_R8G8B8A8_SNORM
        | DXGI_FORMAT_R8G8_SNORM => Some(1),
        _ => None,
    }
}

fn pc_index_format(console_fmt: u32) -> DXGI_FORMAT {
    match crate::resource::pc_format(console_fmt) {
        0 => DXGI_FORMAT_UNKNOWN,
        39 | 42 => DXGI_FORMAT_R32_UINT,
        TITLE_MESHLET_IFMT | 57 => DXGI_FORMAT_R16_UINT,
        other => DXGI_FORMAT(other as i32),
    }
}

fn format_bytes(fmt: DXGI_FORMAT) -> u64 {
    crate::resource::element(fmt.0 as u32).map_or(12, |(b, _)| b)
}

/// The most title memory one read of a geometry's input asks for (a meshlet
/// index buffer's headers and triangles, a vertex buffer): past it the input
/// is taken as malformed.
const MOST_TITLE_READ: u64 = 64 << 20;

/// `len` bytes of title memory at `addr`, read the way the runtime's own
/// copies read it (`crate::host::read_into`): pages the runtime shows
/// through its table (`VICTORY_SOFT_PAGES`, `VICTORY_SOFT_TITLE_MAPS`) are
/// read from there, the others with a copy that fails, rather than faults,
/// on a page that is not there. Never the bytes of a placeholder or a page
/// that is gone: `None` if any byte of the range is not there (after a
/// mapping change under way, once more when it is over).
///
/// (mandy asked `VirtualQuery` instead, which sees the runtime's views as
/// placeholders until something touches them: nearly every quant24 vertex
/// buffer and meshlet index buffer of the title read as not there, run 1 of
/// 2026-12-03: 843,310 geometries given inactive against 108,973.)
fn read_title(addr: u64, len: u64) -> Option<Vec<u8>> {
    if addr == 0 || len == 0 || len > MOST_TITLE_READ {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let since = crate::watch::changes();
    if crate::host::read_into(addr as *const u8, &mut buf) {
        return Some(buf);
    }
    crate::watch::again_after_change(since, || crate::host::read_into(addr as *const u8, &mut buf)).then_some(buf)
}

/// The `u32` at byte `at` of `bytes` (little-endian; `at + 4` within).
#[inline]
fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Why a geometry of the title's was given inactive in its place (counted
/// per reason, `hardware RT inputs` line; the first few of each logged).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inactive {
    /// A byte of an input the CPU must read (a quant24 vertex buffer, a
    /// meshlet index buffer, a transform) is not there.
    NotReadable = 0,
    /// An input's contents or format the builds cannot take (an unknown
    /// vertex or index format, a meshlet buffer whose counts do not hold,
    /// a quantisation header not finite).
    BadFormat = 1,
    /// No host copy (shadow) of a buffer the card must read.
    NoHostCopy = 2,
    /// A host copy's address or the stride not aligned as DXR asks.
    Alignment = 3,
    /// No vertices, fewer than 3 indices, or no buffer (a null geometry
    /// keeps its place).
    ZeroCounts = 4,
    /// More triangles or vertices than one sanitising copy takes.
    TooLarge = 5,
    /// No memory for the sanitised copy or the decoded buffer.
    NoMemory = 6,
    /// Hardware ray tracing: the transform at the title's call not finite
    /// or past its bound ([`take_transform`]).
    Transform = 7,
}

impl Inactive {
    const ALL: [Inactive; 8] = [
        Inactive::NotReadable,
        Inactive::BadFormat,
        Inactive::NoHostCopy,
        Inactive::Alignment,
        Inactive::ZeroCounts,
        Inactive::TooLarge,
        Inactive::NoMemory,
        Inactive::Transform,
    ];

    fn name(self) -> &'static str {
        match self {
            Inactive::NotReadable => "not readable",
            Inactive::BadFormat => "bad format",
            Inactive::NoHostCopy => "no host copy",
            Inactive::Alignment => "alignment",
            Inactive::ZeroCounts => "zero counts",
            Inactive::TooLarge => "too large",
            Inactive::NoMemory => "no memory",
            Inactive::Transform => "transform not sane",
        }
    }
}

/// Geometries given inactive since the start, per [`Inactive`] reason.
static INACTIVE: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Counts a geometry given inactive for `why`; the first 8 of each reason
/// are logged with `what` (where and how big).
fn note_inactive(why: Inactive, what: impl FnOnce() -> String) {
    let n = INACTIVE[why as usize].fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        tracing::warn!("hwrt: geometry given inactive ({}): {}", why.name(), what());
    }
}

/// A geometry of build `b`, for the log: where it goes and what it is.
fn geometry_line(b: &OwnedBuild, g: &OwnedGeometry) -> String {
    let head = format!("rehydrate={} dest={:#x}", b.is_rehydrate, b.dest_va);
    match *g {
        OwnedGeometry::Triangles {
            index_format,
            vertex_format,
            index_count,
            vertex_count,
            index_buffer,
            vertex_buffer,
            vertex_stride,
            transform3x4,
            ..
        } => format!(
            "{head} triangles vb={vertex_buffer:#x} vertex_format={vertex_format} vertex_count={vertex_count} \
             stride={:#x} ib={index_buffer:#x} index_format={index_format} index_count={index_count} \
             transform={transform3x4:#x}",
            vertex_stride
        ),
        OwnedGeometry::Aabbs { count, start_address, stride, .. } => {
            format!("{head} boxes at={start_address:#x} count={count} stride={stride}")
        }
    }
}

/// `INACTIVE` as the line says it: `reason count, ...`.
fn inactive_counts() -> String {
    Inactive::ALL
        .iter()
        .map(|&w| format!("{} {}", w.name(), INACTIVE[w as usize].load(Ordering::Relaxed)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[inline]
fn align_stage(stage: &mut Vec<u8>) -> u64 {
    let rem = stage.len() & 15;
    if rem != 0 {
        stage.resize(stage.len() + (16 - rem), 0);
    }
    stage.len() as u64
}

/// What a decoded input was decoded from, to tell later whether the title
/// changed it: two small ranges of its bytes (its start, with any header,
/// and its end) and their hash. A cached decode is served only while they
/// hold the same bytes ([`Print::holds`]); a change in the middle alone is
/// not seen (the title's inputs are written whole: streamed in, or written
/// again every frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Print {
    ranges: [(u64, u64); 2],
    hash: u64,
}

/// FNV-1a over `parts`, one after the other.
fn print_hash(parts: &[&[u8]]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for part in parts {
        for &b in *part {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

impl Print {
    /// The print of `[start, start + head)` and `[end - tail, end)`, from
    /// the bytes read already (`head_bytes`, `tail_bytes`).
    fn of(start: u64, head_bytes: &[u8], end: u64, tail_bytes: &[u8]) -> Print {
        let tail = tail_bytes.len() as u64;
        Print {
            ranges: [(start, head_bytes.len() as u64), (end - tail, tail)],
            hash: print_hash(&[head_bytes, tail_bytes]),
        }
    }

    /// Whether the title's memory still holds the bytes printed: `Some(true)`
    /// if so, `Some(false)` if they changed, `None` if they are not there.
    fn holds(&self) -> Option<bool> {
        let [(a, an), (b, bn)] = self.ranges;
        let head = read_title(a, an)?;
        let tail = if bn > 0 { read_title(b, bn)? } else { Vec::new() };
        Some(print_hash(&[&head, &tail]) == self.hash)
    }
}

/// `VICTORY_HW_RT_REBUILD_CHECK` (on by default; `0`: as before): a BLAS
/// evicted and named again is built again from the title's old request
/// ([`BlasLru`]) only while the title memory its inputs were read from at
/// that request's last preparation is as it was ([`InputMark`]). Otherwise
/// the rebuild is refused and its instances stay masked (a hole, not
/// triangles of whatever the title put there since: city drive 2026-12-04,
/// the only bursts of unreadable or changed inputs were the two bursts of
/// rebuilds after eviction, `city-drive-1204.md`).
fn rebuild_check() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_REBUILD_CHECK").is_none_or(|v| v != "0"))
}

/// `VICTORY_TLAS_REUSE_AUDIT=1` (off by default; a measurement only, nothing
/// is built otherwise): at each TLAS build, whether it is made of what the
/// last build of the same TLAS was made of: the same instance count and
/// flags, the same bytes of the title's instances, and the same BLAS map
/// ([`HwRtManager::as_map_version`] when the build is recorded; the table
/// itself is filled at submission). Such a build could keep the structure
/// built before instead of the remap and the build (roadmap S2, "TLAS
/// reuse"). Instances in memory shaders are declared to write are counted
/// apart: their bytes on the CPU are not what the card reads. A line every
/// five seconds with the hardware RT lines.
fn tlas_reuse_audit() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_TLAS_REUSE_AUDIT"))
}

/// What a TLAS build is made of ([`tlas_reuse_audit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TlasMade {
    count: u32,
    flags: i32,
    /// A hash of the instances' bytes in title memory.
    instances: u64,
    /// The BLAS map's version.
    map: u64,
}

/// How a TLAS build compares with the last of the same TLAS: (the same
/// instances, count and flags; and the same BLAS map besides).
fn tlas_same(last: Option<TlasMade>, now: TlasMade) -> (bool, bool) {
    let Some(last) = last else {
        return (false, false);
    };
    let instances = last.count == now.count && last.flags == now.flags && last.instances == now.instances;
    (instances, instances && last.map == now.map)
}

/// A hash of `bytes`, eight at a time (the instances: 64 bytes each).
fn words_hash(bytes: &[u8]) -> u64 {
    let mut h = bytes.len() as u64;
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        let w = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        h = (h.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    for &b in chunks.remainder() {
        h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    h
}

/// Per TLAS (the title's address), its last build ([`tlas_reuse_audit`]).
static TLAS_LAST: Mutex<Option<std::collections::HashMap<u64, TlasMade>>> = Mutex::new(None);

/// Since the last line ([`tlas_reuse_audit`]): TLAS builds looked at; of them
/// the same instances as the last build of the same TLAS; the same and the
/// same BLAS map (could keep the last structure); instances in memory
/// shaders are declared to write; instances not readable; their instances.
static TLAS_AUDIT: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// [`tlas_reuse_audit`]: the build of the TLAS at `dest` from `count`
/// instances at `at` (`written`: memory shaders are declared to write).
fn tlas_audit(dest: u64, at: u64, count: u32, flags: i32, map: u64, written: bool) {
    TLAS_AUDIT[0].fetch_add(1, Ordering::Relaxed);
    TLAS_AUDIT[5].fetch_add(u64::from(count), Ordering::Relaxed);
    if written {
        TLAS_AUDIT[3].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let Some(bytes) = read_title(at, u64::from(count) * 64) else {
        TLAS_AUDIT[4].fetch_add(1, Ordering::Relaxed);
        return;
    };
    let now = TlasMade { count, flags, instances: words_hash(&bytes), map };
    let last = TLAS_LAST.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(dest, now);
    let (instances, all) = tlas_same(last, now);
    if instances {
        TLAS_AUDIT[1].fetch_add(1, Ordering::Relaxed);
    }
    if all {
        TLAS_AUDIT[2].fetch_add(1, Ordering::Relaxed);
    }
}

/// The audit's line over `frames` frames ([`tlas_reuse_audit`]).
fn tlas_audit_line(frames: f64) {
    if !tlas_reuse_audit() {
        return;
    }
    let [built, same, all, written, unread, instances] = TLAS_AUDIT.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let per = |n: u64| n as f64 / frames.max(1.0);
    tracing::info!(
        "hardware RT TLAS reuse audit (VICTORY_TLAS_REUSE_AUDIT=1) per frame: {:.2} TLAS builds of {:.0} instances; the same \
         instances, count and flags as the last build of the same TLAS {:.2}, and the same BLAS map too {:.2} (could keep \
         the last structure); instances in memory shaders write {:.2}, not readable {:.2}",
        per(built),
        per(instances),
        per(same),
        per(all),
        per(written),
        per(unread),
    );
}

/// The bytes of each end of an input an [`InputMark`] holds.
const MARK_BYTES: u64 = 64;

/// What title memory held of one input of a BLAS build (a vertex or index
/// buffer, its quantisation header, boxes) when the build was prepared: two
/// small ranges (its start and its end) and their hash, as [`Print`]; or
/// that they were not there then (`hash` `None`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputMark {
    ranges: [(u64, u64); 2],
    hash: Option<u64>,
}

impl InputMark {
    /// The mark of a decode's print (what the decode read).
    fn of_print(p: Print) -> Self {
        InputMark { ranges: p.ranges, hash: Some(p.hash) }
    }

    /// The mark of title memory `[start, start + len)`: its first and last
    /// [`MARK_BYTES`] (all of it when shorter), read now.
    fn of_range(start: u64, len: u64) -> Self {
        let head = len.min(MARK_BYTES);
        let tail = len.saturating_sub(head).min(MARK_BYTES);
        let ranges = [(start, head), (start.saturating_add(len).saturating_sub(tail), tail)];
        InputMark { ranges, hash: mark_hash(ranges) }
    }

    /// Whether title memory is as marked: the same bytes, or still not
    /// there where they were not.
    fn holds(&self) -> bool {
        mark_hash(self.ranges) == self.hash
    }
}

/// The hash of title memory at `ranges` (as [`Print`]'s), `None` if a byte
/// of them is not there (or the first is empty).
fn mark_hash(ranges: [(u64, u64); 2]) -> Option<u64> {
    let [(a, an), (b, bn)] = ranges;
    let head = read_title(a, an)?;
    let tail = if bn > 0 { read_title(b, bn)? } else { Vec::new() };
    Some(print_hash(&[&head, &tail]))
}

/// What becomes of a rebuild after eviction ([`rebuild_verdict`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rebuild {
    /// Given (inputs as they were, or the check off).
    Given,
    /// Refused: a mark no longer holds (the title wrote, freed or reused
    /// that memory since).
    Changed,
    /// Refused: the request was never prepared (no marks).
    NoMarks,
}

/// Whether a request kept as a recipe is built again ([`Rebuild`]): with the
/// check on, only while every mark `holds`.
fn rebuild_verdict(check: bool, marks: Option<&[InputMark]>, holds: impl Fn(&InputMark) -> bool) -> Rebuild {
    if !check {
        return Rebuild::Given;
    }
    match marks {
        None => Rebuild::NoMarks,
        Some(m) if m.iter().all(holds) => Rebuild::Given,
        Some(_) => Rebuild::Changed,
    }
}

/// The marks of a geometry that could not be given (an inactive one in its
/// place): the start of each of its title inputs, as it is now. A rebuild
/// sees whether what was not there, or not sane, still is as it was.
fn fallback_marks(g: &OwnedGeometry, out: &mut Vec<InputMark>) {
    match *g {
        OwnedGeometry::Triangles { vertex_buffer, index_buffer, vertex_format, .. } => {
            let vb = if vertex_format == TITLE_QUANT24_VFMT { vertex_buffer.saturating_sub(0x20) } else { vertex_buffer };
            out.push(InputMark::of_range(vb, MARK_BYTES));
            if index_buffer != 0 {
                out.push(InputMark::of_range(index_buffer & !3, MARK_BYTES));
            }
        }
        OwnedGeometry::Aabbs { start_address, .. } => out.push(InputMark::of_range(start_address, MARK_BYTES)),
    }
}

/// Rebuilds after eviction refused ([`rebuild_verdict`]) since the start:
/// 0 inputs changed since the request, 1 the request never prepared (no
/// marks); 2 rebuilds whose marks were looked at and held.
static REBUILD: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Decodes the title's meshlet-compressed index buffer (`IndexFormat == 53`,
/// `DXGI_FORMAT_R16_TYPELESS`) into standard `DXGI_FORMAT_R16_UINT` indices
/// appended into `stage`: where in `stage`, the index count, and the print
/// of what it was decoded from. The title's bytes are read through
/// [`read_title`] (never in place).
///
/// Format (verified against `XboxBvhBuilder.dll::LoadTriangles`):
/// - `[0..4]`: `num_meshlets = w0 & 0x1FFFF`
/// - `[4..8]`: `num_packed_tris = w1`
/// - `[12 .. 12 + num_meshlets*16]`: 16-byte meshlet headers;
///   `base_vi = ((m0 << 2) & 0x10000) | (m1 & 0xFFFF)`
/// - `[packed_tris_off .. packed_tris_off + num_packed_tris*4]`: 4-byte packed
///   triangles `(i0_loc:7, i1_loc:7, i2_loc:7, meshlet_id:11)`
/// - `[vertex_indices_off ..]`: `u16` vertex indices referenced by `base_vi + i_loc`
fn decode_title_meshlet_ib(
    ib_va: u64,
    icount: u32,
    vertex_count: u32,
    flip_winding: bool,
    stage: &mut Vec<u8>,
) -> Result<(u64, u32, Print), Inactive> {
    let ib = ib_va & !3;
    let req_tris = icount / 3;
    if ib == 0 || req_tris == 0 || vertex_count == 0 {
        return Err(Inactive::ZeroCounts);
    }
    let head = read_title(ib, 12).ok_or(Inactive::NotReadable)?;
    let num_meshlets = word(&head, 0) & 0x1_FFFF;
    let num_packed_tris = word(&head, 4);
    let tris = req_tris.min(num_packed_tris);
    if num_meshlets == 0 || tris == 0 {
        return Err(Inactive::BadFormat);
    }
    let packed_tris_off = 12 + u64::from(num_meshlets) * 16;
    let vertex_indices_off = packed_tris_off + u64::from(num_packed_tris) * 4;
    if vertex_indices_off > MOST_TITLE_READ {
        return Err(Inactive::BadFormat);
    }
    // The headers and the triangles at once.
    let body = read_title(ib, vertex_indices_off).ok_or(Inactive::NotReadable)?;
    let packed = |t: usize| word(&body, packed_tris_off as usize + t * 4);
    let meshlet_base = |m: u32| {
        let at = 12 + m as usize * 16;
        let (m0, m1) = (word(&body, at), word(&body, at + 4));
        ((m0 << 2) & 0x1_0000) | (m1 & 0xFFFF)
    };
    // The vertex indices as far as a triangle reaches (at most `base_vi`, 17
    // bits, plus a 7-bit local index): no further is read.
    let mut reach = 0u32;
    for t in 0..tris as usize {
        let p = packed(t);
        let m = (p >> 21) & 0x7FF;
        if m < num_meshlets {
            let max_loc = (p & 0x7F).max((p >> 7) & 0x7F).max((p >> 14) & 0x7F);
            reach = reach.max(meshlet_base(m) + max_loc + 1);
        }
    }
    if reach == 0 {
        return Err(Inactive::BadFormat);
    }
    let vi_addr = ib + vertex_indices_off;
    let vis = read_title(vi_addr, u64::from(reach) * 2).ok_or(Inactive::NotReadable)?;
    let vi = |i: u32| u16::from_le_bytes([vis[i as usize * 2], vis[i as usize * 2 + 1]]);

    let stage_off = align_stage(stage);
    stage.reserve((tris as usize) * 6);
    let mut bad_tris = 0u32;
    for t in 0..tris as usize {
        let p = packed(t);
        let (i0_loc, i1_loc, i2_loc) = (p & 0x7F, (p >> 7) & 0x7F, (p >> 14) & 0x7F);
        let meshlet_id = (p >> 21) & 0x7FF;
        if meshlet_id >= num_meshlets {
            bad_tris += 1;
            stage.extend_from_slice(&[0u8; 6]);
            continue;
        }
        let base_vi = meshlet_base(meshlet_id);
        let (mut v0, v1, mut v2) = (vi(base_vi + i0_loc), vi(base_vi + i1_loc), vi(base_vi + i2_loc));
        if flip_winding {
            std::mem::swap(&mut v0, &mut v2);
        }
        let tri = [u32::from(v0), u32::from(v1), u32::from(v2)];
        if sane_triangle(tri, vertex_count) != tri {
            bad_tris += 1;
            stage.extend_from_slice(&[0u8; 6]);
            continue;
        }
        stage.extend_from_slice(&v0.to_le_bytes());
        stage.extend_from_slice(&v1.to_le_bytes());
        stage.extend_from_slice(&v2.to_le_bytes());
    }
    if bad_tris > 0 {
        static BAD_MESHLET: AtomicU64 = AtomicU64::new(0);
        if BAD_MESHLET.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                ib = format_args!("{ib_va:#x}"),
                tris,
                bad_tris,
                num_meshlets,
                vertex_count,
                "hwrt: meshlet IB had out-of-range triangles (degenerated)"
            );
        }
    }
    let head_n = body.len().min(256);
    let tail_n = vis.len().min(64);
    let print = Print::of(ib, &body[..head_n], vi_addr + vis.len() as u64, &vis[vis.len() - tail_n..]);
    Ok((stage_off, tris * 3, print))
}

/// What [`decode_title_quant24_vb`] gives: where in `stage`, the print of
/// what it was decoded from, and for the log the header (bias, scale,
/// swizzle) and the first position.
struct DecodedVb {
    at: u64,
    print: Print,
    bias: [f32; 3],
    scale: [f32; 3],
    swizzle: u32,
    first: [f32; 3],
}

/// Decodes the title's 24-24-16 quantized 3D vertex buffer (`VertexFormat == 16`,
/// `DXGI_FORMAT_R32G32_FLOAT`, 8 bytes/vertex) into standard
/// `DXGI_FORMAT_R32G32B32_FLOAT` (`stride = 12`) appended into `stage`. The
/// title's bytes are read through [`read_title`] (never in place).
///
/// Quantization header lives at `vb_va - 0x20` (`XboxBvhBuilder.dll` binds
/// `vb_va - 0x80` and reads `+0x60` and `+0x70`):
/// - `vb - 0x20`: `bias: [f32; 3]`, `swizzle: u32` (`0`, `1`, `2`)
/// - `vb - 0x10`: `scale: [f32; 3]`
fn decode_title_quant24_vb(vb_va: u64, vcount: u32, stride: u64, stage: &mut Vec<u8>) -> Result<DecodedVb, Inactive> {
    let actual_stride = (stride & 0x7FFF).max(8);
    if vcount == 0 {
        return Err(Inactive::ZeroCounts);
    }
    if vb_va < 0x20 {
        return Err(Inactive::BadFormat);
    }
    let vbytes = u64::from(vcount - 1) * actual_stride + 8;
    if vbytes > MOST_TITLE_READ {
        return Err(Inactive::TooLarge);
    }
    // The header and the vertices at once.
    let all = read_title(vb_va - 0x20, 0x20 + vbytes).ok_or(Inactive::NotReadable)?;
    let f = |i: usize| f32::from_bits(word(&all, i * 4));
    let (bias, swizzle, scale) = ([f(0), f(1), f(2)], word(&all, 12), [f(4), f(5), f(6)]);
    if !bias.iter().all(|f| f.is_finite()) || !scale.iter().all(|f| f.is_finite()) {
        return Err(Inactive::BadFormat);
    }
    let data = &all[0x20..];

    let at = align_stage(stage);
    stage.reserve((vcount as usize) * 12);
    let position = |i: usize| quant24_position(data, actual_stride as usize, (bias, swizzle, scale), i);
    // (What a vertex not sane is moved onto: [`sane_position`].)
    let fallback = sane_first(position(0));
    let mut first = [0.0f32; 3];
    for i in 0..vcount as usize {
        let pos = sane_position(position(i), fallback);
        if i == 0 {
            first = pos;
        }
        stage.extend_from_slice(&pos[0].to_le_bytes());
        stage.extend_from_slice(&pos[1].to_le_bytes());
        stage.extend_from_slice(&pos[2].to_le_bytes());
    }
    let head_n = all.len().min(0x20 + 64);
    let tail_n = data.len().min(64);
    let print = Print::of(vb_va - 0x20, &all[..head_n], vb_va + vbytes, &data[data.len() - tail_n..]);
    Ok(DecodedVb { at, print, bias, scale, swizzle, first })
}

/// Vertex `i` of a quant24 buffer's vertices `data` (header `(bias,
/// swizzle, scale)` read), as it decodes, before [`sane_position`].
fn quant24_position(data: &[u8], stride: usize, (bias, swizzle, scale): ([f32; 3], u32, [f32; 3]), i: usize) -> [f32; 3] {
    let o = i * stride;
    let (w0, w1) = (word(data, o), word(data, o + 4));
    let q0 = w0 >> 8;
    let q1 = ((w1 & 0xFFFF) << 8) | (w0 & 0xFF);
    let q2 = w1 >> 16;
    let a = scale[0].mul_add(q0 as f32, bias[0]);
    let b = scale[1].mul_add(q1 as f32, bias[1]);
    let c = scale[2].mul_add(q2 as f32, bias[2]);
    match swizzle {
        0 => [c, b, a],
        1 => [b, c, a],
        _ => [a, b, c],
    }
}

/// A half float's value.
fn f16_value(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let (e, m) = ((h >> 10) & 0x1F, u32::from(h & 0x3FF));
    sign * match e {
        0 => m as f32 * (1.0 / 16_777_216.0),
        31 if m == 0 => f32::INFINITY,
        31 => f32::NAN,
        _ => f32::from_bits(((u32::from(e) + 112) << 23) | (m << 13)),
    }
}

/// The vertices [`check_inputs_text`] looks at, of each geometry.
const CHECK_VERTICES: u32 = 256;

/// Hardware ray tracing, `VICTORY_HW_RT_CHECK=1`: what geometry `g` gives a
/// build, read again on the CPU for the record of the last builds
/// ([`BUILD_RING`]): its transform's 12 values as taken at the title's call
/// and as title memory has them now, and the box of its first
/// [`CHECK_VERTICES`] vertices as the title's buffer has them (before any
/// is moved), with how many are not sane.
fn check_inputs_text(g: &OwnedGeometry) -> String {
    let OwnedGeometry::Triangles { transform3x4, tx, vertex_format, vertex_count, vertex_buffer, vertex_stride, .. } = *g
    else {
        return "boxes".into();
    };
    let values = |w: &[u32; 12]| {
        w.iter().map(|&b| format!("{:e}", f32::from_bits(b))).collect::<Vec<_>>().join(" ")
    };
    let now = || {
        read_title(transform3x4, 48).map_or_else(
            || "not readable".to_string(),
            |b| values(&std::array::from_fn(|i| word(&b, i * 4))),
        )
    };
    let tx_text = match tx {
        TitleTx::None => "no transform".to_string(),
        TitleTx::Live => format!("transform at {transform3x4:#x} read live, now [{}]", now()),
        TitleTx::Taken(w) => {
            let then = values(&w);
            let now = now();
            if now == then {
                format!("transform [{then}], the same in title memory now")
            } else {
                format!("transform [{then}], in title memory now [{now}]")
            }
        }
        TitleTx::Bad(why) => format!("transform {why:?} at the call"),
    };
    let n = vertex_count.min(CHECK_VERTICES) as usize;
    let stride = (vertex_stride & 0x7FFF) as usize;
    let positions: Option<Vec<[f32; 3]>> = if n == 0 || vertex_buffer == 0 {
        None
    } else if vertex_format == TITLE_QUANT24_VFMT {
        let stride = stride.max(8);
        vertex_buffer.checked_sub(0x20).and_then(|at| read_title(at, 0x20 + ((n - 1) * stride + 8) as u64)).map(|all| {
            let f = |i: usize| f32::from_bits(word(&all, i * 4));
            let header = ([f(0), f(1), f(2)], word(&all, 12), [f(4), f(5), f(6)]);
            (0..n).map(|i| quant24_position(&all[0x20..], stride, header, i)).collect()
        })
    } else {
        let fmt = pc_vertex_format(vertex_format);
        let (size, half, two) = match fmt {
            DXGI_FORMAT_R32G32B32_FLOAT => (12, false, false),
            DXGI_FORMAT_R32G32_FLOAT => (8, false, true),
            DXGI_FORMAT_R16G16B16A16_FLOAT => (8, true, false),
            DXGI_FORMAT_R16G16_FLOAT => (4, true, true),
            _ => return format!("{tx_text}; vertices of format {} not looked at", fmt.0),
        };
        let stride = if stride == 0 { size } else { stride };
        read_title(vertex_buffer, ((n - 1) * stride + size) as u64).map(|b| {
            (0..n)
                .map(|i| {
                    let o = i * stride;
                    let c = |k: usize| {
                        if half {
                            f16_value(u16::from_le_bytes([b[o + k * 2], b[o + k * 2 + 1]]))
                        } else {
                            f32::from_bits(word(&b, o + k * 4))
                        }
                    };
                    [c(0), c(1), if two { 0.0 } else { c(2) }]
                })
                .collect()
        })
    };
    let Some(positions) = positions else {
        return format!("{tx_text}; vertices not readable");
    };
    let bad = positions.iter().filter(|p| too_far(**p)).count();
    let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for p in positions.iter().filter(|p| !too_far(**p)) {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    format!("{tx_text}; first {n} of {vertex_count} vertices: box {lo:?} to {hi:?}, not sane {bad}")
}

// ---------------------------------------------------------------------------
// What the builds are given: indices in range, sane positions, a place for
// every geometry (#3706)
// ---------------------------------------------------------------------------

/// The bits of 1e10 as an `f32`: a position component whose magnitude's bits
/// are above these is farther than 1e10, infinite or NaN (`copy_vb` compares
/// the same bits).
const FAR_BITS: u32 = 0x5015_02F9;
/// A quiet NaN: a vertex DXR is given with it makes its triangle inactive.
const NAN_BITS: u32 = 0x7FC0_0000;

/// Whether a position has a component not finite or farther than 1e10.
fn too_far(p: [f32; 3]) -> bool {
    p.iter().any(|c| c.to_bits() & 0x7FFF_FFFF > FAR_BITS)
}

/// A vertex position as the builds are given it: with a component not finite
/// or farther than 1e10 (infinities and huge values a build need not take),
/// `first` (the geometry's first vertex if sane, else the origin,
/// [`sane_first`]). Never NaN: a triangle with one NaN vertex is not an
/// inactive one (DXR: only the x of every vertex NaN makes it so) but an
/// active one with a NaN box, which a builder may never finish on. The rule
/// of `copy_vb`, for the vertices decoded on the CPU; each one moved is
/// counted ([`MOVED`] 0). (Idea from mrvdkpro/VIctory-NativeRT.)
fn sane_position(p: [f32; 3], first: [f32; 3]) -> [f32; 3] {
    if too_far(p) {
        MOVED[0].fetch_add(1, Ordering::Relaxed);
        first
    } else {
        p
    }
}

/// What a vertex not sane is moved onto ([`sane_position`]): the geometry's
/// first vertex if it is sane, else the origin.
fn sane_first(p: [f32; 3]) -> [f32; 3] {
    if too_far(p) { [0.0; 3] } else { p }
}

/// Hardware ray tracing, since the start: 0 vertices decoded on the CPU
/// moved onto their geometry's first ([`sane_position`]). (Those moved on
/// the card, and boxes made inactive or points there, are counted by the
/// card: words 6 and 7 of the stats buffer, `SANITIZE_HLSL`.)
static MOVED: [AtomicU64; 1] = [const { AtomicU64::new(0) }; 1];

/// A triangle's indices as the builds are given them: one naming a vertex at
/// or past `vertex_count` becomes `0,0,0` (degenerate: it keeps its place, so
/// `PrimitiveIndex` stays the title's). The rule of `clamp_ib`, for the
/// indices decoded on the CPU. (Idea from mrvdkpro/VIctory-NativeRT.)
fn sane_triangle(t: [u32; 3], vertex_count: u32) -> [u32; 3] {
    if t.iter().any(|&i| i >= vertex_count) { [0; 3] } else { t }
}

/// The copies made on the card before a BLAS build: `clamp_ib` (title
/// indices, 16 or 32 bits, to 32-bit ones in range) and `copy_vb` (float
/// positions to float3 with [`sane_position`]'s rule). Integer work on the
/// bits only, so no compiler folds a NaN test away. Sources are read through
/// a root view 16-byte aligned, `src_bias` bytes in.
const SANITIZE_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0), UAV(u1)"

cbuffer Params : register(b0) {
    uint count;     // triangles (clamp_ib) or vertices (copy_vb)
    uint limit;     // vertex count (clamp_ib) or source stride in bytes (copy_vb)
    uint src_bias;
    uint mode;      // clamp_ib: 1 for 32-bit indices; copy_vb: components (2 or 3)
};
ByteAddressBuffer g_src : register(t0);
RWByteAddressBuffer g_dst : register(u0);
// The remap's stats buffer: word 6 counts vertices moved (`copy_vb`), word 7
// boxes made inactive or points (`copy_aabb`).
RWByteAddressBuffer g_stats : register(u1);

// A position with a component not finite or farther than 1e10 (FAR_BITS).
bool too_far(uint3 p) {
    uint3 m = p & 0x7FFFFFFFu;
    return m.x > 0x501502F9u || m.y > 0x501502F9u || m.z > 0x501502F9u;
}

uint index_at(uint i) {
    if (mode == 1) {
        return g_src.Load(src_bias + i * 4);
    }
    uint at = src_bias + i * 2;
    uint w = g_src.Load(at & ~3u);
    return (at & 2u) != 0 ? (w >> 16) : (w & 0xFFFFu);
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void clamp_ib(uint3 tid : SV_DispatchThreadID) {
    uint t = tid.x;
    if (t >= count) {
        return;
    }
    uint3 tri = uint3(index_at(t * 3), index_at(t * 3 + 1), index_at(t * 3 + 2));
    if (tri.x >= limit || tri.y >= limit || tri.z >= limit) {
        tri = uint3(0, 0, 0);
    }
    g_dst.Store3(t * 12, tri);
}

// A 16-bit word at a 2-byte aligned byte offset.
uint load16(uint at) {
    uint w = g_src.Load(at & ~3u);
    return (at & 2u) != 0 ? (w >> 16) : (w & 0xFFFFu);
}

// Vertex `v`'s position as 32-bit floats: mode bit 0x200, half floats
// (hardware ray tracing: their inf and NaN are sanitised as a float's).
uint3 position_at(uint at, uint comps) {
    if ((mode & 0x200u) != 0) {
        return uint3(asuint(f16tof32(load16(at))), asuint(f16tof32(load16(at + 2))),
                     comps >= 3 ? asuint(f16tof32(load16(at + 4))) : 0u);
    }
    return uint3(g_src.Load(at), g_src.Load(at + 4), comps >= 3 ? g_src.Load(at + 8) : 0u);
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void copy_vb(uint3 tid : SV_DispatchThreadID) {
    uint v = tid.x;
    if (v >= count) {
        return;
    }
    uint comps = mode & 0xFFu;
    uint at = src_bias + v * limit;
    uint3 p = position_at(at, comps);
    if (too_far(p)) {
        // Put on the geometry's first vertex (on the origin if that one is
        // not sane either), never made NaN: a triangle with one NaN vertex
        // is not inactive but has a NaN box, which a builder may never
        // finish on; and a structure that may be refitted (mode bit 0x100)
        // must keep every triangle active.
        uint3 f = position_at(src_bias, comps);
        p = too_far(f) ? uint3(0u, 0u, 0u) : f;
        uint moved;
        g_stats.InterlockedAdd(24, 1, moved);
    }
    g_dst.Store3(v * 12, p);
}

// Hardware ray tracing: a box the build may take, 24 packed bytes. A box
// with a bound not finite or farther than 1e10, or a minimum past its
// maximum, is made inactive (NaN), or with mode bit 0x100 (a structure that
// may be refitted: no box may turn inactive or active) a point on the
// geometry's first box's minimum (on the origin if that is not sane either).
bool bad_box(uint3 lo, uint3 hi) {
    return too_far(lo) || too_far(hi) || any(asfloat(lo) > asfloat(hi));
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void copy_aabb(uint3 tid : SV_DispatchThreadID) {
    uint b = tid.x;
    if (b >= count) {
        return;
    }
    uint at = src_bias + b * limit;
    uint3 lo = g_src.Load3(at);
    uint3 hi = g_src.Load3(at + 12);
    if (bad_box(lo, hi)) {
        if ((mode & 0x100u) != 0) {
            uint3 f = g_src.Load3(src_bias);
            lo = too_far(f) ? uint3(0u, 0u, 0u) : f;
            hi = lo;
        } else {
            lo = uint3(0x7FC00000u, 0x7FC00000u, 0x7FC00000u);
            hi = lo;
        }
        uint made;
        g_stats.InterlockedAdd(28, 1, made);
    }
    g_dst.Store3(b * 24, lo);
    g_dst.Store3(b * 24 + 12, hi);
}
"#;

/// The most threads one of the sanitising copies is given (one dimension of
/// 64-thread groups).
const SANITIZE_MOST: u32 = 65_535 * 64;

/// The smallest piece of scratch or instance memory handed out.
const LEASE_MIN: u64 = 64 << 10;
/// The most bytes of pieces given back kept for the next builds; past it a
/// piece given back is let go.
const LEASE_SPARE: u64 = 256 << 20;

/// Pieces of card memory for the structure builds' scratch, instances and
/// sanitised copies, by size (powers of two from [`LEASE_MIN`]). A piece
/// taken is the taker's alone until it is given back, which happens when the
/// list that used it is reset after its last execution ([`HostList::hold`]):
/// two lists, or two executions in flight, never share one. Before, one
/// scratch buffer and one instance buffer served every list. (Idea from
/// akimfomin/VIctory-NVIDIA-Lab issue #8 (TuxBox #455).)
struct LeasePool<T> {
    free: Vec<(u64, T)>,
    free_bytes: u64,
}

impl<T> LeasePool<T> {
    const fn new() -> Self {
        Self { free: Vec::new(), free_bytes: 0 }
    }

    /// The size of the piece that holds `bytes`.
    fn bucket(bytes: u64) -> u64 {
        bytes.max(LEASE_MIN).next_power_of_two()
    }

    /// A free piece of size `bucket`, if one was given back.
    fn take(&mut self, bucket: u64) -> Option<T> {
        let i = self.free.iter().rposition(|(b, _)| *b == bucket)?;
        let (b, piece) = self.free.swap_remove(i);
        self.free_bytes -= b;
        Some(piece)
    }

    /// `piece` (of size `bucket`) given back; returned when the spare
    /// pieces are at their most, to be let go.
    fn give(&mut self, bucket: u64, piece: T) -> Option<T> {
        self.give_within(bucket, piece, LEASE_SPARE)
    }

    /// [`Self::give`] with at most `most` spare bytes.
    fn give_within(&mut self, bucket: u64, piece: T, most: u64) -> Option<T> {
        if self.free_bytes + bucket > most {
            return Some(piece);
        }
        self.free_bytes += bucket;
        self.free.push((bucket, piece));
        None
    }

    /// The spare pieces past `most` bytes, largest first, to be let go.
    fn trim(&mut self, most: u64) -> Vec<T> {
        let mut out = Vec::new();
        if self.free_bytes <= most {
            return out;
        }
        self.free.sort_by_key(|&(b, _)| b);
        while self.free_bytes > most {
            let Some((b, piece)) = self.free.pop() else { break };
            self.free_bytes -= b;
            out.push(piece);
        }
        out
    }
}

/// The most spare bytes of build memory kept now: [`LEASE_SPARE`], or
/// [`LEASE_SPARE_TIGHT`] while the card is past [`CARD_FULL_PERCENT`] of its
/// budget (`blas_budget_now`).
static LEASE_SPARE_NOW: AtomicU64 = AtomicU64::new(LEASE_SPARE);
/// [`LEASE_SPARE_NOW`] while the card is full (the default of
/// [`lease_spare_tight`]).
const LEASE_SPARE_TIGHT: u64 = 32 << 20;

/// `VICTORY_HW_RT_SCRATCH_TIGHT_MB=<n>` (32 by default, as before): the
/// spare build memory kept while the card is past [`CARD_FULL_PERCENT`].
/// At the beach of the city drive of 2026-12-04 the card was at 90-94 %
/// and 7-11 scratch buffers were made a frame (8.5 ms of the preparing
/// threads) with 16-32 MB spare; 128-233 MB spare below 90 % made 0.1-0.6.
/// The line `spare build memory kept up to ... MB` says the value in use.
fn lease_spare_tight() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| lease_spare_tight_of(std::env::var("VICTORY_HW_RT_SCRATCH_TIGHT_MB").ok().as_deref()))
}

/// [`lease_spare_tight`]'s value: bytes, at most [`LEASE_SPARE`].
fn lease_spare_tight_of(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).map_or(LEASE_SPARE_TIGHT, |mb| mb.saturating_mul(1 << 20).min(LEASE_SPARE))
}
/// Past this share (percent) of its budget the card is full.
const CARD_FULL_PERCENT: u64 = 90;

/// Card memory asked for and not given, since the start: 0 structures, 1
/// build memory pieces (scratch, instances, marks), 2 read-backs and upload
/// memory (decoded inputs, staged inputs, tables); 3 their bytes.
static NO_MEMORY: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Set when memory was not given: the BLAS budget is looked at again at the
/// next frame's work (`blas_budget_now`).
static LOOK_NOW: AtomicBool = AtomicBool::new(false);

/// Memory of kind `what` ([`NO_MEMORY`]) of `bytes` was not given: counted,
/// said (the first 8), and the budget looked at again.
fn no_card_memory(what: usize, bytes: u64, why: &dyn std::fmt::Display) {
    NO_MEMORY[what.min(2)].fetch_add(1, Ordering::Relaxed);
    NO_MEMORY[3].fetch_add(bytes, Ordering::Relaxed);
    LOOK_NOW.store(true, Ordering::Relaxed);
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
        let name = ["a structure", "build memory", "read-back or upload memory"][what.min(2)];
        tracing::warn!(
            "hardware RT: {name} of {} KB not given ({why}); that work is skipped, the BLAS budget is looked at again",
            bytes >> 10
        );
    }
}

/// A piece of [`LeasePool`] that a list holds until it is reset.
struct Lease {
    buffer: Option<ID3D12Resource>,
    bucket: u64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Lease {}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(buffer) = self.buffer.take() else { return };
        let over = match manager() {
            Some(mgr) => mgr.leases.lock().unwrap_or_else(|e| e.into_inner()).give_within(
                self.bucket,
                buffer,
                LEASE_SPARE_NOW.load(Ordering::Relaxed),
            ),
            None => Some(buffer),
        };
        if let Some(buffer) = over {
            retire_resource(buffer);
        }
    }
}

/// The BLAS buffers a TLAS may name (those of the remap table it was built
/// from): kept with it until it is built again or let go, then retired, so
/// that a BLAS built anew elsewhere or evicted is never freed under a TLAS
/// still used. (Idea from akimfomin/VIctory-NVIDIA-Lab issue #8 (TuxBox
/// #455).)
#[derive(Default)]
struct BlasRefs {
    #[allow(dead_code)]
    held: Vec<Arc<Placed>>,
    /// Their memory ([`BlasMemory`]): counted pinned while a TLAS or a
    /// table in flight holds it.
    #[allow(dead_code)]
    memory: Vec<Arc<BlasMemory>>,
    /// The console BLAS of each slot of the table (0: empty): what the
    /// card's marks of use ([`Feedback`]) name.
    slots: Vec<u64>,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for BlasRefs {}
// SAFETY: as above.
unsafe impl Sync for BlasRefs {}

// ---------------------------------------------------------------------------
// BLAS memory budget, least recently used out (#3706)
// ---------------------------------------------------------------------------

// #3706: BLASes went only when the title freed their memory. RTX 4090: AS
// memory 370 MB at 3 min, 1,583 MB at 20 min (10.2k BLAS live); RTX 5070 Ti
// 16 GB: the card's memory grew 1.1-1.2 GB per 3 min, past the budget within
// 4 min, then a device loss. Past a budget, the BLASes no TLAS instance named
// for longest go; one named again is built again from the title's last
// request (through the per-frame budget, its instances masked meanwhile).
// Which BLASes the instances name is known only on the card: the remap marks
// the table slots it finds ([`REMAP_HLSL`], `g_used`), copied back and read
// once the list is reset after its last execution ([`Feedback`]). (Point of
// akimfomin on #3706: never free under a TLAS still in flight.)

/// The BLAS budget: this share (percent) of the card's local budget (DXGI)...
const BLAS_BUDGET_SHARE: u64 = 10;
/// ...at most...
const BLAS_BUDGET_MOST: u64 = 1536 << 20;
/// ...and at least (before the budget is known too).
const BLAS_BUDGET_LEAST: u64 = 256 << 20;
/// Past the budget, BLASes go until live is this share (percent) of it.
const BLAS_EVICT_DOWN_TO: u64 = 90;
/// A BLAS named by an instance (or asked for by the title) in the last this
/// many frames whose TLASes all came back stays.
const BLAS_KEEP_FRAMES: u64 = 120;
/// BLASes evicted per frame, at most.
const BLAS_EVICT_PER_FRAME: usize = 512;
/// A TLAS whose marks have not come back after this many frames (a list
/// never reset) no longer holds the judgement back.
const FEEDBACK_LOST_FRAMES: u64 = 600;
/// Frames between two looks at the card's budget (half as many while the
/// card is tight).
const BUDGET_LOOK_FRAMES: u64 = 60;

/// What the card keeps free of hardware ray tracing's BLASes: past the
/// card's budget less this, the BLAS budget shrinks ([`blas_budget_fitting`]).
const CARD_KEEP_FREE: u64 = 768 << 20;
/// The least BLAS budget while the card is tight.
const BLAS_BUDGET_TIGHT_LEAST: u64 = 64 << 20;
/// The BLAS budget's share of the card at the last look ([`blas_budget`]).
static BLAS_SHARE: AtomicU64 = AtomicU64::new(0);
/// The card tight and the BLASes past their budget ([`evict_over_budget`]).
static BLAS_FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// While the card is tight, since the start: 0 BLASes evicted that were
/// named lately, 1 evicted BLASes named again not built again (masked).
static LRU_TIGHT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Hardware ray tracing: copies whose source was evicted, the copy kept to
/// be built again from the source's recipe ([`BlasLru::copied_evicted`]).
static LRU_COPIED_EVICTED: AtomicU64 = AtomicU64::new(0);

/// The BLAS budget: `share`, or less where the card would go past its budget
/// `local` less [`CARD_KEEP_FREE`]: what the rest of the process uses
/// (`used` less the BLASes alive, `blas`) is left room first. Never below
/// [`BLAS_BUDGET_TIGHT_LEAST`] (past it the eviction keeps the BLASes the
/// TLASes in flight name, and masks the rest, `evict_over_budget`).
fn blas_budget_fitting(share: u64, local: u64, used: u64, blas: u64) -> u64 {
    let others = used.saturating_sub(blas);
    let room = local.saturating_sub(CARD_KEEP_FREE).saturating_sub(others);
    share.min(room).max(BLAS_BUDGET_TIGHT_LEAST)
}

/// The BLAS budget for a card's local budget of `local` bytes (0: unknown).
fn blas_budget(local: u64) -> u64 {
    (local / 100 * BLAS_BUDGET_SHARE).clamp(BLAS_BUDGET_LEAST, BLAS_BUDGET_MOST)
}

/// What `VICTORY_HW_RT_BLAS_MB` says ([`blas_mb_switch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlasMb {
    /// `<n>`: the share is `n` MB.
    Fixed(u64),
    /// `room`: the share is what the card leaves under [`BLAS_ROOM_LINE`]
    /// percent of its budget, at least [`blas_budget`]'s, at most
    /// [`BLAS_ROOM_MOST`] ([`blas_room_share`]).
    Room,
}

/// `VICTORY_HW_RT_BLAS_MB=room`: the line (percent of the card's budget)
/// under which the BLAS budget may grow (the texture policy's line).
const BLAS_ROOM_LINE: u64 = 85;
/// `VICTORY_HW_RT_BLAS_MB=room`: the most the BLAS budget's share grows to.
const BLAS_ROOM_MOST: u64 = 3 << 30;

/// `VICTORY_HW_RT_BLAS_MB=<n>`: the BLAS budget's share is `n` MB (at least
/// [`BLAS_BUDGET_TIGHT_LEAST`]) instead of [`blas_budget`]'s; `room`: as
/// [`BlasMb::Room`]. The card's room still cuts it ([`blas_budget_fitting`]).
fn blas_mb_switch() -> Option<BlasMb> {
    static MB: OnceLock<Option<BlasMb>> = OnceLock::new();
    *MB.get_or_init(|| blas_mb_of(std::env::var("VICTORY_HW_RT_BLAS_MB").ok().as_deref()))
}

/// [`blas_mb_switch`]'s value.
fn blas_mb_of(value: Option<&str>) -> Option<BlasMb> {
    let value = value?.trim();
    if value.eq_ignore_ascii_case("room") {
        return Some(BlasMb::Room);
    }
    let mb: u64 = value.parse().ok()?;
    Some(BlasMb::Fixed(mb.saturating_mul(1 << 20).max(BLAS_BUDGET_TIGHT_LEAST)))
}

/// [`BlasMb::Room`]'s share: what the card's budget `local` leaves under
/// [`BLAS_ROOM_LINE`] percent once the rest of the process (`used` less the
/// BLASes alive, `blas`) is counted, between [`blas_budget`]'s share and
/// [`BLAS_ROOM_MOST`].
fn blas_room_share(local: u64, used: u64, blas: u64) -> u64 {
    let others = used.saturating_sub(blas);
    (local / 100 * BLAS_ROOM_LINE).saturating_sub(others).clamp(blas_budget(local), BLAS_ROOM_MOST)
}

/// The BLAS budget's share of the card: the switch's, else [`blas_budget`]'s.
fn blas_share(local: u64, used: u64, blas: u64) -> u64 {
    match blas_mb_switch() {
        None => blas_budget(local),
        Some(BlasMb::Fixed(b)) => b,
        Some(BlasMb::Room) => blas_room_share(local, used, blas),
    }
}

/// `VICTORY_HW_RT_BLAS_KEEP_FRAMES=<n>` (120 by default, as before): a BLAS
/// named by a TLAS (or asked for) in the last `n` frames is not evicted
/// unless the card is tight ([`BlasLru::victims`]). How many were held back
/// so at the last eviction is on the BLAS memory line.
fn blas_keep_frames() -> u64 {
    static N: OnceLock<u64> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_HW_RT_BLAS_KEEP_FRAMES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(BLAS_KEEP_FRAMES)
    })
}

/// At the last eviction: live BLASes held back because they were named in
/// the last [`blas_keep_frames`] frames ([`BlasLru::victims_keeping`]).
static LRU_KEPT_RECENT: AtomicU64 = AtomicU64::new(0);

/// BLAS memory since the start: made, and let go after the last fence that
/// could see it (all, and of those evicted).
#[derive(Default)]
struct Ledger {
    alive: AtomicU64,
    freed: AtomicU64,
    freed_evicted: AtomicU64,
}

static LEDGER: Ledger = Ledger {
    alive: AtomicU64::new(0),
    freed: AtomicU64::new(0),
    freed_evicted: AtomicU64::new(0),
};

/// The bytes of one BLAS, from its making until no holder is left: the
/// lookup table ([`HostAs`], retired past the fences at its drop) and every
/// TLAS or table in flight that may name it ([`BlasRefs`], retired likewise).
/// Counted freed at its drop, never before.
struct BlasMemory {
    bytes: u64,
    evicted: std::sync::atomic::AtomicBool,
    ledger: &'static Ledger,
}

impl BlasMemory {
    fn new(bytes: u64, ledger: &'static Ledger) -> Self {
        ledger.alive.fetch_add(bytes, Ordering::Relaxed);
        BlasMemory { bytes, evicted: std::sync::atomic::AtomicBool::new(false), ledger }
    }
}

impl Drop for BlasMemory {
    fn drop(&mut self) {
        self.ledger.alive.fetch_sub(self.bytes, Ordering::Relaxed);
        self.ledger.freed.fetch_add(self.bytes, Ordering::Relaxed);
        if self.evicted.load(Ordering::Relaxed) {
            self.ledger.freed_evicted.fetch_add(self.bytes, Ordering::Relaxed);
        }
    }
}

/// A BLAS of the lookup table as the eviction sees it: its console keys
/// (copies share one structure) and bytes.
struct LiveBlas {
    keys: Vec<u64>,
    bytes: u64,
}

/// When each BLAS was last named or asked for, the title's last request for
/// each (what it is built again from), and those evicted.
struct BlasLru {
    keep: u64,
    last: HashMap<u64, u64>,
    recipes: HashMap<u64, OwnedBuild>,
    evicted: HashMap<u64, OwnedBuild>,
    /// TLAS builds whose marks have not come back: stamp, frame.
    in_flight: std::collections::BTreeMap<u32, u64>,
    stamp: u32,
    /// Evicted BLASes an instance named: to build again.
    wanted: Vec<u64>,
    /// Queued to be built again; counted when given.
    rebuilding: std::collections::HashSet<u64>,
    /// `VICTORY_HW_RT_REBUILD_CHECK`: evicted BLASes whose rebuild was
    /// refused ([`rebuild_verdict`]): they stay evicted, their instances
    /// masked, and are not wanted again until the title asks for them anew.
    refused: std::collections::HashSet<u64>,
}

impl BlasLru {
    fn new(keep: u64) -> Self {
        BlasLru {
            keep,
            last: HashMap::new(),
            recipes: HashMap::new(),
            evicted: HashMap::new(),
            in_flight: std::collections::BTreeMap::new(),
            stamp: 0,
            wanted: Vec::new(),
            rebuilding: std::collections::HashSet::new(),
            refused: std::collections::HashSet::new(),
        }
    }

    /// The title asked for `b` at `frame`: in use, and its request is what
    /// it is built again from (a full build: no update, no postbuild).
    fn asked(&mut self, b: &OwnedBuild, frame: u64) {
        let key = b.dest_va;
        self.last.insert(key, frame);
        self.evicted.remove(&key);
        self.refused.remove(&key);
        let mut recipe = b.clone();
        recipe.flags &= !(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32);
        recipe.source_va = 0;
        recipe.postbuild = Vec::new();
        // (Marked when it is prepared: [`BlasLru::prepared`].)
        recipe.marks = None;
        self.recipes.insert(key, recipe);
    }

    /// Request `b` was prepared and its inputs read as `marks`: kept with
    /// its recipe if that is still this request (the same geometries).
    fn prepared(&mut self, b: &OwnedBuild, marks: Arc<[InputMark]>) {
        if let Some(recipe) = self.recipes.get_mut(&b.dest_va)
            && recipe.is_rehydrate == b.is_rehydrate
            && recipe.geometries == b.geometries
        {
            recipe.marks = Some(marks);
        }
    }

    /// The rebuild of evicted `key` (taken by [`BlasLru::take_wanted`]) is
    /// refused: it goes back to the evicted, with `recipe`, and is not
    /// wanted again until the title asks for it ([`BlasLru::asked`]).
    fn refuse(&mut self, key: u64, recipe: OwnedBuild) {
        self.rebuilding.remove(&key);
        self.recipes.remove(&key);
        self.evicted.insert(key, recipe);
        self.refused.insert(key);
    }

    /// `dest` is a copy of `src` at `frame`.
    fn copied(&mut self, dest: u64, src: u64, frame: u64) {
        let recipe = self.recipes.get(&src).or_else(|| self.evicted.get(&src)).cloned();
        self.evicted.remove(&dest);
        self.refused.remove(&dest);
        match recipe {
            Some(mut r) => {
                r.dest_va = dest;
                self.recipes.insert(dest, r);
            }
            None => {
                self.recipes.remove(&dest);
            }
        }
        self.last.insert(dest, frame);
    }

    /// Hardware ray tracing: `dest` is a copy of `src`, which was evicted
    /// (nothing on the card to copy): `dest` is kept as evicted too, with
    /// `src`'s recipe, and wanted, so it is built again rather than left
    /// with no structure and no recipe. False when `src` is not evicted.
    fn copied_evicted(&mut self, dest: u64, src: u64, frame: u64) -> bool {
        let Some(mut r) = self.evicted.get(&src).cloned() else { return false };
        r.dest_va = dest;
        self.recipes.remove(&dest);
        self.refused.remove(&dest);
        self.evicted.insert(dest, r);
        self.last.insert(dest, frame);
        if !self.rebuilding.contains(&dest) && !self.wanted.contains(&dest) {
            self.wanted.push(dest);
        }
        true
    }

    /// Forgets the BLASes `gone` names (the title freed their memory).
    fn forget(&mut self, gone: impl Fn(u64) -> bool) {
        self.last.retain(|&k, _| !gone(k));
        self.recipes.retain(|&k, _| !gone(k));
        self.evicted.retain(|&k, _| !gone(k));
        self.rebuilding.retain(|&k| !gone(k));
        self.wanted.retain(|&k| !gone(k));
        self.refused.retain(|&k| !gone(k));
    }

    /// A TLAS built at `frame` whose marks will come back: its stamp
    /// (never 0, never one in flight).
    fn submit(&mut self, frame: u64) -> u32 {
        loop {
            self.stamp = self.stamp.wrapping_add(1);
            if self.stamp != 0 && !self.in_flight.contains_key(&self.stamp) {
                break;
            }
        }
        self.in_flight.insert(self.stamp, frame);
        self.stamp
    }

    /// The marks of TLAS `stamp` came back: the instances named `used`.
    fn complete(&mut self, stamp: u32, used: impl IntoIterator<Item = u64>) {
        let Some(frame) = self.in_flight.remove(&stamp) else { return };
        for key in used {
            if key == 0 {
                continue;
            }
            let last = self.last.entry(key).or_insert(frame);
            *last = (*last).max(frame);
            if self.evicted.contains_key(&key)
                && !self.rebuilding.contains(&key)
                && !self.refused.contains(&key)
                && !self.wanted.contains(&key)
            {
                self.wanted.push(key);
            }
        }
    }

    /// The newest frame up to which every TLAS's marks are known: nothing
    /// is judged on a frame whose TLASes are still in flight.
    fn horizon(&mut self, now: u64) -> u64 {
        self.in_flight.retain(|_, &mut f| f.saturating_add(FEEDBACK_LOST_FRAMES) > now);
        self.in_flight.values().copied().min().map_or(now, |f| f.min(now))
    }

    /// The BLASes of `live` to evict to free `excess` bytes, least recently
    /// used first: only those with a recipe, not `skip`ped, and named by no
    /// TLAS for [`Self::keep`] frames before the horizon.
    fn victims(&mut self, now: u64, live: &[LiveBlas], excess: u64, most: usize, skip: impl Fn(u64) -> bool) -> Vec<usize> {
        let keep = self.keep;
        self.victims_keeping(now, live, excess, most, skip, keep)
    }

    /// [`Self::victims`] with those named in the last `keep` frames before
    /// the horizon kept (0 while the card is tight: any BLAS no TLAS in
    /// flight may name).
    fn victims_keeping(
        &mut self,
        now: u64,
        live: &[LiveBlas],
        excess: u64,
        most: usize,
        skip: impl Fn(u64) -> bool,
        keep: u64,
    ) -> Vec<usize> {
        let horizon = self.horizon(now);
        let mut recent = 0u64;
        let mut old: Vec<(u64, usize)> = live
            .iter()
            .enumerate()
            .filter(|(_, b)| !b.keys.is_empty())
            .filter(|(_, b)| b.keys.iter().all(|k| self.recipes.contains_key(k) && !skip(*k)))
            .filter_map(|(i, b)| {
                let last = b.keys.iter().map(|k| self.last.get(k).copied().unwrap_or(0)).max().unwrap_or(0);
                let old = last.saturating_add(keep) <= horizon;
                recent += u64::from(!old);
                old.then_some((last, i))
            })
            .collect();
        if keep > 0 {
            LRU_KEPT_RECENT.store(recent, Ordering::Relaxed);
        }
        old.sort_unstable();
        let mut out = Vec::new();
        let mut freed = 0u64;
        for (_, i) in old {
            if freed >= excess || out.len() >= most {
                break;
            }
            freed = freed.saturating_add(live[i].bytes);
            out.push(i);
        }
        out
    }

    /// `key` was evicted: kept to be built again when named.
    fn evict(&mut self, key: u64) {
        if let Some(recipe) = self.recipes.remove(&key) {
            self.evicted.insert(key, recipe);
        }
    }

    /// The evicted BLASes named since, with what to build them from.
    fn take_wanted(&mut self) -> Vec<(u64, OwnedBuild)> {
        let wanted = std::mem::take(&mut self.wanted);
        let mut out = Vec::with_capacity(wanted.len());
        for key in wanted {
            if let Some(recipe) = self.evicted.remove(&key) {
                self.rebuilding.insert(key);
                self.recipes.insert(key, recipe.clone());
                out.push((key, recipe));
            }
        }
        out
    }
}

/// The eviction, since the start: 0 BLASes evicted, 1 their bytes, 2 built
/// again after eviction, 3 named again after eviction, 4 the budget (bytes),
/// 5 TLAS marks read, 6 lost (a list dropped unread).
static LRU: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// The card's marks of the BLASes a TLAS's instances named
/// ([`REMAP_HLSL`]'s `g_used`, a `u32` per table slot equal to `stamp`
/// where found), copied into `readback`. Held by the list
/// ([`HostList::hold`]): read when it is reset after its last execution.
struct Feedback {
    stamp: u32,
    cap: u32,
    readback: Option<ID3D12Resource>,
    bucket: u64,
    /// The table the list was given at submission ([`BlasRefs::slots`]).
    table: Arc<Mutex<Option<Arc<BlasRefs>>>>,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Feedback {}

/// The slots of `marks` equal to `stamp`, as the keys `slots` names.
fn marked(marks: &[u32], stamp: u32, slots: &[u64]) -> Vec<u64> {
    marks
        .iter()
        .zip(slots)
        .filter(|&(&m, &k)| m == stamp && k != 0)
        .map(|(_, &k)| k)
        .collect()
}

impl Drop for Feedback {
    fn drop(&mut self) {
        let Some(mgr) = manager() else { return };
        let table = self.table.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut used = Vec::new();
        if let (Some(rb), Some(table)) = (&self.readback, &table) {
            let n = (self.cap as usize).min(table.slots.len());
            let mut ptr = std::ptr::null_mut();
            let range = D3D12_RANGE { Begin: 0, End: n * 4 };
            // SAFETY: a readback buffer of at least `cap` words, the list
            // that copied into it reset after its last execution.
            if unsafe { rb.Map(0, Some(&range), Some(&mut ptr)) }.is_ok() && !ptr.is_null() {
                // SAFETY: mapped above, `n` words.
                let marks = unsafe { std::slice::from_raw_parts(ptr.cast::<u32>(), n) };
                used = marked(marks, self.stamp, &table.slots);
                // SAFETY: mapped above; nothing written.
                unsafe { rb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
                LRU[5].fetch_add(1, Ordering::Relaxed);
            }
        } else {
            LRU[6].fetch_add(1, Ordering::Relaxed);
        }
        mgr.lru.lock().unwrap_or_else(|e| e.into_inner()).complete(self.stamp, used);
        drop(table);
        if let Some(rb) = self.readback.take()
            && let Some(over) = mgr.readbacks.lock().unwrap_or_else(|e| e.into_inner()).give(self.bucket, rb)
        {
            retire_resource(over);
        }
    }
}

/// The sanitised copies of one BLAS batch: pieces of [`LeasePool`] filled in
/// turn, 16-byte aligned.
#[derive(Default)]
struct Work {
    /// The piece being filled: its buffer, GPU address and size.
    piece: Option<(ID3D12Resource, u64, u64)>,
    used: u64,
    /// The pieces written since the last flush: made readable by the builds
    /// (`NON_PIXEL_SHADER_RESOURCE`) before them, unordered access again
    /// after.
    touched: Vec<ID3D12Resource>,
}

// ---------------------------------------------------------------------------
// Per-frame budget of BLAS work (#3706)
// ---------------------------------------------------------------------------

// #3706 (RTX 5070 Ti, 235 s): hitches of 0.46-3.7 s walking into newly
// streamed areas, with 14,763 builds and 2,319 rehydrates (11.3 s of CPU
// preparation); a 4070 Ti SUPER lost the device within 120 s. Thousands of
// builds in one submission can pass Windows' 2 s TDR. What a frame gives the
// card is bounded; the rest waits, in order of first request, for the next
// frames, and instances naming a structure that waits are masked (0) in the
// TLAS meanwhile.

/// Builds and rehydrates given per frame, at most, without
/// `VICTORY_HW_RT_BUILDS` ([`builds_per_frame`]). At least one is always
/// given, whatever its size, so nothing waits for ever. (64 since the lost
/// devices of 2026-12-03, in a list of some 500 builds: with the postbuild
/// sizes answered at once, the cap holds for nearly every build.)
const BUILDS_PER_FRAME: u32 = 64;

/// Postbuild requests (compacted or current size) answered when their build
/// was recorded, before it ran ([`HwRtManager::blas_work`]), since the start.
static ANSWERED_AT_ONCE: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_HW_RT_BUILDS=<n>` (1 to 4096; unset: [`BUILDS_PER_FRAME`]): the
/// builds and rehydrates given per frame, at most.
fn builds_per_frame() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| builds_per_frame_of(std::env::var("VICTORY_HW_RT_BUILDS").ok().as_deref()))
}

/// [`builds_per_frame`]'s value. Pure, for testing.
fn builds_per_frame_of(value: Option<&str>) -> u32 {
    value
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| (1..=4096).contains(n))
        .unwrap_or(BUILDS_PER_FRAME)
}
/// Bytes of their inputs (indices, vertices, boxes) per frame, at most.
const BUILD_BYTES_PER_FRAME: u64 = 64 << 20;
/// Refits per frame, at most: cheap each, but thousands still add up.
const REFITS_PER_FRAME: u32 = 2048;
/// One chunk of BLAS work (its own DRED marker): builds and input bytes.
const CHUNK_BUILDS: usize = 64;
const CHUNK_BYTES: u64 = 16 << 20;

/// What a BLAS request costs: builds and rehydrates share one budget.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BlasJob {
    Build,
    Rehydrate,
    Refit,
}

#[derive(Clone, Copy, Debug)]
struct Caps {
    builds: u32,
    bytes: u64,
    refits: u32,
}

/// The frame's caps ([`builds_per_frame`]).
fn caps() -> Caps {
    Caps { builds: builds_per_frame(), bytes: BUILD_BYTES_PER_FRAME, refits: REFITS_PER_FRAME }
}

/// What the current frame has given so far.
#[derive(Debug)]
struct Budget {
    caps: Caps,
    frame: u64,
    builds: u32,
    bytes: u64,
    refits: u32,
    deferred: u32,
}

impl Budget {
    fn new(caps: Caps) -> Self {
        Budget { caps, frame: u64::MAX, builds: 0, bytes: 0, refits: 0, deferred: 0 }
    }

    /// At `frame`: a new one starts afresh. The builds and deferrals of the
    /// frame that ended.
    fn roll(&mut self, frame: u64) -> Option<(u32, u32)> {
        if frame == self.frame {
            return None;
        }
        let ended = (self.frame != u64::MAX).then_some((self.builds, self.deferred));
        *self = Budget { frame, ..Budget::new(self.caps) };
        ended
    }

    /// Whether `job` of `bytes` of inputs fits, counted if so.
    fn admit(&mut self, job: BlasJob, bytes: u64) -> bool {
        let fits = match job {
            BlasJob::Refit => self.refits < self.caps.refits,
            _ => {
                self.builds == 0
                    || (self.builds < self.caps.builds && self.bytes.saturating_add(bytes) <= self.caps.bytes)
            }
        };
        if fits {
            self.force(job, bytes);
        }
        fits
    }

    /// Counted whether it fits or not.
    fn force(&mut self, job: BlasJob, bytes: u64) {
        if job == BlasJob::Refit {
            self.refits += 1;
        } else {
            self.builds += 1;
            self.bytes = self.bytes.saturating_add(bytes);
        }
    }
}

struct Waiting<T> {
    item: T,
    job: BlasJob,
    bytes: u64,
}

/// The CPU's BLAS preparation ([`STATS`] 12, microseconds) at the start of
/// the frame's structure work.
static PREP_AT_FRAME: AtomicU64 = AtomicU64::new(0);
/// The most BLAS preparation a frame is given before builds and rehydrates
/// wait for the next ([`prep_boxed`]), microseconds, without
/// `VICTORY_HW_RT_BOX_MS` ([`prep_box_us`]).
const PREP_BOX_US: u64 = 4000;
/// Requests that waited for the next frame because the frame's preparation
/// was past [`prep_box_us`], since the start: 0 at their request (the box
/// already full), 1 taken and put back inside a batch
/// (`HwRtManager::execute_blas_batch`).
static TIME_BOXED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `VICTORY_HW_RT_BOX_MS=<ms>` (0 to 1000, fractions taken; 0: no box; unset:
/// 4): the BLAS preparation a frame is given, microseconds (0: no box).
fn prep_box_us() -> u64 {
    static US: OnceLock<u64> = OnceLock::new();
    *US.get_or_init(|| prep_box_us_of(std::env::var("VICTORY_HW_RT_BOX_MS").ok().as_deref()))
}

/// [`prep_box_us`]'s value. Pure, for testing.
fn prep_box_us_of(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|ms| ms.is_finite() && (0.0..=1000.0).contains(ms))
        .map_or(PREP_BOX_US, |ms| (ms * 1000.0).round() as u64)
}

/// The frame's BLAS preparation so far, microseconds: the batches done
/// ([`STATS`] 12 since [`PREP_AT_FRAME`]) and `running` of the one under way.
fn prep_spent_us(running: std::time::Duration) -> u64 {
    STATS[12]
        .load(Ordering::Relaxed)
        .saturating_sub(PREP_AT_FRAME.load(Ordering::Relaxed))
        .saturating_add(running.as_micros() as u64)
}

/// Whether this frame's BLAS preparation is past [`prep_box_us`].
fn prep_boxed() -> bool {
    let most = prep_box_us();
    most != 0 && prep_spent_us(std::time::Duration::ZERO) > most
}

/// Requests waiting for a later frame, by destination, in order of first
/// request.
struct Backlog<T> {
    order: std::collections::VecDeque<u64>,
    items: HashMap<u64, Waiting<T>>,
}

impl<T> Backlog<T> {
    fn new() -> Self {
        Backlog { order: std::collections::VecDeque::new(), items: HashMap::new() }
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn contains(&self, key: u64) -> bool {
        self.items.contains_key(&key)
    }

    fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.order.iter().copied()
    }

    /// `item` waits; a newer request for the same destination replaces what
    /// waits there, at its first place. Whether it is new.
    fn push(&mut self, key: u64, item: T, job: BlasJob, bytes: u64) -> bool {
        if let Some(w) = self.items.get_mut(&key) {
            *w = Waiting { item, job, bytes };
            return false;
        }
        self.order.push_back(key);
        self.items.insert(key, Waiting { item, job, bytes });
        true
    }

    /// Hardware ray tracing: requests taken this frame and not prepared (the
    /// time box, [`prep_box_us`]) wait again, first, in their order; one
    /// whose destination has a newer request waiting is that one's.
    fn put_back(&mut self, back: Vec<(u64, T, BlasJob, u64)>) {
        for (key, item, job, bytes) in back.into_iter().rev() {
            if self.items.contains_key(&key) {
                continue;
            }
            self.order.push_front(key);
            self.items.insert(key, Waiting { item, job, bytes });
        }
    }

    fn remove(&mut self, key: u64) -> Option<(T, BlasJob, u64)> {
        let w = self.items.remove(&key)?;
        self.order.retain(|&k| k != key);
        Some((w.item, w.job, w.bytes))
    }

    /// Those that `budget` admits, oldest first. Builds (with rehydrates) and
    /// refits each stop at their first refused: none passes one older.
    fn take(&mut self, budget: &mut Budget) -> Vec<(u64, T, BlasJob)> {
        let mut out = Vec::new();
        let (mut builds_stopped, mut refits_stopped) = (false, false);
        let mut kept = std::collections::VecDeque::with_capacity(self.order.len());
        while let Some(key) = self.order.pop_front() {
            if builds_stopped && refits_stopped {
                kept.push_back(key);
                continue;
            }
            let (job, bytes) = match self.items.get(&key) {
                Some(w) => (w.job, w.bytes),
                None => continue,
            };
            let stopped = if job == BlasJob::Refit { &mut refits_stopped } else { &mut builds_stopped };
            if !*stopped && budget.admit(job, bytes) {
                if let Some(w) = self.items.remove(&key) {
                    out.push((key, w.item, job));
                }
            } else {
                *stopped = true;
                kept.push_back(key);
            }
        }
        self.order = kept;
        out
    }

    /// Keeps those whose destination `keep` says; how many went.
    fn retain(&mut self, keep: impl Fn(u64) -> bool) -> usize {
        let before = self.items.len();
        self.items.retain(|&k, _| keep(k));
        let items = &self.items;
        self.order.retain(|k| items.contains_key(k));
        before - self.items.len()
    }
}

/// `items` (their input bytes, in order) cut into chunks of at most `most`
/// and `most_bytes` (one alone may pass `most_bytes`).
fn chunks(bytes: &[u64], most: usize, most_bytes: u64) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut sum) = (0usize, 0u64);
    for (i, &b) in bytes.iter().enumerate() {
        if i > start && (i - start >= most || sum.saturating_add(b) > most_bytes) {
            out.push(start..i);
            start = i;
            sum = 0;
        }
        sum = sum.saturating_add(b);
    }
    if start < bytes.len() {
        out.push(start..bytes.len());
    }
    out
}

/// Bytes a BLAS request reads: its indices, vertices and boxes.
fn input_bytes(b: &OwnedBuild) -> u64 {
    b.geometries
        .iter()
        .map(|g| match *g {
            OwnedGeometry::Triangles { index_format, index_count, vertex_format, vertex_count, vertex_stride, .. } => {
                let index = match pc_index_format(index_format) {
                    DXGI_FORMAT_R16_UINT => 2,
                    _ => 4,
                };
                let stride = if vertex_format == TITLE_QUANT24_VFMT { 12 } else { (vertex_stride & 0x7FFF).max(12) };
                u64::from(index_count)
                    .saturating_mul(index)
                    .saturating_add(u64::from(vertex_count).saturating_mul(stride))
            }
            OwnedGeometry::Aabbs { count, stride, .. } => count.saturating_mul(stride.max(24)),
        })
        .fold(0u64, u64::saturating_add)
}

/// The waiting requests and the frame's budget.
struct BlasQueue {
    budget: Budget,
    waiting: Backlog<OwnedBuild>,
}

/// The budget, since the start: 0 builds deferred, 1 rehydrates deferred,
/// 2 refits deferred, 3 frames that began with requests waiting, 4 chunks,
/// 5 given past the budget (with postbuild info, or a copy's source); since
/// the last line: 6 the most builds and rehydrates a frame gave, 7 the most
/// a frame deferred, 8 the most waiting at once; 9 instances masked for a
/// BLAS not built yet at the last line (the card's count).
static BUDGET: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// The remap table ([`REMAP_HLSL`]) of `cap` (a power of two) slots: `live`
/// (console BLAS, host BLAS) by linear probing, those in `waiting` with host
/// address 0 (the shader masks their instances: a brief miss, never a stale
/// structure). The places in `live` of the BLASes the table names.
#[cfg(test)]
fn table_entries<S: std::hash::BuildHasher + Default>(
    cap: u32,
    live: &[(u64, u64)],
    waiting: &std::collections::HashSet<u64, S>,
) -> (Vec<[u64; 2]>, Vec<usize>) {
    let (mut entries, mut named) = (Vec::new(), Vec::new());
    let mut known: std::collections::HashSet<u64, S> = std::collections::HashSet::default();
    table_entries_into(cap, live, waiting, &mut known, &mut entries, &mut named);
    (entries, named)
}

/// The console BLAS addresses of the remap table's making ([`table_entries_into`]),
/// by [`crate::host::AddressHash`]: SipHash over every BLAS at each making
/// was most of "BLAS table rebuilt" (round 11's profile: 4.3 % of the
/// submitting thread at the scene load).
type KeySet = std::collections::HashSet<u64, std::hash::BuildHasherDefault<crate::host::AddressHash>>;

/// `VICTORY_HW_RT_TABLE_KEEP=0`: the remap table is made as before round 13,
/// its sets (SipHash) and vectors new at each making. Else (the default) they
/// are kept between makings ([`TableScratch`]) and hashed by
/// [`crate::host::AddressHash`]. The table holds the same keys either way.
fn table_keep() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_TABLE_KEEP").is_none_or(|v| v != "0"))
}

/// What the remap table's making uses and keeps for the next one
/// ([`table_keep`]): the sets, the live pairs, the table the last making
/// replaced (its memory filled anew), the places named.
#[derive(Default)]
struct TableScratch {
    waiting: KeySet,
    known: KeySet,
    live: Vec<(u64, u64)>,
    spare: Vec<[u64; 2]>,
    named: Vec<usize>,
}

/// [`table_entries`] into `entries` (made `cap` slots, all empty first) and
/// `named` (cleared first); `known` is the room for the keys of `live`.
fn table_entries_into<S: std::hash::BuildHasher>(
    cap: u32,
    live: &[(u64, u64)],
    waiting: &std::collections::HashSet<u64, S>,
    known: &mut std::collections::HashSet<u64, S>,
    entries: &mut Vec<[u64; 2]>,
    named: &mut Vec<usize>,
) {
    entries.clear();
    entries.resize(cap as usize, [0u64, 0u64]);
    named.clear();
    let mask = (cap - 1) as usize;
    let limit = (cap as usize * 3) / 4;
    let mut inserted = 0usize;
    let mut put = |entries: &mut Vec<[u64; 2]>, key: u64, host: u64| -> bool {
        if inserted >= limit {
            return false;
        }
        let mut slot = (hash_u64(key) as usize) & mask;
        for _ in 0..64 {
            if entries[slot][0] == 0 {
                entries[slot] = [key, host];
                inserted += 1;
                return true;
            }
            slot = (slot + 1) & mask;
        }
        false
    };
    for (i, &(key, host)) in live.iter().enumerate() {
        if key == 0 {
            continue;
        }
        if waiting.contains(&key) {
            put(entries, key, 0);
        } else if put(entries, key, host) {
            named.push(i);
        }
    }
    if !waiting.is_empty() {
        known.clear();
        known.extend(live.iter().map(|&(k, _)| k));
        for &key in waiting {
            if key != 0 && !known.contains(&key) {
                put(entries, key, 0);
            }
        }
    }
}

/// What [`REMAP_HLSL`] finds for console BLAS `key` in `entries`.
#[cfg(test)]
#[derive(PartialEq, Eq, Debug)]
enum Remap {
    Host(u64),
    NotReady,
    Missing,
}

#[cfg(test)]
fn remap_lookup(entries: &[[u64; 2]], key: u64) -> Remap {
    let mask = entries.len() - 1;
    let slot = (hash_u64(key) as usize) & mask;
    for step in 0..64 {
        let e = entries[(slot + step) & mask];
        if e[0] == 0 {
            break;
        }
        if e[0] == key {
            return if e[1] != 0 { Remap::Host(e[1]) } else { Remap::NotReady };
        }
    }
    Remap::Missing
}

// ---------------------------------------------------------------------------
// GPU instance-VA remap compute shader (`console_blas_va -> host_blas_va`)
// ---------------------------------------------------------------------------

/// Remaps `D3D12_RAYTRACING_INSTANCE_DESC::AccelerationStructure` (+0x38)
/// from console BLAS GPU VA to host DXR BLAS GPU VA via a power-of-2 linear
/// probing hash table. Missing/zero BLASes get `InstanceMask = 0` and VA = 0
/// so hardware traversal cleanly skips them without page faulting.
const REMAP_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1), UAV(u2)"

cbuffer Params : register(b0) {
    uint num_instances;
    uint table_mask;
    uint src_bias;
    // This build's mark (never 0) in `g_used`, a word per table slot.
    uint stamp;
};
ByteAddressBuffer g_src : register(t0);
ByteAddressBuffer g_table : register(t1);
RWByteAddressBuffer g_dst : register(u0);
RWByteAddressBuffer g_stats : register(u1);
RWByteAddressBuffer g_used : register(u2);

uint hash_u64(uint lo, uint hi) {
    uint h = lo ^ (hi * 0x9e3779b9u);
    h ^= h >> 16;
    h *= 0x85ebca6bu;
    h ^= h >> 13;
    h *= 0xc2b2ae35u;
    h ^= h >> 16;
    return h;
}

groupshared uint gs_matched;

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void remap(uint3 tid : SV_DispatchThreadID, uint gtid : SV_GroupIndex) {
    if (gtid == 0) {
        gs_matched = 0;
    }
    GroupMemoryBarrierWithGroupSync();

    uint idx = tid.x;
    if (idx < num_instances) {
        uint src_off = src_bias + idx * 64;
        uint dst_off = idx * 64;

        uint4 d0 = g_src.Load4(src_off + 0);
        uint4 d1 = g_src.Load4(src_off + 16);
        uint4 d2 = g_src.Load4(src_off + 32);
        uint4 d3 = g_src.Load4(src_off + 48);

        uint c_lo = d3.z;
        uint c_hi = d3.w;
        uint h_lo = 0;
        uint h_hi = 0;
        bool found = false;
        bool not_ready = false;
        // A transform with a value not finite (all exponent bits set): the
        // instance is masked, never given to the build.
        uint4 e0 = d0 & 0x7F800000u;
        uint4 e1 = d1 & 0x7F800000u;
        uint4 e2 = d2 & 0x7F800000u;
        bool nonfinite_tx = any(e0 == 0x7F800000u) || any(e1 == 0x7F800000u) || any(e2 == 0x7F800000u);
        // Hardware ray tracing: or past the bound of a geometry's transform
        // (TX_MOST_LINEAR in the 3x3, TX_MOST_TRANSLATION the translation).
        float4 m0 = abs(asfloat(d0));
        float4 m1 = abs(asfloat(d1));
        float4 m2 = abs(asfloat(d2));
        bool far_tx = !nonfinite_tx
            && (any(m0.xyz > 1e6) || any(m1.xyz > 1e6) || any(m2.xyz > 1e6)
                || m0.w > 1e7 || m1.w > 1e7 || m2.w > 1e7);
        bool bad = nonfinite_tx || far_tx;

        if (nonfinite_tx) {
            uint nonfinite;
            g_stats.InterlockedAdd(20, 1, nonfinite);
        } else if (far_tx) {
            uint far_seen;
            g_stats.InterlockedAdd(32, 1, far_seen);
        } else if ((c_lo | c_hi) != 0) {
            uint slot = hash_u64(c_lo, c_hi) & table_mask;
            // Probe up to 64 slots (table load factor <= 0.5).
            [loop]
            for (uint step = 0; step < 64; ++step) {
                uint at = (slot + step) & table_mask;
                uint4 entry = g_table.Load4(at * 16);
                if ((entry.x | entry.y) == 0) {
                    break;
                }
                if (entry.x == c_lo && entry.y == c_hi) {
                    // Named by an instance (built, waiting or evicted): the
                    // LRU's mark, read back once the list has run.
                    g_used.Store(at * 4, stamp);
                    h_lo = entry.z;
                    h_hi = entry.w;
                    // Host address 0: its build waits for a later frame
                    // (the per-frame budget): masked meanwhile.
                    found = (h_lo | h_hi) != 0;
                    not_ready = !found;
                    break;
                }
            }
        }

        if (found) {
            d3.z = h_lo;
            d3.w = h_hi;
            uint dummy;
            InterlockedAdd(gs_matched, 1, dummy);
        } else {
            // Mask off InstanceMask (high 8 bits of dword 12 = d3.x) and clear VA.
            d3.x &= 0x00FFFFFFu;
            d3.z = 0;
            d3.w = 0;
            if (bad) {
                // (Hardware ray tracing: the build is given no value not
                // finite or past the bound, even of an instance it skips.)
                d0 = uint4(asuint(1.0f), 0, 0, 0);
                d1 = uint4(0, asuint(1.0f), 0, 0);
                d2 = uint4(0, 0, asuint(1.0f), 0);
            }
            if (not_ready) {
                uint seen;
                g_stats.InterlockedAdd(16, 1, seen);
            } else if (!bad && (c_lo | c_hi) != 0) {
                uint prev;
                g_stats.InterlockedAdd(4, 1, prev);
                if (prev == 0) {
                    g_stats.Store2(8, uint2(c_lo, c_hi));
                }
            }
        }

        g_dst.Store4(dst_off + 0, d0);
        g_dst.Store4(dst_off + 16, d1);
        g_dst.Store4(dst_off + 32, d2);
        g_dst.Store4(dst_off + 48, d3);
    }

    GroupMemoryBarrierWithGroupSync();
    if (gtid == 0 && gs_matched != 0) {
        uint dummy;
        g_stats.InterlockedAdd(0, gs_matched, dummy);
    }
}
"#;

#[inline]
fn hash_u64(va: u64) -> u32 {
    let lo = va as u32;
    let hi = (va >> 32) as u32;
    let mut h = lo ^ hi.wrapping_mul(0x9e37_79b9);
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

// ---------------------------------------------------------------------------
// Host DXR Acceleration Structure Manager
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AsKind {
    Blas,
    Tlas,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum GeomKey {
    Triangles {
        flags: i32,
        has_transform: bool,
        index_format: i32,
        vertex_format: i32,
        index_count: u32,
        vertex_count: u32,
        /// The title's index buffer (0 without one): the topology must be
        /// the same under a DXR 1.1 `PERFORM_UPDATE` refit. The host's copy
        /// moves at every build (`clamp_ib`), the title's buffer does not.
        index_buffer: u64,
    },
    Aabbs {
        flags: i32,
        count: u64,
    },
}

/// `topology`: the title's index buffer of each geometry ([`GeomKey`]).
fn geom_keys_from_descs(geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC], topology: &[u64]) -> Vec<GeomKey> {
    geoms
        .iter()
        .zip(topology)
        .map(|(g, &index_buffer)| {
            if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                // SAFETY: `Type == TRIANGLES`.
                let tri = unsafe { &g.Anonymous.Triangles };
                GeomKey::Triangles {
                    flags: g.Flags.0,
                    has_transform: tri.Transform3x4 != 0,
                    index_format: tri.IndexFormat.0,
                    vertex_format: tri.VertexFormat.0,
                    index_count: tri.IndexCount,
                    vertex_count: tri.VertexCount,
                    index_buffer,
                }
            } else {
                // SAFETY: `Type == PROCEDURAL_PRIMITIVE_AABBS`.
                let aabb = unsafe { &g.Anonymous.AABBs };
                GeomKey::Aabbs {
                    flags: g.Flags.0,
                    count: aabb.AABBCount,
                }
            }
        })
        .collect()
}

struct PreparedBlas<'a> {
    dest_va: u64,
    source_va: u64,
    was_update_req: bool,
    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    /// The title's index buffer of each geometry ([`GeomKey`]).
    topology: Vec<u64>,
    patches: Vec<(usize, u8)>,
    postbuild: &'a [(u64, u32)],
    /// A request that waited for a later frame ([`Backlog`]): built into a
    /// buffer of its own, never in place, so a TLAS built since that names
    /// the structure keeps a valid one (`prev` covers the gap).
    fresh: bool,
    /// `VICTORY_HW_RT_CHECK=1`: each geometry's inputs ([`check_inputs_text`]);
    /// empty without it.
    inputs: String,
}

struct ReadyBlas<'a> {
    /// As [`PreparedBlas::inputs`].
    inputs: String,
    /// The title's address of the structure (its key) and of the source
    /// it was asked from (0: none), for the markers and the trail.
    key: u64,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    source_key: u64,
    was_update_req: bool,
    is_refit: bool,
    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    dest_as: Arc<HostAs>,
    src_as: Option<Arc<HostAs>>,
    source_gpu_va: u64,
    scratch_off: u64,
    postbuild: &'a [(u64, u32)],
}

struct HostAs {
    kind: AsKind,
    /// Its range of a block of structures (or a buffer of its own).
    buffer: Arc<Placed>,
    gpu_va: u64,
    size: u64,
    allow_update: bool,
    base_flags: i32,
    update_scratch: u64,
    geom_keys: Vec<GeomKey>,
    num_descs: u32,
    /// A TLAS: the BLASes its last build may name ([`BlasRefs`]).
    /// Shared with the dispatches that trace it ([`tlas_gpu_va`]): what its
    /// buffer names stays until the last of them is reset, though the TLAS
    /// is let go or replaced at its address before they run.
    refs: Arc<TlasRefs>,
    /// A BLAS: its bytes in the budget's ledger ([`BlasMemory`]).
    memory: Option<Arc<BlasMemory>>,
    /// Hardware ray tracing: set when a list that builds it is submitted
    /// ([`HwRtManager::built_at_submission`]). Until then the readers at
    /// submission (the remap table) and the dispatches never name it: a
    /// list submitted before the one that builds it would run over memory
    /// never built.
    built: AtomicBool,
    /// The structure it replaced at its address, while it is not built:
    /// what those readers name meanwhile (if that one was built).
    prev: Mutex<Option<Arc<HostAs>>>,
}

impl HostAs {
    /// What may be named for it now: itself once built, else the structure
    /// it replaced if that was built.
    fn ready(&self) -> Ready<'_> {
        if self.built.load(Ordering::Acquire) {
            return Ready::Itself(self);
        }
        match self.prev.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(prev) if prev.built.load(Ordering::Acquire) => Ready::Before(prev.clone()),
            _ => Ready::Nothing,
        }
    }
}

/// The marker of one BLAS build (diagnostics, `VICTORY_D3D12_DRED=1`): what
/// it is, its key and source, flags, buffers, and its first geometries;
/// with `VICTORY_HW_RT_CHECK=1` each geometry's inputs as well, and the
/// record of the last builds ([`BUILD_RING`]).
fn blas_marker(r: &ReadyBlas<'_>, scratch_base: u64) -> String {
    use std::fmt::Write;
    let kind = if r.is_refit {
        "refit"
    } else if r.was_update_req {
        "build (refit asked)"
    } else {
        "build"
    };
    let mut text = format!(
        "hardware RT: BLAS {kind} {:#x} into {:#x} ({} KB), source {:#x} at {:#x}, flags {:#x}, scratch {:#x}, {} geometries",
        r.key,
        r.dest_as.gpu_va,
        r.dest_as.size >> 10,
        r.source_key,
        r.source_gpu_va,
        r.flags.0,
        scratch_base + r.scratch_off,
        r.geoms.len()
    );
    for g in r.geoms.iter().take(4) {
        let _ = write!(text, "; {}", geometry_desc_text(g));
    }
    if r.geoms.len() > 4 {
        text.push_str("; ...");
    }
    if !r.inputs.is_empty() {
        let _ = write!(text, "; inputs: {}", r.inputs);
    }
    text
}

/// A geometry as a build is given it, for markers and checks.
fn geometry_desc_text(g: &D3D12_RAYTRACING_GEOMETRY_DESC) -> String {
    if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
        // SAFETY: the union's member of this type.
        let t = unsafe { &g.Anonymous.Triangles };
        format!(
            "tris v {} fmt {} at {:#x} stride {}, i {} fmt {} at {:#x}, tx {:#x}",
            t.VertexCount,
            t.VertexFormat.0,
            t.VertexBuffer.StartAddress,
            t.VertexBuffer.StrideInBytes,
            t.IndexCount,
            t.IndexFormat.0,
            t.IndexBuffer,
            t.Transform3x4
        )
    } else {
        // SAFETY: as above.
        let a = unsafe { &g.Anonymous.AABBs };
        format!("boxes {} at {:#x} stride {}", a.AABBCount, a.AABBs.StartAddress, a.AABBs.StrideInBytes)
    }
}

/// `VICTORY_HW_RT_CHECK=1` (off by default): hardware ray tracing checks what
/// it records. Every BLAS build is checked on the CPU against what DXR asks
/// of its inputs ([`build_problem`]; one that fails is not recorded, its
/// structure masked, and logged), BLAS builds go one at a time with a
/// barrier between (a lost device's breadcrumbs then name one build), and
/// at submission every BLAS a TLAS's table names is checked built and alive
/// (one that is not is masked, and counted).
fn check_mode() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_CHECK").is_some_and(|v| v == "1"))
}

/// `VICTORY_HW_RT_WAVE=<n>` (1 to 1024; unset: 16): the most BLAS builds
/// recorded between two barriers. The lost devices of 2026-12-03 stopped in
/// a wave of some 64 builds; fewer at once bound what one bad build can take
/// with it, for a barrier every `n` builds.
fn wave_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| wave_most_of(std::env::var("VICTORY_HW_RT_WAVE").ok().as_deref()))
}

/// [`wave_most`]'s value. Pure, for testing.
fn wave_most_of(value: Option<&str>) -> usize {
    value.and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| (1..=1024).contains(n)).unwrap_or(16)
}

/// `VICTORY_HW_RT_CHECK=1`: the last BLAS builds recorded, newest last, each
/// with its inputs ([`blas_marker`] with [`check_inputs_text`]): said when
/// the host device goes ([`removal_text`]), in the release build too. With
/// check mode one build goes between two barriers, so the build a lost
/// device stopped in is among the newest. Empty without check mode.
static BUILD_RING: Mutex<std::collections::VecDeque<(u64, String)>> = Mutex::new(std::collections::VecDeque::new());
/// The entries [`BUILD_RING`] keeps.
const BUILD_RING_MOST: usize = 24;

/// What hardware ray tracing has to say when the host device went: the last
/// builds' inputs of check mode (nothing without it).
pub(crate) fn removal_text() -> String {
    use std::fmt::Write;
    let ring = BUILD_RING.lock().unwrap_or_else(|e| e.into_inner());
    if ring.is_empty() {
        return String::new();
    }
    let now = crate::host::now_us();
    let mut text = format!("; hardware RT check mode, the last {} BLAS builds recorded, newest last:", ring.len());
    for (at, what) in ring.iter() {
        let _ = write!(text, "\n  {:.1} ms before: {what}", now.saturating_sub(*at) as f64 / 1000.0);
    }
    text
}

/// What [`check_mode`] found, since the start: 0 BLAS builds not recorded,
/// 1 BLASes masked at submission (named, not built or let go).
static CHECKED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Builds of one BLAS wave whose structure ranges overlapped without being
/// the same structure ([`ranges_overlap`] in `flush_blas_waves`): the
/// arena gave ranges that are not disjoint. Split into waves of their own.
static WAVE_OVERLAPS: AtomicU64 = AtomicU64::new(0);

/// Whether the host ranges `(address, bytes)` share a byte.
fn ranges_overlap(a: (u64, u64), b: (u64, u64)) -> bool {
    a.1 > 0 && b.1 > 0 && a.0 < b.0.saturating_add(b.1) && b.0 < a.0.saturating_add(a.1)
}

/// Counts (and says, the first eight times) a wave overlap of BLAS `key`'s
/// range `mine` with `theirs`.
fn wave_overlap(key: u64, what: &str, mine: (u64, u64), theirs: (u64, u64)) {
    let n = WAVE_OVERLAPS.fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        tracing::warn!(
            "hardware RT: BLAS {key:#x}'s range {:#x}+{:#x} overlaps {what} {:#x}+{:#x} (not the same structure)",
            mine.0,
            mine.1,
            theirs.0,
            theirs.1
        );
    }
    crate::host::trail(|| format!("hardware RT: BLAS {key:#x} range {:#x}+{:#x} overlaps {:#x}+{:#x}", mine.0, mine.1, theirs.0, theirs.1));
}

/// Why DXR would not take a BLAS build as given (`None`: nothing found):
/// the destination, scratch and source as DXR asks them (256-byte aligned,
/// set, big enough; a refit's source built), and each geometry's counts,
/// formats, addresses and alignments.
#[allow(clippy::too_many_arguments)]
fn build_problem(
    dest: u64,
    dest_size: u64,
    need: u64,
    scratch: u64,
    refit: bool,
    source: u64,
    source_built: bool,
    geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC],
) -> Option<String> {
    if dest == 0 || !dest.is_multiple_of(256) {
        return Some(format!("destination {dest:#x} not set or not 256-byte aligned"));
    }
    if dest_size < need {
        return Some(format!("destination {dest_size} bytes, {need} needed"));
    }
    if scratch == 0 || !scratch.is_multiple_of(256) {
        return Some(format!("scratch {scratch:#x} not set or not 256-byte aligned"));
    }
    if refit && (source == 0 || !source.is_multiple_of(256) || !source_built) {
        return Some(format!("refit from {source:#x}: not set, not aligned or not built"));
    }
    if geoms.is_empty() {
        return Some("no geometry".to_string());
    }
    for (i, g) in geoms.iter().enumerate() {
        let bad = |why: &str| Some(format!("geometry {i} ({}): {why}", geometry_desc_text(g)));
        if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
            // SAFETY: the union's member of this type.
            let t = unsafe { &g.Anonymous.Triangles };
            let Some(align) = dxr_vertex_align(t.VertexFormat) else {
                return bad("vertex format not taken");
            };
            if t.VertexCount == 0 || t.VertexBuffer.StartAddress == 0 {
                return bad("no vertices");
            }
            if !t.VertexBuffer.StartAddress.is_multiple_of(align) || !t.VertexBuffer.StrideInBytes.is_multiple_of(align) {
                return bad("vertices not aligned");
            }
            if t.Transform3x4 != 0 && !t.Transform3x4.is_multiple_of(16) {
                return bad("transform not 16-byte aligned");
            }
            match t.IndexFormat {
                DXGI_FORMAT_UNKNOWN => {
                    if t.IndexCount != 0 || t.IndexBuffer != 0 || !t.VertexCount.is_multiple_of(3) {
                        return bad("no index format, yet indices or a vertex count not of whole triangles");
                    }
                }
                DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT => {
                    let size = if t.IndexFormat == DXGI_FORMAT_R16_UINT { 2 } else { 4 };
                    if t.IndexCount == 0 || !t.IndexCount.is_multiple_of(3) || t.IndexBuffer == 0 {
                        return bad("indices not of whole triangles");
                    }
                    if !t.IndexBuffer.is_multiple_of(size) {
                        return bad("indices not aligned");
                    }
                }
                _ => return bad("index format not taken"),
            }
        } else {
            // SAFETY: as above.
            let a = unsafe { &g.Anonymous.AABBs };
            if a.AABBCount == 0 || a.AABBs.StartAddress == 0 {
                return bad("no boxes");
            }
            if !a.AABBs.StartAddress.is_multiple_of(8) || a.AABBs.StrideInBytes < 24 || !a.AABBs.StrideInBytes.is_multiple_of(8) {
                return bad("boxes not aligned");
            }
        }
    }
    None
}

/// The BLASes a TLAS's last build may name ([`BlasRefs`]), in a cell its
/// [`HostAs`] shares with the dispatches that trace it (held by their lists
/// until reset, after their last execution). A dispatch traces what the
/// buffer holds when it runs, which may be a build submitted after its own
/// translation; the cell always has that build's BLASes (an earlier set is
/// retired when replaced, past the submissions that could still trace it).
/// So a TLAS let go at its address (grown, evicted, replaced by one built
/// later) never has its BLASes freed under a dispatch still to run.
#[derive(Default)]
struct TlasRefs(Mutex<Option<Arc<BlasRefs>>>);

impl Drop for TlasRefs {
    fn drop(&mut self) {
        if let Some(refs) = self.0.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            retire(refs);
        }
    }
}

/// [`HostAs::ready`].
enum Ready<'a> {
    Itself(&'a HostAs),
    Before(Arc<HostAs>),
    Nothing,
}

/// Structures not built yet when named ([`HostAs::built`]): 0 BLASes masked
/// in the last remap table rebuilt and 1 BLASes whose previous structure it
/// named instead; since the start: 2 dispatches given a TLAS's previous
/// structure, 3 given the empty TLAS in place of one not built yet, 4 refits
/// made full builds because their source was not built yet.
static NOT_BUILT: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for HostAs {}
// SAFETY: as above.
unsafe impl Sync for HostAs {}

impl Drop for HostAs {
    fn drop(&mut self) {
        STATS[14].fetch_sub(self.size, Ordering::Relaxed);
        // Defer GPU resource release past in-flight submissions; a BLAS's
        // bytes are counted freed then too.
        match self.memory.take() {
            Some(memory) => retire((self.buffer.clone(), memory)),
            None => retire(self.buffer.clone()),
        }
        // (`refs` goes with the last holder, `TlasRefs`'s drop.)
    }
}

struct ScratchPool {
    postbuild: ID3D12Resource,
    stats: ID3D12Resource,
    stats_rb: Option<(ID3D12Resource, *const u32)>,
}

// SAFETY: D3D12 resources and persistently mapped readback pointer are
// free-threaded; accessed under `Mutex`.
unsafe impl Send for ScratchPool {}

/// CPU-cached linear-probing BLAS remap hash table (`console_va -> host_va`).
/// Rebuilt in cached RAM only when `as_map_version` changes, then copied
/// sequentially (write-only) into each TLAS upload buffer with zero WC reads.
#[derive(Default)]
struct CachedBlasTable {
    version: u64,
    cap: u32,
    entries: Vec<[u64; 2]>,
    /// The buffers of the BLASes in `entries`.
    refs: Option<Arc<BlasRefs>>,
    /// Kept for the next making ([`table_keep`]).
    scratch: TableScratch,
}

/// A decoded input of the title's in a host `UPLOAD` buffer of its own
/// (`cached_decode`): a meshlet index buffer (`icount` indices) or a quant24
/// vertex buffer (`icount` vertices).
struct DecodedIb {
    /// Its range of a block of decoded inputs (or a buffer of its own).
    buffer: Arc<Placed>,
    gpu_va: u64,
    icount: u32,
    /// What it was decoded from.
    print: Print,
    /// Its buffer's bytes ([`DECODED_BYTES`]).
    bytes: u64,
}

impl DecodedIb {
    fn new(buffer: Arc<Placed>, gpu_va: u64, icount: u32, print: Print, bytes: u64) -> Self {
        DECODED_BYTES.fetch_add(bytes, Ordering::Relaxed);
        DecodedIb { buffer, gpu_va, icount, print, bytes }
    }
}


/// Bytes of decoded inputs cached (`UPLOAD` heap: the PC's memory).
static DECODED_BYTES: AtomicU64 = AtomicU64::new(0);
/// Past this, every cached decode goes ([`DECODE`] 4).
const DECODED_MOST: u64 = 768 << 20;

/// The decode caches since the start: 0 meshlet index buffers and 1 quant24
/// vertex buffers served from the cache, 2 found changed (decoded again), 3
/// found no longer there (given inactive), 4 times the caches went past
/// [`DECODED_MOST`] (emptied).
static DECODE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// The CPU's TLAS work at translation since the start, microseconds: 0 the
/// instances' host copy (found and brought up to date), 1 the memory for
/// the remap (instances, marks, read-back, table).
static TLAS_CPU: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The CPU's structure work since the start, microseconds and counts: 0
/// preparing geometries (reading, decoding, host copies, the sanitising
/// copies' commands), 1 making buffers (structures and decoded inputs) and 2
/// how many, 3 size queries of BLAS builds and 4 how many, 5 BLAS tables
/// rebuilt (at submission) and 6 how many, 7 BLAS tables copied (at
/// submission), 8 (hardware ray tracing) taking ranges of blocks for
/// structures and decoded inputs, the buffers made meanwhile included.
/// (1 and 2: every buffer made on the preparing thread, [`made_here`].)
static CPU: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for DecodedIb {}
// SAFETY: as above.
unsafe impl Sync for DecodedIb {}

impl Drop for DecodedIb {
    fn drop(&mut self) {
        DECODED_BYTES.fetch_sub(self.bytes, Ordering::Relaxed);
        retire(self.buffer.clone());
    }
}

struct HwRtManager {
    device: ID3D12Device,
    device5: ID3D12Device5,
    remap_root: ID3D12RootSignature,
    remap_pso: ID3D12PipelineState,
    /// `SANITIZE_HLSL`: its root signature, `clamp_ib`, `copy_vb`, `copy_aabb`.
    sanitize_root: ID3D12RootSignature,
    clamp_ib_pso: ID3D12PipelineState,
    copy_vb_pso: ID3D12PipelineState,
    copy_aabb_pso: ID3D12PipelineState,
    /// Three NaN vertices (at 0) and a NaN box (at 64): what a geometry that
    /// cannot be given is built from, inactive, in its place.
    inactive: ID3D12Resource,
    leases: Mutex<LeasePool<ID3D12Resource>>,
    /// Hardware ray tracing: structures (BLAS and TLAS) and decoded inputs
    /// cut from blocks made ahead ([`blocks`]).
    structures: Blocks,
    inputs: Blocks,
    empty_tlas: Arc<HostAs>,
    as_map: RwLock<HashMap<u64, Arc<HostAs>>>,
    /// Monotonically incremented whenever a BLAS `console_va -> host_va`
    /// mapping is inserted, replaced with a new GPU VA, copied, or evicted.
    as_map_version: AtomicU64,
    blas_table: Mutex<CachedBlasTable>,
    /// Cache of decoded title meshlet index buffers (`(ib_va, icount, vcount, flip)` -> UPLOAD buffer).
    /// Skinned dynamic BLAS updates reuse the same immutable meshlet IB every frame.
    decoded_ibs: RwLock<HashMap<(u64, u32, u32, bool), Arc<DecodedIb>>>,
    /// Cache of decoded quant24 vertex buffers (`(vb_va, vcount, stride)`)
    /// for BLASes built or refitted again (`cached_decode`).
    decoded_vbs: RwLock<HashMap<(u64, u32, u64), Arc<DecodedIb>>>,
    /// Size queries of TLAS builds, by instance count and flags.
    tlas_sizes: Mutex<HashMap<(u32, i32), D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO>>,
    /// Cache of scanned `max_idx` for standard (non-meshlet) index buffers so
    /// per-frame dynamic BLAS updates skip `VirtualQuery` + linear CPU scans.
    /// Only a hint for widening `VertexCount`: every build's indices are
    /// clamped on the card against the count given (`clamp_ib`).
    validated_ibs: RwLock<HashMap<(u64, u32, i32), u32>>,
    pool: Mutex<ScratchPool>,
    /// BLAS requests past the frame's budget (#3706). Lock order:
    /// `blas_table`, this, `as_map`.
    queue: Mutex<BlasQueue>,
    /// The BLAS budget's LRU (#3706). Lock order: `blas_table`, `queue`,
    /// this, `as_map`.
    lru: Mutex<BlasLru>,
    /// Readback buffers for the TLASes' marks ([`Feedback`]).
    readbacks: Mutex<LeasePool<ID3D12Resource>>,
    /// The BLAS budget in bytes and the frame it was looked at.
    blas_budget: Mutex<(u64, u64)>,
}

// SAFETY: D3D12 devices, roots, PSOs and synchronized maps are free-threaded.
unsafe impl Send for HwRtManager {}
// SAFETY: as above.
unsafe impl Sync for HwRtManager {}

static STATS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
// 0: blas_builds, 1: blas_refits, 2: tlas_builds, 3: rehydrates, 4: copies,
// 5: evictions, 6: tlas_hits, 7: tlas_misses, 8: decoded_quant24_vbs,
// 9: decoded_meshlet_ibs, 10: blas_update_fallbacks, 11: blas_waves,
// 12: blas_prep_us, 13: tlas_prep_us,
// (ours) 14: bytes of host structures alive, 15: bytes decoded (quant24
// vertices, meshlet indices)

/// What the builds were given since the start (#3706): 0 index buffers
/// clamped on the card, 1 vertex buffers sanitised on the card, 2 geometries
/// given inactive in their place, 3 geometries whose `VertexCount` stays
/// below an index the CPU saw (those triangles degenerate), 4 pieces of
/// scratch/instance/copy memory made, 5 their bytes, 6 box geometries
/// sanitised on the card (`copy_aabb`), 7 half-float vertex buffers made
/// 32-bit floats and sanitised (`copy_vb`).
static SANITY: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Compute programs with traversal loops, as their translations come (from
/// the translator or the shader cache): all lifted, some, none.
static PROGRAMS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Their dispatches since the last report line: all lifted, some, none.
static DISPATCHES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// 0: every loop lifted, 1: some, 2: none; `None` without loops.
fn lift_class(q: &victory_shader::emit::RayQueries) -> Option<usize> {
    let (found, lifted) = (q.found(), q.lifted());
    (found > 0).then_some(if lifted == found { 0 } else if lifted > 0 { 1 } else { 2 })
}

/// A compute program's translation is there (`crate::pipeline`): one line
/// for one with traversal loops, how many of them run on the card's ray
/// tracing hardware and why the first that does not.
pub(crate) fn note_program(container: &[u8], q: &victory_shader::emit::RayQueries) {
    if !requested() {
        return;
    }
    let Some(class) = lift_class(q) else { return };
    // (each program once, however many pipelines it is in)
    let key = victory_shader::emit::rq_program_key(container);
    {
        static SEEN: Mutex<Option<std::collections::HashSet<u32>>> = Mutex::new(None);
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.get_or_insert_with(Default::default).insert(key) {
            return;
        }
    }
    PROGRAMS[class].fetch_add(1, Ordering::Relaxed);
    // A loop not lifted is never silent: what it does instead is said.
    let left = if class == 0 {
        "none"
    } else if beside() {
        "the loops not lifted walk the title's structures in software"
    } else {
        "the loops not lifted miss every ray (no console structure is built)"
    };
    let name = victory_shader::emit::program_name(container);
    let text = format!(
        "hardware RT: program {name} {key:08x}: ray queries lifted {} of {} (bvh64 {}/{}, bvh32 {}/{}); first not lifted: {}; {left}",
        q.lifted(),
        q.found(),
        q.lifted[0],
        q.found[0],
        q.lifted[1],
        q.found[1],
        q.why.as_deref().unwrap_or("none"),
    );
    if class == 0 || beside() {
        tracing::info!("{text}");
    } else {
        tracing::warn!("{text}");
    }
}

/// A dispatch of a compute program ([`note_program`]).
pub(crate) fn note_dispatch(q: &victory_shader::emit::RayQueries) {
    if let Some(class) = lift_class(q) {
        DISPATCHES[class].fetch_add(1, Ordering::Relaxed);
    }
}

/// Diagnostics (`VICTORY_D3D12_DRED=1`): a marker before a dispatch whose
/// program has lifted loops, naming the program, so a device lost in it is
/// named in the breadcrumbs.
#[cfg(feature = "diagnostics")]
pub(crate) fn mark_dispatch(
    list: &HostList,
    q: &victory_shader::emit::RayQueries,
    name: impl FnOnce() -> std::sync::Arc<str>,
    groups: [u32; 3],
) {
    if !matches!(lift_class(q), Some(0 | 1)) {
        return;
    }
    list.note_op(|| {
        format!(
            "hardware RT: dispatch {} ({}x{}x{} groups), {} of {} traversal loops lifted, proceed limit {}",
            name(),
            groups[0],
            groups[1],
            groups[2],
            q.lifted(),
            q.found(),
            victory_shader::emit::hw_rt_proceed_limit(),
        )
    });
}

/// What the per-frame line counts from ([`report_line`]): `STATS` 0..=5,
/// 10, 12 and 13, [`OPS`], `CPU` and [`TLAS_CPU`].
fn counts_now() -> [u64; 23] {
    let s = |i: usize| STATS[i].load(Ordering::Relaxed);
    let c = |i: usize| CPU[i].load(Ordering::Relaxed);
    [
        s(0),
        s(1),
        s(2),
        s(3),
        s(4),
        s(5),
        s(10),
        OPS[0].load(Ordering::Relaxed),
        OPS[1].load(Ordering::Relaxed),
        s(12),
        s(13),
        c(0),
        c(1),
        c(2),
        c(3),
        c(4),
        c(5),
        c(6),
        c(7),
        TLAS_CPU[0].load(Ordering::Relaxed),
        TLAS_CPU[1].load(Ordering::Relaxed),
        // (Hardware ray tracing: 21 taking ranges, 22 builds the time box
        // put back inside a batch.)
        c(8),
        TIME_BOXED[1].load(Ordering::Relaxed),
    ]
}

/// For the lane's stages (`crate::stages`), as they stand: bottom levels built,
/// refitted, top levels built, structure operations run, and the microseconds
/// of BLAS and TLAS preparation.
pub(crate) fn stage_counts() -> [u64; 6] {
    let s = |i: usize| STATS[i].load(Ordering::Relaxed);
    [s(0), s(1), s(2), OPS[0].load(Ordering::Relaxed), s(12), s(13)]
}

/// The lines of the log (`crate::host`'s second lines): every five seconds,
/// with hardware ray tracing asked for, over the frames since the last.
pub(crate) fn report_line(frames: f64) {
    if !requested() {
        return;
    }
    static SINCE: Mutex<Option<(std::time::Instant, f64, [u64; 23])>> = Mutex::new(None);
    let (frames, was, now) = {
        let mut since = SINCE.lock().unwrap_or_else(|e| e.into_inner());
        let (at, sum, was) = since.get_or_insert_with(|| (std::time::Instant::now(), 0.0, counts_now()));
        *sum += frames;
        if at.elapsed() < std::time::Duration::from_secs(5) {
            return;
        }
        let now = counts_now();
        let out = (sum.max(1.0), *was, now);
        *since = Some((std::time::Instant::now(), 0.0, now));
        out
    };
    let per = |i: usize| now[i].saturating_sub(was[i]) as f64 / frames;
    let memory = manager().map_or(0, |_| STATS[14].load(Ordering::Relaxed));
    let card = host().and_then(|h| h.video_memory()).map_or((0, 0), |[budget, used, ..]| (used >> 20, budget >> 20));
    tracing::info!(
        "hardware RT per frame: bottom levels {:.2} built, {:.2} refitted ({:.2} refits built in full), {:.2} rehydrated; \
         top levels {:.2} built; {:.2} copies; {:.2} evicted; {:.2} structure operations run, {:.2} found no list; \
         structure memory {} MB; the card's memory {} of {} MB in use ({})",
        per(0),
        per(1),
        per(6),
        per(3),
        per(2),
        per(4),
        per(5),
        per(7),
        per(8),
        memory >> 20,
        card.0,
        card.1,
        if beside() { "beside the title's builder" } else { "in place of the title's builder" },
    );
    // The CPU's part, per frame (microseconds counted, in ms): BLAS and TLAS
    // preparation where the structure operations run (`VICTORY_THIN=1`: the
    // list translation threads; else the thread that called the builder),
    // the BLAS table at submission (the submitting thread).
    let ms = |i: usize| per(i) / 1000.0;
    tracing::info!(
        "hardware RT CPU per frame: BLAS preparation {:.2} ms (geometries {:.2} ms, buffers made {:.2} ms in {:.2}, \
         size queries {:.2} ms in {:.2}); TLAS preparation {:.2} ms (the instances' host copy {:.2} ms, memory \
         {:.2} ms; of it at submission: BLAS table rebuilt {:.2} ms in {:.2}, copied {:.2} ms)",
        ms(9),
        ms(11),
        ms(12),
        per(13),
        ms(14),
        per(15),
        ms(10),
        ms(19),
        ms(20),
        ms(16),
        per(17),
        ms(18),
    );
    // Hardware ray tracing: the blocks the structures and decoded inputs are
    // cut from ([`blocks`]), and what the time box put back.
    if let Some(mgr) = manager() {
        let longest = MADE_LONGEST.swap(0, Ordering::Relaxed) as f64 / 1000.0;
        let kind = |b: &Blocks| {
            let c = |i: usize| b.counts().0[i].load(Ordering::Relaxed);
            format!(
                "blocks of {} MB made ahead {}, made when none was spare {}, let go {}, could not be made {}; {} MB in \
                 blocks, {} MB of it in use ({} ranges given); buffers of their own (past a quarter of a block) {}, {} MB",
                b.block_bytes() >> 20,
                c(0),
                c(1),
                c(2),
                c(8),
                c(5) >> 20,
                c(6) >> 20,
                c(4),
                c(3),
                c(7) >> 20,
            )
        };
        tracing::info!(
            "hardware RT blocks per frame: buffers made on the preparing threads {:.2} in {:.2} ms (the longest since \
             the last line {longest:.2} ms), ranges taken in {:.2} ms; builds put back by the time box inside a batch \
             {:.2}; structures: {}; decoded inputs: {}",
            per(13),
            ms(12),
            ms(21),
            per(22),
            kind(&mgr.structures),
            kind(&mgr.inputs),
        );
    }
    tlas_audit_line(frames);
    report_lines(frames);
}

/// mandy's lines, over `frames` frames.
fn report_lines(frames: f64) {
    let [whole, partly, none] = PROGRAMS.each_ref().map(|c| c.load(Ordering::Relaxed));
    let [dw, dp, dn] = DISPATCHES.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0));
    tracing::info!(
        "ray queries: lifted shaders {whole}, partly {partly}, fell back {none} (software); per frame \
         {dw:.1} dispatches all lifted, {dp:.1} partly, {dn:.1} none"
    );
    let Some(mgr) = manager() else {
        tracing::info!("hardware RT: no DXR 1.1 manager (the card lacks tier 1.1, or it failed to start)");
        return;
    };
    let (blas, tlas) = {
        let map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
        map.values().fold((0u32, 0u32), |(b, t), e| if e.kind == AsKind::Blas { (b + 1, t) } else { (b, t + 1) })
    };
    let s = |i: usize| STATS[i].load(Ordering::Relaxed);
    tracing::info!(
        "hardware RT: BLAS live {blas} (built {}, refit {}, refit->rebuild {}, rehydrated {}), TLAS live {tlas} \
         (builds {}), TLAS asked {} found / {} misses (console TLAS with no host one), copies {}, evicted {}, \
         quant24 VB {} / meshlet IB {} decoded ({} MB), BLAS prep {} ms, TLAS prep {} ms, AS memory {} MB",
        s(0),
        s(1),
        s(10),
        s(3),
        s(2),
        s(6),
        s(7),
        s(4),
        s(5),
        s(8),
        s(9),
        s(15) >> 20,
        s(12) / 1000,
        s(13) / 1000,
        s(14) >> 20,
    );
    // The card's counts (the remap's and `SANITIZE_HLSL`'s), as of their
    // last copy back (every TLAS build).
    let word = |i: usize| {
        let pool = mgr.pool.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: persistently mapped 256-byte readback buffer (32 bytes
        // copied into it at every TLAS build).
        pool.stats_rb.as_ref().map_or(0, |&(_, ptr)| u64::from(unsafe { ptr.add(i).read_volatile() }))
    };
    let z = |i: usize| SANITY[i].load(Ordering::Relaxed);
    let spare = mgr.leases.lock().unwrap_or_else(|e| e.into_inner()).free_bytes;
    tracing::info!(
        "hardware RT inputs: index buffers clamped on the card {}, vertex buffers sanitised {} (of them half floats {}), \
         box geometries sanitised {}; vertices not sane moved onto their geometry's first: on the CPU {}, on the \
         card {}; boxes not sane or inverted made inactive or points {}; geometries \
         given inactive in their place {} ({}), with indices past their vertex count {}; decoded inputs \
         from the cache: meshlet IB {}, quant24 VB {}, changed and decoded again {}, no longer there {}, \
         cache emptied past {} MB {} times, {} MB cached; build memory pieces made {} ({} MB), spare {} MB",
        z(0),
        z(1),
        z(7),
        z(6),
        MOVED[0].load(Ordering::Relaxed),
        word(6),
        word(7),
        z(2),
        inactive_counts(),
        z(3),
        DECODE[0].load(Ordering::Relaxed),
        DECODE[1].load(Ordering::Relaxed),
        DECODE[2].load(Ordering::Relaxed),
        DECODE[3].load(Ordering::Relaxed),
        DECODED_MOST >> 20,
        DECODE[4].load(Ordering::Relaxed),
        DECODED_BYTES.load(Ordering::Relaxed) >> 20,
        z(4),
        z(5) >> 20,
        spare >> 20,
    );
    let t = |i: usize| TX[i].load(Ordering::Relaxed);
    tracing::info!(
        "hardware RT transforms{}: taken at the title's call {}, not readable there {}, not finite {}, past the bound \
         ({TX_MOST_LINEAR:e} in the 3x3, {TX_MOST_TRANSLATION:e} the translation) {}; given to builds {}, of them \
         written again by the title since its call {}, not readable any more {}",
        if tx_live() { " (VICTORY_HW_RT_TX_LIVE=1: read by the card from the title memory copy, none taken)" } else { "" },
        t(0),
        t(1),
        t(2),
        t(3),
        t(4),
        t(5),
        t(6),
    );
    let waiting = mgr.queue.lock().unwrap_or_else(|e| e.into_inner()).waiting.len();
    let masked_total = word(4);
    let masked = masked_total.saturating_sub(BUDGET[9].swap(masked_total, Ordering::Relaxed));
    // And of instances masked for a transform not finite ([`REMAP_HLSL`]).
    static NONFINITE_SEEN: AtomicU64 = AtomicU64::new(0);
    let nonfinite_total = word(5);
    let nonfinite = nonfinite_total.saturating_sub(NONFINITE_SEEN.swap(nonfinite_total, Ordering::Relaxed));
    // (Hardware ray tracing: and past the bound, word 8.)
    static FAR_SEEN: AtomicU64 = AtomicU64::new(0);
    let far_total = word(8);
    let far = far_total.saturating_sub(FAR_SEEN.swap(far_total, Ordering::Relaxed));
    let b = |i: usize| BUDGET[i].load(Ordering::Relaxed);
    let most = |i: usize| BUDGET[i].swap(0, Ordering::Relaxed);
    tracing::info!(
        "hardware RT budget (per frame {} builds+rehydrates / {} MB inputs, {REFITS_PER_FRAME} refits): \
         deferred builds {}, rehydrates {}, refits {}; per frame at most {} given, {} deferred; at most {} waiting, \
         {waiting} now; frames with a backlog {}; chunks {}; past the budget (postbuild/copy) {}; postbuild sizes \
         answered at once {}; instances masked \
         for a BLAS not built yet {masked}, for a transform not finite {nonfinite}, past the bound ({TX_MOST_LINEAR:e} \
         in the 3x3, {TX_MOST_TRANSLATION:e} the translation) {far}; waited for the frame's \
         {:.1} ms of preparation (VICTORY_HW_RT_BOX_MS; 0: none): at their request {}, put back inside a batch {}",
        builds_per_frame(),
        BUILD_BYTES_PER_FRAME >> 20,
        b(0),
        b(1),
        b(2),
        most(6),
        most(7),
        most(8),
        b(3),
        b(4),
        b(5),
        ANSWERED_AT_ONCE.load(Ordering::Relaxed),
        prep_box_us() as f64 / 1000.0,
        TIME_BOXED[0].load(Ordering::Relaxed),
        TIME_BOXED[1].load(Ordering::Relaxed),
    );
    // The BLAS budget (#3706): live in the lookup table (each structure
    // once), pinned (out of it, still held by a TLAS or a list in flight),
    // freed only past the last fence that could see them.
    let (live_n, live_bytes) = {
        let map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
        let mut seen = std::collections::HashSet::new();
        map.values()
            .filter(|e| e.kind == AsKind::Blas && seen.insert(Arc::as_ptr(e) as usize))
            .fold((0u64, 0u64), |(n, b), e| (n + 1, b + e.size))
    };
    let alive = LEDGER.alive.load(Ordering::Relaxed);
    let (evicted_now, kept, refused_now) = {
        let lru = mgr.lru.lock().unwrap_or_else(|e| e.into_inner());
        (lru.evicted.len(), lru.recipes.len(), lru.refused.len())
    };
    let l = |i: usize| LRU[i].load(Ordering::Relaxed);
    tracing::info!(
        "{}",
        format!(
            "hardware RT BLAS memory: budget {} MB (share {} MB{}), live {} MB ({live_n} BLAS), pinned {} MB; evicted {} \
             ({} MB), {evicted_now} evicted now, named again {}, rebuilt after eviction {}; the card tight: evicted \
             though named lately {}, named again and not built {}; copies of an evicted BLAS built again {}; bytes \
             freed past their fence {} MB (of them evicted {} MB); requests kept {kept}; TLAS marks read {}, lost {}; \
             rebuilds after eviction (VICTORY_HW_RT_REBUILD_CHECK={}): inputs as they were {}, refused: inputs changed \
             since the request {}, the request never prepared {}, refused now {refused_now}; held back at the last \
             eviction as named in the last {} frames (VICTORY_HW_RT_BLAS_KEEP_FRAMES) {}",
            l(4) >> 20,
            BLAS_SHARE.load(Ordering::Relaxed) >> 20,
            if BLAS_FULL.load(Ordering::Relaxed) { ", tight and full" } else { "" },
            live_bytes >> 20,
            alive.saturating_sub(live_bytes) >> 20,
            l(0),
            l(1) >> 20,
            l(3),
            l(2),
            LRU_TIGHT[0].load(Ordering::Relaxed),
            LRU_TIGHT[1].load(Ordering::Relaxed),
            LRU_COPIED_EVICTED.load(Ordering::Relaxed),
            LEDGER.freed.load(Ordering::Relaxed) >> 20,
            LEDGER.freed_evicted.load(Ordering::Relaxed) >> 20,
            l(5),
            l(6),
            u8::from(rebuild_check()),
            REBUILD[2].load(Ordering::Relaxed),
            REBUILD[0].load(Ordering::Relaxed),
            REBUILD[1].load(Ordering::Relaxed),
            blas_keep_frames(),
            LRU_KEPT_RECENT.load(Ordering::Relaxed),
        )
    );
    // Structures named before their list is submitted ([`HostAs::built`]),
    // and memory not given ([`no_card_memory`]).
    let n = |i: usize| NOT_BUILT[i].load(Ordering::Relaxed);
    let m = |i: usize| NO_MEMORY[i].load(Ordering::Relaxed);
    tracing::info!(
        "{}",
        format!(
            "hardware RT structures not built yet when named: in the last BLAS table {} masked, {} given the one \
             before; dispatches given a TLAS's previous structure {}, the empty TLAS {}; refits made full builds \
             (source not built) {}; memory not given: structures {}, build memory {}, read-back or upload {} ({} \
             MB in all); spare build memory kept up to {} MB ({} MB past {CARD_FULL_PERCENT} % of the card, \
             VICTORY_HW_RT_SCRATCH_TIGHT_MB); BLAS ranges overlapping in a wave {}{}",
            n(0),
            n(1),
            n(2),
            n(3),
            n(4),
            m(0),
            m(1),
            m(2),
            m(3) >> 20,
            LEASE_SPARE_NOW.load(Ordering::Relaxed) >> 20,
            lease_spare_tight() >> 20,
            WAVE_OVERLAPS.load(Ordering::Relaxed),
            if check_mode() {
                format!(
                    "; check mode (VICTORY_HW_RT_CHECK=1): BLAS builds not recorded {}, evicted structures masked \
                     at submission {}",
                    CHECKED[0].load(Ordering::Relaxed),
                    CHECKED[1].load(Ordering::Relaxed),
                )
            } else {
                String::new()
            },
        )
    );
}

/// A committed buffer in the card's memory, named `what` for device-removed
/// data and the book (`crate::host::name`: nothing is made of `what`
/// without them), so a page fault in one of hardware RT's buffers names it.
fn create_default_buffer(
    device: &ID3D12Device,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
    what: impl FnOnce() -> String,
) -> windows::core::Result<ID3D12Resource> {
    let mut res: Option<ID3D12Resource> = None;
    let width = bytes.max(256).next_multiple_of(256);
    // SAFETY: plain committed default buffer creation.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            },
            state,
            None,
            &mut res,
        )?;
    }
    let res = res.ok_or_else(windows::core::Error::empty)?;
    crate::host::name(&res, || format!("hardware RT: {} ({width:#x} bytes)", what()));
    Ok(res)
}

impl HwRtManager {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let device5: ID3D12Device5 = device.cast()?;
        let code = crate::host::compile(REMAP_HLSL, s!("remap"), s!("cs_5_1"))?;
        // SAFETY: compiled shader carries its own root signature.
        let (remap_root, remap_pso) = unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
            let pso: ID3D12PipelineState =
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })?;
            (root, pso)
        };
        let clamp_code = crate::host::compile(SANITIZE_HLSL, s!("clamp_ib"), s!("cs_5_1"))?;
        let copy_code = crate::host::compile(SANITIZE_HLSL, s!("copy_vb"), s!("cs_5_1"))?;
        let aabb_code = crate::host::compile(SANITIZE_HLSL, s!("copy_aabb"), s!("cs_5_1"))?;
        // SAFETY: compiled shaders carrying the same root signature.
        let (sanitize_root, clamp_ib_pso, copy_vb_pso, copy_aabb_pso) = unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &clamp_code)?;
            let pso = |code: &[u8]| -> windows::core::Result<ID3D12PipelineState> {
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
            };
            let clamp = pso(&clamp_code)?;
            let copy = pso(&copy_code)?;
            let aabb = pso(&aabb_code)?;
            (root, clamp, copy, aabb)
        };
        let inactive = {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: plain upload buffer creation, filled once through a map.
            unsafe {
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_UPLOAD,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res,
                )?;
                let buffer = res.ok_or_else(windows::core::Error::empty)?;
                crate::host::name(&buffer, || "hardware RT: the inactive geometry (NaN)".into());
                let mut ptr = std::ptr::null_mut();
                buffer.Map(0, None, Some(&mut ptr))?;
                // NaN everywhere: nine vertex components, then the box.
                std::slice::from_raw_parts_mut(ptr.cast::<u32>(), 64).fill(NAN_BITS);
                buffer.Unmap(0, None);
                buffer
            }
        };

        // Build one valid 0-instance empty TLAS so unbound/missing TLAS slots
        // cleanly miss every ray without page faulting.
        let empty_tlas = Self::build_empty_tlas(device, &device5)?;
        let postbuild = create_default_buffer(
            device,
            4096,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "postbuild answers".into(),
        )?;
        let stats = create_default_buffer(
            device,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "sanitising copies' counts".into(),
        )?;
        let stats_rb = {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: plain readback buffer creation + persistent map.
            let ok = unsafe {
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_READBACK,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut res,
                )
            }
            .is_ok();
            if ok && let Some(rb) = res {
                let mut ptr = std::ptr::null_mut();
                // SAFETY: valid readback buffer mapping.
                if unsafe { rb.Map(0, None, Some(&mut ptr)) }.is_ok() && !ptr.is_null() {
                    Some((rb, ptr.cast::<u32>() as *const u32))
                } else {
                    None
                }
            } else {
                None
            }
        };

        tracing::info!(
            tier = raytracing_tier(device).0,
            empty_tlas = format_args!("{:#x}", empty_tlas.gpu_va),
            "hardware DXR 1.1 RT manager initialized (VICTORY_HW_RT=1)"
        );

        Ok(HwRtManager {
            device: device.clone(),
            device5,
            remap_root,
            remap_pso,
            sanitize_root,
            clamp_ib_pso,
            copy_vb_pso,
            copy_aabb_pso,
            inactive,
            leases: Mutex::new(LeasePool::new()),
            structures: Blocks::new(device, blocks::Kind::Structures, STRUCTURE_BLOCK),
            inputs: Blocks::new(device, blocks::Kind::Inputs, INPUT_BLOCK),
            empty_tlas,
            as_map: RwLock::new(HashMap::new()),
            as_map_version: AtomicU64::new(1),
            blas_table: Mutex::new(CachedBlasTable::default()),
            decoded_ibs: RwLock::new(HashMap::new()),
            decoded_vbs: RwLock::new(HashMap::new()),
            tlas_sizes: Mutex::new(HashMap::new()),
            validated_ibs: RwLock::new(HashMap::new()),
            pool: Mutex::new(ScratchPool {
                postbuild,
                stats,
                stats_rb,
            }),
            queue: Mutex::new(BlasQueue { budget: Budget::new(caps()), waiting: Backlog::new() }),
            lru: Mutex::new(BlasLru::new(blas_keep_frames())),
            readbacks: Mutex::new(LeasePool::new()),
            blas_budget: Mutex::new((
                match blas_mb_switch() {
                    Some(BlasMb::Fixed(b)) => b,
                    None | Some(BlasMb::Room) => BLAS_BUDGET_LEAST,
                },
                u64::MAX,
            )),
        })
    }

    fn build_empty_tlas(
        device: &ID3D12Device,
        device5: &ID3D12Device5,
    ) -> windows::core::Result<Arc<HostAs>> {
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 0,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        };
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid inputs and out pointer.
        unsafe { device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        let size = info.ResultDataMaxSizeInBytes.max(256);
        let buffer = create_default_buffer(
            device,
            size,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            || "the empty TLAS".into(),
        )?;
        let scratch = create_default_buffer(
            device,
            info.ScratchDataSizeInBytes.max(256),
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "the empty TLAS's scratch".into(),
        )?;
        // SAFETY: one-shot build of empty TLAS on a temporary direct queue.
        let gpu_va = unsafe {
            let gpu_va = buffer.GetGPUVirtualAddress();
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?;
            let alloc: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList4 =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
            list.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: gpu_va,
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
                },
                None,
            );
            list.Close()?;
            let cl: ID3D12CommandList = list.cast()?;
            queue.ExecuteCommandLists(&[Some(cl)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            queue.Signal(&fence, 1)?;
            while fence.GetCompletedValue() < 1 {
                std::thread::yield_now();
            }
            gpu_va
        };
        STATS[14].fetch_add(size, Ordering::Relaxed);
        Ok(Arc::new(HostAs {
            kind: AsKind::Tlas,
            buffer: Arc::new(Placed::own(buffer, size)),
            gpu_va,
            size,
            allow_update: false,
            base_flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0,
            update_scratch: 0,
            geom_keys: Vec::new(),
            num_descs: 0,
            refs: Arc::new(TlasRefs::default()),
            memory: None,
            built: AtomicBool::new(true),
            prev: Mutex::new(None),
        }))
    }

    /// A piece of card memory of at least `bytes` (unordered access, as a
    /// build's scratch and the instance remap's output need) that only
    /// `list` uses until it is reset after its last execution
    /// ([`LeasePool`]): its buffer and its GPU address.
    fn lease(&self, list: &HostList, bytes: u64) -> Option<(ID3D12Resource, u64)> {
        let bucket = LeasePool::<ID3D12Resource>::bucket(bytes);
        let spare = self.leases.lock().unwrap_or_else(|e| e.into_inner()).take(bucket);
        let buffer = match spare {
            Some(buffer) => buffer,
            None => {
                let started = std::time::Instant::now();
                let made = match create_default_buffer(
                    &self.device,
                    bucket,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    || "lease (build scratch, vertex, index and box copies, instance remap output)".into(),
                ) {
                    Ok(made) => made,
                    Err(e) => {
                        no_card_memory(1, bucket, &e);
                        return None;
                    }
                };
                SANITY[4].fetch_add(1, Ordering::Relaxed);
                SANITY[5].fetch_add(bucket, Ordering::Relaxed);
                // (Hardware ray tracing: counted with the buffers made on
                // the preparing thread. Leases stay buffers of their own:
                // the remap's output and marks change state as a whole.)
                made_here(started.elapsed());
                made
            }
        };
        // SAFETY: live resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        list.hold(Box::new(Lease { buffer: Some(buffer.clone()), bucket }));
        Some((buffer, gpu_va))
    }

    /// A readback buffer of at least `bytes` (copy destination) for one
    /// [`Feedback`], which gives it back: its buffer and size.
    fn readback(&self, bytes: u64) -> Option<(ID3D12Resource, u64)> {
        let bucket = LeasePool::<ID3D12Resource>::bucket(bytes);
        if let Some(buffer) = self.readbacks.lock().unwrap_or_else(|e| e.into_inner()).take(bucket) {
            return Some((buffer, bucket));
        }
        let mut res: Option<ID3D12Resource> = None;
        let started = std::time::Instant::now();
        // SAFETY: plain readback buffer creation.
        unsafe {
            self.device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: bucket,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut res,
            )
        }
        .inspect_err(|e| no_card_memory(2, bucket, e))
        .ok()?;
        made_here(started.elapsed());
        if let Some(r) = &res {
            crate::host::name(r, || format!("hardware RT: TLAS marks readback ({bucket:#x} bytes)"));
        }
        res.map(|r| (r, bucket))
    }

    /// The BLAS budget (#3706): [`blas_budget`] of the card's local budget,
    /// looked at every [`BUDGET_LOOK_FRAMES`] frames.
    fn blas_budget_now(&self, frame: u64) -> u64 {
        let mut b = self.blas_budget.lock().unwrap_or_else(|e| e.into_inner());
        // Looked at more often while the card is tight (the budget below its
        // share of the card's), and at once after memory was not given.
        let tight = b.0 < BLAS_SHARE.load(Ordering::Relaxed);
        let every = if tight { BUDGET_LOOK_FRAMES / 2 } else { BUDGET_LOOK_FRAMES };
        let now = LOOK_NOW.swap(false, Ordering::Relaxed);
        if now || b.1 == u64::MAX || frame.saturating_sub(b.1) >= every {
            if let Some([local, used, ..]) = host().and_then(|h| h.video_memory()) {
                let share = blas_share(local, used, LEDGER.alive.load(Ordering::Relaxed));
                BLAS_SHARE.store(share, Ordering::Relaxed);
                b.0 = blas_budget_fitting(share, local, used, LEDGER.alive.load(Ordering::Relaxed));
                // Past [`CARD_FULL_PERCENT`] of the card, fewer spare pieces
                // of build memory are kept, and those past it let go.
                let full = used > local / 100 * CARD_FULL_PERCENT;
                let spare = if full { lease_spare_tight() } else { LEASE_SPARE };
                if LEASE_SPARE_NOW.swap(spare, Ordering::Relaxed) != spare && full {
                    let over = self.leases.lock().unwrap_or_else(|e| e.into_inner()).trim(spare);
                    over.into_iter().for_each(retire_resource);
                }
                if b.0 < share {
                    static SAID: AtomicU64 = AtomicU64::new(0);
                    if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                        tracing::info!(
                            "hardware RT: the BLAS budget is {} MB, below its {} MB share: the card has {} of {} MB in use \
                             ({} MB of it BLASes), and {} MB are kept free",
                            b.0 >> 20,
                            share >> 20,
                            used >> 20,
                            local >> 20,
                            LEDGER.alive.load(Ordering::Relaxed) >> 20,
                            CARD_KEEP_FREE >> 20
                        );
                    }
                }
            }
            b.1 = frame;
            LRU[4].store(b.0, Ordering::Relaxed);
        }
        b.0
    }

    /// Past the BLAS budget, the least recently named BLASes go from the
    /// lookup table, down to [`BLAS_EVICT_DOWN_TO`] percent of it (#3706).
    /// Their memory stays while a TLAS or a list in flight holds it
    /// ([`BlasMemory`]); named again, they are built again (`blas_work`).
    /// Never one waiting, nor one without a request to build it from.
    fn evict_over_budget(&self, frame: u64, waiting: &std::collections::HashSet<u64>) {
        let budget = self.blas_budget_now(frame);
        // (Every BLAS alive, those still held past their eviction too, is
        // at least what the table holds: within the budget, no look at it.)
        if LEDGER.alive.load(Ordering::Relaxed) <= budget {
            BLAS_FULL.store(false, Ordering::Relaxed);
            return;
        }
        let live: Vec<LiveBlas> = {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            let mut by_buffer: HashMap<usize, LiveBlas> = HashMap::new();
            for (&key, entry) in map.iter() {
                if entry.kind != AsKind::Blas || key == 0 {
                    continue;
                }
                by_buffer
                    .entry(Arc::as_ptr(entry) as usize)
                    .or_insert_with(|| LiveBlas { keys: Vec::new(), bytes: entry.size })
                    .keys
                    .push(key);
            }
            by_buffer.into_values().collect()
        };
        let total: u64 = live.iter().map(|b| b.bytes).sum();
        // The card tight (the budget below its share): evicted BLASes named
        // again are not built again while the budget is full (`blas_work`).
        let tight = budget < BLAS_SHARE.load(Ordering::Relaxed);
        BLAS_FULL.store(tight && total > budget, Ordering::Relaxed);
        if total <= budget {
            return;
        }
        let excess = total - budget / 100 * BLAS_EVICT_DOWN_TO;
        let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
        let mut victims = lru.victims(frame, &live, excess, BLAS_EVICT_PER_FRAME, |k| waiting.contains(&k));
        if tight {
            // Not enough of those not named lately: those named lately go
            // too, least recently named first (their instances are masked
            // until they are built again; the memory of those a TLAS in
            // flight names stays until it is done, `BlasMemory`).
            let freed: u64 = victims.iter().map(|&i| live[i].bytes).sum();
            if freed < excess {
                let chosen: std::collections::HashSet<usize> = victims.iter().copied().collect();
                let more = lru.victims_keeping(
                    frame,
                    &live,
                    excess - freed,
                    BLAS_EVICT_PER_FRAME.saturating_sub(victims.len()),
                    |k| waiting.contains(&k),
                    0,
                );
                let more: Vec<usize> = more.into_iter().filter(|i| !chosen.contains(i)).collect();
                LRU_TIGHT[0].fetch_add(more.len() as u64, Ordering::Relaxed);
                victims.extend(more);
            }
        }
        if victims.is_empty() {
            return;
        }
        let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
        let mut gone = Vec::new();
        for i in victims {
            let b = &live[i];
            let mut bytes = 0;
            for &key in &b.keys {
                if let Some(entry) = map.get(&key)
                    && entry.kind == AsKind::Blas
                {
                    if let Some(m) = &entry.memory {
                        m.evicted.store(true, Ordering::Relaxed);
                    }
                    bytes = entry.size;
                    gone.push(map.remove(&key));
                    lru.evict(key);
                    LRU[0].fetch_add(1, Ordering::Relaxed);
                }
            }
            LRU[1].fetch_add(bytes, Ordering::Relaxed);
        }
        drop(map);
        drop(lru);
        self.as_map_version.fetch_add(1, Ordering::Release);
        // (The trail of a lost device names them: `crate::host::trail`.)
        crate::host::trail(|| {
            let keys: Vec<String> = gone.iter().flatten().take(6).map(|e| format!("{:#x}", e.gpu_va)).collect();
            format!("hardware RT: {} BLASes evicted at frame {frame} (the budget {} MB), host addresses {}", gone.len(), budget >> 20, keys.join(" "))
        });
        // (Dropped out of the locks: each structure retires past the fences.)
        drop(gone);
    }

    /// `bytes` of [`Work`] (16-byte aligned): a new piece when the one being
    /// filled is full. Its GPU address.
    fn work(&self, list: &HostList, work: &mut Work, bytes: u64) -> Option<u64> {
        let bytes = bytes.next_multiple_of(16);
        if let Some((buffer, va, cap)) = &work.piece
            && work.used + bytes <= *cap
        {
            let (buffer, at) = (buffer.clone(), va + work.used);
            work.used += bytes;
            if !work.touched.iter().any(|b| b.as_raw() == buffer.as_raw()) {
                work.touched.push(buffer);
            }
            return Some(at);
        }
        let size = bytes.max(4 << 20);
        let (buffer, va) = self.lease(list, size)?;
        work.piece = Some((buffer.clone(), va, LeasePool::<ID3D12Resource>::bucket(size)));
        work.used = bytes;
        work.touched.push(buffer);
        Some(va)
    }
    /// One of `SANITIZE_HLSL`'s copies: `count` threads from `src` (any
    /// 4-byte aligned card address) to `dst` (16-byte aligned).
    #[allow(clippy::too_many_arguments)]
    fn sanitize(
        &self,
        list4: &ID3D12GraphicsCommandList4,
        pso: &ID3D12PipelineState,
        src: u64,
        dst: u64,
        count: u32,
        limit: u32,
        mode: u32,
    ) {
        let params: [u32; 4] = [count, limit, (src & 15) as u32, mode];
        // (The stats buffer lives as long as the manager.)
        // SAFETY: a live buffer.
        let stats = unsafe { self.pool.lock().unwrap_or_else(|e| e.into_inner()).stats.GetGPUVirtualAddress() };
        // SAFETY: open list; the source is a shadow kept on the list, the
        // destination a lease it holds; the title's binding is set again
        // after it (`bound`).
        unsafe {
            list4.SetComputeRootSignature(&self.sanitize_root);
            list4.SetPipelineState(pso);
            list4.SetComputeRoot32BitConstants(0, 4, params.as_ptr().cast(), 0);
            list4.SetComputeRootShaderResourceView(1, src & !15);
            list4.SetComputeRootUnorderedAccessView(2, dst);
            list4.SetComputeRootUnorderedAccessView(3, stats);
            list4.Dispatch(count.div_ceil(64), 1, 1);
        }
    }

    /// A geometry that cannot be given, inactive in its place (NaN vertices
    /// or box), so the geometries after it keep their `GeometryIndex`.
    fn inactive_geometry(&self, triangles: bool, flags: u32) -> D3D12_RAYTRACING_GEOMETRY_DESC {
        SANITY[2].fetch_add(1, Ordering::Relaxed);
        // SAFETY: live resource.
        let at = unsafe { self.inactive.GetGPUVirtualAddress() };
        if triangles {
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: at, StrideInBytes: 12 },
                    },
                },
            }
        } else {
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                        AABBCount: 1,
                        AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: at + 64, StrideInBytes: 24 },
                    },
                },
            }
        }
    }

    /// Allocates or reuses a `HostAs` buffer for `console_va`.
    /// Never overwrites a buffer shared with a compacted/cloned copy
    /// (`Arc::strong_count > 1`).
    #[allow(clippy::too_many_arguments)]
    fn alloc_or_reuse_as(
        &self,
        console_va: u64,
        kind: AsKind,
        size: u64,
        allow_update: bool,
        base_flags: i32,
        update_scratch: u64,
        geom_keys: Vec<GeomKey>,
        num_descs: u32,
        force_new: bool,
    ) -> Option<Arc<HostAs>> {
        let (need, alloc_size) = as_sizes(kind, size);
        let made = std::time::Instant::now();
        if !force_new {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&console_va)
                && existing.kind == kind
                && existing.size >= need
                && (kind == AsKind::Tlas
                    || (existing.allow_update == allow_update
                        && existing.base_flags == base_flags
                        && existing.update_scratch == update_scratch
                        && existing.num_descs == num_descs
                        && existing.geom_keys == geom_keys))
                && Arc::strong_count(existing) == 1
            {
                return Some(existing.clone());
            }
        }
        // Hardware ray tracing: a range of a block of structures made ahead
        // (`blocks`); a buffer of its own only past a quarter of a block.
        let what = || format!("{} {console_va:#x}", if kind == AsKind::Blas { "BLAS" } else { "TLAS" });
        let buffer = self.structures.take(
            alloc_size,
            what,
            |bytes| {
                create_default_buffer(
                    &self.device,
                    bytes,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                    what,
                )
                .ok()
            },
            made_here,
        );
        CPU[8].fetch_add(made.elapsed().as_micros() as u64, Ordering::Relaxed);
        let Some(buffer) = buffer else {
            no_card_memory(0, alloc_size, &"a range of a block of structures");
            return None;
        };
        let buffer = Arc::new(buffer);
        note_keyed(console_va);
        let gpu_va = buffer.gpu;
        STATS[14].fetch_add(alloc_size, Ordering::Relaxed);
        let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
        // What readers name until this one is built ([`HostAs::built`]): the
        // one it replaces if that was built, else what that one named.
        let prev = map.get(&console_va).filter(|old| old.kind == kind).and_then(|old| {
            if old.built.load(Ordering::Acquire) {
                Some(old.clone())
            } else {
                old.prev.lock().unwrap_or_else(|e| e.into_inner()).clone()
            }
        });
        let entry = Arc::new(HostAs {
            kind,
            buffer,
            gpu_va,
            size: alloc_size,
            allow_update,
            base_flags,
            update_scratch,
            geom_keys,
            num_descs,
            refs: Arc::new(TlasRefs::default()),
            memory: (kind == AsKind::Blas).then(|| Arc::new(BlasMemory::new(alloc_size, &LEDGER))),
            built: AtomicBool::new(false),
            prev: Mutex::new(prev),
        });
        map.insert(console_va, entry.clone());
        drop(map);
        if kind == AsKind::Blas {
            self.as_map_version.fetch_add(1, Ordering::Release);
        } else {
            // (No heap views of host structures in this tree: a loop that
            // picks its structure from the heap is not lifted. The root
            // binding asks for the structure at each dispatch, `tlas_gpu_va`.)
            let _ = (console_va, &entry);
        }
        Some(entry)
    }

    /// Hardware ray tracing: `entry`'s build was just recorded on `list`.
    /// If it is not built yet, a step at the list's submission says it is
    /// (steps run in submission order: a remap table filled at an earlier
    /// submission, or earlier in this list, does not name it yet), lets the
    /// structure it replaced go, and has the remap table made again. Holds
    /// no reference (a `Weak`): reuse in place stays possible.
    fn built_at_submission(&self, list: &HostList, entry: &Arc<HostAs>) {
        if entry.built.load(Ordering::Acquire) {
            return;
        }
        let entry = Arc::downgrade(entry);
        list.defer_host(move || {
            let Some(entry) = entry.upgrade() else { return };
            if entry.built.swap(true, Ordering::AcqRel) {
                return;
            }
            let prev = entry.prev.lock().unwrap_or_else(|e| e.into_inner()).take();
            let blas = entry.kind == AsKind::Blas;
            drop(entry);
            drop(prev);
            if blas && let Some(mgr) = manager() {
                mgr.as_map_version.fetch_add(1, Ordering::Release);
            }
        });
    }

    /// Populates `dst_ptr` (write-combined `UPLOAD` buffer of `cap` `[u64; 2]`
    /// slots) with a linear-probing `console_blas_va -> host_blas_va` hash
    /// table. Rebuilds the table in cached CPU RAM only when `as_map_version`
    /// changes, then issues one sequential write-only `memcpy` into WC memory.
    /// The BLASes the table names ([`BlasRefs`]).
    fn fill_blas_table(&self, cap: u32, dst_ptr: *mut [u64; 2]) -> Arc<BlasRefs> {
        let ver = self.as_map_version.load(Ordering::Acquire);
        let mut cached = self.blas_table.lock().unwrap_or_else(|e| e.into_inner());
        if cached.version != ver
            || cached.cap != cap
            || cached.entries.len() != cap as usize
            || cached.refs.is_none()
        {
            let rebuilt = std::time::Instant::now();
            if table_keep() {
                let mut s = std::mem::take(&mut cached.scratch);
                self.make_blas_table(cap, ver, &mut cached, &mut s.waiting, &mut s.known, &mut s.live, &mut s.spare, &mut s.named);
                cached.scratch = s;
            } else {
                let (mut waiting, mut known): (std::collections::HashSet<u64>, std::collections::HashSet<u64>) = Default::default();
                self.make_blas_table(cap, ver, &mut cached, &mut waiting, &mut known, &mut Vec::new(), &mut Vec::new(), &mut Vec::new());
            }
            CPU[5].fetch_add(rebuilt.elapsed().as_micros() as u64, Ordering::Relaxed);
            CPU[6].fetch_add(1, Ordering::Relaxed);
        }
        let copied = std::time::Instant::now();
        // SAFETY: `dst_ptr` points to `cap` writable `[u64; 2]` slots from `plane_upload`.
        unsafe {
            std::ptr::copy_nonoverlapping(cached.entries.as_ptr(), dst_ptr, cap as usize);
        }
        CPU[7].fetch_add(copied.elapsed().as_micros() as u64, Ordering::Relaxed);
        cached.refs.clone().unwrap_or_default()
    }

    /// [`HwRtManager::fill_blas_table`]'s making of the table (version `ver`)
    /// into `cached`, with these sets and vectors (emptied first; `spare`
    /// becomes the table, and holds the one it replaced after).
    #[allow(clippy::too_many_arguments)]
    fn make_blas_table<S: std::hash::BuildHasher>(
        &self,
        cap: u32,
        ver: u64,
        cached: &mut CachedBlasTable,
        waiting: &mut std::collections::HashSet<u64, S>,
        known: &mut std::collections::HashSet<u64, S>,
        live: &mut Vec<(u64, u64)>,
        spare: &mut Vec<[u64; 2]>,
        named: &mut Vec<usize>,
    ) {
        waiting.clear();
        live.clear();
        // Those waiting for their build, and those evicted (#3706):
        // host address 0, masked; an evicted one named is marked, and
        // built again.
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        waiting.extend(queue.waiting.keys());
        waiting.extend(self.lru.lock().unwrap_or_else(|e| e.into_inner()).evicted.keys().copied());
        drop(queue);
        let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
        let mut entries_of: Vec<&HostAs> = Vec::with_capacity(live.capacity());
        // Those not built yet ([`HostAs::built`]): the structure they
        // replace if that was built, else masked as those waiting.
        let mut before: Vec<(u64, Arc<HostAs>)> = Vec::new();
        let mut masked = 0u64;
        for (&c_va, entry) in map.iter() {
            if entry.kind == AsKind::Blas && c_va != 0 {
                // `VICTORY_HW_RT_CHECK=1`: one let go (evicted) yet in
                // the map is masked, and counted.
                if check_mode() && entry.memory.as_ref().is_some_and(|m| m.evicted.load(Ordering::Relaxed)) {
                    CHECKED[1].fetch_add(1, Ordering::Relaxed);
                    masked += 1;
                    waiting.insert(c_va);
                    continue;
                }
                match entry.ready() {
                    Ready::Itself(e) => {
                        live.push((c_va, e.gpu_va));
                        entries_of.push(e);
                    }
                    Ready::Before(prev) => before.push((c_va, prev)),
                    Ready::Nothing => {
                        masked += 1;
                        waiting.insert(c_va);
                    }
                }
            }
        }
        NOT_BUILT[0].store(masked, Ordering::Relaxed);
        NOT_BUILT[1].store(before.len() as u64, Ordering::Relaxed);
        for (c_va, prev) in &before {
            live.push((*c_va, prev.gpu_va));
            entries_of.push(prev);
        }
        table_entries_into(cap, live, waiting, known, spare, named);
        let mut held = Vec::with_capacity(named.len());
        let mut memory = Vec::with_capacity(named.len());
        for &i in named.iter() {
            held.push(entries_of[i].buffer.clone());
            if let Some(m) = &entries_of[i].memory {
                memory.push(m.clone());
            }
        }
        drop(entries_of);
        drop(map);
        let slots = spare.iter().map(|e| e[0]).collect();
        std::mem::swap(&mut cached.entries, spare);
        cached.version = ver;
        cached.cap = cap;
        // The snapshot it replaces may still be held by TLASes: retired
        // with them.
        if let Some(old) = cached.refs.replace(Arc::new(BlasRefs { held, memory, slots })) {
            retire(old);
        }
    }

    /// A decoded input of the title's (a meshlet index buffer, a quant24
    /// vertex buffer) for a BLAS built or refitted again and again: from the
    /// cache while the title's bytes it was decoded from still hold
    /// ([`Print::holds`]: two small reads, no decode), else decoded into a
    /// host `UPLOAD` buffer of its own and cached. Its address, count, and
    /// the print of what it was decoded from.
    /// Changed bytes are decoded again (counted); bytes no longer there are
    /// never served from the cache.
    fn cached_decode<K: std::hash::Hash + Eq + Copy>(
        &self,
        list: &HostList,
        cache: &RwLock<HashMap<K, Arc<DecodedIb>>>,
        key: K,
        hit: usize,
        decode: impl FnOnce(&mut Vec<u8>) -> Result<(u32, Print), Inactive>,
    ) -> Result<(u64, u32, Print), Inactive> {
        let found = cache.read().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
        if let Some(entry) = found {
            match entry.print.holds() {
                Some(true) => {
                    DECODE[hit].fetch_add(1, Ordering::Relaxed);
                    keep_placed(list, &entry.buffer);
                    return Ok((entry.gpu_va, entry.icount, entry.print));
                }
                Some(false) => {
                    DECODE[2].fetch_add(1, Ordering::Relaxed);
                    cache.write().unwrap_or_else(|e| e.into_inner()).remove(&key);
                }
                None => {
                    DECODE[3].fetch_add(1, Ordering::Relaxed);
                    cache.write().unwrap_or_else(|e| e.into_inner()).remove(&key);
                    return Err(Inactive::NotReadable);
                }
            }
        }
        let mut bytes = Vec::new();
        let (count, print) = decode(&mut bytes)?;
        STATS[15].fetch_add(bytes.len() as u64, Ordering::Relaxed);
        let width = (bytes.len() as u64).max(256).next_multiple_of(256);
        // Hardware ray tracing: a range of a block of decoded inputs (upload
        // memory, mapped for the block's life) made ahead (`blocks`); a
        // buffer of its own only past a quarter of a block.
        let what = || format!("decoded {}", if hit == 0 { "indices" } else { "vertices" });
        let taken = std::time::Instant::now();
        let placed = self
            .inputs
            .take(
                width,
                what,
                |bytes| {
                    blocks::buffer(
                        &self.device,
                        D3D12_HEAP_TYPE_UPLOAD,
                        bytes,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                    )
                    .ok()
                },
                made_here,
            )
            .ok_or_else(|| {
                no_card_memory(2, width, &"a range of a block of decoded inputs");
                Inactive::NoMemory
            })?;
        CPU[8].fetch_add(taken.elapsed().as_micros() as u64, Ordering::Relaxed);
        if placed.cpu.is_null() {
            return Err(Inactive::NoMemory);
        }
        // SAFETY: the range's `width` writable bytes, the CPU's alone until
        // it is handed to a build below.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), placed.cpu, bytes.len()) };
        let gpu_va = placed.gpu;
        let entry = Arc::new(DecodedIb::new(Arc::new(placed), gpu_va, count, print, width));
        keep_placed(list, &entry.buffer);
        let ret = (entry.gpu_va, entry.icount, entry.print);
        cache.write().unwrap_or_else(|e| e.into_inner()).insert(key, entry);
        // Past the cap, every cached decode goes (each is decoded again when
        // asked for; those lists in flight hold stay until they are done).
        if DECODED_BYTES.load(Ordering::Relaxed) > DECODED_MOST {
            DECODE[4].fetch_add(1, Ordering::Relaxed);
            let ibs = std::mem::take(&mut *self.decoded_ibs.write().unwrap_or_else(|e| e.into_inner()));
            let vbs = std::mem::take(&mut *self.decoded_vbs.write().unwrap_or_else(|e| e.into_inner()));
            drop((ibs, vbs));
        }
        Ok(ret)
    }

    fn emit_blas_wave(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        wave: &mut Vec<ReadyBlas<'_>>,
        wave_scratch: u64,
    ) {
        if wave.is_empty() {
            return;
        }
        // The wave's own scratch: no other list, nor another execution of
        // this one in flight, builds in it.
        let Some((_, scratch_base)) = self.lease(list, wave_scratch) else {
            wave.clear();
            return;
        };
        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        // The card's time by pass (`VICTORY_PASS_STAMPS=1`): the wave, its
        // barrier and its postbuild answers.
        let _wave = list.pass_ours(if wave.iter().all(|r| r.is_refit) {
            crate::host::passes::Ours::BlasRefits
        } else {
            crate::host::passes::Ours::BlasBuilds
        });

        for r in wave.iter() {
            keep_placed(list, &r.dest_as.buffer);
            if let Some(ref src) = r.src_as {
                keep_placed(list, &src.buffer);
            }
            // A marker before each build (diagnostics, `VICTORY_D3D12_DRED=1`):
            // a device lost in a build names it.
            #[cfg(feature = "diagnostics")]
            list.note_op(|| blas_marker(r, scratch_base));
            // (Hardware ray tracing, `VICTORY_HW_RT_CHECK=1`: the record of
            // the last builds, said if the device goes.)
            if check_mode() {
                let text = blas_marker(r, scratch_base);
                let mut ring = BUILD_RING.lock().unwrap_or_else(|e| e.into_inner());
                if ring.len() >= BUILD_RING_MOST {
                    ring.pop_front();
                }
                ring.push_back((crate::host::now_us(), text));
            }
            let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                Flags: r.flags,
                NumDescs: r.geoms.len() as u32,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    pGeometryDescs: r.geoms.as_ptr(),
                },
            };


            // SAFETY: open list, live resources kept on `list`, disjoint scratch slices.
            unsafe {
                list4.BuildRaytracingAccelerationStructure(
                    &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                        DestAccelerationStructureData: r.dest_as.gpu_va,
                        Inputs: inputs,
                        SourceAccelerationStructureData: r.source_gpu_va,
                        ScratchAccelerationStructureData: scratch_base + r.scratch_off,
                    },
                    None,
                );
            }
        }
        // The trail of a lost device names each wave (printed at a loss even
        // without DRED): its counts, scratch and first structure.
        crate::host::trail(|| {
            let refits = wave.iter().filter(|r| r.is_refit).count();
            let asked = wave.iter().filter(|r| !r.is_refit && r.was_update_req).count();
            format!(
                "hardware RT: BLAS wave of {}: {} builds, {refits} refits, {asked} refits built in full; scratch {} KB \
                 at {scratch_base:#x}; first {:#x} into {:#x}",
                wave.len(),
                wave.len() - refits - asked,
                wave_scratch >> 10,
                wave[0].key,
                wave[0].dest_as.gpu_va,
            )
        });
        // For the hang report: what the wave builds.
        list.note_rt(|w| {
            w.waves += 1;
            for r in wave.iter() {
                w.blas += 1;
                w.geoms += r.geoms.len() as u64;
                let mut triangles = 0u64;
                for g in &r.geoms {
                    if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                        // SAFETY: `Type == TRIANGLES`.
                        let t = unsafe { &g.Anonymous.Triangles };
                        triangles += u64::from(if t.IndexCount > 0 { t.IndexCount } else { t.VertexCount }) / 3;
                    } else {
                        // SAFETY: `Type == PROCEDURAL_PRIMITIVE_AABBS`.
                        w.boxes += unsafe { g.Anonymous.AABBs.AABBCount };
                    }
                }
                w.triangles += triangles;
                w.biggest = w.biggest.max(triangles);
            }
        });
        // One UAV barrier completes all concurrent BLAS builds/refits in this wave.
        // SAFETY: open list.
        unsafe { list4.ResourceBarrier(&[uav_barrier]) };
        STATS[11].fetch_add(1, Ordering::Relaxed);

        let mut builds = 0u64;
        let mut refits = 0u64;
        let mut fallbacks = 0u64;
        for r in wave.drain(..) {
            self.built_at_submission(list, &r.dest_as);
            if !r.postbuild.is_empty() {
                self.emit_postbuild(list, list4, r.dest_as.gpu_va, r.dest_as.size, r.postbuild);
            }
            if r.is_refit {
                refits += 1;
            } else if r.was_update_req {
                fallbacks += 1;
            } else {
                builds += 1;
            }
        }
        if builds > 0 {
            STATS[0].fetch_add(builds, Ordering::Relaxed);
        }
        if refits > 0 {
            STATS[1].fetch_add(refits, Ordering::Relaxed);
        }
        if fallbacks > 0 {
            STATS[10].fetch_add(fallbacks, Ordering::Relaxed);
        }
    }

    fn flush_blas_batch(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        stage: &mut Vec<u8>,
        prepared: &mut Vec<PreparedBlas<'_>>,
        work: &mut Work,
    ) {
        if prepared.is_empty() {
            stage.clear();
            return;
        }
        // The sanitised copies, written by `SANITIZE_HLSL` in unordered
        // access, are read by the builds as their inputs: readable for them
        // (the transition waits for the writes), unordered access again after.
        let touched = std::mem::take(&mut work.touched);
        let to_read: Vec<D3D12_RESOURCE_BARRIER> = touched
            .iter()
            .map(|b| {
                crate::host::transition(
                    b,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                )
            })
            .collect();
        if !to_read.is_empty() {
            // SAFETY: open list, pieces the list holds.
            unsafe { list4.ResourceBarrier(&to_read) };
        }
        self.flush_blas_waves(list, list4, stage, prepared);
        let to_uav: Vec<D3D12_RESOURCE_BARRIER> = touched
            .iter()
            .map(|b| {
                crate::host::transition(
                    b,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )
            })
            .collect();
        if !to_uav.is_empty() {
            // SAFETY: as above.
            unsafe { list4.ResourceBarrier(&to_uav) };
        }
    }

    fn flush_blas_waves(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        stage: &mut Vec<u8>,
        prepared: &mut Vec<PreparedBlas<'_>>,
    ) {
        let stage_base = if !stage.is_empty() {
            let bytes = std::mem::take(stage);
            let len = bytes.len() as u64;
            // Written now into the list's own upload memory (reused after
            // its reset; a new buffer only past 4 MB): the list is being
            // recorded, so the card reads none of it yet.
            let Some((at, ptr)) = list.scratch(len) else {
                no_card_memory(2, len, &"staged inputs");
                prepared.clear();
                return;
            };
            // SAFETY: `scratch` gave `len` writable bytes at `ptr`.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
            *stage = bytes;
            stage.clear();
            at
        } else {
            0
        };

        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        // Ensure prior skinning/compute writes to VBs/IBs and prior BLAS builds
        // are visible to this batch.
        // SAFETY: open list.
        unsafe { list4.ResourceBarrier(&[uav_barrier]) };

        const ALLOW_UPDATE: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
        const ALLOW_COMPACT: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
        const PERFORM_UPDATE: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;
        // Cap per-wave scratch at 32 MiB so huge static rehydrate bursts stay
        // VRAM-friendly while per-frame dynamic refit batches run in 1 wave.
        const MAX_WAVE_SCRATCH: u64 = 32 << 20;

        let refit_on = blas_refit_enabled();
        let mut wave: Vec<ReadyBlas<'_>> = Vec::with_capacity(prepared.len());
        let mut wave_scratch = 0u64;

        for pb in prepared.drain(..) {
            let mut host_geoms = pb.geoms;
            if stage_base != 0 {
                for (gi, kind) in pb.patches {
                    // SAFETY: patched entries are always `TRIANGLES` descriptors.
                    let tri = unsafe { &mut host_geoms[gi].Anonymous.Triangles };
                    match kind {
                        1 => tri.VertexBuffer.StartAddress += stage_base,
                        2 => tri.IndexBuffer += stage_base,
                        3 => tri.Transform3x4 += stage_base,
                        _ => {}
                    }
                }
            }
            let geom_keys = geom_keys_from_descs(&host_geoms, &pb.topology);
            // If the title requested PERFORM_UPDATE, ensure ALLOW_UPDATE is set
            // so even a first-time fallback rebuild is refittable on subsequent frames.
            let mut cur_base_flags = pb.flags.0 & !PERFORM_UPDATE;
            if pb.was_update_req {
                cur_base_flags |= ALLOW_UPDATE;
            }

            // Attempt a spec-compliant DXR 1.1 BLAS PERFORM_UPDATE refit when
            // source exists with ALLOW_UPDATE, identical base flags, and exact
            // geometry topology parity (no PrebuildInfo COM call needed!).
            let refit_match: Option<(Arc<HostAs>, Arc<HostAs>, i32, u64)> = if pb.was_update_req
                && refit_on
                && pb.source_va != 0
            {
                enum RefitPlan {
                    Ready(Arc<HostAs>, Arc<HostAs>, i32, u64),
                    AllocDest(Arc<HostAs>),
                    None,
                }
                let plan = {
                    let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
                    // A source not built yet (its list not submitted,
                    // [`HostAs::built`]) is never refitted from: a full
                    // build in its place.
                    let unbuilt = map.get(&pb.source_va).is_some_and(|e| !e.built.load(Ordering::Acquire));
                    if unbuilt {
                        NOT_BUILT[4].fetch_add(1, Ordering::Relaxed);
                    }
                    if !unbuilt
                        && let Some(src_entry) = map.get(&pb.source_va)
                        && src_entry.kind == AsKind::Blas
                        && src_entry.allow_update
                        && src_entry.update_scratch > 0
                        && (cur_base_flags & !ALLOW_COMPACT)
                            == (src_entry.base_flags & !ALLOW_COMPACT)
                        && src_entry.geom_keys == geom_keys
                    {
                        let uf = src_entry.base_flags | PERFORM_UPDATE;
                        let us = src_entry.update_scratch;
                        // (A request that waited is never refitted in place
                        // nor into a built structure: [`PreparedBlas::fresh`].)
                        if pb.dest_va == pb.source_va && Arc::strong_count(src_entry) == 1 && !pb.fresh {
                            let a = src_entry.clone();
                            RefitPlan::Ready(a.clone(), a, uf, us)
                        } else if let Some(dst_entry) = map.get(&pb.dest_va)
                            && dst_entry.kind == AsKind::Blas
                            && dst_entry.gpu_va != src_entry.gpu_va
                            && dst_entry.size >= src_entry.size
                            && dst_entry.allow_update == src_entry.allow_update
                            && dst_entry.base_flags == src_entry.base_flags
                            && dst_entry.update_scratch == src_entry.update_scratch
                            && dst_entry.geom_keys == src_entry.geom_keys
                            && Arc::strong_count(dst_entry) == 1
                            && !pb.fresh
                        {
                            RefitPlan::Ready(src_entry.clone(), dst_entry.clone(), uf, us)
                        } else {
                            RefitPlan::AllocDest(src_entry.clone())
                        }
                    } else {
                        RefitPlan::None
                    }
                };
                match plan {
                    RefitPlan::Ready(src_as, dest_as, uf, us) => Some((src_as, dest_as, uf, us)),
                    RefitPlan::AllocDest(src_as) => self
                        .alloc_or_reuse_as(
                            pb.dest_va,
                            AsKind::Blas,
                            src_as.size,
                            src_as.allow_update,
                            src_as.base_flags,
                            src_as.update_scratch,
                            src_as.geom_keys.clone(),
                            src_as.num_descs,
                            true,
                        )
                        .map(|dest_as| {
                            let uf = src_as.base_flags | PERFORM_UPDATE;
                            let us = src_as.update_scratch;
                            (src_as, dest_as, uf, us)
                        }),
                    RefitPlan::None => None,
                }
            } else {
                None
            };

            let (ready_flags, dest_as, src_as, source_gpu_va, scratch_need, is_refit, need) =
                if let Some((src_as, dest_as, update_flags, update_scratch)) = refit_match {
                    let src_va = src_as.gpu_va;
                    // (A refit's destination holds the source's: `RefitPlan`.)
                    let need = src_as.size.min(dest_as.size);
                    (
                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(update_flags),
                        dest_as,
                        Some(src_as),
                        src_va,
                        update_scratch,
                        true,
                        need,
                    )
                } else {
                    let build_flags =
                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(cur_base_flags);
                    let allow_update = (cur_base_flags & ALLOW_UPDATE) != 0;
                    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                        Flags: build_flags,
                        NumDescs: host_geoms.len() as u32,
                        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                            pGeometryDescs: host_geoms.as_ptr(),
                        },
                    };
                    let mut info =
                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
                    let asked = std::time::Instant::now();
                    // SAFETY: valid inputs and out pointer.
                    unsafe {
                        self.device5
                            .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info)
                    };
                    CPU[3].fetch_add(asked.elapsed().as_micros() as u64, Ordering::Relaxed);
                    CPU[4].fetch_add(1, Ordering::Relaxed);
                    let update_scratch = if allow_update {
                        info.UpdateScratchDataSizeInBytes
                    } else {
                        0
                    };
                    let Some(dest_as) = self.alloc_or_reuse_as(
                        pb.dest_va,
                        AsKind::Blas,
                        info.ResultDataMaxSizeInBytes,
                        allow_update,
                        cur_base_flags,
                        update_scratch,
                        geom_keys,
                        host_geoms.len() as u32,
                        pb.fresh,
                    ) else {
                        // No card memory for it (`no_card_memory`): one
                        // there before stays; else it counts as evicted,
                        // masked, and is built again when named (#3706).
                        let had = self.as_map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&pb.dest_va);
                        if !had {
                            self.lru.lock().unwrap_or_else(|e| e.into_inner()).evict(pb.dest_va);
                            self.as_map_version.fetch_add(1, Ordering::Release);
                        }
                        continue;
                    };
                    (
                        build_flags,
                        dest_as,
                        None,
                        0,
                        info.ScratchDataSizeInBytes,
                        false,
                        info.ResultDataMaxSizeInBytes,
                    )
                };

            // `VICTORY_HW_RT_CHECK=1`: a build DXR would not take as given is
            // not recorded; its structure stays as it was (one not built yet
            // is masked) ([`build_problem`]).
            if check_mode() {
                let source_built = src_as.as_ref().is_some_and(|s| s.built.load(Ordering::Acquire));
                // (Scratch is placed at the wave's start: checked as set.)
                if let Some(why) =
                    build_problem(dest_as.gpu_va, dest_as.size, need, 256, is_refit, source_gpu_va, source_built, &host_geoms)
                {
                    let n = CHECKED[0].fetch_add(1, Ordering::Relaxed);
                    if n < 16 {
                        tracing::warn!(
                            "hardware RT check: BLAS {:#x} ({}) not built: {why}",
                            pb.dest_va,
                            if is_refit { "refit" } else { "build" }
                        );
                    }
                    continue;
                }
            }

            let need_aligned = scratch_need.max(256).next_multiple_of(256);
            let dest_gpu = dest_as.gpu_va;
            // Ranges, not only addresses: a build whose destination lies in
            // what another build of the wave writes or reads waits for it
            // (a barrier between). Ranges that overlap without being the
            // same structure should never be (the arena gives disjoint
            // ones); they are counted and said ([`WAVE_OVERLAPS`]).
            let dest_range = (dest_gpu, dest_as.size);
            let src_range = src_as.as_ref().map(|s| (s.gpu_va, s.size));
            if let Some(s) = src_range
                && s.0 != dest_gpu
                && ranges_overlap(s, dest_range)
            {
                // (DXR takes a refit in place or into a disjoint range only:
                // not recorded, its structure as it was.)
                wave_overlap(pb.dest_va, "the source it is refitted from (the refit is not recorded),", dest_range, s);
                continue;
            }
            let hazard = wave.iter().any(|w| {
                let w_dest = (w.dest_as.gpu_va, w.dest_as.size);
                let w_src = w.src_as.as_ref().map(|s| (s.gpu_va, s.size));
                let mut hit = false;
                for (mine, theirs, what) in [
                    (Some(dest_range), Some(w_dest), "(its destination) another build's destination in its wave, built after it:"),
                    (src_range, Some(w_dest), "(its source) another build's destination in its wave, built after it:"),
                    (Some(dest_range), w_src, "(its destination) another build's source in its wave, built after it:"),
                ] {
                    if let (Some(a), Some(b)) = (mine, theirs)
                        && ranges_overlap(a, b)
                    {
                        hit = true;
                        if a.0 != b.0 {
                            wave_overlap(pb.dest_va, what, a, b);
                        }
                    }
                }
                hit
            });
            // (`VICTORY_HW_RT_CHECK=1`: one build a wave, a barrier between.)
            if !wave.is_empty()
                && (check_mode()
                    || hazard
                    || wave.len() >= wave_most()
                    || wave_scratch + need_aligned > MAX_WAVE_SCRATCH)
            {
                self.emit_blas_wave(list, list4, &mut wave, wave_scratch);
                wave_scratch = 0;
            }
            let scratch_off = wave_scratch;
            wave_scratch += need_aligned;
            wave.push(ReadyBlas {
                inputs: pb.inputs,
                key: pb.dest_va,
                source_key: pb.source_va,
                was_update_req: pb.was_update_req,
                is_refit,
                flags: ready_flags,
                geoms: host_geoms,
                dest_as,
                src_as,
                source_gpu_va,
                scratch_off,
                postbuild: pb.postbuild,
            });
        }
        self.emit_blas_wave(list, list4, &mut wave, wave_scratch);
    }

    /// What a BLAS request costs ([`Budget`]): a refit only when its source
    /// can be refitted.
    fn job_of(&self, b: &OwnedBuild) -> BlasJob {
        if b.is_rehydrate {
            return BlasJob::Rehydrate;
        }
        let update = b.flags & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32 != 0;
        if update && b.source_va != 0 && blas_refit_enabled() {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            if map.get(&b.source_va).is_some_and(|e| e.kind == AsKind::Blas && e.allow_update) {
                return BlasJob::Refit;
            }
        }
        BlasJob::Build
    }

    /// The BLAS requests `new` (in the title's order) within the frame's
    /// budget, after those waiting from earlier frames (oldest first); the
    /// rest waits ([`Backlog`]), its instances masked in the TLAS meanwhile.
    /// A request with postbuild info is never deferred (the title reads it).
    /// Given in chunks, each behind a DRED marker naming its counts.
    fn blas_work(&self, list: &HostList, bound: &mut bool, mut new: Vec<OwnedBuild>) {
        // The postbuild sizes (compacted and current size) are the size told
        // at prebuild ([`postbuild_answer`]): answered now, in this list, so
        // the build itself waits in the frame's budget like any other (its
        // instances masked until it is built). Only a serialization size
        // needs the structure: those builds are still given at once. (The
        // lost devices of 2026-12-03: 85-90 % of the builds carried postbuild
        // info, so the caps held for few; a list took some 500 builds.)
        if !beside() {
            let mut answers: Vec<(u64, Vec<(u64, u32)>)> = Vec::new();
            for b in new.iter_mut().filter(|b| b.dest_va != 0 && !b.is_tlas && !b.postbuild.is_empty()) {
                let (now, later): (Vec<(u64, u32)>, Vec<(u64, u32)>) = b
                    .postbuild
                    .iter()
                    .copied()
                    .partition(|&(_, t)| !matches!(postbuild_answer(t, 0), PostbuildAnswer::Host(..)));
                if now.is_empty() {
                    continue;
                }
                let told = self
                    .host_prebuild(false, b.flags, b.num_descs, &b.geometries)
                    .map_or(256, |info| info.ResultDataMaxSizeInBytes);
                answers.push((told, now));
                b.postbuild = later;
            }
            if !answers.is_empty()
                && let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>()
            {
                for (told, descs) in &answers {
                    self.emit_postbuild(list, &list4, 0, *told, descs);
                    ANSWERED_AT_ONCE.fetch_add(descs.len() as u64, Ordering::Relaxed);
                }
            }
        }
        let mut go: Vec<(OwnedBuild, BlasJob, u64)> = Vec::new();
        // The destinations of requests that waited ([`PreparedBlas::fresh`]).
        let mut fresh: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let frame = crate::frame::current();
        let moved = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let BlasQueue { budget, waiting } = &mut *q;
            let mut moved = false;
            if let Some((given, deferred)) = budget.roll(frame) {
                PREP_AT_FRAME.store(STATS[12].load(Ordering::Relaxed), Ordering::Relaxed);
                BUDGET[6].fetch_max(u64::from(given), Ordering::Relaxed);
                BUDGET[7].fetch_max(u64::from(deferred), Ordering::Relaxed);
                if !waiting.is_empty() {
                    BUDGET[3].fetch_add(1, Ordering::Relaxed);
                }
                // Once a frame (#3706): the evicted BLASes an instance named
                // wait for their build again, behind those waiting; then,
                // past the BLAS budget, the least recently named go.
                let wanted = self.lru.lock().unwrap_or_else(|e| e.into_inner()).take_wanted();
                // The card tight and the budget full: they stay evicted, their
                // instances masked (named again later, asked for again then).
                let wanted = if BLAS_FULL.load(Ordering::Relaxed) {
                    LRU_TIGHT[1].fetch_add(wanted.len() as u64, Ordering::Relaxed);
                    Vec::new()
                } else {
                    wanted
                };
                for (key, recipe) in wanted {
                    LRU[3].fetch_add(1, Ordering::Relaxed);
                    // `VICTORY_HW_RT_REBUILD_CHECK`: only from inputs as they
                    // were when the request was last prepared; else it stays
                    // evicted, its instances masked.
                    match rebuild_verdict(rebuild_check(), recipe.marks.as_deref(), InputMark::holds) {
                        Rebuild::Given => {
                            if rebuild_check() {
                                REBUILD[2].fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        why => {
                            let n = REBUILD[usize::from(why == Rebuild::NoMarks)].fetch_add(1, Ordering::Relaxed);
                            if n < 4 {
                                tracing::info!(
                                    "hardware RT: rebuild after eviction of BLAS {key:#x} refused: {} (VICTORY_HW_RT_REBUILD_CHECK=0: \
                                     built as before); its instances stay masked until the title asks for it again",
                                    if why == Rebuild::NoMarks { "its request was never prepared" } else { "inputs changed since the request" }
                                );
                            }
                            self.lru.lock().unwrap_or_else(|e| e.into_inner()).refuse(key, recipe);
                            continue;
                        }
                    }
                    let (job, bytes) = (self.job_of(&recipe), input_bytes(&recipe));
                    moved |= waiting.push(key, recipe, job, bytes);
                }
                let held: std::collections::HashSet<u64> = waiting.keys().collect();
                self.evict_over_budget(frame, &held);
            }
            let mut taken: HashMap<u64, usize> = HashMap::new();
            // Past the frame's time box of preparation, builds and
            // rehydrates wait for the next frame (refits too, from the
            // backlog); those with postbuild info never wait.
            let boxed = prep_boxed();
            let backlog = if boxed { Vec::new() } else { waiting.take(budget) };
            for (key, b, job) in backlog {
                moved = true;
                fresh.insert(key);
                taken.insert(key, go.len());
                let bytes = input_bytes(&b);
                go.push((b, job, bytes));
            }
            {
                let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
                for b in new.iter().filter(|b| b.dest_va != 0 && !b.is_tlas) {
                    note_keyed(b.dest_va);
                    lru.asked(b, frame);
                }
            }
            for b in new {
                if b.dest_va == 0 || b.is_tlas {
                    continue;
                }
                let (job, bytes) = (self.job_of(&b), input_bytes(&b));
                let key = b.dest_va;
                if let Some(&at) = taken.get(&key) {
                    // Taken from the backlog just now: the newer request
                    // in its place.
                    go[at] = (b, job, bytes);
                    continue;
                }
                if waiting.contains(key) {
                    if b.postbuild.is_empty() {
                        waiting.push(key, b, job, bytes);
                        continue;
                    }
                    waiting.remove(key);
                    moved = true;
                }
                if !b.postbuild.is_empty() {
                    budget.force(job, bytes);
                    BUDGET[5].fetch_add(1, Ordering::Relaxed);
                    go.push((b, job, bytes));
                } else if !(boxed && job != BlasJob::Refit) && budget.admit(job, bytes) {
                    go.push((b, job, bytes));
                } else {
                    if boxed && job != BlasJob::Refit {
                        TIME_BOXED[0].fetch_add(1, Ordering::Relaxed);
                    }
                    let i = match job {
                        BlasJob::Build => 0,
                        BlasJob::Rehydrate => 1,
                        BlasJob::Refit => 2,
                    };
                    BUDGET[i].fetch_add(1, Ordering::Relaxed);
                    budget.deferred += 1;
                    moved |= waiting.push(key, b, job, bytes);
                }
            }
            BUDGET[8].fetch_max(waiting.len() as u64, Ordering::Relaxed);
            {
                let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
                if !lru.rebuilding.is_empty() {
                    for (b, ..) in &go {
                        if lru.rebuilding.remove(&b.dest_va) {
                            LRU[2].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            moved
        };
        if moved {
            // The remap table masks those waiting, names those built.
            self.as_map_version.fetch_add(1, Ordering::Release);
        }
        if go.is_empty() {
            return;
        }
        let bytes: Vec<u64> = go.iter().map(|g| g.2).collect();
        let parts = chunks(&bytes, CHUNK_BUILDS, CHUNK_BYTES);
        let count = parts.len();
        let mut go = go.into_iter();
        let mut put_back: Vec<OwnedBuild> = Vec::new();
        for (k, r) in parts.into_iter().enumerate() {
            let chunk: Vec<(OwnedBuild, BlasJob, u64)> = go.by_ref().take(r.len()).collect();
            BUDGET[4].fetch_add(1, Ordering::Relaxed);
            // A marker before each chunk (diagnostics, `VICTORY_D3D12_DRED=1`):
            // a device removal among the structure builds names it (#3706).
            #[cfg(feature = "diagnostics")]
            {
                let n = |j: BlasJob| chunk.iter().filter(|c| c.1 == j).count();
                let (builds, rehydrates, refits) = (n(BlasJob::Build), n(BlasJob::Rehydrate), n(BlasJob::Refit));
                let mb = chunk.iter().map(|c| c.2).sum::<u64>() as f64 / (1 << 20) as f64;
                let first = chunk.first().map_or(0, |c| c.0.dest_va);
                list.note_op(|| {
                    format!(
                        "hardware RT: BLAS chunk {} of {count}: {builds} builds, {rehydrates} rehydrates, {refits} \
                         refits, {mb:.1} MB inputs, first {first:#x}",
                        k + 1
                    )
                });
            }
            #[cfg(not(feature = "diagnostics"))]
            let _ = (k, count);
            let builds: Vec<OwnedBuild> = chunk.into_iter().map(|c| c.0).collect();
            let back = self.execute_blas_batch(list, bound, &builds, &fresh, true);
            put_back.extend(back);
        }
        // Hardware ray tracing: those the time box stopped inside a batch
        // wait for the next frame, first in the backlog; their instances are
        // masked meanwhile (the remap table names those waiting).
        if !put_back.is_empty() {
            let n = put_back.len() as u64;
            let back: Vec<(u64, OwnedBuild, BlasJob, u64)> = put_back
                .into_iter()
                .map(|b| {
                    let (job, bytes) = (self.job_of(&b), input_bytes(&b));
                    (b.dest_va, b, job, bytes)
                })
                .collect();
            {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.budget.deferred += n as u32;
                q.waiting.put_back(back);
            }
            TIME_BOXED[1].fetch_add(n, Ordering::Relaxed);
            self.as_map_version.fetch_add(1, Ordering::Release);
        }
    }

    /// A copy (or compaction) from `src` to `dest`: a build of `src` that
    /// waits is given now, before it; one of `dest` is dropped (the copy
    /// replaces it).
    fn copy_waiting(&self, list: &HostList, bound: &mut bool, dest: u64, src: u64) {
        let (from, dropped) = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let from = q.waiting.remove(src);
            if let Some((_, job, bytes)) = &from {
                q.budget.force(*job, *bytes);
                BUDGET[5].fetch_add(1, Ordering::Relaxed);
            }
            (from, q.waiting.remove(dest).is_some())
        };
        if from.is_some() || dropped {
            self.as_map_version.fetch_add(1, Ordering::Release);
        }
        if let Some((b, _, _)) = from {
            BUDGET[4].fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("hardware RT: BLAS chunk for a copy: 1 waiting build {src:#x} (to {dest:#x})"));
            // (Not boxed: the copy needs it now.)
            self.execute_blas_batch(list, bound, std::slice::from_ref(&b), &std::collections::HashSet::from([src]), false);
        }
    }

    /// `bound`: set when it bound a pipeline of its own (the sanitising
    /// copies; the title's is set again before its next dispatch). `fresh`:
    /// the destinations of requests that waited ([`PreparedBlas::fresh`]).
    /// `boxable` (hardware ray tracing): the frame's time box
    /// ([`prep_box_us`]) holds between builds: builds and rehydrates (not
    /// refits, not those with postbuild info) past it are not prepared but
    /// returned, to wait for the next frame.
    fn execute_blas_batch(
        &self,
        list: &HostList,
        bound: &mut bool,
        builds: &[OwnedBuild],
        fresh: &std::collections::HashSet<u64>,
        boxable: bool,
    ) -> Vec<OwnedBuild> {
        let _span = crate::timeline::span("hwrt: BLAS batch");
        let mut put_back = Vec::new();
        let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
            return put_back;
        };
        let started = std::time::Instant::now();
        // The card's time by pass (`VICTORY_PASS_STAMPS=1`): the inputs'
        // sanitising and the barriers that wait for it; the waves inside it
        // stamp their own ([`HwRtManager::emit_blas_wave`]).
        let _sanitising = list.pass_ours(crate::host::passes::Ours::Sanitise);
        let mut stage: Vec<u8> = Vec::new();
        let mut work = Work::default();
        let mut prepared: Vec<PreparedBlas<'_>> = Vec::with_capacity(builds.len().min(64));
        let most = if boxable { prep_box_us() } else { 0 };
        // (`VICTORY_HW_RT_REBUILD_CHECK`: each build prepared, with what its
        // inputs read held; given to the recipes at the end, one lock.)
        let mut marked_builds: Vec<(&OwnedBuild, Arc<[InputMark]>)> = Vec::new();

        for b in builds {
            if b.dest_va == 0 || b.is_tlas {
                continue;
            }
            let want_compaction = b.postbuild.iter().any(|&(_, kind)| kind == 0);
            let mut flags = pc_build_flags(b.flags, want_compaction);
            let was_update_req = (flags.0 as u32
                & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32)
                != 0;
            // (Hardware ray tracing: the time box between builds. The
            // frame's first build always goes: nothing waits for ever.)
            if most != 0
                && b.postbuild.is_empty()
                && (b.is_rehydrate || !was_update_req)
                && prep_spent_us(started.elapsed()) > most
            {
                put_back.push(b.clone());
                continue;
            }
            // Clear PERFORM_UPDATE during geometry preparation; `flush_blas_batch`
            // re-enables it only when DXR 1.1 flag/topology parity is verified.
            flags.0 &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;

            let mut host_geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC> =
                Vec::with_capacity(b.geometries.len());
            let mut topology: Vec<u64> = Vec::with_capacity(b.geometries.len());
            let mut patches: Vec<(usize, u8)> = Vec::new();

            // Every geometry of the title's keeps its place (`GeometryIndex`):
            // one that cannot be given is given inactive, and why is counted.
            let geometries = std::time::Instant::now();
            // (Hardware ray tracing, `VICTORY_HW_RT_CHECK=1`: each geometry's
            // inputs, for the markers and the record of the last builds.)
            let mut inputs = String::new();
            // (`VICTORY_HW_RT_REBUILD_CHECK`: what the inputs read held,
            // kept with the request's recipe below.)
            let check = rebuild_check();
            let mut marks: Vec<InputMark> = Vec::new();
            for g in &b.geometries {
                let gi = host_geoms.len();
                if check_mode() && gi < 8 {
                    use std::fmt::Write;
                    let _ = write!(inputs, "{}g{gi}: {}", if gi == 0 { "" } else { "; " }, check_inputs_text(g));
                }
                let marked = marks.len();
                let fallback = |marks: &mut Vec<InputMark>| {
                    if check {
                        marks.truncate(marked);
                        fallback_marks(g, marks);
                    }
                };
                match *g {
                    OwnedGeometry::Triangles { flags: gflags, index_buffer, .. } => {
                        let marks_here = check.then_some(&mut marks);
                        match self.prepare_triangles(list, &list4, bound, b, g, &mut stage, &mut work, was_update_req, marks_here) {
                            Ok((desc, staged)) => {
                                for (bit, kind) in [(1u8, 1u8), (2, 2), (4, 3)] {
                                    if staged & bit != 0 {
                                        patches.push((gi, kind));
                                    }
                                }
                                // SAFETY: a `TRIANGLES` descriptor of ours.
                                let indexed = unsafe { desc.Anonymous.Triangles.IndexCount } != 0;
                                host_geoms.push(desc);
                                topology.push(if indexed { index_buffer } else { 0 });
                            }
                            Err(why) => {
                                note_inactive(why, || geometry_line(b, g));
                                fallback(&mut marks);
                                host_geoms.push(self.inactive_geometry(true, gflags));
                                topology.push(0);
                            }
                        }
                    }
                    OwnedGeometry::Aabbs { flags: gflags, count, start_address, stride } => {
                        let desc = match self.prepare_aabbs(
                            list,
                            &list4,
                            bound,
                            &mut work,
                            b,
                            was_update_req,
                            (gflags, count, start_address, stride),
                        ) {
                            Ok(desc) => {
                                if check {
                                    marks.push(InputMark::of_range(start_address, aabb_span(count, stride).unwrap_or(0)));
                                }
                                desc
                            }
                            Err(why) => {
                                note_inactive(why, || geometry_line(b, g));
                                fallback(&mut marks);
                                self.inactive_geometry(false, gflags)
                            }
                        };
                        host_geoms.push(desc);
                        topology.push(0);
                    }
                }
            }
            CPU[0].fetch_add(geometries.elapsed().as_micros() as u64, Ordering::Relaxed);
            if check {
                marked_builds.push((b, Arc::from(marks)));
            }

            if !host_geoms.is_empty() {
                prepared.push(PreparedBlas {
                    dest_va: b.dest_va,
                    source_va: b.source_va,
                    was_update_req,
                    flags,
                    geoms: host_geoms,
                    topology,
                    fresh: fresh.contains(&b.dest_va),
                    patches,
                    postbuild: &b.postbuild,
                    inputs,
                });
                // Cap per-chunk staging buffer at 16 MiB so large initial rehydrate
                // batches stay friendly to upload-chunk pooling.
                if stage.len() >= (16 << 20) {
                    self.flush_blas_batch(list, &list4, &mut stage, &mut prepared, &mut work);
                }
            }
        }
        self.flush_blas_batch(list, &list4, &mut stage, &mut prepared, &mut work);
        if !marked_builds.is_empty() {
            let mut lru = self.lru.lock().unwrap_or_else(|e| e.into_inner());
            for (b, marks) in marked_builds {
                lru.prepared(b, marks);
            }
        }
        STATS[12].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        put_back
    }

    /// A procedural geometry as the build is given it, or why it cannot be.
    /// Its boxes are copied on the card (`copy_aabb`) at every build and
    /// refit: a box not finite, farther than 1e10 or inverted (min past max)
    /// is given inactive, or a point where the structure may be refitted.
    #[allow(clippy::too_many_arguments)]
    fn prepare_aabbs(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        bound: &mut bool,
        work: &mut Work,
        b: &OwnedBuild,
        was_update_req: bool,
        (gflags, count, start_address, stride): (u32, u64, u64, u64),
    ) -> Result<D3D12_RAYTRACING_GEOMETRY_DESC, Inactive> {
        if start_address == 0 || count == 0 {
            return Err(Inactive::ZeroCounts);
        }
        if !aabb_stride_ok(stride) {
            return Err(Inactive::Alignment);
        }
        let bytes = aabb_span(count, stride).ok_or(Inactive::BadFormat)?;
        let sh = crate::shadow::find(start_address, bytes).ok_or(Inactive::NoHostCopy)?;
        sh.refresh(list, start_address, bytes);
        list.keep(&sh.buffer);
        let host_aabb = sh.gpu(start_address);
        if host_aabb == 0 {
            return Err(Inactive::NoHostCopy);
        }
        if !host_aabb.is_multiple_of(8) {
            return Err(Inactive::Alignment);
        }
        let boxes = u32::try_from(count).ok().filter(|&n| n <= SANITIZE_MOST).ok_or(Inactive::TooLarge)?;
        let stride = if stride == 0 { 24 } else { stride };
        let dst = self.work(list, work, u64::from(boxes) * 24).ok_or(Inactive::NoMemory)?;
        let updatable =
            was_update_req || b.flags & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32 != 0;
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("hardware RT: box copy, {boxes} boxes"));
        self.sanitize(list4, &self.copy_aabb_pso, host_aabb, dst, boxes, stride as u32, if updatable { 0x100 } else { 0 });
        *bound = true;
        SANITY[6].fetch_add(1, Ordering::Relaxed);
        Ok(D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                    AABBCount: count,
                    AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: dst, StrideInBytes: 24 },
                },
            },
        })
    }

    /// A triangle geometry as the build is given it, and which of its
    /// addresses are offsets into `stage` (bits: 1 vertices, 2 indices, 4
    /// transform); or why it cannot be given. Indices are in range of the
    /// vertex count given and positions sane whatever the title's buffers
    /// hold: decoded on the CPU with [`sane_triangle`] / [`sane_position`],
    /// else copied on the card (`clamp_ib`, `copy_vb`) at every build and
    /// refit. What the CPU reads of the title's memory it reads through
    /// [`read_title`]; decodes of a BLAS built or refitted again come from
    /// the caches while the bytes hold ([`HwRtManager::cached_decode`]).
    #[allow(clippy::too_many_arguments)]
    fn prepare_triangles(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        bound: &mut bool,
        b: &OwnedBuild,
        g: &OwnedGeometry,
        stage: &mut Vec<u8>,
        work: &mut Work,
        was_update_req: bool,
        mut marks: Option<&mut Vec<InputMark>>,
    ) -> Result<(D3D12_RAYTRACING_GEOMETRY_DESC, u8), Inactive> {
        // (`VICTORY_HW_RT_REBUILD_CHECK`: what each input read held.)
        let marking = marks.is_some();
        let mut mark = |m: InputMark| {
            if let Some(marks) = marks.as_mut() {
                marks.push(m);
            }
        };
        let OwnedGeometry::Triangles {
            flags: gflags,
            transform3x4,
            tx,
            index_format,
            vertex_format,
            index_count,
            vertex_count,
            index_buffer,
            vertex_buffer,
            vertex_stride,
        } = *g
        else {
            return Err(Inactive::BadFormat);
        };
        if vertex_buffer == 0 || vertex_count == 0 {
            return Err(Inactive::ZeroCounts);
        }
        // Hardware ray tracing: a transform not sane at the title's call
        // leaves the geometry inactive (before any work is recorded for it).
        match tx {
            TitleTx::Bad(TxBad::NotReadable) => return Err(Inactive::NotReadable),
            TitleTx::Bad(_) => return Err(Inactive::Transform),
            _ => {}
        }
        let mut staged = 0u8;
        // Bit 15 of StrideInBytes is title's winding-flip flag
        // for meshlet index buffers (`LoadTriangles`: `s14 >> 15`).
        let flip_winding = (vertex_stride & 0x8000) != 0;
        let actual_stride = vertex_stride & 0x7FFF;

        // Where the vertices come from: decoded (sane already), or the
        // title's buffer on the card.
        let (mut vfmt, mut host_vb, mut vstride, vb_staged) = if vertex_format == TITLE_QUANT24_VFMT {
            let (at, in_stage) = if b.is_rehydrate {
                // Static rehydrated BLASes are built once: into the batch's
                // shared upload chunk.
                let d = decode_title_quant24_vb(vertex_buffer, vertex_count, actual_stride, stage)?;
                mark(InputMark::of_print(d.print));
                let qn = STATS[8].fetch_add(1, Ordering::Relaxed);
                if qn < 6 {
                    tracing::debug!(
                        idx = qn,
                        rehydrate = b.is_rehydrate,
                        dest = format_args!("{:#x}", b.dest_va),
                        vcount = vertex_count,
                        swizzle = d.swizzle,
                        bias = ?d.bias,
                        scale = ?d.scale,
                        v0 = ?d.first,
                        "hwrt: decoded the title's quant24 3D vertex buffer"
                    );
                }
                STATS[15].fetch_add(u64::from(vertex_count) * 12, Ordering::Relaxed);
                (d.at, true)
            } else {
                // Built or refitted again: decoded once while the bytes hold.
                let key = (vertex_buffer, vertex_count, actual_stride);
                let (va, _, print) = self.cached_decode(list, &self.decoded_vbs, key, 1, |bytes| {
                    note_keyed(vertex_buffer);
                    let d = decode_title_quant24_vb(vertex_buffer, vertex_count, actual_stride, bytes)?;
                    STATS[8].fetch_add(1, Ordering::Relaxed);
                    Ok((vertex_count, d.print))
                })?;
                mark(InputMark::of_print(print));
                (va, false)
            };
            if in_stage {
                staged |= 1;
            }
            (DXGI_FORMAT_R32G32B32_FLOAT, at, 12u64, true)
        } else {
            let vfmt = pc_vertex_format(vertex_format);
            let Some(valign) = dxr_vertex_align(vfmt) else {
                return Err(Inactive::BadFormat);
            };
            let fmt_sz = format_bytes(vfmt);
            let vstride = if actual_stride != 0 { actual_stride } else { fmt_sz };
            let vbytes = u64::from(vertex_count.saturating_sub(1))
                .saturating_mul(vstride)
                .saturating_add(fmt_sz.max(vstride))
                .max(16);
            let sh = crate::shadow::find(vertex_buffer, vbytes).ok_or(Inactive::NoHostCopy)?;
            sh.refresh(list, vertex_buffer, vbytes);
            list.keep(&sh.buffer);
            if marking {
                mark(InputMark::of_range(vertex_buffer, vbytes));
            }
            let host_vb = sh.gpu(vertex_buffer);
            if host_vb == 0 {
                return Err(Inactive::NoHostCopy);
            }
            if !host_vb.is_multiple_of(valign) || !vstride.is_multiple_of(valign) {
                return Err(Inactive::Alignment);
            }
            (vfmt, host_vb, vstride, false)
        };

        let (host_ib, icount, ifmt_eff, vcount_eff) = if index_format == TITLE_MESHLET_IFMT {
            if index_buffer == 0 || index_count < 3 {
                return Err(Inactive::ZeroCounts);
            }
            // Decoded on the CPU: triangles out of range are `0,0,0`
            // ([`sane_triangle`]).
            let (ib, decoded_icount) = if !b.is_rehydrate {
                // Dynamic/skinned BLASes rebuild every frame with the same
                // meshlet IB: decoded once while its bytes hold.
                let key = (index_buffer & !3, index_count, vertex_count, flip_winding);
                let (va, n, print) = self.cached_decode(list, &self.decoded_ibs, key, 0, |bytes| {
                    note_keyed(index_buffer & !3);
                    let (_, n, print) = decode_title_meshlet_ib(index_buffer, index_count, vertex_count, flip_winding, bytes)?;
                    STATS[9].fetch_add(1, Ordering::Relaxed);
                    Ok((n, print))
                })?;
                mark(InputMark::of_print(print));
                (va, n)
            } else {
                // Static rehydrated BLASes are built once: pack into the
                // shared batch upload chunk without allocating per-mesh buffers.
                let (off, n, print) = decode_title_meshlet_ib(index_buffer, index_count, vertex_count, flip_winding, stage)?;
                mark(InputMark::of_print(print));
                STATS[9].fetch_add(1, Ordering::Relaxed);
                STATS[15].fetch_add(u64::from(n) * 2, Ordering::Relaxed);
                staged |= 2;
                (off, n)
            };
            (ib, decoded_icount, DXGI_FORMAT_R16_UINT, vertex_count)
        } else {
            let ifmt = pc_index_format(index_format);
            if index_count > 0 || (index_buffer != 0 && ifmt != DXGI_FORMAT_UNKNOWN) {
                if index_buffer == 0 || index_count < 3 {
                    return Err(Inactive::ZeroCounts);
                }
                if !matches!(ifmt, DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT) {
                    return Err(Inactive::BadFormat);
                }
                let icount = (index_count / 3) * 3;
                let isize = if ifmt == DXGI_FORMAT_R16_UINT { 2u64 } else { 4u64 };
                let ibytes = u64::from(icount).saturating_mul(isize).max(4);
                let sh = crate::shadow::find(index_buffer, ibytes).ok_or(Inactive::NoHostCopy)?;
                sh.refresh(list, index_buffer, ibytes);
                list.keep(&sh.buffer);
                if marking {
                    mark(InputMark::of_range(index_buffer, ibytes));
                }
                let host_ib = sh.gpu(index_buffer);
                if host_ib == 0 {
                    return Err(Inactive::NoHostCopy);
                }
                if !host_ib.is_multiple_of(isize) {
                    return Err(Inactive::Alignment);
                }
                let mut eff_vc = vertex_count;
                // Shared terrain/patch pools sometimes pass a sub-patch
                // `vertex_count` smaller than `max_idx + 1`: widen the vertex
                // count when the same shadow buffer covers it. What the CPU
                // reads is a hint only (a buffer it cannot read, or one the
                // card writes, may hold other indices): the indices the build
                // reads are clamped on the card against the count given. A
                // BLAS built or refitted again scans its indices once (the
                // first time), not at every request.
                let ib_key = (index_buffer, icount, ifmt.0);
                let cached_max = if b.is_rehydrate {
                    None
                } else {
                    self.validated_ibs.read().unwrap_or_else(|e| e.into_inner()).get(&ib_key).copied()
                };
                let scanned_max = if let Some(m) = cached_max {
                    Some(m)
                } else if let Some(bytes) = read_title(index_buffer, u64::from(icount) * isize) {
                    let m: u32 = if isize == 2 {
                        bytes.chunks_exact(2).map(|c| u32::from(u16::from_le_bytes([c[0], c[1]]))).max().unwrap_or(0)
                    } else {
                        bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).max().unwrap_or(0)
                    };
                    if !b.is_rehydrate {
                        note_keyed(index_buffer);
                        self.validated_ibs.write().unwrap_or_else(|e| e.into_inner()).insert(ib_key, m);
                    }
                    Some(m)
                } else {
                    None
                };
                if let Some(max_idx) = scanned_max
                    && max_idx >= vertex_count
                {
                    let exp_vc = max_idx.saturating_add(1);
                    let exp_bytes = u64::from(max_idx)
                        .saturating_mul(vstride)
                        .saturating_add(format_bytes(vfmt).max(vstride));
                    if !vb_staged
                        && let Some(sh_exp) = crate::shadow::find(vertex_buffer, exp_bytes)
                        && sh_exp.gpu(vertex_buffer) == host_vb
                    {
                        sh_exp.refresh(list, vertex_buffer, exp_bytes);
                        list.keep(&sh_exp.buffer);
                        eff_vc = exp_vc;
                    } else {
                        // Before, the whole geometry was left out (and those
                        // after it took its `GeometryIndex`): now only its
                        // triangles past the vertex count degenerate.
                        SANITY[3].fetch_add(1, Ordering::Relaxed);
                        static OOB_IB: AtomicU64 = AtomicU64::new(0);
                        if OOB_IB.fetch_add(1, Ordering::Relaxed) < 16 {
                            tracing::warn!(
                                rehydrate = b.is_rehydrate,
                                dest = format_args!("{:#x}", b.dest_va),
                                console_ifmt = index_format,
                                vertex_count,
                                icount,
                                max_idx,
                                "hwrt: BLAS index past the vertex count; those triangles degenerate"
                            );
                        }
                    }
                }
                // The build's indices: the title's copied on the card, each
                // triangle naming a vertex at or past `eff_vc` made `0,0,0`.
                let tris = icount / 3;
                if tris > SANITIZE_MOST {
                    return Err(Inactive::TooLarge);
                }
                let dst = self.work(list, work, u64::from(tris) * 12).ok_or(Inactive::NoMemory)?;
                #[cfg(feature = "diagnostics")]
                list.note_op(|| format!("hardware RT: index clamp, {tris} triangles, {eff_vc} vertices"));
                self.sanitize(list4, &self.clamp_ib_pso, host_ib, dst, tris, eff_vc, u32::from(isize == 4));
                *bound = true;
                SANITY[0].fetch_add(1, Ordering::Relaxed);
                (dst, icount, DXGI_FORMAT_R32_UINT, eff_vc)
            } else {
                let vc = (vertex_count / 3) * 3;
                if vc < 3 {
                    return Err(Inactive::ZeroCounts);
                }
                (0, 0, DXGI_FORMAT_UNKNOWN, vc)
            }
        };

        // Float positions from the title's buffer: copied on the card with
        // those not finite or farther than 1e10 made NaN (an inactive
        // triangle). Half floats too (they hold inf and NaN), made 32-bit
        // floats on the way (bit 0x200). Normalised formats cannot hold such
        // values.
        if !vb_staged
            && matches!(
                vfmt,
                DXGI_FORMAT_R32G32B32_FLOAT
                    | DXGI_FORMAT_R32G32_FLOAT
                    | DXGI_FORMAT_R16G16B16A16_FLOAT
                    | DXGI_FORMAT_R16G16_FLOAT
            )
        {
            if vcount_eff > SANITIZE_MOST {
                return Err(Inactive::TooLarge);
            }
            let dst = self.work(list, work, u64::from(vcount_eff) * 12).ok_or(Inactive::NoMemory)?;
            let half = matches!(vfmt, DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16_FLOAT);
            if half {
                SANITY[7].fetch_add(1, Ordering::Relaxed);
            }
            let components = if matches!(vfmt, DXGI_FORMAT_R32G32B32_FLOAT | DXGI_FORMAT_R16G16B16A16_FLOAT) {
                3
            } else {
                2
            } | if half { 0x200 } else { 0 };
            // A structure that may be refitted keeps every triangle active
            // (`copy_vb`, bit 8): a refit must not change which are.
            let updatable = was_update_req
                || b.flags & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32 != 0;
            let mode = components | if updatable { 0x100 } else { 0 };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("hardware RT: vertex copy, {vcount_eff} vertices"));
            self.sanitize(list4, &self.copy_vb_pso, host_vb, dst, vcount_eff, vstride as u32, mode);
            *bound = true;
            SANITY[1].fetch_add(1, Ordering::Relaxed);
            (vfmt, host_vb, vstride) = (DXGI_FORMAT_R32G32B32_FLOAT, dst, 12);
        }

        // The transform (hardware ray tracing): the 12 values taken at the
        // title's call, into `stage`; whether the title has written its
        // bytes again since is counted ([`TX`]). With
        // `VICTORY_HW_RT_TX_LIVE=1`, as before: the card's copy where it is
        // aligned as DXR asks, else its 48 bytes read now into `stage`. A
        // transform that cannot be given leaves the geometry inactive (an
        // identity in its place would put it where it is not).
        let host_tx = if let TitleTx::Taken(words) = tx {
            TX[4].fetch_add(1, Ordering::Relaxed);
            match read_title(transform3x4, 48) {
                Some(now) if (0..12).all(|i| word(&now, i * 4) == words[i]) => {}
                Some(_) => {
                    TX[5].fetch_add(1, Ordering::Relaxed);
                }
                None => {
                    TX[6].fetch_add(1, Ordering::Relaxed);
                }
            }
            let tx_off = align_stage(stage);
            for w in words {
                stage.extend_from_slice(&w.to_le_bytes());
            }
            staged |= 4;
            tx_off
        } else if transform3x4 != 0 && tx == TitleTx::Live {
            let sh = crate::shadow::find(transform3x4, 48);
            let tx = sh.as_ref().map_or(0, |sh| {
                sh.refresh(list, transform3x4, 48);
                list.keep(&sh.buffer);
                sh.gpu(transform3x4)
            });
            if tx != 0 && tx.is_multiple_of(16) {
                tx
            } else {
                let bytes = read_title(transform3x4, 48).ok_or(Inactive::NotReadable)?;
                let tx_off = align_stage(stage);
                stage.extend_from_slice(&bytes);
                staged |= 4;
                tx_off
            }
        } else {
            0
        };

        Ok((
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: host_tx,
                        IndexFormat: ifmt_eff,
                        VertexFormat: vfmt,
                        IndexCount: icount,
                        VertexCount: vcount_eff,
                        IndexBuffer: host_ib,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: host_vb,
                            StrideInBytes: vstride,
                        },
                    },
                },
            },
            staged,
        ))
    }

    /// `bound`: set when it bound a pipeline of its own (the title's are set
    /// again before its next dispatch, `crate::list::external`).
    fn execute_build(&self, list: &HostList, bound: &mut bool, b: &OwnedBuild) {
        if !b.is_tlas {
            self.execute_blas_batch(list, bound, std::slice::from_ref(b), &Default::default(), false);
            return;
        }
        let _span = crate::timeline::span("hwrt: TLAS build");
        let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
            return;
        };
        if b.dest_va == 0 {
            return;
        }
        let started = std::time::Instant::now();
        let want_compaction = b.postbuild.iter().any(|&(_, kind)| kind == 0);
        let mut flags = pc_build_flags(b.flags, want_compaction);
        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        {
            // --- TLAS BUILD ---
            // Always perform full TLAS rebuild (fast on RT cores, avoids stale
            // instance-count / source-mismatch hazards).
            flags.0 &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;
            let allow_update =
                (flags.0 & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0) != 0;

            let n = b.num_descs;
            let mut host_inst_va = 0u64;
            let mut dst_inst_used: Option<ID3D12Resource> = None;
            // Hardware ray tracing: the structure this list builds, once it
            // is known (below), for the table fill at submission: the BLASes
            // the table names are kept by that buffer, not by whichever the
            // map has at the TLAS's address by then (a newer one, if this
            // TLAS was given a new buffer in between: `hwrt-hang2.md` thin
            // spot 2). Weak: the map's entry alone still holds it, so a
            // translating thread may build it again in place.
            let mut built_cell: Option<Arc<Mutex<std::sync::Weak<HostAs>>>> = None;
            if n > 0 && b.instance_descs_va != 0 {
                let ibytes = u64::from(n) * 64;
                let copy_started = std::time::Instant::now();
                let Some(src_shadow) = crate::shadow::find(b.instance_descs_va, ibytes) else {
                    tracing::warn!(
                        va = format_args!("{:#x}", b.instance_descs_va),
                        n,
                        "hwrt: TLAS InstanceDescs shadow not found"
                    );
                    return;
                };
                src_shadow.refresh(list, b.instance_descs_va, ibytes);
                list.keep(&src_shadow.buffer);
                if tlas_reuse_audit() {
                    let map = self.as_map_version.load(Ordering::Acquire);
                    tlas_audit(b.dest_va, b.instance_descs_va, n, flags.0, map, src_shadow.written());
                }
                TLAS_CPU[0].fetch_add(copy_started.elapsed().as_micros() as u64, Ordering::Relaxed);
                let memory_started = std::time::Instant::now();
                let src_gpu = src_shadow.gpu(b.instance_descs_va);
                let src_bias = (src_gpu & 15) as u32;
                let src_aligned = src_gpu & !15;
                // The remap reads whole words: an instance buffer off a
                // word's start is not read (the TLAS is not built).
                if !src_bias.is_multiple_of(4) {
                    static SAID: AtomicU64 = AtomicU64::new(0);
                    if SAID.fetch_add(1, Ordering::Relaxed) < 4 {
                        tracing::warn!(
                            va = format_args!("{:#x}", b.instance_descs_va),
                            "hwrt: TLAS instances off a word's start in their host copy; this TLAS is not built"
                        );
                    }
                    return;
                }

                // Instances of this build's own: another list's remap, or
                // another execution of this one in flight, never writes them.
                let Some((dst_inst_buf, _)) = self.lease(list, ibytes) else {
                    return;
                };
                // Snapshot-at-submit hash table of all currently live BLAS mappings!
                // Rebuilt in cached CPU RAM only when `as_map_version` changes and
                // sequentially copied into the upload chunk (zero WC memory reads).
                let approx_blas = self.queue.lock().unwrap_or_else(|e| e.into_inner()).waiting.len()
                    + self.lru.lock().unwrap_or_else(|e| e.into_inner()).evicted.len()
                    + self.as_map.read().unwrap_or_else(|e| e.into_inner()).len();
                let cap = ((approx_blas + 1024) * 2).next_power_of_two().max(4096) as u32;
                let table_bytes = u64::from(cap) * 16;
                // The marks of the BLASes its instances name (#3706): a
                // word per slot, copied back, read when the list is reset.
                let Some((used_buf, used_va)) = self.lease(list, u64::from(cap) * 4) else {
                    return;
                };
                let Some((readback, rb_bucket)) = self.readback(u64::from(cap) * 4) else {
                    return;
                };
                let given: Arc<Mutex<Option<Arc<BlasRefs>>>> = Arc::new(Mutex::new(None));
                let given_fill = given.clone();
                // The table in the list's own upload memory (reused after its
                // reset), filled at submission.
                let Some((table_va, table_ptr)) = list.scratch(table_bytes) else {
                    no_card_memory(2, table_bytes, &"the BLAS table");
                    return;
                };
                let table_at = table_ptr as usize;
                TLAS_CPU[1].fetch_add(memory_started.elapsed().as_micros() as u64, Ordering::Relaxed);
                let built_fill = built_cell.insert(Arc::new(Mutex::new(std::sync::Weak::new()))).clone();
                list.defer_host(move || {
                    let dst_ptr = table_at;
                    let Some(mgr) = manager() else { return };
                    let t0 = std::time::Instant::now();
                    let refs = mgr.fill_blas_table(cap, dst_ptr as *mut [u64; 2]);
                    *given_fill.lock().unwrap_or_else(|e| e.into_inner()) = Some(refs.clone());
                    // The TLAS keeps the BLASes the table names until its
                    // next build (those its builds in flight name are
                    // retired, past them): the structure this list built
                    // (hardware ray tracing: not the map's entry at its
                    // address now). Gone already (no reader can name it):
                    // the list's `Feedback` holds them until its reset.
                    // (Under the map's lock, as the map's own entry: a
                    // translating thread sees the TLAS held by the map
                    // alone, and builds it again in place.)
                    let old = {
                        let _map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
                        let built = built_fill.lock().unwrap_or_else(|e| e.into_inner()).upgrade();
                        let old = match &built {
                            Some(tlas) => tlas.refs.0.lock().unwrap_or_else(|e| e.into_inner()).replace(refs),
                            None => Some(refs),
                        };
                        (old, built)
                    };
                    // (The structure, if this was the last hold of it, goes
                    // out of the lock: it retires past the fences.)
                    if let (Some(old), _) = old {
                        retire(old);
                    }
                    STATS[13].fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
                });
                let stamp = self.lru.lock().unwrap_or_else(|e| e.into_inner()).submit(crate::frame::current());
                list.keep(&readback);
                list.hold(Box::new(Feedback { stamp, cap, readback: Some(readback.clone()), bucket: rb_bucket, table: given }));

                let stats_buf = {
                    let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                    list.keep(&pool.stats);
                    pool.stats.clone()
                };

                // Run GPU instance-VA remapping compute shader right before TLAS build.
                let params: [u32; 4] = [n, cap - 1, src_bias, stamp];
                #[cfg(feature = "diagnostics")]
                list.note_op(|| format!("hardware RT: instance remap, {n} instances (table {cap})"));
                let inst_to_read = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: unsafe { std::mem::transmute_copy(&dst_inst_buf) },
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                        }),
                    },
                };
                // The card's time by pass (`VICTORY_PASS_STAMPS=1`).
                let remapping = list.pass_ours(crate::host::passes::Ours::TlasRemap);
                // SAFETY: open list, live buffers kept on list, the title's binding is set again after it (`bound`).
                unsafe {
                    list4.ResourceBarrier(std::slice::from_ref(&uav_barrier));
                    list4.SetComputeRootSignature(&self.remap_root);
                    list4.SetPipelineState(&self.remap_pso);
                    list4.SetComputeRoot32BitConstants(0, 4, params.as_ptr().cast(), 0);
                    list4.SetComputeRootShaderResourceView(1, src_aligned);
                    list4.SetComputeRootShaderResourceView(2, table_va);
                    list4.SetComputeRootUnorderedAccessView(3, dst_inst_buf.GetGPUVirtualAddress());
                    list4.SetComputeRootUnorderedAccessView(4, stats_buf.GetGPUVirtualAddress());
                    list4.SetComputeRootUnorderedAccessView(5, used_va);
                    list4.Dispatch(n.div_ceil(64), 1, 1);
                    list4.ResourceBarrier(&[
                        inst_to_read,
                        crate::host::transition(
                            &used_buf,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        ),
                    ]);
                    list4.CopyBufferRegion(&readback, 0, &used_buf, 0, u64::from(cap) * 4);
                    list4.ResourceBarrier(&[crate::host::transition(
                        &used_buf,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    )]);
                    host_inst_va = dst_inst_buf.GetGPUVirtualAddress();
                }
                drop(remapping);
                *bound = true;
                dst_inst_used = Some(dst_inst_buf);
            }

            let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                Flags: flags,
                NumDescs: if host_inst_va != 0 { n } else { 0 },
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    InstanceDescs: host_inst_va,
                },
            };
            // A TLAS's sizes depend on its instance count and flags alone:
            // asked once for each, of the count rounded up to 256 instances
            // (sizes enough for the count; few to keep).
            let rounded = inputs.NumDescs.next_multiple_of(256);
            let info = *self
                .tlas_sizes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry((rounded, flags.0))
                .or_insert_with(|| {
                    let asked = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS { NumDescs: rounded, ..inputs };
                    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
                    // SAFETY: valid inputs and out pointer.
                    unsafe { self.device5.GetRaytracingAccelerationStructurePrebuildInfo(&asked, &mut info) };
                    info
                });
            let Some((_, scratch_va)) = self.lease(list, info.ScratchDataSizeInBytes) else {
                return;
            };
            let Some(dest_as) = self.alloc_or_reuse_as(
                b.dest_va,
                AsKind::Tlas,
                info.ResultDataMaxSizeInBytes,
                allow_update,
                flags.0,
                0,
                Vec::new(),
                inputs.NumDescs,
                false,
            ) else {
                return;
            };
            keep_placed(list, &dest_as.buffer);
            // (Hardware ray tracing: the table fill's structure.)
            if let Some(cell) = &built_cell {
                *cell.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&dest_as);
            }
            #[cfg(feature = "diagnostics")]
            list.note_op(|| {
                format!(
                    "hardware RT: TLAS build {:#x} into {:#x} ({} KB, {} needed), {} instances at {host_inst_va:#x}, flags {:#x}, scratch {scratch_va:#x}",
                    b.dest_va,
                    dest_as.gpu_va,
                    dest_as.size >> 10,
                    info.ResultDataMaxSizeInBytes >> 10,
                    inputs.NumDescs,
                    flags.0
                )
            });
            crate::host::trail(|| {
                format!("hardware RT: TLAS build {:#x}, {} instances, into {:#x}", b.dest_va, inputs.NumDescs, dest_as.gpu_va)
            });
            list.note_rt(|w| {
                w.tlas += 1;
                w.instances += u64::from(inputs.NumDescs);
            });

            // The card's time by pass (`VICTORY_PASS_STAMPS=1`): the build,
            // its barrier, its postbuild answers and the counts' copy.
            let _building = list.pass_ours(crate::host::passes::Ours::TlasBuilds);
            // SAFETY: open list, live resources kept on list.
            unsafe {
                list4.BuildRaytracingAccelerationStructure(
                    &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                        DestAccelerationStructureData: dest_as.gpu_va,
                        Inputs: inputs,
                        SourceAccelerationStructureData: 0,
                        ScratchAccelerationStructureData: scratch_va,
                    },
                    None,
                );
                if let Some(ref dst_inst_buf) = dst_inst_used {
                    let inst_to_uav = D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(
                                D3D12_RESOURCE_TRANSITION_BARRIER {
                                    pResource: std::mem::transmute_copy(dst_inst_buf),
                                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                    StateBefore: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                    StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                },
                            ),
                        },
                    };
                    list4.ResourceBarrier(&[uav_barrier, inst_to_uav]);
                } else {
                    list4.ResourceBarrier(&[uav_barrier]);
                }
            }
            self.built_at_submission(list, &dest_as);
            self.emit_postbuild(list, &list4, dest_as.gpu_va, info.ResultDataMaxSizeInBytes, &b.postbuild);
            STATS[13].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            let tlas_n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
            // The card's counts are copied back at every TLAS build (32
            // bytes): the 5 s line reads its instances masked for a BLAS
            // not built yet (`report_line`).
            {
                let (remap_matched, remap_missed, first_missed_blas) = {
                    let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((ref rb, ptr)) = pool.stats_rb {
                        // Zero-stall read of the previously completed snapshot,
                        // then queue a fresh GPU copy of `pool.stats` for the next log.
                        // SAFETY: persistently mapped 256-byte readback buffer.
                        let words = unsafe { std::slice::from_raw_parts(ptr, 4) };
                        let matched = words[0];
                        let missed = words[1];
                        let miss_va = u64::from(words[2]) | (u64::from(words[3]) << 32);
                        list.keep(&pool.stats);
                        list.keep(rb);
                        let to_src = D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                Transition: std::mem::ManuallyDrop::new(
                                    D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: unsafe { std::mem::transmute_copy(&pool.stats) },
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                    },
                                ),
                            },
                        };
                        let to_uav = D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                Transition: std::mem::ManuallyDrop::new(
                                    D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: unsafe { std::mem::transmute_copy(&pool.stats) },
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                        StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    },
                                ),
                            },
                        };
                        // SAFETY: open list, buffers kept on list.
                        unsafe {
                            list4.ResourceBarrier(&[to_src]);
                            // (Hardware ray tracing: 48, with the
                            // instances past the bound at 32.)
                            list4.CopyBufferRegion(rb, 0, &pool.stats, 0, 48);
                            list4.ResourceBarrier(&[to_uav]);
                        }
                        (matched, missed, miss_va)
                    } else {
                        (0, 0, 0)
                    }
                };
                if !(tlas_n <= 5 || tlas_n.is_multiple_of(600)) {
                    return;
                }
                let live = self.as_map.read().unwrap_or_else(|e| e.into_inner()).len();
                tracing::info!(
                    tlas_builds = tlas_n,
                    blas_builds = STATS[0].load(Ordering::Relaxed),
                    blas_refits = STATS[1].load(Ordering::Relaxed),
                    blas_update_fb = STATS[10].load(Ordering::Relaxed),
                    blas_waves = STATS[11].load(Ordering::Relaxed),
                    blas_prep_ms = STATS[12].load(Ordering::Relaxed) / 1000,
                    tlas_prep_ms = STATS[13].load(Ordering::Relaxed) / 1000,
                    rehydrates = STATS[3].load(Ordering::Relaxed),
                    copies = STATS[4].load(Ordering::Relaxed),
                    evictions = STATS[5].load(Ordering::Relaxed),
                    tlas_hits = STATS[6].load(Ordering::Relaxed),
                    tlas_misses = STATS[7].load(Ordering::Relaxed),
                    q24_vbs = STATS[8].load(Ordering::Relaxed),
                    meshlet_ibs = STATS[9].load(Ordering::Relaxed),
                    remap_matched,
                    remap_missed,
                    first_missed_blas = format_args!("{first_missed_blas:#x}"),
                    live_as = live,
                    instances = inputs.NumDescs,
                    dest_va = format_args!("{:#x}", b.dest_va),
                    "hwrt: built native DXR TLAS"
                );
            }
        }
    }

    fn emit_postbuild(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        as_gpu_va: u64,
        told: u64,
        descs: &[(u64, u32)],
    ) {
        // (Beside the title's builder its DLL answers them: nothing of ours
        // is written into title memory.)
        if descs.is_empty() || beside() {
            return;
        }
        let pb_buf = {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            list.keep(&pool.postbuild);
            pool.postbuild.clone()
        };
        for &(dest_va, info_type) in descs {
            if dest_va == 0 {
                continue;
            }
            let (pc_type, bytes) = match postbuild_answer(info_type, told) {
                PostbuildAnswer::Skip => continue,
                PostbuildAnswer::Size(size) => {
                    let Some(sh) = crate::shadow::find(dest_va, 8) else {
                        continue;
                    };
                    sh.refresh(list, dest_va, 8);
                    sh.gpu_writes(list, dest_va, 8);
                    list.keep(&sh.buffer);
                    // SAFETY: live buffer.
                    let at = unsafe { sh.buffer.GetGPUVirtualAddress() } + sh.offset(dest_va);
                    let words = [(0u64, size as u32), (4, (size >> 32) as u32)].map(|(k, v)| {
                        D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: at + k, Value: v }
                    });
                    // SAFETY: open list; the shadow buffer is written by
                    // copies here as below (common state, promoted).
                    unsafe { list4.WriteBufferImmediate(2, words.as_ptr(), None) };
                    continue;
                }
                PostbuildAnswer::Host(t, bytes) => (t, bytes),
            };
            let Some(sh) = crate::shadow::find(dest_va, bytes) else {
                continue;
            };
            sh.refresh(list, dest_va, bytes);
            sh.gpu_writes(list, dest_va, bytes);
            list.keep(&sh.buffer);
            let pb_desc = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                // SAFETY: live resource.
                DestBuffer: unsafe { pb_buf.GetGPUVirtualAddress() },
                InfoType: pc_type,
            };
            let to_src = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: unsafe { std::mem::transmute_copy(&pb_buf) },
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            };
            let to_uav = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: unsafe { std::mem::transmute_copy(&pb_buf) },
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    }),
                },
            };
            // SAFETY: open list, live buffers kept on list.
            unsafe {
                list4.EmitRaytracingAccelerationStructurePostbuildInfo(&pb_desc, &[as_gpu_va]);
                list4.ResourceBarrier(&[to_src]);
                list4.CopyBufferRegion(&sh.buffer, sh.offset(dest_va), &pb_buf, 0, bytes);
                list4.ResourceBarrier(&[to_uav]);
            }
        }
    }

    fn execute_copy(&self, dest: u64, src: u64, _mode: u32) {
        if dest == 0 || src == 0 || dest == src {
            return;
        }
        let mut is_blas = false;
        let mut tlas = None;
        note_keyed(dest);
        {
            let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&src).cloned() {
                is_blas = existing.kind == AsKind::Blas;
                if !is_blas {
                    tlas = Some(existing.clone());
                }
                // Zero-overhead Arc copy; `alloc_or_reuse_as` checks `Arc::strong_count`
                // so a future build/update at `src` allocates a fresh buffer without
                // mutating `dest`!
                map.insert(dest, existing);
                STATS[4].fetch_add(1, Ordering::Relaxed);
            }
        }
        if is_blas {
            self.as_map_version.fetch_add(1, Ordering::Release);
        }
        if is_blas {
            self.lru.lock().unwrap_or_else(|e| e.into_inner()).copied(dest, src, crate::frame::current());
        } else if tlas.is_none()
            && self.lru.lock().unwrap_or_else(|e| e.into_inner()).copied_evicted(dest, src, crate::frame::current())
        {
            // Hardware ray tracing: a copy of an evicted BLAS: `dest` is
            // built again from `src`'s recipe (the old `dest`, if any, has
            // no structure of the copy's).
            let old = self.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&dest);
            // (Dropped out of the lock: it retires past the fences.)
            drop(old);
            self.as_map_version.fetch_add(1, Ordering::Release);
            LRU_COPIED_EVICTED.fetch_add(1, Ordering::Relaxed);
            crate::host::trail(|| format!("hardware RT: copy {src:#x} -> {dest:#x} of an evicted BLAS: the copy is built again from its recipe"));
        }
        // (No heap views to point at the copy: see `alloc_or_reuse_as`.)
        let _ = tlas;
    }
}

fn manager() -> Option<&'static HwRtManager> {
    static MGR: OnceLock<Option<HwRtManager>> = OnceLock::new();
    MGR.get_or_init(|| {
        let host = host()?;
        if !supported(&host.device) {
            tracing::warn!(
                tier = raytracing_tier(&host.device).0,
                shader_model = format_args!("{:#x}", shader_model(&host.device).0),
                "VICTORY_HW_RT=1 asked for, but the host GPU lacks DXR 1.1 or shader model 6.6: the title's own builder and the software walk stay"
            );
            return None;
        }
        let made = HwRtManager::new(&host.device)
            .inspect_err(|e| tracing::warn!(error = %e, "hwrt: failed to initialize DXR 1.1 manager"))
            .ok();
        if made.is_some() {
            tracing::info!(
                tier = raytracing_tier(&host.device).0,
                shader_model = format_args!("{:#x}", shader_model(&host.device).0),
                "hardware RT: the card runs DXR 1.1 inline ray tracing (tier 11 = 1.1; shader model 0x66 = 6.6)"
            );
            note_switches();
            // The one gate for both halves: the translator lifts loops to
            // `RayQuery` only from here on (`victory_shader::emit::hw_rt`).
            // Beside the title's builder with nothing lifted the translator
            // is not told: every program translates as without the switch
            // (and keeps its cached translation).
            if !(beside() && !victory_shader::emit::hw_rt_lift()) {
                victory_shader::emit::set_host_inline_rt(true);
            }
        }
        made
    })
    .as_ref()
}

// ---------------------------------------------------------------------------
// Public API for `victory-hle` (`XboxBvhBuilder.dll`) and `victory-gpu`
// ---------------------------------------------------------------------------

/// `XboxBvhBuilder::GetRaytracingAccelerationStructurePrebuildInfo`.
pub fn prebuild_info(
    inputs: *const XboxBuildInputs,
    _stream_desc: *const u8,
    out: *mut XboxPrebuildInfo,
) {
    if out.is_null() {
        return;
    }
    // SAFETY: checked non-null out pointer.
    let out = unsafe { &mut *out };
    *out = XboxPrebuildInfo {
        result_data_max_size: 256,
        scratch_data_size: 256,
        update_scratch_data_size: 256,
    };
    if inputs.is_null() {
        return;
    }
    let Some(mgr) = manager() else { return };
    // SAFETY: checked non-null inputs.
    let inp = unsafe { inputs.read_unaligned() };
    // SAFETY: title passed valid geometry descriptors for `num_descs`.
    let geoms = if inp.kind == 0 { Vec::new() } else { unsafe { read_geometries(&inp) } };
    let Some(info) = mgr.host_prebuild(inp.kind == 0, inp.flags, inp.num_descs, &geoms) else { return };
    // Return aligned sizes; keep title scratch tiny since host manages its own VRAM scratch.
    out.result_data_max_size = told_size(info.ResultDataMaxSizeInBytes);
    out.scratch_data_size = 256;
    out.update_scratch_data_size = 256;
}

impl HwRtManager {
    /// The host's prebuild answer for a structure of these inputs (a TLAS
    /// of `num_descs` instances, or a BLAS of `geoms`); `None` for a BLAS
    /// none of whose geometries the host takes. What the title is told at
    /// prebuild ([`prebuild_info`]) and the size a postbuild request is
    /// answered with at once ([`HwRtManager::blas_work`]).
    fn host_prebuild(
        &self,
        tlas: bool,
        flags: u32,
        num_descs: u32,
        geoms: &[OwnedGeometry],
    ) -> Option<D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO> {
    // (A refit's flags ask the size of the structure it updates.)
    let flags = flags & !(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32);
    let mut host_geoms = Vec::new();
    let host_inputs = if tlas {
        D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: pc_build_flags(flags, false),
            NumDescs: num_descs,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        }
    } else {
        host_geoms.reserve(geoms.len());
        for g in geoms.iter().cloned() {
            match g {
                OwnedGeometry::Triangles {
                    flags,
                    transform3x4,
                    index_format,
                    vertex_format,
                    index_count,
                    vertex_count,
                    vertex_stride,
                    ..
                } => {
                    let vfmt = pc_vertex_format(vertex_format);
                    if dxr_vertex_align(vfmt).is_none() || vertex_count == 0 {
                        continue;
                    }
                    let ifmt_raw = pc_index_format(index_format);
                    let (ifmt, icount) = if index_count > 0 {
                        if !matches!(ifmt_raw, DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT) {
                            continue;
                        }
                        (ifmt_raw, (index_count / 3) * 3)
                    } else {
                        (DXGI_FORMAT_UNKNOWN, 0)
                    };
                    host_geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC {
                        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
                        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                                // Only non-zero vs zero matters for prebuild sizing.
                                Transform3x4: if transform3x4 != 0 { 16 } else { 0 },
                                IndexFormat: ifmt,
                                VertexFormat: vfmt,
                                IndexCount: icount,
                                VertexCount: vertex_count,
                                IndexBuffer: 0,
                                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                                    StartAddress: 0,
                                    StrideInBytes: if vertex_format == TITLE_QUANT24_VFMT {
                                        12
                                    } else {
                                        (vertex_stride & 0x7FFF).max(format_bytes(vfmt))
                                    },
                                },
                            },
                        },
                    });
                }
                OwnedGeometry::Aabbs {
                    flags,
                    count,
                    stride,
                    ..
                } => {
                    if count == 0 || stride < 24 {
                        continue;
                    }
                    host_geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC {
                        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
                        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
                        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                            AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                                AABBCount: count,
                                AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                                    StartAddress: 0,
                                    StrideInBytes: stride,
                                },
                            },
                        },
                    });
                }
            }
        }
        if host_geoms.is_empty() {
            return None;
        }
        D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: pc_build_flags(flags, false),
            NumDescs: host_geoms.len() as u32,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: host_geoms.as_ptr(),
            },
        }
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid inputs and out pointer.
    unsafe { self.device5.GetRaytracingAccelerationStructurePrebuildInfo(&host_inputs, &mut info) };
    Some(info)
    }
}

/// Whether DXR takes `stride` for an AABB geometry: 0 (packed 24-byte boxes),
/// or a multiple of 8 that holds a box.
fn aabb_stride_ok(stride: u64) -> bool {
    stride == 0 || (stride >= 24 && stride.is_multiple_of(8))
}

/// The bytes `count` boxes of `stride` take in title memory: from the first
/// box's start to the last one's end (a box is 24 bytes; stride 0: packed), so
/// nothing past the last box is asked of the shadow. None for no boxes or a
/// span that does not fit.
fn aabb_span(count: u64, stride: u64) -> Option<u64> {
    const BOX: u64 = 24;
    let last = count.checked_sub(1)?;
    last.checked_mul(if stride == 0 { BOX } else { stride })?.checked_add(BOX)
}

/// A `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE` this path does: clone
/// (0) and compact (1), both of which it does by sharing the source's
/// structure. Visualization decode (2), serialize (3) and deserialize (4) are
/// not done (`copy_as` says so once and leaves the destination as it was).
fn copy_mode_done(mode: u32) -> bool {
    matches!(mode, 0 | 1)
}

/// The bytes a structure of `size` (the host's prebuild answer) needs, and
/// the bytes its buffer is made with: both at least 256 and a multiple of 256
/// (D3D12's alignment of structures); a TLAS's buffer a power of two of 4 KiB
/// or more, so that the instance count changing from frame to frame keeps the
/// same buffer and address. A buffer of an earlier build is used again when it
/// holds `need`.
fn as_sizes(kind: AsKind, size: u64) -> (u64, u64) {
    let need = size.max(256).next_multiple_of(256);
    let alloc = if kind == AsKind::Tlas { need.next_power_of_two().max(4096) } else { need };
    (need, alloc)
}

/// The size the title is told a structure takes: the host's, at least
/// 256 bytes and a multiple of 256 (the structures' address alignment), so
/// what the title places after it stays aligned.
fn told_size(host: u64) -> u64 {
    host.max(256).next_multiple_of(256)
}

/// How a postbuild-info request of the title is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostbuildAnswer {
    /// Written as a constant (`WriteBufferImmediate`, two dwords): a size.
    Size(u64),
    /// Emitted by the host and copied: this type, this many bytes.
    Host(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_TYPE, u64),
    Skip,
}

/// The compacted and current sizes are the size told at prebuild
/// ([`told_size`]), as the title's own builder path answers them
/// (`VICTORY_BVH_SIZE_ANSWER`, on by default): the title copies the
/// structure into memory of that size and places what follows after it.
/// The host's own numbers are another card's layout, with no promise of
/// being a multiple of 256, and nothing of the title's structure memory is
/// read on this path (the host holds the structures), so only the
/// placement they cause matters (#3706: misaligned views on NVIDIA).
fn postbuild_answer(info_type: u32, told: u64) -> PostbuildAnswer {
    match info_type {
        0 | 3 => PostbuildAnswer::Size(told_size(told)),
        2 => PostbuildAnswer::Host(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_SERIALIZATION, 16),
        _ => PostbuildAnswer::Skip,
    }
}

/// `XboxBvhBuilder::BuildRaytracingAccelerationStructureBatched2X`.
pub fn build_batched2(list: This, num_descs: u32, descs: *const XboxBatchedBuildDesc2) {
    if list.is_null() || descs.is_null() || num_descs == 0 {
        return;
    }
    let mut builds = Vec::with_capacity(num_descs as usize);
    for i in 0..num_descs as usize {
        // SAFETY: title passed `num_descs` descriptors.
        let d = unsafe { descs.add(i).read_unaligned() };
        let is_tlas = d.desc.inputs.kind == 0;
        if is_tlas && d.desc.inputs.descs_layout != 0 {
            // ARRAY_OF_POINTERS: the remap reads 64-byte instances in a row;
            // pointers read as instances would be garbage transforms.
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!("hardware RT: a TLAS of instances by pointer (ARRAY_OF_POINTERS) is not built")
            });
            continue;
        }
        // SAFETY: valid geometry array when BLAS.
        let geometries = unsafe { read_geometries(&d.desc.inputs) };
        let mut postbuild = Vec::new();
        if d.num_postbuild_info_descs > 0 && !d.postbuild_info_descs.is_null() {
            for j in 0..d.num_postbuild_info_descs as usize {
                // SAFETY: title passed `num_postbuild_info_descs` descriptors.
                let p = unsafe { d.postbuild_info_descs.add(j).read_unaligned() };
                postbuild.push((p.dest_buffer, p.info_type));
            }
        }
        builds.push(OwnedBuild {
            dest_va: d.desc.dest_va,
            source_va: d.desc.source_va,
            is_tlas,
            is_rehydrate: false,
            flags: d.desc.inputs.flags,
            num_descs: d.desc.inputs.num_descs,
            instance_descs_va: if is_tlas { d.desc.inputs.descs } else { 0 },
            geometries,
            postbuild,
            marks: None,
        });
    }
    crate::list::record_hwrt(list, HwRtOp::Build(builds));
}

/// `XboxBvhBuilder::BuildRaytracingAccelerationStructure`.
pub fn build_single(
    list: This,
    desc: *const XboxBuildDesc,
    num_postbuild: u32,
    postbuild: *const XboxPostbuildDesc,
) {
    if list.is_null() || desc.is_null() {
        return;
    }
    // SAFETY: checked non-null.
    let d = unsafe { desc.read_unaligned() };
    let batched = XboxBatchedBuildDesc2 {
        desc: d,
        num_postbuild_info_descs: num_postbuild,
        _pad: 0,
        postbuild_info_descs: postbuild,
        stream_desc: [0, 0],
    };
    build_batched2(list, 1, &batched);
}

/// `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureBatched2X` (and `BatchedX`).
pub fn rehydrate_batched2(
    list: This,
    num_descs: u32,
    descs: *const XboxBuildDesc,
    _src_vas: *const u64,
) -> HRESULT {
    if list.is_null() || (num_descs > 0 && descs.is_null()) {
        return E_INVALIDARG;
    }
    if num_descs == 0 {
        return S_OK;
    }
    let mut builds = Vec::with_capacity(num_descs as usize);
    for i in 0..num_descs as usize {
        // SAFETY: title passed `num_descs` descriptors.
        let d = unsafe { descs.add(i).read_unaligned() };
        // SAFETY: rehydration descriptors contain full `D3D12_RAYTRACING_GEOMETRY_DESC` buffers!
        let geometries = unsafe { read_geometries(&d.inputs) };
        builds.push(OwnedBuild {
            dest_va: d.dest_va,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: true,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: d.inputs.num_descs,
            instance_descs_va: 0,
            geometries,
            postbuild: Vec::new(),
            marks: None,
        });
    }
    STATS[3].fetch_add(u64::from(num_descs), Ordering::Relaxed);
    crate::list::record_hwrt(list, HwRtOp::Build(builds));
    S_OK
}

/// `XboxBvhBuilder::CopyRaytracingAccelerationStructure`.
pub fn copy_as(list: This, dest_va: u64, src_va: u64, mode: u32) {
    if list.is_null() || dest_va == 0 || src_va == 0 {
        return;
    }
    if !copy_mode_done(mode) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(mode, "hardware RT: a structure copy of a mode not done (only clone and compact)"));
        return;
    }
    crate::list::record_hwrt(
        list,
        HwRtOp::Copy {
            dest: dest_va,
            src: src_va,
            mode,
        },
    );
}

/// Executes a recorded `HwRtOp` on a real `HostList` (now, or in the title
/// list's order with `VICTORY_THIN=1`: `crate::list::external`). Whether it
/// bound a pipeline of its own.
pub(crate) fn execute_op(list: &HostList, op: HwRtOp) -> bool {
    let Some(mgr) = manager() else { return false };
    let mut bound = false;
    let _span = crate::timeline::span("hwrt: an op");
    OPS[0].fetch_add(1, Ordering::Relaxed);
    // The card's time of it (`VICTORY_RT_STAMPS=1`, diagnostics build).
    #[cfg(feature = "diagnostics")]
    let stamp = crate::host::rtstamps::on().then(|| {
        let name = match &op {
            HwRtOp::Build(b) if b.iter().any(|b| b.is_tlas) => "hardware RT: TLAS builds",
            HwRtOp::Build(b) if b.iter().any(|b| b.is_rehydrate) => "hardware RT: BLAS rehydrations",
            HwRtOp::Build(_) => "hardware RT: BLAS builds",
            HwRtOp::Copy { .. } => "hardware RT: copies",
        };
        list.rt_begin(crate::host::rtstamps::Kind::HostBuild, name.into(), None)
    });
    match op {
        HwRtOp::Build(builds) => {
            // A marker before each piece of our own work on the card
            // (diagnostics, `VICTORY_D3D12_DRED=1`): a device removal among
            // the structure builds names them (#3706: none of the title's
            // commands was among those a removal stopped). BLAS work goes
            // in chunks with markers of their own (`blas_work`).
            let mut run: Vec<OwnedBuild> = Vec::new();
            for b in builds {
                if !b.is_tlas {
                    run.push(b);
                    continue;
                }
                // The BLAS requests before it, and those waiting from
                // earlier frames within the budget, first.
                mgr.blas_work(list, &mut bound, std::mem::take(&mut run));
                #[cfg(feature = "diagnostics")]
                {
                    let (dest, source) = (b.dest_va, b.source_va);
                    list.note_op(|| format!("hardware RT: TLAS build {dest:#x} (from {source:#x}, instance remap first)"));
                }
                mgr.execute_build(list, &mut bound, &b);
            }
            if !run.is_empty() {
                mgr.blas_work(list, &mut bound, run);
            }
        }
        HwRtOp::Copy { dest, src, mode } => {
            mgr.copy_waiting(list, &mut bound, dest, src);
            mgr.execute_copy(dest, src, mode);
        }
    }
    #[cfg(feature = "diagnostics")]
    if let Some(at) = stamp {
        list.rt_end(at);
    }
    bound
}

/// Host structure operations: 0 run on a host list, 1 that found no list to
/// record on ([`op_lost`]).
static OPS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A structure operation of the title found no list of ours to record on
/// (`crate::list::record_hwrt`): its structure stays as it was.
pub(crate) fn op_lost() {
    OPS[1].fetch_add(1, Ordering::Relaxed);
}

/// Returns the host DXR TLAS GPU VA for `console_tlas_va` (keeping its buffer
/// alive on `list`), or the valid empty dummy TLAS if not built yet.
pub(crate) fn tlas_gpu_va(list: &HostList, console_tlas_va: u64) -> u64 {
    let Some(mgr) = manager() else { return 0 };
    if console_tlas_va != 0 {
        let map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&console_tlas_va)
            && entry.kind == AsKind::Tlas
        {
            STATS[6].fetch_add(1, Ordering::Relaxed);
            // Not built yet ([`HostAs::built`]: the list that builds it may
            // run after this dispatch's): the TLAS it replaces, else none.
            // The BLASes the buffer names stay until this list is reset
            // ([`TlasRefs`]).
            match entry.ready() {
                Ready::Itself(e) => {
                    keep_placed(list, &e.buffer);
                    list.hold(Box::new(e.refs.clone()));
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| format!("hardware RT: TLAS {console_tlas_va:#x} bound, at {:#x}", e.gpu_va));
                    return e.gpu_va;
                }
                Ready::Before(prev) => {
                    NOT_BUILT[2].fetch_add(1, Ordering::Relaxed);
                    keep_placed(list, &prev.buffer);
                    list.hold(Box::new(prev.refs.clone()));
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| {
                        format!(
                            "hardware RT: TLAS {console_tlas_va:#x} not built yet, its previous structure bound, at {:#x}",
                            prev.gpu_va
                        )
                    });
                    return prev.gpu_va;
                }
                Ready::Nothing => {
                    NOT_BUILT[3].fetch_add(1, Ordering::Relaxed);
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| format!("hardware RT: TLAS {console_tlas_va:#x} not built yet, the empty one bound"));
                }
            }
        } else {
            STATS[7].fetch_add(1, Ordering::Relaxed);
        }
    }
    keep_placed(list, &mgr.empty_tlas.buffer);
    mgr.empty_tlas.gpu_va
}

/// Returns `(host_tlas_gpu_va, kept_resource)` for a host descriptor heap SRV.
/// (Not used yet here: heap views of host structures are not ported, and
/// loops whose structure comes from the heap are not lifted,
/// `victory_shader::emit::host_heap_tlas`.)
#[allow(dead_code)]
pub(crate) fn tlas_for_descriptor(console_tlas_va: u64) -> Option<(u64, ID3D12Resource)> {
    let mgr = manager()?;
    if console_tlas_va != 0 {
        let map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&console_tlas_va)
            && entry.kind == AsKind::Tlas
        {
            STATS[6].fetch_add(1, Ordering::Relaxed);
            match entry.ready() {
                Ready::Itself(e) => return Some((e.gpu_va, e.buffer.resource.clone())),
                Ready::Before(prev) => return Some((prev.gpu_va, prev.buffer.resource.clone())),
                Ready::Nothing => {}
            }
        }
        STATS[7].fetch_add(1, Ordering::Relaxed);
    }
    Some((mgr.empty_tlas.gpu_va, mgr.empty_tlas.buffer.resource.clone()))
}

/// The 64 KiB pieces of title memory holding a key of hardware ray
/// tracing's tables (a structure, a request, a decoded or scanned input),
/// noted when one is made and let go when a freed range covers the piece
/// whole: [`title_memory_freed`] looks at its tables only for a range that
/// holds one. (A piece may be noted with no key left in it: a look for
/// nothing, never a key missed.)
static KEYED: OnceLock<RwLock<std::collections::HashSet<u64>>> = OnceLock::new();

const KEYED_SHIFT: u32 = 16;

fn keyed() -> &'static RwLock<std::collections::HashSet<u64>> {
    KEYED.get_or_init(|| RwLock::new(std::collections::HashSet::new()))
}

/// A key at title address `at` is in a table.
fn note_keyed(at: u64) {
    if at == 0 {
        return;
    }
    let piece = at >> KEYED_SHIFT;
    if keyed().read().unwrap_or_else(|e| e.into_inner()).contains(&piece) {
        return;
    }
    keyed().write().unwrap_or_else(|e| e.into_inner()).insert(piece);
}

/// Whether a key may lie in `[lo, hi)`.
fn keyed_within(lo: u64, hi: u64) -> bool {
    if hi <= lo {
        return false;
    }
    let (first, last) = (lo >> KEYED_SHIFT, (hi - 1) >> KEYED_SHIFT);
    let set = keyed().read().unwrap_or_else(|e| e.into_inner());
    if last - first >= set.len() as u64 {
        set.iter().any(|&p| first <= p && p <= last)
    } else {
        (first..=last).any(|p| set.contains(&p))
    }
}

/// The pieces `[lo, hi)` covers whole hold no key any more.
fn unkeyed(lo: u64, hi: u64) {
    let first = lo.div_ceil(1 << KEYED_SHIFT);
    let end = hi >> KEYED_SHIFT;
    if first >= end {
        return;
    }
    let mut set = keyed().write().unwrap_or_else(|e| e.into_inner());
    if end - first >= set.len() as u64 {
        set.retain(|&p| !(first <= p && p < end));
    } else {
        for p in first..end {
            set.remove(&p);
        }
    }
}

/// Evicts any host acceleration structures keyed inside `[at, at + len)` when
/// the title frees or unmaps that memory.
pub(crate) fn title_memory_freed(at: usize, len: usize) {
    if len == 0 || !requested() {
        return;
    }
    let Some(mgr) = manager() else { return };
    let lo = at as u64;
    let hi = lo.saturating_add(len as u64);
    // Called for every page the title's streaming changes, on its thread
    // while the change is held: the tables are looked at only when a key
    // of theirs lies in the range ([`KEYED`]).
    if !keyed_within(lo, hi) {
        return;
    }
    unkeyed(lo, hi);
    let mut map = mgr.as_map.write().unwrap_or_else(|e| e.into_inner());
    let before = map.len();
    map.retain(|&va, _| !(lo <= va && va < hi));
    let mut removed = before - map.len();
    drop(map);
    // Requests waiting for a structure there go with it.
    removed += mgr.queue.lock().unwrap_or_else(|e| e.into_inner()).waiting.retain(|va| !(lo <= va && va < hi));
    // Nor are those evicted built again.
    mgr.lru.lock().unwrap_or_else(|e| e.into_inner()).forget(|va| lo <= va && va < hi);
    {
        let mut ibs = mgr.decoded_ibs.write().unwrap_or_else(|e| e.into_inner());
        ibs.retain(|&(ib_va, ..), _| !(lo <= ib_va && ib_va < hi));
    }
    {
        let mut vbs = mgr.decoded_vbs.write().unwrap_or_else(|e| e.into_inner());
        vbs.retain(|&(vb_va, ..), _| !(lo <= vb_va && vb_va < hi));
    }
    {
        let mut vibs = mgr.validated_ibs.write().unwrap_or_else(|e| e.into_inner());
        vibs.retain(|&(ib_va, ..), _| !(lo <= ib_va && ib_va < hi));
    }
    if removed > 0 {
        mgr.as_map_version.fetch_add(1, Ordering::Release);
        STATS[5].fetch_add(removed as u64, Ordering::Relaxed);
        crate::host::trail(|| format!("hardware RT: {removed} structures let go, the title freed {lo:#x}..{hi:#x}"));
    }
}

/// For the overlay's detailed stats: the card's memory the structures hold
/// (their blocks and the buffers of their own, as the blocks line says);
/// `None` unless hardware RT runs.
pub(crate) fn structure_bytes() -> Option<u64> {
    if !requested() {
        return None;
    }
    let blocks = &manager()?.structures;
    let c = |i: usize| blocks.counts().0[i].load(Ordering::Relaxed);
    Some(c(5) + c(7))
}


#[cfg(test)]
mod tests {
    #[test]
    fn an_aabb_range_ends_with_its_last_box() {
        use super::aabb_span;
        assert_eq!(aabb_span(0, 24), None, "no boxes");
        assert_eq!(aabb_span(1, 64), Some(24), "one box, whatever the stride");
        assert_eq!(aabb_span(2, 64), Some(88), "boxes at 0 and 64: bytes 0..88");
        assert_eq!(aabb_span(3, 0), Some(72), "packed");
        assert_eq!(aabb_span(3, 24), Some(72));
        // The last box ends exactly at the end of a 4096-byte buffer.
        assert_eq!(aabb_span(64, 64), Some(63 * 64 + 24));
        assert_eq!(aabb_span(171, 24), Some(4104));
        assert_eq!(aabb_span(170, 24), Some(4080));
        assert_eq!(aabb_span(u64::MAX, 32), None, "overflow");
        assert_eq!(aabb_span(2, u64::MAX - 8), None, "overflow on the end");
    }

    #[test]
    fn aabb_strides_and_copy_modes_are_dxrs() {
        use super::{aabb_stride_ok, copy_mode_done};
        assert!(aabb_stride_ok(0), "packed boxes");
        assert!(aabb_stride_ok(24) && aabb_stride_ok(32) && aabb_stride_ok(64));
        assert!(!aabb_stride_ok(8) && !aabb_stride_ok(16), "smaller than a box");
        assert!(!aabb_stride_ok(28) && !aabb_stride_ok(36), "not a multiple of 8");
        assert!(copy_mode_done(0) && copy_mode_done(1), "clone, compact");
        assert!(!copy_mode_done(2) && !copy_mode_done(3) && !copy_mode_done(4), "decode, serialize, deserialize");
    }

    #[test]
    fn a_structures_buffer_holds_its_prebuild_size_on_256_byte_steps() {
        use super::{AsKind, as_sizes};
        assert_eq!(as_sizes(AsKind::Blas, 0), (256, 256));
        assert_eq!(as_sizes(AsKind::Blas, 1), (256, 256));
        assert_eq!(as_sizes(AsKind::Blas, 257), (512, 512));
        assert_eq!(as_sizes(AsKind::Blas, 4096), (4096, 4096));
        assert_eq!(as_sizes(AsKind::Tlas, 300), (512, 4096));
        assert_eq!(as_sizes(AsKind::Tlas, 5000), (5120, 8192));
        for kind in [AsKind::Blas, AsKind::Tlas] {
            for size in (0..70_000u64).step_by(37).chain([1 << 20, (1 << 20) + 1, 3 << 30]) {
                let (need, alloc) = as_sizes(kind, size);
                assert!(need >= size && alloc >= need, "{size}: {need} {alloc}");
                assert_eq!((need % 256, alloc % 256), (0, 0), "{size}");
                assert!(need - size.max(256) < 256, "{size}: {need}");
            }
        }
    }

    use super::{FAR_BITS, LEASE_MIN, LEASE_SPARE, LeasePool, NAN_BITS, SANITIZE_HLSL, lift_class, sane_position, sane_triangle};
    use super::{Backlog, BlasJob, Budget, Caps, Remap, chunks, remap_lookup, table_entries};
    use super::{ranges_overlap, sane_first, wave_most_of};
    use std::collections::HashSet;

    /// Hardware ray tracing: `VICTORY_HW_RT_WAVE` and the wave's range test.
    #[test]
    fn the_wave_switch_parses_and_ranges_overlap_by_their_bytes() {
        assert_eq!(wave_most_of(None), 16);
        assert_eq!(wave_most_of(Some(" 64 ")), 64);
        assert_eq!(wave_most_of(Some("1")), 1);
        for bad in ["0", "1025", "", "lots", "-3"] {
            assert_eq!(wave_most_of(Some(bad)), 16, "{bad:?}");
        }
        assert!(ranges_overlap((0x1000, 0x100), (0x1000, 0x100)));
        assert!(ranges_overlap((0x1000, 0x100), (0x10ff, 0x10)));
        assert!(!ranges_overlap((0x1000, 0x100), (0x1100, 0x100)));
        assert!(!ranges_overlap((0x1100, 0x100), (0x1000, 0x100)));
        assert!(!ranges_overlap((0x1000, 0), (0x1000, 0x100)));
        assert!(!ranges_overlap((u64::MAX - 0x10, 0x100), (0, 0x100)));
    }

    /// Hardware ray tracing: `VICTORY_HW_RT_BOX_MS`, and what the time box
    /// puts back waits first, in its order, a newer request kept.
    #[test]
    fn the_time_box_switch_parses_and_what_it_puts_back_waits_first() {
        assert_eq!(super::prep_box_us_of(None), 4000);
        assert_eq!(super::prep_box_us_of(Some(" 2.5 ")), 2500);
        assert_eq!(super::prep_box_us_of(Some("0")), 0, "no box");
        assert_eq!(super::prep_box_us_of(Some("1000")), 1_000_000);
        for bad in ["1001", "-1", "", "NaN", "inf", "soon"] {
            assert_eq!(super::prep_box_us_of(Some(bad)), 4000, "{bad:?}");
        }
        let mut budget = Budget::new(Caps { builds: 10, bytes: 1000, refits: 10 });
        let mut q: Backlog<u64> = Backlog::new();
        q.push(7, 7, BlasJob::Build, 10);
        q.push(2, 20, BlasJob::Build, 10);
        q.put_back(vec![(1, 1, BlasJob::Build, 10), (2, 2, BlasJob::Build, 10), (3, 3, BlasJob::Rehydrate, 10)]);
        budget.roll(1);
        let taken = q.take(&mut budget);
        assert_eq!(taken.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(), [(1, 1), (3, 3), (7, 7), (2, 20)]);
    }
    use victory_shader::emit::RayQueries;

    const SMALL: Caps = Caps { builds: 2, bytes: 100, refits: 3 };

    /// #3706: every size the title is told, at prebuild and after a build,
    /// is a multiple of 256, so what the title places after a structure
    /// keeps its alignment, whatever the host's own numbers are.
    #[test]
    fn every_size_told_to_the_title_is_a_multiple_of_256() {
        use super::{PostbuildAnswer, postbuild_answer, told_size};
        for host in [0, 1, 8, 200, 256, 257, 0x1234_5678, 0x1_0000_0008] {
            let told = told_size(host);
            assert!(told >= host.max(256) && told.is_multiple_of(256) && told - host.max(256) < 256, "{host:#x} -> {told:#x}");
            for kind in [0, 3] {
                assert_eq!(postbuild_answer(kind, host), PostbuildAnswer::Size(told), "kind {kind}");
            }
        }
        // A compacted size is never more than the size told at prebuild.
        assert_eq!(postbuild_answer(0, told_size(1000)), PostbuildAnswer::Size(told_size(1000)));
        assert!(matches!(postbuild_answer(2, 0x1234), PostbuildAnswer::Host(_, 16)));
        for kind in [1, 0x10, 7] {
            assert_eq!(postbuild_answer(kind, 0x1234), PostbuildAnswer::Skip);
        }
    }

    fn order(taken: Vec<(u64, u64, BlasJob)>) -> Vec<u64> {
        taken.into_iter().map(|(k, _, _)| k).collect()
    }

    #[test]
    fn waiting_builds_go_oldest_first_and_none_waits_for_ever() {
        let mut budget = Budget::new(SMALL);
        let mut q: Backlog<u64> = Backlog::new();
        for k in 1..=5 {
            q.push(k, k, BlasJob::Build, 10);
        }
        budget.roll(1);
        assert_eq!(order(q.take(&mut budget)), [1, 2]);
        // A newer request for one waiting keeps its first place.
        assert!(!q.push(4, 40, BlasJob::Rehydrate, 10));
        q.push(6, 6, BlasJob::Build, 10);
        assert_eq!(order(q.take(&mut budget)), Vec::<u64>::new(), "the frame's budget is spent");
        budget.roll(2);
        let taken = q.take(&mut budget);
        assert_eq!(taken.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(), [(3, 3), (4, 40)]);
        budget.roll(3);
        assert_eq!(order(q.take(&mut budget)), [5, 6]);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn one_build_past_the_byte_cap_still_goes_alone_and_none_passes_it() {
        let mut budget = Budget::new(SMALL);
        let mut q: Backlog<u64> = Backlog::new();
        q.push(1, 1, BlasJob::Build, 10);
        q.push(2, 2, BlasJob::Build, 1_000);
        q.push(3, 3, BlasJob::Build, 1);
        budget.roll(1);
        // 2 does not fit after 1; 3 would, but does not pass it.
        assert_eq!(order(q.take(&mut budget)), [1]);
        budget.roll(2);
        assert_eq!(order(q.take(&mut budget)), [2], "alone in its frame, whatever its size");
        budget.roll(3);
        assert_eq!(order(q.take(&mut budget)), [3]);
    }

    #[test]
    fn refits_have_their_own_budget_and_order() {
        let mut budget = Budget::new(SMALL);
        let mut q: Backlog<u64> = Backlog::new();
        for k in 1..=3 {
            q.push(k, k, BlasJob::Build, 10);
        }
        for k in 10..=14 {
            q.push(k, k, BlasJob::Refit, 0);
        }
        budget.roll(1);
        assert_eq!(order(q.take(&mut budget)), [1, 2, 10, 11, 12]);
        budget.roll(2);
        assert_eq!(order(q.take(&mut budget)), [3, 13, 14]);
        assert_eq!(budget.roll(3), Some((1, 0)));
    }

    #[test]
    fn a_freed_structure_stops_waiting() {
        let mut q: Backlog<u64> = Backlog::new();
        for k in [0x100, 0x200, 0x300] {
            q.push(k, k, BlasJob::Build, 1);
        }
        assert_eq!(q.retain(|k| k != 0x200), 1);
        assert_eq!(q.keys().collect::<Vec<_>>(), [0x100, 0x300]);
        assert!(q.remove(0x100).is_some());
        assert_eq!(q.keys().collect::<Vec<_>>(), [0x300]);
    }

    #[test]
    fn instances_of_a_blas_not_built_yet_are_masked_never_given_its_old_structure() {
        let live = [(0x1000, 0xA000), (0x2000, 0xB000)];
        // 0x2000 has an old structure but its new build waits; 0x3000 has none yet.
        let waiting: HashSet<u64> = [0x2000, 0x3000].into_iter().collect();
        let (table, named) = table_entries(4096, &live, &waiting);
        assert_eq!(remap_lookup(&table, 0x1000), Remap::Host(0xA000));
        assert_eq!(remap_lookup(&table, 0x2000), Remap::NotReady);
        assert_eq!(remap_lookup(&table, 0x3000), Remap::NotReady);
        assert_eq!(remap_lookup(&table, 0x4000), Remap::Missing);
        assert_eq!(named, [0], "the table keeps alive only what it names");
        // Built: named again.
        let (table, _) = table_entries(4096, &live, &HashSet::new());
        assert_eq!(remap_lookup(&table, 0x2000), Remap::Host(0xB000));
    }

    #[test]
    fn a_table_made_with_the_kept_sets_finds_what_a_new_one_finds() {
        let live: Vec<(u64, u64)> = (1..=300u64).map(|i| (i << 16, 0xA000_0000 + i)).collect();
        let waiting_keys: Vec<u64> = (250..=320u64).map(|i| i << 16).collect();
        let fresh: HashSet<u64> = waiting_keys.iter().copied().collect();
        let (table, named) = table_entries(4096, &live, &fresh);
        let mut s = super::TableScratch::default();
        // A making before, of other keys: nothing of it is left after.
        s.waiting.insert(0x7777_0000);
        super::table_entries_into(4096, &live[..10], &s.waiting, &mut s.known, &mut s.spare, &mut s.named);
        s.waiting.clear();
        s.waiting.extend(waiting_keys.iter().copied());
        super::table_entries_into(4096, &live, &s.waiting, &mut s.known, &mut s.spare, &mut s.named);
        assert_eq!(s.named, named);
        assert_eq!(s.spare.len(), table.len());
        for key in (0..=330u64).map(|i| i << 16).chain([0x7777_0000]) {
            assert_eq!(remap_lookup(&s.spare, key), remap_lookup(&table, key), "{key:#x}");
        }
    }

    #[test]
    fn the_remap_masks_and_counts_a_blas_not_built_yet_and_compiles() {
        assert!(super::REMAP_HLSL.contains("not_ready = !found;"));
        assert!(super::REMAP_HLSL.contains("g_stats.InterlockedAdd(16, 1, seen)"));
        let code = crate::host::compile(super::REMAP_HLSL, windows::core::s!("remap"), windows::core::s!("cs_5_1"));
        assert!(code.is_ok_and(|c| !c.is_empty()), "REMAP_HLSL compiles");
    }

    #[test]
    fn blas_work_is_cut_into_chunks_by_count_and_bytes_in_order() {
        assert_eq!(chunks(&[], 4, 100), Vec::<std::ops::Range<usize>>::new());
        assert_eq!(chunks(&[1; 10], 4, 100), [0..4, 4..8, 8..10]);
        assert_eq!(chunks(&[60, 60, 30, 10, 500, 1], 4, 100), [0..1, 1..4, 4..5, 5..6]);
    }

    #[test]
    fn positions_not_finite_or_past_1e10_move_onto_the_first_and_others_stay() {
        assert_eq!(FAR_BITS, 1e10f32.to_bits(), "the bound is 1e10");
        let first = [1.0, 2.0, 3.0];
        let kept = [[0.0, -0.0, 1.0], [1e10, -1e10, 5e9], [f32::MIN_POSITIVE, -3.5, 123_456.78]];
        for p in kept {
            assert_eq!(sane_position(p, first).map(f32::to_bits), p.map(f32::to_bits), "{p:?} kept as is");
        }
        let far = f32::from_bits(FAR_BITS + 1);
        let bad = [[f32::INFINITY, 0.0, 0.0], [0.0, f32::NEG_INFINITY, 0.0], [0.0, 0.0, f32::NAN], [far, 0.0, 0.0], [0.0, -far, 0.0], [1.0, 2.0, -3e38]];
        for p in bad {
            // Never NaN (one NaN vertex makes no inactive triangle, but a NaN
            // box): onto the geometry's first vertex, the origin if it is bad.
            assert_eq!(sane_position(p, first), first, "{p:?} moves onto the first vertex");
            assert_eq!(sane_position(p, sane_first(p)), [0.0; 3], "{p:?}: the origin when the first is bad too");
        }
        assert_eq!(sane_first(first), first);
        assert_eq!(NAN_BITS, 0x7FC0_0000, "whole inactive geometries keep their NaN vertices");
    }

    #[test]
    fn triangles_naming_a_vertex_past_the_count_become_0_0_0_in_their_place() {
        assert_eq!(sane_triangle([0, 1, 2], 3), [0, 1, 2]);
        assert_eq!(sane_triangle([2, 2, 2], 3), [2, 2, 2]);
        assert_eq!(sane_triangle([0, 1, 3], 3), [0, 0, 0], "one index at the count");
        assert_eq!(sane_triangle([u32::MAX, 0, 1], 3), [0, 0, 0]);
        assert_eq!(sane_triangle([0, 0, 0], 0), [0, 0, 0], "no vertex: degenerate");
        // A buffer keeps one triangle per triangle: `PrimitiveIndex` stays.
        let ib = [0u32, 1, 2, 7, 1, 2, 3, 4, 5];
        let out: Vec<[u32; 3]> = ib.chunks(3).map(|t| sane_triangle([t[0], t[1], t[2]], 6)).collect();
        assert_eq!(out, [[0, 1, 2], [0, 0, 0], [3, 4, 5]]);
    }

    #[test]
    fn the_card_copies_follow_the_cpu_rules_and_compile() {
        assert!(SANITIZE_HLSL.contains("0x501502F9u"), "copy_vb compares FAR_BITS");
        assert!(SANITIZE_HLSL.contains("0x7FC00000u"), "copy_vb writes NAN_BITS");
        assert!(SANITIZE_HLSL.contains("tri.x >= limit || tri.y >= limit || tri.z >= limit"));
        // Boxes: inverted or not sane ones made NaN, or a point where the
        // structure may be refitted; half floats read and sanitised as floats.
        assert!(SANITIZE_HLSL.contains("any(asfloat(lo) > asfloat(hi))"));
        assert!(SANITIZE_HLSL.contains("(mode & 0x200u) != 0"));
        for entry in [windows::core::s!("clamp_ib"), windows::core::s!("copy_vb"), windows::core::s!("copy_aabb")] {
            let code = crate::host::compile(SANITIZE_HLSL, entry, windows::core::s!("cs_5_1"));
            assert!(code.is_ok_and(|c| !c.is_empty()), "SANITIZE_HLSL compiles");
        }
    }

    #[test]
    fn a_lease_is_never_handed_out_twice_while_held_and_is_reused_once_given_back() {
        let mut pool: LeasePool<u32> = LeasePool::new();
        assert_eq!(LeasePool::<u32>::bucket(1), LEASE_MIN);
        assert_eq!(LeasePool::<u32>::bucket(LEASE_MIN + 1), LEASE_MIN * 2);
        assert_eq!(LeasePool::<u32>::bucket(3 << 20), 4 << 20);
        let b = LeasePool::<u32>::bucket(1 << 20);
        // Two builds in flight (two lists): neither finds a spare, both make
        // their own.
        assert_eq!(pool.take(b), None);
        assert_eq!(pool.take(b), None);
        // The first list is reset: its piece is the next build's.
        assert_eq!(pool.give(b, 1), None);
        assert_eq!(pool.take(LeasePool::<u32>::bucket(2 << 20)), None, "another size: not that piece");
        assert_eq!(pool.take(b), Some(1));
        assert_eq!(pool.take(b), None, "taken: not handed out again");
        // Past the spare bound a piece given back is let go.
        let big = LEASE_SPARE / 2;
        assert_eq!(pool.give(big, 2), None);
        assert_eq!(pool.give(big, 3), None);
        assert_eq!(pool.give(b, 4), Some(4), "over the spare bound: let go");
        assert_eq!(pool.free_bytes, LEASE_SPARE);
        assert!(pool.take(big).is_some());
        assert_eq!(pool.free_bytes, big);
    }

    #[test]
    fn a_program_is_counted_by_how_many_of_its_loops_were_lifted() {
        let q = |found: [u16; 2], lifted: [u16; 2]| RayQueries { found, lifted, ..Default::default() };
        assert_eq!(lift_class(&RayQueries::default()), None, "no traversal loop: not counted");
        assert_eq!(lift_class(&q([2, 3], [2, 3])), Some(0), "all lifted");
        assert_eq!(lift_class(&q([2, 3], [1, 3])), Some(1), "partly");
        assert_eq!(lift_class(&q([0, 4], [0, 0])), Some(2), "none: the software walk");
    }

    // --- BLAS budget, least recently used out (#3706) ---

    use super::{BlasLru, BlasMemory, Ledger, LiveBlas, OwnedBuild, OwnedGeometry, blas_budget, marked};

    fn blas(dest: u64, flags: u32) -> OwnedBuild {
        OwnedBuild {
            dest_va: dest,
            source_va: dest,
            is_tlas: false,
            is_rehydrate: false,
            flags,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Aabbs { flags: 0, count: 1, start_address: 0x1000, stride: 24 }],
            postbuild: vec![(0x2000, 0)],
            marks: None,
        }
    }

    #[test]
    fn a_refused_rebuild_stays_evicted_until_asked_again() {
        use super::InputMark;
        use std::sync::Arc;
        let mut lru = BlasLru::new(0);
        lru.asked(&blas(0xA, 0), 1);
        let marks: Arc<[InputMark]> = Arc::from(vec![InputMark { ranges: [(0x1000, 24), (0x1000, 0)], hash: Some(5) }]);
        // Marks of another request than the recipe's are not taken.
        let mut other = blas(0xA, 0);
        other.geometries = vec![OwnedGeometry::Aabbs { flags: 0, count: 2, start_address: 0x1000, stride: 24 }];
        lru.prepared(&other, marks.clone());
        assert!(lru.recipes[&0xA].marks.is_none());
        lru.prepared(&blas(0xA, 0), marks.clone());
        assert_eq!(lru.recipes[&0xA].marks.as_deref(), Some(&marks[..]));
        lru.evict(0xA);
        let stamp = lru.submit(2);
        lru.complete(stamp, [0xA]);
        let wanted = lru.take_wanted();
        assert_eq!(wanted.len(), 1);
        assert_eq!(wanted[0].1.marks.as_deref(), Some(&marks[..]), "the recipe keeps its marks through the eviction");
        let (key, recipe) = wanted.into_iter().next().unwrap();
        lru.refuse(key, recipe);
        assert!(lru.evicted.contains_key(&0xA), "evicted again: masked in the table");
        assert!(!lru.recipes.contains_key(&0xA) && !lru.rebuilding.contains(&0xA));
        let stamp = lru.submit(3);
        lru.complete(stamp, [0xA]);
        assert!(lru.take_wanted().is_empty(), "named again: not wanted while refused");
        lru.asked(&blas(0xA, 0), 4);
        assert!(!lru.refused.contains(&0xA) && !lru.evicted.contains_key(&0xA), "asked anew: a fresh recipe");
        assert!(lru.recipes[&0xA].marks.is_none(), "not prepared yet");
    }

    fn live(keys: &[u64]) -> Vec<LiveBlas> {
        keys.iter().map(|&k| LiveBlas { keys: vec![k], bytes: 100 }).collect()
    }

    fn keys_of(live: &[LiveBlas], picked: Vec<usize>) -> Vec<u64> {
        picked.into_iter().map(|i| live[i].keys[0]).collect()
    }

    #[test]
    fn the_budget_is_a_tenth_of_the_cards_capped_at_1_5_gb() {
        assert_eq!(blas_budget(0), 256 << 20, "unknown: the least");
        assert_eq!(blas_budget(10_000 << 20), 1000 << 20);
        assert_eq!(blas_budget(22_000 << 20), 1536 << 20, "RTX 4090: capped");
    }

    /// Nothing is judged on a frame whose TLASes have not come back: a BLAS
    /// a TLAS in flight may name stays, however old its last known use.
    #[test]
    fn a_blas_a_tlas_in_flight_may_name_is_never_evicted() {
        let mut lru = BlasLru::new(100);
        lru.asked(&blas(0xA, 0), 5);
        let l = live(&[0xA]);
        let stamp = lru.submit(10);
        assert!(lru.victims(300, &l, 1, 8, |_| false).is_empty(), "the TLAS of frame 10 is in flight");
        // It came back naming 0xA: used at 10.
        lru.complete(stamp, [0xA]);
        let stamp2 = lru.submit(100);
        assert!(lru.victims(300, &l, 1, 8, |_| false).is_empty(), "horizon 100: used at 10, kept 100 frames");
        lru.complete(stamp2, []);
        assert_eq!(keys_of(&l, lru.victims(300, &l, 1, 8, |_| false)), vec![0xA], "all back, unused since 10");
        // One whose list was never reset stops holding the judgement back.
        let mut lru = BlasLru::new(100);
        lru.asked(&blas(0xA, 0), 5);
        let _lost = lru.submit(10);
        assert!(lru.victims(500, &l, 1, 8, |_| false).is_empty());
        assert_eq!(lru.victims(10 + super::FEEDBACK_LOST_FRAMES, &l, 1, 8, |_| false).len(), 1);
    }

    #[test]
    fn the_least_recently_named_go_first_and_only_as_many_as_needed() {
        let mut lru = BlasLru::new(10);
        for (k, f) in [(0xA, 50), (0xB, 20), (0xC, 30), (0xD, 95)] {
            lru.asked(&blas(k, 0), f);
        }
        let l = live(&[0xA, 0xB, 0xC, 0xD]);
        assert_eq!(keys_of(&l, lru.victims(100, &l, 250, 8, |_| false)), vec![0xB, 0xC, 0xA], "oldest first; 0xD too recent");
        assert_eq!(keys_of(&l, lru.victims(100, &l, 150, 8, |_| false)), vec![0xB, 0xC], "enough bytes");
        assert_eq!(keys_of(&l, lru.victims(100, &l, 1000, 1, |_| false)), vec![0xB], "at most one");
        assert_eq!(keys_of(&l, lru.victims(100, &l, 1000, 8, |k| k == 0xB)), vec![0xC, 0xA], "one waiting stays");
        // A mark of use moves one to the back.
        let s = lru.submit(95);
        lru.complete(s, [0xB]);
        assert_eq!(keys_of(&l, lru.victims(100, &l, 1000, 8, |_| false)), vec![0xC, 0xA]);
        // One with no request to build it from again never goes.
        let mut l2 = live(&[0xE]);
        l2[0].keys.push(0xC);
        assert!(lru.victims(100, &l2, 1000, 8, |_| false).is_empty(), "0xE has no request");
    }

    /// Bytes stay counted (pinned) while the lookup table, a TLAS or a list
    /// in flight holds them, and freed only once the last holder is let go
    /// past its fence.
    #[test]
    fn memory_is_counted_freed_only_past_the_last_fence() {
        let ledger: &'static Ledger = Box::leak(Box::default());
        let memory = std::sync::Arc::new(BlasMemory::new(4096, ledger));
        let in_tlas = memory.clone();
        assert_eq!(ledger.alive.load(super::Ordering::Relaxed), 4096);
        memory.evicted.store(true, super::Ordering::Relaxed);
        // Out of the lookup table: retired with its buffer (here, a list of
        // what waits for the fences).
        let mut retired = vec![memory];
        drop(in_tlas);
        assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 0, "still retired, under a fence");
        assert_eq!(ledger.alive.load(super::Ordering::Relaxed), 4096);
        retired.clear();
        assert_eq!(ledger.alive.load(super::Ordering::Relaxed), 0);
        assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 4096);
        assert_eq!(ledger.freed_evicted.load(super::Ordering::Relaxed), 4096);
        // The other way round: the fence passes first, a TLAS holds it on.
        let memory = std::sync::Arc::new(BlasMemory::new(512, ledger));
        let in_tlas = memory.clone();
        drop(memory);
        assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 4096, "the TLAS still holds it");
        drop(in_tlas);
        assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 4096 + 512);
        assert_eq!(ledger.freed_evicted.load(super::Ordering::Relaxed), 4096, "not evicted");
    }

    #[test]
    fn an_evicted_blas_named_again_is_built_again_from_the_titles_last_request() {
        let update = super::D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32;
        let mut lru = BlasLru::new(10);
        lru.asked(&blas(0xA, 0), 1);
        // A refit later: its geometries are the newest.
        let mut refit = blas(0xA, update | 4);
        refit.geometries = vec![OwnedGeometry::Aabbs { flags: 0, count: 2, start_address: 0x3000, stride: 24 }];
        lru.asked(&refit, 2);
        lru.evict(0xA);
        assert!(lru.take_wanted().is_empty(), "not named");
        // The card marks the slot of 0xA (the table lists it masked).
        let slots = [0, 0xA, 0xB, 0];
        let s = lru.submit(50);
        lru.complete(s, marked(&[0, s, s.wrapping_sub(1), s], s, &slots));
        let wanted = lru.take_wanted();
        assert_eq!(wanted.len(), 1);
        let (key, r) = &wanted[0];
        assert_eq!(*key, 0xA);
        assert_eq!(r.flags, 4, "a full build, not an update");
        assert_eq!(r.source_va, 0);
        assert!(r.postbuild.is_empty(), "the title reads no postbuild of ours");
        assert!(matches!(r.geometries[0], OwnedGeometry::Aabbs { count: 2, start_address: 0x3000, .. }));
        assert!(lru.rebuilding.contains(&0xA));
        // Its build goes through the frame's budget like any other.
        let mut backlog = Backlog::new();
        backlog.push(*key, r.clone(), BlasJob::Build, 48);
        let mut budget = Budget::new(SMALL);
        budget.roll(51);
        assert_eq!(backlog.take(&mut budget).len(), 1);
        // The title asking for it itself first replaces what was evicted.
        lru.evict(0xA);
        lru.asked(&blas(0xA, 0), 60);
        let s = lru.submit(61);
        lru.complete(s, [0xA]);
        assert!(lru.take_wanted().is_empty(), "the title's own build, nothing to build again");
        // Freed by the title: forgotten.
        lru.evict(0xA);
        lru.forget(|k| k == 0xA);
        let s = lru.submit(70);
        lru.complete(s, [0xA]);
        assert!(lru.take_wanted().is_empty());
    }

    #[test]
    fn a_copy_is_built_again_from_its_sources_request() {
        let mut lru = BlasLru::new(10);
        lru.asked(&blas(0xA, 0), 1);
        lru.copied(0xC, 0xA, 2);
        lru.evict(0xC);
        let s = lru.submit(3);
        lru.complete(s, [0xC]);
        let wanted = lru.take_wanted();
        assert_eq!(wanted.len(), 1);
        assert_eq!(wanted[0].1.dest_va, 0xC);
    }

    /// Hardware ray tracing: a copy of an evicted BLAS is not left with no
    /// structure and no recipe: kept as evicted with its source's request,
    /// wanted at once; a source not evicted is not this case.
    #[test]
    fn a_copy_of_an_evicted_blas_is_wanted_with_its_sources_request() {
        let mut lru = BlasLru::new(10);
        lru.asked(&blas(0xA, 0), 1);
        assert!(!lru.copied_evicted(0xC, 0xA, 2), "0xA is not evicted");
        lru.evict(0xA);
        assert!(lru.copied_evicted(0xC, 0xA, 3));
        assert!(lru.copied_evicted(0xC, 0xA, 4), "again: wanted once");
        let wanted = lru.take_wanted();
        assert_eq!(wanted.len(), 1);
        assert_eq!((wanted[0].0, wanted[0].1.dest_va), (0xC, 0xC));
        assert!(lru.evicted.contains_key(&0xA), "the source stays evicted");
        assert!(lru.recipes.contains_key(&0xC));
    }
}

/// Hardware ray tracing: the title's inputs read safely, the budget against
/// the card, the tables' range index, the remap's checks.
#[cfg(test)]
mod safe_reads_tests {
    use super::*;

    /// `words` at a word-aligned host address, as title memory.
    fn title(words: &[u32]) -> Vec<u32> {
        words.to_vec()
    }

    fn at(buf: &[u32]) -> u64 {
        buf.as_ptr() as u64
    }

    #[test]
    fn title_memory_is_read_whole_or_not_at_all() {
        let buf = title(&[1, 2, 3, 4]);
        assert_eq!(read_title(at(&buf), 8), Some(vec![1, 0, 0, 0, 2, 0, 0, 0]));
        assert_eq!(read_title(0, 8), None, "no address");
        assert_eq!(read_title(at(&buf), 0), None, "nothing asked");
        assert_eq!(read_title(at(&buf), MOST_TITLE_READ + 1), None, "past the most read at once");
        assert_eq!(read_title(0x10, 16), None, "memory not there is never read as zeros");
    }

    #[test]
    fn a_print_tells_changed_bytes_from_held_ones() {
        let mut buf = title(&[10, 11, 12, 13, 14, 15, 16, 17]);
        let bytes = read_title(at(&buf), 32).unwrap();
        let print = Print::of(at(&buf), &bytes[..8], at(&buf) + 32, &bytes[24..]);
        assert_eq!(print.holds(), Some(true));
        buf[3] = 99;
        assert_eq!(print.holds(), Some(true), "a change in the middle alone is not seen");
        buf[7] = 99;
        assert_eq!(print.holds(), Some(false), "the end changed");
        buf[7] = 17;
        buf[0] = 1;
        assert_eq!(print.holds(), Some(false), "the start changed");
        let gone = Print { ranges: [(0x10, 8), (0, 0)], hash: 0 };
        assert_eq!(gone.holds(), None, "not there: never served");
    }

    /// One meshlet (base 0), two packed triangles `0,1,2` and `1,2,3`,
    /// vertex indices 10 to 13.
    fn meshlet_ib() -> Vec<u32> {
        let tri = |a: u32, b: u32, c: u32| a | (b << 7) | (c << 14);
        let mut words = vec![1, 2, 0, 0, 0, 0, 0, tri(0, 1, 2), tri(1, 2, 3)];
        words.push(10 | (11 << 16));
        words.push(12 | (13 << 16));
        words
    }

    fn u16s(bytes: &[u8]) -> Vec<u16> {
        bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
    }

    #[test]
    fn a_meshlet_index_buffer_is_decoded_from_a_copy_of_its_bytes() {
        let buf = meshlet_ib();
        let mut stage = Vec::new();
        let (off, n, print) = decode_title_meshlet_ib(at(&buf), 6, 20, false, &mut stage).unwrap();
        assert_eq!((off, n), (0, 6));
        assert_eq!(u16s(&stage), vec![10, 11, 12, 11, 12, 13]);
        assert_eq!(print.holds(), Some(true));
        // Only the indices the triangles reach are read: four of them.
        assert_eq!(print.ranges[1].0 + print.ranges[1].1, at(&buf) + 9 * 4 + 4 * 2);

        let mut flipped = Vec::new();
        decode_title_meshlet_ib(at(&buf), 6, 20, true, &mut flipped).unwrap();
        assert_eq!(u16s(&flipped), vec![12, 11, 10, 13, 12, 11]);

        let mut short = Vec::new();
        decode_title_meshlet_ib(at(&buf), 6, 13, false, &mut short).unwrap();
        assert_eq!(u16s(&short), vec![10, 11, 12, 0, 0, 0], "a vertex past the count: degenerate");

        assert_eq!(decode_title_meshlet_ib(0x10, 6, 20, false, &mut Vec::new()).err(), Some(Inactive::NotReadable));
        assert_eq!(decode_title_meshlet_ib(at(&buf), 2, 20, false, &mut Vec::new()).err(), Some(Inactive::ZeroCounts));
        let empty = title(&[0, 0, 0]);
        assert_eq!(decode_title_meshlet_ib(at(&empty), 6, 20, false, &mut Vec::new()).err(), Some(Inactive::BadFormat));
    }

    #[test]
    fn a_quant24_vertex_buffer_is_decoded_with_its_header() {
        let one = 1.0f32.to_bits();
        // Bias 1,2,3, swizzle 2 (as stored), scale 1,1,1; then two vertices.
        let (q0, q1, q2) = (5u32, 7u32, 9u32);
        let w0 = (q0 << 8) | (q1 & 0xFF);
        let w1 = (q1 >> 8) | (q2 << 16);
        let buf = title(&[one, 2.0f32.to_bits(), 3.0f32.to_bits(), 2, one, one, one, 0, w0, w1, 0, 0]);
        let vb = at(&buf) + 0x20;
        let mut stage = Vec::new();
        let d = decode_title_quant24_vb(vb, 2, 8, &mut stage).unwrap();
        let floats: Vec<f32> = stage.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        assert_eq!(floats, vec![6.0, 9.0, 12.0, 1.0, 2.0, 3.0]);
        assert_eq!(d.first, [6.0, 9.0, 12.0]);
        assert_eq!(d.print.holds(), Some(true));

        let mut bad = buf.clone();
        bad[4] = f32::NAN.to_bits();
        assert_eq!(decode_title_quant24_vb(at(&bad) + 0x20, 2, 8, &mut Vec::new()).err(), Some(Inactive::BadFormat));
        assert_eq!(decode_title_quant24_vb(0x30, 2, 8, &mut Vec::new()).err(), Some(Inactive::NotReadable));
        assert_eq!(decode_title_quant24_vb(vb, 0, 8, &mut Vec::new()).err(), Some(Inactive::ZeroCounts));
    }

    #[test]
    fn each_reason_has_its_name_and_count() {
        let names: Vec<&str> = Inactive::ALL.iter().map(|w| w.name()).collect();
        assert_eq!(
            names,
            [
                "not readable",
                "bad format",
                "no host copy",
                "alignment",
                "zero counts",
                "too large",
                "no memory",
                "transform not sane"
            ]
        );
        for (i, w) in Inactive::ALL.iter().enumerate() {
            assert_eq!(*w as usize, i);
        }
        let before = INACTIVE[Inactive::TooLarge as usize].load(Ordering::Relaxed);
        note_inactive(Inactive::TooLarge, || "a test".to_string());
        assert!(INACTIVE[Inactive::TooLarge as usize].load(Ordering::Relaxed) > before);
        assert!(inactive_counts().contains("too large "));
    }

    #[test]
    fn the_blas_budget_leaves_the_card_its_room() {
        const MB: u64 = 1 << 20;
        // Room enough: the share.
        assert_eq!(blas_budget_fitting(1400 * MB, 14_000 * MB, 8_000 * MB, 600 * MB), 1400 * MB);
        // Run 1: 12.1 of 14.5 GB in use, 687 MB of it BLASes: room for the
        // share (BLASes may grow by 761 MB with 768 MB still free).
        assert_eq!(blas_budget_fitting(1448 * MB, 14_486 * MB, 12_103 * MB, 687 * MB), 1448 * MB);
        // 13.5 GB in use: what is left past the 768 MB kept free, the
        // BLASes' own bytes counted theirs.
        let b = blas_budget_fitting(1448 * MB, 14_486 * MB, 13_500 * MB, 687 * MB);
        assert_eq!(b, (14_486 - 768 - (13_500 - 687)) * MB);
        // Past the card: the least.
        assert_eq!(blas_budget_fitting(1400 * MB, 14_000 * MB, 14_500 * MB, 100 * MB), BLAS_BUDGET_TIGHT_LEAST);
    }

    #[test]
    fn the_blas_switch_sets_the_share_in_mb() {
        assert_eq!(blas_mb_of(None), None);
        assert_eq!(blas_mb_of(Some("256")), Some(BlasMb::Fixed(256 << 20)));
        assert_eq!(blas_mb_of(Some(" 512 ")), Some(BlasMb::Fixed(512 << 20)));
        assert_eq!(blas_mb_of(Some("8")), Some(BlasMb::Fixed(BLAS_BUDGET_TIGHT_LEAST)), "never below the least");
        assert_eq!(blas_mb_of(Some("lots")), None);
        assert_eq!(blas_mb_of(Some(" Room ")), Some(BlasMb::Room));
    }

    #[test]
    fn the_room_share_grows_under_the_line_only() {
        const MB: u64 = 1 << 20;
        let local = 14_656 * MB;
        // The rest of the process near the 85 % line already: the 10 %
        // share, as without the switch.
        assert_eq!(blas_room_share(local, 13_667 * MB, 1_500 * MB), blas_budget(local));
        // Room under the line: what is left there, at most 3 GB.
        let others = 10_000 * MB;
        assert_eq!(blas_room_share(local, others + 1_000 * MB, 1_000 * MB), local / 100 * 85 - others);
        assert_eq!(blas_room_share(local, 2_000 * MB, 1_000 * MB), BLAS_ROOM_MOST);
    }

    #[test]
    fn the_scratch_tight_switch_is_mb_at_most_the_spare() {
        assert_eq!(lease_spare_tight_of(None), LEASE_SPARE_TIGHT, "32 MB by default, as before");
        assert_eq!(lease_spare_tight_of(Some(" 128 ")), 128 << 20);
        assert_eq!(lease_spare_tight_of(Some("0")), 0);
        assert_eq!(lease_spare_tight_of(Some("100000")), LEASE_SPARE);
        assert_eq!(lease_spare_tight_of(Some("lots")), LEASE_SPARE_TIGHT);
    }

    #[test]
    fn a_rebuild_is_given_only_while_every_mark_holds() {
        let m = |h: u64| InputMark { ranges: [(0x1000, 64), (0x2000, 64)], hash: Some(h) };
        let marks = [m(1), m(2)];
        let all = |_: &InputMark| true;
        let not_two = |x: &InputMark| x.hash != Some(2);
        assert_eq!(rebuild_verdict(false, None, all), Rebuild::Given, "the check off: as before");
        assert_eq!(rebuild_verdict(false, Some(&marks[..]), not_two), Rebuild::Given);
        assert_eq!(rebuild_verdict(true, Some(&marks[..]), all), Rebuild::Given);
        assert_eq!(rebuild_verdict(true, Some(&marks[..]), not_two), Rebuild::Changed);
        assert_eq!(rebuild_verdict(true, None, all), Rebuild::NoMarks);
        assert_eq!(rebuild_verdict(true, Some(&marks[..0]), not_two), Rebuild::Given, "no input read: nothing to change");
    }

    #[test]
    fn an_input_mark_sees_its_ends_change_and_memory_go() {
        let mut bytes = vec![7u8; 4096];
        let at = bytes.as_ptr() as u64;
        let mark = InputMark::of_range(at, 4096);
        assert!(mark.hash.is_some());
        assert!(mark.holds());
        bytes[2000] = 1;
        assert!(mark.holds(), "a change in the middle alone is not seen");
        bytes[4095] = 1;
        assert!(!mark.holds(), "the end changed");
        bytes[4095] = 7;
        assert!(mark.holds());
        bytes[0] = 9;
        assert!(!mark.holds(), "the start changed");
        let short = InputMark::of_range(at, 16);
        assert_eq!(short.ranges[1].1, 0, "short: all of it in the head");
        let gone = InputMark::of_range(0, 64);
        assert_eq!(gone.hash, None, "not there");
        assert!(gone.holds(), "still not there: as it was");
        std::hint::black_box(&bytes);
    }

    #[test]
    fn spare_build_memory_is_cut_down_largest_first() {
        let mut pool: LeasePool<u32> = LeasePool::new();
        let b = LEASE_MIN;
        assert_eq!(pool.give_within(b, 1, 4 * b), None);
        assert_eq!(pool.give_within(2 * b, 2, 4 * b), None);
        assert_eq!(pool.give_within(2 * b, 3, 4 * b), Some(3), "past the bound given: let go");
        assert_eq!(pool.free_bytes, 3 * b);
        assert!(pool.trim(4 * b).is_empty());
        assert_eq!(pool.trim(b), vec![2]);
        assert_eq!(pool.free_bytes, b);
        assert_eq!(pool.take(b), Some(1));
    }

    #[test]
    fn freed_ranges_look_at_the_tables_only_where_a_key_is() {
        // Addresses of this test alone (the set is the whole process's).
        let base = 0x7A5_0000_0000u64;
        assert!(!keyed_within(base, base + (1 << 20)));
        note_keyed(base + 0x1_2345);
        assert!(keyed_within(base + 0x1_0000, base + 0x2_0000), "its piece");
        assert!(keyed_within(base, base + (4 << 20)), "a large range");
        assert!(!keyed_within(base + 0x2_0000, base + 0x3_0000), "the next piece");
        assert!(!keyed_within(base + 0x1_0000, base + 0x1_0000), "nothing");
        // A range covering part of its piece keeps it noted.
        unkeyed(base + 0x1_8000, base + 0x2_0000);
        assert!(keyed_within(base + 0x1_0000, base + 0x2_0000));
        unkeyed(base + 0x1_0000, base + 0x2_0000);
        assert!(!keyed_within(base, base + (1 << 20)), "freed whole: let go");
        note_keyed(0);
        assert!(!keyed_within(0, 0x1_0000), "address 0 is no key");
    }

    #[test]
    fn the_remap_masks_instances_with_transforms_not_finite() {
        assert!(REMAP_HLSL.contains("g_stats.InterlockedAdd(20, 1, nonfinite)"));
        assert!(REMAP_HLSL.contains("!bad && (c_lo | c_hi) != 0"));
        // (Hardware ray tracing: and past the bound, counted at 32, the
        // geometry transforms' bounds; a masked one given the identity.)
        assert!(REMAP_HLSL.contains("g_stats.InterlockedAdd(32, 1, far_seen)"));
        assert!(REMAP_HLSL.contains(&format!("> {TX_MOST_LINEAR:e}")), "the 3x3 bound");
        assert!(REMAP_HLSL.contains(&format!("> {TX_MOST_TRANSLATION:e}")), "the translation's");
        assert!(REMAP_HLSL.contains("d0 = uint4(asuint(1.0f), 0, 0, 0);"));
        assert!(SANITIZE_HLSL.contains("(mode & 0x100u) != 0"), "copy_vb keeps updatable triangles active");
        for (code, entry) in [
            (REMAP_HLSL, windows::core::s!("remap")),
            (SANITIZE_HLSL, windows::core::s!("copy_vb")),
            (SANITIZE_HLSL, windows::core::s!("clamp_ib")),
        ] {
            let compiled = crate::host::compile(code, entry, windows::core::s!("cs_5_1"));
            assert!(compiled.is_ok_and(|c| !c.is_empty()), "compiles");
        }
    }

    /// Hardware ray tracing: a geometry's transform is taken and checked at
    /// the title's call: 12 finite values within the bounds are kept as
    /// they were then, whatever the title writes after; not finite, past the
    /// bound or not readable is bad.
    #[test]
    fn a_transform_is_taken_at_the_call_and_checked() {
        let identity = [1.0f32, 0.0, 0.0, 5.0, 0.0, 1.0, 0.0, -9e6, 0.0, 0.0, 1.0, 0.0];
        let mut buf = title(&identity.map(f32::to_bits));
        let taken = take_transform(at(&buf));
        assert_eq!(taken, TitleTx::Taken(identity.map(f32::to_bits)));
        buf[0] = f32::NAN.to_bits();
        assert_eq!(take_transform(at(&buf)), TitleTx::Bad(TxBad::NotFinite));
        assert_eq!(taken, TitleTx::Taken(identity.map(f32::to_bits)), "taken stays as it was");
        buf[0] = 2e6f32.to_bits();
        assert_eq!(take_transform(at(&buf)), TitleTx::Bad(TxBad::PastBound), "past 1e6 in the 3x3");
        buf[0] = 1.0f32.to_bits();
        buf[3] = 2e7f32.to_bits();
        assert_eq!(take_transform(at(&buf)), TitleTx::Bad(TxBad::PastBound), "past 1e7 the translation");
        buf[3] = (-1e7f32).to_bits();
        assert!(matches!(take_transform(at(&buf)), TitleTx::Taken(_)), "at the bound");
        assert_eq!(take_transform(0), TitleTx::None);
        assert_eq!(take_transform(0x30), TitleTx::Bad(TxBad::NotReadable));
        // Random words (memory handed out again) nearly always fail.
        let mut x = 0x1234_5678u32;
        let mut failed = 0;
        for _ in 0..1000 {
            let words: [u32; 12] = std::array::from_fn(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x
            });
            failed += usize::from(tx_problem(&words).is_some());
        }
        assert!(failed > 990, "{failed} of 1000 random transforms fail");
    }

    #[test]
    fn a_tlas_build_is_the_same_only_with_its_instances_flags_count_and_map() {
        let a = TlasMade { count: 100, flags: 1, instances: words_hash(&[7u8; 6400]), map: 3 };
        assert_eq!(tlas_same(None, a), (false, false));
        assert_eq!(tlas_same(Some(a), a), (true, true));
        assert_eq!(tlas_same(Some(a), TlasMade { map: 4, ..a }), (true, false));
        assert_eq!(tlas_same(Some(a), TlasMade { flags: 0, ..a }), (false, false));
        assert_eq!(tlas_same(Some(a), TlasMade { count: 99, ..a }), (false, false));
        let mut moved = [7u8; 6400];
        moved[64 * 50 + 12] = 8;
        assert_eq!(tlas_same(Some(a), TlasMade { instances: words_hash(&moved), ..a }), (false, false));
        // The length is in the hash, and so are bytes past the last word.
        assert_ne!(words_hash(&[0u8; 8]), words_hash(&[0u8; 16]));
        assert_ne!(words_hash(&[0, 0, 0, 0, 0, 0, 0, 0, 1]), words_hash(&[0, 0, 0, 0, 0, 0, 0, 0, 2]));
    }

    #[test]
    fn half_floats_read_as_their_values() {
        assert_eq!(f16_value(0x3C00), 1.0);
        assert_eq!(f16_value(0xC000), -2.0);
        assert_eq!(f16_value(0x0000), 0.0);
        assert_eq!(f16_value(0x7BFF), 65504.0);
        assert_eq!(f16_value(0x0001), 1.0 / 16_777_216.0);
        assert_eq!(f16_value(0x7C00), f32::INFINITY);
        assert!(f16_value(0x7E00).is_nan());
    }

    /// `VICTORY_HW_RT_CHECK=1`'s record of a geometry: the transform as
    /// taken and as title memory has it now, and the box of its vertices.
    #[test]
    fn the_check_record_names_the_transform_and_the_vertex_box() {
        let tx = [1.0f32, 0.0, 0.0, 2.0, 0.0, 1.0, 0.0, 3.0, 0.0, 0.0, 1.0, 4.0];
        let mut txbuf = title(&tx.map(f32::to_bits));
        let verts = title(&[1.0f32, 2.0, 3.0, -1.0, 5.0, 0.5, f32::NAN, 0.0, 0.0].map(f32::to_bits));
        let g = |txbuf: &[u32]| OwnedGeometry::Triangles {
            flags: 0,
            transform3x4: at(txbuf),
            tx: take_transform(at(txbuf)),
            index_format: 0,
            vertex_format: 6, // R32G32B32_FLOAT
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_buffer: at(&verts),
            vertex_stride: 12,
        };
        let geometry = g(&txbuf);
        let text = check_inputs_text(&geometry);
        assert!(text.contains("the same in title memory now"), "{text}");
        assert!(text.contains("box [-1.0, 2.0, 0.5] to [1.0, 5.0, 3.0], not sane 1"), "{text}");
        txbuf[3] = 7.0f32.to_bits();
        let text = check_inputs_text(&geometry);
        assert!(text.contains("in title memory now [1e0 0e0 0e0 7e0"), "{text}");
    }
}
