//! An in-process sync server (spec 23.3: the sync crate's "in-process
//! fake server, for client unit tests"), written from the services'
//! `internal/sync/WIRE.md` alone: the same routes, order of checks,
//! statuses and bodies, over the [`Exchange`] seam, on an injected clock.
//! It passes the shared conformance vectors (`conformance/vectors/`), so
//! it answers as the Go server does for everything those cover; the Go
//! server remains the reference (the conformance suite runs against it
//! when the services checkout is present).
//!
//! Tests only: it keeps everything in memory, records every request it
//! receives ([`FakeSyncServer::requests`]) so a test can assert what a
//! server learns, and can be made to misbehave ([`FakeSyncServer::rewind`]
//! serves an old version: a rollback).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use hermitty_crypto::{KeyId, PublicKey, SIGNATURE_LEN};
use hermitty_grant::testing::Claims;
use hermitty_grant::{Grant, Service};
use hermitty_relay_client::encoding::{b64_decode, hex_decode, hex_encode, parse_decimal};
use hermitty_relay_client::{
    Clock, Exchange, ExchangeError, HttpRequest, HttpResponse, header_names, signed_bytes,
};

use crate::client::{MAX_BLOB, MAX_MAILBOX, MAX_VERSION, MIN_BLOB, RESERVED_NS, header_name};

/// The request window (±300 s).
const MAX_SKEW_MS: u64 = 300_000;
/// The grant expiry skew (±60 s, spec 9.2).
const GRANT_SKEW_S: u64 = 60;
/// Largest grant header.
const MAX_GRANT: usize = 2048;
/// Live blobs per namespace.
const MAX_BLOBS: u64 = 256;
/// Ciphertext bytes per namespace.
const MAX_NS_BYTES: u64 = 64 << 20;
/// Tombstones kept per namespace.
const MAX_TOMBSTONES: usize = 1024;
/// Mailbox entry lifetime.
const MAILBOX_TTL_MS: u64 = 600_000;
/// Mailbox puts per hour per bucket.
const MAILBOX_PER_HOUR: usize = 16;
/// Unexpired mailbox entries in all.
const MAX_MAILBOX_ENTRIES: usize = 65_536;
/// A key unused this long is forgotten.
const KEY_IDLE_MS: u64 = 3_600_000;

/// Who may use the server (spec 9.3's authorizers, as the sync server
/// sees them).
#[derive(Clone, Copy, Debug)]
pub enum Authorizer {
    /// `none`: grants are ignored; the namespace id is the capability.
    None,
    /// `static` or `remote`: a sync grant signed by this Ed25519 key on
    /// every route but mailbox `GET`/`DELETE`; namespaces bind to the
    /// grant's account.
    Grants {
        /// The grant key's public half.
        grant_key: [u8; 32],
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    List,
    BlobGet,
    BlobPut,
    BlobDelete,
    NsDelete,
    MailPut,
    MailGet,
    MailDelete,
}

impl Route {
    fn max_body(self) -> usize {
        match self {
            Self::BlobPut => MAX_BLOB,
            Self::MailPut => MAX_MAILBOX,
            _ => 0,
        }
    }
    fn needs_version(self) -> bool {
        matches!(self, Self::BlobPut | Self::BlobDelete)
    }
    fn needs_grant(self) -> bool {
        !matches!(self, Self::MailGet | Self::MailDelete)
    }
}

struct Blob {
    version: u64,
    /// `None`: a tombstone.
    data: Option<Vec<u8>>,
    changed_ms: u64,
}

#[derive(Default)]
struct Ns {
    acct: Option<[u8; 16]>,
    blobs: BTreeMap<[u8; 16], Blob>,
}

#[derive(Default)]
struct State {
    /// Per key id: last seq and last use.
    seqs: HashMap<KeyId, (u64, u64)>,
    namespaces: HashMap<[u8; 16], Ns>,
    /// Per mailbox id: wrap and creation time.
    mailbox: HashMap<[u8; 16], (Vec<u8>, u64)>,
    mail_rate: HashMap<String, Vec<u64>>,
    deny: HashSet<KeyId>,
}

/// The in-process sync server.
pub struct FakeSyncServer {
    clock: Arc<dyn Clock>,
    auth: Authorizer,
    state: Mutex<State>,
    log: Mutex<Vec<HttpRequest>>,
}

impl std::fmt::Debug for FakeSyncServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeSyncServer").finish_non_exhaustive()
    }
}

fn answer(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn err(code: &str) -> HttpResponse {
    let status = crate::ServerCode::from_wire(code).status();
    answer(
        status,
        vec![("Content-Type".into(), "application/json".into())],
        format!(r#"{{"error":"{code}"}}"#).into_bytes(),
    )
}

fn conflict(version: u64) -> HttpResponse {
    answer(
        409,
        vec![("Content-Type".into(), "application/json".into())],
        format!(r#"{{"error":"conflict","version":{version}}}"#).into_bytes(),
    )
}

fn no_content(version: u64) -> HttpResponse {
    let headers = if version == 0 {
        Vec::new()
    } else {
        vec![(header_name("Version"), version.to_string())]
    };
    answer(204, headers, Vec::new())
}

/// The values of a header (names match case-insensitively).
fn values<'a>(r: &'a HttpRequest, name: &str) -> Vec<&'a str> {
    r.headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

enum Parsed {
    Route(Route, [u8; 16], Option<[u8; 16]>),
    NoRoute,
    Bad,
}

fn parse_path(method: &str, path: &str) -> Parsed {
    let segs: Vec<&str> = path.split('/').collect();
    // "", "v1", "ns", ns, ...
    if segs.len() < 4 || !segs[0].is_empty() || segs[1] != "v1" || segs[2] != "ns" {
        return Parsed::NoRoute;
    }
    let rest = &segs[4..];
    let (route, id) = match (method, rest) {
        ("DELETE", []) => (Route::NsDelete, None),
        ("GET", ["blobs"]) => (Route::List, None),
        ("GET", ["blobs", id]) => (Route::BlobGet, Some(*id)),
        ("PUT", ["blobs", id]) => (Route::BlobPut, Some(*id)),
        ("DELETE", ["blobs", id]) => (Route::BlobDelete, Some(*id)),
        ("PUT", ["mailbox", id]) => (Route::MailPut, Some(*id)),
        ("GET", ["mailbox", id]) => (Route::MailGet, Some(*id)),
        ("DELETE", ["mailbox", id]) => (Route::MailDelete, Some(*id)),
        _ => return Parsed::NoRoute,
    };
    let Some(ns) = hex_decode::<16>(segs[3]) else {
        return Parsed::Bad;
    };
    let id = match id {
        None => None,
        Some(s) => match hex_decode::<16>(s) {
            Some(i) => Some(i),
            None => return Parsed::Bad,
        },
    };
    let mailbox = matches!(route, Route::MailPut | Route::MailGet | Route::MailDelete);
    if ns == RESERVED_NS && !mailbox {
        return Parsed::Bad;
    }
    Parsed::Route(route, ns, id)
}

struct Auth {
    key: KeyId,
    seq: u64,
    time: u64,
    sig: [u8; SIGNATURE_LEN],
    point: PublicKey,
    if_version: u64,
    grant: Option<String>,
}

/// The four signed headers, the public key, `If-Version` and the grant
/// header (`WIRE.md`'s order); `Err` is the error answer.
fn parse_auth(r: &HttpRequest, route: Route) -> Result<Auth, HttpResponse> {
    let [hk, hs, ht, hg] = header_names();
    let (k, s, t, g) = (
        values(r, &hk),
        values(r, &hs),
        values(r, &ht),
        values(r, &hg),
    );
    if k.is_empty() || s.is_empty() || t.is_empty() || g.is_empty() {
        return Err(err("unauthorized"));
    }
    if k.len() > 1 || s.len() > 1 || t.len() > 1 || g.len() > 1 {
        return Err(err("bad_request"));
    }
    let key = hex_decode::<16>(k[0]).map(KeyId);
    let seq = parse_decimal(s[0]);
    let time = parse_decimal(t[0]);
    let sig = b64_decode(g[0]).and_then(|v| <[u8; SIGNATURE_LEN]>::try_from(v).ok());
    let (Some(key), Some(seq), Some(time), Some(sig)) = (key, seq, time, sig) else {
        return Err(err("bad_request"));
    };
    let pk = values(r, &header_name("Public-Key"));
    let point = match pk.as_slice() {
        [] => return Err(err("unauthorized")),
        [p] => match b64_decode(p).and_then(|b| PublicKey::from_sec1(&b).ok()) {
            Some(p) => p,
            None => return Err(err("bad_request")),
        },
        _ => return Err(err("bad_request")),
    };
    if point.key_id() != key {
        return Err(err("unauthorized"));
    }
    let iv = values(r, &header_name("If-Version"));
    let if_version = if route.needs_version() {
        match iv.as_slice() {
            [v] => parse_decimal(v).ok_or_else(|| err("bad_request"))?,
            _ => return Err(err("bad_request")),
        }
    } else if !iv.is_empty() {
        return Err(err("bad_request"));
    } else {
        0
    };
    let gr = values(r, &header_name("Grant"));
    let grant = match gr.as_slice() {
        [] => None,
        [v] if !v.is_empty() && v.len() <= MAX_GRANT => Some((*v).to_owned()),
        _ => return Err(err("bad_request")),
    };
    Ok(Auth {
        key,
        seq,
        time,
        sig,
        point,
        if_version,
        grant,
    })
}

impl FakeSyncServer {
    /// A server under `auth` on `clock`.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, auth: Authorizer) -> Self {
        Self {
            clock,
            auth,
            state: Mutex::new(State::default()),
            log: Mutex::new(Vec::new()),
        }
    }

    /// Deny-lists a subject (its grants answer `unauthorized`).
    pub fn deny(&self, sub: KeyId) {
        self.state.lock().unwrap().deny.insert(sub);
    }

    /// Every request received so far.
    #[must_use]
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.log.lock().unwrap().clone()
    }

    /// The live version of a blob, if any.
    #[must_use]
    pub fn version(&self, ns: &[u8; 16], id: &[u8; 16]) -> Option<u64> {
        let st = self.state.lock().unwrap();
        st.namespaces
            .get(ns)
            .and_then(|n| n.blobs.get(id))
            .filter(|b| b.data.is_some())
            .map(|b| b.version)
    }

    /// Misbehaves: stores `data` as `version` of a blob whatever was there
    /// (a rollback when `version` is below the current one).
    pub fn rewind(&self, ns: &[u8; 16], id: &[u8; 16], version: u64, data: Vec<u8>) {
        let now = self.clock.wall_ms();
        let mut st = self.state.lock().unwrap();
        st.namespaces.entry(*ns).or_default().blobs.insert(
            *id,
            Blob {
                version,
                data: Some(data),
                changed_ms: now,
            },
        );
    }

    /// Answers one request (the [`Exchange`] without the log).
    #[must_use]
    pub fn handle(&self, r: &HttpRequest) -> HttpResponse {
        let now = self.clock.wall_ms();
        let target = r.target();
        if !target.starts_with('/') {
            return err("bad_request");
        }
        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (target, None),
        };
        if path == "/healthz" && r.method == "GET" && query.is_none() {
            return answer(
                200,
                vec![("Content-Type".into(), "text/plain".into())],
                b"ok".to_vec(),
            );
        }
        let (route, ns, id) = match parse_path(&r.method, path) {
            Parsed::NoRoute => return err("not_found"),
            Parsed::Bad => return err("bad_request"),
            Parsed::Route(..) if query.is_some() => return err("bad_request"),
            Parsed::Route(a, b, c) => (a, b, c),
        };
        // Body.
        let max = route.max_body();
        if r.body.len() > max {
            return err(if max == 0 { "bad_request" } else { "too_large" });
        }
        if !r.body.is_empty() {
            let ct = values(r, "Content-Type");
            let mt = ct.first().map(|c| {
                c.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            });
            if ct.len() != 1 || mt.as_deref() != Some("application/octet-stream") {
                return err("bad_request");
            }
        }
        let a = match parse_auth(r, route) {
            Ok(a) => a,
            Err(e) => return e,
        };
        if a.time.abs_diff(now) > MAX_SKEW_MS {
            return err("stale");
        }
        let signed = signed_bytes(&r.method, target, a.seq, a.time, &r.body);
        if !hermitty_crypto::verify(&a.point, &signed, &a.sig) {
            return err("unauthorized");
        }
        let mut acct = None;
        let mut lim = BTreeMap::new();
        if let Authorizer::Grants { grant_key } = self.auth
            && route.needs_grant()
        {
            let Some(tok) = a.grant.as_deref() else {
                return err("unauthorized");
            };
            let ok = Grant::parse(tok).ok().filter(|g| g.verify(&grant_key));
            let claims = ok.and_then(|_| Claims::of_token(tok));
            let denied = |c: &Claims| self.state.lock().unwrap().deny.contains(&c.sub);
            match claims {
                Some(c)
                    if c.svc == Service::Sync
                        && c.sub == a.key
                        && c.exp.saturating_add(GRANT_SKEW_S) >= now / 1000
                        && c.iat <= now / 1000 + GRANT_SKEW_S
                        && !denied(&c) =>
                {
                    acct = Some(c.acct);
                    lim = c.lim;
                }
                _ => return err("unauthorized"),
            }
        }
        if route == Route::BlobPut && (r.body.len() < MIN_BLOB || r.body[0] != 0x01) {
            return err("bad_request");
        }
        if route == Route::MailPut && r.body.is_empty() {
            return err("bad_request");
        }
        if route.needs_version() && a.if_version >= MAX_VERSION {
            return err("bad_request");
        }
        // The transaction: seq, then the route.
        let mut st = self.state.lock().unwrap();
        st.seqs
            .retain(|_, (_, used)| now.saturating_sub(*used) < KEY_IDLE_MS);
        st.mailbox
            .retain(|_, (_, at)| now.saturating_sub(*at) < MAILBOX_TTL_MS);
        let last = st.seqs.get(&a.key).map_or(0, |s| s.0);
        if a.seq <= last {
            return err("replay");
        }
        st.seqs.insert(a.key, (a.seq, now));
        let id = id.unwrap_or_default();
        let cap =
            |name: &str, technical: u64| lim.get(name).map_or(technical, |&v| v.min(technical));
        let bound_elsewhere = |st: &State| matches!((acct, st.namespaces.get(&ns).and_then(|n| n.acct)), (Some(c), Some(b)) if c != b);
        match route {
            Route::List => {
                if bound_elsewhere(&st) {
                    return err("forbidden");
                }
                let mut out = String::from(r#"{"blobs":["#);
                if let Some(n) = st.namespaces.get(&ns) {
                    let mut first = true;
                    for (bid, b) in &n.blobs {
                        let Some(d) = &b.data else { continue };
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        out.push_str(&format!(
                            r#"{{"id":"{}","version":{},"size":{},"sha256":"{}"}}"#,
                            hex_encode(bid),
                            b.version,
                            d.len(),
                            hex_encode(&hermitty_crypto::sha256(d))
                        ));
                    }
                }
                out.push_str("]}");
                answer(
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    out.into_bytes(),
                )
            }
            Route::BlobGet => {
                if bound_elsewhere(&st) {
                    return err("forbidden");
                }
                match st.namespaces.get(&ns).and_then(|n| n.blobs.get(&id)) {
                    Some(Blob {
                        version,
                        data: Some(d),
                        ..
                    }) => answer(
                        200,
                        vec![
                            ("Content-Type".into(), "application/octet-stream".into()),
                            (header_name("Version"), version.to_string()),
                        ],
                        d.clone(),
                    ),
                    _ => err("not_found"),
                }
            }
            Route::BlobPut => {
                if bound_elsewhere(&st) {
                    return err("forbidden");
                }
                let n = st.namespaces.entry(ns).or_default();
                let cur = n.blobs.get(&id);
                let c = cur.map_or(0, |b| b.version);
                if a.if_version != c {
                    return conflict(c);
                }
                let live = cur.is_some_and(|b| b.data.is_some());
                let mut count = n.blobs.values().filter(|b| b.data.is_some()).count() as u64;
                let mut total: u64 = n
                    .blobs
                    .values()
                    .filter_map(|b| b.data.as_ref().map(|d| d.len() as u64))
                    .sum();
                if live {
                    total -= cur
                        .and_then(|b| b.data.as_ref())
                        .map_or(0, |d| d.len() as u64);
                } else {
                    count += 1;
                }
                total += r.body.len() as u64;
                if count > cap("sync.blobs", MAX_BLOBS) || total > cap("sync.bytes", MAX_NS_BYTES) {
                    return err("limited");
                }
                if n.acct.is_none() {
                    n.acct = acct;
                }
                n.blobs.insert(
                    id,
                    Blob {
                        version: c + 1,
                        data: Some(r.body.clone()),
                        changed_ms: now,
                    },
                );
                no_content(c + 1)
            }
            Route::BlobDelete => {
                if bound_elsewhere(&st) {
                    return err("forbidden");
                }
                let Some(n) = st.namespaces.get_mut(&ns) else {
                    return err("not_found");
                };
                let v = match n.blobs.get(&id) {
                    Some(Blob {
                        version,
                        data: Some(_),
                        ..
                    }) => *version,
                    _ => return err("not_found"),
                };
                if a.if_version != v {
                    return conflict(v);
                }
                n.blobs.insert(
                    id,
                    Blob {
                        version: v + 1,
                        data: None,
                        changed_ms: now,
                    },
                );
                let mut tombs: Vec<([u8; 16], u64)> = n
                    .blobs
                    .iter()
                    .filter(|(_, b)| b.data.is_none())
                    .map(|(k, b)| (*k, b.changed_ms))
                    .collect();
                if tombs.len() > MAX_TOMBSTONES {
                    tombs.sort_by_key(|t| std::cmp::Reverse(t.1));
                    for (k, _) in &tombs[MAX_TOMBSTONES..] {
                        n.blobs.remove(k);
                    }
                }
                no_content(v + 1)
            }
            Route::NsDelete => {
                if bound_elsewhere(&st) {
                    return err("forbidden");
                }
                st.namespaces.remove(&ns);
                no_content(0)
            }
            Route::MailPut => {
                let bucket = if ns == RESERVED_NS {
                    format!("key:{}", a.key.hex())
                } else {
                    if bound_elsewhere(&st) {
                        return err("forbidden");
                    }
                    format!("ns:{}", hex_encode(&ns))
                };
                let entries = st.mailbox.len();
                let hits = st.mail_rate.entry(bucket).or_default();
                hits.retain(|&t| now.saturating_sub(t) < 3_600_000);
                if entries >= MAX_MAILBOX_ENTRIES || hits.len() >= MAILBOX_PER_HOUR {
                    return err("limited");
                }
                hits.push(now);
                if st.mailbox.contains_key(&id) {
                    return err("conflict");
                }
                st.mailbox.insert(id, (r.body.clone(), now));
                no_content(0)
            }
            Route::MailGet => match st.mailbox.remove(&id) {
                Some((w, _)) => answer(
                    200,
                    vec![("Content-Type".into(), "application/octet-stream".into())],
                    w,
                ),
                None => err("not_found"),
            },
            Route::MailDelete => match st.mailbox.remove(&id) {
                Some(_) => no_content(0),
                None => err("not_found"),
            },
        }
    }
}

impl Exchange for FakeSyncServer {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let out = self.handle(&r);
        self.log.lock().unwrap().push(r);
        Ok(out)
    }
}

/// An [`Exchange`] forwarding to a shared server.
#[derive(Clone, Debug)]
pub struct Shared(pub Arc<FakeSyncServer>);

impl Exchange for Shared {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.0.exchange(r)
    }
}
