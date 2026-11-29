# Handoff notes (2026-11-28)

Where the work stands, so a new session can pick up without the old chat.

## The machine and how to run

- **PC:** Ryzen 9 9900X (12C/24T, two CCDs), Radeon RX 7800 XT 16 GB, 32 GB DDR5, 1440p screen.
  - The repo name and `docs/findings.md` describe a different machine: upstream's i9-12900K, RX 7900 XTX, 64 GB.
- **Game dump:** `<your copy>game_scarlett_master.exe`
- **Branch:** `memory-stack`, local only. `origin` (avatarmanz) and Belobug's GitHub accounts are deleted.
- **Build:**
  ```powershell
  cargo build --locked --profile diag -p victory --features diagnostics
  ```
  The build fails while `victory.exe` is running.
- **Run:**
  ```powershell
  scripts\play.ps1 -Exe <your copy>game_scarlett_master.exe [-RayTracing] [-Log name.log] [-More @{VICTORY_X='1'}]
  ```
  - `-Log` writes full log lines to the repo root, where they are read from. `2>&1 | Tee-Object` cuts lines.
  - `-More @{VICTORY_AB='15,SWITCH_A,SWITCH_B'}` flips A/B-able switches every 15 s in one run. The log's `A/B phase` lines give frame times per combination.
  - `-Safe` leaves out the speed switches. Use it first when something looks wrong.
- **Before playing:**
  ```powershell
  target\diag\victory.exe warm
  ```
  This makes all pipelines. Use it without `--used`.
- **Page file:** commit reached 56 of 57 GB. Set a custom 32-64 GB page file on 32 GB PCs.

## What play.ps1 turns on by default (and why)

**Resolution and picture**
- Native 2560x1440, no upscaling: `VICTORY_OUTPUT`, `VICTORY_RENDER_SCALE=1`, `VICTORY_UPSCALER=6`. No frame generation anywhere; FSR 4K only with `-Fsr4K`.
- `VICTORY_UPSCALE_ALWAYS=1` fixes the rainbow binoculars at native 1440p. At render scale exactly 1 the title gives its scene depth where it otherwise makes an output-sized one. The patch makes its 5 size compares take the "sizes differ" path (`crates/victory-loader/src/resolution.rs`). Our side of the bug is not found; `binoE.log` has an F9 trace window.

**Upstream (avatarmanz) work, merged**
- Renderer ports 1/2/5/6/7.
- `WC_NO_BACK`. Its census was clean: 0 reads by the title.
- Allocator trim and budget pack, from victory-memory-stack.

**Faster, from the user's A/B runs**
- `PORT_CONSTANTS_ORDER=0` (from MTrv0's fork).
- `HELPER_PRIORITY=1` and `WIDE_WAKE_FEW=1`: cutscenes reach 30 fps.
- `THIN_GATE=1`: a solid 30 fps on the boat.
- `THIN_MORE=1` and `PIPELINE_WAIT_SHORT=1`: crowds.
- `CB_FROM_COPY=1`: the submitting thread's waits for landings went from 2.5-12 ms to about 0.

**With `-RayTracing`**
- `BVH_BUILDER=1`.
- `AMBIENT=0`: the title's own traced light. The `AMBIENT_RT` band made cutscenes darker.
- `BVH_SIZES_EARLY=1`.

**On in code (correctness)**
- `BVH_FAULT_PAGES`: ray pages recycled, where they used to be zero after about 1 minute.
- Placed acceleration-structure views.
- `ALIAS_EVERY_AT` and `ALIAS_PREFER_FORMAT`.
- `FLIP_AFTER_UPLOAD`: no black people while textures stream.
- BC7 rotation fix, `COPY_OVER_TITLE` (face noise).
- `LIST_TWINS_MOVE`, `PLACED_BY_VIEW`, `RAW_VIEW_CLAMP`.
- The `by_address` card counter fix.
- `SAMPLER_ORDER`, `COPY_CONVERT`, `RT_RESOLVE_LINE`.

## Tried and rejected (leave off)

- `LAZY_LAND`: the dry run showed only 0.4 MB a frame to save; `=1` crashed.
- `TITLE_PRIORITIES=1`: felt worse.
- `WINDOW_SHARE`: texture glitches in cutscenes.
- `DYNAMIC_WAIT`: less steady with ray tracing.
- `MOST_AT_SEND`: never triggers.
- `READ_CUT` and `READ_LAND_FIRST`: no effect.
- `PIPELINE_MOST_ASKED` and `PIPELINE_BOOST`: no effect.
- `NARROW_WRITES`: 8-15 ms worse every time.
- `PLAN_CHUNKS`, `ASK_SPREAD`, `ASK_GAP_SMALL`: no gain.
- `CCD_CORES` and `TEXTURE_PARTIAL_SOON`: inconclusive.
- `AMBIENT_RT` band: darker cutscenes.

## Measured (user's PC)

- **Boat:** about 30 fps without rays, 15-20 fps with rays.
- **Crowd (first mission after the boat):** was 50-90 ms. Latest baseline is 33 ms at about 4,500 draws, 40-42 ms at about 7,500.
- **Crowd frame's critical path:** the submitting thread prepares about 25-30 ms a frame of serial CPU work:
  - refreshes ahead of writes 9-13 ms
  - lists' steps about 5 ms
  - write-watch asks about 4 ms
- The CPU is only about 40-60% busy.
- **Dropped draws** ("RT builder off") without `-RayTracing` are harmless.
- **Memory:** private 30.5-32 GB, working set 21-23 GB, free RAM 0.5 GB, commit 56/57 GB, hard faults 1-6k pages/s. This is the main open problem.

## Diagnostics worth knowing

- **`VICTORY_THREAD_CPU=1`:** CPU per thread group, paging, and slow-frame lines.
- **Diagnostics build lines:**
  - `worked by step`, `preparing by part`, `steps by kind`
  - `title memory read, per frame` (read waits)
  - `copies per frame, by kind`
- **`VICTORY_TRACE_SHADERS=<names|@output>`:** what named shaders read.
  - `VICTORY_TRACE_SHADERS_ARM=key,2` traces 2 frames after F9.
- **Older lines:** `docs/crowds.md` and `docs/next-tests.md` list them.

## Open / next

1. **Memory reduction:** in progress at the time of writing. See the section below once filled in.
2. **The submitting thread's serial preparing (about 25 ms):** the biggest part is "refreshes ahead of writes". `NARROW_WRITES` was the wrong idea; it may have a bug that adds flushes.
3. **Our side of the binocular depth bug:** low priority, since the patch fixes the picture.
4. **Ray-tracing lighting in cutscenes:** now acceptable with the defaults. Moving objects' BVH is improved by `SIZES_EARLY`.

## Memory reduction (39187988, merged; not yet run in the game)

### Findings

- **Card memory counts as private commit.** About 13 GB of the ~31 GB private commit is the graphics card's own memory. Every byte the process uses on the card adds a byte of commit, even when it isn't in RAM (probe test: `cargo test -p victory-gpu memprobe -- --ignored --nocapture`).
  - So "lists' allocators 9 GB" in findings.md was really card memory. Command allocators are small.
  - A ~22 GB private target is out of reach without cutting card memory.
- **Breakdown at 31 GB private (crowd6):**

  | Owner | GB |
  |---|---|
  | Card memory in use | 13.1 |
  | Title heaps | 4.8 |
  | Process heap (of which a view-table leak, 1.8) | 3.8 |
  | Other private, 1 MB and up | 3.8 |
  | Upload buffers | 2.8 |
  | Copies and upload areas | 2.3 |

- **The title's physical pages** (~15 GB) count toward system commit but not toward our private bytes.
- **The commit limit varied between runs** (57-63 GB).

### Changes

- **Leak fixed (on by default; `=0` restores the old behaviour):** `VICTORY_VIEW_PADDING_CLEARED`. The title leaves garbage in the padding of its view descriptions, so every view looked new and the table grew about 8 GB an hour after 14 minutes. Expected saving: 1.5-2.5 GB after 15 minutes, and no more growth with session length.
- **New `memory by owner (MB)` line** every 10 s, diagnostics build. `memory, placed views' shapes` shows any remaining garbage words.
- **`VICTORY_RAM_BUDGETS=1` (off):** smaller texture and staging pools on PCs with 40 GB or less. Up to 3-4 GB less commit while loading, about 0.4 GB at steady state.

### Run to make

```powershell
scripts\play.ps1 -Exe <your copy>game_scarlett_master.exe -Log mem1.log -More @{VICTORY_RAM_BUDGETS='1'; VICTORY_MEMORY_MAP='24'; VICTORY_AB='60,VICTORY_VIEW_PADDING_CLEARED'}
```

Grep `mem1.log` for `memory by owner`, `placed views' shapes`, `memory map (` and `A/B phase`. `RAM_BUDGETS` can't flip mid-run, so a second run without it is needed to compare.

### Next big lever: slot eviction

Port slot eviction from victory-memory-stack (0006/0007, plus bindless feedback 0009-0012). It took card memory from 12.6 to 8.55 GB on an RTX 5080, which here would also cut commit one-for-one. It's a bigger port: the eviction base code isn't in this fork.
