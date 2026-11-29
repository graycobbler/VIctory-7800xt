# Starts the title with the settings this fork is played with (README.md, "How to run it").
#   scripts\play.ps1 -Exe <path of your own copy's executable>
# -Safe         without the newer, faster ways (the first thing to try when something is wrong)
# -RayTracing   the title's own ray-traced indirect light: lit interiors, about a third slower
#               (no stand-in: closest to the picture without rays;
#               -More @{VICTORY_AMBIENT='0.8'; VICTORY_AMBIENT_RT='0.7,1.5'} gives the band back)
# -Safe also leaves out renderer ports 1, 2, 5, 6, 7, the memory stack and VICTORY_WC_NO_BACK,
#               on otherwise
# -Output       the title's output size, one of its modes (2560x1440, the default: native 1440p)
# -RenderScale  the title's own upscaler's render scale, 0.5 to 1.0 (1.0, the default: rendered
#               at the output size, no upscaling). The title's own upscaler is always picked
#               (VICTORY_UPSCALER=6), never FidelityFX; nothing here generates frames.
# -Fsr4K        PC FidelityFX 4.1.2 at 3840x2160 (quality, balanced or performance); replaces
#               -Output/-RenderScale (opt-in, upscales)
# -Build        target\diag (the default, the build all measurements are of) or target\release
# -More         other settings: -More @{VICTORY_PANEL='1'}
# -Console      series-x (the default) or series-s: the console model the title sees. As a Series S
#               it renders fewer pixels and keeps smaller memory budgets (for a GPU or RAM that is the limit)
# -Log          also writes the whole log, lines uncut and without colours, to this file (appended;
#               VICTORY_LOG_FILE): -Log crowd.log. Use it instead of 2>&1 | Tee-Object, which cuts
#               each line at the window's width in Windows PowerShell 5.1.
# Run it from a normal window, not as administrator: the driver then keeps its shader cache elsewhere.
param(
    [Parameter(Mandatory)][string]$Exe,
    [switch]$Safe,
    [switch]$RayTracing,
    [ValidateSet('1280x720', '1664x936', '1920x1080', '2560x1440', '3840x2160')][string]$Output = '2560x1440',
    [ValidateRange(0.5, 1.0)][double]$RenderScale = 1.0,
    [ValidateSet('quality', 'balanced', 'performance')][string]$Fsr4K,
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [hashtable]$More = @{},
    [ValidateSet('series-x', 'series-s')][string]$Console = 'series-x',
    [string]$Log
)
$settings = @{
    VICTORY_TEXTURE_NO_WAIT = '1'; VICTORY_RELAY = '2'; VICTORY_WIDE_BACK = '1'; VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'; VICTORY_INDIRECT_WINDOW = '1'; VICTORY_RELAY_COPY = '1'; VICTORY_CARD_STEPS = '2'
    VICTORY_INDIRECT_BATCH = '2'; VICTORY_MAP_THREADS = '1'; VICTORY_TITLE_PRIORITIES = '0'; VICTORY_CARD_AWAKE = '1'
    VICTORY_SHOW_AFTER = '1'; VICTORY_AMBIENT = '0.8'; VICTORY_D3D12_DRED = 'light'
    # Windows in card memory the CPU maps, while a fifth of the card is free, and every title
    # buffer's copy in the card's memory: on an RX 7800 XT 15.1 -> 15.9 fps (Series X) and
    # 21 fps as a Series S (18.5 without), the submitting thread's snapshots 4.8 -> 0 ms.
    VICTORY_WINDOWS_BAR_MB = '2048'; VICTORY_CARD_BUFFERS_MIN_KB = '64'
}
if ($Safe) {
    $settings.VICTORY_UNDER_WIDE = '0'; $settings.VICTORY_LAND_ECHO = '0'
} else {
    $settings.VICTORY_THIN = '1'; $settings.VICTORY_JOIN_PARTS = '8'; $settings.VICTORY_UPLOAD_AHEAD = '1'
}
# Memory stack (from victory-memory-stack 0013/0017 and 0023, verified there on an RTX 5080; new
# on this fork, so -Safe leaves them out): command allocators taken anew every 30 s, idle lists and
# spare list scratch let go; indirect budgets as slots of shared buffers.
if (-not $Safe) {
    $settings.VICTORY_ALLOCATOR_TRIM = '1'; $settings.VICTORY_BUDGET_PACK = '1'
}
# Renderer ports 1, 2, 5, 6 and 7, as upstream's measurements were made (README, "Where it
# stands"); each off by default in the code while tested, so -Safe leaves them out. Port 1's
# ordering (VICTORY_PORT_CONSTANTS_ORDER) is on by default with it. Port 5 changes the shader
# cache's key: the first run with it translates shaders again.
if (-not $Safe) {
    $settings.VICTORY_PORT_CONSTANTS = '1'     # 1: the 174 MB constants heap read in place
    $settings.VICTORY_PORT_DESCRIPTORS = '1'   # 2: descriptor stores mark their slots
    $settings.VICTORY_PORT_CBV = '1'           # 5: constant buffers read as raw bytes in place
    $settings.VICTORY_PORT_GUARD = '1'         # 6: the guards' lock shared, per-block claims
    $settings.VICTORY_PORT_JOURNAL = '1'       # 7: heaps' records asked for at the title's submit
}
# What shaders write into write-combined title memory (the CPU does not read it back) stays on
# the card, not copied back (from the 7900xtx-32gb-ddr4 fork: 46 MB a frame of copy-back went
# there, readback stalls 28 -> 2-4 ms). Off by default in the code; -Safe leaves it out. Check
# it first with -More @{VICTORY_WC_CENSUS='1'} (docs/findings.md).
if (-not $Safe) {
    $settings.VICTORY_WC_NO_BACK = '1'
    # Each indirect draw over port 1's memory clamped alone right before it runs: no longer needed
    # since LIST_TWINS_MOVE and PLACED_BY_VIEW; off was faster and looked the same (2026-11-28).
    $settings.VICTORY_PORT_CONSTANTS_ORDER = '0'
    # The submitting thread's helpers above normal priority, and only as many woken as there are
    # jobs (from MTrv0/VIctory-AMD-UM): cutscenes far more often at 30 fps (2026-11-28).
    $settings.VICTORY_HELPER_PRIORITY = '1'; $settings.VICTORY_WIDE_WAKE_FEW = '1'
    # Recording waits between word streams while descriptor slots are short (fxceless f299fba1):
    # a solid 30 fps on the boat (2026-11-28). VICTORY_WINDOW_SHARE stays off (wrong textures in
    # cutscenes), VICTORY_DYNAMIC_WAIT too (less steady while driving the boat with rays).
    $settings.VICTORY_THIN_GATE = '1'
    # Crowds (2026-11-28, 9900X): 150-170 lists a frame still translated after the title's
    # submit, the submitting thread waiting 4-8 ms for them -> translation threads up to two
    # thirds of the logical cores; and a 16 ms pipeline wait a frame instead of 500 (a 480 ms
    # frame was seen without it; pipelines are made ahead by `victory warm`).
    $settings.VICTORY_THIN_MORE = '1'; $settings.VICTORY_PIPELINE_WAIT_SHORT = '1'
    # Constant buffers shaders write read by the card out of their host copy, not filled on the
    # CPU after waiting for the card (crowd5 run: waits for landings 2.5-12 ms -> 0-0.5 ms a frame).
    $settings.VICTORY_CB_FROM_COPY = '1'
}
# At render scale exactly 1 the title hands out its scene depth where it otherwise makes an
# output-sized one; the binoculars' passes then read garbage (rainbow scope). The five size
# compares take the "sizes differ" path (VICTORY_UPSCALE_ALWAYS, resolution.rs): fixed in the
# user's run 2026-11-28. Not tied to -Safe: it is a correctness fix at native resolution.
if (-not $Fsr4K) {
    $settings.VICTORY_UPSCALE_ALWAYS = '1'
}
if ($RayTracing) {
    $settings.VICTORY_BVH_BUILDER = '1'
    # The title's own traced light, no stand-in or band: the band (VICTORY_AMBIENT_RT=0.7,1.5)
    # made cutscenes darker than without rays (2026-11-28). Moving objects' compacted sizes
    # answered at the build (fixed in 041fd6f; looked better than without, 2026-11-28).
    $settings.VICTORY_AMBIENT = '0'; $settings.VICTORY_BVH_SIZES_EARLY = '1'
}
if ($Fsr4K) {
    $settings.VICTORY_FSR_4K = $Fsr4K.ToLowerInvariant()
} else {
    # Native: the output size asked for, rendered at it by the title's own upscaler (kind 6),
    # which at 1.0 does not upscale (crates/victory-loader/src/resolution.rs). This replaces
    # the size in the title's settings.xml (3840x2160 as a Series X wrote it).
    $settings.VICTORY_OUTPUT = $Output
    $settings.VICTORY_RENDER_SCALE = $RenderScale.ToString([Globalization.CultureInfo]::InvariantCulture)
    $settings.VICTORY_UPSCALER = '6'
}
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }
if ($Log) {
    # (Where this window is, not where victory.exe is started from.)
    $settings.VICTORY_LOG_FILE = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Log)
}

$victory = Join-Path $PSScriptRoot "..\target\$Build\victory.exe"
if (-not (Test-Path $victory)) { Write-Host "No $victory. Build it first (README.md)."; exit 1 }
if (-not (Test-Path $Exe)) { Write-Host "No $Exe."; exit 1 }
# (Other settings left over in this window go; where your files are stays.)
$paths = 'VICTORY_CONFIG', 'VICTORY_GAME_DIR', 'VICTORY_CACHE_DIR', 'VICTORY_DATA_DIR', 'VICTORY_FIDELITYFX_DIR'
$inherited = @(Get-ChildItem Env:VICTORY_* | Where-Object { $_.Name -notin $paths })
foreach ($entry in $inherited) { Remove-Item "Env:$($entry.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }
$discarded = $inherited | Where-Object {
    $_.Name -notin $More.Keys -and -not $_.Value.Equals([Environment]::GetEnvironmentVariable($_.Name))
} | Sort-Object Name
if ($discarded) {
    Write-Host "Discarded inherited values for $($discarded.Name -join ', '). Use -More to pass them explicitly."
}
$Exe = (Resolve-Path $Exe).Path
Push-Location (Join-Path $PSScriptRoot '..')   # victory.toml is looked for here
try { & $victory run $Exe --execute --console $Console } finally { Pop-Location }
