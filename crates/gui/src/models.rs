//! The Phase 6 page models (`docs/specs/supporter-services.md` 15;
//! WP-GUI6), toolkit-independent, written in the core's source tree.
//!
//! They are compiled here (and in the Windows shell, which compiles this
//! crate's files the same way) until the core's `lib.rs` and
//! `window/mod.rs` declare them; the files use no `crate::` path and no
//! dependency the GUI lacks, so the same source compiles in both places.
//! Once the core declares them, this module becomes re-exports of
//! `hermitty_core::{pairing_ui, devices_ui, services_page, sync_page}` and
//! the picker module (the integration diff of WP-GUI6).

#[path = "../../core/src/pairing_ui.rs"]
pub mod pairing_ui;

#[path = "../../core/src/devices_ui.rs"]
pub mod devices_ui;

#[path = "../../core/src/services_page.rs"]
pub mod services_page;

#[path = "../../core/src/sync_page.rs"]
pub mod sync_page;

#[path = "../../core/src/window/session_picker.rs"]
pub mod session_picker;
