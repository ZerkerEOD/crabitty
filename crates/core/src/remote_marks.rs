//! The one command that carries the command marks to a host reached over
//! ssh, for that login only, with nothing written on the host.
//!
//! A connection opened from the SSH Manager may run `ssh -t -- <alias>
//! <word>`, where `<word>` is [`posix_command`] (a POSIX login shell) or
//! [`powershell_command`] (a Windows server). The word is a constant of
//! the build: it is made from the scripts in
//! `crates/core/shell-integration/remote/` and nothing else, so it holds
//! no path, host name, user name, setting or secret of this computer.
//!
//! **The POSIX word** is
//!
//! ```text
//! exec /bin/sh -c '<P>' sh '<bash>' '<zsh>' '<fish>'
//! ```
//!
//! sshd hands it to the person's login shell with `-c`, whatever that
//! shell is. `<P>` (`remote/boot.sh`) picks bash, zsh or fish by the base
//! name of `$SHELL`, decodes only the script it needs with `printf` and
//! starts that shell with it; any other shell, and any shell it cannot
//! start that way, gets `exec "$SHELL" -l`, the login the person would
//! have had. The three scripts are encoded for the format of `printf`:
//! `\` becomes `\134`, `'` `\047`, `!` `\041`, a newline `\012` (every
//! byte outside printable ASCII becomes `\ooo`), and `%` becomes `%%`.
//!
//! So the word is one line, every script in it is in single quotes, and no
//! quoted part holds a `'`, a `!`, a newline, or a backslash that is not
//! followed by three octal digits. Under those limits single quotes mean
//! the same in every POSIX shell, in fish (where only `\\` and `\'` are
//! escapes inside them) and in csh (where `!` and a newline are the
//! dangers).
//!
//! **The PowerShell word** is `powershell -NoLogo -NoExit -EncodedCommand
//! <base64>`, the base64 of the script as UTF-16LE: letters, digits, `+`,
//! `/` and `=` only, the same to cmd and to PowerShell as the server's
//! default shell.
//!
//! **Comments.** Before a script goes into a word, every line that starts
//! with `#` after optional blanks, and every empty line, is removed. Nothing
//! cleverer: the scripts never put a comment after code on a line. `<P>`
//! is then made one line: the blanks that start a line are removed and the
//! lines are joined with one space (every line of `boot.sh` ends where a
//! space may follow).

use std::sync::OnceLock;

/// The most bytes either word may have. Both stay far below it (the POSIX
/// word is about 6 KiB); a Windows server whose default shell is cmd
/// takes at most 8191 characters, which the PowerShell word stays under.
pub const MAX_REMOTE_COMMAND: usize = 16 * 1024;

/// The most characters cmd takes on one command line.
const CMD_LINE_LIMIT: usize = 8191;

const BOOT: &str = include_str!("../shell-integration/remote/boot.sh");
const BASH: &str = include_str!("../shell-integration/remote/integration.bash");
const ZSH: &str = include_str!("../shell-integration/remote/integration.zsh");
const FISH: &str = include_str!("../shell-integration/remote/integration.fish");
const POWERSHELL: &str = include_str!("../shell-integration/remote/integration.ps1");

/// The one remote command word for `ssh -t -- <alias> <word>`, for a POSIX
/// login shell.
pub fn posix_command() -> &'static str {
    static WORD: OnceLock<String> = OnceLock::new();
    WORD.get_or_init(|| {
        let word = build_posix();
        if let Err(why) = check_posix_word(&word) {
            panic!("the remote command breaks its rules: {why}");
        }
        word
    })
}

/// The same for a Windows server: `powershell -NoLogo -NoExit
/// -EncodedCommand <base64>`.
pub fn powershell_command() -> &'static str {
    static WORD: OnceLock<String> = OnceLock::new();
    WORD.get_or_init(|| {
        let word = build_powershell();
        if let Err(why) = check_powershell_word(&word) {
            panic!("the remote PowerShell command breaks its rules: {why}");
        }
        word
    })
}

// ---------------------------------------------------------------- building

/// The text without its comment lines and empty lines: a line whose first
/// character after blanks (spaces and tabs) is `#` goes, and so does a line
/// of blanks only. Every kept line ends with a newline.
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let rest = line.trim_start_matches([' ', '\t']);
        if rest.is_empty() || rest.starts_with('#') {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `boot.sh` as one line: comments and empty lines removed, the blanks
/// that start each line removed, the lines joined with one space.
fn boot_line() -> String {
    strip_comments(BOOT)
        .lines()
        .map(|l| l.trim_start_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` encoded for the format of `printf`: `%` as `%%`; `\`, `'`, `!`
/// and every byte outside printable ASCII as `\` and three octal digits;
/// every other byte as it is.
fn encode_printf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    for &b in text.as_bytes() {
        match b {
            b'%' => out.push_str("%%"),
            b'\\' | b'\'' | b'!' => push_octal(&mut out, b),
            0x20..=0x7e => out.push(char::from(b)),
            _ => push_octal(&mut out, b),
        }
    }
    out
}

fn push_octal(out: &mut String, b: u8) {
    out.push('\\');
    out.push(char::from(b'0' + (b >> 6)));
    out.push(char::from(b'0' + ((b >> 3) & 7)));
    out.push(char::from(b'0' + (b & 7)));
}

fn build_posix() -> String {
    format!(
        "exec /bin/sh -c '{}' sh '{}' '{}' '{}'",
        boot_line(),
        encode_printf(&strip_comments(BASH)),
        encode_printf(&strip_comments(ZSH)),
        encode_printf(&strip_comments(FISH)),
    )
}

/// The PowerShell script as it is sent (comments removed).
fn powershell_script() -> String {
    strip_comments(POWERSHELL)
}

fn build_powershell() -> String {
    let utf16: Vec<u8> = powershell_script()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    format!(
        "powershell -NoLogo -NoExit -EncodedCommand {}",
        base64(&utf16)
    )
}

/// Standard base64 (RFC 4648 section 4) with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(char::from(ALPHABET[(n >> 18) as usize & 63]));
        out.push(char::from(ALPHABET[(n >> 12) as usize & 63]));
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[(n >> 6) as usize & 63])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[n as usize & 63])
        } else {
            '='
        });
    }
    out
}

// ---------------------------------------------------------------- rules

/// The rules of the POSIX word: at most [`MAX_REMOTE_COMMAND`] bytes, one
/// line of printable ASCII, the shape `exec /bin/sh -c '…' sh '…' '…' '…'`,
/// and inside every quoted part no `'`, no `!`, and no backslash that is
/// not followed by three octal digits.
fn check_posix_word(word: &str) -> Result<(), String> {
    if word.len() > MAX_REMOTE_COMMAND {
        return Err(format!("{} bytes", word.len()));
    }
    if let Some(b) = word.bytes().find(|b| !(0x20..=0x7e).contains(b)) {
        return Err(format!("byte {b:#04x} is not printable ASCII"));
    }
    let parts: Vec<&str> = word.split('\'').collect();
    let shape = parts.len() == 9
        && parts[0] == "exec /bin/sh -c "
        && parts[2] == " sh "
        && parts[4] == " "
        && parts[6] == " "
        && parts[8].is_empty();
    if !shape {
        return Err("not of the shape exec /bin/sh -c '…' sh '…' '…' '…'".to_owned());
    }
    for (i, quoted) in [parts[1], parts[3], parts[5], parts[7]].iter().enumerate() {
        if quoted.is_empty() {
            return Err(format!("quoted part {i} is empty"));
        }
        if quoted.contains('!') {
            return Err(format!("quoted part {i} holds a !"));
        }
        let b = quoted.as_bytes();
        for (j, &c) in b.iter().enumerate() {
            if c == b'\\' {
                let octal =
                    b.len() >= j + 4 && b[j + 1..j + 4].iter().all(|d| (b'0'..=b'7').contains(d));
                if !octal {
                    return Err(format!(
                        "quoted part {i} has a backslash without three octal digits at {j}"
                    ));
                }
            }
        }
        // `printf` would read a format that starts with `-` as an option.
        if i > 0 && quoted.starts_with('-') {
            return Err(format!("quoted part {i} starts with -"));
        }
    }
    Ok(())
}

/// The rules of the PowerShell word: at most [`MAX_REMOTE_COMMAND`] bytes
/// and at most what cmd takes on one line, the fixed start, then base64
/// only (no quote of either kind, no blank).
fn check_powershell_word(word: &str) -> Result<(), String> {
    if word.len() > MAX_REMOTE_COMMAND || word.len() > CMD_LINE_LIMIT {
        return Err(format!("{} bytes", word.len()));
    }
    let Some(b64) = word.strip_prefix("powershell -NoLogo -NoExit -EncodedCommand ") else {
        return Err("not of the shape powershell -NoLogo -NoExit -EncodedCommand …".to_owned());
    };
    if b64.is_empty() || b64.len() % 4 != 0 {
        return Err("the base64 part has a wrong length".to_owned());
    }
    if let Some(c) = b64
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')))
    {
        return Err(format!("{c:?} in the base64 part"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `printf "<format>"` writes for a format made by
    /// [`encode_printf`]: `%%` is `%`, `\ooo` is that byte. Anything else
    /// after `%` or `\` is refused, because `printf` would read it as a
    /// conversion or another escape.
    fn printf_decode(format: &str) -> Result<Vec<u8>, String> {
        let b = format.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'%' => {
                    if b.get(i + 1) != Some(&b'%') {
                        return Err(format!("a lone % at {i}"));
                    }
                    out.push(b'%');
                    i += 2;
                }
                b'\\' => {
                    let digits = b.get(i + 1..i + 4).ok_or(format!("short escape at {i}"))?;
                    if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                        return Err(format!("not an octal escape at {i}"));
                    }
                    let v = digits.iter().fold(0u32, |v, d| v * 8 + u32::from(d - b'0'));
                    out.push(u8::try_from(v).map_err(|_| format!("escape above 255 at {i}"))?);
                    i += 4;
                }
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        Ok(out)
    }

    fn quoted_parts(word: &str) -> Vec<&str> {
        let parts: Vec<&str> = word.split('\'').collect();
        vec![parts[1], parts[3], parts[5], parts[7]]
    }

    fn base64_decode(text: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let value = |c: u8| ALPHABET.iter().position(|&a| a == c).unwrap() as u32;
        let mut out = Vec::new();
        for chunk in text.as_bytes().chunks(4) {
            let pad = chunk.iter().filter(|&&c| c == b'=').count();
            let n = chunk
                .iter()
                .map(|&c| if c == b'=' { 0 } else { value(c) })
                .fold(0u32, |n, v| (n << 6) | v);
            let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
            out.extend_from_slice(&bytes[..3 - pad]);
        }
        out
    }

    /// Words that must never be in what is sent: the product's names, the
    /// terminal's private variables and the job secret's variable.
    fn forbidden() -> Vec<String> {
        let mut words = vec![
            crabitty_brand::PRODUCT_NAME.to_ascii_lowercase(),
            crabitty_brand::DIR_NAME.to_ascii_lowercase(),
            crabitty_brand::ENV_PREFIX.to_ascii_lowercase(),
            crabitty_brand::BINARY_NAME.to_ascii_lowercase(),
            "jobs_token".to_owned(),
            "6133".to_owned(),
        ];
        words.extend(
            crate::integration::private_variables()
                .into_iter()
                .map(|v| v.to_ascii_lowercase()),
        );
        words
    }

    #[test]
    fn the_posix_word_keeps_its_rules() {
        // Broken, this shows the rule the word breaks: more than one line,
        // a quote or `!` inside a quoted part, a stray backslash, or more
        // bytes than the limit (the same check `posix_command` asserts).
        let word = posix_command();
        check_posix_word(word).unwrap();
        assert!(!word.contains('\n') && !word.contains('\r'));
        assert!(word.len() <= MAX_REMOTE_COMMAND, "{} bytes", word.len());
        assert!(word.starts_with("exec /bin/sh -c '"));
        assert!(word.ends_with('\''));
    }

    #[test]
    fn the_rule_check_refuses_what_it_must() {
        // Broken, a word with a quote, a `!`, a newline, a lone backslash
        // or a wrong shape would pass the check that guards the real one.
        let good = "exec /bin/sh -c 'a\\134' sh 'b' 'c' 'd'";
        assert!(check_posix_word(good).is_ok());
        for bad in [
            "exec /bin/sh -c 'a' sh 'b' 'c'",
            "exec /bin/sh -c 'a!' sh 'b' 'c' 'd'",
            "exec /bin/sh -c 'a\\n' sh 'b' 'c' 'd'",
            "exec /bin/sh -c 'a\\13' sh 'b' 'c' 'd'",
            "exec /bin/sh -c 'a\\138' sh 'b' 'c' 'd'",
            "exec /bin/sh -c 'a\n' sh 'b' 'c' 'd'",
            "exec /bin/sh -c 'a' sh 'b' 'c' 'd' 'e'",
            "exec /bin/sh -c 'a' sh '-b' 'c' 'd'",
            "exec /bin/bash -c 'a' sh 'b' 'c' 'd'",
        ] {
            assert!(check_posix_word(bad).is_err(), "{bad:?} passed");
        }
        let long = format!(
            "exec /bin/sh -c 'a' sh '{}' 'c' 'd'",
            "b".repeat(MAX_REMOTE_COMMAND)
        );
        assert!(check_posix_word(&long).is_err());
    }

    #[test]
    fn the_word_is_the_same_bytes_on_every_call() {
        // Broken, the word would depend on something that changes (a
        // setting, the environment, a time), so it could carry it.
        let a = posix_command();
        let b = posix_command();
        assert!(std::ptr::eq(a, b));
        assert_eq!(a, build_posix(), "a fresh build gives the same bytes");
        assert_eq!(powershell_command(), build_powershell());
    }

    #[test]
    fn printf_turns_each_part_back_into_its_script() {
        // Broken, a script would reach the shell changed: a byte encoded
        // the wrong way, a `%` read as a conversion, or a comment line left
        // in or a code line taken out.
        let parts = quoted_parts(posix_command());
        for (part, script) in parts[1..].iter().zip([BASH, ZSH, FISH]) {
            let decoded = printf_decode(part).unwrap();
            assert_eq!(String::from_utf8(decoded).unwrap(), strip_comments(script));
        }
        // Every byte value survives the round trip.
        let all: Vec<u8> = (1..=127u8).collect();
        let text = String::from_utf8(all.clone()).unwrap();
        assert_eq!(printf_decode(&encode_printf(&text)).unwrap(), all);
        assert_eq!(
            encode_printf("a'b!c\\d%e\nf"),
            "a\\047b\\041c\\134d%%e\\012f"
        );
    }

    #[test]
    fn comments_go_and_code_stays() {
        // Broken, a comment would be sent (bytes and a word an
        // interactive zsh cannot read), or a line of code would be lost.
        let text = "# top\n  # indented\n\t# tab\n\ncode # not a comment line\n  more\n#\n";
        assert_eq!(strip_comments(text), "code # not a comment line\n  more\n");
        for script in [BASH, ZSH, FISH, POWERSHELL] {
            let sent = strip_comments(script);
            assert!(!sent.lines().any(|l| l.trim_start().starts_with('#')));
            // Every code line of the file is still there, in order.
            let code: Vec<&str> = script
                .lines()
                .filter(|l| {
                    let t = l.trim_start();
                    !t.is_empty() && !t.starts_with('#')
                })
                .collect();
            assert_eq!(sent.lines().collect::<Vec<_>>(), code);
        }
    }

    #[test]
    fn the_scripts_stay_small_and_plain() {
        // Broken, a script would have grown past about 3 KiB, or would
        // carry a byte outside printable ASCII that the encoding must then
        // spell out.
        for (name, script) in [
            ("bash", BASH),
            ("zsh", ZSH),
            ("fish", FISH),
            ("powershell", POWERSHELL),
        ] {
            let sent = strip_comments(script);
            assert!(sent.len() <= 3 * 1024, "{name}: {} bytes", sent.len());
            assert!(
                sent.bytes()
                    .all(|b| b == b'\n' || (0x20..=0x7e).contains(&b)),
                "{name} has a byte outside printable ASCII"
            );
        }
    }

    #[test]
    fn the_program_is_one_plain_line() {
        // Broken, the program that picks the shell would hold a quote, a
        // `!`, a newline or a backslash the login shell could read, or
        // would decode a script it does not need.
        let p = boot_line();
        assert!(!p.contains('\'') && !p.contains('!') && !p.contains('\n'));
        assert_eq!(quoted_parts(posix_command())[0], p);
        for needle in ["printf \"$1\"", "printf \"$2\"", "printf \"$3\""] {
            assert_eq!(p.matches(needle).count(), 1, "{needle}");
        }
        assert!(p.ends_with("exec \"${SHELL:-/bin/sh}\" -l"));
        // POSIX only.
        for word in ["local ", "[[", "]]", "function ", "<<<", "$'"] {
            assert!(!p.contains(word), "{word}");
        }
    }

    #[test]
    fn nothing_of_this_computer_or_the_product_is_sent() {
        // Broken, the word would name the product, the terminal's
        // variables or job secret, a local path or this account, which a
        // host's process list and logs would then show.
        let posix = posix_command().to_ascii_lowercase();
        let ps_utf16 = base64_decode(powershell_command().rsplit(' ').next().unwrap());
        let ps: Vec<u16> = ps_utf16
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let ps = String::from_utf16(&ps).unwrap().to_ascii_lowercase();
        let mut decoded = String::new();
        for part in &quoted_parts(posix_command())[1..] {
            decoded.push_str(&String::from_utf8(printf_decode(part).unwrap()).unwrap());
        }
        let decoded = decoded.to_ascii_lowercase();
        for text in [&posix, &ps, &decoded] {
            for word in forbidden() {
                assert!(!text.contains(&word), "{word:?} is in the word");
            }
            for path in ["/home/", "/users/", "c:\\users", "/tmp/", "/run/user"] {
                assert!(!text.contains(path), "{path:?} is in the word");
            }
            for var in ["USER", "LOGNAME", "USERNAME"] {
                if let Ok(name) = std::env::var(var)
                    && name.len() >= 5
                {
                    assert!(
                        !text.contains(&name.to_ascii_lowercase()),
                        "the account name"
                    );
                }
            }
        }
    }

    #[test]
    fn the_powershell_word_is_base64_of_the_script() {
        // Broken, the server would run another script than the one in
        // this folder, or the word would hold a quote or a blank that cmd
        // or PowerShell would split or strip.
        let word = powershell_command();
        check_powershell_word(word).unwrap();
        assert!(!word.contains('"') && !word.contains('\''));
        assert!(word.len() <= CMD_LINE_LIMIT, "{} characters", word.len());
        let b64 = word.rsplit(' ').next().unwrap();
        let bytes = base64_decode(b64);
        let units: Vec<u16> = bytes
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), powershell_script());
        // The encoder against the examples of RFC 4648 section 10.
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
            assert_eq!(base64_decode(coded), plain.as_bytes());
        }
    }

    #[test]
    fn the_scripts_carry_marks_only() {
        // Broken, a script sent to a host would carry the job report, read
        // a variable the terminal sets locally, export a variable, or
        // leave the loop variable of the bash login files behind.
        for script in [BASH, ZSH, FISH, POWERSHELL] {
            let sent = strip_comments(script);
            for mark in ["133;A", "133;B", "133;C", "133;D", "]7;file://"] {
                assert!(sent.contains(mark), "{mark}");
            }
            assert!(!sent.contains("6133"));
            assert!(!sent.contains("export "));
            assert!(!sent.contains("set -gx") && !sent.contains("set -x"));
            assert!(!sent.contains("$env:"));
        }
        let bash = strip_comments(BASH);
        assert!(bash.contains("builtin unset __mark_f"));
        assert!(bash.contains("builtin exec 3<&-"));
        assert!(bash.contains(".bash_logout"));
        for file in [".bash_profile", ".bash_login", ".profile", "/etc/profile"] {
            assert!(bash.contains(file), "{file}");
        }
        let fish = strip_comments(FISH);
        assert!(fish.contains("status test-feature mark-prompt"));
        let zsh = strip_comments(ZSH);
        assert!(zsh.contains("precmd_functions") && zsh.contains("preexec_functions"));
        // The person's options are not touched: the only option set is a
        // local one, inside a function that starts with `emulate -L zsh`.
        assert_eq!(
            zsh.matches("setopt").count(),
            zsh.matches("builtin setopt no_multibyte").count()
        );
        assert!(zsh.starts_with("() {\n  builtin emulate -L zsh\n"));
    }
}
