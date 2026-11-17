//! The daemon's broker link (supporter-services spec 8.3 to 8.5): the
//! control socket with the deposited tunnel grant, data sockets served as
//! TLS server connections, tickets and `TicketRenew`, the deny list on
//! revocation, re-registration after a key rotation. It implements
//! `crate::msg::BrokerPort`.
//!
//! Owner: WP-BROKERD (wave 3); empty in the WP-0 skeleton.
