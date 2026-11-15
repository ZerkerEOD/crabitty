//! Background font discovery (fontique) for styles and fallback.

use crate::{FaceSet, FontConfig, TextError};

/// What discovery found. Opaque to callers except for the style faces,
/// which the startup cache records.
#[derive(Debug, Default)]
pub struct DiscoveryResult {
    /// The primary family's style faces.
    pub faces: FaceSet,
}

/// A discovery job running on its own thread. Started after the first
/// frame (spec 5.2, section 9 of the renderer spec); polled by the UI thread
/// on wake-ups.
#[derive(Debug)]
pub struct Discovery {
    _private: (),
}

impl Discovery {
    /// Starts discovering the families in `config` and the system fallback
    /// list. Never blocks.
    pub fn spawn(config: &FontConfig) -> Self {
        let _ = config;
        Self { _private: () }
    }

    /// The result once ready; `None` while running. Returns `Some` once.
    pub fn try_take(&mut self) -> Option<Result<DiscoveryResult, TextError>> {
        Some(Err(TextError::Unimplemented("font discovery")))
    }
}
