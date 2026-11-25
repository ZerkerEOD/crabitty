//! A window of a layout file: its tabs and splits are there, a pane runs
//! the program the file gives it as the arguments the file lists, and the
//! window says what it shows for a file to be written from it.

use crabitty_config::layout_trust::sha256;
use crabitty_ipc::{ApplyLayout, LayoutSaved, SaveLayout};

use super::*;
use crate::instance::PaneRequest;
use crate::instance::layouts::{Checks, Folders, OpenKind, Planned, admit, saved};
use crate::window_restore;

type Requests = Arc<Mutex<Vec<PaneRequest>>>;

/// A window as the shell builds it before a layout is applied. A pane
/// asked to run a command runs that command, argument by argument, in
/// the window's own home; any other pane runs a `cat`.
fn blank() -> (Rig, Requests) {
    let mut config = Config::default();
    config.window.padding = 0;
    let pane = TerminalWindow::session_placeholder(&config, "", Arc::new(NoWake));
    let renderer = renderer(&config);
    let w = TerminalWindow::new(config, pane, renderer);
    let mut rig = Rig::around(Home::new(), w);
    let requests = Requests::default();
    let seen = requests.clone();
    let shell = rig.home.options("echo ready; exec cat");
    rig.w.set_pane_spawner(Box::new(move |req| {
        seen.lock().unwrap().push(req.clone());
        let mut options = shell.clone();
        options.size = req.size;
        if let Some((program, args)) = req.command.split_first() {
            options.command.program = program.clone();
            options.command.args = args.to_vec();
        }
        if let Some(folder) = &req.working_directory {
            options.command.cwd = Some(folder.clone());
        }
        let prelude = window_restore::notes_prelude(&req.notes);
        let mut pane = Pane::spawn_local_with_prelude(options, Arc::new(NoWake), &prelude)?;
        pane.set_started_with(&req.command);
        Ok(pane)
    }));
    (rig, requests)
}

/// The plan of the layout `text`, written as one of the home's own
/// layouts.
fn planned(home: &Home, text: &str) -> Planned {
    let folders = Folders {
        config: home.0.join("config"),
        state: home.0.join("state"),
        home: home.0.clone(),
    };
    let dir = folders.config.join("layouts");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.toml");
    std::fs::write(&path, text).unwrap();
    let request = ApplyLayout {
        path,
        file_hash: sha256(text.as_bytes()),
        user: true,
    };
    admit(
        &request,
        &Checks {
            folders: &folders,
            profile_exists: &|_| false,
            folder_usable: &|f| f.is_dir(),
        },
    )
    .expect("the layout is admitted")
    .planned(&|_| false)
    .expect("no session is in the way")
}

fn shape(w: &TerminalWindow) -> (Vec<u16>, Option<usize>) {
    let chrome = w.chrome_model();
    let active = w.active_tab();
    (
        chrome.tabs.iter().map(|t| t.panes).collect(),
        chrome.tabs.iter().position(|t| t.id == active),
    )
}

#[test]
fn a_window_of_a_layout_has_its_tabs_and_runs_its_programs_as_argument_lists() {
    let (mut b, requests) = blank();
    let work = b.home.work();
    let script = "echo \"$0 $1\" > ran-here; echo ready; exec cat";
    let text = format!(
        "version = 1\n[[window]]\ncwd = \"{work}\"\n\
         [[window.tab]]\n\
         [[window.tab.pane]]\nrun = [\"/bin/sh\", \"-c\", '{script}', \"one arg\", \"; touch not-run\"]\n\
         [[window.tab.pane]]\nsplit = \"right\"\n\
         [[window.tab]]\nfocus = true\n[[window.tab.pane]]\n"
    );
    let plan = planned(&b.home, &text);
    let placeholder = b.w.focused_pane();
    assert!(b.w.apply_layout(&mut b.host, &plan.windows()[0]));

    let asked = requests.lock().unwrap().clone();
    assert_eq!(asked.len(), 3);
    let command: Vec<&str> = asked[0]
        .command
        .iter()
        .map(|a| a.to_str().unwrap())
        .collect();
    assert_eq!(
        command,
        ["/bin/sh", "-c", script, "one arg", "; touch not-run"]
    );
    assert!(asked[1].command.is_empty());
    assert!(asked[2].command.is_empty());
    for req in &asked {
        assert_eq!(req.working_directory.as_deref(), Some(Path::new(&work)));
        assert!(req.notes.is_empty());
    }
    assert_eq!(shape(&b.w), (vec![2, 1], Some(1)));
    let now = b.w.pane_ids();
    assert!(!now.contains(&placeholder), "the empty pane is gone");
    for pane in &now {
        b.ready(*pane, "ready");
    }
    // The program ran in the pane's folder with its arguments as they
    // are: no shell read the list.
    let ran = Path::new(&work).join("ran-here");
    assert_eq!(
        std::fs::read_to_string(&ran).unwrap(),
        "one arg ; touch not-run\n"
    );
    assert!(!Path::new(&work).join("not-run").exists());

    // The window as a file: no command unless asked, and then the list
    // the pane was started with.
    let quiet = b.w.open_window(false);
    let OpenKind::Panes { panes, session, .. } = &quiet.kind else {
        panic!("a plain window");
    };
    assert_eq!(session, &None);
    assert_eq!(panes.len(), 3);
    assert!(
        panes
            .iter()
            .all(|p| p.started_with.is_none() && p.running.is_none())
    );
    assert!(
        panes
            .iter()
            .all(|p| p.folder.as_deref() == Some(Path::new(&work)))
    );
    let LayoutSaved::Text(plain) = saved(&[quiet], &SaveLayout::default()).unwrap() else {
        panic!("a text");
    };
    assert!(!plain.text.contains("run"), "{}", plain.text);
    assert!(!plain.text.contains("touch"), "{}", plain.text);

    let request = SaveLayout {
        window: None,
        with_commands: true,
    };
    let LayoutSaved::Text(full) = saved(&[b.w.open_window(true)], &request).unwrap() else {
        panic!("a text");
    };
    assert!(full.text.contains("\"one arg\""), "{}", full.text);
    assert_eq!(full.text.matches("run = ").count(), 1, "{}", full.text);
}

#[test]
fn a_folder_that_went_away_keeps_the_program_from_starting() {
    let (mut b, requests) = blank();
    let gone = b.home.0.join("soon-gone");
    std::fs::create_dir_all(&gone).unwrap();
    let text = format!(
        "version = 1\n[[window]]\n[[window.tab]]\n\
         [[window.tab.pane]]\ncwd = \"{}\"\nrun = [\"./tool\"]\n",
        gone.display()
    );
    let plan = planned(&b.home, &text);
    std::fs::remove_dir_all(&gone).unwrap();
    assert!(b.w.apply_layout(&mut b.host, &plan.windows()[0]));
    let asked = requests.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].command.is_empty(),
        "the program is not started elsewhere"
    );
    assert_ne!(asked[0].working_directory.as_deref(), Some(gone.as_path()));
    assert_eq!(asked[0].notes.len(), 2);
    assert!(asked[0].notes[0].starts_with("The folder \""));
    assert_eq!(
        asked[0].notes[1],
        "The program of this pane was not started."
    );
}

#[test]
fn a_window_in_use_and_a_session_s_plan_are_left_alone() {
    let text = "version = 1\n[[window]]\n[[window]]\nsession = \"zq7-applied\"\n";
    // A window with two tabs is in use.
    let cat = String::from("echo ready; exec cat");
    let mut used = Rig::new(&[cat.clone(), cat]);
    used.run("new_tab");
    let plan = planned(&used.home, text);
    assert!(!used.w.apply_layout(&mut used.host, &plan.windows()[0]));
    assert_eq!(used.w.pane_ids().len(), 2);

    // A session's window is not built from panes of this process.
    let (mut b, requests) = blank();
    let plan = planned(&b.home, text);
    assert!(!b.w.apply_layout(&mut b.host, &plan.windows()[1]));
    assert!(requests.lock().unwrap().is_empty());
    assert!(b.w.apply_layout(&mut b.host, &plan.windows()[0]));
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[test]
fn a_window_says_where_the_desktop_last_had_it() {
    let (mut b, _) = blank();
    let plan = planned(&b.home, "version = 1\n[[window]]\n");
    assert!(b.w.apply_layout(&mut b.host, &plan.windows()[0]));
    let place = |w: &TerminalWindow| {
        let open = w.open_window(false);
        (open.workspace, open.monitor)
    };
    // Nobody told where the window is.
    assert_eq!(place(&b.w), (None, None));
    let LayoutSaved::Text(quiet) =
        saved(&[b.w.open_window(false)], &SaveLayout::default()).unwrap()
    else {
        panic!("a text");
    };
    assert!(!quiet.text.contains("workspace"), "{}", quiet.text);
    assert!(!quiet.text.contains("monitor"), "{}", quiet.text);

    // The toolkit tells the monitor, an adapter the workspace: by its
    // number when it has one, else by its name.
    b.w.set_monitor(Some(monitor("DP-1", "A monitor")));
    assert_eq!(place(&b.w), (None, Some("DP-1".to_owned())));
    b.w.set_desktop_place(Some(on_workspace("three", Some(3))));
    assert_eq!(place(&b.w), (Some("3".to_owned()), Some("DP-1".to_owned())));
    b.w.set_desktop_place(Some(on_workspace("notes", None)));
    assert_eq!(
        place(&b.w),
        (Some("notes".to_owned()), Some("DP-1".to_owned()))
    );
    let LayoutSaved::Text(told) = saved(&[b.w.open_window(false)], &SaveLayout::default()).unwrap()
    else {
        panic!("a text");
    };
    assert!(
        told.text.contains("workspace = \"notes\"\n"),
        "{}",
        told.text
    );
    assert!(told.text.contains("monitor = \"DP-1\"\n"), "{}", told.text);

    // A name that is not a plain one was never kept.
    b.w.set_desktop_place(Some(on_workspace("two words", None)));
    b.w.set_monitor(Some(monitor("DP 1", "")));
    assert_eq!(place(&b.w), (None, None));

    // The adapter is gone: the last workspace goes with it.
    b.w.set_monitor(Some(monitor("DP-1", "")));
    b.w.set_desktop_place(Some(on_workspace("3", Some(3))));
    b.w.set_desktop_place(None);
    assert_eq!(place(&b.w), (None, Some("DP-1".to_owned())));
}
