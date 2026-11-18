//! `request_grants` and `deny` against the in-process fake grant service
//! (spec 9.3, 9.7, 23.3).

use std::collections::BTreeMap;
use std::sync::Mutex;

use hermitty_crypto::{Identity, KeyId, PublicKey};
use hermitty_grant::testing::{Claims, FakeGrantService, LoggedRequest};
use hermitty_grant::{
    Grant, GrantError, GrantOutcome, Platform, Service, ServiceUrl, Subject, SubjectClass, deny,
    request_grants,
};
use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse};

const CRED: &str = "TESTKEY-client-0123456789";

fn key() -> PublicKey {
    Identity::generate().unwrap().public()
}

fn subject(key: &PublicKey, class: SubjectClass) -> Subject {
    Subject {
        key: key.clone(),
        class,
        platform: Platform::Linux,
        install_id: [7; 16],
        name: None,
    }
}

fn url(svc: Service, s: &str) -> ServiceUrl {
    ServiceUrl::parse(s, svc).unwrap()
}

/// Passes requests to the fake and keeps a copy of each.
struct Tap<'a> {
    inner: &'a FakeGrantService,
    seen: Mutex<Vec<HttpRequest>>,
}

impl Exchange for Tap<'_> {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.seen.lock().unwrap().push(r.clone());
        self.inner.exchange(r)
    }
}

fn tap(f: &FakeGrantService) -> Tap<'_> {
    Tap {
        inner: f,
        seen: Mutex::new(Vec::new()),
    }
}

#[test]
fn grants_name_the_subjects_and_verify_under_the_fake_key() {
    let fake = FakeGrantService::new().with_service(Service::Sync);
    fake.set_now(Some(1_000_000));
    fake.set_acct([0xa5; 16]);
    fake.set_limits(BTreeMap::from([("example.limit".to_owned(), 3)]));
    let (a, b) = (key(), key());
    let u = url(Service::Sync, "https://sync.example/base/");
    let out = request_grants(
        &fake,
        &u,
        &[
            subject(&a, SubjectClass::Device),
            subject(&b, SubjectClass::Daemon),
        ],
    )
    .unwrap();
    assert_eq!(out.len(), 2);
    for (o, k) in out.iter().zip([&a, &b]) {
        let GrantOutcome::Granted(g) = o else {
            panic!("{o:?}")
        };
        assert_eq!(g.sub, k.key_id());
        assert_eq!(g.svc, Service::Sync);
        assert_eq!(g.exp_s, 1_000_000 + 7 * 24 * 3600);
        assert!(g.verify(&fake.grant_key()));
        assert!(fake.verifies(g.raw()));
        let c = Claims::of_token(g.raw()).unwrap();
        assert_eq!(c.acct, [0xa5; 16]);
        assert_eq!(c.lim.get("example.limit"), Some(&3));
        // Another key does not verify it.
        assert!(!g.verify(&FakeGrantService::new().grant_key()));
    }
}

#[test]
fn the_request_goes_to_the_endpoint_below_the_path_without_the_credential() {
    let fake = FakeGrantService::new();
    fake.require_credential(CRED);
    let t = tap(&fake);
    let u = url(
        Service::Relay,
        &format!("https://{CRED}@relay.example:8443/svc/"),
    );
    let a = key();
    request_grants(&t, &u, &[subject(&a, SubjectClass::Device)]).unwrap();
    deny(&t, &u, &[a.key_id()]).unwrap();
    let seen = t.seen.lock().unwrap();
    assert_eq!(seen[0].url, "https://relay.example:8443/svc/v1/grant");
    assert_eq!(seen[1].url, "https://relay.example:8443/svc/v1/deny");
    for r in seen.iter() {
        assert_eq!(r.method, "POST");
        assert!(!r.url.contains(CRED));
        assert_eq!(
            r.header("authorization"),
            Some(format!("Bearer {CRED}").as_str())
        );
        assert_eq!(r.header("content-type"), Some("application/json"));
        assert!(!String::from_utf8_lossy(&r.body).contains(CRED));
    }
    assert_eq!(fake.denied().into_iter().collect::<Vec<_>>(), [a.key_id()]);
}

#[test]
fn no_credential_sends_no_authorization_header() {
    let fake = FakeGrantService::new();
    let t = tap(&fake);
    let u = url(Service::Relay, "http://127.0.0.1:9/");
    request_grants(&t, &u, &[subject(&key(), SubjectClass::Device)]).unwrap();
    let seen = t.seen.lock().unwrap();
    assert_eq!(seen[0].url, "http://127.0.0.1:9/v1/grant");
    assert_eq!(seen[0].header("authorization"), None);
}

#[test]
fn a_wrong_or_missing_credential_is_unauthorized() {
    let fake = FakeGrantService::new();
    fake.require_credential(CRED);
    let s = [subject(&key(), SubjectClass::Device)];
    for u in [
        "https://relay.example",
        "https://TESTKEY-wrong@relay.example",
    ] {
        match request_grants(&fake, &url(Service::Relay, u), &s) {
            Err(GrantError::Service { status: 401, code }) => assert_eq!(code, "unauthorized"),
            other => panic!("{other:?}"),
        }
        match deny(&fake, &url(Service::Relay, u), &[KeyId([1; 16])]) {
            Err(GrantError::Service { status: 401, .. }) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(fake.denied().is_empty());
}

#[test]
fn per_subject_refusals_keep_the_others_granted() {
    let fake = FakeGrantService::new().with_service(Service::Tunnel);
    let (a, b) = (key(), key());
    fake.refuse(
        b.key_id(),
        "limited",
        "too many daemons \u{202e}on this key\n",
    );
    let out = request_grants(
        &fake,
        &url(Service::Tunnel, "https://tunnel.example"),
        &[
            subject(&a, SubjectClass::Device),
            subject(&b, SubjectClass::Daemon),
        ],
    )
    .unwrap();
    assert!(matches!(&out[0], GrantOutcome::Granted(g) if g.sub == a.key_id()));
    assert_eq!(
        out[1],
        GrantOutcome::Refused {
            sub: b.key_id(),
            code: "limited".into(),
            reason: "too many daemons  on this key".into(),
        }
    );
}

#[test]
fn a_path_prefix_names_the_service_at_one_origin() {
    let fake = FakeGrantService::new();
    let a = key();
    for svc in Service::ALL {
        let u = url(svc, &format!("https://services.example/{}", svc.as_str()));
        let out = request_grants(&fake, &u, &[subject(&a, SubjectClass::Device)]).unwrap();
        assert!(matches!(&out[0], GrantOutcome::Granted(g) if g.svc == svc));
    }
    // The fake's own service answers a URL of another kind: the client
    // refuses a grant for another service.
    let u = url(Service::Sync, "https://services.example/elsewhere");
    assert!(matches!(
        request_grants(&fake, &u, &[subject(&a, SubjectClass::Device)]),
        Err(GrantError::Invalid(_))
    ));
}

#[test]
fn service_errors_and_faults_carry_only_a_code() {
    let fake = FakeGrantService::new();
    let s = [subject(&key(), SubjectClass::Device)];
    let u = url(Service::Relay, "https://relay.example");
    fake.fail_next(503, "unavailable");
    match request_grants(&fake, &u, &s) {
        Err(GrantError::Service { status, code }) => {
            assert_eq!((status, code.as_str()), (503, "unavailable"));
        }
        other => panic!("{other:?}"),
    }
    fake.fail_next(402, "not_entitled");
    assert!(matches!(
        deny(&fake, &u, &[KeyId([1; 16])]),
        Err(GrantError::Service { status: 402, .. })
    ));
    // After the faults the service answers again.
    assert!(request_grants(&fake, &u, &s).is_ok());
}

#[test]
fn requests_the_client_refuses_to_send() {
    let fake = FakeGrantService::new();
    let u = url(Service::Relay, "https://relay.example");
    let a = key();
    let many: Vec<Subject> = (0..17)
        .map(|_| subject(&key(), SubjectClass::Device))
        .collect();
    let mut other = subject(&a, SubjectClass::Device);
    other.platform = Platform::Other;
    let mut named = subject(&a, SubjectClass::Device);
    named.name = Some("x".repeat(65));
    let mut ctl = subject(&a, SubjectClass::Device);
    ctl.name = Some("a\u{7}b".into());
    for subjects in [
        vec![],
        many,
        vec![
            subject(&a, SubjectClass::Device),
            subject(&a, SubjectClass::Daemon),
        ],
        vec![other],
        vec![named],
        vec![ctl],
    ] {
        assert!(matches!(
            request_grants(&fake, &u, &subjects),
            Err(GrantError::Invalid(_))
        ));
    }
    let ids: Vec<KeyId> = (0..65).map(|i| KeyId([i; 16])).collect();
    assert!(matches!(deny(&fake, &u, &ids), Err(GrantError::Invalid(_))));
    // An empty deny list sends nothing.
    deny(&fake, &u, &[]).unwrap();
    assert!(fake.log().is_empty());
    let sixteen: Vec<Subject> = (0..16)
        .map(|_| subject(&key(), SubjectClass::Device))
        .collect();
    assert_eq!(request_grants(&fake, &u, &sixteen).unwrap().len(), 16);
    deny(&fake, &u, &ids[..64]).unwrap();
}

#[test]
fn the_log_records_what_the_service_learns() {
    let fake = FakeGrantService::new();
    let a = key();
    let mut s = subject(&a, SubjectClass::Daemon);
    s.platform = Platform::Windows;
    s.name = Some("build box".into());
    request_grants(&fake, &url(Service::Relay, "https://relay.example"), &[s]).unwrap();
    let log = fake.log();
    let LoggedRequest::Grant {
        bearer,
        status,
        subjects,
    } = &log[0]
    else {
        panic!("{log:?}")
    };
    assert!(!bearer);
    assert_eq!(*status, 200);
    assert_eq!(subjects[0].sub, a.key_id());
    assert_eq!(subjects[0].class, "daemon");
    assert_eq!(subjects[0].platform, "windows");
    assert_eq!(subjects[0].install_id, "07".repeat(16));
    assert_eq!(subjects[0].name.as_deref(), Some("build box"));
}

/// Answers a fixed response.
struct Canned(HttpResponse);

impl Exchange for Canned {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        Ok(self.0.clone())
    }
}

struct Failing(ExchangeError);

impl Exchange for Failing {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        Err(self.0.clone())
    }
}

#[test]
fn hostile_answers_are_refused() {
    let u = url(Service::Relay, "https://relay.example");
    let a = key();
    let s = [subject(&a, SubjectClass::Device)];
    let fake = FakeGrantService::new();
    let good = fake.key().sign(&Claims {
        svc: Service::Relay,
        sub: a.key_id(),
        acct: [0; 16],
        iat: 1,
        exp: 2,
        lim: BTreeMap::new(),
    });
    let ok_body = format!(
        r#"{{"grants":[{{"sub":"{}","grant":"{good}"}}]}}"#,
        a.key_id().hex()
    );
    let answer = |status: u16, body: &str| {
        Canned(HttpResponse {
            status,
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        })
    };
    assert!(request_grants(&answer(200, &ok_body), &u, &s).is_ok());
    for (status, body) in [
        (201, ok_body.as_str()),
        (301, ""),
        (200, ""),
        (200, "{"),
        (200, r#"{"grants":null}"#),
        (200, r#"{"grants":[]}"#),
        (200, &ok_body.replace(r#""grants""#, r#""Grants""#)),
        (200, &ok_body.replace(&a.key_id().hex(), &"0".repeat(32))),
        (200, &ok_body.replace("grant\":", "grant\":1,\"x\":")),
    ] {
        assert!(
            matches!(
                request_grants(&answer(status, body), &u, &s),
                Err(GrantError::Invalid(_))
            ),
            "{status} {body}"
        );
    }
    let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    assert!(request_grants(&answer(200, &deep), &u, &s).is_err());
    match request_grants(&answer(500, &deep), &u, &s) {
        Err(GrantError::Service { status: 500, code }) => assert_eq!(code, "unknown"),
        other => panic!("{other:?}"),
    }
    for e in [
        ExchangeError::Timeout,
        ExchangeError::Policy("address 10.0.0.1 is private".into()),
        ExchangeError::Transport("connection refused".into()),
    ] {
        assert!(matches!(
            request_grants(&Failing(e.clone()), &u, &s),
            Err(GrantError::Exchange(_))
        ));
        assert!(matches!(
            deny(&Failing(e), &u, &[a.key_id()]),
            Err(GrantError::Exchange(_))
        ));
    }
    // Deny wants 204.
    assert!(matches!(
        deny(&answer(200, "{}"), &u, &[a.key_id()]),
        Err(GrantError::Invalid(_))
    ));
}

#[test]
fn grants_keep_their_token_out_of_debug() {
    let fake = FakeGrantService::new();
    let a = key();
    let out = request_grants(
        &fake,
        &url(Service::Relay, "https://relay.example"),
        &[subject(&a, SubjectClass::Device)],
    )
    .unwrap();
    let GrantOutcome::Granted(g) = &out[0] else {
        panic!()
    };
    let shown = format!("{g:?} {out:?}");
    assert!(!shown.contains(g.raw()));
    assert!(!shown.contains(g.raw().split_once('.').unwrap().1));
    assert_eq!(Grant::parse(g.raw()).unwrap(), *g);
}
