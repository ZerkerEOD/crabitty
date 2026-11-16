//! Images in the outer terminal (spec 9.7; WP-TUIR): Kitty graphics
//! re-encoding (upload once, place with source rectangles, delete when
//! gone, 16 MiB/s cap) or placeholder cells.
//!
//! WP-0 skeleton: everything is a placeholder.

/// Upload bandwidth cap in bytes per second (spec 9.7).
pub const UPLOAD_BYTES_PER_S: u64 = 16 << 20;

/// Base64 chunk size of an upload (spec 9.7).
pub const CHUNK_BYTES: usize = 4096;

/// The client's images on the outer terminal.
#[derive(Debug, Default)]
pub struct OuterImages {
    _skeleton: (),
}
