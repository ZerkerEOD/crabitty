//! Fuzz target bodies (spec 23.4: `broker_control`, `ticket`), shared by
//! the cargo-fuzz project in `fuzz/` and the stable replay test
//! (`tests/fuzz_replay.rs`). Not an interface.

use crate::{ControlMsg, Ticket};

/// Control-message parsing: never panics; whatever parses re-encodes to a
/// message that parses to itself and fits the cap.
pub fn broker_control(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(m) = ControlMsg::parse(s) {
        let j = m.to_json();
        assert!(j.len() <= crate::MAX_CONTROL, "re-encoded over the cap");
        assert_eq!(ControlMsg::parse(&j).as_ref(), Ok(&m), "round trip");
        // Debug never panics either.
        let _ = format!("{m:?}");
    }
}

/// Ticket parsing in both forms: never panics; a parsed ticket re-encodes
/// to the same bytes; a mutated valid ticket's signature check never
/// panics.
pub fn ticket(data: &[u8]) {
    if let Ok(t) = Ticket::from_bytes(data) {
        assert_eq!(&t.to_bytes()[..], data, "byte round trip");
        assert_eq!(Ticket::from_base64(&t.to_base64()), Ok(t));
        let _ = format!("{t:?}");
    }
    if let Ok(s) = std::str::from_utf8(data)
        && let Ok(t) = Ticket::from_base64(s)
    {
        assert_eq!(t.to_base64(), s, "base64 round trip");
    }
    // The first 65 bytes as a key, the rest as a ticket: verification of
    // hostile keys and tickets never panics.
    if data.len() > 65
        && let Ok(k) = hermitty_crypto::PublicKey::from_sec1(&data[..65])
        && let Ok(t) = Ticket::from_bytes(&data[65..])
    {
        let _ = t.verify(&k);
    }
}
