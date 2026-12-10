//! `ctl pair [-H HOST] [--role ro|rw|admin] [--broker] [--ttl S]`,
//! `ctl pair accept [--address ADDR] [--fingerprint FP] [--name NAME]
//! [--file F]` and `ctl remote add ALIAS [--name NAME]`
//! (supporter-services spec 16, 7.1, 7.4, 7.6, 7.8, 7.9). Owner: WP-CLI6.
//!
//! - `pair`: an invitation from HOST's daemon (default: the local one),
//!   shown as a QR code in the terminal (half blocks, 7.8; only when the
//!   URI fits a QR code, 7.2), as the pairing URI to paste, as the short
//!   code with the daemon's addresses (7.6), and with the daemon key's
//!   fingerprint for the other side to compare. The invitation's secret is
//!   shown on this terminal only, never logged. It then waits for the
//!   daemon's `device.paired` event (15), says which device paired and
//!   exits; `--no-wait` exits at once.
//! - `pair accept`: pairs this desktop with another daemon through its
//!   **local** daemon (`PairVia`, 7.9): the URI, or with `--address` the
//!   short code, is read from standard input (or `--file`), never from an
//!   argument (threat model G1 I, checklist item 5). The short form first
//!   shows the key the daemon at that address presents; nothing is sent to
//!   that daemon until the user confirmed that its fingerprint is the one
//!   `pair` shows there (on the terminal, or with `--fingerprint`; checklist
//!   item 34).
//! - `remote add ALIAS`: the SSH bootstrap (7.4): ALIAS's daemon registers
//!   this desktop's device key as admin, signed by the local daemon
//!   (`DeviceProof`), over the SSH bridge.
//!
//! [`common`] holds what every Phase 6 command shares: the connection with
//! the Phase 6 features, the typed requests of the session-client crate
//! behind a trait (so tests script them), secrets read from standard input
//! or a file without echo, and the error and exit-status mapping (spec
//! 8.4; a refusal from a daemon or a service exits 1 with its sanitised
//! reason, spec 16).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crabitty_core::launch::exit_code;
use crabitty_session_client::{
    EnrollArgs, InviteParams, PairTarget, PairedVia, SecretText, fingerprint,
};
use crabitty_session_proto::msg::{DeviceRole, IdentityWhich, InviteVia, ProofPurpose};
use crabitty_session_proto::text::sanitize;

use self::common::{Args, Connect, Wiped, fail, req_fail, role_name};
use super::run::Console;

/// `pair`'s usage.
pub(super) fn usage() -> String {
    format!(
        "usage: {0} pair [-H HOST] [--join] [--role ro|rw|admin] [--broker] [--ttl SECONDS] [--no-wait]\n       \
         {0} pair accept [--address ADDR] [--fingerprint SHA256:…] [--name NAME] [--file FILE]\n       \
         (the pairing URI or short code is read from standard input or FILE, never an argument)",
        crabitty_brand::BINARY_NAME
    )
}

pub(super) fn remote_usage() -> String {
    format!(
        "usage: {} remote add ALIAS [--name NAME]",
        crabitty_brand::BINARY_NAME
    )
}

/// A `pair` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    /// Show an invitation.
    Show {
        host: Option<String>,
        role: DeviceRole,
        broker: bool,
        ttl_s: u32,
        /// With this device's sync key for the new device (7.5, 11.3).
        join: bool,
        /// Wait for the device to pair (`device.paired`, 15).
        wait: bool,
    },
    /// Pair this device with the daemon a URI or short code names.
    Accept {
        address: Option<String>,
        fingerprint: Option<String>,
        name: Option<String>,
        file: Option<PathBuf>,
    },
}

/// Parses the words after `pair`.
pub(crate) fn parse(args: &[OsString]) -> Result<Op, String> {
    let mut w = Args::new(args)?;
    if w.peek() == Some("accept") {
        w.next();
        let (mut address, mut fp, mut name, mut file) = (None, None, None, None);
        while let Some(a) = w.next() {
            match a.as_str() {
                "--address" => {
                    let v = w.value("--address")?;
                    if v.is_empty() || v.len() > 255 || v.contains(char::is_whitespace) {
                        return Err(format!("--address {v:?}: ip:port or [ipv6]:port"));
                    }
                    address = Some(v);
                }
                "--fingerprint" => fp = Some(w.value("--fingerprint")?),
                "--name" => name = Some(common::check_name(&w.value("--name")?)?),
                "--file" => file = Some(PathBuf::from(w.value("--file")?)),
                o => return Err(common::unexpected(o)),
            }
        }
        if fp.is_some() && address.is_none() {
            return Err("--fingerprint goes with --address (the short code)".into());
        }
        return Ok(Op::Accept {
            address,
            fingerprint: fp,
            name,
            file,
        });
    }
    let (mut host, mut role, mut broker, mut ttl_s) = (None, DeviceRole::ReadWrite, false, 120);
    let mut join = false;
    let mut wait = true;
    while let Some(a) = w.next() {
        match a.as_str() {
            "-H" => host = Some(w.host()?),
            "--role" => {
                let r = w.value("--role")?;
                role = common::parse_role(&r)
                    .ok_or_else(|| format!("--role {r:?}: ro, rw or admin"))?;
            }
            "--broker" => broker = true,
            // 7.5, 11.3 (J3): the local daemon wraps its own sync key; a
            // remote host's invitation cannot carry it yet (no request
            // hands the local key's wrap to another daemon).
            "--join" => join = true,
            "--no-wait" => wait = false,
            "--ttl" => {
                let v = w.value("--ttl")?;
                ttl_s = v
                    .parse::<u32>()
                    .ok()
                    .filter(|s| crabitty_session_client::phase6::INVITE_TTL_S.contains(s))
                    .ok_or_else(|| format!("--ttl {v:?}: 30 to 600 seconds"))?;
            }
            o => return Err(common::unexpected(o)),
        }
    }
    Ok(Op::Show {
        host,
        role,
        broker,
        ttl_s,
        join,
        wait,
    })
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let op = match parse(args) {
        Ok(op) => op,
        Err(e) => return common::usage_error(&e, &usage()),
    };
    common::with_console(|con| run(&op, &common::Live, con))
}

/// `ctl remote …` (dispatched from `ctl/mod.rs`; see the integration note
/// in the package report).
pub(crate) fn remote_main(args: &[OsString]) -> ExitCode {
    let (alias, name) = match parse_remote(args) {
        Ok(v) => v,
        Err(e) => return common::usage_error(&e, &remote_usage()),
    };
    let Some(path) = common::device_install_id_path() else {
        eprintln!(
            "{}: no state directory: cannot find this device's install id",
            crabitty_brand::BINARY_NAME
        );
        return ExitCode::from(exit_code::FAILURE);
    };
    common::with_console(|con| remote_add(&common::Live, con, &alias, name.as_deref(), &path))
}

/// Parses the words after `remote`: `add ALIAS [--name NAME]`.
pub(crate) fn parse_remote(args: &[OsString]) -> Result<(String, Option<String>), String> {
    let mut w = Args::new(args)?;
    match w.next().as_deref() {
        Some("add") => {}
        _ => return Err("remote: the subcommand is `add`".into()),
    }
    let (mut alias, mut name) = (None, None);
    while let Some(a) = w.next() {
        match a.as_str() {
            "--name" => name = Some(common::check_name(&w.value("--name")?)?),
            o if !o.starts_with('-') && alias.is_none() => {
                crabitty_session_transport::validate_alias(o)
                    .map_err(|e| format!("{o:?}: {e:?}"))?;
                alias = Some(o.to_owned());
            }
            o => return Err(common::unexpected(o)),
        }
    }
    let alias = alias.ok_or("remote add needs an ALIAS")?;
    Ok((alias, name))
}

/// Runs a `pair` command; returns the exit status (spec 8.4).
pub(crate) fn run(op: &Op, c: &dyn Connect, con: &mut Console<'_>) -> u8 {
    match op {
        Op::Show {
            host,
            role,
            broker,
            ttl_s,
            join,
            wait,
        } => show(
            c,
            con,
            host.as_deref(),
            Offer {
                role: *role,
                broker: *broker,
                ttl_s: *ttl_s,
                join: *join,
            },
            *wait,
        ),
        Op::Accept {
            address,
            fingerprint,
            name,
            file,
        } => accept(
            c,
            con,
            address.as_deref(),
            fingerprint.as_deref(),
            name.as_deref(),
            file.as_deref(),
        ),
    }
}

/// `pair -H HOST --join` (7.5, 11.3): a join wrap of this desktop's sync
/// key bound to the host's invitation, made by the local session
/// daemon, deposited with the host; the link gains `&j=`.
fn join_remote(
    c: &dyn Connect,
    remote: &mut dyn common::Daemon,
    inv: &crabitty_session_client::Invitation,
) -> Result<String, String> {
    let mut local = c
        .connect(None, false)
        .map_err(|e| format!("this machine's session daemon: {e}"))?;
    let m = local
        .join_mint(inv.inv_id)
        .map_err(|e| format!("the sync key could not be wrapped here: {e}"))?;
    remote
        .join_deposit(inv.inv_id, m.wrap.expose())
        .map_err(|e| format!("the host did not take the sync key's wrap: {e}"))?;
    let mut u = crabitty_pairing::PairUri::parse(inv.uri.expose())
        .map_err(|_| "the host's pairing link does not parse".to_owned())?;
    u.join = Some(crabitty_pairing::Secret::new(m.secret.expose()));
    Ok(u.to_string())
}

/// What an invitation offers.
#[derive(Clone, Copy, Debug)]
struct Offer {
    role: DeviceRole,
    broker: bool,
    ttl_s: u32,
    join: bool,
}

/// The event `pair` waits for (supporter-services 15).
const PAIRED_EVENT: &str = "device.paired";

/// A `device.paired` event's device: name, platform and role, sanitised
/// (the name is untrusted, 15). `None` for any other JSON.
pub(crate) fn paired_device(json: &str) -> Option<(String, String, String)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if v.get("type")?.as_str()? != PAIRED_EVENT {
        return None;
    }
    let data = v.get("data")?;
    let field = |k: &str| {
        data.get(k)
            .and_then(serde_json::Value::as_str)
            .map(|s| sanitize(s, crabitty_session_proto::text::NAME_MAX))
            .unwrap_or_default()
    };
    Some((field("name"), field("platform"), field("role")))
}

fn show(
    c: &dyn Connect,
    con: &mut Console<'_>,
    host: Option<&str>,
    offer: Offer,
    wait: bool,
) -> u8 {
    let Offer {
        role,
        broker,
        ttl_s,
        join,
    } = offer;
    let what = common::daemon_word(host);
    let mut d = match c.connect(host, host.is_none()) {
        Ok(d) => d,
        Err(e) => return common::client_fail(con, &what, &e),
    };
    // Subscribed before the invitation exists, so the device cannot pair
    // before the event can be seen (15).
    let watching = if wait {
        Some(d.watch_events(vec![PAIRED_EVENT.to_owned()]))
    } else {
        None
    };
    // The key the other side compares (7.6): `DaemonInfo`, not the hello
    // (read at start only, 13.4).
    let key = match d.daemon_info() {
        Ok(i) => i.daemon_key_id,
        Err(e) => return req_fail(con, &what, e),
    };
    // Another host's invitation cannot carry this desktop's sync key by
    // itself: the key is wrapped here (`JoinMint` to this machine's
    // session daemon) and the wrap deposited with the host
    // (`JoinDeposit`); `j` goes only into the link (7.5, 11.3).
    let remote_join = join && host.is_some();
    let mut inv = match d.invite(InviteParams {
        role,
        ttl_s,
        via: InviteVia { tls: true, broker },
        join: join && !remote_join,
    }) {
        Ok(i) => i,
        Err(e) => return req_fail(con, "the invitation", e),
    };
    if remote_join {
        match join_remote(c, &mut *d, &inv) {
            Ok(u) => inv.uri.0 = u,
            Err(m) => {
                let _ = d.invite_cancel(inv.inv_id);
                return fail(con, exit_code::FAILURE, &m);
            }
        }
    }
    let uri = Wiped(std::mem::take(&mut inv.uri.0));
    let mut prefix = [0u8; 4];
    prefix.copy_from_slice(&inv.inv_id[..4]);
    let mut secret16 = [0u8; 16];
    secret16.copy_from_slice(&inv.secret.0[..16]);
    let code = Wiped(crabitty_pairing::short_code_encode(prefix, &secret16));
    secret16.fill(0);
    inv.secret.0.fill(0);
    let mut route = inv.broker.take();
    let out = &mut *con.out;
    if uri.0.len() <= crabitty_qr::MAX_BYTES {
        match crabitty_qr::encode(uri.0.as_bytes()) {
            Ok(m) => {
                let mut qr = Wiped(crabitty_qr::render_half_blocks(&m, 4));
                let _ = write!(out, "{}", qr.0);
                qr.0.clear();
            }
            Err(e) => {
                let _ = writeln!(out, "(no QR code: {e})");
            }
        }
    } else {
        let _ = writeln!(
            out,
            "(the URI is too long for a QR code: paste it, or type the short code)"
        );
    }
    let _ = writeln!(
        out,
        "Pairing URI (carries the secret; paste it only into the device to pair):"
    );
    let _ = writeln!(out, "{}", uri.0);
    if inv.endpoints.is_empty() {
        let _ = writeln!(out, "Short code: {} (no direct address offered)", code.0);
    } else {
        let addrs: Vec<String> = inv.endpoints.iter().map(|e| sanitize(e, 255)).collect();
        let _ = writeln!(out, "Short code: {}", code.0);
        let _ = writeln!(out, "  with the address: {}", addrs.join(" or "));
    }
    match key {
        Some(k) => {
            let _ = writeln!(out, "Host key fingerprint: {}", fingerprint(&k));
        }
        None => {
            let _ = writeln!(
                out,
                "Host key fingerprint: unknown (the host has no key yet)"
            );
        }
    }
    if let Some(r) = route.as_mut() {
        let _ = writeln!(out, "Tunnel service route: {}", sanitize(&r.url, 2048));
        r.ticket.0.fill(0);
    }
    let _ = writeln!(
        out,
        "Offers the role {}; single use; expires in {} s.",
        role_name(role),
        ttl_s
    );
    if inv.endpoints.is_empty() && route.is_none() {
        let _ = writeln!(
            out,
            "Warning: the invitation names no address. Turn on the listener \
             ([sessiond.listen]) or the tunnel service (--broker with [broker] enabled)."
        );
    }
    let _ = out.flush();
    match watching {
        None => exit_code::SUCCESS,
        Some(Err(e)) => {
            let _ = writeln!(
                con.err,
                "{}: not waiting for the device to pair: {}",
                crabitty_brand::BINARY_NAME,
                super::port::message_for(&e)
            );
            exit_code::SUCCESS
        }
        Some(Ok(())) => wait_paired(&mut *d, con, ttl_s),
    }
}

/// Waits for `device.paired` until the invitation expires (15).
fn wait_paired(d: &mut dyn common::Daemon, con: &mut Console<'_>, ttl_s: u32) -> u8 {
    let _ = writeln!(
        con.err,
        "Waiting for the device to pair (Ctrl-C stops waiting; the invitation stays valid until it expires)..."
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(u64::from(ttl_s));
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match d.next_event(left) {
            Ok(Some(json)) => {
                if let Some((name, platform, role)) = paired_device(&json) {
                    let _ = writeln!(
                        con.out,
                        "{} ({}) paired as {}",
                        if name.is_empty() { "a device" } else { &name },
                        if platform.is_empty() {
                            "unknown platform"
                        } else {
                            &platform
                        },
                        if role.is_empty() {
                            "unknown role"
                        } else {
                            &role
                        },
                    );
                    return exit_code::SUCCESS;
                }
            }
            Ok(None) => {
                return fail(
                    con,
                    exit_code::FAILURE,
                    "the invitation expired; no device paired",
                );
            }
            Err(e) => return common::client_fail(con, "waiting for the device", &e),
        }
    }
}

fn accept(
    c: &dyn Connect,
    con: &mut Console<'_>,
    address: Option<&str>,
    expect_fp: Option<&str>,
    name: Option<&str>,
    file: Option<&Path>,
) -> u8 {
    let prompt = if address.is_some() {
        "Short code (not shown): "
    } else {
        "Pairing URI (not shown): "
    };
    let secret = match common::read_secret(con, file, prompt, 1024) {
        Ok(s) => s,
        Err(m) => return fail(con, exit_code::USAGE, &m),
    };
    let name = name.map_or_else(common::host_name, str::to_owned);
    let name = if name.is_empty() {
        crabitty_brand::PRODUCT_NAME.to_owned()
    } else {
        name
    };
    let platform = common::platform();
    let target = match address {
        None => {
            let scheme = format!("{}:", crabitty_brand::PAIR_URI_SCHEME);
            if !secret.0.starts_with(&scheme) {
                return fail(
                    con,
                    exit_code::USAGE,
                    "that is not a pairing URI (for a short code, give --address ADDR)",
                );
            }
            Target::new(PairTarget::Uri(SecretText(secret.0.clone())))
        }
        Some(addr) => Target::new(PairTarget::ShortCode {
            endpoint: addr.to_owned(),
            code: SecretText(secret.0.clone()),
        }),
    };
    drop(secret);
    let mut d = match c.connect(None, true) {
        Ok(d) => d,
        Err(e) => {
            return common::client_fail(con, "this computer's session daemon", &e);
        }
    };
    let first = match d.pair_via(&target.0, &name, platform, None) {
        Ok(p) => p,
        Err(e) => return req_fail(con, "pairing", e),
    };
    let paired = match (first, address) {
        (p @ PairedVia::Paired { .. }, None) => p,
        (PairedVia::Check { daemon_key_id }, Some(addr)) => {
            let fp = fingerprint(&daemon_key_id);
            let same = match expect_fp {
                Some(e) => e.trim() == fp,
                None if con.interactive => {
                    let _ = writeln!(
                        con.err,
                        "The host at {} presents the key\n  {fp}\nCompare it with the \
                         fingerprint `{} pair` shows on that host.",
                        sanitize(addr, 255),
                        crabitty_brand::BINARY_NAME
                    );
                    (con.ask)("Is it the same? [y/N] ")
                }
                None => {
                    return fail(
                        con,
                        exit_code::FAILURE,
                        &format!(
                            "the host presents the key {fp}; cannot ask to compare it \
                             without a terminal: give --fingerprint (nothing was sent)"
                        ),
                    );
                }
            };
            if !same {
                return fail(
                    con,
                    exit_code::FAILURE,
                    &format!("not paired: the fingerprints differ ({fp}); nothing was sent"),
                );
            }
            match d.pair_via(&target.0, &name, platform, Some(daemon_key_id)) {
                Ok(p @ PairedVia::Paired { .. }) => p,
                Ok(PairedVia::Check { .. }) => {
                    return fail(con, exit_code::FAILURE, "pairing: unexpected reply");
                }
                Err(e) => return req_fail(con, "pairing", e),
            }
        }
        _ => return fail(con, exit_code::FAILURE, "pairing: unexpected reply"),
    };
    drop(target);
    if let PairedVia::Paired {
        daemon_key_id,
        daemon_name,
        role,
    } = paired
    {
        let _ = writeln!(
            con.out,
            "paired with {} ({}) as {}",
            sanitize(&daemon_name, 255),
            fingerprint(&daemon_key_id),
            role_name(role)
        );
    }
    exit_code::SUCCESS
}

/// A pairing target whose secret text is cleared when dropped.
struct Target(PairTarget);

impl Target {
    fn new(t: PairTarget) -> Self {
        Self(t)
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        let s = match &mut self.0 {
            PairTarget::Uri(u) => &mut u.0,
            PairTarget::ShortCode { code, .. } => &mut code.0,
        };
        drop(Wiped(std::mem::take(s)));
    }
}

/// `remote add ALIAS` (7.4).
pub(crate) fn remote_add(
    c: &dyn Connect,
    con: &mut Console<'_>,
    alias: &str,
    name: Option<&str>,
    install_id_path: &Path,
) -> u8 {
    let what = common::daemon_word(Some(alias));
    let mut remote = match c.connect(Some(alias), false) {
        Ok(d) => d,
        Err(e) => return common::client_fail(con, &what, &e),
    };
    let mut local = match c.connect(None, true) {
        Ok(d) => d,
        Err(e) => {
            return common::client_fail(con, "this computer's session daemon", &e);
        }
    };
    let daemon = match remote.identity(IdentityWhich::Daemon) {
        Ok(k) => k,
        Err(e) => return req_fail(con, &format!("{what} key"), e),
    };
    let install_id = match common::install_id(install_id_path) {
        Ok(i) => i,
        Err(e) => {
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "this device's install id ({}): {e}",
                    install_id_path.display()
                ),
            );
        }
    };
    let nonce = match remote.enroll_nonce() {
        Ok(n) => n,
        Err(e) => return req_fail(con, &what, e),
    };
    let proof = match local.device_proof(ProofPurpose::EnrollSsh {
        nonce,
        daemon_key_id: daemon.key_id,
    }) {
        Ok(p) => p,
        Err(e) => return req_fail(con, "this device's key", e),
    };
    let name = name.map_or_else(common::host_name, str::to_owned);
    let name = if name.is_empty() {
        crabitty_brand::PRODUCT_NAME.to_owned()
    } else {
        name
    };
    let paired = match remote.enroll_over_ssh(&EnrollArgs {
        public: proof.device_key,
        name,
        platform: common::platform(),
        install_id,
        sig: proof.sig,
    }) {
        Ok(p) => p,
        Err(e) => return req_fail(con, "enrolment", e),
    };
    let _ = writeln!(
        con.out,
        "{} ({}) registered this device as {}",
        sanitize(alias, 255),
        fingerprint(&daemon.key_id),
        role_name(paired.role)
    );
    // The pin in the known-daemons file (7.4, 17; J3), through the
    // dialler's writer. The enrolment stands if this fails.
    if let Some(dir) = install_id_path.parent()
        && let Err(e) = record_known(dir, &daemon.public, &paired)
    {
        let _ = writeln!(
            con.err,
            "{}: the paired-hosts file was not updated: {e}",
            crabitty_brand::BINARY_NAME
        );
    }
    exit_code::SUCCESS
}

/// Adds the daemon enrolled over SSH to `<device_dir>/daemons.json` (no
/// endpoint: it is reached by its SSH alias until the user adds one).
fn record_known(
    device_dir: &Path,
    public: &[u8; 65],
    p: &crabitty_session_client::Paired,
) -> Result<(), String> {
    let key = crabitty_crypto::PublicKey::from_sec1(public)
        .map_err(|_| "the host key is not a P-256 point".to_owned())?;
    let store = crabitty_sessiond::dial::KnownStore::new(device_dir.to_path_buf());
    let entry = crabitty_pairing::KnownDaemon {
        key,
        next_key: None,
        name: sanitize(&p.daemon_name, crabitty_session_proto::text::HOST_LABEL_MAX),
        endpoints: Vec::new(),
        broker: None,
        role: p.role,
        notify_epoch: p.notify_epoch,
        key_changed: None,
        device_key: None,
    };
    match store.add(entry) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("this host is already known with another key".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// What the Phase 6 commands share.
pub(crate) mod common {
    use std::ffi::OsString;
    use std::io::{BufRead as _, IsTerminal as _, Read, Write as _};
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::time::Duration;

    use crabitty_core::launch::exit_code;
    use crabitty_session_client::{
        BrokerLinkStatus, ClientError, Connection, DaemonInfo, DaemonKeyRotation, DeviceChange,
        DeviceProofReply, EnrollArgs, Feature, GrantNeeds, HelloOptions, IdentityKey, Invitation,
        InviteParams, JoinMaterial, OwnKeyRotation, PairTarget, Paired, PairedVia, RequestError,
        SecretText, ServiceStatus,
    };
    use crabitty_session_proto::features;
    use crabitty_session_proto::msg::{
        ClientKind, DeviceInfo, DeviceRole, IdentityWhich, Platform, ProofPurpose, RotationStep,
        ServiceKind, SyncStatusInfo,
    };
    use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};
    use crabitty_session_transport::{Autostart, Endpoint, SshTarget, TransportError};

    use super::super::port;
    use super::super::run::Console;

    /// The features a Phase 6 command offers: compression, the three
    /// Phase 6 bits (6.4), events (`pair` waits for `device.paired`, 15)
    /// and sharing (`access` reads the state of the shared socket, with
    /// each account named by the system's own identifier where the daemon
    /// can, and which list it applied). A wrapper refuses, sending nothing,
    /// a request whose bit the daemon did not grant.
    pub(crate) const FEATURES: u64 = features::ZSTD
        | features::DEVICES
        | features::SERVICES
        | features::SYNC
        | features::EVENTS
        | features::SHARING
        | features::ACCOUNT_IDS
        | features::SHARE_APPLIED;

    /// Largest secret file read.
    const SECRET_FILE_MAX: u64 = 64 << 10;

    /// The typed Phase 6 requests a command sends (each one is
    /// the session-client crate's wrapper on [`Connection`]); tests
    /// script them.
    pub(crate) trait Daemon {
        fn invite(&mut self, p: InviteParams) -> Result<Invitation, RequestError>;
        fn pair_via(
            &mut self,
            t: &PairTarget,
            name: &str,
            platform: Platform,
            expect: Option<[u8; 16]>,
        ) -> Result<PairedVia, RequestError>;
        fn devices(&mut self) -> Result<Vec<DeviceInfo>, RequestError>;
        fn device_set(&mut self, key_id: [u8; 16], c: DeviceChange) -> Result<(), RequestError>;
        fn revoke(&mut self, key_id: [u8; 16]) -> Result<(), RequestError>;
        fn rotate_daemon_key(&mut self, s: RotationStep)
        -> Result<DaemonKeyRotation, RequestError>;
        fn daemon_info(&mut self) -> Result<DaemonInfo, RequestError>;
        fn identity(&mut self, w: IdentityWhich) -> Result<IdentityKey, RequestError>;
        fn enroll_nonce(&mut self) -> Result<[u8; 32], RequestError>;
        fn enroll_over_ssh(&mut self, a: &EnrollArgs) -> Result<Paired, RequestError>;
        fn device_proof(&mut self, p: ProofPurpose) -> Result<DeviceProofReply, RequestError>;
        fn service_set(&mut self, s: ServiceKind, url: &str) -> Result<(), RequestError>;
        fn service_clear(&mut self, s: ServiceKind) -> Result<(), RequestError>;
        fn service_status(&mut self, s: ServiceKind) -> Result<ServiceStatus, RequestError>;
        fn grant_deposit(&mut self, s: ServiceKind, grant: &str) -> Result<(), RequestError>;
        fn grant_needs(&mut self) -> Result<GrantNeeds, RequestError>;
        fn sync_status(&mut self) -> Result<SyncStatusInfo, RequestError>;
        fn sync_now(&mut self) -> Result<(), RequestError>;
        fn sync_rotate(&mut self) -> Result<(), RequestError>;
        fn sync_recovery(&mut self) -> Result<SecretText, RequestError>;
        fn sync_invite(&mut self) -> Result<SecretText, RequestError>;
        fn sync_join(&mut self, uri: &SecretText) -> Result<(), RequestError>;
        fn rotate_route(&mut self) -> Result<(), RequestError>;
        fn managed_apply(&mut self, doc: &str) -> Result<Vec<String>, RequestError>;
        // After Phase 6.
        fn broker_link_status(&mut self) -> Result<BrokerLinkStatus, RequestError> {
            Err(RequestError::Unsupported(Feature::Services))
        }
        fn rotate_own_key(&mut self, finish: bool) -> Result<OwnKeyRotation, RequestError> {
            let _ = finish;
            Err(RequestError::Unsupported(Feature::Devices))
        }
        fn join_mint(&mut self, inv_id: [u8; 16]) -> Result<JoinMaterial, RequestError> {
            let _ = inv_id;
            Err(RequestError::Unsupported(Feature::Sync))
        }
        fn join_deposit(&mut self, inv_id: [u8; 16], wrap: &[u8]) -> Result<(), RequestError> {
            let _ = (inv_id, wrap);
            Err(RequestError::Unsupported(Feature::Sync))
        }
        fn invite_cancel(&mut self, inv_id: [u8; 16]) -> Result<(), RequestError> {
            let _ = inv_id;
            Ok(())
        }
        /// Subscribes to events, waiting for the answer (15).
        fn watch_events(&mut self, filter: Vec<String>) -> Result<(), ClientError>;
        /// The next event's JSON, or `None` after `timeout`.
        fn next_event(&mut self, timeout: Duration) -> Result<Option<String>, ClientError>;
        /// The state of the shared socket and the other accounts attached
        /// (`SharingStatusRequest`; a daemon without it answers
        /// `Unsupported`).
        fn sharing_status(&mut self) -> Result<ShareState, ClientError> {
            Err(ClientError::Unsupported(
                "the session daemon does not report the state of sharing",
            ))
        }
    }

    /// The shared socket and the accounts attached through it, as the
    /// daemon reports them, and the list it applied last as far as it says.
    pub(crate) type ShareState = (
        crabitty_session_proto::sharing::ShareSocket,
        Vec<crabitty_session_proto::sharing::ShareAccountById>,
        crabitty_session_proto::sharing::ListApplied,
    );

    impl Daemon for Connection {
        fn invite(&mut self, p: InviteParams) -> Result<Invitation, RequestError> {
            Connection::invite(self, p)
        }
        fn pair_via(
            &mut self,
            t: &PairTarget,
            name: &str,
            platform: Platform,
            expect: Option<[u8; 16]>,
        ) -> Result<PairedVia, RequestError> {
            Connection::pair_via(self, t, name, platform, expect)
        }
        fn devices(&mut self) -> Result<Vec<DeviceInfo>, RequestError> {
            Connection::devices(self)
        }
        fn device_set(&mut self, key_id: [u8; 16], c: DeviceChange) -> Result<(), RequestError> {
            Connection::device_set(self, key_id, c)
        }
        fn revoke(&mut self, key_id: [u8; 16]) -> Result<(), RequestError> {
            Connection::revoke(self, key_id)
        }
        fn rotate_daemon_key(
            &mut self,
            s: RotationStep,
        ) -> Result<DaemonKeyRotation, RequestError> {
            Connection::rotate_daemon_key(self, s)
        }
        fn daemon_info(&mut self) -> Result<DaemonInfo, RequestError> {
            Connection::daemon_info(self)
        }
        fn identity(&mut self, w: IdentityWhich) -> Result<IdentityKey, RequestError> {
            Connection::identity(self, w)
        }
        fn enroll_nonce(&mut self) -> Result<[u8; 32], RequestError> {
            Connection::enroll_nonce(self)
        }
        fn enroll_over_ssh(&mut self, a: &EnrollArgs) -> Result<Paired, RequestError> {
            Connection::enroll_over_ssh(self, a)
        }
        fn device_proof(&mut self, p: ProofPurpose) -> Result<DeviceProofReply, RequestError> {
            Connection::device_proof(self, p)
        }
        fn service_set(&mut self, s: ServiceKind, url: &str) -> Result<(), RequestError> {
            Connection::service_set(self, s, url)
        }
        fn service_clear(&mut self, s: ServiceKind) -> Result<(), RequestError> {
            Connection::service_clear(self, s)
        }
        fn service_status(&mut self, s: ServiceKind) -> Result<ServiceStatus, RequestError> {
            Connection::service_status(self, s)
        }
        fn grant_deposit(&mut self, s: ServiceKind, grant: &str) -> Result<(), RequestError> {
            Connection::grant_deposit(self, s, grant)
        }
        fn grant_needs(&mut self) -> Result<GrantNeeds, RequestError> {
            Connection::grant_needs(self)
        }
        fn sync_status(&mut self) -> Result<SyncStatusInfo, RequestError> {
            Connection::sync_status(self)
        }
        fn sync_now(&mut self) -> Result<(), RequestError> {
            Connection::sync_now(self)
        }
        fn sync_rotate(&mut self) -> Result<(), RequestError> {
            Connection::sync_rotate(self)
        }
        fn sync_recovery(&mut self) -> Result<SecretText, RequestError> {
            Connection::sync_recovery(self)
        }
        fn sync_invite(&mut self) -> Result<SecretText, RequestError> {
            Connection::sync_invite(self)
        }
        fn sync_join(&mut self, uri: &SecretText) -> Result<(), RequestError> {
            Connection::sync_join(self, uri)
        }
        fn rotate_route(&mut self) -> Result<(), RequestError> {
            Connection::rotate_route(self)
        }
        fn managed_apply(&mut self, doc: &str) -> Result<Vec<String>, RequestError> {
            Connection::managed_apply(self, doc)
        }
        fn broker_link_status(&mut self) -> Result<BrokerLinkStatus, RequestError> {
            Connection::broker_link_status(self)
        }
        fn rotate_own_key(&mut self, finish: bool) -> Result<OwnKeyRotation, RequestError> {
            Connection::rotate_own_key(self, finish)
        }
        fn join_mint(&mut self, inv_id: [u8; 16]) -> Result<JoinMaterial, RequestError> {
            Connection::join_mint(self, inv_id)
        }
        fn join_deposit(&mut self, inv_id: [u8; 16], wrap: &[u8]) -> Result<(), RequestError> {
            Connection::join_deposit(self, inv_id, wrap)
        }
        fn invite_cancel(&mut self, inv_id: [u8; 16]) -> Result<(), RequestError> {
            Connection::invite_cancel(self, inv_id)
        }
        fn watch_events(&mut self, filter: Vec<String>) -> Result<(), ClientError> {
            Connection::watch_events(self, filter)
        }
        fn next_event(&mut self, timeout: Duration) -> Result<Option<String>, ClientError> {
            Connection::next_event(self, timeout)
        }
        fn sharing_status(&mut self) -> Result<ShareState, ClientError> {
            Connection::sharing_status(self)
        }
    }

    /// Opens connections offering [`FEATURES`].
    pub(crate) trait Connect {
        /// The local daemon (`host: None`; `autostart`: start one that is
        /// not running) or `host`'s over SSH.
        fn connect(
            &self,
            host: Option<&str>,
            autostart: bool,
        ) -> Result<Box<dyn Daemon>, ClientError>;
    }

    /// The hello of a Phase 6 command.
    pub(crate) fn hello() -> HelloOptions {
        HelloOptions {
            client_kind: ClientKind::Ctl,
            features: FEATURES,
            max_frame: 256 * 1024,
            app_version: env!("CARGO_PKG_VERSION").into(),
            resume: false,
        }
    }

    /// The live connector (the local socket, or SSH in batch mode as the
    /// other control commands use it).
    pub(crate) struct Live;

    impl Connect for Live {
        fn connect(
            &self,
            host: Option<&str>,
            autostart: bool,
        ) -> Result<Box<dyn Daemon>, ClientError> {
            let t = match host {
                Some(alias) => {
                    let t = SshTarget {
                        alias: alias.to_owned(),
                        remote_command: remote_command(alias),
                        askpass: None,
                        tool: PathBuf::new(),
                        extra: Vec::new(),
                        connect_timeout: None,
                    };
                    crabitty_session_transport::connect_ssh(&t)
                }
                None => {
                    let e = local_endpoint().map_err(ClientError::Transport)?;
                    let start = if autostart {
                        let exe = std::env::current_exe()
                            .map_err(|e| ClientError::Transport(TransportError::Io(e)))?;
                        Autostart::Spawn {
                            session_binary: exe,
                        }
                    } else {
                        Autostart::Never
                    };
                    crabitty_session_transport::connect_local(&e, start)
                }
            }
            .map_err(ClientError::Transport)?;
            Ok(Box::new(Connection::open(t, hello())?))
        }
    }

    /// `[session.host."<alias>"] remote_command` (as `port.rs` reads it).
    fn remote_command(alias: &str) -> Option<String> {
        let sources = crabitty_config::Sources::platform_default(None);
        let loaded = crabitty_config::load(&sources).ok()?;
        loaded
            .config
            .session
            .host
            .get(alias)?
            .remote_command
            .clone()
    }

    fn local_endpoint() -> Result<Endpoint, TransportError> {
        let dirs = crabitty_config::dirs::AppDirs::from_env().ok_or_else(|| {
            TransportError::Io(std::io::Error::other(
                "no home directory: cannot find the session daemon's endpoint",
            ))
        })?;
        Endpoint::from_env_or(&dirs)
    }

    /// `<state>/device/install-id` (4.1, 17).
    pub(crate) fn device_install_id_path() -> Option<PathBuf> {
        let dirs = crabitty_config::dirs::AppDirs::from_env()?;
        Some(dirs.state.join("device").join("install-id"))
    }

    /// This device's install id: the file at `path`, created at first need
    /// (its directory private, 17).
    pub(crate) fn install_id(path: &Path) -> std::io::Result<[u8; 16]> {
        if let Some(dir) = path.parent()
            && !dir.exists()
        {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                b.mode(0o700);
            }
            b.create(dir)?;
        }
        crabitty_grant::install_id(path)
    }

    /// Runs `f` with the process's console (as `relay.rs` builds it).
    pub(crate) fn with_console(f: impl FnOnce(&mut Console<'_>) -> u8) -> ExitCode {
        let mut out = std::io::stdout().lock();
        let mut err = std::io::stderr();
        let mut input = std::io::stdin();
        let interactive = input.is_terminal();
        let mut ask = |q: &str| -> bool {
            let mut e = std::io::stderr();
            let _ = write!(e, "{q}");
            let _ = e.flush();
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line).is_err() {
                return false;
            }
            matches!(line.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
        };
        let mut con = Console {
            out: &mut out,
            err: &mut err,
            interactive,
            ask: &mut ask,
            stdin: &mut input,
            now_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            inside: None,
            cwd: None,
        };
        let code = f(&mut con);
        let _ = con.out.flush();
        ExitCode::from(code)
    }

    /// A usage error: the message and the usage on standard error, exit 2.
    pub(crate) fn usage_error(e: &str, usage: &str) -> ExitCode {
        eprintln!("{}: {e}\n{usage}", crabitty_brand::BINARY_NAME);
        ExitCode::from(exit_code::USAGE)
    }

    /// A failure on standard error; returns `code`.
    pub(crate) fn fail(con: &mut Console<'_>, code: u8, msg: &str) -> u8 {
        let _ = writeln!(con.err, "{}: {msg}", crabitty_brand::BINARY_NAME);
        code
    }

    /// A connection failure (spec 8.4's statuses).
    pub(crate) fn client_fail(con: &mut Console<'_>, what: &str, e: &ClientError) -> u8 {
        let m = port::message_for(e);
        fail(con, port::exit_for(e), &format!("{what}: {m}"))
    }

    /// A failed request: a refusal from the daemon or a service exits 1
    /// with its sanitised reason (spec 16); a feature the daemon did not
    /// grant says so.
    pub(crate) fn req_fail(con: &mut Console<'_>, what: &str, e: RequestError) -> u8 {
        match e {
            RequestError::Unsupported(f) => fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "{what}: {} (it is older than this command, or was built without this part)",
                    f.not_granted()
                ),
            ),
            e => client_fail(con, what, &ClientError::from(e)),
        }
    }

    /// "this computer's session daemon" or "the session
    /// daemon on HOST".
    pub(crate) fn daemon_word(host: Option<&str>) -> String {
        match host {
            Some(h) => format!("the session daemon on {}", sanitize(h, 255)),
            None => "this computer's session daemon".into(),
        }
    }

    /// `unexpected …` for an unknown word.
    pub(crate) fn unexpected(w: &str) -> String {
        if w.starts_with('-') {
            format!("unknown option {w}")
        } else {
            format!("unexpected {w:?}")
        }
    }

    /// A device name given on the command line: 1 to 64 bytes without
    /// control characters (the daemon sanitises again).
    pub(crate) fn check_name(n: &str) -> Result<String, String> {
        if n.is_empty()
            || n.len() > crabitty_session_proto::text::NAME_MAX
            || n.chars().any(char::is_control)
        {
            Err(format!(
                "{n:?}: a name is 1 to 64 bytes without control characters"
            ))
        } else {
            Ok(n.to_owned())
        }
    }

    /// The words of a command, as UTF-8.
    pub(crate) struct Args {
        words: Vec<String>,
        at: usize,
    }

    impl Args {
        pub(crate) fn new(args: &[OsString]) -> Result<Self, String> {
            let words = args
                .iter()
                .map(|a| {
                    a.to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "arguments must be UTF-8".to_string())
                })
                .collect::<Result<_, _>>()?;
            Ok(Self { words, at: 0 })
        }

        pub(crate) fn peek(&self) -> Option<&str> {
            self.words.get(self.at).map(String::as_str)
        }

        #[allow(clippy::should_implement_trait)]
        pub(crate) fn next(&mut self) -> Option<String> {
            let w = self.words.get(self.at).cloned();
            if w.is_some() {
                self.at += 1;
            }
            w
        }

        pub(crate) fn value(&mut self, flag: &str) -> Result<String, String> {
            self.next().ok_or_else(|| format!("{flag} needs a value"))
        }

        /// `-H`'s alias, checked as the SSH transport checks it.
        pub(crate) fn host(&mut self) -> Result<String, String> {
            let h = self.value("-H")?;
            crabitty_session_transport::validate_alias(&h)
                .map_err(|e| format!("-H {h:?}: {e:?}"))?;
            Ok(h)
        }
    }

    /// `ro`, `rw`, `admin` (and the long forms).
    pub(crate) fn parse_role(s: &str) -> Option<DeviceRole> {
        match s {
            "ro" | "read-only" => Some(DeviceRole::ReadOnly),
            "rw" | "read-write" => Some(DeviceRole::ReadWrite),
            "admin" | "ad" => Some(DeviceRole::Admin),
            _ => None,
        }
    }

    /// The role's name as `devices.json` writes it.
    pub(crate) fn role_name(r: DeviceRole) -> &'static str {
        match r {
            DeviceRole::ReadOnly => "read-only",
            DeviceRole::ReadWrite => "read-write",
            DeviceRole::Admin => "admin",
        }
    }

    /// The platform's name as `devices.json` writes it.
    pub(crate) fn platform_name(p: Platform) -> &'static str {
        match p {
            Platform::Linux => "linux",
            Platform::Windows => "windows",
            Platform::Macos => "macos",
            Platform::Ios => "ios",
            Platform::Android => "android",
            Platform::Other => "other",
        }
    }

    /// The service's name (9).
    pub(crate) fn service_name(s: ServiceKind) -> &'static str {
        match s {
            ServiceKind::Relay => "relay",
            ServiceKind::Sync => "sync",
            ServiceKind::Tunnel => "tunnel",
        }
    }

    /// `relay`, `sync` or `tunnel`.
    pub(crate) fn parse_service(s: &str) -> Option<ServiceKind> {
        match s {
            "relay" => Some(ServiceKind::Relay),
            "sync" => Some(ServiceKind::Sync),
            "tunnel" => Some(ServiceKind::Tunnel),
            _ => None,
        }
    }

    /// This build's platform.
    pub(crate) fn platform() -> Platform {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::Macos
        } else {
            Platform::Other
        }
    }

    /// This machine's name (at most 64 bytes), the default device name.
    pub(crate) fn host_name() -> String {
        #[cfg(target_os = "macos")]
        {
            let name = rustix::system::uname();
            let s = name.nodename().to_string_lossy();
            let s = s.trim();
            if !s.is_empty() {
                return sanitize(s, 64);
            }
        }
        #[cfg(target_os = "linux")]
        if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            let s = s.trim();
            if !s.is_empty() {
                return sanitize(s, 64);
            }
        }
        for v in ["HOSTNAME", "COMPUTERNAME"] {
            if let Some(s) = std::env::var_os(v).and_then(|s| s.into_string().ok())
                && !s.is_empty()
            {
                return sanitize(&s, 64);
            }
        }
        String::new()
    }

    /// Lowercase hex.
    pub(crate) fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// "N s ago", "N min ago", "N h ago", "N days ago".
    pub(crate) fn ago(now: u64, at: u64) -> String {
        let s = now.saturating_sub(at) / 1000;
        match s {
            0..=119 => format!("{s} s ago"),
            120..=7199 => format!("{} min ago", s / 60),
            7200..=172_799 => format!("{} h ago", s / 3600),
            _ => format!("{} days ago", s / 86_400),
        }
    }

    /// "in N s", "in N min", "in N h", "in N days" ("passed" for the past).
    pub(crate) fn within(now: u64, at: u64) -> String {
        if at <= now {
            return "passed".into();
        }
        let s = (at - now) / 1000;
        match s {
            0..=119 => format!("in {s} s"),
            120..=7199 => format!("in {} min", s / 60),
            7200..=172_799 => format!("in {} h", s / 3600),
            _ => format!("in {} days", s / 86_400),
        }
    }

    /// Asks before something the user cannot undo: `yes` (`-y`) answers
    /// for them; without a terminal and without `-y` the answer is no.
    pub(crate) fn confirm(con: &mut Console<'_>, yes: bool, question: &str) -> bool {
        if yes {
            return true;
        }
        if !con.interactive {
            return false;
        }
        (con.ask)(question)
    }

    /// Daemon text for the terminal (a remote daemon is untrusted).
    pub(crate) fn clean(s: &str) -> String {
        sanitize(s, MESSAGE_MAX)
    }

    /// Text cleared when dropped (the session executable links no
    /// `zeroize`; this is the best effort `relay.rs` makes too, and the
    /// daemon wipes its own copies). `Debug` shows the length only.
    pub(crate) struct Wiped(pub String);

    impl Drop for Wiped {
        fn drop(&mut self) {
            let mut b = std::mem::take(&mut self.0).into_bytes();
            b.fill(0);
            std::hint::black_box(&mut b);
        }
    }

    impl std::fmt::Debug for Wiped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "<{} secret bytes>", self.0.len())
        }
    }

    /// A secret (a pairing URI, a short code, a service URL with its
    /// credential, a grant) from `file`, or else from standard input:
    /// typed without echo on a terminal, or the first line of piped
    /// input. The first line that is not blank or a `#` comment, trimmed.
    /// Never an argument (checklist item 5).
    pub(crate) fn read_secret(
        con: &mut Console<'_>,
        file: Option<&Path>,
        prompt: &str,
        max: usize,
    ) -> Result<Wiped, String> {
        let mut buf = Wiped(String::new());
        let mut raw: Vec<u8> = Vec::new();
        let r = match file {
            Some(f) => std::fs::File::open(f)
                .and_then(|h| h.take(SECRET_FILE_MAX).read_to_end(&mut raw).map(|_| ()))
                .map_err(|e| format!("{}: {e}", f.display())),
            None if con.interactive => {
                let _ = write!(con.err, "{prompt}");
                let _ = con.err.flush();
                // No echo while it is typed; the guard restores the
                // terminal on every way out of this block.
                #[cfg(unix)]
                let stdin = std::io::stdin();
                #[cfg(unix)]
                let _hidden = {
                    use std::os::fd::AsFd as _;
                    super::super::hidden::NoEcho::on(stdin.as_fd())
                };
                let r = super::super::hidden::read_line(&mut *con.stdin, max);
                let _ = writeln!(con.err);
                r.map(|l| raw = l)
            }
            None => (&mut *con.stdin)
                .take(SECRET_FILE_MAX)
                .read_to_end(&mut raw)
                .map(|_| ())
                .map_err(|e| e.to_string()),
        };
        let text = r.and_then(|()| {
            String::from_utf8(std::mem::take(&mut raw)).map_err(|e| {
                let mut b = e.into_bytes();
                b.fill(0);
                "not text".to_string()
            })
        });
        raw.fill(0);
        buf.0 = text?;
        let line = buf
            .0
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_owned)
            .ok_or_else(|| "nothing given on standard input".to_string())?;
        let line = Wiped(line);
        if line.0.len() > max {
            return Err(format!("longer than {max} bytes"));
        }
        Ok(line)
    }

    #[cfg(test)]
    pub(crate) mod testing {
        //! A scripted daemon and a console over buffers.

        use std::cell::RefCell;
        use std::collections::VecDeque;
        use std::rc::Rc;

        use crabitty_session_client::{
            ClientError, DaemonInfo, DaemonKeyRotation, DeviceChange, DeviceProofReply, EnrollArgs,
            GrantNeeds, IdentityKey, Invitation, InviteParams, PairTarget, Paired, PairedVia,
            RequestError, SecretText, ServiceStatus,
        };
        use crabitty_session_proto::msg::{
            DeviceInfo, ErrorCode, IdentityWhich, Platform, ProofPurpose, RotationStep,
            ServiceKind, SyncStatusInfo,
        };

        use super::super::super::run::Console;
        use super::{Connect, Daemon};

        /// What a scripted daemon answers; `log` records each request.
        #[derive(Clone, Default)]
        pub(crate) struct Fake {
            pub log: Rc<RefCell<Vec<String>>>,
            /// Every request answers `Error{code, message}`.
            pub refuse: Option<(ErrorCode, String)>,
            pub invitation: Option<Invitation>,
            pub info: Option<DaemonInfo>,
            pub devices: Vec<DeviceInfo>,
            pub pair_via: Rc<RefCell<VecDeque<PairedVia>>>,
            pub rotation: Option<DaemonKeyRotation>,
            pub status: Option<ServiceStatus>,
            pub needs: Option<GrantNeeds>,
            pub sync: Option<SyncStatusInfo>,
            pub recovery: Option<String>,
            pub missing: Vec<String>,
            pub identity: Option<IdentityKey>,
            pub proof: Option<DeviceProofReply>,
            pub paired: Option<Paired>,
            /// Secrets the fake was handed (to check where they went).
            pub secrets: Rc<RefCell<Vec<String>>>,
            // After Phase 6.
            pub link: Option<crabitty_session_client::BrokerLinkStatus>,
            pub own_key: Option<crabitty_session_client::OwnKeyRotation>,
            pub join: Option<crabitty_session_client::JoinMaterial>,
            /// Events handed to a subscriber, in order; when empty the
            /// wait times out.
            pub events: Rc<RefCell<VecDeque<String>>>,
            /// `watch_events` answers `Error{Unsupported}` (no event bus).
            pub no_events: bool,
            /// What `sharing_status` answers, in turn; the last one stays.
            /// Empty: the request is not known (an older daemon).
            pub sharing: Rc<RefCell<VecDeque<super::ShareState>>>,
        }

        impl Fake {
            fn note(&self, s: impl Into<String>) -> Result<(), RequestError> {
                self.log.borrow_mut().push(s.into());
                match &self.refuse {
                    Some((code, message)) => Err(RequestError::Client(ClientError::Daemon {
                        code: *code,
                        message: message.clone(),
                    })),
                    None => Ok(()),
                }
            }
        }

        fn missing<T>(what: &'static str) -> Result<T, RequestError> {
            Err(RequestError::Client(ClientError::Unsupported(what)))
        }

        impl Daemon for Fake {
            fn invite(&mut self, p: InviteParams) -> Result<Invitation, RequestError> {
                self.note(format!(
                    "invite {:?} {} {} {}",
                    p.role, p.ttl_s, p.via.broker, p.join
                ))?;
                self.invitation
                    .clone()
                    .map_or_else(|| missing("invite"), Ok)
            }
            fn pair_via(
                &mut self,
                t: &PairTarget,
                name: &str,
                platform: Platform,
                expect: Option<[u8; 16]>,
            ) -> Result<PairedVia, RequestError> {
                let (form, secret) = match t {
                    PairTarget::Uri(u) => ("uri".to_string(), u.expose().to_owned()),
                    PairTarget::ShortCode { endpoint, code } => {
                        (format!("code@{endpoint}"), code.expose().to_owned())
                    }
                };
                self.secrets.borrow_mut().push(secret);
                self.note(format!(
                    "pair_via {form} {name} {platform:?} {}",
                    expect.map_or("-".to_string(), |k| super::hex(&k))
                ))?;
                self.pair_via
                    .borrow_mut()
                    .pop_front()
                    .map_or_else(|| missing("pair_via"), Ok)
            }
            fn devices(&mut self) -> Result<Vec<DeviceInfo>, RequestError> {
                self.note("devices")?;
                Ok(self.devices.clone())
            }
            fn device_set(
                &mut self,
                key_id: [u8; 16],
                c: DeviceChange,
            ) -> Result<(), RequestError> {
                self.note(format!(
                    "device_set {} {:?} {:?}",
                    super::hex(&key_id),
                    c.name,
                    c.role
                ))
            }
            fn revoke(&mut self, key_id: [u8; 16]) -> Result<(), RequestError> {
                self.note(format!("revoke {}", super::hex(&key_id)))
            }
            fn rotate_daemon_key(
                &mut self,
                s: RotationStep,
            ) -> Result<DaemonKeyRotation, RequestError> {
                self.note(format!("rotate {s:?}"))?;
                self.rotation.map_or_else(|| missing("rotate"), Ok)
            }
            fn daemon_info(&mut self) -> Result<DaemonInfo, RequestError> {
                self.note("daemon_info")?;
                self.info.clone().map_or_else(|| missing("info"), Ok)
            }
            fn identity(&mut self, w: IdentityWhich) -> Result<IdentityKey, RequestError> {
                self.note(format!("identity {w:?}"))?;
                self.identity
                    .clone()
                    .map_or_else(|| missing("identity"), Ok)
            }
            fn enroll_nonce(&mut self) -> Result<[u8; 32], RequestError> {
                self.note("enroll_nonce")?;
                Ok([7; 32])
            }
            fn enroll_over_ssh(&mut self, a: &EnrollArgs) -> Result<Paired, RequestError> {
                self.note(format!("enroll_over_ssh {} {:?}", a.name, a.platform))?;
                self.paired.clone().map_or_else(|| missing("enroll"), Ok)
            }
            fn device_proof(&mut self, p: ProofPurpose) -> Result<DeviceProofReply, RequestError> {
                self.note(format!("device_proof {p:?}"))?;
                self.proof.clone().map_or_else(|| missing("proof"), Ok)
            }
            fn service_set(&mut self, s: ServiceKind, url: &str) -> Result<(), RequestError> {
                self.secrets.borrow_mut().push(url.to_owned());
                self.note(format!("service_set {s:?}"))
            }
            fn service_clear(&mut self, s: ServiceKind) -> Result<(), RequestError> {
                self.note(format!("service_clear {s:?}"))
            }
            fn service_status(&mut self, s: ServiceKind) -> Result<ServiceStatus, RequestError> {
                self.note(format!("service_status {s:?}"))?;
                self.status.clone().map_or_else(|| missing("status"), Ok)
            }
            fn grant_deposit(&mut self, s: ServiceKind, grant: &str) -> Result<(), RequestError> {
                self.secrets.borrow_mut().push(grant.to_owned());
                self.note(format!("grant_deposit {s:?}"))
            }
            fn grant_needs(&mut self) -> Result<GrantNeeds, RequestError> {
                self.note("grant_needs")?;
                self.needs.clone().map_or_else(|| missing("needs"), Ok)
            }
            fn sync_status(&mut self) -> Result<SyncStatusInfo, RequestError> {
                self.note("sync_status")?;
                self.sync.clone().map_or_else(|| missing("sync"), Ok)
            }
            fn sync_now(&mut self) -> Result<(), RequestError> {
                self.note("sync_now")
            }
            fn sync_rotate(&mut self) -> Result<(), RequestError> {
                self.note("sync_rotate")
            }
            fn sync_recovery(&mut self) -> Result<SecretText, RequestError> {
                self.note("sync_recovery")?;
                self.recovery
                    .clone()
                    .map_or_else(|| missing("recovery"), |r| Ok(SecretText(r)))
            }
            fn sync_invite(&mut self) -> Result<SecretText, RequestError> {
                self.note("sync_invite")?;
                Ok(SecretText("join-uri".into()))
            }
            fn sync_join(&mut self, uri: &SecretText) -> Result<(), RequestError> {
                self.note("sync_join")?;
                self.secrets.borrow_mut().push(uri.expose().to_owned());
                Ok(())
            }
            fn rotate_route(&mut self) -> Result<(), RequestError> {
                self.note("rotate_route")
            }
            fn managed_apply(&mut self, doc: &str) -> Result<Vec<String>, RequestError> {
                self.note(format!("managed_apply {}", doc.len()))?;
                self.secrets.borrow_mut().push(doc.to_owned());
                Ok(self.missing.clone())
            }
            fn broker_link_status(
                &mut self,
            ) -> Result<crabitty_session_client::BrokerLinkStatus, RequestError> {
                self.note("broker_link_status")?;
                self.link.clone().map_or_else(|| missing("link"), Ok)
            }
            fn rotate_own_key(
                &mut self,
                finish: bool,
            ) -> Result<crabitty_session_client::OwnKeyRotation, RequestError> {
                self.note(format!("rotate_own_key {finish}"))?;
                self.own_key.clone().map_or_else(|| missing("own key"), Ok)
            }
            fn join_mint(
                &mut self,
                inv_id: [u8; 16],
            ) -> Result<crabitty_session_client::JoinMaterial, RequestError> {
                self.note(format!("join_mint {}", inv_id[0]))?;
                self.join.clone().map_or_else(|| missing("join"), Ok)
            }
            fn join_deposit(&mut self, inv_id: [u8; 16], wrap: &[u8]) -> Result<(), RequestError> {
                self.note(format!("join_deposit {} {}", inv_id[0], wrap.len()))
            }
            fn watch_events(&mut self, filter: Vec<String>) -> Result<(), ClientError> {
                self.note(format!("watch_events {}", filter.join(",")))
                    .map_err(ClientError::from)?;
                if self.no_events {
                    return Err(ClientError::Daemon {
                        code: ErrorCode::Unsupported,
                        message: "this daemon runs no event bus".into(),
                    });
                }
                Ok(())
            }
            fn next_event(
                &mut self,
                _timeout: std::time::Duration,
            ) -> Result<Option<String>, ClientError> {
                self.log.borrow_mut().push("next_event".into());
                Ok(self.events.borrow_mut().pop_front())
            }
            fn sharing_status(&mut self) -> Result<super::ShareState, ClientError> {
                self.log.borrow_mut().push("sharing_status".into());
                let mut q = self.sharing.borrow_mut();
                let next = if q.len() > 1 {
                    q.pop_front()
                } else {
                    q.front().cloned()
                };
                next.ok_or(ClientError::Unsupported(
                    "the daemon did not negotiate this feature",
                ))
            }
        }

        /// Hands out clones of one fake; records the hosts connected to.
        pub(crate) struct FakeConnect {
            pub fake: Fake,
            pub hosts: RefCell<Vec<Option<String>>>,
            /// Connecting fails with this.
            pub down: bool,
        }

        impl FakeConnect {
            pub(crate) fn new(fake: Fake) -> Self {
                Self {
                    fake,
                    hosts: RefCell::new(Vec::new()),
                    down: false,
                }
            }
        }

        impl Connect for FakeConnect {
            fn connect(
                &self,
                host: Option<&str>,
                _autostart: bool,
            ) -> Result<Box<dyn Daemon>, ClientError> {
                self.hosts.borrow_mut().push(host.map(str::to_owned));
                if self.down {
                    return Err(ClientError::Transport(
                        crabitty_session_transport::TransportError::NotRunning,
                    ));
                }
                Ok(Box::new(self.fake.clone()))
            }
        }

        /// A real daemon in this process (`TestDaemon`): every host is the
        /// same daemon on its local socket.
        pub(crate) struct DaemonConnect(pub crabitty_session_transport::Endpoint);

        impl Connect for DaemonConnect {
            fn connect(
                &self,
                _host: Option<&str>,
                _autostart: bool,
            ) -> Result<Box<dyn Daemon>, ClientError> {
                let t = crabitty_session_transport::connect_local(
                    &self.0,
                    crabitty_session_transport::Autostart::Never,
                )
                .map_err(ClientError::Transport)?;
                Ok(Box::new(crabitty_session_client::Connection::open(
                    t,
                    super::hello(),
                )?))
            }
        }

        /// A console over buffers.
        pub(crate) struct Io {
            pub out: Vec<u8>,
            pub err: Vec<u8>,
            pub input: Vec<u8>,
            pub interactive: bool,
            pub answers: VecDeque<bool>,
            pub asked: Vec<String>,
            pub now_ms: u64,
        }

        impl Io {
            pub(crate) fn new(input: &str) -> Self {
                Self {
                    out: Vec::new(),
                    err: Vec::new(),
                    input: input.as_bytes().to_vec(),
                    interactive: false,
                    answers: VecDeque::new(),
                    asked: Vec::new(),
                    now_ms: 1_000_000_000,
                }
            }

            pub(crate) fn run(&mut self, f: impl FnOnce(&mut Console<'_>) -> u8) -> u8 {
                let answers = &mut self.answers;
                let asked = &mut self.asked;
                let mut ask = |q: &str| -> bool {
                    asked.push(q.to_owned());
                    answers.pop_front().unwrap_or(false)
                };
                let mut stdin: &[u8] = &self.input;
                let mut con = Console {
                    out: &mut self.out,
                    err: &mut self.err,
                    interactive: self.interactive,
                    ask: &mut ask,
                    stdin: &mut stdin,
                    now_ms: self.now_ms,
                    inside: None,
                    cwd: None,
                };
                f(&mut con)
            }

            pub(crate) fn out(&self) -> String {
                String::from_utf8_lossy(&self.out).into_owned()
            }

            pub(crate) fn err(&self) -> String {
                String::from_utf8_lossy(&self.err).into_owned()
            }
        }

        pub(crate) fn words(w: &[&str]) -> Vec<std::ffi::OsString> {
            w.iter().map(std::ffi::OsString::from).collect()
        }

        /// A scripted daemon with a private root and the real registry.
        pub(crate) fn test_daemon(
            device_key: bool,
        ) -> Option<crabitty_sessiond::testing::TestDaemon> {
            let key = if device_key {
                let dev = crabitty_sessiond::testing::TestDevice::new(
                    crabitty_session_proto::msg::ClientKind::Gui,
                )
                .expect("device key");
                Some(dev.key)
            } else {
                None
            };
            match crabitty_sessiond::testing::TestDaemon::start_with(
                crabitty_sessiond::testing::TestOptions {
                    scripted: true,
                    services: true,
                    tls_listen: Some("127.0.0.1:0".parse().expect("address")),
                    device_key: key.map(|k| k as _),
                    ..crabitty_sessiond::testing::TestOptions::default()
                },
            ) {
                Ok(d) => Some(d),
                Err(e) => {
                    crabitty_sessiond::testing::skip("ctl phase 6", &format!("{e:?}"));
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crabitty_session_client::{
        DaemonInfo, DeviceProofReply, IdentityKey, Invitation, Paired, PairedVia, Secret,
        SecretText,
    };
    use crabitty_session_proto::msg::{DeviceRole, ErrorCode};

    use super::common::testing::{DaemonConnect, Fake, FakeConnect, Io, test_daemon, words};
    use super::*;

    const URI: &str = "SCHEME:v1?d=AAAAAAAAAAAAAAAAAAAAAA&n=h&e=127.0.0.1:1&i=AAAAAAAAAAAAAAAAAAAAAA&s=SECRETSECRETSECRETSECRETSECRETSECRETSECRET1&x=1&r=rw";

    fn invitation() -> Invitation {
        Invitation {
            inv_id: [1; 16],
            secret: Secret([0x5a; 32]),
            expires_ms: 0,
            endpoints: vec!["127.0.0.1:4433".into()],
            broker: None,
            uri: SecretText(URI.replace("SCHEME", crabitty_brand::PAIR_URI_SCHEME)),
        }
    }

    fn rw_offer(ttl_s: u32) -> Offer {
        Offer {
            role: DeviceRole::ReadWrite,
            broker: false,
            ttl_s,
            join: false,
        }
    }

    fn paired_json(name: &str) -> String {
        serde_json::json!({
            "v": 1,
            "id": "01JD3K7Q8W2N5X0V6B9C4M1R17",
            "type": "device.paired",
            "time": "2025-11-16T14:03:07.412Z",
            "origin": "daemon",
            "host": {"id": "3f9c0a1e5b7d2c48", "label": "box", "tags": []},
            "data": {"name": name, "platform": "android", "role": "read-write"},
            "untrusted": ["data.name"],
        })
        .to_string()
    }

    #[test]
    fn no_wait_is_parsed() {
        assert!(matches!(
            parse(&words(&["--no-wait"])).unwrap(),
            Op::Show { wait: false, .. }
        ));
    }

    #[test]
    fn show_waits_for_device_paired_and_says_which_device_paired() {
        let fake = Fake {
            invitation: Some(invitation()),
            info: Some(info()),
            ..Fake::default()
        };
        // Another event type first (ignored), then the pairing.
        fake.events
            .borrow_mut()
            .push_back(r#"{"type":"bell"}"#.to_owned());
        fake.events
            .borrow_mut()
            .push_back(paired_json("phone\u{1b}[31m"));
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("");
        let code = io.run(|con| show(&c, con, None, rw_offer(120), true));
        assert_eq!(code, exit_code::SUCCESS, "{}", io.err());
        let out = io.out();
        assert!(
            out.contains(&invitation().uri.0),
            "the invitation is shown first"
        );
        assert!(
            out.contains("phone[31m (android) paired as read-write"),
            "{out}"
        );
        assert!(!out.contains('\x1b'), "the device name is sanitised");
        let log = fake.log.borrow().clone();
        // Subscribed before the invitation was made.
        let w = log.iter().position(|l| l == "watch_events device.paired");
        let i = log.iter().position(|l| l.starts_with("invite "));
        assert!(w.is_some() && w < i, "{log:?}");
    }

    #[test]
    fn show_without_a_pairing_before_expiry_fails() {
        let fake = Fake {
            invitation: Some(invitation()),
            info: Some(info()),
            ..Fake::default()
        };
        let c = FakeConnect::new(fake);
        let mut io = Io::new("");
        let code = io.run(|con| show(&c, con, None, rw_offer(30), true));
        assert_eq!(code, exit_code::FAILURE);
        assert!(io.err().contains("expired"), "{}", io.err());
    }

    #[test]
    fn show_without_an_event_bus_does_not_wait() {
        let fake = Fake {
            invitation: Some(invitation()),
            info: Some(info()),
            no_events: true,
            ..Fake::default()
        };
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("");
        let code = io.run(|con| show(&c, con, None, rw_offer(120), true));
        assert_eq!(code, exit_code::SUCCESS, "{}", io.err());
        assert!(io.err().contains("not waiting"), "{}", io.err());
        assert!(!fake.log.borrow().iter().any(|l| l == "next_event"));
    }

    #[test]
    fn paired_device_reads_only_device_paired() {
        assert_eq!(
            paired_device(&paired_json("tab")),
            Some(("tab".into(), "android".into(), "read-write".into()))
        );
        assert_eq!(
            paired_device(r#"{"type":"device.revoked","data":{}}"#),
            None
        );
        assert_eq!(paired_device("not json"), None);
    }

    fn info() -> DaemonInfo {
        DaemonInfo {
            app_version: "1".into(),
            daemon_key_id: Some([9; 16]),
            install_id: [0; 16],
            listen: None,
            broker: None,
            counters: None,
        }
    }

    #[test]
    fn parses_show_and_accept() {
        assert_eq!(
            parse(&words(&[
                "-H", "box", "--role", "ro", "--broker", "--ttl", "300"
            ]))
            .unwrap(),
            Op::Show {
                host: Some("box".into()),
                role: DeviceRole::ReadOnly,
                broker: true,
                ttl_s: 300,
                join: false,
                wait: true,
            }
        );
        assert_eq!(
            parse(&words(&[])).unwrap(),
            Op::Show {
                host: None,
                role: DeviceRole::ReadWrite,
                broker: false,
                ttl_s: 120,
                join: false,
                wait: true,
            }
        );
        // `--join` (J3): this machine's daemon only.
        assert!(matches!(
            parse(&words(&["--join"])).unwrap(),
            Op::Show {
                join: true,
                host: None,
                ..
            }
        ));
        // `--join` with a host (after Phase 6): the local service wraps the
        // sync key for the host's invitation.
        assert!(parse(&words(&["--join", "-H", "box"])).is_ok());
        assert!(matches!(
            parse(&words(&["accept", "--address", "10.0.0.1:4433"])).unwrap(),
            Op::Accept {
                address: Some(_),
                ..
            }
        ));
        for bad in [
            &["--ttl", "10"][..],
            &["--ttl", "601"],
            &["--role", "root"],
            &["-H", "-oProxyCommand=x"],
            // The secret is never an argument.
            &["accept", "SCHEME:v1?d=x"],
            &["accept", "--fingerprint", "SHA256:x"],
        ] {
            assert!(parse(&words(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn show_draws_the_qr_uri_short_code_and_fingerprint() {
        let fake = Fake {
            invitation: Some(invitation()),
            info: Some(info()),
            ..Fake::default()
        };
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("");
        let code = io.run(|con| {
            show(
                &c,
                con,
                Some("box"),
                Offer {
                    role: DeviceRole::ReadOnly,
                    broker: false,
                    ttl_s: 120,
                    join: false,
                },
                false,
            )
        });
        assert_eq!(code, exit_code::SUCCESS, "{}", io.err());
        let out = io.out();
        let uri = invitation().uri.0;
        assert!(out.contains(&uri));
        assert!(out.contains('\u{2588}'), "a QR code in half blocks");
        let code = crabitty_pairing::short_code_encode([1; 4], &[0x5a; 16]);
        assert!(out.contains(&code), "{out}");
        assert!(out.contains("127.0.0.1:4433"));
        assert!(out.contains(&fingerprint(&[9; 16])));
        assert!(out.contains("read-only"));
        assert_eq!(*c.hosts.borrow(), vec![Some("box".to_string())]);
        assert_eq!(
            fake.log.borrow().last().unwrap(),
            "invite ReadOnly 120 false false"
        );
        // Nothing on standard error carries the secret.
        assert!(!io.err().contains("SECRET"));
    }

    #[test]
    fn join_with_a_host_wraps_the_key_here_and_deposits_it_there() {
        let real = crabitty_pairing::PairUri {
            daemon_key_id: crabitty_crypto::KeyId([9; 16]),
            daemon_name: "box".into(),
            endpoints: vec!["127.0.0.1:4433".into()],
            broker: None,
            inv_id: [1; 16],
            secret: crabitty_pairing::Secret::new(&[0x5a; 32]),
            expires_ms: 4_000_000_000_000,
            role: DeviceRole::ReadWrite,
            join: None,
        }
        .to_string();
        let mut inv = invitation();
        inv.uri = SecretText(real);
        let fake = Fake {
            invitation: Some(inv),
            info: Some(info()),
            join: Some(crabitty_session_client::JoinMaterial {
                secret: Secret([0x33; 32]),
                wrap: crabitty_session_client::SecretBytes(vec![7; 61]),
            }),
            ..Fake::default()
        };
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("");
        let code = io.run(|con| {
            show(
                &c,
                con,
                Some("box"),
                Offer {
                    role: DeviceRole::ReadWrite,
                    broker: false,
                    ttl_s: 120,
                    join: true,
                },
                false,
            )
        });
        assert_eq!(code, exit_code::SUCCESS, "{}", io.err());
        let log = fake.log.borrow().clone();
        // The host's invitation has no join of its own; the local service
        // made the wrap, the host got it.
        assert!(
            log.iter().any(|l| l == "invite ReadWrite 120 false false"),
            "{log:?}"
        );
        assert!(log.iter().any(|l| l == "join_mint 1"), "{log:?}");
        assert!(log.iter().any(|l| l == "join_deposit 1 61"), "{log:?}");
        assert_eq!(*c.hosts.borrow(), vec![Some("box".to_string()), None]);
        let printed = io
            .out()
            .lines()
            .find(|l| l.starts_with(crabitty_brand::PAIR_URI_SCHEME))
            .unwrap()
            .to_owned();
        let u = crabitty_pairing::PairUri::parse(&printed).unwrap();
        assert!(u.join.is_some(), "the link carries j");
    }

    #[test]
    fn a_uri_too_long_for_a_qr_code_is_shown_as_text() {
        let mut inv = invitation();
        inv.uri = SecretText(format!(
            "{}:v1?{}",
            crabitty_brand::PAIR_URI_SCHEME,
            "a".repeat(crabitty_qr::MAX_BYTES)
        ));
        let fake = Fake {
            invitation: Some(inv),
            info: Some(info()),
            ..Fake::default()
        };
        let c = FakeConnect::new(fake);
        let mut io = Io::new("");
        assert_eq!(io.run(|con| show(&c, con, None, rw_offer(120), false)), 0);
        assert!(!io.out().contains('\u{2588}'));
        assert!(io.out().contains("too long for a QR code"));
    }

    #[test]
    fn a_refusal_exits_one_with_the_reason() {
        let fake = Fake {
            refuse: Some((ErrorCode::Forbidden, "admin only\x1b[31m".into())),
            ..Fake::default()
        };
        let c = FakeConnect::new(fake);
        let mut io = Io::new("");
        let code = io.run(|con| show(&c, con, None, rw_offer(120), false));
        assert_eq!(code, exit_code::FAILURE);
        assert!(io.err().contains("admin only"));
        assert!(!io.err().contains('\x1b'), "sanitised");
    }

    #[test]
    fn accept_reads_the_uri_from_standard_input() {
        let fake = Fake::default();
        fake.pair_via.borrow_mut().push_back(PairedVia::Paired {
            daemon_key_id: [3; 16],
            daemon_name: "far".into(),
            role: DeviceRole::ReadWrite,
        });
        let c = FakeConnect::new(fake.clone());
        let uri = invitation().uri.0;
        let mut io = Io::new(&format!("\n# comment\n  {uri}  \n"));
        let code = io.run(|con| accept(&c, con, None, None, Some("desk"), None));
        assert_eq!(code, 0, "{}", io.err());
        assert_eq!(fake.secrets.borrow().as_slice(), std::slice::from_ref(&uri));
        assert!(fake.log.borrow()[0].starts_with("pair_via uri desk"));
        assert!(io.out().contains("paired with far"));
        assert!(io.out().contains(&fingerprint(&[3; 16])));
        assert!(!io.out().contains("SECRET") && !io.err().contains("SECRET"));
        // The local daemon only.
        assert_eq!(*c.hosts.borrow(), vec![None]);
    }

    #[test]
    fn accept_refuses_what_is_not_a_uri() {
        let c = FakeConnect::new(Fake::default());
        let mut io = Io::new("XXXXX-XXXXX\n");
        assert_eq!(
            io.run(|con| accept(&c, con, None, None, None, None)),
            exit_code::USAGE
        );
        assert!(c.hosts.borrow().is_empty(), "nothing sent");
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| accept(&c, con, None, None, None, None)),
            exit_code::USAGE
        );
    }

    fn short_fake() -> Fake {
        let fake = Fake::default();
        fake.pair_via.borrow_mut().extend([
            PairedVia::Check {
                daemon_key_id: [4; 16],
            },
            PairedVia::Paired {
                daemon_key_id: [4; 16],
                daemon_name: "far".into(),
                role: DeviceRole::ReadOnly,
            },
        ]);
        fake
    }

    #[test]
    fn short_code_asks_to_compare_the_fingerprint_before_the_proof() {
        // Confirmed on the terminal.
        let fake = short_fake();
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("ABCDE-FGHIJ\n");
        io.interactive = true;
        io.answers = VecDeque::from([true]);
        let code = io.run(|con| accept(&c, con, Some("10.0.0.2:4433"), None, Some("d"), None));
        assert_eq!(code, 0, "{}", io.err());
        assert!(io.err().contains(&fingerprint(&[4; 16])));
        assert_eq!(io.asked.len(), 1);
        let log = fake.log.borrow();
        assert!(log[0].ends_with(" -"), "{log:?}");
        assert!(log[1].ends_with(&common::hex(&[4; 16])), "{log:?}");

        // Declined: the second request (the proof) is never sent.
        let fake = short_fake();
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("ABCDE-FGHIJ\n");
        io.interactive = true;
        io.answers = VecDeque::from([false]);
        let code = io.run(|con| accept(&c, con, Some("10.0.0.2:4433"), None, None, None));
        assert_eq!(code, exit_code::FAILURE);
        assert_eq!(fake.log.borrow().len(), 1);

        // No terminal and no --fingerprint: refused after the check only.
        let fake = short_fake();
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("ABCDE-FGHIJ\n");
        let code = io.run(|con| accept(&c, con, Some("10.0.0.2:4433"), None, None, None));
        assert_eq!(code, exit_code::FAILURE);
        assert_eq!(fake.log.borrow().len(), 1);
        assert!(io.err().contains("--fingerprint"));

        // --fingerprint that differs: refused; that matches: paired.
        let fake = short_fake();
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("ABCDE-FGHIJ\n");
        let wrong = fingerprint(&[5; 16]);
        assert_eq!(
            io.run(|con| accept(&c, con, Some("10.0.0.2:4433"), Some(&wrong), None, None)),
            exit_code::FAILURE
        );
        assert_eq!(fake.log.borrow().len(), 1);
        let fake = short_fake();
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("ABCDE-FGHIJ\n");
        let right = fingerprint(&[4; 16]);
        assert_eq!(
            io.run(|con| accept(&c, con, Some("10.0.0.2:4433"), Some(&right), None, None)),
            0
        );
        assert_eq!(fake.log.borrow().len(), 2);
        assert!(fake.log.borrow()[0].contains("code@10.0.0.2:4433"));
    }

    #[test]
    fn accept_reads_a_file() {
        let dir = crabitty_sessiond::testing::private_root().expect("dir");
        let f = dir.join("uri");
        std::fs::write(&f, format!("{}\n", invitation().uri.0)).expect("write");
        let fake = Fake::default();
        fake.pair_via.borrow_mut().push_back(PairedVia::Paired {
            daemon_key_id: [3; 16],
            daemon_name: "far".into(),
            role: DeviceRole::Admin,
        });
        let c = FakeConnect::new(fake.clone());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| accept(&c, con, None, None, None, Some(&f))), 0);
        assert_eq!(fake.secrets.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remote_add_signs_locally_and_enrolls_over_ssh() {
        let dk = crabitty_crypto::Identity::generate().unwrap().public();
        let fake = Fake {
            identity: Some(IdentityKey {
                key_id: dk.key_id().0,
                public: dk.sec1(),
            }),
            proof: Some(DeviceProofReply {
                device_key: [4; 65],
                sig: [1; 64],
            }),
            paired: Some(Paired {
                role: DeviceRole::Admin,
                daemon_name: "far".into(),
                notify_epoch: 1,
                ticket: None,
                daemon_key_id: Some(dk.key_id().0),
                host_label: "far".into(),
            }),
            ..Fake::default()
        };
        let c = FakeConnect::new(fake.clone());
        let dir = crabitty_sessiond::testing::private_root().expect("dir");
        let path = dir.join("device").join("install-id");
        let mut io = Io::new("");
        let code = io.run(|con| remote_add(&c, con, "far", Some("desk"), &path));
        assert_eq!(code, 0, "{}", io.err());
        // The pin went into the known-daemons file (J3).
        let known = crabitty_pairing::KnownDaemons::load(
            &dir.join("device").join(crabitty_sessiond::dial::KNOWN_FILE),
        )
        .expect("daemons.json");
        let e = known.lookup(&dk.key_id()).expect("the enrolled daemon");
        assert_eq!((e.name.as_str(), e.role), ("far", DeviceRole::Admin));
        assert!(e.endpoints.is_empty() && e.broker.is_none());
        assert_eq!(
            *c.hosts.borrow(),
            vec![Some("far".to_string()), None],
            "SSH to the host, the local socket for the proof"
        );
        let log = fake.log.borrow();
        assert_eq!(log[0], "identity Daemon");
        assert_eq!(log[1], "enroll_nonce");
        assert!(log[2].starts_with("device_proof EnrollSsh"));
        assert!(log[3].starts_with("enroll_over_ssh desk"));
        assert!(path.exists());
        assert!(io.out().contains("admin"));
        assert_eq!(
            parse_remote(&words(&["add", "far", "--name", "desk"])).unwrap(),
            ("far".into(), Some("desk".into()))
        );
        assert!(parse_remote(&words(&["add"])).is_err());
        assert!(parse_remote(&words(&["del", "x"])).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn show_against_a_real_daemon() {
        let Some(td) = test_daemon(false) else {
            return;
        };
        let c = DaemonConnect(td.endpoint());
        let mut io = Io::new("");
        let code = io.run(|con| show(&c, con, None, rw_offer(60), false));
        assert_eq!(code, 0, "{}", io.err());
        let out = io.out();
        assert!(
            out.contains(&format!("{}:v1?", crabitty_brand::PAIR_URI_SCHEME)),
            "{out}"
        );
        let key = td.tls_key().expect("listener key");
        let id = crabitty_session_client::key_id(&key.sec1());
        assert!(out.contains(&fingerprint(&id)), "{out}");
        let _ = td.stop();
    }

    /// `pair` waits for the daemon's `device.paired` (15): another device
    /// enrols (the SSH bootstrap, which raises the same event) while the
    /// invitation is shown, and `pair` says so and exits.
    #[test]
    fn show_waits_for_a_real_daemons_device_paired() {
        let Some(td) = test_daemon(true) else {
            return;
        };
        let endpoint = td.endpoint();
        let dir = crabitty_sessiond::testing::private_root().expect("dir");
        let path = dir.join("device").join("install-id");
        let enrol = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let c = DaemonConnect(endpoint);
            let mut io = Io::new("");
            let code = io.run(|con| remote_add(&c, con, "self", Some("desk"), &path));
            (code, io.err())
        });
        let c = DaemonConnect(td.endpoint());
        let mut io = Io::new("");
        let code = io.run(|con| show(&c, con, None, rw_offer(60), true));
        let (enrolled, why) = enrol.join().expect("enrol thread");
        assert_eq!(enrolled, 0, "{why}");
        assert_eq!(code, 0, "{}", io.err());
        assert!(io.out().contains("desk ("), "{}", io.out());
        assert!(io.out().contains("paired as admin"), "{}", io.out());
        let _ = td.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remote_add_against_a_real_daemon() {
        let Some(td) = test_daemon(true) else {
            return;
        };
        let c = DaemonConnect(td.endpoint());
        let dir = crabitty_sessiond::testing::private_root().expect("dir");
        let path = dir.join("device").join("install-id");
        let mut io = Io::new("");
        let code = io.run(|con| remote_add(&c, con, "self", Some("desk"), &path));
        assert_eq!(code, 0, "{}", io.err());
        assert!(io.out().contains("admin"), "{}", io.out());
        // The device is in the registry now.
        let mut d = c.connect(None, false).expect("connect");
        let list = d.devices().expect("devices");
        assert!(list.iter().any(|e| e.name == "desk"), "{list:?}");
        let _ = td.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn accept_through_a_real_daemon_without_dial_says_why() {
        // The local daemon answers `PairVia` through DIAL's port; without
        // it the request is refused and nothing else happens.
        let Some(td) = test_daemon(true) else {
            return;
        };
        let c = DaemonConnect(td.endpoint());
        let mut io = Io::new(&format!("{}\n", invitation().uri.0));
        let code = io.run(|con| accept(&c, con, None, None, None, None));
        assert_ne!(code, 0);
        assert!(!io.err().contains("SECRET"), "{}", io.err());
        let _ = td.stop();
    }
}
