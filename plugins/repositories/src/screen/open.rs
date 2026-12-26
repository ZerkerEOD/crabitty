//! Opening things: which places there are and why not, which program is
//! meant, and the command line of the product that opens it there. Nothing
//! is started here; [`super::outside`] does that.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::request::{Back, Request};
use crate::product::{InSession, Product};
use crate::settings::{OpenIn, Settings};

/// Where something opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// A new tab.
    Tab,
    /// A split beside the screen's pane.
    Beside,
    /// A split below it.
    Below,
    /// A new window.
    Window,
    /// The screen's own pane; the screen comes back afterwards.
    Here,
}

impl Place {
    /// Every place, in the order of the list.
    pub const ALL: [Self; 5] = [
        Self::Tab,
        Self::Beside,
        Self::Below,
        Self::Window,
        Self::Here,
    ];

    /// Its name in the list.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Tab => "In a new tab",
            Self::Beside => "In a split beside this pane",
            Self::Below => "In a split below this pane",
            Self::Window => "In a new window",
            Self::Here => "Here, and come back afterwards",
        }
    }

    /// What did not open, at the start of a sentence.
    #[must_use]
    pub fn noun(self) -> &'static str {
        match self {
            Self::Tab => "tab",
            Self::Beside | Self::Below => "split",
            Self::Window => "window",
            Self::Here => "program",
        }
    }
}

impl From<OpenIn> for Place {
    fn from(o: OpenIn) -> Self {
        match o {
            OpenIn::Tab => Self::Tab,
            OpenIn::Split => Self::Beside,
            OpenIn::Window => Self::Window,
            OpenIn::Here => Self::Here,
        }
    }
}

/// What opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// The person's shell.
    Shell,
    /// Their editor.
    Editor,
    /// An agent, with the command line the agents plugin gave.
    Agent {
        /// The name shown.
        title: String,
        /// Program first.
        argv: Vec<String>,
    },
    /// An agent's run, resumed with the command line the agents plugin gave.
    Resume {
        /// The name shown.
        title: String,
        /// Program first.
        argv: Vec<String>,
    },
    /// A program of the setting "Open with".
    Program(Vec<String>),
}

impl What {
    /// What it is called in a sentence.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Shell => "a shell".to_owned(),
            Self::Editor => "your editor".to_owned(),
            Self::Agent { title, .. } => title.clone(),
            Self::Resume { title, .. } => format!("the last run of {title}"),
            Self::Program(argv) => argv.first().cloned().unwrap_or_default(),
        }
    }
}

/// The variables that say which programs are meant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Vars {
    /// `PATH`.
    pub path: Option<OsString>,
    /// `VISUAL`.
    pub visual: Option<String>,
    /// `EDITOR`.
    pub editor: Option<String>,
    /// `SHELL`.
    pub shell: Option<PathBuf>,
    /// `COMSPEC` (Windows).
    pub comspec: Option<PathBuf>,
    /// `PATHEXT` (Windows).
    pub pathext: Option<String>,
    /// The home folder, for `~/` in a command line.
    pub home: Option<PathBuf>,
}

impl Vars {
    /// From this process.
    #[must_use]
    pub fn from_env() -> Self {
        let text = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let path = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Self {
            path: std::env::var_os("PATH"),
            visual: text("VISUAL"),
            editor: text("EDITOR"),
            shell: path("SHELL"),
            comspec: path("COMSPEC"),
            pathext: text("PATHEXT"),
            home: path(if cfg!(windows) { "USERPROFILE" } else { "HOME" }),
        }
    }

    /// The program `name` as a full path: a path as it is, a name in `PATH`
    /// and, on macOS, in the folders of Homebrew, which a window started
    /// from the Finder does not have in its `PATH`.
    #[must_use]
    pub fn find(&self, name: &OsStr) -> Option<PathBuf> {
        if name.is_empty() {
            return None;
        }
        let as_path = Path::new(name);
        if let (Ok(rest), Some(home)) = (as_path.strip_prefix("~"), &self.home) {
            return self.runnable(&home.join(rest));
        }
        if as_path.is_absolute() {
            return self.runnable(as_path);
        }
        if as_path.components().count() > 1 {
            // Relative to which folder? The person's setting cannot say.
            return None;
        }
        let mut folders: Vec<PathBuf> = self
            .path
            .as_ref()
            .map(|p| std::env::split_paths(p).collect())
            .unwrap_or_default();
        if cfg!(target_os = "macos") {
            folders.push("/opt/homebrew/bin".into());
            folders.push("/usr/local/bin".into());
        }
        folders
            .iter()
            // An empty or relative entry means the current folder, which may
            // be a repository's: a program there is never what was meant.
            .filter(|f| f.is_absolute())
            .find_map(|f| self.runnable(&f.join(name)))
    }

    #[cfg(not(windows))]
    fn runnable(&self, p: &Path) -> Option<PathBuf> {
        let m = std::fs::metadata(p).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if m.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        m.is_file().then(|| p.to_owned())
    }

    #[cfg(windows)]
    fn runnable(&self, p: &Path) -> Option<PathBuf> {
        let list = self.pathext.as_deref().unwrap_or(".COM;.EXE;.BAT;.CMD");
        let known: Vec<&str> = list
            .split(';')
            .map(|e| e.trim().trim_start_matches('.'))
            .filter(|e| !e.is_empty())
            .collect();
        let has = p
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| known.iter().any(|k| k.eq_ignore_ascii_case(e)));
        if has && p.is_file() {
            return Some(p.to_owned());
        }
        known.iter().find_map(|e| {
            let mut name = p.as_os_str().to_owned();
            name.push(".");
            name.push(e.to_ascii_lowercase());
            let p = PathBuf::from(name);
            p.is_file().then_some(p)
        })
    }
}

/// Why each place cannot be used; `None`: it can.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Places {
    /// Tabs and splits.
    pub session: Option<String>,
    /// Windows.
    pub window: Option<String>,
    /// Here.
    pub here: Option<String>,
}

impl Places {
    /// Why `place` cannot be used.
    #[must_use]
    pub fn why_not(&self, place: Place) -> Option<&str> {
        match place {
            Place::Tab | Place::Beside | Place::Below => self.session.as_deref(),
            Place::Window => self.window.as_deref(),
            Place::Here => self.here.as_deref(),
        }
    }
}

/// A command of the product that opens something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The product's program.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// The folder it opens in (checked before it is started).
    pub dir: PathBuf,
    /// Where.
    pub place: Place,
    /// What the person is told once it is open.
    pub done: String,
}

/// What to do to open something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Run the product's command.
    Run(Command),
    /// End the screen; the guardian runs this and starts the screen again.
    Here(Request),
}

/// Everything that decides how things open.
#[derive(Clone, Debug)]
pub struct Openers {
    /// The product's programs.
    pub product: Product,
    /// The session this pane is in.
    pub session: Option<InSession>,
    /// The environment's part.
    pub vars: Vars,
    /// Whether a guardian waits to run something here.
    pub guardian: bool,
}

impl Openers {
    /// Which places can be used.
    #[must_use]
    pub fn places(&self) -> Places {
        let session = if self.session.is_none() {
            Some("This pane is not in a session, so it has no tabs and splits to add to.".into())
        } else if self.product.session.is_none() && self.product.launcher.is_none() {
            Some("The program that opens tabs and splits was not found.".into())
        } else {
            None
        };
        Places {
            session,
            window: self
                .product
                .launcher
                .is_none()
                .then(|| "The program that opens windows was not found.".into()),
            here: (!self.guardian)
                .then(|| "The folder this needs for a short note could not be made.".into()),
        }
    }

    /// The program and arguments of `what`; `None`: the shell of a new pane,
    /// which is no program at all.
    fn program(&self, settings: &Settings, what: &What) -> Result<Option<Program>, String> {
        let named = |argv: &[String], hint: &str| -> Result<Option<Program>, String> {
            let Some((first, rest)) = argv.split_first() else {
                return Err(format!("There is no program to start. {hint}"));
            };
            match self.vars.find(OsStr::new(first)) {
                Some(p) => Ok(Some((p, rest.iter().map(OsString::from).collect()))),
                None => Err(format!("{first} was not found. {hint}")),
            }
        };
        match what {
            What::Shell => Ok(None),
            What::Editor => self.editor(settings).map(Some),
            What::Agent { argv, .. } | What::Resume { argv, .. } => named(
                argv,
                "The agents plugin starts this agent by that name; check that it is installed.",
            ),
            What::Program(argv) => named(
                argv,
                "Check \"Open with\" in the settings of the Repositories plugin.",
            ),
        }
    }

    /// The editor: the setting, else `VISUAL`, `EDITOR`, else the first of a
    /// short list that is installed.
    fn editor(&self, settings: &Settings) -> Result<Program, String> {
        const HINT: &str = "Set \"Editor\" in the settings of the Repositories plugin.";
        if let Some((first, rest)) = settings.editor.split_first() {
            return self
                .vars
                .find(OsStr::new(first))
                .map(|p| (p, rest.iter().map(OsString::from).collect()))
                .ok_or_else(|| format!("The editor {first} was not found. {HINT}"));
        }
        for (name, value) in [("VISUAL", &self.vars.visual), ("EDITOR", &self.vars.editor)] {
            let Some(value) = value else { continue };
            // A path with spaces in it, or a command line.
            if let Some(p) = self.vars.find(OsStr::new(value.trim())) {
                return Ok((p, Vec::new()));
            }
            let words = crate::settings::split_line(value);
            let Some((first, rest)) = words.split_first() else {
                continue;
            };
            return self
                .vars
                .find(OsStr::new(first))
                .map(|p| (p, rest.iter().map(OsString::from).collect()))
                .ok_or_else(|| {
                    format!("The editor {first}, which {name} names, was not found. {HINT}")
                });
        }
        let usual: &[&str] = if cfg!(windows) {
            &["nvim", "vim", "notepad"]
        } else {
            &["nvim", "vim", "vi"]
        };
        usual
            .iter()
            .find_map(|n| self.vars.find(OsStr::new(n)))
            .map(|p| (p, Vec::new()))
            .ok_or_else(|| format!("No editor was found. {HINT}"))
    }

    /// The shell for "here", where there is no new pane to bring its own.
    fn shell(&self) -> PathBuf {
        if cfg!(windows) {
            self.vars
                .comspec
                .clone()
                .unwrap_or_else(|| "cmd.exe".into())
        } else {
            self.vars
                .shell
                .clone()
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| "/bin/sh".into())
        }
    }

    /// How to open `what` in `dir` at `place`. `name` is what the person
    /// calls the folder; `back` is where the screen comes back to.
    ///
    /// # Errors
    /// Why it cannot be opened, as a sentence.
    pub fn plan(
        &self,
        settings: &Settings,
        what: &What,
        place: Place,
        dir: &Path,
        name: &str,
        back: &Back,
    ) -> Result<Plan, String> {
        if let Some(why) = self.places().why_not(place) {
            return Err(why.to_owned());
        }
        let program = self.program(settings, what)?;
        if place == Place::Here {
            let shell = program.is_none();
            let (program, args) = program.unwrap_or_else(|| (self.shell(), Vec::new()));
            return Ok(Plan::Here(Request {
                program: program.into_os_string(),
                args,
                dir: dir.as_os_str().to_owned(),
                label: what.label(),
                shell,
                back: back.clone(),
            }));
        }
        let mut args: Vec<OsString> = Vec::new();
        let mut words = |w: &[&str]| args.extend(w.iter().map(OsString::from));
        match place {
            Place::Window => words(&["new", "--window"]),
            Place::Tab => words(&["new-tab"]),
            _ => {
                let pane = self.session.as_ref().map_or("", |s| s.pane.as_str());
                let target = format!("%{}", pane.trim_start_matches('%'));
                let side = if place == Place::Beside { "-h" } else { "-v" };
                words(&["split", "-t", &target, side]);
            }
        }
        args.push("-c".into());
        args.push(dir.as_os_str().to_owned());
        if place != Place::Window {
            args.push("--json".into());
        }
        if let Some((program, rest)) = program {
            args.push("--".into());
            args.push(program.into_os_string());
            args.extend(rest);
        }
        let command = Command {
            program: PathBuf::new(),
            args,
            dir: dir.to_owned(),
            place,
            done: format!("Opened {} in {name}.", what.label()),
        };
        command
            .through(&self.product)
            .map(Plan::Run)
            .ok_or_else(|| "The program that opens this was not found.".to_owned())
    }
}

/// The word that makes the session program run a command of the product.
const CONTROL: &str = "ctl";

impl Command {
    /// The same command run by the programs of `product`; `None` when it has
    /// none for it. Tabs and splits are the session program's; the launcher
    /// passes them on to the session program of its own build, which after
    /// an update is the only way to find it from here (on Windows every
    /// build has a folder of its own).
    #[must_use]
    pub fn through(&self, product: &Product) -> Option<Self> {
        let words = self
            .args
            .iter()
            .skip(usize::from(self.args.first().is_some_and(|a| a == CONTROL)))
            .cloned();
        let session = product.session.as_ref();
        let (program, args) = match session.filter(|_| self.place != Place::Window) {
            Some(s) => (s, std::iter::once(CONTROL.into()).chain(words).collect()),
            None => (product.launcher.as_ref()?, words.collect()),
        };
        Some(Self {
            program: program.clone(),
            args,
            ..self.clone()
        })
    }
}

type Program = (PathBuf, Vec<OsString>);

/// What the person is told when the product's command failed: its own
/// message when it gave one, else what its exit code means.
#[must_use]
pub fn failure(place: Place, code: Option<i32>, stdout: &str, stderr: &str) -> String {
    let said = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| v.get("error")?.get("message")?.as_str().map(str::to_owned))
        .or_else(|| {
            stderr
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let said = super::text::sentence(&said);
    let why = if said.is_empty() {
        match code {
            Some(3) => "The session is not there any more.".to_owned(),
            Some(4) => "The session daemon is not running.".to_owned(),
            Some(5) => "The session daemon is of another version.".to_owned(),
            Some(6) => "The connection to it failed.".to_owned(),
            Some(7) => "The session refused it.".to_owned(),
            Some(8) => "The session did not answer in time.".to_owned(),
            Some(c) => format!("The command ended with exit code {c}."),
            None => "The command was ended by the system.".to_owned(),
        }
    } else {
        said
    };
    format!("The {} did not open. {why}", place.noun())
}
