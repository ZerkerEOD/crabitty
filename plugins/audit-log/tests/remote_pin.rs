//! A host's audit key: pinned at the first `Hello`, kept when it changes
//! until the person accepts the new one, and the key a host's details are
//! checked against.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{T0, other_signer, signer, temp_dir};

use crabitty_plugin_audit_log::chain::{Signer, hex};
use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::proto::{self, HelloInfo, Reply, Request, WireDetails};
use crabitty_plugin_audit_log::query::{Engine, Filter, NoOutput};
use crabitty_plugin_audit_log::record::{self, body2};
use crabitty_plugin_audit_log::remote::{
    self, Got, QueryApi, SourceState, Verdict, details_view, pin_name,
};
use crabitty_plugin_audit_log::service::Host;
use crabitty_plugin_audit_log::store::DirStore;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelOpened, ClientRole, names};
use crabitty_plugin_rpc::value::{Bytes, Value};

#[derive(Default)]
struct Fake {
    sent: Vec<(u64, Vec<u8>)>,
    next_chan: u64,
}

impl Host for Fake {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        Ok(match name {
            n if n == names::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                self.sent.push((c, b));
                Ok::<(), WitError>(()).to_bytes()
            }
            "channels3.open-host" | "channels4.open-host-quiet" => {
                self.next_chan += 1;
                Ok::<u64, WitError>(500 + self.next_chan).to_bytes()
            }
            _ => Ok::<(), WitError>(()).to_bytes(),
        })
    }
}

fn hello(key: &Signer) -> Vec<u8> {
    proto::encode_reply(
        0,
        &Reply::Hello(HelloInfo {
            proto: 1,
            plugin_version: "0.2.0".into(),
            machine: Some("prox1".into()),
            user: None,
            chains: vec!["log2".into()],
            public_key: Some(key.public_hex()),
            anchor: None,
            can: vec![],
        }),
    )
}

/// A QueryApi over `dir` connected to host `prox1` which says `key`.
fn connect(dir: &Path, key: &Signer) -> (QueryApi, Fake, u64) {
    let mut host = Fake::default();
    let mut api = QueryApi::new(dir);
    api.add_host(&mut host, "prox1").unwrap();
    let chan = 500 + host.next_chan;
    api.on_channel(
        &mut host,
        &ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: "audit".into(),
        }),
    );
    api.on_channel(&mut host, &ChannelEvent::Data(chan, hello(key)));
    (api, host, chan)
}

fn state(api: &QueryApi) -> SourceState {
    api.sources()
        .into_iter()
        .find(|s| s.id == "host:prox1")
        .unwrap()
        .state
}

fn pin(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(remote::REMOTES).join(pin_name("prox1"))).unwrap()
}

#[test]
fn first_hello_pins() {
    let dir = temp_dir("pin-first");
    let (api, _, _) = connect(&dir, &signer());
    assert_eq!(state(&api), SourceState::Ready);
    assert_eq!(pin(&dir).trim(), signer().public_hex());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let f = dir.join(remote::REMOTES).join(pin_name("prox1"));
        assert_eq!(
            std::fs::metadata(f).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // The same key next time: still ready, the pin unchanged.
    let (api, _, _) = connect(&dir, &signer());
    assert_eq!(state(&api), SourceState::Ready);
    // A pin's name never carries the alias.
    assert!(!pin_name("../../x").contains('/'));
    assert_eq!(pin_name("a").len(), 68);
}

#[test]
fn a_changed_key_warns_and_keeps_the_old_pin() {
    let dir = temp_dir("pin-changed");
    drop(connect(&dir, &signer()));
    let (mut api, _, _) = connect(&dir, &other_signer());
    assert_eq!(
        state(&api),
        SourceState::KeyChanged("The audit key of prox1 has changed.".into())
    );
    assert_eq!(pin(&dir).trim(), signer().public_hex());
    api.accept_key("prox1").unwrap();
    assert_eq!(state(&api), SourceState::Ready);
    assert_eq!(pin(&dir).trim(), other_signer().public_hex());
    assert!(api.accept_key("not-listed").is_err());
}

/// A host's data folder: a signed chain with commands, then (when
/// `sign`) a checkpoint.
fn host_log(dir: &Path, key: &Signer, sign: bool) -> Engine {
    let clock = ManualClock::new(T0);
    let (mut log, _) = AuditLog::open(
        Box::new(DirStore::new(dir.join("log2")).unwrap()),
        Box::new(clock.clone()),
        LogConfig {
            version: record::V2,
            ..LogConfig::default()
        },
        Some(key.clone()),
    )
    .unwrap();
    for i in 1..=5u64 {
        clock.advance(10);
        let b = body2::Begin {
            run: "00000000000000cc".into(),
            pane: 1,
            cmd: i,
            command: Some(format!("systemctl status unit{i}")),
            started: T0 + i * 10,
            ..Default::default()
        };
        let e = body2::End {
            state: "finished".into(),
            exit: Some(0),
            finished: T0 + i * 10 + 1,
            ..Default::default()
        };
        log.append(&body2::command(&b, &e, &body2::OutRef::off()))
            .unwrap();
    }
    if sign {
        log.checkpoint("periodic").unwrap();
    }
    Engine::new(dir, Arc::new(NoOutput))
}

fn wire(e: &mut Engine, word: &str) -> WireDetails {
    let id = e.search(&Filter::text(word), None, 5).unwrap().rows[0]
        .id
        .clone();
    let d = e.details(&id).unwrap();
    WireDetails {
        id: d.row.id,
        seq: d.seq,
        lines: d.proof.lines,
        state: d.proof.state,
        remote: None,
        parent: None,
    }
}

#[test]
fn details_proof_verifies_with_pinned_key() {
    let dir = temp_dir("pin-verify");
    let remote_data = temp_dir("pin-verify-host");
    let mut e = host_log(&remote_data, &signer(), true);
    let d = wire(&mut e, "unit2");
    // Through the API: the question goes out, the answer comes back, and
    // the proof is checked against the pin.
    let (mut api, mut host, chan) = connect(&dir, &signer());
    assert_eq!(api.details(&mut host, "host:prox1", &d.id), Got::Loading);
    let (_, b) = host.sent.last().unwrap();
    let (rid, req) = proto::decode_request(b).unwrap();
    assert_eq!(req, Request::Details(d.id.clone()));
    let reply = proto::encode_reply(rid, &Reply::Details(Box::new(d.clone())));
    api.on_channel(&mut host, &ChannelEvent::Data(chan, reply));
    let Got::Ready(Ok(v)) = api.details(&mut host, "host:prox1", &d.id) else {
        panic!("no details");
    };
    assert_eq!(v.verdict, Verdict::Verified);
    assert_eq!(v.verdict_text, "Verified: signed by prox1's audit key");
    assert_eq!(v.row.command.as_deref(), Some("systemctl status unit2"));
    assert!(v.fields.iter().any(|(l, _)| l == "Command"));
    // Before any signature after it: "Not signed yet".
    let unsigned = temp_dir("pin-verify-unsigned");
    let mut e = host_log(&unsigned, &signer(), false);
    let d = wire(&mut e, "unit5");
    let v = details_view(&d, Some(&signer().public()), "prox1's").unwrap();
    assert_eq!(v.verdict, Verdict::NotSignedYet);
    assert_eq!(v.verdict_text, "Not signed yet");
}

#[test]
fn a_forged_proof_is_not_verified() {
    let data = temp_dir("pin-forged");
    let mut e = host_log(&data, &signer(), true);
    let d = wire(&mut e, "unit3");
    let key = signer().public();
    assert_eq!(
        details_view(&d, Some(&key), "x").unwrap().verdict,
        Verdict::Verified
    );
    let failed = |d: &WireDetails, key: Option<&[u8; 32]>| match details_view(d, key, "x")
        .map(|v| v.verdict)
    {
        Ok(Verdict::Failed(w)) => w,
        other => panic!("{other:?}"),
    };
    // The record changed (a hidden command shown instead): its line no
    // longer links to the next one.
    let mut f = d.clone();
    f.lines[0] = f.lines[0].replace("unit3", "unit9");
    assert!(failed(&f, Some(&key)).contains("do not link"));
    // A line left out of the middle.
    let mut f = d.clone();
    if f.lines.len() > 2 {
        f.lines.remove(1);
        assert!(failed(&f, Some(&key)).contains("do not link"));
    }
    // Signed by another key than the pinned one.
    let other = other_signer().public();
    assert!(failed(&d, Some(&other)).contains("another key"));
    // No pin at all.
    assert!(failed(&d, None).contains("no audit key"));
    // A signature changed.
    let mut f = d.clone();
    let last = f.lines.last_mut().unwrap();
    let i = last.rfind("\"sig\":\"").unwrap() + 8;
    let c = if &last[i..=i] == "0" { "1" } else { "0" };
    last.replace_range(i..=i, c);
    assert!(failed(&f, Some(&key)).contains("signature"));
    // A server that says "signed" for a proof that ends unsigned.
    let unsigned = temp_dir("pin-forged-unsigned");
    let mut e = host_log(&unsigned, &signer(), false);
    let mut f = wire(&mut e, "unit5");
    f.state = crabitty_plugin_audit_log::query::ProofState::Signed(hex(&key));
    assert!(failed(&f, Some(&key)).contains("does not end with a signature"));
    // A record other than the one asked.
    let mut f = d.clone();
    f.seq += 1;
    assert!(failed(&f, Some(&key)).contains("not the one asked"));
}
