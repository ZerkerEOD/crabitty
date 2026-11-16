//! The SSH manager service process (plugins spec 12.1). The host starts it
//! through the sandbox launcher with the RPC channel at fd 3 (Unix) or an
//! inherited pipe handle (Windows); it is not meant to be run by hand.
//!
//! Skeleton: exits with status 2.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    eprintln!(
        "ssh-manager: service plugin (RPC protocol {}); started by the plugin host, not implemented yet",
        hermitty_plugin_rpc::PROTOCOL_VERSION
    );
    std::process::ExitCode::from(2)
}
