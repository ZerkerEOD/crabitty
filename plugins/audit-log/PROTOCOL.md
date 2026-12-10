# The `audit` protocol, version 1

How one audit-log plugin reads the log of another: the plugin in a window reads the log kept by
the session service of the same machine, or of a host reached over ssh. Written so that someone
can build either side from this page alone. The Rust implementation is `src/proto.rs` (messages
and the serving side) and `src/remote.rs` (the reading side). FORMAT.md is the record format the
answers carry.

## 1. The channel

The serving plugin declares a served channel and the reading plugin an opened one:

```toml
[[channel]]              # the session service's instance serves it
name = "audit"
readonly = "deny"        # read-only clients cannot open it
peers = ["local", "ssh"] # only this machine's own connections and ssh

[[channel]]              # the window's instance opens it
name = "audit"
plugin = "io.zerkersec.audit-log"
```

The session service refuses every other kind of connection (a paired device, an account the
owner shares sessions with) before the serving plugin hears of the channel. The serving plugin
then serves only a connection the host says is an administrator connection (the host's
`on-channel-peer` call, which comes before `opened`) and whose role is read-write. Any other is
sent one error message (section 4, code `refused`) and the channel is closed.

Every open and every close of the channel writes an `access` record into the log being read
(FORMAT.md section 3.2). Nothing else a reader does is written: no request writes, deletes,
rotates or changes a setting. (The serving side keeps an index of its own log, FORMAT.md
section 10, whether anyone reads it or not.)

## 2. Messages

Each channel message is one message. Values use the plugin RPC's value encoding: unsigned
integers as unsigned LEB128, signed ones as signed LEB128, a `bool` as one byte 0 or 1, a
string as its length (u32) and its UTF-8 bytes, a list as its length (u32) and its items, an
`option` as a byte 0 (none) or 1 followed by the value, a variant as its case (u32) and its
payload.

```
message = 0x41, version (byte, 1), request id (u32), op (byte), body
```

A request's op is one of section 3; its answer carries the same request id and the op with its
high bit set (`op | 0x80`), or op `0xFF` for an error (section 4). An answer is at most 48 KiB;
a request at most 8 KiB. The reader chooses request ids; an id may be used again once its
answer came.

## 3. Requests and answers

| op | Request | Answer |
|---|---|---|
| 1 | `Hello`: versions (list of bytes, at most 8) | `proto` (byte), plugin version (string ≤ 64), machine (string? ≤ 255), account (string? ≤ 255), chains (list of chain folder names, ≤ 64), public key (string?: 64 hex digits), anchor (option of seq (u64) and hash (64 hex digits)), what it can do (list of strings ≤ 16) |
| 2 | `Search`: filter (3.1), cursor (string? ≤ 512), limit (u32, 1 to 500) | rows (list ≤ 500 of 3.2), next (string? ≤ 512), done (bool), note (string? ≤ 512) |
| 3 | `Timeline`: run (string: empty or 16 hex digits), pane (u64), at (3.3), before (u32 ≤ 200), after (u32 ≤ 200) | rows (list of 3.2, oldest first), prev (row id?), next (row id?) |
| 4 | `Details`: row id (string ≤ 128) | row id, seq (u64), proof lines (list ≤ 256, at most 48 KiB together; the first is the record), proof state (variant: 0 `signed(key)`, 1 `not signed yet`, 2 `too long`) |
| 5 | `Output`: row id, from (u64), max (u32 ≤ 48 KiB) | events (list ≤ 4096 of 3.4), next (u64?), total (u64) |
| 6 | `Panes`: from (u64?), to (u64?) (ms) | panes (list ≤ 500 of 3.5), cut (bool: some did not fit) |
| 7 | `Verify` | ok (bool), chains (list ≤ 64 of 3.6), text (string ≤ 4096) |
| 8 | `Cancel`: request id (u32) | (empty) |
| 9 | `Records`: list filter (3.7), cursor (string? ≤ 512), limit (u32, 1 to 500) | rows (list ≤ 500 of 3.8), next (string? ≤ 512) |
| 10 | `Export`: cursor (string? ≤ 64), max (u32, 1 to 40 960) | chain (string ≤ 64: a chain folder name), bytes (≤ 40 960), next (string? ≤ 64), cut (bool) |
| 11 | `SearchIn`: filter (3.1) followed by its names (list ≤ 64 of strings ≤ 255), connection alias (string? ≤ 255) and group (string? ≤ 64) (3.9), cursor (string? ≤ 512), limit (u32, 1 to 500) | as `Search`, each row followed by its connection (3.9) |
| 12 | `DetailsVia`: row id (string ≤ 128) | as `Details`, followed by the line of the command's `remote` record (string? ≤ 65 536) |
| 13 | `TimelineVia`: as `Timeline` | as `Timeline`, each row followed by its connection (3.9) |
| 75, 76, 77 | ops 11, 12 and 13 with the bit `0x40`: the same request | the same answer, each row's connection followed by its parent, and a `DetailsVia` answer's `remote` line followed by the record's parent (3.10); the answer's op carries the bit too |

`Hello`'s "what it can do" names the requests the server knows besides `Hello` and `Cancel`:
`search`, `timeline`, `details`, `output`, `panes`, `verify`, and `records`, `export`,
`search-in`, `details-via`, `timeline-via` and `parents` from the version of the plugin that
added each. A reader sends ops 11 to 13 only to a server that names them, and only to the session
service of its own machine (section 3.9), and sets the bit `0x40` on them only when the server
also names `parents` (section 3.10). A server that does not know a request answers `unsupported` (section 4)
and keeps the channel open, so a reader can ask an older server and say what it cannot do.

A search page is newest first; `next` continues below its last row, and the same cursor gives
the same page while the log only grows. A cursor whose rows were removed by retention gives the
next older page and the note "Older entries were removed after the time set for keeping logs."
One search answer takes at most 200 ms of the server's time: `done` is false and `next` set
when it stopped early, also with fewer rows than asked. A timeline's `prev` is the row just
before the page (ask at it with `after` 0 for the older page), `next` the row just after it.

A proof is the record's line and the lines after it up to the next record with a signature (a
`checkpoint` or a segment header), at most 256 lines and 40 KiB: `signed(key)` when it reaches
one, `not signed yet` when the chain ends first, `too long` otherwise. The reader checks it
itself (section 5).

### 3.1 Filter

words (list ≤ 16 of strings ≤ 128), output (bool: also search stored output), from (u64?), to
(u64?), exit (variant: 0 any, 1 ok, 2 failed, 3 `code(s32)`), session name, window title, tab
title, host, account (each string? ≤ 256), pane (option of run (string) and pane (u64)),
elevated only (bool), running only (bool). Words and field filters are case-insensitive
substrings; every word must be in the command line, folder, host, account, session name or a
title (or the output, with the switch).

### 3.2 Row

id (string ≤ 128: `local|<chain>|<segment>|<line>`, a position in the server's own log), kind
(byte: 0 command, 1 running, 2 session, 3 gap), at (u64 ms), ended (u64?), exit (s32?), run
(string: empty or 16 hex digits), pane (u64), cmd (u64), state (string? ≤ 32), command (string?
≤ 4096), cwd, host, account, session name, window title, tab title, elevated, elevated by
(string? ≤ 256 each), output (option of: state (string ≤ 16), bytes, stored, cut, lost (u64?
each)), text (string? ≤ 256: what a session or gap row says), excerpt (string? ≤ 2048: the
output line that matched).

### 3.3 At

A variant: 0 the newest row, 1 `row(row id)`, 2 `time(u64 ms)` (the newest row at or before it).

### 3.4 Output events

A variant: 0 `data(ms u32, bytes)`, 1 `cut(skipped u64, sgr bytes ≤ 256)`, 2 `fullscreen(ms
u64, bytes u64)`, 3 `resize(cols u16, rows u16)`, 4 `lost(bytes u64)`, 5 `end(exit s32?)`.
`from` and `next` are positions the server chose; a reader passes them back unchanged.

### 3.5 Pane

run (string), pane (u64), session name, window title, tab title, host (string? ≤ 256 each),
first, last (u64 ms), count (u64).

### 3.6 Chain result

name (a chain folder name), ok (bool), records, signed, unsigned tail (u64), first break
(string? ≤ 256), forks (u64), key (string?).

### 3.7 List filter

from, to (u64? ms: records at or after, and before), exit (byte: 0 any, 1 succeeded, 2 failed;
commands only), pane (u64?), text (string ≤ 256: case-insensitive, in the command line, folder,
gap reason and note, profile, recording file or kind), checkpoints (bool: also list checkpoints
and the start of each log file), housekeeping (bool: list every start, stop, settings change and
pane on its own row instead of one row per run). The record list's own filter.

### 3.8 List row

id (string ≤ 128: a row id as in 3.2, a position in the server's log), at (u64 ms: the time the
list sorts the row by), title (string ≤ 512), detail (string? ≤ 512), group (string? ≤ 64: a day
heading), badges (list ≤ 8 of strings ≤ 32), tone (byte: 0 normal, 1 accent, 2 warning, 3
error).

`Records` answers with the rows the server's own record list shows for the filter, newest first,
as that list words them (a run of the audit log as one row unless housekeeping is asked, the
server's local time in the words): its records of every kind the list shows, never stored output
or a recording. A page ends at 500 rows or when the next row would not fit in the answer; `next`
continues after its last row. The server keeps the state of at most 16 lists; the same cursor
gives the same rows while it is kept (and a new `next`), and a cursor no longer kept is answered
`gone`. A cursor asked with another filter than the one its list started with is `malformed`.

`Export` answers with the bytes of the server's own chain (the one its running log writes), as
an export of it holds them (FORMAT.md section 1): its newest segments that fit 64 MiB together,
oldest first, `cut` true when older ones were left out. A page ends at the end of a line unless
one line is longer than a page; `next` continues after it, and the last page has none. The bytes
are the chain's lines exactly, records of every kind, never stored output or a recording. A
window that is a session of the server puts them in its own export (FORMAT.md section 1.2).

### 3.9 Names and connections (ops 11 to 13)

A reader that searches its own machine's logs for the commands that ran on some other computers
narrows the search by names: a row matches when the host its shell reported equals one of the
names, or the alias of the ssh connection the terminal opened for it does (whole names, without
regard to case). The connection alias and the group narrow the same way, by the connection the
terminal opened. These names describe the person's own computers: a reader sends them only to
the session service of its own machine, never over ssh to another computer. A server without
`search-in` gets op 2 instead, with the plain filter, and the reader narrows the rows itself.

A row's connection is an option of: alias (string ≤ 255, the ssh alias rule), target (string? ≤
256: `user@hostname:port`) and group (string? ≤ 256). It is what the terminal of the serving
machine knew when it opened the connection, not what the remote shell said. A reader keeps it
only from its own machine's session service; from any other server it drops it. A `DetailsVia`
answer adds the line of the `remote` record (FORMAT.md) of the command; the reader uses it only
when it parses as such a record of the same run, pane and command, and leaves it out of the
proof. A server whose `DetailsVia` answer would not fit 48 KiB leaves that line out.

### 3.10 Parents (ops 11 to 13 with the bit `0x40`)

A command can have run inside another command of its pane (FORMAT.md, the `nested` record: the
shell of a host reached with a typed `ssh`, for instance). Its parent is an option of: the parent's
command count in the pane (u64, at least 1) and its command line as its own row has it (string? ≤
256). In an answer to a request with the bit, every row's connection (3.9) is followed by its
parent, and a `DetailsVia` answer's `remote` line by the record's parent. The answer's op is the
request's with the bit, so an answer without it is read as before. A reader sets the bit only on a
request to a server that names `parents` in `Hello`; an older server is asked ops 11 to 13 as
before and its rows have no parent. Like the connection, a reader keeps the parent only from its
own machine's session service, and cleans its command line as every other text of a row.

## 4. Errors and limits

An error answer is op `0xFF` with a code (byte) and a sentence (string ≤ 512):

| Code | When |
|---|---|
| 1 unsupported | an op this version does not know; the channel stays open |
| 2 busy | four requests are open already (the fifth is answered at once and not counted) |
| 3 malformed | a message that cannot be read (request id 0 when even the id cannot), or an id that is open already |
| 4 refused | this connection may not read the log (sent once, then the channel closes) |
| 5 cancelled | cancelled by `Cancel`, or replaced by a newer search |
| 6 gone | the row is not in the log, or was removed after the retention period; a `Records` cursor no longer kept |
| 7 failed | anything else; the sentence says |

At most four requests are open per channel: a request is open until its answer has been sent.
With answers of at most 48 KiB this keeps the 256 KiB a channel may have in flight. Three
malformed messages in a row close the channel. A server whose answer the channel cannot take
yet keeps it and sends it later; it never drops one.

## 5. Reading safely

Everything a server sends is untrusted. The reader decodes every answer with the bounds above
and refuses an answer with bytes left over; three answers in a row it cannot read end the
source. It cleans every string of control and bidirectional characters before it shows or
keeps it, keeps a host's row ids apart from its own (they name positions in the host's log, not
in this one), and never uses a remote string as a file name or a format.

The first `Hello` of a host pins its public key (`remotes/<hex>.pin`, FORMAT.md section 1); a
later key that differs keeps the pin and marks the host until the person accepts the new key.
The machine name a host's `Hello` gives is kept beside the pin (`remotes/<hex>.name`, cleaned, at
most 255 bytes, readable by the owner only), to match the reader's own records of commands that
ran there; nothing else a host says is kept.
The details of a host's record are built from the proof's first line, not from anything else
the host says, and the proof is checked: every line parses as a record, links to the line
before it (its `prev` is that line's hash and its `seq` one more), and the last line, when
signed, carries the pinned key and a valid signature by it (FORMAT.md section 3.4). Only then
is the record shown as verified. A first connection over a compromised ssh connection could pin
a wrong key; ssh's own host key check is the defence.

## 6. The `record` channel

How the window's instance asks the session service's instance to record a pane of a session
window ("Audit Log: Record This Pane"). The pane's output is the service's, so the service's
instance records it with its own recorder, into its own log and recordings folder, exactly as it
records any pane switched on: the output is redacted before it is written, input is never
recorded, and the recording's records are the `recording` and `gap` records of FORMAT.md. The
channel itself writes nothing to the log. The Rust implementation is `src/winrec.rs`.

```toml
[[channel]]              # the session service's instance serves it
name = "record"
readonly = "deny"
peers = ["local"]        # only this machine's own connections

[[channel]]              # the window's instance opens it
name = "record"
plugin = "io.zerkersec.audit-log"
```

The window's instance opens it to this machine's own session service (`channels3.open-host` with
no host), and only for a pane that the host's `sessions3.pane-place` places in a session of that
service, not attached read-only and not a tmux mirror. The serving plugin serves only a
connection the host says is an administrator connection, with role read-write; any other gets one
`refused` (session and pane 0) and the channel closes. It switches only a pane its own host places
in the session the request names, and refuses a tmux mirror.

Each message is one channel message of at most 1 KiB, in the value encoding of section 2:

```
message = 0x52, version (byte, 1), op (byte), body
```

| op | Message | Body |
|---|---|---|
| 1 | `toggle` (window → service): switch recording of the pane on or off | session (u64), pane (u64), both the service's ids |
| 0x81 | `state` (service → window): the pane is now recorded or not | session (u64), pane (u64), on (bool) |
| 0x82 | `ended` (service → window): a recording this channel switched on ended by itself (the pane closed, the recording could not be written) | session (u64), pane (u64) |
| 0xFF | `refused` (service → window): not done | session (u64), pane (u64), sentence (string ≤ 512) |

A window has at most 16 `toggle` messages unanswered. A message that cannot be read is answered
`refused` with session and pane 0. A recording does not end when the channel closes: it belongs
to the pane and ends when the pane closes or the service stops. When the service stops, its
channels close, and the window counts none of its recordings any more.
