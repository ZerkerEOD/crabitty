//! Link settings of the Android phone library (docs/specs/mobile.md 17,
//! 19.1).
//!
//! `--pack-dyn-relocs=android`: lld stores the library's dynamic
//! relocations in Android's packed format (`DT_ANDROID_RELA`), which the
//! platform's dynamic linker reads from API level 23; the app's minimum is
//! 26. The relative relocations of the vtables and constant tables shrink
//! from 24 bytes to about 3 bytes each, about 0.57 MB of the arm64-v8a
//! library. Nothing changes at run time: the loader applies the same
//! relocations. The newer `relr` packing needs API level 28 and is not used.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--pack-dyn-relocs=android");
    }
}
