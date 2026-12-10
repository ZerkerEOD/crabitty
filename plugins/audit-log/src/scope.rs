//! Which computers a history search reads: the query's `on:` and `skip:`
//! words, the tab's two switches and its remembered choice of marked
//! computers, resolved against the SSH Manager's published host list
//! ([`crate::directory`]). Pure: no host call, no file.
//!
//! The rule:
//!
//! - A source word (`on:here`, `on:service`, `on:local`, `on:remote`,
//!   `on:<alias>`) makes the search read exactly the union of the source
//!   words; the switches are ignored.
//! - Otherwise the switches decide: "Search this computer" reads this
//!   window's log and the session daemon's; "Search remote systems" reads
//!   the marked computers of the tab's choice (a group, a tag or ticked
//!   hosts). With nothing chosen yet no remote computer is read and a note
//!   asks for the choice.
//! - A selector word (`on:group:`, `on:tag:`, `on:env:`) narrows both
//!   parts. For this computer's logs it becomes a filter on the names of
//!   every host it matches, marked or not (alias, `HostName`, the machine
//!   name a host gave earlier, the short name when no other host shares
//!   it). For the remote part it gives the matching marked hosts, read
//!   only when the remote switch is on or `on:remote` is given. Selectors
//!   of one kind add up; of different kinds they narrow each other. A
//!   selector that names nothing gives a note and never every host.
//! - `skip:<alias>` and the hosts the tab left out are removed.
//!
//! Values are compared as whole text without regard to case, never as
//! patterns, and are at most [`MAX_VALUE`] bytes.

use std::collections::{BTreeMap, BTreeSet};

use crate::directory::{self, DirHost, Directory};
use crate::query;
use crate::remote;

/// Longest selector value (bytes); a longer one names nothing.
pub const MAX_VALUE: usize = 64;
/// Most words of each kind read from one query.
pub const MAX_SCOPE_WORDS: usize = 64;

/// The note when the remote switch is on and nothing was chosen yet.
pub const NOTE_CHOOSE: &str =
    "Choose which marked computers to search: press Enter on the first line.";
/// The note when remote computers are asked for and none is marked.
pub const NOTE_NO_MARKED: &str =
    "No marked computers. Mark hosts in SSH: Manage hosts (Include in history search).";
/// The note when a selector's hosts have more names than one search takes.
pub const NOTE_NAMES_CUT: &str = "Only the first 64 names were matched in this computer's logs.";

/// "No group called {name} in the SSH Manager."
pub fn note_no_group(name: &str) -> String {
    format!("No group called {} in the SSH Manager.", shown(name))
}

/// "No tag called {name} in the SSH Manager."
pub fn note_no_tag(name: &str) -> String {
    format!("No tag called {} in the SSH Manager.", shown(name))
}

/// The note of an environment no host has.
pub fn note_no_env(name: &str) -> String {
    format!(
        "No computer in the SSH Manager has the environment {}.",
        shown(name)
    )
}

/// The note of a short name more than one host has.
pub fn note_short(short: &str) -> String {
    format!(
        "{} is used by more than one host; only full names matched.",
        shown(short)
    )
}

/// The note of an `on:` word that is not an SSH alias.
pub fn note_not_alias(word: &str) -> String {
    format!("{} is not an SSH alias.", shown(word))
}

/// The note of marked computers a selector found while the remote switch
/// is off.
pub fn note_turn_on(n: usize, selector: &Selector) -> String {
    let what = match n {
        1 => "the marked computer".to_owned(),
        n => format!("the {n} marked computers"),
    };
    let place = match selector {
        Selector::Group(g) => format!("in {}", shown(g)),
        Selector::Tag(t) => format!("tagged {}", shown(t)),
        Selector::Env(e) => format!("in the environment {}", shown(e)),
    };
    format!("Turn on Search remote systems to also read the logs of {what} {place}.")
}

fn shown(s: &str) -> String {
    query::clean(s, MAX_VALUE)
}

/// The tab's two switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switches {
    /// "Search this computer": this window's log and the session daemon's.
    pub local: bool,
    /// "Search remote systems": the chosen marked computers.
    pub remote: bool,
}

impl Default for Switches {
    /// The settings' defaults: this computer on, remote systems off.
    fn default() -> Self {
        Self {
            local: true,
            remote: false,
        }
    }
}

impl Switches {
    /// From `settings.get-all`'s key-values (`history_search_local`,
    /// `history_search_remote`, TOML booleans); anything else keeps the
    /// default.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut s = Self::default();
        for (k, v) in pairs {
            let b = match v.trim() {
                "true" => true,
                "false" => false,
                _ => continue,
            };
            match k.as_str() {
                "history_search_local" => s.local = b,
                "history_search_remote" => s.remote = b,
                _ => {}
            }
        }
        s
    }
}

/// What the tab remembers for the remote switch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// Nothing chosen yet.
    #[default]
    Nothing,
    /// The marked computers of this group.
    Group(String),
    /// The marked computers with this tag.
    Tag(String),
    /// These marked computers (aliases).
    Hosts(BTreeSet<String>),
}

/// A source word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceWord {
    /// `on:here`: this window's log.
    Here,
    /// `on:service`: the session daemon's log.
    Service,
    /// `on:local`: both.
    Local,
    /// `on:remote`: every marked computer.
    Remote,
    /// `on:<alias>`: this host, marked or not, for this search.
    Host(String),
}

/// A selector word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// `on:group:<name>`.
    Group(String),
    /// `on:tag:<name>`.
    Tag(String),
    /// `on:env:<name>`.
    Env(String),
}

/// The scope words of a query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Words {
    /// Source words.
    pub sources: Vec<SourceWord>,
    /// Selector words.
    pub selectors: Vec<Selector>,
    /// `skip:<alias>` words.
    pub skip: Vec<String>,
}

impl Words {
    /// No scope word at all.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty() && self.selectors.is_empty() && self.skip.is_empty()
    }
}

/// Takes the scope words out of a query's parts, each with the position of
/// its first double quote (as the history tab splits a query line: a part
/// is a word only when its colon comes before any quote). Returns the
/// words and the parts that are not scope words, in their order.
pub fn take_words<I>(parts: I) -> (Words, Vec<(String, Option<usize>)>)
where
    I: IntoIterator<Item = (String, Option<usize>)>,
{
    let mut w = Words::default();
    let mut rest = Vec::new();
    for (p, quote) in parts {
        let colon = p.find(':').filter(|&i| quote.is_none_or(|q| i < q));
        let taken = colon.is_some_and(|i| {
            let key = p[..i].to_ascii_lowercase();
            let v = p[i + 1..].trim();
            if v.is_empty() {
                return false;
            }
            match key.as_str() {
                "on" => take_on(&mut w, v),
                "skip" => {
                    if w.skip.len() < MAX_SCOPE_WORDS {
                        w.skip.push(v.to_owned());
                    }
                    true
                }
                _ => false,
            }
        });
        if !taken {
            rest.push((p, quote));
        }
    }
    (w, rest)
}

fn take_on(w: &mut Words, v: &str) -> bool {
    let lower = v.to_ascii_lowercase();
    for (prefix, make) in [
        ("group:", Selector::Group as fn(String) -> Selector),
        ("tag:", Selector::Tag),
        ("env:", Selector::Env),
    ] {
        if lower.starts_with(prefix) {
            let value = v[prefix.len()..].trim();
            if value.is_empty() {
                return false;
            }
            if w.selectors.len() < MAX_SCOPE_WORDS {
                w.selectors.push(make(value.to_owned()));
            }
            return true;
        }
    }
    let s = match lower.as_str() {
        "here" => SourceWord::Here,
        // "sessions" is the word the command and the agent tools offer for
        // the session daemon's log.
        "service" | "sessions" => SourceWord::Service,
        "local" => SourceWord::Local,
        "remote" => SourceWord::Remote,
        _ => SourceWord::Host(v.to_owned()),
    };
    if w.sources.len() < MAX_SCOPE_WORDS && !w.sources.contains(&s) {
        w.sources.push(s);
    }
    true
}

/// A log of this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalSource {
    /// This window's own log.
    Here,
    /// The session daemon's log.
    Service,
}

impl LocalSource {
    /// Its source id in [`crate::remote::QueryApi`].
    pub fn id(self) -> &'static str {
        match self {
            Self::Here => remote::LOCAL,
            Self::Service => remote::SERVICE,
        }
    }
}

/// What a search reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    /// This computer's logs.
    pub local: Vec<LocalSource>,
    /// For this computer's logs: only commands that ran on one of these
    /// names (empty: any). Sent to the session daemon of this computer,
    /// never to a remote computer.
    pub hosts_filter: Vec<String>,
    /// Remote computers to read (aliases, at most
    /// [`crate::remote::MAX_SCOPE_HOSTS`]).
    pub remote: Vec<String>,
    /// Marked computers the scope would read but that `skip:` or the tab
    /// left out (aliases, for the tab's list).
    pub left_out: Vec<String>,
    /// Sentences about the scope.
    pub notes: Vec<String>,
}

fn eq(a: &str, b: &str) -> bool {
    a.len() <= MAX_VALUE && b.len() <= MAX_VALUE && a.to_lowercase() == b.to_lowercase()
}

fn opt_eq(v: Option<&String>, want: &str) -> bool {
    v.is_some_and(|x| eq(x, want))
}

fn matches(h: &DirHost, s: &Selector) -> bool {
    match s {
        Selector::Group(g) => opt_eq(h.group.as_ref(), g),
        Selector::Tag(t) => h.tags.iter().any(|x| eq(x, t)),
        Selector::Env(e) => opt_eq(h.env.as_ref(), e),
    }
}

/// The hosts the selectors give (selectors of one kind add up, kinds
/// narrow each other), and a note for each selector that names nothing.
fn select<'a>(dir: &'a Directory, sel: &[Selector], notes: &mut Vec<String>) -> Vec<&'a DirHost> {
    for s in sel {
        if !dir.hosts.iter().any(|h| matches(h, s)) {
            notes.push(match s {
                Selector::Group(g) => note_no_group(g),
                Selector::Tag(t) => note_no_tag(t),
                Selector::Env(e) => note_no_env(e),
            });
        }
    }
    let kind = |s: &Selector| match s {
        Selector::Group(_) => 0,
        Selector::Tag(_) => 1,
        Selector::Env(_) => 2,
    };
    dir.hosts
        .iter()
        .filter(|h| {
            (0..3).all(|k| {
                let of_kind: Vec<&Selector> = sel.iter().filter(|s| kind(s) == k).collect();
                of_kind.is_empty() || of_kind.iter().any(|s| matches(h, s))
            })
        })
        .collect()
}

fn learned_of<'a>(learned: &'a BTreeMap<String, String>, alias: &str) -> Option<&'a String> {
    learned
        .iter()
        .find(|(a, _)| a.eq_ignore_ascii_case(alias))
        .map(|(_, n)| n)
}

/// Every name a host is known by, as given (alias first).
fn names_of(h: &DirHost, learned: &BTreeMap<String, String>) -> Vec<String> {
    let mut v = vec![h.alias.clone()];
    v.extend(h.names.iter().cloned());
    if let Some(n) = learned_of(learned, &h.alias) {
        v.push(n.clone());
    }
    let mut seen = BTreeSet::new();
    v.retain(|n| !n.is_empty() && seen.insert(n.to_lowercase()));
    v
}

/// A name's first label, in lower case, when it has a dot.
fn short(name: &str) -> Option<String> {
    // A user part is not a host name.
    let name = name.rsplit_once('@').map_or(name, |(_, h)| h);
    let (first, _) = name.split_once('.')?;
    (!first.is_empty() && !name.starts_with('[')).then(|| first.to_lowercase())
}

/// Resolves the scope of one search (see the module's rule).
pub fn resolve(
    words: &Words,
    switches: Switches,
    choice: &Choice,
    dir: &Directory,
    learned: &BTreeMap<String, String>,
    left_out: &BTreeSet<String>,
) -> Scope {
    let mut notes = Vec::new();
    let skipped = |a: &str| {
        words.skip.iter().any(|s| s.eq_ignore_ascii_case(a))
            || left_out.iter().any(|s| s.eq_ignore_ascii_case(a))
    };
    let has_source = !words.sources.is_empty();
    let (here, service, remote_wanted) = if has_source {
        let has = |w: &SourceWord| words.sources.contains(w);
        (
            has(&SourceWord::Here) || has(&SourceWord::Local),
            has(&SourceWord::Service) || has(&SourceWord::Local),
            has(&SourceWord::Remote),
        )
    } else {
        (switches.local, switches.local, switches.remote)
    };
    let mut local = Vec::new();
    if here {
        local.push(LocalSource::Here);
    }
    if service {
        local.push(LocalSource::Service);
    }
    let selection =
        (!words.selectors.is_empty()).then(|| select(dir, &words.selectors, &mut notes));
    if (selection.is_some() || remote_wanted)
        && let Some(n) = &dir.note
    {
        notes.push(n.clone());
    }

    // The remote part, before `skip:`.
    let mut candidates: Vec<String> = Vec::new();
    match &selection {
        Some(found) => {
            let marked: Vec<&DirHost> = found.iter().copied().filter(|h| h.marked).collect();
            if remote_wanted {
                candidates.extend(marked.iter().map(|h| h.alias.clone()));
            } else if !has_source {
                let n = marked.iter().filter(|h| !skipped(&h.alias)).count();
                if n > 0 {
                    notes.push(note_turn_on(n, &words.selectors[0]));
                }
            }
        }
        None if remote_wanted && has_source => {
            candidates.extend(dir.marked().map(|h| h.alias.clone()));
        }
        None if remote_wanted => match choice {
            Choice::Nothing => notes.push(NOTE_CHOOSE.to_owned()),
            Choice::Group(g) => {
                let s = Selector::Group(g.clone());
                let found = select(dir, std::slice::from_ref(&s), &mut notes);
                candidates.extend(found.iter().filter(|h| h.marked).map(|h| h.alias.clone()));
            }
            Choice::Tag(t) => {
                let s = Selector::Tag(t.clone());
                let found = select(dir, std::slice::from_ref(&s), &mut notes);
                candidates.extend(found.iter().filter(|h| h.marked).map(|h| h.alias.clone()));
            }
            Choice::Hosts(set) => candidates.extend(
                dir.marked()
                    .filter(|h| set.iter().any(|a| a.eq_ignore_ascii_case(&h.alias)))
                    .map(|h| h.alias.clone()),
            ),
        },
        None => {}
    }
    if remote_wanted && dir.note.is_none() && dir.marked().next().is_none() {
        notes.push(NOTE_NO_MARKED.to_owned());
    }
    for w in &words.sources {
        if let SourceWord::Host(a) = w {
            if directory::alias_ok(a) {
                candidates.push(a.clone());
            } else {
                notes.push(note_not_alias(a));
            }
        }
    }
    let mut remote = Vec::new();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for a in candidates {
        if !seen.insert(a.to_lowercase()) {
            continue;
        }
        if skipped(&a) {
            out.push(a);
        } else if remote.len() < remote::MAX_SCOPE_HOSTS {
            remote.push(a);
        }
    }

    // This computer's part, narrowed by the selectors.
    let mut hosts_filter = Vec::new();
    if let Some(found) = &selection {
        let found: Vec<&DirHost> = found
            .iter()
            .copied()
            .filter(|h| !skipped(&h.alias))
            .collect();
        if found.is_empty() {
            // Never every host: nothing of this computer is read.
            local.clear();
        } else if !local.is_empty() {
            // Who else carries each short name (alias, names, learned
            // name of every host of the list).
            let mut owners: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for h in &dir.hosts {
                for n in names_of(h, learned) {
                    let key = short(&n).unwrap_or_else(|| n.to_lowercase());
                    owners
                        .entry(key)
                        .or_default()
                        .insert(h.alias.to_lowercase());
                }
            }
            let mut said = BTreeSet::new();
            let mut lower = BTreeSet::new();
            let mut cut = false;
            'hosts: for h in &found {
                let mut mine = names_of(h, learned);
                for n in names_of(h, learned) {
                    let Some(s) = short(&n) else {
                        continue;
                    };
                    let shared = owners.get(&s).is_some_and(|o| o.len() > 1);
                    if shared {
                        if said.insert(s.clone()) {
                            notes.push(note_short(&s));
                        }
                    } else {
                        mine.push(s);
                    }
                }
                for n in mine {
                    let n = query::clean(&n, query::MAX_HOST_NAME);
                    if n.is_empty() || !lower.insert(n.to_lowercase()) {
                        continue;
                    }
                    if hosts_filter.len() == query::MAX_HOSTS {
                        cut = true;
                        break 'hosts;
                    }
                    hosts_filter.push(n);
                }
            }
            if cut {
                notes.push(NOTE_NAMES_CUT.to_owned());
            }
        }
    }
    Scope {
        local,
        hosts_filter,
        remote,
        left_out: out,
        notes,
    }
}
