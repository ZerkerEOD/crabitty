//! `ctl devices [ls|rename|role|revoke|rotate-key|rotate-daemon-key|
//! rotate-route] [-H HOST]` (supporter-services spec 16, 4, 7.7). Owner:
//! WP-CLI6.
//!
//! - `ls` (the default): the daemon's registry (`DevicesList`; a
//!   non-admin device sees its own entry only).
//! - `rename DEVICE NAME`, `role DEVICE ro|rw|admin`: `DeviceSet`.
//! - `revoke DEVICE [-y]`: `DeviceRevoke`, after a confirmation naming the
//!   device (4.4: the daemon closes its connections before it answers).
//! - `rotate-daemon-key [--status | --switch [--force]] [-y]`:
//!   `RotateDaemonKey` (7.7, J2). Without a flag it begins a rotation;
//!   `--switch --force` cuts off every device that did not acknowledge, so
//!   it asks first (threat model residual 20).
//! - `rotate-route [-y]`: `RotateRoute` (8.3, 8.5; J3), after a
//!   confirmation: every device then needs a ticket for the new route.
//! - `rotate-key [--finish] [-y]`: `RotateOwnKey` to this machine's
//!   background session service (7.7): it moves this device's key to a new
//!   one on every paired host it reaches and lists, per host, which moved
//!   and which were not reached. The old key stays valid for those until a
//!   later run reaches them; `--finish` (asked first) makes the new key the
//!   device's own even when some were not reached (they must pair again).
//!
//! DEVICE is a name, a key fingerprint (`SHA256:…`), or the key id in hex
//! (or a unique prefix of at least 8 hex digits).

use std::ffi::OsString;
use std::process::ExitCode;

use hermitty_core::launch::exit_code;
use hermitty_session_client::{DaemonKeyRotation, DeviceChange, fingerprint};
use hermitty_session_proto::msg::{DeviceInfo, DeviceRole, RotationStep};
use hermitty_session_proto::text::sanitize;

use super::pair::common::{
    self, Args, Connect, Daemon, ago, fail, hex, platform_name, req_fail, role_name,
};
use super::run::Console;

pub(super) fn usage() -> String {
    format!(
        "usage: {0} devices [ls] [-H HOST]\n       \
         {0} devices rename DEVICE NAME [-H HOST]\n       \
         {0} devices role DEVICE ro|rw|admin [-H HOST]\n       \
         {0} devices revoke DEVICE [-H HOST] [-y]\n       \
         {0} devices rotate-daemon-key [--status | --switch [--force]] [-H HOST] [-y]\n       \
         {0} devices rotate-route [-H HOST] [-y]\n       \
         {0} devices rotate-key [--finish] [-y]\n       \
         (DEVICE: a name, a SHA256: fingerprint or a key id in hex)",
        hermitty_brand::BINARY_NAME
    )
}

/// A `devices` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Ls,
    Rename {
        device: String,
        name: String,
    },
    Role {
        device: String,
        role: DeviceRole,
    },
    Revoke {
        device: String,
        yes: bool,
    },
    RotateDaemonKey {
        step: RotationStep,
        yes: bool,
    },
    RotateRoute {
        yes: bool,
    },
    /// This device's own key, on every paired host (7.7).
    RotateKey {
        finish: bool,
        yes: bool,
    },
    /// A subcommand of spec 16 without a protocol request yet.
    #[allow(dead_code)] // kept for later subcommands
    NotBuilt(&'static str),
}

/// Parses the words after `devices`: the operation and `-H`.
pub(crate) fn parse(args: &[OsString]) -> Result<(Op, Option<String>), String> {
    let mut w = Args::new(args)?;
    let sub = match w.peek() {
        Some(s) if !s.starts_with('-') => {
            let s = s.to_owned();
            w.next();
            s
        }
        _ => "ls".into(),
    };
    let mut host = None;
    let mut yes = false;
    let mut pos: Vec<String> = Vec::new();
    let (mut status, mut switch, mut force, mut finish) = (false, false, false, false);
    while let Some(a) = w.next() {
        match a.as_str() {
            "-H" => host = Some(w.host()?),
            "-y" | "--yes" => yes = true,
            "--status" if sub == "rotate-daemon-key" => status = true,
            "--switch" if sub == "rotate-daemon-key" => switch = true,
            "--force" if sub == "rotate-daemon-key" => force = true,
            "--finish" if sub == "rotate-key" => finish = true,
            o if o.starts_with('-') => return Err(common::unexpected(o)),
            o => pos.push(o.to_owned()),
        }
    }
    let want = |n: usize| -> Result<(), String> {
        if pos.len() == n {
            Ok(())
        } else {
            Err(format!("devices {sub}: {n} argument(s) expected"))
        }
    };
    let op = match sub.as_str() {
        "ls" | "list" => {
            want(0)?;
            Op::Ls
        }
        "rename" => {
            want(2)?;
            Op::Rename {
                device: pos[0].clone(),
                name: common::check_name(&pos[1])?,
            }
        }
        "role" => {
            want(2)?;
            let role = common::parse_role(&pos[1])
                .ok_or_else(|| format!("{:?}: ro, rw or admin", pos[1]))?;
            Op::Role {
                device: pos[0].clone(),
                role,
            }
        }
        "revoke" => {
            want(1)?;
            Op::Revoke {
                device: pos[0].clone(),
                yes,
            }
        }
        "rotate-daemon-key" => {
            want(0)?;
            if status && (switch || force) {
                return Err("--status and --switch exclude each other".into());
            }
            if force && !switch {
                return Err("--force goes with --switch".into());
            }
            let step = if status {
                RotationStep::Status
            } else if switch {
                RotationStep::Switch { force }
            } else {
                RotationStep::Begin
            };
            Op::RotateDaemonKey { step, yes }
        }
        "rotate-key" => {
            want(0)?;
            if host.is_some() {
                return Err(
                    "rotate-key works on this machine: its background session service holds \
                     this device's key"
                        .into(),
                );
            }
            if status || switch || force {
                return Err("rotate-key takes --finish and -y only".into());
            }
            Op::RotateKey { finish, yes }
        }
        "rotate-route" => {
            want(0)?;
            Op::RotateRoute { yes }
        }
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

/// Runs a `devices` command; returns the exit status (spec 8.4).
pub(crate) fn run(op: &Op, host: Option<&str>, c: &dyn Connect, con: &mut Console<'_>) -> u8 {
    if let Op::NotBuilt(m) = op {
        return fail(con, exit_code::FAILURE, m);
    }
    let what = common::daemon_word(host);
    let mut d = match c.connect(host, host.is_none()) {
        Ok(d) => d,
        Err(e) => return common::client_fail(con, &what, &e),
    };
    match op {
        Op::Ls => ls(&mut *d, con),
        Op::Rename { device, name } => {
            let dev = match find(&mut *d, con, device) {
                Ok(dev) => dev,
                Err(code) => return code,
            };
            let change = DeviceChange {
                name: Some(name.clone()),
                ..DeviceChange::default()
            };
            match d.device_set(dev.key_id, change) {
                Ok(()) => {
                    let _ = writeln!(
                        con.out,
                        "renamed {} to {}",
                        sanitize(&dev.name, 64),
                        sanitize(name, 64)
                    );
                    exit_code::SUCCESS
                }
                Err(e) => req_fail(con, "rename", e),
            }
        }
        Op::Role { device, role } => {
            let dev = match find(&mut *d, con, device) {
                Ok(dev) => dev,
                Err(code) => return code,
            };
            let change = DeviceChange {
                role: Some(*role),
                ..DeviceChange::default()
            };
            match d.device_set(dev.key_id, change) {
                Ok(()) => {
                    let _ = writeln!(
                        con.out,
                        "{} is now {}",
                        sanitize(&dev.name, 64),
                        role_name(*role)
                    );
                    exit_code::SUCCESS
                }
                Err(e) => req_fail(con, "role", e),
            }
        }
        Op::Revoke { device, yes } => {
            let dev = match find(&mut *d, con, device) {
                Ok(dev) => dev,
                Err(code) => return code,
            };
            let q = format!(
                "Revoke {} ({}, {})? It is disconnected now and must pair again. [y/N] ",
                sanitize(&dev.name, 64),
                fingerprint(&dev.key_id),
                role_name(dev.role)
            );
            if !common::confirm(con, *yes, &q) {
                return fail(
                    con,
                    exit_code::FAILURE,
                    "not revoked (confirm on a terminal, or give -y)",
                );
            }
            match d.revoke(dev.key_id) {
                Ok(()) => {
                    let _ = writeln!(con.out, "revoked {}", sanitize(&dev.name, 64));
                    exit_code::SUCCESS
                }
                Err(e) => req_fail(con, "revoke", e),
            }
        }
        Op::RotateDaemonKey { step, yes } => rotate(&mut *d, con, *step, *yes, &what),
        Op::RotateRoute { yes } => {
            let q = "Use a new broker routing id? Every device must get a new ticket (over a \
                     direct or SSH connection) before it can use the tunnel service again. [y/N] ";
            if !common::confirm(con, *yes, q) {
                return fail(
                    con,
                    exit_code::FAILURE,
                    "not rotated (confirm on a terminal, or give -y)",
                );
            }
            match d.rotate_route() {
                Ok(()) => {
                    let _ = writeln!(con.out, "{what} registers a new routing id");
                    exit_code::SUCCESS
                }
                Err(e) => req_fail(con, "rotate-route", e),
            }
        }
        Op::RotateKey { finish, yes } => rotate_key(&mut *d, con, *finish, *yes),
        Op::NotBuilt(_) => unreachable!("handled above"),
    }
}

/// `devices rotate-key` (7.7): one line per paired host.
fn rotate_key(d: &mut dyn Daemon, con: &mut Console<'_>, finish: bool, yes: bool) -> u8 {
    use hermitty_session_proto::msg::OwnKeyOutcome as O;
    if finish {
        let q = "Make the new key this device's own now? Paired hosts that were not reached \
                 refuse this device afterwards and must be paired again. [y/N] ";
        if !common::confirm(con, yes, q) {
            return fail(
                con,
                exit_code::FAILURE,
                "not finished (confirm on a terminal, or give -y)",
            );
        }
    }
    let r = match d.rotate_own_key(finish) {
        Ok(r) => r,
        Err(e) => return req_fail(con, "rotate-key", e),
    };
    if r.results.is_empty() {
        let _ = writeln!(con.out, "no paired hosts");
    }
    let mut left = 0;
    for (id, name, outcome) in &r.results {
        let what = match outcome {
            O::Rotated => "moved to the new key".to_owned(),
            O::Already => "already on the new key".to_owned(),
            O::Unreachable { reason } => {
                left += 1;
                format!(
                    "not reached ({}); it keeps the old key",
                    sanitize(reason, 256)
                )
            }
            O::Refused { reason } => {
                left += 1;
                format!("refused: {}", sanitize(reason, 256))
            }
        };
        let _ = writeln!(
            con.out,
            "{} ({}): {what}",
            sanitize(name, 64),
            fingerprint(id)
        );
    }
    if r.finished {
        let _ = writeln!(
            con.out,
            "this device's key is now {}",
            fingerprint(&r.current_key_id)
        );
        exit_code::SUCCESS
    } else {
        let _ = writeln!(
            con.out,
            "{left} host{} still on the old key: run `{} devices rotate-key` again when {} reachable, or add --finish",
            if left == 1 { " is" } else { "s are" },
            hermitty_brand::BINARY_NAME,
            if left == 1 { "it is" } else { "they are" },
        );
        exit_code::FAILURE
    }
}

fn ls(d: &mut dyn Daemon, con: &mut Console<'_>) -> u8 {
    let list = match d.devices() {
        Ok(l) => l,
        Err(e) => return req_fail(con, "devices", e),
    };
    if list.is_empty() {
        let _ = writeln!(con.out, "no paired devices");
        return exit_code::SUCCESS;
    }
    let now = con.now_ms;
    for e in &list {
        let mut line = format!(
            "{}{}  {}  {}  {}  added {} by {}",
            sanitize(&e.name, 64),
            if e.this_device { " (this device)" } else { "" },
            role_name(e.role),
            platform_name(e.platform),
            fingerprint(&e.key_id),
            ago(now, e.added_ms),
            sanitize(&e.added_by, 64),
        );
        match e.last_seen_ms {
            Some(t) => line.push_str(&format!(", last seen {}", ago(now, t))),
            None => line.push_str(", never seen"),
        }
        if let Some(t) = e.expires_ms {
            line.push_str(&format!(", expires {}", common::within(now, t)));
        }
        if e.push {
            line.push_str(", push on");
        }
        let _ = writeln!(con.out, "{line}");
    }
    exit_code::SUCCESS
}

/// The one registry entry `which` names (a name, a fingerprint, a key id
/// or a unique hex prefix of at least 8 digits); `Err` is the exit status
/// after a message.
fn find(d: &mut dyn Daemon, con: &mut Console<'_>, which: &str) -> Result<DeviceInfo, u8> {
    let list = d.devices().map_err(|e| req_fail(con, "devices", e))?;
    let lower = which.to_ascii_lowercase();
    let is_hex =
        lower.len() >= 8 && lower.len() <= 32 && lower.bytes().all(|b| b.is_ascii_hexdigit());
    let hits: Vec<&DeviceInfo> = list
        .iter()
        .filter(|e| {
            e.name == which
                || fingerprint(&e.key_id) == which
                || (is_hex && hex(&e.key_id).starts_with(&lower))
        })
        .collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(fail(
            con,
            exit_code::FAILURE,
            &format!("no device {:?} (see `devices ls`)", sanitize(which, 64)),
        )),
        _ => Err(fail(
            con,
            exit_code::FAILURE,
            &format!(
                "{:?} names {} devices: give the fingerprint",
                sanitize(which, 64),
                hits.len()
            ),
        )),
    }
}

fn rotate(
    d: &mut dyn Daemon,
    con: &mut Console<'_>,
    step: RotationStep,
    yes: bool,
    what: &str,
) -> u8 {
    if let RotationStep::Switch { force: true } = step {
        // Ask with the facts in front of the user.
        if let Ok(s) = d.rotate_daemon_key(RotationStep::Status) {
            print_rotation(con, &s);
        }
        let q = "Switch now? Devices that did not acknowledge the new key are cut off and \
                 must pair again. [y/N] ";
        if !common::confirm(con, yes, q) {
            return fail(
                con,
                exit_code::FAILURE,
                "not switched (confirm on a terminal, or give -y)",
            );
        }
    }
    let r = match d.rotate_daemon_key(step) {
        Ok(r) => r,
        Err(e) => return req_fail(con, &format!("{what} key rotation"), e),
    };
    print_rotation(con, &r);
    match step {
        RotationStep::Begin => {
            let _ = writeln!(
                con.out,
                "Paired devices acknowledge the next key as they connect. Switch with \
                 `{} devices rotate-daemon-key --switch` once all did (or after 30 days).",
                hermitty_brand::BINARY_NAME
            );
        }
        RotationStep::Switch { .. } => {
            let _ = writeln!(con.out, "switched: this host presents the new key");
        }
        RotationStep::Status => {}
    }
    exit_code::SUCCESS
}

fn print_rotation(con: &mut Console<'_>, r: &DaemonKeyRotation) {
    let now = con.now_ms;
    let out = &mut *con.out;
    let _ = writeln!(out, "current key: {}", fingerprint(&r.current_key_id));
    match r.next_key_id {
        Some(n) => {
            let when = r
                .announced_ms
                .map_or_else(String::new, |t| format!(", announced {}", ago(now, t)));
            let _ = writeln!(out, "next key: {}{when}", fingerprint(&n));
            let _ = writeln!(
                out,
                "acknowledged by {} of {} devices; {}",
                r.acked,
                r.devices,
                if r.due {
                    "the switch is due"
                } else {
                    "the switch is not due yet"
                }
            );
        }
        None => {
            let _ = writeln!(out, "no rotation in progress");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use hermitty_session_proto::msg::{ErrorCode, Platform};

    use super::super::pair::common::testing::{
        DaemonConnect, Fake, FakeConnect, Io, test_daemon, words,
    };
    use super::*;

    fn dev(name: &str, id: u8, role: DeviceRole) -> DeviceInfo {
        DeviceInfo {
            key_id: [id; 16],
            name: name.into(),
            platform: Platform::Android,
            role,
            added_by: "local".into(),
            added_ms: 1_000_000_000 - 3_600_000,
            expires_ms: None,
            last_seen_ms: Some(1_000_000_000 - 30_000),
            push: true,
            this_device: false,
        }
    }

    fn fake() -> Fake {
        Fake {
            devices: vec![
                dev("phone", 0xab, DeviceRole::ReadWrite),
                dev("tablet", 0xcd, DeviceRole::ReadOnly),
                dev("twin", 0x11, DeviceRole::ReadOnly),
                dev("twin", 0x12, DeviceRole::ReadOnly),
            ],
            rotation: Some(DaemonKeyRotation {
                current_key_id: [1; 16],
                next_key_id: Some([2; 16]),
                announced_ms: Some(1_000_000_000 - 60_000),
                acked: 1,
                devices: 4,
                due: false,
            }),
            ..Fake::default()
        }
    }

    #[test]
    fn parses() {
        assert_eq!(parse(&words(&[])).unwrap(), (Op::Ls, None));
        assert_eq!(
            parse(&words(&["-H", "box"])).unwrap(),
            (Op::Ls, Some("box".into()))
        );
        assert_eq!(
            parse(&words(&["role", "phone", "admin"])).unwrap().0,
            Op::Role {
                device: "phone".into(),
                role: DeviceRole::Admin
            }
        );
        assert_eq!(
            parse(&words(&["rotate-daemon-key", "--switch", "--force", "-y"]))
                .unwrap()
                .0,
            Op::RotateDaemonKey {
                step: RotationStep::Switch { force: true },
                yes: true
            }
        );
        assert_eq!(
            parse(&words(&["rotate-daemon-key"])).unwrap().0,
            Op::RotateDaemonKey {
                step: RotationStep::Begin,
                yes: false
            }
        );
        for bad in [
            &["role", "phone"][..],
            &["role", "phone", "god"],
            &["rotate-daemon-key", "--force"],
            &["rotate-daemon-key", "--status", "--switch"],
            &["revoke"],
            &["ls", "--force"],
            &["frobnicate"],
        ] {
            assert!(parse(&words(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ls_lists_the_registry() {
        let c = FakeConnect::new(fake());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Ls, Some("box"), &c, con)), 0);
        let out = io.out();
        assert!(out.contains("phone"), "{out}");
        assert!(out.contains("read-write") && out.contains("android"));
        assert!(out.contains(&fingerprint(&[0xab; 16])));
        assert!(out.contains("last seen 30 s ago"));
        assert!(out.contains("push on"));
    }

    #[test]
    fn devices_are_found_by_name_fingerprint_or_hex() {
        for which in [
            "phone".to_string(),
            fingerprint(&[0xab; 16]),
            "abababab".into(),
            "ABABABABABABABABABABABABABABABAB".into(),
        ] {
            let f = fake();
            let c = FakeConnect::new(f.clone());
            let mut io = Io::new("");
            let op = Op::Rename {
                device: which.clone(),
                name: "mine".into(),
            };
            assert_eq!(io.run(|con| run(&op, None, &c, con)), 0, "{which}");
            assert_eq!(
                f.log.borrow().last().unwrap(),
                &format!("device_set {} Some(\"mine\") None", hex(&[0xab; 16]))
            );
        }
        // Ambiguous, unknown, a prefix too short: nothing changed.
        for which in ["twin", "nobody", "abab"] {
            let f = fake();
            let c = FakeConnect::new(f.clone());
            let mut io = Io::new("");
            let op = Op::Role {
                device: which.into(),
                role: DeviceRole::Admin,
            };
            assert_eq!(io.run(|con| run(&op, None, &c, con)), 1, "{which}");
            assert!(
                !f.log.borrow().iter().any(|l| l.starts_with("device_set")),
                "{which}"
            );
        }
    }

    #[test]
    fn revoke_asks_naming_the_device() {
        let op = Op::Revoke {
            device: "tablet".into(),
            yes: false,
        };
        // No terminal, no -y: refused, nothing sent.
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 1);
        assert!(!f.log.borrow().iter().any(|l| l.starts_with("revoke")));
        // Asked on a terminal, naming it.
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        io.interactive = true;
        io.answers = VecDeque::from([true]);
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0);
        assert!(io.asked[0].contains("tablet"));
        assert!(io.asked[0].contains(&fingerprint(&[0xcd; 16])));
        assert_eq!(
            f.log.borrow().last().unwrap(),
            &format!("revoke {}", hex(&[0xcd; 16]))
        );
        // -y.
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        let op = Op::Revoke {
            device: "tablet".into(),
            yes: true,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0);
    }

    #[test]
    fn rotate_daemon_key_steps() {
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        let op = Op::RotateDaemonKey {
            step: RotationStep::Begin,
            yes: false,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0);
        assert!(io.out().contains("acknowledged by 1 of 4 devices"));
        assert!(io.out().contains(&fingerprint(&[2; 16])));
        assert_eq!(f.log.borrow().as_slice(), ["rotate Begin"]);

        // A forced switch needs a confirmation.
        let op = Op::RotateDaemonKey {
            step: RotationStep::Switch { force: true },
            yes: false,
        };
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 1);
        assert_eq!(f.log.borrow().as_slice(), ["rotate Status"]);
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        io.interactive = true;
        io.answers = VecDeque::from([true]);
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0);
        assert_eq!(
            f.log.borrow().as_slice(),
            ["rotate Status", "rotate Switch { force: true }"]
        );

        // The daemon's refusal (a switch not due) exits 1 with its reason.
        let f = Fake {
            refuse: Some((ErrorCode::Invalid, "not every device acknowledged".into())),
            ..fake()
        };
        let c = FakeConnect::new(f);
        let mut io = Io::new("");
        let op = Op::RotateDaemonKey {
            step: RotationStep::Switch { force: false },
            yes: false,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 1);
        assert!(io.err().contains("not every device acknowledged"));
    }

    #[test]
    fn rotate_route_asks_first() {
        assert_eq!(
            parse(&words(&["rotate-route", "-y"])).unwrap().0,
            Op::RotateRoute { yes: true }
        );
        let f = fake();
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| run(&Op::RotateRoute { yes: false }, None, &c, con)),
            1
        );
        assert!(!f.log.borrow().iter().any(|l| l == "rotate_route"));
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| run(&Op::RotateRoute { yes: true }, None, &c, con)),
            0,
            "{}",
            io.err()
        );
        assert_eq!(f.log.borrow().last().unwrap(), "rotate_route");
    }

    #[test]
    fn rotate_key_lists_each_host_and_finishes_on_request() {
        use hermitty_session_proto::msg::OwnKeyOutcome as O;
        assert_eq!(
            parse(&words(&["rotate-key"])).unwrap(),
            (
                Op::RotateKey {
                    finish: false,
                    yes: false
                },
                None
            )
        );
        assert!(parse(&words(&["rotate-key", "-H", "box"])).is_err());
        assert!(parse(&words(&["rotate-key", "--switch"])).is_err());
        let f = Fake {
            own_key: Some(hermitty_session_client::OwnKeyRotation {
                current_key_id: [1; 16],
                next_key_id: Some([2; 16]),
                results: vec![
                    ([3; 16], "build".into(), O::Rotated),
                    (
                        [4; 16],
                        "laptop".into(),
                        O::Unreachable {
                            reason: "no route".into(),
                        },
                    ),
                ],
                finished: false,
            }),
            ..fake()
        };
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        let op = Op::RotateKey {
            finish: false,
            yes: false,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 1);
        let out = io.out();
        assert!(
            out.contains("build (") && out.contains("moved to the new key"),
            "{out}"
        );
        assert!(
            out.contains("laptop (") && out.contains("not reached (no route)"),
            "{out}"
        );
        assert!(out.contains("1 host is still on the old key"), "{out}");
        // --finish asks first.
        let mut io = Io::new("");
        let op = Op::RotateKey {
            finish: true,
            yes: false,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 1);
        assert!(!f.log.borrow().iter().any(|l| l == "rotate_own_key true"));
        let op = Op::RotateKey {
            finish: true,
            yes: true,
        };
        let mut io = Io::new("");
        io.run(|con| run(&op, None, &c, con));
        assert!(f.log.borrow().iter().any(|l| l == "rotate_own_key true"));
    }

    #[test]
    fn against_a_real_daemon() {
        let Some(td) = test_daemon(true) else {
            return;
        };
        let c = DaemonConnect(td.endpoint());
        // An empty registry.
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Ls, None, &c, con)), 0, "{}", io.err());
        assert!(io.out().contains("no paired devices"));
        // `rotate-route` (J3): the request reaches the broker link, which is
        // off in the test daemon, so it is refused with the reason.
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| run(&Op::RotateRoute { yes: true }, None, &c, con)),
            1
        );
        assert!(io.err().contains("broker link is off"), "{}", io.err());
        // Register this device over the bootstrap, then manage it.
        let dir = hermitty_sessiond::testing::private_root().expect("dir");
        let path = dir.join("device").join("install-id");
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| super::super::pair::remote_add(&c, con, "self", Some("desk"), &path)),
            0,
            "{}",
            io.err()
        );
        let mut io = Io::new("");
        let op = Op::Role {
            device: "desk".into(),
            role: DeviceRole::ReadOnly,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0, "{}", io.err());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Ls, None, &c, con)), 0);
        assert!(io.out().contains("desk") && io.out().contains("read-only"));
        // Rotation: status, begin, a refused early switch.
        let mut io = Io::new("");
        let op = Op::RotateDaemonKey {
            step: RotationStep::Status,
            yes: false,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0, "{}", io.err());
        assert!(io.out().contains("no rotation in progress"), "{}", io.out());
        let mut io = Io::new("");
        let op = Op::RotateDaemonKey {
            step: RotationStep::Begin,
            yes: false,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0, "{}", io.err());
        assert!(io.out().contains("next key"), "{}", io.out());
        let mut io = Io::new("");
        let op = Op::RotateDaemonKey {
            step: RotationStep::Switch { force: false },
            yes: false,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 1, "{}", io.out());
        // Revoke.
        let mut io = Io::new("");
        let op = Op::Revoke {
            device: "desk".into(),
            yes: true,
        };
        assert_eq!(io.run(|con| run(&op, None, &c, con)), 0, "{}", io.err());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run(&Op::Ls, None, &c, con)), 0);
        assert!(io.out().contains("no paired devices"));
        let _ = td.stop();
        let _ = std::fs::remove_dir_all(dir);
    }
}
