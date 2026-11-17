//! The device registry service (supporter-services spec 4): `devices.json`
//! (the only owner of the file, 27.4), the unpaired path and pairing (7.3),
//! the SSH bootstrap (7.4), roles into `PeerInfo` (4.3), revocation through
//! the actor (4.4), device and daemon key rotation (7.7), invitations and
//! their join wraps (7.1, 11.3), `DaemonInfo` and `IdentityRequest2`. It
//! implements `crate::msg::DevicesPort`.
//!
//! Owner: WP-DEVICES (wave 2); empty in the WP-0 skeleton.
