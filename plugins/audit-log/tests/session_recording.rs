//! "Record This Pane" for a pane of a window that is a session of the
//! session daemon (the `record` channel, PROTOCOL.md section
//! 6), in-process on both sides:
//!
//! - the service's instance records the pane with its own recorder: the
//!   output is redacted before it is written, the records go into its
//!   hash-chained log and the chain verifies, the recording holds output
//!   and resizes only (never input), it keeps nothing past its size limit,
//!   and it ends when the pane closes or the service stops;
//! - it serves only an administrator connection with role read-write, and
//!   only a pane its own host places in the session named, never a tmux
//!   mirror;
//! - the window's instance asks with the service's ids, tells the person
//!   the same two sentences as for an ordinary window, counts the pane in
//!   its status item, and refuses a pane of another computer, of another
//!   account, of a read-only window or of a tmux mirror, in words.

mod common;

use std::collections::BTreeMap;

use crabitty_plugin_audit_log::service::{Host, Service};
use crabitty_plugin_audit_log::verify::{self, Options};
use crabitty_plugin_audit_log::winrec::{self, Msg};
use crabitty_plugin_audit_log::wit::{self, Event};
use crabitty_plugin_rpc::api::{ActionContext, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::place::{Place, ServiceLink, ServicePane};
use crabitty_plugin_rpc::remote::{
    ChannelEvent, ChannelOpened, ChannelPeer, ClientRole, CloseReason, names,
};
use crabitty_plugin_rpc::value::{Bytes, Value};

/// The host of either instance: the service's (`gui == false`: every `ui`
/// call is unsupported) or the window's.
#[derive(Default)]
struct Fake {
    gui: bool,
    secrets: BTreeMap<String, String>,
    settings: Vec<(String, String)>,
    /// `sessions3.pane-place` answers by pane; others are `gone`.
    places: BTreeMap<u64, Result<Place, WitError>>,
    set_recording: Vec<(u64, bool)>,
    sent: Vec<(u64, Vec<u8>)>,
    closed: Vec<u64>,
    opened_hosts: Vec<(Option<String>, String, String)>,
    notified: Vec<String>,
    /// The texts the status item was set to.
    status: Vec<String>,
    next_chan: u64,
    /// The host answers `capture.run-info` (plugin API 1.3) as run
    /// [`SSH_RUN`]: commands come from its capture events.
    run_info: bool,
}

/// The run of a host that answers `capture.run-info`.
const SSH_RUN: &str = "00000000000000bb";

impl Fake {
    fn msgs(&self, chan: u64) -> Vec<Msg> {
        self.sent
            .iter()
            .filter(|(c, _)| *c == chan)
            .map(|(_, b)| Msg::decode(b).expect("a valid message"))
            .collect()
    }
}

impl Host for Fake {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let ok = || Ok::<(), WitError>(()).to_bytes();
        Ok(match name {
            n if n == crabitty_plugin_rpc::capture::names::RUN_INFO && self.run_info => {
                Ok::<_, WitError>(crabitty_plugin_rpc::capture::RunDetails {
                    run: SSH_RUN.into(),
                    host: if self.gui {
                        crabitty_plugin_rpc::capture::HostKind::Gui
                    } else {
                        crabitty_plugin_rpc::capture::HostKind::Daemon
                    },
                    machine: "box1".into(),
                    user: "me".into(),
                    uid: Some(1000),
                    pid: 5,
                    exe: "/usr/bin/term".into(),
                    dev_build: false,
                })
                .to_bytes()
            }
            n if n.starts_with("ui.") && !self.gui => {
                Err::<(), WitError>(WitError::Unsupported("no UI in the session daemon".into()))
                    .to_bytes()
            }
            "ui.notify" => {
                let mut r = crabitty_plugin_rpc::value::Reader::new(args);
                let _title = r.string().unwrap();
                self.notified.push(r.string().unwrap());
                ok()
            }
            "ui.set-status" => {
                // The item, its window (none), then an option of status
                // whose first field is the text.
                let mut r = crabitty_plugin_rpc::value::Reader::new(args);
                let _item = r.string().unwrap();
                let _win = Option::<u64>::decode(&mut r).unwrap();
                if r.byte().unwrap() == 1 {
                    self.status.push(r.string().unwrap());
                }
                ok()
            }
            "secrets.get" => {
                let n = String::from_bytes(args).unwrap();
                Ok::<Option<String>, WitError>(self.secrets.get(&n).cloned()).to_bytes()
            }
            "secrets.set" => {
                let (n, v) = <(String, String)>::from_bytes(args).unwrap();
                self.secrets.insert(n, v);
                ok()
            }
            "settings.get-all" => {
                let mut w = vec![0u8];
                wit::encode_key_values(&self.settings, &mut w);
                w
            }
            "timers.start" => Ok::<u64, WitError>(3).to_bytes(),
            "log.write" => Vec::new(),
            "sessions3.pane-place" => {
                let (p,) = <(u64,)>::from_bytes(args).unwrap();
                self.places
                    .get(&p)
                    .cloned()
                    .unwrap_or(Err(WitError::Gone))
                    .to_bytes()
            }
            "terminal2.set-recording" => {
                self.set_recording
                    .push(<(u64, bool)>::from_bytes(args).unwrap());
                ok()
            }
            n if n == names::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                assert!(b.len() <= winrec::MAX_MESSAGE);
                self.sent.push((c, b));
                ok()
            }
            n if n == names::CHANNELS_CLOSE => {
                let (c,) = <(u64,)>::from_bytes(args).unwrap();
                self.closed.push(c);
                Vec::new()
            }
            "channels3.open-host" => {
                self.opened_hosts
                    .push(<(Option<String>, String, String)>::from_bytes(args).unwrap());
                self.next_chan += 1;
                Ok::<u64, WitError>(700 + self.next_chan).to_bytes()
            }
            _ => ok(),
        })
    }
}

fn returned(r: Response) -> Vec<u8> {
    match r {
        Response::Returned(b) => b,
        Response::Failed(m) => panic!("failed: {m}"),
    }
}

/// The service's pane 31 in its session 5.
fn here_31(tmux: bool) -> Place {
    Place::Session(ServicePane {
        session: 5,
        pane: 31,
        link: ServiceLink::ThisService,
        read_only: false,
        tmux,
    })
}

/// The service's instance, activated, its largest recording 1 MiB.
fn service(tag: &str) -> (Service, Fake, std::path::PathBuf) {
    let dir = common::temp_dir(tag);
    let mut host = Fake {
        settings: vec![("recording_max_mb".into(), "1".into())],
        ..Fake::default()
    };
    host.places.insert(31, Ok(here_31(false)));
    // Pane 32 mirrors tmux.
    host.places.insert(
        32,
        Ok(Place::Session(ServicePane {
            pane: 32,
            ..match here_31(true) {
                Place::Session(s) => s,
                Place::Here => unreachable!(),
            }
        })),
    );
    let mut svc = Service::new(&dir);
    returned(svc.handle(&mut host, "guest.activate", &common::activation()));
    (svc, host, dir)
}

fn event(svc: &mut Service, host: &mut Fake, e: ChannelEvent) {
    returned(svc.handle(host, names::ON_CHANNEL, &(e,).to_bytes()));
}

/// The window's connection opens the `record` channel `chan`.
fn open(svc: &mut Service, host: &mut Fake, chan: u64, admin: bool, role: ClientRole) {
    returned(svc.handle(
        host,
        names::ON_CHANNEL_PEER,
        &(ChannelPeer { chan, admin },).to_bytes(),
    ));
    event(
        svc,
        host,
        ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 4,
            role,
            name: winrec::CHANNEL.into(),
        }),
    );
}

fn toggle(svc: &mut Service, host: &mut Fake, chan: u64, session: u64, pane: u64) {
    event(
        svc,
        host,
        ChannelEvent::Data(chan, Msg::Toggle { session, pane }.encode()),
    );
}

fn events(svc: &mut Service, host: &mut Fake, batch: &[Event]) {
    returned(svc.handle(host, "guest.on-events", &wit::encode_batch(batch)));
}

/// The recordings of a data folder: (name, text).
fn recordings(dir: &std::path::Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(dir.join("recordings"))
        .map(|d| {
            d.flatten()
                .map(|e| {
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        std::fs::read_to_string(e.path()).unwrap(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// The event codes of an asciicast file (`o`, `r`, `m`, `i`, …).
fn codes(cast: &str) -> Vec<String> {
    cast.lines()
        .skip(1)
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).expect("an event line");
            v[1].as_str().expect("a code").to_owned()
        })
        .collect()
}

/// The recording records of the chain: (event, pane).
fn recording_records(dir: &std::path::Path) -> Vec<(String, u64)> {
    common::chain_records(&dir.join("log2"))
        .into_iter()
        .filter(|r| r.kind == "recording")
        .map(|r| {
            (
                r.str("event").unwrap_or_default().to_owned(),
                r.u64("pane").unwrap_or(0),
            )
        })
        .collect()
}

fn verifies(dir: &std::path::Path) {
    let report = verify::verify_folder(dir, &|_| Options::default()).expect("the folder reads");
    assert!(report.ok(), "{report}");
}

/// Redaction, the chain, output only, the size limit and the end at the
/// pane's close, for a pane switched on over the `record` channel.
#[test]
fn a_session_pane_is_recorded_redacted_chained_output_only_and_bounded() {
    let (mut svc, mut host, dir) = service("winrec-record");
    open(&mut svc, &mut host, 9, true, ClientRole::ReadWrite);
    toggle(&mut svc, &mut host, 9, 5, 31);
    assert_eq!(
        host.msgs(9),
        vec![Msg::State {
            session: 5,
            pane: 31,
            on: true
        }]
    );
    // The service asks its own host for the pane's output.
    assert_eq!(host.set_recording, vec![(31, true)]);
    // The host's recording: a secret in the output, then more than the
    // limit of 1 MiB.
    events(
        &mut svc,
        &mut host,
        &[
            Event::RecordingChanged(31, 24, 80, true),
            Event::Recorded(31, 0, b"$ export PASSWORD=hunter2\r\nok\r\n".to_vec()),
        ],
    );
    let line = format!("{}\r\n", "x".repeat(1022));
    let mut offset = 64u64;
    for _ in 0..24 {
        let chunk = line.repeat(64).into_bytes();
        let n = chunk.len() as u64;
        events(&mut svc, &mut host, &[Event::Recorded(31, offset, chunk)]);
        offset += n;
    }
    // The pane closes in the service: the recording ends and the window
    // hears so.
    events(&mut svc, &mut host, &[Event::PaneClosed(31)]);
    assert_eq!(
        host.msgs(9).last(),
        Some(&Msg::Ended {
            session: 5,
            pane: 31
        })
    );
    returned(svc.handle(&mut host, "guest.deactivate", &[]));

    // Redacted before it was written.
    let recs = recordings(&dir);
    assert_eq!(recs.len(), 1, "{recs:?}");
    let (name, cast) = &recs[0];
    assert!(
        name.starts_with("pane-31-") && name.ends_with(".cast"),
        "{name}"
    );
    assert!(!cast.contains("hunter2"), "the secret was written");
    assert!(cast.contains("[REDACTED"), "no redaction mark");
    // Output and resizes only, and the limit's marker: never input.
    let c = codes(cast);
    assert!(c.iter().all(|c| c == "o" || c == "r" || c == "m"), "{c:?}");
    assert!(!c.iter().any(|c| c == "i"));
    // Nothing past the limit (1 MiB and the marker line).
    assert!(cast.len() <= (1 << 20) + 4096, "{}", cast.len());
    // The service's own chain holds the recording's records and verifies.
    assert_eq!(
        recording_records(&dir),
        vec![
            ("start".to_owned(), 31),
            ("truncated".to_owned(), 31),
            ("stop".to_owned(), 31)
        ]
    );
    verifies(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The service stops: the recording ends with a `stop` record, and the
/// chain verifies.
#[test]
fn a_session_panes_recording_ends_when_the_service_stops() {
    let (mut svc, mut host, dir) = service("winrec-stop");
    open(&mut svc, &mut host, 9, true, ClientRole::ReadWrite);
    toggle(&mut svc, &mut host, 9, 5, 31);
    events(
        &mut svc,
        &mut host,
        &[
            Event::RecordingChanged(31, 24, 80, true),
            Event::Recorded(31, 0, b"building\r\n".to_vec()),
        ],
    );
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    assert_eq!(
        recording_records(&dir),
        vec![("start".to_owned(), 31), ("stop".to_owned(), 31)]
    );
    let recs = recordings(&dir);
    assert!(recs[0].1.contains("building"));
    verifies(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Switched off over the channel: `state off`, the host stops, a `stop`
/// record. The channel's close does not end a recording (it is the pane's).
#[test]
fn a_session_pane_is_switched_off_and_a_closed_channel_does_not_stop_it() {
    let (mut svc, mut host, dir) = service("winrec-off");
    open(&mut svc, &mut host, 9, true, ClientRole::ReadWrite);
    toggle(&mut svc, &mut host, 9, 5, 31);
    events(
        &mut svc,
        &mut host,
        &[
            Event::RecordingChanged(31, 24, 80, true),
            Event::Recorded(31, 0, b"one\r\n".to_vec()),
        ],
    );
    toggle(&mut svc, &mut host, 9, 5, 31);
    assert_eq!(
        host.msgs(9).last(),
        Some(&Msg::State {
            session: 5,
            pane: 31,
            on: false
        })
    );
    assert_eq!(host.set_recording, vec![(31, true), (31, false)]);
    // On again, then the window's channel closes: still recording.
    toggle(&mut svc, &mut host, 9, 5, 31);
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Closed(9, CloseReason::Detached),
    );
    events(
        &mut svc,
        &mut host,
        &[
            Event::RecordingChanged(31, 24, 80, true),
            Event::Recorded(31, 0, b"two\r\n".to_vec()),
        ],
    );
    assert_eq!(host.set_recording.last(), Some(&(31, true)));
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let all: String = recordings(&dir).into_iter().map(|(_, t)| t).collect();
    assert!(all.contains("one") && all.contains("two"), "{all}");
    verifies(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Who may ask and for what: an administrator connection with role
/// read-write, for a pane its own host places in the session named, not a
/// tmux mirror. Nothing refused reaches the host's recording.
#[test]
fn the_service_refuses_who_may_not_ask_and_what_it_does_not_place() {
    let (mut svc, mut host, dir) = service("winrec-refuse");
    // Not an administrator connection (a paired device), and read-only.
    for (chan, admin, role) in [
        (11, false, ClientRole::ReadWrite),
        (12, true, ClientRole::ReadOnly),
    ] {
        open(&mut svc, &mut host, chan, admin, role);
        assert_eq!(
            host.msgs(chan),
            vec![Msg::Refused {
                session: 0,
                pane: 0,
                sentence: winrec::NOT_ALLOWED.into()
            }]
        );
        assert!(host.closed.contains(&chan));
        // Its messages are not served.
        toggle(&mut svc, &mut host, chan, 5, 31);
        assert_eq!(host.msgs(chan).len(), 1);
    }
    // No `on-channel-peer` before the open: not served either.
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Opened(ChannelOpened {
            chan: 13,
            client: 4,
            role: ClientRole::ReadWrite,
            name: winrec::CHANNEL.into(),
        }),
    );
    assert!(host.closed.contains(&13));
    // Allowed, but: another session's id, a pane it does not have, a tmux
    // mirror, a message it cannot read.
    open(&mut svc, &mut host, 9, true, ClientRole::ReadWrite);
    toggle(&mut svc, &mut host, 9, 6, 31);
    toggle(&mut svc, &mut host, 9, 5, 99);
    toggle(&mut svc, &mut host, 9, 5, 32);
    event(&mut svc, &mut host, ChannelEvent::Data(9, vec![0x52, 1, 7]));
    let said: Vec<String> = host
        .msgs(9)
        .into_iter()
        .map(|m| match m {
            Msg::Refused { sentence, .. } => sentence,
            m => panic!("not refused: {m:?}"),
        })
        .collect();
    assert_eq!(
        said,
        vec![
            winrec::NO_PANE,
            winrec::NO_PANE,
            winrec::TMUX,
            winrec::MALFORMED
        ]
    );
    assert!(host.set_recording.is_empty());
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    assert!(recording_records(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The audit channel is still served beside it (a `record` channel's
/// events never reach the audit server, and the other way round).
#[test]
fn the_audit_channel_is_not_taken_for_the_record_channel() {
    let (mut svc, mut host, dir) = service("winrec-audit");
    returned(
        svc.handle(
            &mut host,
            names::ON_CHANNEL_PEER,
            &(ChannelPeer {
                chan: 20,
                admin: true,
            },)
                .to_bytes(),
        ),
    );
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Opened(ChannelOpened {
            chan: 20,
            client: 4,
            role: ClientRole::ReadWrite,
            name: "audit".into(),
        }),
    );
    // A `record` message on the audit channel is not a toggle.
    toggle(&mut svc, &mut host, 20, 5, 31);
    assert!(host.set_recording.is_empty());
    assert!(!host.closed.contains(&20));
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------ the window

/// The window's instance with places for its panes: 7 in this computer's
/// own service (its session 5, pane 31), 8 on another computer, 9 another
/// account's, 10 read-only, 11 a tmux mirror, 12 not known yet, 13 here.
fn window(tag: &str) -> (Service, Fake, std::path::PathBuf) {
    let dir = common::temp_dir(tag);
    let mut host = Fake {
        gui: true,
        ..Fake::default()
    };
    let sp = |link, read_only, tmux| {
        Ok(Place::Session(ServicePane {
            session: 5,
            pane: 31,
            link,
            read_only,
            tmux,
        }))
    };
    host.places
        .insert(7, sp(ServiceLink::ThisService, false, false));
    host.places
        .insert(8, sp(ServiceLink::OtherComputer, true, true));
    host.places
        .insert(9, sp(ServiceLink::OtherAccount, true, false));
    host.places
        .insert(10, sp(ServiceLink::ThisService, true, true));
    host.places
        .insert(11, sp(ServiceLink::ThisService, false, true));
    host.places
        .insert(12, Err(WitError::Unsupported("not known yet".into())));
    host.places.insert(13, Ok(Place::Here));
    let mut svc = Service::new(&dir);
    returned(svc.handle(&mut host, "guest.activate", &common::activation()));
    (svc, host, dir)
}

fn record(svc: &mut Service, host: &mut Fake, pane: u64) -> Result<(), String> {
    let args = (
        "record".to_owned(),
        None::<String>,
        ActionContext {
            window: Some(1),
            pane: Some(pane),
        },
    )
        .to_bytes();
    let r = returned(svc.handle(host, "guest.run-action", &args));
    Result::<(), String>::from_bytes(&r).unwrap()
}

#[test]
fn the_window_asks_the_service_and_says_what_it_answered() {
    let (mut svc, mut host, dir) = window("winrec-window");
    assert_eq!(record(&mut svc, &mut host, 7), Ok(()));
    // The channel to this computer's own service, by the plugin's own id.
    assert_eq!(
        host.opened_hosts,
        vec![(None, winrec_plugin(), winrec::CHANNEL.to_owned())]
    );
    let chan = 701;
    // Nothing is sent before the channel is open.
    assert!(host.msgs(chan).is_empty());
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: winrec::CHANNEL.into(),
        }),
    );
    assert_eq!(
        host.msgs(chan),
        vec![Msg::Toggle {
            session: 5,
            pane: 31
        }]
    );
    // The window's own host is never asked to record a session pane.
    assert!(host.set_recording.is_empty());
    // The service answers: the person reads the ordinary window's
    // sentence, and the status item counts the pane.
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Data(
            chan,
            Msg::State {
                session: 5,
                pane: 31,
                on: true,
            }
            .encode(),
        ),
    );
    assert_eq!(host.notified, vec![winrec::STARTED.to_owned()]);
    assert_eq!(
        host.status.last().map(String::as_str),
        Some("\u{25cf} Recording 1 pane")
    );
    // The pane closed in the service: no longer counted.
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Data(
            chan,
            Msg::Ended {
                session: 5,
                pane: 31,
            }
            .encode(),
        ),
    );
    assert_ne!(
        host.status.last().map(String::as_str),
        Some("\u{25cf} Recording 1 pane")
    );
    // Nothing recorded and nothing asked: the channel goes.
    assert!(host.closed.contains(&chan));
    // On and off again over a new channel.
    assert_eq!(record(&mut svc, &mut host, 7), Ok(()));
    let chan = 702;
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: winrec::CHANNEL.into(),
        }),
    );
    for on in [true, false] {
        if !on {
            assert_eq!(record(&mut svc, &mut host, 7), Ok(()));
        }
        event(
            &mut svc,
            &mut host,
            ChannelEvent::Data(
                chan,
                Msg::State {
                    session: 5,
                    pane: 31,
                    on,
                }
                .encode(),
            ),
        );
    }
    assert_eq!(
        host.notified,
        vec![
            winrec::STARTED.to_owned(),
            winrec::STARTED.to_owned(),
            winrec::STOPPED.to_owned()
        ]
    );
    // The service's refusal is shown in its words, cleaned.
    assert_eq!(record(&mut svc, &mut host, 7), Ok(()));
    let chan = 703;
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: winrec::CHANNEL.into(),
        }),
    );
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Data(
            chan,
            Msg::Refused {
                session: 5,
                pane: 31,
                sentence: "No\u{1b}[31m way.".into(),
            }
            .encode(),
        ),
    );
    assert_eq!(
        host.notified.last().map(String::as_str),
        Some("No[31m way.")
    );
    // The service stops with a recording on: the window counts it no more
    // and says that a question went unanswered.
    assert_eq!(record(&mut svc, &mut host, 7), Ok(()));
    let chan = 704;
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: winrec::CHANNEL.into(),
        }),
    );
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Closed(chan, CloseReason::Normal),
    );
    assert_eq!(
        host.notified.last().map(String::as_str),
        Some(winrec::NOT_ASKED)
    );
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let _ = std::fs::remove_dir_all(&dir);
}

fn winrec_plugin() -> String {
    "io.zerkersec.audit-log".to_owned()
}

#[test]
fn the_window_refuses_what_it_cannot_ask_in_a_persons_words() {
    let (mut svc, mut host, dir) = window("winrec-words");
    assert_eq!(
        record(&mut svc, &mut host, 8),
        Err(winrec::OTHER_COMPUTER.to_owned())
    );
    assert_eq!(
        record(&mut svc, &mut host, 9),
        Err(winrec::OTHER_ACCOUNT.to_owned())
    );
    assert_eq!(
        record(&mut svc, &mut host, 10),
        Err(winrec::READ_ONLY.to_owned())
    );
    assert_eq!(
        record(&mut svc, &mut host, 11),
        Err(winrec::TMUX.to_owned())
    );
    assert_eq!(
        record(&mut svc, &mut host, 12),
        Err(winrec::NOT_KNOWN.to_owned())
    );
    // None of them opened a channel or asked any host to record.
    assert!(host.opened_hosts.is_empty());
    assert!(host.set_recording.is_empty());
    // A pane of an ordinary window is recorded by this instance's host,
    // as before.
    assert_eq!(record(&mut svc, &mut host, 13), Ok(()));
    assert_eq!(host.set_recording, vec![(13, true)]);
    assert_eq!(host.notified, vec![winrec::STARTED.to_owned()]);
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The service answers which of the panes a window asks about it records,
/// however they were switched on: only panes it places in the session
/// named.
#[test]
fn the_service_says_which_session_panes_it_records() {
    let (mut svc, mut host, dir) = service("winrec-ask");
    open(&mut svc, &mut host, 9, true, ClientRole::ReadWrite);
    toggle(&mut svc, &mut host, 9, 5, 31);
    events(
        &mut svc,
        &mut host,
        &[Event::RecordingChanged(31, 24, 80, true)],
    );
    // Another window's channel asks: pane 31 of session 5 is recorded;
    // pane 32 is not; pane 31 named in another session is not this one.
    open(&mut svc, &mut host, 10, true, ClientRole::ReadWrite);
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Data(
            10,
            Msg::Ask {
                panes: vec![(5, 31), (5, 32), (6, 31)],
            }
            .encode(),
        ),
    );
    assert_eq!(
        host.msgs(10).last(),
        Some(&Msg::Recorded {
            panes: vec![(5, 31)]
        })
    );
    // Asking switched nothing.
    assert_eq!(host.set_recording, vec![(31, true)]);
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The window counts the session panes the service records for it, also
/// those switched on elsewhere, and asks no service that cannot answer.
#[test]
fn the_window_counts_what_the_service_records_for_its_panes() {
    let pane = |pane| ServicePane {
        session: 5,
        pane,
        link: ServiceLink::ThisService,
        read_only: false,
        tmux: false,
    };
    let opened = |chan| {
        ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: winrec::CHANNEL.into(),
        })
    };
    let mut host = Fake::default();
    let mut a = winrec::Asker::default();
    let panes = [(7, pane(31)), (8, pane(33))];
    assert!(!a.poll(&mut host, &panes));
    let chan = 701;
    assert!(
        host.msgs(chan).is_empty(),
        "nothing before the channel opens"
    );
    assert!(a.on_channel(&mut host, &opened(chan)).is_empty());
    assert_eq!(
        host.msgs(chan),
        vec![Msg::Ask {
            panes: vec![(5, 31), (5, 33)]
        }]
    );
    let n = a.on_channel(
        &mut host,
        &ChannelEvent::Data(
            chan,
            Msg::Recorded {
                panes: vec![(5, 31)],
            }
            .encode(),
        ),
    );
    assert_eq!(n, vec![winrec::Notice::Count]);
    assert_eq!(a.count(), 1);
    // Not asked again within a few seconds.
    a.poll(&mut host, &panes);
    assert_eq!(host.msgs(chan).len(), 1);
    // The pane closed: it is no longer counted.
    assert!(a.pane_closed(7));
    assert_eq!(a.count(), 0);

    // A service that cannot read the question: nobody is told anything.
    let mut host = Fake::default();
    let mut a = winrec::Asker::default();
    a.poll(&mut host, &panes);
    a.on_channel(&mut host, &opened(701));
    let n = a.on_channel(
        &mut host,
        &ChannelEvent::Data(
            701,
            Msg::Refused {
                session: 0,
                pane: 0,
                sentence: winrec::MALFORMED.into(),
            }
            .encode(),
        ),
    );
    assert!(n.is_empty(), "{n:?}");
    assert_eq!(a.count(), 0);
}

/// The facts of an ssh pane as the host sends them (API 1.6).
fn ssh_via(pane: u64, marks: &str) -> crabitty_plugin_rpc::hosts::PaneVia {
    crabitty_plugin_rpc::hosts::PaneVia {
        run: SSH_RUN.into(),
        pane,
        alias: "db1".into(),
        env: None,
        target: Some("root@db1.example:2222".into()),
        jump: Some("bastion".into()),
        group: Some("clients".into()),
        marks: marks.into(),
        source: "io.zerkersec.ssh-manager".into(),
    }
}

fn ssh_command(svc: &mut Service, host: &mut Fake, capture: u64, pane: u64, cmd: u64) {
    use crabitty_plugin_rpc::capture::{CaptureEvent, CommandBegin, CommandEnd, EndState};
    let batch = vec![
        CaptureEvent::Begin(Box::new(CommandBegin {
            capture,
            run: SSH_RUN.into(),
            pane,
            tab: 1,
            window: 1,
            cmd,
            command: Some("psql -c 'select 1'".into()),
            cwd: Some("/var/lib".into()),
            host: Some("db1".into()),
            started: 1000,
            cols: 80,
            rows: 24,
            ..CommandBegin::default()
        })),
        CaptureEvent::End(CommandEnd {
            capture,
            pane,
            state: EndState::Finished,
            exit: Some(0),
            finished: 2000,
            total_bytes: 0,
            typed_by: vec!["local".into()],
        }),
    ];
    returned(svc.handle(
        host,
        crabitty_plugin_rpc::capture::names::ON_CAPTURE_EVENTS,
        &(batch,).to_bytes(),
    ));
    if let Some(rec) = svc.recorder_mut() {
        rec.write_held();
    }
}

// Broken, this would show the session daemon's instance (which logs the
// panes of session windows) not taking the facts of an ssh pane, writing
// its commands without the `remote` record right after their `begin`, a
// change of the marks mode rewriting a record already written, or the
// facts kept after the pane closed.
#[test]
fn the_daemon_instance_writes_what_the_terminal_knows_of_an_ssh_pane() {
    let dir = common::temp_dir("ssh-daemon");
    let mut host = Fake {
        run_info: true,
        ..Fake::default()
    };
    let mut svc = Service::new(&dir);
    returned(svc.handle(&mut host, "guest.activate", &common::activation()));
    let r = svc.handle(
        &mut host,
        crabitty_plugin_rpc::hosts::names::ON_PANE_VIA,
        &(vec![ssh_via(31, "injected")],).to_bytes(),
    );
    assert!(returned(r).is_empty());
    assert_eq!(svc.recorder().unwrap().via_count(), 1);
    ssh_command(&mut svc, &mut host, 1, 31, 1);
    returned(svc.handle(
        &mut host,
        crabitty_plugin_rpc::hosts::names::ON_PANE_VIA,
        &(vec![ssh_via(31, "fallback-enter")],).to_bytes(),
    ));
    ssh_command(&mut svc, &mut host, 2, 31, 2);
    // A pane of the same session without facts.
    ssh_command(&mut svc, &mut host, 3, 32, 1);
    events(&mut svc, &mut host, &[Event::PaneClosed(31)]);
    assert_eq!(svc.recorder().unwrap().via_count(), 0);
    svc.quit(&mut host);

    let recs = common::chain_records(&dir.join("log2"));
    let session = recs.iter().find(|r| r.kind == "session").unwrap();
    assert_eq!(session.str("host_kind"), Some("daemon"));
    let trail: Vec<(String, u64, u64)> = recs
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "begin" | "remote" | "command"))
        .map(|r| {
            (
                r.kind.clone(),
                r.u64("pane").unwrap_or(0),
                r.u64("cmd").unwrap_or(0),
            )
        })
        .collect();
    let t = |k: &str, p: u64, c: u64| (k.to_owned(), p, c);
    assert_eq!(
        trail,
        [
            t("begin", 31, 1),
            t("remote", 31, 1),
            t("command", 31, 1),
            t("begin", 31, 2),
            t("remote", 31, 2),
            t("command", 31, 2),
            t("begin", 32, 1),
            t("command", 32, 1),
        ]
    );
    let marks: Vec<String> = recs
        .iter()
        .filter(|r| r.kind == "remote")
        .map(|r| {
            let x = crabitty_plugin_audit_log::record::body2::Remote::decode(r).unwrap();
            assert_eq!(x.via.alias, "db1");
            assert_eq!(x.via.target.as_deref(), Some("root@db1.example:2222"));
            assert_eq!(x.via.jump.as_deref(), Some("bastion"));
            assert_eq!(x.run, SSH_RUN);
            x.via.marks
        })
        .collect();
    assert_eq!(marks, ["injected", "fallback-enter"]);
    let report = verify::verify_folder(&dir, &|_| Options::default()).expect("the folder reads");
    assert!(report.ok(), "{report}");
    for c in &report.chains {
        assert_eq!(c.report.findings_total, 0, "{}", c.report);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
