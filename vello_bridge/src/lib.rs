#[cfg(target_os = "windows")]
use core::num::NonZeroIsize;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
#[cfg(unix)]
use raw_window_handle::{
    WaylandDisplayHandle, WaylandWindowHandle, XlibDisplayHandle, XlibWindowHandle,
};
#[cfg(target_os = "windows")]
use raw_window_handle::{Win32WindowHandle, WindowsDisplayHandle};
use std::collections::{HashMap, VecDeque};
use std::os::raw::c_void;
use std::ptr;
#[cfg(unix)]
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock};
use vello::kurbo::{Affine, BezPath, Cap, Circle, Join, Line, Rect, RoundedRect, Stroke};
use vello::peniko::{
    Blob, Brush, Color, Extend, Fill, FontData, Gradient, ImageAlphaType, ImageBrush, ImageData,
    ImageFormat, ImageQuality,
};
use vello::wgpu::{
    Backends, BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout,
    BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingResource, BindingType, Buffer,
    BufferDescriptor, BufferUsages, ColorTargetState, ColorWrites, CommandEncoderDescriptor,
    Device, DeviceDescriptor, Extent3d, FragmentState, FrontFace, Instance, InstanceDescriptor,
    LoadOp, MapMode, Operations, Origin3d, PipelineLayoutDescriptor, PollType, PowerPreference,
    PresentMode, PrimitiveState, PrimitiveTopology, Queue, RenderPassColorAttachment,
    RenderPassDescriptor, RenderPipeline, RenderPipelineDescriptor, RequestAdapterOptions,
    ShaderModuleDescriptor, ShaderSource, ShaderStages, StoreOp, Surface, SurfaceConfiguration,
    SurfaceError, SurfaceTargetUnsafe, TexelCopyBufferInfo, TexelCopyBufferLayout,
    TexelCopyTextureInfo, Texture, TextureAspect, TextureDescriptor, TextureDimension,
    TextureFormat, TextureSampleType, TextureUsages, TextureView, TextureViewDescriptor,
    TextureViewDimension, VertexState,
};
use vello::{AaConfig, AaSupport, Glyph, RenderParams, Renderer, RendererOptions, Scene};

struct CachedFont {
    font_data: FontData,
    units_per_em: f32,
    ascii_gids: [u32; 128],
    ascii_advances: [f32; 128],
    bold_location: Vec<skrifa::instance::NormalizedCoord>,
    bold_coords_i16: Vec<i16>,
    bold_ascii_advances: [f32; 128],
}

fn cached_font(font_bytes: *const u8, font_len: usize, font_index: u32) -> Arc<CachedFont> {
    static CACHE: OnceLock<Mutex<HashMap<(usize, usize, u32), Arc<CachedFont>>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (font_bytes as usize, font_len, font_index);
    {
        let map = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = map.get(&key) {
            return Arc::clone(f);
        }
    }

    let bytes = unsafe { std::slice::from_raw_parts(font_bytes, font_len) };
    let owned = bytes.to_vec();
    let mut units_per_em = 0.0f32;
    let mut ascii_gids = [0u32; 128];
    let mut ascii_advances = [0.0f32; 128];
    let mut bold_location: Vec<skrifa::instance::NormalizedCoord> = Vec::new();
    let mut bold_coords_i16: Vec<i16> = Vec::new();
    let mut bold_ascii_advances = [0.0f32; 128];

    if let Ok(font_ref) = skrifa::FontRef::from_index(&owned, font_index) {
        use skrifa::instance::{LocationRef, Size};
        use skrifa::MetadataProvider;
        let upem = font_ref.metrics(Size::unscaled(), LocationRef::default()).units_per_em as f32;
        if upem > 0.0 {
            units_per_em = upem;
            let charmap = font_ref.charmap();
            let metrics = font_ref.glyph_metrics(Size::unscaled(), LocationRef::default());
            for cp in 0u8..128u8 {
                if let Some(gid) = charmap.map(cp as char) {
                    ascii_gids[cp as usize] = gid.to_u32();
                    ascii_advances[cp as usize] = metrics.advance_width(gid).unwrap_or(0.0);
                }
            }
            bold_ascii_advances = ascii_advances;

            // Detect variable font `wght` axis so bold headings render genuine Bold outlines.
            let axes = font_ref.axes();
            if let Some(wght) = axes.get_by_tag(skrifa::Tag::new(b"wght")) {
                if wght.max_value() >= 550.0 && wght.default_value() < 550.0 {
                    let target_w = 650.0f32.clamp(wght.min_value(), wght.max_value());
                    let loc = axes.location([("wght", target_w)]);
                    if !loc.coords().iter().all(|c| c.to_bits() == 0) {
                        bold_location = loc.coords().to_vec();
                        bold_coords_i16 = bold_location.iter().map(|c| c.to_bits()).collect();
                        let bmetrics = font_ref
                            .glyph_metrics(Size::unscaled(), LocationRef::new(&bold_location));
                        for cp in 0u8..128u8 {
                            if let Some(gid) = charmap.map(cp as char) {
                                bold_ascii_advances[cp as usize] =
                                    bmetrics.advance_width(gid).unwrap_or(0.0);
                            }
                        }
                    }
                }
            }
        }
    }

    let blob = Blob::new(Arc::new(owned));
    let entry = Arc::new(CachedFont {
        font_data: FontData::new(blob, font_index),
        units_per_em,
        ascii_gids,
        ascii_advances,
        bold_location,
        bold_coords_i16,
        bold_ascii_advances,
    });

    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&key) {
        return Arc::clone(existing);
    }
    map.insert(key, Arc::clone(&entry));
    entry
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct ImageCacheKey {
    ptr: usize,
    nbytes: usize,
    src_w: u32,
    src_h: u32,
    hash64: u64,
}

struct ImageCacheEntry {
    image: ImageData,
    bytes: usize,
    stamp: u64,
}

struct ImageCache {
    map: HashMap<ImageCacheKey, ImageCacheEntry>,
    order: VecDeque<(ImageCacheKey, u64)>,
    total_bytes: usize,
    next_stamp: u64,
}

impl ImageCache {
    const MAX_ENTRIES: usize = 128;
    const MAX_BYTES: usize = 64 * 1024 * 1024;

    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            next_stamp: 1,
        }
    }

    fn get_or_insert(&mut self, src_w: u32, src_h: u32, slice: &[u8]) -> ImageData {
        let key = ImageCacheKey {
            ptr: slice.as_ptr() as usize,
            nbytes: slice.len(),
            src_w,
            src_h,
            hash64: fast_sample_hash64(slice),
        };
        let stamp = self.next_stamp;
        self.next_stamp = self.next_stamp.wrapping_add(1).max(1);

        if let Some(entry) = self.map.get_mut(&key) {
            entry.stamp = stamp;
            self.order.push_back((key, stamp));
            return entry.image.clone();
        }

        let mut premul = slice.to_vec();
        let mut i = 0usize;
        while i + 3 < premul.len() {
            let a = premul[i + 3] as u32;
            if a == 0 {
                premul[i] = 0;
                premul[i + 1] = 0;
                premul[i + 2] = 0;
            } else if a < 255 {
                premul[i] = ((premul[i] as u32 * a + 127) / 255) as u8;
                premul[i + 1] = ((premul[i + 1] as u32 * a + 127) / 255) as u8;
                premul[i + 2] = ((premul[i + 2] as u32 * a + 127) / 255) as u8;
            }
            i += 4;
        }
        let data: Box<[u8]> = premul.into_boxed_slice();
        let image = ImageData {
            data: Blob::new(Arc::new(data)),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
            width: src_w,
            height: src_h,
        };
        let bytes = slice.len();
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.map.insert(
            key,
            ImageCacheEntry {
                image: image.clone(),
                bytes,
                stamp,
            },
        );
        self.order.push_back((key, stamp));

        while self.map.len() > Self::MAX_ENTRIES || self.total_bytes > Self::MAX_BYTES {
            let Some((old_key, old_stamp)) = self.order.pop_front() else {
                break;
            };
            if let Some(existing) = self.map.get(&old_key) {
                if existing.stamp == old_stamp {
                    if let Some(removed) = self.map.remove(&old_key) {
                        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                    }
                }
            }
        }
        image
    }
}

fn fast_sample_hash64(slice: &[u8]) -> u64 {
    let len = slice.len();
    let mut h: u64 = 0xcbf29ce484222325 ^ (len as u64);
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x100000001b3);
    };
    if len == 0 {
        return h;
    }
    let samples = 64usize;
    let step = (len / samples).max(1);
    let mut i = 0usize;
    while i < len {
        let end = (i + 8).min(len);
        let mut word = [0u8; 8];
        let chunk = &slice[i..end];
        word[..chunk.len()].copy_from_slice(chunk);
        mix(&mut h, u64::from_le_bytes(word));
        i += step;
    }
    let tail_start = len.saturating_sub(8);
    let mut tail = [0u8; 8];
    let tail_chunk = &slice[tail_start..len];
    tail[..tail_chunk.len()].copy_from_slice(tail_chunk);
    mix(&mut h, u64::from_le_bytes(tail));
    h
}

fn cached_image(src_w: u32, src_h: u32, slice: &[u8]) -> ImageData {
    static CACHE: OnceLock<Mutex<ImageCache>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(ImageCache::new()));
    let mut cache = lock.lock().unwrap_or_else(|e| e.into_inner());
    cache.get_or_insert(src_w, src_h, slice)
}

#[repr(C)]
pub enum VelloBackend {
    All = 0,
    Vulkan = 1,
    Dx12 = 2,
    Dx11 = 3,
    Metal = 4,
    Gl = 5,
    BrowserWebGpu = 6,
}

struct GpuImageEntry {
    image: ImageData,
    bytes: usize,
    stamp: u64,
}

struct GpuImageCache {
    map: HashMap<u64, GpuImageEntry>,
    order: VecDeque<(u64, u64)>,
    total_bytes: usize,
    next_stamp: u64,
}

impl GpuImageCache {
    const MAX_ENTRIES: usize = 128;
    const MAX_BYTES: usize = 64 * 1024 * 1024;

    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            next_stamp: 1,
        }
    }

    fn ensure_uploaded(
        &mut self,
        device: &Device,
        queue: &Queue,
        renderer: &mut Renderer,
        images: &[ImageData],
    ) {
        for img in images {
            let id = img.data.id();
            let stamp = self.next_stamp;
            self.next_stamp = self.next_stamp.wrapping_add(1).max(1);
            if let Some(entry) = self.map.get_mut(&id) {
                entry.stamp = stamp;
                self.order.push_back((id, stamp));
                continue;
            }
            if img.width == 0 || img.height == 0 {
                continue;
            }
            let tex = device.create_texture(&TextureDescriptor {
                label: Some("Vello Cached Image"),
                size: Extent3d {
                    width: img.width,
                    height: img.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::Rgba8Unorm,
                usage: TextureUsages::COPY_SRC
                    | TextureUsages::COPY_DST
                    | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            queue.write_texture(
                TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: Origin3d::ZERO,
                    aspect: TextureAspect::All,
                },
                img.data.as_ref(),
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(img.width * 4),
                    rows_per_image: Some(img.height),
                },
                Extent3d {
                    width: img.width,
                    height: img.height,
                    depth_or_array_layers: 1,
                },
            );
            renderer.override_image(
                img,
                Some(vello::wgpu::TexelCopyTextureInfoBase {
                    texture: tex,
                    mip_level: 0,
                    origin: Origin3d::ZERO,
                    aspect: TextureAspect::All,
                }),
            );
            let bytes = img.data.as_ref().len();
            self.total_bytes = self.total_bytes.saturating_add(bytes);
            self.map.insert(
                id,
                GpuImageEntry {
                    image: img.clone(),
                    bytes,
                    stamp,
                },
            );
            self.order.push_back((id, stamp));

            while self.map.len() > Self::MAX_ENTRIES || self.total_bytes > Self::MAX_BYTES {
                let Some((old_id, old_stamp)) = self.order.pop_front() else {
                    break;
                };
                if let Some(existing) = self.map.get(&old_id) {
                    if existing.stamp == old_stamp {
                        if let Some(removed) = self.map.remove(&old_id) {
                            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                            renderer.override_image(&removed.image, None);
                        }
                    }
                }
            }
        }
    }

    fn clear(&mut self, renderer: &mut Renderer) {
        for (_, entry) in self.map.drain() {
            renderer.override_image(&entry.image, None);
        }
        self.order.clear();
        self.total_bytes = 0;
    }
}

#[inline]
fn bucket_dim(v: u32, max_dim: u32) -> u32 {
    let clamped = v.max(1);
    let rounded = clamped.saturating_add(255) & !255u32;
    rounded.min(max_dim.max(1)).max(clamped.min(max_dim.max(1)))
}

const BLIT_SHADER_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(src_tex, vec2<i32>(pos.xy), 0);
}
"#;

fn create_blit_pipeline(
    device: &Device,
    dst_format: TextureFormat,
) -> (BindGroupLayout, RenderPipeline) {
    let shader = device.create_shader_module(ShaderModuleDescriptor {
        label: Some("Vello 1:1 Blit Shader"),
        source: ShaderSource::Wgsl(BLIT_SHADER_WGSL.into()),
    });
    let bgl = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
        label: Some("Vello 1:1 Blit BGL"),
        entries: &[BindGroupLayoutEntry {
            binding: 0,
            visibility: ShaderStages::FRAGMENT,
            ty: BindingType::Texture {
                sample_type: TextureSampleType::Float { filterable: false },
                view_dimension: TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        }],
    });
    let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
        label: Some("Vello 1:1 Blit Layout"),
        bind_group_layouts: &[&bgl],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("Vello 1:1 Blit Pipeline"),
        layout: Some(&layout),
        vertex: VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            targets: &[Some(ColorTargetState {
                format: dst_format,
                blend: None,
                write_mask: ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: PrimitiveState {
            topology: PrimitiveTopology::TriangleList,
            front_face: FrontFace::Ccw,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    (bgl, pipeline)
}

fn create_blit_bind_group(device: &Device, bgl: &BindGroupLayout, src_view: &TextureView) -> BindGroup {
    device.create_bind_group(&BindGroupDescriptor {
        label: Some("Vello 1:1 Blit BG"),
        layout: bgl,
        entries: &[BindGroupEntry {
            binding: 0,
            resource: BindingResource::TextureView(src_view),
        }],
    })
}

#[cfg(target_os = "windows")]
struct Dx12Backbuffer {
    texture: Texture,
    view: TextureView,
}

#[cfg(target_os = "windows")]
struct Dx12NativePresentation {
    swap_chain: Option<windows::Win32::Graphics::Dxgi::IDXGISwapChain3>,
    swap_chain_flags: u32,
    waitable_handle: Option<windows::Win32::Foundation::HANDLE>,
    backbuffers: Vec<Dx12Backbuffer>,
    blit_bgl: BindGroupLayout,
    blit_pipeline: RenderPipeline,
    blit_bg: BindGroup,
    alloc_w: u32,
    alloc_h: u32,
    max_dim: u32,
    last_bg: (u8, u8, u8),
}

struct WgpuSurfacePresentation {
    surface: Surface<'static>,
    config: SurfaceConfiguration,
    blit_bgl: BindGroupLayout,
    blit_pipeline: RenderPipeline,
    blit_bg: BindGroup,
    alloc_w: u32,
    alloc_h: u32,
    max_dim: u32,
    dirty: bool,
}

enum Presentation {
    #[cfg(target_os = "windows")]
    Dx12Native(Dx12NativePresentation),
    WgpuSurface(WgpuSurfacePresentation),
}

pub struct VelloContext {
    pub instance: Instance,
    pub device: Device,
    pub queue: Queue,
    pub renderer: Renderer,
    win_w: u32,
    win_h: u32,
    target_texture: Texture,
    target_view: TextureView,
    blit_view: TextureView,
    presentation: Presentation,
    gpu_image_cache: GpuImageCache,
    readback_buf: Option<Buffer>,
    readback_size: u64,
}

impl Drop for VelloContext {
    fn drop(&mut self) {
        self.gpu_image_cache.clear(&mut self.renderer);
        let _ = self.device.poll(PollType::wait_indefinitely());
        #[cfg(target_os = "windows")]
        if let Presentation::Dx12Native(ref mut dx) = self.presentation {
            dx.backbuffers.clear();
            let _ = self.device.poll(PollType::wait_indefinitely());
            if let Some(h) = dx.waitable_handle.take() {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                }
            }
            dx.swap_chain = None;
        }
    }
}

/// Scene plus path builder / current transform / glyph scratch. Opaque to D as `VelloScene`.
pub struct VelloSceneHost {
    pub scene: Scene,
    pub path: BezPath,
    pub transform: Affine,
    pub glyph_scratch: Vec<Glyph>,
    pub used_images: Vec<ImageData>,
    pub used_image_ids: Vec<u64>,
}

fn color_rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(r, g, b, a)
}

fn brush_solid(r: u8, g: u8, b: u8, a: u8) -> Brush {
    Brush::Solid(color_rgba(r, g, b, a))
}

fn backend_mask(backend: VelloBackend) -> Backends {
    match backend {
        VelloBackend::All => Backends::all(),
        VelloBackend::Vulkan => Backends::VULKAN,
        VelloBackend::Dx12 => Backends::DX12,
        VelloBackend::Dx11 => Backends::all(),
        VelloBackend::Metal => Backends::METAL,
        VelloBackend::Gl => Backends::GL,
        VelloBackend::BrowserWebGpu => Backends::BROWSER_WEBGPU,
    }
}

/// Prefer non-sRGB swapchain formats so Vello's sRGB-encoded `Rgba8Unorm` target blits 1:1
/// without hardware double-gamma encoding.
fn select_surface_format(formats: &[TextureFormat]) -> TextureFormat {
    [
        TextureFormat::Bgra8Unorm,
        TextureFormat::Rgba8Unorm,
        TextureFormat::Bgra8UnormSrgb,
        TextureFormat::Rgba8UnormSrgb,
    ]
    .into_iter()
    .find(|f| formats.contains(f))
    .unwrap_or(formats[0])
}

#[cfg(target_os = "windows")]
unsafe fn wrap_dx12_backbuffers(
    device: &Device,
    swap_chain: &windows::Win32::Graphics::Dxgi::IDXGISwapChain3,
    count: u32,
    width: u32,
    height: u32,
) -> Option<Vec<Dx12Backbuffer>> {
    use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let resource: ID3D12Resource = swap_chain.GetBuffer(i).ok()?;
        let hal_tex = wgpu_hal_dx12_texture_from_raw(resource, width, height);
        let desc = TextureDescriptor {
            label: Some("Vello DX12 Swapchain Buffer"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Bgra8Unorm,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        };
        let texture = device.create_texture_from_hal::<vello::wgpu::hal::api::Dx12>(hal_tex, &desc);
        let view = texture.create_view(&TextureViewDescriptor::default());
        out.push(Dx12Backbuffer { texture, view });
    }
    Some(out)
}

#[cfg(target_os = "windows")]
unsafe fn wgpu_hal_dx12_texture_from_raw(
    resource: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    width: u32,
    height: u32,
) -> vello::wgpu::hal::dx12::Texture {
    vello::wgpu::hal::dx12::Device::texture_from_raw(
        resource,
        TextureFormat::Bgra8Unorm,
        TextureDimension::D2,
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        1,
        1,
    )
}

#[cfg(target_os = "windows")]
unsafe fn try_init_dx12_native_context(
    hwnd: *mut c_void,
    width: u32,
    height: u32,
) -> Option<VelloContext> {
    use windows::core::Interface;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIFactory4, IDXGIFactory5, IDXGISwapChain3, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
        DXGI_MWA_NO_ALT_ENTER, DXGI_MWA_NO_WINDOW_CHANGES, DXGI_RGBA, DXGI_SCALING_NONE,
        DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };

    if hwnd.is_null() || width == 0 || height == 0 {
        return None;
    }

    let instance = Instance::new(&InstanceDescriptor {
        backends: Backends::DX12,
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
        power_preference: PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
    }))
    .ok()?;
    let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
        label: Some("Vello DX12 Device"),
        ..Default::default()
    }))
    .ok()?;

    let max_dim = device.limits().max_texture_dimension_2d.max(1);
    let alloc_w = bucket_dim(width, max_dim);
    let alloc_h = bucket_dim(height, max_dim);

    let factory: IDXGIFactory4 = instance.as_hal::<vello::wgpu::hal::api::Dx12>().map(|inst| {
        inst.raw_factory4().clone()
    })?;
    let raw_queue = device.as_hal::<vello::wgpu::hal::api::Dx12>().map(|dev| {
        dev.raw_queue().clone()
    })?;

    let mut allow_tearing = 0i32;
    if let Ok(factory5) = factory.cast::<IDXGIFactory5>() {
        let _ = factory5.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            (&mut allow_tearing as *mut i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }

    let mut swap_chain_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
    if allow_tearing != 0 {
        swap_chain_flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
    }

    const BUFFER_COUNT: u32 = 3;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: alloc_w,
        Height: alloc_h,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: swap_chain_flags,
    };

    let hwnd_w = HWND(hwnd);
    let sc1 = factory
        .CreateSwapChainForHwnd(&raw_queue, hwnd_w, &desc, None, None)
        .ok()?;
    let _ = factory.MakeWindowAssociation(
        hwnd_w,
        DXGI_MWA_NO_WINDOW_CHANGES | DXGI_MWA_NO_ALT_ENTER,
    );
    let last_bg = (24u8, 24u8, 27u8);
    let _ = sc1.SetBackgroundColor(&DXGI_RGBA {
        r: last_bg.0 as f32 / 255.0,
        g: last_bg.1 as f32 / 255.0,
        b: last_bg.2 as f32 / 255.0,
        a: 1.0,
    });
    let swap_chain: IDXGISwapChain3 = sc1.cast().ok()?;
    let _ = swap_chain.SetMaximumFrameLatency(2);
    let waitable_handle = Some(swap_chain.GetFrameLatencyWaitableObject());

    let backbuffers = wrap_dx12_backbuffers(&device, &swap_chain, BUFFER_COUNT, alloc_w, alloc_h)?;
    let (target_texture, target_view, blit_view) = create_target(&device, alloc_w, alloc_h, false);
    let (blit_bgl, blit_pipeline) = create_blit_pipeline(&device, TextureFormat::Bgra8Unorm);
    let blit_bg = create_blit_bind_group(&device, &blit_bgl, &blit_view);

    let renderer = Renderer::new(
        &device,
        RendererOptions {
            use_cpu: false,
            antialiasing_support: AaSupport::area_only(),
            num_init_threads: None,
            ..Default::default()
        },
    )
    .ok()?;

    Some(VelloContext {
        instance,
        device,
        queue,
        renderer,
        win_w: width,
        win_h: height,
        target_texture,
        target_view,
        blit_view,
        presentation: Presentation::Dx12Native(Dx12NativePresentation {
            swap_chain: Some(swap_chain),
            swap_chain_flags,
            waitable_handle,
            backbuffers,
            blit_bgl,
            blit_pipeline,
            blit_bg,
            alloc_w,
            alloc_h,
            max_dim,
            last_bg,
        }),
        gpu_image_cache: GpuImageCache::new(),
        readback_buf: None,
        readback_size: 0,
    })
}

unsafe fn try_init_context(
    rwh: RawWindowHandle,
    rdh: RawDisplayHandle,
    width: u32,
    height: u32,
    backends: Backends,
) -> Option<VelloContext> {
    if width == 0 || height == 0 {
        return None;
    }

    let instance = Instance::new(&InstanceDescriptor {
        backends,
        ..Default::default()
    });

    let surface = instance
        .create_surface_unsafe(SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: rdh,
            raw_window_handle: rwh,
        })
        .ok()?;

    let adapter = pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
        power_preference: PowerPreference::HighPerformance,
        compatible_surface: Some(&surface),
        force_fallback_adapter: false,
    }))
    .ok()?;

    let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
        label: Some("Vello Device"),
        ..Default::default()
    }))
    .ok()?;

    let caps = surface.get_capabilities(&adapter);
    if caps.formats.is_empty() {
        return None;
    }
    let format = select_surface_format(&caps.formats);

    let present_mode = [PresentMode::Mailbox, PresentMode::AutoNoVsync, PresentMode::Fifo]
        .into_iter()
        .find(|m| caps.present_modes.contains(m))
        .unwrap_or(caps.present_modes[0]);

    let config = SurfaceConfiguration {
        usage: TextureUsages::RENDER_ATTACHMENT,
        format,
        width,
        height,
        present_mode,
        alpha_mode: caps.alpha_modes[0],
        view_formats: vec![],
        desired_maximum_frame_latency: 2,
    };
    surface.configure(&device, &config);

    let max_dim = device.limits().max_texture_dimension_2d.max(1);
    let alloc_w = bucket_dim(width, max_dim);
    let alloc_h = bucket_dim(height, max_dim);
    let (target_texture, target_view, blit_view) =
        create_target(&device, alloc_w, alloc_h, format.is_srgb());
    let (blit_bgl, blit_pipeline) = create_blit_pipeline(&device, format);
    let blit_bg = create_blit_bind_group(&device, &blit_bgl, &blit_view);
    let renderer = Renderer::new(
        &device,
        RendererOptions {
            use_cpu: false,
            antialiasing_support: AaSupport::area_only(),
            num_init_threads: None,
            ..Default::default()
        },
    )
    .ok()?;

    Some(VelloContext {
        instance,
        device,
        queue,
        renderer,
        win_w: width,
        win_h: height,
        target_texture,
        target_view,
        blit_view,
        presentation: Presentation::WgpuSurface(WgpuSurfacePresentation {
            surface,
            config,
            blit_bgl,
            blit_pipeline,
            blit_bg,
            alloc_w,
            alloc_h,
            max_dim,
            dirty: false,
        }),
        gpu_image_cache: GpuImageCache::new(),
        readback_buf: None,
        readback_size: 0,
    })
}

unsafe fn context_from_raw_handles(
    rwh: RawWindowHandle,
    rdh: RawDisplayHandle,
    width: u32,
    height: u32,
    backend: VelloBackend,
) -> *mut VelloContext {
    vello_init_logging();

    #[cfg(target_os = "windows")]
    if matches!(backend, VelloBackend::All | VelloBackend::Dx12 | VelloBackend::Dx11) {
        if let RawWindowHandle::Win32(win) = rwh {
            let hwnd_ptr = win.hwnd.get() as *mut c_void;
            if let Some(ctx) = try_init_dx12_native_context(hwnd_ptr, width, height) {
                return Box::into_raw(Box::new(ctx));
            }
        }
        for mask in [Backends::DX12, Backends::VULKAN, Backends::all()] {
            if let Some(ctx) = try_init_context(rwh, rdh, width, height, mask) {
                return Box::into_raw(Box::new(ctx));
            }
        }
        return ptr::null_mut();
    }

    match try_init_context(rwh, rdh, width, height, backend_mask(backend)) {
        Some(ctx) => Box::into_raw(Box::new(ctx)),
        None => ptr::null_mut(),
    }
}

fn create_target(
    device: &Device,
    width: u32,
    height: u32,
    surface_is_srgb: bool,
) -> (Texture, TextureView, TextureView) {
    let tex = device.create_texture(&TextureDescriptor {
        label: Some("Vello Target Texture"),
        size: Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: vello::wgpu::TextureDimension::D2,
        format: TextureFormat::Rgba8Unorm,
        usage: TextureUsages::STORAGE_BINDING
            | TextureUsages::TEXTURE_BINDING
            | TextureUsages::COPY_SRC,
        view_formats: &[TextureFormat::Rgba8UnormSrgb],
    });
    let target_view = tex.create_view(&TextureViewDescriptor::default());
    let blit_view = if surface_is_srgb {
        tex.create_view(&TextureViewDescriptor {
            format: Some(TextureFormat::Rgba8UnormSrgb),
            ..Default::default()
        })
    } else {
        tex.create_view(&TextureViewDescriptor::default())
    };
    (tex, target_view, blit_view)
}

#[no_mangle]
pub unsafe extern "C" fn vello_init_logging() {
    let _ = env_logger::try_init();
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_new_for_hwnd(
    hwnd: *mut c_void,
    hinstance: *mut c_void,
    width: u32,
    height: u32,
    backend: VelloBackend,
) -> *mut VelloContext {
    #[cfg(target_os = "windows")]
    {
        let Some(hwnd_nz) = NonZeroIsize::new(hwnd as isize) else {
            return ptr::null_mut();
        };
        let mut win_handle = Win32WindowHandle::new(hwnd_nz);
        win_handle.hinstance = NonZeroIsize::new(hinstance as isize);
        context_from_raw_handles(
            RawWindowHandle::Win32(win_handle),
            RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            width,
            height,
            backend,
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hwnd, hinstance, width, height, backend);
        ptr::null_mut()
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_new_for_x11(
    display: *mut c_void,
    window: u64,
    screen: i32,
    width: u32,
    height: u32,
    backend: VelloBackend,
) -> *mut VelloContext {
    #[cfg(unix)]
    {
        let Some(display_nn) = NonNull::new(display) else {
            return ptr::null_mut();
        };
        let win_handle = XlibWindowHandle::new(window as std::os::raw::c_ulong);
        let display_handle = XlibDisplayHandle::new(Some(display_nn), screen);
        context_from_raw_handles(
            RawWindowHandle::Xlib(win_handle),
            RawDisplayHandle::Xlib(display_handle),
            width,
            height,
            backend,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (display, window, screen, width, height, backend);
        ptr::null_mut()
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_new_for_wayland(
    display: *mut c_void,
    surface: *mut c_void,
    width: u32,
    height: u32,
    backend: VelloBackend,
) -> *mut VelloContext {
    #[cfg(unix)]
    {
        let Some(display_nn) = NonNull::new(display) else {
            return ptr::null_mut();
        };
        let Some(surface_nn) = NonNull::new(surface) else {
            return ptr::null_mut();
        };
        context_from_raw_handles(
            RawWindowHandle::Wayland(WaylandWindowHandle::new(surface_nn)),
            RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display_nn)),
            width,
            height,
            backend,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (display, surface, width, height, backend);
        ptr::null_mut()
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_free(ctx: *mut VelloContext) {
    if !ctx.is_null() {
        let _ = Box::from_raw(ctx);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_render(ctx: *mut VelloContext, scene: *mut VelloSceneHost) {
    let _ = vello_context_render_ex(ctx, scene, 0, 0, 0, 255);
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_set_background_color(
    ctx: *mut VelloContext,
    r: u8,
    g: u8,
    b: u8,
) {
    #[cfg(target_os = "windows")]
    if let Some(ctx) = ctx.as_mut() {
        if let Presentation::Dx12Native(ref mut dx) = ctx.presentation {
            if dx.last_bg != (r, g, b) {
                dx.last_bg = (r, g, b);
                if let Some(ref sc) = dx.swap_chain {
                    use windows::Win32::Graphics::Dxgi::DXGI_RGBA;
                    let _ = sc.SetBackgroundColor(&DXGI_RGBA {
                        r: r as f32 / 255.0,
                        g: g as f32 / 255.0,
                        b: b as f32 / 255.0,
                        a: 1.0,
                    });
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (ctx, r, g, b);
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_trim(ctx: *mut VelloContext) {
    if let Some(ctx) = ctx.as_mut() {
        match ctx.presentation {
            #[cfg(target_os = "windows")]
            Presentation::Dx12Native(ref mut dx) => {
                let want_w = bucket_dim(ctx.win_w, dx.max_dim);
                let want_h = bucket_dim(ctx.win_h, dx.max_dim);
                if dx.alloc_w > want_w.saturating_add(256)
                    || dx.alloc_h > want_h.saturating_add(256)
                {
                    let _ = dx_resize_buffers(
                        &ctx.device,
                        dx,
                        &mut ctx.target_texture,
                        &mut ctx.target_view,
                        &mut ctx.blit_view,
                        want_w,
                        want_h,
                    );
                }
            }
            Presentation::WgpuSurface(ref mut ws) => {
                let want_w = bucket_dim(ctx.win_w, ws.max_dim);
                let want_h = bucket_dim(ctx.win_h, ws.max_dim);
                if ws.alloc_w > want_w.saturating_add(256)
                    || ws.alloc_h > want_h.saturating_add(256)
                {
                    let (tex, view, bview) =
                        create_target(&ctx.device, want_w, want_h, ws.config.format.is_srgb());
                    ctx.target_texture = tex;
                    ctx.target_view = view;
                    ctx.blit_view = bview;
                    ws.blit_bg = create_blit_bind_group(&ctx.device, &ws.blit_bgl, &ctx.blit_view);
                    ws.alloc_w = want_w;
                    ws.alloc_h = want_h;
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
unsafe fn dx_resize_buffers(
    device: &Device,
    dx: &mut Dx12NativePresentation,
    target_texture: &mut Texture,
    target_view: &mut TextureView,
    blit_view: &mut TextureView,
    new_alloc_w: u32,
    new_alloc_h: u32,
) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG;
    let Some(ref sc) = dx.swap_chain else {
        return false;
    };
    dx.backbuffers.clear();
    let _ = device.poll(PollType::wait_indefinitely());
    if sc
        .ResizeBuffers(
            3,
            new_alloc_w,
            new_alloc_h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_SWAP_CHAIN_FLAG(dx.swap_chain_flags as i32),
        )
        .is_err()
    {
        return false;
    }
    let Some(bufs) = wrap_dx12_backbuffers(device, sc, 3, new_alloc_w, new_alloc_h) else {
        return false;
    };
    dx.backbuffers = bufs;
    dx.alloc_w = new_alloc_w;
    dx.alloc_h = new_alloc_h;
    let (tex, view, bview) = create_target(device, new_alloc_w, new_alloc_h, false);
    *target_texture = tex;
    *target_view = view;
    *blit_view = bview;
    dx.blit_bg = create_blit_bind_group(device, &dx.blit_bgl, blit_view);
    true
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_render_ex(
    ctx: *mut VelloContext,
    scene: *mut VelloSceneHost,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) -> i32 {
    let (Some(ctx), Some(host)) = (ctx.as_mut(), scene.as_ref()) else {
        return 0;
    };
    if ctx.win_w == 0 || ctx.win_h == 0 {
        return 0;
    }

    ctx.gpu_image_cache
        .ensure_uploaded(&ctx.device, &ctx.queue, &mut ctx.renderer, &host.used_images);

    let win_w = ctx.win_w;
    let win_h = ctx.win_h;

    match ctx.presentation {
        #[cfg(target_os = "windows")]
        Presentation::Dx12Native(ref mut dx) => {
            use windows::Win32::Graphics::Dxgi::DXGI_RGBA;
            use windows::Win32::Graphics::Dxgi::DXGI_PRESENT;
            use windows::Win32::System::Threading::WaitForSingleObjectEx;

            let Some(ref sc) = dx.swap_chain else {
                return 0;
            };
            if dx.last_bg != (r, g, b) {
                dx.last_bg = (r, g, b);
                let _ = sc.SetBackgroundColor(&DXGI_RGBA {
                    r: r as f32 / 255.0,
                    g: g as f32 / 255.0,
                    b: b as f32 / 255.0,
                    a: 1.0,
                });
            }
            if let Some(waitable) = dx.waitable_handle {
                let _ = WaitForSingleObjectEx(waitable, 100, false);
            }
            let idx = sc.GetCurrentBackBufferIndex() as usize;
            if idx >= dx.backbuffers.len() {
                return 0;
            }
            if ctx
                .renderer
                .render_to_texture(
                    &ctx.device,
                    &ctx.queue,
                    &host.scene,
                    &ctx.target_view,
                    &RenderParams {
                        base_color: color_rgba(r, g, b, a),
                        width: win_w,
                        height: win_h,
                        antialiasing_method: AaConfig::Area,
                    },
                )
                .is_err()
            {
                return 0;
            }

            let mut encoder = ctx
                .device
                .create_command_encoder(&CommandEncoderDescriptor {
                    label: Some("Vello DX12 1:1 Blit Encoder"),
                });
            {
                let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                    label: Some("Vello DX12 1:1 Blit Pass"),
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &dx.backbuffers[idx].view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: Operations {
                            load: LoadOp::DontCare(unsafe {
                                vello::wgpu::LoadOpDontCare::enabled()
                            }),
                            store: StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&dx.blit_pipeline);
                pass.set_bind_group(0, &dx.blit_bg, &[]);
                pass.set_viewport(0.0, 0.0, win_w as f32, win_h as f32, 0.0, 1.0);
                pass.set_scissor_rect(0, 0, win_w, win_h);
                pass.draw(0..3, 0..1);
            }
            encoder.transition_resources(
                std::iter::empty(),
                std::iter::once(vello::wgpu::wgt::TextureTransition {
                    texture: &dx.backbuffers[idx].texture,
                    selector: None,
                    state: vello::wgpu::wgt::TextureUses::PRESENT,
                }),
            );
            ctx.queue.submit(std::iter::once(encoder.finish()));
            let _ = sc.Present(0, DXGI_PRESENT(0));
            1
        }
        Presentation::WgpuSurface(ref mut ws) => {
            if ws.dirty {
                ws.config.width = win_w;
                ws.config.height = win_h;
                ws.surface.configure(&ctx.device, &ws.config);
                if win_w > ws.alloc_w || win_h > ws.alloc_h {
                    let new_w = bucket_dim(win_w, ws.max_dim);
                    let new_h = bucket_dim(win_h, ws.max_dim);
                    let (tex, view, bview) =
                        create_target(&ctx.device, new_w, new_h, ws.config.format.is_srgb());
                    ctx.target_texture = tex;
                    ctx.target_view = view;
                    ctx.blit_view = bview;
                    ws.blit_bg = create_blit_bind_group(&ctx.device, &ws.blit_bgl, &ctx.blit_view);
                    ws.alloc_w = new_w;
                    ws.alloc_h = new_h;
                }
                ws.dirty = false;
            }
            let surface_texture = match ws.surface.get_current_texture() {
                Ok(tex) => tex,
                Err(SurfaceError::Outdated | SurfaceError::Lost) => {
                    ws.surface.configure(&ctx.device, &ws.config);
                    match ws.surface.get_current_texture() {
                        Ok(tex) => tex,
                        Err(_) => return 0,
                    }
                }
                Err(_) => return 0,
            };

            if ctx
                .renderer
                .render_to_texture(
                    &ctx.device,
                    &ctx.queue,
                    &host.scene,
                    &ctx.target_view,
                    &RenderParams {
                        base_color: color_rgba(r, g, b, a),
                        width: win_w,
                        height: win_h,
                        antialiasing_method: AaConfig::Area,
                    },
                )
                .is_err()
            {
                return 0;
            }

            let surface_view = surface_texture
                .texture
                .create_view(&TextureViewDescriptor::default());
            let mut encoder = ctx
                .device
                .create_command_encoder(&CommandEncoderDescriptor {
                    label: Some("Vello 1:1 Blit Encoder"),
                });
            {
                let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                    label: Some("Vello 1:1 Blit Pass"),
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &surface_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: Operations {
                            load: LoadOp::DontCare(unsafe {
                                vello::wgpu::LoadOpDontCare::enabled()
                            }),
                            store: StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&ws.blit_pipeline);
                pass.set_bind_group(0, &ws.blit_bg, &[]);
                pass.set_viewport(0.0, 0.0, win_w as f32, win_h as f32, 0.0, 1.0);
                pass.set_scissor_rect(0, 0, win_w, win_h);
                pass.draw(0..3, 0..1);
            }

            ctx.queue.submit(std::iter::once(encoder.finish()));
            surface_texture.present();
            1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_capture_rgba(
    ctx: *mut VelloContext,
    scene: *mut VelloSceneHost,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    out_rgba: *mut u8,
    out_len: usize,
) -> i32 {
    let (Some(ctx), Some(host)) = (ctx.as_mut(), scene.as_ref()) else {
        return 0;
    };
    let width = ctx.win_w;
    let height = ctx.win_h;
    let needed = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if width == 0 || height == 0 || out_rgba.is_null() || out_len < needed {
        return 0;
    }

    if let Presentation::WgpuSurface(ref mut ws) = ctx.presentation {
        if ws.dirty {
            ws.config.width = width;
            ws.config.height = height;
            ws.surface.configure(&ctx.device, &ws.config);
            if width > ws.alloc_w || height > ws.alloc_h {
                let new_w = bucket_dim(width, ws.max_dim);
                let new_h = bucket_dim(height, ws.max_dim);
                let (tex, view, bview) =
                    create_target(&ctx.device, new_w, new_h, ws.config.format.is_srgb());
                ctx.target_texture = tex;
                ctx.target_view = view;
                ctx.blit_view = bview;
                ws.blit_bg = create_blit_bind_group(&ctx.device, &ws.blit_bgl, &ctx.blit_view);
                ws.alloc_w = new_w;
                ws.alloc_h = new_h;
            }
            ws.dirty = false;
        }
    }

    ctx.gpu_image_cache
        .ensure_uploaded(&ctx.device, &ctx.queue, &mut ctx.renderer, &host.used_images);

    if ctx
        .renderer
        .render_to_texture(
            &ctx.device,
            &ctx.queue,
            &host.scene,
            &ctx.target_view,
            &RenderParams {
                base_color: color_rgba(r, g, b, a),
                width,
                height,
                antialiasing_method: AaConfig::Area,
            },
        )
        .is_err()
    {
        return 0;
    }

    let row_bytes = width * 4;
    let align = 256u32;
    let padded_row = ((row_bytes + align - 1) / align) * align;
    let buf_size = (padded_row as u64) * (height as u64);

    if ctx.readback_buf.is_none() || ctx.readback_size < buf_size {
        ctx.readback_buf = Some(ctx.device.create_buffer(&BufferDescriptor {
            label: Some("Vello Readback Staging"),
            size: buf_size,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        }));
        ctx.readback_size = buf_size;
    }
    let Some(readback) = ctx.readback_buf.as_ref() else {
        return 0;
    };

    let mut encoder = ctx
        .device
        .create_command_encoder(&CommandEncoderDescriptor {
            label: Some("Vello Readback Encoder"),
        });
    encoder.copy_texture_to_buffer(
        ctx.target_texture.as_image_copy(),
        TexelCopyBufferInfo {
            buffer: readback,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    ctx.queue.submit(std::iter::once(encoder.finish()));

    let slice = readback.slice(..buf_size);
    let status = Arc::new(Mutex::new(None));
    let status_cb = Arc::clone(&status);
    slice.map_async(MapMode::Read, move |res| {
        if let Ok(mut guard) = status_cb.lock() {
            *guard = Some(res.is_ok());
        }
    });
    let _ = ctx.device.poll(PollType::wait_indefinitely());
    let ok = status.lock().ok().and_then(|g| *g).unwrap_or(false);
    if !ok {
        readback.unmap();
        return 0;
    }

    let mapped = slice.get_mapped_range();
    let dst = std::slice::from_raw_parts_mut(out_rgba, needed);
    let rb = row_bytes as usize;
    let pr = padded_row as usize;
    for y in 0..height as usize {
        let s0 = y * pr;
        let d0 = y * rb;
        dst[d0..d0 + rb].copy_from_slice(&mapped[s0..s0 + rb]);
    }
    drop(mapped);
    readback.unmap();
    1
}

#[no_mangle]
pub unsafe extern "C" fn vello_context_resize(ctx: *mut VelloContext, width: u32, height: u32) {
    if let Some(ctx) = ctx.as_mut() {
        if width == 0 || height == 0 {
            return;
        }
        if ctx.win_w == width && ctx.win_h == height {
            return;
        }
        ctx.win_w = width;
        ctx.win_h = height;
        match ctx.presentation {
            #[cfg(target_os = "windows")]
            Presentation::Dx12Native(ref mut dx) => {
                if width > dx.alloc_w || height > dx.alloc_h {
                    let new_w = bucket_dim(width, dx.max_dim);
                    let new_h = bucket_dim(height, dx.max_dim);
                    let _ = dx_resize_buffers(
                        &ctx.device,
                        dx,
                        &mut ctx.target_texture,
                        &mut ctx.target_view,
                        &mut ctx.blit_view,
                        new_w,
                        new_h,
                    );
                }
            }
            Presentation::WgpuSurface(ref mut ws) => {
                ws.dirty = true;
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_new() -> *mut VelloSceneHost {
    Box::into_raw(Box::new(VelloSceneHost {
        scene: Scene::new(),
        path: BezPath::new(),
        transform: Affine::IDENTITY,
        glyph_scratch: Vec::with_capacity(128),
        used_images: Vec::with_capacity(16),
        used_image_ids: Vec::with_capacity(16),
    }))
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_free(scene: *mut VelloSceneHost) {
    if !scene.is_null() {
        let _ = Box::from_raw(scene);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_reset(scene: *mut VelloSceneHost) {
    if let Some(host) = scene.as_mut() {
        host.scene.reset();
        host.path.truncate(0);
        host.transform = Affine::IDENTITY;
        host.used_images.clear();
        host.used_image_ids.clear();
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_set_transform(
    scene: *mut VelloSceneHost,
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
) {
    if let Some(host) = scene.as_mut() {
        host.transform = Affine::new([a, b, c, d, e, f]);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_reset_transform(scene: *mut VelloSceneHost) {
    if let Some(host) = scene.as_mut() {
        host.transform = Affine::IDENTITY;
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_fill_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        let rect = Rect::new(x, y, x + w, y + h);
        host.scene.fill(
            Fill::NonZero,
            host.transform,
            &brush_solid(r, g, b, a),
            None,
            &rect,
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_fill_rounded_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        let shape = RoundedRect::new(x, y, x + w, y + h, radius.max(0.0));
        host.scene.fill(
            Fill::NonZero,
            host.transform,
            &brush_solid(r, g, b, a),
            None,
            &shape,
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_stroke_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    width: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        if width <= 0.0 {
            return;
        }
        let rect = Rect::new(x, y, x + w, y + h);
        host.scene.stroke(
            &Stroke::new(width),
            host.transform,
            &brush_solid(r, g, b, a),
            None,
            &rect,
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_stroke_rounded_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
    width: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        if width <= 0.0 {
            return;
        }
        let shape = RoundedRect::new(x, y, x + w, y + h, radius.max(0.0));
        host.scene.stroke(
            &Stroke::new(width),
            host.transform,
            &brush_solid(r, g, b, a),
            None,
            &shape,
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_fill_gradient_rounded_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    r0: u8,
    g0: u8,
    b0: u8,
    a0: u8,
    r1: u8,
    g1: u8,
    b1: u8,
    a1: u8,
) {
    if let Some(host) = scene.as_mut() {
        let shape = RoundedRect::new(x, y, x + w, y + h, radius.max(0.0));
        let grad = Gradient::new_linear((x0, y0), (x1, y1))
            .with_stops([color_rgba(r0, g0, b0, a0), color_rgba(r1, g1, b1, a1)]);
        host.scene
            .fill(Fill::NonZero, host.transform, &grad, None, &shape);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_stroke_gradient_rounded_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
    width: f64,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    r0: u8,
    g0: u8,
    b0: u8,
    a0: u8,
    r1: u8,
    g1: u8,
    b1: u8,
    a1: u8,
) {
    if let Some(host) = scene.as_mut() {
        if width <= 0.0 {
            return;
        }
        let shape = RoundedRect::new(x, y, x + w, y + h, radius.max(0.0));
        let grad = Gradient::new_linear((x0, y0), (x1, y1))
            .with_stops([color_rgba(r0, g0, b0, a0), color_rgba(r1, g1, b1, a1)]);
        host.scene
            .stroke(&Stroke::new(width), host.transform, &grad, None, &shape);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_fill_circle(
    scene: *mut VelloSceneHost,
    cx: f64,
    cy: f64,
    radius: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        host.scene.fill(
            Fill::NonZero,
            host.transform,
            &brush_solid(r, g, b, a),
            None,
            &Circle::new((cx, cy), radius.max(0.0)),
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_stroke_circle(
    scene: *mut VelloSceneHost,
    cx: f64,
    cy: f64,
    radius: f64,
    width: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        if width <= 0.0 {
            return;
        }
        host.scene.stroke(
            &Stroke::new(width),
            host.transform,
            &brush_solid(r, g, b, a),
            None,
            &Circle::new((cx, cy), radius.max(0.0)),
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_stroke_line(
    scene: *mut VelloSceneHost,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    width: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        if width <= 0.0 {
            return;
        }
        host.scene.stroke(
            &Stroke::new(width),
            host.transform,
            &brush_solid(r, g, b, a),
            None,
            &Line::new((x0, y0), (x1, y1)),
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_fill_linear_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    r0: u8,
    g0: u8,
    b0: u8,
    a0: u8,
    r1: u8,
    g1: u8,
    b1: u8,
    a1: u8,
) {
    if let Some(host) = scene.as_mut() {
        let rect = Rect::new(x, y, x + w, y + h);
        let grad = Gradient::new_linear((x0, y0), (x1, y1)).with_stops([
            color_rgba(r0, g0, b0, a0),
            color_rgba(r1, g1, b1, a1),
        ]);
        host.scene
            .fill(Fill::NonZero, host.transform, &grad, None, &rect);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_fill_radial_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    cx: f64,
    cy: f64,
    radius: f32,
    r0: u8,
    g0: u8,
    b0: u8,
    a0: u8,
    r1: u8,
    g1: u8,
    b1: u8,
    a1: u8,
) {
    if let Some(host) = scene.as_mut() {
        let rect = Rect::new(x, y, x + w, y + h);
        let grad = Gradient::new_radial((cx, cy), radius.max(0.0)).with_stops([
            color_rgba(r0, g0, b0, a0),
            color_rgba(r1, g1, b1, a1),
        ]);
        host.scene
            .fill(Fill::NonZero, host.transform, &grad, None, &rect);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_push_clip_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) {
    if let Some(host) = scene.as_mut() {
        let rect = Rect::new(x, y, x + w, y + h);
        host.scene
            .push_clip_layer(Fill::NonZero, host.transform, &rect);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_push_clip_rounded_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
) {
    if let Some(host) = scene.as_mut() {
        let shape = RoundedRect::new(x, y, x + w, y + h, radius.max(0.0));
        host.scene
            .push_clip_layer(Fill::NonZero, host.transform, &shape);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_draw_blurred_rounded_rect(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
    std_dev: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        let rect = Rect::new(x, y, x + w, y + h);
        host.scene.draw_blurred_rounded_rect(
            host.transform,
            rect,
            color_rgba(r, g, b, a),
            radius.max(0.0),
            std_dev.max(0.0),
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_pop_layer(scene: *mut VelloSceneHost) {
    if let Some(host) = scene.as_mut() {
        host.scene.pop_layer();
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_begin(scene: *mut VelloSceneHost) {
    if let Some(host) = scene.as_mut() {
        host.path.truncate(0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_move_to(scene: *mut VelloSceneHost, x: f64, y: f64) {
    if let Some(host) = scene.as_mut() {
        host.path.move_to((x, y));
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_line_to(scene: *mut VelloSceneHost, x: f64, y: f64) {
    if let Some(host) = scene.as_mut() {
        host.path.line_to((x, y));
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_quad_to(
    scene: *mut VelloSceneHost,
    c1x: f64,
    c1y: f64,
    x: f64,
    y: f64,
) {
    if let Some(host) = scene.as_mut() {
        host.path.quad_to((c1x, c1y), (x, y));
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_cubic_to(
    scene: *mut VelloSceneHost,
    c1x: f64,
    c1y: f64,
    c2x: f64,
    c2y: f64,
    x: f64,
    y: f64,
) {
    if let Some(host) = scene.as_mut() {
        host.path.curve_to((c1x, c1y), (c2x, c2y), (x, y));
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_close(scene: *mut VelloSceneHost) {
    if let Some(host) = scene.as_mut() {
        host.path.close_path();
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_fill(
    scene: *mut VelloSceneHost,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        let VelloSceneHost {
            ref mut scene,
            ref path,
            transform,
            ..
        } = *host;
        scene.fill(Fill::NonZero, transform, &brush_solid(r, g, b, a), None, path);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_stroke(
    scene: *mut VelloSceneHost,
    width: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    vello_scene_path_stroke_ex(scene, width, 2, 2, r, g, b, a);
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_path_stroke_ex(
    scene: *mut VelloSceneHost,
    width: f64,
    cap: u8,
    join: u8,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) {
    if let Some(host) = scene.as_mut() {
        if width <= 0.0 {
            return;
        }
        let stroke_cap = match cap {
            0 => Cap::Butt,
            1 => Cap::Square,
            _ => Cap::Round,
        };
        let stroke_join = match join {
            0 => Join::Bevel,
            1 => Join::Miter,
            _ => Join::Round,
        };
        let stroke = Stroke::new(width)
            .with_caps(stroke_cap)
            .with_join(stroke_join);
        let VelloSceneHost {
            ref mut scene,
            ref path,
            transform,
            ..
        } = *host;
        scene.stroke(&stroke, transform, &brush_solid(r, g, b, a), None, path);
    }
}

/// Draw an RGBA8 (unpremultiplied) image. `pixels` is width*height*4 bytes, row-major.
#[no_mangle]
pub unsafe extern "C" fn vello_scene_draw_image(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    dst_w: f64,
    dst_h: f64,
    src_w: u32,
    src_h: u32,
    pixels: *const u8,
) {
    vello_scene_draw_image_ex(
        scene, x, y, dst_w, dst_h, src_w, src_h, pixels, 1.0, 0, 0.5, 0.5, 1.0, 1, 0.0,
    );
}

/// Draw an RGBA8 image with alpha, fit mode (0=stretch, 1=contain, 2=cover, 3=tile,
/// 4=tileMirror, 5=center), alignment, tile scale, sampling quality (0=low, 1=med, 2=high),
/// and optional rounded-rect corner radius.
#[no_mangle]
pub unsafe extern "C" fn vello_scene_draw_image_ex(
    scene: *mut VelloSceneHost,
    x: f64,
    y: f64,
    dst_w: f64,
    dst_h: f64,
    src_w: u32,
    src_h: u32,
    pixels: *const u8,
    alpha: f32,
    fit_mode: u8,
    align_x: f32,
    align_y: f32,
    tile_scale: f32,
    quality: u8,
    radius: f64,
) {
    if scene.is_null() || pixels.is_null() || src_w == 0 || src_h == 0 || dst_w <= 0.0 || dst_h <= 0.0
    {
        return;
    }
    let eff_alpha = alpha.clamp(0.0, 1.0);
    if eff_alpha <= 0.0 {
        return;
    }
    let host = &mut *scene;
    let nbytes = (src_w as usize)
        .saturating_mul(src_h as usize)
        .saturating_mul(4);
    let slice = std::slice::from_raw_parts(pixels, nbytes);
    let image = cached_image(src_w, src_h, slice);
    let img_id = image.data.id();
    if !host.used_image_ids.contains(&img_id) {
        host.used_image_ids.push(img_id);
        host.used_images.push(image.clone());
    }

    let iq = if (fit_mode == 3 || fit_mode == 4)
        && (tile_scale - 1.0).abs() < 1e-3
        && quality <= 1
        && x.fract().abs() < 0.01
        && y.fract().abs() < 0.01
    {
        ImageQuality::Low
    } else {
        match quality {
            0 => ImageQuality::Low,
            2 => ImageQuality::High,
            _ => ImageQuality::Medium,
        }
    };
    let extend = match fit_mode {
        3 => Extend::Repeat,
        4 => Extend::Reflect,
        _ => Extend::Pad,
    };
    let brush = ImageBrush::new(image)
        .with_extend(extend)
        .with_quality(iq)
        .with_alpha(eff_alpha);

    let sw = src_w as f64;
    let sh = src_h as f64;
    let ax = (align_x as f64).clamp(0.0, 1.0);
    let ay = (align_y as f64).clamp(0.0, 1.0);
    let ts = (tile_scale as f64).max(0.05);

    let fill_box_with_brush = |scene: &mut Scene, host_tx: Affine, bx: f64, by: f64, bw: f64, bh: f64, brush_tx: Affine| {
        if radius > 0.0 {
            let shape = RoundedRect::new(bx, by, bx + bw, by + bh, radius.max(0.0));
            scene.fill(Fill::NonZero, host_tx, &brush, Some(brush_tx), &shape);
        } else {
            let rect = Rect::new(bx, by, bx + bw, by + bh);
            scene.fill(Fill::NonZero, host_tx, &brush, Some(brush_tx), &rect);
        }
    };

    match fit_mode {
        // tile / tileMirror
        3 | 4 => {
            let brush_tx = Affine::new([ts, 0.0, 0.0, ts, x, y]);
            fill_box_with_brush(&mut host.scene, host.transform, x, y, dst_w, dst_h, brush_tx);
        }
        // cover
        2 => {
            let s = (dst_w / sw).max(dst_h / sh);
            let fw = sw * s;
            let fh = sh * s;
            let ox = x + (dst_w - fw) * ax;
            let oy = y + (dst_h - fh) * ay;
            let brush_tx = Affine::new([s, 0.0, 0.0, s, ox, oy]);
            fill_box_with_brush(&mut host.scene, host.transform, x, y, dst_w, dst_h, brush_tx);
        }
        // contain or center (may leave padding inside destination box)
        1 | 5 => {
            let s = if fit_mode == 1 {
                (dst_w / sw).min(dst_h / sh)
            } else {
                1.0
            };
            let fw = sw * s;
            let fh = sh * s;
            let ox = x + (dst_w - fw) * ax;
            let oy = y + (dst_h - fh) * ay;
            let brush_tx = Affine::new([s, 0.0, 0.0, s, ox, oy]);
            if radius > 0.0 || fit_mode == 5 {
                if radius > 0.0 {
                    let clip = RoundedRect::new(x, y, x + dst_w, y + dst_h, radius.max(0.0));
                    host.scene.push_clip_layer(Fill::NonZero, host.transform, &clip);
                } else {
                    let clip = Rect::new(x, y, x + dst_w, y + dst_h);
                    host.scene.push_clip_layer(Fill::NonZero, host.transform, &clip);
                }
                let ix0 = ox.max(x);
                let iy0 = oy.max(y);
                let ix1 = (ox + fw).min(x + dst_w);
                let iy1 = (oy + fh).min(y + dst_h);
                if ix1 > ix0 && iy1 > iy0 {
                    let rect = Rect::new(ix0, iy0, ix1, iy1);
                    host.scene.fill(Fill::NonZero, host.transform, &brush, Some(brush_tx), &rect);
                }
                host.scene.pop_layer();
            } else {
                let rect = Rect::new(ox, oy, ox + fw, oy + fh);
                host.scene.fill(Fill::NonZero, host.transform, &brush, Some(brush_tx), &rect);
            }
        }
        // stretch (default 0)
        _ => {
            let brush_tx = Affine::new([dst_w / sw, 0.0, 0.0, dst_h / sh, x, y]);
            fill_box_with_brush(&mut host.scene, host.transform, x, y, dst_w, dst_h, brush_tx);
        }
    }
}

#[repr(C)]
pub struct VelloGlyph {
    pub id: u32,
    pub x: f32,
    pub y: f32,
}

/// Draw a glyph run from a TrueType/OpenType blob (`font_bytes`, `font_len`).
#[no_mangle]
pub unsafe extern "C" fn vello_scene_draw_glyphs(
    scene: *mut VelloSceneHost,
    font_bytes: *const u8,
    font_len: usize,
    font_index: u32,
    font_size: f32,
    tx: f64,
    ty: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    glyphs: *const VelloGlyph,
    glyph_count: usize,
) {
    if scene.is_null() || font_bytes.is_null() || font_len == 0 || glyphs.is_null() || glyph_count == 0
    {
        return;
    }
    let host = &mut *scene;
    let font = cached_font(font_bytes, font_len, font_index);
    let run = std::slice::from_raw_parts(glyphs, glyph_count);
    let iter = run.iter().map(|g| Glyph {
        id: g.id,
        x: g.x,
        y: g.y,
    });
    host.scene
        .draw_glyphs(&font.font_data)
        .font_size(font_size.max(1.0))
        .hint(true)
        .transform(host.transform * Affine::translate((tx, ty)))
        .brush(color_rgba(r, g, b, a))
        .draw(Fill::NonZero, iter);
}

fn shape_text_into_scratch(
    cached: &CachedFont,
    font_index: u32,
    font_size: f32,
    weight: f32,
    text: &str,
    out: Option<&mut Vec<Glyph>>,
) -> f32 {
    let size_px = font_size.max(1.0);
    let use_bold = weight >= 550.0 && !cached.bold_coords_i16.is_empty();
    if cached.units_per_em > 0.0 && text.is_ascii() {
        let scale = size_px / cached.units_per_em;
        let advs = if use_bold {
            &cached.bold_ascii_advances
        } else {
            &cached.ascii_advances
        };
        let mut pen_x = 0.0f32;
        if let Some(buf) = out {
            buf.clear();
            buf.reserve(text.len());
            for &b in text.as_bytes() {
                let gid = cached.ascii_gids[b as usize];
                if gid == 0 && b != b' ' {
                    continue;
                }
                buf.push(Glyph {
                    id: gid,
                    x: pen_x,
                    y: 0.0,
                });
                pen_x += advs[b as usize] * scale;
            }
        } else {
            for &b in text.as_bytes() {
                let gid = cached.ascii_gids[b as usize];
                if gid == 0 && b != b' ' {
                    continue;
                }
                pen_x += advs[b as usize] * scale;
            }
        }
        return pen_x;
    }

    let Ok(font_ref) = skrifa::FontRef::from_index(cached.font_data.data.as_ref(), font_index) else {
        return 0.0;
    };
    use skrifa::instance::{LocationRef, Size};
    use skrifa::MetadataProvider;
    let size = Size::new(size_px);
    let charmap = font_ref.charmap();
    let loc = if use_bold {
        LocationRef::new(&cached.bold_location)
    } else {
        LocationRef::default()
    };
    let metrics = font_ref.glyph_metrics(size, loc);
    let mut pen_x = 0.0f32;
    if let Some(buf) = out {
        buf.clear();
        buf.reserve(text.len());
        for ch in text.chars() {
            let Some(gid) = charmap.map(ch) else {
                continue;
            };
            buf.push(Glyph {
                id: gid.to_u32(),
                x: pen_x,
                y: 0.0,
            });
            pen_x += metrics.advance_width(gid).unwrap_or(0.0);
        }
    } else {
        for ch in text.chars() {
            let Some(gid) = charmap.map(ch) else {
                continue;
            };
            pen_x += metrics.advance_width(gid).unwrap_or(0.0);
        }
    }
    pen_x
}

/// Shape UTF-8 with optional variable-font weight (`>= 550.0` selects `wght` bold axis if present).
#[no_mangle]
pub unsafe extern "C" fn vello_scene_draw_text_ex(
    scene: *mut VelloSceneHost,
    font_bytes: *const u8,
    font_len: usize,
    font_index: u32,
    font_size: f32,
    weight: f32,
    tx: f64,
    ty: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    text_utf8: *const u8,
    text_len: usize,
) -> f32 {
    if scene.is_null()
        || font_bytes.is_null()
        || font_len == 0
        || text_utf8.is_null()
        || text_len == 0
    {
        return 0.0;
    }
    let text_bytes = std::slice::from_raw_parts(text_utf8, text_len);
    let Ok(text) = std::str::from_utf8(text_bytes) else {
        return 0.0;
    };
    let host = &mut *scene;
    let cached = cached_font(font_bytes, font_len, font_index);
    let pen_x = shape_text_into_scratch(
        &cached,
        font_index,
        font_size,
        weight,
        text,
        Some(&mut host.glyph_scratch),
    );
    if host.glyph_scratch.is_empty() {
        return 0.0;
    }
    let mut builder = host
        .scene
        .draw_glyphs(&cached.font_data)
        .font_size(font_size.max(1.0))
        .hint(true)
        .transform(host.transform * Affine::translate((tx, ty)))
        .brush(color_rgba(r, g, b, a));
    if weight >= 550.0 && !cached.bold_coords_i16.is_empty() {
        builder = builder.normalized_coords(&cached.bold_coords_i16);
    }
    builder.draw(Fill::NonZero, host.glyph_scratch.iter().copied());
    pen_x
}

/// Shape UTF-8 (simple LTR cmap + advances via skrifa / CachedFont) and draw outline glyphs.
/// Returns the advance width in pixels, or 0 on failure / empty text.
#[no_mangle]
pub unsafe extern "C" fn vello_scene_draw_text(
    scene: *mut VelloSceneHost,
    font_bytes: *const u8,
    font_len: usize,
    font_index: u32,
    font_size: f32,
    tx: f64,
    ty: f64,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    text_utf8: *const u8,
    text_len: usize,
) -> f32 {
    vello_scene_draw_text_ex(
        scene, font_bytes, font_len, font_index, font_size, 400.0, tx, ty, r, g, b, a, text_utf8,
        text_len,
    )
}

/// Measure UTF-8 advance width with optional variable-font weight.
#[no_mangle]
pub unsafe extern "C" fn vello_measure_text_ex(
    font_bytes: *const u8,
    font_len: usize,
    font_index: u32,
    font_size: f32,
    weight: f32,
    text_utf8: *const u8,
    text_len: usize,
) -> f32 {
    if font_bytes.is_null() || font_len == 0 || text_utf8.is_null() || text_len == 0 {
        return 0.0;
    }
    let text_bytes = std::slice::from_raw_parts(text_utf8, text_len);
    let Ok(text) = std::str::from_utf8(text_bytes) else {
        return 0.0;
    };
    let cached = cached_font(font_bytes, font_len, font_index);
    shape_text_into_scratch(&cached, font_index, font_size, weight, text, None)
}

/// Measure UTF-8 advance width without recording into the scene.
#[no_mangle]
pub unsafe extern "C" fn vello_measure_text(
    font_bytes: *const u8,
    font_len: usize,
    font_index: u32,
    font_size: f32,
    text_utf8: *const u8,
    text_len: usize,
) -> f32 {
    vello_measure_text_ex(font_bytes, font_len, font_index, font_size, 400.0, text_utf8, text_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_cache_reuses_blob_and_detects_mutation() {
        let mut cache = ImageCache::new();
        let mut pixels = vec![10u8; 32 * 32 * 4];
        let img1 = cache.get_or_insert(32, 32, &pixels);
        let img2 = cache.get_or_insert(32, 32, &pixels);
        assert_eq!(img1.data.id(), img2.data.id());

        let mid = pixels.len() / 2;
        pixels[mid] = 250;
        let img3 = cache.get_or_insert(32, 32, &pixels);
        assert_ne!(img1.data.id(), img3.data.id());
    }

    #[test]
    fn image_cache_respects_budget_eviction() {
        let mut cache = ImageCache::new();
        let chunk = vec![7u8; 1024 * 1024];
        for i in 0..140u8 {
            let mut buf = chunk.clone();
            buf[0] = i;
            let _ = cache.get_or_insert(512, 512, &buf);
        }
        assert!(cache.map.len() <= ImageCache::MAX_ENTRIES);
        assert!(cache.total_bytes <= ImageCache::MAX_BYTES);
    }

    #[test]
    fn scene_draw_image_ex_and_blurred_rect_record_cleanly() {
        unsafe {
            let scene = vello_scene_new();
            assert!(!scene.is_null());
            let pixels = vec![180u8; 16 * 16 * 4];
            for mode in 0u8..=5u8 {
                vello_scene_draw_image_ex(
                    scene,
                    10.0,
                    20.0,
                    200.0,
                    100.0,
                    16,
                    16,
                    pixels.as_ptr(),
                    0.25,
                    mode,
                    0.5,
                    0.5,
                    1.0,
                    1,
                    8.0,
                );
            }
            vello_scene_draw_blurred_rounded_rect(scene, 0.0, 0.0, 100.0, 40.0, 8.0, 4.0, 0, 0, 0, 90);
            vello_scene_stroke_rounded_rect(scene, 5.0, 5.0, 90.0, 30.0, 6.0, 1.5, 255, 255, 255, 200);
            vello_scene_fill_gradient_rounded_rect(
                scene, 5.0, 5.0, 90.0, 30.0, 6.0, 5.0, 5.0, 5.0, 35.0, 20, 30, 40, 255, 40, 50, 60, 255,
            );
            vello_scene_stroke_gradient_rounded_rect(
                scene, 5.0, 5.0, 90.0, 30.0, 6.0, 1.0, 5.0, 5.0, 5.0, 35.0, 200, 200, 200, 80, 200, 200, 200, 0,
            );
            vello_scene_stroke_circle(scene, 40.0, 40.0, 12.0, 2.0, 255, 0, 0, 255);
            vello_scene_free(scene);
        }
    }

    #[test]
    fn select_surface_format_prefers_unorm_over_srgb() {
        assert_eq!(
            select_surface_format(&[TextureFormat::Bgra8UnormSrgb, TextureFormat::Bgra8Unorm]),
            TextureFormat::Bgra8Unorm
        );
        assert_eq!(
            select_surface_format(&[TextureFormat::Rgba8UnormSrgb, TextureFormat::Rgba8Unorm]),
            TextureFormat::Rgba8Unorm
        );
        assert_eq!(
            select_surface_format(&[TextureFormat::Bgra8UnormSrgb, TextureFormat::Rgba8UnormSrgb]),
            TextureFormat::Bgra8UnormSrgb
        );
    }
}
