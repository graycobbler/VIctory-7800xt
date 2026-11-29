# Many people on screen: 5-8 fps, every core at 100 % (2026-11-28)

The report: in the first mission after the boat, with many people about, 5-8 fps and
the processor at 100 % on all cores; about 30 fps elsewhere. The PC: Ryzen 9 9900X
(12 cores, 24 threads, two core complexes of 6 cores with 32 MB of cache each), 32 GB
DDR5-6000, RX 7800 XT 16 GB. Its panel then: RAM 28.1 of 31.1 GB used, our private
bytes 29.5 GB, commit 49.5 GB, VRAM 12.5 of 13.8 GB. It was slow there before the
switches of 2026-11-28 too. The hypotheses further down were read from the code before
anything was measured; the first measured run comes first.

## Measured (2026-11-28, `VICTORY_THREAD_CPU=1`, play.ps1's defaults)

In the crowd: frames of 50-90 ms (11-20 fps), many over 100 ms, the longest 560 ms;
quiet places 33 ms. **The processor is not full**: the machine 8-15 of 24 cores, this
process 6-13 (kernel about 1). Busiest during slow frames: `victory-list` (8 threads)
3.6-5.1 cores, the title's threads (`start victory-image-...dll`, 50 of them) 2.8-4.9.
Typical frame line:

```
17.8 fps, 56.3 ms/frame (29.8 preparing: copies 11.3 ms 62.4 MB, textures 2.5 ms 62.3 MB;
8.0 on the GPU; 4.6 copying back 0.3 MB), 9109 draws/frame, dropped 525 without a host pipeline
a host pipeline was waited for 50 ms or more n=8 all_ms=2219 ms=158
```

Memory: private 31.6-32.2 GB of 32, working set 21 GB, soft faults 40-175k a second,
hard faults 500-4,000 pages a second (2-16 MB/s read back). DirectStorage 70-340 MB/s
with 0.6-3 of 24 workers busy: not the limit. `VICTORY_LAZY_LAND=dry`: 0.44 MB a frame
would be left on the card, so copying back is not the limit either.
`VICTORY_TITLE_PRIORITIES=1` felt worse; the A/B of `HELPER_PRIORITY`, `CCD_CORES`,
`PARTIAL_SOON` said nothing clear (the scene changed more than they did).

So hypotheses 1 (paging to a standstill), 2 (streaming) and 3 (threads waiting awake)
are not it: with 40 % of the processor in use and 55 ms frames, **a frame is a chain of
waits**, not a lack of processors.

### The chain of a frame, from the code

1. The title's threads record lists. With `VICTORY_THIN` a list call only writes its
   words; the title's submit returns at once (unless 64 submissions stand in the line,
   `VICTORY_SUBMIT_DEPTH`). Its **present waits until the present before it was sent**
   by our submitting thread (`queue::behind::present`, `frames_most`): the title is at
   most a frame ahead of that thread.
2. The words are translated by the `victory-list` threads, **one thread at a time per
   list**, in order (`list::thin`, `Recording::run`). Eight threads translate at most
   eight lists at once; a long list is a chain no number of threads shortens.
3. The submitting thread (one: `victory-submit`, the lane) takes a submission only when
   **every list of it is translated** (`Job::Lists`, `met`/`settle`), then prepares it
   (29.8 ms of the 56: copies 11.3, textures 2.5, the rest write-watch askings,
   descriptor records, steps on the card: the `preparing per frame, the submitting
   thread` line of the diagnostics build splits it), waits for the card where a
   submission's results must come back (8.0) and copies them back (4.6).
4. 29.8 + 8.0 + 4.6 = 42.4 of 56.3 ms: some **14 ms a frame the submitting thread
   stood**, waiting for the title, for lists' translation, or for a fence. Which of them
   was not measured; the new line `the submitting thread's frame: worked .., stood ..
   with nothing in the line, .. at lists not translated yet, .. at fences` says it.

The frame is therefore about the submitting thread's 42 ms of work plus what it waits
for translation. What speaks for translation being that wait: 67,000 calls a frame at
about 3.5 us is 230-280 ms of translation a frame (findings.md); at 18 fps that is 4-5
cores, just what `victory-list` used (3.6-5.1). Eight threads at 4-5 cores on average
are 50-65 % busy, but the lists of a frame come in bursts behind the title's recording,
so in the burst all eight are busy and lists wait for a thread. New:
`lists' translation behind the title's submits: .. lists a frame still translated after
their submit, .. ms after it on average, the latest ..; the longest one list took ..`.
Lists late by several ms with the longest list well under that: more threads help
(`VICTORY_THIN_MORE`). The longest list near the lateness: one list is the chain, and
only less work per call helps.

**Frames over 100 ms are pipeline waits.** A draw whose pipeline is not made waits for
it on the thread that translates its list, within half a second a frame over all
threads (`VICTORY_PIPELINE_WAIT_MS`, 500). With `VICTORY_THIN` that thread holds the
list, the list holds its submission, the submission holds the frame: "waited for 50 ms
or more" 8 times, 2.2 s in all, one 158 ms, and frames of up to 560 ms are that budget.
Past it the draws are dropped (200-525 a frame here): **pop-in**, part of the textures
that "load late".

**Memory is full and slows everything a little.** 32 GB private on 32 GB: the memory
manager trims working sets and every touch of a trimmed page is a soft fault (40-175k a
second: refreshes and compares over title memory and over our copies), a page from the
page file a hard fault (500-4,000 a second, each a read from disk on the thread that
touched it, often the submitting thread or its helpers). This does not show as busy
processors; it makes each step of the chain slower. `--console series-s`, `-Output
1920x1080` and closing other programs are still worth one run each.

### The copies (26-62 MB a frame, 6-11 ms on the submitting thread)

They are, from `host.rs` (`run_deferred`, `Batch::update`): refreshes of host copies of
title memory (pages the write watch or the guards say the title's CPU wrote since the
last refresh: in a crowd the people's bone matrices and instance data, every frame),
the title's buffer copies done on the CPU, fills of list upload memory (constant
buffers, some 500 bytes each, 7,000-12,000 a frame) and copies at their place. The
refreshes and the fills are spread already over the `victory-wide` helpers (6 on 24
threads; the frame line counts their wall time). In place (renderer port 1,
`VICTORY_PORT_CONSTANTS`) is only the title's graphics memory below 4 GiB; windows in
card memory the CPU maps (`VICTORY_WINDOWS_BAR_MB`) are made only while a fifth of the
card is free (VRAM was 12.5 of 13.8 GB here), and they save the card reading over the
bus, not the CPU's copy. A ring in `GPU_UPLOAD` memory (shadPS4's stream buffer) would
likewise save the card's reads, not the copying: the bytes still have to be found
(write watch) and moved by the CPU.

New (diagnostics build, every 5 s): `the frame line's copies per frame, by kind:
refreshes of host copies [buffers/windows, in place / card memory the CPU maps / with a
side in the card's memory / the PC's memory: refreshes MB ms]; by the copy's size [..];
the submissions' steps [title buffer copies on the CPU, fills, copies at their place];
.. MB refreshed of copies below 4 GiB not in place`, and the ten ranges copied most
(`  copied from 0x..+0x.. (memory 0x20000 private / 0x40000 a view, a window / a buffer
..)`). What to do with it:

- Most of it windows in the PC's memory, in private memory (0x20000):
  `VICTORY_INPLACE=1` puts those in place (no copy at all). Never measured on this fork;
  it locks the pages of the title's allocations it opens into memory, so with the RAM
  full try it once and watch the hard faults.
- Most of it below 4 GiB not in place: port 1 refused them; its warnings
  (`renderer port 1: title memory not in place`) say why.
- Spread wide: `VICTORY_WIDE_THREADS` (A/B-able: 6 against 8, or against the number
  given, `VICTORY_WIDE_THREADS='12'`).

### Pipelines (200-525 draws a frame dropped)

Made by 16 workers at the lowest priority (and 2 below normal for passes over the
screen), the ones draws asked for first, in the order asked, then those earlier runs
drew with (`early-pipelines.txt`, started when the title creates them), the slow ones
a quarter of the workers at most. A made pipeline goes into the pipeline library and
the driver's cache: the **next run** finds the crowd's pipelines at once. With 9-16
processors idle the lowest priority should not starve them, but every title thread
and every `dstorage` worker goes first. The diagnostics build says per 5 s why draws
were dropped: `dropped N/frame without a host pipeline: being made` (still being made),
`<stage> <hash>` (a shader that does not translate: dropped for good) or `refused`
(the driver refused it).

New, all off, all A/B-able:

- `VICTORY_PIPELINE_WAIT_SHORT=1`: 16 ms a frame of waiting for pipelines in place of
  500 (`VICTORY_PIPELINE_WAIT_SHORT_MS`; 0: none). Fewer long frames, a few more draws
  late.
- `VICTORY_PIPELINE_MOST_ASKED=1`: of the pipelines draws asked for, the one most draws
  asked for while it was not made first (the material on every passer-by).
- `VICTORY_PIPELINE_BOOST=1`: a worker makes a pipeline a draw asked for at normal
  priority (the others at its own, lowest).

**Ahead of time** (once, both can be stopped and go on later):

```powershell
target\diag\victory.exe shaders <the shader archives>   # after a change of translator (not needed for this build)
target\diag\victory.exe warm                            # every pipeline the title ever created, not only those drawn with
```

`warm --used` makes only those earlier runs drew with: the crowd's are among them only
after a run has been there. Plain `warm` makes every pipeline the title has created in
any run (more, slower, once). And walking through the crowd once and quitting leaves
its pipelines made for the next run.

### List translation: the switch

`VICTORY_THIN_MORE=1` (off; A/B-able): the translating threads past 8, up to two
thirds of the logical processors (16 on 24). They are made when the switch is set or
named in `VICTORY_AB`, and sleep while it is off. `VICTORY_THIN_THREADS=<n>` still sets
the number outright (all of them always at work). Less work per call (67,000 a frame)
was not tried here: each call is translated by the list method it was before
`VICTORY_THIN`, and where its time goes was not measured (a profile of a `victory-list`
thread in the crowd would say).

### The next runs

Rebuild first (`cargo build --locked --profile diag -p victory --features diagnostics`;
this build does not change the shader cache), and
`$exe = '<your copy>game_scarlett_master.exe'` (your own path). One run, the crowd
for at least three minutes (the A/B goes through 8 phases of 15 s in 2 minutes, then
again). `-Log <file>` writes the whole log there, lines uncut (`2>&1 | Tee-Object` cut them
at the window's width); it appends, so delete an old file of that name first:

```powershell
scripts\play.ps1 -Exe $exe -More @{VICTORY_THREAD_CPU='1'; VICTORY_AB='15,VICTORY_THIN_MORE,VICTORY_PIPELINE_WAIT_SHORT,VICTORY_WIDE_THREADS'} -Log crowd2.log
Select-String -Path crowd2.log -Pattern 'A/B phase|thread CPU|slow frames|fps, .* ms/frame|submitting thread.s frame|translation behind|list calls translated|copies per frame, by kind|  copied from|preparing per frame|dropped .*/frame without|host pipeline was waited|submissions prepared by' | Select-Object -Last 200 | ForEach-Object Line
```

`bits` in the `A/B phase` lines: 1 `VICTORY_THIN_MORE`, 2 `VICTORY_PIPELINE_WAIT_SHORT`,
4 `VICTORY_WIDE_THREADS` (6 against 8 helpers). Compare phases of the same place.

Then a run where the crowd's pipelines are new (after a driver update, or before the
crowd was ever reached with this build's translation), for the pipeline order and
priority; they only matter while pipelines are being made:

```powershell
scripts\play.ps1 -Exe $exe -More @{VICTORY_AB='15,VICTORY_PIPELINE_MOST_ASKED,VICTORY_PIPELINE_BOOST'} -Log pipelines.log
Select-String -Path pipelines.log -Pattern 'A/B phase|fps, .* ms/frame|dropped .*/frame without|host pipeline was waited|host pipelines all made' | Select-Object -Last 120 | ForEach-Object Line
```

And one run each, compared with the first (read once, not for `VICTORY_AB`):
`-More @{VICTORY_THREAD_CPU='1'; VICTORY_INPLACE='1'}` if the copies are windows in
private memory, and `-Console series-s` for the memory.

## The submitting thread's 24-31 ms "worked" (2026-11-28)

Measured: worked 24-31 ms a frame, stood 0-4 with nothing in the line, 3-8 at lists not
translated, 0 at fences; preparing 20.8 (copies 5.5-11 ms 14-57 MB, textures 0.8-2);
4,000-11,000 draws; 10-15 of 24 cores in use. "Worked" is the wall time of the lane's
jobs, **the waits for landings they do inside included** (before the preparing: flights
whose writes it reads; inside it: title memory under flights' writes, the card's results
running low; after the send: bottom-of-pipe writes, sizes, `VICTORY_LATE_WAIT_LISTS`
lists in the air). What is serial in one submission, from the code (`Host::submit_with`,
in order, all under the submission lock): the lock and the send tails' barrier; planning
the steps on the card; the waits for flights; the sweep (once a second); gathering the
ranges and the one write-watch asking; title bytes under flights' writes; the refreshes
ahead of writes; per list `run_deferred` (copies on the CPU, `Step::Run`s, placed copies,
texture claims) and its prelude list recorded (the refreshes and fills go wide in
flushes, the rest is this thread); the last flush; the snapshots; picked and declared
ranges, the card copies' list recorded and sent (`card_before`); the heaps' records
waited for; `ExecuteCommandLists`; the flight noted; the wait after the send.

New (diagnostics build), every 5 s:

- `the submitting thread's worked by step per frame: N submissions sent (lists, parts);
  ms lock and send tails' barrier, planning card steps, cutting at them, waiting for
  flights before, sweep, preparing (less .. waited inside it), waiting at the send,
  sending, noting the flight, waiting after the send, resetting landed lists; work ..
  ms, waits for landings .. ms: <reason>: ms in n, ...`. Only the lane's own thread is
  counted, so it adds up to "worked" (the rest is presents, signals and the line
  itself: the `submitting thread's frame` line now ends with `of the work .. ms
  submissions, .. presents, .. signals and waits met`). The `preparing per frame, the
  submitting thread` line splits "preparing" further.
- `VICTORY_MOST_AT_SEND=1` (off; A/B-able): the wait for fewer than
  `VICTORY_LATE_WAIT_LISTS` lists in the air that a send did right after itself is done
  by the next send, right before its `ExecuteCommandLists`. The next submission is
  prepared while the card lands what is in the air, and only the rest of the wait is
  waited (the two overlap instead of following each other). No send goes with 256 lists
  or more in the air before it, as before; while one is prepared, one submission's lists
  more may be in the air. The waits whose landings the next preparing reads stay where
  they were. Its line: `the wait for fewer lists in the air at the next send per frame`.
  It gains only where `lists in the air` shows among the waits of the worked line.

```powershell
scripts\play.ps1 -Exe $exe -Log crowd3.log -More @{VICTORY_THREAD_CPU='1'; VICTORY_AB='15,VICTORY_MOST_AT_SEND,VICTORY_SEND_TAIL'}
Select-String -Path crowd3.log -Pattern 'A/B phase|fps, .* ms/frame|submitting thread.s frame|worked by step|preparing per frame|fewer lists in the air at the next send|send tails per frame|submissions prepared by' | Select-Object -Last 200 | ForEach-Object Line
```

`bits`: 1 `VICTORY_MOST_AT_SEND`, 2 `VICTORY_SEND_TAIL` (the waits after a send and the
list resets on a thread of their own; the next submission still waits for them at its
start).

## What grows with the number of people, and what can fill all 24 threads

| What | Threads | Can it fill every core? |
|---|---|---|
| The title's own threads (animation, physics, AI, its job workers) | the title's | Yes. Its wait loops use `monitorx`/`mwaitx`, which we replace by `pause` (`VICTORY_PATCH_WAITS`): a title thread that waits for work waits awake, at 100 % of its core |
| Translating list calls (`VICTORY_THIN`) | 8 `victory-list` | Up to 8: 36,000 calls a frame, 67,000 and 430 ms of work in a street chase (findings.md); every person is draws in several passes (shadows, depth, colour) |
| Streaming: zlib and BCPack decoded on the CPU | 24 `dstorage` (one per logical processor), normal priority | Yes, while the staging buffer (32 MiB in flight) lets them. People are many new textures and models |
| Making pipelines for new variants | 16 + 2 `victory-pipelines`, lowest and below-normal priority | Yes, but only with what nobody else wants; costs only if a frame waits for one |
| Textures partly mapped while they stream, read again around their unmapped pages (slow) every 4 frames (`VICTORY_TEXTURE_PARTIAL_SOON`, 30 without), and detiled whole on any change | the submitting thread and its helpers | Several cores while many people's textures stream |
| Write guards: the title's CPU writes (bone matrices of every person each frame) into watched memory | the title's threads, in our fault handler (kernel time) | It adds to the title's threads: one exception per guarded 64 KiB block written |
| The submitting thread's helpers (`shadow::wide`, `land` pools) | 6 `victory-wide`, `victory-land`, `victory-under`, `victory-records`, `victory-views`, above normal with `VICTORY_HELPER_PRIORITY=1` | They spread one thread's work; they sleep on a condition variable between jobs (no spinning unless `VICTORY_WIDE_SPIN` is set) |
| Paging, when the RAM is full | the system's (memory compression, the page writer) and every thread that faults | Yes, and none of it shows as our work |

Waits that spin, looked at: every `spin_loop`/`yield_now` loop of ours is bounded
(`watch::change_over` 2 ms, `watch::change_done` 1 s with `Sleep` after 100 tries,
the guards' block claims while another thread's `VirtualProtect` runs, `shadow::spin`
off unless `VICTORY_WIDE_SPIN`). The list translators poll every 1 ms only while
`VICTORY_THIN_GATE` holds a list back. None of them can keep 24 threads busy.

## The hypotheses, most likely first

1. **The RAM is full and the system pages.** 29.5 GB private in 31.1 GB, commit 49.5 GB:
   about 18 GB of what is committed can only be in the page file. Many people mean more
   of the title's memory in use, and our passes over title memory (refreshes, compares,
   hashes, card copies' CPU sides) touch it every frame. Pages read back from disk and
   compressed or written out cost processor time in the system (the memory compression
   process, not ours) and make every thread that touches them wait. That looks like
   100 % on all cores at a few frames a second. Signs: `the system's hard faults` in the
   thousands of pages a second, `free` under 1 GB, much time under `other processes` in
   the `thread CPU` line, a large kernel share in our groups. The cure is less memory:
   `--console series-s` (37 GB in place of 45 on the 7900 XTX PC), `-Output 1920x1080`,
   closing other programs, a larger page file does not help speed.
2. **Streaming on 24 threads.** The `dstorage` workers, one per logical processor at
   normal priority, decode zlib and BCPack on the CPU beside the title's threads. Signs: the
   `dstorage` group near 10 cores or more in `thread CPU`, `busy_workers` and
   `bcpack_workers` of the `dstorage: last 5.0 s` line.
3. **The title's threads wait awake, or starve.** With `mwaitx` replaced by `pause` a title
   job worker that waits keeps its core at 100 %. And `scripts\play.ps1` passes the
   title's own priorities (`VICTORY_TITLE_PRIORITIES=0`): six title threads, the streaming
   pager among them, run at idle priority, so with every core busy they hardly run and the
   streaming that people need falls behind. Signs: `start 0x...` groups (the title's
   threads, by where they started) at about one core per thread, `priority -15` on busy
   ones, and the `console CPU instructions that fault` line.
4. **List translation.** The `victory-list` group near 8 cores, many draws a frame in the
   frame lines.
5. **Textures streaming in.** Partly mapped textures read again every 4 frames. Signs: the
   submitting thread (`victory-submit`) and `victory-wide` busy; the A/B below flips
   `VICTORY_TEXTURE_PARTIAL_SOON`.
6. **Write guards.** `exceptions through the write guards' handler` in the tens of
   thousands a second, the kernel share of the title's groups high.
7. **Two core complexes.** On the 9900X every core has the same class and the same 32 MB
   cache, so `cores.rs` asks for nothing: the submitting thread and its helpers run on
   either complex, and what they pass between them crosses the fabric. New:
   `VICTORY_CCD_CORES=1` (off by default, A/B-able) keeps the submitting thread and its
   helpers (`VICTORY_FAST_CORES` stage 2) on the first complex. This explains slowness,
   not 100 % on every core.
8. **Pipelines for new people.** The `victory-pipelines` group busy, and lines `a host
   pipeline was waited for 50 ms or more`.
9. **The card's memory.** 12.5 of 13.8 GB: textures put out and uploaded again. The F3
   panel's VRAM, and the `slots shown late that waited for their texture's upload` line.
10. **`VICTORY_HELPER_PRIORITY=1`** ahead of the title's threads: newer than the report,
    so not its cause, but the A/B flips it.

## The diagnostic: `VICTORY_THREAD_CPU=1`

`crates/victory-gpu/src/threadcpu.rs`. Once a second a thread of ours reads every
thread's user and kernel time and groups them (by name without its number; unnamed ones
by where they started: `start <dll>`, or `start <base>+<offset>` for the title's code).
Every 5 s:

- `thread CPU, last 5.0 s, in cores of 24: the machine ..., this process ... (kernel ...),
  other processes ...; ... fps, ... frames over 100 ms, the longest ... ms; groups: ...;
  busiest threads: ...`. Each group is shown as cores (1.00: one logical processor all
  the time), threads, kernel share, priorities.
- `thread CPU, memory: working set, private, page faults a second; the system's hard
  faults: pages a second read in, pages written to the page file; free; commit;
  exceptions through the write guards' handler a second, guarded blocks opened a second`.

A second with a frame of 100 ms or more gives `slow frames: ... busiest then, in cores:
...` (at most one in 5 s). Off, it costs nothing; on, one look a second.

## The run (one, about five minutes)

Build as in README.md, then from the repository's folder in PowerShell (your own path
to the executable):

```
scripts\play.ps1 -Exe <your copy>game_scarlett_master.exe -More @{VICTORY_THREAD_CPU='1'; VICTORY_AB='15,VICTORY_HELPER_PRIORITY,VICTORY_CCD_CORES,VICTORY_TEXTURE_PARTIAL_SOON'} -Log crowd.log
```

Play to the crowd after the boat, then **stand among the people for at least three
minutes** (the A/B goes through its 8 phases of 15 s in 2 minutes), then walk somewhere
quieter for a minute and quit. Then paste what this prints:

```
Select-String -Path crowd.log -Pattern 'thread CPU|slow frames|A/B phase|dstorage: last|host pipeline was waited|console CPU instructions|our threads. processors|fps, .* ms/frame' | Select-Object -Last 120 | ForEach-Object Line
```

(The lines in red are only PowerShell showing what the program wrote to its error
stream.)

How to read it: the memory line and `other processes` say whether it is paging
(hypothesis 1); the groups say whose the cores are (2 to 8); the `A/B phase` lines give
each combination's frame times: `bits` lists the switches on in that phase, in the order
`VICTORY_HELPER_PRIORITY`, `VICTORY_CCD_CORES`, `VICTORY_TEXTURE_PARTIAL_SOON`. Compare
phases only among those played in the same crowd.

## "Waiting for flights before: title memory read" (2026-11-28)

Measured: per frame about 18 submissions; the submitting thread waits 2-15 ms (25-75 in
slow frames) before preparing, for landings of flights whose declared writes it reads.
From the code (`Host::submit_with`, `late_blocked`, `relay_wait`): a step of the
submission reads on the CPU title memory a flight in the air declared it writes (a title
buffer copy's source or destination, a fill of upload memory, a texture's memory, a copy
at its place out of upload memory, a reader of what such a copy writes, or another host
copy of what a copy done on the card wrote), and `VICTORY_CARD_STEPS` refused to take it
onto the card. The wait already lasts only until the flights that declared that memory
have landed, but flights land in order and the relay lands whatever the card has finished
as one batch, so it waits for the card to run the last such flight, every flight before
it, and the landing of finished ones behind it. And the whole submission waits for its
first stopped step, though the lists in front of it read nothing in the air. Title memory
in place (port 1's heap) is never declared, so it never makes this wait.

New, `crates/victory-gpu/src/host/readwait.rs`:

- Diagnostics build, every frame line: `waits for flights before preparing, title memory
  read, per frame: N waits, X ms (the card still running the flight needed .., landing
  after it .., not known ..); .. flights in the line, the one needed ..; .. lists, the
  first stopped ..; a cut (VICTORY_READ_CUT) possible in ..`, then `what declares the
  write the waits needed landed` (shader writes, texture read-backs, a copy done on the
  card, flights being landed), six lines `waited for <kind>: ms, steps stopping each, KB
  read of which KB under flights' writes; <memory kind>; <whether the title wrote it since
  its copy took it>; a cut possible in .. %; not done on the card: <why>`, and six lines
  `waited for the write declared over <range>` (the ranges waited for longest).
- `VICTORY_READ_CUT=1` (off; A/B-able): the lists in front of the first list a flight
  stops go to the card at once as a submission of their own; only the rest waits, and
  the front's preparing overlaps the card and the relay. Not where a list behind reads,
  writes or refreshes what the front declares, where a step behind may write anywhere
  (`Step::Run`) or into title memory in place, or where the steps on the card would take
  the submission whole. Its line: `submissions cut in front of the first list that waits`.
  In the model test (`readwait/tests.rs`) the lane waited about a quarter as long.
- `VICTORY_READ_LAND_FIRST=1` (off; A/B-able): while the submitting thread waits so, the
  relay lands finished flights only up to the one the wait needs, and the waiter goes on
  then. It can help only where `landing after it` is large and the relay lands many
  flights at once.

Not done: more steps taken onto the card. The "the card's copy is authoritative" case is
what `VICTORY_CARD_STEPS` already does for copies and fills; the `not done on the card`
reasons of the new lines say which refusal to lift next.

```powershell
scripts\play.ps1 -Exe <your copy>game_scarlett_master.exe -Log crowd4.log -More @{VICTORY_THREAD_CPU='1'; VICTORY_AB='15,VICTORY_READ_CUT,VICTORY_READ_LAND_FIRST'}
Select-String -Path crowd4.log -Pattern 'A/B phase|fps, .* ms/frame|worked by step|title memory read, per frame|  waited for|what declares the write|submissions cut in front' | Select-Object -Last 80 | ForEach-Object Line
```

`bits`: 1 `VICTORY_READ_CUT`, 2 `VICTORY_READ_LAND_FIRST`.

## The read waits that are left, and "preparing" broken down (2026-11-28, run crowd4)

Measured: every wait left of "waiting for flights before: title memory read" (2-8 ms a frame,
0.1-0.23 waits) was a fill of a constant buffer's slot: 60-170 fills stopping each, 500-780 KB
read, all of it under flights' declared writes, in host copies in the card's memory that
shaders and copies at their place write (small ranges written every frame, such as
`0xdc2f91780+0x278`, `0xdc2fbeb80+0x1160`). The flight needed was about the 15th of 17 in
the line: the wait was for almost the whole queue. The first list stopped was list 0, so
`VICTORY_READ_CUT` never cut; `VICTORY_READ_LAND_FIRST` could only save the 0.03-1 ms of
landing after it. `VICTORY_CARD_STEPS` refused them: a copy at its place in a list writes
what they read, and bytes taken in front of all the lists would be older than the console's.

New, `crates/victory-gpu/src/host/cbcopy.rs`: `VICTORY_CB_FROM_COPY=1` (off; A/B-able;
needs renderer port 5, `VICTORY_PORT_CBV=1`, on in `scripts\play.ps1`). A table's constant
buffer whose memory lies in a host copy that is not title memory in place and that shaders
were declared to write is not filled on the CPU at all: the raw twin of its slot is a view of
the host copy itself (as port 5 does for title memory in place), the range is refreshed at
submission like any buffer view, and the card reads it when the draw runs. The host copy
then holds what every flight ahead wrote through it (landed or not), what the lists ahead
in the same submission wrote at their place, and the title's CPU writes put in beside the
flights' (the relay's merge). The submission still waits where a flight in the air writes
those bytes other than through that host copy (a texture read back there, another host copy
of the same memory): `waited for a constant buffer read out of its host copy, written there
not through it`. The model test (`host::cbcopy::tests`) runs 40 random lanes against one
memory: every constant read and title memory at the end are the console's; waits 267
against 1,405 with the fills; without the wait for read-backs all 40 go wrong.
`VICTORY_CB_FROM_COPY_ALL=1` (off; A/B-able) also takes host copies shaders never wrote
(no wait to save there; a refresh in place of a copy on the submitting thread).
Its line: `constant buffers read by the card out of their host copy, per frame`.

New, diagnostics build, `crates/victory-gpu/src/host/prepsplit.rs`: the submitting
thread's own "preparing" by part of the submission (gathering what to ask, asking the
write watch, title bytes under flights' writes, refreshes ahead, the lists' steps, preludes,
the wide fills, the last refreshes, snapshots, views shaders pick, declared writes, copies in
the card's memory, the heaps' records), largest first, waits for landings left out; and the
lists' steps by kind (refreshes noted, title copies, fills of upload memory, fills of
constant buffers' slots, copies at their place, steps of ours, shader writes declared,
textures noted, constant buffers out of their copy, steps done on the card, textures
claimed) with their counts, and the time between the steps per list. Recording the lists
(root and table bindings, state tracking) is the list threads' work, not in "preparing".

```powershell
scripts\play.ps1 -Exe <your copy>game_scarlett_master.exe -Log crowd5.log -More @{VICTORY_THREAD_CPU='1'; VICTORY_AB='15,VICTORY_CB_FROM_COPY,VICTORY_CB_FROM_COPY_ALL'}
Select-String -Path crowd5.log -Pattern 'A/B phase|fps, .* ms/frame|worked by step|preparing by part|steps by kind|title memory read, per frame|  waited for|out of their host copy|renderer port 5' | Select-Object -Last 60 | ForEach-Object Line
```

`bits`: 1 `VICTORY_CB_FROM_COPY`, 2 `VICTORY_CB_FROM_COPY_ALL` (which does nothing without 1).
Compare the phases with bit 1 against those without: the `title memory read` waits should
be gone or nearly, and see whether `title bytes under flights' writes` grew in their place.

## The submitting thread's serial preparing (crowd5, 2026-11-28)

Measured (crowd5, `VICTORY_CB_FROM_COPY` on): preparing 25-32 ms a frame of the lane's own
work, 17 submissions, 230 lists. Largest: refreshes ahead of writes 9-13 ms, the lists' steps
4.5-5.7, asking the write watch 3.6-4.7, gathering what to ask 0.8-1.9. From the code:

- **Refreshes ahead of writes** is `Batch::refresh_front` (with `VICTORY_JOIN_PARTS` it is
  on): every copy the submission refreshes, up to its first write by the submission's own
  shaders in each part, brought up to date in front of all the steps, together with the
  textures due. It is already wide (`victory-wide`, 6 + the lane): (1) the steps gone over,
  a list per thread (renderer port 6), but one list holds most of a frame's 30,000-39,000
  refreshes, so one thread does most of it; (2) joined into spans on the lane; (3) those
  known to copy nothing told apart on the threads (`VICTORY_KNOWN_FIRST`; 7,000 of 8,000
  spans a frame); (4) the rest refreshed on the threads, textures first (their wall time
  only: one long texture or copy holds all of them). The refresh line said 27 MB a frame,
  10 ms of the threads' time, 2-3 GB/s (windows in card memory 15 MB in 5.7 ms).
- **Asking the write watch** is `watch::ask_once_beside`: one kernel asking over each run of
  ranges within 8 MiB of one another, the rest alone, under a hold of everything that waits
  for other threads' askings. 307 calls over 2,030 MB a frame, 3.2 ms (all threads).
- **Copies at their place** (28 steps, 1.2-1.5 ms) are not the copies (96 KB): each one that
  writes title memory flushes the refreshes noted since the last such step, and then forgot
  every copy refreshed in front and every texture checked, so the refreshes behind it were
  asked and done again in flushes, and the textures checked again ("textures claimed").

New, all off, all A/B-able:

- `VICTORY_NARROW_WRITES=1`: a title buffer copy or a copy at its place makes stale only the
  copies refreshed in front and the textures checked whose title memory lies over the bytes
  it wrote; only where those bytes are memory the kernel watches (no other address shows
  them); a step of ours still makes everything stale. Test:
  `refresh_tests::narrowed_title_writes_lose_no_write` (title memory of both kinds, two views
  of one section, our writes and the title's anywhere; it fails if the narrowing keeps
  everything or narrows writes into views).
- `VICTORY_PLAN_CHUNKS=1`: the steps gone over once, in pieces of 2,048 on the threads, for
  both the asking (gathering what to ask) and the refreshes in front. Same spans: `plan_tests`.
  Its time then shows under "gathering what to ask".
- `VICTORY_ASK_GAP_SMALL=1`: kernel askings join ranges within 1 MiB, not 8: fewer pages
  walked, more calls. The same pages are asked about.
- Existing, never measured in a crowd: `VICTORY_ASK_SPREAD=1` (the kernel askings of one
  submission on the landing threads at once), `VICTORY_KNOWN_FIRST` (on; off: the looks and
  the refreshes in one pass on the threads, which port 7's journal may no longer slow).

New lines (diagnostics build, under `preparing by part`):
`refreshes ahead of writes per frame, ms (..): the steps gone over, joined, those known to
copy nothing told apart, the write watch asked ahead, refreshed on the threads; submissions,
steps, the most of one list or piece; spans, known to copy nothing, refreshed (MB), textures;
on the threads .. ms of work summed, the longest one piece ..` (longest piece near the wide
part's time: one piece holds the rest; work summed / 7 near it: the threads are the limit),
`title memory written by the lists' steps per frame: writes, narrowed, copies kept / dropped,
textures kept / dropped, their flushes` and `asking the write watch per frame, the submitting
thread: askings, ranges, kernel calls (refused) over .. MB walked for .. MB of the ranges,
ms in the kernel, pages found; ms ending the asking before, waiting for the other threads'
askings, asking ahead, the rest` (with `VICTORY_ASK_SPREAD` the calls on other threads are
not counted there, only the time).

```powershell
scripts\play.ps1 -Exe <your copy>game_scarlett_master.exe -Log crowd6.log -More @{VICTORY_THREAD_CPU='1'; VICTORY_AB='12,VICTORY_NARROW_WRITES,VICTORY_PLAN_CHUNKS,VICTORY_ASK_SPREAD,VICTORY_ASK_GAP_SMALL'}
Select-String -Path crowd6.log -Pattern 'A/B phase|fps, .* ms/frame|worked by step|preparing by part|steps by kind|refreshes ahead of writes per frame|written by the lists. steps|asking the write watch per frame|asking about title memory' | Select-Object -Last 300 | ForEach-Object Line
```

`bits`: 1 `VICTORY_NARROW_WRITES`, 2 `VICTORY_PLAN_CHUNKS`, 4 `VICTORY_ASK_SPREAD`, 8
`VICTORY_ASK_GAP_SMALL`; 16 phases of 12 s, so at least seven minutes in the crowd for two
rounds.
