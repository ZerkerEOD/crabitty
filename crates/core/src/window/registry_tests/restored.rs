//! A window brought back from its record: the tabs and the splits are
//! there again, every pane runs its profile's program in its folder, and
//! nothing the record says is taken on trust.

use super::*;
use crate::instance::PaneRequest;
use crate::window_restore::{self, NOTE_COMMAND};

/// What each restored pane was asked to start.
type Requests = Arc<Mutex<Vec<PaneRequest>>>;

/// A window as the shell builds it before a restore: one pane that runs
/// nothing. Its programs are `cat`s in the window's own home; the
/// `fail`th request, if any, names a program that does not exist.
fn blank_in(home: Home, fail: Option<usize>) -> (Rig, Requests) {
    let mut config = Config::default();
    config.window.padding = 0;
    let pane = TerminalWindow::session_placeholder(&config, "", Arc::new(NoWake));
    let renderer = renderer(&config);
    let w = TerminalWindow::new(config, pane, renderer);
    let mut rig = Rig::around(home, w);
    let requests = watch(&mut rig, fail);
    (rig, requests)
}

fn blank() -> (Rig, Requests) {
    blank_in(Home::new(), None)
}

/// Records every request for a pane and starts a `cat` for it, with the
/// lines the request carries shown first.
fn watch(rig: &mut Rig, fail: Option<usize>) -> Requests {
    let requests = Requests::default();
    let seen = requests.clone();
    let mut options = rig.home.options("echo ready; exec cat");
    let mut broken = options.clone();
    broken.command.program = "/nonexistent/zq7-no-such-program".into();
    rig.w.set_pane_spawner(Box::new(move |req| {
        let n = {
            let mut seen = seen.lock().unwrap();
            seen.push(req.clone());
            seen.len() - 1
        };
        options.size = req.size;
        let prelude = window_restore::notes_prelude(&req.notes);
        let options = if fail == Some(n) {
            broken.clone()
        } else {
            options.clone()
        };
        Pane::spawn_local_with_prelude(options, Arc::new(NoWake), &prelude)
    }));
    requests
}

/// A window with two tabs, the second split in two, every program ready,
/// and its record.
fn three_panes() -> (Rig, WindowRecord) {
    let cat = String::from("echo ready; exec cat");
    let mut r = Rig::new(&[cat.clone(), cat.clone(), cat]);
    r.run("new_tab");
    r.run("split_right");
    for pane in r.w.pane_ids() {
        r.ready(pane, "ready");
    }
    let record = r.only();
    assert_eq!(panes(&record).len(), 3);
    (r, record)
}

fn panes_mut(w: &mut WindowRecord) -> &mut Vec<PaneRecord> {
    match &mut w.kind {
        WindowKind::Plain { panes, .. } => panes,
        other => panic!("not a plain window: {other:?}"),
    }
}

/// Panes per tab, in strip order, and the selected tab.
fn shape(w: &TerminalWindow) -> (Vec<u16>, Option<usize>) {
    let chrome = w.chrome_model();
    let active = w.active_tab();
    (
        chrome.tabs.iter().map(|t| t.panes).collect(),
        chrome.tabs.iter().position(|t| t.id == active),
    )
}

#[test]
fn a_window_comes_back_with_its_tabs_its_splits_and_its_folders_and_runs_no_command() {
    let (mut a, _) = three_panes();
    // Names are unique in a process, and the windows of the other tests
    // are in this one: a name none of them gets.
    let name = "came-back-zq7";
    assert!(a.w.set_window_name(name));
    let record = a.only();
    let before = shape(&a.w);
    let old: Vec<PaneId> = a.w.pane_ids();
    // The window is gone; its folders are still there.
    let Rig {
        home: old_home, w, ..
    } = a;
    drop(w);
    let work = PathBuf::from(old_home.work());

    let (mut b, requests) = blank();
    let placeholder = b.w.focused_pane();
    assert!(b.w.restore_plain(&mut b.host, &record));

    let asked = requests.lock().unwrap().clone();
    assert_eq!(asked.len(), 3);
    for req in &asked {
        assert!(req.command.is_empty(), "a restored pane runs no command");
        assert_eq!(req.working_directory.as_deref(), Some(work.as_path()));
        assert!(req.notes.is_empty());
        assert!(req.size.cols > 0 && req.size.rows > 0);
    }
    assert_eq!(shape(&b.w), before);
    assert_eq!(b.w.window_name(), name);
    let now = b.w.pane_ids();
    assert_eq!(now.len(), 3);
    assert!(!now.contains(&placeholder), "the empty pane is gone");
    assert!(now.iter().all(|p| !old.contains(p)), "the panes are new");
    for pane in now {
        b.ready(pane, "ready");
    }
    // The window is recorded as it now is.
    let again = b.only();
    let WindowKind::Plain {
        name: recorded,
        layout,
        panes,
    } = &again.kind
    else {
        panic!("not a plain window: {:?}", again.kind);
    };
    assert_eq!(recorded, &name);
    assert_eq!(layout.tabs.len(), 2);
    assert_eq!(panes.len(), 3);
    assert!(panes.iter().all(|p| !p.custom_program));
}

#[test]
fn what_no_longer_exists_is_said_in_the_pane_and_the_pane_starts_anyway() {
    let (a, mut record) = three_panes();
    let gone = a.home.0.join("no-such-folder");
    {
        let panes = panes_mut(&mut record);
        panes[0].folder = Some(gone.to_str().unwrap().to_owned());
        panes[1].profile = Some("no-such-profile".into());
        panes[2].custom_program = true;
    }
    let (mut b, requests) = blank();
    assert!(b.w.restore_plain(&mut b.host, &record));

    let asked = requests.lock().unwrap().clone();
    assert_eq!(asked.len(), 3);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    assert_eq!(asked[0].working_directory, home);
    assert_eq!(asked[0].notes.len(), 1);
    assert!(asked[0].notes[0].starts_with("The folder \""));
    assert!(asked[0].notes[0].contains("no-such-folder"));
    assert_eq!(asked[1].profile, None);
    assert_eq!(
        asked[1].notes,
        ["The profile \"no-such-profile\" no longer exists. This pane uses the default profile."]
    );
    assert_eq!(asked[2].notes, [NOTE_COMMAND]);
    assert!(asked.iter().all(|r| r.command.is_empty()));

    let now = b.w.pane_ids();
    for (pane, word) in now
        .iter()
        .zip(["The folder", "The profile", "A command ran"])
    {
        b.ready(*pane, "ready");
        let text = b.text(*pane);
        let said = text
            .find(word)
            .unwrap_or_else(|| panic!("{word:?} in {text:?}"));
        assert!(
            said < text.find("ready").unwrap(),
            "the line is above the program's"
        );
    }
}

#[test]
fn a_record_that_does_not_hold_together_opens_nothing() {
    let (_a, good) = three_panes();
    let mut short = good.clone();
    panes_mut(&mut short).pop();
    let mut twice = good.clone();
    let first = panes_mut(&mut twice)[0].pane;
    panes_mut(&mut twice)[1].pane = first;
    let mut stranger = good.clone();
    panes_mut(&mut stranger)[0].pane = 987_654_321;
    let mut session = good.clone();
    session.kind = WindowKind::Session {
        name: "work".into(),
        read_only: false,
        independent: false,
    };
    let mut no_tabs = good.clone();
    if let WindowKind::Plain { layout, .. } = &mut no_tabs.kind {
        layout.tabs.clear();
    }
    let mut unlisted = good.clone();
    if let WindowKind::Plain { layout, .. } = &mut unlisted.kind {
        layout.panes.pop();
    }

    for (what, record) in [
        ("a pane without a record", short),
        ("two records for one pane", twice),
        ("a record for no pane", stranger),
        ("a session", session),
        ("no tab", no_tabs),
        ("a pane the document does not list", unlisted),
    ] {
        let (mut b, requests) = blank();
        let before = b.w.pane_ids();
        assert!(!b.w.restore_plain(&mut b.host, &record), "{what}");
        assert_eq!(b.w.pane_ids(), before, "{what}");
        assert!(requests.lock().unwrap().is_empty(), "{what}");
    }
}

#[test]
fn a_window_that_is_in_use_is_left_as_it_is() {
    let (mut a, record) = three_panes();
    let before = a.w.pane_ids();
    assert!(!a.w.restore_plain(&mut a.host, &record));
    assert_eq!(a.w.pane_ids(), before);
}

#[test]
fn a_name_another_window_has_is_not_taken() {
    let (a, record) = three_panes();
    let (mut b, _requests) = blank();
    let fresh = b.w.window_name().to_owned();
    assert!(b.w.restore_plain(&mut b.host, &record));
    assert_ne!(b.w.window_name(), a.w.window_name());
    assert_eq!(b.w.window_name(), fresh);
}

#[test]
fn a_program_that_cannot_start_leaves_its_pane_with_the_reason() {
    let (_a, record) = three_panes();
    let (mut b, requests) = blank_in(Home::new(), Some(1));
    assert!(b.w.restore_plain(&mut b.host, &record));
    assert_eq!(requests.lock().unwrap().len(), 3);
    let now = b.w.pane_ids();
    assert_eq!(now.len(), 3);
    b.ready(now[0], "ready");
    b.ready(now[2], "ready");
    b.until("the reason", |r| r.text(now[1]).contains("Cannot start"));
}

#[test]
fn a_window_is_untouched_until_a_key_goes_to_it_or_it_gets_a_tab() {
    let cat = String::from("echo ready; exec cat");
    let mut r = Rig::new(&[cat.clone(), cat.clone()]);
    assert!(r.w.untouched());
    r.w.handle_input(&mut r.host, InputEvent::Focus(true));
    assert!(r.w.untouched(), "the focus is not a key");
    r.w.handle_input(&mut r.host, InputEvent::Ime(ImeEvent::Commit("g".into())));
    assert!(!r.w.untouched());

    let mut r = Rig::new(&[cat.clone(), cat]);
    r.run("new_tab");
    assert!(!r.w.untouched());
}

#[test]
fn the_message_about_a_restore_stays_until_it_is_dismissed() {
    let (mut b, _requests) = blank();
    b.w.show_restore_summary(&mut b.host, "Restored 1 of 2 windows.\u{1b}[31m");
    let shown = b.w.banner().expect("a message");
    assert!(shown.starts_with("Restored 1 of 2 windows."));
    assert!(!shown.contains('\u{1b}'));
    // It does not time out.
    b.w.on_wake(&mut b.host, Instant::now() + Duration::from_secs(3600));
    assert!(b.w.banner().is_some());
}

/// A process ended with its windows open, or was killed: the next one
/// finds the record, opens the window again, and only then lets the old
/// record go.
#[test]
fn the_windows_of_a_process_that_ended_come_back_in_the_next_one() {
    let (a, _) = three_panes();
    let before = shape(&a.w);
    let old_file = a.file();
    let old_id = a.rec().instance_id().unwrap();
    // The process ends without closing its window: its last write stays
    // and its lock is let go.
    let _ = a.written();
    a.rec().shutdown();
    let Rig { home, w, .. } = a;
    drop(w);
    assert!(old_file.exists());
    let state = home.0.join("state");

    // The next process. A lock can look held for a moment: other tests of
    // this binary start programs, and a child holds a copy of every open
    // lock file until it runs its program.
    let end = Instant::now() + Duration::from_secs(10);
    let mut found = loop {
        let found = window_restore::look(
            &state,
            16,
            window_restore::Policy::of(&crabitty_config::Config::default().restore),
            window_restore::Reading::Start,
        )
        .expect("the look")
        .expect("the folder exists");
        if found.any() || Instant::now() > end {
            break found;
        }
        drop(found);
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(found.automatic());
    assert_eq!(found.plan.windows.len(), 1);
    found.begin().expect("the attempt is counted");
    let attempts = decode(&std::fs::read(&old_file).unwrap()).unwrap().attempts;
    assert_eq!(attempts, 1);

    let mut config = Config::default();
    config.window.padding = 0;
    let pane = TerminalWindow::session_placeholder(&config, "", Arc::new(NoWake));
    let renderer = renderer(&config);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    let process = ProcessState::with_manual_registry();
    w.share_process_state(process.clone());
    let mut b = Rig {
        home,
        w,
        host: TestHost::default(),
    };
    let _requests = watch(&mut b, None);
    let record = found.plan.windows[0].clone();
    assert!(b.w.restore_plain(&mut b.host, &record));
    assert_eq!(shape(&b.w), before);
    // While the windows open nothing of the new process is recorded: a
    // crash here leaves the old record with its count.
    assert!(!process.window_registry().is_on());
    assert!(old_file.exists());

    process.window_registry().enable(&state).expect("recording");
    b.w.record_window();
    window_restore::finish(found.into_orphans(), process.window_registry());
    assert!(!old_file.exists(), "the old record is gone");
    let doc = b.written();
    assert_ne!(doc.instance, old_id);
    assert!(doc.adopted.is_empty());
    assert_eq!(doc.attempts, 0);
    assert_eq!(doc.windows.len(), 1);
    assert_eq!(panes(&doc.windows[0]).len(), 3);
}

/// The palette offers the windows from last time only while the shell says
/// there are some, and the action is refused otherwise.
#[test]
fn the_action_exists_only_while_there_is_something_to_restore() {
    let (mut r, _) = blank();
    let action = ActionRef::parse("restore_windows").unwrap();
    let listed = |r: &mut Rig| {
        r.run("open_palette");
        let palette = r.w.palette().expect("the palette is open");
        let listed = palette
            .rows()
            .iter()
            .any(|row| row.action.as_str() == "restore_windows");
        r.w.close_palette(&mut r.host, false);
        listed
    };

    assert!(!listed(&mut r), "nothing to restore, no entry");
    assert!(r.w.perform(&mut r.host, &action).is_err());
    assert_eq!(r.host.restores, 0);

    r.w.process.set_restore_available(true);
    assert!(listed(&mut r));
    r.w.perform(&mut r.host, &action)
        .expect("the shell is asked");
    assert_eq!(r.host.restores, 1);

    r.w.process.set_restore_available(false);
    assert!(!listed(&mut r));
    assert!(r.w.perform(&mut r.host, &action).is_err());
    assert_eq!(r.host.restores, 1);
}
