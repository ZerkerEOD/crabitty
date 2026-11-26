//! `requestState` for the question `--confirm` asks in the MCP client
//! before a write: what the client must hand back unchanged with its
//! answer. It is input from whoever writes to the server's standard
//! input, so it is authenticated and bound to the one call it was made
//! for:
//!
//! `hex( 1 || expiry_ms (8 bytes, big-endian) || len (1) || tool name ||
//! SHA-256(arguments) || HMAC-SHA-256(key, label || everything before) )`
//!
//! - The key is 32 bytes from the OS random source, made at process start
//!   and held only in memory ([`StateKey`]).
//! - The expiry is 120 s ahead on this process's monotonic clock.
//! - The arguments are hashed in one fixed form ([`canonical`]): object
//!   keys sorted, no blanks, strings and numbers as `serde_json` writes
//!   them.
//! - The MAC is checked first, in constant time; then the expiry, the
//!   tool and the hash (both compared in constant time). Any failure is
//!   refused and nothing is sent to the daemon.
//!
//! An answer can be replayed within its 120 s for the same call: the
//! daemon's own prompt follows every write all the same.
//!
//! Self-contained (`serde_json`, the project's crypto crate): the fuzz
//! target `mcp_request_state` and its replay test include this file as it
//! is.

use serde_json::Value;

/// How long a question stays answerable.
pub(crate) const LIFE_MS: u64 = 120_000;

/// The longest `requestState` text read.
const TEXT_MAX: usize = 512;
/// The longest tool name (the protocol's limit).
const TOOL_MAX: usize = 128;
/// Separates this MAC from any other use of the key.
const LABEL: &[u8] = b"mcp request state v1\0";
/// The form's version.
const VERSION: u8 = 1;

/// The key the states are authenticated with; wiped when dropped.
pub(crate) struct StateKey(crabitty_crypto::zeroize::Zeroizing<[u8; 32]>);

impl StateKey {
    /// A key from the OS random source.
    pub(crate) fn new() -> Option<Self> {
        crabitty_crypto::random::<32>()
            .ok()
            .map(|k| Self(crabitty_crypto::zeroize::Zeroizing::new(k)))
    }

    /// A fixed key (tests and fuzzing).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn fixed(k: [u8; 32]) -> Self {
        Self(crabitty_crypto::zeroize::Zeroizing::new(k))
    }
}

impl std::fmt::Debug for StateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StateKey(<redacted>)")
    }
}

/// Why a `requestState` was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StateError {
    /// Not the text this server writes.
    Encoding,
    /// The MAC does not hold: made elsewhere or changed.
    Mac,
    /// Older than [`LIFE_MS`].
    Lapsed,
    /// Made for another tool.
    Tool,
    /// Made for other arguments.
    Arguments,
}

/// `v` in the one fixed form the hash is taken over.
pub(crate) fn canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                canonical(&o[k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn args_hash(args: &Value) -> [u8; 32] {
    let mut s = String::new();
    canonical(args, &mut s);
    crabitty_crypto::sha256(s.as_bytes())
}

fn mac(key: &StateKey, payload: &[u8]) -> [u8; 32] {
    let mut m = Vec::with_capacity(LABEL.len() + payload.len());
    m.extend_from_slice(LABEL);
    m.extend_from_slice(payload);
    crabitty_crypto::hmac_sha256(&key.0[..], &m)
}

fn hex(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(char::from(DIGITS[usize::from(x >> 4)]));
        s.push(char::from(DIGITS[usize::from(x & 15)]));
    }
    s
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let (pairs, odd) = s.as_bytes().as_chunks::<2>();
    if !odd.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|p| Some((nib(p[0])? << 4) | nib(p[1])?))
        .collect()
}

/// A state for a call of `tool` with `args`, answerable until
/// `now_ms + LIFE_MS`. `None` only for a tool name over the protocol's
/// limit.
pub(crate) fn issue(key: &StateKey, tool: &str, args: &Value, now_ms: u64) -> Option<String> {
    let name = tool.as_bytes();
    if name.len() > TOOL_MAX {
        return None;
    }
    let mut p = Vec::with_capacity(1 + 8 + 1 + name.len() + 32 + 32);
    p.push(VERSION);
    p.extend_from_slice(&now_ms.saturating_add(LIFE_MS).to_be_bytes());
    p.push(u8::try_from(name.len()).ok()?);
    p.extend_from_slice(name);
    p.extend_from_slice(&args_hash(args));
    let tag = mac(key, &p);
    p.extend_from_slice(&tag);
    Some(hex(&p))
}

/// Checks `state` for a call of `tool` with `args` at `now_ms`.
pub(crate) fn check(
    key: &StateKey,
    state: &str,
    tool: &str,
    args: &Value,
    now_ms: u64,
) -> Result<(), StateError> {
    if state.len() > TEXT_MAX {
        return Err(StateError::Encoding);
    }
    let raw = unhex(state).ok_or(StateError::Encoding)?;
    // version, expiry, length, at least nothing of a name, hash, MAC
    if raw.len() < 1 + 8 + 1 + 32 + 32 {
        return Err(StateError::Encoding);
    }
    let (payload, tag) = raw.split_at(raw.len() - 32);
    let tag: &[u8; 32] = tag.try_into().map_err(|_| StateError::Encoding)?;
    let mut m = Vec::with_capacity(LABEL.len() + payload.len());
    m.extend_from_slice(LABEL);
    m.extend_from_slice(payload);
    if !crabitty_crypto::hmac_verify(&key.0[..], &m, tag) {
        return Err(StateError::Mac);
    }
    if payload[0] != VERSION {
        return Err(StateError::Encoding);
    }
    let expiry = u64::from_be_bytes(payload[1..9].try_into().map_err(|_| StateError::Encoding)?);
    let len = usize::from(payload[9]);
    if payload.len() != 10 + len + 32 {
        return Err(StateError::Encoding);
    }
    if now_ms > expiry {
        return Err(StateError::Lapsed);
    }
    let name = &payload[10..10 + len];
    if !crabitty_crypto::ct_eq(name, tool.as_bytes()) {
        return Err(StateError::Tool);
    }
    if !crabitty_crypto::ct_eq(&payload[10 + len..], &args_hash(args)) {
        return Err(StateError::Arguments);
    }
    Ok(())
}

// Used by the fuzz target and the replay test, which include this file.
#[cfg_attr(not(test), allow(dead_code))]
/// Fuzz body `mcp_request_state`: the bytes as a state handed back (never
/// accepted), and as a tool name and arguments that round-trip, where a
/// changed character is always refused.
pub(crate) fn fuzz_request_state(data: &[u8]) {
    let key = StateKey::fixed([7; 32]);
    let args = serde_json::json!({ "text": "ls", "enter": true });
    let text = String::from_utf8_lossy(data);
    assert!(check(&key, &text, "pane_send", &args, 0).is_err());
    let mut split = data
        .first()
        .map_or(0, |b| usize::from(*b) % 16)
        .min(text.len());
    while !text.is_char_boundary(split) {
        split -= 1;
    }
    let (tool, rest) = text.split_at(split);
    let args = serde_json::json!({ "command": rest });
    let Some(state) = issue(&key, tool, &args, 1000) else {
        return;
    };
    assert_eq!(check(&key, &state, tool, &args, 1000), Ok(()));
    assert_eq!(
        check(&key, &state, tool, &args, 1000 + LIFE_MS + 1),
        Err(StateError::Lapsed)
    );
    let i = data.len() % state.len();
    let mut b = state.into_bytes();
    b[i] = if b[i] == b'0' { b'1' } else { b'0' };
    let changed = String::from_utf8(b).unwrap_or_default();
    assert!(check(&key, &changed, tool, &args, 1000).is_err());
}
