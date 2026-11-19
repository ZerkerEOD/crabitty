//! The font system: loaded faces, metrics, shaping and rasterisation.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use harfrust::{Buffer, Direction, Feature, ShapeOptions, ShapePlan, ShaperFont};
use skrifa::instance::Size;
use skrifa::outline::{Engine, HintingInstance, HintingOptions, SmoothMode, Target};
use skrifa::{GlyphId, MetadataProvider, Tag};

use crate::discovery::{FallbackRequest, MAX_EXTRA_FACES, private_use_only};
use crate::loaded::{Face, is_default_ignorable};
use crate::metrics::{cell_metrics, ppem_for};
use crate::remember::{self, Entry, LearnedFallbacks};
use crate::{
    CellMetrics, DiscoveryResult, FaceId, FaceRecord, FaceSet, FaceStyle, FontConfig, GlyphFlags,
    GlyphKey, Hinting, RasterizedGlyph, Scale, ShapeCluster, ShapeRow, ShapedGlyph, TextError,
    builtin, colr, draw, resolve,
};

/// Loaded faces at one size and scale. Owned by the renderer on the UI
/// thread; not shared between threads.
///
/// Every change that can alter a glyph's pixels or the cell metrics bumps
/// [`FontSystem::generation`]; the renderer then drops its glyph and row
/// caches and resets the atlas.
#[derive(Debug)]
pub struct FontSystem {
    metrics: CellMetrics,
    generation: u64,
    faces: FaceSet,
    state: State,
}

/// One loaded face and where it came from.
#[derive(Debug)]
struct Slot {
    face: Face,
    /// The file, for error messages.
    record: Option<FaceRecord>,
}

/// Which face draws a style, and what must be synthesised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StyleFace {
    face: FaceId,
    flags: GlyphFlags,
}

struct State {
    config: FontConfig,
    scale: Scale,
    ppem: f32,
    /// Indexed by `FaceId.0`. Index 0 is the primary regular face.
    slots: Vec<Slot>,
    /// Regular, bold, italic, bold italic.
    styles: [StyleFace; 4],
    /// Fallback faces in preference order.
    fallbacks: Vec<FaceId>,
    /// Cluster text and style → face and synthesis flags.
    cluster_faces: HashMap<(String, FaceStyle), StyleFace>,
    /// Hinting instances per face at the current size (`None`: unhinted).
    hinters: HashMap<u16, Option<HintingInstance>>,
    plans: HashMap<(u16, [u8; 4]), ShapePlan>,
    features: Vec<Feature>,
    buffer: Option<Buffer>,
    /// Targeted fallback discovery (daily-driver spec 14.3).
    fallback: FallbackQueue,
}

/// Clusters waiting for a targeted fallback search.
///
/// With [`FontSystem::expect_discovery`] a queued cluster is *waiting*
/// until a search answers it: it draws nothing (blank cells) instead of
/// the replacement box, which appears only once the search found no face.
/// Every way out of waiting is explicit: an answer
/// ([`FontSystem::install_discovery`]), a face that covers it, a failed
/// search ([`FontSystem::fallback_failed`]), the face budget spent, or
/// [`FontSystem::expect_discovery`]`(false)`.
#[derive(Debug, Default)]
struct FallbackQueue {
    /// Discovery was installed: from now on a missing cluster is queued.
    armed: bool,
    /// The caller runs discovery and targeted searches and reports their
    /// end: waiting clusters draw blank.
    blank_pending: bool,
    /// The full discovery is expected and not installed yet: missing
    /// clusters are queued already, and private-use ones requested.
    discovering: bool,
    /// Queued clusters, oldest first.
    pending: Vec<String>,
    /// Clusters of the request in flight (`blank_pending` only).
    in_flight: Vec<String>,
    /// Pending and in-flight clusters that draw blank (`blank_pending`
    /// only).
    waiting: HashSet<String>,
    /// Every cluster ever queued (deduplication).
    asked: HashSet<String>,
    /// Start of the current rate window and clusters requested in it.
    window: Option<Instant>,
    in_window: usize,
    /// Faces added by targeted results, and which.
    extra_faces: usize,
    extra_ids: Vec<FaceId>,
    /// Code points a fallback face drew for a waiting cluster, to remember
    /// across runs ([`FontSystem::take_learned_fallbacks`]).
    learned: Vec<Entry>,
}

/// Distinct clusters requested per second at most (spec 14.3).
const FALLBACK_CLUSTERS_PER_SECOND: usize = 64;
/// Clusters remembered for deduplication; beyond this nothing more is
/// queued (bounds memory against output that prints endless distinct
/// unknown clusters).
const MAX_ASKED: usize = 4096;
/// Clusters waiting at most.
const MAX_PENDING: usize = 256;

impl FallbackQueue {
    fn queue(&mut self, text: &str) {
        if !(self.armed || self.discovering)
            || self.extra_faces >= MAX_EXTRA_FACES
            || self.pending.len() >= MAX_PENDING
            || self.asked.len() >= MAX_ASKED
            || self.asked.contains(text)
        {
            return;
        }
        self.asked.insert(text.to_owned());
        self.pending.push(text.to_owned());
        if self.blank_pending {
            self.waiting.insert(text.to_owned());
        }
    }

    /// Whether a request may go out now: something is queued that may be
    /// asked for (before the full discovery, private-use clusters only),
    /// the face budget is not spent and the rate window has room.
    fn ready(&self, now: Instant) -> bool {
        let askable = if self.armed {
            !self.pending.is_empty()
        } else {
            self.discovering && self.pending.iter().any(|t| private_use_only(t))
        };
        let window_open = self.window.is_none_or(|start| {
            now.saturating_duration_since(start) >= Duration::from_secs(1)
                || self.in_window < FALLBACK_CLUSTERS_PER_SECOND
        });
        askable && self.extra_faces < MAX_EXTRA_FACES && window_open
    }

    /// Stops waiting for `text`; whether it was waiting.
    fn unwait(&mut self, text: &str) -> bool {
        self.pending.retain(|t| t != text);
        self.waiting.remove(text)
    }

    /// Drops every queued cluster (the face budget is spent); whether one
    /// was waiting.
    fn drop_pending(&mut self) -> bool {
        let mut any = false;
        for t in std::mem::take(&mut self.pending) {
            any |= self.waiting.remove(&t);
        }
        any
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("config", &self.config)
            .field("scale", &self.scale)
            .field("ppem", &self.ppem)
            .field("slots", &self.slots)
            .field("styles", &self.styles)
            .field("fallbacks", &self.fallbacks)
            .finish_non_exhaustive()
    }
}

fn style_index(style: FaceStyle) -> usize {
    match style {
        FaceStyle::Regular => 0,
        FaceStyle::Bold => 1,
        FaceStyle::Italic => 2,
        FaceStyle::BoldItalic => 3,
    }
}

/// Synthesis flags for `style` when drawn with a regular face.
fn synthetic(style: FaceStyle) -> GlyphFlags {
    match style {
        FaceStyle::Regular => GlyphFlags::NONE,
        FaceStyle::Bold => GlyphFlags::EMBOLDEN,
        FaceStyle::Italic => GlyphFlags::SLANT,
        FaceStyle::BoldItalic => GlyphFlags(GlyphFlags::EMBOLDEN.0 | GlyphFlags::SLANT.0),
    }
}

/// The OpenType features for every run (spec 6.4).
fn features(config: &FontConfig) -> Vec<Feature> {
    let mut out = Vec::new();
    if !config.ligatures {
        for tag in [b"calt", b"liga", b"dlig"] {
            out.push(Feature::new(Tag::new(tag), 0, ..));
        }
    }
    for f in &config.features {
        out.push(Feature::new(Tag::new(&f.tag), f.value, ..));
    }
    out
}

impl FontSystem {
    /// Loads the primary face only (spec 5.2: nothing else before the first
    /// frame).
    ///
    /// `primary` is the face recorded in the startup cache. When it is
    /// `None`, or its file no longer matches the record (size or mtime), the
    /// first family in `config` is looked up in fontique's system
    /// collection, which enumerates the installed fonts when it is built
    /// (renderer spec 6.2 step 2: a cost accepted on a startup-cache miss),
    /// and then the platform's default monospace face is tried.
    ///
    /// A record is also ignored when its `family` is not the first
    /// configured family (the configuration changed since it was written).
    pub fn new(
        config: &FontConfig,
        scale: Scale,
        primary: Option<&FaceRecord>,
    ) -> Result<Self, TextError> {
        let (face, record) = load_primary(config, primary)?;
        let state = State::new(config.clone(), scale, face, record.clone());
        let metrics = state.metrics();
        Ok(Self {
            metrics,
            generation: 1,
            faces: FaceSet {
                regular: Some(record),
                ..FaceSet::default()
            },
            state,
        })
    }

    /// Cell and decoration geometry.
    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    /// Bumped whenever cached glyphs or rows become invalid.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The faces in use, for the startup cache.
    pub fn faces(&self) -> &FaceSet {
        &self.faces
    }

    /// Changes the scale (HiDPI move, fractional scale change). Returns the
    /// new metrics; bumps the generation if anything changed.
    pub fn set_scale(&mut self, scale: Scale) -> CellMetrics {
        let scale = scale.sanitized();
        if scale != self.state.scale {
            self.state.scale = scale;
            self.state.resized();
            self.metrics = self.state.metrics();
            self.generation += 1;
        }
        self.metrics
    }

    /// Applies a new `[font]` configuration (live apply scope). On error the
    /// previous faces stay in use.
    ///
    /// When the first family changes, the primary face is resolved again
    /// (one family lookup) and the discovered styles and fallbacks are
    /// dropped; the caller starts a new [`Discovery`](crate::Discovery).
    pub fn set_config(&mut self, config: &FontConfig) -> Result<CellMetrics, TextError> {
        if *config == self.state.config {
            return Ok(self.metrics);
        }
        if config.families.first() != self.state.config.families.first() {
            let (face, record) = load_primary(config, None)?;
            let expect = self.state.fallback.blank_pending;
            self.state = State::new(config.clone(), self.state.scale, face, record.clone());
            // The caller starts a new discovery for the new family.
            self.expect_discovery(expect);
            self.faces = FaceSet {
                regular: Some(record),
                ..FaceSet::default()
            };
        } else {
            self.state.config = config.clone();
            self.state.features = features(config);
            self.state.resized();
        }
        self.metrics = self.state.metrics();
        self.generation += 1;
        Ok(self.metrics)
    }

    /// Installs background discovery results. Returns `true` if rows shaped
    /// earlier may now resolve differently (real bold or italic faces, or a
    /// fallback for a previously missing cluster); the renderer then
    /// invalidates its row cache.
    ///
    /// Face ids already handed out stay valid, so cached glyphs need no
    /// reset and the generation is unchanged.
    pub fn install_discovery(&mut self, result: DiscoveryResult) -> bool {
        let DiscoveryResult {
            faces,
            loaded,
            targeted,
            answered,
        } = result;
        let st = &mut self.state;
        if !targeted {
            st.fallback.armed = true;
            st.fallback.discovering = false;
        }
        let mut budget = if targeted {
            MAX_EXTRA_FACES.saturating_sub(st.fallback.extra_faces)
        } else {
            usize::MAX
        };
        let before = (st.styles, st.fallbacks.clone());
        let mut adopt = |face: Option<Face>, record: &Option<FaceRecord>| {
            let (face, record) = (face?, record.clone()?);
            Some(
                st.find(&record)
                    .unwrap_or_else(|| st.push(face, Some(record))),
            )
        };
        let bold = adopt(loaded.bold, &faces.bold);
        let italic = adopt(loaded.italic, &faces.italic);
        let bold_italic = adopt(loaded.bold_italic, &faces.bold_italic);
        let style = |face, flags| StyleFace { face, flags };
        if let Some(b) = bold {
            st.styles[1] = style(b, GlyphFlags::NONE);
            self.faces.bold = faces.bold;
        }
        if let Some(i) = italic {
            st.styles[2] = style(i, GlyphFlags::NONE);
            self.faces.italic = faces.italic;
        }
        if let Some(bi) = bold_italic {
            st.styles[3] = style(bi, GlyphFlags::NONE);
            self.faces.bold_italic = faces.bold_italic;
        } else if let Some(b) = bold {
            st.styles[3] = style(b, GlyphFlags::SLANT);
        } else if let Some(i) = italic {
            st.styles[3] = style(i, GlyphFlags::EMBOLDEN);
        }
        // The full discovery's chain goes before faces found by targeted
        // searches (they were added only for what the chain lacks), so a
        // start with remembered faces resolves like one without.
        let mut chain = Vec::new();
        for (record, face) in loaded.fallbacks {
            if let Some(id) = st.find(&record) {
                if !targeted && st.fallbacks.contains(&id) && !chain.contains(&id) {
                    // Part of the chain now: no longer an extra face.
                    if let Some(i) = st.fallback.extra_ids.iter().position(|x| *x == id) {
                        st.fallback.extra_ids.remove(i);
                        st.fallback.extra_faces -= 1;
                    }
                    chain.push(id);
                }
                continue;
            }
            if st.slots.len() >= usize::from(FaceId::MISSING.0) || budget == 0 {
                break;
            }
            budget -= 1;
            let id = st.push(face, Some(record));
            if targeted {
                st.fallback.extra_faces += 1;
                st.fallback.extra_ids.push(id);
                st.fallbacks.push(id);
            } else {
                chain.push(id);
            }
        }
        if !targeted {
            let rest: Vec<FaceId> = st
                .fallbacks
                .iter()
                .copied()
                .filter(|id| !chain.contains(id))
                .collect();
            chain.extend(rest);
            st.fallbacks = chain;
        }
        let changed = before != (st.styles, st.fallbacks.clone());
        if changed {
            st.cluster_faces.clear();
        }
        let settled = st.settle(&answered, changed);
        changed || settled
    }

    /// Targeted font-fallback discovery (daily-driver spec 14.3): the
    /// clusters that drew the replacement box since discovery was installed,
    /// as a request for [`Discovery::spawn_fallback`](crate::Discovery::spawn_fallback).
    ///
    /// Shaping queues every cluster no loaded face covers, once per font
    /// system (deduplicated), after
    /// [`install_discovery`](Self::install_discovery) installed a full
    /// discovery or, with [`expect_discovery`](Self::expect_discovery),
    /// from the start. Before the full discovery is installed only
    /// clusters of private-use code points are requested (no script finds
    /// them, so the full discovery would not either); the rest wait for it.
    /// The caller starts searches only after the first frame. At most 64
    /// distinct clusters are requested per second of `now`; the rest wait
    /// for the next call ([`fallback_ready`](Self::fallback_ready) says
    /// when to call). `None` when nothing is waiting, the rate window is
    /// spent, or the 16 extra faces this font system may load are loaded.
    ///
    /// The caller runs the request, installs the result with
    /// `install_discovery`, and re-shapes rows when that returns `true`
    /// (`Renderer::invalidate_rows`).
    pub fn request_fallback(&mut self, now: Instant) -> Option<FallbackRequest> {
        let st = &mut self.state;
        let q = &mut st.fallback;
        if !(q.armed || q.discovering) || q.pending.is_empty() {
            return None;
        }
        if q.extra_faces >= MAX_EXTRA_FACES {
            q.drop_pending();
            return None;
        }
        let fresh = q
            .window
            .is_none_or(|start| now.saturating_duration_since(start) >= Duration::from_secs(1));
        if fresh {
            q.window = Some(now);
            q.in_window = 0;
        }
        let n = FALLBACK_CLUSTERS_PER_SECOND
            .saturating_sub(q.in_window)
            .min(q.pending.len());
        if n == 0 {
            return None;
        }
        let clusters: Vec<String> = if q.armed {
            q.pending.drain(..n).collect()
        } else {
            // Before the full discovery, which may cover them, only
            // private-use clusters: no script finds them.
            let mut taken = Vec::new();
            q.pending.retain(|t| {
                if taken.len() < n && private_use_only(t) {
                    taken.push(t.clone());
                    false
                } else {
                    true
                }
            });
            taken
        };
        if clusters.is_empty() {
            return None;
        }
        q.in_window += clusters.len();
        if q.blank_pending {
            q.in_flight.extend(clusters.iter().cloned());
        }
        let max_faces = MAX_EXTRA_FACES - q.extra_faces;
        let exclude = st
            .slots
            .iter()
            .filter_map(|s| s.record.as_ref().map(|r| (r.path.clone(), r.index)))
            .collect();
        Some(FallbackRequest {
            clusters,
            exclude,
            max_faces,
            families: st.config.families.clone(),
        })
    }

    #[cfg(test)]
    pub(crate) fn spend_fallback_budget_for_test(&mut self) {
        self.state.fallback.extra_faces = MAX_EXTRA_FACES;
    }

    /// Whether [`request_fallback`](Self::request_fallback) would return a
    /// request at `now`. A caller checks it after drawing a frame, so the
    /// clusters that frame queued are asked for at once.
    pub fn fallback_ready(&self, now: Instant) -> bool {
        self.state.fallback.ready(now)
    }

    /// Declares that the caller runs the full discovery and targeted
    /// fallback searches for this font system and reports how they end
    /// (`true`), or no longer does (`false`). While on, a cluster no loaded
    /// face covers draws nothing (blank cells, its width kept) as long as a
    /// search for it is queued or running, and the replacement box only
    /// once the search found no face (daily-driver spec 14.3); missing
    /// clusters are queued from the start, before the full discovery. The
    /// caller must then report every end: [`install_discovery`]
    /// (Self::install_discovery) for results, [`discovery_failed`]
    /// (Self::discovery_failed) and [`fallback_failed`]
    /// (Self::fallback_failed) for jobs that ended without one.
    ///
    /// Returns `true` when clusters stopped waiting (`false` only), so rows
    /// must be re-shaped.
    pub fn expect_discovery(&mut self, on: bool) -> bool {
        let q = &mut self.state.fallback;
        q.blank_pending = on;
        if on {
            q.discovering = !q.armed;
            return false;
        }
        q.discovering = false;
        q.in_flight.clear();
        let any = !q.waiting.is_empty();
        q.waiting.clear();
        any
    }

    /// The full discovery ended without a result (thread gone, error) or
    /// is overdue: stop waiting for it. Targeted searches take over: the
    /// queue is served from now on, so what was waiting for the discovery
    /// waits for a search instead.
    pub fn discovery_failed(&mut self) {
        let q = &mut self.state.fallback;
        q.discovering = false;
        q.armed = true;
    }

    /// The targeted search in flight ended without a result (thread gone,
    /// error, overdue): its clusters draw the replacement box. Returns
    /// `true` when rows must be re-shaped.
    pub fn fallback_failed(&mut self) -> bool {
        let q = &mut self.state.fallback;
        let mut any = false;
        for t in std::mem::take(&mut q.in_flight) {
            any |= q.waiting.remove(&t);
        }
        any
    }

    /// The code points that fallback faces drew for clusters waiting for a
    /// search since the last call, to remember for the next start
    /// ([`LearnedFallbacks::store_in_background`]); `None` when there are
    /// none.
    pub fn take_learned_fallbacks(&mut self) -> Option<LearnedFallbacks> {
        let entries = std::mem::take(&mut self.state.fallback.learned);
        (!entries.is_empty()).then(|| LearnedFallbacks {
            families: self.state.config.families.clone(),
            entries,
        })
    }

    /// Shapes one row. Appends glyphs in column order to `out`. Clusters no
    /// loaded face covers produce a [`FaceId::MISSING`](crate::FaceId::MISSING)
    /// glyph until a fallback is installed, or, while a fallback search for
    /// them is queued or running ([`expect_discovery`](Self::expect_discovery)),
    /// no glyph at all. Builtin code points produce
    /// [`FaceId::BUILTIN`](crate::FaceId::BUILTIN) glyphs when enabled.
    ///
    /// Runs end at every face or style change, at every gap between
    /// clusters, and immediately before every column in
    /// [`ShapeRow::breaks`].
    ///
    /// A cluster of one private-use code point (icon fonts) drawn by one
    /// glyph gets [`GlyphFlags::FIT`]: the glyph is shrunk to its cell, or
    /// to two cells ([`GlyphFlags::WIDE`]) when the next cell is blank (no
    /// cluster, or a space) and exists: in the row's last column
    /// ([`ShapeRow::cols`]) it fits one cell. The engine gives such code
    /// points one cell; an icon followed by a space may use the space too,
    /// as programs that print icons expect (the renderer's overflow rule
    /// lets it draw there).
    pub fn shape_row(&mut self, row: &ShapeRow<'_>, out: &mut Vec<ShapedGlyph>) {
        let start = out.len();
        self.shape_row_glyphs(row, out);
        mark_private_use(row, &mut out[start..]);
    }

    fn shape_row_glyphs(&mut self, row: &ShapeRow<'_>, out: &mut Vec<ShapedGlyph>) {
        let st = &mut self.state;
        let cw64 = i32::from(self.metrics.cell_width) * 64;
        let mut run: Vec<ShapeCluster<'_>> = Vec::new();
        let mut run_face: Option<StyleFace> = None;
        for cluster in row.clusters {
            let wide_flag = if cluster.width >= 2 {
                GlyphFlags::WIDE
            } else {
                GlyphFlags::NONE
            };
            if st.config.builtin_box_drawing
                && let Some(c) = single_builtin(cluster.text)
            {
                st.flush(&mut run, run_face, cw64, out);
                out.push(ShapedGlyph {
                    col: cluster.col,
                    cells: u16::from(cluster.width.max(1)),
                    key: GlyphKey {
                        face: FaceId::BUILTIN,
                        glyph: u32::from(c),
                        flags: wide_flag,
                    },
                    offset_x64: (0, 0),
                });
                continue;
            }
            let Some(assigned) = st.face_for(cluster.text, cluster.style) else {
                st.flush(&mut run, run_face, cw64, out);
                if st.fallback.waiting.contains(cluster.text) {
                    // A search for it is queued or running: blank, not the
                    // box (spec 14.3).
                    continue;
                }
                out.push(ShapedGlyph {
                    col: cluster.col,
                    cells: u16::from(cluster.width.max(1)),
                    key: GlyphKey {
                        face: FaceId::MISSING,
                        glyph: 0,
                        flags: wide_flag,
                    },
                    offset_x64: (0, 0),
                });
                continue;
            };
            let continues = match (run.last(), run_face) {
                (Some(prev), Some(f)) => {
                    f.face == assigned.face
                        && f.flags == assigned.flags
                        && prev.col.checked_add(u16::from(prev.width.max(1))) == Some(cluster.col)
                        && row.breaks.binary_search(&cluster.col).is_err()
                }
                _ => false,
            };
            if !continues {
                st.flush(&mut run, run_face, cw64, out);
            }
            run_face = Some(assigned);
            run.push(*cluster);
        }
        st.flush(&mut run, run_face, cw64, out);
    }

    /// Rasterises a glyph at the current size and scale. `Ok(None)` means
    /// the glyph has no pixels (a space).
    pub fn rasterize(&mut self, key: GlyphKey) -> Result<Option<RasterizedGlyph>, TextError> {
        let wide = key.flags.contains(GlyphFlags::WIDE);
        match key.face {
            FaceId::BUILTIN => {
                let c = char::from_u32(key.glyph).filter(|c| builtin::is_builtin(*c));
                return match c {
                    Some(c) => Ok(builtin::rasterize(c, &self.metrics, wide)),
                    None => Err(TextError::InvalidFont {
                        path: Default::default(),
                        reason: format!("U+{:04X} is not a builtin glyph", key.glyph),
                    }),
                };
            }
            FaceId::MISSING => return Ok(Some(builtin::replacement_box(&self.metrics, wide))),
            _ => {}
        }
        let st = &mut self.state;
        let index = usize::from(key.face.0);
        let Some(slot) = st.slots.get(index) else {
            return Err(TextError::InvalidFont {
                path: Default::default(),
                reason: format!("unknown face {}", key.face.0),
            });
        };
        let fail = |reason: String| TextError::InvalidFont {
            path: slot
                .record
                .as_ref()
                .map(|r| r.path.clone())
                .unwrap_or_default(),
            reason,
        };
        let face = &slot.face;
        let glyph = GlyphId::new(key.glyph);
        let ppem = st.ppem;
        if face.has_colr
            && let Some(Ok(g)) = colr::paint(face, glyph, ppem)
        {
            return Ok(g);
        }
        if face.has_bitmaps {
            match draw::bitmap(face, glyph, ppem) {
                Some(Ok(g)) => return Ok(g),
                Some(Err(e)) if face.font_ref().outline_glyphs().get(glyph).is_none() => {
                    return Err(fail(e));
                }
                _ => {}
            }
        }
        st.prepare_hinter(key.face);
        let hinting = st.hinters.get(&key.face.0).and_then(Option::as_ref);
        let slot = &st.slots[index];
        let embolden = key.flags.contains(GlyphFlags::EMBOLDEN);
        let slant = key.flags.contains(GlyphFlags::SLANT);
        let fail = |reason: String| TextError::InvalidFont {
            path: slot
                .record
                .as_ref()
                .map(|r| r.path.clone())
                .unwrap_or_default(),
            reason,
        };
        let drawn =
            draw::outline(&slot.face, glyph, ppem, hinting, embolden, slant).map_err(fail)?;
        if !key.flags.contains(GlyphFlags::FIT) {
            return Ok(drawn);
        }
        let Some(g) = drawn else {
            return Ok(None);
        };
        let cells = if key.flags.contains(GlyphFlags::WIDE) {
            2
        } else {
            1
        };
        let room = i32::from(self.metrics.cell_width) * cells;
        // A glyph that fits keeps its own placement; the outline's bounds
        // are only known after drawing, so a wider one is drawn again,
        // unhinted, at the size that fits, and centred in its cells about
        // the cell's vertical centre.
        if i32::from(g.width) <= room || room <= 0 {
            return Ok(Some(g));
        }
        let s = room as f32 / f32::from(g.width);
        let Some(mut small) =
            draw::outline(&slot.face, glyph, ppem * s, None, embolden, slant).map_err(fail)?
        else {
            return Ok(Some(g));
        };
        let centre = f32::from(self.metrics.baseline) - f32::from(self.metrics.cell_height) / 2.0;
        let glyph_mid = f32::from(g.top) - f32::from(g.height) / 2.0;
        let mid = centre + (glyph_mid - centre) * s;
        small.top = (mid + f32::from(small.height) / 2.0).round() as i16;
        small.left = ((room - i32::from(small.width)) / 2) as i16;
        Ok(Some(small))
    }
}

/// Sets [`GlyphFlags::FIT`] (and [`GlyphFlags::WIDE`] for two cells) on
/// the glyphs of single private-use clusters drawn by one glyph from a font.
fn mark_private_use(row: &ShapeRow<'_>, glyphs: &mut [ShapedGlyph]) {
    let cluster_at = |col: u16| {
        row.clusters
            .binary_search_by_key(&col, |c| c.col)
            .ok()
            .map(|i| &row.clusters[i])
    };
    for i in 0..glyphs.len() {
        let g = glyphs[i];
        // Wide clusters are already centred in their two cells.
        if matches!(g.key.face, FaceId::BUILTIN | FaceId::MISSING) || g.cells != 1 {
            continue;
        }
        // Glyphs come in column order: another glyph of the same cluster
        // (a mark) is a neighbour.
        let shared = (i > 0 && glyphs[i - 1].col == g.col)
            || glyphs.get(i + 1).is_some_and(|n| n.col == g.col);
        if shared {
            continue;
        }
        let Some(cluster) = cluster_at(g.col) else {
            continue;
        };
        let mut chars = cluster
            .text
            .chars()
            .filter(|c| !crate::loaded::is_default_ignorable(*c));
        let (Some(c), None) = (chars.next(), chars.next()) else {
            continue;
        };
        if !crate::coverage::is_private_use(c) {
            continue;
        }
        if cluster.width > 1 {
            continue;
        }
        let next = u32::from(g.col) + 1;
        let next_blank =
            next < u32::from(row.cols) && cluster_at(g.col + 1).is_none_or(|n| n.text == " ");
        let mut flags = g.key.flags.0 | GlyphFlags::FIT.0;
        if next_blank {
            flags |= GlyphFlags::WIDE.0;
        }
        glyphs[i].key.flags = GlyphFlags(flags);
    }
}

/// The one builtin code point a cluster consists of, if any.
fn single_builtin(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let c = chars.next()?;
    (chars.next().is_none() && builtin::is_builtin(c)).then_some(c)
}

/// Spec 6.2 steps 1 to 3.
fn load_primary(
    config: &FontConfig,
    cached: Option<&FaceRecord>,
) -> Result<(Face, FaceRecord), TextError> {
    let requested = config.families.first().map(String::as_str).unwrap_or("");
    if let Some(record) = cached
        && record.family == requested
        && record.is_current()
        && let Ok(face) = Face::open(&record.path, record.index)
    {
        return Ok((face, record.clone()));
    }
    let (path, index) = resolve::primary(config.families.first().map(String::as_str))
        .ok_or(TextError::NoUsableFace)?;
    let face = Face::open(&path, index)?;
    let record =
        FaceRecord::from_path(&path, index, requested).map_err(|source| TextError::Io {
            path: path.clone(),
            source,
        })?;
    Ok((face, record))
}

impl State {
    fn new(config: FontConfig, scale: Scale, primary: Face, record: FaceRecord) -> Self {
        let scale = scale.sanitized();
        let ppem = ppem_for(config.size_pt, scale);
        let regular = StyleFace {
            face: FaceId::PRIMARY,
            flags: GlyphFlags::NONE,
        };
        let mut st = Self {
            features: features(&config),
            config,
            scale,
            ppem,
            slots: Vec::new(),
            styles: [regular; 4],
            fallbacks: Vec::new(),
            cluster_faces: HashMap::new(),
            hinters: HashMap::new(),
            plans: HashMap::new(),
            buffer: None,
            fallback: FallbackQueue::default(),
        };
        // Spec 6.5: a variable primary face draws bold at wght 700.
        let bold = primary.with_weight(700.0);
        st.push(primary, Some(record));
        st.styles[2].flags = GlyphFlags::SLANT;
        match bold {
            Some(face) => {
                let id = st.push(face, None);
                st.styles[1] = StyleFace {
                    face: id,
                    flags: GlyphFlags::NONE,
                };
                st.styles[3] = StyleFace {
                    face: id,
                    flags: GlyphFlags::SLANT,
                };
            }
            None => {
                st.styles[1].flags = GlyphFlags::EMBOLDEN;
                st.styles[3].flags = synthetic(FaceStyle::BoldItalic);
            }
        }
        st
    }

    /// After an install: the clusters a search answered stop waiting
    /// (those still uncovered draw the box), everything queued is dropped
    /// when the face budget is spent, and, when faces were added
    /// (`faces_changed`), every waiting cluster a face now covers stops
    /// waiting and its code points are learned. Whether a cluster stopped
    /// waiting.
    fn settle(&mut self, answered: &[String], faces_changed: bool) -> bool {
        let mut any = false;
        if faces_changed && !self.fallback.waiting.is_empty() {
            let mut waiting: Vec<String> = self.fallback.waiting.iter().cloned().collect();
            waiting.sort();
            for t in waiting {
                let Some(f) = self.face_for(&t, FaceStyle::Regular) else {
                    continue;
                };
                any |= self.fallback.unwait(&t);
                if !self.fallbacks.contains(&f.face) {
                    continue;
                }
                let Some(record) = self.slots[usize::from(f.face.0)].record.as_ref() else {
                    continue;
                };
                for c in t.chars().filter(|c| !is_default_ignorable(*c)) {
                    let learned = &mut self.fallback.learned;
                    if learned.len() < remember::MAX_ENTRIES && !learned.iter().any(|e| e.c == c) {
                        learned.push(Entry::of(c, record));
                    }
                }
            }
        }
        let q = &mut self.fallback;
        for t in answered {
            if let Some(i) = q.in_flight.iter().position(|x| x == t) {
                q.in_flight.remove(i);
                any |= q.waiting.remove(t);
            }
        }
        if q.extra_faces >= MAX_EXTRA_FACES {
            any |= q.drop_pending();
        }
        any
    }

    /// The loaded face with the same file and index as `record`.
    fn find(&self, record: &FaceRecord) -> Option<FaceId> {
        self.slots
            .iter()
            .position(|s| {
                s.record
                    .as_ref()
                    .is_some_and(|r| r.path == record.path && r.index == record.index)
            })
            .map(|i| FaceId(i as u16))
    }

    fn push(&mut self, face: Face, record: Option<FaceRecord>) -> FaceId {
        let id = FaceId(self.slots.len() as u16);
        self.slots.push(Slot { face, record });
        id
    }

    fn metrics(&self) -> CellMetrics {
        cell_metrics(&self.slots[0].face, self.ppem)
    }

    /// Size or hinting inputs changed.
    fn resized(&mut self) {
        self.ppem = ppem_for(self.config.size_pt, self.scale);
        self.hinters.clear();
        self.cluster_faces.clear();
    }

    /// Creates the hinting instance for a face at the current size, if the
    /// hinting mode asks for one; read it from `hinters` afterwards.
    fn prepare_hinter(&mut self, id: FaceId) {
        let ppem = self.ppem;
        let mode = match self.config.hinting {
            Hinting::Auto if self.scale.0 >= 2.0 => None,
            Hinting::Auto | Hinting::Light => Some((Engine::Auto(None), SmoothMode::Light)),
            Hinting::Full => Some((Engine::AutoFallback, SmoothMode::Normal)),
            Hinting::None => None,
        };
        let slots = &self.slots;
        self.hinters.entry(id.0).or_insert_with(|| {
            let (engine, smooth) = mode?;
            let face = &slots.get(usize::from(id.0))?.face;
            let font = face.font_ref();
            let outlines = font.outline_glyphs();
            let options = HintingOptions {
                engine,
                target: Target::from(smooth),
            };
            HintingInstance::new(&outlines, Size::new(ppem), face.location(), options).ok()
        });
    }

    /// The face that draws `text` in `style` (spec 6.3 order: the style's
    /// face, the primary face, the fallback chain). `None` when no face
    /// covers it.
    fn face_for(&mut self, text: &str, style: FaceStyle) -> Option<StyleFace> {
        let key = (text.to_string(), style);
        if let Some(hit) = self.cluster_faces.get(&key) {
            return (hit.face != FaceId::MISSING).then_some(*hit);
        }
        let styled = self.styles[style_index(style)];
        let mut candidates = vec![styled];
        if styled.face != FaceId::PRIMARY {
            candidates.push(StyleFace {
                face: FaceId::PRIMARY,
                flags: synthetic(style),
            });
        }
        for &id in &self.fallbacks {
            candidates.push(StyleFace {
                face: id,
                flags: synthetic(style),
            });
        }
        // An emoji presentation selector prefers colour faces.
        let emoji = text.contains('\u{FE0F}');
        let found = candidates
            .iter()
            .filter(|c| !emoji || self.slots[usize::from(c.face.0)].face.is_color())
            .chain(candidates.iter())
            .find(|c| self.slots[usize::from(c.face.0)].face.covers(text))
            .copied()
            .map(|mut c| {
                if self.slots[usize::from(c.face.0)].face.is_color() {
                    // Colour glyphs are not emboldened or slanted.
                    c.flags = GlyphFlags::NONE;
                }
                c
            });
        if found.is_none() {
            self.fallback.queue(text);
        }
        if self.cluster_faces.len() > 8192 {
            self.cluster_faces.clear();
        }
        self.cluster_faces.insert(
            key,
            found.unwrap_or(StyleFace {
                face: FaceId::MISSING,
                flags: GlyphFlags::NONE,
            }),
        );
        found
    }

    /// Shapes the pending run and appends its glyphs.
    fn flush(
        &mut self,
        run: &mut Vec<ShapeCluster<'_>>,
        face: Option<StyleFace>,
        cw64: i32,
        out: &mut Vec<ShapedGlyph>,
    ) {
        if run.is_empty() {
            return;
        }
        let Some(face) = face else {
            run.clear();
            return;
        };
        self.shape_run(run, face, cw64, out);
        run.clear();
    }

    fn shape_run(
        &mut self,
        run: &[ShapeCluster<'_>],
        assigned: StyleFace,
        cw64: i32,
        out: &mut Vec<ShapedGlyph>,
    ) {
        let index = usize::from(assigned.face.0);
        let mut buffer = self.buffer.take().unwrap_or_default();
        buffer.clear();
        for (i, cluster) in run.iter().enumerate() {
            for c in cluster.text.chars() {
                buffer.push(u32::from(c), i as u32);
            }
        }
        buffer.guess_segment_properties();
        // The grid is left to right; bidi reordering is out of scope.
        buffer.set_direction(Direction::LeftToRight);
        let script = buffer.script();
        let script_tag = script.map_or(*b"Zyyy", |s| s.tag().to_be_bytes());
        let face = &self.slots[index].face;
        let plan = self
            .plans
            .entry((assigned.face.0, script_tag))
            .or_insert_with(|| {
                ShapePlan::new(
                    &face.font,
                    Direction::LeftToRight,
                    script,
                    None,
                    &self.features,
                )
            });
        let shaper = ShaperFont::new(&face.font);
        let options = ShapeOptions::new()
            .plan(Some(plan))
            .features(&self.features);
        if harfrust::shape(&shaper, &mut buffer, options).is_err() {
            // Fall back to nominal glyphs, one per cluster.
            for cluster in run {
                let glyph = cluster.text.chars().find_map(|c| face.glyph(c));
                out.push(ShapedGlyph {
                    col: cluster.col,
                    cells: u16::from(cluster.width.max(1)),
                    key: GlyphKey {
                        face: assigned.face,
                        glyph: glyph.map_or(0, |g| g.to_u32()),
                        flags: assigned.flags,
                    },
                    offset_x64: (0, 0),
                });
            }
            self.buffer = Some(buffer);
            return;
        }
        let units64 = self.ppem * 64.0 / f32::from(face.upem);
        let px = |v: i32| (v as f32 * units64).round() as i32;
        let infos = buffer.glyph_infos();
        let positions = buffer.glyph_positions();
        let mut i = 0;
        while i < infos.len() {
            let first = infos[i].cluster as usize;
            let mut j = i;
            while j < infos.len() && infos[j].cluster as usize == first {
                j += 1;
            }
            // The group covers clusters `first .. next`.
            let next = infos
                .get(j)
                .map_or(run.len(), |g| g.cluster as usize)
                .max(first + 1)
                .min(run.len());
            let Some(start) = run.get(first) else {
                break;
            };
            let last = &run[next - 1];
            let cells = last
                .col
                .saturating_add(u16::from(last.width.max(1)))
                .saturating_sub(start.col);
            let advance = positions[i..j]
                .iter()
                .fold(0i32, |a, p| a.saturating_add(px(p.x_advance)));
            // Wide clusters are centred in their two cells (spec 6.4).
            let centre = if next - first == 1 && start.width >= 2 {
                (cw64 * i32::from(start.width)).saturating_sub(advance) / 2
            } else {
                0
            };
            let mut pen = 0i32;
            for k in i..j {
                let (info, pos) = (&infos[k], &positions[k]);
                if info.glyph_id != 0 {
                    out.push(ShapedGlyph {
                        col: start.col,
                        cells: cells.max(1),
                        key: GlyphKey {
                            face: assigned.face,
                            glyph: info.glyph_id,
                            flags: assigned.flags,
                        },
                        offset_x64: (
                            pen.saturating_add(px(pos.x_offset)).saturating_add(centre),
                            px(pos.y_offset).saturating_neg(),
                        ),
                    });
                }
                pen = pen.saturating_add(px(pos.x_advance));
            }
            i = j;
        }
        self.buffer = Some(buffer);
    }
}
