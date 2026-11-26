//! The MCP server's input, without any I/O: lines, JSON-RPC messages and
//! the rules that tell a request of the stateless revision (with its own
//! `_meta`) from one of the older revisions with a handshake.
//!
//! - [`LineReader`]: one message per line, at most [`LINE_MAX`] bytes per
//!   line; a longer line is fatal, because nothing after it can be trusted
//!   to start a message. A carriage return before the line feed is
//!   dropped; empty lines are skipped.
//! - [`decode`]: a line to a request, a notification or a response, strict
//!   about the envelope. An error for a line whose id could not be read
//!   carries no id.
//! - [`era`]: whether a request carries the per-request `_meta` of
//!   [`MODERN`], and what it says.
//!
//! Self-contained (only `serde_json`): the fuzz target `mcp_input` and its
//! replay test include this file as it is.

use serde_json::{Map, Value};

/// The longest line, without its line end: 1 MiB.
pub(crate) const LINE_MAX: usize = 1 << 20;

/// The revision served with per-request `_meta`.
pub(crate) const MODERN: &str = "2026-07-28";

/// JSON-RPC: the line is not JSON.
pub(crate) const PARSE_ERROR: i64 = -32700;
/// JSON-RPC: the message is not a valid request.
pub(crate) const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC: no such method.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC: the parameters are not valid.
pub(crate) const INVALID_PARAMS: i64 = -32602;
/// MCP: the protocol version is not one this server speaks.
pub(crate) const UNSUPPORTED_VERSION: i64 = -32022;

/// The key of the protocol version in a request's `_meta`.
pub(crate) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// The key of the client's capabilities in a request's `_meta`.
pub(crate) const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
/// The key of the client's self-description in a request's `_meta`.
pub(crate) const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";
/// The key of the server's self-description in a result's `_meta`.
pub(crate) const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";

// ------------------------------------------------------------ lines

/// A line over [`LINE_MAX`] bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TooLong;

/// Splits bytes into lines as they arrive.
#[derive(Default)]
pub(crate) struct LineReader {
    buf: Vec<u8>,
    /// How far `buf` was searched for a line feed.
    scanned: usize,
}

impl LineReader {
    /// Adds bytes read from the input.
    pub(crate) fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next whole line (without its line end), `None` when no whole
    /// line is buffered. Empty lines and lines of blanks are skipped.
    pub(crate) fn next_line(&mut self) -> Option<Result<Vec<u8>, TooLong>> {
        loop {
            let found = self.buf[self.scanned..]
                .iter()
                .position(|b| *b == b'\n')
                .map(|i| self.scanned + i);
            let Some(end) = found else {
                self.scanned = self.buf.len();
                // A line of LINE_MAX bytes may still be waiting for its
                // carriage return and line feed.
                if self.buf.len() > LINE_MAX + 1 {
                    return Some(Err(TooLong));
                }
                return None;
            };
            let mut line: Vec<u8> = self.buf.drain(..=end).collect();
            self.scanned = 0;
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.len() > LINE_MAX {
                return Some(Err(TooLong));
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            return Some(Ok(line));
        }
    }

    /// What is left at the end of the input: a last line without its line
    /// feed, if any.
    pub(crate) fn rest(&self) -> Option<&[u8]> {
        (!self.buf.iter().all(u8::is_ascii_whitespace)).then_some(&self.buf[..])
    }
}

// ------------------------------------------------------------ messages

/// One message from the client.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Message {
    /// A request: it gets exactly one response, unless it is cancelled.
    Request {
        /// A string or an integer, as the client sent it.
        id: Value,
        /// The method.
        method: String,
        /// The parameters, an object when present.
        params: Option<Map<String, Value>>,
    },
    /// A notification: never answered.
    Notification {
        /// The method.
        method: String,
        /// The parameters; `None` also when they were not an object (a
        /// malformed notification is ignored).
        params: Option<Map<String, Value>>,
    },
    /// A response from the client: the server sends no requests, so it is
    /// ignored.
    Response,
}

/// Why a line is not a message the server can serve: the JSON-RPC error
/// to answer, and the id when it could be read.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WireError {
    /// The JSON-RPC code.
    pub code: i64,
    /// A sentence for the client's developers.
    pub message: String,
    /// The request's id, when it could be read.
    pub id: Option<Value>,
    /// `error.data`, when the code has some.
    pub data: Option<Value>,
}

impl WireError {
    fn new(code: i64, message: &str, id: Option<Value>) -> Self {
        Self {
            code,
            message: message.to_owned(),
            id,
            data: None,
        }
    }
}

/// Whether `v` can be a request's id: a string or an integer (never null,
/// never a fraction).
pub(crate) fn valid_id(v: &Value) -> bool {
    match v {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

/// Decodes one line.
pub(crate) fn decode(line: &[u8]) -> Result<Message, WireError> {
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return Err(WireError::new(PARSE_ERROR, "Parse error", None));
    };
    let Value::Object(mut o) = v else {
        let what = if v.is_array() {
            "Invalid Request: a batch (an array) is not served"
        } else {
            "Invalid Request: a message is a JSON object"
        };
        return Err(WireError::new(INVALID_REQUEST, what, None));
    };
    let id = match o.remove("id") {
        None => None,
        Some(v) if valid_id(&v) => Some(v),
        Some(_) => {
            return Err(WireError::new(
                INVALID_REQUEST,
                "Invalid Request: an id is a string or an integer",
                None,
            ));
        }
    };
    if o.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(WireError::new(
            INVALID_REQUEST,
            "Invalid Request: jsonrpc must be \"2.0\"",
            id,
        ));
    }
    match o.remove("method") {
        Some(Value::String(method)) => {
            let params = o.remove("params");
            match id {
                Some(id) => {
                    let params = match params {
                        None => None,
                        Some(Value::Object(p)) => Some(p),
                        Some(_) => {
                            return Err(WireError::new(
                                INVALID_REQUEST,
                                "Invalid Request: params must be an object",
                                Some(id),
                            ));
                        }
                    };
                    Ok(Message::Request { id, method, params })
                }
                None => Ok(Message::Notification {
                    method,
                    params: match params {
                        Some(Value::Object(p)) => Some(p),
                        _ => None,
                    },
                }),
            }
        }
        Some(_) => Err(WireError::new(
            INVALID_REQUEST,
            "Invalid Request: method must be a string",
            id,
        )),
        None if id.is_some() && (o.contains_key("result") || o.contains_key("error")) => {
            Ok(Message::Response)
        }
        None => Err(WireError::new(
            INVALID_REQUEST,
            "Invalid Request: no method",
            id,
        )),
    }
}

/// A JSON-RPC error response; `id` is left out when it could not be read.
pub(crate) fn error_response(e: &WireError) -> Value {
    let mut err = Map::new();
    err.insert("code".into(), Value::from(e.code));
    err.insert("message".into(), Value::from(e.message.clone()));
    if let Some(d) = &e.data {
        err.insert("data".into(), d.clone());
    }
    let mut m = Map::new();
    m.insert("jsonrpc".into(), Value::from("2.0"));
    if let Some(id) = &e.id {
        m.insert("id".into(), id.clone());
    }
    m.insert("error".into(), Value::Object(err));
    Value::Object(m)
}

/// A JSON-RPC result response.
pub(crate) fn result_response(id: &Value, result: Value) -> Value {
    let mut m = Map::new();
    m.insert("jsonrpc".into(), Value::from("2.0"));
    m.insert("id".into(), id.clone());
    m.insert("result".into(), result);
    Value::Object(m)
}

// ------------------------------------------------------------ eras

/// What a request's own `_meta` says (stateless revision).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Meta {
    /// `clientInfo.name`, as the client reports it (self-reported: it
    /// decides nothing).
    pub client: Option<String>,
    /// The client can show a question in form mode in answer to this
    /// request (`clientCapabilities.elicitation` is `{}` or has `form`).
    pub form: bool,
}

/// Which revision a request is served in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Era {
    /// It carries the per-request `_meta` of [`MODERN`]: served from it
    /// alone.
    Modern(Meta),
    /// It carries none: an older revision's request, served only after
    /// `initialize` (and `ping` at any time).
    Plain,
}

/// The era of a request with `params`. `supported` lists the versions the
/// error for another version names. A missing or malformed required field
/// is `-32602`; a version other than [`MODERN`] is `-32022`, checked first
/// so that a client probing with `server/discover` gets that code and no
/// other.
pub(crate) fn era(
    id: &Value,
    params: Option<&Map<String, Value>>,
    supported: &[&str],
) -> Result<Era, WireError> {
    let Some(meta) = params
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
        .filter(|m| m.contains_key(META_VERSION) || m.contains_key(META_CAPABILITIES))
    else {
        return Ok(Era::Plain);
    };
    let bad = |what: &str| {
        WireError::new(
            INVALID_PARAMS,
            &format!("Invalid params: _meta: {what}"),
            Some(id.clone()),
        )
    };
    let version = match meta.get(META_VERSION) {
        Some(Value::String(v)) => v,
        Some(_) => return Err(bad("the protocol version is a string")),
        None => return Err(bad("the protocol version is missing")),
    };
    if version != MODERN {
        let mut e = WireError::new(
            UNSUPPORTED_VERSION,
            "Unsupported protocol version",
            Some(id.clone()),
        );
        e.data = Some(serde_json::json!({
            "supported": supported,
            "requested": version,
        }));
        return Err(e);
    }
    let caps = match meta.get(META_CAPABILITIES) {
        Some(Value::Object(c)) => c,
        Some(_) => return Err(bad("the client capabilities are an object")),
        None => return Err(bad("the client capabilities are missing")),
    };
    let client = match meta.get(META_CLIENT) {
        None => None,
        Some(Value::Object(c)) => c.get("name").and_then(Value::as_str).map(str::to_owned),
        Some(_) => return Err(bad("the client information is an object")),
    };
    let form = match caps.get("elicitation") {
        Some(Value::Object(e)) => e.is_empty() || e.get("form").is_some_and(Value::is_object),
        _ => false,
    };
    Ok(Era::Modern(Meta { client, form }))
}

// ------------------------------------------------------------ fuzz

// Used by the fuzz target and the replay test, which include this file.
#[cfg_attr(not(test), allow(dead_code))]
/// Fuzz body `mcp_input`: the bytes as an input stream, in chunks whose
/// sizes the first byte picks, through the line reader, the decoder and
/// the era rules. Never panics; every line is within its limit; every
/// request has an id the protocol allows; every error answer is one line.
pub(crate) fn fuzz_mcp_input(data: &[u8]) {
    let Some((&step, rest)) = data.split_first() else {
        return;
    };
    let step = usize::from(step % 64) + 1;
    let mut r = LineReader::default();
    for chunk in rest.chunks(step) {
        r.push(chunk);
        while let Some(line) = r.next_line() {
            let Ok(line) = line else {
                return;
            };
            assert!(line.len() <= LINE_MAX);
            assert!(!line.contains(&b'\n'));
            match decode(&line) {
                Ok(Message::Request { id, params, .. }) => {
                    assert!(valid_id(&id));
                    match era(&id, params.as_ref(), &[MODERN]) {
                        Ok(_) => {}
                        Err(e) => {
                            assert!(matches!(e.code, INVALID_PARAMS | UNSUPPORTED_VERSION));
                            assert_eq!(e.id.as_ref(), Some(&id));
                            let text = error_response(&e).to_string();
                            assert!(!text.contains('\n'));
                        }
                    }
                }
                Ok(Message::Notification { .. } | Message::Response) => {}
                Err(e) => {
                    assert!(matches!(e.code, PARSE_ERROR | INVALID_REQUEST));
                    if let Some(id) = &e.id {
                        assert!(valid_id(id));
                    }
                    let text = error_response(&e).to_string();
                    assert!(!text.contains('\n'));
                }
            }
        }
    }
}
