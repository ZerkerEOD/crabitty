# plugin-api fuzzing

cargo-fuzz project for the plugin manifest parser (`docs/specs/plugins.md` sections 5.6 and
14.2), laid out like `crates/vt-core/fuzz` and `crates/plugin-package/fuzz`. It declares its own
workspace, so the repository's `cargo`, `cargo deny` and `just ci` never see libFuzzer.

```text
fuzz/
  Cargo.toml               libFuzzer binary, own [workspace]
  fuzz_targets/manifest.rs entry point; includes ../tests/fuzz_body/mod.rs
  seeds/manifest/          committed seeds
  regressions/manifest/    committed minimised crashers
  corpus/ artifacts/       working files, not committed
```

## Target

| Target | Input | Checks |
|---|---|---|
| `manifest` | arbitrary bytes as `plugin.toml` | `Manifest::parse` never panics; over 64 KiB is always refused; parsing is deterministic; an accepted manifest's shown strings carry no control or bidirectional-formatting characters and it survives a manifest-index round trip unchanged |

The body lives in `tests/fuzz_body/mod.rs` (the crate's library is not changed for the fuzzer), so
the stable test `tests/manifest_fuzz_replay.rs` (`fuzz_seeds_and_regressions_replay`) replays
`seeds/` and `regressions/` in every CI run (`just fuzz-regressions`), next to the 20 000-input
deterministic mutation run of `tests/hostile_manifest.rs`.

## Commands

From `crates/plugin-api`. The installed nightly may be older than the workspace `rust-version`;
`RUSTC_BOOTSTRAP=1` enables the nightly flags on the pinned toolchain, as `scripts/fuzz.sh` does
for vt-core.

```sh
RUSTC_BOOTSTRAP=1 cargo fuzz build --sanitizer none manifest
# 4 workers for 150 s (about 10 CPU-minutes)
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none manifest \
    fuzz/corpus/manifest fuzz/seeds/manifest -- -fork=4 -max_total_time=150 -rss_limit_mb=2048
# Regenerate the hand-written seeds (the shipped-*.toml seeds are copies of
# the repository's plugin.toml files)
cargo test -p hermitty-plugin-api --test manifest_fuzz_replay -- --ignored write_fuzz_seeds
```

A crash lands in `fuzz/artifacts/manifest/`; minimise it (`cargo fuzz tmin manifest <file>`) and
commit it under `regressions/manifest/`.
