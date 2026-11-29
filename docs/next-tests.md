# Tests to run next (written 2026-11-28)

Ryzen 9 9900X, RX 7800 XT 16 GB, 32 GB. All with the current `target\diag\victory.exe`
(rebuild after pulling: `cargo build --locked --profile diag -p victory --features diagnostics`).
`$exe = '<your copy>game_scarlett_master.exe'`

Logs: `-Log <file>` (`VICTORY_LOG_FILE`) writes the whole log to the file, every line uncut
and without colours; `2>&1 | Tee-Object` cut each line at the window's width (about 250
characters) in Windows PowerShell 5.1, and the fields at the end of the lines were lost. The
file is appended to: delete an old one first (the old `Tee-Object` logs are UTF-16, not
something to append to): `Remove-Item crowd.log -ErrorAction Ignore`.

## 1. Binoculars (the rainbow picture)

**Next (2026-11-28, latest):** right at render scale 0.99 and 0.75, wrong at 1.0. The title
does something else in five places when the render size equals the output's
(`crates/victory-loader/src/resolution.rs`, `SAME_SIZE`): it makes no output-sized depth
texture (+0x1edb9ec) and hands out the scene's own depth target where that one is asked for
(+0x31a7b0), and clears two "sizes differ" state bits. `VICTORY_UPSCALE_ALWAYS=1` makes it take
the path of different sizes at 1.0 too (render size unchanged). One run, binoculars for about
10 s; the window of the trace opens by F9 (press it while looking through them):

```powershell
Remove-Item binoD.log, binoE.log -ErrorAction Ignore
scripts\play.ps1 -Exe $exe -Log binoD.log -More @{VICTORY_UPSCALE_ALWAYS='1'}
scripts\play.ps1 -Exe $exe -Log binoE.log -More @{VICTORY_TRACE_SHADERS_ARM='key,2'}
Select-String -Path binoD.log -Pattern 'resolution: ' | ForEach-Object Line
```

- binoD: the five `resolution:` lines of `VICTORY_UPSCALE_ALWAYS` say `Done`; the binoculars
  look right: it was this (then it can go into `play.ps1`).
- binoE (without the fix, to see what reads the scene's depth): `trace window:` lines, every
  draw and dispatch writing an output-sized texture in the two frames after F9, with each
  view read and `SUSPECT` where a draw reads the depth target it writes.

**Next (2026-11-28, later):** the copy and placed-alias suspects below were ruled out by the
run with full logs. `VICTORY_TRACE_SHADERS` (diagnostics, `crates/victory-gpu/src/draw/shader_trace.rs`)
says, for the programs named, what they draw into and read: targets, every view read and its
resource (host copy, the title's description with swizzle mode and pitch, where its content
comes from, whether the card wrote it, the heap slot's content where it is not the title's
view), and the constants; `SUSPECT` where the content would be garbage. Two runs, each: look
through the binoculars for about 10 s, quit:

```powershell
$t = 'Zoom,RadialWithVignette,UpsampleCopy,AIFComposite,Binocular,Scope,Upsample,Downsample'
Remove-Item binoA.log, binoB.log -ErrorAction Ignore
scripts\play.ps1 -Exe $exe -Log binoA.log -More @{VICTORY_TRACE_SHADERS=$t}
scripts\play.ps1 -Exe $exe -Log binoB.log -RenderScale 0.75 -More @{VICTORY_TRACE_SHADERS=$t}
foreach ($f in 'binoA.log','binoB.log') { "== $f"; $l = Select-String -Path $f -Pattern 'trace shaders|texture not detiled' | ForEach-Object Line
  $l -match 'names in a container' | Select-Object -First 4
  $l -match 'SUSPECT: |not detiled|none of a program' | Select-Object -Unique -First 25
  $l -match 'first=true' | Select-Object -First 25 }
```

`VICTORY_ALIAS_PREFER_FORMAT` did not fix it. The new suspect: at render scale 1 the scene's
targets are the output's size, and where the title drew the scene into the next target with a
shader at 2/3 (`PS_UpsampleCopy*`, the zoom) it may copy instead; a copy between two formats
of different families (R11G11B10_FLOAT and 8-bit RGBA) is invalid in D3D12, and this RX 7800 XT
copies the bits as they are (measured: float (0.25, 0.5, 1.0) came out as 8-bit
(64, 3, 28, 120)). `VICTORY_COPY_CONVERT` (on) draws such copies, converting each texel.
Normal settings (render scale 1), look through the binoculars for a few seconds:

```powershell
Remove-Item bino.log -ErrorAction Ignore
scripts\play.ps1 -Exe $exe -Log bino.log
Select-String -Path bino.log -Pattern 'format pair|VICTORY_COPY_CONVERT|another format|not like it|placed where another' | ForEach-Object Line
```

Paste those lines. `format pair: a copy between textures of different formats` names both
sides' sizes and formats (`dst_format`, `src_format`; the title's after them), how it was made
(`how=`) and whether it is the output's size (`output_sized`); `format pair: a view of a
texture in a format of another family` does the same for render target and shader views.

- Right now, and a line `how="drawn, each texel converted ..."` with `output_sized=true`: it
  was this. One run with `-More @{VICTORY_COPY_CONVERT='0'}` should bring the rainbow back.
- Still wrong: the lines say which other pair it is (a render target view of another family,
  a copy left `the bits as they are` because one side is an integer format). If none is
  there, one run each until it looks right:

```powershell
scripts\play.ps1 -Exe $exe -RenderScale 0.75
scripts\play.ps1 -Exe $exe -More @{VICTORY_ALIAS_CAST='0'}
scripts\play.ps1 -Exe $exe -More @{VICTORY_KEEP_SHOWN='0'}
scripts\play.ps1 -Exe $exe -More @{VICTORY_WC_NO_BACK='0'}
scripts\play.ps1 -Exe $exe -Safe
```

## 2. Crowds (first mission after the boat, 5-8 fps, CPU at 100 %)

Run once (2026-11-28): the processor is not full, a frame is a chain of waits, frames
over 100 ms are pipeline waits. The next runs, with new lines and switches, are in
[crowds.md](crowds.md), "The next runs". The first run, for the record:

About 5 minutes, at least 3 of them standing in the crowd ([crowds.md](crowds.md)):

```powershell
scripts\play.ps1 -Exe $exe -More @{VICTORY_THREAD_CPU='1'; VICTORY_AB='15,VICTORY_HELPER_PRIORITY,VICTORY_CCD_CORES,VICTORY_TEXTURE_PARTIAL_SOON'} -Log crowd.log
Select-String -Path crowd.log -Pattern 'thread CPU|slow frames|A/B phase|dstorage: last|host pipeline was waited|fps, .* ms/frame' | Select-Object -Last 120 | ForEach-Object Line
```

Then, separately, the title's streaming threads above idle priority (not switchable in a run):

```powershell
scripts\play.ps1 -Exe $exe -More @{VICTORY_THREAD_CPU='1'; VICTORY_TITLE_PRIORITIES='1'}
```

## 3. Lazy landing (shaders' writes landed only when the CPU touches them)

First the dry run, which changes nothing and counts; paste the
"census of what would be landed only when touched" lines:

```powershell
scripts\play.ps1 -Exe $exe -More @{VICTORY_LAZY_LAND='dry'} -Log lazy.log
Select-String -Path lazy.log -Pattern 'landed only when touched|landed when touched' | Select-Object -Last 30 | ForEach-Object Line
```

Only if the dry run looks promising (tens of MB a frame left out, faults in the tens a
second): `-More @{VICTORY_LAZY_LAND='1'}`, compared with a run without it. If anything looks
wrong: `VICTORY_LAZY_LAND_MIN_KB='1024'`, or leave it off.
