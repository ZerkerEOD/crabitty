//! Who ran what, where: on a host that says who and where it is (plugin
//! API 1.3), the service writes a `begin` record when a command starts and
//! a `command` record when it ends, from the host's capture events, with
//! the session, the titles, the host the shell reported, the profile, the
//! account, the elevated mark and who typed; on an older host it keeps
//! logging from the finished commands, as before.

mod common;

use common::*;
use crabitty_plugin_audit_log::describe;
use crabitty_plugin_audit_log::record::{Record, Val};
use crabitty_plugin_audit_log::service::{Host, Service};
use crabitty_plugin_audit_log::verify::{self, Options};
use crabitty_plugin_audit_log::wit::{self, Event};
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::capture::{
    CaptureEvent, CommandBegin, CommandEnd, Elevation, EndState, HostKind, RunDetails, names,
};
use crabitty_plugin_rpc::value::Value;

const RUN: &str = "00000000000000aa";

/// [`FakeHost`], plus `capture.run-info` when it is a 1.3 host.
struct Host13 {
    inner: FakeHost,
    api_1_3: bool,
    /// Panes of a window that is a session (their commands are the
    /// session daemon's to log).
    session_panes: Vec<u64>,
}

impl Host for Host13 {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        if name == crabitty_plugin_rpc::remote::names::SESSIONS_PANE_INFO2 {
            let (p,) = <(u64,)>::from_bytes(args).map_err(|e| e.to_string())?;
            if self.session_panes.contains(&p) {
                return Ok(Ok::<_, WitError>(crabitty_plugin_rpc::remote::PaneDetails {
                    session: Some(5),
                    ..Default::default()
                })
                .to_bytes());
            }
            return Ok(
                Err::<crabitty_plugin_rpc::remote::PaneDetails, _>(WitError::Gone).to_bytes(),
            );
        }
        if name == names::RUN_INFO {
            if !self.api_1_3 {
                return Err(format!("unknown function {name}"));
            }
            return Ok(Ok::<RunDetails, WitError>(RunDetails {
                run: RUN.into(),
                host: HostKind::Daemon,
                machine: "box1".into(),
                user: "me".into(),
                uid: Some(1000),
                pid: 77,
                exe: "/usr/bin/term\u{1b}[2J".into(),
                dev_build: false,
            })
            .to_bytes());
        }
        self.inner.call(name, args)
    }
}

fn host(api_1_3: bool) -> Host13 {
    Host13 {
        inner: FakeHost::default(),
        api_1_3,
        session_panes: Vec::new(),
    }
}

fn begin(capture: u64, pane: u64, command: &str) -> CaptureEvent {
    CaptureEvent::Begin(Box::new(CommandBegin {
        capture,
        run: RUN.into(),
        pane,
        tab: 2,
        window: 1,
        cmd: 4,
        session: None,
        session_name: None,
        window_title: Some("dev box".into()),
        tab_title: Some("make".into()),
        command: Some(command.into()),
        cwd: Some("/srv".into()),
        host: Some("web1".into()),
        profile: Some("work".into()),
        user: Some("me".into()),
        started: 1000,
        cols: 80,
        rows: 24,
    }))
}

fn elevated(capture: u64, how: &str) -> CaptureEvent {
    CaptureEvent::Elevated(Elevation {
        capture,
        pane: 3,
        how: how.into(),
        by: Some("sudo".into()),
    })
}

fn end(capture: u64, pane: u64, state: EndState, exit: Option<i32>) -> CaptureEvent {
    CaptureEvent::End(CommandEnd {
        capture,
        pane,
        state,
        exit,
        finished: 4000,
        total_bytes: 0,
        typed_by: vec!["local".into()],
    })
}

fn send(svc: &mut Service, h: &mut Host13, batch: Vec<CaptureEvent>) {
    let r = svc.handle(h, names::ON_CAPTURE_EVENTS, &(batch,).to_bytes());
    assert!(
        matches!(r, crabitty_plugin_rpc::call::Response::Returned(ref b) if b.is_empty()),
        "{r:?}"
    ); // The records a command's end holds are written (as two seconds
    // later, or at the pane's next command).
    if let Some(rec) = svc.recorder_mut() {
        rec.write_held();
    }
}

fn events(svc: &mut Service, h: &mut Host13, batch: &[Event]) {
    let _ = svc.handle(h, "guest.on-events", &wit::encode_batch(batch));
}

fn finished(line: &str) -> Event {
    Event::CommandFinished(wit::Command {
        pane: 3,
        tab: 2,
        window: 1,
        command_line: Some(line.into()),
        cwd: Some("file://web1/home/u".into()),
        exit_code: Some(0),
        started: Some(1000),
        finished: 2000,
        duration_ms: Some(1000),
    })
}

fn kinds<'a>(recs: &'a [Record], kind: &str) -> Vec<&'a Record> {
    recs.iter().filter(|r| r.kind == kind).collect()
}

fn is_null(r: &Record, name: &str) -> bool {
    matches!(r.get(name), Some(Val::Null))
}

#[test]
fn v2_command_records_carry_where_and_who() {
    let dir = temp_dir("who");
    let mut h = host(true);
    let mut svc = Service::new(&dir);
    let _ = svc.handle(&mut h, "guest.activate", &activation());
    send(
        &mut svc,
        &mut h,
        vec![
            begin(11, 3, "sudo make install"),
            elevated(11, "requested"),
            elevated(11, "root"),
            // Weaker than what was seen: not kept.
            elevated(11, "user:postgres"),
            end(11, 3, EndState::Finished, Some(0)),
        ],
    );
    // The 1.0 event of the same command is not written again.
    events(&mut svc, &mut h, &[finished("sudo make install")]);
    // Ended by the next command; with its pane; and one whose start this
    // instance never saw.
    send(
        &mut svc,
        &mut h,
        vec![
            begin(12, 3, "sleep 9"),
            end(12, 3, EndState::Superseded, None),
            begin(13, 5, "top"),
        ],
    );
    events(&mut svc, &mut h, &[Event::PaneClosed(5)]);
    send(
        &mut svc,
        &mut h,
        vec![end(99, 3, EndState::PaneExited, None)],
    );
    svc.quit(&mut h);

    let recs = chain_records(&dir.join("log2"));
    let session = kinds(&recs, "session")[0];
    assert_eq!(session.str("run"), Some(RUN), "the host's run");
    assert_eq!(session.str("host_kind"), Some("daemon"), "the host's word");
    assert_eq!(session.str("machine"), Some("box1"));
    assert_eq!(session.str("user"), Some("me"));
    assert_eq!(session.u64("uid"), Some(1000));
    assert_eq!(session.u64("pid"), Some(77));
    assert_eq!(session.str("exe"), Some("/usr/bin/term[2J"), "cleaned");

    let b = kinds(&recs, "begin");
    assert_eq!(b.len(), 3, "{b:?}");
    assert_eq!(b[0].str("command"), Some("sudo make install"));
    assert_eq!(b[0].str("run"), Some(RUN));

    let c = kinds(&recs, "command");
    assert_eq!(c.len(), 4, "{c:?}");
    let x = c[0];
    assert_eq!(x.str("command"), Some("sudo make install"));
    assert_eq!(x.u64("cmd"), Some(4));
    assert_eq!(
        (x.u64("pane"), x.u64("tab"), x.u64("window")),
        (Some(3), Some(2), Some(1))
    );
    assert!(is_null(x, "session") && is_null(x, "session_name"));
    assert_eq!(x.str("window_title"), Some("dev box"));
    assert_eq!(x.str("tab_title"), Some("make"));
    assert_eq!(x.str("cwd"), Some("/srv"));
    assert_eq!(x.str("host"), Some("web1"));
    assert_eq!(x.str("profile"), Some("work"));
    assert_eq!(x.str("user"), Some("me"));
    assert_eq!(x.u64("started"), Some(1000));
    assert_eq!(x.str("state"), Some("finished"));
    assert_eq!(x.i64("exit"), Some(0));
    assert_eq!(x.u64("finished"), Some(4000));
    assert_eq!(x.u64("duration_ms"), Some(3000));
    assert_eq!(x.str("elevated"), Some("root"), "the strongest seen");
    assert_eq!(x.str("elevated_by"), Some("sudo"));
    assert_eq!(x.list("typed_by"), ["local"]);
    // This host captures output (its `set-capture` answers): the command
    // wrote nothing; the one whose start was not seen is not matched.
    assert_eq!(x.str("out_state"), Some("none"));
    assert_eq!(c[3].str("out_state"), Some("not-matched"));
    assert_eq!(c[1].str("state"), Some("superseded"));
    assert!(c[1].i64("exit").is_none());
    assert!(is_null(c[1], "elevated"));
    assert_eq!(c[2].str("state"), Some("pane-exited"), "its pane closed");
    assert_eq!(c[2].str("command"), Some("top"));
    assert_eq!(c[3].u64("cmd"), Some(0), "its start was not seen");
    assert!(is_null(c[3], "command"));
    assert_eq!(c[3].str("state"), Some("pane-exited"));
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn details_say_how_it_was_elevated() {
    assert_eq!(
        describe::elevated(Some("root"), Some("sudo")).as_deref(),
        Some("ran as root (sudo)")
    );
    assert_eq!(
        describe::elevated(Some("requested"), Some("sudo")).as_deref(),
        Some("asked for root (sudo), not seen")
    );
    assert_eq!(
        describe::elevated(Some("root-shell"), None).as_deref(),
        Some("in a root shell")
    );
    assert_eq!(
        describe::elevated(Some("user:postgres"), Some("sudo")).as_deref(),
        Some("ran as user postgres (sudo)")
    );
    assert_eq!(
        describe::elevated(Some("root"), None).as_deref(),
        Some("ran as root")
    );
    assert_eq!(describe::elevated(None, Some("sudo")), None);
    assert_eq!(describe::elevated(Some("user:"), None), None);
    assert_eq!(
        describe::typed_by(&["local".into(), "ssh".into(), "shared:alice".into()]).as_deref(),
        Some("this computer, a connection over SSH, the account alice")
    );

    let dir = temp_dir("details");
    let mut h = host(true);
    let mut svc = Service::new(&dir);
    let _ = svc.handle(&mut h, "guest.activate", &activation());
    send(
        &mut svc,
        &mut h,
        vec![
            begin(21, 3, "sudo systemctl restart web"),
            elevated(21, "root"),
            end(21, 3, EndState::Finished, Some(0)),
        ],
    );
    let id = svc.last_row_id().expect("a record was written");
    let text = svc.details_text(&id);
    for want in [
        "Command: sudo systemctl restart web",
        "Rights: ran as root (sudo)",
        "Account: me",
        "Typed by: this computer",
        "Window title: dev box",
        "Tab title: make",
        "Host: web1",
        "Command number in its pane: 4",
    ] {
        assert!(text.contains(want), "{want:?} in\n{text}");
    }
    // A command asked for root, nothing was seen.
    send(
        &mut svc,
        &mut h,
        vec![
            begin(22, 3, "sudo ls"),
            elevated(22, "requested"),
            end(22, 3, EndState::Superseded, None),
        ],
    );
    let id = svc.last_row_id().unwrap();
    let text = svc.details_text(&id);
    assert!(
        text.contains("Rights: asked for root (sudo), not seen"),
        "{text}"
    );
    assert!(
        text.contains("End: It ended without an end mark: the next command started"),
        "{text}"
    );
    svc.quit(&mut h);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_older_host_still_logs_commands() {
    let dir = temp_dir("older");
    let mut h = host(false);
    let mut svc = Service::new(&dir);
    let _ = svc.handle(&mut h, "guest.activate", &activation());
    events(&mut svc, &mut h, &[finished("ls -la")]);
    // Capture events on such a host are not this service's to log.
    send(
        &mut svc,
        &mut h,
        vec![begin(1, 3, "x"), end(1, 3, EndState::Finished, Some(0))],
    );
    svc.quit(&mut h);
    let recs = chain_records(&dir.join("log2"));
    let session = kinds(&recs, "session")[0];
    let run = session.str("run").unwrap();
    assert!(
        crabitty_plugin_audit_log::runinfo::is_run_id(run) && run != RUN,
        "its own run: {run}"
    );
    assert_eq!(session.str("host_kind"), Some("gui"), "from its ui probe");
    assert!(is_null(session, "machine"));
    assert!(kinds(&recs, "begin").is_empty());
    let c = kinds(&recs, "command");
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(c[0].str("command"), Some("ls -la"));
    assert_eq!(c[0].str("host"), Some("web1"));
    assert_eq!(c[0].str("state"), Some("finished"));
    assert!(c[0].list("typed_by").is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

fn ssh(pane: u64, marks: &str) -> crabitty_plugin_rpc::hosts::PaneVia {
    crabitty_plugin_rpc::hosts::PaneVia {
        run: RUN.into(),
        pane,
        alias: "web1".into(),
        env: None,
        target: Some("alice@web1.example:22".into()),
        jump: None,
        group: None,
        marks: marks.into(),
        source: describe::SSH_MANAGER.into(),
    }
}

fn pane_via(svc: &mut Service, h: &mut Host13, args: &[u8]) {
    let r = svc.handle(h, crabitty_plugin_rpc::hosts::names::ON_PANE_VIA, args);
    // Never a failure: the host would take it as "this plugin does not
    // take the event" and send no more.
    assert!(
        matches!(r, crabitty_plugin_rpc::call::Response::Returned(ref b) if b.is_empty()),
        "{r:?}"
    );
}

// Broken, this would show the window's instance not taking the facts of
// an ssh pane it logs (no `remote` record after the `begin`), keeping the
// facts of a session window's pane (the daemon's to log), answering a
// malformed event with a failure (the host would then send no more), a
// host without capture keeping facts it never writes, or Details of such
// a command without what this terminal knows apart from what the host
// said.
#[test]
fn the_window_instance_writes_what_the_terminal_knows_of_an_ssh_pane() {
    let dir = temp_dir("ssh-window");
    let mut h = host(true);
    h.session_panes.push(8);
    let mut svc = Service::new(&dir);
    let _ = svc.handle(&mut h, "guest.activate", &activation());
    pane_via(&mut svc, &mut h, &[0xff, 0x01]);
    assert!(h.inner.called_with("log.write", "pane facts dropped"));
    pane_via(
        &mut svc,
        &mut h,
        &(vec![ssh(3, "injected"), ssh(8, "injected")],).to_bytes(),
    );
    assert_eq!(
        svc.recorder().unwrap().via_count(),
        1,
        "pane 8 is the daemon's"
    );
    send(
        &mut svc,
        &mut h,
        vec![
            begin(11, 3, "uname -a"),
            end(11, 3, EndState::Finished, Some(0)),
        ],
    );
    let id = svc.last_row_id().expect("a record was written");
    let text = svc.details_text(&id);
    for want in [
        "Known to this terminal: Connected with ssh to web1 (alice@web1.example:22) from the SSH Manager. Command marks: sent to the host.",
        "Reported by the host (it can forge these): Host, folder, command, exit status and output.",
        "Host: web1",
    ] {
        assert!(text.contains(want), "{want:?} in\n{text}");
    }
    // A command of a pane without facts: nothing of the kind.
    send(
        &mut svc,
        &mut h,
        vec![begin(12, 4, "ls"), end(12, 4, EndState::Finished, Some(0))],
    );
    let id = svc.last_row_id().unwrap();
    assert!(!svc.details_text(&id).contains("Known to this terminal"));
    events(&mut svc, &mut h, &[Event::PaneClosed(3)]);
    assert_eq!(svc.recorder().unwrap().via_count(), 0);
    svc.quit(&mut h);

    let recs = chain_records(&dir.join("log2"));
    let trail: Vec<(&str, u64)> = recs
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "begin" | "remote" | "command"))
        .map(|r| (r.kind.as_str(), r.u64("pane").unwrap_or(0)))
        .collect();
    assert_eq!(
        trail,
        [
            ("begin", 3),
            ("remote", 3),
            ("command", 3),
            ("begin", 4),
            ("command", 4)
        ]
    );
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    let _ = std::fs::remove_dir_all(&dir);

    // A host that does not say who and where it is writes no `begin`:
    // facts are not kept there.
    let dir = temp_dir("ssh-older");
    let mut h = host(false);
    let mut svc = Service::new(&dir);
    let _ = svc.handle(&mut h, "guest.activate", &activation());
    pane_via(&mut svc, &mut h, &(vec![ssh(3, "plain")],).to_bytes());
    assert_eq!(svc.recorder().unwrap().via_count(), 0);
    svc.quit(&mut h);
    let _ = std::fs::remove_dir_all(&dir);
}
