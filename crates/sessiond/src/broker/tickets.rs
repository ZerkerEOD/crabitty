//! Ticket issuance and the deny bookkeeping of the broker service
//! (supporter-services spec 8.4, 8.5, 4.4; J2).
//!
//! - **Forms.** A device's ticket (`TicketRenew`, `Paired`) lives 24 h and
//!   may be used again; an invitation's (asked for with the all-zero key id
//!   by the registry) lives 10 minutes and is single-use (8.4).
//! - **Tracking.** The registry remembers the tickets it put into
//!   `Paired`; the ones issued for `TicketRenew` are only known here, so
//!   the service records every ticket it signs for a device (at most
//!   [`PER_DEVICE`] each, [`MAX_ISSUED`] in all, dropped at expiry) and
//!   denies them when the device is revoked. These extra denied ids live
//!   in memory only: the registry's file is not this package's (a restart
//!   forgets them; the device's key is refused after the handshake anyway,
//!   8.5).
//! - **Routes.** A ticket names its routing id; after the routing id was
//!   rotated (a `deny_full`), ids of the old route are useless and are not
//!   sent again (they would only fill the new route's list). Ids the
//!   service did not sign itself (the registry's file, from before this
//!   start) are sent until the first rotation of this run.

use hermitty_crypto::KeyId;

/// The longest life of a device's ticket (8.4: at most 24 h).
pub const DEVICE_TICKET_MS: u64 = 24 * 60 * 60 * 1000;
/// The life of an invitation's ticket (8.4: 10 minutes, single-use).
pub const INVITATION_TICKET_MS: u64 = 10 * 60 * 1000;
/// Tickets remembered per device (a device renews when less than 6 h
/// are left, so a handful a day).
pub const PER_DEVICE: usize = 16;
/// Tickets remembered in all.
pub const MAX_ISSUED: usize = 2048;
/// Denied ids kept beside the registry's (the broker holds 1 024 per
/// routing id, 8.5).
pub const MAX_EXTRA_DENIED: usize = 1024;

/// The key id the registry asks invitation tickets for.
pub const INVITATION: KeyId = KeyId([0; 16]);

/// One ticket the service signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Issued {
    /// The device it is for ([`INVITATION`] for an invitation).
    pub device: KeyId,
    /// Its id.
    pub tid: [u8; 16],
    /// Its expiry, Unix ms.
    pub exp_ms: u64,
    /// The routing id it names.
    pub rid: [u8; 16],
}

/// The service's ticket bookkeeping.
#[derive(Debug, Default)]
pub struct Book {
    issued: Vec<Issued>,
    /// Tickets denied by a revocation (the registry may not know them).
    denied: Vec<Issued>,
    /// Whether the routing id was rotated during this run.
    rotated: bool,
}

impl Book {
    /// Records a ticket the service signed.
    pub fn issued(&mut self, i: Issued, now_ms: u64) {
        self.prune(now_ms);
        let mine = self.issued.iter().filter(|x| x.device == i.device).count();
        if mine >= PER_DEVICE
            && let Some(pos) = self.issued.iter().position(|x| x.device == i.device)
        {
            self.issued.remove(pos);
        }
        if self.issued.len() >= MAX_ISSUED {
            self.issued.remove(0);
        }
        self.issued.push(i);
    }

    /// A device was revoked: the ids of its unexpired tickets for route
    /// `rid` (all are recorded as denied; other routes' ids mean nothing
    /// to the broker now).
    pub fn revoke(&mut self, device: &KeyId, rid: &[u8; 16], now_ms: u64) -> Vec<[u8; 16]> {
        self.prune(now_ms);
        if *device == INVITATION {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut gone = Vec::new();
        self.issued.retain(|x| {
            if x.device == *device {
                gone.push(*x);
                false
            } else {
                true
            }
        });
        for x in gone {
            if x.rid == *rid {
                out.push(x.tid);
            }
            if self.denied.iter().any(|d| d.tid == x.tid) {
                continue;
            }
            if self.denied.len() >= MAX_EXTRA_DENIED
                && let Some(pos) = self
                    .denied
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, d)| d.exp_ms)
                    .map(|(i, _)| i)
            {
                // The soonest to expire goes first.
                self.denied.remove(pos);
            }
            self.denied.push(x);
        }
        out
    }

    /// The routing id was rotated: tickets of the old routes mean nothing.
    pub fn rotated(&mut self) {
        self.rotated = true;
    }

    /// What to (re-)send to the broker for route `rid`: the registry's
    /// denied ids and the service's own, unexpired, without the ids of
    /// other routes.
    #[must_use]
    pub fn deny_list(
        &mut self,
        registry: &[([u8; 16], u64)],
        rid: &[u8; 16],
        now_ms: u64,
    ) -> Vec<[u8; 16]> {
        self.prune(now_ms);
        let own = self.denied.iter().map(|d| (d.tid, d.exp_ms));
        let mut out: Vec<[u8; 16]> = Vec::new();
        for (t, e) in registry.iter().copied().chain(own) {
            if e <= now_ms || out.contains(&t) {
                continue;
            }
            let route = self
                .issued
                .iter()
                .chain(self.denied.iter())
                .find(|x| x.tid == t)
                .map(|x| x.rid);
            let send = match route {
                Some(r) => r == *rid,
                None => !self.rotated,
            };
            if send {
                out.push(t);
            }
        }
        out
    }

    /// Tickets remembered now (tests).
    #[must_use]
    pub fn issued_count(&self) -> usize {
        self.issued.len()
    }

    fn prune(&mut self, now_ms: u64) {
        self.issued.retain(|x| x.exp_ms > now_ms);
        self.denied.retain(|x| x.exp_ms > now_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(device: u8, tid: u8, exp_ms: u64, rid: u8) -> Issued {
        Issued {
            device: KeyId([device; 16]),
            tid: [tid; 16],
            exp_ms,
            rid: [rid; 16],
        }
    }

    #[test]
    fn revocation_denies_the_devices_unexpired_tickets_only() {
        let mut b = Book::default();
        b.issued(t(1, 10, 1_000, 7), 0);
        b.issued(t(1, 11, 50, 7), 0);
        b.issued(t(2, 20, 1_000, 7), 0);
        assert_eq!(b.revoke(&KeyId([1; 16]), &[7; 16], 100), vec![[10; 16]]);
        assert!(b.revoke(&KeyId([1; 16]), &[7; 16], 100).is_empty());
        // The invitation's id is never a device.
        b.issued(t(0, 30, 1_000, 7), 100);
        assert!(b.revoke(&INVITATION, &[7; 16], 100).is_empty());
        let list = b.deny_list(&[([40; 16], 900)], &[7; 16], 100);
        assert_eq!(list, vec![[40; 16], [10; 16]]);
        // Expired ids are not sent.
        assert_eq!(
            b.deny_list(&[([40; 16], 900)], &[7; 16], 950),
            vec![[10; 16]]
        );
        assert!(b.deny_list(&[], &[7; 16], 1_000).is_empty());
    }

    #[test]
    fn after_a_rotation_only_the_current_routes_ids_are_sent() {
        let mut b = Book::default();
        b.issued(t(1, 10, 1_000, 7), 0);
        b.issued(t(1, 11, 1_000, 8), 0);
        // Only the current route's id goes out at once; both are recorded.
        assert_eq!(b.revoke(&KeyId([1; 16]), &[8; 16], 0), vec![[11; 16]]);
        let reg = [([10; 16], 1_000), ([99; 16], 1_000)];
        // Unknown ids (from before this run) go while no rotation happened.
        assert_eq!(b.deny_list(&reg, &[8; 16], 0), vec![[99; 16], [11; 16]]);
        b.rotated();
        assert_eq!(b.deny_list(&reg, &[8; 16], 0), vec![[11; 16]]);
        assert!(b.deny_list(&reg, &[9; 16], 0).is_empty());
    }

    #[test]
    fn bounded_per_device_and_in_all() {
        let mut b = Book::default();
        for i in 0..40u8 {
            b.issued(t(1, i, 1_000, 7), 0);
        }
        assert_eq!(b.issued_count(), PER_DEVICE);
        // The newest are kept.
        assert_eq!(
            b.revoke(&KeyId([1; 16]), &[7; 16], 0).first(),
            Some(&[24; 16])
        );
    }
}
