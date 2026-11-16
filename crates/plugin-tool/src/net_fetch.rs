//! `net-fetch` (internal): one `net.fetch` exchange for the GUI's network
//! broker (ADR 0127 amendment "Plugin network fetches out of the GUI
//! process"). Reads one request in `hermitty_plugin_host::net_helper`'s
//! format from standard input, performs it with the registry's HTTPS
//! transport (platform TLS and roots, the system proxy setting, never a
//! redirect: the broker checks and follows them), connecting only to the
//! addresses the broker resolved and checked, and writes the answer to
//! standard output. Plain `http` only to loopback, as the transport allows.

use std::io::{Read as _, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use hermitty_plugin_host::net_helper::{HelperErrorKind, HelperRequest, HelperResponse, MAX_BODY};
use hermitty_plugin_registry::http::{PlainHttp, ProxyMode};
use hermitty_plugin_registry::{ErrorKind, HttpOptions, HttpRequest, HttpsTransport};

fn exchange(req: &HelperRequest) -> HelperResponse {
    if req.addrs.is_empty() {
        return HelperResponse::Err(HelperErrorKind::Refused, "no checked address".into());
    }
    let pinned = req.addrs.clone();
    let timeout = Duration::from_millis(req.timeout_ms.clamp(1, 60_000));
    let options = HttpOptions {
        connect_timeout: timeout.min(Duration::from_secs(10)),
        timeout,
        max_body: req.max_body.min(MAX_BODY as u64),
        proxy: ProxyMode::FromEnvironment,
        plain_http: PlainHttp::LoopbackOnly,
        // Only the addresses the broker checked: a second lookup that
        // answers differently cannot redirect the connection.
        address_policy: Some(Arc::new(move |a| pinned.contains(a))),
    };
    let t = HttpsTransport::new(options);
    let r = HttpRequest {
        method: req.method.clone(),
        url: req.url.clone(),
        headers: req.headers.clone(),
        body: req.body.clone(),
        timeout: Some(timeout),
        max_body: Some(req.max_body.min(MAX_BODY as u64)),
    };
    match t.send(&r) {
        Ok(resp) => HelperResponse::Ok {
            status: resp.status,
            headers: resp.headers,
            body: resp.body,
        },
        Err(e) => {
            let kind = match e.kind {
                ErrorKind::Refused | ErrorKind::InvalidUrl => HelperErrorKind::Refused,
                ErrorKind::TooLarge => HelperErrorKind::TooLarge,
                _ => HelperErrorKind::Failed,
            };
            HelperResponse::Err(kind, e.message)
        }
    }
}

/// `net-fetch`: request on standard input, answer on standard output.
pub fn main(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: net-fetch < request");
        return ExitCode::from(2);
    }
    let mut input = Vec::new();
    let cap = (MAX_BODY + (1 << 20)) as u64;
    if std::io::stdin().take(cap).read_to_end(&mut input).is_err() {
        return ExitCode::from(1);
    }
    let answer = match HelperRequest::decode(&input) {
        Ok(req) => exchange(&req),
        Err(e) => HelperResponse::Err(HelperErrorKind::Refused, format!("bad request: {e}")),
    };
    let mut out = std::io::stdout().lock();
    if out
        .write_all(&answer.encode())
        .and_then(|()| out.flush())
        .is_err()
    {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
