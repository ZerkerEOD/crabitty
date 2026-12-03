//! The macOS Keychain: generic passwords in the login keychain, the
//! entry's service and account being the `(service, name)` every backend
//! uses, through `security-framework` (no `unsafe` here).
//!
//! **Not run on a Mac yet.** Written and type-checked from Linux. What is
//! said below about the Keychain's behaviour is from memory of Apple's
//! documentation and has not been verified.
//!
//! - **No questions.** Before its first call a process turns the
//!   Keychain's questions off (`SecKeychainSetUserInteractionAllowed`,
//!   through `SecKeychain::disable_user_interaction`) and never turns them
//!   on again. A call that would ask a person to unlock the keychain, or to
//!   allow this program to use an entry, then fails with
//!   `errSecInteractionNotAllowed`, which is answered as
//!   [`KeychainError::Locked`] with a sentence. The switch is process-wide,
//!   which is one reason the session service and the command line reach
//!   this backend through the plugin tool's `secret` helper, a process of
//!   its own with a deadline (`tool`), and not in process.
//! - **Which keychain.** The file-based login keychain (the default search
//!   list): the data-protection keychain needs an entitlement an unsigned
//!   program does not have.
//! - **Who may read an entry.** An entry trusts the program that created
//!   it. A rebuilt or upgraded program (unsigned or ad-hoc signed: its
//!   identity is its code hash) is another program to the Keychain, and
//!   every older entry then asks to be allowed: here, a Locked refusal.
//! - Errors carry the status and the system's message for it, never an
//!   entry's name or value.

use std::sync::OnceLock;

use core_foundation::string::CFString;
use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
use security_framework::os::macos::keychain::{KeychainUserInteractionLock, SecKeychain};
use security_framework::passwords::{
    PasswordOptions, delete_generic_password, generic_password, set_generic_password,
};
use zeroize::Zeroizing;

use crate::apple_status::{self, ITEM_NOT_FOUND};
use crate::{Keychain, KeychainError, check};

/// Questions turned off for the rest of the process (the guard lives in a
/// static, which is never dropped), or the status that refused it.
static NO_QUESTIONS: OnceLock<Result<KeychainUserInteractionLock, i32>> = OnceLock::new();

fn no_questions() -> Result<(), KeychainError> {
    match NO_QUESTIONS.get_or_init(|| SecKeychain::disable_user_interaction().map_err(|e| e.code()))
    {
        Ok(_) => Ok(()),
        Err(code) => Err(KeychainError::Unavailable(format!(
            "the Keychain's questions cannot be turned off here (error {code}), so it is not used"
        ))),
    }
}

fn refused(e: security_framework::base::Error) -> KeychainError {
    apple_status::error(e.code(), e.message())
}

/// The attribute name the search results give an entry's account
/// (`kSecAttrAccount`), read from the query this crate builds itself, so
/// no constant's text is guessed here.
fn account_attribute() -> Option<String> {
    const MARK: &str = "account of the query";
    #[allow(deprecated)] // the field is the one safe way to the key's text
    let query = PasswordOptions::new_generic_password("service of the query", MARK).query;
    query
        .iter()
        .find(|(_, v)| v.downcast::<CFString>().is_some_and(|s| s == MARK))
        .map(|(k, _)| k.to_string())
}

/// The current user's login keychain.
#[derive(Debug, Default)]
pub struct MacKeychain;

impl MacKeychain {
    /// The login keychain; the Keychain's questions are turned off at the
    /// first call.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Whether the login keychain can be used now: there is one, and a
    /// search of it (for an entry nobody stores) does not fail. A locked
    /// keychain may still pass (a search for nothing may not need it
    /// unlocked); the calls themselves then answer Locked.
    pub fn probe(&self) -> Result<(), KeychainError> {
        no_questions()?;
        SecKeychain::default().map_err(refused)?;
        let service = format!("{}.probe", crabitty_brand::APP_ID);
        let mut search = ItemSearchOptions::new();
        search
            .class(ItemClass::generic_password())
            .service(&service)
            .load_attributes(true)
            .limit(Limit::Max(1));
        match search.search() {
            Ok(_) => Ok(()),
            Err(e) if e.code() == ITEM_NOT_FOUND => Ok(()),
            Err(e) => Err(refused(e)),
        }
    }
}

impl Keychain for MacKeychain {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        check(service, Some(name))?;
        no_questions()?;
        match generic_password(PasswordOptions::new_generic_password(service, name)) {
            Ok(bytes) => {
                let bytes = Zeroizing::new(bytes);
                String::from_utf8(bytes.to_vec())
                    .map(Some)
                    .map_err(|_| KeychainError::Failed("the stored value is not text".into()))
            }
            Err(e) if e.code() == ITEM_NOT_FOUND => Ok(None),
            Err(e) => Err(refused(e)),
        }
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        no_questions()?;
        set_generic_password(service, name, value.as_bytes()).map_err(refused)
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        no_questions()?;
        match delete_generic_password(service, name) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ITEM_NOT_FOUND => Ok(()),
            Err(e) => Err(refused(e)),
        }
    }

    fn purge(&self, service: &str) -> Result<usize, KeychainError> {
        // `check` refuses `*` and `/`; the search matches the service
        // attribute exactly, so only this service's entries are found.
        check(service, None)?;
        no_questions()?;
        let mut search = ItemSearchOptions::new();
        search
            .class(ItemClass::generic_password())
            .service(service)
            .load_attributes(true)
            .limit(Limit::All);
        let found = match search.search() {
            Ok(found) => found,
            Err(e) if e.code() == ITEM_NOT_FOUND => return Ok(0),
            Err(e) => return Err(refused(e)),
        };
        let key = account_attribute().ok_or_else(|| {
            KeychainError::Failed("the Keychain's entry names cannot be read here".into())
        })?;
        let mut names = Vec::with_capacity(found.len());
        for item in &found {
            let name = item
                .simplify_dict()
                .and_then(|mut d| d.remove(&key))
                .ok_or_else(|| {
                    KeychainError::Failed(
                        "an entry of this service has no name, so it was not removed".into(),
                    )
                })?;
            names.push(name);
        }
        let mut n = 0;
        for name in &names {
            match delete_generic_password(service, name) {
                Ok(()) => n += 1,
                Err(e) if e.code() == ITEM_NOT_FOUND => {}
                Err(e) => return Err(refused(e)),
            }
        }
        Ok(n)
    }
}
