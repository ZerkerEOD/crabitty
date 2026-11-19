//! An in-process fake relay implementing spec 15.3 and 15.4 as an
//! [`Exchange`]: enrolment with the proof of possession, signed requests
//! (headers, ±300 s window on its own clock, key per role, seq per key and
//! role, signature over the raw request-target), the dead-man's switch,
//! watches with handle ownership, inboxes with cursors. It also records
//! how many requests of each key and role are in flight at once (the
//! client must never have two) and can inject failures.
//!
//! The hosted additions of supporter-services spec 10.1 and 10.3 (this
//! crate's `WIRE.md`): enrolment and renewal with a relay grant verified
//! under the test's grant key, `lapsed` past the grant's expiry and the
//! inbox's `service_ends`, push registration (with the device's public
//! key and, when required, its grant), deletion and sending, a `gone`
//! token and a `limited` switch, and a record of what was delivered.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_crypto::PublicKey;
use crabitty_relay_client::encoding::{
    b64_decode, b64_decode_len, hex_decode, hex_encode, parse_decimal,
};
use crabitty_relay_client::{
    Clock, Exchange, ExchangeError, HttpRequest, HttpResponse, ManualClock, enroll_proof_bytes,
    header_names, signed_bytes,
};
use serde_json::{Value, json};

pub const ORIGIN: &str = "http://relay.test";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FakeRole {
    Daemon,
    Device,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeState {
    Alive,
    Unreachable,
    Paused,
}

pub struct Daemon {
    pub key: PublicKey,
    /// The expiry of the grant it enrolled or renewed with (Unix s), if it
    /// enrolled with a grant.
    pub grant_exp_s: Option<u64>,
    pub interval_s: u64,
    pub deadline_s: u64,
    pub last_seen: u64,
    pub last_seq: u64,
    pub state: FakeState,
    pub beats: u64,
}

pub struct Device {
    pub key: PublicKey,
    pub last_seq: u64,
}

pub struct Watch {
    pub daemon: String,
    pub device: String,
    pub unreachable: Vec<u8>,
    pub recovered: Vec<u8>,
    /// `"push": true` in the PUT body (10.4; absent = false, as the Go
    /// relay reads it).
    pub push: bool,
}

#[derive(Clone)]
pub struct Notice {
    pub cursor: u64,
    pub handle: String,
    pub kind: &'static str,
    pub sealed: Vec<u8>,
    pub fired_at: u64,
}

pub struct PushReg {
    pub device: String,
    pub provider: String,
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivered {
    pub push_id: String,
    pub sealed: Vec<u8>,
    pub collapse: Option<String>,
}

#[derive(Default)]
pub struct State {
    /// The grant service's key; grant enrolment is refused without one.
    pub grant_key: Option<[u8; 32]>,
    /// Push registration needs a device grant (`static`/`remote`).
    pub require_device_grant: bool,
    pub pushes: HashMap<String, PushReg>,
    pub delivered: Vec<Delivered>,
    /// Push ids whose provider token is dead.
    pub gone: HashSet<String>,
    /// Sends answer `limited`.
    pub push_limited: bool,
    pub next_push: u8,
    pub tokens: HashSet<String>,
    pub daemons: HashMap<String, Daemon>,
    pub devices: HashMap<String, Device>,
    pub watches: HashMap<String, Watch>,
    pub inbox: HashMap<String, Vec<Notice>>,
    pub cursors: HashMap<String, u64>,
    /// Every request seen: (method, target, seq header).
    pub seen: Vec<(String, String, Option<u64>)>,
}

pub struct FakeRelay {
    pub clock: Arc<ManualClock>,
    pub state: Mutex<State>,
    in_flight: Mutex<HashMap<(String, FakeRole), usize>>,
    pub violations: AtomicUsize,
    pub delay: Mutex<Duration>,
    pub down: AtomicBool,
    pub inject: Mutex<VecDeque<Result<HttpResponse, ExchangeError>>>,
}

fn answer(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: serde_json::to_vec(&body).unwrap(),
    }
}

fn empty(status: u16) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![],
        body: vec![],
    }
}

fn err(code: &str) -> HttpResponse {
    let status = match code {
        "bad_request" => 400,
        "lapsed" | "not_entitled" => 402,
        "gone" => 410,
        "unauthorized" | "stale" => 401,
        "not_found" => 404,
        "replay" => 409,
        "too_large" => 413,
        "limited" => 429,
        _ => 500,
    };
    answer(status, json!({ "error": code }))
}

fn obj(body: &[u8], fields: &[&str]) -> Option<serde_json::Map<String, Value>> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let m = v.as_object()?.clone();
    (m.len() == fields.len() && fields.iter().all(|f| m.contains_key(*f))).then_some(m)
}

impl FakeRelay {
    pub fn new(wall_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            clock: Arc::new(ManualClock::new(wall_ms)),
            state: Mutex::new(State::default()),
            in_flight: Mutex::new(HashMap::new()),
            violations: AtomicUsize::new(0),
            delay: Mutex::new(Duration::ZERO),
            down: AtomicBool::new(false),
            inject: Mutex::new(VecDeque::new()),
        })
    }

    pub fn add_token(&self, t: &str) {
        self.state.lock().unwrap().tokens.insert(t.into());
    }

    pub fn inbox_len(&self, device: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .inbox
            .get(device)
            .map_or(0, Vec::len)
    }

    pub fn daemon_state(&self, key: &str) -> Option<FakeState> {
        self.state.lock().unwrap().daemons.get(key).map(|d| d.state)
    }

    pub fn set_grant_key(&self, k: [u8; 32]) {
        self.state.lock().unwrap().grant_key = Some(k);
    }

    pub fn delivered(&self) -> Vec<Delivered> {
        self.state.lock().unwrap().delivered.clone()
    }

    /// Whether a daemon enrolled with a grant is past its expiry.
    fn lapsed(d: &Daemon, now_ms: u64) -> bool {
        d.grant_exp_s
            .is_some_and(|e| now_ms > e.saturating_mul(1000))
    }

    /// Checks a relay grant for `sub` at the fake's clock: the token
    /// parses, verifies under the grant key, names the relay and `sub`,
    /// and has not expired (60 s of skew). Its expiry.
    fn check_grant(&self, st: &State, token: &str, sub: &str) -> Option<u64> {
        let key = st.grant_key?;
        let g = crabitty_grant::Grant::parse(token).ok()?;
        let now_s = self.clock.wall_ms() / 1000;
        (g.verify(&key)
            && g.svc == crabitty_grant::Service::Relay
            && g.sub.hex() == sub
            && g.exp_s + 60 >= now_s)
            .then_some(g.exp_s)
    }

    /// The dead-man's switch: alive daemons past their deadline become
    /// unreachable and fire their watches' `unreachable` notices.
    pub fn tick(&self) {
        let now = self.clock.wall_ms();
        let mut st = self.state.lock().unwrap();
        let late: Vec<String> = st
            .daemons
            .iter()
            .filter(|(_, d)| {
                d.state == FakeState::Alive
                    && now > d.last_seen + d.deadline_s * 1000
                    && !Self::lapsed(d, now)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in late {
            st.daemons.get_mut(&k).unwrap().state = FakeState::Unreachable;
            fire(&mut st, &k, "unreachable", now);
        }
    }

    fn handle(&self, r: &HttpRequest) -> HttpResponse {
        let Some(target) = r.url.strip_prefix(ORIGIN) else {
            return err("not_found");
        };
        let target = target.to_string();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let mut q = BTreeMap::new();
        for part in query.split('&').filter(|p| !p.is_empty()) {
            let Some((n, v)) = part.split_once('=') else {
                return err("bad_request");
            };
            let Some(v) = parse_decimal(v) else {
                return err("bad_request");
            };
            q.insert(n.to_string(), v);
        }
        if !r.body.is_empty() && r.header("content-type") != Some("application/json") {
            return err("bad_request");
        }
        if r.body.len() > 16 << 10 {
            return err("too_large");
        }
        if r.method == "POST" && path == "/v1/enroll" {
            return self.enroll(r);
        }
        let role = role_of(&r.method, path);
        // Signed request.
        let names = header_names();
        let vals: Vec<Option<&str>> = names.iter().map(|n| r.header(n)).collect();
        let (Some(k), Some(s), Some(t), Some(g)) = (vals[0], vals[1], vals[2], vals[3]) else {
            return err("unauthorized");
        };
        let (Some(seq), Some(time), Some(sig)) =
            (parse_decimal(s), parse_decimal(t), b64_decode_len(g, 64))
        else {
            return err("bad_request");
        };
        if hex_decode::<16>(k).is_none() {
            return err("bad_request");
        }
        let now = self.clock.wall_ms();
        if now.abs_diff(time) > 300_000 {
            return err("stale");
        }
        let sig: [u8; 64] = sig.try_into().unwrap();
        let mut st = self.state.lock().unwrap();
        st.seen.push((r.method.clone(), target.clone(), Some(seq)));
        // A device's push requests carry its public key (WIRE.md): the
        // relay learns a device key it has not seen in a watch.
        if role == FakeRole::Device && path.starts_with("/v1/push") {
            let Some(pk) = r.header(&crabitty_relay_client::public_key_header_name()) else {
                return err("unauthorized");
            };
            let Some(pk) = b64_decode_len(pk, 65).and_then(|b| PublicKey::from_sec1(&b).ok())
            else {
                return err("bad_request");
            };
            if pk.key_id().hex() != k {
                return err("unauthorized");
            }
            st.devices.entry(k.to_string()).or_insert(Device {
                key: pk,
                last_seq: 0,
            });
        }
        let (key, last) = match role {
            FakeRole::Daemon => match st.daemons.get(k) {
                Some(d) => (d.key.clone(), d.last_seq),
                None => return err("unauthorized"),
            },
            FakeRole::Device => match st.devices.get(k) {
                Some(d) => (d.key.clone(), d.last_seq),
                None => return err("unauthorized"),
            },
        };
        if !crabitty_crypto::verify(
            &key,
            &signed_bytes(&r.method, &target, seq, time, &r.body),
            &sig,
        ) {
            return err("unauthorized");
        }
        if seq <= last {
            return err("replay");
        }
        match role {
            FakeRole::Daemon => st.daemons.get_mut(k).unwrap().last_seq = seq,
            FakeRole::Device => st.devices.get_mut(k).unwrap().last_seq = seq,
        }
        let k = k.to_string();
        match (r.method.as_str(), path) {
            ("POST", "/v1/heartbeat") if Self::lapsed(&st.daemons[&k], now) => err("lapsed"),
            ("POST", "/v1/heartbeat") => {
                let iv = if r.body.is_empty() {
                    None
                } else {
                    let Some(m) = obj(&r.body, &["interval_s", "deadline_s"]) else {
                        return err("bad_request");
                    };
                    Some((
                        m["interval_s"].as_u64().unwrap(),
                        m["deadline_s"].as_u64().unwrap(),
                    ))
                };
                let d = st.daemons.get_mut(&k).unwrap();
                d.last_seen = now;
                d.beats += 1;
                if let Some((i, dl)) = iv {
                    d.interval_s = i;
                    d.deadline_s = dl;
                }
                let was = d.state;
                d.state = FakeState::Alive;
                if was == FakeState::Unreachable {
                    fire(&mut st, &k, "recovered", now);
                }
                empty(204)
            }
            ("POST", "/v1/bye") => {
                let was = st.daemons[&k].state;
                if was == FakeState::Unreachable {
                    fire(&mut st, &k, "recovered", now);
                }
                st.daemons.get_mut(&k).unwrap().state = FakeState::Paused;
                empty(204)
            }
            ("GET", "/v1/status") => {
                let n = st.watches.values().filter(|w| w.daemon == k).count();
                let d = &st.daemons[&k];
                let state = match d.state {
                    FakeState::Alive => "alive",
                    FakeState::Unreachable => "unreachable",
                    FakeState::Paused => "paused",
                };
                answer(
                    200,
                    json!({"state": state, "last_seen": d.last_seen, "interval_s": d.interval_s,
                           "deadline_s": d.deadline_s, "watches": n}),
                )
            }
            ("PUT", p) if p.starts_with("/v1/watch/") => {
                let h = &p["/v1/watch/".len()..];
                if hex_decode::<16>(h).is_none() {
                    return err("bad_request");
                }
                // `push` is optional and, when present, a boolean (relay
                // `WIRE.md`, "Notices by push").
                let Some(m) = obj(&r.body, &["device", "unreachable", "recovered"])
                    .or_else(|| obj(&r.body, &["device", "unreachable", "recovered", "push"]))
                else {
                    return err("bad_request");
                };
                let push = match m.get("push") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => return err("bad_request"),
                };
                let dec = |f: &str| m[f].as_str().and_then(b64_decode);
                let (Some(dev), Some(u), Some(rc)) =
                    (dec("device"), dec("unreachable"), dec("recovered"))
                else {
                    return err("bad_request");
                };
                let Ok(dev) = PublicKey::from_sec1(&dev) else {
                    return err("bad_request");
                };
                if let Some(w) = st.watches.get(h)
                    && w.daemon != k
                {
                    return err("not_found");
                }
                let dev_id = dev.key_id().hex();
                st.devices.entry(dev_id.clone()).or_insert(Device {
                    key: dev,
                    last_seq: 0,
                });
                st.watches.insert(
                    h.to_string(),
                    Watch {
                        daemon: k,
                        device: dev_id,
                        unreachable: u,
                        recovered: rc,
                        push,
                    },
                );
                empty(204)
            }
            ("DELETE", p) if p.starts_with("/v1/watch/") => {
                let h = p["/v1/watch/".len()..].to_string();
                match st.watches.get(&h) {
                    Some(w) if w.daemon == k => {
                        let dev = w.device.clone();
                        st.watches.remove(&h);
                        if let Some(ib) = st.inbox.get_mut(&dev) {
                            ib.retain(|n| n.handle != h);
                        }
                        empty(204)
                    }
                    _ => err("not_found"),
                }
            }
            ("GET", "/v1/inbox") => {
                let after = q.get("after").copied().unwrap_or(0);
                let wait = q.get("wait").copied().unwrap_or(0);
                if wait > 25 || q.keys().any(|n| n != "after" && n != "wait") {
                    return err("bad_request");
                }
                let ns: Vec<Value> = st
                    .inbox
                    .get(&k)
                    .map(|ib| {
                        ib.iter()
                            .filter(|n| n.cursor > after)
                            .take(100)
                            .map(|n| {
                                json!({"cursor": n.cursor, "handle": n.handle, "kind": n.kind,
                                       "sealed": crabitty_relay_client::encoding::b64_encode(&n.sealed),
                                       "fired_at": n.fired_at})
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let next = ns.last().map_or(after, |n| n["cursor"].as_u64().unwrap());
                let ends: Vec<Value> = st
                    .watches
                    .iter()
                    .filter(|(_, w)| w.device == k)
                    .filter_map(|(h, w)| {
                        let exp = st.daemons.get(&w.daemon)?.grant_exp_s? * 1000;
                        (now + 24 * 3_600_000 >= exp).then(|| json!({"handle": h, "ends_ms": exp}))
                    })
                    .collect();
                if ends.is_empty() {
                    answer(200, json!({"notices": ns, "next": next}))
                } else {
                    answer(
                        200,
                        json!({"notices": ns, "next": next, "service_ends": ends}),
                    )
                }
            }
            ("DELETE", "/v1/inbox") => {
                let Some(&through) = q.get("through") else {
                    return err("bad_request");
                };
                if let Some(ib) = st.inbox.get_mut(&k) {
                    ib.retain(|n| n.cursor > through);
                }
                empty(204)
            }
            ("PUT", "/v1/daemon/grant") => {
                let Some(m) = obj(&r.body, &["grant"]) else {
                    return err("bad_request");
                };
                let Some(tok) = m["grant"].as_str() else {
                    return err("bad_request");
                };
                let Some(exp) = self.check_grant(&st, tok, &k) else {
                    return err("unauthorized");
                };
                st.daemons.get_mut(&k).unwrap().grant_exp_s = Some(exp);
                empty(204)
            }
            ("POST", "/v1/push") => {
                if st.require_device_grant {
                    let ok = r
                        .header(&crabitty_relay_client::grant_header_name())
                        .and_then(|g| self.check_grant(&st, g, &k));
                    if ok.is_none() {
                        return err("unauthorized");
                    }
                }
                let Some(m) = obj(&r.body, &["provider", "token"]) else {
                    return err("bad_request");
                };
                let (Some(provider), Some(token)) = (m["provider"].as_str(), m["token"].as_str())
                else {
                    return err("bad_request");
                };
                if !matches!(provider, "fake" | "unifiedpush") || token.len() > 4096 {
                    return err("bad_request");
                }
                st.next_push += 1;
                let id = hex_encode(&[st.next_push; 16]);
                st.pushes.insert(
                    id.clone(),
                    PushReg {
                        device: k,
                        provider: provider.into(),
                        token: token.into(),
                    },
                );
                answer(201, json!({ "push_id": id }))
            }
            ("DELETE", p) if p.starts_with("/v1/push/") => {
                let id = &p["/v1/push/".len()..];
                match st.pushes.get(id) {
                    Some(reg) if reg.device == k => {
                        st.pushes.remove(id);
                        empty(204)
                    }
                    _ => err("not_found"),
                }
            }
            ("POST", p) if p.starts_with("/v1/push/") && p.ends_with("/send") => {
                if Self::lapsed(&st.daemons[&k], now) {
                    return err("lapsed");
                }
                let id = p["/v1/push/".len()..p.len() - "/send".len()].to_string();
                if hex_decode::<16>(&id).is_none() {
                    return err("bad_request");
                }
                let m: serde_json::Map<String, Value> = match serde_json::from_slice(&r.body) {
                    Ok(Value::Object(m)) => m,
                    _ => return err("bad_request"),
                };
                if !m.keys().all(|f| f == "sealed" || f == "collapse") {
                    return err("bad_request");
                }
                let Some(sealed) = m.get("sealed").and_then(Value::as_str).and_then(b64_decode)
                else {
                    return err("bad_request");
                };
                if sealed.len() > 640 || sealed.first() != Some(&1) {
                    return err("bad_request");
                }
                let collapse = match m.get("collapse") {
                    None => None,
                    Some(c) => match c.as_str().filter(|c| hex_decode::<16>(c).is_some()) {
                        Some(c) => Some(c.to_string()),
                        None => return err("bad_request"),
                    },
                };
                if !st.pushes.contains_key(&id) {
                    return err("not_found");
                }
                if st.gone.contains(&id) {
                    st.pushes.remove(&id);
                    return err("gone");
                }
                if st.push_limited {
                    return err("limited");
                }
                st.delivered.push(Delivered {
                    push_id: id,
                    sealed,
                    collapse,
                });
                empty(202)
            }
            _ => err("not_found"),
        }
    }

    fn enroll(&self, r: &HttpRequest) -> HttpResponse {
        let auth = r.header("authorization").unwrap_or("");
        let (token, grant) = if let Some(t) = auth.strip_prefix("Bearer ") {
            (t, false)
        } else if let Some(t) = auth.strip_prefix("Grant ") {
            (t, true)
        } else {
            return err("unauthorized");
        };
        let Some(m) = obj(&r.body, &["key", "pop", "interval_s", "deadline_s"]) else {
            return err("bad_request");
        };
        let (Some(point), Some(pop)) = (
            m["key"].as_str().and_then(|s| b64_decode_len(s, 65)),
            m["pop"].as_str().and_then(|s| b64_decode_len(s, 64)),
        ) else {
            return err("bad_request");
        };
        let (Some(interval_s), Some(deadline_s)) =
            (m["interval_s"].as_u64(), m["deadline_s"].as_u64())
        else {
            return err("bad_request");
        };
        let Ok(key) = PublicKey::from_sec1(&point) else {
            return err("bad_request");
        };
        let mut st = self.state.lock().unwrap();
        let grant_exp_s = if grant {
            match self.check_grant(&st, token, &key.key_id().hex()) {
                Some(e) => Some(e),
                None => return err("unauthorized"),
            }
        } else {
            if !st.tokens.contains(token) {
                return err("unauthorized");
            }
            None
        };
        let point: [u8; 65] = point.try_into().unwrap();
        let pop: [u8; 64] = pop.try_into().unwrap();
        if !crabitty_crypto::verify(&key, &enroll_proof_bytes(token, &point), &pop) {
            return err("unauthorized");
        }
        let now = self.clock.wall_ms();
        let id = key.key_id().hex();
        st.seen.push(("POST".into(), "/v1/enroll".into(), None));
        let d = st.daemons.entry(id.clone()).or_insert(Daemon {
            key,
            grant_exp_s,
            interval_s,
            deadline_s,
            last_seen: now,
            last_seq: 0,
            state: FakeState::Alive,
            beats: 0,
        });
        d.interval_s = interval_s;
        d.deadline_s = deadline_s;
        d.grant_exp_s = grant_exp_s;
        answer(
            201,
            json!({"daemon": id, "min_interval_s": 1, "relay_time": now}),
        )
    }

    fn flight_key(r: &HttpRequest) -> Option<(String, FakeRole)> {
        let k = r.header(&header_names()[0])?.to_string();
        let path = r.target().split('?').next().unwrap_or("");
        Some((k, role_of(&r.method, path)))
    }
}

/// The role a request is signed in: the inbox and a device's push
/// registration and deletion are the device's, everything else (sending
/// included) the daemon's.
fn role_of(method: &str, path: &str) -> FakeRole {
    let device_push = (method == "POST" && path == "/v1/push")
        || (method == "DELETE" && path.starts_with("/v1/push/"));
    if path == "/v1/inbox" || device_push {
        FakeRole::Device
    } else {
        FakeRole::Daemon
    }
}

fn fire(st: &mut State, daemon: &str, kind: &'static str, now: u64) {
    let hits: Vec<(String, String, Vec<u8>)> = st
        .watches
        .iter()
        .filter(|(_, w)| w.daemon == daemon)
        .map(|(h, w)| {
            let s = if kind == "unreachable" {
                &w.unreachable
            } else {
                &w.recovered
            };
            (h.clone(), w.device.clone(), s.clone())
        })
        .collect();
    for (h, dev, sealed) in hits {
        let c = st.cursors.entry(dev.clone()).or_insert(0);
        *c += 1;
        let cursor = *c;
        st.inbox.entry(dev).or_default().push(Notice {
            cursor,
            handle: h,
            kind,
            sealed,
            fired_at: now,
        });
    }
}

impl Exchange for FakeRelay {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        if let Some(x) = self.inject.lock().unwrap().pop_front() {
            return x;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(ExchangeError::Transport("connection refused".into()));
        }
        let fk = Self::flight_key(&r);
        if let Some(fk) = &fk {
            let mut f = self.in_flight.lock().unwrap();
            let n = f.entry(fk.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                self.violations.fetch_add(1, Ordering::SeqCst);
            }
        }
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let out = self.handle(&r);
        if let Some(fk) = &fk {
            *self.in_flight.lock().unwrap().get_mut(fk).unwrap() -= 1;
        }
        Ok(out)
    }
}

/// An exchange that forwards to a shared relay.
pub struct Shared(pub Arc<FakeRelay>);

impl Exchange for Shared {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.0.exchange(r)
    }
}

/// Hex of a key id, as the relay keys its maps.
pub fn kid(id: &crabitty_crypto::Identity) -> String {
    hex_encode(&id.key_id().0)
}
