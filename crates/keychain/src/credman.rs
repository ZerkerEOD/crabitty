//! Windows Credential Manager (learn.microsoft.com, "Credentials
//! Management", CredWriteW / CredReadW / CredDeleteW / CredEnumerateW,
//! read 2026-11-16): generic credentials named `<service>/<name>`,
//! persisted for the local machine's user profile, the value as UTF-8 in
//! the credential blob (at most 2560 bytes, `CRED_MAX_CREDENTIAL_BLOB_SIZE`
//! is 5 * 512).
//!
//! Type-checked from Linux only; behaviour is on the owner's Windows
//! checklist.

#![allow(unsafe_code)]

use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME, GetLastError};
use windows_sys::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredEnumerateW,
    CredFree, CredReadW, CredWriteW,
};

use crate::{Keychain, KeychainError, check};

/// Largest value Credential Manager stores for a generic credential.
pub const MAX_BLOB: usize = 5 * 512;

/// The current user's Credential Manager.
#[derive(Debug, Default)]
pub struct CredentialManager;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn target(service: &str, name: &str) -> Vec<u16> {
    wide(&format!("{service}/{name}"))
}

fn last_error() -> KeychainError {
    // SAFETY: reads the calling thread's last-error value; no pointers.
    let code = unsafe { GetLastError() };
    KeychainError::Failed(format!("Credential Manager error {code}"))
}

fn not_found() -> bool {
    // SAFETY: as in `last_error`.
    unsafe { GetLastError() == ERROR_NOT_FOUND }
}

/// Reads a wide C string (from a credential the system returned).
///
/// # Safety
/// `p` is null or points to a NUL-terminated UTF-16 string that stays
/// valid for the call.
unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    // SAFETY: the caller guarantees a NUL-terminated string; we stop at
    // the terminator.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` elements before the terminator are readable.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

impl Keychain for CredentialManager {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        check(service, Some(name))?;
        let t = target(service, name);
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `t` is a NUL-terminated wide string that outlives the
        // call; `cred` receives a buffer the system allocates, freed below
        // with `CredFree`.
        let ok = unsafe { CredReadW(t.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) };
        if ok == 0 {
            return if not_found() {
                Ok(None)
            } else {
                Err(last_error())
            };
        }
        // SAFETY: on success `cred` points to a valid CREDENTIALW whose
        // blob pointer and size describe readable memory until `CredFree`.
        let value = unsafe {
            let c = &*cred;
            let blob = if c.CredentialBlob.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
            };
            let v = String::from_utf8(blob.to_vec());
            CredFree(cred.cast());
            v
        };
        value
            .map(Some)
            .map_err(|_| KeychainError::Failed("the stored value is not text".into()))
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        if value.len() > MAX_BLOB {
            return Err(KeychainError::Invalid(format!(
                "values are at most {MAX_BLOB} bytes here"
            )));
        }
        let mut t = target(service, name);
        let mut user = wide(name);
        let mut blob = value.as_bytes().to_vec();
        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: t.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: if blob.is_empty() {
                std::ptr::null_mut()
            } else {
                blob.as_mut_ptr()
            },
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };
        // SAFETY: every pointer in `cred` points into a buffer owned by
        // this frame (`t`, `user`, `blob`) that outlives the call; the
        // system copies what it keeps.
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        let t = target(service, name);
        // SAFETY: `t` is a NUL-terminated wide string for the call.
        let ok = unsafe { CredDeleteW(t.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 && !not_found() {
            return Err(last_error());
        }
        Ok(())
    }

    fn purge(&self, service: &str) -> Result<usize, KeychainError> {
        check(service, None)?;
        // `check` refused `*` and `/` in the service, so the filter matches
        // exactly this service's entries.
        let filter = wide(&format!("{service}/*"));
        let mut count = 0u32;
        let mut list: *mut *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `filter` is a NUL-terminated wide string; `list` receives
        // an array of `count` credential pointers the system allocates,
        // freed below with `CredFree`.
        let ok = unsafe { CredEnumerateW(filter.as_ptr(), 0, &mut count, &mut list) };
        if ok == 0 {
            return if not_found() {
                Ok(0)
            } else {
                Err(last_error())
            };
        }
        let mut targets = Vec::new();
        // SAFETY: on success `list` holds `count` valid pointers until
        // `CredFree`; each target name is a NUL-terminated wide string.
        unsafe {
            for i in 0..count as usize {
                let c = &**list.add(i);
                targets.push(from_wide(c.TargetName));
            }
            CredFree(list.cast());
        }
        let prefix = format!("{service}/");
        let mut n = 0;
        for t in targets.iter().filter(|t| t.starts_with(&prefix)) {
            let w = wide(t);
            // SAFETY: `w` is a NUL-terminated wide string for the call.
            if unsafe { CredDeleteW(w.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
                n += 1;
            }
        }
        Ok(n)
    }
}
