# config fuzzing

cargo-fuzz project for the config crate, laid out like `crates/plugin-api/fuzz`. It declares its
own workspace, so the repository's `cargo`, `cargo deny` and `just ci` never see libFuzzer.

```text
fuzz/
  Cargo.toml                  libFuzzer binary, own [workspace]
  fuzz_targets/config_file.rs entry point; includes ../tests/fuzz_body/mod.rs
  fuzz_targets/layout_file.rs entry point; includes ../tests/layout_fuzz_body/mod.rs
  fuzz_targets/layout_trust.rs entry point; includes ../tests/trust_fuzz_body/mod.rs
  fuzz_targets/account_forms.rs entry point; includes ../tests/account_fuzz_body/mod.rs
  fuzz_targets/fill_in.rs     entry point; includes ../tests/fill_in_fuzz_body/mod.rs
  seeds/<target>/             committed seeds
  regressions/<target>/       committed minimised crashers
  corpus/ artifacts/          working files, not committed
```

## Targets

| Target | Input | Checks |
|---|---|---|
| `config_file` | arbitrary bytes as a config file (`config.toml`, `local.toml`), as a managed document (supporter-services spec 12) and as the lossless editor's input | nothing panics; an accepted file validates, survives the startup snapshot unchanged and holds no service address with a credential; an accepted managed document sets only the managed `[notify]` keys; an edit the editor accepts produces a file that loads |
| `layout_file` | arbitrary bytes as a layout file, read as one of the user's own layouts and as a project's file | nothing panics; a refusal is one to twenty errors whose sentences hold no raw control or format character; an accepted layout is within every limit of the format; the text shown before a file is trusted holds no raw control or format character; the writer's text reads back as the same layout, with and without "was running" comments |
| `layout_trust` | arbitrary bytes as the list of trusted layout files, as they are and as the records behind a header that fits them (the header holds a hash of the records, which a fuzzer cannot guess) | nothing panics; a refusal is "too large", "newer version" or "damaged", with a sentence that holds no raw control or format character; an accepted list is within its bounds (256 records, 4096 bytes a path); every path in it is shown on one line without a raw control or format character; written back, the list reads as the same records |
| `account_forms` | arbitrary bytes as text, split at the first NUL byte into two account entries of `[sharing]` (or of `--of ACCOUNT`), each read by the rules of Linux and macOS and by those of Windows | nothing panics; a refusal by form is the same refusal from the list's and the client's checks; an accepted entry is refused by them only for root, for SYSTEM or for a security identifier that is not one person's account, and root and SYSTEM are refused by both; an accepted entry is within its limit and of the form its kind says; on Windows an entry in upper or lower case is accepted, refused and compared as it is, and two spellings of one account are treated alike; an account identifier shows as text that reads back as the same identifier |
| `fill_in` | arbitrary bytes as a config file, filled in from the reference config file (the shipped example with its keys commented out) and, when the bytes hold a NUL, the part before it filled in from the part after it as a reference of its own | nothing panics; filling in twice is filling in once; every byte of the file is still there, in order; the file loads to the same configuration with the same warnings, or is refused with the same errors |

The body of `config_file` lives in `tests/fuzz_body/mod.rs`, so the stable test
`tests/config_fuzz_replay.rs` replays its `seeds/` and `regressions/` in every CI run, next to the
deterministic generators of `src/fuzz.rs` and `tests/edit_fuzz.rs`. The body of `layout_file` lives
in `tests/layout_fuzz_body/mod.rs` and is replayed by `tests/layout_fuzz_replay.rs` in the same way,
the body of `layout_trust` lives in `tests/trust_fuzz_body/mod.rs` and is replayed by
`tests/trust_fuzz_replay.rs`, and the body of `account_forms` lives in
`tests/account_fuzz_body/mod.rs` and is replayed by `tests/account_fuzz_replay.rs`. The seeds of
`account_forms` are plain text files written by hand. The body of `fill_in` lives in
`tests/fill_in_fuzz_body/mod.rs` and is replayed by `tests/config_fuzz_replay.rs`, next to the
deterministic fill-in properties of `src/fuzz.rs`; its seeds are written by hand too.

## Commands

From `crates/config`. The installed nightly may be older than the workspace `rust-version`;
`RUSTC_BOOTSTRAP=1` enables the nightly flags on the pinned toolchain.

```sh
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none config_file \
    fuzz/corpus/config_file fuzz/seeds/config_file -- -max_total_time=600 -rss_limit_mb=2048
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none layout_file \
    fuzz/corpus/layout_file fuzz/seeds/layout_file -- -max_total_time=600 -rss_limit_mb=2048
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none layout_trust \
    fuzz/corpus/layout_trust fuzz/seeds/layout_trust -- -max_total_time=600 -rss_limit_mb=2048
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none account_forms \
    fuzz/corpus/account_forms fuzz/seeds/account_forms -- -max_total_time=600 -rss_limit_mb=2048
RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none fill_in \
    fuzz/corpus/fill_in fuzz/seeds/fill_in -- -max_total_time=600 -rss_limit_mb=2048
# Regenerate the hand-written seeds
cargo test -p crabitty-config --test config_fuzz_replay -- --ignored write_fuzz_seeds
cargo test -p crabitty-config --test layout_fuzz_replay -- --ignored write_layout_fuzz_seeds
cargo test -p crabitty-config --test trust_fuzz_replay -- --ignored write_trust_fuzz_seeds
```

A crash lands in `fuzz/artifacts/<target>/`; minimise it (`cargo fuzz tmin <target> <file>`)
and commit it under `regressions/<target>/`.
