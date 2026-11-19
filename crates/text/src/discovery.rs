//! Background font discovery (fontique) for styles and fallback.
//!
//! Discovery runs on its own thread after the first frame (spec 6.3). It
//! finds the primary family's bold, italic and bold-italic faces and a
//! fallback chain: the configured families after the first, then
//! fontique's fallback family for each script in [`SCRIPTS`] and the
//! locale, then the emoji and generic families. Every face is mapped and
//! parsed on the discovery thread; the UI thread only installs the result.
//!
//! Targeted fallback (daily-driver spec 14.3): after discovery, clusters
//! that still draw the replacement box are searched for with
//! [`Discovery::spawn_fallback`], at most 16 extra faces per font system:
//! first by script (fontique's fallback families), then, for what is still
//! missing, by code point ([`crate::coverage`]: the installed faces whose
//! character map holds it, which is how icon fonts in the Private Use Area
//! are found). Clusters made only of private-use code points have no
//! script and skip the first stage.
//!
//! Faces that drew fallback clusters before are remembered across runs
//! ([`crate::remember`]) and loaded right after the first frame by
//! [`Discovery::spawn_remembered`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

use fontique::{
    Blob, Collection, CollectionOptions, FallbackKey, FamilyId, FamilyInfo, FontInfo, FontStyle,
    FontWeight, FontWidth, GenericFamily, Language, Script, SourceId, SourceKind,
};

use crate::coverage;
use crate::loaded::{Face, is_default_ignorable};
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
    /// A targeted fallback result ([`Discovery::spawn_fallback`],
    /// [`Discovery::spawn_remembered`]): only fallback faces, counted
    /// against the extra-face budget.
    pub(crate) targeted: bool,
    /// The clusters the search was asked for (targeted searches): when
    /// installed, those no face covers draw the replacement box.
    pub(crate) answered: Vec<String>,
}

/// Clusters that drew the replacement box after discovery finished, for a
/// targeted fallback search (daily-driver spec section 14.3). Made by
/// [`FontSystem::request_fallback`](crate::FontSystem::request_fallback),
/// run with [`Discovery::spawn_fallback`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FallbackRequest {
    /// Distinct cluster texts, oldest first.
    pub(crate) clusters: Vec<String>,
    /// Faces already loaded (never loaded again).
    pub(crate) exclude: Vec<Location>,
    /// At most this many faces are loaded.
    pub(crate) max_faces: usize,
    /// The configured families (`font.family`), preferred by the search by
    /// code point.
    pub(crate) families: Vec<String>,
}

impl FallbackRequest {
    /// The clusters asked for.
    pub fn clusters(&self) -> &[String] {
        &self.clusters
    }
}

/// Extra fallback faces a font system loads beyond the discovered chain
/// (spec 14.3: 16 per window beyond the 32 preloaded).
pub(crate) const MAX_EXTRA_FACES: usize = 16;

/// Candidate faces a targeted search opens at most (bounds the work one
/// request can cause).
const MAX_CANDIDATES: usize = 64;

/// The search by code point: code points asked for per request, faces
/// opened per request and per code point at most. Every face opened there
/// is known to cover its code point, so few are needed.
const MAX_CODE_POINTS: usize = 64;
const MAX_CODE_POINT_OPENS: usize = 32;
const MAX_OPEN_PER_CHAR: usize = 4;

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
/// on wake-ups, or woken by [`Discovery::notify_when_done`].
#[derive(Debug)]
pub struct Discovery {
    rx: Option<Receiver<Result<DiscoveryResult, TextError>>>,
    notify: Arc<Mutex<Notify>>,
}

/// Who to tell when the job's result is ready.
#[derive(Default)]
struct Notify {
    done: bool,
    then: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for Notify {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notify")
            .field("done", &self.done)
            .field("then", &self.then.is_some())
            .finish()
    }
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

/// fontconfig answers the search by code point (no collection needed).
const FONTCONFIG: bool = cfg!(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
));

/// Whether every code point of `text` that needs a glyph is a private-use
/// one (and there is one): such a cluster has no script.
pub(crate) fn private_use_only(text: &str) -> bool {
    let mut chars = text.chars().filter(|c| !is_default_ignorable(*c));
    chars.next().is_some_and(coverage::is_private_use) && chars.all(coverage::is_private_use)
}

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
            let (coll, known) = register_files(&files)?;
            discover(&config, coll, &known, None)
        })
    }

    /// Starts a targeted fallback search (spec 14.3) on its own thread: for
    /// each requested cluster, fontique's fallback families for the
    /// cluster's script and the user's locale, then the emoji and generic
    /// families; then, for clusters still missing, the installed faces that
    /// cover their code points ([`crate::coverage`]: configured families
    /// first, then monospaced faces, preferring a glyph that fits one
    /// cell). Only faces that cover a requested cluster are loaded, at
    /// most the request's budget. Clusters made only of private-use code
    /// points (icon fonts) have no script and go straight to the search by
    /// code point. Install the result with
    /// [`FontSystem::install_discovery`](crate::FontSystem::install_discovery).
    /// Never blocks.
    pub fn spawn_fallback(request: FallbackRequest) -> Self {
        Self::start(move || {
            // Clusters of private-use code points only skip the search by
            // script; where fontconfig answers the search by code point,
            // such a request needs no collection of the system's fonts.
            let coll = if FONTCONFIG && request.clusters.iter().all(|t| private_use_only(t)) {
                Collection::new(CollectionOptions {
                    shared: false,
                    system_fonts: false,
                })
            } else {
                resolve::system_collection()
            };
            Ok(discover_fallback(
                &request,
                coll,
                &Files::default(),
                locale().as_ref(),
                true,
            ))
        })
    }

    /// Like [`Discovery::spawn_fallback`], but searches only `files` in file
    /// order (tests, hermetic environments).
    pub fn spawn_fallback_from_files(request: FallbackRequest, files: Vec<PathBuf>) -> Self {
        Self::start(move || {
            let (coll, known) = register_files(&files)?;
            Ok(discover_fallback(&request, coll, &known, None, false))
        })
    }

    /// Loads the fallback faces remembered from earlier runs in the cache
    /// file `cache` for `config`'s families ([`crate::remember`]: checked
    /// against the files on disk and, on Linux, fontconfig's list of
    /// installed fonts). Start it with the full discovery, after the first
    /// frame; the file is read on the job's thread. The result is a
    /// targeted one (it counts against the extra-face budget) that answers
    /// no request. Elsewhere than Linux it finds nothing. Never blocks.
    pub fn spawn_remembered(config: &FontConfig, cache: PathBuf) -> Self {
        let families = config.families.clone();
        Self::start(move || {
            let mut result = DiscoveryResult {
                targeted: true,
                ..DiscoveryResult::default()
            };
            result.loaded.fallbacks = crate::remember::remembered(&cache, &families);
            Ok(result)
        })
    }

    fn start(job: impl FnOnce() -> Result<DiscoveryResult, TextError> + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let notify = Arc::new(Mutex::new(Notify::default()));
        let theirs = notify.clone();
        let spawned = std::thread::Builder::new()
            .name("font-discovery".into())
            .spawn(move || {
                let _ = tx.send(job());
                // After the send, so a woken caller finds the result.
                let then = theirs.lock().ok().and_then(|mut n| {
                    n.done = true;
                    n.then.take()
                });
                if let Some(f) = then {
                    f();
                }
            });
        match spawned {
            Ok(_) => Self {
                rx: Some(rx),
                notify,
            },
            Err(e) => {
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(Err(TextError::Discovery(format!("thread: {e}"))));
                if let Ok(mut n) = notify.lock() {
                    n.done = true;
                }
                Self {
                    rx: Some(rx),
                    notify,
                }
            }
        }
    }

    /// Calls `f` (on the job's thread, or here when the job has already
    /// finished) once the result is ready to take, so the caller can wake
    /// its UI thread instead of polling. Replaces an earlier `f` not yet
    /// called.
    pub fn notify_when_done(&mut self, f: impl FnOnce() + Send + 'static) {
        let now = match self.notify.lock() {
            Ok(mut n) if !n.done => {
                n.then = Some(Box::new(f));
                None
            }
            _ => Some(f),
        };
        if let Some(f) = now {
            f();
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

/// A collection of `files` only, and what was registered from them.
fn register_files(files: &[PathBuf]) -> Result<(Collection, Files), TextError> {
    let mut coll = Collection::new(CollectionOptions {
        shared: false,
        system_fonts: false,
    });
    let mut known = Files::default();
    for path in files {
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
    Ok((coll, known))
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

/// The ISO 15924 script of `text`, as the shaper guesses it.
fn script_of(text: &str) -> Option<Script> {
    let mut buffer = harfrust::Buffer::default();
    for c in text.chars() {
        buffer.push(u32::from(c), 0);
    }
    buffer.guess_segment_properties();
    buffer
        .script()
        .map(|s| Script::from_bytes(s.tag().to_be_bytes()))
}

/// The targeted search behind [`Discovery::spawn_fallback`]. `system`:
/// also search the installed faces by code point (not for file-only
/// collections, whose every face is already a candidate).
fn discover_fallback(
    request: &FallbackRequest,
    mut coll: Collection,
    files: &Files,
    locale: Option<&Language>,
    system: bool,
) -> DiscoveryResult {
    let mut result = DiscoveryResult {
        targeted: true,
        answered: request.clusters.clone(),
        ..DiscoveryResult::default()
    };
    let mut wanted: Vec<&str> = request.clusters.iter().map(String::as_str).collect();
    // With the system's fonts, private-use clusters go straight to the
    // search by code point (no script finds them).
    let by_script = !system || wanted.iter().any(|t| !private_use_only(t));
    let mut candidates: Vec<(Location, String)> = Vec::new();
    for family in &files.order {
        push_family(&mut coll, files, *family, &mut candidates);
    }
    let mut keys: Vec<FallbackKey> = Vec::new();
    for text in wanted.iter().filter(|_| by_script) {
        if let Some(script) = script_of(text) {
            let key = FallbackKey::new(script, locale);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    if by_script {
        keys.push(FallbackKey::new(Script::from_bytes(*b"Zsym"), locale));
    }
    for key in keys {
        let ids: Vec<_> = coll.fallback_families(key).take(4).collect();
        for id in ids {
            push_family(&mut coll, files, id, &mut candidates);
        }
    }
    for generic in [
        GenericFamily::Emoji,
        GenericFamily::SansSerif,
        GenericFamily::Monospace,
    ]
    .into_iter()
    .filter(|_| by_script)
    {
        let ids: Vec<_> = coll.generic_families(generic).take(2).collect();
        for id in ids {
            push_family(&mut coll, files, id, &mut candidates);
        }
    }
    let mut seen = request.exclude.clone();
    let mut opened = 0;
    for (loc, family) in candidates {
        if wanted.is_empty()
            || result.loaded.fallbacks.len() >= request.max_faces
            || opened >= MAX_CANDIDATES
        {
            break;
        }
        if seen.contains(&loc) {
            continue;
        }
        seen.push(loc.clone());
        opened += 1;
        let Some((record, face)) = open(&loc, &family) else {
            continue;
        };
        let before = wanted.len();
        wanted.retain(|t| !face.covers(t));
        if wanted.len() < before {
            result.loaded.fallbacks.push((record, face));
        }
    }
    if system && !wanted.is_empty() && result.loaded.fallbacks.len() < request.max_faces {
        by_code_point(request, &mut coll, &mut wanted, &mut seen, &mut result);
    }
    result
}

/// The second stage of a targeted search: for each code point of the
/// clusters still missing, the installed faces that cover it, best ranked
/// first; of the first few, the first whose glyph fits one cell, else the
/// first that covers it.
fn by_code_point(
    request: &FallbackRequest,
    coll: &mut Collection,
    wanted: &mut Vec<&str>,
    seen: &mut Vec<Location>,
    result: &mut DiscoveryResult,
) {
    let mut chars = Vec::new();
    for text in wanted.iter() {
        coverage::needed(text, &mut chars);
    }
    chars.truncate(MAX_CODE_POINTS);
    let lists = coverage::candidates(&chars, &request.families, coll);
    let mut opened = 0;
    for (&c, list) in chars.iter().zip(lists) {
        if wanted.is_empty()
            || result.loaded.fallbacks.len() >= request.max_faces
            || opened >= MAX_CODE_POINT_OPENS
        {
            break;
        }
        if !wanted.iter().any(|t| t.contains(c)) {
            continue;
        }
        let mut first = None;
        let mut chosen = None;
        let mut tried = 0;
        for cand in list.iter() {
            if opened >= MAX_CODE_POINT_OPENS || tried >= MAX_OPEN_PER_CHAR {
                break;
            }
            if seen.contains(&cand.loc) {
                continue;
            }
            opened += 1;
            tried += 1;
            let Some((record, face)) = open(&cand.loc, &cand.family) else {
                continue;
            };
            if face.glyph(c).is_none() {
                continue;
            }
            if coverage::fits_one_cell(&face, c) {
                chosen = Some((cand.loc.clone(), record, face));
                break;
            }
            if first.is_none() {
                first = Some((cand.loc.clone(), record, face));
            }
        }
        if let Some((loc, record, face)) = chosen.or(first) {
            seen.push(loc);
            wanted.retain(|t| !face.covers(t));
            result.loaded.fallbacks.push((record, face));
        }
    }
}
