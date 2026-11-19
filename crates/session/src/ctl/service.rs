//! `ctl service set|show|clear|deposit|needs relay|sync|tunnel [-H HOST]`
//! (supporter-services spec 16, 9.5, 9.6). Owner: WP-CLI6.
//!
//! - `set KIND [-H HOST] [--file F]`: the service URL, which may carry the
//!   credential (9.5), is read from standard input (typed without echo) or
//!   from F, never from an argument (checklist item 5); `ServiceSet`
//!   reaches local and SSH peers only (the daemon checks). The URL is never
//!   printed: the status shows the daemon's redacted form.
//! - `show [KIND] [-H HOST]`: `ServiceStatus` for one service or all three
//!   (the redacted URL, the state, the grant's expiry, the service's last
//!   reason, sanitised). No price, tier or level is shown (15).
//! - `clear KIND [-H HOST]`: `ServiceClear`.
//! - `deposit KIND -H HOST [--file F]`: `GrantDeposit` of a grant read from
//!   standard input or F (9.6: normally the grant agent deposits by
//!   itself; this is the manual path for a host this device reaches).
//! - `needs [-H HOST]`: `GrantNeeds`, the services HOST wants grants for.
//!
//! Not built: the warning of 9.5 for a host whose key store is the
//! plaintext file store (no request reports a daemon's key-store backend).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crabitty_core::launch::exit_code;
use crabitty_session_proto::msg::{ServiceKind, ServiceState};
use crabitty_session_proto::text::sanitize;

use super::pair::common::{self, Args, Connect, Daemon, fail, req_fail, service_name};
use super::run::Console;

/// Largest URL or grant read (the codec's 2 KiB).
const SECRET_MAX: usize = 2048;

pub(super) fn usage() -> String {
    format!(
        "usage: {0} service set relay|sync|tunnel [-H HOST] [--file FILE]\n       \
         {0} service show [relay|sync|tunnel] [-H HOST]\n       \
         {0} service clear relay|sync|tunnel [-H HOST]\n       \
         {0} service deposit relay|sync|tunnel -H HOST [--file FILE]\n       \
         {0} service needs [-H HOST]\n       \
         (the address and the access token are read from standard input or FILE, never an argument)",
        crabitty_brand::BINARY_NAME
    )
}

/// A `service` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Set {
        kind: ServiceKind,
        file: Option<PathBuf>,
    },
    Show {
        kind: Option<ServiceKind>,
    },
    Clear {
        kind: ServiceKind,
    },
    Deposit {
        kind: ServiceKind,
        file: Option<PathBuf>,
    },
    Needs,
}

/// Parses the words after `service`: the operation and `-H`.
pub(crate) fn parse(args: &[OsString]) -> Result<(Op, Option<String>), String> {
    let mut w = Args::new(args)?;
    let sub = w
        .next()
        .ok_or("service needs set, show, clear, deposit or needs")?;
    let (mut host, mut file, mut kind) = (None, None, None);
    while let Some(a) = w.next() {
        match a.as_str() {
            "-H" => host = Some(w.host()?),
            "--file" if matches!(sub.as_str(), "set" | "deposit") => {
                file = Some(PathBuf::from(w.value("--file")?));
            }
            o if kind.is_none() && !o.starts_with('-') && sub != "needs" => {
                kind = Some(
                    common::parse_service(o)
                        .ok_or_else(|| format!("{o:?}: relay, sync or tunnel"))?,
                );
            }
            o => return Err(common::unexpected(o)),
        }
    }
    let need = |k: Option<ServiceKind>| {
        k.ok_or_else(|| format!("service {sub} needs relay, sync or tunnel"))
    };
    let op = match sub.as_str() {
        "set" => Op::Set {
            kind: need(kind)?,
            file,
        },
        "show" | "status" => Op::Show { kind },
        "clear" => Op::Clear { kind: need(kind)? },
        "deposit" => {
            if host.is_none() {
                return Err("service deposit needs -H HOST".into());
            }
            Op::Deposit {
                kind: need(kind)?,
                file,
            }
        }
        "needs" => Op::Needs,
        o => return Err(format!("unknown subcommand {o:?}")),
    };
    Ok((op, host))
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let (op, host) = match parse(args) {
        Ok(v) => v,
        Err(e) => return common::usage_error(&e, &usage()),
    };
    common::with_console(|con| run(&op, host.as_deref(), &common::Live, con))
}

/// Runs a `service` command; returns the exit status (spec 8.4).
pub(crate) fn run(op: &Op, host: Option<&str>, c: &dyn Connect, con: &mut Console<'_>) -> u8 {
    let what = common::daemon_word(host);
    match op {
        Op::Set { kind, file } => set(c, con, host, *kind, file.as_deref()),
        Op::Deposit { kind, file } => deposit(c, con, host, *kind, file.as_deref()),
        Op::Show { kind } => {
            let mut d = match c.connect(host, false) {
                Ok(d) => d,
                Err(e) => return common::client_fail(con, &what, &e),
            };
            let kinds: &[ServiceKind] = match kind {
                Some(k) => std::slice::from_ref(k),
                None => &[ServiceKind::Relay, ServiceKind::Sync, ServiceKind::Tunnel],
            };
            for k in kinds {
                if let Err(code) = show_one(&mut *d, con, *k) {
                    return code;
                }
                if *k == ServiceKind::Tunnel {
                    show_link(&mut *d, con);
                }
            }
            exit_code::SUCCESS
        }
        Op::Clear { kind } => {
            let mut d = match c.connect(host, host.is_none()) {
                Ok(d) => d,
                Err(e) => return common::client_fail(con, &what, &e),
            };
            match d.service_clear(*kind) {
                Ok(()) => {
                    let _ = writeln!(con.out, "{}: cleared", service_name(*kind));
                    exit_code::SUCCESS
                }
                Err(e) => req_fail(con, service_name(*kind), e),
            }
        }
        Op::Needs => {
            let mut d = match c.connect(host, host.is_none()) {
                Ok(d) => d,
                Err(e) => return common::client_fail(con, &what, &e),
            };
            match d.grant_needs() {
                Ok(n) => {
                    if n.wanted.is_empty() {
                        let _ = writeln!(con.out, "{what} needs no access from any service");
                    } else {
                        let names: Vec<&str> = n.wanted.iter().map(|k| service_name(*k)).collect();
                        let _ = writeln!(con.out, "{what} needs access from: {}", names.join(", "));
                    }
                    exit_code::SUCCESS
                }
                Err(e) => req_fail(con, "access needs", e),
            }
        }
    }
}

fn set(
    c: &dyn Connect,
    con: &mut Console<'_>,
    host: Option<&str>,
    kind: ServiceKind,
    file: Option<&Path>,
) -> u8 {
    let prompt = format!("{} URL (not shown): ", service_name(kind));
    let url = match common::read_secret(con, file, &prompt, SECRET_MAX) {
        Ok(u) => u,
        Err(m) => return fail(con, exit_code::USAGE, &m),
    };
    if !(url.0.starts_with("https://") || url.0.starts_with("http://")) {
        return fail(
            con,
            exit_code::USAGE,
            "a service URL starts with https:// (http:// only to loopback or an opted-in \
             private address)",
        );
    }
    let what = common::daemon_word(host);
    let mut d = match c.connect(host, host.is_none()) {
        Ok(d) => d,
        Err(e) => return common::client_fail(con, &what, &e),
    };
    let r = d.service_set(kind, &url.0);
    drop(url);
    if let Err(e) = r {
        return req_fail(con, service_name(kind), e);
    }
    let _ = writeln!(con.out, "{}: set", service_name(kind));
    // The redacted form as the daemon stored it; a failure here is not one
    // of `set`.
    let _ = show_one(&mut *d, con, kind);
    exit_code::SUCCESS
}

fn deposit(
    c: &dyn Connect,
    con: &mut Console<'_>,
    host: Option<&str>,
    kind: ServiceKind,
    file: Option<&Path>,
) -> u8 {
    let prompt = format!("{} access token (not shown): ", service_name(kind));
    let grant = match common::read_secret(con, file, &prompt, SECRET_MAX) {
        Ok(g) => g,
        Err(m) => return fail(con, exit_code::USAGE, &m),
    };
    let what = common::daemon_word(host);
    let mut d = match c.connect(host, false) {
        Ok(d) => d,
        Err(e) => return common::client_fail(con, &what, &e),
    };
    let r = d.grant_deposit(kind, &grant.0);
    drop(grant);
    match r {
        Ok(()) => {
            let _ = writeln!(
                con.out,
                "{}: access token handed to {what}",
                service_name(kind)
            );
            exit_code::SUCCESS
        }
        Err(e) => req_fail(con, service_name(kind), e),
    }
}

fn state_text(s: ServiceState) -> &'static str {
    match s {
        ServiceState::Unconfigured => "not configured",
        ServiceState::NoGrant => "set up; waiting for access from the service",
        ServiceState::Ready => "ready",
        ServiceState::Renewing => "renewing access",
        ServiceState::Failed => "the last request failed",
        ServiceState::Ending => "the service ends access",
    }
}

/// One status line; `Err` is the exit status after a message.
fn show_one(d: &mut dyn Daemon, con: &mut Console<'_>, kind: ServiceKind) -> Result<(), u8> {
    let s = d
        .service_status(kind)
        .map_err(|e| req_fail(con, service_name(kind), e))?;
    let mut line = format!("{}: {}", service_name(kind), state_text(s.state));
    if !s.url_redacted.is_empty() {
        line.push_str(&format!(", {}", sanitize(&s.url_redacted, 2048)));
    }
    if let Some(t) = s.grant_exp_ms {
        let when = common::within(con.now_ms, t);
        if when == "passed" {
            line.push_str(", access expired");
        } else {
            line.push_str(&format!(", access expires {when}"));
        }
    }
    if let Some(r) = &s.reason {
        line.push_str(&format!("; {}", common::clean(r)));
    }
    let _ = writeln!(con.out, "{line}");
    Ok(())
}

/// The Tunnel service's link lines (8.6, 9.4): its state, the named
/// limits the service announced and the last refusal. A daemon that does
/// not answer `BrokerLinkStatus` (an older one) adds nothing.
fn show_link(d: &mut dyn Daemon, con: &mut Console<'_>) {
    use crabitty_session_proto::msg::BrokerState;
    let Ok(l) = d.broker_link_status() else {
        return;
    };
    let state = match &l.state {
        BrokerState::Off => "off".to_owned(),
        BrokerState::Connecting => "connecting".to_owned(),
        BrokerState::Registered { .. } => "registered".to_owned(),
        BrokerState::NeedsGrant => "waiting for access from the service".to_owned(),
        BrokerState::Refused { reason, limit } => match limit {
            Some(n) => format!(
                "refused: {} (limit {})",
                common::clean(reason),
                common::clean(n)
            ),
            None => format!("refused: {}", common::clean(reason)),
        },
    };
    let _ = writeln!(con.out, "  link: {state}");
    if !l.limits.is_empty() {
        let named: Vec<String> = l
            .limits
            .iter()
            .map(|(n, v)| format!("{} {v}", common::clean(n)))
            .collect();
        let _ = writeln!(con.out, "  limits: {}", named.join(", "));
    }
    if let Some((reason, limit)) = &l.last_refusal {
        match limit {
            Some(n) => {
                let _ = writeln!(
                    con.out,
                    "  last refusal: {} (limit {})",
                    common::clean(reason),
                    common::clean(n)
                );
            }
            None => {
                let _ = writeln!(con.out, "  last refusal: {}", common::clean(reason));
            }
        }
    }
    if let Some(e) = &l.error {
        let _ = writeln!(con.out, "  not running: {}", common::clean(e));
    }
}

#[cfg(test)]
mod tests {
    use crabitty_session_client::{GrantNeeds, ServiceStatus};
    use crabitty_session_proto::msg::{ErrorCode, Platform};

    use super::super::pair::common::testing::{
        DaemonConnect, Fake, FakeConnect, Io, test_daemon, words,
    };
    use super::*;

    const URL: &str = "https://TESTKEY-cred@relay.example.org";

    fn fake() -> Fake {
        Fake {
            status: Some(ServiceStatus {
                url_redacted: "https://••••@relay.example.org".into(),
                grant_exp_ms: Some(1_000_000_000 + 3 * 3_600_000),
                state: ServiceState::Ready,
                reason: Some("fine\x1b]0;x\x07".into()),
            }),
            needs: Some(GrantNeeds {
                install_id: [0; 16],
                daemon_key: [4; 65],
                platform: Platform::Linux,
                wanted: vec![ServiceKind::Relay, ServiceKind::Tunnel],
            }),
            ..Fake::default()
        }
    }

    #[test]
    fn parses() {
        assert_eq!(
            parse(&words(&["set", "relay", "-H", "box"])).unwrap(),
            (
                Op::Set {
                    kind: ServiceKind::Relay,
                    file: None
                },
                Some("box".into())
            )
        );
        assert_eq!(
            parse(&words(&["show"])).unwrap(),
            (Op::Show { kind: None }, None)
        );
        for bad in [
            &["set"][..],
            &["set", "mail"],
            // The URL is never an argument.
            &["set", "relay", URL],
            &["deposit", "relay"],
            &["clear", "--file", "f", "relay"],
            &["needs", "relay"],
            &[],
        ] {
            assert!(parse(&words(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn set_reads_the_url_from_standard_input_and_never_prints_it() {
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new(&format!("{URL}\n"));
        let op = Op::Set {
            kind: ServiceKind::Relay,
            file: None,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0, "{}", io.err());
        assert_eq!(f.secrets.borrow().as_slice(), [URL]);
        assert!(!io.out().contains("TESTKEY") && !io.err().contains("TESTKEY"));
        assert!(io.out().contains("relay: set"));
        assert!(io.out().contains("••••@relay.example.org"));
        assert!(!io.out().contains('\x1b'), "sanitised");
        // Not a URL: refused before connecting.
        let c = FakeConnect::new(fake());
        let mut io = Io::new("TESTKEY-cred\n");
        assert_eq!(io.run(|con| run(&op, None, &c, con)), exit_code::USAGE);
        assert!(c.hosts.borrow().is_empty());
        assert!(!io.err().contains("TESTKEY"));
    }

    #[test]
    fn a_refusal_does_not_echo_the_url() {
        let f = Fake {
            refuse: Some((ErrorCode::Forbidden, "local or SSH peers only".into())),
            ..fake()
        };
        let c = FakeConnect::new(f);
        let mut io = Io::new(&format!("{URL}\n"));
        let op = Op::Set {
            kind: ServiceKind::Sync,
            file: None,
        };
        assert_eq!(io.run(|con| run(&op, Some("box"), &c, con)), 1);
        assert!(io.err().contains("local or SSH peers only"));
        assert!(!io.err().contains("TESTKEY"));
    }

    #[test]
    fn show_deposit_clear_needs() {
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| run(&Op::Show { kind: None }, None, &c, con)),
            0
        );
        let out = io.out();
        assert_eq!(
            out.lines().count(),
            3,
            "no link lines without an answer: {out}"
        );
        assert!(out.contains("access expires in 3 h"), "{out}");
        for word in ["price", "tier", "level", "supporter"] {
            assert!(!out.to_lowercase().contains(word), "{out}");
        }

        let mut io = Io::new("TESTKEY-grant\n");
        let op = Op::Deposit {
            kind: ServiceKind::Tunnel,
            file: None,
        };
        assert_eq!(io.run(|con| run(&op, Some("box"), &c, con)), 0);
        assert_eq!(f.secrets.borrow().last().unwrap(), "TESTKEY-grant");
        assert!(!io.out().contains("TESTKEY"));

        let mut io = Io::new("");
        let op = Op::Clear {
            kind: ServiceKind::Tunnel,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0);
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Needs, Some("box"), &c, con)), 0);
        assert!(io.out().contains("relay, tunnel"));
    }

    #[test]
    fn show_tunnel_adds_the_link_state_limits_and_last_refusal() {
        let f = Fake {
            link: Some(crabitty_session_client::BrokerLinkStatus {
                state: crabitty_session_proto::msg::BrokerState::Registered {
                    routing_id: [1; 16],
                },
                limits: vec![("max_devices".into(), 64)],
                last_refusal: Some(("busy\x1b[2J".into(), Some("max_conns".into()))),
                error: None,
            }),
            ..fake()
        };
        let c = FakeConnect::new(f);
        let mut io = Io::new("");
        let op = Op::Show {
            kind: Some(ServiceKind::Tunnel),
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0);
        let out = io.out();
        assert!(out.contains("  link: registered"), "{out}");
        assert!(out.contains("  limits: max_devices 64"), "{out}");
        assert!(out.contains("  last refusal: busy"), "{out}");
        assert!(out.contains("(limit max_conns)"), "{out}");
        assert!(!out.contains('\x1b'), "{out}");
    }

    #[test]
    fn a_daemon_with_nothing_configured_shows_every_service() {
        let Some(td) = test_daemon(false) else {
            return;
        };
        let c = DaemonConnect(td.endpoint());
        let mut io = Io::new("");
        let code = io.run(|con| run(&Op::Show { kind: None }, None, &c, con));
        // The daemon's grant agent answers (J3): nothing is configured.
        assert_eq!(code, 0, "{}", io.err());
        assert!(io.out().contains("relay"), "{}", io.out());
        let _ = td.stop();
    }
}
