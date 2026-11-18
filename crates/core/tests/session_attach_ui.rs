//! The attach UI's entry points in a window (`docs/specs/remote-sessions.md`
//! 10.1, 10.2): the palette's "Sessions: Attach…", "Sessions: New…" and
//! "Sessions on Host…" entries reach the picker and the prompts, the
//! reattach banner names an entry that exists, and a
//! `<scheme>://session/<alias>` link in pane output reaches the picker
//! only after a click and a confirmation that names the host.
//!
//! The connector is a fake (process-wide, so this file is its own test
//! binary); it records which hosts were listed.

mod support;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hermitty_config::ActionRef;
use hermitty_core::action::ActionRegistry;
use hermitty_core::palette::PaletteMode;
use hermitty_core::session::{
    AttachTarget, Role, SessionConnector, SessionInfo, SessionLink, ViewMode,
};
use hermitty_core::session_picker::KnownDaemon;
use hermitty_core::{InputEvent, KeyInput, MouseInput, MouseInputKind, Waker};
use hermitty_session_proto::ids::SessionId;
use hermitty_session_proto::intent::SizePolicy;
use hermitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};
use support::{Harness, config};

#[derive(Default)]
struct FakeConnector {
    listed: Mutex<Vec<Option<String>>>,
    /// Paired daemons listed: (selector, path).
    paired: Mutex<Vec<(String, Option<hermitty_core::launch::PairedVia>)>>,
}

/// The fake's paired daemons: one reachable both ways, one whose key
/// changed.
fn known() -> Vec<KnownDaemon> {
    vec![
        KnownDaemon {
            key_id: [0xab; 16],
            name: "buildbox".into(),
            endpoints: vec!["192.0.2.7:7420".into()],
            hosted: true,
            role: "read-write".into(),
            fingerprint: "SHA256:old-build".into(),
            key_changed: None,
        },
        KnownDaemon {
            key_id: [0xcd; 16],
            name: "moved".into(),
            endpoints: vec!["192.0.2.8:7420".into()],
            hosted: false,
            role: "admin".into(),
            fingerprint: "SHA256:old-moved".into(),
            key_changed: Some(Some("SHA256:new-moved".into())),
        },
    ]
}

fn info(name: &str, clients: u32) -> SessionInfo {
    SessionInfo {
        id: SessionId(1),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients,
        created_ms: 0,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
    }
}

impl SessionConnector for FakeConnector {
    fn list(&self, host: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        self.listed.lock().unwrap().push(host.map(str::to_owned));
        Ok(vec![info("work", 0), info("build", 1)])
    }
    fn known_daemons(&self) -> Result<Vec<KnownDaemon>, String> {
        Ok(known())
    }
    fn list_paired(
        &self,
        daemon: &str,
        via: Option<hermitty_core::launch::PairedVia>,
    ) -> Result<Vec<SessionInfo>, String> {
        self.paired.lock().unwrap().push((daemon.to_owned(), via));
        Ok(vec![info("remote-work", 0)])
    }
    fn attach(
        &self,
        _: AttachTarget,
        _: Role,
        _: ViewMode,
        _: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        Err("not in this test".into())
    }
}

/// The process's connector (installed once; every test of this binary
/// uses it, so assertions look for their own hosts only).
fn connector() -> &'static Arc<FakeConnector> {
    static C: OnceLock<Arc<FakeConnector>> = OnceLock::new();
    C.get_or_init(|| {
        let c = Arc::new(FakeConnector::default());
        hermitty_core::instance::set_session_connector(Some(c.clone()));
        c
    })
}

fn listed(host: Option<&str>) -> usize {
    connector()
        .listed
        .lock()
        .unwrap()
        .iter()
        .filter(|h| h.as_deref() == host)
        .count()
}

fn harness() -> Harness {
    connector();
    let mut c = config();
    // The reattach banner has its own test.
    c.session.reattach_banner = false;
    Harness::with_config(60, 8, c)
}

fn key(h: &mut Harness, key: Key, text: &str) {
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key,
            mods: Modifiers::NONE,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: text.to_owned(),
        },
        physical: None,
    }));
}

fn type_text(h: &mut Harness, s: &str) {
    for c in s.chars() {
        key(h, Key::Char(c), &c.to_string());
    }
}

fn enter(h: &mut Harness) {
    key(h, Key::Named(NamedKey::Enter), "");
}

fn mouse(h: &mut Harness, kind: MouseInputKind, x: f64, y: f64, mods: Modifiers) {
    h.send(InputEvent::Mouse(MouseInput {
        kind,
        x,
        y,
        mods,
        clicks: 1,
    }));
}

/// Wakes the window until `cond` holds (the listing runs on a thread).
fn until(h: &mut Harness, what: &str, mut cond: impl FnMut(&Harness) -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    let mut seen = h.waker.count();
    while !cond(h) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        seen = h.waker.wait_past(seen, Duration::from_millis(20));
        h.wake();
    }
}

/// Runs the palette entry titled `title` by typing it into the actions
/// palette (the way a user reaches it).
fn run_palette_entry(h: &mut Harness, title: &str) {
    h.window
        .perform(&mut h.host, &ActionRef::parse("open_palette").unwrap())
        .unwrap();
    assert!(h.window.palette_open());
    type_text(h, title);
    let first = h.window.palette().unwrap().rows()[0].title.to_string();
    assert_eq!(first, title, "the entry ranks first for its own title");
    enter(h);
}

#[test]
fn the_palette_lists_the_three_session_entries() {
    let entries = ActionRegistry::new().palette_entries(PaletteMode::Actions, None, &[]);
    for (title, action) in [
        ("Sessions: Attach\u{2026}", "open_palette:sessions"),
        ("Sessions: New\u{2026}", "open_palette:session_new"),
        ("Sessions on Host\u{2026}", "open_palette:session_hosts"),
    ] {
        let e = entries
            .iter()
            .find(|e| e.title == title)
            .unwrap_or_else(|| panic!("no palette entry {title:?}"));
        assert_eq!(e.action.as_str(), action);
        ActionRegistry::new()
            .check(&e.action)
            .expect("the entry's action resolves");
    }
}

#[test]
fn sessions_attach_lists_the_local_daemon_and_a_pick_opens_a_window() {
    let mut h = harness();
    let before = listed(None);
    run_palette_entry(&mut h, "Sessions: Attach\u{2026}");
    until(&mut h, "the picker", |h| {
        h.window
            .palette()
            .is_some_and(|p| p.header.as_deref() == Some("Sessions"))
    });
    assert!(listed(None) > before, "the local daemon was listed");
    let p = h.window.palette().unwrap();
    let titles: Vec<String> = p.rows().iter().map(|e| e.title.to_string()).collect();
    assert!(
        titles
            .iter()
            .any(|t| t.starts_with("work  \u{b7}  1 tab, 1 pane, 80\u{d7}24, detached")),
        "{titles:?}"
    );
    assert!(
        titles
            .iter()
            .any(|t| t.starts_with("build") && t.contains("1 attached")),
        "{titles:?}"
    );
    assert!(
        titles.iter().any(|t| t == "New session\u{2026}"),
        "{titles:?}"
    );
    // Typing narrows the list; Enter attaches in a new window.
    type_text(&mut h, "work");
    enter(&mut h);
    let req = h.host.window_requests.last().expect("a window request");
    let s = req.session.as_ref().expect("a session window");
    assert_eq!(s.host, None);
    assert_eq!(s.session.as_deref(), Some("work"));
    assert!(!s.new);
}

/// supporter-services 15 "Connect": the local picker lists the paired
/// daemons with their paths; picking one lists its sessions through the
/// local daemon and a pick opens a session window on it; a daemon whose
/// key changed shows both fingerprints and offers only "pair again".
#[test]
fn the_picker_lists_paired_daemons_and_attaches_through_them() {
    let mut h = harness();
    run_palette_entry(&mut h, "Sessions: Attach\u{2026}");
    until(&mut h, "the picker", |h| {
        h.window
            .palette()
            .is_some_and(|p| p.header.as_deref() == Some("Sessions"))
    });
    let titles: Vec<String> = h
        .window
        .palette()
        .unwrap()
        .rows()
        .iter()
        .map(|e| e.title.to_string())
        .collect();
    assert!(
        titles
            .iter()
            .any(|t| t.starts_with("buildbox") && t.contains("direct") && t.contains("192.0.2.7")),
        "{titles:?}"
    );
    assert!(
        titles
            .iter()
            .any(|t| t.starts_with("buildbox") && !t.contains("direct")),
        "the hosted path has a row too: {titles:?}"
    );
    assert!(
        titles
            .iter()
            .any(|t| t.starts_with("moved") && t.contains("key changed")),
        "{titles:?}"
    );
    // The direct path of buildbox: its sessions, through the local daemon.
    type_text(&mut h, "buildbox direct");
    enter(&mut h);
    until(&mut h, "the paired picker", |h| {
        h.window
            .palette()
            .is_some_and(|p| p.header.as_deref() == Some("Sessions on buildbox"))
    });
    let sel = "ab".repeat(16);
    assert!(
        connector()
            .paired
            .lock()
            .unwrap()
            .contains(&(sel.clone(), Some(hermitty_core::launch::PairedVia::Direct)))
    );
    type_text(&mut h, "remote-work");
    enter(&mut h);
    let s = h
        .host
        .window_requests
        .last()
        .and_then(|r| r.session.clone())
        .expect("a session window");
    assert_eq!(s.paired.as_deref(), Some(sel.as_str()));
    assert_eq!(s.via, Some(hermitty_core::launch::PairedVia::Direct));
    assert_eq!(s.session.as_deref(), Some("remote-work"));
    assert_eq!(s.host, None);
    // The key-changed daemon: the failure, never a dial.
    run_palette_entry(&mut h, "Sessions: Attach\u{2026}");
    until(&mut h, "the picker again", |h| {
        h.window
            .palette()
            .is_some_and(|p| p.header.as_deref() == Some("Sessions"))
    });
    let dialled = connector().paired.lock().unwrap().len();
    type_text(&mut h, "moved");
    enter(&mut h);
    let (_, c) = h
        .host
        .confirms
        .last()
        .expect("the key-changed dialog")
        .clone();
    assert_eq!(c.title, "The key of moved changed");
    assert!(
        c.detail.contains("Known key: SHA256:old-moved"),
        "{}",
        c.detail
    );
    assert!(
        c.detail.contains("Presented key: SHA256:new-moved"),
        "{}",
        c.detail
    );
    assert_eq!(c.accept, "Pair again\u{2026}");
    assert_eq!(connector().paired.lock().unwrap().len(), dialled);
}

#[test]
fn sessions_new_asks_a_name_and_opens_a_new_session_window() {
    let mut h = harness();
    run_palette_entry(&mut h, "Sessions: New\u{2026}");
    let p = h.window.palette().expect("the name prompt");
    assert_eq!(
        p.prompt,
        Some(hermitty_core::palette::TextPrompt::SessionName {
            host: None,
            paired: None
        })
    );
    type_text(&mut h, "notes");
    enter(&mut h);
    let s = h
        .host
        .window_requests
        .last()
        .unwrap()
        .session
        .clone()
        .unwrap();
    assert_eq!(s.session.as_deref(), Some("notes"));
    assert!(s.new);
}

#[test]
fn sessions_on_host_asks_an_alias_and_lists_that_host() {
    let mut h = harness();
    run_palette_entry(&mut h, "Sessions on Host\u{2026}");
    assert_eq!(
        h.window.palette().unwrap().prompt,
        Some(hermitty_core::palette::TextPrompt::SessionHost)
    );
    // An alias outside the whitelist is refused without a listing.
    type_text(&mut h, "-oProxyCommand=x");
    enter(&mut h);
    assert_eq!(listed(Some("-oProxyCommand=x")), 0);
    assert!(h.window.banner().unwrap().starts_with("Not an SSH alias"));
    run_palette_entry(&mut h, "Sessions on Host\u{2026}");
    type_text(&mut h, "palette-host");
    enter(&mut h);
    until(&mut h, "the host's picker", |h| {
        h.window
            .palette()
            .is_some_and(|p| p.header.as_deref() == Some("Sessions on palette-host"))
    });
    assert_eq!(listed(Some("palette-host")), 1);
    type_text(&mut h, "work");
    enter(&mut h);
    let s = h
        .host
        .window_requests
        .last()
        .unwrap()
        .session
        .clone()
        .unwrap();
    assert_eq!(s.host.as_deref(), Some("palette-host"));
    assert_eq!(s.session.as_deref(), Some("work"));
}

#[test]
fn the_reattach_banner_names_an_existing_palette_entry() {
    connector();
    let mut c = config();
    c.session.reattach_banner = true;
    let mut h = Harness::with_config(60, 8, c);
    h.render();
    h.wake();
    until(&mut h, "the reattach banner", |h| {
        h.window.banner().is_some_and(|b| b.starts_with("Reattach"))
    });
    let banner = h.window.banner().unwrap().to_owned();
    assert_eq!(
        banner,
        "Reattach 1 detached session: Command Palette \u{2192} Sessions: Attach\u{2026}"
    );
    let named = banner.rsplit(" \u{2192} ").next().unwrap();
    let entries = ActionRegistry::new().palette_entries(PaletteMode::Actions, None, &[]);
    let e = entries
        .iter()
        .find(|e| e.title == named)
        .expect("the entry exists");
    assert_eq!(e.action.as_str(), "open_palette:sessions");
}

/// Ctrl+click on the cell at `col`, row 0.
fn ctrl_click(h: &mut Harness, col: u16) {
    let (x, y) = h.cell_center(col, 0);
    mouse(h, MouseInputKind::Motion, x, y, Modifiers::CTRL);
    mouse(
        h,
        MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    mouse(
        h,
        MouseInputKind::Release(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
}

#[test]
fn a_session_link_in_output_asks_naming_the_host_before_listing() {
    let scheme = hermitty_brand::BINARY_NAME;
    let mut h = harness();
    // Printing the link does nothing by itself.
    h.output(format!("see {scheme}://session/link-host now\r\n").as_bytes());
    assert_eq!(listed(Some("link-host")), 0);
    assert!(h.host.confirms.is_empty());
    // A click asks first, naming the host; "no" lists nothing.
    h.host.confirm_answer = true;
    ctrl_click(&mut h, 8);
    assert_eq!(h.host.confirms.len(), 1, "a click asks");
    let (id, req) = h.host.confirms[0].clone();
    assert!(
        req.detail.contains("\u{201c}link-host\u{201d}"),
        "{}",
        req.detail
    );
    assert!(
        req.detail
            .contains(&format!("{scheme}://session/link-host"))
    );
    assert!(h.host.opened.is_empty(), "never the desktop");
    h.window.answer_prompt(&mut h.host, id, false);
    assert_eq!(listed(Some("link-host")), 0, "no listing without a yes");
    // "Yes" shows the host's picker; nothing attaches until a pick.
    ctrl_click(&mut h, 8);
    let id = h.host.confirms[1].0;
    h.window.answer_prompt(&mut h.host, id, true);
    until(&mut h, "the link's picker", |h| {
        h.window
            .palette()
            .is_some_and(|p| p.header.as_deref() == Some("Sessions on link-host"))
    });
    assert_eq!(listed(Some("link-host")), 1);
    assert!(
        h.host.window_requests.is_empty(),
        "attaching is a further pick"
    );
    assert!(h.host.opened.is_empty(), "never the desktop");
}

#[test]
fn a_session_link_asks_even_when_links_never_ask() {
    let scheme = hermitty_brand::BINARY_NAME;
    connector();
    let mut c = config();
    c.session.reattach_banner = false;
    c.links.confirm = hermitty_config::model::LinkConfirm::Never;
    let mut h = Harness::with_config(60, 8, c);
    h.output(
        format!("\x1b]8;;{scheme}://session/osc-host\x1b\\click me\x1b]8;;\x1b\\\r\n").as_bytes(),
    );
    ctrl_click(&mut h, 2);
    assert_eq!(h.host.confirms.len(), 1, "an OSC 8 session link asks too");
    let detail = &h.host.confirms[0].1.detail;
    assert!(detail.contains("\u{201c}osc-host\u{201d}"), "{detail}");
    assert!(detail.contains("Link text: click me"), "{detail}");
    assert_eq!(listed(Some("osc-host")), 0);
}

#[test]
fn a_session_link_with_a_bad_alias_is_refused() {
    let scheme = hermitty_brand::BINARY_NAME;
    let mut h = harness();
    h.output(format!("\x1b]8;;{scheme}://session/-oProxy\x1b\\bad\x1b]8;;\x1b\\\r\n").as_bytes());
    ctrl_click(&mut h, 1);
    assert!(h.host.confirms.is_empty());
    assert!(
        h.window
            .banner()
            .is_some_and(|b| b.contains("does not name a valid SSH host")),
        "{:?}",
        h.window.banner()
    );
}
