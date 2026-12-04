//! wgpu backend (ADR 0102, ADR 0110; renderer spec section 5.5).
//!
//! Device creation is slow relative to the startup budget, so it runs on a
//! worker thread started at process launch ([`GpuContext::create`]), in
//! parallel with window creation and the PTY spawn (ADR 0102). On Windows
//! the surface is a DXGI swapchain on a DirectComposition visual
//! (`SurfaceTargetUnsafe::CompositionVisual`, wgpu 30.0.2), which is what
//! makes per-pixel alpha over Mica possible (ADR 0110). Offscreen targets
//! serve the image tests: WARP on Windows CI, Vulkan on Linux developer
//! machines.
//!
//! The shader is `crates/render/shaders/terminal.wgsl`, the same source the
//! GL backend translates; the draw structure is the GL backend's: per pass
//! one instanced draw for `below`, one per atlas page used by `glyphs`
//! (ascending page order) and one for `above`, all instances of a frame
//! written into one buffer. Pixel results follow
//! `crabitty_render::SoftBackend`'s documented semantics up to the GPU's
//! arithmetic (spec 13.2 tolerance).
//!
//! Only [`surface`] may use `unsafe` (creating a surface from raw handles).

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use std::collections::BTreeMap;

use crabitty_render::{
    AtlasFormat, Backend, BackendCaps, BackendError, Frame, FrameStats, GlyphInstance, Image,
    ImageInstance, RectInstance,
};

pub mod surface;

pub use surface::SurfaceTarget;

/// Largest atlas page edge the renderer asks for (spec 5.2).
const ATLAS_LIMIT: u32 = 4096;

/// Bytes per instance (both kinds; asserted by the render crate).
const STRIDE: u64 = 32;

/// Bytes per image instance (asserted by the render crate).
const IMAGE_STRIDE: u64 = 48;

/// The shared shader source.
const SHADER: &str = include_str!("../../render/shaders/terminal.wgsl");

/// Format of offscreen (readback) targets.
const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Device selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuOptions {
    /// Prefer the low-power adapter (ADR 0102). Default true.
    pub low_power: bool,
    /// Use the software adapter (WARP on Windows); for CI image tests.
    pub force_fallback_adapter: bool,
}

impl Default for GpuOptions {
    fn default() -> Self {
        Self {
            low_power: true,
            force_fallback_adapter: false,
        }
    }
}

/// An instance, adapter, device and queue. `Send`, so it can be created on
/// a worker thread and moved to the UI thread.
#[derive(Debug)]
pub struct GpuContext {
    /// The instance.
    pub instance: wgpu::Instance,
    /// The adapter.
    pub adapter: wgpu::Adapter,
    /// The device, created with `MemoryHints::MemoryUsage` (ADR 0102).
    pub device: wgpu::Device,
    /// Its queue.
    pub queue: wgpu::Queue,
}

/// The backends this build enables: DX12 on Windows (WARP included),
/// Vulkan then GLES on Android, Metal on Apple targets, Vulkan elsewhere
/// (ADR 0102, ADR 0125; mobile spec 13.2). The GLES and Metal backends
/// exist only where the phone surface crate turns on wgpu's `gles` and
/// `metal` features for those targets.
pub fn enabled_backends() -> wgpu::Backends {
    if cfg!(windows) {
        wgpu::Backends::DX12
    } else if cfg!(target_os = "android") {
        wgpu::Backends::VULKAN | wgpu::Backends::GL
    } else if cfg!(target_vendor = "apple") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    }
}

/// A new instance for [`enabled_backends`].
pub fn new_instance() -> wgpu::Instance {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = enabled_backends();
    desc.flags = wgpu::InstanceFlags::from_build_config().with_env();
    wgpu::Instance::new(desc)
}

/// Every adapter of `instance` for [`enabled_backends`] (tests compare all
/// of them).
pub fn enumerate_adapters(instance: &wgpu::Instance) -> Vec<wgpu::Adapter> {
    block_on(instance.enumerate_adapters(enabled_backends()))
}

impl GpuContext {
    /// Creates the device, blocking the calling thread. Call it on a worker
    /// thread.
    pub fn create(options: GpuOptions) -> Result<Self, BackendError> {
        let instance = new_instance();
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: if options.low_power {
                wgpu::PowerPreference::LowPower
            } else {
                wgpu::PowerPreference::HighPerformance
            },
            force_fallback_adapter: options.force_fallback_adapter,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .map_err(|e| BackendError::Device(format!("no GPU adapter: {e}")))?;
        Self::with_adapter(instance, adapter)
    }

    /// Creates the device on a chosen adapter (tests enumerate them).
    pub fn with_adapter(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
    ) -> Result<Self, BackendError> {
        let limits = required_limits(&adapter.limits());
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("terminal"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| BackendError::Device(format!("no GPU device: {e}")))?;
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
        })
    }
}

/// The limits the device is requested with. The renderer draws instanced
/// quads from one vertex buffer (stride at most [`IMAGE_STRIDE`]) with two
/// bind groups (a 32-byte uniform buffer; a texture and a sampler): no
/// compute, no storage buffers or textures. WebGL2-class limits are what
/// every GLES 3.0 adapter grants (`downlevel_defaults` asks for compute
/// and storage limits a GLES 3.0 adapter reports as 0, and the device is
/// refused); the texture sizes are the adapter's own, as before, so a
/// desktop adapter keeps its large atlas pages and surfaces.
fn required_limits(adapter: &wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.clone())
}

/// Runs a future to completion on this thread. wgpu's native futures are
/// ready immediately or after the device is polled; nothing else runs here.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(v) => return v,
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

/// What to draw into this frame.
#[derive(Debug)]
pub enum WgpuTarget<'t> {
    /// The next texture of the configured surface, presented after drawing.
    Surface,
    /// An offscreen texture of the frame's size, read back into the image
    /// (tests). The image is resized to `Frame::size`.
    Readback(&'t mut Image),
}

#[derive(Debug)]
struct Page {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    format: AtlasFormat,
    width: u32,
    height: u32,
}

#[derive(Debug)]
struct Pipelines {
    format: wgpu::TextureFormat,
    rect: wgpu::RenderPipeline,
    glyph: wgpu::RenderPipeline,
    image: wgpu::RenderPipeline,
}

/// An inline-image texture.
#[derive(Debug)]
struct ImageTex {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

/// GPU objects; dropped together by [`Backend::reset`].
#[derive(Debug)]
struct Resources {
    shader: wgpu::ShaderModule,
    atlas_layout: wgpu::BindGroupLayout,
    rect_layout: wgpu::PipelineLayout,
    glyph_layout: wgpu::PipelineLayout,
    globals: wgpu::Buffer,
    globals_group: wgpu::BindGroup,
    pipelines: Vec<Pipelines>,
    instances: Option<wgpu::Buffer>,
    pages: Vec<Page>,
    images: BTreeMap<u32, ImageTex>,
    /// Offscreen colour target and readback buffer, kept between frames.
    offscreen: Option<(wgpu::Texture, wgpu::Buffer, u32, u32)>,
}

/// One draw of the frame.
#[derive(Clone, Copy, Debug)]
enum Draw {
    Rects { base: u64, count: u32 },
    Glyphs { base: u64, count: u32, page: u16 },
    Images { base: u64, count: u32, texture: u32 },
}

/// The wgpu backend.
#[derive(Debug)]
pub struct WgpuBackend {
    ctx: GpuContext,
    surface: Option<wgpu::Surface<'static>>,
    config: Option<wgpu::SurfaceConfiguration>,
    res: Option<Resources>,
    scratch: Vec<u8>,
    draws: Vec<Draw>,
    sorted: Vec<GlyphInstance>,
    lost: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

impl WgpuBackend {
    /// A backend drawing to a window surface of `width` by `height` physical
    /// pixels with premultiplied alpha.
    pub fn with_surface(
        ctx: GpuContext,
        target: SurfaceTarget,
        width: u32,
        height: u32,
    ) -> Result<Self, BackendError> {
        let surface = surface::create(&ctx.instance, target)?;
        let caps = surface.get_capabilities(&ctx.adapter);
        // Not an sRGB format: values are written as computed (spec 7.4).
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .ok_or_else(|| {
                BackendError::Device(format!(
                    "surface offers no 8-bit non-sRGB format: {:?}",
                    caps.formats
                ))
            })?;
        let alpha_mode = if caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
        {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else {
            caps.alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto)
        };
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: Default::default(),
            width: width.max(1),
            height: height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode,
            view_formats: Vec::new(),
        };
        let mut backend = Self::offscreen(ctx);
        backend.surface = Some(surface);
        backend.config = Some(config);
        backend.resize(width, height);
        Ok(backend)
    }

    /// A backend without a surface; only [`WgpuTarget::Readback`] works.
    pub fn offscreen(ctx: GpuContext) -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        {
            let lost = Arc::clone(&lost);
            ctx.device.set_device_lost_callback(move |_, _| {
                lost.store(true, Ordering::Relaxed);
            });
            let error = Arc::clone(&error);
            ctx.device
                .on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
                    if let Ok(mut slot) = error.lock() {
                        slot.get_or_insert_with(|| e.to_string());
                    }
                }));
        }
        Self {
            ctx,
            surface: None,
            config: None,
            res: None,
            scratch: Vec::new(),
            draws: Vec::new(),
            sorted: Vec::new(),
            lost,
            error,
        }
    }

    /// Reconfigures the surface after a resize or DPI change. A zero size
    /// (minimised window) is ignored.
    pub fn resize(&mut self, width: u32, height: u32) {
        let (Some(surface), Some(config)) = (&self.surface, &mut self.config) else {
            return;
        };
        if width == 0 || height == 0 {
            return;
        }
        config.width = width;
        config.height = height;
        surface.configure(&self.ctx.device, config);
    }

    /// The device context.
    pub fn context(&self) -> &GpuContext {
        &self.ctx
    }

    /// Whether the configured surface composites with premultiplied alpha.
    pub fn surface_alpha(&self) -> Option<wgpu::CompositeAlphaMode> {
        self.config.as_ref().map(|c| c.alpha_mode)
    }

    /// Makes the window surface see-through (`true`) or opaque again, and
    /// returns whether it is see-through now.
    ///
    /// A surface that composites with premultiplied alpha is see-through
    /// already, and stays so. On Apple systems the Metal surface offers
    /// only `Opaque` and `PostMultiplied`; wgpu's Metal backend turns
    /// `PostMultiplied` into a layer that is not opaque, and Core
    /// Animation composites every layer's pixels as premultiplied, which
    /// is what the renderer writes (spec 7.4). So there `PostMultiplied`
    /// is taken for a see-through window and `Opaque` again for an opaque
    /// one. Elsewhere nothing changes. A surface-less backend answers
    /// `false`.
    pub fn set_translucent(&mut self, on: bool) -> bool {
        let (Some(surface), Some(config)) = (&self.surface, &mut self.config) else {
            return false;
        };
        if config.alpha_mode == wgpu::CompositeAlphaMode::PreMultiplied {
            return true;
        }
        if !cfg!(target_vendor = "apple") {
            return false;
        }
        let modes = surface.get_capabilities(&self.ctx.adapter).alpha_modes;
        let want = if on {
            wgpu::CompositeAlphaMode::PostMultiplied
        } else {
            wgpu::CompositeAlphaMode::Opaque
        };
        if !modes.contains(&want) {
            return false;
        }
        if config.alpha_mode != want {
            config.alpha_mode = want;
            surface.configure(&self.ctx.device, config);
        }
        on
    }

    /// Waits until the GPU has finished all submitted work (tests and
    /// measurements).
    pub fn finish(&self) {
        let _ = self.ctx.device.poll(wgpu::PollType::wait_indefinitely());
    }

    fn ensure_resources(&mut self) {
        if self.res.is_some() {
            return;
        }
        let device = &self.ctx.device;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("terminal.wgsl"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("globals"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(32),
                },
                count: None,
            }],
        });
        let atlas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("atlas"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let rect_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rect"),
            bind_group_layouts: &[Some(&globals_layout)],
            immediate_size: 0,
        });
        let glyph_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("glyph"),
            bind_group_layouts: &[Some(&globals_layout), Some(&atlas_layout)],
            immediate_size: 0,
        });
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let globals_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals"),
            layout: &globals_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals.as_entire_binding(),
            }],
        });
        self.res = Some(Resources {
            shader,
            atlas_layout,
            rect_layout,
            glyph_layout,
            globals,
            globals_group,
            pipelines: Vec::new(),
            instances: None,
            pages: Vec::new(),
            images: BTreeMap::new(),
            offscreen: None,
        });
    }

    fn pipelines(&mut self, format: wgpu::TextureFormat) -> usize {
        let res = self.res.as_mut().expect("resources exist");
        if let Some(i) = res.pipelines.iter().position(|p| p.format == format) {
            return i;
        }
        let device = &self.ctx.device;
        let make = |layout: &wgpu::PipelineLayout,
                    vs: &str,
                    fs: &str,
                    stride: u64,
                    attributes: &[wgpu::VertexAttribute]| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(vs),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: &res.shader,
                    entry_point: Some(vs),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: stride,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes,
                    })],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &res.shader,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let rect = make(
            &res.rect_layout,
            "vs_rect",
            "fs_rect",
            STRIDE,
            &wgpu::vertex_attr_array![0 => Float32x4, 1 => Unorm8x4, 2 => Uint32, 3 => Float32x2],
        );
        let glyph = make(
            &res.glyph_layout,
            "vs_glyph",
            "fs_glyph",
            STRIDE,
            &wgpu::vertex_attr_array![0 => Float32x4, 1 => Uint16x4, 2 => Unorm8x4, 3 => Uint16x2],
        );
        // ImageInstance: rect at 0, uv at 16, texture (unused by the
        // shader) at 32, alpha at 36.
        let image = make(
            &res.glyph_layout,
            "vs_image",
            "fs_image",
            IMAGE_STRIDE,
            &[
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x4,
                    offset: 0,
                    shader_location: 0,
                },
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x4,
                    offset: 16,
                    shader_location: 1,
                },
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32,
                    offset: 36,
                    shader_location: 2,
                },
            ],
        );
        res.pipelines.push(Pipelines {
            format,
            rect,
            glyph,
            image,
        });
        res.pipelines.len() - 1
    }

    /// Checks the frame against the current pages and limits before any
    /// GPU call, with the soft backend's rules.
    fn validate(&self, frame: &Frame<'_>) -> Result<(), BackendError> {
        let err = |m: String| Err(BackendError::Device(m));
        let limit = self
            .ctx
            .device
            .limits()
            .max_texture_dimension_2d
            .min(ATLAS_LIMIT);
        let mut pages: Vec<(AtlasFormat, u32, u32)> = if frame.reset_atlas {
            Vec::new()
        } else {
            self.res
                .as_ref()
                .map(|r| {
                    r.pages
                        .iter()
                        .map(|p| (p.format, p.width, p.height))
                        .collect()
                })
                .unwrap_or_default()
        };
        for d in frame.new_pages {
            if usize::from(d.page) != pages.len() {
                return err(format!("atlas page {} created out of order", d.page));
            }
            let (w, h) = (u32::from(d.width), u32::from(d.height));
            if w == 0 || h == 0 || w > limit || h > limit {
                return err(format!("atlas page {} has invalid size {w}x{h}", d.page));
            }
            pages.push((d.format, w, h));
        }
        for up in frame.uploads {
            let Some(&(format, pw, ph)) = pages.get(usize::from(up.page)) else {
                return err(format!("upload to missing atlas page {}", up.page));
            };
            let [x, y, w, h] = up.rect.map(u32::from);
            if x + w > pw || y + h > ph {
                return err(format!(
                    "upload {:?} outside atlas page {}",
                    up.rect, up.page
                ));
            }
            if up.data.len() != (w * h) as usize * format.bytes_per_texel() {
                return err(format!(
                    "upload {:?} carries {} bytes",
                    up.rect,
                    up.data.len()
                ));
            }
        }
        for g in frame.passes.iter().flat_map(|p| p.glyphs) {
            let Some(&(_, pw, ph)) = pages.get(usize::from(g.page)) else {
                return err(format!("glyph on missing atlas page {}", g.page));
            };
            let [x, y, w, h] = g.uv.map(u32::from);
            if x + w > pw || y + h > ph {
                return err(format!(
                    "glyph texels {:?} outside atlas page {}",
                    g.uv, g.page
                ));
            }
        }
        let [w, h] = frame.size;
        if w == 0 || h == 0 {
            return err(format!("empty target {w}x{h}"));
        }
        let mut sizes: BTreeMap<u32, (u32, u32)> = self
            .res
            .as_ref()
            .map(|r| {
                r.images
                    .iter()
                    .map(|(id, t)| (*id, (t.width, t.height)))
                    .collect()
            })
            .unwrap_or_default();
        crabitty_render::validate_images(frame, &mut sizes, limit)?;
        Ok(())
    }

    /// Frees, creates and uploads image textures (validated before).
    fn apply_images(&mut self, frame: &Frame<'_>) -> u64 {
        let device = &self.ctx.device;
        let queue = &self.ctx.queue;
        let res = self.res.as_mut().expect("resources exist");
        for id in frame.image_frees {
            res.images.remove(id);
        }
        for d in frame.image_textures {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("image"),
                size: wgpu::Extent3d {
                    width: d.width,
                    height: d.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("image"),
                layout: &res.atlas_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                }],
            });
            res.images.insert(
                d.id,
                ImageTex {
                    texture,
                    bind_group,
                    width: d.width,
                    height: d.height,
                },
            );
        }
        let mut bytes = 0;
        for u in frame.image_uploads {
            let Some(t) = res.images.get(&u.id) else {
                continue;
            };
            bytes += u.data.len() as u64;
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &t.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                u.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(t.width * 4),
                    rows_per_image: Some(t.height),
                },
                wgpu::Extent3d {
                    width: t.width,
                    height: t.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        bytes
    }

    fn apply_atlas(&mut self, frame: &Frame<'_>) -> u64 {
        let device = &self.ctx.device;
        let queue = &self.ctx.queue;
        let res = self.res.as_mut().expect("resources exist");
        if frame.reset_atlas {
            res.pages.clear();
        }
        for d in frame.new_pages {
            let format = match d.format {
                AtlasFormat::Mask8 => wgpu::TextureFormat::R8Unorm,
                AtlasFormat::Rgba8Premul => wgpu::TextureFormat::Rgba8Unorm,
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("atlas page"),
                size: wgpu::Extent3d {
                    width: u32::from(d.width),
                    height: u32::from(d.height),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("atlas page"),
                layout: &res.atlas_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                }],
            });
            res.pages.push(Page {
                texture,
                bind_group,
                format: d.format,
                width: u32::from(d.width),
                height: u32::from(d.height),
            });
        }
        let mut bytes = 0;
        for up in frame.uploads {
            let page = &res.pages[usize::from(up.page)];
            let [x, y, w, h] = up.rect.map(u32::from);
            bytes += up.data.len() as u64;
            if w == 0 || h == 0 {
                continue;
            }
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &page.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                up.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * page.format.bytes_per_texel() as u32),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
        bytes
    }

    /// Lays out every instance of the frame in `scratch` and lists the
    /// draws in order.
    fn build(&mut self, frame: &Frame<'_>) {
        self.scratch.clear();
        self.draws.clear();
        fn push_rects(scratch: &mut Vec<u8>, draws: &mut Vec<Draw>, rects: &[RectInstance]) {
            if rects.is_empty() {
                return;
            }
            draws.push(Draw::Rects {
                base: scratch.len() as u64,
                count: rects.len() as u32,
            });
            scratch.extend_from_slice(bytemuck::cast_slice(rects));
        }
        fn push_images(scratch: &mut Vec<u8>, draws: &mut Vec<Draw>, images: &[ImageInstance]) {
            let mut start = 0;
            while start < images.len() {
                let texture = images[start].texture;
                let end = start
                    + images[start..]
                        .iter()
                        .take_while(|i| i.texture == texture)
                        .count();
                draws.push(Draw::Images {
                    base: scratch.len() as u64,
                    count: (end - start) as u32,
                    texture,
                });
                scratch.extend_from_slice(bytemuck::cast_slice(&images[start..end]));
                start = end;
            }
        }
        for pass in frame.passes {
            push_images(&mut self.scratch, &mut self.draws, pass.images_under);
            push_rects(&mut self.scratch, &mut self.draws, pass.below);
            push_images(&mut self.scratch, &mut self.draws, pass.images_mid);
            if !pass.glyphs.is_empty() {
                self.sorted.clear();
                self.sorted.extend_from_slice(pass.glyphs);
                // Stable: instance order is kept within a page.
                self.sorted.sort_by_key(|g| g.page);
                let mut start = 0;
                while start < self.sorted.len() {
                    let page = self.sorted[start].page;
                    let end = start
                        + self.sorted[start..]
                            .iter()
                            .take_while(|g| g.page == page)
                            .count();
                    self.draws.push(Draw::Glyphs {
                        base: self.scratch.len() as u64,
                        count: (end - start) as u32,
                        page,
                    });
                    self.scratch
                        .extend_from_slice(bytemuck::cast_slice(&self.sorted[start..end]));
                    start = end;
                }
            }
            push_rects(&mut self.scratch, &mut self.draws, pass.above);
            push_images(&mut self.scratch, &mut self.draws, pass.images_over);
        }
    }

    /// Records the frame's clear and draws into `view` (`width` by
    /// `height`, `format`).
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        let pi = self.pipelines(format);
        let device = &self.ctx.device;
        let queue = &self.ctx.queue;
        let res = self.res.as_mut().expect("resources exist");
        // The fragment position has a top-left origin with y downwards in
        // wgpu, so no flip (terminal.wgsl `target_pixel`).
        let globals: [f32; 8] = [width as f32, height as f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0];
        queue.write_buffer(&res.globals, 0, bytemuck::cast_slice(&globals));
        if !self.scratch.is_empty() {
            let needed = self.scratch.len() as u64;
            if res.instances.as_ref().is_none_or(|b| b.size() < needed) {
                res.instances = Some(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("instances"),
                    size: needed.next_power_of_two().max(4096),
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            if let Some(buf) = &res.instances {
                queue.write_buffer(buf, 0, &self.scratch);
            }
        }
        let [r, g, b, a] = frame.clear.map(|c| f64::from(c) / 255.0);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("frame"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        let pipes = &res.pipelines[pi];
        pass.set_bind_group(0, &res.globals_group, &[]);
        let Some(instances) = &res.instances else {
            return;
        };
        for d in &self.draws {
            match *d {
                Draw::Rects { base, count } => {
                    pass.set_pipeline(&pipes.rect);
                    pass.set_vertex_buffer(
                        0,
                        instances.slice(base..base + u64::from(count) * STRIDE),
                    );
                    pass.draw(0..4, 0..count);
                }
                Draw::Glyphs { base, count, page } => {
                    pass.set_pipeline(&pipes.glyph);
                    pass.set_bind_group(1, &res.pages[usize::from(page)].bind_group, &[]);
                    pass.set_vertex_buffer(
                        0,
                        instances.slice(base..base + u64::from(count) * STRIDE),
                    );
                    pass.draw(0..4, 0..count);
                }
                Draw::Images {
                    base,
                    count,
                    texture,
                } => {
                    let Some(t) = res.images.get(&texture) else {
                        continue;
                    };
                    pass.set_pipeline(&pipes.image);
                    pass.set_bind_group(1, &t.bind_group, &[]);
                    pass.set_vertex_buffer(
                        0,
                        instances.slice(base..base + u64::from(count) * IMAGE_STRIDE),
                    );
                    pass.draw(0..4, 0..count);
                }
            }
        }
    }

    fn take_error(&self) -> Result<(), BackendError> {
        if self.lost.load(Ordering::Relaxed) {
            return Err(BackendError::Lost);
        }
        match self.error.lock().ok().and_then(|mut e| e.take()) {
            Some(msg) => Err(BackendError::Device(msg)),
            None => Ok(()),
        }
    }

    fn draw_readback(&mut self, frame: &Frame<'_>, image: &mut Image) -> Result<(), BackendError> {
        let [w, h] = frame.size;
        let device = self.ctx.device.clone();
        let res = self.res.as_mut().expect("resources exist");
        // Rows of a buffer copy are aligned to 256 bytes.
        let row = (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        if res
            .offscreen
            .as_ref()
            .is_none_or(|(_, _, ow, oh)| (*ow, *oh) != (w, h))
        {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("offscreen target"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: OFFSCREEN_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("readback"),
                size: u64::from(row) * u64::from(h),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            res.offscreen = Some((texture, buffer, w, h));
        }
        let (texture, buffer) = match &res.offscreen {
            Some((t, b, _, _)) => (t.clone(), b.clone()),
            None => unreachable!("created above"),
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        self.encode(frame, &mut encoder, &view, OFFSCREEN_FORMAT, w, h);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.ctx.queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let mapped = Arc::new(Mutex::new(None));
        {
            let mapped = Arc::clone(&mapped);
            slice.map_async(wgpu::MapMode::Read, move |r| {
                if let Ok(mut m) = mapped.lock() {
                    *m = Some(r);
                }
            });
        }
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| BackendError::Device(format!("poll: {e}")))?;
        self.take_error()?;
        match mapped.lock().ok().and_then(|mut m| m.take()) {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(BackendError::Device(format!("readback map: {e}"))),
            None => return Err(BackendError::Device("readback never mapped".into())),
        }
        if (image.width, image.height) != (w, h) {
            *image = Image::new(w, h);
        }
        {
            let data = slice
                .get_mapped_range()
                .map_err(|e| BackendError::Device(format!("readback range: {e}")))?;
            let stride = w as usize * 4;
            for (y, src) in data.chunks(row as usize).take(h as usize).enumerate() {
                image.pixels[y * stride..(y + 1) * stride].copy_from_slice(&src[..stride]);
            }
        }
        buffer.unmap();
        Ok(())
    }

    fn draw_surface(&mut self, frame: &Frame<'_>) -> Result<(), BackendError> {
        let Some(surface) = &self.surface else {
            return Err(BackendError::Device("no surface".into()));
        };
        let surface_texture = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                // Reconfigure at the last known size; the caller draws again.
                if let Some(config) = &self.config {
                    surface.configure(&self.ctx.device, config);
                }
                return Err(BackendError::Outdated);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Err(BackendError::Outdated);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                self.take_error()?;
                return Err(BackendError::Device("surface validation error".into()));
            }
        };
        let tex = &surface_texture.texture;
        let (format, w, h) = (tex.format(), tex.width(), tex.height());
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.ctx.device.create_command_encoder(&Default::default());
        self.encode(frame, &mut encoder, &view, format, w, h);
        self.ctx.queue.submit([encoder.finish()]);
        self.ctx.queue.present(surface_texture);
        self.take_error()
    }
}

impl Backend for WgpuBackend {
    type Target<'t> = WgpuTarget<'t>;

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            max_texture_size: self.ctx.device.limits().max_texture_dimension_2d,
            // Apple's `PostMultiplied` is premultiplied in effect
            // (`set_translucent`).
            transparent: self.config.as_ref().is_some_and(|c| {
                c.alpha_mode == wgpu::CompositeAlphaMode::PreMultiplied
                    || (cfg!(target_vendor = "apple")
                        && c.alpha_mode == wgpu::CompositeAlphaMode::PostMultiplied)
            }),
        }
    }

    fn draw(
        &mut self,
        frame: &Frame<'_>,
        target: WgpuTarget<'_>,
    ) -> Result<FrameStats, BackendError> {
        self.take_error()?;
        self.ensure_resources();
        self.validate(frame)?;
        let upload_bytes = self.apply_atlas(frame) + self.apply_images(frame);
        self.build(frame);
        match target {
            WgpuTarget::Surface => self.draw_surface(frame)?,
            WgpuTarget::Readback(image) => self.draw_readback(frame, image)?,
        }
        Ok(FrameStats {
            draw_calls: self.draws.len() as u32,
            upload_bytes,
        })
    }

    fn reset(&mut self) {
        // Dropping wgpu objects releases them once the GPU is done.
        self.res = None;
        if let Ok(mut e) = self.error.lock() {
            *e = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gles_3_0_adapter_can_grant_the_limits() {
        let gles30 = wgpu::Limits::downlevel_webgl2_defaults();
        assert!(required_limits(&gles30).check_limits(&gles30));
        // What was requested before: refused by such an adapter.
        assert!(!wgpu::Limits::downlevel_defaults().check_limits(&gles30));
    }

    #[test]
    fn a_desktop_adapter_keeps_its_texture_sizes() {
        let desktop = wgpu::Limits {
            max_texture_dimension_1d: 16384,
            max_texture_dimension_2d: 16384,
            max_texture_dimension_3d: 2048,
            ..wgpu::Limits::default()
        };
        let req = required_limits(&desktop);
        assert!(req.check_limits(&desktop));
        assert_eq!(req.max_texture_dimension_2d, 16384);
    }

    #[test]
    fn the_limits_cover_what_the_renderer_uses() {
        let req = required_limits(&wgpu::Limits::downlevel_webgl2_defaults());
        assert!(u64::from(req.max_vertex_buffer_array_stride) >= IMAGE_STRIDE.max(STRIDE));
        assert!(req.max_vertex_attributes >= 4);
        assert!(req.max_vertex_buffers >= 1);
        assert!(req.max_bind_groups >= 2);
        assert!(req.max_uniform_buffers_per_shader_stage >= 1);
        assert!(req.max_uniform_buffer_binding_size >= 32);
        assert!(req.max_sampled_textures_per_shader_stage >= 1);
        assert!(req.max_samplers_per_shader_stage >= 1);
        assert!(req.max_color_attachments >= 1);
    }
}
