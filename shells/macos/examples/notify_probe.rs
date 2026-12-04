//! What macOS answers an app about notifications in Notification Centre,
//! for the macOS workflow: it runs this inside a bundle of its own (built
//! with `--plist`, which prints that bundle's `Info.plist`: the app's
//! keys, this executable, and an identifier of its own) and prints the
//! bundle identifier, the permission before asking, the answer to asking,
//! and the answer to one notification. Each answer is waited for at most
//! 15 seconds. The bundle is unsigned, as the app is.

/// The probe bundle's executable name (this example's).
const EXECUTABLE: &str = "notify_probe";

fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--plist") {
        let plist = crabitty_shell_macos::bundle::info_plist(
            env!("CARGO_PKG_VERSION"),
            crabitty_brand::BUILD_ID,
            false,
        )
        .replace(
            &format!(
                "<key>CFBundleExecutable</key>\n\t<string>{}</string>",
                crabitty_brand::BINARY_NAME
            ),
            &format!("<key>CFBundleExecutable</key>\n\t<string>{EXECUTABLE}</string>"),
        )
        .replace(
            &format!("<string>{}</string>", crabitty_brand::APP_ID),
            &format!("<string>{}.notify-probe</string>", crabitty_brand::APP_ID),
        );
        print!("{plist}");
        return std::process::ExitCode::SUCCESS;
    }
    #[cfg(target_os = "macos")]
    {
        crabitty_shell_macos::notification_probe(std::time::Duration::from_secs(15))
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("the notification probe runs on macOS only");
        std::process::ExitCode::SUCCESS
    }
}
