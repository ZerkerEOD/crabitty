//! `repos` typed at a prompt, end to end: the real launcher (on Windows its
//! console build, which is what a console runs), copied into a private
//! folder with a private config, beside a stand-in for the plugin's
//! program. Nothing of this account is read and no window opens.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A program of this workspace, built beside the test.
fn built(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target dir")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("repos-word-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home", "config", "state"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let name = if cfg!(windows) {
            crabitty_brand::CONSOLE_BINARY_NAME
        } else {
            crabitty_brand::BINARY_NAME
        };
        // A copy, not a link: the launcher looks beside where it really is.
        std::fs::copy(built(name), root.join("bin").join(Self::launcher()))
            .expect("copy the launcher (build it first)");
        Self(root)
    }

    fn launcher() -> String {
        if cfg!(windows) {
            format!("{}.com", crabitty_brand::BINARY_NAME)
        } else {
            crabitty_brand::BINARY_NAME.to_owned()
        }
    }

    fn config(&self, text: &str) {
        std::fs::write(self.0.join("config").join("config.toml"), text).unwrap();
    }

    /// Puts a program where the plugin's own is installed. It answers with
    /// its arguments in some form and status 2: on Unix a script, on
    /// Windows the helper program, which refuses `screen` by name.
    fn plugin(&self) {
        let dir = self
            .0
            .join("bin/plugins")
            .join(crabitty_launch::REPOSITORIES_ID)
            .join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join(format!(
            "{}{}",
            crabitty_launch::REPOSITORIES_PROGRAM,
            std::env::consts::EXE_SUFFIX
        ));
        #[cfg(windows)]
        std::fs::copy(built(crabitty_brand::HELPER_BINARY_NAME), &program).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(&program, "#!/bin/sh\necho \"got $*\" >&2\nexit 2\n").unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let mut c = Command::new(self.0.join("bin").join(Self::launcher()));
        c.args(args)
            .env_clear()
            .env(
                format!("{}_CONFIG", crabitty_brand::ENV_PREFIX),
                self.0.join("config").join("config.toml"),
            )
            .stdin(Stdio::null());
        for v in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
            c.env(v, self.0.join("home"));
        }
        for v in ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"] {
            c.env(v, self.0.join("state"));
        }
        for v in ["XDG_CACHE_HOME", "XDG_RUNTIME_DIR"] {
            c.env(v, self.0.join("state"));
        }
        // Windows programs do not start without them.
        for v in ["SystemRoot", "SystemDrive", "TEMP", "TMP"] {
            if let Some(x) = std::env::var_os(v) {
                c.env(v, x);
            }
        }
        let Output {
            status,
            stdout,
            stderr,
        } = c.output().expect("run the launcher");
        let text = |b: Vec<u8>| String::from_utf8_lossy(&b).replace("\r\n", "\n");
        (status.code(), text(stdout), text(stderr))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// Broken, the word would not reach the plugin's program, would open a
// plugin the person switched off, or would fail without a word. One test:
// a second one starting a program while this one writes an executable
// would hold that file open.
#[test]
fn the_word_opens_the_screen_or_says_why_not() {
    let s = Sandbox::new();
    let off = "The Repositories plugin is switched off.\n";
    // The program is not there.
    s.config("");
    let (code, out, err) = s.run(&["repos"]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(err.contains("was not found"), "{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
    // It is there, and gets the words.
    s.plugin();
    let (code, _, err) = s.run(&["repos", "some folder", "--page", "activity"]);
    assert_eq!(code, Some(2), "the program's own status: {err}");
    if cfg!(windows) {
        assert!(err.contains("`screen`"), "{err}");
    } else {
        assert_eq!(err, "got screen --at some folder --page activity\n");
    }
    // Switched off, alone or with every plugin.
    s.config(&format!(
        "[plugins]\ndisabled = [\"{}\"]\n",
        crabitty_launch::REPOSITORIES_ID
    ));
    assert_eq!(s.run(&["repos"]), (Some(1), String::new(), off.to_owned()));
    s.config("[plugins]\nenabled = false\n");
    assert_eq!(s.run(&["repos"]), (Some(1), String::new(), off.to_owned()));
    // The usage needs neither.
    let (code, out, err) = s.run(&["repos", "--help"]);
    assert_eq!((code, err.as_str()), (Some(0), ""));
    assert!(
        out.starts_with("usage: ") && out.contains("[FOLDER]"),
        "{out}"
    );
    let (code, out, err) = s.run(&["repos", "--no-such-option"]);
    assert_eq!((code, out.as_str()), (Some(2), ""));
    assert!(err.contains("--no-such-option"), "{err}");
}
