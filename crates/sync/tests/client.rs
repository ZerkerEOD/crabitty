//! The client's request shapes and its handling of hostile or misbehaving
//! servers (spec 11.4 as amended at J1; threat model G9), against the
//! in-process server and a scripted one.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crabitty_crypto::{Identity, KeySigner};
use crabitty_grant::testing::{Claims, TestGrantKey};
use crabitty_grant::{Grant, Service, ServiceUrl};
use crabitty_relay_client::{
    Exchange, ExchangeError, HttpRequest, HttpResponse, ManualClock, Sequencer, header_names,
};
use crabitty_sync::testing::{Authorizer, FakeSyncServer, Shared};
use crabitty_sync::{
    RESERVED_NS, ServerCode, SyncClient, SyncError, SyncKey, blob_id, header_name, open_blob,
    seal_blob,
};

const T0: u64 = 1_800_000_000_000;

fn grant_for(gk: &TestGrantKey, key: &Identity, acct: [u8; 16]) -> Grant {
    Grant::parse(&gk.sign(&Claims {
        svc: Service::Sync,
        sub: key.key_id(),
        acct,
        iat: T0 / 1000,
        exp: T0 / 1000 + 3600,
        lim: Default::default(),
    }))
    .unwrap()
}

struct Env {
    srv: Arc<FakeSyncServer>,
    clock: Arc<ManualClock>,
    gk: TestGrantKey,
}

fn env() -> Env {
    let clock = Arc::new(ManualClock::new(T0));
    let gk = TestGrantKey::generate();
    let srv = Arc::new(FakeSyncServer::new(
        clock.clone(),
        Authorizer::Grants {
            grant_key: gk.public(),
        },
    ));
    Env { srv, clock, gk }
}

fn client_on(
    ex: Arc<dyn Exchange>,
    clock: Arc<ManualClock>,
    key: Arc<Identity>,
    grant: Option<Grant>,
) -> SyncClient {
    let signer: Arc<dyn KeySigner> = key;
    SyncClient::new(
        ex,
        ServiceUrl::parse("http://TESTKEY-cred@127.0.0.1:9", Service::Sync).unwrap(),
        signer,
        grant,
        Arc::new(Sequencer::in_memory()),
    )
    .with_clock(clock)
}

fn header<'a>(r: &'a HttpRequest, suffix: &str) -> Option<&'a str> {
    r.header(&header_name(suffix))
}

#[test]
fn request_shapes_follow_the_wire() {
    let e = env();
    let key = Arc::new(Identity::generate().unwrap());
    let c = client_on(
        Arc::new(Shared(e.srv.clone())),
        e.clock.clone(),
        key.clone(),
        Some(grant_for(&e.gk, &key, [1; 16])),
    );
    let k = SyncKey::generate(1).unwrap();
    let id = blob_id(&k, "config");
    c.put(&k.ns, &id, 0, &seal_blob(&k, &id, 1, b"a = 1").unwrap())
        .unwrap();
    c.list(&k.ns).unwrap();
    c.get(&k.ns, &id).unwrap();
    assert!(c.get(&k.ns, &blob_id(&k, "x")).is_err());
    c.delete(&k.ns, &id, 1).unwrap();
    c.mailbox_put(&[7; 16], b"wrap").unwrap();
    c.mailbox_take(&[7; 16]).unwrap().unwrap();
    c.mailbox_put(&[8; 16], b"wrap").unwrap();
    c.mailbox_delete(&[8; 16]).unwrap();
    c.delete_namespace(&k.ns).unwrap();

    let reqs = e.srv.requests();
    assert_eq!(reqs.len(), 10);
    let [hk, hs, ht, hg] = header_names();
    let mut last_seq = 0;
    for r in &reqs {
        // Signed, with the public key, on every route.
        assert_eq!(r.header(&hk), Some(key.key_id().hex().as_str()));
        let seq: u64 = r.header(&hs).unwrap().parse().unwrap();
        assert!(seq > last_seq, "one growing counter across routes");
        last_seq = seq;
        assert_eq!(r.header(&ht), Some(T0.to_string().as_str()));
        assert!(r.header(&hg).is_some());
        assert!(header(r, "Public-Key").is_some());
        // The credential never travels to the sync routes; no query.
        assert!(!r.url.contains("TESTKEY") && !r.url.contains('?'));
        assert!(r.headers.iter().all(|(_, v)| !v.contains("TESTKEY")));
        let mailbox_read = r.url.contains("/mailbox/") && r.method != "PUT";
        assert_eq!(
            header(r, "Grant").is_some(),
            !mailbox_read,
            "{} {}",
            r.method,
            r.url
        );
        let blob_cas = r.url.contains("/blobs/") && r.method != "GET";
        assert_eq!(
            header(r, "If-Version").is_some(),
            blob_cas,
            "{} {}",
            r.method,
            r.url
        );
        assert_eq!(
            r.header("Content-Type").is_some(),
            !r.body.is_empty(),
            "{} {}",
            r.method,
            r.url
        );
        if !r.body.is_empty() {
            assert_eq!(r.header("Content-Type"), Some("application/octet-stream"));
        }
    }
    // The mailbox routes go to the reserved namespace.
    assert!(reqs[5].url.ends_with(&format!(
        "/v1/ns/{}/mailbox/{}",
        "0".repeat(32),
        "07".repeat(16)
    )));
    // Debug never shows the credential, the grant or the namespace.
    let d = format!("{c:?}");
    assert!(!d.contains("TESTKEY") && !d.contains("Grant"));
}

#[test]
fn a_server_rollback_is_refused_and_reported() {
    let e = env();
    let key = Arc::new(Identity::generate().unwrap());
    let c = client_on(
        Arc::new(Shared(e.srv.clone())),
        e.clock.clone(),
        key.clone(),
        Some(grant_for(&e.gk, &key, [1; 16])),
    );
    let k = SyncKey::generate(2).unwrap();
    let id = blob_id(&k, "config");
    let v1 = seal_blob(&k, &id, 1, b"old").unwrap();
    c.put(&k.ns, &id, 0, &v1).unwrap();
    c.put(&k.ns, &id, 1, &seal_blob(&k, &id, 2, b"new").unwrap())
        .unwrap();
    // The server serves version 1 again.
    e.srv.rewind(&k.ns, &id, 1, v1.clone());
    assert!(matches!(
        c.get(&k.ns, &id).unwrap_err(),
        SyncError::Rollback {
            seen: 2,
            offered: 1
        }
    ));
    assert!(matches!(
        c.list(&k.ns).unwrap_err(),
        SyncError::Rollback {
            seen: 2,
            offered: 1
        }
    ));
    // And a compare-and-swap answer naming the old version.
    assert!(matches!(
        c.put(&k.ns, &id, 2, &seal_blob(&k, &id, 3, b"x").unwrap())
            .unwrap_err(),
        SyncError::Rollback {
            seen: 2,
            offered: 1
        }
    ));
    assert_eq!(c.seen(&k.ns, &id), 2);
    // Relabelling the old blob as a newer version does not open (the
    // version is in the AAD).
    e.srv.rewind(&k.ns, &id, 3, v1);
    let (blob, v) = c.get(&k.ns, &id).unwrap();
    assert!(open_blob(&k, &id, v, &blob).is_err());
    // A client seeded from sync.json refuses too (another device of the
    // same account, with its own key and counter).
    let key2 = Arc::new(Identity::generate().unwrap());
    let fresh = client_on(
        Arc::new(Shared(e.srv.clone())),
        e.clock.clone(),
        key2.clone(),
        Some(grant_for(&e.gk, &key2, [1; 16])),
    );
    fresh.note_seen(&k.ns, &id, 4);
    assert!(matches!(
        fresh.get(&k.ns, &id).unwrap_err(),
        SyncError::Rollback { .. }
    ));
}

#[test]
fn refused_requests_still_consume_their_seq() {
    let e = env();
    let key = Arc::new(Identity::generate().unwrap());
    let other = Arc::new(Identity::generate().unwrap());
    let c = client_on(
        Arc::new(Shared(e.srv.clone())),
        e.clock.clone(),
        key.clone(),
        Some(grant_for(&e.gk, &key, [1; 16])),
    );
    let x = client_on(
        Arc::new(Shared(e.srv.clone())),
        e.clock.clone(),
        other.clone(),
        Some(grant_for(&e.gk, &other, [2; 16])),
    );
    let k = SyncKey::generate(1).unwrap();
    let id = blob_id(&k, "config");
    c.put(&k.ns, &id, 0, &seal_blob(&k, &id, 1, b"a").unwrap())
        .unwrap();
    for _ in 0..3 {
        // not_found, conflict, forbidden: each consumed a seq server-side,
        // and the next request is never a replay.
        assert!(
            c.get(&k.ns, &blob_id(&k, "nope"))
                .unwrap_err()
                .is_not_found()
        );
        assert!(matches!(
            c.put(&k.ns, &id, 0, &seal_blob(&k, &id, 1, b"b").unwrap())
                .unwrap_err(),
            SyncError::Conflict(1)
        ));
        assert_eq!(
            x.list(&k.ns).unwrap_err().code(),
            Some(ServerCode::Forbidden)
        );
        assert!(c.list(&k.ns).is_ok());
    }
    // A clock 301 s off is stale; 299 s is fine.
    e.clock.set_wall(T0 + 301_000);
    let k2 = Arc::new(Identity::generate().unwrap());
    let late = client_on(
        Arc::new(Shared(e.srv.clone())),
        Arc::new(ManualClock::new(T0)),
        k2.clone(),
        Some(grant_for(&e.gk, &k2, [1; 16])),
    );
    assert_eq!(
        late.list(&k.ns).unwrap_err().code(),
        Some(ServerCode::Stale)
    );
    let k3 = Arc::new(Identity::generate().unwrap());
    let ok = client_on(
        Arc::new(Shared(e.srv.clone())),
        Arc::new(ManualClock::new(T0 + 2_000)),
        k3.clone(),
        Some(grant_for(&e.gk, &k3, [1; 16])),
    );
    ok.list(&k.ns).unwrap();
}

/// A scripted server: answers from a queue, records requests.
struct Script {
    answers: Mutex<VecDeque<Result<HttpResponse, ExchangeError>>>,
}

impl Exchange for Script {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(ExchangeError::Timeout))
    }
}

fn scripted(answers: Vec<Result<HttpResponse, ExchangeError>>) -> SyncClient {
    let key = Arc::new(Identity::generate().unwrap());
    client_on(
        Arc::new(Script {
            answers: Mutex::new(answers.into()),
        }),
        Arc::new(ManualClock::new(T0)),
        key,
        None,
    )
}

fn resp(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Result<HttpResponse, ExchangeError> {
    Ok(HttpResponse {
        status,
        headers: headers
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect(),
        body: body.to_vec(),
    })
}

#[test]
fn hostile_answers_are_typed_errors() {
    let ns = [9; 16];
    let id = [8; 16];
    let blob = [1u8; 40];
    let v = header_name("Version");
    let invalid = |e: SyncError| matches!(e, SyncError::Invalid(_));

    // A 204 without, with a wrong, or with a repeated version header.
    assert!(invalid(
        scripted(vec![resp(204, &[], b"")])
            .put(&ns, &id, 0, &blob)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(204, &[(&v, "5")], b"")])
            .put(&ns, &id, 0, &blob)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(204, &[(&v, "1"), (&v, "1")], b"")])
            .put(&ns, &id, 0, &blob)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(204, &[(&v, "01")], b"")])
            .put(&ns, &id, 0, &blob)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(204, &[(&v, "1")], b"x")])
            .put(&ns, &id, 0, &blob)
            .unwrap_err()
    ));
    scripted(vec![resp(204, &[(&v, "1")], b"")])
        .put(&ns, &id, 0, &blob)
        .unwrap();
    // A blob without the framing byte, too short, or without a version.
    assert!(invalid(
        scripted(vec![resp(200, &[(&v, "1")], &[2u8; 40])])
            .get(&ns, &id)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(200, &[(&v, "1")], &[1u8; 28])])
            .get(&ns, &id)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(200, &[], &[1u8; 40])])
            .get(&ns, &id)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(200, &[(&v, "0")], &[1u8; 40])])
            .get(&ns, &id)
            .unwrap_err()
    ));
    // Redirects, informational answers, oversized or deep lists.
    assert!(invalid(
        scripted(vec![resp(302, &[("Location", "http://x")], b"")])
            .list(&ns)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(101, &[], b"")]).list(&ns).unwrap_err()
    ));
    let big = format!("{{\"blobs\":[{}]}}", "{}".repeat(40_000));
    assert!(invalid(
        scripted(vec![resp(200, &[], big.as_bytes())])
            .list(&ns)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(200, &[], b"[[[[[]]]]]")])
            .list(&ns)
            .unwrap_err()
    ));
    // An error body that names no known code, or echoes text.
    let e = scripted(vec![resp(500, &[], b"<html>secret</html>")])
        .list(&ns)
        .unwrap_err();
    assert_eq!(e.code(), Some(ServerCode::Unknown));
    assert!(!e.to_string().contains("secret"));
    // A 409 without a version on a blob route; a mailbox answer too long.
    assert!(invalid(
        scripted(vec![resp(409, &[], br#"{"error":"conflict"}"#)])
            .put(&ns, &id, 0, &blob)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(200, &[], &[0u8; 513])])
            .mailbox_take(&id)
            .unwrap_err()
    ));
    assert!(invalid(
        scripted(vec![resp(200, &[], b"")])
            .mailbox_take(&id)
            .unwrap_err()
    ));
    // The exchange failing.
    assert!(matches!(
        scripted(vec![Err(ExchangeError::Transport("refused".into()))])
            .list(&ns)
            .unwrap_err(),
        SyncError::Service(_)
    ));
    // Caller mistakes are refused before anything is sent.
    let c = scripted(vec![]);
    assert!(invalid(c.list(&RESERVED_NS).unwrap_err()));
    assert!(invalid(c.put(&ns, &id, 0, &[2u8; 40]).unwrap_err()));
    assert!(invalid(c.put(&ns, &id, (1 << 63) - 1, &blob).unwrap_err()));
    assert!(invalid(c.mailbox_put(&id, &[0u8; 513]).unwrap_err()));
    assert!(invalid(c.mailbox_put(&id, b"").unwrap_err()));
}

#[test]
fn errors_never_carry_keys_namespaces_or_grants() {
    let e = env();
    let key = Arc::new(Identity::generate().unwrap());
    let g = grant_for(&e.gk, &key, [1; 16]);
    let raw = g.raw().to_owned();
    let c = client_on(
        Arc::new(Shared(e.srv.clone())),
        e.clock.clone(),
        key.clone(),
        Some(g),
    );
    let k = SyncKey::generate(1).unwrap();
    let nshex: String = k.ns.iter().map(|b| format!("{b:02x}")).collect();
    let errs = [
        c.get(&k.ns, &[1; 16]).unwrap_err(),
        c.mailbox_delete(&[1; 16]).unwrap_err(),
        SyncError::Rollback {
            seen: 2,
            offered: 1,
        },
    ];
    for err in errs {
        for text in [err.to_string(), format!("{err:?}")] {
            assert!(
                !text.contains(&nshex) && !text.contains(&raw[..20]),
                "{text}"
            );
        }
    }
    let state = crabitty_sync::SyncState::for_key(&k);
    assert!(!format!("{state:?}").contains(&nshex));
    assert!(!format!("{k:?}").contains(&nshex));
}
