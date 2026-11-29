use super::{capped, cut_at};
use crate::host::{HostList, host, join_ranges, landable, touches};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

/// The relay's batch ends behind the flight wanted and what follows it;
/// with none wanted, or the one wanted not run yet, all that can land.
#[test]
fn the_batch_ends_behind_the_flight_wanted() {
    let line = [Some(5), None, Some(6), None, None, Some(7), Some(8)];
    assert_eq!(capped(&line, 7, 0), 7);
    assert_eq!(capped(&line, 7, 5), 2);
    assert_eq!(capped(&line, 7, 6), 5);
    assert_eq!(capped(&line, 7, 7), 6);
    assert_eq!(capped(&line, 7, 8), 7);
    // Not run yet (beyond the `n` that can land): what can.
    assert_eq!(capped(&line, 5, 7), 5);
    assert_eq!(capped(&line, 0, 5), 0);
    // Landed already: the first flight is past it.
    assert_eq!(capped(&line[2..], 5, 5), 3);
}

/// On host lists: the cut is in front of the first list a flight's writes
/// stop, and nowhere if that is the first, if none is, or if a step behind
/// it may write anywhere.
#[test]
fn the_cut_is_in_front_of_the_first_list_that_waits() {
    let Some(host) = host() else {
        return; // no host GPU
    };
    let memory = vec![0u8; 1 << 16];
    let a = memory.as_ptr() as usize;
    let mut upload = vec![0u8; 4096];
    let to = upload.as_mut_ptr();
    let written = [(a + 0x8000, a + 0x9000)];
    let lists: Vec<HostList> = (0..4).map(|_| host.new_list().unwrap()).collect();
    for (list, at) in lists.iter().zip([0x100, 0x200, 0x8100, 0x300]) {
        list.defer_fill(to, (a + at) as *const u8, 64);
        list.close();
    }
    let runs: Vec<&HostList> = lists.iter().collect();
    assert_eq!(cut_at(&written, &[], &runs, false), Some(2));
    assert_eq!(
        cut_at(&written, &[], &runs[2..], false),
        None,
        "the first list waits"
    );
    assert_eq!(
        cut_at(&written, &[], &runs[..2], false),
        None,
        "no list waits"
    );
    assert_eq!(cut_at(&[], &[], &runs, false), None, "nothing in the air");
    // A copy behind the cut into title memory no host copy holds in place:
    // still cut.
    lists[3].defer_copy((a + 0x400) as *mut u8, (a + 0x500) as *const u8, 16);
    assert_eq!(cut_at(&written, &[], &runs, false), Some(2));
    // A step of ours behind it, which may write anywhere: not cut.
    lists[3].defer(|| {});
    assert_eq!(cut_at(&written, &[], &runs, false), None);
    drop(upload);
    drop(memory);
}

/// A list of the model: fills (from, len), then shader writes (to, len,
/// card source).
type List = (Vec<(usize, usize)>, Vec<(usize, usize, usize)>);
/// A flight of the model: its fence, its lists' shader writes with the bytes
/// their fills read, its declared ranges.
type Flight = (
    u64,
    Vec<(Vec<u32>, Vec<(usize, usize, usize)>)>,
    Vec<(usize, usize)>,
);

struct State {
    title: Vec<u32>,
    card: Vec<u32>,
    /// Sent, not run (for the card); in the air, not landed (for the relay).
    to_run: VecDeque<Flight>,
    air: VecDeque<Flight>,
    ran: u64,
    /// What flights in the air may write, joined; those being landed count.
    written: Vec<(usize, usize)>,
    want: u64,
    done: bool,
}

/// What a shader writes at `k` of a range, from its list's fills and a
/// dword of the card's copy.
fn value(fills: &[u32], card: u32, k: usize) -> u32 {
    fills.iter().fold(card.wrapping_mul(31) ^ k as u32, |v, f| {
        v.wrapping_mul(7).wrapping_add(*f)
    })
}

/// A model of the lane, the card and the relay, with title memory, the
/// card's copy of it, and flights that write ranges of it on the card and
/// land in order (`landable`, and the real [`capped`]): every fill of upload
/// memory (a read of title memory on the CPU that the card then uses) reads
/// what the title or the last earlier flight wrote there, and title memory
/// ends as if every submission had run alone, one after the other, with the
/// cut (`VICTORY_READ_CUT`: the lists in front go first, the rest waits, by
/// the rule of `cut_at`) and the batches that end at the flight a wait needs
/// (`VICTORY_READ_LAND_FIRST`) as without.
///
/// Both ways: what the title's CPU writes reaches the card through the fills
/// (and from there what the card makes of it), and what the card writes
/// reaches title memory and every later fill. Returns the microseconds the
/// lane waited.
fn run(cut: bool, first: bool, seed: u64, rule: bool) -> u64 {
    const T: usize = 1024; // the title writes [0, T), shaders [T, M)
    const M: usize = 4096;
    const SUBMISSIONS: usize = 160;
    let mut rng = seed;
    let mut next = move |n: usize| {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (rng >> 33) as usize % n
    };
    let mut work: Vec<(Vec<(usize, u32)>, Vec<List>)> = Vec::new();
    for s in 0..SUBMISSIONS {
        let title: Vec<(usize, u32)> = (0..next(6))
            .map(|_| (next(T), (s * 1000 + next(1000)) as u32))
            .collect();
        let lists = (0..1 + next(6))
            .map(|_| {
                let fills = (0..next(4))
                    .map(|_| {
                        let len = 1 + next(16);
                        (
                            if next(2) == 0 {
                                next(T - len)
                            } else {
                                T + next(M - T - len)
                            },
                            len,
                        )
                    })
                    .collect();
                let writes = (0..next(3))
                    .map(|_| {
                        let len = 1 + next(32);
                        (T + next(M - T - len), len, T + next(M - T - 1))
                    })
                    .collect();
                (fills, writes)
            })
            .collect();
        work.push((title, lists));
    }
    // What it must come to: one after the other, every fill of a submission
    // before its shaders (as when it is prepared whole).
    let mut reference = vec![0u32; M];
    let mut wanted_fills = Vec::new();
    for (title, lists) in &work {
        for &(at, v) in title {
            reference[at] = v;
        }
        let fills: Vec<Vec<u32>> = lists
            .iter()
            .map(|(f, _)| {
                f.iter()
                    .flat_map(|&(at, len)| reference[at..at + len].to_vec())
                    .collect()
            })
            .collect();
        for ((_, writes), fills) in lists.iter().zip(&fills) {
            for &(to, len, from) in writes {
                for k in 0..len {
                    reference[to + k] = value(fills, reference[from], k);
                }
            }
        }
        wanted_fills.extend(fills);
    }

    let state = Arc::new((
        Mutex::new(State {
            title: vec![0; M],
            card: vec![0; M],
            to_run: VecDeque::new(),
            air: VecDeque::new(),
            ran: 0,
            written: Vec::new(),
            want: 0,
            done: false,
        }),
        Condvar::new(),
    ));
    let card = {
        let state = state.clone();
        std::thread::spawn(move || {
            let mut seed = seed ^ 0x9e37;
            loop {
                let flight = {
                    let mut s = state.0.lock().unwrap();
                    while s.to_run.is_empty() && !s.done {
                        s = state.1.wait(s).unwrap();
                    }
                    let Some(flight) = s.to_run.pop_front() else {
                        return;
                    };
                    flight
                };
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                std::thread::sleep(std::time::Duration::from_micros(30 + (seed >> 57)));
                let mut s = state.0.lock().unwrap();
                for (fills, writes) in &flight.1 {
                    for &(to, len, from) in writes {
                        for k in 0..len {
                            let v = value(fills, s.card[from], k);
                            s.card[to + k] = v;
                        }
                    }
                }
                s.ran = flight.0;
                drop(s);
                state.1.notify_all();
            }
        })
    };
    let relay = {
        let state = state.clone();
        std::thread::spawn(move || {
            loop {
                let landing: Vec<Flight> = {
                    let mut s = state.0.lock().unwrap();
                    loop {
                        let fences: Vec<Option<u64>> = s.air.iter().map(|f| Some(f.0)).collect();
                        let n = capped(&fences, landable(&fences, s.ran), s.want);
                        if n > 0 {
                            // (`written` stays until they have landed.)
                            break s.air.drain(..n).collect();
                        }
                        if s.done && s.air.is_empty() {
                            return;
                        }
                        s = state.1.wait(s).unwrap();
                    }
                };
                // Landing takes its time, the lock let go: what they declared
                // goes into title memory as the card holds it.
                std::thread::sleep(std::time::Duration::from_micros(40 * landing.len() as u64));
                let mut s = state.0.lock().unwrap();
                for flight in &landing {
                    for &(from, to) in &flight.2 {
                        for at in from..to {
                            s.title[at] = s.card[at];
                        }
                    }
                }
                let mut written = Vec::new();
                join_ranges(&mut written, s.air.iter().flat_map(|f| f.2.iter().copied()));
                s.written = written;
                drop(s);
                state.1.notify_all();
            }
        })
    };
    let reads = |lists: &[List]| -> Vec<(usize, usize)> {
        lists
            .iter()
            .flat_map(|l| l.0.iter().map(|&(at, len)| (at, at + len)))
            .collect()
    };
    let declared = |lists: &[List]| -> Vec<(usize, usize)> {
        let mut d = Vec::new();
        join_ranges(
            &mut d,
            lists
                .iter()
                .flat_map(|l| l.1.iter().map(|&(to, len, _)| (to, to + len))),
        );
        d
    };
    let mut fills_read: Vec<Vec<u32>> = Vec::new();
    let mut number = 0u64;
    let mut waited = 0u64;
    for (title, lists) in &work {
        {
            let mut s = state.0.lock().unwrap();
            for &(at, v) in title {
                s.title[at] = v;
            }
        }
        // The cut, as `cut_at`: in front of the first list stopped, if it is
        // not the first and nothing behind reads what the front declares.
        let parts: Vec<&[List]> = {
            let written = state.0.lock().unwrap().written.clone();
            let stopped = |l: &List| l.0.iter().any(|&(at, len)| touches(&written, at, at + len));
            match lists.iter().position(stopped) {
                Some(b) if cut && b > 0 => {
                    let ahead = declared(&lists[..b]);
                    if rule && reads(&lists[b..]).iter().any(|r| touches(&ahead, r.0, r.1)) {
                        vec![&lists[..]]
                    } else {
                        vec![&lists[..b], &lists[b..]]
                    }
                }
                _ => vec![&lists[..]],
            }
        };
        for part in parts {
            let reading = reads(part);
            let mut s = state.0.lock().unwrap();
            let began = std::time::Instant::now();
            if first {
                // The last flight in the air that may write what is read.
                s.want = s
                    .air
                    .iter()
                    .filter(|f| {
                        reading
                            .iter()
                            .any(|r| f.2.iter().any(|w| w.0 < r.1 && r.0 < w.1))
                    })
                    .map(|f| f.0)
                    .next_back()
                    .unwrap_or(0);
                state.1.notify_all();
            }
            while reading.iter().any(|r| touches(&s.written, r.0, r.1)) {
                s = state.1.wait(s).unwrap();
            }
            s.want = 0;
            waited += began.elapsed().as_micros() as u64;
            // The preparing: the fills read title memory.
            let fills: Vec<Vec<u32>> = part
                .iter()
                .map(|(f, _)| {
                    f.iter()
                        .flat_map(|&(at, len)| s.title[at..at + len].to_vec())
                        .collect()
                })
                .collect();
            fills_read.extend(fills.iter().cloned());
            number += 1;
            let d = declared(part);
            let mut written = std::mem::take(&mut s.written);
            join_ranges(&mut written, d.iter().copied());
            s.written = written;
            s.air.push_back((number, Vec::new(), d.clone()));
            s.to_run.push_back((
                number,
                part.iter()
                    .zip(fills)
                    .map(|(l, f)| (f, l.1.clone()))
                    .collect(),
                d,
            ));
            drop(s);
            state.1.notify_all();
            // Some preparing beside the card.
            std::thread::sleep(std::time::Duration::from_micros(20));
        }
    }
    state.0.lock().unwrap().done = true;
    state.1.notify_all();
    card.join().unwrap();
    relay.join().unwrap();
    let title = state.0.lock().unwrap().title.clone();
    assert_eq!(fills_read.len(), wanted_fills.len());
    for (i, (got, want)) in fills_read.iter().zip(&wanted_fills).enumerate() {
        assert_eq!(
            got, want,
            "fill of list {i} (seed {seed}, cut {cut}, land first {first}) read another value"
        );
    }
    for (at, (got, want)) in title.iter().zip(&reference).enumerate() {
        assert_eq!(
            got, want,
            "title memory at {at} (seed {seed}, cut {cut}, land first {first})"
        );
    }
    waited
}

#[test]
fn no_write_is_lost_with_the_cut_and_the_batches_to_the_flight_wanted() {
    for seed in 1..=6u64 {
        let waits: Vec<u64> = [(false, false), (true, false), (false, true), (true, true)]
            .into_iter()
            .map(|(cut, first)| run(cut, first, seed, true))
            .collect();
        eprintln!("seed {seed}: waited us, off / cut / land first / both: {waits:?}");
    }
}

/// The model sees it when the rule is left out: cut although a list behind
/// reads what the lists in front declare, that list's fill reads another
/// value than the submission prepared whole (the front's shaders' bytes,
/// which it waits for now) in some seed.
#[test]
fn the_model_sees_a_cut_without_the_rule() {
    let wrong =
        (1..=6u64).any(|seed| std::panic::catch_unwind(|| run(true, false, seed, false)).is_err());
    assert!(
        wrong,
        "no seed told a cut without the rule from one with it"
    );
}
