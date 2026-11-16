# plugin-package fuzzing

cargo-fuzz project for the package archive reader (`docs/specs/plugins.md`
sections 7.6 and 14.2), laid out like `crates/vt-core/fuzz`. It declares its
own workspace, so the repository's `cargo`, `cargo deny` and `just ci` never
see libFuzzer.

```text
fuzz/
  Cargo.toml              libFuzzer binary, own [workspace]
  fuzz_targets/archive.rs two-line entry point
  seeds/archive/          committed seeds (regenerate: see below)
  regressions/archive/    committed minimised crashers
  corpus/ artifacts/      working files, not committed
```

## Target

| Target | Input | Checks |
|---|---|---|
| `archive` | arbitrary bytes | `archive::fuzz_check`: `scan` of the bytes as a package and of the bytes wrapped in gzip (so the tar layer is reached without valid compression) never panics and stays inside the limits; what is accepted re-packs with `pack` and scans again |

The body lives in the library (`hermitty_plugin_package::archive::fuzz_check`),
so the stable test `crates/plugin-package/tests/archive_hostile.rs`
(`fuzz_corpus_replays`) replays `seeds/` and `regressions/` in every CI run
without a harness crate, next to a 20 000-input deterministic mutation run.

## Commands

From `crates/plugin-package`. The installed nightly may be older than the
workspace `rust-version`; `RUSTC_BOOTSTRAP=1` enables the nightly flags on the
pinned toolchain, as `scripts/fuzz.sh` does for vt-core.

```sh
RUSTC_BOOTSTRAP=1 cargo fuzz build --sanitizer none archive
# 4 workers for 120 s (about 8 CPU-minutes)
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none archive \
    fuzz/corpus/archive fuzz/seeds/archive -- -fork=4 -max_total_time=120 -rss_limit_mb=2048
# Regenerate the seeds
cargo test -p hermitty-plugin-package --test archive_hostile -- --ignored write_fuzz_seeds
```

A crash lands in `fuzz/artifacts/archive/`; minimise it
(`cargo fuzz tmin archive <file>`) and commit it under `regressions/archive/`.
