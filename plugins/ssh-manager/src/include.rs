//! The `Include` graph (plugins spec 12.1; `ssh_config(5)` "Include").
//!
//! From the main file, every `Include` argument is resolved the way the
//! manual describes: `~` is the home directory; a path that is not
//! absolute is relative to `~/.ssh` (a user configuration); `glob(7)`
//! wildcards expand to the matching names in lexical order; a file that
//! does not exist is skipped silently (as ssh does). Our bounds: depth
//! [`MAX_DEPTH`] (ssh's own limit is the same number), [`MAX_FILES`]
//! files, [`MAX_TOTAL`] bytes, each file at most
//! [`crate::config::MAX_BYTES`].
//!
//! Every read goes through the host's broker and only to paths the
//! plugin's `fs.read` grants cover: a path outside them is reported
//! ([`Problem::OutsideGrants`]) and never asked for. Cycles are reported
//! and cut. Tokens (`%`) and environment variables (`${`) in a path are
//! not expanded (reported). Wildcards need a directory listing, which the
//! host does not serve yet: such patterns are resolved only as far as
//! known names allow (the managed file) and reported
//! ([`Problem::NotListable`]).

use sha2::{Digest, Sha256};

use crate::config::{Document, Kind};
use crate::host::{Grants, HostApi, HostError};

/// Deepest include nesting followed.
pub const MAX_DEPTH: usize = 16;
/// Most files read.
pub const MAX_FILES: usize = 256;
/// Most bytes read in total.
pub const MAX_TOTAL: usize = 16 << 20;

/// One file of the graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    /// The path as the plugin asks for it (`~/...` or absolute).
    pub path: String,
    /// The bytes read.
    pub bytes: Vec<u8>,
    /// SHA-256 of the bytes.
    pub digest: [u8; 32],
    /// The parsed document (lossless).
    pub doc: Document,
    /// Include depth (0 for the main file).
    pub depth: usize,
    /// The file did not exist (the main file, or the managed file, which
    /// the plugin may create).
    pub missing: bool,
}

/// An edge: line `line` of file `from` includes file `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edge {
    /// Including file.
    pub from: usize,
    /// The `Include` line.
    pub line: usize,
    /// Included file.
    pub to: usize,
}

/// Something worth telling the user about the graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// An included path outside the `fs.read` grants: not read.
    OutsideGrants {
        /// The path.
        path: String,
        /// Where it was included (file path, line number from 1).
        at: (String, usize),
    },
    /// A cycle: the path is already being read further up.
    Cycle {
        /// The path.
        path: String,
        /// Where.
        at: (String, usize),
    },
    /// Nesting deeper than [`MAX_DEPTH`].
    TooDeep {
        /// Where.
        at: (String, usize),
    },
    /// More than [`MAX_FILES`] files or [`MAX_TOTAL`] bytes.
    TooMany,
    /// A file over the size or line limit.
    TooLarge {
        /// The path.
        path: String,
    },
    /// A wildcard the plugin could not expand (no directory listing).
    NotListable {
        /// The pattern.
        pattern: String,
        /// Where.
        at: (String, usize),
    },
    /// `%` tokens or `${}` variables: not expanded here.
    Tokens {
        /// The path.
        path: String,
        /// Where.
        at: (String, usize),
    },
    /// A read failed for another reason.
    Unreadable {
        /// The path.
        path: String,
        /// Why (the broker's words; never file content).
        why: String,
    },
    /// UTF-16: ssh cannot read it (ADR 0104).
    Utf16 {
        /// The path.
        path: String,
    },
    /// A UTF-8 byte-order mark: ssh reads it as part of the first keyword.
    Bom {
        /// The path.
        path: String,
    },
    /// NUL or other binary bytes.
    Binary {
        /// The path.
        path: String,
    },
}

impl Problem {
    /// What a person reads: a short heading (the file or pattern it is
    /// about) and a sentence or two saying what is wrong and what to do.
    /// `show` writes a path for display (home folder as `~`).
    pub fn explain(&self, show: &dyn Fn(&str) -> String) -> (String, String) {
        let at = |a: &(String, usize)| format!("{}, line {}", show(&a.0), a.1);
        match self {
            Self::OutsideGrants { path, at: a } => (
                show(path),
                format!(
                    "Not read, because the SSH manager may only read ~/.ssh/config and the files in ~/.ssh/config.d. Move it there to list its hosts. Included from {}.",
                    at(a)
                ),
            ),
            Self::Cycle { path, at: a } => (
                show(path),
                format!(
                    "This file includes itself, so it is read only once. Remove the Include line that loops back: {}.",
                    at(a)
                ),
            ),
            Self::TooDeep { at: a } => (
                show(&a.0),
                format!(
                    "Includes go more than {MAX_DEPTH} levels deep at line {}, so the deeper files are not read. ssh stops there too.",
                    a.1
                ),
            ),
            Self::TooMany => (
                "Too many included files".to_owned(),
                format!(
                    "Your SSH config includes more than {MAX_FILES} files or {} MB, so the rest is not read and its hosts are not listed.",
                    MAX_TOTAL >> 20
                ),
            ),
            Self::TooLarge { path } => (
                show(path),
                "Too large to read, so its hosts are not listed.".to_owned(),
            ),
            Self::NotListable { pattern, at: a } => (
                show(pattern),
                format!(
                    "This Include uses a wildcard, and only the files the SSH manager already knows were read. Hosts in other matching files are not listed. Included from {}.",
                    at(a)
                ),
            ),
            Self::Tokens { path, at: a } => (
                show(path),
                format!(
                    "This Include uses % tokens or ${{}} variables, which the SSH manager does not expand, so its hosts are not listed. Included from {}.",
                    at(a)
                ),
            ),
            Self::Unreadable { path, why } => {
                (show(path), format!("Could not be read: {why}."))
            }
            Self::Utf16 { path } => (
                show(path),
                "Saved as UTF-16, which ssh cannot read. Save it as UTF-8.".to_owned(),
            ),
            Self::Bom { path } => (
                show(path),
                "Starts with a byte-order mark, which ssh reads as part of the first keyword. Save it as UTF-8 without a byte-order mark.".to_owned(),
            ),
            Self::Binary { path } => (
                show(path),
                "Contains binary data, so it is not read as an SSH config file. Check that the Include names the right file.".to_owned(),
            ),
        }
    }

    /// One line for the user and the log: the heading and what to do.
    pub fn describe(&self) -> String {
        let (title, detail) = self.explain(&|p| p.to_owned());
        format!("{title}: {detail}")
    }
}

/// The resolved graph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Graph {
    /// Files, the main file first, in first-visit order.
    pub files: Vec<SourceFile>,
    /// Include edges in source order.
    pub edges: Vec<Edge>,
    /// What went wrong or looks wrong.
    pub problems: Vec<Problem>,
}

impl Graph {
    /// The index of a file by path.
    pub fn index_of(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|f| f.path == path)
    }

    /// Files included by line `line` of file `from`, in order.
    pub fn targets(&self, from: usize, line: usize) -> impl Iterator<Item = usize> + '_ {
        self.edges
            .iter()
            .filter(move |e| e.from == from && e.line == line)
            .map(|e| e.to)
    }

    /// Whether any file includes `path` (literally, or through a pattern
    /// that matches it).
    pub fn includes(&self, path: &str) -> bool {
        self.index_of(path)
            .is_some_and(|i| self.edges.iter().any(|e| e.to == i))
    }

    /// `(file, line)` of every directive that runs a command: ProxyCommand,
    /// LocalCommand, KnownHostsCommand, `Match exec` (owner spec 5.7: warn
    /// on import).
    pub fn command_directives(&self) -> Vec<(usize, usize, String)> {
        let mut out = Vec::new();
        for (fi, f) in self.files.iter().enumerate() {
            for (li, l) in f.doc.lines.iter().enumerate() {
                match &l.kind {
                    Kind::Option { keyword, .. }
                        if matches!(
                            keyword.as_str(),
                            "proxycommand" | "localcommand" | "knownhostscommand"
                        ) =>
                    {
                        out.push((fi, li, keyword.clone()));
                    }
                    Kind::Match(args)
                        if args
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case("exec") || a.starts_with("exec=")) =>
                    {
                        out.push((fi, li, "match exec".into()));
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// Whether evaluating the configuration (`ssh -G`) would run a
    /// command (`Match exec`).
    pub fn evaluation_runs_commands(&self) -> bool {
        self.command_directives()
            .iter()
            .any(|(_, _, k)| k == "match exec")
    }
}

/// How the resolver finds files.
#[derive(Clone, Debug)]
pub struct Options {
    /// The main file (`~/.ssh/config`).
    pub main: String,
    /// Directory relative includes start from (`~/.ssh`).
    pub base: String,
    /// Files the plugin knows of even without a listing (the managed
    /// file), used when a wildcard cannot be listed.
    pub known: Vec<String>,
}

/// SHA-256.
pub fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Expands one `Include` argument to a path string (not yet globbed).
pub fn expand(arg: &str, base: &str) -> String {
    let a = arg.trim();
    if a == "~" || a.starts_with("~/") || a.starts_with('/') || is_windows_absolute(a) {
        a.to_owned()
    } else if let Some(rest) = a.strip_prefix("~\\") {
        format!("~/{rest}")
    } else {
        format!("{}/{a}", base.trim_end_matches(['/', '\\']))
    }
}

fn is_windows_absolute(a: &str) -> bool {
    let b = a.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || a.starts_with("\\\\")
}

struct State<'a, H: HostApi + ?Sized> {
    host: &'a mut H,
    grants: &'a Grants,
    opts: &'a Options,
    graph: Graph,
    total: usize,
    stack: Vec<String>,
    stopped: bool,
}

/// Resolves the graph from `opts.main`.
pub fn resolve<H: HostApi + ?Sized>(host: &mut H, grants: &Grants, opts: &Options) -> Graph {
    let mut st = State {
        host,
        grants,
        opts,
        graph: Graph::default(),
        total: 0,
        stack: Vec::new(),
        stopped: false,
    };
    match st.load(&opts.main, 0, None) {
        Ok(Some(i)) => st.walk(i),
        Ok(None) => {
            // The main file does not exist yet: an empty document.
            st.graph.files.push(SourceFile {
                path: opts.main.clone(),
                bytes: Vec::new(),
                digest: digest(b""),
                doc: Document::default(),
                depth: 0,
                missing: true,
            });
        }
        Err(()) => {}
    }
    st.graph
}

impl<H: HostApi + ?Sized> State<'_, H> {
    /// Reads and parses `path` (already known to be allowed or undecided).
    /// `Ok(None)`: it does not exist.
    fn load(
        &mut self,
        path: &str,
        depth: usize,
        at: Option<&(String, usize)>,
    ) -> Result<Option<usize>, ()> {
        if let Some(i) = self.graph.index_of(path) {
            return Ok(Some(i));
        }
        if self.graph.files.len() >= MAX_FILES || self.total >= MAX_TOTAL {
            if !self.stopped {
                self.graph.problems.push(Problem::TooMany);
                self.stopped = true;
            }
            return Err(());
        }
        let limit = crate::config::MAX_BYTES.min(MAX_TOTAL - self.total);
        let bytes = match self.host.read(path, limit) {
            Ok(b) => b,
            Err(e) if e.is_not_found() => return Ok(None),
            Err(HostError::TooLarge) => {
                self.graph.problems.push(Problem::TooLarge {
                    path: path.to_owned(),
                });
                return Err(());
            }
            Err(e) if e.is_denied() => {
                self.graph.problems.push(Problem::OutsideGrants {
                    path: path.to_owned(),
                    at: at.cloned().unwrap_or_default(),
                });
                return Err(());
            }
            Err(e) => {
                self.graph.problems.push(Problem::Unreadable {
                    path: path.to_owned(),
                    why: e.to_string(),
                });
                return Err(());
            }
        };
        self.total += bytes.len();
        if Document::looks_utf16(&bytes) {
            self.graph.problems.push(Problem::Utf16 {
                path: path.to_owned(),
            });
        } else if bytes.contains(&0) {
            self.graph.problems.push(Problem::Binary {
                path: path.to_owned(),
            });
        }
        let doc = match Document::parse(&bytes) {
            Ok(d) => d,
            Err(_) => {
                self.graph.problems.push(Problem::TooLarge {
                    path: path.to_owned(),
                });
                return Err(());
            }
        };
        if doc.has_bom() {
            self.graph.problems.push(Problem::Bom {
                path: path.to_owned(),
            });
        }
        self.graph.files.push(SourceFile {
            path: path.to_owned(),
            digest: digest(&bytes),
            bytes,
            doc,
            depth,
            missing: false,
        });
        Ok(Some(self.graph.files.len() - 1))
    }

    fn walk(&mut self, file: usize) {
        let path = self.graph.files[file].path.clone();
        let depth = self.graph.files[file].depth;
        self.stack.push(path.clone());
        let includes: Vec<(usize, Vec<String>)> = self.graph.files[file]
            .doc
            .lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| match &l.kind {
                Kind::Include(a) => Some((i, a.clone())),
                _ => None,
            })
            .collect();
        for (line, args) in includes {
            if self.stopped {
                break;
            }
            let at = (path.clone(), line + 1);
            if depth + 1 > MAX_DEPTH {
                self.graph.problems.push(Problem::TooDeep { at });
                continue;
            }
            for arg in args {
                let p = expand(&arg, &self.opts.base);
                if p.contains('%') || p.contains("${") {
                    self.graph.problems.push(Problem::Tokens {
                        path: p,
                        at: at.clone(),
                    });
                    continue;
                }
                for target in self.glob(&p, &at) {
                    self.follow(file, line, &target, depth + 1, &at);
                    if self.stopped {
                        break;
                    }
                }
            }
        }
        self.stack.pop();
    }

    fn follow(
        &mut self,
        from: usize,
        line: usize,
        target: &str,
        depth: usize,
        at: &(String, usize),
    ) {
        let Some(norm) = crate::glob::normalise(target) else {
            self.graph.problems.push(Problem::OutsideGrants {
                path: target.to_owned(),
                at: at.clone(),
            });
            return;
        };
        if self.grants.may_read(&norm) == Some(false) {
            self.graph.problems.push(Problem::OutsideGrants {
                path: norm,
                at: at.clone(),
            });
            return;
        }
        if self.stack.contains(&norm) {
            self.graph.problems.push(Problem::Cycle {
                path: norm,
                at: at.clone(),
            });
            return;
        }
        let known_before = self.graph.index_of(&norm).is_some();
        if let Ok(Some(i)) = self.load(&norm, depth, Some(at)) {
            self.graph.edges.push(Edge { from, line, to: i });
            if !known_before {
                self.walk(i);
            }
        }
    }

    /// Expands wildcards in `pattern` (component by component).
    fn glob(&mut self, pattern: &str, at: &(String, usize)) -> Vec<String> {
        let parts: Vec<&str> = pattern.split(['/', '\\']).collect();
        if !parts.iter().any(|p| crate::glob::has_magic(p)) {
            return vec![pattern.to_owned()];
        }
        let mut prefixes: Vec<String> = vec![String::new()];
        for (i, part) in parts.iter().enumerate() {
            let mut next = Vec::new();
            for pre in &prefixes {
                let joined = |name: &str| {
                    if i == 0 {
                        name.to_owned()
                    } else {
                        format!("{pre}/{name}")
                    }
                };
                if !crate::glob::has_magic(part) {
                    next.push(joined(part));
                    continue;
                }
                let dir = if pre.is_empty() {
                    "/".to_owned()
                } else {
                    pre.clone()
                };
                let listed = if self.grants.may_list(&dir) == Some(false) {
                    Err(HostError::Wit(crabitty_plugin_rpc::api::WitError::Denied(
                        "fs.read".into(),
                    )))
                } else {
                    self.host.list_dir(&dir)
                };
                match listed {
                    Ok(mut names) => {
                        names.sort();
                        names.truncate(MAX_FILES);
                        for n in names {
                            if crate::glob::name_matches(part, &n) {
                                next.push(joined(&n));
                            }
                        }
                    }
                    Err(e) => {
                        if !e.is_denied() {
                            self.graph.problems.push(Problem::NotListable {
                                pattern: pattern.to_owned(),
                                at: at.clone(),
                            });
                        }
                        // Fall back on names the plugin knows.
                        for k in &self.opts.known {
                            let kp: Vec<&str> = k.split('/').collect();
                            if kp.len() == parts.len()
                                && kp[..=i].join("/") == joined(kp[i])
                                && crate::glob::name_matches(part, kp[i])
                            {
                                next.push(joined(kp[i]));
                            }
                        }
                        if e.is_denied() && next.is_empty() {
                            self.graph.problems.push(Problem::OutsideGrants {
                                path: pattern.to_owned(),
                                at: at.clone(),
                            });
                        }
                    }
                }
                if next.len() > MAX_FILES {
                    next.truncate(MAX_FILES);
                }
            }
            prefixes = next;
            if prefixes.is_empty() {
                break;
            }
        }
        prefixes.sort();
        prefixes.dedup();
        prefixes
    }
}
