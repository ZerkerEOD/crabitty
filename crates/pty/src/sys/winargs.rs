//! Pure helpers for `CreateProcessW` (renderer spec section 8.3): command
//! line quoting, the environment block and program lookup. No `unsafe`, no
//! system calls, so the unit tests below run on every platform.
//!
//! Strings are UTF-16 code units (`Vec<u16>`), what `CreateProcessW` takes.

use std::ffi::OsStr;
use std::io;

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const SPACE: u16 = b' ' as u16;
const EQUALS: u16 = b'=' as u16;

/// UTF-16 code units of an `OsStr` (exact on Windows; through lossy UTF-8
/// elsewhere, which only the tests use).
pub(crate) fn wide(s: &OsStr) -> Vec<u16> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().collect()
    }
    #[cfg(not(windows))]
    {
        s.to_string_lossy().encode_utf16().collect()
    }
}

/// `s` followed by a terminating NUL; fails if `s` contains a NUL.
pub(crate) fn wide_nul(s: &[u16]) -> io::Result<Vec<u16>> {
    if s.contains(&0) {
        return Err(invalid("a string passed to the program contains NUL"));
    }
    let mut out = Vec::with_capacity(s.len() + 1);
    out.extend_from_slice(s);
    out.push(0);
    Ok(out)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Appends `arg` quoted so that the Microsoft C runtime's argument parser
/// (and `CommandLineToArgvW`) yields it unchanged: quoted when empty or
/// when it contains white space or a quote; inside quotes, a run of
/// backslashes is doubled when a quote follows it (an embedded quote or the
/// closing one) and an embedded quote is escaped with a backslash.
/// Source: Microsoft Learn, "Parsing C++ command-line arguments".
fn push_arg(out: &mut Vec<u16>, arg: &[u16]) {
    let needs_quotes = arg.is_empty()
        || arg.iter().any(|&c| {
            c == SPACE || c == u16::from(b'\t') || c == u16::from(b'\n') || c == 0x0b || c == QUOTE
        });
    if !needs_quotes {
        out.extend_from_slice(arg);
        return;
    }
    out.push(QUOTE);
    let mut backslashes = 0usize;
    for &c in arg {
        if c == BACKSLASH {
            backslashes += 1;
            continue;
        }
        if c == QUOTE {
            out.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
        } else {
            out.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        }
        backslashes = 0;
        out.push(c);
    }
    out.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    out.push(QUOTE);
}

/// The NUL-terminated command line: the program always in quotes (the C
/// runtime reads `argv[0]` up to the closing quote without escapes, so a
/// quote inside it cannot be represented), then each argument quoted as
/// [`push_arg`] describes.
///
/// `cmd.exe /c` re-parses its command line with its own rules; a caller
/// that starts `cmd.exe` itself gets the C-runtime quoting, which `cmd`
/// strips again for the common case (Microsoft Learn, `cmd`, "/c"). A
/// program that is a command script is never started with this line:
/// [`script_command_line`].
pub(crate) fn command_line(program: &[u16], args: &[Vec<u16>]) -> io::Result<Vec<u16>> {
    if program.contains(&QUOTE) {
        return Err(invalid("the program name contains a quote"));
    }
    let mut out = Vec::new();
    out.push(QUOTE);
    out.extend_from_slice(program);
    out.push(QUOTE);
    for arg in args {
        out.push(SPACE);
        push_arg(&mut out, arg);
    }
    wide_nul(&out)
}

/// The longest command line `cmd.exe` takes (Microsoft Learn, "Command
/// prompt line string limitation"); it cuts or refuses a longer one.
const SCRIPT_LINE_MAX: usize = 8191;

/// Whether `CreateProcessW` would give the file `program` to the command
/// interpreter: its name ends in `.cmd` or `.bat`. Dots and spaces at the
/// end do not count, because Windows drops them when it opens the file.
pub(crate) fn is_command_script(program: &[u16]) -> bool {
    let end = program
        .iter()
        .rposition(|&c| c != SPACE && c != u16::from(b'.'))
        .map_or(0, |i| i + 1);
    let name = &program[..end];
    name.len() > 4
        && [".cmd", ".bat"].iter().any(|e| {
            let e: Vec<u16> = e.encode_utf16().collect();
            same_name(&name[name.len() - 4..], &e)
        })
}

/// Why `text` cannot stand in a line for a command script, as the end of
/// a sentence; `None` when it can.
fn refused_in_script(text: &[u16]) -> Option<&'static str> {
    text.iter().find_map(|&c| match c {
        QUOTE => Some("a double quote"),
        0x25 => Some("a percent sign"),
        0x0a | 0x0d => Some("a line break"),
        0..=0x1f | 0x7f..=0x9f => Some("a control character"),
        _ => None,
    })
}

/// Whether `arg` means itself to `cmd` and to a script without quotes:
/// only ASCII letters, digits and marks that neither of them reads as a
/// separator or an operator.
fn plain_in_script(arg: &[u16]) -> bool {
    !arg.is_empty()
        && arg.iter().all(|&c| {
            u8::try_from(c)
                .is_ok_and(|c| c.is_ascii_alphanumeric() || br"#$*+-./:?@\_".contains(&c))
        })
}

/// The NUL-terminated command line that makes the command interpreter
/// `cmd` (its full path) run the command script `script` with `args`.
///
/// Two readers split this line, neither by the rules of [`push_arg`]:
/// `cmd` looks for operators and variables in it, then the script splits
/// what is left at spaces, commas, semicolons and equals signs. So:
/// - `/d` runs no AutoRun command, `/e:ON` gives scripts the extensions
///   they are written for, `/v:OFF` makes `!` an ordinary character;
/// - all after `/c` is in one more pair of quotes, which `cmd` takes away
///   (Microsoft Learn, `cmd`: with more than two quotes on the line the
///   first and the last go). Without that pair it took away the script's
///   own first quote as soon as an argument had quotes too;
/// - an argument is in quotes unless [`plain_in_script`]; inside quotes
///   `&`, `|`, `<`, `>`, `^`, brackets and separators mean themselves.
///
/// What quotes do not make safe is refused, never rewritten: a `"` ends
/// the quotes, `%NAME%` is replaced inside them, a line break ends the
/// command. A backslash before the closing quote is refused as well: the
/// script would read it as itself, but the program the script passes it on
/// to would read an open quote. So is a line longer than `cmd` takes.
pub(crate) fn script_command_line(
    cmd: &[u16],
    script: &[u16],
    args: &[Vec<u16>],
) -> io::Result<Vec<u16>> {
    let refuse = |message: String| io::Error::new(io::ErrorKind::InvalidInput, message);
    if let Some(what) = refused_in_script(script) {
        return Err(refuse(format!(
            "the path of a command script (.cmd or .bat) cannot contain {what}"
        )));
    }
    let mut out = Vec::new();
    out.push(QUOTE);
    out.extend_from_slice(cmd);
    out.push(QUOTE);
    out.extend(" /e:ON /v:OFF /d /c \"\"".encode_utf16());
    out.extend_from_slice(script);
    out.push(QUOTE);
    for (i, arg) in args.iter().enumerate() {
        let n = i + 1;
        if let Some(what) = refused_in_script(arg) {
            return Err(refuse(format!(
                "argument {n} contains {what}, which cannot be passed safely to a command \
                 script (.cmd or .bat)"
            )));
        }
        out.push(SPACE);
        if plain_in_script(arg) {
            out.extend_from_slice(arg);
            continue;
        }
        if arg.last() == Some(&BACKSLASH) {
            return Err(refuse(format!(
                "argument {n} needs quotes and ends with a backslash, which cannot be passed \
                 safely to a command script (.cmd or .bat)"
            )));
        }
        out.push(QUOTE);
        out.extend_from_slice(arg);
        out.push(QUOTE);
    }
    out.push(QUOTE);
    if out.len() > SCRIPT_LINE_MAX {
        return Err(refuse(format!(
            "the arguments are too long for a command script (.cmd or .bat): Windows takes \
             {SCRIPT_LINE_MAX} characters"
        )));
    }
    wide_nul(&out)
}

fn upper(c: u16) -> u16 {
    if (u16::from(b'a')..=u16::from(b'z')).contains(&c) {
        c - 32
    } else {
        c
    }
}

/// Windows variable names compare without regard to case. ASCII case is
/// folded; other characters compare by code unit (names outside ASCII are
/// rare and the documented sort is "Unicode order, without regard to
/// locale").
fn same_name(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| upper(x) == upper(y))
}

fn name_key(name: &[u16]) -> Vec<u16> {
    name.iter().map(|&c| upper(c)).collect()
}

/// An environment as name/value pairs, built from `inherited` and then the
/// changes in order (`Some` sets, `None` removes).
pub(crate) fn environment(
    inherited: impl IntoIterator<Item = (Vec<u16>, Vec<u16>)>,
    changes: &[(Vec<u16>, Option<Vec<u16>>)],
) -> io::Result<Vec<(Vec<u16>, Vec<u16>)>> {
    let mut vars: Vec<(Vec<u16>, Vec<u16>)> = inherited.into_iter().collect();
    for (name, value) in changes {
        // A leading `=` is allowed: the per-drive directories (`=C:`).
        if name.is_empty() || name.contains(&0) || name[1..].contains(&EQUALS) {
            return Err(invalid("invalid environment variable name"));
        }
        vars.retain(|(existing, _)| !same_name(existing, name));
        if let Some(value) = value {
            if value.contains(&0) {
                return Err(invalid("an environment variable value contains NUL"));
            }
            vars.push((name.clone(), value.clone()));
        }
    }
    Ok(vars)
}

/// The value of `name` in `vars`, compared without regard to ASCII case.
pub(crate) fn lookup<'a>(vars: &'a [(Vec<u16>, Vec<u16>)], name: &str) -> Option<&'a [u16]> {
    let name: Vec<u16> = name.encode_utf16().collect();
    vars.iter()
        .find(|(n, _)| same_name(n, &name))
        .map(|(_, v)| v.as_slice())
}

/// The block `CreateProcessW` takes with `CREATE_UNICODE_ENVIRONMENT`:
/// `name=value\0` entries sorted by name without regard to case, then a
/// final `\0` (Microsoft Learn, "Changing environment variables"). An empty
/// environment is two NULs.
pub(crate) fn environment_block(vars: &[(Vec<u16>, Vec<u16>)]) -> Vec<u16> {
    let mut sorted: Vec<&(Vec<u16>, Vec<u16>)> = vars.iter().collect();
    sorted.sort_by_cached_key(|(name, _)| name_key(name));
    let mut block = Vec::new();
    for (name, value) in sorted {
        block.extend_from_slice(name);
        block.push(EQUALS);
        block.extend_from_slice(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// The endings tried for a name that has none, in this order. The list is
/// fixed and `PATHEXT` is not read: it would let an environment variable,
/// which a project's folder or a parent program can set, decide which type
/// of file runs. It also names types that only a shell can start.
const PROGRAM_ENDINGS: [&str; 3] = [".exe", ".cmd", ".bat"];

/// Whether `dir` names a folder wherever it is read: `C:\...` or `\\...`.
fn is_full_path(dir: &[u16]) -> bool {
    let sep = |c: Option<&u16>| c.is_some_and(|&c| c == BACKSLASH || c == u16::from(b'/'));
    (sep(dir.first()) && sep(dir.get(1)))
        || (dir.get(1) == Some(&u16::from(b':')) && sep(dir.get(2)))
}

/// Whether `program` is more than a bare name: it has a separator or a
/// drive.
pub(crate) fn is_path(program: &[u16]) -> bool {
    let marks = [BACKSLASH, u16::from(b'/'), u16::from(b':')];
    program.iter().any(|c| marks.contains(c))
}

/// Finds a bare program name (no path separator or drive) on `path` (the
/// child's `PATH`, `;`-separated). A name with an ending is looked up as
/// written. One without is looked up in each folder with
/// [`PROGRAM_ENDINGS`], and the first match wins, so a folder's `.cmd`
/// goes before a later folder's `.exe`, as in a shell. Only when no folder
/// has one of those is a file of exactly the name taken: beside `x.cmd`,
/// `npm` writes a script `x` for other systems.
///
/// A name with a separator is returned unchanged. The current folder is
/// never searched, neither by itself (as `CreateProcessW` would) nor
/// through an entry of `path` that is not a full path.
pub(crate) fn resolve_program(
    program: &[u16],
    path: Option<&[u16]>,
    is_file: impl Fn(&[u16]) -> bool,
) -> Option<Vec<u16>> {
    if is_path(program) {
        return Some(program.to_vec());
    }
    let bases: Vec<Vec<u16>> = path?
        .split(|&c| c == u16::from(b';'))
        .map(|dir| dir.iter().copied().filter(|&c| c != QUOTE).collect())
        .filter(|dir: &Vec<u16>| is_full_path(dir))
        .map(|mut base| {
            if !base.ends_with(&[BACKSLASH]) && !base.ends_with(&[u16::from(b'/')]) {
                base.push(BACKSLASH);
            }
            base.extend_from_slice(program);
            base
        })
        .collect();
    if !program.contains(&u16::from(b'.')) {
        let with_ending = bases.iter().find_map(|base| {
            PROGRAM_ENDINGS.iter().find_map(|e| {
                let mut file = base.clone();
                file.extend(e.encode_utf16());
                is_file(&file).then_some(file)
            })
        });
        if with_ending.is_some() {
            return with_ending;
        }
    }
    bases.into_iter().find(|base| is_file(base))
}

/// An `io::Error` for a failed `HRESULT`: the Win32 error inside a
/// `FACILITY_WIN32` result, else the raw value in the message.
pub(crate) fn hresult_error(hr: i32) -> io::Error {
    let bits = hr.cast_unsigned();
    if bits & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((bits & 0xFFFF).cast_signed())
    } else {
        io::Error::other(format!("HRESULT 0x{bits:08X}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn s(w: &[u16]) -> String {
        String::from_utf16(w).unwrap()
    }

    fn line(program: &str, args: &[&str]) -> String {
        let args: Vec<Vec<u16>> = args.iter().map(|a| w(a)).collect();
        let mut out = command_line(&w(program), &args).unwrap();
        assert_eq!(out.pop(), Some(0));
        s(&out)
    }

    /// Splits a command line the way the Microsoft C runtime documents it
    /// (Learn, "Parsing C++ command-line arguments"), for round trips.
    fn parse_args(line: &str) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        let mut args = Vec::new();
        // argv[0]: up to the closing quote, no escapes.
        assert_eq!(chars[0], '"');
        i += 1;
        while chars[i] != '"' {
            i += 1;
        }
        i += 1;
        loop {
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i >= chars.len() {
                return args;
            }
            let mut arg = String::new();
            let mut quoted = false;
            while i < chars.len() {
                let c = chars[i];
                if c == '\\' {
                    let mut n = 0;
                    while i < chars.len() && chars[i] == '\\' {
                        n += 1;
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '"' {
                        arg.extend(std::iter::repeat_n('\\', n / 2));
                        if n % 2 == 1 {
                            arg.push('"');
                            i += 1;
                        }
                    } else {
                        arg.extend(std::iter::repeat_n('\\', n));
                    }
                    continue;
                }
                if c == '"' {
                    if quoted && i + 1 < chars.len() && chars[i + 1] == '"' {
                        arg.push('"');
                        i += 2;
                        continue;
                    }
                    quoted = !quoted;
                    i += 1;
                    continue;
                }
                if !quoted && (c == ' ' || c == '\t') {
                    break;
                }
                arg.push(c);
                i += 1;
            }
            args.push(arg);
        }
    }

    #[test]
    fn quoting_cases() {
        assert_eq!(line("C:\\a b\\p.exe", &[]), "\"C:\\a b\\p.exe\"");
        assert_eq!(line("p", &["plain", "a b", ""]), "\"p\" plain \"a b\" \"\"");
        assert_eq!(line("p", &["c\\\\"]), "\"p\" c\\\\");
        assert_eq!(line("p", &["d\\ e\\"]), "\"p\" \"d\\ e\\\\\"");
        assert_eq!(line("p", &["q\"r"]), "\"p\" \"q\\\"r\"");
        assert_eq!(line("p", &["x\\\"y"]), "\"p\" \"x\\\\\\\"y\"");
    }

    #[test]
    fn quoting_round_trips() {
        let cases = [
            "",
            " ",
            "a",
            "a b",
            "\\",
            "\\\\",
            "a\\",
            "a\\ b\\",
            "\"",
            "\\\"",
            "a\"b c",
            "tab\there",
            "new\nline",
            "%PATH% ^& |",
            "trailing\\\\\\",
            "ünïcödé ✓",
        ];
        let args: Vec<&str> = cases.to_vec();
        let parsed = parse_args(&line("p", &args));
        assert_eq!(
            parsed,
            cases.iter().map(|c| c.to_string()).collect::<Vec<_>>()
        );
    }

    const CMD: &str = r"C:\Windows\System32\cmd.exe";

    fn script_line(script: &str, args: &[&str]) -> io::Result<String> {
        let args: Vec<Vec<u16>> = args.iter().map(|a| w(a)).collect();
        let mut out = script_command_line(&w(CMD), &w(script), &args)?;
        assert_eq!(out.pop(), Some(0));
        Ok(s(&out))
    }

    // Broken, a script under another spelling of its name would be started
    // by the system itself, with a line made for other programs.
    #[test]
    fn command_scripts_are_known_by_their_names() {
        for yes in [r"C:\x\a.cmd", r"C:\x\a.BAT", r"C:\x\a.Cmd. .", "a.b.bat "] {
            assert!(is_command_script(&w(yes)), "{yes:?}");
        }
        for no in [
            r"C:\x\a.exe",
            r"C:\x.cmd\a",
            r"C:\x\a.cmdx",
            "cmd",
            ".cmd",
            "",
            " . ",
        ] {
            assert!(!is_command_script(&w(no)), "{no:?}");
        }
    }

    // Broken, a script would not be found once an argument has a space, or
    // an operator in an argument would be read by the command interpreter.
    #[test]
    fn script_lines() {
        let head = r#""C:\Windows\System32\cmd.exe" /e:ON /v:OFF /d /c "#;
        let script = r"C:\a & b\x.cmd";
        for (args, rest) in [
            (&[][..], r#"""C:\a & b\x.cmd"""#),
            (&["--resume", "id-1"], r#"""C:\a & b\x.cmd" --resume id-1""#),
            (
                &["two words", "last"],
                r#"""C:\a & b\x.cmd" "two words" last""#,
            ),
            (&["", r"C:\dir\"], r#"""C:\a & b\x.cmd" "" C:\dir\""#),
            (
                &["&calc", "a|b", "a^b", "<in", ">out", "(x)", "!PATH!"],
                r#"""C:\a & b\x.cmd" "&calc" "a|b" "a^b" "<in" ">out" "(x)" "!PATH!"""#,
            ),
            (
                &["a,b", "a;b", "a=b", "caf\u{e9}", "~"],
                "\"\"C:\\a & b\\x.cmd\" \"a,b\" \"a;b\" \"a=b\" \"caf\u{e9}\" \"~\"\"",
            ),
        ] {
            assert_eq!(
                script_line(script, args).unwrap(),
                format!("{head}{rest}"),
                "{args:?}"
            );
        }
    }

    // Broken, a folder's or a session's name could run a command of its
    // own, or be replaced by a variable's value, in a script's line.
    #[test]
    fn what_a_script_cannot_be_given_is_refused() {
        let script = r"C:\x\a.cmd";
        for (arg, what) in [
            ("say \"hi\"", "a double quote"),
            ("\" & calc", "a double quote"),
            ("%PATH%", "a percent sign"),
            ("100%", "a percent sign"),
            ("a\nb", "a line break"),
            ("a\rb", "a line break"),
            ("a\0b", "a control character"),
            ("a\tb", "a control character"),
            ("a\u{1a}b", "a control character"),
            ("a\u{7f}b", "a control character"),
            ("a\u{85}b", "a control character"),
            (r"C:\two words\", "ends with a backslash"),
        ] {
            let e = script_line(script, &["first", arg]).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{arg:?}");
            let e = e.to_string();
            assert!(e.contains("argument 2"), "{arg:?}: {e}");
            assert!(e.contains(what), "{arg:?}: {e}");
        }
        for path in [r"C:\100%\a.cmd", "C:\\a\"b\\a.cmd", "C:\\a\nb\\a.cmd"] {
            let e = script_line(path, &[]).unwrap_err().to_string();
            assert!(e.contains("the path of a command script"), "{path:?}: {e}");
        }
        // The longest line that goes, and one character more.
        let used = script_line(script, &["x"]).unwrap().len();
        let fits = "x".repeat(SCRIPT_LINE_MAX - used + 1);
        assert_eq!(
            script_line(script, &[&fits]).unwrap().len(),
            SCRIPT_LINE_MAX
        );
        let e = script_line(script, &[&format!("{fits}x")]).unwrap_err();
        assert!(e.to_string().contains("too long"), "{e}");
    }

    #[test]
    fn quote_in_program_or_nul_rejected() {
        assert!(command_line(&w("a\"b"), &[]).is_err());
        assert!(command_line(&w("p"), &[w("a\0b")]).is_err());
    }

    #[test]
    fn environment_changes_ignore_case_and_sort() {
        let inherited = vec![
            (w("Path"), w("C:\\Windows")),
            (w("zeta"), w("1")),
            (w("=C:"), w("C:\\work")),
            (w("Gone"), w("x")),
        ];
        let changes = vec![
            (w("PATH"), Some(w("C:\\bin"))),
            (w("GONE"), None),
            (w("alpha"), Some(w("a=b"))),
        ];
        let vars = environment(inherited, &changes).unwrap();
        assert_eq!(lookup(&vars, "path").map(s).as_deref(), Some("C:\\bin"));
        assert_eq!(lookup(&vars, "gone"), None);
        let block = environment_block(&vars);
        assert_eq!(
            s(&block),
            "=C:=C:\\work\0alpha=a=b\0PATH=C:\\bin\0zeta=1\0\0"
        );
    }

    #[test]
    fn empty_environment_block() {
        assert_eq!(environment_block(&[]), vec![0, 0]);
    }

    #[test]
    fn invalid_environment_rejected() {
        for name in ["", "A=B", "A\0"] {
            assert!(
                environment(Vec::new(), &[(w(name), Some(w("v")))]).is_err(),
                "{name:?}"
            );
        }
        assert!(environment(Vec::new(), &[(w("A"), Some(w("v\0")))]).is_err());
    }

    #[test]
    fn program_lookup() {
        let files = [
            "C:\\Windows\\System32\\cmd.exe",
            "D:\\tools\\run.bat",
            "E:\\x\\noext",
        ];
        let is_file = |p: &[u16]| files.contains(&s(p).as_str());
        let path = w("\"C:\\Windows\\System32\";;D:\\tools\\;E:\\x");
        let find = |name: &str| resolve_program(&w(name), Some(&path), is_file).map(|p| s(&p));
        assert_eq!(
            find("cmd").as_deref(),
            Some("C:\\Windows\\System32\\cmd.exe")
        );
        assert_eq!(
            find("cmd.exe").as_deref(),
            Some("C:\\Windows\\System32\\cmd.exe")
        );
        assert_eq!(find("run.bat").as_deref(), Some("D:\\tools\\run.bat"));
        assert_eq!(find("noext").as_deref(), Some("E:\\x\\noext"));
        assert_eq!(find("missing"), None);
        assert_eq!(
            find("C:\\any\\thing.exe").as_deref(),
            Some("C:\\any\\thing.exe")
        );
        assert_eq!(resolve_program(&w("cmd"), None, is_file), None);
    }

    // Broken, an agent that npm installed could not be started by its
    // name, another file than a shell's would be started, or a file of the
    // folder a pane happens to be in.
    #[test]
    fn a_command_script_is_found_by_its_name() {
        let find = |files: &[&str], path: &str, name: &str| {
            resolve_program(&w(name), Some(&w(path)), |p| files.contains(&s(p).as_str()))
                .map(|p| s(&p))
        };
        let all = [
            r"C:\a\x",
            r"C:\a\x.bat",
            r"C:\a\x.cmd",
            r"C:\a\x.exe",
            r"C:\b\x.exe",
        ];
        let both = r"C:\a;C:\b";
        // In one folder: .exe, .cmd, .bat.
        assert_eq!(find(&all, both, "x").as_deref(), Some(all[3]));
        // An earlier folder's script goes before a later folder's program.
        let no_exe = [all[0], all[1], all[2], all[4]];
        assert_eq!(find(&no_exe, both, "x").as_deref(), Some(all[2]));
        assert_eq!(find(&[all[1], all[4]], both, "x").as_deref(), Some(all[1]));
        // npm's script for other systems never hides a program.
        assert_eq!(find(&[all[0], all[4]], both, "x").as_deref(), Some(all[4]));
        assert_eq!(find(&[all[0]], both, "x").as_deref(), Some(all[0]));
        // With an ending, as written.
        assert_eq!(find(&all, both, "x.cmd").as_deref(), Some(all[2]));
        assert_eq!(find(&[r"C:\a\x.cmd.exe"], both, "x.cmd"), None);
        assert_eq!(find(&[r"C:\a\x.ps1", r"C:\a\x.js"], both, "x"), None);
        // Nothing that depends on the current folder or drive.
        let here = [
            "x.exe",
            r".\x.exe",
            r"\x.exe",
            r"bin\x.exe",
            r"\bin\x.exe",
            r"C:x.exe",
            r"C:\x.exe",
        ];
        for path in ["", ";", ".", r".\", "bin", r"\bin", r"\", "C:"] {
            assert_eq!(find(&here, path, "x"), None, "{path:?}");
        }
        assert_eq!(
            find(&[r"\\server\share\x.cmd"], r"\\server\share", "x").as_deref(),
            Some(r"\\server\share\x.cmd")
        );
    }

    #[test]
    fn wide_strings() {
        assert_eq!(wide(OsStr::new("aé")), w("aé"));
        assert_eq!(wide_nul(&w("ab")).unwrap(), vec![97, 98, 0]);
        assert!(wide_nul(&[97, 0]).is_err());
    }

    #[test]
    fn hresults() {
        // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)
        let e = hresult_error(0x8007_0002_u32.cast_signed());
        assert_eq!(e.raw_os_error(), Some(2));
        let e = hresult_error(0x8000_4005_u32.cast_signed());
        assert!(e.to_string().contains("0x80004005"));
    }
}
