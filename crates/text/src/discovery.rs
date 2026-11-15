//! Background font discovery (fontique) for styles and fallback.
//!
//! Discovery runs on its own thread after the first frame (spec 6.3). It
//! finds the primary family's bold, italic and bold-italic faces and a
//! fallback chain: the configured families after the first, then
//! fontique's fallback family for each script in [`SCRIPTS`] and the
//! locale, then the emoji and generic families. Every face is mapped and
//! parsed on the discovery thread; the UI thread only installs the result.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use fontique::{
    Blob, Collection, CollectionOptions, FallbackKey, FamilyId, FamilyInfo, FontInfo, FontStyle,
    FontWeight, FontWidth, GenericFamily, Language, Script, SourceId, SourceKind,
};

use crate::loaded::Face;
use crate::resolve::{self, Location};
use crate::sys::FontData;
use crate::{FaceRecord, FaceSet, FontConfig, TextError};

/// What discovery found. Opaque to callers except for the style faces,
/// which the startup cache records.
#[derive(Debug, Default)]
pub struct DiscoveryResult {
    /// The primary family's style faces.
    pub faces: FaceSet,
    /// The loaded faces behind `faces` and the fallback chain.
    pub(crate) loaded: Discovered,
}

/// Loaded faces, ready to install.
#[derive(Debug, Default)]
pub(crate) struct Discovered {
    pub(crate) bold: Option<Face>,
    pub(crate) italic: Option<Face>,
    pub(crate) bold_italic: Option<Face>,
    /// Fallback faces in preference order, with their records.
    pub(crate) fallbacks: Vec<(FaceRecord, Face)>,
}

/// A discovery job running on its own thread. Started after the first
/// frame (spec 5.2, section 9 of the renderer spec); polled by the UI thread
/// on wake-ups.
#[derive(Debug)]
pub struct Discovery {
    rx: Option<Receiver<Result<DiscoveryResult, TextError>>>,
}

/// Scripts whose fallback families are looked up (ISO 15924), covering the
/// scripts terminal programs commonly print, plus Braille (graphs in TUIs).
const SCRIPTS: [&[u8; 4]; 33] = [
    b"Latn", b"Grek", b"Cyrl", b"Armn", b"Hebr", b"Arab", b"Syrc", b"Thaa", b"Deva", b"Beng",
    b"Guru", b"Gujr", b"Orya", b"Taml", b"Telu", b"Knda", b"Mlym", b"Sinh", b"Thai", b"Laoo",
    b"Tibt", b"Mymr", b"Geor", b"Hang", b"Ethi", b"Cher", b"Khmr", b"Mong", b"Hira", b"Kana",
    b"Hani", b"Brai", b"Zsym",
];

/// At most this many fallback faces are installed.
const MAX_FALLBACKS: usize = 32;

impl Discovery {
    /// Starts discovering the families in `config` and the system fallback
    /// list. Never blocks.
    pub fn spawn(config: &FontConfig) -> Self {
        let config = config.clone();
        Self::start(move || {
            let coll = resolve::system_collection();
            discover(&config, coll, &Files::default(), locale().as_ref())
        })
    }

    /// Like [`Discovery::spawn`], but searches only `files` (no system
    /// fonts): families are matched by name, and every face not in the
    /// primary family is a fallback, in file order. For tests and for
    /// hermetic environments; never touches the platform font service.
    pub fn spawn_from_files(config: &FontConfig, files: Vec<PathBuf>) -> Self {
        let config = config.clone();
        Self::start(move || {
            let mut coll = Collection::new(CollectionOptions {
                shared: false,
                system_fonts: false,
            });
            let mut known = Files::default();
            for path in &files {
                let data = FontData::open(path).map_err(|source| TextError::Io {
                    path: path.clone(),
                    source,
                })?;
                let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(data);
                for (family, fonts) in coll.register_fonts(Blob::new(data), None) {
                    if !known.order.contains(&family) {
                        known.order.push(family);
                    }
                    for font in fonts {
                        known.paths.insert(font.source().id(), path.clone());
                    }
                }
            }
            discover(&config, coll, &known, None)
        })
    }

    fn start(job: impl FnOnce() -> Result<DiscoveryResult, TextError> + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("font-discovery".into())
            .spawn(move || {
                let _ = tx.send(job());
            });
        match spawned {
            Ok(_) => Self { rx: Some(rx) },
            Err(e) => {
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(Err(TextError::Discovery(format!("thread: {e}"))));
                Self { rx: Some(rx) }
            }
        }
    }

    /// The result once ready; `None` while running. Returns `Some` once.
    pub fn try_take(&mut self) -> Option<Result<DiscoveryResult, TextError>> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok(result) => {
                self.rx = None;
                Some(result)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.rx = None;
                Some(Err(TextError::Discovery("discovery thread ended".into())))
            }
        }
    }
}

/// The user's locale from the POSIX environment (`en_US.UTF-8` → `en-US`).
fn locale() -> Option<Language> {
    let raw = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())?;
    let tag = raw.split(['.', '@']).next()?.replace('_', "-");
    if tag == "C" || tag == "POSIX" {
        return None;
    }
    Language::parse(&tag).ok()
}

/// Fonts registered from files: families in registration order and the
/// file behind each in-memory source.
#[derive(Default)]
struct Files {
    order: Vec<FamilyId>,
    paths: HashMap<SourceId, PathBuf>,
}

impl Files {
    /// Where `font` lives on disk.
    fn locate(&self, font: &FontInfo) -> Option<Location> {
        match font.source().kind() {
            SourceKind::Path(path) => Some((path.to_path_buf(), font.index())),
            SourceKind::Memory(_) => self
                .paths
                .get(&font.source().id())
                .map(|p| (p.clone(), font.index())),
        }
    }

    /// The best match for weight and style in `family`.
    fn face(&self, info: &FamilyInfo, weight: FontWeight, style: FontStyle) -> Option<Location> {
        self.locate(info.match_font(FontWidth::NORMAL, style, weight, false)?)
    }
}

/// A face location from a fontique font, if it is a file.
fn open(loc: &Location, family: &str) -> Option<(FaceRecord, Face)> {
    let record = FaceRecord::from_path(&loc.0, loc.1, family).ok()?;
    let face = Face::open(&loc.0, loc.1).ok()?;
    Some((record, face))
}

/// `files` describes the registered files when discovering from files only.
fn discover(
    config: &FontConfig,
    mut coll: Collection,
    files: &Files,
    locale: Option<&Language>,
) -> Result<DiscoveryResult, TextError> {
    let mut result = DiscoveryResult::default();
    let mut seen: Vec<Location> = Vec::new();

    // The primary family: the first configured family that exists, else the
    // platform default monospace family.
    let mut primary = None;
    for name in config.families.iter().take(1) {
        if let Some(info) = coll.family_by_name(name) {
            primary = Some((info, name.clone()));
        }
    }
    if primary.is_none() {
        let ids: Vec<_> = coll.generic_families(GenericFamily::Monospace).collect();
        if let Some(info) = ids.into_iter().find_map(|id| coll.family(id)) {
            primary = Some((info, String::new()));
        }
    }
    if primary.is_none() && files.order.is_empty() && config.families.is_empty() {
        return Err(TextError::Discovery("no monospace family found".into()));
    }

    if let Some((info, requested)) = &primary {
        let pick = |weight: FontWeight, style: FontStyle| {
            let font = info.match_font(FontWidth::NORMAL, style, weight, false)?;
            let is_bold = font.weight().value() >= 600.0;
            let is_italic = !matches!(font.style(), FontStyle::Normal);
            let want_bold = weight.value() >= 600.0;
            let want_italic = !matches!(style, FontStyle::Normal);
            if is_bold != want_bold || is_italic != want_italic {
                return None;
            }
            files.locate(font)
        };
        if let Some(loc) = pick(FontWeight::NORMAL, FontStyle::Normal) {
            if let Some((record, _)) = open(&loc, requested) {
                result.faces.regular = Some(record);
            }
            seen.push(loc);
        }
        let slots = [
            (FontWeight::BOLD, FontStyle::Normal),
            (FontWeight::NORMAL, FontStyle::Italic),
            (FontWeight::BOLD, FontStyle::Italic),
        ];
        for (i, (weight, style)) in slots.into_iter().enumerate() {
            let Some(loc) = pick(weight, style) else {
                continue;
            };
            if seen.contains(&loc) {
                continue;
            }
            let Some((record, face)) = open(&loc, requested) else {
                continue;
            };
            seen.push(loc);
            match i {
                0 => {
                    result.faces.bold = Some(record);
                    result.loaded.bold = Some(face);
                }
                1 => {
                    result.faces.italic = Some(record);
                    result.loaded.italic = Some(face);
                }
                _ => {
                    result.faces.bold_italic = Some(record);
                    result.loaded.bold_italic = Some(face);
                }
            }
        }
    }
    let primary_id = primary.as_ref().map(|(info, _)| info.id());

    // Fallback chain.
    let mut candidates: Vec<(Location, String)> = Vec::new();
    for name in config.families.iter().skip(1) {
        if let Some(info) = coll.family_by_name(name)
            && let Some(loc) = files.face(&info, FontWeight::NORMAL, FontStyle::Normal)
        {
            candidates.push((loc, name.clone()));
        }
    }
    for family in &files.order {
        if Some(*family) != primary_id {
            push_family(&mut coll, files, *family, &mut candidates);
        }
    }
    for script in SCRIPTS {
        let key = FallbackKey::new(Script::from_bytes(*script), locale);
        let ids: Vec<_> = coll.fallback_families(key).take(2).collect();
        for id in ids {
            push_family(&mut coll, files, id, &mut candidates);
        }
    }
    for generic in [
        GenericFamily::Emoji,
        GenericFamily::Monospace,
        GenericFamily::SansSerif,
    ] {
        let ids: Vec<_> = coll.generic_families(generic).take(2).collect();
        for id in ids {
            push_family(&mut coll, files, id, &mut candidates);
        }
    }
    for (loc, family) in candidates {
        if result.loaded.fallbacks.len() >= MAX_FALLBACKS {
            break;
        }
        if seen.contains(&loc) {
            continue;
        }
        if let Some(pair) = open(&loc, &family) {
            seen.push(loc);
            result.loaded.fallbacks.push(pair);
        }
    }
    Ok(result)
}

fn push_family(
    coll: &mut Collection,
    files: &Files,
    id: FamilyId,
    out: &mut Vec<(Location, String)>,
) {
    if let Some(info) = coll.family(id)
        && let Some(loc) = files.face(&info, FontWeight::NORMAL, FontStyle::Normal)
    {
        out.push((loc, info.name().to_string()));
    }
}
