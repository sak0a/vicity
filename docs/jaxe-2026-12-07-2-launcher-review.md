# Jaxe .2 launcher review, 7 December 2026

The remote HEAD and newest tag `v2026.12.07.2` both resolved to
`f5227c30b5fe9ecd855eb2a30ae99cbbe3da23aa`. Its sole parent is the
`v2026.12.07.1` tag, `a89edfb947d093e6ebf7dc9b0924e2fd537136f1`.
The Git delta spans one commit and 34 paths. This review covers the launcher
and optional tools on Vicity base `18a13b19de603067c474c2812feb60de07df0afe`.
Source inspection establishes what the controls do. Throughput, image quality
and hardware suitability remain unmeasured. [Jaxe release and source](https://git.gtahub.st/MrEikka/jaxe/releases/tag/v2026.12.07.2)

| Jaxe change | Vicity evidence and decision |
| --- | --- |
| Detect best settings | In `release/jaxe.ps1`, `Get-AutoSettings` uses VRAM, RAM, GPU class, thread count and screen height. Below 12 threads it suggests 40 FPS. The button clears detail overrides and saves the result. Vicity already checks the selected adapter and primary output in `launcher/checks.rs::judge`, scales workers in `launcher/choices.rs::threads_for`, and exposes cap and picture choices in presets. The RX 9070 XT's 16 GB and system's 32 GB meet Jaxe's high-profile memory thresholds. That establishes no sustainable Vicity FPS or best picture profile for this machine. Skip automatic application. |
| Tune for FPS | `Invoke-Tune` runs up to six progressively lower-detail setups. It drives menus, requests 1080p, disables frame generation during measurement and saves a result. `Measure-RunFps` uses a median after a 40-second skip and a draw-count filter. Even without readings the fallback can write the first step. Vicity already has input playback and fixed routes (`run.rs`, `bench_route`), preflight and process ownership (`scripts/gate.ps1`), named presets, and paired comparisons. Diagnostic frame replay measures captured GPU work. None establishes a universal ordering of user presets by picture quality. Add only an offline FPS criterion for a player's chosen runs. |
| F3 HUD | Jaxe `crates/jaxe-gpu/src/overlay/perf.rs` cycles full, FPS only and hidden. Vicity `crates/victory-gpu/src/overlay.rs::Hud` already cycles off, counter, detail and panel. Both key paths in `overlay/input.rs` call the same toggle. Keep all four choices. |
| Post-crash ZIP | Jaxe `Ask-CrashUpload` checks the newest crash timestamp and offers a local save. Vicity `launcher.rs::LastRun` carries exit status, duration, log and median FPS. The base lacks the local collector that draft #11 adds at `1b3f5f6a3d039dccd74f4c96a42c1a0be8a7e717`. Defer a launcher prompt until collector packaging and location are established. Keep collection explicit. |
| User-owned OptiScaler files | Jaxe `Set-OptiScaler` compares the proxy with the shipped DLL for cleanup. Vicity has no OptiScaler proxy installer or cleanup path. Its FidelityFX redistributables are individually listed in `docs/asset-policy.md`. Skip DLL management. |
| TLS 1.2 | Jaxe enables TLS 1.2 in its PowerShell download paths. Vicity's `scripts/portable`, `scripts/play.ps1` and native launcher have no equivalent release updater. Skip a process-wide TLS setting. |

## Implementation and Windows handoff

The feature branch `feat/gate-report-gameplay-fps-floor` ends at
`c94599e6e529b3179e40ac38cc302ed5459f22fe`. It adds
`victory gate-report <log> --min-p5-fps <floor>` using Vicity's existing
post-warm-up gameplay-window fifth percentile. The host averages FPS over
roughly one second and resets the counters. About every five seconds it logs
the selected interval to one decimal place. Slowdowns between samples can go
unobserved. The sampled p5 cannot establish a frame-level 1% low or guarantee
a minimum FPS for every frame. A slow sampled tail can fail even when median
FPS is adequate. An empty window or invalid measured FPS also fails the floor.
The offline command skips runtime file logging, so an inherited
`VICTORY_LOG_FILE` pointing to the input cannot truncate it during startup. The threshold is optional and appears in the
JSON thresholds object as a number or null. Runtime defaults, user settings
and shader/pipeline caches have no dependency on this report option.
Both projects declare GPL-3.0-or-later. The implementation uses Vicity code
and synthetic log generators. [Draft feature PR](https://github.com/saka-at/vicity/pull/25)

On Windows, compile the CLI and run the gate-report unit tests, including
`optional_fps_target_uses_only_measured_gameplay`. Run the process regression in
`apps/victory/tests/gate_report.rs` for input preservation. Check the CLI help and
re-judge the same locally held log with the option omitted and with a floor
on either side of the reported p5. Check the text, JSON and exit codes.
For comparable hardware results use the same build, adapter, route, cap and
warm-up, recording the user's chosen preset for each run. Mac verification
was static only. Independent review, compilation and execution are pending.
