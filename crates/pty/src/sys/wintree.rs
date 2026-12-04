//! Pure helpers for the Windows process facts (`winproc.rs`): which process
//! of a process snapshot is a pane's foreground program, how a command line
//! splits into its arguments, and what folder a process's current
//! directory names. No `unsafe`, no system calls, so the unit tests below
//! run on every platform.
//!
//! Windows has no foreground process group. A pane's foreground program is
//! defined here as the youngest live descendant of the pane's first program
//! that is not a console host (`conhost.exe`, `OpenConsole.exe`); when there
//! is none, the first program itself. Descendants are found through the
//! parent ids of a snapshot, and a process counts as the child of another
//! only when it is not older than it: a parent id may name a process that
//! ended and whose number was given to a newer one.
//!
//! Strings are UTF-16 code units, as the system gives them.

/// One process of a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    /// Its id.
    pub(crate) pid: u32,
    /// The id of the process that started it (it may have ended since).
    pub(crate) parent: u32,
    /// The name of its image file (`notepad.exe`).
    pub(crate) name: Vec<u16>,
}

/// At most this many descendants of a pane's program are looked at.
pub(crate) const MAX_DESCENDANTS: usize = 256;

/// At most this many arguments are split off a command line.
pub(crate) const MAX_ARGS: usize = 64;

/// The longest current directory taken, in UTF-16 code units (the longest
/// path Windows allows).
pub(crate) const MAX_FOLDER_UNITS: usize = 32_767;

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const SPACE: u16 = b' ' as u16;
const TAB: u16 = b'\t' as u16;
const COLON: u16 = b':' as u16;

/// Whether `a` is `b` (ASCII), case aside.
fn eq_ascii_case(a: &[u16], b: &str) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.bytes())
            .all(|(&x, y)| u8::try_from(x).is_ok_and(|x| x.eq_ignore_ascii_case(&y)))
}

/// Whether an image name is a console host: the process that draws a
/// console, which a program that opens a console of its own starts, and
/// which is never what runs in a pane.
pub(crate) fn is_console_host(name: &[u16]) -> bool {
    eq_ascii_case(name, "conhost.exe") || eq_ascii_case(name, "openconsole.exe")
}

/// The descendants of `root` in `rows`, breadth first, at most
/// [`MAX_DESCENDANTS`]. `created` gives a process's creation time
/// (comparable numbers), `None` when the system will not tell it; a
/// process older than the process its parent id names is not its child.
/// Never `root` itself, never process 0.
pub(crate) fn descendants(
    rows: &[Row],
    root: u32,
    created: &dyn Fn(u32) -> Option<u64>,
) -> Vec<u32> {
    let mut found: Vec<u32> = Vec::new();
    let mut next = 0usize;
    let mut parents = vec![root];
    // `parents[next..]` are the processes whose children are not looked
    // for yet; each process is visited once (`found` and `root`).
    while next < parents.len() && found.len() < MAX_DESCENDANTS {
        let p = parents[next];
        next += 1;
        let born = created(p);
        for r in rows {
            if r.parent != p || r.pid == 0 || r.pid == root || found.contains(&r.pid) {
                continue;
            }
            if let (Some(parent), Some(child)) = (born, created(r.pid))
                && child < parent
            {
                continue;
            }
            found.push(r.pid);
            parents.push(r.pid);
            if found.len() >= MAX_DESCENDANTS {
                break;
            }
        }
    }
    found
}

/// A pane's foreground program (module docs): the youngest of the
/// descendants of `root` that is not a console host; among equals, and
/// for processes whose age is not told, the one found last (the deeper
/// one). `root` when there is none.
pub(crate) fn foreground(rows: &[Row], root: u32, created: &dyn Fn(u32) -> Option<u64>) -> u32 {
    let name = |pid: u32| {
        rows.iter()
            .find(|r| r.pid == pid)
            .map(|r| r.name.as_slice())
    };
    descendants(rows, root, created)
        .into_iter()
        .enumerate()
        .filter(|(_, pid)| !name(*pid).is_some_and(is_console_host))
        .max_by_key(|(i, pid)| (created(*pid).unwrap_or(0), *i))
        .map_or(root, |(_, pid)| pid)
}

fn blank(c: u16) -> bool {
    c == SPACE || c == TAB
}

/// The arguments of a Windows command line, split as the Microsoft C
/// runtime does (Microsoft Learn, "Parsing C++ command-line arguments"):
/// the program name runs to the next white space, or inside quotes to the
/// closing quote, with no escapes; in the arguments, `2n` backslashes and a
/// quote give `n` backslashes and open or close a quoted part, `2n + 1`
/// backslashes and a quote give `n` backslashes and a quote, `""` inside a
/// quoted part gives a quote, other backslashes are themselves. At most
/// [`MAX_ARGS`] arguments.
pub(crate) fn split_command_line(line: &[u16]) -> Vec<Vec<u16>> {
    let mut out: Vec<Vec<u16>> = Vec::new();
    let mut i = 0usize;
    while i < line.len() && blank(line[i]) {
        i += 1;
    }
    if i >= line.len() {
        return out;
    }
    // The program name.
    let mut program = Vec::new();
    let mut quoted = false;
    while i < line.len() {
        let c = line[i];
        if c == QUOTE {
            quoted = !quoted;
        } else if blank(c) && !quoted {
            break;
        } else {
            program.push(c);
        }
        i += 1;
    }
    out.push(program);
    // The arguments.
    loop {
        while i < line.len() && blank(line[i]) {
            i += 1;
        }
        if i >= line.len() || out.len() >= MAX_ARGS {
            return out;
        }
        let mut arg = Vec::new();
        let mut quoted = false;
        while i < line.len() {
            let c = line[i];
            if c == BACKSLASH {
                let start = i;
                while i < line.len() && line[i] == BACKSLASH {
                    i += 1;
                }
                let n = i - start;
                if i < line.len() && line[i] == QUOTE {
                    arg.extend(std::iter::repeat_n(BACKSLASH, n / 2));
                    if n % 2 == 1 {
                        arg.push(QUOTE);
                        i += 1;
                    }
                } else {
                    arg.extend(std::iter::repeat_n(BACKSLASH, n));
                }
                continue;
            }
            if c == QUOTE {
                if quoted && line.get(i + 1) == Some(&QUOTE) {
                    arg.push(QUOTE);
                    i += 2;
                    continue;
                }
                quoted = !quoted;
                i += 1;
                continue;
            }
            if blank(c) && !quoted {
                break;
            }
            arg.push(c);
            i += 1;
        }
        out.push(arg);
    }
}

/// The folder a process's current directory (its `DosPath`, which ends
/// with a backslash) names, as Windows writes folders: a drive (`C:\`) or
/// a share (`\\server\share`), without the trailing backslash except at a
/// drive's root. `None` for anything else (an empty or overlong text, a
/// NUL, a relative or device path).
pub(crate) fn folder(dos_path: &[u16]) -> Option<Vec<u16>> {
    if dos_path.is_empty() || dos_path.len() > MAX_FOLDER_UNITS || dos_path.contains(&0) {
        return None;
    }
    let drive = dos_path.len() >= 3
        && u8::try_from(dos_path[0]).is_ok_and(|c| c.is_ascii_alphabetic())
        && dos_path[1] == COLON
        && dos_path[2] == BACKSLASH;
    let share = dos_path.len() >= 3
        && dos_path[0] == BACKSLASH
        && dos_path[1] == BACKSLASH
        && !matches!(u8::try_from(dos_path[2]), Ok(b'?' | b'.' | b'\\'));
    if !drive && !share {
        return None;
    }
    let mut f = dos_path.to_vec();
    let root = if drive { 3 } else { 2 };
    while f.len() > root && f.last() == Some(&BACKSLASH) {
        f.pop();
    }
    Some(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn row(pid: u32, parent: u32, name: &str) -> Row {
        Row {
            pid,
            parent,
            name: w(name),
        }
    }

    fn split(s: &str) -> Vec<String> {
        split_command_line(&w(s))
            .iter()
            .map(|a| String::from_utf16_lossy(a))
            .collect()
    }

    #[test]
    fn the_foreground_is_the_youngest_descendant_that_is_no_console_host() {
        // 10 the pane's cmd; 11 a PowerShell it runs, 12 the ping that
        // runs; 13 a console host of a console of its own; 20 another
        // pane's program.
        let rows = [
            row(4, 0, "System"),
            row(10, 4, "cmd.exe"),
            row(11, 10, "powershell.exe"),
            row(12, 11, "PING.EXE"),
            row(13, 11, "conhost.exe"),
            row(20, 4, "cmd.exe"),
        ];
        let born = |pid: u32| Some(u64::from(pid));
        assert_eq!(descendants(&rows, 10, &born), [11, 12, 13]);
        assert_eq!(foreground(&rows, 10, &born), 12);
        // Nothing runs: the pane's own program.
        assert_eq!(foreground(&rows, 20, &born), 20);
        // A process older than the one its parent id names is not its
        // child (the parent ended and its number was given again).
        let reused = |pid: u32| Some(if pid == 12 { 1 } else { u64::from(pid) });
        assert_eq!(descendants(&rows, 11, &reused), [13]);
        assert_eq!(foreground(&rows, 11, &reused), 11);
        // Ages not told: the one found last.
        assert_eq!(foreground(&rows, 10, &|_| None), 12);
        // A console host alone is nothing that runs.
        let only_host = [row(10, 4, "cmd.exe"), row(13, 10, "OpenConsole.exe")];
        assert_eq!(foreground(&only_host, 10, &born), 10);
        // Ids that loop end.
        let looped = [row(7, 8, "a.exe"), row(8, 7, "b.exe")];
        assert_eq!(descendants(&looped, 7, &|_| None), [8]);
    }

    #[test]
    fn descendants_are_bounded() {
        let mut rows = vec![row(1, 0, "cmd.exe")];
        for pid in 2..1000 {
            rows.push(row(pid, pid - 1, "x.exe"));
        }
        assert_eq!(descendants(&rows, 1, &|_| None).len(), MAX_DESCENDANTS);
    }

    #[test]
    fn command_lines_split_as_the_c_runtime_splits_them() {
        assert_eq!(split(""), Vec::<String>::new());
        assert_eq!(
            split("  ping -n 3  127.0.0.1 "),
            ["ping", "-n", "3", "127.0.0.1"]
        );
        // The program name: quotes without escapes.
        assert_eq!(
            split(r#""C:\Program Files\a\b.exe" x"#),
            [r"C:\Program Files\a\b.exe", "x"]
        );
        assert_eq!(split(r#"C:\a\b.exe"#), [r"C:\a\b.exe"]);
        // Arguments: Microsoft Learn's table.
        assert_eq!(split(r#"p "a b c" d e"#), ["p", "a b c", "d", "e"]);
        assert_eq!(split(r#"p "ab\"c" "\\" d"#), ["p", r#"ab"c"#, "\\", "d"]);
        assert_eq!(split(r#"p a\\\b d"e f"g h"#), ["p", r"a\\\b", "de fg", "h"]);
        assert_eq!(split(r#"p a\\\"b c d"#), ["p", r#"a\"b"#, "c", "d"]);
        assert_eq!(split(r#"p a\\\\"b c" d e"#), ["p", r"a\\b c", "d", "e"]);
        assert_eq!(split(r#"p a"b"" c d"#), ["p", r#"ab" c d"#]);
        assert_eq!(split(r#"p """#), ["p", ""]);
        assert_eq!(split(r#"p "" x"#), ["p", "", "x"]);
        // What the backend's own quoting writes comes back whole.
        let args = ["a b", r#"q"uote"#, r"tail\", "", r"C:\dir with space\"];
        let wide: Vec<Vec<u16>> = args.iter().map(|a| w(a)).collect();
        let mut line = super::super::winargs::command_line(&w(r"C:\x\prog.exe"), &wide).unwrap();
        line.pop();
        let back: Vec<String> = split_command_line(&line)
            .iter()
            .map(|a| String::from_utf16_lossy(a))
            .collect();
        let mut want = vec![r"C:\x\prog.exe".to_owned()];
        want.extend(args.iter().map(|a| (*a).to_owned()));
        assert_eq!(back, want);
        // Bounded.
        let many = format!("p{}", " x".repeat(500));
        assert_eq!(split(&many).len(), MAX_ARGS);
    }

    #[test]
    fn a_current_directory_names_a_folder_of_a_drive_or_a_share() {
        let f = |s: &str| folder(&w(s)).map(|v| String::from_utf16_lossy(&v));
        assert_eq!(f(r"C:\Users\u\work\").as_deref(), Some(r"C:\Users\u\work"));
        assert_eq!(f(r"C:\").as_deref(), Some(r"C:\"));
        assert_eq!(f(r"d:\x").as_deref(), Some(r"d:\x"));
        assert_eq!(
            f(r"\\server\share\dir\").as_deref(),
            Some(r"\\server\share\dir")
        );
        for bad in [
            "",
            "C:",
            "C:x",
            r"\x",
            r"\\?\C:\x\",
            r"\\.\pipe\",
            "1:\\",
            "x\0y",
        ] {
            assert_eq!(f(bad), None, "{bad:?}");
        }
        assert_eq!(folder(&vec![u16::from(b'a'); MAX_FOLDER_UNITS + 1]), None);
    }
}
