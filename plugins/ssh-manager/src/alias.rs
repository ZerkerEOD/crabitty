//! Host aliases and connection argv (owner spec 5.7: "Option injection
//! through host aliases: validate aliases and always pass `--`").

/// Longest alias.
pub const MAX_ALIAS: usize = 255;

/// Why an alias is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadAlias(pub &'static str);

/// Checks an alias the manager writes or connects to: 1 to 255 bytes, no
/// leading `-`, no whitespace, control characters, quotes, `#`, `=` or
/// pattern characters (`*`, `?`, `!`, `,`).
pub fn validate(alias: &str) -> Result<(), BadAlias> {
    if alias.is_empty() || alias.len() > MAX_ALIAS {
        return Err(BadAlias("1 to 255 bytes"));
    }
    if alias.starts_with('-') {
        return Err(BadAlias("must not start with '-'"));
    }
    if alias
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "\"'#=*?!,\\".contains(c))
    {
        return Err(BadAlias(
            "no spaces, quotes, '#', '=', '\\' or pattern characters",
        ));
    }
    Ok(())
}

/// The argv of a connection: `ssh -- <alias>`.
pub fn connect_argv(alias: &str) -> Result<Vec<String>, BadAlias> {
    validate(alias)?;
    Ok(vec!["ssh".into(), "--".into(), alias.into()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases() {
        assert_eq!(connect_argv("prod-db").unwrap(), ["ssh", "--", "prod-db"]);
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a\nb",
            "*",
            "a,b",
            "a=b",
            "\"x\"",
        ] {
            assert!(validate(bad).is_err(), "{bad:?}");
        }
    }
}
