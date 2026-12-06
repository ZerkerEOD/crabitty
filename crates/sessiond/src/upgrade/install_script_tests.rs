//! The install scripts' offer to update a running daemon
//! (`scripts/install-linux.sh` on Linux, `scripts/macos/install.sh` on
//! macOS), run into a private folder with stand-in programs. The stand-in
//! launcher answers `sessiond --status` as a running or a stopped daemon
//! would and `sessiond --upgrade` as a daemon that hands over or refuses,
//! and writes down every command it is given.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn script() -> PathBuf {
    if cfg!(target_os = "macos") {
        repo().join("scripts/macos/install.sh")
    } else {
        repo().join("scripts/install-linux.sh")
    }
}

fn program(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The stand-in launcher: every command line goes to `$STUB_LOG`;
/// `sessiond --status` exits `$STUB_STATUS` (0: a daemon answers);
/// `sessiond --upgrade` hands over, or refuses when `$STUB_REFUSE` is 1.
const LAUNCHER: &str = "#!/bin/sh\n\
echo \"$*\" >> \"$STUB_LOG\"\n\
case \"$*\" in\n\
\"sessiond --status\") exit \"${STUB_STATUS:-0}\" ;;\n\
\"sessiond --upgrade\")\n\
    if [ \"${STUB_REFUSE:-0}\" = 1 ]; then\n\
        echo \"stub: upgrade: refused for the test\" >&2\n\
        exit 1\n\
    fi\n\
    echo \"stub: the session daemon was handed over to process 42\"\n\
    exit 0 ;;\n\
esac\n\
exit 0\n";

/// A private folder with the stand-in programs the script installs.
struct Place {
    dir: PathBuf,
}

impl Place {
    fn new() -> Self {
        let dir = crate::testing::private_root()
            .unwrap()
            .canonicalize()
            .unwrap();
        let bin = dir.join("built");
        program(&bin.join(crabitty_brand::BINARY_NAME), LAUNCHER);
        for name in [
            crabitty_brand::HELPER_BINARY_NAME,
            crabitty_brand::GUI_BINARY_NAME,
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
        ] {
            program(&bin.join(name), "#!/bin/sh\nexit 0\n");
        }
        // The bundled plugins' programs (Linux lays them out).
        for d in std::fs::read_dir(repo().join("plugins")).unwrap() {
            let d = d.unwrap().path();
            let Some(manifest) = [d.join("plugin.toml"), d.join("pkg").join("plugin.toml")]
                .into_iter()
                .find(|m| m.is_file())
            else {
                continue;
            };
            let value: toml::Table = std::fs::read_to_string(&manifest).unwrap().parse().unwrap();
            let linux = value
                .get("entry")
                .and_then(|e| e.get("linux"))
                .and_then(|l| l.as_str());
            if let Some(e) = linux {
                program(
                    &bin.join(Path::new(e).file_name().unwrap()),
                    "#!/bin/sh\nexit 0\n",
                );
            }
        }
        for sub in ["home", "config", "data", "state", "cache", "run", "agents"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Self { dir }
    }

    fn prefix(&self) -> PathBuf {
        // Not under the home's `.local`: the Linux script then leaves the
        // user's service manager alone.
        self.dir.join("prefix")
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// `install` with `vars` set; the log is emptied first.
    fn install(&self, vars: &[(&str, &str)]) -> Output {
        let _ = std::fs::remove_file(self.dir.join("log"));
        let d = |s: &str| self.dir.join(s);
        let mut c = Command::new("bash");
        c.arg(script())
            .arg("install")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", d("home"))
            .env("XDG_CONFIG_HOME", d("config"))
            .env("XDG_DATA_HOME", d("data"))
            .env("XDG_STATE_HOME", d("state"))
            .env("XDG_CACHE_HOME", d("cache"))
            .env("XDG_RUNTIME_DIR", d("run"))
            .env("PREFIX", self.prefix())
            .env("AGENTS_DIR", d("agents"))
            .env("TERMINFO_DIR", self.prefix().join("share/terminfo"))
            .env("NO_BUILD", "1")
            .env("BIN_DIR", d("built"))
            .env("STUB_LOG", d("log"))
            .stdin(std::process::Stdio::null());
        for (k, v) in vars {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "install with {vars:?}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// Broken, this shows an install script that runs the update without
/// being told to, does not run it when told to, hides its result, fails
/// the install because the update was refused, offers it when no daemon
/// answers, or gives the launcher any command but the status and the
/// update (a script must never stop the daemon or end a session).
#[test]
fn the_install_scripts_offer_the_update_and_run_it_only_when_told() {
    let p = Place::new();
    let launcher = p.prefix().join("bin").join(crabitty_brand::BINARY_NAME);
    let status = "sessiond --status".to_owned();
    let upgrade = "sessiond --upgrade".to_owned();

    // No daemon answers: nothing is offered.
    let (out, _) = text(&p.install(&[("STUB_STATUS", "4")]));
    assert!(!out.contains("session daemon is running"), "{out}");
    assert_eq!(p.log(), vec![status.clone()]);

    // A daemon answers, nothing said, no terminal: the command is shown,
    // not run.
    let (out, _) = text(&p.install(&[]));
    assert!(out.contains("A session daemon is running"), "{out}");
    assert!(
        out.contains(&format!(
            "To update it without ending a session, run: {} sessiond --upgrade",
            launcher.display()
        )),
        "{out}"
    );
    assert_eq!(p.log(), vec![status.clone()]);
    p.install(&[("UPGRADE_DAEMON", "0")]);
    assert_eq!(p.log(), vec![status.clone()]);

    // Told to: run, and its answer printed.
    let (out, _) = text(&p.install(&[("UPGRADE_DAEMON", "1")]));
    assert_eq!(p.log(), vec![status.clone(), upgrade.clone()]);
    assert!(out.contains("handed over to process 42"), "{out}");
    assert!(
        out.contains("The session daemon was updated; your sessions kept running."),
        "{out}"
    );

    // Refused: the reason and what it means are printed, the install
    // still succeeds.
    let (_, err) = text(&p.install(&[("UPGRADE_DAEMON", "1"), ("STUB_REFUSE", "1")]));
    assert_eq!(p.log(), vec![status, upgrade]);
    assert!(err.contains("refused for the test"), "{err}");
    assert!(
        err.contains("The session daemon was not updated and goes on serving your sessions."),
        "{err}"
    );
}

/// Broken, this shows an install writing the session program in place
/// (the same file, which a running daemon or an upgrade's check could see
/// half written) or leaving its temporary name behind: each install must
/// put a new file under the name in one rename.
#[test]
fn an_install_puts_a_new_session_program_under_its_name() {
    use std::os::unix::fs::MetadataExt as _;
    let p = Place::new();
    let session = p
        .prefix()
        .join("lib")
        .join(crabitty_brand::DIR_NAME)
        .join(crabitty_brand::SESSION_BINARY_NAME);
    p.install(&[("STUB_STATUS", "4")]);
    let first = std::fs::metadata(&session).unwrap().ino();
    // A daemon started from it holds it open, as a running program does.
    let held = std::fs::File::open(&session).unwrap();
    p.install(&[("STUB_STATUS", "4")]);
    let second = std::fs::metadata(&session).unwrap().ino();
    assert_ne!(first, second, "the second install made a new file");
    assert_eq!(
        held.metadata().unwrap().ino(),
        first,
        "the old file is intact"
    );
    let part = PathBuf::from(format!("{}.part", session.display()));
    assert!(!part.exists(), "{} left behind", part.display());
}
