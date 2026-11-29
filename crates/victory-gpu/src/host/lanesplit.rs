//! The submitting thread's "worked" (`queue::behind`'s line), by step
//! (diagnostics build): what of a frame the thread that prepares and sends
//! submissions (`victory-submit`, the lane) spends where, and how much of
//! it is waiting for the card's landings rather than work.
//!
//! "Worked" there is the wall time the lane spends doing jobs: it holds the
//! waits for landings a job does inside it (before the preparing, inside it,
//! after the send) as well as the work. Only what the lane thread itself
//! does is counted here, so the sums compare with that line; the same steps
//! done by a title's thread (a submission it waits for) are left out.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// The submission lock and the send tails' barrier.
pub(super) const LOCK: usize = 0;
/// Planning the steps done on the card (`card_steps`).
pub(super) const CARD_STEPS: usize = 1;
/// Waits for flights before the preparing, the heaps' sync begun.
pub(super) const BEFORE: usize = 2;
/// The sweep (once a second) and what is around it.
pub(super) const SWEEP: usize = 3;
/// The preparing itself: from the asking to the lists ready, less the
/// waits for landings inside it.
pub(super) const PREPARING: usize = 4;
/// The wait for fewer lists in the air done at the send
/// (`VICTORY_MOST_AT_SEND`).
pub(super) const AT_SEND: usize = 5;
/// `ExecuteCommandLists` and the signal behind them.
pub(super) const SENDING: usize = 6;
/// What is noted after the send: the ranges that come back, the flight put
/// in the line.
pub(super) const NOTING: usize = 7;
/// The waits after the send (bottom-of-pipe writes told, sizes read, the
/// most lists in the air), or handing them to the send tail.
pub(super) const AFTER: usize = 8;
/// Landed lists reset on this thread (without `VICTORY_RESET_ASIDE`).
pub(super) const LAND: usize = 9;
/// Cutting a submission at its steps on the card.
pub(super) const CUT: usize = 10;
/// Waits for landings inside the preparing (title memory under flights'
/// writes, the card's results running low).
pub(super) const IN_PREP: usize = 11;
const PARTS: usize = 12;

static NS: [AtomicU64; PARTS] = [const { AtomicU64::new(0) }; PARTS];
/// Waits for landings by the lane, by their `WHY_` (microseconds), and how many.
static WAITS: [[AtomicU64; 2]; 11] = [const { [const { AtomicU64::new(0) }; 2] }; 11];
/// Submissions the lane sent, their lists, the parts joined in them.
static SENT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Whether this is the lane's thread.
fn here() -> bool {
    crate::queue::on_lane()
}

/// A step of the lane, from `since` to now.
pub(super) fn add(part: usize, since: Instant) {
    if here() {
        NS[part].fetch_add(since.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// A step of the lane of `ns` nanoseconds.
pub(super) fn add_ns(part: usize, ns: u64) {
    if here() {
        NS[part].fetch_add(ns, Relaxed);
    }
}

/// A wait for landings of `us` microseconds for the reason `why`.
pub(super) fn waited(why: usize, us: u64) {
    if here() {
        let w = &WAITS[why.min(10)];
        w[0].fetch_add(us, Relaxed);
        w[1].fetch_add(1, Relaxed);
    }
}

/// A submission of `lists` lists in `parts` parts sent by the lane.
pub(super) fn sent(lists: usize, parts: usize) {
    if here() {
        SENT[0].fetch_add(1, Relaxed);
        SENT[1].fetch_add(lists as u64, Relaxed);
        SENT[2].fetch_add(parts as u64, Relaxed);
    }
}

/// For the frame line.
pub(super) fn line(frames: f64) {
    let ms: Vec<f64> = NS.iter().map(|n| n.swap(0, Relaxed) as f64 / 1e6 / frames).collect();
    let sent: Vec<f64> = SENT.iter().map(|n| n.swap(0, Relaxed) as f64 / frames).collect();
    if sent[0] == 0.0 && ms.iter().all(|&m| m == 0.0) {
        return;
    }
    let mut waits = String::new();
    let mut waited = 0.0;
    for (why, w) in WAITS.iter().enumerate() {
        let (us, n) = (w[0].swap(0, Relaxed) as f64, w[1].swap(0, Relaxed) as f64);
        if n > 0.0 {
            let m = us / 1e3 / frames;
            waited += m;
            waits.push_str(&format!(" {}: {m:.2} ms in {:.1},", why_name(why), n / frames));
        }
    }
    let work = ms[LOCK] + ms[CARD_STEPS] + ms[SWEEP] + ms[PREPARING] + ms[SENDING] + ms[NOTING] + ms[CUT];
    tracing::info!(
        "the submitting thread's worked by step per frame: {:.1} submissions sent ({:.0} lists, {:.1} parts); {:.1} ms lock and \
         send tails' barrier, {:.1} planning card steps, {:.1} cutting at them, {:.1} waiting for flights before, {:.1} sweep, \
         {:.1} preparing (less {:.1} waited inside it), {:.1} waiting at the send (VICTORY_MOST_AT_SEND), {:.1} sending, \
         {:.1} noting the flight, {:.1} waiting after the send, {:.1} resetting landed lists; work {:.1} ms, waits for \
         landings {:.1} ms:{}",
        sent[0],
        sent[1],
        sent[2],
        ms[LOCK],
        ms[CARD_STEPS],
        ms[CUT],
        ms[BEFORE],
        ms[SWEEP],
        ms[PREPARING],
        ms[IN_PREP],
        ms[AT_SEND],
        ms[SENDING],
        ms[NOTING],
        ms[AFTER],
        ms[LAND],
        work,
        waited,
        waits.trim_end_matches(','),
    );
}

fn why_name(why: usize) -> &'static str {
    match why {
        super::WHY_SYNC => "everything",
        super::WHY_VALUE => "a value",
        super::WHY_STALE => "title memory under flights",
        super::WHY_READ => "title memory read",
        super::WHY_MOST => "lists in the air",
        super::WHY_WRITES => "bottom-of-pipe writes",
        super::WHY_FENCE => "a fence",
        _ => "other",
    }
}
