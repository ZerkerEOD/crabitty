//! The context every module shares (mobile spec 11.5; W0 complete).
//!
//! Modules meet only here, through `term::with_focused` and
//! `mobile_surface::FrameSource` (23.3). Cross-module happenings go
//! through [`Ctx::broadcast`]: every module's `on_signal` sees each
//! [`Signal`], so no package calls into another package's module.

use std::sync::{Arc, OnceLock};

use hermitty_crypto::KeyStore;
use hermitty_device_agent::DeviceAgent;
use hermitty_keychain::Keychain;
use hermitty_mobile_net::ChainVerifier;

use super::platform::DeviceSigner;
use super::rt;
use super::traits::{CoreEvents, PlatformKeyStore};
use super::types::{CoreConfig, NetworkKind};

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
    /// The device agent, created on first need (MHOSTS).
    pub agent: OnceLock<DeviceAgent>,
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

impl Ctx {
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
