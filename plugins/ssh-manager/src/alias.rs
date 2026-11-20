//! Host aliases and connection argv (owner spec 5.7: "Option injection
//! through host aliases: validate aliases and always pass `--`").

/// Longest alias.
pub const MAX_ALIAS: usize = 255;

/// Why an alias is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadAlias(pub &'static str);

/// Checks an alias the manager writes or connects to (spec 7.2's rule, a
/// whitelist). The alias reaches `ssh` as one argv word after `--`, but
/// `ssh` may hand it to a local shell through `%h` in a user's
/// `ProxyCommand` or `LocalCommand`; clients older than OpenSSH 9.6 do no
/// checking of their own (CVE-2023-51385 class), so only characters that
/// are inert in a POSIX shell, in `cmd.exe` and in `ssh_config` token
/// expansion are accepted:
///
/// - 1 to 255 bytes; `[user@]host`.
/// - `host` and `user`: ASCII letters, digits, `.`, `_` and `-`, the first
///   character a letter or digit (no option injection through a leading
///   `-`; `.` and `_` are not needed first by real names).
/// - `@` at most once, never first or last: `user@host` is commonly typed
///   as a destination; each part follows the rule above.
/// - `:` only inside a bracketed IPv6 literal `[...]` that
///   `std::net::Ipv6Addr` parses exactly (the whole host part); a port
///   suffix (`[::1]:22`) is not a destination `ssh` takes.
/// - No `%`: it is the `ssh_config` token character, and zone ids
///   (`fe80::1%eth0`) are rare enough to go through an `ssh_config` entry.
/// - No `+`, quotes, whitespace, control or non-ASCII characters, shell or
///   glob syntax: nothing a real host name needs.
///
/// The session transport's `validate_alias`
/// (`crates/session-transport/src/ssh.rs`) applies the same rule.
pub fn validate(alias: &str) -> Result<(), BadAlias> {
    if alias.is_empty() || alias.len() > MAX_ALIAS {
        return Err(BadAlias("Use 1 to 255 characters."));
    }
    if alias.starts_with('-') {
        return Err(BadAlias("Must not start with a dash."));
    }
    let (user, host) = match alias.split_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, alias),
    };
    if let Some(u) = user {
        word(u)?;
    }
    if let Some(inner) = host.strip_prefix('[') {
        let ok = inner
            .strip_suffix(']')
            .is_some_and(|v| v.parse::<std::net::Ipv6Addr>().is_ok());
        return if ok {
            Ok(())
        } else {
            Err(BadAlias("A host in brackets must be an IPv6 address."))
        };
    }
    word(host)
}

/// One part of an alias (user or host): `[A-Za-z0-9][A-Za-z0-9._-]*`.
fn word(w: &str) -> Result<(), BadAlias> {
    let mut chars = w.chars();
    match chars.next() {
        None => Err(BadAlias("Enter a user and a host around the @.")),
        Some(c) if !c.is_ascii_alphanumeric() => {
            Err(BadAlias("User and host must start with a letter or digit."))
        }
        Some(_) if chars.any(|c| !(c.is_ascii_alphanumeric() || "._-".contains(c))) => {
            Err(BadAlias(
                "Use only letters, digits, dots, underscores, dashes and one @, or an IPv6 address in brackets.",
            ))
        }
        Some(_) => Ok(()),
    }
}

/// The argv of a connection: `ssh -- <alias>`.
pub fn connect_argv(alias: &str) -> Result<Vec<String>, BadAlias> {
    validate(alias)?;
    Ok(vec!["ssh".into(), "--".into(), alias.into()])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The alias cases, `(alias, accepted)`. Keep this table identical to
    /// the copies in `crates/session-transport/src/ssh.rs` and
    /// `crates/config/src/remote.rs` (same rule).
    const ALIAS_CASES: &[(&str, bool)] = &[
        ("host", true),
        ("my-host.example.org", true),
        ("host_1", true),
        ("1host", true),
        ("a", true),
        ("10.0.0.1", true),
        ("user@host", true),
        ("[::1]", true),
        ("[fe80::1]", true),
        ("user@[2001:db8::1]", true),
        ("", false),
        ("a;id", false),
        ("a|b", false),
        ("a&b", false),
        ("$(id)", false),
        ("a`id`", false),
        ("`id`", false),
        ("a b", false),
        ("a\tb", false),
        ("a\nb", false),
        ("-oProxyCommand=x", false),
        ("-F/dev/null", false),
        ("a'b", false),
        ("a\"b", false),
        ("a\\b", false),
        ("a/b", false),
        ("*", false),
        ("a*", false),
        ("?", false),
        ("a?", false),
        ("~", false),
        ("~a", false),
        ("%h", false),
        ("a%", false),
        ("a%h", false),
        ("fe80::1%eth0", false),
        ("[fe80::1%eth0]", false),
        ("a+b", false),
        ("a#b", false),
        ("a=b", false),
        ("a,b", false),
        ("!a", false),
        ("a<b", false),
        ("a>b", false),
        ("a(b)", false),
        ("a{b}", false),
        ("h\u{e4}", false),
        ("\u{e4}", false),
        ("a\u{ff1b}id", false),
        ("a\u{a0}b", false),
        ("a\0b", false),
        ("a\u{1b}b", false),
        ("a\u{7f}", false),
        ("a\rb", false),
        ("::1", false),
        ("a:b", false),
        ("[::1", false),
        ("[zz::1]", false),
        ("[::1]x", false),
        ("[::1]:22", false),
        ("[]", false),
        ("[host]", false),
        ("[1.2.3.4]", false),
        ("@host", false),
        ("user@", false),
        ("@", false),
        ("a@b@c", false),
        ("-user@host", false),
        ("user@-host", false),
        (".host", false),
        ("_host", false),
        ("-host", false),
        ("user@.host", false),
        ("_user@host", false),
    ];

    #[test]
    fn aliases() {
        assert_eq!(connect_argv("prod-db").unwrap(), ["ssh", "--", "prod-db"]);
        for &(alias, ok) in ALIAS_CASES {
            assert_eq!(validate(alias).is_ok(), ok, "{alias:?}");
            assert_eq!(connect_argv(alias).is_ok(), ok, "{alias:?}");
        }
        assert!(validate(&"a".repeat(255)).is_ok());
        assert!(validate(&"a".repeat(256)).is_err());
    }
}
