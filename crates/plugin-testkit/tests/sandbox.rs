//! Sandbox escape attempts (plugins spec 2.3, 6.2, 6.7, 14.4): a
//! component gets no environment, no arguments, no files, no sockets and
//! cannot leave its storage directory.

use hermitty_core::plugins::{PluginRequest, PluginState};
use hermitty_plugin_api::TrustLevel;
use hermitty_plugin_testkit::{Testkit, fixtures_dir};

fn probe() -> Testkit {
    Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest_file(fixtures_dir().join("probe/plugin.toml"))
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap()
}

#[test]
fn no_environment_arguments_or_working_directory() {
    // Variables the test process has must not leak.
    assert!(std::env::vars().count() > 0);
    let mut kit = probe();
    kit.run_action("env", None);
    // The host reports no working directory; the guest's C library then
    // assumes "/", which names nothing (no directory is preopened).
    let r = kit.last_result("env");
    assert!(
        r == "vars=0 args=0 cwd=None" || r == "vars=0 args=0 cwd=Some(\"/\")",
        "{r}"
    );
}

#[test]
fn no_filesystem_through_wasi() {
    let mut kit = probe();
    kit.run_action("fs", None);
    for what in ["fs read", "fs readdir", "fs create", "fs home"] {
        let r = kit.last_result(what);
        assert!(r.starts_with("err"), "{what}: {r}");
    }
    assert!(!std::path::Path::new("planted.txt").exists());
    assert!(!kit.root().join("planted.txt").exists());
}

#[test]
fn storage_paths_cannot_escape() {
    let mut kit = probe();
    kit.run_action("storage-escape", None);
    let results = kit.log();
    let escapes: Vec<&String> = results
        .iter()
        .filter(|l| l.contains("RESULT storage-escape"))
        .collect();
    assert_eq!(escapes.len(), 8, "{escapes:#?}");
    for l in escapes {
        assert!(l.contains("err Error::Invalid"), "{l}");
    }
    // Nothing was written outside the plugin's data directory.
    let data = kit.layout().data_dir(&kit.manifest().id);
    let parent = data.parent().unwrap();
    assert!(!parent.join("escape").exists());
    assert!(!parent.parent().unwrap().join("b").exists());
}

#[test]
fn storage_works_inside_its_directory() {
    let mut kit = probe();
    kit.run_action("kv", None);
    assert_eq!(kit.last_result("kv-set"), "ok ()");
    assert_eq!(kit.last_result("kv-get"), "ok Some([118])");
    assert_eq!(kit.last_result("kv-keys"), "ok [\"k\"]");
}

fn refused(wat: &str, needle: &str) {
    let manifest = std::fs::read_to_string(fixtures_dir().join("probe/plugin.toml"))
        .unwrap()
        .replace("probe.wasm", "c.wasm");
    let mut kit = Testkit::load(fixtures_dir().join(wat))
        .manifest(manifest)
        .trust(TrustLevel::Bundled)
        .start()
        .unwrap();
    kit.run_action("echo", None);
    let problem = kit.wait_request("a problem banner", |r| match r {
        PluginRequest::Problem { message, .. } => Some(message.clone()),
        _ => None,
    });
    assert!(problem.contains(needle), "{problem}");
    assert!(matches!(kit.state(), Some(PluginState::Failed(_))));
}

#[test]
fn sockets_and_http_are_not_linked() {
    refused(
        "sockets.wat",
        "needs network access, which plugins only get through the net interface",
    );
    refused(
        "http.wat",
        "needs network access, which plugins only get through the net interface",
    );
    refused(
        "unknown.wat",
        "needs an interface this version does not provide",
    );
}

#[test]
fn stdout_and_stderr_go_to_the_plugin_log() {
    let mut kit = probe();
    kit.run_action("stdout", None);
    let log = kit.log();
    assert!(log.iter().any(|l| l == "[stdout] to stdout"), "{log:#?}");
    assert!(log.iter().any(|l| l == "[stderr] to stderr"), "{log:#?}");
}

#[test]
fn clocks_and_random_are_real() {
    let mut kit = probe();
    kit.run_action("clocks", None);
    assert_eq!(kit.last_result("clocks"), "wall=true mono=true hashed=true");
}

#[test]
fn exit_ends_the_instance() {
    let mut kit = probe();
    kit.run_action("exit", None);
    let problem = kit.wait_request("a problem banner", |r| match r {
        PluginRequest::Problem { message, .. } => Some(message.clone()),
        _ => None,
    });
    assert!(problem.contains("called exit"), "{problem}");
}

#[test]
fn text_from_plugins_is_sanitised() {
    let mut kit = probe();
    kit.run_action("notify", None);
    let body = kit.wait_request("a notification", |r| match r {
        PluginRequest::Notify { body, .. } => Some(body.clone()),
        _ => None,
    });
    assert_eq!(body, "helloworld", "bidi override removed");
}
