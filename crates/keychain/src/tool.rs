//! The `tool` backend (`docs/specs/remote-sessions.md` 18.3, item 1): the
//! Secret Service (on macOS the Keychain) reached through the plugin
//! tool's `secret` subcommand, one process per operation, speaking
//! [`crate::tool_wire`]. The daemon links no GIO; the tool does. On macOS
//! the helper keeps the Keychain's process-wide switch for questions and
//! any wait out of the daemon, and bounds every call by [`TIMEOUT`].
//!
//! - The request goes on the helper's standard input and the answer comes
//!   on its standard output (at most a response header and 64 KiB); the
//!   value never appears on a command line. Standard error is ignored.
//! - Status `unavailable` (no session bus, no Secret Service, no default
//!   collection), a tool that cannot be started, and a tool that does not
//!   answer within [`TIMEOUT`] are [`KeychainError::Unavailable`], so the
//!   headless chain moves on. Status `locked` is [`KeychainError::Locked`]
//!   and a malformed answer or status `failed` is [`KeychainError::Failed`];
//!   the chain passes over neither.
//! - `purge` is op 5; the answer carries the number removed in decimal.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::helper::{RunError, run};
use crate::tool_wire::{
    NAME_MAX, SecretRequest, SecretResponse, SecretStatus, VALUE_MAX, decode_response,
    encode_request,
};
use crate::{Keychain, KeychainError, check};

/// The subcommand of the plugin tool.
pub const SUBCOMMAND: &str = "secret";
/// Longest wait for one operation (the keyring's own unlock prompt waits
/// up to two minutes; the helper answers `unavailable` for a locked
/// collection, so this bounds a hung helper).
#[cfg(not(target_os = "macos"))]
pub const TIMEOUT: Duration = Duration::from_secs(135);
/// Longest wait for one operation. The helper never waits for a person on
/// macOS (the Keychain's questions are off), so this bounds only a call
/// that hangs; the helper is then killed.
#[cfg(target_os = "macos")]
pub const TIMEOUT: Duration = Duration::from_secs(20);
/// Largest answer: magic, status, length and a value at the cap.
const ANSWER_MAX: usize = 4 + 1 + 4 + VALUE_MAX;

/// The Secret Service (on macOS the Keychain) through `<tool> secret`.
#[derive(Clone, Debug)]
pub struct ToolStore {
    tool: PathBuf,
    timeout: Duration,
}

impl ToolStore {
    /// Through the plugin tool at `tool`.
    pub fn new(tool: &Path) -> Self {
        Self {
            tool: tool.to_path_buf(),
            timeout: TIMEOUT,
        }
    }

    /// With another deadline (tests).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn call(&self, req: &SecretRequest) -> Result<SecretResponse, KeychainError> {
        let input = Zeroizing::new(encode_request(req));
        let out = match run(
            Command::new(&self.tool).arg(SUBCOMMAND),
            &input,
            ANSWER_MAX,
            self.timeout,
        ) {
            Ok(o) => o,
            Err(RunError::Spawn(e)) => {
                return Err(KeychainError::Unavailable(format!(
                    "the secret helper {} cannot be started ({e})",
                    self.tool.display()
                )));
            }
            Err(RunError::TimedOut) => {
                return Err(KeychainError::Unavailable(
                    "the secret helper did not answer in time".into(),
                ));
            }
            Err(RunError::TooLarge) => {
                return Err(KeychainError::Failed(
                    "the secret helper's answer is too large".into(),
                ));
            }
        };
        let resp = decode_response(&out.stdout).map_err(|e| {
            KeychainError::Failed(format!(
                "the secret helper's answer is malformed ({e}; exit {})",
                out.status
            ))
        })?;
        match resp.status {
            SecretStatus::Unavailable => Err(KeychainError::Unavailable(
                if resp.value_or_message.is_empty() {
                    "the Secret Service is not reachable or is locked".into()
                } else {
                    resp.value_or_message
                },
            )),
            SecretStatus::Locked => {
                Err(KeychainError::Locked(if resp.value_or_message.is_empty() {
                    "unlock the keyring and try again".into()
                } else {
                    resp.value_or_message
                }))
            }
            SecretStatus::Failed => {
                Err(KeychainError::Failed(if resp.value_or_message.is_empty() {
                    "the secret helper failed".into()
                } else {
                    resp.value_or_message
                }))
            }
            _ => Ok(resp),
        }
    }

    /// Whether the store behind the helper is reachable and unlocked
    /// (`probe`).
    pub fn probe(&self) -> Result<(), KeychainError> {
        match self.call(&SecretRequest::Probe)?.status {
            SecretStatus::Ok => Ok(()),
            _ => Err(KeychainError::Failed(
                "the secret helper answered a probe with an unexpected status".into(),
            )),
        }
    }
}

fn names(service: &str, name: &str) -> Result<(), KeychainError> {
    check(service, Some(name))?;
    if service.len() > NAME_MAX || name.len() > NAME_MAX {
        return Err(KeychainError::Invalid(format!(
            "services and names are at most {NAME_MAX} bytes"
        )));
    }
    Ok(())
}

impl Keychain for ToolStore {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        names(service, name)?;
        let r = self.call(&SecretRequest::Get {
            service: service.into(),
            name: name.into(),
        })?;
        match r.status {
            SecretStatus::Ok => Ok(Some(r.value_or_message)),
            _ => Ok(None),
        }
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        names(service, name)?;
        if value.len() > VALUE_MAX {
            return Err(KeychainError::Invalid(format!(
                "values are at most {VALUE_MAX} bytes"
            )));
        }
        let req = SecretRequest::Set {
            service: service.into(),
            name: name.into(),
            value: value.into(),
        };
        let r = self.call(&req);
        if let SecretRequest::Set { value, .. } = req {
            drop(Zeroizing::new(value));
        }
        match r?.status {
            SecretStatus::Ok => Ok(()),
            _ => Err(KeychainError::Failed(
                "the secret helper did not store the value".into(),
            )),
        }
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        names(service, name)?;
        self.call(&SecretRequest::Delete {
            service: service.into(),
            name: name.into(),
        })
        .map(|_| ())
    }

    fn purge(&self, service: &str) -> Result<usize, KeychainError> {
        check(service, None)?;
        if service.len() > NAME_MAX {
            return Err(KeychainError::Invalid(format!(
                "services are at most {NAME_MAX} bytes"
            )));
        }
        let r = self.call(&SecretRequest::Purge {
            service: service.into(),
        })?;
        match r.status {
            SecretStatus::Ok => r.value_or_message.parse().map_err(|_| {
                KeychainError::Failed("the secret helper's purge count is malformed".into())
            }),
            _ => Err(KeychainError::Failed(
                "the secret helper did not purge".into(),
            )),
        }
    }
}
