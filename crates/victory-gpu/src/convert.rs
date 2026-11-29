//! Copies the title makes between textures of different formats, and views
//! of a texture in a format of another family: said once a kind, and the
//! copies between colour formats made as a draw that converts.
//!
//! The title copies (`CopyResource`, `CopyTextureRegion`) only between
//! textures of one size. At the title's own render scale (2/3, the only one
//! the console runs) its scene targets are never the size of its output, so
//! a pass that takes the scene to the output's size samples it in a shader
//! (`PS_UpsampleCopy*`, the binoculars' zoom), which converts between the
//! two targets' formats as any shader does. With `VICTORY_RENDER_SCALE=1`
//! the two are of one size, and a copy between them is possible where a
//! draw was needed before. D3D12 copies only between formats of one family:
//! between two others (R11G11B10_FLOAT and 8-bit RGBA, say) a copy is
//! invalid, and a card that makes it anyway copies the bits as they are -
//! float bits read as 8-bit channels: rainbow bands in a smooth sky, colour
//! noise elsewhere, the shapes right (the binoculars at render scale 1,
//! 2026-11-28; right at 0.75). An RX 7800 XT does so: R11G11B10_FLOAT
//! cleared to (0.25, 0.5, 1.0) and `CopyResource`d into 8-bit RGBA read
//! back as (64, 3, 28, 120), the float's bits 0x781c0340 (2026-11-28).
//! Suspected, not yet seen in the title's own log: [`note_copy`] says it.
//!
//! With `VICTORY_COPY_CONVERT` (on; `0`: the host's copy, as before) such a
//! copy between two colour formats read and written as numbers (UNORM,
//! SNORM, FLOAT, sRGB: [`float_like`]) is a draw of the source's texels into
//! the destination as a render target, each converted as a shader writing
//! it would. Copies that involve an integer or typeless format stay copies
//! (the title packs light as R32_UINT and reads it as R9G9B9E5: the bits as
//! they are are what it means there).
//!
//! Each kind of copy or view between formats of different families is said
//! once in the log ([`note_copy`], [`note_view`]), with its size and whether
//! that is the size of the picture presented: one run says whether this, or
//! another of them, is where a picture's colours go wrong.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};

use crate::host::HostList;
use crate::object::This;

/// How a copy between two host formats is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyKind {
    /// One format, or one family: the host's copy.
    Plain,
    /// Formats of different families, one of them integer, typeless or
    /// otherwise not a colour read as numbers: the host's copy, the bits as
    /// they are (as before).
    Raw,
    /// Two colour formats of different families: a draw that converts.
    Convert,
}

/// Whether `format` (DXGI) is a typed colour format that a shader reads and
/// writes as numbers (UNORM, SNORM, FLOAT, sRGB), not integers. R9G9B9E5
/// (67), read but never written, is among them for the source side only
/// ([`renderable`]).
pub(crate) fn float_like(format: u32) -> bool {
    matches!(
        format,
        2 | 10 | 11 | 13 | 16 | 24 | 26 | 28 | 29 | 31 | 34 | 35 | 37 | 41 | 49 | 51 | 54 | 56 | 58 | 61 | 63 | 65 | 67 | 87 | 88 | 91 | 93
    )
}

/// Whether a host texture in `format` can be the target of the converting
/// draw: [`float_like`] but R9G9B9E5, which no PC card renders to.
pub(crate) fn renderable(format: u32) -> bool {
    float_like(format) && format != 67
}

/// How a copy from a texture in host format `src` into one in `dst` is
/// made ([`CopyKind`]).
pub(crate) fn copy_kind(dst: u32, src: u32) -> CopyKind {
    use crate::resource::family;
    if dst == src || family(dst) == family(src) {
        CopyKind::Plain
    } else if renderable(dst) && float_like(src) {
        CopyKind::Convert
    } else {
        CopyKind::Raw
    }
}

/// `VICTORY_COPY_CONVERT` (on; `0`: off): see the file.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_COPY_CONVERT").is_none_or(|v| v != "0");
        tracing::info!(on, "copies between textures of colour formats of different families: drawn, converted (VICTORY_COPY_CONVERT)");
        on
    })
}

/// The size of the picture presented last (width, height; 0 before the
/// first), for the lines that say whether a texture is of that size.
static PRESENTED: AtomicU64 = AtomicU64::new(0);

/// The host presents a picture of `width` x `height`.
pub(crate) fn presented(width: u64, height: u32) {
    let packed = (width.min(u64::from(u32::MAX)) << 32) | u64::from(height);
    if PRESENTED.load(Relaxed) != packed {
        PRESENTED.store(packed, Relaxed);
    }
}

/// The output's size: the picture presented last, else `VICTORY_OUTPUT`.
pub(crate) fn output_size() -> Option<(u64, u32)> {
    let packed = PRESENTED.load(Relaxed);
    if packed != 0 {
        return Some((packed >> 32, packed as u32));
    }
    parse_size(&std::env::var("VICTORY_OUTPUT").ok()?)
}

fn parse_size(spec: &str) -> Option<(u64, u32)> {
    let (w, h) = spec.trim().split_once(['x', 'X'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Whether `width` x `height` is the output's size.
pub(crate) fn output_sized(width: u64, height: u32) -> bool {
    output_size() == Some((width, height))
}

/// A kind of copy or view said: what, how, then its numbers.
type Kind = (&'static str, &'static str, Vec<u64>);

/// Whether a kind is said for the first time (at most 128 kinds of each).
fn first_time(said: &Mutex<BTreeSet<Kind>>, kind: Kind) -> bool {
    let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
    said.len() < 128 && said.insert(kind)
}

/// A copy the title makes from `src` into `dst` (title textures) whose host
/// copies are in different formats or whose title formats differ: said once
/// a kind (`how`: what is done with it).
pub(crate) fn note_copy(
    what: &'static str,
    dst: This,
    to: &D3D12_RESOURCE_DESC,
    src: This,
    from: &D3D12_RESOURCE_DESC,
    how: &'static str,
) {
    let title = |t: This| crate::resource::texture_kind(t).map_or(0, |k| k.2);
    let (title_dst, title_src) = (title(dst), title(src));
    if to.Format == from.Format && title_dst == title_src {
        return;
    }
    static SAID: Mutex<BTreeSet<Kind>> = Mutex::new(BTreeSet::new());
    let kind = vec![
        to.Width,
        u64::from(to.Height),
        to.Format.0 as u64,
        from.Width,
        u64::from(from.Height),
        from.Format.0 as u64,
        u64::from(title_dst),
        u64::from(title_src),
    ];
    if !first_time(&SAID, (what, how, kind)) {
        return;
    }
    let same_size = to.Width == from.Width && to.Height == from.Height;
    tracing::info!(
        what,
        how,
        dst = ?dst,
        src = ?src,
        width = to.Width,
        height = to.Height,
        src_width = from.Width,
        src_height = from.Height,
        dst_format = to.Format.0,
        src_format = from.Format.0,
        dst_title_format = title_dst,
        src_title_format = title_src,
        same_size,
        output_sized = output_sized(to.Width, to.Height),
        output = ?output_size(),
        "format pair: a copy between textures of different formats (dst_format, src_format: the host's; the title's after them)"
    );
}

/// A view (`what`: render target, shader, unordered) of a texture of
/// `width` x `height` in host format `own`, in `view`, a format of another
/// family: said once a kind. The host makes no such view valid (it is
/// left null, or the card reads the bits as it likes).
pub(crate) fn note_view(what: &'static str, title: This, width: u64, height: u32, view: u32, own: u32, done: &'static str) {
    static SAID: Mutex<BTreeSet<Kind>> = Mutex::new(BTreeSet::new());
    if !first_time(&SAID, (what, done, vec![width, u64::from(height), u64::from(view), u64::from(own)])) {
        return;
    }
    tracing::info!(
        what,
        done,
        resource = ?title,
        width,
        height,
        view_format = view,
        texture_format = own,
        output_sized = output_sized(width, height),
        output = ?output_size(),
        "format pair: a view of a texture in a format of another family"
    );
}

/// Copies drawn ([`copy`]) since the start, and those the draw could not
/// make (copied as before).
pub(crate) static DRAWN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0), visibility=SHADER_VISIBILITY_PIXEL)"
Texture2D<float4> source : register(t0);
cbuffer Place : register(b0) { int2 offset; int2 unused; };
[RootSignature(RS)]
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
[RootSignature(RS)]
float4 ps(float4 at : SV_Position) : SV_Target {
    return source.Load(int3(int2(at.xy) + offset, 0));
}
"#;

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; the out pointer is
    // ours.
    unsafe {
        D3DCompile(SOURCE.as_ptr().cast(), SOURCE.len(), s!("convert"), None, None, entry, target, 0, 0, &mut code, None)?;
    }
    code.ok_or_else(windows::core::Error::empty)
}

/// The converting draw's root signature, shaders, a pipeline per target
/// format and a ring of shader-visible source views.
struct Converter {
    root: ID3D12RootSignature,
    vs: ID3DBlob,
    ps: ID3DBlob,
    pipelines: Mutex<HashMap<i32, ID3D12PipelineState>>,
    views: ID3D12DescriptorHeap,
    step: usize,
    next: AtomicU32,
}

// SAFETY: D3D12 objects are free-threaded; the blobs are only read.
unsafe impl Send for Converter {}
// SAFETY: as above.
unsafe impl Sync for Converter {}

/// Source views in the ring: one per copy drawn, reused after this many
/// (far more than copies of this kind in the lists in flight).
const RING: u32 = 1024;

impl Converter {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let (vs, ps) = (compile(s!("vs"), s!("vs_5_1"))?, compile(s!("ps"), s!("ps_5_1"))?);
        // SAFETY: the blob's own bytes; plain creation calls.
        unsafe {
            let bytes = std::slice::from_raw_parts(vs.GetBufferPointer().cast::<u8>(), vs.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: RING,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            Ok(Self { root, vs, ps, pipelines: Mutex::new(HashMap::new()), views, step, next: AtomicU32::new(0) })
        }
    }

    fn pipeline(&self, device: &ID3D12Device, format: DXGI_FORMAT) -> windows::core::Result<ID3D12PipelineState> {
        let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = pipelines.get(&format.0) {
            return Ok(p.clone());
        }
        let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
            // SAFETY: the blob lives in `self`.
            pShaderBytecode: unsafe { b.GetBufferPointer() },
            // SAFETY: as above.
            BytecodeLength: unsafe { b.GetBufferSize() },
        };
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&self.root) },
            VS: code(&self.vs),
            PS: code(&self.ps),
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        desc.RTVFormats[0] = format;
        desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        // SAFETY: a full description whose pointers live through the call.
        let made: ID3D12PipelineState = unsafe { device.CreateGraphicsPipelineState(&desc)? };
        pipelines.insert(format.0, made.clone());
        Ok(made)
    }
}

fn converter() -> Option<&'static Converter> {
    static MADE: std::sync::OnceLock<Option<Converter>> = std::sync::OnceLock::new();
    MADE.get_or_init(|| {
        let host = crate::host::host()?;
        match Converter::new(&host.device) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "no converting copies: the draw could not be made");
                None
            }
        }
    })
    .as_ref()
}

/// What of the source a converting copy reads and where it writes: the
/// subresources (mip levels: textures of one layer only), the source's
/// rectangle and where its corner lands in the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Region {
    pub(crate) dst_mip: u32,
    pub(crate) src_mip: u32,
    pub(crate) x: u32,
    pub(crate) y: u32,
    /// left, top, right, bottom of the source; `None`: the whole level.
    pub(crate) rect: Option<[u32; 4]>,
}

/// Whether a host texture is one the draw handles: a 2D texture of one
/// layer and one sample.
fn simple(d: &D3D12_RESOURCE_DESC) -> bool {
    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.DepthOrArraySize == 1 && d.SampleDesc.Count == 1
}

/// The draw's rectangle in the destination (left, top, right, bottom) and
/// the offset from a destination texel to its source texel, for `region`,
/// clipped to both levels' sizes (`dst` and `src`: width, height). `None`
/// if nothing is left.
pub(crate) fn placement(region: &Region, dst: (u32, u32), src: (u32, u32)) -> Option<([u32; 4], [i32; 2])> {
    let [left, top, right, bottom] = region.rect.unwrap_or([0, 0, src.0, src.1]);
    let (right, bottom) = (right.min(src.0), bottom.min(src.1));
    if left >= right || top >= bottom {
        return None;
    }
    let (x, y) = (region.x, region.y);
    let rect = [x, y, (x + (right - left)).min(dst.0), (y + (bottom - top)).min(dst.1)];
    if rect[0] >= rect[2] || rect[1] >= rect[3] {
        return None;
    }
    Some((rect, [left as i32 - x as i32, top as i32 - y as i32]))
}

/// Records into `list` the copy of title texture `src` (host copy `from`)
/// into `dst` (host copy `to`) as a draw that converts each texel from the
/// source's format to the destination's; `region` `None`: every level
/// (`CopyResource`). False if the draw cannot be made here (the caller
/// copies as before): textures of several layers or samples, a destination
/// the host does not render to, a source the host does not read.
/// Leaves the destination as a render target and the source as a shader
/// resource; the caller puts the list's own bindings back
/// (`crate::draw::State::replay`).
pub(crate) fn copy(list: &HostList, dst: This, to: &ID3D12Resource, src: This, from: &ID3D12Resource, region: Option<Region>) -> bool {
    const RENDER_TARGET: u32 = 0x4;
    const PIXEL_SHADER_RESOURCE: u32 = 0x80;
    let Some(host) = crate::host::host() else { return false };
    // SAFETY: live textures.
    let (of_to, of_from) = unsafe { (to.GetDesc(), from.GetDesc()) };
    let fits = simple(&of_to)
        && simple(&of_from)
        && of_to.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)
        && !of_from.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
        && renderable(of_to.Format.0 as u32)
        && float_like(of_from.Format.0 as u32);
    let Some(converter) = converter().filter(|_| fits) else {
        DRAWN[1].fetch_add(1, Relaxed);
        return false;
    };
    let Ok(pipeline) = converter.pipeline(&host.device, of_to.Format) else {
        DRAWN[1].fetch_add(1, Relaxed);
        return false;
    };
    let levels = |d: &D3D12_RESOURCE_DESC| u32::from(d.MipLevels).max(1);
    let size = |d: &D3D12_RESOURCE_DESC, mip: u32| (((d.Width >> mip).max(1)) as u32, (d.Height >> mip).max(1));
    let regions: Vec<Region> = match region {
        Some(r) => vec![r],
        None => (0..levels(&of_to).min(levels(&of_from)))
            .map(|mip| Region { dst_mip: mip, src_mip: mip, x: 0, y: 0, rect: None })
            .collect(),
    };
    if regions.iter().any(|r| r.dst_mip >= levels(&of_to) || r.src_mip >= levels(&of_from)) {
        DRAWN[1].fetch_add(1, Relaxed);
        return false;
    }
    crate::list::ensure_state(list, src, PIXEL_SHADER_RESOURCE);
    crate::list::ensure_state(list, dst, RENDER_TARGET);
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("converting copy of {src:?} (f{}) into {dst:?} (f{})", of_from.Format.0, of_to.Format.0));
    let cpu = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a live heap of ours.
        ptr: unsafe { converter.views.GetCPUDescriptorHandleForHeapStart() }.ptr + i as usize * converter.step,
    };
    let gpu = |i: u32| D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: as above.
        ptr: unsafe { converter.views.GetGPUDescriptorHandleForHeapStart() }.ptr + u64::from(i) * converter.step as u64,
    };
    // SAFETY: an open list; live textures in the states set above; slots of
    // our heap that no list in flight reads any more (`RING`).
    unsafe {
        let cmds = &*list.list;
        cmds.SetDescriptorHeaps(&[Some(converter.views.clone())]);
        cmds.SetGraphicsRootSignature(&converter.root);
        cmds.SetPipelineState(&pipeline);
        cmds.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        for r in &regions {
            let Some((rect, offset)) = placement(r, size(&of_to, r.dst_mip), size(&of_from, r.src_mip)) else {
                continue;
            };
            let slot = converter.next.fetch_add(1, Relaxed) % RING;
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: of_from.Format,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: r.src_mip, MipLevels: 1, ..Default::default() },
                },
            };
            host.device.CreateShaderResourceView(from, Some(&view), cpu(slot));
            let target = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: of_to.Format,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_RTV { MipSlice: r.dst_mip, PlaneSlice: 0 },
                },
            };
            let rtv = host.rtv(Some(to), Some(&target));
            let (w, h) = size(&of_to, r.dst_mip);
            cmds.OMSetRenderTargets(1, Some(&rtv), false, None);
            cmds.SetGraphicsRootDescriptorTable(1, gpu(slot));
            cmds.SetGraphicsRoot32BitConstants(0, 2, offset.as_ptr().cast(), 0);
            cmds.RSSetViewports(&[D3D12_VIEWPORT { Width: w as f32, Height: h as f32, MaxDepth: 1.0, ..Default::default() }]);
            cmds.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: rect[0] as i32,
                top: rect[1] as i32,
                right: rect[2] as i32,
                bottom: rect[3] as i32,
            }]);
            cmds.DrawInstanced(3, 1, 0, 0);
        }
    }
    DRAWN[0].fetch_add(1, Relaxed);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const R11G11B10_FLOAT: u32 = 26;
    const RGBA8_UNORM: u32 = 28;
    const RGBA8_SRGB: u32 = 29;
    const RGB10A2_UNORM: u32 = 24;
    const RGBA16_FLOAT: u32 = 10;
    const R32_UINT: u32 = 42;
    const R9G9B9E5: u32 = 67;
    const RGBA8_TYPELESS: u32 = 27;

    #[test]
    fn copies_between_colour_families_convert() {
        // The scene's HDR colour into a post pass's 8-bit target and back.
        assert_eq!(copy_kind(RGBA8_UNORM, R11G11B10_FLOAT), CopyKind::Convert);
        assert_eq!(copy_kind(R11G11B10_FLOAT, RGBA8_UNORM), CopyKind::Convert);
        assert_eq!(copy_kind(RGB10A2_UNORM, RGBA16_FLOAT), CopyKind::Convert);
        assert_eq!(copy_kind(RGBA8_SRGB, R9G9B9E5), CopyKind::Convert);
        // One format or one family: the host's copy.
        assert_eq!(copy_kind(RGBA8_UNORM, RGBA8_UNORM), CopyKind::Plain);
        assert_eq!(copy_kind(RGBA8_SRGB, RGBA8_UNORM), CopyKind::Plain);
        assert_eq!(copy_kind(RGBA8_TYPELESS, RGBA8_UNORM), CopyKind::Plain);
        // Integers, typeless of another family, and R9G9B9E5 as a target:
        // the bits as they are (the packed light).
        assert_eq!(copy_kind(R9G9B9E5, R32_UINT), CopyKind::Raw);
        assert_eq!(copy_kind(R32_UINT, R11G11B10_FLOAT), CopyKind::Raw);
        assert_eq!(copy_kind(R9G9B9E5, RGBA16_FLOAT), CopyKind::Raw);
        assert_eq!(copy_kind(RGBA8_TYPELESS, R11G11B10_FLOAT), CopyKind::Raw);
    }

    #[test]
    fn the_draw_covers_the_copied_rectangle() {
        let whole = Region { dst_mip: 0, src_mip: 0, x: 0, y: 0, rect: None };
        assert_eq!(placement(&whole, (2560, 1440), (2560, 1440)), Some(([0, 0, 2560, 1440], [0, 0])));
        // A box of the source placed elsewhere in the destination.
        let boxed = Region { dst_mip: 0, src_mip: 0, x: 100, y: 50, rect: Some([10, 20, 110, 70]) };
        assert_eq!(placement(&boxed, (2560, 1440), (2560, 1440)), Some(([100, 50, 200, 100], [-90, -30])));
        // Clipped to the destination; nothing left.
        let edge = Region { dst_mip: 0, src_mip: 0, x: 2500, y: 0, rect: Some([0, 0, 100, 10]) };
        assert_eq!(placement(&edge, (2560, 1440), (2560, 1440)), Some(([2500, 0, 2560, 10], [-2500, 0])));
        let empty = Region { dst_mip: 0, src_mip: 0, x: 0, y: 0, rect: Some([5, 5, 5, 9]) };
        assert_eq!(placement(&empty, (64, 64), (64, 64)), None);
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_size("2560x1440"), Some((2560, 1440)));
        assert_eq!(parse_size(" 1920X1080 "), Some((1920, 1080)));
        assert_eq!(parse_size("1080p"), None);
    }

    /// The draw converts: an R11G11B10_FLOAT texture copied into an 8-bit
    /// RGBA one reads back as the numbers it held (a copy of the bits would
    /// not), on the card the tests run on.
    #[test]
    fn a_float_texture_copied_into_8_bit_reads_its_values() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping: no D3D12 device");
            return;
        };
        let texture = |format: DXGI_FORMAT, state: D3D12_RESOURCE_STATES| -> ID3D12Resource {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 4,
                Height: 2,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut made = None;
            // SAFETY: plain creation.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        state,
                        None,
                        &mut made,
                    )
                    .unwrap()
            };
            made.unwrap()
        };
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let source = texture(DXGI_FORMAT(R11G11B10_FLOAT as i32), target);
        let dest = texture(DXGI_FORMAT_R8G8B8A8_UNORM, target);
        let list = host.new_list().unwrap();
        let converter = converter().expect("the converting draw");
        let pipeline = converter.pipeline(&host.device, DXGI_FORMAT_R8G8B8A8_UNORM).unwrap();
        // A readback buffer of 2 rows of 256 bytes.
        let buffer = {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 512,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut made,
                    )
                    .unwrap()
            };
            made.unwrap()
        };
        let cmds = &*list.list;
        // SAFETY: an open list of ours and live resources.
        unsafe {
            // 0.25, 0.5, 1.0 in the float texture.
            cmds.ClearRenderTargetView(host.rtv(Some(&source), None), &[0.25, 0.5, 1.0, 1.0], None);
            cmds.ResourceBarrier(&[crate::host::transition(&source, target, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
            // The draw as `copy` records it, without a title texture.
            let slot = converter.next.fetch_add(1, Relaxed) % RING;
            let start = converter.views.GetCPUDescriptorHandleForHeapStart().ptr + slot as usize * converter.step;
            host.device.CreateShaderResourceView(&source, None, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start });
            let rtv = host.rtv(Some(&dest), None);
            cmds.OMSetRenderTargets(1, Some(&rtv), false, None);
            cmds.SetDescriptorHeaps(&[Some(converter.views.clone())]);
            cmds.SetGraphicsRootSignature(&converter.root);
            cmds.SetPipelineState(&pipeline);
            cmds.SetGraphicsRootDescriptorTable(
                1,
                D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: converter.views.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(slot) * converter.step as u64,
                },
            );
            cmds.SetGraphicsRoot32BitConstants(0, 2, [0i32, 0].as_ptr().cast(), 0);
            cmds.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cmds.RSSetViewports(&[D3D12_VIEWPORT { Width: 4.0, Height: 2.0, MaxDepth: 1.0, ..Default::default() }]);
            cmds.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, top: 0, right: 4, bottom: 2 }]);
            cmds.DrawInstanced(3, 1, 0, 0);
            cmds.ResourceBarrier(&[crate::host::transition(&dest, target, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Width: 4, Height: 2, Depth: 1, RowPitch: 256 },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffer),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&dest),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            cmds.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let rows = std::slice::from_raw_parts(mapped.cast::<u8>(), 512);
            let pixels = [&rows[0..16], &rows[256..272]].concat();
            buffer.Unmap(0, None);
            for texel in pixels.chunks(4) {
                for (got, want) in texel.iter().zip([64u8, 128, 255, 255]) {
                    assert!(got.abs_diff(want) <= 1, "converted texels {pixels:?}");
                }
            }
        }
    }
}
