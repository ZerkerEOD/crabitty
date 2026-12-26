//! The screen: a guardian that keeps the terminal safe and runs programs
//! here, and the screen itself, which it starts.
//!
//! - [`args`]: the arguments.
//! - [`run`]: the loop on the terminal, [`typed`] its keys; [`source`] and [`outside`] are what
//!   it works with (a test puts its own in their place).
//! - [`app`]: the state, the keys and the pointer; [`rows`]: from a snapshot
//!   to rows; [`spelling`]: one folder written in two ways; [`view_state`]: what is remembered.
//! - [`draw`], [`detail`], [`activity`], [`lists`], [`text`]: drawing.
//! - [`open`]: where and how things open; [`request`]: what the screen asks
//!   its guardian to run.

pub mod activity;
pub mod app;
pub mod args;
pub mod detail;
pub mod draw;
pub mod lists;
pub mod open;
pub mod outside;
pub mod request;
pub mod rows;
pub mod run;
pub mod source;
pub mod spelling;
pub mod text;
pub mod typed;
pub mod view_state;

use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;

use crabitty_core::shown_time::ShownZone;
use crabitty_tui::app::run::Io;
use crabitty_tui::app::{status, term};
use crabitty_tui::probe::ProbeContext;

use args::{Args, FOREGROUND, INNER};
use request::{Back, Request};
use run::{Outcome, Parts};

use crate::product::{InSession, Product};
use crate::settings::{self, Settings};
use crate::store::Store;
use crate::{EXIT_RUN_HERE, SCREEN_WORD};

/// The folder of the screen's own files under the product's state folder.
const FOLDER: &str = "repositories";

/// Runs the screen role. `args` are the arguments after `screen`:
/// `[--at FOLDER] [--page activity]`, and the guardian's own inner word.
pub fn main(args: Vec<OsString>) -> ExitCode {
    if args.len() == 1 && args[0] == FOREGROUND {
        return match term::take_foreground() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let parsed = match args::parse(&args) {
        Ok(a) => a,
        Err(e) => {
            say(&format!(
                "{e}\nusage: repositories {SCREEN_WORD} [--at FOLDER] [--page activity]"
            ));
            return ExitCode::from(2);
        }
    };
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        say("the screen needs a terminal on standard input and output");
        return ExitCode::FAILURE;
    }
    if args::is_inner(&args) {
        inner(parsed)
    } else {
        guardian(&args)
    }
}

fn say(text: &str) {
    eprintln!("repositories: {text}");
}

/// The screen's own folder; `None` when this account has no state folder.
fn folder() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state.join(FOLDER))
}

/// The process the person started: runs the screen as its child, puts the
/// terminal back if the screen is killed, and runs on the clean terminal
/// what the screen asks for, as often as it asks.
fn guardian(args: &[OsString]) -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            say(&format!("this program's own path is not known: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let mut back: Option<Back> = None;
    loop {
        // An empty name tells the screen that nothing can run here.
        let file = folder()
            .and_then(|f| request::place_in(&f).ok())
            .unwrap_or_default();
        let mut cmd = Command::new(&exe);
        cmd.arg(SCREEN_WORD).arg(INNER).arg(&file);
        match &back {
            // The start's folder and page were for the first time.
            Some(b) => {
                if let Ok(text) = serde_json::to_string(b) {
                    cmd.arg("--back").arg(text);
                }
            }
            None => {
                cmd.args(args);
            }
        }
        let status = match term::guard(cmd) {
            Ok(s) => s,
            Err(e) => {
                say(&format!("the terminal could not be set up: {e}"));
                return ExitCode::FAILURE;
            }
        };
        if status.code() != Some(i32::from(EXIT_RUN_HERE)) {
            if !file.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&file);
            }
            return ExitCode::from(term::passed_on(&status));
        }
        back = Some(match Request::take(&file) {
            Ok(r) => here(r, &exe),
            Err(e) => Back {
                note: Some(format!(
                    "The program was not started. {}",
                    text::sentence(&e.to_string())
                )),
                ..Back::default()
            },
        });
    }
}

/// Runs one request on the clean terminal; returns where the screen comes
/// back to and what it says there.
fn here(r: Request, exe: &Path) -> Back {
    let mut cmd = Command::new(&r.program);
    cmd.args(&r.args).current_dir(&r.dir);
    let mut foreground = Command::new(exe);
    foreground.args([SCREEN_WORD, FOREGROUND]);
    let mut back = r.back;
    let name = PathBuf::from(&r.program)
        .file_stem()
        .map(|n| text::cut_end(&n.to_string_lossy(), 40))
        .unwrap_or_default();
    back.note = match term::run_between(cmd, &foreground) {
        Ok(s) if s.success() || r.shell => None,
        Ok(s) => Some(match s.code() {
            Some(c) => format!("{name} ended with exit code {c}."),
            None => format!("{name} was ended by a signal."),
        }),
        Err(e) => Some(format!(
            "{name} could not be started. {}",
            text::sentence(&e.to_string())
        )),
    };
    back
}

/// The screen itself, as the guardian's child.
fn inner(args: Args) -> ExitCode {
    let request = args.request.filter(|f| !f.as_os_str().is_empty());
    let (settings, notes) = Settings::load();
    let restorer = match term::Restorer::raw() {
        Ok(r) => r,
        Err(e) => {
            say(&format!("the terminal could not be set up: {e}"));
            return ExitCode::FAILURE;
        }
    };
    term::watch_guardian();
    let io = Io {
        restorer,
        size: Box::new(term::size),
        on_resize: Box::new(term::on_resize),
        input: term::input(),
    };
    let parts = Parts {
        source: Box::new(|settings, wake| Box::new(Store::start(settings, wake))),
        outside: Arc::new(outside::System { folder: folder() }),
        watch: Box::new(settings::watch),
        openers: open::Openers {
            product: Product::find(),
            session: InSession::from_env(),
            vars: open::Vars::from_env(),
            guardian: request.is_some(),
        },
        settings,
        notes,
        state_file: folder().map(|f| f.join(view_state::FILE)),
        start: app::Start {
            at: args.at,
            page: args.page,
            back: args.back,
            cwd: std::env::current_dir().ok(),
            home: status::home_folder(),
        },
        zone: ShownZone::machine(),
        clock: Box::new(now_ms),
        terminal: ProbeContext::from_env(),
    };
    match run::run_on(io, parts) {
        Outcome::Left => ExitCode::SUCCESS,
        Outcome::Here(r) => {
            let written = match &request {
                Some(f) => r.write(f),
                None => Err(std::io::Error::other("nothing waits to run it")),
            };
            match written {
                Ok(()) => ExitCode::from(EXIT_RUN_HERE),
                Err(e) => {
                    say(&format!("the program was not started: {e}"));
                    ExitCode::FAILURE
                }
            }
        }
        Outcome::Failed(why) => {
            say(&why);
            ExitCode::FAILURE
        }
    }
}

/// Milliseconds since 1970.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
