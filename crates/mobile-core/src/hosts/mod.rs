//! Hosts, pairing, this device, settings, lifecycle state files and
//! ticket renewal (MHOSTS; mobile spec 5.2, 5.3, 5.8, 5.9, 6, 7.4, 12).
//!
//! W0 stubs: every function exists with its final signature; fallible
//! ones answer `CoreError::NotImplemented`, the others an empty or default
//! value. MHOSTS owns this directory (`hosts/**`) and replaces the bodies;
//! the signatures are the contract with `api/` (integration-owned).

use std::sync::Arc;

use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{
    CoreError, FingerprintCheck, HardwareLevel, HostSummary, KeyRowItem, LastView, Osc52Policy,
    PairInputKind, PairPreview, RenewReport, RoutePref, Settings, ThemeInfo,
};

/// The module's state in [`Ctx`] (MHOSTS's own type).
#[derive(Debug, Default)]
pub struct State {}

/// Called once by `MobileCore::new` (no network; 17: ≤ 30 ms). Must
/// succeed when nothing is stored yet.
pub fn start(ctx: &Arc<Ctx>) -> Result<(), CoreError> {
    let _ = ctx;
    Ok(())
}

/// Every [`Signal`] (lifecycle, 12.2, and other modules' news).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let _ = (ctx, s);
}

/// See `MobileCore::device_fingerprint`.
pub fn device_fingerprint(ctx: &Arc<Ctx>) -> Result<String, CoreError> {
    let _ = ctx;
    Err(CoreError::NotImplemented)
}

/// See `MobileCore::device_hardware`.
pub fn device_hardware(ctx: &Arc<Ctx>) -> HardwareLevel {
    let _ = ctx;
    HardwareLevel::Software
}

/// See `MobileCore::forget_everything`.
pub fn forget_everything(ctx: &Arc<Ctx>) -> Completion<()> {
    let _ = ctx;
    Completion::not_implemented()
}

/// See `MobileCore::hosts`.
pub fn hosts(ctx: &Arc<Ctx>) -> Vec<HostSummary> {
    let _ = ctx;
    Vec::new()
}

/// See `MobileCore::host`.
pub fn host(ctx: &Arc<Ctx>, id: String) -> Option<HostSummary> {
    let _ = (ctx, id);
    None
}

/// See `MobileCore::set_host_label`.
pub fn set_host_label(ctx: &Arc<Ctx>, id: String, label: Option<String>) -> Result<(), CoreError> {
    let _ = (ctx, id, label);
    Err(CoreError::NotImplemented)
}

/// See `MobileCore::set_route_pref`.
pub fn set_route_pref(ctx: &Arc<Ctx>, id: String, pref: RoutePref) -> Result<(), CoreError> {
    let _ = (ctx, id, pref);
    Err(CoreError::NotImplemented)
}

/// See `MobileCore::forget_host`.
pub fn forget_host(ctx: &Arc<Ctx>, id: String, tell_host: bool) -> Completion<()> {
    let _ = (ctx, id, tell_host);
    Completion::not_implemented()
}

/// See `MobileCore::pair`.
pub fn pair(ctx: &Arc<Ctx>, uri: String) -> Completion<HostSummary> {
    let _ = (ctx, uri);
    Completion::not_implemented()
}

/// See `MobileCore::pair_check`.
pub fn pair_check(
    ctx: &Arc<Ctx>,
    endpoint: String,
    short_code: String,
) -> Completion<FingerprintCheck> {
    let _ = (ctx, endpoint, short_code);
    Completion::not_implemented()
}

/// See `MobileCore::pair_confirmed`.
pub fn pair_confirmed(
    ctx: &Arc<Ctx>,
    endpoint: String,
    short_code: String,
    key_id: String,
) -> Completion<HostSummary> {
    let _ = (ctx, endpoint, short_code, key_id);
    Completion::not_implemented()
}

/// See `MobileCore::last_view`.
pub fn last_view(ctx: &Arc<Ctx>) -> Option<LastView> {
    let _ = ctx;
    None
}

/// See `MobileCore::settings`. The stub answers the defaults of 5.8.
pub fn settings(ctx: &Arc<Ctx>) -> Settings {
    Settings {
        relay_url_redacted: None,
        sync_url_redacted: None,
        theme: String::new(),
        font_size: 12.0,
        cursor_block: true,
        key_row: vec![
            KeyRowItem::Esc,
            KeyRowItem::Tab,
            KeyRowItem::Ctrl,
            KeyRowItem::Alt,
            KeyRowItem::Up,
            KeyRowItem::Down,
            KeyRowItem::Left,
            KeyRowItem::Right,
        ],
        secure_screen: true,
        app_lock: false,
        app_lock_after_s: 0,
        lockscreen_details: false,
        clipboard_clear: true,
        osc52: Osc52Policy::Ask,
        push_enabled: false,
        device_name: ctx.config.device_name.clone(),
    }
}

/// See `MobileCore::update_settings`.
pub fn update_settings(ctx: &Arc<Ctx>, settings: Settings) -> Result<(), CoreError> {
    let _ = (ctx, settings);
    Err(CoreError::NotImplemented)
}

/// See `MobileCore::set_relay_url`.
pub fn set_relay_url(ctx: &Arc<Ctx>, url: Option<String>) -> Completion<()> {
    let _ = (ctx, url);
    Completion::not_implemented()
}

/// See `MobileCore::set_sync_url`.
pub fn set_sync_url(ctx: &Arc<Ctx>, url: Option<String>) -> Completion<()> {
    let _ = (ctx, url);
    Completion::not_implemented()
}

/// See `MobileCore::themes`.
pub fn themes(ctx: &Arc<Ctx>) -> Vec<ThemeInfo> {
    let _ = ctx;
    Vec::new()
}

/// See `MobileCore::diagnostics`.
pub fn diagnostics(ctx: &Arc<Ctx>) -> String {
    let _ = ctx;
    String::new()
}

/// See `MobileCore::renew_tickets`.
pub fn renew_tickets(ctx: &Arc<Ctx>) -> Completion<RenewReport> {
    let _ = ctx;
    Completion::not_implemented()
}

/// See `api::parse_pair_input` (offline).
pub fn parse_pair_input(text: String) -> PairPreview {
    let _ = text;
    PairPreview {
        kind: PairInputKind::Unknown,
        daemon_name: None,
        fingerprint: None,
        role: None,
        expires_ms: None,
        direct: Vec::new(),
        hosted: false,
        joins_sync: false,
    }
}

/// See `api::fingerprint_of`.
pub fn fingerprint_of(key_id: String) -> Result<String, CoreError> {
    let _ = key_id;
    Err(CoreError::NotImplemented)
}
