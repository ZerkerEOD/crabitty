//! The plugin's settings (manifest `[[settings]]`; values arrive from
//! `settings.get-all` as TOML text of the declared type, plugins spec 9.3).

use crate::log::RETENTION_DAYS;

/// Effective settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Log command text (else metadata only).
    pub command_text: bool,
    /// Days to keep segments.
    pub retention_days: u64,
    /// User redaction patterns.
    pub redact_patterns: Vec<String>,
    /// Profiles whose panes are recorded from their first output.
    pub recording_profiles: Vec<String>,
    /// Size limit of one recording, MiB.
    pub recording_max_mb: u64,
    /// Segment size, MiB.
    pub segment_max_mb: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            command_text: true,
            retention_days: RETENTION_DAYS,
            redact_patterns: Vec::new(),
            recording_profiles: Vec::new(),
            recording_max_mb: 64,
            segment_max_mb: 8,
        }
    }
}

fn value(text: &str) -> Option<toml::Value> {
    let t: toml::Table = toml::from_str(&format!("v = {text}")).ok()?;
    t.get("v").cloned()
}

fn int(text: &str, min: i64, max: i64) -> Option<u64> {
    match value(text)? {
        toml::Value::Integer(i) => Some(i.clamp(min, max) as u64),
        _ => None,
    }
}

fn strings(text: &str) -> Option<Vec<String>> {
    match value(text)? {
        toml::Value::Array(a) => Some(
            a.into_iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .take(256)
                .collect(),
        ),
        _ => None,
    }
}

impl Settings {
    /// From `settings.get-all`'s key-values; unknown keys and values that
    /// do not parse keep the default (the host already checked them
    /// against the manifest).
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut s = Self::default();
        for (k, v) in pairs {
            match k.as_str() {
                "log_command_text" => {
                    if let Some(toml::Value::Boolean(b)) = value(v) {
                        s.command_text = b;
                    }
                }
                "retention_days" => {
                    if let Some(n) = int(v, 1, 3650) {
                        s.retention_days = n;
                    }
                }
                "redact_patterns" => {
                    if let Some(l) = strings(v) {
                        s.redact_patterns = l;
                    }
                }
                "recording_profiles" => {
                    if let Some(l) = strings(v) {
                        s.recording_profiles = l;
                    }
                }
                "recording_max_mb" => {
                    if let Some(n) = int(v, 1, 1024) {
                        s.recording_max_mb = n;
                    }
                }
                "segment_max_mb" => {
                    if let Some(n) = int(v, 1, 64) {
                        s.segment_max_mb = n;
                    }
                }
                _ => {}
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toml_values() {
        let p = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        let s = Settings::from_pairs(&[
            p("log_command_text", "false"),
            p("retention_days", "99999"),
            p("redact_patterns", r#"["a", 'b']"#),
            p("recording_profiles", "[\"prod\"]"),
            p("recording_max_mb", "nonsense"),
            p("other", "1"),
        ]);
        assert!(!s.command_text);
        assert_eq!(s.retention_days, 3650);
        assert_eq!(s.redact_patterns, vec!["a", "b"]);
        assert_eq!(s.recording_profiles, vec!["prod"]);
        assert_eq!(s.recording_max_mb, 64);
        assert_eq!(Settings::from_pairs(&[]), Settings::default());
    }
}
