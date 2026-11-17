//! `daemon [--detach | --foreground] [--take-over]` (spec 4.2, 4.4).
//! Owner: WP-DAEMON (UPGRADE adds `--take-over` in wave 4).
//!
//! Order (spec 4.2 item 1, 4.3): under `--detach` the very first act is
//! `session_transport::detach()` (`setsid`; nothing on Windows), before
//! anything else; `--foreground` (the user unit, where systemd already
//! made the daemon a session leader) never calls it. Then inherited
//! descriptors above 2 are closed (Unix), then the options are read and
//! `hermitty_sessiond::actor::run_daemon` runs the rest: root refusal,
//! hardening, the endpoint bound before any other side effect, and the
//! daemon itself.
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
    /// `--take-over` (WP-UPGRADE).
    pub take_over: bool,
}

/// Parses `daemon`'s arguments. `--detach` and `--foreground` exclude each
/// other; neither runs in the foreground.
pub(crate) fn parse(args: &[OsString]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut foreground = false;
    for arg in args {
        match arg.to_str() {
            Some("--detach") => a.detach = true,
            Some("--foreground") => foreground = true,
            Some("--take-over") => a.take_over = true,
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }
    if a.detach && foreground {
        return Err("--detach and --foreground exclude each other".into());
    }
    Ok(a)
}

/// The steps of the daemon's start, so their order is testable.
pub(crate) trait Steps {
    /// `session_transport::detach()`.
    fn detach(&mut self) -> std::io::Result<()>;
    /// Closes inherited descriptors above 2.
    fn close_inherited(&mut self);
    /// The daemon's options (directories, endpoint).
    fn options(&mut self, a: &Args) -> Result<hermitty_sessiond::DaemonOptions, String>;
    /// Runs the daemon until it stops.
    fn run(
        &mut self,
        o: hermitty_sessiond::DaemonOptions,
    ) -> Result<(), hermitty_sessiond::DaemonError>;
}

/// Runs the start in order.
pub(crate) fn start(a: &Args, s: &mut dyn Steps) -> ExitCode {
    let name = hermitty_brand::SESSION_BINARY_NAME;
    if a.detach
        && let Err(e) = s.detach()
    {
        eprintln!("{name}: cannot detach: {e}");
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

struct Real;

impl Steps for Real {
    fn detach(&mut self) -> std::io::Result<()> {
        hermitty_session_transport::detach()
    }

    #[allow(unsafe_code)]
    fn close_inherited(&mut self) {
        #[cfg(unix)]
        for fd in hermitty_sessiond::hardening::inherited_fds() {
            // SAFETY: this runs on the main thread before the daemon starts
            // any thread or opens any file of its own (only the `setsid`
            // above came first, which opens nothing), so every descriptor
            // above 2 was inherited from the starter and nothing in this
            // process holds or will use it: no owner of it can observe a
            // double close or a reused number. The listing's own
            // descriptor is already closed (`inherited_fds` leaves it out).
            unsafe { rustix::io::close(fd) };
        }
    }

    fn options(&mut self, a: &Args) -> Result<hermitty_sessiond::DaemonOptions, String> {
        let dirs = hermitty_config::dirs::AppDirs::from_env()
            .ok_or("no home or application data directory")?;
        let endpoint =
            hermitty_session_transport::Endpoint::from_env_or(&dirs).map_err(|e| e.to_string())?;
        Ok(hermitty_sessiond::DaemonOptions {
            endpoint,
            dirs,
            config: None,
            foreground: !a.detach,
            take_over: a.take_over,
            tick: Duration::from_millis(250),
        })
    }

    fn run(
        &mut self,
        o: hermitty_sessiond::DaemonOptions,
    ) -> Result<(), hermitty_sessiond::DaemonError> {
        hermitty_sessiond::actor::run_daemon(o)
    }
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let a = match parse(args) {
        Ok(a) => a,
        Err(m) => {
            eprintln!("{}: daemon: {m}", hermitty_brand::SESSION_BINARY_NAME);
            return ExitCode::from(crate::EXIT_USAGE);
        }
    };
    start(&a, &mut Real)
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
        fn close_inherited(&mut self) {
            self.0.push("close");
        }
        fn options(&mut self, a: &Args) -> Result<hermitty_sessiond::DaemonOptions, String> {
            self.0.push("options");
            Ok(hermitty_sessiond::DaemonOptions {
                endpoint: hermitty_session_transport::Endpoint {
                    path: "/nonexistent/s.sock".into(),
                },
                dirs: hermitty_config::dirs::AppDirs {
                    data: "/d".into(),
                    state: "/s".into(),
                    cache: "/c".into(),
                    config: "/f".into(),
                    bundled: None,
                    runtime: None,
                },
                config: None,
                foreground: !a.detach,
                take_over: false,
                tick: Duration::from_millis(1),
            })
        }
        fn run(
            &mut self,
            o: hermitty_sessiond::DaemonOptions,
        ) -> Result<(), hermitty_sessiond::DaemonError> {
            self.0.push(if o.foreground {
                "run-fg"
            } else {
                "run-detached"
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
    fn a_failed_detach_stops_before_anything_else() {
        struct Fails(Vec<&'static str>);
        impl Steps for Fails {
            fn detach(&mut self) -> std::io::Result<()> {
                self.0.push("detach");
                Err(std::io::Error::other("no"))
            }
            fn close_inherited(&mut self) {
                self.0.push("close");
            }
            fn options(&mut self, _: &Args) -> Result<hermitty_sessiond::DaemonOptions, String> {
                self.0.push("options");
                Err("x".into())
            }
            fn run(
                &mut self,
                _: hermitty_sessiond::DaemonOptions,
            ) -> Result<(), hermitty_sessiond::DaemonError> {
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
    }

    #[test]
    fn arguments() {
        assert_eq!(parse(&[]), Ok(Args::default()));
        assert_eq!(
            parse(&os(&["--detach", "--take-over"])),
            Ok(Args {
                detach: true,
                take_over: true
            })
        );
        assert!(parse(&os(&["--detach", "--foreground"])).is_err());
        assert!(parse(&os(&["--bogus"])).is_err());
    }
}
