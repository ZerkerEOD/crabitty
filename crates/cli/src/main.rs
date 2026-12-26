//! The executable (daily-driver spec section 10.1).
//!
//! **Linux:** a small launcher that links no toolkit, GPU or font code. It
//! answers `--version`, `--help` and the `+` subcommands itself, hands a
//! window request to the running instance when there is one, and
//! otherwise `exec`s the GTK host (`crabitty_brand::GUI_BINARY_NAME`)
//! with the same arguments. `exec` keeps the process id, so the startup
//! trace's process-start `t0` is unchanged; the host takes the `main`
//! mark itself.
//!
//! **Windows:** the one executable: the instance client runs first, before
//! any thread or window, then the shell.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::process::ExitCode;
#[cfg(windows)]
use std::time::Instant;

use crabitty_core::{Invocation, launch};

fn main() -> ExitCode {
    #[cfg(windows)]
    let start = Instant::now();
    // The uid rule: one account, before anything else.
    if let Err(m) = crabitty_privilege::uid::check() {
        eprintln!("{}: {m}", crabitty_brand::BINARY_NAME);
        return ExitCode::FAILURE;
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Phase 6 commands (supporter-services spec 16), `notify push` among
    // them: handed to the session executable's `ctl` with their words
    // unparsed (a help request too: their detailed usage is there). So is
    // a help request for `relay`, whose detailed usage is there as well.
    if let Some(argv) =
        crabitty_launch::phase6_ctl_argv(&args).or_else(|| crabitty_launch::ctl_help_argv(&args))
    {
        #[cfg(windows)]
        attach_console();
        return crabitty_launch::run_phase6_command(&argv);
    }
    // `<command> --help`: that command's usage.
    if let Some(u) = launch::session_command_help(&args) {
        #[cfg(windows)]
        attach_console();
        print!("{u}");
        return ExitCode::SUCCESS;
    }
    // Layout files (window-restore spec 7): the commands that need no
    // window run here; nothing of them reaches the session executable.
    if let Some(words) = crabitty_launch::layout_words(&args) {
        #[cfg(windows)]
        attach_console();
        return crabitty_launch::run_layout_command(words);
    }
    // The screen of the bundled Repositories plugin, in this terminal.
    if let Some(words) = crabitty_launch::repos_words(&args) {
        #[cfg(windows)]
        attach_console();
        return crabitty_launch::run_repos_command(words);
    }
    // Session commands (remote-sessions spec 8): bare words first.
    if let Some(parsed) = launch::parse_session_command(&args) {
        #[cfg(windows)]
        attach_console();
        let cmd = match parsed {
            Ok(c) => c,
            // A hook prints nothing of its own (spec 16.3); its words
            // always parse, so this is never a hook.
            Err(e) => {
                eprintln!(
                    "{}: {e}\n{}",
                    crabitty_brand::BINARY_NAME,
                    launch::session_usage()
                );
                return ExitCode::from(launch::exit_code::USAGE);
            }
        };
        let Some(options) = crabitty_launch::session_window_options(&cmd) else {
            return crabitty_launch::run_session_command(&cmd, &args);
        };
        // `--window`: a session window of the GUI (spec 8.3).
        #[cfg(windows)]
        {
            return run_windows(options, start);
        }
        #[cfg(not(windows))]
        {
            let gui_args = crabitty_launch::session_gui_args(&options);
            return launch_unix(&options, &gui_args);
        }
    }
    let invocation = match launch::parse_args(args.iter().cloned()) {
        Ok(i) => i,
        Err(e) => {
            #[cfg(windows)]
            attach_console();
            eprintln!("{}: {e}\n{}", crabitty_brand::BINARY_NAME, launch::usage());
            return ExitCode::from(2);
        }
    };
    #[cfg(windows)]
    if !matches!(invocation, Invocation::Run(_)) {
        attach_console();
    }
    let options = match invocation {
        Invocation::Version => {
            println!("{}", crabitty_launch::version_line());
            return ExitCode::SUCCESS;
        }
        Invocation::Help => {
            print!("{}", launch::usage());
            return ExitCode::SUCCESS;
        }
        Invocation::ImportTheme(t) => return crabitty_launch::import_theme(&t),
        Invocation::Terminfo => return crabitty_launch::print_terminfo(),
        Invocation::Plugin(args) => return crabitty_launch::run_plugin_tool(&args),
        Invocation::Run(options) => options,
    };
    #[cfg(windows)]
    {
        if options.layout.is_some() {
            // The answer of the layout file is printed on the console the
            // start came from.
            attach_console();
        }
        run_windows(options, start)
    }
    #[cfg(not(windows))]
    {
        launch_unix(&options, &args)
    }
}

/// Linux (and other Unix): the instance client, else `exec` the GUI.
#[cfg(not(windows))]
fn launch_unix(options: &crabitty_core::LaunchOptions, args: &[OsString]) -> ExitCode {
    let mut separate = false;
    if crabitty_launch::uses_instance(options) {
        match crabitty_launch::report(crabitty_launch::forward(options)) {
            Ok(code) => return code,
            Err(s) => separate = s,
        }
    }
    crabitty_launch::exec_gui(args, separate)
}

/// Windows: the shell takes the bound pipe and serves it after its first
/// frame (`crabitty_shell_windows::run_with_instance`; as
/// `SHELL_SERVES_INSTANCE` in the Linux GTK host).
#[cfg(windows)]
const SHELL_SERVES_INSTANCE: bool = true;

/// Windows: the instance client before anything else, then (when no
/// instance answered) the pipe bound before any window exists, then the
/// shell in this process.
#[cfg(windows)]
fn run_windows(options: crabitty_core::LaunchOptions, start: Instant) -> ExitCode {
    use crabitty_core::trace;
    let mut serve = false;
    if crabitty_launch::uses_instance(&options) {
        let outcome = crabitty_launch::forward(&options);
        if !matches!(
            outcome,
            crabitty_launch::Forwarded::Done | crabitty_launch::Forwarded::NoInstance
        ) {
            // `report` prints a message.
            attach_console();
        }
        match crabitty_launch::report(outcome) {
            Ok(code) => return code,
            Err(separate) => serve = !separate,
        }
    }
    let mut listener = None;
    if SHELL_SERVES_INSTANCE && serve {
        match crabitty_launch::bind_instance(&options) {
            crabitty_launch::ServerRole::Joined(code) => return code,
            crabitty_launch::ServerRole::Listening(l) => listener = Some(l),
            crabitty_launch::ServerRole::Standalone => {}
        }
    }
    if let Some(sink) = options.startup_trace.clone() {
        trace::init(sink);
        trace::mark_instant("main", start, &[]);
    }
    let code = crabitty_shell_windows::run_with_instance(options, listener);
    trace::finish();
    code
}

/// A Windows release build uses the GUI subsystem and starts without a
/// console (`build.rs`): connect standard output and error to the console
/// of the shell that started us (handles already redirected to a file or
/// pipe are kept) before printing. Without a parent console the text goes
/// nowhere, which is what a GUI program started from Explorer does.
#[cfg(windows)]
fn attach_console() {
    let _ = crabitty_shell_windows::attach_parent_console();
}
