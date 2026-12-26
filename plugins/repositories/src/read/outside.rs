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
                programs: Finding::new(|| Programs {
                    product: Product::find(),
                    gh: find_gh(),
                }),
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

/// The programs there are.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Programs {
    product: Product,
    gh: Option<PathBuf>,
}

/// The programs last found. An update can take one away under an open
/// screen; then they are looked for again, once for a question.
struct Finding {
    found: Mutex<Option<Programs>>,
    find: Box<dyn Fn() -> Programs + Send + Sync>,
}

impl Finding {
    fn new(find: impl Fn() -> Programs + Send + Sync + 'static) -> Self {
        Self {
            found: Mutex::new(None),
            find: Box::new(find),
        }
    }

    fn forget(&self) {
        *self.found.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The programs known; looked for when none are, or when the known ones
    /// are still `gone`.
    fn programs(&self, gone: Option<&Programs>) -> Programs {
        let mut found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        if found.as_ref() == gone {
            *found = None;
        }
        found.get_or_insert_with(|| (self.find)()).clone()
    }

    /// Asks with the programs known, and once more with those found then
    /// when the program is not there.
    fn ask(&self, once: &dyn Fn(&Programs) -> Result<Output, Stop>) -> Result<Output, Stop> {
        let known = self.programs(None);
        match once(&known) {
            Err(Stop::NotFound) => {
                let now = self.programs(Some(&known));
                if now == known {
                    return Err(Stop::NotFound);
                }
                once(&now)
            }
            answer => answer,
        }
    }
}

struct System {
    state: Option<PathBuf>,
    programs: Finding,
}

impl System {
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
        self.programs.forget();
    }

    fn product(
        &self,
        question: &[OsString],
        time: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Output, Stop> {
        self.programs.ask(&|p| {
            let (program, args) = p.product.control(question).ok_or(Stop::NotFound)?;
            let mut c = self.command(program)?;
            c.args(args);
            proc::run(c, time, crate::others::MAX_ANSWER, cancelled)
        })
    }

    fn gh(&self, question: &[OsString], cancelled: &dyn Fn() -> bool) -> Result<Output, Stop> {
        if self.state.is_none() {
            // It would run git in whatever folder this program is in.
            return Err(Stop::Start("there is no state folder to run it in".into()));
        }
        self.programs.ask(&|p| {
            let mut c = self.command(p.gh.clone().ok_or(Stop::NotFound)?)?;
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
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn programs(session: Option<&str>, launcher: Option<&str>) -> Programs {
        Programs {
            product: Product {
                session: session.map(PathBuf::from),
                launcher: launcher.map(PathBuf::from),
            },
            gh: None,
        }
    }

    /// What was started, and how often the programs were looked for.
    struct World {
        finding: Finding,
        looks: Arc<AtomicUsize>,
        started: Mutex<Vec<String>>,
    }

    impl World {
        /// Each look finds the next of `finds`, then the last one again.
        fn new(finds: Vec<Programs>) -> Self {
            let looks = Arc::new(AtomicUsize::new(0));
            let n = looks.clone();
            Self {
                finding: Finding::new(move || {
                    let i = n.fetch_add(1, Ordering::Relaxed);
                    finds[i.min(finds.len() - 1)].clone()
                }),
                looks,
                started: Mutex::default(),
            }
        }

        /// Asks a question; only the programs in `there` can be started.
        fn ask(&self, there: &[&str]) -> Result<Output, Stop> {
            let question = crate::others::agents_question();
            self.finding.ask(&|p| {
                let (program, args) = p.product.control(&question).ok_or(Stop::NotFound)?;
                let line: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
                let name = program.to_string_lossy();
                let mut started = self.started.lock().unwrap();
                started.push(format!("{name} {}", line.join(" ")));
                if there.contains(&name.as_ref()) {
                    Ok(Output::default())
                } else {
                    Err(Stop::NotFound)
                }
            })
        }

        fn seen(&self) -> (Vec<String>, usize) {
            let started = std::mem::take(&mut *self.started.lock().unwrap());
            (started, self.looks.load(Ordering::Relaxed))
        }
    }

    // Broken, a screen left open across an update would ask a program that
    // is gone until the person reads everything again, or look for the
    // programs with every question.
    #[test]
    fn a_program_that_is_gone_is_looked_for_once_and_kept() {
        let w = World::new(vec![
            programs(Some("old"), None),
            programs(Some("new"), None),
        ]);
        assert!(w.ask(&["old"]).is_ok());
        assert_eq!(w.seen(), (vec!["old ctl agents list --json".into()], 1));
        assert!(w.ask(&["new"]).is_ok());
        let (started, looks) = w.seen();
        assert_eq!(
            (started, looks),
            (
                vec![
                    "old ctl agents list --json".into(),
                    "new ctl agents list --json".into()
                ],
                2
            )
        );
        assert!(w.ask(&["new"]).is_ok());
        assert_eq!(w.seen(), (vec!["new ctl agents list --json".into()], 2));
    }

    // Broken, the new build's session program, which cannot be seen from
    // the old build's folder on Windows, would never be asked.
    #[test]
    fn the_launcher_is_the_way_out() {
        let w = World::new(vec![
            programs(Some("old"), Some("launcher")),
            programs(None, Some("launcher")),
        ]);
        assert!(w.ask(&["launcher"]).is_ok());
        assert_eq!(
            w.seen().0,
            ["old ctl agents list --json", "launcher agents list --json"]
        );
        assert!(w.ask(&["launcher"]).is_ok());
        assert_eq!(w.seen(), (vec!["launcher agents list --json".into()], 2));
    }

    // Broken, a missing program would be tried without end, or another
    // failure would be taken for a missing program.
    #[test]
    fn nothing_found_is_said_after_one_more_look() {
        let w = World::new(vec![programs(Some("old"), None), programs(None, None)]);
        assert_eq!(w.ask(&[]), Err(Stop::NotFound));
        assert_eq!(w.seen(), (vec!["old ctl agents list --json".into()], 2));
        // The next question looks once more: it may be back.
        assert_eq!(w.ask(&[]), Err(Stop::NotFound));
        assert_eq!(w.seen(), (vec![], 3));
        let w = World::new(vec![programs(Some("a"), None)]);
        let late = w.finding.ask(&|_| Err(Stop::TimedOut));
        assert_eq!((late, w.seen().1), (Err(Stop::TimedOut), 1));
        assert_eq!(w.ask(&[]), Err(Stop::NotFound));
        assert_eq!(w.seen(), (vec!["a ctl agents list --json".into()], 2));
    }
}
