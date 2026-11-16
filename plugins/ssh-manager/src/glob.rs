//! Pattern matching: `glob(7)` names for `Include` (`*`, `?`, `[...]`;
//! a leading `.` is matched only explicitly), `ssh_config(5)` host
//! patterns (`*`, `?`, `!` negation, comma lists in `Match`), and the
//! broker's grant globs (`~`, `*` within one component, no `**`; spec
//! 8.3), mirrored here so the plugin never asks for a path it was not
//! granted.
//!
//! Every matcher is iterative with a bounded backtrack (no recursion), so
//! a hostile pattern costs at most `pattern × name` steps.

/// `glob(7)` match of one path component.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    wild(pattern, name, true)
}

/// Whether a path component holds glob characters.
pub fn has_magic(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// `ssh_config(5)` "PATTERNS": `*` and `?` wildcards (case-insensitive,
/// as host names are).
pub fn host_matches(pattern: &str, host: &str) -> bool {
    wild(
        &pattern.to_ascii_lowercase(),
        &host.to_ascii_lowercase(),
        false,
    )
}

/// Whether `host` matches a `Host` line's pattern list: at least one
/// positive pattern matches and no negated (`!`) pattern does.
pub fn host_list_matches(patterns: &[String], host: &str) -> bool {
    let mut hit = false;
    for p in patterns {
        if let Some(neg) = p.strip_prefix('!') {
            if host_matches(neg, host) {
                return false;
            }
        } else if host_matches(p, host) {
            hit = true;
        }
    }
    hit
}

/// The broker's grant glob rule (spec 8.3; `plugin_host::service_fs`):
/// both paths are `/`-separated after `~` expansion as text; `*` matches
/// within one component; everything else is literal. `path` must already
/// be lexically normalised (no `.` or `..`).
pub fn grant_matches(glob: &str, path: &str) -> bool {
    if glob.contains("**") || glob.contains('\0') {
        return false;
    }
    let g: Vec<&str> = glob.split(['/', '\\']).collect();
    let p: Vec<&str> = path.split(['/', '\\']).collect();
    if g.len() != p.len() {
        return false;
    }
    g.iter().zip(&p).all(|(g, p)| {
        if g.contains('*') {
            wild(g, p, false)
        } else if cfg!(windows) {
            g.eq_ignore_ascii_case(p)
        } else {
            g == p
        }
    })
}

/// Normalises a path lexically: collapses `.`, `..` and repeated
/// separators. Keeps a leading `~`, `/` or drive. `None` when `..` would
/// climb above `~`, a drive or the root (the plugin then treats the path
/// as outside every grant).
pub fn normalise(path: &str) -> Option<String> {
    let sep = if path.contains('\\') && !path.contains('/') {
        '\\'
    } else {
        '/'
    };
    let absolute = path.starts_with(['/', '\\']);
    let mut out: Vec<&str> = Vec::new();
    for c in path.split(['/', '\\']) {
        match c {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "~" && !l.ends_with(':')) {
                    out.pop();
                } else {
                    return None;
                }
            }
            other => out.push(other),
        }
    }
    let body = out.join(&sep.to_string());
    Some(if absolute {
        format!("{sep}{body}")
    } else {
        body
    })
}

/// Wildcard match: `*` any run, `?` one character, and with `classes`
/// also `[...]` / `[!...]` sets with ranges.
fn wild(pattern: &str, s: &str, classes: bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = s.chars().collect();
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, si));
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                '[' if classes => {
                    if let Some((matched, next)) = class(&p, pi, s[si]) {
                        if matched {
                            pi = next;
                            si += 1;
                            continue;
                        }
                    } else if s[si] == '[' {
                        // An unclosed `[` is literal.
                        pi += 1;
                        si += 1;
                        continue;
                    }
                }
                '\\' if classes && pi + 1 < p.len() => {
                    if p[pi + 1] == s[si] {
                        pi += 2;
                        si += 1;
                        continue;
                    }
                }
                c if c == s[si] => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Matches `c` against the class starting at `p[at] == '['`. Returns
/// whether it matched and the index after `]`, or `None` if unclosed.
fn class(p: &[char], at: usize, c: char) -> Option<(bool, usize)> {
    let mut i = at + 1;
    let negate = matches!(p.get(i), Some('!' | '^'));
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        let ch = *p.get(i)?;
        if ch == ']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        if p.get(i + 1) == Some(&'-') && p.get(i + 2).is_some_and(|e| *e != ']') {
            let hi = p[i + 2];
            if ch <= c && c <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if ch == c {
                matched = true;
            }
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_names() {
        assert!(name_matches("*", "a.conf"));
        assert!(!name_matches("*", ".hidden"));
        assert!(name_matches(".*", ".hidden"));
        assert!(name_matches("*.conf", "x.conf"));
        assert!(!name_matches("*.conf", "x.conf~"));
        assert!(name_matches("h?st", "host"));
        assert!(name_matches("[a-c]*", "beta"));
        assert!(!name_matches("[!a-c]*", "beta"));
        assert!(name_matches("[]]x", "]x"));
        assert!(name_matches("[x", "[x"));
        // Pathological backtracking stays linear-ish.
        let p = "*a".repeat(50);
        assert!(!name_matches(&p, &"b".repeat(2000)));
    }

    #[test]
    fn host_patterns() {
        let l = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(host_list_matches(&l(&["*.internal"]), "db.internal"));
        assert!(!host_list_matches(
            &l(&["*.internal", "!bastion.internal"]),
            "bastion.internal"
        ));
        assert!(host_list_matches(&l(&["WEB?"]), "web1"));
        assert!(!host_list_matches(&l(&["!x"]), "y"));
    }

    #[test]
    fn grants() {
        assert!(grant_matches("~/.ssh/config.d/*", "~/.ssh/config.d/a.conf"));
        assert!(!grant_matches("~/.ssh/config.d/*", "~/.ssh/config.d/x/y"));
        assert!(!grant_matches("~/.ssh/**", "~/.ssh/a"));
        assert!(grant_matches("~/.ssh/*.pub", "~/.ssh/id.pub"));
        assert_eq!(normalise("~/.ssh/../.ssh/./x").as_deref(), Some("~/.ssh/x"));
        assert_eq!(normalise("~/../../etc"), None);
        assert_eq!(normalise("/a//b/../c").as_deref(), Some("/a/c"));
        assert_eq!(normalise("/.."), None);
    }
}
