//! The TLS listener (supporter-services spec 6.1 to 6.3): the bind
//! policy, the endpoint list's live reload, the pre-authentication and
//! unpaired rate limits, the ClientHello cap, the bounded handshake pool
//! and the failure summaries; accepted connections are served by
//! `crate::conn` with their `PeerInfo` and exporter.
//!
//! Owner: WP-LISTEN (wave 2); empty in the WP-0 skeleton.
