//! The session picker's entries for paired daemons
//! (`docs/specs/supporter-services.md` 6.5, 7.7, 15 "Connect"; WP-GUI6):
//! the known daemons of this desktop's local daemon (`daemons.json`, 7.3
//! step 5, read by the GUI executable) listed with their paths (direct,
//! hosted), and the "daemon key changed" failure, which shows the old and
//! new fingerprints and offers only "pair again" (never an automatic
//! acceptance of the new key, 7.7).
//!
//! Plain data and pure functions: the GUI executable reads the file and
//! dials (`Dial` through the local daemon, 6.5); this module decides what
//! the picker lists and what a failure shows.

/// A daemon key id.
pub type KeyId = [u8; 16];

/// How the local daemon reaches a paired daemon (6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Via {
    /// Direct TLS to one of its endpoints (a VPN or LAN address).
    Direct,
    /// Through the hosted channel (the broker).
    Hosted,
}

impl Via {
    /// What the picker shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Hosted => "hosted channel",
        }
    }
}

/// A known daemon as the picker needs it (from `daemons.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownDaemon {
    /// Its key id.
    pub key_id: KeyId,
    /// Its name (untrusted).
    pub name: String,
    /// Direct endpoints (at most 4).
    pub endpoints: Vec<String>,
    /// A broker route is known.
    pub hosted: bool,
    /// This device's role there, as the file names it.
    pub role: String,
}

/// One picker row: a daemon and a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The daemon.
    pub key_id: KeyId,
    /// The path.
    pub via: Via,
    /// Title (the daemon's name, sanitised).
    pub title: String,
    /// Detail (path, first endpoint, role).
    pub detail: String,
}

/// The longest name the picker shows.
const NAME_MAX: usize = 64;
/// Daemons the picker lists (the file holds at most 256).
pub const MAX_DAEMONS: usize = 256;

fn clean(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// The picker rows for `daemons`: one per daemon and path (direct first),
/// sorted by name; a daemon with neither path is left out.
#[must_use]
pub fn entries(daemons: &[KnownDaemon]) -> Vec<Entry> {
    let mut out = Vec::new();
    for d in daemons.iter().take(MAX_DAEMONS) {
        let mut name = clean(&d.name, NAME_MAX);
        if name.trim().is_empty() {
            name = "unnamed host".to_owned();
        }
        let role = clean(&d.role, 16);
        if let Some(e) = d.endpoints.first() {
            out.push(Entry {
                key_id: d.key_id,
                via: Via::Direct,
                title: name.clone(),
                detail: format!(
                    "{} \u{b7} {} \u{b7} {role}",
                    Via::Direct.label(),
                    clean(e, 255)
                ),
            });
        }
        if d.hosted {
            out.push(Entry {
                key_id: d.key_id,
                via: Via::Hosted,
                title: name,
                detail: format!("{} \u{b7} {role}", Via::Hosted.label()),
            });
        }
    }
    out.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then(a.key_id.cmp(&b.key_id))
            .then(a.via.cmp(&b.via))
    });
    out
}

/// Why connecting to a paired daemon failed, as the picker shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    /// The daemon presented another key than the one pinned (7.7): show
    /// both fingerprints; the only action is to pair again.
    KeyChanged {
        /// The daemon's name.
        name: String,
        /// The pinned key's fingerprint.
        old: String,
        /// The presented key's fingerprint, when the failure names it.
        new: Option<String>,
    },
    /// Anything else (unreachable, refused, timed out): the text.
    Other(String),
}

/// Classifies a dial failure's text for `daemon` (whose pinned key has
/// fingerprint `old`): the local daemon reports a pinned-key mismatch as
/// "daemon key changed" (7.7, 6.5) and the client as "another daemon key";
/// `presented` is the new key's fingerprint when the caller knows it.
#[must_use]
pub fn classify(
    daemon: &KnownDaemon,
    old: &str,
    presented: Option<&str>,
    text: &str,
) -> ConnectFailure {
    let t = text.to_ascii_lowercase();
    if t.contains("key changed") || t.contains("another daemon key") {
        ConnectFailure::KeyChanged {
            name: clean(&daemon.name, NAME_MAX),
            old: clean(old, 64),
            new: presented.map(|p| clean(p, 64)),
        }
    } else {
        ConnectFailure::Other(clean(text, 512))
    }
}

/// What the failure shows: a heading, lines of text and the one action's
/// label (`None`: only "close").
#[must_use]
pub fn failure_view(f: &ConnectFailure) -> (String, Vec<String>, Option<&'static str>) {
    match f {
        ConnectFailure::KeyChanged { name, old, new } => (
            format!("The key of {name} changed"),
            vec![
                "The host presented a key this computer was not told about. It may have been \
                 reinstalled, or someone may be between this computer and the host. The \
                 connection was closed; nothing was sent."
                    .to_owned(),
                format!("Known key: {old}"),
                format!(
                    "Presented key: {}",
                    new.as_deref().unwrap_or("not reported")
                ),
                "Check the host's fingerprint on the host itself, then pair again.".to_owned(),
            ],
            Some("Pair again\u{2026}"),
        ),
        ConnectFailure::Other(t) => ("Could not connect".to_owned(), vec![t.clone()], None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(id: u8, name: &str, endpoints: &[&str], hosted: bool) -> KnownDaemon {
        KnownDaemon {
            key_id: [id; 16],
            name: name.into(),
            endpoints: endpoints.iter().map(|e| (*e).to_owned()).collect(),
            hosted,
            role: "read-write".into(),
        }
    }

    #[test]
    fn entries_per_path_sorted_by_name() {
        let e = entries(&[
            d(1, "zeta", &["192.0.2.1:7000"], true),
            d(2, "Alpha\u{1b}]0;x\u{7}", &[], true),
            d(3, "nowhere", &[], false),
        ]);
        let got: Vec<_> = e.iter().map(|e| (e.title.as_str(), e.via)).collect();
        assert_eq!(
            got,
            vec![
                ("Alpha]0;x", Via::Hosted),
                ("zeta", Via::Direct),
                ("zeta", Via::Hosted)
            ]
        );
        assert_eq!(
            e[1].detail,
            "direct \u{b7} 192.0.2.1:7000 \u{b7} read-write"
        );
    }

    #[test]
    fn key_changed_offers_only_pair_again() {
        let daemon = d(1, "server", &["192.0.2.1:7000"], false);
        let f = classify(
            &daemon,
            "SHA256:old",
            None,
            "dial failed (Failed): daemon key changed",
        );
        let (title, lines, action) = failure_view(&f);
        assert_eq!(title, "The key of server changed");
        assert!(lines.contains(&"Known key: SHA256:old".to_owned()));
        assert!(lines.contains(&"Presented key: not reported".to_owned()));
        assert_eq!(action, Some("Pair again\u{2026}"));
        let f = classify(
            &daemon,
            "SHA256:old",
            Some("SHA256:new"),
            "the local daemon reached another daemon key",
        );
        assert!(
            failure_view(&f)
                .1
                .contains(&"Presented key: SHA256:new".to_owned())
        );
        let f = classify(&daemon, "x", None, "connection refused");
        assert_eq!(failure_view(&f).2, None);
    }
}
