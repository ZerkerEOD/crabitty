//! What the store uses outside this program, given in one piece so that a
//! test can give its own: git, the product's command line and `gh`, the
//! folders, the pace of the clock.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::github;
use crate::product::{Product, find_gh};
use crate::scan::git::{Git, SystemGit};
use crate::scan::proc::{self, Output, Stop};
use crate::scan::queue::Pace;
use crate::scan::{files, paths};

/// The programs asked besides git.
pub trait Outside: Send + Sync {
    /// Looks for them again.
    fn look(&self);
    /// Asks the product's session program.
    ///
    /// # Errors
    /// [`Stop`] when there is no answer.
    fn product(
        &self,
        question: &[OsString],
        time: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Output, Stop>;
    /// Asks `gh`.
    ///
    /// # Errors
    /// [`Stop`] when there is no answer.
    fn gh(&self, question: &[OsString], cancelled: &dyn Fn() -> bool) -> Result<Output, Stop>;
}

/// Everything outside this program.
pub struct Parts {
    /// git.
    pub git: Arc<dyn Git>,
    /// The other programs.
    pub outside: Arc<dyn Outside>,
    /// The screen's state folder; without one nothing is kept.
    pub state: Option<PathBuf>,
    /// The home folder.
    pub home: Option<PathBuf>,
    /// The person's own settings folder, for git's settings in it.
    pub settings_folder: Option<PathBuf>,
    /// This computer's name.
    pub host: Option<String>,
    /// How many repositories are read at once.
    pub workers: usize,
    /// How often things are read.
    pub pace: Pace,
}

impl Parts {
    /// The real ones.
    #[must_use]
    pub fn system() -> Self {
        let state = files::state_folder();
        let home = paths::home();
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        Self {
            git: Arc::new(SystemGit::new(state.clone(), home.clone())),
            outside: Arc::new(System {
                state: state.clone(),
                found: Mutex::new(None),
            }),
            state,
            home,
            settings_folder: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            host: crate::others::this_host(),
            workers: if processors <= 2 { 2 } else { 4 },
            pace: Pace::default(),
        }
    }
}

#[derive(Clone)]
struct Programs {
    session: Option<PathBuf>,
    gh: Option<PathBuf>,
}

struct System {
    state: Option<PathBuf>,
    found: Mutex<Option<Programs>>,
}

impl System {
    fn programs(&self) -> Programs {
        self.found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| Programs {
                session: Product::find().session,
                gh: find_gh(),
            })
            .clone()
    }

    /// `program` in a folder of ours: whatever it looks for in the folder
    /// it runs in, it does not find a repository there.
    fn command(&self, program: PathBuf) -> Result<Command, Stop> {
        let mut c = Command::new(program);
        // Said to this process by the one that watches over its terminal.
        c.env_remove(format!("{}_CLIENT_GUARDED", crabitty_brand::ENV_PREFIX));
        if let Some(state) = &self.state {
            files::make_private(state)
                .map_err(|e| Stop::Start(format!("the state folder cannot be used ({e})")))?;
            c.current_dir(state);
        }
        Ok(c)
    }
}

impl Outside for System {
    fn look(&self) {
        *self.found.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn product(
        &self,
        question: &[OsString],
        time: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Output, Stop> {
        let mut c = self.command(self.programs().session.ok_or(Stop::NotFound)?)?;
        c.args(question);
        proc::run(c, time, crate::others::MAX_ANSWER, cancelled)
    }

    fn gh(&self, question: &[OsString], cancelled: &dyn Fn() -> bool) -> Result<Output, Stop> {
        let program = self.programs().gh.ok_or(Stop::NotFound)?;
        if self.state.is_none() {
            // It would run git in whatever folder this program is in.
            return Err(Stop::Start("there is no state folder to run it in".into()));
        }
        let mut c = self.command(program)?;
        c.args(question)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            // The name asked about is one on github.com.
            .env("GH_HOST", "github.com")
            .env("NO_COLOR", "1");
        for other in ["GH_REPO", "GH_FORCE_TTY", "GH_DEBUG", "CLICOLOR_FORCE"] {
            c.env_remove(other);
        }
        proc::run(c, github::TIME, github::MAX_ANSWER, cancelled)
    }
}
