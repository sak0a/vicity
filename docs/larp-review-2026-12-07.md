# Larp review: performance, diagnostics and player features

Research snapshot: **7 December 2026**. Reference repository:
[larpcity/larp](https://github.com/larpcity/larp).

This records a review of open PRs, selected diffs and discussions, and recent
release notes, with two research subagents covering engineering and UX. Numbers
below are upstream contributors' measurements, not measurements reproduced in
Vicity. PR statuses are a snapshot; recheck current heads and review discussions
before implementation. An open PR can contain work already incorporated another
way, and a merged PR can be newer than the latest release binary.

## Vicity context

The active development branch is `rt-30fps`; `main` is an older state. At review
time the local baseline was `715a790`.

The target is a Ryzen 7 9800X3D, RX 9070 XT 16 GB and 32 GB RAM, aiming for
40–60 fps at 1440p with hardware ray tracing and consistent frame times. The
[README](../README.md) records descriptor-table CPU cost, GPU cost in heavy city
scenes and committed memory approaching 30 GB as current concerns. Table-list
work is already in progress, so Larp's descriptor design is a reference to adapt.

Already present in Vicity: versioned shader translations, Warm used/all,
independent FSR upscaling and frame-generation version choices, native Sony HID
input, PS5 adaptive triggers/lightbar/USB haptics, and crash/hang dumps with GPU
diagnostics. The descriptor `VIEWS` store already uses an `RwLock`.

## Technical shortlist

All PRs in this table were open at review time. Only #2507 was draft.

| Priority | PR | Relevance and evidence | Qualification |
|---|---|---|---|
| High | [#2263: descriptor invalidation range filters](https://github.com/larpcity/larp/pull/2263) | Rejects disjoint recording-thread sets before locking and replaces pointer-chasing with inline ranges. Synthetic scan overlapping one of eight sets: 64.1 to 6.4 microseconds. | No gameplay result. Check whether our architecture has the corresponding scan; measure filter saturation, added memory and synchronization cost. |
| High, experimental | [#2575: native FP16 RNE conversion](https://github.com/larpcity/larp/pull/2575) | RDNA4-relevant conversion optimization. RX 9060 XT: 4,194,304 patterns matched; a MatMul dispatch fell from 0.648 to 0.256 ms. Selected hot shaders improved 1% lows from 25.5 to 27.15 fps. | Global rollout affecting 7,825 programs untested. Larger combined experiment showed unexplained colour changes; precise metadata absent. Keep default-off. |
| High | [#2016: bounded leased translation cache](https://github.com/larpcity/larp/pull/2016) | Default 512 MiB LRU, owned leases protect active pipelines, reclaim and retry on commit-limit allocation failure. Useful memory-ownership model. | Live leases can exceed the budget; original containers still remain permanent. No demonstrated whole-game RAM reduction yet. |
| High | [#782: shader optimizer passes](https://github.com/larpcity/larp/pull/782) | Especially handle hoisting: isolated wave64 corpus result approximately 4.11 MB less DXIL, 8,246 shaders changed, no new validation failures. | Latest comments/diff gate passes behind an opt-in switch. No isolated gameplay result. Compare competing LICM implementations below before choosing. |
| High for memory | [#1945: mapped pipeline catalogs](https://github.com/larpcity/larp/pull/1945) | Replaces private catalog copies with file mappings. Real 237 MiB catalogs showed reduced private commit in paired runs. | Exact savings noisy because translations also changed. Working set was roughly unchanged, and mapped startup timings were slower. Memory candidate, not an FPS claim. |
| Medium-high | [#2416: per-draw COM and lock cleanup](https://github.com/larpcity/larp/pull/2416) | Caches command-list interfaces, reduces retention/tracking locks and reuses submission scratch. Concrete recording-path CPU cleanup. | Gameplay stress/capture evidence, without isolated FPS delta. Audit our existing implementation and overlapping changes. |
| Medium-high | [#1718: AMD heap preparation and indexed heap pass](https://github.com/larpcity/larp/pull/1718) | Prepares textures/heaps ahead and avoids scanning all watched ranges. RX 9060 XT runs reported 24% fewer frames over 36 ms. | Four switches measured together; final rebase not remeasured. Prefetch adds retained heaps and worker threads. |
| Medium | [#1875: normalized translator cache identity](https://github.com/larpcity/larp/pull/1875) | Comments, formatting and test-only edits stop invalidating translations. Source-coverage guard catches newly omitted code files. | One initial full retranslation. Compare with our current identity/versioning scheme. |
| Medium | [#2469: recoverable pipeline commit guard](https://github.com/larpcity/larp/pull/2469) | Retention pauses and resumes with 4/6 GiB hysteresis; accounts for page-file growth. | Policy reference; distinguish commit headroom from physical RAM and VRAM. |
| Medium | [#2135: VRAM-aware retention cap](https://github.com/larpcity/larp/pull/2135) | Adds VRAM pressure guard and explicit cap for historical drawn-pipeline retention. | Live low-VRAM validation pending; conflicts at review time. |
| Medium | [#530: shareable hints and offline precompile](https://github.com/larpcity/larp/pull/530) | Community pipeline recipes resolved against each user's game files; precompile without starting the title. Sharing/import extends our existing warm workflow. | Broad change with conflicts. Audit overlap before adapting. |
| High as tooling | [#2507: translator A/B tool, draft](https://github.com/larpcity/larp/pull/2507) | Per-program DXIL and failure comparison across revisions and host wave widths; optional timing. Full-corpus A/A validation supplied. | Does not apply replacement shaders. Reuse Vicity's existing census/translation tools where possible. |
| High for diagnostics | [#1956: device-removal monitor and history](https://github.com/larpcity/larp/pull/1956) | First removal reason, bounded waits, two-minute memory/submission ring and recent Windows display/WHEA/driver events. | Real AMD reset paths, race behaviour and diagnostic completion still need hardware checks. |
| High for support | [#1870: diagnosis and crash fingerprinting](https://github.com/larpcity/larp/pull/1870), [#1883: GPU capability report](https://github.com/larpcity/larp/pull/1883) | Structured offline triage, fingerprints and hardware/runtime inventories. More additive than another dump writer. | Diagnose supports the collector's Store-only ZIP entries; compressed entries are skipped. Adapt cause rules and packaging assumptions to Vicity. |

### Secondary candidates and overlap

- [#2564](https://github.com/larpcity/larp/pull/2564) and
  [#2191](https://github.com/larpcity/larp/pull/2191) compete with #782 around LICM.
  #2191 reported cold translation slowing from 330.8 to 378.6 seconds. Treat these
  as one optimizer design decision, not independent wins.
- [#2267](https://github.com/larpcity/larp/pull/2267) combines read-first descriptor
  access and batched mirroring. Vicity already has the `RwLock`; inspect the
  mirroring delta. Upstream had no reliable performance measurement and an open
  writer-starvation question.
- [#1719](https://github.com/larpcity/larp/pull/1719) and
  [#1686](https://github.com/larpcity/larp/pull/1686): blob indexing, early warm
  skips, root-signature reuse and borrowed DXIL. Audit existing warm/cache support.
- [#1386](https://github.com/larpcity/larp/pull/1386): load-time native rewrites for
  missing console CPU instructions. More useful on Intel/older AMD; lower
  priority on the 9800X3D. Large binary-rewriting change, with conflicts at review.
- [#772](https://github.com/larpcity/larp/pull/772) and
  [#773](https://github.com/larpcity/larp/pull/773): Wave32 LDS/barrier and mesh
  workgroup optimizations. Published gameplay gain measured both together on
  NVIDIA, so it does not establish a gain on our AMD Wave64 path.
- [#2455](https://github.com/larpcity/larp/pull/2455),
  [#2456](https://github.com/larpcity/larp/pull/2456) and
  [#2457](https://github.com/larpcity/larp/pull/2457): VRAM, GPU upload scatter and
  async/paced streaming. Their identical figures come from a combined pack on an
  8 GB NVIDIA laptop; do not attribute gains to individual PRs.
- [#2256](https://github.com/larpcity/larp/pull/2256) and
  [#1983](https://github.com/larpcity/larp/pull/1983): CPU placement and recording
  work. E-core/secondary-CCD placement does not directly help a single-CCD
  9800X3D; recording improvements may still apply.
- [#2079](https://github.com/larpcity/larp/pull/2079): within-session A/B measurement
  of safely flippable switches. Useful method, currently restricted to two flags;
  known log-encoding/statistical review items remain. Reuse our existing gate and
  replay tools before adding another harness.

## UX and player-feature shortlist

| Feature | Status at review | Value and limits |
|---|---|---|
| [First-person camera #86](https://github.com/larpcity/larp/pull/86) | Merged 5 December; already shipped | Uses the title's own camera with live toggle and persisted setting; guarded to build 1.0.2.1. Choose a Vicity binding because F7 already controls lighting. |
| [First-person and vehicle FOV #1871](https://github.com/larpcity/larp/pull/1871) | Open | Live 70–120 degree Hor+ FOV, separate vehicle override, relative ADS/sprint zoom preserved. Author gameplay-tested; CI-blocked label at review. |
| [Live prompt switching #2038](https://github.com/larpcity/larp/pull/2038) | Open | Bound keyboard keys, PS glyphs and Xbox glyphs follow the last input device. Author tested a generic PS4 pad. Large patch with CI issues at review. |
| [Mouse pictures in keycaps #2172](https://github.com/larpcity/larp/pull/2172) | Open | Button/wheel silhouettes improve tiny text labels. Independent opt-in patch; exact keycap path unit-tested only. |
| [Sony capacitive touchpads #2490](https://github.com/larpcity/larp/pull/2490) | Merged 7 December; main only | DualSense/Edge/DS4 one-finger map pan, pinch zoom, swipes and optional right-half Pause click. Distinct from existing click support; unit-tested only. |
| [Live PS5 effects tuning #1326](https://github.com/larpcity/larp/pull/1326) | Merged after v1.2.3; main only | Live trigger/lightbar/haptics-gain tuning adds to our existing PS5 effects. |
| [Native menu cursor #2352](https://github.com/larpcity/larp/pull/2352), [mouse look #2354](https://github.com/larpcity/larp/pull/2354), [action prompts #2366](https://github.com/larpcity/larp/pull/2366), [Controls page #2370](https://github.com/larpcity/larp/pull/2370) | Open drafts, stacked | Promising native input/menu work. Follow dependencies; old giant PRs #1287/#1469 were closed and split. Parts were not all individually gameplay-tested. |
| [Population/draw-distance sliders #2563](https://github.com/larpcity/larp/pull/2563) | Open | Crowd, traffic and distance controls useful for players and performance experiments. No measured gameplay benefit yet. |
| [Pause-menu settings access #2530](https://github.com/larpcity/larp/pull/2530) | Open | Opens layer settings using a controller. Shares a hook slot with [Exit Game #613](https://github.com/larpcity/larp/pull/613); coordinate adaptations. |
| [Cursor handoff #2491](https://github.com/larpcity/larp/pull/2491) | Open | Hide/lock cursor for pad play, avoid accidental mouse takeover, restore mouse control and Alt+Tab escape. Author reports Windows gameplay testing. |
| [Photo-mode screenshots #1010](https://github.com/larpcity/larp/pull/1010) | Open | Native photo shutter saves full-resolution PNG. No native gallery integration; HDR tone mapping incomplete; exact rebase not gameplay-tested. |
| [XeSS frame generation #2422](https://github.com/larpcity/larp/pull/2422) | Open | XeFG 2x, not XeSS super-resolution. Native Windows AMD gate; Intel SDK DLLs and restart required. RX 9070 GRE prototype tested; comparative pacing/latency/quality unmeasured. |
| [World tools #2109](https://github.com/larpcity/larp/pull/2109) | Open | Weather/time, vehicle and player tools could help reproducible investigations as well as play. Author's RX 9070 XT fork tested; some follow-ups unit-only. |
| [HDR controls #2046](https://github.com/larpcity/larp/pull/2046), [HDR FG HUD fix #2294](https://github.com/larpcity/larp/pull/2294) | Open | Useful HDR support. HUD fix adds about 255 MiB committed VRAM at 4K; AMD untested and evidence review pending. |
| [Draggable performance panel #2489](https://github.com/larpcity/larp/pull/2489) | Open | Useful ultrawide/layout polish; exact drag UI not yet gameplay-tested. |

### Requested-feature distinctions

- **Keyboard/mouse overlay:** released [#136](https://github.com/larpcity/larp/pull/136)
  supplies action keycaps. #2038 and #2172 extend prompts. No dedicated
  currently-pressed-key/keystroke visualizer was found in the review searches.
- **Advanced PS5 support:** core adaptive triggers, lightbar and USB haptics shipped
  through [#840](https://github.com/larpcity/larp/pull/840) in
  [v1.2.0](https://github.com/larpcity/larp/releases/tag/v1.2.0). Vicity has the core;
  gestures, tuning and reliability are the additive pieces. Open
  [#731](https://github.com/larpcity/larp/pull/731) addresses SDL3 effects and
  [#1909](https://github.com/larpcity/larp/pull/1909) HID rumble versus USB haptics.
- **FSR version changer:** [v1.2.3-amd.2](https://github.com/larpcity/larp/releases/tag/v1.2.3-amd.2)
  adds `options.ini` frame-generation version selection, including 3.1 or 4.0.2.
  This is specifically FG version selection. Vicity already independently selects
  SR and FG versions; compare fallback and logging rather than duplicating it.
- **DLSS/MFG, low priority:** already available, including RTX 40/50 unlocker support
  and Streamline integration; see [setup docs](https://github.com/larpcity/larp/blob/main/docs/setup-and-quickstart.md#6-mfg-unlocker-and-streamline-dlss-frame-generation).
  [#2577](https://github.com/larpcity/larp/pull/2577) is an open 4x–6x pacing fix,
  with rebased hardware testing pending. Some original feature PRs were closed
  without merge despite functionality being incorporated another way.

### Recent released features

[v1.2.3](https://github.com/larpcity/larp/releases/tag/v1.2.3) includes mouse-wheel
map zoom, saved Alt+Enter mode, DS4 dynamic lightbar, DualSense reconnect/haptics
reliability fixes and Russian localisation. Earlier v1.2.0 includes shareable
settings export/import and puzzle/flight input improvements.

The newer [AMD.1 release](https://github.com/larpcity/larp/releases/tag/v1.2.3-amd.1)
also carries the RX 9000 shader-compiler fix associated with
[#1723](https://github.com/larpcity/larp/pull/1723): keep equal uniform and
non-uniform heap-index values distinct during optimization. This is worth checking
when modifying our optimizer. The release notes distinguish community Radeon
confirmation from the maintainers' own NVIDIA-only package testing.

## AMD crash reporting and remote support

The useful workflow is collection, diagnosis, then explicit sharing. No ready-made
automatic upload feature was identified in the reviewed work.

1. [#1956](https://github.com/larpcity/larp/pull/1956): retain pre-crash memory and
   queue context, first removal reason and relevant Windows events.
2. [#1284](https://github.com/larpcity/larp/pull/1284): one-click ZIP collector plus
   hardware information; explicitly uploads nothing automatically.
3. [#2576](https://github.com/larpcity/larp/pull/2576): mask common Windows/Proton
   profile paths. Redaction remains partial and archives need review.
4. [#1870](https://github.com/larpcity/larp/pull/1870) and
   [#1883](https://github.com/larpcity/larp/pull/1883): offline diagnosis,
   fingerprints and capability reports.
5. [#1863](https://github.com/larpcity/larp/pull/1863): draft issue automation that
   analyzes attachments after a user posts them to GitHub. Depends on #1870 and a
   repository opt-in variable. This is server-side triage, not a game uploader.

Vicity already writes crash/hang dumps; upstream
[#1832](https://github.com/larpcity/larp/pull/1832) therefore has substantial overlap.
Our next useful addition is better context and a support bundle.

## First implementation batch and worktree ownership

Use a **separate implementation worktree/thread**, based on the latest agreed
`rt-30fps` commit. Keep the existing main thread responsible for the shared
Windows machine's builds, corpus validation and gameplay measurements. Here
"main thread" means the coordinating conversation, not the older Git `main` branch.

Suggested split:

| Owner | Work |
|---|---|
| Implementation thread | Research current PR heads, adapt code, add focused correctness tests, review diffs, make independent commits and write handoff notes. |
| Main/testing thread | Select exact commits, build in an isolated candidate checkout, run baseline/candidate validation and controlled GPU experiments, and decide what to integrate or enable. |

A worktree isolates source and branch changes, but does not reserve the test PC or
isolate runtime settings, driver caches or explicitly shared Cargo output folders.
Use distinct build outputs/executable paths and the existing coordination protocol.
The main thread can test an implementation commit in a candidate worktree before
integrating it into `rt-30fps`.

For this batch the implementation thread should **not compile or run tests, warm
pipelines, launch the game, operate the Windows rig, or replace its executable**.
Static review is still useful; the handoff must label code as uncompiled and
untested. Subsequent compilation and hardware validation belong to the main thread.
GitHub CI is a separate service: pushes to configured branches or PRs may trigger
its own builds; avoiding local builds does not disable CI.

### Batch scope

1. Adapt missing translator A/B tooling from #2507, reusing our census/replay/gate
   infrastructure. Actual baseline/candidate runs happen later in the main thread.
2. Adapt #2575 native FP16 RNE conversion behind a default-off, cache-keyed switch.
   Selected hot-shader validation must precede any global experiment.
3. Audit #2263 and #2416 against our actual recording/descriptor path. Implement
   only applicable, demonstrated costs; record when a Larp mechanism has no
   counterpart in Vicity.
4. Add title-native first-person mode and FOV from #86/#1871 with build/byte guards,
   persistence, menu integration and a non-conflicting key binding. Keep UX changes
   separate from performance commits so camera changes do not alter benchmarks.

Defer the bounded cache-ownership redesign, competing LICM passes and larger
streaming packs to a later batch. They remain promising but expand the regression
surface and obscure attribution if mixed into the first experiment.

### Prompt for the implementation worktree

```text
Implement Vicity's first Larp-inspired batch in a separate worktree/branch based
on the latest agreed rt-30fps commit. Read docs/larp-review-2026-12-07.md and all
applicable repository instructions first. Preserve existing work. You may use up
to three subagents for independent research, implementation and review.

This is implementation-only. The main thread owns builds and the Windows test rig.
Do not invoke cargo build/check/test/clippy, warm pipelines, launch the title, use
the rig, change shared runtime settings, or replace its executable. Add meaningful
correctness tests where needed, but leave execution to the main thread. Label the
handoff uncompiled/untested. Do not claim performance gains from static review.

Recheck upstream PR heads, discussions and statuses before adapting anything.
Keep features in separate commits and experimental performance paths default-off.

A. Adapt the useful missing parts of #2507: per-program baseline/candidate DXIL
   comparison, changed/failing program reports and optional translation timing.
   Reuse our existing tools. Document host wave coverage and replacement-shader
   limitations. Do not execute corpus runs in this thread.

B. Adapt #2575 native f32-to-f16 RNE conversion behind a default-off switch in our
   shader-cache identity. Preserve signed zero, subnormal, overflow, infinity and
   NaN behaviour. Review driver/compiler reassociation and the upstream colour
   caveat. Add focused correctness coverage; prepare selected-hot-shader and
   full-corpus validation instructions for the main thread.

C. Audit #2263 descriptor invalidation filters and #2416 COM/locking cleanup.
   Trace our actual callers and synchronization. Implement only applicable work;
   our VIEWS already uses an RwLock and our descriptor architecture differs.
   Ensure invalidations cannot be missed and resource lifetimes remain correct.
   If a mechanism does not apply, document why and move on.

D. Adapt #86 first-person camera and #1871 live on-foot/vehicle FOV. Use supported
   build/byte guards, preserve relative ADS/sprint zoom and restore normal camera
   behaviour when disabled. Integrate with existing persistence and menus. F7 is
   already used for lighting; choose an available binding. Keep UX commits separate.

References: https://github.com/larpcity/larp/pull/2507
https://github.com/larpcity/larp/pull/2575
https://github.com/larpcity/larp/pull/2263
https://github.com/larpcity/larp/pull/2416
https://github.com/larpcity/larp/pull/86
https://github.com/larpcity/larp/pull/1871

Finish code and static review. Deliver exact base/head commits, ordered feature
commits, files changed, switches/defaults, cache implications, known uncertainties,
and copy-ready build/test/benchmark instructions. Separate implemented, reviewed,
compiled and hardware-tested status explicitly. Do not integrate into the active
development branch or operate the test rig from this implementation thread.
```

### Main-thread validation handoff

- Inspect the commit series before building. Use exact commit and executable
  identities; keep baseline and candidate outputs separate.
- Follow [gate.md](gate.md), [replay.md](replay.md),
  [shader-status.md](shader-status.md) and [input-scripts.md](input-scripts.md).
  Honor existing adapter, commit-headroom and single-run coordination checks.
- Build and run relevant correctness tests. For shader changes, run full-corpus
  translation/validation and compare failure outcomes and outputs before gameplay.
- Check default-off behaviour and cache identity. Isolate incompatible candidate
  cache entries without deleting the user's established cache.
- Compare each performance feature separately with matched scenes, settings,
  camera, frame cap, warm state and diagnostic overhead. Use repeated/interleaved
  runs. Record frame-time tails, frames over 50 ms, CPU cost, GPU busy, committed
  memory and VRAM; distinguish dispatch, microbenchmark and gameplay evidence.
- Inspect pictures in heavy city scenes, interiors, vehicles and camera changes.
  Check first-person switching, FOV/ADS/sprint and normal-camera restoration as UX
  validation independent of performance measurements.
- Keep logs, captures, shader output and game-derived data outside the repository
  per [asset-policy.md](asset-policy.md). Commit only source, documentation and
  permitted synthetic fixtures.
- For each feature report: enable, retain default-off for experiments, or reject,
  with evidence and outstanding limitations. No feature is validated merely because
  its implementation thread completed the code.
