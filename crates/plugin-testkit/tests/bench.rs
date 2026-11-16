//! Activation and call overhead (plugins spec 13.2). Ignored by default;
//! run with
//! `cargo test --release -p hermitty-plugin-testkit --test bench -- --ignored --nocapture --test-threads 1`.
//!
//! - activation of the template plugin with a warm AOT cache, in a fresh
//!   host each time (load + link + instantiate + `activate`: the
//!   `plugin_activated` time), and again within one host (the linked
//!   component cached);
//! - the empty `run-action` and `run-action` with one host call, through
//!   the generated bindings on one store (no host thread);
//! - the same two through the whole host (UI-thread call to completion);
//! - PSS before and after the first instance and per extra instance;
//! - threads and wake-ups while plugins are installed but idle.

use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_core::plugins::NoPanes;
use hermitty_plugin_api::{Manifest, TrustLevel};
use hermitty_plugin_host::bindings::plugin::PluginPre;
use hermitty_plugin_host::bindings::plugin::exports::hermitty::plugin::guest::ActionContext;
use hermitty_plugin_host::caps::GrantSet;
use hermitty_plugin_host::ctx::PluginCtx;
use hermitty_plugin_host::env::{HostEnv, HostServices, PluginShared, RequestQueue};
use hermitty_plugin_host::pluginlog::PluginLog;
use hermitty_plugin_host::runtime::Limits;
use hermitty_plugin_testkit::{InProcessCompiler, Testkit, fixtures_dir};

fn template_manifest() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sdk/rust/template/plugin.toml"),
    )
    .unwrap()
}

fn stats(name: &str, mut v: Vec<f64>, unit: &str) -> (f64, f64) {
    v.sort_by(f64::total_cmp);
    let med = v[v.len() / 2];
    let p95 = v[(v.len() * 95 / 100).min(v.len() - 1)];
    println!(
        "{name}: median {med:.3} {unit}, p95 {p95:.3} {unit}, min {:.3}, max {:.3} (N = {})",
        v[0],
        v[v.len() - 1],
        v.len()
    );
    (med, p95)
}

fn activated_us(kit: &Testkit) -> Option<f64> {
    kit.log()
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("[host] activated in "))
        .and_then(|r| r.trim_end_matches(" µs").parse::<f64>().ok())
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn activation_of_the_template() {
    let root = std::env::temp_dir().join(format!("bench-activation-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let make = || {
        Testkit::load(fixtures_dir().join("hello.wasm"))
            .manifest(template_manifest())
            .trust(TrustLevel::Bundled)
            .root(&root)
            .start()
            .unwrap()
    };
    // Warm the AOT cache.
    {
        let mut k = make();
        k.run_action("greet", None);
    }
    let mut fresh = Vec::new();
    let mut first_call = Vec::new();
    for _ in 0..60 {
        let mut k = make();
        let t = Instant::now();
        k.run_action("greet", None);
        first_call.push(t.elapsed().as_secs_f64() * 1000.0);
        fresh.push(activated_us(&k).unwrap() / 1000.0);
        assert_eq!(
            k.fake
                .compiler
                .count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
    let (med, _) = stats(
        "activation, fresh host, warm AOT cache (plugin_activated)",
        fresh,
        "ms",
    );
    stats(
        "first run_action incl. activation, UI call to completion",
        first_call,
        "ms",
    );
    assert!(med <= 5.0, "budget: activation median <= 5 ms");
    let mut k = make();
    let mut again = Vec::new();
    for _ in 0..60 {
        k.set_enabled(false);
        k.set_enabled(true);
        k.run_action("greet", None);
        again.push(activated_us(&k).unwrap() / 1000.0);
    }
    stats(
        "re-activation in one host (linked component cached)",
        again,
        "ms",
    );
    drop(k);
    let _ = std::fs::remove_dir_all(&root);
}

fn pss_kib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    s.lines()
        .find(|l| l.starts_with("Pss:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn call_overhead_and_memory() {
    if !hermitty_core::trace::first_frame_presented() {
        hermitty_core::trace::mark_at(hermitty_core::trace::FIRST_FRAME_MARK, 1, "bench");
    }
    let probe = std::fs::read(fixtures_dir().join("probe.wasm")).unwrap();
    // Compiled first: Cranelift's own memory is not the host's.
    let cwasm = InProcessCompiler::compile_bytes(&probe).unwrap();
    let pss0 = pss_kib();
    let rt = hermitty_plugin_host::runtime::Runtime::new().unwrap();
    let engine = rt.engine().clone();
    // The artefact goes through the host's checked cache.
    let dir = std::env::temp_dir().join(format!("bench-calls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cache = hermitty_plugin_host::aot::AotCache::new(&dir);
    let key = hermitty_plugin_host::aot::AotKey {
        component: hermitty_plugin_host::aot::sha256(&probe),
        fingerprint: hermitty_plugin_host::runtime::fingerprint(),
    };
    std::fs::write(cache.artefact(&key), &cwasm).unwrap();
    cache.seal(&key).unwrap();
    let pss_engine = pss_kib();
    let component = cache.load(&engine, &key).unwrap();
    let linker = rt.linker().unwrap();
    let pre = PluginPre::new(linker.instantiate_pre(&component).unwrap()).unwrap();
    let manifest = Arc::new(
        Manifest::parse(&std::fs::read(fixtures_dir().join("probe/plugin.toml")).unwrap()).unwrap(),
    );
    let (tx, _rx) = std::sync::mpsc::channel();
    let env = Arc::new(HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(NoPanes),
        HostServices::default(),
        tx,
        hermitty_plugin_package::store::Layout {
            data: dir.join("d"),
            state: dir.join("s"),
            cache: dir.join("c"),
            config: dir.join("cfg"),
            bundled: None,
        },
    ));
    let grants = Arc::new(GrantSet::compute(&manifest, TrustLevel::Bundled, &[]));
    let new_store = || {
        let shared = Arc::new(PluginShared::new(
            manifest.clone(),
            TrustLevel::Bundled,
            grants.clone(),
            Arc::new(PluginLog::default()),
            Limits::default(),
            env.clone(),
        ));
        let mut store = wasmtime::Store::new(&engine, PluginCtx::new(shared));
        store.set_epoch_deadline(u64::MAX / 2);
        store
    };
    let mut store = new_store();
    let plugin = pre.instantiate(&mut store).unwrap();
    let pss_one = pss_kib();
    let g = plugin.hermitty_plugin_guest();
    let ctx = || ActionContext {
        window: None,
        pane: None,
    };
    // `fail`: returns at once, no host call. `echo`: one host call (log).
    for (name, label) in [
        ("fail", "empty run-action (bindings, one store)"),
        (
            "echo",
            "run-action with one host call (bindings, one store)",
        ),
    ] {
        for _ in 0..1000 {
            let _ = g.call_run_action(&mut store, name, None, ctx()).unwrap();
        }
        let mut v = Vec::new();
        for _ in 0..50 {
            let t = Instant::now();
            for _ in 0..1000 {
                let _ = g.call_run_action(&mut store, name, None, ctx()).unwrap();
            }
            v.push(t.elapsed().as_secs_f64() * 1e6 / 1000.0);
        }
        stats(label, v, "µs");
    }
    // Extra instances of the same component.
    let mut stores = Vec::new();
    for _ in 0..20 {
        let mut s = new_store();
        let p = pre.instantiate(&mut s).unwrap();
        stores.push((s, p));
    }
    let pss_more = pss_kib();
    if let (Some(a), Some(b), Some(c), Some(d)) = (pss0, pss_engine, pss_one, pss_more) {
        println!(
            "PSS: before {a} KiB; engine + artefact on disk checked {} KiB; + component loaded, linked and one instance {} KiB; per extra instance {} KiB",
            b as i64 - a as i64,
            c as i64 - b as i64,
            (d as i64 - c as i64) / 20
        );
    }
    drop(stores);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn whole_host_call_latency() {
    let mut k = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest_file(fixtures_dir().join("probe/plugin.toml"))
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap();
    k.run_action("echo", None);
    let mut v = Vec::new();
    for _ in 0..500 {
        let t = Instant::now();
        k.run_action("fail", None);
        v.push(t.elapsed().as_secs_f64() * 1e6);
    }
    stats(
        "run_action through the host (UI call, host thread, worker, reply, sync)",
        v,
        "µs",
    );
}

fn plugin_threads() -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        let comm = comm.trim().to_owned();
        if comm.starts_with("plugin") {
            let status = std::fs::read_to_string(e.path().join("status")).unwrap_or_default();
            let switches: u64 = status
                .lines()
                .filter(|l| l.contains("ctxt_switches"))
                .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
                .sum();
            out.push((comm, switches));
        }
    }
    out.sort();
    out
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn idle_cost() {
    // Installed but inactive: only the host thread.
    let k = Testkit::load(fixtures_dir().join("hello.wasm"))
        .manifest(template_manifest())
        .start()
        .unwrap();
    let before = plugin_threads();
    std::thread::sleep(Duration::from_secs(10));
    let after = plugin_threads();
    println!("idle, nothing active: threads {before:?} -> {after:?} (context switches) over 10 s");
    drop(k);
    // One active plugin with nothing to do: the epoch ticker stays parked.
    let mut k = Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest_file(fixtures_dir().join("probe/plugin.toml"))
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap();
    k.run_action("echo", None);
    let before = plugin_threads();
    std::thread::sleep(Duration::from_secs(10));
    let after = plugin_threads();
    println!(
        "idle, one plugin active: threads {before:?} -> {after:?} (context switches) over 10 s"
    );
}
