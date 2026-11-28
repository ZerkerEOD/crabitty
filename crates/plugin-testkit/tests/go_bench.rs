//! Go component plugins on wasmtime 48 against the Rust template (ADR 0103
//! measured Go on wasmtime 50 only; plugins spec 13.3 "not measured").
//! Ignored by default; needs Go and componentize-go to build the Go
//! template (`sdk/go/templates/component`). Run with
//! `cargo test --release -p <this crate> --test go_bench -- --ignored --nocapture --test-threads 1`.
//!
//! For the Rust template (`fixtures/hello.wasm`) and the Go template, each
//! the same plugin (one action that sends a notification): component size,
//! Cranelift compile time and `.cwasm` size, activation with a warm AOT
//! cache in a fresh host (`plugin_activated`), a whole-host `run-action`,
//! and PSS for the loaded component with one instance and per extra
//! instance.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crabitty_core::plugins::NoPanes;
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_host::bindings::plugin::exports::crabitty::plugin::guest::ActionContext;
use crabitty_plugin_host::caps::GrantSet;
use crabitty_plugin_host::ctx::PluginCtx;
use crabitty_plugin_host::env::{HostEnv, HostServices, PluginShared, RequestQueue};
use crabitty_plugin_host::pluginlog::PluginLog;
use crabitty_plugin_host::runtime::Limits;
use crabitty_plugin_testkit::{InProcessCompiler, Testkit, author, fixtures_dir};

fn median(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(f64::total_cmp);
    (v[v.len() / 2], v[v.len() / 4], v[v.len() * 3 / 4])
}

fn pss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/smaps_rollup")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Pss:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn activated_us(kit: &Testkit) -> f64 {
    kit.log()
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("[host] activated in "))
        .and_then(|r| r.trim_end_matches(" µs").parse::<f64>().ok())
        .expect("activation time in the log")
}

fn measure(label: &str, wasm: &Path, manifest: &str) {
    let bytes = std::fs::read(wasm).unwrap();
    let t = Instant::now();
    let cwasm = InProcessCompiler::compile_bytes(&bytes).unwrap();
    println!(
        "{label}: component {} B; Cranelift compile {:.0} ms (in-process, release); .cwasm {} B",
        bytes.len(),
        t.elapsed().as_secs_f64() * 1000.0,
        cwasm.len()
    );

    // Activation in a fresh host with a warm AOT cache.
    let root = std::env::temp_dir().join(format!(
        "go-bench-{}-{}",
        label.replace(' ', "-"),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let make = || {
        Testkit::load(wasm)
            .manifest(manifest)
            .trust(TrustLevel::Bundled)
            .root(&root)
            .start()
            .unwrap()
    };
    {
        let mut k = make();
        k.run_action("greet", None);
    }
    let mut act = Vec::new();
    let mut first = Vec::new();
    for _ in 0..40 {
        let mut k = make();
        let t = Instant::now();
        k.run_action("greet", None);
        first.push(t.elapsed().as_secs_f64() * 1000.0);
        act.push(activated_us(&k) / 1000.0);
    }
    let (m, q1, q3) = median(act);
    println!(
        "{label}: activation, fresh host, warm AOT cache: median {m:.3} ms (IQR {q1:.3} to {q3:.3}, N = 40)"
    );
    let (m, q1, q3) = median(first);
    println!(
        "{label}: first run_action incl. activation, UI call to completion: median {m:.3} ms (IQR {q1:.3} to {q3:.3})"
    );
    let mut k = make();
    k.run_action("greet", None);
    let mut calls = Vec::new();
    for _ in 0..300 {
        let t = Instant::now();
        k.run_action("greet", None);
        calls.push(t.elapsed().as_secs_f64() * 1e6);
    }
    let (m, q1, q3) = median(calls);
    println!(
        "{label}: run_action with one host call through the whole host: median {m:.1} µs (IQR {q1:.1} to {q3:.1}, N = 300)"
    );
    drop(k);
    let _ = std::fs::remove_dir_all(&root);

    // Memory and direct calls on stores of our own.
    let dir = std::env::temp_dir().join(format!("go-bench-mem-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let rt = crabitty_plugin_host::runtime::Runtime::new().unwrap();
    let engine = rt.engine().clone();
    let cache = crabitty_plugin_host::aot::AotCache::new(&dir);
    let key = crabitty_plugin_host::aot::AotKey {
        component: crabitty_plugin_host::aot::sha256(&bytes),
        fingerprint: crabitty_plugin_host::runtime::fingerprint(),
    };
    std::fs::write(cache.artefact(&key), &cwasm).unwrap();
    cache.seal(&key).unwrap();
    let pss0 = pss_kib();
    let component = cache.load(&engine, &key).unwrap();
    let pre = crabitty_plugin_host::worker::Linked::new(
        rt.linker().unwrap().instantiate_pre(&component).unwrap(),
    )
    .unwrap();
    let m = Arc::new(Manifest::parse(manifest.as_bytes()).unwrap());
    let (tx, _rx) = std::sync::mpsc::channel();
    let env = Arc::new(HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(NoPanes),
        HostServices::default(),
        tx,
        crabitty_plugin_package::store::Layout {
            data: dir.join("d"),
            state: dir.join("s"),
            cache: dir.join("c"),
            config: dir.join("cfg"),
            bundled: None,
        },
    ));
    let grants = Arc::new(GrantSet::compute(&m, TrustLevel::Bundled, &[]));
    let new_store = || {
        let shared = Arc::new(PluginShared::new(
            m.clone(),
            TrustLevel::Bundled,
            grants.clone(),
            Arc::new(PluginLog::default()),
            Limits::default(),
            1,
            env.clone(),
        ));
        let mut store = wasmtime::Store::new(&engine, PluginCtx::new(shared));
        store.set_epoch_deadline(u64::MAX / 2);
        store
    };
    let t = Instant::now();
    let mut store = new_store();
    let g = pre.instantiate(&mut store).unwrap();
    let inst_ms = t.elapsed().as_secs_f64() * 1000.0;
    let ctx = || ActionContext {
        window: None,
        pane: None,
    };
    for _ in 0..200 {
        let _ = g.call_run_action(&mut store, "greet", None, ctx()).unwrap();
    }
    let mut v = Vec::new();
    for _ in 0..30 {
        let t = Instant::now();
        for _ in 0..200 {
            let _ = g.call_run_action(&mut store, "greet", None, ctx()).unwrap();
        }
        v.push(t.elapsed().as_secs_f64() * 1e6 / 200.0);
    }
    let (call, _, _) = median(v);
    let pss1 = pss_kib();
    let mut more = Vec::new();
    for _ in 0..10 {
        let mut s = new_store();
        let p = pre.instantiate(&mut s).unwrap();
        let _ = p.call_run_action(&mut s, "greet", None, ctx()).unwrap();
        more.push((s, p));
    }
    let pss2 = pss_kib();
    println!(
        "{label}: first instantiate {inst_ms:.3} ms; run-action with one host call (bindings, one store) median {call:.2} µs; PSS component loaded + linked + one instance {} KiB; per extra instance {} KiB",
        pss1 as i64 - pss0 as i64,
        (pss2 as i64 - pss1 as i64) / 10
    );
    drop(more);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture --test-threads 1"]
fn go_and_rust_templates_on_wasmtime_48() {
    if !crabitty_core::trace::first_frame_presented() {
        crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "bench");
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let rust_manifest =
        std::fs::read_to_string(repo.join("sdk/rust/template/plugin.toml")).unwrap();
    measure(
        "rust template",
        &fixtures_dir().join("hello.wasm"),
        &rust_manifest,
    );
    if !author::have_program("componentize-go") || !author::have_program("go") {
        println!("SKIPPED: the Go half needs go and componentize-go on PATH");
        return;
    }
    let go_dir = repo.join("sdk/go/templates/component");
    let wasm = author::build_go_component(&go_dir).unwrap();
    let go_manifest = std::fs::read_to_string(go_dir.join("plugin.toml")).unwrap();
    measure("go template", &wasm, &go_manifest);
    let _ = std::fs::remove_file(wasm);
}
