//! The pairing dialogs and the vocabulary every Phase 6 page shares
//! (`docs/specs/supporter-services.md` 7, 7.6, 7.8, 7.9, 15; WP-GUI6).
//!
//! The four desktop pages (pairing here, devices in `devices_ui`, services
//! in `services_page`, sync in `sync_page`) are toolkit-independent models:
//! each implements [`Page`], describes itself as a [`PageView`] (plain items
//! a shell draws with its own widgets) and asks for daemon work as
//! [`Request`]s. The shell's executor runs the requests on a worker thread
//! over the session client (the GUI links no pairing, TLS or cryptography
//! crate: spec 3.5, 13.2) and hands back [`Answer`]s. Nothing here does I/O,
//! starts a thread or reads a clock: times come in as `now_ms` (wall clock,
//! Unix milliseconds).
//!
//! **Pair a device** ([`InviteDialog`], 7.1, 7.5, 15): an admin's
//! `InviteCreate`, the QR drawn from the matrix the executor encoded with
//! the QR crate (only when the URI fits it, 7.2), the URI with a copy
//! button, the short code (7.6) and this host's key fingerprint beneath, a
//! countdown, and the dialog closes when the daemon raises `device.paired`
//! (15: it subscribes before the invitation is made). A daemon without an
//! event bus is polled with `DevicesList` instead.
//!
//! **Pair with a host** ([`PairHostDialog`], 7.9): this desktop pairs
//! through its local daemon with `PairVia`. A pasted link pins the host's
//! key by the id it carries; a short code and an address first fetch the
//! key the host presents ([`Answer::PairCheck`], nothing sent to the host),
//! show its fingerprint for the user to compare with the one the host
//! shows, and only on the user's confirmation ask again with that key id:
//! the local daemon sends the proof only then.
//!
//! Secrets (a pasted link or code, a typed service address that may carry
//! a credential, a recovery code) travel in [`SecretString`], whose `Debug`
//! shows the length only and whose bytes are overwritten when dropped. The
//! only secrets a page ever shows are the invitation's link and short code
//! (to the inviting admin) and the sync recovery code (once, on request).

use std::sync::{Arc, OnceLock};

/// A daemon or device key id (the first 16 bytes of the SHA-256 of the
/// SEC1 point, 7.2).
pub type KeyId = [u8; 16];

// ------------------------------------------------------------------ secrets

/// Secret text: `Debug` shows its length only, and its bytes are
/// overwritten when it is dropped (best effort: copies the toolkit made of
/// a typed value are the toolkit's).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps `s`.
    #[must_use]
    pub fn new(s: String) -> Self {
        Self(s)
    }

    /// The text, for the one place that needs it (the executor's request,
    /// or the widget that shows an invitation or a recovery code).
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Nothing typed (whitespace only counts as nothing).
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} secret bytes>", self.0.len())
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

// ----------------------------------------------------------- roles, kinds

/// A paired device's role in a daemon's registry (spec 4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeviceRole {
    /// Watches, history, notifications.
    ReadOnly,
    /// Also input, intents and plugin channels.
    ReadWrite,
    /// Also invitations, the registry, keys, services and secrets.
    Admin,
}

impl DeviceRole {
    /// Every role, in the order a choice lists them.
    pub const ALL: [Self; 3] = [Self::ReadOnly, Self::ReadWrite, Self::Admin];

    /// What a page shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read-only",
            Self::ReadWrite => "Read-write",
            Self::Admin => "Admin",
        }
    }

    /// Its index in [`DeviceRole::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::ReadOnly => 0,
            Self::ReadWrite => 1,
            Self::Admin => 2,
        }
    }
}

/// A device's platform (spec 4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    /// Linux.
    Linux,
    /// Windows.
    Windows,
    /// macOS.
    Macos,
    /// iOS.
    Ios,
    /// Android.
    Android,
    /// Anything else.
    Other,
}

impl Platform {
    /// What a page shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Linux => "Linux",
            Self::Windows => "Windows",
            Self::Macos => "macOS",
            Self::Ios => "iOS",
            Self::Android => "Android",
            Self::Other => "other",
        }
    }
}

/// A hosted service (spec 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Service {
    /// The relay.
    Relay,
    /// Settings sync.
    Sync,
    /// The broker (the hosted channel).
    Tunnel,
}

impl Service {
    /// Every service, in page order.
    pub const ALL: [Self; 3] = [Self::Relay, Self::Sync, Self::Tunnel];

    /// What a page shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Relay => "Relay",
            Self::Sync => "Settings sync",
            Self::Tunnel => "Tunnel service",
        }
    }
}

/// A step of the daemon key rotation (spec 7.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotationStep {
    /// Report.
    Status,
    /// Create the next key and announce it.
    Begin,
    /// Switch to it (`force`: before every device acknowledged).
    Switch {
        /// Switch anyway.
        force: bool,
    },
}

// --------------------------------------------------------------------- QR

/// A QR symbol's modules, as the QR crate encoded them (the executor
/// encodes; the core links no QR crate). Drawn dark on light whatever the
/// theme, with a quiet zone of four modules (spec 7.8).
#[derive(Clone, PartialEq, Eq)]
pub struct QrModules {
    size: usize,
    dark: Vec<bool>,
}

impl std::fmt::Debug for QrModules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The modules encode the invitation's secret.
        write!(f, "QrModules({}x{})", self.size, self.size)
    }
}

impl QrModules {
    /// The quiet zone, in modules (spec 7.8).
    pub const QUIET: usize = 4;

    /// `size × size` modules, row-major (`dark[y * size + x]`); `None`
    /// unless the side is a QR side (21 to 117, 21 + 4k).
    #[must_use]
    pub fn new(size: usize, dark: Vec<bool>) -> Option<Self> {
        let side_ok = (21..=117).contains(&size) && (size - 21).is_multiple_of(4);
        (side_ok && dark.len() == size * size).then_some(Self { size, dark })
    }

    /// Modules per side, without the quiet zone.
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Whether module (`x`, `y`) is dark (outside the symbol: light).
    #[must_use]
    pub fn get(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.dark[y * self.size + x]
    }

    /// Modules per side with the quiet zone.
    #[must_use]
    pub fn side(&self) -> usize {
        self.size + 2 * Self::QUIET
    }

    /// The largest whole module size in pixels that fits `avail_px`, at
    /// least 1 (whole pixels keep every module edge sharp for a camera).
    #[must_use]
    pub fn module_px(&self, avail_px: u32) -> u32 {
        let side = u32::try_from(self.side()).unwrap_or(u32::MAX);
        (avail_px / side).max(1)
    }

    /// The dark rectangles `[x, y, w, h]` in pixels for modules of
    /// `module_px`, the quiet zone included (the drawing's origin is the
    /// light square's corner, `side() * module_px` wide), adjacent dark
    /// modules of a row merged into one rectangle.
    #[must_use]
    pub fn dark_rects(&self, module_px: u32) -> Vec<[u32; 4]> {
        let m = module_px.max(1);
        let q = u32::try_from(Self::QUIET).unwrap_or(4);
        let mut out = Vec::new();
        for y in 0..self.size {
            let mut x = 0;
            while x < self.size {
                if !self.get(x, y) {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < self.size && self.get(x, y) {
                    x += 1;
                }
                let (sx, len, yy) = (to_u32(start), to_u32(x - start), to_u32(y));
                out.push([(sx + q) * m, (yy + q) * m, len * m, m]);
            }
        }
        out
    }
}

fn to_u32(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

// ------------------------------------------------------- view vocabulary

/// Names an interactive item of a page; the page gives the meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(pub u32);

impl ItemId {
    /// The id of row `index` of the family `base` (a family is a multiple
    /// of 1 000).
    #[must_use]
    pub const fn row(base: u32, index: usize) -> Self {
        // A page has far fewer than 1 000 rows (the registry holds 64).
        Self(base + (index as u32 % 1000))
    }

    /// `(family, index)` of a row id.
    #[must_use]
    pub const fn split(self) -> (u32, usize) {
        (self.0 / 1000 * 1000, (self.0 % 1000) as usize)
    }
}

/// How a button looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Plain.
    Normal,
    /// The expected next step.
    Suggested,
    /// Revokes, removes or makes others pair again.
    Destructive,
}

/// A button.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    /// Id.
    pub id: ItemId,
    /// Label.
    pub label: String,
    /// It can be pressed.
    pub enabled: bool,
    /// Look.
    pub tone: Tone,
}

impl Button {
    /// An enabled button.
    #[must_use]
    pub fn new(id: ItemId, label: &str, tone: Tone) -> Self {
        Self {
            id,
            label: label.to_owned(),
            enabled: true,
            tone,
        }
    }

    /// Enabled when `on`.
    #[must_use]
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
}

/// One element of a page, top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A section heading.
    Heading(String),
    /// A paragraph.
    Text(String),
    /// Text to compare or copy character by character (a fingerprint),
    /// drawn in a fixed-width font and selectable.
    Mono(String),
    /// An error or a refusal.
    Error(String),
    /// A secret the user must see (an invitation's link or short code, a
    /// recovery code): selectable, with a copy button that has this id.
    Reveal {
        /// The copy button's id.
        id: ItemId,
        /// Caption.
        label: String,
        /// The secret.
        value: SecretString,
    },
    /// A QR symbol (drawn dark on light, quiet zone included).
    Qr(QrModules),
    /// A text field; edits arrive through [`Page::edit`].
    Field {
        /// Id.
        id: ItemId,
        /// Caption.
        label: String,
        /// Current value (for a secret field, the shell shows dots).
        value: SecretString,
        /// Hide what is typed.
        secret: bool,
    },
    /// One of a few options; choices arrive through [`Page::choose`].
    Choice {
        /// Id.
        id: ItemId,
        /// Caption.
        label: String,
        /// Options.
        options: Vec<String>,
        /// The selected option.
        selected: usize,
    },
    /// A row of buttons.
    Buttons(Vec<Button>),
    /// A list row (a device): title, detail line and the row's own items
    /// (buttons, a role choice, a rename field).
    Row {
        /// Title.
        title: String,
        /// Detail.
        detail: String,
        /// The row's controls.
        controls: Vec<Item>,
    },
}

/// A question the shell asks before going on (a revocation, a forced key
/// switch, showing a recovery code).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirm {
    /// The question.
    pub text: String,
    /// The accepting button's label.
    pub accept: String,
    /// The accepting button is destructive.
    pub destructive: bool,
}

/// What a page shows now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageView {
    /// The window title.
    pub title: String,
    /// The items.
    pub items: Vec<Item>,
    /// A pending question: answered with [`Page::confirm`].
    pub confirm: Option<Confirm>,
}

impl PageView {
    /// The view with every field's value blanked: what a shell compares
    /// to decide whether to rebuild its widgets (typing into a field
    /// changes no widget; the toolkit holds the text).
    #[must_use]
    pub fn without_values(&self) -> Self {
        fn blank(items: &[Item]) -> Vec<Item> {
            items
                .iter()
                .map(|i| match i {
                    Item::Field {
                        id, label, secret, ..
                    } => Item::Field {
                        id: *id,
                        label: label.clone(),
                        value: SecretString::default(),
                        secret: *secret,
                    },
                    Item::Row {
                        title,
                        detail,
                        controls,
                    } => Item::Row {
                        title: title.clone(),
                        detail: detail.clone(),
                        controls: blank(controls),
                    },
                    other => other.clone(),
                })
                .collect()
        }
        Self {
            title: self.title.clone(),
            items: blank(&self.items),
            confirm: self.confirm.clone(),
        }
    }

    /// Every button of the view, rows included.
    #[must_use]
    pub fn buttons(&self) -> Vec<&Button> {
        fn walk<'a>(items: &'a [Item], out: &mut Vec<&'a Button>) {
            for i in items {
                match i {
                    Item::Buttons(bs) => out.extend(bs.iter()),
                    Item::Row { controls, .. } => walk(controls, out),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.items, &mut out);
        out
    }
}

// --------------------------------------------------------------- requests

/// What [`PairHostDialog`] pairs with (7.9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairInput {
    /// A pasted pairing link (whitespace around it trimmed, 7.6).
    Uri(SecretString),
    /// A typed short code and the host's address.
    ShortCode {
        /// `ip:port`, `[ipv6]:port` or `host:port`.
        endpoint: String,
        /// The short code.
        code: SecretString,
    },
}

/// Daemon work a page asks for; the shell's executor runs it and answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// `InviteCreate` (7.1).
    InviteCreate {
        /// The offered role.
        role: DeviceRole,
        /// Lifetime (30 to 600 s).
        ttl_s: u32,
    },
    /// `InviteCancel`.
    InviteCancel {
        /// The invitation.
        inv_id: KeyId,
    },
    /// The daemon's key fingerprint (`DaemonInfo`, 7.6).
    Fingerprint,
    /// `PairVia` to the local daemon (7.9).
    PairVia {
        /// What to pair with.
        target: PairInput,
        /// The key id the user confirmed (short form, second step).
        expect_key_id: Option<KeyId>,
    },
    /// `DevicesList`.
    ListDevices,
    /// Subscribe to the daemon's `device.paired` events (15), waiting for
    /// its answer.
    WatchPaired,
    /// Wait up to `wait_ms` for a `device.paired` event on the
    /// subscription [`Request::WatchPaired`] made; answers
    /// [`Answer::DevicePaired`], or `Done` when none arrived.
    NextPaired {
        /// How long to wait (the executor is busy meanwhile: keep it short).
        wait_ms: u32,
    },
    /// `DeviceSet` with a new name.
    RenameDevice {
        /// Device.
        key_id: KeyId,
        /// Name (at most 64 bytes).
        name: String,
    },
    /// `DeviceSet` with a new role.
    SetRole {
        /// Device.
        key_id: KeyId,
        /// Role.
        role: DeviceRole,
    },
    /// `DeviceRevoke`.
    Revoke {
        /// Device.
        key_id: KeyId,
    },
    /// `RotateDaemonKey` (7.7).
    Rotation(RotationStep),
    /// `ServiceStatus`.
    ServiceStatus(Service),
    /// `ServiceSet` (the URL may carry a credential).
    ServiceSet {
        /// Service.
        service: Service,
        /// URL.
        url: SecretString,
    },
    /// `ServiceClear`.
    ServiceClear(Service),
    /// `SyncStatus`.
    SyncStatus,
    /// `[sync] enabled` in the user's configuration (spec 19).
    SyncEnable(bool),
    /// `SyncNow`.
    SyncNow,
    /// `SyncRotate`.
    SyncRotate,
    /// `SyncRecovery`.
    SyncRecovery,
    /// `SyncInvite` (11.3): a re-join link for another device.
    SyncInvite,
    /// `BrokerLinkStatus` (8.6, 9.4): the Tunnel service link's state.
    BrokerStatus,
}

/// A request without its arguments, for [`Answer::Done`] and
/// [`Answer::Failed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    /// [`Request::InviteCreate`].
    InviteCreate,
    /// [`Request::InviteCancel`].
    InviteCancel,
    /// [`Request::Fingerprint`].
    Fingerprint,
    /// [`Request::PairVia`].
    PairVia,
    /// [`Request::ListDevices`].
    ListDevices,
    /// [`Request::WatchPaired`].
    WatchPaired,
    /// [`Request::NextPaired`].
    NextPaired,
    /// [`Request::RenameDevice`].
    RenameDevice,
    /// [`Request::SetRole`].
    SetRole,
    /// [`Request::Revoke`].
    Revoke,
    /// [`Request::Rotation`].
    Rotation,
    /// [`Request::ServiceStatus`].
    ServiceStatus(Service),
    /// [`Request::ServiceSet`].
    ServiceSet(Service),
    /// [`Request::ServiceClear`].
    ServiceClear(Service),
    /// [`Request::SyncStatus`].
    SyncStatus,
    /// [`Request::SyncEnable`].
    SyncEnable,
    /// [`Request::SyncNow`].
    SyncNow,
    /// [`Request::SyncRotate`].
    SyncRotate,
    /// [`Request::SyncRecovery`].
    SyncRecovery,
    /// [`Request::SyncInvite`].
    SyncInvite,
    /// [`Request::BrokerStatus`].
    BrokerStatus,
}

impl Request {
    /// The request's kind.
    #[must_use]
    pub fn kind(&self) -> RequestKind {
        match self {
            Self::InviteCreate { .. } => RequestKind::InviteCreate,
            Self::InviteCancel { .. } => RequestKind::InviteCancel,
            Self::Fingerprint => RequestKind::Fingerprint,
            Self::PairVia { .. } => RequestKind::PairVia,
            Self::ListDevices => RequestKind::ListDevices,
            Self::WatchPaired => RequestKind::WatchPaired,
            Self::NextPaired { .. } => RequestKind::NextPaired,
            Self::RenameDevice { .. } => RequestKind::RenameDevice,
            Self::SetRole { .. } => RequestKind::SetRole,
            Self::Revoke { .. } => RequestKind::Revoke,
            Self::Rotation(_) => RequestKind::Rotation,
            Self::ServiceStatus(s) => RequestKind::ServiceStatus(*s),
            Self::ServiceSet { service, .. } => RequestKind::ServiceSet(*service),
            Self::ServiceClear(s) => RequestKind::ServiceClear(*s),
            Self::SyncStatus => RequestKind::SyncStatus,
            Self::SyncEnable(_) => RequestKind::SyncEnable,
            Self::SyncNow => RequestKind::SyncNow,
            Self::SyncRotate => RequestKind::SyncRotate,
            Self::SyncRecovery => RequestKind::SyncRecovery,
            Self::SyncInvite => RequestKind::SyncInvite,
            Self::BrokerStatus => RequestKind::BrokerStatus,
        }
    }
}

// ---------------------------------------------------------------- answers

/// An invitation as the inviting page shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invitation {
    /// Id (for `InviteCancel`).
    pub inv_id: KeyId,
    /// The pairing URI (a secret).
    pub uri: SecretString,
    /// The short code of 7.6 ([`short_code`]; a secret).
    pub short_code: SecretString,
    /// Expiry (the daemon's clock, ms).
    pub expires_ms: u64,
    /// The QR symbol, when the URI fits one (7.2).
    pub qr: Option<QrModules>,
    /// Direct endpoints offered.
    pub endpoints: Vec<String>,
    /// A broker route is offered.
    pub hosted: bool,
}

/// One registry entry (`DeviceInfo`, 4.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRow {
    /// Key id.
    pub key_id: KeyId,
    /// Name (untrusted; sanitised by the client).
    pub name: String,
    /// Platform.
    pub platform: Platform,
    /// Role.
    pub role: DeviceRole,
    /// Added (ms).
    pub added_ms: u64,
    /// Expiry, if any (ms).
    pub expires_ms: Option<u64>,
    /// Last seen, if ever (ms).
    pub last_seen_ms: Option<u64>,
    /// It has an enabled push target.
    pub push: bool,
    /// The asking connection's own device.
    pub this_device: bool,
}

/// The daemon key rotation's state (`DaemonKeyRotation`, 7.7), with the
/// fingerprints the executor computed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotationState {
    /// The fingerprint of the key the daemon presents now.
    pub current: String,
    /// The announced next key's fingerprint, while a rotation runs.
    pub next: Option<String>,
    /// When it was announced (ms).
    pub announced_ms: Option<u64>,
    /// Devices that acknowledged it.
    pub acked: u32,
    /// Registered devices.
    pub devices: u32,
    /// The switch may happen now.
    pub due: bool,
}

/// A service's state on the daemon (9.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    /// No URL configured.
    Unconfigured,
    /// A URL but no credential and no deposited grant.
    NoGrant,
    /// A valid grant.
    Ready,
    /// Renewing.
    Renewing,
    /// The last request failed.
    Failed,
    /// The service said it ended for this subject (9.8).
    Ending,
}

/// `ServiceStatusReply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    /// The URL with its credential redacted.
    pub url_redacted: String,
    /// The grant's expiry (ms).
    pub grant_exp_ms: Option<u64>,
    /// State.
    pub state: ServiceState,
    /// The service's last reason (sanitised).
    pub reason: Option<String>,
}

/// The Tunnel service link of a daemon (`BrokerLinkStatusReply`; 8.6,
/// 9.4): texts sanitised by the session client. Limits are shown as the
/// service named them, never interpreted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrokerLink {
    /// The link's state in words.
    pub state: String,
    /// Named limits and their values.
    pub limits: Vec<(String, u64)>,
    /// The latest refusal that did not end the registration, with its
    /// named limit.
    pub last_refusal: Option<(String, Option<String>)>,
    /// Why the link does not run as configured.
    pub error: Option<String>,
}

/// `SyncStatusReply`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStatus {
    /// Sync is enabled.
    pub enabled: bool,
    /// The key epoch, when a key is held.
    pub epoch: Option<u32>,
    /// Files tracked.
    pub blobs: u32,
    /// The last successful sync (ms).
    pub last_sync_ms: Option<u64>,
    /// Conflict copies written since the last look.
    pub conflicts: u32,
    /// The last error (sanitised).
    pub error: Option<String>,
}

/// The daemon's error code, or where else a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailCode {
    /// `Error{Invalid}`.
    Invalid,
    /// `Error{Failed}`.
    Failed,
    /// `Error{Forbidden}`.
    Forbidden,
    /// `Error{Exists}`.
    Exists,
    /// `Error{Limited}` or `Error{Limit}`.
    Limited,
    /// `Error{Unsupported}`, or a feature the daemon did not grant.
    Unsupported,
    /// `Error{NotFound}`.
    NotFound,
    /// No answer in time.
    Timeout,
    /// The daemon could not be reached, or the connection broke.
    Connection,
    /// Anything else (a protocol violation, a local refusal).
    Other,
}

/// Why a request failed: the code and a sanitised text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// Code.
    pub code: FailCode,
    /// Text for display.
    pub text: String,
}

/// The executor's answer to a [`Request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// To [`Request::InviteCreate`].
    Invitation(Invitation),
    /// To [`Request::Fingerprint`].
    Fingerprint(String),
    /// To a short-form [`Request::PairVia`] without a key id: compare.
    PairCheck {
        /// The key the host presented.
        key_id: KeyId,
        /// Its fingerprint.
        fingerprint: String,
    },
    /// To [`Request::PairVia`]: paired.
    Paired {
        /// The host's fingerprint.
        fingerprint: String,
        /// Its name.
        name: String,
        /// This device's role there.
        role: DeviceRole,
    },
    /// To [`Request::ListDevices`].
    Devices(Vec<DeviceRow>),
    /// To [`Request::NextPaired`]: a device paired (`device.paired`, 15).
    DevicePaired {
        /// Its name (untrusted; sanitised by the executor).
        name: String,
    },
    /// To [`Request::Rotation`].
    Rotation(RotationState),
    /// To [`Request::ServiceStatus`].
    Service(Service, ServiceStatus),
    /// To [`Request::SyncStatus`].
    Sync(SyncStatus),
    /// To [`Request::SyncRecovery`].
    RecoveryCode(SecretString),
    /// To [`Request::SyncInvite`]: the re-join link (a secret) and its QR
    /// symbol when it fits one.
    SyncInvite {
        /// The link.
        uri: SecretString,
        /// The QR symbol.
        qr: Option<QrModules>,
    },
    /// To [`Request::BrokerStatus`].
    Broker(BrokerLink),
    /// A request that answers `Done`.
    Done(RequestKind),
    /// A failed request.
    Failed(RequestKind, Failure),
}

// ------------------------------------------------------------------- pages

/// A page model a shell hosts in a window of its own.
pub trait Page: Send {
    /// The requests to send when the window opens.
    fn start(&mut self, now_ms: u64) -> Vec<Request>;
    /// What to show now.
    fn view(&self, now_ms: u64) -> PageView;
    /// A field's text changed.
    fn edit(&mut self, id: ItemId, value: &str);
    /// A choice changed.
    fn choose(&mut self, id: ItemId, index: usize) -> Vec<Request>;
    /// A button was pressed (a [`Item::Reveal`]'s copy button is the
    /// shell's own and never arrives here).
    fn activate(&mut self, id: ItemId, now_ms: u64) -> Vec<Request>;
    /// The answer to the pending [`Confirm`].
    fn confirm(&mut self, accepted: bool, now_ms: u64) -> Vec<Request>;
    /// An answer from the executor.
    fn answer(&mut self, a: Answer, now_ms: u64) -> Vec<Request>;
    /// About once a second while the window is open (countdowns, polls).
    fn tick(&mut self, now_ms: u64) -> Vec<Request>;
    /// The window is closing: the last requests (an open invitation is
    /// cancelled).
    fn close(&mut self) -> Vec<Request>;
    /// The page finished; the shell closes its window.
    fn done(&self) -> bool;
}

/// The pages a shell can open (spec 15).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PageKind {
    /// "Pair a device": an invitation of the host's daemon.
    PairDevice,
    /// "Pair with a host": this desktop pairs through its local daemon.
    PairHost,
    /// The devices page.
    Devices,
    /// The services page (desktop only).
    Services,
    /// The sync page.
    Sync,
}

impl PageKind {
    /// Every page.
    pub const ALL: [Self; 5] = [
        Self::PairDevice,
        Self::PairHost,
        Self::Devices,
        Self::Services,
        Self::Sync,
    ];

    /// The page's name in menus and the palette.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PairDevice => "Pair a Device\u{2026}",
            Self::PairHost => "Pair with a Host\u{2026}",
            Self::Devices => "Devices\u{2026}",
            Self::Services => "Services\u{2026}",
            Self::Sync => "Settings Sync\u{2026}",
        }
    }
}

/// A new model for `kind`; `host` labels the daemon the page talks to
/// (the local one, an SSH alias or a paired daemon's name).
#[must_use]
pub fn page(kind: PageKind, host: &str) -> Box<dyn Page> {
    match kind {
        PageKind::PairDevice => Box::new(InviteDialog::new(host)),
        PageKind::PairHost => Box::new(PairHostDialog::new()),
        PageKind::Devices => Box::new(super::devices_ui::DevicesPage::new(host)),
        PageKind::Services => Box::new(super::services_page::ServicesPage::new(host)),
        PageKind::Sync => Box::new(super::sync_page::SyncPage::new()),
    }
}

/// Opens pages: installed by the GUI executable (which owns the toolkit
/// and the executor), used by the window's menus and palette.
pub trait PageOpener: Send + Sync {
    /// Opens `kind` for `host` (`None`: the local daemon). Called on the
    /// shell's UI thread.
    fn open(&self, kind: PageKind, host: Option<String>);
}

static OPENER: OnceLock<Arc<dyn PageOpener>> = OnceLock::new();

/// Installs the process's opener; false when one was installed already.
pub fn install_opener(o: Arc<dyn PageOpener>) -> bool {
    OPENER.set(o).is_ok()
}

/// Opens `kind` through the installed opener; false without one (the
/// launcher's own process, a test).
pub fn open_page(kind: PageKind, host: Option<String>) -> bool {
    match OPENER.get() {
        Some(o) => {
            o.open(kind, host);
            true
        }
        None => false,
    }
}

// ----------------------------------------------------------------- helpers

/// `s` without control characters, cut to `max` bytes at a character
/// boundary (texts from a daemon are sanitised by the client already; a
/// page never trusts that).
#[must_use]
pub fn clean(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// "just now", "5 min ago", "3 h ago", "2 d ago" for `then_ms` seen at
/// `now_ms` (a clock that went back reads as "just now").
#[must_use]
pub fn ago(now_ms: u64, then_ms: u64) -> String {
    let s = now_ms.saturating_sub(then_ms) / 1000;
    match s {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86_400 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

/// "in 40 s", "in 5 min", "in 3 h", "in 6 d", or "now" when past.
#[must_use]
pub fn within(now_ms: u64, at_ms: u64) -> String {
    let s = at_ms.saturating_sub(now_ms) / 1000;
    match s {
        0 => "now".to_owned(),
        1..60 => format!("in {s} s"),
        60..3600 => format!("in {} min", s / 60),
        3600..86_400 => format!("in {} h", s / 3600),
        _ => format!("in {} d", s / 86_400),
    }
}

/// The plain message of a failure, for a page that has nothing better.
#[must_use]
pub fn failure_text(f: &Failure) -> String {
    let what = match f.code {
        FailCode::Forbidden => "Not allowed for this connection",
        FailCode::Unsupported => "The background session service does not offer this",
        FailCode::Timeout => "The background session service did not answer in time",
        FailCode::Connection => "The background session service could not be reached",
        FailCode::Limited => "Too many requests; try again shortly",
        _ => "",
    };
    let detail = clean(&f.text, 512);
    match (what.is_empty(), detail.is_empty()) {
        (true, true) => "The request failed".to_owned(),
        (true, false) => detail,
        (false, true) => what.to_owned(),
        (false, false) => format!("{what}: {detail}"),
    }
}

// -------------------------------------------------------------- short code

/// The 32 data symbols of Crockford's Base32.
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// The check symbols for 32 to 36.
const CHECK_EXTRA: &[u8; 5] = b"*~$=U";
/// Data symbols of a short code (160 bits).
const SHORT_SYMBOLS: usize = 32;

fn symbol_value(c: u8) -> Option<u32> {
    let c = match c.to_ascii_uppercase() {
        b'I' | b'L' => b'1',
        b'O' => b'0',
        c => c,
    };
    CROCKFORD
        .iter()
        .position(|&a| a == c)
        .and_then(|p| u32::try_from(p).ok())
}

/// The short code of 7.6 for an invitation: `inv_id[0..4] ‖ secret[0..16]`
/// in Crockford Base32 (5-bit symbols, most significant first), the
/// mod-37 check symbol last, groups of five joined by hyphens (the format
/// of the pairing crate's `WIRE.md`; equality with its encoder is tested
/// in the GUI crate). A secret.
#[must_use]
pub fn short_code(inv_prefix: [u8; 4], secret16: &[u8; 16]) -> SecretString {
    let mut bytes = [0u8; 20];
    bytes[..4].copy_from_slice(&inv_prefix);
    bytes[4..].copy_from_slice(secret16);
    let mut values = [0u8; SHORT_SYMBOLS + 1];
    let mut acc: u32 = 0;
    let mut nbits = 0;
    let mut n = 0;
    for &b in &bytes {
        acc = ((acc << 8) | u32::from(b)) & 0x1fff;
        nbits += 8;
        while nbits >= 5 {
            nbits -= 5;
            values[n] = ((acc >> nbits) & 31) as u8;
            n += 1;
        }
    }
    let check = values[..n]
        .iter()
        .fold(0u32, |r, &v| (r * 32 + u32::from(v)) % 37);
    values[n] = check as u8;
    bytes.fill(0);
    let mut out = String::with_capacity(40);
    for (i, &v) in values.iter().enumerate() {
        if i > 0 && i.is_multiple_of(5) {
            out.push('-');
        }
        let sym = if v < 32 {
            CROCKFORD[usize::from(v)]
        } else {
            CHECK_EXTRA[usize::from(v - 32)]
        };
        out.push(char::from(sym));
    }
    values.fill(0);
    SecretString::new(out)
}

/// Whether a typed short code is well formed (7.6): whitespace around it
/// trimmed, hyphens only between groups of five symbols, 32 data symbols
/// and a matching check symbol. The local daemon decodes it again; this
/// only catches a typing mistake before anything is dialled.
#[must_use]
pub fn short_code_ok(code: &str) -> bool {
    let code = code.trim();
    let groups: Vec<&str> = code.split('-').collect();
    if groups.len() > 1 {
        let (last, full) = groups.split_last().unwrap_or((&"", &[]));
        if full.iter().any(|g| g.len() != 5) || last.is_empty() || last.len() > 5 {
            return false;
        }
    }
    let sym: Vec<u8> = code.bytes().filter(|&c| c != b'-').collect();
    if sym.len() != SHORT_SYMBOLS + 1 {
        return false;
    }
    let mut r = 0u32;
    for &c in &sym[..SHORT_SYMBOLS] {
        let Some(v) = symbol_value(c) else {
            return false;
        };
        r = (r * 32 + v) % 37;
    }
    // The last symbol carries the pad bits: 160 bits are exactly 32
    // symbols, so there are none.
    let c = sym[SHORT_SYMBOLS];
    let check = symbol_value(c).or_else(|| {
        CHECK_EXTRA
            .iter()
            .position(|&a| a == c.to_ascii_uppercase())
            .and_then(|p| u32::try_from(p + 32).ok())
    });
    check == Some(r)
}

/// Whether `s` looks like a pairing link (`<scheme>:v1?...`, 7.2) after
/// trimming; the local daemon parses it strictly.
#[must_use]
pub fn uri_ok(s: &str) -> bool {
    let s = s.trim();
    s.len() <= 1024
        && s.strip_prefix(crabitty_brand::PAIR_URI_SCHEME)
            .and_then(|r| r.strip_prefix(":v1?"))
            .is_some_and(|r| !r.is_empty() && !r.contains(char::is_whitespace))
}

/// Whether `s` looks like `host:port`, `ip:port` or `[ipv6]:port`.
#[must_use]
pub fn endpoint_ok(s: &str) -> bool {
    let s = s.trim();
    let Some((host, port)) = s.rsplit_once(':') else {
        return false;
    };
    let host_ok = if let Some(h) = host.strip_prefix('[') {
        h.strip_suffix(']').is_some_and(|h| !h.is_empty())
    } else {
        !host.is_empty() && !host.contains(':')
    };
    host_ok
        && s.len() <= 255
        && !s.contains(char::is_whitespace)
        && port.parse::<u16>().is_ok_and(|p| p != 0)
}

// ------------------------------------------------------- the invite dialog

const ROLE: ItemId = ItemId(1);
const TTL: ItemId = ItemId(2);
const SHOW: ItemId = ItemId(3);
const CANCEL: ItemId = ItemId(4);
const COPY_URI: ItemId = ItemId(5);
const COPY_CODE: ItemId = ItemId(6);
const AGAIN: ItemId = ItemId(7);
const CLOSE: ItemId = ItemId(8);

/// The lifetimes offered (7.1: 30 to 600 s, default 120).
const TTLS: [(u32, &str); 4] = [
    (60, "1 minute"),
    (120, "2 minutes"),
    (300, "5 minutes"),
    (600, "10 minutes"),
];
/// How often the registry is polled while an invitation is shown (only
/// when the daemon cannot send `device.paired`).
const POLL_MS: u64 = 2000;
/// How long one [`Request::NextPaired`] waits.
const EVENT_WAIT_MS: u32 = 1000;
/// How long "paired" stays before the dialog closes.
const CLOSE_AFTER_MS: u64 = 3000;

#[derive(Debug)]
enum InviteState {
    Setup,
    Creating,
    Showing {
        inv: Invitation,
        deadline_ms: u64,
        baseline: Option<Vec<KeyId>>,
        last_poll_ms: u64,
        polling: bool,
    },
    Paired {
        name: String,
        at_ms: u64,
    },
    Expired,
    Failed(String),
}

/// "Pair a device" (7.1, 7.5, 15): an invitation of the host's daemon,
/// shown as QR, link and short code until a device pairs with it or it
/// expires.
#[derive(Debug)]
pub struct InviteDialog {
    host: String,
    role: DeviceRole,
    ttl: usize,
    fingerprint: Option<String>,
    state: InviteState,
    closed: bool,
    /// How the dialog learns that a device paired.
    watch: Watch,
}

/// How [`InviteDialog`] learns that a device paired (15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Watch {
    /// The subscription was asked for; no answer yet.
    Asked,
    /// Subscribed: waits for `device.paired`.
    Events,
    /// No event bus (or the subscription broke): polls `DevicesList`.
    Poll,
}

impl InviteDialog {
    /// The dialog for `host`'s daemon.
    #[must_use]
    pub fn new(host: &str) -> Self {
        Self {
            host: clean(host, 255),
            role: DeviceRole::ReadWrite,
            ttl: 1,
            fingerprint: None,
            state: InviteState::Setup,
            closed: false,
            watch: Watch::Asked,
        }
    }

    /// The requests that watch for the new device once an invitation is
    /// shown.
    fn watch_requests(&self) -> Vec<Request> {
        match self.watch {
            Watch::Poll => vec![Request::ListDevices],
            Watch::Asked | Watch::Events => vec![Request::NextPaired {
                wait_ms: EVENT_WAIT_MS,
            }],
        }
    }

    /// The invitation shown now, if any.
    #[must_use]
    pub fn invitation(&self) -> Option<&Invitation> {
        match &self.state {
            InviteState::Showing { inv, .. } => Some(inv),
            _ => None,
        }
    }

    fn fingerprint_items(&self, items: &mut Vec<Item>) {
        if let Some(fp) = &self.fingerprint {
            items.push(Item::Text(
                "Fingerprint of this host, for a device that pairs with the short code to compare:"
                    .to_owned(),
            ));
            items.push(Item::Mono(fp.clone()));
        }
    }
}

impl Page for InviteDialog {
    fn start(&mut self, _now_ms: u64) -> Vec<Request> {
        vec![Request::Fingerprint]
    }

    fn view(&self, now_ms: u64) -> PageView {
        let mut items = vec![Item::Heading(format!("Pair a device with {}", self.host))];
        match &self.state {
            InviteState::Setup => {
                items.push(Item::Text(
                    "The new device scans the code, or receives the link, or types the short \
                     code with this host's address. The invitation works once."
                        .to_owned(),
                ));
                items.push(Item::Choice {
                    id: ROLE,
                    label: "Role".to_owned(),
                    options: DeviceRole::ALL
                        .iter()
                        .map(|r| r.label().to_owned())
                        .collect(),
                    selected: self.role.index(),
                });
                items.push(Item::Choice {
                    id: TTL,
                    label: "Valid for".to_owned(),
                    options: TTLS.iter().map(|(_, l)| (*l).to_owned()).collect(),
                    selected: self.ttl,
                });
                items.push(Item::Buttons(vec![Button::new(
                    SHOW,
                    "Show invitation",
                    Tone::Suggested,
                )]));
            }
            InviteState::Creating => {
                items.push(Item::Text("Creating the invitation\u{2026}".into()))
            }
            InviteState::Showing {
                inv, deadline_ms, ..
            } => {
                match &inv.qr {
                    Some(q) => {
                        items.push(Item::Text("Scan this code with the new device.".to_owned()));
                        items.push(Item::Qr(q.clone()));
                    }
                    None => items.push(Item::Text(
                        "The link is too long for a QR code: send the link, or type the short \
                         code on the new device."
                            .to_owned(),
                    )),
                }
                items.push(Item::Reveal {
                    id: COPY_URI,
                    label: "Pairing link".to_owned(),
                    value: inv.uri.clone(),
                });
                items.push(Item::Reveal {
                    id: COPY_CODE,
                    label: "Short code (type it with this host's address)".to_owned(),
                    value: inv.short_code.clone(),
                });
                if !inv.endpoints.is_empty() {
                    items.push(Item::Text(format!(
                        "Addresses: {}",
                        inv.endpoints
                            .iter()
                            .map(|e| clean(e, 255))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
                if inv.hosted {
                    items.push(Item::Text(
                        "Also reachable through the tunnel service.".into(),
                    ));
                }
                self.fingerprint_items(&mut items);
                let left = deadline_ms.saturating_sub(now_ms) / 1000;
                items.push(Item::Text(format!(
                    "Expires in {}:{:02}",
                    left / 60,
                    left % 60
                )));
                items.push(Item::Buttons(vec![Button::new(
                    CANCEL,
                    "Cancel invitation",
                    Tone::Normal,
                )]));
            }
            InviteState::Paired { name, .. } => {
                items.push(Item::Text(format!("{name} is paired.")));
                items.push(Item::Buttons(vec![Button::new(
                    CLOSE,
                    "Close",
                    Tone::Suggested,
                )]));
            }
            InviteState::Expired => {
                items.push(Item::Text("The invitation expired.".to_owned()));
                items.push(Item::Buttons(vec![
                    Button::new(AGAIN, "New invitation", Tone::Suggested),
                    Button::new(CLOSE, "Close", Tone::Normal),
                ]));
            }
            InviteState::Failed(e) => {
                items.push(Item::Error(e.clone()));
                items.push(Item::Buttons(vec![
                    Button::new(AGAIN, "Try again", Tone::Suggested),
                    Button::new(CLOSE, "Close", Tone::Normal),
                ]));
            }
        }
        PageView {
            title: "Pair a device".to_owned(),
            items,
            confirm: None,
        }
    }

    fn edit(&mut self, _id: ItemId, _value: &str) {}

    fn choose(&mut self, id: ItemId, index: usize) -> Vec<Request> {
        if !matches!(self.state, InviteState::Setup) {
            return Vec::new();
        }
        match id {
            ROLE => {
                if let Some(r) = DeviceRole::ALL.get(index) {
                    self.role = *r;
                }
            }
            TTL if index < TTLS.len() => self.ttl = index,
            _ => {}
        }
        Vec::new()
    }

    fn activate(&mut self, id: ItemId, _now_ms: u64) -> Vec<Request> {
        match (id, &self.state) {
            (SHOW, InviteState::Setup) => {
                self.state = InviteState::Creating;
                let mut r = Vec::new();
                // Subscribed before the invitation exists (15), once.
                if self.watch != Watch::Events {
                    self.watch = Watch::Asked;
                    r.push(Request::WatchPaired);
                }
                r.push(Request::InviteCreate {
                    role: self.role,
                    ttl_s: TTLS[self.ttl].0,
                });
                r
            }
            (CANCEL, InviteState::Showing { .. }) => {
                let r = self.close();
                self.closed = true;
                r
            }
            (AGAIN, InviteState::Expired | InviteState::Failed(_)) => {
                self.state = InviteState::Setup;
                Vec::new()
            }
            (CLOSE, _) => {
                self.closed = true;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn confirm(&mut self, _accepted: bool, _now_ms: u64) -> Vec<Request> {
        Vec::new()
    }

    fn answer(&mut self, a: Answer, now_ms: u64) -> Vec<Request> {
        match a {
            Answer::Fingerprint(fp) => self.fingerprint = Some(clean(&fp, 64)),
            Answer::Invitation(inv) if matches!(self.state, InviteState::Creating) => {
                // The countdown runs on this clock: the host's clock may
                // differ (an SSH host), so the lifetime asked for bounds it.
                let ttl_ms = u64::from(TTLS[self.ttl].0) * 1000;
                let deadline_ms = inv.expires_ms.clamp(now_ms, now_ms + ttl_ms);
                let poll = self.watch == Watch::Poll;
                self.state = InviteState::Showing {
                    inv,
                    deadline_ms,
                    baseline: None,
                    last_poll_ms: now_ms,
                    polling: poll,
                };
                return self.watch_requests();
            }
            Answer::Done(RequestKind::WatchPaired) => self.watch = Watch::Events,
            Answer::Failed(RequestKind::WatchPaired, _) => {
                // No event bus on that daemon: poll the registry.
                self.watch = Watch::Poll;
                if let InviteState::Showing {
                    polling,
                    last_poll_ms,
                    ..
                } = &mut self.state
                {
                    *polling = true;
                    *last_poll_ms = now_ms;
                    return vec![Request::ListDevices];
                }
            }
            Answer::DevicePaired { name } => {
                if matches!(self.state, InviteState::Showing { .. }) {
                    self.state = InviteState::Paired {
                        name: clean(&name, 64),
                        at_ms: now_ms,
                    };
                }
            }
            // None yet: wait again while the invitation is shown.
            Answer::Done(RequestKind::NextPaired) => {
                if matches!(self.state, InviteState::Showing { .. }) && self.watch != Watch::Poll {
                    return self.watch_requests();
                }
            }
            Answer::Failed(RequestKind::NextPaired, _) => {
                // The subscription broke (the executor reconnects without
                // it): fall back to polling.
                self.watch = Watch::Poll;
                if let InviteState::Showing {
                    polling,
                    last_poll_ms,
                    ..
                } = &mut self.state
                {
                    *polling = true;
                    *last_poll_ms = now_ms;
                    return vec![Request::ListDevices];
                }
            }
            Answer::Devices(rows) if self.watch == Watch::Poll => {
                if let InviteState::Showing {
                    baseline, polling, ..
                } = &mut self.state
                {
                    *polling = false;
                    match baseline {
                        None => *baseline = Some(rows.iter().map(|r| r.key_id).collect()),
                        Some(known) => {
                            if let Some(new) = rows.iter().find(|r| !known.contains(&r.key_id)) {
                                self.state = InviteState::Paired {
                                    name: clean(&new.name, 64),
                                    at_ms: now_ms,
                                };
                            }
                        }
                    }
                }
            }
            Answer::Failed(RequestKind::InviteCreate, f) => {
                self.state = InviteState::Failed(failure_text(&f));
            }
            Answer::Failed(RequestKind::ListDevices, _) => {
                // The countdown goes on; the next poll tries again.
                if let InviteState::Showing { polling, .. } = &mut self.state {
                    *polling = false;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn tick(&mut self, now_ms: u64) -> Vec<Request> {
        match &mut self.state {
            InviteState::Showing {
                deadline_ms,
                last_poll_ms,
                polling,
                ..
            } => {
                if now_ms >= *deadline_ms {
                    self.state = InviteState::Expired;
                } else if self.watch == Watch::Poll
                    && !*polling
                    && now_ms.saturating_sub(*last_poll_ms) >= POLL_MS
                {
                    *last_poll_ms = now_ms;
                    *polling = true;
                    return vec![Request::ListDevices];
                }
            }
            InviteState::Paired { at_ms, .. }
                if now_ms.saturating_sub(*at_ms) >= CLOSE_AFTER_MS =>
            {
                self.closed = true;
            }
            _ => {}
        }
        Vec::new()
    }

    fn close(&mut self) -> Vec<Request> {
        match std::mem::replace(&mut self.state, InviteState::Setup) {
            InviteState::Showing { inv, .. } => vec![Request::InviteCancel { inv_id: inv.inv_id }],
            other => {
                self.state = other;
                Vec::new()
            }
        }
    }

    fn done(&self) -> bool {
        self.closed
    }
}

// ---------------------------------------------------- the pair-host dialog

const MODE: ItemId = ItemId(11);
const LINK: ItemId = ItemId(12);
const ADDRESS: ItemId = ItemId(13);
const CODE: ItemId = ItemId(14);
const PAIR: ItemId = ItemId(15);
const MATCH: ItemId = ItemId(16);
const DIFFER: ItemId = ItemId(17);
const FINISH: ItemId = ItemId(18);

#[derive(Debug)]
enum HostState {
    Entry,
    Asking,
    Compare {
        key_id: KeyId,
        fingerprint: String,
    },
    Pairing,
    Paired {
        name: String,
        role: DeviceRole,
        fingerprint: String,
    },
}

/// "Pair with a host" (7.9): this desktop pairs with a host's daemon
/// through its local daemon, from a pasted link, or from a typed short
/// code and address after the user compared the host's fingerprint.
#[derive(Debug)]
pub struct PairHostDialog {
    short: bool,
    link: SecretString,
    address: String,
    code: SecretString,
    error: Option<String>,
    state: HostState,
    closed: bool,
}

impl Default for PairHostDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl PairHostDialog {
    /// An empty dialog.
    #[must_use]
    pub fn new() -> Self {
        Self {
            short: false,
            link: SecretString::default(),
            address: String::new(),
            code: SecretString::default(),
            error: None,
            state: HostState::Entry,
            closed: false,
        }
    }

    fn target(&self) -> PairInput {
        if self.short {
            PairInput::ShortCode {
                endpoint: self.address.trim().to_owned(),
                code: SecretString::new(self.code.expose().trim().to_owned()),
            }
        } else {
            PairInput::Uri(SecretString::new(self.link.expose().trim().to_owned()))
        }
    }

    /// The text for a refused `PairVia` (7.9 step 5).
    fn refusal(&self, f: &Failure) -> String {
        let t = match f.code {
            FailCode::Invalid => {
                if self.short {
                    "The short code or address is not valid, the invitation expired, or the \
                     host presented another key. Nothing was sent to the host."
                } else {
                    "The link is not valid or the invitation expired. Nothing was sent to the \
                     host."
                }
            }
            FailCode::Failed => {
                "The host could not be reached, or the background session service on this \
                 computer has no device identity."
            }
            FailCode::Forbidden => {
                "The host refused the pairing. The invitation counted a failed attempt; ask \
                 for a new one if it keeps failing."
            }
            FailCode::Exists => {
                "This computer already knows a host by that name with another key. Forget \
                 it first, then pair again."
            }
            FailCode::Limited => "Another pairing is running. Try again in a moment.",
            FailCode::Unsupported => {
                "The background session service on this computer cannot pair with hosts."
            }
            _ => return failure_text(f),
        };
        t.to_owned()
    }
}

impl Page for PairHostDialog {
    fn start(&mut self, _now_ms: u64) -> Vec<Request> {
        Vec::new()
    }

    fn view(&self, _now_ms: u64) -> PageView {
        let mut items = vec![Item::Heading("Pair this computer with a host".to_owned())];
        match &self.state {
            HostState::Entry | HostState::Asking => {
                let busy = matches!(self.state, HostState::Asking);
                items.push(Item::Choice {
                    id: MODE,
                    label: "Pair with".to_owned(),
                    options: vec![
                        "A pairing link".to_owned(),
                        "A short code and the host's address".to_owned(),
                    ],
                    selected: usize::from(self.short),
                });
                if self.short {
                    items.push(Item::Field {
                        id: ADDRESS,
                        label: "Host address (host:port)".to_owned(),
                        value: SecretString::new(self.address.clone()),
                        secret: false,
                    });
                    items.push(Item::Field {
                        id: CODE,
                        label: "Short code".to_owned(),
                        value: self.code.clone(),
                        secret: true,
                    });
                    items.push(Item::Text(
                        "Next, this computer shows the host's fingerprint for you to compare \
                         before anything is sent to the host."
                            .to_owned(),
                    ));
                } else {
                    items.push(Item::Field {
                        id: LINK,
                        label: "Pairing link".to_owned(),
                        value: self.link.clone(),
                        secret: true,
                    });
                }
                if let Some(e) = &self.error {
                    items.push(Item::Error(e.clone()));
                }
                let ready = if self.short {
                    !self.address.trim().is_empty() && !self.code.is_blank()
                } else {
                    !self.link.is_blank()
                };
                items.push(Item::Buttons(vec![
                    Button::new(
                        PAIR,
                        if busy { "Pairing\u{2026}" } else { "Pair" },
                        Tone::Suggested,
                    )
                    .enabled(ready && !busy),
                    Button::new(FINISH, "Cancel", Tone::Normal),
                ]));
            }
            HostState::Compare { fingerprint, .. } => {
                items.push(Item::Text(
                    "Compare this fingerprint with the one the host shows in its pairing dialog \
                     or in its devices list. Pair only if every character matches."
                        .to_owned(),
                ));
                items.push(Item::Mono(fingerprint.clone()));
                items.push(Item::Buttons(vec![
                    Button::new(MATCH, "They match: pair", Tone::Suggested),
                    Button::new(DIFFER, "They differ", Tone::Destructive),
                ]));
            }
            HostState::Pairing => items.push(Item::Text("Pairing\u{2026}".to_owned())),
            HostState::Paired {
                name,
                role,
                fingerprint,
            } => {
                items.push(Item::Text(format!(
                    "Paired with {name} ({}). It is now in the session picker.",
                    role.label()
                )));
                items.push(Item::Mono(fingerprint.clone()));
                items.push(Item::Buttons(vec![Button::new(
                    FINISH,
                    "Close",
                    Tone::Suggested,
                )]));
            }
        }
        PageView {
            title: "Pair with a host".to_owned(),
            items,
            confirm: None,
        }
    }

    fn edit(&mut self, id: ItemId, value: &str) {
        if !matches!(self.state, HostState::Entry) {
            return;
        }
        match id {
            LINK => self.link = SecretString::new(value.to_owned()),
            ADDRESS => self.address = clean(value, 255),
            CODE => self.code = SecretString::new(value.to_owned()),
            _ => return,
        }
        self.error = None;
    }

    fn choose(&mut self, id: ItemId, index: usize) -> Vec<Request> {
        if id == MODE && matches!(self.state, HostState::Entry) {
            self.short = index == 1;
            self.error = None;
        }
        Vec::new()
    }

    fn activate(&mut self, id: ItemId, now_ms: u64) -> Vec<Request> {
        match (id, &self.state) {
            (PAIR, HostState::Entry) => {
                let local = if self.short {
                    if !endpoint_ok(&self.address) {
                        Some("Type the host's address as host:port.")
                    } else if !short_code_ok(self.code.expose()) {
                        Some("The short code is mistyped (33 symbols in groups of five).")
                    } else {
                        None
                    }
                } else if uri_ok(self.link.expose()) {
                    None
                } else {
                    Some("This is not a pairing link.")
                };
                if let Some(e) = local {
                    self.error = Some(e.to_owned());
                    return Vec::new();
                }
                self.error = None;
                self.state = HostState::Asking;
                vec![Request::PairVia {
                    target: self.target(),
                    expect_key_id: None,
                }]
            }
            (MATCH, HostState::Compare { .. }) => self.confirm(true, now_ms),
            (DIFFER, HostState::Compare { .. }) => self.confirm(false, now_ms),
            (FINISH, _) => {
                self.closed = true;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn confirm(&mut self, accepted: bool, _now_ms: u64) -> Vec<Request> {
        let HostState::Compare { key_id, .. } = &self.state else {
            return Vec::new();
        };
        let key_id = *key_id;
        if !accepted {
            // Nothing was sent to the host; the code stays unused.
            self.state = HostState::Entry;
            self.error = Some(
                "Not paired: the fingerprints differ. Someone may be between this computer and \
                 the host; check the address."
                    .to_owned(),
            );
            return Vec::new();
        }
        self.state = HostState::Pairing;
        vec![Request::PairVia {
            target: self.target(),
            expect_key_id: Some(key_id),
        }]
    }

    fn answer(&mut self, a: Answer, _now_ms: u64) -> Vec<Request> {
        match a {
            Answer::PairCheck {
                key_id,
                fingerprint,
            } if matches!(self.state, HostState::Asking) && self.short => {
                self.state = HostState::Compare {
                    key_id,
                    fingerprint: clean(&fingerprint, 64),
                };
            }
            Answer::Paired {
                fingerprint,
                name,
                role,
            } if matches!(self.state, HostState::Asking | HostState::Pairing) => {
                // The secrets are spent; drop them now.
                self.link = SecretString::default();
                self.code = SecretString::default();
                self.state = HostState::Paired {
                    name: clean(&name, 255),
                    role,
                    fingerprint: clean(&fingerprint, 64),
                };
            }
            Answer::PairCheck { .. } if matches!(self.state, HostState::Asking) => {
                // A link pins the key: a check answer is the daemon's
                // mistake; nothing was sent to the host.
                self.state = HostState::Entry;
                self.error = Some(
                    "The background session service on this computer sent an unexpected answer."
                        .to_owned(),
                );
            }
            Answer::Failed(RequestKind::PairVia, f) => {
                self.error = Some(self.refusal(&f));
                self.state = HostState::Entry;
            }
            _ => {}
        }
        Vec::new()
    }

    fn tick(&mut self, _now_ms: u64) -> Vec<Request> {
        Vec::new()
    }

    fn close(&mut self) -> Vec<Request> {
        self.link = SecretString::default();
        self.code = SecretString::default();
        Vec::new()
    }

    fn done(&self) -> bool {
        self.closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qr21() -> QrModules {
        let mut dark = vec![false; 21 * 21];
        dark[0] = true;
        dark[1] = true;
        dark[3] = true;
        dark[21 * 20 + 20] = true;
        QrModules::new(21, dark).expect("21 is a QR side")
    }

    fn invitation(expires_ms: u64) -> Invitation {
        Invitation {
            inv_id: [7; 16],
            uri: SecretString::new(format!("{}:v1?d=AAAA", crabitty_brand::PAIR_URI_SCHEME)),
            short_code: short_code([1, 2, 3, 4], &[9; 16]),
            expires_ms,
            qr: Some(qr21()),
            endpoints: vec!["192.0.2.1:7000".into()],
            hosted: false,
        }
    }

    fn device(id: u8, name: &str) -> DeviceRow {
        DeviceRow {
            key_id: [id; 16],
            name: name.into(),
            platform: Platform::Linux,
            role: DeviceRole::ReadWrite,
            added_ms: 0,
            expires_ms: None,
            last_seen_ms: None,
            push: false,
            this_device: false,
        }
    }

    #[test]
    fn secrets_never_show_in_debug() {
        let s = SecretString::new("hunter2-secret".into());
        assert_eq!(format!("{s:?}"), "<14 secret bytes>");
        let r = Request::ServiceSet {
            service: Service::Sync,
            url: SecretString::new("https://user:pw@example.test/".into()),
        };
        assert!(!format!("{r:?}").contains("pw@"));
        let inv = invitation(1);
        let shown = format!("{inv:?}");
        assert!(!shown.contains("d=AAAA"));
        assert!(!shown.contains(&inv.short_code.expose()[..5]));
    }

    #[test]
    fn qr_side_and_rects() {
        assert!(QrModules::new(22, vec![false; 22 * 22]).is_none());
        assert!(QrModules::new(21, vec![false; 20]).is_none());
        let q = qr21();
        assert_eq!(q.side(), 29);
        assert_eq!(q.module_px(290), 10);
        assert_eq!(q.module_px(3), 1);
        // Row 0: modules 0-1 merged, then 3; row 20: module 20.
        assert_eq!(
            q.dark_rects(2),
            vec![[8, 8, 4, 2], [14, 8, 2, 2], [48, 48, 2, 2]]
        );
    }

    #[test]
    fn short_code_shape_and_check() {
        let c = short_code([0xde, 0xad, 0xbe, 0xef], &[0x5a; 16]);
        let s = c.expose();
        assert_eq!(s.len(), 33 + 6);
        assert!(short_code_ok(s));
        assert!(short_code_ok(&format!("  {}\n", s.to_lowercase())));
        assert!(short_code_ok(&s.replace('-', "")));
        // A changed symbol fails the check.
        let mut b = s.as_bytes().to_vec();
        b[0] = if b[0] == b'0' { b'1' } else { b'0' };
        assert!(!short_code_ok(std::str::from_utf8(&b).expect("ascii")));
        // Hyphens only between groups.
        let moved = format!("{}-{}", &s[..3], s[3..].replacen('-', "", 1));
        assert!(!short_code_ok(&moved));
        assert!(!short_code_ok(""));
    }

    #[test]
    fn link_and_address_checks() {
        let scheme = crabitty_brand::PAIR_URI_SCHEME;
        assert!(uri_ok(&format!(" {scheme}:v1?d=x\n")));
        assert!(!uri_ok(&format!("{scheme}:v2?d=x")));
        assert!(!uri_ok("https://example.test/"));
        assert!(endpoint_ok("192.0.2.1:7000"));
        assert!(endpoint_ok("[2001:db8::1]:7000"));
        assert!(endpoint_ok("host.example:1"));
        assert!(!endpoint_ok("2001:db8::1:7000"));
        assert!(!endpoint_ok("host:0"));
        assert!(!endpoint_ok("host"));
        assert!(!endpoint_ok("a b:1"));
    }

    #[test]
    fn invite_flow_shows_counts_down_and_closes_when_paired() {
        let mut d = InviteDialog::new("desk");
        assert_eq!(d.start(0), vec![Request::Fingerprint]);
        d.answer(Answer::Fingerprint("SHA256:abc".into()), 0);
        d.choose(ROLE, 0);
        d.choose(TTL, 2);
        // Subscribed to `device.paired` before the invitation is made.
        assert_eq!(
            d.activate(SHOW, 0),
            vec![
                Request::WatchPaired,
                Request::InviteCreate {
                    role: DeviceRole::ReadOnly,
                    ttl_s: 300
                }
            ]
        );
        // This daemon has no event bus: the registry is polled.
        assert!(
            d.answer(
                Answer::Failed(
                    RequestKind::WatchPaired,
                    Failure {
                        code: FailCode::Unsupported,
                        text: String::new(),
                    },
                ),
                0,
            )
            .is_empty()
        );
        let now = 1_000_000;
        let reqs = d.answer(Answer::Invitation(invitation(now + 120_000)), now);
        assert_eq!(reqs, vec![Request::ListDevices]);
        let v = d.view(now + 1000);
        assert!(v.items.iter().any(|i| matches!(i, Item::Qr(_))));
        assert!(v.items.contains(&Item::Text("Expires in 1:59".into())));
        assert!(v.items.contains(&Item::Mono("SHA256:abc".into())));
        d.answer(Answer::Devices(vec![device(1, "old")]), now);
        // Polled every two seconds, not while a poll is out.
        assert!(d.tick(now + 1000).is_empty());
        assert_eq!(d.tick(now + 2000), vec![Request::ListDevices]);
        assert!(d.tick(now + 4500).is_empty());
        d.answer(
            Answer::Devices(vec![device(1, "old"), device(2, "phone")]),
            now + 4600,
        );
        let v = d.view(now + 4600);
        assert!(v.items.contains(&Item::Text("phone is paired.".into())));
        assert!(!d.done());
        d.tick(now + 4600 + CLOSE_AFTER_MS);
        assert!(d.done());
        // Nothing to cancel once paired.
        assert!(d.close().is_empty());
    }

    #[test]
    fn invite_closes_on_device_paired_without_polling() {
        let mut d = InviteDialog::new("desk");
        let first = d.activate(SHOW, 0);
        assert_eq!(first[0], Request::WatchPaired);
        assert!(
            d.answer(Answer::Done(RequestKind::WatchPaired), 0)
                .is_empty()
        );
        let now = 1_000_000;
        let wait = vec![Request::NextPaired {
            wait_ms: EVENT_WAIT_MS,
        }];
        assert_eq!(
            d.answer(Answer::Invitation(invitation(now + 120_000)), now),
            wait
        );
        // No registry polls while subscribed.
        assert!(d.tick(now + 2000).is_empty());
        assert!(d.tick(now + 4000).is_empty());
        // Nothing yet: wait again.
        assert_eq!(
            d.answer(Answer::Done(RequestKind::NextPaired), now + 1000),
            wait
        );
        // A stray registry answer does not close it.
        d.answer(Answer::Devices(vec![device(2, "phone")]), now + 1500);
        assert!(d.invitation().is_some());
        d.answer(
            Answer::DevicePaired {
                name: "phone\u{1b}[31m".into(),
            },
            now + 1600,
        );
        let v = d.view(now + 1600);
        assert!(
            v.items
                .iter()
                .any(|i| matches!(i, Item::Text(t) if t.starts_with("phone") && t.ends_with("is paired.") && !t.contains('\u{1b}'))),
            "{v:?}"
        );
        // A late answer after it closed asks for nothing more.
        assert!(
            d.answer(Answer::Done(RequestKind::NextPaired), now + 1700)
                .is_empty()
        );
        d.tick(now + 1600 + CLOSE_AFTER_MS);
        assert!(d.done());
    }

    #[test]
    fn a_broken_subscription_falls_back_to_polling() {
        let mut d = InviteDialog::new("desk");
        d.activate(SHOW, 0);
        d.answer(Answer::Done(RequestKind::WatchPaired), 0);
        d.answer(Answer::Invitation(invitation(120_000)), 0);
        let broke = Failure {
            code: FailCode::Connection,
            text: String::new(),
        };
        assert_eq!(
            d.answer(Answer::Failed(RequestKind::NextPaired, broke), 500),
            vec![Request::ListDevices]
        );
        d.answer(Answer::Devices(vec![device(1, "old")]), 600);
        assert_eq!(d.tick(2600), vec![Request::ListDevices]);
        d.answer(
            Answer::Devices(vec![device(1, "old"), device(2, "phone")]),
            2700,
        );
        assert!(
            d.view(2700)
                .items
                .contains(&Item::Text("phone is paired.".into()))
        );
    }

    #[test]
    fn invite_expires_and_close_cancels() {
        let mut d = InviteDialog::new("desk");
        d.activate(SHOW, 0);
        // The host's clock is far ahead: the asked lifetime bounds it.
        d.answer(Answer::Invitation(invitation(u64::MAX)), 0);
        d.tick(120_000);
        assert!(
            d.view(120_000)
                .items
                .contains(&Item::Text("The invitation expired.".into()))
        );
        d.activate(AGAIN, 0);
        d.activate(SHOW, 0);
        d.answer(Answer::Invitation(invitation(60_000)), 0);
        assert_eq!(d.close(), vec![Request::InviteCancel { inv_id: [7; 16] }]);
        assert!(d.invitation().is_none());
    }

    #[test]
    fn invite_without_qr_says_so_and_failure_offers_retry() {
        let mut d = InviteDialog::new("desk");
        d.activate(SHOW, 0);
        let mut inv = invitation(10_000);
        inv.qr = None;
        d.answer(Answer::Invitation(inv), 0);
        let v = d.view(0);
        assert!(!v.items.iter().any(|i| matches!(i, Item::Qr(_))));
        assert!(
            v.items
                .iter()
                .any(|i| matches!(i, Item::Reveal { id, .. } if *id == COPY_CODE))
        );
        let mut d = InviteDialog::new("desk");
        d.activate(SHOW, 0);
        d.answer(
            Answer::Failed(
                RequestKind::InviteCreate,
                Failure {
                    code: FailCode::Forbidden,
                    text: String::new(),
                },
            ),
            0,
        );
        assert!(d.view(0).items.iter().any(|i| matches!(i, Item::Error(_))));
        d.activate(AGAIN, 0);
        assert!(!d.activate(SHOW, 0).is_empty());
    }

    #[test]
    fn short_form_compares_the_fingerprint_before_any_proof() {
        let mut d = PairHostDialog::new();
        d.choose(MODE, 1);
        d.edit(ADDRESS, "192.0.2.7:7000");
        let code = short_code([1, 2, 3, 4], &[5; 16]);
        d.edit(CODE, code.expose());
        let r = d.activate(PAIR, 0);
        let Some(Request::PairVia {
            target: PairInput::ShortCode { endpoint, .. },
            expect_key_id: None,
        }) = r.first()
        else {
            panic!("first step without a key id: {r:?}");
        };
        assert_eq!(endpoint, "192.0.2.7:7000");
        // The host's key: shown, nothing sent until confirmed.
        d.answer(
            Answer::PairCheck {
                key_id: [3; 16],
                fingerprint: "SHA256:fp".into(),
            },
            0,
        );
        let v = d.view(0);
        assert!(v.items.contains(&Item::Mono("SHA256:fp".into())));
        let r = d.activate(MATCH, 0);
        assert!(matches!(
            r.as_slice(),
            [Request::PairVia {
                expect_key_id: Some(k),
                ..
            }] if *k == [3; 16]
        ));
        d.answer(
            Answer::Paired {
                fingerprint: "SHA256:fp".into(),
                name: "server".into(),
                role: DeviceRole::ReadWrite,
            },
            0,
        );
        assert!(d.view(0).items.iter().any(
            |i| matches!(i, Item::Text(t) if t.starts_with("Paired with server (Read-write)"))
        ));
        assert!(d.code.is_blank());
        d.activate(FINISH, 0);
        assert!(d.done());
    }

    #[test]
    fn differing_fingerprints_send_nothing() {
        let mut d = PairHostDialog::new();
        d.choose(MODE, 1);
        d.edit(ADDRESS, "host:7000");
        d.edit(CODE, short_code([0; 4], &[0; 16]).expose());
        d.activate(PAIR, 0);
        d.answer(
            Answer::PairCheck {
                key_id: [3; 16],
                fingerprint: "SHA256:x".into(),
            },
            0,
        );
        assert!(d.confirm(false, 0).is_empty());
        assert!(
            d.view(0)
                .items
                .iter()
                .any(|i| matches!(i, Item::Error(e) if e.contains("differ")))
        );
    }

    #[test]
    fn link_form_pairs_in_one_step_and_maps_refusals() {
        let mut d = PairHostDialog::new();
        assert!(d.activate(PAIR, 0).is_empty(), "nothing typed");
        d.edit(LINK, "not a link");
        assert!(d.activate(PAIR, 0).is_empty());
        assert!(d.view(0).items.iter().any(|i| matches!(i, Item::Error(_))));
        let link = format!("  {}:v1?d=AAAA&s=BBBB \n", crabitty_brand::PAIR_URI_SCHEME);
        d.edit(LINK, &link);
        let r = d.activate(PAIR, 0);
        let Some(Request::PairVia {
            target: PairInput::Uri(u),
            expect_key_id: None,
        }) = r.first()
        else {
            panic!("{r:?}");
        };
        assert_eq!(u.expose(), link.trim());
        for (code, needle) in [
            (FailCode::Invalid, "Nothing was sent"),
            (FailCode::Forbidden, "refused"),
            (FailCode::Exists, "Forget"),
            (FailCode::Limited, "Another pairing"),
            (FailCode::Failed, "reached"),
        ] {
            d.state = HostState::Asking;
            d.answer(
                Answer::Failed(
                    RequestKind::PairVia,
                    Failure {
                        code,
                        text: "x".into(),
                    },
                ),
                0,
            );
            assert!(
                d.view(0)
                    .items
                    .iter()
                    .any(|i| matches!(i, Item::Error(e) if e.contains(needle))),
                "{code:?}"
            );
        }
    }

    #[test]
    fn row_ids_and_helpers() {
        let id = ItemId::row(3000, 17);
        assert_eq!(id.split(), (3000, 17));
        assert_eq!(clean("a\u{1b}[31mb\nc", 64), "a[31mbc");
        assert_eq!(clean("ééé", 3), "é");
        assert_eq!(ago(10_000_000, 10_000_000 - 7_200_000), "2 h ago");
        assert_eq!(ago(0, 5), "just now");
        assert_eq!(within(0, 90_000), "in 1 min");
        assert_eq!(within(5, 0), "now");
        for k in PageKind::ALL {
            let p = page(k, "host");
            assert!(!p.view(0).title.is_empty());
        }
    }
}
