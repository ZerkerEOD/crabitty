//! Invitations (spec 7.1), the pairing URI the daemon builds (7.2), the
//! unpaired path's `PairRequest` in both forms (7.3, 7.6) and the join
//! wraps that travel with an invitation (7.5, 11.3).
//!
//! Invitations live in memory only (a restart burns them), at most
//! [`OPEN_MAX`] at once; each is single use and burned on success, on its
//! [`FAILURES_MAX`]th failed proof or on `InviteCancel`; burned ids go to
//! `devices.json` for a day (4.2). Proofs are compared in constant time
//! by `hermitty_pairing::pair_proof_verify` and
//! `pair_proof_short_verify`; invitation ids with `ct_eq`. Every failure
//! answers the same `Error{Forbidden, "pairing refused"}`, so an attacker
//! learns nothing but "refused".

use hermitty_crypto::context::exporter;
use hermitty_crypto::zeroize::Zeroizing;
use hermitty_crypto::{PublicKey, ct_eq};
use hermitty_pairing::{
    PairUri, Secret, is_short_inv_id, pair_proof_short_verify, pair_proof_verify,
};
use hermitty_session_proto::msg::{
    BrokerRoute, BrokerState, ControlMsg, DeviceRole, ErrorCode, InviteVia,
};
use hermitty_session_proto::text::{HOST_LABEL_MAX, NAME_MAX, sanitize};
use hermitty_session_transport::PeerInfo;

use super::{
    DeviceLogKind, DeviceService, State, device_peer, err, fail, network, notify_name, peer_key_id,
    role_word, who,
};
use crate::msg::{ExporterSource, KeyId};

/// The most open invitations per daemon (7.1).
pub const OPEN_MAX: usize = 4;
/// An invitation burns at this many failed proofs (7.1).
pub const FAILURES_MAX: u8 = 5;
/// `InviteCreate.ttl_s` bounds (6.4).
pub const TTL_MIN_S: u32 = 30;
/// See [`TTL_MIN_S`].
pub const TTL_MAX_S: u32 = 600;
/// The longest pairing URI the daemon builds (7.2 as amended at J1: a
/// device's `&j=` of 46 bytes still fits 1 024).
pub const URI_BUILT_MAX: usize = 978;
/// The longest join wrap kept (6.4).
pub const WRAP_MAX: usize = 256;
/// A join wrap is kept this long (7.5, 11.3).
pub const JOIN_TTL_MS: u64 = 10 * 60 * 1000;
/// The one answer to every failed pairing.
const REFUSED: &str = "pairing refused";

/// An open invitation. No `Debug`: it holds the secret.
pub(super) struct Invite {
    pub id: [u8; 16],
    pub secret: Zeroizing<[u8; 32]>,
    pub role: DeviceRole,
    pub expires_ms: u64,
    pub failures: u8,
    pub join: bool,
    /// Who minted it (`added_by` of the device that pairs with it).
    pub by: String,
}

/// A deposited join wrap (11.3). No `Debug`.
pub(super) struct JoinSlot {
    inv_id: [u8; 16],
    wrap: Zeroizing<Vec<u8>>,
    expires_ms: u64,
    /// The device that paired with the invitation, and its pairing
    /// connection's `join v1` exporter (the fetch must come on that
    /// connection).
    paired: Option<(KeyId, Zeroizing<[u8; 32]>)>,
}

impl JoinSlot {
    pub(super) fn live(&self, now: u64) -> bool {
        self.expires_ms > now
    }

    pub(super) fn paired_by(&self) -> Option<KeyId> {
        self.paired.as_ref().map(|(k, _)| *k)
    }
}

fn refused() -> ControlMsg {
    err(ErrorCode::Forbidden, REFUSED)
}

impl DeviceService {
    /// Burns `ids` (removes them from the open list and their join slots,
    /// and records them in `devices.json`), with the state locked.
    fn burn_locked(&self, st: &mut State, ids: &[[u8; 16]]) {
        if ids.is_empty() {
            return;
        }
        let now = self.now();
        st.invites.retain(|i| !ids.iter().any(|b| ct_eq(b, &i.id)));
        st.joins
            .retain(|j| j.paired.is_some() || !ids.iter().any(|b| ct_eq(b, &j.inv_id)));
        // A failed write keeps the burn in memory (the invitation is gone
        // from the open list either way).
        let _ = self.mutate(st, |r| {
            for id in ids {
                r.burn(*id, now);
            }
            Ok(())
        });
    }

    /// `InviteCreate` (7.1; admin, checked by the caller).
    pub(super) fn invite_create(
        &self,
        peer: &PeerInfo,
        role: DeviceRole,
        ttl_s: u32,
        via: InviteVia,
        join: bool,
    ) -> ControlMsg {
        if !(TTL_MIN_S..=TTL_MAX_S).contains(&ttl_s) {
            return err(ErrorCode::Invalid, "ttl_s must be 30 to 600");
        }
        let o = &self.inner.o;
        let daemon = match o.daemon_keys.current(true) {
            Ok(d) => d,
            Err(e) => return err(ErrorCode::Failed, &format!("daemon identity: {e}")),
        };
        let endpoints: Vec<String> = if via.tls {
            o.listen
                .as_ref()
                .map(|l| {
                    l.endpoints()
                        .into_iter()
                        .take(hermitty_pairing::MAX_ENDPOINTS)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        // A broker route only with a working registration (7.1). The
        // invitation's ticket names no device yet: the all-zero key id
        // (BROKERD issues the single-use 10-minute form for it; 8.4).
        let broker = match (via.broker, self.broker()) {
            (true, Some(b)) => match b.state() {
                BrokerState::Registered { routing_id } => b
                    .ticket(&KeyId([0; 16]))
                    .map(|(t, url)| (url, routing_id, t)),
                _ => None,
            },
            _ => None,
        };
        if endpoints.is_empty() && broker.is_none() {
            return err(
                ErrorCode::Unsupported,
                "this daemon has no endpoint to offer: turn on the TLS listener or the hosted channel",
            );
        }
        let now = self.now();
        let expires_ms = now + u64::from(ttl_s) * 1000;
        let mut st = self.state();
        if st.refused.is_some() {
            return err(
                ErrorCode::Failed,
                "the device registry file was refused at start; see the daemon's log",
            );
        }
        st.invites.retain(|i| i.expires_ms > now);
        if st.invites.len() >= OPEN_MAX {
            return err(ErrorCode::Limit, "at most 4 open invitations");
        }
        // Never an id whose last 12 bytes are zero (it would read as the
        // short form, 7.3), nor one open or burned.
        let mut inv_id = None;
        for _ in 0..16 {
            let Ok(id) = hermitty_crypto::random::<16>() else {
                return err(ErrorCode::Failed, "no random source");
            };
            if is_short_inv_id(&id)
                || st.invites.iter().any(|i| ct_eq(&i.id, &id))
                || st.registry.is_burned(&id)
            {
                continue;
            }
            inv_id = Some(id);
            break;
        }
        let Some(inv_id) = inv_id else {
            return err(ErrorCode::Failed, "no random source");
        };
        let Ok(secret) = hermitty_crypto::random::<32>() else {
            return err(ErrorCode::Failed, "no random source");
        };
        let secret = Zeroizing::new(secret);
        // 7.5, 11.3 (J3): with the sync key on this machine the wrap is
        // made and deposited here and `j` goes into the URI only.
        let join_material = match (join, self.join_source()) {
            (true, Some(src)) => match src.join_material(&inv_id) {
                Ok(m) => Some(m),
                Err(e) => {
                    return err(
                        ErrorCode::Failed,
                        &format!("no sync key to share with the new device: {e}"),
                    );
                }
            },
            _ => None,
        };
        let uri = PairUri {
            daemon_key_id: daemon.key_id(),
            // At most 64 bytes, cut at a character boundary (6.4, J1).
            daemon_name: sanitize(&o.daemon_name, NAME_MAX),
            endpoints: endpoints.clone(),
            broker: broker.as_ref().map(|(url, _, t)| (url.clone(), *t)),
            inv_id,
            secret: Secret::new(&*secret),
            expires_ms,
            role,
            join: join_material
                .as_ref()
                .map(|(j, _)| Secret::new(&j[..])),
        }
        .to_string();
        if uri.len() > URI_BUILT_MAX || PairUri::parse(&uri).is_err() {
            return err(
                ErrorCode::Invalid,
                "the pairing URI would be too long or invalid (endpoints or broker URL)",
            );
        }
        st.invites.push(Invite {
            id: inv_id,
            secret: secret.clone(),
            role,
            expires_ms,
            failures: 0,
            join,
            by: who(peer),
        });
        if let Some((_, wrap)) = join_material {
            st.joins.push(JoinSlot {
                inv_id,
                wrap: Zeroizing::new(wrap),
                expires_ms: now + JOIN_TTL_MS,
                paired: None,
            });
        }
        ControlMsg::Invitation {
            inv_id,
            secret: *secret,
            expires_ms,
            endpoints,
            broker: broker.map(|(url, routing_id, t)| BrokerRoute {
                url,
                routing_id,
                ticket: t.to_bytes().to_vec(),
            }),
            uri,
        }
    }

    /// `InviteCancel` (7.1; admin): burns it.
    pub(super) fn invite_cancel(&self, peer: &PeerInfo, inv_id: [u8; 16]) -> ControlMsg {
        let _ = peer;
        let now = self.now();
        let mut st = self.state();
        st.invites.retain(|i| i.expires_ms > now);
        if !st.invites.iter().any(|i| ct_eq(&i.id, &inv_id)) {
            return err(ErrorCode::NotFound, "no such open invitation");
        }
        self.burn_locked(&mut st, &[inv_id]);
        ControlMsg::Done
    }

    /// `JoinDeposit` (7.5, 11.3; admin): the wrap for an open invitation
    /// minted with `join`, once; kept 10 minutes in memory.
    pub(super) fn join_deposit(&self, inv_id: [u8; 16], wrap: Vec<u8>) -> ControlMsg {
        let wrap = Zeroizing::new(wrap);
        if wrap.is_empty() || wrap.len() > WRAP_MAX {
            return err(ErrorCode::Invalid, "a join wrap is 1 to 256 bytes");
        }
        let now = self.now();
        let mut st = self.state();
        st.joins.retain(|j| j.live(now));
        let open = st
            .invites
            .iter()
            .any(|i| i.join && i.expires_ms > now && ct_eq(&i.id, &inv_id));
        if !open {
            return err(ErrorCode::NotFound, "no open invitation for a join");
        }
        if st.joins.iter().any(|j| ct_eq(&j.inv_id, &inv_id)) {
            return err(ErrorCode::Exists, "a join wrap was already deposited");
        }
        st.joins.push(JoinSlot {
            inv_id,
            wrap,
            expires_ms: now + JOIN_TTL_MS,
            paired: None,
        });
        ControlMsg::Done
    }

    /// `JoinFetch` (11.3): only the device that paired with the invitation,
    /// on its pairing connection (the same `join v1` exporter); answered
    /// once.
    pub(super) fn join_fetch(
        &self,
        peer: &PeerInfo,
        inv_id: [u8; 16],
        tls: Option<&dyn ExporterSource>,
    ) -> ControlMsg {
        let missing = || err(ErrorCode::NotFound, "no join wrap for this connection");
        let Some(dev) = peer_key_id(peer) else {
            return missing();
        };
        let Some(x) = tls.and_then(|t| t.exporter(exporter::JOIN, None)) else {
            return missing();
        };
        let x = Zeroizing::new(x);
        let now = self.now();
        let mut st = self.state();
        st.joins.retain(|j| j.live(now));
        let i = st.joins.iter().position(|j| {
            ct_eq(&j.inv_id, &inv_id)
                && j.paired
                    .as_ref()
                    .is_some_and(|(k, e)| *k == dev && ct_eq(&**e, &*x))
        });
        match i {
            Some(i) => {
                let slot = st.joins.remove(i);
                ControlMsg::JoinWrap {
                    wrap: slot.wrap.to_vec(),
                }
            }
            None => missing(),
        }
    }

    /// The unpaired path (7.3): one `PairRequest` on a TLS or broker
    /// connection whose handshake proved `key` and whose key the registry
    /// does not know. Both forms: a request whose `inv_id` has the short
    /// shape is matched against the open invitations by its first 4 bytes,
    /// each checked under its secret's first 16 bytes; a failure counts
    /// against every invitation it matched (7.3, J1).
    ///
    /// Returns the answer and, on success, the connection's new
    /// `PeerInfo` (the role's ceiling; the connection continues as an
    /// ordinary attach connection). Any failure is the same
    /// `Error{Forbidden, "pairing refused"}`; the connection then closes
    /// (the caller's part).
    pub fn pair(
        &self,
        key: &PublicKey,
        peer: &PeerInfo,
        c: ControlMsg,
        tls: &dyn ExporterSource,
    ) -> (ControlMsg, Option<PeerInfo>) {
        let ControlMsg::PairRequest {
            inv_id,
            name,
            platform,
            install_id,
            proof,
        } = c
        else {
            return (refused(), None);
        };
        if !network(peer) {
            return (refused(), None);
        }
        let Some(px) = tls.exporter(exporter::PAIR, None) else {
            return (refused(), None);
        };
        let px = Zeroizing::new(px);
        let id = key.key_id();
        let now = self.now();
        let claimed = {
            let mut st = self.state();
            if st.refused.is_some() {
                return (refused(), None);
            }
            st.invites.retain(|i| i.expires_ms > now);
            // A registered, unexpired key is not unpaired.
            if st
                .registry
                .lookup(&id)
                .is_some_and(|e| e.expires_ms.is_none_or(|x| x > now))
            {
                return (refused(), None);
            }
            let short = is_short_inv_id(&inv_id);
            let mut matched = Vec::new();
            let mut ok = None;
            for (i, inv) in st.invites.iter().enumerate() {
                let (m, good) = if short {
                    let m = ct_eq(&inv.id[..4], &inv_id[..4]);
                    (
                        m,
                        m && pair_proof_short_verify(
                            &inv.id,
                            &inv.secret,
                            &inv_id,
                            key,
                            &px,
                            &proof,
                        ),
                    )
                } else {
                    let m = ct_eq(&inv.id, &inv_id);
                    (
                        m,
                        m && pair_proof_verify(&*inv.secret, &inv.id, key, &px, &proof),
                    )
                };
                if m {
                    matched.push(inv.id);
                }
                if good && ok.is_none() {
                    ok = Some(i);
                }
            }
            if ok.is_none() && matched.is_empty() {
                // The same work as a real check, so an unknown id is not
                // told apart by its timing.
                let _ = pair_proof_verify(&[0u8; 32], &inv_id, key, &px, &proof);
            }
            match ok {
                Some(i) => st.invites.remove(i),
                None => {
                    st.pair_failures += 1;
                    st.pair_failures_total += 1;
                    let mut burn = Vec::new();
                    for inv in &mut st.invites {
                        if matched.iter().any(|m| ct_eq(m, &inv.id)) {
                            inv.failures = inv.failures.saturating_add(1);
                            if inv.failures >= FAILURES_MAX {
                                burn.push(inv.id);
                            }
                        }
                    }
                    self.burn_locked(&mut st, &burn);
                    return (refused(), None);
                }
            }
        };
        // `K_notify` epoch 1 from this connection (10.2). The key store
        // may block (a locked keyring), so the state lock is not held.
        let notify = tls.exporter(exporter::NOTIFY, Some(&1u32.to_be_bytes()));
        let stored = match (&self.inner.o.key_store, notify) {
            (Some(store), Some(k)) => {
                let k = Zeroizing::new(k);
                store
                    .put(
                        &crate::relay::watch_key_service(),
                        &notify_name(&id, 1),
                        &*k,
                    )
                    .map_err(|e| format!("{e}"))
            }
            (Some(_), None) => Err("no notify exporter".to_owned()),
            (None, _) => Ok(()),
        };
        let mut st = self.state();
        if let Err(e) = stored {
            eprintln!(
                "{}: devices: K_notify not stored, pairing refused: {e}",
                hermitty_brand::SESSION_BINARY_NAME
            );
            self.burn_locked(&mut st, &[claimed.id]);
            return (err(ErrorCode::Failed, "the key store failed"), None);
        }
        let entry = hermitty_pairing::DeviceEntry {
            key: key.clone(),
            name: sanitize(&name, NAME_MAX),
            platform,
            role: claimed.role,
            added_by: claimed.by.clone(),
            added_ms: now,
            expires_ms: None,
            last_seen_ms: Some(now),
            install_id,
            notify_epoch: 1,
            epoch_started_ms: now,
            push: None,
            next_key: None,
        };
        let added = self.mutate(&mut st, |r| {
            // An expired entry of this key gives way (it was "revoked").
            r.remove(&id);
            r.burn(claimed.id, now);
            r.add(entry.clone())
                .map_err(|_| fail(ErrorCode::Limit, "the registry is full (64 devices)"))
        });
        if let Err(e) = added {
            self.burn_locked(&mut st, &[claimed.id]);
            drop(st);
            if let Some(store) = &self.inner.o.key_store {
                let _ = store.delete(&crate::relay::watch_key_service(), &notify_name(&id, 1));
            }
            return (*e, None);
        }
        if claimed.join
            && let Some(x) = tls.exporter(exporter::JOIN, None)
            && let Some(slot) = st
                .joins
                .iter_mut()
                .find(|j| j.paired.is_none() && ct_eq(&j.inv_id, &claimed.id))
        {
            slot.paired = Some((id, Zeroizing::new(x)));
        }
        st.joins
            .retain(|j| j.paired.is_some() || !ct_eq(&j.inv_id, &claimed.id));
        drop(st);
        let ticket = self.ticket_for(&id);
        let new_peer = device_peer(peer.kind, peer.bridge_addr.clone(), &entry);
        self.log(
            DeviceLogKind::Pair,
            Some(&new_peer),
            format!(
                "{} {} by {} (invitation)",
                id.hex(),
                role_word(claimed.role),
                claimed.by
            ),
        );
        self.fire_paired(&entry);
        (
            ControlMsg::Paired {
                role: claimed.role,
                daemon_name: sanitize(&self.inner.o.daemon_name, HOST_LABEL_MAX),
                notify_epoch: 1,
                ticket,
            },
            Some(new_peer),
        )
    }
}
