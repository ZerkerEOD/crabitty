//! The `audit` channel in-process: the serving side behind the service's
//! channel exports (who may read, `access` records, the limits, malformed
//! requests), and the reading side against a server that lies.

mod common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crabitty_plugin_audit_log::proto::{
    self, Code, HelloInfo, MAX_ANSWER, Reply, Request, WireDetails,
};
use crabitty_plugin_audit_log::query::{Filter, Hits, ProofState};
use crabitty_plugin_audit_log::record::Record;
use crabitty_plugin_audit_log::remote::{QueryApi, SourceState};
use crabitty_plugin_audit_log::service::{Filter as ListFilter, Host, Service};
use crabitty_plugin_audit_log::wit::{self, Event};
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::remote::{
    ChannelEvent, ChannelOpened, ChannelPeer, ClientRole, CloseReason, names,
};
use crabitty_plugin_rpc::value::{Bytes, Value};

/// A host that remembers what the plugin sent and closed.
#[derive(Default)]
struct Fake {
    secrets: BTreeMap<String, String>,
    sent: Vec<(u64, Vec<u8>)>,
    closed: Vec<u64>,
    timers: BTreeMap<u64, u32>,
    next_timer: u64,
    /// Sends refused `limited` before one goes through.
    limited: usize,
    next_chan: u64,
    opened_hosts: Vec<Option<String>>,
    close_detail: Option<String>,
}

impl Fake {
    fn fast_timer(&self) -> Option<u64> {
        self.timers
            .iter()
            .find(|(_, d)| **d == 100)
            .map(|(id, _)| *id)
    }

    /// The messages sent on `chan`, decoded.
    fn replies(&self, chan: u64) -> Vec<(u32, Reply)> {
        self.sent
            .iter()
            .filter(|(c, _)| *c == chan)
            .map(|(_, b)| proto::decode_reply(b).expect("a valid answer"))
            .collect()
    }
}

impl Host for Fake {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let ok = || Ok::<(), WitError>(()).to_bytes();
        Ok(match name {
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
                wit::encode_key_values(&[], &mut w);
                w
            }
            "timers.start" => {
                let (d, _) = <(u32, bool)>::from_bytes(args).unwrap();
                self.next_timer += 1;
                self.timers.insert(self.next_timer, d);
                Ok::<u64, WitError>(self.next_timer).to_bytes()
            }
            "timers.cancel" => {
                let (id,) = <(u64,)>::from_bytes(args).unwrap();
                self.timers.remove(&id);
                Vec::new()
            }
            n if n == names::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                assert!(b.len() <= 64 << 10, "a channel message is at most 64 KiB");
                if self.limited > 0 {
                    self.limited -= 1;
                    return Ok(Err::<(), WitError>(WitError::Limited).to_bytes());
                }
                self.sent.push((c, b));
                ok()
            }
            n if n == names::CHANNELS_CLOSE => {
                let (c,) = <(u64,)>::from_bytes(args).unwrap();
                self.closed.push(c);
                Vec::new()
            }
            "channels3.open-host" => {
                let (h, _, _) = <(Option<String>, String, String)>::from_bytes(args).unwrap();
                self.opened_hosts.push(h);
                self.next_chan += 1;
                Ok::<u64, WitError>(700 + self.next_chan).to_bytes()
            }
            "channels4.open-host-quiet" => {
                let (h, _, _, _) = <(String, String, String, u32)>::from_bytes(args).unwrap();
                self.opened_hosts.push(Some(h));
                self.next_chan += 1;
                Ok::<u64, WitError>(700 + self.next_chan).to_bytes()
            }
            "channels3.close-detail" => self.close_detail.take().to_bytes(),
            "log.write" => Vec::new(),
            _ => ok(),
        })
    }
}

const CHAN: u64 = 41;

/// An activated service over `dir` with `n` logged commands (long lines
/// when `long`).
fn service(tag: &str, n: u64, long: bool) -> (Service, Fake, std::path::PathBuf) {
    let dir = common::temp_dir(tag);
    let mut host = Fake::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &common::activation());
    let events: Vec<Event> = (0..n)
        .map(|i| {
            let line = if long {
                format!("echo {i} {}", "lorem ipsum ".repeat(250))
            } else {
                format!("make target-{i}")
            };
            Event::CommandFinished(wit::Command {
                pane: 1 + i % 3,
                command_line: Some(line),
                started: Some(common::T0 + i * 10),
                finished: common::T0 + i * 10 + 5,
                exit_code: Some(0),
                ..Default::default()
            })
        })
        .collect();
    for chunk in events.chunks(100) {
        svc.handle(&mut host, "guest.on-events", &wit::encode_batch(chunk));
    }
    (svc, host, dir)
}

fn peer(svc: &mut Service, host: &mut Fake, chan: u64, admin: bool) {
    svc.handle(
        host,
        names::ON_CHANNEL_PEER,
        &(ChannelPeer { chan, admin },).to_bytes(),
    );
}

fn event(svc: &mut Service, host: &mut Fake, e: ChannelEvent) {
    svc.handle(host, names::ON_CHANNEL, &(e,).to_bytes());
}

fn open(svc: &mut Service, host: &mut Fake, chan: u64, role: ClientRole) {
    event(
        svc,
        host,
        ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 9,
            role,
            name: "audit".into(),
        }),
    );
}

fn ask(svc: &mut Service, host: &mut Fake, chan: u64, id: u32, req: &Request) {
    event(
        svc,
        host,
        ChannelEvent::Data(chan, proto::encode_request(id, req)),
    );
}

/// Ticks the fast timer until `done` (at most 20 s).
fn pump(svc: &mut Service, host: &mut Fake, done: impl Fn(&Fake) -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !done(host) {
        assert!(Instant::now() < until, "no answer in time");
        if let Some(t) = host.fast_timer() {
            svc.handle(host, "guest.on-timer", &t.to_bytes());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn access(dir: &std::path::Path) -> Vec<Record> {
    common::chain_records(&dir.join("log2"))
        .into_iter()
        .filter(|r| r.kind == "access")
        .collect()
}

fn search(limit: u32) -> Request {
    Request::Search {
        filter: Filter::default(),
        cursor: None,
        limit,
    }
}

#[test]
fn non_admin_peer_refused() {
    let (mut svc, mut host, dir) = service("ch-nonadmin", 3, false);
    peer(&mut svc, &mut host, CHAN, false);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    let r = host.replies(CHAN);
    assert_eq!(r.len(), 1);
    match &r[0].1 {
        Reply::Error(Code::Refused, s) => {
            assert!(
                s.starts_with("Only an administrator connection can read the audit log of "),
                "{s}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(host.closed, vec![CHAN]);
    // A read-only admin is refused too (the host's `readonly = "deny"`
    // already keeps it away).
    peer(&mut svc, &mut host, CHAN + 1, true);
    open(&mut svc, &mut host, CHAN + 1, ClientRole::ReadOnly);
    assert_eq!(host.closed, vec![CHAN, CHAN + 1]);
    // Its requests are never answered.
    ask(&mut svc, &mut host, CHAN, 1, &search(5));
    assert_eq!(host.replies(CHAN).len(), 1);
    svc.handle(&mut host, "guest.deactivate", &[]);
    let a = access(&dir);
    assert_eq!(a.len(), 4);
    assert_eq!(a[0].str("peer"), Some("not-admin"));
    assert_eq!(a[1].str("ended"), Some("refused"));
}

#[test]
fn no_peer_call_means_refused() {
    let (mut svc, mut host, dir) = service("ch-nopeer", 1, false);
    // An older host sends no `on-channel-peer`.
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    assert!(matches!(
        host.replies(CHAN)[0].1,
        Reply::Error(Code::Refused, _)
    ));
    assert_eq!(host.closed, vec![CHAN]);
    svc.handle(&mut host, "guest.deactivate", &[]);
    let a = access(&dir);
    assert_eq!(a[0].str("peer"), Some("unknown"));
    assert_eq!(a[0].get("admin"), Some(&record_b(false)));
}

fn record_b(b: bool) -> crabitty_plugin_audit_log::record::Val {
    crabitty_plugin_audit_log::record::Val::B(b)
}

#[test]
fn access_record_written_on_open_and_close() {
    let (mut svc, mut host, dir) = service("ch-access", 5, false);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    ask(&mut svc, &mut host, CHAN, 1, &Request::Hello(vec![1]));
    let r = host.replies(CHAN);
    match &r[0] {
        (1, Reply::Hello(h)) => {
            assert_eq!(h.proto, 1);
            assert!(h.public_key.is_some());
            assert!(h.chains.contains(&"log2".to_owned()));
        }
        other => panic!("{other:?}"),
    }
    ask(&mut svc, &mut host, CHAN, 2, &search(10));
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() >= 2);
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Closed(CHAN, CloseReason::Normal),
    );
    svc.handle(&mut host, "guest.deactivate", &[]);
    let a = access(&dir);
    assert_eq!(a.len(), 2);
    assert_eq!(a[0].str("event"), Some("opened"));
    assert_eq!(a[0].str("peer"), Some("admin"));
    assert_eq!(
        a[0].get("ended"),
        Some(&crabitty_plugin_audit_log::record::Val::Null)
    );
    assert_eq!(a[1].str("event"), Some("closed"));
    assert_eq!(a[1].u64("requests"), Some(2));
    let sent: u64 = host.sent.iter().map(|(_, b)| b.len() as u64).sum();
    assert_eq!(a[1].u64("bytes"), Some(sent));
    assert_eq!(a[1].str("ended"), Some("normal"));
}

#[test]
fn unknown_op_unsupported() {
    let (mut svc, mut host, _dir) = service("ch-unknown", 1, false);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    let mut m = Vec::new();
    m.extend_from_slice(&[proto::MAGIC, proto::PROTO]);
    7u32.encode(&mut m);
    m.push(0x33);
    event(&mut svc, &mut host, ChannelEvent::Data(CHAN, m));
    assert!(matches!(
        host.replies(CHAN)[0],
        (7, Reply::Error(Code::Unsupported, _))
    ));
    // The channel stays open and answers.
    ask(&mut svc, &mut host, CHAN, 8, &Request::Hello(vec![1]));
    assert!(matches!(host.replies(CHAN)[1], (8, Reply::Hello(_))));
    assert!(host.closed.is_empty());
}

#[test]
fn page_never_exceeds_48k() {
    let (mut svc, mut host, _dir) = service("ch-48k", 120, true);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    let mut cursor = None;
    let mut seen = Vec::new();
    let mut id = 0;
    loop {
        id += 1;
        let n = host.replies(CHAN).len();
        ask(
            &mut svc,
            &mut host,
            CHAN,
            id,
            &Request::Search {
                filter: Filter::default(),
                cursor: cursor.clone(),
                limit: 500,
            },
        );
        pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
        let (_, b) = host.sent.last().unwrap();
        assert!(b.len() <= MAX_ANSWER, "{}", b.len());
        let Reply::Hits(Hits { rows, next, .. }) = host.replies(CHAN).pop().unwrap().1 else {
            panic!("not hits");
        };
        assert!(rows.len() < 120, "a page holds what fits");
        seen.extend(rows.into_iter().map(|r| r.id));
        match next {
            Some(n) => cursor = Some(n),
            None => break,
        }
    }
    let mut u = seen.clone();
    u.sort();
    u.dedup();
    assert_eq!(u.len(), seen.len(), "no row twice");
    assert_eq!(seen.len(), 120, "every row once");
    // A details answer of a long record fits too, with its proof.
    ask(
        &mut svc,
        &mut host,
        CHAN,
        900,
        &Request::Details(seen[0].clone()),
    );
    pump(&mut svc, &mut host, |h| {
        h.replies(CHAN).iter().any(|(i, _)| *i == 900)
    });
    assert!(host.sent.iter().all(|(_, b)| b.len() <= MAX_ANSWER));
}

#[test]
fn fifth_request_is_busy() {
    let (mut svc, mut host, _dir) = service("ch-busy", 200, false);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    // The answers cannot leave: four stay open.
    host.limited = usize::MAX;
    for id in 1..=5 {
        ask(&mut svc, &mut host, CHAN, id, &search(1));
    }
    host.limited = 0;
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() >= 5);
    let r = host.replies(CHAN);
    assert!(
        r.iter()
            .any(|x| matches!(x, (5, Reply::Error(Code::Busy, _)))),
        "{r:?}"
    );
    for id in 1..=4 {
        assert!(
            r.iter()
                .any(|(i, a)| *i == id && matches!(a, Reply::Hits(_))),
            "{id}"
        );
    }
    // A request id that is open is not asked twice.
    host.limited = usize::MAX;
    ask(&mut svc, &mut host, CHAN, 50, &search(1));
    ask(&mut svc, &mut host, CHAN, 50, &search(1));
    host.limited = 0;
    pump(&mut svc, &mut host, |h| {
        h.replies(CHAN).iter().filter(|(i, _)| *i == 50).count() >= 2
    });
    assert!(
        host.replies(CHAN)
            .iter()
            .any(|x| matches!(x, (50, Reply::Error(Code::Malformed, _))))
    );
}

#[test]
fn no_op_writes_but_access() {
    let (mut svc, mut host, dir) = service("ch-readonly", 20, false);
    let before = common::chain_records(&dir.join("log2")).len();
    let settings_before = std::fs::read_dir(&dir).unwrap().count();
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    ask(&mut svc, &mut host, CHAN, 1, &search(5));
    pump(&mut svc, &mut host, |h| !h.replies(CHAN).is_empty());
    let Reply::Hits(h) = host.replies(CHAN)[0].1.clone() else {
        panic!()
    };
    let row = h.rows[0].clone();
    let reqs = [
        Request::Hello(vec![1]),
        Request::Timeline {
            run: row.run.clone(),
            pane: row.pane,
            at: crabitty_plugin_audit_log::query::At::Newest,
            before: 5,
            after: 0,
        },
        Request::Details(row.id.clone()),
        Request::Output {
            row: row.id.clone(),
            from: 0,
            max: 1000,
        },
        Request::Panes {
            from: None,
            to: None,
        },
        Request::Verify,
        Request::Cancel(99),
    ];
    for (i, r) in reqs.iter().enumerate() {
        let n = host.replies(CHAN).len();
        ask(&mut svc, &mut host, CHAN, 10 + i as u32, r);
        pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    }
    event(
        &mut svc,
        &mut host,
        ChannelEvent::Closed(CHAN, CloseReason::Detached),
    );
    let after = common::chain_records(&dir.join("log2"));
    let added: Vec<&str> = after[before..].iter().map(|r| r.kind.as_str()).collect();
    assert!(
        added.iter().all(|k| *k == "access"),
        "only access records: {added:?}"
    );
    assert_eq!(added.len(), 2);
    // Nothing new in the data folder but the index of the reader.
    let now: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(now.len() <= settings_before + 1, "{now:?}");
}

#[test]
fn malformed_requests_close_the_channel() {
    let (mut svc, mut host, dir) = service("ch-malformed", 1, false);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    let mut bad_details = proto::encode_request(3, &Request::Details("x".into()));
    bad_details.push(0);
    for m in [vec![0u8, 1, 2], vec![0x41, 1, 2, 4, 0xff], bad_details] {
        event(&mut svc, &mut host, ChannelEvent::Data(CHAN, m));
    }
    let r = host.replies(CHAN);
    assert_eq!(r.len(), 3);
    assert!(
        r.iter()
            .all(|(_, a)| matches!(a, Reply::Error(Code::Malformed, _)))
    );
    assert_eq!(host.closed, vec![CHAN]);
    // Two in a row then a good one: the count starts again.
    peer(&mut svc, &mut host, CHAN + 1, true);
    open(&mut svc, &mut host, CHAN + 1, ClientRole::ReadWrite);
    for _ in 0..2 {
        event(&mut svc, &mut host, ChannelEvent::Data(CHAN + 1, vec![9]));
    }
    ask(&mut svc, &mut host, CHAN + 1, 1, &Request::Hello(vec![1]));
    event(&mut svc, &mut host, ChannelEvent::Data(CHAN + 1, vec![9]));
    assert_eq!(host.closed, vec![CHAN]);
    svc.handle(&mut host, "guest.deactivate", &[]);
    let a = access(&dir);
    assert_eq!(a[1].str("ended"), Some("malformed"));
}

// ------------------------------------------------- the reading side

/// A client with one host whose channel is open and greeted.
fn client(tag: &str) -> (QueryApi, Fake, std::path::PathBuf, u64) {
    let dir = common::temp_dir(tag);
    let mut host = Fake::default();
    let mut api = QueryApi::new(&dir);
    api.add_host(&mut host, "prox1").unwrap();
    let chan = 700 + host.next_chan;
    api.on_channel(
        &mut host,
        &ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: "audit".into(),
        }),
    );
    // The client said hello.
    let (_, b) = host.sent.last().unwrap();
    assert!(matches!(
        proto::decode_request(b),
        Ok((_, Request::Hello(_)))
    ));
    (api, host, dir, chan)
}

fn hello(key: &[u8; 32], machine: &str) -> Vec<u8> {
    proto::encode_reply(
        0,
        &Reply::Hello(HelloInfo {
            proto: 1,
            plugin_version: "0.2.0".into(),
            machine: Some(machine.into()),
            user: Some("root".into()),
            chains: vec!["log2".into()],
            public_key: Some(crabitty_plugin_audit_log::chain::hex(key)),
            anchor: None,
            can: vec![],
        }),
    )
}

#[test]
fn a_hostile_server_cannot_make_the_client_misbehave() {
    let (mut api, mut host, dir, chan) = client("ch-hostile");
    api.on_channel(
        &mut host,
        &ChannelEvent::Data(chan, hello(&[3; 32], "\x1b]0;pwn\x07../../etc\u{202e}x")),
    );
    let src = api
        .sources()
        .into_iter()
        .find(|s| s.id == "host:prox1")
        .unwrap();
    assert_eq!(src.state, SourceState::Ready);
    let m = src.machine.unwrap();
    assert!(
        !m.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{m:?}"
    );
    // Only the pin and the machine name were written, under names the
    // alias cannot shape, and the name cleaned of what it sent.
    let mut kept: Vec<String> = std::fs::read_dir(dir.join("remotes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    kept.sort();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert!(
        kept.iter().any(|n| n.len() == 68 && n.ends_with(".pin"))
            && kept.iter().any(|n| n.len() == 69 && n.ends_with(".name")),
        "{kept:?}"
    );
    let name = crabitty_plugin_audit_log::remote::read_learned(&dir, "prox1").unwrap();
    assert!(
        !name.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{name:?}"
    );
    let sources = vec!["host:prox1".to_owned()];
    // Ask a search; find the request id the client used.
    let page = api.search(&mut host, &sources, &Filter::default(), None, 10);
    assert!(page.pending);
    let (_, b) = host.sent.last().unwrap();
    let (rid, _) = proto::decode_request(b).unwrap();
    // 1: an answer to a request never made is ignored.
    let fine = proto::encode_reply(
        rid + 1000,
        &Reply::Hits(Hits {
            rows: vec![],
            next: None,
            done: true,
            note: None,
        }),
    );
    api.on_channel(&mut host, &ChannelEvent::Data(chan, fine));
    assert!(
        api.search(&mut host, &sources, &Filter::default(), None, 10)
            .pending
    );
    // 2: a row whose id is a path, a count over the bound, a string over
    // its bound: none decodes, and three in a row end the source.
    let mut row = crabitty_plugin_audit_log::query::Row {
        id: "local|log2|0|5".into(),
        kind: crabitty_plugin_audit_log::query::RowKind::Command,
        at: 1,
        ended: Some(2),
        exit: Some(0),
        run: String::new(),
        pane: 1,
        cmd: 1,
        state: None,
        command: Some("ls \x1b]52;c;ZXZpbA==\x07\u{202e}x".into()),
        cwd: None,
        host: None,
        user: None,
        session_name: None,
        window_title: None,
        tab_title: None,
        elevated: None,
        elevated_by: None,
        out: None,
        text: None,
        excerpt: None,
        parent: None,
        via: None,
    };
    let enc = |rows: Vec<crabitty_plugin_audit_log::query::Row>| {
        proto::encode_reply(
            rid,
            &Reply::Hits(Hits {
                rows,
                next: None,
                done: true,
                note: None,
            }),
        )
    };
    let mut path = row.clone();
    path.id = "local|../../x|0|5".into();
    let mut long = row.clone();
    long.host = Some("h".repeat(300));
    let mut count = enc(vec![row.clone()]);
    // The row count says 501 (one byte of LEB128 before it: the magic,
    // version, id and op come first).
    let at = 2 + rid.to_bytes().len() + 1;
    count[at] = 0xf5;
    count.insert(at + 1, 0x03);
    for bad in [enc(vec![path]), enc(vec![long]), count] {
        assert!(proto::decode_reply(&bad).is_err());
        api.on_channel(&mut host, &ChannelEvent::Data(chan, bad));
    }
    let src = api
        .sources()
        .into_iter()
        .find(|s| s.id == "host:prox1")
        .unwrap();
    assert!(
        matches!(&src.state, SourceState::Failed(s) if s.contains("could not be read")),
        "{:?}",
        src.state
    );
    assert!(host.closed.contains(&chan));
    // A fresh client: a row with control characters is cleaned before
    // anyone sees it; an answer with junk after it is refused.
    let (mut api, mut host, _dir, chan) = client("ch-hostile2");
    api.on_channel(&mut host, &ChannelEvent::Data(chan, hello(&[3; 32], "m")));
    api.search(&mut host, &sources, &Filter::default(), None, 10);
    let (_, b) = host.sent.last().unwrap();
    let (rid, _) = proto::decode_request(b).unwrap();
    let mut junk = proto::encode_reply(
        rid,
        &Reply::Hits(Hits {
            rows: vec![],
            next: None,
            done: true,
            note: None,
        }),
    );
    junk.push(0);
    assert!(proto::decode_reply(&junk).is_err());
    row.id = "local|log2|0|5".into();
    let good = proto::encode_reply(
        rid,
        &Reply::Hits(Hits {
            rows: vec![row],
            next: None,
            done: true,
            note: Some("\x1b[2Jnote".into()),
        }),
    );
    api.on_channel(&mut host, &ChannelEvent::Data(chan, good));
    let page = api.search(&mut host, &sources, &Filter::default(), None, 10);
    assert_eq!(page.rows.len(), 1);
    let c = page.rows[0].1.command.clone().unwrap();
    assert!(
        !c.chars().any(|x| x.is_control() || x == '\u{202e}'),
        "{c:?}"
    );
    // 3: a details answer whose proof does not link is not verified, and
    // what is shown comes from the proof's own first line.
    let d = WireDetails {
        id: "local|log2|0|5".into(),
        seq: 4,
        lines: vec!["{\"not\":\"a record\"}".into()],
        state: ProofState::NotSignedYet,
        remote: None,
        parent: None,
    };
    assert!(crabitty_plugin_audit_log::remote::details_view(&d, Some(&[3; 32]), "x").is_err());
}

/// The `proto` fuzz target's seeds (and regressions), each cut short at
/// every length and with bytes flipped: never a panic, every answer within
/// 48 KiB and readable by the reading side.
#[test]
fn proto_fuzz_seeds_replay() {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    let mut n = 0;
    for dir in ["seeds/proto", "regressions/proto"] {
        let Ok(rd) = std::fs::read_dir(base.join(dir)) else {
            continue;
        };
        for e in rd {
            let b = std::fs::read(e.unwrap().path()).unwrap();
            n += 1;
            crabitty_plugin_audit_log::fuzz::proto(&b);
            for cut in 0..b.len() {
                crabitty_plugin_audit_log::fuzz::proto(&b[..cut]);
            }
            for i in 0..b.len() {
                for x in [0x01u8, 0x80, 0xff] {
                    let mut m = b.clone();
                    m[i] ^= x;
                    crabitty_plugin_audit_log::fuzz::proto(&m);
                }
            }
        }
    }
    assert!(n >= 10, "the seeds are there");
}

/// The rows the record list over `dir` shows for `filter`, as the list in a
/// window of that folder reads them (every page).
fn list_ids(dir: &std::path::Path, filter: &ListFilter) -> Vec<String> {
    use crabitty_plugin_audit_log::clock::LocalTime;
    use crabitty_plugin_audit_log::pager::{self, Chain, View};
    use crabitty_plugin_audit_log::store::DirStore;
    let names = crabitty_plugin_audit_log::folder::chains(dir).unwrap();
    let stores: Vec<(String, DirStore)> = names
        .into_iter()
        .map(|n| {
            let st = DirStore::open_existing(&dir.join(&n)).unwrap();
            (n, st)
        })
        .collect();
    let chains: Vec<Chain<'_>> = stores
        .iter()
        .map(|(n, st)| Chain {
            name: n,
            store: st,
            foreign: &[],
        })
        .collect();
    let local = LocalTime::unknown();
    let view = View {
        filter,
        local: &local,
        now: common::T0,
        running: None,
    };
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let p = pager::page(&chains, cursor.as_ref(), &view, 500).unwrap();
        out.extend(p.rows.into_iter().map(|r| r.id));
        match p.next {
            Some(n) => cursor = Some(n),
            None => return out,
        }
    }
}

fn records(cursor: Option<String>, filter: &ListFilter) -> Request {
    Request::Records {
        filter: filter.clone(),
        cursor,
        limit: 500,
    }
}

#[test]
fn records_pages_carry_the_list_rows_within_48k() {
    let (mut svc, mut host, dir) = service("ch-records", 120, true);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    ask(&mut svc, &mut host, CHAN, 1, &Request::Hello(vec![1]));
    let Reply::Hello(h) = host.replies(CHAN)[0].1.clone() else {
        panic!("no hello");
    };
    assert!(h.can.contains(&"records".to_owned()), "{:?}", h.can);
    let filter = ListFilter::default();
    let mut cursor = None;
    let mut seen = Vec::new();
    let mut pages = 0;
    loop {
        pages += 1;
        let n = host.replies(CHAN).len();
        ask(
            &mut svc,
            &mut host,
            CHAN,
            1 + pages,
            &records(cursor.clone(), &filter),
        );
        pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
        let (_, b) = host.sent.last().unwrap();
        assert!(b.len() <= MAX_ANSWER, "{}", b.len());
        let Reply::Records(p) = host.replies(CHAN).pop().unwrap().1 else {
            panic!("not records");
        };
        assert!(!p.rows.is_empty());
        // Every row is a position in the service's log, as its list names it.
        assert!(p.rows.iter().all(|r| r.row.id.starts_with("local|log2|")));
        seen.extend(p.rows.into_iter().map(|r| r.row.id));
        match p.next {
            Some(n) => cursor = Some(n),
            None => break,
        }
    }
    assert!(pages >= 2, "long rows take several answers");
    // The rows the service's own list shows, each once, in its order.
    assert_eq!(seen, list_ids(&dir, &filter));
    // The commands, the run's row, the access record of this channel.
    assert_eq!(seen.len(), 122, "{seen:?}");
    // A filter is the list's own: only failed commands are none here.
    let failed = ListFilter {
        exit: "failed".into(),
        ..ListFilter::default()
    };
    let n = host.replies(CHAN).len();
    ask(&mut svc, &mut host, CHAN, 500, &records(None, &failed));
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    let Reply::Records(p) = host.replies(CHAN).pop().unwrap().1 else {
        panic!("not records");
    };
    assert!(p.rows.is_empty() && p.next.is_none(), "{p:?}");
}

#[test]
fn an_export_reads_the_services_own_chain_byte_for_byte_within_48k() {
    use crabitty_plugin_audit_log::export::MAX_PART_BYTES;
    let (mut svc, mut host, dir) = service("ch-export", 120, true);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    ask(&mut svc, &mut host, CHAN, 1, &Request::Hello(vec![1]));
    let Reply::Hello(h) = host.replies(CHAN)[0].1.clone() else {
        panic!("no hello");
    };
    assert!(h.can.contains(&"export".to_owned()), "{:?}", h.can);
    let mut cursor = None;
    let mut bytes = Vec::new();
    let mut chain: Option<String> = None;
    let mut pages = 0u32;
    loop {
        pages += 1;
        let n = host.replies(CHAN).len();
        ask(
            &mut svc,
            &mut host,
            CHAN,
            1 + pages,
            &Request::Export {
                cursor: cursor.clone(),
                max: MAX_PART_BYTES as u32,
            },
        );
        pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
        let (_, b) = host.sent.last().unwrap();
        assert!(b.len() <= MAX_ANSWER, "{}", b.len());
        let Reply::Export(p) = host.replies(CHAN).pop().unwrap().1 else {
            panic!("not an export page");
        };
        assert!(!p.cut);
        chain.get_or_insert(p.chain);
        bytes.extend_from_slice(&p.bytes);
        match p.next {
            Some(n) => cursor = Some(n),
            None => break,
        }
        assert!(pages < 10_000);
    }
    assert!(pages >= 2, "a long log takes several answers");
    // The chain's segments, in order, as they are on the disk at the
    // end (the channel's own access record may be newer than the last
    // page: the export ends at what was there when it was read).
    let folder = dir.join(chain.expect("a page names its chain"));
    let mut names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("seg-"))
        .collect();
    names.sort();
    let mut disk = Vec::new();
    for n in names {
        disk.extend_from_slice(&std::fs::read(folder.join(n)).unwrap());
    }
    assert!(disk.starts_with(&bytes), "the pages are the chain's bytes");
    assert!(bytes.ends_with(b"\n"));
    assert!(bytes.len() > MAX_PART_BYTES);
}

#[test]
fn a_records_cursor_not_kept_is_gone_and_another_filter_is_refused() {
    let (mut svc, mut host, _dir) = service("ch-records-gone", 30, false);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    let filter = ListFilter::default();
    ask(
        &mut svc,
        &mut host,
        CHAN,
        1,
        &records(Some("l999".into()), &filter),
    );
    pump(&mut svc, &mut host, |h| !h.replies(CHAN).is_empty());
    match &host.replies(CHAN)[0] {
        (1, Reply::Error(Code::Gone, s)) => {
            assert_eq!(s, crabitty_plugin_audit_log::records::PAGE_GONE)
        }
        other => panic!("{other:?}"),
    }
    ask(
        &mut svc,
        &mut host,
        CHAN,
        2,
        &Request::Records {
            filter: filter.clone(),
            cursor: None,
            limit: 1,
        },
    );
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() >= 2);
    let Reply::Records(p) = host.replies(CHAN)[1].1.clone() else {
        panic!("not records");
    };
    assert_eq!(p.rows.len(), 1);
    let next = p.next.expect("more rows");
    // The same cursor gives the same page.
    for id in [3, 4] {
        ask(
            &mut svc,
            &mut host,
            CHAN,
            id,
            &Request::Records {
                filter: filter.clone(),
                cursor: Some(next.clone()),
                limit: 1,
            },
        );
    }
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() >= 4);
    let r = host.replies(CHAN);
    let page = |id: u32| {
        r.iter()
            .find(|(i, _)| *i == id)
            .map(|(_, a)| a.clone())
            .unwrap()
    };
    // The same cursor gives the same rows (each answer its own next cursor).
    let rows = |a: Reply| match a {
        Reply::Records(p) => p.rows,
        other => panic!("{other:?}"),
    };
    assert_eq!(rows(page(3)), rows(page(4)));
    // With another filter, the cursor is refused.
    let other = ListFilter {
        text: "target".into(),
        ..ListFilter::default()
    };
    ask(&mut svc, &mut host, CHAN, 5, &records(Some(next), &other));
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() >= 5);
    assert!(matches!(
        host.replies(CHAN)[4],
        (5, Reply::Error(Code::Malformed, _))
    ));
    // The channel goes on answering.
    assert!(host.closed.is_empty());
}

// ------------------------------------------- names and connections

fn row_with_via(id: &str, alias: &str) -> crabitty_plugin_audit_log::query::Row {
    use crabitty_plugin_audit_log::query::{Row, RowKind, RowVia};
    Row {
        id: id.into(),
        kind: RowKind::Command,
        at: 5,
        ended: Some(6),
        exit: Some(0),
        run: String::new(),
        pane: 1,
        cmd: 1,
        state: None,
        command: Some("make".into()),
        cwd: Some("/srv".into()),
        host: Some("web1".into()),
        user: None,
        session_name: None,
        window_title: None,
        tab_title: None,
        elevated: None,
        elevated_by: None,
        out: None,
        text: None,
        excerpt: None,
        parent: None,
        via: Some(RowVia {
            alias: alias.into(),
            target: Some("u@web1.example:22".into()),
            group: Some("acme".into()),
        }),
    }
}

#[test]
fn search_in_and_the_via_answers_round_trip_within_their_bounds() {
    // Broken, the names, the connection of a row or a details answer's
    // `remote` line are lost on the wire, op 2 starts carrying names, or
    // a request over its bounds is read.
    let filter = Filter {
        words: vec!["make".into()],
        hosts: vec!["web1".into(), "web1.acme.example".into()],
        via: Some("web1".into()),
        group: Some("acme".into()),
        ..Filter::default()
    };
    let req = Request::SearchIn {
        filter: filter.clone(),
        cursor: Some("c".into()),
        limit: 50,
    };
    let b = proto::encode_request(7, &req);
    assert_eq!(b[3], proto::op::SEARCH_IN);
    assert_eq!(proto::decode_request(&b), Ok((7, req)));
    // Op 2 never carries them: the same filter reads back without.
    let b = proto::encode_request(
        8,
        &Request::Search {
            filter: filter.clone(),
            cursor: None,
            limit: 5,
        },
    );
    assert!(!b.windows(17).any(|w| w == b"web1.acme.example"));
    let Ok((_, Request::Search { filter: f, .. })) = proto::decode_request(&b) else {
        panic!("not a search");
    };
    assert!(f.hosts.is_empty() && f.via.is_none() && f.group.is_none());
    // Bounds: 65 names, a name of 256 bytes.
    for hosts in [
        (0..65).map(|i| format!("h{i}")).collect::<Vec<_>>(),
        vec!["h".repeat(256)],
    ] {
        let mut w = vec![proto::MAGIC, proto::PROTO];
        1u32.encode(&mut w);
        w.push(proto::op::SEARCH_IN);
        Filter::default().encode(&mut w);
        hosts.encode(&mut w);
        None::<String>.encode(&mut w);
        None::<String>.encode(&mut w);
        None::<String>.encode(&mut w);
        5u32.encode(&mut w);
        assert!(matches!(
            proto::decode_request(&w),
            Err(proto::RequestError::Malformed(_))
        ));
    }
    // Answers: rows with their connection; details with the line.
    let hits = Hits {
        rows: vec![row_with_via("local|log2|0|5", "web1")],
        next: None,
        done: true,
        note: None,
    };
    let b = proto::encode_reply(3, &Reply::HitsVia(hits.clone()));
    assert_eq!(
        proto::decode_reply(&b),
        Ok((3, Reply::HitsVia(hits.clone())))
    );
    // Op 2's answer drops the connection.
    let b = proto::encode_reply(3, &Reply::Hits(hits.clone()));
    let Ok((_, Reply::Hits(h))) = proto::decode_reply(&b) else {
        panic!("not hits");
    };
    assert_eq!(h.rows[0].via, None);
    // A connection whose alias breaks the rule does not decode.
    let bad = Hits {
        rows: vec![row_with_via("local|log2|0|5", "-oProxyCommand=x")],
        ..hits.clone()
    };
    assert!(proto::decode_reply(&proto::encode_reply(3, &Reply::HitsVia(bad))).is_err());
    let d = WireDetails {
        id: "local|log2|0|5".into(),
        seq: 4,
        lines: vec!["x".into()],
        state: ProofState::NotSignedYet,
        remote: Some("{\"remote\":1}".into()),
        parent: None,
    };
    let b = proto::encode_reply(4, &Reply::DetailsVia(Box::new(d.clone())));
    assert_eq!(
        proto::decode_reply(&b),
        Ok((4, Reply::DetailsVia(Box::new(d.clone()))))
    );
    let b = proto::encode_reply(4, &Reply::Details(Box::new(d.clone())));
    let Ok((_, Reply::Details(back))) = proto::decode_reply(&b) else {
        panic!("not details");
    };
    assert_eq!(back.remote, None);
    let tl = crabitty_plugin_audit_log::query::Timeline {
        rows: hits.rows.clone(),
        prev: None,
        next: None,
    };
    let b = proto::encode_reply(5, &Reply::TimelineVia(tl.clone()));
    assert_eq!(proto::decode_reply(&b), Ok((5, Reply::TimelineVia(tl))));
}

#[test]
fn the_server_says_search_in_and_narrows_by_names() {
    // Broken, the server does not announce op 11, answers it in op 2's
    // form, or ignores its names.
    let (mut svc, mut host, _dir) = service("ch-search-in", 6, false);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    ask(&mut svc, &mut host, CHAN, 1, &Request::Hello(vec![1]));
    pump(&mut svc, &mut host, |h| !h.replies(CHAN).is_empty());
    let Reply::Hello(h) = host.replies(CHAN).pop().unwrap().1 else {
        panic!("no hello");
    };
    for w in [
        proto::can::SEARCH_IN,
        proto::can::DETAILS_VIA,
        proto::can::TIMELINE_VIA,
    ] {
        assert!(h.can.contains(&w.to_owned()), "{:?}", h.can);
    }
    let search_in = |hosts: Vec<String>| Request::SearchIn {
        filter: Filter {
            hosts,
            ..Filter::default()
        },
        cursor: None,
        limit: 50,
    };
    let n = host.replies(CHAN).len();
    ask(&mut svc, &mut host, CHAN, 2, &search_in(Vec::new()));
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    let Reply::HitsVia(all) = host.replies(CHAN).pop().unwrap().1 else {
        panic!("not the answer of op 11");
    };
    assert!(!all.rows.is_empty());
    let n = host.replies(CHAN).len();
    ask(
        &mut svc,
        &mut host,
        CHAN,
        3,
        &search_in(vec!["no-such-name.example".into()]),
    );
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    let Reply::HitsVia(none) = host.replies(CHAN).pop().unwrap().1 else {
        panic!("not the answer of op 11");
    };
    assert!(none.rows.is_empty(), "{none:?}");
    // Details and timelines in their via form.
    let id = all.rows[0].id.clone();
    let n = host.replies(CHAN).len();
    ask(&mut svc, &mut host, CHAN, 4, &Request::DetailsVia(id));
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    assert!(matches!(
        host.replies(CHAN).pop().unwrap().1,
        Reply::DetailsVia(_)
    ));
    let r = &all.rows[0];
    let n = host.replies(CHAN).len();
    ask(
        &mut svc,
        &mut host,
        CHAN,
        5,
        &Request::TimelineVia {
            run: r.run.clone(),
            pane: r.pane,
            at: crabitty_plugin_audit_log::query::At::Newest,
            before: 5,
            after: 0,
        },
    );
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    assert!(matches!(
        host.replies(CHAN).pop().unwrap().1,
        Reply::TimelineVia(_)
    ));
}

#[test]
fn parents_round_trip_on_ops_11_to_13_within_their_bounds() {
    // Broken, the command a row ran inside is lost on the wire, an answer
    // without the parents bit carries one (an older reader could not
    // decode it), the bit is read on another op, or a parent over its
    // bounds is read.
    use crabitty_plugin_audit_log::query::{RowParent, Timeline};
    let parent = RowParent {
        cmd: 3,
        command: Some("ssh web1".into()),
    };
    let mut entry = row_with_via("local|log2|0|5", "web1");
    entry.parent = Some(parent.clone());
    // Requests: ops 11 to 13 with the bit read back as asked.
    let search = Request::SearchIn {
        filter: Filter::text("make"),
        cursor: None,
        limit: 10,
    };
    for (inner, op) in [
        (search.clone(), proto::op::SEARCH_IN),
        (
            Request::DetailsVia("local|log2|0|5".into()),
            proto::op::DETAILS_VIA,
        ),
        (
            Request::TimelineVia {
                run: String::new(),
                pane: 1,
                at: crabitty_plugin_audit_log::query::At::Newest,
                before: 5,
                after: 0,
            },
            proto::op::TIMELINE_VIA,
        ),
    ] {
        let req = Request::Parents(Box::new(inner));
        let b = proto::encode_request(9, &req);
        assert_eq!(b[3], op | proto::op::PARENTS);
        assert_eq!(proto::decode_request(&b), Ok((9, req)));
    }
    // The bit on op 2 is an op this version does not know.
    let b = proto::encode_request(
        9,
        &Request::Parents(Box::new(Request::Search {
            filter: Filter::text("make"),
            cursor: None,
            limit: 10,
        })),
    );
    assert_eq!(
        proto::decode_request(&b),
        Err(proto::RequestError::Unsupported(9))
    );
    // Answers with the bit carry the parent of each row and of a details.
    let hits = Hits {
        rows: vec![entry.clone()],
        next: None,
        done: true,
        note: None,
    };
    let r = Reply::Parents(Box::new(Reply::HitsVia(hits.clone())));
    let b = proto::encode_reply(3, &r);
    assert_eq!(
        b[3],
        proto::op::SEARCH_IN | proto::op::ANSWER | proto::op::PARENTS
    );
    assert_eq!(proto::decode_reply(&b), Ok((3, r)));
    let tl = Timeline {
        rows: vec![entry.clone()],
        prev: None,
        next: None,
    };
    let r = Reply::Parents(Box::new(Reply::TimelineVia(tl)));
    assert_eq!(proto::decode_reply(&proto::encode_reply(5, &r)), Ok((5, r)));
    let d = WireDetails {
        id: "local|log2|0|5".into(),
        seq: 4,
        lines: vec!["x".into()],
        state: ProofState::NotSignedYet,
        remote: None,
        parent: Some(parent.clone()),
    };
    let r = Reply::Parents(Box::new(Reply::DetailsVia(Box::new(d.clone()))));
    assert_eq!(proto::decode_reply(&proto::encode_reply(4, &r)), Ok((4, r)));
    // Without the bit: the answer an older reader reads, no parent.
    let Ok((_, Reply::HitsVia(h))) =
        proto::decode_reply(&proto::encode_reply(3, &Reply::HitsVia(hits.clone())))
    else {
        panic!("not hits");
    };
    assert_eq!(h.rows[0].parent, None);
    assert_eq!(h.rows[0].via, entry.via);
    let Ok((_, Reply::DetailsVia(back))) =
        proto::decode_reply(&proto::encode_reply(4, &Reply::DetailsVia(Box::new(d))))
    else {
        panic!("not details");
    };
    assert_eq!(back.parent, None);
    // A long line is cut to its bound when written.
    let mut long = entry.clone();
    long.parent = Some(RowParent {
        cmd: 3,
        command: Some("x".repeat(1000)),
    });
    let r = Reply::Parents(Box::new(Reply::HitsVia(Hits {
        rows: vec![long],
        ..hits.clone()
    })));
    let Ok((_, Reply::Parents(inner))) = proto::decode_reply(&proto::encode_reply(3, &r)) else {
        panic!("not parents");
    };
    let Reply::HitsVia(h) = *inner else {
        panic!("not hits");
    };
    let got = h.rows[0].parent.as_ref().unwrap().command.as_ref().unwrap();
    assert!(got.len() <= 256, "{}", got.len());
    // Bounds when read: a count of 0, a line over 256 bytes.
    let bad = |cmd: u64, line: &str| {
        let mut w = vec![proto::MAGIC, proto::PROTO];
        3u32.encode(&mut w);
        w.push(proto::op::SEARCH_IN | proto::op::ANSWER | proto::op::PARENTS);
        1u32.encode(&mut w);
        let mut plain = entry.clone();
        plain.via = None;
        plain.encode(&mut w);
        false.encode(&mut w);
        true.encode(&mut w);
        cmd.encode(&mut w);
        Some(line.to_owned()).encode(&mut w);
        None::<String>.encode(&mut w);
        true.encode(&mut w);
        None::<String>.encode(&mut w);
        w
    };
    assert!(proto::decode_reply(&bad(1, "ssh web1")).is_ok());
    assert!(proto::decode_reply(&bad(0, "ssh web1")).is_err());
    assert!(proto::decode_reply(&bad(1, &"h".repeat(257))).is_err());
}

#[test]
fn the_server_says_parents_and_answers_with_them_when_asked() {
    // Broken, the server does not announce parents (a reader never asks),
    // or answers a request with the bit in the form without it (the reader
    // would read every row wrongly).
    let (mut svc, mut host, _dir) = service("ch-parents", 6, false);
    peer(&mut svc, &mut host, CHAN, true);
    open(&mut svc, &mut host, CHAN, ClientRole::ReadWrite);
    ask(&mut svc, &mut host, CHAN, 1, &Request::Hello(vec![1]));
    pump(&mut svc, &mut host, |h| !h.replies(CHAN).is_empty());
    let Reply::Hello(h) = host.replies(CHAN).pop().unwrap().1 else {
        panic!("no hello");
    };
    assert!(
        h.can.contains(&proto::can::PARENTS.to_owned()),
        "{:?}",
        h.can
    );
    let n = host.replies(CHAN).len();
    ask(
        &mut svc,
        &mut host,
        CHAN,
        2,
        &Request::Parents(Box::new(Request::SearchIn {
            filter: Filter::default(),
            cursor: None,
            limit: 50,
        })),
    );
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    let Reply::Parents(inner) = host.replies(CHAN).pop().unwrap().1 else {
        panic!("not the answer with parents");
    };
    let Reply::HitsVia(all) = *inner else {
        panic!("not the answer of op 11");
    };
    assert!(!all.rows.is_empty());
    // The pane's own commands: no parent.
    assert!(all.rows.iter().all(|r| r.parent.is_none()));
    let n = host.replies(CHAN).len();
    ask(
        &mut svc,
        &mut host,
        CHAN,
        3,
        &Request::Parents(Box::new(Request::DetailsVia(all.rows[0].id.clone()))),
    );
    pump(&mut svc, &mut host, |h| h.replies(CHAN).len() > n);
    let Reply::Parents(inner) = host.replies(CHAN).pop().unwrap().1 else {
        panic!("not the answer with parents");
    };
    assert!(matches!(*inner, Reply::DetailsVia(_)));
}
