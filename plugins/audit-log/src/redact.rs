//! Redaction before storage (owner spec 5.7: "Secrets redaction applied
//! before storage"; plugins spec 12.2).
//!
//! Skeleton rule set: assignments to well-known secret variable names and
//! common token prefixes are replaced with `[REDACTED]`. The audit work
//! package replaces this with the table-driven rule set of spec 12.2 (user
//! rules in the plugin's settings, a corpus of positive and negative
//! cases) and applies it to command lines and recordings alike.

/// The replacement text.
pub const MARK: &str = "[REDACTED]";

const SECRET_NAMES: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "access_key",
];
const TOKEN_PREFIXES: &[&str] = &[
    "ghp_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "sk-",
    "AKIA",
];

/// Redacts one command line.
pub fn redact(line: &str) -> String {
    line.split(' ')
        .map(|word| {
            if let Some((name, _value)) = word.split_once('=') {
                let lower = name.trim_start_matches('-').to_ascii_lowercase();
                if SECRET_NAMES.iter().any(|s| lower.contains(s)) {
                    return format!("{name}={MARK}");
                }
            }
            if TOKEN_PREFIXES
                .iter()
                .any(|p| word.starts_with(p) && word.len() >= p.len() + 8)
            {
                return MARK.to_owned();
            }
            word.to_owned()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_obvious_secrets() {
        assert_eq!(redact("export API_KEY=abc"), "export API_KEY=[REDACTED]");
        assert_eq!(redact("curl -H ghp_0123456789abcdef"), "curl -H [REDACTED]");
        assert_eq!(redact("ls -la"), "ls -la");
        assert_eq!(
            redact("mysql --password=hunter2"),
            "mysql --password=[REDACTED]"
        );
    }
}
