//! The relay [`Exchange`] over the plugin tool's `net-fetch` helper with the
//! relay address policy (spec 15.4).
//!
//! Each exchange is one short-lived `<plugin tool> net-fetch` process in the
//! `net_helper` format (`HNF1`/`HNR1`), so the daemon links no TLS stack.
//! Before it, the daemon applies the policy and passes only the addresses
//! it checked (the helper connects to nothing else):
//! - the URL's origin must be the one this exchange is pinned to (the
//!   enrolled relay, or the origin the user confirmed for a watch, 15.2);
//! - the daemon resolves the host itself; unspecified, multicast and
//!   broadcast addresses are refused; `https` may reach any other address
//!   (a relay on the LAN or this machine is allowed);
//! - plain `http` only to loopback, or also to private and link-local
//!   addresses when `relay.allow_http_private` is set (default off; the
//!   helper's `plain_http_private` flag);
//! - a redirect (any 3xx) is refused, never followed.
//!
//! A helper that outlives its deadline (the request's own deadline plus a
//! short slack) is killed and reaped; a cancelled exchange (daemon stop)
//! kills it at once. The request's headers are wiped once encoded, and the
//! encoded request is wiped when it has been written, so the enrolment
//! token's copy in `Authorization` does not stay in the daemon's memory.

use std::io::{Read as _, Write as _};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crabitty_crypto::zeroize::{Zeroize as _, Zeroizing};
use crabitty_plugin_host::net_helper::{HelperErrorKind, HelperRequest, HelperResponse};
use crabitty_relay_client::answers::MAX_INBOX_ANSWER;
use crabitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse, RelayUrl};

/// Time a helper gets beyond its request's deadline (start-up, exit).
pub const HELPER_SLACK: Duration = Duration::from_secs(2);
/// Most addresses passed to the helper.
pub const MAX_ADDRS: usize = 16;
/// Largest answer body accepted on the relay and grant paths (the inbox
/// page cap).
pub const MAX_ANSWER_BODY: usize = MAX_INBOX_ANSWER;
/// Largest answer body accepted on the sync path (supporter-services 11.1,
/// 11.4; J2): a sealed blob of 1 MiB of plaintext is 1,048,605 bytes. Only
/// exchanges made with [`Exchanges::pinned_sync`] take it; the relay and
/// grant paths keep [`MAX_ANSWER_BODY`].
pub const MAX_SYNC_ANSWER_BODY: usize = 1_048_605;
/// How often a running helper is checked.
const POLL: Duration = Duration::from_millis(5);

/// Resolves a host name (tests replace it).
pub trait Resolve: Send + Sync {
    /// The addresses of `host` (no brackets) at `port`.
    ///
    /// # Errors
    /// The name did not resolve.
    fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>>;
}

/// The system resolver.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok((host, port).to_socket_addrs()?.collect())
    }
}

fn unmapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    }
}

/// Loopback, private (RFC 1918, IPv6 unique local) or link-local.
#[must_use]
pub fn is_lan(ip: IpAddr) -> bool {
    match unmapped(ip) {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => {
            let s = a.segments();
            a.is_loopback() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Whether an address may be used for a relay exchange (spec 15.4).
///
/// # Errors
/// Why not.
pub fn check_addr(ip: IpAddr, https: bool, allow_http_private: bool) -> Result<(), String> {
    let ip = unmapped(ip);
    let never =
        ip.is_unspecified() || ip.is_multicast() || matches!(ip, IpAddr::V4(a) if a.is_broadcast());
    if never {
        return Err(format!("{ip} is not a host address"));
    }
    if https || ip.is_loopback() || (allow_http_private && is_lan(ip)) {
        return Ok(());
    }
    if allow_http_private {
        Err(format!(
            "plain http only to private or loopback addresses, not {ip}"
        ))
    } else {
        Err(format!(
            "plain http only to this machine (or to private addresses with relay.allow_http_private), not {ip}"
        ))
    }
}

/// The relay address policy for one pinned origin.
#[derive(Clone)]
pub struct AddressPolicy {
    /// The only origin requests may go to.
    pub origin: RelayUrl,
    /// `relay.allow_http_private`.
    pub allow_http_private: bool,
    /// The resolver.
    pub resolver: Arc<dyn Resolve>,
}

impl std::fmt::Debug for AddressPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddressPolicy")
            .field("origin", &self.origin.origin())
            .field("allow_http_private", &self.allow_http_private)
            .finish_non_exhaustive()
    }
}

impl AddressPolicy {
    /// Checks a request URL: its origin must be the pinned one and its
    /// request-target printable ASCII starting with `/`; returns the
    /// checked addresses (at most [`MAX_ADDRS`]).
    ///
    /// # Errors
    /// [`ExchangeError::Policy`] for a refused URL or address,
    /// [`ExchangeError::Transport`] for a name that does not resolve.
    pub fn check(&self, url: &str) -> Result<Vec<SocketAddr>, ExchangeError> {
        let policy = |m: &str| ExchangeError::Policy(m.to_string());
        let (scheme, rest) = url.split_once("://").ok_or_else(|| policy("not a URL"))?;
        let slash = rest.find('/').ok_or_else(|| policy("no request-target"))?;
        let (authority, target) = rest.split_at(slash);
        if !target.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(policy("request-target is not printable ASCII"));
        }
        let origin = RelayUrl::parse(&format!("{scheme}://{authority}"))
            .map_err(|_| policy("not a relay URL"))?;
        if origin.origin() != self.origin.origin() {
            return Err(ExchangeError::Policy(format!(
                "{} is not the relay this daemon uses ({})",
                origin.origin(),
                self.origin.origin()
            )));
        }
        let host = origin.host();
        let port = origin.port();
        let literal = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let mut addrs: Vec<SocketAddr> = match literal.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => self
                .resolver
                .resolve(literal, port)
                .map_err(|e| ExchangeError::Transport(format!("{host} did not resolve: {e}")))?,
        };
        addrs.sort();
        addrs.dedup();
        addrs.truncate(MAX_ADDRS);
        if addrs.is_empty() {
            return Err(ExchangeError::Transport(format!("{host} has no address")));
        }
        for a in &addrs {
            check_addr(a.ip(), origin.is_https(), self.allow_http_private)
                .map_err(ExchangeError::Policy)?;
        }
        Ok(addrs)
    }
}

/// Text from the helper, made safe for logs and status (no control or
/// bidi characters, at most 200 bytes).
fn clean(m: &str) -> String {
    crabitty_session_proto::text::sanitize(m, 200)
}

/// Wipes header values (the enrolment token travels in one).
pub fn wipe_headers(h: &mut Vec<(String, String)>) {
    for (_, v) in h.iter_mut() {
        v.zeroize();
    }
    h.clear();
}

/// One exchange per `net-fetch` process.
#[derive(Clone, Debug)]
pub struct HelperExchange {
    /// The plugin tool.
    pub tool: PathBuf,
    /// The address policy.
    pub policy: AddressPolicy,
    /// The request's own deadline (the helper's `timeout_ms`).
    pub timeout: Duration,
    /// Set when the daemon stops: a running helper is killed.
    pub cancel: Arc<AtomicBool>,
    /// The largest answer body accepted ([`MAX_ANSWER_BODY`], or
    /// [`MAX_SYNC_ANSWER_BODY`] for sync).
    pub max_body: usize,
}

impl HelperExchange {
    fn run(&self, input: Zeroizing<Vec<u8>>) -> Result<Vec<u8>, ExchangeError> {
        let mut child = Command::new(&self.tool)
            .arg("net-fetch")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ExchangeError::Transport(format!("cannot run the network helper: {e}")))?;
        let mut stdin = child.stdin.take();
        let writer = std::thread::Builder::new()
            .name("sessiond-relay-write".into())
            .spawn(move || {
                if let Some(s) = stdin.as_mut() {
                    let _ = s.write_all(&input);
                }
                drop(input);
            });
        let mut stdout = child.stdout.take();
        let cap = (self.max_body + (64 << 10)) as u64;
        let reader = std::thread::Builder::new()
            .name("sessiond-relay-read".into())
            .spawn(move || {
                let mut buf = Vec::new();
                if let Some(s) = stdout.as_mut() {
                    let _ = s.take(cap).read_to_end(&mut buf);
                }
                buf
            });
        let end = Instant::now() + self.timeout + HELPER_SLACK;
        let outcome = loop {
            match child.try_wait() {
                Ok(Some(_)) => break Ok(()),
                Ok(None) if self.cancel.load(Ordering::Acquire) => {
                    break Err(ExchangeError::Transport("the daemon is stopping".into()));
                }
                Ok(None) if Instant::now() < end => std::thread::sleep(POLL),
                Ok(None) => break Err(ExchangeError::Timeout),
                Err(e) => break Err(ExchangeError::Transport(format!("network helper: {e}"))),
            }
        };
        if outcome.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(w) = writer {
            let _ = w.join();
        }
        let bytes = reader.ok().and_then(|r| r.join().ok()).unwrap_or_default();
        outcome.map(|()| bytes)
    }
}

impl Exchange for HelperExchange {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let HttpRequest {
            method,
            url,
            mut headers,
            body,
        } = r;
        let addrs = match self.policy.check(&url) {
            Ok(a) => a,
            Err(e) => {
                wipe_headers(&mut headers);
                return Err(e);
            }
        };
        let https = self.policy.origin.is_https();
        let mut req = HelperRequest {
            method,
            url,
            plain_http_private: self.policy.allow_http_private
                && !https
                && !addrs.iter().all(|a| a.ip().is_loopback()),
            addrs,
            headers,
            body,
            timeout_ms: u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
            max_body: self.max_body as u64,
        };
        let input = Zeroizing::new(req.encode());
        wipe_headers(&mut req.headers);
        let bytes = self.run(input)?;
        match HelperResponse::decode(&bytes) {
            Ok(HelperResponse::Ok {
                status,
                headers,
                body,
            }) => {
                if (300..400).contains(&status) {
                    return Err(ExchangeError::Policy(format!(
                        "the relay answered a redirect ({status}); redirects are refused"
                    )));
                }
                if body.len() > self.max_body {
                    return Err(ExchangeError::Transport("answer too large".into()));
                }
                Ok(HttpResponse {
                    status,
                    headers,
                    body,
                })
            }
            Ok(HelperResponse::Err(HelperErrorKind::Refused, m)) => {
                Err(ExchangeError::Policy(clean(&m)))
            }
            Ok(HelperResponse::Err(HelperErrorKind::TooLarge, _)) => {
                Err(ExchangeError::Transport("answer too large".into()))
            }
            Ok(HelperResponse::Err(HelperErrorKind::Failed, m)) if m == "timed out" => {
                Err(ExchangeError::Timeout)
            }
            Ok(HelperResponse::Err(HelperErrorKind::Failed, m)) => {
                Err(ExchangeError::Transport(clean(&m)))
            }
            Err(_) => Err(ExchangeError::Transport(
                "the network helper gave no answer".into(),
            )),
        }
    }
}

/// Makes the exchanges the agent and the watchers use (tests make
/// in-process ones).
pub trait Exchanges: Send + Sync {
    /// An exchange pinned to `origin`, with requests of `timeout`.
    fn pinned(&self, origin: &RelayUrl, timeout: Duration) -> Arc<dyn Exchange>;
    /// [`Exchanges::pinned`] for the sync service: answers up to
    /// [`MAX_SYNC_ANSWER_BODY`] (J2; the sync agent, WP-SYNCD, uses it).
    fn pinned_sync(&self, origin: &RelayUrl, timeout: Duration) -> Arc<dyn Exchange> {
        self.pinned(origin, timeout)
    }
}

/// [`HelperExchange`]s.
#[derive(Clone)]
pub struct HelperExchanges {
    /// The plugin tool.
    pub tool: PathBuf,
    /// `relay.allow_http_private`.
    pub allow_http_private: bool,
    /// The resolver.
    pub resolver: Arc<dyn Resolve>,
    /// Cancels every exchange (daemon stop).
    pub cancel: Arc<AtomicBool>,
}

impl std::fmt::Debug for HelperExchanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperExchanges")
            .field("tool", &self.tool)
            .field("allow_http_private", &self.allow_http_private)
            .finish_non_exhaustive()
    }
}

impl HelperExchanges {
    /// The helper exchange pinned to `origin` with this answer cap.
    #[must_use]
    pub fn helper(&self, origin: &RelayUrl, timeout: Duration, max_body: usize) -> HelperExchange {
        HelperExchange {
            tool: self.tool.clone(),
            policy: AddressPolicy {
                origin: origin.clone(),
                allow_http_private: self.allow_http_private,
                resolver: Arc::clone(&self.resolver),
            },
            timeout,
            cancel: Arc::clone(&self.cancel),
            max_body,
        }
    }
}

impl Exchanges for HelperExchanges {
    fn pinned(&self, origin: &RelayUrl, timeout: Duration) -> Arc<dyn Exchange> {
        Arc::new(self.helper(origin, timeout, MAX_ANSWER_BODY))
    }

    fn pinned_sync(&self, origin: &RelayUrl, timeout: Duration) -> Arc<dyn Exchange> {
        Arc::new(self.helper(origin, timeout, MAX_SYNC_ANSWER_BODY))
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    /// J2: the sync path takes a sealed 1 MiB blob; the relay and grant
    /// paths keep the inbox cap.
    #[test]
    fn the_sync_path_has_its_own_answer_cap() {
        let h = HelperExchanges {
            tool: PathBuf::from("/nonexistent"),
            allow_http_private: false,
            resolver: Arc::new(SystemResolver),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let origin = RelayUrl::parse("https://sync.example").unwrap();
        let t = Duration::from_secs(1);
        assert_eq!(h.helper(&origin, t, MAX_ANSWER_BODY).max_body, 192 << 10);
        assert_eq!(MAX_SYNC_ANSWER_BODY, 1_048_605);
        const {
            assert!(MAX_SYNC_ANSWER_BODY > MAX_ANSWER_BODY);
            // The helper itself carries bodies of this size.
            assert!(MAX_SYNC_ANSWER_BODY <= crabitty_plugin_host::net_helper::MAX_BODY);
        };
    }
}
