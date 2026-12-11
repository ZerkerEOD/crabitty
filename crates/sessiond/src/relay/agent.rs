//! The relay-agent thread (spec 3.3, 15.2, 15.4): every request of the
//! daemon key, one at a time. Heartbeats are sent when
//! [`RelayAgent::next_due_ms`] says, read from the injected clock; enrolment,
//! grants and unwatches come in as commands between heartbeats; a clean
//! stop sends `bye`.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use crabitty_crypto::PublicKey;
use crabitty_relay_client::encoding::{b64_encode, hex_encode};
use crabitty_relay_client::{
    BeatResult, EnrollToken, Exchange, Notice, NoticeHost, NoticeKind, NotifyKey, PushOutcome,
    RelayAgent, RelayError, RelayUrl, seal_notice,
};
use crabitty_session_proto::msg::{ErrorCode, HeartbeatResult, RelayEnrollment, WatchGranted};

use super::state::{Enrollment, Grant, MAX_GRANTS};
use super::{AGENT_TIMEOUT, BYE_TIMEOUT, Core, KEY_RETRY_MS, Refusal, lock, log};
use crate::msg::RelayMsg;

/// What the agent thread is asked to do.
pub(crate) enum Cmd {
    Enroll {
        url: RelayUrl,
        token: EnrollToken,
        reply: SyncSender<Result<(), Refusal>>,
    },
    Grant {
        device: PublicKey,
        label: String,
        reply: SyncSender<Result<WatchGranted, Refusal>>,
    },
    Unwatch {
        handle: [u8; 16],
        reply: SyncSender<Result<(), Refusal>>,
    },
    /// Supporter-services 10.2: a watch for a paired device sealed with
    /// its exporter-derived `K_notify` (no key travels).
    GrantKeyed {
        device: PublicKey,
        label: String,
        key: NotifyKey,
        /// 10.4: the relay also pushes the notices.
        push: bool,
        reply: SyncSender<Result<WatchGranted, Refusal>>,
    },
    /// Mobile spec 18.3: the device's `K_notify` epoch advanced; its
    /// paired watch, if this daemon granted one, is sealed again with the
    /// new epoch's key under the same handle, `push` as recorded. Answers
    /// whether there was one.
    Reseal {
        device: PublicKey,
        key: NotifyKey,
        reply: SyncSender<Result<bool, Refusal>>,
    },
    /// Supporter-services 10.3: a sealed push from the daemon key.
    SendPush {
        push_id: [u8; 16],
        sealed: Vec<u8>,
        collapse: Option<[u8; 16]>,
        reply: SyncSender<Result<PushOutcome, RelayError>>,
    },
    /// Supporter-services 10.1: a fresh relay grant (renewal, or enrolment
    /// with it at the configured relay).
    PresentGrant {
        grant: crabitty_crypto::zeroize::Zeroizing<String>,
        reply: SyncSender<Result<(), RelayError>>,
    },
    Wake,
    Stop {
        bye: bool,
        reply: SyncSender<Result<(), Refusal>>,
    },
}

struct Agent {
    core: Arc<Core>,
    agent: Option<(RelayAgent, Arc<dyn Exchange>)>,
    /// When to try loading the identity of a recorded enrolment again.
    retry_at: Option<u64>,
    resealed: bool,
    /// Whether this start's one sweep of the paired watches ran (after the
    /// first successful heartbeat; a failed re-seal before a restart is
    /// not remembered across it).
    swept: bool,
    /// `[relay]` as this thread last took it (hot reload).
    seen: crabitty_config::remote::Relay,
}

pub(crate) fn spawn(
    core: Arc<Core>,
    rx: Receiver<Cmd>,
) -> Result<std::thread::JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name("sessiond-relay-agent".into())
        .spawn(move || {
            let now = core.opts.clock.mono_ms();
            let seen = core.config();
            let mut a = Agent {
                core,
                agent: None,
                retry_at: Some(now),
                resealed: false,
                swept: false,
                seen,
            };
            a.run(&rx);
        })
        .map_err(|e| format!("no thread for the relay agent: {e}"))
}

/// The status snapshot's enrolment, from the state file and the live
/// agent's last heartbeat.
pub(crate) fn refresh_status(core: &Core) {
    refresh_with(core, None);
}

fn heartbeat_result(b: &BeatResult) -> HeartbeatResult {
    match b {
        BeatResult::Never => HeartbeatResult::Never,
        BeatResult::Ok { at_ms } => HeartbeatResult::Ok { at_ms: *at_ms },
        BeatResult::Failed { at_ms, error } => HeartbeatResult::Failed {
            at_ms: *at_ms,
            message: crabitty_session_proto::text::sanitize(&error.to_string(), 1024),
        },
    }
}

fn refresh_with(core: &Core, last: Option<HeartbeatResult>) {
    let st = core.state.get();
    let problem = lock(&core.problem).clone();
    // The last heartbeat itself, kept apart from what the status shows: a
    // problem shown in its place must not hide a later, different one.
    let last = {
        let mut beat = lock(&core.last_beat);
        if let Some(l) = last {
            *beat = l;
        }
        beat.clone()
    };
    let mut status = lock(&core.status);
    status.enrollment = st.enrollment.map(|e| {
        let last = match (&last, problem) {
            (HeartbeatResult::Never, Some(p)) => HeartbeatResult::Failed {
                at_ms: core.opts.clock.wall_ms(),
                message: crabitty_session_proto::text::sanitize(&p, 1024),
            },
            _ => last,
        };
        RelayEnrollment {
            url: e.url,
            key_id: e.key_id,
            interval_s: u32::try_from(e.interval_s).unwrap_or(u32::MAX),
            deadline_s: u32::try_from(e.deadline_s).unwrap_or(u32::MAX),
            last,
            watchers: u32::try_from(st.grants.len()).unwrap_or(u32::MAX),
        }
    });
}

/// The key id of a grant's device key (base64url SEC1).
fn device_id(b64: &str) -> Option<crabitty_crypto::KeyId> {
    let b = crabitty_relay_client::encoding::b64_decode(b64)?;
    Some(PublicKey::from_sec1(&b).ok()?.key_id())
}

fn relay_refusal(what: &str, e: &RelayError) -> Refusal {
    let code = match e {
        RelayError::Exchange(crabitty_relay_client::ExchangeError::Timeout) => ErrorCode::Timeout,
        RelayError::Busy => ErrorCode::Limited,
        RelayError::Invalid(_) => ErrorCode::Invalid,
        _ => ErrorCode::Failed,
    };
    Refusal::new(code, format!("{what}: {e}"))
}

impl Agent {
    fn run(&mut self, rx: &Receiver<Cmd>) {
        loop {
            let now = self.core.opts.clock.mono_ms();
            let due = self.next_due();
            let wait_ms = due.map_or(u64::MAX, |d| d.saturating_sub(now));
            let max = u64::try_from(self.core.opts.max_wait.as_millis()).unwrap_or(u64::MAX);
            match rx.recv_timeout(Duration::from_millis(wait_ms.min(max))) {
                Ok(Cmd::Stop { bye, reply }) => {
                    let r = self.stop(bye);
                    let _ = reply.send(r);
                    return;
                }
                Ok(cmd) => self.command(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.take_config();
            self.due_work();
        }
    }

    /// A reloaded `[relay]`: a new `url` drops the running agent (no
    /// `bye`: the host may come back to that relay) and resumes the
    /// recorded enrolment at once, which checks it against the new URL;
    /// new intervals go to the relay with the next heartbeat.
    fn take_config(&mut self) {
        let c = self.core.config();
        if c == self.seen {
            return;
        }
        let old = std::mem::replace(&mut self.seen, c);
        if old.url != self.seen.url {
            self.agent = None;
            self.resealed = false;
            self.retry_at = Some(self.core.opts.clock.mono_ms());
            return;
        }
        if (old.interval, old.deadline) != (self.seen.interval, self.seen.deadline)
            && let Some((a, _)) = self.agent.as_mut()
        {
            let iv = self.core.intervals();
            if let Err(e) = a.set_intervals(iv) {
                self.set_problem(Some(format!("relay.interval and relay.deadline: {e}")));
            }
        }
    }

    fn next_due(&self) -> Option<u64> {
        match &self.agent {
            Some((a, _)) => a.next_due_ms(),
            None => self.retry_at,
        }
    }

    /// The heartbeat when due; the recorded enrolment's identity when it
    /// is not loaded yet; the one-time re-seal after a label change.
    fn due_work(&mut self) {
        let now = self.core.opts.clock.mono_ms();
        if self.agent.is_none() {
            if self.retry_at.is_some_and(|t| now >= t) {
                self.resume_enrollment();
            }
            return;
        }
        if !self.resealed {
            self.resealed = true;
            self.reseal();
        }
        let Some((a, ex)) = self.agent.as_mut() else {
            return;
        };
        if let Some(r) = a.tick(&**ex) {
            if let Err(e) = &r {
                log(&format!("heartbeat failed: {e}"));
            }
            let last = heartbeat_result(a.last());
            refresh_with(&self.core, Some(last.clone()));
            self.core.to_actor(RelayMsg::Heartbeat(last));
            if r.is_ok() {
                self.retry_reseals();
            }
        }
    }

    /// Mobile spec 18.3, after a successful heartbeat: the paired watches
    /// whose re-seal failed are sealed again, each with its device's
    /// sealing epoch as the registry gives it now (a later change is not
    /// undone by an older retry). A device no longer registered, or
    /// without a notify key, drops its mark; so does a re-seal that finds
    /// no watch granted. A failure stays marked; one log line per
    /// heartbeat. On this thread: the daemon key keeps one request in
    /// flight. The first pass of a start also marks every granted watch
    /// of a device sealed above its pairing epoch, since a failure before
    /// the restart was not remembered: one request per such device, once
    /// per start.
    fn retry_reseals(&mut self) {
        let Some(lookup) = lock(&self.core.devices).clone() else {
            return;
        };
        if !self.swept {
            self.swept = true;
            for g in self.core.state.get().grants {
                if let Some(id) = device_id(&g.device)
                    && lookup(&id).is_some_and(|e| e.sealing_epoch() > 1)
                {
                    lock(&self.core.reseal_due).mark(&id);
                }
            }
        }
        let due = lock(&self.core.reseal_due).snapshot();
        let mut failed: Option<(usize, String)> = None;
        for (raw, generation) in due {
            let id = crabitty_crypto::KeyId(raw);
            let r = match lookup(&id) {
                Some(e) if e.sealing_epoch() > 0 => self.reseal_entry(&e),
                _ => Ok(()),
            };
            match r {
                Ok(()) => lock(&self.core.reseal_due).done(&raw, generation),
                Err(m) => {
                    let n = failed.as_ref().map_or(0, |f| f.0);
                    failed = Some((n + 1, m));
                }
            }
        }
        if let Some((n, m)) = failed {
            log(&format!(
                "{n} paired watch re-seal(s) to try again after the next heartbeat: {m}"
            ));
        }
    }

    /// The watch granted to `e`'s device sealed with the `K_notify` of its
    /// sealing epoch (no watch: nothing to do).
    fn reseal_entry(&mut self, e: &crabitty_pairing::DeviceEntry) -> Result<(), String> {
        let store = self
            .core
            .ids
            .store()
            .ok_or("this daemon has no key store")?;
        let k = crate::push::load_k_notify(&**store, &e.key_id(), e.sealing_epoch())?;
        self.reseal_keyed(&e.key, NotifyKey::from_bytes(*k))
            .map(|_| ())
            .map_err(|r| r.message)
    }

    fn set_problem(&self, p: Option<String>) {
        *lock(&self.core.problem) = p;
        refresh_status(&self.core);
    }

    /// The agent for the enrolment recorded in the state file, once its
    /// identity loads (retried while the key store cannot give it).
    fn resume_enrollment(&mut self) {
        self.retry_at = None;
        let Some(e) = self.core.state.get().enrollment else {
            return;
        };
        let Ok(url) = RelayUrl::parse(&e.url) else {
            return;
        };
        let configured = &self.core.config().url;
        if !configured.is_empty()
            && RelayUrl::parse(configured)
                .map(|c| c.origin().to_string())
                .ok()
                != Some(url.origin().to_string())
        {
            self.set_problem(Some(format!(
                "relay.url names another relay than the enrolled {}: no heartbeats until this host enrols with it",
                url.origin()
            )));
            return;
        }
        let id = match self.core.ids.get(false) {
            Ok(id) => id,
            Err(m) => {
                self.set_problem(Some(format!("no heartbeats: {m}")));
                self.retry_at = Some(self.core.opts.clock.mono_ms() + KEY_RETRY_MS);
                return;
            }
        };
        if id.key_id().hex() != e.key_id {
            self.set_problem(Some(
                "the identity in the key store is not the enrolled key: enrol again".into(),
            ));
            return;
        }
        match self.make_agent(url, id, true) {
            Ok(a) => {
                self.agent = Some(a);
                self.set_problem(None);
            }
            Err(m) => self.set_problem(Some(m)),
        }
    }

    fn make_agent(
        &self,
        url: RelayUrl,
        id: Arc<crabitty_crypto::Identity>,
        enrolled: bool,
    ) -> Result<(RelayAgent, Arc<dyn Exchange>), String> {
        let ex = self.core.pinned(&url, AGENT_TIMEOUT);
        let a = RelayAgent::new(
            url,
            id,
            Arc::clone(&self.core.seqs),
            Arc::clone(&self.core.opts.clock),
            self.core.intervals(),
            enrolled,
        )
        .map_err(|e| e.to_string())?;
        Ok((a, ex))
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Enroll { url, token, reply } => {
                let r = self.enroll(url, &token);
                drop(token);
                let _ = reply.send(r);
            }
            Cmd::Grant {
                device,
                label,
                reply,
            } => {
                let _ = reply.send(self.grant(&device, label, None, false));
            }
            Cmd::Unwatch { handle, reply } => {
                let _ = reply.send(self.unwatch(&handle));
            }
            Cmd::GrantKeyed {
                device,
                label,
                key,
                push,
                reply,
            } => {
                let _ = reply.send(self.grant(&device, label, Some(key), push));
            }
            Cmd::Reseal { device, key, reply } => {
                let _ = reply.send(self.reseal_keyed(&device, key));
            }
            Cmd::SendPush {
                push_id,
                sealed,
                collapse,
                reply,
            } => {
                let r = match self.agent.as_mut() {
                    Some((a, ex)) => a.send_push(&**ex, &push_id, &sealed, collapse.as_ref()),
                    None => Err(RelayError::NotEnrolled),
                };
                let _ = reply.send(r);
            }
            Cmd::PresentGrant { grant, reply } => {
                let _ = reply.send(self.present_grant(&grant));
            }
            Cmd::Wake | Cmd::Stop { .. } => {}
        }
    }

    fn enroll(&mut self, url: RelayUrl, token: &EnrollToken) -> Result<(), Refusal> {
        let configured = &self.core.config().url;
        if !configured.is_empty()
            && RelayUrl::parse(configured)
                .map(|c| c.origin().to_string())
                .ok()
                != Some(url.origin().to_string())
        {
            return Err(Refusal::new(
                ErrorCode::Invalid,
                format!(
                    "relay.url in the configuration names another relay than {}",
                    url.origin()
                ),
            ));
        }
        let st = self.core.state.get();
        if let Some(e) = &st.enrollment
            && e.url != url.origin()
            && !st.grants.is_empty()
        {
            return Err(Refusal::new(
                ErrorCode::Invalid,
                format!(
                    "this host has watches through {}: remove them (relay unwatch on each watcher) before enrolling with another relay",
                    e.url
                ),
            ));
        }
        let id = self.core.ids.get(true).map_err(Refusal::failed)?;
        let (mut agent, ex) = self
            .make_agent(url.clone(), id, false)
            .map_err(Refusal::failed)?;
        let answer = agent
            .enroll(&*ex, token)
            .map_err(|e| relay_refusal("enrolment refused", &e))?;
        let iv = agent.intervals();
        let key_id = hex_encode(&answer.daemon);
        self.core
            .state
            .update(|s| {
                s.enrollment = Some(Enrollment {
                    url: url.origin().to_string(),
                    key_id,
                    interval_s: iv.interval_s,
                    deadline_s: iv.deadline_s,
                });
            })
            .map_err(|e| Refusal::failed(format!("the relay state could not be written: {e}")))?;
        // The previous relay (another origin) learns that this daemon left
        // it cleanly, so it raises no alarm.
        if let Some((mut old, old_ex)) = self.agent.take()
            && old.relay().origin() != url.origin()
            && old.is_enrolled()
        {
            let _ = old.bye(&*old_ex);
        }
        let skew = agent.clock_skew_ms(&answer);
        self.agent = Some((agent, ex));
        self.resealed = true;
        self.retry_at = None;
        self.set_problem(None);
        refresh_with(&self.core, Some(HeartbeatResult::Never));
        if skew.unsigned_abs() > u128::from(crabitty_relay_client::CLOCK_WINDOW_MS) {
            return Err(Refusal::failed(format!(
                "enrolled with {}, but this clock and the relay's differ by {} s: every heartbeat is refused until they agree",
                url.origin(),
                skew.unsigned_abs() / 1000
            )));
        }
        Ok(())
    }

    /// Supporter-services 10.1: renews the relay grant when enrolled;
    /// otherwise enrols with it at the configured relay (recorded as an
    /// enrolment made with a token is).
    fn present_grant(&mut self, grant: &str) -> Result<(), RelayError> {
        if let Some((a, ex)) = self.agent.as_mut() {
            return a.renew_grant(&**ex, grant);
        }
        let configured = self.core.config().url;
        if configured.is_empty() {
            return Err(RelayError::NotEnrolled);
        }
        let url = RelayUrl::parse(&configured)?;
        let id = self
            .core
            .ids
            .get(true)
            .map_err(|_| RelayError::Invalid("the daemon identity (key store)"))?;
        let (mut agent, ex) = self
            .make_agent(url.clone(), id, false)
            .map_err(|_| RelayError::Invalid("relay agent"))?;
        let answer = agent.enroll_with_grant(&*ex, grant)?;
        let iv = agent.intervals();
        let key_id = hex_encode(&answer.daemon);
        self.core
            .state
            .update(|s| {
                s.enrollment = Some(Enrollment {
                    url: url.origin().to_string(),
                    key_id,
                    interval_s: iv.interval_s,
                    deadline_s: iv.deadline_s,
                });
            })
            .map_err(RelayError::Seq)?;
        self.agent = Some((agent, ex));
        self.resealed = true;
        self.retry_at = None;
        self.set_problem(None);
        refresh_with(&self.core, Some(HeartbeatResult::Never));
        Ok(())
    }

    fn seal_pair(
        &self,
        key: &NotifyKey,
        handle: &[u8; 16],
        label: &str,
        tags: &[String],
    ) -> Result<(Vec<u8>, Vec<u8>), Refusal> {
        let host = NoticeHost {
            id: self.core.opts.host.id.clone(),
            label: label.to_string(),
            tags: tags.to_vec(),
        };
        let at = self.core.opts.clock.wall_ms();
        let seal = |kind| {
            seal_notice(
                key,
                handle,
                &Notice {
                    kind,
                    host: host.clone(),
                    prepared_at: at,
                },
            )
            .map_err(|e| Refusal::new(ErrorCode::Invalid, e.to_string()))
        };
        Ok((seal(NoticeKind::Unreachable)?, seal(NoticeKind::Recovered)?))
    }

    fn host_label(&self) -> String {
        crabitty_session_proto::text::sanitize(&self.core.opts.host.label, super::HOST_LABEL_MAX)
    }

    /// A watch for `device`; `key` is its `K_notify` when the device
    /// derived it with this daemon (supporter-services 10.2), else a new
    /// random one is made and travels in the answer (15.2). `push`: the
    /// relay also pushes the notices to the device (10.4).
    fn grant(
        &mut self,
        device: &PublicKey,
        watcher_label: String,
        key: Option<NotifyKey>,
        push: bool,
    ) -> Result<WatchGranted, Refusal> {
        if self.agent.is_none() {
            return Err(Refusal::new(
                ErrorCode::Invalid,
                "this host is not enrolled with a relay (relay enroll URL)",
            ));
        }
        let st = self.core.state.get();
        let device_b64 = b64_encode(&device.sec1());
        let existing = st.grants.iter().find(|g| g.device == device_b64);
        if existing.is_none() && st.grants.len() >= MAX_GRANTS {
            return Err(Refusal::new(
                ErrorCode::Limit,
                format!("at most {MAX_GRANTS} watches per host"),
            ));
        }
        // One watch per watcher: asking again replaces it under the same
        // handle with a new key.
        let handle: [u8; 16] = match existing
            .and_then(|g| crabitty_relay_client::encoding::hex_decode::<16>(&g.handle))
        {
            Some(h) => h,
            None => crabitty_crypto::random::<16>()
                .map_err(|e| Refusal::failed(format!("no random source: {e}")))?,
        };
        let key = match key {
            Some(k) => k,
            None => {
                let k = crabitty_crypto::zeroize::Zeroizing::new(
                    crabitty_crypto::random::<32>()
                        .map_err(|e| Refusal::failed(format!("no random source: {e}")))?,
                );
                NotifyKey::from_bytes(*k)
            }
        };
        let label = self.host_label();
        let tags = self.core.opts.host.tags.clone();
        let at = self.core.opts.clock.wall_ms();
        let (u, r) = self.seal_pair(&key, &handle, &label, &tags)?;
        let hex = hex_encode(&handle);
        let name = format!("grant-{hex}");
        let existing = existing.is_some();
        self.core.put_key(&name, &key).map_err(Refusal::failed)?;
        let Some((agent, ex)) = self.agent.as_mut() else {
            return Err(Refusal::failed("the relay agent stopped"));
        };
        if let Err(e) = agent.put_watch_with(&**ex, &handle, device, &u, &r, push) {
            if !existing {
                self.core.delete_key(&name);
            }
            return Err(relay_refusal("the relay refused the watch", &e));
        }
        let relay_url = agent.relay().origin().to_string();
        let deadline_s = u32::try_from(agent.intervals().deadline_s).unwrap_or(u32::MAX);
        let grant = Grant {
            handle: hex.clone(),
            device: device_b64,
            watcher_label,
            label: label.clone(),
            tags,
            created_ms: at,
            push,
        };
        self.core
            .state
            .update(|s| {
                s.grants.retain(|g| g.handle != hex);
                s.grants.push(grant);
            })
            .map_err(|e| Refusal::failed(format!("the relay state could not be written: {e}")))?;
        refresh_status(&self.core);
        Ok(WatchGranted {
            handle,
            k_notify: *key.bytes(),
            relay_url,
            host_id: self.core.opts.host.id.clone(),
            host_label: label,
            deadline_s,
        })
    }

    /// Mobile spec 18.3: the watch granted to `device` sealed again with
    /// `key` (its new `K_notify` epoch): `PUT /v1/watch/{handle}` with the
    /// new sealed notices under the same handle, the watcher label and
    /// `push` as `relay.json` records them, the stored key replaced.
    /// `false`: no watch was granted to that device.
    fn reseal_keyed(&mut self, device: &PublicKey, key: NotifyKey) -> Result<bool, Refusal> {
        let device_b64 = b64_encode(&device.sec1());
        let Some(g) = self
            .core
            .state
            .get()
            .grants
            .into_iter()
            .find(|g| g.device == device_b64)
        else {
            return Ok(false);
        };
        self.grant(device, g.watcher_label, Some(key), g.push)
            .map(|_| true)
    }

    fn unwatch(&mut self, handle: &[u8; 16]) -> Result<(), Refusal> {
        let hex = hex_encode(handle);
        if !self.core.state.get().grants.iter().any(|g| g.handle == hex) {
            return Err(Refusal::new(
                ErrorCode::NotFound,
                "no watch with that handle was granted here",
            ));
        }
        if let Some((agent, ex)) = self.agent.as_mut() {
            agent
                .delete_watch(&**ex, handle)
                .map_err(|e| relay_refusal("the relay did not remove the watch", &e))?;
        }
        self.core
            .state
            .update(|s| s.grants.retain(|g| g.handle != hex))
            .map_err(|e| Refusal::failed(format!("the relay state could not be written: {e}")))?;
        self.core.delete_key(&format!("grant-{hex}"));
        refresh_status(&self.core);
        Ok(())
    }

    /// Re-seals the granted watches whose label or tags changed since
    /// they were sealed (spec 15.3: a re-seal only then), once per start.
    fn reseal(&mut self) {
        let label = self.host_label();
        let tags = self.core.opts.host.tags.clone();
        let stale: Vec<Grant> = self
            .core
            .state
            .get()
            .grants
            .into_iter()
            .filter(|g| g.label != label || g.tags != tags)
            .collect();
        for g in stale {
            let (Some(handle), Some(device)) = (
                crabitty_relay_client::encoding::hex_decode::<16>(&g.handle),
                crabitty_relay_client::encoding::b64_decode(&g.device)
                    .and_then(|b| PublicKey::from_sec1(&b).ok()),
            ) else {
                continue;
            };
            let key = match self.core.get_key(&format!("grant-{}", g.handle)) {
                Ok(k) => k,
                Err(e) => {
                    log(&format!("cannot re-seal a watch: {e}"));
                    continue;
                }
            };
            let Ok((u, r)) = self.seal_pair(&key, &handle, &label, &tags) else {
                continue;
            };
            let Some((agent, ex)) = self.agent.as_mut() else {
                return;
            };
            match agent.put_watch_with(&**ex, &handle, &device, &u, &r, g.push) {
                Ok(()) => {
                    let (l, t) = (label.clone(), tags.clone());
                    let _ = self.core.state.update(|s| {
                        for x in &mut s.grants {
                            if x.handle == g.handle {
                                x.label.clone_from(&l);
                                x.tags.clone_from(&t);
                            }
                        }
                    });
                }
                Err(e) => log(&format!("cannot re-seal a watch: {e}")),
            }
        }
    }

    fn stop(&mut self, bye: bool) -> Result<(), Refusal> {
        let Some((mut agent, _)) = self.agent.take() else {
            return Ok(());
        };
        if !bye || !agent.is_enrolled() {
            return Ok(());
        }
        let ex = self.core.pinned(agent.relay(), BYE_TIMEOUT);
        agent.bye(&*ex).map_err(|e| {
            log(&format!("bye not delivered: {e}"));
            relay_refusal("bye", &e)
        })
    }
}
