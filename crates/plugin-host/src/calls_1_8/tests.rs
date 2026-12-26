//! Tests of the API 1.8 host calls on a context over panes made here. The
//! reading of a repository is replaced by a function of the test
//! ([`GitCalls::with`]), so nothing here needs git or a repository; what
//! the reading crate finds is built by hand for the mapping's own test.

use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use crabitty_core::layout::{TabId, WindowId};
use crabitty_core::plugins::{PaneAccess, PaneAccessError, PaneSnapshot, PluginRequest};
use crabitty_gitread::find::Repo;
use crabitty_plugin_api::Manifest;
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::hosts::Placement;

use super::*;
use crate::bindings::plugin::crabitty::plugin::ui3::Host as _;
use crate::bridge::HostMode;
use crate::caps::GrantSet;
use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue};
use crate::hostloop::{HostMsg, StatusLook};
use crate::pluginlog::PluginLog;
use crate::runtime::Limits as RunLimits;
use crate::seams::CapabilityLog;

const ME: &str = "dev.example.repos";
const GIT: &[&str] = &["process.spawn:git", "terminal.info"];

/// Panes with one folder each: 1 is here, 2 has none, 3 is elsewhere.
struct Panes;

impl PaneAccess for Panes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        (1..=3)
            .map(|n| PaneSnapshot {
                pane: PaneId(n),
                tab: TabId(1),
                window: WindowId(1),
                title: String::new(),
                // What a plugin sees says nothing about the computer.
                cwd: Some("/work/project".into()),
                foreground: None,
                profile: None,
                rows: 24,
                cols: 80,
                focused: n == 1,
                integrated: true,
            })
            .collect()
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
    fn pane_folder(&self, pane: PaneId) -> Option<PaneFolder> {
        match pane.0 {
            1 => Some(PaneFolder::Here("/work/project".into())),
            2 => Some(PaneFolder::Unknown),
            3 => Some(PaneFolder::Elsewhere),
            _ => None,
        }
    }
}

/// Uses and refusals, as `capability target` (a refusal starts with `!`).
#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl CapabilityLog for Log {
    fn record(&self, _: &str, capability: &str, target: &str) {
        lock(&self.0).push(format!("{capability} {target}"));
    }
    fn denied(&self, _: &str, capability: &str, target: &str) {
        lock(&self.0).push(format!("!{capability} {target}"));
    }
}

struct Fx {
    ctx: PluginCtx,
    env: Arc<HostEnv>,
    log: Arc<Log>,
    rx: Receiver<HostMsg>,
}

fn fx(trust: TrustLevel, caps: &[&str], mode: HostMode, git: GitCalls) -> Fx {
    static N: AtomicU64 = AtomicU64::new(0);
    let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
    let text = format!(
        "manifest = 1\nid = \"{ME}\"\nname = \"R\"\nversion = \"1.0.0\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"service\"\ncapabilities = [{}]\n\
         [entry]\nlinux = \"bin/repos\"\nmacos = \"bin/repos\"\nwindows = \"bin/repos.exe\"\n\
         [[status]]\nid = \"branch\"\ntitle = \"Branch\"\n",
        list.join(",")
    );
    let m = Arc::new(Manifest::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}")));
    let b = std::env::temp_dir().join(format!(
        "plugin-calls-1-8-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let (tx, rx) = channel();
    let log = Arc::new(Log::default());
    let mut env = HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(Panes),
        HostServices {
            capability_log: log.clone(),
            ..HostServices::default()
        },
        tx,
        Layout {
            data: b.join("data"),
            state: b.join("state"),
            cache: b.join("cache"),
            config: b.join("config"),
            bundled: None,
        },
    );
    env.mode = mode;
    let env = Arc::new(env);
    let grants = Arc::new(GrantSet::compute(&m, trust, &m.capabilities));
    let mut shared = PluginShared::new(
        m.clone(),
        trust,
        grants,
        Arc::new(PluginLog::default()),
        RunLimits::default(),
        1,
        env.clone(),
    );
    shared.git = git;
    let program = crate::indexio::entry_file(Path::new(ENTRY_DIR), &m).unwrap();
    shared.program.set(program).unwrap();
    Fx {
        ctx: PluginCtx::new(Arc::new(shared)),
        env,
        log,
        rx,
    }
}

/// Where the plugin is installed (nothing is there).
const ENTRY_DIR: &str = "/opt/plugins/repos";

/// The path the host finds for the plugin's own program.
fn own_path() -> String {
    let file = if cfg!(windows) {
        "bin/repos.exe"
    } else {
        "bin/repos"
    };
    Path::new(ENTRY_DIR).join(file).to_str().unwrap().to_owned()
}

/// A reader that must not be asked.
fn never() -> GitCalls {
    GitCalls::with(Arc::new(|_: &GitPlaces, f: &Path| {
        panic!("{} was read", f.display())
    }))
}

fn seen(head: Head, status: Option<Status>, why_not: Option<&'static str>) -> Seen {
    Seen {
        root: "/work/project".into(),
        head,
        started: status.is_some(),
        status,
        why_not,
    }
}

// --------------------------------------------------------------- own program

/// Broken, a plugin could name what runs outside its box, the path would
/// not be the one the service runs from, the window could not tell it from
/// a program found on the `PATH` (and would send it to another computer),
/// or a plugin that does not come with the terminal could use the call.
#[test]
fn the_own_program_is_the_hosts_choice() {
    let caps = &["pane.open:repos"];
    let mut f = fx(TrustLevel::Bundled, caps, HostMode::Gui, never());
    let env = f.env.clone();
    let window = std::thread::spawn(move || {
        for _ in 0..5_000 {
            for r in env.requests.take() {
                if let PluginRequest::OpenPane { token, .. } = &r {
                    let tx = lock(&env.open_replies).remove(token).unwrap();
                    tx.send(Ok(42)).unwrap();
                    return Some(r);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    });
    let args: ro::OpenOwnProgramArgs = (
        vec!["screen".into(), "--at".into(), "/work".into()],
        None,
        Placement::SplitDown,
        Some(7),
    );
    let Some(Response::Returned(b)) =
        dispatch(&mut f.ctx, ro::names::OPEN_OWN_PROGRAM, &args.to_bytes())
    else {
        panic!("not served")
    };
    assert_eq!(ro::OpenOwnProgramResult::from_bytes(&b), Ok(Ok(42)));
    let asked = window.join().unwrap().expect("the window was asked");
    let PluginRequest::OpenPane {
        profile,
        argv,
        cwd,
        window,
        placement,
        own,
        ..
    } = asked
    else {
        unreachable!()
    };
    assert_eq!(
        argv,
        Some(vec![
            own_path(),
            "screen".into(),
            "--at".into(),
            "/work".into()
        ])
    );
    assert!(
        own,
        "the window must know that it is a path of this computer"
    );
    assert_eq!((profile, cwd), (None, None));
    assert_eq!((window, placement), (Some(WindowId(7)), 2));
    assert_eq!(*lock(&f.log.0), [format!("pane.open {}", own_path())]);
    assert!(lock(&f.ctx.shared.owned_panes).contains(&42));
}

/// Broken, one of the call's refusals would let the request through.
#[test]
fn the_own_program_is_refused_where_it_must_be() {
    let caps: &[&str] = &["pane.open:repos"];
    let tab = terminal::Placement::NewTab;
    for trust in [
        TrustLevel::Trusted,
        TrustLevel::Signed,
        TrustLevel::Unsigned,
    ] {
        let mut f = fx(trust, caps, HostMode::Gui, never());
        assert!(
            matches!(
                f.ctx.open_own_program(vec![], None, tab, None),
                Err(Error::Denied(_))
            ),
            "{trust:?}"
        );
        assert!(f.env.requests.take().is_empty());
    }
    // Without the program on `pane.open:`.
    let mut f = fx(
        TrustLevel::Bundled,
        &["pane.open:ssh"],
        HostMode::Gui,
        never(),
    );
    assert!(matches!(
        f.ctx.open_own_program(vec![], None, tab, None),
        Err(Error::Denied(m)) if m.starts_with("pane.open:repos")
    ));
    let mut f = fx(TrustLevel::Bundled, caps, HostMode::Headless, never());
    assert!(matches!(
        f.ctx.open_own_program(vec![], None, tab, None),
        Err(Error::Unsupported(_))
    ));
    let mut f = fx(TrustLevel::Bundled, caps, HostMode::Gui, never());
    for args in [
        vec!["a\0b".to_owned()],
        vec!["x".repeat(4097)],
        vec![String::new(); 256],
    ] {
        assert!(matches!(
            f.ctx.open_own_program(args, None, tab, None),
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(
        f.ctx
            .open_own_program(vec![], Some("relative".into()), tab, None),
        Err(Error::Invalid(_))
    ));
    assert!(f.env.requests.take().is_empty(), "nothing was asked for");
    assert!(lock(&f.log.0).is_empty(), "nothing was used");
}

// ---------------------------------------------------- a pane's repository

/// Broken, git would be run in a folder of another computer that happens
/// to have the same path, a pane that is gone would read as "no
/// repository", or a plugin without both capabilities would get an answer.
#[test]
fn only_a_folder_of_this_computer_is_read() {
    let mut f = fx(TrustLevel::Bundled, GIT, HostMode::Gui, never());
    assert!(matches!(f.ctx.repository_of_pane(9), Err(Error::Gone)));
    assert!(matches!(
        f.ctx.repository_of_pane(2),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        f.ctx.repository_of_pane(3),
        Err(Error::Unsupported(_))
    ));
    assert!(
        !lock(&f.log.0).iter().any(|l| l.starts_with("process")),
        "git was not used"
    );
    for (caps, want) in [
        (&["process.spawn:git"][..], "terminal.info"),
        (&["terminal.info"][..], "process.spawn:git"),
        (
            &["terminal.info", "process.spawn:ssh"][..],
            "process.spawn:git",
        ),
    ] {
        let mut f = fx(TrustLevel::Bundled, caps, HostMode::Gui, never());
        assert!(
            matches!(f.ctx.repository_of_pane(1), Err(Error::Denied(m)) if m == want),
            "{caps:?}"
        );
    }
    // Never at the trust levels that may start no program at all.
    let mut f = fx(TrustLevel::Unsigned, GIT, HostMode::Gui, never());
    assert!(matches!(f.ctx.repository_of_pane(1), Err(Error::Denied(_))));
    let mut f = fx(TrustLevel::Bundled, GIT, HostMode::Headless, never());
    assert!(matches!(
        f.ctx.repository_of_pane(1),
        Err(Error::Unsupported(_))
    ));
}

/// Broken, the folder read would not be the pane's, "no repository" would
/// be an error the plugin cannot tell from a failure, or the facts would
/// not reach the plugin.
#[test]
fn the_facts_reach_a_service() {
    let folders: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let (kept, n) = (folders.clone(), AtomicUsize::new(0));
    let read = move |p: &GitPlaces, f: &Path| {
        lock(&kept).push(f.to_path_buf());
        assert!(p.empty.ends_with("git-no-hooks"));
        // The first time in a repository, then in none.
        (n.fetch_add(1, Ordering::Relaxed) == 0).then(|| {
            seen(
                Head::Branch("main".into()),
                Some(Status {
                    branch: Some("main".into()),
                    follows: Some("origin/main".into()),
                    ahead_behind: Some((1, 2)),
                    staged: 3,
                    changed: 4,
                    untracked: 5,
                    conflicts: 6,
                    stashes: 7,
                    ..Status::default()
                }),
                None,
            )
        })
    };
    let f = fx(
        TrustLevel::Bundled,
        GIT,
        HostMode::Gui,
        GitCalls::with(Arc::new(read)),
    );
    // Through the chain of every step's dispatcher, as a service calls.
    let calls = crate::service_calls::ServiceHostCalls::new(f.ctx.shared.clone());
    let ask = || {
        use crate::service::HostCalls as _;
        let Some(Response::Returned(b)) =
            calls.call(ME, ro::names::PANE_STATE, &(1u64,).to_bytes())
        else {
            panic!("not served")
        };
        ro::PaneStateResult::from_bytes(&b).unwrap()
    };
    assert_eq!(
        ask(),
        Ok(Some(ro::RepositoryState {
            root: "/work/project".into(),
            branch: Some("main".into()),
            commit: None,
            follows: Some("origin/main".into()),
            ahead: Some(1),
            behind: Some(2),
            staged: 3,
            changed: 4,
            untracked: 5,
            conflicts: 6,
            stashes: 7,
            state_read: true,
            why_not: None,
        }))
    );
    assert_eq!(ask(), Ok(None), "in no repository");
    assert_eq!(*lock(&folders), vec![PathBuf::from("/work/project"); 2]);
    assert_eq!(
        *lock(&f.log.0),
        [
            "terminal.info 1",
            "process.spawn git",
            // In no repository: no git was started.
            "terminal.info 1",
        ]
    );
}

/// Broken, a plugin could have git run many times at once, or as often as
/// it likes; or a call that ended would keep the next one out for good.
#[test]
fn one_at_a_time_and_four_a_second() {
    let (enter_tx, enter_rx) = channel::<()>();
    let (go_tx, go_rx) = channel::<()>();
    let (enter_tx, go_rx) = (Mutex::new(enter_tx), Mutex::new(go_rx));
    let read = move |_: &GitPlaces, _: &Path| {
        let _ = lock(&enter_tx).send(());
        let _ = lock(&go_rx).recv_timeout(Duration::from_secs(10));
        None
    };
    let mut f = fx(
        TrustLevel::Bundled,
        GIT,
        HostMode::Gui,
        GitCalls::with(Arc::new(read)),
    );
    let shared = f.ctx.shared.clone();
    let first = std::thread::spawn(move || PluginCtx::new(shared).repository_of_pane(1).is_ok());
    enter_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // The second while the first runs.
    assert!(matches!(f.ctx.repository_of_pane(1), Err(Error::Limited)));
    go_tx.send(()).unwrap();
    assert!(first.join().unwrap());
    go_tx.send(()).unwrap();
    assert!(matches!(f.ctx.repository_of_pane(1), Ok(None)), "let in");
    // This second's calls used up.
    for _ in 0..CALLS_PER_SECOND {
        let _ = lock(&f.ctx.shared.git.rate).allow();
    }
    assert!(matches!(f.ctx.repository_of_pane(1), Err(Error::Limited)));
}

/// Broken, a plugin would be told "nothing changed" when git was not
/// asked, a reason would be another one, or a hostile name from the
/// repository would reach the plugin with control characters or whole.
#[test]
fn what_was_not_read_says_why_and_names_are_cleaned() {
    let repo = || Repo {
        root: "/work/project".into(),
        git_dir: "/work/project/.git".into(),
        common_dir: "/work/project/.git".into(),
        linked: false,
    };
    let state = |judgement, error| FolderState {
        repo: repo(),
        head: Head::Branch("main".into()),
        judgement,
        status: None,
        error,
    };
    let not_plain = || Judgement::NotPlain {
        keys: vec!["filter.f.clean".into()],
    };
    // Whether git was started is what the capability log is told.
    for (error, started) in [
        (RunError::NotPlain(vec![]), false),
        (RunError::Start("no such file".into()), false),
        (RunError::TimedOut, true),
        (RunError::TooMuch, true),
        (RunError::Parse("x"), true),
    ] {
        let s = seen_of(state(Judgement::Plain, Some(error.clone())));
        assert_eq!(s.started, started, "{error:?}");
    }
    assert!(!seen_of(state(not_plain(), None)).started);
    for (s, want) in [
        (state(not_plain(), None), ro::why_not::SETTINGS),
        (
            state(Judgement::Plain, Some(RunError::NotPlain(vec![]))),
            ro::why_not::SETTINGS,
        ),
        (
            state(Judgement::Plain, Some(RunError::TimedOut)),
            ro::why_not::TIMED_OUT,
        ),
        (
            state(Judgement::Plain, Some(RunError::TooMuch)),
            ro::why_not::FAILED,
        ),
        (
            state(
                Judgement::Plain,
                Some(RunError::Failed {
                    code: Some(128),
                    said: "SECRET".into(),
                }),
            ),
            ro::why_not::FAILED,
        ),
        (state(Judgement::Plain, None), ro::why_not::FAILED),
    ] {
        let r = record_of(seen_of(s));
        assert_eq!(
            r,
            ro::RepositoryState {
                root: "/work/project".into(),
                branch: Some("main".into()),
                why_not: Some(want.into()),
                ..ro::RepositoryState::default()
            }
        );
    }
    // Read: no reason, whatever else the answer holds.
    let r = record_of(seen_of(FolderState {
        status: Some(Status {
            branch: Some("main".into()),
            ..Status::default()
        }),
        ..state(Judgement::Plain, None)
    }));
    assert!(r.state_read && r.why_not.is_none());
    assert!(
        seen_of(FolderState {
            status: Some(Status::default()),
            ..state(Judgement::Plain, None)
        })
        .started
    );
    assert_eq!((r.ahead, r.behind), (None, None));

    let oid = "0123456789abcdef0123456789abcdef01234567";
    let r = record_of(seen(Head::Detached(oid.into()), None, Some("failed")));
    assert_eq!(
        (r.branch, r.commit.as_deref()),
        (None, Some("0123456789ab"))
    );
    let r = record_of(seen(
        Head::Detached(oid.into()),
        Some(Status {
            oid: Some(oid.into()),
            ..Status::default()
        }),
        None,
    ));
    assert_eq!(r.commit.as_deref(), Some("0123456789ab"));
    // On a branch the commit is left out; a `HEAD` that is no commit too.
    let r = record_of(seen(
        Head::Branch("b".into()),
        Some(Status {
            oid: Some(oid.into()),
            branch: Some("b".into()),
            ..Status::default()
        }),
        None,
    ));
    assert_eq!(r.commit, None);
    let r = record_of(seen(
        Head::Detached("not a commit \u{1b}[2J".into()),
        None,
        None,
    ));
    assert_eq!(r.commit, None);

    let long = format!("a\u{1b}]0;x\u{7}\u{202e}{}", "b".repeat(5000));
    let r = record_of(seen(Head::Branch(long), None, Some("failed")));
    let b = r.branch.unwrap();
    assert_eq!(b.chars().count(), MAX_BRANCH);
    assert!(!b.chars().any(|c| c.is_control() || c == '\u{202e}'));
    let r = record_of(seen(Head::Branch(" \n".into()), None, Some("failed")));
    assert_eq!(r.branch, None);
}

/// Broken, a file in the folder given to git as its hooks folder would be
/// run by git, or a link would lead it to another folder.
#[test]
fn the_hooks_folder_is_made_and_must_be_empty() {
    let base = std::env::temp_dir().join(format!("plugin-no-hooks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("cache/plugins/git-no-hooks");
    empty_folder(&dir).unwrap();
    empty_folder(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let link = base.join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(empty_folder(&link).is_err(), "a link");
    }
    std::fs::write(dir.join("post-index-change"), "#!/bin/sh\n").unwrap();
    assert!(empty_folder(&dir).is_err(), "not empty");
    let _ = std::fs::remove_dir_all(&base);
}

// --------------------------------------------------------------- the icon

/// Broken, `branch` would reach the host thread as another icon, an older
/// icon would change its meaning between `ui2` and `ui3`, the rules of
/// `set-status` would not hold for this call, or an icon the host does not
/// know would be guessed.
#[test]
fn the_branch_icon_takes_the_path_of_the_others() {
    for i in ro::StatusIcon::ALL {
        let core = core_icon(wit_icon(i));
        assert_eq!(format!("{core:?}").to_lowercase(), i.as_str());
    }
    let mut f = fx(TrustLevel::Bundled, &["ui.status"], HostMode::Gui, never());
    let args: ro::SetStatusIconArgs = (
        "branch".into(),
        Some(4),
        Some(ro::StatusIcon::Branch),
        Some("a-very-long-branch".into()),
    );
    let Some(Response::Returned(b)) =
        dispatch(&mut f.ctx, ro::names::SET_STATUS_ICON, &args.to_bytes())
    else {
        panic!("not served")
    };
    assert_eq!(ro::SetStatusIconResult::from_bytes(&b), Ok(Ok(())));
    match f.rx.try_recv() {
        Ok(HostMsg::StatusIcon {
            item,
            window,
            look: Some(StatusLook { icon, short }),
            ..
        }) => {
            assert_eq!((item.as_str(), window), ("branch", Some(4)));
            assert_eq!(icon, CoreIcon::Branch);
            assert_eq!(short.unwrap().chars().count(), 12);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        f.ctx
            .set_status_icon("nope".into(), None, Some(ui3::StatusIcon::Branch), None),
        Err(Error::Invalid(_))
    ));
    // Index 12 is past the list.
    let unknown = [6, b'b', b'r', b'a', b'n', b'c', b'h', 0, 1, 12, 0];
    assert!(matches!(
        dispatch(&mut f.ctx, ro::names::SET_STATUS_ICON, &unknown),
        Some(Response::Failed(_))
    ));
    assert!(f.rx.try_recv().is_err(), "a refused call sent something");
}

/// Broken, a malformed argument would be run anyway, a function of 1.8
/// would not be served, or a name of another step would be served here.
#[test]
fn dispatch_serves_the_three_calls_and_nothing_else() {
    let mut f = fx(TrustLevel::Bundled, &[], HostMode::Headless, never());
    for n in ro::names::HOST {
        assert!(
            matches!(dispatch(&mut f.ctx, n, &[0xff]), Some(Response::Failed(m)) if m.starts_with(n)),
            "{n}"
        );
    }
    let Some(Response::Returned(b)) =
        dispatch(&mut f.ctx, ro::names::PANE_STATE, &(1u64,).to_bytes())
    else {
        panic!("not served")
    };
    assert!(matches!(
        ro::PaneStateResult::from_bytes(&b),
        Ok(Err(WitError::Unsupported(_)))
    ));
    for other in ["ui2.set-status-icon", "terminal.open", "git.status"] {
        assert!(dispatch(&mut f.ctx, other, &[]).is_none(), "{other}");
    }
}
