//! Bodies of this side's fuzz targets: the three answers that come as JSON
//! lines, and the kept answers. Each checks what the parser promises, not
//! only that it does not panic. Replayed on the stable toolchain by
//! `tests/read_fuzz_replay.rs`.

use super::{paths, text};
use crate::model::ReadState;
use crate::others::{self, Told};
use crate::store::{github, keep};

fn shown(s: &str, max: usize) {
    assert!(s.chars().count() <= max);
    assert!(!s.chars().any(text::is_hidden));
}

fn sentence<T>(t: &Told<T>) {
    if let Told::Not(s) = t {
        assert!(!s.is_empty());
        shown(s, text::SUBJECT);
    }
}

fn argv(a: &[String]) {
    assert!(!a.is_empty() && text::is_word(&a[0]));
    assert!(!a[0].contains(['/', '\\']) && !a[0].starts_with('-'));
}

/// `runs_lines`: the answer of `agents runs --json`.
pub fn runs_lines(data: &[u8]) {
    let t = others::parse_runs(data);
    sentence(&t);
    if let Told::Whole(r) = t {
        for r in &r.runs {
            assert!(text::is_word(&r.fact.agent) && r.fact.cwd.is_absolute());
            shown(&r.fact.title, text::NAME);
            if let Some(a) = &r.fact.resume {
                argv(a);
            }
        }
        let count = r.runs.len();
        let mut known = Vec::new();
        others::merge(&mut known, r.runs);
        assert!(known.len() <= count);
    }
}

/// `agents_lines`: the answer of `agents list --json`.
pub fn agents_lines(data: &[u8]) {
    let t = others::parse_agents(data);
    sentence(&t);
    if let Told::Whole(agents) = t {
        for a in agents {
            shown(&a.title, text::NAME);
            argv(&a.argv);
        }
    }
}

/// `history_lines`: the answer of `history search --json`.
pub fn history_lines(data: &[u8]) {
    let t = others::parse_commands(data, Some("here"));
    sentence(&t);
    if let Told::Whole(all) = t {
        assert!(all.is_sorted_by_key(|c| std::cmp::Reverse(c.fact.at_ms)));
        for c in all {
            assert!(c.cwd.is_absolute());
            shown(&c.fact.command, text::SUBJECT);
        }
    }
}

/// `kept_answers`: `cache-1.json` and `trusted-1.json` in the state
/// folder, and the two answers of `gh`. The first byte selects which.
pub fn kept_answers(data: &[u8]) {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    match which % 4 {
        0 => {
            let Some(rows) = keep::parse(rest) else {
                return;
            };
            for k in &rows {
                assert!(k.path.is_absolute());
                assert_eq!(paths::tidy(&k.path), k.path);
                assert!(matches!(k.facts.read, ReadState::Kept(_)));
                // Sums over the counts never run over.
                let _ = k.facts.has_changes();
                if let Some(g) = &k.facts.github {
                    assert!(github::is_name(g));
                }
            }
            // What was read is written and read the same.
            let again = keep::text_of(&rows);
            assert_eq!(keep::parse(&again).as_deref(), Some(&rows[..]));
        }
        1 => {
            let _ = keep::Trusted::parse(rest);
        }
        2 => {
            for p in github::parse_pulls(rest).unwrap_or_default() {
                shown(&p.title, text::SUBJECT);
                shown(&p.branch, text::BRANCH);
            }
        }
        _ => {
            if let Some(Some(r)) = github::parse_run(rest) {
                shown(&r.workflow, text::NAME);
            }
        }
    }
}
