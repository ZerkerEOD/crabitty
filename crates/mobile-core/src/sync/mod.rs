//! Theme sync join and read-only rounds (MSYNC; mobile spec 10).
//!
//! W0 stubs with the final signatures. One seam is fixed for MHOSTS: a
//! pairing whose URI carried `j` hands its join material to
//! [`join_from_pairing`].

use std::sync::Arc;

use hermitty_device_agent::JoinMaterial;

use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{CoreError, SyncInfo};

/// The module's state in [`Ctx`] (MSYNC's own type).
#[derive(Debug, Default)]
pub struct State {}

/// Every [`Signal`] (`Foreground`: a round when due, at most every 10
/// minutes; `EverythingForgotten`: leave).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let _ = (ctx, s);
}

#[allow(dead_code)] // W0 seam: MHOSTS calls it
/// Joins with the material a pairing fetched (`JoinFetch`, 10).
pub fn join_from_pairing(ctx: &Arc<Ctx>, material: JoinMaterial) -> Result<SyncInfo, CoreError> {
    let _ = (ctx, material);
    Err(CoreError::NotImplemented)
}

/// See `MobileCore::sync_join`.
pub fn sync_join(ctx: &Arc<Ctx>, uri: String) -> Completion<SyncInfo> {
    let _ = (ctx, uri);
    Completion::not_implemented()
}

/// See `MobileCore::sync_info`.
pub fn sync_info(ctx: &Arc<Ctx>) -> SyncInfo {
    let _ = ctx;
    SyncInfo::default()
}

/// See `MobileCore::sync_now`.
pub fn sync_now(ctx: &Arc<Ctx>) -> Completion<SyncInfo> {
    let _ = ctx;
    Completion::not_implemented()
}

/// See `MobileCore::sync_leave`.
pub fn sync_leave(ctx: &Arc<Ctx>) -> Result<(), CoreError> {
    let _ = ctx;
    Err(CoreError::NotImplemented)
}
