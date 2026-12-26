//! Hook installation (remote-sessions spec 17.4): an explicit user action
//! that shows the change to the agent's settings file as a diff, and
//! writes it only after the user confirmed, through the broker's
//! `fs.replace-if` against the hash of the file the diff was made from (a
//! file changed in between is not overwritten). Never a silent edit; the
//! same for removal.
//!
//! The hook command is the launcher's path plus `hook <plugin-id> <agent>`:
//! plain words, no shell syntax (the launcher path is checked to need no
//! quoting, because Claude Code runs a command hook through a shell). A
//! Windows launcher path (`C:\Program Files\...`) is written with `/` and,
//! when it holds a space or a bracket, in double quotes: the one form that
//! Git Bash (which Claude Code uses on Windows) and `cmd.exe` both read as
//! one word. **Unverified** on a Windows machine.
//!
//! **Claude Code** `~/.claude/settings.json`: under `hooks`, for each event
//! of spec 17.4 one matcher group `{"hooks": [{"type": "command",
//! "command": <cmd>, "timeout": <s>}]}` (with `"matcher": "*"` for
//! `PermissionRequest`, which matches tools). Checked against the installed
//! CLI 2.1.319: a command hook has `type`, `command` and an optional
//! positive `timeout` in seconds; `PreToolUse`/`PermissionRequest` entries
//! must be matcher groups. **Unverified:** the CLI's default timeout (its
//! code holds both 60 000 and 600 000 ms constants; the installation
//! always writes an explicit `timeout`, so the default never applies), and
//! that `"*"` is the matcher that matches every tool.
//!
//! **Codex** `~/.codex/config.toml`: the top-level `notify` array (the
//! program and its arguments; Codex appends the JSON). An existing
//! `notify` that is not this plugin's is never replaced: the preview says
//! so and offers nothing to apply. **Unverified:** the `notify` key and its
//! argument convention (Codex documentation, not reachable offline).

use sha2::{Digest, Sha256};

use crate::json::{self, J};
use crate::schema::Agent;

/// The Claude Code events the plugin's hooks cover (spec 17.4).
pub const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "Notification",
    "Stop",
    "SessionEnd",
    "PermissionRequest",
];

/// Timeout written for the hooks that only report status (seconds).
pub const STATUS_HOOK_TIMEOUT_S: u64 = 10;
/// The hook timeout of `PermissionRequest` exceeds the plugin's own
/// permission timeout by this much (spec 17.4), so the plugin's "no
/// decision" reaches the agent before the agent kills the hook.
pub const PERMISSION_MARGIN_S: u64 = 10;

const CLAUDE_SETTINGS: &str = "~/.claude/settings.json";
const CODEX_CONFIG: &str = "~/.codex/config.toml";

/// The settings file the plugin installs its hooks in, as written in the
/// brokered call; `None` for an agent it installs none for (the README
/// says why).
pub fn settings_path(agent: Agent) -> Option<&'static str> {
    match agent {
        Agent::Claude => Some(CLAUDE_SETTINGS),
        Agent::Codex => Some(CODEX_CONFIG),
        Agent::Copilot | Agent::Opencode | Agent::Antigravity | Agent::Other => None,
    }
}

/// Whether `p` is a launcher path the installation may write: the bare
/// launcher name (found through `PATH`), an absolute path of letters,
/// digits and `/ . _ + -`, or a Windows drive path (`C:\` or `C:/`) of
/// letters, digits, spaces and `\ / . _ + - ( )`; never a `.` or `..`
/// component. Nothing a shell would interpret once quoted.
pub fn valid_launcher(p: &str) -> bool {
    if p == crabitty_brand::BINARY_NAME {
        return true;
    }
    if p.len() > 1024 || p.split(['/', '\\']).any(|c| c == "." || c == "..") {
        return false;
    }
    if p.starts_with('/') {
        return p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'+' | b'-'));
    }
    let b = p.as_bytes();
    b.len() > 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'/' | b'\\')
        && b[3..].iter().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    b'/' | b'\\' | b'.' | b'_' | b'+' | b'-' | b' ' | b'(' | b')'
                )
        })
        && !p.ends_with(' ')
}

/// The words of the hook command (Codex's `notify` list: no shell).
pub fn command_words(launcher: &str, plugin: &str, agent: Agent) -> Vec<String> {
    vec![
        launcher.to_owned(),
        "hook".into(),
        plugin.to_owned(),
        agent.name().into(),
    ]
}

/// The hook command as one line for a shell (Claude Code): a Windows
/// launcher path with `/` for `\`, in double quotes when it holds a space
/// or a bracket.
pub fn command_line(launcher: &str, plugin: &str, agent: Agent) -> String {
    let mut l = launcher.to_owned();
    if l.as_bytes().get(1) == Some(&b':') {
        l = l.replace('\\', "/");
        if l.contains([' ', '(', ')']) {
            l = format!("\"{l}\"");
        }
    }
    format!("{l} hook {plugin} {}", agent.name())
}

/// Whether `cmd` is this plugin's hook command for `agent` (any launcher,
/// quoted or not).
pub fn is_ours(cmd: &str, plugin: &str, agent: Agent) -> bool {
    let rest = match cmd.strip_prefix('"') {
        Some(q) => match q.split_once('"') {
            Some((l, rest)) if !l.is_empty() => rest,
            _ => return false,
        },
        None => match cmd.trim_start().split_once(char::is_whitespace) {
            Some((_, rest)) => rest,
            None => return false,
        },
    };
    let w: Vec<&str> = rest.split_whitespace().collect();
    w.len() == 3 && w[0] == "hook" && w[1] == plugin && w[2] == agent.name()
}

/// The hash token of a file's bytes (`none` for a missing file).
pub fn token_of(current: Option<&[u8]>) -> String {
    match current {
        None => "none".into(),
        Some(b) => {
            let d = Sha256::digest(b);
            d.iter().map(|x| format!("{x:02x}")).collect()
        }
    }
}

/// The `expected-sha256` argument of `fs.replace-if` for a token.
pub fn expected_of(token: &str) -> String {
    if token == "none" {
        String::new()
    } else {
        token.to_owned()
    }
}

/// A planned change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The new file contents (`None`: nothing to write).
    pub new: Option<Vec<u8>>,
    /// The unified diff (empty when nothing changes).
    pub diff: String,
    /// Something to tell the user.
    pub note: String,
}

fn refused(note: impl Into<String>) -> Plan {
    Plan {
        new: None,
        diff: String::new(),
        note: note.into(),
    }
}

fn finish(path: &str, before: &str, after: String, note: String) -> Plan {
    if before == after {
        return Plan {
            new: None,
            diff: String::new(),
            note: if note.is_empty() {
                "Nothing to change.".into()
            } else {
                note
            },
        };
    }
    Plan {
        diff: unified_diff(path, before, &after),
        new: Some(after.into_bytes()),
        note,
    }
}

fn hook_entry(cmd: &str, timeout_s: u64) -> J {
    J::Obj(vec![
        (J::string("type"), J::string("command")),
        (J::string("command"), J::string(cmd)),
        (J::string("timeout"), J::Num(timeout_s.to_string())),
    ])
}

/// Removes this plugin's command hooks from one event's list of matcher
/// groups; groups left empty by that are removed. Returns whether
/// anything changed.
fn strip_groups(groups: &mut Vec<J>, plugin: &str) -> bool {
    let mut changed = false;
    groups.retain_mut(|g| {
        let Some(J::Arr(hooks)) = g.get_mut("hooks") else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|h| {
            !h.get("command")
                .and_then(J::as_str)
                .is_some_and(|c| is_ours(c, plugin, Agent::Claude))
        });
        if hooks.len() != before {
            changed = true;
            return !hooks.is_empty();
        }
        true
    });
    changed
}

/// Plans installing (or with `remove`, removing) the Claude Code hooks.
/// `current` is the file (`None`: it does not exist).
pub fn plan_claude(
    current: Option<&[u8]>,
    launcher: &str,
    plugin: &str,
    permission_timeout_s: u64,
    remove: bool,
) -> Plan {
    let path = CLAUDE_SETTINGS;
    if !valid_launcher(launcher) {
        return refused(
            "The launcher path cannot be written safely for a shell. Set an absolute path of letters, digits and / . _ + - (on Windows a drive path, which may also hold spaces and brackets) in the plugin's settings.",
        );
    }
    let before = match current {
        Some(b) => match std::str::from_utf8(b) {
            Ok(s) => s.to_owned(),
            Err(_) => return refused(format!("{path} is not UTF-8 text; not changed.")),
        },
        None => String::new(),
    };
    let mut root = if before.trim().is_empty() {
        J::Obj(Vec::new())
    } else {
        match json::parse(before.as_bytes()) {
            Ok(v @ J::Obj(_)) => v,
            Ok(_) => return refused(format!("{path} is not a JSON object; not changed.")),
            Err(e) => return refused(format!("{path} is not valid JSON ({}); not changed.", e.0)),
        }
    };
    let cmd = command_line(launcher, plugin, Agent::Claude);
    if root.get("hooks").is_none() {
        if remove {
            return finish(
                path,
                &before,
                before.clone(),
                "No hooks of this plugin are installed.".into(),
            );
        }
        root.set("hooks", J::Obj(Vec::new()));
    }
    let Some(hooks @ J::Obj(_)) = root.get_mut("hooks") else {
        return refused(format!("`hooks` in {path} is not an object; not changed."));
    };
    let mut removed_any = false;
    for event in CLAUDE_EVENTS {
        if hooks.get(event).is_none() {
            if remove {
                continue;
            }
            hooks.set(event, J::Arr(Vec::new()));
        }
        let Some(J::Arr(groups)) = hooks.get_mut(event) else {
            return refused(format!(
                "`hooks.{event}` in {path} is not a list; not changed."
            ));
        };
        let stripped = strip_groups(groups, plugin);
        removed_any |= stripped;
        if !remove {
            let (timeout, matcher) = if *event == "PermissionRequest" {
                (permission_timeout_s + PERMISSION_MARGIN_S, true)
            } else {
                (STATUS_HOOK_TIMEOUT_S, false)
            };
            let mut g = Vec::new();
            if matcher {
                g.push((J::string("matcher"), J::string("*")));
            }
            g.push((J::string("hooks"), J::Arr(vec![hook_entry(&cmd, timeout)])));
            groups.push(J::Obj(g));
        }
        if remove && stripped && groups.is_empty() {
            hooks.remove(event);
        }
    }
    if remove && removed_any && matches!(root.get("hooks"), Some(J::Obj(m)) if m.is_empty()) {
        root.remove("hooks");
    }
    let after = root.pretty();
    let note = if remove {
        String::new()
    } else {
        format!(
            "PermissionRequest waits up to {} s for an answer from a watching client (the plugin's timeout {} s plus {} s); the other hooks only report status ({} s).",
            permission_timeout_s + PERMISSION_MARGIN_S,
            permission_timeout_s,
            PERMISSION_MARGIN_S,
            STATUS_HOOK_TIMEOUT_S
        )
    };
    // An unchanged file (only whitespace would differ) is left alone.
    if current.is_some()
        && json::parse(before.as_bytes()).ok() == json::parse(after.as_bytes()).ok()
    {
        return finish(path, &before, before.clone(), note);
    }
    finish(path, &before, after, note)
}

/// `s` as a TOML basic string, in double quotes: a backslash, a double
/// quote and every control character escaped (TOML 1.0, "String"), so a
/// Windows path keeps its backslashes and no word can end the string or
/// the line. Written here, not with the `toml` crate's writer, which this
/// plugin does not build.
fn toml_string(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The top-level `notify` assignment of a TOML document: the byte range
/// of its lines.
fn find_notify(text: &str) -> Option<(usize, usize)> {
    let mut pos = 0;
    let mut lines = text.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if t.starts_with('[') {
            return None; // tables begin: no top-level key below.
        }
        let key = t.split(['=', ' ', '\t']).next().unwrap_or("");
        if (key == "notify" || key == "\"notify\"") && t[key.len()..].trim_start().starts_with('=')
        {
            let start = pos;
            let mut end = pos + line.len();
            // A multi-line array runs to its closing bracket.
            let mut depth: i32 = 0;
            let mut in_str = false;
            let mut chunk = line.to_owned();
            loop {
                let mut esc = false;
                for c in chunk.chars() {
                    match c {
                        _ if esc => esc = false,
                        '\\' if in_str => esc = true,
                        '"' => in_str = !in_str,
                        '[' if !in_str => depth += 1,
                        ']' if !in_str => depth -= 1,
                        '#' if !in_str => break,
                        _ => {}
                    }
                }
                if depth <= 0 {
                    break;
                }
                match lines.next() {
                    Some(l) => {
                        end += l.len();
                        chunk = l.to_owned();
                    }
                    None => break,
                }
            }
            return Some((start, end));
        }
        pos += line.len();
    }
    None
}

/// Plans installing (or removing) the Codex `notify` program.
pub fn plan_codex(current: Option<&[u8]>, launcher: &str, plugin: &str, remove: bool) -> Plan {
    let path = CODEX_CONFIG;
    if !valid_launcher(launcher) {
        return refused(
            "The launcher path cannot be written safely. Set an absolute path of letters, digits and / . _ + - (on Windows a drive path, which may also hold spaces and brackets) in the plugin's settings.",
        );
    }
    let before = match current {
        Some(b) => match std::str::from_utf8(b) {
            Ok(s) => s.to_owned(),
            Err(_) => return refused(format!("{path} is not UTF-8 text; not changed.")),
        },
        None => String::new(),
    };
    let doc: toml::Table = match toml::from_str(&before) {
        Ok(t) => t,
        Err(_) => return refused(format!("{path} is not valid TOML; not changed.")),
    };
    let words = command_words(launcher, plugin, Agent::Codex);
    let existing: Option<Vec<String>> = match doc.get("notify") {
        None => None,
        Some(toml::Value::Array(a)) => Some(
            a.iter()
                .map(|v| v.as_str().map(str::to_owned).unwrap_or_default())
                .collect(),
        ),
        Some(_) => return refused(format!("`notify` in {path} is not a list; not changed.")),
    };
    let ours = existing.as_ref().is_some_and(|w| {
        w.len() == 4 && w[1] == "hook" && w[2] == plugin && w[3] == Agent::Codex.name()
    });
    // Each word as a TOML string (a Windows path's `\` escaped).
    let line = format!(
        "notify = [{}]\n",
        words
            .iter()
            .map(|w| toml_string(w.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let after = match (find_notify(&before), remove) {
        (Some(_), false) if !ours => {
            return refused(format!(
                "{path} already runs another notify program; it is not replaced. Remove it first to install this plugin's."
            ));
        }
        (Some(_), true) if !ours => {
            return finish(
                path,
                &before,
                before.clone(),
                "The notify program there is not this plugin's.".into(),
            );
        }
        (Some((s, e)), false) => format!("{}{line}{}", &before[..s], &before[e..]),
        (Some((s, e)), true) => format!("{}{}", &before[..s], &before[e..]),
        (None, true) => {
            return finish(
                path,
                &before,
                before.clone(),
                "No notify program of this plugin is installed.".into(),
            );
        }
        // A top-level key must come before the first table.
        (None, false) => format!("{line}{before}"),
    };
    if toml::from_str::<toml::Table>(&after).is_err() {
        return refused(format!("Could not edit {path} safely; not changed."));
    }
    finish(path, &before, after, String::new())
}

// ------------------------------------------------------------------ diff

/// Lines compared at most by the quadratic alignment (beyond, the changed
/// middle is shown as removed and added whole).
const MAX_ALIGN: usize = 2000;

/// A unified diff of `a` to `b` with three lines of context.
pub fn unified_diff(path: &str, a: &str, b: &str) -> String {
    let al: Vec<&str> = a.lines().collect();
    let bl: Vec<&str> = b.lines().collect();
    let pre = al.iter().zip(&bl).take_while(|(x, y)| x == y).count();
    let suf = al[pre..]
        .iter()
        .rev()
        .zip(bl[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&al[pre..al.len() - suf], &bl[pre..bl.len() - suf]);
    // ops over the middle: (' ' | '-' | '+', line)
    let mut ops: Vec<(char, &str)> = Vec::new();
    if am.len() <= MAX_ALIGN && bm.len() <= MAX_ALIGN {
        let (n, m) = (am.len(), bm.len());
        let mut l = vec![0u16; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                l[i * (m + 1) + j] = if am[i] == bm[j] {
                    l[(i + 1) * (m + 1) + j + 1] + 1
                } else {
                    l[(i + 1) * (m + 1) + j].max(l[i * (m + 1) + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                ops.push((' ', am[i]));
                i += 1;
                j += 1;
            } else if i < n && (j == m || l[(i + 1) * (m + 1) + j] >= l[i * (m + 1) + j + 1]) {
                ops.push(('-', am[i]));
                i += 1;
            } else {
                ops.push(('+', bm[j]));
                j += 1;
            }
        }
    } else {
        ops.extend(am.iter().map(|x| ('-', *x)));
        ops.extend(bm.iter().map(|x| ('+', *x)));
    }
    let ctx_before = &al[pre.saturating_sub(3)..pre];
    let ctx_after = &al[al.len() - suf..(al.len() - suf + 3).min(al.len())];
    let a_start = pre - ctx_before.len();
    let a_count =
        ctx_before.len() + ops.iter().filter(|(c, _)| *c != '+').count() + ctx_after.len();
    let b_count =
        ctx_before.len() + ops.iter().filter(|(c, _)| *c != '-').count() + ctx_after.len();
    let mut out = format!("--- {path}\n+++ {path} (after)\n");
    let start = |s: usize, c: usize| if c == 0 { s } else { s + 1 };
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        start(a_start, a_count),
        a_count,
        start(a_start, b_count),
        b_count
    ));
    for l in ctx_before {
        out.push_str(&format!(" {l}\n"));
    }
    for (c, l) in &ops {
        out.push_str(&format!("{c}{l}\n"));
    }
    for l in ctx_after {
        out.push_str(&format!(" {l}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "io.zerkersec.agents";
    const L: &str = "/usr/bin/launcher";

    #[test]
    fn launcher_paths() {
        assert!(valid_launcher("/opt/x/bin/launcher-1.0"));
        assert!(valid_launcher(crabitty_brand::BINARY_NAME));
        for bad in ["launcher", "/a b", "/a;b", "/a/../b", "/$(x)", "/a\"b", ""] {
            assert!(!valid_launcher(bad), "{bad}");
        }
    }

    /// Broken, a launcher installed under `C:\Program Files` could not be
    /// written into the hooks, would be written so that a shell splits it
    /// at the space, or the plugin would not know its own hook again (and
    /// add a second one, or fail to remove it).
    #[test]
    fn windows_launchers_are_quoted_for_the_shell() {
        let l = r"C:\Program Files\App (x86)\app.exe";
        assert!(valid_launcher(l));
        assert!(valid_launcher(r"D:/tools/app.exe"));
        for bad in [
            r"C:\a\..\b",
            r"C:\a;b",
            r#"C:\a"b"#,
            "C:",
            r"C:\a&b",
            r"C:\a\ ",
        ] {
            assert!(!valid_launcher(bad), "{bad}");
        }
        let cmd = command_line(l, ID, Agent::Claude);
        assert_eq!(
            cmd,
            format!("\"C:/Program Files/App (x86)/app.exe\" hook {ID} claude")
        );
        assert!(is_ours(&cmd, ID, Agent::Claude));
        assert!(!is_ours(&cmd, ID, Agent::Codex));
        assert_eq!(
            command_line(r"D:\bin\app.exe", ID, Agent::Claude),
            format!("D:/bin/app.exe hook {ID} claude")
        );
        assert!(is_ours(&format!("{L} hook {ID} claude"), ID, Agent::Claude));
        assert!(!is_ours(
            &format!("\"\" hook {ID} claude"),
            ID,
            Agent::Claude
        ));
        assert!(!is_ours(
            &format!("{L} hook {ID} claude extra"),
            ID,
            Agent::Claude
        ));
        // Codex runs the words without a shell: the path as it is, a TOML
        // string with its backslashes escaped.
        let p = plan_codex(None, l, ID, false);
        let after = String::from_utf8(p.new.expect("written")).unwrap();
        let doc: toml::Table = toml::from_str(&after).unwrap();
        assert_eq!(doc["notify"][0].as_str(), Some(l));
        // And it is known as this plugin's again.
        let again = plan_codex(Some(after.as_bytes()), l, ID, true);
        assert!(again.new.is_some(), "{}", again.note);
    }

    // Broken, a word with a quote, a backslash or a control character
    // would end the string or the line of the person's Codex config, or
    // come back as another word.
    #[test]
    fn a_toml_string_reads_back_as_the_same_word() {
        for word in [
            "plain",
            r"C:\Users\dana\app.exe",
            "say \"hi\"",
            "two\nlines\r\n",
            "tab\there",
            "bell\u{7}, escape\u{1b}, delete\u{7f}, c1\u{85}",
            "\u{8}\u{c}",
            "] # not a comment",
            "ünïcödé 日本",
            "",
        ] {
            let line = format!("w = {}\n", toml_string(word));
            assert_eq!(line.lines().count(), 1, "{line:?}");
            let doc: toml::Table =
                toml::from_str(&line).unwrap_or_else(|e| panic!("{line:?}: {e}"));
            assert_eq!(doc["w"].as_str(), Some(word), "{line:?}");
        }
    }

    #[test]
    fn claude_install_into_a_missing_file_and_back() {
        let p = plan_claude(None, L, ID, 120, false);
        let new = p.new.clone().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&new).unwrap();
        let pr = &v["hooks"]["PermissionRequest"][0];
        assert_eq!(pr["matcher"], "*");
        assert_eq!(pr["hooks"][0]["type"], "command");
        assert_eq!(pr["hooks"][0]["command"], format!("{L} hook {ID} claude"));
        assert_eq!(pr["hooks"][0]["timeout"], 130);
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["timeout"], 10);
        assert!(v["hooks"]["Stop"][0].get("matcher").is_none());
        assert!(p.diff.starts_with("--- ~/.claude/settings.json\n"));
        assert!(p.note.contains("130 s"));
        // Installing again changes nothing; removing gives an empty object.
        let again = plan_claude(Some(&new), L, ID, 120, false);
        assert_eq!(again.new, None);
        let gone = plan_claude(Some(&new), L, ID, 120, true);
        assert_eq!(String::from_utf8(gone.new.unwrap()).unwrap(), "{}\n");
    }

    #[test]
    fn claude_keeps_the_users_hooks_and_order() {
        let user = br#"{
  "model": "x",
  "hooks": {
    "Stop": [
      {"hooks": [{"type": "command", "command": "notify-send done"}]}
    ]
  },
  "zeta": 1
}"#;
        let p = plan_claude(Some(user), L, ID, 300, false);
        let new = String::from_utf8(p.new.unwrap()).unwrap();
        assert!(new.find("\"model\"").unwrap() < new.find("\"zeta\"").unwrap());
        let v: serde_json::Value = serde_json::from_str(&new).unwrap();
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "notify-send done"
        );
        assert_eq!(
            v["hooks"]["Stop"][1]["hooks"][0]["command"],
            format!("{L} hook {ID} claude")
        );
        assert_eq!(
            v["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"],
            310
        );
        // Removal leaves the user's entry alone.
        let back = plan_claude(Some(new.as_bytes()), L, ID, 300, true);
        let v: serde_json::Value = serde_json::from_slice(&back.new.unwrap()).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(v["hooks"].get("PermissionRequest").is_none());
        // A changed launcher replaces the old entry instead of adding one.
        let moved = plan_claude(Some(new.as_bytes()), "/new/launcher", ID, 300, false);
        let v: serde_json::Value = serde_json::from_slice(&moved.new.unwrap()).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(
            v["hooks"]["Stop"][1]["hooks"][0]["command"],
            format!("/new/launcher hook {ID} claude")
        );
    }

    #[test]
    fn claude_refuses_what_it_cannot_edit_safely() {
        for (bad, why) in [
            (&b"[1]"[..], "not a JSON object"),
            (b"{", "not valid JSON"),
            (br#"{"hooks": 3}"#, "not an object"),
            (br#"{"hooks": {"Stop": {}}}"#, "not a list"),
            (b"\xff", "not UTF-8"),
        ] {
            let p = plan_claude(Some(bad), L, ID, 120, false);
            assert_eq!(p.new, None);
            assert!(p.note.contains(why), "{}", p.note);
        }
        assert_eq!(plan_claude(None, "a b", ID, 120, false).new, None);
    }

    #[test]
    fn codex_notify() {
        let p = plan_codex(None, L, ID, false);
        let text = String::from_utf8(p.new.clone().unwrap()).unwrap();
        assert_eq!(
            text,
            format!("notify = [\"{L}\", \"hook\", \"{ID}\", \"codex\"]\n")
        );
        // Inserted before the first table; removal restores the file.
        let user = "model = \"o3\"\n\n[mcp_servers.x]\ncommand = \"y\"\n";
        let p = plan_codex(Some(user.as_bytes()), L, ID, false);
        let text = String::from_utf8(p.new.unwrap()).unwrap();
        let t: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(t["notify"].as_array().unwrap().len(), 4);
        assert!(t["mcp_servers"]["x"].get("notify").is_none());
        let back = plan_codex(Some(text.as_bytes()), L, ID, true);
        assert_eq!(String::from_utf8(back.new.unwrap()).unwrap(), user);
        // Another program's notify is never replaced.
        let other = "notify = [\n  \"python3\",\n  \"/x/notify.py\",\n]\nmodel = \"o3\"\n";
        let p = plan_codex(Some(other.as_bytes()), L, ID, false);
        assert_eq!(p.new, None);
        assert!(p.note.contains("another notify program"));
        // Ours with an old launcher, multi-line: replaced in place.
        let old = format!(
            "notify = [\n  \"/old\",\n  \"hook\",\n  \"{ID}\",\n  \"codex\",\n]\nmodel = \"o3\"\n"
        );
        let p = plan_codex(Some(old.as_bytes()), L, ID, false);
        let text = String::from_utf8(p.new.unwrap()).unwrap();
        assert_eq!(
            text,
            format!("notify = [\"{L}\", \"hook\", \"{ID}\", \"codex\"]\nmodel = \"o3\"\n")
        );
        assert_eq!(plan_codex(Some(b"x = "), L, ID, false).new, None);
    }

    #[test]
    fn diffs() {
        let d = unified_diff("f", "a\nb\nc\nd\ne\nf\ng\n", "a\nb\nc\nX\ne\nf\ng\n");
        assert_eq!(
            d,
            "--- f\n+++ f (after)\n@@ -1,7 +1,7 @@\n a\n b\n c\n-d\n+X\n e\n f\n g\n"
        );
        let d = unified_diff("f", "", "x\n");
        assert_eq!(d, "--- f\n+++ f (after)\n@@ -0,0 +1,1 @@\n+x\n");
        assert!(token_of(None) == "none" && token_of(Some(b"")).len() == 64);
        assert_eq!(expected_of("none"), "");
    }
}
