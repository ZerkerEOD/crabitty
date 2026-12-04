//! Limits (plugins spec 4.6, 4.7, 14.4): deadlines, memory, tables and
//! instances, rate limits, the storage quota and the crash policy.

use std::time::{Duration, Instant};

use crabitty_core::plugins::{PluginBridge, PluginRequest, PluginState};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_host::limits::{LimitHit, StoreLimiter};
use crabitty_plugin_testkit::{InProcessCompiler, Testkit, fixtures_dir};

fn probe(f: impl FnOnce(&mut crabitty_config::model::Plugins)) -> Testkit {
    Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest_file(fixtures_dir().join("probe/plugin.toml"))
        .trust(TrustLevel::Bundled)
        .config(f)
        .start()
        .unwrap()
}

fn problem(kit: &mut Testkit) -> String {
    kit.wait_request("a problem banner", |r| match r {
        PluginRequest::Problem { message, .. } => Some(message.clone()),
        _ => None,
    })
}

#[test]
fn an_infinite_loop_hits_the_deadline() {
    let mut kit = probe(|c| c.call_timeout_ms = 200);
    kit.run_action("echo", None);
    let t = Instant::now();
    kit.run_action("loop", None);
    let took = t.elapsed();
    assert!(problem(&mut kit).contains("run-action took too long"));
    assert!(took < Duration::from_secs(3), "stopped after {took:?}");
    assert!(matches!(kit.state(), Some(PluginState::Failed(_))));
    assert!(
        kit.log()
            .iter()
            .any(|l| l.contains("run-action took too long"))
    );
    // The next activation event loads it again.
    kit.run_action("echo", Some("again"));
    assert_eq!(kit.state(), Some(PluginState::Active));
}

#[test]
fn waiting_in_wasi_is_bounded_by_the_deadline() {
    let mut kit = probe(|c| c.call_timeout_ms = 200);
    kit.run_action("echo", None);
    let t = Instant::now();
    kit.run_action("sleep", None);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert!(problem(&mut kit).contains("took too long"));
}

#[test]
fn a_memory_bomb_hits_the_limit() {
    let mut kit = probe(|c| c.memory_limit_mb = 16);
    kit.run_action("bomb", None);
    let p = problem(&mut kit);
    assert!(p.contains("memory limit of 16 MiB reached"), "{p}");
}

fn instantiate(wat: &str) -> (wasmtime::Result<()>, Option<LimitHit>) {
    let engine = wasmtime::Engine::new(&crabitty_plugin_host::runtime::engine_config()).unwrap();
    let component = wasmtime::component::Component::new(&engine, wat).unwrap();
    let mut store = wasmtime::Store::new(&engine, StoreLimiter::new(16 << 20));
    store.limiter(|l| l);
    store.set_epoch_deadline(1000);
    let linker = wasmtime::component::Linker::<StoreLimiter>::new(&engine);
    let r = linker.instantiate(&mut store, &component).map(|_| ());
    let hit = store.data().hit;
    (r, hit)
}

#[test]
fn table_instance_and_memory_limits_apply_at_instantiation() {
    let _ = InProcessCompiler;
    let (r, hit) = instantiate(
        "(component (core module $m (table 200000 funcref)) (core instance (instantiate $m)))",
    );
    assert!(r.is_err());
    assert_eq!(hit, Some(LimitHit::Table));
    let (r, hit) =
        instantiate("(component (core module $m (memory 1000)) (core instance (instantiate $m)))");
    assert!(r.is_err());
    assert_eq!(hit, Some(LimitHit::Memory));
    let many: String = (0..40)
        .map(|_| "(core instance (instantiate $m))")
        .collect();
    let (r, _) = instantiate(&format!("(component (core module $m) {many})"));
    let e = format!("{:?}", r.unwrap_err());
    assert!(e.contains("instance"), "{e}");
    let (r, _) = instantiate(
        "(component (core module $m (memory 1) (table 10 funcref)) (core instance (instantiate $m)))",
    );
    assert!(r.is_ok());
}

#[test]
fn ui_calls_are_rate_limited() {
    let mut kit = probe(|_| {});
    kit.run_action("notify-flood", None);
    let r = kit.last_result("notify-flood");
    let limited: usize = r.trim_start_matches("limited=").parse().unwrap();
    assert!((700..=900).contains(&limited), "{r}");
    let sent = kit
        .requests()
        .iter()
        .filter(|r| matches!(r, PluginRequest::Notify { .. }))
        .count();
    assert_eq!(sent + limited, 1000);
}

#[test]
fn log_lines_are_rate_limited() {
    use crabitty_plugin_host::limits::LOG_LINES_PER_SECOND;
    let mut kit = probe(|_| {});
    // The limiter is a token bucket: one second of lines at once, then
    // the rate. What it promises, on a machine of any speed or load, is
    // at most `rate + rate * t` lines over `t` seconds; `t` here is at
    // most the time the action took (measured around it), so the bound
    // holds however slowly the host ran the 1000 writes.
    let start = Instant::now();
    kit.run_action("log-flood", None);
    let took = start.elapsed().as_secs_f64();
    kit.run_action("echo", None);
    let log = kit.log();
    let flood = log.iter().filter(|l| l.contains("flood ")).count();
    let rate = f64::from(LOG_LINES_PER_SECOND);
    let bound = (rate + rate * took).ceil() as usize + 1;
    assert!(flood <= bound, "{flood} lines in {took:.3} s");
    // 1000 lines exceed the bound whenever the action took under 9 s:
    // then lines were dropped, and the log says so.
    if 1000.0 > rate + rate * took + 1.0 {
        assert!(flood < 1000, "{flood}");
        assert!(log.iter().any(|l| l.contains("dropping lines")), "{log:#?}");
    }
}

#[test]
fn status_updates_are_coalesced() {
    let mut kit = probe(|_| {});
    kit.run_action("status-flood", None);
    // 500 calls in a burst: the UI limiter (200/s) refuses the tail; of
    // the accepted ones, the status limiter (10/s per item) applies a few
    // and coalesces the rest: the last accepted value wins.
    let r = kit.last_result("status-flood");
    let (limited, last) = r.split_once(" last_ok=").unwrap();
    let limited: usize = limited.trim_start_matches("limited=").parse().unwrap();
    assert!(limited >= 250, "{r}");
    let last = last.to_owned();
    // Fewer segments were published than calls accepted.
    let applied_now = kit.contributions().generation;
    kit.wait_for("the last accepted status value", |k| {
        k.contributions()
            .status
            .iter()
            .any(|s| s.item == "count" && s.text == last)
    });
    let generations = kit.contributions().generation - applied_now;
    assert!(
        generations < 20,
        "{generations} publications for 200 updates"
    );
}

#[test]
fn storage_quota() {
    // 274 durable writes (each flushed to disk) in one call: on Windows
    // runners FlushFileBuffers alone exceeds the default 1 s call deadline.
    // The deadline is not what this test measures.
    let mut kit = probe(|c| c.call_timeout_ms = 60_000);
    kit.run_action("quota", None);
    let r = kit.last_result("quota");
    // 16 MiB / 60 KiB = 273 values.
    assert!(
        r.starts_with("stored=273 then=") && r.ends_with("Quota"),
        "{r}"
    );
}

#[test]
fn three_failures_in_five_minutes_suspend() {
    let mut kit = probe(|_| {});
    for i in 0..3 {
        kit.run_action("trap", None);
        let p = kit.wait_request("a failure", |r| match r {
            PluginRequest::Problem { message, .. } if message.contains("internal error") => {
                Some(message.clone())
            }
            _ => None,
        });
        if i == 2 {
            assert!(p.contains("suspended for this session"), "{p}");
        }
        kit.take_requests();
    }
    kit.run_action("echo", None);
    assert!(problem(&mut kit).contains("suspended"));
    assert!(!kit.log().iter().any(|l| l.contains("RESULT echo")));
    // "Enable again".
    PluginBridge::resume(kit.host(), "dev.test.probe");
    kit.wait_idle();
    kit.run_action("echo", Some("back"));
    assert_eq!(
        kit.last_result("echo"),
        "arg=Some(\"back\") window=None pane=None"
    );
}

#[test]
fn a_failing_action_is_a_banner_not_a_crash() {
    let mut kit = probe(|_| {});
    kit.run_action("fail", None);
    // It says which action did not run and why; the plugin did not stop.
    let refused = kit.wait_request("a refused banner", |r| match r {
        PluginRequest::Refused { message, .. } => Some(message.clone()),
        _ => None,
    });
    assert!(refused.starts_with("fail did not run: "), "{refused}");
    assert!(
        refused.contains("the action failed on purpose"),
        "{refused}"
    );
    assert!(
        !kit.requests()
            .iter()
            .any(|r| matches!(r, PluginRequest::Problem { .. }))
    );
    assert_eq!(kit.state(), Some(PluginState::Active));
}
