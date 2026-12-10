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
//!
//! Marks (plugins spec 12.1.1): per host `search TAB 1` (in the history
//! search) and `marks TAB auto|on|off|auto-off|powershell` (command marks
//! when connecting); per group the lines `!group TAB <name> TAB search` and
//! `!group TAB <name> TAB marks`. A build that predates them still reads
//! the file: its parser ignores unknown keys, and a `!group` line fails
//! its alias rule (`!` is no alias character) and is skipped. It drops
//! them when it saves the file again.

use std::collections::BTreeMap;

use crabitty_plugin_rpc::hosts::SshMarks;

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
/// Longest group name, characters.
pub const MAX_GROUP: usize = 64;
/// Most groups with a mark.
pub const MAX_GROUPS: usize = 1000;

/// Environments the spec names (owner spec 5.7).
pub const ENVIRONMENTS: &[&str] = &["prod", "stage", "lab"];

/// A host's own command-marks setting (`marks` key). Absent means "as
/// its group says", which is off unless the group's mark is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkMode {
    /// `auto`: as the group says.
    Auto,
    /// `on`: always sent.
    On,
    /// `off`: never sent.
    Off,
    /// `auto-off`: they did not work once, so they are no longer sent.
    AutoOff,
    /// `powershell`: the Windows server form.
    PowerShell,
}

impl MarkMode {
    /// The value in the file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
            Self::AutoOff => "auto-off",
            Self::PowerShell => "powershell",
        }
    }

    /// From the value in the file.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "auto" => Self::Auto,
            "on" => Self::On,
            "off" => Self::Off,
            "auto-off" => Self::AutoOff,
            "powershell" => Self::PowerShell,
            _ => return None,
        })
    }
}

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
    /// Included in the history search on its own (`search 1`).
    pub search: bool,
    /// Its own command-marks setting; `None`: as its group says.
    pub marks: Option<MarkMode>,
}

impl HostMeta {
    /// Whether nothing is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The marks of a group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupMarks {
    /// Every host of the group is in the history search.
    pub search: bool,
    /// Command marks are sent to every host of the group.
    pub marks: bool,
}

/// Which mark of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMark {
    /// In the history search.
    Search,
    /// Command marks.
    Marks,
}

/// All metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    /// Per alias.
    pub hosts: BTreeMap<String, HostMeta>,
    /// User files backed up before the plugin's first write: path → store
    /// name.
    pub backups: BTreeMap<String, String>,
    /// Groups with a mark, by name (cleaned with [`clean_group`]).
    pub groups: BTreeMap<String, GroupMarks>,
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

/// Cleans a group name as a mark refers to it: trimmed, no control
/// characters, at most [`MAX_GROUP`] characters; `None` when empty.
pub fn clean_group(g: &str) -> Option<String> {
    let g: String = g
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_GROUP)
        .collect();
    let g = g.trim().to_owned();
    (!g.is_empty()).then_some(g)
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
            if a == "!group" {
                if let Some(name) = clean_group(&unescape(k))
                    && (m.groups.contains_key(&name) || m.groups.len() < MAX_GROUPS)
                {
                    let g = m.groups.entry(name).or_default();
                    match v.as_str() {
                        "search" => g.search = true,
                        "marks" => g.marks = true,
                        _ => {}
                    }
                }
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
                "search" => e.search = v == "1",
                "marks" => {
                    if let Some(x) = MarkMode::parse(&v) {
                        e.marks = Some(x);
                    }
                }
                _ => {}
            }
        }
        m.hosts.retain(|_, v| !v.is_empty());
        m.groups.retain(|_, g| g.search || g.marks);
        m
    }

    /// The file's bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut o = String::from("ssh-manager-meta 1\n");
        for (p, s) in &self.backups {
            o.push_str(&format!("!backup\t{}\t{}\n", escape(p), escape(s)));
        }
        for (name, g) in &self.groups {
            let n = escape(name);
            if g.search {
                o.push_str(&format!("!group\t{n}\tsearch\n"));
            }
            if g.marks {
                o.push_str(&format!("!group\t{n}\tmarks\n"));
            }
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
            if h.search {
                o.push_str(&format!("{a}\tsearch\t1\n"));
            }
            if let Some(x) = h.marks {
                o.push_str(&format!("{a}\tmarks\t{}\n", x.as_str()));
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

    /// The marks of the group `alias` belongs to (none without a group).
    pub fn group_of(&self, alias: &str) -> GroupMarks {
        self.hosts
            .get(alias)
            .and_then(|h| clean_group(&h.group))
            .and_then(|g| self.groups.get(&g).copied())
            .unwrap_or_default()
    }

    /// The marks of group `name`.
    pub fn group(&self, name: &str) -> GroupMarks {
        clean_group(name)
            .and_then(|g| self.groups.get(&g).copied())
            .unwrap_or_default()
    }

    /// Sets or clears one mark of group `name`; `false` when the name is
    /// empty or the group table is full.
    pub fn set_group(&mut self, name: &str, which: GroupMark, on: bool) -> bool {
        let Some(name) = clean_group(name) else {
            return false;
        };
        if on && !self.groups.contains_key(&name) && self.groups.len() >= MAX_GROUPS {
            return false;
        }
        let g = self.groups.entry(name.clone()).or_default();
        match which {
            GroupMark::Search => g.search = on,
            GroupMark::Marks => g.marks = on,
        }
        if !g.search && !g.marks {
            self.groups.remove(&name);
        }
        true
    }

    /// Whether `alias` is in the history search: its own mark or its
    /// group's.
    pub fn in_search(&self, alias: &str) -> bool {
        self.hosts.get(alias).is_some_and(|h| h.search) || self.group_of(alias).search
    }

    /// What a connection to `alias` sends: its own `marks` when set (`on`
    /// sends, `off` and `auto-off` do not, `powershell` sends the Windows
    /// form, `auto` is as its group says), otherwise as its group says,
    /// otherwise nothing. Off unless the person switched it on.
    pub fn marks_for(&self, alias: &str) -> SshMarks {
        match self.hosts.get(alias).and_then(|h| h.marks) {
            Some(MarkMode::On) => SshMarks::Posix,
            Some(MarkMode::PowerShell) => SshMarks::PowerShell,
            Some(MarkMode::Off | MarkMode::AutoOff) => SshMarks::Plain,
            Some(MarkMode::Auto) | None => {
                if self.group_of(alias).marks {
                    SshMarks::Posix
                } else {
                    SshMarks::Plain
                }
            }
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
                ..HostMeta::default()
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

    /// A file with every new key and line, as the tests below use it.
    fn marked() -> Meta {
        let mut m = Meta::default();
        for (alias, search, marks, group) in [
            ("a", true, None, ""),
            ("b", false, Some(MarkMode::Auto), "Client\tA"),
            ("c", false, Some(MarkMode::On), "Client\tA"),
            ("d", false, Some(MarkMode::Off), "Client\tA"),
            ("e", false, Some(MarkMode::AutoOff), "Client\tA"),
            ("f", true, Some(MarkMode::PowerShell), ""),
            ("g", false, None, "Lab, west"),
            ("h", false, None, "Client\tA"),
        ] {
            m.hosts.insert(
                alias.into(),
                HostMeta {
                    group: group.into(),
                    search,
                    marks,
                    tags: vec!["t".into()],
                    ..HostMeta::default()
                },
            );
        }
        assert!(m.set_group("Client\tA", GroupMark::Marks, true));
        assert!(m.set_group("Lab, west", GroupMark::Search, true));
        assert!(m.set_group("Both", GroupMark::Search, true));
        assert!(m.set_group("Both", GroupMark::Marks, true));
        m
    }

    /// Broken, this shows a new key or `!group` line lost or changed when
    /// the file is written and read back.
    #[test]
    fn every_new_key_and_group_line_round_trips() {
        let m = marked();
        let b = m.to_bytes();
        let text = String::from_utf8(b.clone()).unwrap();
        // The group's tab is dropped by the cleaning, its comma kept.
        assert!(text.contains("!group\tClientA\tmarks\n"), "{text}");
        assert!(text.contains("!group\tLab, west\tsearch\n"), "{text}");
        assert!(text.contains("!group\tBoth\tsearch\n!group\tBoth\tmarks\n"));
        assert!(text.contains("a\tsearch\t1\n"));
        for (alias, v) in [
            ("b", "auto"),
            ("c", "on"),
            ("d", "off"),
            ("e", "auto-off"),
            ("f", "powershell"),
        ] {
            assert!(text.contains(&format!("{alias}\tmarks\t{v}\n")), "{alias}");
        }
        assert_eq!(Meta::parse(&b), m);
        // Unknown values and flags are skipped; a host with only a
        // `search 0` has nothing set.
        let odd = b"ssh-manager-meta 1\nx\tmarks\talways\nx\tsearch\t0\n!group\tG\tother\n!group\t\tsearch\n";
        let p = Meta::parse(odd);
        assert!(p.hosts.is_empty() && p.groups.is_empty(), "{p:?}");
        // Group names are bounded; the table is bounded.
        let long = "x".repeat(200);
        let mut big = String::from("ssh-manager-meta 1\n");
        big.push_str(&format!("!group\t{long}\tsearch\n"));
        for i in 0..(MAX_GROUPS + 10) {
            big.push_str(&format!("!group\tg{i}\tmarks\n"));
        }
        let p = Meta::parse(big.as_bytes());
        assert_eq!(p.groups.len(), MAX_GROUPS);
        assert!(p.groups.contains_key(&"x".repeat(MAX_GROUP)));
    }

    /// A host as the 0.1 parser kept it: group, tags, environment, notes,
    /// last use.
    type Old = (String, Vec<String>, String, String, Option<u64>);

    /// The 0.1 parser, copied from the build that predates marks (its
    /// loop as it was, with its own host type). Kept here only to prove
    /// that build reads a new file.
    fn parse_0_1(bytes: &[u8]) -> BTreeMap<String, Old> {
        let mut hosts: BTreeMap<String, Old> = BTreeMap::new();
        if bytes.len() > MAX_BYTES {
            return hosts;
        }
        let text = String::from_utf8_lossy(bytes);
        let mut lines = text.lines();
        if lines.next() != Some("ssh-manager-meta 1") {
            return hosts;
        }
        for line in lines {
            let mut parts = line.splitn(3, '\t');
            let (Some(a), Some(k), Some(v)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let v = unescape(v);
            if a == "!backup" {
                continue;
            }
            let alias = unescape(a);
            if crate::alias::validate(&alias).is_err() {
                continue;
            }
            if !hosts.contains_key(&alias) && hosts.len() >= MAX_HOSTS {
                continue;
            }
            let e = hosts.entry(alias).or_default();
            match k {
                "group" => e.0 = v.chars().take(64).collect(),
                "tag" => {
                    if e.1.len() < MAX_TAGS
                        && let Some(t) = clean_tag(&v)
                    {
                        e.1.push(t);
                    }
                }
                "env" => {
                    if ENVIRONMENTS.contains(&v.as_str()) {
                        e.2 = v;
                    }
                }
                "notes" => e.3 = v.chars().take(MAX_NOTES).collect(),
                "last" => e.4 = v.parse().ok(),
                _ => {}
            }
        }
        hosts.retain(|_, v| *v != Old::default());
        hosts
    }

    /// Broken, this shows that a build from before marks would misread a
    /// file written now: a `!group` line taken as a host, or a host's
    /// group, tags, environment, notes or last use lost.
    #[test]
    fn the_old_parser_reads_a_new_file() {
        let mut m = marked();
        m.hosts.get_mut("c").unwrap().notes = "keep me".into();
        m.hosts.get_mut("c").unwrap().env = "prod".into();
        m.hosts.get_mut("c").unwrap().last_connected = Some(42);
        // A host that has nothing but a mark.
        m.hosts.insert(
            "only-marked".into(),
            HostMeta {
                search: true,
                ..HostMeta::default()
            },
        );
        let old = parse_0_1(&m.to_bytes());
        assert!(!old.keys().any(|k| k.starts_with('!')), "{old:?}");
        assert!(!old.contains_key("only-marked"));
        for (alias, h) in &m.hosts {
            if alias == "only-marked" {
                continue;
            }
            let o = &old[alias];
            assert_eq!(o.0, h.group.chars().take(64).collect::<String>(), "{alias}");
            assert_eq!(o.1, h.tags, "{alias}");
            assert_eq!(o.2, h.env, "{alias}");
            assert_eq!(o.3, h.notes, "{alias}");
            assert_eq!(o.4, h.last_connected, "{alias}");
        }
        // The `!group` line is skipped by the alias rule the old parser
        // applies, not by luck.
        assert!(crate::alias::validate("!group").is_err());
    }

    /// Broken, this shows a host searched or sent command marks that the
    /// person did not switch on, or one switched on that is left out.
    #[test]
    fn search_and_marks_resolve_from_host_and_group() {
        let m = marked();
        // In the search: own mark (a, f), group mark (g in "Lab, west").
        assert!(m.in_search("a") && m.in_search("f") && m.in_search("g"));
        assert!(!m.in_search("b") && !m.in_search("h") && !m.in_search("nobody"));
        // Marks: host only.
        assert_eq!(m.marks_for("c"), SshMarks::Posix);
        assert_eq!(m.marks_for("f"), SshMarks::PowerShell);
        // Group only (h has no own setting; b says "auto").
        assert_eq!(m.marks_for("h"), SshMarks::Posix);
        assert_eq!(m.marks_for("b"), SshMarks::Posix);
        // Both: the host's own off and auto-off win over the group.
        assert_eq!(m.marks_for("d"), SshMarks::Plain);
        assert_eq!(m.marks_for("e"), SshMarks::Plain);
        // Neither: off by default.
        assert_eq!(m.marks_for("a"), SshMarks::Plain);
        assert_eq!(m.marks_for("g"), SshMarks::Plain);
        assert_eq!(m.marks_for("nobody"), SshMarks::Plain);
        // Taking a group's mark away.
        let mut m = m;
        assert!(m.set_group("Client\tA", GroupMark::Marks, false));
        assert_eq!(m.marks_for("h"), SshMarks::Plain);
        assert!(!m.groups.contains_key("ClientA"));
        assert!(!m.set_group("   ", GroupMark::Search, true));
    }
}
