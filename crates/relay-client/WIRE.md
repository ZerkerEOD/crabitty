# Relay protocol, client side: wire format

What this crate puts on the wire and accepts from a relay. Sources: the Phase 5 relay protocol
(`docs/specs/remote-sessions.md` 15.3 and 15.3.1, normative for everything Phase 5 defined, not
repeated here) and the hosted relay additions of `docs/specs/supporter-services.md` 10.1 to 10.4.
Where the specification leaves a byte open, this file fixes it for the Rust side; the Go relay
(`internal/relay` in the services repository) implements the same, and the shared vectors below
are how the two sides prove it. The specification wins where this file disagrees until one of them
is amended.

`PROTOCOL_CONTEXT` and `<Brand>` are the brand constants (`hermitty_brand::PROTOCOL_CONTEXT`,
`PROTOCOL_HEADER_PREFIX`); the examples show them as `hermitty` and `Hermitty`.

## Encodings
As Phase 5 (15.3.1): base64url without padding, strict; ids, handles, push ids and collapse ids as
lowercase hex (uppercase refused); JSON numbers non-negative integers that fit `u64`; request
bodies strict JSON (unknown fields refused by the relay); answers checked against a size cap, a
nesting cap of 3, and their exact shape (unknown, repeated, missing and `null` fields refused,
except where an optional field is named below). Errors are `{"error": <code>}` and never echo
request content.

## Context strings (27.2.2)
| Use | Bytes |
|---|---|
| request signature | `PROTOCOL_CONTEXT ‖ " relay request v1"` (Phase 5) |
| enrolment proof, token or grant | `PROTOCOL_CONTEXT ‖ " relay enroll v1"` (Phase 5) |
| `K_push` (HKDF info) | `PROTOCOL_CONTEXT ‖ " push key v1"` |
| `K_collapse` (HKDF info) | `PROTOCOL_CONTEXT ‖ " push collapse v1"` |
| push payload AAD prefix | `PROTOCOL_CONTEXT ‖ " push v1"` |

HKDF `info` is the context alone (no `0x00` after it); signed bytes and AADs add `0x00` after the
context.

## Grant enrolment (10.1)
`POST /v1/enroll`, unsigned (as Phase 5), headers:

```
Authorization: Grant <relay grant token>
Content-Type: application/json
```

- The scheme is sent exactly as `Grant`, one space, then the token (spec 9.2: two base64url parts
  joined by one `.`, at most 2 048 bytes). The client checks only this outer form; the grant crate
  parses grants. A grant never appears in `Debug` of a request (`Authorization` and `<Brand>-Grant`
  values are hidden) or in an error text.
- Body: the Phase 5 body `{"key": <SEC1 point>, "pop": <signature>, "interval_s": n,
  "deadline_s": n}`.
- `pop` = ECDSA P-256 over `PROTOCOL_CONTEXT ‖ " relay enroll v1" ‖ 0x00 ‖ SHA-256(grant token
  bytes) ‖ point (65)` (the Phase 5 formula with the grant in the token's place).
- Answer: the Phase 5 `201 {"daemon", "min_interval_s", "relay_time"}`, the key id checked to be
  the sender's. `401 unauthorized` for a grant that does not verify, names another service or
  subject, or has expired; `402 not_entitled` for a refused (deny-listed) subject.

Example (fixture key 1 and the fixture grant of `hosted_samples.json`): the proof bytes begin
`6865726d697474792072656c617920656e726f6c6c20763100` (context and `0x00`), then
`01e39b08d81d37b0938fcaa7d08f48c8f3e82020ee66142779eaefd27eafdd13` (SHA-256 of the grant), then
the point `046b17d1…`.

## Grant renewal (10.1)
Signed request, daemon role: `PUT /v1/daemon/grant`, body `{"grant": <token>}`, answer `204`.
**Decided here:** the success status (`204`, as every Phase 5 write without an answer body) and
that a renewed grant ends `lapsed` at once. `401 unauthorized` for a grant that does not verify for
this daemon.

## Lapse and the answer additions (10.1, 9.8)
- New error codes: `lapsed` (402), `not_entitled` (402), and for push sends `gone` (410).
- `GET /v1/inbox` answers gain one optional field:

```json
{"notices":[],"next":0,"service_ends":[{"handle":"0123456789abcdef0123456789abcdef","ends_ms":1800604800000}]}
```

  **Decided here:** each entry has exactly `handle` (32 lowercase hex) and `ends_ms` (Unix ms, the
  relay's clock); at most 256 entries (one per watch a device can hold); a handle at most once; the
  field absent or `[]` when nothing ends, never `null`. Every answer carries the whole current list:
  a held watch not named has no end (its daemon renewed). The relay lists a watch from 24 h before
  its daemon's grant expires.

## Push registration (10.3)
Signed requests, **device role** (the device key signs; the relay's seq per key and role applies):

```
POST /v1/push
<Brand>-Key / -Seq / -Time / -Signature      (Phase 5)
<Brand>-Public-Key: <base64url of the device's 65-byte SEC1 point>
<Brand>-Grant: <the device's relay grant>     (only when the caller has one: static/remote)
Content-Type: application/json

{"provider":"unifiedpush","token":"https://push.example/up/abc123"}
```

- **Decided here:** every device push request carries `<Brand>-Public-Key` (as the sync server's
  requests do, 11.4 amended at J1): the relay may never have seen the device key (Phase 5 learns
  device keys only from watches). `<Brand>-Key` must be its key id. The signed bytes are the Phase 5
  ones (method, target, seq, time, body); neither extra header is signed (the residual of 11.4).
- `provider` is `fake`, `unifiedpush`, `apns` or `fcm`; `token` 1 to 4 096 bytes of printable
  ASCII without spaces (the relay applies its address policy to `unifiedpush` tokens).
- Answer `201 {"push_id": <32 lowercase hex>}` (exactly that field).
- `DELETE /v1/push/{push_id}` with the same extra headers (no body) → `204`; `404 not_found`
  (another device's or an unknown registration) counts as deleted on the client.

## Push send (10.3)
Signed request, **daemon role**: `POST /v1/push/{push_id}/send`

```json
{"sealed":"<base64url, 29 to 640 bytes>","collapse":"b58065cee81178f85b6b2b9da1bfa161"}
```

- `collapse` is optional (absent, never `null` or empty) and is 32 lowercase hex.
- Answers: `202` (empty body) accepted; `410 {"error":"gone"}` the provider token is dead and the
  registration is gone (the daemon drops the target); `429 limited`; `402 lapsed` for a daemon past
  its grant; `404 not_found` for an unknown `push_id`; `503 {"error":"unavailable"}` when the
  provider asked to retry later or the provider named by the registration is disabled at this
  relay (the Go relay's `internal/relay/WIRE.md`; documented at J2). A `410` without the `gone`
  code is an error, not a dead target. The client has no code of its own for `unavailable`: it
  reads it as `RelayError::Relay { status: 503, code: Unknown }`, keeps the target and the
  event, and the sender (SERVICES) retries at its next delivery; it never drops a target on 503.
- A deny-listed subject (its grant subject on the relay's deny list) is answered `402
  {"error":"not_entitled"}` (`ErrorCode::NotEntitled`); the sync service answers `401
  unauthorized` for the same case (both kept as built, J2).
- The client refuses before sending a `sealed` that is not `0x01`-framed or over 640 bytes.

## Keys and the payload (10.2, 10.3)
- `K_push = HKDF-SHA256(ikm = K_notify(epoch), salt = empty, info = PROTOCOL_CONTEXT ‖ " push key
  v1", L = 32)`.
- `K_collapse = HKDF-SHA256(K_notify(epoch), empty, PROTOCOL_CONTEXT ‖ " push collapse v1", 32)`;
  `collapse = HMAC-SHA256(K_collapse, session id as UTF-8)[0..16]`. Never `K_push`.
- `sealed = 0x01 ‖ nonce (12 random) ‖ ChaCha20-Poly1305(K_push, nonce, plaintext, aad =
  PROTOCOL_CONTEXT ‖ " push v1" ‖ 0x00 ‖ push_id (16 bytes))`, the crypto crate's `seal` framing.
- Plaintext, at most 512 bytes, members in this order:

```json
{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"command.finished","session":"build","title":"make finished","at":1800000000000}
```

  **Caps decided here** (the specification fixes only `session` ≤ 64 B, `title` ≤ 80 B and the
  512-byte total): `id` exactly 26 characters of Crockford base32, uppercase, first character `0`
  to `7` (a ULID); `kind` 1 to 64 bytes of printable ASCII without space, `"` or `\` (an event type
  of the notification spec, `plugin:<id>/<name>` included); `session` and `title` without control
  or bidirectional-formatting characters (the sealer strips them and clips at a character
  boundary); `at` Unix ms. The receiver refuses a plaintext that breaks any cap and ignores unknown
  members (members are only added within version 1, as for sealed notices); `v` must be 1. The
  largest payload the caps allow stays under 512 bytes even with every character JSON-escaped.

Example (`push_vectors.json`, payload 0): `K_notify` = 32 zero bytes, `K_push` =
`fb3bc8331e30fcface7ddbb463c04ce1e2b7aff50d6d49447ac6e8e4e142a209`, `K_collapse` =
`476d3fe69c75cd6b7de05f81b55ccf4d170a49940345f5eb7eff77573ecec2c1`, collapse of `s1` =
`4e434a091c4e8a49cad15929ac12e5d9`; push id and nonce all zeros; AAD
`6865726d6974747920707573682076310000000000000000000000000000000000`; sealed begins
`AQAAAAAAAAAAAAAAAM3azUZI`.

## Receiving (10.3, 10.4)
- A delivered body (after the transport's base64url) whose first byte is `0x01` is a sealed
  payload (at most 541 bytes: 512 + framing); a body starting `{` must be exactly
  `{"v":1,"notice":<base64url sealed notice>,"handle":<32 hex>}` (10.4, the relay's dead-man's-switch
  notice, opened with the watch's `K_notify` as in Phase 5); anything else is dropped.
- Trial decryption: the device tries the `K_push` of the current and the previous epoch of each
  paired daemon, current first, at most 128 keys in all (**decided here:** a receiver holds at most
  64 daemons and refuses a 65th; `open_push` never tries a key past the 128th).
- **Decided here:** a payload is dropped when its `at` is more than 24 h before the device's clock
  (spec) or more than 10 minutes after it (clock skew allowance), or when its `id` was accepted
  before. Ids are remembered while their event is younger than 24 h, at most 4 096 (the oldest are
  forgotten first beyond that).

## Shared vectors (27.2.4; `tests/fixtures/`)
Every key, seed and nonce in them is a throw-away fixture, marked so in each file.

`push_vectors.json` (written and checked by `tests/hosted_samples.rs`):

| Member | Content |
|---|---|
| `format`, `generator`, `warning` | `"<PROTOCOL_CONTEXT> push vectors v1"`, the writer, the throw-away note |
| `contexts` | `push_key`, `push_collapse`, `push_aad`: the three context strings |
| `keys[]` | `k_notify`, `k_push`, `k_collapse` (hex) |
| `collapse_ids[]` | `k_notify` (hex), `session_id` (string), `collapse_id` (32 hex) |
| `payloads[]` | `k_notify`, `k_push`, `push_id`, `nonce`, `aad` (hex); `payload` {`id`, `kind`, `session`, `title`, `at_ms`}; `plaintext` (the exact JSON text); `sealed` (base64url); `send_body` (the exact send body with the collapse id of `payload.session` under that `k_notify`) |
| `refused[]` | `reason`, `k_push` (the key tried), `push_id`, `sealed`: blobs a receiver must not open or must refuse after opening |

`hosted_samples.json` (the same test):

| Member | Content |
|---|---|
| `grant_key` | `seed_hex` (Ed25519 seed) and `public` (base64url) of the fixture grant key |
| `headers` | the four signed-request names, `grant`, `public_key`, `authorization_scheme` |
| `keys[]` | the Phase 5 fixture P-256 keys (`private_hex`, `point`, `key_id`) |
| `grants[]` | `svc`, `sub`, `iat`, `exp`, `token` signed by the fixture grant key |
| `enrolments[]` | `grant`, `point`, `proof_hex` (the exact bytes `pop` signs), `pop` (verify it), `headers`, `body` |
| `signed_requests[]` | `name`, `role`, `method`, `target`, `headers` (every header sent), `body` (text), `signed_bytes_hex`; verify each signature with the key named by `<Brand>-Key` |
| `answers[]` | `endpoint`, `status`, `body`, `accepted` (whether this client accepts it as that endpoint's answer or a known error), `meaning` |

ECDSA signatures are randomised, so these are cross-verification samples: regenerating changes the
signatures and nothing else (the test compares everything but them).
