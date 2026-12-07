#![cfg(test)]

//! Our own hooks of the ray query lift in `lower.rs` (ReVIctory only, not in
//! mandy), tested with a plan made by hand, so they do not wait for a
//! traversal loop the analysis accepts:
//!
//! - a lifted loop header gets no iteration counter: no iteration limit, and
//!   no counter of the lanes a limit cuts (`SLOT_LOOP_CUTS`);
//! - a load the lift replaced (a constant, or a `RayQuery` getter) is never
//!   taken into a cluster of global loads (`try_global_load_cluster`).

use std::collections::{HashMap, HashSet};

use super::rayquery::{AttrKind, AttrLoad, AttrSource, InstanceMask, LiveOutKind, Plan, Query, TMin, TlasSource};
use super::{Lower, Lowered, Parts};
use crate::emit::intersect_tests::{looped, native, program, WHOLE};
use crate::emit::{SLOT_LOOP_CUTS, SLOT_TLAS_BASE, validator};
use crate::ir::Reg;
use crate::native::NativeProgram;
use crate::{io, ir, resource, structure};

/// Everything `Parts` borrows, kept together.
struct Built {
    native: NativeProgram,
    p: ir::Program,
    st: structure::Structured,
    io: io::Io,
    res: resource::Resources,
}

fn built(words: &[u32]) -> Built {
    let native = native(words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resources");
    let io = io::raise(&p, &native).expect("io::raise");
    Built { native, p, st, io, res }
}

fn parts(b: &Built) -> Parts<'_> {
    Parts {
        native: &b.native,
        p: &b.p,
        st: &b.st,
        io: &b.io,
        res: &b.res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    }
}

/// Lowers with `plan` (no retries: these programs need none).
fn lower_with(b: &Built, plan: Plan) -> Lowered {
    let bad = HashMap::new();
    let parts = parts(b);
    match Lower::new(&parts, &bad, plan).run(false) {
        Ok(l) => l,
        Err(super::Stop::Fail(e)) => panic!("lowering failed: {e}"),
        Err(super::Stop::Retry(_, why)) => panic!("lowering asked to retry: {why}"),
    }
}

/// The site of the first instruction named `name`.
fn site_of(p: &ir::Program, name: &str) -> (usize, usize) {
    for (b, block) in p.blocks.iter().enumerate() {
        if let Some(i) = block.insts.iter().position(|i| i.name() == name) {
            return (b, i);
        }
    }
    panic!("no {name}")
}

/// A plan that lifts the loop around the node test of `looped(true, true)`
/// (a loop of one block): the ray from the test's operands, the four result
/// dwords dead after it. Made by hand: the analysis does not take this loop
/// (it walks no structure).
fn hand_plan(p: &ir::Program) -> Plan {
    let (h, i) = site_of(p, "image_bvh_intersect_ray");
    let test = &p.blocks[h].insts[i];
    let entry_preds: Vec<usize> = p.blocks[h].preds.iter().copied().filter(|&q| q != h).collect();
    assert_eq!(entry_preds.len(), 1, "one way into the loop");
    let exit = (0..p.blocks.len())
        .find(|&e| e != h && p.blocks[e].preds.contains(&h))
        .expect("the loop's exit");
    let read = |r: u8| test.read(Reg::V(r)).expect("a node test operand");
    let live_outs = test
        .writes
        .iter()
        .filter(|(r, _)| matches!(r, Reg::V(13..=16)))
        .map(|&(_, w)| (w, LiveOutKind::DeadZero, None))
        .collect();
    let query = Query {
        header: h,
        latch: h,
        exit,
        loop_blocks: HashSet::from([h]),
        entry_preds,
        tlas: TlasSource::RootTable { tlas_slot: SLOT_TLAS_BASE },
        // 32-bit form: v1 node pointer, v3 extent, v4-v6 origin, v7-v9 direction
        origin_vals: [read(4), read(5), read(6)],
        dir_vals: [read(7), read(8), read(9)],
        tmax_val: read(3),
        active_mask: None,
        tmin: TMin::Zero,
        instance_mask: InstanceMask::Const(0xFF),
        const_ray_flags: 0,
        dyn_ray_flags: None,
        callback: None,
        accumulators: Vec::new(),
        live_outs,
    };
    Plan {
        query_list: vec![query],
        by_header: HashMap::from([(h, 0)]),
        tlas_bindings: vec![(SLOT_TLAS_BASE, 1, 0)],
        found: [0, 1],
        lifted: [0, 1],
        ..Default::default()
    }
}

/// `f` with the lanes a loop limit cuts counted (`TEST_COUNT_CUTS`: in
/// programs that run the node test; `TEST_COUNT_LOOP_CUTS`: in every compute
/// program).
fn counting<T>(every: bool, f: impl FnOnce() -> T) -> T {
    let cell = if every { &super::TEST_COUNT_LOOP_CUTS } else { &super::TEST_COUNT_CUTS };
    let old = cell.replace(true);
    let out = f();
    cell.set(old);
    out
}

/// Without a plan the loop around the node test has the traversal limit and,
/// counted, the cut counter; lifted (a hand-made plan), its header has no
/// loop limit at all, and the cut counter only counted: the one of the
/// `Proceed` bound (`VICTORY_HW_RT_PROCEED_LIMIT`). The structure is a root
/// SRV at `SLOT_TLAS_BASE`, and the program validates.
#[test]
fn a_lifted_header_has_no_iteration_limit_and_no_loop_cut_counter() {
    let b = built(&looped(true, true));
    let walk = lower_with(&b, Plan::default());
    assert_eq!(walk.loop_limits, [crate::emit::traversal_loop_limit()], "the walk keeps its limit");
    for every in [false, true] {
        let counted = counting(every, || lower_with(&b, Plan::default()));
        assert!(counted.root_uavs.contains(&SLOT_LOOP_CUTS), "every={every}: the walk counts its cuts");
    }

    let lifted = lower_with(&b, hand_plan(&b.p));
    assert!(lifted.loop_limits.is_empty(), "no limit on a lifted header: {:?}", lifted.loop_limits);
    assert!(!lifted.root_uavs.contains(&SLOT_LOOP_CUTS));
    assert!(lifted.root_srvs.contains(&SLOT_TLAS_BASE), "{:?}", lifted.root_srvs);
    assert_eq!(lifted.tlas_srvs, [(SLOT_TLAS_BASE, 1, 0)]);
    for every in [false, true] {
        let counted = counting(every, || lower_with(&b, hand_plan(&b.p)));
        assert!(counted.loop_limits.is_empty(), "every={every}");
        // (Hardware ray tracing: lanes the `Proceed` bound stops are counted.)
        assert!(counted.root_uavs.contains(&SLOT_LOOP_CUTS), "every={every}: the Proceed bound's cut counter");
        let mut dxil = counted.dxil;
        if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
            v.validate(&mut dxil).expect("dxil.dll accepts the lifted program with its cuts counted");
        }
    }
    let mut dxil = lifted.dxil;
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        v.validate(&mut dxil).expect("dxil.dll accepts the lifted program");
    }
}

/// `program`'s thread record read, then two global loads by address from
/// `v[1:2]` at bytes 0 and 4 (title memory, `MEMORY`) into v13 and v14, and
/// v13-v16 stored. Without the lift the two make a cluster.
fn two_global_loads() -> Vec<u32> {
    const TEST: u32 = 0xF19C_9F07;
    let words = program(true, WHOLE);
    let at = words.iter().position(|&w| w == TEST).expect("the node test");
    // (before the node test: the record's loads, the result registers set,
    // the descriptor; the lane mask set: `s_mov_b32 s20, exec_lo` and
    // `v_cmpx_ne_u32`, left out so both loads run in every lane)
    let mut out = words[..at - 2].to_vec();
    out.extend([
        0xDC30_8000,
        0x0D7D_0001, // global_load_dword v13, v[1:2], off
        0xDC30_8004,
        0x0E7D_0001, // global_load_dword v14, v[1:2], off offset:4
    ]);
    // (after the node test: `s_mov_b32 exec_lo, s20` left out too)
    out.extend(&words[at + 6..]);
    out
}

/// A global load a lifted query replaced, by a constant (`dead_sites`) or by
/// a `RayQuery` getter (`attr_loads`), is no cluster's: `global_load_info`
/// says no for it, so `try_global_load_cluster` neither starts a cluster
/// there nor takes it into one, and `inst` lowers it as the lift says.
#[test]
fn a_load_the_lift_replaced_is_not_taken_into_a_cluster() {
    let b = built(&two_global_loads());
    let (lb, first) = site_of(&b.p, "global_load_dword");
    let second = first + 1;
    assert_eq!(b.p.blocks[lb].insts[second].name(), "global_load_dword");
    let bad = HashMap::new();
    let parts = parts(&b);
    let plain = Lower::new(&parts, &bad, Plan::default());
    assert!(plain.global_load_info(lb, first).is_some(), "the first load is by address");
    assert!(plain.global_load_info(lb, second).is_some(), "so is the second");

    let dead = || Plan {
        dead_sites: HashMap::from([((lb, first), 7)]),
        ..Default::default()
    };
    let l = Lower::new(&parts, &bad, dead());
    assert!(l.global_load_info(lb, first).is_none(), "a dead site starts no cluster");
    assert!(l.global_load_info(lb, second).is_some());

    let getter = || Plan {
        attr_loads: HashMap::from([(
            (lb, second),
            AttrLoad {
                source: AttrSource::Single(0),
                candidate: false,
                kind: AttrKind::ConstU32(5),
            },
        )]),
        ..Default::default()
    };
    let l = Lower::new(&parts, &bad, getter());
    assert!(l.global_load_info(lb, first).is_some());
    assert!(l.global_load_info(lb, second).is_none(), "a replaced load joins no cluster");

    // Lowered whole: each form lowers, and not as the plain one does.
    let plain = lower_with(&b, Plan::default()).dxil;
    for (what, plan) in [("dead site", dead()), ("getter", getter())] {
        let l = lower_with(&b, plan);
        assert_ne!(l.dxil, plain, "{what}: the replaced load is lowered as the lift says");
        let mut dxil = l.dxil;
        if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
            v.validate(&mut dxil).unwrap_or_else(|e| panic!("{what}: {e}"));
        }
    }
}
