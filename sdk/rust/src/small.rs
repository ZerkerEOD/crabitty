//! The small interfaces: log, files, secrets, net, clipboard, timers,
//! palette. Each is re-exported at the crate root as its own module.

/// The plugin's own log (WIT interface `log`), shown on its details page.
/// Capability: none. At most 100 lines per second; lines over 4 KiB are
/// cut. Standard output and error also end up there.
pub mod log {
    use crate::generated::crabitty::plugin::log as wit;
    pub use crate::types::LogLevel;

    /// Writes one line.
    pub fn write(level: LogLevel, message: &str) {
        wit::write(level, message);
    }
    /// Writes at trace level.
    pub fn trace(message: &str) {
        write(LogLevel::Trace, message);
    }
    /// Writes at debug level.
    pub fn debug(message: &str) {
        write(LogLevel::Debug, message);
    }
    /// Writes at info level.
    pub fn info(message: &str) {
        write(LogLevel::Info, message);
    }
    /// Writes at warn level.
    pub fn warn(message: &str) {
        write(LogLevel::Warn, message);
    }
    /// Writes at error level.
    pub fn error(message: &str) {
        write(LogLevel::Error, message);
    }
}

/// Files the user chose with [`crate::ui::choose_file`] (WIT interface
/// `files`). A handle is valid for this session and plugin only.
/// Capability: `ui.file-dialog`.
pub mod files {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::files as wit;

    /// Reads the whole file (at most 64 MiB).
    pub fn read(handle: u64) -> Result<Vec<u8>> {
        r(wit::read(handle))
    }
    /// Replaces the file atomically.
    pub fn write(handle: u64, contents: impl AsRef<[u8]>) -> Result<()> {
        r(wit::write(handle, contents.as_ref()))
    }
}

/// Secrets in the OS keychain, scoped to this plugin (WIT interface
/// `secrets`). Capability: `secrets`. Names 1 to 128 bytes, values at most
/// 8 KiB. Never keep secrets in [`crate::storage`].
pub mod secrets {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::secrets as wit;

    /// A secret, if it exists.
    pub fn get(name: &str) -> Result<Option<String>> {
        r(wit::get(name))
    }
    /// Stores a secret.
    pub fn set(name: &str, value: &str) -> Result<()> {
        r(wit::set(name, value))
    }
    /// Removes a secret.
    pub fn delete(name: &str) -> Result<()> {
        r(wit::delete(name))
    }
}

/// Host-mediated HTTPS (WIT interface `net`, spec 6.9). Off unless the
/// manifest declares `net:<pattern>` and the user granted it. Components
/// never get sockets.
pub mod net {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::net as wit;
    use crate::types::KeyValue;

    pub use wit::{Request, Response};

    /// A request builder.
    #[derive(Clone, Debug)]
    #[must_use = "call .send()"]
    pub struct Fetch(Request);

    impl Fetch {
        /// A request with a method and an `https://` URL.
        pub fn new(method: &str, url: impl Into<String>) -> Self {
            Self(Request {
                method: method.into(),
                url: url.into(),
                headers: Vec::new(),
                body: Vec::new(),
                timeout_ms: None,
            })
        }
        /// A GET request.
        pub fn get(url: impl Into<String>) -> Self {
            Self::new("GET", url)
        }
        /// A POST request with a body.
        pub fn post(url: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
            let mut f = Self::new("POST", url);
            f.0.body = body.into();
            f
        }
        /// Adds a header.
        pub fn header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
            self.0.headers.push(KeyValue {
                key: key.into(),
                value: value.into(),
            });
            self
        }
        /// A timeout (at most 60 000 ms; the host's default is 15 000).
        pub fn timeout_ms(mut self, ms: u32) -> Self {
            self.0.timeout_ms = Some(ms);
            self
        }
        /// Performs it on the plugin's worker (the UI never waits).
        /// Capability: `net:<pattern>` matching the URL.
        pub fn send(&self) -> Result<Response> {
            r(wit::fetch(&self.0))
        }
    }

    impl Response {
        /// The first header named `name` (ASCII case-insensitive).
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|h| h.key.eq_ignore_ascii_case(name))
                .map(|h| h.value.as_str())
        }
    }
}

/// The clipboard (WIT interface `clipboard`).
pub mod clipboard {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::clipboard as wit;

    /// Puts text on the clipboard (at most 1 MiB).
    /// Capability: `clipboard.write`.
    pub fn write_text(text: &str) -> Result<()> {
        r(wit::write_text(text))
    }
    /// Reads the clipboard. Capability: `clipboard.read` (asked at first use
    /// in each session; `cancelled` when the user declines).
    pub fn read_text() -> Result<String> {
        r(wit::read_text())
    }
}

/// Host-driven timers (WIT interface `timers`): a timer fires
/// [`crate::Plugin::on_timer`]. Plugins never start threads. Capability:
/// none; at most 16 timers, at least 100 ms.
pub mod timers {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::timers as wit;

    /// A one-shot timer.
    pub fn after(delay_ms: u32) -> Result<u64> {
        r(wit::start(delay_ms, false))
    }
    /// A repeating timer.
    pub fn every(delay_ms: u32) -> Result<u64> {
        r(wit::start(delay_ms, true))
    }
    /// Stops a timer.
    pub fn cancel(id: u64) {
        wit::cancel(id);
    }
}

/// Dynamic palette entries (WIT interface `palette`). Capability: none.
pub mod palette {
    use crate::error::{Result, r};
    use crate::generated::crabitty::plugin::palette as wit;

    pub use wit::Entry;

    /// An entry running one of this plugin's actions with an argument.
    pub fn entry(action: &str, argument: Option<&str>, title: &str) -> Entry {
        Entry {
            action: action.into(),
            argument: argument.map(Into::into),
            title: title.into(),
            keywords: String::new(),
        }
    }

    /// Replaces this plugin's dynamic entries (at most 1000); cached for
    /// later sessions.
    pub fn set(entries: &[Entry]) -> Result<()> {
        r(wit::set_entries(entries))
    }
}
