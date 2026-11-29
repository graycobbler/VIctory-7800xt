//! The submitting thread's "preparing" (`lanesplit::PREPARING`, the
//! `worked by step` line) broken down further (diagnostics build): by part
//! of `Host::submit_with`, and the lists' steps (`HostList::run_deferred`)
//! by kind of step. Only what the lane's thread does is counted, as in
//! `lanesplit`; waits for landings inside the preparing are left out of the
//! part they fall in (they are `waited inside it` there).
//!
//! What is not here: recording the lists (root and table bindings, state
//! tracking, the descriptors of tables) is done by the list threads
//! (`victory-list`) when the title records, not by the lane, unless the lane
//! records a list itself; it does not count in "preparing".
//!
//! The kinds are timed from one step to the next (one clock read a step, on
//! the lane only): a step's time is what it does on the CPU, with what it
//! calls (a title copy's flush of the fills before it, a shader write's
//! flush of its copy's refreshes).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// Parts of the preparing, in order.
pub(super) const GATHER: usize = 0;
pub(super) const ASK: usize = 1;
pub(super) const UNDER: usize = 2;
pub(super) const AHEAD: usize = 3;
pub(super) const STEPS: usize = 4;
pub(super) const PRELUDES: usize = 5;
pub(super) const WIDE_FILLS: usize = 6;
pub(super) const LAST_REFRESHES: usize = 7;
pub(super) const SNAPSHOTS: usize = 8;
pub(super) const CARD_LOW: usize = 9;
pub(super) const PICKED: usize = 10;
pub(super) const DECLARED: usize = 11;
pub(super) const CARD_BEFORE: usize = 12;
pub(super) const PLACED_REFS: usize = 13;
pub(super) const HEAPS: usize = 14;
const PARTS: usize = 15;
const PART_NAMES: [&str; PARTS] = [
    "gathering what to ask",
    "asking the write watch",
    "title bytes under flights' writes",
    "refreshes ahead of writes",
    "the lists' steps",
    "preludes (texture uploads, the lists put in order)",
    "the fills of upload memory on the wide helpers (VICTORY_WIDE_FILLS)",
    "the last refreshes (flush)",
    "snapshots",
    "the card's results running low",
    "views shaders pick (declared, write-combined)",
    "declared writes gathered",
    "copies in the card's memory (sends, the compare)",
    "copies at their place taken by the references",
    "the heaps' records waited for, slots that waited for textures",
];

/// Kinds of step of the lists, and what comes after them in `run_deferred`.
pub(super) const K_REFRESH: usize = 0;
pub(super) const K_COPY: usize = 1;
pub(super) const K_FILL: usize = 2;
pub(super) const K_FILL_CB: usize = 3;
pub(super) const K_PLACED: usize = 4;
pub(super) const K_RUN: usize = 5;
pub(super) const K_HOST: usize = 6;
pub(super) const K_GPU_WRITE: usize = 7;
pub(super) const K_TEXTURE: usize = 8;
pub(super) const K_CARD_READ: usize = 9;
pub(super) const K_TAKEN: usize = 10;
pub(super) const K_CLAIMS: usize = 11;
const KINDS: usize = 12;
const KIND_NAMES: [&str; KINDS] = [
    "refreshes noted",
    "title buffer copies",
    "fills of upload memory",
    "fills of constant buffers' slots",
    "copies at their place",
    "steps of ours that may write anywhere",
    "steps of ours on host memory",
    "shader writes declared (their copy's refreshes flushed, snapshots)",
    "textures noted",
    "constant buffers read out of their host copy (VICTORY_CB_FROM_COPY)",
    "steps done on the card instead",
    "textures claimed (refreshed, uploads chosen)",
];

static PART_NS: [AtomicU64; PARTS] = [const { AtomicU64::new(0) }; PARTS];
static KIND_NS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static KIND_N: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
/// `run_deferred` calls on the lane and their nanoseconds whole.
static LISTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The parts of one preparing, on the lane only.
pub(super) struct Marks {
    last: Option<Instant>,
    waited: u64,
}

impl Marks {
    pub(super) fn begin(at: Instant) -> Marks {
        Marks {
            last: crate::queue::on_lane().then_some(at),
            waited: 0,
        }
    }

    /// What came since the last mark was `part`, less the waits for landings
    /// noted in it.
    pub(super) fn mark(&mut self, part: usize) {
        if let Some(last) = self.last {
            let now = Instant::now();
            let ns = ((now - last).as_nanos() as u64).saturating_sub(std::mem::take(&mut self.waited));
            PART_NS[part].fetch_add(ns, Relaxed);
            self.last = Some(now);
        }
    }

    /// A wait for landings of that long in the part under way.
    pub(super) fn waited(&mut self, wait: std::time::Duration) {
        self.waited += wait.as_nanos() as u64;
    }
}

/// The kinds of step of one `run_deferred`, on the lane only.
pub(super) struct Kinds {
    began: Option<Instant>,
    last: Instant,
    kind: usize,
}

impl Kinds {
    pub(super) fn begin() -> Kinds {
        let now = Instant::now();
        Kinds {
            began: crate::queue::on_lane().then_some(now),
            last: now,
            kind: KINDS,
        }
    }

    /// A step of `kind` begins (the one before it ends).
    pub(super) fn at(&mut self, kind: usize) {
        if self.began.is_none() {
            return;
        }
        let now = Instant::now();
        if self.kind < KINDS {
            KIND_NS[self.kind].fetch_add((now - self.last).as_nanos() as u64, Relaxed);
        }
        KIND_N[kind].fetch_add(1, Relaxed);
        (self.last, self.kind) = (now, kind);
    }

    /// The call ends.
    pub(super) fn end(mut self) {
        let Some(began) = self.began else {
            return;
        };
        let now = Instant::now();
        if self.kind < KINDS {
            KIND_NS[self.kind].fetch_add((now - self.last).as_nanos() as u64, Relaxed);
        }
        self.kind = KINDS;
        LISTS[0].fetch_add(1, Relaxed);
        LISTS[1].fetch_add((now - began).as_nanos() as u64, Relaxed);
    }
}

/// For the frame line.
pub(super) fn line(frames: f64) {
    let ms = |n: &AtomicU64| n.swap(0, Relaxed) as f64 / 1e6 / frames;
    let parts: Vec<f64> = PART_NS.iter().map(ms).collect();
    let kinds: Vec<f64> = KIND_NS.iter().map(ms).collect();
    let counts: Vec<f64> = KIND_N.iter().map(|n| n.swap(0, Relaxed) as f64 / frames).collect();
    let lists = LISTS[0].swap(0, Relaxed) as f64 / frames;
    let whole = ms(&LISTS[1]);
    let total: f64 = parts.iter().sum();
    if total == 0.0 && lists == 0.0 {
        return;
    }
    let mut by_part: Vec<(usize, f64)> = parts.iter().copied().enumerate().collect();
    by_part.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
    let by_part: Vec<String> = by_part
        .into_iter()
        .filter(|p| p.1 >= 0.005)
        .map(|(i, m)| format!("{} {m:.2}", PART_NAMES[i]))
        .collect();
    tracing::info!(
        "the submitting thread's preparing by part per frame, ms, largest first (of {total:.1}): {}",
        by_part.join(", ")
    );
    let mut by_kind: Vec<(usize, f64)> = kinds.iter().copied().enumerate().collect();
    by_kind.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
    let steps: f64 = kinds.iter().sum();
    let by_kind: Vec<String> = by_kind
        .into_iter()
        .filter(|k| k.1 >= 0.005 || counts[k.0] >= 1.0)
        .map(|(i, m)| format!("{} {m:.2} in {:.0}", KIND_NAMES[i], counts[i]))
        .collect();
    tracing::info!(
        "  the lists' steps by kind per frame, ms in steps, largest first: {}; {lists:.0} lists, {whole:.2} ms in their steps \
         whole, {:.2} of it between the steps ({:.1} us a list)",
        by_kind.join(", "),
        (whole - steps).max(0.0),
        if lists > 0.0 { (whole - steps).max(0.0) * 1e3 / lists } else { 0.0 },
    );
    front_line(frames);
}

/// Pieces of "refreshes ahead of writes" ([`super::Batch::refresh_front`]),
/// on the lane only, in order.
pub(super) const F_PLAN: usize = 0;
pub(super) const F_JOIN: usize = 1;
pub(super) const F_KNOWN: usize = 2;
pub(super) const F_ASK: usize = 3;
pub(super) const F_WIDE: usize = 4;
const F_PARTS: usize = 5;
const F_NAMES: [&str; F_PARTS] = [
    "the steps gone over (folded per list or piece)",
    "joined into spans, textures due, spans noted",
    "those known to copy nothing told apart",
    "the write watch asked ahead",
    "refreshed on the threads (copies and textures)",
];
static FRONT_NS: [AtomicU64; F_PARTS] = [const { AtomicU64::new(0) }; F_PARTS];

/// Counts of the same: submissions, steps gone over, the most steps of one
/// list (or piece, with `VICTORY_PLAN_CHUNKS`) of a submission (summed over
/// them), spans, those known to copy nothing, those refreshed, textures
/// due, bytes copied, the longest one piece of work on the threads (ns,
/// summed over the submissions), the threads' time summed in the wide part
/// (ns), submissions planned in pieces.
pub(super) const FC_SUBMISSIONS: usize = 0;
pub(super) const FC_STEPS: usize = 1;
pub(super) const FC_LONGEST_LIST: usize = 2;
pub(super) const FC_SPANS: usize = 3;
pub(super) const FC_KNOWN: usize = 4;
pub(super) const FC_REFRESHED: usize = 5;
pub(super) const FC_TEXTURES: usize = 6;
pub(super) const FC_BYTES: usize = 7;
pub(super) const FC_LONGEST_NS: usize = 8;
pub(super) const FC_THREADS_NS: usize = 9;
pub(super) const FC_CHUNKED: usize = 10;
const FC_N: usize = 11;
static FRONT_N: [AtomicU64; FC_N] = [const { AtomicU64::new(0) }; FC_N];

/// Steps of the lists that wrote title memory (a title buffer copy, a copy
/// at its place): how many, of them those after which only what lies over
/// the written bytes was taken as stale (`VICTORY_NARROW_WRITES`), copies
/// kept as refreshed in front and textures kept as checked by them, those
/// dropped; the flushes those steps made: refreshes in them, their ns.
pub(super) const W_WRITES: usize = 0;
pub(super) const W_NARROWED: usize = 1;
pub(super) const W_KEPT_COPIES: usize = 2;
pub(super) const W_DROPPED_COPIES: usize = 3;
pub(super) const W_KEPT_TEXTURES: usize = 4;
pub(super) const W_DROPPED_TEXTURES: usize = 5;
pub(super) const W_FLUSHED: usize = 6;
pub(super) const W_FLUSH_NS: usize = 7;
const W_N: usize = 8;
static WRITES_N: [AtomicU64; W_N] = [const { AtomicU64::new(0) }; W_N];

/// Adds `n` to the count `what` of the title writes' line, on the lane only.
pub(super) fn wrote(what: usize, n: u64) {
    if crate::queue::on_lane() {
        WRITES_N[what].fetch_add(n, Relaxed);
    }
}

/// The pieces of one [`super::Batch::refresh_front`], on the lane only.
pub(super) struct Front {
    last: Option<Instant>,
}

impl Front {
    pub(super) fn begin() -> Front {
        Front {
            last: crate::queue::on_lane().then(Instant::now),
        }
    }

    /// Whether this is counted (the lane's).
    pub(super) fn on(&self) -> bool {
        self.last.is_some()
    }

    /// What came since the last mark was `part`.
    pub(super) fn mark(&mut self, part: usize) {
        if let Some(last) = self.last {
            let now = Instant::now();
            FRONT_NS[part].fetch_add((now - last).as_nanos() as u64, Relaxed);
            self.last = Some(now);
        }
    }

    /// Adds `n` to the count `what`, if this is counted.
    pub(super) fn count(&self, what: usize, n: u64) {
        if self.on() {
            FRONT_N[what].fetch_add(n, Relaxed);
        }
    }
}

fn front_line(frames: f64) {
    let ms: Vec<f64> = FRONT_NS.iter().map(|n| n.swap(0, Relaxed) as f64 / 1e6 / frames).collect();
    let n: Vec<f64> = FRONT_N.iter().map(|n| n.swap(0, Relaxed) as f64 / frames).collect();
    let total: f64 = ms.iter().sum();
    if total > 0.0 || n[FC_SUBMISSIONS] > 0.0 {
        let parts: Vec<String> = (0..F_PARTS).map(|i| format!("{} {:.2}", F_NAMES[i], ms[i])).collect();
        let per = |v: f64| if n[FC_SUBMISSIONS] > 0.0 { v / n[FC_SUBMISSIONS] } else { 0.0 };
        tracing::info!(
            "  refreshes ahead of writes per frame, ms (of {total:.2}, in order): {}; {:.1} submissions ({:.1} of them planned in \
             pieces, VICTORY_PLAN_CHUNKS), {:.0} steps gone over, the most of one list or piece {:.0} on average; {:.0} spans, {:.0} \
             known to copy nothing, {:.0} refreshed ({:.2} MB), {:.0} textures due; on the threads {:.2} ms of work summed, the \
             longest one piece {:.3} ms a submission on average",
            parts.join(", "),
            n[FC_SUBMISSIONS],
            n[FC_CHUNKED],
            n[FC_STEPS],
            per(n[FC_LONGEST_LIST]),
            n[FC_SPANS],
            n[FC_KNOWN],
            n[FC_REFRESHED],
            n[FC_BYTES] / 1e6,
            n[FC_TEXTURES],
            n[FC_THREADS_NS] / 1e6,
            per(n[FC_LONGEST_NS]) / 1e6,
        );
    }
    let w: Vec<f64> = WRITES_N.iter().map(|n| n.swap(0, Relaxed) as f64 / frames).collect();
    if w[W_WRITES] > 0.0 {
        tracing::info!(
            "  title memory written by the lists' steps per frame: {:.1} writes, {:.1} of them narrowed to the bytes written \
             (VICTORY_NARROW_WRITES); copies kept as refreshed in front {:.0}, dropped {:.0}; textures kept as checked {:.0}, \
             dropped {:.0}; their flushes {:.0} refreshes, {:.2} ms",
            w[W_WRITES],
            w[W_NARROWED],
            w[W_KEPT_COPIES],
            w[W_DROPPED_COPIES],
            w[W_KEPT_TEXTURES],
            w[W_DROPPED_TEXTURES],
            w[W_FLUSHED],
            w[W_FLUSH_NS] / 1e6,
        );
    }
    if let Some(ask) = crate::watch::lane_ask_line(frames) {
        tracing::info!("  asking the write watch per frame, the submitting thread: {ask}");
    }
}
