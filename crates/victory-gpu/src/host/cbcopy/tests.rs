use super::{blocked_in, foreign};
use crate::host::{HostList, Step, host};
use std::collections::{BTreeSet, VecDeque};

/// Only writes in the air that do not go through the host copy read wait:
/// another copy's, a texture's read-back (0), wherever they meet the range.
#[test]
fn writes_not_through_the_copy_alone_wait() {
    let (a, b) = (0x1000, 0x2000);
    let through = [(100, 200, a), (300, 400, b), (500, 600, 0)];
    assert!(!foreign(&through, a, 120, 180), "its own copy's writes");
    assert!(!foreign(&through, a, 0, 100), "nothing there");
    assert!(foreign(&through, a, 150, 310), "into another copy's");
    assert!(!foreign(&through, b, 300, 400));
    assert!(foreign(&through, a, 599, 700), "a read-back");
    assert!(foreign(&through, b, 599, 600));
    assert!(!foreign(&through, a, 600, 700));
    assert!(!foreign(&[], a, 0, 1000));
    // Nothing declared there: no wait, whatever else is known.
    let written = [(100, 200), (300, 400), (500, 600)];
    assert!(!blocked_in(&written, None, a, 200, 50));
    assert!(!blocked_in(&written, Some(&through), a, 120, 60));
    // Not known which copy a write goes through: it waits.
    assert!(blocked_in(&written, None, a, 120, 60));
    assert!(blocked_in(&written, Some(&through), a, 550, 10));
}

/// An op of a list of the model.
#[derive(Clone, Copy)]
enum Op {
    /// A draw reads a constant buffer (from, dwords).
    Constants(usize, usize),
    /// A shader writes (to, dwords), through the host copy.
    Shade(usize, usize),
    /// A texture is read back into (to, dwords): not through the host copy,
    /// title memory takes it when the flight lands.
    Back(usize, usize),
    /// A copy at its place (to, from, dwords), on the card, in the host
    /// copy.
    Placed(usize, usize, usize),
}

/// The title's CPU writes `[0, T)`, shaders and copies at their place
/// `[T, M)`, read-backs `[M, N)`.
const T: usize = 256;
const M: usize = 768;
const N: usize = 1024;

struct Model {
    seed: u64,
}

impl Model {
    fn next(&mut self, n: usize) -> usize {
        self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.seed >> 33) as usize % n
    }

    /// A submission: what the title's CPU writes before it, and its lists.
    fn submission(&mut self, s: usize) -> (Vec<(usize, u32)>, Vec<Vec<Op>>) {
        let title = (0..self.next(5)).map(|_| (self.next(T), (s * 1000 + self.next(1000)) as u32)).collect();
        // A submission that reads a texture back does not read those bytes
        // itself (neither way has them before it lands); a copy at its place
        // copies what the card holds (a source a flight reads back is waited
        // for by its own rule, `place::Placed::waits`).
        let backs = self.next(3) == 0;
        let lists = (0..1 + self.next(4))
            .map(|_| {
                (0..1 + self.next(6))
                    .map(|_| {
                        let len = 1 + self.next(8);
                        match self.next(8) {
                            0..3 if backs => Op::Constants(self.next(M - len), len),
                            0..3 | 5 if !backs => Op::Constants(self.next(N - len), len),
                            3 | 4 => Op::Shade(T + self.next(M - T - len), len),
                            5 => Op::Back(M + self.next(N - M - len), len),
                            _ => Op::Placed(T + self.next(M - T - len), self.next(M - len), len),
                        }
                    })
                    .collect()
            })
            .collect();
        (title, lists)
    }
}

/// What a shader or a read-back writes at `k` of its range: from the
/// constants its list read last, the submission and the place.
fn value(read: u32, s: usize, k: usize) -> u32 {
    read.wrapping_mul(31).wrapping_add((s * 7919 + k) as u32)
}

/// Runs `lists` in one memory, one op after another: the console. The
/// constants read are pushed to `seen`.
fn console(memory: &mut [u32], s: usize, lists: &[Vec<Op>], seen: &mut Vec<u32>) {
    for list in lists {
        let mut read = 0u32;
        for op in list {
            match *op {
                Op::Constants(from, len) => {
                    seen.extend_from_slice(&memory[from..from + len]);
                    read = memory[from..from + len].iter().fold(read, |v, x| v.wrapping_mul(3) ^ x);
                }
                Op::Shade(to, len) | Op::Back(to, len) => {
                    for k in 0..len {
                        memory[to + k] = value(read, s, k);
                    }
                }
                Op::Placed(to, from, len) => memory.copy_within(from..from + len, to),
            }
        }
    }
}

/// A flight of the model: its submission, the title's bytes its refresh
/// sends up, its lists; once run, what it wrote through the host copy
/// (place, value) and what it reads back.
struct Flight {
    s: usize,
    refresh: Vec<(usize, u32)>,
    lists: Vec<Vec<Op>>,
    ran: bool,
    shaded: Vec<(usize, u32)>,
    backs: Vec<(usize, u32)>,
}

impl Flight {
    /// The ranges it declares written, through the host copy and not.
    fn declared(&self, through: bool) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.lists.iter().flatten().filter_map(move |op| match (*op, through) {
            (Op::Shade(to, len) | Op::Placed(to, _, len), true) | (Op::Back(to, len), false) => Some((to, to + len)),
            _ => None,
        })
    }
}

/// How the lane decides whether a submission waits for flights.
#[derive(Clone, Copy, PartialEq)]
enum Rule {
    /// `VICTORY_CB_FROM_COPY`: the card reads the constants out of the host
    /// copy; only writes in the air not through it wait ([`super::blocked`]).
    Copy,
    /// The same, but nothing waits: wrong where a read-back is in the air.
    Never,
    /// The fills on the CPU: every write in the air waits.
    Fill,
}

/// The lane, the card and the relay with title memory and the host copy on
/// the card: the card runs flights in order, the relay lands them in order
/// (shader writes put into title memory, the reference taking them; read
/// backs put there and seen by the next refresh as the title's writes), the
/// title's CPU writes reach the card through the refreshes. With [`Rule::Copy`]
/// every constant read on the card is what the console reads, and title
/// memory ends as the console's. Returns the waits, and whether all agreed.
fn run(rule: Rule, seed: u64) -> (usize, bool) {
    const SUBMISSIONS: usize = 200;
    let mut model = Model { seed };
    let mut memory = vec![0u32; N];
    let mut wanted = Vec::new();
    let mut title = vec![0u32; N];
    let mut card = vec![0u32; N];
    // The title's bytes the card does not have (written by the CPU, or
    // landed read-backs).
    let mut dirty: BTreeSet<usize> = BTreeSet::new();
    let mut air: VecDeque<Flight> = VecDeque::new();
    let mut seen = Vec::new();
    let mut waits = 0;
    let run_on_card = |f: &mut Flight, card: &mut [u32], seen: &mut Vec<u32>| {
        for &(at, v) in &f.refresh {
            card[at] = v;
        }
        for list in &f.lists {
            let mut read = 0u32;
            for op in list {
                match *op {
                    Op::Constants(from, len) => {
                        seen.extend_from_slice(&card[from..from + len]);
                        read = card[from..from + len].iter().fold(read, |v, x| v.wrapping_mul(3) ^ x);
                    }
                    Op::Shade(to, len) => {
                        for k in 0..len {
                            card[to + k] = value(read, f.s, k);
                            f.shaded.push((to + k, card[to + k]));
                        }
                    }
                    Op::Back(to, len) => f.backs.extend((0..len).map(|k| (to + k, value(read, f.s, k)))),
                    Op::Placed(to, from, len) => {
                        card.copy_within(from..from + len, to);
                        f.shaded.extend((to..to + len).map(|at| (at, card[at])));
                    }
                }
            }
        }
        f.ran = true;
    };
    // Lands the first flight (run first if it has not).
    let land = |air: &mut VecDeque<Flight>, card: &mut [u32], title: &mut [u32], dirty: &mut BTreeSet<usize>, seen: &mut Vec<u32>| {
        let mut f = air.pop_front().unwrap();
        if !f.ran {
            run_on_card(&mut f, card, seen);
        }
        for &(at, v) in &f.shaded {
            title[at] = v;
        }
        for &(at, v) in &f.backs {
            title[at] = v;
            dirty.insert(at);
        }
    };
    for s in 0..SUBMISSIONS {
        let (cpu, lists) = model.submission(s);
        for &(at, v) in &cpu {
            memory[at] = v;
            title[at] = v;
            dirty.insert(at);
        }
        console(&mut memory, s, &lists, &mut wanted);
        // The wait, by the rule: for the ranges the constants are read from.
        let reads: Vec<(usize, usize)> = lists
            .iter()
            .flatten()
            .filter_map(|op| if let Op::Constants(from, len) = *op { Some((from, from + len)) } else { None })
            .collect();
        let stops = |air: &VecDeque<Flight>| {
            air.iter().any(|f| {
                let declared: Vec<(usize, usize)> = match rule {
                    Rule::Never => Vec::new(),
                    Rule::Copy => f.declared(false).collect(),
                    Rule::Fill => f.declared(false).chain(f.declared(true)).collect(),
                };
                declared.iter().any(|&(a, b)| reads.iter().any(|&(c, d)| a < d && c < b))
            })
        };
        if stops(&air) {
            waits += 1;
            while stops(&air) {
                land(&mut air, &mut card, &mut title, &mut dirty, &mut seen);
            }
        }
        // The refresh: what the title wrote and the card does not have.
        let refresh = std::mem::take(&mut dirty).into_iter().map(|at| (at, title[at])).collect();
        air.push_back(Flight { s, refresh, lists, ran: false, shaded: Vec::new(), backs: Vec::new() });
        // The card runs some, in order; the relay lands some.
        let ran = air.iter().filter(|f| f.ran).count();
        for i in ran..(ran + model.next(3)).min(air.len()) {
            run_on_card(&mut air[i], &mut card, &mut seen);
        }
        for _ in 0..model.next(3) {
            if air.front().is_some_and(|f| f.ran) {
                land(&mut air, &mut card, &mut title, &mut dirty, &mut seen);
            }
        }
    }
    while !air.is_empty() {
        land(&mut air, &mut card, &mut title, &mut dirty, &mut seen);
    }
    // (The constants in the order the card read them: flights run in order,
    // so in the console's order.)
    let agreed = seen == wanted && title == memory;
    if !agreed && rule == Rule::Copy {
        let s = seen.iter().zip(&wanted).position(|(a, b)| a != b);
        let t = title.iter().zip(&memory).position(|(a, b)| a != b);
        eprintln!("seen {} wanted {} first differing {s:?}; title first differing {t:?}", seen.len(), wanted.len());
    }
    (waits, agreed)
}

/// No write is lost, and nothing is read early: constants that shaders and
/// copies at their place wrote on the card (and that have not landed) are
/// read by later draws as the console reads them, the title's CPU writes
/// reach them, a read-back in the air is waited for, and title memory ends
/// as the console's. Far fewer waits than the fills on the CPU; without the
/// wait for read-backs it goes wrong.
#[test]
fn constants_read_out_of_the_copy_lose_no_write() {
    let (mut copy_waits, mut fill_waits, mut wrong) = (0, 0, 0);
    for seed in 1..=40u64 {
        let (waits, agreed) = run(Rule::Copy, seed);
        assert!(agreed, "seed {seed}: the card read other constants than the console, or title memory differs");
        copy_waits += waits;
        fill_waits += run(Rule::Fill, seed).0;
        wrong += usize::from(!run(Rule::Never, seed).1);
    }
    eprintln!("40 runs: {copy_waits} waits reading out of the copy, {fill_waits} with the fills; {wrong} wrong without the wait for read-backs");
    assert!(wrong > 0, "the model never needs the wait for read-backs: it tests nothing");
    assert!(copy_waits * 2 < fill_waits, "{copy_waits} waits against {fill_waits} with the fills");
}

/// On a host list: the slot's bytes are a refresh of the host copy and a
/// step the CPU does nothing for; a flight's write elsewhere, or through
/// the copy, does not stop it.
#[test]
fn a_constant_buffer_read_out_of_its_copy_is_a_refresh() {
    let Some(host) = host() else {
        return; // no host GPU
    };
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    const LEN: usize = 1 << 16;
    // SAFETY: memory of our own, never freed (a host copy may outlive the
    // test).
    let start = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    assert!(start != 0);
    crate::shadow::register(0x3c3c_0001, start as u64, LEN as u64);
    let shadow = crate::shadow::find(start as u64, 64);
    crate::shadow::unregister(0x3c3c_0001, start as u64);
    let Some(shadow) = shadow else {
        return;
    };
    let list: HostList = host.new_list().unwrap();
    list.constants_from_copy(&shadow, start + 0x100, 0x40);
    {
        let deferred = list.deferred();
        assert!(matches!(deferred.copies[..], [Step::Refresh(_, a, 0x40), Step::CardRead(_, b, 0x40)] if a == start + 0x100 && b == a));
    }
    list.close();
    let runs = [&list];
    assert_eq!(crate::host::blocked_by(&[], &runs, false), None);
    assert_eq!(crate::host::blocked_by(&[(start + 0x200, start + 0x300)], &runs, false), None, "a write elsewhere");
}
