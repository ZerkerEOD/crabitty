//! `send`: types bytes into a pane (`PaneSend`, session-control 5.4).
//!
//! The words are joined with one space; `-` reads standard input (at most
//! 64 KiB, more is a usage error). Raw bytes by default, a paste with
//! `--paste` (UTF-8 text only), hex digits with `--hex`; `--enter` adds
//! one carriage return (after a paste, as a second write, so that it is a
//! key and not part of the pasted text). The attachment asks for the
//! right to write, and the daemon types the bytes at once; nobody is
//! asked.
//!
//! `--json`: `{"v":1,"pane":12,"written":5}`
//! (`send-schema.json`).
//!
//! `--key NAME...` types named keys (`Enter`, `C-c`, `S-Enter`, …) with
//! one `PaneInput`: the background session service encodes each for the
//! pane's keyboard modes at that moment and says of each whether the mode
//! could tell it from the same key with fewer modifiers (`lossy`). It needs
//! a service with the commands of programs that drive sessions (exit 5
//! otherwise, before anything is typed). `--json`:
//! `{"v":1,"pane":12,"written":3,"keys":[{"name":"S-Enter","lossy":true}]}`
//! (`send-keys-schema.json`).

use std::io::Read as _;

use crabitty_core::launch::control::{SEND_STDIN_MAX, SendArgs, SendText, decode_hex};
use crabitty_core::launch::exit_code;
use crabitty_session_proto::automation::{INPUT_ITEMS_MAX, InputItem, KeyPress, PASTE_TEXT_MAX};
use crabitty_session_proto::control::{Rights, SEND_MAX, SendMode};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::ControlMsg;

use super::control::{self, CtlEnv, CtlError, Hooks};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("send-schema.json");

/// The JSON Schema of the `--json` answer of `send --key`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const KEYS_SCHEMA: &str = include_str!("send-keys-schema.json");

pub(crate) fn run(a: &SendArgs, c: &dyn Connector, con: &mut Console<'_>, env: &CtlEnv<'_>) -> u8 {
    match go(a, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, a.json, &e),
    }
}

/// Standard input for `send -`: at most [`SEND_STDIN_MAX`] bytes, or
/// [`PASTE_TEXT_MAX`] for a paste.
fn read_stdin(con: &mut Console<'_>, paste: bool) -> Result<Vec<u8>, CtlError> {
    let max = if paste {
        PASTE_TEXT_MAX
    } else {
        SEND_STDIN_MAX
    };
    let mut v = Vec::new();
    con.stdin
        .take(max as u64 + 1)
        .read_to_end(&mut v)
        .map_err(|_| CtlError::Failed("cannot read standard input".into()))?;
    if v.len() > max {
        return Err(CtlError::Usage(format!(
            "send -: standard input is over {max} bytes"
        )));
    }
    Ok(v)
}

/// The bytes of the first write, and whether a carriage return follows as
/// a write of its own.
fn bytes(a: &SendArgs, con: &mut Console<'_>) -> Result<(Vec<u8>, bool), CtlError> {
    let b = match &a.text {
        SendText::Bytes(b) => b.clone(),
        // Typed by `keys`, never as bytes.
        SendText::Keys(_) => {
            return Err(CtlError::Usage(
                "send --key takes no text with the keys".into(),
            ));
        }
        SendText::Stdin => {
            let raw = read_stdin(con, a.paste)?;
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
    // A paste over a write's size goes as one large paste
    // ([`ControlMsg::PanePaste`]) where the service has it.
    let max = if paste { PASTE_TEXT_MAX } else { SEND_MAX };
    if b.len() > max {
        return Err(CtlError::Usage(format!(
            "send: the text is over {max} bytes"
        )));
    }
    if b.is_empty() && !separate_enter {
        return Err(CtlError::Usage("send: the text is empty".into()));
    }
    Ok((b, separate_enter))
}

/// The writes of a plan: `first` (a paste when `paste`), then the
/// carriage return of `separate_enter`; the bytes written in all. A
/// refused write ends it.
pub(crate) fn writes(
    first: Vec<u8>,
    separate_enter: bool,
    paste: bool,
    mut write: impl FnMut(SendMode, Vec<u8>) -> Result<u32, CtlError>,
) -> Result<u32, CtlError> {
    let mut written = 0u32;
    if !first.is_empty() {
        let mode = if paste {
            SendMode::Paste
        } else {
            SendMode::Raw
        };
        written = write(mode, first)?;
    }
    if separate_enter {
        written = written.saturating_add(write(SendMode::Raw, b"\r".to_vec())?);
    }
    Ok(written)
}

/// The `--json` answer of a send to `pane`.
pub(crate) fn sent_json(pane: u64, written: u32) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "pane": pane,
        "written": written,
    })
}

/// The sentence for a text over a write's size against a service that
/// takes no larger paste: today's refusal, which names the limit.
fn over_send_max() -> CtlError {
    CtlError::Usage(format!("send: the text is over {SEND_MAX} bytes"))
}

/// One `PaneSend`, or one `PanePaste` for a paste over a write's size.
fn write(
    att: &mut control::Attachment,
    env: &CtlEnv<'_>,
    mode: SendMode,
    bytes: Vec<u8>,
) -> Result<u32, CtlError> {
    let pane = att.pane;
    let mut hooks = Hooks {
        interrupt: Some(env.interrupt),
        other: None,
    };
    let large = bytes.len() > SEND_MAX;
    if large && (mode != SendMode::Paste || att.features() & features::PASTE == 0) {
        return Err(over_send_max());
    }
    let msg = move |call| {
        if large {
            // UTF-8 was checked by `plan`.
            let text = String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            ControlMsg::PanePaste { call, pane, text }
        } else {
            ControlMsg::PaneSend {
                call,
                pane,
                mode,
                bytes,
            }
        }
    };
    match att.call(msg, &mut hooks)? {
        ControlMsg::PaneSent { written, .. } => Ok(written),
        _ => Err(CtlError::Failed(
            "unexpected answer from the background session service".into(),
        )),
    }
}

/// The `--json` answer of `send --key` to `pane`: each key by its
/// canonical name with its `lossy` flag.
pub(crate) fn keys_json(
    pane: u64,
    written: u32,
    keys: &[KeyPress],
    lossy: &[bool],
) -> serde_json::Value {
    let keys: Vec<serde_json::Value> = keys
        .iter()
        .zip(lossy.iter().copied().chain(std::iter::repeat(false)))
        .map(|(k, l)| {
            serde_json::json!({
                "name": crabitty_core::launch::keys::key_name(k),
                "lossy": l,
            })
        })
        .collect();
    serde_json::json!({
        "v": 1,
        "pane": pane,
        "written": written,
        "keys": keys,
    })
}

/// `send --key`: one `PaneInput` with the keys, in order.
fn keys(
    a: &SendArgs,
    keys: &[KeyPress],
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    if keys.len() > INPUT_ITEMS_MAX {
        return Err(CtlError::Usage(format!(
            "send --key: at most {INPUT_ITEMS_MAX} keys at once"
        )));
    }
    let token = control::token_value(a.token.as_ref(), env.keychain, con.stdin)?;
    let mut att = control::open(
        c,
        &control::place(con, env),
        a.target.as_ref(),
        token,
        Rights(Rights::WRITE),
        &control::label("send"),
        features::AUTOMATION,
    )?;
    control::need_automation(att.features())?;
    let pane = att.pane;
    let items: Vec<InputItem> = keys.iter().map(|k| InputItem::Key(*k)).collect();
    let mut hooks = Hooks {
        interrupt: Some(env.interrupt),
        other: None,
    };
    let (written, lossy) = match att.call(
        |call| ControlMsg::PaneInput { call, pane, items },
        &mut hooks,
    )? {
        ControlMsg::PaneInputDone { written, lossy, .. } => (written, lossy),
        _ => {
            return Err(CtlError::Failed(
                "unexpected answer from the background session service".into(),
            ));
        }
    };
    if a.json {
        control::print_json(con.out, &keys_json(pane.0, written, keys, &lossy));
    }
    Ok(exit_code::SUCCESS)
}

fn go(
    a: &SendArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    if let SendText::Keys(k) = &a.text {
        return keys(a, k, c, con, env);
    }
    let token = control::token_value(a.token.as_ref(), env.keychain, con.stdin)?;
    let (first, separate_enter) = bytes(a, con)?;
    // A paste over a write's size needs the large paste.
    let extra = if a.paste && first.len() > SEND_MAX {
        features::PASTE
    } else {
        0
    };
    let mut att = control::open(
        c,
        &control::place(con, env),
        a.target.as_ref(),
        token,
        Rights(Rights::WRITE),
        &control::label("send"),
        extra,
    )?;
    let written = writes(first, separate_enter, a.paste, |mode, b| {
        write(&mut att, env, mode, b)
    })?;
    if a.json {
        control::print_json(con.out, &sent_json(att.pane.0, written));
    }
    Ok(exit_code::SUCCESS)
}
