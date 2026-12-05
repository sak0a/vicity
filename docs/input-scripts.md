# Scripted input

Runs can be driven with nobody at the PC: the pad the title is given can be
recorded, played back, written by hand, or tapped through the boot screens.
All of it is off unless one of these is set (`-More @{ ... }` in
`scripts\play.ps1`, or the launcher's **More** box). The code is in
`crates/victory-hle/src/modules/gameinput/script.rs`.

| Setting | What it does |
|---|---|
| `VICTORY_INPUT_RECORD = '<file>'` | Writes the pad the title is given (host pads and the keyboard's stand-in merged), a line per change, flushed per line. The file is replaced; it may not be inside the source tree |
| `VICTORY_INPUT_PLAY = '<file>'` | Plays such a recording back |
| `VICTORY_INPUT_SCRIPT = '<file or script>'` | Plays a timed script: the file if there is one by that name, else the value itself |
| `VICTORY_INPUT_AUTOADVANCE = '<button>[,<period s>]'` | Taps the button for 0.3 s each period (default 3 s, at least 1) while in the menu phase |
| `VICTORY_INPUT_PLAY_DRAWS = '<n>'` | Draws a frame, less the work dropped a frame, from which a frame counts as gameplay (default 1000) |

They combine: a replay and a script are played together, and recording a run
that replays writes what the title was given.

`scripts\gate.ps1` sets the first three with `-InputPlay`, `-InputScript`
and `-AutoAdvance` and records the SHA-256 of what is played, so runs that
played other input are not compared ([gate.md](gate.md)). Where running
scripts is disabled, start either script as
`powershell -ExecutionPolicy Bypass -File .\scripts\play.ps1 ...`.

## The two clocks

Loading takes longer in some runs than in others, so every time is counted
from the start of a phase:

- **menu**: from the title's first present (boot screens, intro movies,
  menus, loading). Nothing plays before it.
- **play**: from when the title has drawn its world for 2 s: the draws the
  host ran less the work it dropped (draws, mesh dispatches and dispatches
  without a host pipeline yet), a frame, averaged over half-second windows,
  at or above `VICTORY_INPUT_PLAY_DRAWS`. A frame whose pipelines are still
  being made drops about as much as it draws (1,920 run and 1,919 dropped
  in one run) and is not the world yet. A window without a present (a
  stall) neither starts nor breaks it. It starts once; loading screens
  later on do not stop it. The first world the title draws may be a
  cutscene made in the engine rather than control of the player.

What a menu part holds is dropped once the play clock starts; a menu part
that ends before the play clock starts leaves the pad at rest until then
(auto-advance can fill that gap). Title code that knows better when gameplay
starts can call `victory_hle::modules::gameinput::mark_gameplay_started()`.

## While it plays

- Played input is merged with the real pad and keyboard as a second pad
  would be: buttons of both, each stick and trigger from whichever is pushed
  further. Someone at the PC can still steer.
- **`F12`** stops the replay, the script and the auto-advance for the rest
  of the run and gives the pad back. Recording goes on.
- While the overlay's menu (`F1`) is open the title gets none of it; the
  clocks go on.
- With `VICTORY_ONE_PAD=0` it goes to the first host pad, or to the stand-in
  while there is none.

## Recordings

```
# victory input recording 1: phase ms buttons lt rt lx ly rx ry
menu 0 - 0 0 0 0 0 0
menu 5123 A 0 0 0 0 0 0
menu 5420 - 0 0 0 0 0 0
play 0 - 0 0 0 0.50001526 0 0
play 1840 RB+X 0 1 -1 0.50001526 0 0
```

One line per change: the phase, ms into it, the buttons held (`-` for none,
else names joined by `+`), the left and right trigger (0 to 1), then the left
and the right stick, x and y (-1 to 1, up positive). Each line holds until the
next of its phase. `#` starts a comment.

## Scripts

```
# Through the start screens, then forward for three seconds.
5: START
8-8.5: A
[play]
2-5: LS=0,1
4: A+X RT=1
```

`<when>: <what>`, one per line or separated by `;` (as in
`VICTORY_INPUT_SCRIPT = '5: START; [play]; 2-5: LS=0,1'`).

- `<when>`: seconds into the phase. `5` is a tap of 0.3 s; `12-15` holds from
  12 s to 15 s.
- `<what>`: buttons and controls, separated by spaces or `+`. Buttons: `A`,
  `B`, `X`, `Y`, `MENU` (`START`), `VIEW` (`BACK`, `SELECT`), `UP`, `DOWN`,
  `LEFT`, `RIGHT`, `LB`, `RB`, `L3`, `R3`. Triggers: `LT=<0..1>`,
  `RT=<0..1>`. Sticks: `LS=<x>,<y>`, `RS=<x>,<y>` (-1 to 1, no spaces).
- `[menu]` and `[play]` choose the clock of the lines after them (menu
  first).
- Entries that overlap are merged like two pads.

A script that does not parse is not played at all; the log says why.

## In the log

- `input: recording the pad the title is given (VICTORY_INPUT_RECORD)`
- `input: replaying (VICTORY_INPUT_PLAY); F12 stops it` with the line counts
- `input: playing a script (VICTORY_INPUT_SCRIPT); F12 stops it`
- `input: tapping until the play clock starts (VICTORY_INPUT_AUTOADVANCE)`
- `input: the menu clock starts (the title presented)`
- `input: the play clock starts (...)` with the menu phase's length and the draws a frame it took (`world_draws`)
- `input: played to its last line`
- `input: scripted input stopped (F12); the pad is yours`

A switch whose file cannot be read or parsed says so with a warning naming
the switch.
