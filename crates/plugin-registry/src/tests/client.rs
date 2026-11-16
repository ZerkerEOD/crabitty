//! The registry client against honest and hostile registries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use hermitty_plugin_api::{Manifest, PluginId, PluginKind};
use hermitty_plugin_package::store::{InstallError, Installer, Staged};
use sha2::{Digest, Sha256};

use crate::client::{Client, ClientLimits, key_fingerprint};
use crate::file::FileTransport;
use crate::http::{HttpOptions, HttpsTransport};
use crate::index::{IndexedPlugin, RegistryIndex, Release, STALE_AFTER_SECS, trusted_comment};
use crate::store::Store;
use crate::test_support::minisign::TestKey;
use crate::test_support::{Reply, Server, TempDir, TestPki, not_found, ok, redirect};
use crate::transport::{ErrorKind, NoTransport, Transport};
use crate::{RegistryError, Validators};

const NOW: u64 = 1_800_000_000;

/// Panics on any request.
struct Never;

impl Transport for Never {
    fn get(&self, url: &str, _limit: usize) -> Result<Vec<u8>, String> {
        panic!("no request may be made here, but {url} was requested")
    }
    fn fetch(
        &self,
        url: &str,
        _limit: usize,
        _v: &Validators,
    ) -> Result<crate::Fetched, crate::TransportError> {
        panic!("no request may be made here, but {url} was requested")
    }
}

/// Stages an "archive" that is just a manifest, so tests control what the
/// package claims to be without depending on the archive format.
struct ManifestInstaller;

impl Installer for ManifestInstaller {
    fn stage(&self, archive: &[u8], _signature: Option<&str>) -> Result<Staged, InstallError> {
        let manifest = Manifest::parse(archive).map_err(InstallError::Manifest)?;
        Ok(Staged {
            manifest,
            verified: None,
            archive_sha256: Sha256::digest(archive).into(),
            trust: hermitty_plugin_api::TrustLevel::Unsigned,
            archive: hermitty_plugin_package::store::ArchiveBytes(Arc::from(archive)),
            signature: None,
            scan: hermitty_plugin_package::archive::Scan {
                manifest: archive.to_vec(),
                files: Vec::new(),
                dirs: Vec::new(),
                unpacked: 0,
            },
            update: None,
            new_capabilities: Vec::new(),
            confirmed: hermitty_plugin_package::store::Confirmations::default(),
            source: hermitty_plugin_package::lockfile::Source::File(String::new()),
        })
    }
    fn commit(
        &mut self,
        _staged: Staged,
        _granted: &[hermitty_plugin_api::Capability],
    ) -> Result<(), InstallError> {
        Err(InstallError::NotImplemented)
    }
    fn remove(&mut self, _id: &PluginId, _purge: bool) -> Result<(), InstallError> {
        Err(InstallError::NotImplemented)
    }
}

fn manifest(id: &str, version: &str, caps: &[&str]) -> Vec<u8> {
    let caps: Vec<String> = caps.iter().map(|c| format!("{c:?}")).collect();
    format!(
        "manifest = 1\nid = \"{id}\"\nname = \"Test\"\nversion = \"{version}\"\napi = \"1.0.0-draft.1\"\nkind = \"component\"\ncapabilities = [{}]\n\n[entry]\ncomponent = \"p.wasm\"\n",
        caps.join(", ")
    )
    .into_bytes()
}

fn release(version: &str, archive: &[u8], url: &str, caps: &[&str]) -> Release {
    Release {
        version: version.into(),
        api: "1.0.0-draft.1".into(),
        kind: PluginKind::Component,
        capabilities: caps.iter().map(|c| (*c).to_owned()).collect(),
        url: url.into(),
        size: archive.len() as u64,
        sha256: hermitty_plugin_package::hex(&Sha256::digest(archive)),
        key: None,
        yanked: false,
    }
}

fn plugin(id: &str, name: &str, releases: Vec<Release>) -> IndexedPlugin {
    IndexedPlugin {
        id: id.into(),
        name: name.into(),
        description: format!("{name} does things"),
        publisher: "Example".into(),
        releases,
    }
}

fn index_json(
    serial: u64,
    generated: u64,
    hosts: &[String],
    plugins: Vec<IndexedPlugin>,
) -> Vec<u8> {
    serde_json::to_vec_pretty(&RegistryIndex {
        format: 1,
        serial,
        generated,
        artifact_hosts: hosts.to_vec(),
        plugins,
    })
    .unwrap()
}

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// A registry served from a map of paths under `/reg/`.
struct Registry {
    key: TestKey,
    files: Files,
    server: Server,
    pki: TestPki,
}

impl Registry {
    fn start() -> Self {
        let pki = TestPki::new(&["localhost"], true);
        let files: Files = Arc::default();
        let f = Arc::clone(&files);
        let server = Server::start(Some(&pki), move |r| {
            let etag = r.header("if-none-match").map(str::to_owned);
            let files = f.lock().unwrap();
            match files.get(&r.path) {
                Some(b) => {
                    let tag = format!(
                        "\"{}\"",
                        hermitty_plugin_package::hex(&Sha256::digest(b)[..8])
                    );
                    if etag.as_deref() == Some(tag.as_str()) {
                        Reply::Status(304, Vec::new(), Vec::new())
                    } else {
                        Reply::Ok(b.clone(), vec![("ETag".into(), tag)])
                    }
                }
                None => not_found(),
            }
        });
        Self {
            key: TestKey::simple(7),
            files,
            server,
            pki,
        }
    }

    fn put(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .unwrap()
            .insert(format!("/reg/{path}"), bytes.into());
    }

    fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(&format!("/reg/{path}"));
    }

    /// Publishes a signed index.
    fn publish(&self, json: &[u8], serial: u64) {
        self.put("v1/index.json", json.to_vec());
        self.put(
            "v1/index.json.minisig",
            self.key.sign(json, &trusted_comment(serial)),
        );
    }

    fn transport(&self) -> HttpsTransport {
        HttpsTransport::with_test_roots(
            HttpOptions::default(),
            std::slice::from_ref(&self.pki.ca_der),
        )
    }

    fn client(&self, store: &TempDir) -> Client<HttpsTransport> {
        let mut c = Client::new(
            &self.server.url("/reg"),
            self.transport(),
            Some(store_at(store)),
        )
        .unwrap();
        if c.record().key.is_none() {
            c.pin_key(&self.key.public()).unwrap();
        }
        c
    }

    fn hits(&self) -> usize {
        self.server.seen().len()
    }
}

fn store_at(d: &TempDir) -> Store {
    Store {
        state_dir: d.path().join("state/plugins"),
        cache_dir: d.path().join("cache/plugins/registry"),
    }
}

/// An honest registry with two plugins.
fn honest(r: &Registry, serial: u64) -> (Vec<u8>, Vec<u8>) {
    let a1 = manifest("dev.example.hello", "1.0.0", &["ui.notify"]);
    let a2 = manifest(
        "dev.example.hello",
        "1.1.0",
        &["ui.notify", "terminal.info"],
    );
    r.put("a/hello-1.0.0", a1.clone());
    r.put("a/hello-1.1.0", a2.clone());
    let json = index_json(
        serial,
        NOW - 60,
        &[],
        vec![
            plugin(
                "dev.example.hello",
                "Hello",
                vec![
                    release("1.0.0", &a1, "a/hello-1.0.0", &["ui.notify"]),
                    release(
                        "1.1.0",
                        &a2,
                        "a/hello-1.1.0",
                        &["ui.notify", "terminal.info"],
                    ),
                ],
            ),
            plugin(
                "dev.example.other",
                "Other",
                vec![release("0.1.0", &a1, "a/x", &[])],
            ),
        ],
    );
    r.publish(&json, serial);
    (a1, a2)
}

#[test]
fn unconfigured_makes_no_request() {
    let d = TempDir::new("unconfigured");
    let mut c = Client::new("", Never, Some(store_at(&d))).unwrap();
    assert!(matches!(c.refresh(NOW), Err(RegistryError::NotConfigured)));
    assert!(matches!(c.cached(), Err(RegistryError::NotConfigured)));
    assert!(matches!(
        c.refresh_publishers(&["RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3"]),
        Err(RegistryError::NotConfigured)
    ));
    assert!(matches!(c.pin_key("x"), Err(RegistryError::NotConfigured)));
    let idx = RegistryIndex::parse(&index_json(1, 1, &[], vec![]), 0).unwrap();
    let rel = release("1.0.0", b"x", "a/x", &[]);
    assert!(matches!(
        c.download(&idx, &rel),
        Err(RegistryError::NotConfigured)
    ));
    assert!(
        !d.path().join("state").exists(),
        "nothing may be written either"
    );
}

#[test]
fn key_must_be_pinned_before_any_request() {
    let c = Client::new("https://registry.invalid/", Never, None);
    let mut c = c.unwrap();
    assert!(matches!(c.refresh(NOW), Err(RegistryError::KeyNotPinned)));
    assert!(matches!(c.cached(), Err(RegistryError::KeyNotPinned)));
    assert!(matches!(
        c.pin_key("not a key"),
        Err(RegistryError::Config(_))
    ));
}

#[test]
fn bad_registry_urls_are_refused() {
    for bad in [
        "http://registry.example/",
        "ftp://x/",
        "https://u:p@x/",
        "https://x/?q=1",
        "registry.example",
    ] {
        assert!(
            matches!(Client::new(bad, Never, None), Err(RegistryError::Config(_))),
            "{bad}"
        );
    }
}

#[test]
fn happy_path_refresh_search_resolve_download_stage() {
    let r = Registry::start();
    let (_, a2) = honest(&r, 3);
    let d = TempDir::new("happy");
    let mut c = r.client(&d);
    let got = c.refresh(NOW).unwrap();
    assert!(!got.stale && !got.not_modified);
    let idx = got.index;
    assert_eq!(idx.serial, 3);
    assert_eq!(idx.search("hello").len(), 1);
    assert_eq!(idx.search("EXAMPLE things").len(), 2);
    assert!(idx.search("nothing-like-this").is_empty());
    let host = hermitty_plugin_api::version::host_api();
    let (p, rel) = idx.resolve("dev.example.hello", None, &host).unwrap();
    assert_eq!(rel.version, "1.1.0");
    let (staged, dl) = c.stage(&ManifestInstaller, &idx, p, rel).unwrap();
    assert_eq!(staged.manifest.version.to_string(), "1.1.0");
    assert_eq!(dl.archive, a2);
    assert_eq!(dl.signature, None);
    assert!(!dl.from_cache);
    // Second download: from the cache, no request.
    let before = r.hits();
    let dl = c.download(&idx, rel).unwrap();
    assert!(dl.from_cache);
    assert_eq!(r.hits(), before);
    // Offline: a new client with the same store, a transport that refuses.
    let off = Client::new(&r.server.url("/reg"), Never, Some(store_at(&d))).unwrap();
    let cached = off.cached().unwrap().unwrap();
    assert_eq!(cached, idx);
    assert_eq!(off.download(&idx, rel).unwrap().archive, a2);
    assert_eq!(off.record().serial, 3);
}

#[test]
fn conditional_refresh_uses_the_cache() {
    let r = Registry::start();
    honest(&r, 3);
    let d = TempDir::new("cond");
    let mut c = r.client(&d);
    c.refresh(NOW).unwrap();
    let again = c.refresh(NOW + 10).unwrap();
    assert!(again.not_modified);
    assert_eq!(again.index.serial, 3);
    let seen = r.server.seen();
    let last = seen.last().unwrap();
    assert_eq!(last.path, "/reg/v1/index.json");
    assert!(last.header("if-none-match").is_some());
    assert_eq!(c.record().checked, Some(NOW + 10));
}

#[test]
fn wrong_signature_is_refused_and_nothing_is_kept() {
    let r = Registry::start();
    honest(&r, 3);
    // Tampered after signing.
    let mut json = r.files.lock().unwrap()["/reg/v1/index.json"].clone();
    let i = json.iter().position(|b| *b == b'H').unwrap();
    json[i] = b'J';
    r.put("v1/index.json", json);
    let d = TempDir::new("badsig");
    let mut c = r.client(&d);
    let e = c.refresh(NOW).unwrap_err();
    assert!(matches!(e, RegistryError::Verify(_)), "{e}");
    assert_eq!(c.record().serial, 0);
    assert!(c.cached().unwrap().is_none());
    // Signed by another key.
    let (json, other) = (index_json(3, NOW, &[], vec![]), TestKey::simple(9));
    r.put("v1/index.json", json.clone());
    r.put(
        "v1/index.json.minisig",
        other.sign(&json, &trusted_comment(3)),
    );
    assert!(matches!(c.refresh(NOW), Err(RegistryError::Verify(_))));
    // Right key, wrong statement (another serial, or another purpose).
    for comment in [trusted_comment(4), "anything".to_owned()] {
        r.put("v1/index.json.minisig", r.key.sign(&json, &comment));
        assert!(
            matches!(c.refresh(NOW), Err(RegistryError::Verify(_))),
            "{comment}"
        );
    }
    // Garbage signature, missing signature.
    r.put("v1/index.json.minisig", "not a signature");
    assert!(matches!(c.refresh(NOW), Err(RegistryError::Verify(_))));
    r.remove("v1/index.json.minisig");
    assert!(matches!(
        c.refresh(NOW),
        Err(RegistryError::MissingSignature(_))
    ));
    assert_eq!(c.record().serial, 0);
}

#[test]
fn rolled_back_serial_is_refused_and_remembered() {
    let r = Registry::start();
    honest(&r, 5);
    let d = TempDir::new("rollback");
    let mut c = r.client(&d);
    assert_eq!(c.refresh(NOW).unwrap().index.serial, 5);
    honest(&r, 4);
    assert!(matches!(
        c.refresh(NOW),
        Err(RegistryError::Rollback {
            seen: 5,
            offered: 4
        })
    ));
    // Persisted: a new client (and an emptied cache) still refuses.
    std::fs::remove_dir_all(d.path().join("cache")).unwrap();
    let mut c2 = r.client(&d);
    assert!(matches!(
        c2.refresh(NOW),
        Err(RegistryError::Rollback { .. })
    ));
    // The same serial again, and a higher one, are fine.
    honest(&r, 5);
    assert!(c2.refresh(NOW).is_ok());
    honest(&r, 6);
    assert_eq!(c2.refresh(NOW).unwrap().index.serial, 6);
}

#[test]
fn oversized_index_is_refused() {
    let r = Registry::start();
    honest(&r, 1);
    let d = TempDir::new("big");
    let mut c = r.client(&d).with_limits(ClientLimits { max_index: 256 });
    match c.refresh(NOW) {
        Err(RegistryError::Fetch(e)) => assert_eq!(e.kind, ErrorKind::TooLarge),
        other => panic!("{other:?}"),
    }
}

#[test]
fn frozen_index_warns() {
    let r = Registry::start();
    let json = index_json(2, NOW - STALE_AFTER_SECS - 1, &[], vec![]);
    r.publish(&json, 2);
    let d = TempDir::new("stale");
    assert!(r.client(&d).refresh(NOW).unwrap().stale);
}

#[test]
fn index_redirected_to_another_host_is_refused() {
    let r = Registry::start();
    let elsewhere = Server::start(Some(&r.pki), |_| ok("{}"));
    let port = elsewhere.port;
    let pki = TestPki::new(&["localhost"], true);
    let s = Server::start(Some(&pki), move |_| {
        redirect(302, &format!("https://localhost:{port}/reg/v1/index.json"))
    });
    let t = HttpsTransport::with_test_roots(
        HttpOptions::default(),
        &[pki.ca_der.clone(), r.pki.ca_der.clone()],
    );
    let mut c = Client::new(&s.url("/reg"), t, None).unwrap();
    c.pin_key(&r.key.public()).unwrap();
    match c.refresh(NOW) {
        Err(RegistryError::Fetch(e)) => assert_eq!(e.kind, ErrorKind::Refused, "{e}"),
        other => panic!("{other:?}"),
    }
    assert!(elsewhere.seen().is_empty());
}

#[test]
fn archive_hash_and_size_are_checked_before_staging() {
    let r = Registry::start();
    let (a1, _) = honest(&r, 1);
    let d = TempDir::new("hash");
    let mut c = r.client(&d);
    let idx = c.refresh(NOW).unwrap().index;
    let p = idx.plugin("dev.example.hello").unwrap();
    let rel = p.release(&"1.0.0".parse().unwrap()).unwrap();
    // Same size, other bytes.
    let mut evil = a1.clone();
    let last = evil.len() - 2;
    evil[last] ^= 1;
    r.put("a/hello-1.0.0", evil);
    assert!(matches!(
        c.download(&idx, rel),
        Err(RegistryError::HashMismatch)
    ));
    // Shorter (a truncated file served with its own correct length).
    r.put("a/hello-1.0.0", a1[..a1.len() - 5].to_vec());
    assert!(matches!(
        c.download(&idx, rel),
        Err(RegistryError::SizeMismatch { .. })
    ));
    // Longer: the transport stops at the index's size.
    let mut longer = a1.clone();
    longer.extend_from_slice(b"# more\n");
    r.put("a/hello-1.0.0", longer);
    match c.download(&idx, rel) {
        Err(RegistryError::Fetch(e)) => assert_eq!(e.kind, ErrorKind::TooLarge),
        other => panic!("{other:?}"),
    }
    // Nothing bad was cached.
    assert!(!store_at(&d).archive_file(&rel.sha256).exists());
    // The honest archive passes.
    r.put("a/hello-1.0.0", a1.clone());
    assert_eq!(c.download(&idx, rel).unwrap().archive, a1);
}

#[test]
fn truncated_body_and_bad_content_length_on_archives() {
    let pki = TestPki::new(&["localhost"], true);
    let key = TestKey::simple(7);
    let a = manifest("dev.example.hello", "1.0.0", &[]);
    let rel = release("1.0.0", &a, "a/x", &[]);
    let json = index_json(
        1,
        NOW,
        &[],
        vec![plugin("dev.example.hello", "H", vec![rel.clone()])],
    );
    let sig = key.sign(&json, &trusted_comment(1));
    let alen = a.len();
    let s = Server::start(Some(&pki), move |q| match q.path.as_str() {
        "/v1/index.json" => ok(json.clone()),
        "/v1/index.json.minisig" => ok(sig.clone()),
        "/a/x" => {
            let mut r =
                format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {alen}\r\n\r\n")
                    .into_bytes();
            r.extend_from_slice(&a[..alen / 2]);
            Reply::Raw(r)
        }
        _ => Reply::Raw(
            b"HTTP/1.1 200 OK\r\nContent-Length: 12x\r\nConnection: close\r\n\r\nhello".to_vec(),
        ),
    });
    let t =
        HttpsTransport::with_test_roots(HttpOptions::default(), std::slice::from_ref(&pki.ca_der));
    let mut c = Client::new(&s.url("/"), t, None).unwrap();
    c.pin_key(&key.public()).unwrap();
    let idx = c.refresh(NOW).unwrap().index;
    assert!(matches!(
        c.download(&idx, &rel),
        Err(RegistryError::Fetch(_))
    ));
    let mut bad = rel.clone();
    bad.url = "a/y".into();
    assert!(matches!(
        c.download(&idx, &bad),
        Err(RegistryError::Fetch(_))
    ));
}

#[test]
fn manifest_must_match_the_index_entry() {
    let r = Registry::start();
    // The index says dev.example.hello; the archive says otherwise.
    let wrong_id = manifest("dev.example.evil", "1.0.0", &["ui.notify"]);
    let wrong_ver = manifest("dev.example.hello", "9.0.0", &["ui.notify"]);
    let more_caps = manifest(
        "dev.example.hello",
        "1.0.0",
        &["ui.notify", "scrollback.read"],
    );
    let honest_a = manifest("dev.example.hello", "1.0.0", &["ui.notify"]);
    for (name, archive, expect_ok) in [
        ("id", wrong_id, false),
        ("version", wrong_ver, false),
        ("caps", more_caps, false),
        ("honest", honest_a, true),
    ] {
        r.put("a/p", archive.clone());
        let rel = release("1.0.0", &archive, "a/p", &["ui.notify"]);
        let json = index_json(
            1,
            NOW,
            &[],
            vec![plugin("dev.example.hello", "Hello", vec![rel])],
        );
        r.publish(&json, 1);
        let d = TempDir::new("mm");
        let mut c = r.client(&d);
        let idx = c.refresh(NOW).unwrap().index;
        let p = &idx.plugins[0];
        let res = c.stage(&ManifestInstaller, &idx, p, &p.releases[0]);
        if expect_ok {
            assert!(res.is_ok(), "{name}: {res:?}");
        } else {
            assert!(
                matches!(res, Err(RegistryError::ManifestMismatch(_))),
                "{name}: {res:?}"
            );
        }
    }
}

#[test]
fn artefact_hosts_must_be_allowed_by_the_signed_index() {
    let r = Registry::start();
    let a = manifest("dev.example.hello", "1.0.0", &[]);
    let cdn_files: Files = Arc::default();
    cdn_files.lock().unwrap().insert("/p".into(), a.clone());
    let f = Arc::clone(&cdn_files);
    let cdn = Server::start(Some(&r.pki), move |q| {
        match f.lock().unwrap().get(&q.path) {
            Some(b) => ok(b.clone()),
            None => not_found(),
        }
    });
    let cdn_host = format!("localhost:{}", cdn.port);
    let url = format!("https://{cdn_host}/p");
    for (hosts, allowed) in [(vec![], false), (vec![cdn_host.clone()], true)] {
        let rel = release("1.0.0", &a, &url, &[]);
        let json = index_json(
            1,
            NOW,
            &hosts,
            vec![plugin("dev.example.hello", "H", vec![rel])],
        );
        r.publish(&json, 1);
        let d = TempDir::new("hosts");
        let mut c = r.client(&d);
        let idx = c.refresh(NOW).unwrap().index;
        let res = c.download(&idx, &idx.plugins[0].releases[0]);
        if allowed {
            assert_eq!(res.unwrap().archive, a);
        } else {
            assert!(
                matches!(res, Err(RegistryError::HostNotAllowed(_))),
                "{res:?}"
            );
            assert!(cdn.seen().is_empty());
        }
    }
    // An http artefact URL never parses into an index.
    let mut rel = release("1.0.0", &a, "http://localhost/p", &[]);
    let json = index_json(
        1,
        NOW,
        &[],
        vec![plugin("dev.example.hello", "H", vec![rel.clone()])],
    );
    assert!(RegistryIndex::parse(&json, 0).is_err());
    rel.url = "../escape".into();
    let json = index_json(
        1,
        NOW,
        &[],
        vec![plugin("dev.example.hello", "H", vec![rel])],
    );
    assert!(RegistryIndex::parse(&json, 0).is_err());
}

#[test]
fn package_signatures_are_fetched_and_required_when_a_key_is_declared() {
    let r = Registry::start();
    let a = manifest("dev.example.hello", "1.0.0", &[]);
    r.put("a/p", a.clone());
    let publisher = TestKey::simple(3);
    let mut rel = release("1.0.0", &a, "a/p", &[]);
    rel.key = Some(publisher.public());
    let json = index_json(
        1,
        NOW,
        &[],
        vec![plugin("dev.example.hello", "H", vec![rel])],
    );
    r.publish(&json, 1);
    let d = TempDir::new("pkgsig");
    let mut c = r.client(&d);
    let idx = c.refresh(NOW).unwrap().index;
    let rel = &idx.plugins[0].releases[0];
    assert!(matches!(
        c.download(&idx, rel),
        Err(RegistryError::MissingSignature(_))
    ));
    let sig = publisher.sign(&a, "plugin statement");
    r.put("a/p.minisig", sig.clone());
    let dl = c.download(&idx, rel).unwrap();
    assert_eq!(dl.signature.as_deref(), Some(sig.as_str()));
    assert_eq!(dl.key, Some(publisher.public()));
}

#[test]
fn file_registry_works_offline() {
    let d = TempDir::new("filereg");
    let root = d.path().join("registry");
    std::fs::create_dir_all(root.join("v1")).unwrap();
    std::fs::create_dir_all(root.join("a")).unwrap();
    let key = TestKey::simple(5);
    let a = manifest("dev.example.hello", "1.0.0", &[]);
    std::fs::write(root.join("a/p"), &a).unwrap();
    let rel = release("1.0.0", &a, "a/p", &[]);
    let json = index_json(
        1,
        NOW,
        &[],
        vec![plugin("dev.example.hello", "H", vec![rel])],
    );
    std::fs::write(root.join("v1/index.json"), &json).unwrap();
    std::fs::write(
        root.join("v1/index.json.minisig"),
        key.sign(&json, &trusted_comment(1)),
    )
    .unwrap();
    let url = format!(
        "file://{}{}",
        if cfg!(windows) { "/" } else { "" },
        root.display().to_string().replace('\\', "/")
    );
    let mut c = Client::new(&url, FileTransport, Some(store_at(&d))).unwrap();
    c.pin_key(&key.public()).unwrap();
    let idx = c.refresh(NOW).unwrap().index;
    let got = c.download(&idx, &idx.plugins[0].releases[0]).unwrap();
    assert_eq!(got.archive, a);
    // Absolute artefact URLs are never followed from a file registry.
    let rel = release("1.0.0", &a, "https://example.org/p", &[]);
    assert!(matches!(
        c.artifact_url(&idx, &rel),
        Err(RegistryError::HostNotAllowed(_))
    ));
}

#[test]
fn publishers_are_not_requested_without_a_root_key() {
    let d = TempDir::new("pub0");
    let mut c = Client::new("https://registry.invalid/", Never, Some(store_at(&d))).unwrap();
    assert_eq!(c.refresh_publishers(&[]).unwrap().publisher.len(), 0);
}

#[test]
fn publisher_list_is_verified_and_its_serial_kept() {
    let r = Registry::start();
    let root = TestKey::simple(1);
    let list = |serial: u64| {
        format!(
            "serial = {serial}\n\n[[publisher]]\nname = \"P\"\nkey = \"{}\"\nids = [\"dev.example.\"]\n",
            TestKey::simple(3).public()
        )
    };
    let d = TempDir::new("pub");
    let mut c = r.client(&d);
    let roots = [root.public()];
    let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
    r.put("v1/publishers.toml", list(4));
    r.put(
        "v1/publishers.toml.minisig",
        root.sign(list(4).as_bytes(), "publishers"),
    );
    assert_eq!(c.refresh_publishers(&roots).unwrap().publisher.len(), 1);
    assert!(store_at(&d).publishers_file().exists());
    r.put("v1/publishers.toml", list(3));
    r.put(
        "v1/publishers.toml.minisig",
        root.sign(list(3).as_bytes(), "publishers"),
    );
    assert!(matches!(
        c.refresh_publishers(&roots),
        Err(RegistryError::Verify(_))
    ));
    // Not signed by the root key.
    r.put("v1/publishers.toml", list(9));
    r.put(
        "v1/publishers.toml.minisig",
        r.key.sign(list(9).as_bytes(), "publishers"),
    );
    assert!(matches!(
        c.refresh_publishers(&roots),
        Err(RegistryError::Verify(_))
    ));
    assert_eq!(c.record().publishers_serial, 4);
}

#[test]
fn pinned_key_and_fingerprint_persist() {
    let d = TempDir::new("pin");
    let key = TestKey::simple(7);
    let mut c = Client::new(
        "https://registry.invalid/x",
        NoTransport,
        Some(store_at(&d)),
    )
    .unwrap();
    let fp = c.pin_key(&key.public()).unwrap();
    assert_eq!(fp, "0707070707070707");
    assert_eq!(key_fingerprint(&key.public()).as_deref(), Some(fp.as_str()));
    let c2 = Client::new(
        "https://registry.invalid/x/",
        NoTransport,
        Some(store_at(&d)),
    )
    .unwrap();
    assert_eq!(c2.record().key.as_deref(), Some(key.public().as_str()));
    // Another URL is another registry.
    let c3 = Client::new("https://other.invalid/", NoTransport, Some(store_at(&d))).unwrap();
    assert_eq!(c3.record().key, None);
}

#[test]
fn updates_and_resolution() {
    let a = b"x";
    let mut old = release("1.0.0", a, "a/1", &["ui.notify"]);
    old.yanked = true;
    let new = release("1.2.0", a, "a/2", &["ui.notify", "terminal.info"]);
    let pre = release("2.0.0-beta.1", a, "a/3", &[]);
    let mut other_api = release("3.0.0", a, "a/4", &[]);
    other_api.api = "2.0".into();
    let json = index_json(
        1,
        NOW,
        &[],
        vec![plugin(
            "dev.example.hello",
            "H",
            vec![old, new, pre, other_api],
        )],
    );
    let idx = RegistryIndex::parse(&json, 0).unwrap();
    let host = hermitty_plugin_api::version::host_api();
    let (_, r) = idx.resolve("dev.example.hello", None, &host).unwrap();
    assert_eq!(r.version, "1.2.0");
    let req: semver::VersionReq = ">=2.0.0-beta.1".parse().unwrap();
    assert_eq!(
        idx.resolve("dev.example.hello", Some(&req), &host)
            .unwrap()
            .1
            .version,
        "2.0.0-beta.1"
    );
    assert!(matches!(
        idx.resolve("dev.example.nope", None, &host),
        Err(RegistryError::UnknownPlugin(_))
    ));
    let id = PluginId::parse("dev.example.hello").unwrap();
    let v: semver::Version = "1.0.0".parse().unwrap();
    let u = idx.updates([(&id, &v)], &host);
    assert_eq!(u.len(), 1);
    assert_eq!(
        u[0].available.as_ref().map(ToString::to_string).as_deref(),
        Some("1.2.0")
    );
    assert!(u[0].installed_yanked);
    assert_eq!(u[0].new_capabilities, ["terminal.info"]);
    let current: semver::Version = "1.2.0".parse().unwrap();
    assert!(idx.updates([(&id, &current)], &host).is_empty());
}

#[test]
fn index_content_rules() {
    let a = b"x";
    let good = || release("1.0.0", a, "a/1", &["ui.notify"]);
    let parse = |p: IndexedPlugin| RegistryIndex::parse(&index_json(1, 1, &[], vec![p]), 0);
    assert!(parse(plugin("dev.example.ok", "Ok", vec![good()])).is_ok());
    let cases: Vec<(&str, IndexedPlugin)> = vec![
        ("bad id", plugin("Not An Id", "x", vec![good()])),
        ("no releases", plugin("dev.example.x", "x", vec![])),
        (
            "bidi name",
            plugin("dev.example.x", "a\u{202e}b", vec![good()]),
        ),
        ("empty name", plugin("dev.example.x", " ", vec![good()])),
        (
            "dup version",
            plugin("dev.example.x", "x", vec![good(), good()]),
        ),
        (
            "bad version",
            plugin(
                "dev.example.x",
                "x",
                vec![Release {
                    version: "1".into(),
                    ..good()
                }],
            ),
        ),
        (
            "bad api",
            plugin(
                "dev.example.x",
                "x",
                vec![Release {
                    api: "one".into(),
                    ..good()
                }],
            ),
        ),
        (
            "bad cap",
            plugin(
                "dev.example.x",
                "x",
                vec![Release {
                    capabilities: vec!["root".into()],
                    ..good()
                }],
            ),
        ),
        (
            "bad sha",
            plugin(
                "dev.example.x",
                "x",
                vec![Release {
                    sha256: "AB".repeat(32),
                    ..good()
                }],
            ),
        ),
        (
            "zero size",
            plugin("dev.example.x", "x", vec![Release { size: 0, ..good() }]),
        ),
        (
            "huge size",
            plugin(
                "dev.example.x",
                "x",
                vec![Release {
                    size: u64::MAX,
                    ..good()
                }],
            ),
        ),
        (
            "bad key",
            plugin(
                "dev.example.x",
                "x",
                vec![Release {
                    key: Some("RWxyz".into()),
                    ..good()
                }],
            ),
        ),
        (
            "query url",
            plugin(
                "dev.example.x",
                "x",
                vec![Release {
                    url: "a/1?x=1".into(),
                    ..good()
                }],
            ),
        ),
    ];
    for (name, p) in cases {
        assert!(parse(p).is_err(), "{name} accepted");
    }
    // Duplicate plugins, bad hosts, other formats, unknown fields.
    let dup = index_json(
        1,
        1,
        &[],
        vec![
            plugin("dev.example.x", "x", vec![good()]),
            plugin("dev.example.x", "y", vec![good()]),
        ],
    );
    assert!(RegistryIndex::parse(&dup, 0).is_err());
    for hosts in [
        vec!["UPPER.example".to_owned()],
        vec!["a.example/x".to_owned()],
        vec!["u@a.example".to_owned()],
    ] {
        assert!(
            RegistryIndex::parse(&index_json(1, 1, &hosts, vec![]), 0).is_err(),
            "{hosts:?}"
        );
    }
    assert!(
        RegistryIndex::parse(br#"{"format":2,"serial":1,"generated":1,"plugins":[]}"#, 0).is_err()
    );
    assert!(
        RegistryIndex::parse(
            br#"{"format":1,"serial":1,"generated":1,"plugins":[],"x":1}"#,
            0
        )
        .is_err()
    );
}
