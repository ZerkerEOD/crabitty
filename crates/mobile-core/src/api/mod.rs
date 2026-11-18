//! The exported interface (mobile spec 11; integration-owned). No package
//! edits this directory: an interface change goes through the integration
//! owner, who amends spec 11 and regenerates the bindings (23.3).

mod core;
pub mod ctx;
mod error;
mod objects;
pub mod platform;
pub mod rt;
mod traits;
mod types;

use std::sync::Arc;

pub use self::core::MobileCore;
pub use error::{CoreError, PlatformError};
pub use hermitty_mobile_push::{NotificationContent, PushOpen};
pub use objects::{AgentsChannel, RenderSurface, TerminalSession};
pub use traits::{
    AgentsEvents, CoreEvents, PlatformKeyStore, PlatformSigner, PlatformTrust, TerminalEvents,
};
pub use types::*;

/// The product's naming from the brand crate (W0 complete).
#[uniffi::export]
pub fn brand() -> BrandInfo {
    use hermitty_brand as b;
    BrandInfo {
        product_name: b::PRODUCT_NAME.into(),
        app_id: b::APP_ID.into(),
        android_package: b::ANDROID_PACKAGE.into(),
        credit_line: b::CREDIT_LINE.into(),
        credit_intro: b::CREDIT_INTRO.into(),
        credit_name: b::CREDIT_NAME.into(),
        credit_handle: b::CREDIT_HANDLE.into(),
        pair_uri_scheme: b::PAIR_URI_SCHEME.into(),
        core_version: env!("CARGO_PKG_VERSION").into(),
    }
}

/// What a scanned or pasted text is (offline; 5.3).
#[uniffi::export]
pub fn parse_pair_input(text: String) -> PairPreview {
    crate::hosts::parse_pair_input(text)
}

/// The fingerprint (`SHA256:` + 22 characters) of a daemon key id.
#[uniffi::export]
pub fn fingerprint_of(key_id: String) -> Result<String, CoreError> {
    crate::hosts::fingerprint_of(key_id)
}

/// Opens a push payload in the app process (8.3); see
/// `hermitty_mobile_push::open_push`.
#[uniffi::export]
pub fn open_push(
    state_dir: String,
    store: Arc<dyn PlatformKeyStore>,
    payload: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    crate::push::open_push(state_dir, store, payload, now_ms)
}

/// Opens a Web Push body in the app process (8.4).
#[uniffi::export]
pub fn open_webpush(
    state_dir: String,
    store: Arc<dyn PlatformKeyStore>,
    body: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    crate::push::open_webpush(state_dir, store, body, now_ms)
}
