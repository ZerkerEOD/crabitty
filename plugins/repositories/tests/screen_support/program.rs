//! The real program with private folders, in a pseudoterminal (a
//! pseudoconsole on Windows) whose other end is our own engine.
//!
//! For a test of the whole: `Private::new("name")`, then
//! [`Private::config`], then [`Program::start`]. Nothing of the person's
//! own is reached: home, config, data, state, cache and runtime folders are
//! all in the private folder, and on Unix the environment holds nothing
//! else. [`Private::set`] adds a variable (a private daemon's socket).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::{LaunchOptions, Pane, PaneOptions, Waker};
use crabitty_vt_core::{Config, Size, Terminal};

use super::{Scratch, WAIT, rows, selected};

/// The program cargo built for these tests.
pub fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_repositories"))
}

/// Private folders and the environment that names them.
pub struct Private {
    pub root: Scratch,
    more: Vec<(String, OsString)>,
}

impl Private {
    pub fn new(name: &str) -> Self {
        let root = Scratch::new(name);
        for d in [
            "home", "config", "state", "data", "cache", "run", "bin", "work",
        ] {
            std::fs::create_dir_all(root.join(d)).expect("private folder");
        }
        Self {
            root,
            more: Vec::new(),
        }
    }

    /// Sets one more variable.
    pub fn set(&mut self, name: &str, value: impl Into<OsString>) {
        self.more.push((name.to_owned(), value.into()));
    }

    /// The config file the program reads.
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config").join("config.toml")
    }

    /// Writes the config file: the locations, more lines of the plugin's
    /// table, and the other plugins off (`others` switches them on).
    pub fn config(&self, folders: &[&Path], more: &str, others: bool) {
        let list: Vec<String> = folders
            .iter()
            .map(|p| serde_json::to_string(&p.to_string_lossy()).expect("a string"))
            .collect();
        let off = if others {
            String::new()
        } else {
            "[plugins]\ndisabled = [\"io.zerkersec.agents\", \"io.zerkersec.audit-log\"]\n\n"
                .to_owned()
        };
        let text = format!(
            "{off}[plugin.\"{}\"]\nfolders = [{}]\ngithub = false\n{more}\n",
            crabitty_plugin_repositories::PLUGIN_ID,
            list.join(", ")
        );
        std::fs::write(self.config_file(), text).expect("config file");
    }

    /// Makes a repository by hand, with no program: a branch and no commit.
    pub fn repository(&self, at: &Path, branch: &str) {
        let git = at.join(".git");
        for d in ["objects", "refs/heads"] {
            std::fs::create_dir_all(git.join(d)).expect("repository folder");
        }
        std::fs::write(git.join("HEAD"), format!("ref: refs/heads/{branch}\n")).expect("HEAD");
        std::fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .expect("config");
    }

    /// A program in the private `bin` folder that prints `says`, stays for
    /// a moment and ends; returns its path.
    pub fn speaker(&self, name: &str, says: &str) -> PathBuf {
        if cfg!(windows) {
            let p = self.root.join("bin").join(format!("{name}.cmd"));
            std::fs::write(&p, format!("@echo {says}\r\n@ping -n 3 127.0.0.1 >nul\r\n"))
                .expect("script");
            return p;
        }
        let p = self.root.join("bin").join(name);
        std::fs::write(&p, format!("#!/bin/sh\necho '{says}'\nsleep 2\n")).expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("mode");
        }
        p
    }

    /// A program in the private `bin` folder that says `READY`, reads a line,
    /// says it back as `GOT [the line]`, stays for a moment and ends.
    pub fn listener(&self, name: &str) -> PathBuf {
        let p = self.speaker(name, "");
        let text = if cfg!(windows) {
            "@set /p LINE=READY \r\n@echo GOT [%LINE%]\r\n@ping -n 3 127.0.0.1 >nul\r\n"
        } else {
            "#!/bin/sh\nprintf 'READY '\nread -r LINE\necho \"GOT [$LINE]\"\nsleep 2\n"
        };
        // Written over: the rights stay.
        std::fs::write(&p, text).expect("script");
        p
    }

    /// The environment.
    pub fn env(&self) -> Vec<(String, OsString)> {
        let d = |s: &str| self.root.join(s).into_os_string();
        let p = crabitty_brand::ENV_PREFIX;
        let mut v: Vec<(String, OsString)> = vec![
            ("HOME".into(), d("home")),
            ("USERPROFILE".into(), d("home")),
            ("XDG_CONFIG_HOME".into(), d("config")),
            ("XDG_CONFIG_DIRS".into(), d("config")),
            ("XDG_STATE_HOME".into(), d("state")),
            ("XDG_DATA_HOME".into(), d("data")),
            ("XDG_CACHE_HOME".into(), d("cache")),
            ("XDG_RUNTIME_DIR".into(), d("run")),
            ("APPDATA".into(), d("config")),
            ("LOCALAPPDATA".into(), d("data")),
            ("PROGRAMDATA".into(), d("data")),
            (format!("{p}_CONFIG"), self.config_file().into_os_string()),
            ("LANG".into(), "C.UTF-8".into()),
        ];
        if cfg!(not(windows)) {
            let mut path = d("bin");
            path.push(":/usr/bin:/bin");
            v.push(("PATH".into(), path));
            v.push(("TERM".into(), "xterm-256color".into()));
            v.push(("SHELL".into(), "/bin/sh".into()));
        }
        v.extend(self.more.iter().cloned());
        v
    }
}

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The program running.
pub struct Program {
    pub pane: Pane,
    size: (u16, u16),
}

impl Program {
    /// Starts `screen` with `args` in the private work folder. On Unix a
    /// shell starts it, and afterwards prints its exit code and the
    /// terminal's settings ([`Program::restored`]).
    pub fn start(private: &Private, args: &[&str], cols: u16, rows: u16) -> Self {
        let mut command = crabitty_core::env::child_command(
            &crabitty_config::model::Shell::default(),
            &LaunchOptions::default(),
            &[],
        );
        command.cwd = Some(private.root.join("work"));
        command.login = false;
        // The variables of the session the tests run in name the person's
        // own programs.
        let p = crabitty_brand::ENV_PREFIX;
        for k in ["SESSION", "PANE", "WINDOW"] {
            command.env.push((format!("{p}_{k}").into(), None));
        }
        if cfg!(windows) {
            for (k, v) in private.env() {
                command.env.push((k.into(), Some(v)));
            }
            command.program = binary().into_os_string();
            command.args = std::iter::once("screen")
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect();
        } else {
            let mut line = String::from("env -i");
            for (k, v) in private.env() {
                line.push(' ');
                line.push_str(&quote(&format!("{k}={}", v.to_string_lossy())));
            }
            line.push(' ');
            line.push_str(&quote(&binary().to_string_lossy()));
            line.push_str(" screen");
            for a in args {
                line.push(' ');
                line.push_str(&quote(a));
            }
            command.program = "/bin/sh".into();
            command.args = vec![
                "-c".into(),
                format!("{line}; s=$?; echo \"EXITED $s\"; stty -a; echo DONE; sleep 10").into(),
            ];
        }
        let mut opts = PaneOptions {
            command,
            size: Default::default(),
            engine: Config::default(),
        };
        opts.size.cols = cols;
        opts.size.rows = rows;
        Self {
            pane: Pane::spawn_local(opts, Arc::new(NoWake)).expect("a pseudoterminal"),
            size: (cols, rows),
        }
    }

    /// Changes the terminal's size.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.pane.lock().resize(Size::new(cols, rows));
        let mut opts = PaneOptions {
            command: Default::default(),
            size: Default::default(),
            engine: Config::default(),
        };
        opts.size.cols = cols;
        opts.size.rows = rows;
        self.pane.resize(opts.size);
        self.size = (cols, rows);
    }

    /// Bytes as the terminal sends them.
    pub fn typed(&self, s: &str) {
        self.pane.write(s.as_bytes().to_vec());
    }

    pub fn rows(&self) -> Vec<String> {
        rows(&self.pane.lock())
    }

    pub fn wait(&self, what: &str, f: impl Fn(&Terminal) -> bool) {
        let end = Instant::now() + WAIT;
        loop {
            if f(&self.pane.lock()) {
                return;
            }
            assert!(
                Instant::now() < end,
                "waiting for {what}; the terminal shows:\n{}",
                self.rows().join("\n")
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn shows(&self, text: &str) {
        self.wait(text, |t| rows(t).iter().any(|r| r.contains(text)));
    }

    pub fn hides(&self, text: &str) {
        self.wait(&format!("no {text}"), |t| {
            !rows(t).iter().any(|r| r.contains(text))
        });
    }

    pub fn selected(&self, text: &str) {
        self.wait(&format!("{text} selected"), |t| {
            selected(t).is_some_and(|r| r.contains(text))
        });
    }

    /// Unix: waits for the end and checks that the terminal is as it was;
    /// returns the exit code.
    #[cfg(unix)]
    pub fn restored(&self) -> i32 {
        use crabitty_vt_core::input::MouseTracking;
        self.shows("DONE");
        let t = self.pane.lock();
        let screen = rows(&t).join("\n");
        assert_eq!(
            t.active_screen(),
            crabitty_vt_core::Screen::Primary,
            "{screen}"
        );
        let m = t.input_modes();
        assert_eq!(m.mouse_tracking, MouseTracking::Off, "mouse\n{screen}");
        assert!(!m.bracketed_paste && !m.focus_reporting, "{screen}");
        assert_eq!(m.kitty.0, 0, "keyboard flags\n{screen}");
        let words: Vec<&str> = screen.split_whitespace().collect();
        for flag in ["icanon", "echo", "isig", "icrnl", "opost"] {
            assert!(words.contains(&flag), "{flag} not restored\n{screen}");
        }
        screen
            .lines()
            .find_map(|l| l.trim().strip_prefix("EXITED "))
            .and_then(|c| c.trim().parse().ok())
            .expect("an exit code")
    }
}
