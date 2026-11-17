# config fuzzing

cargo-fuzz project for the config crate, laid out like `crates/plugin-api/fuzz`. It declares its
own workspace, so the repository's `cargo`, `cargo deny` and `just ci` never see libFuzzer.

```text
fuzz/
  Cargo.toml                  libFuzzer binary, own [workspace]
  fuzz_targets/config_file.rs entry point; includes ../tests/fuzz_body/mod.rs
  seeds/config_file/          committed seeds
  regressions/config_file/    committed minimised crashers
  corpus/ artifacts/          working files, not committed
```

## Target

| Target | Input | Checks |
|---|---|---|
| `config_file` | arbitrary bytes as a config file (`config.toml`, `local.toml`), as a managed document (supporter-services spec 12) and as the lossless editor's input | nothing panics; an accepted file validates, survives the startup snapshot unchanged and holds no service address with a credential; an accepted managed document sets only the managed `[notify]` keys; an edit the editor accepts produces a file that loads |

The body lives in `tests/fuzz_body/mod.rs`, so the stable test `tests/config_fuzz_replay.rs`
replays `seeds/` and `regressions/` in every CI run, next to the deterministic generators of
`src/fuzz.rs` and `tests/edit_fuzz.rs`.

## Commands

From `crates/config`. The installed nightly may be older than the workspace `rust-version`;
`RUSTC_BOOTSTRAP=1` enables the nightly flags on the pinned toolchain.

```sh
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none config_file \
    fuzz/corpus/config_file fuzz/seeds/config_file -- -max_total_time=600 -rss_limit_mb=2048
# Regenerate the hand-written seeds
cargo test -p hermitty-config --test config_fuzz_replay -- --ignored write_fuzz_seeds
```

A crash lands in `fuzz/artifacts/config_file/`; minimise it (`cargo fuzz tmin config_file <file>`)
and commit it under `regressions/config_file/`.
