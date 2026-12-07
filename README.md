# Vicity

*Vicity is the name of this project from December 2026 on; it was called ReVIctory
before. Only the name in the documentation changed: the programs are still
`victory*.exe`, the switches still start with `VICTORY_`, and everything the runtime
writes still goes to `%LOCALAPPDATA%\revictory`.*

A fork of [VIctory](https://github.com/Marvisak/VIctory), a compatibility layer that
runs an Xbox Series title natively on Windows from files you supply yourself. This
fork targets AMD RDNA 4 (Radeon RX 9070 XT). Its aim is **ray tracing at 40 to 60 fps
at 1440p on the Series X settings, never under 30 fps and without visible stutter**.
The first milestone, an average of 30 fps in every test scene, is reached in the
lighter scenes and not yet in the heaviest (see [Status](#status)).

> **This repository contains no game files, code or assets.** You need your own copy
> of the game. The project is not affiliated with or endorsed by the game's developer
> or publisher.

- [Status](#status)
- [Requirements](#requirements)
- [Quick start](#quick-start)
- [The launcher](#the-launcher)
- [Script options](#script-options)
- [PlayStation controllers](#playstation-controllers)
- [The portable scripts](#the-portable-scripts)
- [The in-game overlay](#the-in-game-overlay)
- [AMD FSR upscaling and frame generation](#amd-fsr-upscaling-and-frame-generation)
- [Streaming](#streaming)
- [Graphics memory](#graphics-memory)
- [Ray tracing](#ray-tracing)
- [Logs, profiles, captures and troubleshooting](#logs-profiles-captures-and-troubleshooting)
- [How it works](#how-it-works)
- [Documentation](#documentation)
- [Credits](#credits) · [License](#license)

---

## Status

*As of 2026-12-05.* Measured on one PC: Ryzen 7 9800X3D, 32 GB RAM, Radeon RX 9070 XT
(16 GB), game on an internal NVMe drive, a 60 Hz display. Release build, Series X
profile, **hardware ray tracing on**, 2560×1440 rendered and shown without upscaling
unless a row says otherwise, 60 fps cap. Each figure is the median of a 240 s run;
runs of the same build differ by about ±1 fps.

This describes the `rt-30fps` branch, where the work happens; `main` holds an older
state of the code.

| Scene | Settings | Frame rate | Frames over 50 ms |
|---|---|---|---|
| Chapter 3, standing | native 1440p | **30–31 fps** | 5–20 % |
| Chapter 3, standing | FSR 4 Quality | **32.7 fps** | 2–4 % |
| Chapter 3, walking | native 1440p | 32–33 fps | 10 % |
| Chapter 3, walking | FSR 4 Quality with frame generation | 33 fps made, about 60 pictures a second shown | |
| Chapter 3, standing | Series S profile | 32 fps | 0 % |
| Vice City at night, by the night club (the heaviest scene), standing | native 1440p | **25–27 fps** | 26–37 % |
| the same | FSR 4 Quality | 28.4 fps | 19 % |
| the same, played by hand for 30 minutes | native 1440p | median 26.6 fps, slow stretches at 10–22 fps | |

| | |
|---|---|
| Target | 40–60 fps at 1440p with ray tracing, never under 30 fps, few frames over 50 ms, about 20 GB of RAM |
| What limits it | In Chapter 3 the processor: about 400 ms of processor time per frame over all threads, 72 ms of it making descriptor tables for each draw. In the city the card: busy about 33 ms a frame at native 1440p |
| Translator threads | 6 are faster than 10 or 12 on this 8-core processor (26.8 against 25 fps in the city); 4 are 1.5 fps slower but leave only 1–2 % of frames over 50 ms |
| Ray tracing | Hardware ray tracing (DXR 1.1 ray queries) in place of the title's own builder and walk: about twice the frame rate of the software path |
| FSR | FSR 4 or 3.1 upscaling, and frame generation: about 60 pictures a second shown from about 30 made |
| Memory | Up to 30 GB committed after a long drive in the city (goal: about 20 GB of real RAM); the card's memory at 12.7 of 13.7 GB |
| Streaming | No freezes; textures and models keep up at normal speeds and catch up quickly at high speed |
| Shaders | Every shader the title uses translates |
| Audio | Music, effects, TV and phone-call speakers, reverb |

**Being built (December 2026):**

- *Table lists.* Translated shaders read their views through a list of slots instead
  of the title's own descriptor order, so the per-draw table work goes away (the
  design of [larp](#credits)). The runtime side is built and its audit matches today's
  path entry for entry; it is not yet cheaper and no shader reads lists yet.
- Frame generation: a HUD-free picture, async compute, smoother pacing.
- Memory: the streaming heap's size, tighter texture blocks, a budget for the card.
- Card time: streamed geometry copied once to the card, and a split of our own steps.

**Presets to start from** (launcher, see [The launcher](#the-launcher)): `walk-six`
(native 1440p, 6 translator threads), `walk-four` (4 threads, fewest long frames),
`walk-six-framegen` (FSR Quality with frame generation and the detailed stats
overlay), `walk-series-s`.

**Working well:** streaming without freezes, TV and phone audio, car lamps, lit
interiors and outdoor lighting without ray tracing (a stand-in for the title's
traced indirect light), no popping objects, the intro movie playing as it should.

**Known issues:**

- With ray tracing the frame rate is 30 fps or more only in the lighter scenes; the
  city at night runs at 25–27 fps with dips below 20.
- Long and short frames alternate (about 52 and 17 ms), which shows as judder without
  frame generation.
- Committed memory grows to about 30 GB in long sessions; with 32 GB of RAM a large
  page file is needed.
- A surface can still turn gray for a moment while its texture is swapped. Two fixes
  made this rarer (2026-11-29); not every cause is found.
- In some sessions trees and props vanish for single frames. One fault behind it is
  fixed; the flashes were still recorded after that, so the cause is not settled.
- Some cars and trucks lose their painted body at certain angles and look black. Being
  investigated.
- Frame generation can leave faint ghosts of moving things at low frame rates. FSR 4's
  ghosts less than 3.1's, but it is given a fixed camera in place of the game's.
- Interiors lit mainly by visible lamps can look slightly dimmer than intended
  (raise the lighting stand-in with `F7` or in the menu).
- The first run of a new build stutters until the driver has made its pipelines
  (see [Quick start](#quick-start), step 4).
- Mouths don't move with speech in cutscenes and conversations (blinks, brows and
  bodies do); being investigated.

## Requirements

- Windows 10 or 11, x64, a CPU with AVX2
- A Direct3D 12 GPU with shader model 6.6 and mesh shaders. Developed on an RX 9070 XT
  (16 GB); other GPUs may work but are not tested here.
- 32 GB of RAM at the very least; **64 GB recommended**
- [Rust](https://rustup.rs/) (the toolchain version is pinned in `rust-toolchain.toml`)
  and the MSVC build tools (Visual Studio Build Tools, "Desktop development with C++")
- Your own dump of the game

## Quick start

1. **Get the code.**

   ```powershell
   git clone https://codeberg.org/saka/vicity -b rt-30fps
   cd vicity
   copy victory.example.toml victory.toml
   ```

   Edit `victory.toml` and set `[paths].game_dir` to your game folder (the folder that
   holds `game_scarlett_master.exe`); steps 3 and 4 read the game's shaders from there.
   Everything the runtime writes goes to `%LOCALAPPDATA%\revictory` unless you set
   `cache_dir` or `data_dir` (keep them **outside** this folder).

2. **Build** (several minutes the first time, two or three after):

   ```powershell
   cargo build --locked --release -p victory
   ```

3. **Put `target\release\victory.exe` into the game's folder and start it.** Without
   arguments it opens [the launcher](#the-launcher), which needs nothing else next to
   it: the game is found there, and AMD's FidelityFX DLLs are inside the executable.

4. **Press Translate** (minutes; can be stopped and resumed), **then Warm used.** "Warm
   all" makes every pipeline ever recorded, about an hour the first time.

5. **Press Play.** Defaults: capped at 30 fps, the intro plays, the game's own upscaler.

**From the script instead**, with a `diag` build, which logs in detail and is what all
measurements are made with:

```powershell
cargo build --locked --profile diag -p victory --features diagnostics
.\scripts\play.ps1 -Shaders
.\scripts\play.ps1 -WarmAll
.\scripts\play.ps1 -Exe "C:\Games\GTA6\game_scarlett_master.exe" -Log
```

Use your own executable's path; `-Build release` plays the release build. The first
line printed names the `victory.exe` it runs.

Run either from a normal account window, not as administrator: the driver then keeps
its shader cache in the usual place.

Translate again only when the shader translator changes (the release notes or a commit
will say so). Warm again after a new build or a new GPU driver.

**Before playing,** close what holds the graphics card or a lot of memory (browsers
with many tabs, Discord or its hardware acceleration, AMD Chat, screen recorders):
Windows gives the game less video memory while they run. Each copy of the game commits
about 30 GB of memory, so make sure no earlier copy of `victory.exe` is still running.

## The launcher

`victory.exe` started without arguments opens a window that does what `scripts\play.ps1`
does, with the same settings (a test keeps the two alike). What is under the pointer is
explained at the bottom; `Enter` starts, `Tab` and `Space` go through a tab, `Q`/`E`
change tabs, `Esc` closes.

| Tab | What is in it |
|---|---|
| **Play** | The preset (or your own settings) with its note, what will run (click a line to change it), the checks before a start (display, build marker, measurement runs, shader cache, game), the last run (how long, median fps from its log, the log) and why a start was refused |
| **Picture** | Upscaler and profile, FSR version and output (4K or 1440p), frame generation and which FSR makes it, frame cap (30/40/60/uncapped), ray tracing (off, the game's own, hardware), borderless, Series X or S |
| **Controls** | Keyboard and mouse ([Controls](#controls)): click a row, then press a key or mouse button for it (right-click a row to add an extra key, middle-click to put its default back; `Esc` cancels, `Delete` keeps only the first key), mouse sensitivity, invert Y, mouse look, **Reset controls**. Saved at once |
| **PS5 PAD** | A DualSense or DualShock 4 ([PlayStation controllers](#playstation-controllers)): what each button does, the keyboard's keys for the same, and **Pad effects** (the PS5 build's adaptive triggers, light bar and haptics) |
| **Game & Tools** | Where the game is (found by itself if `victory.exe` is in its folder), what is done before each start (nothing, warm the pipelines used, or translate and warm), skip intro, record inputs; **Translate**, **Warm used**, **Warm all**; the logs, recordings and presets folders |
| **Advanced** | The fast renderer, streaming limits, software page table, extra GPU optimizations, in-place memory, worker threads (**As play.ps1** keeps its 12), the log, **Safe settings**, **Restore defaults**; the runtime build (`victory*.exe` next to the launcher or the game, or a path), the hardware ray tracing geometry budget, the rendering adapter, the display check, the coordination and recordings folders, extra settings (`VICTORY_NAME=value`, one a line; these win over the rest), **Save as preset** |

The window hides while the game runs and comes back with its exit code. The FSR profile
and version, frame generation and the cap are shared with the menu in the game (`F1`);
the rest is kept in `%LOCALAPPDATA%\revictory\launcher.txt`. All other commands
(`victory run`, `shaders`, `warm`, ...) work as before. Settings left over in the
environment are not passed on, as with the script.

**Hardware ray tracing** is what `play-mission.ps1 -Rt hw` (and `play.ps1 -HwRtFull`)
sets: `VICTORY_HW_RT=1` with `VICTORY_POOL_GIVE_BACK=2`, `VICTORY_ALLOCATOR_POOL=1`,
`VICTORY_DSTORAGE_IO=direct`, `VICTORY_PLACED_FORWARD=1`, `VICTORY_CARD_STEPS_FORWARD=1`.
The **display check** refuses a start where the adapter that renders does not own the
desktop's main screen (a run like that froze a PC); **Start anyway** passes over it after
one more question. With a **coordination folder** (the measurement scripts', e.g.
`D:\victory-runs`) a start is refused while `build-ok` is there, makes `stop` and waits
(with Cancel) while a game or measurement process runs, and holds `user-playing` until
the game has ended.

**Presets** are `key=value` files in `%LOCALAPPDATA%\revictory\presets` (`*.txt`): any key
of `launcher.txt` and the menu's (`fsr_profile`, `fsr_version`, `fsr_framegen`,
`frame_interval_ms`, or `cap=30|40|60|off`), with `name=` and `note=`. A key a preset does
not name takes the default, not what the launcher has; where the game is stays yours
unless it names `exe`. Keys the launcher does not know are reported and left out.
Changing something after choosing a preset applies to that start only and is shown as a
change; the preset's file and your own settings stay as they are.

```
victory launcher --preset walk-hw            # the window, with the preset chosen
victory launcher --preset walk-hw --start    # ... and started at once (checks as usual)
victory launcher --preset walk-hw --print    # the runtime, its arguments and every VICTORY_ setting, sorted
```

`--preset` takes a file's path, a file in the presets folder (with or without `.txt`) or
a preset's `name=`.

## Controls

The game sees one Xbox pad. A controller drives it, and so do the keyboard and mouse,
always, with the game's own pad layout on foot put on PC keys:

| Pad (on foot) | Keys |
|---|---|
| Left stick (move) | `W` `A` `S` `D` |
| Right stick (look) | the mouse, or `I` `J` `K` `L` |
| A (jump / climb) | `Space`, `Enter` |
| B (crouch) | `C`, `Left Ctrl`, `Backspace` |
| X (melee) | `R` |
| Y (interact) | `E` |
| LB (holster) / RB (cover) | `Tab` / `Q` |
| LT (aim) / RT (shoot) | right / left mouse button |
| L3 (run) / R3 (look behind) | `Left Shift` / middle mouse button, `V` |
| View (map) / Menu (pause) | `M` / `Esc` |
| D-pad | arrow keys |

`Enter` and `Backspace` are there for the game's menus (confirm, back). **Mouse look:** click
(left, right or middle) in the game's window and the mouse turns the camera: the cursor hides and
stays in the window, and that click presses nothing. `Esc` (or a key bound to Menu), `F1` (the
overlay's menu), `Alt`+`Tab` or any other window in front gives the cursor back; click again to go
on. The mouse buttons only count while mouse look has the cursor.

The launcher's **Controls** tab changes them; they are kept in
`%LOCALAPPDATA%\revictory\controls.txt`, which the game reads when it starts (also
without the launcher; `VICTORY_CONTROLS` names another file). One line per pad input,
up to three keys with `,` between, an empty value for none, `#` for comments; lines it
does not know are left as they are:

```text
a=Space,Enter
b=C,LCtrl,Backspace
rt=Mouse1
move_up=W
mouse_sens=1.0
invert_y=0
mouse_look=1
```

Names: `a b x y lb rb lt rt l3 r3 view menu up down left right`, `move_up/down/left/right`,
`look_up/down/left/right`; a name missing keeps its default. Keys: letters, digits, `F2`-`F12`
(`F1` opens the overlay's menu and cannot be bound; `F3`, `F6`-`F9`, `F11` and `F12` can do
things of ours too), `Space Enter Esc Tab Backspace`, `Shift LShift RShift Ctrl LCtrl RCtrl
Alt LAlt RAlt CapsLock`, `Up Down Left Right Insert Delete Home End PgUp PgDn`,
`Numpad0`-`Numpad9`, `Grave Minus Equals LBracket RBracket Backslash Semicolon Apostrophe
Comma Period Slash`, `Mouse1`-`Mouse5` (left, right, middle, back, forward). A key that is no
key name keeps that binding's default (the log says so). `mouse_sens` is 0.1 to 5 (1 as
before there was a setting). `mouse_look=0` leaves the cursor alone; the mouse buttons then
count from clicks in the window.

## Script options

`scripts\play.ps1` sets everything the fork is played with. By default it turns on
`-Fast`, `-Stream` and `-SoftPages` and caps the title at 30 fps, or at what the menu in
the game was set to last.

| Option | What it does |
|---|---|
| `-Exe <path>` | The game's executable (needed to play) |
| `-Log` | Writes the log to `%LOCALAPPDATA%\revictory\logs\play-<time>….log` |
| `-Safe` | Without the newer, faster ways: the first thing to try when something is wrong |
| `-NoSoftPages` | The 2026-11-27 11:55 streaming path instead of the software page table ([Streaming](#streaming)) |
| `-NoFast`, `-NoStream` | Leave out the renderer switches or the raised streaming limits |
| `-RayTracing` | The title's own ray-traced lighting ([Ray tracing](#ray-tracing)) |
| `-Fsr3 nativeaa\|quality\|balanced\|performance` | AMD's PC FSR 3.1 upscaler ([FSR](#amd-fsr-upscaling-and-frame-generation)); `native` is `nativeaa` |
| `-Fsr4K <profile> -FsrVersion 4` | The highest FSR 4.x the card is offered |
| `-Output 2560x1440` | With `-Fsr3`/`-Fsr4K`: FSR upscales to 1440p, the swap chain's size (default `3840x2160`) |
| `-FrameGen` | With `-Fsr3`/`-Fsr4K`: AMD's FSR frame generation |
| `-Borderless` | Window without a frame over a whole monitor of the rendering adapter, at its size; the picture at its own size in the middle (black sides on a larger screen, pixel for pixel on one of its size) |
| `-Tearing` | Frames shown when presented, not at the next refresh (for a variable-refresh screen; `VICTORY_TEARING=1`) |
| `-DualSense` | DualSense: the PS5 build's light bar, adaptive triggers and haptics ([PlayStation controllers](#playstation-controllers)) |
| `-DualShock` | DualShock 4: the PS5 build's light bar colours |
| `-Build release` | Runs `target\release\victory.exe` instead of `target\diag` |
| `-Victory <path>` | Runs another `victory.exe` with the same settings (to compare builds) |
| `-Shaders`, `-Warm`, `-WarmAll` | Prepare shaders and pipelines instead of playing ([Quick start](#quick-start)) |
| `-StreamLog` | Also logs every streaming request |
| `-More @{ NAME = 'value' }` | Any other setting. Settings left over in the terminal are cleared, so use this for them. |

Useful settings for `-More`:

| Setting | What it does |
|---|---|
| `VICTORY_FRAME_INTERVAL_MS = '0'` | Uncapped (`'16.667'` caps at 60); also live in the menu, which keeps it for later runs |
| `VICTORY_FRAMEGEN_VERSION = '3'` | Frame generation by FSR 3.1 instead of FSR 4 |
| `VICTORY_FRAMEGEN_CAMERA = '0'`, `VICTORY_FRAMEGEN_CUTS = '0'` | Frame generation with the fixed camera of before, or without its own camera cut detection (both on by default; see "Frame generation" below) |
| `VICTORY_FRAMEGEN_PACING = 'b'` | AMD's "tuning set B" for frame generation's pacing (default: AMD's own defaults; more values below) |
| `VICTORY_FSR_SHARPNESS = '0.5'` | FSR's sharpening, 0 (off) to 1, in place of the title's (unset: the title's) |
| `VICTORY_FSR_DEBUG = '1'` | FSR's debug checking, the SDK's messages in the log, and a "dispatch settings" line every 300 upscalings; `'2'` also draws FSR's debug view |
| `VICTORY_TEARING = '1'` | As `-Tearing` (default `0`) |
| `VICTORY_TEXTURES_AT_ONCE = '0'`, `VICTORY_MOVED_LEVELS = '0'`, `VICTORY_SWEEP_FIRST = '0'` | Turn off the fixes of 2026-11-29 (gray textures, late scene data), to compare |
| `VICTORY_SUBMIT_PREP = '1'` | Experimental: work prepared when the title submits it. No gain measured yet |
| `VICTORY_AMBIENT = '0'` | Turns off the lighting stand-in (the title's own indirect light only) |
| `VICTORY_REFLECT_STANDIN = '0'` | Turns off the reflection stand-in |
| `VICTORY_STARTUP_CARD = '1'` | Shows the startup progress card (off by default) |
| `VICTORY_CONTROLS = 'D:\keys.txt'` | Another [controls](#controls) file than `%LOCALAPPDATA%\revictory\controls.txt`. `VICTORY_MOUSE_SENS = '1.5'` and `VICTORY_MOUSE_INVERT_Y = '1'` go over its mouse settings. (`VICTORY_KBM_GTA` is no longer needed: the PC layout and mouse look are always on) |
| `VICTORY_D3D12_ADAPTER = 'NVIDIA'` | Picks a GPU by index or part of its name (hybrid-graphics PCs); a number that is no adapter's index is read as part of a name (`'9070'`). `victory adapters` lists them, the one a run would take, and which owns the desktop's output: render on the adapter your display is connected to ([docs/gate.md](docs/gate.md)) |
| `VICTORY_INPUT_RECORD = 'D:\runs\pad.txt'`, `VICTORY_INPUT_PLAY = 'D:\runs\pad.txt'` | Records the pad the title is given, or plays such a recording back; `F12` stops playing ([docs/input-scripts.md](docs/input-scripts.md)) |
| `VICTORY_INPUT_SCRIPT = '5: START; [play]; 2-5: LS=0,1'` | A timed script (or its file): times from the first present, or after `[play]` from when gameplay is first drawn |
| `VICTORY_INPUT_AUTOADVANCE = 'A,3'` | Taps the button every 3 s until gameplay is drawn, to get through the start screens (`VICTORY_INPUT_PLAY_DRAWS` sets what counts as gameplay) |

Every `VICTORY_…` setting is described in a comment where the code reads it.

## PlayStation controllers

A DualSense, DualSense Edge or DualShock 4 (USB or Bluetooth) works without Steam
Input or DS4Windows: pads XInput does not list are read over HID and fill the slots
XInput leaves empty, with rumble. Other HID gamepads are read too (`VICTORY_PAD_BUTTONS`
names a different button order: twelve HID button numbers for A, B, X, Y, LB, RB, LT, RT,
View, Menu, LS, RS).

`-DualSense` (`VICTORY_DUALSENSE = '1'`) adds what the title's PS5 build does with the pad:

- **Adaptive triggers**: weapon resistance, feedback, vibration and the R2 throttle notch
  in vehicles, as the PS5 build sends them;
- **Light bar**: its colours (police lights and the like);
- **Haptics**: the title's `PadHaptics` sounds on the controller's actuators, through
  its USB audio endpoint ("Speakers (DualSense Wireless Controller)"). Haptics need USB;
  the triggers and light bar work on Bluetooth too;
- **Rumble curve**: single-strength rumble split between the motors as on the PS5.

`-DualShock` (`VICTORY_DUALSHOCK = '1'`) shows the light bar colours on a DualShock 4.

In the launcher both are **Pad effects** on the **PS5 PAD** tab (Off, DualSense,
DualShock 4). That tab also draws the pad with what each button does on foot and the
keyboard's keys for the same (a click on a row changes them on the Controls tab). The
touchpad's click opens the map like Create; the PS and mute buttons do nothing. The
launcher passes only its own settings to the game, so the other settings below go in its
extra settings (Advanced tab), not in the shell.

| Setting | What it does |
|---|---|
| `VICTORY_HAPTICS_GAIN_DB = '8'` | Haptics level in dB (default 8) |
| `VICTORY_RUMBLE_GAIN = '2'` | Motor level multiplier for HID-read Sony pads (0.5 to 8, default 2) |
| `VICTORY_DUALSENSE_RUMBLE = '0'` | Leaves the HID pad's motors alone |
| `VICTORY_PAD_EFFECTS_LOG = '1'` / `VICTORY_HAPTICS_LOG = '1'` | Logs the title's pad effects / the haptics stream |

The hooks check the title's code before patching it and log a warning and stay off on
a build they do not recognise. Ported from
[VIctory xmem](https://github.com/lobomfz/VIctory-xmem), where it runs under Wine on Linux;
here the controller is reached through Windows' HID API.

## The portable scripts

`scripts\portable` is the older way without the source code (the launcher in
`victory.exe` does all of it): put `victory.exe` and the three `victory-*.cmd` files next to the game's executable.

| File | Use |
|---|---|
| `victory-play.cmd` | Starts the game with the same defaults as `play.ps1`. Add words in any order: `fsr3` (or `fsr4`), `balanced`/`performance`, `framegen`, `borderless`, `raytracing`, `nosoftpages` |
| `victory-shaders.cmd` | Translates the shaders and makes the pipelines ahead |
| `victory-settings.cmd` | The settings both use; also where the FSR DLL folder is set |

Logs go to `victory-logs\` next to the game.

## The in-game overlay

**`F3`** steps through the statistics in the top left: off, the fps counter, the
detailed statistics, the full panel. A run starts with the one the launcher's
statistics choice (or `VICTORY_HUD=off|counter|detail|panel`) names.

- *Counter:* the frame rate.
- *Detailed statistics:* frame rate with the rate shown on the display, frame time, the
  1 % and 0.1 % lows, GPU busy, RAM, the card's memory against its budget, and where
  the memory is (textures, targets, texture blocks' free space, ray tracing structures,
  title buffer copies, descriptor heaps), with the count of pipelines.
- *Panel:* frame rate, frame time (with the p90 and the longest), GPU busy, the submit
  thread's time, graphics memory (amber past the point where new textures stop, so
  above 93% by default), late command lists and, while there are any, pipelines being
  compiled.

**`F1`** opens the menu; `F1` or `Esc` closes it. While it is open the game gets no input
and the cursor shows. `Q` and `E` change tabs. The panel at the right describes the
setting in focus.

| Tab | What is in it |
|---|---|
| **Performance** | Frame rate and its history, the frame's steps, command translators, CPU, video memory and RAM, the texture queue, pipelines and caches |
| **Game Settings** | Upscaling and frame generation, then the game's own quality levels |
| **Lighting** | The indirect light stand-in, crease shading and indoor reflections. `F6`/`F7` lower or raise the light, `F8` turns crease shading on or off, `F9` goes back to the run's start |
| **Runtime** | Frame pacing (with 30, 40, 60 fps and uncapped buttons), texture, pipeline and overlay switches, and the run's `VICTORY_…` variables |
| **Tools** | Write the counters or the video memory breakdown to the log, save the pipeline library and, in a diag build started with `VICTORY_RECORD`, capture a frame |
| **Cheats** | Only once turned on, see below |

**Game Settings.** Change one or more quality levels, then press **Apply**; **Revert**
drops changes not applied yet and **Restore all** goes back to the run's start. The game
takes them when its own settings update runs, which in play it may not do for a long
time: **Force apply** shows while a change waits.

**Cheats** (story mode). Turn the tab on under Runtime → Overlay & Interface → "Cheats
tab", or with `VICTORY_CHEATS=1`: heal, god mode, about $100,000, the wanted level,
vehicle repair, weather, time of day and eight of the game's dormant cheat vehicles
(numbered: their names are not in its code). Each calls the game's own function, whose
code is compared first; one that differs is shown as unavailable. God mode refills
health, so a hit that kills at once still kills. Armour and infinite ammo are not
offered. *No cheat has been confirmed to work in a logged run yet (2026-11-28).*

Menu choices are saved in `%LOCALAPPDATA%\revictory\overlay.txt`.

## AMD FSR upscaling and frame generation

The game's own upscaler is used by default. AMD's PC FidelityFX can replace it, and
can also make a frame between each two of the game's (frame generation).

**The DLLs** come with the repository in `bin\fidelityfx-2.4.0`, from AMD's
[FidelityFX SDK 2.4.0](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/tree/v2.4.0/Kits/FidelityFX/signedbin)
(`Kits/FidelityFX/signedbin`, MIT licence):

- `amd_fidelityfx_loader_dx12.dll`
- `amd_fidelityfx_upscaler_dx12.dll`
- `amd_fidelityfx_framegeneration_dx12.dll` (frame generation)

`play.ps1` uses that folder by itself, and `victory.exe` has copies in it, which the
launcher writes to `%LOCALAPPDATA%\revictory\fidelityfx-2.4.0`. To use others, name
their folder with `VICTORY_FIDELITYFX_DIR` or `fidelityfx_dir` in `victory.toml` (either
one wins), or put them into a `fidelityfx` folder next to `victory.exe`. The portable
scripts set the folder in `victory-settings.cmd`.

**Choose a profile** in the launcher, or with the script:

```powershell
.\scripts\play.ps1 -Exe <exe> -Log -Fsr3 quality
.\scripts\play.ps1 -Exe <exe> -Log -Fsr3 quality -FrameGen
.\scripts\play.ps1 -Exe <exe> -Log -Fsr4K nativeaa -FsrVersion 4 -Output 2560x1440 -Borderless -Tearing
```

| Profile | The game renders (4K output) | The game renders (`-Output 2560x1440`) |
|---|---|---|
| `nativeaa` | 3840×2160 | 2560×1440 |
| `quality` | 2560×1440 | 1706×960 |
| `balanced` | 2258×1270 | 1505×847 |
| `performance` | 1920×1080 | 1280×720 |

The output is 3840×2160 by default, as on the console. With `-Output 2560x1440`
(`VICTORY_OUTPUT`) FSR upscales to 1440p and the swap chain is 1440p: the game is given
Series S's video settings for it (its menus drawn at 4K and scaled, as Series S does for
its 1080p output; with Series X's the HUD comes out 1.5 times too big), and the display
mode it is told stays 3840×2160. Only these two sizes are taken with the PC upscaler. The
game may keep the size in its saved settings: back them up before trying it.

**Version:** `-Fsr3` uses the newest FSR 3.1 the DLL offers, even on a card with FSR 4.
`-Fsr4K <profile> -FsrVersion 4` uses the highest FSR 4.x offered for the card (the
driver's own included), FSR 3.1 otherwise. The log's "selected PC upscaler" line names
what was offered and what was taken.

**What changes while playing** (`F1` → Game Settings, and Runtime for the cap), in a run
started with the PC upscaler:

| Setting | Changes |
|---|---|
| Frame generation on or off | At once |
| FSR 3.1 or 4 | At once, with a short hitch; about 350 MB more while both exist |
| Frame cap | At once, the game's own limiter and time step with it; kept for later runs |
| Profile, or the upscaler on or off | At the next start: the game sizes its textures by it when it starts |

What the menu saves applies to the next start unless the script names something else
(`-Fsr3`, `-Fsr4K`). To go back to the game's own upscaler, choose it in the launcher or
delete the `fsr_` lines in `%LOCALAPPDATA%\revictory\overlay.txt`. The live FSR version
and cap are new (2026-11-29) and little tested.

**Graphics memory:** about 0.65 GB more was measured with `quality` and frame generation.
It is counted in the budget by itself. On a 16 GB card, watch the overlay's memory line;
Windows' budget shrinks while other programs hold the card.

**Frame rate:** a lower profile frees up the card. Where the processor is the limit, as it
is in most busy places now, the frame rate stays the same.

**Frame generation:**

- Needs `-Fsr3` or `-Fsr4K` (it takes the PC upscaler's depth and motion vectors) and the
  frame-generation DLL; without the DLL the log names the file and the run only upscales.
- Made by FSR 4 where the card has it, otherwise by 3.1 (`VICTORY_FRAMEGEN_VERSION=3`:
  always). `VICTORY_FRAMEGEN_DEBUG=1` shows AMD's debug view; `2` shows marks where
  its history starts anew (camera cuts), tear lines and pacing lines instead (FSR 4 has no
  debug view).
- The game's HUD is kept out of interpolation (`VICTORY_FRAMEGEN_HUDLESS`, on), so text
  and the minimap don't smear.
- FSR 4 is given the game's camera (position and direction), read from the game's
  velocity pass each frame, and a meters scale of 1 (`VICTORY_FRAMEGEN_CAMERA`, on; `0`:
  the fixed camera of before). A frame where the camera jumps (more than
  `VICTORY_FRAMEGEN_CUT_METERS`, default 2, plus 80 m/s of movement; or a turn of more than
  `VICTORY_FRAMEGEN_CUT_DEGREES`, default 30, plus 360°/s; or the field of view changing
  by more than a quarter) restarts frame generation's history, so no frame is made from
  the two sides of a cut (`VICTORY_FRAMEGEN_CUTS`, on; `0`: only the game's own resets).
  The log says each cut ("camera cut, history reset", the first 300).
- `VICTORY_FRAMEGEN_PACING` tunes how FFX's swap chain paces the frames; unset it is
  AMD's default. `b` is AMD's "tuning set B" (safety margin 0.01 ms, variance factor 0.3),
  for a frame rate that stays low after a heavy scene. After it, comma separated:
  `safety_margin_ms=<ms>`, `variance=<0..1>`, `hybrid_spin=1` (the pacing sleeps
  instead of spinning; `hybrid_spin_time=<n>` sets how long it still spins),
  `fence_wait=1` (it waits on the card's fence instead of spinning). Example:
  `-More @{ VICTORY_FRAMEGEN_PACING = 'b,fence_wait=1' }`. The log says the values once.
- Every 10 seconds the "frame generation: N of M frames generated" line also says the
  time per real frame in the prepare pass, the configuration, the HUD-less copy and the
  present (and in the generation inside it), how many presents took more than 2 ms,
  and where the camera came from.
- It adds about one frame of latency.
- For even pacing, cap the game at half the display's refresh, e.g.
  `-More @{ VICTORY_FRAME_INTERVAL_MS = '16.667' }` on 120 Hz (the default cap is 30).
- The overlay shows presented frames and, below them, the game's real frames.

## Streaming

Two streaming implementations are built in, chosen once at start
([docs/streaming-paths.md](docs/streaming-paths.md)):

- **Software page table (default).** On the console the title remaps 64 KiB memory
  pages while it streams. Doing that with Windows calls cost up to 2 ms per page and
  caused the freezes. This path keeps the remaps in a table of its own and maps a page
  only when it is touched. One rule keeps every GPU copy and texture in step with what
  the pages hold; it is written down in
  [docs/xbox-api-notes.md](docs/xbox-api-notes.md) ("The soft page table's invariant").
  Streaming requests are also served oldest batch first, which matches the order the
  title retires them in.
- **11:55 path (`-NoSoftPages`).** The streaming code of the 2026-11-27 11:55 build,
  which also streamed well without the table. It is kept as a fallback.

## Graphics memory

The layer keeps a GPU copy of what the title streams in, so the card can fill up. The
policy ([docs/xbox-api-notes.md](docs/xbox-api-notes.md), residency section):

1. **Evict above 85%** of the budget Windows reports, **load up to 93%**, and react when
   that budget changes. The gap is what lets textures load while others are let go
   (`VICTORY_VRAM_GAP`; `0`: both at 90%).
2. **Fewer detail levels** for new textures above 89%. Full detail returns once there
   is room again.
3. **Small textures are still made** when the card is full, in the gaps of existing
   texture blocks.
4. **Idle textures are evicted** before anything is refused, and half-empty texture
   blocks are repacked so whole blocks can be released.
5. **A slot never shows another texture's data, nor black.** It shows a neutral gray
   until its own texture is ready (`VICTORY_WAIT_STANDIN`; textures of numbers rather
   than colors, such as depths and heights, read zero).

Other programs using the GPU (browsers, chat apps) take from the same budget. Closing
them gives the game more room.

## Ray tracing

There are two ways to run the title's ray-traced lighting, reflections and global
illumination:

- **Hardware ray tracing** (the launcher's ray tracing choice "hardware", or
  `VICTORY_HW_RT=1`): the layer builds DXR 1.1 acceleration structures on the card
  from the title's geometry and the translated shaders trace with ray queries. This is
  what the figures under [Status](#status) were measured with: 25–33 fps at native
  1440p on an RX 9070 XT, depending on the scene.
- **The title's own structures** (`-RayTracing` alone): the console's acceleration
  structures are rebuilt and walked by the translated shaders
  ([docs/fork-ray-tracing.md](docs/fork-ray-tracing.md),
  [docs/ray-tracing-cost.md](docs/ray-tracing-cost.md)). It runs at about half the frame
  rate of the hardware path and is kept for comparison.

Without it, a stand-in fills in the indirect light and reflections the title would
trace (`VICTORY_AMBIENT`, `VICTORY_REFLECT_STANDIN`):

- it leaves light alone where the game already got it right, such as outdoor sky light;
- it fills in where the game's result is missing, such as dark interiors;
- a few bright lights cannot pump the whole scene.

## Logs, profiles, captures and troubleshooting

| What | Where |
|---|---|
| Run logs (`-Log`) | `%LOCALAPPDATA%\revictory\logs\play-*.log` |
| The runtime's crash records | `%LOCALAPPDATA%\revictory\data\<title id>\crashes.log` |
| The runtime's minidumps (every thread; on a crash, and after 20 s without a frame: `VICTORY_HANG_DUMP`, `VICTORY_DUMP=0\|full`) | `%LOCALAPPDATA%\revictory\data\<title id>\dumps\` |
| Menu settings | `%LOCALAPPDATA%\revictory\overlay.txt` |
| Shader and pipeline caches | `cache_dir` in `victory.toml` (default `%LOCALAPPDATA%\revictory\cache`) |

**Collect a support bundle on Windows.** Double-click `scripts\support-bundle.cmd` or run
`.\scripts\support-bundle.ps1`. The command prints the exact path of a fresh ZIP in
`%LOCALAPPDATA%\revictory\support`. Open the ZIP locally and read every entry before
choosing what to share. Nothing is uploaded.

The collector takes the latest standard play log and the most recently modified
`crashes.log` across eight-digit title folders. They may describe different sessions.
It reads the last 256 KiB of each, dropping the first partial line on truncation.
Dumps, captures and game files are excluded. For a custom crash directory set
`-DataDir` to the configured data directory (`VICTORY_DATA_DIR` is honored).
Pass `-VictoryExe 'D:\path\to\victory.exe'` to include the runtime's SHA-256 build
fingerprint (also accepts `vicity.exe`, maximum 512 MiB). The executable itself stays
on disk. Use absolute local drive paths. The collector refuses linked paths and
repository output. It requires UTF-8 log tails and rejects binary-looking control
characters, so some otherwise readable logs may be reported as unreadable.

`summary.json` records the schema version, collection time, CPU, physical RAM, Windows
and graphics adapter/driver details, selected saved overlay settings and log inclusion
status, source modification times in UTC and truncation flags. Unavailable hardware queries give empty arrays. Saved settings may differ
from launch overrides. Common Windows, Wine and Linux profile path components are
masked in log text. Other paths, account names, network addresses, identifiers and
free-form messages can remain. If needed, extract the ZIP, edit or remove entries,
then share only the reviewed copies.

The collection and redaction design draws on vanya890's
[Larp #1284](https://github.com/larpcity/larp/pull/1284) and RussianSanta12's
[Larp #2576](https://github.com/larpcity/larp/pull/2576).

**Something is wrong:**

1. Try `-Safe`.
2. Try `-NoSoftPages`.
3. Delete `overlay.txt` to drop saved menu choices.
4. Keep the log; it names the setting behind most lines.

**Clearing the shader cache is not needed.** Translations are stored per translator
version and settings, so an old build never picks up a new build's shaders or the
other way round.

**Frame captures** for the replayer ([docs/replay.md](docs/replay.md)):

1. Delete any old `D:\victory-captures\go`. Clear out old `capture-<n>` folders now, not
   while the game runs: each run makes its folder at launch and records shaders into it.
2. Launch with `-More @{ VICTORY_RECORD = 'D:\victory-captures'; VICTORY_RECORD_FRAMES = '1' }`.
3. When the moment is on screen, run `New-Item D:\victory-captures\go` (or press the button
   in the menu's Tools tab; either way delete `go` before the next launch). The game pauses
   a few seconds while it writes about 7 GB. In a cutscene it can take about 3 s longer to
   start (it waits up to 100 frames for one whose lists were all recorded).

`victory replay <folder> --pixel x,y` then traces any pixel back through every draw.
This found the car-lamp flicker and the black walls.

**Frame recordings** (diag builds), for what shows for a frame only: `F11` starts one and
`F11` again ends it. It is written to `%LOCALAPPDATA%\revictory\captures` with each frame's
picture, what ran in it and what happened meanwhile. `VICTORY_REC_GB` sets how much memory
it may hold (4).

**Profiles:** `-More @{ VICTORY_PROFILE = '<from s>,<to s>,<ms>,<file>' }` samples the
busiest threads' stacks, in a release build too (there every sample's frame phase is 0).
Keep the `victory.pdb` from the same build to read it.

## How it works

The layer loads the title's executable, answers its system calls (Xbox OS, Xbox Live
offline, DirectStorage, audio) and translates its graphics:

- **Console D3D12.X becomes PC Direct3D 12** (`crates/victory-gpu`). The title's command
  lists are written down on its own threads and translated by threads of ours (twelve by
  default; six measured fastest on an 8-core processor).
  A submit thread joins the title's submissions, copies what the CPU changed in shared
  memory to the card, and brings back what shaders wrote.
- **RDNA 2 shaders become DXIL** (`crates/victory-shader`), ahead of time and into a
  versioned cache.
- **Load-time patches** (`crates/victory-loader`), each byte-checked against the
  title's code and switchable: larger constant and streaming rings, the descriptor
  writes reported to us, the frame-rate setting, the settings menu.
- **Runtime services** (`crates/victory-hle`): memory and page mapping, DirectStorage,
  audio DSP, input, saves.
- **The Xbox GDK** headers installed locally were used as the reference for the
  console's API. Every constant, structure and function slot was compared against it,
  and the results are recorded in [docs/xbox-api-notes.md](docs/xbox-api-notes.md).
  Nothing from the GDK is in this repository.

## Documentation

| File | About |
|---|---|
| [docs/architecture.md](docs/architecture.md) | How the crates fit together |
| [docs/streaming-paths.md](docs/streaming-paths.md) | The two streaming paths |
| [docs/xbox-api-notes.md](docs/xbox-api-notes.md) | The GDK audits; the soft page table's invariant; residency |
| [docs/replay.md](docs/replay.md) | Recording and replaying a frame |
| [docs/input-scripts.md](docs/input-scripts.md) | Recorded, replayed and scripted pad input for unattended runs |
| [docs/card-time.md](docs/card-time.md) | Where the GPU's time goes |
| [docs/fork-ray-tracing.md](docs/fork-ray-tracing.md), [docs/ray-tracing-cost.md](docs/ray-tracing-cost.md) | Ray tracing and the lighting stand-in |
| [docs/title-patch-candidates.md](docs/title-patch-candidates.md) | Title-side patches: done, measured, candidates |
| [docs/title-menus.md](docs/title-menus.md) | The title's menus and settings |
| [docs/shader-status.md](docs/shader-status.md) | Shader translation census |
| [docs/findings.md](docs/findings.md) | What was learned on the RX 7900 XTX fork this one came from |
| [docs/README-fxceless.md](docs/README-fxceless.md) | Upstream commands and debugging switches |
| [docs/asset-policy.md](docs/asset-policy.md) | What may and may not be in the repository |

## Credits

This is a tree of other people's work with more on top. The history is kept, and
commits taken from elsewhere name the commit and its author.

- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and its contributors:
  the loader, the runtime services, the Direct3D 12 back end and the shader recompiler.
- **[fxceless/victory-fork](https://github.com/fxceless/victory-fork)**: the fork this
  line started from, and the people whose pull requests it carries.
- **VIctory on an RX 7900 XTX**: the porting approach, renderer patches and much of the
  submit pipeline this fork builds on.
- **[DexNom/VIctory](https://github.com/DexNom/VIctory)**: ray tracing fixes, cube
  gradients, sparse textures, the title profile and the PC FidelityFX bridge.
- **[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)**: the
  ambient light idea, pipeline workers, and work by romainhedouin.
- **[FQY55kai/ZJOU-VICTORY](https://github.com/FQY55kai/ZJOU-VICTORY)**.
- **[myokex/victory-amd](https://github.com/myokex/victory-amd)**: the guard over every
  view of a page (with Spexivus, joroyt and tightfall), and Joshua Odom's reads into
  title memory.
- **Geckomacabre** and **cxy0072019-sketch**: the texture read-back.
- **[XCL](https://github.com/ivall/xcl)** (GPL-2.0-only) was read for how the same title
  behaves under another layer; no code of it is here.
- **[ReTerryDavis/ReVIctory](https://github.com/ReTerryDavis/ReVIctory)** and the
  people behind its pull requests: the tree this one was forked from; fixes are still
  taken from it (the console-instruction race, the upload scan, the pipeline library
  per adapter, the in-place copy fix, the present release).

**Projects this one learned from.** Their code is not all here, but their ideas and
measurements shaped the work:

- **larp** (the "CNF" build) and its AMD forks,
  **[gamingwithhomie/larp](https://github.com/gamingwithhomie/larp)** and
  **[iceboerg00/larp-amd](https://github.com/iceboerg00/larp-amd)** (GPL-3.0-or-later):
  the table-list descriptor design, classing the title's buffers at their creation
  call, the frame-rate setting, the detailed statistics panel; the forks' AMD fixes
  were read for what applies to RDNA 4.
- **[lobomfz/VIctory-xmem](https://github.com/lobomfz/VIctory-xmem)** and its
  contributors: memory work, the sweep that runs behind flights, FSR on the Series S
  profile, and many measurements on AMD cards.
- **[eikkapine/jaxe](https://github.com/eikkapine/jaxe)**: compared against on the same
  PC, scene by scene.
- **mandy**, another line of the same family: read for comparison.

This fork's changes were made with [Claude Code](https://claude.com/claude-code).

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE); the one file that is not covered
is named in [docs/asset-policy.md](docs/asset-policy.md).
