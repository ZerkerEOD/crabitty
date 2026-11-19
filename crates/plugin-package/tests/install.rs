//! The installer end to end on a temporary store (plugins spec 7.3 to
//! 7.6, 14.5): the signature matrix through `stage`/`commit`, trust
//! assignment, key pinning, key rotation, publisher-list rollback and
//! revocation, update and downgrade rules, grants, removal, interrupted
//! operations, the lock file and `sync`, development directories.

mod common;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use common::{TempDir, installer, key, layout, package, signed, tree};
use crabitty_plugin_api::{Capability, PluginId, TrustLevel};
use crabitty_plugin_package::grants::CapabilityLedger;
use crabitty_plugin_package::installer::{AotHook, Failpoint, FsInstaller, SyncAction};
use crabitty_plugin_package::lockfile::Source;
use crabitty_plugin_package::rollback::UpdateCheck;
use crabitty_plugin_package::sign::SecretKey;
use crabitty_plugin_package::signature::{Statement, VerifyError};
use crabitty_plugin_package::store::{InstallError, Installer};

const X: &str = "dev.example.x";

fn id(s: &str) -> PluginId {
    PluginId::parse(s).unwrap()
}

fn cap(s: &str) -> Capability {
    Capability::parse(s).unwrap()
}

fn install(
    i: &mut FsInstaller,
    a: &[u8],
    sig: Option<&str>,
    grants: &[&str],
) -> Result<(), InstallError> {
    let s = i.stage(a, sig)?;
    let g: Vec<Capability> = grants.iter().map(|c| cap(c)).collect();
    i.commit(s, &g)
}

fn version_of(i: &FsInstaller, s: &str) -> Option<String> {
    i.installed()
        .unwrap()
        .get(&id(s))
        .map(|r| r.version.to_string())
}

/// Root key and a publisher list endorsing `keys` for `dev.example.`.
fn publishers(root: &SecretKey, serial: u64, keys: &[(&SecretKey, bool)]) -> (Vec<u8>, String) {
    let mut text = format!("serial = {serial}\n");
    for (k, revoked) in keys {
        text.push_str(&format!(
            "\n[[publisher]]\nname = \"Example\"\nkey = \"{}\"\nids = [\"dev.example.\"]\nrevoked = {revoked}\n",
            k.public_key()
        ));
    }
    let sig = root.sign(text.as_bytes(), "publishers", "u").unwrap();
    (text.into_bytes(), sig)
}

#[test]
fn signature_matrix() {
    let dir = TempDir::new("sigs");
    let mut i = installer(dir.path());
    let a_key = key(1);
    let other = key(2);
    let (a, sig) = signed(X, "1.0.0", &["ui.notify"], &a_key);

    // No key offered: an unknown signer is refused, nothing written.
    let e = i.stage(&a, Some(&sig)).unwrap_err();
    assert!(
        matches!(e, InstallError::Signature(VerifyError::BadSignature)),
        "{e}"
    );
    // Wrong key.
    i.set_extra_keys(vec![other.public_key()]);
    assert!(matches!(
        i.stage(&a, Some(&sig)),
        Err(InstallError::Signature(VerifyError::BadSignature))
    ));
    i.set_extra_keys(vec![a_key.public_key()]);
    // Truncated signature.
    let cut = &sig[..sig.len() / 2];
    assert!(matches!(
        i.stage(&a, Some(cut)),
        Err(InstallError::Signature(_))
    ));
    // Tampered archive.
    let mut t = a.clone();
    let n = t.len();
    t[n / 2] ^= 0x40;
    assert!(matches!(
        i.stage(&t, Some(&sig)),
        Err(InstallError::Signature(VerifyError::BadSignature))
    ));
    // Tampered statement (the trusted comment is covered by the global
    // signature).
    let forged = sig.replace("version=1.0.0", "version=1.0.1");
    assert!(matches!(
        i.stage(&a, Some(&forged)),
        Err(InstallError::Signature(VerifyError::BadSignature))
    ));
    // Validly signed statements for another id or version than the
    // manifest inside.
    for (sid, sver) in [("dev.example.y", "1.0.0"), (X, "2.0.0")] {
        let st = Statement {
            id: id(sid),
            version: sver.parse().unwrap(),
        };
        let s = a_key.sign(&a, &st.to_comment(), "u").unwrap();
        assert!(matches!(
            i.stage(&a, Some(&s)),
            Err(InstallError::Signature(VerifyError::Mismatch))
        ));
    }
    // A signature made for another purpose with the same key.
    let s = a_key.sign(&a, "timestamp:1 file:x", "u").unwrap();
    assert!(matches!(
        i.stage(&a, Some(&s)),
        Err(InstallError::Signature(VerifyError::NoStatement))
    ));
    assert!(
        tree(dir.path())
            .iter()
            .all(|p| !p.starts_with("data/plugins/dev"))
    );

    // Valid: Signed (key not endorsed), key pinned.
    let s = i.stage(&a, Some(&sig)).unwrap();
    assert_eq!(s.trust, TrustLevel::Signed);
    i.commit(s, &[cap("ui.notify")]).unwrap();
    let rec = i.installed().unwrap().get(&id(X)).cloned().unwrap();
    assert_eq!(rec.trust, TrustLevel::Signed);
    assert_eq!(rec.key.as_deref(), Some(a_key.public_key().as_str()));

    // The pinned key verifies updates without `--key`.
    i.set_extra_keys(vec![]);
    let (a2, sig2) = signed(X, "1.1.0", &["ui.notify"], &a_key);
    let s = i.stage(&a2, Some(&sig2)).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::Allowed));
    i.commit(s, &[]).unwrap();

    // Pinned-key change: needs explicit confirmation.
    i.set_extra_keys(vec![other.public_key()]);
    let (a3, sig3) = signed(X, "1.2.0", &["ui.notify"], &other);
    let s = i.stage(&a3, Some(&sig3)).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::KeyChanged));
    let e = i.commit(s.clone(), &[]).unwrap_err();
    assert!(matches!(
        e,
        InstallError::NeedsConfirmation(UpdateCheck::KeyChanged)
    ));
    assert_eq!(version_of(&i, X).as_deref(), Some("1.1.0"));
    let mut s = s;
    s.confirmed.key_change = true;
    i.commit(s, &[]).unwrap();
    let rec = i.installed().unwrap().get(&id(X)).cloned().unwrap();
    assert_eq!(rec.key.as_deref(), Some(other.public_key().as_str()));

    // Trust drop: an unsigned update of a signed plugin.
    let u = package(X, "1.3.0", &["ui.notify"]);
    let s = i.stage(&u, None).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::TrustDropped));
    assert!(matches!(
        i.commit(s, &[]),
        Err(InstallError::NeedsConfirmation(UpdateCheck::TrustDropped))
    ));

    // Untrusted blocked by configuration.
    i.set_allow_untrusted(false);
    let e = i
        .stage(&package("dev.example.z", "1.0.0", &[]), None)
        .unwrap_err();
    assert!(matches!(e, InstallError::UntrustedBlocked));
}

#[test]
fn endorsement_rotation_rollback_and_revocation() {
    let dir = TempDir::new("trust");
    let mut i = installer(dir.path());
    let root = key(9);
    let pub_a = key(1);
    let pub_b = key(3);
    i.set_root_keys(vec![root.public_key()]);

    // A list signed by something else is refused.
    let (text, _) = publishers(&root, 1, &[(&pub_a, false)]);
    let bad = pub_a.sign(&text, "publishers", "u").unwrap();
    assert!(i.update_publishers(&text, &bad).is_err());

    let (text, sig) = publishers(&root, 1, &[(&pub_a, false)]);
    i.update_publishers(&text, &sig).unwrap();
    let (a, s) = signed(
        X,
        "1.0.0",
        &["ui.notify", "pty.write:any", "secrets"],
        &pub_a,
    );
    let st = i.stage(&a, Some(&s)).unwrap();
    assert_eq!(st.trust, TrustLevel::Trusted);
    i.commit(
        st,
        &[cap("ui.notify"), cap("pty.write:any"), cap("secrets")],
    )
    .unwrap();
    assert_eq!(i.load_grants().unwrap().of(&id(X)).len(), 3);

    // Rollback of the publisher list.
    let (t2, s2) = publishers(&root, 2, &[(&pub_a, false), (&pub_b, false)]);
    i.update_publishers(&t2, &s2).unwrap();
    let e = i.update_publishers(&text, &sig).unwrap_err();
    assert!(
        matches!(
            e,
            InstallError::Signature(VerifyError::StaleList {
                seen: 2,
                offered: 1
            })
        ),
        "{e}"
    );
    // The same serial with other contents.
    let (t2b, s2b) = publishers(&root, 2, &[(&pub_b, false)]);
    assert!(i.update_publishers(&t2b, &s2b).is_err());

    // Key rotation: the publisher moves to key B (list 3 drops A); an
    // update signed with B is Trusted and allowed without confirmation.
    let (t3, s3) = publishers(&root, 3, &[(&pub_b, false)]);
    i.update_publishers(&t3, &s3).unwrap();
    // The installed plugin (signed by A) is no longer endorsed: flagged,
    // dropped to Signed, and its "never for untrusted" grant is gone.
    let rec = i.installed().unwrap().get(&id(X)).cloned().unwrap();
    assert_eq!((rec.trust, rec.revoked), (TrustLevel::Signed, true));
    let g = i.load_grants().unwrap().of(&id(X));
    assert!(!g.contains(&cap("pty.write:any")) && g.contains(&cap("secrets")));
    let (a2, s2) = signed(
        X,
        "1.1.0",
        &["ui.notify", "pty.write:any", "secrets"],
        &pub_b,
    );
    let st = i.stage(&a2, Some(&s2)).unwrap();
    assert_eq!(
        (st.trust, st.update.clone()),
        (TrustLevel::Trusted, Some(UpdateCheck::Allowed))
    );
    i.commit(st, &[cap("pty.write:any")]).unwrap();
    let rec = i.installed().unwrap().get(&id(X)).cloned().unwrap();
    assert_eq!((rec.trust, rec.revoked), (TrustLevel::Trusted, false));

    // Revocation of B.
    let (t4, s4) = publishers(&root, 4, &[(&pub_b, true)]);
    i.update_publishers(&t4, &s4).unwrap();
    let rec = i.installed().unwrap().get(&id(X)).cloned().unwrap();
    assert_eq!((rec.trust, rec.revoked), (TrustLevel::Signed, true));
    assert!(
        !i.load_grants()
            .unwrap()
            .of(&id(X))
            .contains(&cap("pty.write:any"))
    );
    // The stored list survives reopening with the same serial.
    let i2 = {
        let mut i2 = installer(dir.path());
        i2.set_root_keys(vec![root.public_key()]);
        i2
    };
    assert_eq!(i2.publishers().serial, 4);
}

#[test]
fn updates_downgrades_and_new_capabilities() {
    let dir = TempDir::new("updates");
    let mut i = installer(dir.path());
    install(
        &mut i,
        &package(X, "1.0.0", &["ui.notify"]),
        None,
        &["ui.notify"],
    )
    .unwrap();
    let v1 = layout(dir.path()).version_dir(&id(X), &"1.0.0".parse().unwrap());
    assert!(v1.join("plugin.toml").is_file());

    // Update with a new capability: only that one is asked for; the old
    // grant stays.
    let a2 = package(X, "1.1.0", &["ui.notify", "scrollback.read"]);
    let s = i.stage(&a2, None).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::Allowed));
    assert_eq!(s.new_capabilities, vec![cap("scrollback.read")]);
    i.commit(s, &[]).unwrap();
    assert!(!v1.exists(), "the old version's directory is removed");
    assert_eq!(i.load_grants().unwrap().of(&id(X)), vec![cap("ui.notify")]);

    // Same version: nothing; same version from other bytes: refused.
    let s = i.stage(&a2, None).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::Current));
    i.commit(s, &[]).unwrap();
    let other = common::package(X, "1.1.0", &["ui.notify"]);
    assert!(matches!(
        i.stage(&other, None),
        Err(InstallError::Refused(_))
    ));

    // Downgrade: explicit only; `highest` remembers 1.1.0.
    let s = i.stage(&package(X, "1.0.0", &["ui.notify"]), None).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::Downgrade));
    assert!(matches!(
        i.commit(s.clone(), &[]),
        Err(InstallError::NeedsConfirmation(UpdateCheck::Downgrade))
    ));
    let mut s = s;
    s.confirmed.downgrade = true;
    i.commit(s, &[]).unwrap();
    let rec = i.installed().unwrap().get(&id(X)).cloned().unwrap();
    assert_eq!(
        (rec.version.to_string(), rec.highest.to_string()),
        ("1.0.0".into(), "1.1.0".into())
    );
    // A later "update" still below the highest is a downgrade.
    let s = i.stage(&package(X, "1.0.5", &[]), None).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::Downgrade));
    // Above it is an update.
    let s = i.stage(&package(X, "1.2.0", &[]), None).unwrap();
    assert_eq!(s.update, Some(UpdateCheck::Allowed));
    // The lock file follows the installed version.
    let lock = i.read_lock().unwrap();
    assert_eq!(lock.plugins[0].version, "1.0.0");
}

#[test]
fn grants_round_trip_revocation_and_never_cells() {
    let dir = TempDir::new("grants");
    let mut i = installer(dir.path());
    let a = package(
        X,
        "1.0.0",
        &[
            "ui.notify",
            "scrollback.read",
            "pty.write:any",
            "clipboard.read",
        ],
    );
    // A never cell is refused at grant time, and nothing is installed.
    let e = install(&mut i, &a, None, &["pty.write:any"]).unwrap_err();
    assert!(matches!(e, InstallError::Grant(_)), "{e}");
    assert!(i.installed().unwrap().plugin.is_empty());
    // Undeclared.
    assert!(matches!(
        install(&mut i, &a, None, &["secrets"]),
        Err(InstallError::Grant(_))
    ));
    // First-use capabilities are accepted but never stored.
    install(
        &mut i,
        &a,
        None,
        &["ui.notify", "scrollback.read", "clipboard.read"],
    )
    .unwrap();
    let g = i.load_grants().unwrap();
    assert_eq!(g.of(&id(X)), vec![cap("ui.notify"), cap("scrollback.read")]);
    // Round trip through the file.
    let text = std::fs::read_to_string(layout(dir.path()).grants_file()).unwrap();
    assert_eq!(
        crabitty_plugin_package::grants::Grants::parse(&text).unwrap(),
        g
    );

    // Revoke one; granting a never cell later is refused too.
    assert!(i.revoke(&id(X), &cap("scrollback.read")).unwrap());
    assert!(!i.revoke(&id(X), &cap("scrollback.read")).unwrap());
    assert_eq!(i.load_grants().unwrap().of(&id(X)), vec![cap("ui.notify")]);
    assert!(i.grant(&id(X), cap("pty.write:any")).is_err());
    i.grant(&id(X), cap("scrollback.read")).unwrap();

    // A hand-edited file cannot grant a never cell: dropped at load.
    let mut text = std::fs::read_to_string(layout(dir.path()).grants_file()).unwrap();
    text.push_str(&format!(
        "\n[[plugin.\"{X}\"]]\ncapability = \"pty.write:any\"\nhow = \"declared\"\nat = 0\n"
    ));
    std::fs::write(layout(dir.path()).grants_file(), text).unwrap();
    let g = i.load_grants().unwrap().of(&id(X));
    assert!(!g.contains(&cap("pty.write:any")));
    // Recovery at open rewrites the file without it.
    drop(i);
    let i = installer(dir.path());
    let text = std::fs::read_to_string(layout(dir.path()).grants_file()).unwrap();
    assert!(!text.contains("pty.write:any"));

    // The ledger the host uses: granted set, log lines, first use.
    let ledger = i.ledger().unwrap();
    assert_eq!(
        ledger.granted(&id(X)),
        vec![cap("ui.notify"), cap("scrollback.read")]
    );
    ledger.record_use(&id(X), &cap("scrollback.read"), "pane 3");
    ledger.record_use(&id(X), &cap("scrollback.read"), "pane 4");
    let lines = ledger.log().read_all();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        (lines[1].cap.as_str(), lines[1].target.as_str()),
        ("scrollback.read", "pane 4")
    );
    let g = i.load_grants().unwrap();
    assert!(g.used[&id(X)].contains_key("scrollback.read"));
    // A revoke by the tool while the host's ledger is open is not undone
    // when the ledger records a first use.
    let mut tool = installer(dir.path());
    assert!(tool.revoke(&id(X), &cap("scrollback.read")).unwrap());
    ledger.record_use(&id(X), &cap("ui.notify"), "");
    let g = i.load_grants().unwrap();
    assert_eq!(g.of(&id(X)), vec![cap("ui.notify")]);
    assert!(g.used[&id(X)].contains_key("ui.notify"));
}

#[derive(Clone, Default)]
struct Calls(Rc<RefCell<Vec<(PathBuf, String)>>>);

impl AotHook for Calls {
    fn compile(&self, component: &Path, sha: &str) -> Result<(), String> {
        self.0
            .borrow_mut()
            .push((component.to_path_buf(), sha.to_owned()));
        Ok(())
    }
}

#[test]
fn removal_cleans_grants_storage_aot_and_lock() {
    let dir = TempDir::new("remove");
    let l = layout(dir.path());
    let mut i = installer(dir.path());
    let calls = Calls::default();
    i.set_aot_hook(Box::new(calls.clone()));
    install(
        &mut i,
        &package(X, "1.0.0", &["ui.notify"]),
        None,
        &["ui.notify"],
    )
    .unwrap();
    let rec = i.installed().unwrap().get(&id(X)).cloned().unwrap();
    let sha = rec.entry_sha256.clone().unwrap();
    // The AOT hook was called with the installed component.
    assert_eq!(calls.0.borrow().len(), 1);
    assert_eq!(calls.0.borrow()[0].1, sha);
    assert!(calls.0.borrow()[0].0.ends_with("1.0.0/plugin.wasm"));
    // Fake AOT artefacts (the host writes these) and plugin storage.
    std::fs::create_dir_all(l.aot_dir()).unwrap();
    std::fs::write(
        l.aot_dir().join(format!("{sha}-00000000000000aa.cwasm")),
        b"x",
    )
    .unwrap();
    std::fs::write(
        l.aot_dir()
            .join(format!("{sha}-00000000000000aa.cwasm.sha256")),
        b"x",
    )
    .unwrap();
    std::fs::write(l.aot_dir().join("ffff-00.cwasm"), b"other").unwrap();
    std::fs::create_dir_all(l.data_dir(&id(X))).unwrap();
    std::fs::write(l.data_dir(&id(X)).join("kv"), b"state").unwrap();
    assert!(l.cached_archive(&rec.archive_sha256).is_file());

    i.remove(&id(X), false).unwrap();
    assert!(i.installed().unwrap().get(&id(X)).is_none());
    assert!(i.load_grants().unwrap().of(&id(X)).is_empty());
    assert!(i.read_lock().unwrap().plugins.is_empty());
    assert!(l.aot_entries(&sha).is_empty());
    assert!(l.aot_dir().join("ffff-00.cwasm").exists());
    assert!(!l.cached_archive(&rec.archive_sha256).exists());
    assert!(!l.version_dir(&id(X), &rec.version).exists());
    // Without --purge the storage stays; with it, it goes.
    assert!(l.data_dir(&id(X)).join("kv").is_file());
    install(&mut i, &package(X, "1.0.0", &[]), None, &[]).unwrap();
    i.remove(&id(X), true).unwrap();
    assert!(!l.plugin_dir(&id(X)).exists());
    assert!(matches!(
        i.remove(&id(X), false),
        Err(InstallError::NotInstalled(_))
    ));

    // Bundled plugins cannot be removed or replaced.
    let b = dir.path().join("bundled").join("dev.example.bundled");
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(
        b.join("plugin.toml"),
        common::manifest("dev.example.bundled", "1.0.0", &[]),
    )
    .unwrap();
    assert!(matches!(
        i.remove(&id("dev.example.bundled"), false),
        Err(InstallError::Refused(_))
    ));
    assert!(matches!(
        i.stage(&package("dev.example.bundled", "2.0.0", &[]), None),
        Err(InstallError::Refused(_))
    ));
}

/// The state that must look exactly as before an interrupted install.
fn snapshot(root: &Path) -> Vec<String> {
    let mut t = tree(root);
    // The lock and generation files are allowed to be touched only by a
    // completed operation; the installer's lock file always exists.
    t.retain(|p| !p.ends_with("/.lock") && !p.ends_with("generation"));
    t
}

#[test]
fn interrupted_install_leaves_no_partial_state() {
    for fp in [
        Failpoint::AfterExtract,
        Failpoint::AfterRename,
        Failpoint::AfterGrants,
    ] {
        // Fresh install.
        let dir = TempDir::new("crash");
        let before = snapshot(dir.path());
        {
            let mut i = installer(dir.path());
            i.set_failpoint(Some(fp));
            assert!(
                install(
                    &mut i,
                    &package(X, "1.0.0", &["ui.notify"]),
                    None,
                    &["ui.notify"]
                )
                .is_err()
            );
        }
        let i = installer(dir.path());
        assert!(i.installed().unwrap().plugin.is_empty(), "{fp:?}");
        assert!(i.load_grants().unwrap().plugin.is_empty(), "{fp:?}");
        let after: Vec<String> = snapshot(dir.path())
            .into_iter()
            .filter(|p| !before.contains(p))
            .filter(|p| {
                p.starts_with("data/plugins/dev")
                    || p.contains(".staging/")
                    || p.contains("pending")
            })
            .collect();
        assert!(after.is_empty(), "{fp:?}: left {after:?}");

        // Update: the old version stays installed and intact.
        let dir = TempDir::new("crash-up");
        let mut i = installer(dir.path());
        install(
            &mut i,
            &package(X, "1.0.0", &["ui.notify"]),
            None,
            &["ui.notify"],
        )
        .unwrap();
        let before = snapshot(dir.path());
        i.set_failpoint(Some(fp));
        assert!(install(&mut i, &package(X, "2.0.0", &["ui.notify"]), None, &[]).is_err());
        drop(i);
        let i = installer(dir.path());
        assert_eq!(version_of(&i, X).as_deref(), Some("1.0.0"), "{fp:?}");
        assert_eq!(
            snapshot(dir.path())
                .into_iter()
                .filter(|p| !p.starts_with("state/plugins/grants"))
                .collect::<Vec<_>>(),
            before
                .into_iter()
                .filter(|p| !p.starts_with("state/plugins/grants"))
                .collect::<Vec<_>>(),
            "{fp:?}"
        );
        assert_eq!(i.load_grants().unwrap().of(&id(X)), vec![cap("ui.notify")]);
    }

    // After the commit point the operation is finished on recovery.
    let dir = TempDir::new("crash-commit");
    {
        let mut i = installer(dir.path());
        install(&mut i, &package(X, "1.0.0", &[]), None, &[]).unwrap();
        i.set_failpoint(Some(Failpoint::AfterRecord));
        assert!(install(&mut i, &package(X, "2.0.0", &[]), None, &[]).is_err());
        assert_eq!(i.read_lock().unwrap().plugins[0].version, "1.0.0");
    }
    let i = installer(dir.path());
    assert_eq!(version_of(&i, X).as_deref(), Some("2.0.0"));
    assert_eq!(i.read_lock().unwrap().plugins[0].version, "2.0.0");
    let l = layout(dir.path());
    assert!(!l.version_dir(&id(X), &"1.0.0".parse().unwrap()).exists());
    assert!(!l.pending_file().exists());

    // An interrupted removal is completed.
    let dir = TempDir::new("crash-rm");
    {
        let mut i = installer(dir.path());
        install(
            &mut i,
            &package(X, "1.0.0", &["ui.notify"]),
            None,
            &["ui.notify"],
        )
        .unwrap();
        i.set_failpoint(Some(Failpoint::RemoveAfterRecord));
        assert!(i.remove(&id(X), false).is_err());
    }
    let i = installer(dir.path());
    assert!(i.installed().unwrap().plugin.is_empty());
    assert!(i.read_lock().unwrap().plugins.is_empty());
    assert!(!layout(dir.path()).plugin_dir(&id(X)).exists());

    // Debris from a crash before the journal existed: removed at open.
    let dir = TempDir::new("debris");
    let l = layout(dir.path());
    std::fs::create_dir_all(l.staging_dir().join("x1/sub")).unwrap();
    std::fs::create_dir_all(l.version_dir(&id(X), &"9.9.9".parse().unwrap())).unwrap();
    let _i = installer(dir.path());
    assert!(!l.staging_dir().exists());
    assert!(!l.version_dir(&id(X), &"9.9.9".parse().unwrap()).exists());
}

#[test]
fn lock_file_sync_offline() {
    let a = TempDir::new("sync-a");
    let b = TempDir::new("sync-b");
    let k = key(5);
    let mut ia = installer(a.path());
    ia.set_extra_keys(vec![k.public_key()]);
    let (p1, s1) = signed("dev.example.one", "1.0.0", &["ui.notify"], &k);
    let s = ia
        .stage_from(&p1, Some(&s1), Source::File("one.pkg".into()))
        .unwrap();
    ia.commit(s, &[cap("ui.notify")]).unwrap();
    install(
        &mut ia,
        &package("dev.example.two", "2.0.0", &[]),
        None,
        &[],
    )
    .unwrap();
    let lock = ia.read_lock().unwrap();
    assert_eq!(lock.plugins.len(), 2);
    assert_eq!(lock.plugins[0].source, Source::File("one.pkg".into()));

    // Machine B: the config (with plugins.lock) is copied; archives come
    // from a directory (here machine A's archive cache).
    let lb = layout(b.path());
    std::fs::create_dir_all(&lb.config).unwrap();
    std::fs::copy(layout(a.path()).lock_file(), lb.lock_file()).unwrap();
    let mut ib = installer(b.path());
    ib.set_extra_keys(vec![k.public_key()]);
    install(
        &mut ib,
        &package("dev.example.extra", "1.0.0", &[]),
        None,
        &[],
    )
    .unwrap();
    // Installing "extra" re-pinned the lock; restore the copied file.
    std::fs::copy(layout(a.path()).lock_file(), lb.lock_file()).unwrap();
    let plan = ib.sync_plan(&ib.read_lock().unwrap()).unwrap();
    assert_eq!(
        plan.iter()
            .filter(|p| matches!(p, SyncAction::Install(_)))
            .count(),
        2
    );
    assert!(plan.contains(&SyncAction::Extra(id("dev.example.extra"))));
    let from = vec![layout(a.path()).archive_cache_dir()];
    for p in &plan {
        if let SyncAction::Install(e) = p {
            let (bytes, sig) = ib.find_archive(&e.sha256, &from).unwrap().expect("found");
            let s = ib
                .stage_from(&bytes, sig.as_deref(), e.source.clone())
                .unwrap();
            ib.commit(s, &[]).unwrap();
        }
    }
    let plan = ib.sync_plan(&ib.read_lock().unwrap()).unwrap();
    assert_eq!(
        plan.iter()
            .filter(|p| matches!(p, SyncAction::Current(_)))
            .count(),
        2
    );
    let rec = ib
        .installed()
        .unwrap()
        .get(&id("dev.example.one"))
        .cloned()
        .unwrap();
    assert_eq!(
        rec.trust,
        TrustLevel::Signed,
        "the signature travelled with the archive"
    );
    // A hash that matches nothing is not found.
    assert!(ib.find_archive(&"00".repeat(32), &from).unwrap().is_none());
}

#[test]
fn development_directories() {
    let dir = TempDir::new("dev");
    let src = TempDir::new("dev-src");
    std::fs::write(
        src.path().join("plugin.toml"),
        common::manifest("dev.example.wip", "0.1.0", &["ui.notify", "pty.write:any"]),
    )
    .unwrap();
    let mut i = installer(dir.path());
    let e = i.dev_register(src.path()).unwrap();
    assert_eq!(e.id, id("dev.example.wip"));
    assert_eq!(i.dev_entries().unwrap().dev.len(), 1);
    // Unsigned rules for its grants.
    i.grant(&id("dev.example.wip"), cap("ui.notify")).unwrap();
    assert!(
        i.grant(&id("dev.example.wip"), cap("pty.write:any"))
            .is_err()
    );
    // The same id cannot be installed while registered.
    assert!(matches!(
        i.stage(&package("dev.example.wip", "1.0.0", &[]), None),
        Err(InstallError::Refused(_))
    ));
    assert!(i.dev_unregister(&id("dev.example.wip")).unwrap());
    assert!(i.load_grants().unwrap().plugin.is_empty());
    // Never inside the application's own directories.
    let inside = layout(dir.path()).data.join("x");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::copy(src.path().join("plugin.toml"), inside.join("plugin.toml")).unwrap();
    assert!(i.dev_register(&inside).is_err());
}
