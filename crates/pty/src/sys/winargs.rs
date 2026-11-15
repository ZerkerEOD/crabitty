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
/// `cmd.exe /c` re-parses its command line with its own rules; callers
/// passing a script to `cmd.exe` get the C-runtime quoting, which `cmd`
/// strips again for the common case (Microsoft Learn, `cmd`, "/c").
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

/// Finds a bare program name (no path separator or drive) on `path` (the
/// child's `PATH`, `;`-separated): for each directory, `name.exe` when the
/// name has no extension, then `name` itself. A name with a separator is
/// returned unchanged. Searching ourselves keeps `CreateProcessW` from
/// looking in our executable's or current directory first.
pub(crate) fn resolve_program(
    program: &[u16],
    path: Option<&[u16]>,
    is_file: impl Fn(&[u16]) -> bool,
) -> Option<Vec<u16>> {
    let is_sep = |c: u16| c == BACKSLASH || c == u16::from(b'/') || c == u16::from(b':');
    if program.iter().any(|&c| is_sep(c)) {
        return Some(program.to_vec());
    }
    let has_extension = program.contains(&u16::from(b'.'));
    let exe: Vec<u16> = ".exe".encode_utf16().collect();
    for dir in path?.split(|&c| c == u16::from(b';')) {
        let dir: Vec<u16> = dir.iter().copied().filter(|&c| c != QUOTE).collect();
        if dir.is_empty() {
            continue;
        }
        let mut base = dir;
        if !base.ends_with(&[BACKSLASH]) && !base.ends_with(&[u16::from(b'/')]) {
            base.push(BACKSLASH);
        }
        base.extend_from_slice(program);
        if !has_extension {
            let mut with_exe = base.clone();
            with_exe.extend_from_slice(&exe);
            if is_file(&with_exe) {
                return Some(with_exe);
            }
        }
        if is_file(&base) {
            return Some(base);
        }
    }
    None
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
