//! What the screen does outside itself: running the product's commands and
//! editing the list of locations. Behind a trait, so that a test records
//! what would have been done.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::open::{Command, Place, failure};
use crate::product::Product;
use crate::settings::{self, EditError, Settings};

/// How long a command that opens a tab or a split may take.
const PATIENCE: Duration = Duration::from_secs(15);
/// How long a new window is watched for an early failure. The command that
/// opened it may live as long as the window.
const WINDOW_WATCH: Duration = Duration::from_secs(3);
/// Most bytes kept of a command's output.
const MAX_OUTPUT: u64 = 64 << 10;

/// Why a command opened nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failed {
    /// Its program is not there (any more).
    NotThere,
    /// Anything else, as a sentence.
    Said(String),
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        Self::Said(why)
    }
}

/// The world outside the screen.
pub trait Outside: Send + Sync {
    /// Runs a command that opens something and waits for its answer; called
    /// on a thread of its own.
    ///
    /// # Errors
    /// Why nothing opened.
    fn run(&self, command: &Command) -> Result<(), Failed>;
    /// Looks for the product's programs.
    fn product(&self) -> Product;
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
    /// Whether git's settings, the person's own or those of one of these
    /// repositories, name the person's address: without one no commit can
    /// be told to be theirs. Reads files; called on a thread of its own.
    fn knows_address(&self, repositories: &[PathBuf]) -> bool;
}

/// The real one.
#[derive(Clone, Debug, Default)]
pub struct System {
    /// The screen's own folder, for what a new window's command says.
    pub folder: Option<PathBuf>,
}

impl Outside for System {
    fn run(&self, command: &Command) -> Result<(), Failed> {
        run(command, self.folder.as_deref())
    }
    fn product(&self) -> Product {
        Product::find()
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
    fn knows_address(&self, repositories: &[PathBuf]) -> bool {
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        crate::store::activity::own_email(crate::scan::paths::home().as_deref(), config.as_deref())
            .is_some()
            || repositories.iter().any(|r| {
                crabitty_gitread::find::at(r)
                    .and_then(|r| crabitty_gitread::config::user_email(&r))
                    .is_some()
            })
    }
}

/// Runs `command`; when its program is gone (an update took the old build
/// away under an open screen), looks for the product's programs once more
/// and runs it with those. Also returns the programs found, for what is
/// opened next.
pub fn run_or_look_again(
    outside: &dyn Outside,
    command: &Command,
) -> (Result<(), String>, Option<Product>) {
    match outside.run(command) {
        Ok(()) => return (Ok(()), None),
        Err(Failed::Said(why)) => return (Err(why), None),
        Err(Failed::NotThere) => {}
    }
    let product = outside.product();
    let again = match command.through(&product) {
        Some(c) => outside.run(&c),
        None => Err(Failed::NotThere),
    };
    match again {
        Ok(()) => (Ok(()), Some(product)),
        Err(Failed::Said(why)) => (Err(why), Some(product)),
        Err(Failed::NotThere) => (
            Err(format!(
                "The {} did not open: its program is gone, as after an update. Close this screen \
                 and open it again.",
                command.place.noun()
            )),
            None,
        ),
    }
}

/// A command that did not start.
fn not_started(place: Place, e: &std::io::Error) -> Failed {
    if e.kind() == std::io::ErrorKind::NotFound {
        Failed::NotThere
    } else {
        Failed::Said(format!("The {} did not open. {}", place.noun(), cause(e)))
    }
}

fn run(c: &Command, folder: Option<&Path>) -> Result<(), Failed> {
    if !c.dir.is_dir() {
        return Err(Failed::Said(format!(
            "The folder {} is not there any more.",
            super::text::sentence(&c.dir.to_string_lossy()).trim_end_matches('.')
        )));
    }
    let mut cmd = std::process::Command::new(&c.program);
    cmd.args(&c.args)
        .env_remove(crabitty_tui::app::term::guarded_variable())
        .stdin(Stdio::null());
    if c.place == Place::Window {
        return window(cmd, folder);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| not_started(c.place, &e))?;
    let out = reader(child.stdout.take());
    let err = reader(child.stderr.take());
    let Some(status) = wait(&mut child, PATIENCE) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Failed::Said(format!(
            "The {} did not open. The session did not answer in time.",
            c.place.noun()
        )));
    };
    if status.success() {
        return Ok(());
    }
    Err(failure(c.place, status.code(), &text(out), &text(err)).into())
}

/// Opens a window. Its command is left running: it may be the window's own
/// process, so it gets a process group of its own (closing this pane does
/// not end it), and what it says goes to a file and not to a pipe, which
/// would break under it when the screen ends.
fn window(mut cmd: std::process::Command, folder: Option<&Path>) -> Result<(), Failed> {
    let said = folder.and_then(Said::new);
    cmd.stdout(Stdio::null())
        .stderr(match said.as_ref().and_then(Said::writer) {
            Some(f) => Stdio::from(f),
            None => Stdio::null(),
        });
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| not_started(Place::Window, &e))?;
    match wait(&mut child, WINDOW_WATCH) {
        Some(s) if !s.success() => {
            let text = said.as_ref().map(Said::text).unwrap_or_default();
            Err(failure(Place::Window, s.code(), "", &text).into())
        }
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

/// A file for what a command says on its error output, removed when it was
/// read or is no longer wanted (a program that still has it open goes on
/// writing into nothing).
struct Said(PathBuf, std::fs::File);

impl Said {
    fn new(folder: &Path) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        super::view_state::make_folder(folder).ok()?;
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = folder.join(format!("window-{}-{nanos}-{n}.txt", std::process::id()));
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            o.mode(0o600);
        }
        let file = o.open(&path).ok()?;
        Some(Self(path, file))
    }

    fn writer(&self) -> Option<std::fs::File> {
        self.1.try_clone().ok()
    }

    fn text(&self) -> String {
        let mut kept = Vec::new();
        if let Ok(f) = std::fs::File::open(&self.0) {
            let _ = f.take(MAX_OUTPUT).read_to_end(&mut kept);
        }
        String::from_utf8_lossy(&kept).into_owned()
    }
}

impl Drop for Said {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp(name: &str) -> Temp {
        let dir = std::env::temp_dir().join(format!("rs-out-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("folder");
        Temp(dir)
    }

    /// The system's own command interpreter with a script of ours.
    fn command(dir: &Path, unix: &str, windows: &str) -> Command {
        let (program, args) = if cfg!(windows) {
            let shell = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
            (PathBuf::from(shell), ["/d", "/c", windows])
        } else {
            (PathBuf::from("/bin/sh"), ["-c", unix, "sh"])
        };
        Command {
            program,
            args: args.iter().map(std::ffi::OsString::from).collect(),
            dir: dir.to_owned(),
            place: Place::Window,
            done: String::new(),
        }
    }

    /// Broken, this shows a window that did not open told by a number, or
    /// the file for its words left behind.
    #[test]
    fn a_window_that_fails_says_why() {
        let t = temp("window");
        let own = t.0.join("own");
        let system = System {
            folder: Some(own.clone()),
        };
        let c = command(
            &t.0,
            "echo 'no display was found' >&2; exit 1",
            "echo no display was found 1>&2& exit 1",
        );
        let said = system.run(&c).expect_err("it failed");
        assert_eq!(
            said,
            Failed::Said("The window did not open. no display was found.".into())
        );
        let left: Vec<_> = std::fs::read_dir(&own).expect("own folder").collect();
        assert!(left.is_empty(), "{left:?}");
        // Without a folder the exit code still says something.
        let said = System::default().run(&c).expect_err("it failed");
        assert_eq!(
            said,
            Failed::Said("The window did not open. The command ended with exit code 1.".into())
        );
        let gone = Command {
            dir: t.0.join("gone"),
            ..c
        };
        let said = system.run(&gone).expect_err("no folder");
        assert!(
            matches!(&said, Failed::Said(s) if s.contains("is not there any more")),
            "{said:?}"
        );
        // The program itself.
        for place in [Place::Window, Place::Tab] {
            let gone = Command {
                program: t.0.join("no-program"),
                dir: t.0.clone(),
                place,
                ..gone.clone()
            };
            assert_eq!(system.run(&gone), Err(Failed::NotThere), "{place:?}");
        }
    }

    /// Broken, this shows the screen waiting for as long as a window is
    /// open, or its command ended with the watch.
    #[test]
    fn a_window_that_stays_open_is_left_alone() {
        let t = temp("stays");
        let mark = t.0.join("done.txt");
        let system = System {
            folder: Some(t.0.join("own")),
        };
        let mut c = command(
            &t.0,
            "sleep 8; echo words >&2; echo x > \"$1\"",
            &format!(
                "ping -n 9 127.0.0.1 >nul& echo words 1>&2& echo x> {}",
                mark.display()
            ),
        );
        if cfg!(not(windows)) {
            c.args.push(mark.clone().into_os_string());
        }
        system.run(&c).expect("it is open");
        assert!(!mark.exists(), "waited for the end");
        let end = Instant::now() + Duration::from_secs(30);
        while !mark.exists() {
            assert!(Instant::now() < end, "the command did not go on");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
