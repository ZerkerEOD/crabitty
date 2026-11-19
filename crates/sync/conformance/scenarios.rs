//! Client-level scenarios: this crate's `SyncClient`, sealing and the
//! pairing crate's join wrap, against any server reachable through an
//! `Exchange`. Random keys and namespaces, so they run against a shared
//! server too.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeySigner};
use crabitty_grant::testing::TestGrantKey;
use crabitty_grant::{Grant, Service, ServiceUrl};
use crabitty_relay_client::{Clock, Exchange, ManualClock, Sequencer};
use crabitty_sync::{ServerCode, SyncClient, SyncError, SyncKey, blob_id, open_blob, seal_blob};

use crate::vectors::mint_grant;

/// A server under test.
pub struct Server {
    pub exchange: Arc<dyn Exchange>,
    /// `http://127.0.0.1:port`.
    pub url: String,
    pub clock: Arc<dyn Clock>,
    /// Some: the server checks grants signed by this key (`static`).
    pub grant_key: Option<TestGrantKey>,
}

pub struct Device {
    pub client: SyncClient,
    pub key: Arc<Identity>,
}

pub const ACCT_1: [u8; 16] = [0x11; 16];
pub const ACCT_2: [u8; 16] = [0x22; 16];

impl Server {
    pub fn grants(&self) -> bool {
        self.grant_key.is_some()
    }

    pub fn grant(&self, key: &Identity, acct: [u8; 16]) -> Grant {
        Grant::parse(&mint_grant(
            self.grant_key.as_ref(),
            key.key_id(),
            acct,
            self.clock.wall_ms(),
        ))
        .unwrap()
    }

    /// A device with a fresh key; a grant under `acct` when the server
    /// checks them.
    pub fn device(&self, acct: Option<[u8; 16]>) -> Device {
        self.device_on(acct, self.clock.clone())
    }

    pub fn device_on(&self, acct: Option<[u8; 16]>, clock: Arc<dyn Clock>) -> Device {
        let key = Arc::new(Identity::generate().unwrap());
        let grant = acct.filter(|_| self.grants()).map(|a| self.grant(&key, a));
        let url = ServiceUrl::parse(&self.url, Service::Sync).unwrap();
        let signer: Arc<dyn KeySigner> = key.clone();
        let client = SyncClient::new(
            self.exchange.clone(),
            url,
            signer,
            grant,
            Arc::new(Sequencer::in_memory()),
        )
        .with_clock(clock);
        Device { client, key }
    }
}

fn code(e: &SyncError) -> Option<ServerCode> {
    e.code()
}

/// Create, read, replace, lose a race, delete, re-create over the
/// tombstone, and the rollback a namespace deletion looks like to another
/// device.
pub fn round_trip(s: &Server) {
    let k = SyncKey::generate(1).unwrap();
    let ns = k.ns;
    let a = s.device(Some(ACCT_1));
    let b = s.device(Some(ACCT_1));
    let id = blob_id(&k, "config");
    let p1 = b"font.size = 13\n".to_vec();
    a.client
        .put(&ns, &id, 0, &seal_blob(&k, &id, 1, &p1).unwrap())
        .unwrap();
    let l = b.client.list(&ns).unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].id, l[0].version), (id, 1));
    let (blob, v) = b.client.get(&ns, &id).unwrap();
    assert_eq!(v, 1);
    assert_eq!(l[0].size, blob.len() as u64);
    assert_eq!(l[0].sha256, crabitty_crypto::sha256(&blob));
    assert_eq!(open_blob(&k, &id, v, &blob).unwrap(), p1);

    // b replaces it; a's stale compare-and-swap loses with the version.
    let p2 = b"font.size = 14\n".to_vec();
    b.client
        .put(&ns, &id, 1, &seal_blob(&k, &id, 2, &p2).unwrap())
        .unwrap();
    let e = a
        .client
        .put(&ns, &id, 1, &seal_blob(&k, &id, 2, b"x").unwrap())
        .unwrap_err();
    assert!(matches!(e, SyncError::Conflict(2)), "{e:?}");
    let (blob, v) = a.client.get(&ns, &id).unwrap();
    assert_eq!(open_blob(&k, &id, v, &blob).unwrap(), p2);

    // Delete: a tombstone at 3; re-creating needs If-Version 3.
    a.client.delete(&ns, &id, 2).unwrap();
    assert_eq!(a.client.seen(&ns, &id), 3);
    assert!(b.client.get(&ns, &id).unwrap_err().is_not_found());
    assert!(b.client.list(&ns).unwrap().is_empty());
    assert!(a.client.delete(&ns, &id, 3).unwrap_err().is_not_found());
    let e = b
        .client
        .put(&ns, &id, 0, &seal_blob(&k, &id, 1, b"y").unwrap())
        .unwrap_err();
    assert!(matches!(e, SyncError::Conflict(3)), "{e:?}");
    let p4 = b"font.size = 15\n".to_vec();
    b.client
        .put(&ns, &id, 3, &seal_blob(&k, &id, 4, &p4).unwrap())
        .unwrap();
    let (blob, v) = a.client.get(&ns, &id).unwrap();
    assert_eq!((open_blob(&k, &id, v, &blob).unwrap(), v), (p4, 4));
    assert!(matches!(
        a.client.delete(&ns, &id, 1).unwrap_err(),
        SyncError::Conflict(4)
    ));

    // Absent things are typed, not errors of the exchange.
    let other = blob_id(&k, "theme:none.toml");
    assert!(a.client.get(&ns, &other).unwrap_err().is_not_found());

    // Deleting the namespace restarts versions at 1: the deleting device
    // forgets what it saw; another device sees a rollback and refuses it.
    a.client.delete_namespace(&ns).unwrap();
    assert!(a.client.list(&ns).unwrap().is_empty());
    a.client
        .put(&ns, &id, 0, &seal_blob(&k, &id, 1, &p1).unwrap())
        .unwrap();
    assert!(matches!(
        b.client.get(&ns, &id).unwrap_err(),
        SyncError::Rollback {
            seen: 4,
            offered: 1
        }
    ));
    assert!(matches!(
        b.client.list(&ns).unwrap_err(),
        SyncError::Rollback { .. }
    ));
    a.client.delete_namespace(&ns).unwrap();
}

/// Joining through the mailbox (11.3): the wrap of the pairing crate, put
/// by a device with `K_sync`, taken once by a device with no grant, which
/// then reads the blobs with the unwrapped key.
pub fn mailbox_join(s: &Server) {
    let k = SyncKey::generate(3).unwrap();
    let ns = k.ns;
    let a = s.device(Some(ACCT_1));
    let id = blob_id(&k, "theme:dark.toml");
    let theme = b"[colors]\nbackground = \"#000000\"\n".to_vec();
    a.client
        .put(&ns, &id, 0, &seal_blob(&k, &id, 1, &theme).unwrap())
        .unwrap();

    let j: [u8; 32] = crabitty_crypto::random().unwrap();
    let mid: [u8; 16] = crabitty_crypto::random().unwrap();
    let wrap = crabitty_pairing::join_wrap(&j, &mid, &k.ns, k.epoch, k.key());
    assert_eq!(wrap.len(), crabitty_pairing::JOIN_WRAP_LEN);
    a.client.mailbox_put(&mid, &wrap).unwrap();
    assert_eq!(
        code(&a.client.mailbox_put(&mid, &wrap).unwrap_err()),
        Some(ServerCode::Conflict)
    );

    // The joining device has no grant yet.
    let joiner = s.device(None);
    let got = joiner.client.mailbox_take(&mid).unwrap().expect("the wrap");
    assert_eq!(got, wrap);
    assert_eq!(joiner.client.mailbox_take(&mid).unwrap(), None);
    let (ns2, epoch, kk) = crabitty_pairing::join_unwrap(&j, &mid, &got).unwrap();
    let joined = SyncKey::new(*kk, epoch, ns2);
    assert_eq!(
        (joined.ns, joined.epoch, joined.key()),
        (k.ns, k.epoch, k.key())
    );
    // A wrong `j` or mailbox id opens nothing.
    assert!(crabitty_pairing::join_unwrap(&[0; 32], &mid, &got).is_none());
    assert!(crabitty_pairing::join_unwrap(&j, &[0; 16], &got).is_none());

    // Reading blobs needs a grant where the server checks them.
    if s.grants() {
        assert_eq!(
            code(&joiner.client.get(&ns, &id).unwrap_err()),
            Some(ServerCode::Unauthorized)
        );
        joiner.client.set_grant(Some(s.grant(&joiner.key, ACCT_1)));
    }
    let (blob, v) = joiner.client.get(&ns, &id).unwrap();
    assert_eq!(open_blob(&joined, &id, v, &blob).unwrap(), theme);

    // The namespace form of the put, and a delete by the joiner.
    let mid2: [u8; 16] = crabitty_crypto::random().unwrap();
    a.client.mailbox_put_in(&ns, &mid2, &wrap).unwrap();
    let late = s.device(None);
    late.client.mailbox_delete(&mid2).unwrap();
    assert!(
        late.client
            .mailbox_delete(&mid2)
            .unwrap_err()
            .is_not_found()
    );
    assert_eq!(late.client.mailbox_take(&mid2).unwrap(), None);

    // The recovery code carries the same three parts (11.3).
    let code = crabitty_pairing::recovery_code_encode(&k.ns, k.epoch, k.key());
    let (rns, repoch, rk) = crabitty_pairing::recovery_code_decode(&code).unwrap();
    let rec = SyncKey::new(*rk, repoch, rns);
    assert_eq!(open_blob(&rec, &id, v, &blob).unwrap(), theme);
    a.client.delete_namespace(&ns).unwrap();
}

/// Namespaces bind to the first writer's account (`static`/`remote`).
pub fn binding(s: &Server) {
    assert!(s.grants());
    let k = SyncKey::generate(1).unwrap();
    let ns = k.ns;
    let a = s.device(Some(ACCT_1));
    let id = blob_id(&k, "config");
    a.client
        .put(&ns, &id, 0, &seal_blob(&k, &id, 1, b"a").unwrap())
        .unwrap();
    let c = s.device(Some(ACCT_2));
    for e in [
        c.client.list(&ns).unwrap_err(),
        c.client.get(&ns, &id).unwrap_err(),
        c.client
            .put(&ns, &id, 1, &seal_blob(&k, &id, 2, b"c").unwrap())
            .unwrap_err(),
        c.client.delete(&ns, &id, 1).unwrap_err(),
        c.client.delete_namespace(&ns).unwrap_err(),
    ] {
        assert_eq!(code(&e), Some(ServerCode::Forbidden), "{e:?}");
    }
    let none = s.device(None);
    assert_eq!(
        code(&none.client.list(&ns).unwrap_err()),
        Some(ServerCode::Unauthorized)
    );
    // A grant for another key is refused by the client before sending.
    none.client.set_grant(Some(s.grant(&a.key, ACCT_1)));
    assert!(matches!(
        none.client.list(&ns).unwrap_err(),
        SyncError::Invalid(_)
    ));
    a.client.delete_namespace(&ns).unwrap();
}

/// Refused requests consume their seq (the next one is never a replay);
/// a clock off by more than 300 s is `stale`.
pub fn seq_and_window(s: &Server) {
    let k = SyncKey::generate(1).unwrap();
    let ns = k.ns;
    let a = s.device(Some(ACCT_1));
    let id = blob_id(&k, "config");
    for _ in 0..3 {
        assert!(a.client.get(&ns, &id).unwrap_err().is_not_found());
        assert!(a.client.mailbox_take(&id).unwrap().is_none());
    }
    a.client
        .put(&ns, &id, 0, &seal_blob(&k, &id, 1, b"x").unwrap())
        .unwrap();
    assert!(a.client.list(&ns).is_ok());
    let skewed = Arc::new(ManualClock::new(s.clock.wall_ms() + 301_000));
    let late = s.device_on(Some(ACCT_1), skewed);
    assert_eq!(
        code(&late.client.list(&ns).unwrap_err()),
        Some(ServerCode::Stale)
    );
    a.client.delete_namespace(&ns).unwrap();
}

/// Every scenario for this server.
pub fn all(s: &Server) {
    round_trip(s);
    mailbox_join(s);
    seq_and_window(s);
    if s.grants() {
        binding(s);
    }
}

/// Spec 22's sync budget: 64 blobs of 16 KiB, a device's first full sync
/// (list, fetch and open everything) after another uploaded them. Returns
/// (upload, first sync).
pub fn budget(s: &Server) -> (Duration, Duration) {
    let k = SyncKey::generate(1).unwrap();
    let ns = k.ns;
    let a = s.device(Some(ACCT_1));
    let mut plain = Vec::new();
    for i in 0..64u32 {
        // Incompressible 16 KiB, so the sealed size is the plaintext's.
        let mut p = vec![0u8; 16 << 10];
        let mut x = i.wrapping_add(1).wrapping_mul(2_654_435_761);
        for byte in &mut p {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *byte = x as u8;
        }
        plain.push(p);
    }
    let t0 = Instant::now();
    for (i, p) in plain.iter().enumerate() {
        let id = blob_id(&k, &format!("theme:t{i}.toml"));
        a.client
            .put(&ns, &id, 0, &seal_blob(&k, &id, 1, p).unwrap())
            .unwrap();
    }
    let up = t0.elapsed();
    let b = s.device(Some(ACCT_1));
    let t1 = Instant::now();
    let list = b.client.list(&ns).unwrap();
    assert_eq!(list.len(), 64);
    let mut n = 0;
    for info in &list {
        let (blob, v) = b.client.get(&ns, &info.id).unwrap();
        let p = open_blob(&k, &info.id, v, &blob).unwrap();
        assert_eq!(p.len(), 16 << 10);
        n += 1;
    }
    let first = t1.elapsed();
    assert_eq!(n, 64);
    a.client.delete_namespace(&ns).unwrap();
    (up, first)
}
