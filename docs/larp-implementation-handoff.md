# Larp adaptation: implementation and Windows handoff

Status snapshot: 7 December 2026. Research and scope are in
[larp-review-2026-12-07.md](larp-review-2026-12-07.md).

Implemented on macOS by GPT-6.2 Astra Medium, with independent Gemini 4 Neon High
static reviews and, after the user requested the switch, independent Astra 6.2
Medium reviews for the remaining work. **No candidate was compiled, tested, warmed, or run on Windows.**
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
| [#2 FP16 RNE](https://github.com/saka-at/vicity/pull/2) | `3c26ff43378e97b152641705c6cda3ab0ba72f37` | Astra reviewed the final numeric/routing test additions and production path: no blocking static findings. Default-off; driver numeric output and pictures await Windows. |
| [#3 recording/COM cleanup](https://github.com/saka-at/vicity/pull/3) | `7c49b88ed226fd2481bb4059abf6923213bfb0f1` | No actionable static findings. Descriptor FrameSet filtering was skipped: Vicity has no corresponding scan. |
| [#4 first-person toggle](https://github.com/saka-at/vicity/pull/4) | `9c99d18ae0839271fe0f4420ced1816640801259` | Targeted review fixes verified. Object-lifetime/aliasing/null-transition assumptions and native-camera yield behaviour require gameplay checks. |
| [#5 translator A/B](https://github.com/saka-at/vicity/pull/5) | `9639c21c7a695d177b5bab2bb05b29a0e79fa611` | Four substantive findings resolved. Reviewer raised a loader-path concern without demonstrating a failure; retain as a Windows validation item, not an established defect. |
| [#6 translation LRU](https://github.com/saka-at/vicity/pull/6) | `80b75f43d50197365ccbaecda4e6b375186840bd` | All four findings resolved; no new blocking static findings. Opt-in; active leases can exceed the retention budget. |
| [#7 catalog mapping](https://github.com/saka-at/vicity/pull/7) | `33f3f9604feadd367b2b161fc8dfd37925dd7d0e` | Astra verified recorder-ownership and recovery-deduplication fixes; no new blocker for cooperating recorders. Default-off. Older/external writers can bypass ownership; two-file transactions and exit-pending loss remain limitations. |
| [#8 translator identity](https://github.com/saka-at/vicity/pull/8) | `eedef86acaae1e833892752a87096026e39129da` | Astra verified offline publication counts, pre-scan stamp invalidation and atomic success publication; no new blocking findings. Effective-settings migration required. Inherited ineffective wave32 settings on wave64 can still over-invalidate fingerprints. |
| [#9 action reference](https://github.com/saka-at/vicity/pull/9) | `d897ff3280b6e44b2df0fb737e9799669c567971` | No blocking static findings. Four-action on-foot reference only, not contextual title-prompt replacement. Minor idle-pad/hot-plug/remapper label cases remain. Default-off. |
| [#10 Sony touchpad](https://github.com/saka-at/vicity/pull/10) | `fdc9174846b49b82141992372a0f9686326239c1` | Astra verified pair-replacement lockout and lift-during-capture fixes; no new blocking static issue. Default-off; native Sony HID in GameInput slot 0, outdoor map only. |
| [#11 diagnostic bundle](https://github.com/saka-at/vicity/pull/11) | `1b3f5f6a3d039dccd74f4c96a42c1a0be8a7e717` | Collector findings resolved; final test-only correction has no must-fix static findings. Local ZIP only; partial masking, strict UTF-8 and possible mixed log sessions disclosed. |
| [Fork #1 FOV extension](https://github.com/sak0a/vicity/pull/1) | `4000bd7c7ece9c8905ccbe3e6372367598246179` | **Deferred, do not merge.** Based on toggle `9c99d18`. Runtime detour withdrawn: all choices leave native FOV unchanged. Retained inert controls are scaffolding, not an implemented feature. |
| [Fork #2 mouse icons](https://github.com/sak0a/vicity/pull/2) | `6801d5d3f57889a26624d64b8aeec02eb764d957` | Based on action reference `d897ff32`. No blocking static findings; renderer/docs-only dependent diff. Default-off. |

## Review completion and remaining validation

Gemini exhausted its quota during the remaining reviews. Those quota-only task
results were not counted as reviews. The user then explicitly authorized Astra
6.2 Medium for the remaining work. Independent Astra reviewers completed #2, #7,
#8 and #10 and verified the follow-up fixes at the exact heads above. No requested
static re-review remains pending for those snapshots.

All implemented candidates now have independent static reviews with no confirmed
blocking findings left open. This does not certify compilation, platform API
behaviour, GPU correctness, performance or cross-feature integration. Minor and
inherited limitations remain recorded above and in the PR bodies. Runtime FOV
remains deferred and is not an implemented candidate.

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

1. Verify the selected PR heads still match this table. New changes need review.
   Read each PR's final body and source comments for candidate-specific commands
   and known limitations.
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


## Larp AMD and Jaxe follow-up batch

Reviewed the [Larp AMD release](https://github.com/iceboerg00/larp-amd/releases/tag/v2026.12.06-amd-4.5.1),
its open PRs, and [Jaxe's release](https://git.gtahub.st/MrEikka/jaxe/releases/tag/v2026.12.07.1)
at source commit `a89edfb947d093e6ebf7dc9b0924e2fd537136f1`.
The following independent drafts target the same `rt-30fps` baseline above.
Astra 6.2 Medium independently reviewed all nine exact heads; confirmed blocking
findings in #14, #18 and #23 were fixed and independently re-reviewed.
There are no remaining confirmed blocking static findings at these heads.
**No compilation, test execution, Windows/game/GPU validation or performance
measurement was performed. No candidate has been merged.**

| Draft | Change | Final statically reviewed head |
|---|---|---|
| [#13](https://github.com/saka-at/vicity/pull/13) | VOP3 CMPX destination decoding | `3a4032a8b9f06cabb9bf8239eec610beca51a5c9` |
| [#14](https://github.com/saka-at/vicity/pull/14) | Operandless PIPEFLUSH/CLREXCP boundaries; preserve extended NOPs | `954bcc6b0b55bd885865207d90f13b51ae60d16e` |
| [#15](https://github.com/saka-at/vicity/pull/15) | Accumulate descriptor leaves in one traversal vector | `c982e3476540d5470f7e3c09cd5a367997d19d5f` |
| [#16](https://github.com/saka-at/vicity/pull/16) | Parse and preserve controls-file UTF-8 BOM | `bf1b720e946b0a27f27a1280f784e6fc3cd2fb3c` |
| [#17](https://github.com/saka-at/vicity/pull/17) | Refuse controls edits after a failed existing-file read | `44173a0d31541dac5a1c625d03a26a154ba73a91` |
| [#18](https://github.com/saka-at/vicity/pull/18) | Keep valid saved game selection, resolve relative paths absolutely | `33402e902cde587ac02b7d0db9596c69754e0c2d` |
| [#19](https://github.com/saka-at/vicity/pull/19) | Compact submission write ranges in place | `7a3917cae85038a7c3d2caffb8fd1080dd49e5c6` |
| [#20](https://github.com/saka-at/vicity/pull/20) | Skip proven contiguous columns in tile/detile planning | `b1432d55b141e66f77b0dc09073cc187930704e3` |
| [#23](https://github.com/saka-at/vicity/pull/23) | Reject empty/truncated pipeline streams before reading headers/payloads | `f9010a4d07325a89ad953e1050a7c53e22e557c2` |

Detailed source evidence, skipped candidates and focused Windows commands are in
[AMD findings #21](https://github.com/saka-at/vicity/pull/21),
[UX findings #22](https://github.com/saka-at/vicity/pull/22), and
[Jaxe findings #24](https://github.com/saka-at/vicity/pull/24).
Those research documents describe the initial candidates; the final heads and
scope above supersede earlier descriptions of #14 and #18. #24 was updated after
the pipeline-header fix.

Windows validation should prioritize decoder boundary tests and corpus comparisons,
BOM/sharing-denied controls edits, saved paths across startup directories, range
union equivalence, tile/detile output equivalence across formats and mip layouts,
and valid/invalid pipeline creation under default and diagnostics builds.
Measure CPU and frame-time changes only after correctness checks pass.

Combining #13 (standalone epoch 14) and #14 (standalone epoch 16) requires a fresh
translator epoch of at least 17, above any intervening integrated candidate.
A title-authored one-word NOP with hash bits resembling an extension remains an
inherited ambiguity; #14 preserves the base NOP rule instead of inventing a
discriminator. #13 corrects destination metadata; downstream IR already selected
EXEC by mnemonic, so a rendering or DXIL change is not established.

The 16 GB alias-sharing release claim did not match the pinned Jaxe source,
which still gates automatic sharing on a budget below 10 GiB. Age-based view
eviction and range-indexed buffer updates were deferred pending proof that
Vicity's descriptor lifetimes and periodic release/copy discovery remain sound.
RX 9070 XT shader crash workarounds also remain investigations rather than
blind ports of another fork's descriptor assumptions. Existing Vicity features
and earlier drafts cover several advertised upscaler, controller and overlay
features; these nine additions avoid duplicating them.


## Jaxe December 7 second release follow-up

Reviewed the [.2 release](https://git.gtahub.st/MrEikka/jaxe/releases/tag/v2026.12.07.2)
at `f5227c30b5fe9ecd855eb2a30ae99cbbe3da23aa` against its sole parent,
`.1` at `a89edfb947d093e6ebf7dc9b0924e2fd537136f1`.
Two independent implementation drafts target the same baseline above. Astra 6.2
Medium reviewed both, fixes addressed all confirmed findings, and independent
final re-reviews found no new static blocker at the exact heads below.

| Draft | Change | Final statically reviewed head |
|---|---|---|
| [#25](https://github.com/saka-at/vicity/pull/25) | Optional offline gate-report p5 FPS floor; input-log preservation | `c94599e6e529b3179e40ac38cc302ed5459f22fe` |
| [#26](https://github.com/saka-at/vicity/pull/26) | Retire nulled dynamic-slot resource references, identity-check cleanup, safe diagnostic snapshots | `54b5939ca846d223d1ca00b6f3bc6f4aae5092d6` |

Detailed findings and Windows commands are in
[launcher findings #27](https://github.com/saka-at/vicity/pull/27) at
`e133982c7071016a568ef656e16cf4f06ba25037` and
[runtime findings #28](https://github.com/saka-at/vicity/pull/28) at
`9d3a7735af935079dadc7a10494f963248c4e1ec`.

For #25, sampled FPS averages roughly one second and is logged about every five
seconds, rounded to one decimal. Sampled p5 can miss slowdowns between logged
intervals and is not a frame-level 1% low. The optional floor does not tune
settings or launch a benchmark. Argument parsing now precedes logger startup;
gate-report skips runtime logging so a logging destination equal to its input
cannot truncate that input. Windows validation must include valid and invalid
floors with identical input/logging paths, malformed and nonfinite measured
samples, warm-up exclusion, output thresholds and process exits. Other commands,
the no-argument launcher and the audio-recorder child need startup smoke checks.

For #26, both cleanup batches check heap address and generation under the registry
lock. A recreated heap cannot inherit an old cleanup lease. Diagnostic sampling
formats an atomic address snapshot without acquiring or dereferencing a sampled
COM resource pointer. Windows validation must reach the device/twin assertions,
exercise ordinary and zero-lag retirement with drained submissions, force bulk
null-block failure, and check deferred cleanup with the D3D12 debug layer.
Physical residency, render-resize memory savings and performance are unmeasured.

The launch-time streaming-budget estimate was deferred because it does not prove
safe headroom on Vicity's selected adapter. The busy-place allocator option is
already present. Phone-photo barriers await a source-subresource trace. Existing
HUD cycling and prior support-bundle work overlap other release features. The
hardware rules and automated tuner were not adopted as sustainable-FPS evidence
for the RX 9070 XT, and the release's quality/default reversals were not applied.

**No builds, tests, Windows/game/GPU runs or benchmarks were executed, and no
candidate was merged.** Defaults and shader-cache identity remain unchanged by
these two candidates. Integration and runtime verification remain Windows work.
