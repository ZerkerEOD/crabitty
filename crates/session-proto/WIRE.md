# Attach protocol, version 1.0-draft: wire format

Normative description of every byte of the attach protocol
(`docs/specs/remote-sessions.md` section 6; this file is the "WIRE.md" of
spec 6.14). The code that implements it is `src/codec*` (frames, kinds,
bodies, caps), `src/records.rs` (record stream) and `src/snapshot*`
(section container). Golden bytes: `tests/fixtures/messages/` (one file per
kind), `tests/fixtures/nested-intents.bin`, `tests/fixtures/nested-phase6.bin`
(every variant of the Phase 6 enums of section 6) and `tests/fixtures/snapshots/`.
While the protocol is frozen, changing any of them needs a protocol version
change; until the owner freezes it (spec 6.3) it is `1.0-draft`.

All multi-byte fixed-width integers are little-endian.

## 1. Transport and frames

The protocol runs over one reliable, ordered byte stream (spec 6.1). The
stream is a sequence of frames, each an 8-byte header and a body:

| Offset | Size | Field | Rule |
|---|---|---|---|
| 0 | 4 | `len` (u32 LE) | body bytes, `0..=max_frame` |
| 4 | 1 | `lane` | 0 to 4 (section 2); anything else closes |
| 5 | 1 | `kind` | message kind on that lane (section 4); unknown closes |
| 6 | 1 | `flags` | bit 0 `MORE`, bit 1 `ZSTD`; other bits must be 0 |
| 7 | 1 | reserved | must be 0 |

- `max_frame` is 256 KiB (262 144) until the hello exchange settles it to
  the minimum of both sides' values, each in 64 KiB to 1 MiB.
- `MORE`: the message continues in the next frame **of the same lane**. The
  frames of one message are contiguous within their lane and carry the same
  `kind`; frames of other lanes may come between them. A continuation with a
  different `kind` closes the connection.
- `ZSTD`: the reassembled body is one zstd frame (RFC 8878). Set on the
  first fragment only (on a continuation it closes the connection), and
  only when feature `ZSTD` was negotiated (otherwise it closes).
- A zero-length body is one frame with `len = 0`.
- The bridge preamble magic (spec 4.2) read as a `len` exceeds 1 MiB, so it
  can never be mistaken for a frame.

### 1.1 Fragment sizes and send order (sender rules)

| Lane | Name | Priority | Largest fragment |
|---|---|---|---|
| 0 | control | 1 (first) | `max_frame` |
| 1 | input | 2 | `max_frame` |
| 2 | stream | 3 | min(`max_frame`, 64 KiB) |
| 4 | plugin | 4 | `max_frame` |
| 3 | bulk | 5 (last) | min(`max_frame`, 16 KiB) |

Before each frame a sender picks the highest-priority lane with data; the
stream lane picks its next message round-robin over panes (by pane id,
starting after the pane served last). A receiver does not depend on these
rules.

### 1.2 Compression

A sender with `ZSTD` negotiated may compress a message body over 1024
bytes. It sends the compressed form only when it is smaller and expands at
most 256 times (the receiver's ratio cap); otherwise the body goes plain.
This implementation compresses with `ruzstd` 0.9.1 at its "fastest" level
(no checksum, 128 KiB window).

A receiver decompresses with an output cap of `min(kind cap, 256 ×
compressed length)` (section 5), accepts a window of at most
`clamp(cap, 128 KiB, 8 MiB)`, refuses a second frame or trailing bytes, and
closes the connection on any of these.

## 2. Lanes

| Value | Lane | Carries |
|---|---|---|
| 0 | control | handshake, keepalive, sessions, intents, layout, acks, requests, clipboard, notices, control-only requests |
| 1 | input | `Input` |
| 2 | stream | `Snapshot`, `Output`, `PaneGone` |
| 3 | bulk | `HistoryPage`, `BlobChunk` |
| 4 | plugin | plugin channels (feature `PLUGIN_CHANNELS`) |

## 3. Bodies: postcard

A message body is the postcard 1.x encoding of the message's fields **in the
order listed in section 4** (the order of the fields in `src/msg.rs`; a
struct never changes within a major version). There is no length or tag in
the body besides those postcard writes for the fields themselves; the frame's
`kind` names the message. A body must decode exactly: trailing bytes close
the connection.

Postcard encodings used (postcard wire format specification, version 1):

| Type | Encoding |
|---|---|
| `bool` | one byte, 0 or 1 |
| `u8` | one byte |
| `u16`, `u32`, `u64` | unsigned LEB128 varint (7 bits per byte, low first, high bit = more) |
| `i32` | zigzag (`(n << 1) ^ (n >> 31)`), then varint |
| `[T; N]`, tuples | the N elements in order, no length |
| `Vec<T>` | varint count, then the elements |
| `Vec<u8>`, `String` | varint length, then the bytes (UTF-8 for `String`) |
| `Option<T>` | byte 0 (`None`) or byte 1 then `T` |
| struct | fields in order |
| newtype struct (`PaneId(u64)`) | the inner value |
| enum | varint variant index (section 6), then the variant's fields |

Varints are written in their shortest form. A receiver (postcard 1.x)
also accepts a varint with redundant continuation bytes (`80 00` for 0) and
decodes it to the same value, so two byte strings can decode to one message;
nothing signs or hashes message bytes (every signature in a message is over
fields the receiver rebuilds), and a re-encoded message is always minimal.
A varint whose value does not fit its type is refused.

The enum variant index of the message itself is not in the body: the frame's
`kind` replaces it (section 4). The implementation maps kinds to its own
variant indices by name and adds or strips postcard's index (a varint of one
or two bytes) internally, so a lane can carry up to 255 kinds whatever the
order or number of variants in `src/msg.rs`.

Ids: `SessionId`, `TabId`, `PaneId`, `ClientId` are `u64`; `Instance`,
`ChanId` are `u32`; `IntentId`, `DaemonEpoch` are `u64`; `ResumeToken` is
`[u8; 16]`.

## 4. Kinds and their bodies

Kind 0 is unused on every lane. A kind is never reused for another message.
The variant order in `src/msg.rs` is not part of the wire; this table is.
Caps: H = hello (4 KiB), L = large control (1 MiB), K = hook (1 MiB + 16 ×
4 KiB + 1 KiB = 1 115 136 bytes), P = paste (1 MiB + 64 = 1 048 640 bytes), C = control
(64 KiB), others in section 5.

### 4.1 Lane 0, control

| Kind | Message | Cap | Body fields (in order) |
|---|---|---|---|
| 0x01 | `ClientHello` | H | `magic: [u8; 8]` (the brand's `SESSION_PROTO_MAGIC`), `versions: [u16; 2]`, `app_version: String` (≤ 64), `client_kind: ClientKind`, `features: u64`, `conformance_rev: u32`, `saved_state_versions: Vec<u32>` (≤ 8), `max_frame: u32` (64 KiB to 1 MiB), `resume: bool` |
| 0x02 | `ServerHello` | H | `version: u16`, `app_version: String` (≤ 64), `daemon_epoch: u64`, `host_label: String` (≤ 255), `daemon_key_id: Option<[u8; 16]>`, `conformance_rev: u32`, `saved_state_version: u32`, `features: u64`, `max_frame: u32` (64 KiB to 1 MiB), `admin: bool`, `role_ceiling: Role`, `limits: LimitSummary` |
| 0x03 | `Refused` | C | `reason: RefuseReason`, `daemon_versions: [u16; 2]`, `message: String` (≤ 4096) |
| 0x04 | `Ping` | C | `nonce: u64` |
| 0x05 | `Pong` | C | `nonce: u64` |
| 0x06 | `Bye` | C | `reason: ByeReason` |
| 0x07 | `Error` | C | `code: ErrorCode`, `message: String` (≤ 4096), `about: ErrorAbout` |
| 0x08 | `Done` | C | (empty) |
| 0x10 | `ListSessions` | C | `dormant: bool` |
| 0x11 | `SessionList` | L | `sessions: Vec<SessionInfo>` |
| 0x12 | `NewSession` | C | `name: Option<String>` (≤ 64), `launch: Launch`, `size: Option<Area>`, `attach: Option<AttachParams>` |
| 0x13 | `Created` | C | `session: SessionId`, `name: String` (≤ 64) |
| 0x14 | `Attach` | C | `target: SessionTarget`, `params: AttachParams` |
| 0x15 | `Attached` | L | `session: SessionId`, `client_id: ClientId`, `layout: LayoutDoc`, `panes: Vec<PaneHeader>` (≤ 1024), `resumed: bool` |
| 0x16 | `Detach` | C | (empty) |
| 0x17 | `DetachClients` | C | `target: SessionTarget`, `all_but_me: bool` |
| 0x18 | `KillSession` | C | `target: SessionTarget` |
| 0x19 | `RenameSession` | C | `target: SessionTarget`, `name: String` (≤ 64) |
| 0x1A | `KillServer` | C | `confirm: bool` |
| 0x1B | `Resurrect` | C | `target: SessionTarget` |
| 0x1C | `KillIdleSession` | C | `target: SessionTarget` (ended only if idle and detached when handled; `Done`, or `Error{Invalid}` naming why it was kept) |
| 0x1D | `TreeRequest` | C | `dormant: bool` (include dormant sessions; feature `OVERVIEW`) |
| 0x1E | `SessionTree` | L | `sessions: Vec<TreeSession>`, `truncated: bool` (parts were left out to fit 1 MiB; feature `OVERVIEW`) |
| 0x20 | `Intent` | C | `id: u64`, `rev: u64`, `intent: Intent` |
| 0x21 | `IntentResult` | C | `id: u64`, `outcome: IntentOutcome` |
| 0x22 | `LayoutUpdate` | L | `doc: LayoutDoc` |
| 0x23 | `SessionSize` | C | `cols: u16`, `rows: u16`, `policy: SizePolicy` |
| 0x24 | `ClientArea` | C | `cols: u16`, `rows: u16`, `cell_px: (u16, u16)` |
| 0x25 | `Presence` | C | `Presence` |
| 0x26 | `ViewMode` | C | `ViewMode` (feature `INDEPENDENT_VIEW`) |
| 0x27 | `IndependentFocus` | C | `tab: TabId`, `pane: PaneId` (feature `INDEPENDENT_VIEW`) |
| 0x30 | `Subscribe` | C | `panes: Vec<PaneId>` (≤ 1024), `mode: SubscribeMode` (`Screens` needs `SCREEN_MODE`) |
| 0x31 | `Unsubscribe` | C | `panes: Vec<PaneId>` (≤ 1024) |
| 0x32 | `PaneMeta` | C | `pane: PaneId`, `meta: PaneMetaDoc` |
| 0x33 | `TrayPreview` | C | `pane: PaneId`, `lines: Vec<String>` (≤ 20 lines of ≤ 256 characters; feature `TRAY_PREVIEW`) |
| 0x34 | `Ack` | C | `pane: PaneId`, `instance: Instance`, `seq: u64` |
| 0x35 | `HistoryRequest` | C | `pane: PaneId`, `epoch: u64`, `before_row: u64`, `max_rows: u32` (≤ 2000) |
| 0x36 | `ResyncRequest` | C | `pane: PaneId` |
| 0x37 | `BlobRequest` | C | `hash: [u8; 32]` (feature `IMAGES`) |
| 0x38 | `PanePeek` | C | `call: u32`, `session: SessionId`, `pane: PaneId` (feature `OVERVIEW`) |
| 0x39 | `PanePeeked` | L | `call: u32`, `pane: PaneId`, `instance: Instance`, `cols: u16`, `rows: u16`, `container: Vec<u8>` (section 8, screen mode, no history rows; ≤ 983 040 bytes; feature `OVERVIEW`) |
| 0x40 | `ClipboardWrite` | L | `pane: PaneId`, `kind: ClipboardKind`, `data: Vec<u8>` (≤ 1 MiB) |
| 0x41 | `ClipboardRead` | C | `id: u64`, `pane: PaneId`, `kind: ClipboardKind` |
| 0x42 | `ClipboardAnswer` | L | `id: u64`, `data: Option<Vec<u8>>` (≤ 1 MiB) |
| 0x43 | `Notify` | C | `delivery: Notification` |
| 0x44 | `ConfirmRequest` | C | `ConfirmPrompt` |
| 0x45 | `ConfirmAnswer` | C | `id: u64`, `choice: ConfirmChoice` |
| 0x46 | `ListProfiles` | C | (empty) |
| 0x47 | `Profiles` | C | `profiles: Vec<ProfileInfo>` (≤ 256) |
| 0x48 | `EventsSubscribe` | C | `filter: Vec<String>` (≤ 64 of ≤ 256; feature `EVENTS`) |
| 0x49 | `EventNotice` | C | `json: String` (feature `EVENTS`) |
| 0x4A | `WatchRequest` | C | `WatchRequest` (feature `RELAY_WATCH`) |
| 0x4B | `WatchGranted` | C | `WatchGranted` (feature `RELAY_WATCH`) |
| 0x50 | `HookCall` | K | `plugin: String` (≤ 255), `args: Vec<String>` (≤ 16 of ≤ 4096), `payload: Vec<u8>` (≤ 1 MiB), `pane: Option<PaneId>` |
| 0x51 | `HookReply` | K | `reply: Option<Vec<u8>>` (≤ 1 MiB) |
| 0x52 | `IdentityRequest` | C | (empty) |
| 0x53 | `IdentityKey` | C | `key_id: [u8; 16]`, `public: Vec<u8>` (exactly 65) |
| 0x54 | `WatchInstall` | C | `granted: WatchGranted` |
| 0x55 | `Unwatch` | C | `handle: [u8; 16]` |
| 0x56 | `UnwatchHost` | C | `host_id: String` (≤ 64) |
| 0x57 | `RelayEnroll` | C | `url: String` (≤ 2048), `token: String` (≤ 1024) |
| 0x58 | `RelayStatus` | C | (empty) |
| 0x59 | `RelayStatusReply` | C | `RelayStatusReply` |
| 0x5A | `NotifyTest` | C | `channel: String` (≤ 64) |
| 0x5B | `SecretSet` | C | `name: String` (≤ 64), `value: Vec<u8>` (≤ 64 KiB) |
| 0x5C | `SecretDelete` | C | `name: String` (≤ 64) |
| 0x5D | `TmuxAdopt` | C | `target: Option<String>` (≤ 64) |
| 0x5E | `VerifyLog` | C | (empty) |
| 0x5F | `LogVerdict` | C | `LogVerdict` |
| 0x60 | `SetSizePolicy` | C | `target: SessionTarget`, `policy: SizePolicy` |
| 0x61 | `TmuxPane` | C | `pane: u32` (the tmux pane number of `TMUX_PANE`) |
| 0x62 | `TmuxPaneIs` | C | `session: Option<SessionId>`, `pane: Option<PaneId>` (both `None` or both set) |
| 0x63 | `ManageLayout` | C | `session: SessionId`, `op: ManageOp` (`AUTOMATION`) |
| 0x64 | `ManageDone` | C | `session: SessionId`, `tab: Option<TabId>`, `pane: Option<PaneId>`, `session_ended: bool` (`AUTOMATION`) |
| 0x65 | `TreeRequest2` | C | `dormant: bool` (`AUTOMATION`) |
| 0x66 | `SessionTree2` | L | `sessions: Vec<TreeSession2>`, `truncated: bool` (cut as `SessionTree`; `AUTOMATION`) |
| 0x67 | `PaneCapture2` | C | `call: u32`, `pane: PaneId`, `what: CaptureWhat2`, `max_rows: u16`, `max_bytes: u32`, `styled: bool` (`AUTOMATION`) |
| 0x68 | `PaneCaptured2` | L | `call: u32`, `pane: PaneId`, `instance: Instance`, `epoch: u64`, `first: u64`, `cursor_row: u64` (the row id of the cursor, as `PaneCaptured`'s `cursor.0`), `part: ScreenPart`, `truncated: bool`, `next: ReadCursor` (`AUTOMATION`) |
| 0x69 | `NewSession2` | C | `name: Option<String>` (≤ 64), `launch: Launch`, `size: Option<Area>`, `on_exit: Option<PaneOnExit>` (`AUTOMATION`) |
| 0x6A | `Created2` | C | `session: SessionId`, `name: String` (≤ 64), `tab: TabId`, `pane: PaneId` (`AUTOMATION`) |
| 0x6B | `ForgetDormant` | C | `target: SessionTarget` (`AUTOMATION`) |
| 0x6C | `ForgetDone` | C | `session: SessionId`, `name: String` (≤ 64) (`AUTOMATION`) |
| 0x6D | `PaneInput` | C | `call: u32`, `pane: PaneId`, `items: Vec<InputItem>` (1 to 256; text ≤ 65 504 bytes over all) (`AUTOMATION`) |
| 0x6E | `PaneInputDone` | C | `call: u32`, `written: u32`, `lossy: Vec<bool>` (one per item) (`AUTOMATION`) |
| 0x6F | `ClientEnv` | L | `vars: Vec<(String, String)>` (≤ 1024; a name 1 to 256 bytes without `=` or NUL, a value ≤ 32 768 bytes without NUL, ≤ 262 144 bytes of names and values together) (`CLIENT_ENV`) |

**The overview** (feature `OVERVIEW`, bit 18). `TreeRequest` is sent by a
client, attached or not, and answered `SessionTree`: the sessions the
connection may list (as `ListSessions`: a peer from another account gets
the sessions it was given only, never a dormant one or a tmux mirror), each
with its tabs, its panes in layout order and its parked panes (section 6).
When the answer would be over 1 MiB the daemon leaves out the dormant
sessions first, then every pane's folder and program name, then whole
sessions from the end, and sets `truncated`. `PanePeek` is sent by a
client, attached or not, and answered `PanePeeked` with the visible screens
of the pane as a snapshot container (section 8) in screen mode with no
history rows; image placements name their blobs, whose bytes are never
sent for a peek. A peek is not an attachment: it adds no client and no
roster entry. A session the connection may not see, a dormant session and
a pane outside the named session are answered `Error{NotFound}` about the
pane; a screen over 983 040 bytes `Error{Limit}`. The daemon answers at most
2 `TreeRequest` and 10 `PanePeek` a second on each connection, and
`Error{Limited}` beyond. A control connection may send neither. A kind
received from the wrong side is a protocol error.

**Programs that drive sessions** (feature `AUTOMATION`, bit 19). The
kinds 0x63 to 0x6E and 0x99 to 0x9D need the bit; a peer without it is
sent none and may send none. Each is a new kind rather than a change of an
older one, because field order is frozen. Who may send them:

| Request | Sent by | Answered with |
|---|---|---|
| `ManageLayout`, `NewSession2`, `ForgetDormant` | a management connection: never a peer from another account, never a control connection; the daemon checks the right to manage (an admin peer that may write) | `ManageDone`, `Created2`, `ForgetDone`, or `Error` with `Forbidden`, `NotFound`, `Invalid`, `Limit`, `Failed` or `Unsupported` |
| `TreeRequest2` | as `TreeRequest` | `SessionTree2` (the process id is `None` for a peer from another account) |
| `PaneCapture2` | as `PaneCapture` (a control attachment; `ScreenWithHistory` needs `read_history`) | `PaneCaptured2` or `CallError` |
| `PaneInput` | as `PaneSend` (a control attachment holding `write`; it counts against the same rate) | `PaneInputDone` or `CallError` |
| `ScreenWatch`, `ScreenAck`, `ScreenUnwatch` | as `PanePeek` (never a control connection) | `ScreenFrame`s until `ScreenGone` or `ScreenUnwatch`; a refusal is `Error` about the pane |

`ManageOp::ClosePane`, `CloseTab` and `CloseSession` carry `grace_ms` (≤ 300 000): after the
hang-up, what is left in the pane's process groups is ended when the time is up (0: hang-up
only). `ScreenPart.history` holds rows of the primary screen's scrollback above the screen,
newest last, and is empty while the alternate screen is shown; a watch sends history in a
pane's first frame only. A frame's `changed` is `None` for the whole screen; it names the rows a
frame holds only for a screen over the caps of a part, which then holds the top rows that
fit, without colours. At most 2 frames of a pane are unacknowledged at a time; a newer one replaces
the frame waiting behind them. A daemon that has the bit but not yet a request's handler
answers `Error{Unsupported}`.

**A window as a session** (feature `CLIENT_ENV`, bit 20). The kinds
0x6F, 0x9E, 0x9F and 0xB7 need the bit; a peer without it is sent none and
may send none. A peer from another account is never granted it.
`ClientEnv` carries the window's whole environment for the panes the
connection asks for from then on (its `NewSession`, `NewSession2` and
`NewSessionLayout`, and the new panes of its intents and of its
`ManageLayout`); it replaces what the connection sent before and goes
with the connection. The daemon takes it only from a local connection of
its own account that may manage (no paired device, no SSH bridge, no
relay or dialled connection, no control connection, no read-only
attachment) and answers `Done`; it refuses it with `Error{Forbidden}`
from any other peer and always when it runs as root. The daemon's own
socket variable, the session and pane variables, every `GSK_*`,
`GDK_DISABLE` and `GDK_DEBUG` are never taken from it. `NewSessionLayout`
starts a session with every tab and split of a layout document at once,
without attaching; the document's ids are the client's own and the
daemon gives every tab and pane a new one, and `SessionBuilt` lists them
in the order of the document's `tabs` and `panes`. `BreakTab` moves a tab
of the session the client is attached to into a new session; its panes
keep running and keep their ids, the old session's clients see the tab go,
and the old session ends when it was its last tab. With `free_name`, a
taken name is replaced by the next free one (`name-2`, `name-3`, …).

**A restored window as a session** (feature `PRELUDE`, bit 22). The kind
0xB9 needs the bit; a peer without it is sent none and may send none, and
a peer from another account is never granted it. `NewSessionLayout2` is
`NewSessionLayout` with one more list: `preludes[i]` is what the pane of
`launches[i]` shows above its first prompt (a restored window's kept text
and its lines about a program not started again or a folder that is
gone), parsed before the pane's program writes, so every client that
attaches sees the same rows. The daemon writes only text, carriage
returns, line feeds and colour sequences (`ESC [` digits, `;` and `:`,
then `m`) of it, never another control character or sequence. The
preludes hold at most 786 432 bytes together; a window cuts each pane's
oldest rows to fit. An older daemon without the bit is sent
`NewSessionLayout` as before, without the preludes.

**Bring here** (feature `MOVE_IN`, bit 29). The kinds 0xBA to 0xBD need
the bit; a peer without it is sent none and may send none, and a peer from
another account is never granted it. `MoveIn` moves a whole session, one
tab or one pane (shown or parked) of the daemon into another session of the
same daemon: the session the asking connection is attached to
(`MoveInto::Attached`), or a named one for a connection that is not
attached (`MoveInto::Session`, the command line's management connection).
`BreakPane` moves one pane of the session the asking client is attached to
into a new session of its own, with one tab. Nothing is ended: the panes
keep their programs, ids, instances and scrollback, and their size follows
the target's size policy. Both are answered `MovedIn` with the request's
`call`: `Done` (the target session, its name, the tabs and panes that
moved, and whether the source session went away), `NeedsConfirm` (nothing
was moved; the sentence says why the person's word is needed, and the same
request with `confirmed` set does it) or `Refused` (nothing was moved). A
move is all or nothing. A source session that a move empties goes away:
its clients that negotiated the bit get `SessionMerged` and then `Bye` with
`SessionEnded`; an older client gets the `Bye` only and reads it as the
session's end, while every program goes on running in the target.

**Who shows a session** (feature `SHOWN`, bit 30). The kinds 0xC2 to 0xC6
need the bit; a peer without it is sent none and may send none. Unlike the
roster it is offered on every system. A client that shows a session says
which process (a random tag chosen once per process) and which window it is
with `ClientPlace` after `Attached`. The daemon sends `SessionShown` right
after every `SessionTree`: every view of every session the connection may
list. A view of a peer from another account never carries its process, its
window or a raise, for any reader (a list that says otherwise is
malformed), and a reader that is such a peer gets every view that way.
`RaiseView` asks the daemon to pass `RaiseAsked` to another client so that
it brings its window to the front, with the activation token the asking
window got from its desktop (1 to 256 bytes of printable ASCII, passed on
unchanged); it is answered `RaiseDone`, whose `sent` says only that the
request went out: whether the window comes forward is the desktop's to
decide.

**Figures of the session's machine** (feature `HOST_STATS`, bit 31). The
kinds 0xC7 to 0xC9 need the bit; a peer without it is sent none and may
send none. `StatsSubscribe` replaces the connection's subscription; the
daemon samples while somebody subscribes, at the period asked (clamped to
1 to 60 seconds, never refused), sends the first `HostStats` at once and
then one each period, until `StatsUnsubscribe` or the connection's end.
Figures that were not asked for, that the system lacks (the load average on
Windows) or that could not be read are `None`. A subscription names
commands by name only, never a command line: the daemon runs a command only
when its own machine's configuration defines that name, and sends the
first line of its last output without control or bidirectional formatting
characters, at most 256 bytes. A peer from another account is sent no
disk and no command.

**Whether the daemon could read its config file** (feature
`CONFIG_STATE`, bit 32). The kinds 0xCA and 0xCB need the bit; a peer
without it is sent none and may send none. The `ServerHello` cannot carry
this (a struct never changes within a major version), so a client asks with
`ConfigWatch` after the hello, attached or not, and is answered
`ConfigState` at once. From then on the daemon sends that connection
`ConfigState` again whenever the state changes: a reload of the file it
could not use (the file does not parse, or a daemon running as root refused
a setting in it) sets a problem, and the next reload it uses clears it.
While a problem is set the daemon keeps the settings it had. A daemon whose
file could not be read when it started runs with the defaults and says so
in the same way. A peer from another account is never granted the bit.

**Panes connected with ssh** (feature `REMOTE_MARKS`, bit 33). The kinds
0xCC and 0xCD need the bit; a peer without it is sent none and may send
none.
`IntentSsh` is a layout intent that opens a pane (`NewTab` or `Split`; any
other intent in it is a protocol error) whose program the daemon builds
itself from `remote`: `ssh -- <alias>`, or with command marks asked for
`ssh -t -- <alias> <command>` with the daemon's own copy of that command,
and from a WSL distribution `wsl.exe -d <distro> --exec ssh …`. The
client never sends a program or its arguments for it; the intent's own
`argv` is not used. The daemon checks the alias and the distribution name
by their rules and cleans `target`, `jump` and `group` (control and hidden
format characters removed, cut to their caps); a fact it refuses is
answered `IntentResult` with `Failed`. With `[shell_integration] enabled =
false` in the daemon's configuration the pane connects without marks. The
daemon keeps the facts with the pane (over a live upgrade too) and fills
the commands' and its plugin host's facts from them, never from the
pane's output. Answered `IntentResult`, as `Intent`. A peer from another
account is never granted the bit.

`RemoteSpawn`: `alias: String` (1 to 255), `wsl_distro: Option<String>`
(≤ 64), `marks: SshMarks`, `target: Option<String>` (≤ 300), `jump:
Option<String>` (≤ 300), `group: Option<String>` (≤ 64), `source: String`
(the plugin id, 1 to 64); no NUL in any of them. `SshMarks`: 0 `Plain`,
1 `Posix`, 2 `PowerShell`.

`LayoutRemotes` names the connections of the panes of the
`NewSessionLayout` or `NewSessionLayout2` the same connection sends next:
`(i, remote)` for `launches[i]` (at most 1040 entries, each index below
1040). The daemon starts each such pane as that connection, always
without command marks (a pane started from saved state never sends them),
and keeps its facts; an entry it refuses, or one past the launches, leaves
that pane to its launch. It is not answered; any other request of the
connection before the layout drops it.

**Phase 6 kinds** (`docs/specs/supporter-services.md` 6.4; additive, each
behind its feature bit of section 10; no version-1 struct changes). Keys
are 65-byte SEC1 points, signatures 64 bytes `r ‖ s` and tickets 106 bytes
(supporter-services 8.4), each refused at any other length; names ≤ 64,
URLs ≤ 2048, addresses and endpoints ≤ 255. Free control kinds, never to be
reused by accident: 0xBE to 0xBF, 0xCE to 0xCF,
0xD8 to 0xDF, 0xFA to 0xFF.
The kinds 0x8D to 0x8F, 0xA7 to 0xAA and 0xB0 to 0xB1 were added at the J2
integration pass (pairing through the local daemon, the sync commands and
the daemon key rotation trigger); their numbers are as final as the rest.
The kinds 0x97 to 0x98, 0xAE to 0xAF, 0xB3 to 0xB4 (mobile spec 18.2) and
0xC0 to 0xC1 were added after
Phase 6 (the paired-daemon list, the device's own key rotation, the
broker link's status and the join wrap for another host's invitation).
The kinds 0xB5 (`DeviceLeave`, mobile spec 18.2) and 0xB6 (`NotifyEpochAck`,
supporter-services 10.2 as amended in Phase 7; sent only on a connection
granted `EPOCH_ACK`, bit 14) were added in Phase 7.
The kinds 0xD0 to 0xD2 (`WhereAmI` and its answers `Here` and `Nowhere`)
came with window hand-over and need `PROMOTE` (bit 15) or, without
hand-over, `WHERE_AM_I` (bit 26), either of which allows all three. They are not Phase 6
kinds; they are listed here because they follow the same rules: additive,
behind a feature bit, refused by the decoder without it.
The kinds 0xE0 to 0xE2 (`CommandsRequest` and its answers `CommandsReply`
and `CallError`) came with command records and need `COMMANDS` (bit 16).
The kinds 0xE3 to 0xEF and 0xF3 to 0xF9 are the control calls and the
tokens, and need `CONTROL` (bit 17); `CallError` answers them too, so the
decoder takes it when either of the two bits was negotiated. They follow
the same rules. Every call carries a number chosen by the caller (`call`)
and its answer repeats it. The numbers 0xF0 to 0xF2 are not used (an
unknown kind, as any other), and 0xFA to 0xFF are kept for the control
calls; until they are given a kind they are unknown kinds.
The kinds 0xD4 and 0xD5 (`SharingStatusRequest` and its answer
`SharingStatus`) belong to sharing with other accounts of the same machine
and need `SHARING` (bit 24). The kind 0xD6 (`SharingStatus2`) is the same
answer with each account named by the system's own identifier, a uid or a
Windows security identifier, and needs `SHARING` and `ACCOUNT_IDS` (bit
27): the daemon answers `SharingStatusRequest` with it, in place of
`SharingStatus`, on a connection that negotiated both bits. The kind 0xD7
(`SharingStatus3`) adds the digest of the list the daemon applied last and
needs `SHARING`, `ACCOUNT_IDS` and `SHARE_APPLIED` (bit 28): the daemon
answers with it, in place of `SharingStatus2`, on a connection that
negotiated all three, so that a command that wrote the list can tell when
the daemon has taken it. The kind 0xD3
(`Roster`) tells every client of a session who is attached to it and needs
`ROSTER` (bit 25). 0xD8 to 0xDF are kept for sharing; until a kind is given
one of them it is unknown.

| Kind | Message | Cap | Body fields (in order) |
|---|---|---|---|
| 0x70 | `PairRequest` | C | `inv_id: [u8; 16]`, `name: String` (≤ 64), `platform: Platform`, `install_id: [u8; 16]`, `proof: [u8; 32]` (`DEVICES`) |
| 0x71 | `Paired` | C | `role: DeviceRole`, `daemon_name: String` (≤ 255), `notify_epoch: u32`, `ticket: Option<Vec<u8>>` (106) (`DEVICES`) |
| 0x72 | `InviteCreate` | C | `role: DeviceRole`, `ttl_s: u32` (30 to 600), `via: InviteVia`, `join: bool` (`DEVICES`) |
| 0x73 | `Invitation` | C | `inv_id: [u8; 16]`, `secret: [u8; 32]`, `expires_ms: u64`, `endpoints: Vec<String>` (≤ 4 of ≤ 255), `broker: Option<BrokerRoute>`, `uri: String` (≤ 1024; the pairing URI of supporter-services 7.2 without `j`) (`DEVICES`) |
| 0x74 | `InviteCancel` | C | `inv_id: [u8; 16]` (`DEVICES`) |
| 0x75 | `DeviceAdd` | C | `public: Vec<u8>` (65), `name: String` (≤ 64), `platform: Platform`, `role: DeviceRole` (`DEVICES`) |
| 0x76 | `DeviceProof` | C | `purpose: ProofPurpose` (`DEVICES`) |
| 0x77 | `Proof` | C | `device_key: Vec<u8>` (65), `sig: Vec<u8>` (64) (`DEVICES`) |
| 0x78 | `DevicesList` | C | — (`DEVICES`) |
| 0x79 | `Devices` | C | `devices: Vec<DeviceInfo>` (≤ 64) (`DEVICES`) |
| 0x7A | `DeviceSet` | C | `key_id: [u8; 16]`, `name: Option<String>` (≤ 64), `role: Option<DeviceRole>`, `expires_ms: Option<Option<u64>>` (`Some(None)` removes the expiry) (`DEVICES`) |
| 0x7B | `DeviceRevoke` | C | `key_id: [u8; 16]` (`DEVICES`) |
| 0x7C | `EnrollNonce` | C | — (`DEVICES`) |
| 0x7D | `Nonce` | C | `nonce: [u8; 32]` (`DEVICES`) |
| 0x7E | `EnrollOverSsh` | C | `public: Vec<u8>` (65), `name: String` (≤ 64), `platform: Platform`, `install_id: [u8; 16]`, `sig: Vec<u8>` (64) (`DEVICES`) |
| 0x7F | `RotateDeviceKey` | C | `new_public: Vec<u8>` (65), `sig_new: Vec<u8>` (64) (`DEVICES`) |
| 0x80 | `DaemonRotation` | C | `next_public: Vec<u8>` (65), `sig_old: Vec<u8>` (64), `sig_next: Vec<u8>` (64) (`DEVICES`) |
| 0x81 | `RotationAck` | C | `next_key_id: [u8; 16]` (`DEVICES`) |
| 0x82 | `WatchPaired` | C | `push: bool` (`DEVICES`) |
| 0x83 | `WatchPairedGranted` | C | `handle: [u8; 16]`, `relay_url: String` (≤ 2048), `host_id: String` (≤ 64), `deadline_s: u32`, `epoch: u32` (`DEVICES`) |
| 0x84 | `PushTarget` | C | `push_id: [u8; 16]`, `relay_url: String` (≤ 2048), `enabled: bool` (`DEVICES`) |
| 0x85 | `NotifyEpoch` | C | `epoch: u32` (`DEVICES`) |
| 0x86 | `TicketRenew` | C | — (`DEVICES`) |
| 0x87 | `TicketIssued` | C | `ticket: Vec<u8>` (106), `broker_url: String` (≤ 2048) (`DEVICES`) |
| 0x88 | `IdentityRequest2` | C | `which: IdentityWhich`; answered with `IdentityKey` (`DEVICES`) |
| 0x89 | `Dial` | C | `target: DialTarget` (`DEVICES`) |
| 0x8A | `Dialed` | C | `daemon_key_id: [u8; 16]` (`DEVICES`) |
| 0x8B | `DaemonInfo` | C | — (`DEVICES`) |
| 0x8C | `DaemonInfoReply` | C | `app_version: String` (≤ 64), `daemon_key_id: Option<[u8; 16]>`, `install_id: [u8; 16]`, `listen: Option<String>` (≤ 255), `broker: Option<BrokerState>`, `counters: Option<DaemonCounters>` (`DEVICES`) |
| 0x8D | `PairVia` | C | `target: PairTarget`, `name: String` (≤ 64), `platform: Platform`, `expect_key_id: Option<[u8; 16]>` (`DEVICES`) |
| 0x8E | `PairedVia` | C | `daemon_key_id: [u8; 16]`, `daemon_name: String` (≤ 255), `role: DeviceRole` (`DEVICES`) |
| 0x8F | `PairViaCheck` | C | `daemon_key_id: [u8; 16]` (`DEVICES`) |
| 0x90 | `ServiceSet` | C | `service: ServiceKind`, `url: String` (≤ 2048) (`SERVICES`) |
| 0x91 | `ServiceClear` | C | `service: ServiceKind` (`SERVICES`) |
| 0x92 | `ServiceStatus` | C | `service: ServiceKind` (`SERVICES`) |
| 0x93 | `ServiceStatusReply` | C | `url_redacted: String` (≤ 2048), `grant_exp_ms: Option<u64>`, `state: ServiceState`, `reason: Option<String>` (≤ 256) (`SERVICES`) |
| 0x94 | `GrantDeposit` | C | `service: ServiceKind`, `grant: String` (≤ 2048) (`SERVICES`) |
| 0x95 | `GrantNeeds` | C | — (`SERVICES`) |
| 0x96 | `GrantNeedsReply` | C | `install_id: [u8; 16]`, `daemon_key: Vec<u8>` (65), `platform: Platform`, `wanted: Vec<ServiceKind>` (≤ 3) (`SERVICES`) |
| 0x97 | `BrokerLinkStatus` | C | — (`SERVICES`) |
| 0x98 | `BrokerLinkStatusReply` | C | `state: BrokerState`, `limits: Vec<NamedLimit>` (≤ 64; `NamedLimit` = `name: String` (≤ 64), `value: u64`), `last_refusal: Option<(String, Option<String>)>` (reason ≤ 256, limit name ≤ 64), `error: Option<String>` (≤ 256) (`SERVICES`) |
| 0x99 | `ScreenWatch` | C | `watch: u32`, `panes: Vec<WatchTarget>` (1 to 256), `styled: bool`, `history: u16` (≤ 2000), `interval_ms: u32` (0: 100; else 50 to 60 000) (`AUTOMATION`) |
| 0x9A | `ScreenAck` | C | `watch: u32`, `pane: PaneId`, `seq: u64` (`AUTOMATION`) |
| 0x9B | `ScreenFrame` | L | `watch: u32`, `session: SessionId`, `pane: PaneId`, `instance: Instance`, `seq: u64`, `changed: Option<Vec<u16>>` (≤ 4096), `part: ScreenPart` (`AUTOMATION`) |
| 0x9C | `ScreenGone` | C | `watch: u32`, `session: SessionId`, `pane: PaneId`, `reason: ScreenEnd` (`AUTOMATION`) |
| 0x9D | `ScreenUnwatch` | C | `watch: u32`, `panes: Vec<PaneId>` (≤ 4096; empty: every pane of the watch) (`AUTOMATION`) |
| 0x9E | `NewSessionLayout` | L | `layout: LayoutDoc`, `name: Option<String>` (≤ 64), `free_name: bool`, `launches: Vec<Launch>` (≤ 1040; one per `layout.panes`) (`CLIENT_ENV`) |
| 0x9F | `SessionBuilt` | C | `session: SessionId`, `name: String` (≤ 64), `tabs: Vec<TabId>` (≤ 512), `panes: Vec<PaneId>` (≤ 1040) (`CLIENT_ENV`) |
| 0xA0 | `JoinDeposit` | C | `inv_id: [u8; 16]`, `wrap: Vec<u8>` (≤ 256) (`SYNC`) |
| 0xA1 | `SyncStatus` | C | — (`SYNC`) |
| 0xA2 | `SyncStatusReply` | C | `SyncStatusInfo` (`SYNC`) |
| 0xA3 | `JoinFetch` | C | `inv_id: [u8; 16]` (`SYNC`) |
| 0xA4 | `JoinWrap` | C | `wrap: Vec<u8>` (≤ 256) (`SYNC`) |
| 0xA5 | `ManagedApply` | L | `doc: String` (≤ 1 MiB) (`SYNC`) |
| 0xA6 | `ManagedApplied` | C | `missing_secrets: Vec<String>` (≤ 64 of ≤ 64) (`SYNC`) |
| 0xA7 | `SyncNow` | C | — (`SYNC`) |
| 0xA8 | `SyncRotate` | C | — (`SYNC`) |
| 0xA9 | `SyncRecovery` | C | — (`SYNC`) |
| 0xAA | `RecoveryCode` | C | `recovery_code: String` (≤ 128; a secret) (`SYNC`) |
| 0xAB | `SyncInvite` | C | — (`SYNC`) |
| 0xAC | `SyncInviteUri` | C | `uri: String` (≤ 1024; a secret) (`SYNC`) |
| 0xAD | `SyncJoin` | C | `uri: String` (≤ 1024; a secret) (`SYNC`) |
| 0xAE | `JoinMint` | C | `inv_id: [u8; 16]` (`SYNC`) |
| 0xAF | `JoinMinted` | C | `secret: Vec<u8>` (32; a secret), `wrap: Vec<u8>` (≤ 256; a secret) (`SYNC`) |
| 0xB0 | `RotateDaemonKey` | C | `step: RotationStep` (`DEVICES`) |
| 0xB1 | `DaemonKeyRotation` | C | `current_key_id: [u8; 16]`, `next_key_id: Option<[u8; 16]>`, `announced_ms: Option<u64>`, `acked: u32`, `devices: u32`, `due: bool` (`DEVICES`) |
| 0xB2 | `RotateRoute` | C | — (`DEVICES`) |
| 0xB3 | `KnownDaemons` | C | — (`DEVICES`) |
| 0xB4 | `KnownDaemonsReply` | L | `daemons: Vec<KnownDaemonInfo>` (≤ 256; `KnownDaemonInfo` = `key_id: [u8; 16]`, `name: String` (≤ 255), `endpoints: Vec<String>` (≤ 4 of ≤ 255), `broker_url: Option<String>` (≤ 2048, no credential), `role: DeviceRole`, `notify_epoch: u32`, `rotating: bool`, `key_changed: bool`, `ticket_exp_ms: Option<u64>`; mobile spec 18.2) (`DEVICES`) |
| 0xB5 | `DeviceLeave` | C | — (Phase 7, mobile spec 18.2) (`DEVICES`) |
| 0xB6 | `NotifyEpochAck` | C | `epoch: u32` (Phase 7; sent only when `EPOCH_ACK` was granted) (`DEVICES`) |
| 0xB7 | `BreakTab` | C | `tab: TabId`, `name: Option<String>` (≤ 64), `free_name: bool` (`CLIENT_ENV`) |
| 0xB8 | `PanePaste` | P | `call: u32`, `pane: PaneId`, `text: String` (1 to 1 048 576 bytes) (`PASTE`) |
| 0xB9 | `NewSessionLayout2` | L | `layout: LayoutDoc`, `name: Option<String>` (≤ 64), `free_name: bool`, `launches: Vec<Launch>` (≤ 1040; one per `layout.panes`), `preludes: Vec<Vec<u8>>` (≤ 1040; one per launch; ≤ 786 432 bytes together) (`PRELUDE`) |
| 0xBA | `MoveIn` | C | `call: u32`, `into: MoveInto`, `what: MoveWhat`, `select: bool` (what moved becomes the target's active tab and focused pane), `confirmed: bool` (the person agreed to what a `NeedsConfirm` asked) (`MOVE_IN`) |
| 0xBB | `MovedIn` | C | `call: u32` (the request's), `outcome: MoveOutcome` (`MOVE_IN`) |
| 0xBC | `SessionMerged` | C | `session: SessionId` (the session that went away), `into: SessionId`, `into_name: String` (≤ 64) (`MOVE_IN`) |
| 0xBD | `BreakPane` | C | `call: u32`, `pane: PaneId`, `name: Option<String>` (≤ 64), `free_name: bool` (`MOVE_IN`) |
| 0xC0 | `RotateOwnKey` | C | `finish: bool` (`DEVICES`) |
| 0xC1 | `OwnKeyRotation` | C | `current_key_id: [u8; 16]`, `next_key_id: Option<[u8; 16]>`, `results: Vec<OwnKeyResult>` (≤ 256; `OwnKeyResult` = `daemon_key_id: [u8; 16]`, `name: String` (≤ 255), `outcome: OwnKeyOutcome`), `finished: bool` (`DEVICES`) |
| 0xC2 | `ClientPlace` | C | `process: [u8; 16]` (a random tag the client process chose for its life), `window: u64` (the window's number in that process), `raise: bool` (it can bring that window to the front when asked) (`SHOWN`) |
| 0xC3 | `SessionShown` | C | `sessions: Vec<ShownSession>` (≤ 1024, with ≤ 320 views together) (`SHOWN`) |
| 0xC4 | `RaiseView` | C | `call: u32`, `session: SessionId`, `client: ClientId` (whose window should come forward), `token: Option<String>` (1 to 256 bytes of printable ASCII), `focus: Option<(TabId, PaneId)>` (`SHOWN`) |
| 0xC5 | `RaiseDone` | C | `call: u32` (the request's), `sent: bool` (`RaiseAsked` went to the client) (`SHOWN`) |
| 0xC6 | `RaiseAsked` | C | `session: SessionId`, `token: Option<String>` (as `RaiseView`'s), `focus: Option<(TabId, PaneId)>` (`SHOWN`) |
| 0xC7 | `StatsSubscribe` | C | `every_ms: u32` (clamped to 1000 to 60 000), `what: u32` (figure bits; others ignored), `disks: Vec<String>` (≤ 4, each 1 to 4096 bytes without NUL), `commands: Vec<String>` (≤ 8 names, each 1 to 32 of `A-Z a-z 0-9 _ -`) (`HOST_STATS`) |
| 0xC8 | `StatsUnsubscribe` | C | — (`HOST_STATS`) |
| 0xC9 | `HostStats` | C | `HostSample` (`HOST_STATS`) |
| 0xCA | `ConfigWatch` | C | — (`CONFIG_STATE`) |
| 0xCB | `ConfigState` | C | `problem: Option<String>` (≤ 4096; `None`: the daemon runs with what its config file says; otherwise one sentence for a person) (`CONFIG_STATE`) |
| 0xCC | `IntentSsh` | C | `id: u64`, `rev: u64`, `intent: Intent` (`NewTab` or `Split`), `remote: RemoteSpawn` (`REMOTE_MARKS`) |
| 0xCD | `LayoutRemotes` | L | `remotes: Vec<(u32, RemoteSpawn)>` (≤ 1040; each index < 1040) (`REMOTE_MARKS`) |
| 0xD0 | `WhereAmI` | C | — (the daemon reads the asking process from the local connection, never from the message) (`PROMOTE`) |
| 0xD1 | `Here` | C | `session: SessionId`, `pane: PaneId` (`PROMOTE`) |
| 0xD2 | `Nowhere` | C | — (`PROMOTE`) |
| 0xD3 | `Roster` | C | `session: SessionId`, `entries: Vec<RosterEntry>` (≤ 24; every attachment of the session, the receiver's own included; the whole body stays under 4096 bytes) (`ROSTER`) |
| 0xD4 | `SharingStatusRequest` | C | — (`SHARING`) |
| 0xD5 | `SharingStatus` | C | `socket: ShareSocket`, `accounts: Vec<ShareAccount>` (≤ 32; the accounts the daemon admits now) (`SHARING`) |
| 0xD6 | `SharingStatus2` | C | `socket: ShareSocket`, `accounts: Vec<ShareAccountById>` (≤ 32; the accounts the daemon admits now, root first while it is connected) (`SHARING`, `ACCOUNT_IDS`) |
| 0xD7 | `SharingStatus3` | C | `socket: ShareSocket`, `accounts: Vec<ShareAccountById>` (≤ 32; as `SharingStatus2`), `applied: Option<[u8; 32]>` (SHA-256 of the list the daemon applied last, every entry's account, role and sessions; `None` until it has applied one since it started) (`SHARING`, `ACCOUNT_IDS`, `SHARE_APPLIED`) |
| 0xE0 | `CommandsRequest` | C | `call: u32`, `pane: PaneId`, `after: u64` (only records with a larger id; 0 for all), `max: u16` (1 to 128; another value is answered `CallError`, it does not close) (`COMMANDS`) |
| 0xE1 | `CommandsReply` | L | `call: u32`, `pane: PaneId`, `instance: Instance`, `marks: MarkLevel`, `at_prompt: bool`, `running: Option<u64>`, `oldest: u64`, `newest: u64` (both 0 when the pane keeps no record), `records: Vec<CommandRec>` (≤ 128, oldest first; `command` and `cwd` ≤ 4096 bytes each and ≤ 65 536 bytes over the whole reply) (`COMMANDS`) |
| 0xE2 | `CallError` | C | `call: u32`, `name: Refusal`, `message: String` (≤ 256) (`COMMANDS`) |
| 0xE3 | `CallCancel` | C | `call: u32` (`CONTROL`) |
| 0xE4 | `ControlOpen` | C | `session: SessionTarget`, `token: Option<[u8; 32]>`, `want: Rights` (the rights asked for; it can only lower what the daemon would grant), `label: String` (≤ 64; what the caller calls itself) (`CONTROL`) |
| 0xE5 | `ControlOpened` | L | `control: u64`, `session: SessionId`, `name: String` (≤ 64), `rights: Rights` (what was granted), `layout: LayoutDoc` (`CONTROL`) |
| 0xE6 | `PaneSend` | C | `call: u32`, `pane: PaneId`, `mode: SendMode`, `bytes: Vec<u8>` (≤ 65 504, so that the whole body fits the cap) (`CONTROL`) |
| 0xE7 | `PaneSent` | C | `call: u32`, `written: u32` (bytes handed to the pane's program, after the paste filter and with the bracket sequences when they were added) (`CONTROL`) |
| 0xE8 | `PaneCapture` | C | `call: u32`, `pane: PaneId`, `what: CaptureWhat`, `max_rows: u16`, `max_bytes: u32` (each can only lower the daemon's limit; 0 asks for the limit itself) (`CONTROL`) |
| 0xE9 | `PaneCaptured` | L | `call: u32`, `pane: PaneId`, `instance: Instance`, `epoch: u64`, `first: u64` (the row id of the first row returned), `rows: Vec<RowText>` (≤ 2000 rows and ≤ 983 040 bytes of text over all of them), `cursor: (u64, u16)` (row id and column), `size: (u16, u16)` (columns and rows), `alt_screen: bool` (the pane shows its alternate screen now), `truncated: bool` (rows were left out to fit a limit), `next: ReadCursor` (`CONTROL`) |
| 0xEA | `PaneRead` | C | `call: u32`, `pane: PaneId`, `cursor: Option<ReadCursor>` (where the last answer ended), `start: ReadStart` (used only without a cursor), `max_rows: u16`, `max_bytes: u32` (each can only lower the daemon's limit; 0 asks for the limit itself), `wait_ms: u32` (0 answers at once; more than 30 000 is lowered to 30 000) (`CONTROL`) |
| 0xEB | `PaneRows` | L | `call: u32`, `pane: PaneId`, `gap: Option<Gap>`, `rows: Vec<RowText>` (finished rows only, oldest first; ≤ 2000 rows and ≤ 983 040 bytes of text), `tail: Option<String>` (≤ 16 384; the row the cursor is on, sent again in every answer until it is finished), `cursor: ReadCursor` (where the next read goes on), `alt_screen: bool`, `exited: bool`, `timed_out: bool` (`CONTROL`) |
| 0xEC | `PaneWait` | C | `call: u32`, `pane: PaneId`, `until: Vec<WaitFor>` (1 to 4; the first one met ends the wait; another count is answered `CallError`, it does not close), `timeout_ms: u32` (0 looks once; more than 600 000 is lowered to 600 000) (`CONTROL`) |
| 0xED | `PaneWaited` | C | `call: u32`, `met: Option<u8>` (the index in `until` of what was met; `None` when the time ran out), `result: WaitResult`, `cursor: ReadCursor` (at the end now, to go on reading from) (`CONTROL`) |
| 0xEE | `PaneRun` | C | `call: u32`, `pane: PaneId`, `command: String` (one line, 1 to 4096 bytes; another length, a line of blanks only or a control character other than a tab is answered `CallError`, it does not close), `timeout_ms: u32` (0 answers once the command started; more than 600 000 is lowered to 600 000), `max_output: u32` (0 for no output, `u32::MAX` for 65 536 bytes, at most 983 040) (`CONTROL`) |
| 0xEF | `PaneRan` | L | `call: u32`, `record: u64` (the command record the start opened), `finished: bool` (the shell reported the end), `still_running: bool` (the time ran out first; the command was not stopped), `end: Option<CommandState>`, `exit_code: Option<i32>`, `duration_ms: Option<u64>`, `confirmed: bool`, `matched: bool` (the command line the screen showed, blanks at both ends removed, is the one sent), `output: String` (≤ 983 040; when cut, its end is kept), `output_truncated: bool`, `output_partial: Option<OutputPartial>` (`CONTROL`) |
| 0xF3 | `ControlNotice` | C | `session: SessionId`, `controls: Vec<ControlInfo>` (≤ 32; the whole list each time) (`CONTROL`) |
| 0xF4 | `ControlKick` | C | `control: u64` (`CONTROL`) |
| 0xF5 | `TokenMint` | C | `name: String` (≤ 64; the daemon refuses anything but 1 to 64 of `A-Z a-z 0-9 . _ -`), `rights: Rights`, `session: Option<String>` (≤ 64; the one session the token opens, by name; `None` for any), `life_s: u32` (0 for 24 hours; more than 90 days is refused) (`CONTROL`) |
| 0xF6 | `TokenMinted` | C | `name: String` (≤ 64), `token: [u8; 32]` (the token; the only message that ever carries it), `expires_ms: u64` (wall clock) (`CONTROL`) |
| 0xF7 | `TokenList` | C | — (`CONTROL`) |
| 0xF8 | `TokenListed` | L | `tokens: Vec<TokenInfo>` (≤ 64, by name) (`CONTROL`) |
| 0xF9 | `TokenRevoke` | C | `name: String` (≤ 64) (`CONTROL`) |

`ManagedApply` is a large control kind: its whole body, the document's
length varint included, is at most 1 MiB, so the longest document that
travels is 1 048 573 bytes (1 MiB − 3), as for `ClipboardWrite`. The field
cap of 1 MiB is what `check_message` applies to a document built locally.

The codec checks the fields' shapes and caps and the feature bit only. Who
may send each kind and what answers it (supporter-services 6.4, 6.6; the
daemon enforces it from `PeerInfo`, the codec is direction-blind):

| Kind | Sent by | Answered with |
|---|---|---|
| `PairRequest` | an unpaired TLS or broker peer (the only kind it may send after its hello, within 10 s) | `Paired` or `Error` (and close) |
| `Paired` | daemon | — |
| `InviteCreate` | admin | `Invitation` or `Error` |
| `Invitation` | daemon | — |
| `InviteCancel` | admin | `Done` |
| `JoinDeposit` | admin | `Done` |
| `DeviceAdd` | admin | `Done` |
| `DeviceProof` | a local admin peer only | `Proof` |
| `Proof` | daemon | — |
| `DevicesList` | any peer (non-admins get their own entry only) | `Devices` |
| `Devices` | daemon | — |
| `DeviceSet`, `DeviceRevoke` | admin | `Done` (`DeviceRevoke` after the closes of supporter-services 4.4) |
| `EnrollNonce` | a local or SSH peer | `Nonce` |
| `Nonce` | daemon | — |
| `EnrollOverSsh` | a local or SSH peer | `Paired` |
| `RotateDeviceKey` | a paired device, for its own key | `Done` |
| `DaemonRotation` | daemon, unprompted | `RotationAck` from the client |
| `RotationAck` | client | — |
| `WatchPaired` | a paired device, for itself | `WatchPairedGranted` |
| `WatchPairedGranted` | daemon | — |
| `PushTarget` | a paired device, for itself | `Done` |
| `NotifyEpoch` | daemon, unprompted | — |
| `TicketRenew` | a paired device, for itself | `TicketIssued`, or `Error{Unsupported}` without a broker registration |
| `TicketIssued` | daemon | — |
| `IdentityRequest2` | admin | `IdentityKey` (0x53) |
| `Dial` | a local peer only | `Dialed` (then the connection is a byte splice) or `Error` |
| `Dialed` | daemon | — |
| `DaemonInfo` | any peer | `DaemonInfoReply` (`listen`, `broker`, `counters` only for admins, else `None`) |
| `DaemonInfoReply` | daemon | — |
| `PairVia` | a local peer only (the desktop's own clients; refused on SSH, TLS and broker connections) | `PairedVia`, `PairViaCheck` (short form without `expect_key_id`), or `Error` |
| `PairedVia`, `PairViaCheck` | daemon | — |
| `RotateDaemonKey` | an admin on a local or SSH peer only | `DaemonKeyRotation` or `Error` |
| `DaemonKeyRotation` | daemon | — |
| `ServiceSet` | an admin on a local or SSH peer only | `Done` |
| `ServiceClear` | admin | `Done` |
| `ServiceStatus` | admin | `ServiceStatusReply` |
| `ServiceStatusReply` | daemon | — |
| `GrantDeposit` | admin (any path) | `Done` |
| `GrantNeeds` | admin | `GrantNeedsReply` |
| `GrantNeedsReply` | daemon | — |
| `SyncStatus` | admin | `SyncStatusReply` |
| `SyncStatusReply` | daemon | — |
| `JoinFetch` | the device that paired with that invitation, on the same connection | `JoinWrap` (once) or `Error` |
| `JoinWrap` | daemon | — |
| `ManagedApply` | admin | `ManagedApplied`, or `Error` with diagnostics |
| `ManagedApplied` | daemon | — |
| `SyncNow` | admin | `Done` or `Error` |
| `SyncRotate`, `SyncRecovery` | an admin on a local or SSH peer only | `Done` / `RecoveryCode`, or `Error` |
| `RecoveryCode` | daemon | — |
| `SyncInvite`, `SyncJoin` | an admin on a local or SSH peer only | `SyncInviteUri` / `Done`, or `Error` |
| `SyncInviteUri` | daemon | — |
| `RotateRoute` | an admin on a local or SSH peer only | `Done`, or `Error{Unsupported}` without a broker link |
| `KnownDaemons` | a local peer only (refused on SSH, TLS and broker connections, like `Dial`) | `KnownDaemonsReply`, or `Error{Unsupported}` without a dialler |
| `KnownDaemonsReply` | daemon | — |
| `RotateOwnKey` | a local peer only | `OwnKeyRotation`, or `Error` (no key store, no device identity) |
| `OwnKeyRotation` | daemon | — |
| `BrokerLinkStatus` | admin | `BrokerLinkStatusReply` (state `Off` without a broker link) |
| `BrokerLinkStatusReply` | daemon | — |
| `JoinMint` | a local peer only | `JoinMinted`, or `Error` (no sync key here) |
| `JoinMinted` | daemon | — |
| `DeviceLeave` | a paired device (TLS or broker peer with a registry entry), for itself; local and SSH peers get `Error{Invalid}` | `Done`, then the daemon closes the connection (Phase 7) |
| `NotifyEpochAck` | a paired device, for itself, after it stored `K_notify` of that epoch from this connection's exporter; on a connection granted `EPOCH_ACK` only | none (the registry records it; an epoch other than the device's current one is ignored) (Phase 7) |
| `WhereAmI` | any client; only a peer on the daemon's local socket gets a real answer | `Here` when the asking process is the program of a pane or a descendant of it, else `Nowhere`; a peer that is not local, and a platform where the daemon cannot ask, always get `Nowhere` (a hint against attaching a session inside itself, not a permission) |
| `Here` | daemon | — |
| `Nowhere` | daemon | — |
| `CommandsRequest` | any client attached to the pane's session, a read-only one too; at most 20 a second for each connection | `CommandsReply`, or `CallError` with `not_found` (no such pane in the session the connection is attached to, or no attachment), `invalid` (`max` outside 1 to 128), `limited` (over the rate) or `forbidden` |
| `CommandsReply` | daemon | — |
| `CallError` | daemon | — |
| `CallCancel` | a control attachment | none; a call that already answered, or that never existed, is ignored |
| `ControlOpen` | a connection that has not attached and will not: a local or SSH peer, a paired device, or a peer from another account (which may not show a token, and reaches only the sessions the owner named for it). Once sent, the connection is a control connection for the rest of its life, also when the open was refused | `ControlOpened`, or `Error` about the session with `NotFound`, `Forbidden` (the control calls are turned off, no right is left to grant, a peer from another account showed a token, or the token shown is unknown, ended, revoked or for another session, or tokens cannot be checked because the daemon's key store is not available; a refused token never falls back to the rights of an open without one), `Limit` (too many control attachments; the attachments of peers from other accounts have a limit of their own, 8 on one session, and take none of the owner's places) or `Invalid` (the connection is attached, or already has a control attachment) |
| `ControlOpened` | daemon | — |
| `PaneSend` | a control attachment holding `write`, for a pane of its own session; at most 2 a second on average, 20 at once. The bytes are written at once; nobody is asked. The writes of one control attachment are made in the order they came: one waits until the one before it was written or refused | `PaneSent`, or `CallError` with `forbidden` (no right to write), `limited` (over the rate), `limit` (too many calls pending), `not_found` (no such pane in its session; a pane of another session answers the same), `pane_exited`, `cancelled`, `invalid` (a paste that is not UTF-8, or the pane's program changed whether it takes bracketed paste while the write waited for the access log) or `failed` (the access log did not take the record within 2 seconds; nothing was written) |
| `PaneSent` | daemon | — |
| `PaneCapture` | a control attachment holding `read_screen` (for `Screen`) or `read_history` (for the rest), for a pane of its own session; at most 10 a second for each connection | `PaneCaptured`, or `CallError` with `forbidden`, `limited`, `not_found`, `gap` (the rows asked for belong to an earlier geometry epoch, or the record's rows are lost) or `invalid` |
| `PaneCaptured` | daemon | — |
| `PaneRead` | a control attachment holding `read_screen`, for a pane of its own session; rows older than the top of the screen when the connection first read the pane need `read_history` as well. Counts against the 10 reads a second | `PaneRows`, or `CallError` with `forbidden`, `limited`, `not_found`, `invalid` (a call number still pending), `limit` (too many calls pending) or `cancelled` |
| `PaneRows` | daemon | — |
| `PaneWait` | a control attachment holding `read_screen`, for a pane of its own session. Counts against the 10 reads a second | `PaneWaited`, or `CallError` with `forbidden`, `limited`, `not_found`, `invalid`, `too_large` (a text over 256 bytes), `limit`, `no_integration` (a prompt or a command's end was asked for in a pane whose shell sends no marks), `pane_exited` (the program ended and the wait did not ask for that) or `cancelled` |
| `PaneWaited` | daemon | — |
| `PaneRun` | a control attachment holding `write`, for a pane of its own session; it counts as a write. The line is typed at once; nobody is asked. When the write waited for the access log, the prompt is checked again | `PaneRan`, or `CallError` with `forbidden`, `limited`, `not_found`, `invalid`, `too_large`, `limit`, `pane_exited`, `alt_screen`, `no_integration`, `not_at_prompt`, `line_not_empty`, `busy`, `cancelled`, `not_started` (the line was typed and the shell reported no start within 5 seconds) or `failed` |
| `PaneRan` | daemon | — |
| `ControlNotice` | daemon, to every attached client of the session that was granted `CONTROL`; never to a control attachment and never to a peer from another account | — |
| `ControlKick` | an attached client that may manage the session (not a read-only one, not a peer from another account) | `Done`, then the daemon closes that control attachment's connection; `Error` with `NotFound` (no such control attachment in the client's session) or `Forbidden` |
| `TokenMint` | an admin peer with a read-write ceiling and no read-only attachment on the connection; never a peer from another account and never a control connection. One token request per connection at a time. It is answered at once, whatever rights it names; nobody is asked | `TokenMinted`, or `Error` with `Forbidden` (not such a peer), `Invalid` (the name, the rights or the life), `Exists` (the name is taken), `Limit` (64 tokens, or another token request of the connection is pending) or `Failed` (the key store did not take it) |
| `TokenMinted` | daemon, to the connection that asked, once | — |
| `TokenList` | as `TokenMint` | `TokenListed`, or `Error` with `Forbidden` or `Failed` |
| `TokenListed` | daemon | — |
| `TokenRevoke` | as `TokenMint` | `Done` once the key store no longer holds it, or `Error` with `Forbidden`, `NotFound` or `Failed` (it is revoked until the daemon restarts, but the key store could not remove it). Every control attachment opened with it is closed at once (`Detached`), also one whose write waits for a person or for the log |
| `ScreenWatch` | a client, attached or not, for panes of sessions it may list (as `PanePeek`); never a control connection (`AUTOMATION`) | `ScreenFrame`s, `ScreenGone` at a pane's end, or `Error` |
| `ScreenAck` | the watching client | — |
| `ScreenFrame` | daemon | — |
| `ScreenGone` | daemon | — |
| `ScreenUnwatch` | the watching client | — |
| `SharingStatusRequest` | admin; never a peer from another account, which is not granted the bit, and never a control connection | `SharingStatus3` when `ACCOUNT_IDS` and `SHARE_APPLIED` were negotiated too, `SharingStatus2` when only `ACCOUNT_IDS` was, else `SharingStatus`; or `Error{Forbidden}` for a peer that is no admin |
| `SharingStatus` | daemon | — |
| `SharingStatus2` | daemon | — |
| `SharingStatus3` | daemon | — |
| `Roster` | daemon, to every attached client of the session that was granted `ROSTER`, peers from other accounts included; never to a control connection; at most one a second to each client and none while nothing in it changed | — |
| `NewSessionLayout` | a client that may write (as `NewSession`); never a peer from another account, which is not granted the bit, and never a control connection | `SessionBuilt`, or `Error` with `Forbidden`, `Invalid` (the document, a launch count other than the document's pane count, a name), `Exists` (the name is taken and `free_name` is not set, or no free name was found), `Limit` or `Failed` |
| `SessionBuilt` | daemon, to the connection that asked, once | — |
| `BreakTab` | a client attached to the session as a read-write client that may write; never a peer from another account and never a control connection | `SessionBuilt`, or `Error` with `Forbidden`, `Invalid` (not attached, a name), `NotFound` (no such tab in its session), `Exists`, `Limit` or `Unsupported` (a session that mirrors tmux) |
| `NewSessionLayout2` | as `NewSessionLayout` (feature `PRELUDE`, never granted to a peer from another account) | as `NewSessionLayout`; `Invalid` also for a prelude count other than the launch count |
| `PanePaste` | as `PaneInput`: a control attachment holding `write` (feature `PASTE`); one write of the same rate, one access-log record with the paste's size before the bytes, then one write to the pane | `PaneSent` (`written`: the bytes handed to the program) or `CallError` |
| `MoveIn` | an attached client that may write, for `MoveInto::Attached` (a read-write attachment that is not a peer from another account); a management connection that may manage, for `MoveInto::Session`; a whole session needs the right to manage either way; never a control connection | `MovedIn` |
| `MovedIn` | daemon, to the connection that asked, once | — |
| `SessionMerged` | daemon, to every client of the emptied session that was granted `MOVE_IN`, just before `Bye` | — |
| `BreakPane` | as `BreakTab`: a client attached to the pane's session as a read-write client that may write; never a control connection | `MovedIn` |
| `ClientPlace` | an attached client, for its own attachment; never a control connection | none |
| `SessionShown` | daemon, right after every `SessionTree`, to a connection granted `SHOWN` | — |
| `RaiseView` | a client of the owner's account that may list the session; never a control connection | `RaiseDone` |
| `RaiseDone` | daemon, to the connection that asked, once | — |
| `RaiseAsked` | daemon, to the client named in a `RaiseView` that said it can raise its window | none |
| `StatsSubscribe`, `StatsUnsubscribe` | an attached client; never a control connection | `HostStats` at each period (none for `StatsUnsubscribe`) |
| `HostStats` | daemon, to a subscribed connection | — |
| `ConfigWatch` | a client of the owner's account, attached or not; never a peer from another account, which is not granted the bit, and never a control connection | `ConfigState` at once, then again whenever it changes, until the connection ends |
| `ConfigState` | daemon, to a connection that sent `ConfigWatch` | — |
| `IntentSsh` | a client attached to the session that may write, as `Intent`; never a peer from another account, which is not granted the bit, and never a control connection | `IntentResult` |
| `LayoutRemotes` | a client that may write, right before `NewSessionLayout` or `NewSessionLayout2`; never a peer from another account, which is not granted the bit, and never a control connection | none |

"Admin" is a local or SSH peer or an admin device (supporter-services 4.3);
a peer from another account (section 4.3) never is.
A kind received from the wrong side is a protocol error for its receiver.

### 4.2 Lanes 1 to 4

| Lane | Kind | Message | Body fields (in order) |
|---|---|---|---|
| 1 | 0x01 | `Input` | `pane: PaneId`, `input_seq: u32`, `bytes: Vec<u8>` (≤ 64 KiB) |
| 2 | 0x01 | `Snapshot` | `pane: PaneId`, `instance: Instance`, `seq: u64`, `mode: SnapshotMode` (`Screens` needs `SCREEN_MODE`), `input_ack: u32`, `container: Vec<u8>` (section 8; ≤ 32 MiB) |
| 2 | 0x02 | `Output` | `pane: PaneId`, `instance: Instance`, `seq: u64`, `input_ack: u32`, `records: Vec<u8>` (section 7; ≤ 1 MiB) |
| 2 | 0x03 | `PaneGone` | `pane: PaneId`, `reason: GoneReason` |
| 3 | 0x01 | `HistoryPage` | `pane: PaneId`, `epoch: u64`, `first_row: u64`, `stale: bool`, `container: Vec<u8>` (section 9; ≤ 8 MiB) |
| 3 | 0x02 | `BlobChunk` | `hash: [u8; 32]`, `offset: u64`, `total: u64`, `bytes: Vec<u8>` (≤ 64 KiB; `offset + len ≤ total`; feature `IMAGES`) |
| 4 | 0x01 | `ChannelOpen` | `chan: u32`, `plugin: String` (≤ 255), `name: String` (≤ 64) |
| 4 | 0x02 | `ChannelOpened` | `chan: u32` |
| 4 | 0x03 | `ChannelRefused` | `chan: u32`, `message: String` (≤ 4096) |
| 4 | 0x04 | `ChannelData` | `chan: u32`, `bytes: Vec<u8>` (≤ 64 KiB) |
| 4 | 0x05 | `ChannelClose` | `chan: u32`, `reason: ChannelCloseReason` |

Every lane 4 message needs `PLUGIN_CHANNELS`.

### 4.3 Who may manage a session, and peers from another account

The codec knows nothing of roles; the daemon applies what follows from the
peer of each connection. `ServerHello` tells a client where it stands:
`role_ceiling` (read-only or read-write) and `admin`.

Three levels result. A client that is read-only, by its ceiling or by how
it attached, watches. A client that may write types, sends the layout
intents and creates sessions. Managing a session or the daemon takes more:
a client that may write on a connection whose `admin` is true.

| Request | Needs | Refused with |
|---|---|---|
| `DetachClients`, `KillSession`, `KillIdleSession`, `RenameSession`, `SetSizePolicy`, `KillServer` | write and `admin` | `Error{Forbidden}`, about the request |
| `Intent` carrying `RenameSession` or `SetSizePolicy` | write and `admin` | `IntentResult` with `Forbidden` |
| every other intent | write | `IntentResult` with `Forbidden` |

So `IntentOutcome::Forbidden` can also mean that the intent is one of the
two above and the client is no admin, besides what it meant before (a
read-only client; a navigation intent from a client in the independent
view). The message of the `Error` tells a read-only client apart from a
client that is no admin; a client should not parse it, and should use
`ServerHello.admin` to leave these actions out of its menus. A device paired to read and write
that is no admin device is the usual case of a client that may write and
may not manage.

A session rename that an intent made is written to the access log like one
made by `RenameSession`.

A peer from another account (a guest; the transport reports it as its own
kind of peer) is held to an allow list in both directions. The lists name
kinds, never fields, and a kind that is added to the protocol is on neither
until somebody places it.

- Its `ServerHello` has `admin = false`, and of the features it asked for
  it is granted at most `ZSTD`, `IMAGES`, `SCREEN_MODE`, `INPUT_ACKS`,
  `TRAY_PREVIEW`, `INDEPENDENT_VIEW`, `COMMANDS`, `CONTROL`, `OVERVIEW`, `AUTOMATION` and `ROSTER`. A message of any
  other feature is, as for every client, a message of a feature that was
  not negotiated: a protocol error.
- It may send `Ping`, `Pong`, `Bye`, `Error`, `ListSessions`, `Attach`,
  `Detach`, `Intent`, `ClientArea`, `Presence`, `ViewMode`,
  `IndependentFocus`, `Subscribe`, `Unsubscribe`, `Ack`, `HistoryRequest`,
  `ResyncRequest`, `BlobRequest`, `CommandsRequest`, `ControlOpen`,
  `PaneSend`, `PaneCapture`, `PaneRead`, `PaneWait`, `PaneRun`,
  `CallCancel`, `TreeRequest`, `PanePeek`, `TreeRequest2`, `PaneCapture2`, `PaneInput`, `PanePaste`,
  `ScreenWatch`, `ScreenAck`, `ScreenUnwatch` and, on lane 1, `Input`. It never sends
  `ManageLayout`, `NewSession2`, `ForgetDormant`, `ControlKick`,
  `EventsSubscribe` or a token request. Once it sent `ControlOpen`, the
  short list of a control connection applies on top: what is on both. Any other client kind is answered `Error{Forbidden}` and the
  connection stays open; more than ten such answers within one second
  close it as a protocol error.
- Of the intents it may send every one except `RenameSession` and
  `SetSizePolicy`, when it may write.
- It is sent `ServerHello`, `Refused`, `Ping`, `Pong`, `Bye`, `Error`,
  `SessionList`, `Attached`, `LayoutUpdate`, `SessionSize`, `PaneMeta`,
  `TrayPreview`, `IntentResult`, `CommandsReply`, `CallError`,
  `ControlOpened`, `PaneSent`, `PaneCaptured`, `PaneRows`, `PaneWaited`,
  `PaneRan`, `Roster`, `SessionTree`, `PanePeeked`, `SessionTree2`, `PaneCaptured2`,
  `PaneInputDone`, `ScreenFrame`, `ScreenGone`, and everything of
  lanes 2 and 3. It is never sent a
  clipboard request, a notification, a confirmation, an event, the list
  of programs that control a session, a token or anything of lane 4.
- It sees the sessions the owner named for it and no others. `SessionList`
  holds only those; a name, an id or a prefix that leads anywhere else is
  answered `Error{NotFound}` with the same message as a session that does
  not exist. A dormant session and a session that mirrors a tmux server
  are never among them. When a rename takes a session out of what a
  connected guest may see, the guest gets `Bye` with reason `Kicked`.
- Its control attachment gets at most the two reads when the owner let
  it in read-only, and at most what the owner's programs get without a
  token when read-write. When the owner takes the account off the list,
  lowers its role or takes the session out of what it may see, the
  connection is closed at once: calls still waiting are answered
  `CallError` with `forbidden`, nothing that was not written yet is
  written, and then `Bye` with reason `Kicked`.

None of this adds a kind or a feature bit (`ControlTransport` has a variant for it).

## 5. Receiver caps and actions (spec 6.13)

Checked by `Decoder` in this order; "close" means the connection closes
(the decoder stops: `Decoder::failed`), "refuse" means the message is
dropped and the stream goes on.

| Check | Limit (default) | Action |
|---|---|---|
| frame header (lane, flag bits, reserved byte) | — | close |
| frame `len` | negotiated `max_frame` | close |
| unknown kind on the lane | — | close |
| fragment of another kind; `ZSTD` on a continuation; `ZSTD` without the feature | — | close |
| reassembled body of a hello | 4096 | close |
| reassembled body of a large control kind (L) | 1 MiB | close |
| reassembled body of `HookCall`, `HookReply` (K) | 1 MiB + 16 × 4 KiB + 1 KiB (a 1 MiB payload or reply with every other field at its cap) | close |
| reassembled body of `PanePaste` (P) | 1 MiB + 64 (a text of 1 MiB with its other fields) | close |
| reassembled body of another control kind, and `PaneGone` | 64 KiB | close |
| `Input` body | 64 KiB + 64 | close |
| `Output` body | 1 MiB + 64 | close |
| `BlobChunk` body | 64 KiB + 64 | close |
| lane 4 body | 64 KiB + 1024 | close |
| `Snapshot` body | 32 MiB + 64 | refuse (the receiver resyncs once, then closes) |
| `HistoryPage` body | 8 MiB + 64 | refuse |
| zstd output | the kind's cap above, and 256 × compressed size | close |
| `LayoutUpdate` / `Attached`: a split tree deeper than `layout_depth`, checked on the bytes before decoding | 64 | refuse the document (the caller decides; `ProtoError::Layout`) |
| postcard decodes exactly | — | close |
| message of an unnegotiated feature | — | close |
| field caps (the "≤" in section 4 and 6, including `max_frame` range, `Notification.urgency ≤ 2`, 65-byte keys, the hello magic; Phase 6: the exact lengths of keys (65), signatures (64) and tickets (106), `InviteCreate.ttl_s` in 30 to 600) | as listed | close |

Strings are refused over their cap; control and bidirectional-formatting
characters in them are not refused but removed before display
(`text::sanitize`). Layout documents are validated by the receiver
(`LayoutDoc::validate`) and refused whole if invalid. Rates, timeouts,
windows and the one-at-a-time rules of 6.13 are applied by the connection
owners, not by the codec.

## 6. Nested types

Structs list their fields in order; enums list `index: Variant(fields)`.

**Plain enums** (index = position):
- `ClientKind`: 0 `Gui`, 1 `Tui`, 2 `Ctl`, 3 `Mobile`, 4 `Test`
- `Role`: 0 `ReadWrite`, 1 `ReadOnly`
- `ViewMode`: 0 `Follow`, 1 `Independent`
- `Subscription`: 0 `All`, 1 `Visible`, 2 `None`
- `ClipboardKind`: 0 `Clipboard`, 1 `Primary`
- `RefuseReason`: 0 `Version`, 1 `SavedState`, 2 `Limit`, 3 `ShuttingDown`, 4 `Forbidden`
- `ByeReason`: 0 `Detach`, 1 `Kicked`, 2 `SessionEnded`, 3 `ServerExit`, 4 `Upgrade`, 5 `Timeout`, 6 `ResumedElsewhere`
- `ErrorCode`: 0 `Protocol`, 1 `NotFound`, 2 `Exists`, 3 `Forbidden`, 4 `Limit`, 5 `Limited`, 6 `Invalid`, 7 `Unsupported`, 8 `Failed`, 9 `Timeout`
- `SnapshotMode`: 0 `Bytes`, 1 `Screens`
- `SubscribeMode`: 0 `Auto`, 1 `Screens`
- `GoneReason`: 0 `Closed`, 1 `Parked`, 2 `Unsubscribed`, 3 `Failed`
- `ConfirmChoice`: 0 `Accept`, 1 `AcceptAlways`, 2 `Decline`
- `ChannelCloseReason`: 0 `Normal`, 1 `PluginGone`, 2 `Limit`, 3 `Detached`
- `Axis`: 0 `Horizontal`, 1 `Vertical`
- `Dir`: 0 `Left`, 1 `Right`, 2 `Up`, 3 `Down`
- `ParkReason`: 0 `User`, 1 `CtrlZ`
- `RestoreHow`: 0 `Replace`, 1 `Split`, 2 `Tab`. `Replace` swaps the task with the focused
  pane, which is parked in its turn; `Split` puts the task beside the focused pane, along its
  longer side (an older daemon splits side by side); `Tab` opens it as a new tab
- `Platform` (Phase 6): 0 `Linux`, 1 `Windows`, 2 `Macos`, 3 `Ios`, 4 `Android`, 5 `Other`
- `DeviceRole` (Phase 6): 0 `ReadOnly`, 1 `ReadWrite`, 2 `Admin`
- `ServiceKind` (Phase 6): 0 `Relay`, 1 `Sync`, 2 `Tunnel`
- `IdentityWhich` (Phase 6): 0 `Daemon`, 1 `Device`
- `ServiceState` (Phase 6): 0 `Unconfigured`, 1 `NoGrant`, 2 `Ready`, 3 `Renewing`, 4 `Failed`, 5 `Ending`
- `JobStateDoc`: 0 `Running`, 1 `Stopped`, 2 `Done`

**Enums with data:**
- `SessionTarget`: 0 `MostRecent`, 1 `Name(String ≤ 64)`, 2 `Id(SessionId)`
- `ErrorAbout`: 0 `Request`, 1 `Session(SessionId)`, 2 `Pane(PaneId)`, 3 `Channel(u32)`
- `SizePolicy`: 0 `Smallest`, 1 `Active`, 2 `Largest`, 3 `Fixed { cols: u16, rows: u16 }`
- `TaskSelector`: 0 `Last`, 1 `Position(u16)`, 2 `Pane(PaneId)`
- `HeartbeatResult`: 0 `Never`, 1 `Ok { at_ms: u64 }`, 2 `Failed { at_ms: u64, message: String ≤ 1024 }`
- `OwnKeyOutcome` (after Phase 6): 0 `Rotated`, 1 `Already`, 2 `Unreachable { reason: String ≤ 256 }`, 3 `Refused { reason: String ≤ 256 }`
- `IntentOutcome`: 0 `Applied { rev: u64 }`, 1 `NeedsConfirm(String ≤ 4096)`, 2 `Stale`, 3 `Forbidden`, 4 `Limited`, 5 `Failed(String ≤ 4096)`
- `Node`: 0 `Leaf(PaneId)`, 1 `Split { axis: Axis, ratio_bits: u32, first: Node, second: Node }` (pre-order)
- `Progress`: 0 `None`, 1 `Normal(u8)`, 2 `Error(u8)`, 3 `Indeterminate`, 4 `Paused(u8)`
- `TaskStateDoc`: 0 `Running`, 1 `Done { exit: Option<i32> }`, 2 `Idle`, 3 `Ended { code: Option<i32>, signal: Option<i32> }`
- `Intent`:
  0 `NewTab(Launch)`,
  1 `CloseTab { tab, confirmed: bool }`,
  2 `GotoTab { tab }`,
  3 `MoveTab { tab, index: u16 }`,
  4 `RenameTab { tab, name: Option<String ≤ 1024> }`,
  5 `DuplicateTab { tab }`,
  6 `Split { pane, axis: Axis, launch: Launch }`,
  7 `ClosePane { pane, confirmed: bool }`,
  8 `FocusPane { pane }`,
  9 `FocusDirection { dir: Dir }`,
  10 `CyclePane { forward: bool }`,
  11 `ResizePane { dir: Dir }`,
  12 `DragDivider { tab, path: Vec<bool> (≤ 64), pos: u16 }`,
  13 `Equalize { tab }`,
  14 `ToggleZoom { tab }`,
  15 `Park { pane, reason: ParkReason }`,
  16 `RestoreParked { selector: TaskSelector, how: RestoreHow }`,
  17 `DismissParked { pane }`,
  18 `UndoPark { pane }`,
  19 `ToggleTraySeen`,
  20 `Job { pane, number: u16, background: bool }`,
  21 `RespawnPane { pane }`,
  22 `RenameSession { name: String ≤ 64 }`,
  23 `SetSizePolicy { policy: SizePolicy }`,
  24 `SetMonitor { pane, activity: bool, silence_s: u32 }`,
  25 `PaneToTab { pane }`,
  26 `JoinPane { pane, tab, beside: Option<PaneId>, axis: Option<Axis> }`,
  27 `SwapPane { pane, dir: Dir }`
  (`tab` is a `TabId`, `pane` a `PaneId`; 25 to 27 are sent only to a daemon that granted
  `PANE_MOVES`: a pane becomes a tab of its own where new tabs go, joins another tab of the
  same session beside `beside` or that tab's focused pane, or changes places with its
  neighbour in `dir`; none ends a program or changes an id, and a move that does not fit is
  refused with `Failed` and changes nothing).

**Structs:**
- `Area`: `cols: u16`, `rows: u16`
- `Presence`: `focused: bool`, `idle_ms: u64`, `visible_panes: Vec<PaneId>` (≤ 1024), `tray_expanded: bool`
- `Launch`: `profile: Option<String ≤ 64>`, `cwd: Option<String ≤ 4096>`, `argv: Option<Vec<String ≤ 4096>>` (≤ 256 elements)
- `AttachParams`: `role: Role`, `view: ViewMode`, `area: Area`, `cell_px: (u16, u16)`, `subscribe: Subscription`, `presence: Presence`, `resume_token: [u8; 16]`, `resume: Option<Resume>`
- `Resume`: `daemon_epoch: u64`, `client: ClientId`, `panes: Vec<ResumePane>` (≤ 1024), `input_seq: u32`
- `ResumePane`: `pane: PaneId`, `instance: Instance`, `applied_seq: u64`, `digest: u64`
- `SessionInfo`: `id: SessionId`, `name: String ≤ 64`, `tabs: u32`, `panes: u32`, `cols: u16`, `rows: u16`, `policy: SizePolicy`, `clients: u32`, `created_ms: u64`, `last_attached_ms: Option<u64>`, `dormant: bool`, `tmux: bool`, `last_active_ms: Option<u64>`, `running: bool`
- `LimitSummary`: `sessions: u32`, `panes_per_session: u32`, `panes: u32`, `tabs_per_session: u32`, `clients_per_session: u32`, `clients: u32`, `output_ring: u64`, `snapshot_history_rows: u32`
- `PaneHeader`: `pane: PaneId`, `instance: Instance`, `cols: u16`, `rows: u16`
- `Notification`: `event_id: String ≤ 64`, `title: String ≤ 256`, `body: String ≤ 1024`, `urgency: u8 ≤ 2`, `session: Option<SessionId>`, `pane: Option<PaneId>`, `plugin: Option<String ≤ 255>`
- `ConfirmPrompt`: `id: u64`, `plugin: String ≤ 255`, `title: String ≤ 256`, `detail: String ≤ 4096`, `accept: String ≤ 64`, `destructive: bool`, `always: bool`
- `ProfileInfo`: `name: String ≤ 64`, `default: bool`, `persistent: bool`
- `WatchRequest`: `device_key: Vec<u8>` (exactly 65), `watcher_label: String ≤ 64`
- `WatchGranted`: `handle: [u8; 16]`, `k_notify: [u8; 32]`, `relay_url: String ≤ 2048`, `host_id: String ≤ 64`, `host_label: String ≤ 255`, `deadline_s: u32`
- `RelayEnrollment`: `url: String ≤ 2048`, `key_id: String ≤ 64`, `interval_s: u32`, `deadline_s: u32`, `last: HeartbeatResult`, `watchers: u32`
- `WatchInfo`: `handle: [u8; 16]`, `host_id: String ≤ 64`, `host_label: String ≤ 255`, `relay_origin: String ≤ 2048`, `unreachable: bool`, `last_poll_ms: Option<u64>`, `relay_down_since_ms: Option<u64>`
- `RelayStatusReply`: `enrollment: Option<RelayEnrollment>`, `watching: Vec<WatchInfo>` (≤ 256)
- `LogVerdict`: `ok: bool`, `records: u64`, `checkpoints: u64`, `signed_checkpoints: u64`, `first_bad: Option<u64>`, `message: String ≤ 4096`
- `LayoutDoc`: `rev: u64`, `daemon_now_ms: u64`, `session: SessionId`, `name: String`, `cols: u16`, `rows: u16`, `policy: SizePolicy`, `tabs: Vec<TabDoc>`, `active_tab: TabId`, `tray: Vec<TrayDoc>`, `panes: Vec<PaneFacts>`
- `TabDoc`: `id: TabId`, `name: Option<String>`, `root: Node`, `focused: PaneId`, `zoomed: Option<PaneId>`, `history: Vec<PaneId>`, `bell: bool`, `activity: bool`, `progress: Progress`
- `TrayDoc`: `pane: PaneId`, `from_tab: TabId`, `parked_ms: u64`, `started_ms: u64`, `state: TaskStateDoc`, `bell: bool`, `activity: bool`, `unseen: bool`, `title: String`
- `ExitDoc`: `code: Option<i32>`, `signal: Option<i32>`
- `PaneFacts`: `pane: PaneId`, `instance: Instance`, `profile: Option<String>`, `program: String`, `integrated: bool`, `exited: Option<ExitDoc>`, `command_since_ms: Option<u64>`, `program_running: Option<bool>`, `monitor_activity: bool`, `monitor_silence_s: u32`
- `PaneMetaDoc`: `hold_text: Option<String>`, `jobs: Vec<JobDoc>`
- `JobDoc`: `number: u16`, `state: JobStateDoc`, `command: String`

**Phase 6 structs and enums with fields** (supporter-services 6.4):
- `InviteVia`: `tls: bool`, `broker: bool`
- `BrokerRoute`: `url: String` (≤ 2048), `routing_id: [u8; 16]`, `ticket: Vec<u8>` (106)
- `ProofPurpose`: 0 `EnrollSsh(nonce: [u8; 32], daemon_key_id: [u8; 16])`
- `DeviceInfo`: `key_id: [u8; 16]`, `name: String` (≤ 64), `platform: Platform`, `role: DeviceRole`, `added_by: String` (≤ 64), `added_ms: u64`, `expires_ms: Option<u64>`, `last_seen_ms: Option<u64>`, `push: bool`, `this_device: bool`
- `DialTarget`: 0 `Tls(addr: String (≤ 255), daemon_key: Vec<u8> (65))`, 1 `Broker(url: String (≤ 2048), routing_id: [u8; 16], daemon_key: Vec<u8> (65), ticket: Vec<u8> (106))`
- `BrokerState`: 0 `Off`, 1 `Connecting`, 2 `Registered(routing_id: [u8; 16])`, 3 `NeedsGrant`, 4 `Refused(reason: String (≤ 256), limit: Option<String> (≤ 64))`
- `DaemonCounters`: `auth_failures: u64`, `rate_limited: u64`, `unpaired_closed: u64`
- `SyncStatusInfo`: `enabled: bool`, `epoch: Option<u32>`, `blobs: u32`, `last_sync_ms: Option<u64>`, `conflicts: u32`, `error: Option<String>` (≤ 1024)
- `PairTarget` (J2): 0 `Uri(uri: String (≤ 1024))`, 1 `ShortCode(endpoint: String (≤ 255), short_code: String (≤ 64))`
- `RotationStep` (J2): 0 `Status`, 1 `Begin`, 2 `Switch(force: bool)`

**Bring here** (feature `MOVE_IN`):
- `MoveInto`: 0 `Attached` (the session of the asking attachment), 1 `Session(SessionId)` (for a connection that is not attached)
- `MoveWhat`: 0 `Session(SessionId)` (every tab and parked pane of it), 1 `Tab { session: SessionId, tab: TabId }`, 2 `Pane { session: SessionId, pane: PaneId, beside: Option<PaneId>, axis: Option<Axis> }` (`beside`: the target's pane to split, `None` for its focused pane; `axis`: `None` for along the longer side), 3 `PaneAsTab { session: SessionId, pane: PaneId }` (the pane becomes a tab of its own in the target, where new tabs go; sent only to a daemon that granted `PANE_MOVES`; `Done.tabs` names that tab), 4 `TabAt { session: SessionId, tab: TabId, index: u16 }` (as `Tab` in every rule, and the tab then stands at `index` among the target's tabs, 0-based, clamped to the end; sent only to a daemon that granted `PANE_MOVES`)
- `MoveOutcome`: 0 `Done { session: SessionId, name: String ≤ 64, tabs: Vec<TabId> (≤ 512), panes: Vec<PaneId> (≤ 1040), source_ended: bool }`, 1 `NeedsConfirm(String ≤ 4096)`, 2 `Refused { code: ErrorCode, text: String ≤ 4096 }`

**Who shows a session** (feature `SHOWN`). Text another party chose is in
none of these; a process tag means nothing but itself:
- `ShownSession`: `session: SessionId`, `views: Vec<ShownView>` (≤ 72, in the order of their client ids; a session nobody shows may be left out or sent with no view)
- `ShownView`: `client: ClientId`, `kind: ClientKind`, `who: RosterWho`, `role: Role`, `connected: bool` (`false` while the daemon keeps the client's place for a resume), `process: Option<[u8; 16]>`, `window: Option<u64>`, `raise: bool` (for `who` = `Account`, and for every view sent to a peer from another account: `None`, `None`, `false`)

**Figures of the session's machine** (feature `HOST_STATS`):
- `what` bits of `StatsSubscribe`: 1 processor, 2 load average, 4 memory and swap, 8 disks, 16 battery, 32 time since start
- `HostSample`: `at_ms: u64`, `cpu_permille: Option<u16>` (≤ 1000; the busy share since the sample before), `load_x100: Option<[u32; 3]>` (1, 5 and 15 minutes, times 100), `mem_total: Option<u64>`, `mem_avail: Option<u64>`, `swap_total: Option<u64>`, `swap_free: Option<u64>` (bytes), `disks: Vec<DiskStat>` (≤ 4), `battery: Option<Battery>`, `uptime_s: Option<u64>`, `commands: Vec<(String, String)>` (≤ 8; a name as in `StatsSubscribe`, then the first line of its output, ≤ 256 bytes)
- `DiskStat`: `index: u8` (< 4; the place in the subscription's `disks`), `free: Option<u64>`, `total: Option<u64>` (bytes)
- `Battery`: `percent: u8` (≤ 100), `state: BatteryState`
- `BatteryState`: 0 `Charging`, 1 `Discharging`, 2 `Full`, 3 `Unknown`

**Command records** (feature `COMMANDS`). A record is what the pane's
output claimed with its shell-integration marks (OSC 133). A program that
prints the same marks produces the same records as the shell, so a receiver
shows a record and decides nothing from it: no right, nothing to run, no
folder to open.
- `CommandRec`: `id: u64` (a larger id is a later record; never reused), `instance: Instance`, `state: CommandState`, `command: Option<String>` (≤ 4096), `cwd: Option<String>` (≤ 4096; `None` when unknown or reported for another machine), `exit_code: Option<i32>`, `started_ms: u64`, `ended_ms: Option<u64>`, `duration_ms: Option<u64>`, `alt_screen: bool`, `rows: CommandRows`
- `CommandState`: 0 `Running`, 1 `Finished`, 2 `Superseded`, 3 `PaneExited`
- `CommandRows`: 0 `Known(epoch: u64, first: u64, end: u64, clipped: bool)` (row ids of that geometry epoch, `end` not included; `clipped` when the start left the scrollback and `first` is the oldest row kept), 1 `Lost(RowsLost)`
- `RowsLost`: 0 `Evicted`, 1 `Erased`, 2 `Untracked`
- `MarkLevel`: 0 `None`, 1 `Prompt`, 2 `Full`
- `Refusal`: 0 `Forbidden`, 1 `NotFound`, 2 `Invalid`, 3 `TooLarge`, 4 `Limit`, 5 `Limited`, 6 `Unsupported`, 7 `PaneExited`, 8 `AltScreen`, 9 `NoIntegration`, 10 `NotAtPrompt`, 11 `LineNotEmpty`, 12 `Busy`, 13 `NotStarted`, 14 `Gap`, 15 `Cancelled`, 16 `Failed`

**Control calls** (feature `CONTROL`). A control attachment is a
connection that works on a session's panes for a program: it has no size, no
focus and no entry in the list of clients, and it is counted against limits
of its own. What it may do is a set of rights the daemon fixes when it
opens: what the connection could have at most (a read-only peer, a paired
device with the read-only role among them, never writes), cut down by the owner's setting and then by what the caller asked
for. Nothing in a later message changes it. A control connection may send
`Ping`, `Pong`, `Bye`, `Error`, `ControlOpen`, `CallCancel`, `PaneSend`,
`PaneCapture`, `PaneRead`, `PaneWait`, `PaneRun`, `CommandsRequest` (needs
`read_history`) and
`EventsSubscribe` (needs `read_screen`; it gets the events of its own
session only). Any other kind, on any lane, is answered
`Error{Forbidden}` about the request and the connection stays open: a
control connection never makes, lists or ends a token. When its session
ends, a client removes it, or the token it opened with is revoked or
ends, it receives `Detached` and the connection closes.

**Tokens** (feature `CONTROL`). A token is 32 random bytes, written as
`ct1-` and 64 hexadecimal digits. A program shows one in `ControlOpen` to
take fewer rights than it would get without one.
What the attachment gets is what the connection could have at most, the
token's rights and `want`, all three: a token never adds a right the
connection lacks. A token made for one session opens only that session.
Every token ends, after 24 hours unless asked otherwise and after 90 days
at most; an attachment opened with it is closed when it ends. The daemon
keeps only a hash of each token, in its key store; the value is sent once,
in `TokenMinted`, and never logged.
- `Rights`: a `u8` of bits: 1 `read_screen`, 2 `read_history`, 8 `write`. Other bits (4 among them) are ignored and never granted.
- `SendMode`: 0 `Raw` (the bytes as they are), 1 `Paste` (UTF-8 text, filtered as a paste by a person is, and bracketed when the pane's program asked for bracketed paste)
- `TokenInfo`: `name: String` (≤ 64), `rights: Rights`, `session: Option<String>` (≤ 64), `expires_ms: u64`, `created_ms: u64`, `created_pid: Option<u32>`, `created_uid: Option<u32>`, `last_used_ms: Option<u64>`, `uses: u64`; never the token, never its hash
- `CaptureWhat`: 0 `Screen` (the screen a client shows now, alternate screen included), 1 `Tail(rows: u32)` (the newest rows of the primary grid, scrollback included), 2 `Rows(epoch: u64, first: u64, count: u32)` (rows of the primary grid by id), 3 `Command(record: u64)` (the output rows of one command record)
- `RowText`: `text: String` (trailing blanks removed; no colours or styles), `wrapped: bool` (the line goes on in the next row)
- `ReadCursor`: `instance: Instance`, `epoch: u64`, `row: u64` (the first row not yet returned)
- `ReadStart`: 0 `Now` (no rows, a cursor at the end), 1 `Screen` (the top of the screen), 2 `Oldest` (the oldest row kept)
- `Gap`: 0 `Evicted(skipped: u64)` (rows left the scrollback before they were read; the answer starts at the oldest row kept), 1 `Resized` (the cursor could not be carried through a change of size; the answer starts at the top of the screen), 2 `Respawned` (the cursor is of an earlier program of the pane), 3 `Reset` (the terminal was reset since the cursor was given)
- `WaitFor`: 0 `Prompt`, 1 `CommandEnded(after: Option<u64>)`, 2 `Text(text: String, scope: TextScope)` (a plain substring of 1 to 256 bytes), 3 `Silence(ms: u32)` (250 to 600 000), 4 `Exit`
- `TextScope`: 0 `New` (what is written after the call arrived, a wrapped line read as one), 1 `Screen` (the screen shown, now and after each change)
- `WaitResult`: 0 `Prompt`, 1 `CommandEnded(CommandRec)`, 2 `Text(row: u64)` (the row id where the text starts), 3 `Silence(quiet_ms: u64)`, 4 `Exit(code: Option<i32>)`, 5 `TimedOut`
- `OutputPartial`: 0 `AltScreen`, 1 `Evicted`, 2 `Erased`, 3 `Untracked`
- `ControlTransport`: 0 `Local`, 1 `Ssh`, 2 `Tls`, 3 `Broker`, 4 `Shared` (a peer from another account of the machine, through the shared socket)
- `ControlInfo`: `control: u64`, `label: String` (≤ 64; the caller's own words about itself, shown as a claim), `pid: Option<u32>`, `uid: Option<u32>` (both read from a local connection by the daemon), `transport: ControlTransport`, `rights: Rights`, `token: Option<String>` (≤ 64; a token's name, never the token), `opened_ms: u64`, `writes: u32`, `last_write_ms: Option<u64>`, `who: Option<String>` (≤ 64; who is at the other end as the daemon knows it, not a claim: the account's name from the owner's allow list for `Shared`, the device's name as the owner named it for `Tls` and `Broker`, which only a client that is an admin is sent; else none)

**Sharing** (feature `SHARING`). The owner of a daemon may let other
accounts of the same machine attach through a second socket. What the
daemon reports about it to the owner:
- `ShareSocket`: 0 `Off` (no account is admitted, so there is no socket), 1 `Listening(path: String)` (≤ 1024), 2 `Failed(reason: String)` (≤ 256; the socket could not be made and nothing else was tried)
- `ShareAccount`: `uid: u32`, `connections: u16` (its connections past their hello, attached or not), `attached: Vec<ShareAttachment>` (≤ 16)
- `ShareAccountById`: `id: ShareAccountId`, `connections: u16`, `attached: Vec<ShareAttachment>` (≤ 16), as `ShareAccount`
- `ShareAccountId`: 0 `Uid(u32)` (root, which no list holds, is `Uid(0)` on every system: on Windows an elevated administrator or SYSTEM), 1 `Sid(String)` (≤ 192; `S-` and then digits and dashes only, else the message is malformed)
- `ShareAttachment`: `session: String` (≤ 64; a session name), `role: Role`, `pid: Option<u32>` (the connecting process as the kernel reported it; shown, never decided on), `since_ms: u64`

**Who is attached** (feature `ROSTER`). Every client of a session learns
which attachments the session has, the same list for a peer from another
account as for the owner except for the names of paired devices:
- `RosterWho`: 0 `Owner` (the daemon's account, on its machine or over SSH), 1 `Device` (a paired device), 2 `Account` (another account of the machine)
- `RosterEntry`: `client: ClientId`, `me: bool` (the entry is the receiver), `who: RosterWho`, `label: String` (≤ 64; for `Owner` the daemon's account name; for `Device` the device's name when the receiver is an admin and the daemon's account name otherwise; for `Account` the name the owner listed it under), `kind: ClientKind`, `role: Role`, `focused: Option<PaneId>` (the pane its keys go to; `None` while its window has no focus), `typing: bool` (input arrived from it within the last two ticks of two seconds; no count and no time)

The daemon sends nothing else about an attachment: no idle time, no panes
shown, no window size, no process, account number, address or device key.
A label is another party's text; a client removes control and
bidirectional formatting characters before it shows one.

**The overview** (feature `OVERVIEW`). Every string is another party's
text (a pane's program sets its title and reports its folder); a client
removes control and bidirectional formatting characters before it shows
one:
- `TreeSession`: `info: SessionInfo` (the session's `SessionList` entry), `tabs: Vec<TreeTab>` (in order; ≤ 512), `parked: Vec<TreePane>` (oldest first; ≤ 16); ≤ 1024 panes over the tabs and the parked ones together
- `TreeTab`: `tab: TabId`, `name: Option<String>` (≤ 1024; the tab's own name, when it has one), `active: bool`, `panes: Vec<TreePane>` (layout order: the split tree, first to second)
- `TreePane`: `pane: PaneId`, `title: String` (≤ 1024), `cwd: Option<String>` (≤ 4096; the folder the daemon keeps for the pane), `program: String` (≤ 64), `cols: u16`, `rows: u16` (0 unknown), `focused: bool` (the focused pane of its tab), `running: Option<bool>` (a program other than the shell runs; `None` unknown), `exited: bool`, `command_since_ms: Option<u64>`

When a capture has to leave rows out, `Tail` and `Command` drop the oldest
and `Rows` drops the newest, and `truncated` is set. `Screen` returns the
alternate screen when the pane shows it; the other three always read the
primary grid and `alt_screen` only tells what the pane shows.

`PaneRead` returns a row once, when the program has moved on from it: only
rows above the row the cursor is on. The cursor is a value the caller keeps
and sends back; the daemon keeps nothing for a reader. A row id holds within
one geometry epoch; the daemon remembers the last four changes of size of
each pane, so that a cursor that had read everything before one goes on
after it (the line being written then may come again, wrapped anew). A
reader that falls behind the scrollback is told how many rows it missed.
While the pane shows its alternate screen no row is finished. A program that
rewrites rows above its cursor is not followed; `PaneCapture` is for that.
A wait ends at the first new finished row, when the unfinished row changed
and 100 ms passed without output, when the program ends, or when the time is
up. A row longer than the byte limit is returned cut, so that a reader always
gets on.

`PaneWait` looks at a pane without returning its text. `Prompt` and
`CommandEnded` read the pane's marks (OSC 133), which any program can print:
they are claims. `Text` is a plain substring search, run at most once every
50 ms of output over what changed since the last search. `Silence` counts
from the later of the last output and the call's arrival.

`PaneRun` types one line, only when all of these hold: the program runs,
the main screen is shown, the shell sends start marks (or the pane was
started with the bundled integration of a shell that does), the last mark
was a prompt with its command-line mark, the cursor stands where the command
line starts, the shell's jobs report came after the last command (where the
pane has a jobs secret), and no other run is in progress on the pane. The
line goes as a paste when the shell asked for bracketed paste, else as it
is (a tab is then refused), followed by one carriage return; exactly those
bytes are hashed in the access log first. The answer waits for the start
mark (5 s), then for the end, at most `timeout_ms`; a command still running
then goes on. `confirmed` is true only in a pane with a jobs secret, when
exactly one end mark and no other start mark came and the jobs report was
fresh at the next prompt; it is false otherwise, which does not fail the
call. The output runs from the start mark to the end mark, rows joined with a
line feed and wrapped rows without one; it is read when the command ends.

Calls wait for their answers in a table of each connection: at most 16, of
which at most 8 are `PaneWait` or a `PaneRead` with a wait. `CallCancel`
ends a waiting `PaneRead` or `PaneWait` with `CallError{cancelled}`; a run
that was typed is not undone and answers normally. Every call still waiting
is answered when its pane or session ends, when the control calls are turned
off, and when the daemon stops; when the connection closes nothing is
answered.

**Programs that drive sessions** (feature `AUTOMATION`). Every string is
another party's text; a client removes control and bidirectional
formatting characters before it shows one:
- `ManageOp`: 0 `ClosePane { pane: PaneId, grace_ms: u32 }`, 1 `CloseTab { tab: TabId, grace_ms: u32 }`, 2 `CloseSession { grace_ms: u32 }`, 3 `NewTab { launch: Launch, title: Option<String ≤ 1024>, select: bool }`, 4 `Split { pane: PaneId, axis: SplitAxis, launch: Launch, select: bool }`, 5 `PaneToTab { pane: PaneId }`, 6 `JoinPane { pane: PaneId, tab: TabId, beside: Option<PaneId>, axis: Option<SplitAxis> }`, 7 `SwapPane { pane: PaneId, dir: Dir }` (5 to 7 apply the intents of the same names and are sent only to a daemon that granted `PANE_MOVES`; `ManageDone` names the pane and the tab it is in afterwards)
- `SplitAxis`: 0 `Beside`, 1 `Below`
- `PaneOnExit`: 0 `Close`, 1 `Hold`, 2 `HoldOnError`
- `TreeSession2`: `info: SessionInfo`, `tabs: Vec<TreeTab2>`, `parked: Vec<TreePane2>` (caps as `TreeSession`)
- `TreeTab2`: `tab: TabId`, `name: Option<String ≤ 1024>`, `active: bool`, `panes: Vec<TreePane2>`
- `TreePane2`: `pane: TreePane`, `pid: Option<u32>` (`None` for a peer from another account and when unknown), `exit: Option<ExitDoc>`, `held: bool`
- `CaptureWhat2`: 0 `Screen`, 1 `ScreenWithHistory { rows: u32 }` (1 to 2000), 2 `Tail { rows: u32 }`, 3 `Rows { epoch: u64, first: u64, count: u32 }`, 4 `Command { record: u64 }`
- `StyledRow`: `text: String`, `wrapped: bool`, `ansi: Option<String>` (the row with SGR sequences only and a reset at its end; only when asked)
- `MouseMode`: 0 `Off`, 1 `X10` (mode 9), 2 `Normal` (1000), 3 `Button` (1002), 4 `Any` (1003)
- `PaneModes`: `app_cursor: bool`, `app_keypad: bool`, `bracketed_paste: bool`, `cursor_visible: bool`, `kitty_flags: u8`, `modify_other_keys: u8`, `mouse: MouseMode`, `focus_reporting: bool`
- `ScreenPart`: `rows: Vec<StyledRow>`, `history: Vec<StyledRow>` (newest last), `cursor: (u16, u16)` (row from the top of the active screen, column), `size: (u16, u16)` (columns, rows), `alt_screen: bool`, `modes: PaneModes`; rows and history together ≤ 2000, the bytes of every `text` and `ansi` together ≤ 983 040
- `Key`: 0 `Char(char)`, 1 `Enter`, 2 `Escape`, 3 `Tab`, 4 `Backspace`, 5 `Space`, 6 `Up`, 7 `Down`, 8 `Left`, 9 `Right`, 10 `Home`, 11 `End`, 12 `PageUp`, 13 `PageDown`, 14 `Insert`, 15 `Delete`, 16 `F(u8)` (1 to 12)
- `KeyMods`: `u8` bits: 1 shift, 2 alt, 4 ctrl; other bits are refused
- `KeyPress`: `key: Key`, `mods: KeyMods`
- `InputItem`: 0 `Text(String)`, 1 `Paste(String)`, 2 `Key(KeyPress)`
- `WatchTarget`: `session: SessionId`, `pane: PaneId`
- `ScreenEnd`: 0 `Exited { exit: Option<ExitDoc> }`, 1 `Closed`, 2 `Forbidden`, 3 `SessionEnded`

**Secrets and `Debug`** (J2): the Rust types' `Debug` never prints
`secret`, `uri`, `proof`, `wrap`, `ticket`, `grant`, `token`, `k_notify`,
`resume_token`, `recovery_code`, `short_code`, `SecretSet.value`,
`PaneSend.bytes`, `PaneCaptured.rows`, `PaneRows.rows`, `PaneRows.tail`,
`PaneRun.command`, `PaneRan.output`, `PanePeeked.container`, `PaneInput.items`, `PanePaste.text`,
`NewSessionLayout2.preludes`, `PaneCaptured2.part`, `ScreenFrame.part`,
`RaiseView.token`, `RaiseAsked.token`, or a `url`
field holding userinfo (`crabitty_session_proto::redact`); the wire is not
affected.

The layout document's own caps are `LayoutDoc::validate`'s (spec 6.13).

## 7. Record stream (`Output.records`, spec 6.5)

A sequence of whole records; `seq` is the byte offset of a record in the
pane's stream, counting tag and length bytes.

| Tag | Record | Then |
|---|---|---|
| 0 | `Data` | `len: u32` LE (1 to 65 536), then `len` bytes |
| 1 | `Resized` | `cols, rows, cell_w, cell_h`: four `u16` LE |
| 2 | `Digest` | `u64` LE |
| 3 | `ImageUploadAborted` | nothing |

An unknown tag, a `Data` length outside 1 to 65 536, or a truncated record
closes the connection.

## 8. Snapshot container (`Snapshot.container`, spec 6.5)

Inside the container, integers are unsigned LEB128 varints ("var") unless
noted; signed values ("zig") are zigzag-encoded (`(n << 1) ^ (n >> 63)`)
varints. A varint must be minimal (no trailing zero groups) and fit its
field's type. `bool` is a byte 0 or 1, `u8` a byte, `bytes` and `str` a
var length and the bytes (`str` is UTF-8), `opt(T)` a byte 0 or 1 then `T`,
`list(T)` a var count then the elements.

```text
container := "HMSS" 0x01 section*
section   := id: u8, flags: u8 (bit 0 critical), len: var, body: len bytes
```

Sections appear in strictly increasing `id` order. An unknown section is
skipped if bit 0 of its flags is clear and refuses the snapshot if set.
Known sections are written with flags = 1; a reader ignores the flags of a
section it knows. Each body must be consumed exactly.

| Id | Section | Required | Body |
|---|---|---|---|
| 0x01 | header | yes | `version` var, `conformance_rev` var, `cols` var (1 to 4096), `rows` var (1 to 4096), `active_screen` u8 (0 primary, 1 alternate), `geometry_epoch` var (primary), `oldest_row_id` var (primary), `history_on_daemon` var |
| 0x02 | executor | yes | below |
| 0x03 | hyperlinks | yes | `list(link)`, `link := id: opt(str), uri: str`; link id `n` in rows and cursors is entry `n - 1` |
| 0x04 | primary grid | yes | `grid` |
| 0x05 | alternate grid | if allocated | `geometry_epoch` var, `oldest_row_id` var, `history_omitted` var, `grid` |
| 0x06 | engine parameters | yes | below |
| 0x20 | images | yes | below |
| 0x21 | placements | yes | below |
| 0x22 | upload in progress | if any | `control: bytes`, `bytes: bytes`, `carry: bytes`, `padded: bool`, `error: opt(str)` |
| 0x23 to 0x2F | reserved (Sixel, iTerm2) | | |
| 0x30 | stream binding | yes | `seq` var, `input_ack` var (u32) |

The primary grid's `history_omitted` is `history_on_daemon` minus the
history rows included.

**Grid:**
```text
grid    := styles: list(style), active: var, history: var,
           row × active (top to bottom), row × history (newest first)
style   := fg: colour, bg: colour, underline_colour: colour,
           attributes: u8 (bit 0 bold, 1 faint, 2 italic, 3 blink, 4 inverse,
                           5 invisible, 6 strikethrough, 7 overline),
           underline: u8 (0 none, 1 single, 2 double, 3 curly, 4 dotted, 5 dashed)
colour  := 0 (default) | 1 index: u8 | 2 r: u8 g: u8 b: u8
row     := flags: u8 (bit 0 wrapped, bits 1-2 line attribute: 0 single,
                      1 double width, 2 double height top, 3 bottom; others 0),
           cells: var (1 to 4096), run+ (covering exactly `cells`),
           graphemes: list(col: var, tail: str),
           links: list(start: var, end: var, link: var (≥ 1)),
           marks: list(kind: u8 (0 A, 1 B, 2 C, 3 D), col: var, exit: opt(zig))
run     := head: var (count << 1 | style changed), content: var,
           [style: var, only if bit 0 of head; it differs from the previous run's]
content := first code point (bits 0-20; 0 = none) | cell flags << 21
           (bit 21 wide, 22 spacer, 23 wrap spacer, 24 grapheme, 25 hyperlink,
            26 protected; bits above 31 must be 0)
```
The style of the first run of a row is compared with style id 0. A row is
rebuilt and validated by vt-core's `Row::from_parts`; style and link
indices are checked by `Terminal::restore_state`.

**Executor (0x02):**
```text
cursor            := row: var, col: var, pending_wrap: bool, style,
                     protected: bool, hyperlink: opt(var), charsets, origin: bool
charsets          := g0..g3: u8 × 4 (0 ASCII, 1 DEC special graphics, 2 UK,
                     3 DEC supplemental, 4 DEC technical), gl: u8, gr: u8,
                     single_shift: opt(u8)
modes             := list(kind: u8 (0 ANSI, 1 DEC), number: var, set: bool)

cursor, saved cursors: opt(cursor) × 2 (primary, alternate), charsets,
modes, saved modes: modes, margins: var × 4 (top, bottom, left, right),
tab stops: list(var), cursor shape: u8 (0 block, 1 underline, 2 bar),
cursor blink: bool, cursor shape chosen: bool, title: str, icon title: str,
title stack: list(str, str), palette overrides: list(index: u8, r g b: u8 × 3),
foreground, background, cursor colour overrides: opt(rgb) × 3,
special colour overrides: opt(rgb) × 5, Kitty keyboard stacks: list(u8) × 2,
modifyOtherKeys: u8, working directory: opt(host: opt(str), path: str),
eight-bit replies: bool, ambiguous wide: bool,
mouse tracking: u8 (0 off, 1 X10, 2 normal, 3 button, 4 any),
mouse encoding: u8 (0 default, 1 UTF-8, 2 SGR, 3 urxvt, 4 SGR pixels),
conformance level: var, protection: u8, DECSACE: bool,
last print: opt(row: var, col: var, grapheme state: var),
last char: opt(var, a Unicode scalar value), parser mode: u8 (0 ANSI, 1 VT52),
parser tail: bytes, parser discarding: bool
```

**Engine parameters (0x06):** vt-core `Limits` in field order, each a var:
`scrollback_rows`, `scrollback_max_bytes`, `osc_max_bytes`,
`dcs_max_bytes`, `apc_max_bytes`, `title_max_bytes`, `title_stack_depth`,
`kitty_keyboard_stack_depth`, `hyperlink_uri_max_bytes`,
`hyperlink_id_max_bytes`, `hyperlinks_max`, `grapheme_max_codepoints`,
`replies_max_bytes`, `events_max`, `clipboard_requests_max`,
`cwd_max_bytes`, `notification_max_bytes`, then the image limits
`max_payload_bytes`, `max_dimension`, `max_pixels`, `max_memory_bytes`,
`max_images`, `max_placements`; then `c1: u8` (0 ignore, 1 execute),
`hyperlink_schemes: list(str)`, `cell_pixels: var × 2`.

**Images (0x20):**
```text
tick: var, seq: var,
blobs: list(sha256: 32 bytes, len: var (≤ Limits::blob_bytes)),
images: list(id: var, number: var, width: var, height: var,
             last_use: var, charge: var, data)
data := 0                                    failed
      | 1 format: var, zlib: bool, blob: var  transmitted payload, by blob index
      | 2 blob: var                           decoded RGBA, by blob index
      | 3 format: var, zlib: bool, bytes      transmitted payload inline
      | 4 bytes                               decoded RGBA inline
      | 5 tag: var, payload: (0 RGBA | 1 format: var, zlib: bool), len: var
                                              deferred (a re-encoded mirror)
```
On the wire images are sent by blob index (1, 2); a blob is the SHA-256
of its bytes, and identical data shares one entry. Inline data (3, 4) is
for persistence. A decoder turns 1 and 2 into `Deferred { tag: blob index,
payload, len: blob length }`; the blobs travel as `BlobChunk`s.

**Placements (0x21):** for the primary, then the alternate screen:
`list(image: var, id: var, row: zig, col, cols, rows, clip_top, clip_bottom:
var, dest: var × 4, cell: var × 2, src: var × 4, z: zig, seq: var)`.

**Decoder caps:** the container ≤ `snapshot_bytes` (32 MiB; spec 6.13);
every count ≤ the bytes left; at most `snapshot_bytes / 2` cells over both
grids (16 Mi cells at the default, so a run-length container cannot expand
past about 128 MiB of cells).

## 9. History page container (`HistoryPage.container`, spec 6.6)

The same container (`"HMSS" 0x01 section*`) with these sections:

| Id | Section | Body |
|---|---|---|
| 0x03 | hyperlinks | as in section 8; the page's own numbering |
| 0x40 | page | `geometry_epoch` var, `first_row` var (row id of the first row), `older_remaining` var |
| 0x41 | rows | `styles: list(style)`, `rows: list(row)` oldest first (row as in section 8) |

All three are required. Caps: the container ≤ `history_bytes` (8 MiB),
rows ≤ `history_rows` (2000); over either the page is refused.

## 10. Feature bits (spec 6.3)

| Bit | Feature |
|---|---|
| 0 | `ZSTD` |
| 1 | `IMAGES` |
| 2 | `PLUGIN_CHANNELS` |
| 3 | `SCREEN_MODE` |
| 4 | `INPUT_ACKS` |
| 5 | `TRAY_PREVIEW` |
| 6 | `INDEPENDENT_VIEW` |
| 7 | `TMUX_SESSIONS` |
| 8 | `EVENTS` |
| 9 | `RELAY_WATCH` |
| 10 | `DEVICES` (Phase 6) |
| 11 | `SERVICES` (Phase 6) |
| 12 | `SYNC` (Phase 6) |
| 13 | `CHANNELS_UNATTACHED` (Phase 7: `ChannelOpen` before or without an attachment; mobile spec 18.1) |
| 14 | `EPOCH_ACK` (Phase 7: the client answers `NotifyEpoch` with `NotifyEpochAck`; the daemon repeats an unacknowledged epoch's announcement on such connections; supporter-services 10.2) |
| 15 | `PROMOTE` (window hand-over: the daemon has the local endpoint through which a window of the same user hands its running panes over; allows `WhereAmI`, `Here` and `Nowhere`; offered on Linux, macOS and Windows) |
| 16 | `COMMANDS` (command records: allows `CommandsRequest`, `CommandsReply` and `CallError`; a client granted it also receives the events `shell.prompt`, `shell.command_started` and `shell.command_ended` when its event filter names them or `shell.*`) |
| 17 | `CONTROL` (the control calls: allows `ControlOpen`, `ControlOpened`, `PaneSend`, `PaneSent`, `PaneCapture`, `PaneCaptured`, `PaneRead`, `PaneRows`, `PaneWait`, `PaneWaited`, `PaneRun`, `PaneRan`, `CallCancel`, `ControlNotice`, `ControlKick`, `TokenMint`, `TokenMinted`, `TokenList`, `TokenListed` and `TokenRevoke`, and `CallError` as their answer; a daemon whose owner turned the control calls off does not grant it.) |
| 18 | `OVERVIEW` (the overview: allows `TreeRequest`, `SessionTree`, `PanePeek` and `PanePeeked`; granted to peers from other accounts too) |
| 19 | `AUTOMATION` (programs that drive sessions: allows the kinds 0x63 to 0x6E and 0x99 to 0x9D; granted to peers from other accounts too, whose kind lists leave out what manages) |
| 20 | `CLIENT_ENV` (a window as a session: allows `ClientEnv`, `NewSessionLayout`, `SessionBuilt` and `BreakTab`; never granted to a peer from another account) |
| 21 | `PASTE` (one large paste: allows `PanePaste`; granted to peers from other accounts too, whose control attachment decides whether they may write) |
| 22 | `PRELUDE` (a restored window as a session with what each pane shows first: allows `NewSessionLayout2`; never granted to a peer from another account) |
| 23 | `PANE_MOVES` (pane moves: the intents `PaneToTab`, `JoinPane` and `SwapPane`, the `ManageOp` variants of the same names, `MoveWhat::PaneAsTab` and `MoveWhat::TabAt`; no kind of its own, the bit tells a client that it may send them; granted to peers from other accounts too, for the intents inside the session they were given) |
| 24 | `SHARING` (sharing with other accounts: allows `SharingStatusRequest` and `SharingStatus`, with bit 27 `SharingStatus2`, and with bits 27 and 28 `SharingStatus3`; never granted to a peer from another account) |
| 25 | `ROSTER` (who is attached: allows `Roster`; granted to peers from other accounts too) |
| 26 | `WHERE_AM_I` (the which-pane question without window hand-over: allows `WhereAmI`, `Here` and `Nowhere`, as `PROMOTE` does) |
| 27 | `ACCOUNT_IDS` (accounts named by the system's own identifier, a uid or a Windows security identifier, in the sharing status: with bit 24 it allows `SharingStatus2`; never granted to a peer from another account) |
| 28 | `SHARE_APPLIED` (the list the daemon applied, in the sharing status: with bits 24 and 27 it allows `SharingStatus3`; never granted to a peer from another account) |
| 29 | `MOVE_IN` (bring here: allows `MoveIn`, `MovedIn`, `SessionMerged` and `BreakPane`; never granted to a peer from another account) |
| 30 | `SHOWN` (who shows a session: allows `ClientPlace`, `SessionShown`, `RaiseView`, `RaiseDone` and `RaiseAsked`) |
| 31 | `HOST_STATS` (figures of the session's machine: allows `StatsSubscribe`, `StatsUnsubscribe` and `HostStats`) |
| 32 | `CONFIG_STATE` (whether the daemon could read its config file: allows `ConfigWatch` and `ConfigState`; never granted to a peer from another account) |
| 33 | `REMOTE_MARKS` (panes connected with ssh: allows `IntentSsh` and `LayoutRemotes`; never granted to a peer from another account) |

`features::ALL_V1` stays bits 0 to 9. This build offers bits 0 to 14,
bits 16 to 23 and bits 27 to 33 on every platform, bit 15 and bit 24 on Linux,
macOS and Windows, where the hand-over endpoint and the shared socket (on
Windows the shared pipe) exist, and bits 25 and 26 on Linux and macOS,
where a process's ancestry is read and the roster is built
(`features::OFFERED`). Bit 14 allows `NotifyEpochAck`. Bit 13 adds no kind: a connection granted it may send
`ChannelOpen` (lane 4) with no attachment, and the daemon gives it a
channel-only client slot (mobile spec 18.1).
