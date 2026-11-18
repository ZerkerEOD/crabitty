//! The daemon identity (spec 18.4) as the relay uses it: the key-store
//! entry the access log shares (service `APP_ID`, name
//! `access_log::IDENTITY_NAME`), created on first need: enrolment, a watch
//! granted, or this daemon's device key asked for (`IdentityRequest`).
//!
//! Nothing here runs at daemon start. Reading the key store can wait for a
//! locked keyring (up to its own prompt's 120 s, 18.3), so the identity is
//! only ever loaded on the relay's own threads or on the worker thread of
//! the request that needs it; the actor and the start-up path read the key
//! id from the state file instead ([`super::state::cached_key_id`]), which
//! this module keeps current whenever it loads or creates the key.

use std::sync::{Arc, Mutex, PoisonError};

use hermitty_crypto::{Identity, KeyStore};

use super::state::StateFile;
use crate::access_log::{IDENTITY_NAME, identity_service};

/// The lazily loaded identity, shared by the agent, the watchers and the
/// request workers.
pub struct Identities {
    store: Option<Arc<dyn KeyStore>>,
    state: Arc<StateFile>,
    cell: Mutex<Option<Arc<Identity>>>,
}

impl std::fmt::Debug for Identities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identities")
            .field("store", &self.store.is_some())
            .finish_non_exhaustive()
    }
}

impl Identities {
    /// Over the daemon's key store (`None`: no identity can exist).
    #[must_use]
    pub fn new(store: Option<Arc<dyn KeyStore>>, state: Arc<StateFile>) -> Self {
        Self {
            store,
            state,
            cell: Mutex::new(None),
        }
    }

    /// The identity, loaded once, or created when `create` and none is
    /// stored. Blocks while the key store answers (never call it on the
    /// actor). Creation is serialised here; if another user of the same
    /// entry (the access log) stored a key at the same moment, the stored
    /// one wins, so this daemon signs with one key.
    ///
    /// # Errors
    /// No key store, a locked or failing key store, a stored entry that is
    /// not a P-256 key, or (without `create`) no identity yet.
    pub fn get(&self, create: bool) -> Result<Arc<Identity>, String> {
        let mut cell = self.cell.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = cell.as_ref() {
            return Ok(Arc::clone(id));
        }
        let store = self
            .store
            .as_ref()
            .ok_or("this daemon has no key store for its identity")?;
        let service = identity_service();
        let id = if create {
            let made = Identity::load_or_create(&**store, service, IDENTITY_NAME)
                .map_err(|e| format!("identity: {e}"))?;
            // Read back what the store kept (a concurrent creation by the
            // access log may have replaced ours).
            match store.get(service, IDENTITY_NAME) {
                Ok(Some(der)) => {
                    let der = hermitty_crypto::zeroize::Zeroizing::new(der);
                    Identity::from_pkcs8(&der).map_err(|e| format!("identity: {e}"))?
                }
                _ => made,
            }
        } else {
            match store
                .get(service, IDENTITY_NAME)
                .map_err(|e| format!("identity: {e}"))?
            {
                Some(der) => {
                    let der = hermitty_crypto::zeroize::Zeroizing::new(der);
                    Identity::from_pkcs8(&der).map_err(|e| format!("identity: {e}"))?
                }
                None => return Err("this daemon has no identity yet".into()),
            }
        };
        let id = Arc::new(id);
        let hex = id.key_id().hex();
        // The key id is public; a failed write only delays its use in the
        // hello and the events' host id to a later load.
        if let Err(e) = self.state.update(|s| s.key_id = Some(hex)) {
            eprintln!(
                "{}: relay: cannot record the identity's key id: {e}",
                hermitty_brand::SESSION_BINARY_NAME
            );
        }
        *cell = Some(Arc::clone(&id));
        Ok(id)
    }

    /// Forgets the loaded identity, so the next [`Identities::get`] reads
    /// the key store again (after a daemon key switch, supporter-services
    /// 7.7).
    pub fn reload(&self) {
        *self.cell.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The identity if it was already loaded (never touches the store).
    #[must_use]
    pub fn loaded(&self) -> Option<Arc<Identity>> {
        self.cell
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The key store (watch keys live there too).
    #[must_use]
    pub fn store(&self) -> Option<&Arc<dyn KeyStore>> {
        self.store.as_ref()
    }
}
