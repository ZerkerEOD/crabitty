//! The terminal font on a phone (mobile spec 13.2): the bundled family is
//! opened straight from the app's font directory (no system enumeration
//! before the first frame); its other styles are discovered from the
//! bundled files after the first frame; glyphs the bundle lacks (CJK,
//! emoji) come from the platform's fonts through fontique when
//! `system_fallback` is on, otherwise only from the bundled files.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crabitty_text::{Discovery, FaceRecord, FontConfig, FontSystem, Scale};

use crate::{FontSetup, SurfaceError};

/// The default size in points (13.2).
pub(crate) const DEFAULT_PT: f32 = 12.0;
/// The smallest size the settings offer (11.7).
pub(crate) const MIN_PT: f32 = 6.0;
/// The largest size the settings offer (11.7).
pub(crate) const MAX_PT: f32 = 32.0;

/// A usable size: non-finite values become the default, the rest is
/// clamped to 6..=32 points.
pub(crate) fn clamp_pt(pt: f32) -> f32 {
    if pt.is_finite() {
        pt.clamp(MIN_PT, MAX_PT)
    } else {
        DEFAULT_PT
    }
}

/// Whether `path` names a font file by its extension.
fn is_font(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"))
}

/// The font files in `dir` (sorted by name) and the one holding the
/// regular face of `family`.
///
/// File names are matched against the family with spaces removed
/// (`Noto Sans Mono` matches `NotoSansMono-Regular.ttf`): first
/// `<Family>-Regular`, then `<Family>`, then any `<Family>-*`. The file is
/// only a hint; the font system still checks the face.
pub(crate) fn bundled(dir: &Path, family: &str) -> Result<(Vec<PathBuf>, PathBuf), SurfaceError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| SurfaceError::Font(format!("{}: {e}", dir.display())))?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_font(p))
        .collect();
    files.sort();
    let compact: String = family.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return Err(SurfaceError::Font("no font family".into()));
    }
    let compact = compact.to_ascii_lowercase();
    let stem = |p: &PathBuf| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default()
    };
    let regular = format!("{compact}-regular");
    let prefix = format!("{compact}-");
    let primary = files
        .iter()
        .find(|p| stem(p) == regular)
        .or_else(|| files.iter().find(|p| stem(p) == compact))
        .or_else(|| files.iter().find(|p| stem(p).starts_with(&prefix)))
        .cloned()
        .ok_or_else(|| SurfaceError::Font(format!("no file for {family} in {}", dir.display())))?;
    Ok((files, primary))
}

/// The `[font]` configuration for a setup.
pub(crate) fn config(setup: &FontSetup) -> FontConfig {
    FontConfig {
        families: vec![setup.family.clone()],
        size_pt: clamp_pt(setup.size_pt),
        ..FontConfig::default()
    }
}

/// Background discovery of one surface's fonts, polled on vsync ticks.
#[derive(Debug)]
pub(crate) struct Fonts {
    config: FontConfig,
    files: Vec<PathBuf>,
    system_fallback: bool,
    styles_started: bool,
    styles: Option<Discovery>,
    fallback: Option<Discovery>,
}

impl Fonts {
    /// Opens the bundled primary face at `scale`.
    pub(crate) fn load(setup: &FontSetup, scale: f32) -> Result<(FontSystem, Self), SurfaceError> {
        let (files, primary) = bundled(&setup.dir, &setup.family)?;
        let record = FaceRecord::from_path(&primary, 0, setup.family.clone())
            .map_err(|e| SurfaceError::Font(format!("{}: {e}", primary.display())))?;
        let config = config(setup);
        let system = FontSystem::new(&config, Scale(scale).sanitized(), Some(&record))
            .map_err(|e| SurfaceError::Font(e.to_string()))?;
        Ok((
            system,
            Self {
                config,
                files,
                system_fallback: setup.system_fallback,
                styles_started: false,
                styles: None,
                fallback: None,
            },
        ))
    }

    /// The current size in points.
    #[cfg(test)]
    pub(crate) fn size_pt(&self) -> f32 {
        self.config.size_pt
    }

    /// Changes the size; returns whether it changed.
    pub(crate) fn set_size(&mut self, system: &mut FontSystem, pt: f32) -> bool {
        let pt = clamp_pt(pt);
        if pt == self.config.size_pt {
            return false;
        }
        let mut next = self.config.clone();
        next.size_pt = pt;
        // The family is unchanged, so this cannot fail on a face lookup.
        if system.set_config(&next).is_err() {
            return false;
        }
        self.config = next;
        true
    }

    /// Advances discovery; returns `true` when shaped rows became invalid
    /// (the caller invalidates the renderer's rows and redraws).
    /// `presented` says whether a first frame is on screen: style
    /// discovery starts only after it (renderer spec 5.2).
    pub(crate) fn poll(&mut self, system: &mut FontSystem, presented: bool, now: Instant) -> bool {
        let mut changed = false;
        if !self.styles_started && presented {
            self.styles_started = true;
            self.styles = Some(Discovery::spawn_from_files(
                &self.config,
                self.files.clone(),
            ));
        }
        if let Some(job) = self.styles.as_mut()
            && let Some(result) = job.try_take()
        {
            self.styles = None;
            if let Ok(r) = result {
                changed |= system.install_discovery(r);
            }
        }
        // Targeted fallback only once the styles are in (the request
        // queue is armed by the first discovery result).
        if !self.styles_started || self.styles.is_some() {
            return changed;
        }
        if let Some(job) = self.fallback.as_mut() {
            if let Some(result) = job.try_take() {
                self.fallback = None;
                if let Ok(r) = result {
                    changed |= system.install_discovery(r);
                }
            }
            return changed;
        }
        if let Some(req) = system.request_fallback(now) {
            self.fallback = Some(if self.system_fallback {
                Discovery::spawn_fallback(req)
            } else {
                Discovery::spawn_fallback_from_files(req, self.files.clone())
            });
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_text::test_fonts;

    fn setup(size_pt: f32) -> FontSetup {
        FontSetup {
            dir: test_fonts::dir(),
            family: "TestMono".into(),
            size_pt,
            system_fallback: false,
        }
    }

    #[test]
    fn sizes_are_clamped() {
        assert_eq!(clamp_pt(12.0), 12.0);
        assert_eq!(clamp_pt(2.0), MIN_PT);
        assert_eq!(clamp_pt(100.0), MAX_PT);
        assert_eq!(clamp_pt(f32::NAN), DEFAULT_PT);
        assert_eq!(clamp_pt(f32::INFINITY), DEFAULT_PT);
    }

    #[test]
    fn the_regular_file_of_the_family_is_chosen() {
        let (files, primary) = bundled(&test_fonts::dir(), "TestMono").expect("bundled");
        assert_eq!(primary.file_name().unwrap(), "TestMono-Regular.ttf");
        assert_eq!(files.len(), test_fonts::FILES.len());
        // Spaces in the family are ignored, case too.
        let (_, p) = bundled(&test_fonts::dir(), "test mono").expect("bundled");
        assert_eq!(p, primary);
        // A family with only another style still finds a file.
        let (_, p) = bundled(&test_fonts::dir(), "TestSbix").expect("bundled");
        assert_eq!(p.file_name().unwrap(), "TestSbix-sbix.ttf");
    }

    #[test]
    fn missing_families_and_directories_are_font_errors() {
        assert!(matches!(
            bundled(&test_fonts::dir(), "Nope"),
            Err(SurfaceError::Font(_))
        ));
        assert!(matches!(
            bundled(&test_fonts::dir(), "  "),
            Err(SurfaceError::Font(_))
        ));
        assert!(matches!(
            bundled(Path::new("/nonexistent-font-dir"), "TestMono"),
            Err(SurfaceError::Font(_))
        ));
    }

    #[test]
    fn the_bundled_face_loads_and_the_size_changes_metrics() {
        let (mut system, mut fonts) = Fonts::load(&setup(12.0), 1.0).expect("loads");
        let small = system.metrics();
        assert_eq!(fonts.size_pt(), 12.0);
        assert!(!fonts.set_size(&mut system, 12.0), "same size");
        assert!(fonts.set_size(&mut system, 24.0));
        let large = system.metrics();
        assert!(large.cell_width > small.cell_width);
        assert!(large.cell_height > small.cell_height);
        assert!(fonts.set_size(&mut system, 1.0), "clamped to 6");
        assert_eq!(fonts.size_pt(), MIN_PT);
    }

    #[test]
    fn styles_are_discovered_only_after_the_first_frame() {
        let (mut system, mut fonts) = Fonts::load(&setup(12.0), 1.0).expect("loads");
        assert!(!fonts.poll(&mut system, false, Instant::now()));
        assert!(fonts.styles.is_none() && !fonts.styles_started);
        fonts.poll(&mut system, true, Instant::now());
        assert!(fonts.styles_started);
        let end = Instant::now() + std::time::Duration::from_secs(10);
        while fonts.styles.is_some() {
            fonts.poll(&mut system, true, Instant::now());
            assert!(Instant::now() < end, "discovery timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(system.faces().regular.is_some());
    }
}
