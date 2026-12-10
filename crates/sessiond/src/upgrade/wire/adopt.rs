//! The window hand-over endpoint's messages (window-handover 4): frames
//! between a window's process ("window") and the session daemon on the
//! daemon's adopt socket. Normative for this build only, as the upgrade
//! channel's: the hello names the version.
//!
//! Framing, the descriptor rule and the wiping of buffers are the upgrade
//! channel's ([`super`]): `len: u32` LE, one [`Msg`] in postcard with
//! nothing after it; a `Pane` frame with a live program carries exactly two
//! descriptors (the PTY master, then the pidfd), a `PaneAt` frame with a
//! live program exactly one (the PTY master; the program is named by its
//! start time in the frame), every other frame none (a `PaneHosted` frame
//! carries a claim on the pane's host instead). New kinds are appended at
//! the end of [`Msg`], so the earlier kinds keep their numbers.
//!
//! Order (anything else is answered `Failed` and the connection closed):
//! ```text
//! window → daemon  Hello
//! daemon → window  Welcome | Refused
//! then either
//!   window → daemon  Reserve | ReserveFree
//!   daemon → window  Reserved | ReservedAs | Refused
//!   window → daemon  Session, Pane × every pane of the document (each
//!                    with a PaneRemote after it when it is a connection
//!                    and the daemon offers `REMOTE_MARKS`), End
//!   daemon → window  Bound | Failed
//! or
//!   window → daemon  Query
//!   daemon → window  Bound | Unknown
//! ```

use crabitty_session_proto::Limits;
use crabitty_session_proto::layout::LayoutDoc;
use serde::{Deserialize, Serialize};

use super::{
    Frame, Hello, HostClaim, MAX_FRAME, MAX_SMALL_FRAME, PaneMsg, PaneRemoteMsg, RecvFd, SendFd,
    WireError, text_ok,
};
use crabitty_crypto::zeroize::Zeroizing;

/// First bytes of a hello on this endpoint.
pub const MAGIC: [u8; 8] = *b"CRBTADP\0";
/// This build's version of the endpoint.
pub const VERSION: u32 = 1;
/// The largest `Session` frame (a layout document and its launch facts).
pub const MAX_SESSION_FRAME: usize = 4 << 20;
/// Tabs in one window (the protocol's layout cap).
pub const MAX_TABS: u32 = 512;
/// Panes in one window, parked ones included (the protocol's layout cap).
pub const MAX_WINDOW_PANES: u32 = 1024;
/// Parked panes in one window (the tray's cap).
pub const MAX_PARKED: u32 = 16;
/// Bytes of a session name.
pub const MAX_NAME: usize = 64;
/// Arguments in one pane's recorded command line.
pub const MAX_ARGV: usize = 256;

/// Why the daemon will not take the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefuseReason {
    /// A session (running or saved) has the name: try another.
    NameTaken,
    /// A limit of the daemon would be passed.
    Limits,
    /// Another hand-over holds the daemon, or too many wait.
    Busy,
    /// The window speaks another version of this endpoint.
    Version,
    /// Anything else (the text says what).
    Other,
}

/// The daemon's answer to a hello.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// [`VERSION`].
    pub version: u32,
    /// The daemon engine's conformance revision.
    pub conformance_rev: u32,
    /// The newest saved-state version the daemon reads.
    pub saved_state_version: u32,
}

/// What the window asks the daemon to hold: a name and counts only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reserve {
    /// The session's name.
    pub name: String,
    /// The window's size in cells.
    pub cols: u16,
    /// See `cols`.
    pub rows: u16,
    /// Tabs.
    pub tabs: u32,
    /// Panes shown in tabs.
    pub panes: u32,
    /// Parked panes (not counted in `panes`).
    pub parked: u32,
}

/// The ids the daemon holds for the window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reserved {
    /// The session's id.
    pub session: u64,
    /// One id per tab.
    pub tab_ids: Vec<u64>,
    /// One id per pane: `panes + parked` of the request, in any use.
    pub pane_ids: Vec<u64>,
}

/// How a pane was started, as the layout file records it for a later
/// resurrection (sanitised by `persist::SavedLaunch::from_facts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneStart {
    /// Pane.
    pub pane: u64,
    /// Profile.
    pub profile: Option<String>,
    /// Program and arguments (empty: the profile's shell).
    pub argv: Vec<String>,
    /// Folder.
    pub cwd: Option<String>,
    /// Title.
    pub title: String,
}

/// The window as a session: its layout document with the reserved ids, and
/// per pane how it was started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDoc {
    /// The layout document (`LayoutDoc::validate` with the protocol's
    /// limits passes).
    pub doc: LayoutDoc,
    /// At most one entry per pane of the document.
    pub facts: Vec<PaneStart>,
}

/// A frame of the endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Msg {
    /// Window: who it is ([`MAGIC`], [`VERSION`]).
    Hello(Hello),
    /// Daemon: go on.
    Welcome(Welcome),
    /// Daemon: no, and nothing is held.
    Refused {
        /// Why.
        reason: RefuseReason,
        /// For a person.
        text: String,
    },
    /// Window: hold a name and ids.
    Reserve(Reserve),
    /// Daemon: held.
    Reserved(Reserved),
    /// Window: the layout.
    Session(Box<SessionDoc>),
    /// Window: one pane (parked ones as well), with its descriptors when
    /// its program runs.
    Pane(PaneMsg),
    /// Window: every pane was sent; the daemon may start reading.
    End,
    /// Daemon: the session runs. `not_started` names the panes the daemon
    /// could not start and let go again (the window keeps those).
    Bound {
        /// The session.
        session: u64,
        /// Panes the daemon does not run.
        not_started: Vec<u64>,
    },
    /// Either side: stop; the daemon holds nothing afterwards.
    Failed(String),
    /// Window, on a fresh connection: did that hand-over end bound?
    Query {
        /// The session of the `Reserved`.
        session: u64,
    },
    /// Daemon: no such session.
    Unknown,
    /// Window: hold the name, or the first free one after it when a
    /// session has it (`name-2`, …), and ids. A daemon before this kind
    /// cannot read it and answers `Failed`; the window then asks with
    /// `Reserve`.
    ReserveFree(Reserve),
    /// Daemon: held, under this name (the answer to `ReserveFree`).
    ReservedAs {
        /// The name held.
        name: String,
        /// The ids held.
        reserved: Reserved,
    },
    /// Window: one pane whose program is named by its start time in
    /// microseconds (where there are no pidfds), with the master when its
    /// program runs. Nothing sends it yet.
    PaneAt(PaneMsg, u64),
    /// Window: one pane kept by a pane host (Windows), with a claim on the
    /// host instead of descriptors. Nothing sends it yet.
    PaneHosted(PaneMsg, HostClaim),
    /// Window: the connection the pane sent just before makes (its fact
    /// and whether a command mark had come on it). Sent only to a daemon
    /// whose control hello offers `REMOTE_MARKS`: an older one cannot read
    /// it.
    PaneRemote(PaneRemoteMsg),
}

impl Msg {
    /// How many descriptors travel with this frame.
    #[must_use]
    pub fn fds(&self) -> usize {
        match self {
            Self::Pane(p) if p.live => 2,
            Self::PaneAt(p, _) if p.live => 1,
            _ => 0,
        }
    }

    /// The largest frame this kind may use.
    #[must_use]
    pub fn max_frame(&self) -> usize {
        match self {
            Self::Pane(_) | Self::PaneAt(..) | Self::PaneHosted(..) => MAX_FRAME,
            Self::Session(_) => MAX_SESSION_FRAME,
            _ => MAX_SMALL_FRAME,
        }
    }
}

/// Encodes `m` as one frame (length and body).
pub fn encode(m: &Msg) -> Result<Frame, WireError> {
    let body = Zeroizing::new(postcard::to_allocvec(m).map_err(|_| WireError::Invalid("encode"))?);
    if body.is_empty() || body.len() > m.max_frame() {
        return Err(WireError::Invalid("frame too large"));
    }
    let len = u32::try_from(body.len()).map_err(|_| WireError::Invalid("frame too large"))?;
    let mut f = Zeroizing::new(Vec::with_capacity(body.len() + 4));
    f.extend_from_slice(&len.to_le_bytes());
    f.extend_from_slice(&body);
    Ok(f)
}

/// Decodes and checks one frame body (fuzzed: `fuzz_adopt`): postcard
/// without trailing bytes, the kind's size cap, text and count caps, a
/// layout document that validates, and the descriptor count it must carry
/// (`fds` received with it).
pub fn decode(body: &[u8], fds: usize) -> Result<Msg, WireError> {
    if body.is_empty() || body.len() > MAX_FRAME {
        return Err(WireError::Invalid("frame size"));
    }
    let (m, rest): (Msg, &[u8]) =
        postcard::take_from_bytes(body).map_err(|_| WireError::Invalid("encoding"))?;
    if !rest.is_empty() {
        return Err(WireError::Invalid("trailing bytes"));
    }
    if body.len() > m.max_frame() {
        return Err(WireError::Invalid("frame size for its kind"));
    }
    if fds != m.fds() {
        return Err(WireError::Invalid("descriptor count"));
    }
    validate(&m)?;
    Ok(m)
}

fn ids_ok(ids: &[u64], max: u32) -> bool {
    ids.len() <= max as usize
}

fn validate(m: &Msg) -> Result<(), WireError> {
    let bad = WireError::Invalid;
    match m {
        Msg::Hello(h) => {
            if h.magic != MAGIC {
                return Err(bad("magic"));
            }
            if !text_ok(&h.app_version) {
                return Err(bad("version text"));
            }
        }
        Msg::Refused { text, .. } | Msg::Failed(text) => {
            if !text_ok(text) {
                return Err(bad("message"));
            }
        }
        Msg::Reserve(r) | Msg::ReserveFree(r) => {
            if r.name.is_empty() || r.name.len() > MAX_NAME {
                return Err(bad("name"));
            }
            if !(1..=4096).contains(&r.cols) || !(1..=4096).contains(&r.rows) {
                return Err(bad("window size"));
            }
            if !(1..=MAX_TABS).contains(&r.tabs) || r.panes < r.tabs {
                return Err(bad("tab count"));
            }
            if r.parked > MAX_PARKED
                || r.panes > MAX_WINDOW_PANES
                || r.panes + r.parked > MAX_WINDOW_PANES
            {
                return Err(bad("pane count"));
            }
        }
        Msg::Reserved(r) => {
            if !ids_ok(&r.tab_ids, MAX_TABS) || !ids_ok(&r.pane_ids, MAX_WINDOW_PANES) {
                return Err(bad("id count"));
            }
        }
        Msg::ReservedAs { name, reserved: r } => {
            if name.is_empty() || name.len() > MAX_NAME || !text_ok(name) {
                return Err(bad("name"));
            }
            if !ids_ok(&r.tab_ids, MAX_TABS) || !ids_ok(&r.pane_ids, MAX_WINDOW_PANES) {
                return Err(bad("id count"));
            }
        }
        Msg::Session(s) => {
            s.doc
                .validate(&Limits::default())
                .map_err(|_| bad("layout document"))?;
            if s.facts.len() > s.doc.panes.len() {
                return Err(bad("launch facts"));
            }
            for f in &s.facts {
                let texts = [
                    f.profile.as_deref(),
                    f.cwd.as_deref(),
                    Some(f.title.as_str()),
                ];
                if texts.into_iter().flatten().any(|t| !text_ok(t))
                    || f.argv.len() > MAX_ARGV
                    || f.argv.iter().any(|a| !text_ok(a))
                {
                    return Err(bad("launch facts"));
                }
            }
        }
        Msg::Pane(p) => super::validate_pane(p)?,
        Msg::PaneAt(p, started_us) => super::validate_pane_at(p, *started_us)?,
        Msg::PaneHosted(p, claim) => super::validate_pane_hosted(p, claim)?,
        Msg::PaneRemote(r) => {
            if r.remote.bounds_error().is_some() {
                return Err(bad("pane connection"));
            }
        }
        Msg::Bound { not_started, .. } => {
            if !ids_ok(not_started, MAX_WINDOW_PANES) {
                return Err(bad("id count"));
            }
        }
        Msg::Welcome(_) | Msg::End | Msg::Query { .. } | Msg::Unknown => {}
    }
    Ok(())
}

/// Sends `m` with `fds` (which must be [`Msg::fds`] many).
pub fn send(ch: &super::Channel, m: &Msg, fds: &[SendFd<'_>]) -> Result<(), WireError> {
    if fds.len() != m.fds() {
        return Err(WireError::Invalid("descriptor count"));
    }
    ch.send_frame(&encode(m)?, fds)
}

/// Receives one message and the descriptors that came with it; with
/// `until`, the whole frame must be in by then.
pub fn recv(
    ch: &super::Channel,
    until: Option<std::time::Instant>,
) -> Result<(Msg, Vec<RecvFd>), WireError> {
    let (body, fds) = ch.recv_frame(MAX_FRAME, until)?;
    let m = decode(&body, fds.len())?;
    Ok((m, fds))
}

/// Fuzz body of `adopt` (spec 23.4): the frame decoder on arbitrary bytes,
/// with every descriptor count it may see.
pub fn fuzz(data: &[u8]) {
    let Some((&fds, body)) = data.split_first() else {
        return;
    };
    let _ = decode(body, usize::from(fds % 4));
}

/// One sample of every kind (tests and the fuzz seeds).
#[cfg(all(test, unix))]
pub(crate) mod samples {
    use super::*;
    use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
    use crabitty_session_proto::intent::SizePolicy;
    use crabitty_session_proto::layout::{Node, PaneFacts, TabDoc};

    /// A document of one tab with one pane.
    pub(crate) fn doc(session: u64, name: &str, tab: u64, pane: u64) -> LayoutDoc {
        LayoutDoc {
            rev: 1,
            daemon_now_ms: 0,
            session: SessionId(session),
            name: name.into(),
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
            tabs: vec![TabDoc {
                id: TabId(tab),
                name: None,
                root: Node::Leaf(PaneId(pane)),
                focused: PaneId(pane),
                zoomed: None,
                history: Vec::new(),
                bell: false,
                activity: false,
                progress: crabitty_session_proto::layout::Progress::None,
            }],
            active_tab: TabId(tab),
            tray: Vec::new(),
            panes: vec![facts(pane)],
        }
    }

    /// Plain facts of a running shell pane.
    pub(crate) fn facts(pane: u64) -> PaneFacts {
        PaneFacts {
            pane: PaneId(pane),
            instance: crabitty_session_proto::ids::Instance(1),
            profile: None,
            program: "sh".into(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        }
    }

    pub(crate) fn pane(live: bool) -> PaneMsg {
        PaneMsg {
            session: 7,
            pane: 9,
            size: [80, 24, 0, 0],
            launch: super::super::LaunchMsg {
                program: "sh".into(),
                ..Default::default()
            },
            pid: if live { 4242 } else { 0 },
            live,
            exited: (!live).then_some((Some(0), None)),
            pending_input: b"typed".to_vec(),
            snapshot: vec![1, 2, 3],
        }
    }

    pub(crate) fn every_kind() -> Vec<Msg> {
        vec![
            Msg::Hello(Hello {
                magic: MAGIC,
                version: VERSION,
                pid: 7,
                app_version: "0.0.0".into(),
                conformance_rev: 9,
                saved_state_version: 6,
            }),
            Msg::Welcome(Welcome {
                version: VERSION,
                conformance_rev: 9,
                saved_state_version: 6,
            }),
            Msg::Refused {
                reason: RefuseReason::NameTaken,
                text: "taken".into(),
            },
            Msg::Reserve(Reserve {
                name: "default-1".into(),
                cols: 80,
                rows: 24,
                tabs: 1,
                panes: 1,
                parked: 0,
            }),
            Msg::Reserved(Reserved {
                session: 7,
                tab_ids: vec![8],
                pane_ids: vec![9],
            }),
            Msg::Session(Box::new(SessionDoc {
                doc: doc(7, "default-1", 8, 9),
                facts: vec![PaneStart {
                    pane: 9,
                    profile: None,
                    argv: vec!["sh".into()],
                    cwd: Some("/".into()),
                    title: "sh".into(),
                }],
            })),
            Msg::Pane(pane(true)),
            Msg::Pane(pane(false)),
            Msg::End,
            Msg::Bound {
                session: 7,
                not_started: vec![9],
            },
            Msg::Failed("no".into()),
            Msg::Query { session: 7 },
            Msg::Unknown,
            Msg::ReserveFree(Reserve {
                name: "work".into(),
                cols: 80,
                rows: 24,
                tabs: 1,
                panes: 1,
                parked: 0,
            }),
            Msg::ReservedAs {
                name: "work-2".into(),
                reserved: Reserved {
                    session: 7,
                    tab_ids: vec![8],
                    pane_ids: vec![9],
                },
            },
        ]
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::samples::{every_kind, pane};
    use super::*;

    fn body(f: &Frame) -> &[u8] {
        &f[4..]
    }

    #[test]
    fn every_kind_round_trips() {
        for m in every_kind() {
            let f = encode(&m).unwrap();
            assert_eq!(decode(body(&f), m.fds()).unwrap(), m, "{m:?}");
        }
    }

    fn claim(child_pid: u32) -> HostClaim {
        HostClaim {
            host_pid: 77,
            pipe: crabitty_pty::hostwire::control_pipe_name("d", "S-1-5-21-1-2-3-1001", "0a1b"),
            token: crabitty_pty::hostwire::Token([5; crabitty_pty::hostwire::TOKEN_LEN]),
            child_pid,
        }
    }

    /// Broken, this shows a kind appended for macOS (a start time in the
    /// frame) or Windows (a claim on the pane's host) that does not come
    /// back as sent, that asks for the wrong number of descriptors, or
    /// whose checks let a live program without a start time or a claim
    /// for another program through.
    #[test]
    fn the_appended_pane_kinds_round_trip_and_are_checked() {
        let kinds = [
            (Msg::PaneAt(pane(true), 1_733_000_000_000_000), 1),
            (Msg::PaneAt(pane(false), 0), 0),
            (Msg::PaneHosted(pane(true), claim(4242)), 0),
        ];
        for (m, fds) in kinds {
            assert_eq!(m.fds(), fds, "{m:?}");
            let f = encode(&m).unwrap();
            assert_eq!(decode(body(&f), fds).unwrap(), m);
            for wrong in [0, 1, 2, 3].into_iter().filter(|&n| n != fds) {
                assert!(decode(body(&f), wrong).is_err(), "{m:?} with {wrong}");
            }
        }
        let f = encode(&Msg::PaneAt(pane(true), 0)).unwrap();
        assert!(decode(body(&f), 1).is_err());
        let f = encode(&Msg::PaneHosted(pane(true), claim(4243))).unwrap();
        assert!(decode(body(&f), 0).is_err());
    }

    /// The body of a live `Pane` frame as this format wrote it before any
    /// kind was appended (the committed seed `fuzz/seeds/adopt/06` without
    /// its descriptor count): `pane(true)`.
    const RECORDED_PANE: &[u8] = &[
        0x06, 0x07, 0x09, 0x50, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x73, 0x68, 0x00,
        0x92, 0x21, 0x01, 0x00, 0x05, 0x74, 0x79, 0x70, 0x65, 0x64, 0x03, 0x01, 0x02, 0x03,
    ];

    /// Broken, this shows a window's `Pane` frame of an earlier build no
    /// longer read the same by the daemon (a kind inserted before it, or
    /// its fields changed).
    #[test]
    fn a_recorded_pane_frame_still_decodes() {
        assert_eq!(decode(RECORDED_PANE, 2).unwrap(), Msg::Pane(pane(true)));
        assert_eq!(
            body(&encode(&Msg::Pane(pane(true))).unwrap()),
            RECORDED_PANE
        );
    }

    /// The connection a window's pane makes, as the samples have it.
    fn remote() -> PaneRemoteMsg {
        PaneRemoteMsg {
            session: 1,
            pane: 2,
            remote: crabitty_session_proto::remote::RemoteSpawn {
                alias: "web".into(),
                wsl_distro: None,
                marks: crabitty_session_proto::remote::SshMarks::Posix,
                target: Some("me@web:22".into()),
                jump: None,
                group: Some("Clients".into()),
                source: "dev.example.ssh".into(),
            },
            marked: true,
        }
    }

    /// Broken, this shows a window's pane connection over its bounds taken
    /// by the daemon (it would keep facts no window may give), one with
    /// descriptors accepted, or the kind given another number than the one
    /// after the hosted pane (an earlier kind would be read as it).
    #[test]
    fn a_panes_connection_is_checked() {
        let f = encode(&Msg::PaneRemote(remote())).unwrap();
        assert_eq!(body(&f)[0], 16, "the kind after `PaneHosted`");
        assert_eq!(decode(body(&f), 0).unwrap(), Msg::PaneRemote(remote()));
        assert!(decode(body(&f), 1).is_err());
        let mut long = remote();
        long.remote.alias = "a".repeat(256);
        let f = encode(&Msg::PaneRemote(long)).unwrap();
        assert!(decode(body(&f), 0).is_err());
        let mut nul = remote();
        nul.remote.source = "a\0b".into();
        let f = encode(&Msg::PaneRemote(nul)).unwrap();
        assert!(decode(body(&f), 0).is_err());
    }

    #[test]
    fn a_wrong_descriptor_count_is_refused() {
        for m in every_kind() {
            let f = encode(&m).unwrap();
            for n in 0..4 {
                if n != m.fds() {
                    assert!(decode(body(&f), n).is_err(), "{m:?} with {n}");
                }
            }
        }
    }

    #[test]
    fn trailing_bytes_and_cut_frames_are_refused() {
        for m in every_kind() {
            let f = encode(&m).unwrap();
            let mut long = body(&f).to_vec();
            long.push(0);
            assert!(decode(&long, m.fds()).is_err(), "{m:?}");
            for cut in 0..body(&f).len() {
                let _ = decode(&body(&f)[..cut], m.fds());
            }
        }
        assert!(decode(&[], 0).is_err());
    }

    #[test]
    fn the_other_endpoints_hello_is_refused() {
        let h = Msg::Hello(Hello {
            magic: super::super::MAGIC,
            version: VERSION,
            pid: 1,
            app_version: String::new(),
            conformance_rev: 0,
            saved_state_version: 0,
        });
        let f = encode(&h).unwrap();
        assert!(decode(body(&f), 0).is_err());
    }

    #[test]
    fn counts_and_texts_have_caps() {
        let reserve = |f: &dyn Fn(&mut Reserve)| {
            let mut r = Reserve {
                name: "a".into(),
                cols: 80,
                rows: 24,
                tabs: 2,
                panes: 3,
                parked: 1,
            };
            f(&mut r);
            let f = encode(&Msg::Reserve(r)).unwrap();
            decode(body(&f), 0).is_ok()
        };
        assert!(reserve(&|_| {}));
        assert!(!reserve(&|r| r.name.clear()));
        assert!(!reserve(&|r| r.name = "a".repeat(MAX_NAME + 1)));
        assert!(!reserve(&|r| r.cols = 0));
        assert!(!reserve(&|r| r.rows = 4097));
        assert!(!reserve(&|r| r.tabs = 0));
        assert!(!reserve(&|r| r.tabs = MAX_TABS + 1));
        assert!(!reserve(&|r| r.panes = 1));
        assert!(!reserve(&|r| r.parked = MAX_PARKED + 1));
        assert!(!reserve(&|r| r.panes = MAX_WINDOW_PANES));
        assert!(!reserve(&|r| r.panes = u32::MAX));
        assert!(reserve(&|r| r.panes = MAX_WINDOW_PANES - 1));

        let long = "x".repeat(super::super::MAX_TEXT + 1);
        for m in [
            Msg::Failed(long.clone()),
            Msg::Refused {
                reason: RefuseReason::Other,
                text: long.clone(),
            },
            Msg::Reserved(Reserved {
                session: 1,
                tab_ids: vec![0; MAX_TABS as usize + 1],
                pane_ids: Vec::new(),
            }),
            Msg::Bound {
                session: 1,
                not_started: vec![0; MAX_WINDOW_PANES as usize + 1],
            },
            Msg::ReservedAs {
                name: "n".repeat(MAX_NAME + 1),
                reserved: Reserved {
                    session: 1,
                    tab_ids: vec![1],
                    pane_ids: vec![1],
                },
            },
            Msg::ReservedAs {
                name: String::new(),
                reserved: Reserved {
                    session: 1,
                    tab_ids: vec![1],
                    pane_ids: vec![1],
                },
            },
        ] {
            let f = encode(&m).unwrap();
            assert!(decode(body(&f), 0).is_err(), "{m:?}");
        }
    }

    #[test]
    fn a_document_that_does_not_validate_is_refused() {
        let Msg::Session(mut s) = every_kind().remove(5) else {
            panic!("the sample order changed");
        };
        s.doc.panes.clear();
        let f = encode(&Msg::Session(s.clone())).unwrap();
        assert!(decode(body(&f), 0).is_err());
        s.doc = super::samples::doc(7, "default-1", 8, 9);
        s.facts[0].argv = vec![String::new(); MAX_ARGV + 1];
        let f = encode(&Msg::Session(s)).unwrap();
        assert!(decode(body(&f), 0).is_err());
    }

    #[test]
    fn a_live_pane_needs_a_pid_and_no_exit() {
        let mut p = pane(true);
        p.pid = 1;
        let f = encode(&Msg::Pane(p)).unwrap();
        assert!(decode(body(&f), 2).is_err());
        let mut p = pane(true);
        p.exited = Some((Some(0), None));
        let f = encode(&Msg::Pane(p)).unwrap();
        assert!(decode(body(&f), 2).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_forged_length_is_refused_before_it_is_read() {
        use std::io::Write;
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let ch = super::super::Channel::new(b);
        let n = u32::try_from(MAX_FRAME + 1).unwrap();
        (&a).write_all(&n.to_le_bytes()).unwrap();
        assert!(matches!(recv(&ch, None), Err(WireError::Invalid(_))));
    }

    #[test]
    fn a_slow_peer_meets_the_deadline() {
        use std::io::Write;
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let ch = super::super::Channel::new(b);
        (&a).write_all(&[9, 0]).unwrap();
        let t = std::time::Instant::now();
        let until = t + std::time::Duration::from_millis(150);
        assert!(matches!(recv(&ch, Some(until)), Err(WireError::Io(_))));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    // Descriptors travel with frames on Linux and macOS.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn frames_travel_with_their_descriptors() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (a, b) = (super::super::Channel::new(a), super::super::Channel::new(b));
        let f1 = std::fs::File::open("/dev/null").unwrap();
        let f2 = std::fs::File::open("/dev/null").unwrap();
        use std::os::fd::AsFd;
        send(&a, &Msg::End, &[]).unwrap();
        send(&a, &Msg::Pane(pane(true)), &[f1.as_fd(), f2.as_fd()]).unwrap();
        assert!(send(&a, &Msg::Pane(pane(true)), &[f1.as_fd()]).is_err());
        let (m, fds) = recv(&b, None).unwrap();
        assert_eq!((m, fds.len()), (Msg::End, 0));
        let (m, fds) = recv(&b, None).unwrap();
        assert_eq!((m, fds.len()), (Msg::Pane(pane(true)), 2));
    }

    /// The seeds decode and cover every kind. With
    /// `<ENV_PREFIX>_WRITE_SEEDS` set they are written first (after a
    /// change of the format).
    #[test]
    fn the_fuzz_seeds_are_valid_frames_of_every_kind() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/adopt");
        if std::env::var_os(format!("{}_WRITE_SEEDS", crabitty_brand::ENV_PREFIX)).is_some() {
            std::fs::create_dir_all(&dir).unwrap();
            for (i, m) in every_kind().into_iter().enumerate() {
                let f = encode(&m).unwrap();
                let mut seed = vec![u8::try_from(m.fds()).unwrap()];
                seed.extend_from_slice(body(&f));
                std::fs::write(dir.join(format!("{i:02}")), &seed).unwrap();
            }
        }
        let mut kinds = std::collections::BTreeSet::new();
        for e in std::fs::read_dir(&dir).unwrap() {
            let seed = std::fs::read(e.unwrap().path()).unwrap();
            let m = decode(&seed[1..], usize::from(seed[0] % 4)).unwrap();
            kinds.insert(format!("{:?}", std::mem::discriminant(&m)));
            fuzz(&seed);
        }
        // Every kind, the two appended pane kinds included (`15`, `16`),
        // and a pane's connection (`17`).
        assert_eq!(kinds.len(), 17, "every kind");
    }

    #[test]
    fn fuzz_body_runs_on_garbage() {
        fuzz(&[]);
        fuzz(&[0]);
        fuzz(&[2, 6, 0xff, 0xff, 0xff, 0xff, 0x0f]);
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        for len in 0..300usize {
            let mut b = Vec::with_capacity(len);
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                b.push((x >> 24) as u8);
            }
            fuzz(&b);
        }
    }
}
