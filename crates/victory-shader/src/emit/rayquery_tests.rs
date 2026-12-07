#![cfg(test)]

//! Hardware ray tracing (`VICTORY_HW_RT=1`, `rayquery.rs`): the lifting of
//! the console's traversal loops to DXR 1.1 `RayQuery`.
//!
//! - A node test that is not a traversal loop (the synthetic program of
//!   `intersect_tests.rs`) is not lifted: the program keeps its software walk,
//!   unchanged, and says why.
//! - A `RayQuery` program as `rayquery.rs` emits it (handle in the entry, the
//!   structure at [`SLOT_TLAS_BASE`], `Proceed` loop, committed getters)
//!   passes `dxil.dll` and makes a compute pipeline on WARP with the root
//!   signature the host builds for it.
//! - Offline, by hand (`--ignored`): the title's ray-tracing programs of a
//!   local `known-shaders.bin` (`VICTORY_KNOWN_SHADERS`, never in the
//!   repository), how many of their loops are lifted, and that every lifted
//!   one validates. It prints counts, the programs' short hashes and their
//!   names.
//!
//! From mandy (Callimann8, 3fdfbaa4 and 9cedb84c), written there for that
//! tree; the lifting is ported from Leslie-d-a/VIctory-NVIDIA-HWRT 570a7f7c,
//! original by dakisback2 85b0b11b. Changed here: names, the WARP test skips
//! where WARP cannot, and the offline test names the programs.

use super::bitcode::{Attr, Cast, Term, pred};
use super::intersect_tests::{WHOLE, native, program};
use super::shader::{SLOT_TLAS_BASE, Shader, rq_op};
use super::{HostShader, TEST_HW_RT, lower, validator};
use crate::native::HwStage;
use crate::{io, ir, resource, structure};

/// `TEST_HW_RT` set for the scope (and the host's 32-lane waves, as NVIDIA's).
struct HwRt(Option<bool>, Option<u32>);

impl HwRt {
    fn on(on: bool) -> Self {
        Self(TEST_HW_RT.replace(Some(on)), lower::TEST_HOST_WAVE.replace(Some(32)))
    }
}

impl Drop for HwRt {
    fn drop(&mut self) {
        TEST_HW_RT.set(self.0);
        lower::TEST_HOST_WAVE.set(self.1);
    }
}

fn lowered(words: &[u32]) -> (Vec<u8>, super::RayQueries) {
    let native = native(words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resources");
    let io = io::raise(&p, &native).expect("io::raise");
    let l = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .expect("lowered");
    assert!(l.tlas_srvs.is_empty() || l.ray_queries.lifted() > 0);
    (l.dxil, l.ray_queries)
}

#[test]
fn a_node_test_outside_a_traversal_loop_keeps_the_software_walk_and_says_why() {
    let words = program(true, WHOLE);
    let (off, none) = {
        let _g = HwRt::on(false);
        lowered(&words)
    };
    assert_eq!(none, super::RayQueries::default(), "nothing is counted with the switch off");
    let (on, rq) = {
        let _g = HwRt::on(true);
        lowered(&words)
    };
    assert_eq!(rq.found, [1, 0], "the one bvh64 site is found");
    assert_eq!(rq.lifted, [0, 0], "and not lifted");
    assert!(rq.tlas_srvs.is_empty());
    let why = rq.why.expect("a reason");
    assert!(why.contains("not inside a natural loop"), "{why}");
    let missed = {
        let _g = HwRt::on(false);
        let _m = Miss::on();
        lowered(&words).0
    };
    assert_ne!(missed, off, "the miss form is not the walk");
    assert_eq!(on, missed, "the program falls back to the software walk's miss form");
}

/// `VICTORY_HW_RT_LIFT=0` (#3706 diagnostic): with hardware ray tracing on,
/// no loop is lifted and the program is the software walk's forced-miss
/// form, both node-test forms.
#[test]
fn with_hw_rt_lift_0_the_program_is_the_fallback_miss_form() {
    for wide in [true, false] {
        let words = program(wide, WHOLE);
        let missed = {
            let _g = HwRt::on(false);
            let _m = Miss::on();
            lowered(&words).0
        };
        let (unlifted, rq) = {
            let _g = HwRt::on(true);
            let old = super::TEST_HW_RT_LIFT.replace(Some(false));
            let out = lowered(&words);
            super::TEST_HW_RT_LIFT.set(old);
            out
        };
        assert_eq!(rq.lifted, [0, 0], "wide={wide}: nothing lifted");
        assert!(rq.tlas_srvs.is_empty(), "wide={wide}: no structure bound");
        assert_eq!(unlifted, missed, "wide={wide}: the fallback-miss form");
    }
}

/// `TEST_MISS` set for the scope (as `VICTORY_BVH_MISS=1`).
struct Miss(bool);

impl Miss {
    fn on() -> Self {
        Self(super::lower::intersect::TEST_MISS.replace(true))
    }
}

impl Drop for Miss {
    fn drop(&mut self) {
        super::lower::intersect::TEST_MISS.set(self.0);
    }
}

/// With `VICTORY_HW_RT=1` the title's builder never runs, so the console
/// structures are never written: a loop left on the software walk misses
/// every node even with `VICTORY_BVH_MISS=0` (here: `TEST_MISS` off, the
/// switch unset), or it would walk memory nobody filled (#3706: a device
/// removal after about 100 s). Both node-test forms.
#[test]
fn with_hardware_ray_tracing_the_fallback_misses_even_with_bvh_miss_0() {
    for wide in [true, false] {
        let words = program(wide, WHOLE);
        assert!(!super::lower::intersect::TEST_MISS.get());
        let walk = {
            let _g = HwRt::on(false);
            lowered(&words).0
        };
        let missed = {
            let _g = HwRt::on(false);
            let _m = Miss::on();
            lowered(&words).0
        };
        let _g = HwRt::on(true);
        assert!(super::bvh_miss(), "wide={wide}: hardware path, the fallback misses");
        let (fallback, rq) = lowered(&words);
        assert_eq!(rq.lifted, [0, 0], "wide={wide}: not lifted, so the fallback");
        assert_ne!(fallback, walk, "wide={wide}: not the walk");
        assert_eq!(fallback, missed, "wide={wide}: the miss form");
    }
}

/// Beside the title's own builder (`VICTORY_HW_RT=1` with
/// `VICTORY_BVH_BUILDER=1`): the console structures are written, so a loop
/// not lifted keeps its software walk, byte for byte, never the miss form.
/// Both node-test forms.
#[test]
fn beside_the_titles_builder_a_loop_not_lifted_keeps_its_walk() {
    for wide in [true, false] {
        let words = program(wide, WHOLE);
        let walk = {
            let _g = HwRt::on(false);
            lowered(&words).0
        };
        let _g = HwRt::on(true);
        let old = super::TEST_HW_RT_BESIDE.replace(Some(true));
        let miss = super::bvh_miss();
        let (kept, rq) = lowered(&words);
        super::TEST_HW_RT_BESIDE.set(old);
        assert!(!miss, "wide={wide}: no forced miss beside the builder");
        assert_eq!(rq.lifted, [0, 0], "wide={wide}: not lifted");
        assert!(rq.why.is_some(), "wide={wide}: and it says why");
        assert_eq!(kept, walk, "wide={wide}: the walk, unchanged");
    }
}

/// `VICTORY_HW_RT_PROGRAMS`: a program it does not name lifts nothing and
/// says so; the loops stay counted.
#[test]
fn a_program_not_named_lifts_nothing_and_says_so() {
    let words = program(true, WHOLE);
    let _g = HwRt::on(true);
    let old = super::PROGRAM_LIFTS.replace(false);
    let (_, rq) = lowered(&words);
    super::PROGRAM_LIFTS.set(old);
    assert_eq!(rq.found, [1, 0]);
    assert_eq!(rq.lifted, [0, 0]);
    let why = rq.why.expect("a reason");
    assert!(why.contains("VICTORY_HW_RT_PROGRAMS"), "{why}");
}

/// How `VICTORY_HW_RT_PROGRAMS` names programs: by the start of the name,
/// or by four or more hex digits of the key the host's log gives.
#[test]
fn programs_are_named_by_their_start_or_their_key() {
    let container = b"\0\0CS_RaytraceVBuffer_RayBinning_0123abcd_Wrapped\0..";
    assert_eq!(super::program_name(container), "CS_RaytraceVBuffer_RayBinning");
    assert_eq!(super::program_name(b"nothing here"), "unnamed");
    let name = "CS_RaytraceVBuffer_RayBinning";
    assert!(super::named_in("CS_RaytraceVBuffer_", name, 0x1234_5678));
    assert!(super::named_in(" CS_Other , CS_Raytrace ", name, 0x1234_5678));
    assert!(super::named_in("1234", "x", 0x1234_5678));
    assert!(super::named_in("12345678", "x", 0x1234_5678));
    assert!(super::named_in("ABCD", "x", 0xabcd_0000));
    assert!(!super::named_in("123", "x", 0x1234_5678), "three digits are too few");
    assert!(!super::named_in("CS_ScreenProbes_", name, 0x1234_5678));
    assert!(!super::named_in("", name, 0x1234_5678));
}

#[test]
fn a_node_test_of_the_32_bit_form_alone_is_not_lifted_either() {
    let words = program(false, WHOLE);
    let _g = HwRt::on(true);
    let (_, rq) = lowered(&words);
    assert_eq!(rq.found, [0, 1]);
    assert_eq!(rq.lifted, [0, 0]);
    assert!(rq.why.is_some());
}

/// A compute program as `emit_ray_query` builds one: the handle allocated in
/// the entry block, `TraceRayInline` on the structure at [`SLOT_TLAS_BASE`],
/// a `Proceed` loop committing non-opaque triangles, the committed getters,
/// stored to the root UAV `u0`.
fn ray_query_program() -> HostShader {
    let mut s = Shader::new(false);
    s.threads = Some([32, 1, 1]);
    let entry = s.entry;
    let tlas = s.root_tlas_handle(SLOT_TLAS_BASE);
    let uav = s.root_uav_handle(0);
    let rq = s.allocate_ray_query(entry, 0);
    let zero = s.m.i32(0);
    let mask = s.m.i32(0xFF);
    let f = |s: &mut Shader, x: f32| s.m.f32(x.to_bits());
    let (ox, oy, oz) = (f(&mut s, 0.25), f(&mut s, 0.25), f(&mut s, -2.0));
    let (dx, dy, dz) = (f(&mut s, 0.0), f(&mut s, 0.0), f(&mut s, 1.0));
    let (tmin, tmax) = (f(&mut s, 0.001), f(&mut s, 100.0));
    s.ray_query_trace_inline(entry, rq, tlas, zero, mask, [ox, oy, oz], tmin, [dx, dy, dz], tmax);
    let (head, body, commit, latch, done) =
        (s.m.new_block(), s.m.new_block(), s.m.new_block(), s.m.new_block(), s.m.new_block());
    s.m.terminate(entry, Term::Br(head));
    let more = s.ray_query_proceed(head, rq);
    s.m.terminate(head, Term::CondBr(more, body, done));
    let kind = s.ray_query_state_i32(body, rq, rq_op::CANDIDATE_TYPE);
    let triangle = s.m.cmp(body, pred::EQ, kind, zero);
    s.m.terminate(body, Term::CondBr(triangle, commit, latch));
    s.ray_query_commit_non_opaque(commit, rq);
    s.m.terminate(commit, Term::Br(latch));
    s.m.terminate(latch, Term::Br(head));
    let i32t = s.t.i32;
    let void = s.t.void;
    let status = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_STATUS);
    let t = s.ray_query_state_f32(done, rq, rq_op::COMMITTED_RAY_T);
    let t = s.m.cast(done, Cast::Bitcast, t, i32t);
    let u = s.ray_query_state_vec_f32(done, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 0);
    let u = s.m.cast(done, Cast::Bitcast, u, i32t);
    let front = s.ray_query_state_i1(done, rq, rq_op::COMMITTED_TRIANGLE_FRONT_FACE);
    let front = s.m.cast(done, Cast::ZExt, front, i32t);
    let instance = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_INSTANCE_ID);
    let row = s.ray_query_state_matrix_f32(done, rq, rq_op::COMMITTED_OBJ_TO_WORLD_3X4, 0, 3);
    let row = s.m.cast(done, Cast::Bitcast, row, i32t);
    let undef = s.m.undef(i32t);
    let (mask4, align) = (s.m.i8(15), s.m.i32(4));
    let (at0, at16) = (s.m.i32(0), s.m.i32(16));
    s.op(done, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[uav, at0, undef, status, t, u, front, mask4, align]);
    s.op(done, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[uav, at16, undef, instance, row, zero, zero, mask4, align]);
    s.m.terminate(done, Term::Ret);
    HostShader {
        loop_limits: Vec::new(),
        stage: HwStage::Cs,
        dxil: s.finish(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: vec![SLOT_TLAS_BASE],
        root_uavs: vec![0],
        root_indexed_views: Vec::new(),
        ray_queries: super::RayQueries {
            tlas_srvs: vec![(SLOT_TLAS_BASE, 1, 0)],
            found: [1, 0],
            lifted: [1, 0],
            why: None,
        },
    }
}

#[test]
fn a_ray_query_program_declares_inline_ray_tracing() {
    let cs = ray_query_program();
    let c = crate::dxbc::Container::parse(&cs.dxil).expect("a container");
    let sfi0 = c.part(crate::dxbc::FourCC(*b"SFI0")).expect("SFI0");
    let features = u64::from_le_bytes(sfi0.data[..8].try_into().expect("8 bytes"));
    assert_ne!(features & 0x10_0000, 0, "SFI0 declares Raytracing_Tier_1_1");
}

#[test]
fn a_ray_query_program_validates_and_makes_a_pipeline_on_warp() {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FEATURE_D3D12_OPTIONS5, D3D12_FEATURE_DATA_D3D12_OPTIONS5, D3D12_RAYTRACING_TIER_1_1,
    };
    let mut cs = ray_query_program();
    match validator::Validator::load(validator::Validator::default_path().as_deref()) {
        Ok(mut v) => v.validate(&mut cs.dxil).expect("dxil.dll accepts the RayQuery program"),
        Err(e) => eprintln!("no dxil.dll ({e}): not validated"),
    }
    // (skipped, not failed, where WARP cannot: no WARP device, or one below
    // shader model 6.6, or one without DXR 1.1)
    let host = match super::host::Host::new(true) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no WARP device here ({e}): pipeline not made");
            return;
        }
    };
    let mut o5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: the query writes the structure of the given size.
    let tier = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut o5).cast(),
            size_of_val(&o5) as u32,
        )
    }
    .is_ok()
        && o5.RaytracingTier.0 >= D3D12_RAYTRACING_TIER_1_1.0;
    if !tier {
        eprintln!("WARP without DXR 1.1 here: pipeline not made");
        return;
    }
    host.compute_pipeline(&cs).expect("a compute pipeline with the structure as root SRV t230");
}

/// The eight ray-tracing programs of the plan, in its order (the first four
/// are the top four). `CS_ScreenProbes_TraceRays_` is matched by its start:
/// it comes in several kinds.
const NAMED: [&str; 8] = [
    "CS_RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar",
    "CS_ScreenProbes_TraceRays_",
    "CS_IrradianceCache_GatherVBuffer_WithFar",
    "CS_GatherAlphaVBuffer_WithFar",
    "CS_RaytraceShadows_Mixed",
    "CS_RTDistantShadowTrace32_Tiled",
    "CS_Primary_GatherVBuffer_WithFar",
    "CS_IrradianceCache_ShadowTrace_WithFar",
];

/// Whether `name` is the named program `named`.
fn is_named(named: &str, name: &str) -> bool {
    if named.ends_with('_') { name.starts_with(named) } else { name == named }
}

/// The program's name in its container: the run that ends `_Wrapped`,
/// without that and the 8 hexadecimal digits of a hash before it (as
/// `victory-gpu`'s `program_name`).
fn program_name(container: &[u8]) -> String {
    for run in container.split(|b| !(b.is_ascii_alphanumeric() || *b == b'_')) {
        if run.len() > 8 && run.ends_with(b"_Wrapped") {
            let text = String::from_utf8_lossy(&run[..run.len() - 8]).into_owned();
            return match text.rsplit_once('_') {
                Some((name, hash)) if hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => name.to_owned(),
                _ => text,
            };
        }
    }
    "unnamed".to_owned()
}

/// `TEST_HW_RT` on, and the host taken as ours (AMD RDNA, 64-lane waves),
/// for the scope.
struct OurHost(Option<bool>, Option<u32>, Option<u32>, Option<bool>);

impl OurHost {
    fn on() -> Self {
        Self(
            TEST_HW_RT.replace(Some(true)),
            lower::TEST_HOST_WAVE.replace(Some(64)),
            lower::TEST_RDNA.replace(Some(super::rdna_float())),
            // (the lift as a whole: structures from the heap too, unless
            // `VICTORY_HW_RT_HEAP=0` asks for the host's view as it is now)
            lower::TEST_HEAP_TLAS.replace(Some(!std::env::var_os("VICTORY_HW_RT_HEAP").is_some_and(|v| v == "0"))),
        )
    }
}

impl Drop for OurHost {
    fn drop(&mut self) {
        TEST_HW_RT.set(self.0);
        lower::TEST_HOST_WAVE.set(self.1);
        lower::TEST_RDNA.set(self.2);
        lower::TEST_HEAP_TLAS.set(self.3);
    }
}

/// `cargo test -p victory-shader --features host rayquery_tests -- --ignored --nocapture`
/// with `VICTORY_KNOWN_SHADERS` the path of a local `known-shaders.bin`
/// (`%LOCALAPPDATA%\revictory\cache\pipelines\known-shaders.bin`). The host
/// is taken as ours: AMD RDNA, 64-lane waves. Each program gets its name and
/// short hash (the first 16 hex digits of its blake3, as the logs name it).
/// `VICTORY_HW_RT_WHY=1` adds a line for every loop left in software
/// (`HWRT-SKIP`) under the program's name. With `VICTORY_HW_RT_DUMP` a
/// folder, each lifted program that validates is written there
/// (`<name>_<hash>.dxil`, for `dxc -dumpbin`).
#[test]
#[ignore = "reads a local shader cache of the title (VICTORY_KNOWN_SHADERS)"]
fn the_local_shader_cache_lifts_its_ray_queries() {
    let Some(path) = std::env::var_os("VICTORY_KNOWN_SHADERS") else {
        eprintln!("VICTORY_KNOWN_SHADERS not set: skipped");
        return;
    };
    let dump = std::env::var_os("VICTORY_HW_RT_DUMP").map(std::path::PathBuf::from);
    if let Some(dir) = &dump {
        std::fs::create_dir_all(dir).expect("the dump folder");
    }
    let bytes = std::fs::read(&path).expect("the shader cache");
    let _g = OurHost::on();
    let mut v = validator::Validator::load(validator::Validator::default_path().as_deref()).ok();
    if v.is_none() {
        eprintln!("no dxil.dll: lifted programs not validated");
    }
    let (mut programs, mut whole, mut partly, mut none, mut failed, mut invalid) = (0, 0, 0, 0, 0, 0);
    let (mut found, mut lifted) = ([0u32; 2], [0u32; 2]);
    let mut reasons: std::collections::BTreeMap<String, u32> = Default::default();
    // (the named programs met: the place in `NAMED`, the program's line)
    let mut named: Vec<(usize, String)> = Vec::new();
    let mut pos = 0;
    while pos + 37 <= bytes.len() {
        let hash = &bytes[pos + 1..pos + 9];
        let len = u32::from_le_bytes(bytes[pos + 33..pos + 37].try_into().expect("4")) as usize;
        pos += 37;
        let Some(container) = bytes.get(pos..pos + len) else { break };
        pos += len;
        let name = program_name(container);
        let short: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        let which = NAMED.iter().position(|n| is_named(n, &name));
        let Ok(c) = crate::dxbc::Container::parse(container) else { continue };
        let Some(part) = c.part(crate::dxbc::FourCC::DXIL).or(c.part(crate::dxbc::FourCC::ACCC)) else {
            continue;
        };
        let Ok(natives) = crate::native_programs(part.data) else { continue };
        let walks = natives.iter().filter(|n| n.stage == HwStage::Cs).any(|n| {
            crate::gfx10::decode(&n.code).is_ok_and(|insts| {
                insts.iter().any(|i| i.name().is_some_and(|n| n.starts_with("image_bvh")))
            })
        });
        if !walks {
            if let Some(k) = which {
                named.push((k, format!("{name} {short}: no node test")));
            }
            continue;
        }
        programs += 1;
        eprintln!("{name} {short}");
        let line = match super::translate(container) {
            Ok(mut hs) => {
                let rq = &hs.ray_queries;
                for k in 0..2 {
                    found[k] += u32::from(rq.found[k]);
                    lifted[k] += u32::from(rq.lifted[k]);
                }
                if let Some(why) = &rq.why {
                    *reasons.entry(why.clone()).or_default() += 1;
                }
                let (n, m) = (rq.lifted(), rq.found());
                match (n, m) {
                    (0, _) => none += 1,
                    (n, m) if n == m => whole += 1,
                    _ => partly += 1,
                }
                let mut line = format!(
                    "{name} {short}: lifted {n} of {m} (bvh64 {}/{}, bvh32 {}/{})",
                    rq.lifted[0], rq.found[0], rq.lifted[1], rq.found[1]
                );
                if let Some(why) = &rq.why {
                    line += &format!("; first left: {why}");
                }
                if n > 0 {
                    match v.as_mut().map(|v| v.validate(&mut hs.dxil)) {
                        Some(Err(e)) => {
                            invalid += 1;
                            line += &format!("; DOES NOT VALIDATE: {e}");
                        }
                        Some(Ok(())) => {
                            if let Some(dir) = &dump {
                                std::fs::write(dir.join(format!("{name}_{short}.dxil")), &hs.dxil).expect("the dump");
                            }
                        }
                        None => {}
                    }
                }
                line
            }
            Err(e) => {
                failed += 1;
                format!("{name} {short}: not translated: {e}")
            }
        };
        eprintln!("  {line}");
        if let Some(k) = which {
            named.push((k, line));
        }
    }
    eprintln!();
    eprintln!(
        "ray-tracing programs {programs}: all lifted {whole}, partly {partly}, none {none}, not translated {failed}, lifted not validating {invalid}"
    );
    eprintln!("loops lifted: bvh64 {} of {}, bvh32 {} of {}", lifted[0], found[0], lifted[1], found[1]);
    eprintln!("why the first loop left was (programs):");
    for (why, n) in &reasons {
        eprintln!("  {n:5} {why}");
    }
    eprintln!();
    eprintln!("the eight named programs:");
    named.sort_by_key(|&(k, _)| k);
    for (k, want) in NAMED.iter().enumerate() {
        let mut met = false;
        for (_, l) in named.iter().filter(|(j, _)| *j == k) {
            met = true;
            eprintln!("  {l}");
        }
        if !met {
            eprintln!("  {want}: not in the cache");
        }
    }
    assert_eq!(invalid, 0, "every lifted program validates");
}

/// The ray-query opcodes the lifted form emits are DXIL's own: each pair as
/// `dxc` 10.0.26100 (Windows SDK) wrote them for an HLSL shader calling every
/// `RayQuery` method (`dxc -T cs_6_5`, the `; RayQuery_<name>` comments). The
/// validator does not catch a swap of two ops of the same shape (the four
/// transform matrices were swapped before).
#[test]
fn the_ray_query_opcodes_are_dxils() {
    use super::shader::rq_op::*;
    let ops = [
        (ALLOCATE, 178),
        (TRACE_INLINE, 179),
        (PROCEED, 180),
        (ABORT, 181),
        (COMMIT_NON_OPAQUE_TRIANGLE, 182),
        (COMMITTED_STATUS, 184),
        (CANDIDATE_TYPE, 185),
        (CANDIDATE_OBJ_TO_WORLD_3X4, 186),
        (CANDIDATE_WORLD_TO_OBJ_3X4, 187),
        (COMMITTED_OBJ_TO_WORLD_3X4, 188),
        (COMMITTED_WORLD_TO_OBJ_3X4, 189),
        (CANDIDATE_TRIANGLE_FRONT_FACE, 191),
        (COMMITTED_TRIANGLE_FRONT_FACE, 192),
        (CANDIDATE_TRIANGLE_BARYCENTRICS, 193),
        (COMMITTED_TRIANGLE_BARYCENTRICS, 194),
        (RAY_FLAGS, 195),
        (WORLD_RAY_ORIGIN, 196),
        (WORLD_RAY_DIR, 197),
        (RAY_T_MIN, 198),
        (CANDIDATE_TRIANGLE_RAY_T, 199),
        (COMMITTED_RAY_T, 200),
        (CANDIDATE_INSTANCE_INDEX, 201),
        (CANDIDATE_INSTANCE_ID, 202),
        (CANDIDATE_GEOMETRY_INDEX, 203),
        (CANDIDATE_PRIMITIVE_INDEX, 204),
        (CANDIDATE_OBJECT_RAY_ORIGIN, 205),
        (CANDIDATE_OBJECT_RAY_DIR, 206),
        (COMMITTED_INSTANCE_INDEX, 207),
        (COMMITTED_INSTANCE_ID, 208),
        (COMMITTED_GEOMETRY_INDEX, 209),
        (COMMITTED_PRIMITIVE_INDEX, 210),
        (COMMITTED_OBJECT_RAY_ORIGIN, 211),
        (COMMITTED_OBJECT_RAY_DIR, 212),
        (CANDIDATE_INSTANCE_CONTRIBUTION, 214),
        (COMMITTED_INSTANCE_CONTRIBUTION, 215),
    ];
    for (i, (ours, dxil)) in ops.into_iter().enumerate() {
        assert_eq!(ours, dxil, "entry {i}");
    }
}
