//! Helpers for a plugin author's own tests (docs/plugins/testing.md):
//! build the plugin's component from its project directory, then load it
//! with [`crate::Testkit::load`].
//!
//! ```no_run
//! // tests/plugin.rs of a Rust plugin, run with `cargo test`.
//! use hermitty_plugin_testkit::author::prelude::*;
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

use std::path::{Path, PathBuf};
use std::process::Command;

/// The types a plugin's tests use with [`crate::Testkit`], so a plugin
/// project needs no other dependency: `use hermitty_plugin_testkit::author::prelude::*;`.
pub mod prelude {
    pub use crate::author::{build_go_component, build_rust_component};
    pub use crate::{FakePanes, Testkit, WAIT};
    pub use hermitty_core::events::CommandRecord;
    pub use hermitty_core::layout::{PaneId, TabId, WindowId};
    pub use hermitty_core::plugins::{
        CoreEvent, Invocation, PaneSnapshot, PanelContent, PanelModel, PluginRequest, PluginState,
        StatusSegment, UiEvent,
    };
    pub use hermitty_plugin_api::TrustLevel;
}

/// Builds the Rust plugin in `project` (a directory with `Cargo.toml`) with
/// `cargo build --release --target wasm32-wasip2` and returns the
/// component's path.
///
/// The build uses its own target directory, `<project>/target/plugin-test`,
/// because the `cargo test` that runs this helper holds the lock of the
/// project's normal one.
pub fn build_rust_component(project: impl AsRef<Path>) -> Result<PathBuf, String> {
    let project = project.as_ref();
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
pub fn build_go_component(project: impl AsRef<Path>) -> Result<PathBuf, String> {
    let project = project.as_ref();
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
