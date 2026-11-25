//! Event-bus type patterns (remote-sessions spec 12 and 16.2): the scope of
//! `events.read:<patterns>`, the arguments of `events2.subscribe`, and the
//! `onEvent:<pattern>` activation event. One grammar for all three, so the
//! host checks a subscription against the grant with [`covers`].
//!
//! A pattern is an event type (`command.finished`,
//! `plugin:dev.example.x/done`) or a prefix ending in `*` (`command.*`,
//! `plugin:dev.example.x/*`, `*`): 1 to [`MAX_PATTERN`] bytes of `a-z`,
//! `0-9`, `.`, `-`, `_`, `:`, `/`, with `*` only as the last byte.

/// Longest pattern or event type.
pub const MAX_PATTERN: usize = 128;
/// Most patterns in one subscription or one capability.
pub const MAX_PATTERNS: usize = 32;
/// Longest name a plugin passes to `events2.emit` (the part after
/// `plugin:<id>/`).
pub const MAX_EMIT_NAME: usize = 64;
/// Largest `data-json` of `events2.emit`.
pub const MAX_EMIT_DATA: usize = 4 * 1024;

/// Event types whose data can carry what a program printed or ran (command
/// lines, output excerpts): reading them is high risk (spec 16.2).
pub const SENSITIVE_PREFIXES: &[&str] = &["command.", "output."];

/// Whether `p` is a valid pattern.
pub fn valid_pattern(p: &str) -> bool {
    let body = p.strip_suffix('*').unwrap_or(p);
    !p.is_empty()
        && p.len() <= MAX_PATTERN
        && body
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_:/".contains(&b))
}

/// Whether `p` is a valid event type (a pattern without `*`).
pub fn valid_type(t: &str) -> bool {
    !t.ends_with('*') && valid_pattern(t)
}

/// Whether the event type `t` matches pattern `p`.
pub fn matches(p: &str, t: &str) -> bool {
    match p.strip_suffix('*') {
        Some(prefix) => t.starts_with(prefix),
        None => p == t,
    }
}

/// The prefix of the quiet event types: `shell.prompt`,
/// `shell.command_started` and `shell.command_ended`, raised for every
/// prompt and command of a pane whose shell reports them. A pattern that
/// does not name them does not match them ([`names_quiet`]).
pub const QUIET_PREFIX: &str = "shell.";

/// Whether `t` is a quiet event type.
pub fn quiet(t: &str) -> bool {
    t.starts_with(QUIET_PREFIX)
}

/// Whether pattern `p` names the quiet type `t`: the type itself, or a
/// prefix that begins with [`QUIET_PREFIX`] (`shell.*`). `*` matches every
/// other type and no quiet one.
pub fn names_quiet(p: &str, t: &str) -> bool {
    p.starts_with(QUIET_PREFIX) && matches(p, t)
}

/// Whether a grant `granted` admits a subscription to `wanted`: every type
/// `wanted` can match, `granted` matches too.
pub fn covers(granted: &str, wanted: &str) -> bool {
    match (granted.strip_suffix('*'), wanted.strip_suffix('*')) {
        (Some(g), Some(w)) => w.starts_with(g),
        (Some(g), None) => wanted.starts_with(g),
        (None, Some(_)) => false,
        (None, None) => granted == wanted,
    }
}

/// Whether a pattern can match an event type of [`SENSITIVE_PREFIXES`].
pub fn sensitive(p: &str) -> bool {
    match p.strip_suffix('*') {
        Some(prefix) => SENSITIVE_PREFIXES
            .iter()
            .any(|s| s.starts_with(prefix) || prefix.starts_with(s)),
        None => SENSITIVE_PREFIXES.iter().any(|s| p.starts_with(s)),
    }
}

/// Whether `name` is a valid `events2.emit` name: 1 to [`MAX_EMIT_NAME`]
/// bytes of `a-z`, `0-9`, `-`, `_`, `.`.
pub fn valid_emit_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_EMIT_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

/// The event type a plugin's `emit(name, ..)` raises: `plugin:<id>/<name>`.
pub fn plugin_event_type(plugin: &crate::PluginId, name: &str) -> String {
    format!("plugin:{}/{name}", plugin.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar() {
        for ok in [
            "*",
            "command.*",
            "command.finished",
            "plugin:dev.example.x/*",
            "plugin:dev.example.x/done-1",
            "host.unreachable",
        ] {
            assert!(valid_pattern(ok), "{ok}");
        }
        for bad in [
            "",
            "**",
            "a*b",
            "Command.finished",
            "a b",
            "a\n",
            "é",
            &"a".repeat(129),
        ] {
            assert!(!valid_pattern(bad), "{bad:?}");
        }
        assert!(valid_type("command.finished"));
        assert!(!valid_type("command.*"));
    }

    #[test]
    fn a_quiet_type_is_matched_only_by_a_pattern_that_names_it() {
        for t in [
            "shell.prompt",
            "shell.command_started",
            "shell.command_ended",
        ] {
            assert!(quiet(t), "{t}");
            assert!(names_quiet(t, t), "{t}");
            assert!(names_quiet("shell.*", t), "{t}");
            for p in ["*", "s*", "shell*", "command.*", "shell.other"] {
                assert!(!names_quiet(p, t), "{p} {t}");
            }
        }
        assert!(names_quiet("shell.command_*", "shell.command_ended"));
        assert!(!names_quiet("shell.command_*", "shell.prompt"));
        for t in [
            "command.finished",
            "bell",
            "plugin:dev.example.x/shell.prompt",
        ] {
            assert!(!quiet(t), "{t}");
        }
    }

    #[test]
    fn matching_and_cover() {
        assert!(matches("*", "bell"));
        assert!(matches("command.*", "command.finished"));
        assert!(!matches("command.*", "commands"));
        assert!(matches("bell", "bell"));
        assert!(!matches("bell", "bells"));
        assert!(covers("*", "command.*"));
        assert!(covers("command.*", "command.finished"));
        assert!(covers("command.*", "command.f*"));
        assert!(!covers("command.finished", "command.*"));
        assert!(!covers("command.*", "*"));
        assert!(!covers("plugin:a/*", "plugin:ab/*"));
        assert!(covers("plugin:a/*", "plugin:a/x"));
    }

    #[test]
    fn sensitivity() {
        for p in [
            "*",
            "c*",
            "command.*",
            "command.finished",
            "output.matched",
            "o*",
        ] {
            assert!(sensitive(p), "{p}");
        }
        for p in ["bell", "session.*", "plugin:x/*", "host.*", "commands"] {
            assert!(!sensitive(p), "{p}");
        }
    }

    #[test]
    fn emit_names() {
        assert!(valid_emit_name("waiting"));
        assert!(valid_emit_name("permission-decided"));
        for bad in ["", "a/b", "A", "a*", &"a".repeat(65)] {
            assert!(!valid_emit_name(bad), "{bad:?}");
        }
        let id = crate::PluginId::parse("dev.example.agents").unwrap();
        assert_eq!(
            plugin_event_type(&id, "waiting"),
            "plugin:dev.example.agents/waiting"
        );
    }
}
