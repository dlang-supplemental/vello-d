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
use vello::wgpu::util::TextureBlitter;
use vello::wgpu::{
    Backends, Buffer, BufferDescriptor, BufferUsages, CommandEncoderDescriptor, Device,
    DeviceDescriptor, Extent3d, Instance, InstanceDescriptor, MapMode, PollType, PowerPreference,
    PresentMode, Queue, RequestAdapterOptions, Surface, SurfaceConfiguration, SurfaceError,
    SurfaceTargetUnsafe, TexelCopyBufferInfo, TexelCopyBufferLayout, Texture, TextureDescriptor,
    TextureFormat, TextureUsages, TextureView, TextureViewDescriptor,
};
use vello::{AaConfig, AaSupport, Glyph, RenderParams, Renderer, RendererOptions, Scene};

struct CachedFont {
    font_data: FontData,
    units_per_em: f32,
    ascii_gids: [u32; 128],
    ascii_advances: [f32; 128],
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
        }
    }

    let blob = Blob::new(Arc::new(owned));
    let entry = Arc::new(CachedFont {
        font_data: FontData::new(blob, font_index),
        units_per_em,
        ascii_gids,
        ascii_advances,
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

        let data: Box<[u8]> = slice.to_vec().into_boxed_slice();
        let image = ImageData {
            data: Blob::new(Arc::new(data)),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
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

pub struct VelloContext {
    pub instance: Instance,
    pub surface: Surface<'static>,
    pub device: Device,
    pub queue: Queue,
    pub renderer: Renderer,
    pub config: SurfaceConfiguration,
    pub target_texture: Texture,
    pub target_view: TextureView,
    pub blit_view: TextureView,
    pub blitter: TextureBlitter,
    pub readback_buf: Option<Buffer>,
    pub readback_size: u64,
}

/// Scene plus path builder / current transform / glyph scratch. Opaque to D as `VelloScene`.
pub struct VelloSceneHost {
    pub scene: Scene,
    pub path: BezPath,
    pub transform: Affine,
    pub glyph_scratch: Vec<Glyph>,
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
        desired_maximum_frame_latency: 1,
    };
    surface.configure(&device, &config);

    let (target_texture, target_view, blit_view) = create_target(&device, width, height, format.is_srgb());
    let blitter = TextureBlitter::new(&device, format);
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
        surface,
        device,
        queue,
        renderer,
        config,
        target_texture,
        target_view,
        blit_view,
        blitter,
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
    if matches!(backend, VelloBackend::All | VelloBackend::Dx11) {
        for mask in [Backends::VULKAN, Backends::DX12, Backends::all()] {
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
    if ctx.config.width == 0 || ctx.config.height == 0 {
        return 0;
    }

    let surface_texture = match ctx.surface.get_current_texture() {
        Ok(tex) => tex,
        Err(SurfaceError::Outdated | SurfaceError::Lost) => {
            ctx.surface.configure(&ctx.device, &ctx.config);
            match ctx.surface.get_current_texture() {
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
                width: ctx.config.width,
                height: ctx.config.height,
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
            label: Some("Vello Blit Encoder"),
        });
    ctx.blitter
        .copy(&ctx.device, &mut encoder, &ctx.blit_view, &surface_view);

    ctx.queue.submit(std::iter::once(encoder.finish()));
    surface_texture.present();
    1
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
    let width = ctx.config.width;
    let height = ctx.config.height;
    let needed = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if width == 0 || height == 0 || out_rgba.is_null() || out_len < needed {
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
        if ctx.config.width == width && ctx.config.height == height {
            return;
        }
        ctx.config.width = width;
        ctx.config.height = height;
        ctx.surface.configure(&ctx.device, &ctx.config);
        let (tex, view, blit_view) = create_target(&ctx.device, width, height, ctx.config.format.is_srgb());
        ctx.target_texture = tex;
        ctx.target_view = view;
        ctx.blit_view = blit_view;
    }
}

#[no_mangle]
pub unsafe extern "C" fn vello_scene_new() -> *mut VelloSceneHost {
    Box::into_raw(Box::new(VelloSceneHost {
        scene: Scene::new(),
        path: BezPath::new(),
        transform: Affine::IDENTITY,
        glyph_scratch: Vec::with_capacity(128),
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

    let iq = match quality {
        0 => ImageQuality::Low,
        2 => ImageQuality::High,
        _ => ImageQuality::Medium,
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
    text: &str,
    out: Option<&mut Vec<Glyph>>,
) -> f32 {
    let size_px = font_size.max(1.0);
    if cached.units_per_em > 0.0 && text.is_ascii() {
        let scale = size_px / cached.units_per_em;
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
                pen_x += cached.ascii_advances[b as usize] * scale;
            }
        } else {
            for &b in text.as_bytes() {
                let gid = cached.ascii_gids[b as usize];
                if gid == 0 && b != b' ' {
                    continue;
                }
                pen_x += cached.ascii_advances[b as usize] * scale;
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
    let metrics = font_ref.glyph_metrics(size, LocationRef::default());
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
        text,
        Some(&mut host.glyph_scratch),
    );
    if host.glyph_scratch.is_empty() {
        return 0.0;
    }
    host.scene
        .draw_glyphs(&cached.font_data)
        .font_size(font_size.max(1.0))
        .hint(true)
        .transform(host.transform * Affine::translate((tx, ty)))
        .brush(color_rgba(r, g, b, a))
        .draw(Fill::NonZero, host.glyph_scratch.iter().copied());
    pen_x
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
    if font_bytes.is_null() || font_len == 0 || text_utf8.is_null() || text_len == 0 {
        return 0.0;
    }
    let text_bytes = std::slice::from_raw_parts(text_utf8, text_len);
    let Ok(text) = std::str::from_utf8(text_bytes) else {
        return 0.0;
    };
    let cached = cached_font(font_bytes, font_len, font_index);
    shape_text_into_scratch(&cached, font_index, font_size, text, None)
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
