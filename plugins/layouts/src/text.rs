//! Every sentence the plugin shows, and what each answer of the host turns
//! into for the user. Plain text only (the host draws it). A result shows
//! in the status bar as a short line with the full sentence as its
//! tooltip.

use crabitty_plugin_sdk::Error;

/// Longest status line the host shows.
pub const MAX_LINE: usize = 48;

/// The label of the name prompt.
pub const NAME_PROMPT: &str = "Name for the layout";

/// The palette entry that brings back the windows from last time (the
/// manifest's action title).
pub const RESTORE_ENTRY: &str = "Layouts: Restore windows from last time";

/// The button that replaces a layout.
pub const REPLACE: &str = "Replace";

/// The title of the desktop notification when the layout `last` could not
/// be saved.
pub const LAST_FAILED_TITLE: &str = "The layout last was not saved";

/// What the user started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Saving the open windows.
    Save,
    /// Opening a saved layout.
    Apply,
    /// Bringing back the windows from last time.
    Restore,
    /// Listing the saved layouts.
    List,
}

/// A result for the status bar: a short line, the full sentence for its
/// tooltip, and whether it is a warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// At most [`MAX_LINE`] characters.
    pub line: String,
    /// The full sentence.
    pub sentence: String,
    /// Shown as a warning.
    pub warning: bool,
}

impl Shown {
    fn good(line: String, sentence: String) -> Self {
        Self {
            line: clip(&line),
            sentence,
            warning: false,
        }
    }

    fn bad(line: &str, sentence: String) -> Self {
        Self {
            line: clip(line),
            sentence,
            warning: true,
        }
    }
}

/// `text` cut to [`MAX_LINE`] characters, with an ellipsis when cut.
#[must_use]
pub fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_LINE {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX_LINE - 1).collect();
    out.push('\u{2026}');
    out
}

fn windows(n: u32) -> String {
    if n == 1 {
        "1 window".to_owned()
    } else {
        format!("{n} windows")
    }
}

fn plural(n: u32, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// The detail of a layout in the list to choose from.
#[must_use]
pub fn layout_detail(windows_n: u32, panes: u32, programs: u32) -> String {
    let mut s = format!("{}, {}", windows(windows_n), plural(panes, "pane", "panes"));
    if programs > 0 {
        s.push_str(&format!(
            ", starts {}",
            plural(programs, "program", "programs")
        ));
    }
    s
}

/// The question before a layout is replaced: title and detail.
#[must_use]
pub fn replace_question(name: &str) -> (String, String) {
    (
        format!("Replace the layout {name}?"),
        "A layout with this name exists already. Saving replaces it with the open windows."
            .to_owned(),
    )
}

/// The open windows were saved as `name`.
#[must_use]
pub fn saved(name: &str) -> Shown {
    Shown::good(
        format!("Saved layout {name}"),
        format!("Saved the open windows as the layout {name}."),
    )
}

/// The layout `name` opened `n` windows.
#[must_use]
pub fn applied(name: &str, n: u32) -> Shown {
    Shown::good(
        format!("Opened layout {name}"),
        format!("Opened {} from the layout {name}.", windows(n)),
    )
}

/// `n` windows from last time are coming back.
#[must_use]
pub fn restoring(n: u32) -> Shown {
    Shown::good(
        format!("Bringing back {}", windows(n)),
        format!("Bringing back {} from last time.", windows(n)),
    )
}

/// There is nothing to bring back.
#[must_use]
pub fn nothing_to_restore() -> Shown {
    Shown::good(
        "No windows from last time".to_owned(),
        "There are no windows from last time to bring back.".to_owned(),
    )
}

/// There is no saved layout to choose from.
#[must_use]
pub fn no_layouts() -> Shown {
    Shown::good(
        "No saved layouts".to_owned(),
        "You have no saved layouts yet. Use Save layout\u{2026} to save the open windows as one."
            .to_owned(),
    )
}

/// There is no open window to save.
#[must_use]
pub fn no_windows() -> Shown {
    Shown::bad(
        "Layout not saved",
        "There is no open window to save.".to_owned(),
    )
}

/// Whether a refusal of `save-layout` without overwriting means that the
/// name is taken.
#[must_use]
pub fn is_taken(e: &Error) -> bool {
    matches!(e, Error::Invalid(m) if m.contains("exists"))
}

/// A host message as the end of a sentence: no trailing dot, no control
/// character.
fn reason(m: &str) -> String {
    let m: String = m.chars().filter(|c| !c.is_control()).collect();
    m.trim().trim_end_matches('.').to_owned()
}

/// A host message as a sentence of its own.
fn as_sentence(m: &str) -> String {
    let r = reason(m);
    let mut c = r.chars();
    match c.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), c.as_str()),
        None => String::new(),
    }
}

/// What the user reads when `op` (on the layout `name`, where there is
/// one) failed with `e`.
#[must_use]
pub fn failed(op: Op, name: Option<&str>, e: &Error) -> Shown {
    let line = match op {
        Op::Save => "Layout not saved",
        Op::Apply => "Layout not opened",
        Op::Restore => "Windows not brought back",
        Op::List => "Layouts not listed",
    };
    let named = |s: &str| match name {
        Some(n) => format!("{s} {n}"),
        None => s.to_owned(),
    };
    let sentence = match e {
        Error::Denied(_) => "This plugin is not allowed to manage windows. You can allow it on \
                             the plugin's page in the settings."
            .to_owned(),
        Error::Limited => {
            "Too many requests in a short time. Try again in a few seconds.".to_owned()
        }
        Error::Cancelled => match op {
            Op::Apply => format!("{} was not opened.", named("The layout")),
            Op::Restore => "No windows were brought back.".to_owned(),
            Op::Save => format!("{} was not saved.", named("The layout")),
            Op::List => "Your layouts were not listed.".to_owned(),
        },
        Error::Gone => match (op, name) {
            (Op::Apply, Some(n)) => format!("There is no saved layout named {n}."),
            _ => "A window closed while this was being done. Try again.".to_owned(),
        },
        Error::Invalid(_) if op == Op::Save && is_taken(e) && name.is_some() => {
            format!("{} exists already.", named("A layout named"))
        }
        Error::Invalid(m) => {
            let s = as_sentence(m);
            if s.is_empty() {
                "The request was refused.".to_owned()
            } else {
                s
            }
        }
        Error::Unsupported(m) => {
            let r = reason(m);
            if r.is_empty() {
                "This is not possible here.".to_owned()
            } else {
                format!("This is not possible here: {r}.")
            }
        }
        Error::Quota | Error::Other(_) => {
            let r = match e {
                Error::Other(m) => reason(m),
                _ => String::new(),
            };
            let head = match op {
                Op::Save => named("The layout") + " could not be saved",
                Op::Apply => named("The layout") + " could not be opened",
                Op::Restore => "The windows from last time could not be brought back".to_owned(),
                Op::List => "Your layouts could not be listed".to_owned(),
            };
            if r.is_empty() {
                format!("{head}.")
            } else {
                format!("{head}: {r}.")
            }
        }
    };
    Shown::bad(line, sentence)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(s: &str) {
        assert!(!s.is_empty());
        assert!(!s.chars().any(char::is_control), "{s:?}");
        for word in [
            "windows.manage",
            "windows.read",
            "error",
            "denied",
            "limited",
        ] {
            assert!(!s.contains(word), "{s:?} holds {word:?}");
        }
    }

    fn sentence(s: &str) {
        plain(s);
        assert!(s.ends_with('.'), "{s:?}");
        assert!(!s.ends_with(".."), "{s:?}");
        assert!(s.chars().next().is_some_and(char::is_uppercase), "{s:?}");
    }

    #[test]
    fn each_host_error_becomes_a_plain_sentence() {
        let errors = [
            Error::Denied("windows.manage".into()),
            Error::Invalid(
                "a name has 1 to 64 letters, digits, dots, underscores and dashes, and does \
                 not start with a dot or a dash"
                    .into(),
            ),
            Error::Invalid("a layout with this name exists already".into()),
            Error::Invalid(String::new()),
            Error::Gone,
            Error::Limited,
            Error::Quota,
            Error::Cancelled,
            Error::Unsupported("windows cannot be opened or placed for plugins here".into()),
            Error::Unsupported(String::new()),
            Error::Other("the window did not answer".into()),
            Error::Other("the layout could not be written.".into()),
            Error::Other(String::new()),
        ];
        for op in [Op::Save, Op::Apply, Op::Restore, Op::List] {
            for name in [None, Some("work")] {
                for e in &errors {
                    let s = failed(op, name, e);
                    assert!(s.warning);
                    sentence(&s.sentence);
                    plain(&s.line);
                    assert!(s.line.chars().count() <= MAX_LINE);
                }
            }
        }
    }

    #[test]
    fn the_sentences_say_what_happened() {
        let s = |op, name, e: Error| failed(op, name, &e).sentence;
        assert_eq!(
            s(Op::Apply, Some("work"), Error::Gone),
            "There is no saved layout named work."
        );
        assert_eq!(
            s(Op::Apply, Some("dev"), Error::Cancelled),
            "The layout dev was not opened."
        );
        assert_eq!(
            s(
                Op::Save,
                Some("work"),
                Error::Invalid("a layout with this name exists already".into())
            ),
            "A layout named work exists already."
        );
        assert_eq!(
            s(
                Op::Save,
                Some("x"),
                Error::Invalid("a name has 1 to 64 letters".into())
            ),
            "A name has 1 to 64 letters."
        );
        assert_eq!(
            s(
                Op::Save,
                Some("work"),
                Error::Other("the layout could not be written".into())
            ),
            "The layout work could not be saved: the layout could not be written."
        );
        assert_eq!(
            s(
                Op::Restore,
                None,
                Error::Other("the window did not answer".into())
            ),
            "The windows from last time could not be brought back: the window did not answer."
        );
        assert_eq!(
            s(
                Op::Apply,
                Some("w"),
                Error::Unsupported("windows cannot be opened here".into())
            ),
            "This is not possible here: windows cannot be opened here."
        );
        assert!(s(Op::Save, None, Error::Limited).contains("Try again in a few seconds"));
        assert!(s(Op::List, None, Error::Denied("windows.read".into())).contains("allow it"));
        // A control character from the host does not reach the screen.
        assert_eq!(
            s(Op::List, None, Error::Other("bad\u{1b}[2Jthing\n".into())),
            "Your layouts could not be listed: bad[2Jthing."
        );
    }

    #[test]
    fn taken_is_told_apart_from_other_refusals() {
        assert!(is_taken(&Error::Invalid(
            "a layout with this name exists already".into()
        )));
        assert!(!is_taken(&Error::Invalid(
            "a name has 1 to 64 letters".into()
        )));
        assert!(!is_taken(&Error::Other("exists".into())));
        assert!(!is_taken(&Error::Gone));
    }

    #[test]
    fn results_read_well_and_fit_the_status_bar() {
        assert_eq!(saved("work").line, "Saved layout work");
        assert_eq!(
            saved("work").sentence,
            "Saved the open windows as the layout work."
        );
        assert_eq!(
            applied("dev", 1).sentence,
            "Opened 1 window from the layout dev."
        );
        assert_eq!(
            applied("dev", 3).sentence,
            "Opened 3 windows from the layout dev."
        );
        assert_eq!(restoring(2).line, "Bringing back 2 windows");
        assert_eq!(
            restoring(1).sentence,
            "Bringing back 1 window from last time."
        );
        let long = "a".repeat(64);
        for s in [
            saved(&long),
            applied(&long, 2),
            restoring(99),
            nothing_to_restore(),
            no_layouts(),
            no_windows(),
        ] {
            assert!(s.line.chars().count() <= MAX_LINE, "{:?}", s.line);
            plain(&s.line);
            sentence(&s.sentence);
        }
        assert!(saved(&long).line.ends_with('\u{2026}'));
        assert!(!nothing_to_restore().warning && no_windows().warning);
        sentence(&replace_question("work").1);
        assert_eq!(replace_question("work").0, "Replace the layout work?");
    }

    #[test]
    fn layout_details_count_windows_panes_and_programs() {
        assert_eq!(layout_detail(1, 1, 0), "1 window, 1 pane");
        assert_eq!(layout_detail(2, 5, 0), "2 windows, 5 panes");
        assert_eq!(
            layout_detail(1, 2, 1),
            "1 window, 2 panes, starts 1 program"
        );
        assert_eq!(
            layout_detail(3, 6, 4),
            "3 windows, 6 panes, starts 4 programs"
        );
    }

    #[test]
    fn clip_counts_characters_not_bytes() {
        assert_eq!(clip("short"), "short");
        let exact = "é".repeat(MAX_LINE);
        assert_eq!(clip(&exact), exact);
        let over = "é".repeat(MAX_LINE + 1);
        let c = clip(&over);
        assert_eq!(c.chars().count(), MAX_LINE);
        assert!(c.ends_with('\u{2026}'));
    }
}
