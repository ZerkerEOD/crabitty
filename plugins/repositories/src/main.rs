//! The Repositories plugin's program: the plugin part when the plugin host
//! starts it (no argument, the RPC channel in the environment), the screen
//! when its first argument is `screen`.

#![deny(unsafe_code)]

use std::process::ExitCode;

use crabitty_plugin_repositories::{SCREEN_WORD, part, screen};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    match args.next() {
        Some(word) if word == SCREEN_WORD => screen::main(args.collect()),
        Some(_) => {
            eprintln!("repositories: the only word is `{SCREEN_WORD}`");
            ExitCode::from(2)
        }
        None => part::main(),
    }
}
