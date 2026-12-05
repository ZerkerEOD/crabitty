//! Precompiles the probe's small component, as the plugin tool does, into
//! the file named by the first argument.

mod engine;

use std::process::ExitCode;

fn main() -> ExitCode {
    let Some(out) = std::env::args().nth(1) else {
        eprintln!("usage: wasm-compile OUT.cwasm");
        return ExitCode::from(2);
    };
    let engine = match wasmtime::Engine::new(&engine::config()) {
        Ok(e) => e,
        Err(e) => {
            println!("FACT wasm compile: no answer (engine: {e})");
            return ExitCode::from(1);
        }
    };
    match engine.precompile_component(engine::COMPONENT.as_bytes()) {
        Ok(bytes) => match std::fs::write(&out, &bytes) {
            Ok(()) => {
                println!("FACT wasm compile: ok, {} bytes", bytes.len());
                ExitCode::SUCCESS
            }
            Err(e) => {
                println!("FACT wasm compile: no answer (write {out}: {e})");
                ExitCode::from(1)
            }
        },
        Err(e) => {
            println!("FACT wasm compile: no answer ({e:#})");
            ExitCode::from(1)
        }
    }
}
