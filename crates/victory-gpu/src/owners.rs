//! Our D3D12 buffers alive, by where their memory is, for the memory line by
//! owner (diagnostics): the `MADE` counters of `crate::host` say what was
//! made since the start, not what is alive, and the map walk sees the
//! driver's regions without their owners. Each buffer made by the host's
//! buffer calls is counted here until the device lets it go (an object of
//! ours its private data holds says so, as `crate::book`'s does).
//!
//! What a kind costs the PC (`host::memprobe`, RX 7800 XT): every kind, the
//! card's own memory too, is that many bytes of the process's private
//! commit; only the PC's kinds take physical memory as they are written.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::{ID3D12Object, ID3D12Resource};
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Where a buffer's memory is.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// The upload heap (the PC's memory, write-combined).
    Upload = 0,
    /// The PC's memory, write-back, that shaders read and write (host
    /// copies' CPU sides, windows of title memory).
    Shared = 1,
    /// The read-back heap.
    ReadBack = 2,
    /// The card's memory the CPU maps.
    CardMapped = 3,
    /// The card's own memory.
    Card = 4,
}

pub(crate) const KINDS: usize = 5;

/// A slot past the kinds that only a test counts in.
#[cfg(test)]
const TESTS: usize = KINDS;

/// Per kind: buffers alive, and their bytes (and the tests' slot).
static LIVE: [[AtomicU64; 2]; KINDS + 1] = [const { [const { AtomicU64::new(0) }; 2] }; KINDS + 1];

/// Buffers alive and their bytes, by [`Kind`].
pub(crate) fn live() -> [[u64; 2]; KINDS] {
    std::array::from_fn(|k| [LIVE[k][0].load(Ordering::Relaxed), LIVE[k][1].load(Ordering::Relaxed)])
}

#[repr(C)]
struct Notice {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    kind: usize,
    bytes: u64,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}
static NOTICE: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Notice>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Notice>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Notice>());
            LIVE[gone.kind][0].fetch_sub(1, Ordering::Relaxed);
            LIVE[gone.kind][1].fetch_sub(gone.bytes, Ordering::Relaxed);
        }
        left
    }
}

/// Counts `buffer` of `bytes` as `kind` while it lives.
pub(crate) fn made(buffer: &ID3D12Resource, kind: Kind, bytes: u64) {
    counted(buffer, kind as usize, bytes);
}

fn counted(buffer: &ID3D12Resource, k: usize, bytes: u64) {
    const KEY: GUID = GUID::from_u128(0x7b1e_43a0_5d2c_4e8f_9a61_0c3d_52e8_f417);
    let Ok(object) = buffer.cast::<ID3D12Object>() else { return };
    // Rounded as the device places a buffer (64 KiB).
    let bytes = bytes.max(1).next_multiple_of(64 << 10);
    let notice = Box::into_raw(Box::new(Notice { methods: &NOTICE.0, references: AtomicU32::new(1), kind: k, bytes }));
    LIVE[k][0].fetch_add(1, Ordering::Relaxed);
    LIVE[k][1].fetch_add(bytes, Ordering::Relaxed);
    // SAFETY: a COM object of ours with one reference, which this drops; the
    // object takes its own and releases it when it goes.
    unsafe {
        let notice = IUnknown::from_raw(notice.cast());
        if object.SetPrivateDataInterface(&KEY, &notice).is_err() {
            // Not counted after all: `notice` goes now and takes it back.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer is counted while it lives, and not after (in the slot only
    /// this test uses: other tests make buffers meanwhile).
    #[test]
    fn a_buffer_is_counted_while_it_lives() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let (buffer, _) = host.upload_buffer(1 << 16).unwrap();
        let count = || [LIVE[TESTS][0].load(Ordering::Relaxed), LIVE[TESTS][1].load(Ordering::Relaxed)];
        counted(&buffer, TESTS, (3 << 20) + 5);
        assert_eq!(count(), [1, 3 << 20 | 64 << 10], "rounded to 64 KiB");
        let again = buffer.clone();
        drop(buffer);
        assert_eq!(count()[0], 1, "alive while a reference is");
        drop(again);
        assert_eq!(count(), [0, 0]);
    }
}
