//! Structures' sizes answered at once (`VICTORY_BVH_SIZES_EARLY=1`, off by
//! default): when the title asks the structure builder (`XboxBvhBuilder.dll`)
//! to build a batch and to store the built structures' compacted sizes, the
//! size slots get the structure's **largest possible size** right away, in
//! title memory, from the CPU; the builder's own program of the size stores
//! the exact one when its submission has run and landed.
//!
//! Why: the title reads a slot a frame or two after it asked, without looking
//! whether the answer is there, takes memory of that size and has the
//! structure copied into it ([`crate::memory`]'s `sizes_wait`). Our
//! submission that writes the size can land later than that: a queue holds
//! lists behind a wait that is not met yet ([`crate::queue`]), and flights
//! land late ([`crate::host`]). The title then read what the slot held
//! before, another structure's size, and when that was smaller the copy wrote
//! over the neighbours (run light-11: of 230 copies, 99 asked two frames
//! earlier, none with the right size). Waiting for the asking submission
//! (`VICTORY_BVH_SIZES_WAIT=1`) mended the ones read two frames later but not
//! those read one frame later: those lists had not been submitted yet.
//!
//! The largest size is what the builder's own
//! `GetRaytracingAccelerationStructurePrebuildInfo` says of the build's
//! inputs (`ResultDataMaxSizeInBytes`): the memory the title gave the build
//! itself, which the structure fits in, compacted or not. A slot read before
//! the exact size lands makes the title take more memory than it needs for
//! the copy, never less; one read after it gets the exact size.
//!
//! **Only until a structure's own size has landed** (since 2026-11-28): from
//! then on the slot is answered with that size ([`crate::memory`]'s
//! `SizesSeen::early`, what `VICTORY_BVH_SIZES_AHEAD` learned), which the
//! builder stores again for a structure refitted in place, so the slot holds
//! the same before and after the landing. Before, the largest was written in
//! every frame, and `VICTORY_BVH_SIZES_AHEAD` (on by default) took it, seen in
//! the slot of an ask still waiting, for a size that landed: every
//! structure's known size became its largest, and the slot went from the
//! largest (at the ask) to the exact size (landed a frame or two later) and
//! back in every frame, the title reading either depending on when. In the
//! game (2026-11-28, `-RayTracing`): rooms dark, shadows wrong, with or
//! without the stand-in's band. Now an early answer seen in its slot is not
//! learned.
//!
//! From the builder's code (`XboxBvhBuilder.dll`, the one this title ships):
//! `BuildRaytracingAccelerationStructureBatched2X(this, list, count, descs)`
//! takes `count` descriptions of 80 bytes: a
//! `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC` (destination at 0,
//! the inputs at 8, 24 bytes), the number of postbuild descriptions at 0x30,
//! a pointer to them (16 bytes each: the slot's address, the kind at 8) at
//! 0x38 and the XDXR stream description (16 bytes) at 0x40. After building
//! it stores, for each postbuild description of kind 0 (compacted size) or
//! 3 (current size), the size with one program of one thread (`+0x1d540`,
//! the structure's address and 1 as its root constants: both kinds are the
//! same size); its prebuild info (`+0x21880`) copies the inputs and the
//! stream description into a description of the same 80 bytes and sizes it
//! with the same code the batch build uses.
//!
//! shortcut: a slot that two asks share while the first one's submission
//! has not landed may get the first one's exact size after the second's
//! largest one; `VICTORY_BVH_SIZES_WAIT=1` makes that rarer.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// The DLL whose batch build is wrapped.
pub const DLL: &str = "XboxBvhBuilder.dll";
/// Its batch build, as the title imports it.
pub const BATCHED: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
/// Its prebuild info.
pub const PREBUILD: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";

/// A batch's description.
const DESC: usize = 80;
/// Where in it: the inputs, the number of postbuild descriptions, the
/// pointer to them, the stream description.
const INPUTS: usize = 8;
const POSTBUILD_COUNT: usize = 0x30;
const POSTBUILD_AT: usize = 0x38;
const STREAM: usize = 0x40;
/// A postbuild description: the slot (8 bytes), the kind (4).
const POSTBUILD: usize = 16;
/// Kinds of postbuild information whose answer is a size in 8 bytes.
const COMPACTED_SIZE: u32 = 0;
const CURRENT_SIZE: u32 = 3;
/// Bigger is not a structure's size (a dynamic one is a few MB at most).
const LARGEST: u64 = 1 << 30;

/// Whether the sizes are answered at once (`VICTORY_BVH_SIZES_EARLY=1`).
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_BVH_SIZES_EARLY").is_ok_and(|v| v.trim() == "1"))
}

/// The number of postbuild descriptions of a batch's description, and where
/// they are.
fn postbuild(desc: &[u8; DESC]) -> (u32, u64) {
    let count = u32::from_le_bytes(desc[POSTBUILD_COUNT..POSTBUILD_COUNT + 4].try_into().unwrap());
    let at = u64::from_le_bytes(desc[POSTBUILD_AT..POSTBUILD_AT + 8].try_into().unwrap());
    (count, at)
}

/// The slot of a postbuild description that asks for a size.
fn size_slot(entry: &[u8; POSTBUILD]) -> Option<u64> {
    let slot = u64::from_le_bytes(entry[..8].try_into().unwrap());
    let kind = u32::from_le_bytes(entry[8..12].try_into().unwrap());
    (matches!(kind, COMPACTED_SIZE | CURRENT_SIZE) && slot != 0 && slot % 8 == 0).then_some(slot)
}

/// Whether a prebuild's largest size can be one.
fn plausible(largest: u64) -> bool {
    largest > 0 && largest <= LARGEST && largest % 8 == 0
}

/// The slots of one description that ask for a size (at most 16).
fn slots(desc: &[u8; DESC], entry: impl Fn(u64) -> [u8; POSTBUILD]) -> Vec<u64> {
    let (count, at) = postbuild(desc);
    if at == 0 {
        return Vec::new();
    }
    (0..u64::from(count.min(16))).filter_map(|j| size_slot(&entry(at + j * POSTBUILD as u64))).collect()
}

/// The wrapper's address for an export the title imports from `dll`, if it
/// is the batch build and the switch is on; `export` finds the DLL's own
/// exports. The batch build's own address is kept for the wrapper.
pub fn wrap(dll: &str, name: &str, export: &dyn Fn(&str) -> Option<usize>) -> Option<usize> {
    // SAFETY: code of a mapped image, read where its exports are.
    let code = |at: usize, len: usize| unsafe { std::slice::from_raw_parts(at as *const u8, len) }.to_vec();
    wrap_if(on(), dll, name, export, &code)
}

/// Where the batch build steps through its descriptions (at +0xae: 80 bytes
/// each; the postbuild count at 0x30, the pointer at 0x38, the kind at 8 of
/// each), and where the prebuild info copies the inputs (to 8) and the
/// stream description (to 0x40) of its own description (at +0x40), in the
/// builder this was read from.
const BATCHED_CODE: (usize, &[u8]) = (
    0xae,
    &[
        0x48, 0x8d, 0x5c, 0xad, 0x00, 0x48, 0xc1, 0xe3, 0x04, 0x48, 0x03, 0xd8, 0xeb, 0x09, 0x48, 0xc1, 0xe3, 0x06,
        0x48, 0x03, 0x5c, 0x24, 0x68, 0x33, 0xff, 0x39, 0x7b, 0x30, 0x0f, 0x86, 0x8b, 0x00, 0x00, 0x00, 0x44, 0x8b,
        0xc7, 0x49, 0xc1, 0xe0, 0x04, 0x4c, 0x03, 0x43, 0x38, 0x45, 0x8b, 0x48, 0x08,
    ],
);
const PREBUILD_CODE: (usize, &[u8]) = (
    0x40,
    &[
        0xc5, 0xf8, 0x10, 0x02, 0xc5, 0xfb, 0x10, 0x4a, 0x10, 0xc5, 0xf8, 0x11, 0x44, 0x24, 0x58, 0xc5, 0xfb, 0x11,
        0x4c, 0x24, 0x68, 0x4d, 0x85, 0xc0, 0x74, 0x0e, 0xc4, 0xc1, 0x78, 0x10, 0x00, 0xc5, 0xf8, 0x11, 0x84, 0x24,
        0x90, 0x00, 0x00, 0x00,
    ],
);

fn wrap_if(
    on: bool,
    dll: &str,
    name: &str,
    export: &dyn Fn(&str) -> Option<usize>,
    code: &dyn Fn(usize, usize) -> Vec<u8>,
) -> Option<usize> {
    if !on || !dll.eq_ignore_ascii_case(DLL) || name != BATCHED {
        return None;
    }
    let (batched, prebuild) = (export(BATCHED)?, export(PREBUILD)?);
    let known = |at: usize, (offset, bytes): (usize, &[u8])| code(at + offset, bytes.len()) == bytes;
    if !known(batched, BATCHED_CODE) || !known(prebuild, PREBUILD_CODE) {
        tracing::warn!(
            "structure builder: not the builder whose layout is known; sizes are not answered at once (VICTORY_BVH_SIZES_EARLY)"
        );
        return None;
    }
    ORIGINAL.store(batched, Ordering::Relaxed);
    PREBUILD_FN.store(prebuild, Ordering::Relaxed);
    tracing::info!(
        "structure builder: sizes asked of a batch are answered at once with the largest size (VICTORY_BVH_SIZES_EARLY)"
    );
    Some(batched_early as *const () as usize)
}

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static PREBUILD_FN: AtomicUsize = AtomicUsize::new(0);
/// Slots answered, the bytes of the answers, and those answered with the
/// largest size, since the start.
static ANSWERED: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

type Batched = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const u8);
type Prebuild = unsafe extern "system" fn(*mut c_void, *const u8, *const u8, *mut [u64; 3]);

/// `BuildRaytracingAccelerationStructureBatched2X`, with the sizes answered
/// first (the module).
unsafe extern "system" fn batched_early(this: *mut c_void, list: *mut c_void, count: u32, descs: *const u8) {
    #[cfg(windows)]
    if !descs.is_null() && count > 0 && crate::pipeline::builder_runs() {
        // SAFETY: the title's arguments, as the builder takes them.
        unsafe { answer(this, count, descs) };
    }
    // SAFETY: the builder's own export, kept by `wrap_if`.
    let original: Batched = unsafe { std::mem::transmute::<usize, Batched>(ORIGINAL.load(Ordering::Relaxed)) };
    // SAFETY: the title's call, passed on as it came.
    unsafe { original(this, list, count, descs) }
}

/// Stores the largest size of each build of the batch into its size slots.
///
/// # Safety
/// `descs` holds `count` descriptions of the batch build; `this` is the
/// builder they are given to.
#[cfg(windows)]
unsafe fn answer(this: *mut c_void, count: u32, descs: *const u8) {
    let prebuild = PREBUILD_FN.load(Ordering::Relaxed);
    if prebuild == 0 {
        return;
    }
    // SAFETY: the builder's own export.
    let prebuild: Prebuild = unsafe { std::mem::transmute::<usize, Prebuild>(prebuild) };
    for i in 0..count.min(1 << 16) as usize {
        // SAFETY: the batch's descriptions, which the builder reads too.
        let at = unsafe { descs.add(i * DESC) };
        // SAFETY: as above.
        let desc: [u8; DESC] = unsafe { at.cast::<[u8; DESC]>().read_unaligned() };
        // SAFETY: postbuild descriptions the description names, which the
        // builder reads after the build.
        let slots = slots(&desc, |entry| unsafe { (entry as *const [u8; POSTBUILD]).read_unaligned() });
        if slots.is_empty() {
            continue;
        }
        let mut info = [0u64; 3];
        // SAFETY: the inputs and stream description of the description, as
        // the title passes them to the same function.
        unsafe { prebuild(this, at.add(INPUTS), at.add(STREAM), &mut info) };
        let largest = info[0];
        if !plausible(largest) {
            continue;
        }
        let structure = u64::from_le_bytes(desc[..8].try_into().unwrap());
        for slot in slots {
            if crate::shadow::in_buffer(slot, 8).is_none() || !crate::texture::committed(slot as *const u8, 8) {
                continue;
            }
            // The size that landed for this structure before, if one did;
            // else the largest (the module).
            let size = crate::memory::early_size(slot, structure, largest);
            #[cfg(feature = "diagnostics")]
            trace(structure, slot, largest, size);
            // SAFETY: committed title memory of a title buffer, the slot the
            // builder's program stores the size into.
            unsafe { (slot as *mut u64).write_volatile(size) };
            let n = ANSWERED[0].fetch_add(1, Ordering::Relaxed) + 1;
            let bytes = ANSWERED[1].fetch_add(size, Ordering::Relaxed) + size;
            let first = ANSWERED[2].fetch_add(u64::from(size == largest), Ordering::Relaxed) + u64::from(size == largest);
            if n.is_power_of_two() || n.is_multiple_of(10_000) {
                tracing::info!(
                    n,
                    with_largest = first,
                    mean = bytes / n,
                    "structure builder: sizes answered at once (the largest until a structure's own landed)"
                );
            }
        }
    }
}

/// `VICTORY_BVH_TRACE=1`: each answer.
#[cfg(all(windows, feature = "diagnostics"))]
fn trace(structure: u64, slot: u64, largest: u64, size: u64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static SAID: AtomicU64 = AtomicU64::new(0);
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_BVH_TRACE").is_some_and(|v| v == "1"))
        || SAID.fetch_add(1, Ordering::Relaxed) >= 6000
    {
        return;
    }
    let mut was = [0u8; 8];
    crate::host::copy_mapped(was.as_mut_ptr(), slot as *const u8, 8, false);
    tracing::info!(
        "bvh trace: frame {}: size of {structure:#x} at {slot:#x} answered at once: {:#x} -> {size:#x} (largest {largest:#x})",
        crate::frame::current(),
        u64::from_le_bytes(was)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(count: u32, at: u64) -> [u8; DESC] {
        let mut d = [0u8; DESC];
        d[..8].copy_from_slice(&0x12_3456_7800u64.to_le_bytes());
        d[POSTBUILD_COUNT..POSTBUILD_COUNT + 4].copy_from_slice(&count.to_le_bytes());
        d[POSTBUILD_AT..POSTBUILD_AT + 8].copy_from_slice(&at.to_le_bytes());
        d
    }

    fn entry(slot: u64, kind: u32) -> [u8; POSTBUILD] {
        let mut e = [0u8; POSTBUILD];
        e[..8].copy_from_slice(&slot.to_le_bytes());
        e[8..12].copy_from_slice(&kind.to_le_bytes());
        e
    }

    #[test]
    fn the_size_slots_of_a_description_are_found() {
        // Three postbuild descriptions at 0x1000: compacted size, the
        // serialization's (not a size of this kind), current size.
        let entries = [entry(0x5_0000_0100, 0), entry(0x5_0000_0108, 2), entry(0x5_0000_0110, 3)];
        let read = |at: u64| entries[((at - 0x1000) / POSTBUILD as u64) as usize];
        assert_eq!(slots(&desc(3, 0x1000), read), [0x5_0000_0100, 0x5_0000_0110]);
        // None asked, or no pointer.
        assert!(slots(&desc(0, 0x1000), read).is_empty());
        assert!(slots(&desc(3, 0), read).is_empty());
        // A slot that is not one: no address, not 8-aligned; the kind of
        // tools' visualization.
        assert_eq!(size_slot(&entry(0, 0)), None);
        assert_eq!(size_slot(&entry(0x5_0000_0104, 0)), None);
        assert_eq!(size_slot(&entry(0x5_0000_0100, 1)), None);
    }

    #[test]
    fn only_a_size_a_structure_can_have_is_answered() {
        assert!(plausible(64));
        assert!(plausible(3 << 20));
        assert!(!plausible(0));
        assert!(!plausible(LARGEST + 8));
        assert!(!plausible(65));
    }

    #[test]
    fn only_the_builders_batch_build_is_wrapped() {
        let export = |name: &str| match name {
            BATCHED => Some(0x1800216a0),
            PREBUILD => Some(0x180021880),
            _ => None,
        };
        // The builder's code where it was read.
        let code = |at: usize, len: usize| {
            let (offset, bytes) = if at < 0x180021880 { BATCHED_CODE } else { PREBUILD_CODE };
            let mut image = vec![0xcc; 0x200];
            image[offset..offset + bytes.len()].copy_from_slice(bytes);
            let from = at - if at < 0x180021880 { 0x1800216a0 } else { 0x180021880 };
            image[from..from + len].to_vec()
        };
        assert_eq!(wrap_if(false, DLL, BATCHED, &export, &code), None);
        assert_eq!(wrap_if(true, DLL, PREBUILD, &export, &code), None);
        assert_eq!(wrap_if(true, "other.dll", BATCHED, &export, &code), None);
        // Without the prebuild info it cannot answer.
        assert_eq!(wrap_if(true, DLL, BATCHED, &|name| (name == BATCHED).then_some(1), &code), None);
        // Another builder: its layout is not known.
        assert_eq!(wrap_if(true, DLL, BATCHED, &export, &|_, len| vec![0x90; len]), None);
        assert_eq!(ORIGINAL.load(Ordering::Relaxed), 0);
        let wrapper = wrap_if(true, "xboxbvhbuilder.dll", BATCHED, &export, &code);
        assert_eq!(wrapper, Some(batched_early as *const () as usize));
        assert_eq!(ORIGINAL.load(Ordering::Relaxed), 0x1800216a0);
        assert_eq!(PREBUILD_FN.load(Ordering::Relaxed), 0x180021880);
    }

    #[test]
    fn the_layout_is_the_builders() {
        // Inputs: 24 bytes after the destination; the postbuild count and
        // pointer after the source and scratch addresses; the stream
        // description in the last 16 bytes.
        assert_eq!(INPUTS + 24 + 16, POSTBUILD_COUNT);
        assert_eq!(STREAM + 16, DESC);
    }
}
