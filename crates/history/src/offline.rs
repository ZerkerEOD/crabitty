//! This computer's audit logs read from their folders by a process that
//! is not their writer: the window's log (`<data>/plugins/<id>/data`) and
//! the session daemon's while it does not run (`…/data@sessiond`).
//!
//! A reader here never writes into a log's folder: it never takes the
//! folder's lock, never creates, cuts or rebuilds its index
//! ([`Reader::spawn_read_only`]); the reading side's own files (key pins,
//! machine names) go to a folder of this process ([`crate::pins`]).
//!
//! The output key is read from the keyring only when stored output is
//! asked for, from the instance's own keychain service (the window's and
//! the daemon's differ), with [`okey::load`]: never made, never written.
//! When it cannot be read the commands are shown without their output and
//! [`NOTE_KEYRING`] says why.
//!
//! Details are checked against the key the chain names in its newest
//! segment's header ([`chain_key`]); the keychain's anchor is not read.

use std::io::{BufRead as _, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_keychain::Keychain;
use crabitty_plugin_audit_log::folder;
use crabitty_plugin_audit_log::keys::KeyStore;
use crabitty_plugin_audit_log::log::SegmentName;
use crabitty_plugin_audit_log::okey::{self, OutputKey};
use crabitty_plugin_audit_log::outread::OutReader;
use crabitty_plugin_audit_log::proto::ServeInfo;
use crabitty_plugin_audit_log::reader::Reader;
use crabitty_plugin_audit_log::record;
use crabitty_plugin_audit_log::remote::PLUGIN_ID;

/// The sentence when stored output is asked for and the keyring could not
/// be opened.
pub const NOTE_KEYRING: &str = "Stored output of this log is encrypted and the keyring could not be opened; the commands are shown without it.";

/// What the daemon's instance adds to its data folder's name and to its
/// keychain service (the plugin host's suffix).
pub const DAEMON_SUFFIX: &str = "@sessiond";

/// Segments looked at, newest first, for the chain's key.
const KEY_SEGMENTS: usize = 8;
/// Bytes of a segment's first line read at most.
const FIRST_LINE: u64 = 64 << 10;

/// Which instance of the audit log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instance {
    /// The terminal window's.
    Window,
    /// The session daemon's.
    Daemon,
}

impl Instance {
    /// Its data folder under the application's data folder (the folder
    /// that holds `plugins/`).
    pub fn folder(self, data_root: &Path) -> PathBuf {
        let d = data_root.join("plugins").join(PLUGIN_ID);
        match self {
            Self::Window => d.join("data"),
            Self::Daemon => d.join(format!("data{DAEMON_SUFFIX}")),
        }
    }

    /// Its keychain service (`<app id>.plugin.<id>`, the daemon's with
    /// [`DAEMON_SUFFIX`]).
    pub fn service(self) -> String {
        let s = format!("{}.plugin.{PLUGIN_ID}", crabitty_brand::APP_ID);
        match self {
            Self::Window => s,
            Self::Daemon => format!("{s}{DAEMON_SUFFIX}"),
        }
    }
}

/// The plugin tool beside this executable (it serves the keyring to a
/// program that links no keyring client).
fn tool_beside() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)))
        .filter(|p| p.is_file())
}

/// The keychain the window's instance keeps its secrets in, as this
/// process reaches it: the plugin tool's helper on Unix (the Secret
/// Service on Linux, the login keychain on macOS), Credential Manager on
/// Windows. Nothing is asked of it until a key is read.
pub fn window_keychain() -> Box<dyn Keychain> {
    #[cfg(unix)]
    {
        match tool_beside() {
            Some(t) => Box::new(
                crabitty_keychain::HeadlessChain::empty()
                    .with_tool(crabitty_keychain::tool::ToolStore::new(&t)),
            ),
            None => Box::new(crabitty_keychain::Unavailable(
                "the secret helper is not installed beside this program".into(),
            )),
        }
    }
    #[cfg(not(unix))]
    {
        crabitty_keychain::platform()
    }
}

/// The keychain the session daemon's instance keeps its secrets in: the
/// daemon's own chain for its state folder `state` (as the daemon opens
/// it). Nothing is asked of it until a key is read.
pub fn daemon_keychain(state: &Path) -> Box<dyn Keychain> {
    crabitty_keychain::headless_chain(state, tool_beside().as_deref())
}

/// A keychain service as the audit log's key store, for reading only:
/// a write is refused.
struct ReadOnlyStore<'a> {
    kc: &'a dyn Keychain,
    service: &'a str,
    failed: Option<String>,
}

impl KeyStore for ReadOnlyStore<'_> {
    fn get(&mut self, name: &str) -> Result<Option<String>, String> {
        self.kc.get(self.service, name).map_err(|e| {
            let m = e.to_string();
            self.failed = Some(m.clone());
            m
        })
    }
    fn set(&mut self, _: &str, _: &str) -> Result<(), String> {
        Err("a reader writes nothing to the keyring".into())
    }
}

/// What reading the output key gave.
#[derive(Clone, Debug)]
pub enum KeyRead {
    /// The key.
    Key(OutputKey),
    /// The keyring holds none (the output is stored unsealed, or none is).
    NoKey,
    /// The keyring could not be opened: why.
    Unreadable(String),
}

impl KeyRead {
    /// The key, if read.
    pub fn key(&self) -> Option<&OutputKey> {
        match self {
            Self::Key(k) => Some(k),
            _ => None,
        }
    }
}

/// Reads the output key of `service` from `kc` ([`okey::load`]: never
/// made, never written).
pub fn read_output_key(kc: &dyn Keychain, service: &str) -> KeyRead {
    let mut s = ReadOnlyStore {
        kc,
        service,
        failed: None,
    };
    match okey::load(&mut s) {
        Some(k) => KeyRead::Key(k),
        None => match s.failed {
            Some(why) => KeyRead::Unreadable(why),
            None => KeyRead::NoKey,
        },
    }
}

/// The audit key (hex) the main chain of `data` names in the header of
/// its newest segment that has one; `None` when there is none (an
/// unsigned log, or no log).
pub fn chain_key(data: &Path) -> Option<String> {
    let dir = data.join(folder::V2_CHAIN);
    let mut segs: Vec<SegmentName> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().and_then(SegmentName::parse))
        .collect();
    segs.sort();
    for s in segs.iter().rev().take(KEY_SEGMENTS) {
        let Ok(f) = std::fs::File::open(dir.join(s.file())) else {
            continue;
        };
        let mut line = Vec::new();
        if std::io::BufReader::new(f.take(FIRST_LINE))
            .read_until(b'\n', &mut line)
            .is_err()
        {
            continue;
        }
        while line.last() == Some(&b'\n') {
            line.pop();
        }
        let Ok(r) = record::parse_line(&line) else {
            continue;
        };
        if r.kind == "segment"
            && let Some(k) = r.str("key")
            && crabitty_plugin_audit_log::chain::unhex::<32>(k).is_some()
        {
            return Some(k.to_owned());
        }
    }
    None
}

/// Whether `data` holds a log (a chain folder).
pub fn has_log(data: &Path) -> bool {
    folder::chains(data).is_ok_and(|c| !c.is_empty())
}

/// One log read from its folder by this process.
#[derive(Debug)]
pub struct OfflineLog {
    /// Its folder.
    pub data: PathBuf,
    /// The reader thread (writes nothing).
    pub reader: Arc<Reader>,
    /// The key its chain names ([`chain_key`]).
    pub key_hex: Option<String>,
    /// Its stored-output reader.
    pub out: Arc<OutReader>,
}

impl OfflineLog {
    /// Opens the log of `data` with output sealed under `key` readable;
    /// `Ok(None)` when the folder holds no log.
    ///
    /// # Errors
    /// The reader thread could not start.
    pub fn open(data: &Path, key: Option<&OutputKey>) -> std::io::Result<Option<Self>> {
        if !has_log(data) {
            return Ok(None);
        }
        let out = Arc::new(OutReader::new(data.to_path_buf()));
        out.set_key(key);
        let source: Arc<dyn crabitty_plugin_audit_log::query::OutputSource> = out.clone();
        let reader = Arc::new(Reader::spawn_read_only(data.to_path_buf(), source)?);
        Ok(Some(Self {
            data: data.to_path_buf(),
            reader,
            key_hex: chain_key(data),
            out,
        }))
    }

    /// What this log says in a `Hello` when this process serves it
    /// ([`crate::host::Offline`]).
    pub fn serve_info(&self) -> ServeInfo {
        ServeInfo {
            version: crabitty_plugin_audit_log::VERSION.to_owned(),
            machine: None,
            user: None,
            public_key: self.key_hex.clone(),
            anchor: None,
            chains: folder::chains(&self.data).unwrap_or_default(),
            running: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_keychain::KeychainError;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// A keychain in memory that counts writes, or fails every call.
    #[derive(Default)]
    struct Mem {
        map: Mutex<BTreeMap<(String, String), String>>,
        writes: Mutex<u32>,
        down: bool,
    }

    impl Keychain for Mem {
        fn get(&self, s: &str, n: &str) -> Result<Option<String>, KeychainError> {
            if self.down {
                return Err(KeychainError::Locked("test".into()));
            }
            Ok(self
                .map
                .lock()
                .unwrap()
                .get(&(s.to_owned(), n.to_owned()))
                .cloned())
        }
        fn set(&self, _: &str, _: &str, _: &str) -> Result<(), KeychainError> {
            *self.writes.lock().unwrap() += 1;
            Ok(())
        }
        fn delete(&self, _: &str, _: &str) -> Result<(), KeychainError> {
            *self.writes.lock().unwrap() += 1;
            Ok(())
        }
        fn purge(&self, _: &str) -> Result<usize, KeychainError> {
            *self.writes.lock().unwrap() += 1;
            Ok(0)
        }
    }

    #[test]
    fn the_output_key_is_read_from_its_own_service_and_never_made() {
        // Broken, this would show a key made when the keyring holds none
        // (a write), the window's key used for the daemon's log, or a
        // locked keyring taken for "no key".
        let kc = Mem::default();
        let hex = "11".repeat(32);
        kc.map.lock().unwrap().insert(
            (Instance::Daemon.service(), okey::KEY_NAME.to_owned()),
            format!("chacha20poly1305:{hex}"),
        );
        assert!(matches!(
            read_output_key(&kc, &Instance::Daemon.service()),
            KeyRead::Key(_)
        ));
        assert!(matches!(
            read_output_key(&kc, &Instance::Window.service()),
            KeyRead::NoKey
        ));
        assert_eq!(*kc.writes.lock().unwrap(), 0, "nothing is ever written");
        assert_ne!(Instance::Window.service(), Instance::Daemon.service());
        assert!(Instance::Daemon.service().ends_with(DAEMON_SUFFIX));
        let down = Mem {
            down: true,
            ..Mem::default()
        };
        assert!(matches!(
            read_output_key(&down, &Instance::Window.service()),
            KeyRead::Unreadable(_)
        ));
        assert_eq!(*down.writes.lock().unwrap(), 0);
    }

    #[test]
    fn the_two_folders_are_the_plugin_hosts_own() {
        // Broken, the command would read another folder than the one the
        // window or the daemon writes.
        let root = Path::new("/r");
        assert_eq!(
            Instance::Window.folder(root),
            root.join("plugins").join(PLUGIN_ID).join("data")
        );
        assert_eq!(
            Instance::Daemon.folder(root),
            root.join("plugins")
                .join(PLUGIN_ID)
                .join(format!("data{DAEMON_SUFFIX}"))
        );
    }

    #[test]
    fn a_folder_without_a_log_is_not_opened_and_nothing_is_created() {
        // Broken, opening a missing log would create its folder (a write
        // where nothing should be written).
        let d = std::env::temp_dir().join(format!(
            "history-offline-{}-{}",
            std::process::id(),
            crabitty_plugin_audit_log::runinfo::random_id()
        ));
        assert!(OfflineLog::open(&d, None).unwrap().is_none());
        assert!(!d.exists());
        assert_eq!(chain_key(&d), None);
    }
}
