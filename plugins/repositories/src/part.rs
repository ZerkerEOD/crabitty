//! The plugin part: palette entries, key, menus, settings, the branch
//! mark. Started by the plugin host, it runs in the plugin's box. It never
//! reads a file or a repository and never starts a program: it asks the
//! host to open the screen, and for the state of the repository a pane is
//! in.
//!
//! - [`app`]: what it does with an action, an event or a timer.
//! - [`mark`]: what the branch mark says.
//! - [`host`]: what it asks of the host; [`events`]: what the host tells.

pub mod app;
pub mod events;
pub mod host;
pub mod mark;

use std::process::ExitCode;

use crabitty_plugin_rpc::api::{ActionContext, GuestResult, RunActionArgs, names};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::client::{Incoming, PluginConn, env_var};
use crabitty_plugin_rpc::value::{Bytes, Value};

use app::App;
use host::{Host, RpcHost};

/// Runs the service until the host ends it.
pub fn main() -> ExitCode {
    if std::env::var_os(env_var(crabitty_brand::ENV_PREFIX)).is_none() {
        eprintln!(
            "repositories: a plugin that the application starts; to open the screen, give `{}`",
            crate::SCREEN_WORD
        );
        return ExitCode::from(2);
    }
    let sdk = format!("repositories/{}", crate::VERSION);
    let conn = match PluginConn::from_env(
        crabitty_brand::ENV_PREFIX,
        crabitty_plugin_api::API_VERSION,
        &sdk,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("repositories: no channel to the host: {e}");
            return ExitCode::from(2);
        }
    };
    let mut host = RpcHost::new(conn);
    let mut app = App::default();
    loop {
        match host.conn.next_incoming() {
            Ok(Incoming::Call {
                channel,
                name,
                args,
            }) => {
                let answer = handle(&mut app, &mut host, &name, &args);
                if host.conn.reply(channel, &answer).is_err() {
                    return ExitCode::SUCCESS;
                }
            }
            Ok(Incoming::Shutdown) => return ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("repositories: channel closed ({e})");
                return ExitCode::SUCCESS;
            }
        }
    }
}

/// Answers one call of the host.
pub fn handle(app: &mut App, h: &mut dyn Host, name: &str, args: &[u8]) -> Response {
    let nothing = || Response::Returned(Vec::new());
    let bad = |e: crabitty_plugin_rpc::value::ValueError| Response::Failed(format!("{name}: {e}"));
    match name {
        names::GUEST_ACTIVATE => {
            app.activate(h);
            Response::Returned(GuestResult::Ok(()).to_bytes())
        }
        // The host takes the items down itself.
        names::GUEST_DEACTIVATE | "guest.on-ui" => nothing(),
        names::GUEST_RUN_ACTION => match RunActionArgs::from_bytes(args) {
            Ok((id, argument, ActionContext { window, pane })) => {
                let r: GuestResult = app.run_action(h, &id, argument.as_deref(), window, pane);
                Response::Returned(r.to_bytes())
            }
            Err(e) => bad(e),
        },
        names::GUEST_ON_EVENTS => match events::decode_batch(args) {
            Ok(batch) => {
                app.on_events(h, &batch);
                nothing()
            }
            Err(e) => bad(e),
        },
        names::GUEST_ON_TIMER => match <(u64,)>::from_bytes(args) {
            Ok((id,)) => {
                app.on_timer(h, id);
                nothing()
            }
            Err(e) => bad(e),
        },
        names::GUEST_SAVE_STATE => Response::Returned(None::<Bytes>.to_bytes()),
        // Not provided: the host treats `failed` as "not exported".
        other => Response::Failed(format!("unknown function {other}")),
    }
}
