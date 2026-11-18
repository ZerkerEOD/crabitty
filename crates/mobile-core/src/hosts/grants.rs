//! The device's service grants (Phase 6 spec 9.3, 9.6; mobile spec 6.2):
//! one per configured service (relay, sync), kept in the key store
//! (`<APP_ID>.grants`, `<service>-<device key id>`), requested from the
//! service's grant route with the credential of the service URL the user
//! set (`<APP_ID>.services`, the service's name). A service without a
//! stored credential gets no grant (the `none` authorizer needs none).

use std::path::PathBuf;

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_grant::{Grant, GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use hermitty_relay_client::Exchange;

use super::{device_name, inner};
use crate::api::MobilePlatform;
use crate::api::ctx::Ctx;

/// Grants are renewed when less than this remains (Phase 6 spec 9.6).
const GRANT_MARGIN_S: u64 = 3600;

/// The key-store service of grants (`<APP_ID>.grants`, 6.2).
fn grant_service() -> String {
    format!("{}.grants", hermitty_brand::APP_ID)
}

/// The key-store service of service credentials (`<APP_ID>.services`, 6.2).
fn credential_service() -> String {
    format!("{}.services", hermitty_brand::APP_ID)
}

/// The URL the user set for `kind`, without its credential.
fn configured(ctx: &Ctx, kind: Service) -> Option<String> {
    let i = inner(ctx);
    let s = i.settings.ok()?;
    match kind {
        Service::Relay => s.relay_url.clone(),
        Service::Sync => s.sync_url.clone(),
        _ => None,
    }
}

/// This device as a grant subject (9.3): the device key, the platform,
/// the install id and the device's name.
fn subject(ctx: &Ctx) -> Option<Subject> {
    let key = ctx.signer.signer().ok()?;
    let install = PathBuf::from(&ctx.config.state_dir)
        .join("device")
        .join("install-id");
    let install_id = hermitty_grant::install_id(&install).ok()?;
    let mut name = String::new();
    for c in device_name(ctx).chars().filter(|c| !c.is_control()) {
        if name.len() + c.len_utf8() > 64 {
            break;
        }
        name.push(c);
    }
    Some(Subject {
        key: key.public(),
        class: SubjectClass::Device,
        platform: match ctx.config.platform {
            MobilePlatform::Android => hermitty_grant::Platform::Android,
            MobilePlatform::Ios => hermitty_grant::Platform::Ios,
        },
        install_id,
        name: (!name.is_empty()).then_some(name),
    })
}

/// The device's grant for the configured `kind` service whose origin is
/// `origin`: a held grant with an hour left as it is, else a new one from
/// the service's grant route over `ex` (kept in the key store). `None`
/// when `origin` is not the configured service, no credential is stored,
/// or the grant route refused.
pub(crate) fn device_grant(
    ctx: &Ctx,
    kind: Service,
    origin: &str,
    ex: &dyn Exchange,
) -> Option<Grant> {
    let base = configured(ctx, kind)?;
    let url = ServiceUrl::parse(&base, kind).ok()?;
    if url.origin() != origin {
        return None;
    }
    let me = ctx.signer.signer().ok()?.key_id();
    let name = format!("{}-{}", kind.as_str(), me.hex());
    let now_s = ctx.clock.now_ms() / 1000;
    if let Ok(Some(v)) = ctx.keys.get(&grant_service(), &name) {
        let v = Zeroizing::new(v);
        if let Some(g) = std::str::from_utf8(&v)
            .ok()
            .and_then(|s| Grant::parse(s).ok())
            && g.svc == kind
            && g.sub == me
            && g.exp_s > now_s + GRANT_MARGIN_S
        {
            return Some(g);
        }
    }
    // `set_service_url` keeps the credential as the text the user typed
    // (`Ctx::keychain`), not hex-encoded through `Ctx::keys`: read it the
    // same way.
    let cred = Zeroizing::new(
        ctx.keychain
            .get(&credential_service(), kind.as_str())
            .ok()??,
    );
    let url = url.with_credential(Some(&cred))?;
    let sub = subject(ctx)?;
    let outcomes = hermitty_grant::request_grants(ex, &url, std::slice::from_ref(&sub)).ok()?;
    match outcomes.into_iter().next()? {
        GrantOutcome::Granted(g) if g.svc == kind && g.sub == me => {
            let _ = ctx.keys.put(&grant_service(), &name, g.raw().as_bytes());
            Some(g)
        }
        _ => None,
    }
}
