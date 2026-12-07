# Larp adaptation: implementation and Windows handoff

Status snapshot: 7 December 2026. Research and scope are in
[larp-review-2026-12-07.md](larp-review-2026-12-07.md).

Implemented on macOS by GPT-6.2 Astra Medium, with independent Gemini 4 Neon High
static reviews. **No candidate was compiled, tested, warmed, or run on Windows.**
No performance or memory improvement has been measured. All feature PRs remain
draft. No feature was merged into `rt-30fps` by this work programme.

Common base: `18a13b19de603067c474c2812feb60de07df0afe`.
The upstream fetch/push remote is `https://github.com/saka-at/vicity.git`.
Feature heads are published on `sak0a/vicity` because the authenticated account
reports no upstream push permission. Main PRs target upstream `rt-30fps`; the two
dependent PRs target their parent feature branches on the fork.

## Candidate commits and review state

"No blocking static findings" below does not mean compilation or runtime approval.
Reviews apply only to the listed exact snapshots.

| Candidate | Exact head | State |
|---|---|---|
| [#2 FP16 RNE](https://github.com/saka-at/vicity/pull/2) | `3c26ff43378e97b152641705c6cda3ab0ba72f37` | Default-off. Gemini found no proven code/spec defects at the preceding `175b095` snapshot after retracting its original precision objection. Latest numeric/routing test additions and documentation still need Gemini review. |
| [#3 recording/COM cleanup](https://github.com/saka-at/vicity/pull/3) | `7c49b88ed226fd2481bb4059abf6923213bfb0f1` | No actionable static findings. Descriptor FrameSet filtering was skipped: Vicity has no corresponding scan. |
| [#4 first-person toggle](https://github.com/saka-at/vicity/pull/4) | `9c99d18ae0839271fe0f4420ced1816640801259` | Targeted review fixes verified. Object-lifetime/aliasing/null-transition assumptions and native-camera yield behaviour require gameplay checks. |
| [#5 translator A/B](https://github.com/saka-at/vicity/pull/5) | `9639c21c7a695d177b5bab2bb05b29a0e79fa611` | Four substantive findings resolved. Reviewer raised a loader-path concern without demonstrating a failure; retain as a Windows validation item, not an established defect. |
| [#6 translation LRU](https://github.com/saka-at/vicity/pull/6) | `80b75f43d50197365ccbaecda4e6b375186840bd` | All four findings resolved; no new blocking static findings. Opt-in; active leases can exceed the retention budget. |
| [#7 catalog mapping](https://github.com/saka-at/vicity/pull/7) | `313ca75ccf5957b034ef7fe379f167fd75e9f059` | Repair/retry fixes pushed; Gemini re-review stopped by quota. Default-off. Cross-process final-flush loss and lack of a two-file transaction remain disclosed limitations. |
| [#8 translator identity](https://github.com/saka-at/vicity/pull/8) | `a116788b7010a24ea092c2c8e838bbd8b5e31e5b` | Scope/invalidation fixes pushed; Gemini re-review stopped by quota. Effective output-affecting settings corrected; key migration required. |
| [#9 action reference](https://github.com/saka-at/vicity/pull/9) | `d897ff3280b6e44b2df0fb737e9799669c567971` | No blocking static findings. Four-action on-foot reference only, not contextual title-prompt replacement. Minor idle-pad/hot-plug/remapper label cases remain. Default-off. |
| [#10 Sony touchpad](https://github.com/saka-at/vicity/pull/10) | `59f00f6a0f39f436d9ef9722d6a1df08454aaf29` | Suppression/transition/protocol fixes pushed; Gemini re-review stopped by quota. Default-off; native Sony HID in GameInput slot 0, outdoor map only. |
| [#11 diagnostic bundle](https://github.com/saka-at/vicity/pull/11) | `1b3f5f6a3d039dccd74f4c96a42c1a0be8a7e717` | Collector findings resolved; final test-only correction has no must-fix static findings. Local ZIP only; partial masking, strict UTF-8 and possible mixed log sessions disclosed. |
| [Fork #1 FOV extension](https://github.com/sak0a/vicity/pull/1) | `4000bd7c7ece9c8905ccbe3e6372367598246179` | **Deferred, do not merge.** Based on toggle `9c99d18`. Runtime detour withdrawn: all choices leave native FOV unchanged. Retained inert controls are scaffolding, not an implemented feature. |
| [Fork #2 mouse icons](https://github.com/sak0a/vicity/pull/2) | `6801d5d3f57889a26624d64b8aeec02eb764d957` | Based on action reference `d897ff32`. No blocking static findings; renderer/docs-only dependent diff. Default-off. |

## Outstanding review work

The Gemini provider reported quota exhaustion during the final re-reviews of
catalog/identity and touchpad changes. Those tasks returned quota messages, not
reviews. Do not treat their terminal/completed task status as a passing review.
No alternative review model was substituted and no retry schedule was created.

Resume Gemini review for #7, #8 and #10 at the exact heads above. Also review the
FP16 test/documentation delta `175b095db63b0990c54e93998295b5c40a9cbd98` to
`3c26ff43378e97b152641705c6cda3ab0ba72f37`. Recheck remote heads first.

The FP16 review initially demanded extra precision metadata on ordinary fadd/fsub.
That finding was retracted after primary-source verification: DXIL represents
precise ordinary floating binary operators by absent fast-math flags. Do not
reintroduce a shader-wide refactoring prohibition merely to satisfy the retracted
finding. Actual driver compliance and numeric output still require execution.

## Windows validation order

The coordinating Windows thread owns compilation and the shared GPU rig. Build
each candidate from its exact commit in a separate checkout/output directory;
fetching or testing a candidate does not require merging it into the development
branch. Do not substitute Git `main` for the active `rt-30fps` baseline.

1. Finish pending static re-reviews. Read each PR's final body and source comments
   for candidate-specific commands and known limitations.
2. Compile default and diagnostics configurations, run relevant focused tests,
   repository policy checks and required Windows CI checks. None has run here.
3. Use #5's tooling only after its own process tests and a real validated A/A pass
   work. Use the same validator DLL for both sides; exercise canonical Windows DLL
   paths and record the actual build, input and validator identities.
4. For #2, validate numeric/routing tests, selected hot shaders, then the corpus
   and gameplay pictures. Keep MODE-controlled and packed RTZ routing intact.
5. Test #3 on clipped resolves, indirect clamps, joined barriers, resets and the
   send stage. Measure recording cost and frame-time tails against baseline.
6. For #6, compare default permanent behaviour and budgeted retention; validate
   lease lifetimes, diagnostics, eviction accounting and longer-session memory.
7. Test #7's reader/final-flush overlap and torn-tail recovery. Test #8's effective
   settings equivalence, version/source modes, explicit refresh, blocked writes,
   warm state and quarantine fingerprints. Never delete established caches merely
   to hide a compatibility problem.
8. For #4, check supported/unsupported hook availability, legacy F2 bindings,
   preset isolation, rapid setting saves, cutscenes, seat changes and restoration.
   First-person may yield to native camera changes until toggled again. FOV is
   deferred and must not be reported as a working setting.
9. For #9 and icons, inspect HUD-off style/size/scale transitions, input capture,
   refocus, reconnect, remappers and all Mouse1–Mouse5 icons with frame generation.
10. For #10, exercise DualSense, Edge and DS4 USB/Bluetooth, basic/short reports,
    pinch liftoff, focus/capture, replay completion, recording suppression,
    reconnects, native click-to-map, trigger effects and USB haptics.
11. Run the synthetic PowerShell support-bundle tests and separately inspect an
    actual local ZIP and CMD exit behaviour. Do not upload logs automatically.

Use the existing [gate](gate.md), [replay](replay.md) and
[input recording](input-scripts.md) protocols. Keep settings, frame cap, camera,
warm state and diagnostic overhead matched. Record repeated/interleaved frame-time
results, frames over 50 ms, CPU cost, GPU busy, committed memory and VRAM.

Keep game-derived logs, captures, shader output and screenshots outside the
repository per [asset-policy.md](asset-policy.md). Integrate only independently
validated commits; experimental defaults remain off. Address cross-feature merge
conflicts as integration work and recheck affected settings/input/render paths.
