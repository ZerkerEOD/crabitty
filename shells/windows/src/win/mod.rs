//! Win32 implementation. Module plan (work package W owns every file here):
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run`: start the GPU worker thread, spawn the pane, create the window, message loop |
//! | `window.rs` | window class, `WndProc` dispatch, `Host` impl, title, close |
//! | `frame.rs` | non-client area: `WM_NCCALCSIZE`, `WM_NCHITTEST`, caption buttons, maximised insets |
//! | `dwm.rs` | dark mode, caption colours, `DWMWA_SYSTEMBACKDROP_TYPE` on 22621+ |
//! | `compose.rs` | DirectComposition device, target, visual for the wgpu surface |
//! | `input.rs` | `WM_KEYDOWN`/`WM_CHAR`/`WM_SYSKEY*`, mouse, wheel, focus to `InputEvent`; scan code to `PhysicalKey` |
//! | `ime.rs` | IMM32: `WM_IME_STARTCOMPOSITION`, `WM_IME_COMPOSITION`, candidate window placement |
//! | `clipboard.rs` | `CF_UNICODETEXT` read and write; OSC 52 prompt (`TaskDialogIndirect`) |
//! | `dpi.rs` | Per-Monitor v2, `WM_DPICHANGED` |
//! | `sys.rs` | the only `unsafe`: every Win32 and COM call goes through it |

use std::process::ExitCode;

use hermitty_core::LaunchOptions;

mod sys;

pub(crate) fn run(options: LaunchOptions) -> ExitCode {
    let _ = options;
    eprintln!(
        "{}: the Win32 shell is not implemented yet (Phase 2 skeleton)",
        hermitty_brand::BINARY_NAME
    );
    ExitCode::FAILURE
}
