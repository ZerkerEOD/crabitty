//! Windows that come back at the next start, and a desktop that puts them
//! back where they were: the parent side of the `restore` and `placement`
//! scenarios.
//!
//! A test is a chain of child runs against one scratch directory: the
//! first run builds windows and ends as a crash does, the later runs start
//! with what it left in the private state folder. The record files of the
//! first run are kept aside and put back before every run that needs them
//! untouched, so each case starts from the same crash. A later run that
//! ends by quitting leaves a second set, kept aside the same way, for the
//! cases that start after a quit.
//!
//! Every check of a chain is collected and reported at its end: one run of
//! the test shows every case that fails, not only the first.
//!
//! Nothing leaves the scratch directory. The child has its home, its XDG
//! folders and its runtime folder there; under cage the compositor's own
//! runtime folder is there too. The pretend Hyprland of the `placement`
//! scenario binds its sockets inside the child's runtime folder and
//! refuses any other.

use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crabitty_brand::{BINARY_NAME, DIR_NAME};
use crabitty_core::window_registry::{
    Document, WindowKind, WindowRecord, WindowState, decode, encode,
};
use crabitty_core::window_restore::{
    OFFER_BODY, OFFER_DISCARD, OFFER_FAILED, OFFER_NEVER_CRASH, OFFER_NEVER_QUIT,
    crash_offer_title, offer_title,
};

use super::{
    CAGE, Command, Run, XVFB, check_common, run_child_in, scratch, skip_unless, wayland_env,
    x11_env,
};

/// The folders the panes of the first run are sent to.
const SEED: [&str; 5] = ["a", "b", "c", "d", "e"];

/// What the first run of `restore` leaves: a window with two panes side
/// by side and a window with two tabs.
const TWO: [&str; 2] = ["a|b", "c / d"];

/// What the first run of `placement` leaves: one more window.
const THREE: [&str; 3] = ["a|b", "c / d", "e"];

/// The sentence of the summary for one window that is not where it was.
const ONE_NOT_PLACED: &str = "One window could not be put back where it was.";

/// Every value the child reported under `key`.
fn values(run: &Run, key: &str) -> Vec<String> {
    let prefix = format!("smoke {key} ");
    run.stdout
        .lines()
        .filter_map(|l| {
            let l = format!("{l} ");
            let at = l.find(&prefix)?;
            Some(l[at + prefix.len()..].trim_end().to_owned())
        })
        .collect()
}

/// The value of `key=` in a reported line: up to the next space, or the
/// rest of the line for `desc` (a description holds spaces).
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("{key}=");
    let at = if line.starts_with(&marker) {
        0
    } else {
        line.find(&format!(" {marker}"))? + 1
    };
    let rest = &line[at + marker.len()..];
    if key == "desc" {
        Some(rest)
    } else {
        Some(rest.split(' ').next().unwrap_or(rest))
    }
}

/// The windows a run reported, as `(description, maximised)`, in the
/// order of the descriptions.
fn windows(run: &Run) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = values(run, "window")
        .iter()
        .filter_map(|l| {
            Some((
                field(l, "desc")?.to_owned(),
                field(l, "maximized")? == "true",
            ))
        })
        .collect();
    out.sort();
    out
}

/// The sentences over the windows' terminals, `none` left out.
fn banners(run: &Run) -> Vec<String> {
    values(run, "banner")
        .iter()
        .filter_map(|l| l.split_once("] ").map(|(_, text)| text.to_owned()))
        .filter(|text| text != "none")
        .collect()
}

/// A dispatch call the pretend desktop was sent.
#[derive(Debug)]
struct Call {
    /// `address:0x...`, as the call names its window.
    window: String,
    /// The call without its window: `move workspace=3 follow=false`.
    text: String,
}

/// The dispatch calls of a run, in the order they were sent.
fn calls(run: &Run) -> Vec<Call> {
    values(run, "hypr_request")
        .iter()
        .filter_map(|l| {
            let (_, request) = l.split_once(' ')?;
            let call = request.strip_prefix("/dispatch ")?;
            let (name, rest) = call.split_once("({")?;
            let body = rest.trim_end().strip_suffix("})")?;
            let mut window = String::new();
            let mut text = name.trim().rsplit('.').next()?.to_owned();
            for part in body.split(',') {
                let (k, v) = part.split_once('=')?;
                let (k, v) = (k.trim(), v.trim().trim_matches('"'));
                if k == "window" {
                    window = v.to_owned();
                } else {
                    text.push_str(&format!(" {k}={v}"));
                }
            }
            Some(Call { window, text })
        })
        .collect()
}

/// The windows of the pretend desktop at the end of a run: description to
/// the reported line.
fn desk_windows(run: &Run) -> BTreeMap<String, String> {
    values(run, "hypr_window")
        .into_iter()
        .filter_map(|l| Some((field(&l, "desc")?.to_owned(), l)))
        .collect()
}

/// A record file: its name without the ending, its bytes, and what it
/// holds when it can be read.
struct Rec {
    name: String,
    bytes: Vec<u8>,
    doc: Option<Document>,
}

/// A chain of child runs against one scratch directory.
struct Chain {
    name: &'static str,
    dir: PathBuf,
    /// The work folders, as the system names them.
    work: PathBuf,
    wrapper: &'static [&'static str],
    env: Vec<(&'static str, String)>,
    cage: bool,
    /// The run the checks are about.
    label: String,
    failures: Vec<String>,
}

impl Chain {
    fn new(name: &'static str, scenario: &'static str, wayland: bool) -> Self {
        let dir = scratch(name);
        let work = dir.join("work");
        for folder in SEED {
            std::fs::create_dir_all(work.join(folder)).expect("work folder");
        }
        let work = std::fs::canonicalize(&work).expect("work folder");
        let (wrapper, mut env) = if wayland {
            (CAGE, wayland_env())
        } else {
            (XVFB, x11_env())
        };
        env.push(("SMOKE_SCENARIO", scenario.into()));
        env.push(("SMOKE_WORK", work.display().to_string()));
        if scenario == "placement" {
            env.push(("XDG_CURRENT_DESKTOP", "Hyprland".into()));
            env.push(("HYPRLAND_INSTANCE_SIGNATURE", "t1".into()));
        } else {
            env.push(("XDG_CURRENT_DESKTOP", "smoke".into()));
        }
        Self {
            name,
            dir,
            work,
            wrapper,
            env,
            cage: wayland,
            label: String::new(),
            failures: Vec::new(),
        }
    }

    /// Writes the user's configuration file for the next run, with
    /// `restore.after_crash` and `restore.after_quit`.
    fn config(&self, after_crash: &str, after_quit: &str, placement: Option<&str>) {
        let folder = self.dir.join("config").join(DIR_NAME);
        std::fs::create_dir_all(&folder).expect("config folder");
        let mut text = format!(
            "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n\n[restore]\nafter_crash = \"{after_crash}\"\n\
             after_quit = \"{after_quit}\"\n"
        );
        if let Some(p) = placement {
            text.push_str(&format!("placement = \"{p}\"\n"));
        }
        std::fs::write(folder.join("config.toml"), text).expect("config file");
    }

    /// Writes the configuration of the kept-text chain: windows come back
    /// at a start, with the text of their panes.
    fn config_kept(&self) {
        let folder = self.dir.join("config").join(DIR_NAME);
        std::fs::create_dir_all(&folder).expect("config folder");
        let text = "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n\n[restore]\nafter_crash = \"restore\"\npersist_scrollback = true\n";
        std::fs::write(folder.join("config.toml"), text).expect("config file");
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.dir.join("config").join(DIR_NAME).join("config.toml"))
            .unwrap_or_default()
    }

    /// One run of the child, and no process of it left afterwards.
    fn run(&mut self, what: &str, step: &str, more: &[(&'static str, &str)]) -> Run {
        what.clone_into(&mut self.label);
        println!("=== {} / {what}", self.name);
        let mut env = self.env.clone();
        env.push(("SMOKE_STEP", step.into()));
        for (k, v) in more {
            env.push((k, (*v).to_owned()));
        }
        let cage = self.cage;
        let run = run_child_in(
            &self.dir,
            &format!("{}-{what}", self.name),
            self.wrapper,
            &env,
            &|dir| {
                if !cage {
                    return Vec::new();
                }
                // The compositor's own sockets: in the scratch directory
                // too, not in the runtime folder of whoever runs the test.
                let own = dir.join("cage");
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(&own)
                    .expect("the compositor's runtime folder");
                vec![("XDG_RUNTIME_DIR", own.display().to_string())]
            },
        );
        self.settle();
        run
    }

    /// The processes that are in a folder of the scratch directory.
    fn inside(&self) -> Vec<(u32, String)> {
        let Ok(root) = std::fs::canonicalize(&self.dir) else {
            return Vec::new();
        };
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|e| {
                let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                let cwd = std::fs::read_link(e.path().join("cwd")).ok()?;
                cwd.starts_with(&root).then(|| {
                    let cmd = std::fs::read(e.path().join("cmdline"))
                        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
                        .unwrap_or_default();
                    (pid, cmd.trim_end().to_owned())
                })
            })
            .collect()
    }

    /// Waits until the programs of the run's panes are gone (they end
    /// when their terminal does, a moment after the child), so that the
    /// next run finds no record held and no process walk sees them.
    fn settle(&self) {
        let limit = Instant::now() + Duration::from_secs(20);
        loop {
            let left = self.inside();
            if left.is_empty() {
                return;
            }
            if Instant::now() > limit {
                for (pid, cmd) in left {
                    println!(
                        "NOTE: {}: process {pid} ({cmd}) outlived its run and was ended",
                        self.label
                    );
                    let _ = Command::new("kill")
                        .args(["-KILL", &pid.to_string()])
                        .status();
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn fail(&mut self, what: impl std::fmt::Display) {
        let line = format!("{} / {}: {what}", self.name, self.label);
        println!("FAILED CHECK: {line}");
        self.failures.push(line);
    }

    fn check(&mut self, ok: bool, what: impl std::fmt::Display) {
        if !ok {
            self.fail(what);
        }
    }

    fn same<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, got: &T, want: &T) {
        if got != want {
            self.fail(format!("{what}: got {got:?}, expected {want:?}"));
        }
    }

    /// The child reported `want` under `key`.
    fn line(&mut self, run: &Run, key: &str, want: &str) {
        let got = run.line(key);
        if got.as_deref() != Some(want) {
            self.fail(format!("`{key}`: got {got:?}, expected {want:?}"));
        }
    }

    /// The checks every finished run passes, as a collected failure.
    fn common(&mut self, run: &Run) {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_common(run)));
        if let Err(e) = caught {
            let text = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_else(|| "a check failed".to_owned());
            self.fail(text);
        }
    }

    // -------------------------------------------------------- the records

    fn registry(&self) -> PathBuf {
        self.dir.join("state").join(DIR_NAME).join("windows")
    }

    fn records(&self) -> Vec<Rec> {
        let Ok(dir) = std::fs::read_dir(self.registry()) else {
            return Vec::new();
        };
        let mut out: Vec<Rec> = dir
            .flatten()
            .filter_map(|e| {
                let file = e.file_name().to_string_lossy().into_owned();
                let name = file.strip_suffix(".reg")?.to_owned();
                let bytes = std::fs::read(e.path()).ok()?;
                let doc = decode(&bytes).ok();
                Some(Rec { name, bytes, doc })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// A folder as the checks name it: `a` for a work folder, `~` for the
    /// home folder.
    fn folder_name(&self, folder: &str) -> String {
        let folder = Path::new(folder);
        let home = std::fs::canonicalize(self.dir.join("home")).unwrap_or_default();
        if folder == home {
            "~".to_owned()
        } else if let Ok(rest) = folder.strip_prefix(&self.work) {
            rest.display().to_string()
        } else {
            folder.display().to_string()
        }
    }

    /// A recorded window as the checks name it: its tabs joined by ` / `,
    /// the panes of a tab by `,`, each pane named by its recorded folder.
    fn text(&self, w: &WindowRecord) -> String {
        match &w.kind {
            WindowKind::Plain { layout, panes, .. } => layout
                .tabs
                .iter()
                .map(|tab| {
                    tab.root
                        .panes()
                        .iter()
                        .map(|id| {
                            panes
                                .iter()
                                .find(|p| p.pane == id.0)
                                .and_then(|p| p.folder.as_deref())
                                .map_or_else(|| "?".to_owned(), |f| self.folder_name(f))
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .collect::<Vec<_>>()
                .join(" / "),
            _ => "not a plain window".to_owned(),
        }
    }

    fn texts(&self, doc: &Document) -> Vec<String> {
        let mut out: Vec<String> = doc.windows.iter().map(|w| self.text(w)).collect();
        out.sort();
        out
    }

    /// Keeps the record files of the state folder aside as the set
    /// `name`.
    fn keep(&self, name: &str) {
        let kept = self.dir.join(name);
        let _ = std::fs::remove_dir_all(&kept);
        std::fs::create_dir_all(&kept).expect("the folder for the kept records");
        if let Ok(dir) = std::fs::read_dir(self.registry()) {
            for e in dir.flatten() {
                std::fs::copy(e.path(), kept.join(e.file_name())).expect("keep a record");
            }
        }
    }

    /// Makes the state folder what the first run left: its record files
    /// and nothing else.
    fn put_back(&self) {
        self.put_back_set("kept");
    }

    /// Makes the state folder hold the kept set `name` and nothing else.
    fn put_back_set(&self, name: &str) {
        let registry = self.registry();
        let _ = std::fs::remove_dir_all(&registry);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&registry)
            .expect("the records' folder");
        let _ = std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o700));
        if let Ok(dir) = std::fs::read_dir(self.dir.join(name)) {
            for e in dir.flatten() {
                std::fs::copy(e.path(), registry.join(e.file_name())).expect("put a record back");
            }
        }
    }

    /// Changes one kept record of the first run and writes it again.
    fn edit(&mut self, name: &str, change: &dyn Fn(&Self, &mut WindowRecord)) {
        let path = self.registry().join(format!("{name}.reg"));
        let doc = std::fs::read(&path).ok().and_then(|b| decode(&b).ok());
        let Some(mut doc) = doc else {
            self.fail("the record to change cannot be read");
            return;
        };
        for w in &mut doc.windows {
            change(self, w);
        }
        match encode(&doc) {
            Ok(bytes) => std::fs::write(&path, bytes).expect("write the changed record"),
            Err(e) => self.fail(format!("the changed record cannot be written: {e:?}")),
        }
    }

    /// Rewrites the record `name` as one whose restore was tried `n` times.
    fn set_attempts(&mut self, name: &str, n: u32) {
        let path = self.registry().join(format!("{name}.reg"));
        let doc = std::fs::read(&path).ok().and_then(|b| decode(&b).ok());
        let Some(mut doc) = doc else {
            self.fail("the record to change cannot be read");
            return;
        };
        doc.attempts = n;
        match encode(&doc) {
            Ok(bytes) => std::fs::write(&path, bytes).expect("write the changed record"),
            Err(e) => self.fail(format!("the changed record cannot be written: {e:?}")),
        }
    }

    /// One line per record file, for the log.
    fn show_records(&self, when: &str) {
        let recs = self.records();
        println!("RECORDS {when}: {} file(s)", recs.len());
        for r in recs {
            match &r.doc {
                Some(d) => {
                    for w in &d.windows {
                        println!(
                            "RECORDS {when}: {} attempts={} state={:?} desktop={:?} \
                             workspace={:?} floating={:?} position={:?} size={:?} desc={}",
                            r.name,
                            d.attempts,
                            w.state,
                            w.desktop,
                            w.workspace.as_ref().map(|ws| (&ws.name, ws.number)),
                            w.floating,
                            w.position,
                            w.pixel_size,
                            self.text(w)
                        );
                    }
                    if d.windows.is_empty() {
                        println!(
                            "RECORDS {when}: {} attempts={} no window",
                            r.name, d.attempts
                        );
                    }
                }
                None => println!("RECORDS {when}: {} unreadable", r.name),
            }
        }
    }

    /// The end of the chain: the scratch directory goes, and every check
    /// that failed is reported.
    fn finish(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        assert!(
            self.failures.is_empty(),
            "{} check(s) failed:\n{}",
            self.failures.len(),
            self.failures.join("\n")
        );
    }
}

// ------------------------------------------------------------- the cases

/// The first run: builds the windows and ends as a crash does. Returns
/// the name of the record it left.
fn seed(c: &mut Chain, want: &[&str], more: &[(&'static str, &str)]) -> Option<String> {
    let run = c.run("seed", "seed", more);
    c.check(run.line("first_frame").is_some(), "a first frame was drawn");
    for (key, want) in [
        ("prompt", "true"),
        ("recording", "true"),
        ("seed_split", "ok panes=2"),
        ("seed_tab", "ok tabs=2"),
        ("seed_layout", "true"),
        ("seed_folders", "true"),
        ("seed_sleep", "true"),
        ("record_ready", "true"),
        ("crash", "now"),
    ] {
        c.line(&run, key, want);
    }
    c.check(
        run.line("exiting").is_none(),
        "the first run ended without a goodbye",
    );
    let mut live: Vec<String> = windows(&run).into_iter().map(|(desc, _)| desc).collect();
    live.sort();
    c.same("the windows of the first run", &live, &owned(want));
    c.show_records("after the crash");
    let recs = c.records();
    c.same("record files after the crash", &recs.len(), &1);
    let rec = recs.into_iter().next()?;
    let Some(doc) = &rec.doc else {
        c.fail("the record of the first run cannot be read");
        return None;
    };
    let recorded: Vec<String> = want.iter().map(|w| w.replace('|', ",")).collect();
    c.same("the windows in the record", &c.texts(doc), &recorded);
    c.same("the record's attempts", &doc.attempts, &0);
    c.same("the record has the mark of a quit", &doc.quit, &false);
    // The first run had a program in one pane; the record holds folders
    // and names no program.
    let programs = doc
        .windows
        .iter()
        .filter_map(|w| match &w.kind {
            WindowKind::Plain { panes, .. } => Some(panes),
            _ => None,
        })
        .flatten()
        .filter(|p| p.custom_program)
        .count();
    c.same("panes recorded as started with a command", &programs, &0);
    c.check(
        !rec.bytes.windows(5).any(|w| w == b"sleep"),
        "the record does not name the program that ran in a pane",
    );
    c.keep("kept");
    Some(rec.name)
}

fn owned(texts: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = texts.iter().map(|t| (*t).to_owned()).collect();
    out.sort();
    out
}

/// The windows of the first run are back: as many, with their tabs,
/// splits and folders, and no pane runs anything but the profile shell.
fn came_back(c: &mut Chain, run: &Run, want: &[&str], panes: usize) {
    c.common(run);
    c.line(run, "restore_finished", "true");
    c.line(run, "prompts", "true");
    let live: Vec<String> = windows(run).into_iter().map(|(desc, _)| desc).collect();
    c.same("the windows that came back", &live, &owned(want));
    nothing_but_shells(c, run, panes);
}

/// The process walk of a run: one profile shell per pane below the child
/// and nothing else, however deep.
fn nothing_but_shells(c: &mut Chain, run: &Run, panes: usize) {
    let r1 = run.line("r1").unwrap_or_default();
    let want =
        format!("panes={panes} descendants={panes} strangers=0 grandchildren=0 not_shell=0 shell=");
    c.check(
        r1.starts_with(&want),
        format!("the processes below the child: got {r1:?}, expected {want:?}"),
    );
    let procs = values(run, "proc");
    c.same("processes the walk listed", &procs.len(), &panes);
    let sleeping = procs.iter().filter(|l| l.contains("sleep")).count();
    c.same("processes named sleep below the child", &sleeping, &0);
}

fn no_summary(c: &mut Chain, run: &Run) {
    c.same("sentences over the windows", &banners(run), &Vec::new());
}

/// A run that asks first: the question is on screen with `title`, and
/// until it is answered there is the one window the run started with and
/// the record of the first run is as it was.
fn asked(c: &mut Chain, run: &Run, title: &str) {
    c.line(run, "offer_shown", "true");
    let text = run.line("offer_text").unwrap_or_default();
    c.check(
        text.contains(title),
        format!("the question begins {title:?}: {text:?}"),
    );
    c.check(
        text.contains(OFFER_BODY),
        format!("the question says what comes back: {text:?}"),
    );
    let alone = "windows=1 tabs=1 panes=1 old_records=1 old_attempts=0";
    c.line(run, "at_offer", alone);
    c.line(
        run,
        "before_answer",
        &format!("{alone} own_record=true bar=true"),
    );
    let answer = run.line("answer").unwrap_or_default();
    c.check(
        answer.ends_with("found=true"),
        format!("the button to answer with: {answer:?}"),
    );
}

/// Removes the records that are not the first run's, with a line in the
/// log for each, and returns how many there were.
fn drop_strays(c: &Chain, seeded: &str) -> usize {
    let mut n = 0;
    for r in c.records() {
        if r.name != seeded {
            n += 1;
            println!(
                "NOTE: {}: a record of the run itself was left; removed",
                c.label
            );
            for ending in ["reg", "lock"] {
                let _ = std::fs::remove_file(c.registry().join(format!("{}.{ending}", r.name)));
            }
        }
    }
    n
}

/// The configuration file says `key = "value"` on a line of its own.
fn says(c: &mut Chain, key: &str, value: &str) {
    let text = c.config_text();
    let line = format!("{key} = \"{value}\"");
    c.check(
        text.lines().any(|l| l.trim() == line),
        format!("the configuration file says {line}: {text:?}"),
    );
}

fn restore_chain(name: &'static str, wayland: bool) {
    let mut c = Chain::new(name, "restore", wayland);
    let crash_title = crash_offer_title(2);
    let quit_title = offer_title(2);

    // 1. The defaults: windows, a split, tabs, folders, a program; a
    //    crash.
    c.config("restore", "ask", None);
    let Some(seeded) = seed(&mut c, &TWO, &[]) else {
        c.fail("no record after the first run: nothing else can be checked");
        c.finish();
        return;
    };

    // 2. After a crash `ask`, answered "Not now": nothing comes back, the
    //    record stays.
    c.config("ask", "ask", None);
    let run = c.run("ask-later", "ask", &[("SMOKE_ANSWER", "later")]);
    c.common(&run);
    asked(&mut c, &run, &crash_title);
    c.line(&run, "offer_gone", "true");
    c.line(&run, "setting", "Ask Ask");
    c.line(&run, "glue_records", "true");
    c.line(
        &run,
        "after_answer",
        "windows=1 tabs=1 panes=1 old_records=1 old_attempts=0 recording=true bar=false",
    );
    c.show_records("after \"Not now\"");
    let strays = drop_strays(&c, &seeded);
    println!(
        "OBSERVED: {name}: records of the asking run left after it closed its window: {strays}"
    );
    let kept = c.records();
    let intact = kept.len() == 1
        && kept[0].name == seeded
        && kept[0]
            .doc
            .as_ref()
            .is_some_and(|d| d.attempts == 0 && c.texts(d) == owned(&["a,b", "c / d"]));
    c.check(
        intact,
        "\"Not now\" keeps the record of the first run as it was",
    );
    if !intact {
        c.put_back();
    }

    // 3. After a crash `ask`, answered "Restore", on the record "Not now"
    //    kept.
    let before: BTreeMap<String, String> = c
        .records()
        .iter()
        .filter_map(|r| r.doc.as_ref())
        .flat_map(|d| d.windows.iter())
        .map(|w| (c.text(w), format!("{}x{}", w.cols, w.rows)))
        .collect();
    let run = c.run("ask-restore", "ask", &[("SMOKE_ANSWER", "restore")]);
    asked(&mut c, &run, &crash_title);
    came_back(&mut c, &run, &TWO, 4);
    no_summary(&mut c, &run);
    let after: BTreeMap<String, String> = values(&run, "record")
        .iter()
        .filter_map(|l| Some((field(l, "desc")?.to_owned(), field(l, "grid")?.to_owned())))
        .collect();
    if wayland {
        println!(
            "SKIPPED: {name}: window sizes: cage gives every window the whole screen, so a \
             recorded size cannot come back here (recorded {before:?}, now {after:?})"
        );
    } else {
        c.same(
            "the size in cells of each window that came back",
            &after,
            &before,
        );
    }

    // 4. After a crash `ask`, answered with the third button: the key for
    //    a crash is off, the other is as it was, the record goes and the
    //    open windows are still recorded.
    c.put_back();
    c.config("ask", "ask", None);
    let run = c.run("ask-never", "ask", &[("SMOKE_ANSWER", "never")]);
    c.common(&run);
    asked(&mut c, &run, &crash_title);
    c.line(&run, "answer", &format!("{OFFER_NEVER_CRASH:?} found=true"));
    c.line(&run, "records_gone", "true");
    c.line(&run, "setting", "Off Ask");
    c.line(&run, "glue_records", "true");
    c.line(
        &run,
        "after_answer",
        "windows=1 tabs=1 panes=1 old_records=0 old_attempts=0 recording=true bar=false",
    );
    says(&mut c, "after_crash", "off");
    says(&mut c, "after_quit", "ask");
    c.same(
        "record files after the third button",
        &c.records().len(),
        &0,
    );

    // 5. After a crash `off`, after a quit `ask`: nothing comes back, the
    //    record of the crash goes, the open windows are recorded.
    c.put_back();
    c.config("off", "ask", None);
    let run = c.run("crash-off", "off", &[]);
    c.common(&run);
    c.line(&run, "prompt", "true");
    c.line(&run, "records_gone", "true");
    c.line(
        &run,
        "after",
        "windows=1 tabs=1 panes=1 recording=true bar=false",
    );
    c.same(
        "record files after a start with the key for a crash off",
        &c.records().len(),
        &0,
    );

    // 6. Both keys `off`: nothing comes back and no record is kept.
    c.put_back();
    c.config("off", "off", None);
    let run = c.run("off", "off", &[]);
    c.common(&run);
    c.line(&run, "prompt", "true");
    c.line(&run, "records_gone", "true");
    c.line(
        &run,
        "after",
        "windows=1 tabs=1 panes=1 recording=false bar=false",
    );
    c.same(
        "record files after a start with both keys off",
        &c.records().len(),
        &0,
    );

    // 7. The defaults after a crash: the windows come back without a
    //    question; a window recorded as maximised comes back maximised.
    //    The run then quits, which keeps its windows with the mark.
    c.put_back();
    c.config("restore", "ask", None);
    let states: Vec<WindowState> = c
        .records()
        .iter()
        .filter_map(|r| r.doc.as_ref())
        .flat_map(|d| d.windows.iter().map(|w| w.state))
        .collect();
    let tell = !wayland && states.iter().all(|s| *s == WindowState::Normal);
    if tell {
        c.label = "always".to_owned();
        // One window is recorded as maximised, the other with a size no
        // window starts with.
        c.edit(&seeded, &|c, w| {
            if c.text(w) == "c / d" {
                w.state = WindowState::Maximized;
            } else {
                w.cols = 100;
                w.rows = 30;
                if let WindowKind::Plain { layout, .. } = &mut w.kind {
                    layout.cols = 100;
                    layout.rows = 30;
                }
            }
        });
    }
    let run = c.run("always", "check", &[("SMOKE_LEAVE", "quit")]);
    came_back(&mut c, &run, &TWO, 4);
    no_summary(&mut c, &run);
    c.line(&run, "exiting", "quit");
    if tell {
        c.same(
            "the window recorded as maximised is maximised, the other is not",
            &windows(&run),
            &vec![("a|b".to_owned(), false), ("c / d".to_owned(), true)],
        );
        let grid = values(&run, "record")
            .iter()
            .find(|l| field(l, "desc") == Some("a,b"))
            .and_then(|l| field(l, "grid").map(str::to_owned));
        c.same(
            "the size in cells of the window recorded with 100 by 30",
            &grid.as_deref(),
            &Some("100x30"),
        );
    } else if wayland {
        println!(
            "SKIPPED: {name}: maximised windows: cage shows every window maximised, so a \
             maximised record cannot be told from any other here (recorded states: {states:?}, \
             windows: {:?})",
            windows(&run)
        );
    } else {
        println!(
            "SKIPPED: {name}: maximised windows: the first run's record already has a state \
             other than normal ({states:?}), so this display cannot tell"
        );
    }
    c.show_records("after the restore and the quit");
    let quit = c.records();
    let marked = quit.len() == 1
        && quit[0]
            .doc
            .as_ref()
            .is_some_and(|d| d.quit && d.attempts == 0 && c.texts(d) == owned(&["a,b", "c / d"]));
    c.check(
        marked,
        "the quit keeps the two windows in one record with the mark of a quit",
    );
    c.keep("quit");

    // 8. A record whose restore was tried twice does not come back on
    //    its own, whatever the setting: it is offered, and the question
    //    says why.
    c.put_back();
    c.set_attempts(&seeded, 2);
    let run = c.run("tried-twice", "ask", &[("SMOKE_ANSWER", "restore")]);
    c.line(&run, "offer_shown", "true");
    let text = run.line("offer_text").unwrap_or_default();
    c.check(
        text.contains(OFFER_FAILED),
        format!("the question says the last two attempts failed: {text:?}"),
    );
    c.line(
        &run,
        "before_answer",
        "windows=1 tabs=1 panes=1 old_records=1 old_attempts=2 own_record=true bar=true",
    );
    came_back(&mut c, &run, &TWO, 4);

    // 8a. The same question answered with the third button: the key for a
    //     crash restores, so the button turns nothing off and says so; the
    //     record goes and both keys are as they were.
    c.put_back();
    c.config("restore", "ask", None);
    c.set_attempts(&seeded, 2);
    let run = c.run("tried-twice-discard", "ask", &[("SMOKE_ANSWER", "never")]);
    c.common(&run);
    c.line(&run, "offer_shown", "true");
    let text = run.line("offer_text").unwrap_or_default();
    c.check(
        text.contains(OFFER_FAILED),
        format!("the question says the last two attempts failed: {text:?}"),
    );
    c.line(
        &run,
        "before_answer",
        "windows=1 tabs=1 panes=1 old_records=1 old_attempts=2 own_record=true bar=true",
    );
    c.line(&run, "answer", &format!("{OFFER_DISCARD:?} found=true"));
    c.line(&run, "records_gone", "true");
    c.line(&run, "setting", "Restore Ask");
    c.line(&run, "glue_records", "true");
    c.line(
        &run,
        "after_answer",
        "windows=1 tabs=1 panes=1 old_records=0 old_attempts=0 recording=true bar=false",
    );
    says(&mut c, "after_crash", "restore");
    says(&mut c, "after_quit", "ask");
    c.same(
        "record files after discarding the windows",
        &c.records().len(),
        &0,
    );

    // 9. A pane whose folder is gone starts in the home folder and says so.
    c.put_back();
    let _ = std::fs::remove_dir_all(c.work.join("d"));
    let run = c.run("folder-gone", "check", &[]);
    came_back(&mut c, &run, &["a|b", "c / ~"], 4);
    let notes = values(&run, "pane_note");
    c.same("panes that say their folder is gone", &notes.len(), &1);
    let bare: String = notes
        .concat()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    c.check(
        bare.starts_with("[~]")
            && bare.contains("work/d")
            && bare.contains("nolongerexistsorcannotbereached.Thispanestartedinyourhomefolder."),
        format!("the pane says which folder is gone and where it started: {notes:?}"),
    );
    println!(
        "OBSERVED: {name}: sentences over the windows when a folder is gone: {:?}",
        banners(&run)
    );
    std::fs::create_dir_all(c.work.join("d")).expect("work folder");

    if !marked {
        c.fail("no record of a quit: the cases after a quit cannot be checked");
        c.finish();
        return;
    }

    // 10. The defaults after a quit: the question asks, as for any record
    //     of a quit, and "Not now" keeps the record.
    c.put_back_set("quit");
    c.config("restore", "ask", None);
    let run = c.run("quit-ask", "ask", &[("SMOKE_ANSWER", "later")]);
    c.common(&run);
    asked(&mut c, &run, &quit_title);
    let text = run.line("offer_text").unwrap_or_default();
    c.check(
        !text.contains(&crash_title),
        format!("the question does not speak of a crash: {text:?}"),
    );
    c.line(&run, "offer_gone", "true");
    c.line(&run, "setting", "Restore Ask");

    // 11. After a quit `restore`: the windows come back without a
    //     question.
    c.put_back_set("quit");
    c.config("ask", "restore", None);
    let run = c.run("quit-restore", "check", &[]);
    came_back(&mut c, &run, &TWO, 4);
    no_summary(&mut c, &run);
    c.check(
        run.line("offer_shown").is_none(),
        "no question after a quit with its key on restore",
    );

    // 12. After a quit `off`: nothing comes back, the record goes, the
    //     open windows are recorded.
    c.put_back_set("quit");
    c.config("restore", "off", None);
    let run = c.run("quit-off", "off", &[]);
    c.common(&run);
    c.line(&run, "records_gone", "true");
    c.line(
        &run,
        "after",
        "windows=1 tabs=1 panes=1 recording=true bar=false",
    );
    c.same(
        "record files after a start with the key for a quit off",
        &c.records().len(),
        &0,
    );

    // 13. The third button of the question after a quit turns the key
    //     for a quit off and leaves the key for a crash alone.
    c.put_back_set("quit");
    c.config("restore", "ask", None);
    let run = c.run("quit-never", "ask", &[("SMOKE_ANSWER", "never")]);
    c.common(&run);
    asked(&mut c, &run, &quit_title);
    c.line(&run, "answer", &format!("{OFFER_NEVER_QUIT:?} found=true"));
    c.line(&run, "records_gone", "true");
    c.line(&run, "setting", "Restore Off");
    says(&mut c, "after_crash", "restore");
    says(&mut c, "after_quit", "off");

    c.finish();
}

/// What the pretend desktop was asked for each window, by description.
fn asked_of_desk(run: &Run) -> BTreeMap<String, Vec<String>> {
    let sent = calls(run);
    desk_windows(run)
        .into_iter()
        .map(|(desc, line)| {
            let address = field(&line, "address").unwrap_or_default();
            let window = format!("address:{address}");
            let mine = sent
                .iter()
                .filter(|call| call.window == window)
                .map(|call| call.text.clone())
                .collect();
            (desc, mine)
        })
        .collect()
}

fn placement_chain(name: &'static str, wayland: bool) {
    let mut c = Chain::new(name, "placement", wayland);

    // The first run: three windows, arranged by the user on the desktop.
    c.config("restore", "ask", Some("full"));
    let Some(seeded) = seed(&mut c, &THREE, &[("SMOKE_HYPR", "ok")]) else {
        c.fail("no record after the first run: nothing else can be checked");
        c.finish();
        return;
    };
    // What the user arranged is in the record.
    c.label = "seed".to_owned();
    let doc = c.records().into_iter().next().and_then(|r| r.doc);
    let mut normal = true;
    if let Some(doc) = &doc {
        for w in &doc.windows {
            let got = format!(
                "desktop={:?} workspace={:?} floating={:?} position={:?} size={:?}",
                w.desktop,
                w.workspace.as_ref().and_then(|ws| ws.number),
                w.floating,
                w.position,
                w.pixel_size
            );
            let want = match c.text(w).as_str() {
                "a,b" => "desktop=Some(Hyprland) workspace=Some(3) floating=Some(false) ",
                "c / d" => {
                    normal = w.state == WindowState::Normal;
                    "desktop=Some(Hyprland) workspace=Some(2) floating=Some(true) \
                     position=Some((120, 90)) size=Some((800, 500))"
                }
                _ => "desktop=Some(Hyprland) workspace=Some(1) floating=Some(false) ",
            };
            c.check(
                got.starts_with(want),
                format!(
                    "the record of `{}`: got {got:?}, expected {want:?}",
                    c.text(w)
                ),
            );
        }
    }
    if !normal {
        // A floating window is given its place and size only when its
        // record is of a window in the normal state.
        println!(
            "NOTE: {name}: this display shows every window maximised, so the record of the \
             floating window says maximised; the test sets it to normal before the later runs"
        );
        c.edit(&seeded, &|c, w| {
            if c.text(w) == "c / d" {
                w.state = WindowState::Normal;
            }
        });
        c.keep("kept");
    }

    // The desktop obeys: every window is put where its record says.
    let run = c.run("obeys", "check", &[("SMOKE_HYPR", "ok")]);
    c.line(&run, "hypr_install", "ok");
    came_back(&mut c, &run, &THREE, 5);
    no_summary(&mut c, &run);
    let asked = asked_of_desk(&run);
    // A window opened once the desktop's adapter runs gets its workspace
    // from a rule before it shows and is not moved; only the first
    // window, on screen before the adapter started, can be moved after.
    let moved: Vec<&String> = asked
        .iter()
        .filter(|(_, sent)| sent.iter().any(|t| t.starts_with("move workspace=")))
        .map(|(desc, _)| desc)
        .collect();
    c.check(
        moved.len() <= 1,
        format!("windows moved after they showed: {moved:?} (asked: {asked:?})"),
    );
    let floating = asked.get("c / d").cloned().unwrap_or_default();
    for want in [
        "float action=enable",
        "move x=120 y=90 relative=false",
        "resize x=800 y=500 relative=false",
    ] {
        c.check(
            floating.iter().any(|t| t == want),
            format!("the floating window was asked for `{want}`: {floating:?}"),
        );
    }
    c.check(
        asked.values().flatten().all(|t| !t.contains("fullscreen")),
        format!("no window was maximised by the desktop: {asked:?}"),
    );
    let total = calls(&run).len();
    c.same(
        "calls the desktop was sent in all",
        &total,
        &(3 + moved.len()),
    );
    // Every rule was switched off again.
    let requests = values(&run, "hypr_request");
    let rules = requests
        .iter()
        .filter(|r| r.contains("hl.window_rule("))
        .count();
    let offs = requests
        .iter()
        .filter(|r| r.contains("set_enabled(false)"))
        .count();
    c.check(
        rules >= 1,
        format!("no rule before a window showed: {requests:?}"),
    );
    c.same("rules switched off", &offs, &rules);
    // A window with a rule showed first with a title that ends in a token,
    // and has its own title now.
    let token = |t: &str| {
        t.strip_prefix(BINARY_NAME)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let firsts = values(&run, "first_title");
    c.check(
        firsts.iter().filter(|t| token(t)).count() == rules,
        format!("first titles of the windows that had a rule: {firsts:?}"),
    );
    let now = values(&run, "title_now");
    c.check(
        !now.is_empty() && now.iter().all(|t| !token(t)),
        format!("titles once the windows are placed: {now:?}"),
    );
    let desk = desk_windows(&run);
    for (desc, want) in [
        ("a|b", "workspace=3 floating=false "),
        ("c / d", "workspace=2 floating=true at=120,90 size=800x500 "),
        ("e", "workspace=1 floating=false "),
    ] {
        let got = desk.get(desc).cloned().unwrap_or_default();
        c.check(
            got.contains(want),
            format!("where the desktop has `{desc}`: got {got:?}, expected {want:?}"),
        );
    }
    println!(
        "OBSERVED: {name}: placement note: {:?}",
        run.line("placement_note")
    );
    c.show_records("after the restore");

    if !wayland {
        // The other sides are run under cage only.
        c.finish();
        return;
    }

    // The desktop says `ok` to one move and does not move the window.
    c.put_back();
    let run = c.run("stuck", "check", &[("SMOKE_HYPR", "stuck")]);
    came_back(&mut c, &run, &THREE, 5);
    c.same(
        "sentences over the windows",
        &banners(&run),
        &vec![ONE_NOT_PLACED.to_owned()],
    );
    let asked = asked_of_desk(&run);
    println!("OBSERVED: {name}: stuck: asked of the desktop: {asked:?}");
    let got = desk_windows(&run).get("a|b").cloned().unwrap_or_default();
    c.check(
        got.contains("workspace=1 "),
        format!("the window the desktop did not move is where it opened: {got:?}"),
    );

    // A Hyprland from before the calls existed: no call is sent.
    c.put_back();
    let run = c.run("old", "check", &[("SMOKE_HYPR", "old")]);
    came_back(&mut c, &run, &THREE, 5);
    c.same(
        "calls sent to a desktop that is too old",
        &calls(&run).len(),
        &0,
    );
    let connections = run.line("hypr_connections").unwrap_or_default();
    c.check(
        field(&connections, "events") == Some("0"),
        format!("no connection for events to a desktop that is too old: {connections:?}"),
    );
    let note = run.line("placement_note").unwrap_or_default();
    c.check(
        note.contains("older than 0.56"),
        format!("the settings say the desktop is too old: {note:?}"),
    );
    let said = banners(&run);
    c.check(
        said.len() == 1 && said[0].contains("could not be put back"),
        format!("the summary counts the windows a desktop that is too old left: {said:?}"),
    );
    println!(
        "OBSERVED: {name}: old: connections {connections:?}, requests {:?}, sentences {said:?}",
        values(&run, "hypr_request")
    );

    // The desktop never says a window is there: the windows open all the
    // same, and the ones that asked for a place are counted.
    c.put_back();
    let run = c.run("silent", "check", &[("SMOKE_HYPR", "silent")]);
    came_back(&mut c, &run, &THREE, 5);
    c.same(
        "calls sent for windows the desktop never showed",
        &calls(&run).len(),
        &0,
    );
    let said = banners(&run);
    c.check(
        said.len() == 1 && said[0].contains("could not be put back"),
        format!("the summary counts the windows that were not placed: {said:?}"),
    );
    // Three windows, and no window is waited for longer than the shell's
    // own limit for one answer (five seconds).
    let took = run.line("restore_ms").and_then(|ms| ms.parse::<u64>().ok());
    c.check(
        took.is_some_and(|ms| ms < 15_000),
        format!("windows the desktop never showed are given up in time: {took:?} ms"),
    );
    println!(
        "OBSERVED: {name}: silent: restore took {took:?} ms, sentences {said:?}, note {:?}",
        run.line("placement_note")
    );

    // `restore.placement = "state"`: the desktop is not asked anything.
    c.put_back();
    c.config("restore", "ask", Some("state"));
    let run = c.run("state", "check", &[("SMOKE_HYPR", "ok")]);
    c.line(&run, "hypr_install", "ok");
    came_back(&mut c, &run, &THREE, 5);
    no_summary(&mut c, &run);
    c.line(&run, "hypr_connections", "requests=0 events=0");

    c.finish();
}

/// The kept text of a plain window: a line printed before a crash is
/// above the prompt of the restored pane, under a dim line, and the file
/// that held it is gone.
fn kept_text_chain(name: &'static str, wayland: bool) {
    let mut c = Chain::new(name, "restore", wayland);
    c.config_kept();
    let run = c.run("kept-seed", "kept-seed", &[]);
    for (key, want) in [
        ("prompt", "true"),
        ("recording", "true"),
        ("kept_shown", "true"),
        ("kept_saved", "true"),
        ("record_ready", "true"),
        ("crash", "now"),
    ] {
        c.line(&run, key, want);
    }
    let seeded = run.line("seeded_as").unwrap_or_default();
    let folder = c.dir.join("state").join(DIR_NAME).join("windows-text");
    let of_seed = |folder: &Path| -> Vec<std::fs::Metadata> {
        std::fs::read_dir(folder)
            .map(|d| {
                d.flatten()
                    .filter(|e| {
                        !seeded.is_empty() && e.file_name().to_string_lossy().starts_with(&seeded)
                    })
                    .filter_map(|e| std::fs::symlink_metadata(e.path()).ok())
                    .collect()
            })
            .unwrap_or_default()
    };
    let files = of_seed(&folder);
    c.same("files of the seed's kept text", &files.len(), &1);
    c.check(
        files
            .iter()
            .all(|m| m.is_file() && m.permissions().mode() & 0o777 == 0o600),
        "the kept text is a private file",
    );
    c.check(
        std::fs::symlink_metadata(&folder).is_ok_and(|m| m.permissions().mode() & 0o777 == 0o700),
        "the kept text's folder is private",
    );
    let run = c.run(
        "kept-check",
        "kept-check",
        &[("SMOKE_SEEDED", seeded.as_str())],
    );
    c.common(&run);
    c.line(&run, "kept_restored", "true");
    c.line(&run, "prompts", "true");
    c.line(&run, "kept_order", "true");
    c.line(&run, "kept_dim", "true");
    c.line(&run, "kept_left", "0");
    c.same(
        "files of the seed's kept text after the restore",
        &of_seed(&folder).len(),
        &0,
    );
    c.finish();
}

#[test]
fn kept_text_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh", "sleep", "kill"]) {
        return;
    }
    kept_text_chain("kept-x11", false);
}

#[test]
fn restore_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh", "sleep", "kill"]) {
        return;
    }
    restore_chain("restore-x11", false);
}

#[test]
fn restore_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep", "kill"]) {
        return;
    }
    restore_chain("restore-wl", true);
}

#[test]
fn placement_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep", "kill"]) {
        return;
    }
    placement_chain("place-wl", true);
}

#[test]
fn placement_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh", "sleep", "kill"]) {
        return;
    }
    placement_chain("place-x11", false);
}
