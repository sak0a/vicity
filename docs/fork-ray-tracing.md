# Ray tracing in this fork: what the title does and what has been built

Status, 2026-11-25, midday: **with `VICTORY_BVH_BUILDER=1` rooms get their
indirect light** (runs light-10, light-11, n19), for some 40 ms more of the
card's time a frame (the dorm: 75 of 90 ms busy against 34 of 64). Off by
default. **`VICTORY_AMBIENT=1`** puts an estimate of that light in its place
for next to nothing (below).

## What the title does

The title's indirect light (probes, bounce, reflections) and the
shadows of its lamps and sun are ray traced. Without them, anything the sun
does not hit directly is black: interiors, the shadowed side of a face, rooms
lit only by lamps.

The title does not use a ray-tracing API:

- Traversal is ordinary compute-shader code: a per-thread stack in shared
  memory, and loads through raw 40-bit addresses of title memory.
- The static world's acceleration structures ship pre-built in the title's
  data, in the console GPU's native node format (64-byte nodes: box nodes with
  four children and 16-bit float bounds, 128-byte box nodes with 32-bit float
  bounds, triangle nodes, instance nodes). They are unpacked on the GPU.
- A set of builder programs (from the title's `XboxBvhBuilder.dll`, 52 compute
  programs) builds and refits the dynamic structures on the GPU every frame.
- Only the per-node test is hardware: the instructions
  `image_bvh64_intersect_ray` and `image_bvh_intersect_ray`. One call tests a
  ray against a box node's four children (returning the hit children, nearest
  first) or against a triangle node (returning the intersection's numerator,
  denominator and barycentric numerators).

So mapping this onto the host's own ray tracing (DXR) is not practical: the
layer would have to know the geometry behind structures the title never
describes to it, and the traversal loops live in 64 of the title's own
programs. This fork runs the title's builder and traversal as translated
shaders and emulates the one instruction.

## What this fork adds

1. **The builder programs translate** (all 52, with host pipelines on the RX
   7900 XTX; the title creates 53 such pipelines). They pass buffer addresses in a spilled parameter table
   rather than in descriptors. Added: the spilled user-data table, root
   unordered-access views (translator and host binding), byte and 16-bit buffer
   accesses, and several control-flow shapes.
2. **Title memory by raw address from shaders.** A directory with one entry per
   64 KiB of title address space leads a shader to the layer's host copy of
   that memory; loads, stores, atomic add/sub and float min/max go through it.
   Before a dispatch the host makes ready the memory its root views and root
   constants name.
3. **The ray test, emulated in DXIL.** Four slab tests and a sorting network
   for box nodes; a watertight ray/triangle test for triangle nodes; both forms
   of the instruction. A plain Rust reference lives in
   `crates/victory-shader/src/bvh.rs`; tests run the emitted DXIL on the GPU
   over 311 ray/node cases and compare with the reference bit for bit.
4. **The trace and shading programs translate** (59 of 64 trace programs, and
   the irradiance-cache shading program). This needed lane masks treated as
   plain numbers on some paths, and exact forms for programs written for
   64-lane waves running on a GPU with 32-lane waves.
5. **A safety rule on the host side.** The builder's stages run only while
   every builder pipeline the title has created has a host pipeline; otherwise
   none run (`VICTORY_BVH_BUILDER=1` asks for it; `VICTORY_BVH_QUARANTINE=1`
   also keeps the builder's stores out of title memory, for a first test). A
   partly working builder wrote garbage bounds into title memory and crashed
   the title.

## The structures (from dumps of the arenas, `VICTORY_MEMORY_DUMP`)

- Header, 64 bytes: dword 0 the version 6 in the low half and marks in the high
  (0x8000 bottom level, 0x4 updateable, 0x2 built offline, 0x100 still packed;
  names per the SDK traversal code, see `xbox-api-notes.md`),
  dword 1 the size in 64-byte nodes, 3 the number of elements, 4-9 the bounds,
  10 the offset of the box nodes, 12 the root's node pointer, 13 the offset of
  the elements, 14 the offset of the parent table (from the header; the static
  ones' index counts the leaves too, so it is negative).
- An instance is 128 bytes at the top level's offset 13: a 3x4 matrix in dwords
  0-11, id and mask, flags, the root pointer (bit 30, "scaled local space", set
  for static ones), the
  bottom level's address in 256-byte units.
- The static world's structures are shipped **packed ("dehydrated")** and
  unpacked in place, once, by DecompressHeader, Box32/Box16Rehydration and
  LeafRehydration when they have been streamed in (3,000 in the opening).
- Dynamic ones are built, their compacted size read back by the title from a
  small buffer, and copied to a place of that size.

## How title memory by address is held (`memory.rs`)

Pages of 64 KiB in arenas on the card, whole title buffers in their own copies,
pages with small title buffers as windows of title memory. The module's
comment has the rules. In short: what the builder stores stays on the card
(only small title buffers it was given to write come back); a packed structure
goes up whole when the builder comes to it; title buffers take its stores only
after it was given them as an unordered access view.

| variable | does |
|---|---|
| `VICTORY_BVH_BUILDER=1` | the builder's stages run |
| `VICTORY_BVH_FENCES=0` | no fences around the builder's buffer atomics (beloooo's 72e748ea has them too) |
| `VICTORY_BVH_SIZES_WAIT=1` | submissions that ask for structures' sizes are waited for (off: no help, slow) |
| `VICTORY_BVH_SIZE_ANSWER=0` | compacted sizes are not answered at the builder's call (default with the builder: answered, see Known gaps) |
| `VICTORY_BVH_SIZE_ANSWER_AT=call\|submit` | when an answered compacted size goes into its slot. `call` (default again since 2026-12-02, run ab13-slots-diag): during the builder's call, the earliest store, so a read never finds an answer older than the build's own. `submit`: when the title submits the list the build was recorded into (its `ExecuteCommandLists`, before the call returns); a list not seen submitted has its answers put at the end of the frame of the call (build recorded into no list) or of the frame after it. Every build; one INFO line at start names the mode when sizes are answered (see Known gaps) |
| `VICTORY_BVH_SIZE_ANSWER_OVER=<n>` | the size put into a compacted-size slot is the largest of the build's own bound and the own bounds (never the raised values, so nothing ratchets up) of the same slot's previous `n` asks, each only if made at most 2 frames before (1; `0`: the own bound alone, as before; at most 8). The title reads either of two consecutive answers, so each is at least the bound of the build it copies. Every build; one INFO line at start names `n`; the log line counts `raised` and `raised_bytes` |
| `VICTORY_BVH_SIZE_HOLD=<frames>` | the most frames an answered slot keeps the builder's late store out (120); a hold ends earlier when its stores have been kept out or the title writes the slot |
| `VICTORY_BVH_BOUNDS=0` | the builder's accesses are not bounded |
| `VICTORY_BVH_TRACE=1` | logs what sizes are asked, when they came, and the copies (diagnostics) |
| `VICTORY_BVH_QUARANTINE=1` | nothing it stores comes back to title memory |
| `VICTORY_MEMORY_CARD_MB` | the most of it on the card (4096) |
| `VICTORY_MEMORY_CARD_SHARE` | on the card only while the card's memory is under this share of its budget, in percent (97) |
| `VICTORY_ARENA_STAGING=1` | each arena of the unified pool has a 64 MiB staging buffer in the PC's memory, as before (default: none, the arena is its own CPU side; `docs/ray-tracing-cost.md`) |
| `VICTORY_UP_QUEUE_KEEP_MB` | the up queue's buffers (`-Fast`) hold at most so much (256; `0` unbounded): unbounded they grew to 2.3 GB with the builder and put the card over its budget (`docs/ray-tracing-cost.md`) |
| `VICTORY_MEMORY_DUMP=<folder>` | a file `go` there writes the arenas out into `<folder>/dump-<frame>/`: `arena-<n>.bin` for every arena and `pages.txt`; then `go` is deleted, so another `go` makes another dump (any number in a run). `pages.txt` has `walked <address>` (what the reading programs were given in the last 8 frames), `built`, `packed`, `frame`, `faults <taken from faults> <cap in all, 0: none>`, `reader <program> <addresses>`, then `<title page> <arena> <offset>`, then the pages the directory gives title buffers' copies: `buffer <title page> <copy> <offset in the copy>` (`<copy>`: the directory's number of the copy, its view slot + 1) and `window <title page> <copy>` (windows of title memory outside buffers). Per title buffer's copy with pages there a line `buffer_source <copy> <kind> <start> <bytes>`, and its bytes in `buffer-<copy>.bin` if it has at most 4 MiB (256 MiB of them in all). They are read from the copy's CPU side when the dump is asked, not copied on the card with the arenas. `<kind>`: `shared` the copy is in the PC's memory and the card reads and writes it there (its bytes as the card has them, but for submissions still running), `cpu` the copy is in the card's memory and this is its CPU side (may be older), `title` title memory in place, `none` not written (too big, or past the 256 MiB). All arenas are copied in one list when the PC's memory for them can be had (2 GB for 30 arenas, given back once written); if not, the rest come in later frames and the log line says they are not all of one frame. The files are written on a thread of their own; the log says "title memory by address: the arenas are written out" with `arenas=<n>` and the folder (diagnostics; `memory.rs` `mod dump`) |
| `VICTORY_MEMORY_FAULTS_ALL=<n>` | the most pages taken from the faults in a run, decimal (2048; `0`: no cap). Once it is reached shaders write their faults into a buffer on the card that nobody reads, and a page a ray touches that is not there is never brought in. Above 2048 or with no cap the faults leave the last 1,024 of the 49,152 pages for the builder. Every build; an INFO line at start names the caps when they are not the defaults |
| `VICTORY_MEMORY_FAULTS_FRAME=<n>` | the most pages taken from the faults in a frame, decimal, at least 1 (128). Every build |
| `VICTORY_MEMORY_FAULTS_WATCH=1` | past the cap in all the faults are still read every frame (no buffer on the card instead) and counted, nothing is brought in: the ten-second line then ends with "; past the cap (VICTORY_MEMORY_FAULTS_WATCH, <n> frames) per frame <a> pages touched that had no copy, <b> of them the title's, <c> not; some of the title's [...]" (up to 12 addresses, spread). To measure what rays touch that is missing without changing what is held; the fault stores keep crossing the bus. Every build |
| `VICTORY_BVH_CALLS=<file>` | each call of the builder DLL is appended to the file as a line, to join with a dump offline (see "The calls file" below). Every build. Unset, nothing is wrapped for it. Set, the wrappers of `bvh_probe.rs` and `bvh_sizes.rs` are bound even when counting or answering is off; sizes are then not answered (`victory-gpu` `bvh_calls.rs`) |
| `VICTORY_BVH_PROBE` | the title's calls of its builder DLL counted (builds and refits by level, triangles, instances, flags, copies, rehydrations), a line every 5 s; on with the builder, `0` off (`victory-hle` `bvh_probe.rs`) |
| `VICTORY_RT_STAMPS=1` | timestamps around every builder and structure-reading dispatch in an ordinary run: the card's ms a frame of each, with the costliest programs, every 5 s; the programs that run the node test also count the lanes a loop limit stopped, at the end of the same line ("; lanes cut at the loop limit <n> per frame; most: <program> <n>, ..."; a translation of their own, keyed apart) (diagnostics; `host/rtstamps.rs`) |
| `VICTORY_LOOP_CUTS=1` | every compute program with a loop counts the lanes a loop limit cut (each such lane adds 1 to a root UAV of the program's own, pointed at a dword per dispatch, read back once its list has run); every 5 s an INFO line of its own, "loop cuts on the card per frame (VICTORY_LOOP_CUTS): <n> lanes cut in <d> dispatches of <p> programs; most: <program> <lanes> in <dispatches> (limit <limit>), ...; <s> programs with loops not counted": per frame, up to 16 programs, most lanes first, named as the stamps name them, the limits of a program's loops as `256/4096` when they differ; "not counted": programs whose counter had no room in the host root signature's 64 dwords, translated without it. Then "; <n> dispatches past the per-list capacity not counted" past 4,096 counting dispatches in a list, "; <n> dispatches whose counts did not read back" if a read-back failed. Every compute program with a loop is translated in the counting variant, keyed apart in the shader cache (the first run with it translates them anew); pixel programs are not counted (a UAV in a pixel shader costs it its early depth test, and the graphics root signature is shared with the vertex stage). Independent of `VICTORY_RT_STAMPS`; with both, the stamps' cut lanes count the timed programs' loops whatever they walk (diagnostics; `host/loopcuts.rs`) |
| `VICTORY_BVH_LOOP_LIMIT=<n>` | the iteration limit of a compute loop that runs the node test (a traversal), decimal or `0x` hex, at least 16 (default 256; `0` or `off`: the compute limit, 4,096, as before); the other loops keep theirs, and `VICTORY_SHADER_LOOP_LIMIT` (diagnostics) overrides it. Every build; a translation change, keyed in the shader cache; translator version 13; one INFO line at start names the limit in effect (`docs/ray-tracing-cost.md`, 2026-12-02) |
| `VICTORY_BVH_PAGE_REUSE=0` | the node test looks the second half of a 128-byte box node up in the directory again, as before (default: read through the first half's copy unless the node crosses a 64 KiB page; a translation change) |
| `VICTORY_BVH_INVERTED_MISS=0` | the node test enters a present child's inverted box (minimum above maximum on an axis) as the box between its corners, as before (default: missed, as AMD GPURT's `fast_intersect_bbox` does; a translation change, keyed in the shader cache; translator version 12) |
| `VICTORY_UPLOAD_LOW=0`, `VICTORY_LENT_HEAP=0` | lists' upload memory above 2^40, no view heap for lists without one, as before |
| `VICTORY_PLACED_FORWARD=1` | a submission that brings another host copy up to date over the bytes of a copy at its place in a flight in the air (one a fill went through, `VICTORY_PLACED_THROUGH`) does not wait for that flight: after its refreshes the copy's bytes, read on the CPU when the copy was prepared, go into the reader's CPU side where they differ from what title memory held then, oldest copy first. Waits as before (off, the default) where the copy's source was not read on the CPU, something else in the air writes those bytes (a shader's declared write, a read-back, a texture, a value behind a flight, a copy done on the card, a flight being landed, a newer copy title memory took), the reader is not in the PC's memory, or `VICTORY_PLACED_OTHERS=2`. Every build; per frame one INFO line "copies at their place forwarded per frame (VICTORY_PLACED_FORWARD=1): ..." (`host/early.rs`, `docs/ray-tracing-cost.md`, 2026-12-02) |
| `VICTORY_CARD_STEPS_FORWARD=1` | with `VICTORY_PLACED_FORWARD=1`: `VICTORY_CARD_STEPS=2` does a submission's fills of what flights write on the card even when it reads through another host copy what a copy at its place put, if all of that is forwarded (off, the default: refused, "what flights put through one host copy is read through another", and the fill waits for the flights). Counted at the end of the forward line: "submissions taken to the card past a forward" |

Every ten seconds the log has a line "title memory by address: ..." with pages,
dispatches, faults and what came; "faults in all <n> of <cap>" (or "of no
cap") counts the pages taken from faults so far against the cap in all.

### The calls file (`VICTORY_BVH_CALLS`)

One line per event. Each line is `<kind> <frame> <ms>` and then fields.
`<frame>` is the frame counter (`frame.rs` `current`) at the call, on the
title's thread. `memory.rs` takes its frame from the same counter, so it
compares with the dump's `frame <n>` and `built` lines. The host records the
title's list a frame or two after the call, so a `built` frame can be that
much later than the `build` line. `<ms>` counts from the process start.
Addresses are hex with `0x`; a zero address is `0`. The file is appended to:
a `run <frame> <ms> pid=<n> unix=<seconds>` line starts each run. It is
written out once a second and at exit.

- `build <frame> <ms> level=<top|bottom> flags=<hex> geometries=<n>
  triangles=<n> instances=<n> dest=<addr> source=<addr> update=<0|1>
  scratch=<addr> bound=<bytes|?> size_slot=<addr|0> size_answered=<bytes|0>
  size_own=<bytes|0> posts=<n> shape=<hex|?>`: one per element of a batched
  build. `size_answered` is the value put in the slot, `size_own` the build's
  own bound (they differ where `VICTORY_BVH_SIZE_ANSWER_OVER` raised it).
  `bound` is the build's own bound when a size was answered, else the largest `ResultDataMaxSizeInBytes` the
  title's prebuild calls were told for that shape (`?`: none known; no new
  call into the DLL is made for it). `size_slot` is the first postbuild
  slot of the compacted-size kind. `posts` counts the element's postbuild
  descs. `shape` is the key `bvh_sizes` keeps bounds by: the builder object
  and the inputs' shape, without addresses. Triangles of geometry without
  indices are its vertices over 3.
- `build_unread <frame> <ms> count=<n> descs=<addr>`: a batch that could not
  be read.
- `prebuild <frame> <ms> level=… flags=… geometries=… triangles=…
  instances=… result_max=<bytes> scratch=<bytes> update_scratch=<bytes>
  stream=<0|1> shape=<hex|?>`: `stream` says whether the title passed a
  stream desc (the build names none, so bounds told with and without one
  share a shape).
- `copy <frame> <ms> dest=<addr> source=<addr> mode=<n>`: D3D12's modes,
  0 clone, 1 compact, 2 visualize for tools, 3 serialize, 4 deserialize.
  The probe's line counts 0, 1 and the rest.
- `rehydrate <frame> <ms> count=<n>`, then per structure (at most 4,096)
  `rehydrated <frame> <ms> <dest> source=<addr> value=<hex>`. `value` is the
  call's 64-bit array entry for it; what it means is not known.
- `compacted <frame> <ms> slot=<addr> value=<bytes> answered=<bytes>`: the
  builder's late store into an answered slot was kept out of title memory.
  `value` is the compacted size it stored. `partial=1`: only part of the
  slot was in what landed, so `value` is partly ours.
- `hold_end <frame> <ms> slot=<addr> why=<why>`: a hold ended otherwise than
  by its stores. `other_write`: title memory no longer held our answer.
  `age`: `VICTORY_BVH_SIZE_HOLD` frames went by. `other_ask`: a later build
  asked the slot for another kind of information, or for a size whose bound
  was not known. `unmapped`: the slot's memory was gone at a later answer.
- `answer_stored <frame> <ms> slot=<addr> value=<bytes> at=<submit|frame_end>
  asked_frame=<n>`: an answer went into its slot
  (`VICTORY_BVH_SIZE_ANSWER_AT=submit`); `value` is the value stored. `at=submit`: the
  title submitted the list the build was recorded into (or a later build
  into the same slot, whose answer must follow this one). `at=frame_end`:
  the list was not seen submitted by the end of the frame after the call
  (of the call's frame, for a build recorded into no list). `asked_frame`
  is the frame of the call, the `build` line's frame. The `build` line's
  `size_answered` is what was worked out at the call; it is in the slot
  only from its `answer_stored` line on. With `call` there are no
  `answer_stored` lines: the answer is in from the `build` line on.

The DLL has no separate postbuild-info call (its exports: the batched and
single builds, copy, prebuild info, three rehydrations, two validations,
`Set64BitMortonCodes`), so there is no `size_ask` line. The title imports
only the batched build, copy, prebuild info, the batched rehydration
(`Batched2X`) and `Set64BitMortonCodes`; the first four are wrapped, so
every build, copy and rehydration it asks for has a line.

## Known gaps

- Dynamic structures overlap each other (8 of 65 good in run light-10, 48 of
  275 in light-15). Part of the cause, run light-11's trace (`VICTORY_BVH_TRACE=1`): the title asks for a new
  structure's compacted size, reads it one or two frames later without looking
  whether it is there, takes memory of that size and has the structure copied
  into it. Our submissions land up to two frames late; the title read what the
  slot held before, another structure's size, and the copy wrote over the
  neighbours. Waiting for a submission that asks (`VICTORY_BVH_SIZES_WAIT=1`)
  did not mend it and costs some 20 ms a frame (light-15): the title asks in
  every frame, and what it read was as old as before. Since 2026-12-02 the
  size is answered at the call (`VICTORY_BVH_SIZE_ANSWER`, on with the
  builder; `crates/victory-gpu/src/bvh_sizes.rs`, after jaxe PR #131): the
  builder's batched build and prebuild info are wrapped at import binding,
  each compacted-size slot gets the builder's own bound for those inputs
  (`ResultDataMaxSizeInBytes`, remembered from the title's prebuild calls
  by builder object and input shape, the largest told where the title
  passed different stream descs: the batched build names none we read)
  before the real call, and again after it while the slot still holds that
  call's answer (a generation per answer). The builder's late store into
  the slot is kept out of title memory until as many stores as answers put
  there have been kept out, the title writes the slot itself, or
  `VICTORY_BVH_SIZE_HOLD` frames (120) have gone by. Both ways what shaders
  wrote reaches title memory keep it out: `shadow.rs`'s `put_changed`
  (copy-backs, and the relay's merges with `VICTORY_LAND=0`) and
  `land.rs`'s `piece_with` (the relay's pieces with `VICTORY_LAND`, on by
  default: in a default run the slots' small buffer, under the 1 MiB of
  `VICTORY_CARD_BUFFERS_MIN_MB=1`, is a copy in the PC's memory and lands
  there through `Shadow::land_back`), which cuts a held slot out of the
  piece's parts. Either one near answered slots holds their lock across its
  write, so it cannot put bytes read before an answer over it. Not kept
  out, by design: what the title's own copies write (read-backs, texture
  read-backs, copies done on the CPU), which ends the hold as the title's
  own write does; and title memory in place (`VICTORY_PORT_CONSTANTS=1`'s
  32-bit heap), which the card writes itself: a slot there could not be
  kept. The cost is pool room (each compacted structure takes its
  uncompacted bound). Not yet measured in a run: look for "compacted sizes
  answered at the builder's call so far" in the log (`extra_reserved_bytes`
  against `kept_compacted_bytes` is the extra pool room,
  `ended_by_other_write` and `ended_by_age` how holds ended) and, with
  `VICTORY_BVH_TRACE=1`, asks marked "(answered at the builder's call)".
  Working, `kept_out` grows with `answered` and `ended_by_other_write`
  stays small; `kept_out` near 0 with `ended_by_other_write` near
  `answered` says the stores come some other way (the slot in place, say).

  2026-12-02, run ab12-calls (calls file `D:\victory-runs\ab12-calls.txt`,
  dump `ab11-dumps\dump-8992`): the answer went in too early. The title
  reuses its slots every frame: 11,989 of some 21,000 slot asks come one
  frame after the last ask of the same slot. It issues the compaction copy
  two frames after the build (3,034 of 3,052 copies), before that frame's
  builds. It sizes the copy's destination with what it read from the slot
  during the frame after the build. On the console the card writes the
  slot when the list with the build runs, so in that frame the slot still
  holds the earlier build's size, even after the title has recorded the
  next build into it. We wrote at the call: when the title read after its
  next call, it got the later build's answer. From the room between the
  copies' destinations: 399 copies got their own build's answer (slot not
  asked again), 47 their own although the slot was asked again, 53 a later
  build's. One example: room 382,976 bytes for a build whose own bound was
  7,003,136 (34,325 triangles). In 598 of 3,052 compactions the slot held
  less than the structure's real compacted size when the copy was asked,
  and the copy wrote megabytes over the neighbours. In the dump, 656 of
  4,452 instances name a bottom level whose header another structure wrote
  over. Rays walking them hit the loop limit ("lanes cut"), and lighting is
  wrong. Since then the answer goes in when the title submits the list the
  build was recorded into (`VICTORY_BVH_SIZE_ANSWER_AT=submit`, default;
  `queue.rs` `execute` calls `bvh_sizes::submitted`), before
  `ExecuteCommandLists` returns. The builder's `list` argument is the same
  object the title submits. A list not seen submitted has its answers put
  at the end of the frame after the call (`frame.rs`, when the frame
  counter moves). A slot's answers go in in the order of the calls. Its
  hold begins when the answer goes in, not at the call. The log line gains
  `stored_at_call`, `stored_at_submit`, `stored_at_frame_end`, `dropped`
  and `waiting`. Not yet measured in a run. If copies still get a later
  build's room, the title reads the slot after it submitted the next
  build's list in the same frame; the next step would be to put an answer
  in only when the frame after its submission begins.

  2026-12-02, run ab13-slots-diag (calls file `D:\victory-runs\ab13-calls.txt`,
  21,836 answers, all stored at submission): the store at submission was
  measured and did not help: 112 compaction copies still got a later build's
  answer as their room (132 with the store at the call), and 51 got less
  room than the structure's real compacted size (71 before). The title reads
  the slot on another thread during the frame after the build, before or
  after the next build's answer goes in (the later answer when that frame is
  long, median 113 ms; its own when it is short, median 43 ms), so no time of
  the store is safe; the room was always the build's own answer or the next
  one's, never an earlier one. So the answer is now the larger of two
  consecutive bounds of the slot (`VICTORY_BVH_SIZE_ANSWER_OVER=1`, default),
  put in at the call again (`VICTORY_BVH_SIZE_ANSWER_AT=call`, default). The
  cost is about 35-45% more reserved room for compacted structures, measured
  from the log as 2.7-3.0 GB against 2.0 GB cumulative over a 7 minute run.
- What a structure that was written over says of its size sent the builder's
  copy of it through gigabytes of other structures; bounded now
  (`VICTORY_BVH_BOUNDS`). Pages touched that are not there: 2,500 a frame
  before, 90 after (the dorm).
- The card's time in the dorm with the builder (timing run light-13, title's
  commands 84 ms): `CopyForBVHUpdate` 13.3 ms in 63 dispatches (before the
  bound), traces 24 ms (`RaytraceVBuffer` 7.9, screen probes 6.4, irradiance
  cache 3.5, primary probes 2.3, shadows 1.6).
- Captures made on 2026-11-25 (builder on or off) hang the card in a replay
  (cause unknown; do not try).
- Five shadow-mask trace programs do not translate (a structure's address out
  of a descriptor picked from the heap by a computed index: the host would have
  to give a table of addresses by slot). The title did not create them in any
  run so far.
- An access to a page that is not there is lost (a read gives zero, a store is
  dropped).
- Not publicly documented, and assumed: the instruction's rounding, the order
  of two boxes entered at the same distance, and the result for a ray exactly
  through an edge.
- A present child's inverted box (minimum above maximum on some axis): the
  slab test takes each axis's near and far as the minimum and maximum of its
  two plane distances, which is the same for a box and its mirror, so it used
  to be entered as the box between its corners. AMD's software stand-in for
  the hardware test (GPURT `fast_intersect_bbox`, `IntersectCommon.hlsl`)
  picks entry and exit planes by the sign of the inverse direction, which
  makes such a box an empty interval: a miss. Both the reference and the
  emitted test now miss it (`VICTORY_BVH_INVERTED_MISS`, on; `0` restores the
  old rule). A reading of AMD's source, not a measurement of the console;
  GPURT still enters a box inverted by at most its few ulps of growth, this
  does not. Ported from ProjectLeonida/mandy PR #3036 by upipibi, a port of
  HQasper's `VICTORY_BVH_INVERTED_MISS` (VIctory-NVIDIA 72230a3e1); the
  randomized comparison with GPURT's rule is `bvh::tests`.

## Without rays: the stand-in (`crates/victory-gpu/src/ambient.rs`)

Without structures every ray misses. The title's program that resolves the
diffuse light of its screen probes (`CS_ScreenProbes_TemporalResolve_*`, list
184 of a frame) then leaves the sky's light outdoors, nothing indoors, and in
blocks of tiles what the probes' memory held. `VICTORY_AMBIENT=<share>` raises
it to an estimate right after that program: the title keeps, for its own screen
traces, the light visible surfaces send out (`CS_CacheScreenSpaceRadiance`,
1280x720, the frame before); its mean in 64x36 cells is gathered at 160x90
points, each cell weighted by the share of the surroundings it covers, as a
directional value; each pixel takes it between the points by depth, with its
normal and a shade in creases. So level and tint follow the hour, the room and
its lamps.

The estimate is only what the screen shows: out of doors, looking down at the
road, it falls to dark asphalt while the title's probes still hold the sky's
light, and bounding the title's light by four times the estimate made car,
road and trucks nearly black. So the title's own light decides: each frame
the median of what its resolve left on the surfaces seen (the "typical
light": about 0 indoors, where it leaves black; 2.6 by day in capture-3,
against a screen mean of 1.9) is taken, and what the program left counts up
to four times the estimate or the typical light, whichever is more. It is
raised only by the share of the estimate the typical light does not give
(all of it indoors, as before) and where it is far below its typical light
(blocks left black). In capture-3 with the estimate cut to a tenth (the
replay's `--ambient 0.08`, a view that shows only asphalt) the old rule
darkens 10.8 % of the pixels by more than a tenth (37 dB against the
presented frame); the new one none (the same picture as the title's own).

At night the title's light is low and the estimate fills most of it, so a
lit sign or sculpture coming into view lifted the light everywhere, then
the slow mean let it sink back ("pumping"). Now no cell counts for more
than the tenth brightest cell or four times the middle one, whichever is
more; what it has above that lights only points near it. Rises of the slow
mean take four times as long as falls, and while the cells are brighter
than the slow mean they are scaled down to it. In capture-1 (night) a bright
region of 1 % of the screen (the replay's `--ambient 0.8,light=2`) raised
the fill light away from it by 51 % with the rule before (`,before`) and
by 4.5 % now, while next to it the fill light still rises (0.018 to 0.032).
The bright cells already in view count for less too: the fill light there
is 13 % lower than before without the added region.

Where it can be put, and the crease shade, are beloooo's (VIctory-Belobug-AMD
06031237, 4f45ab88, cd9f78ce); `VICTORY_AMBIENT=constant:<level>` is that
fork's constant.

| variable | does |
|---|---|
| `VICTORY_AMBIENT=<share>` | the estimate, 1 all of it (unset: the title's own) |
| `VICTORY_AMBIENT=constant:<level>` | the same light everywhere |
| `VICTORY_AMBIENT_CAMERA` | on: read each view's near plane and vertical field of view from its view constants; `0` or `off`: fixed 0.1 m and 0.45 as before |
| `VICTORY_AMBIENT_SHADE=<strength>,<metres>` | the creases (1,0.3 with real camera; 1,0.6 with `VICTORY_AMBIENT_CAMERA=0`) |
| `VICTORY_AMBIENT_ALPHA=<multiple>` | bounds the alpha light froxels (`CS_SpatialFilterAlpha`, glass, smoke, particles, haze) indoors to a multiple of the light around, leaving outdoors, windows and zeros alone (default/on: 2; `0` or `off`: off) |
| `VICTORY_AMBIENT_AIR=<multiple>` | what the air scatters is bounded by a multiple of the light around (off: the brown veil in the day room stays with it, light-14) |

It is off while the builder runs.

### Reflections

What surfaces reflect is one image of the picture's size (R9G9B9E5; capture-2
#2361, copied to #2314 that lighting reads). The probes' resolve
(`CS_ScreenProbes_TemporalResolve_ReflectiveCaustics`, list 215) writes it for
rough surfaces; for smooth ones the title marches rays on screen and traces
the rest (`CS_RayPrePass_Opaque_SSR`, `CS_RaytraceVBuffer_*`, list 203), shades
hits (`CS_RaytracingResolve`, 236 material variants) and misses
(`CS_RayMiss`, the sky probe), takes the screen's hits (`CS_ResolveScreenSpace`,
list 212), filters (`CS_SpatialFilter_Std`, `CS_SpatialFilter`) and resolves
them over time (`CS_TemporalResolve2_Opaque_FrameStatistics`, list 218, run
indirectly), then blurs and keeps history (`CS_BilateralBlur`,
`CS_UpdateHistory`). Without rays every miss is the sky: indoors a glossy floor
shows a bright, speckled blue-white sky.

`VICTORY_REFLECT_STANDIN=<share>` (off by default; the overlay's Lighting tab:
"Reflection stand-in", "limit", "floor") runs right after that resolve: what
each pixel reflects is bounded by a multiple of the light the estimate has for
the reflected direction (its harmonics at the 160x90 points, taken along the
reflection of the view about the normal from depth), except the share of that
direction where the sky is seen (cells at the far plane, by the points around
for directions into the picture and by eight bands of height of the view for
those back towards the eye: then the title's value stays). In a view with sky
in more than a few hundredths of it (out of doors) the title's reflections
stay altogether: its sky probe is roughly what is seen there, and what lies
behind the eye is unknown. Looking down at the road there is no sky in the
view, so the view also counts as out of doors where the title's typical
diffuse light (above) is from a tenth to a quarter of the screen's slow mean
or more (1.4 by day in capture-3, about 0.4 at night in capture-1, about 0
indoors), and the bound is never below twice the typical light. So outdoors it changes nothing (capture-2, street
at sunset: 74.9 dB against the replay without it, which differs from itself by
~70 dB between runs); without that rule (the replay's `--reflect 1,2,0,0`, what
it does indoors) the metal pole and the shaded truck reflect the warm street
around instead of a pink sky (33 dB, 4.4 % of pixels). It needs the estimate
(`VICTORY_AMBIENT=<share>`).

Indoors, the out-of-doors rules failed in a cutscene (capture-1 of D:, a dim,
warm room with a window; characters' eyes a glowing blue-white strip, right
with the builder on). Eyes are lit by their material's tiled-lighting program
(`TL_PS_NoDir_PBR_MATERIAL_EYE_WETNESS`, then `PS_SSSResolve`), which reads
the reflections image at its pixel: the eye is smooth, its reflection a traced
ray's, and without rays a miss, the sky (3.56, 8.44, 21.6 at the left eye,
against a warm diffuse light of 0.13, 0.11, 0.09). The bound did not act
because the title's typical light (0.094: its screen traces find the lamp-lit
room) was 0.38 of the screen's slow mean, so the view counted as out of doors.
Against the title's sky probe (the cube `CS_RayMiss` samples, at (0, 832) of
the resolve's table; its mean over all directions, no sample above eight times
the median) the two differ by two orders: the street at sunset (capture-2) 0.75
against 1.64, 0.46; the cutscene 0.094 against 50.4, 0.0019. Now both rules
(sky in the view, the title's light) count only by that share, from 0.02 to
0.06 (`VICTORY_REFLECT_SKYLIT`, on; the overlay's "Reflections: sky-lit
test"). The eye's reflection is bounded to (0.22, 0.52, 1.34) and its lit
value goes from (0.30, 0.37, 0.84) to (0.11, 0.10, 0.11); capture-2 is as with
the rule before (66.0 and 65.9 dB against the unchanged replay with this
build's `--ambient recorded`; the indoor bound alone, 37 dB).

The estimate's depth was the stencil's view until 2026-11-28: at (0, 464) of
the resolve's table the title has the stencil plane of the depth buffer
(X32_TYPELESS_G8X24_UINT); read as depth it put every point at the far plane,
so the stand-in had no normals (no directional term), no creases and no
places for its cells. The depth plane's view is at (0, 688) (and (0, 752) in
the reflections' resolve). Outdoors in capture-2 that changes 0.35 % of the
pixels (55 dB, the replay's `--ambient-depth 688`); indoors the creases now
shade corners (`VICTORY_AMBIENT_SHADE`, F8 turns them off).

| variable | does |
|---|---|
| `VICTORY_REFLECT_STANDIN=<share>` | on, the estimate times `<share>` (unset, 0: the title's reflections) |
| `VICTORY_REFLECT_GLASS=<share>` | bounds indoor glass reflections (`CS_TemporalResolve1_Alpha`, default/on: 1, `0` or `off`: off; shares limit, floor and sky-lit test) |
| `VICTORY_REFLECT_WATER=<share>` | bounds covered water reflections (`CS_TemporalResolve*Water*`, default/on: 1, `0` or `off`: off; shares limit, floor and sky-lit test) |
| `VICTORY_REFLECT_RAYMISS=<share>` | bounds missed reflection rays right after `CS_RayMiss` (1280x720, before denoising) using each ray's own packed direction (default/on: 1, `0` or `off`: off) |
| `VICTORY_AMBIENT_LIGHTS=<share>` | gathers nearby off-screen local lights from `CS_ShadowTileBalanceRTCost` into the ambient estimate so behind-camera lamps/signs still contribute (default/on: 1, `0` or `off`: off) |
| `VICTORY_AMBIENT_SECONDARY=<share>` | fills black probe misses and bounds indoor sky spikes in secondary views (`CS_ApplyProbeIrradiance`: pause menu, wardrobe, mirrors; default/on: 1, `0` or `off`: off) |
| `VICTORY_LASER_DEPTH` | on: marches weapon laser sights (`CS_LaserLightShadowRaytracing`) against cached 640x360 scene depth so lasers stop at walls (`0` or `off`: off) |
| `VICTORY_PARTICLE_DEPTH` | on: bounces ray-traced GPU particles (`CS_CollisionRaytraced`) off cached 640x360 scene depth (`0` or `off`: off) |
| `VICTORY_REFLECT_STANDIN_MOST=<multiple>` | the most a pixel reflects, times the estimate for its direction (2) |
| `VICTORY_REFLECT_STANDIN_LEAST=<multiple>` | darker than that times the estimate is raised to it (0: never) |
| `VICTORY_REFLECT_SKYLIT` | on: a view counts as out of doors only where the title's own light is a fair part of its sky probe's; `0` or `off`: by sky in the view or the title's light against the screen's alone, as before |
| `VICTORY_AMBIENT_LOCAL_GATE` | on: reflections and alpha froxels evaluate the outdoors/sky-lit gate per place from depth-aware smoothed local diffuse light (tunnel mouths, open garages, under bridges); `0` or `off`: whole-view median as before |
| `VICTORY_GLASS_SSR` | off by default (`1` or `on`: patches the title's reflection pre-pass mask `0x05 -> 0x07` at `+0x3592854` so glass can use `CS_RayPrePass_Alpha_SSR`; experimental) |

The frame replayer puts it into a capture recorded with `VICTORY_AMBIENT`:
`victory replay <capture> --reflect <share>[,<most>[,<least>[,<outdoors>[,<skylit>]]]]`,
with `--ambient-depth 688` for captures made before the depth fix.

## Where to look

- `crates/victory-shader/src/bvh.rs`: the reference for the node test.
- `crates/victory-shader/src/emit/lower.rs`: the lowering of the two
  instructions and of memory by address (`Lower::memory`).
- `crates/victory-shader/src/resource.rs`: address tracking for descriptors
  and raw addresses.
- `crates/victory-gpu/src/pipeline.rs`, `draw.rs`: the builder rule and the
  host side of root views and title memory.
