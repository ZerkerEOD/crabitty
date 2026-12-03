//! Finding the primary face when the startup cache has no valid record
//! (spec 6.2 steps 2 and 3): one family lookup through the platform's font
//! service via fontique, then the platform's default monospace face.

use std::path::PathBuf;

use fontique::{
    Collection, CollectionOptions, FamilyInfo, FontStyle, FontWeight, FontWidth, GenericFamily,
    SourceKind,
};

/// A face location: file and index in a collection.
pub(crate) type Location = (PathBuf, u32);

/// A collection backed by the system's fonts (fontconfig on Linux,
/// DirectWrite on Windows, CoreText on macOS).
pub(crate) fn system_collection() -> Collection {
    Collection::new(CollectionOptions {
        shared: false,
        system_fonts: true,
    })
}

/// The regular face of `family`, if the family exists and its regular face
/// is a file.
pub(crate) fn family_regular(coll: &mut Collection, family: &str) -> Option<Location> {
    let info = coll.family_by_name(family)?;
    face_of(&info, FontWeight::NORMAL, FontStyle::Normal)
}

/// The best match for weight and style in `family`, as a file location.
pub(crate) fn face_of(info: &FamilyInfo, weight: FontWeight, style: FontStyle) -> Option<Location> {
    let font = info.match_font(FontWidth::NORMAL, style, weight, false)?;
    match font.source().kind() {
        SourceKind::Path(path) => Some((path.to_path_buf(), font.index())),
        SourceKind::Memory(_) => None,
    }
}

/// The platform's preferred monospace families, tried in order before the
/// font service's generic monospace family.
pub(crate) const PREFERRED_MONOSPACE: &[&str] = if cfg!(windows) {
    &["Cascadia Mono", "Consolas"]
} else if cfg!(target_os = "macos") {
    &["SF Mono", "Menlo"]
} else {
    &[]
};

/// Platform default monospace families, in order (spec 6.2 step 3).
pub(crate) fn default_monospace(coll: &mut Collection) -> Option<Location> {
    for name in PREFERRED_MONOSPACE {
        if let Some(loc) = family_regular(coll, name) {
            return Some(loc);
        }
    }
    let ids: Vec<_> = coll.generic_families(GenericFamily::Monospace).collect();
    for id in ids {
        if let Some(info) = coll.family(id)
            && let Some(loc) = face_of(&info, FontWeight::NORMAL, FontStyle::Normal)
        {
            return Some(loc);
        }
    }
    None
}

/// Spec 6.2 steps 2 and 3: the first configured family, else the platform
/// default. Opens the platform font service once.
pub(crate) fn primary(first_family: Option<&str>) -> Option<Location> {
    let mut coll = system_collection();
    first_family
        .and_then(|f| family_regular(&mut coll, f))
        .or_else(|| default_monospace(&mut coll))
}
