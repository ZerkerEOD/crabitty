//! The older revisions with a handshake (2025-11-25, and 2025-06-18 by
//! inference from the change list): `initialize`, then `tools/list` and
//! `tools/call` without the stateless revision's `resultType`, `ttlMs`,
//! `cacheScope` and `_meta`. Kept in this file alone so that the older
//! form can be dropped in one change: without it, `initialize` is an
//! unknown method and the version list below goes from the
//! unsupported-version error.
//!
//! The handshake selects this form for the whole process (one stdio
//! process serves one such client). The server never sends a request, so
//! `--confirm` asks nothing here; the daemon's prompt is unchanged.

use serde_json::{Map, Value, json};

use super::wire::{INVALID_PARAMS, WireError};

/// The older versions answered, newest first.
pub(crate) const VERSIONS: [&str; 2] = ["2025-11-25", "2025-06-18"];

/// What `initialize` set for the process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Handshake {
    /// The version agreed.
    pub version: &'static str,
    /// `clientInfo.name`, self-reported.
    pub client: Option<String>,
}

/// Answers `initialize` with `params`: the version asked for when it is
/// one of [`VERSIONS`], else the newest of them (the client decides).
pub(crate) fn initialize(
    id: &Value,
    params: Option<&Map<String, Value>>,
    server: Value,
) -> Result<(Handshake, Value), WireError> {
    let bad = |what: &str| WireError {
        code: INVALID_PARAMS,
        message: format!("Invalid params: initialize: {what}"),
        id: Some(id.clone()),
        data: None,
    };
    let p = params.ok_or_else(|| bad("params are missing"))?;
    let asked = p
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("protocolVersion is a string"))?;
    if !p.get("capabilities").is_some_and(Value::is_object) {
        return Err(bad("capabilities is an object"));
    }
    let client = match p.get("clientInfo") {
        Some(Value::Object(c)) => c.get("name").and_then(Value::as_str).map(str::to_owned),
        _ => return Err(bad("clientInfo is an object")),
    };
    let version = VERSIONS
        .iter()
        .copied()
        .find(|v| *v == asked)
        .unwrap_or(VERSIONS[0]);
    let result = json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": server,
        "instructions": super::tools::INSTRUCTIONS,
    });
    Ok((Handshake { version, client }, result))
}

/// A result of the stateless revision in the older form: the fields the
/// older schema lacks removed.
pub(crate) fn shape(mut result: Value) -> Value {
    if let Some(o) = result.as_object_mut() {
        for k in ["resultType", "ttlMs", "cacheScope", "_meta"] {
            o.remove(k);
        }
    }
    result
}
