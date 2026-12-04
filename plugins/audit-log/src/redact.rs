//! Redaction before storage (owner spec 5.7: "Secrets redaction applied
//! before storage"; plugins spec 12.2).
//!
//! Every rule finds spans of secret text; overlapping spans are merged and
//! each is replaced by `[REDACTED:<rule>]`, so the record says which rule
//! fired and never the secret. Rules run on the original text (never on
//! another rule's output). The `regex` crate matches in linear time and
//! user patterns are compiled with size and nesting limits, so no pattern
//! can backtrack catastrophically or allocate without bound.

use std::ops::Range;

use regex::{Captures, Regex, RegexBuilder};

/// The marker's start; the full marker is `[REDACTED:<rule>]`.
pub const MARK_PREFIX: &str = "[REDACTED:";
/// Most user patterns.
pub const MAX_USER_PATTERNS: usize = 32;
/// Longest user pattern, bytes.
pub const MAX_PATTERN_LEN: usize = 512;
/// Compiled size limit of one user pattern (the `regex` crate's
/// `size_limit` and `dfa_size_limit`).
pub const PATTERN_SIZE_LIMIT: usize = 1 << 20;
/// Longest text redacted in one call; longer text is cut first.
pub const MAX_INPUT: usize = 64 * 1024;

type Pick = fn(&str, &Captures) -> Option<Range<usize>>;

struct Rule {
    name: String,
    re: Regex,
    pick: Pick,
}

/// The rule set.
pub struct Redactor {
    rules: Vec<Rule>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("rules", &self.rules.len())
            .finish()
    }
}

/// A redacted text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redacted {
    /// The text with secrets replaced.
    pub text: String,
    /// Rules that matched, in order of their first match's position, without
    /// repeats.
    pub rules: Vec<String>,
}

/// The group named `s`, else the whole match.
fn group_s(_: &str, c: &Captures) -> Option<Range<usize>> {
    c.name("s").or_else(|| c.get(0)).map(|m| m.range())
}

/// Strips one pair of quotes from a span.
fn unquote(text: &str, r: Range<usize>) -> Range<usize> {
    let s = &text[r.clone()];
    if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')))
    {
        r.start + 1..r.end - 1
    } else {
        r
    }
}

const WORDS: &[&str] = &[
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "PASS",
    "SECRET",
    "SECRETS",
    "TOKEN",
    "APIKEY",
    "CREDENTIAL",
    "CREDENTIALS",
    "PRIVATEKEY",
    "AUTHTOKEN",
    "BEARER",
];
const PAIRS: &[(&str, &str)] = &[
    ("API", "KEY"),
    ("ACCESS", "KEY"),
    ("PRIVATE", "KEY"),
    ("SECRET", "KEY"),
    ("CLIENT", "SECRET"),
    ("AUTH", "TOKEN"),
    ("SIGNING", "KEY"),
    ("ENCRYPTION", "KEY"),
    ("MASTER", "KEY"),
    ("ACCESS", "TOKEN"),
    ("REFRESH", "TOKEN"),
];
const SUFFIXES: &[&str] = &["PASSWORD", "PASSWD", "TOKEN", "SECRET", "APIKEY"];
/// A last name part that makes the value a reference, not a secret.
const NOT_SECRET_LAST: &[&str] = &[
    "FILE",
    "PATH",
    "DIR",
    "ENV",
    "ID",
    "NAME",
    "LENGTH",
    "LEN",
    "TYPE",
    "HELPER",
    "CMD",
    "COMMAND",
    "STDIN",
    "PROMPT",
    "URL",
    "ENDPOINT",
    "TTL",
    "EXPIRY",
    "EXPIRES",
    "STORE",
    "POLICY",
    "COUNT",
    "LIMIT",
    "SIZE",
    "MODE",
    "FORMAT",
    "VERSION",
    "PARALLELISM",
    "METHOD",
    "LOCATION",
    "ARN",
    "FIELD",
    "HEADER",
];

/// Whether a variable or flag name names a secret (`GITHUB_TOKEN`,
/// `--api-key`, `PGPASSWORD`), not a reference to one
/// (`PASSWORD_STORE_DIR`, `--token-file`, `--secret-id`).
pub fn sensitive_name(name: &str, value: &str) -> bool {
    let up = name.trim_start_matches('-').to_ascii_uppercase();
    let parts: Vec<&str> = up
        .split(['_', '-', '.'])
        .filter(|p| !p.is_empty())
        .collect();
    let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
        return false;
    };
    if NOT_SECRET_LAST.contains(last) || *first == "NO" {
        return false;
    }
    if parts.len() > 1 && parts.contains(&"PWD") {
        return true;
    }
    let mut word = None;
    for p in &parts {
        if WORDS.contains(p) {
            word = Some(*p);
            break;
        }
        if SUFFIXES.iter().any(|s| p.len() > s.len() && p.ends_with(s)) {
            word = Some("SUFFIX");
            break;
        }
    }
    if word.is_none() && parts.windows(2).any(|w| PAIRS.contains(&(w[0], w[1]))) {
        word = Some("PAIR");
    }
    match word {
        None => false,
        // `GOOGLE_APPLICATION_CREDENTIALS=/path/key.json` names a file.
        Some("CREDENTIAL" | "CREDENTIALS") => {
            let v = value.trim_matches(['\'', '"']);
            !(v.starts_with('/') || v.starts_with("~/") || v.starts_with("./"))
        }
        Some(_) => true,
    }
}

fn pick_named(text: &str, c: &Captures) -> Option<Range<usize>> {
    let n = c.name("n")?.as_str();
    let s = c.name("s")?;
    if s.as_str().is_empty() || !sensitive_name(n, s.as_str()) {
        return None;
    }
    let r = unquote(text, s.range());
    (!r.is_empty()).then_some(r)
}

fn pick_quoted(text: &str, c: &Captures) -> Option<Range<usize>> {
    let s = c.name("s")?;
    let r = unquote(text, s.range());
    (!r.is_empty()).then_some(r)
}

/// `user:password` after `-u`: the part after the first colon.
fn pick_user_password(text: &str, c: &Captures) -> Option<Range<usize>> {
    let s = c.name("s")?;
    let r = unquote(text, s.range());
    let colon = text[r.clone()].find(':')?;
    let start = r.start + colon + 1;
    (start < r.end).then_some(start..r.end)
}

/// Only when the line also names a database endpoint.
fn pick_conn(text: &str, c: &Captures) -> Option<Range<usize>> {
    static KEYS: &[&str] = &[
        "server=",
        "host=",
        "data source=",
        "dbname=",
        "database=",
        "uid=",
        "user id=",
        "user=",
        "port=",
    ];
    let lower = text.to_ascii_lowercase();
    if !KEYS.iter().any(|k| lower.contains(k)) {
        return None;
    }
    group_s(text, c)
}

fn builtin_rules() -> Vec<(&'static str, &'static str, Pick)> {
    vec![
        (
            "private-key",
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|\z)",
            group_s,
        ),
        (
            "auth-header",
            r#"(?i)\b(?:proxy-)?authorization\s*:\s*(?:(?:bearer|basic|token|digest|negotiate|apikey|bot)\s+)?(?P<s>[^\s'"]+)"#,
            group_s,
        ),
        (
            "secret-header",
            r#"(?i)\b(?:x-api-key|api-key|x-auth-token|private-token|x-vault-token|x-goog-api-key|x-amz-security-token|cookie)\s*:\s*(?P<s>[^'"\r\n]+)"#,
            group_s,
        ),
        (
            "url-password",
            r"(?i)\b[a-z][a-z0-9+.-]*://[^\s/@:]*:(?P<s>[^\s/@]+)@",
            group_s,
        ),
        (
            "url-token",
            r"(?i)\b[a-z][a-z0-9+.-]*://(?P<s>[^\s/@:]{20,})@",
            group_s,
        ),
        (
            "secret-flag",
            r#"(?:^|\s)(?P<n>--?[A-Za-z0-9][A-Za-z0-9_.-]*)(?:=|\s+)(?P<s>'[^']*'|"[^"]*"|[^\s'"<>|&;-]\S*)"#,
            pick_named,
        ),
        (
            "env-assignment",
            r#"(?:^|[\s;&|(`])(?P<n>[A-Za-z_][A-Za-z0-9_]*)=(?P<s>'[^']*'|"[^"]*"|[^\s;&|)`'"]*)"#,
            pick_named,
        ),
        (
            "env-assignment",
            r#"(?i)\$env:(?P<n>[A-Za-z_][A-Za-z0-9_]*)\s*=\s*(?P<s>'[^']*'|"[^"]*"|\S+)"#,
            pick_named,
        ),
        (
            "env-assignment",
            r#"\bset\s+(?:-[A-Za-z]+\s+)*(?P<n>[A-Za-z_][A-Za-z0-9_]*)\s+(?P<s>'[^']*'|"[^"]*"|[^\s;&|]+)"#,
            pick_named,
        ),
        (
            "form-field",
            r##"(?i)(?:^|[?&\s'"])(?:password|passwd|passphrase|token|secret|api_?key|access_token|refresh_token|id_token|client_secret|signature)=(?P<s>[^&\s'"#;]+)"##,
            group_s,
        ),
        (
            "connection-string",
            r#"(?i)(?:^|[;\s'"])(?:password|pwd)\s*=\s*(?P<s>'[^']*'|"[^"]*"|[^;'"\s]+)"#,
            pick_conn,
        ),
        (
            "password-option",
            r#"\b(?:mysql|mariadb|mysqldump|mysqladmin|mysqlimport|mysqlshow|mysqlcheck)\b[^|;&]*?\s-p(?P<s>'[^']*'|"[^"]*"|[^\s'"]\S*)"#,
            pick_quoted,
        ),
        (
            "password-option",
            r#"\bsshpass\s+-p\s*(?P<s>'[^']*'|"[^"]*"|\S+)"#,
            pick_quoted,
        ),
        (
            "password-option",
            r#"\bpass:(?P<s>'[^']*'|"[^"]*"|[^\s'"]+)"#,
            pick_quoted,
        ),
        (
            "user-password",
            r#"\b(?:curl|wget|http|https|xh)\b[^|;&]*?\s(?:-u|--user|-U|--proxy-user|--auth|-a)(?:\s+|=)?(?P<s>'[^']*'|"[^"]*"|[^\s'"-]\S*)"#,
            pick_user_password,
        ),
        (
            "token",
            concat!(
                r"\b(?:",
                r"gh[pousr]_[A-Za-z0-9]{36,255}",
                r"|github_pat_[A-Za-z0-9_]{22,255}",
                r"|glpat-[A-Za-z0-9_-]{20,}",
                r"|gl(?:dt|rt|ptt|cbt|imt|ft|agent|oas)-[A-Za-z0-9_-]{20,}",
                r"|xox[abposre]-[A-Za-z0-9-]{10,}",
                r"|xapp-\d-[A-Za-z0-9-]{10,}",
                r"|(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16}",
                r"|AIza[0-9A-Za-z_-]{35}",
                r"|ya29\.[0-9A-Za-z_-]{20,}",
                r"|sk-(?:proj-|ant-[a-z0-9]{2,8}-|svcacct-)?[A-Za-z0-9_-]{20,}",
                r"|(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{16,}",
                r"|whsec_[A-Za-z0-9]{24,}",
                r"|npm_[A-Za-z0-9]{36}",
                r"|pypi-[A-Za-z0-9_-]{50,}",
                r"|hvs\.[A-Za-z0-9_-]{24,}",
                r"|hvb\.[A-Za-z0-9_-]{24,}",
                r"|dop_v1_[a-f0-9]{64}",
                r"|hf_[A-Za-z]{34,}",
                r"|SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}",
                r"|AccountKey=[A-Za-z0-9+/=]{40,}",
                r"|SharedAccessSignature=[^\s;'\x22]+",
                r"|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
                r")"
            ),
            group_s,
        ),
    ]
}

/// Why a user pattern was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    /// The pattern's position in the setting.
    pub index: usize,
    /// Why.
    pub reason: String,
}

impl Redactor {
    /// The built-in rules only.
    pub fn builtin() -> Self {
        let rules = builtin_rules()
            .into_iter()
            .map(|(name, pat, pick)| Rule {
                name: name.to_owned(),
                // A built-in pattern that does not compile is a bug caught
                // by every test.
                re: Regex::new(pat).unwrap_or_else(|e| panic!("rule {name}: {e}")),
                pick,
            })
            .collect();
        Self { rules }
    }

    /// The built-in rules plus the user's patterns (the `redact_patterns`
    /// setting). Patterns over the limits, that do not compile within the
    /// size limit, or that match empty text are refused and reported; the
    /// others apply. A named group `s` marks the secret part; otherwise the
    /// whole match is replaced.
    pub fn with_user(patterns: &[String]) -> (Self, Vec<Rejected>) {
        let mut r = Self::builtin();
        let mut rejected = Vec::new();
        for (i, p) in patterns.iter().enumerate() {
            let refuse = |reason: String| Rejected { index: i, reason };
            if i >= MAX_USER_PATTERNS {
                rejected.push(refuse(format!("more than {MAX_USER_PATTERNS} patterns")));
                continue;
            }
            if p.len() > MAX_PATTERN_LEN {
                rejected.push(refuse(format!("longer than {MAX_PATTERN_LEN} bytes")));
                continue;
            }
            let re = match RegexBuilder::new(p)
                .size_limit(PATTERN_SIZE_LIMIT)
                .dfa_size_limit(PATTERN_SIZE_LIMIT)
                .nest_limit(32)
                .build()
            {
                Ok(re) => re,
                Err(e) => {
                    rejected.push(refuse(crate::record::clip(&e.to_string(), 200)));
                    continue;
                }
            };
            if re.is_match("") {
                rejected.push(refuse("matches empty text".into()));
                continue;
            }
            r.rules.push(Rule {
                name: format!("user-{}", i + 1),
                re,
                pick: group_s,
            });
        }
        (r, rejected)
    }

    /// Number of rules.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether there are no rules (never: the built-ins are always there).
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// The number of the first rule named `name`.
    pub fn rule_index(&self, name: &str) -> Option<usize> {
        self.rules.iter().position(|r| r.name == name)
    }

    /// The name of rule `i` (as [`Found`] numbers them).
    pub fn rule_name(&self, i: usize) -> &str {
        self.rules.get(i).map_or("", |r| r.name.as_str())
    }

    /// Where the rules match in `text` (any length: the caller bounds it):
    /// the merged spans, sorted and at least one byte apart, each with the
    /// rule of its earliest match (the marker's name), and how often each
    /// rule matched, in order of its first match.
    pub fn find(&self, text: &str) -> Found {
        let mut spans: Vec<(Range<usize>, usize)> = Vec::new();
        for (ri, rule) in self.rules.iter().enumerate() {
            for c in rule.re.captures_iter(text) {
                if let Some(r) = (rule.pick)(text, &c)
                    && !r.is_empty()
                {
                    spans.push((r, ri));
                }
            }
        }
        spans.sort_by_key(|(r, ri)| (r.start, *ri));
        // Overlapping (and touching) spans merge; the marker names the rule
        // of the earliest span, the record lists every rule that matched.
        let mut merged: Vec<(Range<usize>, usize)> = Vec::new();
        let mut fired: Vec<(usize, u64)> = Vec::new();
        for (r, ri) in spans {
            let name = &self.rules[ri].name;
            match fired.iter_mut().find(|(i, _)| self.rules[*i].name == *name) {
                Some((_, n)) => *n += 1,
                None => fired.push((ri, 1)),
            }
            match merged.last_mut() {
                Some((m, _)) if r.start <= m.end => m.end = m.end.max(r.end),
                _ => merged.push((r, ri)),
            }
        }
        Found {
            spans: merged,
            fired,
        }
    }

    /// Redacts `text` (cut to [`MAX_INPUT`] bytes first).
    pub fn redact(&self, text: &str) -> Redacted {
        let text = if text.len() > MAX_INPUT {
            crate::record::clip(text, MAX_INPUT)
        } else {
            text.to_owned()
        };
        let found = self.find(&text);
        if found.spans.is_empty() {
            return Redacted {
                text,
                rules: Vec::new(),
            };
        }
        let rules = found
            .fired
            .iter()
            .map(|(i, _)| self.rules[*i].name.clone())
            .collect();
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for (r, ri) in found.spans {
            out.push_str(&text[at..r.start]);
            out.push_str(MARK_PREFIX);
            out.push_str(&self.rules[ri].name);
            out.push(']');
            at = r.end;
        }
        out.push_str(&text[at..]);
        Redacted { text: out, rules }
    }
}

/// What [`Redactor::find`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// Merged spans (byte ranges of the text) with the rule named in the
    /// marker.
    pub spans: Vec<(Range<usize>, usize)>,
    /// Each rule that matched (by its first index) and how often, in order
    /// of first match.
    pub fired: Vec<(usize, u64)>,
}

/// Redacts with the built-in rules only (compiled once).
pub fn redact(line: &str) -> String {
    static BUILTIN: std::sync::OnceLock<Redactor> = std::sync::OnceLock::new();
    BUILTIN.get_or_init(Redactor::builtin).redact(line).text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_obvious_secrets() {
        let r = Redactor::builtin();
        assert_eq!(
            r.redact("export API_KEY=abc").text,
            "export API_KEY=[REDACTED:env-assignment]"
        );
        assert_eq!(
            r.redact("mysql --password=hunter2").text,
            "mysql --password=[REDACTED:secret-flag]"
        );
        assert_eq!(r.redact("ls -la").text, "ls -la");
        assert_eq!(r.redact("ls -la").rules, Vec::<String>::new());
        let x = r.redact("curl -H 'Authorization: Bearer abc.def' https://x");
        assert_eq!(
            x.text,
            "curl -H 'Authorization: Bearer [REDACTED:auth-header]' https://x"
        );
        assert_eq!(x.rules, vec!["auth-header".to_owned()]);
    }

    #[test]
    fn names() {
        for yes in [
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "PGPASSWORD",
            "MYSQL_PWD",
            "--api-key",
            "OPENAI_API_KEY",
            "--password",
            "--client-secret",
        ] {
            assert!(sensitive_name(yes, "x"), "{yes}");
        }
        for no in [
            "PWD",
            "TOKENIZERS_PARALLELISM",
            "PASSWORD_STORE_DIR",
            "--token-file",
            "--secret-id",
            "--password-stdin",
            "--no-password",
            "PATH",
            "--author",
        ] {
            assert!(!sensitive_name(no, "x"), "{no}");
        }
        assert!(!sensitive_name("GOOGLE_APPLICATION_CREDENTIALS", "/k.json"));
    }

    #[test]
    fn user_patterns_are_bounded() {
        let pats: Vec<String> = vec![
            "internal-[0-9]{6}".into(),
            "(?P<s>x".into(),
            "a*".into(),
            "x".repeat(MAX_PATTERN_LEN + 1),
            // Compiles to far more than the size limit.
            "(?:[a-z]{100}){100}(?:[a-z]{100}){100}".into(),
            r"ticket=(?P<s>\w+)".into(),
        ];
        let (r, rej) = Redactor::with_user(&pats);
        let idx: Vec<usize> = rej.iter().map(|x| x.index).collect();
        assert_eq!(idx, vec![1, 2, 3, 4], "{rej:?}");
        let out = r.redact("deploy internal-123456 ticket=abc");
        assert_eq!(
            out.text,
            "deploy [REDACTED:user-1] ticket=[REDACTED:user-6]"
        );
        let many: Vec<String> = (0..40).map(|i| format!("p{i}x")).collect();
        let (_, rej) = Redactor::with_user(&many);
        assert_eq!(rej.len(), 8);
    }
}
