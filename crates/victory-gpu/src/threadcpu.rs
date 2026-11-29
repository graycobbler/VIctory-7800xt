//! Where the processor goes, by kind of thread, for one run that has to say
//! it (`VICTORY_THREAD_CPU=1`; off unless set). Written for the report of
//! 5-8 fps with every core at 100 % among many people (docs/crowds.md):
//! whether our workers, the title's own threads, the system (paging, other
//! programs) or nobody (threads that wait awake) take the processors.
//!
//! A thread of its own looks at every thread of the process once a second
//! (`GetThreadTimes`: user and kernel time) and groups them: by name with
//! its number left out (`victory-list-3` is `victory-list`, `dstorage 12`
//! is `dstorage`), unnamed ones by where they started (`start <dll>`, or
//! `start <base>+<offset>` in code no loaded module holds: the title's
//! images, which our loader maps). Every 5 s one line says, in cores (1.00:
//! one logical processor all the time):
//!
//! - the processor time of the whole machine, of this process and of the
//!   rest (other processes: the memory manager's compression among them);
//! - each group's, the most first, with its thread count, its kernel share
//!   and its priorities;
//! - the busiest single threads (a thread at 1.00 that does no work waits
//!   awake);
//! - memory: working set, private bytes, this process's page faults a
//!   second, the system's pages read from disk to resolve faults (hard
//!   faults) and written to the page file, free memory and commit;
//! - exceptions through the write guards' handler a second, and the guarded
//!   blocks it opened.
//!
//! The title's presents are timed too: a second with a frame over 100 ms
//! gives a line of its own (at most one in 5 s) naming the groups that were
//! busiest in that second.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// A frame this long or longer is slow.
const SLOW_NS: u64 = 100_000_000;
/// How often the threads are looked at, and how often a line is written.
const LOOK: Duration = Duration::from_secs(1);
const LINE_EVERY: u32 = 5;

/// Whether the report runs (`VICTORY_THREAD_CPU=1`).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THREAD_CPU").is_some_and(|v| v != "0"))
}

/// Exceptions the write guards' handler saw (all kinds: it is the first
/// handler of the process), and guarded blocks it opened for a write.
pub(crate) static FAULTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
pub(crate) const HANDLER: usize = 0;
pub(crate) const OPENED: usize = 1;

/// Counts one of [`FAULTS`].
#[inline]
pub(crate) fn count(what: usize) {
    FAULTS[what].fetch_add(1, Relaxed);
}

/// The title's presents: nanoseconds from [`epoch`] of the last, the frames,
/// the slow ones and the longest since the sampler last took them.
static LAST: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static SLOW: AtomicU64 = AtomicU64::new(0);
static WORST: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static AT: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *AT.get_or_init(Instant::now)
}

/// The title presented a frame. Starts the sampler the first time.
pub(crate) fn frame() {
    if !on() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        epoch();
        if let Err(e) = std::thread::Builder::new().name("victory-thread-cpu".into()).spawn(sample) {
            tracing::warn!(error = %e, "VICTORY_THREAD_CPU: no thread to look at the others");
        }
    });
    let now = epoch().elapsed().as_nanos() as u64;
    let last = LAST.swap(now.max(1), Relaxed);
    if last == 0 {
        return;
    }
    let ns = now.saturating_sub(last);
    FRAMES.fetch_add(1, Relaxed);
    WORST.fetch_max(ns, Relaxed);
    if ns >= SLOW_NS {
        SLOW.fetch_add(1, Relaxed);
    }
}

/// What one look found of a group: processor time (100 ns), kernel time,
/// threads, lowest and highest priority.
#[derive(Clone, Default, Debug, PartialEq)]
struct Group {
    time: u64,
    kernel: u64,
    threads: u32,
    priorities: Option<(i32, i32)>,
}

impl Group {
    fn add(&mut self, time: u64, kernel: u64, priority: Option<i32>) {
        self.time += time;
        self.kernel += kernel;
        self.threads += 1;
        if let Some(p) = priority {
            self.priorities = Some(self.priorities.map_or((p, p), |(lo, hi)| (lo.min(p), hi.max(p))));
        }
    }
}

/// The group of a thread by its name: the name without the number it ends
/// in (and what stands between them); `None` for no name.
fn group_of_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let cut = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let cut = if cut.len() < name.len() { cut.trim_end_matches([' ', '-', '_', '#', '.']) } else { cut };
    Some(if cut.is_empty() { name.to_string() } else { cut.to_string() })
}

/// The group of an unnamed thread by where it started: the module (its file
/// name), with the offset for this program's own executable, whose threads
/// otherwise all look alike; in code no module holds (the title's images),
/// the allocation's base and the offset in it.
fn group_of_start(module: Option<&str>, own_exe: bool, base: usize, start: usize) -> String {
    match module {
        Some(m) if own_exe => format!("start {m}+{:#x}", start.wrapping_sub(base)),
        Some(m) => format!("start {m}"),
        None if start == 0 => "start unknown".to_string(),
        None => format!("start {base:#x}+{:#x}", start.wrapping_sub(base)),
    }
}

/// `n` (100 ns) of processor time over `wall`, in cores.
fn cores(n: u64, wall: Duration) -> f64 {
    n as f64 / 1e7 / wall.as_secs_f64().max(1e-3)
}

/// The groups, the most time first, as `name 1.23 (x8, kernel 40 %, priority -2..1)`,
/// at most `most` of them, and how many more there are.
fn groups_text(groups: &HashMap<String, Group>, wall: Duration, most: usize) -> String {
    let mut all: Vec<(&String, &Group)> = groups.iter().filter(|(_, g)| g.time > 0).collect();
    all.sort_by(|a, b| b.1.time.cmp(&a.1.time).then_with(|| a.0.cmp(b.0)));
    let mut text = String::new();
    for (name, g) in all.iter().take(most) {
        if !text.is_empty() {
            text.push_str(", ");
        }
        let _ = write!(text, "{name} {:.2} (x{}", cores(g.time, wall), g.threads);
        let kernel = g.kernel * 100 / g.time.max(1);
        if kernel >= 10 {
            let _ = write!(text, ", kernel {kernel} %");
        }
        match g.priorities {
            Some((lo, hi)) if lo == hi && lo != 0 => {
                let _ = write!(text, ", priority {lo}");
            }
            Some((lo, hi)) if lo != hi => {
                let _ = write!(text, ", priority {lo}..{hi}");
            }
            _ => {}
        }
        text.push(')');
    }
    if all.len() > most {
        let rest: u64 = all[most..].iter().map(|g| g.1.time).sum();
        let _ = write!(text, ", {} more {:.2}", all.len() - most, cores(rest, wall));
    }
    text
}

/// What `NtQuerySystemInformation(SystemPerformanceInformation)` says of
/// paging (phnt's `SYSTEM_PERFORMANCE_INFORMATION`, stable since NT 4):
/// pages read to resolve faults, the reads, pages written to the page file,
/// the writes.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Paging {
    read: u32,
    reads: u32,
    written: u32,
    writes: u32,
}

impl Paging {
    /// From the structure's bytes: four 8-byte counters, then 32-bit ones,
    /// of which `PageReadCount` is the 13th.
    fn of(bytes: &[u8]) -> Option<Paging> {
        let at = |i: usize| -> Option<u32> {
            let o = 32 + 4 * i;
            Some(u32::from_le_bytes(bytes.get(o..o + 4)?.try_into().ok()?))
        };
        Some(Paging { read: at(12)?, reads: at(13)?, written: at(16)?, writes: at(17)? })
    }

    fn since(self, before: Paging) -> Paging {
        Paging {
            read: self.read.wrapping_sub(before.read),
            reads: self.reads.wrapping_sub(before.reads),
            written: self.written.wrapping_sub(before.written),
            writes: self.writes.wrapping_sub(before.writes),
        }
    }
}

#[cfg(windows)]
mod os {
    use super::Paging;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, LocalFree};

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationThread(thread: HANDLE, class: i32, out: *mut std::ffi::c_void, len: u32, returned: *mut u32) -> i32;
        fn NtQuerySystemInformation(class: u32, out: *mut std::ffi::c_void, len: u32, returned: *mut u32) -> i32;
    }

    fn of(f: &FILETIME) -> u64 {
        u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime)
    }

    /// This process's thread ids.
    pub(super) fn threads() -> Vec<u32> {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        let mut ids = Vec::new();
        // SAFETY: a snapshot walked with a sized entry, and closed.
        unsafe {
            let own = GetCurrentProcessId();
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return ids;
            }
            let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..std::mem::zeroed() };
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == own {
                    ids.push(entry.th32ThreadID);
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
        ids
    }

    pub(super) struct Thread(pub(super) HANDLE);

    // SAFETY: a handle is usable from any thread.
    unsafe impl Send for Thread {}

    impl Drop for Thread {
        fn drop(&mut self) {
            // SAFETY: opened by `open`.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) fn open(id: u32) -> Option<Thread> {
        use windows_sys::Win32::System::Threading::{OpenThread, THREAD_QUERY_INFORMATION};
        // SAFETY: a thread of this process, only queried.
        let h = unsafe { OpenThread(THREAD_QUERY_INFORMATION, 0, id) };
        (!h.is_null()).then_some(Thread(h))
    }

    impl Thread {
        /// User and kernel time so far (100 ns), and whether it has ended.
        pub(super) fn times(&self) -> (u64, u64, bool) {
            use windows_sys::Win32::System::Threading::GetThreadTimes;
            // SAFETY: zeroed FILETIMEs, written by the call.
            let mut t: [FILETIME; 4] = unsafe { std::mem::zeroed() };
            let [created, exited, kernel, user] = &mut t;
            // SAFETY: an open thread and the structures above.
            unsafe { GetThreadTimes(self.0, created, exited, kernel, user) };
            (of(&t[3]), of(&t[2]), of(&t[1]) != 0)
        }

        pub(super) fn priority(&self) -> Option<i32> {
            use windows_sys::Win32::System::Threading::GetThreadPriority;
            /// `THREAD_PRIORITY_ERROR_RETURN`.
            const ERROR: i32 = 0x7fff_ffff;
            // SAFETY: an open thread.
            let p = unsafe { GetThreadPriority(self.0) };
            (p != ERROR).then_some(p)
        }

        pub(super) fn name(&self) -> String {
            use windows_sys::Win32::System::Threading::GetThreadDescription;
            let mut name = std::ptr::null_mut();
            // SAFETY: the system allocates the string; freed with LocalFree.
            unsafe {
                if GetThreadDescription(self.0, &mut name) < 0 || name.is_null() {
                    return String::new();
                }
                let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
                LocalFree(name.cast());
                text
            }
        }

        /// Where it started: the module's file name if a loaded module holds
        /// the address, whether that is this program's executable, the base
        /// (the module's, or the allocation's), and the address.
        pub(super) fn start(&self) -> (Option<String>, bool, usize, usize) {
            use windows_sys::Win32::System::LibraryLoader::{
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
                GetModuleHandleExW, GetModuleHandleW,
            };
            use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
            /// `ThreadQuerySetWin32StartAddress`.
            const START: i32 = 9;
            let mut start = 0usize;
            // SAFETY: one pointer-sized answer into `start`.
            unsafe { NtQueryInformationThread(self.0, START, (&raw mut start).cast(), 8, std::ptr::null_mut()) };
            if start == 0 {
                return (None, false, 0, 0);
            }
            let mut module = std::ptr::null_mut();
            let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
            // SAFETY: a lookup by address; no reference taken.
            if unsafe { GetModuleHandleExW(flags, start as *const u16, &mut module) } != 0 && !module.is_null() {
                let mut path = [0u16; 260];
                // SAFETY: a loaded module and a buffer of that many characters.
                let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) } as usize;
                let path = String::from_utf16_lossy(&path[..n.min(path.len())]);
                let file = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string();
                // SAFETY: a plain query.
                let own = unsafe { GetModuleHandleW(std::ptr::null()) } == module;
                return (Some(file), own, module as usize, start);
            }
            // SAFETY: plain data, filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a valid out pointer of the right size.
            let n = unsafe { VirtualQuery(start as *const _, &mut info, size_of_val(&info)) };
            let base = if n == 0 { start & !0xffff } else { info.AllocationBase as usize };
            (None, false, base, start)
        }
    }

    /// The machine's busy processor time (100 ns, all processors), and this
    /// process's user and kernel time.
    pub(super) fn system_and_process() -> (u64, u64, u64) {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
        // SAFETY: zeroed FILETIMEs, written by the calls.
        let mut s: [FILETIME; 3] = unsafe { std::mem::zeroed() };
        let mut p: [FILETIME; 4] = unsafe { std::mem::zeroed() };
        {
            let [idle, kernel, user] = &mut s;
            // SAFETY: as above.
            unsafe { GetSystemTimes(idle, kernel, user) };
        }
        {
            let [created, exited, kernel, user] = &mut p;
            // SAFETY: our own process.
            unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) };
        }
        // (The system's kernel time holds its idle time.)
        let busy = (of(&s[1]) + of(&s[2])).saturating_sub(of(&s[0]));
        (busy, of(&p[3]), of(&p[2]))
    }

    /// Page faults so far, working set, private bytes.
    pub(super) fn process_memory() -> (u32, u64, u64) {
        use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
        // SAFETY: our own process and a sized structure.
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) };
        (c.PageFaultCount, c.WorkingSetSize as u64, c.PrivateUsage as u64)
    }

    /// Free physical memory, all of it, commit charge, commit limit.
    pub(super) fn system_memory() -> (u64, u64, u64, u64) {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: plain sized query.
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: as above.
        if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
            return (0, 0, 0, 0);
        }
        (m.ullAvailPhys, m.ullTotalPhys, m.ullTotalPageFile.saturating_sub(m.ullAvailPageFile), m.ullTotalPageFile)
    }

    pub(super) fn paging() -> Option<Paging> {
        /// `SystemPerformanceInformation`.
        const CLASS: u32 = 2;
        let mut buffer = [0u64; 128];
        let mut len = 0u32;
        // SAFETY: a buffer of that many bytes, larger than the structure.
        let status = unsafe { NtQuerySystemInformation(CLASS, buffer.as_mut_ptr().cast(), size_of_val(&buffer) as u32, &mut len) };
        if status < 0 {
            return None;
        }
        // SAFETY: the buffer's own bytes.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), (len as usize).min(size_of_val(&buffer))) };
        Paging::of(bytes)
    }
}

/// One thread, as the sampler keeps it.
#[cfg(windows)]
struct Known {
    thread: os::Thread,
    /// User and kernel time at the last look.
    user: u64,
    kernel: u64,
    /// Its group (asked again while it has no name: names come late).
    group: String,
    named: bool,
    /// Where it started, for the busiest threads.
    start: String,
}

#[cfg(windows)]
fn group_now(thread: &os::Thread) -> (String, bool, String) {
    let (module, own, base, start) = thread.start();
    let place = group_of_start(module.as_deref(), own || module.is_none(), base, start);
    match group_of_name(&thread.name()) {
        Some(g) => (g, true, place),
        None => (place.clone(), false, place),
    }
}

#[cfg(windows)]
fn sample() {
    let mut known: HashMap<u32, Known> = HashMap::new();
    let mut second: HashMap<String, Group> = HashMap::new();
    let mut five: HashMap<String, Group> = HashMap::new();
    // The busiest threads of the 5 s: id -> time.
    let mut busiest: HashMap<u32, u64> = HashMap::new();
    let (mut system, mut user, mut kernel) = os::system_and_process();
    let (mut faults, _, _) = os::process_memory();
    let mut paging = os::paging();
    let mut handler = [FAULTS[0].load(Relaxed), FAULTS[1].load(Relaxed)];
    let mut began = Instant::now();
    let mut last_look = Instant::now();
    let mut looks = 0u32;
    let mut slow_said: Option<Instant> = None;
    let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
    tracing::info!(processors, "where the processor goes is logged every 5 s (VICTORY_THREAD_CPU)");
    // The first look only learns the threads.
    look(&mut known, &mut second, &mut busiest);
    second.clear();
    busiest.clear();
    loop {
        std::thread::sleep(LOOK);
        look(&mut known, &mut second, &mut busiest);
        let wall_second = last_look.elapsed();
        last_look = Instant::now();
        for (name, g) in &second {
            let five = five.entry(name.clone()).or_default();
            five.time += g.time;
            five.kernel += g.kernel;
            five.threads = five.threads.max(g.threads);
            five.priorities = match (five.priorities, g.priorities) {
                (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
                (a, b) => a.or(b),
            };
        }
        // A second with a slow frame.
        let slow = SLOW.swap(0, Relaxed);
        let worst = WORST.swap(0, Relaxed);
        let frames = FRAMES.swap(0, Relaxed);
        if slow > 0 && slow_said.is_none_or(|t| t.elapsed() >= Duration::from_secs(LINE_EVERY.into())) {
            slow_said = Some(Instant::now());
            tracing::info!(
                "slow frames: {slow} of {frames} over 100 ms in the last {:.1} s, the longest {:.0} ms; busiest then, in cores: {}",
                wall_second.as_secs_f64(),
                worst as f64 / 1e6,
                groups_text(&second, wall_second, 8)
            );
        }
        FIVE_FRAMES.fetch_add(frames, Relaxed);
        FIVE_SLOW.fetch_add(slow, Relaxed);
        FIVE_WORST.fetch_max(worst, Relaxed);
        second.clear();
        looks += 1;
        if looks < LINE_EVERY {
            continue;
        }
        looks = 0;
        let wall = began.elapsed();
        began = Instant::now();
        let (system_now, user_now, kernel_now) = os::system_and_process();
        let ours = (user_now - user) + (kernel_now - kernel);
        let all = system_now.saturating_sub(system);
        let ours_kernel = kernel_now - kernel;
        (system, user, kernel) = (system_now, user_now, kernel_now);
        let (faults_now, working, private) = os::process_memory();
        let faults_s = f64::from(faults_now.wrapping_sub(faults)) / wall.as_secs_f64();
        faults = faults_now;
        let paging_now = os::paging();
        let paged = match (paging_now, paging) {
            (Some(now), Some(before)) => Some(now.since(before)),
            _ => None,
        };
        paging = paging_now;
        let handler_now = [FAULTS[0].load(Relaxed), FAULTS[1].load(Relaxed)];
        let per_s = |i: usize| (handler_now[i] - handler[i]) as f64 / wall.as_secs_f64();
        let (exceptions_s, opened_s) = (per_s(HANDLER), per_s(OPENED));
        handler = handler_now;
        let (free, total, commit, limit) = os::system_memory();
        let gb = |b: u64| b as f64 / f64::from(1u32 << 30);
        let mut top: Vec<(u64, u32)> = busiest.drain().map(|(id, t)| (t, id)).collect();
        top.sort_unstable_by(|a, b| b.cmp(a));
        let top: Vec<String> = top
            .iter()
            .take(6)
            .filter_map(|(t, id)| {
                let k = known.get(id)?;
                let what = if k.named { format!("{} ({})", k.group, k.start) } else { k.group.clone() };
                Some(format!("{id} {what} {:.2}", cores(*t, wall)))
            })
            .collect();
        let frames = FIVE_FRAMES.swap(0, Relaxed);
        let paged = paged.map_or("unknown".to_string(), |p| {
            let s = wall.as_secs_f64();
            format!(
                "{:.0} pages a second in {:.0} reads, {:.0} written to the page file in {:.0} writes",
                f64::from(p.read) / s,
                f64::from(p.reads) / s,
                f64::from(p.written) / s,
                f64::from(p.writes) / s
            )
        });
        tracing::info!(
            "thread CPU, last {:.1} s, in cores of {processors}: the machine {:.2}, this process {:.2} (kernel {:.2}), \
             other processes {:.2}; {:.1} fps, {} frames over 100 ms, the longest {:.0} ms; groups: {}; busiest threads: {}",
            wall.as_secs_f64(),
            cores(all, wall),
            cores(ours, wall),
            cores(ours_kernel, wall),
            cores(all.saturating_sub(ours), wall),
            frames as f64 / wall.as_secs_f64(),
            FIVE_SLOW.swap(0, Relaxed),
            FIVE_WORST.swap(0, Relaxed) as f64 / 1e6,
            groups_text(&five, wall, 16),
            top.join(", ")
        );
        tracing::info!(
            "thread CPU, memory: working set {:.1} GB, private {:.1} GB, page faults {faults_s:.0} a second; \
             the system's hard faults: {paged}; free {:.1} of {:.1} GB, commit {:.1} of {:.1} GB; \
             exceptions through the write guards' handler {exceptions_s:.0} a second, guarded blocks opened {opened_s:.0} a second",
            gb(working),
            gb(private),
            gb(free),
            gb(total),
            gb(commit),
            gb(limit),
        );
        five.clear();
    }
}

/// Frames of the 5 s, gathered a second at a time.
static FIVE_FRAMES: AtomicU64 = AtomicU64::new(0);
static FIVE_SLOW: AtomicU64 = AtomicU64::new(0);
static FIVE_WORST: AtomicU64 = AtomicU64::new(0);

/// Looks at every thread: what each used since the last look goes to its
/// group in `groups`, and to `busiest`.
#[cfg(windows)]
fn look(known: &mut HashMap<u32, Known>, groups: &mut HashMap<String, Group>, busiest: &mut HashMap<u32, u64>) {
    let ids = os::threads();
    // Ended threads go (their handles are let go: the ids may come again).
    known.retain(|id, _| ids.contains(id));
    for id in ids {
        let k = match known.entry(id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let Some(thread) = os::open(id) else { continue };
                let (group, named, start) = group_now(&thread);
                // (Counted from its start: a thread made since the last look
                // ran only since then.)
                e.insert(Known { thread, user: 0, kernel: 0, group, named, start })
            }
        };
        if !k.named {
            let (group, named, start) = group_now(&k.thread);
            (k.group, k.named, k.start) = (group, named, start);
        }
        let (user, kernel, _ended) = k.thread.times();
        let (du, dk) = (user.saturating_sub(k.user), kernel.saturating_sub(k.kernel));
        (k.user, k.kernel) = (user, kernel);
        groups.entry(k.group.clone()).or_default().add(du + dk, dk, k.thread.priority());
        *busiest.entry(id).or_default() += du + dk;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_grouped_without_their_numbers() {
        assert_eq!(group_of_name("victory-list-3").as_deref(), Some("victory-list"));
        assert_eq!(group_of_name("victory-wide-12").as_deref(), Some("victory-wide"));
        assert_eq!(group_of_name("dstorage 23").as_deref(), Some("dstorage"));
        assert_eq!(group_of_name("uploads ahead 2").as_deref(), Some("uploads ahead"));
        assert_eq!(group_of_name("victory-heap-sync").as_deref(), Some("victory-heap-sync"));
        assert_eq!(group_of_name("victory-pipelines-0").as_deref(), Some("victory-pipelines"));
        assert_eq!(group_of_name("  ").as_deref(), None);
        assert_eq!(group_of_name("").as_deref(), None);
        // A name that is only a number stays itself.
        assert_eq!(group_of_name("42").as_deref(), Some("42"));
        // A number inside a name is not cut.
        assert_eq!(group_of_name("d3d12 worker").as_deref(), Some("d3d12 worker"));
    }

    #[test]
    fn unnamed_threads_are_grouped_by_where_they_started() {
        assert_eq!(group_of_start(Some("ntdll.dll"), false, 0x7ff0_0000_0000, 0x7ff0_0000_1234), "start ntdll.dll");
        assert_eq!(group_of_start(Some("victory.exe"), true, 0x1_4000_0000, 0x1_4000_2000), "start victory.exe+0x2000");
        assert_eq!(group_of_start(None, true, 0x8_2000_0000, 0x8_2012_3450), "start 0x820000000+0x123450");
        assert_eq!(group_of_start(None, true, 0, 0), "start unknown");
    }

    #[test]
    fn groups_are_listed_busiest_first_with_their_kernel_share_and_priorities() {
        let mut groups = HashMap::new();
        let second = 10_000_000; // 1 s in 100 ns
        let list: &mut Group = groups.entry("victory-list".to_string()).or_default();
        for _ in 0..8 {
            list.add(second / 2, second / 20, Some(1));
        }
        let ds: &mut Group = groups.entry("dstorage".to_string()).or_default();
        for _ in 0..24 {
            ds.add(second / 4, second / 8, Some(0));
        }
        let title: &mut Group = groups.entry("start 0x820000000+0x10".to_string()).or_default();
        title.add(second, 0, Some(-15));
        title.add(second, 0, Some(2));
        groups.entry("idle".to_string()).or_default().add(0, 0, None);
        let text = groups_text(&groups, Duration::from_secs(1), 2);
        assert_eq!(
            text,
            "dstorage 6.00 (x24, kernel 50 %), victory-list 4.00 (x8, kernel 10 %, priority 1), 1 more 2.00",
            "the group without time is left out"
        );
        let all = groups_text(&groups, Duration::from_secs(2), 8);
        assert!(all.ends_with("start 0x820000000+0x10 1.00 (x2, priority -15..2)"), "{all}");
    }

    #[test]
    fn paging_counters_are_read_where_the_structure_has_them() {
        let mut bytes = vec![0u8; 0x158];
        let put = |bytes: &mut [u8], i: usize, v: u32| bytes[32 + 4 * i..36 + 4 * i].copy_from_slice(&v.to_le_bytes());
        put(&mut bytes, 11, 999); // PageFaultCount: not one of them
        put(&mut bytes, 12, 5000);
        put(&mut bytes, 13, 40);
        put(&mut bytes, 16, 700);
        put(&mut bytes, 17, 3);
        let p = Paging::of(&bytes).unwrap();
        assert_eq!(p, Paging { read: 5000, reads: 40, written: 700, writes: 3 });
        let before = Paging { read: u32::MAX - 9, reads: 30, written: 600, writes: 1 };
        assert_eq!(p.since(before), Paging { read: 5010, reads: 10, written: 100, writes: 2 }, "counters that wrap");
        assert_eq!(Paging::of(&bytes[..80]), None, "too short");
    }

    /// The system answers: this process's threads are found and grouped,
    /// a busy one is seen to use the processor, and paging is readable.
    #[cfg(windows)]
    #[test]
    fn a_busy_thread_is_seen_in_its_group() {
        use std::sync::atomic::AtomicBool;
        static STOP: AtomicBool = AtomicBool::new(false);
        let busy = std::thread::Builder::new()
            .name("threadcpu-test-busy-7".into())
            .spawn(|| {
                let mut x = 0u64;
                while !STOP.load(Relaxed) {
                    x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(1));
                }
            })
            .unwrap();
        let (mut known, mut groups, mut busiest) = (HashMap::new(), HashMap::new(), HashMap::new());
        look(&mut known, &mut groups, &mut busiest);
        groups.clear();
        std::thread::sleep(Duration::from_millis(300));
        look(&mut known, &mut groups, &mut busiest);
        STOP.store(true, Relaxed);
        busy.join().unwrap();
        let g = groups.get("threadcpu-test-busy").expect("the busy thread's group");
        assert_eq!(g.threads, 1);
        assert!(g.time >= 1_000_000, "100 ms of 300 at least: {g:?}");
        assert!(os::paging().is_some());
        let (busy, user, _) = os::system_and_process();
        assert!(busy > 0 && user > 0);
        let (_, working, private) = os::process_memory();
        assert!(working > 0 && private > 0);
    }
}
