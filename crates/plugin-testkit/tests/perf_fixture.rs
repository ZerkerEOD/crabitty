//! Warm-up step of the 20-plugin start-up fixture (plugins spec 13.2;
//! `perf/fixture20.sh` runs it after installing the plugins with the real
//! tool): the real plugin host, over the fixture's isolated directories,
//! activates every plugin once, so each sets its 200 dynamic palette
//! entries and the host caches them in the manifest index, as a user's
//! earlier session would have. Ignored unless `FIXTURE_ROOT` is given:
//! `FIXTURE_ROOT=<dir> cargo test --release -p <this crate> --test
//! perf_fixture -- --ignored --nocapture`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crabitty_config::ActionRef;
use crabitty_core::events::CommandLog;
use crabitty_core::plugins::{BridgeStart, Invocation, NoPanes, PluginBridge};
use crabitty_plugin_host::{HostOptions, HostServices, PluginHost};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_testkit::InProcessCompiler;

struct NoWake;
impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

#[test]
#[ignore = "fixture step: run by crates/plugin-testkit/perf/fixture20.sh"]
fn warm_palette_cache() {
    let Some(root) = std::env::var_os("FIXTURE_ROOT").map(PathBuf::from) else {
        println!("SKIPPED: FIXTURE_ROOT is not set");
        return;
    };
    // The same resolution as the GUI and the tool, over the fixture's
    // environment (perf/fixture20.sh exports the same variables).
    let env = |k: &str| -> Option<OsString> {
        match k {
            "HOME" => Some(root.join("home").into()),
            "XDG_CONFIG_HOME" => Some(root.join("config").into()),
            "XDG_DATA_HOME" => Some(root.join("data").into()),
            "XDG_STATE_HOME" => Some(root.join("state").into()),
            "XDG_CACHE_HOME" => Some(root.join("cache").into()),
            _ => None,
        }
    };
    let dirs = crabitty_config::dirs::AppDirs::resolve(false, &env, None).expect("dirs");
    let layout = Layout::from_dirs(dirs);
    println!("layout: {layout:?}");
    // The tool installs and touches the generation file; the index is
    // built from the store, as the host does on its first start.
    let (index, _) = crabitty_plugin_host::indexio::load_or_rebuild(&layout);
    let ids: Vec<String> = index
        .entries
        .iter()
        .map(|e| e.manifest.id.to_string())
        .collect();
    assert_eq!(ids.len(), 20, "{ids:?}");

    crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "fixture");
    let mut options = HostOptions::new(layout.clone(), crabitty_config::model::Plugins::default());
    options.services = HostServices {
        compiler: Arc::new(InProcessCompiler),
        ..HostServices::default()
    };
    let mut host = PluginHost::new(options);
    host.start(BridgeStart {
        waker: Arc::new(NoWake),
        panes: Arc::new(NoPanes),
        commands: Arc::new(CommandLog::new()),
    })
    .unwrap();
    host.ui_idle();
    let end = std::time::Instant::now() + Duration::from_secs(30);
    while ids.iter().any(|id| host.state(id).is_none()) {
        assert!(
            std::time::Instant::now() < end,
            "the host did not publish the plugins"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    for id in &ids {
        let a = ActionRef::parse(&format!("{id}.a02:warm-up")).unwrap();
        host.run_action(&a, Invocation::default()).unwrap();
        assert!(host.wait_idle(Duration::from_secs(60)), "{id} stayed busy");
    }
    host.shutdown();
    drop(host);
    let index = crabitty_plugin_api::index::ManifestIndex::read(&layout.index_file()).unwrap();
    let cached: Vec<usize> = index.entries.iter().map(|e| e.palette.len()).collect();
    println!(
        "index: {} plugins, cached palette entries {cached:?}, {} bytes",
        index.entries.len(),
        std::fs::metadata(layout.index_file()).unwrap().len()
    );
    assert!(cached.iter().all(|n| *n == 200), "{cached:?}");
}
