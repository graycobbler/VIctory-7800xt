//! What follows a submission sent ahead, on a thread of its own
//! ("victory-send-tail"), not on the submitting thread
//! (`VICTORY_SEND_TAIL=1`; off; only with [`relay`]).
//!
//! Without it the submitting thread holds the submission lock from the
//! preparation of a submission until, after `ExecuteCommandLists` and the
//! flight noted in the line, it has done the waits its send asks for
//! (bottom-of-pipe writes with `VICTORY_LATE_WAIT_WRITES=0`, structures'
//! sizes with `VICTORY_BVH_SIZES_WAIT=1`, [`late_most`] lists in the air)
//! and reset the landed lists ([`land`]). With it the lock covers
//! preparation, the send and the noting only (so the order of sends and of
//! flights in the line is what it was), and the rest is a job numbered by a
//! ticket taken under the lock, done by this module's thread in ticket
//! order. The next submission (or settle) waits at its start, under the
//! lock, until every job with a wait in it is done ([`barrier`]): what it
//! prepares sees title memory and the line as it did when the sender did
//! those waits itself. The list resets are not waited for.
//!
//! With the relay those waits take no lock of ours: they look at the line
//! until the thread that lands flights has landed them. Without the relay a
//! settle copies back on the submitting thread, under the lock, beside
//! preparation that reads the same copies: that stays where it is.
//!
//! The present stays on the submitting thread: `Present` puts the flip on
//! the queue where it is called, so it must follow the copy to the back
//! buffer and precede the next submission's lists, and the next present's
//! `GetCurrentBackBufferIndex` must follow it. Done here it would either
//! go to the queue behind the next submission (a frame shown a submission
//! later) or the next send would wait for it, which is the wait it was to
//! save.

use super::*;

/// Whether the switch is on (and the relay with it).
pub(super) fn on() -> bool {
    crate::toggled!("VICTORY_SEND_TAIL", off) && relay()
}

/// What the tail of a send waits for, as the sender did before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wait {
    /// Until nothing is in the air ([`Host::settle`] with the relay), for
    /// the reason `WHY_..`.
    Settle(usize),
    /// Until fewer than [`late_most`] lists are in the air.
    Fewer,
}

/// The wait of a send, under the same conditions as `Host::send_late`'s:
/// bottom-of-pipe writes to tell at once (`writes`), sizes asked
/// (`sizes`), the most lists in the air (`most`, with `exact` the relay's
/// second stage).
pub(super) fn wait_for(writes: bool, sizes: bool, most: bool, exact: bool) -> Option<Wait> {
    if writes {
        Some(Wait::Settle(WHY_WRITES))
    } else if sizes {
        Some(Wait::Settle(WHY_READ))
    } else if most && exact {
        Some(Wait::Fewer)
    } else if most {
        Some(Wait::Settle(WHY_MOST))
    } else {
        None
    }
}

/// Jobs in the order of their tickets, and how far they are done.
pub(super) struct Order<T> {
    state: Mutex<State<T>>,
    moved: std::sync::Condvar,
}

struct State<T> {
    /// The last ticket given out.
    issued: u64,
    /// The last ticket whose job is done (jobs finish in ticket order).
    done: u64,
    /// The last ticket whose job the next submission must wait for.
    required: u64,
    jobs: std::collections::VecDeque<(u64, T)>,
}

impl<T> Order<T> {
    pub(super) const fn new() -> Self {
        Order {
            state: Mutex::new(State { issued: 0, done: 0, required: 0, jobs: std::collections::VecDeque::new() }),
            moved: std::sync::Condvar::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Gives `job` the next ticket; with `required` the next [`Order::barrier`]
    /// waits for it. Called under the submission lock: tickets follow the
    /// order of the sends.
    pub(super) fn issue(&self, job: T, required: bool) -> u64 {
        let mut state = self.state();
        state.issued += 1;
        let ticket = state.issued;
        if required {
            state.required = ticket;
        }
        state.jobs.push_back((ticket, job));
        drop(state);
        self.moved.notify_all();
        ticket
    }

    /// The first job not taken, waiting for one.
    pub(super) fn take(&self) -> (u64, T) {
        let mut state = self.state();
        loop {
            if let Some(job) = state.jobs.pop_front() {
                return job;
            }
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The job of `ticket` is done; the one before it was.
    pub(super) fn finish(&self, ticket: u64) {
        let mut state = self.state();
        debug_assert_eq!(ticket, state.done + 1, "send tails finish in ticket order");
        state.done = state.done.max(ticket);
        drop(state);
        self.moved.notify_all();
    }

    /// Whether nothing the next submission must wait for is left.
    pub(super) fn clear(&self) -> bool {
        let state = self.state();
        state.done >= state.required
    }

    /// Waits until every required job is done; whether it had to.
    pub(super) fn barrier(&self) -> bool {
        let mut state = self.state();
        if state.done >= state.required {
            return false;
        }
        while state.done < state.required {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        true
    }
}

/// The tails of sends, for this module's thread.
pub(super) static TAILS: Order<Option<Wait>> = Order::new();

/// Since the last frame line: tails handed over, of them with a wait,
/// barriers that waited, microseconds they waited, microseconds the thread
/// waited in tails.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Starts the thread, once; whether there is one.
pub(super) fn started() -> bool {
    static MADE: OnceLock<bool> = OnceLock::new();
    *MADE.get_or_init(|| {
        let made = std::thread::Builder::new().name("victory-send-tail".into()).spawn(worker).is_ok();
        if made {
            tracing::info!("what follows a send is done by a thread of its own (VICTORY_SEND_TAIL=1)");
        } else {
            tracing::warn!("no thread for what follows a send (VICTORY_SEND_TAIL=1): the submitting thread does it");
        }
        made
    })
}

/// The thread: each tail in ticket order. It takes neither the submission
/// lock nor a pool of workers: its waits are on the line (the relay's
/// thread lands flights without the submission lock), and the list resets
/// come after the ticket is finished, so a barrier never waits on them.
fn worker() {
    loop {
        let (ticket, wait) = TAILS.take();
        STATS[0].fetch_add(1, Ordering::Relaxed);
        let mut span = crate::timeline::span(if wait.is_some() {
            "send tail: waiting as the send did"
        } else {
            "send tail"
        });
        if let Some(wait) = wait {
            STATS[1].fetch_add(1, Ordering::Relaxed);
            let began = std::time::Instant::now();
            let _ = std::panic::catch_unwind(|| match wait {
                Wait::Settle(why) => relay_wait_by(why, |line| line.line.is_empty() && !line.settling, false),
                Wait::Fewer => relay_wait_by(WHY_MOST, |line| line.lists < late_most(), false),
            });
            STATS[4].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        TAILS.finish(ticket);
        span.next("send tail: landed lists reset and given back");
        // As the sender did: on the reset thread, unless there is none.
        if !(reset_aside() && land_aside()) {
            let _ = std::panic::catch_unwind(land);
        }
        span.end();
    }
}

/// At the start of a submission or a settle, under the submission lock:
/// waits for the tails with a wait in them ([`TAILS`]). Counted as the
/// submitting thread standing for the card, as the waits were.
pub(super) fn barrier() {
    if !on() || TAILS.clear() {
        return;
    }
    let began = std::time::Instant::now();
    let _span = crate::timeline::span("waiting for the send tail before");
    let was_working = working(false);
    let waited = TAILS.barrier();
    stood(began);
    working(was_working);
    if waited {
        STATS[2].fetch_add(1, Ordering::Relaxed);
        STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

/// For the frame line.
pub(super) fn line(frames: f64) {
    if !on() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "send tails per frame (VICTORY_SEND_TAIL=1): {:.1} on their own thread, {:.1} with a wait ({:.2} ms waited there); \
         the submitting thread waited for them at {:.1} barriers, {:.2} ms",
        s[0],
        s[1],
        s[4] / 1000.0,
        s[2],
        s[3] / 1000.0,
    );
}

#[cfg(test)]
mod tests {
    use super::{Order, Wait, wait_for, WHY_MOST, WHY_READ, WHY_WRITES};
    use std::sync::Arc;
    use std::time::Duration;

    /// The waits are those `send_late` did, in its order of precedence.
    #[test]
    fn waits_are_the_senders() {
        assert_eq!(wait_for(true, true, true, true), Some(Wait::Settle(WHY_WRITES)));
        assert_eq!(wait_for(false, true, true, true), Some(Wait::Settle(WHY_READ)));
        assert_eq!(wait_for(false, false, true, true), Some(Wait::Fewer));
        assert_eq!(wait_for(false, false, true, false), Some(Wait::Settle(WHY_MOST)));
        assert_eq!(wait_for(false, false, false, true), None);
    }

    /// Tickets follow the order of issue, and jobs are taken in it.
    #[test]
    fn jobs_are_taken_in_ticket_order() {
        let order = Order::new();
        assert_eq!(order.issue('a', false), 1);
        assert_eq!(order.issue('b', true), 2);
        assert_eq!(order.issue('c', false), 3);
        assert_eq!(order.take(), (1, 'a'));
        assert_eq!(order.take(), (2, 'b'));
        assert_eq!(order.take(), (3, 'c'));
    }

    /// Tails without a wait never hold the next submission; one with a
    /// wait does until it is finished, and the tails behind it then do not.
    #[test]
    fn the_barrier_waits_only_for_required_tails() {
        let order = Order::new();
        assert!(order.clear());
        assert!(!order.barrier());
        order.issue((), false);
        assert!(order.clear(), "a tail without a wait is not waited for");
        order.issue((), true);
        order.issue((), false);
        assert!(!order.clear());
        order.finish(1);
        assert!(!order.clear(), "the required tail is not done yet");
        order.finish(2);
        assert!(order.clear(), "the tail behind the required one is not waited for");
        assert!(!order.barrier());
        order.finish(3);
        assert!(order.clear());
    }

    /// A barrier taken while a required tail runs returns once the tail's
    /// thread finishes it, and not before.
    #[test]
    fn the_barrier_returns_when_the_tail_is_finished() {
        let order: Arc<Order<u32>> = Arc::new(Order::new());
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        order.issue(7, true);
        let worker = {
            let (order, finished) = (order.clone(), finished.clone());
            std::thread::spawn(move || {
                let (ticket, job) = order.take();
                assert_eq!((ticket, job), (1, 7));
                std::thread::sleep(Duration::from_millis(30));
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
                order.finish(ticket);
            })
        };
        assert!(order.barrier(), "the barrier had to wait");
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst), "not before the tail finished");
        worker.join().unwrap();
    }

    /// Senders under one lock (the submission lock) and one thread doing
    /// the tails: every sender's barrier has seen the tails of all required
    /// sends before it finished, and the thread did them in send order.
    #[test]
    fn sends_tails_and_barriers_keep_their_order() {
        let order: Arc<Order<u64>> = Arc::new(Order::new());
        let lock = Arc::new(std::sync::Mutex::new(0u64));
        let done = Arc::new(std::sync::Mutex::new(Vec::new()));
        const SENDS: u64 = 400;
        let worker = {
            let (order, done) = (order.clone(), done.clone());
            std::thread::spawn(move || {
                for _ in 0..SENDS {
                    let (ticket, sent) = order.take();
                    assert_eq!(ticket, sent);
                    if sent % 3 == 0 {
                        std::thread::yield_now();
                    }
                    done.lock().unwrap().push(sent);
                    order.finish(ticket);
                }
            })
        };
        let senders: Vec<_> = (0..4)
            .map(|_| {
                let (order, lock, done) = (order.clone(), lock.clone(), done.clone());
                std::thread::spawn(move || {
                    for _ in 0..SENDS / 4 {
                        let mut sent = lock.lock().unwrap();
                        order.barrier();
                        // Every required send before this one is done.
                        let finished = done.lock().unwrap().clone();
                        for n in 1..=*sent {
                            if n % 2 == 0 {
                                assert!(finished.contains(&n), "send {n} required and not done before {}", *sent + 1);
                            }
                        }
                        *sent += 1;
                        let ticket = order.issue(*sent, *sent % 2 == 0);
                        assert_eq!(ticket, *sent, "tickets follow the order of sends");
                    }
                })
            })
            .collect();
        for sender in senders {
            sender.join().unwrap();
        }
        worker.join().unwrap();
        let finished = done.lock().unwrap().clone();
        assert_eq!(finished, (1..=SENDS).collect::<Vec<_>>());
    }
}
