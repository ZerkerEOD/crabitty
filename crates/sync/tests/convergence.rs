//! Sync convergence (spec 23.2): random edit schedules on two devices,
//! each syncing with the conflict rules ([`plan`], [`resolve_fetched`])
//! through the client and the in-process server, end with equal files,
//! and neither device's last version is silently lost: it is the final
//! content, a conflict copy, or was uploaded (and so replaced only by a
//! device that had fetched it).

use std::sync::Arc;

use crabitty_crypto::{Identity, KeySigner, sha256};
use crabitty_grant::{Service, ServiceUrl};
use crabitty_relay_client::{ManualClock, Sequencer};
use crabitty_sync::testing::{Authorizer, FakeSyncServer, Shared};
use crabitty_sync::{
    Plan, Resolution, SyncClient, SyncError, SyncKey, SyncState, blob_id, open_blob, plan,
    resolve_fetched, seal_blob,
};

struct Device {
    client: SyncClient,
    state: SyncState,
    file: Option<Vec<u8>>,
    copies: Vec<Vec<u8>>,
    last_edit: Option<Vec<u8>>,
    /// Contents this device uploaded (another device replaces an uploaded
    /// version only after fetching it: a compare-and-swap needs the
    /// current version).
    uploaded: Vec<Vec<u8>>,
}

fn device(srv: &Arc<FakeSyncServer>, clock: &Arc<ManualClock>, k: &SyncKey) -> Device {
    let key: Arc<dyn KeySigner> = Arc::new(Identity::generate().unwrap());
    Device {
        client: SyncClient::new(
            Arc::new(Shared(srv.clone())),
            ServiceUrl::parse("http://127.0.0.1:9", Service::Sync).unwrap(),
            key,
            None,
            Arc::new(Sequencer::in_memory()),
        )
        .with_clock(clock.clone()),
        state: SyncState::for_key(k),
        file: None,
        copies: Vec::new(),
        last_edit: None,
        uploaded: Vec::new(),
    }
}

/// One sync round of the one blob, as the agent would run it.
fn sync(d: &mut Device, k: &SyncKey) {
    let name = "config";
    let id = blob_id(k, name);
    for _ in 0..8 {
        let remote = d
            .client
            .list(&k.ns)
            .unwrap()
            .into_iter()
            .find(|b| b.id == id)
            .map(|b| b.version);
        let local = d.file.as_deref().map(sha256);
        let rec = d.state.record(name).cloned();
        match plan(rec.as_ref(), local, remote) {
            Plan::InSync => return,
            Plan::Upload { cas } => {
                let p = d.file.clone().unwrap();
                match d
                    .client
                    .put(&k.ns, &id, cas, &seal_blob(k, &id, cas + 1, &p).unwrap())
                {
                    Ok(()) => {
                        let r = d.state.record_mut(k, name).unwrap();
                        r.version = cas + 1;
                        r.applied = Some(sha256(&p));
                        r.uploaded = Some(sha256(&p));
                        d.uploaded.push(p);
                        return;
                    }
                    // Lost the race: the next round fetches.
                    Err(SyncError::Conflict(_)) => continue,
                    Err(e) => panic!("{e}"),
                }
            }
            Plan::Fetch => {
                let (blob, v) = d.client.get(&k.ns, &id).unwrap();
                let p = open_blob(k, &id, v, &blob).unwrap();
                match resolve_fetched(rec.as_ref(), local, sha256(&p)) {
                    Resolution::Equal => {}
                    Resolution::Apply => d.file = Some(p.clone()),
                    Resolution::ApplyKeepingLocalCopy => {
                        d.copies.push(d.file.take().unwrap());
                        d.file = Some(p.clone());
                    }
                }
                d.state.observe(&id, v).unwrap();
                let r = d.state.record_mut(k, name).unwrap();
                r.version = v;
                r.applied = Some(sha256(&p));
            }
            other => panic!("unexpected plan {other:?}"),
        }
    }
    panic!("no convergence within 8 rounds");
}

#[test]
fn random_schedules_converge_without_silent_loss() {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut conflicts = 0;
    for schedule in 0..150 {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let srv = Arc::new(FakeSyncServer::new(clock.clone(), Authorizer::None));
        let k = SyncKey::generate(1).unwrap();
        let mut devs = [device(&srv, &clock, &k), device(&srv, &clock, &k)];
        let mut n = 0u32;
        for _ in 0..(5 + rnd() % 25) {
            let i = (rnd() % 2) as usize;
            if rnd() % 3 == 0 {
                sync(&mut devs[i], &k);
            } else {
                n += 1;
                let v = format!("schedule {schedule} edit {n} on {i}\n").into_bytes();
                devs[i].file = Some(v.clone());
                devs[i].last_edit = Some(v);
            }
        }
        for i in [0, 1, 0] {
            sync(&mut devs[i], &k);
        }
        assert_eq!(devs[0].file, devs[1].file, "schedule {schedule}");
        for d in &devs {
            if let Some(last) = &d.last_edit {
                let kept = devs[0].file.as_ref() == Some(last)
                    || devs.iter().any(|e| e.copies.contains(last))
                    || d.uploaded.contains(last);
                assert!(kept, "schedule {schedule}: a last version was lost");
            }
            conflicts += d.copies.len();
        }
    }
    assert!(conflicts > 0, "the schedules exercise conflicts");
}
