//! `DaemonRotation` and `NotifyEpoch` on a phone's connection (mobile
//! spec 7.3; Phase 6 spec 6.5 items 3 to 7, 7.7, 10.2): the port of the
//! desktop splice's notice handling (`sessiond::dial::splice`).
//!
//! - A rotation is verified against the key the handshake proved (both
//!   signatures over `rotate_daemon_message`); the next key is stored as
//!   the second pin **before** the acknowledgement is answered (the daemon
//!   may switch as soon as every device answered). A rotation that fails
//!   verification marks the host "daemon key changed" (kept in the file)
//!   and closes the connection.
//! - A new epoch must be above the stored one: `K_notify(epoch)` from this
//!   connection's own exporter goes to the key store, the epoch to the
//!   file, the previous epoch's key is kept and older ones go, and the
//!   epoch is acknowledged. The stored epoch announced again (a daemon
//!   repeats an epoch until the device acknowledges it; supporter-services
//!   10.2 as amended in Phase 7) replaces that epoch's key with this
//!   connection's, which the daemon derived too, and is acknowledged
//!   again. An epoch below the stored one closes the connection.
//! - A daemon this device has no entry for: nothing to record, nothing to
//!   answer.

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_crypto::{KeyId, PublicKey};
use hermitty_session_client::DaemonNotice;
use hermitty_session_tls::ExporterHandle;

use crate::{DeviceAgent, NoticeAction, store};

pub(crate) fn on_notice(
    a: &DeviceAgent,
    daemon: &KeyId,
    exporter: &ExporterHandle,
    n: DaemonNotice,
) -> NoticeAction {
    let close = NoticeAction::Close { key_changed: false };
    // The entry whose current key is the one this connection proved.
    let entry = match a.known.load() {
        Ok(k) => k.daemons.into_iter().find(|d| d.key.key_id() == *daemon),
        Err(_) => return close,
    };
    let Some(d) = entry else {
        return NoticeAction::Forward;
    };
    match n {
        DaemonNotice::Rotation {
            next_public,
            sig_old,
            sig_next,
        } => {
            let verified = PublicKey::from_sec1(&next_public).ok().filter(|next| {
                hermitty_pairing::daemon_rotation_verify(&d.key, next, &sig_old, &sig_next)
            });
            let Some(next) = verified else {
                let _ = a.known.mark_key_changed(daemon, None, a.now_ms());
                return NoticeAction::Close { key_changed: true };
            };
            match a.known.store_next(&d.key, &next) {
                Ok(true) => NoticeAction::Ack {
                    next_key_id: next.key_id().0,
                },
                _ => close,
            }
        }
        DaemonNotice::NotifyEpoch(epoch) => {
            let stored = d.notify_epoch;
            let again = epoch == stored && stored > 0;
            if epoch < stored || (epoch == stored && !again) {
                return close;
            }
            let Ok(k) = exporter.exporter(
                hermitty_crypto::context::exporter::NOTIFY,
                Some(&epoch.to_be_bytes()),
            ) else {
                return close;
            };
            let k = Zeroizing::new(k);
            if store::put_k_notify(&*a.keys, daemon, epoch, &k).is_err() {
                return close;
            }
            if again {
                return NoticeAction::AckEpoch { epoch };
            }
            match a.known.set_epoch(daemon, epoch) {
                Ok(true) => {}
                _ => return close,
            }
            store::prune_k_notify(&*a.keys, daemon, stored.saturating_sub(1), epoch);
            NoticeAction::AckEpoch { epoch }
        }
    }
}
