//! Sequence numbers and the one-request-in-flight rule (spec 15.3).
//!
//! The relay accepts a signed request only if its `seq` is above the last
//! one it accepted for that key and role, so a sender must never have two
//! requests of one key and role in flight to one relay: they could arrive
//! reordered and the later one would be refused as a replay. The
//! [`Sequencer`] enforces this structurally: a request needs a [`Ticket`],
//! and a second ticket for the same key, role and relay is refused while
//! the first is alive.
//!
//! The counter is per key (not per role or relay: one growing counter is
//! above every relay's last value for every role), persisted through a
//! [`SeqStore`] before the request is sent, and only grows. A relay's
//! `replay` answer never moves it: a hostile relay could otherwise push
//! it to the top of the range and lock the key out of every other relay.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crabitty_crypto::KeyId;

use crate::RelayError;

/// Which role a key signs a request in (the relay keeps a seq per key and
/// role, spec 15.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// The daemon key: enrol, heartbeat, bye, watches, status.
    Daemon,
    /// A device key: inbox reads and acknowledgements.
    Device,
}

/// Persistent storage of each key's last used seq.
pub trait SeqStore: Send + Sync {
    /// The last seq used with `key` (0 if none).
    fn load(&self, key: &KeyId) -> Result<u64, String>;
    /// Records `seq` as the last used with `key`, durably, before the
    /// request carrying it is sent.
    fn store(&self, key: &KeyId, seq: u64) -> Result<(), String>;
}

/// A [`SeqStore`] in memory (tests; a daemon persists its counters).
#[derive(Debug, Default)]
pub struct MemorySeqStore {
    map: Mutex<HashMap<KeyId, u64>>,
}

impl SeqStore for MemorySeqStore {
    fn load(&self, key: &KeyId) -> Result<u64, String> {
        let m = self
            .map
            .lock()
            .map_err(|_| "seq store poisoned".to_string())?;
        Ok(m.get(key).copied().unwrap_or(0))
    }

    fn store(&self, key: &KeyId, seq: u64) -> Result<(), String> {
        let mut m = self
            .map
            .lock()
            .map_err(|_| "seq store poisoned".to_string())?;
        m.insert(*key, seq);
        Ok(())
    }
}

#[derive(Default)]
struct Inner {
    last: HashMap<KeyId, u64>,
    in_flight: HashSet<(KeyId, Role, String)>,
}

/// Hands out seqs and enforces one request in flight per key, role and
/// relay origin. Share one per process (`Arc`) between the agent and the
/// watchers.
pub struct Sequencer {
    store: Box<dyn SeqStore>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Sequencer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sequencer").finish_non_exhaustive()
    }
}

impl Sequencer {
    /// Over a store.
    #[must_use]
    pub fn new(store: Box<dyn SeqStore>) -> Self {
        Self {
            store,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// In memory (tests).
    #[must_use]
    pub fn in_memory() -> Self {
        Self::new(Box::new(MemorySeqStore::default()))
    }

    /// Takes the next seq for `key` and marks `(key, role, origin)` in
    /// flight until the ticket is dropped. Refused with
    /// [`RelayError::Busy`] while another ticket for the same triple is
    /// alive, and with [`RelayError::Seq`] if the store fails (the request
    /// is then not sent) or the counter is exhausted.
    pub fn begin(&self, key: KeyId, role: Role, origin: &str) -> Result<Ticket<'_>, RelayError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| RelayError::Seq("sequencer poisoned".into()))?;
        let slot = (key, role, origin.to_string());
        if inner.in_flight.contains(&slot) {
            return Err(RelayError::Busy);
        }
        let last = match inner.last.get(&key) {
            Some(&v) => v,
            None => self.store.load(&key).map_err(RelayError::Seq)?,
        };
        let seq = last
            .checked_add(1)
            .ok_or_else(|| RelayError::Seq("sequence numbers exhausted".into()))?;
        self.store.store(&key, seq).map_err(RelayError::Seq)?;
        inner.last.insert(key, seq);
        inner.in_flight.insert(slot.clone());
        Ok(Ticket {
            owner: self,
            slot: Some(slot),
            seq,
        })
    }
}

/// A seq reserved for one request; the request's key, role and relay are
/// in flight until it is dropped.
pub struct Ticket<'a> {
    owner: &'a Sequencer,
    slot: Option<(KeyId, Role, String)>,
    seq: u64,
}

impl Ticket<'_> {
    /// The seq to send.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take()
            && let Ok(mut inner) = self.owner.inner.lock()
        {
            inner.in_flight.remove(&slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seqs_grow_and_one_ticket_per_key_role_and_relay() {
        let s = Sequencer::in_memory();
        let k = KeyId([1; 16]);
        let t1 = s.begin(k, Role::Daemon, "https://a").unwrap();
        assert_eq!(t1.seq(), 1);
        assert!(matches!(
            s.begin(k, Role::Daemon, "https://a"),
            Err(RelayError::Busy)
        ));
        // Other role or other relay: allowed, and the counter is shared.
        let t2 = s.begin(k, Role::Device, "https://a").unwrap();
        let t3 = s.begin(k, Role::Daemon, "https://b").unwrap();
        assert_eq!((t2.seq(), t3.seq()), (2, 3));
        drop(t1);
        assert_eq!(s.begin(k, Role::Daemon, "https://a").unwrap().seq(), 4);
    }

    struct Failing;
    impl SeqStore for Failing {
        fn load(&self, _: &KeyId) -> Result<u64, String> {
            Ok(u64::MAX - 1)
        }
        fn store(&self, _: &KeyId, seq: u64) -> Result<(), String> {
            if seq == u64::MAX {
                Ok(())
            } else {
                Err("disk full".into())
            }
        }
    }

    #[test]
    fn store_failure_and_exhaustion_refuse() {
        let s = Sequencer::new(Box::new(Failing));
        let k = KeyId([2; 16]);
        assert_eq!(s.begin(k, Role::Daemon, "o").unwrap().seq(), u64::MAX);
        assert!(matches!(
            s.begin(k, Role::Daemon, "o"),
            Err(RelayError::Seq(_))
        ));
    }
}
