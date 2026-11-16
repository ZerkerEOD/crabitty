// The terminal shaders: one source for every GPU backend (renderer spec
// sections 5.3 to 5.6, ADR 0102, ADR 0125).
//
// - render-wgpu compiles this file directly.
// - render-gl translates it with naga at build time to GLSL ES 3.00 and
//   GLSL 330 (crates/render-gl/build.rs).
// - render::SoftBackend (crates/render/src/soft.rs) implements the same
//   arithmetic on the CPU and is the golden-image oracle. Any change here
//   must be made there too, in the same commit; the GL and wgpu image tests
//   compare both.
//
// Coordinates are physical pixels with a top-left origin. Each instance is a
// quad grown by one pixel on every side; the fragment shader decides
// coverage exactly at the pixel centre, so the rasteriser's edge rules never
// matter. Colours are premultiplied sRGB; blending is ONE,
// ONE_MINUS_SRC_ALPHA with no linear-light conversion (spec section 7.4).

struct Globals {
    // x, y: target size in pixels. z, w: framebuffer coordinate of the
    // target's top-left corner as the fragment position reports it.
    target_size: vec4<f32>,
    // x: +1 when the fragment position's y grows downwards (wgpu), -1 when
    // it grows upwards (OpenGL's window coordinates). yzw unused.
    flip: vec4<f32>,
}

@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var atlas: texture_2d<f32>;

// Pixel position in target coordinates, top-left origin, of a fragment.
fn target_pixel(frag: vec4<f32>) -> vec2<f32> {
    let x = frag.x - globals.target_size.z;
    let y = (frag.y - globals.target_size.w) * globals.flip.x;
    return vec2<f32>(x, y);
}

// Clip-space position of a corner of the instance rectangle grown by one
// pixel. Vertices 0..3 form a triangle strip.
fn corner_position(vi: u32, rect: vec4<f32>) -> vec4<f32> {
    let corner = vec2<f32>(f32(vi & 1u), f32(vi >> 1u));
    let p = rect.xy - vec2<f32>(1.0, 1.0) + corner * (rect.zw + vec2<f32>(2.0, 2.0));
    let size = globals.target_size.xy;
    return vec4<f32>(p.x / size.x * 2.0 - 1.0, 1.0 - p.y / size.y * 2.0, 0.0, 1.0);
}

fn inside(p: vec2<f32>, size: vec2<f32>) -> bool {
    return p.x >= 0.0 && p.y >= 0.0 && p.x < size.x && p.y < size.y;
}

// ---------------------------------------------------------------- rects

struct RectIn {
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
    @location(2) kind: u32,
    @location(3) param: vec2<f32>,
}

struct RectVary {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat, either) rect: vec4<f32>,
    @location(1) @interpolate(flat, either) color: vec4<f32>,
    @location(2) @interpolate(flat, either) param: vec2<f32>,
    @location(3) @interpolate(flat, either) kind: u32,
}

@vertex
fn vs_rect(@builtin(vertex_index) vi: u32, inst: RectIn) -> RectVary {
    var out: RectVary;
    out.position = corner_position(vi, inst.rect);
    out.rect = inst.rect;
    out.color = inst.color;
    out.param = inst.param;
    out.kind = inst.kind;
    return out;
}

// Coverage of a rectangle kind at local position p (renderer spec 5.6; the
// formulas are documented in crates/render/src/soft.rs).
fn rect_coverage(kind: u32, p: vec2<f32>, size: vec2<f32>, param: vec2<f32>) -> f32 {
    switch kind {
        case 0u: {
            return 1.0;
        }
        case 1u: {
            let t = max(param.x, 1.0);
            if p.x < t || p.y < t || p.x >= size.x - t || p.y >= size.y - t {
                return 1.0;
            }
            return 0.0;
        }
        case 2u: {
            let t = max(param.x, 1.0);
            let period = max(param.y, 2.0);
            let amp = max((size.y - t) * 0.5, 0.0);
            let q = p.x / period;
            let u = q - floor(q);
            var s: f32;
            var ds: f32;
            if u < 0.5 {
                let v = u * 2.0;
                s = 4.0 * v * (1.0 - v);
                ds = 8.0 * (1.0 - 2.0 * v) / period;
            } else {
                let v = u * 2.0 - 1.0;
                s = -(4.0 * v * (1.0 - v));
                ds = -(8.0 * (1.0 - 2.0 * v) / period);
            }
            let yc = size.y * 0.5 - amp * s;
            let k = -(amp * ds);
            let d = abs(p.y - yc) / sqrt(1.0 + k * k);
            return clamp(t * 0.5 + 0.5 - d, 0.0, 1.0);
        }
        case 3u: {
            let d = max(param.x, 1.0);
            let period = d * 2.0;
            let m = p.x - floor(p.x / period) * period;
            return select(0.0, 1.0, m < d);
        }
        case 4u: {
            let len = max(param.y, 1.0);
            let period = len * 1.5;
            let m = p.x - floor(p.x / period) * period;
            return select(0.0, 1.0, m < len);
        }
        default: {
            return 0.0;
        }
    }
}

@fragment
fn fs_rect(v: RectVary) -> @location(0) vec4<f32> {
    let p = target_pixel(v.position) - v.rect.xy;
    if !inside(p, v.rect.zw) {
        discard;
    }
    let cov = rect_coverage(v.kind, p, v.rect.zw, v.param);
    if cov <= 0.0 {
        discard;
    }
    return v.color * cov;
}

// --------------------------------------------------------------- glyphs

struct GlyphIn {
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<u32>,
    @location(2) color: vec4<f32>,
    @location(3) page_format: vec2<u32>,
}

struct GlyphVary {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat, either) rect: vec4<f32>,
    @location(1) @interpolate(flat, either) uv: vec4<f32>,
    @location(2) @interpolate(flat, either) color: vec4<f32>,
    @location(3) @interpolate(flat, either) format: u32,
}

@vertex
fn vs_glyph(@builtin(vertex_index) vi: u32, inst: GlyphIn) -> GlyphVary {
    var out: GlyphVary;
    out.position = corner_position(vi, inst.rect);
    out.rect = inst.rect;
    out.uv = vec4<f32>(inst.uv);
    out.color = inst.color;
    out.format = inst.page_format.y;
    return out;
}

@fragment
fn fs_glyph(v: GlyphVary) -> @location(0) vec4<f32> {
    let p = target_pixel(v.position) - v.rect.xy;
    if !inside(p, v.rect.zw) || v.uv.z == 0.0 || v.uv.w == 0.0 {
        discard;
    }
    // Nearest texel; a larger destination stretches the source.
    let t = v.uv.xy + min(floor(p * v.uv.zw / v.rect.zw), v.uv.zw - vec2<f32>(1.0, 1.0));
    let texel = textureLoad(atlas, vec2<i32>(t), 0);
    if v.format == 1u {
        // Premultiplied colour bitmap; the instance alpha is an opacity.
        return texel * v.color.a;
    }
    // Coverage mask tinted with the (premultiplied) text colour.
    return v.color * texel.r;
}

// --------------------------------------------------------------- images

// Inline images (inline-images spec 8.3). The texture is bound like an
// atlas page (premultiplied RGBA8, read with textureLoad); sampling is
// bilinear between texel centres, computed here rather than by the
// hardware filter so every backend follows soft.rs exactly. The renderer
// keeps the source rectangle inside the texture, so the clamped loads
// never leave it.

struct ImageIn {
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) alpha: f32,
}

struct ImageVary {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat, either) rect: vec4<f32>,
    @location(1) @interpolate(flat, either) uv: vec4<f32>,
    @location(2) @interpolate(flat, either) alpha: f32,
}

@vertex
fn vs_image(@builtin(vertex_index) vi: u32, inst: ImageIn) -> ImageVary {
    var out: ImageVary;
    out.position = corner_position(vi, inst.rect);
    out.rect = inst.rect;
    out.uv = inst.uv;
    out.alpha = inst.alpha;
    return out;
}

fn image_texel(x: f32, y: f32) -> vec4<f32> {
    return textureLoad(atlas, vec2<i32>(i32(x), i32(y)), 0);
}

@fragment
fn fs_image(v: ImageVary) -> @location(0) vec4<f32> {
    let p = target_pixel(v.position) - v.rect.xy;
    if !inside(p, v.rect.zw) || v.uv.z <= 0.0 || v.uv.w <= 0.0 {
        discard;
    }
    // The texels the source rectangle touches.
    let lo = floor(v.uv.xy);
    let hi = -floor(-(v.uv.xy + v.uv.zw)) - vec2<f32>(1.0, 1.0);
    let s = (v.uv.xy + p * v.uv.zw / v.rect.zw) - vec2<f32>(0.5, 0.5);
    let i0 = floor(s);
    let f = s - i0;
    let a = min(max(i0, lo), hi);
    let b = min(max(i0 + vec2<f32>(1.0, 1.0), lo), hi);
    let c00 = image_texel(a.x, a.y);
    let c10 = image_texel(b.x, a.y);
    let c01 = image_texel(a.x, b.y);
    let c11 = image_texel(b.x, b.y);
    let top = c00 + (c10 - c00) * f.x;
    let bottom = c01 + (c11 - c01) * f.x;
    return (top + (bottom - top) * f.y) * v.alpha;
}
