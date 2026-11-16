//! Launch logic shared by the executable (`src/main.rs`) and, on Linux,
//! the GTK host binary (`crates/gui`): daily-driver spec section 10.
//!
//! ```text
//! launcher (Linux)                         one executable (Windows)
//! parse ─ --version/--help/+cmd: answer    parse ─ same
//!   │ bypass or instance.mode=multiple ──► exec GUI          ──► run shell
//!   ▼
//! forward() to the endpoint
//!   ├ Done ─────────────────────────────► exit 0
//!   ├ Failed(message) ──────────────────► print, exit 1
//!   ├ NoInstance ───────────────────────► exec GUI (it may serve)   run shell (may serve)
//!   └ unresponsive / protocol / version ► warn; exec GUI --new-instance   run shell, no server
//! ```
//!
//! The GUI side ([`bind_instance`]) binds the endpoint before the toolkit
//! starts; when another launch won the race to bind, it forwards its own
//! request to that instance instead ([`ServerRole::Joined`]).

#![forbid(unsafe_code)]

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use hermitty_config::model::InstanceMode;
use hermitty_core::LaunchOptions;
use hermitty_core::launch::ImportTheme;
use hermitty_ipc::{IpcError, OpenRequest, OsBytes, Request, Response};

/// This build's version, as the IPC hello carries it.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// `<product> <version>`.
pub fn version_line() -> String {
    format!("{} {}", hermitty_brand::PRODUCT_NAME, APP_VERSION)
}

/// `instance.mode` from the startup cache, when the cache is valid for the
/// current config files (spec 10.1: a cache miss tries the endpoint
/// anyway, which costs only a failed connect).
pub fn cached_instance_mode() -> Option<InstanceMode> {
    let path = hermitty_core::cache::default_path()?;
    let sources = hermitty_config::Sources::platform_default(None);
    hermitty_core::cache::load_for(&path, sources.fingerprint()).map(|c| c.config.instance.mode)
}

/// Whether this launch talks to (or becomes) the single instance: not
/// bypassed by an option, and not `instance.mode = "multiple"`.
pub fn uses_instance(options: &LaunchOptions) -> bool {
    !options.bypasses_instance() && cached_instance_mode() != Some(InstanceMode::Multiple)
}

/// The request a launch sends: `-e`, the working directory
/// (`--working-directory`, made absolute, else this process's current
/// directory, so the new window starts where a separate process would),
/// `--profile`, `--tab`, and the activation token. Never the environment.
pub fn open_request(options: &LaunchOptions) -> Request {
    let cwd = match &options.working_directory {
        Some(d) => std::path::absolute(d).ok(),
        None => std::env::current_dir().ok(),
    };
    Request::Open(OpenRequest {
        command: options
            .command
            .iter()
            .map(|a| OsBytes::from_os_str(a))
            .collect(),
        working_directory: cwd.map(|d| OsBytes::from_os_str(d.as_os_str())),
        profile: options.profile.clone(),
        as_tab: options.tab.then_some(true),
        activation_token: hermitty_ipc::activation_token_from_env(),
    })
}

/// What the client side of a launch decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Forwarded {
    /// The instance opened the window: exit 0.
    Done,
    /// The instance refused (message for the user): exit 1.
    Failed(String),
    /// Nothing listens (or no single-instance support here): start the
    /// GUI, which may become the instance.
    NoInstance,
    /// The endpoint exists but could not be used (hung, other version,
    /// untrusted, protocol error): warn once and start a separate process
    /// that does not serve (`--new-instance` semantics, spec 10.4).
    Separate(String),
}

impl Forwarded {
    fn from(result: Result<Response, IpcError>) -> Self {
        match result {
            Ok(Response::Done) => Self::Done,
            Ok(Response::Failed(m)) => Self::Failed(m),
            Err(IpcError::NoInstance | IpcError::Unsupported) => Self::NoInstance,
            Err(e) => Self::Separate(e.to_string()),
        }
    }
}

/// Hands `options` to the running instance.
pub fn forward(options: &LaunchOptions) -> Forwarded {
    Forwarded::from(hermitty_ipc::connect(&open_request(options), APP_VERSION))
}

/// [`forward`] at an explicit endpoint, retrying "no instance" until
/// `patience` passed: after losing the race to bind, the winner holds the
/// lock but may not have bound its socket yet.
pub fn forward_patiently(
    endpoint: &Path,
    options: &LaunchOptions,
    patience: Duration,
) -> Forwarded {
    let start = Instant::now();
    let request = open_request(options);
    loop {
        let r = hermitty_ipc::connect_at(endpoint, &request, APP_VERSION);
        if matches!(r, Err(IpcError::NoInstance)) && start.elapsed() < patience {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        return Forwarded::from(r);
    }
}

/// Prints the client outcome (one line on standard error for a failure or
/// a warning) and returns the process's exit code; `Err(separate)` when
/// this process must start a window itself, `separate` meaning as a
/// process that does not serve (`--new-instance`).
pub fn report(outcome: Forwarded) -> Result<ExitCode, bool> {
    match outcome {
        Forwarded::Done => Ok(ExitCode::SUCCESS),
        Forwarded::Failed(m) => {
            eprintln!("{}: {m}", hermitty_brand::BINARY_NAME);
            Ok(ExitCode::FAILURE)
        }
        Forwarded::NoInstance => Err(false),
        Forwarded::Separate(why) => {
            eprintln!(
                "{}: {why}; starting a separate process",
                hermitty_brand::BINARY_NAME
            );
            Err(true)
        }
    }
}

/// The GUI process's role for the single instance.
#[derive(Debug)]
pub enum ServerRole {
    /// Bound: give the listener to the shell, which serves it after the
    /// first frame.
    Listening(hermitty_ipc::Listener),
    /// Another launch won the race to bind and handled this launch's
    /// request: exit with this code.
    Joined(ExitCode),
    /// Run without serving (no support here, an untrusted endpoint
    /// directory, or the winner could not be reached).
    Standalone,
}

/// Binds the endpoint for a GUI process that uses the instance (call
/// before the toolkit starts; spec 10.2). Prints one warning when the
/// endpoint is unusable.
pub fn bind_instance(options: &LaunchOptions) -> ServerRole {
    match hermitty_ipc::endpoint() {
        Ok(e) => bind_instance_at(&e, options),
        Err(_) => ServerRole::Standalone,
    }
}

/// [`bind_instance`] at an explicit endpoint (tests).
pub fn bind_instance_at(endpoint: &Path, options: &LaunchOptions) -> ServerRole {
    match hermitty_ipc::Listener::bind_at(endpoint) {
        Ok(l) => ServerRole::Listening(l),
        Err(IpcError::InstanceRunning) => {
            match report(forward_patiently(
                endpoint,
                options,
                hermitty_ipc::HELLO_TIMEOUT,
            )) {
                Ok(code) => ServerRole::Joined(code),
                Err(_) => ServerRole::Standalone,
            }
        }
        Err(IpcError::Unsupported) => ServerRole::Standalone,
        Err(e) => {
            eprintln!(
                "{}: single-instance mode is off for this process: {e}",
                hermitty_brand::BINARY_NAME
            );
            ServerRole::Standalone
        }
    }
}

/// Linux: the GTK host binary, next to this executable (after resolving
/// symlinks) or in `<prefix>/lib/<DIR_NAME>/` (ADR 0119 amendment).
pub fn gui_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    gui_binary_near(&exe)
}

/// [`gui_binary`] for an explicit launcher path (tests).
pub fn gui_binary_near(launcher: &Path) -> Option<PathBuf> {
    let dir = launcher.parent()?;
    let next = dir.join(hermitty_brand::GUI_BINARY_NAME);
    if next.is_file() {
        return Some(next);
    }
    let lib = dir
        .parent()?
        .join("lib")
        .join(hermitty_brand::DIR_NAME)
        .join(hermitty_brand::GUI_BINARY_NAME);
    lib.is_file().then_some(lib)
}

/// Linux: replaces this process with the GTK host, same arguments (with
/// `--new-instance` first when `separate`). Returns only on failure.
#[cfg(unix)]
pub fn exec_gui(args: &[std::ffi::OsString], separate: bool) -> ExitCode {
    use std::os::unix::process::CommandExt as _;
    let Some(gui) = gui_binary() else {
        eprintln!(
            "{}: {} not found next to the launcher or in <prefix>/lib/{}",
            hermitty_brand::BINARY_NAME,
            hermitty_brand::GUI_BINARY_NAME,
            hermitty_brand::DIR_NAME
        );
        return ExitCode::FAILURE;
    };
    let mut cmd = std::process::Command::new(&gui);
    if separate {
        cmd.arg("--new-instance");
    }
    let e = cmd.args(args).exec();
    eprintln!(
        "{}: cannot start {}: {e}",
        hermitty_brand::BINARY_NAME,
        gui.display()
    );
    ExitCode::FAILURE
}

/// Theme names: lower-case ASCII letters, digits and `-`, 1 to 64 bytes
/// (they become file names).
pub fn theme_name_is_valid(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
}

/// `<config dir>/themes`: next to the user config file.
fn themes_dir() -> Option<PathBuf> {
    let user = hermitty_config::Sources::platform_default(None).user?;
    Some(user.parent()?.join("themes"))
}

/// `+import-theme FILE [--name NAME] [--force]` (spec 9.4): converts a
/// scheme into `<config dir>/themes/<name>.toml`; never overwrites
/// without `--force`. Runs in this process, never in an instance.
pub fn import_theme(args: &ImportTheme) -> ExitCode {
    match import_theme_into(args, themes_dir()) {
        Ok(written) => {
            for p in written {
                println!("{}", p.display());
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}: +import-theme: {e}", hermitty_brand::BINARY_NAME);
            ExitCode::FAILURE
        }
    }
}

/// [`import_theme`] into an explicit directory (tests).
pub fn import_theme_into(args: &ImportTheme, dir: Option<PathBuf>) -> Result<Vec<PathBuf>, String> {
    let file_name = args
        .file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let format = hermitty_theme::import::detect(&file_name)
        .ok_or_else(|| format!("unknown scheme format: {}", args.file.display()))?;
    let mut bytes = Vec::new();
    std::fs::File::open(&args.file)
        .and_then(|f| {
            f.take(hermitty_theme::MAX_THEME_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|e| format!("{}: {e}", args.file.display()))?;
    let fallback = args
        .file
        .file_stem()
        .map(|s| {
            s.to_string_lossy()
                .to_ascii_lowercase()
                .replace([' ', '_'], "-")
        })
        .unwrap_or_default();
    let themes = hermitty_theme::import::import(&bytes, format, &fallback)
        .map_err(|e| format!("{}: {e}", args.file.display()))?;
    if args.name.is_some() && themes.len() != 1 {
        return Err(format!(
            "--name needs a file with one scheme; this one has {}",
            themes.len()
        ));
    }
    let dir = dir.ok_or("no config directory")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut written = Vec::new();
    for mut theme in themes {
        if let Some(n) = &args.name {
            theme.name = n.clone();
        }
        if !theme_name_is_valid(&theme.name) {
            return Err(format!(
                "invalid theme name {:?} (lower-case letters, digits and -; use --name)",
                theme.name
            ));
        }
        let path = dir.join(format!("{}.toml", theme.name));
        let mut open = std::fs::OpenOptions::new();
        open.write(true);
        if args.force {
            open.create(true).truncate(true);
        } else {
            open.create_new(true);
        }
        let mut f = open.open(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                format!("{} exists (use --force to replace it)", path.display())
            }
            _ => format!("{}: {e}", path.display()),
        })?;
        f.write_all(hermitty_theme::to_toml(&theme).as_bytes())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        written.push(path);
    }
    Ok(written)
}

/// `+terminfo` (spec 14.1): prints the terminfo source.
///
/// The source file (`terminfo/xterm-hermitty.terminfo`) is work package
/// WP-I's; until it exists this reports that the entry is not in this
/// build.
pub fn print_terminfo() -> ExitCode {
    eprintln!(
        "{}: +terminfo: the {} terminfo entry is not part of this build yet",
        hermitty_brand::BINARY_NAME,
        hermitty_brand::TERM_NAME
    );
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_carries_only_what_the_spec_lists() {
        let o = LaunchOptions {
            command: vec!["htop".into(), "-d".into(), "5".into()],
            working_directory: Some("/".into()),
            profile: Some("fish".into()),
            tab: true,
            ..LaunchOptions::default()
        };
        let Request::Open(r) = open_request(&o) else {
            panic!("open");
        };
        assert_eq!(r.command.len(), 3);
        assert_eq!(r.working_directory, Some(OsBytes(b"/".to_vec())));
        assert_eq!(r.profile.as_deref(), Some("fish"));
        assert_eq!(r.as_tab, Some(true));
        // Without --working-directory: our absolute current directory.
        let Request::Open(r) = open_request(&LaunchOptions::default()) else {
            panic!("open");
        };
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            r.working_directory,
            Some(OsBytes::from_os_str(cwd.as_os_str()))
        );
        assert_eq!(r.as_tab, None, "follows instance.open");
        assert!(r.command.is_empty());
    }

    #[test]
    fn relative_working_directory_is_made_absolute() {
        let o = LaunchOptions {
            working_directory: Some("sub".into()),
            ..LaunchOptions::default()
        };
        let Request::Open(r) = open_request(&o) else {
            panic!("open");
        };
        let expected = std::env::current_dir().unwrap().join("sub");
        assert_eq!(
            r.working_directory,
            Some(OsBytes::from_os_str(expected.as_os_str()))
        );
    }

    #[test]
    fn outcomes() {
        assert_eq!(Forwarded::from(Ok(Response::Done)), Forwarded::Done);
        assert_eq!(
            Forwarded::from(Ok(Response::Failed("no".into()))),
            Forwarded::Failed("no".into())
        );
        assert_eq!(
            Forwarded::from(Err(IpcError::NoInstance)),
            Forwarded::NoInstance
        );
        assert_eq!(
            Forwarded::from(Err(IpcError::Unsupported)),
            Forwarded::NoInstance
        );
        for e in [
            IpcError::Unresponsive,
            IpcError::Incompatible,
            IpcError::Untrusted("x".into()),
            IpcError::Protocol("x".into()),
        ] {
            assert!(matches!(Forwarded::from(Err(e)), Forwarded::Separate(_)));
        }
        assert!(report(Forwarded::Done).is_ok());
        assert_eq!(report(Forwarded::NoInstance), Err(false));
        assert_eq!(report(Forwarded::Separate("x".into())), Err(true));
    }

    #[test]
    fn gui_binary_locations() {
        let root = std::env::temp_dir().join(format!("launch-gui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let lib = root.join("lib").join(hermitty_brand::DIR_NAME);
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        let launcher = bin.join(hermitty_brand::BINARY_NAME);
        assert_eq!(gui_binary_near(&launcher), None);
        std::fs::write(lib.join(hermitty_brand::GUI_BINARY_NAME), b"").unwrap();
        assert_eq!(
            gui_binary_near(&launcher),
            Some(lib.join(hermitty_brand::GUI_BINARY_NAME))
        );
        std::fs::write(bin.join(hermitty_brand::GUI_BINARY_NAME), b"").unwrap();
        assert_eq!(
            gui_binary_near(&launcher),
            Some(bin.join(hermitty_brand::GUI_BINARY_NAME)),
            "next to the launcher first"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn theme_names() {
        assert!(theme_name_is_valid("dracula"));
        assert!(theme_name_is_valid("tokyo-night-2"));
        for bad in ["", "-x", "Dracula", "a/b", "../x", "a.b", &"a".repeat(65)] {
            assert!(!theme_name_is_valid(bad), "{bad}");
        }
    }

    #[test]
    fn import_theme_refuses_unknown_formats_and_missing_files() {
        let dir = std::env::temp_dir().join(format!("launch-themes-{}", std::process::id()));
        let args = |file: &str| ImportTheme {
            file: file.into(),
            name: None,
            force: false,
        };
        assert!(import_theme_into(&args("README"), Some(dir.clone())).is_err());
        assert!(import_theme_into(&args("/nonexistent/x.conf"), Some(dir.clone())).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
