//! The MCP server's tests.
//!
//! - The pure parts: lines, messages, eras, the tool table and its
//!   schemas, every argument limit at and past its edge, results, the
//!   label rule, the error names.
//! - The server over pipes (its real `serve`, standard input and output
//!   replaced by pipes) against a test daemon with scripted panes, as the
//!   command line's tests run against one: every tool on its good path,
//!   writes typed at once with nobody asked, cancels, the end of standard
//!   input, the older handshake, tokens through a keychain in memory, a
//!   marker printed in a pane that must never appear outside `terminal`.
//! - The history tools: listed only where the server offers them, with a
//!   table that stays the same for each pair of flags, their arguments
//!   refused without the flags and taken with them, over the server
//!   (`history_tests.rs` holds their pure parts).
//!
//! Nothing here reaches the user's keyring, session bus or runtime
//! folder: the daemon's root is private and the keychain is the command
//! line tests' `Keys`.

use std::io::{BufRead as _, BufReader, Write as _};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_session_client::ClientError;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::ControlMsg;
use crabitty_sessiond::testing::{TestConn, TestDaemon};
use serde_json::{Map, Value, json};

use super::super::control::CallPort;
use super::super::control_tests::{self as ct, A, B, C, D0, Keys};
use super::super::port::{Connector, Live};
use super::wire::{LINE_MAX, LineReader, Message, TooLong};
use super::*;

/// A tool name only the tests know: its call panics.
pub(super) const PANIC_TOOL: &str = "test_panic";

/// A string a pane prints, sets as its title and runs as a command: it
/// must never appear outside `terminal`.
const MARK: &str = "zqv-marker-5521";

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(o) => o,
        other => panic!("not an object: {other}"),
    }
}

// ============================================================ lines

#[test]
fn lines_are_split_joined_and_limited() {
    let mut r = LineReader::default();
    r.push(b"{\"a\":1}\r\n\n  \r\n{\"b\"");
    assert_eq!(r.next_line(), Some(Ok(b"{\"a\":1}".to_vec())));
    assert_eq!(r.next_line(), None);
    r.push(b":2}\n");
    assert_eq!(r.next_line(), Some(Ok(b"{\"b\":2}".to_vec())));
    assert_eq!(r.next_line(), None);
    assert_eq!(r.rest(), None);
    r.push(b"{\"tail\"");
    assert_eq!(r.rest(), Some(&b"{\"tail\""[..]));

    // Exactly the limit, its CR and LF arriving apart.
    let mut r = LineReader::default();
    r.push(&vec![b'x'; LINE_MAX]);
    assert_eq!(r.next_line(), None);
    r.push(b"\r");
    assert_eq!(r.next_line(), None);
    r.push(b"\n");
    assert_eq!(r.next_line().unwrap().unwrap().len(), LINE_MAX);

    // One byte more is fatal, with or without its line feed.
    let mut r = LineReader::default();
    r.push(&vec![b'x'; LINE_MAX + 1]);
    assert_eq!(r.next_line(), None);
    r.push(b"\n");
    assert_eq!(r.next_line(), Some(Err(TooLong)));
    let mut r = LineReader::default();
    r.push(&vec![b'x'; LINE_MAX + 2]);
    assert_eq!(r.next_line(), Some(Err(TooLong)));

    // Bytes that are not UTF-8 are a line; the decoder refuses them.
    let mut r = LineReader::default();
    r.push(b"\xff\xfe{}\n");
    let l = r.next_line().unwrap().unwrap();
    assert_eq!(wire::decode(&l).unwrap_err().code, wire::PARSE_ERROR);
}

// ============================================================ messages

#[test]
fn the_decoder_answers_every_code_and_reads_ids_strictly() {
    use wire::{INVALID_REQUEST as IR, PARSE_ERROR as PE};
    for (line, code, id) in [
        ("not json", PE, None),
        ("{\"jsonrpc\":\"2.0\",", PE, None),
        ("[]", IR, None),
        (r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#, IR, None),
        ("5", IR, None),
        (r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, IR, None),
        (r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#, IR, None),
        (r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#, IR, None),
        (r#"{"jsonrpc":"2.0","id":[1],"method":"ping"}"#, IR, None),
        (
            r#"{"jsonrpc":"1.0","id":7,"method":"ping"}"#,
            IR,
            Some(json!(7)),
        ),
        (r#"{"id":"a","method":"ping"}"#, IR, Some(json!("a"))),
        (r#"{"jsonrpc":"2.0","id":3,"method":5}"#, IR, Some(json!(3))),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":"x","params":[1]}"#,
            IR,
            Some(json!(3)),
        ),
        (r#"{"jsonrpc":"2.0","id":3}"#, IR, Some(json!(3))),
    ] {
        let e = wire::decode(line.as_bytes()).unwrap_err();
        assert_eq!((e.code, e.id.clone()), (code, id), "{line}");
        let r = wire::error_response(&e);
        assert_eq!(r.get("id").is_some(), e.id.is_some(), "{line}: {r}");
        assert_eq!(r["jsonrpc"], "2.0");
        assert_eq!(r["error"]["code"], code);
    }
    assert_eq!(
        wire::decode(br#"{"jsonrpc":"2.0","method":"x"}"#),
        Ok(Message::Notification {
            method: "x".into(),
            params: None
        })
    );
    assert_eq!(
        wire::decode(br#"{"jsonrpc":"2.0","method":"x","params":[1]}"#),
        Ok(Message::Notification {
            method: "x".into(),
            params: None
        })
    );
    for r in [
        r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":"x","error":{"code":1}}"#,
    ] {
        assert_eq!(wire::decode(r.as_bytes()), Ok(Message::Response), "{r}");
    }
    assert_eq!(
        wire::decode(br#"{"jsonrpc":"2.0","id":-4,"method":"m","params":{"a":1}}"#),
        Ok(Message::Request {
            id: json!(-4),
            method: "m".into(),
            params: Some(obj(json!({"a": 1}))),
        })
    );
    assert_eq!(
        wire::decode(br#"{"jsonrpc":"2.0","id":"s","method":"m"}"#),
        Ok(Message::Request {
            id: json!("s"),
            method: "m".into(),
            params: None,
        })
    );
}

fn meta_with(caps: Value, client: Option<&str>) -> Value {
    let mut m = json!({
        wire::META_VERSION: wire::MODERN,
        wire::META_CAPABILITIES: caps,
    });
    if let Some(c) = client {
        m[wire::META_CLIENT] = json!({ "name": c, "version": "1" });
    }
    m
}

fn meta(client: &str) -> Value {
    meta_with(json!({}), Some(client))
}

#[test]
fn the_era_of_a_request_and_the_meta_rules() {
    let id = json!(1);
    let sup = [wire::MODERN, "2025-11-25"];
    let era = |p: Value| wire::era(&id, Some(&obj(p)), &sup);
    assert_eq!(wire::era(&id, None, &sup), Ok(Era::Plain));
    assert_eq!(era(json!({})), Ok(Era::Plain));
    assert_eq!(era(json!({"_meta": {"progressToken": 1}})), Ok(Era::Plain));
    assert_eq!(
        era(json!({ "_meta": meta("x") })),
        Ok(Era::Modern(wire::Meta {
            client: Some("x".into()),
        }))
    );
    // Whatever the client says it can do, the request is served the same.
    for caps in [
        json!({"elicitation": {}}),
        json!({"elicitation": {"url": {}}}),
        json!({"elicitation": "yes"}),
        json!({"sampling": {}}),
    ] {
        let Ok(Era::Modern(m)) = era(json!({ "_meta": meta_with(caps.clone(), None) })) else {
            panic!("{caps}");
        };
        assert_eq!(m, wire::Meta { client: None }, "{caps}");
    }
    // Another version: -32022 with both lists, before any other check.
    for p in [
        json!({"_meta": {wire::META_VERSION: "1900-01-01", wire::META_CAPABILITIES: {}}}),
        json!({"_meta": {wire::META_VERSION: "2025-11-25"}}),
    ] {
        let e = era(p).unwrap_err();
        assert_eq!(e.code, wire::UNSUPPORTED_VERSION);
        assert_eq!(e.id, Some(json!(1)));
        let d = e.data.unwrap();
        assert_eq!(d["supported"], json!(sup));
        assert!(d["requested"].is_string());
    }
    // A missing or malformed required field: -32602.
    for m in [
        json!({wire::META_CAPABILITIES: {}}),
        json!({wire::META_VERSION: 5, wire::META_CAPABILITIES: {}}),
        json!({wire::META_VERSION: wire::MODERN}),
        json!({wire::META_VERSION: wire::MODERN, wire::META_CAPABILITIES: []}),
        json!({wire::META_VERSION: wire::MODERN, wire::META_CAPABILITIES: {}, wire::META_CLIENT: "x"}),
    ] {
        let e = era(json!({ "_meta": m.clone() })).unwrap_err();
        assert_eq!(e.code, wire::INVALID_PARAMS, "{m}");
        assert_eq!(e.id, Some(json!(1)));
    }
}

// ============================================================ schemas

/// The keywords the server's schemas may use: anything else fails, so the
/// check below never passes a schema it does not understand.
const KEYWORDS: &[&str] = &[
    "$schema",
    "title",
    "description",
    "default",
    "type",
    "const",
    "enum",
    "required",
    "properties",
    "additionalProperties",
    "items",
    "minItems",
    "maxItems",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "oneOf",
];

/// `s` is a JSON Schema 2020-12 of the keywords above, each with a value
/// of the kind the dialect gives it.
fn schema_ok(s: &Value, at: &str) {
    let o = s
        .as_object()
        .unwrap_or_else(|| panic!("{at}: not an object"));
    for (k, v) in o {
        assert!(KEYWORDS.contains(&k.as_str()), "{at}: keyword {k}");
        match k.as_str() {
            "$schema" => assert_eq!(v, tools::DIALECT, "{at}"),
            "title" | "description" => assert!(v.is_string(), "{at}.{k}"),
            "type" => {
                let ok = |t: &Value| {
                    matches!(
                        t.as_str(),
                        Some(
                            "object"
                                | "array"
                                | "string"
                                | "boolean"
                                | "null"
                                | "integer"
                                | "number"
                        )
                    )
                };
                assert!(
                    ok(v)
                        || v.as_array()
                            .is_some_and(|a| !a.is_empty() && a.iter().all(ok)),
                    "{at}.type"
                );
            }
            "enum" => assert!(v.as_array().is_some_and(|a| !a.is_empty()), "{at}.enum"),
            "required" => {
                assert!(
                    v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
                    "{at}"
                );
                for r in v.as_array().into_iter().flatten() {
                    let r = r.as_str().unwrap();
                    assert!(
                        o.get("properties").and_then(|p| p.get(r)).is_some(),
                        "{at}: {r} is required but has no property"
                    );
                }
            }
            "properties" => {
                for (name, sub) in v.as_object().expect("properties") {
                    schema_ok(sub, &format!("{at}.{name}"));
                }
            }
            "additionalProperties" => {
                if !v.is_boolean() {
                    schema_ok(v, &format!("{at}+"));
                }
            }
            "items" => schema_ok(v, &format!("{at}[]")),
            "oneOf" => {
                let a = v.as_array().expect("oneOf");
                assert!(a.len() >= 2, "{at}.oneOf");
                for (i, sub) in a.iter().enumerate() {
                    schema_ok(sub, &format!("{at}|{i}"));
                }
            }
            "minimum" | "maximum" => assert!(v.is_number(), "{at}.{k}"),
            "minItems" | "maxItems" | "minLength" | "maxLength" => {
                assert!(v.is_u64(), "{at}.{k}");
            }
            _ => {}
        }
    }
}

/// Holds `v` to `s`, for the keywords above.
fn check(s: &Value, v: &Value, at: &str, errors: &mut Vec<String>) {
    let Some(o) = s.as_object() else {
        errors.push(format!("{at}: schema is not an object"));
        return;
    };
    for (k, kw) in o {
        match k.as_str() {
            "$schema" | "title" | "description" | "default" => {}
            "type" => {
                let types: Vec<&str> = match kw {
                    Value::String(t) => vec![t.as_str()],
                    Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                    _ => vec![],
                };
                let ok = types.iter().any(|t| match *t {
                    "object" => v.is_object(),
                    "array" => v.is_array(),
                    "string" => v.is_string(),
                    "boolean" => v.is_boolean(),
                    "null" => v.is_null(),
                    "integer" => v.is_u64() || v.is_i64(),
                    "number" => v.is_number(),
                    _ => false,
                });
                if !ok {
                    errors.push(format!("{at}: {v} is not of type {types:?}"));
                }
            }
            "const" => {
                if kw != v {
                    errors.push(format!("{at}: {v} is not {kw}"));
                }
            }
            "enum" => {
                if !kw.as_array().is_some_and(|a| a.contains(v)) {
                    errors.push(format!("{at}: {v} is not one of {kw}"));
                }
            }
            "required" => {
                for r in kw
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if v.as_object().is_some_and(|x| !x.contains_key(r)) {
                        errors.push(format!("{at}: lacks {r}"));
                    }
                }
            }
            "properties" => {
                if let (Some(props), Some(x)) = (kw.as_object(), v.as_object()) {
                    for (name, sub) in props {
                        if let Some(y) = x.get(name) {
                            check(sub, y, &format!("{at}.{name}"), errors);
                        }
                    }
                }
            }
            "additionalProperties" => {
                if let (Some(x), Some(props)) = (v.as_object(), o.get("properties")) {
                    for (name, y) in x {
                        if props.get(name).is_some() {
                            continue;
                        }
                        match kw {
                            Value::Bool(false) => errors.push(format!("{at}: {name} not allowed")),
                            Value::Bool(true) => {}
                            sub => check(sub, y, &format!("{at}.{name}"), errors),
                        }
                    }
                }
            }
            "items" => {
                for (i, x) in v.as_array().into_iter().flatten().enumerate() {
                    check(kw, x, &format!("{at}[{i}]"), errors);
                }
            }
            "minItems" | "maxItems" => {
                if let (Some(n), Some(a)) = (kw.as_u64(), v.as_array()) {
                    let len = a.len() as u64;
                    if (k == "minItems" && len < n) || (k == "maxItems" && len > n) {
                        errors.push(format!("{at}: {len} items, {k} {n}"));
                    }
                }
            }
            "minLength" | "maxLength" => {
                if let (Some(n), Some(t)) = (kw.as_u64(), v.as_str()) {
                    let len = t.chars().count() as u64;
                    if (k == "minLength" && len < n) || (k == "maxLength" && len > n) {
                        errors.push(format!("{at}: length {len}, {k} {n}"));
                    }
                }
            }
            "minimum" => {
                if let (Some(m), Some(x)) = (kw.as_f64(), v.as_f64())
                    && x < m
                {
                    errors.push(format!("{at}: {x} < {m}"));
                }
            }
            "maximum" => {
                if let (Some(m), Some(x)) = (kw.as_f64(), v.as_f64())
                    && x > m
                {
                    errors.push(format!("{at}: {x} > {m}"));
                }
            }
            "oneOf" => {
                let fits = kw
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|sub| {
                        let mut e = Vec::new();
                        check(sub, v, at, &mut e);
                        e.is_empty()
                    })
                    .count();
                if fits != 1 {
                    errors.push(format!("{at}: fits {fits} of oneOf"));
                }
            }
            other => errors.push(format!("{at}: keyword {other} not understood")),
        }
    }
}

fn holds(schema: &Value, v: &Value) {
    let mut errors = Vec::new();
    check(schema, v, "$", &mut errors);
    assert!(errors.is_empty(), "{errors:?}\n{v}");
}

/// A tool's entry; the history tools' as a server with both flags lists
/// them (their result schemas do not depend on the flags).
fn tool_schema(name: &str) -> Value {
    tools::list(Some(&history::tests::access(true, true)))
        .into_iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

#[test]
fn the_tool_table_is_fixed_and_its_schemas_are_json_schemas() {
    let list = tools::list(None);
    let names: Vec<&str> = list.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, tools::NAMES);
    assert_eq!(list, tools::list(None), "the same every time");
    for t in &list {
        let name = t["name"].as_str().unwrap();
        let o = t.as_object().unwrap();
        let keys: Vec<&str> = o.keys().map(String::as_str).collect();
        for k in [
            "name",
            "title",
            "description",
            "inputSchema",
            "outputSchema",
            "annotations",
        ] {
            assert!(keys.contains(&k), "{name}: {k}");
        }
        assert_eq!(keys.len(), 6, "{name}: {keys:?}");
        assert!(
            name.len() <= 128
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        );
        let input = &t["inputSchema"];
        assert_eq!(input["type"], "object", "{name}");
        assert_eq!(input["additionalProperties"], false, "{name}");
        assert_eq!(input["$schema"], tools::DIALECT);
        assert_eq!(t["outputSchema"]["$schema"], tools::DIALECT);
        schema_ok(input, name);
        schema_ok(&t["outputSchema"], name);
        // The annotations of the table.
        let a = &t["annotations"];
        let write = tools::writes(name);
        assert_eq!(a["readOnlyHint"], !write, "{name}");
        assert_eq!(a["openWorldHint"], name != "session_list", "{name}");
        if write {
            assert_eq!(a["destructiveHint"], true);
            assert_eq!(a["idempotentHint"], false);
            let d = t["description"].as_str().unwrap();
            // Typed at once; the AI tool is told to ask its own user.
            assert!(
                d.contains("at once") && d.contains("asks nobody") && d.contains("ask your user"),
                "{name}: {d}"
            );
        } else {
            assert!(a.get("destructiveHint").is_none(), "{name}");
        }
        // The descriptions name no terminal field the result lacks, and
        // the result schema always has the error branch.
        let err = &t["outputSchema"]["oneOf"][1];
        holds(err, &tools::error("forbidden", "no"));
    }
    // Every error name the server can give is in the schema's list.
    for e in [
        CtlError::Version,
        CtlError::NotFound("x".into()),
        CtlError::Usage("x".into()),
        CtlError::Failed("x".into()),
        CtlError::Keychain("x".into()),
        CtlError::Cancelled,
        CtlError::Client(ClientError::Timeout),
        CtlError::Client(ClientError::Transport(
            crabitty_session_transport::TransportError::NotRunning,
        )),
        CtlError::Closed(crabitty_session_proto::msg::ByeReason::Kicked),
        CtlError::Closed(crabitty_session_proto::msg::ByeReason::SessionEnded),
        CtlError::Closed(crabitty_session_proto::msg::ByeReason::ServerExit),
    ] {
        assert!(tools::ERROR_NAMES.contains(&error_name(&e)), "{e:?}");
    }
}

#[test]
fn error_names_map_the_command_lines_cases() {
    use crabitty_session_proto::msg::ErrorCode;
    use crabitty_session_transport::TransportError;
    let refused = |r: Refusal| CtlError::Refused {
        name: r,
        message: String::new(),
    };
    for (e, name) in [
        (refused(Refusal::Forbidden), "forbidden"),
        (refused(Refusal::Busy), "busy"),
        (refused(Refusal::NotFound), "not_found"),
        (refused(Refusal::Cancelled), "cancelled"),
        (
            CtlError::Client(ClientError::Transport(TransportError::NotRunning)),
            "daemon_not_running",
        ),
        (
            CtlError::Client(ClientError::Transport(TransportError::Io(
                std::io::Error::other("x"),
            ))),
            "transport",
        ),
        (CtlError::Client(ClientError::Timeout), "transport"),
        (CtlError::Version, "version"),
        (CtlError::NotFound("x".into()), "no_session"),
        (
            CtlError::Daemon {
                code: ErrorCode::NotFound,
                message: String::new(),
            },
            "no_session",
        ),
        (
            CtlError::Daemon {
                code: ErrorCode::Forbidden,
                message: String::new(),
            },
            "forbidden",
        ),
        (
            CtlError::Daemon {
                code: ErrorCode::Timeout,
                message: String::new(),
            },
            "timeout",
        ),
        (
            CtlError::Closed(crabitty_session_proto::msg::ByeReason::Kicked),
            "forbidden",
        ),
    ] {
        assert_eq!(error_name(&e), name, "{e:?}");
        assert!(tools::ERROR_NAMES.contains(&name), "{name}");
    }
    for n in tools::ERROR_NAMES.iter().take(Refusal::ALL.len()) {
        let r = Refusal::ALL.iter().find(|r| r.name() == *n);
        assert!(r.is_some(), "{n} is a refusal name");
    }
}

// ============================================================ arguments

fn args(v: Value) -> Map<String, Value> {
    obj(v)
}

fn reads(tool: &str, v: Value) -> Result<Call, String> {
    tools::read(tool, &args(v))
}

#[test]
fn every_argument_limit_at_and_past_its_edge() {
    use tools::CaptureKind;
    let ok =
        |tool: &str, v: Value| reads(tool, v.clone()).unwrap_or_else(|e| panic!("{tool} {v}: {e}"));
    let bad = |tool: &str, v: Value| {
        assert!(
            reads(tool, v.clone()).is_err(),
            "{tool} {v} should be refused"
        );
    };
    // Every tool: no unknown argument, the target's form and length.
    for t in tools::NAMES {
        bad(t, json!({ "nope": 1 }));
    }
    assert_eq!(ok("session_list", json!({})), Call::SessionList);
    bad("session_list", json!({ "target": "w" }));
    let long_target = "a".repeat(tools::TARGET_MAX + 1);
    for v in [
        json!({ "target": "" }),
        json!({ "target": long_target }),
        json!({ "target": "a b" }),
        json!({ "target": "w:0" }),
        json!({ "target": 5 }),
    ] {
        bad("pane_capture", v);
    }
    let Call::Capture { target, .. } = ok("pane_capture", json!({ "target": "work:2.%7" })) else {
        panic!()
    };
    assert_eq!(target.unwrap().to_string(), "work:2.%7");
    ok("pane_capture", json!({ "target": "a".repeat(64) + ":1.1" }));

    // pane_capture
    assert!(matches!(
        ok("pane_capture", json!({})),
        Call::Capture {
            what: CaptureKind::Screen,
            max_bytes: 0,
            ..
        }
    ));
    assert!(matches!(
        ok("pane_capture", json!({ "what": "tail", "rows": 1 })),
        Call::Capture {
            what: CaptureKind::Tail(1),
            ..
        }
    ));
    ok("pane_capture", json!({ "what": "tail", "rows": 2000 }));
    bad("pane_capture", json!({ "what": "tail", "rows": 2001 }));
    bad("pane_capture", json!({ "what": "tail", "rows": 0 }));
    bad("pane_capture", json!({ "what": "tail" }));
    bad("pane_capture", json!({ "what": "tail", "rows": 1.5 }));
    bad("pane_capture", json!({ "what": "screen", "rows": 3 }));
    bad("pane_capture", json!({ "rows": 3 }));
    assert!(matches!(
        ok("pane_capture", json!({ "what": "command", "record": 41 })),
        Call::Capture {
            what: CaptureKind::Command(41),
            ..
        }
    ));
    bad("pane_capture", json!({ "what": "command" }));
    bad("pane_capture", json!({ "what": "command", "record": -1 }));
    bad(
        "pane_capture",
        json!({ "what": "tail", "rows": 3, "record": 1 }),
    );
    bad("pane_capture", json!({ "what": "rows" }));
    ok("pane_capture", json!({ "max_bytes": 1 }));
    ok("pane_capture", json!({ "max_bytes": 983_040 }));
    bad("pane_capture", json!({ "max_bytes": 983_041 }));
    bad("pane_capture", json!({ "max_bytes": 0 }));

    // pane_read
    let Call::Read {
        start,
        wait_ms,
        max_rows,
        cursor,
        ..
    } = ok("pane_read", json!({}))
    else {
        panic!()
    };
    assert_eq!(
        (start, wait_ms, max_rows, cursor),
        (crabitty_session_proto::control::ReadStart::Now, 0, 0, None)
    );
    ok(
        "pane_read",
        json!({ "wait_ms": 30_000, "max_rows": 2000, "from": "oldest" }),
    );
    bad("pane_read", json!({ "wait_ms": 30_001 }));
    bad("pane_read", json!({ "max_rows": 2001 }));
    bad("pane_read", json!({ "max_rows": 0 }));
    ok("pane_read", json!({ "cursor": "1.2.3" }));
    bad("pane_read", json!({ "cursor": "x" }));
    bad("pane_read", json!({ "cursor": "1.2.3", "from": "screen" }));
    bad("pane_read", json!({ "from": "later" }));

    // pane_wait
    bad("pane_wait", json!({}));
    bad("pane_wait", json!({ "until": [] }));
    bad("pane_wait", json!({ "until": {"prompt": true} }));
    let four =
        json!([{"prompt": true}, {"exit": true}, {"ended": true, "after": 3}, {"silence_ms": 250}]);
    let Call::Wait {
        until, timeout_ms, ..
    } = ok("pane_wait", json!({ "until": four }))
    else {
        panic!()
    };
    assert_eq!(until.len(), 4);
    assert_eq!(timeout_ms, tools::TIMEOUT_DEFAULT_MS);
    bad(
        "pane_wait",
        json!({ "until": [{"exit": true}, {"exit": true}, {"exit": true}, {"exit": true}, {"exit": true}] }),
    );
    for c in [
        json!({"prompt": false}),
        json!({"prompt": true, "exit": true}),
        json!({"ended": 1}),
        json!({"ended": true, "after": -2}),
        json!({"text": ""}),
        json!({"text": "x".repeat(257)}),
        json!({"text": "a\nb"}),
        json!({"text": "ok", "scope": "all"}),
        json!({"silence_ms": 249}),
        json!({"silence_ms": 600_001}),
        json!({"exit": "yes"}),
        json!({}),
        json!(3),
    ] {
        bad("pane_wait", json!({ "until": [c] }));
    }
    for c in [
        json!({"text": "x".repeat(256)}),
        json!({"text": "ok", "scope": "screen"}),
        json!({"silence_ms": 600_000}),
        json!({"ended": true}),
    ] {
        ok("pane_wait", json!({ "until": [c] }));
    }
    ok(
        "pane_wait",
        json!({ "until": [{"exit": true}], "timeout_ms": 600_000 }),
    );
    ok(
        "pane_wait",
        json!({ "until": [{"exit": true}], "timeout_ms": 0 }),
    );
    bad(
        "pane_wait",
        json!({ "until": [{"exit": true}], "timeout_ms": 600_001 }),
    );

    // pane_commands
    let Call::Commands { after, max, .. } = ok("pane_commands", json!({})) else {
        panic!()
    };
    assert_eq!((after, max), (0, 128));
    ok("pane_commands", json!({ "max": 128, "after": u64::MAX }));
    ok("pane_commands", json!({ "max": 1 }));
    bad("pane_commands", json!({ "max": 129 }));
    bad("pane_commands", json!({ "max": 0 }));

    // pane_send
    let max = crabitty_session_proto::control::SEND_MAX;
    bad("pane_send", json!({}));
    bad("pane_send", json!({ "text": 5 }));
    bad("pane_send", json!({ "text": "" }));
    ok("pane_send", json!({ "text": "", "enter": true }));
    ok("pane_send", json!({ "text": "x".repeat(max) }));
    bad("pane_send", json!({ "text": "x".repeat(max + 1) }));
    bad(
        "pane_send",
        json!({ "text": "x".repeat(max), "enter": true }),
    );
    ok(
        "pane_send",
        json!({ "text": "x".repeat(max), "enter": true, "paste": true }),
    );
    bad(
        "pane_send",
        json!({ "text": "x".repeat(tools::SEND_TEXT_MAX + 1), "paste": true }),
    );
    bad("pane_send", json!({ "text": "x", "paste": "yes" }));
    bad("pane_send", json!({ "text": "x", "enter": 1 }));

    // pane_run
    let Call::Run {
        timeout_ms,
        max_output,
        ..
    } = ok("pane_run", json!({ "command": "ls" }))
    else {
        panic!()
    };
    assert_eq!((timeout_ms, max_output), (60_000, 65_536));
    bad("pane_run", json!({}));
    bad("pane_run", json!({ "command": "" }));
    bad("pane_run", json!({ "command": "   " }));
    ok("pane_run", json!({ "command": "x".repeat(4096) }));
    bad("pane_run", json!({ "command": "x".repeat(4097) }));
    bad("pane_run", json!({ "command": "a\nb" }));
    bad("pane_run", json!({ "command": "a\u{1b}b" }));
    ok("pane_run", json!({ "command": "a\tb" }));
    ok(
        "pane_run",
        json!({ "command": "x", "timeout_ms": 600_000, "max_output": 983_040 }),
    );
    ok(
        "pane_run",
        json!({ "command": "x", "timeout_ms": 0, "max_output": 0 }),
    );
    bad("pane_run", json!({ "command": "x", "timeout_ms": 600_001 }));
    bad("pane_run", json!({ "command": "x", "max_output": 983_041 }));
}

// ============================================================ results

#[test]
fn results_put_terminal_text_under_terminal() {
    let v = tools::ok(
        json!({
            "v": 1,
            "pane": 3,
            "rows": [{"text": "hi", "wrapped": false}],
            "exit_code": 1,
            "end": "finished",
            "untrusted": ["rows", "exit_code", "end"],
        }),
        &["exit_code"],
    );
    assert_eq!(v["ok"], true);
    assert_eq!(v["exit_code"], 1, "beside terminal");
    assert!(v.get("rows").is_none() && v.get("end").is_none() && v.get("untrusted").is_none());
    assert_eq!(v["terminal"]["untrusted"], true);
    assert_eq!(v["terminal"]["note"], tools::NOTE);
    assert_eq!(v["terminal"]["rows"][0]["text"], "hi");
    assert_eq!(v["terminal"]["end"], "finished");
    let r = tools::call_result(v.clone());
    assert_eq!(r["isError"], false);
    assert_eq!(r["structuredContent"], v);
    let text: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, v);
    assert_eq!(r["content"].as_array().unwrap().len(), 1);
    let e = tools::call_result(tools::error("forbidden", "no right to write"));
    assert_eq!(e["isError"], true);
    assert_eq!(e["structuredContent"]["error"]["name"], "forbidden");
    // A direction override in terminal text is escaped in the text block,
    // the same value for a JSON reader.
    let v = tools::ok(
        json!({ "v": 1, "rows": "\u{202e}x", "untrusted": ["rows"] }),
        &[],
    );
    let r = tools::call_result(v);
    let t = r["content"][0]["text"].as_str().unwrap();
    assert!(!t.contains('\u{202e}') && t.contains("\\u202e"), "{t}");
}

// ============================================================ fuzz body

#[test]
fn the_input_fuzz_body_holds_on_a_few_inputs() {
    for d in [&b""[..], b"\x00", b"pane_send", b"\xff\xfe", &[b'a'; 300]] {
        wire::fuzz_mcp_input(d);
    }
    wire::fuzz_mcp_input(b"\x05{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n[1]\n");
}

// ============================================================ labels

#[test]
fn the_label_is_mcp_and_the_clients_name_cut_to_64_bytes() {
    assert_eq!(label(None), "mcp:");
    assert_eq!(label(Some("")), "mcp:");
    assert_eq!(label(Some("claude-code")), "mcp:claude-code");
    assert_eq!(
        label(Some("a\u{1b}[31mb\nc\u{202e}d\u{200b}e")),
        "mcp:a[31mbcde"
    );
    let long = label(Some(&"é".repeat(100)));
    assert!(long.len() <= 64 && long.starts_with("mcp:é"), "{long}");
    assert_eq!(long.len(), 64);
    let odd = label(Some(&format!("x{}", "é".repeat(100))));
    assert_eq!(odd.len(), 63, "cut at a character boundary: {odd}");
    assert!(crabitty_session_proto::text::is_clean(&long, 64));
}

// ============================================================ legacy

#[test]
fn initialize_answers_its_version_or_the_newest_older_one() {
    let id = json!(1);
    for (asked, got) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("1900-01-01", "2025-11-25"),
        ("2026-07-28", "2025-11-25"),
    ] {
        let p = obj(json!({
            "protocolVersion": asked,
            "capabilities": {},
            "clientInfo": { "name": "old", "version": "1" },
        }));
        let (h, r) =
            legacy::initialize(&id, Some(&p), json!({"name": "n", "version": "v"})).unwrap();
        assert_eq!(h.version, got);
        assert_eq!(h.client.as_deref(), Some("old"));
        assert_eq!(r["protocolVersion"], got);
        assert_eq!(r["capabilities"], json!({ "tools": {} }));
        assert_eq!(r["instructions"], tools::INSTRUCTIONS);
        assert!(r.get("resultType").is_none());
    }
    for p in [
        None,
        Some(obj(json!({ "capabilities": {}, "clientInfo": {} }))),
        Some(obj(
            json!({ "protocolVersion": "2025-11-25", "clientInfo": {} }),
        )),
        Some(obj(
            json!({ "protocolVersion": "2025-11-25", "capabilities": {} }),
        )),
    ] {
        let e = legacy::initialize(&id, p.as_ref(), json!({})).unwrap_err();
        assert_eq!(e.code, wire::INVALID_PARAMS);
    }
    assert_eq!(
        legacy::shape(
            json!({"resultType": "complete", "ttlMs": 1, "cacheScope": "private", "_meta": {}, "tools": []})
        ),
        json!({ "tools": [] })
    );
}

// ============================================================ over pipes

/// A writer into a buffer the test reads.
#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// A connector whose daemon socket can be changed (no daemon at first).
struct Switch(Mutex<std::path::PathBuf>);

impl Connector for Switch {
    fn connect(
        &self,
        _: Option<&str>,
        _: Option<&std::path::Path>,
        _: bool,
    ) -> Result<Box<dyn super::super::port::Port>, ClientError> {
        Err(ClientError::Unsupported("not here"))
    }
    fn local_endpoint(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn calls(
        &self,
        _: Option<&std::path::Path>,
        features: u64,
    ) -> Result<Box<dyn CallPort>, ClientError> {
        let p = self.0.lock().unwrap().clone();
        Live::at(&p).calls(None, features)
    }
}

fn setup_at(socket: &std::path::Path) -> Setup {
    Setup {
        connector: Arc::new(Live::at(socket)),
        session: None,
        rights: Rights::NONE,
        token: None,
        own: None,
        history: None,
    }
}

/// The server over pipes.
struct Mcp {
    stdin: Option<std::io::PipeWriter>,
    lines: Receiver<String>,
    all: Arc<Mutex<Vec<String>>>,
    err: Buf,
    server: Option<JoinHandle<u8>>,
    next: u64,
    client: String,
}

impl Mcp {
    fn start(setup: Setup) -> Self {
        let (in_r, in_w) = std::io::pipe().unwrap();
        let (out_r, out_w) = std::io::pipe().unwrap();
        let err = Buf::default();
        let e2 = err.clone();
        let out = Arc::new(Out::new(Box::new(out_w)));
        let server = std::thread::spawn(move || serve(Box::new(in_r), out, Box::new(e2), setup));
        let (tx, lines) = mpsc::channel();
        let all = Arc::new(Mutex::new(Vec::new()));
        let all2 = Arc::clone(&all);
        std::thread::spawn(move || {
            let mut r = BufReader::new(out_r);
            loop {
                let mut l = String::new();
                match r.read_line(&mut l) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        // Every line is whole, one JSON-RPC message.
                        assert!(l.ends_with('\n'), "a cut line: {l:?}");
                        all2.lock().unwrap().push(l.clone());
                        let _ = tx.send(l);
                    }
                }
            }
        });
        Self {
            stdin: Some(in_w),
            lines,
            all,
            err,
            server: Some(server),
            next: 1,
            client: "tester".into(),
        }
    }

    fn raw(&mut self, line: &str) {
        let w = self.stdin.as_mut().unwrap();
        w.write_all(line.as_bytes()).unwrap();
        w.write_all(b"\n").unwrap();
        w.flush().unwrap();
    }

    fn send(&mut self, v: &Value) {
        let s = v.to_string();
        self.raw(&s);
    }

    fn recv_within(&self, d: Duration) -> Option<Value> {
        let l = self.lines.recv_timeout(d).ok()?;
        Some(serde_json::from_str(&l).unwrap_or_else(|e| panic!("{e}: {l}")))
    }

    fn recv(&self) -> Value {
        self.recv_within(Duration::from_secs(30))
            .unwrap_or_else(|| panic!("no answer; stderr: {}", self.err.text()))
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Sends a request; its id.
    fn ask(&mut self, method: &str, params: Value) -> u64 {
        let id = self.id();
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    /// The response to `id` (the next line must be it).
    fn answer(&self, id: u64) -> Value {
        let r = self.recv();
        assert_eq!(r["id"], id, "{r}");
        r
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.ask(method, params);
        self.answer(id)
    }

    /// Sends a tool call of the stateless form; its id.
    fn send_call(&mut self, tool: &str, args: Value) -> u64 {
        let m = meta(&self.client.clone());
        self.ask(
            "tools/call",
            json!({ "name": tool, "arguments": args, "_meta": m }),
        )
    }

    /// The result of the call `id`, checked against the tool's schema.
    fn result(&self, id: u64, tool: &str) -> Value {
        let r = self.answer(id);
        let res = r
            .get("result")
            .unwrap_or_else(|| panic!("not a result: {r}"))
            .clone();
        checked(tool, &res);
        res["structuredContent"].clone()
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        let id = self.send_call(tool, args);
        self.result(id, tool)
    }

    /// Closes standard input; the exit status, every line and standard
    /// error.
    fn end(mut self) -> (u8, Vec<String>, String) {
        self.stdin.take();
        let code = self.server.take().unwrap().join().unwrap();
        // The stdout pipe closes with the server's last handle.
        std::thread::sleep(Duration::from_millis(50));
        let all = self.all.lock().unwrap().clone();
        for l in &all {
            let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"));
            assert_eq!(v["jsonrpc"], "2.0", "{l}");
            assert!(v.get("method").is_none(), "the server sent a request: {l}");
        }
        (code, all, self.err.text())
    }
}

/// A tool call's result: its schema holds, its text block is the same
/// JSON, `isError` says the same as `ok`.
fn checked(tool: &str, res: &Value) {
    let s = &res["structuredContent"];
    holds(&tool_schema(tool)["outputSchema"], s);
    let text: Value = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&text, s);
    assert_eq!(res["isError"], s["ok"] == false, "{res}");
}

/// The ok result, or a panic naming the error.
fn ok_of(v: Value) -> Value {
    assert_eq!(v["ok"], true, "{v}");
    v
}

fn err_of(v: &Value) -> &str {
    assert_eq!(v["ok"], false, "{v}");
    v["error"]["name"].as_str().unwrap()
}

/// `v` without its `terminal` field, as text.
fn outside_terminal(v: &Value) -> String {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("terminal");
    }
    v.to_string()
}

/// The labels of the session's control attachments as the owner was last
/// told, once `f` holds for them.
fn roster(owner: &TestConn, what: &str, f: impl Fn(&[String]) -> bool) -> Vec<String> {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no roster where {what}");
        if let Some(ControlMsg::ControlNotice { controls, .. }) = owner.recv_control(left) {
            let labels: Vec<String> = controls.into_iter().map(|c| c.label).collect();
            if f(&labels) {
                return labels;
            }
        }
    }
}

#[test]
fn discover_list_and_no_daemon_then_a_daemon() {
    let td = ct::daemon("");
    let switch = Arc::new(Switch(Mutex::new(td.socket.with_file_name("none.sock"))));
    let mut m = Mcp::start(Setup {
        connector: switch.clone(),
        ..setup_at(&td.socket)
    });
    let d = m.request("server/discover", json!({ "_meta": meta("t") }));
    let r = &d["result"];
    assert_eq!(r["resultType"], "complete");
    assert_eq!(r["supportedVersions"], json!([wire::MODERN]));
    assert_eq!(r["capabilities"], json!({ "tools": {} }));
    assert_eq!(r["cacheScope"], "private");
    assert_eq!(r["ttlMs"], 3_600_000);
    assert_eq!(r["instructions"], tools::INSTRUCTIONS);
    assert_eq!(
        r["_meta"][wire::META_SERVER]["name"],
        crabitty_brand::BINARY_NAME
    );
    let l1 = m.request("tools/list", json!({ "_meta": meta("t") }));
    assert_eq!(l1["result"]["tools"].as_array().unwrap().len(), 7);
    assert_eq!(l1["result"]["cacheScope"], "private");
    assert_eq!(l1["result"]["ttlMs"], 3_600_000);
    assert!(l1["result"].get("nextCursor").is_none());
    // No daemon: the call says so, the server stays.
    let v = m.call("pane_capture", json!({}));
    assert_eq!(err_of(&v), "daemon_not_running");
    let v = m.call("session_list", json!({}));
    assert_eq!(err_of(&v), "daemon_not_running");
    // The list is the same without and with a daemon, before and after
    // calls.
    let owner = td.connect();
    ct::session(&owner, "work");
    *switch.0.lock().unwrap() = td.socket.clone();
    let v = ok_of(m.call("pane_capture", json!({ "target": "work" })));
    assert!(v["pane"].as_u64().is_some());
    let l2 = m.request("tools/list", json!({ "_meta": meta("other") }));
    assert_eq!(l1["result"]["tools"], l2["result"]["tools"]);
    // Errors of the protocol.
    let e = m.request(
        "tools/call",
        json!({ "name": "nope", "arguments": {}, "_meta": meta("t") }),
    );
    assert_eq!(e["error"]["code"], wire::INVALID_PARAMS);
    assert_eq!(e["error"]["message"], "Unknown tool: nope");
    let e = m.request("tools/call", json!({ "arguments": {}, "_meta": meta("t") }));
    assert_eq!(e["error"]["code"], wire::INVALID_PARAMS);
    let e = m.request(
        "tools/call",
        json!({ "name": "session_list", "arguments": [], "_meta": meta("t") }),
    );
    assert_eq!(e["error"]["code"], wire::INVALID_PARAMS);
    let e = m.request(
        "server/discover",
        json!({ "_meta": { wire::META_VERSION: "1900-01-01", wire::META_CAPABILITIES: {} } }),
    );
    assert_eq!(e["error"]["code"], wire::UNSUPPORTED_VERSION);
    assert_eq!(e["error"]["data"]["requested"], "1900-01-01");
    assert_eq!(e["error"]["data"]["supported"][0], wire::MODERN);
    let e = m.request(
        "tools/list",
        json!({ "_meta": { wire::META_VERSION: "2025-11-25", wire::META_CAPABILITIES: {} } }),
    );
    assert_eq!(e["error"]["code"], wire::UNSUPPORTED_VERSION);
    let e = m.request("resources/list", json!({ "_meta": meta("t") }));
    assert_eq!(e["error"]["code"], wire::METHOD_NOT_FOUND);
    let e = m.request("ping", json!({ "_meta": meta("t") }));
    assert_eq!(e["error"]["code"], wire::METHOD_NOT_FOUND);
    // Without _meta and without initialize: -32602, ping excepted.
    let e = m.request("tools/list", json!({}));
    assert_eq!(e["error"]["code"], wire::INVALID_PARAMS);
    let p = m.request("ping", json!({}));
    assert_eq!(p["result"], json!({}));
    // Malformed lines: errors without an id where none can be read.
    m.raw("{not json");
    let e = m.recv();
    assert_eq!(e["error"]["code"], wire::PARSE_ERROR);
    assert!(e.get("id").is_none());
    m.raw(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#);
    assert_eq!(m.recv()["error"]["code"], wire::INVALID_REQUEST);
    // A response and an unknown notification are ignored.
    m.raw(r#"{"jsonrpc":"2.0","id":9,"result":{}}"#);
    m.raw(r#"{"jsonrpc":"2.0","method":"notifications/whatever"}"#);
    let p = m.request("ping", json!({}));
    assert_eq!(p["result"], json!({}));
    let (code, _, err) = m.end();
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("standard input ended"), "{err}");
}

#[test]
fn every_tool_on_its_good_path_and_no_terminal_text_outside_terminal() {
    let td = ct::daemon("");
    let owner = td.connect();
    let p = ct::session(&owner, "work");
    let before = ct::sessions(&td)
        .into_iter()
        .find(|s| s.name == "work")
        .map(|s| (s.cols, s.rows, s.clients))
        .unwrap();
    // The marker as output, as the pane's title, as a command line that
    // ran, and as its output.
    ct::out(
        td.scripts(),
        p,
        &format!("\x1b]2;{MARK} title\x07{MARK} printed\r\n"),
    );
    ct::out(
        td.scripts(),
        p,
        &format!("{A}$ {B}echo {MARK}\r\n{C}{MARK} out\r\n{D0}{A}$ {B}"),
    );
    let keys = Keys::default();
    ct::eventually("the prompt taken", || {
        ct::ctl_at(
            &td.socket,
            &["wait", "-t", "work", "--prompt", "--timeout", "1s"],
            b"",
            &keys,
        )
        .code
            == 0
    });
    // No --rights: every right, as the other commands ask.
    let mut m = Mcp::start(setup_at(&td.socket));
    let mut results = Vec::new();
    let mut calls: Vec<(&str, Value)> = vec![
        ("session_list", json!({})),
        ("pane_capture", json!({ "target": "work" })),
        (
            "pane_capture",
            json!({ "target": format!("%{}", p.0), "what": "tail", "rows": 50 }),
        ),
        ("pane_read", json!({ "target": "work", "from": "screen" })),
        (
            "pane_read",
            json!({ "target": "work:1.1", "from": "oldest", "wait_ms": 0 }),
        ),
        (
            "pane_wait",
            json!({ "target": "work", "until": [{"ended": true, "after": 0}] }),
        ),
        (
            "pane_wait",
            json!({ "target": "work", "until": [{"text": "never here"}, {"prompt": true}], "timeout_ms": 1000 }),
        ),
        ("pane_commands", json!({ "target": "work" })),
    ];
    for (tool, args) in calls.drain(..) {
        let v = ok_of(m.call(tool, args.clone()));
        results.push((tool, args, v));
    }
    // The record the shell reported, and its output.
    let records = results[7].2["terminal"]["records"]
        .as_array()
        .unwrap()
        .clone();
    let rec = records.last().unwrap()["id"].as_u64().unwrap();
    assert!(
        records.last().unwrap()["command"]
            .as_str()
            .unwrap()
            .contains(MARK)
    );
    let v = ok_of(m.call(
        "pane_capture",
        json!({ "target": "work", "what": "command", "record": rec }),
    ));
    results.push(("pane_capture", json!({}), v));
    // A run: typed at once, its output carries the marker.
    let typed = td.scripts().written(p).len();
    let shell_side = ct::shell_answers(
        td.scripts().clone(),
        p,
        "printf x",
        "zqv-marker-5521 ran\r\n",
        0,
    );
    let id = m.send_call(
        "pane_run",
        json!({ "target": "work", "command": "printf x" }),
    );
    shell_side.join().unwrap();
    let v = ok_of(m.result(id, "pane_run"));
    assert_eq!(v["exit_code"], 0);
    let all = td.scripts().written(p);
    let line = &all[typed..];
    assert!(line.windows(8).any(|w| w == b"printf x"), "{line:?}");
    assert!(v["terminal"]["output"].as_str().unwrap().contains(MARK));
    results.push(("pane_run", json!({}), v));
    // What each tool returned.
    let sl = &results[0].2;
    let s = &sl["sessions"][0];
    assert_eq!(s["name"], "work");
    assert_eq!(s["active_pane"], p.0);
    assert_eq!(s["positions"][0]["id"], p.0);
    assert_eq!(sl["default_session"], s["id"]);
    let cap = &results[1].2;
    assert_eq!(cap["pane"], p.0);
    assert!(cap["terminal"]["rows"].to_string().contains(MARK));
    assert!(results[3].2["terminal"]["rows"].to_string().contains(MARK));
    let w = &results[5].2;
    assert_eq!(w["met"], "ended");
    assert_eq!(w["met_index"], 0);
    assert!(
        w["terminal"]["record"]["command"]
            .as_str()
            .unwrap()
            .contains(MARK)
    );
    assert_eq!(results[6].2["met"], "prompt");
    assert_eq!(results[6].2["met_index"], 1);
    assert!(results[8].2["terminal"]["rows"].to_string().contains(MARK));
    // The marker is under terminal and nowhere else, in every result.
    for (tool, args, v) in &results {
        assert!(!outside_terminal(v).contains(MARK), "{tool} {args}: {v}");
    }
    let (code, lines, err) = m.end();
    assert_eq!(code, 0);
    assert!(!err.contains(MARK), "{err}");
    for l in &lines {
        let r: Value = serde_json::from_str(l).unwrap();
        let mut outer = r.clone();
        if let Some(res) = outer.get_mut("result").and_then(Value::as_object_mut) {
            res.remove("structuredContent");
            res.remove("content");
        }
        assert!(!outer.to_string().contains(MARK), "{l}");
        if let Some(t) = r.pointer("/result/content/0/text").and_then(Value::as_str) {
            let inner: Value = serde_json::from_str(t).unwrap();
            assert!(!outside_terminal(&inner).contains(MARK), "{t}");
        }
    }
    // The attachments changed nothing the owner sees, and are gone.
    let after = ct::sessions(&td)
        .into_iter()
        .find(|s| s.name == "work")
        .map(|s| (s.cols, s.rows, s.clients))
        .unwrap();
    assert_eq!(after, before);
    roster(&owner, "empty", <[String]>::is_empty);
}

#[test]
fn writes_are_typed_at_once_and_nobody_is_asked() {
    let td = ct::daemon("");
    let owner = td.connect();
    let p = ct::session(&owner, "work");
    let lone = ct::detached(&td, "lone");
    let mut m = Mcp::start(setup_at(&td.socket));
    // With the owner attached: typed at once, the result says what went.
    let v = ok_of(m.call(
        "pane_send",
        json!({ "target": "work", "text": "rm -rf x", "enter": true }),
    ));
    assert_eq!(
        (v["pane"].as_u64(), v["written"].as_u64()),
        (Some(p.0), Some(9))
    );
    ct::eventually("the bytes at the pane", || {
        td.scripts().written(p) == b"rm -rf x\r"
    });
    let v = ok_of(m.call(
        "pane_send",
        json!({ "target": "work", "text": "make test", "enter": true }),
    ));
    assert_eq!(v["written"].as_u64(), Some(10));
    ct::eventually("the second write at the pane", || {
        td.scripts().written(p) == b"rm -rf x\rmake test\r"
    });
    // Nobody attached: typed all the same.
    let v = ok_of(m.call("pane_send", json!({ "target": "lone", "text": "ls" })));
    assert_eq!(v["written"].as_u64(), Some(2));
    ct::eventually("the bytes at the pane nobody watches", || {
        td.scripts().written(lone) == b"ls"
    });
    // Text the terminal just showed is typed back when asked: the terminal
    // no longer holds it. It stays under terminal in what the tool read.
    let line = format!("echo this line came from the screen {MARK}");
    ct::out(td.scripts(), lone, &format!("{line}\r\n"));
    ct::eventually("the line on the screen", || {
        let v = m_capture(&td, "lone");
        v.contains(&line)
    });
    let v = ok_of(m.call("pane_capture", json!({ "target": "lone" })));
    assert!(v["terminal"]["rows"].to_string().contains(&line));
    assert!(!outside_terminal(&v).contains(MARK));
    let v = ok_of(m.call(
        "pane_send",
        json!({ "target": "lone", "text": line, "enter": true }),
    ));
    assert_eq!(v["written"].as_u64(), Some(line.len() as u64 + 1));
    let want = format!("ls{line}\r");
    ct::eventually("the line typed back", || {
        td.scripts().written(lone) == want.as_bytes()
    });
    // Over 4096 bytes is typed as well: only the 64 KiB limit remains.
    let v = ok_of(m.call(
        "pane_send",
        json!({ "target": "work", "text": "x".repeat(5000) }),
    ));
    assert_eq!(v["written"].as_u64(), Some(5000));
    ct::eventually("the long write at the pane", || {
        td.scripts().written(p).len() == 9 + 10 + 5000
    });
    // A run away from a prompt: refused, nothing typed, nobody asked.
    let v = m.call("pane_run", json!({ "target": "work", "command": "true" }));
    assert_eq!(err_of(&v), "no_integration");
    ct::shell(&td, p, "work");
    let typed = td.scripts().written(p).len();
    // `false` returns code 1, as a result that is not an error.
    let shell_side = ct::shell_answers(td.scripts().clone(), p, "false", "", 1);
    let id = m.send_call("pane_run", json!({ "target": "work", "command": "false" }));
    shell_side.join().unwrap();
    let v = ok_of(m.result(id, "pane_run"));
    assert_eq!(v["exit_code"], 1);
    assert_eq!(v["finished"], true);
    assert_eq!(v["terminal"]["end"], "finished");
    assert!(td.scripts().written(p).len() > typed);
    // A command running: not at a prompt.
    ct::out(td.scripts(), p, &format!("sleep 9\r\n{C}"));
    let before = td.scripts().written(p).len();
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let v = m.call("pane_run", json!({ "target": "work", "command": "ls" }));
        if err_of(&v) == "not_at_prompt" {
            break;
        }
        assert!(Instant::now() < end, "{v}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(td.scripts().written(p).len(), before);
    // A write tool refuses the pane the server runs in.
    drop(m.end());
    let sid = ct::sessions(&td)
        .into_iter()
        .find(|s| s.name == "work")
        .unwrap()
        .id;
    let epoch = {
        let mut port = Live::at(&td.socket)
            .calls(None, super::super::control::CALL_FEATURES)
            .unwrap();
        let _ = control::list_sessions(port.as_mut());
        port.daemon_epoch()
    };
    let mut s = setup_at(&td.socket);
    s.own = Some(OwnPane {
        epoch,
        session: sid.0,
        pane: p.0,
    });
    let mut m = Mcp::start(s);
    let v = m.call("pane_send", json!({ "target": "work", "text": "ls" }));
    assert_eq!(err_of(&v), "invalid");
    ok_of(m.call("pane_capture", json!({ "target": "work" })));
    drop(m.end());
}

/// The screen of `session` through the command line.
fn m_capture(td: &TestDaemon, session: &str) -> String {
    ct::ctl_at(
        &td.socket,
        &["capture", "-t", session],
        b"",
        &Keys::default(),
    )
    .out
}

#[test]
fn a_cancel_or_the_end_of_input_withdraws_a_call_in_flight() {
    let td = ct::daemon("");
    let owner = td.connect();
    let p = ct::session(&owner, "work");
    let mut m = Mcp::start(setup_at(&td.socket));
    let never =
        || json!({ "target": "work", "until": [{"text": "never shown"}], "timeout_ms": 20_000 });
    // A cancel notice: the call is withdrawn and gets no response.
    let id = m.send_call("pane_wait", never());
    std::thread::sleep(Duration::from_millis(200));
    m.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id, "reason": "user" } }));
    let other = m.ask("tools/list", json!({ "_meta": meta("t") }));
    let r = m.recv();
    assert_eq!(r["id"], other, "the cancelled call got no response: {r}");
    assert!(m.recv_within(Duration::from_millis(500)).is_none());
    // A cancel for an unknown or finished request is ignored.
    m.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 999 } }));
    m.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": [1] } }));
    // A pane_wait in flight does not hold up a list, a call or a cancel.
    let wait = m.send_call("pane_wait", never());
    std::thread::sleep(Duration::from_millis(200));
    let t0 = Instant::now();
    let l = m.request("tools/list", json!({ "_meta": meta("t") }));
    assert!(l.get("result").is_some());
    ok_of(m.call("pane_capture", json!({ "target": "work" })));
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    m.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": wait } }));
    // A request with an id still in flight is refused.
    let busy = m.send_call("pane_wait", never());
    std::thread::sleep(Duration::from_millis(200));
    m.send(&json!({ "jsonrpc": "2.0", "id": busy, "method": "ping" }));
    let e = m.recv();
    assert_eq!(
        (e["id"].as_u64(), e["error"]["code"].as_i64()),
        (Some(busy), Some(wire::INVALID_REQUEST))
    );
    // The end of standard input: the call is withdrawn, the attachments
    // close, the process ends with 0 and no response.
    let (code, lines, err) = m.end();
    assert_eq!(code, 0, "{err}");
    assert!(
        !lines
            .iter()
            .any(|l| l.contains(&format!("\"id\":{busy},")) && l.contains("result"))
    );
    assert!(!lines.iter().any(|l| l.contains(&format!("\"id\":{wait},"))));
    assert!(td.scripts().written(p).is_empty());
    roster(&owner, "empty", <[String]>::is_empty);
    assert!(
        err.contains("pane_wait pane %") && err.contains("cancelled"),
        "{err}"
    );
}

#[test]
fn one_attachment_per_client_name_and_at_most_four() {
    let td = ct::daemon("");
    let owner = td.connect();
    ct::session(&owner, "work");
    let mut m = Mcp::start(setup_at(&td.socket));
    m.client = "alpha".into();
    ok_of(m.call("pane_capture", json!({ "target": "work" })));
    roster(&owner, "alpha", |l| l == ["mcp:alpha"]);
    // Another client name: its own attachment; the first one goes.
    m.client = "beta".into();
    ok_of(m.call("pane_capture", json!({ "target": "work" })));
    roster(&owner, "beta only", |l| l == ["mcp:beta"]);
    // The older form: the name given at initialize.
    let r = m.request(
        "initialize",
        json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "gamma", "version": "1" } }),
    );
    assert_eq!(r["result"]["protocolVersion"], "2025-11-25");
    let id = m.ask(
        "tools/call",
        json!({ "name": "pane_capture", "arguments": { "target": "work" } }),
    );
    let r = m.answer(id);
    assert!(r["result"].get("resultType").is_none(), "{r}");
    assert!(r["result"].get("_meta").is_none(), "{r}");
    checked("pane_capture", &r["result"]);
    roster(&owner, "gamma only", |l| l == ["mcp:gamma"]);
    // Five sessions: the one used least recently is closed.
    let owners: Vec<TestConn> = (1..=4)
        .map(|i| {
            let o = td.connect();
            ct::session(&o, &format!("s{i}"));
            o
        })
        .collect();
    m.client = "beta".into();
    for i in 1..=4 {
        ok_of(m.call("pane_capture", json!({ "target": format!("s{i}") })));
    }
    roster(&owner, "work's attachments closed", <[String]>::is_empty);
    roster(&owners[3], "s4's attachment", |l| l == ["mcp:beta"]);
    drop(m.end());
    for o in &owners {
        roster(o, "closed at the end", <[String]>::is_empty);
    }
}

#[test]
fn the_older_handshake_end_to_end() {
    let td = ct::daemon("");
    let owner = td.connect();
    ct::session(&owner, "work");
    for (asked, got) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2099-01-01", "2025-11-25"),
    ] {
        let mut m = Mcp::start(setup_at(&td.socket));
        // Before initialize: only ping.
        let e = m.request("tools/list", json!({}));
        assert_eq!(e["error"]["code"], wire::INVALID_PARAMS);
        assert_eq!(m.request("ping", json!({}))["result"], json!({}));
        let r = m.request(
            "initialize",
            json!({ "protocolVersion": asked, "capabilities": {}, "clientInfo": { "name": "old", "version": "1" } }),
        );
        let r = &r["result"];
        assert_eq!(r["protocolVersion"], got);
        assert_eq!(r["capabilities"], json!({ "tools": {} }));
        assert_eq!(r["serverInfo"]["name"], crabitty_brand::BINARY_NAME);
        assert!(r["serverInfo"].get("description").is_none());
        assert!(r.get("resultType").is_none());
        m.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        assert_eq!(m.request("ping", json!({}))["result"], json!({}));
        let l = m.request("tools/list", json!({}));
        let res = l["result"].as_object().unwrap();
        assert_eq!(res.keys().collect::<Vec<_>>(), ["tools"]);
        assert_eq!(l["result"]["tools"], json!(tools::list(None)));
        let id = m.ask(
            "tools/call",
            json!({ "name": "session_list", "arguments": {} }),
        );
        let r = m.answer(id);
        let res = r["result"].as_object().unwrap();
        let mut keys: Vec<&str> = res.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["content", "isError", "structuredContent"]);
        checked("session_list", &r["result"]);
        // The stateless form still works on the same process.
        let v = ok_of(m.call("pane_capture", json!({ "target": "work" })));
        assert!(v["pane"].is_u64());
        let (code, _, _) = m.end();
        assert_eq!(code, 0);
    }
}

#[test]
fn a_client_that_can_show_questions_gets_its_write_typed_with_none() {
    let td = ct::daemon("");
    let owner = td.connect();
    let p = ct::session(&owner, "work");
    let mut m = Mcp::start(setup_at(&td.socket));
    let caps = meta_with(json!({ "elicitation": {} }), Some("tester"));
    let id = m.ask(
        "tools/call",
        json!({ "name": "pane_send", "arguments": { "target": "work", "text": "echo hi", "enter": true }, "_meta": caps }),
    );
    let r = m.answer(id);
    let res = &r["result"];
    assert_ne!(res["resultType"], "input_required", "{r}");
    assert!(res.get("inputRequests").is_none(), "{r}");
    checked("pane_send", res);
    assert_eq!(res["structuredContent"]["written"], 8, "{r}");
    ct::eventually("the bytes at the pane", || {
        td.scripts().written(p) == b"echo hi\r"
    });
    // The older handshake with the same capability: the same.
    m.request(
        "initialize",
        json!({ "protocolVersion": "2025-11-25", "capabilities": { "elicitation": {} }, "clientInfo": { "name": "tester", "version": "1" } }),
    );
    let id = m.ask(
        "tools/call",
        json!({ "name": "pane_run", "arguments": { "target": "work", "command": "true" } }),
    );
    let r = m.answer(id);
    assert!(r["result"].get("resultType").is_none());
    assert_eq!(err_of(&r["result"]["structuredContent"]), "no_integration");
    drop(m.end());
}

#[test]
fn tokens_good_wrong_and_revoked() {
    let td = ct::daemon("");
    let owner = td.connect();
    let p = ct::session(&owner, "work");
    let keys = Keys::default();
    let minted = ct::ctl_at(
        &td.socket,
        &["token", "mint", "reader", "--rights", "read", "--print"],
        b"",
        &keys,
    );
    assert_eq!(minted.code, 0, "{minted}");
    let value = minted.out.trim().to_owned();
    use crabitty_keychain::Keychain as _;
    keys.set(&control::keychain_service(), "reader", &value)
        .unwrap();
    keys.set(
        &control::keychain_service(),
        "bogus",
        &format!("ct1-{}", "0".repeat(64)),
    )
    .unwrap();
    // --rights narrows what the server asks for: with the reads only, a
    // write is forbidden, and nothing is typed.
    let mut s = setup_at(&td.socket);
    s.rights = Rights(Rights::READS);
    let mut m = Mcp::start(s);
    ok_of(m.call("pane_capture", json!({ "target": "work" })));
    let v = m.call("pane_send", json!({ "target": "work", "text": "ls" }));
    assert_eq!(err_of(&v), "forbidden");
    drop(m.end());
    // A good token that reads: reads work, a write is forbidden (the token
    // narrows, though the server asks for every right).
    let mut s = setup_at(&td.socket);
    s.token = read_token(Some("reader"), &keys).unwrap();
    assert!(s.token.is_some());
    let mut m = Mcp::start(s);
    ok_of(m.call("pane_capture", json!({ "target": "work" })));
    ok_of(m.call("pane_commands", json!({ "target": "work" })));
    let v = m.call("pane_send", json!({ "target": "work", "text": "ls" }));
    assert_eq!(err_of(&v), "forbidden");
    // Revoked: the open attachment is closed and the next call refused.
    let r = ct::ctl_at(&td.socket, &["token", "revoke", "reader"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let v = m.call("pane_capture", json!({ "target": "work" }));
        if v["ok"] == false {
            assert_eq!(err_of(&v), "forbidden", "{v}");
            break;
        }
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(50));
    }
    let v = m.call("pane_capture", json!({ "target": "work" }));
    assert_eq!(err_of(&v), "forbidden");
    let (_, lines, err) = m.end();
    // A wrong token: refused, never a fall-back.
    let mut s = setup_at(&td.socket);
    s.token = read_token(Some("bogus"), &keys).unwrap();
    let mut m = Mcp::start(s);
    let v = m.call("pane_capture", json!({ "target": "work" }));
    assert_eq!(err_of(&v), "forbidden");
    let v = m.call("session_list", json!({}));
    assert!(
        ok_of(v)["sessions"][0].get("positions").is_none(),
        "no layout without the token"
    );
    let (_, lines2, err2) = m.end();
    // A missing entry and an unusable keychain stop the start.
    assert!(matches!(
        read_token(Some("none"), &keys),
        Err(CtlError::Keychain(_))
    ));
    let mut down = Keys::default();
    down.down = true;
    assert!(read_token(Some("reader"), &down).is_err());
    // The value is in nothing the server printed.
    let hex = value.trim_start_matches("ct1-");
    for t in lines.iter().chain(lines2.iter()).chain([&err, &err2]) {
        assert!(!t.contains(hex), "{t}");
    }
    assert!(td.scripts().written(p).is_empty());
}

/// A daemon that refuses every write as busy.
struct Refusing;

struct RefusingPort {
    out: std::collections::VecDeque<ControlMsg>,
}

fn fake_layout_of(ids: &[u64]) -> crabitty_session_proto::layout::LayoutDoc {
    use crabitty_session_proto::ids::{Instance, SessionId, TabId};
    use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
    LayoutDoc {
        rev: 1,
        daemon_now_ms: 0,
        session: SessionId(1),
        name: "s".into(),
        cols: 80,
        rows: 24,
        policy: crabitty_session_proto::intent::SizePolicy::default(),
        tabs: vec![TabDoc {
            id: TabId(1),
            name: None,
            root: Node::Leaf(PaneId(5)),
            focused: PaneId(5),
            zoomed: None,
            history: vec![],
            bell: false,
            activity: false,
            progress: Progress::None,
        }],
        active_tab: TabId(1),
        tray: vec![],
        panes: ids
            .iter()
            .map(|id| PaneFacts {
                pane: PaneId(*id),
                instance: Instance(1),
                profile: None,
                program: "sh".into(),
                integrated: true,
                exited: None,
                command_since_ms: None,
                program_running: None,
                monitor_activity: false,
                monitor_silence_s: 0,
            })
            .collect(),
    }
}

fn fake_layout() -> crabitty_session_proto::layout::LayoutDoc {
    fake_layout_of(&[5])
}

fn fake_sessions() -> ControlMsg {
    ControlMsg::SessionList {
        sessions: vec![crabitty_session_proto::msg::SessionInfo {
            id: crabitty_session_proto::ids::SessionId(1),
            name: "s".into(),
            tabs: 1,
            panes: 1,
            cols: 80,
            rows: 24,
            policy: crabitty_session_proto::intent::SizePolicy::default(),
            clients: 1,
            created_ms: 0,
            last_attached_ms: None,
            dormant: false,
            tmux: false,
            last_active_ms: None,
            running: false,
        }],
    }
}

impl CallPort for RefusingPort {
    fn send(&mut self, m: ControlMsg) -> Result<(), ClientError> {
        use crabitty_session_proto::ids::SessionId;
        match m {
            ControlMsg::ListSessions { .. } => self.out.push_back(ControlMsg::SessionList {
                sessions: vec![crabitty_session_proto::msg::SessionInfo {
                    id: SessionId(1),
                    name: "s".into(),
                    tabs: 1,
                    panes: 1,
                    cols: 80,
                    rows: 24,
                    policy: crabitty_session_proto::intent::SizePolicy::default(),
                    clients: 1,
                    created_ms: 0,
                    last_attached_ms: None,
                    dormant: false,
                    tmux: false,
                    last_active_ms: None,
                    running: false,
                }],
            }),
            ControlMsg::ControlOpen { .. } => self.out.push_back(ControlMsg::ControlOpened {
                control: 1,
                session: SessionId(1),
                name: "s".into(),
                rights: Rights(Rights::READ_SCREEN | Rights::WRITE),
                layout: fake_layout(),
            }),
            ControlMsg::PaneSend { call, .. } | ControlMsg::PaneRun { call, .. } => {
                self.out.push_back(ControlMsg::CallError {
                    call,
                    name: Refusal::Busy,
                    message: "the pane is busy; nothing was written".into(),
                });
            }
            _ => {}
        }
        Ok(())
    }
    fn next(&mut self, deadline: Instant) -> Result<Option<ControlMsg>, ClientError> {
        if let Some(m) = self.out.pop_front() {
            return Ok(Some(m));
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(5)),
        );
        Ok(None)
    }
    fn features(&self) -> u64 {
        crabitty_session_proto::features::CONTROL | crabitty_session_proto::features::COMMANDS
    }
    fn daemon_epoch(&self) -> u64 {
        1
    }
}

impl Connector for Refusing {
    fn connect(
        &self,
        _: Option<&str>,
        _: Option<&std::path::Path>,
        _: bool,
    ) -> Result<Box<dyn super::super::port::Port>, ClientError> {
        Err(ClientError::Unsupported("not here"))
    }
    fn local_endpoint(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn calls(&self, _: Option<&std::path::Path>, _: u64) -> Result<Box<dyn CallPort>, ClientError> {
        Ok(Box::new(RefusingPort {
            out: std::collections::VecDeque::new(),
        }))
    }
}

#[test]
fn a_refusal_of_a_write_is_passed_on_with_its_name_and_sentence() {
    let dir = crabitty_sessiond::testing::private_root().unwrap();
    let mut m = Mcp::start(Setup {
        connector: Arc::new(Refusing),
        ..setup_at(&dir)
    });
    for (tool, args) in [
        ("pane_send", json!({ "text": "ls" })),
        ("pane_run", json!({ "command": "ls" })),
    ] {
        let v = m.call(tool, args);
        assert_eq!(err_of(&v), "busy");
        assert_eq!(
            v["error"]["message"],
            "the pane is busy; nothing was written"
        );
    }
    let (code, _, err) = m.end();
    assert_eq!(code, 0);
    assert!(err.contains("pane_send pane %5: busy"), "{err}");
}

#[test]
fn a_panic_and_a_long_line_end_the_server_without_a_cut_line() {
    let dir = crabitty_sessiond::testing::private_root().unwrap();
    let mut m = Mcp::start(setup_at(&dir));
    m.request("tools/list", json!({ "_meta": meta("t") }));
    let id = m.send_call(PANIC_TOOL, json!({}));
    // The server ends by itself, standard input still open.
    let code = m.server.take().unwrap().join().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let lines = m.all.lock().unwrap().clone();
    let err = m.err.text();
    assert_eq!(code, exit_code::FAILURE);
    assert!(err.contains("an internal error ended the server"), "{err}");
    assert!(!lines.iter().any(|l| l.contains(&format!("\"id\":{id}"))));
    assert_eq!(lines.len(), 1);
    let mut m = Mcp::start(setup_at(&dir));
    let big = format!("{{\"x\":\"{}\"}}", "a".repeat(LINE_MAX));
    m.raw(&big);
    let code = m.server.take().unwrap().join().unwrap();
    assert_eq!(code, exit_code::FAILURE);
    assert!(m.err.text().contains("over 1 MiB"), "{}", m.err.text());
    assert!(m.all.lock().unwrap().is_empty());
    let _ = Ordering::Relaxed;
}

// ------------------------------------------------------------ links

/// How the script fails the next `ControlOpen`.
#[derive(Clone, Copy, Debug)]
enum OpenFail {
    /// The connection is lost.
    Lost,
    /// The daemon refuses it.
    Refused,
}

/// What the scripted daemon has seen and will do.
#[derive(Default)]
struct ScriptState {
    /// `ControlOpen`s received.
    opens: usize,
    /// `PaneWait`s held.
    held: usize,
    /// Held waits answer.
    release: bool,
    /// The next open fails so.
    fail_open: Option<OpenFail>,
    /// The next capture loses its connection.
    fail_call: bool,
    /// The panes of the layout of the next open.
    panes: Vec<u64>,
}

/// A daemon of one session, scripted.
struct Script(Arc<Mutex<ScriptState>>);

struct ScriptPort {
    st: Arc<Mutex<ScriptState>>,
    out: std::collections::VecDeque<ControlMsg>,
    held: Vec<u32>,
    broken: bool,
}

fn cursor0() -> crabitty_session_proto::control::ReadCursor {
    crabitty_session_proto::control::ReadCursor {
        instance: crabitty_session_proto::ids::Instance(1),
        epoch: 1,
        row: 0,
    }
}

impl CallPort for ScriptPort {
    fn send(&mut self, m: ControlMsg) -> Result<(), ClientError> {
        let mut st = self.st.lock().unwrap();
        match m {
            ControlMsg::ListSessions { .. } => self.out.push_back(fake_sessions()),
            ControlMsg::ControlOpen { .. } => {
                st.opens += 1;
                match st.fail_open.take() {
                    Some(OpenFail::Lost) => self.broken = true,
                    Some(OpenFail::Refused) => self.out.push_back(ControlMsg::Error {
                        code: crabitty_session_proto::msg::ErrorCode::Forbidden,
                        message: "refused by the script".into(),
                        about: crabitty_session_proto::msg::ErrorAbout::Request,
                    }),
                    None => self.out.push_back(ControlMsg::ControlOpened {
                        control: 1,
                        session: crabitty_session_proto::ids::SessionId(1),
                        name: "s".into(),
                        rights: Rights(Rights::READ_SCREEN | Rights::WRITE),
                        layout: fake_layout_of(&st.panes),
                    }),
                }
            }
            ControlMsg::PaneCapture { call, pane, .. } => {
                if std::mem::take(&mut st.fail_call) {
                    self.broken = true;
                } else {
                    self.out.push_back(ControlMsg::PaneCaptured {
                        call,
                        pane,
                        instance: crabitty_session_proto::ids::Instance(1),
                        epoch: 1,
                        first: 0,
                        rows: vec![],
                        cursor: (0, 0),
                        size: (80, 24),
                        alt_screen: false,
                        truncated: false,
                        next: cursor0(),
                    });
                }
            }
            ControlMsg::PaneWait { call, .. } => {
                st.held += 1;
                self.held.push(call);
            }
            _ => {}
        }
        Ok(())
    }
    fn next(&mut self, deadline: Instant) -> Result<Option<ControlMsg>, ClientError> {
        if self.broken {
            return Err(ClientError::Transport(
                crabitty_session_transport::TransportError::Io(std::io::Error::other(
                    "lost by the script",
                )),
            ));
        }
        if let Some(m) = self.out.pop_front() {
            return Ok(Some(m));
        }
        if self.st.lock().unwrap().release
            && let Some(call) = self.held.pop()
        {
            return Ok(Some(ControlMsg::PaneWaited {
                call,
                met: Some(0),
                result: crabitty_session_proto::control::WaitResult::Prompt,
                cursor: cursor0(),
            }));
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(5)),
        );
        Ok(None)
    }
    fn features(&self) -> u64 {
        crabitty_session_proto::features::CONTROL | crabitty_session_proto::features::COMMANDS
    }
    fn daemon_epoch(&self) -> u64 {
        1
    }
}

impl Connector for Script {
    fn connect(
        &self,
        _: Option<&str>,
        _: Option<&std::path::Path>,
        _: bool,
    ) -> Result<Box<dyn super::super::port::Port>, ClientError> {
        Err(ClientError::Unsupported("not here"))
    }
    fn local_endpoint(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn calls(&self, _: Option<&std::path::Path>, _: u64) -> Result<Box<dyn CallPort>, ClientError> {
        Ok(Box::new(ScriptPort {
            st: Arc::clone(&self.0),
            out: std::collections::VecDeque::new(),
            held: Vec::new(),
            broken: false,
        }))
    }
}

fn scripted(panes: &[u64]) -> (Arc<Mutex<ScriptState>>, Mcp) {
    let st = Arc::new(Mutex::new(ScriptState {
        panes: panes.to_vec(),
        ..ScriptState::default()
    }));
    let dir = crabitty_sessiond::testing::private_root().unwrap();
    let m = Mcp::start(Setup {
        connector: Arc::new(Script(Arc::clone(&st))),
        ..setup_at(&dir)
    });
    (st, m)
}

#[test]
fn a_failed_resolution_leaves_the_shared_attachment_and_its_calls_alone() {
    for (fail, name) in [
        (OpenFail::Lost, "transport"),
        (OpenFail::Refused, "forbidden"),
    ] {
        let (st, mut m) = scripted(&[5]);
        // A wait in flight on the link.
        let wait = m.send_call(
            "pane_wait",
            json!({ "target": "%5", "until": [{ "prompt": true }] }),
        );
        ct::eventually("the wait held", || st.lock().unwrap().held == 1);
        assert_eq!(st.lock().unwrap().opens, 1);
        // A default target reads the layout through a second open, which
        // fails: that call's error only.
        st.lock().unwrap().fail_open = Some(fail);
        let v = m.call("pane_capture", json!({}));
        assert_eq!(err_of(&v), name, "{fail:?}: {v}");
        assert_eq!(st.lock().unwrap().opens, 2);
        // The wait still completes on the same link.
        st.lock().unwrap().release = true;
        let v = ok_of(m.result(wait, "pane_wait"));
        assert_eq!(v["met"], "prompt");
        // And the link serves the next call without a new open.
        ok_of(m.call("pane_capture", json!({ "target": "%5" })));
        assert_eq!(st.lock().unwrap().opens, 2, "{fail:?}");
        let (code, _, err) = m.end();
        assert_eq!(code, 0, "{err}");
    }
}

#[test]
fn an_error_of_the_links_own_call_ends_it_and_the_next_call_reconnects() {
    let (st, mut m) = scripted(&[5]);
    ok_of(m.call("pane_capture", json!({ "target": "%5" })));
    assert_eq!(st.lock().unwrap().opens, 1);
    st.lock().unwrap().fail_call = true;
    let v = m.call("pane_capture", json!({ "target": "%5" }));
    assert_eq!(err_of(&v), "transport");
    ok_of(m.call("pane_capture", json!({ "target": "%5" })));
    assert_eq!(st.lock().unwrap().opens, 2, "a new link");
    drop(m.end());
}

#[test]
fn a_layout_read_later_replaces_the_links_so_an_id_seen_once_is_known() {
    let (st, mut m) = scripted(&[5]);
    ok_of(m.call("pane_capture", json!({ "target": "%5" })));
    assert_eq!(st.lock().unwrap().opens, 1);
    // A pane the link's first layout lacks: one extra open, then none.
    st.lock().unwrap().panes = vec![5, 7];
    let v = ok_of(m.call("pane_capture", json!({ "target": "%7" })));
    assert_eq!(v["pane"], 7);
    assert_eq!(st.lock().unwrap().opens, 2);
    let v = ok_of(m.call("pane_capture", json!({ "target": "%7" })));
    assert_eq!(v["pane"], 7);
    assert_eq!(st.lock().unwrap().opens, 2, "straight to the link");
    // The session list's layouts are kept too.
    st.lock().unwrap().panes = vec![5, 7, 9];
    ok_of(m.call("session_list", json!({})));
    assert_eq!(st.lock().unwrap().opens, 3);
    let v = ok_of(m.call("pane_capture", json!({ "target": "%9" })));
    assert_eq!(v["pane"], 9);
    assert_eq!(st.lock().unwrap().opens, 3);
    // Positions and the default pane still read a fresh layout each time.
    ok_of(m.call("pane_capture", json!({})));
    assert_eq!(st.lock().unwrap().opens, 4);
    drop(m.end());
}

// ============================================================ another account

/// `mcp --of ACCOUNT` for an account the owner let in read-only: the
/// reading tools work on its session, the writing tools answer with the
/// refusal for its role, and nothing is typed. Every connection the server
/// opens goes the one way (here: as that account, to the daemon's actor).
#[test]
fn a_read_only_account_reads_and_its_writes_are_refused() {
    use crabitty_session_proto::msg::Role;
    let td = ct::daemon("");
    let owner = td.connect();
    let p = ct::session(&owner, "work");
    ct::out(td.scripts(), p, "hello from the owner\r\n");
    let setup = Setup {
        connector: Arc::new(ct::Guests::new(&td, Role::ReadOnly, &["work"], 12)),
        ..setup_at(&td.socket)
    };
    let mut m = Mcp::start(setup);
    let v = ok_of(m.call("pane_capture", json!({ "target": "work" })));
    assert_eq!(v["pane"].as_u64(), Some(p.0));
    let v = ok_of(m.call("pane_commands", json!({ "target": "work" })));
    assert_eq!(v["pane"].as_u64(), Some(p.0));
    for (tool, args) in [
        (
            "pane_send",
            json!({ "target": "work", "text": "rm -rf x", "enter": true }),
        ),
        ("pane_run", json!({ "target": "work", "command": "true" })),
    ] {
        let v = m.call(tool, args);
        assert_eq!(err_of(&v), "forbidden", "{tool}: {v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("may only read"),
            "{tool}: {v}"
        );
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(td.scripts().written(p).is_empty());
}

// ============================================================ history

/// One line per tool of a list: name, title, hints, the input's
/// properties (sorted) and the required ones.
fn fingerprint(list: &[Value]) -> String {
    let mut out = Vec::new();
    for t in list {
        let keys = |v: &Value| {
            let mut k: Vec<String> = v
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            k.sort();
            k.join(",")
        };
        let mut req: Vec<String> = t["inputSchema"]["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect();
        req.sort();
        out.push(format!(
            "{} | {} | ro={} open={} | in={} | req={}",
            t["name"].as_str().unwrap(),
            t["title"].as_str().unwrap(),
            t["annotations"]["readOnlyHint"],
            t["annotations"]["openWorldHint"],
            keys(&t["inputSchema"]["properties"]),
            req.join(",")
        ));
    }
    out.join("\n")
}

const SEVEN: &str = "\
session_list | List sessions | ro=true open=false | in= | req=
pane_capture | Read a pane | ro=true open=true | in=max_bytes,record,rows,target,what | req=
pane_read | Read new rows | ro=true open=true | in=cursor,from,max_rows,target,wait_ms | req=
pane_wait | Wait for a pane | ro=true open=true | in=target,timeout_ms,until | req=until
pane_commands | List commands | ro=true open=true | in=after,max,target | req=
pane_send | Type into a pane | ro=false open=true | in=enter,paste,target,text | req=text
pane_run | Run a command | ro=false open=true | in=command,max_output,target,timeout_ms | req=command";

#[test]
fn the_history_tools_are_listed_only_where_offered_and_each_table_is_fixed() {
    // Broken, the history tools would be listed by a server that does not
    // offer them, an argument a flag opens would be in the schema without
    // its flag, a hint would claim the wrong reach, or the list would
    // change between two calls.
    let none = tools::list(None);
    assert_eq!(fingerprint(&none), SEVEN);
    let commands = |l: &[Value]| l[4]["description"].as_str().unwrap().to_owned();
    assert!(!commands(&none).contains("history_search"));
    let golden = [
        (
            (false, false),
            "history_search | Search command history | ro=true open=false | in=before,limit,query,since | req=
history_show | Show a recorded command | ro=true open=false | in=id | req=id
history_pane | Commands around a recorded one | ro=true open=false | in=after,before,id | req=id",
        ),
        (
            (true, false),
            "history_search | Search command history | ro=true open=false | in=before,limit,output_text,query,since | req=
history_show | Show a recorded command | ro=true open=false | in=id,output | req=id
history_pane | Commands around a recorded one | ro=true open=false | in=after,before,id,output | req=id",
        ),
        (
            (false, true),
            "history_search | Search command history | ro=true open=true | in=before,limit,on,query,since | req=
history_show | Show a recorded command | ro=true open=true | in=id | req=id
history_pane | Commands around a recorded one | ro=true open=true | in=after,before,id | req=id",
        ),
        (
            (true, true),
            "history_search | Search command history | ro=true open=true | in=before,limit,on,output_text,query,since | req=
history_show | Show a recorded command | ro=true open=true | in=id,output | req=id
history_pane | Commands around a recorded one | ro=true open=true | in=after,before,id,output | req=id",
        ),
    ];
    for ((output, remote), want) in golden {
        let a = history::tests::access(output, remote);
        let list = tools::list(Some(&a));
        assert_eq!(list, tools::list(Some(&a)), "the same every time");
        assert_eq!(
            fingerprint(&list),
            format!("{SEVEN}\n{want}"),
            "{output} {remote}"
        );
        // The seven are as without the history tools, but pane_commands
        // points to the search.
        for (i, (x, y)) in none.iter().zip(&list).enumerate() {
            if i == 4 {
                assert!(commands(&list).ends_with(history::OLDER));
                assert_eq!(x["inputSchema"], y["inputSchema"]);
            } else {
                assert_eq!(x, y);
            }
        }
        for t in &list[7..] {
            let name = t["name"].as_str().unwrap();
            assert_eq!(t.as_object().unwrap().len(), 6, "{name}");
            assert_eq!(t["inputSchema"]["additionalProperties"], false);
            schema_ok(&t["inputSchema"], name);
            schema_ok(&t["outputSchema"], name);
            assert!(t["annotations"].get("destructiveHint").is_none());
            holds(
                &t["outputSchema"]["oneOf"][1],
                &tools::error("invalid", "no"),
            );
            let d = t["description"].as_str().unwrap();
            assert!(d.contains("terminal"), "{name}: {d}");
            if name != "history_search" {
                assert_eq!(
                    d.contains("marked computers are not read"),
                    !remote,
                    "{name}: {d}"
                );
            }
        }
        let search = list[7]["description"].as_str().unwrap();
        assert_eq!(search.contains("output_text"), output, "{search}");
        assert_eq!(search.contains("access record"), remote, "{search}");
    }
    // The command's help names both flags and what each opens.
    let u = crabitty_core::launch::session_command_help(&[
        std::ffi::OsString::from("mcp"),
        std::ffi::OsString::from("--help"),
    ])
    .unwrap();
    assert!(u.contains("[--history-output] [--history-remote]"), "{u}");
    assert!(u.contains("read the output that commands printed"), "{u}");
    assert!(u.contains("leaves an access record there"), "{u}");
}

/// A server's history access over `root`: no daemon there.
fn history_at(root: &std::path::Path, output: bool, remote: bool) -> history::Access {
    history::Access {
        output,
        remote,
        host: None,
        data_root: Some(root.join("data")),
        state_dir: Some(root.join("state")),
        endpoint: Some(root.join("none.sock")),
        wait: Duration::from_secs(3),
    }
}

#[test]
fn the_history_tools_over_the_server_with_and_without_their_flags() {
    // Broken, a server that does not offer the tools would answer them, a
    // server without --history-output or --history-remote would read
    // stored output or marked computers, or a server with them would
    // still refuse.
    let root = crabitty_sessiond::testing::private_root().unwrap();
    let sock = root.join("none.sock");
    let names = |l: &Value| -> Vec<String> {
        l["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    // Not offered.
    let mut m = Mcp::start(setup_at(&sock));
    let l = m.request("tools/list", json!({ "_meta": meta("t") }));
    assert_eq!(names(&l), tools::NAMES);
    for t in history::NAMES {
        let e = m.request(
            "tools/call",
            json!({ "name": t, "arguments": {}, "_meta": meta("t") }),
        );
        assert_eq!(e["error"]["code"], wire::INVALID_PARAMS, "{t}");
        assert_eq!(e["error"]["message"], format!("Unknown tool: {t}"));
    }
    drop(m.end());
    // Offered, without the flags.
    let plain = history_at(&root, false, false);
    let mut m = Mcp::start(Setup {
        history: Some(plain.clone()),
        ..setup_at(&sock)
    });
    let l = m.request("tools/list", json!({ "_meta": meta("t") }));
    assert_eq!(l["result"]["tools"], json!(tools::list(Some(&plain))));
    assert_eq!(names(&l).len(), 10);
    let v = ok_of(m.call("history_search", json!({ "query": "ls" })));
    assert_eq!(v["count"], 0);
    assert_eq!(v["terminal"]["note"], tools::NOTE);
    let sessions = v["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "service")
        .cloned()
        .unwrap_or_else(|| panic!("no sessions source: {v}"));
    assert!(
        sessions["state"] == "not-running" || sessions["state"] == "failed",
        "{v}"
    );
    for (tool, args, why) in [
        (
            "history_search",
            json!({ "output_text": true }),
            history::NEEDS_OUTPUT,
        ),
        (
            "history_search",
            json!({ "query": "out:secret" }),
            history::NEEDS_OUTPUT,
        ),
        (
            "history_search",
            json!({ "on": ["group:acme"] }),
            history::NEEDS_REMOTE,
        ),
        (
            "history_search",
            json!({ "query": "on:remote ls" }),
            history::NEEDS_REMOTE,
        ),
        (
            "history_show",
            json!({ "id": "prox1/0.5" }),
            history::NEEDS_REMOTE,
        ),
        (
            "history_show",
            json!({ "id": "s0.1", "output": true }),
            history::NEEDS_OUTPUT,
        ),
        (
            "history_pane",
            json!({ "id": "s0.1", "output": true }),
            history::NEEDS_OUTPUT,
        ),
    ] {
        let v = m.call(tool, args.clone());
        assert_eq!(err_of(&v), "invalid", "{tool} {args}: {v}");
        assert_eq!(v["error"]["message"], why, "{tool} {args}");
    }
    let (code, _, err) = m.end();
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("history_search: ok"), "{err}");
    // With both flags the same arguments are taken.
    let both = history_at(&root, true, true);
    let mut m = Mcp::start(Setup {
        history: Some(both.clone()),
        ..setup_at(&sock)
    });
    let l = m.request("tools/list", json!({ "_meta": meta("t") }));
    assert_eq!(l["result"]["tools"], json!(tools::list(Some(&both))));
    ok_of(m.call(
        "history_search",
        json!({ "query": "ls", "output_text": true }),
    ));
    // A group the SSH Manager does not know contacts nobody.
    ok_of(m.call("history_search", json!({ "on": ["group:nope"] })));
    for (tool, args) in [
        ("history_show", json!({ "id": "s0.1", "output": true })),
        ("history_pane", json!({ "id": "s0.1", "output": true })),
    ] {
        let v = m.call(tool, args.clone());
        // Nothing to read there, but not refused for a flag.
        assert_eq!(v["ok"], false, "{tool}: {v}");
        assert_ne!(err_of(&v), "invalid", "{tool}: {v}");
    }
    drop(m.end());
}

#[test]
fn a_tokens_rights_decide_whether_the_history_tools_are_offered() {
    // Broken, a token without read_history, or one bound to one session,
    // would still open the whole audit log to the tools, or one with the
    // right would be taken for one without.
    use crabitty_core::launch::control::Reach;
    let td = ct::daemon("");
    let owner = td.connect();
    let _p = ct::session(&owner, "work");
    let keys = Keys::default();
    for (name, rights, session) in [
        ("seeing", "read_screen", None),
        ("reading", "read", None),
        ("one", "read", Some("work")),
    ] {
        let mut w = vec!["token", "mint", name, "--rights", rights, "--print"];
        if let Some(s) = session {
            w.extend(["--session", s]);
        }
        let r = ct::ctl_at(&td.socket, &w, b"", &keys);
        assert_eq!(r.code, 0, "{r}");
    }
    let live = Live::at(&td.socket);
    let all = Rights::ALL;
    assert_eq!(
        history::token_holds(&live, "seeing"),
        history::TokenHolds::Holds {
            rights: Rights(Rights::READ_SCREEN),
            one_session: false,
        }
    );
    assert!(history::why_not(&Reach::Own, all, &history::token_holds(&live, "seeing")).is_some());
    assert_eq!(
        history::why_not(&Reach::Own, all, &history::token_holds(&live, "reading")),
        None
    );
    assert!(history::why_not(&Reach::Own, all, &history::token_holds(&live, "one")).is_some());
    assert_eq!(
        history::token_holds(&live, "missing"),
        history::TokenHolds::Unknown
    );
}
