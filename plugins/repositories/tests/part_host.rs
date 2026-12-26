//! The plugin part as a bundled service plugin in the real plugin host: the
//! test kit installs the workspace's program with the shipped manifest at
//! trust level Bundled, the host starts it through the real launcher of the
//! plugins' box, and every call goes through the host. The repositories are
//! made in a temporary folder while the test runs, with the system's git;
//! the host reads them itself. Panes are the test kit's.
//!
//! Needs the workspace's programs (`just test` builds them first).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::{
    CoreEvent, Invocation, PaneFolder, PaneOpenError, PluginBridge, PluginRequest, PluginState,
    StatusIcon, StatusSegment, Tone,
};
use crabitty_gitread::run::Finder;
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_repositories::PLUGIN_ID;
use crabitty_plugin_testkit::{FakePanes, Testkit};

const MANIFEST: &str = include_str!("../plugin.toml");

/// A folder for one test, gone afterwards.
struct Place(PathBuf);

impl Place {
    fn new(tag: &str) -> Self {
        // macOS: the short folder, or the sockets' paths grow too long.
        let base = if cfg!(target_os = "macos") {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let root = base.join(format!("repos-host-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home", "kit"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self(root)
    }

    fn folder(&self, name: &str) -> PathBuf {
        let p = self.0.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Runs git in `folder` as its owner would.
    fn git(&self, git: &Path, folder: &Path, args: &[&str]) {
        let mut c = Command::new(git);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                c.env_remove(name);
            }
        }
        let out = c
            .current_dir(folder)
            .args(args)
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.0.join("home"))
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "An Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "A Committer")
            .env("GIT_COMMITTER_EMAIL", "committer@example.com")
            .output()
            .expect("git starts");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repository with one commit, on the branch `branch`.
    fn repository(&self, git: &Path, name: &str, branch: &str) -> PathBuf {
        let root = self.folder(name);
        self.git(git, &root, &["init", "--quiet"]);
        let head = format!("refs/heads/{branch}");
        self.git(git, &root, &["symbolic-ref", "HEAD", &head]);
        std::fs::write(root.join("one"), "1\n").unwrap();
        self.git(git, &root, &["add", "one"]);
        self.git(git, &root, &["commit", "--quiet", "-m", "one"]);
        root
    }

    /// The plugin, running, with pane 1 of window 1 focused in `folder`.
    fn start(&self, folder: &Path, settings: &[(&str, &str)]) -> Testkit {
        assert!(
            crabitty_plugin_testkit::default_tool().is_some(),
            "the plugin tool is missing: build the workspace's programs first"
        );
        let mut pane = FakePanes::pane(1, "shell");
        pane.cwd = None;
        let mut b = Testkit::load_service(env!("CARGO_BIN_EXE_repositories"))
            .manifest(MANIFEST)
            .trust(TrustLevel::Bundled)
            .grant_all()
            .root(self.0.join("kit"))
            .home(self.0.join("home"))
            .pane(pane, &[]);
        for (k, v) in settings {
            b = b.setting(k, v);
        }
        let mut kit = b.start().expect("the host starts");
        kit.wait_for("activation", |k| k.state() == Some(PluginState::Active));
        // The shell in the pane reports its folder.
        cd(&mut kit, folder);
        kit
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Pane 1 reports `folder`, which is where `is` says.
fn reports(kit: &mut Testkit, folder: &Path, is: PaneFolder) {
    let text = folder.display().to_string();
    let panes = kit.fake.panes.clone();
    panes.folders.lock().unwrap().insert(1, is);
    panes.panes.lock().unwrap()[0].cwd = Some(text.clone());
    kit.core_event(CoreEvent::CwdChanged(PaneId(1), text));
}

/// Moves pane 1 to `folder`, as a `cd` in its shell does.
fn cd(kit: &mut Testkit, folder: &Path) {
    reports(kit, folder, PaneFolder::Here(folder.to_path_buf()));
}

/// The git the host finds, which looks in the system's folders only.
fn git() -> Option<PathBuf> {
    let found = Finder::default().find();
    if found.is_none() {
        println!("SKIPPED: no git in the system's folders, so no repository could be made");
    }
    found.map(|g| g.program)
}

fn mark(kit: &Testkit) -> Option<StatusSegment> {
    kit.contributions()
        .status
        .iter()
        .find(|s| s.plugin == PLUGIN_ID && s.window == Some(WindowId(1)))
        .cloned()
}

fn wait_mark(kit: &mut Testkit, text: &str) -> StatusSegment {
    kit.wait_for(&format!("the mark {text:?}"), |k| {
        mark(k).is_some_and(|m| m.text == text)
    });
    mark(kit).expect("the mark")
}

fn asked_for_git(kit: &Testkit) -> usize {
    let uses = kit.capability_uses();
    uses.iter().filter(|(c, _)| c == "process.spawn").count()
}

const IN_PANE_1: Invocation = Invocation {
    window: Some(WindowId(1)),
    pane: Some(PaneId(1)),
};

/// The arguments, folder, window and place of the next pane asked for, and
/// the token its answer needs.
#[allow(clippy::type_complexity)]
fn opening(
    kit: &mut Testkit,
    action: &str,
    argument: Option<&str>,
) -> (Vec<String>, Option<String>, Option<WindowId>, u8, u64) {
    kit.take_requests();
    kit.start_action(action, argument, IN_PANE_1);
    kit.wait_request("a pane", |r| match r {
        PluginRequest::OpenPane {
            plugin,
            token,
            profile,
            argv,
            cwd,
            window,
            placement,
            own,
        } => {
            assert_eq!((plugin.as_str(), profile), (PLUGIN_ID, &None));
            assert!(*own, "its own program");
            let argv = argv.clone().unwrap_or_default();
            Some((argv, cwd.clone(), *window, *placement, *token))
        }
        _ => None,
    })
}

fn answer(kit: &mut Testkit, token: u64, r: Result<PaneId, PaneOpenError>) {
    PluginBridge::pane_opened(kit.host(), PLUGIN_ID, token, r);
    kit.wait_idle();
}

// Broken, the bundled plugin would not start, would hold more than its
// manifest names, or the key, the menus and the palette would open
// something else than its own screen in the pane's folder.
#[test]
fn the_actions_open_its_own_program() {
    let place = Place::new("actions");
    let folder = place.folder("work");
    let mut kit = place.start(&folder, &[]);

    let c = kit.contributions();
    let detail = c
        .details
        .iter()
        .find(|d| d.id == PLUGIN_ID)
        .expect("listed");
    let held: Vec<&str> = detail
        .permissions
        .iter()
        .map(|p| p.capability.as_str())
        .collect();
    assert_eq!(
        held,
        [
            "terminal.info",
            "ui.status",
            "pane.open:repositories",
            "process.spawn:git"
        ]
    );
    let open = format!("{PLUGIN_ID}.open");
    assert!(
        c.keybinds
            .iter()
            .any(|(k, a)| k == "ctrl+alt+g" && a.to_string() == open),
        "{:?}",
        c.keybinds
    );
    assert_eq!(c.menus.iter().filter(|m| m.plugin == PLUGIN_ID).count(), 2);

    let at = folder.display().to_string();
    let (argv, cwd, window, place_, token) = opening(&mut kit, "open", None);
    assert!(
        Path::new(&argv[0]).is_absolute() && argv[0].ends_with("/bin/repositories"),
        "{argv:?}"
    );
    assert_eq!(argv[1..], ["screen", "--at", &at]);
    assert_eq!(
        (cwd.as_ref(), window, place_),
        (Some(&at), Some(WindowId(1)), 0)
    );
    answer(&mut kit, token, Ok(PaneId(9)));
    let (argv, .., token) = opening(&mut kit, "activity", None);
    assert_eq!(argv[1..], ["screen", "--at", &at, "--page", "activity"]);

    // The window has no room for it: the reason is told, then goes away.
    let why = PaneOpenError::Other("the pane is too small to split".into());
    answer(&mut kit, token, Err(why));
    let m = wait_mark(&mut kit, "Repositories did not open");
    assert_eq!((m.icon, m.tone), (Some(StatusIcon::Alert), Tone::Warning));
    assert!(m.tooltip.unwrap().contains("too small to split"));
    kit.wait_for("the reason to go", |k| mark(k).is_none());

    // A folder on another computer is not given on.
    reports(&mut kit, Path::new("/srv/elsewhere"), PaneFolder::Elsewhere);
    let (argv, cwd, .., token) = opening(&mut kit, "open", None);
    assert_eq!((&argv[1..], cwd), (&["screen".to_owned()][..], None));
    answer(&mut kit, token, Ok(PaneId(10)));
}

// Broken, the setting "Open things in" would not reach the way the screen
// opens.
#[test]
fn the_setting_says_where_it_opens() {
    for (value, want) in [("\"split\"", 1), ("\"window\"", 3), ("\"here\"", 0)] {
        let place = Place::new(&format!("where{want}"));
        let folder = place.folder("work");
        let mut kit = place.start(&folder, &[("open_in", value)]);
        let (.., got, token) = opening(&mut kit, "open", None);
        assert_eq!(got, want, "{value}");
        answer(&mut kit, token, Ok(PaneId(9)));
    }
}

// Broken, the tab bar would show the wrong branch or none, a press on it
// would open another folder, or switching the plugin off would leave the
// mark there.
#[test]
fn the_mark_of_the_focused_pane() {
    let Some(git) = git() else { return };
    let place = Place::new("mark");
    let root = place.repository(&git, "work", "feature/login-form");
    let below = place.folder("work/a/b");
    let mut kit = place.start(&below, &[]);

    let m = wait_mark(&mut kit, "feature/login-form");
    assert_eq!((m.icon, m.tone), (Some(StatusIcon::Branch), Tone::Normal));
    assert_eq!(m.short.as_deref(), Some("featur\u{2026}-form"));
    let action = m.action.expect("a press does something");
    assert_eq!(action.id(), format!("{PLUGIN_ID}.open"));
    let at = action.arg().expect("the repository").to_owned();
    assert_eq!(Path::new(&at), root);
    let (argv, .., token) = opening(&mut kit, "open", Some(&at));
    assert_eq!(argv[1..], ["screen", "--at", &at]);
    answer(&mut kit, token, Ok(PaneId(9)));

    // Files change: seen at the next tick, without an event.
    std::fs::write(root.join("one"), "2\n").unwrap();
    std::fs::write(root.join("two"), "2\n").unwrap();
    let m = wait_mark(&mut kit, "feature/login-form ~2");
    assert_eq!(m.tone, Tone::Warning);

    // In no repository.
    let outside = place.folder("outside");
    cd(&mut kit, &outside);
    kit.wait_for("no mark", |k| mark(k).is_none());
    cd(&mut kit, &root);
    wait_mark(&mut kit, "feature/login-form ~2");

    // Off and on again, live.
    kit.set_enabled(false);
    kit.wait_for("disabled", |k| k.state() == Some(PluginState::Disabled));
    kit.wait_for("the mark gone with it", |k| mark(k).is_none());
    kit.set_enabled(true);
    kit.wait_for("active again", |k| k.state() == Some(PluginState::Active));
    wait_mark(&mut kit, "feature/login-form ~2");
}

// Broken, walking into a folder somebody else prepared would run a program
// of their choosing, for no more than a mark in the tab bar.
#[test]
fn a_repository_that_names_a_program_shows_its_branch_only() {
    let Some(git) = git() else { return };
    let place = Place::new("names");
    let root = place.repository(&git, "work", "theirs");
    let ran = place.0.join("ran");
    let program = place.0.join("program");
    std::fs::write(
        &program,
        format!("#!/bin/sh\n: > '{}'\nexit 1\n", ran.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let program = program.display().to_string();
    place.git(&git, &root, &["config", "filter.f.clean", &program]);
    std::fs::write(root.join(".gitattributes"), "* filter=f\n").unwrap();
    // As long as before: git has to look at the content, through the filter.
    std::fs::write(root.join("one"), "2\n").unwrap();

    let mut kit = place.start(&root, &[]);
    let m = wait_mark(&mut kit, "theirs");
    assert_eq!(m.tone, Tone::Normal);
    let tip = m.tooltip.expect("a reason");
    assert!(tip.contains("settings of its own that may run"), "{tip}");
    assert!(!ran.exists(), "the repository's program ran");
    // An ordinary status does run it: the test's program works.
    drop(kit);
    place.git(&git, &root, &["status"]);
    assert!(ran.exists(), "the program never worked");
}

// Broken, the setting would hide the mark and leave git running for it.
#[test]
fn with_the_mark_off_nothing_is_asked() {
    let Some(git) = git() else { return };
    let place = Place::new("off");
    let root = place.repository(&git, "work", "main");
    let mut kit = place.start(&root, &[("branch_mark", "false")]);
    kit.core_event(CoreEvent::PaneFocused(PaneId(1)));
    cd(&mut kit, &root);
    // Longer than a tick.
    std::thread::sleep(Duration::from_millis(5_600));
    kit.wait_idle();
    assert_eq!(asked_for_git(&kit), 0, "{:?}", kit.capability_uses());
    assert_eq!(mark(&kit), None);
    // The same measure, with the mark on, counts something.
    drop(kit);
    let place = Place::new("on");
    let root = place.repository(&git, "work", "main");
    let mut kit = place.start(&root, &[]);
    wait_mark(&mut kit, "main");
    assert!(asked_for_git(&kit) > 0);
}
