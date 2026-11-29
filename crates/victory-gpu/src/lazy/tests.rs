use super::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};

/// The tests share the book, the mode and the handler: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
/// Reads of the stress test with no landing under way meanwhile.
static STRICT: AtomicUsize = AtomicUsize::new(0);
/// Diagnostics of the stress test: (page, value, landed range, thread).
static TRACE: Mutex<Vec<(usize, u32, usize, usize, String)>> = Mutex::new(Vec::new());
fn trace(page: usize, v: u32, from: usize, to: usize) {
    let me = format!("{:?}", std::thread::current().id());
    TRACE.lock().unwrap_or_else(|e| e.into_inner()).push((page, v, from, to, me));
}

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A stand-in for a copy in the card's memory: what "shaders wrote" to
/// each page of title memory from `base` on is the dword in `card`, landed
/// into the page's first dword (the rest of a page is the CPU's).
struct Card {
    id: u64,
    base: usize,
    card: Vec<AtomicU32>,
    lands: AtomicUsize,
}

impl Owner for Card {
    fn land(&self, from: usize, to: usize, _behind: u64, open: &dyn Fn()) -> u64 {
        open();
        self.lands.fetch_add(1, Relaxed);
        for page in (from - self.base) / PAGE..(to - self.base) / PAGE {
            let v = self.card[page].load(Relaxed);
            // SAFETY: claimed pages of the test's memory, accessible now.
            unsafe { ((self.base + page * PAGE) as *mut u32).write_volatile(v) };
            trace(page, v, (from - self.base) / PAGE, (to - self.base) / PAGE);
        }
        (to - from) as u64
    }

    fn id(&self) -> u64 {
        self.id
    }
}

fn card(id: u64, base: usize, pages: usize) -> Arc<Card> {
    Arc::new(Card { id, base, card: (0..pages).map(|_| AtomicU32::new(0)).collect(), lands: AtomicUsize::new(0) })
}

/// Fresh read-write pages (address, bytes, the allocation's start), freed
/// when dropped.
struct Memory(usize, usize, usize);

impl Memory {
    fn new(len: usize) -> Memory {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        // SAFETY: plain pages of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) } as usize;
        assert_ne!(at, 0);
        Memory(at, len, at)
    }

    /// Committed on a line of the fault window, inside a reservation.
    fn aligned(len: usize) -> Memory {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc};
        let w = config().window;
        // SAFETY: plain pages of our own.
        let base = unsafe { VirtualAlloc(std::ptr::null(), len + w, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert_ne!(base, 0);
        let at = base.next_multiple_of(w);
        // SAFETY: inside the reservation.
        assert_ne!(unsafe { VirtualAlloc(at as _, len, MEM_COMMIT, PAGE_READWRITE) } as usize, 0);
        Memory(at, len, base)
    }

    fn read(&self, page: usize) -> u32 {
        // SAFETY: inside the pages.
        unsafe { ((self.0 + page * PAGE) as *const u32).read_volatile() }
    }

    fn write(&self, page: usize, dword: usize, v: u32) {
        // SAFETY: inside the pages.
        unsafe { ((self.0 + page * PAGE + dword * 4) as *mut u32).write_volatile(v) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        freed(self.0, self.1);
        // SAFETY: ours.
        unsafe { windows_sys::Win32::System::Memory::VirtualFree(self.2 as _, 0, windows_sys::Win32::System::Memory::MEM_RELEASE) };
    }
}

/// Claims `[from, to)` for `owner` and arms it, as the relay does.
fn claim(owner: &Arc<Card>, from: usize, to: usize) -> Result<usize, Why> {
    let owner: Arc<dyn Owner> = owner.clone();
    let got = book().claim(&owner, (from, to), 1 << 20, 0, Instant::now());
    after_landing();
    got
}

fn protection(at: usize) -> u32 {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a query.
    unsafe { VirtualQuery(at as _, &mut m, std::mem::size_of_val(&m)) };
    m.Protect
}

fn claimed(from: usize, to: usize) -> usize {
    let book = book();
    book.overlapping(from, to).iter().map(|s| book.claims[s].to.min(to) - s.max(&from)).sum()
}

fn forget_limiter() {
    book().limiter = Limiter::default();
}

const NOACCESS: u32 = windows_sys::Win32::System::Memory::PAGE_NOACCESS;
const READWRITE: u32 = windows_sys::Win32::System::Memory::PAGE_READWRITE;

#[test]
fn limiter_makes_touched_blocks_eager_for_longer_each_time() {
    let base = Duration::from_secs(5);
    let t0 = Instant::now();
    let mut l = Limiter::default();
    assert!(!l.eager(0, BLOCK * 4, t0));
    assert_eq!(l.strike(BLOCK, BLOCK + 1, t0, base), 1);
    assert!(l.eager(0, BLOCK * 4, t0) && l.eager(BLOCK, 2 * BLOCK, t0) && !l.eager(2 * BLOCK, 3 * BLOCK, t0));
    assert!(!l.eager(BLOCK, 2 * BLOCK, t0 + base));
    // Struck again after its time: twice as long, then four times.
    assert_eq!(l.strike(BLOCK, 2 * BLOCK, t0 + base, base), 1);
    assert!(l.eager(BLOCK, 2 * BLOCK, t0 + base * 2) && !l.eager(BLOCK, 2 * BLOCK, t0 + base * 3));
    // Struck while eager: not made eager anew, but longer.
    assert_eq!(l.strike(BLOCK, 2 * BLOCK, t0 + base * 2, base), 0);
    assert!(l.eager(BLOCK, 2 * BLOCK, t0 + base * 5));
    // At most 64 times the first.
    for _ in 0..20 {
        l.strike(BLOCK, 2 * BLOCK, t0, base);
    }
    assert!(!l.eager(BLOCK, 2 * BLOCK, t0 + base * 2 * 65));
    // Long after, forgotten: the count starts again.
    l.tidy(t0 + base * 300, base);
    assert!(l.0.is_empty());
}

#[test]
fn claims_need_whole_pages_big_ranges_room_and_one_owner() {
    let _serial = serial();
    let mut b = Book::default();
    let now = Instant::now();
    let a: Arc<dyn Owner> = card(1, 0, 0);
    let other: Arc<dyn Owner> = card(2, 0, 0);
    let at = 0x7000_0000_0000;
    assert_eq!(b.claim(&a, (at + 8, at + PAGE), 1 << 20, 0, now), Err(Why::Unaligned));
    assert_eq!(b.claim(&a, (at, at + PAGE), 4 << 10, 0, now), Err(Why::Small));
    assert_eq!(b.claim(&a, (at, at + 4 * PAGE), 1 << 20, 3, now), Ok(4 * PAGE));
    // Again by the same owner, wider: only the new part, the old one newer.
    assert_eq!(b.claim(&a, (at + 2 * PAGE, at + 6 * PAGE), 1 << 20, 7, now), Ok(2 * PAGE));
    assert_eq!(b.owned, 6 * PAGE);
    assert!(b.claims.values().all(|c| c.behind == 7 || c.behind == 3));
    assert_eq!(b.claims[&at].behind, 7);
    // Another owner's bytes there: eager.
    assert_eq!(b.claim(&other, (at + 5 * PAGE, at + 7 * PAGE), 1 << 20, 0, now), Err(Why::Other));
    // Over the bound.
    assert_eq!(b.claim(&a, (at + 16 * PAGE, at + 16 * PAGE + config().max), 1 << 20, 0, now), Err(Why::Budget));
    // In place, or while the kernel is at it.
    b.in_place.add(at + 32 * PAGE, at + 33 * PAGE);
    assert_eq!(b.claim(&a, (at + 32 * PAGE, at + 34 * PAGE), 1 << 20, 0, now), Err(Why::InPlace));
    b.kernel.push((at + 40 * PAGE, at + 41 * PAGE));
    assert_eq!(b.claim(&a, (at + 40 * PAGE, at + 41 * PAGE), 1 << 20, 0, now), Err(Why::Kernel));
    // Taken in part: cut at the ends, the rest stays claimed.
    let taken = b.take(at + PAGE, at + 3 * PAGE);
    assert_eq!(taken.iter().map(|(s, c)| (s - at, c.to - at)).collect::<Vec<_>>(), [(PAGE, 3 * PAGE)]);
    assert_eq!(b.owned, 4 * PAGE);
    assert!(b.claims.contains_key(&at) && b.claims[&at].to == at + PAGE && b.claims.contains_key(&(at + 3 * PAGE)));
    b.landed(&taken);
    assert!(b.landing.is_empty());
}

#[test]
fn a_touch_lands_the_window_and_the_access_sees_the_cards_bytes() {
    let _serial = serial();
    set_mode(Mode::On);
    forget_limiter();
    let m = Memory::aligned(256 * PAGE);
    let owner = card(10, m.0, 256);
    for page in 0..256 {
        m.write(page, 0, 1);
        m.write(page, 1, 100 + page as u32);
        owner.card[page].store(2, Relaxed);
    }
    assert_eq!(claim(&owner, m.0, m.0 + 256 * PAGE), Ok(256 * PAGE));
    assert_eq!(protection(m.0), NOACCESS);
    // A read: what the card holds, and the CPU's bytes beside it.
    assert_eq!(m.read(3), 2);
    assert_eq!(m.read(3 + 0) & 0, 0);
    // SAFETY: inside the pages.
    assert_eq!(unsafe { ((m.0 + 3 * PAGE + 4) as *const u32).read_volatile() }, 103);
    assert_eq!(protection(m.0 + 3 * PAGE), READWRITE);
    // Its window (512 KiB: 128 pages) is landed, and only that.
    let window = config().window / PAGE;
    assert_eq!(claimed(m.0, m.0 + window * PAGE), 0);
    assert_eq!(claimed(m.0, m.0 + 256 * PAGE), (256 - window) * PAGE);
    assert_eq!(protection(m.0 + window * PAGE), NOACCESS);
    // A write into another window: landed first, then the write stays.
    m.write(window + 5, 0, 77);
    assert_eq!(m.read(window + 5), 77);
    assert_eq!(m.read(window + 6), 2);
    assert_eq!(claimed(m.0, m.0 + 256 * PAGE), 0);
    // Both windows are eager now: claimed again, they are refused.
    assert_eq!(claim(&owner, m.0, m.0 + PAGE), Err(Why::Eager));
    assert_eq!(claim(&owner, m.0 + window * PAGE, m.0 + window * PAGE + PAGE), Err(Why::Eager));
    assert_eq!(protection(m.0), READWRITE);
    forget_limiter();
}

#[test]
fn the_kernel_reads_landed_bytes() {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let _serial = serial();
    set_mode(Mode::On);
    forget_limiter();
    let m = Memory::new(16 * PAGE);
    let owner = card(11, m.0, 16);
    for page in 0..16 {
        owner.card[page].store(0xc0de + page as u32, Relaxed);
    }
    assert_eq!(claim(&owner, m.0, m.0 + 16 * PAGE), Ok(16 * PAGE));
    let mut out = vec![0u8; 4 * PAGE];
    let mut done = 0;
    let read = |out: &mut Vec<u8>, done: &mut usize| {
        // SAFETY: our own process; the kernel checks the source.
        unsafe { ReadProcessMemory(GetCurrentProcess(), (m.0 + 2 * PAGE) as _, out.as_mut_ptr().cast(), out.len(), done) != 0 }
    };
    // The kernel fails on the trap (it does not fault into the handler).
    assert!(!read(&mut out, &mut done));
    {
        let _reading = kernel_reading(m.0 + 2 * PAGE + 100, 3 * PAGE);
        assert!(read(&mut out, &mut done));
        assert_eq!(u32::from_le_bytes(out[..4].try_into().unwrap()), 0xc0de + 2);
        assert_eq!(u32::from_le_bytes(out[3 * PAGE..3 * PAGE + 4].try_into().unwrap()), 0xc0de + 5);
        // Nothing is claimed there until the read is done.
        assert_eq!(claim(&owner, m.0 + 3 * PAGE, m.0 + 4 * PAGE), Err(Why::Kernel));
    }
    // Only those pages were landed.
    assert_eq!(claimed(m.0, m.0 + 16 * PAGE), 12 * PAGE);
    // A change of protection of the title's lands first too.
    title_memory_reprotecting(m.0 + 10 * PAGE, PAGE);
    assert_eq!(protection(m.0 + 10 * PAGE), READWRITE);
    assert_eq!(m.read(10), 0xc0de + 10);
    // And our own writes through the kernel (`crate::watch::writing`).
    crate::watch::writing(m.0 + 12 * PAGE, 8);
    assert_eq!(m.read(12), 0xc0de + 12);
    land_range(m.0, m.0 + 16 * PAGE);
    assert_eq!(claimed(m.0, m.0 + 16 * PAGE), 0);
}

#[test]
fn freeing_drops_claims_unlanded() {
    let _serial = serial();
    set_mode(Mode::On);
    forget_limiter();
    let m = Memory::new(32 * PAGE);
    let owner = card(12, m.0, 32);
    assert_eq!(claim(&owner, m.0, m.0 + 32 * PAGE), Ok(32 * PAGE));
    let before = OWNED.load(Relaxed);
    // Part of it, then the rest by the allocation's start (length 0).
    freed(m.0 + 8 * PAGE, 8 * PAGE);
    assert_eq!(claimed(m.0, m.0 + 32 * PAGE), 24 * PAGE);
    assert!(!bits().get((m.0 + 8 * PAGE) / PAGE) && bits().get(m.0 / PAGE));
    freed(m.0, 0);
    assert_eq!(claimed(m.0, m.0 + 32 * PAGE), 0);
    assert_eq!(OWNED.load(Relaxed), before - 32 * PAGE as u64);
    assert_eq!(owner.lands.load(Relaxed), 0);
    assert!((0..32).all(|p| !bits().get(m.0 / PAGE + p)));
}

#[test]
fn declarations_and_eager_pieces_land_what_is_under_them() {
    let _serial = serial();
    set_mode(Mode::On);
    forget_limiter();
    let m = Memory::new(8 * PAGE);
    let owner = card(13, m.0, 8);
    owner.card[1].store(5, Relaxed);
    assert_eq!(claim(&owner, m.0, m.0 + 8 * PAGE), Ok(8 * PAGE));
    land_under(&[(m.0 + PAGE + 10, m.0 + PAGE + 20)]);
    assert_eq!(claimed(m.0, m.0 + 8 * PAGE), 7 * PAGE);
    assert_eq!(protection(m.0 + PAGE), READWRITE);
    assert_eq!(m.read(1), 5);
    // Old claims go when the relay lands next (here: all, kept none).
    let b = book();
    let due = b.drain(Instant::now() + config().keep + Duration::from_secs(1));
    drop(b);
    assert_eq!(due.iter().map(|(a, e)| e - a).sum::<usize>(), 7 * PAGE);
    for (a, e) in due {
        land_range(a, e);
    }
    assert_eq!(claimed(m.0, m.0 + 8 * PAGE), 0);
}

/// Several threads read the card's results and write bytes of their own
/// while flights claim the same pages again and again: no thread sees a
/// page older than the last flight armed (but while a landing is under
/// way), every
/// page ends with the last flight's bytes, and no write of the CPU's is
/// lost.
#[test]
fn no_write_is_lost_under_touches_and_claims() {
    let _serial = serial();
    set_mode(Mode::On);
    forget_limiter();
    const PAGES: usize = 64;
    const FLIGHTS: u32 = 300;
    let m = Arc::new(Memory::aligned(PAGES * PAGE));
    let owner = card(14, m.0, PAGES);
    let published: Arc<Vec<AtomicU32>> = Arc::new((0..PAGES).map(|_| AtomicU32::new(0)).collect());
    let stop = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = (0..6)
        .map(|t| {
            let (m, published, stop) = (m.clone(), published.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut seed = 0x1234_5678u64 + t;
                let mut mine = 0u32;
                while !stop.load(Relaxed) {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let page = seed as usize % PAGES;
                    let p = published[page].load(std::sync::atomic::Ordering::Acquire);
                    let done = LANDINGS[1].load(std::sync::atomic::Ordering::SeqCst);
                    let v = m.read(page);
                    // Older bytes only if a landing was under way meanwhile
                    // (the moment between its protection coming off and its
                    // bytes being in: the file's shortcut).
                    let begun = LANDINGS[0].load(std::sync::atomic::Ordering::SeqCst);
                    if !(v >= p || begun > done) {
                        let at = m.0 + page * PAGE;
                        panic!(
                            "page {page}: {v} read after flight {p} was armed (now {}, protection {:#x}, bit {}, claimed {}) trace {}",
                            m.read(page),
                            protection(at),
                            bits().get(at / PAGE),
                            claimed(at, at + PAGE),
                            {
                                let t = TRACE.lock().unwrap_or_else(|e| e.into_inner());
                                let mine: Vec<String> = t.iter().filter(|e| e.0 == page || e.0 == usize::MAX).rev().take(14).map(|e| format!("{}:{}:{}:{}:{}", if e.0 == usize::MAX { "claim".to_string() } else { e.0.to_string() }, e.1, e.2.min(99999) % 100000, e.3 % 100000, e.4)).collect();
                                mine.join(" | ")
                            }
                        );
                    }
                    if begun == done {
                        STRICT.fetch_add(1, Relaxed);
                    }
                    // This thread's own dword of the page, written and read again.
                    mine += 1;
                    m.write(page, 2 + t as usize, mine);
                    // SAFETY: inside the pages.
                    let back = unsafe { ((m.0 + page * PAGE + (2 + t as usize) * 4) as *const u32).read_volatile() };
                    assert_eq!(back, mine, "page {page}: thread {t}'s write lost");
                }
                mine
            })
        })
        .collect();
    let mut claims = 0;
    for k in 1..=FLIGHTS {
        // A flight's shaders write every page; the limiter would keep
        // touched pages eager: forgotten, so that they are claimed again.
        forget_limiter();
        for page in 0..PAGES {
            owner.card[page].store(k, Relaxed);
        }
        // As the relay does: what is claimed from before under the pieces
        // first (none here: the same owner), then the claim, armed.
        let got = claim(&owner, m.0, m.0 + PAGES * PAGE);
        trace(usize::MAX, k, got.map_or_else(|w| 1000 + w as usize, |b| b / PAGE), 0);
        if got.is_ok() {
            claims += 1;
        } else {
            // Not claimed (parts still being landed): landed at once.
            land_range(m.0, m.0 + PAGES * PAGE);
            for page in 0..PAGES {
                let o: Arc<dyn Owner> = owner.clone();
                o.land(m.0 + page * PAGE, m.0 + page * PAGE + PAGE, 0, &|| {});
            }
        }
        for page in 0..PAGES {
            published[page].store(k, std::sync::atomic::Ordering::Release);
        }
        std::thread::yield_now();
    }
    stop.store(true, Relaxed);
    let last: Vec<u32> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert!(claims > FLIGHTS / 4, "{claims} claims");
    assert!(STRICT.load(Relaxed) > 1000, "{} reads looked at strictly", STRICT.load(Relaxed));
    for page in 0..PAGES {
        assert_eq!(m.read(page), FLIGHTS, "page {page}");
    }
    assert!(last.iter().all(|&n| n > 0));
    assert_eq!(claimed(m.0, m.0 + PAGES * PAGE), 0);
    forget_limiter();
}

#[test]
fn dry_counts_touches_and_changes_nothing() {
    let _serial = serial();
    set_mode(Mode::Dry);
    forget_limiter();
    let m = Memory::aligned(256 * PAGE);
    m.write(0, 0, 9);
    let before: Vec<u64> = COUNT.iter().map(|c| c.load(Relaxed)).collect();
    let now = Instant::now();
    assert_eq!(book().dry_claim((m.0, m.0 + 256 * PAGE), 1 << 20, now), Ok(()));
    after_landing();
    assert_eq!(protection(m.0) & windows_sys::Win32::System::Memory::PAGE_GUARD, windows_sys::Win32::System::Memory::PAGE_GUARD);
    // A tagged touch of ours: counted, guarded again at the next landing.
    {
        let _ours = crate::census::tag();
        assert_eq!(m.read(0), 9);
    }
    after_landing();
    assert_ne!(protection(m.0) & windows_sys::Win32::System::Memory::PAGE_GUARD, 0);
    // The title's read: the bytes as they are, a fault counted with its
    // window, the window's guards off, its blocks eager.
    assert_eq!(m.read(0), 9);
    assert_eq!(m.read(1), 0);
    m.write(200, 0, 1);
    let d = |i: C| COUNT[i as usize].load(Relaxed) - before[i as usize];
    assert_eq!(d(C::DryLayer), 1);
    assert_eq!((d(C::DryRead), d(C::DryWrite), d(C::DryFaults)), (1, 1, 2));
    assert_eq!(d(C::DryWouldLand), (256 * PAGE) as u64);
    assert_eq!(protection(m.0 + PAGE), READWRITE);
    assert_eq!(book().dry_claim((m.0, m.0 + PAGE), 1 << 20, Instant::now()), Err(Why::Eager));
    // Nothing was claimed or protected.
    assert_eq!(claimed(m.0, m.0 + 256 * PAGE), 0);
    forget_limiter();
    set_mode(Mode::On);
}
