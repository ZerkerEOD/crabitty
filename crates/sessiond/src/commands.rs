//! Command records of one pane: the ring the daemon keeps of what the
//! pane's shell reported, and the state machine that the prompt marks
//! drive.
//!
//! [`Ring`] does no I/O, reads no clock and holds no terminal: the caller
//! hands it the mark, the time and the pins it took, and gets back what to
//! tell the listeners and which pins to give back. [`rows`] is the part
//! that reads a terminal: it finds the marks, takes the pins and answers
//! where a record's rows are.
//!
//! Every mark is a claim of whatever wrote to the pane, in any order and at
//! any rate. Nothing here trusts one: the ring is bounded in records, in
//! text and in pins whatever arrives, and a record is only ever shown.

use std::collections::VecDeque;

use crabitty_session_proto::command::{
    COMMAND_TEXT_MAX, COMMAND_TEXT_TOTAL_MAX, CommandState, MarkLevel, RECORDS_MAX,
};
use crabitty_session_proto::text;
use crabitty_vt_core::{Pin, PinLoss};

pub mod rows;

#[cfg(test)]
mod tests;

/// Most pins the records of one pane hold (of the terminal's 512).
pub const RECORD_PINS_MAX: usize = 256;
/// The quiet events of one pane: this many a second.
pub const QUIET_PER_S: u64 = 20;
/// The quiet events of one pane: this many at once.
pub const QUIET_BURST: u64 = 40;

/// Whether a folder report that names `host` is about another machine
/// than this one, whose name is `local`. A report with no host, or with
/// `localhost`, is about this one; when this machine's name is not known,
/// any other name counts as another machine.
#[must_use]
pub fn host_is_foreign(host: Option<&str>, local: Option<&str>) -> bool {
    match host {
        None => false,
        Some(h) if h.eq_ignore_ascii_case("localhost") => false,
        Some(h) => local.is_none_or(|l| !h.eq_ignore_ascii_case(l)),
    }
}

/// The folder of this machine that a folder report (OSC 7) names: its
/// path when the report is about this machine ([`host_is_foreign`]: no
/// host, `localhost` or this machine's name `local`) and the path is
/// absolute; else `None`. On Windows (`windows`) a report names a drive
/// as `/C:/Users/u` (RFC 8089 appendix E.2), which is the folder
/// `C:\Users\u`, written as Windows writes folders (the form the system
/// gives for a pane whose shell reports nothing); a path without a drive
/// is not absolute there. The text is otherwise passed on as it is: only
/// ever used as a folder, never run.
#[must_use]
pub fn reported_folder(
    host: Option<&str>,
    path: &str,
    local: Option<&str>,
    windows: bool,
) -> Option<std::path::PathBuf> {
    if host_is_foreign(host, local) {
        return None;
    }
    if windows {
        let b = path.as_bytes();
        let drive = b.len() >= 4
            && b[0] == b'/'
            && b[1].is_ascii_alphabetic()
            && b[2] == b':'
            && matches!(b[3], b'/' | b'\\');
        return drive.then(|| std::path::PathBuf::from(path[1..].replace('/', "\\")));
    }
    path.starts_with('/')
        .then(|| std::path::PathBuf::from(path))
}

/// The folder a new record gets: the pane's folder, unless the last
/// report named another machine (the folder kept is then one of this
/// machine, and the command runs elsewhere).
#[must_use]
pub fn record_folder(cwd: Option<&std::path::Path>, foreign: bool) -> Option<String> {
    if foreign {
        return None;
    }
    cwd?.to_str().map(str::to_owned)
}

/// The two clocks of one moment, read by the caller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    /// Wall clock, milliseconds since the Unix epoch (what a record shows).
    pub wall_ms: u64,
    /// A clock that does not jump, in milliseconds (durations, rates).
    pub mono_ms: u64,
}

/// One end of a record's rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    /// No position was found, or the terminal gave no pin.
    Never,
    /// Followed by this pin.
    Live(Pin),
    /// The pin was found dead and given back.
    Gone(PinLoss),
}

/// One record as the ring keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Its id.
    pub id: u64,
    /// Running, or how it was closed.
    pub state: CommandState,
    /// The command line shown, bounded and clean.
    pub command: Option<String>,
    /// The folder at the start, bounded and clean.
    pub cwd: Option<String>,
    /// The exit code the end mark carried.
    pub exit_code: Option<i32>,
    /// Wall clock at the start.
    pub started_ms: u64,
    /// Wall clock at the end.
    pub ended_ms: Option<u64>,
    /// How long it ran.
    pub duration_ms: Option<u64>,
    /// The screen changed while it ran.
    pub alt_screen: bool,
    /// Where its output starts.
    pub start: Anchor,
    /// Where its output ends (closed records).
    pub end: Anchor,
    started_mono_ms: u64,
}

impl Record {
    fn text_bytes(&self) -> usize {
        self.command.as_ref().map_or(0, String::len) + self.cwd.as_ref().map_or(0, String::len)
    }

    fn pins(&self) -> usize {
        usize::from(matches!(self.start, Anchor::Live(_)))
            + usize::from(matches!(self.end, Anchor::Live(_)))
    }
}

/// What a start mark opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Open {
    /// The new record's id: larger than every id given before.
    pub id: u64,
    /// The command line as read from the screen.
    pub command: Option<String>,
    /// The pane's folder.
    pub cwd: Option<String>,
    /// The pin on the start mark.
    pub start: Option<Pin>,
}

/// What reached the pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A prompt starts (OSC 133 A).
    Prompt,
    /// The command line starts (B).
    Input,
    /// Output starts (C).
    Output(Open),
    /// The command ended (D).
    End {
        /// The code it carried.
        exit_code: Option<i32>,
    },
    /// The active screen changed.
    Screen,
    /// The pane's program ended.
    Exited,
}

/// What a listener is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Quiet {
    /// The pane came to a prompt.
    Prompt {
        /// The newest record, if any.
        after: Option<u64>,
    },
    /// A record opened.
    Started {
        /// Its id.
        record: u64,
        /// Its command line.
        command: Option<String>,
        /// Its start.
        started_ms: u64,
    },
    /// A record closed.
    Ended {
        /// Its id.
        record: u64,
        /// How (never `Running`).
        end: CommandState,
        /// The exit code.
        exit_code: Option<i32>,
        /// How long it ran.
        duration_ms: u64,
        /// The screen changed while it ran.
        alt_screen: bool,
        /// Its command line.
        command: Option<String>,
    },
}

/// One event that passed the pane's rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuietEvent {
    /// The event.
    pub what: Quiet,
    /// Events of this pane dropped since the last one that passed.
    pub dropped: u64,
}

/// What one mark did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Events to send, in order.
    pub events: Vec<QuietEvent>,
    /// Pins the ring no longer holds: the caller gives them back.
    pub release: Vec<Pin>,
    /// The newest record was closed by its end mark.
    pub finished: bool,
}

/// The rate of one pane's quiet events: a bucket of 1/1000 events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gate {
    units: u64,
    last_ms: u64,
    /// Dropped since the last event that passed.
    pending: u64,
    /// Dropped in all.
    dropped: u64,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            units: QUIET_BURST * 1000,
            last_ms: 0,
            pending: 0,
            dropped: 0,
        }
    }
}

impl Gate {
    fn pass(&mut self, now_ms: u64) -> Option<u64> {
        if now_ms > self.last_ms {
            let add = (now_ms - self.last_ms).saturating_mul(QUIET_PER_S);
            self.units = self.units.saturating_add(add).min(QUIET_BURST * 1000);
            self.last_ms = now_ms;
        }
        if self.units >= 1000 {
            self.units -= 1000;
            Some(std::mem::take(&mut self.pending))
        } else {
            self.pending = self.pending.saturating_add(1);
            self.dropped = self.dropped.saturating_add(1);
            None
        }
    }
}

/// The records of one pane.
#[derive(Clone, Debug, Default)]
pub struct Ring {
    records: VecDeque<Record>,
    text_bytes: usize,
    pins: usize,
    level: MarkLevel,
    at_prompt: bool,
    gate: Gate,
}

impl Ring {
    /// An empty ring.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How much the pane's shell reported so far.
    #[must_use]
    pub fn level(&self) -> MarkLevel {
        self.level
    }

    /// The last mark that says so put the pane at a prompt.
    #[must_use]
    pub fn at_prompt(&self) -> bool {
        self.at_prompt
    }

    /// The records, oldest first.
    pub fn records(&self) -> impl DoubleEndedIterator<Item = &Record> + ExactSizeIterator {
        self.records.iter()
    }

    /// How many records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// No record.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The newest record.
    #[must_use]
    pub fn newest(&self) -> Option<&Record> {
        self.records.back()
    }

    /// The oldest record.
    #[must_use]
    pub fn oldest(&self) -> Option<&Record> {
        self.records.front()
    }

    /// The running record's id.
    #[must_use]
    pub fn running(&self) -> Option<u64> {
        self.records
            .back()
            .filter(|r| r.state == CommandState::Running)
            .map(|r| r.id)
    }

    /// The records with an id above `after`, oldest first, at most `max`.
    pub fn after(&self, after: u64, max: usize) -> impl Iterator<Item = &Record> {
        self.records.iter().filter(move |r| r.id > after).take(max)
    }

    /// Bytes of command lines and folders kept.
    #[must_use]
    pub fn text_bytes(&self) -> usize {
        self.text_bytes
    }

    /// Pins the records hold.
    #[must_use]
    pub fn pins(&self) -> usize {
        self.pins
    }

    /// Quiet events dropped at the pane's rate so far.
    #[must_use]
    pub fn quiet_dropped(&self) -> u64 {
        self.gate.dropped
    }

    /// Sets what old marks say, with no record and no event (a pane taken
    /// over with its screen).
    pub fn seed(&mut self, level: MarkLevel, at_prompt: bool) {
        self.level = level;
        self.at_prompt = at_prompt;
    }

    /// One mark or signal. `end` is the pin on the place where a running
    /// record ends; it comes back in [`Outcome::release`] when no record
    /// was closed.
    pub fn apply(&mut self, mark: Mark, at: Clock, end: Option<Pin>) -> Outcome {
        let mut out = Outcome::default();
        let mut end = end;
        match mark {
            Mark::Prompt => {
                self.rise(MarkLevel::Prompt);
                self.close(CommandState::Superseded, None, at, &mut end, &mut out);
                if !self.at_prompt {
                    self.at_prompt = true;
                    let after = self.records.back().map(|r| r.id);
                    self.tell(Quiet::Prompt { after }, at, &mut out);
                }
            }
            Mark::Input => self.rise(MarkLevel::Prompt),
            Mark::Output(open) => {
                self.rise(MarkLevel::Full);
                self.close(CommandState::Superseded, None, at, &mut end, &mut out);
                self.at_prompt = false;
                self.open(open, at, &mut out);
            }
            Mark::End { exit_code } => {
                self.rise(MarkLevel::Full);
                out.finished =
                    self.close(CommandState::Finished, exit_code, at, &mut end, &mut out);
            }
            Mark::Screen => {
                if let Some(r) = self.running_mut() {
                    r.alt_screen = true;
                }
            }
            Mark::Exited => {
                self.close(CommandState::PaneExited, None, at, &mut end, &mut out);
                self.at_prompt = false;
            }
        }
        out.release.extend(end);
        self.trim(&mut out.release);
        out
    }

    /// Asks `dead` about every pin held; a pin it names dead is noted with
    /// the reason and handed to `release`.
    pub fn sweep(&mut self, mut dead: impl FnMut(Pin) -> Option<PinLoss>, release: &mut Vec<Pin>) {
        if self.pins == 0 {
            return;
        }
        let mut freed = 0;
        for r in &mut self.records {
            for a in [&mut r.start, &mut r.end] {
                if let Anchor::Live(p) = *a
                    && let Some(why) = dead(p)
                {
                    *a = Anchor::Gone(why);
                    release.push(p);
                    freed += 1;
                }
            }
        }
        self.pins -= freed;
    }

    /// Drops every record and what old marks said (the pane started
    /// again). The pins held go to `release`.
    pub fn clear(&mut self, release: &mut Vec<Pin>) {
        while let Some(r) = self.records.pop_front() {
            Self::give_back(&r, release);
        }
        self.text_bytes = 0;
        self.pins = 0;
        self.level = MarkLevel::None;
        self.at_prompt = false;
    }

    fn rise(&mut self, to: MarkLevel) {
        let rank = |l: MarkLevel| match l {
            MarkLevel::None => 0,
            MarkLevel::Prompt => 1,
            MarkLevel::Full => 2,
        };
        if rank(to) > rank(self.level) {
            self.level = to;
        }
    }

    fn running_mut(&mut self) -> Option<&mut Record> {
        self.records
            .back_mut()
            .filter(|r| r.state == CommandState::Running)
    }

    fn tell(&mut self, what: Quiet, at: Clock, out: &mut Outcome) {
        if let Some(dropped) = self.gate.pass(at.mono_ms) {
            out.events.push(QuietEvent { what, dropped });
        }
    }

    /// Closes the running record, if there is one, taking `end`.
    fn close(
        &mut self,
        how: CommandState,
        exit_code: Option<i32>,
        at: Clock,
        end: &mut Option<Pin>,
        out: &mut Outcome,
    ) -> bool {
        let Some(r) = self.running_mut() else {
            return false;
        };
        let duration = at.mono_ms.saturating_sub(r.started_mono_ms);
        r.state = how;
        r.exit_code = exit_code;
        r.ended_ms = Some(at.wall_ms);
        r.duration_ms = Some(duration);
        r.end = end.take().map_or(Anchor::Never, Anchor::Live);
        let pinned = usize::from(matches!(r.end, Anchor::Live(_)));
        let what = Quiet::Ended {
            record: r.id,
            end: how,
            exit_code,
            duration_ms: duration,
            alt_screen: r.alt_screen,
            command: r.command.clone(),
        };
        self.pins += pinned;
        self.tell(what, at, out);
        true
    }

    fn open(&mut self, open: Open, at: Clock, out: &mut Outcome) {
        let command = open
            .command
            .map(|c| text::sanitize(&c, COMMAND_TEXT_MAX))
            .filter(|c| !c.is_empty());
        // A folder is kept whole or not at all: a cut path names another
        // folder.
        let cwd = open
            .cwd
            .filter(|c| !c.is_empty() && text::is_clean(c, COMMAND_TEXT_MAX));
        let r = Record {
            id: open.id,
            state: CommandState::Running,
            command,
            cwd,
            exit_code: None,
            started_ms: at.wall_ms,
            ended_ms: None,
            duration_ms: None,
            alt_screen: false,
            start: open.start.map_or(Anchor::Never, Anchor::Live),
            end: Anchor::Never,
            started_mono_ms: at.mono_ms,
        };
        self.text_bytes += r.text_bytes();
        self.pins += r.pins();
        let what = Quiet::Started {
            record: r.id,
            command: r.command.clone(),
            started_ms: r.started_ms,
        };
        self.records.push_back(r);
        self.tell(what, at, out);
    }

    /// Brings the ring back under its three limits, oldest record first.
    /// The newest record stays: a running record is always the newest.
    fn trim(&mut self, release: &mut Vec<Pin>) {
        while self.records.len() > 1
            && (self.records.len() > RECORDS_MAX
                || self.text_bytes > COMMAND_TEXT_TOTAL_MAX
                || self.pins > RECORD_PINS_MAX)
        {
            let Some(r) = self.records.pop_front() else {
                break;
            };
            self.text_bytes -= r.text_bytes();
            self.pins -= r.pins();
            Self::give_back(&r, release);
        }
    }

    fn give_back(r: &Record, release: &mut Vec<Pin>) {
        for a in [r.start, r.end] {
            if let Anchor::Live(p) = a {
                release.push(p);
            }
        }
    }
}

/// Fuzz body (`command_marks`): a pane's terminal and its ring, fed marks
/// in any order, output, resizes, clears and screen changes. After every
/// step the ring is within its limits and holds exactly the pins the
/// terminal gave, and its answer is one the protocol carries.
#[doc(hidden)]
pub fn fuzz_command_marks(data: &[u8]) {
    use crabitty_session_proto::ids::{Instance, PaneId};
    use crabitty_session_proto::{Encoder, Message};
    use crabitty_vt_core::grid::RowId;
    use crabitty_vt_core::{Config, Event, Limits, Size, Terminal};

    let mut data = data.iter().copied();
    let mut byte = || data.next();
    let (Some(cols), Some(rws), Some(back)) = (byte(), byte(), byte()) else {
        return;
    };
    let mut t = Terminal::new(Config {
        size: Size::new(u16::from(cols % 60) + 2, u16::from(rws % 20) + 2),
        limits: Limits {
            scrollback_rows: u32::from(back) * 4,
            ..Limits::default()
        },
        ..Config::default()
    });
    let mut ring = Ring::new();
    let mut now = Clock::default();
    let mut next_id = 0u64;
    let mut b_row: Option<RowId> = None;
    let mut bytes = Vec::new();
    let mut steps = 0;
    while let Some(op) = byte() {
        steps += 1;
        if steps > 2000 {
            break;
        }
        let arg = byte().unwrap_or(0);
        bytes.clear();
        let mut exit = false;
        match op % 16 {
            0 => bytes.extend_from_slice(b"\x1b]133;A\x07"),
            1 => bytes.extend_from_slice(b"\x1b]133;B\x07"),
            2 => bytes.extend_from_slice(b"\x1b]133;C\x07"),
            3 => {
                bytes.extend_from_slice(format!("\x1b]133;D;{}\x07", i32::from(arg) - 3).as_bytes())
            }
            4 => bytes.extend_from_slice(b"\x1b]133;D\x07"),
            5 => bytes.extend(std::iter::repeat_n(b'x', usize::from(arg))),
            6 => bytes.extend(std::iter::repeat_n(b"line\r\n", usize::from(arg)).flatten()),
            7 => {
                let size = Size::new(u16::from(arg % 61) + 2, u16::from(arg / 61) * 5 + 2);
                t.resize(size);
            }
            8 => bytes.extend_from_slice(match arg % 6 {
                0 => b"\x1b[3J".as_slice(),
                1 => b"\x1b[2J",
                2 => b"\x1bc",
                3 => b"\x1b[H",
                4 => b"\x1b[M",
                _ => b"\x1b[K",
            }),
            9 => bytes.extend_from_slice(if arg % 2 == 0 {
                b"\x1b[?1049h"
            } else {
                b"\x1b[?1049l"
            }),
            10 => exit = true,
            11 => {
                // The pane starts again: a new terminal would follow; here
                // the pins go back to the one there is.
                let mut release = Vec::new();
                ring.clear(&mut release);
                for p in release {
                    t.unpin(p);
                }
            }
            12 => now.mono_ms = now.mono_ms.saturating_add(u64::from(arg) * 7),
            // Any bytes at all, marks of any shape among them.
            _ => {
                bytes.push(arg);
                bytes.extend((0..usize::from(op / 16)).map_while(|_| byte()));
            }
        }
        t.advance(&bytes);
        let events: Vec<Event> = t.drain_events().collect();
        for e in events {
            match e {
                Event::PromptMark {
                    kind,
                    row,
                    exit_code,
                    ..
                } => {
                    if kind == crabitty_vt_core::grid::PromptKind::CommandStart {
                        b_row = Some(row);
                    }
                    let _ = rows::mark(&mut ring, &mut t, kind, row, exit_code, now, |t| {
                        next_id += 1;
                        let line =
                            b_row.and_then(|b| crabitty_core::pane_access::command_line(t, b, row));
                        // Text far over the limits, as a shell could report.
                        let long = "/d".repeat(usize::from(arg) * 20);
                        (next_id, line.or_else(|| Some(long.repeat(3))), Some(long))
                    });
                }
                Event::ScreenChanged => rows::screen(&mut ring, now),
                _ => {}
            }
        }
        if exit {
            let _ = rows::exited(&mut ring, &mut t, now);
        }
        now.wall_ms = now.wall_ms.wrapping_add(u64::from(op));

        assert!(ring.len() <= RECORDS_MAX);
        assert!(ring.text_bytes() <= COMMAND_TEXT_TOTAL_MAX);
        assert!(ring.pins() <= RECORD_PINS_MAX);
        assert_eq!(ring.pins(), t.pins_in_use(), "a pin leaked");
        let mut last = 0;
        let mut text = 0;
        let n = ring.len();
        for (i, r) in ring.records().enumerate() {
            assert!(r.id > last, "ids rise");
            last = r.id;
            assert!(r.state != CommandState::Running || i + 1 == n);
            for s in [&r.command, &r.cwd].into_iter().flatten() {
                assert!(!s.is_empty() && text::is_clean(s, COMMAND_TEXT_MAX));
                text += s.len();
            }
        }
        assert_eq!(text, ring.text_bytes());
        if op % 4 == 0 {
            let reply = rows::reply(
                &mut ring,
                &mut t,
                1,
                PaneId(1),
                Instance(1),
                u64::from(arg % 3),
                RECORDS_MAX,
            );
            assert_eq!(ring.pins(), t.pins_in_use());
            if let crabitty_session_proto::msg::ControlMsg::CommandsReply { records, .. } = &reply {
                for r in records {
                    if let crabitty_session_proto::command::CommandRows::Known {
                        first, end, ..
                    } = r.rows
                    {
                        assert!(first <= end);
                    }
                }
            }
            let sent = Encoder::new(crabitty_session_proto::MAX_MAX_FRAME, false)
                .encode(&Message::Control(reply), &mut Vec::new());
            assert!(sent.is_ok(), "an answer the protocol refuses");
        }
    }
}
