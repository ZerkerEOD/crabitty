//! `send`: types bytes into a pane (`PaneSend`, session-control 5.4).
//!
//! The words are joined with one space; `-` reads standard input (at most
//! 64 KiB, more is a usage error). Raw bytes by default, a paste with
//! `--paste` (UTF-8 text only), hex digits with `--hex`; `--enter` adds
//! one carriage return (after a paste, as a second write, so that it is a
//! key and not part of the pasted text). The attachment asks for the
//! right to write, either kind: without a token that writes, a person at
//! the session allows the bytes, and this command says so on standard
//! error while it waits. Ctrl+C withdraws a write that still waits.
//!
//! `--json`: `{"v":1,"pane":12,"written":5,"approval":"once"}`
//! (`send-schema.json`).

use std::io::Read as _;

use crabitty_core::launch::control::{SEND_STDIN_MAX, SendArgs, SendText, decode_hex};
use crabitty_core::launch::exit_code;
use crabitty_session_proto::control::{Approval, Rights, SEND_MAX, SendMode};
use crabitty_session_proto::msg::ControlMsg;

use super::control::{self, CtlEnv, CtlError, Hooks};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("send-schema.json");

/// What a person reads on standard error while a write waits.
pub(crate) const WAITING: &str =
    "waiting for a person at the session to allow this; Ctrl+C withdraws it";

pub(crate) fn run(a: &SendArgs, c: &dyn Connector, con: &mut Console<'_>, env: &CtlEnv<'_>) -> u8 {
    match go(a, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, a.json, &e),
    }
}

/// Standard input for `send -`: at most [`SEND_STDIN_MAX`] bytes.
fn read_stdin(con: &mut Console<'_>) -> Result<Vec<u8>, CtlError> {
    let mut v = Vec::new();
    con.stdin
        .take(SEND_STDIN_MAX as u64 + 1)
        .read_to_end(&mut v)
        .map_err(|_| CtlError::Failed("cannot read standard input".into()))?;
    if v.len() > SEND_STDIN_MAX {
        return Err(CtlError::Usage(format!(
            "send -: standard input is over {SEND_STDIN_MAX} bytes"
        )));
    }
    Ok(v)
}

/// The bytes of the first write, and whether a carriage return follows as
/// a write of its own.
fn bytes(a: &SendArgs, con: &mut Console<'_>) -> Result<(Vec<u8>, bool), CtlError> {
    let b = match &a.text {
        SendText::Bytes(b) => b.clone(),
        SendText::Stdin => {
            let raw = read_stdin(con)?;
            if a.hex {
                let text = std::str::from_utf8(&raw)
                    .ok()
                    .map(|t| t.trim_end_matches(['\n', '\r']))
                    .ok_or_else(|| {
                        CtlError::Usage("send --hex: standard input is not hex".into())
                    })?;
                decode_hex(text).ok_or_else(|| {
                    CtlError::Usage(
                        "send --hex: standard input is pairs of hexadecimal digits, bytes may be \
                         split by spaces"
                            .into(),
                    )
                })?
            } else {
                raw
            }
        }
    };
    plan(b, a.paste, a.enter)
}

/// The bytes of the first write of `b` with `paste` and `enter`, and
/// whether a carriage return follows as a write of its own (after a
/// paste, so that it is a key and not part of the pasted text).
pub(crate) fn plan(mut b: Vec<u8>, paste: bool, enter: bool) -> Result<(Vec<u8>, bool), CtlError> {
    if paste && std::str::from_utf8(&b).is_err() {
        return Err(CtlError::Usage(
            "send --paste: the text is not UTF-8".into(),
        ));
    }
    let separate_enter = enter && paste;
    if enter && !paste {
        b.push(b'\r');
    }
    if b.len() > SEND_MAX {
        return Err(CtlError::Usage(format!(
            "send: the text is over {SEND_MAX} bytes"
        )));
    }
    if b.is_empty() && !separate_enter {
        return Err(CtlError::Usage("send: the text is empty".into()));
    }
    Ok((b, separate_enter))
}

/// The writes of a plan: `first` (a paste when `paste`), then the
/// carriage return of `separate_enter`; the bytes written in all and how
/// the first write was allowed. A refused write ends it.
pub(crate) fn writes(
    first: Vec<u8>,
    separate_enter: bool,
    paste: bool,
    mut write: impl FnMut(SendMode, Vec<u8>) -> Result<(u32, Approval), CtlError>,
) -> Result<(u32, Approval), CtlError> {
    let mut written = 0u32;
    let mut approval = Approval::NotNeeded;
    if !first.is_empty() {
        let mode = if paste {
            SendMode::Paste
        } else {
            SendMode::Raw
        };
        let (n, ap) = write(mode, first)?;
        written = n;
        approval = ap;
    }
    if separate_enter {
        let (n, ap) = write(SendMode::Raw, b"\r".to_vec())?;
        if written == 0 {
            approval = ap;
        }
        written = written.saturating_add(n);
    }
    Ok((written, approval))
}

/// The `--json` answer of a send to `pane`.
pub(crate) fn sent_json(pane: u64, written: u32, approval: Approval) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "pane": pane,
        "written": written,
        "approval": approval.name(),
    })
}

/// One `PaneSend`, saying on standard error when it waits for a person.
fn write(
    att: &mut control::Attachment,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
    mode: SendMode,
    bytes: Vec<u8>,
) -> Result<(u32, Approval), CtlError> {
    let pane = att.pane;
    let err = &mut *con.err;
    // Without the right to write without asking a person is asked: said
    // at once. With it, a write the replay guard holds waits too: said
    // when no answer came in a moment.
    let asks = !att.rights.has(Rights::WRITE);
    if asks {
        let _ = writeln!(err, "{}: {WAITING}", crabitty_brand::BINARY_NAME);
    }
    let mut note = || {
        let _ = writeln!(err, "{}: {WAITING}", crabitty_brand::BINARY_NAME);
    };
    let mut hooks = Hooks {
        interrupt: Some(env.interrupt),
        slow: (!asks).then_some((env.slow, &mut note as &mut dyn FnMut())),
        other: None,
    };
    match att.call(
        |call| ControlMsg::PaneSend {
            call,
            pane,
            mode,
            bytes,
        },
        &mut hooks,
    )? {
        ControlMsg::PaneSent {
            written, approval, ..
        } => Ok((written, approval)),
        _ => Err(CtlError::Failed(
            "unexpected answer from the session service".into(),
        )),
    }
}

fn go(
    a: &SendArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    let token = control::token_value(a.token.as_ref(), env.keychain, con.stdin)?;
    let (first, separate_enter) = bytes(a, con)?;
    let mut att = control::open(
        c,
        &control::place(con, env),
        a.target.as_ref(),
        token,
        Rights(Rights::WRITE | Rights::WRITE_ASK),
        &control::label("send"),
        0,
    )?;
    let (written, approval) = writes(first, separate_enter, a.paste, |mode, b| {
        write(&mut att, con, env, mode, b)
    })?;
    if a.json {
        control::print_json(con.out, &sent_json(att.pane.0, written, approval));
    }
    Ok(exit_code::SUCCESS)
}
