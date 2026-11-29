//! `VICTORY_TRACE_SHADERS=<name,name,...>` (diagnostics builds, off without
//! it): what the draws and dispatches of named programs draw into and read.
//!
//! A program is named by a substring (any case) of the names its container
//! holds (the title's containers carry the program's name, such as
//! `PS_UpsampleCopy` or `CS_ScreenProbes_TemporalResolve_a911b49c`, found as
//! a run of letters, digits and `_` there), or of its hash as logged. `*`
//! takes every program; `@output` every draw with a target of the output's
//! size and every dispatch that writes a texture of that size.
//!
//! Each distinct pair of a pipeline and what it binds (targets, and each
//! view its shaders read: resource and view) is said once at once, then
//! [`rate`] lines a second at most of all of them together
//! (`VICTORY_TRACE_SHADERS_RATE`, 2): a line `trace shaders: draw` with the
//! programs' names and hashes, targets (title resource, host size and
//! format, `[out]` when the output's size), viewport and scissor, each
//! view read (root parameter and dwords into its table, the view's format,
//! dimension and levels, the resource) and the first 16 words of each
//! constant buffer read, as floats. Each resource named is described once
//! (again when what is said of it changes) in a line `trace shaders:
//! resource`: its host copy, how the title described it (format, size,
//! layout field and swizzle mode, pitch, address), where its content comes
//! from, whether the card wrote it since the trace began (a target or depth
//! bound, an unordered view of a dispatch, a copy), the host heap slot's
//! content where it is not the title's view (shown late, kept), and
//! `SUSPECT` with the reason for what would show garbage. A view of a
//! texture the same op writes (a bound target, the depth target without
//! read-only flags, an unordered view of the dispatch) is `SUSPECT` too.
//!
//! `VICTORY_TRACE_SHADERS_ARM=<seconds>|key[,<frames>][,all]` (with or
//! without `VICTORY_TRACE_SHADERS`): a window of frames (4) opened that
//! many seconds after the first draw, or by F9 (our window in front; again
//! at any time), in which every draw and dispatch writing a texture of the
//! output's size (`all`: every one) is said in a short line `trace window:
//! f=<frame> #<n> <kind> <programs> | rt [...] ds ... | uav [...] | srv
//! [...]`: each texture as `<resource> <w>x<h> f<format> [out]`, each view
//! read with its format, where the texture's content comes from (`card`,
//! `card-unwritten`, `title`) and `SUSPECT` with why. No cap, no rate.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::{Root, State, describe, texture_state};
use crate::descriptor::View;
use crate::object::This;
use victory_shader::RootType;

/// The substrings asked for, lower case; empty: off.
fn wanted() -> &'static [String] {
    static WANTED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    WANTED.get_or_init(|| {
        std::env::var("VICTORY_TRACE_SHADERS")
            .map(|v| v.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    })
}

/// Whether the trace is on (named programs, or a window armed).
pub(super) fn on() -> bool {
    !wanted().is_empty() || arm().is_some()
}

/// `VICTORY_TRACE_SHADERS_ARM`: a window of frames in which every draw and
/// dispatch that writes a texture of the output's size (a target, the depth
/// target, an unordered view; `all`: every one) is said in a short line
/// `trace window:`, without the per-pair cap and rate of the named trace.
/// `<seconds>` opens it that long after the first draw, `key` only by F9
/// (with our window in front), which opens one at any time in both cases;
/// `,<frames>` how many frames it stays open (4), `,all` every op.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Arm {
    /// Seconds after the first draw; `None`: by F9 only.
    pub after: Option<f64>,
    pub frames: u64,
    pub all: bool,
}

pub(super) fn parse_arm(spec: &str) -> Option<Arm> {
    let mut parts = spec.split(',').map(str::trim).filter(|s| !s.is_empty());
    let first = parts.next()?;
    let after = if first.eq_ignore_ascii_case("key") {
        None
    } else {
        Some(first.parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0)?)
    };
    let mut arm = Arm { after, frames: 4, all: false };
    for p in parts {
        if p.eq_ignore_ascii_case("all") {
            arm.all = true;
        } else {
            arm.frames = p.parse::<u64>().ok().filter(|&n| n > 0)?;
        }
    }
    Some(arm)
}

fn arm() -> Option<Arm> {
    static ARM: std::sync::OnceLock<Option<Arm>> = std::sync::OnceLock::new();
    *ARM.get_or_init(|| {
        let spec = std::env::var("VICTORY_TRACE_SHADERS_ARM").ok()?;
        let arm = parse_arm(&spec);
        if arm.is_none() {
            tracing::warn!(spec, "VICTORY_TRACE_SHADERS_ARM: expected <seconds> or key, then ,<frames> and ,all (such as 60,4 or key,2,all)");
        }
        arm
    })
}

/// Which frames a window covers: opened by the time or the key, closed
/// after its frames; another key press opens another.
#[derive(Debug, Default)]
pub(super) struct Window {
    /// The first frame of the open window.
    open: Option<u64>,
    /// The timed window was opened (once).
    timed: bool,
    /// Windows opened so far.
    pub count: u64,
}

/// What a frame's step of a [`Window`] did.
#[derive(Debug, PartialEq)]
pub(super) enum Step {
    Opened,
    Closed,
    Same,
}

impl Window {
    /// At the first op of `frame`, `seconds` after the first draw, F9 down
    /// since the last frame or not.
    pub(super) fn step(&mut self, arm: &Arm, frame: u64, seconds: f64, key: bool) -> Step {
        if let Some(open) = self.open {
            if frame >= open + arm.frames {
                self.open = None;
                // A key held over the window's end opens no other.
                return Step::Closed;
            }
            return Step::Same;
        }
        let timed = !self.timed && arm.after.is_some_and(|a| seconds >= a);
        if timed || key {
            self.timed |= timed;
            self.open = Some(frame);
            self.count += 1;
            return Step::Opened;
        }
        Step::Same
    }

    pub(super) fn is_open(&self) -> bool {
        self.open.is_some()
    }
}

/// F9 went down since the last call, with one of our windows in front.
#[cfg(windows)]
fn key_pressed() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F9};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    static DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F9)) } < 0;
    if DOWN.swap(down, Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

#[cfg(not(windows))]
fn key_pressed() -> bool {
    false
}

/// Whether the armed window is open for this op's frame (looked at once a
/// frame).
fn window_open() -> bool {
    use std::sync::atomic::AtomicBool;
    static LAST_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    static OPEN: AtomicBool = AtomicBool::new(false);
    static WINDOW: Mutex<Window> = Mutex::new(Window { open: None, timed: false, count: 0 });
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let Some(arm) = arm() else { return false };
    let start = START.get_or_init(std::time::Instant::now);
    let frame = crate::queue::presented();
    if LAST_FRAME.swap(frame, Relaxed) == frame {
        return OPEN.load(Relaxed);
    }
    let mut w = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    let seconds = start.elapsed().as_secs_f64();
    match w.step(&arm, frame, seconds, key_pressed()) {
        Step::Opened => tracing::info!(
            window = w.count,
            frame,
            frames = arm.frames,
            seconds = format_args!("{seconds:.1}"),
            all = arm.all,
            "trace window: open (every draw and dispatch that writes a texture of the output's size{})",
            if arm.all { ", and all others" } else { "" }
        ),
        Step::Closed => {
            tracing::info!(window = w.count, frame, ops = WINDOW_OPS.swap(0, Relaxed), "trace window: closed")
        }
        Step::Same => {}
    }
    OPEN.store(w.is_open(), Relaxed);
    w.is_open()
}

/// Ops said in the open window.
static WINDOW_OPS: AtomicU64 = AtomicU64::new(0);

/// A program's short name: the first name in its container that is not a
/// system value (`SV_...`), else its hash.
pub(super) fn short_name(hash: &str, names: &[String]) -> String {
    names.iter().find(|n| !n.starts_with("SV_")).cloned().unwrap_or_else(|| hash.to_owned())
}

/// What makes the content of texture `r` read by an op wrong: what the
/// resource line says, or the op writing it at the same time.
fn suspect_of(r: usize) -> Option<&'static str> {
    let this = r as This;
    let suspect = crate::resource::trace_title(this).and_then(|(_, s)| s);
    if suspect.is_some() {
        return suspect;
    }
    if !crate::resource::title_fills(this) && !card_wrote(r) && crate::resource::texture_memory(this).is_some() {
        return Some("a texture only the card fills that the card has not written since the trace began (or before it)");
    }
    if crate::resource::stands_in(this) {
        return Some("its host copy is in a stand-in format (texels not laid out as the title's)");
    }
    None
}

/// Where a texture's content comes from, in a word.
fn origin_word(r: usize) -> &'static str {
    let this = r as This;
    if crate::resource::texture_memory(this).is_none() {
        "buffer"
    } else if !crate::resource::title_fills(this) {
        if card_wrote(r) { "card" } else { "card-unwritten" }
    } else {
        "title"
    }
}

/// A read of a texture the same op writes: a render target, the depth
/// target without read-only flags, or (a dispatch) one of its unordered
/// views. On the card such a read sees half-written or, for depth on AMD,
/// still compressed data.
pub(super) fn hazard(read: usize, targets: &[usize], depth: usize, depth_written: bool, unordered: &[usize]) -> Option<&'static str> {
    if read == 0 {
        return None;
    }
    if targets.contains(&read) {
        return Some("read by the draw that renders into it (a target bound)");
    }
    if read == depth && depth_written {
        return Some("read by the draw that writes it as depth (its depth view is not read-only)");
    }
    if unordered.contains(&read) {
        return Some("read through a shader view by the dispatch that writes it through an unordered view");
    }
    None
}

/// Lines a second after a pair's first (`VICTORY_TRACE_SHADERS_RATE`).
fn rate() -> u64 {
    static RATE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        std::env::var("VICTORY_TRACE_SHADERS_RATE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2)
    })
}

/// Names in a container: runs of `[A-Za-z0-9_]` that start with two capital
/// letters and `_` (`PS_`, `VS_`, `CS_`...), at least 6 long; at most 4.
pub(super) fn container_names(bytes: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < bytes.len() && out.len() < 4 {
        if !word(bytes[i]) || (i > 0 && word(bytes[i - 1])) {
            i += 1;
            continue;
        }
        let end = bytes[i..].iter().position(|&b| !word(b)).map_or(bytes.len(), |n| i + n);
        let run = &bytes[i..end];
        if run.len() >= 6 && run[0].is_ascii_uppercase() && run[1].is_ascii_uppercase() && run[2] == b'_' {
            let name = String::from_utf8_lossy(run).into_owned();
            if !out.contains(&name) {
                out.push(name);
            }
        }
        i = end.max(i + 1);
    }
    out
}

/// A shader's names, by hash, found once.
fn names(shader: &crate::pipeline::Shader) -> Vec<String> {
    static NAMES: Mutex<Option<HashMap<String, Vec<String>>>> = Mutex::new(None);
    let mut map = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    if let Some(n) = map.get(&shader.hash) {
        return n.clone();
    }
    let n = container_names(shader.container());
    // The first few, said: whether containers carry names at all.
    if map.len() < 12 {
        tracing::info!(stage = shader.stage, hash = %shader.hash, names = ?n, "trace shaders: names in a container");
    }
    map.insert(shader.hash.clone(), n.clone());
    n
}

/// Whether `token` (lower case) names the program.
pub(super) fn matches(token: &str, hash: &str, names: &[String]) -> bool {
    token == "*" || hash.to_lowercase().contains(token) || names.iter().any(|n| n.to_lowercase().contains(token))
}

/// Title resources the card wrote since the trace began.
static WRITTEN: Mutex<Option<HashSet<usize>>> = Mutex::new(None);

/// The card writes `resource` (a target, depth, an unordered view).
pub(super) fn written(resource: usize) {
    if resource == 0 {
        return;
    }
    WRITTEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(resource);
}

fn card_wrote(resource: usize) -> bool {
    crate::texture::host_wrote(resource)
        || WRITTEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&resource))
}

/// A host texture in short, `[out]` when the output's size.
fn host_text(r: This) -> String {
    match crate::resource::host_made(r) {
        Some(t) => {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            let out = if crate::convert::output_sized(d.Width, d.Height) { " [out]" } else { "" };
            format!("{}x{} f{} levels={} flags={:#x}{out}", d.Width, d.Height, d.Format.0, d.MipLevels, d.Flags.0)
        }
        None => "no host copy (yet)".into(),
    }
}

/// The first 16 words of constant memory at `address` as floats.
fn floats(address: u64) -> String {
    let mut bytes = [0u8; 64];
    if address == 0 || !crate::host::read_into(address as *const u8, &mut bytes) {
        return "unreadable".into();
    }
    let v: Vec<String> = bytes
        .chunks_exact(4)
        .map(|c| {
            let f = f32::from_le_bytes(c.try_into().expect("4 bytes"));
            if f.is_finite() && (f == 0.0 || (1e-6..1e7).contains(&f.abs())) {
                format!("{f}")
            } else {
                format!("{:#x}", u32::from_le_bytes(c.try_into().expect("4 bytes")))
            }
        })
        .collect();
    format!("[{}]", v.join(" "))
}

/// A view read, in short, and the resource it views.
fn view_text(view: Option<&View>) -> (String, Option<usize>, String) {
    match view {
        None => ("null (no view)".into(), None, String::new()),
        Some(View::Shader(r, d)) => {
            let v = match d {
                Some(d) => format!("srv f{} dim{} mips {}+{} w6={} w7={}", d[0], d[1], d[4], d[5] as i32, d[6], d[7]),
                None => "srv (its own format, all of it)".into(),
            };
            (format!("{v} of {r:#x}"), Some(*r), String::new())
        }
        Some(View::Unordered(r, _, d)) => {
            let v = match d {
                Some(d) => format!("uav f{} dim{} w4={} w5={} w6={}", d[0], d[1], d[4], d[5], d[6]),
                None => "uav (its own format)".into(),
            };
            (format!("{v} of {r:#x}"), Some(*r), String::new())
        }
        Some(View::Placed(uav, r, d)) => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let made = crate::resource::texture_at_made(address, r).map(|t| t as usize);
            let text = format!(
                "placed {} f{} levels {}+{} over title {}x{} f{} layout={:#x} at {address:#x}{}",
                if *uav { "uav" } else { "srv" },
                d[0],
                d[4],
                d[5] as i32,
                u64::from(r[4]) | u64::from(r[5]) << 32,
                r[6],
                r[8],
                r[11],
                made.map_or(" (no resource made)".to_owned(), |m| format!(" as {m:#x}")),
            );
            (text, made, String::new())
        }
        Some(View::Constant(address, size)) => (format!("cbv {address:#x}+{size}"), None, floats(*address)),
        Some(v) => (describe(Some(v)), None, String::new()),
    }
}

/// What was said of each resource (a hash of it), so that it is said again
/// only when it changes.
static SAID: Mutex<Option<HashMap<usize, u64>>> = Mutex::new(None);

fn hash_of(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Says resource `r` if not said as it is now.
fn say_resource(r: usize, slot: &str) {
    let this = r as This;
    let (title, suspect) = crate::resource::trace_title(this).unwrap_or_else(|| ("not a resource of ours".into(), None));
    let host = host_text(this);
    let state = if crate::resource::texture_memory(this).is_some() { texture_state(this) } else { String::new() };
    let mut suspect = suspect;
    let wrote = card_wrote(r);
    if !crate::resource::title_fills(this) && !wrote && crate::resource::texture_memory(this).is_some() && suspect.is_none() {
        suspect = Some("a texture only the card fills that the card has not written since the trace began (or before it)");
    }
    if crate::resource::stands_in(this) && suspect.is_none() {
        suspect = Some("its host copy is in a stand-in format (texels not laid out as the title's)");
    }
    let text = format!(
        "host {host}; {title}; card_wrote={wrote} stands_in={} {state}{slot}",
        crate::resource::stands_in(this)
    );
    let h = hash_of(&text);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        let said = said.get_or_insert_with(HashMap::new);
        if said.len() >= 4096 || said.get(&r) == Some(&h) {
            return;
        }
        said.insert(r, h);
    }
    tracing::info!(
        resource = format_args!("{r:#x}"),
        suspect = suspect.map_or(String::new(), |s| format!("SUSPECT: {s}")),
        "trace shaders: resource {text}"
    );
}

/// Pairs said, and the repeats said this second.
static PAIRS: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
static SECOND: AtomicU64 = AtomicU64::new(0);
static IN_SECOND: AtomicU64 = AtomicU64::new(0);
static LOOKED: AtomicU64 = AtomicU64::new(0);
static MATCHED: AtomicU64 = AtomicU64::new(0);

impl State {
    /// See the module. `kind`: what the op is; `compute`: a dispatch.
    pub(super) fn shader_trace(&self, kind: &str, compute: bool) {
        if !on() {
            return;
        }
        let window = window_open();
        if wanted().is_empty() && !window {
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return;
        };
        // Every view read through the tables, of every op: the unordered
        // ones count as written by the card.
        let mut reads: Vec<(String, Option<View>, Option<u64>)> = Vec::new();
        for stage in &p.stages {
            let Some(t) = stage.shader.translated() else { continue };
            for u in &t.used {
                let (view, handle) = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        (crate::descriptor::view(handle), Some(handle))
                    }
                    (RootType::Table, _) => (None, None),
                    _ => continue,
                };
                if let Some(View::Unordered(r, ..)) = &view {
                    written(*r);
                }
                if let Some(View::Placed(true, r, d)) = &view {
                    let address = u64::from(d[10]) | u64::from(d[11]) << 32;
                    if let Some(m) = crate::resource::texture_at_made(address, r) {
                        written(m as usize);
                    }
                }
                reads.push((format!("{}{:?} s{}+{}", &stage.shader.stage[..2], u.kind, u.slot, u.table_offset_dwords), view, handle));
            }
            // Views the tables pick by an index in root constants.
            for g in &t.tables.groups {
                let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(g.slot)) else { continue };
                for index in &g.indexed {
                    let constant = self.user_value(compute, index.constant_slot, RootType::Constants, index.constant_dword);
                    let at = index.byte_offset.wrapping_add(constant << index.shift) / 32;
                    let handle = table + u64::from(at) * 32;
                    reads.push((format!("{}indexed s{}[{at}]", &stage.shader.stage[..2], g.slot), crate::descriptor::view(handle), Some(handle)));
                }
            }
        }
        // Which programs, and whether asked for.
        let named: Vec<(String, Vec<String>)> = p.stages.iter().map(|s| (s.shader.hash.clone(), names(&s.shader))).collect();
        let output_sized = |r: usize| {
            crate::resource::host_made(r as This).is_some_and(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                crate::convert::output_sized(d.Width, d.Height)
            })
        };
        // What this op writes, for the window and the hazards.
        let unordered: Vec<usize> = reads
            .iter()
            .filter_map(|(_, v, _)| match v {
                Some(View::Unordered(r, ..)) => Some(*r),
                Some(View::Placed(true, r, d)) => {
                    let address = u64::from(d[10]) | u64::from(d[11]) << 32;
                    crate::resource::texture_at_made(address, r).map(|m| m as usize)
                }
                _ => None,
            })
            .collect();
        let (targets, depth): (&[usize], usize) = if compute { (&[], 0) } else { (&self.targets, self.depth) };
        let depth_written = depth != 0 && self.depth_state != super::DEPTH_READ;
        if window {
            let writes_output = targets.iter().chain((depth != 0).then_some(&depth)).chain(&unordered).any(|&r| output_sized(r));
            if writes_output || arm().is_some_and(|a| a.all) {
                self.window_line(kind, compute, &named, &reads, targets, depth, depth_written, &unordered);
            }
        }
        if wanted().is_empty() {
            return;
        }
        let looked = LOOKED.fetch_add(1, Relaxed) + 1;
        let hit = wanted().iter().any(|w| {
            if w == "@output" {
                return if compute {
                    reads.iter().any(|(_, v, _)| matches!(v, Some(View::Unordered(r, ..)) if output_sized(*r)))
                } else {
                    self.targets.iter().any(|&t| output_sized(t))
                };
            }
            named.iter().any(|(hash, names)| matches(w, hash, names))
        });
        if !hit {
            if looked == 20_000 && MATCHED.load(Relaxed) == 0 {
                tracing::warn!("trace shaders: 20000 draws and dispatches, none of a program asked for (VICTORY_TRACE_SHADERS={:?}); the names here look like the lines `trace shaders: names in a container`", wanted());
            }
            return;
        }
        MATCHED.fetch_add(1, Relaxed);
        let heap = self.heap_of_views();
        // The op's line, without the constants' values (the pair's key).
        let mut line = String::new();
        let mut constants = Vec::new();
        let mut resources: Vec<(usize, String)> = Vec::new();
        use std::fmt::Write;
        for (hash, names) in &named {
            let _ = write!(line, "{hash} {names:?} ");
        }
        if !compute {
            let t: Vec<String> = self.targets.iter().map(|&t| format!("{t:#x} {}", host_text(t as This))).collect();
            let _ = write!(line, "| targets {t:?} depth {:#x}", self.depth);
            if let Some(v) = self.viewports.first() {
                let _ = write!(line, " viewport [{} {} {} {}]", v.TopLeftX, v.TopLeftY, v.Width, v.Height);
            }
            if let Some(r) = self.scissors.first() {
                let _ = write!(line, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
            }
            for &t in self.targets.iter().chain((self.depth != 0).then_some(&self.depth)) {
                resources.push((t, String::new()));
            }
        }
        line.push_str(" | reads");
        for (what, view, handle) in &reads {
            let (text, resource, cb) = view_text(view.as_ref());
            let writes = matches!(view, Some(View::Unordered(..) | View::Placed(true, ..)));
            let clash = resource.filter(|_| !writes).and_then(|r| hazard(r, targets, depth, depth_written, &unordered));
            let _ = write!(line, " [{what}: {text}{}]", clash.map_or(String::new(), |c| format!(" SUSPECT: {c}")));
            if !cb.is_empty() {
                constants.push(format!("{what} {cb}"));
            }
            if let Some(r) = resource {
                // What the host heap's slot shows, where it is not this view.
                let slot = match (heap, handle, view) {
                    (Some((title, host)), Some(handle), Some(view)) => title.index(*handle).and_then(|i| {
                        let shown = host.describe_slot(i)?;
                        let own: String = format!("{view:?}").chars().take(120).collect();
                        (shown != own).then(|| format!(" host_slot_{i}_shows=\"{shown}\""))
                    }),
                    _ => None,
                }
                .unwrap_or_default();
                resources.push((r, slot));
            }
        }
        // Root constant buffers and root constants.
        for stage in &p.stages {
            for &(slot, _) in &stage.root_cbvs {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    constants.push(format!("root cbv {slot} at {address:#x} {}", floats(*address)));
                }
            }
        }
        for (slot, root) in self.roots_ref(compute).iter().enumerate() {
            if let Root::Constants(c) = root {
                let words: Vec<String> = c.iter().take(16).map(|w| format!("{w:#x}")).collect();
                constants.push(format!("root constants {slot} [{}]", words.join(" ")));
            }
        }
        // Once a pair, then the rate.
        let key = hash_of(&format!("{:#x} {line}", self.pipeline));
        let first = {
            let mut pairs = PAIRS.lock().unwrap_or_else(|e| e.into_inner());
            let pairs = pairs.get_or_insert_with(HashSet::new);
            pairs.len() < 1024 && pairs.insert(key)
        };
        if !first {
            static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let second = START.get_or_init(std::time::Instant::now).elapsed().as_secs() + 1;
            if SECOND.swap(second, Relaxed) != second {
                IN_SECOND.store(0, Relaxed);
            }
            if IN_SECOND.fetch_add(1, Relaxed) >= rate() {
                return;
            }
        }
        tracing::info!(
            kind,
            first,
            pipeline = format_args!("{:#x}", self.pipeline),
            frame = crate::queue::presented(),
            "trace shaders: {} {line} | constants {constants:?}",
            if compute { "dispatch" } else { "draw" }
        );
        for (r, slot) in resources {
            say_resource(r, &slot);
        }
    }

    /// The op's short line in the armed window: programs, what it writes
    /// (host size and format, `[out]`), each view read (its format, the
    /// texture's host size and format, where its content comes from,
    /// `SUSPECT` and why).
    #[allow(clippy::too_many_arguments)]
    fn window_line(
        &self,
        kind: &str,
        compute: bool,
        named: &[(String, Vec<String>)],
        reads: &[(String, Option<View>, Option<u64>)],
        targets: &[usize],
        depth: usize,
        depth_written: bool,
        unordered: &[usize],
    ) {
        use std::fmt::Write;
        let n = WINDOW_OPS.fetch_add(1, Relaxed);
        let mut line = String::new();
        let programs: Vec<String> = named.iter().map(|(h, n)| short_name(h, n)).collect();
        let _ = write!(line, "{}", programs.join("+"));
        let brief = |r: usize| {
            let host = host_text(r as This);
            // "WxH fN levels=.. flags=.. [out]": the size, format and mark.
            let mut it = host.split(' ');
            let size = it.next().unwrap_or("");
            let format = it.next().unwrap_or("");
            let out = if host.ends_with("[out]") { " [out]" } else { "" };
            format!("{r:#x} {size} {format}{out}")
        };
        if !compute {
            let t: Vec<String> = targets.iter().map(|&t| brief(t)).collect();
            let _ = write!(line, " | rt [{}]", t.join(", "));
            if depth != 0 {
                let _ = write!(line, " ds {} {}", brief(depth), if depth_written { "write" } else { "read-only" });
            }
        }
        if !unordered.is_empty() {
            let u: Vec<String> = unordered.iter().map(|&u| brief(u)).collect();
            let _ = write!(line, " | uav [{}]", u.join(", "));
        }
        line.push_str(" | srv");
        for (what, view, _) in reads {
            let (format, resource) = match view {
                Some(View::Shader(r, d)) => (d.map_or("own".to_owned(), |d| format!("f{}", d[0])), Some(*r)),
                Some(View::Placed(false, r, d)) => {
                    let address = u64::from(d[10]) | u64::from(d[11]) << 32;
                    (format!("placed f{} (title f{})", d[0], r[8]), crate::resource::texture_at_made(address, r).map(|m| m as usize))
                }
                Some(View::Unordered(..) | View::Placed(true, ..) | View::Constant(..)) => continue,
                None => {
                    let _ = write!(line, " [{what} null]");
                    continue;
                }
                Some(_) => continue,
            };
            let Some(r) = resource else {
                let _ = write!(line, " [{what} {format} no resource]");
                continue;
            };
            let suspect = hazard(r, targets, depth, depth_written, unordered).or_else(|| suspect_of(r));
            let _ = write!(
                line,
                " [{what} {format} of {} {}{}]",
                brief(r),
                origin_word(r),
                suspect.map_or(String::new(), |s| format!(" SUSPECT: {s}"))
            );
        }
        tracing::info!("trace window: f={} #{n} {} {line}", crate::queue::presented(), if compute { "dispatch" } else { kind });
    }

    /// The bound view heap and its host heap.
    fn heap_of_views(&self) -> Option<(&'static crate::descriptor::Heap, &'static crate::descriptor::host::HostHeap)> {
        if self.heaps[0] == 0 {
            return None;
        }
        let heap = crate::descriptor::heap(self.heaps[0] as This);
        Some((heap, heap.host()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_in_container_bytes() {
        let bytes = b"\0\x01DXBC..main\0PS_UpsampleCopy_a1b2\0xxCS_NotAName\0dx.op\0CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped\0PS_UpsampleCopy_a1b2";
        assert_eq!(
            container_names(bytes),
            vec!["PS_UpsampleCopy_a1b2".to_owned(), "CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped".to_owned()]
        );
        let names = container_names(bytes);
        assert!(matches("upsamplecopy", "0123abcd", &names));
        assert!(matches("0123", "0123abcd", &names));
        assert!(matches("*", "0123abcd", &[]));
        assert!(!matches("zoom", "0123abcd", &names));
    }

    #[test]
    fn the_arm_switch_parses() {
        assert_eq!(parse_arm("60"), Some(Arm { after: Some(60.0), frames: 4, all: false }));
        assert_eq!(parse_arm(" 90.5 , 2 "), Some(Arm { after: Some(90.5), frames: 2, all: false }));
        assert_eq!(parse_arm("key"), Some(Arm { after: None, frames: 4, all: false }));
        assert_eq!(parse_arm("KEY,3,all"), Some(Arm { after: None, frames: 3, all: true }));
        assert_eq!(parse_arm("30,all"), Some(Arm { after: Some(30.0), frames: 4, all: true }));
        assert_eq!(parse_arm(""), None);
        assert_eq!(parse_arm("soon"), None);
        assert_eq!(parse_arm("-1"), None);
        assert_eq!(parse_arm("10,0"), None);
        assert_eq!(parse_arm("10,many"), None);
    }

    #[test]
    fn a_timed_window_opens_once_for_its_frames() {
        let arm = Arm { after: Some(10.0), frames: 3, all: false };
        let mut w = Window::default();
        assert_eq!(w.step(&arm, 100, 9.9, false), Step::Same);
        assert!(!w.is_open());
        assert_eq!(w.step(&arm, 101, 10.0, false), Step::Opened);
        assert!(w.is_open());
        assert_eq!(w.step(&arm, 102, 10.1, false), Step::Same);
        assert_eq!(w.step(&arm, 103, 10.2, false), Step::Same);
        assert!(w.is_open(), "frames 101 to 103");
        assert_eq!(w.step(&arm, 104, 10.3, false), Step::Closed);
        assert!(!w.is_open());
        // Not again by the time.
        assert_eq!(w.step(&arm, 105, 11.0, false), Step::Same);
        assert!(!w.is_open());
        // By the key, again.
        assert_eq!(w.step(&arm, 200, 20.0, true), Step::Opened);
        assert_eq!(w.count, 2);
        // A frame skipped (none drawn) still closes it.
        assert_eq!(w.step(&arm, 250, 25.0, false), Step::Closed);
    }

    #[test]
    fn a_key_window_needs_the_key() {
        let arm = Arm { after: None, frames: 1, all: false };
        let mut w = Window::default();
        assert_eq!(w.step(&arm, 1, 1e6, false), Step::Same);
        assert_eq!(w.step(&arm, 2, 1e6, true), Step::Opened);
        // Pressed again while open: the same window.
        assert_eq!(w.step(&arm, 2, 1e6, true), Step::Same);
        assert_eq!(w.step(&arm, 3, 1e6, true), Step::Closed);
        assert_eq!(w.step(&arm, 4, 1e6, true), Step::Opened);
        assert_eq!(w.count, 2);
    }

    #[test]
    fn short_names_and_hazards() {
        let names = vec!["SV_Position".to_owned(), "SV_Target".to_owned(), "PS_Zoom_1234_Wrapped".to_owned()];
        assert_eq!(short_name("ab12", &names), "PS_Zoom_1234_Wrapped");
        assert_eq!(short_name("ab12", &names[..2]), "ab12");
        assert_eq!(short_name("ab12", &[]), "ab12");
        let targets = [0x10, 0x20];
        assert!(hazard(0x10, &targets, 0x30, true, &[]).is_some());
        assert!(hazard(0x30, &targets, 0x30, true, &[]).is_some(), "depth written and read");
        assert!(hazard(0x30, &targets, 0x30, false, &[]).is_none(), "read-only depth may be read");
        assert!(hazard(0x40, &[], 0, false, &[0x40]).is_some());
        assert!(hazard(0x50, &targets, 0x30, true, &[0x40]).is_none());
        assert!(hazard(0, &targets, 0, true, &[0]).is_none());
    }
}
