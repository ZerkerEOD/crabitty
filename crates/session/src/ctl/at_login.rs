//! `sessiond --at-login on|off|status`: whether the system starts the
//! session daemon when the person logs in (the setting
//! `[sessiond] start_at_login` asks for the same).
//!
//! Not built yet: every word says so and fails.

use std::io::Write as _;

use crabitty_core::launch::{AtLogin, exit_code};

use super::run::Console;

/// Runs `sessiond --at-login`; the exit status.
pub(crate) fn run(op: AtLogin, con: &mut Console<'_>) -> u8 {
    // r6: G fills this
    let _ = op;
    let _ = writeln!(
        con.err,
        "{}: starting at login is not built yet",
        crabitty_brand::BINARY_NAME
    );
    exit_code::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows the stub claiming success, or saying nothing,
    /// for a word that does nothing yet.
    #[test]
    fn every_word_says_it_is_not_built_and_fails() {
        for op in [AtLogin::On, AtLogin::Off, AtLogin::Status] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input: &[u8] = b"";
            let mut no = |_: &str| false;
            let code = {
                let mut con = Console {
                    out: &mut out,
                    err: &mut err,
                    interactive: false,
                    ask: &mut no,
                    stdin: &mut input,
                    now_ms: 0,
                    inside: None,
                    cwd: None,
                };
                run(op, &mut con)
            };
            assert_eq!(code, exit_code::FAILURE);
            assert!(out.is_empty());
            let err = String::from_utf8(err).unwrap();
            assert!(err.contains("starting at login is not built yet"), "{err}");
        }
    }
}
