//! The only module of this crate allowed to use `unsafe`: memory-mapping
//! font files (ADR 0102, ADR 0125) and, on Linux, asking fontconfig which
//! installed faces cover a code point ([`fontconfig`], targeted fallback).
//!
//! Fallback faces can be large (a CJK collection is 15-20 MB). Mapping them
//! read-only keeps their pages clean, shared with other processes and out of
//! the idle PSS budget unless touched (ADR 0117), which reading them into a
//! `Vec` would not.

#![allow(unsafe_code)]

#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
pub(crate) mod fontconfig;

use std::fs::File;
use std::path::Path;

/// The bytes of one font file, mapped read-only.
#[derive(Debug)]
pub struct FontData {
    map: memmap2::Mmap,
}

impl FontData {
    /// Maps `path` read-only.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = File::open(path)?;
        // SAFETY: `Mmap::map` is unsafe because another process may truncate
        // or modify the file while it is mapped, which is undefined behaviour
        // for a `&[u8]`. Font files are installed, read-only system or user
        // assets that are replaced (new inode) rather than rewritten in place
        // by package managers and font installers. A file truncated under us
        // causes SIGBUS, not memory corruption; the parsers (skrifa,
        // harfrust) only read through bounds-checked slices. This is the
        // standard trade-off every font stack makes, and the alternative
        // (copying every fallback face into the heap) breaks the idle memory
        // budget.
        let map = unsafe { memmap2::Mmap::map(&file)? };
        Ok(Self { map })
    }

    /// The file's bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.map
    }
}

impl AsRef<[u8]> for FontData {
    fn as_ref(&self) -> &[u8] {
        &self.map
    }
}
