//! The macOS Keychain backend and the headless chain on macOS. Written for
//! the Mac and never run yet: Linux compiles this file to nothing.
//!
//! - The chain's shape needs no keychain: without a helper every call is
//!   refused with a sentence, and through a fake helper a locked answer is
//!   never passed over; no file is ever written to the state folder.
//! - The trait test against the real login keychain writes entries of a
//!   service unique to the run and removes them. It runs only with
//!   `<P>_TEST_KEYCHAIN=1`, so `cargo test` on a person's own Mac never
//!   touches their keychain unasked.

#![cfg(target_os = "macos")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crabitty_keychain::macos::MacKeychain;
use crabitty_keychain::tool_wire::{SecretResponse, SecretStatus, encode_response};
use crabitty_keychain::{Backend, HeadlessChain, Keychain, KeychainError};

/// Tests write scripts and run them; one at a time (ETXTBSY).
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("kc-m-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(d)
    }
    fn sub(&self, name: &str) -> PathBuf {
        let s = self.0.join(name);
        std::fs::create_dir_all(&s).unwrap();
        std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o700)).unwrap();
        s
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

const S: &str = "io.example.App.relay";

#[test]
fn without_a_helper_every_call_is_refused_and_no_file_is_written() {
    let t = Tmp::new("none");
    let state = t.sub("state");
    let chain = HeadlessChain::new(&state, None);
    assert_eq!(chain.backends(), [Backend::Keychain]);
    match chain.active() {
        Err(KeychainError::Unavailable(m)) => {
            assert!(m.contains("never in files"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    for r in [
        chain.set(S, "k", "v"),
        chain.get(S, "k").map(|_| ()),
        chain.delete(S, "k"),
        chain.purge(S).map(|_| ()),
    ] {
        assert!(matches!(r, Err(KeychainError::Unavailable(_))), "{r:?}");
    }
    assert!(empty(&state), "the state folder stays empty");
}

/// A fake helper that answers `resp` to every request.
fn fake_tool(dir: &Path) -> PathBuf {
    let bin = dir.join("tool");
    std::fs::write(
        &bin,
        format!("#!/bin/sh\ncat > /dev/null\ncat '{}/resp'\n", dir.display()),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    bin
}

fn answer(dir: &Path, status: SecretStatus, text: &str) {
    std::fs::write(
        dir.join("resp"),
        encode_response(&SecretResponse {
            status,
            value_or_message: text.into(),
        }),
    )
    .unwrap();
}

#[test]
fn through_the_helper_a_locked_keychain_is_never_passed_over() {
    let _g = serial();
    let t = Tmp::new("tool");
    let state = t.sub("state");
    let fakes = t.sub("fakes");
    let tool = fake_tool(&fakes);
    let chain = HeadlessChain::new(&state, Some(&tool));
    assert_eq!(chain.backends(), [Backend::Keychain]);
    assert_eq!(Backend::Keychain.name(), "keychain");
    assert_eq!(Backend::Keychain.warning(), None);

    answer(&fakes, SecretStatus::Ok, "");
    assert_eq!(chain.active(), Ok(Backend::Keychain));
    chain.set(S, "k", "v").unwrap();

    // Locked (a locked login keychain, or an entry that asks to allow a
    // rebuilt helper): the calls fail, `active` still names the Keychain.
    answer(&fakes, SecretStatus::Locked, "the login keychain is locked");
    assert_eq!(chain.active(), Ok(Backend::Keychain));
    assert!(matches!(
        chain.set(S, "identity", "v"),
        Err(KeychainError::Locked(_))
    ));
    assert!(matches!(
        chain.get(S, "identity"),
        Err(KeychainError::Locked(_))
    ));

    // Unavailable: refused with the helper's reason, nothing else is tried.
    answer(&fakes, SecretStatus::Unavailable, "no login keychain");
    match chain.set(S, "k", "v") {
        Err(KeychainError::Unavailable(m)) => assert!(m.contains("no login keychain"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(empty(&state), "the state folder stays empty");
}

/// The same trait test as the other backends, against the real login
/// keychain; only with `<P>_TEST_KEYCHAIN=1`.
#[test]
fn login_keychain_round_trip_per_service() {
    let var = format!("{}_TEST_KEYCHAIN", crabitty_brand::ENV_PREFIX);
    if std::env::var(&var).as_deref() != Ok("1") {
        eprintln!("skipped: set {var}=1 to write test entries into this account's login keychain");
        return;
    }
    let run = format!(
        "{}.test.{}.{}",
        crabitty_brand::APP_ID,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let a = format!("{run}.a");
    let b = format!("{run}.b");
    let kc = MacKeychain::new();
    // Clean up whatever happens below.
    struct Purge<'a>(&'a MacKeychain, [&'a str; 2]);
    impl Drop for Purge<'_> {
        fn drop(&mut self) {
            for s in self.1 {
                let _ = self.0.purge(s);
            }
        }
    }
    let _purge = Purge(&kc, [a.as_str(), b.as_str()]);

    kc.probe().expect("the login keychain can be searched");
    assert_eq!(kc.get(&a, "token"), Ok(None));
    kc.set(&a, "token", "s3cret").unwrap();
    kc.set(&a, "other", "x").unwrap();
    kc.set(&b, "token", "b-value").unwrap();
    assert_eq!(kc.get(&a, "token"), Ok(Some("s3cret".into())));
    // Replacing keeps one entry.
    kc.set(&a, "token", "new").unwrap();
    assert_eq!(kc.get(&a, "token"), Ok(Some("new".into())));
    // Each service sees only its own entries.
    assert_eq!(kc.get(&b, "token"), Ok(Some("b-value".into())));
    assert_eq!(kc.get(&b, "other"), Ok(None));
    // Text the other backends store keeps its bytes.
    kc.set(&a, "unicode", "é ✓ ü").unwrap();
    assert_eq!(kc.get(&a, "unicode"), Ok(Some("é ✓ ü".into())));
    kc.delete(&a, "unicode").unwrap();

    kc.delete(&a, "other").unwrap();
    kc.delete(&a, "never-set").unwrap();
    assert_eq!(kc.get(&a, "other"), Ok(None));
    // Purge removes one service's entries only, and counts them.
    kc.set(&a, "third", "y").unwrap();
    assert_eq!(kc.purge(&a), Ok(2));
    assert_eq!(kc.get(&a, "token"), Ok(None));
    assert_eq!(kc.get(&b, "token"), Ok(Some("b-value".into())));
    assert_eq!(kc.purge(&a), Ok(0));
    // A service that is a prefix of another does not reach it.
    assert_eq!(kc.purge(&run), Ok(0));
    assert_eq!(kc.get(&b, "token"), Ok(Some("b-value".into())));
    // Malformed services and names never reach the Keychain.
    assert!(matches!(
        kc.purge("io.example/x"),
        Err(KeychainError::Invalid(_))
    ));
    assert!(matches!(kc.get(&a, ""), Err(KeychainError::Invalid(_))));
    assert_eq!(kc.purge(&b), Ok(1));
}
