# Pairing formats (normative)

Byte and text formats of this crate (`docs/specs/supporter-services.md` 4.2, 7, 11.3;
ADR 0113 4). The spec fixes their structure and wins where this file disagrees until it is
amended. Golden fixtures: `tests/fixtures/` (shared with later packages; the brand
constants are prepended by the tests, so no fixture carries the product name). The proof,
code and wrap fixtures were cross-checked when they were made by an independent
implementation (Python: the standard library's HMAC, pyca/cryptography's HKDF and
ChaCha20-Poly1305, and a Crockford encoder written from the published description).

Notation: `‖` concatenation; `CTX(s)` = `PROTOCOL_CONTEXT ‖ " " ‖ s` (the brand constant;
`hermitty_crypto::context::ctx`); base64url is RFC 4648 section 5 without padding, and a
decoder refuses padding and non-zero trailing bits (one spelling per value); hex is
lowercase.

## 1. Pairing URI (7.2)

```text
<PAIR_URI_SCHEME>:v1?d=<D>&n=<N>[&e=<E>][&b=<B>&t=<T>]&i=<I>&s=<S>&x=<X>&r=<R>[&j=<J>]
```

| Param | Value | Rule |
|---|---|---|
| `d` | daemon key id, 16 bytes | base64url (22 characters) |
| `n` | daemon name | percent-encoded UTF-8, at most 64 bytes decoded, no C0/C1 control, DEL or bidirectional formatting character; may be empty |
| `e` | 1 to 4 direct endpoints, `,`-separated | each percent-encoded; decoded, an `ip:port` or `[ipv6]:port` socket address in Rust's canonical display form (no zone name, no leading zeros, compressed IPv6), port not 0, address not unspecified |
| `b` | broker URL | percent-encoded; a service URL (`https://`, or `http://` to loopback, private or link-local addresses) **without** credential, no query or fragment |
| `t` | broker ticket, 106 bytes (8.4) | base64url (142 characters); version 1, known flags only (the signature is checked by the daemon, not the parser) |
| `i` | invitation id, 16 bytes | base64url |
| `s` | invitation secret, 32 bytes | base64url (43 characters) |
| `x` | expiry, Unix ms | decimal `u64`, no sign, no leading zero (`0` itself allowed) |
| `r` | role | `ro`, `rw` or `ad` |
| `j` | join secret, 32 bytes (11.3) | base64url; only from a device that holds `K_sync`; always last |

- The scheme and `:v1?` match exactly (case-sensitive); parameters appear in the order
  above, each at most once, with no other parameter, no empty `&` and `=` in every part.
- `e` or `b`+`t` must be present (both may be); `b` and `t` go together.
- Percent-encoding is canonical: RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`)
  literal, every other byte `%` and two **upper-case** hex digits; an escaped unreserved
  character, a lower-case escape or a raw reserved character is refused.
- At most 1 024 bytes (`MAX_URI`), checked before anything is parsed.
- The parser accepts exactly what the encoder (`Display`) writes: for every accepted `s`,
  `PairUri::parse(s)?.to_string() == s` (a property of the `pair_uri` fuzz target).
- **Join secret appended by a device:** the daemon builds the URI (`Invitation.uri`); an
  admin device that deposits a join wrap appends `&j=<43 characters>` (46 bytes). The
  result must still fit 1 024 bytes, so a daemon keeps `Invitation.uri` within 978 bytes.

## 2. Re-join URI (11.3)

```text
<PAIR_URI_SCHEME>:v1?k=join&m=<M>&i=<I>&j=<J>&x=<X>
```

`k` is literally `join`; `m` the sync service URL, percent-encoded, a service URL without
credential (rules of `b`); `i` the mailbox id (16 bytes, base64url); `j` the join secret
(32 bytes); `x` the expiry as in 1. All required, in this order, nothing else; at most
1 024 bytes. Neither form parses as the other.

## 3. Short code (7.6) and recovery code (11.3)

Crockford Base32 (Douglas Crockford, "Base 32", crockford.com/base32): symbols
`0123456789ABCDEFGHJKMNPQRSTVWXYZ` for 0 to 31, check symbols `*~$=U` for 32 to 36.

- The payload bytes form a big-endian bit string, padded at the end with zero bits to a
  multiple of 5; each symbol carries 5 bits, most significant first.
- The check symbol, always present and last, is the value of the data symbols as written
  (pad bits included) modulo 37. Because 37 is prime and larger than 32, every single-symbol
  substitution and every transposition of two adjacent different data symbols is detected.
- Written in upper case in groups of five joined by `-`.
- Decoding: case-insensitive; `I`, `i`, `L`, `l` read as `1` and `O`, `o` as `0`; hyphens
  ignored wherever they are; nothing else (spaces are refused: the command line trims its
  input); exactly the right number of symbols; `*~$=U` only in the check position; non-zero
  pad bits refused (one spelling per value); input length capped before decoding (80 bytes
  for a short code, 200 for a recovery code).

| Code | Payload | Bits | Symbols with check | Shape |
|---|---|---|---|---|
| short | `inv_id[0..4] ‖ secret (16)` | 160 | 33 | `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXX` |
| recovery | `ns (16) ‖ epoch (u32 BE) ‖ K_sync (32)` | 416 (+4 pad) | 85 | 17 groups of five |

## 4. Proof and signed statements (7.3, 7.4, 7.7)

| Item | Bytes |
|---|---|
| pairing proof | `HMAC-SHA256(secret, CTX("pair v1") ‖ 0x00 ‖ inv_id (16) ‖ device SEC1 (65) ‖ exporter("pair v1", 32))`; `secret` is the 32-byte invitation secret (URI), or its first 16 bytes in the short form below; compared in constant time (`pair_proof_verify`) |
| SSH enrolment | ECDSA P-256 by the device key over `CTX("enroll ssh v1") ‖ 0x00 ‖ nonce (32) ‖ daemon key id (16) ‖ device SEC1 (65)` |
| device rotation | by the **new** key over `CTX("rotate-device v1") ‖ 0x00 ‖ daemon key id (16) ‖ old key id (16) ‖ new SEC1 (65) ‖ exporter("rotate v1", 32)` |
| daemon rotation | by the old **and** the next key over `CTX("rotate-daemon v1") ‖ 0x00 ‖ old key id (16) ‖ next key id (16)`; `daemon_rotation_verify` refuses equal keys |

**Short form** (7.6, as decided at wave 1): an invitation `(inv_id, secret)` is shown as the
short code of `inv_id[0..4] ‖ secret[0..16]` (`short_form`). The device sends
`PairRequest.inv_id = inv_id[0..4] ‖ 12 zero bytes` (`short_inv_id`) and proves with
`pair_proof(secret[0..16], that inv_id, …)` (`pair_proof_short`). The daemon matches its at
most 4 open invitations by the prefix and checks, for each candidate,
`pair_proof_short_verify` (the request's id equals the short id of the candidate's prefix
and the proof verifies under `secret[0..16]`, both in constant time). The full form is
unchanged; a full-form proof never verifies as a short one or the other way round (fixtures
`short_proofs`).

Proofs and ids are compared only through `hmac_verify` and `ct_eq`, never `==`.

Signatures are the fixed 64-byte `r ‖ s` form; a wire field of another length fails the
check. Key ids are `SHA-256(SEC1)[0..16]`.

## 5. Join wrap (11.3)

```text
key  = HKDF-SHA256(ikm = j, salt = none, info = CTX("sync join v1"), 32)
aad  = CTX("sync join v1") ‖ 0x00 ‖ aad_id        (inv_id at pairing, the mailbox id on re-join)
wrap = 0x01 ‖ nonce (12, random) ‖ ChaCha20-Poly1305(key, nonce, ns (16) ‖ epoch (u32 BE) ‖ K_sync (32), aad)
```

Exactly 81 bytes (`JOIN_WRAP_LEN`); anything else is refused before it is copied.

## 6. State files (4.2, 7.3)

Both files: strict JSON, version `"v": 1`, unknown fields refused at every level (missing
`null`-able fields read as `null`), at most 256 KiB (`FILE_MAX`), keys as base64url SEC1
(87 characters, a point on P-256) with their `key_id` (32 hex digits) required to match,
ids as 32 lowercase hex digits, names clean (no control or bidirectional formatting
characters), service URLs without credential. The writer refuses any model the reader
would refuse.

`devices.json` (daemon, `<state>/sessiond/`), exactly the layout of spec 4.2: at most 64
devices (no key twice), `platform` one of `linux windows macos ios android other`, `role`
one of `read-only read-write admin`, `added_by` a key id or `local` or `ssh`, names at most
64 bytes, `next_key` different from `key`; at most 256 `invitations_burned`, each
`{ "id": <32 hex>, "at_ms": u64 }` (the time it was burned; on every load and every burn the
daemon drops the entries older than one day, then the oldest beyond 256; J1), and 1 024
`denied_tickets` (expired ones pruned; never dropped while live). Added in Phase 7: `epoch_unacked:
true` on a device entry (supporter-services 10.2 "Hand-over": the device has not acknowledged
its current `K_notify` epoch, which is sealed with the previous one until it does), written only
while set, so a file without it stays the earlier format.

`daemons.json` (device, `<state>/device/`), our layout (the spec fixes only the discipline):

```text
{ "v": 1,
  "daemons": [ { "key": <base64url SEC1>, "key_id": <32 hex>, "next_key": <base64url SEC1>|null,
                 "name": <≤ 255 B, clean>, "endpoints": [ <≤ 255 B printable ASCII> ],   // ≤ 4
                 "broker": { "url": <service URL>, "routing_id": <32 hex> }|null,
                 "role": "read-only"|"read-write"|"admin", "notify_epoch": u32,
                 "key_changed": { "presented_key_id": <32 hex>|null, "at_ms": u64 },   // optional
                 "device_key_id": <32 hex> } ] }                                        // optional; ≤ 256
```

The two optional fields were added after Phase 6 and are written only when set, so a file
without them (every older file) stays valid. `key_changed` is the "daemon key changed" mark
(6.5 item 3, 7.7): the dialler refuses every dial to that daemon until it is paired again
(pairing replaces the entry). `device_key_id` names the device key the daemon has registered
when it is not the device identity: the pending next key of `devices rotate-key`, recorded
per daemon as each one takes it, so a later run reaches only the rest.

Endpoints here may be host names (a short code is typed with the daemon's address, 7.6).

File discipline (the Phase 5 rules, as `sessiond`'s persistence applies them): the
directory must be a directory, not a link, ours and not group- or other-writable (a
missing one is created 0700); the file is opened with `O_NOFOLLOW | O_NONBLOCK` and must be
a regular file, ours, with no group or other permission bit; it is size-checked before and
while it is read. Writes: a new `create_new` 0600 file in the same directory, `fsync`,
rename over the target, `fsync` of the directory. A missing file is an empty model; a
planted, linked, foreign, oversized or damaged one is `PairError::Refused` (the path and
the reason, never the contents) and is left as it is. Owner and mode checks are Unix only;
on Windows the link and regular-file checks apply (type-checked only).
