# Plugin SDKs

| Directory | What |
|---|---|
| `rust/` | Rust SDK for component plugins (crate `crabitty-plugin-sdk`): template, examples, conformance plugin |
| `go/` | Go SDK (module `github.com/ZerkerEOD/crabitty/sdk/go`, Apache-2.0): component plugins (`plugin`, `host/...`) and service plugins (`service`), templates for both |

Choose a tier and start with the author documentation in `docs/plugins/` (getting started in
Rust and in Go, the manifest, capabilities, the API reference, testing, packaging, publishing).
In short: write a **component plugin** (Rust or Go, WebAssembly, runs in the terminal's sandbox)
unless you need brokered file access or program runs, which only **service plugins** (native, OS
sandbox; Go) have.

Both SDKs are generated from the same WIT files (`crates/plugin-api/wit`, the API's source of
truth) and are checked by the same conformance script (`crates/plugin-testkit/tests/conformance.rs`).
