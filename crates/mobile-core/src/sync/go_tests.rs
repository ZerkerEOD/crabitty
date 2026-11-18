//! Theme sync against the real Go sync server (the services repository's
//! `cmd/sync`) on 127.0.0.1 with a private data directory and the `none`
//! authorizer: a desktop uploads themes and invites, the phone joins by
//! URI and reads, only with `GET`s. Skipped, with a message, when the
//! services checkout or a Go toolchain is missing; with both, a build
//! failure fails the test (as the sync crate's conformance suite does).
//! The build runs with `GOPROXY=off`; nothing leaves this machine.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hermitty_relay_client::Exchange;

use super::tests::{ABYSSAL, CONFIG, Desk, Phone, TIDEPOOL};

#[allow(dead_code)]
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
            let _ = writeln!(f, "mobile-core sync {test}\t{why}");
        }
    }
}

fn binary() -> Result<PathBuf, String> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let Some(repo) = services_repo() else {
        return Err(format!(
            "the services checkout was not found (set {}_SERVICES_REPO to run theme sync against the Go server)",
            hermitty_brand::ENV_PREFIX
        ));
    };
    if Command::new("go").arg("version").output().is_err() {
        return Err("no Go toolchain on PATH".into());
    }
    let r = BUILT.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("msync-go-{}", std::process::id()));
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

struct GoSync {
    child: Child,
    dir: PathBuf,
    addr: String,
}

impl Drop for GoSync {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start(test: &str) -> Option<GoSync> {
    let bin = match binary() {
        Ok(b) => b,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let dir = std::env::temp_dir().join(format!(
        "msync-go-run-{}-{}",
        std::process::id(),
        hermitty_relay_client::encoding::hex_encode(&hermitty_crypto::random::<4>().unwrap())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&hermitty_crypto::random::<32>().unwrap());
    let key_path = dir.join("grant.pem");
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&key_path)
            .unwrap();
        f.write_all(
            format!(
                "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                std_b64(&der)
            )
            .as_bytes(),
        )
        .unwrap();
    }
    let ready = dir.join("ready");
    let log = dir.join("server.log");
    let child = Command::new(&bin)
        .arg("serve")
        .args([
            "--listen",
            "127.0.0.1:0",
            "--rate",
            "0",
            "--authorizer",
            "none",
        ])
        .arg("--grant-key")
        .arg(&key_path)
        .arg("--data")
        .arg(dir.join("data"))
        .arg("--ready-file")
        .arg(&ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let mut g = GoSync {
        child,
        dir,
        addr: String::new(),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(t) = std::fs::read_to_string(&ready)
            && let Some(a) = t.lines().next()
            && !a.trim().is_empty()
        {
            g.addr = a.trim().to_owned();
            return Some(g);
        }
        if let Ok(Some(st)) = g.child.try_wait() {
            panic!(
                "the Go sync server exited ({st}): {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
        assert!(
            Instant::now() < deadline,
            "the Go sync server did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_phone_joins_and_reads_themes_from_the_go_server() {
    let Some(g) = start("phone_reads_go") else {
        return;
    };
    let ex: Arc<dyn Exchange> = Arc::new(http::Http {
        addr: g.addr.clone(),
    });
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let clock = Arc::new(hermitty_relay_client::ManualClock::new(now));
    let desk = Desk::new(Arc::clone(&ex), &format!("http://{}", g.addr), clock);
    desk.put("theme:tidepool.toml", 0, TIDEPOOL.as_bytes());
    desk.put("theme:abyssal.toml", 0, ABYSSAL.as_bytes());
    desk.put("config", 0, CONFIG.as_bytes());
    let phone = Phone::new(now, ex);
    let info = phone.join(&desk.invite(now)).unwrap();
    assert!(info.joined);
    assert_eq!((info.themes, info.error), (2, None));
    assert_eq!(phone.theme("tidepool.toml").as_deref(), Some(TIDEPOOL));
    assert_eq!(phone.module().theme.as_deref(), Some("tidepool"));
    desk.put("theme:tidepool.toml", 1, ABYSSAL.as_bytes());
    desk.delete("theme:abyssal.toml", 1);
    phone.clock.advance(Duration::from_secs(1));
    let info = phone.now().unwrap();
    assert_eq!(info.themes, 1);
    assert_eq!(phone.theme("tidepool.toml").as_deref(), Some(ABYSSAL));
    assert_eq!(phone.theme("abyssal.toml"), None);
}
