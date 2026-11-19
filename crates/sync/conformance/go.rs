//! The Go sync server (the services repository's `cmd/sync`), built
//! offline once per test process and run on 127.0.0.1 with a private data
//! directory; stopped and removed on drop.
//!
//! The services checkout is found as the other cross-checks find it
//! (`crates/grant/tests/go_checks_ours.rs`): `<ENV_PREFIX>_SERVICES_REPO`,
//! else a `<DIR_NAME>-services` directory beside an ancestor of this crate.
//! Without it, or without a Go toolchain, the caller skips with a message;
//! with both, a build or start failure fails the test (on the CI runner the
//! checkout is always present: a skip there would hide a broken server).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crabitty_grant::testing::TestGrantKey;

/// Why the Go server is not available.
pub enum Absent {
    /// No services checkout or no Go toolchain: skip.
    Skip(String),
}

pub fn services_repo() -> Option<PathBuf> {
    let var = format!("{}_SERVICES_REPO", crabitty_brand::ENV_PREFIX);
    let ok = |p: &Path| p.join("go.mod").is_file() && p.join("cmd").join("sync").is_dir();
    if let Some(repo) = std::env::var_os(&var) {
        return Some(PathBuf::from(repo)).filter(|p| ok(p));
    }
    let dir = format!("{}-services", crabitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir))
        .find(|p| ok(p))
}

fn go_env(cmd: &mut Command) -> &mut Command {
    cmd.env("GOPROXY", "off")
        .env("GOFLAGS", "")
        .env("GOTOOLCHAIN", "local")
        .env("CGO_ENABLED", "0")
}

/// The server binary, built once per process.
fn binary() -> Result<PathBuf, Absent> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let Some(repo) = services_repo() else {
        return Err(Absent::Skip(format!(
            "the services checkout was not found next to this one \
             (set {}_SERVICES_REPO to run the conformance suite against the Go server)",
            crabitty_brand::ENV_PREFIX
        )));
    };
    if Command::new("go").arg("version").output().is_err() {
        return Err(Absent::Skip("no Go toolchain on PATH".into()));
    }
    let r = BUILT.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("sync-go");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(
            "{}.{}",
            crabitty_brand::SYNC_BINARY_NAME,
            std::process::id()
        ));
        let out = go_env(
            Command::new("go")
                .args(["build", "-trimpath", "-o"])
                .arg(&tmp)
                .arg("./cmd/sync")
                .current_dir(&repo),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
        if !out.status.success() || !tmp.is_file() {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "the Go sync server did not build offline: {}",
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join(" | ")
            ));
        }
        let fin = dir.join(crabitty_brand::SYNC_BINARY_NAME);
        std::fs::rename(&tmp, &fin).map_err(|e| e.to_string())?;
        Ok(fin)
    });
    match r {
        Ok(p) => Ok(p.clone()),
        Err(e) => panic!("{e}"),
    }
}

/// A running Go sync server.
pub struct GoSync {
    child: Child,
    dir: PathBuf,
    /// `127.0.0.1:port`.
    pub addr: String,
    /// The seed of the grant key it verifies with (`static`), or `None`
    /// (`none`).
    grant_seed: Option<[u8; 32]>,
}

fn private_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sync-go-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.recursive(true).create(&d).unwrap();
    d
}

fn write_private(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    o.open(path).unwrap().write_all(bytes).unwrap();
}

/// PEM of an Ed25519 PKCS#8 v1 private key (RFC 8410) from its seed.
fn ed25519_pem(seed: &[u8; 32]) -> String {
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(seed);
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        std_b64(&der)
    )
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

impl GoSync {
    /// Starts a server: `static` with a fresh grant key (grants minted by
    /// the test verify) when `grants`, else `none`.
    pub fn start(grants: bool) -> Result<Self, Absent> {
        let bin = binary()?;
        let dir = private_dir();
        let seed: [u8; 32] = crabitty_crypto::random().unwrap();
        let key_path = dir.join("grant.pem");
        write_private(&key_path, ed25519_pem(&seed).as_bytes());
        let ready = dir.join("ready");
        let log = std::fs::File::create(dir.join("server.log")).unwrap();
        let mut cmd = Command::new(&bin);
        cmd.arg("serve")
            .args(["--listen", "127.0.0.1:0", "--rate", "0"])
            .arg("--grant-key")
            .arg(&key_path)
            .arg("--data")
            .arg(dir.join("data"))
            .arg("--ready-file")
            .arg(&ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        if grants {
            // One operator credential nobody uses: the test mints grants
            // with the grant key itself.
            let creds = dir.join("credentials");
            let h = crabitty_crypto::sha256(&crabitty_crypto::random::<32>().unwrap());
            let line: String = h.iter().map(|b| format!("{b:02x}")).collect();
            write_private(&creds, format!("{line} conformance\n").as_bytes());
            cmd.args(["--authorizer", "static", "--credentials"])
                .arg(&creds);
        } else {
            cmd.args(["--authorizer", "none"]);
        }
        let child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("starting the Go sync server: {e}"));
        let mut s = Self {
            child,
            dir,
            addr: String::new(),
            grant_seed: grants.then_some(seed),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(t) = std::fs::read_to_string(&ready)
                && let Some(a) = t.lines().next()
            {
                s.addr = a.trim().to_owned();
                break;
            }
            if let Ok(Some(st)) = s.child.try_wait() {
                panic!("the Go sync server exited ({st}): {}", s.log_tail());
            }
            assert!(
                Instant::now() < deadline,
                "the Go sync server did not start: {}",
                s.log_tail()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(s)
    }

    /// The grant key it verifies with (`static`), or `None` (`none`).
    pub fn grant_key(&self) -> Option<TestGrantKey> {
        self.grant_seed.as_ref().map(TestGrantKey::from_seed)
    }

    /// The last lines of the server's log (for failure messages).
    pub fn log_tail(&self) -> String {
        let t = std::fs::read_to_string(self.dir.join("server.log")).unwrap_or_default();
        let lines: Vec<&str> = t.lines().collect();
        lines[lines.len().saturating_sub(10)..].join("\n")
    }
}

impl Drop for GoSync {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
