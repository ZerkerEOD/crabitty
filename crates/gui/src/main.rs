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
    hermitty_core::plugins::set_bridge_factory(std::sync::Arc::new(plugins::Factory));
    let code = hermitty_shell_gtk::run_with_instance(options, listener);
    trace::finish();
    code
}

#[cfg(target_os = "linux")]
mod plugins {
    use hermitty_core::plugins::{
        BridgeFactory, NullBridge, PluginBridge, PluginDirs, PluginsConfig,
    };
    use hermitty_plugin_host::{HostOptions, PluginHost};
    use hermitty_plugin_package::store::Layout;

    /// Creates the plugin host for this process.
    pub(crate) struct Factory;

    impl BridgeFactory for Factory {
        fn create(&self, config: &PluginsConfig) -> Box<dyn PluginBridge> {
            match PluginDirs::from_env() {
                Some(d) => Box::new(PluginHost::new(HostOptions {
                    layout: Layout {
                        data: d.data,
                        state: d.state,
                        cache: d.cache,
                        config: d.config,
                        bundled: d.bundled,
                    },
                    config: config.plugins.clone(),
                })),
                // No home directory: no plugin store, no plugins.
                None => Box::new(NullBridge::default()),
            }
        }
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
