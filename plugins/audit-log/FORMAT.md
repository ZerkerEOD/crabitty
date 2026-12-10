# Audit log record format, version 2

The on-disk format of the bundled audit-log plugin. Written so that someone can build a verifier
from this page alone. The Rust implementation is `src/record.rs` (writing and parsing),
`src/chain.rs` (hashes and signatures), `src/folder.rs` (the data folder and its lock),
`src/verify.rs` (the checks below), and for stored command output `src/frames.rs`,
`src/outstore.rs`, `src/okey.rs` and `src/redact_stream.rs` (section 9). Where the code and this
page disagree, the code is a bug.

Version 2 adds a lock, several chains in one folder, a link from a new chain to the log before
it, and more fields about who ran a command and where its output is. Logs written in version 1
stay as they are: they are read and verified by the version 1 rules, which this page keeps.

This page describes version 2, **revision 3**. A revision adds record kinds and never changes a
kind or the `v` field, so no new chain is started. Revision 2 adds the kind `remote` (section
3.2): what the terminal knows about the ssh connection a command ran in. Revision 3 adds the
kind `nested` (section 3.2): the command a command ran inside. A verifier of an earlier revision
reads a record of a later kind as a kind it does not know: it still checks the record's place
in the chain (rules 2 and 4) and counts it.

## 1. Files

The plugin's data folder holds:

| Path | What |
|---|---|
| `LOCK` | the lock of the main chain (section 1.1) |
| `log/seg-<index>-<day>.jsonl` | a version 1 chain, if the plugin ran before version 2. Sealed: only version 1 `retention` records are ever appended to it. |
| `log2/seg-<index>-<day>.jsonl` | the main version 2 chain |
| `log2@<run>/seg-<index>-<day>.jsonl`, `log2@<run>/LOCK` | the chain of a second instance that could not take the lock (`<run>`: 16 lower-case hex digits) |
| `recordings/*.cast` | session recordings, asciicast v2 (section 7). Not chained. |
| `out/out-<index>-<day>.bin` | stored command output of the main chain: frames (section 9). Not chained; the records that name the frames are. |
| `out/spool/<run>-<pane>-<capture>.part` | the output of a command that is still running (section 9.4) |
| `out@<run>/…` | the same for a secondary instance's chain `log2@<run>` |
| `index/<chain>.rows`, `index/<chain>.text` | the index of a chain (section 10): rebuilt from the chain whenever it does not match; never needed to verify |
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
a file the user chose; it verifies with the same rules (section 5, "export mode"). An export
from a window that is a session of the session daemon holds that daemon's records
too (section 1.2).

### 1.1 The lock

The writer of the main chain holds an exclusive advisory lock (`flock` on Linux, a file lock on
Windows) on `LOCK` for as long as it writes; the operating system releases it when the process
ends, however it ends. The file's text (process id and start time) is for a person reading it
and is never trusted.

A writer takes the lock before it reads the end of any chain. One that cannot take it (another
process holds it) does not touch `log2/`: it writes its own chain in `log2@<run>/`, holding the
`LOCK` in that folder, and its `session` records say `"instance":"secondary"` and name the
holder as the data folder's `LOCK` file names it. On Windows a locked file cannot be read by
another process, so a secondary instance there names no holder.

### 1.2 The session service's part of an export

In a window that is a session of the session daemon, an export (plain or with
output) holds the window's own export as described here, then one line
`{"audit_export_part":1,"source":"session service","chain":<folder>,"cut":<bool>}`, then the
lines of the service's own chain exactly as it keeps them (its newest segments that fit the
export's 64 MiB, `cut` true when older ones were left out), read from the service a page at a
time (PROTOCOL.md op 10). The service's stored output is not in the file. `audit-log verify` of
such a file verifies the window's part as before (with `--pubkey` and `--anchor` applying to it)
and the service's part as an export of its own chain, against the key its own records carry.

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
| `settings` | `command_text` (bool), `retention_days` (u64), `redact_patterns` (u64: how many user patterns are active; never the patterns), `recording_profiles` (u64), `recording_max_mb` (u64), `rejected_patterns` (u64); version 2 adds the output settings in force: `output_capture` (bool), `output_command_kb`, `output_budget_mb`, `output_days` (u64), `output_fullscreen` (`marker` or `keep`), `output_unmarked`, `output_encrypt` (bool) |
| `gap` | `reason` (string, section 4), `count` (u64?), `kinds` (list), `detail` (string) |
| `key` | `previous` (hex?), `current` (hex?): the signing key changes from here on; `previous` is null when the chain was not signed before |
| `retention` | `removed_through_seq` (u64), `removed_through_hash` (hash), `segments` (u64: removed by this pass), `days` (u64); version 2 adds `log` (string?, section 6) |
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
| `output-retention` | `files` (u64), `through_file` (string), `bytes` (u64), `reason` (`budget` or `age`), `folder` (string?: null for the chain's own output folder, else the output folder of an ended secondary instance, section 6) |
| `access` | `event` (`opened`, `closed`), `client` (u64), `peer` (string: `admin`, `not-admin` or `unknown`, as far as the writer knows the reader), `admin` (bool), `requests`, `bytes` (u64: requests answered and bytes sent so far), `ended` (string?: null when opened; when closed `normal`, `refused`, `detached`, `plugin-gone`, `limit` or `malformed`) |
| `remote` (revision 2) | `run` (string), `pane` (u64), `cmd` (u64: the command's count; 0 for a slice), `from` (u64?: the slice's start; null for a command), `via` (`ssh`), `alias` (string), `env` (string?: `wsl:<distribution>` when the ssh ran inside WSL), `target` (string?: `user@hostname:port` as `ssh -G` gave it), `jump` (string?: the jump host), `group` (string?: the host's group in the SSH Manager), `marks` (`injected`, `plain` or `fallback-enter`), `parent_cmd` (u64?: the local command this one ran under), `source` (string: the id of the plugin that opened the pane) |
| `nested` (revision 3) | `run` (string), `pane` (u64), `cmd` (u64: the command's count, at least 1), `parent_cmd` (u64: the count of the command of the same pane it ran inside, at least 1 and not `cmd`) |

**The `nested` record.** The shell the terminal starts in a pane marks its commands with a secret
of that pane, which no program started from the shell is given. While a command it marked runs,
marks without the secret (written by a program that command ran: the shell of a host reached
with a typed `ssh`, a shell started by hand) are commands of their own **inside** it: they never
end it, and each gets its own `begin` and `command` records. The writer appends one `nested`
record right after the `begin` record of such a command (after its `remote` record, if it has
one), naming the command it ran inside; that command's own record ends after it with its real
end. The output of a command inside another is stored with it only: the outer command's output
stops where the first one starts, and what lies between them, and after the last one until the
outer command ends, is stored as slices (`output` records). Like the rest of `begin`, the
fields come from the terminal side: the record says which marks the terminal told apart, not
what the inner commands were.

**The `remote` record.** In a pane the terminal opened itself with ssh (from the SSH Manager), the
writer appends one `remote` record right after each `begin` record (same `run`, `pane` and
`cmd`, `from` null) and right after each slice's `output` record (`cmd` 0, `from` the slice's
`from`). Its fields are known to the terminal that started the ssh: it chose the alias and read
the target from the ssh configuration. The `begin` and `command` fields of the same command
(`host`, `command`, `cwd`, `exit` and the output) are what the host on the other end sent, and
that host can forge them. `marks` says how commands were told apart: `injected` (the command
marks were sent to the host's shell for this login and came back), `plain` (not sent: the pane
is one entry), `fallback-enter` (not sent: entries are cut at each Enter).

Bounds a reader holds a `remote` record to (a record outside them is ignored by the index and
not shown as a fact): `run` 16 lower-case hex digits; `cmd` 0 exactly when `from` is set;
`alias` 1 to 255 bytes of ASCII letters, digits, `.`, `-`, `_`, `@` and `:`, not starting with
`-`; `target` and `jump` at most 300 bytes, `group` at most 64, `env` at most 80 and starting
`wsl:` with a name after it, none of them empty or holding a control or direction-changing
character; `source` a plugin id (reverse DNS: at least three dot-separated parts of `a-z`,
`0-9` and `-`, 5 to 64 bytes).

The **output fields**, in order: `out_state` (string), `out_frame` (string?: the frame id,
32 hex digits), `out_hash` (hash?), `out_file` (string?: the output file's name), `out_offset`
(u64?: where the frame starts in it), `out_stored` (u64?: the frame's bytes in the file),
`out_bytes` (u64?: what the program wrote, kept or not, as the terminal counted it), `out_cut`
(u64?: bytes not kept in the middle), `out_lost` (u64?: bytes the terminal could not keep),
`out_fullscreen_ms` (u64?: time a full-screen program ran), `out_redacted` (list: the rules
that hid something in the output, each `<rule>:<count>`). `out_state`:

- `stored`: the frame is in `out_file` at `out_offset` (section 9);
- `none`: output was being stored and the command wrote nothing;
- `off`: output was not stored (switched off, command text off, or the terminal cannot pass it
  on);
- `not-matched`: the audit log did not see the command start (it started while the command ran),
  so its output was not attached;
- `lost`: nothing could be kept (the terminal lost it, or writing failed: then a `write-failed`
  gap with kinds `["output"]`);
- `removed`: never written; what a reader reports when retention removed the frame's file.

`out_hash` is SHA-256 over the 16 bytes of the frame id, the frame's 32-byte **blind** and the
frame's events uncompressed and unencrypted (sections 9.2 and 9.3), so the chain covers the
output and an export with output can be checked. The blind is 32 random bytes that live only
inside the frame (inside its seal when it is sealed), never in a record: without it, someone who
holds the log but not the key could test guesses of a short output (a PIN, a printed password)
against `out_hash`; with it, the hash confirms nothing to anyone who cannot read the frame. Equal
outputs hash differently.

The current writer fills `session`, `chain`, `pane`, `begin`, `command`, `output` (slices of
panes without shell integration, and what lies between commands inside another), `output-retention`,
`settings`, `remote` and `nested`. `access` is written by the
instance whose log another reads over the `audit` channel (PROTOCOL.md): one record when the
channel opens (also when the reader is refused) and one when it closes.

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
many it saw. A verifier of revision 1 does so with `remote` records.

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
| `plugin-inactive` | (hosts that give the reason) events happened while the plugin was not running: disabled, unloaded or restarting, or still starting past what the host keeps for a starting plugin (at most 1024 events or 1 MiB, for at most 10 s, or 2 s while another plugin captures output), or failed to start; `kinds` names them | events lost |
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
   (one without `log`, or with `log` null) whose `removed_through_seq` is at least that
   `seq` − 1 and, when equal, whose `removed_through_hash` equals that `prev`
   (`removed-segment` otherwise); in export mode the start is accepted and reported.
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
`export` checkpoint (**sealed**), the format version, the forks, a version 2 chain's link, and
the **findings**.

A finding is not a break: the chain still verifies, and verification goes on. Revision 2 has one:
**orphan-remote**, a `remote` record whose `cmd` is not 0 and names no command of its `run` and
`pane` that has a `begin` record and no `command` record yet. It is looked for only for runs whose
`session` `start` record is in the part verified (an earlier `begin` may have been removed or not
exported); the verifier follows at most 65 536 open commands. Each finding is reported with its
segment, line and `seq`.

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
- **The version 1 log removed whole** by hand: the link check reports it absent. When
  retention removed it, the chain says so (section 6) and the link check reports when.
- Anything written before the plugin saw it: the terminal side supplies command text,
  directories and exit codes, and a program can forge shell integration marks and the folder
  it reports. In a pane connected with ssh the host on the other end supplies them; only the
  `remote` record's fields come from the terminal itself.

### 5.2 Links

For every version 2 chain whose `chain` record names a `previous` folder, the verifier reads
that folder's last record by position (as in section 3.3) and compares it with
`previous_seq` and `previous_hash`: **matches**, **differs** (the old log was changed after the
link was written: a failure), **removed** (the folder is gone or empty and the chain holds a
`retention` record whose `log` names it: reported with that record's time), or **absent** (the
folder is gone or empty and nothing says why: reported, not a failure). A data folder verifies
when every chain verifies and no link differs.

## 6. Retention

Segments whose day is older than `retention_days` (default 90) are removed from the oldest
end, never the open segment. Before deleting anything the writer appends a `retention`
record naming the last removed `seq` and its hash, and syncs it; a crash between the record
and the deletions leaves extra segments, which rule 6 accepts.

The holder of the lock applies retention to the sealed version 1 chain first, by the same rule,
with a version 1 `retention` record appended to its newest segment, which stays while any
segment stays. When every segment of the version 1 chain is past the period, all of them are
removed. Nothing is appended to a version 1 chain whose newest segment does not end in a
complete, valid record. When every segment of the version 1 chain goes, the holder first appends
to the main chain a version 2 `retention` record with `log` = `"log"`, `removed_through_seq` and
`removed_through_hash` = the version 1 log's last record as the `chain` record names it (else as
read before removing), `segments` and `days`, syncs it, then removes the segments. Then the main
chain. A secondary instance trims only its own chain while it runs.

**Ended secondary instances.** A secondary instance holds the `LOCK` in its chain folder
`log2@<run>/` for the life of its writer. The holder of the main lock, on every timer tick and at
start, takes that lock for each other `log2@<run>/` it can (the writer has ended); a folder whose
lock is held is never touched. For one it took: its output folder `out@<run>/` follows the output
rule below (`output-retention` records with `folder` = `out@<run>`, and spool files older than
`output_days`, a crash nobody recovers, with `folder` = `out@<run>/spool`); its chain, once its
newest segment is older than `retention_days`, is removed whole after a version 2 `retention`
record in the main chain with `log` = `log2@<run>` naming that chain's last record. Each record is
synced before the files go; empty folders are removed.

**Output** (section 9) has its own limits: `output_budget_mb` (default 2048) and `output_days`
(default 90). On every timer tick (30 s), after a new output file was started, and at start:
while the instance's output folder (its files and its spool) holds more than the budget, or its
oldest file's day is more than `output_days` days back, the writer appends an
`output-retention` record (`files`: how many, `through_file`: the newest removed, `bytes`,
`reason` `age` or `budget`), syncs it, then removes those whole files, oldest first. By budget
it never removes the file new frames go to. The records that name removed frames stay and still
verify; a reader reports their output `removed`, with the time of the `output-retention` record
whose `through_file` is that file or a later one (and whose `folder` names that folder).

## 7. Recordings

asciicast v2 (asciinema's published format description,
`docs.asciinema.org/manual/asciicast/v2/`): a header line `{"version": 2, "width": W,
"height": H, "timestamp": T}` and event lines `[time, "o", data]` (output, time in seconds
since the start as a decimal number, data a UTF-8 string) and `[time, "r", "COLSxROWS"]`
(resize), plus `[time, "m", label]` markers this plugin writes when a recording is cut at
its size limit. Input (`"i"`) is never written.

Redaction applies to output before it is written, with the rules and the text view of section
9.1: each line is matched as it reads on the screen, wherever the terminal split it into
events. Unlike stored output, a recording keeps every escape sequence, so it replays as it
looked: a match is replaced by `[REDACTED:<rule>]` followed by the escape sequences and control
bytes that sat inside it, in their order, and no UTF-8 character is cut. Control strings are
kept, their payload matched on its own; a clipboard write (`OSC 52`) is left out whole. A line
is held until it ends (`\n` or `\r` outside escape sequences), until the recording ends, or up
to the window of section 9.1; a resize does not end it. Each `o` event carries the time its
bytes came (a marker the time of the secret's first character), never earlier than an event
already written.

A value the rules recognise is also hidden where a piece of it, four characters or longer,
stands without its name: in what follows for 10 s of the recording, within a line, by its
rule's marker; and in what was already written since the event that holds the last
`OSC 133 ; C` before it (the whole file without one), at most the last 4 MiB, read as text
across events and line ends, each hidden character overwritten in place by as many `*` as its
bytes in the file, so the file keeps its size and every event its time.

Recordings written by earlier versions were redacted on the raw bytes, in chunks that ended at
a line feed, at 4 KiB, or after a pause of more than 0.5 s: escape sequences inside a secret,
or a chunk boundary in one, could leave it unredacted. `audit-log scan-recordings <folder|file>…
[--pattern REGEX]…` reads recordings with today's rules, writes nothing, and prints the file and
line numbers of every match that is more than a marker, with the rule, never the text (exit 0
when it finds nothing, 1 when it finds something, 2 on a usage or read error).

## 8. Durability

Each record is one `write` of the whole line. Segments are `fsync`ed (data) after every
signed record, after every gap record, at rotation, retention and shutdown, and otherwise
at the end of an event batch at most once per second; new and removed segment files are
followed by a folder `fsync` on Unix. A crash can lose at most the records of the last
second and leave one torn line, which the next start cuts off and records as `torn-record`.

## 9. Stored command output

On a terminal that can pass command output to plugins (API 1.3), with "Store command output"
and "Log command text" on, the plugin stores what each command wrote between the shell's
"command starts" and "command ends" marks, as the terminal kept it: the first and last part
(half of `output_command_kb` each), the middle replaced by a `cut`; a full-screen program as a
marker unless `output_fullscreen` is `keep`; panes without shell integration as slices (an
`output` record each) when `output_unmarked` is on. The prompt and the echo of the command line
are not stored.

### 9.1 Redaction first

Output is redacted before any byte of it reaches the disk, spool included. It is best effort:
the rules (`src/redact.rs`, the same as for command lines, plus the user's patterns) recognise
common secrets; a secret they do not recognise is stored, and rules written for command lines
also fire on help pages that show options such as `--password X`.

- Only text and CSI sequences (colours, cursor movement) are stored. **Control strings** (OSC,
  DCS, SOS, PM and APC: window titles, reported folders, link targets, clipboard writes, images)
  are dropped whole with their terminator (BEL for OSC, ST as `ESC \` or the 8-bit 0x9C), also
  when unterminated: up to CAN or SUB, or the `ESC` that starts the next sequence (which is
  kept), or the end of the output. Their 8-bit introducers (0x90, 0x98, 0x9D, 0x9E, 0x9F) count
  only where the byte is not part of a UTF-8 character, so text is never dropped. They are
  counted in `out_redacted` as `strings:<n>`.
- Lines end at `\n` or `\r` outside escape sequences. Each line is matched as it reads on the
  screen: escape sequences and control characters other than tab are skipped, invalid UTF-8
  bytes read as U+FFFD. A match replaces
  the bytes from its first character to its last, escape sequences inside included, by
  `[REDACTED:<rule>]`; every other byte is stored as the program wrote it.
- A line longer than 4 KiB of text (or 16 KiB with its escape sequences) is matched in windows
  of 4 KiB that overlap by 512 bytes; the last 512 bytes of text already written are matched
  again with the next window, so a name at the end of one window still hides its value in the
  next. A `resize` does not end a line. A secret split across `\r` updates of a progress line,
  drawn with cursor movement, or longer than a window may not be recognised.
- A private key block (`-----BEGIN … PRIVATE KEY-----` to `-----END`) is replaced line by
  line as a whole.
- A command's `command` record and frame are written when the pane's next command begins, or
  2 s after the command's end mark (or when the pane closes or the plugin stops), never after
  the next command's `begin` record of the same pane. Pieces (four characters or more) of the
  values the rules recognise in that next command line are hidden in the output too, read as
  text across `data` events and line ends, each run by the marker of the value's rule, counted
  in `out_redacted`: keys typed ahead are echoed into the running command's output in pieces.
- At a `cut` the line state starts again.
- `out_redacted` lists each rule with how many markers it wrote, and `strings` with how many
  control strings were dropped.

### 9.2 Events

A frame holds one command's (or slice's) stored output as a sequence of events. Each event is
a tag byte, a little-endian `u32` length of the value, then the value; all integers are
little-endian:

| Tag | Event | Value |
|---|---|---|
| 1 | `data` | `ms` (u32: milliseconds since the command started), then the redacted bytes (at most 65 536) |
| 2 | `cut` | `skipped` (u64: bytes not kept here), then the colour state to apply after the cut (at most 256 bytes) |
| 3 | `fullscreen` | `ms` (u64: how long a full-screen program ran), `bytes` (u64: how much it wrote) |
| 4 | `resize` | `cols` (u16), `rows` (u16) |
| 5 | `lost` | `bytes` (u64: output the terminal could not keep) |
| 6 | `end` | one byte, 1 when the exit status is known, then the exit status (i32; 0 when not known) |

The first event of a command's frame is a `resize` with the pane's size when the command
started, when the terminal said it (a reader replays the output at that width). The last event
of a frame is `end`. A `cut` with an empty colour state and `skipped` > 0 just
before `end` counts redacted output dropped over the per-command cap (2 × `output_command_kb`
KiB + 64 KiB).

### 9.3 Files and frames

An output file starts with a 32-byte header: the 8 ASCII bytes `auditout`, the version byte 1,
the id of the chain whose records name its frames (the `chain` record's `id`, 16 ASCII hex
digits), and 7 zero bytes. Then frames, one after another:

```
u32 length (little-endian: the bytes after this field) | 16-byte frame id | flags | payload
```

`flags` bit 0: the payload is encrypted; the other bits are 0. The plain payload is the frame's
**blind** (32 random bytes from the system's generator, made for this frame; see `out_hash`,
section 3.2) followed by its events; the payload is that compressed as one zstd frame (RFC 8878). Encrypted, it is that zstd frame sealed with
ChaCha20-Poly1305 (RFC 8439) as `0x01 ‖ 12-byte nonce ‖ ciphertext ‖ 16-byte tag`, under the
key `HKDF-SHA256(ikm = output key, salt = empty, info = "audit-log output frame v1" ‖ 0x00 ‖
frame id)` (RFC 5869, 32 bytes), with associated data `"audit-log output v1" ‖ 0x00 ‖ chain id
(16 ASCII) ‖ frame id`. Every frame has its own key. The output key is 32 random bytes kept in
the system keyring (the plugin's entry `output-key-v1`); it never reaches a file. Without a
keyring frames are written unencrypted. Losing the key makes the frames sealed with it
unreadable; their records still verify.

A file is closed before it would pass 64 MiB, and at a new UTC day. The writer appends a frame,
syncs the file, and only then appends the record that names it. A crash in between leaves an
**unnamed frame** that no record names: at the next start the writer cuts the newest output
file back to the end of the last frame a record of the chain's two newest segments names
(or to its header, when that record names an older file); otherwise unnamed frames go with
their file under retention.

### 9.4 The spool

While a command runs its redacted output is appended, once per batch of events, to
`out/spool/<run>-<pane>-<capture>.part` as chunks: `u32` length (the bytes after it), a flag
byte (bit 0 sealed, bit 1 the first chunk), the payload. The first chunk is a JSON object that
says what the command was (its `begin` fields, already redacted), or for a slice `run`, `pane`
and `from`; the others are events (9.2). Sealed chunks use ChaCha20-Poly1305 under
`HKDF-SHA256(output key, empty, "audit-log output spool v1" ‖ 0x00 ‖ file name)` with
associated data `"audit-log output spool v1" ‖ 0x00 ‖ file name ‖ chunk number (u32)`. When the
command ends the frame is written from the spool and the spool file removed. At the next start a
spool file left by a crash becomes a frame of a `command` record (an `output` record for a
slice) with `state` `interrupted` and a new blind; a torn last chunk is dropped; a spool nothing
can be read from (sealed with a key not in the keyring, or damaged) gives that record with
`out_state` `lost`, and is removed too.

### 9.5 Reading

Everything read back is untrusted. A reader (`frames::read_frame`) refuses: a file without the
header; a record's `out_offset` before the header or `out_stored` out of bounds; a frame whose
length differs from `out_stored` or whose id differs from `out_frame`; flags other than bit 0;
a payload that does not open; a zstd frame with a window over 8 MiB, trailing bytes, or more
than 48 MiB (or more than 32 768 times its own size plus 1 MiB); a plain payload shorter than
its 32-byte blind; more than 1 048 576
events, an event larger than 65 552 bytes, or an unknown tag; and events whose `out_hash` does
not match. A missing file is `removed`. A frame that cannot be opened reads as stored but not
readable: its key is not in the keyring.

### 9.6 Export with output

"Export with output" writes one line `{"audit_export":2,"chain":<folder>,"frames":<n>,
"cut":<bool>}`, then the chain's lines exactly as a plain export (section 1), then one line per
frame its records name: `{"frame":"<id>","hash":"<out_hash>","blind_b64":"<base64 of the
frame's blind>","data_b64":"<base64 (RFC 4648, padded) of the events, decrypted and
uncompressed>"}`. The whole file is at most 64 MiB; frames
that do not fit, or that cannot be read, are left out and `cut` is true. `audit-log verify` of
such a file verifies the chain lines in export mode and checks every frame line: a record of
the export names the frame, its `out_hash` equals the line's `hash`, and SHA-256 of the frame
id, the decoded blind and the decoded events equals it. The file holds the output (and the
blinds) unencrypted.

## 10. Index files

Beside the chains, `index/` holds one index per chain: `<chain>.rows` and `<chain>.text`. They
are a cache for searching and are never needed to verify anything: a reader that ignores them
loses nothing. The writer of the index reads only complete lines of the chain and builds the
files again from the chain whenever they do not match it. Nothing in them is not in the chain
(command lines are the redacted ones the records hold).

Only the instance that holds the data folder's `LOCK` writes `index/`. Another process that reads
the log (a command, an agent's tool) never takes the lock, never creates `index/` and never cuts,
extends or rewrites an index file: when the files match the chain it reads the header once, then
the rows and text the header counts (bytes after them are left alone: the owner may be appending)
and keeps the rows of newer records in its own memory; when they are missing, of another layout,
shorter than the header says or do not match, it builds an index in its own memory from the
newest segments of the chain, at most 64 MiB of them, and says that older entries were not
searched. Segments and index files are opened for reading only; on Windows they are opened so
that a writer, and the removal of a segment by retention, are not blocked by the reader.

`<chain>.rows` starts with a 192-byte header, all integers little-endian:

| Bytes | What |
|---|---|
| 0..8 | `auditidx` |
| 8..12 | layout version (u32): 3 (an index of another layout is built again by its owner) |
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

Then one 96-byte row per `command`, `begin`, `session`, `gap` and `output` record, in chain
order (an `output` record, a slice, has the kind bits of `command`, flag 16, `cmd` 0, and its
`from` and `to` as start and end):

| Bytes | What |
|---|---|
| 0..8 | `started` (ms); a `session` or `gap` record's `t` |
| 8..16 | `finished` (ms), 0 when not ended |
| 16..20 | `exit` (i32, clamped) |
| 20..24 | flags: bits 0-1 the kind (0 `command`, 1 `begin`, 2 `session`, 3 `gap`); 2 exit known; 3 elevated; 4 only `requested`; 5 a `begin` whose command ended; 6 output stored; 7 output cut; 8 `superseded`; 9 `interrupted`; 10 `pane-exited`; 11 run set; 12 a `session` `end`; 13 a version 1 record; 14 a `begin` whose run ended before its `command` came; 15 a `remote` record labels the row (its text has the `via` field); 16 a slice; 17 a `nested` record labels the row (its text has the `parent` field) |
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
gap's text is its `reason` and `detail`; a slice's text is seven empty fields. A row that a
`remote` record labels (flag 15) has an eighth field, `via`: the record's `alias`, `target` and
`group`, each without control or direction-changing characters and at most 256 bytes, joined
by the byte `0x1F`. The index puts it on the `begin` row the record follows, on the `command`
row that ends that `begin`, and on the slice's row. When the row was written before the
`remote` record was read, its text is written again, with the field, at the end of the text
file, and the row is changed to point at it. A row that a `nested` record labels (flag 17) has
a ninth field, `parent` (the eighth is then empty when no `remote` record labels the row): the
record's `parent_cmd` in decimal, the byte `0x1F`, and the command line of that command's
`begin` row (at most 256 bytes; nothing when the index no longer follows that `begin`). It is put
on the `begin` and `command` rows of the command as `via` is. The words of a search are not
matched against it. Whoever shows a row reads the record at its offset and checks the hash
prefix; a row that does not match makes the whole index be built again.
