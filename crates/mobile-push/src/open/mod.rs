//! The bodies of the exported functions (MPUSH; mobile spec 8.3, 8.4,
//! 11.3). W0 stubs: every payload is `Unreadable`, every field
//! undecodable. MPUSH owns this directory and adds private modules
//! (`push.json`, `push-seen.json` and its lock, RFC 8291).

use std::sync::Arc;

use crate::{PushKeyStore, PushOpen};

/// See [`crate::open_push`].
pub fn open_push(
    state_dir: String,
    store: Arc<dyn PushKeyStore>,
    payload: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    let _ = (state_dir, store, payload, now_ms);
    PushOpen::Unreadable
}

/// See [`crate::open_webpush`].
pub fn open_webpush(
    state_dir: String,
    store: Arc<dyn PushKeyStore>,
    body: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    let _ = (state_dir, store, body, now_ms);
    PushOpen::Unreadable
}

/// See [`crate::decode_field`].
pub fn decode_field(h: String) -> Option<Vec<u8>> {
    let _ = h;
    None
}
