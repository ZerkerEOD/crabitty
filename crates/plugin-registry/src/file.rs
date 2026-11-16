//! Local-directory registries (`file:///path/to/registry`): the same tree
//! a server serves (`v1/index.json`, its `.minisig`, the artefacts), read
//! from disk, for offline use, mirrors on removable media, and tests.
//! The same signatures are checked as for a remote registry.

use std::io::Read;

use crate::transport::{ErrorKind, Transport, TransportError, Validators};
use crate::url::{Scheme, Url};

/// Reads `file://` URLs.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileTransport;

impl FileTransport {
    fn read(url: &str, limit: usize) -> Result<Vec<u8>, TransportError> {
        let u = Url::parse(url).map_err(|e| TransportError::new(ErrorKind::InvalidUrl, e.0))?;
        if u.scheme() != Scheme::File {
            return Err(TransportError::new(
                ErrorKind::InvalidUrl,
                format!("{u}: not a file URL"),
            ));
        }
        let path = u
            .to_file_path()
            .ok_or_else(|| TransportError::new(ErrorKind::InvalidUrl, "not a file URL"))?;
        let io = |e: std::io::Error| {
            let kind = if e.kind() == std::io::ErrorKind::NotFound {
                ErrorKind::NotFound
            } else {
                ErrorKind::Other
            };
            TransportError::new(kind, format!("{}: {e}", path.display()))
        };
        let f = std::fs::File::open(&path).map_err(io)?;
        let meta = f.metadata().map_err(io)?;
        if !meta.is_file() {
            return Err(TransportError::new(
                ErrorKind::NotFound,
                format!("{}: not a file", path.display()),
            ));
        }
        if meta.len() > limit as u64 {
            return Err(TransportError::new(
                ErrorKind::TooLarge,
                format!("{}: {} bytes, at most {limit}", path.display(), meta.len()),
            ));
        }
        let mut out = Vec::new();
        f.take(limit as u64 + 1).read_to_end(&mut out).map_err(io)?;
        if out.len() > limit {
            return Err(TransportError::new(
                ErrorKind::TooLarge,
                format!("{}: more than {limit} bytes", path.display()),
            ));
        }
        Ok(out)
    }
}

impl Transport for FileTransport {
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String> {
        Self::read(url, limit).map_err(|e| e.message)
    }

    fn fetch(
        &self,
        url: &str,
        limit: usize,
        _validators: &Validators,
    ) -> Result<crate::transport::Fetched, TransportError> {
        Self::read(url, limit).map(|bytes| crate::transport::Fetched::Body {
            bytes,
            validators: Validators::default(),
        })
    }
}
