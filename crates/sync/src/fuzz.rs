//! Fuzz target bodies (spec 23.4: `sync_blob`, `sync_answers`,
//! `sync_state`; plus `sync_config` for the config cut and merge), shared
//! by the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input; the assertions are the properties the code
//! promises.

use std::sync::{Arc, Mutex, OnceLock};

use crabitty_crypto::{Identity, KeySigner};
use crabitty_grant::{Service, ServiceUrl};
use crabitty_relay_client::{
    Exchange, ExchangeError, HttpRequest, HttpResponse, ManualClock, Sequencer,
};

use crate::{SyncClient, SyncKey, SyncState, open_blob, seal_blob, strip_excluded};

/// The throw-away key the seeds' valid blobs are sealed with.
pub const FUZZ_KEY: [u8; 32] = [0x5a; 32];
/// Their namespace.
pub const FUZZ_NS: [u8; 16] = [0x11; 16];
/// Their epoch.
pub const FUZZ_EPOCH: u32 = 1;
/// Their blob id.
pub const FUZZ_ID: [u8; 16] = [0x22; 16];

fn key() -> SyncKey {
    SyncKey::new(FUZZ_KEY, FUZZ_EPOCH, FUZZ_NS)
}

/// Sealed blobs: the input opened as version 1 to 3 of the seeds' blob
/// (never panics; a blob that opens re-seals and opens to the same
/// plaintext), and the input as a plaintext (seal, then open, equal).
pub fn sync_blob(data: &[u8]) {
    let k = key();
    for v in 1..=3 {
        if let Ok(p) = open_blob(&k, &FUZZ_ID, v, data) {
            assert!(p.len() <= crate::MAX_PLAINTEXT);
            let again = seal_blob(&k, &FUZZ_ID, v, &p).expect("an opened plaintext re-seals");
            assert_eq!(
                open_blob(&k, &FUZZ_ID, v, &again).ok().as_deref(),
                Some(&p[..])
            );
        }
    }
    if let Ok(s) = seal_blob(&k, &FUZZ_ID, 7, data) {
        assert_eq!(s[0], 0x01);
        assert_eq!(open_blob(&k, &FUZZ_ID, 7, &s).ok().as_deref(), Some(data));
        assert!(open_blob(&k, &FUZZ_ID, 6, &s).is_err());
    }
}

/// A server that answers every request with the same scripted response.
struct Scripted(Mutex<HttpResponse>);

impl Exchange for Scripted {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        Ok(self.0.lock().map_err(|_| ExchangeError::Timeout)?.clone())
    }
}

/// Server answers: the input split into a status selector, a version
/// header and a body, answered to every client call. Never panics; a
/// successful answer satisfies the call's contract.
pub fn sync_answers(data: &[u8]) {
    let _ = crate::parse_list(data);
    let (sel, rest) = data.split_first().unwrap_or((&0, &[]));
    let (vh, body) = rest.split_at(rest.len().min(4));
    let status = [
        200u16, 204, 404, 409, 400, 401, 403, 413, 429, 500, 302, 199,
    ][usize::from(*sel % 12)];
    let mut headers = Vec::new();
    if sel & 0x10 != 0 {
        let v = String::from_utf8_lossy(vh).into_owned();
        headers.push((crate::header_name("Version"), v));
    }
    let resp = HttpResponse {
        status,
        headers,
        body: body.to_vec(),
    };
    let Ok(url) = ServiceUrl::parse("http://127.0.0.1:9/base", Service::Sync) else {
        return;
    };
    static DEVICE: OnceLock<Option<Arc<Identity>>> = OnceLock::new();
    let Some(id) = DEVICE.get_or_init(|| Identity::generate().ok().map(Arc::new)) else {
        return;
    };
    let dev: Arc<dyn KeySigner> = id.clone();
    let c = SyncClient::new(
        Arc::new(Scripted(Mutex::new(resp))),
        url,
        dev,
        None,
        Arc::new(Sequencer::in_memory()),
    )
    .with_clock(Arc::new(ManualClock::new(1_800_000_000_000)));
    let ns = FUZZ_NS;
    c.note_seen(&ns, &FUZZ_ID, 5);
    if let Ok(l) = c.list(&ns) {
        assert!(l.windows(2).all(|w| w[0].id < w[1].id));
        assert!(l.iter().all(|b| b.id != FUZZ_ID || b.version >= 5));
    }
    if let Ok((b, v)) = c.get(&ns, &FUZZ_ID) {
        assert!(v >= 5 && b.first() == Some(&0x01));
    }
    let blob = [1u8; 40];
    if c.put(&ns, &FUZZ_ID, 5, &blob).is_ok() {
        assert_eq!(c.seen(&ns, &FUZZ_ID), 6);
    }
    let _ = c.delete(&ns, &FUZZ_ID, 6);
    let _ = c.delete_namespace(&ns);
    let _ = c.mailbox_put(&FUZZ_ID, b"wrap");
    if let Ok(Some(w)) = c.mailbox_take(&FUZZ_ID) {
        assert!(!w.is_empty() && w.len() <= crate::MAX_MAILBOX);
    }
    let _ = c.mailbox_delete(&FUZZ_ID);
}

/// `sync.json`: a state that parses writes back to bytes that parse to
/// the same state.
pub fn sync_state(data: &[u8]) {
    if let Ok(s) = SyncState::from_json(data) {
        let b = s.to_json().expect("a parsed state writes back");
        assert_eq!(SyncState::from_json(&b).ok().as_ref(), Some(&s));
    }
}

/// The config cut: the input as a config file. A cut that succeeds holds
/// no host-only key, and merging it back gives the input.
pub fn sync_config(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(s) = crate::try_strip_excluded(text) {
        assert_eq!(strip_excluded(&s), s, "a cut text cuts to itself");
        assert_eq!(
            crate::try_merge_excluded(&s, text).ok().as_deref(),
            Some(text),
            "strip then merge gives the original"
        );
    }
    // Half of the input as a remote file merged into the other half.
    let mid = text.len() / 2;
    if text.is_char_boundary(mid) {
        let (a, b) = text.split_at(mid);
        if let Ok(m) = crate::try_merge_excluded(a, b) {
            assert!(crate::try_strip_excluded(&m).is_ok(), "a merge cuts again");
        }
    }
}
