//! What shaders wrote to copies in the card's memory, landed in title
//! memory only when the CPU touches it (`VICTORY_LAZY_LAND`, off by
//! default).
//!
//! Every submission's shader writes are fetched from the card and merged
//! into title memory as soon as the card is done (`crate::host::relay`,
//! `crate::land`), 16 MB a frame and more, though the title's CPU reads
//! little of it. Here a piece the relay would fetch ([`note_piece`]) is
//! left on the card instead: the card's copy is the newest ("card-owned",
//! a [`Claim`]), and the title pages under it are made `PAGE_NOACCESS`
//! ([`after_landing`], before the title is told the card is done). The
//! first touch of one by any thread faults into [`on_fault`], which lands
//! a window around it ([`window`], 512 KiB by default, clamped to what is
//! claimed) from the card at once, gives the pages their protection back
//! and lets the access go on. The idea is shadPS4's "precise" read-back
//! mode (GPU-modified pages made no-access, a CPU fault downloads a
//! window around it; `src/video_core/page_manager.cpp`, GPL-2.0-or-later)
//! and the read traps with deferred write-back of AnyPS5 (ideas only, no
//! code). `VICTORY_WC_NO_BACK` (`crate::wc`) is the special case for
//! write-combined memory, which is never declared at all and keeps no trap.
//!
//! Which pieces ([`claim`]): of copies in the card's memory whose title
//! memory the kernel write-watches (private memory: one address per page,
//! never a view of physical pages, never guarded read-only by
//! `crate::watch`), not in place (`crate::inplace`), whole 4 KiB pages of
//! a declared range of `VICTORY_LAZY_LAND_MIN_KB` (64) or more, up to
//! `VICTORY_LAZY_LAND_MAX_MB` (128) claimed in all, and not in blocks the
//! CPU touched lately ([`Limiter`]: eager for `VICTORY_LAZY_LAND_EAGER_S`,
//! 5 s, doubled at each touch again up to 64 times, so that memory the
//! title reads every frame does not fault every frame).
//!
//! Where it is landed beside faults, so that no write is lost either way:
//!
//! - before the kernel reads or writes title memory for the title (a file
//!   write or read, DirectStorage, our copies through the kernel:
//!   [`kernel_begin`], [`kernel_reading`]): the kernel fails on a page it
//!   cannot touch instead of faulting;
//! - before the relay merges an eager piece over claimed pages, and before a
//!   submission declares shader writes over them ([`land_under`]): their
//!   landing holds locks a fault under them would need;
//! - before the title changes the pages' protection ([`title_memory_reprotecting`]);
//! - claims older than `VICTORY_LAZY_LAND_KEEP_S` (10) or over the bound
//!   go when the relay lands ([`after_landing`], `VICTORY_LAZY_LAND_DRAIN_MB`
//!   a time).
//!
//! The title freeing the memory drops its claims unlanded ([`freed`]).
//!
//! `VICTORY_LAZY_LAND=dry` changes nothing: what would be claimed is noted
//! and its pages get `PAGE_GUARD` after each landing (as `crate::census`
//! does for write-combined memory), and every touch is counted as the fault
//! it would be, with the window it would land and the limiter's answer.
//! The relay's own landing of the pages takes the guard (a touch of the
//! layer's tagged paths, [`crate::census::tag`]): they are guarded again
//! after it.
//!
//! shortcut: a thread that reads a page while another lands its window, in
//! the moment between the protection coming off and the bytes being in,
//! reads the older bytes (shadPS4's order too). A title's two threads
//! reading GPU results at once right after the card is done would have to
//! meet there.

#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The kernel's page: the unit of protection.
const PAGE: usize = 4096;
/// The unit of the limiter (and of the title's GPU pages).
const BLOCK: usize = 64 << 10;

/// What `VICTORY_LAZY_LAND` asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off = 0,
    /// Counted, nothing changed.
    Dry = 1,
    On = 2,
}

static MODE: AtomicU8 = AtomicU8::new(u8::MAX);

/// The mode, read once (`VICTORY_LAZY_LAND`: `1`, `dry`, or off).
pub(crate) fn mode() -> Mode {
    if MODE.load(Relaxed) == u8::MAX {
        let asked = asked();
        let _ = MODE.compare_exchange(u8::MAX, asked as u8, Relaxed, Relaxed);
    }
    mode_now()
}

/// The mode without reading it first (for the fault handler: off until read).
fn mode_now() -> Mode {
    match MODE.load(Relaxed) {
        1 => Mode::Dry,
        2 => Mode::On,
        _ => Mode::Off,
    }
}

fn asked() -> Mode {
    let want = match std::env::var("VICTORY_LAZY_LAND").as_deref().map(str::trim) {
        Ok("1" | "on") => Mode::On,
        Ok("dry" | "census") => Mode::Dry,
        _ => return Mode::Off,
    };
    let missing = if !crate::safecopy::on() {
        Some("our own copies (not VICTORY_SAFE_COPY=0)")
    } else if !crate::land::on() {
        Some("the landing threads (not VICTORY_LAND=0)")
    } else if !crate::host::relay() {
        Some("the relay (VICTORY_RELAY=1 or 2)")
    } else {
        None
    };
    if let Some(missing) = missing {
        tracing::warn!("VICTORY_LAZY_LAND needs {missing}: off");
        return Mode::Off;
    }
    start(want);
    let c = config();
    tracing::warn!(
        "VICTORY_LAZY_LAND={}: shaders' writes to copies in the card's memory {} (ranges of {} KiB or more, windows of {} KiB, \
         eager {} s after a touch, at most {} MB, kept {} s)",
        if want == Mode::On { "1" } else { "dry" },
        if want == Mode::On {
            "are landed in title memory when the CPU first touches them"
        } else {
            "are counted as if landed when the CPU touches them; nothing changes (slower: guards)"
        },
        c.min >> 10,
        c.window >> 10,
        c.eager.as_secs_f64(),
        c.max >> 20,
        c.keep.as_secs_f64()
    );
    want
}

/// What the mode needs before the first claim: the page bits, the handler
/// (first in the process, after the write guards' and the census's), and
/// the thread that lands for faulting threads.
fn start(mode: Mode) {
    let _ = bits();
    install();
    if mode == Mode::On {
        let _ = lander();
    }
}

/// For tests: the mode, whatever the environment says.
#[cfg(test)]
pub(crate) fn set_mode(mode: Mode) {
    start(mode);
    MODE.store(mode as u8, Relaxed);
}

/// The switches beside `VICTORY_LAZY_LAND`.
struct Config {
    /// Declared ranges under this stay eager.
    min: usize,
    /// What a fault lands around it: a power of two.
    window: usize,
    /// How long blocks a fault landed stay eager, the first time.
    eager: Duration,
    /// Claimed bytes at most.
    max: usize,
    /// Claims older than this are landed when the relay lands (zero: never).
    keep: Duration,
    /// Bytes landed so at a time.
    drain: usize,
}

fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let of = |name: &str, default: u64| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default);
        Config {
            min: (of("VICTORY_LAZY_LAND_MIN_KB", 64) as usize) << 10,
            window: ((of("VICTORY_LAZY_LAND_WINDOW_KB", 512) as usize) << 10).max(PAGE).next_power_of_two(),
            eager: Duration::from_secs_f64(of("VICTORY_LAZY_LAND_EAGER_S", 5) as f64),
            max: (of("VICTORY_LAZY_LAND_MAX_MB", 128) as usize) << 20,
            keep: Duration::from_secs(of("VICTORY_LAZY_LAND_KEEP_S", 10)),
            drain: ((of("VICTORY_LAZY_LAND_DRAIN_MB", 8) as usize) << 20).max(PAGE),
        }
    })
}

/// `at` up to a page's end (the last page's start past the address space's).
fn up(at: usize) -> usize {
    at.checked_next_multiple_of(PAGE).unwrap_or(usize::MAX & !(PAGE - 1))
}

/// The window a fault at `at` lands: aligned, `size` bytes.
fn window(at: usize, size: usize) -> (usize, usize) {
    let from = at & !(size - 1);
    (from, from.saturating_add(size))
}

// ---------------------------------------------------------------------------
// One bit per 4 KiB page of the address space: the page is claimed (or, dry,
// guarded by us). Read without a lock by the fault handler.

/// Pages per chunk of the bits (4 GiB of addresses).
const CHUNK_PAGES: usize = 1 << 20;
/// Chunks: 47 bits of user addresses.
const CHUNKS: usize = 1 << 15;

struct Bits(Box<[AtomicPtr<AtomicU64>]>);

fn bits() -> &'static Bits {
    static BITS: OnceLock<Bits> = OnceLock::new();
    BITS.get_or_init(|| Bits((0..CHUNKS).map(|_| AtomicPtr::new(std::ptr::null_mut())).collect()))
}

impl Bits {
    fn chunk(&self, page: usize, make: bool) -> Option<&[AtomicU64]> {
        let slot = self.0.get(page / CHUNK_PAGES)?;
        let mut at = slot.load(std::sync::atomic::Ordering::Acquire);
        if at.is_null() {
            if !make {
                return None;
            }
            let fresh: Box<[AtomicU64]> = (0..CHUNK_PAGES / 64).map(|_| AtomicU64::new(0)).collect();
            let fresh = Box::into_raw(fresh) as *mut AtomicU64;
            match slot.compare_exchange(std::ptr::null_mut(), fresh, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire) {
                Ok(_) => at = fresh,
                Err(now) => {
                    // SAFETY: ours, never shared.
                    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(fresh, CHUNK_PAGES / 64)) });
                    at = now;
                }
            }
        }
        // SAFETY: chunks are never freed and hold `CHUNK_PAGES / 64` words.
        Some(unsafe { std::slice::from_raw_parts(at, CHUNK_PAGES / 64) })
    }

    fn get(&self, page: usize) -> bool {
        let i = page % CHUNK_PAGES;
        self.chunk(page, false).is_some_and(|c| c[i / 64].load(Relaxed) & (1 << (i % 64)) != 0)
    }

    fn set(&self, page: usize, on: bool) {
        let i = page % CHUNK_PAGES;
        if let Some(c) = self.chunk(page, on) {
            if on {
                c[i / 64].fetch_or(1 << (i % 64), Relaxed);
            } else {
                c[i / 64].fetch_and(!(1 << (i % 64)), Relaxed);
            }
        }
    }

    fn set_range(&self, from: usize, to: usize, on: bool) {
        // (A range may be the title's, saturated: chunks never made are
        // passed over when clearing.)
        let (mut page, end) = (from / PAGE, to.div_ceil(PAGE).min(CHUNKS * CHUNK_PAGES));
        while page < end {
            if !on && self.chunk(page, false).is_none() {
                page = (page / CHUNK_PAGES + 1) * CHUNK_PAGES;
                continue;
            }
            self.set(page, on);
            page += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// The limiter: blocks a fault landed stay eager for a while.

/// 64 KiB blocks the CPU touched: until when they stay eager, and how often
/// they were touched (each time doubles the time, up to 64 times).
#[derive(Default)]
struct Limiter(HashMap<usize, (Instant, u32)>);

impl Limiter {
    /// The CPU touched `[from, to)`: its blocks are eager from `now` on.
    /// Returns the blocks made eager that were not.
    fn strike(&mut self, from: usize, to: usize, now: Instant, base: Duration) -> u64 {
        let mut made = 0;
        for block in from / BLOCK..to.div_ceil(BLOCK) {
            let e = self.0.entry(block).or_insert((now, 0));
            if e.0 <= now {
                made += 1;
            }
            e.1 = (e.1 + 1).min(7);
            e.0 = e.0.max(now + base * (1 << (e.1 - 1)));
        }
        made
    }

    /// Whether a block of `[from, to)` is eager at `now`.
    fn eager(&self, from: usize, to: usize, now: Instant) -> bool {
        !self.0.is_empty() && (from / BLOCK..to.div_ceil(BLOCK)).any(|b| self.0.get(&b).is_some_and(|e| e.0 > now))
    }

    /// Forgets blocks whose time ended long ago (their count starts again).
    fn tidy(&mut self, now: Instant, base: Duration) {
        let long = base * 64;
        self.0.retain(|_, e| e.0 + long > now);
    }
}

// ---------------------------------------------------------------------------
// Claims.

/// What holds the card's bytes of claimed title memory.
pub(crate) trait Owner: Send + Sync {
    /// Puts what the card holds of title memory `[from, to)` (whole pages,
    /// claimed by this owner) into title memory, where it differs from what
    /// the title was last given. The pages become accessible when `open`
    /// is called: once the bytes are at hand, right before they are put.
    /// Bytes put.
    fn land(&self, from: usize, to: usize, behind: u64, open: &dyn Fn()) -> u64;
    /// A number no other owner has.
    fn id(&self) -> u64;
}

struct Claim {
    to: usize,
    owner: Arc<dyn Owner>,
    /// The send to the card the shaders' writes ran behind (for the merge).
    behind: u64,
    /// Armed: the protection to give back.
    armed: Option<u32>,
    since: Instant,
}

/// Why a piece was not claimed (counted).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Why {
    Unaligned = 0,
    Small = 1,
    Eager = 2,
    Budget = 3,
    InPlace = 4,
    Kernel = 5,
    Other = 6,
}

#[derive(Default)]
struct Book {
    claims: BTreeMap<usize, Claim>,
    owned: usize,
    /// Starts of claims not armed yet.
    fresh: Vec<usize>,
    /// Being landed: their bits stay until it is done.
    landing: Vec<(usize, usize)>,
    limiter: Limiter,
    /// Title memory a heap was opened on (`crate::inplace`): never claimed.
    in_place: crate::wc::Ranges,
    /// What the kernel reads or writes for the title now.
    kernel: Vec<(usize, usize)>,
    /// Dry: what would be claimed, guarded or to be guarded.
    dry: crate::wc::Ranges,
    dry_fresh: Vec<(usize, usize)>,
    /// Dry: pages whose guard a tagged touch of ours took.
    rearm: Vec<usize>,
    /// Last tidy and drain.
    tidied: Option<Instant>,
}

fn book_and_signal() -> &'static (Mutex<Book>, Condvar) {
    static BOOK: OnceLock<(Mutex<Book>, Condvar)> = OnceLock::new();
    BOOK.get_or_init(Default::default)
}

fn book() -> MutexGuard<'static, Book> {
    book_and_signal().0.lock().unwrap_or_else(|e| e.into_inner())
}

/// Claimed bytes now (read without the lock: zero, nothing to land).
static OWNED: AtomicU64 = AtomicU64::new(0);

fn overlaps(list: &[(usize, usize)], from: usize, to: usize) -> bool {
    list.iter().any(|&(a, b)| a < to && from < b)
}

impl Book {
    /// The claims that overlap `[from, to)`, by start.
    fn overlapping(&self, from: usize, to: usize) -> Vec<usize> {
        let first = self.claims.range(..from).next_back().filter(|(_, c)| c.to > from).map(|(&s, _)| s);
        first.into_iter().chain(self.claims.range(from..to).map(|(&s, _)| s)).collect()
    }

    /// Claims `[from, to)` of a declared range of `declared` bytes for
    /// `owner`, if it may be.
    fn claim(&mut self, owner: &Arc<dyn Owner>, (from, to): (usize, usize), declared: usize, behind: u64, now: Instant) -> Result<usize, Why> {
        let c = config();
        if from >= to || from % PAGE != 0 || to % PAGE != 0 {
            return Err(Why::Unaligned);
        }
        if declared < c.min {
            return Err(Why::Small);
        }
        if self.limiter.eager(from, to, now) {
            return Err(Why::Eager);
        }
        if self.in_place.overlapping(from, to).next().is_some() {
            return Err(Why::InPlace);
        }
        if overlaps(&self.kernel, from, to) || overlaps(&self.landing, from, to) {
            return Err(Why::Kernel);
        }
        // Parts claimed already: by this owner they stay claimed, newer;
        // by another, this piece stays eager (and theirs is landed before it
        // is merged, `land_under`).
        let mut gaps = vec![(from, to)];
        for start in self.overlapping(from, to) {
            let claim = self.claims.get_mut(&start).expect("listed");
            if claim.owner.id() != owner.id() {
                return Err(Why::Other);
            }
            claim.behind = claim.behind.max(behind);
            let (a, b) = (start, claim.to);
            gaps = gaps
                .into_iter()
                .flat_map(|(x, y)| [(x, y.min(a)), (x.max(b), y)])
                .filter(|&(x, y)| x < y)
                .collect();
        }
        let bytes: usize = gaps.iter().map(|g| g.1 - g.0).sum();
        if self.owned + bytes > c.max {
            return Err(Why::Budget);
        }
        for (x, y) in gaps {
            self.claims.insert(x, Claim { to: y, owner: owner.clone(), behind, armed: None, since: now });
            self.fresh.push(x);
        }
        self.owned += bytes;
        OWNED.store(self.owned as u64, Relaxed);
        Ok(bytes)
    }

    /// Takes the claims of `[from, to)` out (cut at its ends), noted as
    /// being landed: their bits stay until [`Book::landed`].
    fn take(&mut self, from: usize, to: usize) -> Vec<(usize, Claim)> {
        let mut taken = Vec::new();
        for start in self.overlapping(from, to) {
            let claim = self.claims.remove(&start).expect("listed");
            let (a, b) = (start.max(from), claim.to.min(to));
            // (What is left of a claim not armed yet is armed with the rest.)
            if start < a {
                self.claims.insert(start, Claim { to: a, owner: claim.owner.clone(), ..claim });
                if claim.armed.is_none() {
                    self.fresh.push(start);
                }
            }
            if b < claim.to {
                self.claims.insert(b, Claim { to: claim.to, owner: claim.owner.clone(), ..claim });
                if claim.armed.is_none() {
                    self.fresh.push(b);
                }
            }
            self.owned -= b - a;
            self.landing.push((a, b));
            taken.push((a, Claim { to: b, owner: claim.owner.clone(), ..claim }));
        }
        OWNED.store(self.owned as u64, Relaxed);
        taken
    }

    /// What [`Book::take`] took is landed.
    fn landed(&mut self, done: &[(usize, Claim)]) {
        for (from, claim) in done {
            bits().set_range(*from, claim.to, false);
            if let Some(i) = self.landing.iter().position(|&r| r == (*from, claim.to)) {
                self.landing.swap_remove(i);
            }
        }
    }

    /// Arms the claims not armed yet: their pages become no-access. Returns
    /// the ranges that could not be (to be landed now: nothing guards them).
    fn arm(&mut self) -> Vec<(usize, usize)> {
        let mut failed = Vec::new();
        for start in std::mem::take(&mut self.fresh) {
            let Some(claim) = self.claims.get_mut(&start) else {
                continue;
            };
            if claim.armed.is_some() {
                continue;
            }
            // (The bits first: a touch right after the protection is ours.)
            bits().set_range(start, claim.to, true);
            match protect_whole(start, claim.to) {
                Some(old) => claim.armed = Some(old),
                None => {
                    bits().set_range(start, claim.to, false);
                    failed.push((start, claim.to));
                    count(C::ArmFailed, 1);
                }
            }
        }
        failed
    }
}

/// Makes `[from, to)` no-access if it is one region of one protection that
/// can be touched; the protection it had.
fn protect_whole(from: usize, to: usize) -> Option<u32> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualProtect, VirtualQuery,
    };
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a query of any address; the out struct is ours.
    if unsafe { VirtualQuery(from as _, &mut m, std::mem::size_of_val(&m)) } == 0
        || m.State != MEM_COMMIT
        || m.Protect == 0
        || m.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0
        || (m.BaseAddress as usize).saturating_add(m.RegionSize) < to
    {
        return None;
    }
    let mut old = 0;
    // SAFETY: committed pages of one protection, which come back to it when
    // landed.
    (unsafe { VirtualProtect(from as _, to - from, PAGE_NOACCESS, &mut old) } != 0).then_some(old)
}

/// Gives `[from, to)` protection `old` back.
fn unprotect(from: usize, to: usize, old: u32) {
    let mut was = 0;
    // SAFETY: pages we made no-access.
    unsafe { windows_sys::Win32::System::Memory::VirtualProtect(from as _, to - from, old, &mut was) };
}

// ---------------------------------------------------------------------------
// The hooks.

/// The relay is about to fetch `[from, to)` of title memory (a piece of a
/// declared range of `declared` bytes) from `copy`, which the send `behind`
/// went to the card ahead of. True: it is claimed, not fetched.
pub(crate) fn note_piece(copy: &Arc<crate::shadow::Shadow>, from: usize, to: usize, declared: usize, behind: u64) -> bool {
    let mode = mode();
    if mode == Mode::Off || !copy.carded() || copy.in_place() || !copy.kernel_watched() {
        return false;
    }
    // Views of physical pages: shown at several addresses, never watched by
    // the kernel; asked of the runtime's record all the same.
    if crate::inplace::shown_bytes(from, to - from).is_some() {
        count(C::Refused + Why::Other as usize, 1);
        return false;
    }
    let now = Instant::now();
    let mut book = book();
    if mode == Mode::Dry {
        return match book.dry_claim((from, to), declared, now) {
            Ok(()) => {
                count(C::Claimed, (to - from) as u64);
                false
            }
            Err(why) => {
                count(C::Refused + why as usize, 1);
                false
            }
        };
    }
    let owner: Arc<dyn Owner> = copy.clone();
    match book.claim(&owner, (from, to), declared, behind, now) {
        Ok(_) => {
            drop(book);
            // Only the CPU's own dwords go up from now on, never a part whole
            // over what the card holds and title memory does not.
            copy.keep_stores();
            count(C::Claimed, (to - from) as u64);
            true
        }
        Err(why) => {
            count(C::Refused + why as usize, 1);
            false
        }
    }
}

impl Book {
    /// Dry: [`Book::claim`]'s answer, noted without a claim.
    fn dry_claim(&mut self, (from, to): (usize, usize), declared: usize, now: Instant) -> Result<(), Why> {
        let c = config();
        if from >= to || from % PAGE != 0 || to % PAGE != 0 {
            return Err(Why::Unaligned);
        }
        if declared < c.min {
            return Err(Why::Small);
        }
        if self.limiter.eager(from, to, now) {
            return Err(Why::Eager);
        }
        if self.in_place.overlapping(from, to).next().is_some() {
            return Err(Why::InPlace);
        }
        if overlaps(&self.kernel, from, to) {
            return Err(Why::Kernel);
        }
        if !self.dry.covers(from, to) {
            let held: usize = self.dry.iter().map(|(a, b)| b - a).sum();
            if held + (to - from) > c.max {
                return Err(Why::Budget);
            }
            self.dry.add(from, to);
            self.dry_fresh.push((from, to));
        }
        Ok(())
    }
}

/// Before title memory `ranges` is written with shaders' results or taken
/// as written by shaders (the relay's eager pieces, a declaration): the
/// claims there are landed first.
pub(crate) fn land_under(ranges: &[(usize, usize)]) {
    if mode_now() != Mode::On || OWNED.load(Relaxed) == 0 {
        return;
    }
    for &(from, to) in ranges {
        let (from, to) = (from & !(PAGE - 1), up(to));
        let bytes = land_range(from, to);
        count(C::DeclaredLanded, bytes);
    }
}

/// Lands every claim of `[from, to)` on this thread; the bytes put.
fn land_range(from: usize, to: usize) -> u64 {
    if from >= to {
        return 0;
    }
    // A landing under way there first, whole (its bytes were fetched
    // earlier: put after ours they would be older): then what is left.
    let taken = {
        let (lock, signal) = book_and_signal();
        let mut book = lock.lock().unwrap_or_else(|e| e.into_inner());
        while overlaps(&book.landing, from, to) {
            book = signal.wait_timeout(book, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
        }
        let taken = book.take(from, to);
        // (Counted as begun with the take: a claim not armed yet is open from then on.)
        if !taken.is_empty() {
            LANDINGS[0].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        taken
    };
    if taken.is_empty() {
        return 0;
    }
    let mut put = 0;
    for (start, claim) in &taken {
        let opened = std::cell::Cell::new(false);
        // The protection comes off once the card's bytes are here, just
        // before they are put (the moment another thread could read the
        // older ones is as short as it can be).
        let open = || {
            if !opened.replace(true)
                && let Some(old) = claim.armed
            {
                unprotect(*start, claim.to, old);
            }
        };
        let _ours = crate::census::tag();
        put += claim.owner.land(*start, claim.to, claim.behind, &open);
        // (Also if the owner could not land: the pages must not stay closed.)
        open();
    }
    LANDINGS[1].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (lock, signal) = book_and_signal();
    lock.lock().unwrap_or_else(|e| e.into_inner()).landed(&taken);
    signal.notify_all();
    count(C::LandedBytes, put);
    put
}

/// Landings begun and ended (for the tests' look at what a thread could
/// have read meanwhile).
static LANDINGS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Waits until nothing of `[from, to)` is being landed.
fn wait_landed(from: usize, to: usize) {
    let (lock, signal) = book_and_signal();
    let mut book = lock.lock().unwrap_or_else(|e| e.into_inner());
    while overlaps(&book.landing, from, to) {
        book = signal.wait_timeout(book, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// The relay has landed what it fetched and not told the title yet: the
/// new claims are armed; claims kept too long, or over the bound, are
/// landed. Dry: the pages noted get their guard.
pub(crate) fn after_landing() {
    match mode_now() {
        Mode::Off => {}
        Mode::Dry => dry_arm(),
        Mode::On => {
            let now = Instant::now();
            let (failed, drain) = {
                let mut book = book();
                let failed = book.arm();
                let c = config();
                let due = book.tidied.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1));
                let drain = if due {
                    book.tidied = Some(now);
                    book.limiter.tidy(now, c.eager);
                    book.drain(now)
                } else {
                    Vec::new()
                };
                (failed, drain)
            };
            for (from, to) in failed {
                land_range(from, to);
            }
            for (from, to) in drain {
                count(C::Drained, land_range(from, to));
            }
        }
    }
}

impl Book {
    /// The oldest claims, if kept too long or over the bound: up to the
    /// drain's bytes.
    fn drain(&self, now: Instant) -> Vec<(usize, usize)> {
        let c = config();
        let over = self.owned > c.max;
        let old = |claim: &Claim| !c.keep.is_zero() && now.duration_since(claim.since) > c.keep;
        let mut due: Vec<(Instant, usize, usize)> =
            self.claims.iter().filter(|(_, claim)| over || old(claim)).map(|(&s, claim)| (claim.since, s, claim.to)).collect();
        due.sort_unstable();
        let mut left = c.drain;
        due.into_iter()
            .take_while(|&(_, s, e)| {
                let go = left > 0;
                left = left.saturating_sub(e - s);
                go
            })
            .map(|(_, s, e)| (s, e))
            .collect()
    }
}

/// The kernel is about to read or write `[at, at + len)` for the title (or
/// for us): what is claimed there is landed (the kernel fails on a page it
/// cannot touch), and nothing there is claimed until [`kernel_end`].
pub(crate) fn kernel_begin(at: usize, len: usize) {
    let mode = mode_now();
    if mode == Mode::Off || len == 0 {
        return;
    }
    let (from, to) = (at & !(PAGE - 1), up(at.saturating_add(len)));
    book().kernel.push((from, to));
    match mode {
        Mode::On if OWNED.load(Relaxed) != 0 => count(C::KernelLanded, land_range(from, to)),
        Mode::Dry => dry_disarm(from, to, C::DryKernel),
        _ => {}
    }
}

/// What [`kernel_begin`] began is done.
pub(crate) fn kernel_end(at: usize, len: usize) {
    if mode_now() == Mode::Off || len == 0 {
        return;
    }
    let (from, to) = (at & !(PAGE - 1), up(at.saturating_add(len)));
    let mut book = book();
    if let Some(i) = book.kernel.iter().position(|&r| r == (from, to)) {
        book.kernel.swap_remove(i);
    }
}

/// The kernel reads title memory `[at, at + len)` until this is dropped
/// ([`kernel_reading`]).
pub struct KernelRead(usize, usize);

/// The runtime is about to have the kernel read title memory `[at, at + len)`
/// (a file write of the title's): what shaders wrote there and is still on
/// the card is landed first.
pub fn kernel_reading(at: usize, len: usize) -> KernelRead {
    kernel_begin(at, len);
    KernelRead(at, len)
}

impl Drop for KernelRead {
    fn drop(&mut self) {
        kernel_end(self.0, self.1);
    }
}

/// The title is about to change the protection of `[at, at + len)` (or
/// commit it again): what is claimed there is landed first, and its
/// protection given back.
pub fn title_memory_reprotecting(at: usize, len: usize) {
    if mode_now() == Mode::Off || len == 0 {
        return;
    }
    let (from, to) = (at & !(PAGE - 1), up(at.saturating_add(len)));
    match mode_now() {
        Mode::On if OWNED.load(Relaxed) != 0 => count(C::KernelLanded, land_range(from, to)),
        Mode::Dry => dry_disarm(from, to, C::DryKernel),
        _ => {}
    }
}

/// The title freed `[at, at + len)` (`len` 0: the allocation at `at`): its
/// claims go, not landed; nothing of its protection is given back.
pub(crate) fn freed(at: usize, len: usize) {
    if mode_now() == Mode::Off || at == 0 {
        return;
    }
    let len = if len == 0 { allocation_len(at) } else { len };
    let (from, to) = (at & !(PAGE - 1), up(at.saturating_add(len)));
    let mut book = book();
    book.dry.remove(from, to);
    book.in_place.remove(from, to);
    let gone = book.take(from, to);
    let bytes: usize = gone.iter().map(|(s, c)| c.to - s).sum();
    book.landed(&gone);
    bits().set_range(from, to, false);
    drop(book);
    book_and_signal().1.notify_all();
    count(C::Freed, bytes as u64);
}

/// The bytes of the allocation that starts at `at`, by its regions.
fn allocation_len(at: usize) -> usize {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut end = at;
    loop {
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of any address; the out struct is ours.
        if unsafe { VirtualQuery(end as _, &mut m, std::mem::size_of_val(&m)) } == 0 || m.AllocationBase as usize != at {
            return end - at;
        }
        end = m.BaseAddress as usize + m.RegionSize;
    }
}

/// A heap was opened on title memory `[at, at + len)` (`crate::inplace`):
/// the card reads it there, never claimed.
pub(crate) fn in_place(at: usize, len: usize) {
    if mode() == Mode::Off || len == 0 {
        return;
    }
    let (from, to) = (at & !(PAGE - 1), up(at.saturating_add(len)));
    book().in_place.add(from, to);
    land_under(&[(from, to)]);
}

// ---------------------------------------------------------------------------
// Faults.

thread_local! {
    /// This thread lands for others ([`lander`]).
    static LANDER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The thread that lands for faulting threads: (address, answer).
type Ask = (usize, std::sync::mpsc::SyncSender<()>);

fn lander() -> Option<&'static std::sync::mpsc::Sender<Ask>> {
    static LANDER_THREAD: OnceLock<Option<std::sync::mpsc::Sender<Ask>>> = OnceLock::new();
    LANDER_THREAD
        .get_or_init(|| {
            let (send, asks) = std::sync::mpsc::channel::<Ask>();
            std::thread::Builder::new()
                .name("victory-lazy-land".into())
                .stack_size(1 << 20)
                .spawn(move || {
                    LANDER.with(|l| l.set(true));
                    for (at, answer) in asks {
                        land_window(at);
                        let _ = answer.send(());
                    }
                })
                .ok()
                .map(|_| send)
        })
        .as_ref()
}

/// Lands the window around `at` (clamped to what is claimed there).
fn land_window(at: usize) -> u64 {
    let (from, to) = window(at, config().window);
    land_range(from, to)
}

/// A touch of claimed page `at` (on any thread): its window is landed,
/// on the landing thread unless this is it, and the access may go on.
fn touched(at: usize, write: bool) {
    let began = Instant::now();
    let page = at / PAGE;
    let mut landed = 0;
    for _ in 0..64 {
        if !bits().get(page) {
            break;
        }
        landed += match lander().filter(|_| !LANDER.with(std::cell::Cell::get)) {
            Some(lander) => {
                let (answer, done) = std::sync::mpsc::sync_channel(1);
                if lander.send((at, answer)).is_ok() && done.recv().is_ok() { 0 } else { land_window(at) }
            }
            None => land_window(at),
        };
        wait_landed(page * PAGE, page * PAGE + PAGE);
        // Still set, neither claimed nor being landed: not ours any more.
        if bits().get(page) {
            let book = book();
            let claimed = !book.overlapping(page * PAGE, page * PAGE + PAGE).is_empty();
            if !claimed && !overlaps(&book.landing, page * PAGE, page * PAGE + PAGE) {
                bits().set(page, false);
                count(C::Stray, 1);
            }
        }
    }
    let (from, to) = window(at, config().window);
    let made = book().limiter.strike(from, to, Instant::now(), config().eager);
    count(C::MadeEager, made);
    count(if write { C::WriteFaults } else { C::ReadFaults }, 1);
    let us = began.elapsed().as_micros() as u64;
    count(C::StallUs, us);
    STALL_MAX.fetch_max(us, Relaxed);
    let _ = landed;
}

fn install() {
    static HANDLER: std::sync::Once = std::sync::Once::new();
    // SAFETY: a handler that lives forever, put first (after the write
    // guards' own, put at startup by `crate::safecopy`): a copy of ours that
    // touches a claimed page lands it and goes on, rather than failing.
    HANDLER.call_once(|| unsafe {
        let _ = crate::safecopy::on();
        windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(1, Some(on_fault));
    });
}

unsafe extern "system" fn on_fault(p: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    const ACCESS: i32 = 0xC000_0005_u32 as i32;
    const GUARD: i32 = 0x8000_0001_u32 as i32;
    const CONTINUE_EXECUTION: i32 = -1;
    const CONTINUE_SEARCH: i32 = 0;
    // SAFETY: the system passes a valid record.
    let r = unsafe { &*(*p).ExceptionRecord };
    if r.NumberParameters < 2 {
        return CONTINUE_SEARCH;
    }
    let (at, write) = (r.ExceptionInformation[1], r.ExceptionInformation[0] == 1);
    match (mode_now(), r.ExceptionCode) {
        (Mode::On, ACCESS) if bits().get(at / PAGE) => {
            touched(at, write);
            CONTINUE_EXECUTION
        }
        (Mode::Dry, GUARD) if bits().get(at / PAGE) => {
            dry_touched(at, write, r.ExceptionAddress as usize);
            // The guard went with the fault: the access goes on.
            CONTINUE_EXECUTION
        }
        _ => CONTINUE_SEARCH,
    }
}

// ---------------------------------------------------------------------------
// Dry: guards, and what touches them.

/// Guards the pages noted since the last time, and those whose guard a
/// tagged touch of ours took (and are noted still).
fn dry_arm() {
    let mut book = book();
    let mut runs = std::mem::take(&mut book.dry_fresh);
    for page in std::mem::take(&mut book.rearm) {
        if book.dry.contains(page * PAGE) {
            runs.push((page * PAGE, page * PAGE + PAGE));
        }
    }
    let mut armed = 0;
    for (from, to) in runs {
        if overlaps(&book.kernel, from, to) || !book.dry.covers(from, to) {
            continue;
        }
        armed += guard(from, to);
    }
    count(C::DryArmed, armed);
}

/// Puts `PAGE_GUARD` on the pages of `[from, to)` that can be touched and
/// have none, region by region; notes their bits. Pages guarded.
fn guard(from: usize, to: usize) -> u64 {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualProtect, VirtualQuery,
    };
    let mut at = from;
    let mut armed = 0;
    while at < to {
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of any address; the out struct is ours.
        if unsafe { VirtualQuery(at as _, &mut m, std::mem::size_of_val(&m)) } == 0 {
            return armed;
        }
        let end = (m.BaseAddress as usize + m.RegionSize).min(to).max(at + PAGE);
        if m.State == MEM_COMMIT && m.Protect != 0 && m.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0 {
            bits().set_range(at, end, true);
            let mut old = 0;
            // SAFETY: committed pages; only their guard bit changes.
            if unsafe { VirtualProtect(at as _, end - at, m.Protect | PAGE_GUARD, &mut old) } != 0 {
                armed += ((end - at) / PAGE) as u64;
            } else {
                bits().set_range(at, end, false);
            }
        }
        at = end;
    }
    armed
}

/// Takes our guards off `[from, to)`, as a landing there would.
fn unguard(from: usize, to: usize) {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, VirtualProtect, VirtualQuery};
    let mut at = from;
    while at < to {
        let page = at / PAGE;
        if !bits().get(page) {
            at += PAGE;
            continue;
        }
        bits().set(page, false);
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of any address; the out struct is ours.
        if unsafe { VirtualQuery(at as _, &mut m, std::mem::size_of_val(&m)) } != 0 && m.State == MEM_COMMIT && m.Protect & PAGE_GUARD != 0 {
            let mut old = 0;
            // SAFETY: committed pages; only their guard bit changes.
            unsafe { VirtualProtect(at as _, PAGE, m.Protect & !PAGE_GUARD, &mut old) };
        }
        at += PAGE;
    }
}

/// Dry: the kernel (or the title's protection change) touches `[from, to)`:
/// what is noted there counts as landed, its guards come off.
fn dry_disarm(from: usize, to: usize, what: C) {
    let mut book = book();
    let runs: Vec<(usize, usize)> = book.dry.overlapping(from, to).map(|(a, b)| (a.max(from), b.min(to))).collect();
    let held: u64 = runs.iter().map(|&(a, b)| (b - a) as u64).sum();
    if held == 0 {
        return;
    }
    book.dry.remove(from, to);
    for (a, b) in runs {
        unguard(a, b);
    }
    count(what, 1);
    count(C::DryWouldLand, held);
}

/// Dry: a guarded page was touched.
fn dry_touched(at: usize, write: bool, rip: usize) {
    let page = at / PAGE;
    if crate::census::tagged() {
        // Ours (the relay's landing, a refresh): guarded again after it.
        bits().set(page, false);
        count(C::DryLayer, 1);
        if let Ok(mut book) = book_and_signal().0.try_lock() {
            book.rearm.push(page);
        }
        return;
    }
    count(if write { C::DryWrite } else { C::DryRead }, 1);
    note_rip(rip, write);
    // As a fault would: the window around it is landed (its other guards
    // come off), and its blocks are eager for a while.
    let (from, to) = window(at, config().window);
    let mut book = book();
    let held: u64 = book.dry.overlapping(from, to).map(|(a, b)| (b.min(to) - a.max(from)) as u64).sum();
    book.dry.remove(from, to);
    let made = book.limiter.strike(from, to, Instant::now(), config().eager);
    drop(book);
    bits().set(page, false);
    unguard(from, to);
    count(C::DryFaults, 1);
    count(C::DryWouldLand, held);
    count(C::MadeEager, made);
}

/// The instructions of untagged touches (an open table, as the census's).
const SLOTS: usize = 128;
static RIPS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static RIP_COUNT: [[AtomicU64; 2]; SLOTS] = [const { [const { AtomicU64::new(0) }; 2] }; SLOTS];

fn note_rip(rip: usize, write: bool) {
    let rip = rip as u64;
    let mut i = (rip.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 57) as usize;
    for _ in 0..SLOTS {
        let slot = i % SLOTS;
        let at = RIPS[slot].load(Relaxed);
        if at == rip || (at == 0 && RIPS[slot].compare_exchange(0, rip, Relaxed, Relaxed).map_or_else(|now| now == rip, |_| true)) {
            RIP_COUNT[slot][write as usize].fetch_add(1, Relaxed);
            return;
        }
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// Counts, and the line every ten seconds.

#[derive(Clone, Copy)]
enum C {
    /// Bytes claimed (dry: would be), not fetched and landed at once.
    Claimed = 0,
    /// Pieces not claimed, by [`Why`] (seven).
    Refused = 1,
    ReadFaults = 8,
    WriteFaults = 9,
    /// Bytes landed by any way, and the time faulting threads stood.
    LandedBytes = 10,
    StallUs = 11,
    /// Blocks made eager by a touch.
    MadeEager = 12,
    /// Bytes landed for the kernel, for declarations and eager pieces, old claims.
    KernelLanded = 13,
    DeclaredLanded = 14,
    Drained = 15,
    /// Bytes of claims the title freed.
    Freed = 16,
    ArmFailed = 17,
    /// Pages whose bit was found set with no claim.
    Stray = 18,
    /// Dry: guards set; touches by our tagged paths; untagged reads, writes;
    /// faults counted (once a window); bytes they would land; kernel touches.
    DryArmed = 19,
    DryLayer = 20,
    DryRead = 21,
    DryWrite = 22,
    DryFaults = 23,
    DryWouldLand = 24,
    DryKernel = 25,
}
const COUNTS: usize = 26;
static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
static STALL_MAX: AtomicU64 = AtomicU64::new(0);

impl std::ops::Add<usize> for C {
    type Output = usize;
    fn add(self, n: usize) -> usize {
        self as usize + n
    }
}

trait Slot {
    fn slot(self) -> usize;
}
impl Slot for C {
    fn slot(self) -> usize {
        self as usize
    }
}
impl Slot for usize {
    fn slot(self) -> usize {
        self
    }
}

fn count(what: impl Slot, n: u64) {
    if n != 0 {
        COUNT[what.slot()].fetch_add(n, Relaxed);
    }
}

/// With the frame-rate line (every second, `frames` since the last): every
/// ten seconds, what was claimed, landed and how long threads stood.
pub(crate) fn log(frames: f64) {
    let mode = mode_now();
    if mode == Mode::Off {
        return;
    }
    static SINCE: Mutex<Option<(Instant, f64)>> = Mutex::new(None);
    let (secs, frames) = {
        let mut since = SINCE.lock().unwrap_or_else(|e| e.into_inner());
        let (at, n) = since.get_or_insert((Instant::now(), 0.0));
        *n += frames;
        let secs = at.elapsed().as_secs_f64();
        if secs < 10.0 {
            return;
        }
        let out = (secs, (*n).max(1.0));
        *since = Some((Instant::now(), 0.0));
        out
    };
    let c: Vec<u64> = COUNT.iter().map(|c| c.swap(0, Relaxed)).collect();
    let mb = |b: u64| b as f64 / 1e6;
    let refused: Vec<String> = ["unaligned", "small", "eager", "over the bound", "in place", "kernel", "other"]
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} {}", c[C::Refused + i]))
        .collect();
    let (owned, claims, armed) = {
        let book = book();
        (book.owned, book.claims.len(), book.claims.values().filter(|c| c.armed.is_some()).count())
    };
    if mode == Mode::On {
        let faults = c[C::ReadFaults as usize] + c[C::WriteFaults as usize];
        tracing::info!(
            "shaders' writes landed when touched (VICTORY_LAZY_LAND=1), last {secs:.0} s: claimed {owned_mb:.1} MB now \
             ({claims} claims, {armed} armed); {per_frame:.2} MB a frame not landed at once; faults {faults} \
             ({r} reads, {w} writes), {fault_mb:.1} MB landed in all, stood {avg:.0} us on average, {max} us at most; \
             {eager} blocks made eager; landed for the kernel {kernel:.2} MB, under declarations {declared:.2} MB, \
             old or over the bound {drained:.2} MB; freed {freed:.2} MB; not armed {arm_failed}, stray {stray}; \
             pieces not claimed: {refused}",
            owned_mb = owned as f64 / 1e6,
            per_frame = mb(c[C::Claimed as usize]) / frames,
            r = c[C::ReadFaults as usize],
            w = c[C::WriteFaults as usize],
            fault_mb = mb(c[C::LandedBytes as usize]),
            avg = c[C::StallUs as usize] as f64 / faults.max(1) as f64,
            max = STALL_MAX.swap(0, Relaxed),
            eager = c[C::MadeEager as usize],
            kernel = mb(c[C::KernelLanded as usize]),
            declared = mb(c[C::DeclaredLanded as usize]),
            drained = mb(c[C::Drained as usize]),
            freed = mb(c[C::Freed as usize]),
            arm_failed = c[C::ArmFailed as usize],
            stray = c[C::Stray as usize],
            refused = refused.join(", "),
        );
        return;
    }
    let dry_mb = book().dry.iter().map(|(a, b)| b - a).sum::<usize>() as f64 / 1e6;
    tracing::info!(
        "census of what would be landed only when touched (VICTORY_LAZY_LAND=dry), last {secs:.0} s: \
         {per_frame:.2} MB a frame would not be landed at once; noted {dry_mb:.1} MB now; would fault {faults} times \
         ({r} page reads, {w} page writes by the title or untagged code), landing {would_mb:.2} MB; {eager} blocks made \
         eager; touched by our tagged paths {layer} pages; kernel or protection changes over them {kernel}; guards set {armed}; \
         pieces not noted: {refused}",
        per_frame = mb(c[C::Claimed as usize]) / frames,
        faults = c[C::DryFaults as usize],
        r = c[C::DryRead as usize],
        w = c[C::DryWrite as usize],
        would_mb = mb(c[C::DryWouldLand as usize]),
        eager = c[C::MadeEager as usize],
        layer = c[C::DryLayer as usize],
        kernel = c[C::DryKernel as usize],
        armed = c[C::DryArmed as usize],
        refused = refused.join(", "),
    );
    let mut rips: Vec<(u64, u64, u64)> = (0..SLOTS)
        .filter_map(|i| {
            let rip = RIPS[i].load(Relaxed);
            (rip != 0).then(|| (rip, RIP_COUNT[i][0].load(Relaxed), RIP_COUNT[i][1].load(Relaxed)))
        })
        .collect();
    if !rips.is_empty() {
        rips.sort_by_key(|&(_, r, w)| std::cmp::Reverse(r + w));
        let named: Vec<String> = rips
            .iter()
            .take(10)
            .map(|&(rip, r, w)| format!("{} ({r} read, {w} written)", crate::census::module_of(rip as usize)))
            .collect();
        tracing::info!("lazy-land census, since the start: the instructions that touched the most: {}", named.join(", "));
    }
    let _ = owned;
    let _ = (claims, armed);
}

// ---------------------------------------------------------------------------
// The card's bytes, fetched on a copy queue of our own.

struct Fetcher {
    queue: windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
    allocator: windows::Win32::Graphics::Direct3D12::ID3D12CommandAllocator,
    list: windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList,
    fence: windows::Win32::Graphics::Direct3D12::ID3D12Fence,
    event: windows::Win32::Foundation::HANDLE,
    sent: u64,
    /// Read-back memory: buffer, mapping, bytes.
    buffer: Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, usize, u64)>,
}

// SAFETY: D3D12 objects are free-threaded; the event is ours. Used under a
// lock.
unsafe impl Send for Fetcher {}

fn make_fetcher() -> Option<Fetcher> {
    use windows::Win32::Graphics::Direct3D12::*;
    let host = crate::host::host()?;
    // SAFETY: plain object creation.
    unsafe {
        let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).ok()?;
        let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None).ok()?;
        list.Close().ok()?;
        let queue: ID3D12CommandQueue = host
            .device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
                ..Default::default()
            })
            .ok()?;
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        let event = windows::Win32::System::Threading::CreateEventW(None, false, false, None).ok()?;
        Some(Fetcher { queue, allocator, list, fence, event, sent: 0, buffer: None })
    }
}

/// Copies `len` bytes of `buffer` from `offset` to memory the CPU reads, on
/// our own copy queue, waits for it, and gives `f` their address. `None`
/// if it could not.
pub(crate) fn fetched(
    buffer: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    offset: u64,
    len: u64,
    f: impl FnOnce(*const u8) -> u64,
) -> Option<u64> {
    use windows::Win32::System::Threading::WaitForSingleObject;
    static FETCHER: Mutex<Option<Fetcher>> = Mutex::new(None);
    let mut held = FETCHER.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_none() {
        *held = make_fetcher();
    }
    let fetcher = held.as_mut()?;
    if fetcher.buffer.as_ref().is_none_or(|b| b.2 < len) {
        let size = len.next_multiple_of(1 << 20);
        fetcher.buffer = crate::host::host()?.shared_buffer(size).map(|(buffer, data)| (buffer, data as usize, size));
    }
    let (into, data, _) = fetcher.buffer.clone()?;
    fetcher.sent += 1;
    let sent = fetcher.sent;
    // SAFETY: the list's last run was waited for (under this lock); live
    // buffers; the fence and event are ours.
    let ran = unsafe {
        (|| -> windows::core::Result<bool> {
            fetcher.allocator.Reset()?;
            fetcher.list.Reset(&fetcher.allocator, None)?;
            fetcher.list.CopyBufferRegion(&into, 0, buffer, offset, len);
            fetcher.list.Close()?;
            fetcher.queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&fetcher.list)?)]);
            fetcher.queue.Signal(&fetcher.fence, sent)?;
            fetcher.fence.SetEventOnCompletion(sent, fetcher.event)?;
            Ok(WaitForSingleObject(fetcher.event, 10_000) == windows::Win32::Foundation::WAIT_OBJECT_0)
        })()
    };
    match ran {
        Ok(true) => Some(f(data as *const u8)),
        Ok(false) | Err(_) => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::error!("VICTORY_LAZY_LAND: what shaders wrote could not be fetched from the card ({ran:?})"));
            None
        }
    }
}

#[cfg(test)]
mod tests;
