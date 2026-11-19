# vt-conformance

Test-only conformance rig for the VT engine (spec section 9 item 18; ADR 0101, ADR 0118;
work package H in `docs/specs/vt-core.md` section 12). `publish = false`. It must never become a
dependency of a product crate: it pulls in `wasmtime` and an HTTP client. CI checks this with
`cargo tree` (see `.github/workflows/ci.yml`).

All commands below are `cargo run -p crabitty-vt-conformance -- <command>`. Engines are
`null` (`NullEngine`), `oracle` (libghostty-vt 1.0.1 wasm) and `vt-core` (our `Terminal` with
`conformance_config`, which enables DECRQCRA). Exit codes: 0 ok, 1 the check failed, 2 the run
could not happen here (something not fetched, no python3, no PTY).

## Parts

| Part | Files | What it does |
|---|---|---|
| Oracle | `oracles.toml`, `src/store.rs`, `src/ghostty.rs` | Pinned, signature-checked libghostty-vt wasm under `wasmtime`. Answers replies through `WRITE_PTY`, XTWINOPS size queries through the `SIZE` callback (as a window would), and reports title and scrollback length. |
| External suites | `externals.toml`, `src/externals.rs` | esctest2 and vttest pinned by commit and archive SHA-256, fetched into the user cache, vttest built there. Never vendored; a test fails if their files appear in the tree. |
| PTY bridge | `src/pty.rs` | Runs a program on a pseudo-terminal whose other side is an `Engine`. Safe `rustix` PTY/termios/poll calls (`unsafe` stays forbidden). Replies are written back right after each read, so programs that query the terminal get answers at once. Unix only; a stub on other platforms (a ConPTY backend can slot in). |
| esctest2 runner | `src/esctest.rs`, `esctest-expect.toml` | Runs esctest2 (`--expected-terminal=xterm --max-vt-level=5 --options xtermWinopsEnabled`), parses per-test outcomes from its log, writes JSON, enforces the ratchet. |
| vttest replay | `src/vttest.rs`, `vttest/script.toml`, `vttest/goldens/` | Drives vttest menus 1–4 and 6–11 with scripted keystrokes, snapshots the engine at every pause, compares with goldens. |
| Corpus | `corpus/`, `src/corpus.rs`, `src/diff.rs`, `src/expect.rs` | Differential cases (engine vs oracle) with specification expectations (engine vs spec). |
| Recorder | `src/record.rs` | Records a real program's output from a PTY into a corpus case. |

## Commands

```sh
# --- fetch (the only network use; everything lands in the user cache) -------------------
cargo run -p crabitty-vt-conformance -- fetch-oracle       # signature + SHA-256 checked
cargo run -p crabitty-vt-conformance -- fetch-externals    # esctest2 + vttest, SHA-256 checked;
                                                           # builds vttest with cc/gcc/clang + make
# Offline install: put esctest2.tar.gz and vttest.tar.gz (the pinned archives) in a directory.
cargo run -p crabitty-vt-conformance -- fetch-externals --from ./archives

# --- differential corpus --------------------------------------------------------------
cargo run -p crabitty-vt-conformance -- diff --engine null      # exits 1 (Phase 0 evidence)
cargo run -p crabitty-vt-conformance -- diff --engine oracle    # oracle vs itself, exits 0
cargo run -p crabitty-vt-conformance -- diff --engine vt-core   # exits 1 until vt-core conforms
cargo run -p crabitty-vt-conformance -- expect --engine oracle  # oracle vs spec; exits 0 while every
                                                                # mismatch is in oracle-deviations.toml
cargo run -p crabitty-vt-conformance -- expect --engine vt-core
cargo run -p crabitty-vt-conformance -- show-case --engine oracle --case recorded/vim-edit

# --- esctest2 -------------------------------------------------------------------------
cargo run -p crabitty-vt-conformance -- esctest --engine oracle                 # report only
cargo run -p crabitty-vt-conformance -- esctest --engine vt-core                # + ratchet
cargo run -p crabitty-vt-conformance -- esctest --engine vt-core --include CUPTests
cargo run -p crabitty-vt-conformance -- esctest --engine vt-core --update-expect \
    --reason "why the new failures are expected"                                # rewrite ratchet
# Results: target/conformance/esctest-<engine>.json (or --out <file>).

# --- vttest ---------------------------------------------------------------------------
cargo run -p crabitty-vt-conformance -- vttest show  --engine oracle --menu 3   # print each pause
cargo run -p crabitty-vt-conformance -- vttest check --engine vt-core           # compare with goldens
cargo run -p crabitty-vt-conformance -- vttest bless --engine oracle --menu 1   # rewrite goldens

# --- recording ------------------------------------------------------------------------
cargo run -p crabitty-vt-conformance -- record --engine oracle \
    --script my-session.toml --id recorded/my-session --program-version 1.2
cargo run -p crabitty-vt-conformance -- pty-run --engine oracle -- some-program   # ad hoc
```

`cargo test -p crabitty-vt-conformance` is offline-safe: tests that need the oracle, esctest2,
vttest or python3 print `SKIP: …` and pass when they are absent. With everything fetched the
tests also run esctest2's `CUPTests` against the oracle and `NullEngine` and vttest menu 1
against its goldens (about 15 s). Full suite runs are commands, not tests.

The cache lives at `<user cache dir>/<brand dir>/conformance/` (`~/.cache/crabitty/…` on Linux,
`%LOCALAPPDATA%\crabitty\…` on Windows): `oracles/` and `externals/<name>-<commit12>/`. A
cached file that fails verification is an error, never a silent skip. `CRABITTY_VT_ORACLE`
can point at an oracle file elsewhere (still hash-checked).

## esctest2

- Pin: `2798f12149a19c3295e9b4853ab2da4b2eff1b2b` (GPL-2.0), archive SHA-256 in
  `externals.toml`. Run as `python3 -E -s esctest.py --expected-terminal=xterm
  --max-vt-level=5 --timeout=0.2 --logfile=… --options xtermWinopsEnabled` on the bridge, in a
  scratch directory. esctest2 reads `xtermWinopsEnabled` as "xterm's window operations are
  allowed" (title and size reports, OSC 52 reads, the DECCOLM switch DECNCSM needs). The
  conformance configuration enables title and size reports and vt-core honours mode 40, so the
  runner passes it (`esctest::Options::xterm_winops`). Without it esctest2 reports tests that
  pass as "Should have failed" and tests that fail as known bugs.
- Outcomes come from the log lines `Run test:`, `Passed.`, `*** TEST … FAILED:` and
  `Fails as expected` (esctest2's own known bug for the xterm profile, counted as `known-bug`).
  A started test without an outcome is `timeout`.
- Timeouts: esctest2's `--timeout` bounds every reply read, so an engine that never answers
  fails each test in about 0.2 s (the vt-core stub fails all 567 tests in about 2 minutes).
  The runner also kills the run after 20 s of PTY silence (`--stall-secs`) and marks the open
  test `timeout`; the whole run is capped at 30 minutes.
- Ratchet (`esctest-expect.toml`): every `fail`/`timeout` must be listed with a `reason`
  (and a `spec` once the entry records a decision rather than missing work). An unlisted
  failure exits 1. A listed test that passes is reported so the list can shrink
  (`--update-expect` keeps existing reasons, drops passing entries, adds new failures with
  `--reason`). The ratchet applies to `--engine vt-core` by default; other engines only with
  `--expect <file>`.
- vt-core (2026-11-15): 567 tests, 487 pass (85.9%), 33 known-bug, 47 fail, 0 timeout. The
  file lists exactly those 47, each with a reason and a `spec`: Xcms colour spaces (21),
  window operations never performed (9 XTWINOPS tests and DECRQSS DECSLPP after a resize),
  the DA1/DA2 identity defaults (4: esctest2 wants xterm's attribute list and VT520 id),
  status-line reports (2), tests esctest2's xterm profile expects to fail but
  vt-core passes ("Should have failed": DECARM, DECSED/DECSEL ISO protection), XTSMTITLE hex
  title modes (2, not implemented), an OSC 52 read the rig has no clipboard to answer,
  VT510 DECSTR autowrap, SRM permanently set, an OSC 110 test that assumes a black default
  foreground, and one reverse-wrap test that contradicts others in the same run.
- Oracle baseline (2026-11-15): 567 tests, 191 pass, 42 known-bug, 334 fail, 0 timeout. Most
  failures time out waiting for DECRQCRA, which libghostty-vt does not answer; esctest2 reads
  cell contents only through it.

## vttest

- Pin: vttest 2.7-20251205, snapshot `0229d7171a8574a2bf406c6ce14549f65d810e51` (MIT-X11),
  built in the cache. Run as `vttest 24x80.132` with an empty environment (`TERM=vt100`,
  `LC_ALL=C`, scratch `HOME`).
- `vttest/script.toml` lists the keys typed at each menu prompt; a `[text]` prefix asserts which
  menu must be on screen, so a script that falls out of step stops instead of typing into the
  wrong menu. Other pauses ("Push <RETURN>") get a carriage return. A pause is: no output for
  `idle_ms` (250 ms; 2.5 s for menus 6 and 7, 1.5 s for 11, because vttest collects a
  terminal reply until its input goes quiet), replies flushed, parser at ground. A blank screen
  is vttest sleeping (after RIS/DECTST) and is waited out.
- Scripted: menus 1, 2, 4, 7, 8 whole; 3 items 8–11; 6 items 1–7; 9 items 1–9; 10 items 1–3;
  11: 11.1.2 (SRM, DECTCEM, ECH, DECSCA), 11.1.6 (DECSTR), 11.5 (HPA … VPR), 11.6 items 2–5, 9,
  11.6.6 item 3, 11.6.7 items 2–6, 11.7 items 2–6. Menu 5 (keyboard) is excluded (ADR 0118).
  Not scripted yet: 11.1.1 and 11.1.3 (VT220 reports, 8-bit controls), 11.2–11.4 (VT320–VT520),
  11.6.6 items 1–2, 11.6.8, 11.7.1 (protected areas), 11.8 (xterm features). Menu 3 items 12–13
  and menu 11's printer, DECDLD and DECUDK items are out of Phase 1 scope.
- Golden format (`goldens/menu-NN/pause-NNN.txt`): size, cursor, active screen, the text
  (`+` marks soft-wrapped rows), then rendition (hex digit: bold 1, underline 2, blink 4,
  inverse 8) and colour layers (palette 0–15 as hex, `*` other) for rows that have any. Line
  attributes (DECDWL/DECDHL) are not in the `Engine` trait yet, so menu 4 compares text only.
- The committed goldens (233 screens) were generated from the oracle. `goldens/manifest.toml`
  records per menu which pauses a person compared with vttest's on-screen description
  (`reviewed`, set with `vttest review --menu N --pauses … --by …`) and which screens were
  replaced from vt-core because the oracle's screen is wrong (`[[menu.rebless]]`, set with
  `vttest bless --engine vt-core --menu N --pause P --reason …`, each with its citation). A
  menu is `REVIEWED` only when every pause is. A pause not listed under `reviewed` measures
  agreement with the recorded engine, not correctness.
- Status (2026-11-15): 97 of 233 screens reviewed, 26 re-blessed from vt-core. Menus 1, 2, 8
  and 10 are fully reviewed; 3 (9/11), 4 (5/7), 6 (15/18), 7 (2/4), 9 (9/41) and 11 (8/103)
  are partly reviewed, each with the reason the rest is open in its `notes`.
  `vttest check --engine vt-core` matches every golden.

## Corpus

Each case is a directory with `case.toml` and `stream.bin` (the exact bytes). `case.toml`:
schema 1, id, description with spec references, size, provenance, licence, tags,
`oracle = true|false`, `[[event]]` entries at byte offsets (`checkpoint` or `resize`; a
checkpoint `end` is implied), and optional `[[expect]]` entries: what the cited specification
says the state is at a checkpoint (text, cursor, reply, cell fields, modes, screen, wrap flag,
title, scrollback; formats in `src/expect.rs`). The comment block shows the stream as escaped
text; `stream.bin` is authoritative. Cases stay under 1 MiB.

- 81 hand-authored cases (10 in `basic/`, 71 more across `cursor/`, `erase/`, `edit/`,
  `scroll/`, `origin/`, `wrap/`, `tabs/`, `sgr/`, `charset/`, `alt/`, `save/`, `unicode/`,
  `resize/`, `osc/`, `reports/`, `modes/`, `parser/`, `c0/`), written from ECMA-48, xterm
  ctlseqs, the VT510 manual and DEC STD 070, Unicode UAX #11/#29 and UTS #51, the Kitty
  underline docs, the OSC 8 and semantic-prompt proposals. (127 cases and 483 expectations in
  all as of 2026-11-15.)
- 11 `unicode/*-2027` cases send `CSI ? 2027 h` first, so the oracle clusters graphemes too and
  vt-core's clustering and widths are compared with it directly (ZWJ sequences, regional
  indicators, skin tones, VS15/VS16, keycaps, Hangul jamo, Indic conjuncts, combining marks on
  wide bases, zero-width code points at the margins, a cluster widened at the right margin,
  tag sequences). Six match exactly; the rest are allow-listed per cell with citations
  (terminal-unicode-core section 6.1, UAX #29 GB9, UTS #51, and the lone-zero-width policy).
- 6 recorded sessions in `recorded/` (vim, less, htop, bash with OSC 133 and OSC 7, dialog,
  nano), each with its `record.toml`.
- Oracle against the expectations (2026-11-15): 424 of 483 hold. The 59 that do not are listed
  in `corpus/oracle-deviations.toml` with reasons and citations (DEL printed instead of
  ignored, no dispatch of a CSI with more than 32 parameters, no clustering or VS16 widening
  while mode 2027 is reset, unmapped DEC Supplemental and 96-sets, unimplemented rectangle
  functions and title stack, wrapped out-of-range SGR colours, '#' colour strings scaled, a
  pending wrap with DECAWM reset, DECAWM kept by DECSTR, a reply to a CAN-aborted DECRQSS,
  no XTGETTCAP error reply, a different theme; with 2027 set: cluster widths summed over code
  points, a skin tone split from a letter, variation selectors discarded, lone zero-width code
  points dropped). vt-core meets all 483.
- `diff --engine vt-core`: 127 cases, zero unexplained divergences. Every intended divergence
  is in `corpus/allow.toml`, one entry per case, checkpoint and field (or cell position),
  each with a reason and a specification reference.

Normalisation in `diff`: a cell holding a single space counts as empty. A mode the oracle does
not know is not compared; modes the candidate does not know are one divergence.

## Recording sessions

`record` runs the program with an empty environment: `PATH=/usr/bin:/bin`, a scratch `HOME`
and working directory (`<tmp>/vt-rec/…`), `TERM=xterm-256color`, `LANG=C.UTF-8`,
`USER=user`, prompt `$ `, `TZ=UTC`, plus the script's `[env]` and `[[file]]` entries. The
program must live in `/usr/bin` or `/bin`. Before anything is written the bytes are scanned
for the current user name, host name and home directory; any hit aborts the recording (this
caught an htop run that listed the user's processes). Review the screens with `show-case`
before committing.

## Clean-room rule

When the oracle and our engine disagree, decide from the specifications (ECMA-48, DEC STD 070,
xterm ctlseqs, the Kitty protocol docs), never from Ghostty's source. Record intended
differences in `corpus/allow.toml` with a reason and a spec reference. The adapter uses only the
published C API headers of libghostty-vt 1.0.1. esctest2 and vttest are driven only through
their command lines, menus and printed output; their source is not copied or re-implemented.

## Still open

1. A CI job that runs `fetch-externals`, `esctest --engine vt-core` (per vt-core change) and
   `vttest check` (nightly), caching `~/.cache/crabitty/conformance/externals` by the hash of
   `externals.toml`.
2. Review of the remaining 136 vttest screens (see the manifest notes); the rest of menu 11.
3. An `Engine` trait addition the harness would use: line attributes (DECDWL/DECDHL) for menu 4.
4. A Windows ConPTY backend for the bridge (the suites run on Linux CI only, ADR 0118).
5. Importers for asciicast v2/v3 (lossy) and util-linux `script -O/-T` (exact).
6. A weekly native-build oracle job (Zig 0.17) to measure wasm/native divergence (ADR 0101).
7. Cases with `oracle = false` can now be checked through their `[[expect]]` entries; none exist yet.
