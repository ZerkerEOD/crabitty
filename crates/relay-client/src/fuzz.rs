//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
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
/// blob opening, and to a watcher's step (twice, so an inbox page that
/// parses is acknowledged).
pub fn relay_answers(data: &[u8]) {
    let (status, body) = match data.split_first() {
        Some((&s, rest)) => (
            match s % 6 {
                0 => 200,
                1 => 201,
                2 => 204,
                3 => 409,
                4 => 302,
                _ => 500,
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
}
