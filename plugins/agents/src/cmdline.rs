//! Command lines: the program a typed one starts, and the ones that start
//! or resume an agent.

use crate::sanitize;
use crate::schema::Agent;

/// Longest program name of the `also_count` setting.
pub const MAX_NAME: usize = 32;

/// Whether `s` may name a program of the `also_count` setting: 1 to
/// [`MAX_NAME`] of `[A-Za-z0-9._-]`.
pub fn valid_program(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_NAME
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The program a typed command line starts: the base name of its first
/// word, without `.exe`, `.cmd` or `.bat`. The rest of the line is not
/// looked at. `None` when the first word is no program name (a variable
/// set for one command, a bracket, a line that is empty).
pub fn program_of(line: &str) -> Option<&str> {
    let mut line = line.trim_start();
    // PowerShell runs a quoted path with `&`.
    if let Some(rest) = line.strip_prefix('&') {
        line = rest.trim_start();
    }
    let word = match line.chars().next()? {
        q @ ('"' | '\'') => line[1..].split(q).next()?,
        _ => line.split(char::is_whitespace).next()?,
    };
    let base = word.rsplit(['/', '\\']).next()?;
    let base = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|e| {
            let cut = base.len().checked_sub(e.len())?;
            (base.is_char_boundary(cut) && base[cut..].eq_ignore_ascii_case(e))
                .then(|| &base[..cut])
        })
        .unwrap_or(base);
    valid_program(base).then_some(base)
}

/// Whether two program names are the same on this system (Windows does
/// not tell capitals apart).
pub fn same_program(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Whether a session id may stand in a command line: a plain id that does
/// not start like an option.
pub fn resumable_id(id: &str) -> bool {
    sanitize::valid_session_id(id)
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !crate::registry::is_placeholder(id)
}

/// The command line that resumes session `id`; `None` for an agent
/// without one and for an id that may not stand in a command line.
pub fn resume_argv(agent: Agent, id: &str) -> Option<Vec<String>> {
    if !resumable_id(id) {
        return None;
    }
    let words: Vec<String> = match agent {
        Agent::Claude => vec!["--resume".into(), id.into()],
        Agent::Codex => vec!["resume".into(), id.into()],
        Agent::Copilot => vec![format!("--resume={id}")],
        Agent::Antigravity => vec!["--conversation".into(), id.into()],
        Agent::Opencode | Agent::Other => return None,
    };
    let mut argv = vec![agent.name().to_owned()];
    argv.extend(words);
    Some(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, a typed agent would be missed for its path, its quotes or
    /// its ending, or another program would be taken for one.
    #[test]
    fn the_first_word_names_the_program() {
        for (line, want) in [
            ("claude", Some("claude")),
            ("  claude --resume x", Some("claude")),
            ("/usr/local/bin/codex exec 'rm -rf /'", Some("codex")),
            (r"\claude", Some("claude")),
            (r"C:\Users\u\bin\agy.EXE -c", Some("agy")),
            (
                r#"& "C:\Program Files\x\copilot.cmd" -p hi"#,
                Some("copilot"),
            ),
            ("'opencode' .", Some("opencode")),
            ("claude\n--x", Some("claude")),
            ("claude.exe.bak", Some("claude.exe.bak")),
            ("X=1 claude", None),
            ("$(claude)", None),
            ("(claude)", None),
            ("", None),
            ("   ", None),
            ("\"", None),
            ("/", None),
            (".exe", None),
            ("caf\u{e9}", None),
        ] {
            assert_eq!(program_of(line), want, "{line:?}");
        }
        assert_eq!(program_of(&"a".repeat(MAX_NAME + 1)), None);
    }

    /// Broken, a resume would run the wrong words, one that starts like an
    /// option would reach a program as an option, or an agent without a
    /// resume would be offered one.
    #[test]
    fn resume_command_lines() {
        let of = |a, id| resume_argv(a, id).map(|v| v.join(" "));
        assert_eq!(
            of(Agent::Claude, "a1").as_deref(),
            Some("claude --resume a1")
        );
        assert_eq!(of(Agent::Codex, "a1").as_deref(), Some("codex resume a1"));
        assert_eq!(
            of(Agent::Copilot, "a1").as_deref(),
            Some("copilot --resume=a1")
        );
        assert_eq!(
            of(Agent::Antigravity, "a1").as_deref(),
            Some("agy --conversation a1")
        );
        assert_eq!(of(Agent::Opencode, "a1"), None);
        assert_eq!(of(Agent::Other, "a1"), None);
        for bad in ["", "--yolo", "-c", "pane-7", "pid-9", "a b", "../x"] {
            assert_eq!(of(Agent::Claude, bad), None, "{bad:?}");
        }
    }
}
