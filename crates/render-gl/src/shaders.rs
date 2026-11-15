//! GLSL generated at build time from `crates/render/shaders/terminal.wgsl`
//! by naga (see `build.rs`).

/// One GL program's sources and the names its GL code binds.
#[derive(Clone, Copy, Debug)]
pub struct ShaderSource {
    /// Vertex shader text.
    pub vertex: &'static str,
    /// Fragment shader text.
    pub fragment: &'static str,
    /// Uniform block names; all bind to uniform buffer binding 0 (the
    /// globals).
    pub uniform_blocks: &'static [&'static str],
    /// Sampler uniform names; all read texture unit 0 (the atlas page).
    pub samplers: &'static [&'static str],
    /// Vertex attributes without an explicit location in the GLSL, with the
    /// location to bind before linking.
    pub attributes: &'static [(&'static str, u32)],
}

include!(concat!(env!("OUT_DIR"), "/shaders.rs"));
