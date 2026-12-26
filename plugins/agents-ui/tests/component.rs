//! The committed component (`pkg/agents-ui.wasm`) in the real GUI plugin
//! host: it loads with its manifest, opens the `agents` channel in every
//! attached session (`RemoteRequest::OpenRemoteChannel`, which the GUI's
//! glue maps to `SessionLink::open_channel`), shows the daemon plugin's
//! sessions in its status segment, asks about a held permission request
//! with a confirm dialog and sends the answer as `decide`; a dismissed
//! dialog answers nothing. Demo mode shows the same views without a daemon.
//! The daemon side is played by this test (schema messages, as
//! `plugins/agents` sends them).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::{
    BridgeStart, ChannelOpen, Invocation, PaneAccess, PaneAccessError, PaneSnapshot, PluginBridge,
    PluginRequest, RemoteRequest, SessionSnapshot, UiEvent,
};
use crabitty_plugin_agents_ui::schema::{Agent, ClientMsg, ServerMsg, SessionView, State};
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_host::{HostOptions, HostServices, PluginHost};
use crabitty_plugin_package::grants::{Grant, GrantHow, Grants};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_testkit::{InProcessCompiler, Testkit};

const ID: &str = "io.zerkersec.agents-ui";
const WAIT: Duration = Duration::from_secs(60);
/// What to do when the committed component is older than these sources.
const STALE: &str = "pkg/agents-ui.wasm is older than its sources: run plugins/agents-ui/build.sh \
                     and commit pkg/agents-ui.wasm and agents-ui.sources";

fn pkg() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("pkg")
}

struct NoWake;
impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

/// Two panes in session 5 (one focused) and the session itself.
struct SessionPanes;

impl PaneAccess for SessionPanes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        vec![PaneSnapshot {
            pane: PaneId(11),
            tab: TabId(1),
            window: WindowId(1),
            title: "claude".into(),
            cwd: Some("/home/user/parser".into()),
            foreground: Some("claude".into()),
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
        Err(PaneAccessError::Gone)
    }
    fn sessions(&self) -> Vec<SessionSnapshot> {
        vec![SessionSnapshot {
            id: 5,
            name: "work".into(),
            host: "build-box".into(),
            created_ms: 0,
            panes: vec![PaneId(11)],
            clients: 1,
        }]
    }
}

struct Gui {
    host: PluginHost,
    root: PathBuf,
    requests: Vec<PluginRequest>,
    remote: Vec<RemoteRequest>,
}

impl Drop for Gui {
    fn drop(&mut self) {
        self.host.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Gui {
    fn start() -> Self {
        if !crabitty_core::trace::first_frame_presented() {
            crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "test");
        }
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "agents-ui-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let layout = Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: None,
        };
        let text = std::fs::read_to_string(pkg().join("plugin.toml")).unwrap();
        let manifest = Manifest::parse(text.as_bytes()).unwrap();
        let dir = layout.version_dir(&manifest.id, &manifest.version);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), &text).unwrap();
        let wasm = std::fs::read(pkg().join("agents-ui.wasm")).unwrap();
        std::fs::write(dir.join("agents-ui.wasm"), &wasm).unwrap();
        let index = ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: vec![IndexEntry {
                manifest: manifest.clone(),
                trust: TrustLevel::Bundled,
                enabled: true,
                dir: dir.clone(),
                manifest_stamp: FileStamp::of(&dir.join("plugin.toml")).unwrap_or_default(),
                entry_sha256: crabitty_plugin_host::aot::sha256(&wasm),
                palette: Vec::new(),
                profiles: Vec::new(),
            }],
        };
        crabitty_plugin_host::indexio::write(&layout, &index).unwrap();
        let mut grants = Grants::default();
        for capability in manifest.capabilities.clone() {
            grants
                .plugin
                .entry(manifest.id.clone())
                .or_default()
                .push(Grant {
                    capability,
                    how: GrantHow::Install,
                    at: 0,
                });
        }
        std::fs::create_dir_all(layout.state.join("plugins")).unwrap();
        std::fs::write(
            layout.state.join("plugins/grants.toml"),
            toml::to_string(&grants).unwrap(),
        )
        .unwrap();
        let services = HostServices {
            compiler: Arc::new(InProcessCompiler),
            ..HostServices::default()
        };
        let mut options = HostOptions::new(layout, crabitty_config::model::Plugins::default());
        options.services = services;
        let mut host = PluginHost::new(options);
        host.start(BridgeStart {
            waker: Arc::new(NoWake),
            panes: Arc::new(SessionPanes),
            commands: Arc::new(crabitty_core::events::CommandLog::new()),
        })
        .unwrap();
        host.ui_idle();
        Self {
            host,
            root,
            requests: Vec::new(),
            remote: Vec::new(),
        }
    }

    fn pump(&mut self) {
        self.requests.extend(self.host.take_requests());
        self.remote.extend(self.host.take_remote_requests());
    }

    fn until<T>(&mut self, what: &str, mut f: impl FnMut(&mut Self) -> Option<T>) -> T {
        let end = Instant::now() + WAIT;
        loop {
            self.pump();
            if let Some(t) = f(self) {
                return t;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn status(&self) -> Option<String> {
        self.host
            .contributions()
            .status
            .iter()
            .find(|s| s.plugin == ID && s.item == "waiting")
            .map(|s| s.text.clone())
    }

    /// Client messages the plugin sent on `chan`, taken.
    fn sent(&mut self, chan: u64) -> Vec<ClientMsg> {
        self.pump();
        let mut out = Vec::new();
        self.remote.retain(|r| match r {
            RemoteRequest::ChannelData { chan: c, bytes } if *c == chan => {
                out.push(ClientMsg::decode(bytes).expect("schema message"));
                false
            }
            _ => true,
        });
        out
    }

    fn confirm(&mut self) -> (u64, String, String) {
        self.until("a confirm dialog", |g| {
            let i = g
                .requests
                .iter()
                .position(|r| matches!(r, PluginRequest::Confirm { .. }))?;
            match g.requests.remove(i) {
                PluginRequest::Confirm {
                    prompt, request, ..
                } => Some((prompt, request.title, request.detail)),
                _ => None,
            }
        })
    }
}

fn session(key: &str, state: State, perms: u32) -> SessionView {
    SessionView {
        key: key.into(),
        agent: Agent::Claude,
        session_id: key.split_once(':').unwrap().1.into(),
        state,
        title: "parser".into(),
        cwd: Some("/home/user/parser".into()),
        pane: Some(11),
        session: Some(5),
        in_pane: true,
        read_only: false,
        demo: false,
        updated_ms: 1,
        permissions: perms,
        entries: 0,
        running: true,
        transcript: true,
        session_name: Some("work".into()),
        tab: Some(1),
        ..SessionView::default()
    }
}

#[test]
fn the_component_talks_to_the_daemon_plugin_over_the_channel() {
    let mut g = Gui::start();
    // Activation lists the sessions and opens the channel in session 5.
    let chan = g.until("the channel to open", |g| {
        g.remote.iter().find_map(|r| match r {
            RemoteRequest::OpenRemoteChannel {
                chan,
                opener,
                session: 5,
                plugin,
                name,
            } if opener == ID && plugin == "io.zerkersec.agents" && name == "agents" => Some(*chan),
            _ => None,
        })
    });
    // The daemon accepted it (the GUI glue's ChannelOpened).
    g.host
        .channel_open(ChannelOpen {
            chan,
            client: 1,
            read_only: false,
            admin: false,
            plugin: "io.zerkersec.agents".into(),
            name: "agents".into(),
            peer: crabitty_core::plugins::ChannelPeer::Local,
        })
        .unwrap();
    // The plugin's `opened` handler sends both itself (`channels.send`
    // inside `opened`): the host marks the channel open before the
    // handler runs, tells the other side first, and keeps it open.
    g.until("the opened handler's sends", |g| {
        g.pump();
        let data = g
            .remote
            .iter()
            .filter(|r| matches!(r, RemoteRequest::ChannelData { chan: c, .. } if *c == chan))
            .count();
        (data >= 2).then_some(())
    });
    let opened_at = g
        .remote
        .iter()
        .position(|r| matches!(r, RemoteRequest::ChannelOpened { chan: c } if *c == chan))
        .expect("the host told the daemon the channel opened");
    let first_data = g
        .remote
        .iter()
        .position(|r| matches!(r, RemoteRequest::ChannelData { chan: c, .. } if *c == chan))
        .unwrap();
    assert!(opened_at < first_data, "{:?}", g.remote);
    assert!(
        !g.remote
            .iter()
            .any(|r| matches!(r, RemoteRequest::ChannelClosed { chan: c, .. } if *c == chan)),
        "{:?}",
        g.remote
    );
    let hello = g.sent(chan);
    // Broken, the window would not be sent the agents that came after the
    // first schema.
    assert_eq!(
        hello[..2],
        [ClientMsg::Hello { schema: 2 }, ClientMsg::List],
        "{STALE}"
    );
    // The daemon plugin answers.
    let send = |g: &mut Gui, m: ServerMsg| g.host.channel_data(chan, m.encode());
    send(
        &mut g,
        ServerMsg::Hello {
            schema: 2,
            read_only: false,
            demo: false,
            can_decide: true,
        },
    );
    send(
        &mut g,
        ServerMsg::Sessions {
            sessions: vec![
                session("claude:s1", State::Working, 0),
                session("claude:s2", State::Waiting, 0),
            ],
        },
    );
    g.until("the status segment", |g| {
        (g.status().as_deref() == Some("1 agent waiting")).then_some(())
    });
    // The robot and the number of running agents beside it, and the
    // tooltip that says how many of how many wait (API 1.7). Broken, the
    // committed component was not rebuilt from this source (`build.sh`),
    // or the call does not reach the segment.
    g.until("the status icon", |g| {
        g.host
            .contributions()
            .status
            .iter()
            .find(|s| s.plugin == ID && s.item == "waiting")
            .filter(|s| {
                s.icon == Some(crabitty_core::plugins::StatusIcon::Robot)
                    && s.short.as_deref() == Some("2")
                    && s.tooltip.as_deref() == Some("1 of 2 agents waiting")
            })
            .map(|_| ())
    });
    // A held request: a confirm dialog with plain text; Allow sends decide.
    send(
        &mut g,
        ServerMsg::Permission {
            id: 42,
            agent_session: "claude:s1".into(),
            tool: "Bash\u{1b}[2J".into(),
            input_summary: "command: cargo test --workspace".into(),
            expires_ms: 0,
        },
    );
    let (prompt, title, detail) = g.confirm();
    assert_eq!(title, "Claude Code (parser) asks to use Bash[2J");
    assert!(detail.starts_with("command: cargo test --workspace"));
    g.host.ui_event(ID, UiEvent::Confirmed(prompt, true));
    let d = g.until("decide", |g| {
        g.sent(chan)
            .into_iter()
            .find(|m| matches!(m, ClientMsg::Decide { .. }))
    });
    assert_eq!(
        d,
        ClientMsg::Decide {
            id: 42,
            allow: true
        }
    );
    // A second request dismissed: nothing is sent.
    send(
        &mut g,
        ServerMsg::Permission {
            id: 43,
            agent_session: "claude:s1".into(),
            tool: "Edit".into(),
            input_summary: "file_path: /etc/hosts".into(),
            expires_ms: 0,
        },
    );
    let (prompt, ..) = g.confirm();
    g.host.ui_event(ID, UiEvent::Cancelled(prompt));
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !g.sent(chan)
            .iter()
            .any(|m| matches!(m, ClientMsg::Decide { .. })),
        "no answer"
    );
    // The request ends on the daemon: nothing more is asked.
    send(
        &mut g,
        ServerMsg::PermissionClosed {
            id: 43,
            outcome: crabitty_plugin_agents_ui::schema::Outcome::Timeout,
        },
    );
    // "Agents: Install Hooks" asks the daemon of the focused pane for a
    // preview.
    g.host
        .run_action(
            &ActionRef::parse(&format!("{ID}.install-claude")).unwrap(),
            Invocation::default(),
        )
        .unwrap();
    let p = g.until("install preview", |g| {
        g.sent(chan)
            .into_iter()
            .find(|m| matches!(m, ClientMsg::InstallPreview { .. }))
    });
    assert_eq!(
        p,
        ClientMsg::InstallPreview {
            agent: Agent::Claude,
            remove: false
        }
    );
}

#[test]
fn demo_mode_in_the_test_kit() {
    let mut kit = Testkit::load(pkg().join("agents-ui.wasm"))
        .manifest_file(pkg().join("plugin.toml"))
        .trust(TrustLevel::Bundled)
        .grant_all()
        .start()
        .unwrap();
    kit.run_action("demo", None);
    kit.wait_for("the demo status", |k| {
        k.contributions()
            .status
            .iter()
            .any(|s| s.plugin == ID && s.text == "1 agent waiting")
    });
    let panels: HashMap<String, String> = kit
        .requests()
        .into_iter()
        .filter_map(|r| match r {
            PluginRequest::ShowPanel(p) => Some((p.panel, p.title)),
            _ => None,
        })
        .collect();
    assert_eq!(panels.get("sessions").map(String::as_str), Some("Agents"));
    assert!(
        kit.requests()
            .iter()
            .any(|r| matches!(r, PluginRequest::Confirm { .. }))
    );
}

/// Broken, one of the "Start … Here" actions would start another agent, or
/// be refused by the host because the manifest does not allow its program.
#[test]
fn each_start_action_opens_its_own_program_in_the_panes_folder() {
    let mut g = Gui::start();
    g.until("the plugin to start", |g| {
        g.remote
            .iter()
            .any(|r| matches!(r, RemoteRequest::OpenRemoteChannel { .. }))
            .then_some(())
    });
    for (n, agent) in Agent::KNOWN.into_iter().enumerate() {
        g.host
            .run_action(
                &ActionRef::parse(&format!("{ID}.start-{}", agent.name())).unwrap(),
                Invocation::default(),
            )
            .unwrap();
        let end = Instant::now() + WAIT;
        let (token, argv, cwd) = loop {
            g.pump();
            let i = g
                .requests
                .iter()
                .position(|r| matches!(r, PluginRequest::OpenPane { .. }));
            if let Some(i) = i
                && let PluginRequest::OpenPane {
                    token, argv, cwd, ..
                } = g.requests.remove(i)
            {
                break (token, argv, cwd);
            }
            assert!(
                Instant::now() < end,
                "{} was not started; {STALE}",
                agent.title()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(argv, Some(vec![agent.name().to_owned()]));
        assert_eq!(cwd.as_deref(), Some("/home/user/parser"));
        g.host.pane_opened(ID, token, Ok(PaneId(100 + n as u64)));
    }
}

/// Broken, an agent would have no "Start … Here" action in the palette, or
/// one whose program the manifest does not allow.
#[test]
fn the_manifest_names_every_agent() {
    let text = std::fs::read_to_string(pkg().join("plugin.toml")).unwrap();
    let m: toml::Table = toml::from_str(&text).unwrap();
    let names: Vec<&str> = Agent::KNOWN.iter().map(|a| a.name()).collect();
    let open = format!("pane.open:{}", names.join(","));
    assert!(
        m["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c.as_str() == Some(open.as_str())),
        "{open}"
    );
    let starts: Vec<(&str, &str)> = m["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["name"].as_str().unwrap(), a["title"].as_str().unwrap()))
        .filter(|(n, _)| n.starts_with("start-"))
        .collect();
    let want: Vec<(String, String)> = Agent::KNOWN
        .iter()
        .map(|a| {
            (
                format!("start-{}", a.name()),
                format!("Agents: Start {} Here", a.title()),
            )
        })
        .collect();
    let want: Vec<(&str, &str)> = want.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
    assert_eq!(starts, want);
}
