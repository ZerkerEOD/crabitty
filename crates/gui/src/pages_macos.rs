//! The management pages on macOS: the opener the window app executable installs. Each page is a window of
//! the AppKit shell (`crabitty_shell_macos::pages`), its requests run by
//! this crate's [`Executor`] over the session connector, as the GTK pages
//! (`pages.rs`) do on Linux.

use std::sync::Arc;

use crate::connector::Connector;
use crate::manage::{Context, Executor};
use crate::models::pairing_ui::{self, Answer, PageKind, PageOpener, Request};

/// The executor behind the shell's page window.
struct Exec(Executor);

impl crabitty_shell_macos::pages::PageExecutor for Exec {
    fn send_all(&self, requests: Vec<Request>) {
        self.0.send_all(requests);
    }

    fn answers(&self) -> Vec<Answer> {
        self.0.answers()
    }
}

/// The window app's [`PageOpener`] on macOS.
#[derive(Debug)]
pub struct MacOpener {
    connector: Arc<Connector>,
}

impl PageOpener for MacOpener {
    fn open(&self, kind: PageKind, host: Option<String>) {
        // "Pair with a host" always talks to the local daemon.
        let host = if kind == PageKind::PairHost {
            None
        } else {
            host
        };
        let label = host.clone().unwrap_or_else(|| "this computer".to_owned());
        let page = pairing_ui::page(kind, &label);
        let connector = self.connector.clone();
        let exec = Executor::start(
            Box::new(move || connector.admin_connection(host.as_deref())),
            Context::this_device(),
            None,
        );
        crabitty_shell_macos::pages::open(page, Box::new(Exec(exec)));
    }
}

/// Installs the opener over a connector loaded as `launch` loads its
/// configuration (the window app executable, at start).
pub fn install(launch: &crabitty_core::LaunchOptions) {
    let _ = pairing_ui::install_opener(Arc::new(MacOpener {
        connector: Arc::new(Connector::lazy(launch)),
    }));
}
