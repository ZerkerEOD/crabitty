//! A window that is a session of the background session service from its
//! first frame (feature `CLIENT_ENV`): the window's environment for the
//! panes it asks for (`ClientEnv`), a session made from a whole layout
//! (`NewSessionLayout`), a tab that leaves its session and becomes a
//! session of its own (`BreakTab`), both answered `SessionBuilt`.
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
}
