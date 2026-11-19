//! The key-store entries of the device side (mobile spec 6.2; Phase 6
//! spec 4.1, 17): under `<APP_ID>.relay`, `pair-<daemon key id>-<epoch>`
//! (`K_notify`) and `ticket-<daemon key id>` (the broker ticket). The
//! names are the desktop's (`sessiond::dial::{notify_name, ticket_name}`),
//! so a state directory reads the same on both.

use crabitty_broker_client::Ticket;
use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{KeyId, KeyStore};

/// The key-store service of `K_notify` and tickets: `<APP_ID>.relay`.
#[must_use]
pub(crate) fn service() -> String {
    format!("{}.relay", crabitty_brand::APP_ID)
}

/// `pair-<daemon key id>-<epoch>`.
#[must_use]
pub(crate) fn notify_name(daemon: &KeyId, epoch: u32) -> String {
    format!("pair-{}-{epoch}", daemon.hex())
}

/// `ticket-<daemon key id>`.
#[must_use]
pub(crate) fn ticket_name(daemon: &KeyId) -> String {
    format!("ticket-{}", daemon.hex())
}

/// The stored ticket of `daemon`, when one is stored and parses.
pub(crate) fn ticket(keys: &dyn KeyStore, daemon: &KeyId) -> Option<Ticket> {
    let b = keys.get(&service(), &ticket_name(daemon)).ok()??;
    let b = Zeroizing::new(b);
    Ticket::from_bytes(&b).ok()
}

/// Stores `bytes` (a ticket that parsed) as `daemon`'s ticket.
pub(crate) fn put_ticket(keys: &dyn KeyStore, daemon: &KeyId, bytes: &[u8]) -> Result<(), String> {
    keys.put(&service(), &ticket_name(daemon), bytes)
        .map_err(|_| "the key store refused the ticket".to_owned())
}

/// `K_notify` of `daemon` at `epoch` (exactly 32 bytes, else none).
pub(crate) fn k_notify(
    keys: &dyn KeyStore,
    daemon: &KeyId,
    epoch: u32,
) -> Option<Zeroizing<[u8; 32]>> {
    let b = Zeroizing::new(keys.get(&service(), &notify_name(daemon, epoch)).ok()??);
    let a: [u8; 32] = b.as_slice().try_into().ok()?;
    Some(Zeroizing::new(a))
}

/// Stores `K_notify` of `daemon` at `epoch`.
pub(crate) fn put_k_notify(
    keys: &dyn KeyStore,
    daemon: &KeyId,
    epoch: u32,
    k: &[u8; 32],
) -> Result<(), String> {
    keys.put(&service(), &notify_name(daemon, epoch), k)
        .map_err(|_| "the key store refused the notify key".to_owned())
}

/// Keeps `epoch` and the one before it (Phase 6 spec 10.2): deletes the
/// entries from `from` up to `epoch - 2`.
pub(crate) fn prune_k_notify(keys: &dyn KeyStore, daemon: &KeyId, from: u32, epoch: u32) {
    let service = service();
    // At most 64 deletions: epochs advance once per 30 days.
    let low = from.max(epoch.saturating_sub(64)).max(1);
    for old in low..epoch.saturating_sub(1) {
        let _ = keys.delete(&service, &notify_name(daemon, old));
    }
}

/// Deletes every secret of `daemon`: `K_notify` of epochs up to `epoch`
/// (the last 64) and the ticket.
pub(crate) fn forget(keys: &dyn KeyStore, daemon: &KeyId, epoch: u32) {
    let service = service();
    for e in epoch.saturating_sub(64).max(1)..=epoch.max(1) {
        let _ = keys.delete(&service, &notify_name(daemon, e));
    }
    let _ = keys.delete(&service, &ticket_name(daemon));
}

/// The daemon's key changed from `old` to `new` by a verified rotation
/// (7.3): its ticket and the `K_notify` entries of `epoch` and the one
/// before move to the new key id, so the next connection and the push
/// opener find them. Best effort: a refused entry is left where it was.
pub(crate) fn rename(keys: &dyn KeyStore, old: &KeyId, new: &KeyId, epoch: u32) {
    let service = service();
    let mut names = vec![(ticket_name(old), ticket_name(new))];
    for e in [epoch.saturating_sub(1), epoch] {
        if e > 0 {
            names.push((notify_name(old, e), notify_name(new, e)));
        }
    }
    for (from, to) in names {
        if let Ok(Some(v)) = keys.get(&service, &from) {
            let v = Zeroizing::new(v);
            if keys.put(&service, &to, &v).is_ok() {
                let _ = keys.delete(&service, &from);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_crypto::MemoryKeyStore;

    #[test]
    fn names_are_the_desktop_names() {
        let id = KeyId([0xab; 16]);
        assert_eq!(notify_name(&id, 3), format!("pair-{}-3", "ab".repeat(16)));
        assert_eq!(ticket_name(&id), format!("ticket-{}", "ab".repeat(16)));
        assert!(service().ends_with(".relay"));
        assert!(service().starts_with(crabitty_brand::APP_ID));
    }

    #[test]
    fn k_notify_needs_exactly_32_bytes_and_prunes_keep_two() {
        let s = MemoryKeyStore::default();
        let id = KeyId([1; 16]);
        assert!(k_notify(&s, &id, 1).is_none());
        s.put(&service(), &notify_name(&id, 1), &[7; 31]).unwrap();
        assert!(k_notify(&s, &id, 1).is_none());
        for e in 1..=5 {
            put_k_notify(&s, &id, e, &[e as u8; 32]).unwrap();
        }
        prune_k_notify(&s, &id, 1, 5);
        assert!(k_notify(&s, &id, 3).is_none());
        assert_eq!(*k_notify(&s, &id, 4).unwrap(), [4; 32]);
        assert_eq!(*k_notify(&s, &id, 5).unwrap(), [5; 32]);
        forget(&s, &id, 5);
        assert!(k_notify(&s, &id, 5).is_none());
        assert!(k_notify(&s, &id, 4).is_none());
    }

    #[test]
    fn rename_moves_the_ticket_and_the_last_two_epochs() {
        let s = MemoryKeyStore::default();
        let (a, b) = (KeyId([1; 16]), KeyId([2; 16]));
        put_ticket(&s, &a, &[9; 106]).unwrap();
        put_k_notify(&s, &a, 2, &[2; 32]).unwrap();
        put_k_notify(&s, &a, 3, &[3; 32]).unwrap();
        rename(&s, &a, &b, 3);
        assert_eq!(*k_notify(&s, &b, 3).unwrap(), [3; 32]);
        assert_eq!(*k_notify(&s, &b, 2).unwrap(), [2; 32]);
        assert!(k_notify(&s, &a, 3).is_none());
        assert_eq!(
            s.get(&service(), &ticket_name(&b)).unwrap().unwrap(),
            vec![9; 106]
        );
        assert!(s.get(&service(), &ticket_name(&a)).unwrap().is_none());
    }
}
