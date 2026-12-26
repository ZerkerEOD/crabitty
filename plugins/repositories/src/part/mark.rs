//! What the branch mark says: from the facts the host gives about a pane's
//! repository to a status item. Pure text; nothing here asks for anything.

use crabitty_plugin_rpc::own::{RepositoryState, StatusIcon, why_not};

/// Most characters of the text beside the icon (the host's limit).
pub const SHORT: usize = 12;
/// Most characters of the whole text (the host's limit).
pub const TEXT: usize = 48;
/// Characters of a commit that stand for it.
const COMMIT: usize = 7;
/// Most characters of a name or a folder in the tooltip, which has room for
/// 256 altogether.
const NAMED: usize = 44;

/// How the item is coloured (`ui.tone`; the value is the case's index).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Nothing to do.
    Normal = 0,
    /// Files have changed, or something did not open.
    Warning = 2,
    /// Files conflict.
    Error = 3,
}

/// A status item as it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// The icon.
    pub icon: StatusIcon,
    /// The text beside the icon.
    pub short: Option<String>,
    /// The text where words are shown instead of icons.
    pub text: String,
    /// Shown while the pointer rests on it.
    pub tooltip: String,
    /// The action a press runs.
    pub action: String,
    /// The colour.
    pub tone: Tone,
}

/// `s` in at most `max` characters, cut in the middle with `…`.
#[must_use]
pub fn cut(s: &str, max: usize) -> String {
    let all: Vec<char> = s.chars().collect();
    if all.len() <= max {
        return s.to_owned();
    }
    let keep = max.saturating_sub(1);
    let (head, tail) = (keep - keep / 2, keep / 2);
    let mut out: String = all[..head].iter().collect();
    out.push('\u{2026}');
    out.extend(&all[all.len() - tail..]);
    out
}

/// One line without what a terminal or a menu could take for more than
/// text. The host cleans what it shows; this keeps the counts right.
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn count(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Why only the branch is shown.
fn reason(why: Option<&str>) -> &'static str {
    match why {
        Some(why_not::SETTINGS) => {
            "This repository has settings of its own that may run programs, so only its branch \
             is shown. Open Repositories to read it."
        }
        Some(why_not::NO_GIT) => "Git was not found on this computer, so only the branch is shown.",
        Some(why_not::TIMED_OUT) => "Git did not answer in time, so only the branch is shown.",
        _ => "Git could not read this repository, so only the branch is shown.",
    }
}

/// The mark for a repository.
#[must_use]
pub fn of(s: &RepositoryState) -> Shown {
    let branch = s.branch.as_deref().map(clean).filter(|b| !b.is_empty());
    let commit: Option<String> = s
        .commit
        .as_deref()
        .map(|c| clean(c).chars().take(COMMIT).collect())
        .filter(|c: &String| !c.is_empty());
    let name = branch.clone().or_else(|| commit.clone());

    let changes = s
        .staged
        .saturating_add(s.changed)
        .saturating_add(s.untracked)
        .saturating_add(s.conflicts);
    let (ahead, behind) = (s.ahead.unwrap_or(0), s.behind.unwrap_or(0));
    let mut signs = String::new();
    if s.state_read {
        for (sign, n) in [('~', changes), ('\u{2191}', ahead), ('\u{2193}', behind)] {
            if n > 0 {
                signs.push_str(&format!(" {sign}{n}"));
            }
        }
    }
    let room = TEXT.saturating_sub(signs.chars().count());
    let shown = name.as_deref().unwrap_or("branch not known");
    let text = format!("{}{signs}", cut(shown, room));

    let at = match (&branch, &commit) {
        (Some(b), _) => format!("Branch {}", cut(b, NAMED)),
        (None, Some(c)) => format!("At commit {c}, on no branch,"),
        (None, None) => "The branch could not be read".to_owned(),
    };
    let mut tip = format!("{at} in {}", cut(&clean(&s.root), NAMED));
    if s.state_read {
        if let Some(f) = s.follows.as_deref().map(clean).filter(|f| !f.is_empty()) {
            tip.push_str(&format!(", follows {}", cut(&f, NAMED)));
        }
        tip.push('.');
        let mut facts: Vec<String> = Vec::new();
        for (n, one, many) in [
            (s.conflicts, "conflict", "conflicts"),
            (s.staged, "staged", "staged"),
            (s.changed, "changed", "changed"),
            (s.untracked, "untracked", "untracked"),
        ] {
            if n > 0 {
                facts.push(count(n, one, many));
            }
        }
        if facts.is_empty() {
            facts.push("no changes".to_owned());
        }
        if ahead > 0 {
            facts.push(format!("{ahead} not pushed"));
        }
        if behind > 0 {
            facts.push(format!("{behind} behind"));
        }
        let mut facts = facts.join(", ");
        // Only a letter of ours: the first word is never a name.
        if let Some(first) = facts.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        tip.push_str(&format!(" {facts}."));
    } else {
        tip.push_str(". ");
        tip.push_str(reason(s.why_not.as_deref()));
    }

    Shown {
        icon: StatusIcon::Branch,
        short: name.map(|n| cut(&n, SHORT)),
        text,
        tooltip: tip,
        action: format!("open:{}", s.root),
        tone: match (s.state_read, s.conflicts, changes) {
            (true, 1.., _) => Tone::Error,
            (true, 0, 1..) => Tone::Warning,
            _ => Tone::Normal,
        },
    }
}

/// The item that says why the screen did not open.
#[must_use]
pub fn refused(why: &str) -> Shown {
    let why = clean(why);
    let why = why.trim_end_matches('.');
    let mut tooltip = "Repositories did not open".to_owned();
    if !why.is_empty() {
        tooltip.push_str(": ");
        tooltip.push_str(why);
    }
    tooltip.push('.');
    Shown {
        icon: StatusIcon::Alert,
        short: Some("not opened".to_owned()),
        text: "Repositories did not open".to_owned(),
        tooltip,
        action: "open".to_owned(),
        tone: Tone::Warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> RepositoryState {
        RepositoryState {
            root: "/w/one".into(),
            branch: Some("main".into()),
            follows: Some("origin/main".into()),
            ahead: Some(0),
            behind: Some(0),
            state_read: true,
            ..RepositoryState::default()
        }
    }

    // Broken, a clean repository would look like one with work in it, or
    // a press on the mark would open the screen somewhere else.
    #[test]
    fn a_clean_repository_is_its_branch_alone() {
        let m = of(&state());
        assert_eq!(
            (m.text.as_str(), m.short.as_deref()),
            ("main", Some("main"))
        );
        assert_eq!((m.icon, m.tone), (StatusIcon::Branch, Tone::Normal));
        assert_eq!(m.action, "open:/w/one");
        assert_eq!(
            m.tooltip,
            "Branch main in /w/one, follows origin/main. No changes."
        );
    }

    // Broken, one kind of change would be missing from the number, or the
    // worst of them would not decide the colour.
    #[test]
    fn signs_and_the_worst_of_them() {
        let mut s = RepositoryState {
            staged: 1,
            changed: 2,
            untracked: 4,
            ahead: Some(2),
            behind: Some(3),
            ..state()
        };
        let m = of(&s);
        assert_eq!(m.text, "main ~7 \u{2191}2 \u{2193}3");
        assert_eq!(m.tone, Tone::Warning);
        assert!(
            m.tooltip
                .ends_with("1 staged, 2 changed, 4 untracked, 2 not pushed, 3 behind."),
            "{}",
            m.tooltip
        );
        s.conflicts = 1;
        let m = of(&s);
        assert_eq!(m.text, "main ~8 \u{2191}2 \u{2193}3");
        assert_eq!(m.tone, Tone::Error);
        // Commits alone are no changes.
        let m = of(&RepositoryState {
            ahead: Some(1),
            ..state()
        });
        assert_eq!((m.text.as_str(), m.tone), ("main \u{2191}1", Tone::Normal));
        // Numbers a hostile repository could reach do not overflow.
        let m = of(&RepositoryState {
            changed: u32::MAX,
            untracked: u32::MAX,
            ..state()
        });
        assert!(m.text.contains(&u32::MAX.to_string()));
    }

    // Broken, a long branch would push the signs out of the text, or be
    // cut where two branches of one kind look the same.
    #[test]
    fn long_names_are_cut_in_the_middle() {
        assert_eq!(cut("feature/login-form", 12), "featur\u{2026}-form");
        assert_eq!(cut("exactly-12-c", 12), "exactly-12-c");
        assert_eq!(cut("abc", 1), "\u{2026}");
        let m = of(&RepositoryState {
            branch: Some("b".repeat(300)),
            changed: 3,
            ..state()
        });
        assert_eq!(m.text.chars().count(), TEXT);
        assert!(m.text.ends_with(" ~3"));
        assert_eq!(m.short.unwrap().chars().count(), SHORT);
        // The longest tooltip keeps within the host's 256 characters.
        let long = RepositoryState {
            root: format!("/{}", "r".repeat(4000)),
            branch: Some("b".repeat(256)),
            follows: Some("f".repeat(256)),
            staged: 1000,
            changed: 1000,
            untracked: 1000,
            conflicts: 1000,
            ..state()
        };
        assert!(of(&long).tooltip.chars().count() <= 256);
        let unread = RepositoryState {
            state_read: false,
            why_not: Some(why_not::SETTINGS.into()),
            ..long
        };
        assert!(of(&unread).tooltip.chars().count() <= 256);
    }

    // Broken, a commit without a branch would show nothing, or all of its
    // characters.
    #[test]
    fn a_detached_commit_is_seven_characters() {
        let m = of(&RepositoryState {
            branch: None,
            commit: Some("0123456789ab".into()),
            ..state()
        });
        assert_eq!(m.short.as_deref(), Some("0123456"));
        assert!(m.tooltip.starts_with("At commit 0123456, on no branch, in"));
        let m = of(&RepositoryState {
            branch: None,
            ..state()
        });
        assert_eq!((m.short, m.text.as_str()), (None, "branch not known"));
    }

    // Broken, a repository that was not read would look clean without a
    // word about it, or show numbers nobody counted.
    #[test]
    fn a_state_not_read_says_why() {
        for (why, part) in [
            (Some(why_not::SETTINGS), "settings of its own that may run"),
            (Some(why_not::NO_GIT), "Git was not found"),
            (Some(why_not::FAILED), "could not read"),
            (Some(why_not::TIMED_OUT), "in time"),
            (Some("later-reason"), "could not read"),
            (None, "could not read"),
        ] {
            let m = of(&RepositoryState {
                state_read: false,
                why_not: why.map(str::to_owned),
                changed: 9,
                conflicts: 9,
                ahead: Some(9),
                ..state()
            });
            assert_eq!((m.text.as_str(), m.tone), ("main", Tone::Normal));
            assert!(m.tooltip.contains(part), "{why:?}: {}", m.tooltip);
        }
    }

    // Broken, control characters of a hostile branch would reach the item.
    #[test]
    fn names_are_one_clean_line() {
        let m = of(&RepositoryState {
            branch: Some("a\u{1b}[2J\nb".into()),
            ..state()
        });
        assert_eq!(m.text, "a[2J b");
        assert!(!m.tooltip.chars().any(char::is_control));
        let r = refused("no\nroom.");
        assert_eq!(r.tooltip, "Repositories did not open: no room.");
        assert_eq!(refused(" ").tooltip, "Repositories did not open.");
    }
}
