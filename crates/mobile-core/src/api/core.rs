//! `MobileCore` (mobile spec 11.2). Every exported method forwards to the
//! function of the same name in its owning module; the lifecycle methods
//! broadcast a [`Signal`] to every module (the hosts module first).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_crypto::KeychainStore;
use crabitty_mobile_push::NotificationContent;

use super::ctx::{Ctx, Signal};
use super::error::CoreError;
use super::objects::{AgentsChannel, TerminalSession};
use super::platform::{DeviceSigner, ForeignKeychain, ForeignTrust};
use super::rt;
use super::traits::{
    AgentsEvents, CoreEvents, PlatformKeyStore, PlatformSigner, PlatformTrust, TerminalEvents,
};
use super::types::{
    AttachOptions, CoreConfig, FingerprintCheck, HardwareLevel, HostSummary, LastView, NetworkKind,
    PushRegistration, RelayPushInfo, RenewReport, RoutePref, SessionSummary, Settings, SyncInfo,
    ThemeInfo, WebPushKeys,
};

/// How long `shutdown` waits for the core's threads (12.2).
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(2);

/// The phone core: one per app process.
#[derive(Debug, uniffi::Object)]
pub struct MobileCore {
    ctx: Arc<Ctx>,
}

impl MobileCore {
    /// The core with an explicit clock (host tests and the exit tests;
    /// not exported).
    pub fn with_clock(
        config: CoreConfig,
        signer: Arc<dyn PlatformSigner>,
        store: Arc<dyn PlatformKeyStore>,
        trust: Arc<dyn PlatformTrust>,
        events: Arc<dyn CoreEvents>,
        clock: Arc<dyn rt::Clock>,
    ) -> Result<Arc<Self>, CoreError> {
        let keychain: Arc<ForeignKeychain> = Arc::new(ForeignKeychain(Arc::clone(&store)));
        let ctx = Arc::new(Ctx {
            config,
            signer: DeviceSigner::new(signer),
            keys: Arc::new(KeychainStore::new(Box::new(ForeignKeychain(Arc::clone(
                &store,
            ))))),
            keychain,
            store,
            trust: Arc::new(ForeignTrust(trust)),
            events,
            agent: Mutex::new(None),
            rekeys: Mutex::new(Vec::new()),
            pool: rt::Pool::default(),
            clock,
            hosts: crate::hosts::State::default(),
            term: crate::term::State::default(),
            input: crate::input::State::default(),
            push: crate::push::State::default(),
            agents: crate::agents::State::default(),
            sync: crate::sync::State::default(),
        });
        crate::hosts::start(&ctx)?;
        Ok(Arc::new(Self { ctx }))
    }

    /// The shared context (crate-internal tests).
    #[must_use]
    #[allow(dead_code)] // used by tests and wave-1 packages
    pub(crate) fn ctx(&self) -> &Arc<Ctx> {
        &self.ctx
    }
}

#[uniffi::export]
impl MobileCore {
    /// Starts the core (no network; 17: ≤ 30 ms on the host).
    #[uniffi::constructor]
    pub fn new(
        config: CoreConfig,
        signer: Arc<dyn PlatformSigner>,
        store: Arc<dyn PlatformKeyStore>,
        trust: Arc<dyn PlatformTrust>,
        events: Arc<dyn CoreEvents>,
    ) -> Result<Arc<Self>, CoreError> {
        Self::with_clock(
            config,
            signer,
            store,
            trust,
            events,
            Arc::new(rt::SystemClock),
        )
    }

    // ------------------------------------------------------- lifecycle

    /// The app came to the foreground (12.2).
    pub fn on_foreground(&self) {
        self.ctx.broadcast(&Signal::Foreground);
    }

    /// The app went to the background (12.2).
    pub fn on_background(&self) {
        self.ctx.broadcast(&Signal::Background);
    }

    /// The network changed (7.5).
    pub fn on_network_changed(&self, kind: NetworkKind) {
        self.ctx.broadcast(&Signal::NetworkChanged(kind));
    }

    /// The OS is low on memory (12.2).
    pub fn on_memory_warning(&self) {
        self.ctx.broadcast(&Signal::MemoryWarning);
    }

    /// Detaches everything and joins the core's threads (at most 2 s).
    pub fn shutdown(&self) {
        self.ctx.broadcast(&Signal::Shutdown);
        self.ctx.pool.shutdown(SHUTDOWN_BUDGET);
    }

    // ------------------------------------------------------ this device

    /// The device key's fingerprint; creates the key if absent.
    pub fn device_fingerprint(&self) -> Result<String, CoreError> {
        crate::hosts::device_fingerprint(&self.ctx)
    }

    /// Where the device key lives.
    pub fn device_hardware(&self) -> HardwareLevel {
        crate::hosts::device_hardware(&self.ctx)
    }

    /// "Forget all hosts and keys" (6.4).
    pub async fn forget_everything(&self) -> Result<(), CoreError> {
        crate::hosts::forget_everything(&self.ctx).await
    }

    // ------------------------------------------------------------ hosts

    /// The paired hosts.
    pub fn hosts(&self) -> Vec<HostSummary> {
        crate::hosts::hosts(&self.ctx)
    }

    /// One host.
    pub fn host(&self, id: String) -> Option<HostSummary> {
        crate::hosts::host(&self.ctx, id)
    }

    /// Sets or clears a host's local label.
    pub fn set_host_label(&self, id: String, label: Option<String>) -> Result<(), CoreError> {
        crate::hosts::set_host_label(&self.ctx, id, label)
    }

    /// Sets a host's route preference.
    pub fn set_route_pref(&self, id: String, pref: RoutePref) -> Result<(), CoreError> {
        crate::hosts::set_route_pref(&self.ctx, id, pref)
    }

    /// Forgets a host; with `tell_host`, sends `DeviceLeave` first (6.4).
    pub async fn forget_host(&self, id: String, tell_host: bool) -> Result<(), CoreError> {
        crate::hosts::forget_host(&self.ctx, id, tell_host).await
    }

    // ---------------------------------------------------------- pairing

    /// Pairs from a pairing URI (5.3).
    pub async fn pair(&self, uri: String) -> Result<HostSummary, CoreError> {
        crate::hosts::pair(&self.ctx, uri).await
    }

    /// Short-code step 1: the fingerprint to compare (5.3 item 3).
    pub async fn pair_check(
        &self,
        endpoint: String,
        short_code: String,
    ) -> Result<FingerprintCheck, CoreError> {
        crate::hosts::pair_check(&self.ctx, endpoint, short_code).await
    }

    /// Short-code step 2, after the user confirmed the fingerprint.
    pub async fn pair_confirmed(
        &self,
        endpoint: String,
        short_code: String,
        key_id: String,
    ) -> Result<HostSummary, CoreError> {
        crate::hosts::pair_confirmed(&self.ctx, endpoint, short_code, key_id).await
    }

    // --------------------------------------------------------- sessions

    /// The host's sessions (5.4).
    pub async fn sessions(&self, host: String) -> Result<Vec<SessionSummary>, CoreError> {
        crate::term::sessions(&self.ctx, host).await
    }

    /// Attaches to a session (5.5). Idempotent: an attach of a session
    /// that is attached or attaching completes with that same
    /// `TerminalSession` (the core re-attaches by itself after the
    /// background, 12.3); after `TerminalSession::detach` a new attach
    /// makes a new attachment.
    pub async fn attach(
        &self,
        host: String,
        options: AttachOptions,
        events: Arc<dyn TerminalEvents>,
    ) -> Result<Arc<TerminalSession>, CoreError> {
        crate::term::attach(&self.ctx, host, options, events).await
    }

    /// Where the app was (5.9).
    pub fn last_view(&self) -> Option<LastView> {
        crate::hosts::last_view(&self.ctx)
    }

    // ----------------------------------------------------------- agents

    /// Opens the host's agents channel without an attachment (9).
    pub async fn agents(
        &self,
        host: String,
        events: Arc<dyn AgentsEvents>,
    ) -> Result<Arc<AgentsChannel>, CoreError> {
        crate::agents::agents(&self.ctx, host, events).await
    }

    // --------------------------------------------------------- settings

    /// The settings (5.8).
    pub fn settings(&self) -> Settings {
        crate::hosts::settings(&self.ctx)
    }

    /// Saves the settings; ignores the `*_redacted` fields.
    pub fn update_settings(&self, settings: Settings) -> Result<(), CoreError> {
        crate::hosts::update_settings(&self.ctx, settings)
    }

    /// Sets or removes the relay URL (5.8).
    pub async fn set_relay_url(&self, url: Option<String>) -> Result<(), CoreError> {
        crate::hosts::set_relay_url(&self.ctx, url).await
    }

    /// Sets or removes the sync URL (10).
    pub async fn set_sync_url(&self, url: Option<String>) -> Result<(), CoreError> {
        crate::hosts::set_sync_url(&self.ctx, url).await
    }

    /// The terminal themes.
    pub fn themes(&self) -> Vec<ThemeInfo> {
        crate::hosts::themes(&self.ctx)
    }

    /// "Copy diagnostics": redacted text (5.8).
    pub fn diagnostics(&self) -> String {
        crate::hosts::diagnostics(&self.ctx)
    }

    // ------------------------------------------------------------- push

    /// A new push token from the shell (8.2).
    pub async fn push_register(&self, registration: PushRegistration) -> Result<(), CoreError> {
        crate::push::push_register(&self.ctx, registration).await
    }

    /// Notifications off: unregisters everywhere (8.2 item 5).
    pub async fn push_unregister(&self) -> Result<(), CoreError> {
        crate::push::push_unregister(&self.ctx).await
    }

    /// Notifications on or off for one host.
    pub fn set_host_push(&self, host: String, on: bool) -> Result<(), CoreError> {
        crate::push::set_host_push(&self.ctx, host, on)
    }

    /// The Web Push public keys, created if absent (8.4).
    pub fn webpush_keys(&self) -> Result<WebPushKeys, CoreError> {
        crate::push::webpush_keys(&self.ctx)
    }

    /// The VAPID public key (base64url, 65 bytes) of the relay `host`'s
    /// watch names, once registration reached it (8.4: the shell passes it
    /// to a UnifiedPush distributor that supports VAPID).
    pub fn push_vapid_key(&self, host: String) -> Option<String> {
        crate::push::vapid_key(&self.ctx, &host)
    }

    /// The configured relay's providers and VAPID key (18.5); `Invalid`
    /// when no relay is set, `Unreachable` when it does not answer.
    pub async fn relay_push_info(&self) -> Result<RelayPushInfo, CoreError> {
        crate::push::relay_push_info(&self.ctx).await
    }

    /// Alerts the push provider lost (8.3).
    pub async fn missed_alerts(&self) -> Result<Vec<NotificationContent>, CoreError> {
        crate::push::missed_alerts(&self.ctx).await
    }

    /// Renews tickets that expire within 12 h (7.4).
    pub async fn renew_tickets(&self) -> Result<RenewReport, CoreError> {
        crate::hosts::renew_tickets(&self.ctx).await
    }

    // ------------------------------------------------------- theme sync

    /// Joins theme sync with a re-join URI (10).
    pub async fn sync_join(&self, uri: String) -> Result<SyncInfo, CoreError> {
        crate::sync::sync_join(&self.ctx, uri).await
    }

    /// Theme sync status.
    pub fn sync_info(&self) -> SyncInfo {
        crate::sync::sync_info(&self.ctx)
    }

    /// A theme sync round now.
    pub async fn sync_now(&self) -> Result<SyncInfo, CoreError> {
        crate::sync::sync_now(&self.ctx).await
    }

    /// Leaves theme sync.
    pub fn sync_leave(&self) -> Result<(), CoreError> {
        crate::sync::sync_leave(&self.ctx)
    }
}
