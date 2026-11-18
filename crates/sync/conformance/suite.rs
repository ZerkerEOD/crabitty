//! The sync server conformance suite (spec 11.4, ADR 0122): a black-box
//! check every sync server implementation must pass, driven through the
//! relay client's `Exchange`.
//!
//! Layout of `crates/sync/conformance/`:
//!
//! - `vectors/*.json`: request/answer vectors in the format `v: 1` of the
//!   services' `internal/sync/WIRE.md`. The Go server's own six
//!   (`binding`, `cas`, `errors`, `mailbox`, `none-capability`, `signed`)
//!   and this crate's `client-flow` (the requests the client sends, in its
//!   order). The Go test `TestConformanceVectorsShared` reads this
//!   directory from the client checkout and runs every file against the Go
//!   server's handler with a fake clock.
//! - `suite.rs` (this file) with `vectors.rs` (the runner), `scenarios.rs`
//!   (client-level scenarios with real sealing and the join wrap),
//!   `http.rs` (a loopback HTTP client) and `go.rs` (builds and runs the Go
//!   server).
//!
//! Targets: the in-process server of `hermitty_sync::testing` on a clock
//! the test moves (every step runs); the Go server (`cmd/sync`, built
//! offline, on 127.0.0.1 with a private data directory) when the services
//! checkout is present, under the `none` and the `static` authorizer
//! (grants minted with the grant key the test gives it); steps that move
//! the server's clock are skipped there and counted. A skip of the whole
//! Go part happens only without the checkout or without Go, and says so.
//! `<ENV_PREFIX>_SYNC_CONFORMANCE_URL` (`http://127.0.0.1:port` of any
//! server under the `none` authorizer) runs the client scenarios against
//! it too.

mod go;
mod http;
mod scenarios;
mod vectors;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hermitty_grant::testing::TestGrantKey;
use hermitty_relay_client::{Clock, ManualClock, SystemClock};
use hermitty_sync::testing::{Authorizer, FakeSyncServer, Shared};

use crate::go::{Absent, GoSync};
use crate::scenarios::Server;
use crate::vectors::{Target, Vector};

/// The in-process server's starting wall time (2027-01-15).
const T0: u64 = 1_800_000_000_000;

fn shared_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("conformance")
        .join("vectors")
}

fn fake_target(v: &Vector) -> Target {
    let clock = Arc::new(ManualClock::new(T0));
    let (auth, grant_key) = match v.authorizer.as_str() {
        "none" => (Authorizer::None, None),
        _ => {
            let k = TestGrantKey::generate();
            (
                Authorizer::Grants {
                    grant_key: k.public(),
                },
                Some(k),
            )
        }
    };
    let srv = Arc::new(FakeSyncServer::new(clock.clone(), auth));
    Target {
        exchange: Arc::new(Shared(srv)),
        base: "http://127.0.0.1:9".into(),
        clock: clock.clone(),
        manual: Some(clock),
        grant_key,
    }
}

fn run_all_fake(dir: &Path) -> usize {
    let mut n = 0;
    for (p, v) in vectors::load_dir(dir) {
        let skipped =
            vectors::run(&v, &fake_target(&v)).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert_eq!(skipped, 0);
        n += 1;
    }
    n
}

#[test]
fn shared_vectors_pass_against_the_in_process_server() {
    let names: Vec<String> = vectors::load_dir(&shared_dir())
        .into_iter()
        .map(|(_, v)| v.name)
        .collect();
    for want in [
        "binding",
        "cas",
        "client-flow",
        "errors",
        "mailbox",
        "none-capability",
        "signed",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} missing");
    }
    assert_eq!(run_all_fake(&shared_dir()), names.len());
}

/// The Go server's own vectors (which may have grown since they were
/// copied here) pass against the in-process server too.
#[test]
fn go_servers_own_vectors_pass_against_the_in_process_server_when_present() {
    let Some(repo) = go::services_repo() else {
        skip(
            "go_servers_own_vectors",
            "the services checkout was not found next to this one",
        );
        return;
    };
    let dir = repo
        .join("internal")
        .join("sync")
        .join("testdata")
        .join("conformance");
    assert!(run_all_fake(&dir) >= 6);
}

/// Says why a test did not run, and records it where the gate lists
/// skipped tests (`scripts/phase5/gate-skips.sh`).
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
            let _ = writeln!(f, "sync conformance {test}\t{why}");
        }
    }
}

fn go_or_skip(test: &str, grants: bool) -> Option<GoSync> {
    match GoSync::start(grants) {
        Ok(g) => Some(g),
        Err(Absent::Skip(why)) => {
            skip(test, &why);
            None
        }
    }
}

#[test]
fn shared_vectors_pass_against_the_go_server_when_present() {
    if go_or_skip("shared_vectors_against_go", false).is_none() {
        return;
    }
    let mut skipped_steps = 0;
    for (p, v) in vectors::load_dir(&shared_dir()) {
        // A fresh server per vector, as the Go runner does.
        let g =
            go_or_skip("shared_vectors_against_go", v.authorizer != "none").expect("started above");
        let t = Target {
            exchange: Arc::new(http::Http {
                addr: g.addr.clone(),
            }),
            base: format!("http://{}", g.addr),
            clock: Arc::new(SystemClock::new()),
            manual: None,
            grant_key: g.grant_key(),
        };
        match vectors::run(&v, &t) {
            Ok(s) => skipped_steps += s,
            Err(e) => panic!("{}: {e}\nserver log:\n{}", p.display(), g.log_tail()),
        }
    }
    eprintln!(
        "the Go sync server passes the shared vectors ({skipped_steps} clock-advance step(s) skipped: its clock is real)"
    );
}

fn fake_server(grants: bool) -> (Server, Arc<FakeSyncServer>) {
    let clock = Arc::new(ManualClock::new(T0));
    let key = grants.then(TestGrantKey::generate);
    let auth = match &key {
        Some(k) => Authorizer::Grants {
            grant_key: k.public(),
        },
        None => Authorizer::None,
    };
    let srv = Arc::new(FakeSyncServer::new(clock.clone(), auth));
    (
        Server {
            exchange: Arc::new(Shared(srv.clone())),
            url: "http://127.0.0.1:9".into(),
            clock,
            grant_key: key,
        },
        srv,
    )
}

#[test]
fn client_scenarios_pass_against_the_in_process_server() {
    for grants in [false, true] {
        let (s, _) = fake_server(grants);
        scenarios::all(&s);
    }
}

#[test]
fn the_in_process_server_never_sees_names_keys_or_plaintext() {
    let (s, srv) = fake_server(true);
    scenarios::round_trip(&s);
    scenarios::mailbox_join(&s);
    let reqs = srv.requests();
    assert!(reqs.len() > 20);
    for r in reqs {
        let mut all = r.url.clone().into_bytes();
        for (n, v) in &r.headers {
            all.extend_from_slice(n.as_bytes());
            all.extend_from_slice(v.as_bytes());
        }
        all.extend_from_slice(&r.body);
        for needle in [
            &b"config"[..],
            b"theme",
            b"dark.toml",
            b"font.size",
            b"background",
            b"colors",
        ] {
            assert!(
                !all.windows(needle.len()).any(|w| w == needle),
                "{} reached the server",
                String::from_utf8_lossy(needle)
            );
        }
    }
}

#[test]
fn client_scenarios_pass_against_the_go_server_when_present() {
    for grants in [false, true] {
        let Some(g) = go_or_skip("client_scenarios_against_go", grants) else {
            return;
        };
        let s = Server {
            exchange: Arc::new(http::Http {
                addr: g.addr.clone(),
            }),
            url: format!("http://{}", g.addr),
            clock: Arc::new(SystemClock::new()),
            grant_key: g.grant_key(),
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scenarios::all(&s)));
        if let Err(e) = r {
            eprintln!("server log:\n{}", g.log_tail());
            std::panic::resume_unwind(e);
        }
        eprintln!(
            "the client passes its scenarios against the Go sync server ({} authorizer)",
            if grants { "static" } else { "none" }
        );
    }
}

/// Spec 22: 64 blobs of 16 KiB, first full sync, loopback, ≤ 2 s. Measured
/// and printed (the orchestrator compares it with the budget on the
/// reference machine); asserted only against a loose bound, as timing on
/// a shared runner is not a pass/fail signal.
#[test]
fn sync_budget_64_blobs_of_16_kib_against_the_go_server_when_present() {
    let Some(g) = go_or_skip("sync_budget_against_go", false) else {
        return;
    };
    let s = Server {
        exchange: Arc::new(http::Http {
            addr: g.addr.clone(),
        }),
        url: format!("http://{}", g.addr),
        clock: Arc::new(SystemClock::new()),
        grant_key: None,
    };
    let (up, first) = scenarios::budget(&s);
    eprintln!(
        "sync budget (spec 22): 64 blobs of 16 KiB against the Go server on loopback: \
         upload {} ms, first full sync (list, 64 fetches, 64 opens) {} ms (budget 2000 ms)",
        up.as_millis(),
        first.as_millis()
    );
    assert!(first.as_secs() < 30 && up.as_secs() < 60);
}

#[test]
fn client_scenarios_pass_against_a_given_url() {
    let var = format!("{}_SYNC_CONFORMANCE_URL", hermitty_brand::ENV_PREFIX);
    let Ok(url) = std::env::var(&var) else {
        // Opt-in, not a skip: nothing to run without a URL.
        eprintln!("{var} is not set: no extra server to check");
        return;
    };
    let addr = url
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let s = Server {
        exchange: Arc::new(http::Http { addr }),
        url,
        clock: Arc::new(SystemClock::new()) as Arc<dyn Clock>,
        grant_key: None,
    };
    scenarios::all(&s);
}
