//! What the title asked its memory to be, by the console's protection bits
//! (ported from the 7900xtx-32gb-ddr4 fork, GPL-3.0 as this one).
//!
//! XMem reports every protection the title asks for
//! ([`title_memory_protection`]), and every free ([`title_memory_unprotected`]);
//! the newest protection asked for at an address is its kind:
//!
//! - `PAGE_WRITECOMBINE` (0x400): the console's CPU writes it through
//!   write-combining and does not read it back (reads are uncached and slow;
//!   the GDK tells titles not to). Shaders' writes there need not come back
//!   into title memory ([`no_back`]).
//! - `PAGE_GRAPHICS_COHERENT` (0x20000): the onion bus, where the title's CPU
//!   reads what the GPU wrote. Never counted as write-combined, whatever
//!   else is set: kept exact.
//! - GPU access bits without a GPU write bit (`PAGE_GRAPHICS_READONLY` 0x1000,
//!   `PAGE_GRAPHICS_EXECUTE_READ` 0x8000, ..): the GPU does not write it
//!   ([`read_only_skip`]).
//!
//! Diagnostics (`VICTORY_WC_STATS=1`): how much of what is copied up to the
//! card and back into title memory lies in each kind, with the frame-rate
//! line. Copies are counted by the title address they start at.
//!
//! Off (none of `VICTORY_WC_STATS`, `VICTORY_WC_NO_BACK`,
//! `VICTORY_GPU_READONLY_NO_BACK`), every call returns at once. On, a copy
//! costs a read lock and a map lookup.

#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

/// Kinds of title memory, by what the title asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Kind {
    /// No protection was ever noted there (host memory, memory the runtime
    /// gave the title another way, or memory freed since).
    Unknown = 0,
    /// Cached for the CPU (no write-combining or uncached bit), or coherent.
    Cached = 1,
    /// The console's write-combined bit (0x400), not coherent.
    WriteCombined = 2,
    /// The console's uncached bit (0x200), not coherent.
    Uncached = 3,
}

const KINDS: usize = 4;
const NAMES: [&str; KINDS] = ["unknown", "cached", "write-combined", "uncached"];

/// The console's protection bits for how the CPU reaches memory.
const UNCACHED: u32 = 0x200;
const WRITE_COMBINED: u32 = 0x400;
/// The console's GPU access bits: no access, read-only, read-write,
/// execute, execute-read, execute-read-write.
const GPU_BITS: u32 = 0x800 | 0x1000 | 0x2000 | 0x4000 | 0x8000 | 0x10000;
/// Of those, the ones that let the GPU write.
const GPU_WRITE: u32 = 0x2000 | 0x10000;
/// `PAGE_GRAPHICS_COHERENT`: the CPU reads what the GPU wrote there.
const COHERENT: u32 = 0x20000;

fn switch(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v.trim() == "1")
}

/// Whether title memory is sorted by kind: for the stats, or for
/// [`no_back`] or [`read_only_back`], which need to know it.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_WC_STATS") || no_back() || read_only_back())
}

/// `VICTORY_WC_NO_BACK=1` (off by default): what shaders write into title
/// memory the title asked for as write-combined is not copied back into it.
/// The card's side keeps it, as a PC title keeps what its GPU writes: the
/// console's CPU does not read such memory back (the sibling fork measured
/// all 46 MB a frame of the copy-back going there, and readback stalls of
/// 28 ms falling to 2-4 ms). Such a range is not declared as written at
/// all (no snapshot, no compare, no copy back); it is noted as the card's
/// ([`crate::shadow::Shadow::card_owns`]) so that a refresh of a copy whose
/// writes are not watched does not put the title's old bytes over it.
/// Where the copy is watched, pages the CPU writes are still sent up: its
/// newer bytes win, as they do today.
///
/// Ranges under `VICTORY_WC_NO_BACK_MIN_KB` (64 by default) are copied back
/// as before: the few results the title's CPU does read (the walls'
/// culling, small read-outs) are small. Title memory in place
/// (`VICTORY_PORT_CONSTANTS`) has no copy and nothing to skip; texture
/// read-backs (`VICTORY_TEXTURE_BACK`) are not declared writes and are not
/// touched.
///
/// Validate first with `VICTORY_WC_CENSUS=1` (`crate::census`).
pub(crate) fn no_back() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_WC_NO_BACK"))
}

/// `VICTORY_GPU_READONLY_NO_BACK=1` (off by default): shaders' writes
/// declared into title memory the title asked the GPU only to read
/// (`PAGE_GRAPHICS_READONLY`, `PAGE_GRAPHICS_EXECUTE_READ`) are logged and
/// not declared: no snapshot before, no compare, no copy back. The console's
/// GPU would fault on such a write; a view that names the memory as writable
/// while the shaders only read it costs a snapshot and a compare each
/// submission for nothing.
pub(crate) fn read_only_back() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_GPU_READONLY_NO_BACK"))
}

fn no_back_min() -> usize {
    static MIN: OnceLock<usize> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("VICTORY_WC_NO_BACK_MIN_KB").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(64) << 10
    })
}

/// Declared writes left to the card ([`skip_back`]) and small ones kept,
/// in declared bytes (not bytes shaders changed); then refreshes that left
/// such ranges out because the memory is not watched (what the CPU wrote
/// there does not go up: [`unwatched`]), and their bytes; and bytes left to
/// a copy that is not in the card's memory ([`uncarded`]); then bytes kept
/// as before because the copy is not known to be write-watched, or is not
/// in the card's memory ([`skip_back`]); then declarations into GPU
/// read-only memory left out ([`read_only_skip`]) and their bytes. Taken
/// by [`take`].
static SKIPPED: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

/// Whether copies the card keeps ranges of send up only the dwords the
/// title changed (`VICTORY_WC_KEEP_STORES=1`; off: the parts written
/// since, whole, as for any copy). Whole, a part the CPU wrote in part goes
/// up with title memory's older bytes beside the CPU's, over what shaders
/// wrote there; dword by dword, a value the title writes over the same
/// value is not seen (a counter the CPU sets back to what title memory
/// still holds stays as the shaders left it).
pub(crate) fn keep_stores() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_WC_KEEP_STORES"))
}

/// A refresh left out `bytes` the card keeps, the memory not being watched.
pub(crate) fn unwatched(bytes: u64) {
    SKIPPED[4].fetch_add(1, Ordering::Relaxed);
    SKIPPED[5].fetch_add(bytes, Ordering::Relaxed);
}

/// `bytes` were left to a copy in host memory, where a refresh of a part
/// the CPU wrote goes over what shaders wrote beside it.
pub(crate) fn uncarded(bytes: u64) {
    SKIPPED[6].fetch_add(bytes, Ordering::Relaxed);
}

/// Whether shaders' writes to `[address, address + len)` stay on the card
/// ([`no_back`]): the whole range lies in write-combined title memory and
/// is not small, and its copy is in the card's memory (`carded`) and known
/// to be write-watched (`watched`). Where the memory is not watched a
/// refresh cannot tell what the CPU wrote, and would either put title
/// memory's older bytes over the card's or never send the CPU's up; a copy
/// in host memory holds what shaders wrote itself, and a refresh of a part
/// the CPU wrote goes over it. Those are copied back as before.
pub(crate) fn skip_back(address: usize, len: usize, carded: bool, watched: bool) -> bool {
    if !no_back() || len == 0 {
        return false;
    }
    let back = decide(&ranges().read().unwrap_or_else(|e| e.into_inner()), address, len, no_back_min(), carded, watched);
    match back {
        Back::NotWriteCombined => {}
        Back::Small => {
            SKIPPED[2].fetch_add(1, Ordering::Relaxed);
            SKIPPED[3].fetch_add(len as u64, Ordering::Relaxed);
        }
        Back::Unwatched => {
            SKIPPED[7].fetch_add(len as u64, Ordering::Relaxed);
        }
        Back::Uncarded => {
            SKIPPED[8].fetch_add(len as u64, Ordering::Relaxed);
        }
        Back::CardKeeps => {
            SKIPPED[0].fetch_add(1, Ordering::Relaxed);
            SKIPPED[1].fetch_add(len as u64, Ordering::Relaxed);
        }
    }
    back == Back::CardKeeps
}

/// What [`skip_back`] makes of a declared write.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Back {
    /// Not all of it in write-combined memory: copied back.
    NotWriteCombined,
    /// Under the least size: copied back.
    Small,
    /// The copy is in the card's memory but not known to be watched:
    /// copied back.
    Unwatched,
    /// The copy is not in the card's memory: copied back.
    Uncarded,
    /// Left on the card.
    CardKeeps,
}

fn decide(map: &Map, address: usize, len: usize, min: usize, carded: bool, watched: bool) -> Back {
    if !all_kind(map, address, address.saturating_add(len), Kind::WriteCombined) {
        Back::NotWriteCombined
    } else if len < min {
        Back::Small
    } else if !carded {
        Back::Uncarded
    } else if !watched {
        Back::Unwatched
    } else {
        Back::CardKeeps
    }
}

/// Whether a declared write of `[address, address + len)` is left out
/// ([`read_only_back`]): all of it lies in memory the GPU only reads.
/// Said for the 1st, 2nd, 4th.. such declaration.
pub(crate) fn read_only_skip(address: usize, len: usize) -> bool {
    if !read_only_back() || len == 0 {
        return false;
    }
    let map = ranges().read().unwrap_or_else(|e| e.into_inner());
    if !all_of(&map, address, address.saturating_add(len), gpu_read_only) {
        return false;
    }
    let protect = map.range(..=address).next_back().map_or(0, |(_, &(_, p))| p);
    drop(map);
    let n = SKIPPED[9].fetch_add(1, Ordering::Relaxed) + 1;
    SKIPPED[10].fetch_add(len as u64, Ordering::Relaxed);
    static ALL: AtomicU64 = AtomicU64::new(0);
    let all = ALL.fetch_add(1, Ordering::Relaxed) + 1;
    if all.is_power_of_two() {
        tracing::info!(
            "a shader write declared into memory the GPU only reads (protection {protect:#x}) left out \
             (VICTORY_GPU_READONLY_NO_BACK): {address:#x}+{len:#x}, {all} so far ({n} since the last line)"
        );
    }
    true
}

/// A set of disjoint `[start, end)` ranges, joined where they touch.
#[derive(Default)]
pub(crate) struct Ranges(BTreeMap<usize, usize>);

impl Ranges {
    pub(crate) fn add(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let (mut from, mut to) = (from, to);
        // One that starts before and reaches `from` is joined.
        if let Some((&s, &e)) = self.0.range(..=from).next_back()
            && e >= from
        {
            if e >= to {
                return;
            }
            from = s;
        }
        let inside: Vec<usize> = self.0.range(from..=to).map(|(&s, _)| s).collect();
        for s in inside {
            if let Some(e) = self.0.remove(&s) {
                to = to.max(e);
            }
        }
        self.0.insert(from, to);
    }

    /// The ranges that overlap `[from, to)`.
    pub(crate) fn overlapping(&self, from: usize, to: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        let first = self.0.range(..from).next_back().filter(|(_, e)| **e > from).map(|(&s, &e)| (s, e));
        first.into_iter().chain(self.0.range(from..to).map(|(&s, &e)| (s, e)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Takes `[from, to)` out, cutting the ranges it overlaps.
    pub(crate) fn remove(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let cut: Vec<(usize, usize)> = self.overlapping(from, to).collect();
        for (s, e) in cut {
            self.0.remove(&s);
            if s < from {
                self.0.insert(s, from);
            }
            if e > to {
                self.0.insert(to, e);
            }
        }
    }

    /// Whether all of `[from, to)` is in the set.
    pub(crate) fn covers(&self, from: usize, to: usize) -> bool {
        from >= to || self.0.range(..=from).next_back().is_some_and(|(_, &e)| e >= to)
    }

    pub(crate) fn contains(&self, at: usize) -> bool {
        self.0.range(..=at).next_back().is_some_and(|(_, &e)| e > at)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.0.iter().map(|(&s, &e)| (s, e))
    }
}

/// Start of a range -> (end, the protection asked for); ranges never
/// overlap.
type Map = BTreeMap<usize, (usize, u32)>;

fn ranges() -> &'static RwLock<Map> {
    static RANGES: OnceLock<RwLock<Map>> = OnceLock::new();
    RANGES.get_or_init(|| RwLock::new(BTreeMap::new()))
}

fn kind_of_protection(protect: u32) -> Kind {
    if protect & COHERENT != 0 {
        Kind::Cached
    } else if protect & WRITE_COMBINED != 0 {
        Kind::WriteCombined
    } else if protect & UNCACHED != 0 {
        Kind::Uncached
    } else {
        Kind::Cached
    }
}

/// Whether the GPU only reads memory of `protect`: GPU access bits are set
/// and none of them lets it write.
fn gpu_read_only(protect: u32) -> bool {
    protect & GPU_BITS != 0 && protect & GPU_WRITE == 0
}

/// The title asked for `[at, at + len)` with the console's `protect`
/// (reserved, committed, allocated, or a piece of a placeholder): the
/// newest word on that range.
pub fn title_memory_protection(at: usize, len: usize, protect: u32) {
    if !on() || at == 0 || len == 0 {
        return;
    }
    insert(&mut ranges().write().unwrap_or_else(|e| e.into_inner()), at, at.saturating_add(len), protect);
}

/// The title freed `[at, at + len)` (`len` 0: the allocation at `at`,
/// whole): nothing is known of it any more. With `len` 0 the ranges noted
/// from `at` on that follow each other without a gap go, which may take a
/// neighbouring allocation's too: it then counts as unknown, which is
/// copied back as before.
pub fn title_memory_unprotected(at: usize, len: usize) {
    if !on() || at == 0 {
        return;
    }
    let mut map = ranges().write().unwrap_or_else(|e| e.into_inner());
    let to = if len != 0 { at.saturating_add(len) } else { run_end(&map, at) };
    remove(&mut map, at, to);
}

/// The end of the ranges from `at` on that follow each other without a gap
/// (`at` if none starts there).
fn run_end(map: &Map, at: usize) -> usize {
    let mut end = at;
    while let Some(&(e, _)) = map.get(&end) {
        end = e;
    }
    end
}

/// Takes `[from, to)` out, cutting what it overlaps.
fn remove(map: &mut Map, from: usize, to: usize) {
    if from >= to {
        return;
    }
    // A range that starts before `from` and reaches into it keeps its head
    // (and its tail past `to`, if it reaches past).
    if let Some((&start, &(end, p))) = map.range(..from).next_back()
        && end > from
    {
        map.insert(start, (from, p));
        if end > to {
            map.insert(to, (end, p));
        }
    }
    // Ranges that start inside go; the last may keep its tail.
    let inside: Vec<usize> = map.range(from..to).map(|(&s, _)| s).collect();
    for start in inside {
        if let Some((end, p)) = map.remove(&start)
            && end > to
        {
            map.insert(to, (end, p));
        }
    }
}

/// Puts `[from, to)` as `protect`, cutting what it overlaps.
fn insert(map: &mut Map, from: usize, to: usize, protect: u32) {
    remove(map, from, to);
    map.insert(from, (to, protect));
}

/// Whether every byte of `[from, to)` is noted, with a protection `ok`
/// takes.
fn all_of(map: &Map, from: usize, to: usize, ok: impl Fn(u32) -> bool) -> bool {
    if from >= to {
        return false;
    }
    let mut at = from;
    let Some((_, &(end, p))) = map.range(..=at).next_back() else {
        return false;
    };
    if end <= at || !ok(p) {
        return false;
    }
    at = end;
    // The rest: ranges that follow without a gap.
    while at < to {
        match map.get(&at) {
            Some(&(end, p)) if ok(p) => at = end,
            _ => return false,
        }
    }
    true
}

/// [`all_of`] by kind.
fn all_kind(map: &Map, from: usize, to: usize, kind: Kind) -> bool {
    all_of(map, from, to, |p| kind_of_protection(p) == kind)
}

pub(crate) fn kind(address: usize) -> Kind {
    let map = ranges().read().unwrap_or_else(|e| e.into_inner());
    match map.range(..=address).next_back() {
        Some((_, &(end, p))) if address < end => kind_of_protection(p),
        _ => Kind::Unknown,
    }
}

/// Bytes copied up to the card (refreshes, copies, fills), by kind, and
/// what of them were counted.
static UP: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
/// Bytes put back into title memory from what shaders wrote, by kind.
static BACK: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];

/// `bytes` of title memory at `address` were copied up.
pub(crate) fn up(address: usize, bytes: u64) {
    if on() && bytes != 0 {
        UP[kind(address) as usize].fetch_add(bytes, Ordering::Relaxed);
    }
}

/// `bytes` were put back into title memory at `address`.
pub(crate) fn back(address: usize, bytes: u64) {
    if on() && bytes != 0 {
        BACK[kind(address) as usize].fetch_add(bytes, Ordering::Relaxed);
    }
}

/// MB per frame, by kind, copied up and copied back; the skip counters per
/// frame.
pub(crate) type Sample = Option<([f64; KINDS], [f64; KINDS], [f64; 11])>;

/// Takes the counters as the frame-rate line takes its own (every second,
/// over the same frames), so that the line printed beside it matches it.
pub(crate) fn take(frames: f64) -> Sample {
    if !on() {
        return None;
    }
    let take = |a: &[AtomicU64; KINDS]| -> [f64; KINDS] {
        std::array::from_fn(|i| a[i].swap(0, Ordering::Relaxed) as f64 / 1e6 / frames.max(1.0))
    };
    let per_frame = |v: u64| v as f64 / frames.max(1.0);
    let skipped = std::array::from_fn(|i| per_frame(SKIPPED[i].swap(0, Ordering::Relaxed)));
    Some((take(&UP), take(&BACK), skipped))
}

/// With the frame-rate line: what [`take`] took, and the title memory
/// noted of each kind.
pub(crate) fn log(sample: Sample) {
    let Some((up, back, skipped)) = sample else {
        return;
    };
    let mut noted = [0u64; KINDS];
    let mut read_only = 0u64;
    for (start, (end, p)) in ranges().read().unwrap_or_else(|e| e.into_inner()).iter() {
        noted[kind_of_protection(*p) as usize] += (end - start) as u64;
        if gpu_read_only(*p) {
            read_only += (end - start) as u64;
        }
    }
    let part = |v: &[f64; KINDS]| {
        (0..KINDS).map(|i| format!("{} {:.1}", NAMES[i], v[i])).collect::<Vec<_>>().join(", ")
    };
    tracing::info!(
        "title memory by what the title asked for (VICTORY_WC_STATS), MB per frame: copied up {}; copied back {}; \
         noted so far: {}, GPU read-only {} MB",
        part(&up),
        part(&back),
        (0..KINDS).skip(1).map(|i| format!("{} {} MB", NAMES[i], noted[i] >> 20)).collect::<Vec<_>>().join(", "),
        read_only >> 20
    );
    let [n, bytes, small, small_bytes, unwatched, unwatched_bytes, uncarded, kept_unwatched, kept_uncarded, ro, ro_bytes] =
        skipped;
    if no_back() {
        tracing::info!(
            "shaders' writes into write-combined title memory left on the card (VICTORY_WC_NO_BACK, under {} KiB kept), \
             per frame: {n:.0} declarations, {:.0} MB declared (a range counted each time it is declared); \
             small ones kept and copied back as before: {small:.0}, {:.1} MB declared; \
             refreshes that left them out, the memory not watched: {unwatched:.1}, {:.2} MB; \
             left to copies not in the card's memory: {:.2} MB; \
             kept as before, the copy not known to be watched: {:.1} MB, not in the card's memory: {:.1} MB declared",
            no_back_min() >> 10,
            bytes / 1e6,
            small_bytes / 1e6,
            unwatched_bytes / 1e6,
            uncarded / 1e6,
            kept_unwatched / 1e6,
            kept_uncarded / 1e6
        );
    }
    if read_only_back() {
        tracing::info!(
            "shader writes declared into GPU read-only title memory left out (VICTORY_GPU_READONLY_NO_BACK), per frame: \
             {ro:.1} declarations, {:.2} MB",
            ro_bytes / 1e6
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(map: &Map) -> Vec<(usize, usize, u32)> {
        map.iter().map(|(&s, &(e, p))| (s, e, p)).collect()
    }

    #[test]
    fn newest_protection_wins_and_cuts_older_ranges() {
        let mut map = BTreeMap::new();
        insert(&mut map, 0x1000, 0x9000, 0x22004);
        insert(&mut map, 0x3000, 0x5000, 0x2404);
        assert_eq!(listed(&map), [(0x1000, 0x3000, 0x22004), (0x3000, 0x5000, 0x2404), (0x5000, 0x9000, 0x22004)]);
        insert(&mut map, 0x2000, 0x6000, 0x2204);
        assert_eq!(listed(&map), [(0x1000, 0x2000, 0x22004), (0x2000, 0x6000, 0x2204), (0x6000, 0x9000, 0x22004)]);
    }

    #[test]
    fn frees_forget_ranges_and_whole_allocations() {
        let mut map = BTreeMap::new();
        insert(&mut map, 0x1000, 0x9000, 0x2404);
        insert(&mut map, 0x3000, 0x5000, 0x22004);
        insert(&mut map, 0xa000, 0xb000, 0x2404);
        remove(&mut map, 0x2000, 0x4000);
        assert_eq!(listed(&map), [(0x1000, 0x2000, 0x2404), (0x4000, 0x5000, 0x22004), (0x5000, 0x9000, 0x2404), (0xa000, 0xb000, 0x2404)]);
        // A release (length 0) at 0x4000 takes the run that follows without
        // a gap, not the range past it.
        assert_eq!(run_end(&map, 0x4000), 0x9000);
        assert_eq!(run_end(&map, 0x4800), 0x4800);
        let end = run_end(&map, 0x4000);
        remove(&mut map, 0x4000, end);
        assert_eq!(listed(&map), [(0x1000, 0x2000, 0x2404), (0xa000, 0xb000, 0x2404)]);
    }

    #[test]
    fn a_range_is_of_a_kind_only_where_all_of_it_is() {
        let mut map = BTreeMap::new();
        insert(&mut map, 0x1000, 0x3000, 0x2404);
        insert(&mut map, 0x3000, 0x5000, 0x8404);
        insert(&mut map, 0x6000, 0x7000, 0x2404);
        // Across two write-combined ranges that touch.
        assert!(all_kind(&map, 0x1800, 0x4800, Kind::WriteCombined));
        // Past the end, across a gap, from before the first.
        assert!(!all_kind(&map, 0x1800, 0x5001, Kind::WriteCombined));
        assert!(!all_kind(&map, 0x4000, 0x6800, Kind::WriteCombined));
        assert!(!all_kind(&map, 0x800, 0x1800, Kind::WriteCombined));
        // A cached range in the middle.
        insert(&mut map, 0x2000, 0x2100, 0x22004);
        assert!(!all_kind(&map, 0x1800, 0x4800, Kind::WriteCombined));
        assert!(!all_kind(&map, 0x1800, 0x1800, Kind::WriteCombined));
    }

    #[test]
    fn only_big_write_combined_writes_to_watched_card_copies_stay_on_the_card() {
        let mut map = BTreeMap::new();
        // The title's 32-bit graphics heaps: write-combined, GPU-writable
        // and not; the main heap, coherent.
        insert(&mut map, 0x10_0000, 0x50_0000, 0x2404);
        insert(&mut map, 0x50_0000, 0x60_0000, 0x22004);
        insert(&mut map, 0x60_0000, 0x70_0000, 0x2004);
        let min = 64 << 10;
        assert_eq!(decide(&map, 0x10_0000, 0x10_0000, min, true, true), Back::CardKeeps);
        assert_eq!(decide(&map, 0x10_0000, 0x1000, min, true, true), Back::Small);
        assert_eq!(decide(&map, 0x10_0000, 0x10_0000, min, false, true), Back::Uncarded);
        assert_eq!(decide(&map, 0x10_0000, 0x10_0000, min, true, false), Back::Unwatched);
        // Coherent (the CPU reads it back), cached, unknown, and a range
        // that runs from write-combined into coherent memory: copied back.
        for (at, len) in [(0x50_0000, 0x10_0000), (0x60_0000, 0x10_0000), (0x80_0000, 0x10_0000), (0x48_0000, 0x10_0000)] {
            assert_eq!(decide(&map, at, len, min, true, true), Back::NotWriteCombined, "{at:#x}+{len:#x}");
        }
        // A free makes it unknown again.
        remove(&mut map, 0x10_0000, 0x20_0000);
        assert_eq!(decide(&map, 0x10_0000, 0x10_0000, min, true, true), Back::NotWriteCombined);
    }

    #[test]
    fn ranges_remove_cuts_and_cover() {
        let mut r = Ranges::default();
        r.add(0, 100);
        r.add(200, 300);
        r.remove(50, 250);
        assert_eq!(r.iter().collect::<Vec<_>>(), vec![(0, 50), (250, 300)]);
        assert!(r.covers(10, 50) && !r.covers(10, 51) && r.covers(260, 300));
        assert!(r.contains(0) && !r.contains(50) && r.contains(299) && !r.contains(300));
        r.remove(0, 1000);
        assert!(r.is_empty());
    }

    #[test]
    fn ranges_join_and_answer_overlaps() {
        let mut r = Ranges::default();
        r.add(10, 20);
        r.add(30, 40);
        r.add(20, 25);
        r.add(12, 15);
        assert_eq!(r.0.iter().map(|(&s, &e)| (s, e)).collect::<Vec<_>>(), [(10, 25), (30, 40)]);
        assert_eq!(r.overlapping(0, 11).collect::<Vec<_>>(), [(10, 25)]);
        assert_eq!(r.overlapping(25, 30).collect::<Vec<_>>(), Vec::<(usize, usize)>::new());
        assert_eq!(r.overlapping(24, 31).collect::<Vec<_>>(), [(10, 25), (30, 40)]);
        r.add(5, 50);
        assert_eq!(r.0.iter().map(|(&s, &e)| (s, e)).collect::<Vec<_>>(), [(5, 50)]);
    }

    #[test]
    fn protection_bits_pick_the_kind() {
        // This title's 32-bit graphics heaps.
        for p in [0x1404, 0x8404, 0x2404] {
            assert_eq!(kind_of_protection(p), Kind::WriteCombined, "{p:#x}");
        }
        assert_eq!(kind_of_protection(0x2004), Kind::Cached);
        assert_eq!(kind_of_protection(0x1004), Kind::Cached);
        assert_eq!(kind_of_protection(0x2204), Kind::Uncached);
        // The main heap, coherent: kept exact.
        assert_eq!(kind_of_protection(0x22004), Kind::Cached);
        // Coherent wins over write-combined.
        assert_eq!(kind_of_protection(0x22404), Kind::Cached);
    }

    #[test]
    fn gpu_read_only_needs_gpu_bits_without_a_write_bit() {
        for p in [0x1004, 0x1404, 0x8404, 0x9004] {
            assert!(gpu_read_only(p), "{p:#x}");
        }
        for p in [0x2404, 0x2004, 0x22004, 0x3004, 0x18004, 0x04, 0x404] {
            assert!(!gpu_read_only(p), "{p:#x}");
        }
    }
}
