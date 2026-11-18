//! The sync agent against the real Go sync server (the services
//! repository's `cmd/sync`) on 127.0.0.1 with a private data directory:
//! two desktops join through the mailbox and converge under the `none`
//! authorizer, and under `static` an expired grant is renewed after the
//! server's `401`. Skipped, with a message, when the services checkout or
//! a Go toolchain is missing; with both, a build failure fails the test
//! (as the sync crate's conformance suite does). Nothing leaves this
//! machine: the build runs with `GOPROXY=off` and the server listens on
//! loopback.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hermitty_crypto::Identity;
use hermitty_grant::testing::{Claims, TestGrantKey};
use hermitty_grant::{Grant, Service};
use hermitty_relay_client::ManualClock;

use super::tests::{Opts, TempDir, desk};
use super::{Renewal, SyncGrants};

#[path = "../../../sync/conformance/http.rs"]
mod http;

fn services_repo() -> Option<PathBuf> {
    let var = format!("{}_SERVICES_REPO", hermitty_brand::ENV_PREFIX);
    let ok = |p: &Path| p.join("go.mod").is_file() && p.join("cmd").join("sync").is_dir();
    if let Some(repo) = std::env::var_os(&var) {
        return Some(PathBuf::from(repo)).filter(|p| ok(p));
    }
    let dir = format!("{}-services", hermitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir))
        .find(|p| ok(p))
}

/// Says why a test did not run, where the gate lists skipped tests.
fn skip(test: &str, why: &str) {
    eprintln!("skipping: {why}");
    let var = format!("{}_TEST_SKIP_LOG", hermitty_brand::ENV_PREFIX);
    if let Some(p) = std::env::var_os(var) {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(p)
        {
            let _ = writeln!(f, "sessiond sync {test}\t{why}");
        }
    }
}

/// The server binary, built once per process; `Err(why)` to skip.
fn binary() -> Result<PathBuf, String> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let Some(repo) = services_repo() else {
        return Err(format!(
            "the services checkout was not found (set {}_SERVICES_REPO to run the sync agent against the Go server)",
            hermitty_brand::ENV_PREFIX
        ));
    };
    if Command::new("go").arg("version").output().is_err() {
        return Err("no Go toolchain on PATH".into());
    }
    let r = BUILT.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("syncd-go-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let bin = dir.join(hermitty_brand::SYNC_BINARY_NAME);
        let out = Command::new("go")
            .args(["build", "-trimpath", "-o"])
            .arg(&bin)
            .arg("./cmd/sync")
            .current_dir(&repo)
            .env("GOPROXY", "off")
            .env("GOFLAGS", "")
            .env("GOTOOLCHAIN", "local")
            .env("CGO_ENABLED", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() || !bin.is_file() {
            return Err(format!(
                "the Go sync server did not build offline: {}",
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join(" | ")
            ));
        }
        Ok(bin)
    });
    match r {
        Ok(p) => Ok(p.clone()),
        // Checkout and toolchain are there: a broken build is a failure.
        Err(e) => panic!("{e}"),
    }
}

fn std_b64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in b.chunks(3) {
        let n = u32::from(c[0]) << 16
            | u32::from(*c.get(1).unwrap_or(&0)) << 8
            | u32::from(*c.get(2).unwrap_or(&0));
        for (i, sh) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= c.len() {
                s.push(char::from(A[(n >> sh & 63) as usize]));
            } else {
                s.push('=');
            }
        }
    }
    s
}

fn write_private(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true).mode(0o600);
    o.open(path).unwrap().write_all(bytes).unwrap();
}

struct GoSync {
    child: Child,
    _dir: TempDir,
    addr: String,
    log: PathBuf,
}

impl Drop for GoSync {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl GoSync {
    fn log_tail(&self) -> String {
        let t = std::fs::read_to_string(&self.log).unwrap_or_default();
        let lines: Vec<&str> = t.lines().collect();
        lines[lines.len().saturating_sub(10)..].join("\n")
    }
}

/// Starts the server (`static` when `seed` is given, else `none`).
fn start(test: &str, seed: Option<[u8; 32]>) -> Option<GoSync> {
    let bin = match binary() {
        Ok(b) => b,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let dir = TempDir::new("go-sync");
    let key_seed = seed.unwrap_or_else(|| hermitty_crypto::random().unwrap());
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&key_seed);
    let key_path = dir.0.join("grant.pem");
    write_private(
        &key_path,
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            std_b64(&der)
        )
        .as_bytes(),
    );
    let ready = dir.0.join("ready");
    let log = dir.0.join("server.log");
    let mut cmd = Command::new(&bin);
    cmd.arg("serve")
        .args(["--listen", "127.0.0.1:0", "--rate", "0"])
        .arg("--grant-key")
        .arg(&key_path)
        .arg("--data")
        .arg(dir.0.join("data"))
        .arg("--ready-file")
        .arg(&ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap());
    if seed.is_some() {
        let creds = dir.0.join("credentials");
        let h = hermitty_crypto::sha256(&hermitty_crypto::random::<32>().unwrap());
        let line: String = h.iter().map(|b| format!("{b:02x}")).collect();
        write_private(&creds, format!("{line} syncd\n").as_bytes());
        cmd.args(["--authorizer", "static", "--credentials"])
            .arg(&creds);
    } else {
        cmd.args(["--authorizer", "none"]);
    }
    let child = cmd.spawn().unwrap();
    let mut g = GoSync {
        child,
        _dir: dir,
        addr: String::new(),
        log,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(t) = std::fs::read_to_string(&ready)
            && let Some(a) = t.lines().next()
            && !a.trim().is_empty()
        {
            g.addr = a.trim().to_owned();
            break;
        }
        if let Ok(Some(st)) = g.child.try_wait() {
            panic!("the Go sync server exited ({st}): {}", g.log_tail());
        }
        assert!(
            Instant::now() < deadline,
            "the Go sync server did not start: {}",
            g.log_tail()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(g)
}

fn real_clock() -> Arc<ManualClock> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    Arc::new(ManualClock::new(u64::try_from(now).unwrap()))
}

#[test]
fn two_desktops_converge_through_the_go_server() {
    let Some(g) = start("two_desktops_go", None) else {
        return;
    };
    let ex: Arc<dyn hermitty_relay_client::Exchange> = Arc::new(http::Http {
        addr: g.addr.clone(),
    });
    let url = format!("http://{}", g.addr);
    let clock = real_clock();
    let mk = |tag: &str| {
        desk(
            Opts {
                exchange: Arc::clone(&ex),
                clock: clock.clone(),
                grants: None,
                key: None,
                dir: None,
                url: url.clone(),
            },
            tag,
        )
    };
    let a = mk("a");
    let b = mk("b");
    std::fs::create_dir_all(a.theme("x").parent().unwrap()).unwrap();
    std::fs::write(a.theme("go.toml"), "# canary-go-theme\n").unwrap();
    let text = std::fs::read_to_string(a.config()).unwrap();
    std::fs::write(a.config(), format!("{text}\n[notify]\nlog_text = true\n")).unwrap();
    a.svc
        .round()
        .unwrap_or_else(|e| panic!("{e}: {}", g.log_tail()));
    let uri = a.svc.invite().unwrap();
    b.svc.join(&uri).unwrap();
    b.svc.round().unwrap();
    assert!(
        std::fs::read_to_string(b.config())
            .unwrap()
            .contains("log_text = true")
    );
    assert!(b.theme("go.toml").exists());
    // A simultaneous edit: a conflict copy on the later device.
    let bt = std::fs::read_to_string(b.config()).unwrap();
    std::fs::write(
        b.config(),
        bt.replace("log_text = true", "log_text = false"),
    )
    .unwrap();
    let at = std::fs::read_to_string(a.config()).unwrap();
    std::fs::write(a.config(), format!("{at}default_rules = false\n")).unwrap();
    b.svc.round().unwrap();
    let r = a.svc.round().unwrap();
    assert_eq!(r.conflicts, 1, "{r:?}");
    assert!(
        std::fs::read_to_string(a.config())
            .unwrap()
            .contains("log_text = false")
    );
    // Rotation, then B re-joins.
    a.svc.rotate().unwrap();
    let uri = a.svc.invite().unwrap();
    b.svc.join(&uri).unwrap();
    b.svc.round().unwrap();
    assert_eq!(b.svc.status().epoch, Some(2));
    // The server's files hold no canary (spec 23.5 exit test 9's check,
    // here for the agent's own blobs).
    let mut stack = vec![g._dir.0.join("data")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let bytes = std::fs::read(&p).unwrap();
                for needle in [&b"canary-go-theme"[..], b"theme:go.toml", b"log_text"] {
                    assert!(
                        !bytes.windows(needle.len()).any(|w| w == needle),
                        "{} holds a plaintext",
                        p.display()
                    );
                }
            }
        }
    }
}

struct GoGrants {
    key: TestGrantKey,
    sub: hermitty_crypto::KeyId,
    current: Mutex<Option<Grant>>,
    renewals: AtomicUsize,
}

impl GoGrants {
    fn mint(&self, valid: bool) -> Grant {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let (iat, exp) = if valid {
            (now - 10, now + 3600)
        } else {
            (now - 7200, now - 3600)
        };
        Grant::parse(&self.key.sign(&Claims {
            svc: Service::Sync,
            sub: self.sub,
            acct: [0x33; 16],
            iat,
            exp,
            lim: std::collections::BTreeMap::new(),
        }))
        .unwrap()
    }
}

impl SyncGrants for GoGrants {
    fn current(&self) -> Option<Grant> {
        self.current.lock().unwrap().clone()
    }

    fn renew(&self) -> Renewal {
        self.renewals.fetch_add(1, Ordering::SeqCst);
        let g = self.mint(true);
        *self.current.lock().unwrap() = Some(g.clone());
        Renewal::Renewed(g)
    }
}

#[test]
fn an_expired_grant_is_renewed_after_the_go_servers_401() {
    let seed: [u8; 32] = hermitty_crypto::random().unwrap();
    let Some(g) = start("grant_renewal_go", Some(seed)) else {
        return;
    };
    let ex: Arc<dyn hermitty_relay_client::Exchange> = Arc::new(http::Http {
        addr: g.addr.clone(),
    });
    let key = Arc::new(Identity::generate().unwrap());
    let grants = Arc::new(GoGrants {
        key: TestGrantKey::from_seed(&seed),
        sub: key.key_id(),
        current: Mutex::new(None),
        renewals: AtomicUsize::new(0),
    });
    *grants.current.lock().unwrap() = Some(grants.mint(false));
    let a = desk(
        Opts {
            exchange: ex,
            clock: real_clock(),
            grants: Some(grants.clone()),
            key: Some(key),
            dir: None,
            url: format!("http://{}", g.addr),
        },
        "a",
    );
    a.svc
        .round()
        .unwrap_or_else(|e| panic!("{e}: {}", g.log_tail()));
    assert_eq!(grants.renewals.load(Ordering::SeqCst), 1);
    a.svc.round().unwrap();
    assert_eq!(grants.renewals.load(Ordering::SeqCst), 1);
}
