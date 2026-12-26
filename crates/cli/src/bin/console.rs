//! The console build of the launcher (`CONSOLE_BINARY_NAME`).
//!
//! On Windows the main executable is a window program, and a console does
//! not wait for a window program, show its output or get its exit status.
//! This build is a console program that does everything the launcher does:
//! the in-terminal client, every session command, the helpers and the
//! `+` commands run in the console that started it, and its exit status is
//! theirs. Only a window start leaves it: it asks the running instance
//! first (so a refusal is printed here, with its status), and otherwise
//! starts the main executable beside it, detached from the console, and
//! exits at once.
//!
//! Windows runs a `.com` before an `.exe` of the same name in the folder
//! where it finds the command (the default `PATHEXT` lists `.COM` first;
//! `cmd`, Windows PowerShell and PowerShell 7 all do it), so this program
//! is installed beside the main executable as `<BINARY_NAME>.com`: typing
//! the command in a console runs it, and Explorer, shortcuts and the start
//! at login keep running the window program.
//!
//! On Unix the same program runs the console commands itself and replaces
//! itself with the launcher for a window start; it is built there so that
//! it is checked there, and nothing installs it.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crabitty_core::{Invocation, LaunchOptions, launch};

/// What a command line asks of this program.
#[derive(Debug)]
enum Plan {
    /// Run here, in the console, and exit with its status.
    Console,
    /// Open a window. `plain`: not a session command, so a separate
    /// process may be told `--new-instance` in front of the words.
    Window {
        options: Box<LaunchOptions>,
        plain: bool,
    },
}

/// The same decisions, in the same order, as the launcher's `main`: only
/// what would open a window leaves the console.
fn plan(args: &[OsString]) -> Plan {
    if crabitty_launch::phase6_ctl_argv(args).is_some()
        || crabitty_launch::ctl_help_argv(args).is_some()
        || launch::session_command_help(args).is_some()
        || crabitty_launch::layout_words(args).is_some()
        || crabitty_launch::repos_words(args).is_some()
    {
        return Plan::Console;
    }
    if let Some(parsed) = launch::parse_session_command(args) {
        return match parsed
            .ok()
            .as_ref()
            .and_then(crabitty_launch::session_window_options)
        {
            Some(options) => Plan::Window {
                options: Box::new(options),
                plain: false,
            },
            None => Plan::Console,
        };
    }
    match launch::parse_args(args.iter().cloned()) {
        Ok(Invocation::Run(options)) => Plan::Window {
            options: Box::new(options),
            plain: true,
        },
        _ => Plan::Console,
    }
}

fn main() -> ExitCode {
    // The uid rule: one account, before anything else.
    if let Err(m) = crabitty_privilege::uid::check() {
        eprintln!("{}: {m}", crabitty_brand::BINARY_NAME);
        return ExitCode::FAILURE;
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match plan(&args) {
        Plan::Console => console(&args),
        Plan::Window { options, plain } => window(&args, &options, plain),
    }
}

/// Runs a command that needs no window, as the launcher does.
fn console(args: &[OsString]) -> ExitCode {
    if let Some(argv) =
        crabitty_launch::phase6_ctl_argv(args).or_else(|| crabitty_launch::ctl_help_argv(args))
    {
        wait_for_children();
        return crabitty_launch::run_phase6_command(&argv);
    }
    if let Some(u) = launch::session_command_help(args) {
        print!("{u}");
        return ExitCode::SUCCESS;
    }
    if let Some(words) = crabitty_launch::layout_words(args) {
        return crabitty_launch::run_layout_command(words);
    }
    if let Some(words) = crabitty_launch::repos_words(args) {
        wait_for_children();
        return crabitty_launch::run_repos_command(words);
    }
    if let Some(parsed) = launch::parse_session_command(args) {
        let cmd = match parsed {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "{}: {e}\n{}",
                    crabitty_brand::BINARY_NAME,
                    launch::session_usage()
                );
                return ExitCode::from(launch::exit_code::USAGE);
            }
        };
        wait_for_children();
        return crabitty_launch::run_session_command(&cmd, args);
    }
    match launch::parse_args(args.iter().cloned()) {
        Err(e) => {
            eprintln!("{}: {e}\n{}", crabitty_brand::BINARY_NAME, launch::usage());
            ExitCode::from(2)
        }
        Ok(Invocation::Version) => {
            println!("{}", crabitty_launch::version_line());
            ExitCode::SUCCESS
        }
        Ok(Invocation::Help) => {
            print!("{}", launch::usage());
            ExitCode::SUCCESS
        }
        Ok(Invocation::ImportTheme(t)) => crabitty_launch::import_theme(&t),
        Ok(Invocation::Terminfo) => crabitty_launch::print_terminfo(),
        Ok(Invocation::Plugin(a)) => {
            wait_for_children();
            crabitty_launch::run_plugin_tool(&a)
        }
        // `plan` sent every window start to `window`.
        Ok(Invocation::Run(options)) => window(args, &options, true),
    }
}

/// Windows: Ctrl+C and Ctrl+Break reach every process of the console. The
/// program this one runs (the in-terminal client, a command) handles them
/// or ends by them; this one keeps waiting for it, so that the shell
/// prompts only after it ended and gets its exit status (as `cmd` does for
/// the programs it runs). A no-op elsewhere, where the launcher replaces
/// itself with the program.
fn wait_for_children() {
    #[cfg(windows)]
    {
        use crabitty_pty::console::{CtrlEvent, on_ctrl};
        let _ = on_ctrl(Box::new(|ev| matches!(ev, CtrlEvent::C | CtrlEvent::Break)));
    }
}

/// The main executable beside this program (`me`): the window program.
fn window_program_beside(me: &Path) -> PathBuf {
    me.with_file_name(format!(
        "{}{}",
        crabitty_brand::BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

/// The window program, when it is there and is not this program.
fn window_program() -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let main = window_program_beside(&me);
    if main == me || !main.is_file() {
        return Err(format!(
            "{} not found next to {}",
            main.file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            me.display()
        ));
    }
    Ok(main)
}

/// Windows: the running instance opens the window when there is one (its
/// answer and exit status are this program's); otherwise the window
/// program starts with the same words, detached from this console, and
/// this program exits 0 once it started.
#[cfg(windows)]
fn window(args: &[OsString], options: &LaunchOptions, plain: bool) -> ExitCode {
    use std::os::windows::process::CommandExt as _;
    use std::process::Stdio;
    /// `DETACHED_PROCESS` and `CREATE_NEW_PROCESS_GROUP` (Microsoft
    /// Learn, "Process Creation Flags"): no console of ours, and no
    /// Ctrl+C or Ctrl+Break typed in it.
    const DETACHED: u32 = 0x0000_0008 | 0x0000_0200;
    let mut separate = false;
    if crabitty_launch::uses_instance(options) {
        match crabitty_launch::report(crabitty_launch::forward(options)) {
            Ok(code) => return code,
            Err(s) => separate = s,
        }
    }
    let exe = match window_program() {
        Ok(p) => p,
        Err(m) => {
            eprintln!("{}: {m}", crabitty_brand::BINARY_NAME);
            return ExitCode::FAILURE;
        }
    };
    let mut cmd = std::process::Command::new(&exe);
    if separate && plain {
        cmd.arg("--new-instance");
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED);
    match cmd.spawn() {
        Ok(_) => ExitCode::SUCCESS,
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

/// Unix: the launcher beside this program takes over with the same words
/// (it talks to the instance or starts the window itself).
#[cfg(not(windows))]
fn window(args: &[OsString], _options: &LaunchOptions, _plain: bool) -> ExitCode {
    use std::os::unix::process::CommandExt as _;
    let exe = match window_program() {
        Ok(p) => p,
        Err(m) => {
            eprintln!("{}: {m}", crabitty_brand::BINARY_NAME);
            return ExitCode::FAILURE;
        }
    };
    let e = std::process::Command::new(&exe).args(args).exec();
    eprintln!(
        "{}: cannot start {}: {e}",
        crabitty_brand::BINARY_NAME,
        exe.display()
    );
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(w: &[&str]) -> Vec<OsString> {
        w.iter().map(OsString::from).collect()
    }

    fn windowed(w: &[&str]) -> Option<bool> {
        match plan(&os(w)) {
            Plan::Console => None,
            Plan::Window { plain, .. } => Some(plain),
        }
    }

    /// Broken, a command typed in a console (the client, `ls`, `--help`)
    /// would be handed to the window program, which a console neither
    /// waits for nor shows: no output and no exit status.
    #[test]
    fn everything_but_a_window_start_runs_in_the_console() {
        for w in [
            &["attach"][..],
            &["attach", "-t", "work"],
            &["new"],
            &["new", "-d", "-s", "x"],
            &["ls"],
            &["ls", "--json"],
            &["tmux", "attach", "-H", "box"],
            &["attach", "--help"],
            &["--version"],
            &["--help"],
            &["+terminfo"],
            &["+plugin", "list"],
            &["pair"],
            &["access", "ls"],
            &["relay", "--help"],
            &[crabitty_launch::LAYOUT_WORD, "list"],
            &[crabitty_launch::REPOS_WORD],
            &[crabitty_launch::REPOS_WORD, "--page", "activity"],
            // A command line that does not parse is answered here, with
            // the usage and status 2, as the launcher answers it.
            &["--no-such-option"],
            &["attach", "--no-such-option"],
        ] {
            assert_eq!(windowed(w), None, "{w:?}");
        }
    }

    /// Broken, a window start would run the client in the console, or a
    /// separate window process would be told `--new-instance` in front of
    /// a session command's words (which then no longer parse).
    #[test]
    fn window_starts_leave_the_console() {
        for w in [&[][..], &["-e", "htop"], &["--working-directory", "x"]] {
            assert_eq!(windowed(w), Some(true), "{w:?}");
        }
        for w in [
            &["attach", "--window"][..],
            &["new", "--window", "-s", "n"],
            &["tmux", "attach", "--window"],
        ] {
            assert_eq!(windowed(w), Some(false), "{w:?}");
        }
        let Plan::Window { options, .. } = plan(&os(&["attach", "--window", "-t", "w"])) else {
            panic!("a window");
        };
        assert_eq!(
            options.session.and_then(|s| s.session).as_deref(),
            Some("w"),
            "the instance is asked for that session"
        );
    }

    /// Broken, the window start would look for the window program under
    /// another name or in another folder than the installed one.
    #[test]
    fn the_window_program_is_the_main_executable_beside_this_one() {
        let dir = std::env::temp_dir().join("console-beside");
        let me = dir.join(format!("{}.com", crabitty_brand::BINARY_NAME));
        assert_eq!(
            window_program_beside(&me),
            dir.join(format!(
                "{}{}",
                crabitty_brand::BINARY_NAME,
                std::env::consts::EXE_SUFFIX
            ))
        );
    }
}
