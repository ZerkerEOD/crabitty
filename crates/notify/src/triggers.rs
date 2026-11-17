//! Output triggers (spec 13.3): `[[notify.trigger]]` regexes matched
//! against completed lines (SGR stripped by the caller), raising
//! `output.matched`.
//!
//! Matching uses the `regex` crate (linear time in the line's length),
//! each regex compiled with a 64 KiB size limit; lines are cut to 4 KiB.
//! The cooldown per trigger and pane is kept in [`crate::Cooldowns`]
//! ([`crate::Cooldowns::allow_trigger`]) by the caller, since matching
//! runs without state on the bus thread.

use std::time::Duration;

use crate::glob::Glob;
use crate::rules::{Diags, entries, entry_name, get_cooldown};

/// Most triggers (13.3).
pub const MAX_TRIGGERS: usize = 32;
/// Longest line matched, bytes (13.3).
pub const LINE_MAX: usize = 4096;
/// Compiled size limit of one regex (13.3).
pub const REGEX_SIZE_LIMIT: usize = 64 << 10;
/// Longest regex source, bytes (our choice).
pub const REGEX_SOURCE_MAX: usize = 4096;
/// Longest excerpt, bytes (12.2).
pub const EXCERPT_MAX: usize = 256;
/// Bytes of context kept before a match in a long line (our choice).
const EXCERPT_LEAD: usize = 64;

/// A completed line matched a trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerMatch {
    /// The trigger's name.
    pub trigger: String,
    /// The matched excerpt (at most 256 B, untrusted).
    pub excerpt: String,
}

#[derive(Clone, Debug)]
struct Trigger {
    name: String,
    regex: regex::Regex,
    session: Option<Glob>,
    cooldown: Duration,
}

/// The compiled `[[notify.trigger]]` entries (at most 32).
#[derive(Clone, Debug, Default)]
pub struct TriggerSet {
    triggers: Vec<Trigger>,
}

fn parse_trigger(t: &toml::Table, name: String) -> Result<Trigger, String> {
    if let Some(k) = t
        .keys()
        .find(|k| !["name", "regex", "panes", "cooldown"].contains(&k.as_str()))
    {
        return Err(format!("unknown key `{}`", crate::event::sanitize(k, 64)));
    }
    let src = t
        .get("regex")
        .and_then(toml::Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= REGEX_SOURCE_MAX)
        .ok_or("`regex` must be a regular expression of 1 to 4096 bytes")?;
    let regex = regex::RegexBuilder::new(src)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(256 << 10)
        .nest_limit(64)
        .build()
        .map_err(|e| {
            format!(
                "`regex` does not compile: {}",
                crate::event::sanitize(&e.to_string(), 200)
            )
        })?;
    let session = match t.get("panes") {
        None => None,
        Some(toml::Value::Table(p)) => {
            if let Some(k) = p.keys().find(|k| k.as_str() != "session_name") {
                return Err(format!(
                    "unknown `panes` filter `{}`",
                    crate::event::sanitize(k, 64)
                ));
            }
            Some(
                p.get("session_name")
                    .and_then(toml::Value::as_str)
                    .and_then(Glob::new)
                    .ok_or("`panes.session_name` must be a glob of at most 256 bytes")?,
            )
        }
        Some(_) => return Err("`panes` must be a table".into()),
    };
    Ok(Trigger {
        name,
        regex,
        session,
        cooldown: Duration::from_millis(get_cooldown(t)?),
    })
}

/// Cuts `s` to at most `max` bytes at a character boundary.
fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

impl TriggerSet {
    /// Parses `[notify]`'s `trigger` array (as [`crate::RuleSet::load`]
    /// does); returns the set and how many entries were left out.
    pub(crate) fn parse(t: &toml::Table, d: &mut Diags) -> (Self, usize) {
        let mut triggers: Vec<Trigger> = Vec::new();
        let mut rejected = 0;
        for (i, e) in entries(t, "trigger", d, &mut rejected)
            .into_iter()
            .enumerate()
        {
            let name = match entry_name(e) {
                Ok(n) => n,
                Err(m) => {
                    d.push(None, format!("trigger {}: {m}", i + 1));
                    rejected += 1;
                    continue;
                }
            };
            if triggers.len() >= MAX_TRIGGERS {
                d.push(Some(&name), format!("more than {MAX_TRIGGERS} triggers"));
                rejected += 1;
                continue;
            }
            if triggers.iter().any(|x| x.name == name) {
                d.push(Some(&name), "a trigger of this name is already defined");
                rejected += 1;
                continue;
            }
            match parse_trigger(e, name.clone()) {
                Ok(x) => triggers.push(x),
                Err(m) => {
                    d.push(Some(&name), m);
                    rejected += 1;
                }
            }
        }
        (Self { triggers }, rejected)
    }

    /// Parses `[notify]`'s `trigger` array alone.
    #[must_use]
    pub fn load(t: &toml::Table) -> (Self, Vec<crate::Diagnostic>) {
        let mut d = Diags::default();
        let (s, _) = Self::parse(t, &mut d);
        (s, d.finish())
    }

    /// Number of triggers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.triggers.len()
    }

    /// Whether there is none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.triggers.is_empty()
    }

    /// The cooldown of trigger `name` (zero for an unknown name).
    #[must_use]
    pub fn cooldown(&self, name: &str) -> Duration {
        self.triggers
            .iter()
            .find(|t| t.name == name)
            .map_or(Duration::ZERO, |t| t.cooldown)
    }

    /// Whether any trigger could apply to a pane of `session_name` (the
    /// pane's IO thread pays one atomic load when none does).
    #[must_use]
    pub fn applies(&self, session_name: &str) -> bool {
        self.triggers
            .iter()
            .any(|t| t.session.as_ref().is_none_or(|g| g.matches(session_name)))
    }

    /// Matches one completed line (SGR stripped; cut to 4 KiB). The
    /// excerpt is the sanitised line, or for a long line up to 256 bytes
    /// starting a little before the match.
    #[must_use]
    pub fn matches(&self, session_name: &str, line: &str) -> Vec<TriggerMatch> {
        let line = clip(line, LINE_MAX);
        let mut out = Vec::new();
        for t in &self.triggers {
            if t.session.as_ref().is_some_and(|g| !g.matches(session_name)) {
                continue;
            }
            let Some(m) = t.regex.find(line) else {
                continue;
            };
            let clean_len_ok = line.len() <= EXCERPT_MAX;
            let from = if clean_len_ok {
                0
            } else {
                let mut s = m.start().saturating_sub(EXCERPT_LEAD);
                while !line.is_char_boundary(s) {
                    s -= 1;
                }
                s
            };
            out.push(TriggerMatch {
                trigger: t.name.clone(),
                excerpt: crate::event::sanitize(&line[from..], EXCERPT_MAX),
            });
        }
        out
    }
}
