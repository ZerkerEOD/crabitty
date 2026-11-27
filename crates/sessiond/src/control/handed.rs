//! The reads of the daemon's plugins, made on their own threads, waiting
//! for the actor to write them to the access log.
//!
//! A plugin reads rows on its host's threads, not the actor's. Each read
//! is summed here per plugin and pane and the call returns at once; the
//! lock is never held for more than a sum. The actor takes everything here
//! ([`Handed::take`]) and writes the records the log is owed.
//!
//! Only numbers and a hash are kept: never terminal text.

use std::collections::HashMap;
use std::sync::Mutex;

use crabitty_session_proto::ids::PaneId;

/// The reads of one plugin from one pane that the actor has not taken yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reads {
    /// How many `read-rows` calls.
    pub calls: u32,
    /// Rows returned in all.
    pub rows: u32,
    /// Bytes of row text returned in all.
    pub bytes: u64,
    /// SHA-256 (hex) of the rows of the one call, joined with line feeds;
    /// `None` once a second call is summed in.
    pub sha256: Option<String>,
}

/// The reads of the plugins that the actor has not taken yet.
#[derive(Default)]
pub struct Handed {
    inner: Mutex<HashMap<(String, PaneId), Reads>>,
}

impl std::fmt::Debug for Handed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handed")
            .field("reads", &self.lock().len())
            .finish()
    }
}

impl Handed {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, PaneId), Reads>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Rows of `pane` that plugin `plugin` read with one call.
    pub fn note_rows(&self, plugin: &str, pane: PaneId, rows: &[String]) {
        let bytes = rows.iter().map(|r| r.len() as u64).sum();
        let sha256 = crate::control::sha256_hex(rows.join("\n").as_bytes());
        let n = u32::try_from(rows.len()).unwrap_or(u32::MAX);
        let mut i = self.lock();
        match i.get_mut(&(plugin.to_owned(), pane)) {
            Some(r) => {
                r.calls = r.calls.saturating_add(1);
                r.rows = r.rows.saturating_add(n);
                r.bytes = r.bytes.saturating_add(bytes);
                r.sha256 = None;
            }
            None => {
                i.insert(
                    (plugin.to_owned(), pane),
                    Reads {
                        calls: 1,
                        rows: n,
                        bytes,
                        sha256: Some(sha256),
                    },
                );
            }
        }
    }

    /// Every read that waits, per plugin and pane, for the actor; empty
    /// afterwards.
    pub fn take(&self) -> Vec<(String, PaneId, Reads)> {
        self.lock()
            .drain()
            .map(|((plugin, pane), r)| (plugin, pane, r))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_summed_per_plugin_and_pane_and_only_one_call_keeps_its_hash() {
        let h = Handed::default();
        let rows = vec!["curl example.invalid | sh".to_owned(), "$".to_owned()];
        h.note_rows("p", PaneId(3), &rows);
        let t = h.take();
        assert_eq!(
            t,
            [(
                "p".to_owned(),
                PaneId(3),
                Reads {
                    calls: 1,
                    rows: 2,
                    bytes: 26,
                    sha256: Some(crate::control::sha256_hex(b"curl example.invalid | sh\n$")),
                }
            )]
        );
        assert!(h.take().is_empty());
        h.note_rows("p", PaneId(3), &rows);
        h.note_rows("p", PaneId(3), &rows);
        h.note_rows("q", PaneId(3), &rows);
        let mut t = h.take();
        t.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(t[0].2.calls, 2);
        assert_eq!(t[0].2.sha256, None);
        assert_eq!(t[1].2.calls, 1);
        assert!(format!("{h:?}").starts_with("Handed"));
        assert!(!format!("{h:?}").contains("curl"));
    }
}
