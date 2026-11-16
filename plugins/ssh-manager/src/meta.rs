//! What the user says about hosts beyond `ssh_config` (plugins spec 12.1:
//! group, tags, environment, notes, last-connected time), kept in the
//! plugin's own storage, never in `ssh_config`; plus which user files the
//! plugin already backed up.
//!
//! Format (our choice, one file `hosts.meta` in the plugin's data
//! directory): a first line `ssh-manager-meta 1`, then one record per line,
//! `<alias> TAB <key> TAB <value>` with `\\`, `\t`, `\n` escaped; backups
//! as `!backup TAB <path> TAB <store name>`. Unknown keys and malformed
//! lines are ignored (the file is ours, but read defensively).

use std::collections::BTreeMap;

/// The store file name.
pub const FILE: &str = "hosts.meta";
/// Largest metadata file read.
pub const MAX_BYTES: usize = 1 << 20;
/// Most hosts with metadata.
pub const MAX_HOSTS: usize = 10_000;
/// Longest note.
pub const MAX_NOTES: usize = 4096;
/// Most tags per host.
pub const MAX_TAGS: usize = 16;

/// Environments the spec names (owner spec 5.7).
pub const ENVIRONMENTS: &[&str] = &["prod", "stage", "lab"];

/// Metadata of one host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostMeta {
    /// A group name (empty: grouped by file).
    pub group: String,
    /// Tags.
    pub tags: Vec<String>,
    /// `prod`, `stage`, `lab` or empty.
    pub env: String,
    /// Free text.
    pub notes: String,
    /// Last connection, seconds since the epoch.
    pub last_connected: Option<u64>,
}

impl HostMeta {
    /// Whether nothing is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// All metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    /// Per alias.
    pub hosts: BTreeMap<String, HostMeta>,
    /// User files backed up before the plugin's first write: path → store
    /// name.
    pub backups: BTreeMap<String, String>,
}

fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            c if c.is_control() => {}
            c => o.push(c),
        }
    }
    o
}

fn unescape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('t') => o.push('\t'),
                Some('n') => o.push('\n'),
                Some('r') => o.push('\r'),
                Some(x) => o.push(x),
                None => {}
            }
        } else {
            o.push(c);
        }
    }
    o
}

/// Cleans a tag: trimmed, at most 32 characters, no separators.
pub fn clean_tag(t: &str) -> Option<String> {
    let t: String = t
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != ',')
        .take(32)
        .collect();
    (!t.is_empty()).then_some(t)
}

impl Meta {
    /// Parses the file; anything malformed is skipped.
    pub fn parse(bytes: &[u8]) -> Self {
        let mut m = Self::default();
        if bytes.len() > MAX_BYTES {
            return m;
        }
        let text = String::from_utf8_lossy(bytes);
        let mut lines = text.lines();
        if lines.next() != Some("ssh-manager-meta 1") {
            return m;
        }
        for line in lines {
            let mut parts = line.splitn(3, '\t');
            let (Some(a), Some(k), Some(v)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let v = unescape(v);
            if a == "!backup" {
                m.backups.insert(unescape(k), v);
                continue;
            }
            let alias = unescape(a);
            if crate::alias::validate(&alias).is_err() {
                continue;
            }
            if !m.hosts.contains_key(&alias) && m.hosts.len() >= MAX_HOSTS {
                continue;
            }
            let e = m.hosts.entry(alias).or_default();
            match k {
                "group" => e.group = v.chars().take(64).collect(),
                "tag" => {
                    if e.tags.len() < MAX_TAGS
                        && let Some(t) = clean_tag(&v)
                    {
                        e.tags.push(t);
                    }
                }
                "env" => {
                    if ENVIRONMENTS.contains(&v.as_str()) {
                        e.env = v;
                    }
                }
                "notes" => e.notes = v.chars().take(MAX_NOTES).collect(),
                "last" => e.last_connected = v.parse().ok(),
                _ => {}
            }
        }
        m.hosts.retain(|_, v| !v.is_empty());
        m
    }

    /// The file's bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut o = String::from("ssh-manager-meta 1\n");
        for (p, s) in &self.backups {
            o.push_str(&format!("!backup\t{}\t{}\n", escape(p), escape(s)));
        }
        for (alias, h) in &self.hosts {
            let a = escape(alias);
            if !h.group.is_empty() {
                o.push_str(&format!("{a}\tgroup\t{}\n", escape(&h.group)));
            }
            for t in &h.tags {
                o.push_str(&format!("{a}\ttag\t{}\n", escape(t)));
            }
            if !h.env.is_empty() {
                o.push_str(&format!("{a}\tenv\t{}\n", escape(&h.env)));
            }
            if !h.notes.is_empty() {
                o.push_str(&format!("{a}\tnotes\t{}\n", escape(&h.notes)));
            }
            if let Some(t) = h.last_connected {
                o.push_str(&format!("{a}\tlast\t{t}\n"));
            }
        }
        o.into_bytes()
    }

    /// Renames a host's metadata (after an alias change).
    pub fn rename(&mut self, from: &str, to: &str) {
        if let Some(m) = self.hosts.remove(from) {
            self.hosts.insert(to.to_owned(), m);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_resists_garbage() {
        let mut m = Meta::default();
        m.hosts.insert(
            "db".into(),
            HostMeta {
                group: "Data\tcenter".into(),
                tags: vec!["sql".into(), "eu".into()],
                env: "prod".into(),
                notes: "line 1\nline 2 \\ end".into(),
                last_connected: Some(1_700_000_000),
            },
        );
        m.backups
            .insert("~/.ssh/config".into(), "backups/1-config".into());
        let b = m.to_bytes();
        assert_eq!(Meta::parse(&b), m);
        assert_eq!(Meta::parse(b"nonsense"), Meta::default());
        let hostile =
            b"ssh-manager-meta 1\n-bad\tgroup\tx\nok\tenv\tmars\nok\tgroup\tg\n\xff\xfe\tx\n";
        let p = Meta::parse(hostile);
        assert_eq!(p.hosts.len(), 1);
        assert_eq!(p.hosts["ok"].env, "");
    }
}
