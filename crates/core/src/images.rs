//! Glue between a pane's engine and the image decoder
//! (`docs/specs/inline-images.md` section 2).
//!
//! After each `advance` the pane's IO thread moves the engine's decode jobs
//! here (under the lock: a cheap move of `Arc`s) and submits them to the
//! process-wide [`hermitty_image::Decoder`] after unlocking. The completion
//! runs on a decoder thread: it takes the pane lock briefly, hands the
//! result to the engine, forwards any response to the program, and marks
//! the pane dirty so the next frame draws the image. The IO thread never
//! decodes.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use hermitty_vt_core::Terminal;
use hermitty_vt_core::graphics::DecodeJob;

use crate::pane::PaneSource;

/// A chunked transmission that makes no progress for this long is aborted
/// the next time output arrives (spec 4.2; our choice).
pub const UPLOAD_STALL: Duration = Duration::from_secs(60);

/// Per-pane decode plumbing, owned by the pane's input side.
pub(crate) struct ImageGlue {
    terminal: Weak<Mutex<Terminal>>,
    source: Weak<dyn PaneSource>,
    on_done: Arc<dyn Fn() + Send + Sync>,
    jobs: Vec<DecodeJob>,
    upload: Option<(Instant, usize)>,
}

impl ImageGlue {
    pub(crate) fn new(
        terminal: &Arc<Mutex<Terminal>>,
        source: &Arc<dyn PaneSource>,
        on_done: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            terminal: Arc::downgrade(terminal),
            source: Arc::downgrade(source),
            on_done,
            jobs: Vec::new(),
            upload: None,
        }
    }

    /// Under the terminal lock, after `advance`: collects decode jobs and
    /// aborts a stalled transmission.
    pub(crate) fn after_advance(&mut self, t: &mut Terminal) {
        t.take_image_decodes(&mut self.jobs);
        if t.image_upload_in_progress() {
            let bytes = t.image_upload_bytes();
            let now = Instant::now();
            match self.upload {
                Some((since, b)) if b == bytes => {
                    if now.duration_since(since) > UPLOAD_STALL {
                        t.abort_image_upload();
                        self.upload = None;
                    }
                }
                _ => self.upload = Some((now, bytes)),
            }
        } else {
            self.upload = None;
        }
    }

    /// After unlocking: hands the jobs to the decoder.
    pub(crate) fn dispatch(&mut self) {
        for job in self.jobs.drain(..) {
            let terminal = self.terminal.clone();
            let source = self.source.clone();
            let on_done = self.on_done.clone();
            hermitty_image::Decoder::global().submit(
                job,
                Box::new(move |key, result| {
                    let Some(terminal) = terminal.upgrade() else {
                        return;
                    };
                    let mut replies = Vec::new();
                    {
                        let mut t = crate::pane::lock(&terminal);
                        t.finish_image_decode(key, result);
                        t.take_replies(&mut replies);
                    }
                    if !replies.is_empty()
                        && let Some(s) = source.upgrade()
                    {
                        s.write(replies);
                    }
                    on_done();
                }),
            );
        }
    }
}
