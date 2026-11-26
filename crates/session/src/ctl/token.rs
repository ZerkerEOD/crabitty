//! `token mint | ls | revoke`: the tokens a program can open a control
//! attachment with (session-control 6.2). The requests go on a connection
//! that is not a control attachment, one at a time.
//!
//! **Where a token's value goes.** `token mint` keeps it in the OS
//! keychain, service `<APP_ID>.control`, under the token's name, and
//! prints only the name; `--token-name NAME` reads it back from there.
//! `token mint --print` prints the value once on standard output, to move
//! it to another machine, and keeps nothing. The value is never an
//! argument, never read from the environment, never in an error or a log.
//! Where no keychain is available, `token mint` without `--print` fails
//! before anything is made.
//!
//! A token that holds the right to write without asking is made only after
//! a person at a session allowed it (up to a minute); `token mint` says so
//! on standard error while it waits. `token revoke` ends a token, closes
//! what was opened with it, and removes the keychain's entry of that name
//! when there is one.
//!
//! `token ls --json`: see `token-schema.json`.

use zeroize::Zeroizing;

use crabitty_core::launch::control::TokenOp;
use crabitty_core::launch::exit_code;
use crabitty_session_proto::control::{Rights, TokenInfo, rights_words, utc_text};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::text::sanitize;

use super::control::{self, CtlEnv, CtlError};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of `token ls --json`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("token-schema.json");

pub(crate) fn run(op: &TokenOp, c: &dyn Connector, con: &mut Console<'_>, env: &CtlEnv<'_>) -> u8 {
    let json = matches!(op, TokenOp::Ls { json: true });
    match go(op, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, json, &e),
    }
}

fn info_json(t: &TokenInfo) -> serde_json::Value {
    let names = t.rights.names();
    let names: Vec<&str> = names.split(',').filter(|s| !s.is_empty()).collect();
    serde_json::json!({
        "name": sanitize(&t.name, 64),
        "rights": names,
        "session": t.session.as_deref().map(|s| sanitize(s, 69)),
        "expires_ms": t.expires_ms,
        "created_ms": t.created_ms,
        "created_pid": t.created_pid,
        "created_uid": t.created_uid,
        "last_used_ms": t.last_used_ms,
        "uses": t.uses,
    })
}

fn go(
    op: &TokenOp,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    let service = control::keychain_service();
    match op {
        TokenOp::Mint {
            name,
            rights,
            session,
            life_s,
            print,
        } => {
            // A keychain that cannot keep the value fails the command
            // before a token exists.
            if !print && let Err(e) = env.keychain.get(&service, name) {
                return Err(CtlError::Keychain(control::keychain_unusable(&e)));
            }
            let mut port = control::token_port(c)?;
            if rights.has(Rights::WRITE) {
                let _ = writeln!(
                    con.err,
                    "{}: a token that lets a program type without asking needs a person at a \
                     session to allow it; waiting up to a minute",
                    crabitty_brand::BINARY_NAME
                );
            }
            let minted = control::token_request(
                port.as_mut(),
                ControlMsg::TokenMint {
                    name: name.clone(),
                    rights: *rights,
                    session: session.clone(),
                    life_s: *life_s,
                },
                |m| matches!(m, ControlMsg::TokenMinted { .. }),
                env.interrupt,
            )?;
            let ControlMsg::TokenMinted {
                token, expires_ms, ..
            } = minted
            else {
                return Err(super::capture::unexpected());
            };
            let text = Zeroizing::new(token.text());
            drop(token);
            if *print {
                let _ = writeln!(con.out, "{}", text.as_str());
                let _ = con.out.flush();
                return Ok(exit_code::SUCCESS);
            }
            if let Err(e) = env.keychain.set(&service, name, &text) {
                // Nobody could use it: it goes again.
                let undone = control::token_request(
                    port.as_mut(),
                    ControlMsg::TokenRevoke { name: name.clone() },
                    |m| matches!(m, ControlMsg::Done),
                    &std::sync::atomic::AtomicBool::new(false),
                )
                .is_ok();
                return Err(CtlError::Keychain(format!(
                    "the token was made but the keychain could not keep it ({}); {}",
                    control::keychain_unusable(&e),
                    if undone {
                        "it was revoked again"
                    } else {
                        "revoke it with token revoke"
                    }
                )));
            }
            let _ = writeln!(con.out, "{name}");
            let _ = writeln!(
                con.err,
                "{}: kept in the keychain; it may {} until {}",
                crabitty_brand::BINARY_NAME,
                rights_words(*rights),
                utc_text(expires_ms)
            );
            Ok(exit_code::SUCCESS)
        }
        TokenOp::Ls { json } => {
            let mut port = control::token_port(c)?;
            let listed = control::token_request(
                port.as_mut(),
                ControlMsg::TokenList,
                |m| matches!(m, ControlMsg::TokenListed { .. }),
                env.interrupt,
            )?;
            let ControlMsg::TokenListed { tokens } = listed else {
                return Err(super::capture::unexpected());
            };
            if *json {
                control::print_json(
                    con.out,
                    &serde_json::json!({
                        "v": 1,
                        "tokens": tokens.iter().map(info_json).collect::<Vec<_>>(),
                    }),
                );
            } else {
                for t in &tokens {
                    let session = t
                        .session
                        .as_deref()
                        .map_or_else(|| "any session".to_owned(), |s| sanitize(s, 69));
                    let _ = writeln!(
                        con.out,
                        "{}  {session}  until {}  used {} times  may {}",
                        sanitize(&t.name, 64),
                        utc_text(t.expires_ms),
                        t.uses,
                        rights_words(t.rights)
                    );
                }
                let _ = con.out.flush();
            }
            Ok(exit_code::SUCCESS)
        }
        TokenOp::Revoke { name } => {
            let mut port = control::token_port(c)?;
            let r = control::token_request(
                port.as_mut(),
                ControlMsg::TokenRevoke { name: name.clone() },
                |m| matches!(m, ControlMsg::Done),
                env.interrupt,
            );
            // The keychain's entry of that name goes too, when there is
            // one and a keychain to ask, once the daemon holds no such
            // token.
            if matches!(
                r,
                Ok(_)
                    | Err(CtlError::Daemon {
                        code: crabitty_session_proto::msg::ErrorCode::NotFound,
                        ..
                    })
            ) {
                let _ = env.keychain.delete(&service, name);
            }
            r.map(|_| exit_code::SUCCESS)
        }
    }
}
