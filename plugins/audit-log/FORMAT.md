# Audit log record format, version 2

The on-disk format of the bundled audit-log plugin. Written so that someone can build a verifier
from this page alone. The Rust implementation is `src/record.rs` (writing and parsing),
`src/chain.rs` (hashes and signatures), `src/folder.rs` (the data folder and its lock) and
`src/verify.rs` (the checks below). Where the code and this page disagree, the code is a bug.

Version 2 adds a lock, several chains in one folder, a link from a new chain to the log before
it, and more fields about who ran a command and where its output is. Logs written in version 1
stay as they are: they are read and verified by the version 1 rules, which this page keeps.

## 1. Files

The plugin's data folder holds:

| Path | What |
|---|---|
| `LOCK` | the lock of the main chain (section 1.1) |
| `log/seg-<index>-<day>.jsonl` | a version 1 chain, if the plugin ran before version 2. Sealed: only version 1 `retention` records are ever appended to it. |
| `log2/seg-<index>-<day>.jsonl` | the main version 2 chain |
| `log2@<run>/seg-<index>-<day>.jsonl`, `log2@<run>/LOCK` | the chain of a second instance that could not take the lock (`<run>`: 16 lower-case hex digits) |
| `recordings/*.cast` | session recordings, asciicast v2 (section 7). Not chained. |
| `index/<chain>.rows`, `index/<chain>.text` | the index of a chain (section 11): rebuilt from the chain whenever it does not match; never needed to verify |
| `remotes/<hex>.pin` | the audit public key of a host whose log was read, as 64 hex digits and a line feed; `<hex>` is the SHA-256 of the host's SSH alias |

`<index>`: 10 decimal digits, from 0, one more per segment. `<day>`: the UTC date the segment
was opened, `YYYYMMDD`. A **chain** is the segments of one folder in index order; each chain has
its own sequence numbers, hashes and format version.

A segment holds records of one UTC day and at most `segment_max_mb` (default 8 MiB). A new
segment is opened when the next record would pass the size, or when the UTC day changes.
Retention (section 6) deletes whole segments from the oldest end only.

On Unix every folder is created with mode 0700 and every file with 0600; a writer that finds
wider rights on these folders or files narrows them when it opens the folder.

An **export** is the concatenation of one chain's retained segments in index order, written to
a file the user chose; it verifies with the same rules (section 5, "export mode").

### 1.1 The lock

The writer of the main chain holds an exclusive advisory lock (`flock` on Linux, a file lock on
Windows) on `LOCK` for as long as it writes; the operating system releases it when the process
ends, however it ends. The file's text (process id and start time) is for a person reading it
and is never trusted.

A writer takes the lock before it reads the end of any chain. One that cannot take it (another
process holds it) does not touch `log2/`: it writes its own chain in `log2@<run>/`, holding the
`LOCK` in that folder, and its `session` records say `"instance":"secondary"` and name the
holder as the data folder's `LOCK` file names it.

## 2. Lines

A segment is a sequence of records, one per line. A line is a UTF-8 JSON object (RFC 8259)
followed by one line feed (`0x0A`); the object contains no raw line feed (JSON escapes it).
A line is at most 65 536 bytes without its line feed.

The writer emits the fields in this order, always, with no white space:

```
{"v":<version>,"seq":<u64>,"t":<u64>,"prev":"<hash>","kind":"<kind>", ...fields of the kind...}
```

| Field | Meaning |
|---|---|
| `v` | format version: `1` or `2`. Every record of a chain has the same version. |
| `seq` | sequence number. The first record of a chain has 0; every record has the previous record's `seq` + 1, across segments. |
| `t` | wall-clock time of writing, milliseconds since the Unix epoch. Informational: it can jump (section 4, `clock-jump`); verification does not use it. |
| `prev` | the **hash** of the previous record (64 lower-case hex digits). The first record of a chain has 64 `0` digits. |
| `kind` | the record kind (section 3) |

**Hash** of a record: SHA-256 (FIPS 180-4) over the bytes of its line **without** the line
feed, written as 64 lower-case hex digits.

Values: integers are JSON numbers without fraction or exponent (`u64`, or `i64` where said);
strings are JSON strings; `null` where a field is optional. All text in records came from
the terminal side (shell integration, the shell's reported folder, profiles) and is untrusted:
display it as plain text.

## 3. Kinds

Field types: `u64`, `i64`, `string`, `bool`, `list` (of strings), `hash` (64 lower-case hex
digits); a type with `?` may also be `null`.

### 3.1 Kinds of both versions

| Kind | Fields after `kind`, in order |
|---|---|
| `segment` | `index` (u64), `reason` (`start`, `size`, `day`, `recovered`: written again after a crash while the segment was being opened; then unsigned), `key`, `sig` (section 3.4) |
| `checkpoint` | `reason` (`periodic`, `seal`, `shutdown`, `export`, `verify`), `records` (u64: records since the previous signed record, not counting either), `key`, `sig` |
| `settings` | `command_text` (bool), `retention_days` (u64), `redact_patterns` (u64: how many user patterns are active; never the patterns), `recording_profiles` (u64), `recording_max_mb` (u64), `rejected_patterns` (u64) |
| `gap` | `reason` (string, section 4), `count` (u64?), `kinds` (list), `detail` (string) |
| `key` | `previous` (hex?), `current` (hex?): the signing key changes from here on; `previous` is null when the chain was not signed before |
| `retention` | `removed_through_seq` (u64), `removed_through_hash` (hash), `segments` (u64: removed by this pass), `days` (u64) |
| `recording` | `event` (`start`, `stop`, `truncated`), `pane` (u64), `file` (string), `bytes` (u64) |

### 3.2 Kinds of version 2

| Kind | Fields after `kind`, in order |
|---|---|
| `session` | `event` (`start`, `end`), `api` (string: the host's API version), `version` (string: the plugin's), `command_text` (bool), `run` (string: 16 hex digits, one per process), `host_kind` (`gui` or `daemon`), `machine` (string?), `user` (string?), `uid` (u64?), `pid` (u64?), `exe` (string?), `dev_build` (bool: a development build of the terminal or of the plugin), `instance` (`primary` or `secondary`), `holder` (string?: a secondary's lock holder) |
| `chain` | `id` (string: 16 hex digits), `previous` (string?: the folder name of the log before this chain), `previous_seq` (u64?), `previous_hash` (hash?), `previous_state` (string, section 3.3) |
| `pane` | `event` (`opened`, `closed`), `run` (string), `pane` (u64), `tab`, `window` (u64?), `profile` (string?) |
| `begin` | `run` (string), `pane`, `tab`, `window` (u64), `cmd` (u64: the pane's command count in this run, from 1), `session` (u64?), `session_name`, `window_title`, `tab_title` (string?: as known when the command started), `command` (string?: the command line **after redaction**; null when command-text logging is off or the terminal saw none), `redacted` (list of rule names that matched), `cwd`, `host`, `profile`, `user` (string?), `started` (u64: ms) |
| `command` | the `begin` fields, then `state` (`finished`, `superseded`, `pane-exited`, `interrupted`), `exit` (i64?), `finished` (u64: ms), `duration_ms` (u64?), `elevated` (string?: `root`, `user:<name>`, `requested`, `root-shell`), `elevated_by` (string?), `typed_by` (list), then the output fields |
| `output` | `run` (string), `pane`, `from`, `to` (u64: ms), then the output fields |
| `output-retention` | `files` (u64), `through_file` (string), `bytes` (u64), `reason` (`budget` or `age`) |
| `access` | `event` (`opened`, `closed`), `client` (u64), `peer` (string: `admin`, `not-admin` or `unknown`, as far as the writer knows the reader), `admin` (bool), `requests`, `bytes` (u64: requests answered and bytes sent so far), `ended` (string?: null when opened; when closed `normal`, `refused`, `detached`, `plugin-gone`, `limit` or `malformed`) |

The **output fields**, in order: `out_state` (`stored`, `none`, `off`, `not-matched`, `lost`,
`removed`), `out_frame` (string?), `out_hash` (hash?), `out_file` (string?), `out_offset`,
`out_stored`, `out_bytes`, `out_cut`, `out_lost`, `out_fullscreen_ms` (u64?).

The current writer fills `session`, `chain`, `pane`, `begin` and `command`, with `out_state`
`off` (output is not stored by this version). The kinds `output` and `output-retention`
are defined for later writers. `access` is written by the instance whose log another reads over
the `audit` channel (PROTOCOL.md): one record when the channel opens (also when the reader is
refused) and one when it closes.

Where the facts come from. On a terminal whose plugin interface can say who and where it is
(API 1.3), the terminal gives them: the `run` and the identity fields of `session` (the session
daemon's run stays the same across a live upgrade); a `begin` record when a command starts and
a `command` record when it ends, with the session, the window and tab titles as they were at
the start, the host the shell reported, the pane's profile, the local account (`user`) that
owns the pane, and `state`:

- `finished`: the shell's end mark arrived;
- `superseded`: a new prompt or command started without an end mark;
- `pane-exited`: the program in the pane ended first (or the pane was closed);
- `interrupted`: the audit log stopped while it ran.

`cmd` is 0 for a command that started before the audit log listened (the `command` record then
has no command line and no start). After a live upgrade of the session daemon the counts of its
panes start again from 1; `run` and `pane` stay.

`elevated` is the strongest of what was seen while the command ran: `requested` (the command
line starts with `sudo`, `doas`, `pkexec`, `su` or `run0`, and nothing more was seen),
`user:<name>` (the command ran as another account), `root` (it ran as root), `root-shell` (the
pane's own shell runs as root). `elevated_by` is the program that changed the user, when it was
seen. The terminal looks at the pane's foreground processes when the command starts, after
150 ms, 1 s and 5 s, then every 5 s, ten times at most. Limits: a short elevated command can
end before it is seen (it stays `requested`); inside `sudo -i`, `su` or a plain `ssh` the
commands typed there are not marked one by one; the host name, the command line and the exit
status are what the shell reported, and a program in the pane can forge them; Windows marks
nothing.

`typed_by` (session daemon only) lists who wrote to the pane from the previous command's
start until this command ended, at most 8, in the order they first wrote: `local`, `ssh`,
`shared:<account>`, `device:<name>`, `plugin:<id>`. What is typed while a command runs can be
that command's input or the next command's line, so it is listed in both records.

On an older terminal the writer keeps what it did before: `command` records only, made from the
terminal's finished commands, with the fields it does not know null, `state` `finished` and
`typed_by` empty.

Version 1 kinds that differ (read in version 1 chains only):

| Kind | Fields after `kind`, in order |
|---|---|
| `session` | `event` (`start`, `end`), `api`, `version` (strings), `command_text` (bool) |
| `command` | `pane`, `tab`, `window` (u64), `command` (string?), `redacted` (list), `cwd`, `host`, `profile` (string?), `exit` (i64?), `started` (u64?), `finished` (u64), `duration_ms` (u64?) |
| `pane` | `event` (`opened`, `closed`), `pane` (u64), `tab`, `window` (u64?), `profile` (string?) |
| `capability` | `plugin`, `capability` (strings), `count` (u64), `first`, `last` (u64 ms); defined, never written |

A verifier accepts kinds it does not know (it still checks their chain) and reports how
many it saw.

### 3.3 The chain record

The second record of every version 2 chain (seq 1, right after the first `segment` record) is
its `chain` record, and no other record is. It links the chain to the log before it without
changing that log:

- `previous`: `log` when a version 1 log was in the folder when the chain was started, else
  null (a new folder, an empty log, or a secondary instance's chain).
- `previous_seq`, `previous_hash`: that log's last record, by position: the last complete line
  of its newest segment that is a valid record, and its hash.
- `previous_state`: `none` without a previous log; `ok` when it verified; else a short
  description of what the verifier found, such as `forked at 943: 1324 records by a second
  writer` (section 5, rule 4a) or `tampered at <segment file> line <n>`; `not checked: <n> MiB
  is over the limit` when it was too large to read at the start (256 MiB).

### 3.4 Signed records

`segment` and `checkpoint` records end with `"key":K,"sig":S}`:

- `K` is the Ed25519 public key (RFC 8032, 32 bytes) as 64 lower-case hex digits, or `null`.
- `S` is the signature (64 bytes) as 128 lower-case hex digits, or `null`. The line ends
  with exactly `,"sig":"<128 hex>"}` or `,"sig":null}`.
- The **unsigned form** of the line is the line with `S` replaced by `null` (cut the line
  after `,"sig":` and append `null}`).
- The signed message is the 24 ASCII bytes `audit-log checkpoint v1` followed by one line
  feed, then the 32 raw bytes of SHA-256 over the unsigned form (in both versions).
- `S` is a pure Ed25519 signature of that message by `K`; verify strictly (reject
  non-canonical `S` and small-order keys).

`K` and `S` are both `null` when no signing key was available (section 4,
`signing-unavailable`): the record is an **unsigned checkpoint** and proves nothing beyond
the chain. When the key becomes available again during a run, the writer appends a `key`
record (its `previous` is the key the chain last used, or null) and a signed checkpoint.

A segment's first record is always its `segment` record, signed like a checkpoint, so a
segment can be verified on its own from its first line when the segments before it were
removed by retention.

## 4. Gaps

The log never has silent gaps. Each of these writes a `gap` record:

| `reason` | When | `count` |
|---|---|---|
| `events-lost` | the host reported dropped events (queue full, the plugin too slow, or commands recorded while the plugin was disabled); `kinds` names them | events lost |
| `queue-full` | (hosts that give the reason) the host dropped events because the plugin did not keep up; `kinds` names them | events lost |
| `plugin-inactive` | (hosts that give the reason) events happened while the plugin was disabled, unloaded or restarting; `kinds` names them | events lost |
| `host-limit` | (hosts that give the reason) the host could not produce events (a recording failed, or a limit); `kinds` names them | events lost |
| `unclean-shutdown` | at start, the last record was not a `shutdown` checkpoint: events between the last durable record and the crash may be missing | null |
| `torn-record` | at start, the last segment ended in an incomplete or unreadable line; it was cut off | bytes removed |
| `clock-jump` | the wall clock moved more than 120 s away from the monotonic clock since the last record; `detail` gives the jump in ms | null |
| `signing-unavailable` | the keychain could not be read or written: checkpoints are unsigned until the keychain answers again (the writer tries again at most every 30 s) or a later run finds the key; `detail` says why | null |
| `plugin-disabled` | written right after the `session` `end` record when the host deactivates the plugin: commands from now until the next `session` `start` are not logged here (the host counts them and reports them as `events-lost` or `plugin-inactive` when logging resumes). Not written when the host ends the plugin because the application quits. A verifier treats logs with and without it alike. | null |
| `recording-truncated` | a recording reached its size limit; `detail` names the file | bytes dropped |
| `write-failed` | records could not be written (disk full, I/O error) and were dropped; written as soon as writing works again | records dropped |

## 5. Verification

Input: the segment files of one chain's folder in index order (directory mode), or one export
file (export mode), or a data folder: each chain in it, then the links (section 5.2). Options:
an expected public key, and an **anchor** `<seq>:<hash>` (the latest checkpoint known from
outside the log; for a data folder it applies to the main chain). The first failing rule is
reported with its segment, line number (from 1), and `seq` when known.

1. Every line ends with a line feed. A last line without one is `torn`.
2. Every line parses as a JSON object of at most 65 536 bytes with `v` = 1 or 2 (`version`
   otherwise), `seq` and `t` u64, `prev` a 64-digit lower-case hex string and `kind` a
   string; a known kind of its version has exactly its fields with their types, and is in
   **canonical form**: writing its values in the order of section 3 with no white space,
   integers in decimal, strings escaped as `serde_json` escapes them (`\"`, `\\`, `\n`, `\r`,
   `\t`, `\b`, `\f`, other characters below U+0020 as `\u00XX` lower-case, everything else as
   UTF-8) gives the line's bytes exactly. A kind not in section 3 for its version must have
   the canonical header `{"v":..,"seq":..,"t":..,"prev":"..","kind":".."` followed by `,`
   (`malformed` otherwise). A record whose `v` differs from the chain's first record is
   `version`.
3. Directory mode: segment indices are consecutive (`removed-segment` otherwise); each
   file's first record is a `segment` record with the file's index, and no other line of
   it is a `segment` record. Export mode: `segment` records have consecutive indices.
   Version 2: in a chain that starts at seq 0, the record with seq 1 is the `chain` record,
   and no other record is a `chain` record (`malformed`).
4. `seq` increases by exactly 1 from record to record, and `prev` equals the hash of the
   previous record. A record that does not continue the chain this way is, in this order:
   a. a **fork** when its `prev` is the hash of an earlier record with `seq` one less (among
      the last 65 536 records) and it is not a copy of the record already at its `seq`: a
      second writer continued the chain from the same record. The verifier keeps both
      branches (a record continues whichever branch it fits) and goes on;
   b. `tampered` when a branch expects its `seq` (the previous record was changed or this
      `prev` was);
   c. `reordered` when its `seq` is lower than expected or the expected `seq` appears later in
      the same segment (a copied record is reordered); else `removed`.
5. A signed record's signature verifies with its own `key` (`bad-signature` otherwise). With
   an expected key, every signed record must carry it (`wrong-key`). Without one, the key
   may change only after a `key` record whose `current` is the new key (`wrong-key`
   otherwise); the first key seen is reported so the reader can compare it with the
   exported public key.
6. **Start.** The first record either has `seq` 0 and the all-zero `prev`, or is a
   `segment` record and then: in directory mode the chain must contain a `retention` record
   whose `removed_through_seq` is at least that `seq` − 1 and, when equal, whose
   `removed_through_hash` equals that `prev` (`removed-segment` otherwise); in export mode
   the start is accepted and reported.
7. **Anchor.** With an anchor, a record with the anchor's `seq` must exist and one such
   record must hash to it (`truncated` when the chain ends before it, `tampered` when none
   does).
8. A chain with a fork and no other break is reported as `forked`, naming for each fork the
   two branches from the fork's `seq` on: their `seq` ranges, the segment and line of their
   first and last records, and which branch the chain's last record continues (the other was
   written by a second process at the same time).

Reported besides the first break: number of records and segments, first and last `seq`,
signed and unsigned checkpoints, the key, gap counts by reason, the number of records after
the last signed record (**unsigned tail**), whether the chain ends with a `shutdown` or
`export` checkpoint (**sealed**), the format version, the forks, and a version 2 chain's link.

### 5.1 What is and is not detectable

Detected: a change of any byte of a record that a later record's `prev` or a later
signature covers; removal, insertion, duplication or reordering of records inside a chain
(an inserted record whose `seq` and `prev` fit is reported as a fork of one record); removal of
a segment in the middle; removal of leading segments beyond what a `retention` record
accounts for; truncation of the last line (torn); a checkpoint signed by another key
(with an expected key, or a key change without a `key` record); truncation of the tail
**back past the anchor** (with an anchor); a change to the end of the version 1 log after the
version 2 chain linked it (the link check).

Not detected from the files alone:
- **Tail truncation after the last checkpoint or anchor.** Removing whole records from the
  end leaves a valid, shorter chain. Signed checkpoints are written at least every 256
  records and every 30 s while records arrive, at every rotation and at shutdown, and the
  plugin keeps the main chain's latest checkpoint as its anchor in the keychain and shows it
  in the check panel; only records written after the newest anchor the verifier is given can
  be cut without a trace. A sealed chain (ends with a `shutdown` or `export` checkpoint)
  shows the writer finished it; an unsealed one is reported.
- **Wholesale rewriting by someone holding the signing key**, or rewriting of an unsigned
  chain: chains can be recomputed. Signatures prove origin only against a public key obtained
  out of band (the exported key).
- **Changes to the last record when it is not signed** (no later `prev` covers it).
  This includes a last signed record whose `kind` was changed to a kind the verifier does
  not know: its signature is then not checked, and the chain is reported as not sealed with
  an unsigned tail (the anchor catches it).
- **A secondary chain removed whole**: nothing links to it.
- **The version 1 log removed whole**: the link check reports it absent, which retention also
  causes (section 6).
- Anything written before the plugin saw it: the terminal side supplies command text,
  directories and exit codes, and a program can forge shell integration marks and the folder
  it reports.

### 5.2 Links

For every version 2 chain whose `chain` record names a `previous` folder, the verifier reads
that folder's last record by position (as in section 3.3) and compares it with
`previous_seq` and `previous_hash`: **matches**, **differs** (the old log was changed after the
link was written: a failure), or **absent** (the folder is gone or empty: reported, not a
failure). A data folder verifies when every chain verifies and no link differs.

## 6. Retention

Segments whose day is older than `retention_days` (default 90) are removed from the oldest
end, never the open segment. Before deleting anything the writer appends a `retention`
record naming the last removed `seq` and its hash, and syncs it; a crash between the record
and the deletions leaves extra segments, which rule 6 accepts.

The holder of the lock applies retention to the sealed version 1 chain first, by the same rule,
with a version 1 `retention` record appended to its newest segment, which stays while any
segment stays. When every segment of the version 1 chain is past the period, all of them are
removed. Nothing is appended to a version 1 chain whose newest segment does not end in a
complete, valid record. Then the main chain. A secondary instance trims only its own chain.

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
followed by a folder `fsync` on Unix. A crash can lose at most the records of the last
second and leave one torn line, which the next start cuts off and records as `torn-record`.

## 11. Index files

Beside the chains, `index/` holds one index per chain: `<chain>.rows` and `<chain>.text`. They
are a cache for searching and are never needed to verify anything: a reader that ignores them
loses nothing. The writer of the index reads only complete lines of the chain and builds the
files again from the chain whenever they do not match it. Nothing in them is not in the chain
(command lines are the redacted ones the records hold).

`<chain>.rows` starts with a 192-byte header, all integers little-endian:

| Bytes | What |
|---|---|
| 0..8 | `auditidx` |
| 8..12 | layout version (u32): 1 |
| 12..16 | row size (u32): 96 |
| 16..24 | the segment index the index starts at |
| 24..56 | the SHA-256 of that segment's first line |
| 56..64 | lines read |
| 64..96 | the SHA-256 of the last line read |
| 96..104 | its segment index |
| 104..112 | the byte offset after its line feed |
| 112..120 | the byte offset where it starts |
| 120..128 | lines read in that segment |
| 128..136 | rows |
| 136..144 | bytes of `<chain>.text` |
| 144..152 | the run (16 hex digits as a number) of the chain's newest `session` `start` |
| 152 | bit 0: the run before is set; bit 1: a line was read |
| 153..192 | zero |

The index matches the chain when the line at the recorded last position still hashes to the
recorded hash, the files are at least as long as the header says, and the first segment, if it
is still there, starts with the recorded line. Bytes past the header's counts are cut.

Then one 96-byte row per `command`, `begin`, `session` and `gap` record, in chain order:

| Bytes | What |
|---|---|
| 0..8 | `started` (ms); a `session` or `gap` record's `t` |
| 8..16 | `finished` (ms), 0 when not ended |
| 16..20 | `exit` (i32, clamped) |
| 20..24 | flags: bits 0-1 the kind (0 `command`, 1 `begin`, 2 `session`, 3 `gap`); 2 exit known; 3 elevated; 4 only `requested`; 5 a `begin` whose command ended; 6 output stored; 7 output cut; 8 `superseded`; 9 `interrupted`; 10 `pane-exited`; 11 run set; 12 a `session` `end`; 13 a version 1 record; 14 a `begin` whose run ended before its `command` came |
| 24..32 | `pane` |
| 32..40 | `run` as a number |
| 40..48 | `cmd` |
| 48..52 | segment index (u32) |
| 52..56 | line in the segment, from 1 (u32) |
| 56..64 | byte offset of the line in the segment |
| 64..72 | where the row's text starts in `<chain>.text` |
| 72..76 | its length (u32) |
| 76..80 | the line's length without its line feed (u32) |
| 80..96 | the first 16 bytes of the record's hash |

A row's text is its searchable fields joined by a zero byte: `command` (at most 4096 bytes),
`cwd`, `host`, `user`, `session_name`, `window_title`, `tab_title` (each at most 256 bytes); a
gap's text is its `reason` and `detail`. Whoever shows a row reads the record at its offset and
checks the hash prefix; a row that does not match makes the whole index be built again.
