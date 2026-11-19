//! OpenGL ES 3.0 backend (ADR 0109; renderer spec section 5.4).
//!
//! The backend draws on a GL context it does not own. On Linux that is the
//! context of a `GtkGLArea`: GTK makes it current before emitting `render`
//! and binds the area's framebuffer, which is not framebuffer 0 (GTK
//! documentation for `GtkGLArea`). The shell therefore passes the bound
//! framebuffer and the viewport with every frame ([`GlTarget`]).
//!
//! Requirements on the context: OpenGL ES 3.0 or later, or desktop GL 3.3
//! core (GTK may hand out either; the GLSL is generated for ES 3.00 and for
//! GLSL 330 at build time, [`shaders`]). Every GL call goes through [`gl`],
//! the only module allowed to use `unsafe`.
//!
//! Per frame the backend applies the atlas changes, streams every instance
//! of the frame into one buffer (orphaned by `glBufferData`), sets all the
//! state it relies on, clears, and issues per pass one instanced draw for
//! `below`, one per atlas page used by `glyphs` (ascending page order) and
//! one for `above`. It redraws the whole target every frame (spec 5.4).
//! Pixel results follow `crabitty_render::SoftBackend`'s documented
//! semantics up to the GPU's arithmetic (spec 13.2 tolerance).

use std::collections::BTreeMap;

use crabitty_render::{
    AtlasFormat, Backend, BackendCaps, BackendError, Frame, FrameStats, GlyphInstance,
    ImageInstance, RectInstance,
};

pub mod gl;
pub mod shaders;

#[cfg(test)]
mod tests;

use gl::{Attribute, Gl, Program, TexFormat};

/// Largest atlas page edge the renderer asks for (spec 5.2).
const ATLAS_LIMIT: u32 = 4096;

/// Bytes per instance (rectangles and glyphs; asserted by the render crate).
const STRIDE: i32 = 32;

/// Bytes per image instance (asserted by the render crate).
const IMAGE_STRIDE: i32 = 48;

/// `GL_CONTEXT_LOST` (GLES 3.2, `KHR_robustness`).
const CONTEXT_LOST: u32 = 0x0507;

const RECT_ATTRIBUTES: [Attribute; 4] = [
    Attribute {
        location: 0,
        size: 4,
        ty: glow::FLOAT,
        float: Some(false),
        offset: 0,
    },
    Attribute {
        location: 1,
        size: 4,
        ty: glow::UNSIGNED_BYTE,
        float: Some(true),
        offset: 16,
    },
    Attribute {
        location: 2,
        size: 1,
        ty: glow::UNSIGNED_INT,
        float: None,
        offset: 20,
    },
    Attribute {
        location: 3,
        size: 2,
        ty: glow::FLOAT,
        float: Some(false),
        offset: 24,
    },
];

const GLYPH_ATTRIBUTES: [Attribute; 4] = [
    Attribute {
        location: 0,
        size: 4,
        ty: glow::FLOAT,
        float: Some(false),
        offset: 0,
    },
    Attribute {
        location: 1,
        size: 4,
        ty: glow::UNSIGNED_SHORT,
        float: None,
        offset: 16,
    },
    Attribute {
        location: 2,
        size: 4,
        ty: glow::UNSIGNED_BYTE,
        float: Some(true),
        offset: 24,
    },
    Attribute {
        location: 3,
        size: 2,
        ty: glow::UNSIGNED_SHORT,
        float: None,
        offset: 28,
    },
];

const IMAGE_ATTRIBUTES: [Attribute; 3] = [
    Attribute {
        location: 0,
        size: 4,
        ty: glow::FLOAT,
        float: Some(false),
        offset: 0,
    },
    Attribute {
        location: 1,
        size: 4,
        ty: glow::FLOAT,
        float: Some(false),
        offset: 16,
    },
    Attribute {
        location: 2,
        size: 1,
        ty: glow::FLOAT,
        float: Some(false),
        offset: 36,
    },
];

/// Where to draw this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlTarget {
    /// The framebuffer bound by the context owner; `None` means the
    /// default framebuffer (offscreen tests bind their own).
    pub framebuffer: Option<glow::NativeFramebuffer>,
    /// Viewport `x, y, width, height` in pixels (GL's bottom-left origin).
    /// Instances are drawn one frame pixel to one viewport pixel, so the
    /// width and height should equal `Frame::size`.
    pub viewport: [i32; 4],
}

#[derive(Debug)]
struct Page {
    tex: gl::Texture,
    format: AtlasFormat,
    width: u32,
    height: u32,
}

/// GPU objects; dropped together by [`Backend::reset`].
#[derive(Debug)]
struct Resources {
    rect: Program,
    glyph: Program,
    rect_vao: gl::VertexArray,
    glyph_vao: gl::VertexArray,
    instances: gl::Buffer,
    globals: gl::Buffer,
    pages: Vec<Page>,
    image: Program,
    image_vao: gl::VertexArray,
    /// Inline-image textures by id, with their size.
    images: BTreeMap<u32, (gl::Texture, u32, u32)>,
}

/// One draw of the frame.
#[derive(Clone, Copy, Debug)]
enum Draw {
    Rects {
        base: usize,
        count: i32,
    },
    Glyphs {
        base: usize,
        count: i32,
        page: u16,
    },
    Images {
        base: usize,
        count: i32,
        texture: u32,
    },
}

/// The GL backend.
pub struct GlBackend {
    gl: glow::Context,
    desktop: bool,
    max_texture_size: u32,
    res: Option<Resources>,
    /// Per-frame instance bytes, reused.
    scratch: Vec<u8>,
    draws: Vec<Draw>,
    sorted: Vec<GlyphInstance>,
}

impl std::fmt::Debug for GlBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlBackend")
            .field("desktop", &self.desktop)
            .field("max_texture_size", &self.max_texture_size)
            .field("res", &self.res)
            .finish_non_exhaustive()
    }
}

impl GlBackend {
    /// Wraps a context. The context must be current on the calling thread
    /// now and whenever any other method is called. Compiles the shaders and
    /// creates the buffers; fails if the context is older than GLES 3.0 /
    /// GL 3.3.
    pub fn new(gl: glow::Context) -> Result<Self, BackendError> {
        let v = Gl::new(&gl).version().clone();
        let (desktop, ok) = if v.is_embedded {
            (false, (v.major, v.minor) >= (3, 0))
        } else {
            (true, (v.major, v.minor) >= (3, 3))
        };
        if !ok {
            return Err(BackendError::Device(format!(
                "OpenGL {}{}.{} is too old (need GLES 3.0 or GL 3.3 core)",
                if desktop { "" } else { "ES " },
                v.major,
                v.minor
            )));
        }
        let max = Gl::new(&gl).get_i32(glow::MAX_TEXTURE_SIZE).max(0) as u32;
        let mut backend = Self {
            gl,
            desktop,
            max_texture_size: max,
            res: None,
            scratch: Vec::new(),
            draws: Vec::new(),
            sorted: Vec::new(),
        };
        backend.ensure_resources()?;
        Ok(backend)
    }

    /// The wrapped context.
    pub fn context(&self) -> &glow::Context {
        &self.gl
    }

    /// `GL_RENDERER` and `GL_VERSION`, for logs and test reports.
    pub fn renderer(&self) -> String {
        let g = Gl::new(&self.gl);
        format!(
            "{} ({})",
            g.get_string(glow::RENDERER),
            g.get_string(glow::VERSION)
        )
    }

    /// The target as the context owner set it up: the currently bound draw
    /// framebuffer and viewport. GtkGLArea binds its framebuffer before
    /// emitting `render` (GTK docs), so the shell can call this at the start
    /// of its render handler instead of querying GL itself. Whether GTK also
    /// sets the viewport to the area's size is not verified here; the shell
    /// should compare it with the size it expects (work package L).
    pub fn current_target(&self) -> GlTarget {
        let (framebuffer, viewport) = Gl::new(&self.gl).draw_binding();
        GlTarget {
            framebuffer,
            viewport,
        }
    }

    /// Waits until the GPU has finished every command issued so far
    /// (`glFinish`; tests and measurements).
    pub fn finish(&self) {
        Gl::new(&self.gl).finish();
    }

    fn ensure_resources(&mut self) -> Result<(), BackendError> {
        if self.res.is_some() {
            return Ok(());
        }
        let g = Gl::new(&self.gl);
        let (rs, gs, is) = if self.desktop {
            (
                &shaders::RECT_GL330,
                &shaders::GLYPH_GL330,
                &shaders::IMAGE_GL330,
            )
        } else {
            (
                &shaders::RECT_ES300,
                &shaders::GLYPH_ES300,
                &shaders::IMAGE_ES300,
            )
        };
        let rect = g.create_program(rs).map_err(BackendError::Device)?;
        let glyph = match g.create_program(gs) {
            Ok(p) => p,
            Err(e) => {
                g.delete_program(rect);
                return Err(BackendError::Device(e));
            }
        };
        let image = match g.create_program(is) {
            Ok(p) => p,
            Err(e) => {
                g.delete_program(rect);
                g.delete_program(glyph);
                return Err(BackendError::Device(e));
            }
        };
        let mut res = Resources {
            rect,
            glyph,
            rect_vao: g.create_vertex_array().map_err(BackendError::Device)?,
            glyph_vao: g.create_vertex_array().map_err(BackendError::Device)?,
            instances: g.create_buffer().map_err(BackendError::Device)?,
            globals: g.create_buffer().map_err(BackendError::Device)?,
            pages: Vec::new(),
            image,
            image_vao: g.create_vertex_array().map_err(BackendError::Device)?,
            images: BTreeMap::new(),
        };
        g.buffer_data(glow::UNIFORM_BUFFER, res.globals, &[0; 32]);
        res.pages.clear();
        self.res = Some(res);
        Ok(())
    }

    /// Checks the frame against the current pages and limits before any GL
    /// call, with the soft backend's rules (`crabitty_render::SoftBackend`).
    fn validate(&self, frame: &Frame<'_>) -> Result<(), BackendError> {
        let err = |m: String| Err(BackendError::Device(m));
        let limit = self.max_texture_size.min(ATLAS_LIMIT);
        let existing = if frame.reset_atlas {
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
        let mut pages = existing;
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
        let mut sizes: BTreeMap<u32, (u32, u32)> = self
            .res
            .as_ref()
            .map(|r| {
                r.images
                    .iter()
                    .map(|(id, (_, w, h))| (*id, (*w, *h)))
                    .collect()
            })
            .unwrap_or_default();
        crabitty_render::validate_images(frame, &mut sizes, limit)?;
        Ok(())
    }

    /// Frees, creates and uploads image textures (validated before).
    fn apply_images(&mut self, frame: &Frame<'_>) -> Result<u64, BackendError> {
        let g = Gl::new(&self.gl);
        let Some(res) = self.res.as_mut() else {
            return Err(BackendError::Device("no GL resources".into()));
        };
        for id in frame.image_frees {
            if let Some((t, _, _)) = res.images.remove(id) {
                g.delete_texture(t);
            }
        }
        let mut bytes = 0;
        for d in frame.image_textures {
            // The renderer uploads every texture it creates in the same
            // frame: create it with its texels in one call.
            let data = frame
                .image_uploads
                .iter()
                .rev()
                .find(|u| u.id == d.id)
                .map(|u| u.data);
            let zeros;
            let data = match data {
                Some(d) => d,
                None => {
                    zeros = vec![0u8; d.width as usize * d.height as usize * 4];
                    &zeros
                }
            };
            let tex = g
                .create_image_texture(d.width as i32, d.height as i32, data)
                .map_err(BackendError::Device)?;
            res.images.insert(d.id, (tex, d.width, d.height));
            bytes += data.len() as u64;
        }
        for u in frame.image_uploads {
            if frame.image_textures.iter().any(|d| d.id == u.id) {
                continue;
            }
            if let Some(&(tex, w, h)) = res.images.get(&u.id) {
                g.upload(tex, TexFormat::Rgba8, [0, 0, w as u16, h as u16], u.data)
                    .map_err(BackendError::Device)?;
                bytes += u.data.len() as u64;
            }
        }
        Ok(bytes)
    }

    fn apply_atlas(&mut self, frame: &Frame<'_>) -> Result<u64, BackendError> {
        let g = Gl::new(&self.gl);
        let Some(res) = self.res.as_mut() else {
            return Err(BackendError::Device("no GL resources".into()));
        };
        if frame.reset_atlas {
            for p in res.pages.drain(..) {
                g.delete_texture(p.tex);
            }
        }
        for d in frame.new_pages {
            let format = match d.format {
                AtlasFormat::Mask8 => TexFormat::R8,
                AtlasFormat::Rgba8Premul => TexFormat::Rgba8,
            };
            let tex = g
                .create_texture(format, i32::from(d.width), i32::from(d.height))
                .map_err(BackendError::Device)?;
            res.pages.push(Page {
                tex,
                format: d.format,
                width: u32::from(d.width),
                height: u32::from(d.height),
            });
        }
        let mut bytes = 0;
        for up in frame.uploads {
            let page = &res.pages[usize::from(up.page)];
            let format = match page.format {
                AtlasFormat::Mask8 => TexFormat::R8,
                AtlasFormat::Rgba8Premul => TexFormat::Rgba8,
            };
            g.upload(page.tex, format, up.rect, up.data)
                .map_err(BackendError::Device)?;
            bytes += up.data.len() as u64;
        }
        Ok(bytes)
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
                base: scratch.len(),
                count: rects.len() as i32,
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
                    base: scratch.len(),
                    count: (end - start) as i32,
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
                        base: self.scratch.len(),
                        count: (end - start) as i32,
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
}

impl Backend for GlBackend {
    type Target<'t> = GlTarget;

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            max_texture_size: self.max_texture_size,
            transparent: true,
        }
    }

    fn draw(&mut self, frame: &Frame<'_>, target: GlTarget) -> Result<FrameStats, BackendError> {
        self.ensure_resources()?;
        self.validate(frame)?;
        let g = Gl::new(&self.gl);
        // Errors left by the context owner are not ours.
        let _ = g.take_errors();
        let upload_bytes = self.apply_atlas(frame)? + self.apply_images(frame)?;
        self.build(frame);

        let Some(res) = self.res.as_ref() else {
            return Err(BackendError::Device("no GL resources".into()));
        };
        let g = Gl::new(&self.gl);
        let [vx, vy, vw, vh] = target.viewport;
        // Fragment positions are window-relative with y up: the target's
        // top-left corner is at (vx, vy + vh) and y runs downwards with
        // flip -1 (terminal.wgsl `target_pixel`).
        let globals: [f32; 8] = [
            vw as f32,
            vh as f32,
            vx as f32,
            (vy + vh) as f32,
            -1.0,
            0.0,
            0.0,
            0.0,
        ];
        g.buffer_data(
            glow::UNIFORM_BUFFER,
            res.globals,
            bytemuck::cast_slice(&globals),
        );
        g.bind_uniform_buffer(0, res.globals);
        g.begin_frame(target.framebuffer, target.viewport, self.desktop);
        g.clear(frame.clear);
        if !self.scratch.is_empty() {
            g.buffer_data(glow::ARRAY_BUFFER, res.instances, &self.scratch);
        }
        for d in &self.draws {
            match *d {
                Draw::Rects { base, count } => {
                    g.bind_instances(res.rect_vao, res.instances, base, STRIDE, &RECT_ATTRIBUTES);
                    g.draw_quads(res.rect, count);
                }
                Draw::Glyphs { base, count, page } => {
                    g.bind_atlas(res.pages[usize::from(page)].tex);
                    g.bind_instances(
                        res.glyph_vao,
                        res.instances,
                        base,
                        STRIDE,
                        &GLYPH_ATTRIBUTES,
                    );
                    g.draw_quads(res.glyph, count);
                }
                Draw::Images {
                    base,
                    count,
                    texture,
                } => {
                    let Some(&(tex, _, _)) = res.images.get(&texture) else {
                        continue;
                    };
                    g.bind_atlas(tex);
                    g.bind_instances(
                        res.image_vao,
                        res.instances,
                        base,
                        IMAGE_STRIDE,
                        &IMAGE_ATTRIBUTES,
                    );
                    g.draw_quads(res.image, count);
                }
            }
        }
        g.end_frame();
        let errors = g.take_errors();
        if errors.contains(&CONTEXT_LOST) {
            return Err(BackendError::Lost);
        }
        if let Some(e) = errors.first() {
            return Err(BackendError::Device(format!("GL error {e:#06x}")));
        }
        Ok(FrameStats {
            draw_calls: self.draws.len() as u32,
            upload_bytes,
        })
    }

    fn reset(&mut self) {
        let Some(res) = self.res.take() else {
            return;
        };
        // Deleting names on a lost context is harmless (GL ignores them);
        // after GtkGLArea `unrealize` the context is still current.
        let g = Gl::new(&self.gl);
        for p in res.pages {
            g.delete_texture(p.tex);
        }
        for (t, _, _) in res.images.into_values() {
            g.delete_texture(t);
        }
        g.delete_program(res.image);
        g.delete_vertex_array(res.image_vao);
        g.delete_program(res.rect);
        g.delete_program(res.glyph);
        g.delete_vertex_array(res.rect_vao);
        g.delete_vertex_array(res.glyph_vao);
        g.delete_buffer(res.instances);
        g.delete_buffer(res.globals);
        let _ = g.take_errors();
    }
}
