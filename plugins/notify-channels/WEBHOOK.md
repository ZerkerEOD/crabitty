# The signed webhook (`kind = "webhook"`)

What a receiver gets from a channel of kind `webhook` (remote-sessions spec 12.1 and 14.2).
`<Brand>` below is the product's header prefix (`crabitty_brand::PROTOCOL_HEADER_PREFIX`).

## Request

```text
POST <options.url>
Content-Type: application/json
X-<Brand>-Timestamp: 1763388187
X-<Brand>-Signature: sha256=ef756baf008ce055158283b2b96426b3cb62c73652fa25bd4382409fe73df2d8

{"v":1,"id":"01JD3K7Q8W2N5X0V6B9C4M1R7T","type":"command.finished", ...}
```

- The body is the event envelope of spec 12.1, byte for byte as the terminal produced it. Fields
  listed in its `untrusted` array came from programs: never render them as markup or links.
- `X-<Brand>-Timestamp`: when this attempt was sent, Unix seconds in decimal.
- `X-<Brand>-Signature`: `sha256=` and the lower-case hex HMAC-SHA256 (RFC 2104) keyed with the
  channel's secret (its UTF-8 bytes) over the timestamp's digits, one `.`, and the exact body.
- A retry is a new request with a new timestamp and the same body. The envelope's `id` is the
  same on every attempt: drop a delivery whose `id` you have already accepted.

## Verifying

1. Read the raw body before parsing it.
2. Refuse a timestamp more than 5 minutes from your clock.
3. Compute `"sha256=" + hex(HMAC-SHA256(secret, timestamp + "." + body))` and compare it with
   the header in constant time.
4. Answer any 2xx to accept. Other answers count as failures: 408, 425, 429 and 5xx are retried
   with backoff for up to 24 hours, other statuses are not.

Example (Python):

```python
import hmac, hashlib, time
def verify(secret: bytes, ts: str, sig: str, body: bytes) -> bool:
    if not ts.isdigit() or abs(time.time() - int(ts)) > 300:
        return False
    want = "sha256=" + hmac.new(secret, ts.encode() + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(want, sig)
```

Test vector: secret `whsec_0123456789abcdef`, timestamp `1763388187`, body
`{"v":1,"id":"01JD3K7Q8W2N5X0V6B9C4M1R7T","type":"command.finished"}` gives the signature in the
example above (`tests/signature_vectors.rs` has more).

## Configuration

```toml
[[notify.channel]]
name = "ci-hook"
kind = "webhook"
secret = "ci-hook-key"          # notify secret set ci-hook-key; at least 16 bytes
[notify.channel.options]
url = "https://ci.example.org/hooks/terminal"
```

The URL's host needs a `net:` grant, and a private address needs `allow_private = true` on the
channel (spec 14.1).
