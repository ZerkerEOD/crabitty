//! `daemon [--detach | --foreground] [--take-over]` and `daemon --upgrade`
//! (spec 4.2, 4.4).
//! Owner: WP-DAEMON; WP-UPGRADE (wave 4) added `--take-over` and
//! `--upgrade`.
//!
//! Order (spec 4.2 item 1, 4.3): under `--detach` the very first act is
//! `session_transport::detach()` (`setsid`; nothing on Windows), before
//! anything else; `--foreground` (the user unit, where systemd already
//! made the daemon a session leader) never calls it. Under `--take-over`
//! the hand-over channel (descriptor 3, `crabitty_pty::handover`) is
//! claimed next, before anything opens a file. Then inherited descriptors
//! above 2 (the channel excepted) are closed (Unix), then the options are
//! read, the uid rule and a root service's checks run (their refusal is
//! the last line a starting client reads), a detached daemon that does
//! not take over sends its standard streams to `/dev/null`, and the
//! daemon runs:
//! `crabitty_sessiond::upgrade::run_daemon` (the same checks, hardening,
//! the endpoint bound before any other side effect, and the daemon
//! itself, able to hand over on Linux) or, taking over,
//! `crabitty_sessiond::upgrade::run_take_over`.
//!
//! `daemon --upgrade` asks the running daemon to hand over to a new one
//! (spec 4.4) and prints the outcome.
//!
//! The one `unsafe` block of this executable closes inherited descriptors
//! (no safe wrapper closes a raw descriptor number); its argument is on
//! the block.

use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Duration;

/// The parsed command line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Args {
    /// `--detach`: started on demand by a client (spec 4.2 item 1).
    pub detach: bool,
    /// `--take-over`: started by the running daemon to take over (4.4).
    pub take_over: bool,
    /// `--upgrade`: ask the running daemon to hand over (4.4).
    pub upgrade: bool,
}

/// Parses `daemon`'s arguments. `--detach` and `--foreground` exclude each
/// other; without `--detach` the daemon runs in the foreground (with or
/// without `--foreground`). `--upgrade` stands alone.
pub(crate) fn parse(args: &[OsString]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut foreground = false;
    for arg in args {
        match arg.to_str() {
            Some("--detach") => a.detach = true,
            Some("--foreground") => foreground = true,
            Some("--take-over") => a.take_over = true,
            Some("--upgrade") => a.upgrade = true,
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }
    if a.detach && foreground {
        return Err("--detach and --foreground exclude each other".into());
    }
    if a.upgrade && (a.detach || foreground || a.take_over) {
        return Err("--upgrade takes no other option".into());
    }
    Ok(a)
}

/// The steps of the daemon's start, so their order is testable.
pub(crate) trait Steps {
    /// `session_transport::detach()`.
    fn detach(&mut self) -> std::io::Result<()>;
    /// Takes descriptor 3 as the hand-over channel (`--take-over`).
    fn claim_channel(&mut self) -> std::io::Result<()>;
    /// Closes inherited descriptors above 2 (the claimed channel excepted).
    fn close_inherited(&mut self);
    /// The daemon's options (directories, endpoint).
    fn options(&mut self, a: &Args) -> Result<crabitty_sessiond::DaemonOptions, String>;
    /// Runs the daemon until it stops.
    fn run(
        &mut self,
        o: crabitty_sessiond::DaemonOptions,
    ) -> Result<(), crabitty_sessiond::DaemonError>;
}

/// Runs the start in order.
pub(crate) fn start(a: &Args, s: &mut dyn Steps) -> ExitCode {
    let name = crabitty_brand::SESSION_BINARY_NAME;
    if a.detach
        && let Err(e) = s.detach()
    {
        eprintln!("{name}: cannot detach: {e}");
        return ExitCode::FAILURE;
    }
    if a.take_over
        && let Err(e) = s.claim_channel()
    {
        eprintln!("{name}: take-over refused: {e}");
        return ExitCode::FAILURE;
    }
    s.close_inherited();
    let o = match s.options(a) {
        Ok(o) => o,
        Err(m) => {
            eprintln!("{name}: {m}");
            return ExitCode::FAILURE;
        }
    };
    match s.run(o) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{name}: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Real {
    #[cfg(unix)]
    channel: Option<std::os::unix::net::UnixStream>,
}

impl Steps for Real {
    fn detach(&mut self) -> std::io::Result<()> {
        crabitty_session_transport::detach()
    }

    fn claim_channel(&mut self) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            self.channel = Some(crabitty_sessiond::upgrade::claim_channel()?);
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "live upgrade is supported on Linux only",
            ))
        }
    }

    #[allow(unsafe_code)]
    fn close_inherited(&mut self) {
        #[cfg(unix)]
        {
            let keep = self.channel.as_ref().map(std::os::fd::AsRawFd::as_raw_fd);
            for fd in crabitty_sessiond::hardening::inherited_fds() {
                if Some(fd) == keep {
                    continue;
                }
                // SAFETY: this runs on the main thread before the daemon
                // starts any thread or opens any file of its own (only the
                // `setsid` above came first, which opens nothing, and the
                // hand-over channel, which is skipped here), so every other
                // descriptor above 2 was inherited from the starter and
                // nothing in this process holds or will use it: no owner of
                // it can observe a double close or a reused number. The
                // listing's own descriptor is already closed
                // (`inherited_fds` leaves it out).
                unsafe { rustix::io::close(fd) };
            }
        }
    }

    fn options(&mut self, a: &Args) -> Result<crabitty_sessiond::DaemonOptions, String> {
        let dirs = crabitty_config::dirs::AppDirs::from_env()
            .ok_or("no home or application data directory")?;
        let endpoint =
            crabitty_session_transport::Endpoint::from_env_or(&dirs).map_err(|e| e.to_string())?;
        Ok(crabitty_sessiond::DaemonOptions {
            endpoint,
            dirs,
            config: None,
            foreground: !a.detach,
            take_over: a.take_over,
            // A backstop only: the actor wakes on messages and on its
            // nearest deadline (spec 22 idle budget).
            tick: Duration::from_secs(60),
        })
    }

    fn run(
        &mut self,
        o: crabitty_sessiond::DaemonOptions,
    ) -> Result<(), crabitty_sessiond::DaemonError> {
        // The refusals a starting client must be able to show (the uid
        // rule, a root service's checks) come before the streams go: a
        // client that started this daemon reads its standard error until
        // the socket answers.
        crabitty_sessiond::hardening::check_uids()?;
        crabitty_sessiond::root::preflight(&o)?;
        // A daemon taking over keeps the streams the running daemon gave
        // it (never a client's pipe): its refusal and its log go there.
        #[cfg(unix)]
        if let Some(c) = self.channel.take() {
            return crabitty_sessiond::upgrade::run_take_over(o, c);
        }
        if !o.foreground {
            quiet_standard_streams();
        }
        crabitty_sessiond::upgrade::run_daemon(o)
    }
}

/// A detached daemon's standard output and error go to `/dev/null`,
/// before it binds: nothing it writes later meets the pipe of the
/// client that started it, which closes once the socket answers. Best
/// effort: a failure leaves the streams as they were.
fn quiet_standard_streams() {
    #[cfg(unix)]
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        let _ = rustix::stdio::dup2_stdout(&null);
        let _ = rustix::stdio::dup2_stderr(&null);
    }
}

/// Asks the daemon of this user's endpoint (`<P>_SESSIOND_SOCKET` or the
/// runtime directory's) to hand over to a new one (spec 4.4): `Ok` with its
/// answer once the new daemon serves, `Err` with why not (the running
/// daemon then still serves). For `daemon --upgrade` and `sessiond
/// --upgrade`.
pub(crate) fn request_upgrade() -> Result<String, String> {
    let endpoint = crabitty_config::dirs::AppDirs::from_env()
        .ok_or_else(|| "no home or application data directory".to_owned())
        .and_then(|d| {
            crabitty_session_transport::Endpoint::from_env_or(&d).map_err(|e| e.to_string())
        })?;
    crabitty_sessiond::upgrade::request_upgrade(&endpoint)
}

/// `daemon --upgrade` (spec 4.4): asks the running daemon to hand over and
/// says how it went. Exit 0 once the new daemon serves; 1 when the running
/// daemon refused or the hand-over failed (it then still serves).
fn upgrade() -> ExitCode {
    let name = crabitty_brand::SESSION_BINARY_NAME;
    match request_upgrade() {
        Ok(m) => {
            println!("{name}: {m}");
            ExitCode::SUCCESS
        }
        Err(m) => {
            eprintln!("{name}: upgrade: {m}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let a = match parse(args) {
        Ok(a) => a,
        Err(m) => {
            eprintln!("{}: daemon: {m}", crabitty_brand::SESSION_BINARY_NAME);
            return ExitCode::from(crate::EXIT_USAGE);
        }
    };
    if a.upgrade {
        return upgrade();
    }
    start(&a, &mut Real::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Record(Vec<&'static str>);

    impl Steps for Record {
        fn detach(&mut self) -> std::io::Result<()> {
            self.0.push("detach");
            Ok(())
        }
        fn claim_channel(&mut self) -> std::io::Result<()> {
            self.0.push("channel");
            Ok(())
        }
        fn close_inherited(&mut self) {
            self.0.push("close");
        }
        fn options(&mut self, a: &Args) -> Result<crabitty_sessiond::DaemonOptions, String> {
            self.0.push("options");
            Ok(crabitty_sessiond::DaemonOptions {
                endpoint: crabitty_session_transport::Endpoint {
                    path: "/nonexistent/s.sock".into(),
                },
                dirs: crabitty_config::dirs::AppDirs {
                    data: "/d".into(),
                    state: "/s".into(),
                    cache: "/c".into(),
                    config: "/f".into(),
                    bundled: None,
                    runtime: None,
                },
                config: None,
                foreground: !a.detach,
                take_over: a.take_over,
                tick: Duration::from_millis(1),
            })
        }
        fn run(
            &mut self,
            o: crabitty_sessiond::DaemonOptions,
        ) -> Result<(), crabitty_sessiond::DaemonError> {
            self.0.push(match (o.foreground, o.take_over) {
                (_, true) => "run-take-over",
                (true, false) => "run-fg",
                (false, false) => "run-detached",
            });
            Ok(())
        }
    }

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn detach_is_the_first_act_and_foreground_never_detaches() {
        let mut r = Record::default();
        let a = parse(&os(&["--detach"])).unwrap();
        assert_eq!(start(&a, &mut r), ExitCode::SUCCESS);
        assert_eq!(r.0, ["detach", "close", "options", "run-detached"]);

        let mut r = Record::default();
        let a = parse(&os(&["--foreground"])).unwrap();
        assert_eq!(start(&a, &mut r), ExitCode::SUCCESS);
        assert_eq!(r.0, ["close", "options", "run-fg"]);

        let mut r = Record::default();
        start(&parse(&[]).unwrap(), &mut r);
        assert!(!r.0.contains(&"detach"));
    }

    #[test]
    fn a_take_over_claims_its_channel_before_closing_inherited_descriptors() {
        let mut r = Record::default();
        let a = parse(&os(&["--detach", "--take-over"])).unwrap();
        assert_eq!(start(&a, &mut r), ExitCode::SUCCESS);
        assert_eq!(
            r.0,
            ["detach", "channel", "close", "options", "run-take-over"]
        );
    }

    #[test]
    fn a_failed_detach_stops_before_anything_else() {
        struct Fails(Vec<&'static str>);
        impl Steps for Fails {
            fn detach(&mut self) -> std::io::Result<()> {
                self.0.push("detach");
                Err(std::io::Error::other("no"))
            }
            fn claim_channel(&mut self) -> std::io::Result<()> {
                self.0.push("channel");
                Err(std::io::Error::other("no"))
            }
            fn close_inherited(&mut self) {
                self.0.push("close");
            }
            fn options(&mut self, _: &Args) -> Result<crabitty_sessiond::DaemonOptions, String> {
                self.0.push("options");
                Err("x".into())
            }
            fn run(
                &mut self,
                _: crabitty_sessiond::DaemonOptions,
            ) -> Result<(), crabitty_sessiond::DaemonError> {
                self.0.push("run");
                Ok(())
            }
        }
        let mut f = Fails(Vec::new());
        assert_eq!(
            start(&parse(&os(&["--detach"])).unwrap(), &mut f),
            ExitCode::FAILURE
        );
        assert_eq!(f.0, ["detach"]);
        // A take-over without its channel runs nothing.
        let mut f = Fails(Vec::new());
        assert_eq!(
            start(&parse(&os(&["--take-over"])).unwrap(), &mut f),
            ExitCode::FAILURE
        );
        assert_eq!(f.0, ["channel"]);
    }

    #[test]
    fn arguments() {
        assert_eq!(parse(&[]), Ok(Args::default()));
        assert_eq!(
            parse(&os(&["--detach", "--take-over"])),
            Ok(Args {
                detach: true,
                take_over: true,
                upgrade: false,
            })
        );
        assert_eq!(
            parse(&os(&["--upgrade"])),
            Ok(Args {
                upgrade: true,
                ..Args::default()
            })
        );
        assert!(parse(&os(&["--detach", "--foreground"])).is_err());
        assert!(parse(&os(&["--upgrade", "--detach"])).is_err());
        assert!(parse(&os(&["--upgrade", "--take-over"])).is_err());
        assert!(parse(&os(&["--bogus"])).is_err());
    }
}
