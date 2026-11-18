//! The one hand-written JNI entry (mobile spec 11.4; Android only).
//!
//! `JNI_OnLoad` registers two natives with `RegisterNatives` on
//! `<ANDROID_PACKAGE>/core/NativeSurface`, the class name built at run time
//! from the brand constant, so no exported symbol carries the product name
//! (there is no `Java_...` symbol). The Kotlin side
//! (`android/core/.../core/NativeSurface.kt`) declares them on an `object`
//! without `@JvmStatic`, so they are instance methods: the second
//! argument is the object's instance, which they ignore.
//!
//! - `acquire(surface: android.view.Surface): Long`, signature
//!   `(Landroid/view/Surface;)J`: `ANativeWindow_fromSurface`; the handle
//!   carries the reference that call took; 0 on failure.
//! - `release(handle: Long)`, signature `(J)V`: `ANativeWindow_release` of
//!   that reference; 0 is ignored.
//!
//! `JNI_OnLoad` returns `JNI_VERSION_1_6` and stores nothing.
//!
//! The raw `jni-sys` interface is used (through `jni::sys`) because the
//! work is three calls; every block has its safety argument.

#![allow(unsafe_code)]

use std::ffi::{CString, c_char, c_void};
use std::ptr::NonNull;

use jni::sys::{
    JNI_ERR, JNI_OK, JNI_VERSION_1_6, JNIEnv, JNINativeMethod, JavaVM, jint, jlong, jobject,
};
use ndk::native_window::NativeWindow;

/// The JNI name of the class that declares the natives.
pub(crate) fn class_name() -> String {
    format!(
        "{}/core/NativeSurface",
        hermitty_brand::ANDROID_PACKAGE.replace('.', "/")
    )
}

/// `NativeSurface.acquire(surface)`.
extern "system" fn acquire(env: *mut JNIEnv, _this: jobject, surface: jobject) -> jlong {
    if env.is_null() || surface.is_null() {
        return 0;
    }
    // SAFETY: the VM calls this native with a valid `JNIEnv*` for the
    // current thread and `surface` is a local reference to the
    // `android.view.Surface` argument (the registered signature makes it
    // that type). `ndk` declares the same C types through its own
    // `jni-sys` version, hence the pointer casts.
    let window = unsafe { NativeWindow::from_surface(env.cast(), surface.cast()) };
    match window {
        Some(w) => {
            let ptr = w.ptr();
            // The reference `ANativeWindow_fromSurface` took now belongs
            // to the handle; `release` gives it back.
            std::mem::forget(w);
            ptr.as_ptr() as usize as jlong
        }
        None => 0,
    }
}

/// `NativeSurface.release(handle)`.
extern "system" fn release(_env: *mut JNIEnv, _this: jobject, handle: jlong) {
    let Some(ptr) = NonNull::new(handle as usize as *mut _) else {
        return;
    };
    // SAFETY: a non-zero handle is one `acquire` returned and the Kotlin
    // contract (11.4) releases each handle once: it owns exactly one
    // reference, which dropping the `NativeWindow` gives back with
    // `ANativeWindow_release`.
    drop(unsafe { NativeWindow::from_ptr(ptr) });
}

/// Registers the natives; `Err` leaves no exception pending.
///
/// # Safety
/// `env` is the valid `JNIEnv*` of the current thread.
unsafe fn register(env: *mut JNIEnv) -> Result<(), ()> {
    let class_name = CString::new(class_name()).map_err(|_| ())?;
    let methods = [
        JNINativeMethod {
            name: c"acquire".as_ptr() as *mut c_char,
            signature: c"(Landroid/view/Surface;)J".as_ptr() as *mut c_char,
            fnPtr: acquire as extern "system" fn(*mut JNIEnv, jobject, jobject) -> jlong
                as *mut c_void,
        },
        JNINativeMethod {
            name: c"release".as_ptr() as *mut c_char,
            signature: c"(J)V".as_ptr() as *mut c_char,
            fnPtr: release as extern "system" fn(*mut JNIEnv, jobject, jlong) as *mut c_void,
        },
    ];
    // SAFETY: `env` is valid (caller), so `*env` is the VM's function
    // table; `class_name` is a NUL-terminated modified-UTF-8 string (ASCII,
    // from the brand constant) that outlives the call.
    let class = unsafe { ((**env).v1_1.FindClass)(env, class_name.as_ptr()) };
    if class.is_null() {
        // SAFETY: as above; clears the NoClassDefFoundError FindClass threw.
        unsafe { ((**env).v1_1.ExceptionClear)(env) };
        return Err(());
    }
    // SAFETY: `class` is a live local reference; `methods` holds two
    // entries whose names and signatures are NUL-terminated statics and
    // whose function pointers have exactly the C signatures the JNI
    // descriptors name for instance methods (env, this, args).
    let status = unsafe { ((**env).v1_1.RegisterNatives)(env, class, methods.as_ptr(), 2) };
    if status != JNI_OK {
        // SAFETY: as above; clears the NoSuchMethodError RegisterNatives
        // may have thrown.
        unsafe { ((**env).v1_1.ExceptionClear)(env) };
    }
    // SAFETY: `class` is a local reference this function made.
    unsafe { ((**env).v1_1.DeleteLocalRef)(env, class) };
    if status == JNI_OK { Ok(()) } else { Err(()) }
}

/// Called by the VM when `System.loadLibrary` loads the phone library.
///
/// # Safety
/// Called only by the Java VM, with its own valid `JavaVM*`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn JNI_OnLoad(vm: *mut JavaVM, _reserved: *mut c_void) -> jint {
    if vm.is_null() {
        return JNI_ERR;
    }
    let mut env: *mut c_void = std::ptr::null_mut();
    // SAFETY: the VM passes a valid `JavaVM*`; `GetEnv` writes the current
    // thread's `JNIEnv*` (the loading thread is attached) into `env`.
    let status = unsafe { ((**vm).v1_2.GetEnv)(vm, &mut env, JNI_VERSION_1_6) };
    if status != JNI_OK || env.is_null() {
        return JNI_ERR;
    }
    // SAFETY: `env` is the current thread's valid `JNIEnv*` (above).
    match unsafe { register(env.cast()) } {
        Ok(()) => JNI_VERSION_1_6,
        Err(()) => JNI_ERR,
    }
}
