//! What the daemon's plugins read from panes and write to them
//! (session-control 11, 33.5): every write goes through the access log,
//! and every read leaves an access-log record. Nobody is asked: a write the
//! plugin's `pty.write` grant allows is typed at once.
//!
//! A write never holds the actor. It waits in the line of its plugin and
//! pane, so that the writes of one plugin to one pane are made in the
//! order they came, and goes through these stages:
//!
//! 1. **Behind**: an earlier write of the same plugin to the same pane is
//!    not decided yet.
//! 2. Its turn: the pane is looked at and the bytes are built once (the
//!    engine's paste encoding for a paste). That one buffer is what is
//!    hashed and logged and what is written.
//! 3. **Logging**: the `plugin_write` record goes to the access log, handed
//!    again every [`LOG_RETRY`] while the log's queue is full, for at most
//!    the log wait; then the write fails.
//! 4. The pane is looked at once more, and the bytes are written, once, in
//!    one piece. The plugin's call is answered.
//!
//! Nothing here retries a write, keeps it for later or splits it: each
//! write is decided once, and the plugin host never sends one again.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
use crabitty_session_transport::PeerKind;

use super::super::{Actor, now_ms};
use super::write::LOG_RETRY;
use crate::control::{self};
use crate::msg::{AccessAction, AccessRecord, ControlAccess, Handed};
use crate::plugins::PluginSend;

const NO_PANE: &str = "no such pane";
const PANE_ENDED: &str = "the program in this pane has ended";
/// The answer of a write that could not be carried on.
const NOT_MADE: &str = "the write could not be made; nothing was written";

/// The one buffer of a write, and what it was built against.
struct Built {
    out: Vec<u8>,
    instance: Instance,
    /// The pane's program asked for bracketed paste when it was built.
    bracketed: bool,
}

enum Stage {
    Behind,
    Logging {
        built: Built,
        record: Option<AccessRecord>,
        give_up: Instant,
        next: Instant,
    },
}

/// One write of a plugin that is not decided yet.
struct Write {
    send: PluginSend,
    session: Option<SessionId>,
    stage: Stage,
}

impl Write {
    const fn pane(&self) -> PaneId {
        PaneId(self.send.pane)
    }

    fn line(&self) -> (String, PaneId) {
        (self.send.plugin.clone(), self.pane())
    }

    fn built(&self) -> Option<&Built> {
        match &self.stage {
            Stage::Behind => None,
            Stage::Logging { built, .. } => Some(built),
        }
    }
}

/// The reads of one plugin from one pane that the access log has not been
/// told of yet.
struct ReadSum {
    session: Option<SessionId>,
    since: Instant,
    calls: u32,
    rows: u32,
    bytes: u64,
}

/// The plugins' writes that are not decided yet, their lines, and their
/// summed reads.
#[derive(Default)]
pub(in crate::actor) struct PluginAccess {
    next: u64,
    writes: BTreeMap<u64, Write>,
    lines: HashMap<(String, PaneId), VecDeque<u64>>,
    reads: HashMap<(String, PaneId), ReadSum>,
}

impl PluginAccess {
    fn ticket(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1).max(1);
        self.next
    }
}

impl Actor {
    // ------------------------------------------------------------ arrive

    /// A plugin's write (`pty.write`, checked by the host): it joins the
    /// line of its plugin and pane, and the first of the line goes on.
    pub(in crate::actor) fn plugin_write_arrived(&mut self, send: PluginSend) {
        let pa = &mut self.ctl.plugins;
        let ticket = pa.ticket();
        let w = Write {
            send,
            session: None,
            stage: Stage::Behind,
        };
        let line = w.line();
        pa.writes.insert(ticket, w);
        pa.lines.entry(line.clone()).or_default().push_back(ticket);
        self.plugin_pump(&line);
    }

    /// Starts the writes of `line` whose turn it is, as long as each one is
    /// decided at once.
    fn plugin_pump(&mut self, line: &(String, PaneId)) {
        loop {
            let Some(&ticket) = self.ctl.plugins.lines.get(line).and_then(VecDeque::front) else {
                self.ctl.plugins.lines.remove(line);
                return;
            };
            match self.ctl.plugins.writes.get(&ticket) {
                Some(w) if matches!(w.stage, Stage::Behind) => {}
                Some(_) => return,
                None => {
                    self.plugin_unline(line, ticket);
                    continue;
                }
            }
            let Some(w) = self.ctl.plugins.writes.remove(&ticket) else {
                return;
            };
            if let Some(w) = self.plugin_start(w) {
                self.ctl.plugins.writes.insert(ticket, w);
                return;
            }
            self.plugin_unline(line, ticket);
        }
    }

    fn plugin_unline(&mut self, line: &(String, PaneId), ticket: u64) {
        if let Some(q) = self.ctl.plugins.lines.get_mut(line) {
            q.retain(|t| *t != ticket);
            if q.is_empty() {
                self.ctl.plugins.lines.remove(line);
            }
        }
    }

    /// Takes write `ticket` out of the table and its line.
    fn plugin_take(&mut self, ticket: u64) -> Option<Write> {
        let w = self.ctl.plugins.writes.remove(&ticket)?;
        self.plugin_unline(&w.line(), ticket);
        Some(w)
    }

    // ------------------------------------------------------------- start

    /// The write's turn came: the pane, the bytes, then the log. `Some`:
    /// it waits for room in the log.
    fn plugin_start(&mut self, mut w: Write) -> Option<Write> {
        let pane = w.pane();
        let Some(session) = self.panes.get(&pane).and_then(|st| st.session) else {
            self.plugin_refused(&w, Refusal::NotFound, NO_PANE);
            return None;
        };
        w.session = Some(session);
        let Some(h) = self.pane_handle(pane) else {
            self.plugin_refused(&w, Refusal::NotFound, NO_PANE);
            return None;
        };
        if self.pane_exited_now(pane) {
            self.plugin_refused(&w, Refusal::PaneExited, PANE_ENDED);
            return None;
        }
        let built = {
            let p = h.pane();
            let t = p.lock();
            let mut out = Vec::with_capacity(w.send.text.len() + 12);
            if w.send.paste {
                // The engine's own paste encoding (bracketed when the
                // program asked for it, control characters made safe).
                t.encode_paste(&w.send.text, &mut out);
            } else {
                out.extend_from_slice(w.send.text.as_bytes());
            }
            Built {
                out,
                instance: h.instance(),
                bracketed: t.input_modes().bracketed_paste,
            }
        };
        self.plugin_log(w, built)
    }

    /// The pane still runs the program the bytes were built for, in the
    /// same session, and a paste's mode did not change.
    fn plugin_recheck(&self, w: &Write) -> Result<(), (Refusal, &'static str)> {
        let Some(b) = w.built() else {
            return Err((Refusal::NotFound, NO_PANE));
        };
        let same_session = self
            .panes
            .get(&w.pane())
            .is_some_and(|st| st.session.is_some() && st.session == w.session);
        let Some(h) = self.pane_handle(w.pane()).filter(|_| same_session) else {
            return Err((Refusal::NotFound, NO_PANE));
        };
        if self.pane_exited_now(w.pane()) || h.instance() != b.instance {
            return Err((Refusal::PaneExited, PANE_ENDED));
        }
        if w.send.paste && h.pane().lock().input_modes().bracketed_paste != b.bracketed {
            return Err((
                Refusal::Invalid,
                "the program in this pane changed how it takes pasted text; nothing was written",
            ));
        }
        Ok(())
    }

    // --------------------------------------------------------------- log

    /// The `plugin_write` record goes to the log; the bytes follow once it
    /// was taken. `Some`: the log's queue was full; it is handed again.
    fn plugin_log(&mut self, mut w: Write, built: Built) -> Option<Write> {
        let record = self.plugin_record(AccessAction::PluginWrite, None, &w, &built.out);
        let now = Instant::now();
        w.stage = Stage::Logging {
            built,
            record: Some(record),
            give_up: now + self.cfg.control.log_wait(),
            next: now,
        };
        self.plugin_hand(w, now)
    }

    fn plugin_hand(&mut self, mut w: Write, now: Instant) -> Option<Write> {
        let Stage::Logging {
            record,
            give_up,
            next,
            ..
        } = &mut w.stage
        else {
            return None;
        };
        let handed = match (record.take(), &self.ports.persist) {
            (Some(r), Some(p)) => p.access_try(r),
            _ => Handed::Closed,
        };
        match handed {
            Handed::Taken => {
                self.plugin_now(w);
                None
            }
            Handed::Full(r) if now < *give_up => {
                *record = Some(r);
                *next = now + LOG_RETRY;
                Some(w)
            }
            Handed::Full(_) | Handed::Closed => {
                self.plugin_reply(
                    &w,
                    Err("the access log cannot take the record; nothing was written".into()),
                );
                None
            }
        }
    }

    /// The log took the record: the pane is looked at once more, and
    /// exactly the logged bytes go to it, once.
    fn plugin_now(&mut self, w: Write) {
        if let Err((name, m)) = self.plugin_recheck(&w) {
            // The record of the write is in the log already: a second one
            // says that it did not happen.
            self.plugin_refused(&w, name, m);
            return;
        }
        // Neither branch is reachable after the check above. Both write a
        // refusal record: the `plugin_write` record is in the log already,
        // and the log must say that the bytes did not go out.
        let Some(h) = self.pane_handle(w.pane()) else {
            self.plugin_refused(&w, Refusal::NotFound, NO_PANE);
            return;
        };
        let Stage::Logging { built, .. } = &w.stage else {
            self.plugin_refused(&w, Refusal::Failed, NOT_MADE);
            return;
        };
        h.write(built.out.clone());
        self.pane_typed();
        let label = format!("plugin:{}", w.send.plugin);
        self.note_typed(
            w.pane(),
            &crabitty_session_proto::text::sanitize(&label, 64),
        );
        if let (Some(t), Some(host)) = (w.send.reply, &self.ports.host) {
            host.text_sent(t, Ok(()));
        }
    }

    /// The writes whose record waits for room in the log, handed again;
    /// the reads whose summary is due, written.
    pub(super) fn plugin_due(&mut self, now: Instant) {
        let due: Vec<u64> = self
            .ctl
            .plugins
            .writes
            .iter()
            .filter(|(_, w)| matches!(w.stage, Stage::Logging { next, .. } if next <= now))
            .map(|(t, _)| *t)
            .collect();
        for ticket in due {
            let Some(w) = self.ctl.plugins.writes.remove(&ticket) else {
                continue;
            };
            let line = w.line();
            match self.plugin_hand(w, now) {
                Some(w) => {
                    self.ctl.plugins.writes.insert(ticket, w);
                }
                None => {
                    self.plugin_unline(&line, ticket);
                    self.plugin_pump(&line);
                }
            }
        }
        self.plugin_reads_due(Some(now));
    }

    /// When [`Self::plugin_due`] next has something to do.
    pub(super) fn plugin_deadline(&self) -> Option<Instant> {
        let writes = self
            .ctl
            .plugins
            .writes
            .values()
            .filter_map(|w| match w.stage {
                Stage::Logging { next, .. } => Some(next),
                _ => None,
            });
        let reads = self
            .ctl
            .plugins
            .reads
            .values()
            .filter(|s| s.calls > 0)
            .map(|s| s.since + control::CAPTURE_LOG_EVERY);
        writes.chain(reads).min()
    }

    // ----------------------------------------------------------- endings

    /// A pane is gone: the writes for it are refused, and its summed reads
    /// are written.
    pub(super) fn plugin_pane_gone(&mut self, pane: PaneId) {
        let tickets: Vec<u64> = self
            .ctl
            .plugins
            .writes
            .iter()
            .filter(|(_, w)| w.pane() == pane)
            .map(|(t, _)| *t)
            .collect();
        self.plugin_end(
            tickets,
            Refusal::NotFound,
            "the pane closed; nothing was written",
        );
        let gone: Vec<(String, PaneId)> = self
            .ctl
            .plugins
            .reads
            .keys()
            .filter(|(_, p)| *p == pane)
            .cloned()
            .collect();
        for key in gone {
            if let Some(sum) = self.ctl.plugins.reads.remove(&key)
                && sum.calls > 0
            {
                self.control_log(read_record(&key, &sum, None));
            }
        }
    }

    /// The session ended: the writes for its panes are refused.
    pub(super) fn plugin_session_ended(&mut self, sid: SessionId) {
        let tickets: Vec<u64> = self
            .ctl
            .plugins
            .writes
            .iter()
            .filter(|(_, w)| {
                w.session == Some(sid)
                    || self.panes.get(&w.pane()).and_then(|st| st.session) == Some(sid)
            })
            .map(|(t, _)| *t)
            .collect();
        self.plugin_end(
            tickets,
            Refusal::NotFound,
            "the session ended; nothing was written",
        );
    }

    fn plugin_end(&mut self, tickets: Vec<u64>, name: Refusal, message: &str) {
        let mut lines = Vec::new();
        for ticket in tickets {
            if let Some(w) = self.plugin_take(ticket) {
                self.plugin_refused(&w, name, message);
                lines.push(w.line());
            }
        }
        for line in lines {
            self.plugin_pump(&line);
        }
    }

    // ------------------------------------------------------------ reads

    /// What plugins read off the actor's thread goes into the access log:
    /// the first read of a pane by a plugin is logged at once, the later
    /// ones summed per minute. Called when the host wakes the actor.
    pub(in crate::actor) fn plugin_handed_take(&mut self) {
        let Some(view) = &self.ports.panes_view else {
            return;
        };
        let taken = view.handed_text().take();
        if taken.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut records = self.plugin_reads_due_records(Some(now));
        for (plugin, pane, r) in taken {
            let session = self.panes.get(&pane).and_then(|st| st.session);
            let key = (plugin, pane);
            let first = match self.ctl.plugins.reads.get_mut(&key) {
                Some(sum)
                    if sum.calls > 0
                        || now.saturating_duration_since(sum.since)
                            < control::CAPTURE_LOG_EVERY =>
                {
                    sum.calls = sum.calls.saturating_add(r.calls);
                    sum.rows = sum.rows.saturating_add(r.rows);
                    sum.bytes = sum.bytes.saturating_add(r.bytes);
                    false
                }
                _ => true,
            };
            if first {
                let sum = ReadSum {
                    session,
                    since: now,
                    calls: r.calls,
                    rows: r.rows,
                    bytes: r.bytes,
                };
                records.push(read_record(&key, &sum, r.sha256));
                self.ctl.plugins.reads.insert(
                    key,
                    ReadSum {
                        calls: 0,
                        rows: 0,
                        bytes: 0,
                        ..sum
                    },
                );
            }
        }
        for r in records {
            self.control_log(r);
        }
    }

    fn plugin_reads_due(&mut self, now: Option<Instant>) {
        for r in self.plugin_reads_due_records(now) {
            self.control_log(r);
        }
    }

    /// The summed reads that are due at `now` (all of them for `None`), as
    /// records; their sums start again.
    fn plugin_reads_due_records(&mut self, now: Option<Instant>) -> Vec<AccessRecord> {
        let mut out = Vec::new();
        for (key, sum) in &mut self.ctl.plugins.reads {
            let due = sum.calls > 0
                && now.is_none_or(|n| {
                    n.saturating_duration_since(sum.since) >= control::CAPTURE_LOG_EVERY
                });
            if due {
                out.push(read_record(key, sum, None));
                sum.since = now.unwrap_or(sum.since);
                sum.calls = 0;
                sum.rows = 0;
                sum.bytes = 0;
            }
        }
        out
    }

    // ----------------------------------------------------------- records

    /// A record about write `w` of `out`.
    fn plugin_record(
        &self,
        action: AccessAction,
        detail: Option<Refusal>,
        w: &Write,
        out: &[u8],
    ) -> AccessRecord {
        let (text, text_cut) = if self.cfg.control.log_text {
            let (text, cut) = control::log_text(out);
            (Some(text), cut.then_some(true))
        } else {
            (None, None)
        };
        AccessRecord {
            time_ms: now_ms(),
            action,
            session: w.session,
            client_kind: None,
            role: None,
            transport: PeerKind::Local,
            pid: None,
            uid: None,
            bridge_addr: None,
            detail: detail.map(|d| d.name().to_owned()),
            control: Some(Box::new(ControlAccess {
                plugin: Some(w.send.plugin.clone()),
                pane: Some(w.send.pane),
                bytes: Some(out.len() as u64),
                sha256: Some(control::sha256_hex(out)),
                text,
                text_cut,
                ..ControlAccess::default()
            })),
        }
    }

    /// Write `w` is refused (`name`): logged when its bytes were built,
    /// and the plugin's call gets `message`. Nothing is written.
    fn plugin_refused(&self, w: &Write, name: Refusal, message: &str) {
        if let Some(b) = w.built() {
            self.control_log(self.plugin_record(
                AccessAction::ControlRefused,
                Some(name),
                w,
                &b.out,
            ));
        }
        self.plugin_reply(w, Err(message.to_owned()));
    }

    /// Answers the plugin's call, when the host waits for it.
    fn plugin_reply(&self, w: &Write, r: Result<(), String>) {
        if let (Some(t), Some(host)) = (w.send.reply, &self.ports.host) {
            host.text_sent(t, r);
        }
    }
}

/// The `plugin_read` record of plugin `key.0`'s reads of pane `key.1`.
fn read_record(key: &(String, PaneId), sum: &ReadSum, sha256: Option<String>) -> AccessRecord {
    AccessRecord {
        time_ms: now_ms(),
        action: AccessAction::PluginRead,
        session: sum.session,
        client_kind: None,
        role: None,
        transport: PeerKind::Local,
        pid: None,
        uid: None,
        bridge_addr: None,
        detail: None,
        control: Some(Box::new(ControlAccess {
            plugin: Some(key.0.clone()),
            pane: Some(key.1.0),
            rows: Some(sum.rows),
            bytes: Some(sum.bytes),
            calls: Some(sum.calls),
            sha256,
            ..ControlAccess::default()
        })),
    }
}
