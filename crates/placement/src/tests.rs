//! The Hyprland adapter against a compositor that is not there: a pair
//! of sockets in a private folder, owned by the test, that answers with
//! what the test tells it to. No test reads the process environment or
//! touches a socket outside its own folder.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::hyprland::Hyprland;
use crate::socket::Guard;
use crate::{
    Caps, Change, Desktop, DesktopKind, Env, Expect, Facts, Limit, MAX_REPLY_BYTES, Part,
    PlaceError, Placement, Placer, Report, Shown, Version, What, Worker, Workspace,
};

const APP: &str = "test.app.Terminal";
const PID: u32 = 4242;
const INSTANCE: &str = "0f1e2d3c_1764000000_123456789";

/// Long enough for a loaded machine; a test that wants a reply to be
/// late sets its own.
const PATIENT: Duration = Duration::from_secs(20);

/// What the compositor does with one request.
enum Answer {
    /// It answers and closes.
    Bytes(Vec<u8>),
    /// It answers with so many bytes.
    Huge(usize),
    /// It reads the request and never answers.
    Silence,
}

fn ok() -> Answer {
    Answer::Bytes(b"ok".to_vec())
}

fn text(s: &str) -> Answer {
    Answer::Bytes(s.as_bytes().to_vec())
}

type Script = Box<dyn FnMut(&str) -> Answer + Send>;

struct Shared {
    stop: AtomicBool,
    requests: Mutex<Vec<String>>,
    events: Mutex<Option<UnixStream>>,
    connected: Condvar,
    /// Connections that are held open without an answer.
    silent: Mutex<Vec<UnixStream>>,
}

struct Fake {
    root: PathBuf,
    env: Env,
    shared: Arc<Shared>,
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A private runtime folder with the instance folder in it.
fn runtime_dir() -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "pl-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("hypr").join(INSTANCE);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    (root, dir)
}

fn env_for(root: &Path) -> Env {
    Env {
        runtime_dir: Some(root.to_owned()),
        hyprland: Some(INSTANCE.to_owned()),
        sway: None,
        i3: None,
        current_desktop: Some("Hyprland".to_owned()),
        x11: false,
        wayland: true,
    }
}

impl Fake {
    fn start(mut script: Script) -> Self {
        let (root, dir) = runtime_dir();
        let requests = UnixListener::bind(dir.join(".socket.sock")).unwrap();
        let events = UnixListener::bind(dir.join(".socket2.sock")).unwrap();
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            requests: Mutex::new(Vec::new()),
            events: Mutex::new(None),
            connected: Condvar::new(),
            silent: Mutex::new(Vec::new()),
        });

        let s = shared.clone();
        std::thread::spawn(move || {
            for stream in requests.incoming() {
                if s.stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                s.requests.lock().unwrap().push(request.clone());
                match script(&request) {
                    Answer::Bytes(bytes) => {
                        let _ = stream.write_all(&bytes);
                    }
                    Answer::Huge(n) => {
                        let chunk = vec![b' '; 64 * 1024];
                        let mut left = n;
                        while left > 0 {
                            let take = left.min(chunk.len());
                            if stream.write_all(&chunk[..take]).is_err() {
                                break;
                            }
                            left -= take;
                        }
                    }
                    Answer::Silence => s.silent.lock().unwrap().push(stream),
                }
            }
        });

        let s = shared.clone();
        std::thread::spawn(move || {
            for stream in events.incoming() {
                if s.stop.load(Ordering::SeqCst) {
                    return;
                }
                if let Ok(stream) = stream {
                    *s.events.lock().unwrap() = Some(stream);
                    s.connected.notify_all();
                }
            }
        });

        Self {
            env: env_for(&root),
            root,
            shared,
        }
    }

    /// A compositor of version 0.57.2 whose window list is `clients` and
    /// that says `ok` to everything else.
    fn with_clients(clients: &str) -> Self {
        let clients = clients.to_owned();
        Self::start(Box::new(move |request| match request {
            "j/version" => text(VERSION_057),
            "j/clients" => text(&clients),
            _ => ok(),
        }))
    }

    fn connect(&self) -> Hyprland {
        Hyprland::connect_within(&self.env, Guard::current(), PID, APP, PATIENT)
            .expect("the adapter connects to the test's own sockets")
    }

    /// Sends one event line to the adapter.
    fn emit(&self, line: &str) {
        let mut events = self.shared.events.lock().unwrap();
        let until = Instant::now() + PATIENT;
        while events.is_none() {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the adapter never connected to the events");
            events = self.shared.connected.wait_timeout(events, left).unwrap().0;
        }
        let stream = events.as_mut().unwrap();
        stream.write_all(line.as_bytes()).unwrap();
        stream.write_all(b"\n").unwrap();
    }

    /// The compositor closes the event stream.
    /// Closes the adapter's event connection. The stand-in stores that
    /// connection a moment after the adapter has its answer, so this waits
    /// for it as [`Self::emit`] does: taken before it was stored, nothing
    /// would be closed and the adapter would never see the end (a run
    /// showed a test waiting twenty seconds for it).
    fn hang_up(&self) {
        let mut events = self.shared.events.lock().unwrap();
        let until = Instant::now() + PATIENT;
        while events.is_none() {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the adapter never connected to the events");
            events = self.shared.connected.wait_timeout(events, left).unwrap().0;
        }
        let _ = events.take();
    }

    fn event_connections(&self) -> bool {
        self.shared.events.lock().unwrap().is_some()
    }

    fn requests(&self) -> Vec<String> {
        self.shared.requests.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        let dir = self.root.join("hypr").join(INSTANCE);
        let _ = UnixStream::connect(dir.join(".socket.sock"));
        let _ = UnixStream::connect(dir.join(".socket2.sock"));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const VERSION_057: &str = r#"{"branch":"","commit":"0123456789abcdef0123456789abcdef01234567","version":"0.57.2","dirty":false,"commit_message":"version: bump","commit_date":"Thu Nov 5 12:00:00 2026","tag":"v0.57.2","commits":"7000","flags":[]}"#;

const VERSION_056: &str =
    r#"{"branch":"","commit":"0123","version":"0.56.1","dirty":false,"tag":"v0.56.1","flags":[]}"#;

const VERSION_054: &str =
    r#"{"branch":"","commit":"0123","version":"0.54.2","dirty":false,"tag":"v0.54.2","flags":[]}"#;

const ADDR: u64 = 0x55d0_c0a1_b2c0;
const OTHER: u64 = 0x55d0_c0ff_ee00;

struct Win {
    address: u64,
    pid: u32,
    workspace: (i32, &'static str),
    floating: bool,
    at: (i32, i32),
    size: (u32, u32),
    title: String,
    /// `fullscreen` in the list: 0 neither, 1 maximised, 2 full screen.
    fullscreen: u8,
    /// It has the keyboard focus (the answer to `activewindow`).
    active: bool,
}

impl Win {
    fn ours(address: u64) -> Self {
        Self {
            address,
            pid: PID,
            workspace: (1, "1"),
            floating: false,
            at: (20, 60),
            size: (1200, 800),
            title: "sh".to_owned(),
            fullscreen: 0,
            active: false,
        }
    }

    fn active(mut self) -> Self {
        self.active = true;
        self
    }

    fn shown(mut self, fullscreen: u8) -> Self {
        self.fullscreen = fullscreen;
        self
    }

    fn titled(mut self, title: &str) -> Self {
        self.title = title.to_owned();
        self
    }

    fn on(mut self, id: i32, name: &'static str) -> Self {
        self.workspace = (id, name);
        self
    }

    fn floating(mut self, at: (i32, i32), size: (u32, u32)) -> Self {
        self.floating = true;
        self.at = at;
        self.size = size;
        self
    }

    fn of(mut self, pid: u32) -> Self {
        self.pid = pid;
        self
    }
}

/// One window in the shape of an entry of the window list, with the
/// fields the adapter reads and some it does not.
fn entry(w: &Win) -> String {
    format!(
        r#"{{"address":"0x{:x}","mapped":true,"hidden":false,"at":[{},{}],"size":[{},{}],"workspace":{{"id":{},"name":"{}"}},"floating":{},"monitor":0,"class":"{APP}","title":{},"initialClass":"{APP}","initialTitle":"sh","pid":{},"xwayland":false,"pinned":false,"fullscreen":{},"fullscreenClient":{},"grouped":[],"tags":[],"swallowing":"0x0","focusHistoryID":0}}"#,
        w.address,
        w.at.0,
        w.at.1,
        w.size.0,
        w.size.1,
        w.workspace.0,
        w.workspace.1,
        w.floating,
        serde_json::to_string(&w.title).unwrap(),
        w.pid,
        w.fullscreen,
        w.fullscreen
    )
}

/// A window list in the documented shape.
fn clients(wins: &[Win]) -> String {
    let items: Vec<String> = wins.iter().map(entry).collect();
    format!("[{}]", items.join(","))
}

/// The answer to `activewindow`: the window that has the focus, in the
/// shape of an entry of the list, or an empty object when none has it
/// (what Hyprland answers then is not documented).
fn active_window(wins: &[Win]) -> String {
    wins.iter()
        .find(|w| w.active)
        .map_or_else(|| "{}".to_owned(), entry)
}

fn opened(address: u64, class: &str) -> String {
    format!("openwindow>>{address:x},1,{class},sh")
}

fn ws(name: &str, number: Option<i32>) -> Workspace {
    Workspace {
        name: name.to_owned(),
        number,
    }
}

fn want_workspace(number: i32) -> Placement {
    Placement {
        workspace: Some(ws(&number.to_string(), Some(number))),
        ..Placement::default()
    }
}

fn move_to(address: u64, target: &str) -> String {
    format!(
        "/dispatch hl.dsp.window.move({{ window = \"address:0x{address:x}\", workspace = \"{target}\", follow = false }})"
    )
}

/// Calls `poll` until it reports something.
fn changes(adapter: &mut Hyprland) -> Vec<Change> {
    let until = Instant::now() + PATIENT;
    loop {
        let got = adapter.poll();
        if !got.is_empty() {
            return got;
        }
        assert!(Instant::now() < until, "no change was reported");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A script over a window list that the dispatchers change.
fn world(
    wins: Vec<Win>,
    mut on_dispatch: impl FnMut(&mut Vec<Win>, &str) -> Answer + Send + 'static,
) -> Script {
    let mut wins = wins;
    Box::new(move |request| match request {
        "j/version" => text(VERSION_057),
        "j/clients" => text(&clients(&wins)),
        "j/activewindow" => text(&active_window(&wins)),
        other => on_dispatch(&mut wins, other),
    })
}

#[test]
fn a_window_is_found_and_moved_to_its_workspace() {
    let fake = Fake::start(world(vec![Win::ours(ADDR)], |wins, request| {
        if request.contains("workspace = \"3\"") {
            wins[0].workspace = (3, "3");
        }
        ok()
    }));
    let mut adapter = fake.connect();
    assert_eq!(
        adapter.desktop(),
        Desktop {
            kind: DesktopKind::Hyprland,
            version: Some(Version {
                major: 0,
                minor: 57,
                patch: 2
            }),
            name: None,
            wayland: true,
            limit: None,
        }
    );
    assert_eq!(adapter.caps(), Caps::hyprland());

    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    // Nothing is asked of the compositor before the window shows.
    assert_eq!(fake.requests(), ["j/version"]);

    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.monitor, Part::NotAsked);
    assert_eq!(done.floating, Part::NotAsked);
    assert!(done.complete());
    assert_eq!(
        done.facts,
        Facts {
            workspace: Some(ws("3", Some(3))),
            floating: Some(false),
            position: None,
            size: None,
            state: Some(Shown::Normal),
        }
    );
    assert_eq!(
        fake.requests(),
        [
            "j/version".to_owned(),
            "j/clients".to_owned(),
            move_to(ADDR, "3"),
            "j/clients".to_owned(),
        ]
    );
}

/// A desktop that takes every call and puts the window a call names on
/// the numbered workspace the call asks for.
fn obeys(wins: Vec<Win>) -> Script {
    const NAMES: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    world(wins, |wins, request| {
        let number = request
            .split_once("workspace = \"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .and_then(|(n, _)| n.parse::<usize>().ok())
            .filter(|n| *n < NAMES.len());
        if let Some(n) = number {
            for w in wins.iter_mut() {
                if request.contains(&format!("address:0x{:x}\"", w.address)) {
                    w.workspace = (i32::try_from(n).unwrap(), NAMES[n]);
                }
            }
        }
        ok()
    })
}

#[test]
fn a_call_that_is_taken_and_moves_nothing_is_not_counted_as_done() {
    // The desktop says ok, and its window list still has the window on
    // the workspace it was on.
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Failed);
    assert!(!done.complete());
    assert_eq!(done.facts.workspace, Some(ws("1", Some(1))));
    assert_eq!(
        fake.requests(),
        [
            "j/version".to_owned(),
            "j/clients".to_owned(),
            move_to(ADDR, "3"),
            "j/clients".to_owned()
        ]
    );
    // Taken calls are not refusals: the adapter stays on.
    assert_eq!(adapter.caps(), Caps::hyprland());
}

#[test]
fn before_0_57_a_named_workspace_follows_its_prefix() {
    let fake = Fake::start(Box::new({
        let mut wins = vec![Win::ours(ADDR)];
        move |request| match request {
            "j/version" => text(VERSION_056),
            "j/clients" => text(&clients(&wins)),
            other => {
                if other.contains("workspace = \"name:mail\"") {
                    wins[0].workspace = (-1337, "mail");
                }
                ok()
            }
        }
    }));
    let mut adapter = fake.connect();
    let want = Placement {
        workspace: Some(ws("mail", None)),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(fake.requests()[2], move_to(ADDR, "name:mail"));
    // A name Hyprland 0.57 would read as something else is sent to none.
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let want = Placement {
        workspace: Some(ws("previous", None)),
        ..Placement::default()
    };
    assert_eq!(
        adapter.before_show(&Expect::now(), &want).err(),
        Some(PlaceError::BadName)
    );
    assert_eq!(fake.requests(), ["j/version"]);
}

#[test]
fn a_window_that_is_where_it_should_be_is_not_moved() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).on(3, "3")]));
    let mut adapter = fake.connect();
    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(fake.requests(), ["j/version", "j/clients"]);
}

#[test]
fn a_named_workspace_and_a_monitor_are_asked_for_by_name() {
    let fake = Fake::start(world(vec![Win::ours(ADDR)], |wins, request| {
        if request.contains("workspace = \"mail\"") {
            wins[0].workspace = (-1337, "mail");
        }
        ok()
    }));
    let mut adapter = fake.connect();

    let want = Placement {
        workspace: Some(ws("mail", None)),
        // The workspace decides the monitor.
        monitor: Some("DP-1".to_owned()),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.monitor, Part::NotAsked);
    adapter.forget(done.window);

    let want = Placement {
        monitor: Some("HDMI-A-1".to_owned()),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.monitor, Part::Applied);

    let requests = fake.requests();
    assert_eq!(requests[2], move_to(ADDR, "mail"));
    assert_eq!(
        requests[5],
        format!(
            "/dispatch hl.dsp.window.move({{ window = \"address:0x{ADDR:x}\", monitor = \"HDMI-A-1\", follow = false }})"
        )
    );
    // No request ever asks the view to follow or the focus to change.
    for request in &requests {
        assert!(!request.contains("follow = true"), "{request}");
        assert!(!request.contains("focus"), "{request}");
    }
}

#[test]
fn a_reply_over_the_cap_is_refused() {
    let fake = Fake::start(Box::new(|request| match request {
        "j/version" => text(VERSION_057),
        "j/clients" => Answer::Huge(MAX_REPLY_BYTES + 1),
        _ => ok(),
    }));
    let mut adapter = fake.connect();
    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::TooLarge));
    assert_eq!(fake.requests(), ["j/version", "j/clients"]);
}

#[test]
fn a_reply_that_never_comes_costs_one_deadline() {
    let fake = Fake::start(Box::new(|request| match request {
        "j/version" => text(VERSION_057),
        _ => Answer::Silence,
    }));
    let mut adapter = fake.connect();
    adapter.deadline = Duration::from_millis(150);
    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let begun = Instant::now();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::Timeout));
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(150), "{took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(fake.requests(), ["j/version", "j/clients"]);
}

#[test]
fn a_window_of_another_application_that_opens_first_is_passed_over() {
    let fake = Fake::start(obeys(vec![Win::ours(OTHER).of(PID + 1), Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(OTHER, "another.app"));
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    let requests = fake.requests();
    assert_eq!(requests[2], move_to(ADDR, "3"));
    assert!(requests.iter().all(|r| !r.contains(&format!("{OTHER:x}"))));
}

#[test]
fn a_window_of_another_process_is_not_touched() {
    // The class is ours, the process is not.
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).of(PID + 1)]));
    let mut adapter = fake.connect();
    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotOurs));
    assert_eq!(fake.requests(), ["j/version", "j/clients"]);
    // One such window does not turn the adapter off.
    assert_eq!(adapter.caps(), Caps::hyprland());
}

#[test]
fn a_name_outside_the_allowed_characters_sends_nothing() {
    let fake = Fake::with_clients("[]");
    let mut adapter = fake.connect();
    let bad = [
        Placement {
            workspace: Some(ws("a\"})) os.execute(\"x", None)),
            ..Placement::default()
        },
        Placement {
            workspace: Some(ws("two words", None)),
            ..Placement::default()
        },
        Placement {
            workspace: Some(ws("0", Some(0))),
            ..Placement::default()
        },
        Placement {
            workspace: Some(ws(&"w".repeat(129), None)),
            ..Placement::default()
        },
        Placement {
            monitor: Some("DP-1\", follow = true, x = \"".to_owned()),
            ..Placement::default()
        },
        Placement {
            monitor: Some(String::new()),
            ..Placement::default()
        },
    ];
    for want in &bad {
        assert_eq!(
            adapter.before_show(&Expect::now(), want).err(),
            Some(PlaceError::BadName),
            "{want:?}"
        );
    }
    assert_eq!(fake.requests(), ["j/version"]);
}

#[test]
fn a_socket_of_another_user_is_not_used() {
    let fake = Fake::with_clients("[]");
    let stranger = Guard {
        uid: Guard::current().uid.wrapping_add(1),
    };
    let refused = Hyprland::connect_within(&fake.env, stranger, PID, APP, PATIENT);
    assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));
    assert!(fake.requests().is_empty());
    assert!(!fake.event_connections());
}

#[test]
fn a_runtime_folder_that_fails_a_check_is_not_used() {
    let refused = |env: &Env| {
        Hyprland::connect_within(env, Guard::current(), PID, APP, PATIENT).err()
            == Some((Limit::NoAnswer, None))
    };

    // Others can enter the runtime folder.
    let fake = Fake::with_clients("[]");
    std::fs::set_permissions(&fake.root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(refused(&fake.env));
    std::fs::set_permissions(&fake.root, std::fs::Permissions::from_mode(0o700)).unwrap();

    // The instance part leaves the folder, or is not a plain name.
    for instance in ["..", ".", "", "a/b", "../x", "a b", &"a".repeat(129)] {
        let env = Env {
            hyprland: Some(instance.to_owned()),
            ..fake.env.clone()
        };
        assert!(refused(&env), "{instance:?}");
    }

    // The runtime folder is not given, or not from the root.
    assert!(refused(&Env {
        runtime_dir: None,
        ..fake.env.clone()
    }));
    assert!(refused(&Env {
        runtime_dir: Some(PathBuf::from("relative")),
        ..fake.env.clone()
    }));

    // The instance folder is a link to a folder.
    let linked = fake.root.join("hypr").join("linked");
    std::os::unix::fs::symlink(fake.root.join("hypr").join(INSTANCE), &linked).unwrap();
    assert!(refused(&Env {
        hyprland: Some("linked".to_owned()),
        ..fake.env.clone()
    }));

    // The runtime folder itself is a link.
    let link = fake.root.with_extension("link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&fake.root, &link).unwrap();
    assert!(refused(&Env {
        runtime_dir: Some(link.clone()),
        ..fake.env.clone()
    }));
    std::fs::remove_file(&link).unwrap();

    assert!(fake.requests().is_empty());
    // And the same folder passes when nothing is wrong with it.
    drop(fake.connect());
}

#[test]
fn a_socket_that_is_a_link_or_a_file_is_not_used() {
    // The request socket is a link to a socket.
    let fake = Fake::with_clients("[]");
    let (root, dir) = runtime_dir();
    let real = fake.root.join("hypr").join(INSTANCE);
    std::os::unix::fs::symlink(real.join(".socket.sock"), dir.join(".socket.sock")).unwrap();
    std::os::unix::fs::symlink(real.join(".socket2.sock"), dir.join(".socket2.sock")).unwrap();
    let refused = Hyprland::connect_within(&env_for(&root), Guard::current(), PID, APP, PATIENT);
    assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));
    assert!(fake.requests().is_empty());
    std::fs::remove_dir_all(&root).unwrap();

    // The request socket is a file, or is not there.
    let (root, dir) = runtime_dir();
    let env = env_for(&root);
    let refused = Hyprland::connect_within(&env, Guard::current(), PID, APP, PATIENT);
    assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));
    std::fs::write(dir.join(".socket.sock"), b"").unwrap();
    let refused = Hyprland::connect_within(&env, Guard::current(), PID, APP, PATIENT);
    assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn three_failures_in_a_row_turn_the_adapter_off() {
    let fake = Fake::start(Box::new(|request| match request {
        "j/version" => text(VERSION_057),
        _ => text("this is not a window list"),
    }));
    let mut adapter = fake.connect();
    let nothing = Placement::default();
    for _ in 0..3 {
        assert_eq!(adapter.caps(), Caps::hyprland());
        assert!(adapter.events().is_some());
        let ticket = adapter.before_show(&Expect::mapped(), &nothing).unwrap();
        assert_eq!(
            adapter.after_show(ticket, &nothing),
            Err(PlaceError::Malformed)
        );
    }
    assert_eq!(adapter.caps(), Caps::NONE);
    assert!(adapter.events().is_none());
    assert_eq!(
        adapter.before_show(&Expect::mapped(), &nothing).err(),
        Some(PlaceError::Off)
    );
    assert!(adapter.poll().is_empty());
    // Off means that nothing more is sent.
    assert_eq!(fake.requests().len(), 4);
}

#[test]
fn a_request_that_works_forgets_the_failures_before_it() {
    let mut n = 0;
    let fake = Fake::start(Box::new(move |request| match request {
        "j/version" => text(VERSION_057),
        _ => {
            n += 1;
            // Two bad replies, a good one, two bad ones, a good one.
            if n % 3 == 0 { text("[]") } else { text("{") }
        }
    }));
    let mut adapter = fake.connect();
    let nothing = Placement::default();
    for round in 1..=6 {
        let ticket = adapter.before_show(&Expect::mapped(), &nothing).unwrap();
        let expected = if round % 3 == 0 {
            PlaceError::NotFound
        } else {
            PlaceError::Malformed
        };
        assert_eq!(adapter.after_show(ticket, &nothing), Err(expected));
    }
    assert_eq!(adapter.caps(), Caps::hyprland());
}

#[test]
fn a_refused_request_fails_its_part_and_nothing_else() {
    let fake = Fake::start(world(vec![Win::ours(ADDR)], |_, _| {
        text("error: no such workspace")
    }));
    let mut adapter = fake.connect();
    for _ in 0..2 {
        let want = want_workspace(3);
        let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
        fake.emit(&opened(ADDR, APP));
        let done = adapter.after_show(ticket, &want).unwrap();
        assert_eq!(done.workspace, Part::Failed);
        assert!(!done.complete());
        assert_eq!(done.facts.workspace, Some(ws("1", Some(1))));
        adapter.forget(done.window);
    }
    assert_eq!(adapter.caps(), Caps::hyprland());
}

#[test]
fn three_refused_calls_in_a_row_turn_the_adapter_off() {
    let fake = Fake::start(world(vec![Win::ours(ADDR)], |wins, request| {
        if request.contains("workspace = \"7\"") {
            wins[0].workspace = (7, "7");
            ok()
        } else {
            text("error: not understood")
        }
    }));
    let mut adapter = fake.connect();
    let place = |adapter: &mut Hyprland, n: i32| {
        let want = want_workspace(n);
        let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
        fake.emit(&opened(ADDR, APP));
        let done = adapter.after_show(ticket, &want).unwrap();
        adapter.forget(done.window);
        done.workspace
    };
    // Two refused, one taken, two refused: still on.
    for n in [3, 4, 7, 5, 6] {
        let part = place(&mut adapter, n);
        assert_eq!(part == Part::Applied, n == 7, "{n}");
    }
    assert_eq!(adapter.caps(), Caps::hyprland());
    // The third in a row.
    assert_eq!(place(&mut adapter, 8), Part::Failed);
    assert_eq!(adapter.caps(), Caps::NONE);
    assert_eq!(
        adapter
            .before_show(&Expect::now(), &want_workspace(3))
            .err(),
        Some(PlaceError::Off)
    );
}

const TOKEN_TITLE: &str = "app-0123456789abcdef0123456789abcdef";

/// A window about to be shown with a first title that ends in a token.
fn titled_now() -> Expect {
    Expect {
        title: Some(TOKEN_TITLE.to_owned()),
        ..Expect::now()
    }
}

fn is_rule(request: &str) -> bool {
    request.starts_with("/eval ") && request.contains("hl.window_rule(")
}

fn is_rule_off(request: &str) -> bool {
    request.starts_with("/eval ") && request.contains("set_enabled(false)")
}

#[test]
fn the_rule_before_the_window_shows_is_on_for_hyprland() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let adapter = fake.connect();
    assert!(adapter.rule_before_show);
    assert!(adapter.caps().sets_before_show());
    assert!(Caps::hyprland().sets_before_show());
    assert_eq!(Caps::hyprland().workspace.set, crate::SetWhen::BeforeShow);
    // The other parts are still set after show.
    assert_eq!(Caps::hyprland().floating.set, crate::SetWhen::AfterShow);
}

#[test]
fn a_restored_window_gets_its_rule_then_shows_then_the_rule_goes() {
    // The desktop obeys the rule: the window opens on workspace 4.
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).on(4, "4")]));
    let mut adapter = fake.connect();
    let want = want_workspace(4);
    let ticket = adapter.before_show(&titled_now(), &want).unwrap();
    assert_eq!(ticket.rule, Some(0));
    let requests = fake.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(
        requests[1],
        format!(
            "/eval _G[\"{APP}-restore-1\"] = hl.window_rule({{ name = \"{APP}-restore-1\", match = {{ initial_title = \"^{TOKEN_TITLE}$\" }}, workspace = \"4 silent\" }})"
        )
    );
    fake.emit(&format!("openwindow>>{ADDR:x},4,{APP},{TOKEN_TITLE}"));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    let requests = fake.requests();
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert_eq!(requests[2], "j/clients");
    assert!(is_rule_off(&requests[3]), "{}", requests[3]);
    assert!(requests[3].contains(&format!("{APP}-restore-1")));
    // The window was where it should be: no move.
    assert!(requests.iter().all(|r| !r.contains("dispatch")));
}

#[test]
fn a_rule_the_window_did_not_meet_is_followed_by_the_move_after_show() {
    let fake = Fake::start(obeys(vec![Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let want = want_workspace(4);
    let ticket = adapter.before_show(&titled_now(), &want).unwrap();
    fake.emit(&format!("openwindow>>{ADDR:x},1,{APP},{TOKEN_TITLE}"));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    let requests = fake.requests();
    assert!(is_rule(&requests[1]));
    assert!(is_rule_off(&requests[3]));
    assert_eq!(requests[4], move_to(ADDR, "4"));
}

#[test]
fn another_window_that_opens_while_one_is_held_back_is_not_taken_for_it() {
    // The window with the rule is held back; one the user opened in the
    // meantime is announced first, with a title of its own.
    let fake = Fake::with_clients(&clients(&[
        Win::ours(OTHER).on(1, "1").titled("sh"),
        Win::ours(ADDR).on(4, "4").titled(TOKEN_TITLE),
    ]));
    let mut adapter = fake.connect();
    let want = want_workspace(4);
    let ticket = adapter.before_show(&titled_now(), &want).unwrap();
    assert_eq!(ticket.first_title.as_deref(), Some(TOKEN_TITLE));
    fake.emit(&opened(OTHER, APP));
    fake.emit(&format!("openwindow>>{ADDR:x},4,{APP},{TOKEN_TITLE}"));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.facts.workspace, Some(ws("4", Some(4))));
    // The window that was on its workspace already was not moved, and
    // the other one was not touched.
    assert!(fake.requests().iter().all(|r| !r.contains("dispatch")));
    // The other window is still there to be found, by its own ticket.
    let ticket = adapter
        .before_show(&on_screen("sh"), &Placement::default())
        .unwrap();
    let other = adapter.after_show(ticket, &Placement::default()).unwrap();
    assert_eq!(other.facts.workspace, Some(ws("1", Some(1))));
    assert_ne!(other.window, done.window);
}

#[test]
fn a_window_with_a_rule_that_opens_under_another_title_is_still_found() {
    let fake = Fake::start(obeys(vec![Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    adapter.bind_wait = Duration::from_millis(120);
    let want = want_workspace(4);
    let ticket = adapter.before_show(&titled_now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert!(fake.requests().contains(&move_to(ADDR, "4")));
}

#[test]
fn the_rule_is_switched_off_when_the_window_is_not_found() {
    let fake = Fake::with_clients("[]");
    let mut adapter = fake.connect();
    adapter.bind_wait = Duration::from_millis(80);
    let want = want_workspace(4);
    let ticket = adapter.before_show(&titled_now(), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    let requests = fake.requests();
    assert!(is_rule(&requests[1]));
    assert!(is_rule_off(requests.last().unwrap()), "{requests:?}");
}

#[test]
fn the_rule_is_switched_off_when_the_window_will_not_show() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let ticket = adapter
        .before_show(&titled_now(), &want_workspace(4))
        .unwrap();
    adapter.cancel(ticket);
    let requests = fake.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(is_rule(&requests[1]));
    assert!(is_rule_off(&requests[2]));
}

#[test]
fn the_rule_is_switched_off_when_the_adapter_turns_itself_off() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let want = want_workspace(4);
    let ticket = adapter.before_show(&titled_now(), &want).unwrap();
    // The event stream ends while the window is looked for.
    fake.hang_up();
    assert!(adapter.after_show(ticket, &want).is_err());
    assert_eq!(adapter.caps(), Caps::NONE);
    let requests = fake.requests();
    assert!(is_rule_off(requests.last().unwrap()), "{requests:?}");
    assert_eq!(requests.iter().filter(|r| is_rule_off(r)).count(), 1);
}

#[test]
fn no_rule_without_a_wanted_workspace_a_token_title_or_a_name_that_may_be_sent() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    // No workspace wanted.
    let ticket = adapter
        .before_show(&titled_now(), &Placement::default())
        .unwrap();
    assert!(ticket.rule.is_none());
    // No first title of ours.
    let ticket = adapter
        .before_show(&Expect::now(), &want_workspace(4))
        .unwrap();
    assert!(ticket.rule.is_none());
    // A title a pattern would read as more than itself.
    let odd = Expect {
        title: Some("app.x".to_owned()),
        ..Expect::now()
    };
    assert!(
        adapter
            .before_show(&odd, &want_workspace(4))
            .unwrap()
            .rule
            .is_none()
    );
    // A workspace name that may not be sent: nothing at all.
    let bad = Placement {
        workspace: Some(ws("two words", None)),
        ..Placement::default()
    };
    assert_eq!(
        adapter.before_show(&titled_now(), &bad).err(),
        Some(PlaceError::BadName)
    );
    assert!(fake.requests().iter().all(|r| !r.contains("eval")));
}

#[test]
fn the_pool_of_rule_names_goes_round() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    for slot in 0..10 {
        let ticket = adapter
            .before_show(&titled_now(), &want_workspace(4))
            .unwrap();
        assert_eq!(ticket.rule, Some(slot % 8));
        adapter.cancel(ticket);
    }
    let names: std::collections::BTreeSet<String> = fake
        .requests()
        .iter()
        .filter(|r| is_rule(r))
        .filter_map(|r| r.split('"').nth(1).map(str::to_owned))
        .collect();
    assert_eq!(names.len(), 8);
}

#[test]
fn the_worker_sets_the_rule_before_the_window_shows_and_keeps_its_ticket() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).on(4, "4")]));
    let env = fake.env.clone();
    let (woke, wakes) = std::sync::mpsc::channel();
    let worker = Worker::start(
        move || {
            let adapter: Box<dyn Placer + Send> = Box::new(
                Hyprland::connect_within(&env, Guard::current(), PID, APP, PATIENT).unwrap(),
            );
            adapter
        },
        move || {
            let _ = woke.send(());
        },
    )
    .unwrap();
    let next = |worker: &Worker| -> Vec<Report> {
        loop {
            wakes
                .recv_timeout(PATIENT)
                .expect("the worker wakes the shell");
            let got = worker.reports();
            if !got.is_empty() {
                return got;
            }
        }
    };
    let first = next(&worker);
    assert!(matches!(&first[..], [Report::State { caps, .. }] if caps.sets_before_show()));

    worker.rule(1, titled_now(), want_workspace(4));
    assert_eq!(next(&worker), [Report::Ruled { key: 1, set: true }]);
    // On screen: the ticket that was kept is used; no second rule.
    worker.place(1, Expect::now(), Placement::default());
    fake.emit(&format!("openwindow>>{ADDR:x},4,{APP},{TOKEN_TITLE}"));
    let placed = next(&worker);
    let [Report::Placed { key: 1, done }] = &placed[..] else {
        panic!("{placed:?}");
    };
    assert_eq!(done.workspace, Part::Applied);
    let requests = fake.requests();
    assert_eq!(requests.iter().filter(|r| is_rule(r)).count(), 1);
    assert_eq!(requests.iter().filter(|r| is_rule_off(r)).count(), 1);

    // A window that closes before it is on screen.
    worker.rule(2, titled_now(), want_workspace(4));
    assert_eq!(next(&worker), [Report::Ruled { key: 2, set: true }]);
    worker.cancel(2);
    assert_eq!(
        next(&worker),
        [Report::Unplaced {
            key: 2,
            error: PlaceError::NotFound
        }]
    );
    assert_eq!(fake.requests().iter().filter(|r| is_rule_off(r)).count(), 2);

    // A workspace name that may not be sent: no rule, and the window hears
    // why once it is on screen.
    let bad = Placement {
        workspace: Some(ws("two words", None)),
        ..Placement::default()
    };
    worker.rule(4, titled_now(), bad);
    assert_eq!(next(&worker), [Report::Ruled { key: 4, set: false }]);
    worker.place(4, Expect::now(), Placement::default());
    assert_eq!(
        next(&worker),
        [Report::Unplaced {
            key: 4,
            error: PlaceError::BadName
        }]
    );

    // The shell gives the adapter up while a rule waits: the stop undoes it.
    worker.rule(3, titled_now(), want_workspace(4));
    assert_eq!(next(&worker), [Report::Ruled { key: 3, set: true }]);
    drop(worker);
    let until = Instant::now() + PATIENT;
    while fake.requests().iter().filter(|r| is_rule_off(r)).count() < 3 {
        assert!(Instant::now() < until, "the rule was left on");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_older_version_gets_the_adapter_without_a_socket() {
    let fake = Fake::start(Box::new(|request| match request {
        "j/version" => text(VERSION_054),
        _ => ok(),
    }));
    let old = Version {
        major: 0,
        minor: 54,
        patch: 2,
    };
    let refused = Hyprland::connect_within(&fake.env, Guard::current(), PID, APP, PATIENT);
    assert_eq!(refused.err(), Some((Limit::TooOld, Some(old))));
    // The events were never connected to.
    assert!(!fake.event_connections());

    // The public way in gives the adapter that uses the toolkit alone.
    let adapter = crate::open(&fake.env, PID, APP, None);
    let desktop = adapter.desktop();
    assert_eq!(desktop.kind, DesktopKind::Hyprland);
    assert_eq!(desktop.limit, Some(Limit::TooOld));
    assert_eq!(desktop.version, Some(old));
    assert_eq!(adapter.caps(), Caps::toolkit());
    assert!(adapter.events().is_none());
    assert!(
        crate::describe(&desktop, &adapter.caps())
            .starts_with("This version of Hyprland is older than 0.56")
    );
    assert!(fake.requests().iter().all(|r| r == "j/version"));
}

#[test]
fn a_version_that_cannot_be_read_gets_the_adapter_without_a_socket() {
    for reply in ["", "ok", "{}", r#"{"version":"new"}"#, r#"["0.57.2"]"#] {
        let reply = reply.to_owned();
        let fake = Fake::start(Box::new(move |_| text(&reply)));
        let refused = Hyprland::connect_within(&fake.env, Guard::current(), PID, APP, PATIENT);
        assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));
        assert!(!fake.event_connections());
    }
}

/// The number after `key = ` in a request.
fn number_after(request: &str, key: &str) -> Option<i64> {
    let rest = request.split_once(&format!("{key} = "))?.1;
    let end = rest
        .find(|c: char| c != '-' && !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// A desktop whose resize keeps the window's centre and whose move puts
/// the top left corner where asked, as Hyprland 0.57 was measured to do.
fn keeps_the_centre(wins: Vec<Win>) -> Script {
    world(wins, |wins, request| {
        let w = &mut wins[0];
        let x = number_after(request, "x");
        let y = number_after(request, "y");
        if request.contains("workspace = \"4\"") {
            w.workspace = (4, "4");
        } else if request.contains(".float(") {
            w.floating = true;
        } else if request.contains(".resize(")
            && let (Some(width), Some(height)) = (x, y)
        {
            let (width, height) = (
                u32::try_from(width).unwrap(),
                u32::try_from(height).unwrap(),
            );
            let half = |old: u32, new: u32| (i64::from(old) - i64::from(new)) / 2;
            w.at = (
                w.at.0 + i32::try_from(half(w.size.0, width)).unwrap(),
                w.at.1 + i32::try_from(half(w.size.1, height)).unwrap(),
            );
            w.size = (width, height);
        } else if let (Some(x), Some(y)) = (x, y) {
            w.at = (i32::try_from(x).unwrap(), i32::try_from(y).unwrap());
        }
        ok()
    })
}

#[test]
fn a_floating_window_gets_its_size_then_its_position() {
    // Formerly the position went first; a desktop that keeps the centre
    // on a resize then put the window elsewhere.
    let fake = Fake::start(keeps_the_centre(vec![Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let want = Placement {
        workspace: Some(ws("4", Some(4))),
        monitor: None,
        floating: Some(true),
        position: Some((310, -40)),
        size: Some((900, 500)),
        state: None,
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(
        (done.workspace, done.floating, done.position, done.size),
        (Part::Applied, Part::Applied, Part::Applied, Part::Applied)
    );
    assert_eq!(
        done.facts,
        Facts {
            workspace: Some(ws("4", Some(4))),
            floating: Some(true),
            position: Some((310, -40)),
            size: Some((900, 500)),
            state: Some(Shown::Normal),
        }
    );
    let window = format!("\"address:0x{ADDR:x}\"");
    assert_eq!(
        fake.requests(),
        [
            "j/version".to_owned(),
            "j/clients".to_owned(),
            move_to(ADDR, "4"),
            format!("/dispatch hl.dsp.window.float({{ window = {window}, action = \"enable\" }})"),
            "j/clients".to_owned(),
            format!(
                "/dispatch hl.dsp.window.resize({{ window = {window}, x = 900, y = 500, relative = false }})"
            ),
            format!(
                "/dispatch hl.dsp.window.move({{ window = {window}, x = 310, y = -40, relative = false }})"
            ),
            "j/clients".to_owned(),
        ]
    );
}

#[test]
fn the_measured_window_lands_where_it_was_recorded() {
    // 24.7: a window at 100,100 of 1903x1020 resized to 500x300 alone
    // would be at 802,460; with the move after the resize it is where the
    // record says.
    let fake = Fake::start(keeps_the_centre(vec![
        Win::ours(ADDR).floating((100, 100), (1903, 1020)),
    ]));
    let mut adapter = fake.connect();
    let want = Placement {
        floating: Some(true),
        position: Some((310, 205)),
        size: Some((500, 300)),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert!(done.complete());
    assert_eq!(done.facts.position, Some((310, 205)));
    assert_eq!(done.facts.size, Some((500, 300)));
}

#[test]
fn a_size_the_desktop_refuses_does_not_hold_the_position_back() {
    let fake = Fake::start(world(
        vec![Win::ours(ADDR).floating((5, 5), (300, 200))],
        |wins, request| {
            if request.contains(".resize(") {
                return text("error: no");
            }
            if request.contains("x = 40") {
                wins[0].at = (40, 50);
            }
            ok()
        },
    ));
    let mut adapter = fake.connect();
    let want = Placement {
        floating: Some(true),
        position: Some((40, 50)),
        size: Some((640, 480)),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(
        (done.floating, done.size, done.position),
        (Part::Applied, Part::Failed, Part::Applied)
    );
    assert_eq!(done.facts.position, Some((40, 50)));
    let requests = fake.requests();
    let resize = requests.iter().position(|r| r.contains(".resize("));
    let moved = requests.iter().position(|r| r.contains("x = 40"));
    assert!(
        resize.is_some() && moved.is_some() && resize < moved,
        "{requests:?}"
    );
}

#[test]
fn a_position_without_a_size_is_still_sent() {
    let fake = Fake::start(keeps_the_centre(vec![
        Win::ours(ADDR).floating((5, 5), (300, 200)),
    ]));
    let mut adapter = fake.connect();
    let want = Placement {
        floating: Some(true),
        position: Some((70, 80)),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!((done.size, done.position), (Part::NotAsked, Part::Applied));
    assert_eq!(done.facts.position, Some((70, 80)));
    assert!(fake.requests().iter().all(|r| !r.contains(".resize(")));
}

#[test]
fn a_window_that_does_not_float_is_not_moved_about() {
    // The compositor says ok and leaves the window tiled.
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR)]));
    let mut adapter = fake.connect();
    let want = Placement {
        floating: Some(true),
        position: Some((10, 10)),
        size: Some((400, 300)),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(
        (done.floating, done.position, done.size),
        (Part::Failed, Part::Failed, Part::Failed)
    );
    for request in fake.requests() {
        assert!(!request.contains("x ="), "{request}");
    }
}

#[test]
fn a_tiled_record_leaves_a_window_alone() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).floating((5, 5), (300, 200))]));
    let mut adapter = fake.connect();
    let want = Placement {
        floating: Some(false),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.floating, Part::NotAsked);
    assert_eq!(done.facts.position, Some((5, 5)));
    assert_eq!(fake.requests(), ["j/version", "j/clients"]);
}

#[test]
fn events_tell_where_a_window_went() {
    let fake = Fake::start(world(vec![Win::ours(ADDR)], |_, _| ok()));
    let mut adapter = fake.connect();
    let nothing = Placement::default();
    let ticket = adapter.before_show(&Expect::now(), &nothing).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &nothing).unwrap();
    assert!(done.complete());
    assert_eq!(done.facts.workspace, Some(ws("1", Some(1))));
    let asked = fake.requests().len();

    // Events about other windows and events nobody knows change nothing.
    fake.emit(&format!("movewindowv2>>{OTHER:x},7,7"));
    fake.emit("workspacev2>>7,7");
    fake.emit("monitoraddedv2>>1,DP-2,A monitor");
    fake.emit(&format!("movewindowv2>>{ADDR:x},5,five"));
    let got = changes(&mut adapter);
    assert_eq!(
        got,
        [Change {
            window: done.window,
            what: What::Moved(Facts {
                workspace: Some(ws("five", Some(5))),
                floating: Some(false),
                position: None,
                size: None,
                state: Some(Shown::Normal),
            }),
        }]
    );
    // A tiled window that changed its workspace needs no request.
    assert_eq!(fake.requests().len(), asked);

    fake.emit(&format!("closewindow>>{ADDR:x}"));
    assert_eq!(
        changes(&mut adapter),
        [Change {
            window: done.window,
            what: What::Closed,
        }]
    );
    fake.emit(&format!("movewindowv2>>{ADDR:x},6,6"));
    fake.emit(&format!("closewindow>>{OTHER:x}"));
    std::thread::sleep(Duration::from_millis(50));
    assert!(adapter.poll().is_empty());
}

#[test]
fn a_window_that_starts_to_float_is_read_again() {
    let floats = Arc::new(AtomicBool::new(false));
    let seen = floats.clone();
    let fake = Fake::start(Box::new(move |request| match request {
        "j/version" => text(VERSION_057),
        "j/clients" if seen.load(Ordering::SeqCst) => {
            text(&clients(&[Win::ours(ADDR).floating((40, 50), (640, 480))]))
        }
        "j/clients" => text(&clients(&[Win::ours(ADDR)])),
        _ => ok(),
    }));
    let mut adapter = fake.connect();
    let nothing = Placement::default();
    let ticket = adapter.before_show(&Expect::now(), &nothing).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &nothing).unwrap();

    floats.store(true, Ordering::SeqCst);
    fake.emit(&format!("changefloatingmode>>{ADDR:x},1"));
    assert_eq!(
        changes(&mut adapter),
        [Change {
            window: done.window,
            what: What::Moved(Facts {
                workspace: Some(ws("1", Some(1))),
                floating: Some(true),
                position: Some((40, 50)),
                size: Some((640, 480)),
                state: Some(Shown::Normal),
            }),
        }]
    );

    fake.emit(&format!("changefloatingmode>>{ADDR:x},0"));
    let got = changes(&mut adapter);
    let What::Moved(facts) = &got[0].what else {
        panic!("{got:?}");
    };
    assert_eq!(facts.floating, Some(false));
    assert_eq!(facts.position, None);
    assert_eq!(facts.size, None);
}

#[test]
fn the_adapter_is_off_when_the_events_end() {
    let fake = Fake::with_clients("[]");
    let mut adapter = fake.connect();
    // Wait until the compositor has the connection, then close it.
    fake.emit("configreloaded>>");
    fake.hang_up();
    let until = Instant::now() + PATIENT;
    while adapter.caps() != Caps::NONE {
        assert!(Instant::now() < until);
        assert!(adapter.poll().is_empty());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(adapter.events().is_none());
    assert_eq!(
        adapter
            .before_show(&Expect::now(), &Placement::default())
            .err(),
        Some(PlaceError::Off)
    );
    assert_eq!(fake.requests(), ["j/version"]);
}

#[test]
fn a_window_that_is_on_screen_already_is_found_in_the_list() {
    // One window of ours and one of another process.
    let fake = Fake::with_clients(&clients(&[
        Win::ours(OTHER).of(PID + 1),
        Win::ours(ADDR).on(2, "2"),
    ]));
    let mut adapter = fake.connect();
    let want = want_workspace(2);
    let ticket = adapter.before_show(&Expect::mapped(), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.facts.workspace, Some(ws("2", Some(2))));

    // The same window is not found twice.
    let ticket = adapter.before_show(&Expect::mapped(), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
}

#[test]
fn two_unknown_windows_are_not_told_apart_by_guessing() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR), Win::ours(OTHER)]));
    let mut adapter = fake.connect();
    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::mapped(), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    assert_eq!(fake.requests(), ["j/version", "j/clients"]);
}

#[test]
fn a_window_that_never_announces_itself_is_not_placed() {
    let fake = Fake::with_clients("[]");
    let mut adapter = fake.connect();
    adapter.bind_wait = Duration::from_millis(120);
    let want = want_workspace(3);
    for round in 0..3 {
        assert_eq!(adapter.caps(), Caps::hyprland(), "round {round}");
        let expect = Expect::now();
        let ticket = adapter.before_show(&expect, &want).unwrap();
        // A window of another application does not count.
        fake.emit(&opened(OTHER, "another.app"));
        assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
        assert!(expect.since.elapsed() >= Duration::from_millis(120));
    }
    // Three windows in a row: the adapter stops waiting for more.
    assert_eq!(adapter.caps(), Caps::NONE);
    assert!(fake.requests().iter().all(|r| !r.contains("dispatch")));
}

#[test]
fn an_announcement_from_before_the_ticket_is_not_used() {
    let fake = Fake::start(obeys(vec![Win::ours(ADDR), Win::ours(OTHER)]));
    let mut adapter = fake.connect();
    adapter.bind_wait = Duration::from_millis(120);
    // A window of ours that nobody asked about opens and is seen.
    fake.emit(&opened(OTHER, APP));
    fake.emit("configreloaded>>");
    std::thread::sleep(Duration::from_millis(50));
    assert!(adapter.poll().is_empty());
    std::thread::sleep(Duration::from_millis(5));

    let want = want_workspace(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(fake.requests()[2], move_to(ADDR, "3"));
}

#[test]
fn the_worker_reports_what_the_adapter_does() {
    let fake = Fake::start(world(vec![Win::ours(ADDR)], |wins, request| {
        if request.contains("workspace = \"3\"") {
            wins[0].workspace = (3, "3");
        }
        ok()
    }));
    let env = fake.env.clone();
    let (woke, wakes) = std::sync::mpsc::channel();
    let worker = Worker::start(
        move || {
            let adapter: Box<dyn Placer + Send> = Box::new(
                Hyprland::connect_within(&env, Guard::current(), PID, APP, PATIENT).unwrap(),
            );
            adapter
        },
        move || {
            let _ = woke.send(());
        },
    )
    .unwrap();
    let next = |worker: &Worker| -> Vec<Report> {
        loop {
            wakes
                .recv_timeout(PATIENT)
                .expect("the worker wakes the shell");
            let got = worker.reports();
            if !got.is_empty() {
                return got;
            }
        }
    };

    let first = next(&worker);
    let [Report::State { desktop, caps }] = &first[..] else {
        panic!("{first:?}");
    };
    assert_eq!(desktop.kind, DesktopKind::Hyprland);
    assert_eq!(*caps, Caps::hyprland());

    worker.place(7, Expect::now(), want_workspace(3));
    fake.emit(&opened(ADDR, APP));
    let placed = next(&worker);
    let [Report::Placed { key: 7, done }] = &placed[..] else {
        panic!("{placed:?}");
    };
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.facts.workspace, Some(ws("3", Some(3))));

    // A name that may not be sent comes back as not placed.
    worker.place(
        8,
        Expect::now(),
        Placement {
            workspace: Some(ws("two words", None)),
            ..Placement::default()
        },
    );
    assert_eq!(
        next(&worker),
        [Report::Unplaced {
            key: 8,
            error: PlaceError::BadName
        }]
    );

    fake.emit(&format!("movewindowv2>>{ADDR:x},9,9"));
    let moved = next(&worker);
    let [Report::Changed(change)] = &moved[..] else {
        panic!("{moved:?}");
    };
    assert_eq!(change.window, done.window);

    // When the events end the shell learns that the adapter is off.
    worker.forget(done.window);
    fake.hang_up();
    let off = next(&worker);
    let [Report::State { caps, .. }] = &off[..] else {
        panic!("{off:?}");
    };
    assert_eq!(*caps, Caps::NONE);
    drop(worker);
}

#[test]
fn the_worker_serves_a_desktop_without_a_socket_too() {
    let (woke, wakes) = std::sync::mpsc::channel();
    let worker = Worker::start(
        || crate::open(&Env::default(), PID, APP, None),
        move || {
            let _ = woke.send(());
        },
    )
    .unwrap();
    wakes.recv_timeout(PATIENT).unwrap();
    let first = worker.reports();
    let [Report::State { desktop, caps }] = &first[..] else {
        panic!("{first:?}");
    };
    assert_eq!(desktop.kind, DesktopKind::Other);
    assert_eq!(*caps, Caps::toolkit());
    worker.place(1, Expect::mapped(), want_workspace(3));
    wakes.recv_timeout(PATIENT).unwrap();
    let got = worker.reports();
    let [Report::Placed { key: 1, done }] = &got[..] else {
        panic!("{got:?}");
    };
    assert_eq!(done.workspace, Part::Failed);
}

// ------------------------------------------- windows on screen already

/// A ticket for a window that is on screen already, with its title now.
fn on_screen(title: &str) -> Expect {
    Expect {
        title_now: Some(title.to_owned()),
        ..Expect::mapped()
    }
}

/// A script over a window list the test changes while it runs.
fn shared(wins: Vec<Win>) -> (Script, Arc<Mutex<Vec<Win>>>) {
    let list = Arc::new(Mutex::new(wins));
    let held = list.clone();
    let script: Script = Box::new(move |request| match request {
        "j/version" => text(VERSION_057),
        "j/clients" => text(&clients(&held.lock().unwrap())),
        _ => ok(),
    });
    (script, list)
}

const THIRD: u64 = 0x55d0_c0ab_cd00;

/// No request carries a title, whatever the titles were.
fn no_title_sent(fake: &Fake) {
    for request in fake.requests() {
        assert!(
            request == "j/version" || request == "j/clients" || request.starts_with("/dispatch "),
            "{request}"
        );
        assert!(
            !request.contains("one") && !request.contains("two"),
            "{request}"
        );
    }
}

#[test]
fn two_windows_on_screen_are_each_bound_by_their_title() {
    let fake = Fake::with_clients(&clients(&[
        Win::ours(ADDR).on(2, "2").titled("one"),
        Win::ours(OTHER).on(3, "3").titled("two"),
    ]));
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&on_screen("two"), &want).unwrap();
    let two = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(two.facts.workspace, Some(ws("3", Some(3))));
    let ticket = adapter.before_show(&on_screen("one"), &want).unwrap();
    let one = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(one.facts.workspace, Some(ws("2", Some(2))));
    assert_ne!(one.window, two.window);
    no_title_sent(&fake);
}

#[test]
fn three_windows_on_screen_are_each_bound_by_their_title() {
    let fake = Fake::with_clients(&clients(&[
        Win::ours(ADDR).on(1, "1").titled("~/src: vim"),
        Win::ours(OTHER).on(2, "2").titled("~/src: make"),
        Win::ours(THIRD).on(3, "3").titled("~/src"),
    ]));
    let mut adapter = fake.connect();
    let want = Placement::default();
    for (title, number) in [("~/src", 3), ("~/src: vim", 1), ("~/src: make", 2)] {
        let ticket = adapter.before_show(&on_screen(title), &want).unwrap();
        let done = adapter.after_show(ticket, &want).unwrap();
        assert_eq!(
            done.facts.workspace,
            Some(ws(&number.to_string(), Some(number))),
            "{title}"
        );
    }
}

#[test]
fn two_windows_with_one_title_are_bound_only_when_one_is_left() {
    let (script, list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("same"),
        Win::ours(OTHER).on(3, "3").titled("same"),
        Win::ours(THIRD).on(4, "4").titled("else"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    // Neither is guessed at.
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));

    // The program in one of them sets another title; that one is bound.
    list.lock().unwrap()[1].title = "renamed".to_owned();
    let ticket = adapter.before_show(&on_screen("renamed"), &want).unwrap();
    let renamed = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(renamed.facts.workspace, Some(ws("3", Some(3))));

    // Tried again: one window with the title is left among the unbound.
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    let same = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(same.facts.workspace, Some(ws("2", Some(2))));
}

#[test]
fn a_window_with_a_shared_title_is_bound_after_the_other_closes() {
    let (script, list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("same"),
        Win::ours(OTHER).on(3, "3").titled("same"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    list.lock().unwrap().remove(1);
    fake.emit(&format!("closewindow>>{OTHER:x}"));
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("2", Some(2))));
}

/// Polls until the adapter says an unbound window of ours is gone.
fn unbound_gone(adapter: &mut Hyprland) {
    let until = Instant::now() + PATIENT;
    loop {
        let _ = adapter.poll();
        if adapter.take_unbound_gone() {
            return;
        }
        assert!(Instant::now() < until, "no window was said to be gone");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_closed_window_the_list_still_holds_costs_no_try() {
    // 24.7, fault 3: the desktop says the window closed and its list
    // still has it for a moment.
    let (script, _list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("same"),
        Win::ours(OTHER).on(3, "3").titled("same"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    assert!(!adapter.take_unbound_gone());

    fake.emit(&format!("closewindow>>{OTHER:x}"));
    unbound_gone(&mut adapter);
    // Said once.
    assert!(!adapter.take_unbound_gone());
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("2", Some(2))));
}

#[test]
fn a_close_heard_just_before_the_retry_is_taken_into_account() {
    // The event is there, nobody polled yet: the retry reads it first.
    let (script, _list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("same"),
        Win::ours(OTHER).on(3, "3").titled("same"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    fake.emit(&format!("closewindow>>{OTHER:x}"));
    let until = Instant::now() + PATIENT;
    loop {
        let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
        match adapter.after_show(ticket, &want) {
            Ok(done) => {
                assert_eq!(done.facts.workspace, Some(ws("2", Some(2))));
                break;
            }
            // The line has not reached the adapter's socket yet.
            Err(PlaceError::NotFound) => assert!(Instant::now() < until),
            Err(other) => panic!("{other:?}"),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn only_a_window_of_ours_that_was_left_unbound_is_said_to_be_gone() {
    let (script, list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("one"),
        Win::ours(OTHER).on(3, "3").titled("same"),
        Win::ours(THIRD).on(4, "4").titled("same"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&on_screen("one"), &want).unwrap();
    let one = adapter.after_show(ticket, &want).unwrap();
    // A window nobody knows, and a bound one: not an unbound one gone.
    fake.emit("closewindow>>abcdef");
    list.lock().unwrap().remove(0);
    fake.emit(&format!("closewindow>>{ADDR:x}"));
    assert_eq!(
        changes(&mut adapter),
        [Change {
            window: one.window,
            what: What::Closed,
        }]
    );
    assert!(!adapter.take_unbound_gone());
}

#[test]
fn an_address_that_opens_again_is_a_window_again() {
    let (script, list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("same"),
        Win::ours(OTHER).on(3, "3").titled("same"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    list.lock().unwrap().remove(1);
    fake.emit(&format!("closewindow>>{OTHER:x}"));
    unbound_gone(&mut adapter);
    // The desktop gives the address to a new window of ours.
    list.lock()
        .unwrap()
        .push(Win::ours(OTHER).on(5, "5").titled("same"));
    fake.emit(&format!("openwindow>>{OTHER:x},5,{APP},same"));
    fake.emit("configreloaded>>");
    std::thread::sleep(Duration::from_millis(50));
    let _ = adapter.poll();
    let ticket = adapter.before_show(&on_screen("same"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
}

#[test]
fn the_worker_says_when_an_unbound_window_of_ours_is_gone() {
    let (script, _list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("same"),
        Win::ours(OTHER).on(3, "3").titled("same"),
    ]);
    let fake = Fake::start(script);
    let env = fake.env.clone();
    let (woke, wakes) = std::sync::mpsc::channel();
    let worker = Worker::start(
        move || {
            let adapter: Box<dyn Placer + Send> = Box::new(
                Hyprland::connect_within(&env, Guard::current(), PID, APP, PATIENT).unwrap(),
            );
            adapter
        },
        move || {
            let _ = woke.send(());
        },
    )
    .unwrap();
    let mut seen = Vec::new();
    let mut until = |worker: &Worker, want: &dyn Fn(&Report) -> bool| loop {
        if let Some(at) = seen.iter().position(want) {
            return seen.remove(at);
        }
        wakes
            .recv_timeout(PATIENT)
            .expect("the worker wakes the shell");
        seen.extend(worker.reports());
    };
    until(&worker, &|r| matches!(r, Report::State { .. }));
    worker.place(1, on_screen("same"), Placement::default());
    let got = until(&worker, &|r| matches!(r, Report::Unplaced { key: 1, .. }));
    assert_eq!(
        got,
        Report::Unplaced {
            key: 1,
            error: PlaceError::NotFound
        }
    );
    fake.emit(&format!("closewindow>>{OTHER:x}"));
    until(&worker, &|r| *r == Report::UnboundGone);
    worker.place(2, on_screen("same"), Placement::default());
    let got = until(&worker, &|r| matches!(r, Report::Placed { key: 2, .. }));
    let Report::Placed { done, .. } = got else {
        panic!("{got:?}");
    };
    assert_eq!(done.facts.workspace, Some(ws("2", Some(2))));
}

#[test]
fn a_hostile_title_does_no_harm() {
    let hostile = "a\"; os.exit() --[[ \u{1}\u{1b}[2J\n\r\u{7f} \"]] \\";
    let huge = format!("{}\"", "x\"\u{2}".repeat(3_334));
    assert!(huge.len() >= 10_000);
    let fake = Fake::with_clients(&clients(&[
        Win::ours(ADDR).on(2, "2").titled(hostile),
        Win::ours(OTHER).on(3, "3").titled(&huge),
    ]));
    let mut adapter = fake.connect();
    adapter.rule_before_show = true;
    let want = want_workspace(5);

    // The short one is compared byte for byte and found.
    let ticket = adapter.before_show(&on_screen(hostile), &want).unwrap();
    assert!(ticket.rule.is_none());
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("2", Some(2))));

    // The long one is not used on either side; the window is found as the
    // one window left.
    let expect = Expect {
        title: Some(huge.clone()),
        ..on_screen(&huge)
    };
    let ticket = adapter.before_show(&expect, &want).unwrap();
    assert!(ticket.title_now.is_none());
    assert!(ticket.rule.is_none());
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("3", Some(3))));

    for request in fake.requests() {
        assert!(!request.contains("os.exit"), "{request}");
        assert!(!request.contains("window_rule"), "{request}");
        assert!(request.len() < 256, "{request}");
        assert!(!request.bytes().any(|b| b < 0x20), "{request}");
    }
}

#[test]
fn a_window_on_screen_gets_no_rule_even_with_a_first_title() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).on(3, "3")]));
    let mut adapter = fake.connect();
    adapter.rule_before_show = true;
    let want = want_workspace(3);
    let expect = Expect {
        title: Some("t-1a2b3c".to_owned()),
        ..on_screen("sh")
    };
    let ticket = adapter.before_show(&expect, &want).unwrap();
    assert!(ticket.rule.is_none());
    adapter.after_show(ticket, &want).unwrap();
    assert!(fake.requests().iter().all(|r| !r.contains("eval")));
}

// ---------------------------------------------- the state, from the desktop

fn want_maximized(number: i32) -> Placement {
    Placement {
        state: Some(Shown::Maximized),
        ..want_workspace(number)
    }
}

fn fullscreen_calls(fake: &Fake) -> usize {
    fake.requests()
        .iter()
        .filter(|r| r.contains("hl.dsp.window.fullscreen"))
        .count()
}

#[test]
fn a_maximised_record_is_maximised_by_the_desktop_once() {
    let fake = Fake::start(world(vec![Win::ours(ADDR).on(3, "3")], |wins, request| {
        if request.contains("hl.dsp.window.fullscreen") && request.contains("\"maximized\"") {
            wins[0].fullscreen = 1;
        }
        ok()
    }));
    let mut adapter = fake.connect();
    assert_eq!(adapter.caps().state.set, crate::SetWhen::AfterShow);
    let want = want_maximized(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.state, Part::Applied);
    assert_eq!(done.facts.state, Some(Shown::Maximized));
    assert_eq!(fullscreen_calls(&fake), 1);
    assert!(fake.requests().contains(&format!(
        "/dispatch hl.dsp.window.fullscreen({{ window = \"address:0x{ADDR:x}\", mode = \"maximized\" }})"
    )));
}

#[test]
fn a_window_the_desktop_has_maximised_already_is_not_asked_again() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).on(3, "3").shown(1)]));
    let mut adapter = fake.connect();
    let want = want_maximized(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.state, Part::Applied);
    assert_eq!(fullscreen_calls(&fake), 0);
}

#[test]
fn a_maximise_the_list_does_not_show_fails_its_part() {
    let fake = Fake::with_clients(&clients(&[Win::ours(ADDR).on(3, "3")]));
    let mut adapter = fake.connect();
    let want = want_maximized(3);
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.state, Part::Failed);
    assert!(!done.complete());
}

#[test]
fn a_floating_record_floats_and_is_never_maximised() {
    let fake = Fake::start(world(vec![Win::ours(ADDR).on(2, "2")], |wins, request| {
        if request.contains("hl.dsp.window.float(") {
            wins[0].floating = true;
        }
        ok()
    }));
    let mut adapter = fake.connect();
    let want = Placement {
        floating: Some(true),
        position: Some((10, 20)),
        size: Some((640, 480)),
        ..want_workspace(2)
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&opened(ADDR, APP));
    adapter.after_show(ticket, &want).unwrap();
    let requests = fake.requests();
    assert!(requests.iter().any(|r| r.contains("hl.dsp.window.float(")));
    assert!(requests.iter().any(|r| r.contains("x = 10, y = 20")));
    assert!(requests.iter().any(|r| r.contains("hl.dsp.window.resize(")));
    assert_eq!(fullscreen_calls(&fake), 0);
}

#[test]
fn each_fullscreen_value_gives_its_state() {
    let fake = Fake::with_clients(&clients(&[
        Win::ours(ADDR).titled("a"),
        Win::ours(OTHER).titled("b").shown(1),
        Win::ours(THIRD).titled("c").shown(2),
    ]));
    let mut adapter = fake.connect();
    let want = Placement::default();
    for (title, state) in [
        ("a", Shown::Normal),
        ("b", Shown::Maximized),
        ("c", Shown::Fullscreen),
    ] {
        let ticket = adapter.before_show(&on_screen(title), &want).unwrap();
        let done = adapter.after_show(ticket, &want).unwrap();
        assert_eq!(done.facts.state, Some(state), "{title}");
    }
}

#[test]
fn a_fullscreen_event_has_every_bound_window_read_again() {
    let (script, list) = shared(vec![Win::ours(ADDR).on(2, "2")]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&Expect::mapped(), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    list.lock().unwrap()[0].fullscreen = 1;
    fake.emit("fullscreen>>1");
    let got = changes(&mut adapter);
    let [
        Change {
            window,
            what: What::Moved(facts),
        },
    ] = &got[..]
    else {
        panic!("{got:?}");
    };
    assert_eq!(*window, done.window);
    assert_eq!(facts.state, Some(Shown::Maximized));
}

#[test]
fn a_change_of_focus_reads_the_list_again_only_while_a_window_floats() {
    let (script, list) = shared(vec![Win::ours(ADDR).on(2, "2")]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&Expect::mapped(), &want).unwrap();
    adapter.after_show(ticket, &want).unwrap();
    let asked = |fake: &Fake| fake.requests().iter().filter(|r| *r == "j/clients").count();
    let before = asked(&fake);
    // A tiled window: a change of focus costs nothing.
    fake.emit(&format!("activewindowv2>>{OTHER:x}"));
    fake.emit("configreloaded>>");
    std::thread::sleep(Duration::from_millis(100));
    assert!(adapter.poll().is_empty());
    assert_eq!(asked(&fake), before);

    // It floats, and is then moved by hand: no event says so, the next
    // change of focus has it read again.
    {
        let mut wins = list.lock().unwrap();
        wins[0].floating = true;
        wins[0].at = (5, 6);
        wins[0].size = (300, 200);
    }
    fake.emit(&format!("changefloatingmode>>{ADDR:x},1"));
    let got = changes(&mut adapter);
    assert!(
        matches!(&got[..], [Change { what: What::Moved(f), .. }] if f.position == Some((5, 6)))
    );
    list.lock().unwrap()[0].at = (70, 80);
    fake.emit(&format!("activewindowv2>>{OTHER:x}"));
    let got = changes(&mut adapter);
    assert!(
        matches!(&got[..], [Change { what: What::Moved(f), .. }] if f.position == Some((70, 80))),
        "{got:?}"
    );
    // Nothing differs at the next change: nothing is reported.
    let after = asked(&fake);
    fake.emit(&format!("activewindowv2>>{ADDR:x}"));
    std::thread::sleep(Duration::from_millis(100));
    assert!(adapter.poll().is_empty());
    assert_eq!(asked(&fake), after + 1);
}

// ------------------------------------- the state at the end of a run

/// A desktop that maximises the window a `fullscreen` call names, unless
/// `refuse` says not, and keeps one maximised window per workspace. As
/// measured on Hyprland 0.57.2, maximising a window that does not have
/// the focus while another window of its workspace has it leaves no
/// window with the focus; a `focus` call gives the window it names the
/// focus.
fn maximises(wins: Vec<Win>, refuse: bool) -> Script {
    world(wins, move |wins, request| {
        let named = |wins: &[Win]| {
            wins.iter()
                .position(|w| request.contains(&format!("address:0x{:x}\"", w.address)))
        };
        if request.contains("hl.dsp.window.fullscreen") {
            if refuse {
                return ok();
            }
            let Some(at) = named(wins) else {
                return text("error: no such window");
            };
            let workspace = wins[at].workspace;
            let had_focus = wins[at].active;
            for w in wins.iter_mut() {
                if w.workspace == workspace {
                    w.fullscreen = 0;
                    w.active &= had_focus;
                }
            }
            wins[at].fullscreen = 1;
        } else if request.contains("hl.dsp.focus(") {
            let Some(at) = named(wins) else {
                return text("error: no such window");
            };
            for w in wins.iter_mut() {
                w.active = false;
            }
            wins[at].active = true;
        }
        ok()
    })
}

/// Binds the window at `address`, shown right after the ticket.
fn bind(fake: &Fake, adapter: &mut Hyprland, address: u64, want: &Placement) -> crate::Done {
    let ticket = adapter.before_show(&Expect::now(), want).unwrap();
    fake.emit(&opened(address, APP));
    adapter.after_show(ticket, want).unwrap()
}

#[test]
fn the_first_of_two_windows_is_maximised_after_the_second_was_answered() {
    // 24.7, fault 2: A was maximised, B opens on its workspace after it.
    let fake = Fake::start(maximises(
        vec![Win::ours(ADDR).on(1, "1"), Win::ours(OTHER).on(1, "1")],
        false,
    ));
    let mut adapter = fake.connect();
    // The run hands A over without its state, then B.
    let a = bind(&fake, &mut adapter, ADDR, &want_workspace(1));
    let b = bind(&fake, &mut adapter, OTHER, &want_workspace(1));
    assert_eq!(a.state, Part::NotAsked);
    assert_eq!(fullscreen_calls(&fake), 0);
    let answered = fake.requests().len();

    let parts = adapter.set_states(&[(a.window, Shown::Maximized)]);
    assert_eq!(parts, [Part::Applied]);
    let window = format!("\"address:0x{ADDR:x}\"");
    // The list first, then the call, then the list again; all after B.
    // The active window is read before the call; none is active here.
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            format!(
                "/dispatch hl.dsp.window.fullscreen({{ window = {window}, mode = \"maximized\" }})"
            ),
            "j/clients".to_owned(),
        ]
    );
    assert_ne!(a.window, b.window);
}

#[test]
fn the_shell_is_told_once_that_a_window_was_maximised_at_the_end() {
    // The window's record is written from what the shell is told: without
    // this the record would keep "not maximised" from the window's own
    // answer, and the next start would open it tiled.
    let fake = Fake::start(maximises(
        vec![Win::ours(ADDR).on(1, "1"), Win::ours(OTHER).on(1, "1")],
        false,
    ));
    let mut adapter = fake.connect();
    let a = bind(&fake, &mut adapter, ADDR, &want_workspace(1));
    bind(&fake, &mut adapter, OTHER, &want_workspace(1));
    assert_ne!(a.facts.state, Some(Shown::Maximized));
    assert_eq!(
        adapter.set_states(&[(a.window, Shown::Maximized)]),
        [Part::Applied]
    );
    let got = adapter.poll();
    let [
        Change {
            window,
            what: What::Moved(facts),
        },
    ] = &got[..]
    else {
        panic!("{got:?}");
    };
    assert_eq!(*window, a.window);
    assert_eq!(facts.state, Some(Shown::Maximized));
    // The desktop's own event for the call comes afterwards and finds
    // nothing new: no second report.
    fake.emit("fullscreen>>1");
    fake.emit("configreloaded>>");
    std::thread::sleep(Duration::from_millis(100));
    assert!(adapter.poll().is_empty());
}

#[test]
fn a_window_the_list_shows_maximised_at_the_end_is_not_asked_again() {
    // The call toggles: the list decides.
    let fake = Fake::start(maximises(vec![Win::ours(ADDR).on(1, "1").shown(1)], false));
    let mut adapter = fake.connect();
    let a = bind(&fake, &mut adapter, ADDR, &want_workspace(1));
    assert_eq!(
        adapter.set_states(&[(a.window, Shown::Maximized)]),
        [Part::Applied]
    );
    assert_eq!(fullscreen_calls(&fake), 0);
}

#[test]
fn of_two_maximised_windows_on_one_workspace_the_later_one_wins() {
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1"),
            Win::ours(THIRD).on(2, "2"),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let a = bind(&fake, &mut adapter, ADDR, &want_workspace(1));
    let b = bind(&fake, &mut adapter, OTHER, &want_workspace(1));
    let c = bind(&fake, &mut adapter, THIRD, &want_workspace(2));
    let parts = adapter.set_states(&[
        (a.window, Shown::Maximized),
        (b.window, Shown::Maximized),
        (c.window, Shown::Maximized),
    ]);
    // A is taken over by B, which is not an error.
    assert_eq!(parts, [Part::NotAsked, Part::Applied, Part::Applied]);
    let requests = fake.requests();
    let calls: Vec<&String> = requests
        .iter()
        .filter(|r| r.contains("hl.dsp.window.fullscreen"))
        .collect();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].contains(&format!("0x{OTHER:x}")));
    assert!(calls[1].contains(&format!("0x{THIRD:x}")));
}

// ------------------------- the focus after a maximise at the end of a run

/// A window of another program.
const FOREIGN: u64 = 0x55d0_c0f0_0d00;

/// The maximise call for the window at `address`.
fn maximise_call(address: u64) -> String {
    format!(
        "/dispatch hl.dsp.window.fullscreen({{ window = \"address:0x{address:x}\", mode = \"maximized\" }})"
    )
}

/// The focus call for the window at `address`.
fn focus_call(address: u64) -> String {
    format!("/dispatch hl.dsp.focus({{ window = \"address:0x{address:x}\" }})")
}

fn focus_calls(fake: &Fake) -> Vec<String> {
    fake.requests()
        .into_iter()
        .filter(|r| r.contains("hl.dsp.focus("))
        .collect()
}

fn active_reads(fake: &Fake) -> usize {
    fake.requests()
        .iter()
        .filter(|r| *r == "j/activewindow")
        .count()
}

/// `inner`, except for the requests `first` answers itself.
fn answering(
    mut inner: Script,
    mut first: impl FnMut(&str) -> Option<Answer> + Send + 'static,
) -> Script {
    Box::new(move |request| first(request).unwrap_or_else(|| inner(request)))
}

/// Binds every window of `ours` (on workspace 1 unless the window says
/// otherwise) in this order, and says how many requests came before the
/// states are asked for.
fn bind_all(
    fake: &Fake,
    adapter: &mut Hyprland,
    ours: &[(u64, i32)],
) -> (Vec<crate::Handle>, usize) {
    let handles = ours
        .iter()
        .map(|&(address, workspace)| {
            bind(fake, adapter, address, &want_workspace(workspace)).window
        })
        .collect();
    (handles, fake.requests().len())
}

#[test]
fn a_window_maximised_at_the_end_takes_the_focus_from_another_of_its_workspace() {
    // 24.7: A maximised, B tiled and active on workspace 1.
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1").active(),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    let parts = adapter.set_states(&[(h[0], Shown::Maximized)]);
    assert_eq!(parts, [Part::Applied]);
    // The active window before the call, the focus after the list was
    // read again.
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
            "j/clients".to_owned(),
            focus_call(ADDR),
        ]
    );
}

#[test]
fn a_window_maximised_at_the_end_that_had_the_focus_is_not_focused_again() {
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1").active(),
            Win::ours(OTHER).on(1, "1"),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Applied]
    );
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
            "j/clients".to_owned(),
        ]
    );
}

#[test]
fn a_window_maximised_on_another_workspace_than_the_active_one_is_not_focused() {
    // Focusing it would change the workspace in view.
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(2, "2").active(),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 2)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Applied]
    );
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
            "j/clients".to_owned(),
        ]
    );
}

#[test]
fn of_two_windows_maximised_on_two_workspaces_only_the_one_beside_the_active_window_is_focused() {
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1").active(),
            Win::ours(THIRD).on(2, "2"),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1), (THIRD, 2)]);
    let parts = adapter.set_states(&[(h[0], Shown::Maximized), (h[2], Shown::Maximized)]);
    assert_eq!(parts, [Part::Applied, Part::Applied]);
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
            maximise_call(THIRD),
            "j/clients".to_owned(),
            focus_call(ADDR),
        ]
    );
}

#[test]
fn the_focus_is_taken_back_from_another_programs_window_on_the_same_workspace() {
    let fake = Fake::start(maximises(
        vec![
            Win::ours(FOREIGN).of(999).on(1, "1").active(),
            Win::ours(ADDR).on(1, "1"),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Applied]
    );
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
            "j/clients".to_owned(),
            focus_call(ADDR),
        ]
    );
}

#[test]
fn no_window_active_or_an_answer_that_names_none_gives_no_focus() {
    // What Hyprland answers with no window active is not documented: an
    // empty object, nothing, text, a broken object, a list, an object
    // without an address.
    for answer in [
        None,
        Some(""),
        Some("Invalid"),
        Some("{\"address\": \"0x55d0c0ffee00\""),
        Some("[]"),
        Some("{\"address\": \"0x0\", \"workspace\": {\"id\": 1, \"name\": \"1\"}}"),
        Some("{\"workspace\": {\"id\": 1, \"name\": \"1\"}}"),
    ] {
        let inner = maximises(
            vec![Win::ours(ADDR).on(1, "1"), Win::ours(OTHER).on(1, "1")],
            false,
        );
        let fake = Fake::start(answering(inner, move |request| {
            answer.filter(|_| request == "j/activewindow").map(text)
        }));
        let mut adapter = fake.connect();
        let (h, _) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
        assert_eq!(
            adapter.set_states(&[(h[0], Shown::Maximized)]),
            [Part::Applied],
            "{answer:?}"
        );
        assert_eq!(active_reads(&fake), 1, "{answer:?}");
        assert_eq!(fullscreen_calls(&fake), 1, "{answer:?}");
        assert!(focus_calls(&fake).is_empty(), "{answer:?}");
        // An answer that is not the documented shape is no failure of the
        // adapter: it still takes requests.
        assert_ne!(adapter.caps(), Caps::NONE, "{answer:?}");
    }
}

#[test]
fn a_window_maximised_already_needs_neither_the_active_window_nor_the_focus() {
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1").shown(1),
            Win::ours(OTHER).on(1, "1").active(),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Applied]
    );
    assert_eq!(fake.requests()[answered..], ["j/clients".to_owned()]);
}

#[test]
fn a_maximise_that_is_refused_or_not_shown_gives_no_focus() {
    // Taken, but the list does not show the window maximised after it.
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1").active(),
        ],
        true,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Failed]
    );
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
            "j/clients".to_owned(),
        ]
    );

    // Refused by the desktop.
    let inner = maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1").active(),
        ],
        false,
    );
    let fake = Fake::start(answering(inner, |request| {
        request
            .contains("hl.dsp.window.fullscreen")
            .then(|| text("error: not now"))
    }));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Failed]
    );
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
        ]
    );
}

#[test]
fn a_refused_focus_call_leaves_the_state_applied() {
    let inner = maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1").active(),
        ],
        false,
    );
    let fake = Fake::start(answering(inner, |request| {
        request
            .contains("hl.dsp.focus(")
            .then(|| text("error: not now"))
    }));
    let mut adapter = fake.connect();
    let (h, _) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Applied]
    );
    assert_eq!(focus_calls(&fake), [focus_call(ADDR)]);
    assert_ne!(adapter.caps(), Caps::NONE);
    // The shell is still told that the window is maximised.
    let got = adapter.poll();
    assert!(
        matches!(
            &got[..],
            [Change { window, what: What::Moved(f) }]
                if *window == h[0] && f.state == Some(Shown::Maximized)
        ),
        "{got:?}"
    );
}

#[test]
fn a_list_that_cannot_be_read_after_the_maximise_gives_no_focus() {
    let inner = maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1").active(),
        ],
        false,
    );
    let mut called = false;
    let fake = Fake::start(answering(inner, move |request| {
        called |= request.contains("hl.dsp.window.fullscreen");
        (called && request == "j/clients").then(|| text("not a list"))
    }));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    // The part keeps the word of the call, as before.
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Maximized)]),
        [Part::Applied]
    );
    assert_eq!(
        fake.requests()[answered..],
        [
            "j/clients".to_owned(),
            "j/activewindow".to_owned(),
            maximise_call(ADDR),
            "j/clients".to_owned(),
        ]
    );
}

#[test]
fn nothing_to_maximise_reads_no_active_window() {
    let fake = Fake::start(maximises(
        vec![
            Win::ours(ADDR).on(1, "1"),
            Win::ours(OTHER).on(1, "1").active(),
        ],
        false,
    ));
    let mut adapter = fake.connect();
    let (h, answered) = bind_all(&fake, &mut adapter, &[(ADDR, 1), (OTHER, 1)]);
    assert_eq!(
        adapter.set_states(&[(h[0], Shown::Normal), (h[1], Shown::Fullscreen)]),
        [Part::NotAsked, Part::NotAsked]
    );
    assert!(adapter.set_states(&[]).is_empty());
    assert!(
        fake.requests()[answered..].iter().all(|r| r == "j/clients"),
        "{:?}",
        &fake.requests()[answered..]
    );
    assert_eq!(active_reads(&fake), 0);
    assert!(focus_calls(&fake).is_empty());
}

#[test]
fn a_state_the_list_does_not_show_at_the_end_fails() {
    let fake = Fake::start(maximises(vec![Win::ours(ADDR).on(1, "1")], true));
    let mut adapter = fake.connect();
    let a = bind(&fake, &mut adapter, ADDR, &want_workspace(1));
    assert_eq!(
        adapter.set_states(&[(a.window, Shown::Maximized)]),
        [Part::Failed]
    );
    assert_eq!(fullscreen_calls(&fake), 1);
}

#[test]
fn a_window_gone_before_the_end_and_a_state_not_set_are_not_asked() {
    let (script, list) = shared(vec![
        Win::ours(ADDR).on(1, "1"),
        Win::ours(OTHER).on(1, "1"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let a = bind(&fake, &mut adapter, ADDR, &want_workspace(1));
    let b = bind(&fake, &mut adapter, OTHER, &want_workspace(1));
    // A closes; the list no longer has it.
    list.lock().unwrap().remove(0);
    let parts = adapter.set_states(&[(a.window, Shown::Maximized), (b.window, Shown::Normal)]);
    assert_eq!(parts, [Part::NotAsked, Part::NotAsked]);
    assert_eq!(fullscreen_calls(&fake), 0);
}

#[test]
fn an_adapter_that_is_off_sets_no_state_at_the_end() {
    let fake = Fake::start(maximises(vec![Win::ours(ADDR).on(1, "1")], false));
    let mut adapter = fake.connect();
    let a = bind(&fake, &mut adapter, ADDR, &want_workspace(1));
    fake.emit("configreloaded>>");
    fake.hang_up();
    let until = Instant::now() + PATIENT;
    while adapter.caps() != Caps::NONE {
        assert!(Instant::now() < until);
        let _ = adapter.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        adapter.set_states(&[(a.window, Shown::Maximized)]),
        [Part::Failed]
    );
}

#[test]
fn the_worker_asks_for_the_states_at_the_end_of_a_run() {
    let fake = Fake::start(maximises(
        vec![Win::ours(ADDR).on(1, "1"), Win::ours(OTHER).on(1, "1")],
        false,
    ));
    let env = fake.env.clone();
    let (woke, wakes) = std::sync::mpsc::channel();
    let worker = Worker::start(
        move || {
            let adapter: Box<dyn Placer + Send> = Box::new(
                Hyprland::connect_within(&env, Guard::current(), PID, APP, PATIENT).unwrap(),
            );
            adapter
        },
        move || {
            let _ = woke.send(());
        },
    )
    .unwrap();
    let mut seen = Vec::new();
    let mut until = |worker: &Worker, want: &dyn Fn(&Report) -> bool| loop {
        if let Some(at) = seen.iter().position(want) {
            return seen.remove(at);
        }
        wakes
            .recv_timeout(PATIENT)
            .expect("the worker wakes the shell");
        seen.extend(worker.reports());
    };
    until(&worker, &|r| matches!(r, Report::State { .. }));
    let mut handles = Vec::new();
    for (key, address) in [(1, ADDR), (2, OTHER)] {
        worker.place(key, Expect::now(), want_workspace(1));
        fake.emit(&opened(address, APP));
        let got = until(
            &worker,
            &|r| matches!(r, Report::Placed { key: k, .. } if *k == key),
        );
        let Report::Placed { done, .. } = got else {
            panic!("{got:?}");
        };
        handles.push(done.window);
    }
    assert_eq!(fullscreen_calls(&fake), 0);
    worker.states(3, vec![(handles[0], Shown::Maximized)]);
    let got = until(&worker, &|r| matches!(r, Report::States { .. }));
    assert_eq!(
        got,
        Report::States {
            key: 3,
            parts: vec![(handles[0], Part::Applied)],
        }
    );
    assert_eq!(fullscreen_calls(&fake), 1);
    // The shell also hears what the window is now, for its record.
    let got = until(&worker, &|r| matches!(r, Report::Changed(_)));
    assert!(
        matches!(
            &got,
            Report::Changed(Change { window, what: What::Moved(facts) })
                if *window == handles[0] && facts.state == Some(Shown::Maximized)
        ),
        "{got:?}"
    );
}

#[test]
fn a_bound_window_the_shell_let_go_of_wakes_the_retry_when_it_closes() {
    // The shell forgets a window as it closes, before the desktop's
    // `closewindow`: that event is the one that says the list is free of
    // it.
    let (script, _list) = shared(vec![
        Win::ours(ADDR).on(2, "2").titled("one"),
        Win::ours(OTHER).on(3, "3").titled("same"),
        Win::ours(THIRD).on(4, "4").titled("same"),
    ]);
    let fake = Fake::start(script);
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter.before_show(&on_screen("one"), &want).unwrap();
    let one = adapter.after_show(ticket, &want).unwrap();
    adapter.forget(one.window);
    assert!(!adapter.take_unbound_gone());
    fake.emit(&format!("closewindow>>{ADDR:x}"));
    unbound_gone(&mut adapter);
}
