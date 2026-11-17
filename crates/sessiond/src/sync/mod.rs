//! The sync agent of a desktop's local daemon (supporter-services spec
//! 11): triggers, the `FileSet` over config, themes and plugin files,
//! conflicts, joins at pairing and by mailbox, rotation. It implements
//! `crate::msg::SyncPort`.
//!
//! Owner: WP-SYNCD (wave 3); empty in the WP-0 skeleton.
