//! The context every module shares (mobile spec 11.5; W0 complete).
//!
//! Modules meet only here, through `term::with_focused` and
//! `mobile_surface::FrameSource` (23.3). Cross-module happenings go
//! through [`Ctx::broadcast`]: every module's `on_signal` sees each
//! [`Signal`], so no package calls into another package's module.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hermitty_broker_client::{AddressPolicy, TrustRoots};
use hermitty_crypto::{KeyId, KeyStore, PublicKey};
use hermitty_device_agent::{AgentConfig, DeviceAgent};
use hermitty_keychain::Keychain;
use hermitty_mobile_net::{ChainVerifier, PlatformVerifier};
use hermitty_pairing::Platform;

use super::error::CoreError;
use super::platform::DeviceSigner;
use super::rt;
use super::traits::{CoreEvents, PlatformKeyStore};
use super::types::{CoreConfig, MobilePlatform, NetworkKind};

/// Something every module may need to react to. `on_signal` runs on the
/// caller's thread and must return quickly (11.1: under 5 ms); heavy work
/// goes to [`Ctx::pool`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signal {
    /// `MobileCore::on_foreground` (12.2).
    Foreground,
    /// `MobileCore::on_background` (12.2).
    Background,
    /// `MobileCore::on_network_changed` (7.5).
    NetworkChanged(NetworkKind),
    /// `MobileCore::on_memory_warning` (12.2).
    MemoryWarning,
    /// `MobileCore::shutdown` (12.2).
    Shutdown,
    /// A host was paired (hosts → push, sync).
    HostPaired {
        /// Daemon key id (hex).
        host: String,
    },
    /// A host was forgotten (hosts → term, push, agents).
    HostForgotten {
        /// Daemon key id (hex).
        host: String,
    },
    /// "Forget all hosts and keys" ran (6.4).
    EverythingForgotten,
    /// A host's `K_notify` epoch advanced (term → push: push.json's hosts
    /// index, 6.3).
    NotifyEpoch {
        /// Daemon key id (hex).
        host: String,
        /// The new epoch.
        epoch: u32,
    },
    /// A connection to a host succeeded (term → hosts: last connected,
    /// ticket renewal, push registration).
    HostConnected {
        /// Daemon key id (hex).
        host: String,
    },
    /// What is on screen changed (term → hosts: `last-view.json` and the
    /// host's last session and pane, 5.9, 6.3); `None`: no session shown.
    ViewChanged {
        /// The host, session and pane.
        view: Option<super::types::LastView>,
        /// The scroll position (the top row's id) when scrolled back.
        scroll: Option<u64>,
    },
    /// A connection found a key other than the pin (term → hosts: the
    /// `key_changed_ms` mark and `on_host_alert(KeyChanged)`, 6.5).
    KeyChanged {
        /// Daemon key id (hex).
        host: String,
    },
    /// A host refused this device as not paired (its key was revoked or
    /// expired there: a reconnect's hello refused `Forbidden`, or
    /// `Forbidden` to a request no paired device is refused; term →
    /// hosts: the `revoked_ms` mark and `on_host_alert(Revoked)`).
    HostRevoked {
        /// Daemon key id (hex).
        host: String,
    },
    /// A connection found that a host's announced next key became its
    /// only key (a promoted rotation, 7.3): the host's id changed from
    /// `old` to `new` (device agent → hosts, push, term: `hosts.json` and
    /// `push.json` are re-keyed). Handled synchronously by every module,
    /// before the connection's `HostConnected` is broadcast.
    HostRekeyed {
        /// The old daemon key id (hex).
        old: String,
        /// The new daemon key id (hex).
        new: String,
    },
    /// The settings changed (hosts → term, input, push).
    SettingsChanged,
}

/// The shared state (11.5). Deviations from 11.5 (spec 23 records them):
/// `signer` is a [`DeviceSigner`] (the key is created on first use, 6.1,
/// and `KeySigner::public` cannot fail), and `keychain` and `store` were
/// added (purging per service, 6.4; `open_push`'s adapter).
pub struct Ctx {
    /// The start configuration.
    pub config: CoreConfig,
    /// The device key (alias `device-identity`).
    pub signer: DeviceSigner,
    /// `KeychainStore` over [`super::platform::ForeignKeychain`].
    pub keys: Arc<dyn KeyStore>,
    /// The same store as a keychain (purge per service).
    pub keychain: Arc<dyn Keychain>,
    /// The shell's store as given.
    pub store: Arc<dyn PlatformKeyStore>,
    /// Chain validation over `PlatformTrust`.
    pub trust: Arc<dyn ChainVerifier>,
    /// The shell's core events.
    pub events: Arc<dyn CoreEvents>,
    /// The device agent, created on first need with the device name it
    /// was made with; replaced when that name changes and dropped by
    /// "Forget all hosts and keys" (6.4), so no agent keeps the old device
    /// key.
    pub agent: Mutex<Option<(String, Arc<DeviceAgent>)>>,
    /// Re-keyed hosts seen where no broadcast was possible (old, new),
    /// broadcast by [`Ctx::flush_rekeys`].
    pub rekeys: Mutex<Vec<(KeyId, KeyId)>>,
    /// Bounded worker threads (8).
    pub pool: rt::Pool,
    /// The clock.
    pub clock: Arc<dyn rt::Clock>,
    /// The hosts module's state (MHOSTS).
    pub hosts: crate::hosts::State,
    /// The term module's state (MTERM).
    pub term: crate::term::State,
    /// The input module's state (MINPUT).
    pub input: crate::input::State,
    /// The push module's state (MPUSH).
    pub push: crate::push::State,
    /// The agents module's state (MAGENTS).
    pub agents: crate::agents::State,
    /// The sync module's state (MSYNC).
    pub sync: crate::sync::State,
}

impl std::fmt::Debug for Ctx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ctx")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Each direct endpoint's connect step (7.1).
pub const CONNECT_STEP: Duration = Duration::from_secs(4);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Ctx {
    /// The device agent, created on first use (MHOSTS, MTERM, MPUSH and
    /// MAGENTS use it): `<state>` as its state directory, the device key
    /// (created now if absent, 6.1), the key store, the device name from
    /// the settings (5.3 item 5: the user's label, else the platform's
    /// name), and the broker's outer `wss` verified by the platform
    /// (`TrustRoots::Verifier`, 7.6). A changed device name makes a new
    /// agent for the next use (one in use keeps going).
    pub fn agent(&self) -> Result<Arc<DeviceAgent>, CoreError> {
        let name = crate::hosts::device_name(self);
        if let Some((n, a)) = lock(&self.agent).as_ref()
            && *n == name
        {
            return Ok(Arc::clone(a));
        }
        let signer = self.signer.signer()?;
        let platform = match self.config.platform {
            MobilePlatform::Android => Platform::Android,
            MobilePlatform::Ios => Platform::Ios,
        };
        let verifier: Arc<dyn rustls::client::danger::ServerCertVerifier> =
            PlatformVerifier::new(Arc::clone(&self.trust));
        let a = DeviceAgent::new(
            AgentConfig {
                state_dir: PathBuf::from(&self.config.state_dir),
                platform,
                device_name: name.clone(),
                broker_policy: AddressPolicy {
                    allow_plain_private: false,
                    roots: TrustRoots::Verifier(verifier),
                },
                connect_step: CONNECT_STEP,
            },
            signer,
            Arc::clone(&self.keys),
        )
        .map_err(|e| CoreError::internal(e.to_string()))?;
        let mut g = lock(&self.agent);
        // A racing first use built an equal agent: the one kept wins.
        if let Some((n, held)) = g.as_ref()
            && *n == name
        {
            return Ok(Arc::clone(held));
        }
        let a = Arc::new(a);
        *g = Some((name, Arc::clone(&a)));
        Ok(a)
    }

    /// Drops the device agent (6.4: after the device key was deleted, the
    /// next use makes a new key and a new agent).
    pub fn reset_agent(&self) {
        lock(&self.agent).take();
    }

    /// Records what a connection to `asked` presented: a different key
    /// means a promoted rotation (the agent re-keyed `daemons.json`, 7.3),
    /// remembered for [`Ctx::flush_rekeys`].
    pub fn key_seen(&self, asked: &KeyId, presented: &PublicKey) {
        let new = presented.key_id();
        if new != *asked {
            lock(&self.rekeys).push((*asked, new));
        }
    }

    /// Takes the re-key recorded for `old`, if any (a host being forgotten
    /// is forgotten under its current id; nothing is broadcast for it).
    pub fn take_rekey(&self, old: &KeyId) -> Option<KeyId> {
        let mut g = lock(&self.rekeys);
        let i = g.iter().position(|(o, _)| o == old)?;
        Some(g.remove(i).1)
    }

    /// Drops every recorded re-key unannounced ("Forget all hosts and
    /// keys" deletes the state they would move).
    pub fn discard_rekeys(&self) {
        lock(&self.rekeys).clear();
    }

    /// Broadcasts [`Signal::HostRekeyed`] for each re-key recorded by
    /// [`Ctx::key_seen`].
    pub fn flush_rekeys(self: &Arc<Self>) {
        let all = std::mem::take(&mut *lock(&self.rekeys));
        for (old, new) in all {
            self.broadcast(&Signal::HostRekeyed {
                old: old.hex(),
                new: new.hex(),
            });
        }
    }

    /// Hands `s` to every module, hosts first.
    pub fn broadcast(self: &Arc<Self>, s: &Signal) {
        crate::hosts::on_signal(self, s);
        crate::term::on_signal(self, s);
        crate::input::on_signal(self, s);
        crate::push::on_signal(self, s);
        crate::agents::on_signal(self, s);
        crate::sync::on_signal(self, s);
    }
}
