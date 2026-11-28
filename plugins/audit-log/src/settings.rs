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
    /// Store command output.
    pub output_capture: bool,
    /// Output kept per command, KiB (half head, half tail).
    pub output_command_kb: u64,
    /// Space for all stored output, MiB.
    pub output_budget_mb: u64,
    /// Days stored output is kept.
    pub output_days: u64,
    /// Full-screen programs: `marker` or `keep`.
    pub output_fullscreen: String,
    /// Panes without shell integration are stored as slices.
    pub output_unmarked: bool,
    /// Encrypt stored output (keyring).
    pub output_encrypt: bool,
}

impl Settings {
    /// Whether output is to be captured: storing it is on and so is
    /// command text (metadata only stays metadata only).
    pub fn capture_wanted(&self) -> bool {
        self.output_capture && self.command_text
    }

    /// The output settings a `settings` record of version 2 carries.
    pub fn output_record(&self) -> crate::record::body2::OutputSettings {
        crate::record::body2::OutputSettings {
            capture: self.output_capture,
            command_kb: self.output_command_kb,
            budget_mb: self.output_budget_mb,
            days: self.output_days,
            fullscreen: self.output_fullscreen.clone(),
            unmarked: self.output_unmarked,
            encrypt: self.output_encrypt,
        }
    }

    /// Bytes kept from the start and from the end of a command's output.
    pub fn head_tail(&self) -> (u32, u32) {
        let half = (self.output_command_kb.clamp(16, 16_384) * 1024 / 2) as u32;
        (half, half)
    }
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
            output_capture: true,
            output_command_kb: 1024,
            output_budget_mb: 2048,
            output_days: 90,
            output_fullscreen: "marker".to_owned(),
            output_unmarked: true,
            output_encrypt: true,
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

fn boolean(text: &str) -> Option<bool> {
    match value(text)? {
        toml::Value::Boolean(b) => Some(b),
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
                "output_capture" => {
                    if let Some(b) = boolean(v) {
                        s.output_capture = b;
                    }
                }
                "output_command_kb" => {
                    if let Some(n) = int(v, 16, 16_384) {
                        s.output_command_kb = n;
                    }
                }
                "output_budget_mb" => {
                    if let Some(n) = int(v, 64, 1_048_576) {
                        s.output_budget_mb = n;
                    }
                }
                "output_days" => {
                    if let Some(n) = int(v, 1, 3650) {
                        s.output_days = n;
                    }
                }
                "output_fullscreen" => {
                    if let Some(toml::Value::String(c)) = value(v)
                        && matches!(c.as_str(), "marker" | "keep")
                    {
                        s.output_fullscreen = c;
                    }
                }
                "output_unmarked" => {
                    if let Some(b) = boolean(v) {
                        s.output_unmarked = b;
                    }
                }
                "output_encrypt" => {
                    if let Some(b) = boolean(v) {
                        s.output_encrypt = b;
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
        let s = Settings::from_pairs(&[
            p("output_capture", "false"),
            p("output_command_kb", "1"),
            p("output_budget_mb", "99999999"),
            p("output_days", "0"),
            p("output_fullscreen", "\"keep\""),
            p("output_unmarked", "false"),
            p("output_encrypt", "false"),
        ]);
        assert!(!s.output_capture && !s.output_unmarked && !s.output_encrypt);
        assert_eq!(
            (s.output_command_kb, s.output_budget_mb, s.output_days),
            (16, 1_048_576, 1)
        );
        assert_eq!(s.output_fullscreen, "keep");
        assert_eq!(s.head_tail(), (8192, 8192));
        let s = Settings::from_pairs(&[p("output_fullscreen", "\"all\"")]);
        assert_eq!(s.output_fullscreen, "marker");
        assert!(!Settings::from_pairs(&[p("log_command_text", "false")]).capture_wanted());
    }
}
