# Audit log record format, version 1

The on-disk format of the bundled audit-log plugin (`docs/specs/plugins.md` 12.2, owner spec
5.7). Written so that someone can build a verifier from this page alone. The Rust
implementation is `src/record.rs` (writing and parsing), `src/chain.rs` (hashes and
signatures) and `src/verify.rs` (the checks below). Where the code and this page disagree,
the code is a bug.

## 1. Files

The plugin's data directory holds:

| Path | What |
|---|---|
| `log/seg-<index>-<day>.jsonl` | log segments. `<index>`: 10 decimal digits, from 0, one more per segment. `<day>`: the UTC date the segment was opened, `YYYYMMDD`. |
| `recordings/*.cast` | session recordings, asciicast v2 (section 7). Not chained. |

A segment holds records of one UTC day and at most `segment_max_mb` (default 8 MiB). A new
segment is opened when the next record would pass the size, or when the UTC day changes.
Retention (section 6) deletes whole segments from the oldest end only.

An **export** is the concatenation of the retained segments in index order, written by the
plugin to a file the user chose; it verifies with the same rules (section 5, "export mode").

## 2. Lines

A segment is a sequence of records, one per line. A line is a UTF-8 JSON object (RFC 8259)
followed by one line feed (`0x0A`); the object contains no raw line feed (JSON escapes it).
A line is at most 65 536 bytes without its line feed.

The writer emits the fields in this order, always, with no white space:

```
{"v":1,"seq":<u64>,"t":<u64>,"prev":"<hash>","kind":"<kind>", ...fields of the kind...}
```

| Field | Meaning |
|---|---|
| `v` | format version, `1` |
| `seq` | sequence number. The very first record ever written has 0; every record has the previous record's `seq` + 1, across segments. |
| `t` | wall-clock time of writing, milliseconds since the Unix epoch. Informational: it can jump (section 4, `clock-jump`); verification does not use it. |
| `prev` | the **hash** of the previous record (64 lower-case hex digits). The first record ever written has 64 `0` digits. |
| `kind` | the record kind (section 3) |

**Hash** of a record: SHA-256 (FIPS 180-4) over the bytes of its line **without** the line
feed, written as 64 lower-case hex digits.

Values: integers are JSON numbers without fraction or exponent (`u64`, or `i64` where said);
strings are JSON strings; `null` where a field is optional. All text in records came from
the terminal side (OSC 7, OSC 133, profiles) and is untrusted: display it as plain text.

## 3. Kinds

| Kind | Fields after `kind`, in order |
|---|---|
| `segment` | `index` (u64), `reason` (`start`, `size`, `day`, `recovered`: written again after a crash while the segment was being opened; then unsigned), `key`, `sig` (section 2.1) |
| `checkpoint` | `reason` (`periodic`, `seal`, `shutdown`, `export`, `verify`), `records` (u64: records since the previous signed record, not counting either), `key`, `sig` |
| `session` | `event` (`start`, `end`), `api` (string: the host's API version), `version` (string: the plugin's), `command_text` (bool) |
| `settings` | `command_text` (bool), `retention_days` (u64), `redact_patterns` (u64: how many user patterns are active; never the patterns), `recording_profiles` (u64), `recording_max_mb` (u64), `rejected_patterns` (u64) |
| `command` | `pane`, `tab`, `window` (u64), `command` (string or null: the command line **after redaction**; null when command-text logging is off or the terminal saw none), `redacted` (list of rule names that matched; empty when none), `cwd` (string or null), `host` (string or null: from an OSC 7 `file://host/...` directory), `profile` (string or null), `exit` (i64 or null), `started` (u64 or null: ms), `finished` (u64: ms), `duration_ms` (u64 or null) |
| `pane` | `event` (`opened`, `closed`), `pane` (u64), `tab`, `window` (u64 or null), `profile` (string or null) |
| `gap` | `reason` (string, section 4), `count` (u64 or null), `kinds` (list of strings), `detail` (string) |
| `key` | `previous` (hex or null), `current` (hex or null): the signing key changes from here on |
| `retention` | `removed_through_seq` (u64), `removed_through_hash` (hash), `segments` (u64: removed by this pass), `days` (u64) |
| `recording` | `event` (`start`, `stop`, `truncated`), `pane` (u64), `file` (string), `bytes` (u64) |
| `capability` | `plugin`, `capability` (strings), `count` (u64), `first`, `last` (u64 ms) |
| `attach`, `detach` | reserved for session attach and detach (Phase 5); fields to be defined |

A verifier accepts kinds it does not know (it still checks their chain) and reports how
many it saw.

### 2.1 Signed records

`segment` and `checkpoint` records end with `"key":K,"sig":S}`:

- `K` is the Ed25519 public key (RFC 8032, 32 bytes) as 64 lower-case hex digits, or `null`.
- `S` is the signature (64 bytes) as 128 lower-case hex digits, or `null`. The line ends
  with exactly `,"sig":"<128 hex>"}` or `,"sig":null}`.
- The **unsigned form** of the line is the line with `S` replaced by `null` (cut the line
  after `,"sig":` and append `null}`).
- The signed message is the 24 ASCII bytes `audit-log checkpoint v1` followed by one line
  feed, then the 32 raw bytes of SHA-256 over the unsigned form.
- `S` is a pure Ed25519 signature of that message by `K`; verify strictly (reject
  non-canonical `S` and small-order keys).

`K` and `S` are both `null` when no signing key was available (section 4,
`signing-unavailable`): the record is an **unsigned checkpoint** and proves nothing beyond
the chain.

A segment's first record is always its `segment` record, signed like a checkpoint, so a
segment can be verified on its own from its first line when the segments before it were
removed by retention.

## 4. Gaps

The log never has silent gaps (owner spec 5.7). Each of these writes a `gap` record:

| `reason` | When | `count` |
|---|---|---|
| `events-lost` | the host reported dropped events (queue full, the plugin too slow, or commands recorded while the plugin was disabled); `kinds` names them | events lost |
| `queue-full` | (API 1.1 hosts, which give the reason) the host dropped events because the plugin did not keep up; `kinds` names them | events lost |
| `plugin-inactive` | (API 1.1) events happened while the plugin was disabled, unloaded or restarting; `kinds` names them | events lost |
| `host-limit` | (API 1.1) the host could not produce events (a recording failed, or a limit); `kinds` names them | events lost |
| `unclean-shutdown` | at start, the last record was not a `shutdown` checkpoint: events between the last durable record and the crash may be missing | null |
| `torn-record` | at start, the last segment ended in an incomplete or unreadable line; it was cut off | bytes removed |
| `clock-jump` | the wall clock moved more than 120 s away from the monotonic clock since the last record; `detail` gives the jump in ms | null |
| `signing-unavailable` | the keychain could not be read or written: checkpoints are unsigned from here until a later session finds the key; `detail` says why | null |
| `plugin-disabled` | written right after the `session` `end` record when the host deactivates the plugin (the user switched it off; hosts that deactivate every plugin before quitting also take this path): commands from now until the next `session` `start` are not logged here (the core counts them and reports them as `events-lost` or `plugin-inactive` when logging resumes). Not written when the host ends the service with `Shutdown` alone, which means the app is quitting. A verifier treats logs with and without it alike. | null |
| `recording-truncated` | a recording reached its size limit; `detail` names the file | bytes dropped |
| `write-failed` | records could not be written (disk full, I/O error) and were dropped; written as soon as writing works again | records dropped |

## 5. Verification

Input: the segment files of a `log/` directory in index order (directory mode), or one
export file (export mode). Options: an expected public key (`--pubkey`), and an **anchor**
`<seq>:<hash>` (the latest checkpoint known from outside the log). The first failing rule
is reported with its segment, line number (from 1), and `seq` when known.

1. Every line ends with a line feed. A last line without one is `torn`.
2. Every line parses as a JSON object of at most 65 536 bytes with `v` = 1 (`version`
   otherwise), `seq` and `t` u64, `prev` a 64-digit lower-case hex string and `kind` a
   string; a known kind has exactly its fields with their types, and is in **canonical
   form**: writing its values in the order of section 3 with no white space, integers in
   decimal, strings escaped as `serde_json` escapes them (`\"`, `\\`, `\n`, `\r`, `\t`,
   `\b`, `\f`, other characters below U+0020 as `\u00XX` lower-case, everything else as
   UTF-8) gives the line's bytes exactly. A kind not in section 3 must have the canonical
   header `{"v":1,"seq":..,"t":..,"prev":"..","kind":".."` followed by `,`
   (`malformed` otherwise).
3. Directory mode: segment indices are consecutive (`removed-segment` otherwise); each
   file's first record is a `segment` record with the file's index, and no other line of
   it is a `segment` record. Export mode: `segment` records have consecutive indices.
4. `seq` increases by exactly 1 from record to record. If the expected `seq` appears later
   in the same segment, or the `seq` is lower than expected, the records were `reordered`;
   otherwise records were `removed`.
5. `prev` equals the hash of the previous record (`tampered`: the previous record was
   changed or this `prev` was).
6. A signed record's signature verifies with its own `key` (`bad-signature` otherwise). With
   an expected key, every signed record must carry it (`wrong-key`). Without one, the key
   may change only after a `key` record whose `current` is the new key (`wrong-key`
   otherwise); the first key seen is reported so the reader can compare it with the
   exported public key.
7. **Start.** The first record either has `seq` 0 and the all-zero `prev`, or is a
   `segment` record and then: in directory mode the log must contain a `retention` record
   whose `removed_through_seq` is at least that `seq` − 1 and, when equal, whose
   `removed_through_hash` equals that `prev` (`removed-segment` otherwise); in export mode
   the start is accepted and reported.
8. **Anchor.** With an anchor, a record with the anchor's `seq` must exist and hash to it
   (`truncated` when the log ends before it, `tampered` when it differs).

Reported besides the first break: number of records and segments, first and last `seq`,
signed and unsigned checkpoints, the key, gap counts by reason, the number of records after
the last signed record (**unsigned tail**), and whether the log ends with a `shutdown` or
`export` checkpoint (**sealed**).

### 5.1 What is and is not detectable

Detected: a change of any byte of a record that a later record's `prev` or a later
signature covers; removal, insertion, duplication or reordering of records inside the log;
removal of a segment in the middle; removal of leading segments beyond what a `retention`
record accounts for; truncation of the last line (torn); a checkpoint signed by another key
(with `--pubkey`, or a key change without a `key` record); truncation of the tail **back
past the anchor** (with `--anchor`).

Not detected from the files alone:
- **Tail truncation after the last checkpoint or anchor.** Removing whole records from the
  end leaves a valid, shorter chain. Signed checkpoints are written at least every 256
  records and every 30 s while records arrive, at every rotation and at shutdown, and the
  plugin keeps the latest checkpoint as the anchor in the keychain and shows it in the
  verify panel; only records written after the newest anchor the verifier is given can
  be cut without a trace. A sealed log (ends with a `shutdown` or `export` checkpoint)
  shows the writer finished it; an unsealed one is reported.
- **Wholesale rewriting by someone holding the signing key**, or rewriting of an unsigned
  log: chains can be recomputed. Signatures prove origin only against a public key obtained
  out of band (the exported key; `--pubkey`).
- **Changes to the last record when it is not signed** (no later `prev` covers it).
  This includes a last signed record whose `kind` was changed to a kind the verifier does
  not know: its signature is then not checked, and the log is reported as not sealed with
  an unsigned tail (the anchor catches it).
- Anything written before the plugin saw it: the terminal side supplies command text,
  directories and exit codes, and a program can forge OSC 133 and OSC 7.

## 6. Retention

Segments whose day is older than `retention_days` (default 90) are removed from the oldest
end, never the open segment. Before deleting anything the plugin appends a `retention`
record naming the last removed `seq` and its hash, and syncs it; a crash between the record
and the deletions leaves extra segments, which rule 7 accepts.

## 7. Recordings

asciicast v2 (asciinema's published format description,
`docs.asciinema.org/manual/asciicast/v2/`): a header line `{"version": 2, "width": W,
"height": H, "timestamp": T}` and event lines `[time, "o", data]` (output, time in seconds
since the start as a decimal number, data a UTF-8 string) and `[time, "r", "COLSxROWS"]`
(resize), plus `[time, "m", label]` markers this plugin writes when a recording is cut at
its size limit. Input (`"i"`) is never written. Redaction applies to output before it is
written (rules of `src/redact.rs`, line-buffered: a secret split across a pause of more than
0.5 s, or across 4 KiB without a line break, is not seen as one string).

## 8. Durability

Each record is one `write` of the whole line. Segments are `fsync`ed (data) after every
signed record, after every gap record, at rotation, retention and shutdown, and otherwise
at the end of an event batch at most once per second; new and removed segment files are
followed by a directory `fsync` on Unix. A crash can lose at most the records of the last
second and leave one torn line, which the next start cuts off and records as `torn-record`.
