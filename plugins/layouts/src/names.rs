//! Layout names, checked before any call: the host refuses the same names,
//! but a sentence that says what is wrong is better than its refusal.
//!
//! A name has 1 to 64 ASCII letters, digits, dots, underscores and dashes,
//! and does not start with a dot or a dash (so it is never a path and never
//! looks like an option).

/// The layout the plugin keeps up to date when the setting asks for it.
pub const LAST: &str = "last";

/// Longest name, in bytes (all of them ASCII).
pub const MAX_NAME: usize = 64;

/// Why a typed name cannot name a layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameProblem {
    /// Nothing but spaces was typed.
    Empty,
    /// More than [`MAX_NAME`] characters.
    TooLong,
    /// It starts with a dot or a dash.
    Leading,
    /// It holds a character other than a letter, a digit, `.`, `_`, `-`.
    Character(char),
}

impl NameProblem {
    /// What the user reads above the name prompt when they try again.
    #[must_use]
    pub fn sentence(self) -> String {
        match self {
            Self::Empty => "Type a name for the layout.".to_owned(),
            Self::TooLong => format!("A layout name has at most {MAX_NAME} characters."),
            Self::Leading => "A layout name cannot start with a dot or a dash.".to_owned(),
            Self::Character(' ') => {
                "A layout name cannot hold spaces. Use letters, digits, dots, dashes and \
                 underscores."
                    .to_owned()
            }
            Self::Character(c) if c.is_control() => {
                "A layout name can hold only letters, digits, dots, dashes and underscores."
                    .to_owned()
            }
            Self::Character(c) => format!(
                "A layout name cannot hold \u{201c}{c}\u{201d}. Use letters, digits, dots, \
                 dashes and underscores."
            ),
        }
    }
}

/// The name in `typed` (spaces around it removed), or why it cannot name
/// a layout.
pub fn check_name(typed: &str) -> Result<&str, NameProblem> {
    let name = typed.trim();
    if name.is_empty() {
        return Err(NameProblem::Empty);
    }
    if let Some(c) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    {
        return Err(NameProblem::Character(c));
    }
    if name.len() > MAX_NAME {
        return Err(NameProblem::TooLong);
    }
    if name.starts_with(['.', '-']) {
        return Err(NameProblem::Leading);
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn good_names_pass_with_the_spaces_around_them_removed() {
        for (typed, name) in [
            ("work", "work"),
            ("  work  ", "work"),
            ("dev.2", "dev.2"),
            ("a_b-c", "a_b-c"),
            ("X", "X"),
            (LAST, LAST),
        ] {
            assert_eq!(check_name(typed), Ok(name), "{typed:?}");
        }
        let longest = "a".repeat(MAX_NAME);
        assert_eq!(check_name(&longest), Ok(longest.as_str()));
    }

    #[test]
    fn bad_names_say_what_is_wrong() {
        assert_eq!(check_name(""), Err(NameProblem::Empty));
        assert_eq!(check_name("   "), Err(NameProblem::Empty));
        assert_eq!(
            check_name(&"a".repeat(MAX_NAME + 1)),
            Err(NameProblem::TooLong)
        );
        for typed in [".hidden", "..", "-x", "--force"] {
            assert_eq!(check_name(typed), Err(NameProblem::Leading), "{typed:?}");
        }
        for (typed, c) in [
            ("my work", ' '),
            ("a/b", '/'),
            ("../etc", '/'),
            ("café", 'é'),
            ("a\u{202e}b", '\u{202e}'),
            ("a\\b", '\\'),
        ] {
            assert_eq!(
                check_name(typed),
                Err(NameProblem::Character(c)),
                "{typed:?}"
            );
        }
        // A path is never a name, whatever comes first.
        assert!(check_name("/tmp/x").is_err());
        assert!(check_name("work.toml/").is_err());
    }

    #[test]
    fn every_problem_has_a_plain_sentence() {
        for p in [
            NameProblem::Empty,
            NameProblem::TooLong,
            NameProblem::Leading,
            NameProblem::Character(' '),
            NameProblem::Character('/'),
            NameProblem::Character('\u{7}'),
        ] {
            let s = p.sentence();
            assert!(s.ends_with('.'), "{s}");
            assert!(s.chars().next().is_some_and(char::is_uppercase), "{s}");
            assert!(!s.chars().any(char::is_control), "{s:?}");
        }
        assert!(
            NameProblem::Character('/')
                .sentence()
                .contains("\u{201c}/\u{201d}")
        );
    }
}
