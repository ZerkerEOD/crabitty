//! Cross-repository check (plugins spec 10.3, 10.4, 14.6): a package made
//! by this repository's tool (`pack`, then `sign` with a throwaway key) is
//! accepted by the Go `registry build` of the sibling services repository
//! (`<binary name>-services`) checkout; the tree it writes is installed by this tool with `install ID`
//! over the `file://` transport, and the same tree served by `registry
//! serve` on 127.0.0.1 is read by the registry client over loopback HTTP
//! (index verified, archive downloaded and checked against the signed
//! index, then staged by the real installer, which reads the gzip archive
//! and checks the publisher's signature). Together this shows that the two
//! gzip writers and readers, the two index writers and readers and the two
//! minisign implementations agree.
//!
//! The tool binary allows plain HTTP to nobody (`PlainHttp::Never` in
//! `registry_transport`), so `install ID` over `http://127.0.0.1` is
//! refused by the binary; the HTTP half uses the client library with its
//! loopback-only plain-HTTP option instead.
//!
//! Skipped, with a message, when `go` or the services checkout
//! (`$<ENV_PREFIX>_SERVICES_REPO`, else a `<binary name>-services` directory beside
//! one of this checkout's ancestors) is missing, or when the Go module
//! cache cannot build the registry offline. Builds `registry` into the
//! test's temporary directory; writes nothing to the services checkout.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn tool() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target dir")
        .join(hermitty_brand::PLUGIN_TOOL_BINARY_NAME)
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn services_env() -> String {
    format!("{}_SERVICES_REPO", hermitty_brand::ENV_PREFIX)
}

fn services() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(services_env()) {
        return Some(PathBuf::from(p));
    }
    let root = std::fs::canonicalize(repo()).ok()?;
    let name = format!("{}-services", hermitty_brand::BINARY_NAME);
    root.ancestors()
        .map(|a| a.join(&name))
        .find(|p| p.join("go.mod").is_file() && p.join("cmd/registry").is_dir())
}

fn have_go() -> bool {
    Command::new("go")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn ok(o: Output, what: &str) -> String {
    assert!(
        o.status.success(),
        "{what}:\n{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = hermitty_plugin_package::fsutil::remove_tree(&self.0);
    }
}

impl Root {
    fn tool(&self, args: &[&str]) -> Output {
        let r = &self.0;
        Command::new(tool())
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env(
                format!("{}_CONFIG", hermitty_brand::ENV_PREFIX),
                r.join("config/config.toml"),
            )
            .env("HOME", r.join("home"))
            .env("XDG_DATA_HOME", r.join("data"))
            .env("XDG_STATE_HOME", r.join("state"))
            .env("XDG_CACHE_HOME", r.join("cache"))
            .env("XDG_CONFIG_HOME", r.join("config"))
            .env("XDG_CONFIG_DIRS", r.join("sys"))
            .output()
            .unwrap()
    }
}

/// The public key line of a minisign `.pub` file (its second line).
fn pub_key(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .find(|l| l.starts_with("RW"))
        .expect("a minisign public key")
        .to_owned()
}

#[test]
fn go_registry_accepts_our_package_and_we_install_from_its_tree() {
    if !have_go() {
        eprintln!("SKIPPED: go is not installed");
        return;
    }
    let Some(svc) = services() else {
        eprintln!(
            "SKIPPED: no services repository checkout found (set {})",
            services_env()
        );
        return;
    };
    assert!(tool().is_file(), "build the workspace binaries first");
    let r = Root(std::env::temp_dir().join(format!("go-registry-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&r.0);
    for d in [
        "config",
        "state",
        "cache",
        "home",
        "data",
        "sys",
        "src/index",
        "src/packages",
        "pkg",
    ] {
        std::fs::create_dir_all(r.0.join(d)).unwrap();
    }
    let keys = r.0.join("keys");
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&keys)
            .unwrap();
    }

    // The Go registry tool, built into this test's directory (Go cache
    // and module cache only; no network).
    let registry = r.0.join("registry");
    let built = Command::new("go")
        .args(["build", "-o"])
        .arg(&registry)
        .arg("./cmd/registry")
        .current_dir(&svc)
        .env("GOPROXY", "off")
        .env("GOFLAGS", "-mod=mod")
        .env("GOTOOLCHAIN", "local")
        .output()
        .unwrap();
    if !built.status.success() {
        eprintln!(
            "SKIPPED: the registry does not build offline here: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        return;
    }
    let run = |args: &[&str]| -> Output {
        Command::new(&registry)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap()
    };
    for k in ["registry", "publisher"] {
        ok(
            run(&["keygen", "--out", &keys.join(k).display().to_string()]),
            "registry keygen",
        );
    }

    // Our package: the SDK template, packed and signed by our tool with
    // the publisher key the Go tool generated.
    let src = r.0.join("pkg");
    std::fs::copy(
        repo().join("sdk/rust/template/plugin.toml"),
        src.join("plugin.toml"),
    )
    .unwrap();
    std::fs::copy(
        repo().join("crates/plugin-testkit/fixtures/hello.wasm"),
        src.join("hello_plugin.wasm"),
    )
    .unwrap();
    let ext = hermitty_brand::PLUGIN_PACKAGE_EXTENSION;
    let pkg =
        r.0.join(format!("src/packages/dev.example.hello-0.1.0.{ext}"));
    ok(
        r.tool(&[
            "pack",
            &src.display().to_string(),
            &pkg.display().to_string(),
        ]),
        "pack",
    );
    ok(
        r.tool(&[
            "sign",
            &pkg.display().to_string(),
            "--key",
            &keys.join("publisher.key").display().to_string(),
        ]),
        "sign",
    );
    let sig = PathBuf::from(format!("{}.minisig", pkg.display()));
    assert!(
        sig.is_file(),
        "sign writes the signature beside the package"
    );
    let publisher = pub_key(&keys.join("publisher.pub"));
    std::fs::write(
        r.0.join("src/index/dev.example.hello.toml"),
        format!("publisher = \"Example\"\nkeys = [\"{publisher}\"]\n"),
    )
    .unwrap();

    // The Go tool checks our archive, manifest and signature and writes
    // the signed index.
    let site = r.0.join("site");
    let out = ok(
        run(&[
            "build",
            "--source",
            &r.0.join("src").display().to_string(),
            "--out",
            &site.display().to_string(),
            "--key",
            &keys.join("registry.key").display().to_string(),
        ]),
        "registry build",
    );
    eprintln!("registry build: {out}");
    assert!(site.join("v1/index.json").is_file());
    let registry_pub = pub_key(&keys.join("registry.pub"));

    // 1. file://: our tool installs by id from the Go-built tree.
    std::fs::write(
        r.0.join("config/config.toml"),
        format!("[plugins]\nregistry_url = \"file://{}\"\n", site.display()),
    )
    .unwrap();
    ok(r.tool(&["registry", "key", &registry_pub]), "registry key");
    let out = ok(
        r.tool(&["install", "dev.example.hello", "--yes"]),
        "install",
    );
    assert!(out.contains("installed dev.example.hello 0.1.0"), "{out}");
    assert!(
        out.contains("trust: signed"),
        "the publisher signature verified: {out}"
    );

    // 2. HTTP on 127.0.0.1: `registry serve` and the client library.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port();
    let mut server = Command::new(&registry)
        .args([
            "serve",
            "--root",
            &site.display().to_string(),
            "--listen",
            &format!("127.0.0.1:{port}"),
        ])
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let t = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        if let Ok(Some(st)) = server.try_wait() {
            panic!("registry serve exited: {st}");
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "serve did not listen"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _server = Kill(server);
    use hermitty_plugin_registry::http::{HttpOptions, HttpsTransport, PlainHttp};
    let transport = HttpsTransport::new(HttpOptions {
        plain_http: PlainHttp::LoopbackOnly,
        ..HttpOptions::default()
    });
    let mut client = hermitty_plugin_registry::client::Client::new(
        &format!("http://127.0.0.1:{port}"),
        transport,
        None,
    )
    .unwrap();
    client.pin_key(&registry_pub).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let refreshed = client.refresh(now).expect("the Go-signed index verifies");
    let api = semver::Version::parse(hermitty_plugin_api::API_VERSION).unwrap();
    let (plugin, release) = refreshed
        .index
        .resolve("dev.example.hello", None, &api)
        .unwrap();
    let layout = hermitty_plugin_package::store::Layout {
        data: r.0.join("http/data"),
        state: r.0.join("http/state"),
        cache: r.0.join("http/cache"),
        config: r.0.join("http/config"),
        bundled: None,
    };
    let mut installer = hermitty_plugin_package::installer::FsInstaller::open(layout).unwrap();
    // The release's publisher key from the Go-built index is the candidate
    // key, as the tool's install uses it.
    installer.set_extra_keys(release.key.iter().cloned().collect());
    let (staged, downloaded) = client
        .stage(&installer, &refreshed.index, plugin, release)
        .expect("downloaded over HTTP, checked against the index, staged");
    assert_eq!(staged.manifest.id.as_str(), "dev.example.hello");
    assert!(staged.verified.is_some(), "publisher signature checked");
    assert_eq!(downloaded.archive, std::fs::read(&pkg).unwrap());
}
