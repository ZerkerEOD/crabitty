//! The seam between the broker service and the broker client's
//! [`DaemonLink`] (supporter-services spec 8.3 to 8.5): the product starts
//! a real link ([`SystemConnector`]); the service's tests start a fake one.
//!
//! The one addition to the link is the **reconnection hook**: the link's
//! clock is asked to sleep before every reconnection, and the hook runs
//! there, so the service re-queues the denied ticket ids before the next
//! registration (the Go broker's deny list is in memory only, 8.5; J2).
//! Queued ids are sent right after `ok`, before the link reads any
//! rendezvous.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_broker_client::{
    AddressPolicy, BrokerState, BrokerUrl, DaemonLink, LinkClock, LinkOptions, LinkTiming,
    LinkWake, RendezvousSink, SystemLinkClock,
};
use hermitty_crypto::KeySigner;

/// What runs before every reconnection of a link.
pub type ReconnectHook = Arc<dyn Fn() + Send + Sync>;

/// A running broker link, as the service uses it ([`DaemonLink`] in the
/// product).
pub trait Link: Send + Sync {
    /// Its state (8.3).
    fn state(&self) -> BrokerState;
    /// Queues ticket ids for `deny` (8.5); kept until sent.
    fn deny(&self, tids: Vec<[u8; 16]>);
    /// Deposits (or removes) the tunnel grant; a link waiting for one
    /// retries at once.
    fn set_grant(&self, grant: Option<String>);
    /// The latest refusal that did not end the registration (`limit`,
    /// `deny_full`).
    fn last_refusal(&self) -> Option<(String, Option<String>)>;
    /// The named limits the broker said it enforces (`tunnel.*`, values
    /// as the grant carried them; shown, never interpreted).
    fn limits(&self) -> BTreeMap<String, u64>;
    /// Successful registrations so far, and data sockets that failed to
    /// open.
    fn counters(&self) -> (u64, u64);
    /// Stops it; idempotent. May block until its thread ends.
    fn stop(&self);
}

/// Everything a link starts with.
pub struct LinkStart {
    /// The broker (without credential).
    pub url: BrokerUrl,
    /// `broker.allow_plain_private` (8.7).
    pub allow_plain_private: bool,
    /// The daemon identity (registration).
    pub key: Arc<dyn KeySigner>,
    /// The routing id (`devices.json`, 8.3).
    pub routing_id: [u8; 16],
    /// The tunnel grant, if one is deposited.
    pub grant: Option<String>,
    /// Runs before every reconnection (not before the first connection:
    /// the service queues the deny list right after the start).
    pub before_reconnect: ReconnectHook,
    /// Where the data sockets go.
    pub sink: Arc<dyn RendezvousSink>,
}

impl std::fmt::Debug for LinkStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkStart")
            .field("url", &self.url)
            .field("allow_plain_private", &self.allow_plain_private)
            .field("grant", &self.grant.as_ref().map(|_| "<grant>"))
            .finish_non_exhaustive()
    }
}

/// Starts links.
pub trait Connector: Send + Sync {
    /// A running link.
    fn start(&self, s: LinkStart) -> Arc<dyn Link>;
}

/// The product's connector: [`DaemonLink`] with the specification's
/// timers, the system clock and the system's trust roots.
#[derive(Clone, Debug, Default)]
pub struct SystemConnector {
    /// The outer TLS's trust anchors and the plain-`ws` opt-in (the opt-in
    /// is replaced by the configuration's at every start). The product
    /// uses the system's roots; tests name a test CA.
    pub policy: AddressPolicy,
    /// The link's timers ([`LinkTiming::default`] in the product).
    pub timing: LinkTiming,
}

impl Connector for SystemConnector {
    fn start(&self, s: LinkStart) -> Arc<dyn Link> {
        let mut policy = self.policy.clone();
        policy.allow_plain_private = s.allow_plain_private;
        let mut o = LinkOptions::new(s.url, s.key, s.routing_id, s.grant, policy);
        o.timing = self.timing;
        o.clock = Arc::new(HookClock {
            inner: SystemLinkClock,
            hook: s.before_reconnect,
        });
        Arc::new(RealLink(DaemonLink::start(o, s.sink)))
    }
}

/// The system clock whose `sleep` (called by the link only between two
/// connections) runs the reconnection hook first.
struct HookClock {
    inner: SystemLinkClock,
    hook: ReconnectHook,
}

impl LinkClock for HookClock {
    fn now(&self) -> Instant {
        self.inner.now()
    }

    fn sleep(&self, d: Duration, wake: &LinkWake) {
        (self.hook)();
        self.inner.sleep(d, wake);
    }

    fn jitter(&self) -> f64 {
        self.inner.jitter()
    }
}

/// [`DaemonLink`] as a [`Link`].
struct RealLink(DaemonLink);

impl Link for RealLink {
    fn state(&self) -> BrokerState {
        self.0.state()
    }
    fn deny(&self, tids: Vec<[u8; 16]>) {
        self.0.deny(tids);
    }
    fn set_grant(&self, grant: Option<String>) {
        self.0.set_grant(grant);
    }
    fn last_refusal(&self) -> Option<(String, Option<String>)> {
        self.0.last_refusal()
    }
    fn limits(&self) -> BTreeMap<String, u64> {
        self.0.limits()
    }
    fn counters(&self) -> (u64, u64) {
        self.0.counters()
    }
    fn stop(&self) {
        self.0.stop();
    }
}
