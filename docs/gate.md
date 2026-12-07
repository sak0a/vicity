# The gate

One command runs the title for a fixed time with a given build and settings,
stops it, and says whether the run was good: **PASS**, **FAIL** or **ERROR**,
with the reasons and the numbers, as text and as JSON. Two sets of runs can then
be compared. It is meant for runs nobody watches.

```
scripts\gate.ps1 -RayTracing -AutoAdvance              # one run of 420 s at 30 fps, judged
scripts\gate.ps1 -RayTracing -AutoAdvance -DryRun      # what it would do, the memory and adapter checks; starts nothing
scripts\gate.ps1 -Adapter 'RX 9070' -RayTracing        # render on the adapter whose name holds "RX 9070"
victory gate-report <victory.log> [--json <out>] [--min-play-s 300] [--skip-s <n>]
victory gate-compare a1.json b1.json a2.json b2.json a3.json b3.json
victory adapters [--json]                              # the adapters, the one a run would take, the desktop's output
```

## Checking a preset against an FPS target

For an existing run, `victory gate-report <victory.log> --skip-s 30 --min-p5-fps 39.5`
requires the fifth percentile of gameplay-window FPS to reach 39.5 after the
first 30 seconds of gameplay. Pick the threshold and warm-up period for your
comparison. The host averages FPS over roughly one second, resets its counters,
and logs one such interval about every five seconds, rounded to one decimal place.
Slowdowns between logged intervals can go unseen. This p5 cannot establish a
frame-level 1% low or guarantee a minimum FPS for every frame. Use the separate
pacing statistics for individual frame hitches.

The optional threshold adds a FAIL reason when the p5 is below target or the
measurement window has missing (empty) or invalid FPS data. Existing run-health
checks still apply. The report shows the requested floor and records it as
`thresholds.min_p5_fps` in JSON. To compare detail levels, judge logs from the
same route and build with the same threshold and skip. This offline command
reads the supplied log and writes JSON only when requested.

## Why the adapter is checked

A PC with two adapters can go wrong in ways a run's log shows only when
someone reads it. On 2026-12-02 one PC (an integrated "AMD Radeon(TM)
Graphics" with 485 MB and an RX 9070 XT with 16 GB) did all three in a
morning: unpinned, runs took the integrated adapter by default and lost
their device after 1 to 3 minutes; pinned with `VICTORY_D3D12_ADAPTER=9070`,
which was then read as an adapter *index*, a run made no device at all and
rendered nothing for 420 s; pinned by name to the RX 9070 XT while the
desktop's only output was the integrated adapter's (the RX 9070 XT's monitor
off), a run presented across adapters, stopped making frames 4 s in, and the
PC froze 33 s in. Whether presenting across adapters caused the freeze is not
proven, so the gate does not start such a run unattended. A number that is no
adapter's index on the PC is now read as part of a name (`9070` finds the RX
9070 XT), and the layer says at its start which adapter owns the desktop's
primary output.

Where running scripts is disabled (`powershell .\scripts\gate.ps1` fails with
`PSSecurityException`, "running scripts is disabled on this system"), start
it through PowerShell with the policy for this one call (play.ps1 the same):

```
powershell -ExecutionPolicy Bypass -File .\scripts\gate.ps1 -RayTracing -AutoAdvance
```

## What `gate.ps1` does

1. **Refuses to start**, writing a summary with ERROR and the reason into the
   run folder (`summary.json`, `report.txt`; exit code 3) so that an
   unattended caller can read why:
   - while a `victory.exe` (or a process named like the game's executable)
     runs: one run at a time;
   - **when the system's commit left is under `-NeedCommitMB`** (default
     32768). The title commits about 30 GB; a run started with 8.3 GB left
     reached its first present, fell to 554 MB left and lost its
     DirectStorage reads (Windows error 1450) 4 s in, while complete runs on
     the same PC (40 GB limit: 31 GB of memory and a 9 GB pagefile) ended
     with 2.4 to 3.8 GB left, so they started with some 32 to 34 GB free.
     It prints the commit left and the limit, the ten programs with the most
     private bytes (several processes of one program summed), what of the
     commit in use is in no program's private bytes, and what to do: close
     programs to free the difference, or enlarge the pagefile (when even
     the limit less about 4 GB for the system is short of it, only that).
     `-IgnoreMemoryCheck` starts anyway; `-DryRun` shows the check.
   - **when the adapter the run would render on is not fit for it.** The gate
     runs `victory adapters --json` (the build under test when it has the
     command, else the newest build here; it makes no D3D12 device, only DXGI
     queries) with the run's own `VICTORY_D3D12_ADAPTER` (play.ps1 passes the
     run no `VICTORY_` setting of the gate's window) and refuses when no
     hardware adapter would be picked (a pin that matches nothing), when the
     picked adapter has under `-MinAdapterMB` of its own memory (default
     4096: an integrated adapter), or when it does not own the desktop's
     primary output (the output whose desktop rectangle holds 0,0): the
     frames would be presented across adapters. `-AllowCrossAdapter` starts
     such a run anyway; nothing overrides the other two. Without a pin the
     pick is the one the layer is *expected* to take (the first hardware
     adapter in DXGI's high-performance order; the layer also needs a device
     with shader model 6.6 made on it, which the check does not do). The
     picked adapter's name, memory and whether it owns the primary output go
     into `summary.json` (`adapter`: `gate_pick`, `gate_pick_dedicated_mb`,
     `gate_pick_owns_primary_output`, `gate_check`) for a refusal, and into
     the log as `gate.ps1: adapter check: ...` for a run, which gate-report
     reads into the same fields. `-DryRun` shows the check.
2. Starts `scripts\play.ps1` in a hidden PowerShell with the switches given
   (`-Build`, `-Victory`, `-RayTracing`, `-More`, any other through
   `-PlayArgs @{...}`), so the settings are play.ps1's own. `-InputPlay`,
   `-InputScript` and `-AutoAdvance` become `VICTORY_INPUT_PLAY`,
   `VICTORY_INPUT_SCRIPT` and `VICTORY_INPUT_AUTOADVANCE`
   ([input-scripts.md](input-scripts.md) where the build has them).
   **`-FrameCap <fps>`** (default 30, the project's target; 0 uncapped)
   sets `VICTORY_FRAME_INTERVAL_MS`: play.ps1 would otherwise take the cap
   the menu was last set to (`%LOCALAPPDATA%\revictory\overlay.txt`). A
   `-More @{VICTORY_FRAME_INTERVAL_MS=...}` wins when `-FrameCap` is not
   given. **`-Adapter <name or index>`** sets `VICTORY_D3D12_ADAPTER` the
   same way: it wins over a `-More @{VICTORY_D3D12_ADAPTER=...}`, which
   counts when `-Adapter` is not given (`-Adapter ''` unpins).
3. **Only its own processes**: the hidden PowerShell is put into a job object
   before play.ps1 runs (it waits for the gate's go), so `victory.exe` and
   whatever it starts are in the job; without a job object the gate follows
   the parent process ids (each started after its parent, so a reused id
   does not count). Only those processes' windows are closed and only
   those are killed; a `victory.exe` the gate did not start is never
   touched.
4. After `-Seconds` (default 420, counted from the start, boot and menus
   included) it closes the game's window as its close button does:
   `WM_SYSCOMMAND`/`SC_CLOSE` to the largest visible window of the run's
   processes. The runtime's window procedure takes that as a user close
   ("window closed: suspending the title"), suspends the title and ends the
   process with 0. A bare `WM_CLOSE` would reach the title's own procedure,
   so it is not used. If the process has not ended `-CloseTimeout` (60)
   seconds later it is killed, and the run says so. Right before the close
   it writes "measurement ends": gameplay is measured to there, so the
   shutdown never counts.
5. **Memory stop**: twice a second it reads the system's commit left (commit
   limit minus commit charge). Under `-MemoryHardStopMB` the run is closed
   at once (default 2 % of the physical memory, 256 to 1024 MB: 638 MB on
   32 GB), and killed 10 s later if it has not ended. When the commit left
   stays under `-MemoryStopMB` for `-MemoryStopSeconds` (20) it is closed
   too (default 5 % of the physical memory, at least 1024 and at most 4096
   MB: 1.6 GB on 32 GB). A run that reaches the commit limit dies without a
   word (`victory-core` last_words.rs), so this ends it while it can still
   say so. The lowest commit left and when it was are recorded. A run the
   memory stop ended is FAIL unless `--allow-memory-stop`.
6. **Stall and no-device stops**: twice a second it also reads what the log
   gained. The layer's hang line (victory-loader minidump.rs: `VIctory: no
   frame begun for 20 s (still frame 6)`, after `VICTORY_HANG_DUMP` seconds,
   20 by default) means the title stalled: the run is ended at once (the
   close is asked for and the run killed in the same breath: on 2026-12-02 the
   PC froze 13 s after such a line), and gate-report makes it FAIL. The
   layer's `no host D3D12 device` warning (victory-gpu host.rs) means nothing
   will be drawn: the run is closed (killed 10 s later if it has not ended)
   and gate-report makes it ERROR. Both are written as `gate.ps1: stall stop:
   ...` or `gate.ps1: no-device stop: ...` with the line that ended the run.
   `-NoStallStop` switches both off.
7. `-Screenshots 60,180,400` saves the window's client area as PNG at those
   seconds. It asks the window for its own picture first (`PrintWindow`, which
   also works when other windows cover it); if that comes back black it copies
   the screen where the window is, and then whatever covers the window is in
   the picture. A minimised window is not captured; the log says so.
8. Appends what it knows to the run's log as `gate.ps1:` lines: the label and
   length, the frame cap, the SHA-256 of `victory.exe`, of the game's
   executable and of the input played (`build input=play:<sha256>
   script:<sha256>`, an inline script hashed as its text, or `none`), the
   source tree's commit, the memory check, the adapter check, every setting
   play.ps1 gave the run, the run's processes, when the measurement ended and
   how the stop was asked for, a memory, stall or no-device stop, a kill, the
   lowest commit left and when,
   screenshots, `victory.exe`'s stdout, the lines of its stderr that are not
   log lines (panics, crash reports) and what the crash log
   (`<data_dir>\<title>\crashes.log`) gained.
   These lines are appended after the run: a run the gate never got to the
   end of (the PC stopped) has none.
9. Runs `victory gate-report` (with the newest build here that has it, or
   `-Reporter`) and exits with its code.

Everything goes into `%LOCALAPPDATA%\revictory\gate\<time>-<label>`:
`victory.log`, `summary.json`, `report.txt`, `settings.txt`, `stdout.txt`,
`stderr.txt`, `crashes.txt`, `shot-*.png`, `play-args.xml`, `start.ps1`, `go`.
Never inside the repository: the logs and pictures hold game data. A run that
was refused has only `summary.json` and `report.txt`.

## What PASS means

`gate-report` exits with 0 for PASS, 2 for FAIL, 3 for ERROR (1: the command
itself failed, e.g. the log could not be read).

**ERROR**: the log cannot be judged. The layer made no host D3D12 device
(its "no host D3D12 device" warning, with its error, as the reason: such a
run renders nothing), no frame lines at all, or the log ends before gameplay
with no end recorded (truncated). Also the gate's own refusal to start
(above), with "not started: ..." as the reason.

**FAIL**, each line a constant in `apps/victory/src/gate/report.rs` with a
command-line override:

| Reason | Constant | Override |
|---|---|---|
| under 300 s in gameplay | `MIN_PLAY_S` | `--min-play-s` |
| the host GPU device was lost | | |
| a panic or a crash (or exit 0xC0000005, 0xC0000409, 0xC00000FD) | | |
| more than 10 s without a frame line in gameplay | `MAX_FRAME_GAP_S` | `--max-gap-s` |
| the end was not asked for by the gate | | `--allow-unrequested-exit` |
| the memory stop ended the run | | `--allow-memory-stop` |
| the title stalled: the layer's hang line with no frame line after it (to the log's end or the gate's stall stop), also when the run never had a frame line | | |

**PASS**: none of those. PASS says the run is sound enough to measure, not
that it was fast: the frame rate is in the numbers, not in the verdict.

Logs of play.ps1 or the launcher have no gate lines, so they FAIL with "the
end was not asked for by the gate" unless `--allow-unrequested-exit` is given.
The reason says "not a gate run?" only when the log has no `gate.ps1:` lines
at all; a run that ended by itself, or whose gate lines hold no stop, says
that instead. A hang the title came back from (frame lines after the hang
line) is a note and, past `--max-gap-s`, a frame gap, not a stall.

## Gameplay

Statistics are taken over gameplay only, which starts

- at the scripted input's **play clock** ("input: the play clock starts"),
  when the build has it and an input switch was set; else
- by **draw count**: at the start of the first 3 frame lines in a row with
  1000 draws a frame or more, less the work dropped a frame
  (`SUSTAINED_WINDOWS`, `SUSTAINED_DRAWS`). The line's "N draws/frame" are
  the draws the host ran (victory-gpu draw.rs counts a draw there only once
  it is recorded on the host); its "dropped M without a host pipeline" are
  the draws, mesh dispatches and dispatches it could not run, mostly while
  their pipelines are still being made. A real line read 1,920 draws and
  1,919 dropped: not the world yet, though over 1000. The play clock uses
  the same difference. The boot screens and menus draw tens. Loading
  screens between and an engine cutscene can count as gameplay this way.

The summary says which was used. Gameplay ends where the gate ended the
measurement, right before its close ("measurement ends"; older gate logs:
the stop request), else where the title's end began, else at the log's last
line. `--skip-s` leaves the first seconds of gameplay out of the frame
statistics (the first window after loading is often slow); give A and B the
same.

## The fields

From the `victory_gpu::host` frame line (one every ~5 s; each is a sample of
the frames of about one second, not of the 5 s):

- **fps** median, p5, p95 of the windows; the share of windows under 30
  (counted below 29.5, as a run capped at 30 measures 29.7 to 30.0) and
  under 25;
- **frame ms** median, p95, max; **preparing ms** and **GPU ms** (the
  line's "preparing" and "on the GPU") median and max;
- **frame gap**: the longest time without a frame line, in gameplay (the
  verdict's) and in the whole run.

From the `victory_gpu::pace` line ("frame pacing: ...", every ~5 s beside
the frame line, of every frame presented in those 5 s, present to present;
`crates/victory-gpu/src/pace.rs`, builds from 2026-12-02 on):

- **pacing**: the worst and the median of the lines' p90 frame time, the
  longest frame, the frames over 33.3, 50 and 100 ms (`LONG_FRAME_MS`),
  and how many 5 s lines had their longest frame over each. The p90 is to
  half a millisecond, upwards. Logs without the line say so.

Others:

- **memory**: the lowest VRAM budget, the highest in use and ray-tracing
  arenas (`victory_gpu::vram` "video memory policy" line); the lowest commit
  left (the commit valve's line, diagnostics' memory line, last_words, and
  the gate's own sampling, with when in the run it was lowest);
- **WARNs and ERRORs by module**;
- **events**: device loss, panic, crash, refused allocations, hang dumps
  (`VICTORY_HANG_DUMP`), "a dispatch without a host pipeline dropped",
  "the card has no room for more; they wait", "no host D3D12 device". A
  crash written to the log, stderr and the crash log counts once per place;
  **stall**: the hang line the title did not come back from and when;
  **no_host_device**: the error of the layer's warning;
- **adapter**: `name` and `vram_mb` from the layer's `host D3D12 adapter
  adapter="..."` line; `primary_output_adapter` and
  `presenting_across_adapters` from its next line ("presenting on the
  adapter that owns the desktop's primary output ..." or the WARN
  "presenting across adapters: the desktop's primary output (...) belongs to
  "X", the title renders on "Y""; builds from 2026-12-02 on); `gate_pick`,
  `gate_pick_dedicated_mb`, `gate_pick_owns_primary_output` and `gate_check`
  from the gate's adapter check;
- **exit**: play.ps1's "victory.exe exited with 0x..." and its meaning, how
  the end began ("window closed", "title suspended", a console event),
  whether the gate asked for it, a kill;
- **identity**: the gate's label and length, the hashes of `victory.exe`,
  the game and the input played, the source tree's commit, the frame cap
  (`VICTORY_FRAME_INTERVAL_MS` as the gate recorded it, else as the log
  mentions it), the title's own frame rate setting as the log shows it;
- **settings**: what the gate recorded; also every `VICTORY_NAME=value` the
  log's own lines mention.

## An A/B

Differ in one thing, and run in turns, so that what changes over time (the
driver's cache, the drive's cache, the room's temperature) falls on both:

```
scripts\gate.ps1 -RayTracing -AutoAdvance -Victory D:\builds\a\victory.exe -Label a   # pair 1
scripts\gate.ps1 -RayTracing -AutoAdvance -Victory D:\builds\b\victory.exe -Label b
... (at least three pairs)
victory gate-compare <a1>\summary.json <b1>\summary.json <a2>\summary.json <b2>\summary.json ...
```

`gate-compare` takes the files as pairs (A B A B ...). It **refuses**, with
the reason (exit code 2), when:

- a run is ERROR, or FAIL (unless `--allow-fail`);
- a run was not made by the gate (no build or settings recorded);
- the runs differ in the game's executable, the gate's `-Seconds`, `--skip-s`,
  how gameplay was found, or the input played (the recording's and the
  script's SHA-256), or a run's time in gameplay is more than 20 % from the
  median (`MAX_PLAY_SPREAD`);
- the runs rendered on different adapters (`adapter.name`, else the gate's
  `adapter.gate_pick`; recorded for some runs and not for others counts as
  different), unless `--allow-other-adapters`;
- the runs differ in the frame cap (`VICTORY_FRAME_INTERVAL_MS`), unless
  `--intended` names it: a capped and an uncapped run measure different
  things;
- the A runs differ among themselves, or the B runs do;
- A and B differ in more than one thing (the build counts as one, each
  setting as one; the log file's and the input files' paths do not count),
  or not in what `--intended build` / `--intended VICTORY_X,VICTORY_Y`
  names.

`--force` compares anyway, with the reasons as warnings.

With one pair it prints B - A for the median fps and median frame ms and says
that one pair proves nothing. With more it prints the mean difference ± its
standard error and the 95 % interval (Student's t), and names a winner only
when the interval excludes zero. A/A runs (no difference) measure the noise.

## Limits

- Gameplay found by draw count is a guess; the play clock is better, and
  needs a build with scripted input.
- The same seconds of two runs are not the same place in the game unless the
  input is scripted or replayed; without it, a run that stands in a menu and
  one that drives are both "gameplay".
- Frame lines sample about one second in five: a hitch in the other four
  shows only in the pacing line (where the build has it), and a hitch under
  5 s does not show as a gap.
- The run's length counts from the start: a slow boot means less gameplay.
- A title that relaunches itself starts a new `victory.exe`; the gate follows
  it while it stays in the gate's job (or its parent chain), but play.ps1
  records only the first one's exit code.
- `-NeedCommitMB` is from this PC's runs (the title's ~30 GB and what was
  left at the end); other settings (no ray tracing, another upscaler) may
  need less, as the log's lowest commit left will show.
- Screenshots are of whatever the window shows, menus included.
- The adapter check asks the newest `victory adapters` it finds when the
  build under test has none; an older build reads a numeric
  `VICTORY_D3D12_ADAPTER` as an index only, so `-Adapter 9070` with it makes
  no device (the no-device stop then ends the run). Pin by name.
- The stall stop needs the layer's hang line: `VICTORY_HANG_DUMP=0` (or a
  build without dumps) leaves only the frame gap in gate-report. A stall
  before the first frame begun is not reported by the layer either.
