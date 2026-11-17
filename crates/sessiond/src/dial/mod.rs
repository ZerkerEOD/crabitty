//! Dialling for local clients (supporter-services spec 6.5, 13.2): the
//! device identity, the TLS client handshake over TCP or the broker, the
//! splice, the 16-connection bound and `DeviceProof`. It implements
//! `crate::msg::DialPort`; the connection layer hands it the local
//! connection on `Dial` (wired at the J3 integration pass).
//!
//! Owner: WP-DIAL (wave 3); empty in the WP-0 skeleton.
