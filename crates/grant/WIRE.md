# Grant wire formats (normative)

Supporter-services spec sections 9.2, 9.3 and 9.5 fix the structure; this file fixes the bytes.
The spec wins where the two disagree until this file is amended. The Go services'
`internal/grant` implements the service side; both sides test against the shared fixtures in
`tests/fixtures/` (last section).

Encodings are the Phase 5 relay protocol's (remote-sessions spec 15.3.1): base64url without
padding (RFC 4648 section 5; padding, the standard alphabet, whitespace and non-zero trailing
bits refused), lowercase hex (uppercase refused), and JSON numbers that are non-negative
integers fitting in `u64` (fractions, exponents and signs refused). JSON is UTF-8 (RFC 8259);
unknown fields are refused, and so is a field that appears twice (Go's `encoding/json` accepts
duplicates silently: the Go side must check for them).

## 1. Grant token

```text
token     = b64url(payload) "." b64url(signature)          ; at most 2 048 bytes in total
signature = Ed25519(grant key, GRANT_CONTEXT || 0x00 || <the ASCII of b64url(payload) as sent>)
```

- `GRANT_CONTEXT` is the brand constant `PROTOCOL_CONTEXT grant v1` (spec 3.4, 27.2.2); the
  signed bytes are that ASCII string, one zero byte, then the first part of the token exactly as
  it appears (not re-encoded). Ed25519 is RFC 8032 (pure, no context string of its own).
- Exactly one `.`; neither part empty; the signature decodes to exactly 64 bytes.
- The payload is a JSON object with exactly these seven fields, all required:

| Field | Type | Rule |
|---|---|---|
| `v` | integer | `1` |
| `svc` | string | `relay`, `sync` or `tunnel` (exact, lowercase) |
| `sub` | string | the subject's key id: 32 lowercase hex digits (first 16 bytes of SHA-256 of the SEC1 point) |
| `acct` | string | 32 lowercase hex digits (the account pseudonym; 32 zeros under the `none` authorizer) |
| `iat` | integer | Unix seconds, at most 2^63 − 1 |
| `exp` | integer | Unix seconds, at most 2^63 − 1; `iat ≤ exp ≤ iat + 604 800` (7 days, inclusive) |
| `lim` | object | at most 32 entries; `{}` when empty (never `null`, never absent) |

- `lim` names: 1 to 64 bytes, dot-separated labels, each `[a-z][a-z0-9_]*` (so
  `example.limit`, `tunnel.idle_s`; not `Example`, `a..b`, `.a`, `a-b`, `a.1x`; the Go services'
  rule, `internal/grant/WIRE.md`). A name appears at
  most once. Values are `u64` integers. The names of spec 9.4 are protocol; values are data that
  clients never interpret; unknown names are allowed (services ignore them, 9.4).
- Nesting deeper than the object and `lim` is refused.

**Canonical encoding** (what the services sign; the fixtures' `canonical` cases): no whitespace,
fields in the order `v, svc, sub, acct, iat, exp, lim`, `lim` keys sorted by byte order, strings
without needless escapes (non-ASCII as raw UTF-8). This is what Go's `encoding/json` produces
for a struct with the fields in that order and a `map[string]uint64` (provided the map is
non-nil, so it marshals as `{}`), and what serde_json produces here, so a token signed on either
side with the same key and claims is byte-identical. Parsers accept any valid JSON within the
rules above (whitespace, other field orders); only the signature binds the exact bytes.

**Client checks.** A client parses `svc`, `sub` and `exp` (to schedule renewal) and checks every
rule above, never the signature as an authorisation input (9.2). `Grant::verify` checks the
signature for fixtures and self-tests. **Service checks** (Go `Verify(pub, token, svc, now)`):
every rule above, the signature under its own key, `svc` equal to its own service, `exp ≥ now −
60 s` and `iat ≤ now + 60 s`, the subject equal to the key that proves possession, and the deny
list (9.2).

## 2. `POST /v1/grant`

Request: `Content-Type: application/json`; `Authorization: Bearer <credential>` when the
service URL carries one (the `static` and `remote` authorizers), absent otherwise; at most
16 KiB.

```json
{"v":1,"subjects":[{"key":"<b64url SEC1>","class":"device","platform":"linux","install_id":"<32 hex>","name":"<optional>"}]}
```

| Field | Rule |
|---|---|
| `v` | `1` |
| `subjects` | 1 to 16 entries, no key twice |
| `key` | base64url of the 65-byte uncompressed SEC1 point of a P-256 key, on the curve |
| `class` | `device` or `daemon` |
| `platform` | `linux`, `windows`, `macos`, `ios` or `android` (spec 14.2; the client never sends `other`, which the Go handler accepts: an open disagreement, see the package report) |
| `install_id` | 32 lowercase hex digits (section 5) |
| `name` | optional (absent, not `null`, when the user gave none); 1 to 64 bytes of UTF-8 without control characters (Unicode `Cc`) or the invisible format characters U+200B–U+200F, U+202A–U+202E, U+2060–U+2069, U+FEFF |

The client sends fields in the order shown, without whitespace. A request breaking any rule is
answered `400 {"error":"bad_request"}`.

Answer `200`, at most 16 KiB:

```json
{"grants":[{"sub":"<32 hex>","grant":"<token>"},{"sub":"<32 hex>","error":"not_entitled","reason":"<text>"}]}
```

- Exactly one entry per requested subject, in any order; each entry is either `{sub, grant}` or
  `{sub, error[, reason]}` (`reason` optional; never together with `grant`). `sub` is the
  subject's key id; a granted token's `sub` equals it and its `svc` is the service the URL
  names. The client refuses the whole answer otherwise (an unrequested or repeated subject, a
  missing one, a grant for another subject or service, an unknown field, a malformed token).
- `error` codes: 1 to 32 bytes of `a-z`, `0-9`, `_` (spec 9.3: `not_entitled`, `limited`,
  `unavailable`, `internal`, ...; new codes may be added). `reason` is service text, at most
  256 bytes (9.3). The client masks the credential in it if it is echoed, replaces control and
  format characters by spaces, trims it and cuts it at 256 bytes; it is shown on the desktop
  services page only and never interpreted.

Error answers (any status 400 to 599): `{"error":"<code>"}` with nothing else (no request content
echoed, 27.2.3). The client keeps only the status and the code, and reads any other body as
code `unknown`. Redirects (3xx) are refused; the client follows none (the exchange seam forbids
it). Statuses and codes of spec 9.3: `bad_request` 400, `unauthorized` 401, `not_entitled` 402,
`limited` 429, `unavailable` 503, `internal` 500.

## 3. `POST /v1/deny`

Request: as above (same bearer), body `{"subs":["<32 hex>", ...]}` with 0 to 64 distinct key
ids (the service accepts an empty list; the client sends nothing for one and refuses a repeated
id). Answer `204` with an empty body; errors as in section 2.

## 4. `GET /v1/grant-key`

No authentication. Answer `200 {"key":"<b64url of the 32-byte Ed25519 public key>"}`. For
inspection only; the client crate does not call it.

## 5. Service URLs and credentials (spec 9.5)

`https://[credential@]host[:port][/path]`; `http://` only to loopback (`localhost`, 127/8, ::1)
or, with the service kind's opt-in, to private and link-local addresses. The whole URL is at
most 2 048 bytes of printable ASCII. Refused: a query or fragment; a credential that is empty,
over 128 bytes or contains `:`, `/`, `@`, `?` or `#`; a path over 256 bytes, with percent-encoding,
a backslash, `@`, an empty segment (`//`) or a dot segment (`.`, `..`); a host name whose last
label is numeric unless the host is a plain dotted-quad IPv4 address (`127.1`, `0x7f000001`,
`2130706433` would be read as addresses by other URL parsers); port 0. Scheme and host are
case-insensitive and stored lowercase. Endpoint URLs are the URL without the credential, its
path without a trailing `/`, then `/v1/grant`, `/v1/deny` or `/v1/grant-key`.

The credential is opaque: never parsed, only sent as the bearer to the URL's own origin (the
exchange pins the origin and applies the address policy, spec 9.6), held in a buffer wiped on
drop, shown only as `••••` (`https://••••@host/path`) by `Display`, `Debug` and `redacted()`;
no error carries it, and text from elsewhere (an exchange's error, a service's reason) has it
masked.

**Credential copies.** The client builds the `Authorization` value once, directly into the
`HttpRequest` that `Exchange::exchange` takes by value; that request is the only copy outside
the `ServiceUrl`, and the exchange owns it. Wiping it after use (spec 9.6) is therefore the
exchange's job: the daemon's `net-fetch` exchange (`sessiond`'s `relay::exchange::HelperExchange`)
already zeroises every header value once it has encoded the helper request (`wipe_headers`), and
any other exchange used with a credential must do the same.

## 6. Install id file (spec 4.1, 17)

`<state>/sessiond/install-id` (daemon) and `<state>/device/install-id` (device): exactly 33
bytes, 32 lowercase hex digits and `\n`, the 16 random bytes sent as `install_id`. Created at
first need in a directory created 0700 if missing; directory and file must be ours, not
symbolic links, the directory not group- or other-writable, the file a regular file with no
group or other permission bits. Created atomically: a new 0600 temporary file in the same
directory, written and synced, hard-linked to the name (never replacing anything there), then
removed. A file that breaks any rule is refused (`InvalidData`) and left as it is; the feature
that needs it stays off (spec 17). On Windows only the link and regular-file checks apply.

## 7. Shared fixtures (`tests/fixtures/`)

All values are test data: the grant key is a throw-away test key (its seed is RFC 8032 section
7.1 test 1, a published test vector that signs nothing real), subject keys are P-256 keys
generated for the fixtures and thrown away (public halves only), credentials use the `TESTKEY-`
format only, and limit names are examples (`example.*`), never product limits. Regenerate with
`cargo test -p <this crate> --test fixtures -- --ignored write_fixtures`; the grant tokens come
out identical (Ed25519 is deterministic and a test fails if `grants.json` drifts), the subject
keys of the other two files are new.

`grants.json` and `requests.json` have the same shapes as the Go service's
`internal/grant/testdata/` files, and each side's tests read the other's (this crate's
`tests/fixtures.rs` finds the services checkout through `<ENV_PREFIX>_SERVICES_REPO` or a
`<DIR_NAME>-services` directory beside an ancestor, and skips with a message without it).

**`grants.json`**: `{about, test_seed (optional, b64url 32-byte Ed25519 seed), public_key (b64url
32 bytes), now (Unix s), cases: [...]}`. Each case: `name`; `token`; `svc` (the service a verifier
checks for); `valid` (full verification at `now` for `svc`: `parses`, the signature under
`public_key`, the token's `svc` equal to `svc`, `exp + 60 ≥ now`, `iat ≤ now + 60`); `parses`
(outer form and strict payload only: every rule of section 1); `claims` (`{v, svc, sub, acct,
iat, exp, lim}`, present exactly when `parses`). Every `valid` case except the one named "not
canonical" is byte-identical to signing its claims with the test key (section 1, canonical
encoding).

**`requests.json`**: `{about, cases: [...]}`, each case `{name, endpoint ("grant" or "deny"),
body (the exact body as a JSON string), valid (the service accepts it; `400 bad_request`
otherwise), subs (the subject ids, when valid)}`. Every valid body except the empty deny list
is exactly what the client sends.

**`answers.json`**: `{about, grant_key, subject_keys: [b64url SEC1], cases: [...]}`, each case
`{name, svc, subjects (indexes into subject_keys, request order), status, body, result}` where
`result` is one of `{"outcomes": [{sub, grant, error, reason}]}` (one per requested subject in
request order; `grant` set when granted, else `error` and `reason` as the client keeps them),
`{"service_error": {status, code}}` or `"malformed"` (the whole answer refused). Grants in it are
signed by the key of `grants.json`. This file is the client's own (the Go side does not read
it); the handler's answers have the shape of its `outcomes` cases.
