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
4. **The trace and shading programs translate** (all 64 programs with a node test, and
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
  (0x8000 bottom level, 0x4 compacted, 0x2 rehydrated, 0x100 still packed),
  dword 1 the size in 64-byte nodes, 3 the number of elements, 4-9 the bounds,
  10 the offset of the box nodes, 12 the root's node pointer, 13 the offset of
  the elements, 14 the offset of the parent table (from the header; the static
  ones' index counts the leaves too, so it is negative).
- An instance is 128 bytes at the top level's offset 13: a 3x4 matrix in dwords
  0-11, id and mask, flags, the root pointer (bit 30 set for static ones), the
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
| `VICTORY_BVH_SIZES_AHEAD=0` | a size the title asks of a structure whose size landed before is not written at once with that size (on by default) |
| `VICTORY_BVH_SIZES_EARLY=1` | a size the title asks of a build is answered at once: the structure's size that landed before, else the build's largest size (off; its first version made rooms dark, see Known gaps) |
| `VICTORY_BVH_BOUNDS=0` | the builder's accesses are not bounded |
| `VICTORY_BVH_TRACE=1` | logs what sizes are asked, when they came, and the copies (diagnostics) |
| `VICTORY_BVH_QUARANTINE=1` | nothing it stores comes back to title memory |
| `VICTORY_BVH_FAULT_PAGES=<n>` | pages held at a time from faults of the programs that walk the structures (8192, 512 MB); at the budget the oldest (128 frames or older) is given back for the new one and made again if it is still read. `0`: they count against the bound below, as before, which ran out a minute into the world and left every place visited later without reflections or bounced light (after fxceless/victory-fork 3e573d25) |
| `VICTORY_BVH_FAULTS_ALL=<n>` | pages taken from the builder's faults in all (2048). Do not raise it: run rtf-2 (no bound) gave every committed page a copy, still had 110-730 faulted pages a frame of memory that is not the title's, and filled the 3 GiB of pages in 4 minutes (reports/RT-FLICKER.md) |
| `VICTORY_RT_RESOLVE_LINE=0` | the title's ~1,000 per-material `CS_RaytracingResolve` pipelines are made and waited for like any other. On (default): a dispatch of one still being made is dropped at once, not waited for, and they are made in a line of their own behind the pipelines draws ask for, by at most three quarters of the workers (after fxceless/victory-fork 52dfd12e: 279 ms frames while they were being made, 54 after; untested here) |
| `VICTORY_MEMORY_CARD_MB` | the most of it on the card (4096) |
| `VICTORY_MEMORY_DUMP=<folder>` | a file `go` there writes the arenas out (diagnostics) |
| `VICTORY_UPLOAD_LOW=0`, `VICTORY_LENT_HEAP=0` | lists' upload memory above 2^40, no view heap for lists without one, as before |

Every ten seconds the log has a line "title memory by address: ..." with pages,
dispatches, faults and what came.

## Known gaps

- Dynamic structures overlap each other (8 of 65 good in run light-10, 48 of
  275 in light-15). Part of the cause, run light-11's trace (`VICTORY_BVH_TRACE=1`): the title asks for a new
  structure's compacted size, reads it one or two frames later without looking
  whether it is there, takes memory of that size and has the structure copied
  into it. Our submissions land up to two frames late; the title read what the
  slot held before, another structure's size, and the copy wrote over the
  neighbours. Waiting for a submission that asks (`VICTORY_BVH_SIZES_WAIT=1`)
  did not mend it and costs some 20 ms a frame (light-15): the title asks in
  every frame, and what it read was as old as before. In the code: the wait
  is at our submission of a list, but a queue holds lists behind a wait whose
  value is not there yet (`queue.rs`), so a list that asks can still be held
  when the title reads; with the wait, the copies made two frames after the
  ask had the right size and those made one frame after did not (33 of 154,
  all of them one frame after). `VICTORY_BVH_SIZES_AHEAD` (on by default)
  writes a size the title asks at once with the largest that landed for that
  structure before; `VICTORY_BVH_SIZES_EARLY=1` (off by default) also
  answers the slot of a structure with no size known yet, below.

### The sizes answered at once (`VICTORY_BVH_SIZES_EARLY=1`, `bvh_sizes.rs`)

The title builds its dynamic structures with the builder's
`BuildRaytracingAccelerationStructureBatched2X(list, count, descs)` (the only
build it imports). Each description (80 bytes, read from the builder's code)
is a D3D12 build description (destination at 0, the inputs at 8), the number
of postbuild descriptions at 0x30 and a pointer to them at 0x38 (a slot's
address and the kind of what is asked), and the XDXR stream description at
0x40. After the build the builder stores the compacted size (kind 0; the
current size, kind 3, is the same program) into the slot with a program of
one thread.

With the switch the launcher binds the title's import of the batch build to
a wrapper. For each description that asks a size, the wrapper asks the
builder's own `GetRaytracingAccelerationStructurePrebuildInfo` with the
description's inputs and stream description (what the builder does for its
own prebuild info) and stores `ResultDataMaxSizeInBytes` into the slot, in
title memory, before it calls the batch build. That is the size the build
itself was given memory for, so the structure fits in it compacted or not:
a slot the title reads before our submission has landed makes it take more
memory for the copy than it needs, never less, and one read after gets the
exact size the builder's program stored. Only while the builder runs, only
slots in title buffers, and only with the builder whose code was checked
(bytes at +0xae of the batch build and +0x40 of the prebuild info; another
builder leaves it off with a warning). The log says how many slots were
answered and their mean size; `VICTORY_BVH_TRACE=1` logs each one ("answered
at once").

What it may cost or leave: memory for the copies of structures read early
(the largest size against the compacted one; how the title's pool takes
that is not known, hence off by default); a slot that two asks share while
the first one's submission has not landed can still get the first one's
exact size after the second one's largest (with `VICTORY_BVH_SIZES_WAIT=1`
rarer). What to look at in a run: the "good" count of dynamic structures in
a dump, and the stray pointers a frame.

**In the game, 2026-11-28** (`-RayTracing`, that is `VICTORY_BVH_BUILDER=1`):

| run | settings | picture |
|---|---|---|
| A | no band, `VICTORY_AMBIENT=0` (the title's own traced light) | closest to the game without ray tracing; `play.ps1 -RayTracing` since |
| B | `VICTORY_AMBIENT_RT=0.7,1.5` + `VICTORY_BVH_SIZES_EARLY=1` | dark, shadows wrong |
| C | A + `VICTORY_BVH_SIZES_EARLY=1` | still dark, shadows wrong |

So the early sizes alone made it worse. The cause found in the code: the
first version wrote the largest size into the slot at every build, and
`VICTORY_BVH_SIZES_AHEAD` (on by default, `memory.rs`), which learns a
structure's size from what lands in the slot of an ask still waiting, saw
the next frame's largest there and took it for a landed size. Every
structure's known size became its largest, so at every ask the slot got the
largest, and a frame or two later the builder's exact size landed over it:
the slot went from one to the other and back in every frame, and what the
title read (and took memory of, and copied the structure into) depended on
when it read. With `VICTORY_BVH_SIZES_AHEAD` alone the slot holds the same
size before and after the landing for a structure refitted in place. The
copy itself takes its length from the structure's header, not from the
slot, so a larger slot does not make it read past the structure; whether the
title's pool of compacted structures runs out with larger sizes is not
known from the code.

Since then (2026-11-28) the early answer is the size that landed for that
structure before, when one did (the one `VICTORY_BVH_SIZES_AHEAD` writes),
and the largest only before that; an early answer seen in its slot is not
learned. The log line "sizes answered at once" counts `with_largest`, the
answers given before a structure's size was known. Still off by default:
to be tried in the game against run A.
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
- Every program of the title with a node test translates (64 of 64 in a
  `victory translate` of shaders.rpf, 2026-11-27: 20 `CS_RTShadowTrace`, seven
  `CS_TraceShadowRays_*`, eight `CS_ScreenProbes_TraceRays_*BVH*`, six
  `CS_RaytraceVBuffer_*`, two `CS_RaytraceShadows_*`, `CS_PPR_Raytrace`, the
  distant-shadow and laser ones, and others); the five that once did not
  translate are among them.
- Instance nodes: the trace programs test the pointer's kind themselves and
  run the instruction only when it is not 6, with all ones preset as the
  result (`CS_LaserLightShadowRaytracing` at 0x17c-0x1c8). So what the
  emulation returns for kinds 6 and 7 is not read; the hardware's answer is
  all ones (AMD GPURT), which fxceless/victory-fork 9a9091d1 took.
- Pages rays reach are made from the faults a frame late, and since
  2026-11-27 held in a budget that goes round (`VICTORY_BVH_FAULT_PAGES`):
  a page given back that is still read has one frame of zeros.
- An access to a page that is not there is lost (a read gives zero, a store is
  dropped).
- Not publicly documented, and assumed: the instruction's rounding, the order
  of two boxes entered at the same distance, and the result for a ray exactly
  through an edge.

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
its lamps. What the program left counts up to four times the estimate.

Where it can be put, and the crease shade, are beloooo's (VIctory-Belobug-AMD
06031237, 4f45ab88, cd9f78ce); `VICTORY_AMBIENT=constant:<level>` is that
fork's constant.

| variable | does |
|---|---|
| `VICTORY_AMBIENT=<share>` | the estimate, 1 all of it (unset: the title's own) |
| `VICTORY_AMBIENT=constant:<level>` | the same light everywhere |
| `VICTORY_AMBIENT_SHADE=<strength>,<metres>` | the creases (1,0.6) |
| `VICTORY_AMBIENT_AIR=<multiple>` | what the air scatters is bounded by a multiple of the light around (off: the brown veil in the day room stays with it, light-14) |

It is off while the builder runs.

### The probes' walk

`CS_ScreenProbes_ActivateRays` (39f0e9aeb156a61c, about 4 ms a frame on an
RX 7800 XT) does no ray tracing: for each probe it walks a box of cells of a
grid (t123), waiting on each read, for as long as cells have bit
`0x20000000`; the first without it ends the walk and sets bit 8 of the ray's
flags. `VICTORY_PROBE_RAYS_SHORT=1` makes those reads 0 in that program
alone (`crates/victory-shader/src/emit/probe_rays.rs`): every walk ends at
its first cell and every ray gets bit 8. What the programs after it make of
that bit is not known yet, so it is off by default; compare the picture with
it on (indoors and the sky's light outdoors) before making it the default.
The shader cache keys on it.

## Where to look

- `crates/victory-shader/src/bvh.rs`: the reference for the node test.
- `crates/victory-shader/src/emit/lower.rs`: the lowering of the two
  instructions and of memory by address (`Lower::memory`).
- `crates/victory-shader/src/resource.rs`: address tracking for descriptors
  and raw addresses.
- `crates/victory-gpu/src/pipeline.rs`, `draw.rs`: the builder rule and the
  host side of root views and title memory.
