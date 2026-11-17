//! The grant agent and service URLs (supporter-services spec 9.5,
//! 9.6): credentials in the key store, renewal, deposits, `GrantNeeds`,
//! `ServiceSet` only from local and SSH peers, credential wiping and
//! redaction, paired-device watches (`WatchPaired`, 10.2), push targets
//! (`PushTarget`, 10.3) and `K_notify` epochs. It implements
//! `crate::msg::ServicesPort`.
//!
//! Owner: WP-SERVICES (wave 3); empty in the WP-0 skeleton.
