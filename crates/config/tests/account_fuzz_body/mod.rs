//! The body of the `account_forms` fuzz target, shared by the cargo-fuzz
//! project (`fuzz/fuzz_targets/account_forms.rs` includes this file) and
//! the stable replay (`tests/account_fuzz_replay.rs`).
//!
//! The bytes are read as text (invalid UTF-8 replaced) and split at the
//! first NUL byte into two account entries, each checked by the rules of
//! Linux and macOS and by those of Windows.
//!
//! A crash means one of these: an account entry from a config file or a
//! command line panics the reader of its form; what the form check accepts
//! is refused by the list's or a client's check for a reason that is not
//! one of their documented refusals (root, SYSTEM, a security identifier
//! that is not one person's), or root or SYSTEM slips through one of them;
//! an accepted entry is longer than its limit or not what it claims to be;
//! one Windows account written in another letter case is read as another
//! account or refused differently; two spellings that count as one account
//! are treated differently; or an account identifier shown as text does
//! not read back as the same account.

use crabitty_config::sharing::{
    AccountId, AccountRef, MAX_ACCOUNT_NAME_BYTES, MAX_QUALIFIED_NAME_BYTES, ROOT_GUEST_REFUSED,
    ROOT_REFUSED, SYSTEM_GUEST_REFUSED, SYSTEM_REFUSED, SYSTEM_SID, account_error_for,
    account_ref_for, guest_account_error_for, is_root_id, same_user_for,
};

/// The words of the list's refusal of a security identifier that is not
/// one person's account.
const NOT_A_PERSON: &str = "is not the security identifier of one person's account";

/// Runs every check on `data`.
pub fn check(data: &[u8]) {
    let (a, b) = match data.iter().position(|&c| c == 0) {
        Some(at) => (&data[..at], &data[at + 1..]),
        None => (data, data),
    };
    let a = String::from_utf8_lossy(a);
    let b = String::from_utf8_lossy(b);
    for windows in [false, true] {
        forms(&a, windows);
        forms(&b, windows);
        pair(&a, &b, windows);
    }
    account_id(&a);
    account_id(&b);
}

/// One entry by one system's rules.
fn forms(user: &str, windows: bool) {
    assert!(same_user_for(user, user, windows), "{user:?}");
    let r = account_ref_for(user, windows);
    let listed = account_error_for(user, windows);
    let guest = guest_account_error_for(user, windows);
    let r = match r {
        Err(e) => {
            // A refusal by form is the same refusal everywhere.
            assert!(!e.is_empty());
            assert_eq!(listed.as_deref(), Some(e.as_str()), "{user:?}");
            assert_eq!(guest.as_deref(), Some(e.as_str()), "{user:?}");
            if windows {
                cases_agree(user, None);
            }
            return;
        }
        Ok(r) => r,
    };
    accepted_shape(user, r, windows);
    let root = !windows && matches!(r, AccountRef::Uid(0) | AccountRef::Name("root"));
    match listed.as_deref() {
        None => assert!(!root, "{user:?}"),
        Some(e) => {
            let documented = (windows && e == SYSTEM_REFUSED)
                || (root && e == ROOT_REFUSED)
                || (windows && matches!(r, AccountRef::Sid(_)) && e.contains(NOT_A_PERSON));
            assert!(documented, "{user:?}: {e}");
        }
    }
    match guest.as_deref() {
        None => assert!(!root, "{user:?}"),
        Some(e) => {
            let documented =
                (windows && e == SYSTEM_GUEST_REFUSED) || (root && e == ROOT_GUEST_REFUSED);
            assert!(documented, "{user:?}: {e}");
        }
    }
    if root {
        assert_eq!(listed.as_deref(), Some(ROOT_REFUSED));
        assert_eq!(guest.as_deref(), Some(ROOT_GUEST_REFUSED));
    }
    // SYSTEM is refused by both checks or by neither.
    assert_eq!(
        listed.as_deref() == Some(SYSTEM_REFUSED),
        guest.as_deref() == Some(SYSTEM_GUEST_REFUSED),
        "{user:?}"
    );
    // A security identifier the list takes is one person's account.
    if windows
        && listed.is_none()
        && let AccountRef::Sid(s) = r
    {
        let Some(AccountId::Sid(c)) = AccountId::parse(s) else {
            panic!("{user:?}: an accepted identifier does not parse");
        };
        assert!(
            c.starts_with("S-1-5-21-") || c.starts_with("S-1-12-1-"),
            "{user:?}"
        );
    }
    if windows {
        cases_agree(user, Some(r));
    }
}

/// What an accepted entry is: the text itself, within its limit, of the
/// form its kind says.
fn accepted_shape(user: &str, r: AccountRef<'_>, windows: bool) {
    match r {
        AccountRef::Uid(n) => {
            assert!(!windows, "{user:?}");
            assert_ne!(n, u32::MAX);
            assert_eq!(user, format!("#{n}"));
            assert_eq!(AccountId::parse(user), Some(AccountId::Uid(n)));
        }
        AccountRef::Name(s) => {
            assert_eq!(s, user);
            assert!(
                !s.is_empty() && s.len() <= MAX_ACCOUNT_NAME_BYTES,
                "{user:?}"
            );
            assert!(s.is_ascii(), "{user:?}");
            assert!(!s.bytes().all(|c| c.is_ascii_digit()), "{user:?}");
            assert!(!s.contains(['\\', '@', '#', '\n']), "{user:?}");
        }
        AccountRef::Qualified(s) => {
            assert!(windows, "{user:?}");
            assert_eq!(s, user);
            assert!(s.len() <= MAX_QUALIFIED_NAME_BYTES, "{user:?}");
            assert!(s.is_ascii(), "{user:?}");
            assert_eq!(s.matches(['\\', '@']).count(), 1, "{user:?}");
        }
        AccountRef::Sid(s) => {
            assert!(windows, "{user:?}");
            assert_eq!(s, user);
            let Some(AccountId::Sid(c)) = AccountId::parse(s) else {
                panic!("{user:?}: an accepted identifier does not parse");
            };
            // The canonical form differs from the text only in the case of
            // its `S`.
            assert!(c.starts_with("S-1-"), "{c:?}");
            assert!(c.eq_ignore_ascii_case(s), "{user:?} {c:?}");
            assert!(same_user_for(s, &c, true));
        }
    }
}

/// Windows: `user` in upper and in lower case is accepted or refused as
/// it is, of the same kind, names the same account, and is refused by the
/// list and by a client exactly when `user` is.
fn cases_agree(user: &str, r: Option<AccountRef<'_>>) {
    let listed = account_error_for(user, true).is_some();
    let guest = guest_account_error_for(user, true).is_some();
    for other in [user.to_ascii_uppercase(), user.to_ascii_lowercase()] {
        let o = account_ref_for(&other, true);
        assert_eq!(o.is_ok(), r.is_some(), "{user:?} {other:?}");
        assert!(same_user_for(user, &other, true), "{user:?} {other:?}");
        assert_eq!(account_error_for(&other, true).is_some(), listed);
        assert_eq!(guest_account_error_for(&other, true).is_some(), guest);
        if let (Some(r), Ok(o)) = (r, o) {
            assert_eq!(kind(r), kind(o), "{user:?} {other:?}");
            if matches!(r, AccountRef::Sid(_)) {
                assert_eq!(AccountId::parse(user), AccountId::parse(&other));
            }
        }
    }
}

/// Which of the four forms `r` is.
fn kind(r: AccountRef<'_>) -> u8 {
    match r {
        AccountRef::Uid(_) => 0,
        AccountRef::Name(_) => 1,
        AccountRef::Qualified(_) => 2,
        AccountRef::Sid(_) => 3,
    }
}

/// Two entries by one system's rules: the comparison is symmetric, is
/// the plain text comparison on Linux and macOS, and on Windows two
/// spellings of one account are accepted, and refused by the list, alike.
fn pair(a: &str, b: &str, windows: bool) {
    let same = same_user_for(a, b, windows);
    assert_eq!(same, same_user_for(b, a, windows), "{a:?} {b:?}");
    if !windows {
        assert_eq!(same, a == b, "{a:?} {b:?}");
        return;
    }
    if let (Ok(AccountRef::Sid(x)), Ok(AccountRef::Sid(y))) =
        (account_ref_for(a, true), account_ref_for(b, true))
    {
        assert_eq!(
            same,
            AccountId::parse(x) == AccountId::parse(y),
            "{a:?} {b:?}"
        );
    }
    if same {
        assert_eq!(
            account_ref_for(a, true).is_ok(),
            account_ref_for(b, true).is_ok(),
            "{a:?} {b:?}"
        );
        assert_eq!(
            account_error_for(a, true).is_some(),
            account_error_for(b, true).is_some(),
            "{a:?} {b:?}"
        );
    }
}

/// An account identifier read from text shows as text that reads back as
/// the same identifier, and is root's exactly when it is uid 0 or
/// SYSTEM's identifier.
fn account_id(text: &str) {
    let Some(id) = AccountId::parse(text) else {
        return;
    };
    let shown = id.to_string();
    assert_eq!(AccountId::parse(&shown).as_ref(), Some(&id), "{text:?}");
    match &id {
        AccountId::Uid(n) => {
            assert_eq!(shown, format!("#{n}"));
            assert_eq!(id.uid(), Some(*n));
            assert_eq!(is_root_id(&id), *n == 0);
        }
        AccountId::Sid(s) => {
            assert!(s.starts_with("S-1-"), "{s:?}");
            assert_eq!(&shown, s);
            assert_eq!(id.uid(), None);
            assert_eq!(is_root_id(&id), s == SYSTEM_SID);
            assert!(same_user_for(text, s, true), "{text:?}");
        }
    }
}
