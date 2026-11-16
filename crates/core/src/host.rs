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

    // ------------------------------------------------------------ Phase 3
    //
    // Every method below has a default body so a shell that does not
    // implement one still builds (daily-driver spec section 4.4 lists which
    // shell implements what). Calls arrive on the UI thread from within
    // `TerminalWindow` methods, like the ones above.

    /// Shows a local desktop notification the core's policy approved
    /// (daily-driver spec section 11). The shell answers a click with
    /// `TerminalWindow::notification_activated`. The default falls back to
    /// [`notify`](Self::notify).
    fn show_notification(&mut self, notification: &crate::notify::DesktopNotification) {
        self.notify(&notification.title, &notification.body);
    }

    /// Asks the user a yes/no question non-modally (close confirmation,
    /// multi-line paste, opening a link). Returns `false` when the shell has
    /// no prompt, which the core treats as "no"; otherwise the shell answers
    /// later with `TerminalWindow::answer_prompt(id, yes)`.
    fn confirm(&mut self, id: PromptId, request: &ConfirmRequest) -> bool {
        let _ = (id, request);
        false
    }

    /// Opens a URI the core's link policy approved (GTK `UriLauncher`;
    /// Win32 `ShellExecuteExW` with the "open" verb for http, https and
    /// mailto only).
    fn open_uri(&mut self, uri: &str) {
        let _ = uri;
    }

    /// Shows a local file in the file manager without opening it.
    fn reveal_path(&mut self, path: &std::path::Path) {
        let _ = path;
    }

    /// The chrome model or the strip height changed: Win32 recomputes its
    /// non-client area; GTK redraws.
    fn chrome_changed(&mut self) {}

    /// Starts an interactive window move from the current pointer press
    /// (GTK `gdk_toplevel_begin_move`; Win32 uses `HTCAPTION` instead).
    fn begin_move(&mut self) {}

    /// Starts an interactive resize from a drawn caption's border.
    fn begin_resize(&mut self, edge: crate::chrome::Edge) {
        let _ = edge;
    }

    /// Minimises the window.
    fn minimize(&mut self) {}

    /// Maximises or restores the window.
    fn toggle_maximize(&mut self) {}

    /// Enters or leaves full screen.
    fn toggle_fullscreen(&mut self) {}

    /// Shows the system window menu at a surface position (physical
    /// pixels).
    fn show_window_menu(&mut self, x: f64, y: f64) {
        let _ = (x, y);
    }

    /// Shows a native popup menu (context menu, new-tab profile menu) at a
    /// surface position; the shell answers with
    /// `TerminalWindow::menu_selected` or nothing when dismissed.
    fn show_menu(&mut self, items: &[MenuItem], x: f64, y: f64) {
        let _ = (items, x, y);
    }

    /// Taskbar or dock progress (Windows `ITaskbarList3`; GTK has no API
    /// and ignores it).
    fn set_progress(&mut self, progress: Option<crate::chrome::TabProgress>) {
        let _ = progress;
    }

    /// Opens the settings window (lazily built; never before the first
    /// frame).
    fn open_settings(&mut self) {}

    /// Opens the About dialog (the animation asset is loaded only now).
    fn show_about(&mut self) {}

    /// Asks the shell for a file (theme import); answered with
    /// `TerminalWindow::file_picked`.
    fn pick_file(&mut self, token: ClipboardToken, purpose: FilePurpose) {
        let _ = (token, purpose);
    }

    /// The core wants another window in this process (`new_window`, a
    /// tab dragged out, a single-instance request).
    fn request_window(&mut self, request: crate::instance::WindowRequest) {
        let _ = request;
    }
}

/// A yes/no question for [`Host::confirm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmRequest {
    /// Short question (dialog heading).
    pub title: String,
    /// Detail (plain text; the shell escapes it).
    pub detail: String,
    /// Label of the affirmative button ("Close", "Paste", "Open").
    pub accept: String,
    /// The affirmative choice is destructive (styled as such where the
    /// toolkit can).
    pub destructive: bool,
}

/// One entry of a native menu for [`Host::show_menu`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItem {
    /// Runs an action.
    Action {
        /// Label.
        label: String,
        /// What runs.
        action: hermitty_config::ActionRef,
        /// Chord shown as the accelerator text.
        chord: Option<String>,
        /// Greyed out.
        enabled: bool,
    },
    /// A separator.
    Separator,
}

/// Why the core asks for a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilePurpose {
    /// A colour scheme to import (iTerm2, Base16/24, Ghostty, Windows
    /// Terminal, Kitty, Alacritty).
    ImportTheme,
}
