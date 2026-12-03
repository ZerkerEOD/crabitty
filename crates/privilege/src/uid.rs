//! The uid rule: a process of the product runs as one account. When its
//! real and effective user ids differ (a set-user-id executable, or a
//! caller that changed only one of them) it stops with a sentence.
//!
//! After the rule passed both ids are equal, and "our uid" is the
//! effective one: the kernel stamps it on the files and sockets the
//! process makes and reports it to a peer through `SO_PEERCRED`, so it is
//! the only one an owner or a peer uid can be compared with. On Windows
//! there are no user ids and everything here passes.

/// The two user ids of a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uids {
    /// The real user id.
    pub real: u32,
    /// The effective user id.
    pub effective: u32,
}

/// This process's user ids; `None` where there are none (Windows).
#[must_use]
pub fn current() -> Option<Uids> {
    #[cfg(unix)]
    {
        Some(Uids {
            real: rustix::process::getuid().as_raw(),
            effective: rustix::process::geteuid().as_raw(),
        })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The rule on two values: `Err` with the sentence a person reads when
/// they differ.
pub fn rule(u: Uids) -> Result<(), String> {
    if u.real == u.effective {
        return Ok(());
    }
    Err(format!(
        "This program does not run when its real and effective user ids differ (real {}, effective {}). Run it as one account, for example from a shell started with sudo -i.",
        u.real, u.effective
    ))
}

/// The rule applied to this process.
pub fn check() -> Result<(), String> {
    current().map_or(Ok(()), rule)
}

/// Our uid: the effective one (see the module documentation); `None` on
/// Windows.
#[must_use]
pub fn effective() -> Option<u32> {
    current().map(|u| u.effective)
}

/// Whether this process runs as root (effective uid 0).
#[must_use]
pub fn is_root() -> bool {
    effective() == Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_ids_pass_and_different_ids_are_refused_with_both_numbers() {
        assert!(
            rule(Uids {
                real: 0,
                effective: 0
            })
            .is_ok()
        );
        assert!(
            rule(Uids {
                real: 1000,
                effective: 1000
            })
            .is_ok()
        );
        let e = rule(Uids {
            real: 1000,
            effective: 0,
        })
        .unwrap_err();
        assert!(e.contains("(real 1000, effective 0)"), "{e}");
        assert!(e.starts_with("This program does not run"), "{e}");
        assert!(
            rule(Uids {
                real: 0,
                effective: 1000
            })
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn this_process_has_one_uid_and_it_is_the_effective_one() {
        let u = current().unwrap();
        assert_eq!(effective(), Some(u.effective));
        // The test runner is not a set-user-id program.
        assert!(check().is_ok());
        assert_eq!(is_root(), u.effective == 0);
    }
}
