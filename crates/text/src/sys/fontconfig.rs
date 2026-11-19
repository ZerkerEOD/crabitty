//! Which installed faces cover a code point, asked of fontconfig (Linux).
//!
//! fontique (ADR 0102) answers fallback questions per script only, so a
//! code point without a script (the Private Use Area, where icon fonts put
//! their glyphs) never finds a face. fontconfig keeps every face's
//! character set in its cache and answers "which faces cover this code
//! point" with one `FcFontList` call on a pattern holding a one-character
//! charset. The library is the one fontique already opened with `dlopen`
//! (the same `yeslogic-fontconfig-sys` statics), so nothing new is linked.
//!
//! Called on the font-discovery thread only (targeted fallback, spec 14.3).

use std::ffi::{CStr, CString, OsStr, c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

use fontconfig_sys::constants::{
    FC_CHARSET, FC_FAMILY, FC_FILE, FC_INDEX, FC_SLANT, FC_SPACING, FC_WEIGHT,
};
use fontconfig_sys::statics::LIB_RESULT;
use fontconfig_sys::{FcChar8, FcConfig, FcFontSet, FcPattern, FcResultMatch};

/// One installed face that covers a code point, as fontconfig describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FcFace {
    pub(crate) path: PathBuf,
    pub(crate) index: u32,
    /// The face's first family name.
    pub(crate) family: String,
    /// fontconfig `spacing` (100 mono, 90 dual, 110 charcell; absent for
    /// proportional faces, reported as 0).
    pub(crate) spacing: i32,
    /// fontconfig weight (80 regular) and slant (0 roman).
    pub(crate) weight: i32,
    pub(crate) slant: i32,
}

/// Faces listed per code point at most (a code point in Latin-1 is covered
/// by thousands of faces; the callers only ask for code points that no
/// loaded face covers, but the bound holds either way).
const MAX_FACES_PER_CHAR: usize = 512;

/// The installed faces that cover each of `chars`, in fontconfig's list
/// order, one list per input. Empty lists when fontconfig is missing or
/// fails. Loads a fontconfig configuration (cache files, mapped) for the
/// call and releases it afterwards.
pub(crate) fn covering(chars: &[char]) -> Vec<Vec<FcFace>> {
    let mut out: Vec<Vec<FcFace>> = vec![Vec::new(); chars.len()];
    let Ok(lib) = LIB_RESULT.as_ref() else {
        return out;
    };
    // SAFETY: every call below goes through function pointers resolved from
    // libfontconfig by `dlopen` (the crate's statics; the library stays
    // loaded for the process). The rules this module follows:
    // - Every object created here (`FcInitLoadConfigAndFonts`,
    //   `FcPatternCreate`, `FcCharSetCreate`, `FcObjectSetCreate`,
    //   `FcFontList`) is null-checked before use and destroyed exactly once
    //   with its own destructor before this function returns; the
    //   configuration is destroyed last, after every font set listed from
    //   it.
    // - `FcPatternAddCharSet` copies (references) the charset, so destroying
    //   our charset afterwards is correct (fontconfig documentation).
    // - Strings passed in are `'static` NUL-terminated constants.
    // - Values read with `FcPatternGet*` point into the listed pattern and
    //   are copied into owned Rust values before the font set is destroyed.
    // - `FcFontSet::fonts` holds `nfont` valid pattern pointers (fontconfig
    //   contract); `nfont` is checked to be non-negative.
    // - fontconfig is thread-safe for these calls since 2.10.91; this runs on
    //   the discovery thread, and fontique's own configuration (another
    //   object) is never touched here.
    unsafe {
        let config: *mut FcConfig = (lib.FcInitLoadConfigAndFonts)();
        if config.is_null() {
            return out;
        }
        let os = (lib.FcObjectSetCreate)();
        if !os.is_null() {
            for object in [
                FC_FAMILY, FC_FILE, FC_INDEX, FC_SPACING, FC_WEIGHT, FC_SLANT,
            ] {
                (lib.FcObjectSetAdd)(os, object.as_ptr());
            }
            for (slot, &c) in out.iter_mut().zip(chars) {
                let pattern = (lib.FcPatternCreate)();
                let charset = (lib.FcCharSetCreate)();
                if !pattern.is_null() && !charset.is_null() {
                    (lib.FcCharSetAddChar)(charset, u32::from(c));
                    (lib.FcPatternAddCharSet)(pattern, FC_CHARSET.as_ptr(), charset);
                    let set: *mut FcFontSet = (lib.FcFontList)(config, pattern, os);
                    if !set.is_null() {
                        let n = usize::try_from((*set).nfont).unwrap_or(0);
                        let fonts = (*set).fonts;
                        if !fonts.is_null() {
                            for i in 0..n.min(MAX_FACES_PER_CHAR) {
                                if let Some(face) = describe(lib, *fonts.add(i)) {
                                    slot.push(face);
                                }
                            }
                        }
                        (lib.FcFontSetDestroy)(set);
                    }
                }
                if !charset.is_null() {
                    (lib.FcCharSetDestroy)(charset);
                }
                if !pattern.is_null() {
                    (lib.FcPatternDestroy)(pattern);
                }
            }
            (lib.FcObjectSetDestroy)(os);
        }
        (lib.FcConfigDestroy)(config);
    }
    out
}

/// Whether fontconfig lists each of `paths` as an installed font file (one
/// answer per input; all `false` when fontconfig is missing or fails).
/// Guards paths read from the remembered-fallback cache
/// ([`crate::remember`]): only files fontconfig itself would offer are
/// opened.
pub(crate) fn lists_files(paths: &[PathBuf]) -> Vec<bool> {
    let mut out = vec![false; paths.len()];
    let Ok(lib) = LIB_RESULT.as_ref() else {
        return out;
    };
    // SAFETY: as in `covering`: function pointers from the loaded library;
    // every object created here is null-checked and destroyed exactly once
    // before return, the configuration last. `FcPatternAddString` copies
    // the string (fontconfig documentation), which is a NUL-terminated
    // `CString` alive for the call; only the font set's count is read.
    unsafe {
        let config: *mut FcConfig = (lib.FcInitLoadConfigAndFonts)();
        if config.is_null() {
            return out;
        }
        let os = (lib.FcObjectSetCreate)();
        if !os.is_null() {
            (lib.FcObjectSetAdd)(os, FC_FILE.as_ptr());
            for (slot, path) in out.iter_mut().zip(paths) {
                let Ok(file) = CString::new(path.as_os_str().as_bytes()) else {
                    continue;
                };
                let pattern = (lib.FcPatternCreate)();
                if pattern.is_null() {
                    continue;
                }
                if (lib.FcPatternAddString)(
                    pattern,
                    FC_FILE.as_ptr(),
                    file.as_ptr() as *const FcChar8,
                ) != 0
                {
                    let set: *mut FcFontSet = (lib.FcFontList)(config, pattern, os);
                    if !set.is_null() {
                        *slot = (*set).nfont > 0;
                        (lib.FcFontSetDestroy)(set);
                    }
                }
                (lib.FcPatternDestroy)(pattern);
            }
            (lib.FcObjectSetDestroy)(os);
        }
        (lib.FcConfigDestroy)(config);
    }
    out
}

/// Copies what a listed pattern says about its face.
///
/// # Safety
/// `pattern` is null or a valid pattern of a live font set.
unsafe fn describe(lib: &fontconfig_sys::Fc, pattern: *mut FcPattern) -> Option<FcFace> {
    if pattern.is_null() {
        return None;
    }
    let string = |object: &CStr| -> Option<Vec<u8>> {
        let mut value: *mut FcChar8 = ptr::null_mut();
        // SAFETY: `pattern` is valid (caller); `value` receives a pointer
        // into the pattern, valid until the font set is destroyed, and is
        // copied at once.
        let found = unsafe { (lib.FcPatternGetString)(pattern, object.as_ptr(), 0, &mut value) };
        if found != FcResultMatch || value.is_null() {
            return None;
        }
        // SAFETY: fontconfig strings are NUL-terminated.
        Some(
            unsafe { CStr::from_ptr(value as *const c_char) }
                .to_bytes()
                .to_vec(),
        )
    };
    let int = |object: &CStr| -> Option<i32> {
        let mut value: c_int = 0;
        // SAFETY: as above; the value is written into our local.
        let found = unsafe { (lib.FcPatternGetInteger)(pattern, object.as_ptr(), 0, &mut value) };
        (found == FcResultMatch).then_some(value)
    };
    let path = PathBuf::from(OsStr::from_bytes(&string(FC_FILE)?));
    let family = String::from_utf8_lossy(&string(FC_FAMILY).unwrap_or_default()).into_owned();
    Some(FcFace {
        path,
        // The high 16 bits number a variable font's named instance; the
        // face is the low 16.
        index: u32::try_from(int(FC_INDEX).unwrap_or(0)).unwrap_or(0) & 0xFFFF,
        family,
        spacing: int(FC_SPACING).unwrap_or(0),
        weight: int(FC_WEIGHT).unwrap_or(80),
        slant: int(FC_SLANT).unwrap_or(0),
    })
}
