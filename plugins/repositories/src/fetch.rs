//! Which repository is fetched next. Only with the setting on; one at a
//! time; a repository (with all its worktrees) at most once per
//! `fetch_minutes`, a fetch the person made themselves counted; the rows
//! on the screen first. One that needs a key or a password is left alone
//! until the person reads everything again.

use std::collections::HashMap;
use std::path::PathBuf;

use crabitty_gitread::run::RunError;

use crate::model::FetchState;
use crate::scan::{Found, repo};

/// What is known of the fetches of one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Tried {
    /// When the last try ended, milliseconds since 1970.
    at_ms: u64,
    running: bool,
    needs_person: bool,
    failed: Option<String>,
}

/// A row that could be fetched for.
#[derive(Clone, Copy, Debug)]
pub struct Candidate<'a> {
    /// Where it is.
    pub found: &'a Found,
    /// Whether the row is on the screen.
    pub visible: bool,
    /// The time of the last fetch by anyone, milliseconds since 1970.
    pub last_fetch_ms: Option<u64>,
}

/// The fetches so far, by [`Found::shared`].
#[derive(Clone, Debug, Default)]
pub struct Fetches {
    tried: HashMap<PathBuf, Tried>,
}

impl Fetches {
    /// Lets everything be tried again that needed the person or failed.
    pub fn again(&mut self) {
        self.tried.retain(|_, t| t.running);
    }

    /// The candidate to fetch now, marked as running; none while another
    /// one runs. `now` is in milliseconds since 1970.
    pub fn take<'a>(
        &mut self,
        candidates: impl Iterator<Item = Candidate<'a>>,
        now: u64,
        minutes: u32,
    ) -> Option<&'a Found> {
        if self.tried.values().any(|t| t.running) {
            return None;
        }
        let every = u64::from(minutes) * 60_000;
        let best = candidates
            .filter_map(|c| {
                let t = self.tried.get(&c.found.shared);
                if t.is_some_and(|t| t.needs_person) {
                    return None;
                }
                let last = t.map_or(0, |t| t.at_ms).max(c.last_fetch_ms.unwrap_or(0));
                // A time in the future (a clock set back) counts as now.
                let due = last == 0 || now.saturating_sub(last.min(now)) >= every;
                due.then_some((c, last))
            })
            .min_by_key(|(c, last)| (!c.visible, *last, c.found.repo.linked))?
            .0;
        let t = self.tried.entry(best.found.shared.clone()).or_default();
        t.running = true;
        Some(best.found)
    }

    /// A fetch ended. One that was ended by the screen counts as never
    /// tried.
    pub fn done(&mut self, found: &Found, now: u64, result: &Result<(), RunError>) {
        if matches!(result, Err(RunError::Cancelled)) {
            self.tried.remove(&found.shared);
            return;
        }
        let t = self.tried.entry(found.shared.clone()).or_default();
        *t = Tried {
            at_ms: now,
            running: false,
            needs_person: matches!(result, Err(RunError::NeedsPerson)),
            failed: match result {
                Ok(()) | Err(RunError::NeedsPerson) => None,
                Err(RunError::NotPlain(_)) => {
                    Some("Its own settings do not allow a fetch in the background.".to_owned())
                }
                Err(e) => Some(repo::sentence(e)),
            },
        };
    }

    /// What a row shows, when fetching is on and it has something to
    /// fetch.
    #[must_use]
    pub fn state(&self, found: &Found) -> FetchState {
        match self.tried.get(&found.shared) {
            Some(t) if t.running => FetchState::Running,
            Some(t) if t.needs_person => FetchState::NeedsPerson,
            Some(Tried {
                failed: Some(why), ..
            }) => FetchState::Failed(why.clone()),
            _ => FetchState::Due,
        }
    }
}

#[cfg(test)]
mod tests {
    use crabitty_gitread::find::Repo;

    use super::*;

    fn found(name: &str, main: &str) -> Found {
        let root = PathBuf::from(name);
        let common = PathBuf::from(main).join(".git");
        Found {
            id: root.clone(),
            shared: common.clone(),
            location: Some(0),
            main: None,
            main_id: None,
            repo: Repo {
                root,
                git_dir: common.clone(),
                common_dir: common,
                linked: name != main,
            },
        }
    }

    const MINUTE: u64 = 60_000;
    const NOW: u64 = 1_000 * MINUTE;

    fn take(f: &mut Fetches, all: &[(Found, bool, Option<u64>)], now: u64) -> String {
        f.take(
            all.iter().map(|(found, visible, last)| Candidate {
                found,
                visible: *visible,
                last_fetch_ms: *last,
            }),
            now,
            15,
        )
        .map(|f| f.repo.root.display().to_string())
        .unwrap_or_default()
    }

    // Broken, several fetches would run at once, one repository would be
    // fetched again and again, or once for each of its worktrees.
    #[test]
    fn one_at_a_time_and_each_once() {
        let all = [
            (found("a", "a"), false, None),
            (found("b", "b"), true, None),
            (found("tree", "b"), true, None),
            (found("c", "c"), true, Some(NOW - 5 * MINUTE)),
        ];
        let mut f = Fetches::default();
        assert_eq!(f.state(&all[0].0), FetchState::Due);
        assert_eq!(take(&mut f, &all, NOW), "b");
        assert_eq!(f.state(&all[2].0), FetchState::Running);
        assert_eq!(take(&mut f, &all, NOW), "", "one is running");
        f.done(&all[1].0, NOW, &Ok(()));
        assert_eq!(take(&mut f, &all, NOW), "a");
        f.done(&all[0].0, NOW, &Ok(()));
        // The person fetched `c` themselves five minutes ago.
        assert_eq!(take(&mut f, &all, NOW + 9 * MINUTE), "");
        assert_eq!(take(&mut f, &all, NOW + 10 * MINUTE), "c");
        f.done(&all[3].0, NOW + 10 * MINUTE, &Ok(()));
        assert_eq!(take(&mut f, &all, NOW + 14 * MINUTE), "");
        assert_eq!(take(&mut f, &all, NOW + 15 * MINUTE), "b");
    }

    // Broken, a repository that wants a password would be tried for ever,
    // or never again after the person asked.
    #[test]
    fn one_that_needs_the_person_waits_for_them() {
        let all = [(found("a", "a"), true, None)];
        let mut f = Fetches::default();
        assert_eq!(take(&mut f, &all, NOW), "a");
        f.done(&all[0].0, NOW, &Err(RunError::NeedsPerson));
        assert_eq!(f.state(&all[0].0), FetchState::NeedsPerson);
        assert_eq!(take(&mut f, &all, NOW * 2), "");
        f.again();
        assert_eq!(take(&mut f, &all, NOW), "a");
        f.done(&all[0].0, NOW, &Err(RunError::TimedOut));
        assert!(matches!(f.state(&all[0].0), FetchState::Failed(_)));
        assert_eq!(take(&mut f, &all, NOW + 14 * MINUTE), "");
        assert_eq!(take(&mut f, &all, NOW + 15 * MINUTE), "a", "tried again");
        f.done(&all[0].0, NOW, &Err(RunError::Cancelled));
        assert_eq!(f.state(&all[0].0), FetchState::Due);
        assert_eq!(take(&mut f, &all, NOW + 1), "a", "it was not its turn");
    }
}
