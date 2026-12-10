//! The shared part of the startup sequence (renderer spec section 12), so
//! both shells run the same steps in the same order:
//!
//! ```text
//! main ─► Startup::load (cache, else TOML)            mark config_loaded
//!   ├─► Startup::spawn_pane (profile, PTY + threads)  mark pty_spawned
//!   └─► shell: toolkit init, window, surface ─► TerminalWindow::create
//!         (FontSystem from the cached face record)    mark primary_font_ready
//!       first frame                                   mark first_frame_submitted
//!       after it: discovery, watcher, cache verify and write (on_wake)
//! ```
//!
//! Font discovery (fontique enumerates every font, 38-90 ms here) never runs
//! before the first frame: on a warm start the cached face record opens the
//! primary face directly; only on a cache miss (first run, font or config
//! change) does `FontSystem::new` do its one family lookup.
//!
//! Phase 3 (daily-driver spec 8, 7 and 19.1): the first pane runs the
//! profile asked for (`--profile`, else `default_profile`, else `[shell]`)
//! with shell integration. Before the first frame that costs only the
//! profile's resolution (a user profile's theme file when it names one),
//! the detection cache when the profile is a detected `auto:` id, and the
//! pane command (the integration scripts are checked or written in their
//! private directory). Detection itself runs after the first frame.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use crabitty_config::{Config, Diagnostic, Severity, Sources};
use crabitty_pty::WinSize;
use crabitty_text::{FontSystem, Scale};
use crabitty_vt_core::Size;

use crate::{CoreError, LaunchOptions, Pane, PaneLaunch, PaneOptions, Waker, apply, cache, trace};

/// The configuration a window starts with, and where it came from.
#[derive(Clone, Debug)]
pub struct Startup {
    /// The configuration in force (defaults when the files were rejected).
    pub config: Config,
    /// Where the layers come from (watched after the first frame).
    pub sources: Sources,
    /// [`Sources::fingerprint`] when the config was loaded.
    pub fingerprint: u64,
    /// Read from the startup cache instead of the TOML files.
    pub from_cache: bool,
    /// The TOML load succeeded (or the cache was valid). When false,
    /// `config` is the defaults and `diagnostics` holds the errors.
    pub load_ok: bool,
    /// Errors (when rejected) or warnings, for the banner.
    pub diagnostics: Vec<Diagnostic>,
    /// The cached regular face for `FontSystem::new`.
    pub primary_face: Option<crabitty_text::FaceRecord>,
    /// The cache file (`None` when no cache directory is known).
    pub cache_path: Option<PathBuf>,
}

impl Startup {
    /// Loads the configuration for `launch`: the startup cache when it is
    /// valid for the current sources, else the TOML files. Marks
    /// `config_loaded` (with `"cached"`).
    pub fn load(launch: &LaunchOptions) -> Self {
        let mut sources = Sources::platform_default(launch.config.clone());
        sources.overrides = launch.overrides.clone();
        Self::load_from(sources, cache::default_path())
    }

    /// [`Startup::load`] with explicit sources and cache file (tests, and
    /// shells that need another layout).
    ///
    /// When `sources.prefers_dark` is unknown, the cache's last known system
    /// appearance is used (daily-driver spec 9.5: the shell reads the
    /// current one after the first frame and reports it with
    /// `TerminalWindow::set_prefers_dark`).
    pub fn load_from(mut sources: Sources, cache_path: Option<PathBuf>) -> Self {
        let cached = cache_path.as_deref().and_then(cache::load);
        if sources.prefers_dark.is_none() {
            sources.prefers_dark = cached.as_ref().and_then(|c| c.prefers_dark);
        }
        let fingerprint = sources.fingerprint();
        if let Some(c) = cached.filter(|c| c.sources_fingerprint == fingerprint) {
            trace::mark_with("config_loaded", &[trace::Field::Bool("cached", true)]);
            return Self {
                primary_face: c.regular_face(),
                config: c.config,
                sources,
                fingerprint,
                from_cache: true,
                load_ok: true,
                diagnostics: Vec::new(),
                cache_path,
            };
        }
        let (config, load_ok, diagnostics) = match crabitty_config::load(&sources) {
            Ok(l) => (l.config, true, l.warnings),
            Err(r) => (Config::default(), false, r.diagnostics),
        };
        trace::mark_with("config_loaded", &[trace::Field::Bool("cached", false)]);
        Self {
            config,
            sources,
            fingerprint,
            from_cache: false,
            load_ok,
            diagnostics,
            primary_face: None,
            cache_path,
        }
    }

    /// The text of the banner to show at start, if any: the first error
    /// (or warning) with `file:line:column`, plus "(N more)".
    pub fn banner(&self) -> Option<String> {
        banner_text(&self.diagnostics)
    }

    /// The initial grid: `window.columns` × `window.rows`. Known before
    /// any font is loaded, so the PTY spawn does not wait for metrics.
    pub fn initial_size(&self) -> Size {
        Size::new(self.config.window.columns, self.config.window.rows)
    }

    /// The profile and configuration of the first pane (spec 8):
    /// `launch.profile`, else `default_profile`, else `[shell]`. The
    /// detection cache next to the startup cache is read only when the
    /// name is a detected id. An unknown `--profile` falls back to the
    /// default with a warning for the banner.
    pub fn launch_config(
        &self,
        launch: &LaunchOptions,
    ) -> (Option<String>, Config, Option<String>) {
        let wanted = launch
            .profile
            .as_deref()
            .or(self.config.default_profile.as_deref());
        let detected = match wanted {
            Some(n) if crate::profile::needs_detected(&self.config, n) => self
                .cache_path
                .as_ref()
                .map(|p| p.with_file_name(crate::profile::CACHE_FILE_NAME))
                .and_then(|p| crate::profile::load_cache(&p, crate::profile::inputs_fingerprint()))
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let resolve = |p: Option<&str>| {
            crate::profile::pane_config(&self.config, p, &detected, Some(&self.sources))
        };
        match resolve(launch.profile.as_deref()) {
            Ok((p, c)) => (p, c, None),
            Err(e) => {
                let (p, c) = resolve(None).unwrap_or_else(|_| (None, self.config.clone()));
                (p, c, Some(format!("{e}; the default profile runs instead")))
            }
        }
    }

    /// How to spawn the pane: the profile's configuration
    /// ([`launch_config`](Self::launch_config)) and its plain command,
    /// without shell integration (see [`spawn_pane`](Self::spawn_pane)).
    /// `injected` lists the variables the shell set in its own environment
    /// (removed from the child's).
    pub fn pane_options(&self, launch: &LaunchOptions, injected: &[OsString]) -> PaneOptions {
        let (_, config, _) = self.launch_config(launch);
        self.options_for(
            &config,
            crate::env::child_command(&config.shell, launch, injected),
        )
    }

    fn options_for(&self, config: &Config, command: crabitty_pty::Command) -> PaneOptions {
        let size = self.initial_size();
        PaneOptions {
            command,
            size: WinSize {
                cols: size.cols,
                rows: size.rows,
                pixel_width: 0,
                pixel_height: 0,
            },
            engine: apply::engine_config(config, size),
        }
    }

    /// Loads the primary face at `scale`: from the cached record when it is
    /// still valid (no font lookup), otherwise one family lookup (the
    /// 38-90 ms fontique path, accepted only on a cache miss). Marks
    /// `primary_font_ready`. Never runs discovery.
    pub fn load_fonts(&self, scale: Scale) -> Result<FontSystem, CoreError> {
        let fc = apply::font_config(&self.config, None);
        let fonts = FontSystem::new(&fc, scale, self.primary_face.as_ref())?;
        trace::mark("primary_font_ready");
        Ok(fonts)
    }

    /// The surface size in physical pixels that holds
    /// `window.columns` × `window.rows` cells plus padding at `scale` (the
    /// initial window size; divide by the scale for logical pixels).
    pub fn surface_size(&self, fonts: &FontSystem, scale: Scale) -> (u32, u32) {
        crabitty_render::GridGeometry::surface_for(
            self.initial_size(),
            &fonts.metrics(),
            self.config.window.padding,
            scale,
        )
    }

    /// The initial surface size of a window whose caption is `caption`:
    /// [`surface_size`](Self::surface_size) plus the strip when it shows
    /// from the start (a drawn caption, or `tabs.show = "always"`) and the
    /// status bar while `[status_bar] show` is not off, so the panes get
    /// the configured grid between them (daily-driver spec 4.2).
    /// Both shells size their first window with it.
    pub fn surface_size_for(
        &self,
        fonts: &FontSystem,
        scale: Scale,
        caption: crate::chrome::CaptionMode,
    ) -> (u32, u32) {
        let (w, h) = self.surface_size(fonts, scale);
        let strip = crate::chrome::strip_height(self.config.tabs.show, caption, false, 1, scale.0);
        let bar = crate::chrome::bar_height(self.config.status_bar.show, scale.0);
        (w, h + strip + bar)
    }

    /// The initial surface size of a window that comes back with `tabs`
    /// tabs and, when `grid` is given, that many columns and rows for its
    /// panes together (what the window registry records) instead of the
    /// configured size: as [`surface_size_for`](Self::surface_size_for),
    /// with the strip a window of that many tabs shows.
    pub fn surface_size_of(
        &self,
        fonts: &FontSystem,
        scale: Scale,
        caption: crate::chrome::CaptionMode,
        grid: Option<(u16, u16)>,
        tabs: usize,
    ) -> (u32, u32) {
        let size = grid.map_or_else(|| self.initial_size(), |(c, r)| Size::new(c, r));
        let (w, h) = crabitty_render::GridGeometry::surface_for(
            size,
            &fonts.metrics(),
            self.config.window.padding,
            scale,
        );
        let strip = crate::chrome::strip_height(
            self.config.tabs.show,
            caption,
            false,
            tabs.max(1),
            scale.0,
        );
        let bar = crate::chrome::bar_height(self.config.status_bar.show, scale.0);
        (w, h + strip + bar)
    }

    /// Spawns the pane (marks `pty_spawned`). Call it as early as possible,
    /// before toolkit initialisation. The pane runs the profile's program
    /// with shell integration
    /// ([`env::pane_command`](crate::env::pane_command)); a failed
    /// injection starts it without integration, and the window shows the
    /// reason once. The pane's [`PaneLaunch`] tells the window the profile
    /// and whether integration is on.
    pub fn spawn_pane(
        &self,
        launch: &LaunchOptions,
        injected: &[OsString],
        waker: Arc<dyn Waker>,
    ) -> Result<Pane, CoreError> {
        let (profile, config, warning) = self.launch_config(launch);
        // Changed only in a desktop build (the block below).
        #[cfg_attr(not(feature = "desktop"), allow(unused_mut))]
        // A connection's marks are lowered by the person's own
        // configuration only, never by the profile's.
        let lowered = launch.remote.as_deref().map(|r| LaunchOptions {
            remote: Some(Box::new(crate::env::effective_remote(&self.config, r))),
            ..launch.clone()
        });
        let mut pc =
            crate::env::pane_command(&config, lowered.as_ref().unwrap_or(launch), injected);
        // The first pane of an ordinary window carries the name the window
        // is about to take.
        #[cfg(feature = "desktop")]
        if launch.session.is_none() {
            let name = crate::window::next_window_name(profile.as_deref());
            crate::env::add_window_env(&mut pc.command, &name);
        }
        let program = PaneLaunch::program_name(&pc.command.program);
        let mut pane = Pane::spawn_local(self.options_for(&config, pc.command), waker)?;
        pane.set_launch(PaneLaunch {
            profile,
            integrated: pc.integrated,
            integration_error: pc.error.map(|e| e.to_string()),
            warning,
            program,
            jobs_token: pc.jobs_token,
            remote: pc.remote,
        });
        pane.set_started_with(&launch.command);
        Ok(pane)
    }
}

impl Startup {
    /// The pane a window shows when [`spawn_pane`](Self::spawn_pane)
    /// failed (renderer spec section 8.5): the error as text in the grid,
    /// below the banner row, and a banner that says a key press closes the
    /// window. Never fails and starts no thread.
    pub fn failed_pane(
        &self,
        launch: &LaunchOptions,
        error: &CoreError,
        waker: Arc<dyn Waker>,
    ) -> Pane {
        let (_, config, _) = self.launch_config(launch);
        let program = crate::env::child_command(&config.shell, launch, &[])
            .program
            .to_string_lossy()
            .into_owned();
        let text = failure_text(&program, &error.to_string());
        let engine = apply::engine_config(&config, self.initial_size());
        Pane::message(&text, FAILED_STATUS, engine, waker)
    }
}

/// What the banner of a pane says whose program could not start.
pub(crate) const FAILED_STATUS: &str = "The program could not start. Press a key to close.";

/// The grid text of a failed spawn: a blank row for the banner, then the
/// program and the error in red. Control characters from the error or the
/// program name are dropped (they are not trusted).
pub(crate) fn failure_text(program: &str, error: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| if c == '\n' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect()
    };
    format!(
        "\r\n\x1b[1;31mCannot start {}\x1b[m\r\n\x1b[31m{}\x1b[m\r\n",
        clean(program),
        clean(error)
    )
}

/// The one-line banner for diagnostics: errors first.
pub(crate) fn banner_text(diags: &[Diagnostic]) -> Option<String> {
    let first = diags
        .iter()
        .find(|d| d.severity == Severity::Error)
        .or_else(|| diags.first())?;
    let mut s = first.to_string().trim().to_owned();
    if diags.len() > 1 {
        s.push_str(&format!(" ({} more)", diags.len() - 1));
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("core-startup-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn cache_hit_miss_and_rejection() {
        let dir = scratch("load");
        let user = dir.join("config.toml");
        std::fs::write(&user, "[font]\nsize = 14.0\n").unwrap();
        let cache_path = dir.join("cache").join(cache::FILE_NAME);
        let sources = Sources {
            system: None,
            user: Some(user.clone()),
            overrides: vec!["window.columns=100".into()],
            prefers_dark: None,
        };
        // Miss: parsed from TOML.
        let s = Startup::load_from(sources.clone(), Some(cache_path.clone()));
        assert!(!s.from_cache && s.load_ok);
        assert_eq!(s.config.font.size, 14.0);
        assert_eq!(s.config.window.columns, 100);
        assert_eq!(s.initial_size(), Size::new(100, 24));
        assert!(s.banner().is_none());
        // Write the cache as the window does after the first frame.
        let face = cache::CachedFace {
            path: dir.join("face.ttf"),
            index: 0,
            len: 1,
            mtime_ns: 1,
            family: String::new(),
        };
        let mut cached = s.config.clone();
        cached.font.size = 15.0; // proves the cache is what was read
        cache::store(
            &cache_path,
            &cache::StartupCache::new(
                s.fingerprint,
                cached,
                [Some(face.clone()), None, None, None],
            ),
        )
        .unwrap();
        let s2 = Startup::load_from(sources.clone(), Some(cache_path.clone()));
        assert!(s2.from_cache);
        assert_eq!(s2.config.font.size, 15.0);
        assert_eq!(s2.primary_face, Some(face.to_record()));
        // Editing the file changes the fingerprint: miss again.
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(&user, "[font]\nsize = 16.0\n# longer\n").unwrap();
        let s3 = Startup::load_from(sources.clone(), Some(cache_path.clone()));
        assert!(!s3.from_cache);
        assert_eq!(s3.config.font.size, 16.0);
        // A corrupt cache is a miss, not an error.
        std::fs::write(&cache_path, b"CRBTSC01\xff\xff\xff").unwrap();
        let s4 = Startup::load_from(sources.clone(), Some(cache_path.clone()));
        assert!(!s4.from_cache && s4.load_ok);
        // An invalid file: defaults plus the error banner with a position.
        std::fs::write(&user, "[font]\nsize = \"big\"\n").unwrap();
        let s5 = Startup::load_from(sources, Some(cache_path));
        assert!(!s5.load_ok);
        assert_eq!(s5.config, Config::default());
        let b = s5.banner().unwrap();
        assert!(b.contains("config.toml:2:"), "{b}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_cache_remembers_the_system_appearance() {
        let dir = scratch("appearance");
        let user = dir.join("config.toml");
        std::fs::write(
            &user,
            "theme = { dark = \"crab-crimson\", light = \"sand-dollar\" }\n",
        )
        .unwrap();
        let cache_path = dir.join("cache").join(cache::FILE_NAME);
        let light = Sources {
            user: Some(user.clone()),
            prefers_dark: Some(false),
            ..Sources::default()
        };
        let s = Startup::load_from(light.clone(), Some(cache_path.clone()));
        let mut c = cache::StartupCache::new(s.fingerprint, s.config.clone(), Default::default());
        c.prefers_dark = Some(false);
        cache::store(&cache_path, &c).unwrap();
        // A start that does not know the appearance yet uses the cached
        // one, so the cached light configuration applies at once.
        let unknown = Sources {
            prefers_dark: None,
            ..light
        };
        let s2 = Startup::load_from(unknown, Some(cache_path));
        assert_eq!(s2.sources.prefers_dark, Some(false));
        assert!(s2.from_cache);
        assert_eq!(s2.config.colors, s.config.colors);
        assert_ne!(
            s2.config.colors,
            Config::default().colors,
            "the light theme"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failure_text_drops_controls() {
        let t = failure_text("sh\x1b]0;x\x07", "no such file\nor \x1b[2Jdirectory");
        assert_eq!(
            t,
            "\r\n\x1b[1;31mCannot start sh]0;x\x1b[m\r\n\x1b[31mno such file or [2Jdirectory\x1b[m\r\n"
        );
    }

    /// The first pane tells the window what it runs (the tab title's last
    /// fallback before `Tab N`).
    #[cfg(unix)]
    #[test]
    fn spawned_pane_names_its_program() {
        struct NoWake;
        impl crate::Waker for NoWake {
            fn wake(&self) {}
        }
        let s = Startup::load_from(Sources::default(), None);
        let launch = LaunchOptions {
            command: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
            ..LaunchOptions::default()
        };
        let pane = s
            .spawn_pane(&launch, &[], Arc::new(NoWake))
            .expect("sh starts");
        assert_eq!(pane.launch().program, "sh");
        pane.terminate();
    }

    #[test]
    fn pane_options_follow_config() {
        let s = Startup::load_from(Sources::default(), None);
        let o = s.pane_options(&LaunchOptions::default(), &[]);
        assert_eq!((o.size.cols, o.size.rows), (80, 24));
        assert_eq!(o.engine.size, Size::new(80, 24));
        assert_eq!(o.engine.limits.scrollback_rows, 10_000);
    }
}
