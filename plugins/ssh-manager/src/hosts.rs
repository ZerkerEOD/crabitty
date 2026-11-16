//! The host inventory: every concrete alias of every `Host` block in the
//! `Include` graph, in the order ssh reads them, with what its own block
//! says (host name, user, port, identity files, jump hosts, forwards).
//!
//! This is a *view of the files*, not the effective configuration:
//! precedence (first value wins across every matching block, `Match`
//! criteria, defaults) is computed by ssh itself (`ssh -G`, see
//! [`crate::effective`]), never re-implemented here.

use crate::config::Kind;
use crate::include::Graph;

/// One concrete host alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostEntry {
    /// The alias (a concrete `Host` pattern: no wildcard, no negation).
    pub alias: String,
    /// File index in the graph.
    pub file: usize,
    /// The `Host` line's index in that file.
    pub header: usize,
    /// Every pattern on that `Host` line.
    pub patterns: Vec<String>,
    /// The block's options in order (keyword lower-cased).
    pub options: Vec<(String, Vec<String>)>,
    /// Reached through an `Include` inside a `Host` or `Match` block (it
    /// applies only when that block matches).
    pub conditional: bool,
    /// An earlier block already named this alias.
    pub duplicate: bool,
}

/// A port forward, as data (owner spec 5.7 "port-forward manager" is
/// later; the inventory shows them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Forward {
    /// `LocalForward`, `RemoteForward` or `DynamicForward` (lower-case).
    pub kind: String,
    /// Its arguments.
    pub spec: Vec<String>,
}

impl HostEntry {
    /// The first value of `keyword` in the block.
    pub fn get(&self, keyword: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|(k, _)| k == keyword)
            .and_then(|(_, v)| v.first())
            .map(String::as_str)
    }

    /// Every value list of `keyword`.
    pub fn all(&self, keyword: &str) -> Vec<&[String]> {
        self.options
            .iter()
            .filter(|(k, _)| k == keyword)
            .map(|(_, v)| v.as_slice())
            .collect()
    }

    /// Identity file paths (never their contents).
    pub fn identity_files(&self) -> Vec<String> {
        self.all("identityfile")
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }

    /// Jump hosts, in order (`ProxyJump a,b`).
    pub fn jump_hosts(&self) -> Vec<String> {
        self.get("proxyjump")
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Port forwards.
    pub fn forwards(&self) -> Vec<Forward> {
        self.options
            .iter()
            .filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "localforward" | "remoteforward" | "dynamicforward"
                )
            })
            .map(|(k, v)| Forward {
                kind: k.clone(),
                spec: v.clone(),
            })
            .collect()
    }

    /// `host[:port]` for display.
    pub fn target(&self) -> String {
        let host = self.get("hostname").unwrap_or(&self.alias);
        let user = self
            .get("user")
            .map(|u| format!("{u}@"))
            .unwrap_or_default();
        match self.get("port") {
            Some(p) if p != "22" => format!("{user}{host}:{p}"),
            _ => format!("{user}{host}"),
        }
    }
}

/// Whether a `Host` pattern is one concrete alias the manager can connect
/// to and write.
pub fn is_concrete(pattern: &str) -> bool {
    !pattern.contains(['*', '?', '!']) && crate::alias::validate(pattern).is_ok()
}

/// Most entries in the inventory.
pub const MAX_ENTRIES: usize = 20_000;
/// Most lines walked: a file included from many places is walked each
/// time (as ssh reads it), so diamond-shaped include graphs are bounded
/// by this budget rather than by their depth alone.
pub const WALK_BUDGET: usize = 1_000_000;

/// The inventory of `graph`, in ssh's reading order.
pub fn inventory(graph: &Graph) -> Vec<HostEntry> {
    let mut out = Vec::new();
    let mut budget = WALK_BUDGET;
    if !graph.files.is_empty() {
        visit(graph, 0, false, 0, &mut out, &mut budget);
    }
    out
}

fn visit(
    graph: &Graph,
    file: usize,
    conditional: bool,
    depth: usize,
    out: &mut Vec<HostEntry>,
    budget: &mut usize,
) {
    if depth > crate::include::MAX_DEPTH {
        return;
    }
    let doc = &graph.files[file].doc;
    let mut current: Vec<usize> = Vec::new();
    let mut in_block = false;
    for (i, l) in doc.lines.iter().enumerate() {
        if *budget == 0 || out.len() >= MAX_ENTRIES {
            return;
        }
        *budget -= 1;
        match &l.kind {
            Kind::Host(patterns) => {
                in_block = true;
                current.clear();
                for p in patterns {
                    if out.len() < MAX_ENTRIES
                        && is_concrete(p)
                        && !current.iter().any(|&c| out[c].alias == *p)
                    {
                        let duplicate = out.iter().any(|e| e.alias == *p);
                        out.push(HostEntry {
                            alias: p.clone(),
                            file,
                            header: i,
                            patterns: patterns.clone(),
                            options: Vec::new(),
                            conditional,
                            duplicate,
                        });
                        current.push(out.len() - 1);
                    }
                }
            }
            Kind::Match(_) => {
                in_block = true;
                current.clear();
            }
            Kind::Option { keyword, args } => {
                for &c in &current {
                    if out[c].options.len() < 1024 {
                        out[c].options.push((keyword.clone(), args.clone()));
                    }
                }
            }
            Kind::Include(_) => {
                let targets: Vec<usize> = graph.targets(file, i).collect();
                for t in targets {
                    visit(graph, t, conditional || in_block, depth + 1, out, budget);
                }
            }
            _ => {}
        }
    }
}

/// Case-insensitive search over alias, target, and the user's metadata.
pub fn matches_query(e: &HostEntry, meta: Option<&crate::meta::HostMeta>, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    let mut hay = format!("{} {}", e.alias, e.target()).to_lowercase();
    if let Some(m) = meta {
        hay.push(' ');
        hay.push_str(&m.group.to_lowercase());
        hay.push(' ');
        hay.push_str(&m.env.to_lowercase());
        for t in &m.tags {
            hay.push(' ');
            hay.push_str(&t.to_lowercase());
        }
    }
    q.split_whitespace().all(|w| hay.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeHost;
    use crate::include::{Options, resolve};

    #[test]
    fn inventory_follows_includes_in_order() {
        let mut h = FakeHost::new(&["fs.read:~/.ssh/config,~/.ssh/config.d/*"]);
        h.file(
            "~/.ssh/config",
            b"Include config.d/*\nHost a b *.x !c\n  HostName a.example\n  User u\n  Port 2200\n  LocalForward 8080 localhost:80\n  ProxyJump j1,j2\nMatch host z\n  Include config.d/cond\nHost a\n  User other\n",
        );
        h.file(
            "~/.ssh/config.d/one.conf",
            b"Host one\n  IdentityFile ~/.ssh/id_one\n",
        );
        h.file("~/.ssh/config.d/cond", b"Host condhost\n");
        let grants = h.grants.clone();
        let g = resolve(
            &mut h,
            &grants,
            &Options {
                main: "~/.ssh/config".into(),
                base: "~/.ssh".into(),
                known: vec![],
            },
        );
        let inv = inventory(&g);
        let names: Vec<&str> = inv.iter().map(|e| e.alias.as_str()).collect();
        // config.d/* lists "cond" and "one.conf" (sorted) at the top.
        assert_eq!(names, ["condhost", "one", "a", "b", "condhost", "a"]);
        let a = &inv[2];
        assert_eq!(a.target(), "u@a.example:2200");
        assert_eq!(a.jump_hosts(), ["j1", "j2"]);
        assert_eq!(a.forwards().len(), 1);
        assert!(inv[4].conditional && inv[4].duplicate);
        assert!(inv[5].duplicate);
        assert_eq!(inv[1].identity_files(), ["~/.ssh/id_one"]);
    }
}
