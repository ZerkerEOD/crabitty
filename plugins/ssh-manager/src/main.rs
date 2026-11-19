//! The SSH manager service process (plugins spec 12.1). The host starts it
//! through the sandbox launcher with the RPC channel at fd 3 (Unix) or
//! inherited pipe handles (Windows), in its data directory; it is not
//! meant to be run by hand.

#![deny(unsafe_code)]

fn main() -> std::process::ExitCode {
    let sdk = format!("ssh-manager/{}", env!("CARGO_PKG_VERSION"));
    let mut conn = match crabitty_plugin_rpc::client::PluginConn::from_env(
        crabitty_brand::ENV_PREFIX,
        crabitty_plugin_api::API_VERSION,
        &sdk,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ssh-manager: {e} (this is a service plugin started by the plugin host)");
            return std::process::ExitCode::from(2);
        }
    };
    let dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let store = crabitty_plugin_ssh_manager::host::DirStore(dir);
    match crabitty_plugin_ssh_manager::service::serve(&mut conn, store) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ssh-manager: channel closed: {e}");
            std::process::ExitCode::from(1)
        }
    }
}
