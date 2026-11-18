//! Linux: the GTK host (daily-driver spec 10.1). The launcher `exec`s it
//! with the launcher's own arguments (plus `--new-instance` first when
//! the running instance could not be used), so the process id, and with
//! it the startup trace's process-start `t0`, stay the same. Run by hand
//! it behaves like the launcher without the instance client.
//!
//! Single instance: unless bypassed, the host binds the endpoint before
//! the toolkit starts (spec 10.2). When another launch won the race to
//! bind, this launch's request goes to that instance and the process
//! exits. The listener then belongs to the shell, which starts serving it
//! after the first frame ([`SHELL_SERVES_INSTANCE`]).

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
use std::process::ExitCode;

/// Whether the GTK shell takes the bound listener and serves it (work
/// package G: `hermitty_shell_gtk::run_with_instance` opens windows and
/// tabs on request after its first frame). With `false` this host would
/// not bind at all: a bound endpoint that nobody serves makes every
/// second launch wait for the hello timeout.
#[cfg(target_os = "linux")]
const SHELL_SERVES_INSTANCE: bool = true;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    use hermitty_core::{Invocation, launch, trace};
    use hermitty_launch::ServerRole;

    let start = std::time::Instant::now();
    let invocation = match launch::parse_args(std::env::args_os().skip(1)) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{}: {e}\n{}", hermitty_brand::BINARY_NAME, launch::usage());
            return ExitCode::from(2);
        }
    };
    let options = match invocation {
        Invocation::Version => {
            println!("{}", hermitty_launch::version_line());
            return ExitCode::SUCCESS;
        }
        Invocation::Help => {
            print!("{}", launch::usage());
            return ExitCode::SUCCESS;
        }
        Invocation::ImportTheme(t) => return hermitty_launch::import_theme(&t),
        Invocation::Terminfo => return hermitty_launch::print_terminfo(),
        Invocation::Plugin(args) => return hermitty_launch::run_plugin_tool(&args),
        Invocation::Run(options) => options,
    };
    if let Some(sink) = options.startup_trace.clone() {
        trace::init(sink);
        trace::mark_instant("main", start, &[]);
    }
    let mut listener = None;
    if SHELL_SERVES_INSTANCE && hermitty_launch::uses_instance(&options) {
        match hermitty_launch::bind_instance(&options) {
            ServerRole::Joined(code) => return code,
            ServerRole::Listening(l) => listener = Some(l),
            ServerRole::Standalone => {}
        }
    }
    // The plugin host's factory: the core uses it only after the first
    // frame was presented, and only with `plugins.enabled` (plugins spec
    // 4.1). Installing it runs no plugin code.
    hermitty_core::plugins::set_bridge_factory(std::sync::Arc::new(
        hermitty_plugin_host::platform::PlatformFactory::new()
            .with_clipboard(std::sync::Arc::new(GtkClipboard)),
    ));
    // Session windows (remote-sessions spec 3.1, 10): the connector over
    // `session-client`. Installing it connects to nothing; its
    // configuration loads on first use, off the UI thread.
    hermitty_gui::install(&options);
    // The Phase 6 pages (supporter-services spec 15): installing the
    // opener connects to nothing; a page connects when it opens.
    hermitty_gui::pages::install(&options);
    // The local event bus (remote-sessions spec 12.3): local panes'
    // events with `[notify]`'s rules, channels and outbox. Installing it
    // starts nothing; it loads at its first event.
    let events = hermitty_gui::events::install(Some(std::sync::Arc::new(KeychainSecrets)));
    hermitty_gui::connector::set_transport_events(Some(events));
    let code = hermitty_shell_gtk::run_with_instance(options, listener);
    trace::finish();
    code
}

/// `clipboard.read` for plugins: the shell's clipboard through its main
/// loop (the host asked the user first, spec 6.8).
#[cfg(target_os = "linux")]
struct GtkClipboard;

#[cfg(target_os = "linux")]
impl hermitty_plugin_host::seams::ClipboardSource for GtkClipboard {
    fn read_text(&self) -> Result<String, String> {
        hermitty_shell_gtk::read_clipboard_text(std::time::Duration::from_secs(2))
    }
}

/// Channel secrets (remote-sessions spec 14.1, 18.3) from the platform
/// keychain under `<APP_ID>.notify-channels`, where `notify secret set`
/// stores them; read on a delivery worker, never on the UI thread.
#[cfg(target_os = "linux")]
struct KeychainSecrets;

#[cfg(target_os = "linux")]
impl hermitty_gui::events::SecretLookup for KeychainSecrets {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String> {
        hermitty_keychain::platform()
            .get(service, name)
            .map_err(|e| e.to_string())
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!(
        "{}: only used on Linux; run {}",
        hermitty_brand::GUI_BINARY_NAME,
        hermitty_brand::BINARY_NAME
    );
    std::process::ExitCode::FAILURE
}
