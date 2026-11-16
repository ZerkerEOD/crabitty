//! What the core needs from a platform shell.

use std::time::Instant;

use hermitty_pty::ExitStatus;

/// Wakes the UI thread from any thread. The shell implements it on top of
/// its main loop (GTK: `glib::MainContext::invoke`; Win32: `PostMessageW`
/// of a private message) and coalesces: many `wake` calls before the UI
/// thread runs produce one [`TerminalWindow::on_wake`](crate::TerminalWindow::on_wake).
pub trait Waker: Send + Sync {
    /// Schedules a call to `on_wake` on the UI thread. Never blocks.
    fn wake(&self);
}

/// Which clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClipboardKind {
    /// The clipboard (Ctrl+Shift+C/V, OSC 52 `c`).
    Clipboard,
    /// The primary selection (X11 and Wayland `primary-selection`; OSC 52
    /// `p` and `s`). Windows has none; the shell ignores it there.
    Primary,
}

/// Identifies an asynchronous clipboard read the shell answers with
/// [`TerminalWindow::clipboard_text`](crate::TerminalWindow::clipboard_text).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClipboardToken(pub u64);

/// Identifies an OSC 52 read prompt the shell answers with
/// [`TerminalWindow::answer_clipboard_prompt`](crate::TerminalWindow::answer_clipboard_prompt).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PromptId(pub u64);

/// Pointer shapes the core asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PointerShape {
    /// I-beam over the grid.
    #[default]
    Text,
    /// Arrow (mouse reporting active).
    Default,
    /// Hand over a hyperlink with Ctrl held (Phase 3 opens links).
    Link,
    /// Hidden while typing (`mouse.hide_while_typing`).
    Hidden,
}

/// Callbacks into the shell's window, made on the UI thread from within
/// [`TerminalWindow`](crate::TerminalWindow) methods.
pub trait Host {
    /// Draw a frame soon (GTK: `GtkGLArea::queue_render`; Win32: render on
    /// the next message-loop turn). Coalesced by the shell.
    fn request_redraw(&mut self);

    /// Call `on_wake` again no later than `at` (cursor blink, sync timeout,
    /// selection autoscroll). A later request replaces an earlier one only
    /// if it is sooner.
    fn schedule_wake(&mut self, at: Instant);

    /// The window title changed (OSC 0/2; the shell may add the product
    /// name from the brand crate).
    fn set_title(&mut self, title: &str);

    /// BEL. Phase 2: the shell calls its platform bell or urgency hint
    /// (GTK: `gdk::Surface::beep`; Win32: `FlashWindowEx`).
    fn bell(&mut self);

    /// Puts text on a clipboard.
    fn set_clipboard(&mut self, kind: ClipboardKind, text: String);

    /// Starts an asynchronous clipboard read.
    fn read_clipboard(&mut self, kind: ClipboardKind, token: ClipboardToken);

    /// Asks the user, non-modally, whether the program may read the
    /// clipboard (OSC 52 read with `osc52_read = "ask"`; spec 5.5, 7). A
    /// shell without a prompt answers `false` at once.
    fn ask_clipboard_read(&mut self, id: PromptId);

    /// Pointer shape over the surface.
    fn set_pointer(&mut self, shape: PointerShape);

    /// Where the IME should place its candidate window: the cursor cell,
    /// `x, y, width, height` in physical pixels relative to the surface.
    fn set_ime_cursor_area(&mut self, rect: [u32; 4]);

    /// The program asked for a different grid size (DECCOLM). The shell
    /// resizes its window to this surface size in physical pixels if it
    /// can (not when maximised or tiled).
    fn request_surface_size(&mut self, width: u32, height: u32);

    /// Show or hide window decorations (`window.decorations`, live).
    fn set_decorations(&mut self, visible: bool);

    /// The pane ended and `shell.on_exit` says close.
    fn close(&mut self, status: Option<ExitStatus>);

    /// A desktop notification (OSC 9 / 777). Phase 2 ignores it; Phase 3
    /// local notifications attach here.
    fn notify(&mut self, title: &str, body: &str) {
        let _ = (title, body);
    }
}
