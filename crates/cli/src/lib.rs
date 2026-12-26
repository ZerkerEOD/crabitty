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

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crabitty_config::model::InstanceMode;
use crabitty_core::LaunchOptions;
use crabitty_core::launch::{ImportTheme, SessionCommand};
use crabitty_ipc::{IpcError, OpenRequest, OsBytes, Request, Response};

pub mod helper;
mod layout;
mod repos;

pub use layout::{EXIT_REFUSED, LAYOUT_WORD, layout_words, run_layout_command};
pub use repos::{
    REPOS_WORD, REPOSITORIES_ID, REPOSITORIES_PROGRAM, Repos, bundled_program_candidates,
    parse_repos, repos_usage, repos_words, repositories_on, run_repos_command,
};

/// This build's version, as the IPC hello carries it.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// `<product> <version> (build <id>)`: the id is the build's commit, or
/// what a distribution build set (`crabitty_brand::BUILD_ID`).
pub fn version_line() -> String {
    format!(
        "{} {} (build {})",
        crabitty_brand::PRODUCT_NAME,
        APP_VERSION,
        crabitty_brand::BUILD_ID
    )
}

/// `instance.mode` from the startup cache, when the cache is valid for the
/// current config files (spec 10.1: a cache miss tries the endpoint
/// anyway, which costs only a failed connect).
pub fn cached_instance_mode() -> Option<InstanceMode> {
    let path = crabitty_core::cache::default_path()?;
    let sources = crabitty_config::Sources::platform_default(None);
    crabitty_core::cache::load_for(&path, sources.fingerprint()).map(|c| c.config.instance.mode)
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
    if let Some(start) = &options.layout {
        return Request::LayoutApply {
            path: OsBytes::from_os_str(start.path.as_os_str()),
            file_hash: start.file_hash,
            user: start.user,
        };
    }
    if let Some(w) = &options.session {
        return open_session_request(w, options);
    }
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
        activation_token: crabitty_ipc::activation_token_from_env(),
    })
}

/// The request for a session window (remote-sessions spec 8.3): the
/// version-2 `OpenSession`, or with a note for the new window
/// (`--session-note`) the version-5 `OpenSessionNoted` that carries the
/// same request and the note, cleaned and cut to the cap. An instance
/// older than version 5 is sent the plain `OpenSession` instead
/// (`crabitty_ipc::Request::for_version`): the window opens without the
/// note. A new session's first pane takes `--profile`, the directory
/// (made absolute for the local daemon; as written for a remote host,
/// whose shell resolves it) and `-e`; nothing else of the launch and never
/// the environment travels.
pub fn open_session_request(
    w: &crabitty_core::launch::SessionWindow,
    options: &LaunchOptions,
) -> Request {
    let new = w.new;
    let cwd = options.working_directory.as_ref().filter(|_| new).map(|d| {
        if w.host.is_none() {
            std::path::absolute(d).unwrap_or_else(|_| d.clone())
        } else {
            d.clone()
        }
    });
    let open = crabitty_ipc::OpenSessionRequest {
        host: w.host.clone(),
        session: w.session.clone(),
        new,
        tmux: w.tmux,
        read_only: w.read_only,
        independent: w.independent,
        profile: options.profile.clone().filter(|_| new),
        working_directory: cwd.map(|d| OsBytes::from_os_str(d.as_os_str())),
        command: if new {
            options
                .command
                .iter()
                .map(|a| OsBytes::from_os_str(a))
                .collect()
        } else {
            Vec::new()
        },
        activation_token: crabitty_ipc::activation_token_from_env(),
    };
    // Cleaned as the GUI's command line cleans it, so the instance gets
    // what a separate process would have shown; `clean_note` keeps it
    // within NOTE_MAX, the IPC cap.
    let note = w
        .note
        .as_deref()
        .and_then(crabitty_core::launch::clean_note);
    match note {
        Some(note) => Request::OpenSessionNoted {
            open,
            note: Some(note),
        },
        None => Request::OpenSession(open),
    }
}

/// The launch options of a `--window` session command: the session window
/// plus, for `new`, the first pane's profile, directory and program.
pub fn session_window_options(cmd: &SessionCommand) -> Option<LaunchOptions> {
    let w = cmd.window()?;
    let mut o = LaunchOptions {
        session: Some(w),
        ..LaunchOptions::default()
    };
    if let SessionCommand::New(n) = cmd {
        o.profile.clone_from(&n.profile);
        o.working_directory.clone_from(&n.cwd);
        o.command.clone_from(&n.command);
    }
    Some(o)
}

/// The GUI's command line for a session window (what the launcher passes
/// when it starts the GUI itself): the `--session*` options, then
/// `--profile`, `--working-directory` and `-e ARGV` of a new session.
pub fn session_gui_args(options: &LaunchOptions) -> Vec<std::ffi::OsString> {
    let mut a = options
        .session
        .as_ref()
        .map(crabitty_core::launch::SessionWindow::gui_args)
        .unwrap_or_default();
    if let Some(p) = &options.profile {
        a.extend(["--profile".into(), p.into()]);
    }
    if let Some(d) = &options.working_directory {
        a.extend(["--working-directory".into(), d.as_os_str().to_owned()]);
    }
    if !options.command.is_empty() {
        a.push("-e".into());
        a.extend(options.command.iter().cloned());
    }
    a
}

/// The session executable (remote-sessions spec 3.1): next to this
/// executable, else in `<prefix>/lib/<DIR_NAME>/`, as the plugin tool,
/// else on Windows in the installer's folder of this version
/// (`crabitty_config::dirs::helper_candidates`). Windows adds `.exe`.
pub fn session_binary_near(launcher: &Path) -> Option<PathBuf> {
    helper_program_near(launcher, crabitty_brand::SESSION_BINARY_NAME)
}

/// The helper program `name` (without the platform's suffix) of the
/// executable `launcher`, in the folders
/// `crabitty_config::dirs::helper_candidates` gives, in their order: the
/// first that holds the file. Windows adds `.exe`.
pub fn helper_program_near(launcher: &Path, name: &str) -> Option<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let dir = launcher.parent()?;
    crabitty_config::dirs::helper_candidates(
        dir,
        std::env::consts::OS,
        crabitty_config::dirs::VERSION,
    )
    .into_iter()
    .map(|d| d.join(&name))
    .find(|p| p.is_file())
}

/// Runs a session command that is not a `--window` one (spec 8.1): checks
/// that the in-terminal client has a terminal (spec 8.3), then hands the
/// words to the session executable (Unix: `exec`, so its exit status is
/// ours; Windows: run and wait). The launcher links no session code.
pub fn run_session_command(cmd: &SessionCommand, args: &[std::ffi::OsString]) -> ExitCode {
    use crabitty_core::launch::exit_code;
    use std::io::IsTerminal as _;
    let Some(argv) = crabitty_core::launch::session_argv(cmd, args) else {
        return ExitCode::from(exit_code::USAGE);
    };
    if let Err(m) = crabitty_core::launch::terminal_check(
        cmd,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    ) {
        // A hook prints nothing of its own (spec 16.3); it never reaches
        // this check, which only the in-terminal client has.
        eprintln!("{}: {m}", crabitty_brand::BINARY_NAME);
        return ExitCode::from(exit_code::FAILURE);
    }
    let hook = matches!(cmd, SessionCommand::Hook(_));
    let exe = std::env::current_exe()
        .ok()
        .and_then(|exe| session_binary_near(&exe));
    let Some(exe) = exe else {
        if hook {
            // Fail open, silently (spec 16.3).
            return ExitCode::SUCCESS;
        }
        eprintln!(
            "{}: {} not found next to the launcher or in <prefix>/lib/{}",
            crabitty_brand::BINARY_NAME,
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::DIR_NAME
        );
        return ExitCode::from(exit_code::FAILURE);
    };
    exec_session(&exe, &argv, hook)
}

/// The first words of the Phase 6 commands (supporter-services spec 16)
/// that the launcher hands to the session executable's `ctl` unparsed:
/// their own parser there owns the words (and reads every secret from
/// standard input, never from an argument). `notify push` joins them; the
/// other `notify` words stay the launcher's session commands. `access`
/// (session sharing) and `history` (the history search, which reads the
/// audit logs in that process) are handed over the same way, and `agents`
/// (the agent runs, asked of the agents plugin).
pub const PHASE6_WORDS: &[&str] = &[
    "pair", "devices", "service", "sync", "remote", "access", "history", "agents",
];

/// The session executable's argument vector for a Phase 6 command line
/// (`ctl` and the words unchanged), or `None` when `args` is not one.
pub fn phase6_ctl_argv(args: &[std::ffi::OsString]) -> Option<Vec<std::ffi::OsString>> {
    let first = args.first()?.to_str()?;
    let push = first == "notify" && args.get(1).and_then(|a| a.to_str()) == Some("push");
    if !PHASE6_WORDS.contains(&first) && !push {
        return None;
    }
    let mut v: Vec<std::ffi::OsString> = vec!["ctl".into()];
    v.extend(args.iter().cloned());
    Some(v)
}

/// The session commands whose detailed usage is the session executable's
/// `ctl` (remote-sessions spec 8.1): a help request for one is handed
/// there, as the Phase 6 commands' are. The launcher's own table has only
/// their short lines.
pub const CTL_HELP_WORDS: &[&str] = &["relay"];

/// The session executable's argument vector for a help request
/// (`--help` or `-h`, [`crabitty_core::launch::asks_for_help`]) of a
/// command in [`CTL_HELP_WORDS`], or `None`. Run it with
/// [`run_phase6_command`].
pub fn ctl_help_argv(args: &[std::ffi::OsString]) -> Option<Vec<std::ffi::OsString>> {
    let first = args.first()?.to_str()?;
    if !CTL_HELP_WORDS.contains(&first) || !crabitty_core::launch::asks_for_help(&args[1..]) {
        return None;
    }
    let mut v: Vec<std::ffi::OsString> = vec!["ctl".into()];
    v.extend(args.iter().cloned());
    Some(v)
}

/// Runs a Phase 6 command ([`phase6_ctl_argv`]): `exec`s the session
/// executable (Unix) or runs it and waits (Windows). The launcher links no
/// session code and parses none of these words.
pub fn run_phase6_command(argv: &[std::ffi::OsString]) -> ExitCode {
    use crabitty_core::launch::exit_code;
    let exe = std::env::current_exe()
        .ok()
        .and_then(|exe| session_binary_near(&exe));
    let Some(exe) = exe else {
        eprintln!(
            "{}: {} not found next to the launcher or in <prefix>/lib/{}",
            crabitty_brand::BINARY_NAME,
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::DIR_NAME
        );
        return ExitCode::from(exit_code::FAILURE);
    };
    exec_session(&exe, argv, false)
}

/// Replaces this process with the session executable (Unix), or runs it
/// and returns its status (Windows).
fn exec_session(exe: &Path, argv: &[std::ffi::OsString], hook: bool) -> ExitCode {
    let mut c = std::process::Command::new(exe);
    c.args(argv);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let e = c.exec();
        if hook {
            return ExitCode::SUCCESS;
        }
        eprintln!(
            "{}: cannot start {}: {e}",
            crabitty_brand::BINARY_NAME,
            exe.display()
        );
        ExitCode::FAILURE
    }
    #[cfg(not(unix))]
    {
        match c.status() {
            Ok(s) => ExitCode::from(s.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)),
            Err(_) if hook => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!(
                    "{}: cannot start {}: {e}",
                    crabitty_brand::BINARY_NAME,
                    exe.display()
                );
                ExitCode::FAILURE
            }
        }
    }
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
            // The windows of a layout file (a start with `--layout-file`).
            Ok(Response::LayoutApplied(report)) => {
                if report.outcome == crabitty_ipc::LayoutOutcome::Done {
                    Self::Done
                } else {
                    Self::Failed(report.message)
                }
            }
            // An answer to another kind of request than the one sent.
            Ok(
                Response::Windows(_)
                | Response::Promoted(_)
                | Response::Inside(_)
                | Response::LayoutSaved(_),
            ) => Self::Separate(
                IpcError::Protocol("an answer that does not fit the request".into()).to_string(),
            ),
            Err(IpcError::NoInstance | IpcError::Unsupported) => Self::NoInstance,
            Err(e) => Self::Separate(e.to_string()),
        }
    }
}

/// Hands `options` to the running instance.
pub fn forward(options: &LaunchOptions) -> Forwarded {
    Forwarded::from(crabitty_ipc::connect(&open_request(options), APP_VERSION))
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
        let r = crabitty_ipc::connect_at(endpoint, &request, APP_VERSION);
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
            eprintln!("{}: {m}", crabitty_brand::BINARY_NAME);
            Ok(ExitCode::FAILURE)
        }
        Forwarded::NoInstance => Err(false),
        Forwarded::Separate(why) => {
            eprintln!(
                "{}: {why}; starting a separate process",
                crabitty_brand::BINARY_NAME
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
    Listening(crabitty_ipc::Listener),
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
    match crabitty_ipc::endpoint() {
        Ok(e) => bind_instance_at(&e, options),
        Err(_) => ServerRole::Standalone,
    }
}

/// [`bind_instance`] at an explicit endpoint (tests).
pub fn bind_instance_at(endpoint: &Path, options: &LaunchOptions) -> ServerRole {
    match crabitty_ipc::Listener::bind_at(endpoint) {
        Ok(l) => ServerRole::Listening(l),
        Err(IpcError::InstanceRunning) => {
            // A layout file's answer has lines and an exit status of its
            // own, and no window is opened here when it cannot be had.
            if let Some(start) = &options.layout {
                return ServerRole::Joined(layout::join_with_layout(endpoint, start));
            }
            match report(forward_patiently(
                endpoint,
                options,
                crabitty_ipc::HELLO_TIMEOUT,
            )) {
                Ok(code) => ServerRole::Joined(code),
                Err(_) => ServerRole::Standalone,
            }
        }
        Err(IpcError::Unsupported) => ServerRole::Standalone,
        Err(e) => {
            eprintln!(
                "{}: this process runs on its own, apart from any running {}: {e}",
                crabitty_brand::BINARY_NAME,
                crabitty_brand::PRODUCT_NAME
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
    let next = dir.join(crabitty_brand::GUI_BINARY_NAME);
    if next.is_file() {
        return Some(next);
    }
    let lib = dir
        .parent()?
        .join("lib")
        .join(crabitty_brand::DIR_NAME)
        .join(crabitty_brand::GUI_BINARY_NAME);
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
            crabitty_brand::BINARY_NAME,
            crabitty_brand::GUI_BINARY_NAME,
            crabitty_brand::DIR_NAME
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
        crabitty_brand::BINARY_NAME,
        gui.display()
    );
    ExitCode::FAILURE
}

/// Theme names: lower-case words of ASCII letters and digits joined by
/// single `-`, 1 to 64 bytes (they become file names; the theme crate's
/// rule).
pub fn theme_name_is_valid(name: &str) -> bool {
    crabitty_theme::is_valid_name(name)
}

/// One theme `+import-theme` wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedTheme {
    /// Its name (`theme = "..."`).
    pub name: String,
    /// The file written.
    pub path: PathBuf,
    /// What the importer could not map (one line each).
    pub unmapped: Vec<String>,
}

/// `+import-theme FILE [--name NAME] [--force]` (spec 9.4): converts a
/// scheme into `<config dir>/themes/<name>.toml` and prints each file
/// written and what could not be mapped; never overwrites without
/// `--force`. Runs in this process, never in an instance. Exit 0 when every
/// theme was written, 1 otherwise.
pub fn import_theme(args: &ImportTheme) -> ExitCode {
    import_theme_as(
        args,
        &format!("{}: +import-theme", crabitty_brand::BINARY_NAME),
    )
}

/// [`import_theme`], with `who` before an error (the helper program says
/// its own name and words).
pub fn import_theme_as(args: &ImportTheme, who: &str) -> ExitCode {
    let sources = crabitty_config::Sources::platform_default(None);
    let mut out = std::io::stdout().lock();
    match import_theme_into(args, &sources) {
        Ok(themes) => {
            for t in themes {
                let _ = writeln!(out, "{} ({})", t.path.display(), t.name);
                for u in &t.unmapped {
                    let _ = writeln!(out, "  not mapped: {u}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{who}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// [`import_theme`] with the theme directory of `sources` (tests pass a
/// private one): the theme crate's pipeline, `import::read_file` (a
/// regular file, size-capped), the format from the file name or else
/// sniffed from the bytes, `import::import_report`, the optional `--name`,
/// then `Sources::write_theme` (validated, never replacing without
/// `--force`). The file's contents are untrusted: only parsed, never
/// executed or followed.
pub fn import_theme_into(
    args: &ImportTheme,
    sources: &crabitty_config::Sources,
) -> Result<Vec<ImportedTheme>, String> {
    use crabitty_theme::import;
    let shown = args.file.display();
    let bytes = import::read_file(&args.file).map_err(|e| format!("{shown}: {e}"))?;
    let file_name = args
        .file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let format = import::detect(&file_name)
        .or_else(|| import::sniff(&bytes))
        .ok_or_else(|| format!("{shown}: unknown colour scheme format"))?;
    let stem = args
        .file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let fallback = crabitty_theme::slug(&stem).unwrap_or_else(|| "imported".into());
    let mut imported =
        import::import_report(&bytes, format, &fallback).map_err(|e| format!("{shown}: {e}"))?;
    if imported.is_empty() {
        return Err(format!("{shown}: the file holds no colour scheme"));
    }
    if let Some(n) = &args.name {
        if imported.len() != 1 {
            return Err(format!(
                "--name needs a file with one scheme; this one has {}",
                imported.len()
            ));
        }
        if !theme_name_is_valid(n) {
            return Err(format!(
                "invalid theme name {n:?} (lower-case words of letters and digits joined by -)"
            ));
        }
        imported[0].theme.name = n.clone();
    }
    let mut written = Vec::new();
    for i in imported {
        let name = i.theme.name.clone();
        let path = sources.write_theme(&name, &i.to_toml(), args.force)?;
        written.push(ImportedTheme {
            name,
            path,
            unmapped: i.unmapped,
        });
    }
    Ok(written)
}

/// `+terminfo` (spec 14.1): prints our terminfo source, for
/// `... +terminfo | ssh host -- tic -x -`. Exit 0.
pub fn print_terminfo() -> ExitCode {
    let mut out = std::io::stdout().lock();
    if out
        .write_all(crabitty_core::env::TERMINFO_SOURCE.as_bytes())
        .and_then(|()| out.flush())
        .is_err()
    {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// The plugin helper executable (`docs/specs/plugins.md` 9.6), looked up
/// like the session executable ([`helper_program_near`]): next to this
/// executable, else in `<prefix>/lib/<DIR_NAME>/`, else on Windows in the
/// installer's folder of this version. Windows adds `.exe`.
pub fn plugin_tool_near(launcher: &Path) -> Option<PathBuf> {
    helper_program_near(launcher, crabitty_brand::PLUGIN_TOOL_BINARY_NAME)
}

/// `+plugin ARGS...`: runs the plugin helper with the arguments (Unix:
/// `exec`; Windows: run and wait) and exits with its status. The launcher
/// itself links no plugin code (plugins spec 13.1).
pub fn run_plugin_tool(args: &[std::ffi::OsString]) -> ExitCode {
    let tool = std::env::current_exe()
        .ok()
        .and_then(|exe| plugin_tool_near(&exe));
    let Some(tool) = tool else {
        eprintln!(
            "{}: {} not found next to the launcher or in <prefix>/lib/{}",
            crabitty_brand::BINARY_NAME,
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
            crabitty_brand::DIR_NAME
        );
        return ExitCode::FAILURE;
    };
    let mut cmd = std::process::Command::new(&tool);
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let e = cmd.exec();
        eprintln!(
            "{}: cannot start {}: {e}",
            crabitty_brand::BINARY_NAME,
            tool.display()
        );
        ExitCode::FAILURE
    }
    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(s) => ExitCode::from(s.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)),
            Err(e) => {
                eprintln!(
                    "{}: cannot start {}: {e}",
                    crabitty_brand::BINARY_NAME,
                    tool.display()
                );
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(w: &[&str]) -> Vec<std::ffi::OsString> {
        w.iter().map(std::ffi::OsString::from).collect()
    }

    #[test]
    fn the_version_line_names_the_version_and_the_build() {
        let v = version_line();
        assert!(v.starts_with(&format!(
            "{} {APP_VERSION} (build ",
            crabitty_brand::PRODUCT_NAME
        )));
        assert!(v.ends_with(')'), "{v}");
        let id = &v[v.find("(build ").unwrap() + 7..v.len() - 1];
        assert_eq!(id, crabitty_brand::BUILD_ID);
        assert!(
            !id.is_empty() && id.chars().all(|c| c.is_ascii_graphic()),
            "{id:?}"
        );
    }

    #[test]
    fn phase6_words_go_to_ctl_unparsed() {
        for w in [
            &["pair"][..],
            &["pair", "accept", "--address", "10.0.0.1:4433"],
            &["devices", "revoke", "phone", "-H", "box"],
            &["service", "set", "relay"],
            &["sync", "recovery"],
            &["remote", "add", "box"],
            &["notify", "push", "-H", "box"],
            &["access"],
            &["access", "allow", "dana", "--rw", "-t", "build", "--yes"],
            &["access", "ls", "--json"],
            &["history", "search", "make", "--json"],
            &["history", "show", "w3.17", "-H", "box"],
            &["agents"],
            &["agents", "runs", "--under", ".", "--json"],
            &["agents", "list"],
        ] {
            let mut want = os(&["ctl"]);
            want.extend(os(w));
            assert_eq!(phase6_ctl_argv(&os(w)), Some(want), "{w:?}");
        }
        for w in [
            &[][..],
            &["ls"],
            &["notify", "test", "x"],
            &["notify"],
            &["relay", "status"],
            &["--pair"],
        ] {
            assert_eq!(phase6_ctl_argv(&os(w)), None, "{w:?}");
        }
        // Not a word any other launcher parser takes first.
        for w in PHASE6_WORDS {
            assert!(
                crabitty_core::launch::session_command_word(w).is_none(),
                "{w}"
            );
        }
    }

    #[test]
    fn a_relay_help_request_goes_to_ctl() {
        for w in [
            &["relay", "--help"][..],
            &["relay", "-h"],
            &["relay", "enroll", "--help"],
            &["relay", "watch", "-H", "box", "-h"],
        ] {
            let mut want = os(&["ctl"]);
            want.extend(os(w));
            assert_eq!(ctl_help_argv(&os(w)), Some(want), "{w:?}");
        }
        for w in [
            &[][..],
            &["relay", "status"],
            &["ls", "--help"],
            &["notify", "--help"],
            &["relay", "--", "--help"],
        ] {
            assert_eq!(ctl_help_argv(&os(w)), None, "{w:?}");
        }
        for w in CTL_HELP_WORDS {
            assert!(
                crabitty_core::launch::session_command_word(w).is_some(),
                "{w}"
            );
        }
    }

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
        // `/` made absolute: itself on Unix, the current drive's root
        // (`D:\`) on Windows.
        let root = std::path::absolute("/").unwrap();
        assert_eq!(
            r.working_directory,
            Some(OsBytes::from_os_str(root.as_os_str()))
        );
        #[cfg(unix)]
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

    fn session_cmd(args: &[&str]) -> SessionCommand {
        let w: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        crabitty_core::launch::parse_session_command(&w)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn window_commands_become_open_session_requests() {
        let cmd = session_cmd(&[
            "new",
            "--window",
            "-s",
            "n",
            "-H",
            "box",
            "-c",
            "~/src",
            "--profile",
            "fish",
            "--",
            "htop",
        ]);
        let o = session_window_options(&cmd).unwrap();
        let Request::OpenSession(r) = open_request(&o) else {
            panic!("a session request");
        };
        assert_eq!(r.host.as_deref(), Some("box"));
        assert_eq!(r.session.as_deref(), Some("n"));
        assert!(r.new && !r.tmux && !r.read_only);
        assert_eq!(r.profile.as_deref(), Some("fish"));
        // A remote host's directory travels as written (in the local OS
        // string encoding of the instance pipe: UTF-16 on Windows).
        let os = |s: &str| OsBytes::from_os_str(std::ffi::OsStr::new(s));
        assert_eq!(r.working_directory, Some(os("~/src")));
        assert_eq!(r.command, [os("htop")]);
        // An attach carries no launch fields, and nothing of the cwd.
        let o = session_window_options(&session_cmd(&["attach", "--window", "-r"])).unwrap();
        let Request::OpenSession(r) = open_request(&o) else {
            panic!("a session request");
        };
        assert!(!r.new && r.read_only);
        assert_eq!(r.session, None);
        assert_eq!(r.working_directory, None);
        assert!(r.command.is_empty() && r.profile.is_none());
        // Not --window: no window options.
        assert!(session_window_options(&session_cmd(&["attach"])).is_none());
        assert!(session_window_options(&session_cmd(&["ls"])).is_none());
    }

    // Broken, this would show the note of a session window dropped from
    // the request a second launch sends to the running instance (it only
    // reached a window that a separate process opened), sent uncleaned,
    // or sent longer than the instance accepts.
    #[test]
    fn a_session_window_note_travels_in_the_noted_request() {
        let cmd = session_cmd(&["attach", "--window", "-t", "work"]);
        let mut o = session_window_options(&cmd).unwrap();
        let set = |o: &mut LaunchOptions, note: Option<&str>| {
            o.session.as_mut().unwrap().note = note.map(str::to_owned);
        };
        set(&mut o, Some("  Also open in:\ta phone.\u{1b}[2J "));
        let Request::OpenSessionNoted { open, note } = open_request(&o) else {
            panic!("a noted session request");
        };
        assert_eq!(note.as_deref(), Some("Also open in: a phone.[2J"));
        assert_eq!(open.session.as_deref(), Some("work"));
        // The session part is the request a launch without a note sends.
        set(&mut o, None);
        let Request::OpenSession(plain) = open_request(&o) else {
            panic!("a plain session request");
        };
        assert_eq!(open, plain);
        // A note that cleans to nothing: the plain request.
        set(&mut o, Some(" \u{7}\n "));
        assert!(matches!(open_request(&o), Request::OpenSession(_)));
        // A long note is cut to what the instance accepts.
        let long = "\u{e9}".repeat(crabitty_core::launch::NOTE_MAX);
        set(&mut o, Some(&long));
        let r = open_request(&o);
        let Request::OpenSessionNoted { note: Some(n), .. } = &r else {
            panic!("a noted session request: {r:?}");
        };
        assert!(n.len() <= crabitty_ipc::MAX_NOTE_BYTES, "{}", n.len());
        assert!(r.check().is_ok());
    }

    #[test]
    fn session_gui_args_parse_back_to_the_same_options() {
        for args in [
            &[
                "new",
                "--window",
                "-s",
                "n",
                "--profile",
                "p",
                "-c",
                "/srv",
                "--",
                "a",
                "-b",
            ][..],
            &["attach", "--window", "-t", "w", "-H", "h", "--independent"],
            &["tmux", "attach", "--window", "-t", "x"],
        ] {
            let o = session_window_options(&session_cmd(args)).unwrap();
            let gui = session_gui_args(&o);
            let Ok(crabitty_core::Invocation::Run(back)) =
                crabitty_core::launch::parse_args(gui.clone())
            else {
                panic!("{gui:?}");
            };
            assert_eq!(back, o, "{args:?}");
        }
    }

    #[test]
    fn session_binary_locations() {
        let root = std::env::temp_dir().join(format!("launch-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let lib = root.join("lib").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        let launcher = bin.join(crabitty_brand::BINARY_NAME);
        let name = format!(
            "{}{}",
            crabitty_brand::SESSION_BINARY_NAME,
            std::env::consts::EXE_SUFFIX
        );
        assert_eq!(session_binary_near(&launcher), None);
        std::fs::write(lib.join(&name), b"").unwrap();
        assert_eq!(session_binary_near(&launcher), Some(lib.join(&name)));
        std::fs::write(bin.join(&name), b"").unwrap();
        assert_eq!(session_binary_near(&launcher), Some(bin.join(&name)));
        let _ = std::fs::remove_dir_all(&root);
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
        let lib = root.join("lib").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        let launcher = bin.join(crabitty_brand::BINARY_NAME);
        assert_eq!(gui_binary_near(&launcher), None);
        std::fs::write(lib.join(crabitty_brand::GUI_BINARY_NAME), b"").unwrap();
        assert_eq!(
            gui_binary_near(&launcher),
            Some(lib.join(crabitty_brand::GUI_BINARY_NAME))
        );
        std::fs::write(bin.join(crabitty_brand::GUI_BINARY_NAME), b"").unwrap();
        assert_eq!(
            gui_binary_near(&launcher),
            Some(bin.join(crabitty_brand::GUI_BINARY_NAME)),
            "next to the launcher first"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn theme_names() {
        assert!(theme_name_is_valid("dracula"));
        assert!(theme_name_is_valid("tokyo-night-2"));
        for bad in [
            "",
            "-x",
            "x-",
            "a--b",
            "Dracula",
            "a/b",
            "../x",
            "a.b",
            &"a".repeat(65),
        ] {
            assert!(!theme_name_is_valid(bad), "{bad}");
        }
    }

    /// A private config directory: `<dir>/config.toml` (not created) and
    /// the theme directory next to it.
    fn private_sources(tag: &str) -> (PathBuf, crabitty_config::Sources) {
        let dir = std::env::temp_dir().join(format!("launch-themes-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sources = crabitty_config::Sources {
            user: Some(dir.join("config.toml")),
            ..crabitty_config::Sources::default()
        };
        (dir, sources)
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../theme/tests/fixtures")
            .join(name)
    }

    #[test]
    fn import_theme_refuses_unknown_formats_and_missing_files() {
        let (dir, sources) = private_sources("refuse");
        let args = |file: PathBuf| ImportTheme {
            file,
            name: None,
            force: false,
        };
        let readme = dir.join("README");
        std::fs::write(&readme, "just text\n").unwrap();
        assert!(import_theme_into(&args(readme), &sources).is_err());
        assert!(import_theme_into(&args("/nonexistent/x.conf".into()), &sources).is_err());
        // A directory is not a scheme file.
        assert!(import_theme_into(&args(dir.clone()), &sources).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_theme_fixtures_name_force_and_unmapped() {
        let (dir, sources) = private_sources("fixtures");
        let themes = dir.join("themes");
        let mut names = Vec::new();
        for f in [
            "kelp-alacritty.toml",
            "kelp-base16.yaml",
            "kelp-base24.yaml",
            "kelp.ghostty",
            "kelp.itermcolors",
            "kelp-kitty.conf",
        ] {
            let n = format!("t-{}", names.len());
            let args = ImportTheme {
                file: fixture(f),
                name: Some(n.clone()),
                force: false,
            };
            let w = import_theme_into(&args, &sources).unwrap_or_else(|e| panic!("{f}: {e}"));
            assert_eq!(w.len(), 1, "{f}");
            assert_eq!(w[0].name, n);
            assert_eq!(w[0].path, themes.join(format!("{n}.toml")));
            // What was written loads as a theme of that name.
            let text = std::fs::read_to_string(&w[0].path).unwrap();
            assert_eq!(crabitty_theme::parse(&text).unwrap().name, n, "{f}");
            names.push(n);
        }
        // Listed by the config crate like any user theme.
        let listed: Vec<String> = sources.list_themes().into_iter().map(|l| l.name).collect();
        for n in &names {
            assert!(listed.contains(n), "{n} not in {listed:?}");
        }
        // No --force: an existing theme is never replaced.
        let again = ImportTheme {
            file: fixture("kelp.ghostty"),
            name: Some("t-0".into()),
            force: false,
        };
        let before = std::fs::read(themes.join("t-0.toml")).unwrap();
        assert!(import_theme_into(&again, &sources).is_err());
        assert_eq!(std::fs::read(themes.join("t-0.toml")).unwrap(), before);
        // --force replaces it.
        let forced = ImportTheme {
            force: true,
            ..again
        };
        import_theme_into(&forced, &sources).unwrap();
        assert_ne!(std::fs::read(themes.join("t-0.toml")).unwrap(), before);
        // A bad --name is refused before anything is written.
        let bad = ImportTheme {
            file: fixture("kelp.ghostty"),
            name: Some("../evil".into()),
            force: true,
        };
        assert!(import_theme_into(&bad, &sources).is_err());
        assert!(!dir.join("evil.toml").exists());
        // Without --name the scheme's own name (or the file's) is used.
        let plain = ImportTheme {
            file: fixture("kelp-kitty.conf"),
            name: None,
            force: false,
        };
        let w = import_theme_into(&plain, &sources).unwrap();
        assert!(crabitty_theme::is_valid_name(&w[0].name), "{:?}", w[0].name);
        // A Windows Terminal file may hold several schemes: each is
        // written, and --name is refused for it.
        let wt = ImportTheme {
            file: fixture("kelp-wt.json"),
            name: None,
            force: true,
        };
        let w = import_theme_into(&wt, &sources).unwrap();
        assert!(w.len() > 1, "{w:?}");
        assert!(w.iter().all(|t| t.path.is_file()));
        let wt_named = ImportTheme {
            name: Some("one".into()),
            force: true,
            ..wt
        };
        assert!(import_theme_into(&wt_named, &sources).is_err());
        // What could not be mapped is reported (iTerm2 files carry more
        // than the theme format holds, such as the bold colour).
        let iterm = ImportTheme {
            file: fixture("kelp.itermcolors"),
            name: Some("iterm-report".into()),
            force: false,
        };
        let w = import_theme_into(&iterm, &sources).unwrap();
        let text = std::fs::read_to_string(&w[0].path).unwrap();
        for u in &w[0].unmapped {
            assert!(text.contains(u.as_str()), "{u} listed in the file");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminfo_source_is_the_embedded_entry() {
        let src = crabitty_core::env::TERMINFO_SOURCE;
        assert!(src.contains(crabitty_brand::TERM_NAME), "{src}");
        assert!(src.contains("use=xterm-256color"));
    }
}
