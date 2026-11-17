//! The install id file (spec 4.1, 17; the Phase 5 file discipline of
//! remote-sessions spec 18.1): created at first need with mode 0600 in a
//! private directory, stable afterwards, random per installation; planted,
//! linked, loose and damaged files refused and left as they are.

#[cfg(unix)]
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use hermitty_grant::install_id;

/// A private scratch directory for one test, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let tag: [u8; 8] = hermitty_crypto::random().unwrap();
        let p = std::env::temp_dir().join(format!(
            "grant-install-id-{name}-{}-{}",
            std::process::id(),
            hermitty_relay_client::encoding::hex_encode(&tag)
        ));
        std::fs::create_dir(&p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hex(id: &[u8; 16]) -> String {
    hermitty_relay_client::encoding::hex_encode(id)
}

#[test]
fn created_once_private_and_stable() {
    let s = Scratch::new("create");
    let dir = s.path().join("state").join("device");
    let p = dir.join("install-id");
    let a = install_id(&p).unwrap();
    assert_eq!(install_id(&p).unwrap(), a);
    assert_eq!(
        std::fs::read(&p).unwrap(),
        format!("{}\n", hex(&a)).as_bytes()
    );
    // Nothing else is left in the directory (the temporary file is gone).
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["install-id"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dmode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(dmode & 0o777, 0o700);
    }
    // Another installation gets another id (random, not derived).
    let b = install_id(&s.path().join("other").join("install-id")).unwrap();
    assert_ne!(a, b);
}

#[test]
fn an_existing_valid_file_is_read() {
    let s = Scratch::new("existing");
    let p = s.path().join("install-id");
    std::fs::write(&p, "00112233445566778899aabbccddeeff\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_eq!(
        hex(&install_id(&p).unwrap()),
        "00112233445566778899aabbccddeeff"
    );
}

#[cfg(unix)]
fn write_mode(p: &Path, bytes: &[u8], mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(p, bytes).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn damaged_loose_and_planted_files_are_refused_and_kept() {
    let s = Scratch::new("refused");
    let good = b"00112233445566778899aabbccddeeff\n";
    let cases: [(&str, &[u8], u32); 7] = [
        ("uppercase", b"00112233445566778899AABBCCDDEEFF\n", 0o600),
        ("no newline", b"00112233445566778899aabbccddeeff", 0o600),
        ("crlf", b"00112233445566778899aabbccddeef\r\n", 0o600),
        ("empty", b"", 0o600),
        ("long", b"00112233445566778899aabbccddeeff\n\n", 0o600),
        ("group readable", good, 0o640),
        ("other writable", good, 0o602),
    ];
    for (name, bytes, mode) in cases {
        let p = s.path().join(name);
        write_mode(&p, bytes, mode);
        let e = install_id(&p).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidData, "{name}: {e}");
        assert_eq!(std::fs::read(&p).unwrap(), bytes, "{name} was changed");
    }

    // A symbolic link, even to a valid private file, is refused; the target
    // is untouched.
    let target = s.path().join("target");
    write_mode(&target, good, 0o600);
    let link = s.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let e = install_id(&link).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}");
    assert!(e.to_string().contains("symbolic link"), "{e}");
    // A dangling link is refused too, and not followed to create a file.
    let dangling = s.path().join("dangling");
    let nowhere = s.path().join("nowhere");
    std::os::unix::fs::symlink(&nowhere, &dangling).unwrap();
    assert!(install_id(&dangling).is_err());
    assert!(!nowhere.exists());
    assert!(
        std::fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // A directory or a FIFO in its place (the FIFO must not block).
    let d = s.path().join("dir");
    std::fs::create_dir(&d).unwrap();
    assert_eq!(install_id(&d).unwrap_err().kind(), ErrorKind::InvalidData);
    let fifo = s.path().join("fifo");
    rustix_mkfifo(&fifo);
    assert_eq!(
        install_id(&fifo).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[cfg(unix)]
fn rustix_mkfifo(p: &Path) {
    let st = std::process::Command::new("mkfifo")
        .arg(p)
        .status()
        .expect("mkfifo");
    assert!(st.success());
}

#[cfg(unix)]
#[test]
fn unsafe_directories_are_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = Scratch::new("dirs");
    let loose = s.path().join("loose");
    std::fs::create_dir(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777)).unwrap();
    let e = install_id(&loose.join("install-id")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}");
    assert!(!loose.join("install-id").exists());

    let real = s.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let linked = s.path().join("linked");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let e = install_id(&linked.join("install-id")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}");
    assert!(!real.join("install-id").exists());

    assert!(install_id(Path::new("install-id")).is_err());
}

#[test]
fn concurrent_first_use_agrees_on_one_id() {
    let s = Scratch::new("race");
    let p = s.path().join("d").join("install-id");
    let ids: Vec<[u8; 16]> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..8).map(|_| sc.spawn(|| install_id(&p))).collect();
        hs.into_iter().map(|h| h.join().unwrap().unwrap()).collect()
    });
    assert!(ids.windows(2).all(|w| w[0] == w[1]), "{ids:?}");
    assert_eq!(install_id(&p).unwrap(), ids[0]);
}
