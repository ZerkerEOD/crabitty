//! The sync server client (spec 11.4 as amended at J1; the services'
//! `internal/sync/WIRE.md` is normative for the bytes): signed requests in
//! the Phase 5 relay's format with the device key plus the
//! `<Brand>-Public-Key` header, the sync grant header on every route but
//! mailbox `GET` and `DELETE`, compare-and-swap by `<Brand>-If-Version`,
//! tombstones, namespace deletion and the join mailbox.
//!
//! The server is untrusted (threat model G9): every answer is checked
//! against its status, size cap and shape; a version below one this client
//! has seen for a blob is refused as a rollback and never returned; error
//! texts are this crate's own. One counter per key across every route
//! (the [`Sequencer`] hands out a fresh seq for every request, and a
//! refused request has still consumed it, as the server counts it).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use hermitty_crypto::KeySigner;
use hermitty_grant::{Grant, Service, ServiceUrl};
use hermitty_relay_client::answers::json_shape_ok;
use hermitty_relay_client::encoding::{b64_encode, hex_decode, hex_encode, parse_decimal};
use hermitty_relay_client::{
    Clock, Exchange, HttpRequest, HttpResponse, Role, Sequencer, SystemClock, header_names,
    signed_bytes,
};
use serde::Deserialize;

use crate::{ServerCode, SyncError};

/// Smallest sealed blob the server accepts (`0x01 ‖ nonce ‖ tag`).
pub const MIN_BLOB: usize = hermitty_crypto::SEAL_OVERHEAD;
/// Largest sealed blob the server accepts (1 MiB + 29 bytes).
pub const MAX_BLOB: usize = (1 << 20) + hermitty_crypto::SEAL_OVERHEAD;
/// Largest mailbox entry (11.3).
pub const MAX_MAILBOX: usize = 512;
/// The reserved namespace of the mailbox routes (`0…0`).
pub const RESERVED_NS: [u8; 16] = [0; 16];
/// The largest version a server stores (`If-Version` is below it).
pub(crate) const MAX_VERSION: u64 = (1 << 63) - 1;
/// Most entries in a list answer (the server's technical cap of 256 live
/// blobs per namespace).
pub(crate) const MAX_LIST_ENTRIES: usize = 256;
/// Largest list answer read: 256 entries of about 150 bytes, with room.
pub const MAX_LIST_ANSWER: usize = 64 << 10;
/// Largest error answer parsed; a longer one is an unknown error.
const MAX_ERROR_ANSWER: usize = 256;

/// `<Brand>-<suffix>`: the header names of `WIRE.md` (`Public-Key`,
/// `Grant`, `If-Version`, `Version`).
#[must_use]
pub fn header_name(suffix: &str) -> String {
    format!("{}-{suffix}", hermitty_brand::PROTOCOL_HEADER_PREFIX)
}

/// One blob as `GET /v1/ns/{ns}/blobs` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    /// Blob id.
    pub id: [u8; 16],
    /// Version.
    pub version: u64,
    /// Ciphertext size.
    pub size: u64,
    /// SHA-256 of the ciphertext.
    pub sha256: [u8; 32],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListJson {
    blobs: Vec<EntryJson>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryJson {
    id: String,
    version: u64,
    size: u64,
    sha256: String,
}

/// Parses a list answer: at most [`MAX_LIST_ANSWER`] bytes, exactly the
/// fields of `WIRE.md`, at most 256 entries in strictly increasing id
/// order, versions from 1 to 2^63 − 1, sizes within the blob bounds.
pub fn parse_list(body: &[u8]) -> Result<Vec<BlobInfo>, SyncError> {
    if body.len() > MAX_LIST_ANSWER {
        return Err(SyncError::Invalid("list answer (over its size cap)"));
    }
    if !json_shape_ok(body, 3) {
        return Err(SyncError::Invalid("list answer (JSON structure)"));
    }
    let l: ListJson =
        serde_json::from_slice(body).map_err(|_| SyncError::Invalid("list answer (JSON)"))?;
    if l.blobs.len() > MAX_LIST_ENTRIES {
        return Err(SyncError::Invalid("list answer (too many blobs)"));
    }
    let mut out: Vec<BlobInfo> = Vec::with_capacity(l.blobs.len());
    for e in l.blobs {
        let id = hex_decode::<16>(&e.id).ok_or(SyncError::Invalid("list answer (blob id)"))?;
        let sha256 = hex_decode::<32>(&e.sha256).ok_or(SyncError::Invalid("list answer (hash)"))?;
        if e.version == 0 || e.version > MAX_VERSION {
            return Err(SyncError::Invalid("list answer (version)"));
        }
        if e.size < MIN_BLOB as u64 || e.size > MAX_BLOB as u64 {
            return Err(SyncError::Invalid("list answer (size)"));
        }
        if out.last().is_some_and(|p| p.id >= id) {
            return Err(SyncError::Invalid("list answer (order)"));
        }
        out.push(BlobInfo {
            id,
            version: e.version,
            size: e.size,
            sha256,
        });
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorJson {
    error: String,
    #[serde(default)]
    version: Option<u64>,
}

/// The typed error of a non-success answer. A `409 conflict` carrying a
/// version is [`SyncError::Conflict`] (blob routes only, `blob`); a code
/// whose status disagrees with the answer's is [`ServerCode::Unknown`].
fn answer_error(r: &HttpResponse, blob: bool) -> SyncError {
    match r.status {
        300..=399 => return SyncError::Invalid("answer (redirect refused)"),
        400..=599 => {}
        _ => return SyncError::Invalid("answer (unexpected status)"),
    }
    let parsed = (r.body.len() <= MAX_ERROR_ANSWER && json_shape_ok(&r.body, 1))
        .then(|| serde_json::from_slice::<ErrorJson>(&r.body).ok())
        .flatten();
    let Some(e) = parsed else {
        return SyncError::Server {
            status: r.status,
            code: ServerCode::Unknown,
        };
    };
    let code = ServerCode::from_wire(&e.error);
    let code = if code.status() == r.status {
        code
    } else {
        ServerCode::Unknown
    };
    match (code, e.version) {
        (ServerCode::Conflict, Some(v)) if blob && v <= MAX_VERSION => SyncError::Conflict(v),
        (ServerCode::Conflict, Some(_)) => SyncError::Invalid("conflict answer (version)"),
        (ServerCode::Conflict, None) if blob => SyncError::Invalid("conflict answer (no version)"),
        (_, Some(_)) if code != ServerCode::Conflict => {
            SyncError::Invalid("error answer (unexpected version)")
        }
        _ => SyncError::Server {
            status: r.status,
            code,
        },
    }
}

/// The `<Brand>-Version` header of an answer, once, canonical decimal,
/// from 1 to 2^63 − 1.
fn version_header(r: &HttpResponse) -> Result<u64, SyncError> {
    let name = header_name("Version");
    let mut it = r
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(&name));
    let (Some((_, v)), None) = (it.next(), it.next()) else {
        return Err(SyncError::Invalid("answer (version header)"));
    };
    match parse_decimal(v) {
        Some(n) if (1..=MAX_VERSION).contains(&n) => Ok(n),
        _ => Err(SyncError::Invalid("answer (version header)")),
    }
}

/// A request's route class: which headers it carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Grantless {
    /// Every route but the two below: the grant header when there is one.
    No,
    /// Mailbox `GET` and `DELETE`: never a grant (11.4).
    Yes,
}

/// A blob's (namespace, id).
type BlobKey = ([u8; 16], [u8; 16]);

/// A client of one sync service for one device.
pub struct SyncClient {
    exchange: Arc<dyn Exchange>,
    url: ServiceUrl,
    device: Arc<dyn KeySigner>,
    grant: Mutex<Option<Grant>>,
    seq: Arc<Sequencer>,
    clock: Arc<dyn Clock>,
    /// The highest version seen per (namespace, blob id), for the rollback
    /// refusal (11.1).
    seen: Mutex<HashMap<BlobKey, u64>>,
}

impl std::fmt::Debug for SyncClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncClient")
            .field("url", &self.url)
            .field("device", &self.device.key_id().hex())
            .finish_non_exhaustive()
    }
}

impl SyncClient {
    /// A client. `grant` is the device's sync grant (required by servers
    /// under the `static` and `remote` authorizers, ignored under `none`).
    /// Signed times come from the system clock ([`SyncClient::with_clock`]
    /// for tests).
    #[must_use]
    pub fn new(
        exchange: Arc<dyn Exchange>,
        url: ServiceUrl,
        device: Arc<dyn KeySigner>,
        grant: Option<Grant>,
        seq: Arc<Sequencer>,
    ) -> Self {
        Self {
            exchange,
            url,
            device,
            grant: Mutex::new(grant),
            seq,
            clock: Arc::new(SystemClock::new()),
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// The same client with another clock (its wall reading signs).
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Replaces the grant (after a renewal).
    pub fn set_grant(&self, grant: Option<Grant>) {
        if let Ok(mut g) = self.grant.lock() {
            *g = grant;
        }
    }

    /// Records that `version` of a blob was seen (from `sync.json`, 11.2),
    /// so a lower one is refused from now on.
    pub fn note_seen(&self, ns: &[u8; 16], id: &[u8; 16], version: u64) {
        if let Ok(mut s) = self.seen.lock() {
            let e = s.entry((*ns, *id)).or_insert(0);
            *e = (*e).max(version);
        }
    }

    /// The highest version seen of a blob (0 if none).
    #[must_use]
    pub fn seen(&self, ns: &[u8; 16], id: &[u8; 16]) -> u64 {
        self.seen
            .lock()
            .ok()
            .and_then(|s| s.get(&(*ns, *id)).copied())
            .unwrap_or(0)
    }

    /// Refuses `offered` below the highest version seen, else records it.
    fn check_seen(&self, ns: &[u8; 16], id: &[u8; 16], offered: u64) -> Result<(), SyncError> {
        let seen = self.seen(ns, id);
        if offered < seen {
            return Err(SyncError::Rollback { seen, offered });
        }
        self.note_seen(ns, id, offered);
        Ok(())
    }

    fn grant_for_request(&self) -> Result<Option<String>, SyncError> {
        let g = self
            .grant
            .lock()
            .map_err(|_| SyncError::Service("grant lock poisoned".into()))?;
        match g.as_ref() {
            None => Ok(None),
            Some(g) if g.svc == Service::Sync && g.sub == self.device.key_id() => {
                Ok(Some(g.raw().to_owned()))
            }
            Some(_) => Err(SyncError::Invalid(
                "sync grant (for another key or service)",
            )),
        }
    }

    /// Signs and sends one request; returns the answer whatever its status.
    fn send(
        &self,
        method: &str,
        suffix: &str,
        grantless: Grantless,
        if_version: Option<u64>,
        body: Vec<u8>,
    ) -> Result<HttpResponse, SyncError> {
        let grant = if grantless == Grantless::Yes {
            None
        } else {
            self.grant_for_request()?
        };
        let url = self.url.endpoint(suffix);
        let mut req = HttpRequest {
            method: method.to_owned(),
            url,
            headers: Vec::with_capacity(8),
            body,
        };
        let target = req.target().to_owned();
        let key = self.device.key_id();
        let ticket = self
            .seq
            .begin(key, Role::Device, &self.url.origin())
            .map_err(|e| SyncError::Service(e.to_string()))?;
        let time = self.clock.wall_ms();
        let sig = self
            .device
            .sign(&signed_bytes(
                method,
                &target,
                ticket.seq(),
                time,
                &req.body,
            ))
            .map_err(|_| SyncError::Service("the device key could not sign".into()))?;
        let [k, s, t, g] = header_names();
        req.headers.push((k, key.hex()));
        req.headers.push((s, ticket.seq().to_string()));
        req.headers.push((t, time.to_string()));
        req.headers.push((g, b64_encode(&sig)));
        req.headers.push((
            header_name("Public-Key"),
            b64_encode(&self.device.public().sec1()),
        ));
        if !req.body.is_empty() {
            req.headers
                .push(("Content-Type".into(), "application/octet-stream".into()));
        }
        if let Some(v) = if_version {
            req.headers.push((header_name("If-Version"), v.to_string()));
        }
        if let Some(g) = grant {
            req.headers.push((header_name("Grant"), g));
        }
        let r = self.exchange.exchange(req).map_err(|e| {
            SyncError::Service(match e {
                hermitty_relay_client::ExchangeError::Policy(m) => {
                    format!("address refused: {m}")
                }
                hermitty_relay_client::ExchangeError::Transport(m) => format!("unreachable: {m}"),
                hermitty_relay_client::ExchangeError::Timeout => "timed out".into(),
            })
        });
        drop(ticket);
        r
    }

    fn ns_path(ns: &[u8; 16]) -> String {
        format!("/v1/ns/{}", hex_encode(ns))
    }

    fn check_ns(ns: &[u8; 16]) -> Result<(), SyncError> {
        if *ns == RESERVED_NS {
            return Err(SyncError::Invalid("namespace (the reserved one)"));
        }
        Ok(())
    }

    /// `GET /v1/ns/{ns}/blobs`: the live blobs. A version below one seen
    /// is refused as a rollback ([`SyncError::Rollback`]) and nothing is
    /// returned.
    pub fn list(&self, ns: &[u8; 16]) -> Result<Vec<BlobInfo>, SyncError> {
        Self::check_ns(ns)?;
        let suffix = format!("{}/blobs", Self::ns_path(ns));
        let r = self.send("GET", &suffix, Grantless::No, None, Vec::new())?;
        if r.status != 200 {
            return Err(answer_error(&r, true));
        }
        let list = parse_list(&r.body)?;
        for b in &list {
            let seen = self.seen(ns, &b.id);
            if b.version < seen {
                return Err(SyncError::Rollback {
                    seen,
                    offered: b.version,
                });
            }
        }
        for b in &list {
            self.note_seen(ns, &b.id, b.version);
        }
        Ok(list)
    }

    /// `GET /v1/ns/{ns}/blobs/{id}`: the sealed blob and its version
    /// (`404` is [`ServerCode::NotFound`]; a version below one seen is
    /// [`SyncError::Rollback`]).
    pub fn get(&self, ns: &[u8; 16], id: &[u8; 16]) -> Result<(Vec<u8>, u64), SyncError> {
        Self::check_ns(ns)?;
        let suffix = format!("{}/blobs/{}", Self::ns_path(ns), hex_encode(id));
        let r = self.send("GET", &suffix, Grantless::No, None, Vec::new())?;
        if r.status != 200 {
            return Err(answer_error(&r, true));
        }
        let v = version_header(&r)?;
        if r.body.len() < MIN_BLOB || r.body.len() > MAX_BLOB || r.body[0] != 0x01 {
            return Err(SyncError::Invalid("blob answer (framing)"));
        }
        self.check_seen(ns, id, v)?;
        Ok((r.body, v))
    }

    /// `PUT` with `If-Version: cas` (0 creates; after a delete the
    /// tombstone's version re-creates). Stores version `cas + 1` (checked
    /// against the answer's header). A lost race is
    /// [`SyncError::Conflict`] with the server's current version (refused
    /// as a rollback if below one seen).
    pub fn put(
        &self,
        ns: &[u8; 16],
        id: &[u8; 16],
        cas: u64,
        sealed: &[u8],
    ) -> Result<(), SyncError> {
        Self::check_ns(ns)?;
        if sealed.len() < MIN_BLOB || sealed.len() > MAX_BLOB || sealed[0] != 0x01 {
            return Err(SyncError::Invalid("sealed blob (framing)"));
        }
        if cas >= MAX_VERSION {
            return Err(SyncError::Invalid("If-Version"));
        }
        let suffix = format!("{}/blobs/{}", Self::ns_path(ns), hex_encode(id));
        let r = self.send("PUT", &suffix, Grantless::No, Some(cas), sealed.to_vec())?;
        self.cas_answer(ns, id, cas, &r)
    }

    /// `DELETE` with `If-Version: cas` (the live version): leaves a
    /// tombstone at `cas + 1`. `404` when absent or already deleted.
    pub fn delete(&self, ns: &[u8; 16], id: &[u8; 16], cas: u64) -> Result<(), SyncError> {
        Self::check_ns(ns)?;
        if cas >= MAX_VERSION {
            return Err(SyncError::Invalid("If-Version"));
        }
        let suffix = format!("{}/blobs/{}", Self::ns_path(ns), hex_encode(id));
        let r = self.send("DELETE", &suffix, Grantless::No, Some(cas), Vec::new())?;
        self.cas_answer(ns, id, cas, &r)
    }

    fn cas_answer(
        &self,
        ns: &[u8; 16],
        id: &[u8; 16],
        cas: u64,
        r: &HttpResponse,
    ) -> Result<(), SyncError> {
        if r.status != 204 {
            let e = answer_error(r, true);
            if let SyncError::Conflict(c) = e {
                self.check_seen(ns, id, c)?;
            }
            return Err(e);
        }
        if !r.body.is_empty() {
            return Err(SyncError::Invalid("answer (unexpected body)"));
        }
        let v = version_header(r)?;
        if v != cas + 1 {
            return Err(SyncError::Invalid("answer (version is not If-Version + 1)"));
        }
        self.check_seen(ns, id, v)
    }

    /// `DELETE /v1/ns/{ns}`: removes every blob and tombstone of the
    /// namespace (versions restart at 1, so the versions seen are
    /// forgotten).
    pub fn delete_namespace(&self, ns: &[u8; 16]) -> Result<(), SyncError> {
        Self::check_ns(ns)?;
        let r = self.send(
            "DELETE",
            &Self::ns_path(ns),
            Grantless::No,
            None,
            Vec::new(),
        )?;
        no_content(&r, false)?;
        if let Ok(mut s) = self.seen.lock() {
            s.retain(|(n, _), _| n != ns);
        }
        Ok(())
    }

    /// `PUT /v1/ns/0…0/mailbox/{id}` (1 to 512 bytes, 11.3): the entry is
    /// keyed by its id alone; `409` ([`ServerCode::Conflict`]) while an
    /// unexpired entry holds the id.
    pub fn mailbox_put(&self, id: &[u8; 16], wrap: &[u8]) -> Result<(), SyncError> {
        self.mailbox_put_in(&RESERVED_NS, id, wrap)
    }

    /// [`SyncClient::mailbox_put`] under the user's namespace (the form of
    /// 11.3; the server then rate-limits per namespace and checks its
    /// account binding).
    pub fn mailbox_put_in(
        &self,
        ns: &[u8; 16],
        id: &[u8; 16],
        wrap: &[u8],
    ) -> Result<(), SyncError> {
        if wrap.is_empty() || wrap.len() > MAX_MAILBOX {
            return Err(SyncError::Invalid("mailbox entry (1 to 512 bytes)"));
        }
        let suffix = format!("{}/mailbox/{}", Self::ns_path(ns), hex_encode(id));
        let r = self.send("PUT", &suffix, Grantless::No, None, wrap.to_vec())?;
        no_content(&r, false)
    }

    /// `GET /v1/ns/0…0/mailbox/{id}`, which deletes the entry: `None` when
    /// absent or expired. Sent without a grant (a joining device has none).
    pub fn mailbox_take(&self, id: &[u8; 16]) -> Result<Option<Vec<u8>>, SyncError> {
        let suffix = format!("{}/mailbox/{}", Self::ns_path(&RESERVED_NS), hex_encode(id));
        let r = self.send("GET", &suffix, Grantless::Yes, None, Vec::new())?;
        match r.status {
            200 if !r.body.is_empty() && r.body.len() <= MAX_MAILBOX => Ok(Some(r.body)),
            200 => Err(SyncError::Invalid("mailbox answer (length)")),
            _ => match answer_error(&r, false) {
                e if e.is_not_found() => Ok(None),
                e => Err(e),
            },
        }
    }

    /// `DELETE /v1/ns/0…0/mailbox/{id}` (`404`, [`ServerCode::NotFound`],
    /// when absent). Sent without a grant.
    pub fn mailbox_delete(&self, id: &[u8; 16]) -> Result<(), SyncError> {
        let suffix = format!("{}/mailbox/{}", Self::ns_path(&RESERVED_NS), hex_encode(id));
        let r = self.send("DELETE", &suffix, Grantless::Yes, None, Vec::new())?;
        no_content(&r, false)
    }
}

/// A `204` without a body.
fn no_content(r: &HttpResponse, blob: bool) -> Result<(), SyncError> {
    if r.status != 204 {
        return Err(answer_error(r, blob));
    }
    if !r.body.is_empty() {
        return Err(SyncError::Invalid("answer (unexpected body)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u16, body: &[u8]) -> HttpResponse {
        HttpResponse {
            status,
            headers: Vec::new(),
            body: body.to_vec(),
        }
    }

    #[test]
    fn error_answers_are_typed() {
        let e = answer_error(&resp(409, br#"{"error":"conflict","version":3}"#), true);
        assert!(matches!(e, SyncError::Conflict(3)));
        let e = answer_error(&resp(409, br#"{"error":"conflict"}"#), false);
        assert_eq!(e.code(), Some(ServerCode::Conflict));
        assert!(matches!(
            answer_error(&resp(409, br#"{"error":"conflict"}"#), true),
            SyncError::Invalid(_)
        ));
        assert_eq!(
            answer_error(&resp(409, br#"{"error":"replay"}"#), true).code(),
            Some(ServerCode::Replay)
        );
        for (s, c) in [
            (400, ServerCode::BadRequest),
            (401, ServerCode::Unauthorized),
            (401, ServerCode::Stale),
            (403, ServerCode::Forbidden),
            (404, ServerCode::NotFound),
            (413, ServerCode::TooLarge),
            (429, ServerCode::Limited),
            (500, ServerCode::Internal),
        ] {
            let body = format!(r#"{{"error":"{}"}}"#, c.as_str());
            assert_eq!(
                answer_error(&resp(s, body.as_bytes()), true).code(),
                Some(c)
            );
        }
        // A code whose status disagrees, junk, a long body: unknown.
        assert_eq!(
            answer_error(&resp(500, br#"{"error":"not_found"}"#), true).code(),
            Some(ServerCode::Unknown)
        );
        assert_eq!(
            answer_error(&resp(503, b"<html>"), true).code(),
            Some(ServerCode::Unknown)
        );
        assert!(matches!(
            answer_error(&resp(302, b""), true),
            SyncError::Invalid(_)
        ));
        assert!(matches!(
            answer_error(&resp(409, br#"{"error":"conflict","version":-1}"#), true),
            SyncError::Server {
                code: ServerCode::Unknown,
                ..
            }
        ));
    }

    #[test]
    fn list_answers_are_strict() {
        let ok = br#"{"blobs":[{"id":"00000000000000000000000000000001","version":1,"size":40,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"},{"id":"00000000000000000000000000000002","version":9,"size":29,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#;
        assert_eq!(parse_list(ok).unwrap().len(), 2);
        assert!(parse_list(br#"{"blobs":[]}"#).unwrap().is_empty());
        for bad in [
            &br#"{"blobs":[],"x":1}"#[..],
            br#"{"blobs":null}"#,
            br#"{}"#,
            br#"{"blobs":[{"id":"00000000000000000000000000000001","version":0,"size":40,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
            br#"{"blobs":[{"id":"00000000000000000000000000000001","version":1,"size":28,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
            br#"{"blobs":[{"id":"0000000000000000000000000000000A","version":1,"size":40,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
            br#"{"blobs":[{"id":"00000000000000000000000000000002","version":1,"size":40,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"},{"id":"00000000000000000000000000000001","version":1,"size":40,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
            br#"{"blobs":[{"id":"00000000000000000000000000000001","version":1.5,"size":40,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
        ] {
            assert!(parse_list(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }
}
