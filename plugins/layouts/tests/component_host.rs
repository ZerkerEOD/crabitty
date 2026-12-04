//! The committed component (`layouts.wasm`, built by `build.sh`) in the
//! real plugin host: the test kit installs it with the shipped manifest at
//! trust level Bundled and plays the shell's side, answering the calls
//! about windows as the GTK shell would and keeping the windows the
//! plugin may list. The host itself reads and writes the layout files.
//!
//! Each scenario runs in a child process of this test executable with its
//! own HOME and XDG folders (the host finds the layouts folder from the
//! environment), so nothing here reads or writes the user's own files.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crabitty_core::ConfirmRequest;
use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::windows::{
    WindowAnswer, WindowCall, WindowEvent, WindowShown, WindowSnapshot,
};
use crabitty_core::plugins::{Invocation, PluginBridge, PluginRequest, UiEvent};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_layouts::text;
use crabitty_plugin_testkit::Testkit;
use sha2::{Digest, Sha256};

const ID: &str = "io.zerkersec.layouts";
const MANIFEST: &str = include_str!("../plugin.toml");
/// Set in the child process that runs one scenario.
const CHILD: &str = "LAYOUTS_PLUGIN_TEST_CHILD";
/// How long a call or a result may take to arrive (a first call compiles
/// the component).
const WAIT: Duration = Duration::from_secs(120);

const PLAIN: &str = "version = 1\n[[window]]\n";
const TWO: &str = "version = 1\n[[window]]\n[[window]]\n";
const ONE_PROGRAM: &str =
    "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"a\"]\n";

fn dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

// ------------------------------------------------------------ freshness

/// The hash `build.sh` records: Cargo.toml, then every `src/**/*.rs` in
/// byte order of its path, each as path, NUL, contents.
fn sources_hash() -> String {
    fn walk(base: &Path, rel: &str, out: &mut Vec<String>) {
        for e in std::fs::read_dir(base.join(rel)).unwrap() {
            let e = e.unwrap();
            let name = format!("{rel}/{}", e.file_name().to_str().unwrap());
            if e.file_type().unwrap().is_dir() {
                walk(base, &name, out);
            } else if name.ends_with(".rs") {
                out.push(name);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir(), "src", &mut files);
    files.sort();
    let mut h = Sha256::new();
    h.update(std::fs::read(dir().join("Cargo.toml")).unwrap());
    for f in files {
        h.update(f.as_bytes());
        h.update([0]);
        h.update(std::fs::read(dir().join(&f)).unwrap());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn the_committed_component_is_built_from_these_sources() {
    let recorded = std::fs::read_to_string(dir().join("layouts.sources")).unwrap();
    assert_eq!(
        recorded.trim(),
        sources_hash(),
        "layouts.wasm is stale: run plugins/layouts/build.sh"
    );
}

// ------------------------------------------------------------ isolation

/// In the parent: runs `test` again in a child process with private HOME,
/// XDG and Windows folders and no desktop, and returns `false`. In that child:
/// returns `true`, and the test goes on.
fn isolated(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let root = std::env::temp_dir().join(format!("layouts-plugin-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let sub = |name: &str| {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        d
    };
    let status = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("HOME", sub("home"))
        .env("XDG_CONFIG_HOME", sub("config"))
        .env("XDG_DATA_HOME", sub("data"))
        .env("XDG_STATE_HOME", sub("state"))
        .env("XDG_CACHE_HOME", sub("cache"))
        .env("XDG_RUNTIME_DIR", sub("runtime"))
        // Where Windows keeps a person's settings and data.
        .env("USERPROFILE", sub("profile"))
        .env("APPDATA", sub("appdata"))
        .env("LOCALAPPDATA", sub("localappdata"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env_remove("I3SOCK")
        .status()
        .expect("the test runs itself again");
    let _ = std::fs::remove_dir_all(&root);
    assert!(status.success(), "{test} failed in its child process");
    false
}

/// The user's layouts folder as the host finds it (in the child: inside
/// the private folders).
fn layouts_dir() -> PathBuf {
    let f = crabitty_core::instance::layouts::Folders::from_env().expect("the folders");
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    assert!(
        f.config.starts_with(home.parent().unwrap()),
        "not isolated: {}",
        f.config.display()
    );
    f.config.join("layouts")
}

fn write_layout(name: &str, text: &str) {
    let d = layouts_dir();
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(format!("{name}.toml")), text).unwrap();
}

fn read_layout(name: &str) -> Option<String> {
    std::fs::read_to_string(layouts_dir().join(format!("{name}.toml"))).ok()
}

// ------------------------------------------------------------ the shell

fn window(id: u64) -> WindowSnapshot {
    WindowSnapshot {
        id: WindowId(id),
        session: false,
        name: format!("w{id}"),
        tabs: 1,
        panes: vec![PaneId(id * 10)],
        columns: 80,
        rows: 24,
        state: WindowShown::Normal,
        monitor: None,
        workspace: None,
        focused: id == 1,
    }
}

/// The plugin in the host, and the shell's side of it.
struct Run {
    kit: Testkit,
    calls: VecDeque<(u64, WindowCall)>,
}

impl Run {
    /// Starts the plugin with these settings (TOML text) and answers the
    /// host's question after the start: `pending` windows from last time.
    fn start(settings: &[(&str, &str)], pending: u32) -> Self {
        let mut b = Testkit::load(dir().join("layouts.wasm"))
            .manifest(MANIFEST)
            .trust(TrustLevel::Bundled)
            .grant_all();
        for (k, v) in settings {
            b = b.setting(k, v);
        }
        let kit = b.start().expect("the host starts the component");
        let mut run = Self {
            kit,
            calls: VecDeque::new(),
        };
        let (token, call) = run.call();
        assert_eq!(call, WindowCall::RestorePending);
        run.reply(token, WindowAnswer::Count(pending));
        run.kit.wait_idle();
        run
    }

    fn take(&mut self) {
        for (plugin, token, call) in self.kit.host().take_window_calls() {
            assert_eq!(plugin, ID);
            self.calls.push_back((token, call));
        }
    }

    /// The next call about windows that reached the shell.
    fn call(&mut self) -> (u64, WindowCall) {
        let end = Instant::now() + WAIT;
        loop {
            self.take();
            if let Some(c) = self.calls.pop_front() {
                return c;
            }
            assert!(
                Instant::now() < end,
                "no call about windows; log: {:#?}",
                self.kit.log()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether no call about windows reaches the shell for `d`.
    fn no_call_for(&mut self, d: Duration) -> bool {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.take();
            if !self.calls.is_empty() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    fn reply(&mut self, token: u64, answer: WindowAnswer) {
        self.kit.host().window_reply(ID, token, Ok(answer));
    }

    fn action(&mut self, name: &str, argument: Option<&str>) {
        self.kit.take_requests();
        self.kit.start_action(name, argument, Invocation::default());
    }

    /// Answers a prompt without waiting (the answer may lead to a call the
    /// test has to answer).
    fn answer(&mut self, e: UiEvent) {
        self.kit.take_requests();
        self.kit.host().ui_event(ID, e);
    }

    fn text_prompt(&mut self) -> (u64, String, String) {
        self.kit.wait_request("a name prompt", |r| match r {
            PluginRequest::TextPrompt {
                plugin,
                prompt,
                label,
                initial,
                ..
            } if plugin == ID => Some((*prompt, label.clone(), initial.clone())),
            _ => None,
        })
    }

    fn confirm(&mut self) -> (u64, ConfirmRequest) {
        self.kit.wait_request("a question", |r| match r {
            PluginRequest::Confirm {
                plugin,
                prompt,
                request,
                ..
            } if plugin == ID => Some((*prompt, request.clone())),
            _ => None,
        })
    }

    #[allow(clippy::type_complexity)]
    fn pick(&mut self) -> (u64, Vec<(String, String, Option<String>, String)>) {
        self.kit.wait_request("a list", |r| match r {
            PluginRequest::Pick {
                plugin,
                prompt,
                items,
                ..
            } if plugin == ID => Some((*prompt, items.clone())),
            _ => None,
        })
    }

    /// The status line and its tooltip.
    fn status(&self) -> Option<(String, Option<String>)> {
        self.kit
            .contributions()
            .status
            .iter()
            .find(|s| s.plugin == ID && s.item == "result")
            .map(|s| (s.text.clone(), s.tooltip.clone()))
    }

    /// Waits for the status line `line`; answers its tooltip.
    fn result(&mut self, line: &str) -> String {
        let end = Instant::now() + WAIT;
        loop {
            if let Some((l, tip)) = self.status()
                && l == line
            {
                return tip.unwrap_or_default();
            }
            assert!(
                Instant::now() < end,
                "no status line {line:?} (now {:?}); log: {:#?}",
                self.status(),
                self.kit.log()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn restore_listed(&self) -> bool {
        let action = format!("{ID}.restore");
        self.kit
            .contributions()
            .palette
            .iter()
            .any(|e| e.action.to_string() == action && e.title == text::RESTORE_ENTRY)
    }
}

/// Waits until the host's limit of one save, apply or restore in 10
/// seconds has passed since `since`.
fn after_the_limit(since: Instant) {
    let ready = since + Duration::from_millis(10_300);
    let now = Instant::now();
    if ready > now {
        std::thread::sleep(ready - now);
    }
}

// ------------------------------------------------------------ scenarios

#[test]
fn saving_asks_for_a_name_and_before_replacing_a_layout() {
    if !isolated("saving_asks_for_a_name_and_before_replacing_a_layout") {
        return;
    }
    let mut run = Run::start(&[], 0);

    // A name with a space is refused before any call, and the prompt
    // comes back with what was typed and what is wrong.
    run.action("save", None);
    let (pid, label, initial) = run.text_prompt();
    assert_eq!(label, text::NAME_PROMPT);
    assert_eq!(initial, "");
    run.answer(UiEvent::Text(pid, "my work".into()));
    let (pid, label, initial) = run.text_prompt();
    assert!(label.contains("cannot hold spaces"), "{label}");
    assert_eq!(initial, "my work");
    assert!(run.no_call_for(Duration::from_millis(300)));

    // A good name: the shell gives the open windows as layout text and the
    // host writes the file.
    run.answer(UiEvent::Text(pid, " work ".into()));
    let (token, call) = run.call();
    assert_eq!(call, WindowCall::LayoutText);
    run.reply(token, WindowAnswer::LayoutText(PLAIN.into()));
    let saved_at = Instant::now();
    let tip = run.result("Saved layout work");
    assert_eq!(tip, "Saved the open windows as the layout work.");
    assert_eq!(read_layout("work").as_deref(), Some(PLAIN));

    // The name is taken: the plugin asks first. No keeps the file.
    run.action("save", None);
    let (pid, _, _) = run.text_prompt();
    run.answer(UiEvent::Text(pid, "work".into()));
    let (pid, q) = run.confirm();
    assert_eq!(q.title, "Replace the layout work?");
    assert_eq!(q.accept, text::REPLACE);
    assert!(q.destructive);
    run.answer(UiEvent::Confirmed(pid, false));
    assert!(run.no_call_for(Duration::from_millis(500)));
    assert_eq!(read_layout("work").as_deref(), Some(PLAIN));

    // Yes within 10 seconds of the last save: the host's limit, told in a
    // plain sentence, and nothing reaches the shell.
    run.action("save", None);
    let (pid, _, _) = run.text_prompt();
    run.answer(UiEvent::Text(pid, "work".into()));
    let (pid, _) = run.confirm();
    run.answer(UiEvent::Confirmed(pid, true));
    let tip = run.result("Layout not saved");
    assert!(tip.contains("Try again in a few seconds"), "{tip}");
    assert!(run.no_call_for(Duration::from_millis(300)));

    // Later, yes replaces it.
    after_the_limit(saved_at);
    run.action("save", None);
    let (pid, _, _) = run.text_prompt();
    run.answer(UiEvent::Text(pid, "work".into()));
    let (pid, _) = run.confirm();
    run.answer(UiEvent::Confirmed(pid, true));
    let (token, call) = run.call();
    assert_eq!(call, WindowCall::LayoutText);
    run.reply(token, WindowAnswer::LayoutText(TWO.into()));
    run.result("Saved layout work");
    assert_eq!(read_layout("work").as_deref(), Some(TWO));

    // Dismissing the name prompt does nothing.
    run.action("save", None);
    let (pid, _, _) = run.text_prompt();
    run.answer(UiEvent::Cancelled(pid));
    assert!(run.no_call_for(Duration::from_millis(500)));
}

#[test]
fn applying_offers_the_saved_layouts_and_opens_the_one_chosen() {
    if !isolated("applying_offers_the_saved_layouts_and_opens_the_one_chosen") {
        return;
    }
    let mut run = Run::start(&[], 0);

    run.action("apply", None);
    let tip = run.result("No saved layouts");
    assert!(tip.starts_with("You have no saved layouts yet."), "{tip}");

    write_layout("work", PLAIN);
    write_layout("dev", ONE_PROGRAM);

    // A name in the argument that is no name: refused before any call.
    run.action("apply", Some("../x"));
    let tip = run.result("Layout not opened");
    assert!(tip.contains("\u{201c}/\u{201d}"), "{tip}");
    assert!(run.no_call_for(Duration::from_millis(300)));

    // The list, with what each layout holds; dismissing it opens nothing.
    run.action("apply", None);
    let (pid, items) = run.pick();
    let names: Vec<&str> = items.iter().map(|i| i.0.as_str()).collect();
    assert_eq!(names, ["dev", "work"]);
    assert_eq!(items[0].1, "dev");
    assert_eq!(
        items[0].2.as_deref(),
        Some("1 window, 1 pane, starts 1 program")
    );
    assert!(!items[1].2.as_deref().unwrap().contains("program"));
    run.answer(UiEvent::Cancelled(pid));
    assert!(run.no_call_for(Duration::from_millis(500)));

    // Chosen: a bundled plugin is not asked about the program; the shell
    // gets the file of that name and the hash of the bytes that were read.
    run.action("apply", None);
    let (pid, _) = run.pick();
    run.answer(UiEvent::Picked(pid, "dev".into()));
    let (token, call) = run.call();
    let WindowCall::ApplyLayout { path, file_hash } = call else {
        panic!("not an apply call: {call:?}")
    };
    assert_eq!(path, layouts_dir().join("dev.toml"));
    assert_eq!(file_hash.as_slice(), Sha256::digest(ONE_PROGRAM).as_slice());
    run.reply(token, WindowAnswer::Count(1));
    let applied_at = Instant::now();
    let tip = run.result("Opened layout dev");
    assert_eq!(tip, "Opened 1 window from the layout dev.");

    // A name with no file, from a key binding's argument.
    after_the_limit(applied_at);
    run.action("apply", Some("nope"));
    let tip = run.result("Layout not opened");
    assert_eq!(tip, "There is no saved layout named nope.");
    assert!(run.no_call_for(Duration::from_millis(300)));
}

#[test]
fn restore_is_listed_while_there_is_something_to_bring_back() {
    if !isolated("restore_is_listed_while_there_is_something_to_bring_back") {
        return;
    }
    let mut run = Run::start(&[], 2);
    let end = Instant::now() + WAIT;
    while !run.restore_listed() {
        assert!(Instant::now() < end, "the restore entry is not listed");
        std::thread::sleep(Duration::from_millis(5));
    }
    // The question at start is the core's: the plugin asks nothing.
    let asked: Vec<PluginRequest> = run
        .kit
        .requests()
        .into_iter()
        .filter(|r| {
            matches!(
                r,
                PluginRequest::Confirm { .. }
                    | PluginRequest::TextPrompt { .. }
                    | PluginRequest::Pick { .. }
                    | PluginRequest::Notify { .. }
            )
        })
        .collect();
    assert!(asked.is_empty(), "{asked:#?}");

    // A window opened: the plugin looks again and keeps the entry.
    *run.kit.fake.panes.windows.lock().unwrap() = vec![window(1)];
    run.kit
        .host()
        .window_event(WindowEvent::Opened(WindowId(1)));
    let (token, call) = run.call();
    assert_eq!(call, WindowCall::RestorePending);
    run.reply(token, WindowAnswer::Count(2));
    run.kit.wait_idle();
    assert!(run.restore_listed());

    // Restoring brings them back and takes the entry away.
    run.action("restore", None);
    let (token, call) = run.call();
    assert_eq!(call, WindowCall::RestorePending);
    run.reply(token, WindowAnswer::Count(2));
    let (token, call) = run.call();
    assert_eq!(call, WindowCall::Restore);
    run.reply(token, WindowAnswer::Count(2));
    let tip = run.result("Restoring 2 windows");
    assert_eq!(tip, "Restoring 2 windows from last time.");
    run.kit.wait_idle();
    assert!(!run.restore_listed());

    // Nothing left: said so, and no restore is asked for.
    run.action("restore", None);
    let (token, call) = run.call();
    assert_eq!(call, WindowCall::RestorePending);
    run.reply(token, WindowAnswer::Count(0));
    let tip = run.result("No windows from last time");
    assert_eq!(tip, "There are no windows from last time to restore.");
    assert!(run.no_call_for(Duration::from_millis(500)));
}

#[test]
fn the_layout_last_follows_the_windows_once_they_are_quiet() {
    if !isolated("the_layout_last_follows_the_windows_once_they_are_quiet") {
        return;
    }
    // Off (the default): window events save nothing.
    {
        let mut run = Run::start(&[], 0);
        *run.kit.fake.panes.windows.lock().unwrap() = vec![window(1)];
        run.kit
            .host()
            .window_event(WindowEvent::Opened(WindowId(1)));
        run.kit
            .host()
            .window_event(WindowEvent::Changed(WindowId(1)));
        assert!(run.no_call_for(Duration::from_secs(3)));
        assert_eq!(read_layout("last"), None);
    }

    // On, after one quiet second. Turning it on with no window open saves
    // nothing.
    let mut run = Run::start(&[("keep_last", "true"), ("last_wait_seconds", "1")], 0);
    assert!(run.no_call_for(Duration::from_secs(2)));

    *run.kit.fake.panes.windows.lock().unwrap() = vec![window(1), window(2)];
    run.kit
        .host()
        .window_event(WindowEvent::Opened(WindowId(1)));
    run.kit
        .host()
        .window_event(WindowEvent::Opened(WindowId(2)));
    let (token, call) = run.call();
    let first = Instant::now();
    assert_eq!(call, WindowCall::LayoutText);
    run.reply(token, WindowAnswer::LayoutText(PLAIN.into()));
    let end = Instant::now() + WAIT;
    while read_layout("last").as_deref() != Some(PLAIN) {
        assert!(Instant::now() < end, "last was not written");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Changes right after a save wait for the host's 10 seconds; the
    // plugin does not try in between.
    run.kit
        .host()
        .window_event(WindowEvent::Changed(WindowId(1)));
    run.kit
        .host()
        .window_event(WindowEvent::Changed(WindowId(2)));
    assert!(run.no_call_for(Duration::from_secs(5)));
    let (token, call) = run.call();
    assert_eq!(call, WindowCall::LayoutText);
    assert!(
        first.elapsed() >= Duration::from_secs(10),
        "a second save after {:?}",
        first.elapsed()
    );
    run.reply(token, WindowAnswer::LayoutText(TWO.into()));
    let end = Instant::now() + WAIT;
    while read_layout("last").as_deref() != Some(TWO) {
        assert!(Instant::now() < end, "last was not replaced");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Nothing changed since: nothing more is saved. Focus is no change.
    run.kit
        .host()
        .window_event(WindowEvent::Focused(WindowId(2)));
    assert!(run.no_call_for(Duration::from_secs(13)));
}
