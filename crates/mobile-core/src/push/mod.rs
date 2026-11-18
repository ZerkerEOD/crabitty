//! Push registration, relay grants, the push.json index, missed alerts and
//! the app-process push openers (MPUSH; mobile spec 8, 11.3). MPUSH also
//! owns `crates/mobile-push/**` bodies.
//!
//! W0 stubs with the final signatures; `open_push` and `open_webpush`
//! already forward to the push crate through the key-store adapter.

use std::sync::Arc;

use hermitty_mobile_push::{NotificationContent, PushOpen};

use crate::api::ctx::{Ctx, Signal};
use crate::api::platform::PushStoreAdapter;
use crate::api::rt::Completion;
use crate::api::{CoreError, PlatformKeyStore, PushRegistration, WebPushKeys};

/// The module's state in [`Ctx`] (MPUSH's own type).
#[derive(Debug, Default)]
pub struct State {}

/// Every [`Signal`] (`HostPaired`, `HostForgotten`, `NotifyEpoch`,
/// `HostConnected`: registration steps 2 to 4 of 8.2 and push.json).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let _ = (ctx, s);
}

/// See `MobileCore::push_register`.
pub fn push_register(ctx: &Arc<Ctx>, registration: PushRegistration) -> Completion<()> {
    let _ = (ctx, registration);
    Completion::not_implemented()
}

/// See `MobileCore::push_unregister`.
pub fn push_unregister(ctx: &Arc<Ctx>) -> Completion<()> {
    let _ = ctx;
    Completion::not_implemented()
}

/// See `MobileCore::set_host_push`.
pub fn set_host_push(ctx: &Arc<Ctx>, host: String, on: bool) -> Result<(), CoreError> {
    let _ = (ctx, host, on);
    Err(CoreError::NotImplemented)
}

/// See `MobileCore::webpush_keys`.
pub fn webpush_keys(ctx: &Arc<Ctx>) -> Result<WebPushKeys, CoreError> {
    let _ = ctx;
    Err(CoreError::NotImplemented)
}

/// See `MobileCore::missed_alerts`.
pub fn missed_alerts(ctx: &Arc<Ctx>) -> Completion<Vec<NotificationContent>> {
    let _ = ctx;
    Completion::not_implemented()
}

/// See `api::open_push`: the push crate over the adapted store (11.3).
pub fn open_push(
    state_dir: String,
    store: Arc<dyn PlatformKeyStore>,
    payload: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    hermitty_mobile_push::open_push(
        state_dir,
        Arc::new(PushStoreAdapter(store)),
        payload,
        now_ms,
    )
}

/// See `api::open_webpush`.
pub fn open_webpush(
    state_dir: String,
    store: Arc<dyn PlatformKeyStore>,
    body: Vec<u8>,
    now_ms: u64,
) -> PushOpen {
    hermitty_mobile_push::open_webpush(state_dir, Arc::new(PushStoreAdapter(store)), body, now_ms)
}
