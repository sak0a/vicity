# What the title's ray tracing costs, and where

Measured on 2026-11-27 from the logs of four runs of `scripts\play.ps1 -Fast`
on the RX 9070 XT (16 GB, budget 12.5 GB) and the 9950X3D: two with the
structure builder (`-RayTracing`, `VICTORY_BVH_BUILDER=1`:
`play-20261127-182840-fast.log`, `play-20261127-183100-fast.log`) and two
without (`play-20261127-182610-fast.log`, `play-20261127-175338-fast.log`),
and a CPU profile of the 183100 run (54 s). Medians of the log's lines over
the stretch named. How ray tracing is run at all: `docs/fork-ray-tracing.md`.

## In short

The card is what the frame waits for, with and without rays. With the builder
the card's busy time goes from **24-30 ms to about 46 ms** a frame while the
card's memory stays within its budget, and to **about 107 ms** once it is over
it. The runs went over the budget within half a minute of play, mostly because
of a buffer pool of ours that the builder's uploads made grow to 2.3 GB; that
is mended (below, `VICTORY_UP_QUEUE_KEEP_MB`). What remains is some 20 ms of
the card (the builder's ~400 dispatches and the traces) and some 10 ms of the
submitting thread.

## The frame

| | without rays | rays, card within budget | rays, card over budget |
|---|---:|---:|---:|
| stretch | 182610 from 00:26:55, 175338 from 23:54:40 | 183100 00:31:44-52 | 183100 from 00:32:00, 182840 from 00:29:49 |
| frame rate (median) | 27.8-28.9 fps | 19.2 fps | 8.4-8.5 fps |
| frame | 34.6-36.0 ms | 52 ms | 118-119 ms |
| card busy (frame x busy share of the card's clock line) | 24-30 ms (69-82%) | 46 ms (88%) | 106-109 ms (89-92%) |
| card idle behind the submitting thread | 6.5-11 ms | 6 ms | 10-12 ms |
| submitting thread waiting for the card ("title memory read") | 0.5-1.4 ms | 6 ms | 49-63 ms |
| card memory in use, share of budget | 89-91% | 98-101% | 102-108% |
| preparing, submitting thread | 20-25 ms | 32 ms | 44-48 ms |
| of it asking the write watch | 4.5-5.2 ms | 9.7 ms | 13-14.5 ms |
| of it the lists' steps | 12-15 ms | 15 ms | 21-22 ms |
| uploads (frame line "copies") | 40-44 MB, 7-10 ms | 68 MB, 9 ms | 97-102 MB, 15-17 ms |
| copied back to title memory | 4 MB | 12 MB | 15-19 MB |
| copies by our threads (sum over threads) | 18-22 ms, 36-40 MB | 29 ms, 60 MB | 57-60 ms, 91-95 MB |
| title memory by address (`memory.rs`, per frame) | - | 2.6 ms | 7-9 ms |

182840's stretch at 99-100% of the budget (00:29:30-46) is in between: 81 ms
a frame, 71 ms of the card.

### When the frame got slow

In both runs with rays the frame rate fell from 12-20 fps to 8 at the very
line where the card's memory went past its budget (the video memory line,
every 5 s):

| 183100 | memory in use | our upload buffers (`upq.rs:159`) | frame |
|---|---:|---:|---:|
| 00:31:46 | 100% | 1,556 MB in 12 | 51 ms |
| 00:31:52 | 101% | 1,556 MB in 12 | 96 ms |
| 00:32:03 | 104% | 1,928 MB in 13 | 119 ms |
| 00:32:26 | 108% | 2,288 MB in 15 | 120 ms |

(182840: 99% and 80 ms at 00:29:37, 102% and 119 ms at 00:29:48, 103% and
139 ms at 00:30:01.) Over the budget the system moves memory to the PC's and
single passes take 20-30 times longer (`docs/card-time.md`, the replay showed
the same). The card's busy share hardly changes, its work takes longer.

What the card held more with rays than without (end of 183100 against end of
182610, the video memory ledger): our upload buffers **2,288 MB against
536**, the ray-tracing arenas 849 MB against 80, copies of title buffers on
the card 1,490 MB against 766; 13,627 MB in use against 11,224.

The upload buffers are the up queue's (`crates/victory-gpu/src/host/upq.rs`,
`VICTORY_UP_QUEUE=1`, in `-Fast`): one per submission in flight, each kept at
the biggest size it ever needed, in powers of two. The up queue carried
5.5-6.9 MB a frame (1 MB a submission) with rays, 2 MB without; packed
structures that go up whole (54-93 MB of them every ten seconds) make single
submissions of tens of MB, and every slot ended up holding 128 or 256 MB.
Making them was also waited for 31-46 times since the start, 91-135 ms in
all, the longest 47 ms ("new card memory waited for until it is mapped",
`upq.rs:159`).

## The card, by program

No run with rays has per-program times yet (the logs have none; the captures
of 2026-11-25 with rays hang the card in a replay, `docs/fork-ray-tracing.md`).
What is known:

- **Without rays** (capture-2, `docs/card-time.md`): the 13 trace programs take
  0.12 ms in 17 dispatches; the lighting around them that does not trace
  2.6 ms.
- **With rays** (timing run light-13, 2026-11-25, an older build, before the
  builder's accesses were bounded): `CopyForBVHUpdate` 13.3 ms in 63
  dispatches, traces 24 ms (`RaytraceVBuffer` 7.9, screen probes 6.4,
  irradiance cache 3.5, primary probes 2.3, shadows 1.6).
- **What runs** (183100, the memory line): 350-400 builder dispatches and
  40-74 dispatches that read title memory by address (the traces) a frame;
  1,700-1,850 pages of 64 KiB looked at, 3-5 MB of title memory changed and
  sent up for them; 260-530 pages a frame that shaders touched without a copy
  (the fault notes are capped at 2,048 in all, reached in this run: those
  accesses read zeros from then on).

So the 20-odd ms of the card that rays cost within the budget are the builder's
dispatches (small ones, one after the other through the title's barriers) and
the software traversal (every node a directory lookup and a view picked from
the heap per lane, the node test emulated in DXIL). Which of the two weighs
more needs the timing run below.

## The CPU

Not what the frame waits for (the submitting thread was busy 25-40% of the
time in the profile, the card 88-99%), but it grows:

- **The write watch** (submitting thread): 9.7-14.5 ms against 4.5-5.2. Most
  of the growth is a run of 64 MiB title buffers (`0x107ce30000` to
  `0x10cfa30000`; the builder is given one such, `0x100b620000`, to write),
  each asked about on its own 5-6 times a frame with 3-20 pages found written:
  5.3-6.4 ms against 0.55 without rays, where the one of them asked about had
  none ("ranges a submission's asking asks about alone"). In the
  profile `GetWriteWatch` is 29% of the submitting thread.
- **Title memory by address** (`memory::ready`, on the list threads, under one
  lock): 20.9 s of the list threads' wall time in the 54 s profile, 11.2 s of
  it waiting for the lock (`Mutex::lock_contended`), 3.2 s in `bring` (packed
  structures sent up), 1.9 s in `possible`. Lists with builder dispatches wait
  for each other there.
- **Copies by our threads**: 29-60 ms a frame summed over threads against
  18-22, most of it windows of title memory outside buffers (33-37 ms).

## What was changed

| switch | default | does |
|---|---|---|
| `VICTORY_UP_QUEUE_KEEP_MB` | 256 | the up queue's buffers hold at most this much in all, idle or in use; a slot takes the smallest idle buffer that holds what it sends, idle buffers are let go (the biggest first) to stay within the bound, sizes past 32 MiB grow in 8 MiB steps instead of to the next power of two; a submission that would need more than the bound goes as before (copied on the drawing queue from the PC's memory). `0`: unbounded, as before |
| `VICTORY_MEMORY_CARD_SHARE` | 97 | up to what share of the card's budget, in percent, copies of title memory by address (the arenas) are made on the card; past it in the PC's memory. 97 as before; 90 keeps the room the video memory policy aims for |
| `VICTORY_ARENA_STAGING` | off | `1`: each 64 MiB arena of the unified pool has a staging buffer in the PC's memory shared with the card, as before (2,048 MB for 32 arenas, ledger "shared buffers made at" `by_address_in`). Off: the arena (memory of ours the dwords the title changed are put into) is its own CPU side; a page the arena changed in since the last refresh keeps its bytes from then until the next, so a refresh finds the same dwords and a send reads the same bytes as with the staging buffer (`shadow::OwnSide`). Kept on by itself with `VICTORY_SEND_OWN=0` or `VICTORY_UPCOPY_CHECK=1`, which copy from the staging buffer |

Counters: the up queue's line (every second, "copies in the card's memory
brought up on a copy queue") now says how many submissions went as before to
stay within the bound, our buffers' MB and the idle ones let go; the memory
line (every 10 s, "title memory by address") ends with the copies by address on
the card and in the PC's memory.

Expected: at the point where 183100 ended, 13.6 GB in use less some 2 GB
(2,288 MB of buffers down to at most 256) is 11.6 GB, 92-93% of the budget:
the frame should stay in the 50-80 ms band of the runs' first stretch instead
of falling to 100-140 ms, and without rays the up queue gives back some
280 MB. Not measured in game yet. The arenas may grow into the room given
back (they are made on the card up to 97% of the budget and never given back);
if the memory line shows the card near 97% again, try
`VICTORY_MEMORY_CARD_SHARE=90`.

Tests: `cargo test -p victory-gpu --lib upq` (sizes, picking the smallest
buffer that holds a submission, letting idle buffers go biggest first, sixteen
slots with 130 MB spikes staying within 256 MB).

## What to run

1. The same run as before, with the change (diag build,
   `cargo build --profile diag -p victory --features diagnostics`):

        scripts\play.ps1 -Exe <your copy> -Fast -RayTracing -Log

   Play two minutes or more in the same places. In the log: the frame line
   (fps), "video memory policy ... in use ... MB (..% of the budget)" (it
   should stay at or under 95%), the up queue's line ("our buffers N MB, at
   most 256 MB"), and the memory line's last words. To compare with the old
   behaviour in the same session layout:
   `-More @{VICTORY_UP_QUEUE_KEEP_MB='0'}`.

2. If the card is still near or over its budget after a few minutes:
   `-More @{VICTORY_MEMORY_CARD_SHARE='90'}`, and compare the frame rate.

3. Per-program card time with rays (the timing run that gave light-13's
   numbers; slow, each list runs and is timed on its own; about a minute in
   the dorm, then the same without `-RayTracing`):

        scripts\play.ps1 -Exe <your copy> -Fast -RayTracing -Log -More @{VICTORY_GPU_TIMING='1'; VICTORY_D3D12_DRED='1'}

   The log then has "the card's time by command (timing run)" lines every
   few seconds: the forty costliest pipelines with their ms a frame. Those
   two logs are what the next step needs.

## Next steps, by what they may save

1. **Per-program times with rays** (run 3): which of the builder and the
   traces holds the remaining ~20 ms.
2. **The builder's dispatches** if they weigh most: the title rebuilds or
   refits each frame what it does on the console; ours adds nothing between
   them but the title's barriers (with `VICTORY_PRECISE_BARRIERS=1`). Merging
   the title's barriers between builder dispatches that touch other
   structures is the lever, but needs to know which structures each touches
   (the memory trace, `VICTORY_BVH_TRACE=1`, has it).
3. **The traversal** if the traces weigh most: every access by address picks
   its copy's view from the heap per lane (a loop over the distinct copies on
   AMD) after a directory lookup. One copy for all arenas (one reserved buffer
   with the arenas as its tiles) would make that view the same for every lane
   reading structures; a change in `memory.rs` and `shadow::by_address`, none
   in the translation. The builder's accesses are globally coherent (they go
   past the caches); the trace programs' are not.
4. **CPU**: ask the write watch once per submission for those 64 MiB
   buffers (5-6 ms a frame); take what `memory::ready` looks up out of its
   lock (11 s of 54 waiting for it on the list threads).
5. **The fault cap** (2,048 pages in all): reached within a minute; rays that
   reach pages taken after that read zeros. A picture matter, not a cost one;
   raising it costs card memory.

### Host ray tracing (DXR)?

Not now. What it would take: the static world's structures come pre-built and
packed in the title's data, with no geometry descriptions; their triangles
would have to be read out of the console's triangle nodes after the builder
unpacks them (3,000 structures in the opening) to build host structures; the
dynamic ones from the inputs the title gives the builder (its own programs,
not an API we see); and in each of the 59 trace programs the traversal loop
would have to be found and replaced by an inline ray query, with what the
title reads from leaf nodes after a hit made up from the host's hit. Weeks of
work and a second copy of every structure in the card's memory, which is the
resource that ran out here. What it could save is at most the traversal part
of the ~20 ms (the builder's programs would still run for the title's own
reads, or the host's builds would replace them), and RDNA4's ray accelerator
already does the node test the title's code emulates. Measure the split first
(run 3); if the traces are most of it, the single-copy change of point 3 is
the cheaper try.

## Second look (2026-11-28): the runs 033118 (rays) and 032748 (none)

`play-20261128-033118-fast-softpages.log` (`-Fast -Stream -SoftPages
-RayTracing`, diag, 30 fps cap), its CPU profile (44 s), and
`play-20261128-032748-fast-softpages.log` / `032500` without rays, same
session. Means over 09:32:05-09:33:00 and 09:28:30-09:30:25.

| | without rays | rays |
|---|---:|---:|
| frame | 33.3 ms (the 30 fps cap) | 62-74 ms (13.6-16.1 fps) |
| card busy (share of the card's clock line) | 85% = **~28 ms** | 87% = **~57 ms** |
| card idle behind the submitting thread | 4.8 ms | 8.3 ms |
| submitting thread waiting for the card ("title memory read") | 0-0.7 ms | 40-57 ms |
| asking the write watch (submitting thread) | 4.7 ms | 10.3 ms |
| the lists' steps / their refreshes | 12.8 / 7.7 ms | 14.9 / 9.3 ms |
| taking pages in refresh flushes (threads' sum) | 11.8 ms | 25.6 ms |
| uploads (frame line "copies") | 9-10 ms, 45 MB | 10-12 ms, 77-84 MB |
| lists submitted before translated (lateness summed) | 36 ms | 576 ms |
| card memory | | 95-96% of an 11.4 GB budget; arenas 1,105 MB, growing ~64 MB per 10 s; 2,100-3,500 textures let go per 5 s; at the end 64 MB of arenas in the PC's memory |
| per frame, memory line | | 172-325 builder dispatches, 48-113 that read by address, 1,150-1,800 pages looked at, 1.0-1.8 MB changed, 3.3-4.2 ms; the fault cap (2,048) reached |

So rays add **~29 ms of the card a frame**, and 3.5 ms more of it idle.
The card is what the frame waits for: the submitting thread waits 40-57 ms
for it and works ~30% of the time (13 s of 44 in the profile). The CPU's
extra work (write watch +5.6 ms, refreshes +1.6 ms, page taking +14 ms over
threads, `memory::ready` ~5 s of the list threads' 76 s, its lock no longer
the 11 s of the 183100 profile) can shorten the frame only by what the card
stands idle behind it (8 ms at most). The card's memory is at the edge: at
97% the arenas go to the PC's memory, and over the budget passes get 20-30
times slower (above); `VICTORY_MEMORY_CARD_SHARE=90` is worth a run.

**Which of the builder and the traces holds the 29 ms is still not
measured** on the current build (the timing run light-13, before the
builder's bounds: `CopyForBVHUpdate` 13.3 ms in 63 dispatches, traces
24 ms). No capture with rays exists, and replaying one is a risk (the
2026-11-25 ones hung the card). Hence two counters that need only an
ordinary run:

- `VICTORY_RT_STAMPS=1` (diagnostics): two timestamps around each dispatch
  of a builder stage or of a program that reads title memory by address,
  read when its list is reset. Every 5 s: "ray tracing on the card per
  frame: the structure builder N ms in M dispatches, programs reading
  structures by address N ms in M; costliest: ..." (program names from
  their containers). A dispatch counts from the end of the work before it
  to its own end. Cost: two bottom-of-pipe timestamps per such dispatch
  (some 400 a frame); nothing with it off.
- `VICTORY_BVH_PROBE` (on with the builder): the title's three imports of
  `XboxBvhBuilder.dll` (`BuildRaytracingAccelerationStructureBatched2X`,
  `CopyRaytracingAccelerationStructure`, `Rehydrate...Batched2X`) go
  through wrappers that count what each call asks and call the DLL as
  before. Every 5 s: "structure builder calls per frame: ... bottom levels
  N built and N refitted, top levels ..., triangles (of them refitted), the
  largest level, instances, build flags, sizes asked, copies by mode,
  rehydrations"; each new vertex and index format once. That is how often
  the title rebuilds and refits.

### What the console's own traversal says (GDK 261000, reference only)

The title's trace programs carry the SDK's standalone traversal
(`XDXRStandaloneTraverse*.hlsli`): a short stack of 16 entries per lane in
group-shared memory plus a few in registers, one node test per loop
iteration, the test asked for every node kind with box sorting always on,
the leaf's metadata read with a second load, an optional iteration limit,
`ACCEPT_FIRST_HIT_AND_END_SEARCH` honoured by the loop. So:

- ray flags, masks and early outs are the title's code and run as written;
  nothing the node test ignores would end rays sooner;
- our emulation does the console's work plus, per node, a look in the
  directory, a view picked from the heap per lane (on AMD a loop over the
  distinct copies the wave's lanes touch) and plain loads instead of the
  texture unit's fetch. For a 128-byte box node the directory and the view
  were taken twice; now once unless the node crosses a 64 KiB page
  (`VICTORY_BVH_PAGE_REUSE`, on; the same bytes; tested on the card with a
  node across two pages);
- AMD's AGS 6.3.1 has no intrinsic for the hardware node test (its only
  ray item is DXR's hit token): the RX 9070 XT's ray accelerators cannot
  take the instruction outside DXR.

### The title's quality presets for its GI (Ghidra)

`globalIlluminationQuality` (live 1 on Series X, per the settings probe)
indexes a table of four 256-byte presets at title+0x6b4d760 (getter
title+0x5451e10, live level at title+0x6b4def4). Preset 0 halves two counts
of preset 1 (+0x4: 2 against 4, +0x40: 12 against 24), switches off five
feature bytes (+0xbc..+0xc0; title+0x3598fe0 runs its pass only where their
bits match the frame), and lowers +0xf8 from 5 to 3 (buffer sizes in the GI
listener, title+0xcd3b40). It is the title's own cheaper GI, a picture
change, so not a default; A/B with
`-More @{VICTORY_TITLE_QUALITY='globalIlluminationQuality=0'}`.
`reflectionQuality` is already 0. Nothing found changes the rays per pixel
or the rebuild rate without changing the picture.

### Host ray tracing (DXR), revised

The section above was wrong on one point: the dynamic structures' inputs
are an API we see. The title calls its builder DLL with the standard D3D12
build descriptions (geometries with vertex and index buffers by address,
formats, transforms; instance descriptions by address; build flags), which
the probe now reads. Host bottom levels for the dynamic structures could be
built from them at the same place in the list (vertex data from our copies
of title memory), and a top level from the instance descriptions with each
console bottom-level address rewritten to the host one (a small pass). What
stays hard:

- the static world (3,000 packed structures in the opening; `Rehydrate`
  gets the packed blob only): triangles would have to be read out of the
  console's leaf nodes after rehydration to build host ones, and every
  structure would be held twice on a card already at 95%;
- the traversal: in each trace program the SDK's loop would have to be
  found and replaced by an inline ray query, and what the title reads after
  a hit (the committed leaf node, from which it loads the geometry index
  and primitive; the instance node) made up from the host's hit (a
  per-structure table from geometry and primitive to leaf node).

Scope: four to eight weeks for the dynamic structures and one program
family's traces, more for the static world; it gains at most the
traversal's share of the 29 ms, not measured yet. First step: the
`VICTORY_RT_STAMPS` run (is it the traces?) and the probe's line (how many
dynamic levels and triangles a frame: is a host build per frame
affordable?). If the traces dominate, a prototype for one program
(`CS_RaytraceVBuffer_*`) tracing the dynamic structures through a host top
level beside the title's own, compared hit by hit in a debug pass.

### What to run

    scripts\play.ps1 -Fast -Stream -Shaders -Exe <your copy>
    scripts\play.ps1 -Fast -Stream -SoftPages -RayTracing -Log -Exe <your copy> -More @{ VICTORY_RT_STAMPS='1' }

(the first once: the node test's translation changed). In the log: "ray
tracing on the card per frame" and "structure builder calls per frame"
beside the frame line. Then, as A/B in the same place,
`VICTORY_MEMORY_CARD_SHARE='90'` and
`VICTORY_TITLE_QUALITY='globalIlluminationQuality=0'`.

## Rays that do not stop (2026-12-02)

Gate runs ab5, ab6 and ab7 on 2026-12-02 on the RX 9070 XT: the card's time
in the trace programs (`VICTORY_RT_STAMPS`) swung between 3.6 and 36 ms a
frame from run to run with the same settings (72-83 ms in a cutscene), on
long steady plateaus. With every translated loop cut at 256 iterations
(`VICTORY_SHADER_LOOP_LIMIT=256`, diagnostics build) three runs of the same
scene had them at 0.8-7.9 ms for the whole run, the wait for the card went
to about nothing and the frame rate rose from 14-27 to 28.5-29 fps, with the
same picture. So a varying share of rays never meets its traversal loop's
exit and runs to the compute limit of 4,096 iterations: that is the swing.

Since then a compute loop that runs the node test stops at 256 iterations in
every build (`VICTORY_BVH_LOOP_LIMIT`, `docs/fork-ray-tracing.md`); other
loops keep their limits. Why those rays loop is still open (an unmapped box
node already returns a miss; stale mapped node data that forms a cycle is a
candidate). With `VICTORY_RT_STAMPS=1` the diagnostics build counts the
lanes a loop limit stopped, per trace program, at the end of the stamps'
line.

The traversal loops are not the whole of it (gate runs ab7 and ab8,
2026-12-02): with every loop cut at 256 the submitting thread waited 0.6 ms a
frame for the card and the run made 28.5-29 fps, while with only the
traversal loops at 256 the trace programs took the same card time (about
7 ms) but the thread waited 9-10 ms a frame and the run made 26 fps. So
compute programs that do not run the node test have loops that run past 256
iterations and cost about 8 ms of card time a frame (which ones is not known
yet, nor whether they cost the same with ray tracing off; `VICTORY_LOOP_CUTS=1`
in the diagnostics build counts the lanes cut per compute program to name
them).

## Which copy the CPU waits for (`VICTORY_COPY_WAIT_TRACE`, 2026-12-02)

Run ab11-spans (diagnostics build, ray tracing on, 27.3 fps): the submitting
thread waited 6.9 ms a frame, in 0.5 settles, for "title memory read" (the
blame line: "a host copy of what a copy done on the card wrote"); 0.0 with
ray tracing off. Three checks of `crates/victory-gpu/src/host.rs`'s
`late_blocked` end in that reason: `blocked_by` (a fill, a copy, a texture or
a copy at its place reads what flights write; named by the blame line),
`card_steps::copied_read` (a copy done on the card in front of a submission's
lists, `VICTORY_CARD_STEPS=2`) and `early::read_elsewhere` (a copy at its
place, kept out of title memory while flights are in the air, read through
another host copy). The settle a submission that asks for structures' sizes
makes (`VICTORY_BVH_SIZES_WAIT=1`, off) was counted there too; it has its
own reason now: "structures' sizes asked (VICTORY_BVH_SIZES_WAIT=1)", at the
end of the two "settled for" lines.

`VICTORY_COPY_WAIT_TRACE=1` (every build, off; off it costs one cached bool
at each place) asks the check that matched what it matched, before the
wait, and times the wait against it. In the log, the first 20 waits of the
run in full, one INFO line each:

    copy wait <n> of the first 20: waited <us> us, reason=<title memory read|structures' sizes asked>; branch=<branch>; producer: <what>[, declared by <step>] dst=<addr>+<len> src=<addr> submission=<n> source=<CPU|card|unknown> by="<program>" copy=<copy>; consumer: <kind> list=<addr> step=<n> program="<program>" read=<addr>+<len> copy=<copy>; overlap=<addr>+<len>[; not on the card: <why>][; not forwarded: <why>]

and with the frame line one INFO line, the six keys (branch, the producer's
64 KiB page, the consumer's kind, its program) that waited longest:

    copy waits per frame (VICTORY_COPY_WAIT_TRACE=1), by branch, producer page, consumer and program, longest first: <w> waits <ms> ms in all | [1] <w> waits <ms> ms branch=<branch> page=<addr> consumer=<kind> program="<program>" sample: dst=<addr>+<len> src=<addr> read=<addr>+<len> overlap=<addr>+<len> producer copy=<addr>+<len> consumer copy=<addr>+<len> | [2] ...

`<branch>`: `blocked_by`, `copied_read refresh`, `copied_read host step`,
`read_elsewhere refresh`, `read_elsewhere host step`, `structures' sizes
asked (VICTORY_BVH_SIZES_WAIT=1)`; `not traced` for a wait of that reason no
check named (there should be none), `other keys` past 256 keys in a period.
`<copy>` is `<start>+<len> (<kind>) id=<n>`, the kind as `Shadow::kind_name`
says it (a title buffer's copy, a window outside buffers, by address with
two sides, an arena, ...) and, for copies of title memory by address
(`memory.rs`), `by address: the directory`, `a window of a page with small
buffers`, `a numbered title buffer` or `an arena chunk`. `<kind>` of the
consumer is what asked for the refresh (a root view, a root unordered view,
a root table's views, the heap's buffers, a vertex or index buffer,
indirect arguments, a view in a table, by address: the directory, a window
of a page with small buffers, a numbered title buffer, a small buffer whose
results come back, an arena chunk; a copy at its place: destination or
source; a copy into a texture: source), or for `blocked_by` the step's
read. `source` is `CPU` where the copy's source bytes were read on the CPU
at submission, `card` where they come out of a host copy shaders write.
Program names are those the lists note (with the trace on, in every build).

What the code says before a run: in ab11-spans there were no stage-2 copies
(0.00 a frame), so `copied_read` had nothing to match, and
`VICTORY_BVH_SIZES_WAIT` was not set. That leaves `read_elsewhere`: 13 fills a
frame went through a copy at its place (`VICTORY_PLACED_THROUGH`), which
keeps that copy (`early.rs`'s `KEPT`, `through`) for every later refresh of
another host copy over its destination, as long as any flight in the air
declares a write there. The early-read warnings of the same run name one:
a copy of 0x70 bytes into 0xd6ab9e4c0 (a small buffer, host copy
0xd6ab9e4c0+0xe00) read through the 64 KiB copy 0xd6ab90000+0x10000 by
compute programs. That copy is `memory.rs`'s window of a page with small
title buffers (`Memory::map`, `crate::shadow::by_address`), which
`Memory::bring_up` refreshes whole in every list that reads memory by
address: ray tracing's. The trace is to confirm it.

Every settle under "title memory read" goes through `late_blocked` (the
settle or, with `VICTORY_RELAY=2`, `relay_wait`), and every one of its checks
that ends in that reason names its match, so the trace covers the whole
label; a match left from a check no wait followed is dropped at the next
check. Batch 14 (sizes answered over the slot's asks): the release run
ab14-over waited 6.6 ms a frame under that label in 0.5 settles (none of
them by a copy, a fill or a texture of `blocked_by`: "by a buffer copy 0.0,
a fill of upload memory 0.0, a texture 0.0") and 2.3 ms for lists in the
air; the diagnostics run ab14-over-diag (`VICTORY_RT_STAMPS=1`) 0.0-7.9 ms
from period to period, 0.9 at the end, in 0.1 settles, and 0.0 for lists in
the air. Nothing in the stamps adds a submission, a signal or a wait (they
are timestamp queries in the same lists, read back when a list is reset, and
the loop-cut counts go to a buffer of ours, not title memory), and no
diagnostics-only code changes what `late_blocked` checks. The match needs a
flight still in the air when the reading submission is prepared; the
diagnostics build's CPU is slower per submission, so the flights have more
often landed by then (no lists in the air either). A timing difference, not
an earlier flush. Batch 15 agrees: the release build with
`VICTORY_RT_STAMPS=1` (ab15-rel-stamps) still waited 6.6-8.0 ms a frame in
1.0-1.2 settles, and the diagnostics build without the stamps (ab15-diag-plain,
with `VICTORY_D3D12_DRED=faults` as every diagnostics run) only 0.0-1.5 ms in
0.1-0.3 settles.

### The two waits named, and settings that leave them out (2026-12-02)

Batch 17 (release, ray tracing on, 26 fps): the town drive waited 0.67 times
a frame, 14.7 ms a frame, the boat scene 0.45 times, 8.3 ms. Run
ab17-trace-rel names two keys:

- A, 4.6-8.9 ms a frame in 0.20-0.33 waits: `blocked_by`, a fill of upload
  memory (a list's step 28, under compute 36f04a4ed0ad1d9b) reads
  0xd6a6dfc00+0x230, which flights in the air are declared to write (joined:
  0xd6a6dfc00+0x234). `VICTORY_CARD_STEPS=2` does such fills on the card, out
  of the host copy the flights write, but refused 0.19-0.23 submissions a
  frame ("submissions refused and waited"); the reason the diagnostics build
  named for those waits (run ab14) is "what flights put through one host
  copy is read through another", B in the same submission. The trace now
  says who declares the write (", declared by <step>", with its submission,
  program and host copy, looked up in the flights' lists: a view a draw or
  dispatch binds, a copy at its place, a view picked from a heap by index, a
  read-back, a texture read back, a value behind a flight, a copy done on
  the card, a flight being landed) and why `card_steps` refused ("; not on
  the card: <why>").
- B, 3.7-5.2 ms a frame in 0.26-0.30 waits: `read_elsewhere refresh`, a copy
  at its place of 0x20 bytes into 0xd61c3ffe0 (a title buffer's copy, source
  read on the CPU, recorded under compute c381deaed1adb29e) that a fill went
  through, read by a later submission's refresh of a 4 MiB window outside
  buffers (0xd61c00000+0x400000, id 77).
  That refresh is one `aside` puts among a list's steps at submission (the
  heap's buffers); the trace said "asker not noted" for it and now says "a
  refresh for the heap's buffers, put among the list's steps at submission
  (aside)".

`VICTORY_PLACED_FORWARD=1` (off by default; `host/early.rs` `forward`) takes
B: the submission does not wait, and after its refreshes the copy's bytes
(read on the CPU when the copy was prepared) go into the reader's CPU side
where they differ from what title memory held then, as the landing will put
them into title memory; several copies over the same bytes in the order
they were made. It still waits where the copy's source was not read on the
CPU, where anything else in the air writes those bytes (any declared write
of a flight that is not such a copy's own, a read-back, a texture, a value
behind a flight, a copy done on the card, a flight being landed, or a newer
copy title memory took), where the reader is not a host copy in the PC's
memory, and with `VICTORY_PLACED_OTHERS=2`. `VICTORY_CARD_STEPS_FORWARD=1`
(with it; off by default) lets `card_steps` take a submission whose reads
through another host copy are all forwarded, so A's fill is done on the card
instead of waiting, if that refusal is what kept it there. One INFO line a
period:

    copies at their place forwarded per frame (VICTORY_PLACED_FORWARD=1): <s> submissions went on with forwards, <f> forwards, <b> bytes put, <h> the reader held already, <n> forwards not put (shaders may write the reader there); waited instead: <a> as its source was not read on the CPU, <d> as something else in the air writes those bytes, <r> as the reader's host copy is not in the PC's memory, <o> as a step of ours reads them, or VICTORY_PLACED_OTHERS=2; <c> submissions taken to the card past a forward (VICTORY_CARD_STEPS_FORWARD=<0|1>)

With the trace on, a B wait that was not forwarded ends in "; not forwarded:
<why>". What can go wrong: a shader of the copy's flight that writes exactly
the copy's range through a view picked by index is joined with the copy's
own declaration (`crate::picked::with`) and not seen; an undeclared write
that puts back title memory's older bytes leaves the reader with the copy's;
and a later submission that refreshes the same bytes while the flight is in
the air puts title memory's older bytes into the reader before it forwards
them again, a moment in which a list of the first still in the air reads
the older ones.

## The card's time by pass (`VICTORY_PASS_STAMPS=1`, 2026-12-02)

With the CPU's waits gone the card is the limit in the boat scene (1440p,
40 fps cap): its spans say 28.5 ms of work a frame, the ray-tracing programs
3.7-4.6 ms of it, and with ray tracing off it is still 99% busy at 35.5 fps.
`VICTORY_PASS_STAMPS=1` (every build, off by default; `host/passes.rs`) says
where that time goes. A timestamp goes into a list wherever what it does
changes, and a segment's time is from one stamp to the next (a stamp is
written when the work before it is done, with no wait, so the segments of a
list add up to its time on the card without overlap):

- the title's passes: another set of render targets (a pass, known by the
  number of targets, each one's format and size and the depth target's
  format; "clear only" if nothing was drawn in it) and each run of dispatches
  of one compute program (known by its name, as `VICTORY_RT_STAMPS` prints
  it). A draw pass names the three pipelines (pixel programs) with the most
  draws in it;
- each step of ours recorded into a list, with a stamp before and after it
  so that its time is not the title pass's around it: fills and buffer copies
  done on the card (`VICTORY_CARD_STEPS`), copies at their place, the upload
  copies of copies in the card's memory and the hashes of what went up (their
  own list, sent just ahead of the submission), the compare after the lists,
  texture uploads and the state changes of a list's prelude, depth twin copies
  and the depth plane pass, read-back copies, texture read-backs, the clamps
  of indirect arguments, and "other of ours" (the stand-in for the indirect
  light, the light probe, frame generation's picture, the indirect budget's
  words);
- the start of each list up to its first pass ("the title's work before a
  list's first pass": its copies, clears and barriers there).

Barriers are no step of their own: the title's go with its pass, ours with
the step that asks for them (held barriers are recorded before a stamp). Not
stamped: the copy queue's uploads (`VICTORY_UP_QUEUE`), the fetch of what
the compare found changed, the joints and the spans' own lists. The heap's
buffer pass is work of the CPU: what it finds goes up with the upload copies
and the preludes' texture uploads.

Stamps are read when a list is reset (it has run). A list has room for 2,048
(a prelude 64, our lists around a submission 16); past that one segment takes
the rest of the list. Cost: off, one cached switch at each place; on, a query
heap and a read-back buffer per list (32 KB for a host list) and one
timestamp per boundary. One INFO line every five seconds, per frame:

    the card's time by pass per frame (VICTORY_PASS_STAMPS=1): stamped <ms> ms in <n> passes; <ms> ms in <count> passes, <draws> draws: <targets>[, most: <pipeline>, <pipeline>, <pipeline>]; <ms> ms in <count> passes, <dispatches> dispatches: <program>; <ms> ms in <count> passes: ours: <kind>; ... (the 16 costliest); the rest: <ms> ms in <n> kinds of draws, <ms> ms in <n> programs dispatched, <ms> ms in <n> kinds of ours; of ours in all <ms> ms, the title's draws <ms> ms, the title's dispatches <ms> ms[; not stamped <ms> ms]; per frame <l> lists read, <u> segments not written, <d> boundaries past a list's cap not stamped

`VICTORY_PASS_STAMPS_LIST=<n>` (16 by default, 1 to 128) sets how many of
the costliest are listed; "the rest" sums all the others by kind (draw
passes, programs, steps of ours; the title's work before a list's first pass
and what is past a cap are in none of them).

A pass of targets reads like `1 target R16G16B16A16_FLOAT 2560x1440 +
D32_FLOAT` (one size where all are alike; the depth target's size where it
differs; `no target + D32_FLOAT 2048x2048` for depth alone). "not stamped"
is there with `VICTORY_CARD_SPANS=1` (diagnostics builds): the spans' working
time less the stamped time of the submissions' lists (our list of upload
copies is sent apart and not in the spans).

`VICTORY_FILL_BARRIER=sources` (default `all`; from vesper 0.9.2): the first
level of the steps done on the card (`host/card_steps.rs` `record`) waits for
what earlier lists' shaders wrote with one unordered-access barrier on each
buffer it touches that shaders can write (the host copies it reads, the host
copies and fill buffers it writes, our buffer between) instead of one on all
of them (`UAV(NULL)`), which drains every such write in the air.

## The landing echo, write-combined memory and long frames (2026-12-03)

What a landing put into title memory comes back as written: the next
refresh of the copy compares those pages (`Shadow::take_landed`), 28.6 MB a
frame in town, all but some 2 MB the same as the copy holds. Two settings:

- `VICTORY_LAND_ECHO_INPLACE` (on by default, `0` off): the refresh compares
  a landed page where it is (`safecopy::changed`, one read of each 32 bytes)
  instead of copying it into a buffer of ours first. What is decided is the
  same. Needs the fault-safe copies (`safecopy::on`).
- `VICTORY_LAND_ECHO_RESET=1` (off by default; never with
  `VICTORY_UPCOPY_CHECK`): after a direct landing of a card copy
  (`land.rs`'s `piece_with`), the kernel's write watch of the pages wholly
  in the piece is reset, each page is read again and compared with what was
  merged, and the pages are noted in the journal as the copy's
  (`watch::landed_watched`, `Shadow::landed_watched`), so its next refresh
  does not take them. A page that differs is the title's write and is taken
  as before. A block another copy landed in during the same job, or that the
  copy had not taken since an earlier write, is not held.

`VICTORY_WC_NO_BACK=1` (off by default): what shaders write in a card copy
of 1 MB or more (`VICTORY_WC_NO_BACK_MIN_KB`, 1,024) that lies all in
write-combined title memory is not declared written, so it is not fetched
or landed; the copy then sends up only the dwords the title changed. Freed
memory is no longer counted write-combined. Watch cutscenes: the sibling
project's went near black without the floor.

One INFO line each in the landing lines (every five seconds, per frame,
only when a number is not 0; MB are 2^20 bytes):

    landing echo per frame (VICTORY_LAND_ECHO_INPLACE=<0|1>, VICTORY_LAND_ECHO_RESET=<0|1>): <x.x> MB of landed pages compared in place by refreshes; reset at landing: <x.x> MB in <n> pieces verified and noted as held (echo skipped), <x.x> MB where the title wrote too, <n> pieces the copy had not taken since an earlier write, <n> resets refused, <x.xx> ms resetting and verifying
    not landed per frame, shaders' writes to write-combined memory left on the card (VICTORY_WC_NO_BACK=<0|1>): <n> declarations, <x.x> MB

`VICTORY_LONG_FRAME_MS=<ms>` (50 by default, `0` off): one INFO line for
each frame presented that long or longer after the one before, from the
counters the frame-rate lines use, as they moved in that frame. At most 20
lines in five seconds, then one line with how many more:

    long frame: <ms> ms (VICTORY_LONG_FRAME_MS=<ms>), frame <token>: preparing submissions <ms> ms, waiting for the GPU <ms> ms, title memory copies <ms> ms <MB> MB, texture refreshes <ms> ms <MB> MB, copying back <ms> ms, the landing thread <ms> ms in <n> flights, the sweep's settle ran: <yes|no>; waited for the card by reason: a synchronous submission or present <ms> ms, the card had run them <ms>, a wait for a memory value <ms>, title memory changed under shader writes <ms>, title memory read <ms>, a step of ours <ms>, lists in the air <ms>, bottom-of-pipe writes <ms>, a blocking fence wait <ms>, structures' sizes asked <ms>; the line's thread stood with nothing in the line <ms> ms, at lists not yet translated <ms> ms; page faults <n>; windows made <n>; pages taken for the first time <MB> MB, taken again <MB> MB; copied ahead <MB> MB; pipelines created <n>, loaded from the library <n>
    long frames not told in the last 5 s (at most 20 lines): <n>

A long frame with small numbers is the title's own thread. The fields after
"the sweep's settle ran" (2026-12-03): the settles' waits for the card by why
they settled (the reasons of the per-second "of the waiting for the card in
settles" line); the line's thread's stands (`VICTORY_ASYNC_SUBMIT`'s line;
0 without it); the process's page faults (`PageFaultCount`, read at every
presented frame); windows of title memory outside buffers made; what the
refreshes took of pages never taken and of pages taken before (memory that is
not write-watched, copied whole each time, is in neither); what first copies
ahead took (`VICTORY_WINDOW_COPY_AHEAD`); host pipelines created and loaded
from the pipeline library.

`VICTORY_TESTED_DEPTH_EARLY` (on by default, `0` off; `draw.rs`,
`State::bind`): a draw's tested depth target is noted before the textures it
picks by index are made readable. That pass asks whether a view is of the
tested target; it found the last draw's target there, so a shader that
samples this draw's own depth target by index got it in DEPTH_READ alone,
not DEPTH_READ with SHADER_RESOURCE (mandy #2965).

## The builder's lists and the lock of title memory by address (2026-12-03)

Every frame the title records one compute list of structure-builder
dispatches (about 17 builds, 184 dispatches; up to 7,724 when a scene
starts). Each dispatch went through `memory::ready` under its one lock:
33-96 us a dispatch, of which 3-8 us is the dispatch's own work. The rest
was waiting for that lock (2-5 builder lists and the landings of the
submitting thread take it), page work under it, and a write-watch question
for the first page of every structure, held or not. The thin line's "waiting
for locks" never counted this lock.

`VICTORY_MEMORY_READY_MEMO` (on by default, `0`: as before; off by itself
with `VICTORY_BVH_TRACE=1` or `VICTORY_MEMORY_DUMP`, which note every
dispatch under the lock; `memory.rs`, `draw.rs` `State::memory_ready`):

- Each list keeps the by-address arguments `ready` made ready in it (use,
  threads, root views, the views it writes, root constants, whole) with the
  host list, the view heap and a generation. A dispatch with the same ones
  is found done without the lock: its list declared all a second call would
  ask for (the list's keys, kept until its reset), so that call would map,
  bring and declare nothing and give the same directory, faults and slots.
- The generation changes, under the lock, when anything such a second call
  reads changes: the frame (its upkeep: faults, pages looked at again), the
  numbered copies, arenas and pools, the first change in a frame of the
  directory or of an arena chunk (pages brought in or given back by any list
  or landing come with it), the faults' sink on the card, the view heaps,
  the title buffers the builder may store in, the windows. A frame's first
  dispatch is never found done; nor a builder dispatch while fewer than 1,024
  pages are spare (it makes an arena first). A new host list (a cut, a pass
  of ours) or the title's reset forgets all.
- A call that leaves a packed structure's view for the list's next call (as
  `ready` does: the next call naming it makes its view ready as any other's)
  is not kept, so that next call still runs.
- A page that has a copy and is committed is not asked of the write watch
  again (`Memory::possible_held`); the working-set question stays.
- A landing's copies (the directory, every numbered copy, the arena chunks
  it brings up: 60-90 refreshes) are declared again only when that set
  changed or title memory was written in the list since; else each refresh
  was found declared one by one, for every structure, under the lock.
- The three vectors of a dispatch's arguments are the list's, not made anew.

Not done: arenas made ahead of the dispatch that needs them (`another`
still makes a 64 MiB arena under the lock when fewer than 1,024 pages are
spare), and a long compute recording translated by several threads.

The memory line (every 10 s, "title memory by address: ...") ends, before
the faults' watch part, with:

    ; per frame <h> dispatches found done without the lock, <n> not, <g> generations (VICTORY_MEMORY_READY_MEMO=<0|1>); the lock waited for <w> times in <ms> ms a frame by lists, <w> times in <ms> ms by submissions

"dispatches that read" and "that build" count those found done too. The
hit rate is h / (h + n). A wait is counted only when the lock was taken by
another; "by lists" is `ready`, "by submissions" the landings
(`Memory::land`).

What a run should compare, `VICTORY_MEMORY_READY_MEMO=0` against on: the
hit rate and the lock's waits on the memory line; the longest compute list
and its ms on the thin line, and the threads' ms a frame; the same
"structure builder calls per frame"; "pages that had no copy" not higher and
no new burst of "shaders touched pages that had no copy"; the reflections as
before.

Tests: `cargo test -p victory-gpu --lib memory` (a dispatch named before is
found done and not after another generation, list, heap or argument; a
frame's first dispatch never is; what makes another generation; with a
device, the same results with the memo on and off), `draw` (a replay forgets
what was found done).
