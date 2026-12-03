//! What a Security framework status means to the keychain's callers
//! (`macos`). Plain numbers, so the mapping is tested on every system;
//! only macOS calls it.
//!
//! The values are those of Apple's `<Security/SecBase.h>`. Three are also
//! in `security-framework-sys` 2.17.0 (`src/base.rs`): `errSecAuthFailed`
//! -25293, `errSecDuplicateItem` -25299, `errSecItemNotFound` -25300. The
//! others are written from memory of that header and have not been
//! checked against it here.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::KeychainError;

/// `errSecItemNotFound`.
pub(crate) const ITEM_NOT_FOUND: i32 = -25300;
/// `errSecInteractionNotAllowed`: the call would have shown a question
/// (unlock the keychain, or allow this program to use an item) and
/// questions are turned off.
pub(crate) const INTERACTION_NOT_ALLOWED: i32 = -25308;
/// `errSecAuthFailed`.
pub(crate) const AUTH_FAILED: i32 = -25293;
/// `errSecUserCanceled`.
pub(crate) const USER_CANCELED: i32 = -128;
/// `errSecNotAvailable` ("no keychain is available").
pub(crate) const NOT_AVAILABLE: i32 = -25291;
/// `errSecNoSuchKeychain`.
pub(crate) const NO_SUCH_KEYCHAIN: i32 = -25294;
/// `errSecNoDefaultKeychain`.
pub(crate) const NO_DEFAULT_KEYCHAIN: i32 = -25307;

/// The sentence for a keychain that is locked or that wants a person to
/// allow this program; nobody is there to answer.
pub(crate) const LOCKED: &str = "the login keychain is locked, or it asks a person to allow this \
     program to use the entry, and no question can be shown here; unlock the login keychain \
     (log in at the Mac, or run `security unlock-keychain` in this session) or allow the \
     program in Keychain Access, then try again";

/// The sentence for an account without a login keychain.
pub(crate) const NO_KEYCHAIN: &str =
    "this account has no login keychain, and secrets are kept only in the Keychain";

/// The error for `code` (never [`ITEM_NOT_FOUND`], which callers answer
/// themselves). `message` is the system's text for the code, if any; it
/// names the status, never an entry or a value.
pub(crate) fn error(code: i32, message: Option<String>) -> KeychainError {
    match code {
        INTERACTION_NOT_ALLOWED | AUTH_FAILED => KeychainError::Locked(LOCKED.into()),
        USER_CANCELED => KeychainError::Cancelled,
        NOT_AVAILABLE | NO_SUCH_KEYCHAIN | NO_DEFAULT_KEYCHAIN => {
            KeychainError::Unavailable(NO_KEYCHAIN.into())
        }
        _ => KeychainError::Failed(match message {
            Some(m) if !m.trim().is_empty() => {
                format!("the Keychain answered error {code} ({})", clean(&m))
            }
            _ => format!("the Keychain answered error {code}"),
        }),
    }
}

/// The system's message on one line, without control characters, bounded.
fn clean(m: &str) -> String {
    m.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_refusals_with_a_sentence() {
        // A question nobody can answer is Locked: the chain never moves on.
        for code in [INTERACTION_NOT_ALLOWED, AUTH_FAILED] {
            match error(code, None) {
                KeychainError::Locked(m) => {
                    assert!(m.contains("unlock the login keychain"), "{m}");
                    assert!(m.contains("Keychain Access"), "{m}");
                }
                other => panic!("{code}: {other:?}"),
            }
        }
        assert_eq!(error(USER_CANCELED, None), KeychainError::Cancelled);
        for code in [NOT_AVAILABLE, NO_SUCH_KEYCHAIN, NO_DEFAULT_KEYCHAIN] {
            assert_eq!(
                error(code, Some("ignored".into())),
                KeychainError::Unavailable(NO_KEYCHAIN.into())
            );
        }
        // Anything else names the status and the system's message, on one
        // line.
        assert_eq!(
            error(
                -34018,
                Some("A required entitlement\nisn't present.".into())
            ),
            KeychainError::Failed(
                "the Keychain answered error -34018 (A required entitlement isn't present.)".into()
            )
        );
        assert_eq!(
            error(-50, Some("  ".into())),
            KeychainError::Failed("the Keychain answered error -50".into())
        );
        let long = error(-1, Some("x".repeat(1000))).to_string();
        assert!(long.len() < 300, "{long}");
    }
}
