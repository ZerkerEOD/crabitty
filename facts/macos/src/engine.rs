//! The engine configuration of the product's plugin host
//! (`crates/plugin-host/src/runtime.rs`, `engine_config`). The compiler and
//! the loader must agree on it, or the precompiled component does not load.

pub fn config() -> wasmtime::Config {
    let mut c = wasmtime::Config::new();
    c.wasm_component_model(true);
    c.epoch_interruption(true);
    c.consume_fuel(false);
    c
}

/// A component with one export, `answer`, that returns 42.
#[allow(dead_code)]
pub const COMPONENT: &str = r#"
(component
  (core module $m
    (func (export "f") (result i32) i32.const 42))
  (core instance $i (instantiate $m))
  (func (export "answer") (result u32)
    (canon lift (core func $i "f"))))
"#;
