//! The broker fixtures shared with the Go broker (supporter-services spec
//! 27.2.4; the Go side reads `tests/fixtures/` through its
//! `internal/clientfix`): control messages (`control.json`) and tickets
//! (`tickets.json`, signed by a key generated once and thrown away: only
//! its public key is kept).
//!
//! Regenerate the tickets with `cargo test -p <this crate> --test fixtures
//! -- --ignored --nocapture print_ticket_fixtures` (the output is the
//! file).

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hermitty_broker_client::{ControlMsg, FLAG_SINGLE_USE, Ticket};
use hermitty_crypto::{Identity, PublicKey};
use serde::{Deserialize, Serialize};

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    json: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlFixtures {
    #[allow(dead_code)]
    about: String,
    valid: Vec<Case>,
    invalid: Vec<Case>,
}

#[test]
fn control_fixtures_parse_round_trip_and_refuse() {
    let f: ControlFixtures = serde_json::from_str(&fixture("control.json")).unwrap();
    assert!(!f.valid.is_empty() && !f.invalid.is_empty());
    for c in &f.valid {
        let m = ControlMsg::parse(&c.json).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        let again: serde_json::Value = serde_json::from_str(&m.to_json()).unwrap();
        let want: serde_json::Value = serde_json::from_str(&c.json).unwrap();
        assert_eq!(again, want, "{}", c.name);
    }
    for c in &f.invalid {
        assert!(ControlMsg::parse(&c.json).is_err(), "{} parsed", c.name);
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TicketCase {
    name: String,
    /// The daemon key's SEC1 point, base64url.
    daemon_key: String,
    /// The ticket, base64url.
    ticket: String,
    /// Whether it parses and its signature verifies with `daemon_key`.
    valid: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TicketFixtures {
    about: String,
    cases: Vec<TicketCase>,
}

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn unb64(s: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(s).unwrap()
}

#[test]
fn ticket_fixtures_verify_as_recorded() {
    let f: TicketFixtures = serde_json::from_str(&fixture("tickets.json")).unwrap();
    assert!(f.cases.iter().any(|c| c.valid) && f.cases.iter().any(|c| !c.valid));
    for c in &f.cases {
        let key = PublicKey::from_sec1(&unb64(&c.daemon_key)).unwrap();
        let ok = Ticket::from_bytes(&unb64(&c.ticket)).is_ok_and(|t| t.verify(&key));
        assert_eq!(ok, c.valid, "{}", c.name);
    }
}

#[test]
#[ignore = "generator for tests/fixtures/tickets.json"]
fn print_ticket_fixtures() {
    let daemon = Identity::generate().unwrap();
    let other = Identity::generate().unwrap();
    let key = b64(&daemon.public().sec1());
    let single = Ticket::sign(&daemon, FLAG_SINGLE_USE, [0x11; 16], 1_763_300_600_000).unwrap();
    let multi = Ticket::sign(&daemon, 0, [0x22; 16], 1_763_386_400_000).unwrap();
    let mut flipped_sig = single.to_bytes();
    flipped_sig[105] ^= 0x01;
    let mut flipped_rid = multi.to_bytes();
    flipped_rid[2] ^= 0x80;
    let mut bad_version = single.to_bytes();
    bad_version[0] = 2;
    let mut bad_flags = single.to_bytes();
    bad_flags[1] = 0x03;
    let cases = vec![
        TicketCase {
            name: "single-use, 10 minutes (pairing)".into(),
            daemon_key: key.clone(),
            ticket: b64(&single.to_bytes()),
            valid: true,
        },
        TicketCase {
            name: "multi-use, 24 hours".into(),
            daemon_key: key.clone(),
            ticket: b64(&multi.to_bytes()),
            valid: true,
        },
        TicketCase {
            name: "another daemon's key".into(),
            daemon_key: b64(&other.public().sec1()),
            ticket: b64(&single.to_bytes()),
            valid: false,
        },
        TicketCase {
            name: "signature bit flipped".into(),
            daemon_key: key.clone(),
            ticket: b64(&flipped_sig),
            valid: false,
        },
        TicketCase {
            name: "routing id bit flipped".into(),
            daemon_key: key.clone(),
            ticket: b64(&flipped_rid),
            valid: false,
        },
        TicketCase {
            name: "unknown version".into(),
            daemon_key: key.clone(),
            ticket: b64(&bad_version),
            valid: false,
        },
        TicketCase {
            name: "unknown flag".into(),
            daemon_key: key.clone(),
            ticket: b64(&bad_flags),
            valid: false,
        },
        TicketCase {
            name: "truncated".into(),
            daemon_key: key,
            ticket: b64(&single.to_bytes()[..105]),
            valid: false,
        },
    ];
    let f = TicketFixtures {
        about: "Broker tickets (supporter-services spec 8.4), shared with the Go broker. \
                Signed once by a throw-away daemon key whose private half was discarded; \
                valid means: parses and the signature verifies with daemon_key \
                (expiry is not checked here)."
            .into(),
        cases,
    };
    println!("{}", serde_json::to_string_pretty(&f).unwrap());
}
