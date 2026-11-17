//! The e-mail channel's service process (remote-sessions spec 14.2):
//! started by the plugin host through the sandbox launcher with the RPC
//! channel named by `<ENV_PREFIX>_RPC_FD` (Unix) or `<ENV_PREFIX>_RPC_HANDLES`
//! (Windows). It answers one call at a time and keeps no state between
//! deliveries.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use hermitty_plugin_notify_email::service;
use hermitty_plugin_rpc::client::{Incoming, PluginConn, env_var};

fn main() -> ExitCode {
    if std::env::var_os(env_var(hermitty_brand::ENV_PREFIX)).is_none() {
        eprintln!("notify-email: a service plugin the host starts; it takes no arguments");
        return ExitCode::from(2);
    }
    let sdk = format!("notify-email/{}", hermitty_plugin_notify_email::VERSION);
    let mut conn = match PluginConn::from_env(
        hermitty_brand::ENV_PREFIX,
        hermitty_plugin_api::API_VERSION,
        &sdk,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("notify-email: no channel to the host: {e}");
            return ExitCode::from(2);
        }
    };
    loop {
        match conn.next_incoming() {
            Ok(Incoming::Call {
                channel,
                name,
                args,
            }) => {
                let resp = service::handle(&mut conn, &name, &args);
                if conn.reply(channel, &resp).is_err() {
                    return ExitCode::SUCCESS;
                }
            }
            Ok(Incoming::Shutdown) | Err(_) => return ExitCode::SUCCESS,
        }
    }
}
