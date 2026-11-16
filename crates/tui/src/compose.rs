//! The compositor (spec 9.1, 9.3; WP-TUIR): builds the outer screen as a
//! grid of cells from a [`TuiScene`], diffs it against the last frame and
//! hands the changes to [`crate::encode`].
//!
//! WP-0 skeleton: writes nothing.

use crate::{OuterCaps, TuiScene};

/// The compositor and its previous frame.
#[derive(Debug, Default)]
pub struct Compositor {
    _skeleton: (),
}

impl Compositor {
    /// Appends the bytes that bring the outer terminal from the last frame
    /// to `scene`; nothing when nothing changed.
    ///
    /// WP-0 skeleton: nothing (WP-TUIR).
    pub fn frame(&mut self, scene: &TuiScene<'_>, caps: &OuterCaps, out: &mut Vec<u8>) {
        let _ = (scene, caps, out);
    }

    /// Forgets the last frame (`prefix r`, a resize): the next frame is a
    /// full repaint.
    pub fn invalidate(&mut self) {}
}
