//! The waits of a submission for flights in the air because preparing it
//! reads title memory they may write ("waiting for flights before: title
//! memory read", the relay's second stage), looked at closely
//! (diagnostics), and two ways to wait less, both off and A/B-able.
//!
//! Where such a wait comes from (`Host::submit_with`): [`late_blocked`]
//! found a step of the submission that reads, on the CPU, title memory a
//! flight declared it writes (a title buffer copy's source or destination, a
//! fill of upload memory, a texture's memory, a copy at its place out of
//! upload memory, a reader of what such a copy writes, or another host copy
//! of what a copy done on the card wrote), and [`card_steps`] could not take
//! the steps onto the card. The submitting thread then stands in
//! [`relay_wait`] until the relay has landed every flight whose declared
//! writes stop the submission. Flights land in the order they were sent, so
//! that is the last such flight and every one before it; and the relay lands
//! whatever the card has finished as one batch, so the wait also covers the
//! landing of finished flights behind the one it needs.
//!
//! - `VICTORY_READ_CUT=1`: the lists in front of the first list that is
//!   stopped go to the card at once, as a submission of their own, and only
//!   the rest waits ([`cut`]); their preparing overlaps the card and the
//!   relay instead of following the wait. Only where nothing behind the cut
//!   reads or writes on the CPU what the lists in front declare they write,
//!   no step behind it may write anywhere (`Step::Run`) or into title memory
//!   the card reads in place, and the steps on the card would not have
//!   taken the submission whole. What is cut is two submissions in the
//!   order of the title's one, as `card_steps::cut_for` makes them.
//! - `VICTORY_READ_LAND_FIRST=1`: while the submitting thread waits so, the
//!   relay lands the finished flights only up to the one the wait needs
//!   ([`needed`], [`cap`]) and the waiter goes on then; the flights behind it
//!   land in the next batch. Nothing lands in another order, nothing lands
//!   that the card has not run: only the batches are smaller.
//!
//! The diagnostics (`[`probe`]`, every frame line): per wait, every step
//! that stops it by kind, the bytes it reads and of them the bytes under
//! flights' declared writes, what kind of memory it is, whether the title
//! wrote it since its copy took it, which flight of how many it needs and
//! what declares the write there, the wait split into the card still
//! running that flight and the landing after it, and where a cut would have
//! been made.

use super::*;

/// `VICTORY_READ_CUT` (off; A/B-able).
pub(super) fn read_cut() -> bool {
    crate::toggled!("VICTORY_READ_CUT", off)
}

/// `VICTORY_READ_LAND_FIRST` (off; A/B-able).
pub(super) fn land_first() -> bool {
    crate::toggled!("VICTORY_READ_LAND_FIRST", off)
}

/// The fence of the flight a waiting submission needs landed
/// ([`land_first`]); 0: none.
static WANT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A submission now waits for the flight signalled with `fence` (0: no
/// longer).
pub(super) fn want(fence: u64) {
    WANT.store(fence, Ordering::Release);
}

/// For the relay's thread: of the `n` things of the line (`fences`, as
/// [`landable`] takes them) that can be landed now, how many to land, so
/// that a submission waiting for one of them goes on as soon as it has.
pub(super) fn cap(fences: &[Option<u64>], n: usize) -> usize {
    capped(fences, n, WANT.load(Ordering::Acquire))
}

/// [`cap`] for the flight `want` (0: all `n`): up to it and what follows it
/// (its writes and the signals behind it), not the next flight.
fn capped(fences: &[Option<u64>], n: usize, want: u64) -> usize {
    if want == 0 {
        return n;
    }
    let Some(p) = fences[..n]
        .iter()
        .position(|f| f.is_some_and(|f| f >= want))
    else {
        return n;
    };
    fences[p + 1..n]
        .iter()
        .position(Option::is_some)
        .map_or(n, |q| p + 1 + q)
}

/// Which flight of the line a submission that reads title memory needs
/// landed.
#[derive(Clone, Copy, Default)]
pub(super) struct Needed {
    /// Its fence (0: none of those in the line; one being landed).
    pub(super) fence: u64,
    /// Its place among the flights in the line, from 1.
    of: usize,
    /// Flights in the line.
    flights: usize,
    /// What declares the write that stops the submission.
    by: &'static str,
}

/// The last flight of `line` whose own writes stop `runs` (a hint: the wait
/// itself still looks at all of them).
pub(super) fn needed(line: &Line, runs: &[&HostList]) -> Needed {
    let mut out = Needed {
        by: "flights being landed",
        ..Needed::default()
    };
    for item in &line.line {
        let Late::Run(flight) = item else {
            continue;
        };
        out.flights += 1;
        let stops = |ranges: &mut dyn Iterator<Item = (usize, usize)>| {
            let mut joined = Vec::new();
            join_ranges(&mut joined, ranges);
            blocked_by(&joined, runs, false) == Some(WHY_READ)
        };
        let by = if stops(&mut flight.back.iter().flat_map(|(_, r)| r.iter().copied())) {
            Some("shader writes")
        } else if stops(&mut flight.texture_back_ranges.iter().copied()) {
            Some("texture read-backs")
        } else if card_steps::copied_read(&card_steps::flight_copies(flight), runs) {
            Some("a copy done on the card")
        } else {
            None
        };
        if let Some(by) = by {
            (out.fence, out.of, out.by) = (flight.fence, out.flights, by);
        }
    }
    out
}

/// What the lists in front of a cut declare they write, or leave to be
/// written when they have run.
fn front_writes(front: &[&HostList]) -> Vec<(usize, usize)> {
    let mut written: Vec<(usize, usize)> = declared_writes(front)
        .into_iter()
        .flat_map(|(_, ranges)| ranges)
        .collect();
    for list in front {
        let deferred = list.deferred();
        written.extend(
            deferred
                .writes
                .iter()
                .map(|&(at, _, bytes)| (at, at + bytes)),
        );
        written.extend(
            deferred.backs.iter().map(|&(_, at, [row, rows, pitch])| {
                (at, at + rows.saturating_sub(1) * pitch + row)
            }),
        );
        written.extend(
            deferred
                .texture_backs
                .iter()
                .map(crate::texback::Back::range),
        );
    }
    let mut joined = Vec::new();
    join_ranges(&mut joined, written);
    joined
}

/// Whether title memory at `[at, at + len)` is read by the card in place.
fn in_place(at: usize, len: usize) -> bool {
    crate::shadow::find(at as u64, len.max(1) as u64).is_some_and(|s| s.in_place())
}

/// With [`read_cut`]: before which list of `runs` the submission is cut so
/// that the lists in front go to the card without waiting for flights.
pub(super) fn cut(runs: &[&HostList]) -> Option<usize> {
    if !relay_exact() || runs.len() < 2 {
        return None;
    }
    let (written, copies) = {
        let line = line();
        if line.written.is_empty() {
            return None;
        }
        (line.written.clone(), card_steps::copies(&line))
    };
    let cut = cut_at(&written, &copies, runs, true);
    if let Some(at) = cut {
        CUTS[0].fetch_add(1, Ordering::Relaxed);
        CUTS[1].fetch_add(at as u64, Ordering::Relaxed);
        CUTS[2].fetch_add(runs.len() as u64, Ordering::Relaxed);
    }
    cut
}

/// Since the last frame line: cuts ([`cut`]), lists in front of them, lists
/// of the submissions cut.
static CUTS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// [`cut`] against flights that write `written` (in order, joined) and the
/// destinations `copies` of copies done on the card; `card`: whether a
/// submission the steps on the card would take is left whole.
pub(super) fn cut_at(
    written: &[(usize, usize)],
    copies: &[card_steps::Writer],
    runs: &[&HostList],
    card: bool,
) -> Option<usize> {
    let stopped = |lists: &[&HostList]| {
        blocked_by(written, lists, false).is_some() || card_steps::copied_read(copies, lists)
    };
    let b = runs.iter().position(|l| stopped(std::slice::from_ref(l)))?;
    if b == 0 {
        return None;
    }
    let (front, back) = runs.split_at(b);
    // (A copy at its place in front, read behind: the whole of the front
    // is looked at once more.)
    if stopped(front) {
        return None;
    }
    // Behind the cut its steps are done after the front has gone to the
    // card, not before: nothing there may write where the card reads title
    // memory itself, nor anywhere at all.
    for list in back {
        for step in &list.deferred().copies {
            match step {
                Step::Run(_) => return None,
                &Step::Copy(dst, _, len) if in_place(dst, len) => return None,
                Step::Placed(p) if in_place(p.dst, p.len) => return None,
                _ => {}
            }
        }
    }
    if card && card_steps::planned(written, runs) {
        return None;
    }
    // Nothing behind waits for the front to land instead (it would wait
    // longer than whole), nor finds its refreshes under the front's writes.
    let ahead = front_writes(front);
    if !ahead.is_empty() {
        if blocked_by(&ahead, back, false).is_some() {
            return None;
        }
        let under = back.iter().any(|l| {
            l.deferred()
                .copies
                .iter()
                .any(|s| matches!(s, Step::Refresh(_, at, len) if touches(&ahead, *at, *at + *len)))
        });
        if under {
            return None;
        }
    }
    Some(b)
}

/// For the frame line, without the diagnostics too.
pub(super) fn log(frames: f64) {
    let c: Vec<f64> = CUTS
        .iter()
        .map(|c| c.swap(0, Ordering::Relaxed) as f64)
        .collect();
    if read_cut() || c[0] > 0.0 {
        tracing::info!(
            "submissions cut in front of the first list that waits for flights it reads from, per frame (VICTORY_READ_CUT): {:.2}, \
             {:.1} of {:.1} lists in front on average",
            c[0] / frames,
            if c[0] > 0.0 { c[1] / c[0] } else { 0.0 },
            if c[0] > 0.0 { c[2] / c[0] } else { 0.0 },
        );
    }
    #[cfg(feature = "diagnostics")]
    diag::log(frames);
}

#[cfg(feature = "diagnostics")]
pub(super) use diag::{probe, taken, waited};

#[cfg(feature = "diagnostics")]
mod diag {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::time::Instant;

    /// What stops a submission: the kind of step, why the card did not take
    /// it, the kind of memory, whether the title wrote it since.
    type Key = (&'static str, &'static str, &'static str, &'static str);

    /// One wait, looked at before it began.
    pub(in crate::host) struct Probe {
        key: Key,
        /// Steps that stop it, the bytes they read, of those under flights'
        /// writes.
        steps: u64,
        bytes: u64,
        overlap: u64,
        /// The declared write the first one lies in (from, bytes), and the
        /// address it reads.
        declared: (usize, usize),
        at: usize,
        pub(in crate::host) needed: Needed,
        lists: usize,
        /// The first list stopped, and the cut [`cut_at`] would make.
        first: usize,
        cut: Option<usize>,
        began: Instant,
    }

    fn range_type(at: usize, len: usize) -> &'static str {
        let watched = crate::watch::kernel_watched(at, at + len.max(1));
        match crate::shadow::find(at as u64, len.max(1) as u64) {
            None => "no host copy",
            Some(s) if s.in_place() => "in place",
            Some(s) if s.carded() && watched => "a copy in the card's memory, write-watched",
            Some(s) if s.carded() => "a copy in the card's memory, guarded or not watched",
            Some(_) if watched => "a copy in the PC's memory, write-watched",
            Some(_) => "a copy in the PC's memory, guarded or not watched",
        }
    }

    fn title_wrote(at: usize, len: usize) -> &'static str {
        match crate::shadow::find(at as u64, len.max(1) as u64) {
            Some(s) if !s.in_place() => {
                if !s.writes_pending_in(at, at + len) {
                    "its copy's shaders do not write it"
                } else if s.stale_under_writes(at, len) {
                    "the title wrote it since its copy took it, or not known"
                } else {
                    "the title did not write it since its copy took it"
                }
            }
            _ if crate::watch::written_since_taken(at, len) => "written since taken (guards)",
            _ => "not known",
        }
    }

    fn overlap(written: &[(usize, usize)], from: usize, to: usize) -> u64 {
        let i = written.partition_point(|r| r.1 <= from);
        written[i..]
            .iter()
            .take_while(|r| r.0 < to)
            .map(|r| (r.1.min(to) - r.0.max(from)) as u64)
            .sum()
    }

    /// Before a wait of `runs` for flights that write `written`, with the
    /// card copies' destinations `copies` and the flight it needs.
    pub(in crate::host) fn probe(
        written: &[(usize, usize)],
        copies: &[card_steps::Writer],
        runs: &[&HostList],
        needed: Needed,
    ) -> Probe {
        let refused = BLAMED.lock().unwrap_or_else(|e| e.into_inner()).1;
        let (mut steps, mut bytes, mut over) = (0u64, 0u64, 0u64);
        let mut first: Option<(&'static str, usize, usize)> = None;
        let mut first_list = runs.len();
        let mut placed = false;
        'lists: for (l, list) in runs.iter().enumerate() {
            for step in &list.deferred().copies {
                let hit = match step {
                    &Step::Copy(dst, src, len) => match copy_blocked(written, dst, src, len) {
                        Some(true) => Some(("a buffer copy's source", src, len)),
                        Some(false) => Some(("a buffer copy's destination", dst, len)),
                        None => None,
                    },
                    Step::Fill(_, src, len, to) => read_blocked(written, *src, *len).then_some((
                        match to {
                            Some(card_steps::FillTo::Slot(..)) => {
                                "a fill of a constant buffer's slot"
                            }
                            Some(card_steps::FillTo::Buffer(_)) => "a fill of an upload buffer",
                            None => "a fill of upload memory the card cannot be given",
                        },
                        *src,
                        *len,
                    )),
                    Step::Texture(upload) => {
                        let (at, len) = upload.staging.memory();
                        touches(written, at, at + len).then_some(("a texture", at, len))
                    }
                    Step::CardRead(shadow, at, len) => super::cbcopy::blocked(written, shadow, *at, *len).then_some((
                        "a constant buffer read out of its host copy, written there not through it",
                        *at,
                        *len,
                    )),
                    Step::Placed(p) => match p.waits(written) {
                        place::Waits::Yes => {
                            Some(("a copy at its place, out of upload memory", p.src, p.len))
                        }
                        place::Waits::ForReaders => {
                            placed = true;
                            None
                        }
                        place::Waits::No => None,
                    },
                    Step::Run(_) => break 'lists,
                    _ => None,
                };
                if let Some((kind, at, len)) = hit {
                    first_list = first_list.min(l);
                    steps += 1;
                    bytes += len as u64;
                    over += overlap(written, at, at + len);
                    first.get_or_insert((kind, at, len));
                }
            }
        }
        let (kind, at, len) = match first {
            Some(f) => f,
            None if placed && place::read_by(runs, written) => {
                ("what a copy at its place writes", 0, 0)
            }
            None => ("a host copy of what a copy done on the card wrote", 0, 0),
        };
        let (range, wrote) = if len > 0 {
            (range_type(at, len), title_wrote(at, len))
        } else {
            ("", "")
        };
        let i = written.partition_point(|r| r.1 <= at);
        let declared = written
            .get(i)
            .filter(|r| len > 0 && r.0 < at + len)
            .map_or((0, 0), |r| (r.0, r.1 - r.0));
        Probe {
            key: (kind, refused, range, wrote),
            steps,
            bytes,
            overlap: over,
            declared,
            at,
            needed,
            lists: runs.len(),
            first: first_list.min(runs.len()),
            cut: cut_at(written, copies, runs, false),
            began: Instant::now(),
        }
    }

    /// The relay's batches lately: the highest fence of each and when it
    /// was taken.
    static TAKEN: Mutex<VecDeque<(u64, Instant)>> = Mutex::new(VecDeque::new());

    /// The relay took flights up to `fence` to land them.
    pub(in crate::host) fn taken(fence: u64) {
        if fence == 0 {
            return;
        }
        let mut taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
        if taken.len() >= 32 {
            taken.pop_front();
        }
        taken.push_back((fence, Instant::now()));
    }

    #[derive(Default)]
    struct Stats {
        by_key: HashMap<Key, [u64; 6]>,
        by_range: HashMap<(usize, usize, &'static str), [u64; 3]>,
        /// Waits, us, of it the card still running the flight needed, the
        /// landing after it, not known; flights in the line, the one needed;
        /// lists, the first stopped; waits a cut would have shortened,
        /// lists in front then; waits whose flight was one being landed.
        all: [u64; 12],
        by: HashMap<&'static str, [u64; 2]>,
    }

    static STATS: Mutex<Option<Stats>> = Mutex::new(None);

    /// The wait `probe` looked at is over.
    pub(in crate::host) fn waited(probe: Probe) {
        let end = Instant::now();
        let us = (end - probe.began).as_micros() as u64;
        // When the relay took the flight needed (at once if it was taken).
        let took = (probe.needed.fence > 0)
            .then(|| {
                let taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
                taken
                    .iter()
                    .find(|t| t.0 >= probe.needed.fence)
                    .map(|t| t.1)
            })
            .flatten();
        let mut stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
        let s = stats.get_or_insert_with(Stats::default);
        let e = s.by_key.entry(probe.key).or_default();
        for (e, v) in e.iter_mut().zip([
            1,
            us,
            probe.steps,
            probe.bytes,
            probe.overlap,
            u64::from(probe.cut.is_some()),
        ]) {
            *e += v;
        }
        let r = s
            .by_range
            .entry((probe.declared.0, probe.declared.1, probe.key.0))
            .or_default();
        *r = [r[0] + 1, r[1] + us, probe.at as u64];
        let b = s.by.entry(probe.needed.by).or_default();
        *b = [b[0] + 1, b[1] + us];
        let a = &mut s.all;
        a[0] += 1;
        a[1] += us;
        match took {
            Some(t) => {
                let card = t.saturating_duration_since(probe.began).as_micros() as u64;
                a[2] += card.min(us);
                a[3] += us - card.min(us);
            }
            None => a[4] += us,
        }
        a[5] += probe.needed.flights as u64;
        a[6] += probe.needed.of as u64;
        a[7] += probe.lists as u64;
        a[8] += probe.first as u64;
        if let Some(c) = probe.cut {
            a[9] += 1;
            a[10] += c as u64;
        }
        a[11] += u64::from(probe.needed.fence == 0);
    }

    pub(super) fn log(frames: f64) {
        let Some(s) = STATS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let a = s.all.map(|v| v as f64);
        let n = a[0].max(1.0);
        let ms = |us: f64| us / 1e3 / frames;
        tracing::info!(
            "waits for flights before preparing, title memory read, per frame: {:.2} waits, {:.2} ms (the card still running the \
             flight needed {:.2}, landing after it {:.2}, not known {:.2}{}); {:.1} flights in the line, the one needed {:.1} on \
             average ({:.2} of the waits for flights being landed already); {:.1} lists, the first stopped {:.1}; a cut \
             (VICTORY_READ_CUT) possible in {:.2} of them, {:.1} lists in front",
            a[0] / frames,
            ms(a[1]),
            ms(a[2]),
            ms(a[3]),
            ms(a[4]),
            if land_first() {
                ", VICTORY_READ_LAND_FIRST on"
            } else {
                ""
            },
            a[5] / n,
            a[6] / n,
            a[11] / frames,
            a[7] / n,
            a[8] / n,
            a[9] / frames,
            if a[9] > 0.0 { a[10] / a[9] } else { 0.0 },
        );
        let mut by: Vec<_> = s.by.into_iter().collect();
        by.sort_unstable_by_key(|b| std::cmp::Reverse(b.1[1]));
        let by: Vec<String> = by
            .iter()
            .map(|(k, [n, us])| {
                format!("{k} {:.2} ms in {:.2}", ms(*us as f64), *n as f64 / frames)
            })
            .collect();
        tracing::info!(
            "  what declares the write the waits needed landed, per frame: {}",
            by.join(", ")
        );
        let mut keys: Vec<_> = s.by_key.into_iter().collect();
        keys.sort_unstable_by_key(|k| std::cmp::Reverse(k.1[1]));
        for ((kind, refused, range, wrote), [n, us, steps, bytes, over, cut]) in
            keys.into_iter().take(6)
        {
            let n = n as f64;
            tracing::info!(
                "  waited for {kind}: {:.2} ms in {:.2} per frame, {:.1} steps stopping each, {:.1} KB read of which {:.1} KB under \
                 flights' writes; {range}; {wrote}; a cut possible in {:.0} %; not done on the card: {}",
                ms(us as f64),
                n / frames,
                steps as f64 / n,
                bytes as f64 / n / 1024.0,
                over as f64 / n / 1024.0,
                cut as f64 * 100.0 / n,
                if refused.is_empty() {
                    "(nothing said)"
                } else {
                    refused
                },
            );
        }
        let mut ranges: Vec<_> = s.by_range.into_iter().collect();
        ranges.sort_unstable_by_key(|r| std::cmp::Reverse(r.1[1]));
        for ((from, size, kind), [n, us, at]) in ranges.into_iter().take(6) {
            tracing::info!(
                "  waited for the write declared over {from:#x}+{size:#x}: {:.2} ms in {:.2} per frame, {kind}, last at {at:#x}",
                ms(us as f64),
                n as f64 / frames,
            );
        }
    }
}

#[cfg(test)]
mod tests;
