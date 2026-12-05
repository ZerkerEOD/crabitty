//! Loads a precompiled component with `Component::deserialize`, as the
//! product's plugin host does, and calls its `answer` export. Built without
//! a compiler. The workflow signs copies of this program with the hardened
//! runtime and different entitlements and runs each one.

mod engine;

use std::process::ExitCode;

fn main() -> ExitCode {
    let tag = std::env::args().nth(2).unwrap_or_else(|| "plain".into());
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: wasm-load IN.cwasm [TAG]");
        return ExitCode::from(2);
    };
    let step = |name: &str, answer: &str| {
        println!("FACT wasm load {tag} {name}: {answer}");
    };
    let engine = match wasmtime::Engine::new(&engine::config()) {
        Ok(e) => e,
        Err(e) => {
            step("engine", &format!("failed: {e:#}"));
            return ExitCode::from(1);
        }
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            step("read", &format!("failed: {e}"));
            return ExitCode::from(1);
        }
    };
    // SAFETY: the bytes were made by `wasm-compile` of this same project in
    // this same run, with the same wasmtime version and configuration.
    let component = match unsafe { wasmtime::component::Component::deserialize(&engine, &bytes) } {
        Ok(c) => c,
        Err(e) => {
            step("deserialize", &format!("failed: {e:#}"));
            return ExitCode::from(1);
        }
    };
    step("deserialize", "ok");
    let mut store = wasmtime::Store::new(&engine, ());
    // Epoch interruption is on, as in the product: without a deadline the
    // first check would trap.
    store.set_epoch_deadline(1_000_000);
    let linker = wasmtime::component::Linker::<()>::new(&engine);
    let instance = match linker.instantiate(&mut store, &component) {
        Ok(i) => i,
        Err(e) => {
            step("instantiate", &format!("failed: {e:#}"));
            return ExitCode::from(1);
        }
    };
    step("instantiate", "ok");
    let func = match instance.get_typed_func::<(), (u32,)>(&mut store, "answer") {
        Ok(f) => f,
        Err(e) => {
            step("lookup", &format!("failed: {e:#}"));
            return ExitCode::from(1);
        }
    };
    match func.call(&mut store, ()) {
        Ok((v,)) => {
            step("call", &format!("returned {v}"));
            ExitCode::SUCCESS
        }
        Err(e) => {
            step("call", &format!("failed: {e:#}"));
            ExitCode::from(1)
        }
    }
}
