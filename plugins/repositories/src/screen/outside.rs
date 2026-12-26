//! What the screen does outside itself: running the product's commands and
//! editing the list of locations. Behind a trait, so that a test records
//! what would have been done.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use super::open::{Command, Place, failure};
use crate::settings::{self, EditError, Settings};

/// How long a command that opens a tab or a split may take.
const PATIENCE: Duration = Duration::from_secs(15);
/// How long a new window is watched for an early failure. The command that
/// opened it may live as long as the window.
const WINDOW_WATCH: Duration = Duration::from_secs(3);
/// Most bytes kept of a command's output.
const MAX_OUTPUT: u64 = 64 << 10;

/// The world outside the screen.
pub trait Outside: Send + Sync {
    /// Runs a command that opens something and waits for its answer; called
    /// on a thread of its own.
    ///
    /// # Errors
    /// Why nothing opened, as a sentence.
    fn run(&self, command: &Command) -> Result<(), String>;
    /// Adds a location to the settings.
    ///
    /// # Errors
    /// The settings could not be edited.
    fn add_folder(&self, folder: &Path) -> Result<(), EditError>;
    /// Removes a location from the settings.
    ///
    /// # Errors
    /// The settings could not be edited.
    fn remove_folder(&self, folder: &Path) -> Result<(), EditError>;
    /// The settings as they are now, and what to say about them.
    fn settings(&self) -> (Settings, Vec<String>);
}

/// The real one.
#[derive(Clone, Copy, Debug, Default)]
pub struct System;

impl Outside for System {
    fn run(&self, command: &Command) -> Result<(), String> {
        run(command)
    }
    fn add_folder(&self, folder: &Path) -> Result<(), EditError> {
        settings::add_folder(folder)
    }
    fn remove_folder(&self, folder: &Path) -> Result<(), EditError> {
        settings::remove_folder(folder)
    }
    fn settings(&self) -> (Settings, Vec<String>) {
        Settings::load()
    }
}

fn run(c: &Command) -> Result<(), String> {
    if !c.dir.is_dir() {
        return Err(format!(
            "The folder {} is not there any more.",
            super::text::sentence(&c.dir.to_string_lossy()).trim_end_matches('.')
        ));
    }
    let mut cmd = std::process::Command::new(&c.program);
    cmd.args(&c.args)
        .env_remove(crabitty_tui::app::term::guarded_variable())
        .stdin(Stdio::null());
    if c.place == Place::Window {
        return window(cmd);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("The {} did not open. {}", c.place.noun(), cause(&e)))?;
    let out = reader(child.stdout.take());
    let err = reader(child.stderr.take());
    let Some(status) = wait(&mut child, PATIENCE) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "The {} did not open. The session did not answer in time.",
            c.place.noun()
        ));
    };
    if status.success() {
        return Ok(());
    }
    Err(failure(c.place, status.code(), &text(out), &text(err)))
}

/// Opens a window. Its command is left running: it may be the window's own
/// process, so it gets a process group of its own (closing this pane does
/// not end it) and no pipe that would break under it.
fn window(mut cmd: std::process::Command) -> Result<(), String> {
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("The window did not open. {}", cause(&e)))?;
    match wait(&mut child, WINDOW_WATCH) {
        Some(s) if !s.success() => Err(failure(Place::Window, s.code(), "", "")),
        Some(_) => Ok(()),
        None => {
            // Reaped when it ends, however long that takes.
            let _ = std::thread::Builder::new()
                .name("window".into())
                .spawn(move || child.wait());
            Ok(())
        }
    }
}

fn cause(e: &std::io::Error) -> String {
    super::text::sentence(&e.to_string())
}

type Output = Option<std::thread::JoinHandle<String>>;

fn reader(from: Option<impl Read + Send + 'static>) -> Output {
    let mut from = from?;
    std::thread::Builder::new()
        .name("command-output".into())
        .spawn(move || {
            let mut kept = Vec::new();
            let _ = from.by_ref().take(MAX_OUTPUT).read_to_end(&mut kept);
            // The rest is read and dropped, so that the command never waits
            // for a full pipe.
            let _ = std::io::copy(&mut from, &mut std::io::sink());
            String::from_utf8_lossy(&kept).into_owned()
        })
        .ok()
}

fn text(o: Output) -> String {
    o.and_then(|t| t.join().ok()).unwrap_or_default()
}

fn wait(child: &mut Child, patience: Duration) -> Option<std::process::ExitStatus> {
    let end = Instant::now() + patience;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(15)),
            _ => return None,
        }
    }
}
