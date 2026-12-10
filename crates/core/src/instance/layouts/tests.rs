//! Tests of the admission of a layout file and of the writing of the open
//! windows. Every file they touch is in a folder of their own under the
//! system's temporary folder: nothing here reads the user's folders.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use crabitty_config::layout::{LayoutKind, LayoutSource, parse_layout};
use crabitty_config::layout_trust::{TrustKey, TrustStore, sha256};

use super::*;

/// A made-up absolute folder of the open windows, never opened:
/// `/srv/api`, and `C:\srv\api` on Windows, where a folder without a drive
/// is not absolute.
const API: &str = if cfg!(windows) {
    r"C:\srv\api"
} else {
    "/srv/api"
};

/// `text` as a TOML basic string writes it (each backslash doubled).
fn in_toml(text: &str) -> String {
    text.replace('\\', "\\\\")
}

// The folders these tests write into a layout file are TOML literal
// strings (`'…'`), which keep the backslashes of a Windows folder as they
// are.

/// The folders of one test.
struct Scratch {
    root: PathBuf,
    folders: Folders,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "instance-layouts-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let root_made = {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::canonicalize(&root).unwrap()
        };
        let folders = Folders {
            config: root_made.join("config"),
            state: root_made.join("state"),
            home: root_made.join("home"),
        };
        for d in [&folders.config, &folders.state, &folders.home] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::create_dir_all(folders.config.join("layouts")).unwrap();
        std::fs::create_dir_all(root_made.join("project")).unwrap();
        Self {
            root: root_made,
            folders,
        }
    }

    /// Writes a project file and returns its path.
    fn project(&self, text: &str) -> PathBuf {
        let path = self.root.join("project").join("dev.toml");
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Writes one of the user's own layouts and returns its path.
    fn own(&self, name: &str, text: &str) -> PathBuf {
        let path = self
            .folders
            .config
            .join("layouts")
            .join(format!("{name}.toml"));
        std::fs::write(&path, text).unwrap();
        path
    }

    fn trust(&self, path: &Path) {
        let bytes = std::fs::read(path).unwrap();
        let key = TrustKey::new(&std::fs::canonicalize(path).unwrap(), &bytes);
        TrustStore::new(&self.folders.state).trust(&key, 1).unwrap();
    }

    fn request(path: &Path, user: bool) -> ApplyLayout {
        ApplyLayout {
            path: path.to_path_buf(),
            file_hash: sha256(&std::fs::read(path).unwrap()),
            user,
        }
    }

    fn admit(&self, request: &ApplyLayout) -> Result<Admitted, LayoutReport> {
        admit(
            request,
            &Checks {
                folders: &self.folders,
                profile_exists: &|name| name == "work",
                folder_usable: &|folder| folder.is_dir(),
            },
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const TWO_PROGRAMS: &str = "version = 1\n\
    [[window]]\nsize = [100, 30]\nworkspace = \"2\"\n\
    [[window.tab]]\nname = \"build\"\n\
    [[window.tab.pane]]\nrun = [\"tool\", \"watch\", \"a b\"]\n\
    [[window.tab.pane]]\nsplit = \"down\"\nratio = 0.25\nfocus = true\n\
    [[window]]\nstate = \"maximized\"\n\
    [[window.tab]]\n[[window.tab.pane]]\nrun = [\"./serve\", \"--port\", \"8080\"]\n";

fn no_session(_: &str) -> bool {
    false
}

#[test]
fn a_file_that_is_not_trusted_starts_nothing() {
    let s = Scratch::new("untrusted");
    let path = s.project(TWO_PROGRAMS);
    let report = s.admit(&Scratch::request(&path, false)).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
    assert!(
        report.message.contains("is not trusted"),
        "{}",
        report.message
    );
    assert!(
        report.message.contains("layout trust"),
        "{}",
        report.message
    );
    assert!(report.windows.is_empty());
    assert_eq!(report.programs, 0);
}

#[test]
fn a_trusted_file_is_admitted_with_its_programs_as_argument_lists() {
    let s = Scratch::new("trusted");
    let path = s.project(TWO_PROGRAMS);
    s.trust(&path);
    let admitted = s.admit(&Scratch::request(&path, false)).unwrap();
    assert!(!admitted.names_sessions());
    let planned = admitted.planned(&no_session).unwrap();
    let windows = planned.windows();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].opening(), Opening::Plain);
    let first = windows[0].first_pane().unwrap();
    // One argument stays one argument: the space is inside it.
    let argv: Vec<&str> = first
        .program()
        .unwrap()
        .argv()
        .iter()
        .map(|a| a.to_str().unwrap())
        .collect();
    assert_eq!(argv, ["tool", "watch", "a b"]);
    assert!(windows[0].tabs()[0].panes()[1].program().is_none());
    assert_eq!(windows[0].workspace(), Some("2"));
    assert_eq!(windows[0].shape().cells, Some((100, 30)));
    assert_eq!(windows[1].shape().state, WindowState::Maximized);
}

/// An admitted file is known by its canonical path, however it was named:
/// that is the path a project's file is offered under.
#[cfg(unix)]
#[test]
fn an_admitted_file_is_known_by_its_canonical_path() {
    let s = Scratch::new("canonical");
    let path = s.project(TWO_PROGRAMS);
    s.trust(&path);
    let link = s.root.join("link-to-project");
    std::os::unix::fs::symlink(s.root.join("project"), &link).unwrap();
    let through = link.join("dev.toml");
    let admitted = s.admit(&Scratch::request(&through, false)).unwrap();
    assert_eq!(admitted.file(), path.as_path());
    assert_eq!(admitted.file(), std::fs::canonicalize(&through).unwrap());
}

#[test]
fn a_file_that_changed_after_it_was_trusted_is_refused() {
    let s = Scratch::new("changed-after-trust");
    let path = s.project(TWO_PROGRAMS);
    s.trust(&path);
    std::fs::write(&path, TWO_PROGRAMS.replace("tool", "other")).unwrap();
    // The command line read the new bytes: the hash matches, the trust
    // record does not.
    let report = s.admit(&Scratch::request(&path, false)).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
    assert!(
        report.message.contains("is not trusted"),
        "{}",
        report.message
    );
}

#[test]
fn a_file_swapped_after_the_command_line_read_it_is_refused() {
    let s = Scratch::new("swapped");
    let path = s.project(TWO_PROGRAMS);
    s.trust(&path);
    let request = Scratch::request(&path, false);
    std::fs::write(&path, TWO_PROGRAMS.replace("tool", "other")).unwrap();
    let report = s.admit(&request).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
    assert!(
        report.message.contains("changed after it was read"),
        "{}",
        report.message
    );

    // One of the user's own layouts is held to the hash as well.
    let own = s.own("mine", TWO_PROGRAMS);
    let request = Scratch::request(&own, true);
    std::fs::write(&own, TWO_PROGRAMS.replace("tool", "other")).unwrap();
    let report = s.admit(&request).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
}

#[test]
fn the_claim_to_be_an_own_layout_is_not_believed() {
    let s = Scratch::new("claim");
    let path = s.project(TWO_PROGRAMS);
    let report = s.admit(&Scratch::request(&path, true)).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
    assert!(
        report.message.contains("is not one of your own layouts"),
        "{}",
        report.message
    );
    // A file in a folder inside the layouts folder is not an own layout
    // either.
    let inner = s.folders.config.join("layouts").join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    let nested = inner.join("x.toml");
    std::fs::write(&nested, TWO_PROGRAMS).unwrap();
    let report = s.admit(&Scratch::request(&nested, true)).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
}

#[test]
fn an_own_layout_needs_no_trust() {
    let s = Scratch::new("own");
    let path = s.own("mine", TWO_PROGRAMS);
    for user in [true, false] {
        let planned = s
            .admit(&Scratch::request(&path, user))
            .unwrap()
            .planned(&no_session)
            .unwrap();
        assert_eq!(planned.windows().len(), 2);
    }
}

#[test]
fn a_relative_or_missing_path_opens_nothing() {
    let s = Scratch::new("paths");
    let report = s
        .admit(&ApplyLayout {
            path: PathBuf::from("dev.toml"),
            file_hash: [0; 32],
            user: false,
        })
        .unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
    let report = s
        .admit(&ApplyLayout {
            path: s.root.join("project").join("none.toml"),
            file_hash: [0; 32],
            user: false,
        })
        .unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Failed);
    assert!(
        report.message.contains("could not be found"),
        "{}",
        report.message
    );
}

#[test]
fn a_file_with_errors_answers_its_lines() {
    let s = Scratch::new("errors");
    let path = s.own(
        "bad",
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nsplit = \"sideways\"\n",
    );
    let report = s.admit(&Scratch::request(&path, true)).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Errors);
    assert!(!report.details.is_empty());
    assert!(report.details[0].contains(":5:"), "{:?}", report.details);
    assert!(report.fits());
}

#[test]
fn a_missing_folder_or_profile_is_an_error_before_any_window() {
    let s = Scratch::new("missing");
    let gone = s.root.join("gone");
    let text = format!(
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\ncwd = '{}'\n\
         [[window.tab.pane]]\nsplit = \"right\"\nprofile = \"nobody\"\n\
         [[window.tab.pane]]\nsplit = \"right\"\nprofile = \"work\"\ncwd = '{}'\n",
        gone.display(),
        s.folders.home.display()
    );
    let path = s.own("missing", &text);
    let report = s.admit(&Scratch::request(&path, true)).unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Errors);
    assert_eq!(report.details.len(), 2, "{:?}", report.details);
    // Each line names the file, the line of the value and the pane.
    assert!(report.details[0].contains(":5:"), "{:?}", report.details);
    assert!(report.details[0].contains("window 1, tab 1, pane 1"));
    assert!(report.details[0].contains("does not exist or cannot be used"));
    assert!(report.details[1].contains(":8:"), "{:?}", report.details);
    assert!(report.details[1].contains("there is no profile named \"nobody\""));
    assert!(report.windows.is_empty());
}

#[test]
fn the_folder_and_the_profile_are_asked_about_at_use() {
    let s = Scratch::new("asked");
    let text = format!(
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\ncwd = '{}'\n\
         profile = \"work\"\n",
        s.folders.home.display()
    );
    let path = s.own("asked", &text);
    let folders = Cell::new(0);
    let profiles = Cell::new(0);
    let admitted = admit(
        &Scratch::request(&path, true),
        &Checks {
            folders: &s.folders,
            profile_exists: &|_| {
                profiles.set(profiles.get() + 1);
                true
            },
            folder_usable: &|_| {
                folders.set(folders.get() + 1);
                true
            },
        },
    )
    .unwrap();
    assert_eq!((folders.get(), profiles.get()), (1, 1));
    let planned = admitted.planned(&no_session).unwrap();
    let pane = planned.windows()[0].first_pane().unwrap();
    assert_eq!(pane.folder(), Some(s.folders.home.as_path()));
    assert_eq!(pane.profile(), Some("work"));
}

const SESSIONS: &str = "version = 1\n\
    [[window]]\nsession = \"api\"\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"tool\"]\n\
    [[window.tab.pane]]\nsplit = \"right\"\n\
    [[window]]\nsession = \"web\"\nif_exists = \"new\"\n\
    [[window]]\nsession = \"web\"\nif_exists = \"new\"\n\
    [[window]]\n";

#[test]
fn a_session_that_exists_is_attached_and_nothing_else_of_its_window_is_applied() {
    let s = Scratch::new("attach");
    let path = s.own("sessions", SESSIONS);
    let admitted = s.admit(&Scratch::request(&path, true)).unwrap();
    assert!(admitted.names_sessions());
    let planned = admitted
        .planned(&|name| matches!(name, "api" | "web" | "web-2"))
        .unwrap();
    let w = planned.windows();
    assert_eq!(w[0].opening(), Opening::Attach("api"));
    // The next free name, and a name this layout took counts as taken.
    assert_eq!(w[1].opening(), Opening::Create("web-3"));
    assert_eq!(w[2].opening(), Opening::Create("web-4"));
    assert_eq!(w[3].opening(), Opening::Plain);

    let report = planned.report(&[Opened::Yes(Placed::default()); 4]);
    assert_eq!(report.outcome, LayoutOutcome::Done);
    // The attached window started nothing.
    assert_eq!(report.programs, 0);
    assert_eq!(report.windows[0].name.as_deref(), Some("api"));
    assert!(report.windows[0].session);
    assert!(
        report.windows[0]
            .note
            .as_deref()
            .unwrap()
            .contains("nothing else of this window was applied")
    );
    assert!(
        report.windows[1]
            .note
            .as_deref()
            .unwrap()
            .contains("is named web-3")
    );
    assert_eq!(report.windows[3].name, None);
    assert!(!report.windows[3].session);
    assert!(report.fits());
}

#[test]
fn a_new_session_is_created_under_its_name() {
    let s = Scratch::new("create");
    let path = s.own("sessions", SESSIONS);
    let planned = s
        .admit(&Scratch::request(&path, true))
        .unwrap()
        .planned(&no_session)
        .unwrap();
    let w = planned.windows();
    assert_eq!(w[0].opening(), Opening::Create("api"));
    assert_eq!(w[1].opening(), Opening::Create("web"));
    // The second window of the same name finds it taken by the first.
    assert_eq!(w[2].opening(), Opening::Create("web-2"));
    let report = planned.report(&[Opened::Yes(Placed::default()); 4]);
    assert_eq!(report.programs, 1);
    // A session's window opens with every tab and pane of the file, so
    // nothing is said to be left out.
    assert_eq!(report.windows[0].note, None);
    assert_eq!(report.windows[1].note, None);
}

#[test]
fn a_running_instance_admits_with_its_own_settings_or_says_it_has_none() {
    let s = Scratch::new("instance");
    let path = s.own(
        "here",
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"tool\"]\n",
    );
    let nobody = s.own(
        "nobody",
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nprofile = \"nobody\"\n",
    );
    let instance = crate::instance::Instance::new();
    // Before any window said which settings are in force.
    let early = instance
        .admit_layout_in(&Scratch::request(&path, true), &s.folders)
        .unwrap_err();
    assert_eq!(early.outcome, LayoutOutcome::Failed);
    assert_eq!(early.message, no_settings().message);

    instance
        .process_state()
        .config()
        .know_config(&crabitty_config::Config::default());
    let admitted = instance
        .admit_layout_in(&Scratch::request(&path, true), &s.folders)
        .unwrap();
    assert!(!admitted.names_sessions());
    let unknown = instance
        .admit_layout_in(&Scratch::request(&nobody, true), &s.folders)
        .unwrap_err();
    assert_eq!(unknown.outcome, LayoutOutcome::Errors);
    assert!(unknown.details[0].contains("there is no profile named \"nobody\""));
    // A file outside the user's layouts that nobody trusted starts nothing.
    let foreign = s.project(
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"tool\"]\n",
    );
    let refused = instance
        .admit_layout_in(&Scratch::request(&foreign, false), &s.folders)
        .unwrap_err();
    assert_eq!(refused.outcome, LayoutOutcome::Refused);
}

#[test]
fn a_window_of_a_session_is_asked_for_with_its_program_as_an_argument_list() {
    let s = Scratch::new("request");
    let text = format!(
        "version = 1\n\
         [[window]]\nsession = \"api\"\n[[window.tab]]\n[[window.tab.pane]]\n\
         cwd = '{}'\nprofile = \"work\"\nrun = [\"tool\", \"a b\", \"$(c)\"]\n\
         [[window]]\nsession = \"web\"\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"tool\"]\n\
         [[window]]\n",
        s.folders.home.display()
    );
    let path = s.own("request", &text);
    let planned = s
        .admit(&Scratch::request(&path, true))
        .unwrap()
        .planned(&|name| name == "web")
        .unwrap();
    let w = planned.windows();

    // A new session: its first pane, with the program as the file's list.
    let api = w[0].session_request(&|_| true).unwrap();
    let session = api.session.clone().unwrap();
    assert_eq!(session.session.as_deref(), Some("api"));
    assert!(session.new);
    assert_eq!(
        (session.host, session.paired, session.tmux),
        (None, None, false)
    );
    assert_eq!(
        api.command,
        ["tool", "a b", "$(c)"].map(OsString::from).to_vec()
    );
    assert_eq!(api.profile.as_deref(), Some("work"));
    assert_eq!(
        api.working_directory.as_deref(),
        Some(s.folders.home.as_path())
    );
    assert!(!api.as_tab);

    // The folder is asked about again: gone, the session starts in the
    // usual folder and the file's program is not started there.
    let gone = w[0].session_request(&|_| false).unwrap();
    assert_eq!(gone.working_directory, None);
    assert!(gone.command.is_empty());
    assert!(gone.session.unwrap().new);

    // A session that exists: its window, and nothing of the file's.
    let web = w[1].session_request(&|_| true).unwrap();
    let session = web.session.clone().unwrap();
    assert_eq!(session.session.as_deref(), Some("web"));
    assert!(!session.new);
    assert!(web.command.is_empty());
    assert_eq!((web.profile, web.working_directory), (None, None));

    // A plain window is not opened this way.
    assert_eq!(w[2].session_request(&|_| true), None);
}

#[test]
fn a_session_that_exists_stops_the_whole_apply_when_the_file_says_so() {
    let s = Scratch::new("fail");
    let text = "version = 1\n[[window]]\n\
                [[window]]\nsession = \"api\"\nif_exists = \"fail\"\n";
    let path = s.own("fail", text);
    let admitted = s.admit(&Scratch::request(&path, true)).unwrap();
    let report = admitted.clone().planned(&|name| name == "api").unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
    assert!(
        report.message.contains("nothing was opened"),
        "{}",
        report.message
    );
    assert!(report.windows.is_empty());
    assert!(admitted.planned(&no_session).is_ok());
}

#[test]
fn no_free_name_is_a_refusal() {
    let s = Scratch::new("no-name");
    let long = "n".repeat(63);
    let text = format!("version = 1\n[[window]]\nsession = \"{long}\"\nif_exists = \"new\"\n");
    let path = s.own("long", &text);
    let report = s
        .admit(&Scratch::request(&path, true))
        .unwrap()
        .planned(&|_| true)
        .unwrap_err();
    assert_eq!(report.outcome, LayoutOutcome::Refused);
}

#[test]
fn the_report_says_what_was_placed_and_what_was_not() {
    let s = Scratch::new("report");
    let path = s.own("two", TWO_PROGRAMS);
    let planned = s
        .admit(&Scratch::request(&path, true))
        .unwrap()
        .planned(&no_session)
        .unwrap();
    let report = planned.report(&[
        Opened::Yes(Placed::default()),
        Opened::Yes(Placed::default()),
    ]);
    assert_eq!(report.outcome, LayoutOutcome::Done);
    assert_eq!(report.programs, 2);
    assert_eq!(report.windows[0].placed, ["size"]);
    assert_eq!(report.windows[0].not_placed, ["workspace"]);
    assert_eq!(report.windows[1].placed, ["state"]);
    assert!(report.windows[1].not_placed.is_empty());
    assert!(report.message.starts_with("Opened 2 windows from "));

    let report = planned.report(&[Opened::Yes(Placed {
        workspace: true,
        monitor: false,
    })]);
    assert_eq!(report.outcome, LayoutOutcome::Failed);
    assert_eq!(report.programs, 1);
    assert_eq!(report.windows[0].placed, ["workspace", "size"]);
    assert_eq!(report.windows[1].not_placed, ["state"]);
    assert_eq!(
        report.windows[1].note.as_deref(),
        Some("This window could not be opened.")
    );
    assert!(report.fits());
}

const PLACES: &str = "version = 1\n\
    [[window]]\nworkspace = 3\nmonitor = \"DP-1\"\nstate = \"fullscreen\"\n\
    [[window]]\nworkspace = \"notes\"\n\
    [[window]]\nmonitor = \"HDMI-A-1\"\n\
    [[window]]\nsession = \"api\"\nworkspace = 4\nmonitor = \"DP-1\"\nsize = [90, 30]\n\
    [[window]]\nsession = \"web\"\nworkspace = \"02\"\nmonitor = \"DP-1\"\n";

/// The plan of [`PLACES`] when the session `api` exists and `web` does
/// not.
fn places(s: &Scratch) -> Planned {
    let path = s.own("places", PLACES);
    s.admit(&Scratch::request(&path, true))
        .unwrap()
        .planned(&|name| name == "api")
        .unwrap()
}

fn workspace(name: &str, number: Option<i32>) -> Option<WorkspaceRecord> {
    Some(WorkspaceRecord {
        name: name.to_owned(),
        number,
    })
}

#[test]
fn a_window_asks_for_the_place_its_file_names() {
    let s = Scratch::new("places");
    let planned = places(&s);
    let w = planned.windows();
    let here = ["DP-1".to_owned(), "eDP-1".to_owned()];

    // A number is a workspace's number, a name its name.
    let first = w[0].place(&here);
    assert_eq!(first.workspace, workspace("3", Some(3)));
    assert_eq!(first.monitor.as_deref(), Some("DP-1"));
    assert_eq!(w[1].place(&here).workspace, workspace("notes", None));
    assert_eq!(w[1].place(&here).monitor, None);
    // Digits that are not a number as a file writes one stay a name.
    assert_eq!(w[4].opening(), Opening::Create("web"));
    assert_eq!(w[4].place(&here).workspace, workspace("02", None));
    assert_eq!(w[4].place(&here).monitor.as_deref(), Some("DP-1"));

    // Nothing but the workspace and the monitor is asked of the desktop.
    for window in w {
        let place = window.place(&here);
        assert!(!place.floating);
        assert_eq!((place.position, place.pixel_size), (None, None));
    }
}

#[test]
fn a_monitor_that_is_not_there_is_not_asked_for() {
    let s = Scratch::new("no-monitor");
    let planned = places(&s);
    let w = planned.windows();
    let here = ["eDP-1".to_owned()];
    // The workspace is still asked for, and the window stays full screen.
    let first = w[0].place(&here);
    assert_eq!(first.monitor, None);
    assert_eq!(first.workspace, workspace("3", Some(3)));
    assert_eq!(w[0].shape().state, WindowState::Fullscreen);
    // A window that names only that monitor asks for nothing.
    assert_eq!(w[2].place(&here), Place::default());
    assert_eq!(w[2].place(&[]), Place::default());
    assert_eq!(
        w[2].place(&["HDMI-A-1".to_owned()]).monitor.as_deref(),
        Some("HDMI-A-1")
    );
    // The connector is compared as it is written.
    assert_eq!(w[2].place(&["hdmi-a-1".to_owned()]), Place::default());
}

#[test]
fn the_window_of_a_session_that_exists_asks_for_no_place() {
    let s = Scratch::new("attach-place");
    let planned = places(&s);
    let w = planned.windows();
    assert_eq!(w[3].opening(), Opening::Attach("api"));
    assert_eq!(w[3].place(&["DP-1".to_owned()]), Place::default());
}

#[test]
fn only_a_whole_number_from_one_is_the_number_of_a_workspace() {
    assert_eq!(workspace_number("1"), Some(1));
    assert_eq!(workspace_number("2147483647"), Some(i32::MAX));
    for name in [
        "0",
        "-1",
        "+2",
        "02",
        "2147483648",
        "2a",
        "",
        "special:2",
        "notes",
    ] {
        assert_eq!(workspace_number(name), None, "{name}");
    }
}

#[test]
fn a_place_is_reported_as_applied_only_when_the_desktop_said_so() {
    let s = Scratch::new("report-places");
    let planned = places(&s);
    let nothing = Placed::default();
    let both = Placed {
        workspace: true,
        monitor: true,
    };

    // Nobody said anything: every place a file names is not applied.
    let report = planned.report(&[Opened::Yes(nothing); 5]);
    assert_eq!(report.outcome, LayoutOutcome::Done);
    assert_eq!(report.windows[0].placed, ["state"]);
    assert_eq!(report.windows[0].not_placed, ["workspace", "monitor"]);
    assert!(report.windows[1].placed.is_empty());
    assert_eq!(report.windows[1].not_placed, ["workspace"]);
    assert_eq!(report.windows[2].not_placed, ["monitor"]);
    assert_eq!(report.windows[4].not_placed, ["workspace", "monitor"]);

    // The desktop said so, part by part.
    let report = planned.report(&[
        Opened::Yes(both),
        Opened::Yes(Placed {
            workspace: true,
            monitor: false,
        }),
        Opened::Yes(Placed {
            workspace: false,
            monitor: true,
        }),
        Opened::Yes(both),
        Opened::Yes(Placed {
            workspace: true,
            monitor: false,
        }),
    ]);
    assert_eq!(report.windows[0].placed, ["workspace", "monitor", "state"]);
    assert!(report.windows[0].not_placed.is_empty());
    assert_eq!(report.windows[1].placed, ["workspace"]);
    assert_eq!(report.windows[2].placed, ["monitor"]);
    // A part the file does not name is never listed, whatever is said.
    assert!(report.windows[1].not_placed.is_empty());
    assert!(report.windows[2].not_placed.is_empty());
    // The window of a session that exists: nothing of the file is
    // applied, whatever anybody says about its window.
    assert_eq!(report.windows[3].name.as_deref(), Some("api"));
    assert!(report.windows[3].placed.is_empty());
    assert_eq!(
        report.windows[3].not_placed,
        ["workspace", "monitor", "size"]
    );
    // A monitor that is not there was not asked for and is not applied.
    assert_eq!(report.windows[4].placed, ["workspace"]);
    assert_eq!(report.windows[4].not_placed, ["monitor"]);
    assert!(report.fits());

    // A window that did not open has no place.
    let report = planned.report(&[Opened::No]);
    assert_eq!(
        report.windows[0].not_placed,
        ["workspace", "monitor", "state"]
    );
}

/// The first share of the split at the root of tab `t`.
fn root_split(doc: &LayoutDoc, t: usize) -> (Axis, f32, &Node, &Node) {
    match &doc.tabs[t].root {
        Node::Split {
            axis,
            ratio_bits,
            first,
            second,
        } => (*axis, Node::ratio(*ratio_bits), first, second),
        Node::Leaf(_) => panic!("a split"),
    }
}

#[test]
fn the_document_of_a_window_has_the_files_splits() {
    let s = Scratch::new("document");
    let text = "version = 1\n[[window]]\n\
        [[window.tab]]\n\
        [[window.tab.pane]]\nname = \"a\"\n\
        [[window.tab.pane]]\nsplit = \"right\"\nratio = 0.25\n\
        [[window.tab.pane]]\nsplit = \"up\"\nof = \"a\"\nratio = 0.3\nfocus = true\n\
        [[window.tab]]\nname = \"logs\"\nfocus = true\n";
    let path = s.own("splits", text);
    let planned = s
        .admit(&Scratch::request(&path, true))
        .unwrap()
        .planned(&no_session)
        .unwrap();
    let document = planned.windows()[0].document().unwrap();
    let doc = &document.doc;
    doc.validate(&crabitty_session_proto::Limits::default())
        .unwrap();
    assert_eq!(document.panes.len(), 4);
    assert_eq!(doc.tabs.len(), 2);
    assert_eq!(doc.active_tab, doc.tabs[1].id);
    assert_eq!(doc.tabs[1].name.as_deref(), Some("logs"));
    // Pane 2 took the right quarter of pane 1; pane 3 then took the top
    // three tenths of pane 1.
    let (axis, share, first, second) = root_split(doc, 0);
    assert_eq!(axis, Axis::Horizontal);
    assert!((share - 0.75).abs() < 1e-6);
    assert_eq!(*second, Node::Leaf(wire::PaneId(2)));
    match first {
        Node::Split {
            axis,
            ratio_bits,
            first,
            second,
        } => {
            assert_eq!(*axis, Axis::Vertical);
            assert!((Node::ratio(*ratio_bits) - 0.3).abs() < 1e-6);
            assert_eq!(**first, Node::Leaf(wire::PaneId(3)));
            assert_eq!(**second, Node::Leaf(wire::PaneId(1)));
        }
        Node::Leaf(_) => panic!("a split"),
    }
    assert_eq!(doc.tabs[0].focused, wire::PaneId(3));
    assert_eq!(doc.tabs[0].history.last(), Some(&wire::PaneId(3)));
}

// ------------------------------------------------------------------- save

fn leaf(n: u64) -> Node {
    Node::Leaf(wire::PaneId(n))
}

fn split(axis: Axis, share: f32, first: Node, second: Node) -> Node {
    Node::Split {
        axis,
        ratio_bits: share.to_bits(),
        first: Box::new(first),
        second: Box::new(second),
    }
}

fn tab(id: u64, name: Option<&str>, root: Node, focused: u64) -> TabDoc {
    TabDoc {
        id: wire::TabId(id),
        name: name.map(str::to_owned),
        root,
        focused: wire::PaneId(focused),
        zoomed: None,
        history: Vec::new(),
        bell: false,
        activity: false,
        progress: Progress::default(),
    }
}

fn doc(tabs: Vec<TabDoc>, active: u64) -> LayoutDoc {
    LayoutDoc {
        rev: 0,
        daemon_now_ms: 0,
        session: wire::SessionId(0),
        name: "w".into(),
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        tabs,
        active_tab: wire::TabId(active),
        tray: Vec::new(),
        panes: Vec::new(),
    }
}

fn open(name: &str, session: Option<&str>, doc: LayoutDoc, panes: Vec<OpenPane>) -> OpenWindow {
    OpenWindow {
        name: name.to_owned(),
        kind: OpenKind::Panes {
            session: session.map(str::to_owned),
            doc,
            panes,
        },
        cells: (120, 40),
        state: WindowState::Normal,
        focused: false,
        workspace: None,
        monitor: None,
    }
}

fn pane(id: u64) -> OpenPane {
    OpenPane {
        pane: id,
        ..OpenPane::default()
    }
}

fn the_windows() -> Vec<OpenWindow> {
    // Tab 1: pane 1 left; right of it pane 2 above pane 3. Tab 2: pane 4.
    let tree = split(
        Axis::Horizontal,
        0.6,
        leaf(1),
        split(Axis::Vertical, 0.5, leaf(2), leaf(3)),
    );
    let mut first = open(
        "main",
        None,
        doc(
            vec![tab(1, Some("build"), tree, 3), tab(2, None, leaf(4), 4)],
            1,
        ),
        vec![
            OpenPane {
                folder: Some(PathBuf::from(API)),
                profile: Some("work".into()),
                started_with: Some(vec!["tool".into(), "watch".into()]),
                ..pane(1)
            },
            OpenPane {
                folder: Some(PathBuf::from(API)),
                running: Some(vec!["vim".into(), "notes.md".into()]),
                ..pane(2)
            },
            pane(3),
            pane(4),
        ],
    );
    first.focused = true;
    let mut second = open(
        "api",
        Some("api"),
        doc(vec![tab(1, None, leaf(1), 1)], 1),
        vec![pane(1)],
    );
    second.state = WindowState::Maximized;
    let other = OpenWindow {
        name: "far".into(),
        kind: OpenKind::Other,
        cells: (80, 24),
        state: WindowState::Normal,
        focused: false,
        workspace: None,
        monitor: None,
    };
    vec![first, second, other]
}

fn text_of(saved: Result<LayoutSaved, String>) -> SavedLayout {
    match saved.unwrap() {
        LayoutSaved::Text(t) => t,
        LayoutSaved::NoWindow => panic!("a text"),
    }
}

fn read_back(text: &str) -> Layout {
    let source = LayoutSource {
        kind: LayoutKind::User,
        file: Path::new("saved.toml"),
        folder: Path::new("/"),
        home: Path::new("/"),
    };
    parse_layout(text.as_bytes(), &source).unwrap().layout
}

#[test]
fn the_open_windows_are_written_without_any_command() {
    let saved = text_of(saved(&the_windows(), &SaveLayout::default()));
    assert_eq!((saved.windows, saved.left_out), (2, 1));
    assert!(!saved.text.contains("run"), "{}", saved.text);
    assert!(!saved.text.contains("tool"), "{}", saved.text);
    assert!(!saved.text.contains("vim"), "{}", saved.text);
    let tree = read_back(&saved.text);
    assert_eq!(tree.summary().programs, 0);
    let w = &tree.windows[0];
    assert_eq!(w.session, None);
    assert!(w.focus);
    assert_eq!(w.size, Some((120, 40)));
    assert_eq!(w.tabs.len(), 2);
    assert_eq!(w.tabs[0].name.as_deref(), Some("build"));
    assert!(w.tabs[0].focus);
    let panes = &w.tabs[0].panes;
    assert_eq!(panes.len(), 3);
    assert_eq!(panes[0].cwd.as_deref(), Some(Path::new(API)));
    assert_eq!(panes[0].profile.as_deref(), Some("work"));
    let right = panes[1].split.unwrap();
    assert_eq!((right.side, right.of), (SplitSide::Right, 0));
    assert!((right.ratio - 0.4).abs() < 1e-9);
    let down = panes[2].split.unwrap();
    assert_eq!((down.side, down.of), (SplitSide::Down, 1));
    assert!(panes[2].focus);
    assert_eq!(tree.windows[1].session.as_deref(), Some("api"));
    assert_eq!(
        tree.windows[1].state,
        Some(crabitty_config::layout::WindowState::Maximized)
    );
}

#[test]
fn a_window_is_written_with_the_place_the_desktop_told() {
    // Nobody told where the windows are: a file says nothing about it.
    let plain = text_of(saved(&the_windows(), &SaveLayout::default()));
    assert!(!plain.text.contains("workspace"), "{}", plain.text);
    assert!(!plain.text.contains("monitor"), "{}", plain.text);
    let tree = read_back(&plain.text);
    assert!(
        tree.windows
            .iter()
            .all(|w| w.workspace.is_none() && w.monitor.is_none())
    );

    let mut windows = the_windows();
    windows[0].workspace = Some("3".to_owned());
    windows[0].monitor = Some("DP-1".to_owned());
    windows[1].workspace = Some("notes".to_owned());
    let placed = text_of(saved(&windows, &SaveLayout::default()));
    let tree = read_back(&placed.text);
    assert_eq!(tree.windows[0].workspace.as_deref(), Some("3"));
    assert_eq!(tree.windows[0].monitor.as_deref(), Some("DP-1"));
    assert_eq!(tree.windows[1].workspace.as_deref(), Some("notes"));
    assert_eq!(tree.windows[1].monitor, None);
}

#[test]
fn a_place_name_a_file_cannot_hold_is_not_written() {
    let mut windows = the_windows();
    windows[0].workspace = Some("two words".to_owned());
    windows[0].monitor = Some("DP-1\"\nrun = [\"x\"]".to_owned());
    windows[1].workspace = Some(String::new());
    windows[1].monitor = Some("m".repeat(129));
    let saved = text_of(saved(&windows, &SaveLayout::default()));
    assert!(!saved.text.contains("workspace"), "{}", saved.text);
    assert!(!saved.text.contains("monitor"), "{}", saved.text);
    assert!(!saved.text.contains("run"), "{}", saved.text);
    let tree = read_back(&saved.text);
    assert_eq!(tree.summary().programs, 0);
    assert_eq!((saved.windows, saved.left_out), (2, 1));
}

#[test]
fn a_program_is_written_only_when_asked_and_only_an_exact_one() {
    let request = SaveLayout {
        window: None,
        with_commands: true,
    };
    let saved = text_of(saved(&the_windows(), &request));
    let tree = read_back(&saved.text);
    let panes = &tree.windows[0].tabs[0].panes;
    assert_eq!(
        panes[0].run.as_deref(),
        Some(&["tool".to_owned(), "watch".to_owned()][..])
    );
    // What a shell's pane runs is the program's own text: a comment.
    assert_eq!(panes[1].run, None);
    assert_eq!(tree.summary().programs, 1);
    assert!(
        saved.text.contains("# was running: \"vim\" \"notes.md\""),
        "{}",
        saved.text
    );
}

#[test]
fn a_foreground_command_with_a_line_break_stays_inside_its_comment() {
    let mut windows = the_windows();
    let OpenKind::Panes { panes, .. } = &mut windows[0].kind else {
        panic!("panes");
    };
    panes[1].running = Some(vec![
        "x\nrun = [\"sh\", \"-c\", \"id\"]".into(),
        "y\u{2028}run = [\"sh\"]".into(),
        "z\rrun = [\"sh\"]".into(),
    ]);
    let request = SaveLayout {
        window: None,
        with_commands: true,
    };
    let saved = text_of(saved(&windows, &request));
    let tree = read_back(&saved.text);
    // Only the pane that was started with an argument list has one.
    assert_eq!(tree.summary().programs, 1);
    assert_eq!(tree.windows[0].tabs[0].panes[1].run, None);
    for line in saved.text.lines() {
        let trimmed = line.trim_start();
        assert!(
            !trimmed.starts_with("run") || trimmed == "run = [\"tool\", \"watch\"]",
            "{line}"
        );
    }
}

#[test]
fn a_tree_round_trips_through_a_file_and_an_apply() {
    let s = Scratch::new("round-trip");
    let saved = text_of(saved(&the_windows()[..1], &SaveLayout::default()));
    let path = s.own(
        "again",
        &saved
            .text
            .replace(&in_toml(API), &in_toml(s.folders.home.to_str().unwrap())),
    );
    let planned = s
        .admit(&Scratch::request(&path, true))
        .unwrap()
        .planned(&no_session)
        .unwrap();
    let document = planned.windows()[0].document().unwrap();
    let (axis, share, first, second) = root_split(&document.doc, 0);
    assert_eq!(axis, Axis::Horizontal);
    assert!((share - 0.6).abs() < 1e-3);
    assert_eq!(*first, leaf(1));
    match second {
        Node::Split {
            axis,
            first,
            second,
            ..
        } => {
            assert_eq!(*axis, Axis::Vertical);
            assert_eq!((&**first, &**second), (&leaf(2), &leaf(3)));
        }
        Node::Leaf(_) => panic!("a split"),
    }
    assert_eq!(document.doc.tabs[0].focused, wire::PaneId(3));
}

#[test]
fn a_pane_split_off_an_earlier_one_gets_a_name_to_point_at() {
    // ((1 | 3) over 2): pane 3 is split off pane 1 after pane 2 was.
    let tree = split(
        Axis::Vertical,
        0.5,
        split(Axis::Horizontal, 0.5, leaf(1), leaf(3)),
        leaf(2),
    );
    let windows = vec![open(
        "main",
        None,
        doc(vec![tab(1, None, tree.clone(), 1)], 1),
        vec![pane(1), pane(2), pane(3)],
    )];
    let saved = text_of(saved(&windows, &SaveLayout::default()));
    let back = read_back(&saved.text);
    let panes = &back.windows[0].tabs[0].panes;
    assert_eq!(panes[1].split.unwrap().side, SplitSide::Down);
    assert_eq!(panes[2].split.unwrap().of, 0);
    assert!(panes[0].name.is_some());
}

#[test]
fn one_window_is_chosen_by_its_name() {
    let request = |name: &str| SaveLayout {
        window: Some(name.to_owned()),
        with_commands: false,
    };
    let saved_one = text_of(saved(&the_windows(), &request("api")));
    assert_eq!((saved_one.windows, saved_one.left_out), (1, 0));
    assert_eq!(
        read_back(&saved_one.text).windows[0].session.as_deref(),
        Some("api")
    );
    assert_eq!(
        saved(&the_windows(), &request("none")),
        Ok(LayoutSaved::NoWindow)
    );
    assert_eq!(
        saved(&[], &SaveLayout::default()),
        Ok(LayoutSaved::NoWindow)
    );
    // A window that a file cannot describe is said, not written.
    let refused = saved(&the_windows(), &request("far")).unwrap_err();
    assert!(refused.contains("left out"), "{refused}");
}

#[test]
fn windows_beyond_the_limits_are_counted_or_refused() {
    let many: Vec<OpenWindow> = (0..20)
        .map(|n| {
            open(
                &format!("w{n}"),
                None,
                doc(vec![tab(1, None, leaf(1), 1)], 1),
                vec![pane(1)],
            )
        })
        .collect();
    let saved_many = text_of(saved(&many, &SaveLayout::default()));
    assert_eq!((saved_many.windows, saved_many.left_out), (16, 4));

    let mut tree = leaf(1);
    for n in 2..=17 {
        tree = split(Axis::Horizontal, 0.5, tree, leaf(n));
    }
    let wide = vec![open(
        "wide",
        None,
        doc(vec![tab(1, None, tree, 1)], 1),
        (1..=17).map(pane).collect(),
    )];
    assert!(saved(&wide, &SaveLayout::default()).is_err());
}

#[test]
fn the_rule_for_an_own_layout_is_a_file_directly_in_the_layouts_folder() {
    let s = Scratch::new("own-rule");
    let own = s.own("mine", TWO_PROGRAMS);
    let canonical = std::fs::canonicalize(&own).unwrap();
    assert_eq!(
        own_layout(&own, &canonical, &s.folders.config),
        Some(canonical.clone())
    );
    let project = s.project(TWO_PROGRAMS);
    assert_eq!(own_layout(&project, &project, &s.folders.config), None);
    // A name that is not a layout's name is not one.
    let odd = s.own("not a name", TWO_PROGRAMS);
    assert_eq!(own_layout(&odd, &odd, &s.folders.config), None);
}

fn answer(outcome: LayoutOutcome) -> LayoutReport {
    LayoutReport {
        outcome,
        message: "Opened 1 of the 2 windows of /w/dev.toml; the others could not be opened."
            .to_owned(),
        details: Vec::new(),
        windows: vec![
            LayoutWindowReport {
                name: None,
                session: false,
                placed: vec!["state".to_owned(), "size".to_owned()],
                not_placed: vec!["workspace".to_owned()],
                note: None,
            },
            LayoutWindowReport {
                name: Some("dev".to_owned()),
                session: true,
                placed: Vec::new(),
                not_placed: Vec::new(),
                note: Some("This window could not be opened.".to_owned()),
            },
            LayoutWindowReport::default(),
        ],
        programs: 3,
    }
}

#[test]
fn each_outcome_has_its_exit_status() {
    assert_eq!(exit_status(LayoutOutcome::Done), 0);
    assert_eq!(exit_status(LayoutOutcome::Failed), 1);
    assert_eq!(exit_status(LayoutOutcome::Errors), 2);
    assert_eq!(exit_status(LayoutOutcome::Refused), 7);
}

#[test]
fn an_answer_is_printed_as_lines_or_as_one_object() {
    let failed = answer(LayoutOutcome::Failed);
    let lines = "Opened 1 of the 2 windows of /w/dev.toml; the others could not be opened.\n\
                 Window 1: Applied from the layout: state, size. Not applied: workspace.\n\
                 Window 2, session dev: This window could not be opened.\n";
    // An answer that is not "done" is said on standard error.
    assert_eq!(
        report_output(&failed, false),
        (String::new(), lines.to_owned())
    );
    let done = answer(LayoutOutcome::Done);
    assert_eq!(
        report_output(&done, false),
        (lines.to_owned(), String::new())
    );
    let windows = "\"windows\":[\
        {\"name\":null,\"kind\":\"plain\",\"placed\":[\"state\",\"size\"],\
        \"not_placed\":[\"workspace\"],\"note\":null},\
        {\"name\":\"dev\",\"kind\":\"session\",\"placed\":[],\"not_placed\":[],\
        \"note\":\"This window could not be opened.\"},\
        {\"name\":null,\"kind\":\"plain\",\"placed\":[],\"not_placed\":[],\"note\":null}],\
        \"programs\":3";
    assert_eq!(
        report_output(&done, true),
        (
            format!("{{\"ok\":true,\"error\":null,{windows}}}\n"),
            String::new()
        )
    );
    let (object, said) = report_output(&failed, true);
    assert_eq!(
        object,
        format!(
            "{{\"ok\":false,\"error\":\"Opened 1 of the 2 windows of /w/dev.toml; the others \
             could not be opened.\",{windows}}}\n"
        )
    );
    assert_eq!(said, lines);

    // The lines of a file with errors come first, and the first of them
    // is the error of the object.
    let errors = LayoutReport {
        details: vec!["/w/dev.toml:1:1: unknown key".to_owned()],
        ..LayoutReport::refused(LayoutOutcome::Errors, "The layout file has errors.")
    };
    let (object, said) = report_output(&errors, true);
    assert_eq!(
        said,
        "/w/dev.toml:1:1: unknown key\nThe layout file has errors.\n"
    );
    assert_eq!(
        object,
        "{\"ok\":false,\"error\":\"/w/dev.toml:1:1: unknown key\",\"windows\":[],\"programs\":0}\n"
    );
}

#[test]
fn nothing_of_an_answer_is_printed_raw() {
    // The answer comes from another process: an escape sequence, a line
    // break and a character that turns the text around stay harmless.
    let hostile = "a\u{1b}[2Jb\nc\u{202e}d\"e\\f";
    let report = LayoutReport {
        outcome: LayoutOutcome::Failed,
        message: hostile.to_owned(),
        details: vec![hostile.to_owned()],
        windows: vec![LayoutWindowReport {
            name: Some(hostile.to_owned()),
            session: true,
            placed: vec![hostile.to_owned()],
            not_placed: Vec::new(),
            note: Some(hostile.to_owned()),
        }],
        programs: 0,
    };
    for json in [false, true] {
        let (out, err) = report_output(&report, json);
        for text in [&out, &err] {
            assert!(
                text.chars()
                    .all(|c| c == '\n' || !(c.is_control() || layout::is_never_raw(c))),
                "{text:?}"
            );
        }
        // One line for each thing said, and one object on one line.
        assert_eq!(err.lines().count(), 3, "{err}");
        assert_eq!(out.lines().count(), usize::from(json), "{out}");
    }
    assert_eq!(
        json_string(hostile),
        "\"a\\u001b[2Jb\\u000ac\\u202ed\\\"e\\\\f\""
    );
}

/// Broken, this shows a layout file written from a pane connected with
/// command marks holding the marks word, or a "was running" comment made
/// from its marked command (a later edit could make that comment a
/// program again). Its plain program, or its profile, is what is written.
#[test]
fn a_connection_with_command_marks_is_written_without_them() {
    use crate::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks};
    let r = RemoteLaunch::new(
        "web",
        RemoteEnv::Native,
        RemoteMarks::Posix,
        None,
        None,
        None,
        "dev.example.ssh",
    )
    .unwrap();
    let marked = crate::env::remote_argv(&r, RemoteMarks::Posix);
    assert!(crate::env::holds_marks(&marked));
    assert!(crate::env::holds_marks(&crate::env::remote_argv(
        &r,
        RemoteMarks::PowerShell
    )));
    assert!(!crate::env::holds_marks(&r.plain_argv()));
    let windows = vec![open(
        "main",
        None,
        doc(
            vec![tab(
                1,
                None,
                split(Axis::Horizontal, 0.5, leaf(1), leaf(2)),
                1,
            )],
            1,
        ),
        vec![
            // Opened by the plugin: started with its plain program.
            OpenPane {
                started_with: Some(r.plain_argv().into_iter().map(Into::into).collect()),
                ..pane(1)
            },
            // Opened from a profile the plugin contributed: what runs is
            // the marked command.
            OpenPane {
                profile: Some("dev.example.ssh/web".into()),
                running: Some(marked),
                ..pane(2)
            },
        ],
    )];
    let request = SaveLayout {
        window: None,
        with_commands: true,
    };
    let saved = text_of(saved(&windows, &request));
    assert!(!saved.text.contains("was running"), "{}", saved.text);
    assert!(!saved.text.contains("\"-t\""), "{}", saved.text);
    let word = crate::remote_marks::posix_command();
    assert!(
        !saved.text.contains(word.get(..64).unwrap_or(word)),
        "{}",
        saved.text
    );
    let tree = read_back(&saved.text);
    let panes = &tree.windows[0].tabs[0].panes;
    assert_eq!(panes[0].run.as_deref(), Some(r.plain_argv().as_slice()));
    assert_eq!(panes[1].run, None);
    assert_eq!(panes[1].profile.as_deref(), Some("dev.example.ssh/web"));
}
