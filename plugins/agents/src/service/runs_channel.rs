//! The `runs` channel (ADR 0167): the kept record, asked for by the
//! product's command line. Local and ssh clients with full rights only:
//! the manifest says so, the host refuses the others, and the role is
//! checked here again. Nothing is sent that was not asked for, and opening
//! the channel looks at no session files.

use std::collections::{BTreeMap, BTreeSet};

use super::Service;
use crate::cmdline;
use crate::host::Host;
use crate::live;
use crate::runs::{Kept, components, is_under};
use crate::runs_schema::{self as rs, AgentInfo, MAX_RUNS, RunState, RunsReply, RunsRequest};
use crate::schema::{Agent, State};

/// Most runs one list gives, all its answers together; a larger limit is
/// taken as this one.
pub const MAX_LIMIT: u16 = 5000;

/// Where a list goes on: after the run `id` last changed at `changed`,
/// `sent` runs having been sent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Cursor {
    changed: u64,
    id: String,
    sent: u16,
}

impl Cursor {
    fn parse(s: &str) -> Option<Self> {
        if s.len() > 128 {
            return None;
        }
        let mut p = s.split('.');
        let (changed, id, sent) = (p.next()?, p.next()?, p.next()?);
        if p.next().is_some() || !crate::sanitize::valid_session_id(id) {
            return None;
        }
        Some(Self {
            changed: changed.parse().ok()?,
            id: id.to_owned(),
            sent: sent.parse().ok()?,
        })
    }

    fn text(&self) -> String {
        format!("{}.{}.{}", self.changed, self.id, self.sent)
    }
}

impl Service {
    fn reply(h: &mut dyn Host, chan: u64, r: &RunsReply) {
        let b = r.encode();
        if b.len() <= rs::MAX_MESSAGE {
            let _ = h.send(chan, b);
        }
    }

    fn refuse(h: &mut dyn Host, chan: u64, op: &str, message: &str) {
        Self::reply(
            h,
            chan,
            &RunsReply::Result {
                op: op.into(),
                ok: false,
                message: message.into(),
            },
        );
    }

    /// One message of a client of the `runs` channel.
    pub(super) fn on_runs_data(&mut self, h: &mut dyn Host, chan: u64, bytes: &[u8]) {
        let Some(req) = RunsRequest::decode(bytes) else {
            return Self::refuse(h, chan, "decode", "This is not a request of this channel.");
        };
        match req {
            RunsRequest::Hello { .. } => Self::reply(
                h,
                chan,
                &RunsReply::Hello {
                    schema: rs::SCHEMA,
                    keep_days: self.track.record.keep_days(),
                },
            ),
            RunsRequest::Agents => {
                let agents = Agent::KNOWN
                    .into_iter()
                    .map(|a| AgentInfo {
                        name: a.name().into(),
                        title: a.title().into(),
                        start: vec![a.name().into()],
                    })
                    .collect();
                Self::reply(h, chan, &RunsReply::Agents { agents });
            }
            RunsRequest::Runs {
                under,
                since_ms,
                after,
                limit,
            } => self.runs_page(h, chan, under.as_deref(), since_ms, after.as_deref(), limit),
        }
    }

    fn runs_page(
        &mut self,
        h: &mut dyn Host,
        chan: u64,
        under: Option<&str>,
        since_ms: Option<u64>,
        after: Option<&str>,
        limit: u16,
    ) {
        if limit == 0 {
            return Self::refuse(h, chan, "runs", "The limit must be at least 1.");
        }
        // Of all answers together; the cursor carries what was sent.
        let limit = limit.min(MAX_LIMIT);
        let under = match under.map(components) {
            Some(None) => {
                return Self::refuse(h, chan, "runs", "The folder must be an absolute path.");
            }
            Some(Some(c)) => Some(c),
            None => None,
        };
        let cursor = match after.map(Cursor::parse) {
            Some(None) => {
                return Self::refuse(h, chan, "runs", "The list cannot go on from there.");
            }
            Some(c) => c,
            None => None,
        };
        let t = h.now_ms();
        if !self.track.looked {
            // The plugin has just started: which programs run is asked
            // first, so that no run of before is called running.
            self.last_scan_ms = t;
            self.scan_live(h, t);
        }
        let live: BTreeMap<&str, (RunState, u64)> = self
            .track
            .record
            .open_runs()
            .map(|k| (k.id.as_str(), self.live_state(k)))
            .collect();
        let changed = |k: &Kept| {
            live.get(k.id.as_str())
                .map_or(k.changed_ms, |(_, at)| k.changed_ms.max((*at).min(t)))
        };
        let mut found: Vec<(u64, &Kept)> = self
            .track
            .record
            .runs()
            .values()
            .filter(|k| under.as_ref().is_none_or(|u| is_under(&k.cwd, u)))
            .map(|k| (changed(k), k))
            .filter(|(at, _)| since_ms.is_none_or(|s| *at >= s))
            .filter(|(at, k)| {
                cursor
                    .as_ref()
                    .is_none_or(|c| (*at, k.id.as_str()) < (c.changed, c.id.as_str()))
            })
            .collect();
        found.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| y.id.cmp(&x.id)));
        let sent = cursor.as_ref().map_or(0, |c| c.sent);
        let room = usize::from(limit.saturating_sub(sent));
        let used: BTreeSet<&str> = self
            .track
            .record
            .open_runs()
            .flat_map(|k| k.sessions.iter().map(String::as_str))
            .chain(
                self.reg
                    .sessions
                    .values()
                    .filter(|s| s.running() || s.may_run)
                    .map(|s| s.session_id.as_str()),
            )
            .collect();
        let mut runs = Vec::new();
        let mut size = 256;
        for (at, k) in found.iter().take(room.min(MAX_RUNS)) {
            let run = rs::Run {
                id: k.id.clone(),
                agent: k.agent.clone(),
                title: Agent::from_name(&k.agent)
                    .map_or_else(|| k.agent.clone(), |a| a.title().to_owned()),
                cwd: k.cwd.clone(),
                started_ms: k.started_ms,
                start_from: k.start_from,
                ended_ms: k.ended_ms,
                end_known: k.end_known,
                state: live.get(k.id.as_str()).map_or(RunState::Ended, |l| l.0),
                session_ids: k.sessions.clone(),
                resume: self.resume_of(k, &used),
                in_pane: k.pane.is_some(),
                changed_ms: *at,
            };
            let n = serde_json::to_vec(&run).map_or(0, |b| b.len()) + 1;
            if !runs.is_empty() && size + n > rs::MAX_MESSAGE {
                break;
            }
            size += n;
            runs.push(run);
        }
        // Also when the limit is used up: the asker learns from `next` that
        // runs are left, and asks no further.
        let more = found.len() > runs.len();
        let next = runs.last().filter(|_| more).map(|r| {
            Cursor {
                changed: r.changed_ms,
                id: r.id.clone(),
                sent: sent.saturating_add(u16::try_from(runs.len()).unwrap_or(u16::MAX)),
            }
            .text()
        });
        Self::reply(
            h,
            chan,
            &RunsReply::Runs {
                runs,
                next,
                as_of_ms: t,
            },
        );
    }

    /// What an open run does now, and when its row last changed.
    fn live_state(&self, k: &Kept) -> (RunState, u64) {
        let row = self.reg.sessions.values().find(|s| {
            s.running()
                && !s.demo
                && ((s.pid.is_some() && s.pid == k.pid)
                    || (k.pane.is_some()
                        && s.pane == k.pane
                        && s.agent == Agent::from_name(&k.agent).unwrap_or(Agent::Other)))
        });
        row.map_or((RunState::Working, 0), |s| {
            let waits = match s.state {
                State::Waiting | State::Attention | State::Permission => true,
                // Started and no prompt yet, as its own hook said; without
                // hooks nothing tells whether it waits.
                State::Started => s.hook_ms.is_some(),
                State::Unknown | State::Working | State::Ended => false,
            };
            let state = if waits {
                RunState::Waiting
            } else {
                RunState::Working
            };
            (state, s.updated_ms)
        })
    }

    /// The command line that takes up an ended run again: none while its
    /// session is, or may be, in use.
    fn resume_of(&self, k: &Kept, used: &BTreeSet<&str>) -> Option<Vec<String>> {
        if k.open() {
            return None;
        }
        let agent = Agent::from_name(&k.agent)?;
        let id = match k.sessions.last() {
            Some(id) => id.clone(),
            None if agent == Agent::Antigravity => self.folders_conversation(k)?,
            None => return None,
        };
        if used.contains(id.as_str()) {
            return None;
        }
        cmdline::resume_argv(agent, &id)
    }

    /// Antigravity's newest conversation of a run's folder, when no later
    /// run was in that folder.
    fn folders_conversation(&self, k: &Kept) -> Option<String> {
        let folder = live::folder_key(&k.cwd);
        let later = self.track.record.runs().values().any(|o| {
            o.id != k.id
                && o.agent == k.agent
                && (o.open() || o.started_ms > k.started_ms)
                && live::folder_key(&o.cwd) == folder
        });
        if later {
            return None;
        }
        self.agy.folders.get(&folder).map(|c| c.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, a list would go on from a place nobody named, or a hostile
    /// cursor would be taken.
    #[test]
    fn cursors() {
        let c = Cursor {
            changed: 12,
            id: "a-1".into(),
            sent: 64,
        };
        assert_eq!(Cursor::parse(&c.text()), Some(c));
        for bad in [
            "",
            "1.a",
            "1.a.2.3",
            "x.a.1",
            "1../x.2",
            "1.a.70000",
            "1..2",
        ] {
            assert_eq!(Cursor::parse(bad), None, "{bad:?}");
        }
    }
}
