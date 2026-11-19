//! The credential never appears in `Debug`, `Display`, an error, a log
//! record or a request URL (spec 9.5; threat model G5 "I", checklist item
//! 14). This is the GRANTC row's exit evidence.
//!
//! Every value a caller can print on every path is rendered with `{}`,
//! `{:?}` and `{:#?}` and searched for the credential and for any 8-byte
//! piece of it, including on paths where a hostile service or a broken
//! exchange echoes the bearer back.

use std::sync::Mutex;

use crabitty_crypto::{Identity, KeyId};
use crabitty_grant::testing::FakeGrantService;
use crabitty_grant::{
    GrantError, GrantOutcome, Platform, Service, ServiceUrl, Subject, SubjectClass, deny,
    request_grants,
};
use crabitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse};

/// A credential with no piece in common with any URL part below.
const CRED: &str = "TESTKEY-Zq8vR3wX9mK2pL7nB4cJ6hT1yF5dG0sA";

/// Fails if `shown` contains the credential or any 8-byte piece of it.
#[track_caller]
fn assert_clean(what: &str, shown: &str) {
    for w in CRED.as_bytes().windows(8) {
        let piece = std::str::from_utf8(w).unwrap();
        // The `TESTKEY-` prefix alone names the format, not the secret.
        if piece == "TESTKEY-" {
            continue;
        }
        assert!(!shown.contains(piece), "{what} shows {piece:?}: {shown}");
    }
}

#[track_caller]
fn assert_all_clean<T: std::fmt::Debug>(what: &str, v: &T) {
    assert_clean(what, &format!("{v:?}"));
    assert_clean(what, &format!("{v:#?}"));
}

fn subject() -> Subject {
    Subject {
        key: Identity::generate().unwrap().public(),
        class: SubjectClass::Device,
        platform: Platform::Linux,
        install_id: [1; 16],
        name: None,
    }
}

#[test]
fn service_urls_show_the_credential_nowhere() {
    let inputs = [
        format!("https://{CRED}@relay.example"),
        format!("https://{CRED}@relay.example:8443/a/b/"),
        format!("HTTPS://{CRED}@[2001:db8::1]:9/x"),
        format!("http://{CRED}@127.0.0.1:8080"),
    ];
    for s in &inputs {
        for kind in Service::ALL {
            let u = ServiceUrl::parse(s, kind).unwrap();
            assert_eq!(u.credential(), Some(CRED));
            assert_clean("Display", &format!("{u}"));
            assert_clean("Display (padded)", &format!("{u:>200}"));
            assert_all_clean("ServiceUrl", &u);
            assert_all_clean("Option<ServiceUrl>", &Some(u.clone()));
            assert_all_clean("Vec<ServiceUrl>", &vec![u.clone(), u.clone()]);
            assert_clean("redacted", &u.redacted());
            assert_clean("base", &u.base());
            assert_clean("origin", &u.origin());
            assert_clean("endpoint", &u.endpoint("/v1/grant"));
            assert!(u.endpoint("/v1/grant").ends_with("/v1/grant"));
            assert!(!u.endpoint("/v1/grant").contains("//v1"));
            assert!(u.redacted().contains("\u{2022}\u{2022}\u{2022}\u{2022}@"));
            #[derive(Debug)]
            #[allow(dead_code)]
            struct Holder {
                url: ServiceUrl,
            }
            assert_all_clean("a struct holding it", &Holder { url: u.clone() });
            let bare = u.with_credential(None).unwrap();
            assert_eq!(bare.credential(), None);
            assert_eq!(bare.redacted(), u.base());
        }
    }
}

#[test]
fn parse_errors_never_echo_the_input() {
    for bad in [
        format!("https://{CRED}@relay.example?x=1"),
        format!("https://{CRED}@relay.example#f"),
        format!("https://{CRED}:x@relay.example"),
        format!("https://{CRED}@"),
        format!("https://{CRED}@relay.example:0"),
        format!("https://{CRED}@relay.example/%2e"),
        format!("http://{CRED}@relay.example"),
        format!("ftp://{CRED}@relay.example"),
        format!("https://{}{CRED}@relay.example", "x".repeat(100)),
        format!("https://{CRED} @relay.example"),
    ] {
        let e = ServiceUrl::parse(&bad, Service::Relay).unwrap_err();
        assert_clean("parse error Display", &e.to_string());
        assert_all_clean("parse error", &e);
    }
}

/// Records each request; answers with whatever the test sets.
struct Echo {
    answer: Mutex<Option<Result<HttpResponse, ExchangeError>>>,
    seen: Mutex<Vec<HttpRequest>>,
}

impl Echo {
    fn new(a: Result<HttpResponse, ExchangeError>) -> Self {
        Self {
            answer: Mutex::new(Some(a)),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl Exchange for Echo {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.seen.lock().unwrap().push(r);
        self.answer.lock().unwrap().clone().unwrap()
    }
}

fn status(code: u16, body: String) -> Result<HttpResponse, ExchangeError> {
    Ok(HttpResponse {
        status: code,
        headers: vec![("WWW-Authenticate".into(), format!("Bearer {CRED}"))],
        body: body.into_bytes(),
    })
}

#[test]
fn errors_and_outcomes_never_carry_the_credential() {
    let url = ServiceUrl::parse(&format!("https://{CRED}@relay.example"), Service::Relay).unwrap();
    let s = subject();
    let sub = s.key.key_id().hex();
    let hostile: Vec<Result<HttpResponse, ExchangeError>> = vec![
        status(401, format!(r#"{{"error":"{CRED}"}}"#)),
        status(401, format!("bad bearer {CRED}")),
        status(400, format!(r#"{{"error":"bad_request","echo":"{CRED}"}}"#)),
        status(
            200,
            format!(r#"{{"grants":[{{"sub":"{sub}","error":"{CRED}"}}]}}"#),
        ),
        status(
            200,
            format!(r#"{{"grants":[{{"sub":"{sub}","grant":"{CRED}"}}]}}"#),
        ),
        status(
            200,
            format!(r#"{{"grants":[{{"sub":"{CRED}","grant":"x"}}]}}"#),
        ),
        status(302, format!("Location: https://{CRED}@elsewhere")),
        Err(ExchangeError::Transport(format!(
            "helper said: Authorization: Bearer {CRED}"
        ))),
        Err(ExchangeError::Policy(format!(
            "https://{CRED}@relay.example resolves to 10.0.0.1"
        ))),
        Err(ExchangeError::Timeout),
    ];
    for a in hostile {
        let ex = Echo::new(a.clone());
        let r = request_grants(&ex, &url, std::slice::from_ref(&s));
        let e = r.expect_err("a hostile answer is an error");
        assert_clean("GrantError Display", &e.to_string());
        assert_all_clean("GrantError", &e);
        let d = deny(&ex, &url, &[KeyId([1; 16])]).expect_err("an error");
        assert_clean("deny GrantError Display", &d.to_string());
        assert_all_clean("deny GrantError", &d);
        // The request as the exchange received it: the URL carries no
        // credential, and its Debug form hides the header.
        for r in ex.seen.lock().unwrap().iter() {
            assert_clean("request URL", &r.url);
            assert_all_clean("HttpRequest", r);
            assert_eq!(
                r.header("Authorization"),
                Some(format!("Bearer {CRED}").as_str())
            );
        }
    }
    // A refusal whose reason echoes the bearer keeps the reason, masked.
    let ex = Echo::new(status(
        200,
        format!(
            r#"{{"grants":[{{"sub":"{sub}","error":"limited","reason":"key {CRED} is over"}}]}}"#
        ),
    ));
    let out = request_grants(&ex, &url, std::slice::from_ref(&s)).unwrap();
    let GrantOutcome::Refused { reason, .. } = &out[0] else {
        panic!("{out:?}")
    };
    assert_eq!(reason, "key \u{2022}\u{2022}\u{2022}\u{2022} is over");
    assert_all_clean("outcomes", &out);
}

#[test]
fn the_fake_keeps_no_credential() {
    let fake = FakeGrantService::new();
    fake.require_credential(CRED);
    let url = ServiceUrl::parse(&format!("https://{CRED}@relay.example"), Service::Relay).unwrap();
    let out = request_grants(&fake, &url, &[subject()]).unwrap();
    deny(&fake, &url, &[KeyId([2; 16])]).unwrap();
    assert_all_clean("fake", &fake);
    assert_all_clean("fake log", &fake.log());
    assert_all_clean("outcomes", &out);
    if let GrantOutcome::Granted(g) = &out[0] {
        assert_clean("grant token", g.raw());
    }
}

#[test]
fn error_kinds_render_without_secrets() {
    for e in [
        GrantError::Invalid("service URL (credential)"),
        GrantError::Exchange("timed out".into()),
        GrantError::Service {
            status: 401,
            code: "unauthorized".into(),
        },
    ] {
        assert_clean("GrantError", &e.to_string());
        assert_all_clean("GrantError", &e);
    }
}
