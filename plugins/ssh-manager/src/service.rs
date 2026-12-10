//! The service loop: answers the host's calls of the plugin's exports
//! (`guest.activate`, `guest.deactivate`, `guest.run-action`,
//! `guest.on-ui`, `terminal3-guest.on-ssh-marks-failed`) over the RPC
//! channel (WIRE.md), calling back into the
//! host through [`crate::host::RpcHost`] while it handles one.

use crabitty_plugin_rpc::api::{ActivateArgs, GuestResult, RunActionArgs, names};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::client::{Incoming, PluginConn};
use crabitty_plugin_rpc::conn::ConnError;
use crabitty_plugin_rpc::value::Value;

use crate::app::App;
use crate::host::{RpcHost, Store};
use crate::ui::UiEvent;

/// `guest.on-ui` (not in `api::names` yet: the host does not send it to
/// services today).
pub const GUEST_ON_UI: &str = "guest.on-ui";

/// Serves until the host shuts the plugin down or the channel closes.
pub fn serve<S: Store>(conn: &mut PluginConn, store: S) -> Result<(), ConnError> {
    let mut app = App::new(&conn.hello.granted, store);
    loop {
        let (channel, name, args) = match conn.next_incoming()? {
            Incoming::Shutdown => return Ok(()),
            Incoming::Call {
                channel,
                name,
                args,
            } => (channel, name, args),
        };
        let resp = handle(conn, &mut app, &name, &args);
        conn.reply(channel, &resp)?;
    }
}

fn handle<S: Store>(conn: &mut PluginConn, app: &mut App<S>, name: &str, args: &[u8]) -> Response {
    let mut host = RpcHost { conn };
    match name {
        names::GUEST_ACTIVATE => match ActivateArgs::from_bytes(args) {
            Ok((info,)) => {
                app.grants = crate::host::Grants::parse(&info.granted);
                let r: GuestResult = app.activate(&mut host);
                Response::Returned(r.to_bytes())
            }
            Err(e) => Response::Failed(format!("{name}: {e}")),
        },
        names::GUEST_DEACTIVATE => Response::Returned(Vec::new()),
        names::GUEST_RUN_ACTION => match RunActionArgs::from_bytes(args) {
            Ok((id, arg, ctx)) => {
                let r: GuestResult = app.run_action(&mut host, &id, arg.as_deref(), ctx.window);
                Response::Returned(r.to_bytes())
            }
            Err(e) => Response::Failed(format!("{name}: {e}")),
        },
        crabitty_plugin_rpc::hosts::names::ON_SSH_MARKS_FAILED => {
            match crabitty_plugin_rpc::hosts::OnSshMarksFailedArgs::from_bytes(args) {
                Ok((pane, alias)) => {
                    app.on_ssh_marks_failed(&mut host, pane, &alias);
                    Response::Returned(Vec::new())
                }
                Err(e) => Response::Failed(format!("{name}: {e}")),
            }
        }
        GUEST_ON_UI => match <(UiEvent,)>::from_bytes(args) {
            Ok((ev,)) => {
                if let Err(e) = app.on_ui(&mut host, ev) {
                    eprintln!("ssh-manager: {e}");
                }
                Response::Returned(Vec::new())
            }
            Err(e) => Response::Failed(format!("{name}: {e}")),
        },
        other => Response::Failed(format!("unknown function {other}")),
    }
}
