# vt-core fuzzing

cargo-fuzz project for the VT engine (spec `docs/specs/vt-core.md`, section 7).
It declares its own workspace, so the repository's `cargo`, `cargo deny` and
`just ci` never see libFuzzer.

```text
fuzz/
  Cargo.toml          libFuzzer binaries (one per target), own [workspace]
  fuzz_targets/*.rs   two-line entry points
  harness/            target bodies and invariant checks (depends on vt-core only)
    tests/replay.rs   replays seeds/ and regressions/ on stable
    examples/make_seeds.rs  regenerates seeds/
  seeds/<target>/     committed seed corpus
  regressions/<target>/  committed minimised crashers (failing inputs)
  vt.dict             libFuzzer dictionary of escape-sequence tokens
  corpus/ artifacts/ logs/   working files, not committed
```

## Targets

| Target | Input | Checks |
|---|---|---|
| `parser` | config byte + raw bytes into `Parser` | `Perform` contract: no controls printed, param/intermediate caps, final ranges, OSC payload UTF-8 without controls, DCS data only between hook and unhook, VT52 actions only in VT52 mode, string caps, tail empty at ground |
| `split` | config, up to 7 split offsets, stream | parser actions independent of chunking; parser-tail replay gives the same actions; `Terminal` whole vs chunked vs save/restore at a split point: equal `digest()` and `save_state()` |
| `terminal` | 4-byte config header, segments split by `FF FE`, each starting with a resize/reset selector | grid invariants through the read API after every segment, reply and event caps, clipboard answers, damage clearing, save/restore round trip (full and paged history) |
| `osc` | policy byte, records `[selector][payload]` split by `FF FE` | OSC handlers via `ESC ] Ps ; Pt`: title/URI/cwd/notification/clipboard caps and policies, outstanding read cap, Deny policies |
| `grid_ops` | size, then 40 kinds of grid operation as control sequences | invariants after every operation |
| `reflow` | size, then content and resize operations | spec 6: clamped size, cursor inside, pending wrap cleared, full damage, epoch +1, logical-line text unchanged, cursor offset unchanged after widen-and-narrow-back |
| `restore` | a structured `SavedState` (version 6 charges and deferred image data included) | restore never panics; an accepted state satisfies structural invariants, re-saves and restores to the same state, takes bytes and resizes |
| `graphics` | config byte, then operations: structured and raw graphics commands, plausible (chunked) transmissions, scroll/margin/clear/screen/reset sequences, resizes, decode completions, aborts, save/restore | image limits (count, placements, memory), placements name stored images and lie on rows the grid has, graphics replies well-formed and printable, every save restores and re-saves equal (inline-images spec 11) |
| `history_prepend` | `terminal`'s header, a stream, how much history a snapshot keeps, then operations: honest pages, pages with fuzzed changes, the same bytes or resize on both (remote-sessions spec 6.6) | `prepend_history` never panics; a refused page changes nothing; an accepted one adds at most its rows within the local caps and keeps the grid invariants; an honest page is never refused; a mirror given only honest pages, bytes and resizes, once paged completely, saves what the daemon saves |
| `restore_display` | `restore`'s structured `SavedState`, a revision byte, then deferred image data | display-mode restore never panics, accepts whatever an exact restore accepts (same result) and any revision; an accepted state keeps the invariants, re-saves and restores in both modes to the same state; down-converted saves (5 and 4) restore; supplied image data never changes the memory charge; its history pages prepend (remote-sessions spec 6.5) |
| `input` | `InputModes`, then key/mouse/focus/paste events | determinism, append-only, paste cannot inject (no ESC/C0/DEL/C1 inside the brackets), focus only with 1004, no releases in legacy mode, mouse only with tracking, default encoding drops coordinates past 223 |

`grid/ops.rs` and the OSC handlers are crate-internal, so `grid_ops` and `osc`
drive them through the control sequences that reach them.

## Commands

All from the repository root unless noted. Tools are in `~/.cargo/bin`.

```sh
# Build every target. The installed nightly (1.94, 2025-12) is older than the
# workspace rust-version (1.99), so use the pinned toolchain with nightly flags
# enabled; with a nightly >= 1.99, `cargo +nightly fuzz build` works instead.
cd crates/vt-core && RUSTC_BOOTSTRAP=1 cargo fuzz build --sanitizer none

# Run one target for 60 s with the seeds and the dictionary
cd crates/vt-core && RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none parser \
    fuzz/corpus/parser fuzz/seeds/parser -- -dict=fuzz/vt.dict -max_total_time=60

# Every target, 4 CPU-hours each (Phase 1 requirement), all cores; minimises
# any crash into fuzz/regressions/<target>/ and exits non-zero
scripts/fuzz.sh
scripts/fuzz.sh --cpu-seconds 86400          # spec 13: 24 CPU-hours on the exit candidate
scripts/fuzz.sh --cpu-seconds 60 --jobs 8    # smoke test: 60 s per target
scripts/fuzz.sh --targets "osc restore" --sanitizer address

# Replay seeds and regressions on stable (what CI should run)
cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml

# Reproduce one failing input
cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml   # names the file
cd crates/vt-core && RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none <target> fuzz/regressions/<target>/<file>

# Regenerate the seed corpus (after changing a target's input format)
cargo run --manifest-path crates/vt-core/fuzz/harness/Cargo.toml --example make_seeds
```

`--sanitizer none` is the default in `scripts/fuzz.sh`: vt-core and the harness
forbid `unsafe`, so AddressSanitizer can only find bugs in std; it costs 2 to 4
times the executions. Overflow checks and debug assertions stay on.

## When a target fails

A failure is a vt-core bug or a spec ambiguity. Fix the engine, or, if the
spec is unclear, amend the spec and then the check in `harness/src/check.rs`
(each assertion names its spec rule). Commit the minimised input under
`regressions/<target>/` with the fix, so `cargo test` keeps checking it.

## Licences

`libfuzzer-sys` 0.4.13: `(MIT OR Apache-2.0) AND NCSA` (the NCSA part covers
the bundled LLVM libFuzzer runtime). It pulls `arbitrary` (MIT OR Apache-2.0)
and `cc` (MIT OR Apache-2.0) at build time. NCSA is permissive but not on
`deny.toml`'s allow-list; this crate is outside the workspace that
`cargo deny` checks, and nothing here ships.
