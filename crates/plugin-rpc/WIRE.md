# Service plugin wire protocol, version 1

The byte-level contract between the host and a service-tier plugin
(`docs/specs/plugins.md` section 8, ADR 0114 and its amendments). Written so
that a second implementation (the Go SDK, with `encoding/binary` and the
standard library only) can be built from this page and checked against the
golden fixtures in `tests/fixtures/`. The Rust implementation is this crate;
where they disagree, the fixtures decide and this page is fixed.

All multi-byte fixed-width integers are **little-endian**. "LEB128" means the
variable-length encoding of section 5.1.

## 1. Channel

One pre-connected duplex byte stream per plugin process, inherited at start.
Nothing listens and nothing has a name.

| Platform | What the plugin gets | Environment variable |
|---|---|---|
| Linux (Unix) | a connected `AF_UNIX` `SOCK_STREAM` socket at descriptor 3 | `HERMITTY_RPC_FD=3` |
| Windows | two anonymous pipe handles: one to read from the host, one to write to it | `HERMITTY_RPC_HANDLES=<read>,<write>` (decimal handle values) |

(`HERMITTY` is the brand's `ENV_PREFIX`.) The environment is otherwise empty
on Linux. Standard input is empty (`/dev/null`, `NUL`); standard output and
standard error go to the plugin's log, never to the protocol. On Windows the
two directions are separate pipes because a synchronous pipe handle
serialises a blocked read with every write.

A plugin adopts the channel once, at start, and answers the hello (section
3.2) before anything else. End of stream means the peer is gone.

## 2. Frames

Every byte on the channel belongs to a frame:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `length`: payload bytes, `u32`, at most 1 048 576 (1 MiB) |
| 4 | 4 | `channel`: `u32`; 0 is control, odd ids are host-initiated calls, even ids (not 0) plugin-initiated calls |
| 8 | 1 | `flags` |
| 9 | `length` | payload |

Flags (bits):

| Bit | Name | Meaning |
|---|---|---|
| `0x01` | `OPEN` | first frame of a request (opens the channel) |
| `0x02` | `END` | last frame of a message |
| `0x04` | `RESET` | the sender abandons the call on this channel; nothing more follows on it |
| `0x08` | `HANDLE` | a descriptor accompanies this frame (section 4.4) |

A receiver rejects, without buffering the payload: a `length` over 1 MiB, and
any flag bit outside `0x0f`. A stream that ends inside a frame is an error.
The host kills a plugin on any protocol error.

## 3. Control channel (channel 0)

### 3.1 Encoding

One control message per frame, `flags` 0, payload at most 65 536 bytes. The
payload is a **tag byte** followed by the message's fields in order:

- `u16`, `u32`, `u64`: fixed width, little-endian;
- `string`: `u32` byte length (at most 1024), then that many bytes of UTF-8;
- `list<string>`: `u32` count (at most 256), then the strings.

Bytes after the last field are an error. These lengths are **fixed-width**,
unlike the LEB128 lengths of call payloads (section 5).

| Tag | Message | Direction | Fields |
|---|---|---|---|
| 1 | `Hello` | host → plugin | `protocol: u16`, `api: string`, `granted: list<string>`, `nonce: u64` |
| 2 | `Ready` | plugin → host | `protocol: u16`, `api: string`, `sdk: string`, `nonce: u64` |
| 3 | `Ping` | host → plugin | `value: u64` |
| 4 | `Pong` | plugin → host | `value: u64` (the ping's) |
| 5 | `Cancel` | either | `channel: u32` |
| 6 | `Shutdown` | host → plugin | (none) |

A message in the wrong direction is a protocol error.

### 3.2 Life of a connection

1. The host sends `Hello`: `protocol` 1; `api`, the WIT package version it
   implements (`1.0.0-draft.1`); `granted`, the plugin's capabilities as
   manifest strings, fixed for the life of the process; a random `nonce`.
2. The plugin answers `Ready` within **5 s**: `protocol` 1 (protocol versions
   must be equal), `api` the version it was built for (the host accepts it by
   the manifest's API range rule), `sdk` a free-form `name/version` for logs
   (`go/0.1.0`), the same `nonce`. Anything else, or nothing in time, and the
   host kills the process.
3. The host sends `Ping` every **5 s** with an increasing value; the plugin
   answers `Pong` with the same value within **2 s**, also while it is busy
   with a call (it must keep reading the channel). A missed pong kills it.
4. `Shutdown`: the plugin finishes (or abandons) its work and exits within
   **2 s**; after that the host kills it.
5. `Cancel(c)`: the sender abandons call channel `c` (as `RESET` does).

## 4. Calls

### 4.1 Channels and messages

A call is one **request message** and one **response message** on the same
channel. The caller picks a channel id of its parity it has never used on
this connection: the host 1, 3, 5, ...; the plugin 2, 4, 6, .... A message is
the concatenation of the payloads of consecutive frames on its channel: the
request's first frame carries `OPEN`, every message's last frame carries
`END` (a one-frame request has `OPEN|END`), and the frames in between carry
neither. A message is at most 17 MiB (17 825 792 bytes); at most 64 calls are
open in each direction. Frames of different channels may interleave.

Either side may send a frame with `RESET` (payload empty) on an open channel
to abandon it; the other side then sends nothing more on it and drops what it
had.

### 4.2 Request payload

```
name: string (LEB128 length, then UTF-8)   e.g. "fs.open"
arguments: each parameter in order, value-encoded (section 5)
```

Names are `<interface>.<function>` with the WIT spelling: lowercase ASCII,
digits, `-` and `.`, 1 to 64 bytes.

### 4.3 Response payload

```
status: u8
  0 = returned: the function's result value follows (nothing for a
      function without a result)
  1 = failed: a string (LEB128 length, UTF-8) saying why the callee could
      not run the call at all: unknown function, malformed arguments
```

A WIT `result<_, error>` that is an error is still status 0: the function
ran and returned its error.

### 4.4 Descriptors (`HANDLE`)

`fs.open` hands the plugin an open file:

- **Linux**: the host sends the response's last frame (flags `END|HANDLE`)
  with one descriptor as `SCM_RIGHTS` ancillary data in the same `sendmsg`.
  The receiver uses `recvmsg` (with `MSG_CMSG_CLOEXEC`) for every read,
  queues received descriptors in arrival order and gives the first queued
  one to each `HANDLE` frame once that frame is complete. The `u32` in
  `ok(u32)` is 0 and is ignored. Plugins never send descriptors to the host.
- **Windows**: the host duplicates the handle into the plugin process; the
  `u32` in `ok(u32)` is its value. `HANDLE` is not set.

## 5. Value encoding (call payloads)

The component-model value encoding as wRPC defines it (verified byte for byte
against `wrpc-transport` 0.30.0, ADR 0114 amendment of 2026-11-16).

### 5.1 LEB128

Unsigned (`u16`, `u32`, `u64`, lengths, case indices): seven bits per byte,
least significant group first, high bit set on every byte except the last.
`300` = `ac 02`. At most 3 / 5 / 10 bytes for `u16` / `u32` / `u64`; a value
over the type's range is an error. Go's `binary.AppendUvarint` and
`binary.Uvarint` implement exactly this (check the byte limit yourself).

Signed (`s32`, `s64`): two's complement, seven bits per byte, the last byte's
bit 6 is the sign. **Not** zigzag: Go's `binary.Varint` is a different
encoding and must not be used. `-1` = `7f`, `-129` = `ff 7e`, `64` = `c0 00`.

```
encode(v):                        decode(bytes):
  loop                              result = 0; shift = 0
    b = v & 0x7f                    loop
    v = v >> 7   (arithmetic)         b = next byte
    if (v == 0 and b & 0x40 == 0)     result |= (b & 0x7f) << shift
       or (v == -1 and b & 0x40 != 0) shift += 7
      emit b; stop                    if b & 0x80 == 0: break
    emit b | 0x80                   if b & 0x40 != 0: result -= 1 << shift
                                    check the range of the type
```

### 5.2 Types

| WIT | Bytes |
|---|---|
| `bool` | one byte, 0 or 1 (other values are errors) |
| `u8` | one byte |
| `u16`, `u32`, `u64` | unsigned LEB128 |
| `s32`, `s64` | signed LEB128 |
| `string` | `u32` LEB128 byte length, then UTF-8 (invalid UTF-8 is an error) |
| `list<T>` | `u32` LEB128 element count, then the elements (`list<u8>`: the raw bytes) |
| `record`, `tuple` | the fields in declaration order, nothing between |
| `enum` | `u32` LEB128 case index |
| `flags` (at most 8 flags) | one byte: bit *i* (value `1 << i`) is the *i*-th flag in declaration order |
| `variant` | `u32` LEB128 case index, then that case's payload, if it has one |
| `option<T>` | `00` (none) or `01` then `T` |
| `result<T, E>` | `00` then `T` if any (ok), or `01` then `E` if any (err) |

A decoder never trusts a length beyond the bytes left in the message.

### 5.3 The types used in Phase 4

From `crates/plugin-api/wit/` (case indices count from 0 in declaration
order):

| Type | Layout |
|---|---|
| `error` (variant) | 0 `denied(string)`, 1 `invalid(string)`, 2 `gone`, 3 `limited`, 4 `quota`, 5 `cancelled`, 6 `unsupported(string)`, 7 `other(string)` |
| `open-mode` (enum) | 0 `read`, 1 `write`, 2 `append` |
| `key-value` | `key: string`, `value: string` |
| `command` | `program: string`, `args: list<string>`, `env: list<key-value>`, `stdin: list<u8>`, `timeout-ms: u32` |
| `output` | `code: option<s32>`, `stdout: list<u8>`, `stderr: list<u8>`, `timed-out: bool` |
| `activation` | `reason: string`, `api-version: string`, `host-version: string`, `granted: list<string>`, `restored-state: option<list<u8>>` |
| `action-context` | `window: option<u64>`, `pane: option<u64>` |

Every other type of the `plugin` world (`pane-info`, `event`, `ui-event`, `prompt`,
`list-row`, `field`, `field-kind`, `net.request`, ...) is encoded the same way from its WIT
declaration. The host's encoder is `plugin-host::service_calls`; `events.kinds` is the one
`flags` type (`panes` = 1, `pane-state` = 2, `commands` = 4, `output` = 8, `bell` = 16,
`settings` = 32, `appearance` = 64, `recording` = 128).

### 5.4 Functions in Phase 4

| Name | Called by | Arguments | Result |
|---|---|---|---|
| `fs.open` | plugin | `path: string`, `mode: open-mode` | `result<u32, error>` (+ descriptor, 4.4) |
| `fs.stat` | plugin | `path: string` | `result<tuple<u64, u64, bool>, error>` |
| `fs.replace` | plugin | `path: string`, `contents: list<u8>` | `result<_, error>` |
| `process.run` | plugin | `command: command` | `result<output, error>` |
| `fs.list-dir` | plugin | `path: string` | `result<list<string>, error>` (added in the final Phase 4 integration) |
| `fs.replace-if` | plugin | `path: string`, `contents: list<u8>`, `expected-sha256: string` | `result<bool, error>` (same) |
| `process.has-askpass` | plugin | (none) | `bool` (same) |
| `guest.activate` | host | `info: activation` | `result<_, string>` |
| `guest.deactivate` | host | (none) | (none) |
| `guest.run-action` | host | `id: string`, `argument: option<string>`, `context: action-context` | `result<_, string>` |
| `guest.on-events` | host | `batch: list<event>` | (none) |
| `guest.on-timer` | host | `id: u64` | (none) |
| `guest.on-ui` | host | `event: ui-event` | (none) |
| `guest.save-state` | host | (none) | `option<list<u8>>` |
| `links.on-uri` | host | `uri: string` | `result<_, string>` (optional: a plugin without it answers `failed`) |

The plugin may call every function of the `plugin` world's imports with the
same envelope and its WIT signature: `log.write`, `terminal.list-panes`,
`terminal.pane`, `terminal.read-rows`, `terminal.send-text`, `terminal.open`,
`terminal.focus`, `profiles.set-profiles`, `events.subscribe`, `ui.notify`,
`ui.set-status`, `ui.open-prompt`, `ui.close-prompt`, `ui.show-text-panel`,
`ui.show-list-panel`, `ui.show-form-panel`, `ui.close-panel`,
`ui.choose-file`, `palette.set-entries`, `storage.get`, `storage.set`,
`storage.delete`, `storage.keys`, `storage.read-file`, `storage.write-file`,
`storage.append-file`, `storage.remove`, `storage.list-dir`, `files.read`,
`files.write`, `secrets.get`, `secrets.set`, `secrets.delete`, `net.fetch`,
`clipboard.write-text`, `clipboard.read-text`, `timers.start`,
`timers.cancel`, `settings.get-all` (the list is
`plugin_rpc::api::names::PLUGIN_WORLD`). The host runs them with the same
checks as a component's calls; a capability that is not granted is the
function's `error::denied`, status 0. An unknown name is status 1.

Calls the plugin makes while it handles a host call are allowed (the host
serves them on other threads), and a plugin keeps answering pings while it
waits for their replies.

## 6. Worked examples

`Hello{protocol 1, api "1.0.0-draft.1", granted ["fs.read:~/.ssh/config",
"process.spawn:ssh"], nonce 0x0123456789abcdef}` (`control-hello.hex`):

```
01                      tag 1 (Hello)
01 00                   protocol 1 (u16 LE)
0d 00 00 00             api length 13 (u32 LE)
31 2e 30 ... 2e 31      "1.0.0-draft.1"
02 00 00 00             2 capabilities (u32 LE)
15 00 00 00  66 73 ...  21 bytes "fs.read:~/.ssh/config"
11 00 00 00  70 72 ...  17 bytes "process.spawn:ssh"
ef cd ab 89 67 45 23 01 nonce (u64 LE)
```

Request `fs.open("~/.ssh/config", read)` on plugin channel 2
(`frame-request-fs-open.hex`):

```
17 00 00 00             payload length 23
02 00 00 00             channel 2
03                      OPEN|END
07 66 73 2e 6f 70 65 6e name: LEB128 length 7, "fs.open"
0d 7e 2f ... 69 67      path: LEB128 length 13, "~/.ssh/config"
00                      open-mode.read
```

Its response, with the descriptor beside it (`frame-response-fs-open.hex`):

```
03 00 00 00  02 00 00 00  0a    length 3, channel 2, END|HANDLE
00                              status: returned
00 00                           result ok, u32 0
```

## 7. Fixtures

`tests/fixtures/*.hex`: `#` starts a comment to the end of the line; the rest
is pairs of hex digits with any whitespace between pairs. Each file is one
byte string; its first comment line says what it encodes. `tests/golden.rs`
checks the Rust encoder and decoder against them. Files: `control-*` (every
control message), `frame-*` (whole frames), `request-*` and `response-*`
(call payloads), `value-integers`.

## 8. Versioning

`protocol` is 1. Any change to sections 2 to 5 bumps it, and both sides
require equality. Adding functions (new names) is not a wire change; the
WIT API version in `Hello`/`Ready` governs which functions exist.
