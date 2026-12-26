//! The agents service process (remote-sessions spec 17), started by the
//! session daemon's plugin host through the sandbox launcher (the RPC
//! channel named by `<ENV_PREFIX>_RPC_FD` or `<ENV_PREFIX>_RPC_HANDLES`).

#![deny(unsafe_code)]

use std::process::ExitCode;

use crabitty_plugin_agents::host::RpcHost;
use crabitty_plugin_agents::service::Service;
use crabitty_plugin_rpc::client::{Incoming, PluginConn, env_var};

fn main() -> ExitCode {
    if std::env::var_os(env_var(crabitty_brand::ENV_PREFIX)).is_none() {
        eprintln!("agents: a service plugin that the session daemon starts; it takes no arguments");
        return ExitCode::from(2);
    }
    let sdk = format!("agents/{}", crabitty_plugin_agents::VERSION);
    let conn = match PluginConn::from_env(
        crabitty_brand::ENV_PREFIX,
        crabitty_plugin_api::API_VERSION,
        &sdk,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("agents: no channel to the host: {e}");
            return ExitCode::from(2);
        }
    };
    let mut host = RpcHost::new(conn);
    let mut svc = Service::new(crabitty_plugin_agents::PLUGIN_ID);
    // The working folder is the plugin's own data folder, the one folder
    // its sandbox may write.
    svc.set_record_dir(crabitty_plugin_agents::runs::FOLDER);
    loop {
        match host.conn.next_incoming() {
            Ok(Incoming::Call {
                channel,
                name,
                args,
            }) => {
                let resp = svc.handle(&mut host, &name, &args);
                if host.conn.reply(channel, &resp).is_err() {
                    return ExitCode::SUCCESS;
                }
            }
            Ok(Incoming::Shutdown) => {
                svc.deactivate(&mut host);
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("agents: channel closed ({e})");
                return ExitCode::SUCCESS;
            }
        }
    }
}
