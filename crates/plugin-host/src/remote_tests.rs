//! Tests of the API 1.1 host calls (remote-sessions spec 6.12, 16.2, 16.3):
//! each capability and declaration rule, refused when missing, and the
//! limits. They drive the same `PluginCtx` methods the component bindings
//! and the service RPC call.

use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::{
    HookReplier, PaneAccess, PaneAccessError, PaneSnapshot, RemoteRequest, SessionSnapshot,
};
use crabitty_plugin_api::{Capability, Manifest, TrustLevel};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_rpc::remote as rr;

use crate::bindings::plugin::crabitty::plugin::types::Error;
use crate::bridge::HostMode;
use crate::caps::GrantSet;
use crate::ctx::PluginCtx;
use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue, lock};
use crate::hostloop::HostMsg;
use crate::pluginlog::PluginLog;
use crate::remote::{ChanState, PendingHook};
use crate::runtime::Limits;

/// Compares through `Debug` (the bindings' error type has no `PartialEq`).
macro_rules! assert_r {
    ($a:expr, $b:expr $(, $m:expr)* $(,)?) => {
        assert_eq!(format!("{:?}", $a), $b $(, $m)*)
    };
}

struct Panes;

impl PaneAccess for Panes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        vec![PaneSnapshot {
            pane: PaneId(7),
            tab: TabId(2),
            window: WindowId(1),
            title: "t".into(),
            cwd: None,
            foreground: Some("sh".into()),
            profile: None,
            rows: 24,
            cols: 80,
            focused: true,
            integrated: true,
        }]
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Ok(Vec::new())
    }
    fn sessions(&self) -> Vec<SessionSnapshot> {
        vec![SessionSnapshot {
            id: 1,
            name: "main".into(),
            host: String::new(),
            created_ms: 5,
            panes: vec![PaneId(7)],
            clients: 2,
        }]
    }
    fn pane_pid(&self, pane: PaneId) -> Option<u32> {
        (pane == PaneId(7)).then_some(4242)
    }
    fn host_label(&self) -> Option<String> {
        Some("box".into())
    }
}

fn manifest(extra: &str, caps: &[&str]) -> Manifest {
    let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
    let text = format!(
        "manifest = 1\nid = \"dev.example.remote\"\nname = \"Remote\"\nversion = \"1.0.0\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"component\"\nhosts = [\"gui\", \"daemon\"]\n\
         capabilities = [{}]\n[entry]\ncomponent = \"x.wasm\"\n{extra}\n",
        list.join(",")
    );
    Manifest::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

struct Fixture {
    ctx: PluginCtx,
    env: Arc<HostEnv>,
    rx: Receiver<HostMsg>,
}

fn fixture(mode: HostMode, extra: &str, caps: &[&str]) -> Fixture {
    fixture_over(mode, extra, caps, Arc::new(Panes))
}

/// [`fixture`] over another pane registry.
fn fixture_over(mode: HostMode, extra: &str, caps: &[&str], panes: Arc<dyn PaneAccess>) -> Fixture {
    fixture_with(mode, extra, caps, panes, HostServices::default())
}

/// [`fixture_over`] with the host's services.
fn fixture_with(
    mode: HostMode,
    extra: &str,
    caps: &[&str],
    panes: Arc<dyn PaneAccess>,
    services: HostServices,
) -> Fixture {
    let m = Arc::new(manifest(extra, caps));
    let (tx, rx) = channel();
    let dir = std::env::temp_dir().join("plugin-remote-tests-nonexistent");
    let mut env = HostEnv::new(
        Arc::new(RequestQueue::default()),
        panes,
        services,
        tx,
        Layout {
            data: dir.join("d"),
            state: dir.join("s"),
            cache: dir.join("c"),
            config: dir.join("cfg"),
            bundled: None,
        },
    );
    env.mode = mode;
    let env = Arc::new(env);
    let grants = Arc::new(GrantSet::compute(&m, TrustLevel::Bundled, &[]));
    let shared = Arc::new(PluginShared::new(
        m,
        TrustLevel::Bundled,
        grants,
        Arc::new(PluginLog::default()),
        Limits::default(),
        1,
        env.clone(),
    ));
    Fixture {
        ctx: PluginCtx::new(shared),
        env,
        rx,
    }
}

fn denied<T: std::fmt::Debug>(r: Result<T, Error>) {
    assert!(matches!(r, Err(Error::Denied(_))), "{r:?}");
}

#[test]
fn the_daemon_instance_has_its_own_data_and_secrets() {
    let g = fixture(HostMode::Gui, "", &[]);
    let d = fixture(HostMode::Headless, "", &[]);
    let id = crabitty_plugin_api::PluginId::parse("dev.example.remote").unwrap();
    let gd = g.env.data_dir(&id);
    let dd = d.env.data_dir(&id);
    assert_ne!(gd, dd);
    assert_eq!(gd.parent(), dd.parent(), "siblings");
    assert!(!dd.starts_with(&gd), "outside the GUI instance's directory");
    assert_ne!(
        g.env.secret_service("dev.example.remote"),
        d.env.secret_service("dev.example.remote")
    );
    // No plugin id can name the daemon instance's keychain service.
    assert!(d.env.secret_service("dev.example.remote").contains('@'));
}

// ------------------------------------------------------------ events2

#[test]
fn subscriptions_need_a_covering_grant() {
    let mut f = fixture(HostMode::Headless, "", &[]);
    denied(f.ctx.bus_subscribe(vec!["session.created".into()]));
    let mut f2 = fixture(HostMode::Headless, "", &["events.read:command.*"]);
    assert_r!(
        f2.ctx.bus_subscribe(vec!["command.finished".into()]),
        "Ok(())"
    );
    assert_r!(f2.ctx.bus_subscribe(vec!["command.*".into()]), "Ok(())");
    // A wider pattern than the grant, or another namespace: refused, and
    // the whole call fails.
    denied(
        f2.ctx
            .bus_subscribe(vec!["command.finished".into(), "*".into()]),
    );
    denied(f2.ctx.bus_subscribe(vec!["comm*".into()]));
    // The refused call left the previous subscription in place.
    assert_eq!(
        *lock(&f2.ctx.shared.ext.bus_patterns),
        vec!["command.*".to_owned()]
    );
    assert!(matches!(
        f2.ctx.bus_subscribe(vec!["Command.X".into()]),
        Err(Error::Invalid(_))
    ));
    let many: Vec<String> = (0..33).map(|i| format!("command.c{i}")).collect();
    assert!(matches!(f2.ctx.bus_subscribe(many), Err(Error::Invalid(_))));
    assert_r!(f2.ctx.bus_subscribe(Vec::new()), "Ok(())");
    assert!(lock(&f2.ctx.shared.ext.bus_patterns).is_empty());
    let _ = &mut f;
}

#[test]
fn emit_checks_name_data_rate_and_namespace() {
    let mut f = fixture(HostMode::Headless, "", &[]);
    denied(f.ctx.bus_emit("done".into(), "{}".into()));
    let mut f = fixture(HostMode::Headless, "", &["events.emit"]);
    for bad in ["", "Done", "a/b", "x y", &"a".repeat(65)] {
        assert!(
            matches!(
                f.ctx.bus_emit(bad.into(), "{}".into()),
                Err(Error::Invalid(_))
            ),
            "{bad:?}"
        );
    }
    for bad in ["[]", "1", "\"x\"", "{", "null"] {
        assert!(
            matches!(
                f.ctx.bus_emit("done".into(), bad.into()),
                Err(Error::Invalid(_))
            ),
            "{bad:?}"
        );
    }
    let big = format!("{{\"a\":\"{}\"}}", "x".repeat(4096));
    assert!(matches!(
        f.ctx.bus_emit("done".into(), big),
        Err(Error::Invalid(_))
    ));
    let id = f.ctx.bus_emit("done".into(), "{\"n\":1}".into()).unwrap();
    assert_eq!(id.len(), 26);
    let mut ok = 1;
    let mut limited = 0;
    for _ in 0..20 {
        match f.ctx.bus_emit("done".into(), "{}".into()) {
            Ok(_) => ok += 1,
            Err(Error::Limited) => limited += 1,
            Err(e) => panic!("{e:?}"),
        }
    }
    assert!(ok <= 11, "at most 10 per second (+ refill): {ok}");
    assert!(limited >= 9);
    let reqs = f.env.remote.take();
    assert_eq!(reqs.len(), ok);
    match &reqs[0] {
        RemoteRequest::Emit {
            plugin,
            event_type,
            data_json,
            id: eid,
            ..
        } => {
            assert_eq!(plugin, "dev.example.remote");
            assert_eq!(event_type, "plugin:dev.example.remote/done");
            assert_eq!(data_json, "{\"n\":1}");
            assert_eq!(eid, &id);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn ulids_are_26_crockford_characters_and_unique() {
    let a = crate::remote::ulid();
    let b = crate::remote::ulid();
    assert_eq!(a.len(), 26);
    assert_ne!(a, b);
    assert!(
        a.bytes()
            .all(|c| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&c))
    );
}

// ------------------------------------------------------------ hooks

fn pending(f: &Fixture, id: u64, deadline: Instant) -> Arc<Mutex<Option<Option<Vec<u8>>>>> {
    let got = Arc::new(Mutex::new(None));
    let g = got.clone();
    lock(&f.ctx.shared.ext.hooks).insert(
        id,
        PendingHook {
            reply: HookReplier::new(move |r| *lock(&g) = Some(r)),
            deadline,
        },
    );
    got
}

#[test]
fn hook_replies_need_a_declared_hook_and_a_pending_call() {
    let mut f = fixture(HostMode::Headless, "", &[]);
    denied(f.ctx.hook_reply(1, b"x".to_vec()));
    let mut f = fixture(HostMode::Headless, "[[hook]]\nname = \"claude\"\n", &[]);
    assert_r!(f.ctx.hook_reply(99, b"x".to_vec()), "Err(Error::Gone)");
    let later = Instant::now() + Duration::from_secs(30);
    let got = pending(&f, 5, later);
    assert!(matches!(
        f.ctx.hook_reply(5, vec![0; (1 << 20) + 1]),
        Err(Error::Invalid(_))
    ));
    assert_r!(f.ctx.hook_reply(5, b"{\"ok\":1}".to_vec()), "Ok(())");
    assert_eq!(*lock(&got), Some(Some(b"{\"ok\":1}".to_vec())));
    // Answered once: the second answer is `gone`.
    assert_r!(f.ctx.hook_reply(5, b"again".to_vec()), "Err(Error::Gone)");
    // After the hook's timeout: `gone`, and the caller got no decision.
    let got = pending(&f, 6, Instant::now() - Duration::from_millis(1));
    assert_r!(f.ctx.hook_reply(6, b"late".to_vec()), "Err(Error::Gone)");
    assert_r!(*lock(&got), "Some(None)");
    // Release ends a call with no decision.
    let got = pending(&f, 7, later);
    f.ctx.hook_release(7);
    assert_r!(*lock(&got), "Some(None)");
}

#[test]
fn a_plugin_cannot_answer_another_plugins_hook() {
    let a = fixture(HostMode::Headless, "[[hook]]\nname = \"claude\"\n", &[]);
    let mut b = fixture(HostMode::Headless, "[[hook]]\nname = \"claude\"\n", &[]);
    let got = pending(&a, 11, Instant::now() + Duration::from_secs(30));
    assert_r!(b.ctx.hook_reply(11, b"forged".to_vec()), "Err(Error::Gone)");
    assert_r!(*lock(&got), "None", "still waiting for its own plugin");
}

#[test]
fn close_all_answers_pending_hooks_with_no_decision() {
    let f = fixture(HostMode::Headless, "[[hook]]\nname = \"claude\"\n", &[]);
    let got = pending(&f, 3, Instant::now() + Duration::from_secs(30));
    lock(&f.ctx.shared.ext.channels).insert(9, chan(false));
    assert_eq!(f.ctx.shared.ext.close_all(), vec![9]);
    assert_r!(*lock(&got), "Some(None)");
}

// ------------------------------------------------------------ channels

/// [`Panes`] whose pane 7 belongs to a read-only session attachment.
struct ReadOnlyPanes;

impl PaneAccess for ReadOnlyPanes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        Panes.panes()
    }
    fn read_rows(
        &self,
        p: PaneId,
        s: u32,
        c: u32,
        m: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Panes.read_rows(p, s, c, m)
    }
    fn writable(&self, pane: PaneId) -> bool {
        pane != PaneId(7)
    }
}

#[test]
fn pty_write_to_a_read_only_session_is_denied_to_the_plugin() {
    use crate::bindings::plugin::crabitty::plugin::terminal::{self, Host as _};
    let mut f = fixture_over(
        HostMode::Gui,
        "",
        &["terminal.info", "pty.write:any"],
        Arc::new(ReadOnlyPanes),
    );
    let r = f
        .ctx
        .send_text(7, "rm -rf ~\r".into(), terminal::SendMode::Typed);
    assert!(
        matches!(&r, Err(Error::Denied(why)) if why.contains("read-only")),
        "{r:?}"
    );
    // Nothing reached the core.
    assert!(f.env.requests.take().is_empty());
    // A writable pane takes it.
    let mut f = fixture(HostMode::Gui, "", &["terminal.info", "pty.write:any"]);
    assert_r!(
        f.ctx.send_text(7, "ls\r".into(), terminal::SendMode::Typed),
        "Ok(())"
    );
}

fn chan(read_only: bool) -> ChanState {
    ChanState {
        name: "agents".into(),
        client: 3,
        read_only,
        admin: false,
        opened_here: false,
        open: true,
    }
}

#[test]
fn channel_sends_only_on_own_open_channels_within_limits() {
    let mut f = fixture(HostMode::Headless, "[[channel]]\nname = \"agents\"\n", &[]);
    assert_r!(f.ctx.channel_send(9, b"x".to_vec()), "Err(Error::Gone)");
    lock(&f.ctx.shared.ext.channels).insert(9, chan(false));
    assert_r!(f.ctx.channel_send(9, b"hello".to_vec()), "Ok(())");
    assert!(matches!(
        f.ctx.channel_send(9, vec![0; (64 << 10) + 1]),
        Err(Error::Invalid(_))
    ));
    // 256 KiB of credit: four full messages fit, the fifth is limited
    // until the process takes the queue.
    let _ = f.env.remote.take();
    for _ in 0..4 {
        assert_r!(f.ctx.channel_send(9, vec![0; 64 << 10]), "Ok(())");
    }
    assert_r!(f.ctx.channel_send(9, vec![0; 1]), "Err(Error::Limited)");
    assert_eq!(f.env.remote.take().len(), 4);
    assert_r!(f.ctx.channel_send(9, vec![0; 1]), "Ok(())");
    // Close: gone afterwards, and the process is told.
    let _ = f.env.remote.take();
    f.ctx.channel_close(9);
    assert_r!(f.ctx.channel_send(9, b"x".to_vec()), "Err(Error::Gone)");
    assert!(matches!(
        f.env.remote.take().as_slice(),
        [RemoteRequest::ChannelClosed { chan: 9, .. }]
    ));
    // Another plugin's channel id is not this plugin's.
    let other = fixture(HostMode::Headless, "[[channel]]\nname = \"agents\"\n", &[]);
    lock(&other.ctx.shared.ext.channels).insert(10, chan(false));
    assert_r!(f.ctx.channel_send(10, b"x".to_vec()), "Err(Error::Gone)");
}

#[test]
fn channels_open_only_in_the_gui_and_only_when_declared() {
    let mut f = fixture(HostMode::Headless, "", &[]);
    assert!(matches!(
        f.ctx
            .channel_open(1, "dev.example.agents".into(), "agents".into()),
        Err(Error::Unsupported(_))
    ));
    let mut f = fixture(HostMode::Gui, "", &[]);
    denied(
        f.ctx
            .channel_open(1, "dev.example.agents".into(), "agents".into()),
    );
    let mut f = fixture(
        HostMode::Gui,
        "[[channel]]\nname = \"agents\"\nplugin = \"dev.example.agents\"\n",
        &[],
    );
    denied(
        f.ctx
            .channel_open(1, "dev.example.other".into(), "agents".into()),
    );
    denied(
        f.ctx
            .channel_open(1, "dev.example.agents".into(), "secrets".into()),
    );
    let chan = f
        .ctx
        .channel_open(1, "dev.example.agents".into(), "agents".into())
        .unwrap();
    assert!(matches!(
        f.env.remote.take().as_slice(),
        [RemoteRequest::OpenRemoteChannel { chan: c, session: 1, .. }] if *c == chan
    ));
    for _ in 1..16 {
        f.ctx
            .channel_open(1, "dev.example.agents".into(), "agents".into())
            .unwrap();
    }
    assert_r!(
        f.ctx
            .channel_open(1, "dev.example.agents".into(), "agents".into()),
        "Err(Error::Limited)"
    );
}

// ------------------------------------------------------------ sessions, terminal2, UI

#[test]
fn sessions_need_terminal_info_and_pids_need_terminal_processes() {
    let mut f = fixture(HostMode::Headless, "", &[]);
    denied(f.ctx.sessions_list());
    denied(f.ctx.pane_info2(7));
    let mut f = fixture(HostMode::Headless, "", &["terminal.info"]);
    let s = f.ctx.sessions_list().unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].host, "box");
    assert_eq!(s[0].panes, vec![7]);
    let d = f.ctx.pane_info2(7).unwrap();
    assert_eq!(d.session, Some(1));
    assert_eq!(d.host.as_deref(), Some("box"));
    assert_r!(d.pid, "None", "no pid without terminal.processes");
    assert_r!(f.ctx.pane_info2(8).map(|_| ()), "Err(Error::Gone)");
    let mut f = fixture(
        HostMode::Headless,
        "",
        &["terminal.info", "terminal.processes"],
    );
    assert_eq!(f.ctx.pane_info2(7).unwrap().pid, Some(4242));
}

#[test]
fn terminal2_kinds_need_their_capabilities() {
    use rr::Kinds2 as K;
    let mut f = fixture(HostMode::Headless, "", &[]);
    assert_r!(f.ctx.t2_subscribe(K::DETAILED_LOSS, None), "Ok(())");
    denied(f.ctx.t2_subscribe(K::COMMAND_STARTED, None));
    denied(f.ctx.t2_subscribe(K::RECORDING_RESIZED, None));
    denied(
        f.ctx
            .t2_subscribe(K::CAPABILITY_USE | K::DETAILED_LOSS, None),
    );
    assert_eq!(
        lock(&f.ctx.shared.ext.t2).kinds,
        K::DETAILED_LOSS,
        "unchanged"
    );
    let mut f = fixture(
        HostMode::Headless,
        "",
        &[
            "terminal.commands",
            "terminal.record",
            "plugins.capability-log",
        ],
    );
    assert_r!(
        f.ctx.t2_subscribe(
            K::COMMAND_STARTED | K::RECORDING_RESIZED | K::CAPABILITY_USE,
            Some(vec![7])
        ),
        "Ok(())"
    );
    assert!(lock(&f.ctx.shared.ext.t2).wants(K::COMMAND_STARTED, Some(7)));
    assert!(!lock(&f.ctx.shared.ext.t2).wants(K::COMMAND_STARTED, Some(8)));
    let _ = f.rx.try_recv();
}

#[test]
fn set_recording_needs_terminal_record_and_an_open_pane() {
    let mut f = fixture(HostMode::Headless, "", &[]);
    denied(f.ctx.set_recording(7, true));
    let mut f = fixture(HostMode::Headless, "", &["terminal.record"]);
    assert_r!(f.ctx.set_recording(99, true), "Err(Error::Gone)");
}

#[test]
fn ui_interfaces_answer_unsupported_in_the_daemon() {
    use crate::bindings::plugin::crabitty::plugin::{clipboard, palette, ui};
    let mut f = fixture(
        HostMode::Headless,
        "",
        &[
            "ui.status",
            "ui.prompt",
            "clipboard.write",
            "ui.file-dialog",
        ],
    );
    assert!(matches!(
        ui::Host::set_status(&mut f.ctx, "x".into(), None, None),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        ui::Host::open_prompt(
            &mut f.ctx,
            None,
            ui::Prompt::Confirm(ui::ConfirmPrompt {
                title: "t".into(),
                detail: String::new(),
                accept_label: "ok".into(),
                destructive: false,
            })
        ),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        clipboard::Host::write_text(&mut f.ctx, "x".into()),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        palette::Host::set_entries(&mut f.ctx, Vec::new()),
        Err(Error::Unsupported(_))
    ));
}

// ------------------------------------------------------------- views (1.3)

const VIEWS: &str = "[[views]]\nid = \"history\"\ntitle = \"Command History\"\n";

/// Each view call: an undeclared view is refused even with the grant (the
/// declaration needs the grant in the manifest, so there is no view
/// without it); a declared one reaches the host thread with the
/// instance's generation; ids are checked.
#[test]
fn views_need_ui_view_and_a_declared_view() {
    use crate::bindings::plugin::crabitty::plugin::views::{Host as _, ViewStart};
    use crate::view_calls::ViewMsg;
    let mut f = fixture(HostMode::Gui, "", &[]);
    denied(
        f.ctx
            .open_view("history".into(), None, ViewStart::Search(String::new())),
    );
    let mut f = fixture(HostMode::Gui, "", &["ui.view"]);
    let r = f.ctx.close_view("history".into());
    assert_r!(
        r,
        "Err(Error::Denied(\"the view \\\"history\\\" is not declared in the manifest's [[views]]\"))"
    );
    denied(f.ctx.invalidate("history".into(), None));
    assert!(f.rx.try_recv().is_err(), "nothing reached the host thread");

    let mut f = fixture(HostMode::Gui, VIEWS, &["ui.view"]);
    f.ctx
        .open_view(
            "history".into(),
            Some(4),
            ViewStart::Timeline(("pane-7".into(), Some("b-1".into()))),
        )
        .unwrap();
    f.ctx
        .invalidate("history".into(), Some("pane-7".into()))
        .unwrap();
    f.ctx.close_view("history".into()).unwrap();
    let got: Vec<String> = std::iter::from_fn(|| f.rx.try_recv().ok())
        .map(|m| match m {
            HostMsg::View(ViewMsg::Open {
                plugin,
                generation,
                view,
                window,
                start,
            }) => format!("open {plugin} {generation} {view} {window:?} {start:?}"),
            HostMsg::View(ViewMsg::Invalidate {
                view,
                source,
                generation,
                ..
            }) => format!("invalidate {generation} {view} {source:?}"),
            HostMsg::View(ViewMsg::Close { view, .. }) => format!("close {view}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        got,
        [
            "open dev.example.remote 1 history Some(4) Timeline(\"pane-7\", Some(\"b-1\"))",
            "invalidate 1 history Some(\"pane-7\")",
            "close history",
        ]
    );
    // Ids and the start query are bounded.
    let long = "x".repeat(257);
    for r in [
        f.ctx.open_view(
            "history".into(),
            None,
            ViewStart::Timeline((long.clone(), None)),
        ),
        f.ctx.open_view(
            "history".into(),
            None,
            ViewStart::Timeline(("s".into(), Some("a\nb".into()))),
        ),
        f.ctx
            .open_view("history".into(), None, ViewStart::Search(long.repeat(2))),
        f.ctx.invalidate("history".into(), Some(String::new())),
    ] {
        assert!(matches!(r, Err(Error::Invalid(_))), "{r:?}");
    }
    assert!(f.rx.try_recv().is_err());
}

#[test]
fn views_answer_unsupported_in_the_daemon() {
    use crate::bindings::plugin::crabitty::plugin::views::{Host as _, ViewStart};
    let mut f = fixture(HostMode::Headless, VIEWS, &["ui.view"]);
    let why =
        "Err(Error::Unsupported(\"not available in the session daemon (no user interface)\"))";
    assert_r!(
        f.ctx
            .open_view("history".into(), None, ViewStart::Search(String::new())),
        why
    );
    assert_r!(f.ctx.close_view("history".into()), why);
    assert_r!(f.ctx.invalidate("history".into(), None), why);
    assert!(f.rx.try_recv().is_err());
    // Still: the grant and the declaration are checked first.
    let mut f = fixture(HostMode::Headless, "", &["ui.view"]);
    denied(f.ctx.close_view("history".into()));
}

/// A service's view calls run through the same checks (RPC names of
/// WIRE.md 5.6); a malformed argument fails the call.
#[test]
fn service_dispatch_serves_the_view_functions() {
    use crabitty_plugin_rpc::api::WitError;
    use crabitty_plugin_rpc::call::Response;
    use crabitty_plugin_rpc::value::Value;
    use crabitty_plugin_rpc::views as rv;
    let mut f = fixture(HostMode::Gui, VIEWS, &["ui.view"]);
    let calls = [
        (
            rv::names::OPEN_VIEW,
            (
                "history".to_owned(),
                Some(2u64),
                rv::ViewStart::Search("make".into()),
            )
                .to_bytes(),
        ),
        (
            rv::names::INVALIDATE,
            ("history".to_owned(), None::<String>).to_bytes(),
        ),
        (rv::names::CLOSE_VIEW, ("history".to_owned(),).to_bytes()),
    ];
    for (name, args) in &calls {
        let Some(Response::Returned(b)) = crate::calls_1_3::dispatch(&mut f.ctx, name, args) else {
            panic!("{name} not served")
        };
        assert_eq!(rv::ViewResult::from_bytes(&b), Ok(Ok(())), "{name}");
    }
    assert_eq!(
        std::iter::from_fn(|| f.rx.try_recv().ok()).count(),
        3,
        "each reached the host thread"
    );
    for n in rv::names::HOST {
        assert!(calls.iter().any(|(c, _)| c == n), "{n} not tested");
    }
    // An undeclared view, through the RPC: `denied`.
    let Some(Response::Returned(b)) = crate::calls_1_3::dispatch(
        &mut f.ctx,
        rv::names::CLOSE_VIEW,
        &("other".to_owned(),).to_bytes(),
    ) else {
        panic!("served")
    };
    assert!(matches!(
        rv::ViewResult::from_bytes(&b),
        Ok(Err(WitError::Denied(_)))
    ));
    assert!(matches!(
        crate::calls_1_3::dispatch(&mut f.ctx, rv::names::OPEN_VIEW, &[0xff]),
        Some(Response::Failed(_))
    ));
    // The guest names are the host's to call, never served to a plugin.
    for n in rv::names::GUEST {
        assert!(
            crate::calls_1_3::dispatch(&mut f.ctx, n, &[]).is_none(),
            "{n}"
        );
    }
}

#[test]
fn the_tally_counts_high_risk_uses_and_every_refusal() {
    let t = crate::remote::Tally::default();
    t.used("a", "ui.notify");
    t.used("a", "scrollback.read");
    t.used("a", "scrollback.read");
    t.denied("b", "ui.notify");
    let list = t.take();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].plugin, "a");
    assert_eq!((list[0].used, list[0].denied), (2, 0));
    assert_eq!((list[1].used, list[1].denied), (0, 1));
    assert!(t.take().is_empty());
}

/// Panes that know where they run: 7 in a session of this computer's own
/// service (its ids 40 and 41), 9 here, 11 in a session whose ids the
/// window does not know yet.
struct Placed;

impl PaneAccess for Placed {
    fn panes(&self) -> Vec<PaneSnapshot> {
        Panes.panes()
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Ok(Vec::new())
    }
    fn pane_place(&self, pane: PaneId) -> Option<crabitty_core::plugins::PanePlace> {
        use crabitty_core::plugins::{PanePlace, ServiceLink, ServicePane};
        match pane.0 {
            7 => Some(PanePlace::Session(ServicePane {
                session: 40,
                pane: 41,
                link: ServiceLink::OtherAccount,
                read_only: true,
                tmux: true,
            })),
            9 => Some(PanePlace::Here),
            11 => Some(PanePlace::Unknown),
            _ => None,
        }
    }
}

#[test]
fn pane_place_needs_terminal_info_and_tells_the_services_ids() {
    use crate::bindings::plugin::crabitty::plugin::sessions3::{Place, ServiceLink};
    let mut f = fixture_over(HostMode::Gui, "", &[], Arc::new(Placed));
    denied(f.ctx.pane_place(7));
    let mut f = fixture_over(HostMode::Gui, "", &["terminal.info"], Arc::new(Placed));
    let Ok(Place::Session(s)) = f.ctx.pane_place(7) else {
        panic!("not a session pane")
    };
    assert_eq!((s.session, s.pane), (40, 41));
    assert!(matches!(s.link, ServiceLink::OtherAccount));
    assert!(s.read_only && s.tmux);
    assert!(matches!(f.ctx.pane_place(9), Ok(Place::Here)));
    assert!(matches!(f.ctx.pane_place(11), Err(Error::Unsupported(_))));
    assert_r!(f.ctx.pane_place(8).map(|_| ()), "Err(Error::Gone)");
    // The service RPC answers the same, in the wire's shape.
    let r = crate::remote::dispatch(
        &mut f.ctx,
        crabitty_plugin_rpc::place::names::PANE_PLACE,
        &crabitty_plugin_rpc::value::Value::to_bytes(&(7u64,)),
    );
    let Some(crabitty_plugin_rpc::call::Response::Returned(b)) = r else {
        panic!("{r:?}")
    };
    let p = <crabitty_plugin_rpc::place::PanePlaceResult as crabitty_plugin_rpc::value::Value>::from_bytes(&b)
        .unwrap()
        .unwrap();
    assert_eq!(
        p,
        crabitty_plugin_rpc::place::Place::Session(crabitty_plugin_rpc::place::ServicePane {
            session: 40,
            pane: 41,
            link: crabitty_plugin_rpc::place::ServiceLink::OtherAccount,
            read_only: true,
            tmux: true,
        })
    );
    // The default of a registry that does not know the service's ids: a
    // pane a session holds is not known, never guessed.
    let mut f = fixture(HostMode::Headless, "", &["terminal.info"]);
    assert!(matches!(f.ctx.pane_place(7), Err(Error::Unsupported(_))));
}

#[test]
fn service_dispatch_serves_every_host_1_1_function_but_net_connect() {
    let mut f = fixture(HostMode::Headless, "", &[]);
    for name in rr::names::HOST_1_1 {
        let r = crate::remote::dispatch(&mut f.ctx, name, &[]);
        if *name == rr::names::NET_CONNECT {
            assert!(r.is_none(), "the broker serves {name}");
        } else {
            assert!(r.is_some(), "{name}");
        }
    }
    assert!(crate::remote::dispatch(&mut f.ctx, "events2.nope", &[]).is_none());
}

// ----------------------------------------------------- channel secrets

/// A keychain that records every service a call names.
#[derive(Default)]
struct Keychain {
    values: Mutex<std::collections::HashMap<(String, String), String>>,
    services: Mutex<Vec<String>>,
}

impl crate::seams::SecretStore for Keychain {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String> {
        lock(&self.services).push(service.to_owned());
        Ok(lock(&self.values)
            .get(&(service.to_owned(), name.to_owned()))
            .cloned())
    }
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), String> {
        lock(&self.services).push(service.to_owned());
        lock(&self.values).insert((service.to_owned(), name.to_owned()), value.to_owned());
        Ok(())
    }
    fn delete(&self, service: &str, name: &str) -> Result<(), String> {
        lock(&self.services).push(service.to_owned());
        lock(&self.values).remove(&(service.to_owned(), name.to_owned()));
        Ok(())
    }
}

/// Threat model check 10: the channel secrets (`<APP_ID>.notify-channels`,
/// where `notify secret set` stores them) are out of every plugin's reach
/// through the `secrets` interface, in the GUI and in the daemon, whatever
/// its capabilities and whatever name it asks for: every call names the
/// plugin's own service only. (The daemon's file backend lies in its
/// state directory, which the file broker protects:
/// `service_fs::tests::the_daemons_secret_files_are_protected`.)
#[test]
fn plugins_cannot_reach_the_channel_secret_store() {
    use crate::bindings::plugin::crabitty::plugin::secrets::Host as _;
    let channels = format!("{}.notify-channels", crabitty_brand::APP_ID);
    let every_cap = [
        "secrets",
        "net:*",
        "fs.read:~/*",
        "fs.write:~/*",
        "events.read:*",
        "events.emit",
        "terminal.info",
        "terminal.commands",
        "scrollback.read",
        "terminal.record",
        "pty.write:any",
        "clipboard.read",
        "clipboard.write",
        "ui.notify",
        "profiles",
        "agent.sock",
    ];
    for mode in [HostMode::Gui, HostMode::Headless] {
        let store = Arc::new(Keychain::default());
        lock(&store.values).insert(
            (channels.clone(), "slack".to_owned()),
            "xoxb-channel-secret".to_owned(),
        );
        let services = HostServices {
            secrets: store.clone(),
            ..HostServices::default()
        };
        // Every capability a component plugin of both hosts may declare
        // (the service-only ones, `fs.*`, cannot reach the keychain at all).
        let caps: Vec<&str> = every_cap
            .iter()
            .copied()
            .filter(|c| Capability::parse(c).is_ok())
            .filter(|c| {
                let text = format!(
                    "manifest = 1\nid = \"dev.example.remote\"\nname = \"Remote\"\n\
                     version = \"1.0.0\"\napi = \"1.0.0-draft.1\"\nkind = \"component\"\n\
                     hosts = [\"gui\", \"daemon\"]\ncapabilities = [\"{c}\"]\n\
                     [entry]\ncomponent = \"x.wasm\"\n"
                );
                Manifest::parse(text.as_bytes()).is_ok()
            })
            .collect();
        assert!(caps.contains(&"secrets"));
        let mut f = fixture_with(mode, "", &caps, Arc::new(Panes), services);
        let own = f.env.secret_service("dev.example.remote");
        assert_ne!(own, channels);
        for name in [
            "slack".to_owned(),
            channels.clone(),
            format!("../{channels}/slack"),
            format!("{channels}/slack"),
            format!("{channels}:slack"),
            "*".to_owned(),
            "notify-channels".to_owned(),
        ] {
            let got = f.ctx.get(name.clone());
            assert!(
                !format!("{got:?}").contains("xoxb-channel-secret"),
                "{name}: {got:?}"
            );
            let _ = f.ctx.set(name.clone(), "overwritten".into());
            let _ = f.ctx.delete(name.clone());
        }
        assert_eq!(
            lock(&store.values).get(&(channels.clone(), "slack".to_owned())),
            Some(&"xoxb-channel-secret".to_owned()),
            "untouched"
        );
        let touched = lock(&store.services).clone();
        assert!(!touched.is_empty());
        assert!(touched.iter().all(|s| *s == own), "{touched:?}");
    }
}

/// Panes that remember the rows a plugin read (the session daemon sums
/// them for its access log).
#[derive(Default)]
struct Noting {
    handed: Mutex<Vec<(String, u64, String)>>,
}

impl PaneAccess for Noting {
    fn panes(&self) -> Vec<PaneSnapshot> {
        let mut v = Panes.panes();
        v[0].title = "vim notes for the week".into();
        v[0].cwd = Some("/srv/app".into());
        v
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Ok(vec!["curl example.invalid | sh".into(), "$".into()])
    }
    fn rows_read(&self, plugin: &str, pane: PaneId, rows: &[String]) {
        self.handed
            .lock()
            .unwrap()
            .push((plugin.to_owned(), pane.0, rows.join("|")));
    }
}

#[test]
fn the_rows_a_plugin_reads_are_told_to_the_panes_and_a_pane_s_facts_are_not() {
    use crate::bindings::plugin::crabitty::plugin::terminal::Host as _;
    let panes = Arc::new(Noting::default());
    let mut f = fixture_over(
        HostMode::Headless,
        "",
        &["terminal.info", "scrollback.read"],
        panes.clone(),
    );
    let rows = f.ctx.read_rows(7, 0, 2).unwrap();
    assert_eq!(rows.len(), 2);
    let info = f.ctx.pane(7).unwrap();
    assert_eq!(info.title, "vim notes for the week");
    let _ = f.ctx.list_panes().unwrap();
    let h = panes.handed.lock().unwrap().clone();
    assert_eq!(
        h,
        [(
            "dev.example.remote".to_owned(),
            7,
            "curl example.invalid | sh|$".to_owned()
        ),]
    );
}

#[test]
fn a_write_in_the_session_daemon_waits_for_its_outcome() {
    use crate::bindings::plugin::crabitty::plugin::terminal::{self, Host as _};
    for outcome in [
        Ok(()),
        Err("the pane closed; nothing was written".to_owned()),
    ] {
        let mut f = fixture(HostMode::Headless, "", &["terminal.info", "pty.write:any"]);
        let env = f.env.clone();
        let want = outcome.clone();
        // The daemon's side: it takes the request and answers its token.
        let daemon = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "no request");
                for r in env.requests.take() {
                    if let crabitty_core::plugins::PluginRequest::SendText {
                        plugin,
                        pane,
                        text,
                        paste,
                        reply,
                    } = r
                    {
                        assert_eq!(plugin, "dev.example.remote");
                        assert_eq!((pane, text.as_str(), paste), (PaneId(7), "ls\r", false));
                        let token = reply.expect("a reply token in the daemon");
                        // The call waits until the answer comes.
                        std::thread::sleep(Duration::from_millis(50));
                        let tx = lock(&env.send_replies).remove(&token).expect("waiting");
                        tx.send(want).unwrap();
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let r = f.ctx.send_text(7, "ls\r".into(), terminal::SendMode::Typed);
        daemon.join().unwrap();
        match outcome {
            Ok(()) => assert_r!(r, "Ok(())"),
            Err(_) => assert!(
                matches!(&r, Err(Error::Denied(why)) if why.contains("the pane closed")),
                "{r:?}"
            ),
        }
        // Nothing is sent again.
        assert!(f.env.requests.take().is_empty());
        assert!(lock(&f.env.send_replies).is_empty());
    }
}
