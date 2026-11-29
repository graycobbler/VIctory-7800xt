//! What each kind of host D3D12 memory costs the process in private bytes
//! (commit) and where it shows in the address space: a probe run by hand on
//! the card at hand, `cargo test -p victory-gpu memprobe -- --ignored
//! --nocapture`. The memory map line (`copystat`) sorts private regions by
//! protection and size; this tells which of its kinds are the driver's
//! (command memory) and which are buffers of ours, and what memory in the
//! card costs in the PC's commit.
//!
//! RX 7800 XT, driver of 2026-11 (run 2026-11-28): every byte of the card's
//! memory, mapped by the CPU or not, buffer, texture or heap, is a byte of
//! the process's private commit in a write-combined region (the system's
//! room to evict it to), whether it is resident or not; upload buffers and
//! the PC's buffers the card reads cost their size; an empty allocator and
//! list about 0.7 MB.

#![cfg(test)]

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

/// Private bytes (commit) of the process.
fn private() -> i64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as i64
}

/// Committed private bytes at host addresses: write-combined, other.
fn regions() -> [i64; 2] {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_WRITECOMBINE, VirtualQuery};
    let mut out = [0i64; 2];
    let mut at = 0usize;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut m, size_of_val(&m)) } == 0 {
            break;
        }
        if m.State == MEM_COMMIT && m.Type == MEM_PRIVATE {
            out[usize::from(m.Protect & PAGE_WRITECOMBINE == 0)] += m.RegionSize as i64;
        }
        let next = (m.BaseAddress as usize).saturating_add(m.RegionSize);
        if next <= at {
            break;
        }
        at = next;
    }
    out
}

fn mb(v: i64) -> f64 {
    v as f64 / (1 << 20) as f64
}

/// Runs `make`, keeps what it returns, and prints what the process's
/// private bytes and its write-combined and other private regions grew by.
fn probe<T>(what: &str, make: impl FnOnce() -> T) -> T {
    let (p, r) = (private(), regions());
    let kept = make();
    let (p2, r2) = (private(), regions());
    println!(
        "memprobe {what}: private {:+.1} MB, write-combined regions {:+.1} MB, other private regions {:+.1} MB",
        mb(p2 - p),
        mb(r2[0] - r[0]),
        mb(r2[1] - r[1])
    );
    kept
}

#[test]
#[ignore = "a probe of this card's driver, run by hand"]
fn memprobe() {
    let Some(host) = crate::host::host() else {
        return;
    };
    const N: usize = 16;
    const SIZE: u64 = 32 << 20;
    let device = &host.device;
    let _upload = probe("16 upload buffers of 32 MB", || {
        (0..N).filter_map(|_| host.upload_buffer(SIZE)).map(|b| b.0).collect::<Vec<_>>()
    });
    let _shared = probe("16 shared (write-back, the PC's) buffers of 32 MB", || {
        (0..N).filter_map(|_| host.shared_buffer(SIZE)).map(|b| b.0).collect::<Vec<_>>()
    });
    let _mapped = probe("16 buffers of 32 MB in card memory the CPU maps", || {
        (0..N).filter_map(|_| host.mapped_card_buffer(SIZE, true)).map(|b| b.0).collect::<Vec<_>>()
    });
    let _card = probe("16 buffers of 32 MB in the card's own memory", || {
        (0..N).filter_map(|_| host.uav_buffer(SIZE)).collect::<Vec<_>>()
    });
    let heap_of = |kind: D3D12_HEAP_TYPE| D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
    let buffer_desc = |size: u64| D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let committed = |flags: D3D12_HEAP_FLAGS, desc: &D3D12_RESOURCE_DESC| -> Option<ID3D12Resource> {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        unsafe {
            device
                .CreateCommittedResource(&heap_of(D3D12_HEAP_TYPE_DEFAULT), flags, desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r)
                .ok()?
        };
        r
    };
    let _plain = probe("16 default buffers of 32 MB, no flags", || {
        (0..N).filter_map(|_| committed(D3D12_HEAP_FLAG_NONE, &buffer_desc(SIZE))).collect::<Vec<_>>()
    });
    let _not_zeroed = probe("16 default buffers of 32 MB, not zeroed", || {
        (0..N).filter_map(|_| committed(D3D12_HEAP_FLAG_CREATE_NOT_ZEROED, &buffer_desc(SIZE))).collect::<Vec<_>>()
    });
    let texture = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 4096,
        Height: 2048,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let _textures = probe("16 textures of 32 MB (4096x2048 RGBA8)", || {
        (0..N).filter_map(|_| committed(D3D12_HEAP_FLAG_NONE, &texture)).collect::<Vec<_>>()
    });
    let heaps = probe("8 default heaps of 64 MB", || {
        (0..8)
            .filter_map(|_| {
                let mut h: Option<ID3D12Heap> = None;
                // SAFETY: plain creation.
                unsafe {
                    device
                        .CreateHeap(
                            &D3D12_HEAP_DESC {
                                SizeInBytes: 64 << 20,
                                Properties: heap_of(D3D12_HEAP_TYPE_DEFAULT),
                                Alignment: 0,
                                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                            },
                            &mut h,
                        )
                        .ok()?
                };
                h
            })
            .collect::<Vec<_>>()
    });
    probe("the 8 heaps evicted", || {
        let pageable: Vec<Option<ID3D12Pageable>> = heaps.iter().map(|h| windows::core::Interface::cast(h).ok()).collect();
        // SAFETY: heaps of ours nothing uses.
        unsafe { device.Evict(&pageable).unwrap() };
    });
    probe("the 8 heaps released", move || drop(heaps));
    let _reserved = probe("a reserved buffer of 512 MB, no tiles mapped", || {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        unsafe {
            device
                .CreateReservedResource(&buffer_desc(512 << 20), D3D12_RESOURCE_STATE_COMMON, None, &mut r)
                .unwrap()
        };
        r
    });
    // Command memory: allocators with a list each, recorded long.
    let src = host.uav_buffer(1 << 16).unwrap();
    let dst = host.uav_buffer(1 << 16).unwrap();
    let allocators = probe("64 empty direct allocators and lists", || {
        (0..64)
            .map(|_| {
                // SAFETY: plain creation.
                unsafe {
                    let a: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                    let l: ID3D12GraphicsCommandList =
                        device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None).unwrap();
                    l.Close().unwrap();
                    (a, l)
                }
            })
            .collect::<Vec<_>>()
    });
    probe("the same 64 lists each with 20,000 buffer copies recorded", || {
        for (a, l) in &allocators {
            // SAFETY: lists of ours, closed, nothing in flight.
            unsafe {
                a.Reset().unwrap();
                l.Reset(a, None).unwrap();
                for i in 0..20_000u64 {
                    l.CopyBufferRegion(&dst, (i % 1024) * 64, &src, (i % 1000) * 64, 64);
                }
                l.Close().unwrap();
            }
        }
    });
    probe("the same 64 allocators reset (memory kept for the next recording)", || {
        for (a, l) in &allocators {
            // SAFETY: as above; nothing was executed.
            unsafe {
                a.Reset().unwrap();
                l.Reset(a, None).unwrap();
                l.Close().unwrap();
            }
        }
    });
    probe("the 64 allocators and lists released", move || drop(allocators));
}
