//! A window that is a session of the background session service from its
//! first frame (feature `CLIENT_ENV`): the window's environment for the
//! panes it asks for (`ClientEnv`), a session made from a whole layout
//! (`NewSessionLayout`), a tab that leaves its session and becomes a
//! session of its own (`BreakTab`), both answered `SessionBuilt`.
//!
//! A restored window becomes such a session with what an ordinary
//! restored window shows above each pane's prompt (feature `PRELUDE`,
//! `NewSessionLayout2`): the text it kept and the lines about a program
//! that is not started again or a folder that is gone. The service writes
//! only text and colours of it ([`clean_prelude`]); the window fits it to
//! the message ([`fit_preludes`]).
//!
//! The environment is the window's whole environment, not a list of
//! chosen names: the service takes it only from a local connection of its
//! own account that may manage, a peer that could type any command into a
//! pane anyway. The limits here bound what such a peer may make the
//! service hold; over any of them the message is refused whole, never cut.

use crate::ProtoError;

/// Most variables of one `ClientEnv`.
pub const ENV_VARS_MAX: usize = 1024;
/// Longest variable name, in bytes.
pub const ENV_NAME_MAX: usize = 256;
/// Longest variable value, in bytes.
pub const ENV_VALUE_MAX: usize = 32 << 10;
/// Most bytes of every name and value of one `ClientEnv` together.
pub const ENV_TOTAL_MAX: usize = 256 << 10;
/// Most names the service tries after a taken one when it picks a free
/// name itself (`free_name`).
pub const FREE_NAME_TRIES: u32 = 1024;

/// Whether a name and value may travel in a `ClientEnv`: a name of 1 to
/// [`ENV_NAME_MAX`] bytes without `=` or NUL, a value of at most
/// [`ENV_VALUE_MAX`] bytes without NUL.
fn check_var(name: &str, value: &str) -> Result<(), ProtoError> {
    if name.is_empty() || name.contains(['=', '\0']) {
        return Err(ProtoError::Malformed("environment variable name"));
    }
    if name.len() > ENV_NAME_MAX {
        return Err(ProtoError::TooLarge {
            what: "environment variable name",
            limit: ENV_NAME_MAX as u64,
        });
    }
    if value.len() > ENV_VALUE_MAX {
        return Err(ProtoError::TooLarge {
            what: "environment variable value",
            limit: ENV_VALUE_MAX as u64,
        });
    }
    if value.contains('\0') {
        return Err(ProtoError::Malformed("environment variable value"));
    }
    Ok(())
}

/// Checks a whole `ClientEnv`: at most [`ENV_VARS_MAX`] variables, each
/// as [`check_var`] says, at most [`ENV_TOTAL_MAX`] bytes of names and
/// values together. The first fault refuses the whole list.
///
/// # Errors
/// What is wrong, as the codec reports any cap.
pub fn check_env(vars: &[(String, String)]) -> Result<(), ProtoError> {
    if vars.len() > ENV_VARS_MAX {
        return Err(ProtoError::TooLarge {
            what: "environment variables",
            limit: ENV_VARS_MAX as u64,
        });
    }
    let mut total = 0usize;
    for (k, v) in vars {
        check_var(k, v)?;
        total = total.saturating_add(k.len()).saturating_add(v.len());
        if total > ENV_TOTAL_MAX {
            return Err(ProtoError::TooLarge {
                what: "environment",
                limit: ENV_TOTAL_MAX as u64,
            });
        }
    }
    Ok(())
}

/// Whether the service never takes this variable from a client, whatever
/// it sends: the service's own socket (`<P>_SESSIOND_SOCKET`), the
/// session and pane variables (`<P>_SESSION`, `<P>_PANE`) and what a
/// window sets for its own toolkit (every `GSK_*`, `GDK_DISABLE`,
/// `GDK_DEBUG`).
#[must_use]
pub fn service_owned(name: &str) -> bool {
    if name.starts_with("GSK_") || name == "GDK_DISABLE" || name == "GDK_DEBUG" {
        return true;
    }
    name.strip_prefix(crabitty_brand::ENV_PREFIX)
        .and_then(|rest| rest.strip_prefix('_'))
        .is_some_and(|rest| matches!(rest, "SESSIOND_SOCKET" | "SESSION" | "PANE"))
}

/// The name after `name` when it is taken: its counter plus one (`work-3`
/// after `work-2`, `work-2` after `work`), cut so it stays within `max`
/// bytes. Only the characters of a session name are used, so the result is
/// a valid name whenever `name` is.
#[must_use]
pub fn name_after(name: &str, max: usize) -> String {
    let (stem, n) = match name.rsplit_once('-') {
        Some((s, n)) if !s.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
            match n.parse::<u32>() {
                Ok(n) => (s, n),
                Err(_) => (name, 1),
            }
        }
        _ => (name, 1),
    };
    let tail = format!("-{}", n.saturating_add(1));
    let keep = max.saturating_sub(tail.len()).min(stem.len());
    // Names are ASCII; a cut inside a character cannot happen for one,
    // and for anything else the cut moves back to a boundary.
    let mut keep = keep;
    while !stem.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{tail}", &stem[..keep])
}

/// Most bytes of every pane's prelude of one `NewSessionLayout2`
/// together: the rest of the 1 MiB message is left for its layout and
/// launches.
pub const PRELUDES_TOTAL_MAX: usize = 768 << 10;

/// The longest parameter list of one colour sequence a prelude keeps.
const SGR_PARAMS_MAX: usize = 256;

/// What the service writes of a pane's prelude above its new prompt: text
/// (bytes that are not UTF-8 become U+FFFD), carriage returns and line
/// feeds, and colour and style sequences (`ESC [ … m` with digits, `;`
/// and `:` only). Every other control character and every other escape
/// sequence is dropped whole, so a prelude cannot set a title, write the
/// clipboard, change a mode or answer for the terminal: it shows what an
/// ordinary restored window shows, as rows of text.
#[must_use]
pub fn clean_prelude(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' | '\n' => out.push(c),
            '\u{1b}' => {
                if it.peek() != Some(&'[') {
                    // A two-character sequence (or a string's start): the
                    // escape and the character after it go.
                    it.next();
                    continue;
                }
                it.next();
                let mut params = String::new();
                let mut plain = true;
                let mut last = None;
                while let Some(&d) = it.peek() {
                    if ('\u{20}'..='\u{3f}').contains(&d) {
                        plain &= d.is_ascii_digit() || d == ';' || d == ':';
                        if params.len() < SGR_PARAMS_MAX {
                            params.push(d);
                        } else {
                            plain = false;
                        }
                        it.next();
                    } else {
                        if ('\u{40}'..='\u{7e}').contains(&d) {
                            last = Some(d);
                            it.next();
                        }
                        break;
                    }
                }
                if plain && last == Some('m') {
                    out.push_str("\u{1b}[");
                    out.push_str(&params);
                    out.push('m');
                }
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.into_bytes()
}

/// Cuts `preludes` so that together they hold at most `total` bytes: each
/// pane keeps an equal share at least (a pane that needs less leaves the
/// rest to the others), and a pane over its share loses its oldest rows,
/// cut where a row ends, so its newest rows and the lines at its end stay.
pub fn fit_preludes(preludes: &mut [Vec<u8>], total: usize) {
    let sum = preludes
        .iter()
        .map(Vec::len)
        .fold(0usize, usize::saturating_add);
    if sum <= total {
        return;
    }
    let mut order: Vec<usize> = (0..preludes.len()).collect();
    order.sort_by_key(|&i| preludes[i].len());
    let mut left = total;
    let mut caps = vec![0usize; preludes.len()];
    for (k, &i) in order.iter().enumerate() {
        let share = left / (preludes.len() - k).max(1);
        let cap = preludes[i].len().min(share);
        caps[i] = cap;
        left -= cap;
    }
    for (p, cap) in preludes.iter_mut().zip(caps) {
        if p.len() > cap {
            let start = p.len() - cap;
            match p[start..].windows(2).position(|w| w == b"\r\n") {
                Some(i) => {
                    p.drain(..start + i + 2);
                }
                None => p.clear(),
            }
        }
    }
}

/// Checks the preludes of a `NewSessionLayout2`: at most [`PRELUDES_TOTAL_MAX`]
/// bytes together.
///
/// # Errors
/// [`ProtoError::TooLarge`] over the limit.
pub fn check_preludes(preludes: &[Vec<u8>]) -> Result<(), ProtoError> {
    let total = preludes
        .iter()
        .map(Vec::len)
        .fold(0usize, usize::saturating_add);
    if total > PRELUDES_TOTAL_MAX {
        return Err(ProtoError::TooLarge {
            what: "pane preludes",
            limit: PRELUDES_TOTAL_MAX as u64,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(n: usize, name: usize, value: usize) -> Vec<(String, String)> {
        (0..n)
            .map(|i| {
                let k = format!("{i:0>width$}", width = name.max(4));
                (k[..name.max(1)].to_owned(), "v".repeat(value))
            })
            .collect()
    }

    #[test]
    fn the_environment_limits_hold_at_their_edges() {
        assert_eq!(check_env(&[]), Ok(()));
        // 1024 variables pass, 1025 do not.
        let many: Vec<(String, String)> = (0..ENV_VARS_MAX)
            .map(|i| (format!("V{i}"), String::new()))
            .collect();
        assert_eq!(check_env(&many), Ok(()));
        let mut over = many.clone();
        over.push(("X".into(), String::new()));
        assert!(matches!(check_env(&over), Err(ProtoError::TooLarge { .. })));
        // A name of 256 bytes passes, 257 does not.
        assert_eq!(check_env(&[("N".repeat(256), "v".into())]), Ok(()));
        assert!(check_env(&[("N".repeat(257), "v".into())]).is_err());
        // A value of 32 KiB passes, one byte more does not.
        assert_eq!(check_env(&[("A".into(), "v".repeat(32 << 10))]), Ok(()));
        assert!(check_env(&[("A".into(), "v".repeat((32 << 10) + 1))]).is_err());
        // 256 KiB in all passes, one byte more does not (eight values of
        // 32 KiB less their one-byte names, and the rest).
        let mut all = vars(8, 1, (32 << 10) - 1);
        for (i, (k, _)) in all.iter_mut().enumerate() {
            *k = char::from(b'A' + i as u8).to_string();
        }
        assert_eq!(check_env(&all), Ok(()));
        all.push(("Z".into(), String::new()));
        assert!(matches!(
            check_env(&all),
            Err(ProtoError::TooLarge {
                what: "environment",
                ..
            })
        ));
    }

    #[test]
    fn names_and_values_with_forbidden_bytes_are_refused() {
        for bad in ["", "A=B", "A\0", "=A"] {
            assert!(check_env(&[(bad.into(), "v".into())]).is_err(), "{bad:?}");
        }
        assert!(check_env(&[("A".into(), "v\0w".into())]).is_err());
        // Anything else in a name or a value is the window's business.
        assert_eq!(
            check_env(&[("ÄÖ.x-y ".into(), "\u{1b}[31m line\n".into())]),
            Ok(())
        );
        // One bad entry refuses the list, wherever it is.
        let mut v = vars(10, 4, 3);
        v.push(("".into(), String::new()));
        assert!(check_env(&v).is_err());
    }

    #[test]
    fn the_service_keeps_its_own_variables() {
        let p = crabitty_brand::ENV_PREFIX;
        for n in [
            format!("{p}_SESSIOND_SOCKET"),
            format!("{p}_SESSION"),
            format!("{p}_PANE"),
            "GSK_RENDERER".into(),
            "GSK_DEBUG".into(),
            "GDK_DISABLE".into(),
            "GDK_DEBUG".into(),
        ] {
            assert!(service_owned(&n), "{n}");
        }
        for n in [
            "PATH".to_owned(),
            "GDK_BACKEND".into(),
            "GSK".into(),
            format!("{p}_WINDOW"),
            format!("{p}_SESSIONS"),
            format!("{p}SESSION"),
            "SSH_AUTH_SOCK".into(),
        ] {
            assert!(!service_owned(&n), "{n}");
        }
    }

    #[test]
    fn the_name_after_counts_up_and_stays_short() {
        assert_eq!(name_after("work", 64), "work-2");
        assert_eq!(name_after("work-2", 64), "work-3");
        assert_eq!(name_after("work-x", 64), "work-x-2");
        assert_eq!(name_after("-3", 64), "-3-2");
        assert_eq!(name_after("a-", 64), "a--2");
        let long = "n".repeat(64);
        let next = name_after(&long, 64);
        assert_eq!(next.len(), 64);
        assert!(next.ends_with("-2"));
        assert_eq!(name_after(&next, 64), format!("{}-3", "n".repeat(62)));
        // A counter at its end stays there rather than wrapping.
        assert_eq!(name_after("a-4294967295", 64), "a-4294967295");
    }

    #[test]
    fn a_prelude_keeps_text_and_colours_only() {
        let raw = b"\x1b[1;38;2;1:2:3mred\x1b[m row\r\n\x1b]0;title\x07\x1b]52;c;aGk=\x07\x1b[?1049h\x1b[6n\x1b7plain\x07\x08\x7f\r\n";
        let got = clean_prelude(raw);
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "\x1b[1;38;2;1:2:3mred\x1b[m row\r\n0;title52;c;aGk=plain\r\n"
        );
        // Bytes that are not text become the replacement character; C1
        // controls go.
        assert_eq!(clean_prelude(b"a\xffb\xc2\x9bc"), "a\u{fffd}bc".as_bytes());
        // A colour sequence with a private marker is not a colour sequence.
        assert_eq!(clean_prelude(b"\x1b[>4;2m!"), b"!");
    }

    #[test]
    fn preludes_are_cut_to_the_total_at_row_ends_keeping_the_newest() {
        let row = |n: usize, tag: &str| -> Vec<u8> {
            (0..n)
                .flat_map(|i| format!("{tag}{i:04}\r\n").into_bytes())
                .collect()
        };
        let mut p = vec![row(10, "a"), row(1000, "b"), Vec::new()];
        let small = p[0].clone();
        fit_preludes(&mut p, 4000);
        // The small one is whole; the large one lost its oldest rows and
        // starts at a row.
        assert_eq!(p[0], small);
        assert!(p[1].len() <= 4000 - small.len());
        assert!(p[1].starts_with(b"b"));
        assert!(p[1].ends_with(b"b0999\r\n"));
        assert!(p.iter().map(Vec::len).sum::<usize>() <= 4000);
        // Within the total nothing changes.
        let mut q = vec![row(3, "c")];
        let before = q.clone();
        fit_preludes(&mut q, 1 << 20);
        assert_eq!(q, before);
        assert!(check_preludes(&[vec![0; PRELUDES_TOTAL_MAX]]).is_ok());
        assert!(check_preludes(&[vec![0; PRELUDES_TOTAL_MAX], vec![1]]).is_err());
    }
}
