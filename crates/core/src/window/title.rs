//! A tab's default title (daily-driver spec 3.7). The mode is the
//! `tabs.title` setting, applied by `TerminalWindow::set_tab_title_mode`
//! when the window is made and on every reload that changes it (live).
//!
//! What a tab shows, first match wins:
//! 1. the user's name for the tab (rename; handled by the caller);
//! 2. with `"program"`: exactly what the program set (OSC 0
//!    or 2), as before this module;
//! 3. with a template: the template with its fields filled in;
//! 4. `auto` (the default): the program's title when it says more than the
//!    bare working directory some shells set by default (fish sets `~` or
//!    `~/dir`; a `user@host: ~/dir` title names the host and is kept);
//!    then the profile's title; otherwise one made from what is known
//!    about the focused pane:
//!    - the program running in the foreground when it is not the shell
//!      (`vim · crabshell`), and for `ssh` its destination (`user@host`);
//!    - the working directory, shortened to its last component (or the last
//!      two when the last one is short or generic, `crabshell/src`); the
//!      home directory as `~`, then with the shell's name (`fish ~`);
//!    - a remote working directory (OSC 7 from another host) as
//!      `host:dir`.
//!
//! Titles are program-controlled text: they are only displayed, never
//! interpreted.

/// What is known about a pane when its tab's title is made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TitleFacts {
    /// The program's title (OSC 0/2), possibly empty.
    pub program_title: String,
    /// The shell's name: the pane program's file name (`fish`).
    pub shell: String,
    /// The working directory (OSC 7 path, else the process's own).
    pub cwd: Option<String>,
    /// The host of an OSC 7 directory that is not this machine.
    pub remote_host: Option<String>,
    /// The home directory.
    pub home: Option<String>,
    /// The foreground program's name when it is not the shell.
    pub foreground: Option<String>,
    /// The destination of a foreground `ssh` (`user@host`).
    pub ssh_destination: Option<String>,
}

/// The `tabs.title` setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TitleMode {
    /// Our default (module docs).
    Auto,
    /// Exactly what the program sets.
    Program,
    /// A template with `{title}`, `{program}`, `{shell}`, `{dir}`, `{cwd}`
    /// and `{host}`.
    Template(String),
}

impl TitleMode {
    /// Parses the setting: `""` and `"auto"` are [`TitleMode::Auto`],
    /// `"program"` is [`TitleMode::Program`], anything with a `{` is a
    /// template, and anything else is `auto`.
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "" | "auto" => Self::Auto,
            "program" => Self::Program,
            t if t.contains('{') => Self::Template(t.to_owned()),
            _ => Self::Auto,
        }
    }
}

/// Directory names too generic to stand alone in a title.
const GENERIC: &[&str] = &[
    "src", "lib", "bin", "doc", "docs", "test", "tests", "build", "target", "tmp", "etc", "usr",
    "local", "share", "include", "scripts", "app", "apps", "pkg", "cmd", "internal", "crates",
    "packages", "web", "server", "client", "config", "out", "dist",
];

/// The working directory as a title: `~` for the home directory, else the
/// last component, or the last two when the last is short or generic.
pub fn short_dir(path: &str, home: Option<&str>) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    let home = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty());
    let is_home = |dir: &str| home.is_some_and(|h| same_folder(dir, h));
    if is_home(trimmed) {
        return "~".to_owned();
    }
    let mut parts = trimmed.rsplit('/');
    let last = parts.next().unwrap_or_default();
    let needs_parent = last.chars().count() <= 3 || GENERIC.contains(&last);
    if !needs_parent {
        return last.to_owned();
    }
    let parent_path = &trimmed[..trimmed.len() - last.len()];
    let parent_path = parent_path.trim_end_matches('/');
    if parent_path.is_empty() {
        return format!("/{last}");
    }
    if is_home(parent_path) {
        return format!("~/{last}");
    }
    let parent = parent_path.rsplit('/').next().unwrap_or_default();
    format!("{parent}/{last}")
}

/// Whether `dir`, a folder as a shell reports it (OSC 7: `/home/dana`; on
/// Windows `/C:/Users/dana`, RFC 8089 appendix E.2), is `home` as the
/// environment gives it (`/home/dana`; on Windows `C:\Users\dana`). A
/// Windows home is compared in the form the shell reports, without regard
/// to the case of ASCII letters, as Windows compares names.
fn same_folder(dir: &str, home: &str) -> bool {
    if dir == home {
        return true;
    }
    let b = home.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let reported = format!("/{}", home.replace('\\', "/"));
        return dir.eq_ignore_ascii_case(reported.trim_end_matches('/'));
    }
    false
}

/// Whether a program's title says no more than a directory: empty, the
/// shell's name, a path (`~`, `~/x`, `/x`), or such a path after the
/// shell's name. A `user@host: ~` title says more (the host) and is kept.
pub fn is_bare_directory(title: &str, shell: &str) -> bool {
    let t = title.trim();
    if t.is_empty() || (!shell.is_empty() && t == shell) {
        return true;
    }
    let rest = t
        .strip_prefix(shell)
        .filter(|r| !shell.is_empty() && r.starts_with(' '))
        .map_or(t, str::trim);
    let path_like = |s: &str| {
        (s == "~" || s.starts_with("~/") || s.starts_with('/')) && !s.contains(char::is_whitespace)
    };
    path_like(rest)
}

/// The title for `facts` under `mode`; `None` when nothing is known (the
/// caller falls back to the profile, the program and `Tab N`).
pub fn compose(facts: &TitleFacts, mode: &TitleMode) -> Option<String> {
    let program_title = facts.program_title.trim();
    match mode {
        TitleMode::Program => (!program_title.is_empty()).then(|| program_title.to_owned()),
        TitleMode::Template(t) => {
            let out = fill(t, facts);
            (!out.is_empty()).then_some(out)
        }
        TitleMode::Auto => {
            if !program_title.is_empty() && !is_bare_directory(program_title, &facts.shell) {
                return Some(program_title.to_owned());
            }
            Some(auto(facts)).filter(|s| !s.is_empty())
        }
    }
}

fn dir_part(facts: &TitleFacts) -> Option<String> {
    let cwd = facts.cwd.as_deref()?;
    let home = if facts.remote_host.is_some() {
        None
    } else {
        facts.home.as_deref()
    };
    let d = short_dir(cwd, home);
    Some(match &facts.remote_host {
        Some(h) => format!("{h}:{d}"),
        None => d,
    })
}

fn auto(facts: &TitleFacts) -> String {
    let dir = dir_part(facts);
    if let Some(dest) = facts.ssh_destination.as_deref().filter(|d| !d.is_empty()) {
        return dest.to_owned();
    }
    if let Some(fg) = facts.foreground.as_deref().filter(|f| !f.is_empty()) {
        return match dir {
            Some(d) => format!("{fg} \u{b7} {d}"),
            None => fg.to_owned(),
        };
    }
    match dir {
        Some(d) if d == "~" && !facts.shell.is_empty() => format!("{} ~", facts.shell),
        Some(d) => d,
        None => facts.shell.clone(),
    }
}

/// Fills a template; unknown fields are left as written, empty fields
/// vanish, runs of spaces collapse.
fn fill(template: &str, facts: &TitleFacts) -> String {
    let dir = dir_part(facts).unwrap_or_default();
    let program = facts
        .ssh_destination
        .clone()
        .or_else(|| facts.foreground.clone())
        .unwrap_or_else(|| facts.shell.clone());
    let host = facts.remote_host.clone().unwrap_or_default();
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        let Some(close) = after.find('}') else {
            out.push_str(after);
            rest = "";
            break;
        };
        let value = match &after[1..close] {
            "title" => Some(facts.program_title.trim().to_owned()),
            "program" => Some(program.clone()),
            "shell" => Some(facts.shell.clone()),
            "dir" => Some(dir.clone()),
            "cwd" => Some(facts.cwd.clone().unwrap_or_default()),
            "host" => Some(host.clone()),
            _ => None,
        };
        match value {
            Some(v) => out.push_str(&v),
            None => out.push_str(&after[..=close]),
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A program's name from a path or `argv[0]`: the file name, without a
/// Windows `.exe` and a login shell's leading `-`.
pub fn program_name(program: &str) -> String {
    let base = program
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    let base = base.strip_prefix('-').unwrap_or(base);
    let base = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    base.to_owned()
}

/// The words of a command line that name the program and its arguments:
/// split at white space (no shell quoting), without leading `NAME=value`
/// assignments and the wrappers `sudo`, `doas`, `env`, `time`, `nohup`,
/// `exec`, `command` and `builtin` (with their options).
pub fn command_words(line: &str) -> Vec<String> {
    const WRAPPERS: &[&str] = &[
        "sudo", "doas", "env", "time", "nohup", "exec", "command", "builtin",
    ];
    let words: Vec<&str> = line.split_whitespace().collect();
    let mut i = 0;
    while let Some(w) = words.get(i) {
        let assignment = w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        });
        if assignment
            || WRAPPERS.contains(w)
            || (i > 0 && w.starts_with('-') && WRAPPERS.contains(&words[i - 1]))
        {
            i += 1;
        } else {
            break;
        }
    }
    words[i..].iter().map(|w| (*w).to_owned()).collect()
}

/// The home directory (`HOME`; Windows `USERPROFILE`), read once.
pub fn home_dir() -> Option<String> {
    static HOME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()
            .filter(|h| !h.is_empty())
    })
    .clone()
}

/// The destination of an `ssh` command line (`argv` without the program):
/// the first argument that is not an option or an option's value.
pub fn ssh_destination(args: &[String]) -> Option<String> {
    // Options of OpenSSH's ssh(1) that take a value.
    const WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            return it.next().cloned();
        }
        if let Some(opts) = a.strip_prefix('-') {
            // `-p22` carries its value; `-p 22` takes the next argument.
            if let Some(pos) = opts.find(|c| WITH_VALUE.contains(c))
                && pos + 1 == opts.len()
            {
                it.next();
            }
            continue;
        }
        return Some(a.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(title: &str, cwd: Option<&str>) -> TitleFacts {
        TitleFacts {
            program_title: title.into(),
            shell: "fish".into(),
            cwd: cwd.map(Into::into),
            home: Some("/home/u".into()),
            ..TitleFacts::default()
        }
    }

    #[test]
    fn home_shows_the_shell_name() {
        let f = facts("~", Some("/home/u"));
        assert_eq!(compose(&f, &TitleMode::Auto).as_deref(), Some("fish ~"));
    }

    #[test]
    fn a_directory_shows_its_last_component() {
        let f = facts("~/P/crabshell", Some("/home/u/Programming/crabshell"));
        assert_eq!(compose(&f, &TitleMode::Auto).as_deref(), Some("crabshell"));
        let f = facts("", Some("/home/u/Programming/crabshell/src"));
        assert_eq!(
            compose(&f, &TitleMode::Auto).as_deref(),
            Some("crabshell/src")
        );
        let f = facts("", Some("/home/u/src"));
        assert_eq!(compose(&f, &TitleMode::Auto).as_deref(), Some("~/src"));
        assert_eq!(short_dir("/", None), "/");
        assert_eq!(short_dir("/etc", None), "/etc");
        assert_eq!(short_dir("/srv/www/", None), "srv/www");
    }

    /// Broken, this shows the home folder on Windows (`C:\Users\dana` in
    /// the environment, `/C:/Users/dana` from the shell) not shown as `~`,
    /// or a folder that only starts like it taken for it.
    #[test]
    fn a_windows_home_is_known_in_the_form_the_shell_reports() {
        let home = Some(r"C:\Users\dana");
        assert_eq!(short_dir("/C:/Users/dana", home), "~");
        assert_eq!(short_dir("/c:/users/Dana/", home), "~");
        assert_eq!(short_dir("/C:/Users/dana/src", home), "~/src");
        assert_eq!(short_dir("/C:/Users/dana/work", home), "work");
        assert_eq!(short_dir("/C:/Users/dana2", home), "dana2");
        assert_eq!(short_dir("/D:/Users/dana", home), "dana");
        assert_eq!(short_dir("/C:/Users/dana", Some(r"C:\Users\dana\")), "~");
    }

    #[test]
    fn a_program_title_with_more_than_a_directory_wins() {
        let f = facts("vim notes.txt", Some("/home/u"));
        assert_eq!(
            compose(&f, &TitleMode::Auto).as_deref(),
            Some("vim notes.txt")
        );
        // fish while a command runs: "cmd ~".
        let f = facts("printf 'x' ~", Some("/home/u"));
        assert_eq!(
            compose(&f, &TitleMode::Auto).as_deref(),
            Some("printf 'x' ~")
        );
    }

    #[test]
    fn bare_directory_titles() {
        for t in ["", "~", "~/x/y", "/etc", "fish", "fish ~", "fish /tmp"] {
            assert!(is_bare_directory(t, "fish"), "{t:?}");
        }
        for t in ["vim", "htop", "user@host: ~", "~ build", "fish: job"] {
            assert!(!is_bare_directory(t, "fish"), "{t:?}");
        }
    }

    #[test]
    fn the_foreground_program_and_ssh() {
        let mut f = facts("~", Some("/home/u/work/crabshell"));
        f.foreground = Some("cargo".into());
        assert_eq!(
            compose(&f, &TitleMode::Auto).as_deref(),
            Some("cargo \u{b7} crabshell")
        );
        f.foreground = Some("ssh".into());
        f.ssh_destination = Some("me@box".into());
        assert_eq!(compose(&f, &TitleMode::Auto).as_deref(), Some("me@box"));
    }

    #[test]
    fn a_remote_directory_names_its_host() {
        let mut f = facts("", Some("/srv/app"));
        f.remote_host = Some("box".into());
        assert_eq!(
            compose(&f, &TitleMode::Auto).as_deref(),
            Some("box:srv/app")
        );
        // The local home is not the remote one.
        let mut f = facts("", Some("/home/u"));
        f.remote_host = Some("box".into());
        assert_eq!(compose(&f, &TitleMode::Auto).as_deref(), Some("box:home/u"));
    }

    #[test]
    fn program_mode_is_the_old_behaviour() {
        let f = facts("~", Some("/home/u"));
        assert_eq!(compose(&f, &TitleMode::Program).as_deref(), Some("~"));
        let f = facts("", Some("/home/u"));
        assert_eq!(compose(&f, &TitleMode::Program), None);
    }

    #[test]
    fn templates() {
        let mut f = facts("~", Some("/home/u/work/crabshell"));
        f.foreground = Some("cargo".into());
        let m = TitleMode::parse("{program}: {dir} {nope}");
        assert_eq!(compose(&f, &m).as_deref(), Some("cargo: crabshell {nope}"));
        let m = TitleMode::parse("{host} {dir}");
        assert_eq!(compose(&f, &m).as_deref(), Some("crabshell"));
        assert_eq!(TitleMode::parse("program"), TitleMode::Program);
        assert_eq!(TitleMode::parse(""), TitleMode::Auto);
        assert_eq!(TitleMode::parse("whatever"), TitleMode::Auto);
        let m = TitleMode::parse("{title");
        assert_eq!(compose(&f, &m).as_deref(), Some("{title"));
    }

    #[test]
    fn program_names_and_command_words() {
        assert_eq!(program_name("/usr/bin/fish"), "fish");
        assert_eq!(program_name("-zsh"), "zsh");
        assert_eq!(
            program_name(r"C:\Program Files\PowerShell\pwsh.exe"),
            "pwsh"
        );
        assert_eq!(
            command_words("RUST_LOG=1 sudo -E cargo build"),
            ["cargo", "build"]
        );
        assert_eq!(command_words("vim a.txt"), ["vim", "a.txt"]);
        assert!(command_words("").is_empty());
    }

    #[test]
    fn ssh_destinations() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(ssh_destination(&a(&["me@box"])).as_deref(), Some("me@box"));
        assert_eq!(
            ssh_destination(&a(&["-p", "22", "-A", "me@box", "ls"])).as_deref(),
            Some("me@box")
        );
        assert_eq!(
            ssh_destination(&a(&["-p22", "box"])).as_deref(),
            Some("box")
        );
        assert_eq!(ssh_destination(&a(&["-v"])), None);
    }
}
