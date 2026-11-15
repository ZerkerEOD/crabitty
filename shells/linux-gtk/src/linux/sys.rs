//! The only module of this crate allowed to use `unsafe` (renderer spec
//! section 15).
//!
//! - **GL loader.** `glow::Context::from_loader_function` is unsafe: the
//!   loader must return valid entry points for the context that is current
//!   when GL calls are made. GTK 4 creates its contexts through EGL on both
//!   Wayland and X11 (report 09 measured EGL on Xwayland), so the loader
//!   resolves names with `eglGetProcAddress` from `libEGL.so.1`, opened with
//!   `libloading` and kept open for the process lifetime. EGL 1.5 returns
//!   core entry points as well as extensions. If GTK falls back to GLX on
//!   X11 (`gdk_x11_display_get_glx_version` succeeds and EGL is not in use)
//!   the loader uses `glXGetProcAddressARB` from `libGL.so.1` instead.
//! - **Process environment.** `std::env::set_var` is unsafe in edition 2024
//!   because other threads may read the environment concurrently. It is
//!   called only from `run` before any thread exists (start-up rule 1).

#![allow(unsafe_code)]
