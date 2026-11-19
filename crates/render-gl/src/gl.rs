//! The only module of this crate allowed to use `unsafe`.
//!
//! Every `glow::HasContext` method is an `unsafe fn`: the caller must
//! guarantee that the context is current on this thread, that object names
//! belong to that context, and that pointers and lengths passed to uploads
//! describe valid memory. This module wraps each GL call the backend needs
//! in a safe function. The arguments that make each call sound:
//!
//! - **Current context.** [`Gl`] is only constructed by
//!   [`GlBackend`](crate::GlBackend), whose documented contract is that its
//!   context is current on the calling thread whenever any of its methods
//!   runs (GtkGLArea makes it current around `render`, `realize` and
//!   `unrealize`; the tests make it current before creating the backend).
//! - **Object names** passed to these functions were created by this
//!   module on the same context and are dropped from the backend's tables
//!   when deleted, so a name is never used after deletion or on another
//!   context ([`GlBackend::reset`](crabitty_render::Backend::reset) forgets
//!   all of them).
//! - **Memory.** Uploads pass Rust slices whose length is checked here
//!   against the size GL will read (`width * height * bytes per texel`
//!   with `UNPACK_ALIGNMENT` 1 and `UNPACK_ROW_LENGTH` 0, both set before
//!   every upload), and readbacks pass a slice of exactly the size GL
//!   writes. glow passes slices as pointer plus the length it was given.
//!
//! With these held, a mistake in the backend's logic can only produce a GL
//! error (reported by [`Gl::take_errors`]), not undefined behaviour.

#![allow(unsafe_code)]

use glow::HasContext as _;

use crate::shaders::ShaderSource;

/// GL objects the backend owns.
pub type Program = glow::NativeProgram;
/// A buffer object.
pub type Buffer = glow::NativeBuffer;
/// A vertex array object.
pub type VertexArray = glow::NativeVertexArray;
/// A texture object.
pub type Texture = glow::NativeTexture;

/// Texel layout of a texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexFormat {
    /// `R8` / `RED`.
    R8,
    /// `RGBA8` / `RGBA`.
    Rgba8,
}

impl TexFormat {
    fn gl(self) -> (i32, u32, usize) {
        match self {
            Self::R8 => (glow::R8 as i32, glow::RED, 1),
            Self::Rgba8 => (glow::RGBA8 as i32, glow::RGBA, 4),
        }
    }
}

/// One vertex attribute of an instance: location, components, GL type,
/// normalised (float) or integer, byte offset in the instance.
#[derive(Clone, Copy, Debug)]
pub struct Attribute {
    /// Location.
    pub location: u32,
    /// Components.
    pub size: i32,
    /// `glow::FLOAT`, `glow::UNSIGNED_BYTE`, ...
    pub ty: u32,
    /// `Some(normalised)` for float attributes, `None` for integer ones.
    pub float: Option<bool>,
    /// Byte offset within the instance.
    pub offset: i32,
}

/// Safe access to a context that is current on this thread (module docs).
#[derive(Clone, Copy)]
pub struct Gl<'a> {
    ctx: &'a glow::Context,
}

impl<'a> Gl<'a> {
    /// Wraps a context. Callers guarantee the context is current on this
    /// thread for as long as the returned value is used (module docs).
    pub(crate) fn new(ctx: &'a glow::Context) -> Self {
        Self { ctx }
    }

    /// The context version as glow parsed it from `GL_VERSION`.
    pub fn version(&self) -> &glow::Version {
        self.ctx.version()
    }

    /// `glGetIntegerv` for a single integer.
    pub fn get_i32(&self, pname: u32) -> i32 {
        // SAFETY: context current (module docs); `pname` is a GL enum that
        // returns one integer, glow writes it into its own local.
        unsafe { self.ctx.get_parameter_i32(pname) }
    }

    /// The framebuffer bound for drawing (`None` for the default one) and
    /// the viewport, as the context owner left them.
    pub fn draw_binding(&self) -> (Option<glow::NativeFramebuffer>, [i32; 4]) {
        let mut vp = [0i32; 4];
        // SAFETY: context current; GL_VIEWPORT writes exactly four
        // integers into the four-element slice glow passes; the
        // framebuffer query returns one name (0 maps to `None`).
        unsafe {
            self.ctx.get_parameter_i32_slice(glow::VIEWPORT, &mut vp);
            (
                self.ctx
                    .get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING),
                vp,
            )
        }
    }

    /// `glGetString`.
    pub fn get_string(&self, pname: u32) -> String {
        // SAFETY: context current; glow copies the returned C string.
        unsafe { self.ctx.get_parameter_string(pname) }
    }

    /// Drains `glGetError`. Returns the error codes, at most 16.
    pub fn take_errors(&self) -> Vec<u32> {
        let mut errors = Vec::new();
        for _ in 0..16 {
            // SAFETY: context current; no arguments.
            let e = unsafe { self.ctx.get_error() };
            if e == glow::NO_ERROR {
                break;
            }
            errors.push(e);
        }
        errors
    }

    /// Compiles and links a program. Binds the listed attribute locations
    /// before linking, every uniform block to binding 0 and every sampler
    /// to texture unit 0.
    pub fn create_program(&self, src: &ShaderSource) -> Result<Program, String> {
        // SAFETY: context current; the shader and program names are
        // created here and deleted on every error path; sources are Rust
        // strings glow passes with their lengths.
        unsafe {
            let program = self.ctx.create_program()?;
            let mut shaders = Vec::new();
            for (kind, text) in [
                (glow::VERTEX_SHADER, src.vertex),
                (glow::FRAGMENT_SHADER, src.fragment),
            ] {
                let shader = match self.ctx.create_shader(kind) {
                    Ok(s) => s,
                    Err(e) => {
                        self.ctx.delete_program(program);
                        return Err(e);
                    }
                };
                self.ctx.shader_source(shader, text);
                self.ctx.compile_shader(shader);
                if !self.ctx.get_shader_compile_status(shader) {
                    let log = self.ctx.get_shader_info_log(shader);
                    self.ctx.delete_shader(shader);
                    for s in shaders {
                        self.ctx.delete_shader(s);
                    }
                    self.ctx.delete_program(program);
                    return Err(format!("shader compile failed: {log}"));
                }
                self.ctx.attach_shader(program, shader);
                shaders.push(shader);
            }
            for (name, loc) in src.attributes {
                self.ctx.bind_attrib_location(program, *loc, name);
            }
            self.ctx.link_program(program);
            let linked = self.ctx.get_program_link_status(program);
            for s in shaders {
                self.ctx.detach_shader(program, s);
                self.ctx.delete_shader(s);
            }
            if !linked {
                let log = self.ctx.get_program_info_log(program);
                self.ctx.delete_program(program);
                return Err(format!("program link failed: {log}"));
            }
            for name in src.uniform_blocks {
                if let Some(index) = self.ctx.get_uniform_block_index(program, name) {
                    self.ctx.uniform_block_binding(program, index, 0);
                }
            }
            self.ctx.use_program(Some(program));
            for name in src.samplers {
                if let Some(loc) = self.ctx.get_uniform_location(program, name) {
                    self.ctx.uniform_1_i32(Some(&loc), 0);
                }
            }
            self.ctx.use_program(None);
            Ok(program)
        }
    }

    /// Deletes a program.
    pub fn delete_program(&self, p: Program) {
        // SAFETY: context current; `p` was created by `create_program` on
        // this context and the caller forgets it.
        unsafe { self.ctx.delete_program(p) }
    }

    /// Creates a buffer object.
    pub fn create_buffer(&self) -> Result<Buffer, String> {
        // SAFETY: context current; no pointers.
        unsafe { self.ctx.create_buffer() }
    }

    /// Deletes a buffer object.
    pub fn delete_buffer(&self, b: Buffer) {
        // SAFETY: context current; `b` was created on this context and the
        // caller forgets it.
        unsafe { self.ctx.delete_buffer(b) }
    }

    /// Replaces the whole contents of `buffer` bound to `target` with
    /// `data` (`glBufferData`, `STREAM_DRAW`), which orphans the previous
    /// storage so the driver never waits for draws still reading it.
    pub fn buffer_data(&self, target: u32, buffer: Buffer, data: &[u8]) {
        // SAFETY: context current; `buffer` is ours; glow passes the slice
        // pointer with its exact length.
        unsafe {
            self.ctx.bind_buffer(target, Some(buffer));
            self.ctx
                .buffer_data_u8_slice(target, data, glow::STREAM_DRAW);
        }
    }

    /// Binds `buffer` to uniform buffer binding `index`.
    pub fn bind_uniform_buffer(&self, index: u32, buffer: Buffer) {
        // SAFETY: context current; `buffer` is ours.
        unsafe {
            self.ctx
                .bind_buffer_base(glow::UNIFORM_BUFFER, index, Some(buffer))
        }
    }

    /// Creates a vertex array object.
    pub fn create_vertex_array(&self) -> Result<VertexArray, String> {
        // SAFETY: context current; no pointers.
        unsafe { self.ctx.create_vertex_array() }
    }

    /// Deletes a vertex array object.
    pub fn delete_vertex_array(&self, v: VertexArray) {
        // SAFETY: context current; `v` is ours and forgotten by the caller.
        unsafe { self.ctx.delete_vertex_array(v) }
    }

    /// Binds `vao` and points its per-instance attributes at `buffer`,
    /// starting `base` bytes in, with `stride` bytes per instance.
    pub fn bind_instances(
        &self,
        vao: VertexArray,
        buffer: Buffer,
        base: usize,
        stride: i32,
        attributes: &[Attribute],
    ) {
        // SAFETY: context current; `vao` and `buffer` are ours. With a
        // buffer bound to ARRAY_BUFFER the "pointer" arguments are byte
        // offsets into that buffer, not client memory; the draw that
        // follows reads only `count` instances that lie inside the data
        // uploaded by `buffer_data` (the backend computes `base` and
        // `count` from that same data).
        unsafe {
            self.ctx.bind_vertex_array(Some(vao));
            self.ctx.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
            for a in attributes {
                let offset = base as i32 + a.offset;
                self.ctx.enable_vertex_attrib_array(a.location);
                match a.float {
                    Some(normalized) => self.ctx.vertex_attrib_pointer_f32(
                        a.location, a.size, a.ty, normalized, stride, offset,
                    ),
                    None => self
                        .ctx
                        .vertex_attrib_pointer_i32(a.location, a.size, a.ty, stride, offset),
                }
                self.ctx.vertex_attrib_divisor(a.location, 1);
            }
        }
    }

    /// Draws `instances` quads (4-vertex triangle strips) with `program`.
    pub fn draw_quads(&self, program: Program, instances: i32) {
        // SAFETY: context current; `program` is ours; the bound vertex
        // array's attributes point inside the instance buffer for
        // `instances` instances (see `bind_instances`). No client arrays.
        unsafe {
            self.ctx.use_program(Some(program));
            self.ctx
                .draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, instances);
        }
    }

    /// Creates a `width` by `height` texture of `format`, zero-filled
    /// (nearest filtering, one level, clamped).
    pub fn create_texture(
        &self,
        format: TexFormat,
        width: i32,
        height: i32,
    ) -> Result<Texture, String> {
        let (internal, fmt, bpt) = format.gl();
        let zeros = vec![0u8; width.max(0) as usize * height.max(0) as usize * bpt];
        // SAFETY: context current. `zeros` holds exactly width * height *
        // bpt bytes, which is what glTexImage2D reads with UNPACK_ALIGNMENT
        // 1 and no row length or skips (set right before).
        unsafe {
            let tex = self.ctx.create_texture()?;
            self.ctx.bind_texture(glow::TEXTURE_2D, Some(tex));
            for (p, v) in [
                (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
                (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                self.ctx.tex_parameter_i32(glow::TEXTURE_2D, p, v as i32);
            }
            self.ctx
                .tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAX_LEVEL, 0);
            self.unpack_tight();
            self.ctx.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                internal,
                width,
                height,
                0,
                fmt,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&zeros)),
            );
            Ok(tex)
        }
    }

    /// Creates a `width` by `height` RGBA8 texture holding `data` (an
    /// inline image; nearest filtering, one level, clamped). Fails without
    /// calling GL if `data` is not exactly `width * height * 4` bytes.
    pub fn create_image_texture(
        &self,
        width: i32,
        height: i32,
        data: &[u8],
    ) -> Result<Texture, String> {
        let (internal, fmt, bpt) = TexFormat::Rgba8.gl();
        if width <= 0 || height <= 0 || data.len() != width as usize * height as usize * bpt {
            return Err(format!(
                "image texture of {} bytes for {width}x{height} texels",
                data.len()
            ));
        }
        // SAFETY: context current. `data` holds exactly width * height *
        // bpt bytes (checked above), which is what glTexImage2D reads with
        // UNPACK_ALIGNMENT 1 and no row length or skips (set right before).
        unsafe {
            let tex = self.ctx.create_texture()?;
            self.ctx.bind_texture(glow::TEXTURE_2D, Some(tex));
            for (p, v) in [
                (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
                (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                self.ctx.tex_parameter_i32(glow::TEXTURE_2D, p, v as i32);
            }
            self.ctx
                .tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAX_LEVEL, 0);
            self.unpack_tight();
            self.ctx.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                internal,
                width,
                height,
                0,
                fmt,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(data)),
            );
            Ok(tex)
        }
    }

    /// Writes `data` into the `rect` (`x, y, w, h` in texels) of `tex`.
    /// Fails without calling GL if `data` is not exactly `w * h` texels.
    pub fn upload(
        &self,
        tex: Texture,
        format: TexFormat,
        rect: [u16; 4],
        data: &[u8],
    ) -> Result<(), String> {
        let (_, fmt, bpt) = format.gl();
        let [x, y, w, h] = rect.map(i32::from);
        if data.len() != w as usize * h as usize * bpt {
            return Err(format!("upload of {} bytes for {w}x{h} texels", data.len()));
        }
        if w == 0 || h == 0 {
            return Ok(());
        }
        // SAFETY: context current; `tex` is ours. `data` is exactly w * h *
        // bpt bytes (checked above), which is what glTexSubImage2D reads
        // with the tight unpack state set right before.
        unsafe {
            self.ctx.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.unpack_tight();
            self.ctx.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                x,
                y,
                w,
                h,
                fmt,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(data)),
            );
        }
        Ok(())
    }

    /// Binds `tex` to texture unit 0.
    pub fn bind_atlas(&self, tex: Texture) {
        // SAFETY: context current; `tex` is ours.
        unsafe {
            self.ctx.active_texture(glow::TEXTURE0);
            self.ctx.bind_texture(glow::TEXTURE_2D, Some(tex));
        }
    }

    /// Deletes a texture.
    pub fn delete_texture(&self, t: Texture) {
        // SAFETY: context current; `t` is ours and forgotten by the caller.
        unsafe { self.ctx.delete_texture(t) }
    }

    /// # Safety
    /// Context current (caller of every public method upholds it).
    unsafe fn unpack_tight(&self) {
        // SAFETY: context current; plain state setters. No pixel unpack
        // buffer may be bound, or the upload pointers would be offsets.
        unsafe {
            self.ctx.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            self.ctx.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            self.ctx.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            self.ctx.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
            self.ctx.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
        }
    }

    /// Sets every piece of state the draw depends on: target framebuffer,
    /// viewport and scissor, blending `ONE, ONE_MINUS_SRC_ALPHA`, no depth,
    /// stencil, culling or sRGB conversion.
    pub fn begin_frame(&self, fb: Option<glow::NativeFramebuffer>, vp: [i32; 4], desktop: bool) {
        // SAFETY: context current; `fb` is either the framebuffer the
        // context owner bound for this frame or one the tests created on
        // this context; the rest are state setters without pointers.
        unsafe {
            self.ctx.bind_framebuffer(glow::FRAMEBUFFER, fb);
            self.ctx.viewport(vp[0], vp[1], vp[2], vp[3]);
            self.ctx.scissor(vp[0], vp[1], vp[2], vp[3]);
            self.ctx.enable(glow::SCISSOR_TEST);
            self.ctx.disable(glow::DEPTH_TEST);
            self.ctx.disable(glow::STENCIL_TEST);
            self.ctx.disable(glow::CULL_FACE);
            self.ctx.disable(glow::DITHER);
            if desktop {
                // Desktop GL only; GLES 3.0 has no such capability.
                self.ctx.disable(glow::FRAMEBUFFER_SRGB);
            }
            self.ctx.color_mask(true, true, true, true);
            self.ctx.enable(glow::BLEND);
            self.ctx.blend_equation(glow::FUNC_ADD);
            self.ctx.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        }
    }

    /// Clears the scissored target to `rgba` (premultiplied, 0..=255).
    pub fn clear(&self, rgba: [u8; 4]) {
        let [r, g, b, a] = rgba.map(|c| f32::from(c) / 255.0);
        // SAFETY: context current; state setters and a clear.
        unsafe {
            self.ctx.clear_color(r, g, b, a);
            self.ctx.clear(glow::COLOR_BUFFER_BIT);
        }
    }

    /// Unbinds what the frame bound, so the context owner finds no stray
    /// program, vertex array or texture.
    pub fn end_frame(&self) {
        // SAFETY: context current; unbinding only.
        unsafe {
            self.ctx.use_program(None);
            self.ctx.bind_vertex_array(None);
            self.ctx.bind_buffer(glow::ARRAY_BUFFER, None);
            self.ctx.bind_texture(glow::TEXTURE_2D, None);
            self.ctx.disable(glow::SCISSOR_TEST);
        }
    }

    /// `glFinish`.
    pub fn finish(&self) {
        // SAFETY: context current; no arguments.
        unsafe { self.ctx.finish() }
    }

    /// Reads `w` by `h` RGBA8 pixels at `x, y` from the bound read
    /// framebuffer, rows bottom to top (GL order).
    pub fn read_pixels(
        &self,
        fb: Option<glow::NativeFramebuffer>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Vec<u8> {
        let mut out = vec![0u8; w.max(0) as usize * h.max(0) as usize * 4];
        // SAFETY: context current; `out` holds exactly w * h * 4 bytes,
        // what glReadPixels writes for RGBA / UNSIGNED_BYTE with
        // PACK_ALIGNMENT 1 and no pixel pack buffer (both set here).
        unsafe {
            self.ctx.bind_framebuffer(glow::READ_FRAMEBUFFER, fb);
            self.ctx.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            self.ctx.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            self.ctx.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
            self.ctx.read_pixels(
                x,
                y,
                w,
                h,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut out)),
            );
        }
        out
    }
}

/// An offscreen GL context for tests: surfaceless EGL (Mesa's
/// `EGL_MESA_platform_surfaceless`), an RGBA8 framebuffer object to draw
/// into, and readback. Never opens a window.
#[cfg(test)]
pub(crate) mod offscreen {
    use super::*;
    use khronos_egl as egl;

    /// `EGL_PLATFORM_SURFACELESS_MESA`.
    const PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;

    /// `EGL_PLATFORM_DEVICE_EXT`.
    const PLATFORM_DEVICE: egl::Enum = 0x313F;
    /// `EGL_DRM_DEVICE_FILE_EXT`.
    const DRM_DEVICE_FILE: egl::Int = 0x3233;

    /// Which API to ask EGL for.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Api {
        /// OpenGL ES 3.0.
        Gles3,
        /// Desktop OpenGL 3.3 core.
        Gl33Core,
    }

    /// Where the context comes from.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Source {
        /// `EGL_MESA_platform_surfaceless` on the default device (what the
        /// GL vendor library picks; Mesa's llvmpipe on CI runners).
        Surfaceless,
        /// One device of `EGL_EXT_device_enumeration`: handle and DRM node.
        Device(usize, String),
    }

    type QueryDevices = unsafe extern "system" fn(i32, *mut *mut std::ffi::c_void, *mut i32) -> u32;
    type QueryDeviceString =
        unsafe extern "system" fn(*mut std::ffi::c_void, i32) -> *const std::ffi::c_char;

    fn load() -> Result<egl::DynamicInstance<egl::EGL1_5>, String> {
        // SAFETY: loads the system's libEGL (libEGL.so.1) and resolves the
        // EGL 1.5 entry points by name; this runs the library's
        // initialisers, which is what any EGL client does. The library
        // stays loaded for the life of the instance, which outlives every
        // call made through it.
        unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
            .map_err(|e| format!("libEGL with EGL 1.5 not available: {e}"))
    }

    /// The surfaceless default plus every EGL device (all vendors GLVND
    /// knows: Mesa hardware drivers, Mesa's software device, NVIDIA).
    pub fn sources() -> Vec<Source> {
        let mut out = vec![Source::Surfaceless];
        let Ok(egl) = load() else {
            return out;
        };
        let (Some(query), Some(query_string)) = (
            egl.get_proc_address("eglQueryDevicesEXT"),
            egl.get_proc_address("eglQueryDeviceStringEXT"),
        ) else {
            return out;
        };
        // SAFETY: EGL_EXT_device_enumeration and EGL_EXT_device_query
        // define these entry points with exactly these signatures
        // (EGLint, EGLDeviceEXT*, EGLint* -> EGLBoolean; EGLDeviceEXT,
        // EGLint -> const char*). `get_proc_address` returned them for
        // those names, so the casts restore their real types.
        let (query, query_string): (QueryDevices, QueryDeviceString) = unsafe {
            (
                std::mem::transmute::<extern "system" fn(), QueryDevices>(query),
                std::mem::transmute::<extern "system" fn(), QueryDeviceString>(query_string),
            )
        };
        let mut devices = [std::ptr::null_mut(); 16];
        let mut n = 0i32;
        // SAFETY: `devices` has room for the 16 handles EGL may write; `n`
        // receives how many it wrote.
        let ok = unsafe { query(16, devices.as_mut_ptr(), &mut n) };
        if ok == 0 {
            return out;
        }
        for &dev in devices.iter().take(n.clamp(0, 16) as usize) {
            // SAFETY: `dev` is a handle EGL just returned; the result is a
            // NUL-terminated string owned by EGL, or null (Mesa's software
            // device has no DRM node), copied before the next call.
            let name = unsafe {
                let p = query_string(dev, DRM_DEVICE_FILE);
                if p.is_null() {
                    "software".to_owned()
                } else {
                    std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            out.push(Source::Device(dev as usize, name));
        }
        out
    }

    /// A current context. Not `Send`: it stays on the thread that made it
    /// current.
    pub struct Offscreen {
        egl: egl::DynamicInstance<egl::EGL1_5>,
        display: egl::Display,
        context: egl::Context,
        _not_send: std::marker::PhantomData<*const ()>,
    }

    impl Offscreen {
        /// Creates and makes current a context without a surface, or
        /// explains why it cannot.
        pub fn new(api: Api, source: &Source) -> Result<(Self, glow::Context), String> {
            let egl = load()?;
            let display = match source {
                // SAFETY: the surfaceless platform takes no native display
                // (EGL_DEFAULT_DISPLAY) and an empty attribute list.
                Source::Surfaceless => unsafe {
                    egl.get_platform_display(
                        PLATFORM_SURFACELESS_MESA,
                        egl::DEFAULT_DISPLAY,
                        &[egl::ATTRIB_NONE],
                    )
                },
                // SAFETY: the device platform takes an EGLDeviceEXT handle
                // from eglQueryDevicesEXT (`sources`) as its native display.
                Source::Device(dev, _) => unsafe {
                    egl.get_platform_display(
                        PLATFORM_DEVICE,
                        *dev as egl::NativeDisplayType,
                        &[egl::ATTRIB_NONE],
                    )
                },
            }
            .map_err(|e| format!("no EGL display for {source:?}: {e}"))?;
            egl.initialize(display)
                .map_err(|e| format!("eglInitialize: {e}"))?;
            let (bind, renderable, ctx_attrs) = match api {
                Api::Gles3 => (
                    egl::OPENGL_ES_API,
                    egl::OPENGL_ES3_BIT,
                    vec![
                        egl::CONTEXT_MAJOR_VERSION,
                        3,
                        egl::CONTEXT_MINOR_VERSION,
                        0,
                        egl::NONE,
                    ],
                ),
                Api::Gl33Core => (
                    egl::OPENGL_API,
                    egl::OPENGL_BIT,
                    vec![
                        egl::CONTEXT_MAJOR_VERSION,
                        3,
                        egl::CONTEXT_MINOR_VERSION,
                        3,
                        egl::CONTEXT_OPENGL_PROFILE_MASK,
                        egl::CONTEXT_OPENGL_CORE_PROFILE_BIT,
                        egl::NONE,
                    ],
                ),
            };
            egl.bind_api(bind).map_err(|e| format!("eglBindAPI: {e}"))?;
            let config = egl
                .choose_first_config(
                    display,
                    &[
                        egl::SURFACE_TYPE,
                        0,
                        egl::RENDERABLE_TYPE,
                        renderable,
                        egl::RED_SIZE,
                        8,
                        egl::GREEN_SIZE,
                        8,
                        egl::BLUE_SIZE,
                        8,
                        egl::ALPHA_SIZE,
                        8,
                        egl::NONE,
                    ],
                )
                .map_err(|e| format!("eglChooseConfig: {e}"))?
                .ok_or("no EGL config for the requested API")?;
            let context = egl
                .create_context(display, config, None, &ctx_attrs)
                .map_err(|e| format!("eglCreateContext({api:?}): {e}"))?;
            egl.make_current(display, None, None, Some(context))
                .map_err(|e| format!("eglMakeCurrent without a surface: {e}"))?;
            // SAFETY: the context is current on this thread (just made so)
            // and stays current until `Offscreen` drops, after the backend
            // owning the glow context (tests drop the backend first). The
            // loader returns EGL's function pointers for this context's
            // client API, or null for unknown names, as glow expects.
            let gl = unsafe {
                glow::Context::from_loader_function(|name| {
                    egl.get_proc_address(name)
                        .map_or(std::ptr::null(), |f| f as *const std::ffi::c_void)
                })
            };
            Ok((
                Self {
                    egl,
                    display,
                    context,
                    _not_send: std::marker::PhantomData,
                },
                gl,
            ))
        }
    }

    impl Drop for Offscreen {
        fn drop(&mut self) {
            // The display is shared process-wide by EGL; it is not
            // terminated, so other tests' contexts stay valid.
            let _ = self.egl.make_current(self.display, None, None, None);
            let _ = self.egl.destroy_context(self.display, self.context);
        }
    }

    /// A framebuffer object with an RGBA8 colour texture.
    pub struct Fbo {
        /// The framebuffer.
        pub fb: glow::NativeFramebuffer,
        tex: Texture,
    }

    impl Fbo {
        /// Creates a `w` by `h` framebuffer on the current context.
        pub fn new(gl: &glow::Context, w: i32, h: i32) -> Result<Self, String> {
            let g = Gl::new(gl);
            let tex = g.create_texture(TexFormat::Rgba8, w, h)?;
            // SAFETY: the test's context is current (Offscreen::new); the
            // framebuffer and texture were created on it just now.
            unsafe {
                let fb = gl.create_framebuffer()?;
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fb));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(tex),
                    0,
                );
                let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                if status != glow::FRAMEBUFFER_COMPLETE {
                    return Err(format!("framebuffer incomplete: {status:#x}"));
                }
                Ok(Self { fb, tex })
            }
        }

        /// Reads the framebuffer back as an image, rows top to bottom.
        pub fn read(&self, gl: &glow::Context, w: u32, h: u32) -> crabitty_render::Image {
            let rows = Gl::new(gl).read_pixels(Some(self.fb), 0, 0, w as i32, h as i32);
            let stride = w as usize * 4;
            let mut img = crabitty_render::Image::new(w, h);
            for (y, row) in rows.chunks_exact(stride.max(1)).enumerate() {
                let dst = (h as usize - 1 - y) * stride;
                img.pixels[dst..dst + stride].copy_from_slice(row);
            }
            img
        }

        /// Deletes the framebuffer and its texture.
        pub fn delete(self, gl: &glow::Context) {
            // SAFETY: test context current; both objects are ours.
            unsafe { gl.delete_framebuffer(self.fb) };
            Gl::new(gl).delete_texture(self.tex);
        }
    }
}
