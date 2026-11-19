//! What the service agent keeps (supporter-services spec 4.1, 9.5, 17):
//! - `<state>/sessiond/services.json`: the base URL (never a credential)
//!   of each service set with `ServiceSet`, strict JSON, 0600, read without
//!   following links and only when ours and private; a planted, linked,
//!   loose or damaged file is refused and never repaired (threat model
//!   checklist 28): the agent then takes the configuration's URLs only and
//!   refuses `ServiceSet`;
//! - key store `<APP_ID>.services`, name `<service>`: the credential (the
//!   URL's userinfo only, 4.1);
//! - key store `<APP_ID>.grants`, name `<service>-<subject key id>`: grants
//!   (4.1; useless without the subject key, kept out of files and logs
//!   anyway).
//!
//! A credential is used only with the URL it was set with: the agent sends
//! it to the base URL recorded here, never to a URL that came from the
//! configuration alone (a synced or edited `config.toml` cannot redirect
//! it, 9.1).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crabitty_crypto::KeyId;
use crabitty_grant::{Service, ServiceUrl};
use serde::{Deserialize, Serialize};

/// The state file in `<state>/sessiond` (17).
pub const SERVICES_FILE: &str = "services.json";
/// The largest `services.json` read back (three URLs of at most 2 KiB).
pub const SERVICES_FILE_MAX: usize = 16 << 10;

/// The key-store service of credentials (4.1).
#[must_use]
pub fn credential_service() -> String {
    format!("{}.services", crabitty_brand::APP_ID)
}

/// The key-store service of grants (4.1).
#[must_use]
pub fn grant_service() -> String {
    format!("{}.grants", crabitty_brand::APP_ID)
}

/// The key-store name of a grant for `svc` and `sub` (4.1).
#[must_use]
pub fn grant_name(svc: Service, sub: &KeyId) -> String {
    format!("{}-{}", svc.as_str(), sub.hex())
}

/// `services.json` (format version 1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicesFile {
    /// Format version (1).
    pub v: u32,
    /// Base URLs by service name (`relay`, `sync`, `tunnel`), without
    /// credential.
    #[serde(deserialize_with = "unique_map")]
    pub urls: BTreeMap<String, String>,
}

/// A JSON object of strings whose member names appear once (strict JSON:
/// serde would keep the last of two).
fn unique_map<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = BTreeMap<String, String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object of strings")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut m: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((k, v)) = m.next_entry::<String, String>()? {
                if out.insert(k, v).is_some() {
                    return Err(serde::de::Error::custom("a repeated member"));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(V)
}

impl ServicesFile {
    /// The base URL of `svc`, if one was set.
    #[must_use]
    pub fn url(&self, svc: Service) -> Option<&str> {
        self.urls.get(svc.as_str()).map(String::as_str)
    }

    /// Parses the file's bytes as untrusted: version 1, known service
    /// names, every URL a service URL of its kind without a credential.
    ///
    /// # Errors
    /// Anything else.
    pub fn parse(b: &[u8]) -> Result<Self, String> {
        if !crabitty_relay_client::answers::json_shape_ok(b, 2) {
            return Err("not strict JSON".into());
        }
        let f: Self = serde_json::from_slice(b).map_err(|_| "malformed".to_owned())?;
        if f.v != 1 {
            return Err(format!("format version {} is not 1", f.v));
        }
        for (name, url) in &f.urls {
            let svc = Service::parse(name).ok_or("an unknown service name")?;
            let u = ServiceUrl::parse_with(url, svc, true).map_err(|_| "a malformed URL")?;
            if u.credential().is_some() {
                return Err("a URL with a credential".into());
            }
        }
        Ok(f)
    }
}

/// `services.json` on disk.
#[derive(Debug)]
pub struct FileStore {
    dir: PathBuf,
}

impl FileStore {
    /// The store in `<state>/sessiond`.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// Reads the file (absent: empty).
    ///
    /// # Errors
    /// The file is unsafe (a link, another owner, loose permissions), too
    /// large or malformed; it is left as it is.
    pub fn load(&self) -> Result<ServicesFile, String> {
        let path = self.dir.join(SERVICES_FILE);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ServicesFile {
                v: 1,
                urls: BTreeMap::new(),
            }),
            _ => {
                let b = crate::persist::read_private(&path, SERVICES_FILE_MAX)
                    .map_err(|e| format!("{SERVICES_FILE}: {e}"))?;
                ServicesFile::parse(&b).map_err(|e| format!("{SERVICES_FILE}: {e}"))
            }
        }
    }

    /// Writes the file atomically with mode 0600.
    ///
    /// # Errors
    /// The directory or the write failed.
    pub fn save(&self, f: &ServicesFile) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(f).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        crate::persist::write_atomic(&self.dir, SERVICES_FILE, &bytes).map_err(|e| e.to_string())
    }
}

/// Fuzz body (supporter-services 23.4; J4): `services.json` as untrusted
/// bytes. What [`ServicesFile::parse`] accepts names known services with
/// credential-free URLs and survives its own serialisation unchanged.
/// Never panics.
#[doc(hidden)]
pub fn fuzz_services_json(data: &[u8]) {
    if data.len() > SERVICES_FILE_MAX {
        return;
    }
    let Ok(f) = ServicesFile::parse(data) else {
        return;
    };
    assert_eq!(f.v, 1);
    for (name, url) in &f.urls {
        let svc = Service::parse(name).expect("a known service");
        let u = ServiceUrl::parse_with(url, svc, true).expect("a service URL");
        assert!(u.credential().is_none());
    }
    let again = serde_json::to_vec(&f).expect("serialises");
    assert_eq!(ServicesFile::parse(&again).as_ref(), Ok(&f));
}
