//! GTK implementation. Module plan (work package L owns every file here):
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run`: the start-up sequence of renderer spec section 12 |
//! | `startup.rs` | GTK start-up rules of ADR 0109 (renderer, Vulkan, icon) |
//! | `window.rs` | `GtkWindow`, `GtkGLArea` (`set_allowed_apis(GLES)`, `realize`, `render`, `resize`, `unrealize`), decorations, title, `Host` impl |
//! | `input.rs` | key, pointer, scroll, focus controllers to `InputEvent`; evdev keycode to `PhysicalKey` |
//! | `ime.rs` | `GtkIMMulticontext`: pre-edit, commit, cursor location |
//! | `clipboard.rs` | `GdkClipboard` and primary; OSC 52 read prompt (`GtkAlertDialog`) |
//! | `waker.rs` | `Waker` on the default `MainContext` |
//! | `sys.rs` | the only `unsafe`: GL loader, process environment |

use std::process::ExitCode;

use hermitty_core::LaunchOptions;

mod input;
mod startup;
mod sys;

pub(crate) fn run(options: LaunchOptions) -> ExitCode {
    let _ = options;
    let _ = startup::GTK_ENV_DEFAULTS;
    let _ = input::physical_from_evdev(0);
    eprintln!(
        "{}: the GTK shell is not implemented yet (Phase 2 skeleton)",
        hermitty_brand::BINARY_NAME
    );
    ExitCode::FAILURE
}
