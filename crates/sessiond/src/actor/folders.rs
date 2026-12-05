//! The folder saved for each pane, and when a session's folders are read
//! again.
//!
//! The folder saved for a pane is the one its program is in now, as the
//! operating system tells it ([`crate::panes::PaneHandle::process_cwd`]).
//! When that cannot be used, it is the folder the actor keeps for the
//! pane: the one the program last reported (OSC 7) or the one the pane
//! started in. See [`saved_folder`] for what "cannot be used" covers.
//!
//! Three things lead to a save of a session's layout file with its
//! folders:
//!
//! - A new revision of the layout (`Actor::publish`), as before.
//! - A program reporting another folder: the session is marked, and saved
//!   one [`DEBOUNCE`] later if a folder then differs from the saved one. A
//!   program that reports folders in a loop costs one comparison per
//!   debounce, not one per report.
//! - Input to a pane. A `cd` in a shell that reports nothing raises no
//!   event, so the first input since the last check arms one check
//!   [`ActorConfig::folder_check`](super::ActorConfig::folder_check) later
//!   ([`FolderCheck`]). The check reads every session's folders and saves
//!   only the sessions where one differs from what was saved.
//!
//! Nothing here runs without one of these: a daemon nobody types into
//! has no folder deadline. The input path pays one load of a flag per
//! write ([`ActorHandle::input_seen`](super::ActorHandle::input_seen));
//! the path that carries pane output is not involved.
//!
//! Persistence writes every layout it is handed (the file carries the
//! time of the save), so "nothing changed" is decided here, against the
//! folders last handed over ([`Folders`]).

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crabitty_session_proto::ids::{PaneId, SessionId};

use super::Actor;
use crate::msg::TimerId;
use crate::persist::{DEBOUNCE, Debouncer};

/// How long after input to a pane the panes' folders are read again.
pub const FOLDER_CHECK: Duration = Duration::from_secs(60);

/// The message that tells the actor a pane got input while no check was
/// armed (`ActorHandle::input_seen`).
pub(super) const INPUT_SEEN: TimerId = TimerId(1);

/// What Linux appends to the link of a working directory that was
/// removed.
const REMOVED: &str = " (deleted)";

/// The folder to save for a pane: `real` (what the operating system tells
/// about its program) when it can be used, else `stored` (what the program
/// last reported, or where the pane started).
///
/// `real` is not used when it is
///
/// - absent: the platform does not tell, the program ended, or the link
///   cannot be read (a program that changed user);
/// - not valid UTF-8, not absolute, longer than the bound of a saved
///   folder, or holding a character a layout file refuses (the file would
///   drop it and save no folder at all);
/// - on Linux, a name ending in the mark of a removed folder. A folder
///   whose own name ends that way cannot be told apart and is treated the
///   same.
///
/// `stored` is passed on as it is: `SavedLaunch::from_facts` checks it as
/// before, and a restore checks the folder again whatever was saved.
pub(super) fn saved_folder(real: Option<PathBuf>, stored: Option<&PathBuf>) -> Option<PathBuf> {
    real.filter(|p| usable(p)).or_else(|| stored.cloned())
}

fn usable(p: &Path) -> bool {
    p.to_str().is_some_and(|s| {
        crate::persist::clean_cwd(s) && !(cfg!(target_os = "linux") && s.ends_with(REMOVED))
    })
}

/// The check that input arms: one read of every session's folders, a
/// fixed time after the first input since the last check. Pure, for tests
/// with a made-up clock.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FolderCheck {
    due: Option<Instant>,
    /// The count of input when the check was armed.
    stamp: u64,
}

impl FolderCheck {
    /// Input arrived at `now`, the count of input being `stamp`: a check
    /// is due `after` later, unless one already waits.
    pub(super) fn arm(&mut self, now: Instant, stamp: u64, after: Duration) {
        if self.due.is_none() {
            self.due = Some(now + after);
            self.stamp = stamp;
        }
    }

    /// When the check is due; `None` while no input armed it.
    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Whether the check is due at `now`, taking it. `stamp` is the count
    /// of input now: when more arrived while the check waited, what it
    /// did may not be finished (a `cd` typed just before the check), so
    /// one more check follows `after` later; with no further input that
    /// one is the last.
    pub(super) fn take(&mut self, now: Instant, stamp: u64, after: Duration) -> bool {
        if self.due.is_none_or(|t| now < t) {
            return false;
        }
        self.due = (stamp != self.stamp).then(|| now + after);
        self.stamp = stamp;
        true
    }
}

/// The actor's folder state.
#[derive(Debug)]
pub(super) struct Folders {
    /// Sessions where a program reported another folder.
    reported: Debouncer<SessionId>,
    check: FolderCheck,
    /// How often the daemon itself typed into a pane (`Actor::pane_typed`).
    typed_here: Cell<u64>,
    /// The folders last handed to persistence, by session.
    saved: HashMap<SessionId, Vec<(PaneId, Option<PathBuf>)>>,
}

impl Default for Folders {
    fn default() -> Self {
        Self {
            reported: Debouncer::new(DEBOUNCE),
            check: FolderCheck::default(),
            typed_here: Cell::new(0),
            saved: HashMap::new(),
        }
    }
}

impl Folders {
    /// The nearest time a save may be owed.
    pub(super) fn deadline(&self) -> Option<Instant> {
        match (self.reported.next_due(), self.check.due()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// `folders` were handed to persistence for `sid`: nothing more is
    /// owed for what its programs reported until now.
    pub(super) fn saved(&mut self, sid: SessionId, folders: Vec<(PaneId, Option<PathBuf>)>) {
        self.reported.cancel(sid);
        self.saved.insert(sid, folders);
    }

    /// `pane` moved from the session `old` to `new`: its saved folder goes
    /// with it, so that the new session's next save compares it with what
    /// it was.
    pub(super) fn pane_moved(&mut self, old: SessionId, new: SessionId, pane: PaneId) {
        let Some(list) = self.saved.get_mut(&old) else {
            return;
        };
        let Some(i) = list.iter().position(|(p, _)| *p == pane) else {
            return;
        };
        let entry = list.remove(i);
        self.saved.entry(new).or_default().push(entry);
    }

    /// The session ended.
    pub(super) fn forget(&mut self, sid: SessionId) {
        self.reported.cancel(sid);
        self.saved.remove(&sid);
    }
}

impl Actor {
    /// The folder to save for a pane ([`saved_folder`]); also the one the
    /// tree with process facts tells and the one a new pane inherits.
    pub(super) fn pane_folder(&self, pane: PaneId) -> Option<PathBuf> {
        let st = self.panes.get(&pane);
        // A program that ended has no folder, and its process id may be
        // another program's by now.
        let real = if st.is_some_and(|s| s.exited.is_none()) {
            self.h.panes().get(pane).and_then(|h| h.process_cwd())
        } else {
            None
        };
        saved_folder(real, st.and_then(|s| s.cwd.as_ref()))
    }

    /// The folder to save for each pane of a session, read now; `None`
    /// for a session that is not saved (no persistence; an adopted tmux
    /// session lives in tmux and is never resurrected here).
    pub(super) fn session_folders(&self, sid: SessionId) -> Option<Vec<(PaneId, Option<PathBuf>)>> {
        if self.ports.persist.is_none()
            || self.tmux.contains_key(&sid)
            || !self.sessions.contains_key(&sid)
        {
            return None;
        }
        Some(
            self.session_panes(sid)
                .into_iter()
                .map(|p| (p, self.pane_folder(p)))
                .collect(),
        )
    }

    /// Saves a session again when a pane's folder is not the saved one.
    fn save_if_moved(&mut self, sid: SessionId) {
        let Some(folders) = self.session_folders(sid) else {
            return;
        };
        if self.folders.saved.get(&sid) != Some(&folders) {
            self.persist_with(sid, folders);
        }
    }

    /// Saves every session where a pane's folder is not the saved one
    /// (the check that input armed; a clean stop).
    pub(super) fn save_moved_folders(&mut self) {
        let sids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for sid in sids {
            self.save_if_moved(sid);
        }
    }

    /// A program of `sid` reported another folder.
    pub(super) fn folder_reported(&mut self, sid: SessionId, now: Instant) {
        if self.ports.persist.is_some() {
            self.folders.reported.note(sid, now);
        }
    }

    /// The first input since the last check (`ActorHandle::input_seen`).
    pub(super) fn input_seen(&mut self, now: Instant) {
        // Without persistence nothing is saved: the flag stays set, so
        // this message does not come again.
        if self.ports.persist.is_none() {
            return;
        }
        let count = self.input_count();
        self.folders.check.arm(now, count, self.cfg.folder_check);
    }

    /// Text was typed into a pane from inside the daemon (a job's text, a
    /// plugin's): it counts as input.
    pub(crate) fn pane_typed(&self) {
        let n = &self.folders.typed_here;
        n.set(n.get().wrapping_add(1));
        self.h.input_seen();
    }

    /// A count that moves with every input to a pane: the clients' (the
    /// stamps of their input) and the daemon's own.
    fn input_count(&self) -> u64 {
        self.h
            .0
            .stamps
            .load(Ordering::Relaxed)
            .wrapping_add(self.folders.typed_here.get())
    }

    /// The folder work of [`Actor::timers`].
    pub(super) fn folder_timers(&mut self, now: Instant) {
        for sid in self.folders.reported.take_due(now) {
            self.save_if_moved(sid);
        }
        if self.folders.check.due().is_some_and(|t| t <= now) {
            // Cleared before the folders are read: input from here on
            // arms the next check.
            self.h.0.typed.store(false, Ordering::Release);
            let count = self.input_count();
            if self.folders.check.take(now, count, self.cfg.folder_check) {
                self.save_moved_folders();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crabitty_session_proto::intent::Launch;
    use crabitty_session_proto::layout::LayoutDoc;
    use crabitty_session_proto::msg::ControlMsg;

    use super::*;
    use crate::actor::Ports;
    use crate::msg::{AccessRecord, LaunchFacts, Persist};
    use crate::testing::{
        TestConn, TestDaemon, TestOptions, abs, abs_path, attach_params, eventually, folder_report,
    };

    /// The interval of the check in these tests.
    const CHECK: Duration = Duration::from_millis(200);

    /// Long enough for several checks and for the debounce of a report.
    const QUIET: Duration = Duration::from_millis(1500);

    /// Persistence that records the folders of every layout it is handed.
    #[derive(Default)]
    struct Saves(Mutex<Vec<Vec<Option<PathBuf>>>>);

    impl Persist for Saves {
        fn layout_changed(&self, _s: SessionId, _doc: &LayoutDoc, launch: &[LaunchFacts]) {
            self.0
                .lock()
                .unwrap()
                .push(launch.iter().map(|l| l.cwd.clone()).collect());
        }
        fn access(&self, _r: AccessRecord) {}
    }

    impl Saves {
        fn count(&self) -> usize {
            self.0.lock().unwrap().len()
        }

        /// The folder of the only pane in the last save.
        fn last(&self) -> Option<PathBuf> {
            let all = self.0.lock().unwrap();
            let last = all.last().expect("a save");
            assert_eq!(last.len(), 1);
            last[0].clone()
        }
    }

    fn daemon(scripted: bool) -> (TestDaemon, Arc<Saves>) {
        let saves = Arc::new(Saves::default());
        let td = TestDaemon::start_with(TestOptions {
            scripted,
            listen: false,
            folder_check: Some(CHECK),
            ports: Ports {
                persist: Some(saves.clone()),
                ..Ports::default()
            },
            ..TestOptions::default()
        })
        .unwrap();
        (td, saves)
    }

    /// A new session with one pane, attached; the pane's id.
    fn session(c: &TestConn) -> PaneId {
        c.send(ControlMsg::NewSession {
            name: Some("folders".into()),
            launch: Launch::default(),
            size: None,
            attach: Some(attach_params(80, 24)),
        });
        match c.expect("Attached", |m| {
            matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
        }) {
            ControlMsg::Attached { layout, .. } => layout.panes[0].pane,
            other => panic!("{other:?}"),
        }
    }

    fn path(s: &str) -> Option<PathBuf> {
        Some(PathBuf::from(s))
    }

    // ------------------------------------------------- the folder chosen

    #[test]
    fn the_real_folder_comes_first() {
        let stored = abs_path("/reported");
        let real = || Some(abs_path("/real"));
        assert_eq!(saved_folder(real(), Some(&stored)), real());
        assert_eq!(saved_folder(real(), None), real());
    }

    #[test]
    fn the_stored_folder_is_used_when_the_real_one_cannot_be() {
        let stored = PathBuf::from("/reported");
        // Not readable, or a platform that does not tell.
        assert_eq!(saved_folder(None, Some(&stored)), path("/reported"));
        assert_eq!(saved_folder(None, None), None);
        // Not absolute.
        assert_eq!(saved_folder(path("real"), Some(&stored)), path("/reported"));
        assert_eq!(saved_folder(path(""), Some(&stored)), path("/reported"));
        // A character a layout file refuses.
        assert_eq!(
            saved_folder(path("/re\u{1b}al"), Some(&stored)),
            path("/reported")
        );
        // Longer than a saved folder may be.
        let long = format!("/{}", "a".repeat(crabitty_session_proto::text::PATH_MAX));
        assert_eq!(saved_folder(path(&long), Some(&stored)), path("/reported"));
        assert_eq!(saved_folder(path(&long), None), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_removed_folder_is_not_saved_under_its_marked_name() {
        let stored = PathBuf::from("/reported");
        assert_eq!(
            saved_folder(path("/work/build (deleted)"), Some(&stored)),
            path("/reported")
        );
        assert_eq!(saved_folder(path("/work/build (deleted)"), None), None);
        // The mark is a suffix only.
        assert_eq!(
            saved_folder(path("/work/ (deleted)/src"), Some(&stored)),
            path("/work/ (deleted)/src")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_is_not_utf8_is_not_saved() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let real = PathBuf::from(OsStr::from_bytes(b"/work/\xff\xfe"));
        let stored = PathBuf::from("/reported");
        assert_eq!(
            saved_folder(Some(real.clone()), Some(&stored)),
            path("/reported")
        );
        assert_eq!(saved_folder(Some(real), None), None);
    }

    // ----------------------------------------------------- the check

    #[test]
    fn input_arms_one_check_a_minute_later() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let mut c = FolderCheck::default();
        // Nothing typed: no deadline, so nothing wakes the daemon.
        assert_eq!(c.due(), None);
        assert!(!c.take(s(1000), 0, FOLDER_CHECK));
        assert_eq!(c.due(), None);

        c.arm(s(0), 1, FOLDER_CHECK);
        assert_eq!(c.due(), Some(s(60)));
        // Arming again does not move it.
        c.arm(s(30), 1, FOLDER_CHECK);
        assert_eq!(c.due(), Some(s(60)));
        assert!(!c.take(s(59), 1, FOLDER_CHECK));
        assert!(c.take(s(60), 1, FOLDER_CHECK));
        // No input since it was armed: that was the last one.
        assert_eq!(c.due(), None);
        assert!(!c.take(s(1000), 1, FOLDER_CHECK));
    }

    #[test]
    fn input_while_a_check_waits_owes_one_more() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let mut c = FolderCheck::default();
        c.arm(s(0), 1, FOLDER_CHECK);
        // More was typed before the check ran.
        assert!(c.take(s(60), 5, FOLDER_CHECK));
        assert_eq!(c.due(), Some(s(120)));
        // Nothing since: the second check is the last.
        assert!(c.take(s(120), 5, FOLDER_CHECK));
        assert_eq!(c.due(), None);
    }

    #[test]
    fn a_report_or_a_check_is_the_only_deadline() {
        let t0 = Instant::now();
        let sid = SessionId(7);
        let mut f = Folders::default();
        assert_eq!(f.deadline(), None);
        f.reported.note(sid, t0);
        assert_eq!(f.deadline(), Some(t0 + DEBOUNCE));
        f.check.arm(t0, 1, Duration::from_millis(10));
        assert_eq!(f.deadline(), Some(t0 + Duration::from_millis(10)));
        // A save in between pays the report.
        f.saved(sid, Vec::new());
        assert_eq!(f.deadline(), Some(t0 + Duration::from_millis(10)));
        assert!(f.check.take(t0 + FOLDER_CHECK, 1, FOLDER_CHECK));
        assert_eq!(f.deadline(), None);
        f.reported.note(sid, t0);
        f.forget(sid);
        assert_eq!(f.deadline(), None);
        assert!(f.saved.is_empty());
    }

    // ------------------------------------------------------ the daemon

    /// A shell that reports nothing changes its folder: nothing tells the
    /// daemon, and the check that the input armed saves it.
    #[test]
    fn a_folder_change_nobody_reports_is_saved_by_the_check() {
        let (td, saves) = daemon(true);
        let c = td.connect();
        let p = session(&c);
        assert_eq!(saves.last(), None);
        td.scripts().set_process_cwd(p, Some(abs_path("/srv/one")));
        // Without input the folder is not read again.
        let before = saves.count();
        std::thread::sleep(QUIET);
        assert_eq!(saves.count(), before);
        let typed = Instant::now();
        c.input(p, b"cd /srv/one\n").unwrap();
        eventually("the folder is saved", || {
            saves.last() == path(&abs("/srv/one"))
        });
        // Within the interval (and some room for a loaded machine).
        assert!(typed.elapsed() < CHECK + Duration::from_secs(5));
        assert_eq!(saves.count(), before + 1);
    }

    /// Typing that changes no folder writes nothing, however long it
    /// goes on.
    #[test]
    fn an_unchanged_folder_is_not_saved_again() {
        let (td, saves) = daemon(true);
        let c = td.connect();
        let p = session(&c);
        td.scripts().set_process_cwd(p, Some(abs_path("/srv/one")));
        c.input(p, b"cd /srv/one\n").unwrap();
        eventually("the folder is saved", || {
            saves.last() == path(&abs("/srv/one"))
        });
        let before = saves.count();
        let until = Instant::now() + QUIET;
        while Instant::now() < until {
            c.input(p, b"ls\n").unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(CHECK * 3);
        assert_eq!(saves.count(), before);
    }

    /// A program reports its folder (OSC 7) and nothing else happens:
    /// the report alone is saved, once.
    #[test]
    fn a_reported_folder_is_saved() {
        let (td, saves) = daemon(true);
        let c = td.connect();
        let p = session(&c);
        let before = saves.count();
        td.scripts().output(p, folder_report("/srv/two").as_bytes());
        eventually("the report is saved", || {
            saves.last() == path(&abs("/srv/two"))
        });
        assert_eq!(saves.count(), before + 1);
        // The same report again owes nothing.
        td.scripts().output(p, folder_report("/srv/two").as_bytes());
        std::thread::sleep(QUIET);
        assert_eq!(saves.count(), before + 1);
    }

    /// The folder the program reported is the one saved while the real
    /// one cannot be read, and the real one wins once it can.
    #[test]
    fn the_report_is_used_while_the_real_folder_cannot_be_read() {
        let (td, saves) = daemon(true);
        let c = td.connect();
        let p = session(&c);
        td.scripts().output(p, folder_report("/srv/two").as_bytes());
        eventually("the report is saved", || {
            saves.last() == path(&abs("/srv/two"))
        });
        // Readable now, and elsewhere: the report is not believed over it.
        td.scripts().set_process_cwd(p, Some(abs_path("/srv/one")));
        c.input(p, b"\n").unwrap();
        eventually("the real folder is saved", || {
            saves.last() == path(&abs("/srv/one"))
        });
        // Removed under the program: back to what it reported.
        td.scripts()
            .set_process_cwd(p, Some(abs_path("/srv/one (deleted)")));
        std::thread::sleep(CHECK * 2);
        c.input(p, b"\n").unwrap();
        if cfg!(target_os = "linux") {
            eventually("the report is saved again", || {
                saves.last() == path(&abs("/srv/two"))
            });
        }
        // Not readable at all (a program that changed user).
        td.scripts().set_process_cwd(p, None);
        td.scripts()
            .output(p, folder_report("/srv/three").as_bytes());
        eventually("the new report is saved", || {
            saves.last() == path(&abs("/srv/three"))
        });
    }

    /// Types `line` until `done`: a real shell may still be starting when
    /// the first check comes, and only input arms another.
    #[cfg(target_os = "linux")]
    fn type_until(c: &TestConn, p: PaneId, line: &str, what: &str, done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < until, "not in time: {what}");
            c.input(p, line.as_bytes()).unwrap();
            std::thread::sleep(CHECK * 2);
        }
    }

    /// The same with a real shell, which reports nothing here (the test
    /// daemon starts it without shell integration): `cd`, then the folder
    /// is removed under it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_shell_that_changes_folder_is_saved() {
        let (td, saves) = daemon(false);
        let c = td.connect();
        let p = session(&c);
        // The folder as the system names it (a temporary folder may be
        // reached through a link).
        let root = std::fs::canonicalize(&td.root).unwrap();
        let dir = root.join("moved here");
        std::fs::create_dir(&dir).unwrap();
        let cd = format!("cd '{}'\n", dir.display());
        type_until(&c, p, &cd, "the folder is saved", || {
            saves.last() == Some(dir.clone())
        });
        std::fs::remove_dir(&dir).unwrap();
        // The pane was started without a folder and its program reported
        // none, so nothing is left to save; the removed folder's marked
        // name never is.
        type_until(&c, p, "\n", "the removal is seen", || {
            saves.last().is_none()
        });
        let all = saves.0.lock().unwrap();
        assert!(all.iter().flatten().flatten().all(|f| {
            f.to_str()
                .is_some_and(|s| s.starts_with('/') && !s.ends_with(REMOVED))
        }));
    }

    /// A clean stop saves a folder that changed since the last save,
    /// without waiting for the check.
    #[test]
    fn a_stop_saves_a_changed_folder() {
        let saves = Arc::new(Saves::default());
        let td = TestDaemon::start_with(TestOptions {
            scripted: true,
            listen: false,
            ports: Ports {
                persist: Some(saves.clone()),
                ..Ports::default()
            },
            ..TestOptions::default()
        })
        .unwrap();
        let c = td.connect();
        let p = session(&c);
        td.scripts().set_process_cwd(p, Some(abs_path("/srv/one")));
        let before = saves.count();
        td.stop();
        assert_eq!(saves.count(), before + 1);
        assert_eq!(saves.last(), path(&abs("/srv/one")));
    }
}
