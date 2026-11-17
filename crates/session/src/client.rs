//! `client`: the in-terminal client (spec 9; owner: WP-TUIC).
//!
//! `hermitty-session client [attach|new] [OPTIONS] [-- ARGV…]`, run by the
//! launcher's `attach` and `new` (spec 8.1). The process the user started
//! is the **guardian** (`hermitty_tui::app::term::guard`): it re-runs this
//! command as its child on the same terminal and restores the terminal if
//! the child dies by a signal. The child connects (local socket or SSH
//! stdio), attaches, and runs the client (`hermitty_tui::app::run`).
//!
//! This module also adapts an attached session (`core::session::
//! SessionLink`) to the client's own link seam (`hermitty_tui::app::
//! ClientLink`): intents from the client's commands, the client's updates
//! from the link's.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use hermitty_core::Waker;
use hermitty_core::layout::PaneId;
use hermitty_core::session::{
    ClientAnswer, IntentId, Presence, SessionInfoView, SessionLink, SessionUpdate,
};
use hermitty_session_proto::ids;
use hermitty_session_proto::intent::{
    Axis as WAxis, Dir, Intent, IntentOutcome, Launch, ParkReason, RestoreHow as WRestoreHow,
    TaskSelector,
};
use hermitty_session_proto::layout::JobStateDoc;
use hermitty_session_proto::msg::{
    Area, AttachParams, ClientKind, ClipboardKind, ConfirmChoice, Role, SessionInfo, SessionTarget,
    Subscription, ViewMode,
};
use hermitty_tui::app::link::{
    Answer, AppPane, Choice, ClientLink, Cmd, Outcome, RestoreHow, Update, ViewCard, ViewFacts,
    ViewJob, ViewLayout, ViewTab,
};
use hermitty_tui::app::{Exit, RunOptions, nested, term};

/// Usage error (spec 8.4).
const EXIT_USAGE: u8 = 2;

/// The client's command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Args {
    /// `new`: create the session.
    new: bool,
    /// `-t NAME`: the session to attach.
    target: Option<String>,
    /// `-s NAME`: the new session's name.
    name: Option<String>,
    /// `-H HOST`: an SSH alias.
    host: Option<String>,
    /// `-r`: read-only.
    read_only: bool,
    /// `--independent`.
    independent: bool,
    /// `--nested`.
    nested: bool,
    /// `attach -d`: detach the session's other clients (not carried by
    /// the attach request yet; a warning).
    detach_others: bool,
    /// `-c DIR`.
    cwd: Option<String>,
    /// `--profile P`.
    profile: Option<String>,
    /// `-- ARGV…`.
    argv: Option<Vec<String>>,
}

fn parse(args: &[OsString]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = args.iter().map(|s| {
        s.to_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("argument is not valid Unicode: {}", s.to_string_lossy()))
    });
    let mut first = true;
    while let Some(arg) = it.next() {
        let arg = arg?;
        let mut value = |name: &str| -> Result<String, String> {
            it.next()
                .ok_or_else(|| format!("{name} needs a value"))?
                .and_then(|v| {
                    if v.is_empty() {
                        Err(format!("{name} needs a value"))
                    } else {
                        Ok(v)
                    }
                })
        };
        match arg.as_str() {
            "attach" | "a" | "at" | "attach-session" if first => {}
            "new" | "new-session" if first => a.new = true,
            "-t" => a.target = Some(value("-t")?),
            "-s" => a.name = Some(value("-s")?),
            "-H" => a.host = Some(value("-H")?),
            "-c" => a.cwd = Some(value("-c")?),
            "--profile" => a.profile = Some(value("--profile")?),
            "-r" => a.read_only = true,
            "--independent" => a.independent = true,
            "--nested" => a.nested = true,
            "-d" if !a.new => a.detach_others = true,
            "-d" => return Err("`new -d` creates a detached session: a control command".into()),
            "--" => {
                let rest: Result<Vec<String>, String> = it.by_ref().collect();
                let rest = rest?;
                if rest.is_empty() {
                    return Err("-- needs a program".into());
                }
                a.argv = Some(rest);
                break;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        first = false;
    }
    if !a.new && (a.name.is_some() || a.cwd.is_some() || a.profile.is_some() || a.argv.is_some()) {
        return Err("-s, -c, --profile and a program are for `new`".into());
    }
    if a.new && a.target.is_some() {
        return Err("-t is for `attach`; name a new session with -s".into());
    }
    if let Some(h) = &a.host {
        hermitty_session_transport::validate_alias(h)
            .map_err(|e| format!("invalid host alias {h:?}: {e:?}"))?;
    }
    Ok(a)
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let a = match parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{}: {e}", hermitty_brand::SESSION_BINARY_NAME);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if std::env::var_os(term::guarded_variable()).is_none() {
        return guardian(args);
    }
    let config = match hermitty_config::load(&hermitty_config::Sources::platform_default(None)) {
        Ok(l) => l.config,
        Err(r) => {
            for d in r.diagnostics.iter().take(3) {
                eprintln!("{}: config: {d}", hermitty_brand::SESSION_BINARY_NAME);
            }
            hermitty_config::Config::default()
        }
    };
    // Spec 8.3: inside a session pane, attaching to another session warns
    // and to the same session is refused (checked once the target is
    // known, in `connect`).
    let inside = std::env::var_os(hermitty_core::env::session_variable());
    let mut warning = match nested::verdict(
        &nested::classify(inside.as_deref(), None, None),
        a.nested || a.new,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{}: {e}", hermitty_brand::SESSION_BINARY_NAME);
            return ExitCode::FAILURE;
        }
    };
    if a.detach_others {
        warning = Some("attach -d: detaching the other clients is not supported yet".into());
    }
    let cfg = config.clone();
    let connect: hermitty_tui::app::run::Connect = Box::new(move |broker, waker| {
        // The askpass endpoint (spec 7.2) needs the plugin host's
        // `service_askpass::AskpassServer`, which this crate does not link
        // yet: until it does, SSH runs in batch mode (no prompts).
        let _ = broker;
        attach(&a, &cfg, waker)
    });
    let exit = hermitty_tui::app::run(
        RunOptions {
            config,
            warning,
            guarded: true,
        },
        connect,
    );
    report(&exit)
}

fn report(exit: &Exit) -> ExitCode {
    if let Some(m) = exit.message() {
        eprintln!("{}: {m}", hermitty_brand::SESSION_BINARY_NAME);
    }
    ExitCode::from(exit.code())
}

/// The guardian: re-runs this command as its child and restores the
/// terminal if the child is killed.
fn guardian(args: &[OsString]) -> ExitCode {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "{}: the terminal client needs a terminal on standard input and output (spec 8.3: use -d or --window)",
            hermitty_brand::SESSION_BINARY_NAME
        );
        return ExitCode::FAILURE;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{}: {e}", hermitty_brand::SESSION_BINARY_NAME);
            return ExitCode::FAILURE;
        }
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("client").args(args);
    match term::guard(cmd) {
        Ok(status) => ExitCode::from(term::passed_on(&status)),
        Err(e) => {
            eprintln!(
                "{}: cannot set up the terminal: {e}",
                hermitty_brand::SESSION_BINARY_NAME
            );
            ExitCode::FAILURE
        }
    }
}

/// A resume token (spec 3.4): names this client's slot across reconnects;
/// not a secret (same-user transports), so std's per-process random keys
/// are enough.
fn resume_token() -> ids::ResumeToken {
    use std::hash::{BuildHasher, Hasher};
    let mut t = [0u8; 16];
    for (i, chunk) in t.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u32(std::process::id());
        h.write_usize(i);
        if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            h.write_u128(d.as_nanos());
        }
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    t
}

/// The session `-t` names in a listing (spec 8.2: exact name, else the
/// unique prefix; none: the most recently attached).
fn resolve(list: &[SessionInfo], target: Option<&str>) -> Option<u64> {
    match target {
        None => list
            .iter()
            .filter(|s| !s.dormant)
            .max_by_key(|s| s.last_attached_ms)
            .map(|s| s.id.0),
        Some(t) => {
            if let Some(s) = list.iter().find(|s| s.name == t) {
                return Some(s.id.0);
            }
            let mut m = list.iter().filter(|s| s.name.starts_with(t));
            match (m.next(), m.next()) {
                (Some(s), None) => Some(s.id.0),
                _ => None,
            }
        }
    }
}

fn attach(
    a: &Args,
    cfg: &hermitty_config::Config,
    waker: Arc<dyn Waker>,
) -> Result<Box<dyn ClientLink>, String> {
    use hermitty_session_client::{AttachKind, AttachRequest, Connection, HelloOptions};
    use hermitty_session_transport as tr;
    let host_cfg = a.host.as_ref().and_then(|h| cfg.session.host.get(h));
    let (transport, endpoint) = match &a.host {
        None => {
            let dirs = hermitty_config::dirs::AppDirs::from_env()
                .ok_or("no home directory to find the session daemon in")?;
            let e = tr::Endpoint::from_env_or(&dirs).map_err(|e| e.to_string())?;
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let t = tr::connect_local(
                &e,
                tr::Autostart::Spawn {
                    session_binary: exe,
                },
            )
            .map_err(|e| e.to_string())?;
            (t, Some(e.path))
        }
        Some(alias) => {
            let target = tr::SshTarget {
                alias: alias.clone(),
                remote_command: host_cfg.and_then(|h| h.remote_command.clone()),
                askpass: None,
                tool: PathBuf::new(),
                extra: Vec::new(),
            };
            (tr::connect_ssh(&target).map_err(|e| e.to_string())?, None)
        }
    };
    let mut conn = Connection::open(
        transport,
        HelloOptions {
            client_kind: ClientKind::Tui,
            features: hermitty_session_proto::features::OFFERED,
            max_frame: hermitty_session_proto::DEFAULT_MAX_FRAME,
            app_version: env!("CARGO_PKG_VERSION").into(),
            resume: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let inside = std::env::var_os(hermitty_core::env::session_variable());
    if inside.is_some() && !a.nested && !a.new {
        let list = conn.list(false).map_err(|e| e.to_string())?;
        let id = resolve(&list, a.target.as_deref());
        nested::verdict(
            &nested::classify(inside.as_deref(), endpoint.as_deref(), id),
            false,
        )?;
    }
    let read_only = a.read_only || host_cfg.is_some_and(|h| h.read_only);
    let (cols, rows) = term::size().unwrap_or((80, 24));
    let params = AttachParams {
        role: if read_only {
            Role::ReadOnly
        } else {
            Role::ReadWrite
        },
        view: if a.independent {
            ViewMode::Independent
        } else {
            ViewMode::Follow
        },
        // The status line takes a row; the client reports its exact area
        // with its first frame.
        area: Area {
            cols,
            rows: rows.saturating_sub(1).max(1),
        },
        cell_px: (0, 0),
        subscribe: match cfg.session.subscribe {
            hermitty_config::remote::Subscribe::All => Subscription::All,
            hermitty_config::remote::Subscribe::Visible => Subscription::Visible,
        },
        presence: hermitty_session_proto::msg::Presence {
            focused: true,
            ..Default::default()
        },
        resume_token: resume_token(),
        resume: None,
    };
    let kind = if a.new {
        AttachKind::New {
            name: a.name.clone(),
            launch: Launch {
                profile: a.profile.clone(),
                cwd: a.cwd.clone(),
                argv: a.argv.clone(),
            },
            size: None,
        }
    } else {
        AttachKind::Existing(match &a.target {
            Some(t) => SessionTarget::Name(t.clone()),
            None => SessionTarget::MostRecent,
        })
    };
    let session = conn
        .attach(AttachRequest { kind, params }, waker)
        .map_err(|e| e.to_string())?;
    Ok(Box::new(Bridge(Box::new(session))))
}

// ---------------------------------------------------------------- adapter

/// An attached session as the client's link.
struct Bridge(Box<dyn SessionLink>);

fn wp(p: PaneId) -> ids::PaneId {
    ids::PaneId(p.0)
}

fn wt(t: hermitty_core::layout::TabId) -> ids::TabId {
    ids::TabId(t.0)
}

fn dir(d: hermitty_core::layout::Direction) -> Dir {
    use hermitty_core::layout::Direction as D;
    match d {
        D::Left => Dir::Left,
        D::Right => Dir::Right,
        D::Up => Dir::Up,
        D::Down => Dir::Down,
    }
}

/// The protocol's intent for a client command (this process's ids, which
/// the link maps to wire ids).
fn intent(c: Cmd) -> Intent {
    use hermitty_core::layout::Axis;
    match c {
        Cmd::NewTab => Intent::NewTab(Launch::default()),
        Cmd::CloseTab { tab, confirmed } => Intent::CloseTab {
            tab: wt(tab),
            confirmed,
        },
        Cmd::GotoTab { tab } => Intent::GotoTab { tab: wt(tab) },
        Cmd::MoveTab { tab, index } => Intent::MoveTab {
            tab: wt(tab),
            index,
        },
        Cmd::RenameTab { tab, name } => Intent::RenameTab { tab: wt(tab), name },
        Cmd::DuplicateTab { tab } => Intent::DuplicateTab { tab: wt(tab) },
        Cmd::Split { pane, axis } => Intent::Split {
            pane: wp(pane),
            axis: match axis {
                Axis::Horizontal => WAxis::Horizontal,
                Axis::Vertical => WAxis::Vertical,
            },
            launch: Launch::default(),
        },
        Cmd::ClosePane { pane, confirmed } => Intent::ClosePane {
            pane: wp(pane),
            confirmed,
        },
        Cmd::FocusPane { pane } => Intent::FocusPane { pane: wp(pane) },
        Cmd::FocusDirection { dir: d } => Intent::FocusDirection { dir: dir(d) },
        Cmd::CyclePane { forward } => Intent::CyclePane { forward },
        Cmd::ResizePane { dir: d } => Intent::ResizePane { dir: dir(d) },
        Cmd::DragDivider { tab, path, pos } => Intent::DragDivider {
            tab: wt(tab),
            path,
            pos,
        },
        Cmd::Equalize { tab } => Intent::Equalize { tab: wt(tab) },
        Cmd::ToggleZoom { tab } => Intent::ToggleZoom { tab: wt(tab) },
        Cmd::Park { pane } => Intent::Park {
            pane: wp(pane),
            reason: ParkReason::User,
        },
        Cmd::RestoreParked { pane, how } => Intent::RestoreParked {
            selector: TaskSelector::Pane(wp(pane)),
            how: match how {
                RestoreHow::Replace => WRestoreHow::Replace,
                RestoreHow::Split => WRestoreHow::Split,
                RestoreHow::Tab => WRestoreHow::Tab,
            },
        },
        Cmd::DismissParked { pane } => Intent::DismissParked { pane: wp(pane) },
        Cmd::ToggleTraySeen => Intent::ToggleTraySeen,
        Cmd::Job {
            pane,
            number,
            background,
        } => Intent::Job {
            pane: wp(pane),
            number,
            background,
        },
        Cmd::RenameSession { name } => Intent::RenameSession { name },
        Cmd::SetMonitor {
            pane,
            activity,
            silence_s,
        } => Intent::SetMonitor {
            pane: wp(pane),
            activity,
            silence_s,
        },
    }
}

/// The client's update for a link update (`None`: not the client's
/// business: events, plugin channels).
fn update(u: SessionUpdate) -> Option<Update> {
    Some(match u {
        SessionUpdate::Layout(v) => {
            let l = &v.layout;
            let layout = ViewLayout {
                name: String::new(),
                tabs: l
                    .tabs()
                    .iter()
                    .map(|t| ViewTab {
                        id: t.id(),
                        name: t.name().map(str::to_owned),
                        tree: t.tree().clone(),
                        bell: t.bell(),
                        activity: t.activity(),
                    })
                    .collect(),
                active: l.active_index(),
                tray: l
                    .tray()
                    .iter()
                    .map(|c| ViewCard {
                        pane: c.pane(),
                        from_tab: c.from_tab(),
                        parked_ms: c.parked_ms(),
                        started_ms: c.started_ms(),
                        state: c.task_state(),
                        bell: c.bell(),
                        activity: c.activity(),
                        unseen: c.unseen(),
                        title: c.title().to_owned(),
                    })
                    .collect(),
            };
            let facts = v
                .facts
                .iter()
                .map(|(p, f)| {
                    (
                        *p,
                        ViewFacts {
                            program: f.program.clone(),
                            exited: f.exited.as_ref().map(|e| (e.code, e.signal)),
                            monitor_activity: f.monitor_activity,
                            monitor_silence_s: f.monitor_silence_s,
                        },
                    )
                })
                .collect();
            Update::Layout {
                layout,
                facts,
                daemon_now_ms: v.daemon_now_ms,
                received: v.received,
            }
        }
        SessionUpdate::PaneAdded { pane, handle } => Update::PaneAdded {
            pane,
            handle: handle as Box<dyn AppPane>,
        },
        SessionUpdate::PaneGone { pane, .. } => Update::PaneGone { pane },
        SessionUpdate::Size { cols, rows, .. } => Update::Size { cols, rows },
        SessionUpdate::Meta { pane, meta } => Update::Meta {
            pane,
            jobs: meta
                .jobs
                .iter()
                .map(|j| ViewJob {
                    number: j.number,
                    running: j.state == JobStateDoc::Running,
                    stopped: j.state == JobStateDoc::Stopped,
                    command: j.command.clone(),
                })
                .collect(),
        },
        SessionUpdate::TrayPreview { pane, lines } => Update::TrayPreview { pane, lines },
        SessionUpdate::IntentResult { id, outcome } => Update::IntentResult {
            id,
            outcome: match outcome {
                IntentOutcome::Applied { .. } => Outcome::Applied,
                IntentOutcome::NeedsConfirm(t) => Outcome::NeedsConfirm(t),
                IntentOutcome::Stale => Outcome::Stale,
                IntentOutcome::Forbidden => Outcome::Forbidden,
                IntentOutcome::Limited => Outcome::Limited,
                IntentOutcome::Failed(m) => Outcome::Failed(m),
            },
        },
        SessionUpdate::Notify(n) => Update::Notify {
            title: n.title,
            body: n.body,
        },
        SessionUpdate::ClipboardWrite { pane, kind, data } => Update::ClipboardWrite {
            pane,
            primary: kind == ClipboardKind::Primary,
            data,
        },
        SessionUpdate::ClipboardRead { id, pane, .. } => Update::ClipboardRead { id, pane },
        SessionUpdate::Confirm(p) => Update::Confirm {
            id: p.id,
            title: p.title,
            detail: p.detail,
            always: p.always,
        },
        SessionUpdate::Connection(s) => Update::Connection(s),
        SessionUpdate::Event(_)
        | SessionUpdate::ChannelOpened(_)
        | SessionUpdate::ChannelData { .. }
        | SessionUpdate::ChannelClosed { .. } => return None,
    })
}

impl ClientLink for Bridge {
    fn info(&self) -> SessionInfoView {
        self.0.info()
    }

    fn send(&self, c: Cmd) -> IntentId {
        self.0.send_intent(intent(c))
    }

    fn take_updates(&self) -> Vec<Update> {
        self.0
            .take_updates()
            .into_iter()
            .filter_map(update)
            .collect()
    }

    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.0.report_area(cols, rows, cell_px);
    }

    fn presence(&self, p: Presence) {
        self.0.presence(p);
    }

    fn answer(&self, a: Answer) {
        self.0.answer(match a {
            Answer::Clipboard { id, data } => ClientAnswer::Clipboard { id, data },
            Answer::Confirm { id, choice } => ClientAnswer::Confirm {
                id,
                choice: match choice {
                    Choice::Accept => ConfirmChoice::Accept,
                    Choice::AcceptAlways => ConfirmChoice::AcceptAlways,
                    Choice::Decline => ConfirmChoice::Decline,
                },
            },
        });
    }

    fn detach(&self) {
        self.0.detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_core::layout::{Axis, Direction, TabId};
    use hermitty_core::session::{ChannelId, ConnectionState, LayoutView};
    use hermitty_core::session_layout::SessionLayout;
    use std::sync::Mutex;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn arguments() {
        assert_eq!(parse(&os(&[])).unwrap(), Args::default());
        let a = parse(&os(&[
            "attach",
            "-t",
            "work",
            "-H",
            "box",
            "-r",
            "--independent",
        ]))
        .unwrap();
        assert_eq!(a.target.as_deref(), Some("work"));
        assert_eq!(a.host.as_deref(), Some("box"));
        assert!(a.read_only && a.independent && !a.new);
        for alias in ["a", "at", "attach-session"] {
            assert!(parse(&os(&[alias])).is_ok());
        }
        let n = parse(&os(&["new", "-s", "x", "-c", "/tmp", "--", "top", "-d"])).unwrap();
        assert!(n.new);
        assert_eq!(n.argv, Some(vec!["top".into(), "-d".into()]));
        assert!(
            parse(&os(&["new-session", "--profile", "p", "--nested"]))
                .unwrap()
                .nested
        );
        for bad in [
            &["-t"][..],
            &["-t", ""],
            &["--bogus"],
            &["attach", "-s", "x"],
            &["new", "-t", "x"],
            &["-H", "-oProxyCommand=x"],
            &["-H", "a b"],
            &["new", "--"],
            &["new", "-d"],
            &["-t", "x", "attach"],
        ] {
            assert!(parse(&os(bad)).is_err(), "{bad:?}");
        }
    }

    fn info(name: &str, id: u64, last: u64, dormant: bool) -> SessionInfo {
        SessionInfo {
            id: ids::SessionId(id),
            name: name.into(),
            tabs: 1,
            panes: 1,
            cols: 80,
            rows: 24,
            policy: hermitty_session_proto::intent::SizePolicy::Smallest,
            clients: 0,
            created_ms: 0,
            last_attached_ms: Some(last),
            dormant,
            tmux: false,
        }
    }

    #[test]
    fn targets_resolve_as_spec_8_2_says() {
        let l = vec![
            info("work", 1, 10, false),
            info("workshop", 2, 30, false),
            info("play", 3, 20, false),
            info("old", 4, 99, true),
        ];
        assert_eq!(resolve(&l, Some("work")), Some(1), "exact wins");
        assert_eq!(resolve(&l, Some("pl")), Some(3), "unique prefix");
        assert_eq!(resolve(&l, Some("wor")), None, "ambiguous");
        assert_eq!(resolve(&l, None), Some(2), "most recent live");
    }

    #[test]
    fn every_command_maps_to_its_intent() {
        let p = PaneId(5);
        let t = TabId(6);
        let cases = vec![
            (Cmd::NewTab, Intent::NewTab(Launch::default())),
            (
                Cmd::Split {
                    pane: p,
                    axis: Axis::Horizontal,
                },
                Intent::Split {
                    pane: ids::PaneId(5),
                    axis: WAxis::Horizontal,
                    launch: Launch::default(),
                },
            ),
            (
                Cmd::FocusDirection { dir: Direction::Up },
                Intent::FocusDirection { dir: Dir::Up },
            ),
            (
                Cmd::RestoreParked {
                    pane: p,
                    how: RestoreHow::Tab,
                },
                Intent::RestoreParked {
                    selector: TaskSelector::Pane(ids::PaneId(5)),
                    how: WRestoreHow::Tab,
                },
            ),
            (
                Cmd::Park { pane: p },
                Intent::Park {
                    pane: ids::PaneId(5),
                    reason: ParkReason::User,
                },
            ),
            (
                Cmd::CloseTab {
                    tab: t,
                    confirmed: true,
                },
                Intent::CloseTab {
                    tab: ids::TabId(6),
                    confirmed: true,
                },
            ),
            (
                Cmd::DragDivider {
                    tab: t,
                    path: vec![true],
                    pos: 9,
                },
                Intent::DragDivider {
                    tab: ids::TabId(6),
                    path: vec![true],
                    pos: 9,
                },
            ),
        ];
        for (c, want) in cases {
            assert_eq!(intent(c), want);
        }
    }

    #[derive(Default)]
    struct Rec {
        intents: Vec<Intent>,
        updates: Vec<SessionUpdate>,
        answers: Vec<ClientAnswer>,
        detached: bool,
    }

    struct FakeSession(Arc<Mutex<Rec>>);

    impl SessionLink for FakeSession {
        fn info(&self) -> SessionInfoView {
            SessionInfoView {
                name: "s".into(),
                host: "h".into(),
                alias: None,
                role: Role::ReadWrite,
                view: ViewMode::Follow,
                state: ConnectionState::Connecting,
                tmux: false,
            }
        }
        fn send_intent(&self, i: Intent) -> IntentId {
            let mut r = self.0.lock().unwrap();
            r.intents.push(i);
            IntentId(r.intents.len() as u64)
        }
        fn take_updates(&self) -> Vec<SessionUpdate> {
            std::mem::take(&mut self.0.lock().unwrap().updates)
        }
        fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
        fn presence(&self, _: Presence) {}
        fn answer(&self, a: ClientAnswer) {
            self.0.lock().unwrap().answers.push(a);
        }
        fn set_view(&self, _: ViewMode) {}
        fn open_channel(&self, _: &str, _: &str) -> Result<ChannelId, String> {
            Err("no".into())
        }
        fn channel_send(&self, _: ChannelId, _: Vec<u8>) {}
        fn detach(&self) {
            self.0.lock().unwrap().detached = true;
        }
    }

    #[test]
    fn the_bridge_maps_updates_answers_and_detach() {
        let rec = Arc::new(Mutex::new(Rec::default()));
        let b = Bridge(Box::new(FakeSession(rec.clone())));
        assert_eq!(b.send(Cmd::ToggleTraySeen), IntentId(1));
        {
            let mut r = rec.lock().unwrap();
            r.updates.push(SessionUpdate::Layout(Box::new(LayoutView {
                layout: SessionLayout::new(PaneId(1), TabId(2)),
                rev: 1,
                facts: Vec::new(),
                daemon_now_ms: 5,
                received: std::time::Instant::now(),
            })));
            r.updates.push(SessionUpdate::Event("{}".into()));
            r.updates.push(SessionUpdate::IntentResult {
                id: IntentId(1),
                outcome: IntentOutcome::NeedsConfirm("sure?".into()),
            });
            r.updates.push(SessionUpdate::ClipboardWrite {
                pane: PaneId(1),
                kind: ClipboardKind::Primary,
                data: b"x".to_vec(),
            });
        }
        let u = b.take_updates();
        assert_eq!(u.len(), 3, "events are not the client's");
        match &u[0] {
            Update::Layout {
                layout,
                daemon_now_ms,
                ..
            } => {
                assert_eq!(layout.tabs.len(), 1);
                assert_eq!(layout.tabs[0].id, TabId(2));
                assert_eq!(layout.focused(), Some(PaneId(1)));
                assert_eq!(*daemon_now_ms, 5);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            &u[1],
            Update::IntentResult { outcome: Outcome::NeedsConfirm(t), .. } if t == "sure?"
        ));
        assert!(matches!(
            &u[2],
            Update::ClipboardWrite { primary: true, .. }
        ));
        b.answer(Answer::Confirm {
            id: 3,
            choice: Choice::AcceptAlways,
        });
        b.detach();
        let r = rec.lock().unwrap();
        assert_eq!(r.intents, vec![Intent::ToggleTraySeen]);
        assert_eq!(
            r.answers,
            vec![ClientAnswer::Confirm {
                id: 3,
                choice: ConfirmChoice::AcceptAlways
            }]
        );
        assert!(r.detached);
    }

    #[test]
    fn resume_tokens_differ() {
        assert_ne!(resume_token(), resume_token());
    }
}
