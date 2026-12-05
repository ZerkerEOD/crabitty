//! What `scripts/macos/bundle.sh` needs from the brand crate, so the
//! script names nothing itself:
//!
//! - `--name`: the product's name (the bundle is `<name>.app`);
//! - `--app-id`: the bundle identifier (the icon files are named by it);
//! - `--binaries`: the launcher, the window app, the session service, the
//!   plugin tool and the helper program, one per line, the launcher first;
//! - `--plist [icon]`: the bundle's `Info.plist`, with an icon entry when
//!   the word `icon` follows.

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--name") => println!("{}", crabitty_brand::PRODUCT_NAME),
        Some("--app-id") => println!("{}", crabitty_brand::APP_ID),
        Some("--binaries") => {
            for b in [
                crabitty_brand::BINARY_NAME,
                crabitty_brand::GUI_BINARY_NAME,
                crabitty_brand::SESSION_BINARY_NAME,
                crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
                crabitty_brand::HELPER_BINARY_NAME,
            ] {
                println!("{b}");
            }
        }
        Some("--plist") => print!(
            "{}",
            crabitty_shell_macos::bundle::info_plist(
                env!("CARGO_PKG_VERSION"),
                crabitty_brand::BUILD_ID,
                args.get(1).is_some_and(|a| a == "icon"),
            )
        ),
        _ => {
            eprintln!("usage: info_plist --name | --app-id | --binaries | --plist [icon]");
            return std::process::ExitCode::from(2);
        }
    }
    std::process::ExitCode::SUCCESS
}
