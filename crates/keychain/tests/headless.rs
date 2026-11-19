//! The headless backends and their chain (`docs/specs/remote-sessions.md`
//! 18.3): the file store's permission and symbolic-link refusals, the
//! `systemd-creds` and `tool` backends against fake binaries (argv, file
//! handling, failures), and the chain order. Everything runs in temporary
//! directories; nothing touches the user's keyring, session bus or
//! credential service (the live `systemd-creds` test runs only with
//! `<P>_TEST_SYSTEMD_CREDS=1`).

#![cfg(target_os = "linux")]

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crabitty_keychain::file::FileStore;
use crabitty_keychain::systemd_creds::SystemdCreds;
use crabitty_keychain::tool::ToolStore;
use crabitty_keychain::tool_wire::{
    SecretRequest, SecretResponse, SecretStatus, decode_request, encode_response,
};
use crabitty_keychain::{Backend, HeadlessChain, Keychain, KeychainError};

/// Tests write scripts and run them; one at a time, so no other thread
/// forks while a script is still open for writing (ETXTBSY).
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

const S: &str = "io.example.App.relay";
const T: &str = "io.example.App.notify";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("kc-h-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(d)
    }
    fn state(&self) -> PathBuf {
        let s = self.0.join("state");
        if !s.exists() {
            std::fs::create_dir(&s).unwrap();
            std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        s
    }
    fn fakes(&self) -> PathBuf {
        let f = self.0.join("fakes");
        std::fs::create_dir_all(&f).unwrap();
        f
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn failed(r: Result<impl std::fmt::Debug, KeychainError>, needle: &str) {
    match r {
        Err(KeychainError::Failed(m)) => assert!(m.contains(needle), "{m:?} lacks {needle:?}"),
        other => panic!("expected Failed({needle}), got {other:?}"),
    }
}

// ------------------------------------------------------------------ file

#[test]
fn file_store_round_trip_and_modes() {
    let _g = serial();
    let t = Tmp::new("file");
    let state = t.state();
    let f = FileStore::new(&state);
    assert_eq!(f.get(S, "k"), Ok(None));
    assert!(!state.join("secrets").exists(), "nothing created by a read");
    f.set(S, "k", "v1").unwrap();
    f.set(S, "k", "v2").unwrap();
    f.set(S, "a~b/c d", "odd name").unwrap();
    f.set(T, "k", "other service").unwrap();
    assert_eq!(f.get(S, "k"), Ok(Some("v2".into())));
    assert_eq!(f.get(S, "a~b/c d"), Ok(Some("odd name".into())));
    assert_eq!(f.get(T, "k"), Ok(Some("other service".into())));
    let dir = state.join("secrets");
    assert_eq!(mode(&dir), 0o700);
    let file = dir.join(format!("{S}~k.secret"));
    assert_eq!(mode(&file), 0o600);
    assert_eq!(std::fs::read(&file).unwrap(), b"v2");
    // No temporary files stay behind.
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().all(|n| !n.starts_with('.')), "{names:?}");
    f.delete(S, "k").unwrap();
    f.delete(S, "never").unwrap();
    assert_eq!(f.get(S, "k"), Ok(None));
    f.set(S, "x", "1").unwrap();
    assert_eq!(f.purge(S), Ok(2));
    assert_eq!(f.get(T, "k"), Ok(Some("other service".into())));
    assert!(matches!(
        f.set(S, "big", &"x".repeat(64 * 1024 + 1)),
        Err(KeychainError::Invalid(_))
    ));
    assert!(matches!(f.get("a/b", "k"), Err(KeychainError::Invalid(_))));
    assert!(matches!(
        f.set(&"s".repeat(200), &"n".repeat(60), "v"),
        Err(KeychainError::Invalid(_))
    ));
    assert_eq!(FileStore::WARNING, Backend::File.warning().unwrap());
}

#[test]
fn file_store_refuses_loose_permissions() {
    let _g = serial();
    let t = Tmp::new("loose");
    let state = t.state();
    let f = FileStore::new(&state);
    f.set(S, "k", "v").unwrap();
    let dir = state.join("secrets");
    let file = dir.join(format!("{S}~k.secret"));
    // A readable file is refused, not repaired.
    for m in [0o640, 0o604, 0o660] {
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(m)).unwrap();
        failed(f.get(S, "k"), "group or other permissions");
        assert_eq!(mode(&file), m);
    }
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(f.get(S, "k"), Ok(Some("v".into())));
    // A loose directory refuses every operation.
    for m in [0o750, 0o705, 0o755] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
        failed(f.get(S, "k"), "0700");
        failed(f.set(S, "k", "w"), "0700");
        failed(f.delete(S, "k"), "0700");
        failed(f.purge(S), "0700");
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // A group- or other-writable state directory too.
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o770)).unwrap();
    failed(f.get(S, "k"), "writable by group or others");
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o702)).unwrap();
    failed(f.set(S, "k", "w"), "writable by group or others");
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(f.get(S, "k"), Ok(Some("v".into())));
    // A relative state directory.
    failed(
        FileStore::new(Path::new("relative/state")).get(S, "k"),
        "not absolute",
    );
    // A missing state directory is an error, never created.
    let gone = t.0.join("missing");
    assert!(FileStore::new(&gone).set(S, "k", "v").is_err());
    assert!(!gone.exists());
}

#[test]
fn file_store_refuses_symbolic_links_and_odd_files() {
    let _g = serial();
    let t = Tmp::new("links");
    let state = t.state();
    let f = FileStore::new(&state);
    f.set(S, "k", "v").unwrap();
    let dir = state.join("secrets");
    // A planted link to a file elsewhere is not followed, for reads or
    // writes.
    let outside = t.0.join("outside");
    std::fs::write(&outside, b"attacker").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = dir.join(format!("{S}~planted.secret"));
    symlink(&outside, &link).unwrap();
    failed(f.get(S, "planted"), "symbolic link");
    // Writing replaces the link itself; the target is untouched.
    f.set(S, "planted", "mine").unwrap();
    assert_eq!(std::fs::read(&outside).unwrap(), b"attacker");
    assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(f.get(S, "planted"), Ok(Some("mine".into())));
    // A directory or a FIFO in place of a value.
    std::fs::create_dir(dir.join(format!("{S}~dir.secret"))).unwrap();
    failed(f.get(S, "dir"), "not a regular file");
    let fifo = dir.join(format!("{S}~fifo.secret"));
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    failed(f.get(S, "fifo"), "not a regular file");
    // A symbolic link in place of the secrets directory.
    let real = t.0.join("real-secrets");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let state2 = t.0.join("state2");
    std::fs::create_dir(&state2).unwrap();
    symlink(&real, state2.join("secrets")).unwrap();
    let f2 = FileStore::new(&state2);
    failed(f2.set(S, "k", "v"), "symbolic link");
    failed(f2.get(S, "k"), "symbolic link");
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
    // A symbolic link as the state directory.
    let state3 = t.0.join("state3");
    symlink(&state, &state3).unwrap();
    failed(FileStore::new(&state3).get(S, "k"), "symbolic link");
    // A file in place of the secrets directory.
    let state4 = t.0.join("state4");
    std::fs::create_dir(&state4).unwrap();
    std::fs::write(state4.join("secrets"), b"").unwrap();
    failed(FileStore::new(&state4).set(S, "k", "v"), "not a directory");
}

// --------------------------------------------------------- systemd-creds

/// A fake `systemd-creds`: logs argv, "encrypts" as `FAKECRED <name>\n`
/// and the plaintext, and checks the name when decrypting.
fn fake_creds(dir: &Path, version: &str) -> PathBuf {
    let bin = dir.join("systemd-creds");
    std::fs::write(dir.join("version"), version).unwrap();
    script(
        &bin,
        &format!(
            r#"d='{}'
printf '%s\n' "$*" >> "$d/argv"
if [ "$1" = "--version" ]; then cat "$d/version"; exit 0; fi
[ "$1" = "--user" ] || exit 2
[ "$4" = "-" ] && [ "$5" = "-" ] || exit 2
op=$2
name=${{3#--name=}}
if [ -f "$d/fail-$op" ]; then echo "fake $op failure" >&2; exit 1; fi
case "$op" in
  encrypt) printf 'FAKECRED %s\n' "$name"; cat ;;
  decrypt) IFS= read -r first || exit 1
           if [ "$first" != "FAKECRED $name" ]; then echo "name mismatch" >&2; exit 1; fi
           cat ;;
  *) exit 2 ;;
esac
"#,
            dir.display()
        ),
    );
    bin
}

#[test]
fn systemd_creds_argv_and_files() {
    let _g = serial();
    let t = Tmp::new("creds");
    let fakes = t.fakes();
    let state = t.state();
    let bin = fake_creds(&fakes, "systemd 262 (262.2-1-arch)\n+PAM\n");
    let c = SystemdCreds::with_binary(Some(bin), &state);
    c.probe().unwrap();
    let secret = "s3cret value\nwith a newline";
    c.set(S, "k", secret).unwrap();
    assert_eq!(c.get(S, "k"), Ok(Some(secret.into())));
    let file = state.join("secrets").join(format!("{S}~k.cred"));
    assert_eq!(mode(&file), 0o600);
    assert_eq!(
        std::fs::read(&file).unwrap(),
        format!("FAKECRED {S}~k\n{secret}").as_bytes()
    );
    let argv = std::fs::read_to_string(fakes.join("argv")).unwrap();
    let lines: Vec<&str> = argv.lines().collect();
    assert_eq!(
        lines,
        [
            "--version",
            "--user encrypt --name=probe - -",
            "--user decrypt --name=probe - -",
            &format!("--user encrypt --name={S}~k - -"),
            &format!("--user decrypt --name={S}~k - -"),
        ]
    );
    assert!(!argv.contains("s3cret"), "the value is never on argv");
    // A credential renamed to another entry does not decrypt as it.
    let other = state.join("secrets").join(format!("{S}~other.cred"));
    std::fs::copy(&file, &other).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o600)).unwrap();
    failed(c.get(S, "other"), "name mismatch");
    // A failing decryption after a good probe is Failed, never "absent".
    std::fs::write(fakes.join("fail-decrypt"), b"").unwrap();
    failed(c.get(S, "k"), "fake decrypt failure");
    std::fs::remove_file(fakes.join("fail-decrypt")).unwrap();
    std::fs::write(fakes.join("fail-encrypt"), b"").unwrap();
    failed(c.set(S, "k", "new"), "fake encrypt failure");
    std::fs::remove_file(fakes.join("fail-encrypt")).unwrap();
    assert_eq!(c.get(S, "k"), Ok(Some(secret.into())));
    // Loose files are refused as in the file store.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    failed(c.get(S, "k"), "group or other permissions");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(c.purge(S), Ok(2));
    assert_eq!(c.get(S, "k"), Ok(None));
}

#[test]
fn systemd_creds_unavailable_cases() {
    let _g = serial();
    let t = Tmp::new("creds-off");
    let fakes = t.fakes();
    let state = t.state();
    // Too old.
    let old = SystemdCreds::with_binary(Some(fake_creds(&fakes, "systemd 255 (255.4)\n")), &state);
    match old.get(S, "k") {
        Err(KeychainError::Unavailable(m)) => assert!(m.contains("older than 256"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        old.set(S, "k", "v"),
        Err(KeychainError::Unavailable(_))
    ));
    // Not installed.
    let none = SystemdCreds::with_binary(None, &state);
    assert!(matches!(none.probe(), Err(KeychainError::Unavailable(_))));
    let missing = SystemdCreds::with_binary(Some(fakes.join("nope")), &state);
    assert!(matches!(
        missing.probe(),
        Err(KeychainError::Unavailable(_))
    ));
    // The round trip fails (no credential service, as in a container).
    let t2 = Tmp::new("creds-off2");
    let fakes2 = t2.fakes();
    let bin = fake_creds(&fakes2, "systemd 262\n");
    std::fs::write(fakes2.join("fail-encrypt"), b"").unwrap();
    let broken = SystemdCreds::with_binary(Some(bin), &state);
    assert!(matches!(
        broken.set(S, "k", "v"),
        Err(KeychainError::Unavailable(_))
    ));
    // But a credential that exists and cannot be read is not "absent".
    let dir = state.join("secrets");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(dir.join(format!("{S}~k.cred")), b"FAKECRED x\n").unwrap();
    failed(none.get(S, "k"), "not usable now");
    // Deleting needs no systemd-creds.
    none.delete(S, "k").unwrap();
    assert_eq!(none.get(S, "k"), Err(none.probe().unwrap_err()));
    // A helper that hangs is cut off.
    let t3 = Tmp::new("creds-hang");
    let fakes3 = t3.fakes();
    let hang = fakes3.join("systemd-creds");
    script(&hang, "sleep 10\n");
    let slow =
        SystemdCreds::with_binary(Some(hang), &state).with_timeout(Duration::from_millis(200));
    match slow.probe() {
        Err(KeychainError::Unavailable(m)) => assert!(m.contains("in time"), "{m}"),
        other => panic!("{other:?}"),
    }
}

/// Asks the machine's real credential service; only with
/// `<P>_TEST_SYSTEMD_CREDS=1` (the CI container has no user systemd).
#[test]
fn systemd_creds_live() {
    let _g = serial();
    let var = format!("{}_TEST_SYSTEMD_CREDS", crabitty_brand::ENV_PREFIX);
    if std::env::var(&var).as_deref() != Ok("1") {
        eprintln!("skipped: set {var}=1 to run systemd-creds --user against this machine");
        return;
    }
    let t = Tmp::new("creds-live");
    let state = t.state();
    let c = SystemdCreds::new(&state);
    c.probe().expect("systemd-creds --user works here");
    c.set(S, "live", "live value").unwrap();
    assert_eq!(c.get(S, "live"), Ok(Some("live value".into())));
    let raw = std::fs::read(state.join("secrets").join(format!("{S}~live.cred"))).unwrap();
    assert!(!String::from_utf8_lossy(&raw).contains("live value"));
    c.delete(S, "live").unwrap();
    // The whole chain without a tool picks systemd-creds.
    let chain = HeadlessChain::new(&state, None);
    assert_eq!(chain.active(), Ok(Backend::SystemdCreds));
}

// ------------------------------------------------------------------ tool

/// A fake plugin tool: logs argv, saves each request, answers `resp`.
fn fake_tool(dir: &Path) -> PathBuf {
    let bin = dir.join("tool");
    script(
        &bin,
        &format!(
            r#"d='{}'
printf '%s\n' "$*" >> "$d/argv"
n=$(cat "$d/count" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$d/count"
cat > "$d/req.$n"
if [ -f "$d/sleep" ]; then sleep 10; fi
cat "$d/resp"
"#,
            dir.display()
        ),
    );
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

fn requests(dir: &Path) -> Vec<SecretRequest> {
    let n: usize = std::fs::read_to_string(dir.join("count"))
        .map(|s| s.trim().parse().unwrap())
        .unwrap_or(0);
    (1..=n)
        .map(|i| decode_request(&std::fs::read(dir.join(format!("req.{i}"))).unwrap()).unwrap())
        .collect()
}

#[test]
fn tool_backend_speaks_tool_wire() {
    let _g = serial();
    let t = Tmp::new("tool");
    let fakes = t.fakes();
    let tool = ToolStore::new(&fake_tool(&fakes));
    answer(&fakes, SecretStatus::Ok, "the value");
    assert_eq!(tool.get(S, "k"), Ok(Some("the value".into())));
    answer(&fakes, SecretStatus::Ok, "");
    tool.set(S, "k", "new value").unwrap();
    tool.delete(S, "k").unwrap();
    tool.probe().unwrap();
    answer(&fakes, SecretStatus::NotFound, "");
    assert_eq!(tool.get(S, "gone"), Ok(None));
    tool.delete(S, "gone").unwrap();
    assert_eq!(
        requests(&fakes),
        [
            SecretRequest::Get {
                service: S.into(),
                name: "k".into()
            },
            SecretRequest::Set {
                service: S.into(),
                name: "k".into(),
                value: "new value".into()
            },
            SecretRequest::Delete {
                service: S.into(),
                name: "k".into()
            },
            SecretRequest::Probe,
            SecretRequest::Get {
                service: S.into(),
                name: "gone".into()
            },
            SecretRequest::Delete {
                service: S.into(),
                name: "gone".into()
            },
        ]
    );
    let argv = std::fs::read_to_string(fakes.join("argv")).unwrap();
    assert!(argv.lines().all(|l| l == "secret"), "{argv}");
    assert!(!argv.contains("new value"));
    // Statuses.
    answer(&fakes, SecretStatus::Unavailable, "no bus");
    assert_eq!(
        tool.get(S, "k"),
        Err(KeychainError::Unavailable("no bus".into()))
    );
    assert!(matches!(tool.probe(), Err(KeychainError::Unavailable(_))));
    answer(&fakes, SecretStatus::Locked, "collection locked");
    assert_eq!(
        tool.get(S, "k"),
        Err(KeychainError::Locked("collection locked".into()))
    );
    assert!(matches!(tool.probe(), Err(KeychainError::Locked(_))));
    answer(&fakes, SecretStatus::Locked, "");
    assert!(matches!(
        tool.set(S, "k", "v"),
        Err(KeychainError::Locked(_))
    ));
    answer(&fakes, SecretStatus::Failed, "D-Bus error");
    assert_eq!(
        tool.set(S, "k", "v"),
        Err(KeychainError::Failed("D-Bus error".into()))
    );
    answer(&fakes, SecretStatus::NotFound, "");
    failed(tool.set(S, "k", "v"), "did not store");
    // Malformed, trailing and oversized answers.
    std::fs::write(fakes.join("resp"), b"HSR1\x00\x05\x00\x00\x00ab").unwrap();
    failed(tool.get(S, "k"), "malformed");
    let mut trailing = encode_response(&SecretResponse {
        status: SecretStatus::Ok,
        value_or_message: "v".into(),
    });
    trailing.push(0);
    std::fs::write(fakes.join("resp"), trailing).unwrap();
    failed(tool.get(S, "k"), "malformed");
    std::fs::write(fakes.join("resp"), vec![b'x'; 70 * 1024]).unwrap();
    failed(tool.get(S, "k"), "too large");
    std::fs::write(fakes.join("resp"), b"").unwrap();
    failed(tool.get(S, "k"), "malformed");
    // Purge (op 5) answers the count in decimal.
    answer(&fakes, SecretStatus::Ok, "3");
    assert_eq!(tool.purge(S), Ok(3));
    assert_eq!(
        requests(&fakes).last(),
        Some(&SecretRequest::Purge { service: S.into() })
    );
    answer(&fakes, SecretStatus::Ok, "three");
    failed(tool.purge(S), "count");
    answer(&fakes, SecretStatus::Locked, "");
    assert!(matches!(tool.purge(S), Err(KeychainError::Locked(_))));
    // Caps are checked before anything runs.
    let before = requests(&fakes).len();
    assert!(matches!(
        tool.set(S, "k", &"v".repeat(64 * 1024 + 1)),
        Err(KeychainError::Invalid(_))
    ));
    assert_eq!(requests(&fakes).len(), before);
    // A missing tool, and one that hangs.
    let missing = ToolStore::new(&fakes.join("nope"));
    assert!(matches!(
        missing.get(S, "k"),
        Err(KeychainError::Unavailable(_))
    ));
    std::fs::write(fakes.join("sleep"), b"").unwrap();
    let slow = ToolStore::new(&fake_tool(&fakes)).with_timeout(Duration::from_millis(300));
    assert!(matches!(
        slow.get(S, "k"),
        Err(KeychainError::Unavailable(_))
    ));
}

// ----------------------------------------------------------------- chain

#[test]
fn chain_order_and_fall_through() {
    let _g = serial();
    let t = Tmp::new("chain");
    let fakes = t.fakes();
    let state = t.state();
    let tool_bin = fake_tool(&fakes);
    let creds_dir = t.0.join("creds");
    std::fs::create_dir_all(&creds_dir).unwrap();
    let old_creds = fake_creds(&creds_dir, "systemd 255\n");

    // The order is the chain's whatever order the parts are given in.
    let chain = HeadlessChain::empty()
        .with_file(FileStore::new(&state))
        .with_systemd_creds(SystemdCreds::with_binary(Some(old_creds.clone()), &state))
        .with_tool(ToolStore::new(&tool_bin));
    assert_eq!(
        chain.backends(),
        [Backend::SecretService, Backend::SystemdCreds, Backend::File]
    );

    // No Secret Service, systemd too old: the file store, reported.
    answer(&fakes, SecretStatus::Unavailable, "no secret service");
    assert_eq!(chain.active(), Ok(Backend::File));
    assert_eq!(
        chain.active().unwrap().warning(),
        Some("secrets stored unencrypted on disk")
    );
    chain.set(S, "k", "in a file").unwrap();
    assert_eq!(chain.get(S, "k"), Ok(Some("in a file".into())));
    assert_eq!(
        FileStore::new(&state).get(S, "k"),
        Ok(Some("in a file".into()))
    );

    // The Secret Service answers: values go there and the plaintext copy
    // is removed.
    answer(&fakes, SecretStatus::Ok, "");
    assert_eq!(chain.active(), Ok(Backend::SecretService));
    chain.set(S, "k", "in the keyring").unwrap();
    assert_eq!(FileStore::new(&state).get(S, "k"), Ok(None));
    let last = requests(&fakes);
    assert!(last.contains(&SecretRequest::Set {
        service: S.into(),
        name: "k".into(),
        value: "in the keyring".into()
    }));

    // Not found in the keyring: the lower backends are asked.
    FileStore::new(&state).set(S, "only-file", "lower").unwrap();
    answer(&fakes, SecretStatus::NotFound, "");
    assert_eq!(chain.get(S, "only-file"), Ok(Some("lower".into())));
    assert_eq!(chain.get(S, "nowhere"), Ok(None));

    // The keyring failing (not unavailable) is never passed over: nothing
    // is read from or written to a weaker backend.
    answer(&fakes, SecretStatus::Failed, "keyring error");
    assert_eq!(
        chain.set(S, "new", "v"),
        Err(KeychainError::Failed("keyring error".into()))
    );
    assert_eq!(FileStore::new(&state).get(S, "new"), Ok(None));
    assert!(matches!(
        chain.get(S, "only-file"),
        Err(KeychainError::Failed(_))
    ));
    assert!(matches!(chain.active(), Err(KeychainError::Failed(_))));

    // A locked keyring (I1 B2) is not passed over either: a daemon started
    // before the unlock must not create a secret in a weaker backend that
    // the keyring would shadow afterwards. `active` names the keyring.
    answer(
        &fakes,
        SecretStatus::Locked,
        "the default collection is locked",
    );
    assert_eq!(chain.active(), Ok(Backend::SecretService));
    assert!(matches!(
        chain.set(S, "identity", "v"),
        Err(KeychainError::Locked(_))
    ));
    assert_eq!(FileStore::new(&state).get(S, "identity"), Ok(None));
    assert!(matches!(
        chain.get(S, "only-file"),
        Err(KeychainError::Locked(_))
    ));
    assert!(matches!(
        chain.get(S, "identity"),
        Err(KeychainError::Locked(_))
    ));

    // An unsafe secrets directory is an error, not a reason to move on.
    answer(&fakes, SecretStatus::Unavailable, "no bus");
    let dir = state.join("secrets");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    failed(chain.set(S, "k", "v"), "0700");
    failed(chain.active(), "0700");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Delete and purge reach every backend they can.
    FileStore::new(&state).set(S, "d", "1").unwrap();
    chain.delete(S, "d").unwrap();
    assert_eq!(FileStore::new(&state).get(S, "d"), Ok(None));
    FileStore::new(&state).set(T, "p", "1").unwrap();
    assert_eq!(chain.purge(T), Ok(1));
}

#[test]
fn chain_prefers_systemd_creds_over_files() {
    let _g = serial();
    let t = Tmp::new("chain-creds");
    let state = t.state();
    let creds_dir = t.0.join("creds");
    std::fs::create_dir_all(&creds_dir).unwrap();
    let bin = fake_creds(&creds_dir, "systemd 257 (257.1)\n");
    FileStore::new(&state).set(S, "k", "old plaintext").unwrap();
    let chain = HeadlessChain::empty()
        .with_systemd_creds(SystemdCreds::with_binary(Some(bin), &state))
        .with_file(FileStore::new(&state));
    assert_eq!(chain.active(), Ok(Backend::SystemdCreds));
    assert_eq!(Backend::SystemdCreds.warning(), None);
    // An older plaintext copy is still found ...
    assert_eq!(chain.get(S, "k"), Ok(Some("old plaintext".into())));
    // ... and a new value replaces it with a credential.
    chain.set(S, "k", "sealed").unwrap();
    assert_eq!(chain.get(S, "k"), Ok(Some("sealed".into())));
    assert_eq!(FileStore::new(&state).get(S, "k"), Ok(None));
    assert!(state.join("secrets").join(format!("{S}~k.cred")).exists());
}

#[test]
fn an_empty_chain_is_unavailable() {
    let chain = HeadlessChain::empty();
    assert!(matches!(
        chain.get(S, "k"),
        Err(KeychainError::Unavailable(_))
    ));
    assert!(matches!(
        chain.set(S, "k", "v"),
        Err(KeychainError::Unavailable(_))
    ));
    assert!(matches!(chain.active(), Err(KeychainError::Unavailable(_))));
    assert!(matches!(
        chain.get("a/b", "k"),
        Err(KeychainError::Invalid(_))
    ));
}
