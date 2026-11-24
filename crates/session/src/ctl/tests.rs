//! The control commands against a scripted daemon: a fake [`Connector`]
//! records every connection and request and answers from a script, so
//! each command's requests, output and exit status (spec 8.4) are checked
//! without a daemon, a socket or a terminal.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crabitty_core::env::SessionEnv;
use crabitty_core::launch::{SessionCommand, exit_code, parse_session_command};
use crabitty_session_client::ClientError;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::{Launch, SizePolicy};
use crabitty_session_proto::msg::{
    ControlMsg, ErrorAbout, ErrorCode, LogVerdict, SessionInfo, SessionTarget,
};
use crabitty_session_transport::{SshFailure, TransportError};

use super::port::{Connector, Port};
use super::run::{self, Console, LogindFacts, MAX_SECRET_BYTES};

type MakeError = Box<dyn Fn() -> ClientError + Send>;

#[derive(Default)]
struct Script {
    sessions: Vec<SessionInfo>,
    replies: VecDeque<ControlMsg>,
    events: VecDeque<String>,
    connect_error: Option<MakeError>,
    /// Every request fails with this (a daemon that cannot be asked).
    control_error: Option<MakeError>,
    // What happened.
    connects: Vec<(Option<String>, Option<PathBuf>, bool)>,
    lists: Vec<bool>,
    sent: Vec<ControlMsg>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Script>>);

impl Fake {
    fn with(sessions: Vec<SessionInfo>) -> Self {
        let f = Self::default();
        f.0.lock().unwrap().sessions = sessions;
        f
    }

    fn reply(&self, m: ControlMsg) -> &Self {
        self.0.lock().unwrap().replies.push_back(m);
        self
    }

    fn fail_connect(&self, e: impl Fn() -> ClientError + Send + 'static) {
        self.0.lock().unwrap().connect_error = Some(Box::new(e));
    }

    fn fail_control(&self, e: impl Fn() -> ClientError + Send + 'static) {
        self.0.lock().unwrap().control_error = Some(Box::new(e));
    }

    fn sent(&self) -> Vec<ControlMsg> {
        self.0.lock().unwrap().sent.clone()
    }

    fn connects(&self) -> Vec<(Option<String>, Option<PathBuf>, bool)> {
        self.0.lock().unwrap().connects.clone()
    }
}

struct FakePort(Arc<Mutex<Script>>);

impl Port for FakePort {
    fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.lists.push(dormant);
        Ok(s.sessions
            .iter()
            .filter(|x| dormant || !x.dormant)
            .cloned()
            .collect())
    }

    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.sent.push(c);
        if let Some(e) = &s.control_error {
            return Err(e());
        }
        Ok(s.replies.pop_front().unwrap_or(ControlMsg::Done))
    }

    fn next_event(&mut self) -> Result<Option<String>, ClientError> {
        Ok(self.0.lock().unwrap().events.pop_front())
    }

    fn daemon_epoch(&self) -> u64 {
        99
    }
}

impl Connector for Fake {
    fn connect(
        &self,
        host: Option<&str>,
        endpoint: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn Port>, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.connects.push((
            host.map(str::to_owned),
            endpoint.map(Path::to_path_buf),
            autostart,
        ));
        if let Some(e) = &s.connect_error {
            return Err(e());
        }
        Ok(Box::new(FakePort(Arc::clone(&self.0))))
    }

    fn local_endpoint(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/run/user/1000/app/sessiond.sock"))
    }
}

/// How a test's console behaves.
#[derive(Default)]
struct Term {
    interactive: bool,
    answer: bool,
    stdin: Vec<u8>,
    inside: Option<SessionEnv>,
    /// Runs `hook-env` with this `TMUX_PANE` instead of the command.
    tmux_pane: Option<Option<u32>>,
}

struct Ran {
    code: u8,
    out: String,
    err: String,
    asked: Vec<String>,
}

const NOW: u64 = 1_763_300_000_000;

fn run_with(args: &[&str], fake: &Fake, term: Term) -> Ran {
    let words: Vec<OsString> = args.iter().map(OsString::from).collect();
    let cmd: SessionCommand = parse_session_command(&words)
        .expect("a session command")
        .expect("parses");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut asked = Vec::new();
    let answer = term.answer;
    let mut ask = |q: &str| {
        asked.push(q.to_owned());
        answer
    };
    let mut stdin = term.stdin.as_slice();
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive: term.interactive,
        ask: &mut ask,
        stdin: &mut stdin,
        now_ms: NOW,
        inside: term.inside,
        cwd: Some(PathBuf::from("/home/u/src")),
    };
    let code = match term.tmux_pane {
        Some(tmux) => run::run_hook_env(fake, &mut con, tmux),
        None => run::run(&cmd, fake, &mut con),
    };
    Ran {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
        asked,
    }
}

fn run(args: &[&str], fake: &Fake) -> Ran {
    run_with(args, fake, Term::default())
}

fn info(id: u64, name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs: 1,
        panes: 2,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 1,
        created_ms: NOW - 60_000,
        last_attached_ms: Some(NOW - 1_000),
        dormant: false,
        tmux: false,
    }
}

fn dormant(id: u64, name: &str) -> SessionInfo {
    SessionInfo {
        dormant: true,
        clients: 0,
        ..info(id, name)
    }
}

fn sessions() -> Vec<SessionInfo> {
    vec![
        info(1, "work"),
        info(2, "worker"),
        info(3, "web"),
        dormant(4, "old"),
    ]
}

// ------------------------------------------------------------------ ls

#[test]
fn ls_prints_the_table_and_never_starts_the_daemon() {
    let f = Fake::with(sessions());
    let r = run(&["ls"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert!(lines[0].starts_with("NAME"));
    // Sorted by name; dormant ones only with --all.
    assert!(lines[1].starts_with("web") && lines[2].starts_with("work "));
    assert_eq!(lines.len(), 4);
    assert_eq!(f.connects(), [(None, None, false)]);
    let r = run(&["ls", "--all"], &f);
    assert!(r.out.contains("dormant"));
}

#[test]
fn ls_json_is_the_versioned_object() {
    let f = Fake::with(vec![info(7, "work")]);
    let r = run(&["list-sessions", "--json"], &f);
    assert_eq!(r.code, 0);
    assert!(
        r.out
            .starts_with(r#"{"v":1,"sessions":[{"id":7,"name":"work","#),
        "{}",
        r.out
    );
    assert!(r.out.ends_with("]}\n"));
    let empty = Fake::default();
    assert_eq!(
        run(&["ls", "--json"], &empty).out,
        "{\"v\":1,\"sessions\":[]}\n"
    );
}

#[test]
fn a_daemon_that_is_not_running_is_exit_4() {
    for args in [
        &["ls"][..],
        &["ls", "--json"],
        &["kill", "-t", "w", "-y"],
        &["kill-server", "-y"],
        &["rename", "-t", "w", "x"],
        &["notify", "test", "c"],
    ] {
        let f = Fake::default();
        f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
        let r = run(args, &f);
        assert_eq!(r.code, exit_code::NOT_RUNNING, "{args:?}");
        assert!(r.err.contains("not running"), "{}", r.err);
        assert!(r.out.is_empty(), "{args:?}: {}", r.out);
        assert!(f.connects().iter().all(|c| !c.2), "never started");
    }
}

#[test]
fn failures_map_to_the_exit_statuses_of_8_4() {
    let cases: Vec<(MakeError, u8)> = vec![
        (
            Box::new(|| ClientError::Refused {
                reason: crabitty_session_proto::msg::RefuseReason::Version,
                message: "version 2 only".into(),
            }),
            exit_code::VERSION,
        ),
        (
            Box::new(|| {
                ClientError::Transport(TransportError::Ssh(SshFailure::Other {
                    message: "kex failed".into(),
                    exit: Some(255),
                }))
            }),
            exit_code::TRANSPORT,
        ),
        (
            Box::new(|| ClientError::Transport(TransportError::Ssh(SshFailure::CommandNotFound))),
            exit_code::TRANSPORT,
        ),
        (
            Box::new(|| {
                ClientError::Transport(TransportError::BadAlias(
                    crabitty_session_transport::BadAlias::LeadingDash,
                ))
            }),
            exit_code::USAGE,
        ),
        (Box::new(|| ClientError::Timeout), exit_code::TRANSPORT),
        (
            Box::new(|| ClientError::Transport(TransportError::Unsafe("/x".into()))),
            exit_code::FAILURE,
        ),
        (
            Box::new(|| ClientError::Daemon {
                code: ErrorCode::NotFound,
                message: "gone".into(),
            }),
            exit_code::NO_SESSION,
        ),
    ];
    for (make, code) in cases {
        let f = Fake::default();
        f.fail_connect(make);
        let r = run(&["ls", "-H", "box"], &f);
        assert_eq!(r.code, code, "{}", r.err);
        assert_eq!(f.connects()[0].0.as_deref(), Some("box"));
    }
    // The SSH exit status stays in the message.
    let f = Fake::default();
    f.fail_connect(|| {
        ClientError::Transport(TransportError::Ssh(SshFailure::Other {
            message: "kex failed".into(),
            exit: Some(255),
        }))
    });
    assert!(
        run(&["ls", "-H", "h"], &f)
            .err
            .contains("ssh exit status 255")
    );
}

// ------------------------------------------------------------------ kill and friends

#[test]
fn kill_resolves_the_target_and_sends_its_id() {
    let f = Fake::with(sessions());
    let r = run(&["kill", "-t", "we", "-y"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        f.sent(),
        [ControlMsg::KillSession {
            target: SessionTarget::Id(SessionId(3))
        }]
    );
    // Exact beats prefix.
    let f = Fake::with(sessions());
    assert_eq!(run(&["kill", "-t", "work", "-y"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::KillSession {
            target: SessionTarget::Id(SessionId(1))
        }]
    );
}

#[test]
fn unknown_and_ambiguous_targets_are_exit_3() {
    let f = Fake::with(sessions());
    let r = run(&["kill", "-t", "nope", "-y"], &f);
    assert_eq!(r.code, exit_code::NO_SESSION);
    assert!(r.err.contains("nope"));
    let r = run(&["kill", "-t", "wo", "-y"], &f);
    assert_eq!(r.code, exit_code::NO_SESSION);
    assert!(r.err.contains("work, worker"), "{}", r.err);
    // A dormant session is not a kill target.
    assert_eq!(
        run(&["kill", "-t", "old", "-y"], &f).code,
        exit_code::NO_SESSION
    );
    assert!(f.sent().is_empty());
}

#[test]
fn kill_asks_unless_y_and_refuses_without_a_terminal() {
    let f = Fake::with(sessions());
    let r = run(&["kill", "-t", "web"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("-y"));
    assert!(f.sent().is_empty());
    let r = run_with(
        &["kill", "-t", "web"],
        &f,
        Term {
            interactive: true,
            answer: false,
            ..Term::default()
        },
    );
    assert_eq!(r.code, exit_code::FAILURE);
    assert_eq!(r.asked.len(), 1);
    assert!(r.asked[0].contains("web") && r.asked[0].contains("2 panes"));
    assert!(f.sent().is_empty());
    let r = run_with(
        &["kill", "-t", "web"],
        &f,
        Term {
            interactive: true,
            answer: true,
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0);
    assert_eq!(f.sent().len(), 1);
}

#[test]
fn kill_server_and_sessiond_stop_confirm_then_send() {
    for args in [&["kill-server"][..], &["sessiond", "--stop"]] {
        let f = Fake::with(sessions());
        assert_eq!(run(args, &f).code, exit_code::FAILURE, "{args:?}");
        assert!(f.sent().is_empty());
        let r = run_with(
            args,
            &f,
            Term {
                interactive: true,
                answer: true,
                ..Term::default()
            },
        );
        assert_eq!(r.code, 0);
        assert!(r.asked[0].contains("all 3 sessions"), "{:?}", r.asked);
        assert_eq!(f.sent(), [ControlMsg::KillServer { confirm: true }]);
    }
    let f = Fake::with(sessions());
    assert_eq!(run(&["kill-server", "-y", "-H", "h"], &f).code, 0);
    assert_eq!(f.connects()[0].0.as_deref(), Some("h"));
}

#[test]
fn rename_resize_policy_and_resurrect() {
    let f = Fake::with(sessions());
    assert_eq!(run(&["rename", "-t", "web", "site"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::RenameSession {
            target: SessionTarget::Id(SessionId(3)),
            name: "site".into()
        }]
    );
    let f = Fake::with(sessions());
    assert_eq!(
        run(&["resize-policy", "-t", "web", "fixed:100x30"], &f).code,
        0
    );
    assert_eq!(
        f.sent(),
        [ControlMsg::SetSizePolicy {
            target: SessionTarget::Id(SessionId(3)),
            policy: SizePolicy::Fixed {
                cols: 100,
                rows: 30
            }
        }]
    );
    // resurrect starts the daemon (dormant sessions outlive it) and only
    // takes dormant sessions.
    // The daemon answers `Created` (I2c: the command expected `Done` and
    // failed against the real daemon).
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Created {
        session: SessionId(4),
        name: "old".into(),
    });
    assert_eq!(run(&["resurrect", "-t", "old"], &f).code, 0);
    assert_eq!(f.connects(), [(None, None, true)]);
    assert_eq!(
        f.sent(),
        [ControlMsg::Resurrect {
            target: SessionTarget::Id(SessionId(4))
        }]
    );
    let f = Fake::with(sessions());
    let r = run(&["resurrect", "-t", "web"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("not dormant"));
}

#[test]
fn detach_inside_a_pane_uses_the_panes_daemon() {
    let inside = SessionEnv {
        socket: PathBuf::from("/run/user/1000/a,b/sessiond.sock"),
        session: 42,
        epoch: 9,
    };
    let f = Fake::default();
    let r = run_with(
        &["detach"],
        &f,
        Term {
            inside: Some(inside.clone()),
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(f.connects(), [(None, Some(inside.socket), false)]);
    assert_eq!(
        f.sent(),
        [ControlMsg::DetachClients {
            target: SessionTarget::Id(SessionId(42)),
            all_but_me: false
        }]
    );
    // Outside a pane (no variable, and the local daemon, asked without
    // being started, names no pane): a usage error.
    let f = Fake::default();
    f.reply(ControlMsg::Nowhere);
    assert_eq!(run(&["detach"], &f).code, exit_code::USAGE);
    assert_eq!(f.connects(), [(None, None, false)]);
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
    // -s NAME: every client of that session.
    let f = Fake::with(sessions());
    assert_eq!(run(&["detach-client", "-s", "web"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::DetachClients {
            target: SessionTarget::Id(SessionId(3)),
            all_but_me: false
        }]
    );
}

#[test]
fn new_detached_creates_with_the_launch_fields() {
    let f = Fake::default();
    f.reply(ControlMsg::Created {
        session: SessionId(5),
        name: "x".into(),
    });
    let r = run(
        &[
            "new",
            "-d",
            "-s",
            "x",
            "-c",
            "proj",
            "--profile",
            "fish",
            "--",
            "htop",
            "-d",
            "5",
        ],
        &f,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(f.connects(), [(None, None, true)], "new starts the daemon");
    assert_eq!(
        f.sent(),
        [ControlMsg::NewSession {
            name: Some("x".into()),
            launch: Launch {
                profile: Some("fish".into()),
                // Joined with the local separator (`\` on Windows).
                cwd: Some(
                    std::path::Path::new("/home/u/src")
                        .join("proj")
                        .display()
                        .to_string()
                ),
                argv: Some(vec!["htop".into(), "-d".into(), "5".into()]),
            },
            size: None,
            attach: None,
        }]
    );
    // A remote host's directory stays as written; no name: the daemon
    // picks one.
    let f = Fake::default();
    f.reply(ControlMsg::Created {
        session: SessionId(1),
        name: "0".into(),
    });
    assert_eq!(run(&["new", "-d", "-H", "box", "-c", "~/x"], &f).code, 0);
    let ControlMsg::NewSession { name, launch, .. } = &f.sent()[0] else {
        panic!("{:?}", f.sent());
    };
    assert_eq!(name, &None);
    assert_eq!(launch.cwd.as_deref(), Some("~/x"));
    assert_eq!(f.connects()[0].0.as_deref(), Some("box"));
    // A duplicate name.
    let f = Fake::default();
    f.reply(ControlMsg::Error {
        code: ErrorCode::Exists,
        message: "x exists".into(),
        about: ErrorAbout::Request,
    });
    let r = run(&["new", "-d", "-s", "x"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("duplicate"));
}

#[test]
fn hostile_replies_are_errors_and_their_text_is_sanitised() {
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Pong { nonce: 1 });
    assert_eq!(
        run(&["kill", "-t", "web", "-y"], &f).code,
        exit_code::FAILURE
    );
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Error {
        code: ErrorCode::Failed,
        message: "bad\u{1b}]52;c;AAAA\u{7}\u{202e}thing".into(),
        about: ErrorAbout::Request,
    });
    let r = run(&["kill", "-t", "web", "-y"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(
        !r.err.contains('\u{1b}') && !r.err.contains('\u{202e}'),
        "{:?}",
        r.err
    );
    // A NotFound error from the daemon (the session ended meanwhile).
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Error {
        code: ErrorCode::NotFound,
        message: "no session 3".into(),
        about: ErrorAbout::Session(SessionId(3)),
    });
    assert_eq!(
        run(&["kill", "-t", "web", "-y"], &f).code,
        exit_code::NO_SESSION
    );
}

// ------------------------------------------------------------------ sessiond

#[test]
fn sessiond_status_and_verify_log() {
    let f = Fake::with(sessions());
    let r = run(&["sessiond", "--status"], &f);
    assert_eq!(r.code, 0);
    assert!(
        r.out.contains(
            "running at /run/user/1000/app/sessiond.sock: 3 sessions (1 dormant), 3 clients"
        ),
        "{}",
        r.out
    );
    let f = Fake::default();
    f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
    let r = run(&["sessiond", "--status"], &f);
    assert_eq!(r.code, exit_code::NOT_RUNNING);
    assert!(r.out.starts_with("not running"));

    let verdict = |ok| {
        ControlMsg::LogVerdict(LogVerdict {
            ok,
            records: 10,
            checkpoints: 2,
            signed_checkpoints: 1,
            first_bad: (!ok).then_some(7),
            message: String::new(),
        })
    };
    let f = Fake::default();
    f.reply(verdict(true));
    let r = run(&["sessiond", "--verify-log"], &f);
    assert_eq!(r.code, 0);
    assert!(
        r.out
            .starts_with("ok: 10 records, 2 checkpoints (1 signed)")
    );
    assert_eq!(f.sent(), [ControlMsg::VerifyLog]);
    let f = Fake::default();
    f.reply(verdict(false));
    let r = run(&["sessiond", "--verify-log"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.out.contains("first bad record 7"));
    assert_eq!(
        run(&["sessiond", "--upgrade"], &Fake::default()).code,
        exit_code::FAILURE
    );
}

#[test]
fn logind_settings_and_the_advice() {
    let conf =
        "[Login]\n#KillUserProcesses=no\nKillUserProcesses=yes\n[Other]\nKillUserProcesses=no\n";
    assert_eq!(run::kill_user_processes([conf].into_iter()), Some(true));
    let dropin = "[Login]\nKillUserProcesses=no\n";
    assert_eq!(
        run::kill_user_processes([conf, dropin].into_iter()),
        Some(false),
        "a later drop-in wins"
    );
    assert_eq!(run::kill_user_processes([""].into_iter()), None);
    let mut f = LogindFacts {
        kill_user_processes: Some(true),
        ..LogindFacts::default()
    };
    let note = run::logind_note(&f).unwrap();
    assert!(note.contains("enable-linger") && note.contains(crabitty_brand::SESSIOND_UNIT_NAME));
    f.linger = true;
    assert_eq!(run::logind_note(&f), None);
    f.linger = false;
    f.kill_user_processes = None;
    assert_eq!(run::logind_note(&f), None);
}

// ------------------------------------------------------------------ the rest

#[test]
fn tmux_adopt_and_notify() {
    let f = Fake::default();
    assert_eq!(run(&["tmux", "adopt", "-t", "main"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::TmuxAdopt {
            target: Some("main".into())
        }]
    );
    assert!(f.connects()[0].2, "adoption starts the daemon");
    let f = Fake::default();
    let r = run(&["notify", "test", "phone", "-H", "box"], &f);
    assert_eq!(r.code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::NotifyTest {
            channel: "phone".into()
        }]
    );
    let f = Fake::default();
    assert_eq!(run(&["notify", "secret", "delete", "tok"], &f).code, 0);
    assert_eq!(f.sent(), [ControlMsg::SecretDelete { name: "tok".into() }]);
}

#[test]
fn secrets_come_from_standard_input_only() {
    let f = Fake::default();
    let r = run_with(
        &["notify", "secret", "set", "tok"],
        &f,
        Term {
            stdin: b"s3cret\r\n".to_vec(),
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        f.sent(),
        [ControlMsg::SecretSet {
            name: "tok".into(),
            value: b"s3cret".to_vec()
        }]
    );
    assert!(!r.out.contains("s3cret") && !r.err.contains("s3cret"));
    // A terminal (echo would show it), an empty value, an oversize value.
    for (term, why) in [
        (
            Term {
                interactive: true,
                stdin: b"x\n".to_vec(),
                ..Term::default()
            },
            "terminal",
        ),
        (
            Term {
                stdin: b"\n".to_vec(),
                ..Term::default()
            },
            "empty",
        ),
        (
            Term {
                stdin: vec![b'a'; MAX_SECRET_BYTES + 1],
                ..Term::default()
            },
            "64 KiB",
        ),
    ] {
        let f = Fake::default();
        let r = run_with(&["notify", "secret", "set", "tok"], &f, term);
        assert_eq!(r.code, exit_code::FAILURE, "{why}");
        assert!(r.err.contains(why), "{why}: {}", r.err);
        assert!(f.sent().is_empty() && f.connects().is_empty(), "{why}");
    }
    // Exactly 64 KiB is accepted.
    let f = Fake::default();
    let r = run_with(
        &["notify", "secret", "set", "tok"],
        &f,
        Term {
            stdin: vec![b'a'; MAX_SECRET_BYTES],
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0);
}

#[test]
fn events_tail_subscribes_and_prints_each_event() {
    let ev = r#"{"v":1,"id":"01J","type":"command.finished","time":"2026-11-16T14:03:07.412Z","origin":"daemon","session":{"id":7,"name":"deploy"}}"#;
    let f = Fake::default();
    f.0.lock().unwrap().events = [ev.to_owned(), "{\"odd\":\u{1b}1}".to_owned()].into();
    let r = run(&["events", "tail", "--json", "--type", "command.*"], &f);
    assert_eq!(r.code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::EventsSubscribe {
            filter: vec!["command.*".into()]
        }]
    );
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(lines[0], ev);
    assert!(!lines[1].contains('\u{1b}'));
    // Without --json: time, type and session; every type without --type.
    let f = Fake::default();
    f.0.lock().unwrap().events = [ev.to_owned()].into();
    let r = run(&["events", "tail"], &f);
    assert_eq!(
        r.out,
        "2026-11-16T14:03:07.412Z command.finished session=deploy\n"
    );
    assert_eq!(
        f.sent(),
        [ControlMsg::EventsSubscribe {
            filter: vec!["*".into()]
        }]
    );
}

#[test]
fn client_commands_are_not_control_commands() {
    for args in [&["attach"][..], &["new"], &["tmux", "attach"]] {
        assert_eq!(
            run(args, &Fake::default()).code,
            exit_code::USAGE,
            "{args:?}"
        );
    }
}

#[test]
fn hook_env_prints_the_daemon_pane_of_an_adopted_tmux_pane() {
    let in_tmux = |pane| Term {
        tmux_pane: Some(pane),
        ..Term::default()
    };
    // Outside tmux: nothing is asked.
    let f = Fake::default();
    let r = run_with(&["hook-env"], &f, in_tmux(None));
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("TMUX_PANE"), "{}", r.err);
    assert!(f.connects().is_empty());
    // An adopted pane: the assignments, quoted, with the daemon's epoch.
    let f = Fake::default();
    f.reply(ControlMsg::TmuxPaneIs {
        session: Some(SessionId(4)),
        pane: Some(PaneId(9)),
    });
    let r = run_with(&["hook-env"], &f, in_tmux(Some(17)));
    assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
    assert_eq!(f.sent(), [ControlMsg::TmuxPane { pane: 17 }]);
    assert_eq!(f.connects(), [(None, None, false)]);
    let s = crabitty_core::env::session_variable();
    let p = crabitty_core::env::pane_variable();
    assert_eq!(
        r.out,
        format!("{s}='/run/user/1000/app/sessiond.sock,4,99'; export {s}\n{p}='9'; export {p}\n")
    );
    // A tmux pane no adopted session shows.
    let f = Fake::default();
    f.reply(ControlMsg::TmuxPaneIs {
        session: None,
        pane: None,
    });
    let r = run_with(&["hook-env"], &f, in_tmux(Some(3)));
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.out.is_empty());
    assert!(r.err.contains("not in a tmux session"), "{}", r.err);
}

#[test]
fn the_nesting_check_before_an_attach() {
    let inside = SessionEnv {
        socket: PathBuf::from("/run/user/1000/app/sessiond.sock"),
        session: 3,
        epoch: 1,
    };
    let here = PathBuf::from("/run/user/1000/app/sessiond.sock");
    let check = |args: &[&str], inside: Option<SessionEnv>| {
        let words: Vec<OsString> = args.iter().map(OsString::from).collect();
        let cmd = parse_session_command(&words).unwrap().unwrap();
        let f = Fake::with(sessions());
        let mut port = f.connect(None, None, false).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut ask = |_: &str| false;
        let mut stdin: &[u8] = &[];
        let mut con = Console {
            out: &mut out,
            err: &mut err,
            interactive: true,
            ask: &mut ask,
            stdin: &mut stdin,
            now_ms: NOW,
            inside,
            cwd: None,
        };
        let r = run::attach_nesting(&cmd, port.as_mut(), Some(&here), &mut con);
        (r, String::from_utf8(err).unwrap())
    };
    // The pane's own session: refused (exit 1).
    let (r, err) = check(&["attach", "-t", "web"], Some(inside.clone()));
    assert_eq!(r, Err(exit_code::FAILURE));
    assert!(err.contains("--nested"), "{err}");
    // Another session: a warning, then the attach goes ahead.
    let (r, err) = check(&["attach", "-t", "work"], Some(inside.clone()));
    assert_eq!(r, Ok(Some(SessionId(1))));
    assert!(err.contains("warning"));
    // --nested, or outside a pane: silent.
    let (r, err) = check(&["attach", "-t", "web", "--nested"], Some(inside.clone()));
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty());
    let (r, err) = check(&["attach"], None);
    assert_eq!(
        r,
        Ok(Some(SessionId(3))),
        "the most recent session (a tie: the newest id)"
    );
    assert!(err.is_empty());
    // An unknown target: exit 3.
    let (r, _) = check(&["attach", "-t", "nope"], None);
    assert_eq!(r, Err(exit_code::NO_SESSION));
}

/// A shell a window handed over runs in a session pane without the session
/// variable: the local daemon is asked, and its answer stands in for the
/// variable.
#[test]
fn without_the_variable_the_nesting_check_asks_the_local_daemon() {
    let here = PathBuf::from("/run/user/1000/app/sessiond.sock");
    let variable = SessionEnv {
        socket: here.clone(),
        session: 3,
        epoch: 1,
    };
    let check = |args: &[&str], f: &Fake, daemon: Option<&Path>, inside: Option<SessionEnv>| {
        let words: Vec<OsString> = args.iter().map(OsString::from).collect();
        let cmd = parse_session_command(&words).unwrap().unwrap();
        let mut port = f.connect(None, None, false).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut ask = |_: &str| false;
        let mut stdin: &[u8] = &[];
        let mut con = Console {
            out: &mut out,
            err: &mut err,
            interactive: true,
            ask: &mut ask,
            stdin: &mut stdin,
            now_ms: NOW,
            inside,
            cwd: None,
        };
        let r = run::attach_nesting(&cmd, port.as_mut(), daemon, &mut con);
        (r, String::from_utf8(err).unwrap())
    };
    let in_web = || {
        let f = Fake::with(sessions());
        f.reply(ControlMsg::Here {
            session: SessionId(3),
            pane: PaneId(9),
        });
        f
    };
    // In a pane of the session it names: refused as with the variable.
    let f = in_web();
    let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
    assert_eq!(r, Err(exit_code::FAILURE));
    assert!(err.contains("--nested"), "{err}");
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
    // In a pane of another session: the warning, and the attach goes on.
    let f = in_web();
    let (r, err) = check(&["attach", "-t", "work"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(1))));
    assert!(err.contains("warning"), "{err}");
    // A new session attached from a pane: the warning as well.
    let f = in_web();
    let (r, err) = check(&["new", "-s", "x"], &f, Some(&here), None);
    assert_eq!(r, Ok(None));
    assert!(err.contains("warning"), "{err}");
    // Outside every pane: silent.
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Nowhere);
    let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty(), "{err}");
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
    // A daemon that cannot be asked, one that refuses and one that answers
    // something else: unknown, so the attach goes on as it did before.
    let f = Fake::with(sessions());
    f.fail_control(|| ClientError::Unsupported("the daemon did not negotiate this feature"));
    let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty(), "{err}");
    for answer in [
        ControlMsg::Error {
            code: ErrorCode::Failed,
            message: "no".into(),
            about: ErrorAbout::Request,
        },
        ControlMsg::Done,
    ] {
        let f = Fake::with(sessions());
        f.reply(answer);
        let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
        assert_eq!(r, Ok(Some(SessionId(3))));
        assert!(err.is_empty(), "{err}");
    }
    // Not asked: with --nested, of a daemon that is not the local one, and
    // when the variable is set (the variable wins).
    let f = in_web();
    let (r, _) = check(&["attach", "-t", "web", "--nested"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(f.sent().is_empty());
    let f = in_web();
    let (r, err) = check(&["attach", "-t", "web"], &f, None, None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty() && f.sent().is_empty());
    let f = in_web();
    let (r, _) = check(&["attach", "-t", "work"], &f, Some(&here), Some(variable));
    assert_eq!(r, Ok(Some(SessionId(1))));
    assert!(f.sent().is_empty());
}

/// `detach` without `-s` and without the variable: the session the local
/// daemon places this process in.
#[test]
fn detach_without_the_variable_asks_the_local_daemon() {
    let f = Fake::default();
    f.reply(ControlMsg::Here {
        session: SessionId(7),
        pane: PaneId(2),
    });
    let r = run(&["detach"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    // The local daemon, never started for the question.
    assert_eq!(f.connects(), [(None, None, false)]);
    assert_eq!(
        f.sent(),
        [
            ControlMsg::WhereAmI,
            ControlMsg::DetachClients {
                target: SessionTarget::Id(SessionId(7)),
                all_but_me: false
            }
        ]
    );
    // No daemon, or one that cannot be asked: the usage error as before.
    let f = Fake::default();
    f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
    let r = run(&["detach"], &f);
    assert_eq!(r.code, exit_code::USAGE);
    assert!(r.err.contains("inside a session pane"), "{}", r.err);
    let f = Fake::default();
    f.fail_control(|| ClientError::Unsupported("the daemon did not negotiate this feature"));
    assert_eq!(run(&["detach"], &f).code, exit_code::USAGE);
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
}

/// `<command> --help` or `-h`: the Phase 6 commands' own usage, the
/// session commands' lines of the launcher's usage; not a help request
/// without the option, after `--`, or among a hook's words.
#[test]
fn every_command_answers_help() {
    let w = |a: &[&str]| -> Vec<OsString> { a.iter().map(OsString::from).collect() };
    let b = crabitty_brand::BINARY_NAME;
    for (args, want) in [
        (
            &["devices", "--help"][..],
            format!("{b} devices role DEVICE"),
        ),
        (
            &["devices", "role", "phone", "-h"],
            format!("{b} devices role DEVICE"),
        ),
        (&["pair", "-h"], format!("{b} pair accept")),
        (
            &["remote", "add", "--help"],
            format!("{b} remote add ALIAS"),
        ),
        (&["service", "--help"], format!("{b} service set")),
        (&["sync", "join", "-h"], format!("{b} sync status")),
        (
            &["notify", "push", "--help"],
            format!("{b} notify push -H HOST"),
        ),
        (&["relay", "--help"], format!("{b} relay enroll URL")),
        (&["ls", "--help"], format!("usage: {b} ls")),
        (&["sessiond", "-h"], format!("usage: {b} sessiond")),
    ] {
        let u = super::help(&w(args)).unwrap_or_else(|| panic!("{args:?}: no usage"));
        assert!(u.contains(&want), "{args:?}: {u}");
        assert!(u.ends_with('\n'));
    }
    for args in [
        &["devices"][..],
        &["devices", "ls"],
        &["pair", "--role", "ro"],
        &["new", "-d", "--", "prog", "--help"],
        &["hook", "agents", "-h"],
        &["notify", "test", "x"],
    ] {
        assert_eq!(super::help(&w(args)), None, "{args:?}");
    }
}
