//! The bundled Repositories plugin in the folders of an application
//! bundle, in the real plugin host with the system sandbox around it: the
//! host finds it by its data in `Contents/Resources/plugins`, starts its
//! plugin part through the bundle's plugin tool in `Contents/MacOS`, and
//! `own-program.open` names the bundle's own copy of its program, which is
//! then started as a window starts it, on a terminal, and shows its screen.
//!
//! The program is not looked for in `Contents/MacOS/plugins` by the host:
//! `scripts/macos/bundle.sh` says so where it offers that layout. The word
//! of the launcher that finds it in both is tested with the real bundle
//! (`scripts/macos/bundle-plugins-check.sh`).
//!
//! Needs the plugin tool and the `repositories` program beside the tests
//! (the workflow builds them) and the plugin's manifest; without one of
//! them it fails and says which.
#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::{
    BridgeStart, Invocation, PaneAccess, PaneAccessError, PaneFolder, PaneSnapshot, PluginBridge,
    PluginRequest, PluginState,
};
use crabitty_core::{LaunchOptions, Pane, PaneOptions, Waker};
use crabitty_plugin_host::{HostOptions, PluginHost};
use crabitty_plugin_package::store::Layout;

const ID: &str = "io.zerkersec.repositories";
/// A sandboxed start on a loaded runner; only reached on failure.
const SLOW: Duration = Duration::from_secs(60);

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

/// One focused pane whose shell is in this folder.
struct OnePane(PathBuf);

impl PaneAccess for OnePane {
    fn panes(&self) -> Vec<PaneSnapshot> {
        vec![PaneSnapshot {
            pane: PaneId(1),
            tab: TabId(1),
            window: WindowId(1),
            title: "shell".into(),
            cwd: Some(self.0.display().to_string()),
            foreground: None,
            profile: None,
            rows: 24,
            cols: 80,
            focused: true,
            integrated: true,
        }]
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Ok(Vec::new())
    }
    fn pane_folder(&self, pane: PaneId) -> Option<PaneFolder> {
        (pane == PaneId(1)).then(|| PaneFolder::Here(self.0.clone()))
    }
}

/// A folder of this test's own, short (sockets) and without links on the
/// way (the sandbox compares real paths), removed at the end.
struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let tmp = std::fs::canonicalize("/tmp").unwrap();
        let root = tmp.join(format!("appb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home", "work", "run", "config", "state", "data", "cache"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self(root)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A program of this build, beside the tests.
fn built(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let p = exe.parent().and_then(Path::parent).unwrap().join(name);
    assert!(p.is_file(), "{} is not built", p.display());
    p
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::copy(from, to).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
}

/// Waits for `f`, which looks at the host again and again.
fn until<T>(host: &mut PluginHost, what: &str, f: impl Fn(&mut PluginHost) -> Option<T>) -> T {
    let end = Instant::now() + SLOW;
    loop {
        if let Some(t) = f(host) {
            return t;
        }
        assert!(
            Instant::now() < end,
            "waiting for {what}; the plugin is {:?}",
            host.state(ID)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Runs `argv` in `cwd` on a terminal with private folders and waits until
/// it shows `text`.
fn shows(root: &Path, argv: &[String], cwd: &Path, text: &str) {
    let mut line = String::from("exec env -i TERM=xterm-256color PATH=/usr/bin:/bin SHELL=/bin/sh");
    for (name, folder) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_RUNTIME_DIR", "run"),
    ] {
        line.push_str(&format!(
            " {}",
            quote(&format!("{name}={}", root.join(folder).display()))
        ));
    }
    for a in argv {
        line.push(' ');
        line.push_str(&quote(a));
    }
    let mut command = crabitty_core::env::child_command(
        &crabitty_config::model::Shell::default(),
        &LaunchOptions::default(),
        &[],
    );
    command.program = "/bin/sh".into();
    command.args = vec!["-c".into(), line.into()];
    command.cwd = Some(cwd.to_path_buf());
    command.login = false;
    let mut options = PaneOptions {
        command,
        size: Default::default(),
        engine: Default::default(),
    };
    options.size.cols = 100;
    options.size.rows = 30;
    let pane = Pane::spawn_local(options, Arc::new(NoWake)).expect("a pseudoterminal");
    let end = Instant::now() + SLOW;
    loop {
        let rows: Vec<String> = {
            let t = pane.lock();
            (0..t.size().rows)
                .filter_map(|r| t.grid().active_row(r).map(|x| x.text()))
                .map(|r| r.trim_end().to_owned())
                .collect()
        };
        if rows.iter().any(|r| r.contains(text)) {
            println!("OBSERVED: the screen from the bundle:\n{}", rows.join("\n"));
            return;
        }
        assert!(
            Instant::now() < end,
            "no {text:?}; the terminal shows:\n{}",
            rows.join("\n")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Broken, the installed application would have no Repositories: the
/// plugin would not be found in the bundle, would not start in its box
/// there, would name another program than the bundle's own copy, or that
/// program would not start from where the bundle keeps it.
#[test]
fn the_plugin_and_its_screen_run_from_an_application_bundle() {
    let root = Root::new();
    let contents = root.0.join("Some App.app/Contents");
    let tool = contents
        .join("MacOS")
        .join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    copy(&built(crabitty_brand::PLUGIN_TOOL_BINARY_NAME), &tool);
    let bundled = contents.join("Resources/plugins");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/repositories");
    copy(
        &source.join("plugin.toml"),
        &bundled.join(ID).join("plugin.toml"),
    );
    let program = bundled.join(ID).join("bin/repositories");
    copy(&built("repositories"), &program);

    if !crabitty_core::trace::first_frame_presented() {
        crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "test");
    }
    let mut options = HostOptions::new(
        Layout {
            data: root.0.join("data"),
            state: root.0.join("state"),
            cache: root.0.join("cache"),
            config: root.0.join("config"),
            bundled: Some(bundled),
        },
        crabitty_config::model::Plugins::default(),
    );
    options.services.service.tool = Some(tool);
    options.services.service.home = Some(root.0.join("home"));
    options.services.service.runtime_dir = Some(root.0.join("run"));
    options.services.service.agent = false;
    let work = root.0.join("work");
    let mut host = PluginHost::new(options);
    host.start(BridgeStart {
        waker: Arc::new(NoWake),
        panes: Arc::new(OnePane(work.clone())),
        commands: Arc::new(crabitty_core::events::CommandLog::new()),
    })
    .expect("the host starts");
    host.ui_idle();
    until(&mut host, "the plugin to run", |h| {
        (h.state(ID) == Some(PluginState::Active)).then_some(())
    });

    let action = ActionRef::parse(&format!("{ID}.open")).expect("an action");
    host.run_action(
        &action,
        Invocation {
            window: Some(WindowId(1)),
            pane: Some(PaneId(1)),
        },
    )
    .expect("the action runs");
    let (token, argv, cwd, own) = until(&mut host, "a pane to be asked for", |h| {
        h.take_requests().into_iter().find_map(|r| match r {
            PluginRequest::OpenPane {
                token,
                argv,
                cwd,
                own,
                ..
            } => Some((token, argv.unwrap_or_default(), cwd, own)),
            _ => None,
        })
    });
    host.pane_opened(ID, token, Ok(PaneId(2)));
    println!("OBSERVED: the pane asked for: {argv:?} in {cwd:?}");
    assert!(own, "its own program");
    assert_eq!(argv.first().map(Path::new), Some(program.as_path()));
    assert_eq!(argv.get(1).map(String::as_str), Some("screen"));

    // No location is set in the private folders, so it asks for one.
    shows(&root.0, &argv, &work, "Where are your repositories?");
    host.shutdown();
}
