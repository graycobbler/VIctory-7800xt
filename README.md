# VIctory, AMD fork

A fork of [VIctory](https://github.com/Marvisak/VIctory), a compatibility layer that runs
an Xbox Series title natively on Windows from files you supply. This fork is about
running it well on AMD RDNA 3 cards at native 1440p, with ray tracing, on a PC with
32 GB of RAM.

**This repository contains no game files, code or assets.** You need your own copy of
the game. It is not affiliated with or endorsed by the game's developer or publisher.

## Where it stands (2026-11-28)

Measured on a Ryzen 9 9900X, Radeon RX 7800 XT 16 GB, 32 GB DDR5, Windows 11, at native
2560×1440 with no upscaling and no frame generation (`scripts\play.ps1` defaults).

| Scene | Frame time |
|---|---|
| Menus, videos, loading screens | 33 ms (30 fps) |
| First mission, on the boat | about 33 ms (30 fps) |
| Same, with `-RayTracing` | 50-65 ms (15-20 fps), steady |
| Cutscenes | 30 fps most of the time |
| Crowds (first mission after the boat), ~4,500 draws | about 33 ms |
| Crowds, ~7,500 draws | 40-42 ms (was 50-90 ms before this fork's latest work) |

**Memory:** 30-32 GB of private commit, of which about 13 GB is the graphics card's
memory (Windows charges every byte a process uses on the card against commit).
**On a 32 GB PC, set a page file of 32-64 GB** (see "How to run it").

### What is known to be wrong

- **Heavy crowds still fall below 30 fps.** One thread prepares every submission to the
  card (about 25 ms of serial work a frame there).
- **Textures stream in late**, because the title paces streaming by its own frame rate.
  People show a placeholder until theirs arrive, not black.
- **Ray-traced structures of moving objects are not fully right yet.** Cutscene lighting
  with `-RayTracing` is close to the picture without it.
- **The first run of a new driver or build stutters** while pipelines are made
  (`victory warm` makes them ahead of time).

## How to run it

You need:

- Windows 10/11 x64
- A CPU with AVX2
- A Direct3D 12 GPU with shader model 6.6 and mesh shaders
- Rust (the toolchain is pinned) and the MSVC build tools
- Your own dump of the title

```powershell
git clone <this repository>
cd <its folder>
copy victory.example.toml victory.toml      # then set your paths (outside this folder)
cargo build --locked --profile diag -p victory --features diagnostics
```

Once, before the first run (both can be stopped and go on later):

```powershell
target\diag\victory.exe shaders <the shader archives>   # every shader translated, minutes
target\diag\victory.exe warm                            # every pipeline made, so the world doesn't stutter
```

Play:

```powershell
scripts\play.ps1 -Exe <your copy>\game_scarlett_master.exe
```

| Option | What it does |
|---|---|
| `-RayTracing` | The title's ray-traced indirect light (lit interiors, about a third slower) |
| `-Safe` | Leaves out the newer, faster settings: the first thing to try when something looks wrong |
| `-Output 1920x1080` | Another of the title's modes (1280x720, 1664x936, 1920x1080, 2560x1440, 3840x2160); default 2560x1440 |
| `-RenderScale 0.75` | Render below the output size (0.5-1.0); default 1.0, native |
| `-Console series-s` | The Series S profile: smaller budgets, for a smaller GPU or less RAM |
| `-Log run.log` | Also write the whole log, uncut, to a file (use this rather than `2>&1 \| Tee-Object`, which cuts lines) |
| `-More @{VICTORY_X='1'}` | Any other switch; `-More @{VICTORY_AB='15,VICTORY_A,VICTORY_B'}` flips switches every 15 s in one run and logs frame times per combination (`A/B phase` lines) |
| `-Fsr4K quality\|balanced\|performance` | Opt-in PC FidelityFX 4.1.2 upscaling to 3840×2160 (needs AMD's signed `amd_fidelityfx_upscaler_dx12.dll` via `[paths].fidelityfx_dir` or `VICTORY_FIDELITYFX_DIR`) |

**Page file on 32 GB PCs:**
1. Win+R, run `SystemPropertiesAdvanced`.
2. Go to Performance **Settings…** → **Advanced** → Virtual memory **Change…**.
3. Untick automatic, pick a fast drive, and set a custom size: initial 32768, maximum 65536 MB.
4. Restart.

Without this, commit can reach its limit in heavy scenes and the title ends.

**Hybrid-graphics PCs:** set `VICTORY_D3D12_ADAPTER` to a DXGI index or part of the
adapter's name, e.g. `-More @{VICTORY_D3D12_ADAPTER='AMD'}`.

Commands, debugging switches and upstream's own description are in
[docs/README-fxceless.md](docs/README-fxceless.md). Every `VICTORY_...` switch is described
in a comment where it is read.

## What this fork changes

The console's CPU and GPU share memory, while a PC's don't. Nearly every large cost is
noticing and moving what one side writes for the other. The reasons and measurements are
in [docs/findings.md](docs/findings.md), [docs/crowds.md](docs/crowds.md),
[docs/fork-ray-tracing.md](docs/fork-ray-tracing.md) and [docs/handoff.md](docs/handoff.md).

### Picture

- **Native resolution, no upscaling, no frame generation.** These are `play.ps1`'s defaults:
  `VICTORY_OUTPUT`, `VICTORY_RENDER_SCALE=1`, and `VICTORY_UPSCALER=6`, the title's own upscaler.
- **Binoculars and scopes at native resolution** (`VICTORY_UPSCALE_ALWAYS`).
  - At render scale exactly 1, the title hands its scene depth to passes that expect a
    separate output-sized one, and the scope view turns to rainbow noise.
  - Five byte-checked patches make it take the "sizes differ" path.
- **No black people while textures stream** (`VICTORY_FLIP_AFTER_UPLOAD`): a slot keeps its old
  texture until the new one's upload has run.
- **Right colours:**
  - BC7 rotation only in modes 4 and 5.
  - Zeros under the title's first copy into a block-compressed texture (no noise on faces).
  - Placed views find the right render target among several at one address, by format.
  - Copies between colour formats of different families are converted.
- **Props and trees stay put:**
  - instance lists not on 16 bytes are moved, not dropped (`VICTORY_LIST_TWINS_MOVE`);
  - placed buffers with width 0 are sized from their view (`VICTORY_PLACED_BY_VIEW`);
  - raw views are clamped to their buffer (`VICTORY_RAW_VIEW_CLAMP`).

### Ray tracing

- **Rays keep finding geometry after the first minute** (`VICTORY_BVH_FAULT_PAGES`).
  Pages missing from the structures are fetched within a recycled budget, where they
  used to read as zeros once a fixed cap ran out.
- **Placed acceleration-structure views** hand shaders the structure's own address.
- **Moving objects' compacted sizes** are answered when the structure is built (`VICTORY_BVH_SIZES_EARLY`).
- **The ~1,000 material-resolve pipelines** are made on a line of their own, without 280 ms stalls.
- **A card-memory counter** for structures read by address no longer only grows (it used to
  push every page to PC memory after 4 GiB).
- **`-RayTracing` uses the title's own traced light.** The older ambient band made cutscenes darker.

### Frame time

- **Draw lists are translated on more threads** (`VICTORY_THIN_MORE`: up to two thirds of the
  logical cores). Recording waits while descriptor slots are short instead of dropping draws
  (`VICTORY_THIN_GATE`).
- **The submitting thread's helpers run above normal priority**, and only as many are woken as
  there are jobs (`VICTORY_HELPER_PRIORITY`, `VICTORY_WIDE_WAKE_FEW`).
- **Indirect draws over in-place memory aren't clamped one by one** (`VICTORY_PORT_CONSTANTS_ORDER=0`).
  This saved tens of milliseconds a frame.
- **Constant buffers that shaders write are read by the card out of their copy**
  (`VICTORY_CB_FROM_COPY`). The submitting thread no longer waits 2-12 ms a frame for the card.
- **A pipeline is waited for at most 16 ms a frame** (`VICTORY_PIPELINE_WAIT_SHORT`).
- **Renderer patches 1, 2, 5, 6 and 7** (from upstream): the card reads the title's constants in
  place, descriptor stores report their slots, constant buffers are read as raw bytes, and the
  write guards and journal locks are split.
- **Static samplers in a fixed order** let the driver's disk cache answer.

### Memory

- **A leak in the table of placed views is fixed** (`VICTORY_VIEW_PADDING_CLEARED`). The title
  leaves garbage in the padding words of its view descriptions, so every view looked new and
  the table grew about 8 GB an hour after 14 minutes.
- **Command allocators are trimmed and indirect budgets packed** (`VICTORY_ALLOCATOR_TRIM`,
  `VICTORY_BUDGET_PACK`, from victory-memory-stack).
- **Shader writes into write-combined title memory stay on the card** (`VICTORY_WC_NO_BACK`).
  A census showed the title never reads them back.
- **Opt-in smaller pools on PCs with 40 GB of RAM or less:** `VICTORY_RAM_BUDGETS=1`.

### Diagnostics (diagnostics build)

- **`VICTORY_THREAD_CPU=1`:** CPU time by thread group, paging, and slow-frame lines.
- **Per-frame breakdowns** of the submitting thread's work (`worked by step`,
  `preparing by part`, `steps by kind`), its waits, copies by kind, and memory by owner.
- **`VICTORY_TRACE_SHADERS=<names|@output>`:** what shaders draw into and read.
  `VICTORY_TRACE_SHADERS_ARM=key,2` traces two frames after F9.
- **Frame record and replay:** [docs/replay.md](docs/replay.md).

### Tried and left off

These were measured and did not help, or broke something. They stay available as switches:

- `VICTORY_LAZY_LAND`
- `VICTORY_TITLE_PRIORITIES=1`
- `VICTORY_WINDOW_SHARE`
- `VICTORY_DYNAMIC_WAIT`
- `VICTORY_MOST_AT_SEND`
- `VICTORY_READ_CUT` and `VICTORY_READ_LAND_FIRST`
- `VICTORY_PIPELINE_MOST_ASKED` and `VICTORY_PIPELINE_BOOST`
- `VICTORY_NARROW_WRITES`
- `VICTORY_PLAN_CHUNKS`, `VICTORY_ASK_SPREAD` and `VICTORY_ASK_GAP_SMALL`
- `VICTORY_AMBIENT_RT`

The details are in [docs/handoff.md](docs/handoff.md).

### Next

1. **Card memory, and so commit:** port slot eviction and bindless feedback from victory-memory-stack.
2. **The submitting thread's serial preparing in crowds:** the biggest part is refreshing copies ahead of shader writes.

## Credits

This is a tree of other people's work with more on top. Its history was squashed for
publishing, so the credits are here and in the code, where comments name the commit and
author each change was taken from.

- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and its contributors: the
  loader, the runtime services, the Direct3D 12 back end and the shader recompiler.
- **[fxceless/victory-fork](https://github.com/fxceless/victory-fork)** and the people whose
  pull requests it carries: the base of the AMD forks, texture read-back (with Geckomacabre and
  cxy0072019-sketch), ray-tracing fixes, the shadow-compare fix, the THIN gate, dynamic-slot waits,
  static sampler order.
- **avatarmanz/VIctory-7900XTX** (no longer online): the fork this one continues, including the
  renderer patches 1, 2, 5, 6 and 7, native-resolution switches, and much of the diagnostics.
- **[DexNom/VIctory](https://github.com/DexNom/VIctory)**: ray-tracing fixes, cube gradients,
  sparse textures, the PC FidelityFX bridge.
- **Belobug/VIctory-Belobug-AMD** (no longer online; copies exist): the ambient light idea,
  pipeline workers, and work by romainhedouin.
- **[FQY55kai/ZJOU-VICTORY](https://github.com/FQY55kai/ZJOU-VICTORY)**.
- **[myokex/victory-amd](https://github.com/myokex/victory-amd)**: the guard over every view of a
  page (with Spexivus, joroyt and tightfall), and Joshua Odom's reads into title memory.
- **[skornuta/victory-memory-stack](https://github.com/skornuta/victory-memory-stack)**: allocator
  trim and budget pack.
- **[MTrv0/VIctory-AMD-UM](https://github.com/MTrv0/VIctory-AMD-UM)**: instance-list twins moved,
  placed views sized from their view, raw-view clamps, helper priority, texture-queue turns, the
  BC7 and face-noise fixes (some after trustno1-coder/VIctory-NVIDIA).
- **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**: tearing
  support, split submissions' slots given back.
- **joejumbo1/VIctory-7900xtx-32gb-ddr4**: write-combined title memory left on the card, and its census.
- **gleaf-6/VIctory-7900XTX-**: windows sharing copies.
- **LooperSalty/AnyXboxX**: the by-address card counter fix, one host lookup per texture read.
- **[shadPS4](https://github.com/shadps4-emu/shadps4)** and **AnyPS5** were read for how they handle
  unified memory. No code from AnyPS5 (GPL-2.0-only) is here.
- **[XCL](https://github.com/ivall/xcl)** (GPL-2.0-only) was read for how the same title behaves under
  another layer; no code of it is here.
- This fork's changes were made with [Claude Code](https://claude.com/claude-code).

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE); the one file that is not covered is named
in [docs/asset-policy.md](docs/asset-policy.md).
