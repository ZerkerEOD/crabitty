//! The state-file discipline of spec 4.2 for `devices.json` and
//! `daemons.json`: atomic 0600 writes; planted (foreign mode, foreign
//! owner where testable, FIFO, directory), linked, damaged and oversized
//! files refused and left as they were; unsafe directories refused.

use std::path::PathBuf;

use crabitty_crypto::Identity;
use crabitty_pairing::*;

fn tmp(tag: &str) -> PathBuf {
    let r: [u8; 8] = crabitty_crypto::random().unwrap();
    let d = std::env::temp_dir().join(format!(
        "pairf-files-{tag}-{}-{:016x}",
        std::process::id(),
        u64::from_le_bytes(r)
    ));
    std::fs::create_dir_all(&d).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    d
}

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn entry(name: &str) -> DeviceEntry {
    DeviceEntry {
        key: Identity::generate().unwrap().public(),
        name: name.into(),
        platform: Platform::Linux,
        role: Role::ReadWrite,
        added_by: "ssh".into(),
        added_ms: 5,
        expires_ms: Some(9),
        last_seen_ms: None,
        install_id: [3; 16],
        notify_epoch: 2,
        epoch_started_ms: 6,
        epoch_unacked: false,
        push: Some(PushEntry {
            push_id: [4; 16],
            relay_url: "https://relay.example".into(),
            enabled: false,
        }),
        next_key: None,
    }
}

fn registry() -> Registry {
    let mut r = Registry::default();
    r.add(entry("laptop")).unwrap();
    r.add(entry("phone")).unwrap();
    r.burn([7; 16], 50);
    r.routing_id = Some([8; 16]);
    r.deny_ticket([9; 16], 100, 0).unwrap();
    r
}

fn refused(r: Result<Registry, PairError>) -> String {
    match r {
        Err(PairError::Refused(m)) => m,
        Err(e) => panic!("not a refusal: {e}"),
        Ok(_) => panic!("accepted"),
    }
}

#[test]
fn absent_file_and_directory_are_empty() {
    let d = Dir(tmp("absent"));
    assert_eq!(
        Registry::load(&d.0.join("devices.json")).unwrap(),
        Registry::default()
    );
    assert_eq!(
        KnownDaemons::load(&d.0.join("missing/daemons.json")).unwrap(),
        KnownDaemons::default()
    );
}

#[test]
fn save_and_load_round_trip_with_mode_0600() {
    let d = Dir(tmp("round"));
    let p = d.0.join("sessiond/devices.json");
    let r = registry();
    r.save(&p).unwrap();
    assert_eq!(Registry::load(&p).unwrap(), r);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = std::fs::metadata(p.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);
    }
    // A second save replaces it; no temporary file is left behind.
    let mut r2 = r.clone();
    r2.remove(&r.devices[0].key_id());
    r2.save(&p).unwrap();
    assert_eq!(Registry::load(&p).unwrap(), r2);
    let names: Vec<_> = std::fs::read_dir(p.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("devices.json")]);

    let k = KnownDaemons {
        daemons: vec![KnownDaemon {
            key: Identity::generate().unwrap().public(),
            next_key: None,
            name: "box".into(),
            endpoints: vec!["[fd00::1]:7420".into()],
            broker: Some(("https://broker.example".into(), [1; 16])),
            role: Role::ReadOnly,
            notify_epoch: 1,
            key_changed: None,
            device_key: None,
        }],
    };
    let kp = d.0.join("device/daemons.json");
    k.save(&kp).unwrap();
    assert_eq!(KnownDaemons::load(&kp).unwrap(), k);
}

#[test]
fn save_refuses_what_load_would_refuse() {
    let d = Dir(tmp("saveref"));
    let p = d.0.join("devices.json");
    let mut r = registry();
    r.devices[0].name = "bad\u{7}name".into();
    assert!(matches!(r.save(&p), Err(PairError::Invalid(_))));
    assert!(!p.exists());
    let mut r = registry();
    let dup = r.devices[0].clone();
    r.devices.push(dup);
    assert!(r.save(&p).is_err());
}

#[test]
fn damaged_and_oversized_files_are_refused_and_kept() {
    let d = Dir(tmp("damaged"));
    let p = d.0.join("devices.json");
    registry().save(&p).unwrap();
    let mut b = std::fs::read(&p).unwrap();
    b.truncate(b.len() / 2);
    std::fs::write(&p, &b).unwrap();
    let m = refused(Registry::load(&p));
    assert!(m.contains("devices.json"), "{m}");
    // Never repaired: the bytes stay.
    assert_eq!(std::fs::read(&p).unwrap(), b);

    let big = vec![b' '; FILE_MAX + 1];
    std::fs::write(&p, &big).unwrap();
    let m = refused(Registry::load(&p));
    assert!(m.contains("256 KiB"), "{m}");

    // An error text never carries the file's contents.
    let secretish = b"{\"v\":1,\"devices\":[],\"canary-7f3a\":1}";
    std::fs::write(&p, secretish).unwrap();
    let m = refused(Registry::load(&p));
    assert!(!m.contains("canary-7f3a"), "{m}");
}

#[cfg(unix)]
#[test]
fn foreign_mode_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = Dir(tmp("mode"));
    let p = d.0.join("devices.json");
    registry().save(&p).unwrap();
    for mode in [0o640, 0o604, 0o660, 0o666] {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        let m = refused(Registry::load(&p));
        assert!(m.contains("group or others"), "{mode:o}: {m}");
    }
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Registry::load(&p).is_ok());
}

#[cfg(unix)]
#[test]
fn links_are_refused_and_never_followed() {
    let d = Dir(tmp("link"));
    let real = d.0.join("elsewhere.json");
    registry().save(&real).unwrap();
    let p = d.0.join("devices.json");
    std::os::unix::fs::symlink(&real, &p).unwrap();
    let m = refused(Registry::load(&p));
    assert!(m.contains("symbolic link"), "{m}");
    // A save replaces the link itself, never writes through it.
    let before = std::fs::read(&real).unwrap();
    Registry::default().save(&p).unwrap();
    assert_eq!(std::fs::read(&real).unwrap(), before);
    assert!(
        !std::fs::symlink_metadata(&p)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(Registry::load(&p).unwrap(), Registry::default());

    // A dangling link is refused too, not read as absent.
    let q = d.0.join("daemons.json");
    std::os::unix::fs::symlink(d.0.join("nowhere"), &q).unwrap();
    assert!(matches!(KnownDaemons::load(&q), Err(PairError::Refused(_))));

    // A hard link to another file is a regular file of ours: the content
    // checks still apply (it must parse), which is all the 4.2 discipline
    // asks of it.
    let h = d.0.join("hard.json");
    std::fs::hard_link(&real, &h).unwrap();
    assert!(Registry::load(&h).is_ok());
}

#[cfg(unix)]
#[test]
fn planted_non_files_are_refused() {
    let d = Dir(tmp("planted"));
    // A directory in the file's place.
    let p = d.0.join("devices.json");
    std::fs::create_dir(&p).unwrap();
    assert!(matches!(Registry::load(&p), Err(PairError::Refused(_))));
    // A FIFO: opened without blocking, then refused.
    let f = d.0.join("daemons.json");
    mkfifo(&f);
    if f.exists() {
        let m = match KnownDaemons::load(&f) {
            Err(PairError::Refused(m)) => m,
            other => panic!("{other:?}"),
        };
        assert!(m.contains("not a regular file"), "{m}");
    }
}

/// Makes a FIFO with the system's `mkfifo` (skipped when absent).
#[cfg(unix)]
fn mkfifo(p: &std::path::Path) {
    let ok = std::process::Command::new("mkfifo")
        .arg(p)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("mkfifo unavailable: FIFO case skipped");
    }
}

#[cfg(unix)]
#[test]
fn unsafe_directories_are_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = Dir(tmp("dirs"));
    let sub = d.0.join("sessiond");
    std::fs::create_dir(&sub).unwrap();
    let p = sub.join("devices.json");
    registry().save(&p).unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o770)).unwrap();
    let m = refused(Registry::load(&p));
    assert!(m.contains("writable by group or others"), "{m}");
    assert!(matches!(registry().save(&p), Err(PairError::Refused(_))));
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();

    // The directory is a link.
    let linked = d.0.join("linked");
    std::os::unix::fs::symlink(&sub, &linked).unwrap();
    let m = refused(Registry::load(&linked.join("devices.json")));
    assert!(m.contains("symbolic link"), "{m}");
    assert!(matches!(
        registry().save(&linked.join("devices.json")),
        Err(PairError::Refused(_))
    ));
}

#[cfg(unix)]
#[test]
fn another_owners_file_is_refused() {
    // Needs a file owned by someone else: /etc/passwd-like system files
    // are root's. Skipped when running as root or when none is found.
    use std::os::unix::fs::MetadataExt as _;
    let mine = {
        let d = tmp("owner");
        let u = std::fs::metadata(&d).unwrap().uid();
        let _ = std::fs::remove_dir_all(&d);
        u
    };
    if mine == 0 {
        eprintln!("running as root: foreign-owner case skipped");
        return;
    }
    for cand in ["/etc/hostname", "/etc/passwd", "/etc/os-release"] {
        let p = std::path::Path::new(cand);
        if let Ok(m) = std::fs::symlink_metadata(p)
            && m.is_file()
            && m.uid() != mine
        {
            // Its directory (/etc) is root's too, so the directory check
            // refuses first; either way the file is not read.
            assert!(matches!(Registry::load(p), Err(PairError::Refused(_))));
            return;
        }
    }
    eprintln!("no foreign-owned file found: case skipped");
}
