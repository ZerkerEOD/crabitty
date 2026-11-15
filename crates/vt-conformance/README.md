# vt-conformance

Test-only conformance rig for the VT engine (spec section 9 item 18; ADR 0101, ADR 0118).
`publish = false`. It must never become a dependency of a product crate: it pulls in
`wasmtime` and an HTTP client. CI checks this with `cargo tree` (see `.github/workflows/ci.yml`).

## What works (Phase 0)

- **Engine interface.** `hermitty-vt-core` defines the `Engine` test trait, `NullEngine`, and
  (Phase 1) implements the trait for its `Terminal`. Methods added in Phase 1 (events, title,
  scrollback, hyperlinks, key/mouse/paste/focus encoding) default to "unsupported". The rig
  drives every engine through that trait; `--engine vt-core` selects our engine with
  `conformance_config` (DECRQCRA enabled). See `docs/specs/vt-core.md`.
- **Oracle.** libghostty-vt 1.0.1, the official prebuilt `ghostty-vt-1.0.1.wasm`, runs under
  `wasmtime` (no imports, no WASI) and implements the same trait (`src/ghostty.rs`). Replies
  such as CPR are captured by registering a host function in the module's function table as
  the `WRITE_PTY` callback. Struct layouts are checked at run time against the module's own
  `ghostty_type_json()`.
- **Pinning.** `oracles.toml` pins the URL, size, SHA-256 and the publisher's minisign key.
- **Differential runner.** `src/diff.rs` replays each corpus case into the oracle and a candidate
  engine and compares normalised snapshots at every checkpoint. It compares size, cursor
  (position, pending wrap, visibility), active screen, parser ground, 13 tracked modes, reply
  bytes, row soft-wrap flags, and each cell's text, width, colours, attributes and underline.
  `corpus/allow.toml` holds explained, spec-cited exceptions. It is empty for now.
- **Starter corpus.** Ten hand-written cases in `corpus/basic/`: plain text, C0 controls, SGR,
  cursor movement, erase, scroll region, auto-wrap, alternate screen, wide characters, and
  device status. They were written from ECMA-48 and xterm ctlseqs. No test data comes from any
  terminal's repository.

## Commands

```sh
# Download the pinned oracle into the user cache, never into git. This is the only network use.
# It verifies the minisign signature on SHA256SUMS with the pinned key, checks that the signed
# list names the pinned hash, then checks the downloaded file's size and SHA-256.
cargo run -p hermitty-vt-conformance -- fetch-oracle
# Or install a copy you already have. The copy is verified against the pin.
cargo run -p hermitty-vt-conformance -- fetch-oracle --from ./ghostty-vt-1.0.1.wasm

cargo run -p hermitty-vt-conformance -- oracle-status

# Phase 0 exit evidence: NullEngine against the oracle. This prints the report and exits 1.
cargo run -p hermitty-vt-conformance -- diff --engine null
# Sanity check: the oracle against itself. Exits 0.
cargo run -p hermitty-vt-conformance -- diff --engine oracle
# Our engine against the oracle (Phase 1; exits 1 until the engine conforms).
cargo run -p hermitty-vt-conformance -- diff --engine vt-core
```

The cache lives at `<user cache dir>/<brand dir>/conformance/oracles/`. That is
`~/.cache/hermitty/...` on Linux and `%LOCALAPPDATA%\hermitty\...` on Windows. The environment
variable `HERMITTY_VT_ORACLE` (the brand's binary name in upper case, plus `_VT_ORACLE`) can point
at a file elsewhere. That file is still hash-checked. A file that is present but fails
verification is an error, never a silent skip.

Tests that need the oracle print `SKIP: …` and pass when it is absent, so `cargo test` works
offline. `null_engine_fails_conformance` in `tests/conformance.rs` asserts that the rig detects
NullEngine's divergences in every case.

## Corpus format

Each case is a directory holding `case.toml` (schema 1: id, description with spec references,
size, provenance, licence, tags, `oracle = true|false`, and `[[event]]` entries at byte offsets:
`checkpoint` or `resize`) and `stream.bin` (the exact bytes). A checkpoint named `end` is implied
at the end of the stream. Cases must stay under 1 MiB. The comment block in each `case.toml`
shows the stream as escaped text for review; `stream.bin` is authoritative.

Normalisation: a cell holding a single space counts as an empty cell. A mode the oracle does not
know is not compared. Modes the candidate does not know are reported as one divergence.

## Clean-room rule

When the oracle and our engine disagree, decide from the specifications (ECMA-48, DEC STD 070,
xterm ctlseqs, the Kitty protocol docs), never from Ghostty's source. Record intended
differences in `corpus/allow.toml` with a reason and a spec reference. The adapter uses only the
published C API headers of libghostty-vt 1.0.1.

## esctest2 and vttest: not integrated yet (stub)

These suites are external tools. They are **never vendored, copied or bundled** into this
Apache-2.0 tree. esctest2 is GPL-2.0. vttest is under an MIT-X11-style licence. They are fetched
into the user cache and run as separate processes over a PTY (ADR 0118).

Planned pinning, in `crates/vt-conformance/externals.toml` (not yet created). Each entry records
the name, upstream repository, full commit SHA, archive SHA-256 and licence:

| Tool | Upstream | Commit (report 18) | Licence |
|---|---|---|---|
| esctest2 | https://github.com/ThomasDickey/esctest2 | `2798f12149a19c3295e9b4853ab2da4b2eff1b2b` | GPL-2.0 |
| vttest 2.7-20251205 | https://github.com/ThomasDickey/vttest-snapshots | `0229d7171a8574a2bf406c6ce14549f65d810e51` | MIT-X11 |

The fetch would download `https://github.com/<owner>/<repo>/archive/<sha>.tar.gz`, check the
archive SHA-256, and unpack it into `<cache>/conformance/<name>-<sha>/`. vttest would also be
built there. The archive hashes have not been recorded yet. The first fetch must record them,
and they must be checked against a second download.

Remaining work for Phase 1:

1. `externals.toml`, plus a `fetch-externals` command that works like `fetch-oracle`.
2. A CI check that rejects any esctest2 or vttest file inside the repository.
3. A Unix PTY bridge: run the suite on the slave side, feed master output into `Engine::feed`,
   write `Engine::take_replies` back to the master, and set the size with `TIOCSWINSZ`. This needs
   a PTY crate or `unsafe` termios calls in a crate that opts in under the AGENTS.md rules. That
   choice is still open.
4. An esctest2 runner (`--expected-terminal=xterm --max-vt-level=5 --timeout=0.2 --logfile=…`)
   that parses the log and enforces a ratcheting expected-failure list
   (`conformance/esctest-expect.toml`: test, reason, spec reference). esctest2 reads the screen
   through DSR, CPR and DECRQCRA, so implement those first.
5. A vttest runner that replays a committed menu-navigation file (`vttest -c`), takes a snapshot at
   each pause (parser at ground, PTY idle, no pending output), and compares against reviewed
   goldens. Menu 5 (keyboard) is excluded. It runs nightly, pending the owner's decision on
   section 11.
6. Grow the `Engine` trait (events, scrollback, hyperlinks, key, mouse and paste encoding) and the
   snapshot to match. Add importers for asciicast v2/v3 (lossy) and `script -O/-T` (exact).
7. A weekly native-build oracle job (Zig 0.17) to measure wasm/native divergence (ADR 0101).
8. Cases with `oracle = false` are skipped today. Golden-snapshot comparison for them is still to
   be built.
