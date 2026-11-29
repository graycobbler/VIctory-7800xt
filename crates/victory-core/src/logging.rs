//! One tracing setup for every binary.
//!
//! Filter with `VICTORY_LOG` (falls back to `RUST_LOG`), e.g.
//! `VICTORY_LOG=victory_loader=trace,info`. Debug and trace output exist
//! only in builds with the `diagnostics` feature; a plain release build
//! logs info and above whatever the filter asks for.
//!
//! Lines go to stderr from a thread of their own ("victory-log"), so a
//! thread that logs does not wait for the console or pipe. When the queue
//! is full, info and lower lines are dropped (a note says how many);
//! warnings and errors wait for room. [`flush`] writes out what is
//! queued: the panic hook, the crash reports and the process's ends call
//! it. `VICTORY_LOG_BLOCKING=1` writes each line from the thread that logs
//! it, as before.
//!
//! `VICTORY_LOG_FILE=<path>` also writes every line (the same filter, whole
//! lines, without colours) to that file, appended to what it holds. It is
//! written by the same thread as stderr and flushed with it ([`flush`]: at a
//! panic, a crash report and the process's end). For PowerShell 5.1, whose
//! `2>&1 | Tee-Object` cuts each line of a program's stderr at the width of
//! the window (some 250 characters, the fields at the end of a line lost).

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::writer::MakeWriterExt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// Lines the queue holds before info lines are dropped.
const QUEUE: usize = 8192;

/// How long [`flush`] waits for the writer thread (it may have been ended).
const FLUSH_WAIT: Duration = Duration::from_secs(2);

/// Flushes the queued log lines when dropped (at the end of `main`).
#[must_use = "dropping the guard flushes the log; keep it until main returns"]
pub struct LogGuard(());

impl Drop for LogGuard {
    fn drop(&mut self) {
        flush();
    }
}

pub fn init(default_level: &str) -> LogGuard {
    let filter = std::env::var("VICTORY_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(default_level));
    let blocking = std::env::var("VICTORY_LOG_BLOCKING").is_ok_and(|v| v == "1");
    if let Some(path) = std::env::var_os("VICTORY_LOG_FILE").filter(|p| !p.is_empty()) {
        match FileLog::open(std::path::Path::new(&path)) {
            Ok(file) => {
                let _ = FILE.set(file);
            }
            Err(e) => eprintln!(
                "VIctory: VICTORY_LOG_FILE={}: cannot open it ({e}); the log goes to stderr only",
                std::path::Path::new(&path).display()
            ),
        }
    }
    if !blocking {
        start(std::io::stderr);
        // Queued lines come before a panic's message.
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            flush();
            print(info);
        }));
    }
    // Warnings and errors wait for room in the queue; other lines do not.
    let writer = Logs { important: true }
        .with_filter(|meta| *meta.level() <= LevelFilter::WARN)
        .or_else(Logs { important: false });
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_writer(writer),
        )
        .try_init();
    LogGuard(())
}

enum Message {
    Line(Vec<u8>),
    Flush(SyncSender<()>),
}

struct Queue {
    send: SyncSender<Message>,
    thread: std::thread::ThreadId,
}

static QUEUED: OnceLock<Queue> = OnceLock::new();
/// Set once lines are written by the threads that log them.
static DIRECT: AtomicBool = AtomicBool::new(false);
/// Lines dropped since the writer last said so.
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Starts the writer thread, writing to what `out` makes.
fn start<W: Write, F: Fn() -> W + Send + 'static>(out: F) {
    let (send, receive) = std::sync::mpsc::sync_channel(QUEUE);
    let spawned = std::thread::Builder::new()
        .name("victory-log".into())
        .spawn(move || write_queued(&receive, out));
    if let Ok(thread) = spawned {
        let _ = QUEUED.set(Queue {
            send,
            thread: thread.thread().id(),
        });
    }
}

fn write_queued<W: Write>(receive: &Receiver<Message>, out: impl Fn() -> W) {
    const BATCH: usize = 64 * 1024;
    let mut pending = Vec::with_capacity(BATCH);
    let drain = |pending: &mut Vec<u8>| {
        if !pending.is_empty() {
            let mut out = out();
            let _ = out.write_all(pending);
            let _ = out.flush();
            // (The file as stderr: each batch, when the queue is empty or
            // 64 KiB are pending.)
            if let Some(file) = FILE.get() {
                file.write(pending);
                file.flush();
            }
            pending.clear();
        }
    };
    while let Ok(first) = receive.recv() {
        let mut next = Some(first);
        // Everything queued so far goes out in one write.
        while let Some(message) = next {
            match message {
                Message::Line(line) => {
                    let dropped = DROPPED.swap(0, Ordering::Relaxed);
                    if dropped > 0 {
                        let _ = writeln!(
                            pending,
                            "[victory-log] {dropped} log lines dropped (queue full)"
                        );
                    }
                    pending.extend_from_slice(&line);
                    if pending.len() >= BATCH {
                        drain(&mut pending);
                    }
                }
                Message::Flush(done) => {
                    drain(&mut pending);
                    let _ = done.send(());
                }
            }
            next = receive.try_recv().ok();
        }
        drain(&mut pending);
    }
}

/// Writes out every line queued so far (waiting at most a couple of
/// seconds: the writer may have been ended), then flushes stderr. For any
/// thread, panic hooks and exception handlers too.
pub fn flush() {
    if let Some(queue) = QUEUED.get()
        && !DIRECT.load(Ordering::SeqCst)
        && std::thread::current().id() != queue.thread
    {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        let deadline = Instant::now() + FLUSH_WAIT;
        let mut message = Message::Flush(done);
        loop {
            match queue.send.try_send(message) {
                Ok(()) => {
                    let _ = wait.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                    break;
                }
                Err(TrySendError::Full(m)) if Instant::now() < deadline => {
                    message = m;
                    std::thread::yield_now();
                }
                Err(_) => break,
            }
        }
    }
    let _ = std::io::stderr().flush();
    if let Some(file) = FILE.get() {
        file.flush();
    }
}

/// The file `VICTORY_LOG_FILE` names, once opened.
static FILE: OnceLock<FileLog> = OnceLock::new();

/// A log file: lines appended without their colours, through a buffer that
/// [`flush`] empties.
struct FileLog(std::sync::Mutex<std::io::BufWriter<std::fs::File>>);

impl FileLog {
    fn open(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self(std::sync::Mutex::new(std::io::BufWriter::with_capacity(256 * 1024, file))))
    }

    fn write(&self, bytes: &[u8]) {
        let plain = without_colours(bytes);
        let mut file = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = file.write_all(&plain);
    }

    fn flush(&self) {
        let mut file = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = file.flush();
    }
}

/// `bytes` without the terminal's colour sequences (ESC `[` ... a letter).
fn without_colours(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Flushes, then has every later line written by the thread that logs it:
/// for the process's end, which ends the other threads (the writer too).
pub fn write_directly() {
    flush();
    DIRECT.store(true, Ordering::SeqCst);
    // A line a thread queued while this one switched.
    DIRECT.store(false, Ordering::SeqCst);
    flush();
    DIRECT.store(true, Ordering::SeqCst);
}

/// Makes the writer the fmt layer uses for one line: queued, or straight
/// to stderr.
#[derive(Clone, Copy)]
struct Logs {
    important: bool,
}

enum LogWriter {
    Direct(std::io::Stderr),
    Queued { important: bool },
}

impl<'a> MakeWriter<'a> for Logs {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> LogWriter {
        if QUEUED.get().is_none() || DIRECT.load(Ordering::Relaxed) {
            LogWriter::Direct(std::io::stderr())
        } else {
            LogWriter::Queued {
                important: self.important,
            }
        }
    }
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            LogWriter::Direct(e) => {
                // (Flushed at once: written so at the process's end, which
                // may not come back to flush it.)
                if let Some(file) = FILE.get() {
                    file.write(buf);
                    file.flush();
                }
                e.write_all(buf).map(|()| buf.len())
            }
            LogWriter::Queued { important } => {
                if let Some(queue) = QUEUED.get() {
                    queue_line(queue, buf.to_vec(), *important);
                }
                Ok(buf.len())
            }
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        // The fmt layer writes a whole line at once: one message per line.
        self.write(buf).map(|_| ())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            LogWriter::Direct(e) => e.flush(),
            LogWriter::Queued { .. } => Ok(()),
        }
    }
}

fn queue_line(queue: &Queue, line: Vec<u8>, important: bool) {
    // The writer thread must not wait for itself.
    let wait = important && std::thread::current().id() != queue.thread;
    match queue.send.try_send(Message::Line(line)) {
        Ok(()) => {}
        Err(TrySendError::Full(message)) if wait => {
            let _ = queue.send.send(message);
        }
        Err(TrySendError::Full(_)) => {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A shared buffer standing in for stderr.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn colours_are_left_out_of_the_file() {
        let line = b"\x1b[2m2026-11-28T18:29:11Z\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mvictory_gpu::resource\x1b[0m\x1b[2m:\x1b[0m a line \x1b[3mview\x1b[0m\x1b[2m=\x1b[0m0x1\n";
        assert_eq!(
            String::from_utf8(without_colours(line)).unwrap(),
            "2026-11-28T18:29:11Z  INFO victory_gpu::resource: a line view=0x1\n"
        );
        assert_eq!(without_colours(b"plain [ text ]\n"), b"plain [ text ]\n");
        // A sequence cut at the end is dropped, not panicked on.
        assert_eq!(without_colours(b"end \x1b[3"), b"end ");
    }

    /// Lines longer than a console's width arrive whole, appended to what
    /// the file held, after a flush.
    #[test]
    fn the_file_gets_whole_lines_appended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("victory.log");
        std::fs::write(&path, "an earlier run\n").unwrap();
        let file = FileLog::open(&path).unwrap();
        let long = format!("\x1b[32m INFO\x1b[0m {} the end\n", "field=value ".repeat(60));
        file.write(long.as_bytes());
        file.write(b"second\n");
        file.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "an earlier run");
        assert!(lines[1].len() > 700 && lines[1].starts_with(" INFO field=value") && lines[1].ends_with("the end"));
        assert_eq!(lines[2], "second");
        drop(file);
        // Opened again (the next run): appended too.
        let again = FileLog::open(&path).unwrap();
        again.write(b"third\n");
        again.flush();
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("second\nthird\n"));
    }

    /// One queue per process, so one test covers ordering, flush and the
    /// switch to direct writes.
    #[test]
    fn lines_keep_their_order_and_flush_writes_them_all() {
        let out = Captured::default();
        let into = out.clone();
        // `VICTORY_LOG_FILE`'s file too.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queued.log");
        assert!(FILE.set(FileLog::open(&path).unwrap()).is_ok());
        start(move || into.clone());
        let threads: Vec<_> = (0..4)
            .map(|t| {
                std::thread::spawn(move || {
                    let logs = Logs { important: true };
                    for i in 0..5000 {
                        // Important lines are never dropped: all arrive.
                        let mut w = logs.make_writer();
                        w.write_all(format!("t{t} {i}\n").as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        flush();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 20_000);
        for t in 0..4 {
            let prefix = format!("t{t} ");
            let mine: Vec<usize> = lines
                .iter()
                .filter_map(|l| l.strip_prefix(prefix.as_str()))
                .map(|n| n.parse().unwrap())
                .collect();
            assert_eq!(mine, (0..5000).collect::<Vec<_>>(), "thread {t} order");
        }
        // The file holds the same lines, in the same order, once flushed.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        write_directly();
        let mut direct = Logs { important: false }.make_writer();
        assert!(matches!(direct, LogWriter::Direct(_)));
        // Written directly: in the file at once.
        direct.write_all(b"\x1b[1mdirect\x1b[0m\n").unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("\ndirect\n"));
    }
}
