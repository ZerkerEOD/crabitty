# WebSocket client profile (`crates/ws`)

The WebSocket client of the hosted channel (`docs/specs/supporter-services.md`
3.2, 8.2, 8.7), written from RFC 6455 alone. This file says exactly what the
client sends and what it accepts, so a server (the broker, or a test fake) can
be checked against it. Section numbers without a prefix are RFC 6455's.

## Handshake (4.1, 4.2.2)

The client writes exactly this request, then the caller's extra headers in
their order, then an empty line:

```text
GET <path> HTTP/1.1
Host: <host>
Upgrade: websocket
Connection: Upgrade
Sec-WebSocket-Key: <base64 of 16 fresh random bytes>
Sec-WebSocket-Version: 13
<name>: <value>            (caller's headers, e.g. Authorization)
```

- No `Origin`, no `Sec-WebSocket-Protocol`, no `Sec-WebSocket-Extensions`.
- Arguments are checked before anything is written: `host` non-empty visible
  ASCII without `/ ? # @ \`; `path` starts with `/`, visible ASCII without `#`;
  header names are RFC 7230 tokens and not one of the six the handshake writes
  (case-insensitive); values are visible ASCII, space and tab.

The response head (status line, header lines, the empty line) may be at most
**8 192 bytes** including its final CRLF CRLF (`MAX_RESPONSE_HEAD`); more is
`TooLarge` and at most one further 4 KiB read is made past the cap. The parse
is strict:

1. Every line ends with CRLF; a bare CR or LF anywhere fails.
2. Status line: `HTTP/1.1 ` + three digits + (end, or a space and a reason
   without control characters other than HTAB).
3. A status other than 101 fails with `Status(code)`; the rest of the head is
   not looked at and **no redirect is followed**.
4. With 101, each header line: no leading space or tab (no folding), a colon,
   a non-empty token name, a value (optional whitespace trimmed) without
   control characters other than HTAB (bytes over 0x7F are allowed).
5. Every `Upgrade` header is `websocket` (case-insensitive) and there is at
   least one; some `Connection` header lists the token `Upgrade`
   (case-insensitive, comma-separated, possibly over several lines); there is
   exactly one `Sec-WebSocket-Accept` and it equals
   `base64(SHA-1(key ‖ "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"))` byte for byte;
   no `Sec-WebSocket-Extensions` or `Sec-WebSocket-Protocol` with a non-empty
   value.

Bytes received after the head are the first frames. The deadline is checked
before the request is written and before each read of the head; a read that
answers `WouldBlock` or `TimedOut` (a timeout the caller set on the socket) is
retried until the deadline, which then fails with a `TimedOut` I/O error.

## Frames (5)

Sent by the client:

- Always `FIN` set (the client never fragments), RSV bits clear, the mask bit
  set, the minimal length encoding, and a **fresh random 4-byte mask per
  frame** (5.3, from the system random source through aws-lc-rs).
- Data socket (`WsStream`): one binary message per `write`, 1 to 65 536 bytes
  (`MAX_MESSAGE`); an empty write sends nothing.
- Control socket (`WsText`): one text message per `send`, at most 4 096 bytes
  (`MAX_CONTROL_MESSAGE`); `ping` sends a ping with an empty payload.
- Every frame is flushed when written. A write that fails part-way ends the
  connection (the frame boundary is lost).

Accepted from the server (anything else fails the connection after a close
frame with the code shown):

| Rule | Close code |
|---|---|
| Masked frame (5.1) | 1002 |
| RSV1, RSV2 or RSV3 set (no extension is negotiated) | 1002 |
| Reserved opcode (0x3-0x7, 0xB-0xF) | 1002 |
| Control frame with `FIN` clear or a payload over 125 bytes | 1002 |
| Non-minimal length (16-bit form under 126, 64-bit form under 65 536) or a 64-bit length with its top bit set | 1002 |
| A frame whose length is over the socket's cap: refused from its header, before any payload is read | 1009 |
| A message whose fragments together exceed the cap | 1009 |
| Continuation without a message, or a new data frame inside a fragmented message | 1002 |
| Data socket: a text message | 1002 |
| Control socket: a binary message | 1002 |
| Control socket: a text message that is not UTF-8 (checked on the whole message, so a character may span fragments) | 1007 |
| Close with a one-byte payload, or a code outside 1000-1003, 1007-1014, 3000-4999 | 1002 |
| Close whose reason is not UTF-8 | 1007 |

Caps: data socket 65 536 bytes per message (`MAX_MESSAGE`), control socket
4 096 bytes per message (`MAX_CONTROL_MESSAGE`). Control frames may come between
the fragments of a message. Empty data frames and messages are accepted and
carry nothing.

- **Ping** is answered at once with a pong carrying the same payload (unless
  the client already sent a close). **Pong** is ignored.
- **Close** from the server is answered with a close echoing its status code
  (or with an empty close when it had none), once. On the data socket a close
  with 1000, 1001 or no code reads as the end of the stream; any other code
  fails the read with `Closed(code)` (the broker's 1013 and 4429, spec 8.4 and
  8.6, reach the caller this way). On the control socket every close answers
  `Closed(code)` (1005 for none).
- The end of the TCP stream at a frame boundary reads as the end of the stream
  on the data socket and as an `UnexpectedEof` error on the control socket;
  inside a frame it is always `UnexpectedEof`.
- Dropping a stream or text socket sends a close with 1000 if no close was
  sent or received yet (best effort; the caller should set a write timeout if
  a blocked socket must not hold the drop).

The receive buffer holds at most one frame's header and capped payload plus
one 16 KiB read; the only allocation sized by the peer is a frame's payload,
made once all of it has arrived and only if it is within the cap.

## Split halves (full duplex; added at J1)

`WsStream::into_halves` (the underlying stream is a `TcpStream`: two clones
of the socket and a third for the shutdown) and `WsStream::into_halves_with`
(the caller divides any other stream, for example the outer `wss` TLS) give a
`WsReader`, a `WsWriter` and a `WsShutdown`, so the inner TLS
(`crabitty_session_tls::Duplex { reader, writer, shutdown }`) can read and
write on two threads at once. On the wire nothing changes:

- The sending side (the write half of the stream and the "close sent" state)
  is shared behind one lock held for exactly one whole frame, so frames never
  interleave; a frame that fails half-written ends the connection for both
  halves.
- The reader answers a ping without waiting for the writer: it leaves the
  pong in a slot (a newer ping replaces an unsent answer, 5.5.3) and sends it
  itself only when the sending side is free; whoever holds the sending side
  sends a waiting pong before and again right after letting go. A writer that
  never pauses therefore sends the pong between two of its frames.
- The reader answers the peer's close (echoing the code) through the shared
  side; the writer's next write then fails with `BrokenPipe`. The writer's
  `close(code)` sends a close; the peer's answer ends the reader's stream
  (`Ok(0)` for 1000, 1001 or none, `Closed(code)` otherwise).
- A protocol failure the reader meets (close 1002, 1007 or 1009 sent) or a
  write failure ends both halves: each answers the same error from then on.
- `WsShutdown::shutdown` shuts the socket down in both directions (a blocked
  read returns the end of the stream, a blocked write fails) and sends no
  close frame. Dropping both halves sends a close with 1000 if no close was
  sent or received and nothing failed (best effort).
- Bytes and a half-received message buffered before the split go to the
  reader.

`ws_frames` covers the reader half (selector bit 7, byte-stream view).

## Fuzzing

`fuzz/` holds the cargo-fuzz targets `ws_frames` (bytes a server sends after
the handshake, through the decoder and both socket views) and `ws_handshake`
(a whole server answer, head and first frames, with the fixed key
`fuzz::FUZZ_KEY`). The first input byte selects the decode cap, the text view,
read stalls, the read size and (`ws_frames`) the split halves. `tests/fuzz_replay.rs` replays `fuzz/seeds/`
and `fuzz/regressions/` on stable.
