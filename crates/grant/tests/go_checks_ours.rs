//! The other direction of the shared-fixture cross-checks (spec 27.2.4,
//! 27.4 J1): the Go services' tests that read this repository's fixtures
//! (grants and grant requests, broker tickets and control messages, the
//! brand constants and the context list) run against this checkout, so
//! `just ci` proves both languages accept each other's vectors whenever the
//! services checkout and a Go toolchain are present (the CI runner provides
//! both). The Rust side's reading of the Go vectors is in `fixtures.rs`
//! (`go_*_vectors_agree_when_present`), `crypto`'s `vectors.rs` and
//! `relay-client`'s `samples.rs`.
//!
//! The services checkout is found as the other cross-checks find it:
//! `<ENV_PREFIX>_SERVICES_REPO`, else a `<DIR_NAME>-services` directory
//! beside an ancestor of this crate. Without it, or without Go, the test
//! says so and skips. The Go build is offline (`GOPROXY=off`, vendored
//! modules) and touches nothing outside the Go build cache.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The Go tests that read this repository's fixtures, by package.
const GO_TESTS: &[(&str, &[&str])] = &[
    (
        "./internal/grant",
        &["TestSharedGrantFixtures", "TestSharedRequestFixtures"],
    ),
    (
        "./internal/broker",
        &["TestControlFixtures", "TestTicketFixtures"],
    ),
    // The client's push vectors and hosted-relay samples
    // (crates/relay-client/tests/fixtures/, WP-RELAYC6; J2).
    (
        "./internal/relay",
        &["TestClientHostedSamples", "TestClientPushVectors"],
    ),
    // The client's sync conformance vectors (crates/sync/conformance/
    // vectors/, WP-SYNCC) against the Go server's handler (J2).
    ("./internal/sync", &["TestConformanceVectorsShared"]),
    (
        "./internal/brand",
        &[
            "TestBrandConstantsEqualTheClientFixture",
            "TestContextListEqualsTheClientFixture",
        ],
    ),
];

fn services_repo() -> Option<PathBuf> {
    let var = format!("{}_SERVICES_REPO", crabitty_brand::ENV_PREFIX);
    if let Some(repo) = std::env::var_os(&var) {
        return Some(PathBuf::from(repo)).filter(|p| p.join("go.mod").is_file());
    }
    let dir = format!("{}-services", crabitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir))
        .find(|p| p.join("go.mod").is_file())
}

#[test]
fn go_services_accept_our_shared_fixtures_when_present() {
    let test = "go_services_accept_our_shared_fixtures_when_present";
    let Some(repo) = services_repo() else {
        let why = format!(
            "the services checkout was not found next to this one \
             (set {}_SERVICES_REPO to run the Go side of the cross-checks)",
            crabitty_brand::ENV_PREFIX
        );
        eprintln!("skipping: {why}");
        log_skip(test, &why);
        return;
    };
    // This repository's root (crates/grant/../..).
    let client = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf();
    let names: Vec<&str> = GO_TESTS
        .iter()
        .flat_map(|(_, t)| t.iter().copied())
        .collect();
    let pattern = format!("^({})$", names.join("|"));
    let mut cmd = Command::new("go");
    cmd.args(["test", "-count=1", "-v", "-run", &pattern])
        .args(GO_TESTS.iter().map(|(p, _)| *p))
        .current_dir(&repo)
        .env(
            format!("{}_CLIENT_REPO", crabitty_brand::ENV_PREFIX),
            &client,
        )
        .env("GOPROXY", "off")
        .env("GOFLAGS", "")
        .env("GOTOOLCHAIN", "local")
        .env("CGO_ENABLED", "0");
    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("skipping: no Go toolchain ({e})");
            log_skip(test, &format!("no Go toolchain ({e})"));
            return;
        }
    };
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "the Go cross-checks failed against this checkout:\n{text}"
    );
    // Each named test ran and passed: none skipped (a skip would mean the
    // Go side did not find our fixtures), none missing (a rename there).
    for n in &names {
        assert!(
            text.contains(&format!("--- PASS: {n} ")),
            "{n} did not pass (skipped or absent):\n{text}"
        );
    }
    eprintln!("the Go services accept our fixtures: {}", names.join(", "));
}

/// Records a skip in the gate's skip log (`<ENV_PREFIX>_TEST_SKIP_LOG`,
/// `scripts/phase5/gate-skips.sh`; the same format as
/// `crabitty_sessiond::testing::skip`), so a gate run without the services
/// checkout lists this test instead of passing it silently.
fn log_skip(test: &str, why: &str) {
    if let Some(p) = std::env::var_os(format!("{}_TEST_SKIP_LOG", crabitty_brand::ENV_PREFIX)) {
        use std::io::Write as _;
        let line = format!("{test}\t{}\n", why.replace(['\n', '\t'], " "));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}
