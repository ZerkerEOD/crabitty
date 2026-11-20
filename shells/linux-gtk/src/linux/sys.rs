//! The only module of this crate allowed to use `unsafe` (renderer spec
//! section 15).
//!
//! - **GL loader.** `glow::Context::from_loader_function_cstr` is unsafe:
//!   the loader must return valid entry points for the context that is
//!   current when GL calls are made. GTK 4 creates its contexts through EGL
//!   on Wayland and, by default, on X11 too (`GdkX11GLContextEGL`; GLX only
//!   when EGL is unavailable or `GDK_DEBUG=gl-glx`). The loader resolves
//!   names with `eglGetProcAddress` from `libEGL.so.1`, or with
//!   `glXGetProcAddressARB` from `libGL.so.1` when GTK's context is a GLX
//!   one. Mesa and NVIDIA implement `EGL_KHR_get_all_proc_addresses`
//!   (EGL 1.5 core), so core entry points resolve as well as extensions.
//!   The library is opened with `libloading` and kept for the process
//!   lifetime, so the returned pointers never dangle.
//! - **Process environment.** `std::env::set_var` is unsafe in edition 2024
//!   because other threads may read the environment concurrently. It is
//!   called only from `run` before any thread exists (start-up rule 1).
//! - **Wayland decoration preference** (daily-driver spec 4.6):
//!   `gdk_wayland_display_prefers_ssd`, a GDK function gtk4-rs does not
//!   bind without the `gdk4-wayland` crate, looked up in the process's own
//!   symbols (libgtk-4) and called with a live Wayland display. One
//!   symbol lookup instead of a new binding crate.

#![allow(unsafe_code)]

use std::ffi::{CStr, OsStr, c_char, c_void};
use std::sync::OnceLock;

/// How GTK created its GL context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GlPlatform {
    /// EGL (Wayland; X11 by default).
    Egl,
    /// GLX (X11 fallback).
    Glx,
}

type GetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;

struct Loader {
    // Kept alive for the process lifetime: the function pointers below and
    // every GL entry point they return point into these libraries.
    _lib: libloading::Library,
    get: GetProcAddress,
}

static EGL: OnceLock<Result<Loader, String>> = OnceLock::new();
static GLX: OnceLock<Result<Loader, String>> = OnceLock::new();

fn open(lib: &str, sym: &[u8]) -> Result<Loader, String> {
    // SAFETY: libEGL.so.1 and libGL.so.1 are the system's GL dispatch
    // libraries; GTK has already loaded the one it uses into this process
    // (dlopen returns the same handle), so their initialisers have run and
    // loading them again has no side effects.
    let lib_handle = unsafe { libloading::Library::new(lib) }.map_err(|e| format!("{lib}: {e}"))?;
    // SAFETY: `eglGetProcAddress` and `glXGetProcAddressARB` have the C
    // signature `void (*(const char *))(void)`; we read it as a function
    // returning `*const c_void`, which has the same ABI as a function
    // pointer on every Linux target. The symbol outlives `get` because the
    // library is stored next to it and never dropped.
    let get = unsafe {
        let s: libloading::Symbol<'_, GetProcAddress> = lib_handle
            .get(sym)
            .map_err(|e| format!("{lib}: {}: {e}", String::from_utf8_lossy(sym)))?;
        *s
    };
    Ok(Loader {
        _lib: lib_handle,
        get,
    })
}

fn loader(platform: GlPlatform) -> Result<&'static Loader, String> {
    let cell = match platform {
        GlPlatform::Egl => EGL.get_or_init(|| open("libEGL.so.1", b"eglGetProcAddress\0")),
        GlPlatform::Glx => GLX.get_or_init(|| open("libGL.so.1", b"glXGetProcAddressARB\0")),
    };
    cell.as_ref().map_err(Clone::clone)
}

/// Builds a `glow` context for the GL context GTK made current.
///
/// Must be called with GTK's context current (inside GtkGLArea `realize`
/// after `make_current`, or `render`); the returned context may be used only
/// while that context is current on the UI thread.
pub(crate) fn glow_context(platform: GlPlatform) -> Result<glow::Context, String> {
    let loader = loader(platform)?;
    let get = loader.get;
    // SAFETY: `get` is the platform's own proc-address function for the
    // platform GTK used to create its context, from a library kept loaded
    // for the life of the process (see `Loader`). Names come from glow as
    // NUL-terminated C strings. A null result means "not available", which
    // glow handles by leaving that entry point unloaded. The context is
    // current now (caller contract) and glow is only used while it is.
    let gl = unsafe { glow::Context::from_loader_function_cstr(|name: &CStr| get(name.as_ptr())) };
    Ok(gl)
}

type PrefersSsd = unsafe extern "C" fn(*mut gtk4::gdk::ffi::GdkDisplay) -> i32;

/// `gdk_wayland_display_prefers_ssd` for a Wayland display (GDK API since
/// 4.4; daily-driver spec 4.6). Looked up at run time in the process's
/// own symbols (libgtk-4 is loaded), so a GTK built without the Wayland
/// backend still runs (`None`), and no binding crate is needed.
pub(crate) fn wayland_prefers_ssd(display: &gtk4::gdk::Display) -> Option<bool> {
    use gtk4::glib::translate::ToGlibPtr as _;
    use gtk4::prelude::*;
    if !display.type_().name().contains("Wayland") {
        return None;
    }
    let this = libloading::os::unix::Library::this();
    // SAFETY: `gdk_wayland_display_prefers_ssd` has the C signature
    // `gboolean (GdkDisplay *display)` (GDK Wayland API reference); the
    // symbol comes from libgtk-4, which stays loaded for the process
    // lifetime, and is copied out before `this` is dropped (dropping the
    // handle of the main program unloads nothing).
    let f: PrefersSsd = unsafe {
        *this
            .get::<PrefersSsd>(b"gdk_wayland_display_prefers_ssd\0")
            .ok()?
    };
    // SAFETY: `display` is a live `GdkWaylandDisplay` (checked by its type
    // name above) borrowed for the duration of the call; the function only
    // reads the display's decoration-manager state on the UI thread.
    let r = unsafe { f(display.to_glib_none().0) };
    Some(r != 0)
}

type QueryRegistry = unsafe extern "C" fn(*mut gtk4::gdk::ffi::GdkDisplay, *const c_char) -> i32;

/// `gdk_wayland_display_query_registry`: whether the compositor of a
/// Wayland display offers the global interface `interface` (GDK API since
/// 4.4). `None` when the display is not a Wayland one or GTK has no
/// Wayland backend. Looked up like [`wayland_prefers_ssd`].
pub(crate) fn wayland_has_global(display: &gtk4::gdk::Display, interface: &CStr) -> Option<bool> {
    use gtk4::glib::translate::ToGlibPtr as _;
    use gtk4::prelude::*;
    if !display.type_().name().contains("Wayland") {
        return None;
    }
    let this = libloading::os::unix::Library::this();
    // SAFETY: `gdk_wayland_display_query_registry` has the C signature
    // `gboolean (GdkDisplay *display, const char *global)` (GDK Wayland
    // API reference); the symbol comes from libgtk-4, which stays loaded
    // for the process lifetime, and is copied out before `this` is
    // dropped (dropping the handle of the main program unloads nothing).
    let f: QueryRegistry = unsafe {
        *this
            .get::<QueryRegistry>(b"gdk_wayland_display_query_registry\0")
            .ok()?
    };
    // SAFETY: `display` is a live `GdkWaylandDisplay` (checked by its type
    // name above) and `interface` a NUL-terminated string, both borrowed
    // for the duration of the call; the function only compares the name
    // with the globals GDK recorded when it opened the display, on the UI
    // thread.
    let r = unsafe { f(display.to_glib_none().0, interface.as_ptr()) };
    Some(r != 0)
}

/// Sets a variable in our own environment. Call only from `run` before any
/// thread has been started (start-up rule 1 of ADR 0109).
pub(crate) fn set_env_before_threads(key: &str, value: &OsStr) {
    // SAFETY: called only from the start of `run`, on the main thread, before
    // this process starts any thread (no pane, no GTK, no GLib worker yet),
    // so no other thread can read or write the environment concurrently.
    unsafe { std::env::set_var(key, value) }
}
