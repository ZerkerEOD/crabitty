//! `ctl sync status|now|enable|rotate|recovery|invite|join` (supporter-
//! services spec 16, 11). Owner: WP-CLI6.
//!
//! Sync runs in this desktop's local daemon (11.5), so every subcommand
//! talks to the local daemon only.
//! - `status`: `SyncStatus`.
//! - `now`: `SyncNow`.
//! - `enable`: sets `[sync] enabled = true` in the user's configuration
//!   file with the lossless editor (19; the daemon's watcher picks it up).
//! - `rotate [-y]`: `SyncRotate` (11.3), after a confirmation: every other
//!   device must join again.
//! - `recovery`: `SyncRecovery`; the code is printed once, to standard
//!   output only, and never logged (11.3, J2).
//! - `invite` and `join` have no control request yet (the re-join URI and
//!   the mailbox exchange of 11.3 need this device's sync key, which no
//!   request hands out): they say so and exit 1. `join` will read its URI
//!   from standard input (spec 16).

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use hermitty_core::launch::exit_code;

use super::pair::common::{self, Args, Connect, Wiped, fail, req_fail};
use super::run::Console;

fn usage() -> String {
    format!(
        "usage: {0} sync status | now | enable | rotate [-y] | recovery",
        hermitty_brand::BINARY_NAME
    )
}

/// A `sync` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Status,
    Now,
    Enable,
    Rotate { yes: bool },
    Recovery,
    NotBuilt(&'static str),
}

/// Parses the words after `sync`.
pub(crate) fn parse(args: &[OsString]) -> Result<Op, String> {
    let mut w = Args::new(args)?;
    let sub = w.next().unwrap_or_else(|| "status".into());
    let mut yes = false;
    while let Some(a) = w.next() {
        match a.as_str() {
            "-y" | "--yes" if sub == "rotate" => yes = true,
            o => return Err(common::unexpected(o)),
        }
    }
    Ok(match sub.as_str() {
        "status" => Op::Status,
        "now" => Op::Now,
        "enable" => Op::Enable,
        "rotate" => Op::Rotate { yes },
        "recovery" => Op::Recovery,
        "invite" => Op::NotBuilt(
            "sync invite is not available yet: no control request builds the re-join URI \
             (it needs this device's sync key)",
        ),
        "join" => Op::NotBuilt(
            "sync join is not available yet: no control request joins with a re-join URI",
        ),
        o => return Err(format!("unknown subcommand {o:?}")),
    })
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let op = match parse(args) {
        Ok(v) => v,
        Err(e) => return common::usage_error(&e, &usage()),
    };
    let config = hermitty_config::Sources::platform_default(None).user;
    common::with_console(|con| run(&op, &common::Live, con, config.as_deref()))
}

/// Runs a `sync` command; `config` is the user's configuration file (for
/// `enable`). Returns the exit status (spec 8.4).
pub(crate) fn run(op: &Op, c: &dyn Connect, con: &mut Console<'_>, config: Option<&Path>) -> u8 {
    match op {
        Op::NotBuilt(m) => return fail(con, exit_code::FAILURE, m),
        Op::Enable => return enable(con, config),
        Op::Rotate { yes } => {
            let q = "Rotate the sync key? Every synced file is encrypted again, and every other \
                     device must join again with a code. [y/N] ";
            if !common::confirm(con, *yes, q) {
                return fail(
                    con,
                    exit_code::FAILURE,
                    "not rotated (confirm on a terminal, or give -y)",
                );
            }
        }
        _ => {}
    }
    let mut d = match c.connect(None, !matches!(op, Op::Status)) {
        Ok(d) => d,
        Err(e) => return common::client_fail(con, "the local daemon", &e),
    };
    match op {
        Op::Status => match d.sync_status() {
            Ok(s) => {
                let now = con.now_ms;
                let out = &mut *con.out;
                let _ = writeln!(out, "enabled: {}", if s.enabled { "yes" } else { "no" });
                match s.epoch {
                    Some(e) => {
                        let _ = writeln!(out, "key epoch: {e}");
                    }
                    None => {
                        let _ = writeln!(out, "key: none yet");
                    }
                }
                let _ = writeln!(out, "files tracked: {}", s.blobs);
                match s.last_sync_ms {
                    Some(t) => {
                        let _ = writeln!(out, "last sync: {}", common::ago(now, t));
                    }
                    None => {
                        let _ = writeln!(out, "last sync: never");
                    }
                }
                if s.conflicts > 0 {
                    let _ = writeln!(
                        out,
                        "conflicts: {} (the local copies were kept beside the files)",
                        s.conflicts
                    );
                }
                if let Some(e) = &s.error {
                    let _ = writeln!(out, "last error: {}", common::clean(e));
                }
                exit_code::SUCCESS
            }
            Err(e) => req_fail(con, "sync status", e),
        },
        Op::Now => match d.sync_now() {
            Ok(()) => {
                let _ = writeln!(con.out, "sync started");
                exit_code::SUCCESS
            }
            Err(e) => req_fail(con, "sync", e),
        },
        Op::Rotate { .. } => match d.sync_rotate() {
            Ok(()) => {
                let _ = writeln!(
                    con.out,
                    "sync key rotated; every other device must join again"
                );
                exit_code::SUCCESS
            }
            Err(e) => req_fail(con, "sync rotate", e),
        },
        Op::Recovery => match d.sync_recovery() {
            Ok(code) => {
                // Shown once, here only: never in a log or an error.
                let code = Wiped(code.0);
                let _ = writeln!(
                    con.out,
                    "Recovery code (shown once; keep it offline: with it anyone can read your \
                     synced settings):"
                );
                let _ = writeln!(con.out, "{}", code.0);
                exit_code::SUCCESS
            }
            Err(e) => req_fail(con, "sync recovery", e),
        },
        Op::Enable | Op::NotBuilt(_) => unreachable!("handled above"),
    }
}

fn enable(con: &mut Console<'_>, config: Option<&Path>) -> u8 {
    let Some(path) = config else {
        return fail(
            con,
            exit_code::FAILURE,
            "no configuration directory: cannot enable sync",
        );
    };
    let file = match hermitty_config::edit::read_config_file(path) {
        Ok(f) => f,
        Err(e) => return fail(con, exit_code::FAILURE, &format!("{}: {e}", path.display())),
    };
    let edit = hermitty_config::edit::Edit::set("sync.enabled", true);
    if let Err(e) = hermitty_config::edit::write_user_file(path, file.stamp, &[edit]) {
        return fail(con, exit_code::FAILURE, &format!("{}: {e}", path.display()));
    }
    let _ = writeln!(
        con.out,
        "sync enabled in {}; set the sync service with `{1} service set sync`, then print \
         the recovery code once with `{1} sync recovery`",
        path.display(),
        hermitty_brand::BINARY_NAME
    );
    exit_code::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use hermitty_session_proto::msg::{ErrorCode, SyncStatusInfo};

    use super::super::pair::common::testing::{
        DaemonConnect, Fake, FakeConnect, Io, test_daemon, words,
    };
    use super::*;

    #[test]
    fn parses() {
        assert_eq!(parse(&words(&[])).unwrap(), Op::Status);
        assert_eq!(
            parse(&words(&["rotate", "-y"])).unwrap(),
            Op::Rotate { yes: true }
        );
        assert!(matches!(parse(&words(&["join"])).unwrap(), Op::NotBuilt(_)));
        for bad in [&["now", "-y"][..], &["join", "SCHEME:v1?k=join"], &["x"]] {
            assert!(parse(&words(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn status_now_rotate() {
        let f = Fake {
            sync: Some(SyncStatusInfo {
                enabled: true,
                epoch: Some(2),
                blobs: 5,
                last_sync_ms: Some(1_000_000_000 - 5_000),
                conflicts: 1,
                error: Some("server said no\x1b[2J".into()),
            }),
            ..Fake::default()
        };
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Status, &c, con, None)), 0);
        let out = io.out();
        assert!(
            out.contains("key epoch: 2") && out.contains("5 s ago"),
            "{out}"
        );
        assert!(out.contains("conflicts: 1"));
        assert!(!out.contains('\x1b'));
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Now, &c, con, None)), 0);
        // Rotation asks; without an answer nothing is sent.
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| run(&Op::Rotate { yes: false }, &c, con, None)),
            1
        );
        assert!(!f.log.borrow().iter().any(|l| l == "sync_rotate"));
        let mut io = Io::new("");
        io.interactive = true;
        io.answers = VecDeque::from([true]);
        assert_eq!(
            io.run(|con| run(&Op::Rotate { yes: false }, &c, con, None)),
            0
        );
        assert_eq!(f.log.borrow().last().unwrap(), "sync_rotate");
        // Only the local daemon.
        assert!(c.hosts.borrow().iter().all(Option::is_none));
    }

    #[test]
    fn the_recovery_code_goes_to_standard_output_once() {
        let f = Fake {
            recovery: Some("TESTKEY-RECOV-ERYCO-DE".into()),
            ..Fake::default()
        };
        let c = FakeConnect::new(f);
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Recovery, &c, con, None)), 0);
        assert_eq!(io.out().matches("TESTKEY-RECOV-ERYCO-DE").count(), 1);
        assert!(!io.err().contains("TESTKEY"));
        // A refusal says why, without a code.
        let f = Fake {
            refuse: Some((ErrorCode::Forbidden, "local or SSH peers only".into())),
            ..Fake::default()
        };
        let c = FakeConnect::new(f);
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Recovery, &c, con, None)), 1);
        assert!(io.out().is_empty());
    }

    #[test]
    fn enable_edits_the_user_file() {
        let dir = hermitty_sessiond::testing::private_root().expect("dir");
        let path = dir.join("config.toml");
        std::fs::write(&path, "# mine\nfont.size = 12\n").expect("write");
        let c = FakeConnect::new(Fake::default());
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| run(&Op::Enable, &c, con, Some(&path))),
            0,
            "{}",
            io.err()
        );
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("# mine"), "lossless: {text}");
        assert!(text.contains("enabled = true"), "{text}");
        assert!(c.hosts.borrow().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn against_a_real_daemon() {
        let Some(td) = test_daemon(true) else {
            return;
        };
        let c = DaemonConnect(td.endpoint());
        let mut io = Io::new("");
        let code = io.run(|con| run(&Op::Status, &c, con, None));
        // No sync agent is wired in this tree yet: an answer or a refusal
        // that says so, never a hang.
        assert!(code == 0 || code == 1, "{code}: {}", io.err());
        let _ = td.stop();
    }
}
