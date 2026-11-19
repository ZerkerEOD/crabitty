//! The executor of the Phase 6 pages (`docs/specs/supporter-services.md`
//! 7.9, 15; WP-GUI6): runs the pages' [`Request`]s on a worker thread over
//! a control connection to a daemon (the session client's typed
//! wrappers), and hands back [`Answer`]s. The GUI links no pairing, TLS or
//! cryptography crate (3.5): the pairing proof is the local daemon's
//! (`PairVia`), the QR symbol comes from the QR crate (no cryptography),
//! and the fingerprint from the session client.
//!
//! Also the session picker's view of a paired daemon ([`picker_daemon`],
//! from the local daemon's `KnownDaemons`, 7.3 step 5).
//!
//! Secrets: a pasted link or code, a service address and a recovery code
//! cross here only inside `SecretString`/`SecretText`; nothing is logged.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

use crabitty_session_client::{
    ClientError, Connection, DeviceChange, InviteParams, PairTarget, PairedVia, RequestError,
    SecretText, fingerprint,
};
use crabitty_session_proto::msg::{self as m, ErrorCode, InviteVia};

use crate::models::pairing_ui::{
    Answer, BrokerLink, DeviceRole, DeviceRow, FailCode, Failure, Invitation, PairInput, Platform,
    QrModules, Request, RequestKind, RotationState, RotationStep, SecretString, Service,
    ServiceState, ServiceStatus, SyncStatus, clean, short_code,
};
use crate::models::session_picker::KnownDaemon;

/// What the executor says about this device when it pairs (7.9).
#[derive(Clone, Debug)]
pub struct Context {
    /// The device name sent with `PairVia` (at most 64 bytes).
    pub device_name: String,
    /// The platform sent with `PairVia`.
    pub platform: m::Platform,
    /// The user config file `[sync] enabled` is written to (spec 19).
    pub user_config: Option<PathBuf>,
}

impl Context {
    /// This computer: its host name, its platform, the user config file
    /// the loader would read.
    #[must_use]
    pub fn this_device() -> Self {
        Self {
            device_name: host_name(),
            platform: platform(),
            user_config: crabitty_config::Sources::platform_default(None).user,
        }
    }
}

fn platform() -> m::Platform {
    if cfg!(windows) {
        m::Platform::Windows
    } else if cfg!(target_os = "linux") {
        m::Platform::Linux
    } else if cfg!(target_os = "macos") {
        m::Platform::Macos
    } else {
        m::Platform::Other
    }
}

/// This computer's name for a daemon's registry (at most 64 bytes, no
/// control characters); "desktop" when the system names none.
fn host_name() -> String {
    let raw = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .or_else(|_| std::fs::read_to_string("/etc/hostname"))
            .ok()
    };
    let name = clean(raw.as_deref().unwrap_or("").trim(), 64);
    if name.is_empty() {
        "desktop".to_owned()
    } else {
        name
    }
}

// ----------------------------------------------------------------- mapping

fn role_out(r: DeviceRole) -> m::DeviceRole {
    match r {
        DeviceRole::ReadOnly => m::DeviceRole::ReadOnly,
        DeviceRole::ReadWrite => m::DeviceRole::ReadWrite,
        DeviceRole::Admin => m::DeviceRole::Admin,
    }
}

fn role_in(r: m::DeviceRole) -> DeviceRole {
    match r {
        m::DeviceRole::ReadOnly => DeviceRole::ReadOnly,
        m::DeviceRole::ReadWrite => DeviceRole::ReadWrite,
        m::DeviceRole::Admin => DeviceRole::Admin,
    }
}

fn platform_in(p: m::Platform) -> Platform {
    match p {
        m::Platform::Linux => Platform::Linux,
        m::Platform::Windows => Platform::Windows,
        m::Platform::Macos => Platform::Macos,
        m::Platform::Ios => Platform::Ios,
        m::Platform::Android => Platform::Android,
        m::Platform::Other => Platform::Other,
    }
}

fn service_out(s: Service) -> m::ServiceKind {
    match s {
        Service::Relay => m::ServiceKind::Relay,
        Service::Sync => m::ServiceKind::Sync,
        Service::Tunnel => m::ServiceKind::Tunnel,
    }
}

fn state_in(s: m::ServiceState) -> ServiceState {
    match s {
        m::ServiceState::Unconfigured => ServiceState::Unconfigured,
        m::ServiceState::NoGrant => ServiceState::NoGrant,
        m::ServiceState::Ready => ServiceState::Ready,
        m::ServiceState::Renewing => ServiceState::Renewing,
        m::ServiceState::Failed => ServiceState::Failed,
        m::ServiceState::Ending => ServiceState::Ending,
    }
}

fn step_out(s: RotationStep) -> m::RotationStep {
    match s {
        RotationStep::Status => m::RotationStep::Status,
        RotationStep::Begin => m::RotationStep::Begin,
        RotationStep::Switch { force } => m::RotationStep::Switch { force },
    }
}

/// The QR symbol of `uri`, when it fits one (7.2, 7.8).
#[must_use]
pub fn qr_for(uri: &str) -> Option<QrModules> {
    if uri.len() > crabitty_qr::MAX_BYTES {
        return None;
    }
    let q = crabitty_qr::encode(uri.as_bytes()).ok()?;
    let mut dark = Vec::with_capacity(q.size * q.size);
    for y in 0..q.size {
        for x in 0..q.size {
            dark.push(q.get(x, y));
        }
    }
    QrModules::new(q.size, dark)
}

/// A failed request as a page shows it.
#[must_use]
pub fn failure(e: &RequestError) -> Failure {
    let (code, text) = match e {
        RequestError::Unsupported(f) => (FailCode::Unsupported, f.not_granted().to_owned()),
        RequestError::Unpaired => (FailCode::Other, "the connection is not paired".to_owned()),
        RequestError::Invalid(p) => (FailCode::Invalid, p.to_string()),
        RequestError::Answer(p) => (FailCode::Connection, p.to_string()),
        RequestError::Client(c) => client_failure(c),
    };
    Failure {
        code,
        text: clean(&text, 512),
    }
}

fn client_failure(c: &ClientError) -> (FailCode, String) {
    match c {
        ClientError::Daemon { code, message } => (
            match code {
                ErrorCode::Invalid => FailCode::Invalid,
                ErrorCode::Failed => FailCode::Failed,
                ErrorCode::Forbidden => FailCode::Forbidden,
                ErrorCode::Exists => FailCode::Exists,
                ErrorCode::Limited | ErrorCode::Limit => FailCode::Limited,
                ErrorCode::Unsupported => FailCode::Unsupported,
                ErrorCode::NotFound => FailCode::NotFound,
                ErrorCode::Timeout => FailCode::Timeout,
                ErrorCode::Protocol => FailCode::Other,
            },
            message.clone(),
        ),
        ClientError::Timeout => (FailCode::Timeout, String::new()),
        ClientError::Transport(t) => (FailCode::Connection, t.to_string()),
        other => (FailCode::Other, other.to_string()),
    }
}

/// Whether the connection is unusable after `f` (the executor reconnects).
fn broken(f: &Failure) -> bool {
    matches!(f.code, FailCode::Connection | FailCode::Timeout)
}

/// Writes `[sync] enabled = on` to the user config file through the
/// lossless editor (spec 19; the running config watcher applies it).
pub fn set_sync_enabled(path: &Path, on: bool) -> Result<(), String> {
    use crabitty_config::edit::{Edit, EditError, read_config_file, write_user_file};
    let edits = [Edit::set("sync.enabled", on)];
    for _ in 0..2 {
        let f = read_config_file(path).map_err(|e| e.to_string())?;
        match write_user_file(path, f.stamp, &edits) {
            Ok(_) => return Ok(()),
            Err(EditError::Changed) => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("the settings file kept changing; try again".to_owned())
}

/// The event the invitation dialog waits for (supporter-services 15).
const PAIRED_EVENT: &str = "device.paired";

/// The device name of a `device.paired` event's JSON (untrusted,
/// sanitised); `None` for any other event or malformed JSON.
#[must_use]
pub fn paired_name(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if v.get("type")?.as_str()? != PAIRED_EVENT {
        return None;
    }
    let name = v.get("data")?.get("name")?.as_str()?;
    let name = clean(name, 64);
    Some(if name.is_empty() {
        "A device".to_owned()
    } else {
        name
    })
}

/// Runs one request on `conn`.
pub fn run(conn: &mut Connection, ctx: &Context, r: Request) -> Answer {
    let kind = r.kind();
    match run_inner(conn, ctx, r) {
        Ok(a) => a,
        Err(e) => Answer::Failed(kind, failure(&e)),
    }
}

fn run_inner(conn: &mut Connection, ctx: &Context, r: Request) -> Result<Answer, RequestError> {
    let kind = r.kind();
    Ok(match r {
        Request::InviteCreate { role, ttl_s } => {
            let inv = conn.invite(InviteParams {
                role: role_out(role),
                ttl_s,
                via: InviteVia {
                    tls: true,
                    broker: true,
                },
                join: false,
            })?;
            let uri = inv.uri.expose();
            let secret = inv.secret.expose();
            let mut prefix = [0u8; 4];
            prefix.copy_from_slice(&inv.inv_id[..4]);
            let mut s16 = [0u8; 16];
            s16.copy_from_slice(&secret[..16]);
            let code = short_code(prefix, &s16);
            s16.fill(0);
            Answer::Invitation(Invitation {
                inv_id: inv.inv_id,
                uri: SecretString::new(uri.to_owned()),
                short_code: code,
                expires_ms: inv.expires_ms,
                qr: qr_for(uri),
                endpoints: inv.endpoints.clone(),
                hosted: inv.broker.is_some(),
            })
        }
        Request::InviteCancel { inv_id } => {
            conn.invite_cancel(inv_id)?;
            Answer::Done(kind)
        }
        Request::Fingerprint => {
            let id = match conn.daemon_info()?.daemon_key_id {
                Some(id) => id,
                None => conn.identity(m::IdentityWhich::Daemon)?.key_id,
            };
            Answer::Fingerprint(fingerprint(&id))
        }
        Request::PairVia {
            target,
            expect_key_id,
        } => {
            let t = match &target {
                PairInput::Uri(u) => PairTarget::Uri(SecretText(u.expose().to_owned())),
                PairInput::ShortCode { endpoint, code } => PairTarget::ShortCode {
                    endpoint: endpoint.clone(),
                    code: SecretText(code.expose().to_owned()),
                },
            };
            let r = conn.pair_via(&t, &ctx.device_name, ctx.platform, expect_key_id);
            // The copy made for the request is overwritten.
            let (PairTarget::Uri(SecretText(s))
            | PairTarget::ShortCode {
                code: SecretText(s),
                ..
            }) = t;
            let mut b = s.into_bytes();
            b.fill(0);
            std::hint::black_box(&b);
            match r? {
                PairedVia::Paired {
                    daemon_key_id,
                    daemon_name,
                    role,
                } => Answer::Paired {
                    fingerprint: fingerprint(&daemon_key_id),
                    name: daemon_name,
                    role: role_in(role),
                },
                PairedVia::Check { daemon_key_id } => Answer::PairCheck {
                    key_id: daemon_key_id,
                    fingerprint: fingerprint(&daemon_key_id),
                },
            }
        }
        Request::ListDevices => Answer::Devices(
            conn.devices()?
                .into_iter()
                .map(|d| DeviceRow {
                    key_id: d.key_id,
                    name: d.name,
                    platform: platform_in(d.platform),
                    role: role_in(d.role),
                    added_ms: d.added_ms,
                    expires_ms: d.expires_ms,
                    last_seen_ms: d.last_seen_ms,
                    push: d.push,
                    this_device: d.this_device,
                })
                .collect(),
        ),
        Request::WatchPaired => {
            conn.watch_events(vec![PAIRED_EVENT.to_owned()])
                .map_err(RequestError::from)?;
            Answer::Done(kind)
        }
        Request::NextPaired { wait_ms } => {
            let until =
                std::time::Instant::now() + std::time::Duration::from_millis(u64::from(wait_ms));
            loop {
                let left = until.saturating_duration_since(std::time::Instant::now());
                match conn.next_event(left).map_err(RequestError::from)? {
                    Some(json) => {
                        if let Some(name) = paired_name(&json) {
                            break Answer::DevicePaired { name };
                        }
                    }
                    None => break Answer::Done(kind),
                }
            }
        }
        Request::RenameDevice { key_id, name } => {
            conn.device_set(
                key_id,
                DeviceChange {
                    name: Some(name),
                    ..DeviceChange::default()
                },
            )?;
            Answer::Done(kind)
        }
        Request::SetRole { key_id, role } => {
            conn.device_set(
                key_id,
                DeviceChange {
                    role: Some(role_out(role)),
                    ..DeviceChange::default()
                },
            )?;
            Answer::Done(kind)
        }
        Request::Revoke { key_id } => {
            conn.revoke(key_id)?;
            Answer::Done(kind)
        }
        Request::Rotation(step) => {
            let r = conn.rotate_daemon_key(step_out(step))?;
            Answer::Rotation(RotationState {
                current: fingerprint(&r.current_key_id),
                next: r.next_key_id.as_ref().map(fingerprint),
                announced_ms: r.announced_ms,
                acked: r.acked,
                devices: r.devices,
                due: r.due,
            })
        }
        Request::ServiceStatus(s) => {
            let st = conn.service_status(service_out(s))?;
            Answer::Service(
                s,
                ServiceStatus {
                    url_redacted: st.url_redacted,
                    grant_exp_ms: st.grant_exp_ms,
                    state: state_in(st.state),
                    reason: st.reason,
                },
            )
        }
        Request::ServiceSet { service, url } => {
            conn.service_set(service_out(service), url.expose())?;
            Answer::Done(kind)
        }
        Request::ServiceClear(s) => {
            conn.service_clear(service_out(s))?;
            Answer::Done(kind)
        }
        Request::SyncStatus => {
            let s = conn.sync_status()?;
            Answer::Sync(SyncStatus {
                enabled: s.enabled,
                epoch: s.epoch,
                blobs: s.blobs,
                last_sync_ms: s.last_sync_ms,
                conflicts: s.conflicts,
                error: s.error,
            })
        }
        Request::SyncEnable(on) => sync_enable(ctx, on),
        Request::SyncNow => {
            conn.sync_now()?;
            Answer::Done(kind)
        }
        Request::SyncRotate => {
            conn.sync_rotate()?;
            Answer::Done(kind)
        }
        Request::SyncRecovery => {
            let c = conn.sync_recovery()?;
            Answer::RecoveryCode(SecretString::new(c.expose().to_owned()))
        }
        Request::SyncInvite => {
            let uri = conn.sync_invite()?;
            Answer::SyncInvite {
                qr: qr_for(uri.expose()),
                uri: SecretString::new(uri.expose().to_owned()),
            }
        }
        Request::BrokerStatus => Answer::Broker(broker_link(&conn.broker_link_status()?)),
    })
}

/// The Tunnel service link as the services page shows it (8.6, 9.4).
#[must_use]
pub fn broker_link(s: &crabitty_session_client::BrokerLinkStatus) -> BrokerLink {
    BrokerLink {
        state: match &s.state {
            m::BrokerState::Off => "off".to_owned(),
            m::BrokerState::Connecting => "connecting".to_owned(),
            m::BrokerState::Registered { .. } => "registered".to_owned(),
            m::BrokerState::NeedsGrant => "waiting for access from the service".to_owned(),
            m::BrokerState::Refused { reason, limit } => match limit {
                Some(l) => format!("refused: \u{201c}{reason}\u{201d} (limit {l})"),
                None => format!("refused: \u{201c}{reason}\u{201d}"),
            },
        },
        limits: s.limits.clone(),
        last_refusal: s.last_refusal.clone(),
        error: s.error.clone(),
    }
}

/// Makes the executor's connection (on its thread).
pub type Connect = Box<dyn FnMut() -> Result<Connection, String> + Send>;

/// Runs a page's requests in order on a worker thread, one connection
/// kept open between them (made again after it broke).
#[derive(Debug)]
pub struct Executor {
    jobs: Sender<Request>,
    answers: Receiver<Answer>,
}

impl Executor {
    /// Starts the worker; `connect` runs on it, `wake` after each answer.
    #[must_use]
    pub fn start(mut connect: Connect, ctx: Context, wake: Option<Box<dyn Fn() + Send>>) -> Self {
        let (jobs, rx) = mpsc::channel::<Request>();
        let (tx, answers) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("manage-pages".into())
            .spawn(move || {
                let mut conn: Option<Connection> = None;
                for r in rx {
                    let kind = r.kind();
                    let a = if let Request::SyncEnable(on) = r {
                        sync_enable(&ctx, on)
                    } else {
                        if conn.is_none() {
                            conn = match connect() {
                                Ok(c) => Some(c),
                                Err(e) => {
                                    let _ = tx.send(Answer::Failed(
                                        kind,
                                        Failure {
                                            code: FailCode::Connection,
                                            text: clean(&e, 512),
                                        },
                                    ));
                                    if let Some(w) = &wake {
                                        w();
                                    }
                                    continue;
                                }
                            };
                        }
                        let c = conn.as_mut().expect("connected above");
                        let a = run(c, &ctx, r);
                        if let Answer::Failed(_, f) = &a
                            && broken(f)
                        {
                            conn = None;
                        }
                        a
                    };
                    if tx.send(a).is_err() {
                        break;
                    }
                    if let Some(w) = &wake {
                        w();
                    }
                }
            });
        Self { jobs, answers }
    }

    /// Queues `r`.
    pub fn send(&self, r: Request) {
        let _ = self.jobs.send(r);
    }

    /// Queues every request of `rs`.
    pub fn send_all(&self, rs: Vec<Request>) {
        for r in rs {
            self.send(r);
        }
    }

    /// The answers that arrived since the last call.
    #[must_use]
    pub fn answers(&self) -> Vec<Answer> {
        self.answers.try_iter().collect()
    }
}

/// [`Request::SyncEnable`]: a settings file write, no daemon needed.
fn sync_enable(ctx: &Context, on: bool) -> Answer {
    let kind = RequestKind::SyncEnable;
    let failed = |text: String| {
        Answer::Failed(
            kind,
            Failure {
                code: FailCode::Failed,
                text: clean(&text, 512),
            },
        )
    };
    match &ctx.user_config {
        Some(p) => match set_sync_enabled(p, on) {
            Ok(()) => Answer::Done(kind),
            Err(e) => failed(e),
        },
        None => failed("no user settings file on this platform".to_owned()),
    }
}

// ----------------------------------------------------------- known daemons

/// What a `Dial` to a paired daemon needs beyond `KnownDaemonsReply`
/// (mobile spec 18.2 carries no key and no routing id): the pinned key,
/// the routing id and the key the daemon presented when its key changed,
/// read from the local daemon's known-daemons file (`<state>/device/
/// daemons.json`, the pairing crate's `WIRE.md` layout). The local daemon
/// owns the file; this is a reader only, and an entry whose key does not
/// hash to its id is left out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownPins {
    /// The key id.
    pub key_id: [u8; 16],
    /// The pinned key (65-byte SEC1 point).
    pub key: Vec<u8>,
    /// The hosted route's routing id.
    pub routing_id: Option<[u8; 16]>,
    /// The key presented when the daemon's key changed, if recorded.
    pub presented: Option<[u8; 16]>,
}

/// A paired daemon: the local daemon's answer joined with its pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    /// The `KnownDaemons` entry (texts sanitised by the session client).
    pub info: m::KnownDaemonInfo,
    /// Its pins from the file (`None`: not readable; it cannot be dialled).
    pub pins: Option<KnownPins>,
}

impl Paired {
    /// The `Dial` target of its first direct endpoint.
    #[must_use]
    pub fn direct(&self) -> Option<m::DialTarget> {
        let pins = self.pins.as_ref()?;
        self.info.endpoints.first().map(|e| m::DialTarget::Tls {
            addr: e.clone(),
            daemon_key: pins.key.clone(),
        })
    }

    /// The `Dial` target of its hosted route (an empty ticket: the local
    /// daemon uses the one it keeps).
    #[must_use]
    pub fn hosted(&self) -> Option<m::DialTarget> {
        let pins = self.pins.as_ref()?;
        Some(m::DialTarget::Broker {
            url: self.info.broker_url.clone()?,
            routing_id: pins.routing_id?,
            daemon_key: pins.key.clone(),
            ticket: Vec::new(),
        })
    }
}

/// The known-daemons file: `<state>/device/daemons.json`.
#[must_use]
pub fn known_daemons_path() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state.join("device").join("daemons.json"))
}

/// The largest `daemons.json` read.
pub const KNOWN_DAEMONS_MAX: u64 = 1 << 20;

fn b64url(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut n) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((acc >> n) as u8);
        }
    }
    Some(out)
}

fn hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Parses `daemons.json` for the pins of each entry.
pub fn parse_known_pins(text: &str) -> Result<Vec<KnownPins>, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "the known-daemons file is damaged".to_owned())?;
    if v.get("v").and_then(serde_json::Value::as_u64) != Some(1) {
        return Err("the known-daemons file has an unknown version".to_owned());
    }
    let list = v
        .get("daemons")
        .and_then(serde_json::Value::as_array)
        .ok_or("the known-daemons file is damaged")?;
    let mut out = Vec::new();
    for d in list.iter().take(256) {
        let s = |k: &str| d.get(k).and_then(serde_json::Value::as_str);
        let (Some(key), Some(key_id)) = (s("key").and_then(b64url), s("key_id").and_then(hex16))
        else {
            continue;
        };
        if key.len() != 65 || crabitty_session_client::key_id(&key) != key_id {
            continue;
        }
        out.push(KnownPins {
            key_id,
            key,
            routing_id: d
                .get("broker")
                .and_then(|b| b.get("routing_id"))
                .and_then(serde_json::Value::as_str)
                .and_then(hex16),
            presented: d
                .get("key_changed")
                .and_then(|c| c.get("presented_key_id"))
                .and_then(serde_json::Value::as_str)
                .and_then(hex16),
        });
    }
    Ok(out)
}

/// Reads the pins at `path`: a missing file is an empty list; a link, a
/// non-regular, foreign-readable or oversized file is refused (the file
/// discipline of 17, as a reader).
pub fn read_known_pins(path: &Path) -> Result<Vec<KnownPins>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("the known-daemons file cannot be read".to_owned()),
    };
    if !meta.file_type().is_file() || meta.len() > KNOWN_DAEMONS_MAX {
        return Err("the known-daemons file is not a plain file of ours".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.mode() & 0o077 != 0 {
            return Err("the known-daemons file is readable by others".to_owned());
        }
    }
    let bytes = std::fs::read(path).map_err(|_| "the known-daemons file cannot be read")?;
    if bytes.len() as u64 > KNOWN_DAEMONS_MAX {
        return Err("the known-daemons file is too large".to_owned());
    }
    let text = String::from_utf8(bytes).map_err(|_| "the known-daemons file is damaged")?;
    parse_known_pins(&text)
}

/// Joins the local daemon's answer with the file's pins.
#[must_use]
pub fn join_paired(infos: Vec<m::KnownDaemonInfo>, pins: &[KnownPins]) -> Vec<Paired> {
    infos
        .into_iter()
        .map(|info| Paired {
            pins: pins.iter().find(|p| p.key_id == info.key_id).cloned(),
            info,
        })
        .collect()
}

/// A paired daemon as the session picker shows it (supporter-services
/// 6.5, 15 "Connect"): fingerprints computed here (the core holds no
/// hash); the presented key's fingerprint when the file recorded it.
#[must_use]
pub fn picker_daemon(p: &Paired) -> KnownDaemon {
    let k = &p.info;
    KnownDaemon {
        key_id: k.key_id,
        name: clean(&k.name, 255),
        endpoints: k.endpoints.iter().take(4).map(|e| clean(e, 255)).collect(),
        hosted: p.hosted().is_some(),
        role: match k.role {
            m::DeviceRole::ReadOnly => "read-only",
            m::DeviceRole::ReadWrite => "read-write",
            m::DeviceRole::Admin => "admin",
        }
        .to_owned(),
        fingerprint: fingerprint(&k.key_id),
        key_changed: k.key_changed.then(|| {
            p.pins
                .as_ref()
                .and_then(|x| x.presented)
                .map(|x| fingerprint(&x))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_for_fits_and_reads_back() {
        let uri = format!(
            "{}:v1?d=AAAAAAAAAAAAAAAAAAAAAA",
            crabitty_brand::PAIR_URI_SCHEME
        );
        let q = qr_for(&uri).expect("fits");
        let mut m = crabitty_qr::QrMatrix::new(q.size());
        for y in 0..q.size() {
            for x in 0..q.size() {
                m.set(x, y, q.get(x, y));
            }
        }
        assert_eq!(crabitty_qr::read::data(&m).expect("reads"), uri.as_bytes());
        assert!(qr_for(&"x".repeat(crabitty_qr::MAX_BYTES + 1)).is_none());
    }

    #[test]
    fn fingerprint_shape() {
        let f = fingerprint(&[0; 16]);
        assert_eq!(f, "SHA256:AAAAAAAAAAAAAAAAAAAAAA");
    }

    #[test]
    fn picker_daemons_join_the_answer_with_the_file() {
        let mut key = vec![4u8];
        key.extend((0..64).map(|i| i as u8));
        let id = crabitty_session_client::key_id(&key);
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let json = format!(
            r#"{{"v":1,"daemons":[
              {{"key":"{k}","key_id":"{id}","next_key":null,"name":"server","endpoints":["192.0.2.1:7000"],
                "broker":{{"url":"https://broker.example","routing_id":"{rid}"}},"role":"admin","notify_epoch":1,
                "key_changed":{{"presented_key_id":"{p}","at_ms":5}}}},
              {{"key":"{k}","key_id":"00000000000000000000000000000000","next_key":null,"name":"forged",
                "endpoints":[],"broker":null,"role":"admin","notify_epoch":1}}]}}"#,
            k = b64(&key),
            id = hex(&id),
            rid = hex(&[3; 16]),
            p = hex(&[7; 16]),
        );
        let pins = parse_known_pins(&json).expect("parses");
        assert_eq!(
            pins.len(),
            1,
            "the entry whose id does not match is left out"
        );
        assert!(parse_known_pins("{\"v\":2,\"daemons\":[]}").is_err());
        let info = m::KnownDaemonInfo {
            key_id: id,
            name: "server".into(),
            endpoints: vec!["192.0.2.1:7000".into()],
            broker_url: Some("https://broker.example".into()),
            role: m::DeviceRole::Admin,
            notify_epoch: 1,
            rotating: false,
            key_changed: true,
            ticket_exp_ms: None,
        };
        let joined = join_paired(vec![info.clone()], &pins);
        let d = picker_daemon(&joined[0]);
        assert_eq!(d.fingerprint, fingerprint(&id));
        assert_eq!(d.key_changed, Some(Some(fingerprint(&[7; 16]))));
        assert!(d.hosted);
        assert!(matches!(
            joined[0].hosted(),
            Some(m::DialTarget::Broker { routing_id, ref ticket, .. }) if routing_id == [3; 16] && ticket.is_empty()
        ));
        // Without the file's pins: listed, not dialled.
        let lone = join_paired(vec![info], &[]);
        assert!(lone[0].direct().is_none() && lone[0].hosted().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn known_pins_file_discipline() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("gui6-known-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let p = dir.join("daemons.json");
        assert_eq!(read_known_pins(&p), Ok(Vec::new()));
        std::fs::write(&p, "{\"v\":1,\"daemons\":[]}").expect("write");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).expect("mode");
        assert!(read_known_pins(&p).is_err());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).expect("mode");
        assert_eq!(read_known_pins(&p), Ok(Vec::new()));
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&p, &link).expect("link");
        assert!(read_known_pins(&link).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn b64(b: &[u8]) -> String {
        let a = URL_SAFE;
        let mut out = String::new();
        for c in b.chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for i in 0..=c.len() {
                out.push(char::from(a[((n >> (18 - 6 * i)) & 63) as usize]));
            }
        }
        out
    }

    const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    #[test]
    fn sync_enable_writes_the_setting() {
        let dir = std::env::temp_dir().join(format!("gui6-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let p = dir.join("config.toml");
        std::fs::write(&p, "# mine\n[window]\npadding = 2\n").expect("write");
        set_sync_enabled(&p, true).expect("writes");
        let t = std::fs::read_to_string(&p).expect("read");
        assert!(t.starts_with("# mine\n"), "{t}");
        assert!(t.contains("enabled = true"), "{t}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
