# What was learned on the RX 7900 XTX (2026-11-23 to 2026-11-25)

One PC: i9-12900K (8 fast cores, 8 slow ones, 24 threads), 64 GB, Radeon RX 7900 XTX
24 GB, Windows 11, 1440p, Series X profile. Figures are of diagnostics builds with a
screenshot a second. Scenes are not the same from run to run, so read differences
under about 5 % as nothing. What a switch does is in the comment where it is read.

## Where a frame goes

Median of whole runs, same part of the prologue: 280 ms, then 124, 103, 75, now 46-65.
On the water (first boat mission) 46-53 ms.

The title needs 33 ms. Of a 55 ms frame on the water:

- **The thread that prepares submissions: 48 ms.** It is the wall. Steps of the lists
  18 (refreshes of host copies 10), steps done on the card 7, waiting for descriptor
  records 6, asking the write watch 5, copies in the card's memory 4, the title's bytes
  under shader writes 4.
- **The card: about 41 ms busy**, the next wall.
- **List calls: 36,000 a frame, 230 ms of work** spread over eight threads. In a street
  chase 67,000 calls and 430 ms.
- Descriptor records copied as plain bytes: 400,000 slots looked at, 40,000 mirrored a
  frame, most of them empty.
- Landing what shaders wrote: 16 MB a frame put as dwords, on a thread of its own.

## The one idea behind most of it

On the console the CPU and the graphics processor share memory. Here they do not, so
everything one writes and the other reads must be noticed and moved. Every large cost
is one of four: **noticing** writes of the title (write watch, guards), **noticing**
writes of shaders (hashes on the card, compares on the CPU), **moving** them, and
**waiting** until an order is safe. Gains came from making each of them narrower
(dwords, not pages), wider (threads, AVX2) or later (on the card, behind the frame),
in that order of size:

| What | Frame before | after |
|---|---|---|
| Descriptor records of draws' tables left to the draws | 280 ms | about 124 |
| Our hash passes over card copies, 64 threads a piece | card 79 ms | 66 |
| Preparing on a thread of its own, refreshes and records spread | 103 | 75 |
| List calls written down and translated by eight threads (`VICTORY_THIN`) | 75 | 68 |
| Submissions joined, card steps, textures sent ahead | 68 | about 63 |
| Title bytes under shader writes compared with AVX2 on six threads | 14 ms of it | 4-7 |
| Stores into guarded memory looked at first, fewer guards reset | 69 ms of threads' time | about 6 |

(Each figure is from the run in which it was measured; they overlap and do not add up.)

## Faults found, and what they were

- **Boats sank, the sea plane went under.** The ocean's height and displacement maps are
  textures that compute passes write and the title's physics sample on the CPU. They were
  never brought back to title memory. Fixed by Geckomacabre's read-back as merged in
  fxceless/victory-fork f5c03f3b; on by default here (`VICTORY_TEXTURE_BACK=0`: off).
  With it the boat stays up through a whole run; without it sank in every one.
- **A device loss about every 16 minutes**: a page fault inside a texture made in the same
  tenth of a second. A slot showed it before its upload had run.
  `VICTORY_SHOW_AFTER=1`; none in the sessions since (likely fixed, not proven).
- **A rare lost write** (6 of 200 runs of a stress test): a view was mapped between our
  look at its guards and our lock, and views were opened one after another. None in 603
  runs after.
- **Blocky patches**: indirect dispatches cut at 65,535 groups.
- **Square holes and dashed edges in shadows**: pixel shaders that read their quad's
  neighbours with wave reads; on AMD helper lanes take no part in them.
- **Cube reflections too blurred, wrong materials**: DXIL's `Log` is base 2, and
  normalized buffer codes were one step off.
- **Every ray missed**: the dispatch flag that says counts are threads, not groups.

## Measured and not worth it

- Unordered early pipelines for everything (AMD's compiler crashed).
- Series S profile, smaller textures, a second drawing queue, `ASYNC_SUBMIT` off.
- Mapping pages on sixteen threads: no more pages mapped, frames longer.
- Scalar buffer loads four dwords a call (`VICTORY_SHADER_OPT=127`): no gain on this card.
- Wave sizes, fused multiply-adds, fast reciprocals, raw picked buffers, leaving out
  barriers: nothing to 0.1 ms each. Exact RDNA float rules (`VICTORY_RDNA_FLOAT`): 0.8 ms.
- Running the console's shader code natively on the card: the Windows driver takes no raw
  code, the two generations differ, and a Vulkan host layer ends at the same compiler. What
  is left to gain from shader code was guessed at under 1 ms.
- An on-screen panel of numbers (`VICTORY_PANEL`): it helps finding where a frame goes but
  costs some, so it is off and F3 shows it.

## Write-combined title memory, not copied back (`VICTORY_WC_NO_BACK`)

Ported from the 7900xtx-32gb-ddr4 fork (Belobug/VIctory-Belobug-AMD#477; `wc.rs`,
`census.rs`). XMem now tells the GPU side the protection the title asks for
(`victory_gpu::title_memory_protection`, also for pieces of placeholders; frees forget it).
The console's `PAGE_WRITECOMBINE` (0x400) is memory its CPU writes and does not read back,
so what shaders write there stays on the card: not declared, no snapshot, no compare, no
copy back. Only where the copy is in the card's memory, write-watched, and the range is
64 KiB or more (`VICTORY_WC_NO_BACK_MIN_KB`). Coherent memory (0x20000, the onion bus
where the CPU does read GPU results; the main heap is 0x22004) is never counted as
write-combined. This title's 32-bit graphics heaps are 0x1004, 0x1404, 0x8404, 0x2404 and
0x2004: of those only 0x2404 is both write-combined and GPU-writable. Title memory in place
(`VICTORY_PORT_CONSTANTS`) has no copy and nothing to skip; texture read-backs
(`VICTORY_TEXTURE_BACK`) are untouched. There, 46 MB a frame of copy-back all went to
write-combined memory, and readback stalls fell from about 28 ms to 2-4 ms. `play.ps1` turns
it on unless `-Safe`; not measured on this fork yet.

**Check it first** with the census, which puts `PAGE_GUARD` on the pages left to the card
(once a second) and counts what touches them, by instruction:

```
scripts\play.ps1 -Exe <path> -More @{VICTORY_WC_CENSUS='1'}
```

The log line `census of what shaders' writes were left in on the card` should show `0.000
read` by the title (and the `census, since the start` line no title instruction among the
readers). Reads there mean the title does read that memory: take `VICTORY_WC_NO_BACK=0`,
or raise `VICTORY_WC_NO_BACK_MIN_KB`. The census is slower; measure without it.
`VICTORY_WC_STATS=1` alone shows MB a frame copied up and back by kind of memory.

`VICTORY_GPU_READONLY_NO_BACK=1` (off, not in `play.ps1`): shader writes declared into
memory the title gave the GPU only to read (`PAGE_GRAPHICS_READONLY` 0x1000,
`PAGE_GRAPHICS_EXECUTE_READ` 0x8000) are logged and not declared, so they take no snapshot.

## Shaders' writes landed only when touched (`VICTORY_LAZY_LAND`, 2026-11-28, not run yet)

`VICTORY_WC_NO_BACK` for any title memory, after shadPS4's "precise" read-back mode
(`page_manager.cpp`: GPU-written pages made no-access, a CPU fault downloads a window
around it) and AnyPS5's read traps with deferred write-back (ideas only). Off by default
in the code, not in `play.ps1`; `crates/victory-gpu/src/lazy.rs` says how it works.

- **What is left on the card.** A piece the relay would fetch and merge (`relay_card_back`,
  pieces of 64 KiB the card's compare flagged) is *claimed* instead when its copy is in the
  card's memory, its title memory is write-watched by the kernel (private memory: one
  address per page, never a view, never guarded read-only by the write watch), not in place
  (port 1's heaps are never claimed), whole 4 KiB pages of a declared range of
  `VICTORY_LAZY_LAND_MIN_KB` (64) or more, under `VICTORY_LAZY_LAND_MAX_MB` (128) claimed in
  all, and not in a block the CPU touched lately. Write-combined ranges are never declared
  (`WC_NO_BACK`) and get no trap. Texture read-backs, picked views and copies in PC memory
  are landed as before. Still done for a claimed piece: the snapshot twin and the compare on
  the card (the next step would leave those out too); not done: the fetch over PCIe and the
  merge on the relay's threads (16 MB a frame and more).
- **The trap.** Claims are armed (`PAGE_NOACCESS`) after the relay's landing and before the
  title is told the card is done. A touch by any thread (title, HLE, ours) faults into a
  handler put first in the process: it lands the 512 KiB window around the fault
  (`VICTORY_LAZY_LAND_WINDOW_KB`) on a thread of its own (a copy on a copy queue of its own,
  then `Shadow::land_card`: only dwords that differ from what the CPU's side held, nothing
  sent up since), gives the pages their protection back and lets the access go on. A write
  fault lands first, then the write happens (and the write watch sees it). Blocks a fault
  landed stay eager for `VICTORY_LAZY_LAND_EAGER_S` (5 s), doubled each time again up to
  64 times, so memory the title reads every frame stops faulting.
- **Landed beside faults.** Before the kernel touches title memory for the title (`ReadFile`,
  `fread`, DirectStorage, our writes through the kernel: `kernel_writing`, `writing`; and new:
  `WriteFile`, `fwrite` through `victory_gpu::kernel_reading`); before the relay merges an
  eager piece over claimed pages and before a submission declares writes over them (their
  merge holds the copy's locks a fault would need); before the title's `VirtualProtect` or a
  commit at an address (`XMemVirtualAlloc`); claims older than `VICTORY_LAZY_LAND_KEEP_S` (10)
  or over the bound, `VICTORY_LAZY_LAND_DRAIN_MB` (8) at each landing. A free drops claims
  unlanded.
- **Memory.** One bit per 4 KiB page, in chunks of 128 KiB made per 4 GiB of addresses used
  (about 1 MB for this title); one read-back buffer of the window rounded up to 1 MiB; a copy
  queue, its list and fence; a few hundred bytes per 64 KiB claimed (at most 2,048 claims at
  128 MB). A claim holds its copy alive: an idle window the relay would let go stays until its
  claims are landed (at most `KEEP_S`). It saves no RAM yet: the CPU's side of a card copy is
  still the reference of every landing; leaving it out is the step after.
- **Risks.** (1) A thread that reads a page while another lands its window, between the
  protection coming off and the bytes being in, reads the older bytes (shadPS4's order too; the
  card's bytes are fetched first to keep it short). (2) A kernel call that reads title memory and
  is not one of those above fails on a trap (`ERROR_NOACCESS`). (3) A fault while the faulting
  thread holds the write guards' lock or a copy's merge lock would wait on a landing that needs
  it (none such path is known; the declaration and relay hooks are there for the known ones).
  (4) `VirtualQuery` by the title shows `PAGE_NOACCESS` on claimed pages. (5) Needs
  `VICTORY_RELAY` and `VICTORY_LAND` (play.ps1's defaults); off otherwise, with a warning.

**Test plan.** First the dry run, which changes nothing (guards, then counts):

```
scripts\play.ps1 -Exe <path> -More @{VICTORY_LAZY_LAND='dry'}
```

Every 10 s: `census of what would be landed only when touched`: MB a frame that would not be
landed at once, how often the title would fault (page reads and writes), the MB those faults
would land, blocks made eager, and `the instructions that touched the most`. Good: MB a frame
not landed in the tens, would-land MB a small part of it, faults in the tens a second, not
thousands. Then on the boat and in a lamp-lit room, one switch at a time:

```
scripts\play.ps1 -Exe <path> -More @{VICTORY_LAZY_LAND='1'}
```

(Read once at the start, so not for `VICTORY_AB`: compare with a run without it.)

Watch the boat (ocean maps: texture read-backs, not touched here), the trees and the rooms'
light, and the `shaders' writes landed when touched` line: faults and how long threads stood
(max under a few ms), `not armed` and `stray` near 0. Anything wrong: `VICTORY_LAZY_LAND_MIN_KB=1024`
(only big ranges) or off. Unit tests: `cargo test -p victory-gpu lazy`.

## From MTrv0/VIctory-AMD-UM (2026-11-27)

A fork of this one's 0a43566 for an RX 9070 XT, 32 GB, published as three commits
(07b7bc1, d541332, d694e3f). On this PC it ran at about 30 fps until the title
streamed, 20-25 after. Taken from it:

- On (fixes): raw twins of list views moved onto 16 bytes (`VICTORY_LIST_TWINS_MOVE`:
  mid-detail instance lists not on 16 bytes read zeros, so instance 0 was drawn in
  place of the listed ones); placed buffers whose description has no width as wide as
  their view (`VICTORY_PLACED_BY_VIEW`: the prop and tree culling's records were lost);
  dynamic raw views kept inside their buffer (`VICTORY_RAW_VIEW_CLAMP`, fxceless pull
  request 1266); the first slice of a big compare compared (fxceless 81d54b06).
- Off, to measure: `VICTORY_HELPER_PRIORITY=1` (helpers at the submitting thread's
  priority; 8.6 -> 9.6 fps on six cores there), `VICTORY_WIDE_THREADS=<n>`,
  `VICTORY_WIDE_WAKE_FEW=1`, `VICTORY_PIPELINE_GIVE_UP_S=<s>` (20 there).

Their `play.ps1` differs from ours in what it leaves out: `VICTORY_PORT_CONSTANTS_ORDER=0`
(they measured the clamp of each in-place indirect draw alone at 45 ms a frame, and
take it to be unneeded since the twins fix), renderer ports 2, 5, 6 and 7 off,
`VICTORY_CARD_BUFFERS_MIN_MB=2` in place of our `MIN_KB=64`, no
`VICTORY_WINDOWS_BAR_MB`, no memory stack, and no `VICTORY_OUTPUT`/`VICTORY_RENDER_SCALE`
(4K output drawn at 1440p by the title's own upscaler). ORDER also steadied lamp-lit
rooms here (runs pop-14 to pop-17), which the twins fix may not explain, so its default
stays. To try their way in one run, standing in the boat cutscene and in a lamp-lit room
(phases of 20 s, ORDER flipped; watch the palms and the rooms' light):

```
scripts\play.ps1 -Exe <path> -More @{VICTORY_AB='20,VICTORY_PORT_CONSTANTS_ORDER'}
```

## What is next

1. The preparing thread: split what one submission does over two threads in a row; ask
   for the next submission while this one is sent; view the card's own buffers where fills
   copy them now.
2. The card: small buffers' copies in its own memory (`VICTORY_CARD_BUFFERS_MIN_KB=64`,
   after fxceless c36971b2, wins over `VICTORY_CARD_BUFFERS_MIN_MB`; not measured here
   yet), and the passes that run for nothing
   without rays.
3. Stalls: 270-660 s of a session were full of frames over 200 ms, almost all while new
   pipelines were made. `victory warm`, and a quarter of the workers for the slow ones.
4. Outdoor flicker: suspected to be one bad indirect record that uses up its list's
   budget, so that every later draw of it is empty. The log's frame line counts them;
   `VICTORY_INDIRECT_REST=0` is the experiment.
5. Memory, 40-46 GB private: lists' allocators 9 GB, windows 7, uploads 4
   (`VICTORY_MEMORY_MAP=1` lists it).

## The other repositories, compared

Read up to 2026-11-25: Marvisak/VIctory, fxceless/victory-fork, DexNom/VIctory,
Belobug/VIctory-Belobug-AMD, FQY55kai/ZJOU-VICTORY. What was taken is in the history,
each commit naming its source. In short:

- Marvisak's commits hardly apply any more; nearly all of what they fix is here, often
  another way. Taken: nearest normalized codes, d16 views, shader model flags.
- fxceless: the base. Newest taken: texture read-back, small buffers on the card, hashes
  over a buffer's own bytes.
- DexNom: thread counts of ray dispatches, cube gradients, joined sparse ranges.
- Belobug: pipeline workers for screen passes, the ambient stand-in's idea, pipeline and
  constant buffer bookkeeping (romainhedouin).
- ZJOU: render targets not set again; some shader corrections are being looked at.

## Black people while textures stream in (2026-11-28)

The user's report (1440p, `-RayTracing`, boat mission at 15-20 fps): people solid black
until their textures loaded. Read in the code, not measured yet:

- **A slot showed a host texture nothing had been put in.** With `VICTORY_SHOW_NEW_LATER`
  (on) a slot written with a texture made while earlier lists may run shows the neutral
  grey (or what it showed) and is made from its view once *the submissions begun when the
  host copy was made* have ended, a frame or two later. The upload comes later: when the
  pass over textures picked by index reaches the slot, which in a streaming backlog is
  tens of frames on (a run with rays: 830 slots due, the oldest written 71 frames before,
  6,610 waiting for their memory). Until then the slot read an empty texture: zeros,
  black. A slot made "at once" from a host copy not uploaded yet did the same.
  `VICTORY_FLIP_AFTER_UPLOAD` (on; 0: as before) keeps such a slot on what it showed
  until an upload into the host copy has run (`HostTexture::uploaded_by`, set when the
  upload is claimed at its submission, or the copy queue's upload done), at most
  `VICTORY_FLIP_WAIT_MS` (8000). It only ever shows a texture later than before, so the
  device loss `VICTORY_SHOW_AFTER` ended is not brought back. The log line `slots shown
  late that waited for their texture's upload` counts it.
- **On a full card such a slot would wait four seconds at a time**: the texture pass held
  back slots whose host copy the card has no room for, except those made from their view.
  `VICTORY_UPLOAD_MADE_WHEN_FULL` (on) uploads into a host copy that exists already
  (it takes no more of the card) also for a slot that waits for it.
- **On a full card a slot written with a larger version of its texture lost the smaller
  one**: `VICTORY_KEEP_SHOWN` kept it only while the card had room (from the RX 9070 XT
  fork). `VICTORY_KEEP_SHOWN_FULL=1` (off) keeps it always; the old host copy exists
  already and goes when the new one is shown.

Streaming, also read in the code: DirectStorage requests run on 24 workers with zlib and
BCPack on the CPU, completions written as soon as their order allows; at most the staging
buffer's worth (the title asks 32 MiB) of compressed source is in flight. Whether that
holds the workers back is the `staging_waits` of the `dstorage: last 5.0 s` line, now at
info level; `VICTORY_DSTORAGE_STAGING_MB=256` (codec-d/cool_fox's default) is the
experiment. From MTrv0/VIctory-AMD-UM (GPL-3.0), after DexNom: the texture queue serves
the slots looked at before and new ones in turns (`VICTORY_TEXTURE_DUE_TURNS`, on; a
backlog of slots waiting for their memory stood in front of every new one), and a partly
mapped texture whose guard saw pages arrive is read again after 4 frames, not 30
(`VICTORY_TEXTURE_PARTIAL_SOON`, on). Also from there (trustno1-coder/VIctory-NVIDIA):
BC7 rotation bits read only in modes 4 and 5 (BCPack textures of other modes had wrong
colours, or a shift overflow).

Also from MTrv0/VIctory-AMD-UM d5413327: the title's first copy into a block-compressed
texture of its own (the bake of faces' decorations into an atlas) is over zeros even where a
list drew with it or staged its upload; title memory there held older textures' bytes, which
showed as heads of coloured noise. `VICTORY_COPY_OVER_TITLE=unused` is the old rule. Not taken
(not in reach here): fxceless 2eade68c (no new 64 MB texture block past the budget line) and
ZJOU 47adc6ed (texture budgets by card size; this fork's per-frame staging budget is already
384 MiB from 20 GB of card up).

## Many people on screen (2026-11-28)

5-8 fps with every core at 100 % among crowds (Ryzen 9900X, 32 GB, RX 7800 XT): hypotheses, the per-thread-group CPU report `VICTORY_THREAD_CPU=1` and the one run to tell them apart are in docs/crowds.md.

## Private memory by owner (2026-11-28, 9900X / RX 7800 XT / 32 GB, runs crowd3-6)

- **The card's own memory is private commit.** `host::memprobe` (run by hand: `cargo test -p
  victory-gpu memprobe -- --ignored --nocapture`): 512 MB of default buffers, textures or heaps,
  mapped or not, zeroed or not, add 512 MB of private bytes in write-combined regions (evicting
  them changes nothing; a reserved resource without tiles costs nothing). Upload, write-back and
  read-back buffers cost their size too; an empty allocator and list about 0.2-0.7 MB, recording
  adds next to nothing. Of 31-33 GB private, 12.4-13.1 GB is the card's memory in use (mostly
  not in RAM): commit, not working set. "Lists' allocators 9 GB" (item 5 above) was this.
- crowd6 at 23:05 (private 31.0 GB): card 13.1; upload heaps about 2.8; the title's heaps 4.8
  (1.0 in RAM); process heap 3.8 (ours 4.2 GB at the end, 1.8 GB of it the view table); windows
  and upload arenas (4 MiB) 2.3; other private 1 MB+ 3.8 (write-back copies and windows, audio
  401 MB, ...). Not private: the title's physical pages, about 15 GB of system commit.
- **The view table leaked**: placed views' shapes reached 4,194,304 (the most) after 14 minutes,
  400,000 a minute, then each placed view a table entry for good (1.8 million, 1.8 GB). The title
  leaves stack bytes in the padding of its descriptions. `VICTORY_VIEW_PADDING_CLEARED` (on;
  `0`: as before) clears them. The line `memory, placed views' shapes` says which words still
  make new shapes.
- `memory by owner (MB)` every 10 s (diagnostics) and `VICTORY_RAM_BUDGETS=1` (fewer empty
  pool blocks kept on 40 GB of RAM or less): see the code (`copystat::log_owners`, `pool.rs`).
