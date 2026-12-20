//! One sample of every message kind, with every field set to a value that
//! is not its default where the type allows it, for the golden fixtures.

use crabitty_session_proto::Message;
use crabitty_session_proto::automation::{
    CaptureWhat2, InputItem, Key, KeyMods, KeyPress, ManageOp, MouseMode, PaneModes, PaneOnExit,
    ScreenEnd, ScreenPart, SplitAxis, StyledRow, TreePane2, TreeSession2, TreeTab2, WatchTarget,
};
use crabitty_session_proto::command::{
    CommandRec, CommandRows, CommandState, MarkLevel, Refusal, RowsLost,
};
use crabitty_session_proto::control::{
    CaptureWhat, ControlInfo, ControlTransport, Gap, OutputPartial, ReadCursor, ReadStart, Rights,
    RowText, SendMode, TextScope, TokenInfo, WaitFor, WaitResult,
};
use crabitty_session_proto::features;
use crabitty_session_proto::host_stats::{Battery, BatteryState, DiskStat, HostSample};
use crabitty_session_proto::ids::{ClientId, Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{
    Axis, Dir, Intent, IntentOutcome, Launch, ParkReason, RestoreHow, SizePolicy, TaskSelector,
};
use crabitty_session_proto::layout::{
    ExitDoc, JobDoc, JobStateDoc, LayoutDoc, Node, PaneFacts, PaneMetaDoc, Progress, TabDoc,
    TaskStateDoc, TrayDoc,
};
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::*;
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};
use crabitty_session_proto::sharing::{
    RosterEntry, RosterWho, ShareAccount, ShareAccountById, ShareAccountId, ShareAttachment,
    ShareSocket,
};
use crabitty_session_proto::shown::{ShownSession, ShownView};
use crabitty_session_proto::token::TokenValue;

fn facts(p: u64) -> PaneFacts {
    PaneFacts {
        pane: PaneId(p),
        instance: Instance(2),
        profile: Some("default".into()),
        program: "bash".into(),
        integrated: true,
        exited: if p == 3 {
            Some(ExitDoc {
                code: Some(1),
                signal: None,
            })
        } else {
            None
        },
        command_since_ms: Some(1_763_300_000_000),
        program_running: Some(false),
        monitor_activity: true,
        monitor_silence_s: 30,
    }
}

/// A valid layout document: two tabs (one split), one parked pane.
pub fn layout() -> LayoutDoc {
    LayoutDoc {
        rev: 3,
        daemon_now_ms: 1_763_300_000_123,
        session: SessionId(7),
        name: "work".into(),
        cols: 120,
        rows: 40,
        policy: SizePolicy::Fixed {
            cols: 120,
            rows: 40,
        },
        tabs: vec![
            TabDoc {
                id: TabId(10),
                name: Some("build".into()),
                root: Node::Split {
                    axis: Axis::Horizontal,
                    ratio_bits: 0.5f32.to_bits(),
                    first: Box::new(Node::Leaf(PaneId(1))),
                    second: Box::new(Node::Leaf(PaneId(2))),
                },
                focused: PaneId(2),
                zoomed: Some(PaneId(2)),
                history: vec![PaneId(1), PaneId(2)],
                bell: true,
                activity: false,
                progress: Progress::Normal(40),
            },
            TabDoc {
                id: TabId(11),
                name: None,
                root: Node::Leaf(PaneId(3)),
                focused: PaneId(3),
                zoomed: None,
                history: vec![],
                bell: false,
                activity: true,
                progress: Progress::Indeterminate,
            },
        ],
        active_tab: TabId(10),
        tray: vec![TrayDoc {
            pane: PaneId(4),
            from_tab: TabId(11),
            parked_ms: 1_763_299_000_000,
            started_ms: 1_763_298_000_000,
            state: TaskStateDoc::Ended {
                code: None,
                signal: Some(9),
            },
            bell: true,
            activity: true,
            unseen: true,
            title: "make -j8".into(),
        }],
        panes: (1..=4).map(facts).collect(),
    }
}

fn launch() -> Launch {
    Launch {
        profile: Some("dev".into()),
        cwd: Some("/srv/app".into()),
        argv: Some(vec!["htop".into(), "-d".into(), "10".into()]),
    }
}

fn params() -> AttachParams {
    AttachParams {
        role: Role::ReadOnly,
        view: ViewMode::Independent,
        area: Area {
            cols: 200,
            rows: 50,
        },
        cell_px: (9, 18),
        subscribe: Subscription::Visible,
        presence: presence(),
        resume_token: [0xA5; 16],
        resume: Some(Resume {
            daemon_epoch: 0x0123_4567_89AB_CDEF,
            client: ClientId(5),
            panes: vec![ResumePane {
                pane: PaneId(1),
                instance: Instance(2),
                applied_seq: 70_000,
                digest: 0xDEAD_BEEF,
            }],
            input_seq: 41,
        }),
    }
}

fn presence() -> Presence {
    Presence {
        focused: true,
        idle_ms: 1500,
        visible_panes: vec![PaneId(1), PaneId(2)],
        tray_expanded: true,
    }
}

fn granted() -> WatchGranted {
    WatchGranted {
        handle: [0x11; 16],
        k_notify: [0x22; 32],
        relay_url: "https://relay.example.org/r".into(),
        host_id: "3f9c0a1e5b7d2c48".into(),
        host_label: "prod1".into(),
        deadline_s: 180,
    }
}

/// Every message kind: `(file name, message)`. The name is
/// `<lane>-<kind as two hex digits>-<variant>`.
#[allow(clippy::too_many_lines)]
pub fn all() -> Vec<Message> {
    use ControlMsg as C;
    let c = Message::Control;
    let mut v = vec![
        c(C::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "0.5.0".into(),
            client_kind: ClientKind::Gui,
            features: features::ALL_V1,
            conformance_rev: 9,
            saved_state_versions: vec![6, 5, 4],
            max_frame: 1 << 20,
            resume: true,
        }),
        c(C::ServerHello {
            version: 1,
            app_version: "0.5.0".into(),
            daemon_epoch: 0x0123_4567_89AB_CDEF,
            host_label: "build-box".into(),
            daemon_key_id: Some([0x3C; 16]),
            conformance_rev: 9,
            saved_state_version: 6,
            features: features::ZSTD | features::IMAGES,
            max_frame: 256 << 10,
            admin: true,
            role_ceiling: Role::ReadWrite,
            limits: LimitSummary {
                sessions: 64,
                panes_per_session: 256,
                panes: 1024,
                tabs_per_session: 64,
                clients_per_session: 16,
                clients: 64,
                output_ring: 4 << 20,
                snapshot_history_rows: 1000,
            },
        }),
        c(C::Refused {
            reason: RefuseReason::SavedState,
            daemon_versions: [1, 1],
            message: "update the client".into(),
        }),
        c(C::Ping { nonce: 300 }),
        c(C::Pong { nonce: 300 }),
        c(C::Bye {
            reason: ByeReason::Upgrade,
        }),
        c(C::Error {
            code: ErrorCode::NotFound,
            message: "no session named x".into(),
            about: ErrorAbout::Pane(PaneId(9)),
        }),
        c(C::Done),
        c(C::ListSessions { dormant: true }),
        c(C::SessionList {
            sessions: vec![SessionInfo {
                id: SessionId(7),
                name: "work".into(),
                tabs: 2,
                panes: 4,
                cols: 120,
                rows: 40,
                policy: SizePolicy::Largest,
                clients: 1,
                created_ms: 1_763_000_000_000,
                last_attached_ms: Some(1_763_300_000_000),
                dormant: false,
                tmux: true,
                last_active_ms: Some(1_763_300_900_000),
                running: true,
            }],
        }),
        c(C::NewSession {
            name: Some("work".into()),
            launch: launch(),
            size: Some(Area { cols: 80, rows: 24 }),
            attach: Some(params()),
        }),
        c(C::Created {
            session: SessionId(8),
            name: "1".into(),
        }),
        c(C::Attach {
            target: SessionTarget::Name("work".into()),
            params: params(),
        }),
        c(C::Attached {
            session: SessionId(7),
            client_id: ClientId(5),
            layout: layout(),
            panes: vec![PaneHeader {
                pane: PaneId(1),
                instance: Instance(2),
                cols: 60,
                rows: 40,
            }],
            resumed: true,
        }),
        c(C::Detach),
        c(C::DetachClients {
            target: SessionTarget::Id(SessionId(7)),
            all_but_me: true,
        }),
        c(C::KillSession {
            target: SessionTarget::MostRecent,
        }),
        c(C::KillIdleSession {
            target: SessionTarget::Id(SessionId(7)),
        }),
        c(C::RenameSession {
            target: SessionTarget::Name("work".into()),
            name: "play".into(),
        }),
        c(C::KillServer { confirm: true }),
        c(C::Resurrect {
            target: SessionTarget::Name("old".into()),
        }),
        c(C::Intent {
            id: 12,
            rev: 3,
            intent: Intent::Split {
                pane: PaneId(2),
                axis: Axis::Vertical,
                launch: launch(),
            },
        }),
        c(C::IntentResult {
            id: 12,
            outcome: IntentOutcome::NeedsConfirm("vim is running".into()),
        }),
        c(C::LayoutUpdate { doc: layout() }),
        c(C::SessionSize {
            cols: 120,
            rows: 40,
            policy: SizePolicy::Active,
        }),
        c(C::ClientArea {
            cols: 200,
            rows: 50,
            cell_px: (9, 18),
        }),
        c(C::Presence(presence())),
        c(C::ViewMode(ViewMode::Independent)),
        c(C::IndependentFocus {
            tab: TabId(11),
            pane: PaneId(3),
        }),
        c(C::Subscribe {
            panes: vec![PaneId(1), PaneId(3)],
            mode: SubscribeMode::Screens,
        }),
        c(C::Unsubscribe {
            panes: vec![PaneId(3)],
        }),
        c(C::PaneMeta {
            pane: PaneId(1),
            meta: PaneMetaDoc {
                hold_text: Some("exited with status 1".into()),
                jobs: vec![JobDoc {
                    number: 1,
                    state: JobStateDoc::Stopped,
                    command: "vim notes".into(),
                }],
            },
        }),
        c(C::TrayPreview {
            pane: PaneId(4),
            lines: vec!["[100%] Built target app".into(), "$ ".into()],
        }),
        c(C::Ack {
            pane: PaneId(1),
            instance: Instance(2),
            seq: 1 << 20,
        }),
        c(C::HistoryRequest {
            pane: PaneId(1),
            epoch: 2,
            before_row: 5000,
            max_rows: 2000,
        }),
        c(C::ResyncRequest { pane: PaneId(1) }),
        c(C::BlobRequest { hash: [0xB1; 32] }),
        c(C::ClipboardWrite {
            pane: PaneId(1),
            kind: ClipboardKind::Primary,
            data: b"copied".to_vec(),
        }),
        c(C::ClipboardRead {
            id: 4,
            pane: PaneId(1),
            kind: ClipboardKind::Clipboard,
        }),
        c(C::ClipboardAnswer {
            id: 4,
            data: Some(b"pasted".to_vec()),
        }),
        c(C::Notify {
            delivery: Notification {
                event_id: "01JCZ3W8Q8V5X6Y7Z8A9B0C1D2".into(),
                title: "build finished".into(),
                body: "exit 0 after 3 min".into(),
                urgency: 1,
                session: Some(SessionId(7)),
                pane: Some(PaneId(1)),
                plugin: Some("agents".into()),
            },
        }),
        c(C::ConfirmRequest(ConfirmPrompt {
            id: 2,
            plugin: "ssh-manager".into(),
            title: "Allow network access?".into(),
            detail: "to example.org:22".into(),
            accept: "Allow".into(),
            destructive: false,
            always: true,
        })),
        c(C::ConfirmAnswer {
            id: 2,
            choice: ConfirmChoice::AcceptAlways,
        }),
        c(C::ListProfiles),
        c(C::Profiles {
            profiles: vec![ProfileInfo {
                name: "default".into(),
                default: true,
                persistent: true,
            }],
        }),
        c(C::EventsSubscribe {
            filter: vec!["pane.*".into(), "agent.waiting".into()],
        }),
        c(C::EventNotice {
            json: r#"{"v":1,"type":"pane.exited"}"#.into(),
        }),
        c(C::WatchRequest(WatchRequest {
            device_key: [4u8].into_iter().chain([0x77; 64]).collect(),
            watcher_label: "laptop".into(),
        })),
        c(C::WatchGranted(granted())),
        c(C::HookCall {
            plugin: "agents".into(),
            args: vec!["pre-tool".into(), "--json".into()],
            payload: br#"{"tool":"bash"}"#.to_vec(),
            pane: Some(PaneId(1)),
        }),
        c(C::HookReply {
            reply: Some(br#"{"decision":"ask"}"#.to_vec()),
        }),
        c(C::IdentityRequest),
        c(C::IdentityKey {
            key_id: [0x5E; 16],
            public: [4u8].into_iter().chain([0x66; 64]).collect(),
        }),
        c(C::WatchInstall { granted: granted() }),
        c(C::Unwatch { handle: [0x11; 16] }),
        c(C::UnwatchHost {
            host_id: "3f9c0a1e5b7d2c48".into(),
        }),
        c(C::RelayEnroll {
            url: "https://relay.example.org/r".into(),
            token: "enrol-token".into(),
        }),
        c(C::RelayStatus),
        c(C::RelayStatusReply(RelayStatusReply {
            enrollment: Some(RelayEnrollment {
                url: "https://relay.example.org/r".into(),
                key_id: "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e".into(),
                interval_s: 60,
                deadline_s: 180,
                last: HeartbeatResult::Ok {
                    at_ms: 1_763_300_000_000,
                },
                watchers: 2,
            }),
            watching: vec![WatchInfo {
                handle: [0x11; 16],
                host_id: "3f9c0a1e5b7d2c48".into(),
                host_label: "prod1".into(),
                relay_origin: "https://relay.example.org".into(),
                unreachable: false,
                last_poll_ms: Some(1_763_300_000_500),
                relay_down_since_ms: None,
            }],
        })),
        c(C::NotifyTest {
            channel: "ntfy".into(),
        }),
        c(C::SecretSet {
            name: "ntfy-token".into(),
            value: b"s3cret".to_vec(),
        }),
        c(C::SecretDelete {
            name: "ntfy-token".into(),
        }),
        c(C::TmuxAdopt {
            target: Some("main".into()),
        }),
        c(C::VerifyLog),
        c(C::LogVerdict(LogVerdict {
            ok: false,
            records: 120,
            checkpoints: 3,
            signed_checkpoints: 2,
            first_bad: Some(77),
            message: "record 77 breaks the chain".into(),
        })),
        c(C::SetSizePolicy {
            target: SessionTarget::Name("work".into()),
            policy: SizePolicy::Smallest,
        }),
        c(C::TmuxPane { pane: 17 }),
        c(C::TmuxPaneIs {
            session: Some(SessionId(4)),
            pane: Some(PaneId(9)),
        }),
    ];
    v.extend(phase6().into_iter().map(c));
    v.extend(overview().into_iter().map(c));
    v.extend(automation().into_iter().map(c));
    v.extend(window_session().into_iter().map(c));
    v.extend(paste().into_iter().map(c));
    v.extend(prelude().into_iter().map(c));
    v.extend(move_in().into_iter().map(c));
    v.extend(shown().into_iter().map(c));
    v.extend(host_stats().into_iter().map(c));
    v.extend(config_state().into_iter().map(c));
    v.extend(remote_marks().into_iter().map(c));
    v.extend([
        Message::Input(InputMsg::Input {
            pane: PaneId(1),
            input_seq: 42,
            bytes: b"ls -la\r".to_vec(),
        }),
        Message::Stream(StreamMsg::Snapshot {
            pane: PaneId(1),
            instance: Instance(2),
            seq: 70_000,
            mode: SnapshotMode::Screens,
            input_ack: 41,
            container: b"HMSS\x01".to_vec(),
        }),
        Message::Stream(StreamMsg::Output {
            pane: PaneId(1),
            instance: Instance(2),
            seq: 70_000,
            input_ack: 42,
            records: {
                let mut v = Vec::new();
                crabitty_session_proto::records::append(
                    &mut v,
                    &crabitty_session_proto::records::Record::Data(b"total 0\r\n"),
                );
                crabitty_session_proto::records::append(
                    &mut v,
                    &crabitty_session_proto::records::Record::Digest(7),
                );
                v
            },
        }),
        Message::Stream(StreamMsg::PaneGone {
            pane: PaneId(3),
            reason: GoneReason::Parked,
        }),
        Message::Bulk(BulkMsg::HistoryPage {
            pane: PaneId(1),
            epoch: 2,
            first_row: 3000,
            stale: true,
            container: b"HMSS\x01".to_vec(),
        }),
        Message::Bulk(BulkMsg::BlobChunk {
            hash: [0xB1; 32],
            offset: 16384,
            total: 20000,
            bytes: vec![0xFF; 16],
        }),
        Message::Plugin(PluginMsg::ChannelOpen {
            chan: 3,
            plugin: "agents".into(),
            name: "agents".into(),
        }),
        Message::Plugin(PluginMsg::ChannelOpened { chan: 3 }),
        Message::Plugin(PluginMsg::ChannelRefused {
            chan: 4,
            message: "no such channel".into(),
        }),
        Message::Plugin(PluginMsg::ChannelData {
            chan: 3,
            bytes: br#"{"sessions":[]}"#.to_vec(),
        }),
        Message::Plugin(PluginMsg::ChannelClose {
            chan: 3,
            reason: ChannelCloseReason::Detached,
        }),
    ]);
    v
}

/// A screen part with every field set.
fn part() -> ScreenPart {
    ScreenPart {
        rows: vec![
            StyledRow {
                text: "$ ls".into(),
                wrapped: false,
                ansi: Some("\x1b[0;32m$\x1b[0m ls\x1b[m".into()),
            },
            StyledRow {
                text: "a very long line that wr".into(),
                wrapped: true,
                ansi: None,
            },
        ],
        history: vec![StyledRow {
            text: "older".into(),
            wrapped: false,
            ansi: Some("older\x1b[m".into()),
        }],
        cursor: (1, 4),
        size: (80, 24),
        alt_screen: true,
        modes: PaneModes {
            app_cursor: true,
            app_keypad: true,
            bracketed_paste: true,
            cursor_visible: false,
            kitty_flags: 1,
            modify_other_keys: 2,
            mouse: MouseMode::Button,
            focus_reporting: true,
        },
    }
}

/// The kinds of programs that drive sessions (feature `AUTOMATION`).
#[allow(clippy::too_many_lines)]
/// A window as a session (feature `CLIENT_ENV`): one sample of each kind.
pub fn window_session() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::ClientEnv {
            vars: vec![
                ("PATH".into(), "/home/alex/.cargo/bin:/usr/bin".into()),
                ("EDITOR".into(), "hx".into()),
                ("EMPTY".into(), String::new()),
            ],
        },
        C::NewSessionLayout {
            layout: layout(),
            name: Some("work".into()),
            free_name: true,
            launches: vec![launch(), Launch::default(), launch(), Launch::default()],
        },
        C::SessionBuilt {
            session: SessionId(70),
            name: "work-2".into(),
            tabs: vec![TabId(80), TabId(81)],
            panes: vec![PaneId(90), PaneId(91), PaneId(92), PaneId(93)],
        },
        C::BreakTab {
            tab: TabId(11),
            name: Some("logs".into()),
            free_name: true,
        },
    ]
}

/// A restored window's first lines (feature `PRELUDE`): one sample.
pub fn prelude() -> Vec<ControlMsg> {
    vec![ControlMsg::NewSessionLayout2 {
        layout: layout(),
        name: Some("work".into()),
        free_name: true,
        launches: vec![launch(), Launch::default(), launch(), Launch::default()],
        preludes: vec![
            b"\x1b[2mkept row\x1b[m\r\n".to_vec(),
            Vec::new(),
            b"\x1b[2mThe folder is gone.\x1b[0m\r\n".to_vec(),
            Vec::new(),
        ],
    }]
}

/// Bring here (feature `MOVE_IN`): one sample of each kind.
pub fn move_in() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::MoveIn {
            call: 5,
            into: MoveInto::Session(SessionId(7)),
            what: MoveWhat::Pane {
                session: SessionId(8),
                pane: PaneId(9),
                beside: Some(PaneId(3)),
                axis: Some(Axis::Vertical),
            },
            select: true,
            confirmed: true,
        },
        C::MovedIn {
            call: 5,
            outcome: MoveOutcome::Done {
                session: SessionId(7),
                name: "work".into(),
                tabs: vec![TabId(2), TabId(4)],
                panes: vec![PaneId(9), PaneId(10)],
                source_ended: true,
            },
        },
        C::SessionMerged {
            session: SessionId(8),
            into: SessionId(7),
            into_name: "work".into(),
        },
        C::BreakPane {
            call: 6,
            pane: PaneId(9),
            name: Some("logs".into()),
            free_name: true,
        },
    ]
}

/// Who shows a session (feature `SHOWN`): one sample of each kind.
pub fn shown() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::ClientPlace {
            process: [0x5A; 16],
            window: 300,
            raise: true,
        },
        C::SessionShown {
            sessions: vec![ShownSession {
                session: SessionId(7),
                views: vec![
                    ShownView {
                        client: ClientId(1),
                        kind: ClientKind::Gui,
                        who: RosterWho::Owner,
                        role: Role::ReadWrite,
                        connected: true,
                        process: Some([0x5A; 16]),
                        window: Some(300),
                        raise: true,
                    },
                    ShownView {
                        client: ClientId(2),
                        kind: ClientKind::Tui,
                        who: RosterWho::Account,
                        role: Role::ReadOnly,
                        connected: false,
                        process: None,
                        window: None,
                        raise: false,
                    },
                ],
            }],
        },
        C::RaiseView {
            call: 3,
            session: SessionId(7),
            client: ClientId(1),
            token: Some("_TIME42".into()),
            focus: Some((TabId(2), PaneId(9))),
        },
        C::RaiseDone {
            call: 3,
            sent: true,
        },
        C::RaiseAsked {
            session: SessionId(7),
            token: Some("_TIME42".into()),
            focus: Some((TabId(2), PaneId(9))),
        },
    ]
}

/// Figures of the session's machine (feature `HOST_STATS`): one sample of
/// each kind.
pub fn host_stats() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::StatsSubscribe {
            every_ms: 2000,
            what: crabitty_session_proto::host_stats::STATS_ALL,
            disks: vec!["/".into(), "/home".into()],
            commands: vec!["weather".into()],
        },
        C::StatsUnsubscribe,
        C::HostStats(HostSample {
            at_ms: 1_763_300_000_000,
            cpu_permille: Some(250),
            load_x100: Some([12, 34, 56]),
            mem_total: Some(16 << 30),
            mem_avail: Some(8 << 30),
            swap_total: Some(0),
            swap_free: None,
            disks: vec![DiskStat {
                index: 1,
                free: Some(1000),
                total: Some(5000),
            }],
            battery: Some(Battery {
                percent: 80,
                state: BatteryState::Discharging,
            }),
            uptime_s: Some(3600),
            commands: vec![("weather".into(), "sunny".into())],
        }),
    ]
}

/// Panes connected with ssh (feature `REMOTE_MARKS`): one sample of the
/// kind, every fact set.
pub fn remote_marks() -> Vec<ControlMsg> {
    use crabitty_session_proto::remote::{RemoteSpawn, SshMarks};
    vec![
        ControlMsg::IntentSsh {
            id: 7,
            rev: 3,
            intent: Intent::NewTab(Launch {
                profile: Some("p".into()),
                cwd: None,
                argv: None,
            }),
            remote: RemoteSpawn {
                alias: "web".into(),
                wsl_distro: Some("Ubuntu".into()),
                marks: SshMarks::Posix,
                target: Some("me@web:22".into()),
                jump: Some("hop".into()),
                group: Some("Clients".into()),
                source: "dev.example.ssh".into(),
            },
        },
        ControlMsg::LayoutRemotes {
            remotes: vec![(
                1,
                RemoteSpawn {
                    alias: "web".into(),
                    wsl_distro: Some("Ubuntu".into()),
                    marks: SshMarks::Plain,
                    target: Some("me@web:22".into()),
                    jump: Some("hop".into()),
                    group: Some("Clients".into()),
                    source: "dev.example.ssh".into(),
                },
            )],
        },
    ]
}

/// Whether the daemon could read its config file (feature
/// `CONFIG_STATE`): one sample of each kind.
pub fn config_state() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::ConfigWatch,
        C::ConfigState {
            problem: Some("The file does not parse.".into()),
        },
    ]
}

/// The variants of the nested enums of bring here, who shows a session
/// and the machine's figures not covered by `all`, and every `None`
/// (pinned by `tests/fixtures/nested-move-shown-stats.bin`).
#[allow(dead_code)] // the golden test does not use it
pub fn move_shown_stats_nested() -> Vec<ControlMsg> {
    use ControlMsg as C;
    let sample = |battery| {
        C::HostStats(HostSample {
            at_ms: 0,
            cpu_permille: None,
            load_x100: None,
            mem_total: None,
            mem_avail: None,
            swap_total: None,
            swap_free: None,
            disks: vec![DiskStat {
                index: 3,
                free: None,
                total: None,
            }],
            battery,
            uptime_s: None,
            commands: Vec::new(),
        })
    };
    vec![
        C::MoveIn {
            call: 1,
            into: MoveInto::Attached,
            what: MoveWhat::Session(SessionId(8)),
            select: false,
            confirmed: false,
        },
        C::MoveIn {
            call: 2,
            into: MoveInto::Attached,
            what: MoveWhat::Tab {
                session: SessionId(8),
                tab: TabId(2),
            },
            select: true,
            confirmed: false,
        },
        C::MoveIn {
            call: 3,
            into: MoveInto::Attached,
            what: MoveWhat::Pane {
                session: SessionId(8),
                pane: PaneId(9),
                beside: None,
                axis: Some(Axis::Horizontal),
            },
            select: false,
            confirmed: true,
        },
        C::MovedIn {
            call: 1,
            outcome: MoveOutcome::NeedsConfirm("confirm".into()),
        },
        C::MovedIn {
            call: 2,
            outcome: MoveOutcome::Refused {
                code: ErrorCode::Unsupported,
                text: "refused".into(),
            },
        },
        C::BreakPane {
            call: 4,
            pane: PaneId(9),
            name: None,
            free_name: false,
        },
        C::RaiseView {
            call: 4,
            session: SessionId(7),
            client: ClientId(2),
            token: None,
            focus: None,
        },
        C::RaiseAsked {
            session: SessionId(7),
            token: None,
            focus: None,
        },
        sample(Some(Battery {
            percent: 100,
            state: BatteryState::Charging,
        })),
        sample(Some(Battery {
            percent: 0,
            state: BatteryState::Full,
        })),
        sample(Some(Battery {
            percent: 50,
            state: BatteryState::Unknown,
        })),
        sample(None),
        C::MoveIn {
            call: 5,
            into: MoveInto::Attached,
            what: MoveWhat::TabAt {
                session: SessionId(8),
                tab: TabId(2),
                index: 3,
            },
            select: true,
            confirmed: false,
        },
    ]
}

/// One large paste (feature `PASTE`): one sample.
pub fn paste() -> Vec<ControlMsg> {
    vec![ControlMsg::PanePaste {
        call: 9,
        pane: PaneId(3),
        text: "line one\nline two\n".into(),
    }]
}

pub fn automation() -> Vec<ControlMsg> {
    use ControlMsg as C;
    let tree_pane = |p: u64, pid: Option<u32>| TreePane2 {
        pane: TreePane {
            pane: PaneId(p),
            title: "claude".into(),
            cwd: Some("/srv/app".into()),
            program: "node".into(),
            cols: 120,
            rows: 40,
            focused: true,
            running: Some(true),
            exited: pid.is_none(),
            command_since_ms: Some(1_764_000_000_000),
        },
        pid,
        exit: pid.is_none().then_some(ExitDoc {
            code: Some(1),
            signal: Some(15),
        }),
        held: pid.is_none(),
    };
    vec![
        C::ManageLayout {
            session: SessionId(7),
            op: ManageOp::Split {
                pane: PaneId(3),
                axis: SplitAxis::Beside,
                launch: launch(),
                select: true,
            },
        },
        C::ManageDone {
            session: SessionId(7),
            tab: Some(TabId(2)),
            pane: Some(PaneId(9)),
            session_ended: true,
        },
        C::TreeRequest2 { dormant: true },
        C::SessionTree2 {
            sessions: vec![TreeSession2 {
                info: SessionInfo {
                    id: SessionId(7),
                    name: "agents".into(),
                    tabs: 1,
                    panes: 2,
                    cols: 120,
                    rows: 40,
                    policy: SizePolicy::Largest,
                    clients: 1,
                    created_ms: 1_764_000_000_000,
                    last_attached_ms: Some(1_764_000_100_000),
                    dormant: false,
                    tmux: false,
                    last_active_ms: Some(1_764_000_200_000),
                    running: true,
                },
                tabs: vec![TreeTab2 {
                    tab: TabId(2),
                    name: Some("work".into()),
                    active: true,
                    panes: vec![tree_pane(3, Some(4242))],
                }],
                parked: vec![tree_pane(4, None)],
            }],
            truncated: true,
        },
        C::PaneCapture2 {
            call: 11,
            pane: PaneId(3),
            what: CaptureWhat2::ScreenWithHistory { rows: 100 },
            max_rows: 500,
            max_bytes: 65_536,
            styled: true,
        },
        C::PaneCaptured2 {
            call: 11,
            pane: PaneId(3),
            instance: Instance(2),
            epoch: 5,
            first: 1_000,
            cursor_row: 1_001,
            part: part(),
            truncated: true,
            next: ReadCursor {
                instance: Instance(2),
                epoch: 5,
                row: 1_002,
            },
        },
        C::NewSession2 {
            name: Some("agents".into()),
            launch: launch(),
            size: Some(Area {
                cols: 120,
                rows: 40,
            }),
            on_exit: Some(PaneOnExit::HoldOnError),
        },
        C::Created2 {
            session: SessionId(7),
            name: "agents".into(),
            tab: TabId(2),
            pane: PaneId(3),
        },
        C::ForgetDormant {
            target: SessionTarget::Id(SessionId(8)),
        },
        C::ForgetDone {
            session: SessionId(8),
            name: "old".into(),
        },
        C::PaneInput {
            call: 12,
            pane: PaneId(3),
            items: vec![
                InputItem::Text("ls".into()),
                InputItem::Paste("echo hi".into()),
                InputItem::Key(KeyPress {
                    key: Key::Enter,
                    mods: KeyMods(KeyMods::SHIFT),
                }),
                InputItem::Key(KeyPress {
                    key: Key::Char('c'),
                    mods: KeyMods(KeyMods::CTRL | KeyMods::ALT),
                }),
                InputItem::Key(KeyPress {
                    key: Key::F(12),
                    mods: KeyMods(0),
                }),
            ],
        },
        C::PaneInputDone {
            call: 12,
            written: 17,
            lossy: vec![false, false, true, false, false],
        },
        C::ScreenWatch {
            watch: 1,
            panes: vec![
                WatchTarget {
                    session: SessionId(7),
                    pane: PaneId(3),
                },
                WatchTarget {
                    session: SessionId(9),
                    pane: PaneId(10),
                },
            ],
            styled: true,
            history: 50,
            interval_ms: 250,
        },
        C::ScreenAck {
            watch: 1,
            pane: PaneId(3),
            seq: 4,
        },
        C::ScreenFrame {
            watch: 1,
            session: SessionId(7),
            pane: PaneId(3),
            instance: Instance(2),
            seq: 5,
            changed: Some(vec![0, 1]),
            part: part(),
        },
        C::ScreenGone {
            watch: 1,
            session: SessionId(7),
            pane: PaneId(3),
            reason: ScreenEnd::Exited {
                exit: Some(ExitDoc {
                    code: Some(0),
                    signal: None,
                }),
            },
        },
        C::ScreenUnwatch {
            watch: 1,
            panes: vec![PaneId(10)],
        },
    ]
}

/// One message per variant of every nested enum of programs that drive
/// sessions, so their variant indices are pinned by a golden file.
#[allow(clippy::too_many_lines, dead_code)] // pinned by `tests/automation.rs`
pub fn automation_nested() -> Vec<ControlMsg> {
    use ControlMsg as C;
    let mut v = Vec::new();
    for op in [
        ManageOp::ClosePane {
            pane: PaneId(3),
            grace_ms: 5_000,
        },
        ManageOp::CloseTab {
            tab: TabId(2),
            grace_ms: 0,
        },
        ManageOp::CloseSession { grace_ms: 300_000 },
        ManageOp::NewTab {
            launch: Launch::default(),
            title: Some("logs".into()),
            select: false,
        },
        ManageOp::Split {
            pane: PaneId(3),
            axis: SplitAxis::Below,
            launch: Launch::default(),
            select: false,
        },
    ] {
        v.push(C::ManageLayout {
            session: SessionId(7),
            op,
        });
    }
    for on_exit in [
        None,
        Some(PaneOnExit::Close),
        Some(PaneOnExit::Hold),
        Some(PaneOnExit::HoldOnError),
    ] {
        v.push(C::NewSession2 {
            name: None,
            launch: Launch::default(),
            size: None,
            on_exit,
        });
    }
    for what in [
        CaptureWhat2::Screen,
        CaptureWhat2::ScreenWithHistory { rows: 1 },
        CaptureWhat2::Tail { rows: 2 },
        CaptureWhat2::Rows {
            epoch: 1,
            first: 2,
            count: 3,
        },
        CaptureWhat2::Command { record: 4 },
    ] {
        v.push(C::PaneCapture2 {
            call: 1,
            pane: PaneId(3),
            what,
            max_rows: 0,
            max_bytes: 0,
            styled: false,
        });
    }
    for mouse in [
        MouseMode::Off,
        MouseMode::X10,
        MouseMode::Normal,
        MouseMode::Button,
        MouseMode::Any,
    ] {
        let mut p = ScreenPart::default();
        p.modes.mouse = mouse;
        v.push(C::ScreenFrame {
            watch: 1,
            session: SessionId(7),
            pane: PaneId(3),
            instance: Instance(1),
            seq: 1,
            changed: None,
            part: p,
        });
    }
    let keys = [
        Key::Char('x'),
        Key::Enter,
        Key::Escape,
        Key::Tab,
        Key::Backspace,
        Key::Space,
        Key::Up,
        Key::Down,
        Key::Left,
        Key::Right,
        Key::Home,
        Key::End,
        Key::PageUp,
        Key::PageDown,
        Key::Insert,
        Key::Delete,
        Key::F(1),
    ];
    let mut items: Vec<InputItem> = keys
        .into_iter()
        .map(|key| {
            InputItem::Key(KeyPress {
                key,
                mods: KeyMods(0),
            })
        })
        .collect();
    items.push(InputItem::Text("t".into()));
    items.push(InputItem::Paste("p".into()));
    v.push(C::PaneInput {
        call: 2,
        pane: PaneId(3),
        items,
    });
    for reason in [
        ScreenEnd::Exited { exit: None },
        ScreenEnd::Closed,
        ScreenEnd::Forbidden,
        ScreenEnd::SessionEnded,
    ] {
        v.push(C::ScreenGone {
            watch: 1,
            session: SessionId(7),
            pane: PaneId(3),
            reason,
        });
    }
    // Pane moves (feature `PANE_MOVES`), after everything else so the
    // bytes before them stay as they were.
    for op in [
        ManageOp::PaneToTab { pane: PaneId(3) },
        ManageOp::JoinPane {
            pane: PaneId(3),
            tab: TabId(2),
            beside: Some(PaneId(4)),
            axis: Some(SplitAxis::Beside),
        },
        ManageOp::SwapPane {
            pane: PaneId(3),
            dir: Dir::Down,
        },
    ] {
        v.push(C::ManageLayout {
            session: SessionId(7),
            op,
        });
    }
    v
}

/// The overview's kinds (feature `OVERVIEW`).
fn overview() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::TreeRequest { dormant: true },
        C::SessionTree {
            sessions: vec![TreeSession {
                info: SessionInfo {
                    id: SessionId(7),
                    name: "work".into(),
                    tabs: 1,
                    panes: 3,
                    cols: 120,
                    rows: 40,
                    policy: SizePolicy::Active,
                    clients: 2,
                    created_ms: 1_763_000_000_000,
                    last_attached_ms: Some(1_763_300_000_000),
                    dormant: false,
                    tmux: false,
                    last_active_ms: Some(1_763_300_900_000),
                    running: true,
                },
                tabs: vec![TreeTab {
                    tab: TabId(10),
                    name: Some("build".into()),
                    active: true,
                    panes: vec![
                        TreePane {
                            pane: PaneId(1),
                            title: "make -j8".into(),
                            cwd: Some("/srv/app".into()),
                            program: "make".into(),
                            cols: 60,
                            rows: 40,
                            focused: false,
                            running: Some(true),
                            exited: false,
                            command_since_ms: Some(1_763_300_100_000),
                        },
                        TreePane {
                            pane: PaneId(2),
                            title: "vim notes".into(),
                            cwd: None,
                            program: "vim".into(),
                            cols: 59,
                            rows: 40,
                            focused: true,
                            running: None,
                            exited: false,
                            command_since_ms: None,
                        },
                    ],
                }],
                parked: vec![TreePane {
                    pane: PaneId(4),
                    title: "tail -f log".into(),
                    cwd: Some("/var/log".into()),
                    program: "tail".into(),
                    cols: 120,
                    rows: 39,
                    focused: false,
                    running: Some(false),
                    exited: true,
                    command_since_ms: None,
                }],
            }],
            truncated: true,
        },
        C::PanePeek {
            call: 5,
            session: SessionId(7),
            pane: PaneId(2),
        },
        C::PanePeeked {
            call: 5,
            pane: PaneId(2),
            instance: Instance(3),
            cols: 59,
            rows: 40,
            container: b"HMSS\x01".to_vec(),
        },
    ]
}

fn key(b: u8) -> Vec<u8> {
    let mut k = vec![b; 65];
    k[0] = 4;
    k
}

fn ticket() -> Vec<u8> {
    let mut t = vec![0x5a; 106];
    t[0] = 1;
    t
}

/// One sample of every Phase 6 kind (supporter-services spec 6.4).
#[allow(clippy::too_many_lines)]
fn phase6() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::PairRequest {
            inv_id: [1; 16],
            name: "laptop".into(),
            platform: Platform::Linux,
            install_id: [2; 16],
            proof: [3; 32],
        },
        C::Paired {
            role: DeviceRole::ReadWrite,
            daemon_name: "build-box".into(),
            notify_epoch: 1,
            ticket: Some(ticket()),
        },
        C::InviteCreate {
            role: DeviceRole::ReadOnly,
            ttl_s: 120,
            via: InviteVia {
                tls: true,
                broker: true,
            },
            join: true,
        },
        C::Invitation {
            inv_id: [4; 16],
            secret: [5; 32],
            expires_ms: 1_763_300_120_000,
            endpoints: vec!["100.64.0.7:7420".into(), "[fd00::7]:7420".into()],
            broker: Some(BrokerRoute {
                url: "https://broker.example/b".into(),
                routing_id: [6; 16],
                ticket: ticket(),
            }),
            uri: "pair:v1?d=AAAAAAAAAAAAAAAAAAAAAA&n=build-box&e=100.64.0.7%3A7420".into(),
        },
        C::InviteCancel { inv_id: [4; 16] },
        C::JoinDeposit {
            inv_id: [4; 16],
            wrap: vec![1; 93],
        },
        C::DeviceAdd {
            public: key(7),
            name: "phone".into(),
            platform: Platform::Android,
            role: DeviceRole::Admin,
        },
        C::DeviceProof {
            purpose: ProofPurpose::EnrollSsh {
                nonce: [8; 32],
                daemon_key_id: [9; 16],
            },
        },
        C::Proof {
            device_key: key(10),
            sig: vec![11; 64],
        },
        C::DevicesList,
        C::Devices {
            devices: vec![DeviceInfo {
                key_id: [12; 16],
                name: "tablet".into(),
                platform: Platform::Ios,
                role: DeviceRole::ReadOnly,
                added_by: "ssh".into(),
                added_ms: 1_763_300_000_000,
                expires_ms: Some(1_763_400_000_000),
                last_seen_ms: None,
                push: true,
                this_device: true,
            }],
        },
        C::DeviceSet {
            key_id: [12; 16],
            name: Some("old tablet".into()),
            role: Some(DeviceRole::ReadWrite),
            expires_ms: Some(None),
        },
        C::DeviceRevoke { key_id: [12; 16] },
        C::EnrollNonce,
        C::Nonce { nonce: [13; 32] },
        C::EnrollOverSsh {
            public: key(14),
            name: "desk".into(),
            platform: Platform::Windows,
            install_id: [15; 16],
            sig: vec![16; 64],
        },
        C::RotateDeviceKey {
            new_public: key(17),
            sig_new: vec![18; 64],
        },
        C::DaemonRotation {
            next_public: key(19),
            sig_old: vec![20; 64],
            sig_next: vec![21; 64],
        },
        C::RotationAck {
            next_key_id: [22; 16],
        },
        C::WatchPaired { push: true },
        C::WatchPairedGranted {
            handle: [23; 16],
            relay_url: "https://relay.example".into(),
            host_id: "3f9c0a1e5b7d2c48".into(),
            deadline_s: 180,
            epoch: 2,
        },
        C::PushTarget {
            push_id: [24; 16],
            relay_url: "https://relay.example".into(),
            enabled: true,
        },
        C::NotifyEpoch { epoch: 3 },
        C::TicketRenew,
        C::TicketIssued {
            ticket: ticket(),
            broker_url: "https://broker.example/b".into(),
        },
        C::IdentityRequest2 {
            which: IdentityWhich::Device,
        },
        C::Dial {
            target: DialTarget::Broker {
                url: "https://broker.example/b".into(),
                routing_id: [25; 16],
                daemon_key: key(26),
                ticket: ticket(),
            },
        },
        C::Dialed {
            daemon_key_id: [27; 16],
        },
        C::DaemonInfo,
        C::DaemonInfoReply {
            app_version: "0.6.0".into(),
            daemon_key_id: Some([28; 16]),
            install_id: [29; 16],
            listen: Some("100.64.0.7:7420".into()),
            broker: Some(BrokerState::Refused {
                reason: "limit".into(),
                limit: Some("tunnel.clients".into()),
            }),
            counters: Some(DaemonCounters {
                auth_failures: 1,
                rate_limited: 2,
                unpaired_closed: 3,
            }),
        },
        C::ServiceSet {
            service: ServiceKind::Tunnel,
            url: "https://TESTKEY-sample@broker.example/b".into(),
        },
        C::ServiceClear {
            service: ServiceKind::Sync,
        },
        C::ServiceStatus {
            service: ServiceKind::Relay,
        },
        C::ServiceStatusReply {
            url_redacted: "https://\u{2022}\u{2022}\u{2022}\u{2022}@relay.example".into(),
            grant_exp_ms: Some(1_763_900_000_000),
            state: ServiceState::Renewing,
            reason: Some("try again later".into()),
        },
        C::GrantDeposit {
            service: ServiceKind::Relay,
            grant: "eyJ2IjoxfQ.c2ln".into(),
        },
        C::GrantNeeds,
        C::GrantNeedsReply {
            install_id: [30; 16],
            daemon_key: key(31),
            platform: Platform::Macos,
            wanted: vec![ServiceKind::Relay, ServiceKind::Tunnel],
        },
        C::SyncStatus,
        C::SyncStatusReply(SyncStatusInfo {
            enabled: true,
            epoch: Some(1),
            blobs: 5,
            last_sync_ms: Some(1_763_300_000_000),
            conflicts: 1,
            error: Some("server unreachable".into()),
        }),
        C::JoinFetch { inv_id: [4; 16] },
        C::JoinWrap { wrap: vec![32; 93] },
        C::ManagedApply {
            doc: "[[notify.rule]]\nname = \"build\"\n".into(),
        },
        C::ManagedApplied {
            missing_secrets: vec!["webhook-token".into()],
        },
        // J2 additions.
        C::PairVia {
            target: PairTarget::ShortCode {
                endpoint: "100.64.0.7:7420".into(),
                short_code: "0123A-BCDEF-GHJKM-NPQRS-TVWXY-Z0123-45X".into(),
            },
            name: "desk".into(),
            platform: Platform::Linux,
            expect_key_id: Some([33; 16]),
        },
        C::PairedVia {
            daemon_key_id: [33; 16],
            daemon_name: "build-box".into(),
            role: DeviceRole::ReadWrite,
        },
        C::PairViaCheck {
            daemon_key_id: [34; 16],
        },
        C::RotateDaemonKey {
            step: RotationStep::Switch { force: true },
        },
        C::DaemonKeyRotation {
            current_key_id: [35; 16],
            next_key_id: Some([36; 16]),
            announced_ms: Some(1_763_300_000_000),
            acked: 2,
            devices: 3,
            due: false,
        },
        C::SyncNow,
        C::SyncRotate,
        C::SyncRecovery,
        C::RecoveryCode {
            recovery_code: "TESTRECOVERY-0123456789".into(),
        },
        // J3 additions.
        C::SyncInvite,
        C::SyncInviteUri {
            uri: "pair:v1?k=join&m=https%3A%2F%2Fsync.example&i=AAAAAAAAAAAAAAAAAAAAAA".into(),
        },
        C::SyncJoin {
            uri: "pair:v1?k=join&m=https%3A%2F%2Fsync.example&i=AAAAAAAAAAAAAAAAAAAAAA".into(),
        },
        C::RotateRoute,
        // After Phase 6.
        C::KnownDaemons,
        C::KnownDaemonsReply {
            daemons: vec![KnownDaemonInfo {
                key_id: [41; 16],
                name: "build box".into(),
                endpoints: vec!["100.64.0.7:7420".into()],
                broker_url: Some("https://broker.example".into()),
                role: DeviceRole::ReadWrite,
                notify_epoch: 3,
                rotating: true,
                key_changed: false,
                ticket_exp_ms: Some(1_763_300_000_000),
            }],
        },
        C::RotateOwnKey { finish: false },
        C::OwnKeyRotation {
            current_key_id: [45; 16],
            next_key_id: Some([46; 16]),
            results: vec![OwnKeyResult {
                daemon_key_id: [47; 16],
                name: "build box".into(),
                outcome: OwnKeyOutcome::Rotated,
            }],
            finished: false,
        },
        C::BrokerLinkStatus,
        C::BrokerLinkStatusReply {
            state: BrokerState::Registered {
                routing_id: [48; 16],
            },
            limits: vec![NamedLimit {
                name: "max_devices".into(),
                value: 64,
            }],
            last_refusal: Some(("too many connections".into(), Some("max_conns".into()))),
            error: None,
        },
        C::JoinMint { inv_id: [49; 16] },
        C::JoinMinted {
            secret: vec![50; 32],
            wrap: vec![51; 61],
        },
        // Phase 7 (mobile spec 18.2).
        C::DeviceLeave,
        C::NotifyEpochAck { epoch: 3 },
        // Window hand-over: which pane the asker runs in.
        C::WhereAmI,
        C::Here {
            session: SessionId(4),
            pane: PaneId(9),
        },
        C::Nowhere,
        // Command records.
        C::CommandsRequest {
            call: 7,
            pane: PaneId(9),
            after: 40,
            max: 128,
        },
        C::CommandsReply {
            call: 7,
            pane: PaneId(9),
            instance: Instance(2),
            marks: MarkLevel::Full,
            at_prompt: false,
            running: Some(42),
            oldest: 41,
            newest: 42,
            records: vec![
                CommandRec {
                    id: 41,
                    instance: Instance(2),
                    state: CommandState::Finished,
                    command: Some("make test".into()),
                    cwd: Some("/home/user/project".into()),
                    exit_code: Some(-2),
                    started_ms: 1_700_000_000_000,
                    ended_ms: Some(1_700_000_004_500),
                    duration_ms: Some(4_500),
                    alt_screen: true,
                    rows: CommandRows::Known {
                        epoch: 3,
                        first: 120,
                        end: 180,
                        clipped: true,
                    },
                },
                CommandRec {
                    id: 42,
                    instance: Instance(2),
                    state: CommandState::Running,
                    command: None,
                    cwd: None,
                    exit_code: None,
                    started_ms: 1_700_000_005_000,
                    ended_ms: None,
                    duration_ms: None,
                    alt_screen: false,
                    rows: CommandRows::Lost(RowsLost::Evicted),
                },
            ],
        },
        C::CallError {
            call: 7,
            name: Refusal::Limited,
            message: "too many requests; try again in a moment".into(),
        },
        C::CallCancel { call: 7 },
        // The control calls.
        C::ControlOpen {
            session: SessionTarget::Name("work".into()),
            token: Some(TokenValue::from_bytes([0x5A; 32])),
            want: Rights(Rights::READS | Rights::WRITE),
            label: "build watcher".into(),
        },
        C::ControlOpened {
            control: 310,
            session: SessionId(3),
            name: "work".into(),
            rights: Rights(Rights::READS),
            layout: layout(),
        },
        C::PaneSend {
            call: 8,
            pane: PaneId(9),
            mode: SendMode::Paste,
            bytes: b"make test\r".to_vec(),
        },
        C::PaneSent {
            call: 8,
            written: 22,
        },
        C::PaneCapture {
            call: 9,
            pane: PaneId(9),
            what: CaptureWhat::Rows {
                epoch: 3,
                first: 120,
                count: 60,
            },
            max_rows: 500,
            max_bytes: 65_536,
        },
        C::PaneCaptured {
            call: 9,
            pane: PaneId(9),
            instance: Instance(2),
            epoch: 3,
            first: 120,
            rows: vec![
                RowText {
                    text: "running 2 tests, the first of which has a long na".into(),
                    wrapped: true,
                },
                RowText {
                    text: "me".into(),
                    wrapped: false,
                },
                RowText {
                    text: String::new(),
                    wrapped: false,
                },
            ],
            cursor: (123, 4),
            size: (80, 24),
            alt_screen: true,
            truncated: true,
            next: ReadCursor {
                instance: Instance(2),
                epoch: 3,
                row: 123,
            },
        },
        C::PaneRead {
            call: 10,
            pane: PaneId(9),
            cursor: Some(ReadCursor {
                instance: Instance(2),
                epoch: 3,
                row: 123,
            }),
            start: ReadStart::Screen,
            max_rows: 0,
            max_bytes: 4096,
            wait_ms: 30_000,
        },
        C::PaneRows {
            call: 10,
            pane: PaneId(9),
            gap: Some(Gap::Evicted { skipped: 17 }),
            rows: vec![
                RowText {
                    text: "compiling the second crate, which has a long na".into(),
                    wrapped: true,
                },
                RowText {
                    text: "me".into(),
                    wrapped: false,
                },
            ],
            tail: Some("[3/7] linking".into()),
            cursor: ReadCursor {
                instance: Instance(2),
                epoch: 3,
                row: 142,
            },
            alt_screen: false,
            exited: false,
            timed_out: true,
        },
        C::PaneWait {
            call: 11,
            pane: PaneId(9),
            until: vec![
                WaitFor::Prompt,
                WaitFor::CommandEnded { after: Some(40) },
                WaitFor::Text {
                    text: "error:".into(),
                    scope: TextScope::New,
                },
                WaitFor::Silence { ms: 2000 },
            ],
            timeout_ms: 600_000,
        },
        C::PaneWaited {
            call: 11,
            met: Some(1),
            result: WaitResult::CommandEnded(CommandRec {
                id: 41,
                instance: Instance(2),
                state: CommandState::Finished,
                command: Some("make test".into()),
                cwd: Some("/home/user/src".into()),
                exit_code: Some(2),
                started_ms: 1_700_000_000_000,
                ended_ms: Some(1_700_000_004_000),
                duration_ms: Some(4000),
                alt_screen: false,
                rows: CommandRows::Known {
                    epoch: 3,
                    first: 100,
                    end: 141,
                    clipped: false,
                },
            }),
            cursor: ReadCursor {
                instance: Instance(2),
                epoch: 3,
                row: 142,
            },
        },
        C::PaneRun {
            call: 12,
            pane: PaneId(9),
            command: "cargo test --\tquiet".into(),
            timeout_ms: 60_000,
            max_output: u32::MAX,
        },
        C::PaneRan {
            call: 12,
            record: 42,
            finished: true,
            still_running: false,
            end: Some(CommandState::Finished),
            exit_code: Some(101),
            duration_ms: Some(12_345),
            confirmed: true,
            matched: false,
            output: "test result: FAILED. 3 passed; 1 failed".into(),
            output_truncated: true,
            output_partial: Some(OutputPartial::Evicted),
        },
        C::ControlNotice {
            session: SessionId(3),
            controls: vec![
                ControlInfo {
                    control: 310,
                    label: "build watcher".into(),
                    pid: Some(4242),
                    uid: Some(1000),
                    transport: ControlTransport::Local,
                    rights: Rights(Rights::READS | Rights::WRITE),
                    token: Some("ci".into()),
                    opened_ms: 1_700_000_000_000,
                    writes: 3,
                    last_write_ms: Some(1_700_000_004_500),
                    who: None,
                },
                ControlInfo {
                    control: 311,
                    label: String::new(),
                    pid: None,
                    uid: None,
                    transport: ControlTransport::Shared,
                    rights: Rights(Rights::READ_SCREEN),
                    token: None,
                    opened_ms: 1_700_000_005_000,
                    writes: 0,
                    last_write_ms: None,
                    who: Some("dana".into()),
                },
            ],
        },
        C::ControlKick { control: 310 },
        // Tokens (feature CONTROL).
        C::TokenMint {
            name: "build-bot".into(),
            rights: Rights(Rights::READ_SCREEN | Rights::WRITE),
            session: Some("work".into()),
            life_s: 3600,
        },
        C::TokenMinted {
            name: "build-bot".into(),
            token: TokenValue::from_bytes([0x5A; 32]),
            expires_ms: 1_700_003_600_000,
        },
        C::TokenList,
        C::TokenListed {
            tokens: vec![TokenInfo {
                name: "build-bot".into(),
                rights: Rights(Rights::READ_SCREEN | Rights::WRITE),
                session: Some("work".into()),
                expires_ms: 1_700_003_600_000,
                created_ms: 1_700_000_000_000,
                created_pid: Some(4242),
                created_uid: Some(1000),
                last_used_ms: Some(1_700_000_100_000),
                uses: 3,
            }],
        },
        C::TokenRevoke {
            name: "build-bot".into(),
        },
        // Sharing with other accounts (feature SHARING).
        C::SharingStatusRequest,
        C::SharingStatus {
            socket: ShareSocket::Listening {
                path: "/tmp/share-1000/s".into(),
            },
            accounts: vec![
                ShareAccount {
                    uid: 1001,
                    connections: 2,
                    attached: vec![ShareAttachment {
                        session: "build".into(),
                        role: Role::ReadOnly,
                        pid: Some(4242),
                        since_ms: 1_795_000_000_000,
                    }],
                },
                ShareAccount {
                    uid: 1002,
                    connections: 0,
                    attached: Vec::new(),
                },
            ],
        },
        // The same by the system's own identifier (features SHARING and
        // ACCOUNT_IDS): root while connected, an account named by a
        // security identifier, one by a uid.
        C::SharingStatus2 {
            socket: ShareSocket::Listening {
                path: "/tmp/share-1000/s".into(),
            },
            accounts: vec![
                ShareAccountById {
                    id: ShareAccountId::Uid(0),
                    connections: 1,
                    attached: Vec::new(),
                },
                ShareAccountById {
                    id: ShareAccountId::Sid("S-1-5-21-1-2-3-1001".into()),
                    connections: 2,
                    attached: vec![ShareAttachment {
                        session: "build".into(),
                        role: Role::ReadOnly,
                        pid: Some(4242),
                        since_ms: 1_795_000_000_000,
                    }],
                },
                ShareAccountById {
                    id: ShareAccountId::Uid(1002),
                    connections: 0,
                    attached: Vec::new(),
                },
            ],
        },
        // The same with the digest of the list the daemon applied last
        // (features SHARING, ACCOUNT_IDS and SHARE_APPLIED).
        C::SharingStatus3 {
            socket: ShareSocket::Listening {
                path: "/tmp/share-1000/s".into(),
            },
            accounts: vec![
                ShareAccountById {
                    id: ShareAccountId::Uid(0),
                    connections: 1,
                    attached: Vec::new(),
                },
                ShareAccountById {
                    id: ShareAccountId::Sid("S-1-5-21-1-2-3-1001".into()),
                    connections: 2,
                    attached: vec![ShareAttachment {
                        session: "build".into(),
                        role: Role::ReadOnly,
                        pid: Some(4242),
                        since_ms: 1_795_000_000_000,
                    }],
                },
                ShareAccountById {
                    id: ShareAccountId::Uid(1002),
                    connections: 0,
                    attached: Vec::new(),
                },
            ],
            applied: Some([7; 32]),
        },
        // Who is attached (feature ROSTER).
        C::Roster {
            session: SessionId(7),
            entries: vec![
                RosterEntry {
                    client: ClientId(41),
                    me: true,
                    who: RosterWho::Owner,
                    label: "alex".into(),
                    kind: ClientKind::Gui,
                    role: Role::ReadWrite,
                    focused: Some(PaneId(3)),
                    typing: false,
                },
                RosterEntry {
                    client: ClientId(42),
                    me: false,
                    who: RosterWho::Account,
                    label: "dana".into(),
                    kind: ClientKind::Tui,
                    role: Role::ReadOnly,
                    focused: None,
                    typing: true,
                },
            ],
        },
    ]
}

/// The nested values of the kinds added after Phase 6 not covered by
/// `all` (pinned by `tests/fixtures/nested-post6.bin`).
#[allow(dead_code)] // the golden test does not use it
pub fn post6_nested() -> Vec<ControlMsg> {
    use ControlMsg as C;
    let result = |outcome| OwnKeyResult {
        daemon_key_id: [1; 16],
        name: "h".into(),
        outcome,
    };
    vec![
        C::KnownDaemonsReply {
            daemons: vec![KnownDaemonInfo {
                key_id: [2; 16],
                name: String::new(),
                endpoints: Vec::new(),
                broker_url: None,
                role: DeviceRole::Admin,
                notify_epoch: 0,
                rotating: false,
                key_changed: true,
                ticket_exp_ms: None,
            }],
        },
        C::OwnKeyRotation {
            current_key_id: [3; 16],
            next_key_id: None,
            results: vec![
                result(OwnKeyOutcome::Already),
                result(OwnKeyOutcome::Unreachable {
                    reason: "unreachable".into(),
                }),
                result(OwnKeyOutcome::Refused {
                    reason: "refused".into(),
                }),
            ],
            finished: true,
        },
        C::RotateOwnKey { finish: true },
        C::BrokerLinkStatusReply {
            state: BrokerState::Refused {
                reason: "r".into(),
                limit: Some("l".into()),
            },
            limits: Vec::new(),
            last_refusal: Some(("r".into(), None)),
            error: Some("e".into()),
        },
    ]
}

/// The J2 additions' nested values not covered by `all` (for the
/// round-trip tests).
#[allow(dead_code)] // the golden test does not use it
pub fn j2_nested() -> Vec<ControlMsg> {
    use ControlMsg as C;
    vec![
        C::PairVia {
            target: PairTarget::Uri {
                uri: "pair:v1?d=AAAAAAAAAAAAAAAAAAAAAA".into(),
            },
            name: "desk".into(),
            platform: Platform::Other,
            expect_key_id: None,
        },
        C::RotateDaemonKey {
            step: RotationStep::Status,
        },
        C::RotateDaemonKey {
            step: RotationStep::Begin,
        },
    ]
}

/// Intents and outcomes not covered by `all`, for the nested-enum golden.
pub fn intents() -> Vec<Intent> {
    vec![
        Intent::NewTab(launch()),
        Intent::CloseTab {
            tab: TabId(10),
            confirmed: true,
        },
        Intent::GotoTab { tab: TabId(10) },
        Intent::MoveTab {
            tab: TabId(10),
            index: 1,
        },
        Intent::RenameTab {
            tab: TabId(10),
            name: Some("logs".into()),
        },
        Intent::DuplicateTab { tab: TabId(10) },
        Intent::Split {
            pane: PaneId(1),
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
        Intent::ClosePane {
            pane: PaneId(1),
            confirmed: false,
        },
        Intent::FocusPane { pane: PaneId(1) },
        Intent::FocusDirection { dir: Dir::Down },
        Intent::CyclePane { forward: false },
        Intent::ResizePane { dir: Dir::Left },
        Intent::DragDivider {
            tab: TabId(10),
            path: vec![false, true],
            pos: 33,
        },
        Intent::Equalize { tab: TabId(10) },
        Intent::ToggleZoom { tab: TabId(10) },
        Intent::Park {
            pane: PaneId(2),
            reason: ParkReason::CtrlZ,
        },
        Intent::RestoreParked {
            selector: TaskSelector::Position(2),
            how: RestoreHow::Split,
        },
        Intent::DismissParked { pane: PaneId(4) },
        Intent::UndoPark { pane: PaneId(4) },
        Intent::ToggleTraySeen,
        Intent::Job {
            pane: PaneId(1),
            number: 2,
            background: true,
        },
        Intent::RespawnPane { pane: PaneId(3) },
        Intent::RenameSession {
            name: "renamed".into(),
        },
        Intent::SetSizePolicy {
            policy: SizePolicy::Fixed { cols: 80, rows: 24 },
        },
        Intent::SetMonitor {
            pane: PaneId(1),
            activity: true,
            silence_s: 60,
        },
        Intent::PaneToTab { pane: PaneId(1) },
        Intent::JoinPane {
            pane: PaneId(1),
            tab: TabId(10),
            beside: Some(PaneId(2)),
            axis: Some(Axis::Vertical),
        },
        Intent::SwapPane {
            pane: PaneId(3),
            dir: Dir::Right,
        },
    ]
}
