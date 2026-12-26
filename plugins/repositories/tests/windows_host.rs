//! The plugin part on Windows, as a bundled plugin in the real plugin host:
//! started in its AppContainer, its actions open its own program as the
//! screen, and the branch mark follows a pane, with the host reading the
//! repository through the system's git. The Windows counterpart of
//! `part_host.rs`; what was seen is printed on `OBSERVED` lines.
//!
//! Needs the workspace's programs (the plugin tool is looked for beside the
//! tests): without them it fails and says so.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::{
    CoreEvent, Invocation, PaneFolder, PluginBridge, PluginRequest, PluginState, StatusIcon,
    StatusSegment, Tone,
};
use crabitty_gitread::run::Finder;
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_repositories::PLUGIN_ID;
use crabitty_plugin_testkit::{FakePanes, Testkit};

const MANIFEST: &str = include_str!("../plugin.toml");

const IN_PANE_1: Invocation = Invocation {
    window: Some(WindowId(1)),
    pane: Some(PaneId(1)),
};

/// A folder for one test, gone afterwards.
struct Place(PathBuf);

impl Place {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("repos-win-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "kit"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let real = std::fs::canonicalize(&dir).unwrap();
        let text = real.to_str().unwrap();
        Self(PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text)))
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
            .env("HOME", self.0.join("home"))
            .env("USERPROFILE", self.0.join("home"))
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
    fn repository(&self, git: &Path, branch: &str) -> PathBuf {
        let root = self.0.join("work");
        std::fs::create_dir_all(&root).unwrap();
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
        kit.wait_for("activation", |k| {
            matches!(
                k.state(),
                Some(PluginState::Active | PluginState::Failed(_) | PluginState::Unavailable(_))
            )
        });
        println!("OBSERVED: the plugin in its box: {:?}", kit.state());
        assert_eq!(kit.state(), Some(PluginState::Active));
        cd(&mut kit, folder);
        kit
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Moves pane 1 to `folder`, as a `cd` in its shell does.
fn cd(kit: &mut Testkit, folder: &Path) {
    let text = folder.display().to_string();
    let panes = kit.fake.panes.clone();
    let here = PaneFolder::Here(folder.to_path_buf());
    panes.folders.lock().unwrap().insert(1, here);
    panes.panes.lock().unwrap()[0].cwd = Some(text.clone());
    kit.core_event(CoreEvent::CwdChanged(PaneId(1), text));
}

/// The git the host finds: in the system's folders only.
fn git() -> Option<PathBuf> {
    let found = Finder::default().find();
    println!("OBSERVED: the git of the plugin host: {found:?}");
    if found.is_none() {
        println!("SKIPPED: no git in the system's folders, so no repository could be made");
    }
    found.map(|g| g.program)
}

fn mark(kit: &Testkit) -> Option<StatusSegment> {
    let c = kit.contributions();
    let ours = |s: &&StatusSegment| s.plugin == PLUGIN_ID && s.window == Some(WindowId(1));
    c.status.iter().find(ours).cloned()
}

fn wait_mark(kit: &mut Testkit, text: &str) -> StatusSegment {
    kit.wait_for(&format!("the mark {text:?}"), |k| {
        mark(k).is_some_and(|m| m.text == text)
    });
    let m = mark(kit).expect("the mark");
    println!("OBSERVED: the mark: {m:?}");
    m
}

// Broken, the bundled plugin would not start in its box on Windows, or the
// key, the menus and the palette would open something else than its own
// program as the screen, in the pane's folder.
#[test]
fn the_actions_open_its_own_program_as_the_screen() {
    let place = Place::new("actions");
    let folder = place.0.join("a folder");
    std::fs::create_dir_all(&folder).unwrap();
    let mut kit = place.start(&folder, &[]);
    let at = folder.display().to_string();
    for (action, want) in [
        ("open", &["screen", "--at", &at][..]),
        ("activity", &["screen", "--at", &at, "--page", "activity"]),
    ] {
        kit.take_requests();
        kit.start_action(action, None, IN_PANE_1);
        let (argv, cwd, own, token) = kit.wait_request("a pane", |r| match r {
            PluginRequest::OpenPane {
                token,
                argv,
                cwd,
                own,
                ..
            } => Some((argv.clone().unwrap_or_default(), cwd.clone(), *own, *token)),
            _ => None,
        });
        println!("OBSERVED: {action}: {argv:?} in {cwd:?}");
        let program = Path::new(&argv[0]);
        assert!(program.is_absolute() && program.is_file(), "{argv:?}");
        assert_eq!(
            program.file_name(),
            Some(std::ffi::OsStr::new("repositories.exe"))
        );
        assert_eq!(argv[1..], *want);
        assert!(own && cwd.as_ref() == Some(&at), "{cwd:?}");
        PluginBridge::pane_opened(kit.host(), PLUGIN_ID, token, Ok(PaneId(9)));
        kit.wait_idle();
    }
}

// Broken, on Windows the tab bar would show no branch (git not found, its
// answer or a path not understood), keep an old one, or git would be run
// with the mark switched off.
#[test]
fn the_mark_of_a_pane_in_a_repository() {
    let Some(git) = git() else { return };
    let place = Place::new("mark");
    let root = place.repository(&git, "feature/win");
    let below = root.join("a").join("b");
    std::fs::create_dir_all(&below).unwrap();
    let mut kit = place.start(&below, &[]);
    let m = wait_mark(&mut kit, "feature/win");
    assert_eq!((m.icon, m.tone), (Some(StatusIcon::Branch), Tone::Normal));
    let at = m.action.as_ref().and_then(|a| a.arg()).map(PathBuf::from);
    assert_eq!(at.as_deref(), Some(root.as_path()));

    std::fs::write(root.join("one"), "2\n").unwrap();
    std::fs::write(root.join("two"), "2\n").unwrap();
    let m = wait_mark(&mut kit, "feature/win ~2");
    assert_eq!(m.tone, Tone::Warning);

    let outside = place.0.join("home");
    cd(&mut kit, &outside);
    kit.wait_for("no mark", |k| mark(k).is_none());
    cd(&mut kit, &root);
    wait_mark(&mut kit, "feature/win ~2");

    kit.set_enabled(false);
    kit.wait_for("disabled", |k| k.state() == Some(PluginState::Disabled));
    kit.wait_for("the mark gone with it", |k| mark(k).is_none());
    drop(kit);

    let place = Place::new("off");
    let root = place.repository(&git, "main");
    let mut kit = place.start(&root, &[("branch_mark", "false")]);
    std::thread::sleep(Duration::from_millis(5_600));
    kit.wait_idle();
    let uses = kit.capability_uses();
    let asked = uses.iter().filter(|(c, _)| c == "process.spawn").count();
    assert_eq!((asked, mark(&kit)), (0, None), "{uses:?}");
}

// Broken, walking into a folder somebody else prepared would run a command
// script of their choosing, for no more than a mark in the tab bar.
#[test]
fn a_command_script_a_repository_names_is_not_run() {
    let Some(git) = git() else { return };
    let place = Place::new("names");
    let root = place.repository(&git, "theirs");
    let ran = place.0.join("ran");
    let script = place.0.join("filter.cmd");
    std::fs::write(&script, format!("@echo ran>\"{}\"\r\n", ran.display())).unwrap();
    let script = script.display().to_string().replace('\\', "/");
    place.git(&git, &root, &["config", "filter.f.clean", &script]);
    std::fs::write(root.join(".gitattributes"), "* filter=f\n").unwrap();
    // As long as before: git has to look at the content, through the filter.
    std::fs::write(root.join("one"), "2\n").unwrap();

    let mut kit = place.start(&root, &[]);
    let m = wait_mark(&mut kit, "theirs");
    assert_eq!(m.tone, Tone::Normal);
    let tip = m.tooltip.expect("a reason");
    assert!(tip.contains("settings of its own that may run"), "{tip}");
    std::thread::sleep(Duration::from_secs(2));
    assert!(!ran.exists(), "the repository's script ran");
    // An ordinary status does run it: the test's script works.
    drop(kit);
    place.git(&git, &root, &["status"]);
    println!("OBSERVED: git itself ran the script: {}", ran.exists());
    assert!(ran.exists(), "the script never worked");
}
