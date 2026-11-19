//! Helpers for a plugin author's own tests (docs/plugins/testing.md):
//! build the plugin's component from its project directory, then load it
//! with [`crate::Testkit::load`].
//!
//! ```no_run
//! // tests/plugin.rs of a Rust plugin, run with `cargo test`.
//! use crabitty_plugin_testkit::author::prelude::*;
//!
//! let wasm = build_rust_component(env!("CARGO_MANIFEST_DIR")).unwrap();
//! let mut kit = Testkit::load(wasm)
//!     .manifest_file(concat!(env!("CARGO_MANIFEST_DIR"), "/plugin.toml"))
//!     .grant_all()
//!     .start()
//!     .unwrap();
//! kit.run_action("greet", Some("tests"));
//! assert!(kit.requests().iter().any(|r| matches!(r, PluginRequest::Notify { .. })));
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// Builds each project once per test process, one build at a time:
/// `cargo test` runs tests in parallel, and two `componentize-go build`s
/// writing the same output file corrupt it (found by the Go SDK-only exit
/// test: "unexpected end-of-file", a wit-component panic). Later calls get
/// the first result.
fn once(
    kind: &str,
    project: &Path,
    build: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    type Builds = HashMap<(String, PathBuf), Result<PathBuf, String>>;
    static BUILT: Mutex<Option<Builds>> = Mutex::new(None);
    let mut built = BUILT.lock().unwrap_or_else(|e| e.into_inner());
    let key = (kind.to_owned(), project.to_path_buf());
    if let Some(r) = built.get_or_insert_default().get(&key) {
        return r.clone();
    }
    let r = build();
    built.get_or_insert_default().insert(key, r.clone());
    r
}

/// The types a plugin's tests use with [`crate::Testkit`], so a plugin
/// project needs no other dependency: `use crabitty_plugin_testkit::author::prelude::*;`.
pub mod prelude {
    pub use crate::author::{build_go_component, build_rust_component};
    pub use crate::{FakePanes, Testkit, WAIT};
    pub use crabitty_core::events::CommandRecord;
    pub use crabitty_core::layout::{PaneId, TabId, WindowId};
    pub use crabitty_core::plugins::{
        CoreEvent, Invocation, PaneSnapshot, PanelContent, PanelModel, PluginRequest, PluginState,
        StatusSegment, UiEvent,
    };
    pub use crabitty_plugin_api::TrustLevel;
}

/// Builds the Rust plugin in `project` (a directory with `Cargo.toml`) with
/// `cargo build --release --target wasm32-wasip2` and returns the
/// component's path.
///
/// The build uses its own target directory, `<project>/target/plugin-test`,
/// because the `cargo test` that runs this helper holds the lock of the
/// project's normal one.
/// Built once per test process (later calls return the same path).
pub fn build_rust_component(project: impl AsRef<Path>) -> Result<PathBuf, String> {
    let project = project.as_ref();
    once("rust", project, || build_rust(project))
}

fn build_rust(project: &Path) -> Result<PathBuf, String> {
    let target = project.join("target").join("plugin-test");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .current_dir(project)
        .args(["build", "--release", "--target", "wasm32-wasip2"])
        .arg("--target-dir")
        .arg(&target)
        .arg("--message-format=json-render-diagnostics")
        .output()
        .map_err(|e| format!("cargo: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo build --target wasm32-wasip2 failed (is the target installed? \
             `rustup target add wasm32-wasip2`):\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    // Cargo's JSON messages: the component is the artefact file ending in
    // `.wasm` (the plugin's `cdylib`).
    let stdout = String::from_utf8_lossy(&out.stdout);
    let found = stdout
        .lines()
        .filter(|l| l.contains("\"reason\":\"compiler-artifact\""))
        .filter_map(|l| {
            let at = l.find("\"filenames\":[")? + "\"filenames\":[".len();
            let rest = &l[at..];
            let end = rest.find(']')?;
            rest[..end]
                .split(',')
                .map(|s| s.trim().trim_matches('"').to_owned())
                .find(|s| s.ends_with(".wasm"))
        })
        .next_back();
    found
        .map(PathBuf::from)
        .ok_or_else(|| "the build produced no .wasm artefact (is the crate a cdylib?)".into())
}

/// Builds the Go plugin in `project` (a Go module whose main package
/// registers the handlers) with `componentize-go build`, into
/// `<project>/plugin-test.wasm`, and returns its path. `componentize-go`
/// and `go` must be on `PATH`.
/// Built once per test process (later calls return the same path).
pub fn build_go_component(project: impl AsRef<Path>) -> Result<PathBuf, String> {
    let project = project.as_ref();
    once("go", project, || build_go(project))
}

fn build_go(project: &Path) -> Result<PathBuf, String> {
    let out_path = project.join("plugin-test.wasm");
    let out = Command::new("componentize-go")
        .current_dir(project)
        .args(["build", "-o"])
        .arg(&out_path)
        .output()
        .map_err(|e| format!("componentize-go: {e} (see sdk/go/README.md)"))?;
    if !out.status.success() {
        return Err(format!(
            "componentize-go build failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(out_path)
}

/// Whether a program can be started (`<program> --version` succeeds):
/// tests that need Go skip themselves without it.
pub fn have_program(program: &str) -> bool {
    Command::new(program)
        .arg(if program == "go" {
            "version"
        } else {
            "--version"
        })
        .output()
        .is_ok_and(|o| o.status.success())
}
