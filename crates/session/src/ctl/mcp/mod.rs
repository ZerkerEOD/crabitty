//! `mcp`: an MCP server on standard input and output (session-control
//! 10). An MCP host starts it as a child process; through seven fixed
//! tools the host lists sessions, reads a pane, waits for it, lists its
//! commands, and types into it or runs a command line in it. The terminal
//! asks nobody before it types: the host's own question before a tool
//! call is the safeguard, and the tools' annotations ask for it.
//!
//! **The process.** Standard output carries JSON-RPC lines only, written
//! whole under one lock; logs go to standard error, one line per call
//! (tool, pane, outcome), never terminal text, arguments or a token. One
//! thread reads standard input, the main thread decodes and answers what
//! needs no daemon (`server/discover`, `tools/list`, `ping`,
//! `initialize`, every protocol error), and each tool call runs on a
//! thread of its own, at most [`CALLS_MAX`] at a time (one more answers
//! `limit`). A cancel notice for a call in flight withdraws its daemon
//! call (`CallCancel`) and no response is written for it. At the end of
//! standard input every call still in flight is withdrawn, the control
//! attachments are closed, and the process exits 0. It opens no
//! listener, writes no file and never starts the daemon.
//!
//! **Two forms of the protocol.** A request that carries the per-request
//! `_meta` of revision 2026-07-28 is served from it alone; the handshake
//! of the older revisions is in `legacy.rs`.
//!
//! **History.** For the person's own daemon, with `read_history` asked
//! for and held, three more tools read the audit log in this process
//! (`history.rs`); `--history-output` and `--history-remote` open stored
//! output and marked computers to them.
//!
//! **Targets.** As the command line's (session-control 9.2), except that
//! the default session is the one given with `-t`, else the one used most
//! recently, and never "the pane this process runs in": a write tool
//! refuses the pane the server itself runs in.

mod history;
mod legacy;
mod link;
mod tools;
mod wire;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io::{IsTerminal as _, Read, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_core::launch::control::{McpArgs, PaneSel, Target, TokenSource};
use crabitty_core::launch::exit_code;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{CaptureWhat, Rights};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::{ControlMsg, SessionInfo};
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};
use crabitty_session_proto::token::TokenValue;
use serde_json::{Map, Value, json};

use super::control::{self, Caller, CtlError, Hooks, Place};
use super::port::Connector;
use link::{Link, LinkCaller, Links, Want};
use tools::Call;
use wire::{Era, Message, WireError};

/// Most tool calls in flight at once.
pub(crate) const CALLS_MAX: usize = 8;
/// How long a result of `server/discover` and `tools/list` may be kept.
const TTL_MS: u64 = 3_600_000;
/// After the end of standard input, how long calls in flight get to be
/// withdrawn before the attachments are closed anyway.
const DRAIN: Duration = Duration::from_secs(6);
/// One read of standard input.
const CHUNK: usize = 64 << 10;

/// The pane the server itself runs in, from its environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OwnPane {
    /// The daemon's epoch in `<P>_SESSION`.
    pub epoch: u64,
    /// The session.
    pub session: u64,
    /// The pane (`<P>_PANE`).
    pub pane: u64,
}

/// What the server runs with.
pub(crate) struct Setup {
    /// Reaches the daemon (never starts it).
    pub connector: Arc<dyn Connector + Send + Sync>,
    /// `-t SESSION`.
    pub session: Option<String>,
    /// `--rights`: what to ask for; empty means every right.
    pub rights: Rights,
    /// The token of `--token-name`, read once at the start; wiped when
    /// dropped.
    pub token: Option<TokenValue>,
    /// The pane the server runs in.
    pub own: Option<OwnPane>,
    /// The history tools, when the server offers them.
    pub history: Option<history::Access>,
}

impl Setup {
    /// The rights every attachment asks for: what `--rights` named, or
    /// every right, as the other commands ask. The daemon grants no more
    /// than the owner's default or the token allows.
    fn want(&self) -> Rights {
        if self.rights.is_empty() {
            Rights::ALL
        } else {
            self.rights
        }
    }
}

// ------------------------------------------------------------ the process

/// `mcp` as a process: standard input and output are the protocol.
pub(crate) fn main(a: &McpArgs, keychain: &dyn crabitty_keychain::Keychain) -> ExitCode {
    let b = crabitty_brand::BINARY_NAME;
    if std::io::stdin().is_terminal() {
        eprintln!(
            "{b} mcp: standard input is a terminal; an MCP host starts this command and speaks to it over standard input and output"
        );
        return ExitCode::from(exit_code::USAGE);
    }
    let token = match read_token(a.token.as_deref(), keychain) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{b} mcp: {}", e.message());
            return ExitCode::from(exit_code::FAILURE);
        }
    };
    // The pane this server runs in is a pane of this machine's own daemon:
    // with `-H`, `--of` or `-D` there is none on the daemon the tools reach.
    let own = std::env::var_os(crabitty_core::env::session_variable())
        .and_then(|v| crabitty_core::env::SessionEnv::parse(&v))
        .zip(control::pane_from_env())
        .filter(|_| a.reach.is_own())
        .map(|(s, pane)| OwnPane {
            epoch: s.epoch,
            session: s.session,
            pane,
        });
    let connector: Arc<dyn Connector + Send + Sync> =
        Arc::new(super::port::Live::reaching(a.reach.clone()));
    let asked = if a.rights.is_empty() {
        Rights::ALL
    } else {
        a.rights
    };
    // What the token holds is learnt once, from the daemon's list of
    // tokens; nothing is learnt without a daemon, and the tools are then
    // not offered.
    let holds = match a.token.as_deref() {
        None => history::TokenHolds::NoToken,
        Some(name) => history::token_holds(connector.as_ref(), name),
    };
    let history = match history::why_not(&a.reach, asked, &holds) {
        None => Some(history::Access::of(a)),
        Some(why) => {
            eprintln!("{b} mcp: the history tools are not offered: {why}");
            None
        }
    };
    let setup = Setup {
        connector,
        session: a.session.clone(),
        rights: a.rights,
        token,
        own,
        history,
    };
    let out = Arc::new(Out::new(Box::new(std::io::stdout())));
    let code = serve(
        Box::new(std::io::stdin()),
        Arc::clone(&out),
        Box::new(std::io::stderr()),
        setup,
    );
    // Held until the process is gone: no line is cut off.
    let _whole = out.lock();
    std::process::exit(i32::from(code))
}

/// The token of `--token-name NAME`: the keychain's entry, read as the
/// command line reads it, into a buffer that is wiped.
pub(crate) fn read_token(
    name: Option<&str>,
    keychain: &dyn crabitty_keychain::Keychain,
) -> Result<Option<TokenValue>, CtlError> {
    let Some(name) = name else {
        return Ok(None);
    };
    control::token_value(
        Some(&TokenSource::Keychain(name.to_owned())),
        keychain,
        &mut std::io::empty(),
    )
}

/// Standard output: whole lines under one lock.
pub(crate) struct Out(Mutex<Box<dyn Write + Send>>);

impl Out {
    pub(crate) fn new(w: Box<dyn Write + Send>) -> Self {
        Self(Mutex::new(w))
    }

    fn lock(&self) -> MutexGuard<'_, Box<dyn Write + Send>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes `v` as one line.
    fn line(&self, v: &Value) {
        let mut text = control::json_text(v);
        text.push('\n');
        let mut w = self.lock();
        let _ = w.write_all(text.as_bytes());
        let _ = w.flush();
    }
}

enum Ev {
    Line(Vec<u8>),
    TooLong,
    /// The input ended; `true` when a last line without its line end was
    /// left (it is dropped).
    End(bool),
    Failed,
    Fatal,
}

/// One call in flight.
struct Flight {
    cancel: Arc<AtomicBool>,
    /// Cancelled by the client (or the input ended): no response.
    suppressed: bool,
}

struct Server {
    out: Arc<Out>,
    err: Mutex<Box<dyn Write + Send>>,
    flights: Mutex<HashMap<String, Flight>>,
    links: Mutex<Links>,
    setup: Setup,
    closing: AtomicBool,
    handshake: Mutex<Option<legacy::Handshake>>,
    events: Mutex<Sender<Ev>>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    fn log(&self, line: &str) {
        let mut e = locked(&self.err);
        let _ = writeln!(e, "{} mcp: {line}", crabitty_brand::BINARY_NAME);
        let _ = e.flush();
    }
}

/// Serves `input` until it ends; the exit status.
pub(crate) fn serve(
    input: Box<dyn Read + Send>,
    out: Arc<Out>,
    err: Box<dyn Write + Send>,
    setup: Setup,
) -> u8 {
    let (tx, rx) = mpsc::channel();
    let server = Arc::new(Server {
        out,
        err: Mutex::new(err),
        flights: Mutex::new(HashMap::new()),
        links: Mutex::new(Links::default()),
        setup,
        closing: AtomicBool::new(false),
        handshake: Mutex::new(None),
        events: Mutex::new(tx.clone()),
    });
    let reader = std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || read_input(input, &tx));
    if reader.is_err() {
        server.log("an internal error ended the server");
        return exit_code::FAILURE;
    }
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        main_loop(&server, &rx, &mut workers)
    }))
    .unwrap_or_else(|_| {
        server.log("an internal error ended the server");
        exit_code::FAILURE
    });
    shutdown(&server, &workers);
    code
}

fn read_input(mut input: Box<dyn Read + Send>, tx: &Sender<Ev>) {
    let mut lines = wire::LineReader::default();
    let mut buf = vec![0u8; CHUNK];
    loop {
        match input.read(&mut buf) {
            Ok(0) => {
                let _ = tx.send(Ev::End(lines.rest().is_some()));
                return;
            }
            Ok(n) => {
                lines.push(&buf[..n]);
                while let Some(l) = lines.next_line() {
                    match l {
                        Ok(l) => {
                            if tx.send(Ev::Line(l)).is_err() {
                                return;
                            }
                        }
                        Err(wire::TooLong) => {
                            let _ = tx.send(Ev::TooLong);
                            return;
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                let _ = tx.send(Ev::Failed);
                return;
            }
        }
    }
}

fn main_loop(s: &Arc<Server>, rx: &Receiver<Ev>, workers: &mut Vec<JoinHandle<()>>) -> u8 {
    loop {
        workers.retain(|w| !w.is_finished());
        match rx.recv() {
            Ok(Ev::Line(l)) => line(s, &l, workers),
            Ok(Ev::End(rest)) => {
                if rest {
                    s.log("the last input line had no line end and was dropped");
                }
                s.log("standard input ended; closing");
                return exit_code::SUCCESS;
            }
            Err(_) => {
                s.log("standard input ended; closing");
                return exit_code::SUCCESS;
            }
            Ok(Ev::TooLong) => {
                s.log(
                    "an input line is over 1 MiB; there is no safe way to find the next message, so the server stops",
                );
                return exit_code::FAILURE;
            }
            Ok(Ev::Failed) => {
                s.log("reading standard input failed; closing");
                return exit_code::FAILURE;
            }
            Ok(Ev::Fatal) => {
                s.log("an internal error ended the server");
                return exit_code::FAILURE;
            }
        }
    }
}

/// The end: calls in flight are withdrawn (no response is written for
/// them), then the attachments are closed.
fn shutdown(s: &Arc<Server>, workers: &[JoinHandle<()>]) {
    s.closing.store(true, Ordering::Release);
    for f in locked(&s.flights).values_mut() {
        f.suppressed = true;
        f.cancel.store(true, Ordering::Release);
    }
    let end = Instant::now() + DRAIN;
    while workers.iter().any(|w| !w.is_finished()) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    // A call stuck in an open holds the list; closing the process closes
    // its connections all the same.
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(mut l) = s.links.try_lock() {
            l.close_all();
            break;
        }
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ------------------------------------------------------------ messages

fn server_info() -> Value {
    json!({ "name": crabitty_brand::BINARY_NAME, "version": env!("CARGO_PKG_VERSION") })
}

fn server_meta() -> Value {
    let mut m = Map::new();
    m.insert(wire::META_SERVER.into(), server_info());
    Value::Object(m)
}

/// The versions the unsupported-version error names.
fn supported() -> Vec<&'static str> {
    let mut v = vec![wire::MODERN];
    v.extend(legacy::VERSIONS);
    v
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

fn line(s: &Arc<Server>, bytes: &[u8], workers: &mut Vec<JoinHandle<()>>) {
    match wire::decode(bytes) {
        Err(e) => s.out.line(&wire::error_response(&e)),
        Ok(Message::Response) => {
            s.log("a response from the client was ignored (this server sends no requests)");
        }
        Ok(Message::Notification { method, params }) => notification(s, &method, params.as_ref()),
        Ok(Message::Request { id, method, params }) => {
            request(s, &id, &method, params.as_ref(), workers);
        }
    }
}

fn notification(s: &Server, method: &str, params: Option<&Map<String, Value>>) {
    match method {
        "notifications/cancelled" => {
            let Some(id) = params
                .and_then(|p| p.get("requestId"))
                .filter(|v| wire::valid_id(v))
            else {
                return;
            };
            if let Some(f) = locked(&s.flights).get_mut(&id_key(id)) {
                f.suppressed = true;
                f.cancel.store(true, Ordering::Release);
            }
        }
        "notifications/initialized" => {}
        other => s.log(&format!(
            "the notification {} was ignored",
            tools::shown_word(other)
        )),
    }
}

fn error(s: &Server, id: &Value, code: i64, message: &str) {
    s.out.line(&wire::error_response(&WireError {
        code,
        message: message.to_owned(),
        id: Some(id.clone()),
        data: None,
    }));
}

fn request(
    s: &Arc<Server>,
    id: &Value,
    method: &str,
    params: Option<&Map<String, Value>>,
    workers: &mut Vec<JoinHandle<()>>,
) {
    if locked(&s.flights).contains_key(&id_key(id)) {
        return error(
            s,
            id,
            wire::INVALID_REQUEST,
            "Invalid Request: this id belongs to a request still in progress",
        );
    }
    match wire::era(id, params, &supported()) {
        Err(e) => s.out.line(&wire::error_response(&e)),
        Ok(Era::Modern(meta)) => match method {
            "server/discover" => s.out.line(&wire::result_response(
                id,
                json!({
                    "resultType": "complete",
                    "supportedVersions": [wire::MODERN],
                    "capabilities": { "tools": {} },
                    "instructions": tools::INSTRUCTIONS,
                    "ttlMs": TTL_MS,
                    "cacheScope": "private",
                    "_meta": server_meta(),
                }),
            )),
            "tools/list" => s.out.line(&wire::result_response(
                id,
                json!({
                    "resultType": "complete",
                    "tools": tools::list(s.setup.history.as_ref()),
                    "ttlMs": TTL_MS,
                    "cacheScope": "private",
                    "_meta": server_meta(),
                }),
            )),
            "tools/call" => call(s, id, params, Some(&meta), meta.client.clone(), workers),
            _ => error(s, id, wire::METHOD_NOT_FOUND, "Method not found"),
        },
        Ok(Era::Plain) => {
            if method == "initialize" {
                match legacy::initialize(id, params, server_info()) {
                    Ok((h, result)) => {
                        *locked(&s.handshake) = Some(h);
                        s.out.line(&wire::result_response(id, result));
                    }
                    Err(e) => s.out.line(&wire::error_response(&e)),
                }
                return;
            }
            if method == "ping" {
                return s.out.line(&wire::result_response(id, json!({})));
            }
            let Some(h) = locked(&s.handshake).clone() else {
                return error(
                    s,
                    id,
                    wire::INVALID_PARAMS,
                    "Invalid params: _meta lacks the protocol version and the client capabilities, and no initialize came before this request",
                );
            };
            match method {
                "tools/list" => s.out.line(&wire::result_response(
                    id,
                    legacy::shape(json!({ "tools": tools::list(s.setup.history.as_ref()) })),
                )),
                "tools/call" => call(s, id, params, None, h.client, workers),
                _ => error(s, id, wire::METHOD_NOT_FOUND, "Method not found"),
            }
        }
    }
}

/// The response to a tools/call: the result in the request's form.
fn tool_response(id: &Value, modern: bool, result: Value) -> Value {
    let mut r = result;
    if modern {
        if let Some(o) = r.as_object_mut() {
            o.entry("resultType")
                .or_insert_with(|| Value::from("complete"));
            o.insert("_meta".into(), server_meta());
        }
    } else {
        r = legacy::shape(r);
    }
    wire::result_response(id, r)
}

/// `tools/call`. `meta` is the request's own `_meta` in the stateless
/// form, `None` in the older one.
fn call(
    s: &Arc<Server>,
    id: &Value,
    params: Option<&Map<String, Value>>,
    meta: Option<&wire::Meta>,
    client: Option<String>,
    workers: &mut Vec<JoinHandle<()>>,
) {
    let empty = Map::new();
    let p = params.unwrap_or(&empty);
    let Some(Value::String(name)) = p.get("name") else {
        return error(
            s,
            id,
            wire::INVALID_PARAMS,
            "Invalid params: name is a string",
        );
    };
    let args = match p.get("arguments") {
        None => Map::new(),
        Some(Value::Object(a)) => a.clone(),
        Some(_) => {
            return error(
                s,
                id,
                wire::INVALID_PARAMS,
                "Invalid params: arguments is an object",
            );
        }
    };
    #[cfg(test)]
    if name == tests::PANIC_TOOL {
        return spawn(s, id, meta.is_some(), client, name, None, workers);
    }
    // The history tools exist only where the server offers them.
    let offered = s
        .setup
        .history
        .as_ref()
        .zip(history::NAMES.iter().copied().find(|n| n == name));
    if let Some((access, tool)) = offered {
        let modern = meta.is_some();
        let done = |result: Value| s.out.line(&tool_response(id, modern, result));
        let ask = match history::read(tool, &args, access) {
            Ok(a) => a,
            Err(m) => {
                log_call(s, client.as_deref(), tool, None, "invalid");
                return done(tools::call_result(tools::error("invalid", &m)));
            }
        };
        if locked(&s.flights).len() >= CALLS_MAX {
            log_call(s, client.as_deref(), tool, None, "limit");
            return done(tools::call_result(tools::error(
                "limit",
                &format!(
                    "{CALLS_MAX} tool calls are in progress already; try again when one ended"
                ),
            )));
        }
        return spawn(
            s,
            id,
            modern,
            client,
            tool,
            Some(Call::History(ask)),
            workers,
        );
    }
    let Some(tool) = tools::NAMES.iter().copied().find(|n| n == name) else {
        return error(
            s,
            id,
            wire::INVALID_PARAMS,
            &format!("Unknown tool: {}", tools::shown_word(name)),
        );
    };
    let modern = meta.is_some();
    let done = |result: Value| s.out.line(&tool_response(id, modern, result));
    let call = match tools::read(tool, &args) {
        Ok(c) => c,
        Err(m) => {
            log_call(s, client.as_deref(), tool, None, "invalid");
            return done(tools::call_result(tools::error("invalid", &m)));
        }
    };
    if locked(&s.flights).len() >= CALLS_MAX {
        log_call(s, client.as_deref(), tool, None, "limit");
        return done(tools::call_result(tools::error(
            "limit",
            &format!("{CALLS_MAX} tool calls are in progress already; try again when one ended"),
        )));
    }
    spawn(s, id, modern, client, tool, Some(call), workers);
}

fn spawn(
    s: &Arc<Server>,
    id: &Value,
    modern: bool,
    client: Option<String>,
    tool: &str,
    call: Option<Call>,
    workers: &mut Vec<JoinHandle<()>>,
) {
    let key = id_key(id);
    let cancel = Arc::new(AtomicBool::new(false));
    locked(&s.flights).insert(
        key.clone(),
        Flight {
            cancel: Arc::clone(&cancel),
            suppressed: false,
        },
    );
    let s2 = Arc::clone(s);
    let id2 = id.clone();
    let tool = tool.to_owned();
    let w = std::thread::Builder::new()
        .name("mcp-call".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(call) = call else {
                    panic!("the test tool panics");
                };
                execute(&s2, &call, client.as_deref(), &cancel)
            }));
            match r {
                Ok((structured, pane)) => {
                    let outcome = structured
                        .pointer("/error/name")
                        .and_then(Value::as_str)
                        .unwrap_or("ok")
                        .to_owned();
                    let response = tool_response(&id2, modern, tools::call_result(structured));
                    finish(
                        &s2,
                        &key,
                        &response,
                        client.as_deref(),
                        &tool,
                        pane,
                        &outcome,
                    );
                }
                Err(_) => {
                    locked(&s2.flights).remove(&key);
                    let _ = locked(&s2.events).send(Ev::Fatal);
                }
            }
        });
    match w {
        Ok(w) => workers.push(w),
        Err(_) => {
            locked(&s.flights).remove(&id_key(id));
            s.out.line(&tool_response(
                id,
                modern,
                tools::call_result(tools::error(
                    "failed",
                    "the server could not start the call",
                )),
            ));
        }
    }
}

/// A call ended: its response, unless it was cancelled or the input ended.
fn finish(
    s: &Server,
    key: &str,
    response: &Value,
    client: Option<&str>,
    tool: &str,
    pane: Option<u64>,
    outcome: &str,
) {
    let mut flights = locked(&s.flights);
    let suppressed = flights.remove(key).is_none_or(|f| f.suppressed);
    if suppressed || s.closing.load(Ordering::Acquire) {
        drop(flights);
        log_call(s, client, tool, pane, &format!("cancelled ({outcome})"));
        return;
    }
    // Written under the lock, so that a cancel notice that comes now
    // finds the call either in flight or answered.
    s.out.line(response);
    drop(flights);
    log_call(s, client, tool, pane, outcome);
}

fn log_call(s: &Server, client: Option<&str>, tool: &str, pane: Option<u64>, outcome: &str) {
    let who = client.map_or_else(String::new, |c| {
        format!("client \"{}\", ", tools::shown_word(c))
    });
    let where_ = pane.map_or_else(String::new, |p| format!(" pane %{p}"));
    s.log(&format!("{who}{tool}{where_}: {outcome}"));
}

// ------------------------------------------------------------ tools

/// The label of the attachments for `client`: `mcp:` and the name,
/// reduced to what the daemon keeps of a label, at most 64 bytes cut at a
/// character boundary.
pub(crate) fn label(client: Option<&str>) -> String {
    let name: String = client
        .unwrap_or_default()
        .chars()
        .filter(|c| !crabitty_session_proto::text::is_forbidden(*c) && !invisible(*c))
        .collect();
    sanitize(
        &format!("mcp:{name}"),
        crabitty_session_proto::control::LABEL_MAX,
    )
}

/// What `shown_bytes` shows escaped (invisible and direction-changing
/// characters): dropped from a label.
fn invisible(c: char) -> bool {
    let shown = crabitty_session_proto::control::shown_bytes(c.encode_utf8(&mut [0; 4]).as_bytes());
    shown.starts_with("\\u{") || shown.starts_with("\\x")
}

/// The error name of a failure (session-control 5.9 and 10.3).
pub(crate) fn error_name(e: &CtlError) -> &'static str {
    use super::port::exit_for;
    match e {
        CtlError::Refused { name, .. } => name.name(),
        CtlError::Daemon { code, .. } => {
            use crabitty_session_proto::msg::ErrorCode as C;
            match code {
                C::NotFound => "no_session",
                C::Forbidden => "forbidden",
                C::Limit => "limit",
                C::Limited => "limited",
                C::Timeout => "timeout",
                C::Invalid => "invalid",
                C::Unsupported => "version",
                C::Exists | C::Protocol | C::Failed => "failed",
            }
        }
        CtlError::Client(c) => match exit_for(c) {
            exit_code::NOT_RUNNING => "daemon_not_running",
            exit_code::VERSION => "version",
            exit_code::NO_SESSION => "no_session",
            exit_code::TRANSPORT => "transport",
            _ => match c {
                crabitty_session_client::ClientError::Protocol(_) => "transport",
                _ => "failed",
            },
        },
        CtlError::Closed(r) => match r {
            crabitty_session_proto::msg::ByeReason::Kicked => "forbidden",
            crabitty_session_proto::msg::ByeReason::SessionEnded => "no_session",
            _ => "transport",
        },
        CtlError::Version => "version",
        CtlError::NotFound(_) => "no_session",
        CtlError::Usage(_) => "invalid",
        CtlError::Keychain(_) | CtlError::Failed(_) => "failed",
        CtlError::Cancelled => "cancelled",
    }
}

/// A session a call resolved to.
struct Sess {
    id: SessionId,
    name: String,
    epoch: u64,
}

const NOWHERE: Place<'static> = Place {
    inside: None,
    pane: None,
};

/// A connection for the session list, with the control calls.
fn port(s: &Server) -> Result<Box<dyn control::CallPort>, CtlError> {
    let port = s.setup.connector.calls(None, control::CALL_FEATURES)?;
    let need =
        crabitty_session_proto::features::CONTROL | crabitty_session_proto::features::COMMANDS;
    if port.features() & need != need {
        return Err(CtlError::Version);
    }
    Ok(port)
}

/// The session `target` names, else `-t`, else the one used most recently.
fn resolve_session(
    s: &Server,
    target: Option<&Target>,
) -> Result<(Sess, Vec<SessionInfo>), CtlError> {
    let mut p = port(s)?;
    let list = control::list_sessions(p.as_mut())?;
    let epoch = p.daemon_epoch();
    drop(p);
    let name = target
        .and_then(|t| t.session.as_deref())
        .or(s.setup.session.as_deref());
    let id = crabitty_core::launch::resolve_target(name, &list, false).map_err(|e| {
        CtlError::NotFound(match name {
            None => "there is no session".into(),
            Some(_) => sanitize(&e.to_string(), MESSAGE_MAX),
        })
    })?;
    let name = list
        .iter()
        .find(|x| x.id == id)
        .map(|x| x.name.clone())
        .unwrap_or_default();
    Ok((Sess { id, name, epoch }, list))
}

fn session_only(name: &str) -> Target {
    Target {
        session: Some(name.to_owned()),
        tab: None,
        pane: None,
    }
}

/// Opens an attachment on the session `sess`.
fn open(s: &Server, sess: &Sess, label: &str) -> Result<control::Attachment, CtlError> {
    let att = control::open(
        s.setup.connector.as_ref(),
        &NOWHERE,
        Some(&session_only(&sess.name)),
        s.setup.token.clone(),
        s.setup.want(),
        label,
        0,
    )?;
    if att.session != sess.id {
        return Err(CtlError::NotFound(
            "the session changed while it was being opened".into(),
        ));
    }
    Ok(att)
}

/// The pane `target` names in `sess`. A link opened by this very call
/// (`fresh`) resolves from its own layout; so does a pane id the link's
/// layout holds. Positions, tab-relative targets, the default pane and an
/// id the layout lacks are resolved from a layout read now, through a
/// short-lived attachment on a connection of its own; that layout then
/// replaces the link's, so an id seen once resolves from the link after.
fn resolve_pane(
    s: &Server,
    link: &Link,
    fresh: bool,
    sess: &Sess,
    target: Option<&Target>,
    label: &str,
) -> Result<PaneId, CtlError> {
    let t = Target {
        session: Some(sess.name.clone()),
        tab: target.and_then(|t| t.tab),
        pane: target.and_then(|t| t.pane),
    };
    let not_found = |e: CtlError| match e {
        CtlError::NotFound(message) => CtlError::Refused {
            name: Refusal::NotFound,
            message,
        },
        other => other,
    };
    let cached = link.layout();
    let known_id = match (t.tab, t.pane) {
        (None, Some(PaneSel::Id(id))) => cached.panes.iter().any(|f| f.pane.0 == id),
        _ => false,
    };
    if fresh || known_id {
        return control::resolve_pane(&cached, Some(&t), None).map_err(not_found);
    }
    let att = open(s, sess, label)?;
    link.set_layout(att.layout.clone());
    control::resolve_pane(&att.layout, Some(&t), None).map_err(not_found)
}

/// Runs a tool; the structured result and the pane it named.
fn execute(
    s: &Server,
    call: &Call,
    client: Option<&str>,
    cancel: &AtomicBool,
) -> (Value, Option<u64>) {
    let label = label(client);
    let mut pane = None;
    let r = match call {
        Call::SessionList => session_list(s, &label),
        // Read in this process; no control attachment.
        Call::History(ask) => return (history::run(s.setup.history.as_ref(), ask), None),
        _ => pane_tool(s, call, &label, cancel, &mut pane),
    };
    let v = match r {
        Ok(v) => v,
        Err(e) => tools::error(error_name(&e), &e.message()),
    };
    (v, pane.map(|p| p.0))
}

fn session_list(s: &Server, label: &str) -> Result<Value, CtlError> {
    let mut p = port(s)?;
    let list = control::list_sessions(p.as_mut())?;
    drop(p);
    let default = crabitty_core::launch::resolve_target(s.setup.session.as_deref(), &list, false)
        .ok()
        .map(|i| i.0);
    let layouts = super::run::ls_layouts(
        s.setup.connector.as_ref(),
        &list,
        s.setup.token.as_ref(),
        s.setup.want(),
        label,
    )?;
    {
        let links = locked(&s.links);
        for (id, l) in &layouts {
            links.refresh(SessionId(*id), label, l);
        }
    }
    let mut live: Vec<SessionInfo> = list.into_iter().filter(|x| !x.dormant).collect();
    live.sort_by(|a, b| a.name.cmp(&b.name));
    let positions: HashMap<u64, Vec<control::PanePos>> = layouts
        .iter()
        .map(|(id, l)| (*id, control::walk(l)))
        .collect();
    let text = super::ls::json_with(&live, &[], Some(&positions));
    let parsed: Value = serde_json::from_str(&text).map_err(|_| super::capture::unexpected())?;
    let mut sessions = parsed
        .get("sessions")
        .cloned()
        .unwrap_or(Value::Array(Vec::new()));
    for x in sessions.as_array_mut().into_iter().flatten() {
        let active = x
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|id| layouts.get(&id))
            .and_then(|l| l.tabs.iter().find(|t| t.id == l.active_tab))
            .map(|t| t.focused.0);
        if let Some(o) = x.as_object_mut() {
            o.insert("active_pane".into(), json!(active));
        }
    }
    Ok(tools::ok(
        json!({
            "v": 1,
            "default_session": default,
            "sessions": sessions,
            "untrusted": [],
        }),
        &[],
    ))
}

fn pane_tool(
    s: &Server,
    call: &Call,
    label: &str,
    cancel: &AtomicBool,
    named: &mut Option<PaneId>,
) -> Result<Value, CtlError> {
    let target = call.target();
    let (sess, _) = resolve_session(s, target)?;
    let (link, fresh) = {
        let mut links = locked(&s.links);
        match links.get(sess.id, label)? {
            Want::Use(l) => (l, false),
            Want::Open => {
                let l = Link::start(open(s, &sess, label)?, label.to_owned());
                s.log(&format!(
                    "opened control attachment {} on session {} with the rights {}",
                    l.control,
                    sanitize(&l.name, 69),
                    l.rights.names()
                ));
                links.add(Arc::clone(&l));
                (l, true)
            }
        }
    };
    // What fails before a call goes out on the link (the resolution's own
    // connection, the own-pane rule) is this call's error only: the link
    // did nothing wrong and stays.
    let ready = (|| {
        let pane = resolve_pane(s, &link, fresh, &sess, target, label)?;
        *named = Some(pane);
        if tools::writes_call(call)
            && s.setup.own.is_some_and(|o| {
                o.epoch == sess.epoch && o.session == sess.id.0 && o.pane == pane.0
            })
        {
            return Err(CtlError::Refused {
                name: Refusal::Invalid,
                message: "this pane runs the MCP server itself; name another pane in the target"
                    .into(),
            });
        }
        Ok(pane)
    })();
    let pane = match ready {
        Ok(p) => p,
        Err(e) => {
            locked(&s.links).release(&link, false);
            return Err(e);
        }
    };
    // Only an error of the link's own call ends the link.
    let mut caller = LinkCaller(Arc::clone(&link));
    let r = run_on(&mut caller, pane, call, cancel);
    let dead = matches!(&r, Err(e) if link::ends_link(e));
    locked(&s.links).release(&link, dead);
    r
}

/// The daemon call of a tool on `pane`; the ok result.
fn run_on(
    caller: &mut impl Caller,
    pane: PaneId,
    call: &Call,
    cancel: &AtomicBool,
) -> Result<Value, CtlError> {
    let hooks = || Hooks {
        interrupt: Some(cancel),
        ..Hooks::default()
    };
    let unexpected = super::capture::unexpected;
    match call {
        Call::SessionList | Call::History(_) => Err(unexpected()),
        Call::Capture {
            what, max_bytes, ..
        } => {
            let what = match *what {
                tools::CaptureKind::Screen => CaptureWhat::Screen,
                tools::CaptureKind::Tail(rows) => CaptureWhat::Tail { rows },
                tools::CaptureKind::Command(record) => CaptureWhat::Command { record },
            };
            let max_bytes = *max_bytes;
            let m = caller.call(
                |call| ControlMsg::PaneCapture {
                    call,
                    pane,
                    what,
                    max_rows: 0,
                    max_bytes,
                },
                &mut hooks(),
            )?;
            let v = super::capture::captured_json(&m).ok_or_else(unexpected)?;
            Ok(tools::ok(v, &[]))
        }
        Call::Read {
            cursor,
            start,
            wait_ms,
            max_rows,
            ..
        } => {
            let (cursor, start, wait_ms, max_rows) = (*cursor, *start, *wait_ms, *max_rows);
            let m = caller.call(
                |call| ControlMsg::PaneRead {
                    call,
                    pane,
                    cursor,
                    start,
                    max_rows,
                    max_bytes: 0,
                    wait_ms,
                },
                &mut hooks(),
            )?;
            let ControlMsg::PaneRows {
                gap,
                rows,
                tail,
                cursor: next,
                alt_screen,
                exited,
                timed_out,
                ..
            } = m
            else {
                return Err(unexpected());
            };
            let mut v =
                super::watch::rows_line(pane, &rows, tail.as_deref(), &next, alt_screen, exited);
            if let Some(o) = v.as_object_mut() {
                o.remove("kind");
                o.insert(
                    "gap".into(),
                    gap.map_or(Value::Null, |g| {
                        let (name, skipped) = super::watch::gap_name(g);
                        json!({ "gap": name, "skipped": skipped })
                    }),
                );
                o.insert("timed_out".into(), Value::Bool(timed_out));
            }
            Ok(tools::ok(v, &[]))
        }
        Call::Wait {
            until, timeout_ms, ..
        } => {
            let conds: Vec<_> = until.iter().map(|(w, _)| w.clone()).collect();
            let names: Vec<&str> = until.iter().map(|(_, n)| *n).collect();
            let w =
                super::wait::wait_for(caller, pane, &conds, u64::from(*timeout_ms), Some(cancel))?;
            let mut v = super::wait::waited_json(pane, &names, &w);
            if let Some(o) = v.as_object_mut() {
                o.insert("met_index".into(), json!(w.0));
            }
            Ok(tools::ok(v, &[]))
        }
        Call::Commands { after, max, .. } => {
            let (after, max) = (*after, *max);
            let m = caller.call(
                |call| ControlMsg::CommandsRequest {
                    call,
                    pane,
                    after,
                    max,
                },
                &mut hooks(),
            )?;
            let v = super::commands::commands_json(&m).ok_or_else(unexpected)?;
            Ok(tools::ok(v, &[]))
        }
        Call::Send {
            text, paste, enter, ..
        } => {
            let (first, separate) = super::send::plan(text.clone().into_bytes(), *paste, *enter)?;
            let written = super::send::writes(first, separate, *paste, |mode, bytes| match caller
                .call(
                    |call| ControlMsg::PaneSend {
                        call,
                        pane,
                        mode,
                        bytes,
                    },
                    &mut hooks(),
                )? {
                ControlMsg::PaneSent { written, .. } => Ok(written),
                _ => Err(unexpected()),
            })?;
            Ok(tools::ok(super::send::sent_json(pane.0, written), &[]))
        }
        Call::Run {
            command,
            timeout_ms,
            max_output,
            ..
        } => {
            let ran = super::exec::run_once(
                caller,
                pane,
                command.clone(),
                *timeout_ms,
                *max_output,
                Some(cancel),
            )?;
            Ok(tools::ok(super::exec::ran_json(pane, &ran), &["exit_code"]))
        }
    }
}
