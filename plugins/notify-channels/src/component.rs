//! The component: `notify-channel.validate` and `deliver` over the
//! library, with requests sent through the host's `net.fetch` broker
//! (capability `net:<pattern>`; the broker resolves, applies the
//! private-address rule and the channel's `allow_private` exception, and
//! speaks TLS with the system roots). Compiled on every target so the
//! workspace's lints check it; only the WebAssembly build exports it.

use crabitty_plugin_sdk::Plugin;
use crabitty_plugin_sdk::host::net as wit_net;
use crabitty_plugin_sdk::notify;
use crabitty_plugin_sdk::types::KeyValue;

use crate::http::{Fetch, FetchError, Request, Response, Secret};
use crate::kinds;

/// Per-request deadline given to the broker: inside the host's 10 s
/// budget for the whole `deliver` call.
pub const FETCH_TIMEOUT_MS: u32 = 8_000;

/// The plugin.
pub struct Channels;

/// [`Fetch`] over the host's `net.fetch`.
pub struct HostFetch;

impl Fetch for HostFetch {
    fn fetch(&mut self, r: &Request) -> Result<Response, FetchError> {
        let req = wit_net::Request {
            method: r.method.into(),
            url: r.url.clone(),
            headers: r
                .headers
                .iter()
                .map(|(k, v)| KeyValue {
                    key: k.clone(),
                    value: v.clone(),
                })
                .collect(),
            body: r.body.clone(),
            timeout_ms: Some(FETCH_TIMEOUT_MS),
        };
        match wit_net::fetch(&req) {
            Ok(resp) => Ok(Response {
                status: resp.status,
                headers: resp
                    .headers
                    .into_iter()
                    .map(|kv| (kv.key, kv.value))
                    .collect(),
                body: resp.body,
            }),
            Err(e) => Err(fetch_error(e.into())),
        }
    }
}

/// A broker error as a delivery failure: refusals (`denied`, `invalid`,
/// `unsupported`) are not retried, the rest is.
pub fn fetch_error(e: crabitty_plugin_sdk::Error) -> FetchError {
    use crabitty_plugin_sdk::Error as E;
    let retryable = !matches!(e, E::Denied(_) | E::Invalid(_) | E::Unsupported(_));
    FetchError {
        retryable,
        message: e.to_string(),
    }
}

/// The SDK's delivery as the library's.
pub fn from_sdk(d: notify::Delivery) -> kinds::Delivery {
    kinds::Delivery {
        event_id: d.event_id,
        channel: d.channel,
        kind: d.kind,
        options_json: d.options_json,
        secret: d.secret.map(Secret::new),
        text: d.text,
        envelope_json: d.envelope_json,
        attempt: d.attempt,
    }
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Plugin for Channels {
    fn validate_channel(kind: String, options_json: String) -> Result<(), String> {
        kinds::validate(&kind, &options_json)
    }

    fn deliver(delivery: notify::Delivery) -> Result<notify::Delivered, notify::DeliveryError> {
        let d = from_sdk(delivery);
        match kinds::deliver(&d, now_s(), &mut HostFetch) {
            Ok(ok) => Ok(notify::Delivered {
                receipt: ok.receipt,
            }),
            Err(f) => Err(notify::DeliveryError {
                retryable: f.retryable,
                message: f.message,
            }),
        }
    }
}

// The export glue wit-bindgen generates (`#[unsafe(export_name)]` entry
// points and the canonical ABI's lifting and lowering): the only unsafe
// code of this crate, written by the binding generator from the WIT
// files, not by hand. Its safety rests on the component model's
// canonical ABI contract, which the host's wasmtime upholds.
#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod export {
    use super::Channels;
    crabitty_plugin_sdk::export!(Channels);
}
