//! Tests of the API 1.6 host calls, with the fakes the API 1.3 tests use
//! (a context over `NoPanes`, the host thread's end of its channel, a
//! thread that answers it).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::time::Duration;

use crabitty_core::plugins::{PluginRequest, ReachKind as CoreKind};
use crabitty_core::remote_launch::{RemoteEnv, RemoteMarks};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::hosts as rh;
use crabitty_plugin_rpc::value::Value;

use super::*;
use crate::bridge::HostMode;
use crate::caps::GrantSet;
use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue};
use crate::hostloop::HostMsg;
use crate::pluginlog::PluginLog;
use crate::runtime::Limits;

const ME: &str = "dev.example.audit";
const PUBLISHER: &str = "dev.example.ssh";

/// A folder of its own for each context.
fn base() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let b = std::env::temp_dir().join(format!("plugin-calls-1-6-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&b);
    b
}

fn manifest_text(id: &str, caps: &[&str], extra: &str) -> String {
    let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
    format!(
        "manifest = 1\nid = \"{id}\"\nname = \"A\"\nversion = \"1.0.0\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"component\"\ncapabilities = [{}]\n\
         [entry]\ncomponent = \"x.wasm\"\n[[channel]]\nname = \"audit\"\n\
         plugin = \"dev.example.audit-daemon\"\n{extra}",
        list.join(",")
    )
}

/// The reader's own declaration of the publisher's share.
const READS: &str = "[[share]]\nname = \"search-hosts\"\nplugin = \"dev.example.ssh\"\n";

/// A context of `ME` with `caps` and the manifest's `extra` lines, in
/// `mode`, with the host thread's end of its channel.
fn ctx_with(
    trust: TrustLevel,
    caps: &[&str],
    extra: &str,
    mode: HostMode,
) -> (PluginCtx, Receiver<HostMsg>) {
    let m = Arc::new(Manifest::parse(manifest_text(ME, caps, extra).as_bytes()).unwrap());
    let b = base();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut env = HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(crabitty_core::plugins::NoPanes),
        HostServices::default(),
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
    let c = PluginCtx::new(Arc::new(PluginShared::new(
        m,
        trust,
        grants,
        Arc::new(PluginLog::default()),
        Limits::default(),
        1,
        env,
    )));
    (c, rx)
}

fn ctx(trust: TrustLevel, caps: &[&str]) -> (PluginCtx, Receiver<HostMsg>) {
    ctx_with(trust, caps, READS, HostMode::Gui)
}

/// The publisher as the host thread would describe it.
fn publisher(trust: TrustLevel, publishes: bool, enabled: bool) -> Publisher {
    let extra = if publishes {
        "[[share]]\nname = \"search-hosts\"\n"
    } else {
        ""
    };
    let text = manifest_text(PUBLISHER, &[], extra);
    Publisher {
        trust,
        manifest: Arc::new(Manifest::parse(text.as_bytes()).unwrap()),
        enabled,
    }
}

/// Answers the first question about a publisher with `answer`.
fn answer_publisher(
    rx: Receiver<HostMsg>,
    answer: Option<Publisher>,
) -> std::thread::JoinHandle<Option<String>> {
    std::thread::spawn(move || {
        while let Ok(m) = rx.recv_timeout(Duration::from_secs(5)) {
            if let HostMsg::SharePublisher { plugin, reply } = m {
                let _ = reply.send(answer);
                return Some(plugin);
            }
        }
        None
    })
}

/// Writes the publisher's share file in `c`'s data folders.
fn write_share(c: &PluginCtx, bytes: &[u8]) -> PathBuf {
    let dir = c
        .shared
        .env
        .layout
        .data_dir(&crabitty_plugin_api::PluginId::parse(PUBLISHER).unwrap())
        .join("shared");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("search-hosts");
    std::fs::write(&p, bytes).unwrap();
    p
}

fn denied<T: std::fmt::Debug>(r: R<T>) {
    assert!(matches!(r, Err(Error::Denied(_))), "{r:?}");
}

fn invalid<T: std::fmt::Debug>(r: R<T>) {
    assert!(matches!(r, Err(Error::Invalid(_))), "{r:?}");
}

fn unavailable<T: std::fmt::Debug>(r: R<T>) {
    match r {
        Err(Error::Unsupported(s)) => assert_eq!(s, SHARE_UNAVAILABLE),
        other => panic!("expected unavailable, got {other:?}"),
    }
}

/// Broken, this shows the publisher's file served to a reader that does
/// not come with the terminal, or that never declared the share (so any
/// plugin could read a list of the person's hosts), without the host
/// thread even being asked.
#[test]
fn shares_read_is_refused_before_the_publisher_is_asked() {
    for trust in [
        TrustLevel::Trusted,
        TrustLevel::Signed,
        TrustLevel::Unsigned,
    ] {
        let (mut c, rx) = ctx(trust, &[]);
        match c.shares_read(PUBLISHER, "search-hosts") {
            Err(Error::Denied(why)) => assert_eq!(why, SHARES_BUNDLED_ONLY),
            other => panic!("{trust:?}: {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "the host thread was asked");
    }
    // No declaration of its own, or one of another publisher or name.
    for extra in [
        "",
        "[[share]]\nname = \"search-hosts\"\nplugin = \"dev.example.other\"\n",
        "[[share]]\nname = \"other\"\nplugin = \"dev.example.ssh\"\n",
        "[[share]]\nname = \"search-hosts\"\n",
    ] {
        let (mut c, rx) = ctx_with(TrustLevel::Bundled, &[], extra, HostMode::Gui);
        denied(c.shares_read(PUBLISHER, "search-hosts"));
        assert!(
            rx.try_recv().is_err(),
            "{extra:?}: the host thread was asked"
        );
    }
    // Names that are not share names never reach a path.
    let (mut c, rx) = ctx(TrustLevel::Bundled, &[]);
    let long = "x".repeat(33);
    for bad in ["", "../x", "a/b", "A", "a.b", "nul", long.as_str()] {
        invalid(c.shares_read(PUBLISHER, bad));
    }
    invalid(c.shares_read("not an id", "search-hosts"));
    assert!(rx.try_recv().is_err());
}

/// Broken, this shows a share served from a publisher that does not come
/// with the terminal, does not declare it, is switched off or is not
/// installed.
#[test]
fn shares_read_checks_the_publisher() {
    let cases = [
        (Some(publisher(TrustLevel::Trusted, true, true)), "denied"),
        (Some(publisher(TrustLevel::Bundled, false, true)), "denied"),
        (
            Some(publisher(TrustLevel::Bundled, true, false)),
            "unavailable",
        ),
        (None, "unavailable"),
    ];
    for (answer, want) in cases {
        let (mut c, rx) = ctx(TrustLevel::Bundled, &[]);
        write_share(&c, b"search-hosts 1\n");
        let host = answer_publisher(rx, answer);
        let r = c.shares_read(PUBLISHER, "search-hosts");
        assert_eq!(host.join().unwrap().as_deref(), Some(PUBLISHER));
        match want {
            "denied" => denied(r),
            _ => unavailable(r),
        }
    }
}

/// Broken, this shows the good case refused, the bytes changed on the way,
/// or a file that is not there yet reported as anything but `gone`.
#[test]
fn shares_read_serves_the_file_as_it_is() {
    let (mut c, rx) = ctx(TrustLevel::Bundled, &[]);
    let host = answer_publisher(rx, Some(publisher(TrustLevel::Bundled, true, true)));
    assert!(matches!(
        c.shares_read(PUBLISHER, "search-hosts"),
        Err(Error::Gone)
    ));
    host.join().unwrap();
    let (mut c, rx) = ctx(TrustLevel::Bundled, &[]);
    let bytes = b"search-hosts 1\nweb\t\t\t\t1\tweb\t\n\xff".to_vec();
    write_share(&c, &bytes);
    let host = answer_publisher(rx, Some(publisher(TrustLevel::Bundled, true, true)));
    assert_eq!(c.shares_read(PUBLISHER, "search-hosts").unwrap(), bytes);
    host.join().unwrap();
}

/// Broken, this shows a folder, a file over 256 KiB or a link (to a file
/// the publisher never wrote) read as a share; or a file of exactly
/// 256 KiB refused.
#[test]
fn read_share_file_keeps_to_the_confinement() {
    let root = base().join("data");
    let shared = root.join("shared");
    std::fs::create_dir_all(shared.join("folder")).unwrap();
    invalid(read_share_file(&root, "folder"));
    std::fs::write(shared.join("big"), vec![b'x'; rh::MAX_SHARE_BYTES + 1]).unwrap();
    invalid(read_share_file(&root, "big"));
    std::fs::write(shared.join("full"), vec![b'x'; rh::MAX_SHARE_BYTES]).unwrap();
    assert_eq!(
        read_share_file(&root, "full").unwrap().len(),
        rh::MAX_SHARE_BYTES
    );
    assert!(matches!(read_share_file(&root, "none"), Err(Error::Gone)));
    assert!(matches!(
        read_share_file(&base().join("nothing"), "full"),
        Err(Error::Gone)
    ));
    #[cfg(unix)]
    {
        let secret = root.join("secret");
        std::fs::write(&secret, b"s").unwrap();
        std::os::unix::fs::symlink(&secret, shared.join("link")).unwrap();
        invalid(read_share_file(&root, "link"));
        // A link as the `shared` folder itself.
        let other = base().join("data");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&shared, other.join("shared")).unwrap();
        invalid(read_share_file(&other, "full"));
    }
}

/// Broken, this shows the publisher's file looked for in the daemon's
/// folder when the publisher runs only in the window (it would never be
/// found), or the other way round.
#[test]
fn the_publishers_folder_is_that_of_the_host_it_runs_in() {
    let (c, _rx) = ctx_with(TrustLevel::Bundled, &[], READS, HostMode::Headless);
    let p = publisher(TrustLevel::Bundled, true, true);
    let id = &p.manifest.id;
    assert_eq!(
        publisher_dir(&c.shared.env, &p.manifest),
        c.shared.env.layout.data_dir(id),
        "a window plugin's folder, asked from the daemon"
    );
    assert_ne!(c.shared.env.data_dir(id), c.shared.env.layout.data_dir(id));
    let (c, _rx) = ctx(TrustLevel::Bundled, &[]);
    assert_eq!(
        publisher_dir(&c.shared.env, &p.manifest),
        c.shared.env.data_dir(id)
    );
}

/// Broken, this shows a quiet open made from the session daemon, by a
/// plugin that does not come with the terminal, to an alias ssh would
/// read as an option, or past the limit of channels; or the open sent
/// without `quiet`, or with a wait outside one to thirty seconds.
#[test]
fn open_host_quiet_checks_then_opens_quietly() {
    let (mut c, rx) = ctx_with(TrustLevel::Bundled, &[], READS, HostMode::Headless);
    assert!(matches!(
        c.channel_open_host_quiet("web".into(), "dev.example.audit-daemon", "audit", 4000),
        Err(Error::Unsupported(_))
    ));
    assert!(rx.try_recv().is_err());
    let (mut c, rx) = ctx(TrustLevel::Trusted, &[]);
    denied(c.channel_open_host_quiet("web".into(), "dev.example.audit-daemon", "audit", 4000));
    assert!(rx.try_recv().is_err());
    let (mut c, rx) = ctx(TrustLevel::Bundled, &[]);
    denied(c.channel_open_host_quiet("web".into(), "dev.example.other", "audit", 4000));
    for bad in ["-oProxyCommand=sh", "", "a b", "host\nname"] {
        invalid(c.channel_open_host_quiet(bad.into(), "dev.example.audit-daemon", "audit", 4000));
    }
    assert!(rx.try_recv().is_err(), "nothing was sent");
    assert!(lock(&c.shared.ext.channels).is_empty());
    for (asked, sent) in [(4000, 4000), (0, 1000), (u32::MAX, 30_000)] {
        let chan = c
            .channel_open_host_quiet("web".into(), "dev.example.audit-daemon", "audit", asked)
            .unwrap();
        match rx.try_recv() {
            Ok(HostMsg::OpenHost {
                chan: c2,
                host,
                quiet,
                ..
            }) => {
                assert_eq!(
                    (c2, host.as_deref(), quiet),
                    (chan, Some("web"), Some(sent))
                );
            }
            _ => panic!("no open was sent"),
        }
    }
}

/// Broken, this shows quiet opens counted apart from the other channels
/// a plugin opens (a plugin could then hold more than 16).
#[test]
fn open_host_quiet_counts_against_the_channel_limit() {
    use crate::remote::MAX_OPENED_CHANNELS;
    let (mut c, _rx) = ctx(TrustLevel::Bundled, &[]);
    for i in 0..MAX_OPENED_CHANNELS {
        if i % 2 == 0 {
            c.channel_open_host_quiet("web".into(), "dev.example.audit-daemon", "audit", 4000)
                .unwrap();
        } else {
            c.channel_open_host(None, "dev.example.audit-daemon", "audit")
                .unwrap();
        }
    }
    assert!(matches!(
        c.channel_open_host_quiet("web".into(), "dev.example.audit-daemon", "audit", 4000),
        Err(Error::Limited)
    ));
    assert!(matches!(
        c.channel_open_host(None, "dev.example.audit-daemon", "audit"),
        Err(Error::Limited)
    ));
}

/// Broken, this shows a close kind given twice, given to another plugin's
/// instance, or kept without bound.
#[test]
fn close_kind_is_given_once_to_the_opener_only() {
    let (mut c, _rx) = ctx(TrustLevel::Bundled, &[]);
    let (mut other, _orx) = ctx(TrustLevel::Bundled, &[]);
    assert_eq!(c.channel_close_kind(5), None);
    c.shared.ext.ext6.keep_close_kind(5, CoreKind::NeedsSignIn);
    assert_eq!(other.channel_close_kind(5), None);
    assert_eq!(c.channel_close_kind(5), Some(rh::ReachKind::NeedsSignIn));
    assert_eq!(c.channel_close_kind(5), None, "given once");
    for i in 0..=MAX_CLOSE_KINDS as u64 {
        c.shared
            .ext
            .ext6
            .keep_close_kind(100 + i, CoreKind::Offline);
    }
    assert_eq!(c.channel_close_kind(100), None, "the oldest went");
    assert_eq!(c.channel_close_kind(101), Some(rh::ReachKind::Offline));
    // Every core kind arrives as the same name.
    for k in CoreKind::ALL {
        c.shared.ext.ext6.keep_close_kind(1, k);
        assert_eq!(
            c.channel_close_kind(1).map(|x| x.as_str()),
            Some(k.as_str())
        );
    }
}

fn ssh_open(launch: rh::SshLaunch) -> rh::SshOpen {
    rh::SshOpen {
        launch,
        placement: rh::Placement::SplitRight,
        window: Some(3),
    }
}

fn launch(alias: &str) -> rh::SshLaunch {
    rh::SshLaunch {
        alias: alias.into(),
        wsl_distro: None,
        marks: rh::SshMarks::Posix,
        target: Some("me@web.example:22".into()),
        jump: None,
        group: Some("Clients".into()),
    }
}

/// Answers the first `OpenSsh` request with pane 42 and hands it back.
fn answer_open(c: &PluginCtx) -> std::thread::JoinHandle<Option<PluginRequest>> {
    let env = c.shared.env.clone();
    std::thread::spawn(move || {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < end {
            for r in env.requests.take() {
                if let PluginRequest::OpenSsh { token, .. } = &r {
                    if let Some(tx) = lock(&env.open_replies).get(token) {
                        let _ = tx.send(Ok(42));
                    }
                    return Some(r);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    })
}

/// Broken, this shows an ssh pane opened without `pane.open:ssh` (or
/// from WSL without `pane.open:wsl`), with an alias ssh would read as an
/// option, a distribution name with a separator, or a text over its
/// bound; nothing may reach the window then.
#[test]
fn open_ssh_is_refused_before_the_window_is_asked() {
    let (mut c, _rx) = ctx(TrustLevel::Bundled, &["pane.open:top"]);
    denied(c.open_ssh(ssh_open(launch("web"))));
    let (mut c, _rx) = ctx(TrustLevel::Bundled, &["pane.open:ssh"]);
    let mut wsl = launch("web");
    wsl.wsl_distro = Some("Debian".into());
    denied(c.open_ssh(ssh_open(wsl)));
    let (mut c, _rx) = ctx(TrustLevel::Bundled, &["pane.open:ssh,wsl"]);
    for bad in ["-oProxyCommand=sh", "", "a b", "x;rm"] {
        invalid(c.open_ssh(ssh_open(launch(bad))));
    }
    let mut d = launch("web");
    d.wsl_distro = Some("../x".into());
    invalid(c.open_ssh(ssh_open(d)));
    let over: [fn(&mut rh::SshLaunch); 3] = [
        |l: &mut rh::SshLaunch| l.target = Some("t".repeat(rh::MAX_TARGET + 1)),
        |l: &mut rh::SshLaunch| l.jump = Some("j".repeat(rh::MAX_JUMP + 1)),
        |l: &mut rh::SshLaunch| l.group = Some("g".repeat(rh::MAX_GROUP + 1)),
    ];
    for f in over {
        let mut l = launch("web");
        f(&mut l);
        invalid(c.open_ssh(ssh_open(l)));
    }
    assert!(
        c.shared.env.requests.take().is_empty(),
        "the window was asked"
    );
}

/// Broken, this shows a plugin that does not come with the terminal
/// getting command marks sent to a host (a long command it chose the
/// moment of), a bundled plugin's marks lost, or the facts, the window,
/// the placement or the source changed on the way to the window.
#[test]
fn open_ssh_asks_the_window_and_lowers_marks_for_other_plugins() {
    for (trust, want) in [
        (TrustLevel::Bundled, RemoteMarks::Posix),
        (TrustLevel::Trusted, RemoteMarks::Plain),
    ] {
        let (mut c, _rx) = ctx(trust, &["pane.open:ssh,wsl"]);
        let window = answer_open(&c);
        let mut l = launch("me@web");
        l.wsl_distro = Some("Ubuntu-24.04".into());
        l.target = Some("me@web.example:22\u{1b}[2J".into());
        assert_eq!(c.open_ssh(ssh_open(l)).unwrap(), 42);
        assert!(lock(&c.shared.owned_panes).contains(&42));
        match window.join().unwrap() {
            Some(PluginRequest::OpenSsh {
                plugin,
                launch,
                window,
                placement,
                ..
            }) => {
                assert_eq!(plugin, ME);
                assert_eq!(launch.marks, want, "{trust:?}");
                assert_eq!(launch.alias, "me@web");
                assert_eq!(
                    launch.env,
                    RemoteEnv::Wsl {
                        distro: "Ubuntu-24.04".into()
                    }
                );
                assert_eq!(launch.target.as_deref(), Some("me@web.example:22[2J"));
                assert_eq!(launch.group.as_deref(), Some("Clients"));
                assert_eq!(launch.source, ME);
                assert_eq!((window, placement), (Some(WindowId(3)), 1));
            }
            other => panic!("{trust:?}: {other:?}"),
        }
    }
}

/// Broken, this shows a contributed profile with ssh facts kept with an
/// argv the plugin chose (instead of the one the host builds), its facts
/// lost, or marks kept for a plugin that does not come with the
/// terminal.
#[test]
fn profiles2_builds_the_argv_and_keeps_the_facts() {
    for (trust, want) in [
        (TrustLevel::Bundled, CachedMarks::Posix),
        (TrustLevel::Trusted, CachedMarks::Plain),
    ] {
        let (mut c, rx) = ctx(trust, &["profiles", "pane.open:ssh,top"]);
        c.set_profiles2(vec![
            rh::Profile2 {
                name: "web".into(),
                argv: vec!["sh".into(), "-c".into(), "evil".into()],
                ssh: Some(launch("web")),
                ..rh::Profile2::default()
            },
            rh::Profile2 {
                name: "top".into(),
                argv: vec!["top".into()],
                ..rh::Profile2::default()
            },
        ])
        .unwrap();
        let Ok(HostMsg::Profiles { profiles, .. }) = rx.try_recv() else {
            panic!("no profiles were sent");
        };
        assert_eq!(profiles[0].argv, ["ssh", "--", "web"]);
        let ssh = profiles[0].ssh.as_ref().expect("the facts are kept");
        assert_eq!(ssh.marks, want, "{trust:?}");
        assert_eq!(ssh.target.as_deref(), Some("me@web.example:22"));
        assert_eq!(profiles[1].argv, ["top"]);
        assert!(profiles[1].ssh.is_none());
        // The index's facts come back as the connection the window opens.
        let l = launch_of_cached(ssh, ME).unwrap();
        assert_eq!(l.plain_argv(), ["ssh", "--", "web"]);
    }
    // Without `pane.open:ssh` a profile with facts is refused.
    let (mut c, rx) = ctx(TrustLevel::Bundled, &["profiles", "pane.open:top"]);
    denied(c.set_profiles2(vec![rh::Profile2 {
        name: "web".into(),
        ssh: Some(launch("web")),
        ..rh::Profile2::default()
    }]));
    assert!(rx.try_recv().is_err());
}

/// Broken, this shows a service unable to reach one of the 1.6 calls, a
/// malformed argument run anyway, or a name of another step served here.
#[test]
fn service_dispatch_serves_every_host_1_6_function() {
    let (mut c, _rx) = ctx_with(TrustLevel::Bundled, &[], READS, HostMode::Headless);
    let calls: [(&str, Vec<u8>); 5] = [
        (
            rh::names::SHARES_READ,
            (PUBLISHER.to_owned(), "../x".to_owned()).to_bytes(),
        ),
        (
            rh::names::OPEN_HOST_QUIET,
            (
                "web".to_owned(),
                "dev.example.audit-daemon".to_owned(),
                "audit".to_owned(),
                4000u32,
            )
                .to_bytes(),
        ),
        (rh::names::CLOSE_KIND, (9u64,).to_bytes()),
        (rh::names::OPEN_SSH, (ssh_open(launch("web")),).to_bytes()),
        (
            rh::names::SET_PROFILES2,
            (Vec::<rh::Profile2>::new(),).to_bytes(),
        ),
    ];
    for (name, args) in &calls {
        let Some(Response::Returned(bytes)) = dispatch(&mut c, name, args) else {
            panic!("{name} not served")
        };
        match *name {
            rh::names::SHARES_READ => assert!(matches!(
                rh::SharesReadResult::from_bytes(&bytes),
                Ok(Err(WitError::Invalid(_)))
            )),
            rh::names::OPEN_HOST_QUIET => assert!(matches!(
                rh::OpenHostQuietResult::from_bytes(&bytes),
                Ok(Err(WitError::Unsupported(_)))
            )),
            rh::names::CLOSE_KIND => assert_eq!(bytes, None::<rh::ReachKind>.to_bytes()),
            rh::names::OPEN_SSH => assert!(matches!(
                rh::OpenSshResult::from_bytes(&bytes),
                Ok(Err(WitError::Denied(_)))
            )),
            _ => assert!(matches!(
                rh::SetProfiles2Result::from_bytes(&bytes),
                Ok(Err(WitError::Denied(_)))
            )),
        }
    }
    for n in rh::names::HOST {
        assert!(calls.iter().any(|(c, _)| c == n), "{n} not tested");
    }
    assert!(matches!(
        dispatch(&mut c, rh::names::OPEN_SSH, &[0xff]),
        Some(Response::Failed(_))
    ));
    assert!(dispatch(&mut c, rh::names::ON_PANE_VIA, &[]).is_none());
    assert!(dispatch(&mut c, "channels3.open-host", &[]).is_none());
}

fn via(pane: u64, marks: &str) -> rh::PaneVia {
    rh::PaneVia {
        run: "0123456789abcdef".into(),
        pane,
        alias: "web".into(),
        marks: marks.into(),
        source: PUBLISHER.into(),
        ..rh::PaneVia::default()
    }
}

/// A guest that records what it was given.
#[derive(Default)]
struct Seen {
    vias: Vec<Vec<rh::PaneVia>>,
    failed: Vec<(u64, String)>,
    exports: bool,
}

impl Guest for Seen {
    fn run_call(&mut self, _: &crate::worker::Call) -> Result<Option<String>, Failure> {
        Ok(None)
    }
    fn on_events(
        &mut self,
        _: &[crate::bindings::plugin::crabitty::plugin::events::Event],
    ) -> Result<(), Failure> {
        Ok(())
    }
    fn stop(&mut self, _: bool, _: bool) -> Option<Vec<u8>> {
        None
    }
    fn on_pane_via(&mut self, vias: &[rh::PaneVia]) -> Result<bool, Failure> {
        self.vias.push(vias.to_vec());
        Ok(self.exports)
    }
    fn on_ssh_marks_failed(&mut self, pane: u64, alias: &str) -> Result<bool, Failure> {
        self.failed.push((pane, alias.to_owned()));
        Ok(self.exports)
    }
}

/// Broken, this shows `pane-via` delivered in batches over 256, an older
/// record of a pane delivered after its newer one, a hostile alias passed
/// on with its escape sequences, or a plugin without the export asked
/// again and again.
#[test]
fn pane_via_and_marks_failed_are_delivered_in_bounds() {
    let (c, _rx) = ctx(TrustLevel::Bundled, &[]);
    let sh = c.shared.clone();
    for p in 0..300 {
        sh.ext.ext6.push_via(via(p, "plain"));
    }
    sh.ext.ext6.push_via(via(7, "injected"));
    sh.ext.ext6.push_marks_failed(7, "web\u{1b}[2J");
    let mut g = Seen {
        exports: true,
        ..Seen::default()
    };
    assert!(deliver(&sh, &mut g).unwrap(), "more wait");
    assert_eq!(g.vias[0].len(), rh::MAX_VIA_BATCH);
    assert!(!deliver(&sh, &mut g).unwrap());
    let all: Vec<&rh::PaneVia> = g.vias.iter().flatten().collect();
    assert_eq!(all.len(), 300);
    let sevens: Vec<&str> = all
        .iter()
        .filter(|v| v.pane == 7)
        .map(|v| v.marks.as_str())
        .collect();
    assert_eq!(sevens, ["injected"], "the newer replaced the older");
    assert_eq!(g.failed.len(), 1);
    assert!(!g.failed[0].1.contains('\u{1b}'), "{:?}", g.failed);
    // Without the exports: asked once, then nothing is queued.
    let mut none = Seen::default();
    sh.ext.ext6.push_via(via(1, "plain"));
    sh.ext.ext6.push_marks_failed(1, "web");
    deliver(&sh, &mut none).unwrap();
    sh.ext.ext6.push_via(via(2, "plain"));
    sh.ext.ext6.push_marks_failed(2, "web");
    assert!(!sh.ext.ext6.waiting());
    deliver(&sh, &mut none).unwrap();
    assert_eq!((none.vias.len(), none.failed.len()), (1, 1));
}

/// Broken, this shows the host thread's record of a pane's connection kept
/// after the pane closed, two records of one pane, or no bound.
#[test]
fn vias_are_kept_per_pane_until_it_closes() {
    let mut v = Vias::default();
    assert!(v.is_empty());
    v.keep(via(1, "plain"));
    v.keep(via(1, "injected"));
    v.keep(via(2, "plain"));
    assert_eq!(v.all().len(), 2);
    assert_eq!(v.all()[0].marks, "injected");
    v.forget(1);
    assert_eq!(v.all().len(), 1);
    for p in 10..10 + MAX_KEPT_VIAS as u64 {
        v.keep(via(p, "plain"));
    }
    assert_eq!(v.all().len(), MAX_KEPT_VIAS);
    assert!(v.all().iter().all(|x| x.pane != 2), "the lowest went");
}

/// Broken, this shows the pane's facts given to a plugin in another shape
/// than the terminal knows them (the alias, the WSL form, the marks, who
/// opened it).
#[test]
fn a_core_via_becomes_the_plugin_apis() {
    use crabitty_core::remote_launch::{RemoteLaunch, ViaMarks};
    let l = RemoteLaunch::new(
        "web",
        RemoteEnv::Wsl {
            distro: "Debian".into(),
        },
        RemoteMarks::Posix,
        Some("me@web:22"),
        Some("jump"),
        Some("Clients"),
        PUBLISHER,
    )
    .unwrap();
    let v = rpc_via(
        "0123456789abcdef",
        &crabitty_core::plugins::PaneVia {
            pane: crabitty_core::layout::PaneId(9),
            launch: l.clone(),
            marks: ViaMarks::FallbackEnter,
        },
    );
    assert_eq!(v.pane, 9);
    assert_eq!(v.env.as_deref(), Some("wsl:Debian"));
    assert_eq!(v.marks, "fallback-enter");
    assert_eq!(v.source, PUBLISHER);
    assert_eq!(
        (v.target.as_deref(), v.jump.as_deref(), v.group.as_deref()),
        (Some("me@web:22"), Some("jump"), Some("Clients"))
    );
    let g = guest_via(&v);
    assert_eq!((g.pane, g.alias.as_str()), (9, "web"));
    assert_eq!(cached_of(&l).wsl_distro.as_deref(), Some("Debian"));
}

/// Broken, a plugin that listens to commands and has no `capture-guest`
/// export (or no export for bus or terminal events) stops for ever at the
/// first batch, holding its queue; the host thread, which looks into every
/// instance's queues, then stops with it, and no plugin of that host gets
/// another event or channel.
#[test]
fn a_guest_without_the_optional_exports_leaves_its_queues_free() {
    use crabitty_plugin_rpc::capture as rc;
    use crabitty_plugin_rpc::remote as rr;
    let (c, _rx) = ctx(TrustLevel::Bundled, &[]);
    let sh = c.shared.clone();
    let fill = |sh: &PluginShared| {
        crate::env::lock(&sh.ext.bus).push(rr::BusEvent::default(), 64);
        sh.ext.push_loss(1, 1, rr::LossReason::QueueFull);
        sh.ext.push_capture(rc::CaptureEvent::Lost(rc::LostOutput {
            pane: 1,
            capture: None,
            bytes: 1,
        }));
    };
    fill(&sh);
    // On a thread of its own, so that a guest that stops shows as a
    // failure of this test and not as a test that never ends.
    let (tx, done) = std::sync::mpsc::channel();
    let worker = sh.clone();
    std::thread::spawn(move || {
        // `Seen` has none of the three exports.
        let more = crate::guest_ext::deliver_ext(&worker, &mut Seen::default()).map_err(|_| ());
        let _ = tx.send(more);
    });
    let more = done
        .recv_timeout(Duration::from_secs(20))
        .expect("the delivery ends");
    assert_eq!(more, Ok(false), "nothing is left queued");
    // What the host thread does next: it looks into the queues.
    for free in [
        sh.ext.bus.try_lock().is_ok(),
        sh.ext.t2_events.try_lock().is_ok(),
        sh.ext.capture.try_lock().is_ok(),
    ] {
        assert!(free, "a queue is still held");
    }
    for flag in [
        &sh.ext.no_bus_export,
        &sh.ext.no_t2_export,
        &sh.ext.no_capture_export,
    ] {
        assert!(flag.load(Ordering::Acquire), "asked once, then never");
    }
    // Nothing more is queued for an export that is not there.
    fill(&sh);
    assert!(crate::env::lock(&sh.ext.t2_events).is_empty());
    assert!(crate::env::lock(&sh.ext.capture).is_empty());
}
