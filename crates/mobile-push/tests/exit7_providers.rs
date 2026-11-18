//! Exit test E5, Rust half (`exit7_providers`; mobile spec 20.4, 18.5;
//! threats P10, P14): what the relay's real push providers send, opened by
//! the phone's opener.
//!
//! The services repository's own provider packages
//! (`internal/push/{apns,fcm,webpush}`) send one payload `P` each to their
//! loopback fakes (the packages' own test fakes: APNs over HTTP/2 with a
//! test CA, FCM with its OAuth token endpoint, a Web Push service over
//! TLS). A test file this test adds to each package for the run only
//! (`go test -overlay`; nothing is written into the services checkout)
//! records the request the fake received. This test then checks each
//! envelope against 18.5 and opens what the phone would receive:
//! - APNs: `POST /3/device/<token>` over HTTP/2 with the ES256 bearer and
//!   the `apns-*` headers; the alert is the localisation key
//!   `PUSH_PLACEHOLDER` only (no title or body text from the relay: P14);
//!   `h` opens with `open_push` to the payload's kind, session and title;
//! - FCM: `POST /v1/projects/<project>/messages:send` with the OAuth
//!   bearer; `data` carries only `h`; `android` has priority, TTL and the
//!   collapse key; `h` opens;
//! - Web Push: RFC 8030 headers (`TTL`, `Urgency`, `Topic`,
//!   `Content-Encoding: aes128gcm`, `Authorization: vapid t=…, k=…`);
//!   the body (RFC 8291, for this phone's Web Push keys) opens with
//!   `open_webpush`; nothing in the request is the plaintext (P10).
//!
//! `P` is the first sealed payload of the Phase 6 push vectors (shared
//! with Go), its `K_notify` in the phone's key store and its `push_id` in
//! `push.json`, as the phone keeps them.
//!
//! Skips, with a `skipping:` line, without the services checkout or Go.
//! The Go half of E5 is the packages' own `go test` (the services
//! repository's gate).

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use hermitty_mobile_push::open::fuzz::MemoryStore;
use hermitty_mobile_push::open::state::{HostEntry, PushFile, RelayEntry};
use hermitty_mobile_push::open::{
    WEBPUSH_AUTH, WEBPUSH_PRIVATE, k_notify_name, push_service, relay_service, webpush,
};
use hermitty_mobile_push::{PushKeyStore, PushOpen, decode_field};
use hermitty_relay_client::encoding::{b64_decode, b64_encode, hex_encode};
use serde_json::Value;

const COLLAPSE: &str = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f";

fn skip(why: &str) {
    eprintln!("skipping: exit7_providers: {why}");
    if let Some(p) = std::env::var_os(format!("{}_TEST_SKIP_LOG", hermitty_brand::ENV_PREFIX)) {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = writeln!(f, "exit7_providers\t{}", why.replace(['\n', '\t'], " "));
        }
    }
}

fn services_repo() -> Option<PathBuf> {
    let ok = |p: &Path| p.join("go.mod").is_file() && p.join("internal/push").is_dir();
    let var = format!("{}_SERVICES_REPO", hermitty_brand::ENV_PREFIX);
    if let Some(p) = std::env::var_os(var) {
        return Some(PathBuf::from(p)).filter(|p| ok(p));
    }
    let dir = format!("{}-services", hermitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir))
        .find(|p| ok(p))
}

fn go_present() -> bool {
    Command::new("go")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A private scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let r: [u8; 8] = hermitty_crypto::random().unwrap();
        let d = std::env::temp_dir().join(format!(
            "{}-exit7-{tag}-{}-{}",
            hermitty_brand::DIR_NAME,
            std::process::id(),
            hex_encode(&r)
        ));
        std::fs::create_dir_all(&d).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(d)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The recording test each provider package gets for this run (`{MODULE}`
/// is the services module path, read from its `go.mod`).
const APNS_GO: &str = r#"package apns

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"os"
	"testing"
	"time"

	"{MODULE}/internal/push"
)

func TestExit7Record(t *testing.T) {
	out := os.Getenv("EXIT7_RECORD")
	if out == "" {
		t.Skip("EXIT7_RECORD not set")
	}
	payload, err := base64.RawURLEncoding.DecodeString(os.Getenv("EXIT7_PAYLOAD"))
	if err != nil {
		t.Fatal(err)
	}
	f := newFakeAPNs(t)
	c := &clock{now: time.Unix(1_800_000_000, 0)}
	p, _ := newTestProvider(t, f, c)
	res, err := p.SendCollapse(context.Background(), devToken, payload, os.Getenv("EXIT7_COLLAPSE"))
	if res != push.Delivered || err != nil {
		t.Fatal(res, err)
	}
	r := f.last(t)
	b, _ := json.Marshal(map[string]any{"proto": r.proto, "method": r.method, "path": r.path,
		"headers": r.hdr, "body": r.body, "now": c.Now().Unix(), "token": devToken})
	if err := os.WriteFile(out, b, 0o600); err != nil {
		t.Fatal(err)
	}
}
"#;

const FCM_GO: &str = r#"package fcm

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"os"
	"testing"
	"time"

	"{MODULE}/internal/push"
)

func TestExit7Record(t *testing.T) {
	out := os.Getenv("EXIT7_RECORD")
	if out == "" {
		t.Skip("EXIT7_RECORD not set")
	}
	payload, err := base64.RawURLEncoding.DecodeString(os.Getenv("EXIT7_PAYLOAD"))
	if err != nil {
		t.Fatal(err)
	}
	g := newFakeGoogle(t)
	c := &clock{now: time.Unix(1_800_000_000, 0)}
	p := newTestProvider(t, g, c)
	res, err := p.SendCollapse(context.Background(), regToken, payload, os.Getenv("EXIT7_COLLAPSE"))
	if res != push.Delivered || err != nil {
		t.Fatal(res, err)
	}
	m := g.last()
	b, _ := json.Marshal(map[string]any{"path": m.path, "auth": m.auth, "ctype": m.ctype,
		"body": m.body, "token": regToken})
	if err := os.WriteFile(out, b, 0o600); err != nil {
		t.Fatal(err)
	}
}
"#;

const WEBPUSH_GO: &str = r#"package webpush

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"sync"
	"testing"
	"time"

	"{MODULE}/internal/push"
)

func TestExit7Record(t *testing.T) {
	out := os.Getenv("EXIT7_RECORD")
	if out == "" {
		t.Skip("EXIT7_RECORD not set")
	}
	dec := func(name string) []byte {
		b, err := base64.RawURLEncoding.DecodeString(os.Getenv(name))
		if err != nil {
			t.Fatal(name, err)
		}
		return b
	}
	payload, p256dh, auth := dec("EXIT7_PAYLOAD"), dec("EXIT7_P256DH"), dec("EXIT7_AUTH")
	var mu sync.Mutex
	var got map[string]any
	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, q *http.Request) {
		body, _ := io.ReadAll(q.Body)
		mu.Lock()
		got = map[string]any{"method": q.Method, "path": q.URL.RequestURI(), "headers": q.Header.Clone(),
			"body": base64.RawURLEncoding.EncodeToString(body)}
		mu.Unlock()
		w.WriteHeader(http.StatusCreated)
	}))
	defer srv.Close()
	var s Subscription
	s.Endpoint = srv.URL + "/push/exit7"
	copy(s.P256DH[:], p256dh)
	copy(s.Auth[:], auth)
	k, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pool := x509.NewCertPool()
	pool.AddCert(srv.Certificate())
	now := time.Unix(1_800_000_000, 0)
	p, err := newWithKey(Config{Subject: "mailto:ops@example.org", Policy: push.AddressPolicy{AllowPrivate: true},
		Now: func() time.Time { return now }, RootCAs: pool}, k)
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()
	res, err := p.SendCollapse(context.Background(), s.Token(), payload, os.Getenv("EXIT7_COLLAPSE"))
	if res != push.Delivered || err != nil {
		t.Fatal(res, err)
	}
	mu.Lock()
	defer mu.Unlock()
	pub := p.VAPIDPublic()
	got["vapid"] = base64.RawURLEncoding.EncodeToString(pub[:])
	got["server"] = srv.URL
	b, _ := json.Marshal(got)
	if err := os.WriteFile(out, b, 0o600); err != nil {
		t.Fatal(err)
	}
}
"#;

/// Runs one package's recording test with `env`; the record.
fn record(repo: &Path, package: &str, source: &str, env: &[(&str, String)]) -> Value {
    let module = std::fs::read_to_string(repo.join("go.mod"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("module ").map(|m| m.trim().to_owned()))
        .expect("the module line");
    let s = Scratch::new(package);
    let go_file = s.0.join(format!("{package}_exit7_test.go"));
    std::fs::write(&go_file, source.replace("{MODULE}", &module)).unwrap();
    let target = repo
        .join("internal/push")
        .join(package)
        .join("exit7_record_test.go");
    let overlay = s.0.join("overlay.json");
    std::fs::write(
        &overlay,
        serde_json::json!({ "Replace": { target.display().to_string(): go_file.display().to_string() } })
            .to_string(),
    )
    .unwrap();
    let out = s.0.join("record.json");
    let mut c = Command::new("go");
    c.args(["test", "-count=1", "-run", "^TestExit7Record$"])
        .arg(format!("-overlay={}", overlay.display()))
        .arg(format!("./internal/push/{package}"))
        .current_dir(repo)
        .env("GOPROXY", "off")
        .env("GOFLAGS", "")
        .env("GOTOOLCHAIN", "local")
        .env("CGO_ENABLED", "0")
        .env("EXIT7_RECORD", &out);
    for (k, v) in env {
        c.env(k, v);
    }
    let r = c.output().expect("go test");
    assert!(
        r.status.success(),
        "go test ./internal/push/{package}: {}\n{}",
        String::from_utf8_lossy(&r.stdout),
        String::from_utf8_lossy(&r.stderr)
    );
    serde_json::from_slice(&std::fs::read(&out).expect("the record was written")).unwrap()
}

/// The vector payload `P`, and a phone state (push.json, `K_notify`) that
/// opens it.
struct PhoneState {
    dir: Scratch,
    store: Arc<MemoryStore>,
    sealed: Vec<u8>,
    host: String,
    want: Value,
}

fn phone_state(tag: &str) -> PhoneState {
    let f: Value = serde_json::from_slice(
        &std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../relay-client/tests/fixtures/push_vectors.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let p = &f["payloads"][0];
    let host = "ab".repeat(16);
    let dir = Scratch::new(tag);
    PushFile {
        relays: vec![RelayEntry {
            url: "https://relay.example".into(),
            push_id: p["push_id"].as_str().unwrap().into(),
            provider: tag.into(),
            token_sha256: "0".repeat(64),
            told: vec![host.clone()],
            vapid: None,
            inbox_after: 0,
        }],
        hosts: vec![HostEntry {
            id: host.clone(),
            name: "exit7 host".into(),
            epoch: 1,
            push: true,
            relay: None,
            watch: None,
            failure: None,
        }],
        ..PushFile::default()
    }
    .save(&dir.0)
    .unwrap();
    let store = Arc::new(MemoryStore::default());
    store.put(
        &relay_service(),
        &k_notify_name(&host, 1),
        p["k_notify"].as_str().unwrap(),
    );
    PhoneState {
        dir,
        store,
        sealed: b64_decode(p["sealed"].as_str().unwrap()).unwrap(),
        host,
        want: p["payload"].clone(),
    }
}

impl PhoneState {
    fn check(&self, opened: PushOpen, what: &str) {
        match opened {
            PushOpen::Notification { content } => {
                assert_eq!(content.host, self.host, "{what}");
                assert_eq!(content.kind, self.want["kind"].as_str().unwrap(), "{what}");
                assert_eq!(
                    content.title,
                    self.want["title"].as_str().unwrap(),
                    "{what}"
                );
                assert_eq!(
                    content.session.as_deref(),
                    self.want["session"].as_str(),
                    "{what}"
                );
                assert_eq!(
                    content.event_id,
                    self.want["id"].as_str().unwrap(),
                    "{what}"
                );
            }
            other => panic!("{what}: the phone could not open it: {other:?}"),
        }
    }

    fn open_h(&self, h: &str) -> PushOpen {
        let p = decode_field(h.to_owned()).expect("h is base64url");
        assert_eq!(p, self.sealed, "h carries P unchanged");
        hermitty_mobile_push::open_push(
            self.dir.0.to_string_lossy().into_owned(),
            Arc::clone(&self.store) as Arc<dyn PushKeyStore>,
            p,
            self.want["at_ms"].as_u64().unwrap(),
        )
    }
}

fn header<'a>(rec: &'a Value, name: &str) -> &'a str {
    rec["headers"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v[0].as_str())
        .unwrap_or("")
}

fn repo_or_skip() -> Option<PathBuf> {
    let Some(repo) = services_repo() else {
        skip(&format!(
            "the services checkout was not found (set {}_SERVICES_REPO)",
            hermitty_brand::ENV_PREFIX
        ));
        return None;
    };
    if !go_present() {
        skip("no Go toolchain on PATH");
        return None;
    }
    Some(repo)
}

#[test]
fn apns_carries_the_placeholder_key_only_and_the_phone_opens_h() {
    let Some(repo) = repo_or_skip() else { return };
    let st = phone_state("apns");
    let rec = record(
        &repo,
        "apns",
        APNS_GO,
        &[
            ("EXIT7_PAYLOAD", b64_encode(&st.sealed)),
            ("EXIT7_COLLAPSE", COLLAPSE.into()),
        ],
    );
    assert_eq!(rec["proto"], 2, "HTTP/2");
    assert_eq!(rec["method"], "POST");
    assert_eq!(
        rec["path"].as_str().unwrap(),
        format!("/3/device/{}", rec["token"].as_str().unwrap())
    );
    let now = rec["now"].as_i64().unwrap();
    assert_eq!(header(&rec, "apns-push-type"), "alert");
    assert_eq!(header(&rec, "apns-priority"), "10");
    assert!(!header(&rec, "apns-topic").is_empty());
    assert_eq!(header(&rec, "apns-expiration"), (now + 86_400).to_string());
    assert_eq!(header(&rec, "apns-collapse-id"), COLLAPSE);
    let auth = header(&rec, "authorization");
    assert!(
        auth.strip_prefix("bearer ")
            .is_some_and(|j| j.split('.').count() == 3),
        "{auth}"
    );
    let body: Value = serde_json::from_str(rec["body"].as_str().unwrap()).unwrap();
    let alert = body["aps"]["alert"].as_object().unwrap();
    assert_eq!(
        alert.len(),
        1,
        "the alert is the localisation key only: {alert:?}"
    );
    assert_eq!(alert["loc-key"], "PUSH_PLACEHOLDER");
    assert_eq!(body["aps"]["mutable-content"], 1);
    assert_eq!(body.as_object().unwrap().len(), 2, "aps and h only: {body}");
    st.check(st.open_h(body["h"].as_str().unwrap()), "APNs h");
}

#[test]
fn fcm_carries_only_h_in_data_and_the_phone_opens_it() {
    let Some(repo) = repo_or_skip() else { return };
    let st = phone_state("fcm");
    let rec = record(
        &repo,
        "fcm",
        FCM_GO,
        &[
            ("EXIT7_PAYLOAD", b64_encode(&st.sealed)),
            ("EXIT7_COLLAPSE", COLLAPSE.into()),
        ],
    );
    let path = rec["path"].as_str().unwrap();
    assert!(
        path.starts_with("/v1/projects/") && path.ends_with("/messages:send"),
        "{path}"
    );
    assert!(rec["auth"].as_str().unwrap().starts_with("Bearer "));
    assert!(
        rec["ctype"]
            .as_str()
            .unwrap()
            .starts_with("application/json")
    );
    let body: Value = serde_json::from_str(rec["body"].as_str().unwrap()).unwrap();
    let m = &body["message"];
    assert_eq!(m["token"], rec["token"]);
    let data = m["data"].as_object().unwrap();
    assert_eq!(data.len(), 1, "data carries only h: {data:?}");
    assert!(
        m.get("notification").is_none(),
        "no visible notification text"
    );
    assert_eq!(m["android"]["priority"], "HIGH");
    assert_eq!(m["android"]["ttl"], "86400s");
    assert_eq!(m["android"]["collapse_key"], COLLAPSE);
    st.check(st.open_h(data["h"].as_str().unwrap()), "FCM h");
}

#[test]
fn web_push_is_rfc_8291_for_the_phones_keys_and_opens() {
    let Some(repo) = repo_or_skip() else { return };
    let st = phone_state("webpush");
    // This phone's Web Push keys, as `MobileCore::webpush_keys` keeps them.
    let (private, public) = loop {
        let k: [u8; 32] = hermitty_crypto::random().unwrap();
        if let Some(p) = webpush::public_of(&k) {
            break (k, p);
        }
    };
    let auth: [u8; 16] = hermitty_crypto::random().unwrap();
    st.store
        .put(&push_service(), WEBPUSH_PRIVATE, &hex_encode(&private));
    st.store
        .put(&push_service(), WEBPUSH_AUTH, &hex_encode(&auth));
    let rec = record(
        &repo,
        "webpush",
        WEBPUSH_GO,
        &[
            ("EXIT7_PAYLOAD", b64_encode(&st.sealed)),
            ("EXIT7_COLLAPSE", COLLAPSE.into()),
            ("EXIT7_P256DH", b64_encode(&public)),
            ("EXIT7_AUTH", b64_encode(&auth)),
        ],
    );
    assert_eq!(rec["method"], "POST");
    assert_eq!(rec["path"], "/push/exit7");
    assert_eq!(header(&rec, "ttl"), "86400");
    assert_eq!(header(&rec, "urgency"), "high");
    assert_eq!(header(&rec, "topic"), COLLAPSE);
    assert_eq!(header(&rec, "content-encoding"), "aes128gcm");
    let a = header(&rec, "authorization");
    let (jwt, k) = a
        .strip_prefix("vapid t=")
        .and_then(|r| r.split_once(", k="))
        .unwrap_or_else(|| panic!("{a}"));
    assert_eq!(jwt.split('.').count(), 3);
    assert_eq!(k, rec["vapid"].as_str().unwrap());
    let body = b64_decode(rec["body"].as_str().unwrap()).unwrap();
    // The service sees neither P nor h in the clear.
    let h = b64_encode(&st.sealed);
    assert!(!body.windows(16).any(|w| w == &h.as_bytes()[..16]));
    assert!(!body.windows(16).any(|w| w == &st.sealed[..16]));
    assert_eq!(u32::from_be_bytes(body[16..20].try_into().unwrap()), 4096);
    let opened = hermitty_mobile_push::open_webpush(
        st.dir.0.to_string_lossy().into_owned(),
        Arc::clone(&st.store) as Arc<dyn PushKeyStore>,
        body,
        st.want["at_ms"].as_u64().unwrap(),
    );
    st.check(opened, "the Web Push body");
}
