//! The sway adapter against a window manager that is not there: one
//! socket in a private folder, owned by the test, that speaks the i3-ipc
//! frame and answers with what the test tells it to. No test reads the
//! process environment or touches a socket outside its own folder. The
//! i3 tests use the same stand-in.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::i3ipc::{self, MAGIC, Message, WINDOW_EVENT};
use crate::socket::Guard;
use crate::sway::Sway;
use crate::{
    Caps, Change, Desktop, DesktopKind, Env, Expect, Facts, Limit, MAX_REPLY_BYTES, Part,
    PlaceError, Placement, Placer, Report, Version, What, Worker, Workspace,
};

const APP: &str = "test.app.Terminal";
const PID: u32 = 4242;
const SOCKET: &str = "sway-ipc.1000.4321.sock";

/// Long enough for a loaded machine; a test that wants a reply to be
/// late sets its own.
pub(crate) const PATIENT: Duration = Duration::from_secs(20);

const VERSION: &str = r#"{"human_readable":"1.12","variant":"sway","major":1,"minor":12,"patch":0,"loaded_config_file_name":"/etc/sway/config"}"#;

/// What the window manager does with one request.
pub(crate) enum Answer {
    /// A reply of the request's own type.
    Reply(String),
    /// A frame of this type.
    Typed(u32, Vec<u8>),
    /// Bytes as they are, header and all.
    Raw(Vec<u8>),
    /// An event first, then the reply.
    EventFirst(String),
    /// It reads the request and never answers.
    Silence,
}

pub(crate) fn reply(s: &str) -> Answer {
    Answer::Reply(s.to_owned())
}

pub(crate) fn success() -> Answer {
    reply(r#"[{"success":true}]"#)
}

pub(crate) type Script = Box<dyn FnMut(u32, &str) -> Answer + Send>;

/// One request as the window manager read it: its type, its payload and
/// the bytes of the whole frame.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub(crate) kind: u32,
    pub(crate) payload: String,
    pub(crate) bytes: Vec<u8>,
}

struct Shared {
    stop: AtomicBool,
    requests: Mutex<Vec<Request>>,
    events: Mutex<Option<UnixStream>>,
    connected: Condvar,
    silent: Mutex<Vec<UnixStream>>,
}

pub(crate) struct Fake {
    pub(crate) root: PathBuf,
    /// The socket, in `root` or in a folder of it.
    pub(crate) socket: PathBuf,
    pub(crate) env: Env,
    shared: Arc<Shared>,
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A private runtime folder.
pub(crate) fn runtime_dir() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "sw-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn env_for(root: &Path) -> Env {
    Env {
        runtime_dir: Some(root.to_owned()),
        hyprland: None,
        sway: Some(root.join(SOCKET)),
        i3: Some(root.join(SOCKET)),
        current_desktop: Some("sway".to_owned()),
        x11: false,
        wayland: true,
    }
}

fn frame(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(payload);
    out
}

/// Reads one frame; `None` when the stream ends first.
fn read_frame(stream: &mut UnixStream) -> Option<Request> {
    let mut header = [0u8; 14];
    stream.read_exact(&mut header).ok()?;
    let len = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
    let kind = u32::from_ne_bytes(header[10..14].try_into().unwrap());
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).ok()?;
    let mut bytes = header.to_vec();
    bytes.extend_from_slice(&payload);
    Some(Request {
        kind,
        payload: String::from_utf8_lossy(&payload).into_owned(),
        bytes,
    })
}

impl Fake {
    fn start(script: Script) -> Self {
        Self::start_at(script, SOCKET)
    }

    /// The stand-in with its socket at `at` under a fresh runtime folder;
    /// a folder in `at` is made with mode 0700.
    pub(crate) fn start_at(mut script: Script, at: &str) -> Self {
        let root = runtime_dir();
        let socket = root.join(at);
        if let Some(dir) = socket.parent().filter(|d| *d != root) {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let listener = UnixListener::bind(&socket).unwrap();
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            requests: Mutex::new(Vec::new()),
            events: Mutex::new(None),
            connected: Condvar::new(),
            silent: Mutex::new(Vec::new()),
        });
        let s = shared.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if s.stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(PATIENT));
                let Some(request) = read_frame(&mut stream) else {
                    continue;
                };
                s.requests.lock().unwrap().push(request.clone());
                let answer = script(request.kind, &request.payload);
                let subscribe = request.kind == Message::Subscribe.code();
                let bytes = match answer {
                    Answer::Reply(text) => frame(request.kind, text.as_bytes()),
                    Answer::Typed(kind, bytes) => frame(kind, &bytes),
                    Answer::Raw(bytes) => bytes,
                    Answer::EventFirst(text) => {
                        let mut out = frame(WINDOW_EVENT, b"{\"change\":\"focus\"}");
                        out.extend_from_slice(&frame(request.kind, text.as_bytes()));
                        out
                    }
                    Answer::Silence => {
                        s.silent.lock().unwrap().push(stream);
                        continue;
                    }
                };
                let _ = stream.write_all(&bytes);
                if subscribe {
                    *s.events.lock().unwrap() = Some(stream);
                    s.connected.notify_all();
                }
            }
        });
        Self {
            env: env_for(&root),
            root,
            socket,
            shared,
        }
    }

    fn connect(&self) -> Sway {
        Sway::connect_within(&self.env, Guard::current(), PID, APP, PATIENT)
            .expect("the adapter connects to the test's own socket")
    }

    /// Sends one window event to the adapter.
    pub(crate) fn emit(&self, payload: &str) {
        let mut events = self.shared.events.lock().unwrap();
        let until = Instant::now() + PATIENT;
        while events.is_none() {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the adapter never subscribed");
            events = self.shared.connected.wait_timeout(events, left).unwrap().0;
        }
        let stream = events.as_mut().unwrap();
        stream
            .write_all(&frame(WINDOW_EVENT, payload.as_bytes()))
            .unwrap();
    }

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
            assert!(!left.is_zero(), "the adapter never subscribed");
            events = self.shared.connected.wait_timeout(events, left).unwrap().0;
        }
        let _ = events.take();
    }

    pub(crate) fn requests(&self) -> Vec<Request> {
        self.shared.requests.lock().unwrap().clone()
    }

    /// The requests as (type, payload), without the version request and
    /// the subscription.
    pub(crate) fn asked(&self) -> Vec<(u32, String)> {
        self.requests()
            .into_iter()
            .skip(2)
            .map(|r| (r.kind, r.payload))
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Clone)]
pub(crate) struct Win {
    id: u64,
    pid: u32,
    app: &'static str,
    /// The X11 id i3 gives; 0 writes `null`, as sway does for a Wayland
    /// window.
    window: u32,
    workspace: String,
    output: String,
    floating: bool,
    rect: (i32, i32, u32, u32),
    title: String,
}

impl Win {
    fn ours(id: u64) -> Self {
        Self {
            id,
            pid: PID,
            app: APP,
            window: 0,
            workspace: "1".to_owned(),
            output: "DP-1".to_owned(),
            floating: false,
            rect: (0, 30, 960, 1050),
            title: "a title, with; words".to_owned(),
        }
    }

    fn titled(mut self, title: &str) -> Self {
        self.title = title.to_owned();
        self
    }

    /// An i3 window: X11 id `window`, no process id.
    pub(crate) fn x(id: u64, window: u32) -> Self {
        Self {
            pid: 0,
            app: "",
            window,
            ..Self::ours(id)
        }
    }

    fn of(mut self, pid: u32) -> Self {
        self.pid = pid;
        self
    }

    pub(crate) fn on(mut self, workspace: &str) -> Self {
        self.workspace = workspace.to_owned();
        self
    }
}

/// A tree in the documented shape: outputs, their workspaces, the
/// windows in `nodes` or `floating_nodes`, with fields the adapter does
/// not read and other programs' titles.
pub(crate) fn tree(wins: &[Win]) -> String {
    let mut outputs: Vec<&str> = vec!["DP-1", "HDMI-A-1"];
    for w in wins {
        if !outputs.contains(&w.output.as_str()) {
            outputs.push(&w.output);
        }
    }
    let mut out_nodes = Vec::new();
    for (oi, output) in outputs.iter().enumerate() {
        let mut spaces: Vec<&str> = Vec::new();
        for w in wins.iter().filter(|w| w.output == *output) {
            if !spaces.contains(&w.workspace.as_str()) {
                spaces.push(&w.workspace);
            }
        }
        let mut ws_nodes = Vec::new();
        for (wi, space) in spaces.iter().enumerate() {
            let view = |w: &Win| {
                format!(
                    r#"{{"id":{},"name":{},"type":"{}","pid":{},"app_id":"{}","window":{},"shell":"xdg_shell","focused":false,"visible":true,"rect":{{"x":{},"y":{},"width":{},"height":{}}},"marks":[],"nodes":[],"floating_nodes":[]}}"#,
                    w.id,
                    serde_json::to_string(&w.title).unwrap(),
                    if w.floating { "floating_con" } else { "con" },
                    w.pid,
                    w.app,
                    if w.window == 0 {
                        "null".to_owned()
                    } else {
                        w.window.to_string()
                    },
                    w.rect.0,
                    w.rect.1,
                    w.rect.2,
                    w.rect.3
                )
            };
            let here = |floating: bool| {
                wins.iter()
                    .filter(|w| {
                        w.output == *output && w.workspace == *space && w.floating == floating
                    })
                    .map(view)
                    .collect::<Vec<_>>()
                    .join(",")
            };
            ws_nodes.push(format!(
                r#"{{"id":{},"name":"{space}","type":"workspace","layout":"splith","nodes":[{}],"floating_nodes":[{}]}}"#,
                1000 + oi * 100 + wi,
                here(false),
                here(true)
            ));
        }
        out_nodes.push(format!(
            r#"{{"id":{},"name":"{output}","type":"output","active":true,"nodes":[{}],"floating_nodes":[]}}"#,
            100 + oi,
            ws_nodes.join(",")
        ));
    }
    format!(
        r#"{{"id":1,"name":"root","type":"root","rect":{{"x":0,"y":0,"width":3840,"height":1080}},"nodes":[{}],"floating_nodes":[]}}"#,
        out_nodes.join(",")
    )
}

fn new_event(id: u64, pid: u32, app: &str) -> String {
    format!(
        r#"{{"change":"new","container":{{"id":{id},"name":null,"type":"con","rect":{{"x":0,"y":0,"width":0,"height":0}},"focused":false,"window":null,"pid":{pid},"app_id":"{app}","nodes":[],"floating_nodes":[]}}}}"#
    )
}

fn event(change: &str, id: u64) -> String {
    format!(
        r#"{{"change":"{change}","container":{{"id":{id},"type":"con","pid":{PID},"app_id":"{APP}"}}}}"#
    )
}

/// The quoted argument at the end of `command`.
fn last_quoted(command: &str) -> Option<String> {
    let (_, rest) = command.split_once('"')?;
    rest.strip_suffix('"').map(str::to_owned)
}

/// A window manager that does what the commands of the adapter ask.
pub(crate) fn world(wins: Vec<Win>) -> Script {
    world_with(wins, |_, _| None)
}

/// As [`world`], with `first` deciding a command's answer before the
/// world does (`Some`).
pub(crate) fn world_with(
    wins: Vec<Win>,
    mut first: impl FnMut(&mut Vec<Win>, &str) -> Option<Answer> + Send + 'static,
) -> Script {
    let mut wins = wins;
    Box::new(move |kind, payload| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        4 => reply(&tree(&wins)),
        0 => {
            if let Some(answer) = first(&mut wins, payload) {
                return answer;
            }
            let Some((criteria, command)) = payload.split_once("] ") else {
                return reply(r#"[{"success":false,"parse_error":true,"error":"x"}]"#);
            };
            let id: u64 = criteria.trim_start_matches("[con_id=").parse().unwrap();
            let Some(w) = wins.iter_mut().find(|w| w.id == id) else {
                return reply(r#"[{"success":false,"error":"No matching node."}]"#);
            };
            if command.starts_with("move container to workspace ") {
                w.workspace = last_quoted(command).unwrap();
            } else if command.starts_with("move container to output ") {
                w.output = last_quoted(command).unwrap();
                w.workspace = "9".to_owned();
            } else if command == "floating enable" {
                w.floating = true;
            } else if let Some(rest) = command.strip_prefix("move absolute position ") {
                let mut it = rest.split(' ').map(|n| n.parse::<i32>().unwrap());
                w.rect.0 = it.next().unwrap();
                w.rect.1 = it.next().unwrap();
            } else if let Some(rest) = command.strip_prefix("resize set width ") {
                let parts: Vec<&str> = rest.split(' ').collect();
                w.rect.2 = parts[0].parse().unwrap();
                w.rect.3 = parts[3].parse().unwrap();
            } else {
                return reply(r#"[{"success":false,"error":"unknown"}]"#);
            }
            success()
        }
        _ => reply("{}"),
    })
}

pub(crate) fn ws(name: &str) -> Workspace {
    Workspace {
        name: name.to_owned(),
        number: name.parse().ok(),
    }
}

pub(crate) fn want_workspace(name: &str) -> Placement {
    Placement {
        workspace: Some(ws(name)),
        ..Placement::default()
    }
}

pub(crate) fn tree_request() -> (u32, String) {
    (4, String::new())
}

pub(crate) fn command(text: &str) -> (u32, String) {
    (0, text.to_owned())
}

/// Calls `poll` until it reports something.
fn changes(adapter: &mut Sway) -> Vec<Change> {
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

#[test]
fn a_window_is_moved_to_its_workspace_and_floats_at_its_place() {
    let fake = Fake::start(world(vec![Win::ours(12), Win::ours(13).of(999)]));
    let mut adapter = fake.connect();
    assert_eq!(
        adapter.desktop(),
        Desktop {
            kind: DesktopKind::Sway,
            version: Some(Version {
                major: 1,
                minor: 12,
                patch: 0
            }),
            name: None,
            wayland: true,
            limit: None,
        }
    );
    assert_eq!(adapter.caps(), Caps::sway());
    assert!(!adapter.caps().sets_before_show());

    let want = Placement {
        workspace: Some(ws("3")),
        monitor: Some("HDMI-A-1".to_owned()),
        floating: Some(true),
        position: Some((-100, 200)),
        size: Some((640, 480)),
        state: None,
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    // The version and the subscription, and nothing before the window
    // shows.
    let first = fake.requests();
    assert_eq!(first.len(), 2);
    let mut version = MAGIC.to_vec();
    version.extend_from_slice(&0u32.to_ne_bytes());
    version.extend_from_slice(&7u32.to_ne_bytes());
    assert_eq!(first[0].bytes, version);
    let mut subscribe = MAGIC.to_vec();
    subscribe.extend_from_slice(&10u32.to_ne_bytes());
    subscribe.extend_from_slice(&2u32.to_ne_bytes());
    subscribe.extend_from_slice(b"[\"window\"]");
    assert_eq!(first[1].bytes, subscribe);

    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(
        done.monitor,
        Part::NotAsked,
        "the workspace decides the output"
    );
    assert_eq!(done.floating, Part::Applied);
    assert_eq!(done.position, Part::Applied);
    assert_eq!(done.size, Part::Applied);
    assert!(done.complete());
    assert_eq!(
        done.facts,
        Facts {
            workspace: Some(ws("3")),
            floating: Some(true),
            position: Some((-100, 200)),
            size: Some((640, 480)),
            state: None,
        }
    );
    assert_eq!(
        fake.asked(),
        [
            tree_request(),
            command("[con_id=12] move container to workspace \"3\""),
            command("[con_id=12] floating enable"),
            tree_request(),
            command("[con_id=12] move absolute position -100 200"),
            command("[con_id=12] resize set width 640 px height 480 px"),
            tree_request(),
        ]
    );
    // The exact bytes of one command.
    let sent = &fake.requests()[3];
    let text = b"[con_id=12] move container to workspace \"3\"";
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&u32::try_from(text.len()).unwrap().to_ne_bytes());
    bytes.extend_from_slice(&0u32.to_ne_bytes());
    bytes.extend_from_slice(text);
    assert_eq!(sent.bytes, bytes);
    // No command names the other process's window.
    assert!(fake.asked().iter().all(|(_, p)| !p.contains("con_id=13")));
}

#[test]
fn a_window_is_moved_to_its_output_when_no_workspace_is_wanted() {
    let fake = Fake::start(world(vec![Win::ours(12)]));
    let mut adapter = fake.connect();
    let want = Placement {
        monitor: Some("HDMI-A-1".to_owned()),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.monitor, Part::Applied);
    assert_eq!(done.workspace, Part::NotAsked);
    assert_eq!(done.facts.workspace, Some(ws("9")));
    assert_eq!(
        fake.asked(),
        [
            tree_request(),
            command("[con_id=12] move container to output \"HDMI-A-1\""),
            tree_request(),
        ]
    );
}

#[test]
fn a_window_that_is_where_it_should_be_is_not_moved() {
    let fake = Fake::start(world(vec![Win::ours(12).on("3")]));
    let mut adapter = fake.connect();
    let want = Placement {
        workspace: Some(ws("3")),
        floating: Some(false),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.floating, Part::NotAsked, "tiling is never asked for");
    assert_eq!(fake.asked(), [tree_request()]);
}

#[test]
fn a_command_that_is_taken_and_moves_nothing_is_not_counted_as_done() {
    let fake = Fake::start(world_with(vec![Win::ours(12)], |_, _| Some(success())));
    let mut adapter = fake.connect();
    let want = want_workspace("3");
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Failed);
    assert_eq!(done.facts.workspace, Some(ws("1")));
}

#[test]
fn a_command_answered_with_success_false_fails_its_part_and_nothing_else() {
    let fake = Fake::start(world_with(vec![Win::ours(12)], |_, payload| {
        payload
            .contains("workspace")
            .then(|| reply(r#"[{"success":false,"error":"There is no workspace"}]"#))
    }));
    let mut adapter = fake.connect();
    let want = Placement {
        workspace: Some(ws("3")),
        floating: Some(true),
        ..Placement::default()
    };
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Failed);
    assert_eq!(done.floating, Part::Applied);
    assert!(!done.complete());
    assert_eq!(adapter.caps(), Caps::sway());
}

#[test]
fn three_refused_commands_in_a_row_turn_the_adapter_off() {
    let fake = Fake::start(world_with(
        vec![Win::ours(12), Win::ours(13), Win::ours(14), Win::ours(15)],
        |_, _| Some(reply(r#"[{"success":false}]"#)),
    ));
    let mut adapter = fake.connect();
    let want = want_workspace("3");
    for id in [12, 13, 14] {
        assert_eq!(adapter.caps(), Caps::sway());
        let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
        fake.emit(&new_event(id, PID, APP));
        let done = adapter.after_show(ticket, &want).unwrap();
        assert_eq!(done.workspace, Part::Failed);
    }
    assert_eq!(adapter.caps(), Caps::NONE);
    assert_eq!(
        adapter.before_show(&Expect::now(), &want).err(),
        Some(PlaceError::Off)
    );
}

#[test]
fn a_reply_over_the_cap_is_refused() {
    let cap = u32::try_from(MAX_REPLY_BYTES).unwrap();
    let fake = Fake::start(Box::new(move |kind, _| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        _ => {
            let mut huge = MAGIC.to_vec();
            huge.extend_from_slice(&(cap + 1).to_ne_bytes());
            huge.extend_from_slice(&kind.to_ne_bytes());
            huge.extend_from_slice(&[b' '; 1024]);
            Answer::Raw(huge)
        }
    }));
    let mut adapter = fake.connect();
    let want = want_workspace("3");
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::TooLarge));
    assert_eq!(fake.asked(), [tree_request()]);
}

#[test]
fn a_reply_that_never_comes_costs_one_deadline() {
    let fake = Fake::start(Box::new(|kind, _| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        _ => Answer::Silence,
    }));
    let mut adapter = fake.connect();
    adapter.deadline = Duration::from_millis(150);
    let want = want_workspace("3");
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    let begun = Instant::now();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::Timeout));
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(150), "{took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(fake.asked(), [tree_request()]);
}

#[test]
fn a_window_of_another_application_that_appears_first_is_passed_over() {
    let fake = Fake::start(world(vec![Win::ours(11), Win::ours(12)]));
    let mut adapter = fake.connect();
    let want = want_workspace("3");
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(11, PID, "another.app"));
    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(
        fake.asked()[1],
        command("[con_id=12] move container to workspace \"3\"")
    );
    assert!(fake.asked().iter().all(|(_, p)| !p.contains("con_id=11")));
}

#[test]
fn a_window_of_another_process_is_not_touched() {
    // The event names another process: it is not a candidate at all.
    let fake = Fake::start(world(vec![Win::ours(12).of(999)]));
    let mut adapter = fake.connect();
    adapter.bind_wait = Duration::from_millis(300);
    let want = want_workspace("3");
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, 999, APP));
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    assert!(fake.asked().is_empty(), "{:?}", fake.asked());

    // The event claims this process; the tree does not.
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotOurs));
    assert_eq!(fake.asked(), [tree_request()]);
    assert_eq!(adapter.caps(), Caps::sway());
}

#[test]
fn a_name_outside_the_allow_list_sends_nothing() {
    let fake = Fake::start(world(vec![Win::ours(12)]));
    let mut adapter = fake.connect();
    let bad = [
        want_workspace("3\"; exec rm -rf ~; \""),
        want_workspace("two words"),
        want_workspace("a,b"),
        want_workspace("next"),
        want_workspace("__i3_scratch"),
        want_workspace(&"w".repeat(129)),
        Placement {
            monitor: Some("DP-1\" , exec x".to_owned()),
            ..Placement::default()
        },
        Placement {
            monitor: Some("current".to_owned()),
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
    assert!(fake.asked().is_empty());
}

#[test]
fn a_socket_of_another_user_is_not_used() {
    let fake = Fake::start(world(Vec::new()));
    let stranger = Guard {
        uid: Guard::current().uid.wrapping_add(1),
    };
    let refused = Sway::connect_within(&fake.env, stranger, PID, APP, PATIENT);
    assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));
    assert!(fake.requests().is_empty());
}

#[test]
fn a_socket_outside_the_runtime_folder_or_not_plain_is_not_used() {
    let fake = Fake::start(world(Vec::new()));
    let refused = |env: &Env| {
        Sway::connect_within(env, Guard::current(), PID, APP, PATIENT).err()
            == Some((Limit::NoAnswer, None))
    };
    let with = |sway: Option<PathBuf>| Env {
        sway,
        ..fake.env.clone()
    };
    // Not set, relative, in another folder, through `..`, not a plain name.
    assert!(refused(&with(None)));
    assert!(refused(&with(Some(PathBuf::from(SOCKET)))));
    let elsewhere = runtime_dir();
    assert!(refused(&with(Some(elsewhere.join(SOCKET)))));
    assert!(refused(&with(Some(
        fake.root.join("x").join("..").join(SOCKET)
    ))));
    assert!(refused(&with(Some(fake.root.join("a b.sock")))));
    assert!(refused(&with(Some(fake.root.clone()))));

    // A link to the socket.
    std::os::unix::fs::symlink(fake.root.join(SOCKET), fake.root.join("link.sock")).unwrap();
    assert!(refused(&with(Some(fake.root.join("link.sock")))));
    // A file.
    std::fs::write(fake.root.join("file.sock"), b"").unwrap();
    assert!(refused(&with(Some(fake.root.join("file.sock")))));

    // Others can enter the runtime folder; it is not given; it is a link.
    std::fs::set_permissions(&fake.root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(refused(&fake.env));
    std::fs::set_permissions(&fake.root, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refused(&Env {
        runtime_dir: None,
        ..fake.env.clone()
    }));
    let link = fake.root.with_extension("link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&fake.root, &link).unwrap();
    assert!(refused(&Env {
        runtime_dir: Some(link.clone()),
        sway: Some(link.join(SOCKET)),
        ..fake.env.clone()
    }));
    std::fs::remove_file(&link).unwrap();
    let _ = std::fs::remove_dir_all(&elsewhere);

    assert!(fake.requests().is_empty());
    // And the same socket passes when nothing is wrong with it.
    drop(fake.connect());
}

#[test]
fn three_failures_in_a_row_turn_the_adapter_off() {
    let fake = Fake::start(Box::new(|kind, _| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        _ => reply("this is not a tree"),
    }));
    let mut adapter = fake.connect();
    let nothing = Placement::default();
    for _ in 0..3 {
        assert_eq!(adapter.caps(), Caps::sway());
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
    assert_eq!(fake.asked().len(), 3, "off means that nothing more is sent");
}

#[test]
fn a_window_that_never_announces_itself_is_not_placed() {
    let fake = Fake::start(world(vec![Win::ours(12)]));
    let mut adapter = fake.connect();
    adapter.bind_wait = Duration::from_millis(100);
    let want = want_workspace("3");
    for _ in 0..3 {
        let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
        assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    }
    // A desktop that does not announce this application's windows is
    // not waited on for every further one.
    assert_eq!(adapter.caps(), Caps::NONE);
    assert!(fake.asked().is_empty());
}

#[test]
fn a_window_on_screen_already_is_found_in_the_tree() {
    let fake = Fake::start(world(vec![Win::ours(12), Win::ours(13).of(999)]));
    let mut adapter = fake.connect();
    let want = want_workspace("3");
    let ticket = adapter.before_show(&Expect::mapped(), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    // A second one cannot be told apart from the first by guessing.
    let ticket = adapter.before_show(&Expect::mapped(), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
}

#[test]
fn a_frame_that_is_wrong_is_refused() {
    // A reply of a type that was not asked for.
    let fake = Fake::start(Box::new(|kind, _| match kind {
        7 => Answer::Typed(4, VERSION.as_bytes().to_vec()),
        _ => reply(r#"{"success":true}"#),
    }));
    let refused = Sway::connect_within(&fake.env, Guard::current(), PID, APP, PATIENT);
    assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));

    // A wrong magic, and a header cut short.
    for bytes in [
        b"i3-ipX\x02\0\0\0\x07\0\0\0{}".to_vec(),
        b"i3-ipc\x02\0".to_vec(),
    ] {
        let fake = Fake::start(Box::new(move |_, _| Answer::Raw(bytes.clone())));
        let refused = Sway::connect_within(&fake.env, Guard::current(), PID, APP, PATIENT);
        assert_eq!(refused.err(), Some((Limit::NoAnswer, None)));
    }

    // A subscription sway refuses.
    let fake = Fake::start(Box::new(|kind, _| match kind {
        7 => reply(VERSION),
        _ => reply(r#"{"success":false}"#),
    }));
    let refused = Sway::connect_within(&fake.env, Guard::current(), PID, APP, PATIENT);
    assert_eq!(refused.err().map(|e| e.0), Some(Limit::NoAnswer));
}

/// Events that come before a reply are held only up to the size of one
/// reply, however many the count would still allow.
#[test]
fn events_before_a_reply_are_held_up_to_one_reply_in_size() {
    let fake = Fake::start(Box::new(|kind, _| match kind {
        7 => reply(VERSION),
        _ => {
            let big = vec![b' '; crate::MAX_REPLY_BYTES / 4 * 3];
            let mut out = frame(WINDOW_EVENT, &big);
            out.extend_from_slice(&frame(WINDOW_EVENT, &big));
            out.extend_from_slice(&frame(2, br#"{"success":true}"#));
            Answer::Raw(out)
        }
    }));
    let refused = Sway::connect_within(&fake.env, Guard::current(), PID, APP, PATIENT);
    assert_eq!(refused.err().map(|e| e.0), Some(Limit::NoAnswer));
}

#[test]
fn an_event_before_a_reply_is_skipped() {
    let fake = Fake::start(Box::new(|kind, _| match kind {
        7 => Answer::EventFirst(VERSION.to_owned()),
        2 => Answer::EventFirst(r#"{"success":true}"#.to_owned()),
        _ => reply(&tree(&[Win::ours(12)])),
    }));
    let mut adapter = fake.connect();
    assert_eq!(adapter.desktop().version.map(|v| v.minor), Some(12));
    // The event that came before the subscription's reply is read as an
    // event, and it is not about a window of ours.
    assert!(adapter.poll().is_empty());
}

#[test]
fn events_tell_where_a_window_went() {
    let fake = Fake::start(world(vec![Win::ours(12), Win::ours(13).of(999)]));
    let mut adapter = fake.connect();
    let want = want_workspace("3");
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    let asked = fake.asked().len();

    // Events for a window that is not ours change nothing and read
    // nothing.
    fake.emit(&event("move", 13));
    fake.emit(&event("floating", 99));
    fake.emit(&event("close", 13));
    std::thread::sleep(Duration::from_millis(50));
    assert!(adapter.poll().is_empty());
    assert_eq!(fake.asked().len(), asked);

    // The window closes.
    fake.emit(&event("close", 12));
    let got = changes(&mut adapter);
    assert_eq!(
        got,
        [Change {
            window: done.window,
            what: What::Closed
        }]
    );
    adapter.forget(done.window);
}

#[test]
fn a_move_by_the_user_is_read_from_the_tree() {
    let state = Arc::new(Mutex::new("1".to_owned()));
    let s = state.clone();
    let fake = Fake::start(Box::new(move |kind, _| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        4 => reply(&tree(&[Win::ours(12).on(&s.lock().unwrap())])),
        _ => success(),
    }));
    let mut adapter = fake.connect();
    let nothing = Placement::default();
    let ticket = adapter.before_show(&Expect::now(), &nothing).unwrap();
    fake.emit(&new_event(12, PID, APP));
    let done = adapter.after_show(ticket, &nothing).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("1")));
    *state.lock().unwrap() = "mail".to_owned();
    fake.emit(&event("move", 12));
    let got = changes(&mut adapter);
    assert_eq!(
        got,
        [Change {
            window: done.window,
            what: What::Moved(Facts {
                workspace: Some(ws("mail")),
                floating: Some(false),
                position: None,
                size: None,
                state: None,
            })
        }]
    );
}

#[test]
fn the_adapter_is_off_when_the_events_end() {
    let fake = Fake::start(world(vec![Win::ours(12)]));
    let mut adapter = fake.connect();
    fake.hang_up();
    let until = Instant::now() + PATIENT;
    while adapter.caps() != Caps::NONE {
        assert!(Instant::now() < until, "the adapter did not notice");
        let _ = adapter.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(adapter.events().is_none());
}

#[test]
fn the_worker_reports_what_the_sway_adapter_does() {
    let fake = Fake::start(world(vec![Win::ours(12)]));
    let env = fake.env.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = Worker::start(
        move || Box::new(Sway::connect_within(&env, Guard::current(), PID, APP, PATIENT).unwrap()),
        move || {
            let _ = tx.send(());
        },
    )
    .unwrap();
    let mut reports = Vec::new();
    let next = |reports: &mut Vec<Report>| {
        while reports.is_empty() {
            rx.recv_timeout(PATIENT).expect("the worker reports");
            reports.extend(worker.reports());
        }
        reports.remove(0)
    };
    let Report::State { desktop, caps } = next(&mut reports) else {
        panic!("the state comes first");
    };
    assert_eq!(desktop.kind, DesktopKind::Sway);
    assert_eq!(caps, Caps::sway());
    worker.place(7, Expect::now(), want_workspace("3"));
    // The worker is inside `after_show`, waiting for the window.
    std::thread::sleep(Duration::from_millis(50));
    fake.emit(&new_event(12, PID, APP));
    loop {
        match next(&mut reports) {
            Report::Placed { key, done } => {
                assert_eq!(key, 7);
                assert_eq!(done.workspace, Part::Applied);
                break;
            }
            Report::Changed(_) => {}
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn the_tree_reader_drops_every_other_window() {
    let text = tree(&[
        Win::ours(12),
        Win {
            app: "other.app",
            ..Win::ours(13).of(999)
        },
    ]);
    let views = i3ipc::tree(text.as_bytes(), i3ipc::Owner::Pid(PID)).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].id, 12);
    assert_eq!(views[0].output.as_deref(), Some("DP-1"));
    assert_eq!(views[0].title.as_deref(), Some("a title, with; words"));
}

#[test]
fn windows_on_screen_already_are_told_apart_by_their_title() {
    let fake = Fake::start(world(vec![
        Win::ours(12).on("2").titled("one"),
        Win::ours(13).on("3").titled("two"),
        Win::ours(14).on("4").titled("two"),
    ]));
    let mut adapter = fake.connect();
    let want = Placement::default();
    let on_screen = |title: &str| Expect {
        title_now: Some(title.to_owned()),
        ..Expect::mapped()
    };
    // Two with one title: neither is guessed at.
    let ticket = adapter.before_show(&on_screen("two"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    let ticket = adapter.before_show(&on_screen("one"), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("2")));
    // A title too long to be kept is not used.
    let long = "two".repeat(4_000);
    let ticket = adapter.before_show(&on_screen(&long), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    for (_, payload) in fake.asked() {
        assert!(
            !payload.contains("one") && !payload.contains("two"),
            "{payload}"
        );
    }
}

#[test]
fn a_closed_view_the_tree_still_holds_costs_no_try() {
    // sway says the view closed (`close`) and its tree still has it for a
    // moment: the retry does not count it.
    let fake = Fake::start(world(vec![
        Win::ours(13).on("3").titled("two"),
        Win::ours(14).on("4").titled("two"),
    ]));
    let mut adapter = fake.connect();
    let want = Placement::default();
    let on_screen = |title: &str| Expect {
        title_now: Some(title.to_owned()),
        ..Expect::mapped()
    };
    let ticket = adapter.before_show(&on_screen("two"), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    assert!(!adapter.take_unbound_gone());
    // A view nobody knows closes: nothing is said.
    fake.emit(&event("close", 99));
    fake.emit(&event("close", 14));
    let until = Instant::now() + PATIENT;
    loop {
        let _ = adapter.poll();
        if adapter.take_unbound_gone() {
            break;
        }
        assert!(Instant::now() < until, "no view was said to be gone");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!adapter.take_unbound_gone());
    let ticket = adapter.before_show(&on_screen("two"), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("3")));
}

#[test]
fn a_bound_view_the_shell_let_go_of_wakes_the_retry_when_it_closes() {
    let fake = Fake::start(world(vec![Win::ours(12).on("2").titled("one")]));
    let mut adapter = fake.connect();
    let want = Placement::default();
    let ticket = adapter
        .before_show(
            &Expect {
                title_now: Some("one".to_owned()),
                ..Expect::mapped()
            },
            &want,
        )
        .unwrap();
    let one = adapter.after_show(ticket, &want).unwrap();
    adapter.forget(one.window);
    fake.emit(&event("close", 12));
    let until = Instant::now() + PATIENT;
    loop {
        let _ = adapter.poll();
        if adapter.take_unbound_gone() {
            break;
        }
        assert!(Instant::now() < until, "no view was said to be gone");
        std::thread::sleep(Duration::from_millis(5));
    }
}
