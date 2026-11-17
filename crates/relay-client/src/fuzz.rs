//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4, extended by
//! docs/specs/supporter-services.md 23.4 with the push and inbox
//! additions), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input.

use std::sync::{Arc, Mutex};

use crate::{
    Exchange, ExchangeError, HttpRequest, HttpResponse, ManualClock, NotifyKey, RelayUrl,
    Sequencer, Watcher,
};

/// The notice key the fuzz target's watcher holds (so seeds can carry
/// notices that open).
pub const FUZZ_KEY: [u8; 32] = [0x42; 32];
/// The handle the fuzz target's watcher holds.
pub const FUZZ_HANDLE: [u8; 16] = [0x01; 16];
/// The host id the fuzz target's watcher expects.
pub const FUZZ_HOST_ID: &str = "0123456789abcdef";
/// The `push_id` the fuzz target's push receiver opens payloads for (its
/// key is `k_push(FUZZ_KEY)`, epoch 1, so seeds can carry payloads that
/// open).
pub const FUZZ_PUSH_ID: [u8; 16] = [0x02; 16];
/// The receiver's clock (payload seeds are dated close to it).
pub const FUZZ_NOW_MS: u64 = 1_800_000_000_000;

struct Canned {
    answers: Mutex<Vec<HttpResponse>>,
}

impl Exchange for Canned {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.answers
            .lock()
            .ok()
            .and_then(|mut a| a.pop())
            .ok_or(ExchangeError::Timeout)
    }
}

/// Relay answers: the first byte picks a status and the rest is the body,
/// fed to every answer parser, to an opened-notice parse, to a sealed
/// blob opening, to the push payload parsers and the push receiver, to
/// the hosted calls (grant enrolment and renewal, push registration,
/// deletion and sending) answered with it, and to a watcher's step
/// (twice, so an inbox page that parses is acknowledged).
pub fn relay_answers(data: &[u8]) {
    let (status, body) = match data.split_first() {
        Some((&s, rest)) => (
            match s {
                0xf0 => 402,
                0xf1 => 410,
                0xf2 => 202,
                0xf3 => 429,
                _ => match s % 6 {
                    0 => 200,
                    1 => 201,
                    2 => 204,
                    3 => 409,
                    4 => 302,
                    _ => 500,
                },
            },
            rest,
        ),
        None => (200, data),
    };
    let _ = crate::answers::parse_inbox(body, 0);
    let _ = crate::answers::parse_inbox(body, 5);
    let _ = crate::answers::parse_enroll(body);
    let _ = crate::answers::parse_status(body);
    let _ = crate::answers::error_code(body);
    let _ = crate::notice::Notice::from_json(body);
    let key = NotifyKey::from_bytes(FUZZ_KEY);
    let _ = crate::open_notice(&key, &FUZZ_HANDLE, body);
    push_side(body);

    let Ok(id) = hermitty_crypto::Identity::generate() else {
        return;
    };
    let Ok(relay) = RelayUrl::parse("http://127.0.0.1:8787") else {
        return;
    };
    let ex = Canned {
        answers: Mutex::new(vec![
            HttpResponse {
                status,
                headers: vec![],
                body: body.to_vec(),
            },
            HttpResponse {
                status: 204,
                headers: vec![],
                body: vec![],
            },
            HttpResponse {
                status,
                headers: vec![],
                body: body.to_vec(),
            },
        ]),
    };
    let mut w = Watcher::new(
        relay,
        Arc::new(id),
        Arc::new(Sequencer::in_memory()),
        Arc::new(ManualClock::new(1_800_000_000_000)),
    );
    w.hold(crate::HeldWatch {
        handle: FUZZ_HANDLE,
        key,
        host_id: FUZZ_HOST_ID.into(),
        host_label: String::new(),
        deadline_s: 180,
    });
    let _ = w.step(&ex);
    let _ = w.step(&ex);
    let _ = w.service_ends();
    let _ = w.watches();
    hosted_calls(status, body);
}

/// The receiving side of push over arbitrary bytes.
fn push_side(body: &[u8]) {
    let _ = crate::answers::parse_push_registration(body);
    let _ = crate::PushPayload::from_json(body);
    let kp = crate::k_push(&FUZZ_KEY);
    let _ = crate::open_push(&[kp], &FUZZ_PUSH_ID, body);
    let _ = crate::PushDelivery::parse(body);
    let mut r = crate::PushReceiver::new();
    if r.set_key(hermitty_crypto::KeyId([0x03; 16]), 1, &FUZZ_KEY)
        .is_ok()
    {
        // Twice: the second is a repeated event id.
        let _ = r.receive(&FUZZ_PUSH_ID, body, FUZZ_NOW_MS);
        let _ = r.receive(&FUZZ_PUSH_ID, body, FUZZ_NOW_MS);
    }
}

/// Every hosted call, each answered with the fuzzed status and body.
fn hosted_calls(status: u16, body: &[u8]) {
    let answer = || HttpResponse {
        status,
        headers: vec![],
        body: body.to_vec(),
    };
    let Ok(id) = hermitty_crypto::Identity::generate() else {
        return;
    };
    let Ok(relay) = RelayUrl::parse("http://127.0.0.1:8787") else {
        return;
    };
    let ex = Canned {
        answers: Mutex::new(vec![answer(); 6]),
    };
    let seqs = Sequencer::in_memory();
    let clock = ManualClock::new(FUZZ_NOW_MS);
    let by = crate::SignedBy {
        relay: &relay,
        key: &id,
        seqs: &seqs,
        clock: &clock,
    };
    let grant = "eyJ2IjoxfQ.c2ln";
    let _ = crate::enroll_with_grant(&ex, &relay, &id, grant, crate::Intervals::default());
    let _ = crate::renew_grant(&ex, &by, grant);
    if let Ok(t) = crate::PushToken::parse("fake:device") {
        let _ = crate::register_push(&ex, &by, Some(grant), crate::PushProvider::Fake, &t);
    }
    let _ = crate::delete_push(&ex, &by, None, &FUZZ_PUSH_ID);
    let sealed = [0x01; 64];
    let _ = crate::send_push(&ex, &by, &FUZZ_PUSH_ID, &sealed, Some(&[0; 16]));
}
