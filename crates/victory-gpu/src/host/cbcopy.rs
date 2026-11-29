//! A table's constant buffer read by the card out of the host copy of its
//! memory, at the draw, instead of a fill of upload memory on the CPU at
//! submission (`VICTORY_CB_FROM_COPY=1`, off by default; A/B-able; needs
//! renderer port 5, `VICTORY_PORT_CBV=1`, whose shaders read constant
//! buffers as raw bytes through the twin of their slot).
//!
//! Why: in the crowd (run crowd4) every remaining "waiting for flights
//! before: title memory read" (2-8 ms a frame) was a fill of a constant
//! buffer's slot: 60-170 fills a wait, all their bytes under flights'
//! declared writes, in host copies in the card's memory that shaders (and
//! copies at their place) write, small ranges written each frame. The wait
//! was for nearly the whole queue (the flight needed about the 15th of 17).
//! `VICTORY_CARD_STEPS` refused them: a copy at its place in a list writes
//! what they read ([`super::card_steps`], `BEHIND_PLACED`), so bytes read in
//! front of all the lists would be older than the console's.
//!
//! What is done instead: where the constant buffer's memory lies wholly in a
//! host copy that is not title memory in place, that shaders have been
//! declared to write, and whose offset is on 16 bytes, the twin of the slot
//! is a raw view of the host copy itself ([`HostHeap::constant_raw_at`], as
//! renderer port 5 does for title memory in place), the list brings that
//! range of the copy up to date at submission (a refresh, as every buffer
//! view of a table has), and no fill is done ([`Step::CardRead`]).
//!
//! Why that is the value the console reads. On the console the card reads
//! the constants when the draw runs, out of the one memory. Here the draw
//! reads the host copy when it runs, and the host copy then holds:
//! - what every flight ahead of it wrote there through this host copy
//!   (shaders, copies at their place, copies done on the card), as they ran
//!   on the card ahead of it, in order, whether or not they have landed;
//! - what the lists of the same submission ahead of the draw wrote there,
//!   at their place (a copy at its place behind the draw writes after it,
//!   as on the console: the refusal of `card_steps` is about bytes read in
//!   front of all the lists, which this is not);
//! - what the title's CPU wrote before it submitted: the refresh puts it in,
//!   beside what flights in the air write there (`Shadow::merge_under_writes`
//!   with the relay's second stage; otherwise the submission waits for them,
//!   `stale_under_flights`), exactly as for any buffer view of the copy.
//!
//! What it does not hold: what a flight in the air writes there other than
//! through this host copy, which reaches title memory only when the flight
//! lands (a texture read back into it, shaders writing it through another
//! host copy of the same memory). For those the submission still waits, as
//! the fill did ([`blocked`]): until they have landed; the refresh then
//! finds their bytes in title memory. Bottom-of-pipe values are not waited
//! for, by the fill either.
//!
//! No write is lost: nothing is written by this. The host copy is only
//! read; what shaders wrote to it still goes back to title memory as it
//! did, and fills that are not done so (later submissions, other memory)
//! read title memory after it landed, as before. See the model test
//! (`cbcopy::tests`).
//!
//! What is left as it was: constant buffers in memory no host copy holds,
//! or one shaders never wrote (their fills never wait; [`all`] takes those
//! too, for the submitting thread's time), or not on 16 bytes;
//! root constant buffers (`VICTORY_PORT_CBV` binds those as root SRVs where
//! they are in place, and copies the rest).

use super::*;
use crate::shadow::Shadow;
use std::sync::Arc;

/// `VICTORY_CB_FROM_COPY` (off; A/B-able), with renderer port 5 on.
pub(crate) fn on() -> bool {
    crate::port_cbv::on() && crate::toggled!("VICTORY_CB_FROM_COPY", off)
}

/// The host copy whose bytes a table's constant buffer of `size` bytes at
/// `address` is read out of on the card, if it is to be ([`on`]; see the
/// file).
pub(crate) fn copy_for(address: u64, size: u32) -> Option<Arc<Shadow>> {
    if size == 0 || !on() {
        return None;
    }
    let shadow = crate::shadow::peek(address, u64::from(size))?;
    let fits = shadow.offset_in(address).is_some() && shadow.left(address) >= u64::from(size);
    let written = shadow.written() || all();
    (fits && written && !shadow.in_place() && crate::port_cbv::raw_ok(shadow.offset(address))).then_some(shadow)
}

/// `VICTORY_CB_FROM_COPY_ALL` (off; A/B-able; with [`on`]): constant buffers
/// in host copies shaders never wrote too. Their fills never wait; this is
/// for the submitting thread's time: a refresh (noted once per range, the
/// pages the title wrote sent up) in place of a copy of the bytes on the CPU
/// at every submission.
fn all() -> bool {
    crate::toggled!("VICTORY_CB_FROM_COPY_ALL", off)
}

impl HostList {
    /// The slot of a table's constant buffer of `len` bytes at `address`
    /// shows those bytes of `shadow`'s buffer (made by the caller): the
    /// range is brought up to date at submission, and nothing is filled.
    pub(crate) fn constants_from_copy(&self, shadow: &Arc<Shadow>, address: usize, len: usize) {
        used();
        shadow.refresh(self, address as u64, len as u64);
        self.deferred().copies.push(Step::CardRead(shadow.clone(), address, len));
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// Since the last frame line: constant buffers read out of their host copy,
/// their bytes; submissions that waited for flights because one of them lies
/// under a write in the air that is not through its host copy.
static STATS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// What flights in the air (and those being landed) are declared to write,
/// as `line.written` is: (from, to, the host copy it is written through by
/// address; 0: none, a texture read back), in the order added. Kept beside
/// the line, under its lock, once a [`Step::CardRead`] has been made
/// ([`USED`]); before that it is not known ([`KNOWN`]).
static THROUGH: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());
static USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether [`THROUGH`] holds everything in the air: from the first time the
/// line was rebuilt after [`USED`].
static KNOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A flight joins the line (under the line's lock, as `written` grows).
pub(super) fn flight_added(back: &[Declared], texture_backs: &[(usize, usize)]) {
    if !USED.load(Ordering::Relaxed) {
        return;
    }
    let mut through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    add(&mut through, back, texture_backs);
}

fn add(through: &mut Vec<(usize, usize, usize)>, back: &[Declared], texture_backs: &[(usize, usize)]) {
    for (shadow, ranges) in back {
        let id = Arc::as_ptr(shadow) as usize;
        through.extend(ranges.iter().filter(|r| r.0 < r.1).map(|&(from, to)| (from, to, id)));
    }
    through.extend(texture_backs.iter().filter(|r| r.0 < r.1).map(|&(from, to)| (from, to, 0)));
}

/// The line was rebuilt from the flights still in it (under its lock, as
/// `written` is), or emptied.
pub(super) fn line_rebuilt(items: &[Late]) {
    if !USED.load(Ordering::Relaxed) {
        return;
    }
    let mut through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    through.clear();
    for item in items {
        if let Late::Run(flight) = item {
            add(&mut through, &flight.back, &flight.texture_back_ranges);
        }
    }
    KNOWN.store(true, Ordering::Release);
}

/// Whether what flights in the air write over `[from, to)` may not all be in
/// `shadow` when the card reads it there (`through` as [`THROUGH`]).
fn foreign(through: &[(usize, usize, usize)], shadow: usize, from: usize, to: usize) -> bool {
    through.iter().any(|&(a, b, id)| a < to && from < b && id != shadow)
}

/// Whether a [`Step::CardRead`] of `[src, src + len)` out of `shadow` waits
/// for flights that write `written`: only for writes that do not go through
/// that host copy (see the file), or when those are not known.
pub(super) fn blocked(written: &[(usize, usize)], shadow: &Arc<Shadow>, src: usize, len: usize) -> bool {
    if !touches(written, src, src + len) {
        return false;
    }
    let known = KNOWN.load(Ordering::Acquire);
    let through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    blocked_in(written, known.then_some(&through[..]), Arc::as_ptr(shadow) as usize, src, len)
}

/// [`blocked`] against `through` (`None`: not known).
fn blocked_in(written: &[(usize, usize)], through: Option<&[(usize, usize, usize)]>, shadow: usize, src: usize, len: usize) -> bool {
    touches(written, src, src + len) && through.is_none_or(|t| foreign(t, shadow, src, src + len))
}

/// A submission waits for flights because of [`blocked`].
pub(super) fn waited() {
    STATS[2].fetch_add(1, Ordering::Relaxed);
}

/// A [`Step::CardRead`] is made (from the draw, before its list can be
/// submitted): [`THROUGH`] is kept from now on, and known from the next
/// rebuild of the line.
fn used() {
    USED.store(true, Ordering::Relaxed);
}

/// For the frame line.
pub(super) fn log(frames: f64) {
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if on() || s.iter().any(|&v| v > 0.0) {
        tracing::info!(
            "constant buffers read by the card out of their host copy, per frame (VICTORY_CB_FROM_COPY={}): {:.0}, {:.1} KB not \
             filled on the CPU; {:.2} submissions waited for flights that write one of them not through that copy",
            u8::from(on()),
            s[0],
            s[1] / 1024.0,
            s[2],
        );
    }
}

#[cfg(test)]
mod tests;
