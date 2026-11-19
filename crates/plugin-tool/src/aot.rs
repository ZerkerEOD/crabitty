//! `compile` and `gc`: the AOT cache side of the tool (plugins spec 4.3).
//!
//! - `compile IN.wasm OUT.cwasm`: compiles a component with Cranelift and
//!   the host's exact engine configuration
//!   (`crabitty_plugin_host::runtime::engine_config`), writing `OUT`
//!   atomically. The GUI runs this as a subprocess on a cache miss and
//!   seals the result with its sidecar hash; the GUI itself links no
//!   compiler.
//! - `gc --cache DIR`: removes artefacts of other engine fingerprints and
//!   of components no longer in the manifest index (`DIR` is the
//!   application's cache directory, holding `plugins/index.bin` and
//!   `plugins/aot/`). Without a readable index nothing is removed.

use std::path::Path;
use std::process::ExitCode;

use crabitty_plugin_api::index::ManifestIndex;
use crabitty_plugin_host::aot::AotCache;
use crabitty_plugin_host::runtime::{engine_config, fingerprint};

/// Largest component accepted.
const MAX_COMPONENT: u64 = 64 << 20;

/// Compiles bytes of a component into a `.cwasm`.
pub fn compile_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let engine = wasmtime::Engine::new(&engine_config()).map_err(|e| e.to_string())?;
    engine
        .precompile_component(bytes)
        .map_err(|e| format!("not a valid component: {e}"))
}

fn compile_file(input: &Path, output: &Path) -> Result<(), String> {
    let md = std::fs::metadata(input).map_err(|e| format!("{}: {e}", input.display()))?;
    if md.len() > MAX_COMPONENT {
        return Err(format!("{}: larger than 64 MiB", input.display()));
    }
    let bytes = std::fs::read(input).map_err(|e| format!("{}: {e}", input.display()))?;
    let out = compile_bytes(&bytes)?;
    let tmp = output.with_extension("tmp");
    std::fs::write(&tmp, &out).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, output).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", output.display())
    })
}

/// `compile IN OUT`.
pub fn compile(args: &[String]) -> ExitCode {
    let [input, output] = args else {
        eprintln!("usage: compile IN.wasm OUT.cwasm");
        return ExitCode::from(2);
    };
    match compile_file(Path::new(input), Path::new(output)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

/// `gc --cache DIR`.
pub fn gc(args: &[String]) -> ExitCode {
    let [flag, dir] = args else {
        eprintln!("usage: gc --cache DIR");
        return ExitCode::from(2);
    };
    if flag != "--cache" {
        eprintln!("usage: gc --cache DIR");
        return ExitCode::from(2);
    }
    let plugins = Path::new(dir).join("plugins");
    let index = match ManifestIndex::read(&plugins.join("index.bin")) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{e}; nothing removed");
            return ExitCode::from(1);
        }
    };
    let live: Vec<[u8; 32]> = index.entries.iter().map(|e| e.entry_sha256).collect();
    match AotCache::new(plugins.join("aot")).gc(&live, fingerprint()) {
        Ok(removed) => {
            for r in &removed {
                println!("removed {r}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

/// The installer's AOT step (spec 4.3): compiles a freshly installed
/// component into the cache with this tool's compiler and seals it with the
/// sidecar hash the host checks, so the first activation finds it. The
/// cache is never required: a failure leaves the install standing and the
/// host compiles on its cache miss.
#[derive(Debug)]
pub struct InstallAot {
    cache: AotCache,
}

impl InstallAot {
    /// The cache of the store.
    pub fn new(layout: &crabitty_plugin_package::store::Layout) -> Self {
        Self {
            cache: AotCache::new(layout.aot_dir()),
        }
    }
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in b.chunks(2).enumerate() {
        let v = std::str::from_utf8(pair).ok()?;
        out[i] = u8::from_str_radix(v, 16).ok()?;
    }
    Some(out)
}

impl crabitty_plugin_package::installer::AotHook for InstallAot {
    fn compile(&self, component: &Path, sha256_hex: &str) -> Result<(), String> {
        let component_hash = unhex32(sha256_hex).ok_or_else(|| "bad component hash".to_owned())?;
        let key = crabitty_plugin_host::aot::AotKey {
            component: component_hash,
            fingerprint: fingerprint(),
        };
        std::fs::create_dir_all(self.cache.dir()).map_err(|e| e.to_string())?;
        compile_file(component, &self.cache.artefact(&key))?;
        self.cache.seal(&key).map_err(|e| format!("{e:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_what_the_runtime_only_host_loads() {
        let hello =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-testkit/fixtures/hello.wasm");
        let dir = std::env::temp_dir().join(format!("tool-compile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = AotCache::new(&dir);
        let bytes = std::fs::read(&hello).unwrap();
        let key = crabitty_plugin_host::aot::AotKey {
            component: crabitty_plugin_host::aot::sha256(&bytes),
            fingerprint: fingerprint(),
        };
        compile_file(&hello, &cache.artefact(&key)).unwrap();
        cache.seal(&key).unwrap();
        let engine = wasmtime::Engine::new(&engine_config()).unwrap();
        assert!(cache.load(&engine, &key).is_ok());
        // Garbage in: an error, no output.
        std::fs::write(dir.join("bad.wasm"), b"not wasm").unwrap();
        assert!(compile_file(&dir.join("bad.wasm"), &dir.join("bad.cwasm")).is_err());
        assert!(!dir.join("bad.cwasm").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
