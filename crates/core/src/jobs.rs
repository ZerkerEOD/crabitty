//! The shell jobs list (`docs/specs/background-tasks.md` section 7).
//!
//! Our bash, zsh and fish integration scripts report the shell's job table
//! at every prompt with `OSC 6133 ; jobs ; <token> ; <entries>`; vt-core
//! passes the payload on raw ([`Event::ShellJobs`]) and this module
//! validates it. Terminal output is attacker-controlled (owner spec 7), so:
//!
//! - a report must carry the pane's secret token ([`new_token`], 128 random
//!   bits from the operating system, handed to the script in the
//!   environment and removed by it before the first prompt);
//! - any malformed field refuses the whole report ([`parse_report`]);
//! - job text is display-only and sanitised like notification text;
//! - the only bytes the terminal ever types because of a report are
//!   [`command_bytes`]: `fg %N\r` or `bg %N\r` with `N` an integer from the
//!   last accepted report, and only when [`PaneJobs::check_typing`] agrees
//!   that the shell itself is at an empty prompt.
//!
//! [`Event::ShellJobs`]: crabitty_vt_core::Event::ShellJobs

use crabitty_vt_core::grid::PromptKind;

/// Most entries in one report; more refuses the report.
pub const MAX_JOBS: usize = 64;
/// Largest job number accepted.
pub const MAX_JOB_NUMBER: u16 = 9999;
/// Job text is cut at this many characters (display only).
pub const JOB_TEXT_MAX_CHARS: usize = 128;
/// Length of a token: 16 bytes as lower-case hex.
pub const TOKEN_HEX_LEN: usize = 32;

/// A job's state as the shell reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobState {
    /// `r`: running in the background.
    Running,
    /// `s`: stopped (Ctrl+Z, `SIGSTOP`, `SIGTTIN`).
    Stopped,
    /// `d`: done, not yet removed from the shell's table.
    Done,
}

/// One job of a report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// The shell's job number (`%N`).
    pub number: u16,
    /// State.
    pub state: JobState,
    /// The command line, sanitised, at most [`JOB_TEXT_MAX_CHARS`]
    /// characters. Display only.
    pub command: String,
}

/// Why a report was refused (nothing of it applies).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportError {
    /// Not `jobs ; <token> ; <entries>`, or bytes outside printable ASCII.
    Shape,
    /// The token is not this pane's (or the pane has none).
    Token,
    /// More than [`MAX_JOBS`] entries.
    TooMany,
    /// An entry is not `<number>:<state>:<text>`, a number is out of
    /// range, or a state is unknown.
    Entry,
    /// The same job number twice.
    Duplicate,
    /// A bad `%XX` escape, or text that is not UTF-8 once decoded.
    Encoding,
}

impl std::fmt::Display for ReportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Shape => "not a job report",
            Self::Token => "wrong token",
            Self::TooMany => "too many jobs",
            Self::Entry => "bad entry",
            Self::Duplicate => "duplicate job number",
            Self::Encoding => "bad text encoding",
        })
    }
}

/// A new per-pane token: 16 bytes from the operating system's random
/// source as 32 lower-case hex digits; `None` when the source fails (the
/// pane then gets no jobs list).
pub fn new_token() -> Option<String> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).ok()?;
    Some(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// A pane's job-report secret. Its `Debug` form does not show the value,
/// so logs and test output never carry it.
#[derive(Clone, PartialEq, Eq)]
pub struct JobsToken(String);

impl JobsToken {
    /// A fresh token ([`new_token`]).
    pub fn generate() -> Option<Self> {
        new_token().map(Self)
    }

    /// A token from text (tests; a spawner that made its own); `None`
    /// unless it has the shape of one ([`is_token`]).
    pub fn from_text(s: &str) -> Option<Self> {
        is_token(s).then(|| Self(s.to_owned()))
    }

    /// The value, for the environment of the pane's shell only.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for JobsToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JobsToken(..)")
    }
}

/// Whether `s` has the shape of a token.
pub fn is_token(s: &str) -> bool {
    s.len() == TOKEN_HEX_LEN && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compares two equal-length byte strings without stopping at the first
/// difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode(text: &[u8]) -> Result<String, ReportError> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i] == b'%' {
            let h = text.get(i + 1).copied().and_then(hex);
            let l = text.get(i + 2).copied().and_then(hex);
            match (h, l) {
                (Some(h), Some(l)) => out.push(h << 4 | l),
                _ => return Err(ReportError::Encoding),
            }
            i += 3;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    let s = String::from_utf8(out).map_err(|_| ReportError::Encoding)?;
    Ok(crate::notify::sanitize(&s, JOB_TEXT_MAX_CHARS))
}

/// A job number as an action argument (`job_foreground:3`).
pub fn parse_job_number(s: &str) -> Option<u16> {
    number(s.as_bytes())
}

fn number(s: &[u8]) -> Option<u16> {
    if s.is_empty() || s.len() > 4 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n: u16 = std::str::from_utf8(s).ok()?.parse().ok()?;
    (1..=MAX_JOB_NUMBER).contains(&n).then_some(n)
}

/// Validates a report payload (`jobs;<token>;<entries>`, spec 7.1 and
/// 7.2) against the pane's `token`. Any problem refuses the whole report.
pub fn parse_report(payload: &[u8], token: Option<&str>) -> Result<Vec<Job>, ReportError> {
    if !payload.iter().all(|b| (0x20..0x7f).contains(b)) {
        return Err(ReportError::Shape);
    }
    let parts: Vec<&[u8]> = payload.split(|&b| b == b';').collect();
    let [kind, got, entries] = parts.as_slice() else {
        return Err(ReportError::Shape);
    };
    if *kind != b"jobs" {
        return Err(ReportError::Shape);
    }
    match token {
        Some(t) if is_token(t) && same(got, t.as_bytes()) => {}
        _ => return Err(ReportError::Token),
    }
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<&[u8]> = entries.split(|&b| b == b',').collect();
    if items.len() > MAX_JOBS {
        return Err(ReportError::TooMany);
    }
    let mut out: Vec<Job> = Vec::with_capacity(items.len());
    for item in items {
        let mut f = item.splitn(3, |&b| b == b':');
        let (Some(n), Some(state), Some(text)) = (f.next(), f.next(), f.next()) else {
            return Err(ReportError::Entry);
        };
        let n = number(n).ok_or(ReportError::Entry)?;
        let state = match state {
            b"r" => JobState::Running,
            b"s" => JobState::Stopped,
            b"d" => JobState::Done,
            _ => return Err(ReportError::Entry),
        };
        if out.iter().any(|j| j.number == n) {
            return Err(ReportError::Duplicate);
        }
        out.push(Job {
            number: n,
            state,
            command: decode(text)?,
        });
    }
    out.sort_by_key(|j| j.number);
    Ok(out)
}

/// The only bytes the terminal types for a job: `fg %N\r` or `bg %N\r`.
pub fn command_bytes(number: u16, background: bool) -> Vec<u8> {
    let verb = if background { "bg" } else { "fg" };
    format!("{verb} %{number}\r").into_bytes()
}

/// What the window knows about the pane when the user asks to type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypingFacts {
    /// The cursor: absolute row id and column.
    pub cursor: (u64, u16),
    /// The alternate screen is active.
    pub alternate_screen: bool,
    /// The pane's program has exited.
    pub exited: bool,
}

/// The jobs state of one pane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneJobs {
    /// The pane's secret (`None`: the pane reports no jobs).
    pub token: Option<JobsToken>,
    /// The last accepted table, by job number.
    pub table: Vec<Job>,
    /// A report arrived after the last OSC 133 C and was not used yet.
    pub fresh: bool,
    /// The last OSC 133 mark was A or B.
    pub at_prompt: bool,
    /// Where the cursor was when B arrived (row id, column).
    pub input_at: Option<(u64, u16)>,
    /// A foreground command started (C) since the previous report.
    pub command_ran: bool,
    /// The command line of the last command, as shell integration read it.
    pub last_command: Option<String>,
    /// Reports refused (diagnostics, tests).
    pub refused: u32,
}

/// What a newly accepted report changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportOutcome {
    /// Jobs of the previous table that are gone or done now.
    pub finished: Vec<Job>,
    /// A foreground command ran between the two reports.
    pub command_ran: bool,
    /// That command brought a job back itself (`fg`, `%N`).
    pub user_foregrounded: bool,
    /// The table changed (redraw the indicator).
    pub changed: bool,
}

impl PaneJobs {
    /// A pane that reports with `token`.
    pub fn with_token(token: Option<JobsToken>) -> Self {
        Self {
            token,
            ..Self::default()
        }
    }

    /// An OSC 133 mark of this pane; `input_at` is the position of a `B`
    /// mark, `command` the command line read at `C`.
    pub fn mark(&mut self, kind: PromptKind, input_at: Option<(u64, u16)>) {
        match kind {
            PromptKind::PromptStart => self.at_prompt = true,
            PromptKind::CommandStart => {
                self.at_prompt = true;
                self.input_at = input_at;
            }
            PromptKind::OutputStart => {
                self.at_prompt = false;
                self.fresh = false;
                self.command_ran = true;
                self.input_at = None;
            }
            PromptKind::CommandEnd => self.at_prompt = false,
        }
    }

    /// The command line of the command that just started (`C`).
    pub fn set_command(&mut self, command: Option<String>) {
        self.last_command = command;
    }

    /// Applies a report; a refused one changes nothing but the counter.
    pub fn report(&mut self, payload: &[u8]) -> Result<ReportOutcome, ReportError> {
        let table = match parse_report(payload, self.token.as_ref().map(JobsToken::as_str)) {
            Ok(t) => t,
            Err(e) => {
                self.refused = self.refused.saturating_add(1);
                return Err(e);
            }
        };
        let finished = self
            .table
            .iter()
            .filter(|old| old.state != JobState::Done)
            .filter(|old| {
                !table
                    .iter()
                    .any(|j| j.number == old.number && j.state != JobState::Done)
            })
            .cloned()
            .collect();
        let user_foregrounded = self.last_command.as_deref().is_some_and(|c| {
            let c = c.trim_start();
            c == "fg" || c.starts_with("fg ") || c.starts_with('%')
        });
        let out = ReportOutcome {
            finished,
            command_ran: self.command_ran,
            user_foregrounded,
            changed: table != self.table,
        };
        self.table = table;
        self.fresh = true;
        self.command_ran = false;
        Ok(out)
    }

    /// Jobs that are not done.
    pub fn live(&self) -> impl Iterator<Item = &Job> {
        self.table.iter().filter(|j| j.state != JobState::Done)
    }

    /// The indicator's text ("1 job running · 1 stopped"), `None` without
    /// live jobs.
    pub fn summary(&self) -> Option<String> {
        let running = self.live().filter(|j| j.state == JobState::Running).count();
        let stopped = self.live().filter(|j| j.state == JobState::Stopped).count();
        let total = running + stopped;
        if total == 0 {
            return None;
        }
        let noun = if total == 1 { "job" } else { "jobs" };
        Some(match (running, stopped) {
            (r, 0) => format!("{r} {noun} running"),
            (0, s) => format!("{s} {noun} stopped"),
            (r, s) => format!("{total} {noun}: {r} running · {s} stopped"),
        })
    }

    /// The jobs `job_foreground` (any live job) or `job_background` (only
    /// stopped jobs) may name.
    pub fn eligible(&self, background: bool) -> Vec<&Job> {
        self.live()
            .filter(|j| !background || j.state == JobState::Stopped)
            .collect()
    }

    /// Whether the terminal may type `fg`/`bg` for job `number` now (spec
    /// 7.2): the shell reports jobs, it is at a prompt it reported itself
    /// after the last command started, the command line is empty, the job
    /// exists (and is stopped for `bg`). Returns the number to type, or why
    /// not. `None` as the number: the only eligible job.
    pub fn check_typing(
        &self,
        number: Option<u16>,
        background: bool,
        facts: TypingFacts,
    ) -> Result<u16, &'static str> {
        if self.token.is_none() {
            return Err(
                "the shell does not report jobs (needs shell integration in bash, zsh or fish)",
            );
        }
        if facts.exited {
            return Err("the program in this pane has ended");
        }
        if facts.alternate_screen || !self.at_prompt {
            return Err("the shell is not at a prompt");
        }
        if !self.fresh {
            return Err("the job list is out of date: wait for the next prompt");
        }
        if self.input_at != Some(facts.cursor) {
            return Err("the command line is not empty");
        }
        let n = match number {
            Some(n) => n,
            None => match self.eligible(background).as_slice() {
                [only] => only.number,
                [] => return Err("no job to choose"),
                _ => return Err("several jobs: choose one"),
            },
        };
        let Some(job) = self.live().find(|j| j.number == n) else {
            return Err("no such job");
        };
        if background && job.state != JobState::Stopped {
            return Err("that job is already running");
        }
        Ok(n)
    }

    /// The report was used to type a command: the next one needs a new
    /// prompt.
    pub fn used(&mut self) {
        self.fresh = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "0123456789abcdef0123456789abcdef";

    fn rep(entries: &str) -> Vec<u8> {
        format!("jobs;{T};{entries}").into_bytes()
    }

    #[test]
    fn tokens_are_32_hex_digits_and_differ() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert!(is_token(&a) && is_token(&b));
        assert_ne!(a, b);
        assert!(!is_token("0123"));
        assert!(!is_token(&T.to_uppercase()));
        let t = JobsToken::from_text(T).unwrap();
        assert_eq!(format!("{t:?}"), "JobsToken(..)");
        assert!(!format!("{:?}", PaneJobs::with_token(Some(t))).contains(T));
    }

    #[test]
    fn a_valid_report_parses_sorted_and_decoded() {
        let jobs = parse_report(&rep("2:s:vim%20notes.txt,1:r:sleep 100 %26"), Some(T)).unwrap();
        assert_eq!(
            jobs,
            [
                Job {
                    number: 1,
                    state: JobState::Running,
                    command: "sleep 100 &".into()
                },
                Job {
                    number: 2,
                    state: JobState::Stopped,
                    command: "vim notes.txt".into()
                },
            ]
        );
        assert_eq!(parse_report(&rep(""), Some(T)).unwrap(), []);
        // A colon in the text is text.
        let j = parse_report(&rep("3:d:echo a:b"), Some(T)).unwrap();
        assert_eq!(j[0].command, "echo a:b");
    }

    /// Every rule of spec 7.2 refuses the whole report.
    #[test]
    fn hostile_reports_are_refused_whole() {
        let cases: &[(&[u8], ReportError)] = &[
            (
                b"jobs;0123456789abcdef0123456789abcdee;1:r:x",
                ReportError::Token,
            ),
            (b"jobs;;1:r:x", ReportError::Token),
            (b"jobs;0123;1:r:x", ReportError::Token),
            (
                b"jobz;0123456789abcdef0123456789abcdef;",
                ReportError::Shape,
            ),
            (b"jobs;0123456789abcdef0123456789abcdef", ReportError::Shape),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:x;2:r:y",
                ReportError::Shape,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:\x1b[31m",
                ReportError::Shape,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:\xc3\xa9",
                ReportError::Shape,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;0:r:x",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;10000:r:x",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;-1:r:x",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;+1:r:x",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1 :r:x",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:x:x",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:x,",
                ReportError::Entry,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:a,1:s:b",
                ReportError::Duplicate,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:%zz",
                ReportError::Encoding,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:%c3",
                ReportError::Encoding,
            ),
            (
                b"jobs;0123456789abcdef0123456789abcdef;1:r:%",
                ReportError::Encoding,
            ),
        ];
        for (payload, want) in cases {
            assert_eq!(
                parse_report(payload, Some(T)),
                Err(*want),
                "{}",
                String::from_utf8_lossy(payload)
            );
        }
        // No token for the pane: every report is refused.
        assert_eq!(parse_report(&rep("1:r:x"), None), Err(ReportError::Token));
        // Too many entries.
        let many: Vec<String> = (1..=65).map(|n| format!("{n}:r:x")).collect();
        assert_eq!(
            parse_report(&rep(&many.join(",")), Some(T)),
            Err(ReportError::TooMany)
        );
    }

    /// Text is display-only: control and bidirectional formatting
    /// characters decoded from escapes are removed and the length capped.
    #[test]
    fn job_text_is_sanitised() {
        let j = parse_report(&rep("1:r:rm%0a-rf%1b[2J%e2%80%aeevil"), Some(T)).unwrap();
        // A line break is whitespace (one space); ESC and U+202E go.
        assert_eq!(j[0].command, "rm -rf[2Jevil");
        let long = "a".repeat(400);
        let j = parse_report(&rep(&format!("1:r:{long}")), Some(T)).unwrap();
        assert_eq!(j[0].command.chars().count(), JOB_TEXT_MAX_CHARS);
    }

    #[test]
    fn the_terminal_types_only_fg_or_bg_with_an_integer() {
        assert_eq!(command_bytes(1, false), b"fg %1\r");
        assert_eq!(command_bytes(9999, true), b"bg %9999\r");
    }

    fn prompt(j: &mut PaneJobs, payload: &[u8], at: (u64, u16)) {
        j.mark(PromptKind::CommandEnd, None);
        j.report(payload).unwrap();
        j.mark(PromptKind::PromptStart, None);
        j.mark(PromptKind::CommandStart, Some(at));
    }

    fn facts(cursor: (u64, u16)) -> TypingFacts {
        TypingFacts {
            cursor,
            alternate_screen: false,
            exited: false,
        }
    }

    #[test]
    fn typing_needs_a_fresh_report_at_an_empty_prompt() {
        let mut j = PaneJobs::with_token(JobsToken::from_text(T));
        prompt(&mut j, &rep("1:r:sleep 100,2:s:vim"), (10, 2));
        assert_eq!(j.check_typing(Some(1), false, facts((10, 2))), Ok(1));
        assert_eq!(j.check_typing(Some(2), true, facts((10, 2))), Ok(2));
        assert_eq!(
            j.check_typing(Some(1), true, facts((10, 2))),
            Err("that job is already running")
        );
        assert_eq!(
            j.check_typing(Some(3), false, facts((10, 2))),
            Err("no such job")
        );
        assert_eq!(
            j.check_typing(None, false, facts((10, 2))),
            Err("several jobs: choose one")
        );
        assert_eq!(j.check_typing(None, true, facts((10, 2))), Ok(2));
        // Typed text on the command line.
        assert_eq!(
            j.check_typing(Some(1), false, facts((10, 5))),
            Err("the command line is not empty")
        );
        // Full-screen program.
        let mut f = facts((10, 2));
        f.alternate_screen = true;
        assert!(j.check_typing(Some(1), false, f).is_err());
        // Used once: the next needs the next prompt's report.
        j.used();
        assert_eq!(
            j.check_typing(Some(1), false, facts((10, 2))),
            Err("the job list is out of date: wait for the next prompt")
        );
    }

    /// A program that runs after the shell's report forges prompt marks:
    /// the report it cannot forge is stale, so nothing is typed.
    #[test]
    fn forged_prompt_marks_after_a_command_started_do_not_allow_typing() {
        let mut j = PaneJobs::with_token(JobsToken::from_text(T));
        prompt(&mut j, &rep("1:r:sleep 100"), (10, 2));
        // The user runs `ssh host`; the remote side prints D, A, B.
        j.mark(PromptKind::OutputStart, None);
        j.mark(PromptKind::CommandEnd, None);
        j.mark(PromptKind::PromptStart, None);
        j.mark(PromptKind::CommandStart, Some((20, 2)));
        assert_eq!(
            j.check_typing(Some(1), false, facts((20, 2))),
            Err("the job list is out of date: wait for the next prompt")
        );
        // A forged report with a guessed token is refused and changes
        // nothing.
        let forged = b"jobs;ffffffffffffffffffffffffffffffff;7:s:evil";
        assert_eq!(j.report(forged), Err(ReportError::Token));
        assert!(!j.fresh);
        assert_eq!(j.refused, 1);
        assert_eq!(j.table[0].number, 1);
        // Without a token the pane never types.
        let none = PaneJobs::default();
        assert!(none.check_typing(Some(1), false, facts((0, 0))).is_err());
    }

    #[test]
    fn finished_jobs_are_the_ones_that_vanish() {
        let mut j = PaneJobs::with_token(JobsToken::from_text(T));
        prompt(&mut j, &rep("1:r:sleep 1,2:s:vim"), (1, 2));
        j.mark(PromptKind::OutputStart, None);
        j.set_command(Some("make".into()));
        j.mark(PromptKind::CommandEnd, None);
        let out = j.report(&rep("2:s:vim")).unwrap();
        assert_eq!(out.finished.len(), 1);
        assert_eq!(out.finished[0].number, 1);
        assert!(out.command_ran && !out.user_foregrounded && out.changed);
        // `fg` brought job 2 back: it vanishes, but the user did it.
        j.mark(PromptKind::OutputStart, None);
        j.set_command(Some("fg %2".into()));
        let out = j.report(&rep("")).unwrap();
        assert_eq!(out.finished[0].number, 2);
        assert!(out.user_foregrounded);
        // A done entry counts as finished once.
        let mut j = PaneJobs::with_token(JobsToken::from_text(T));
        j.report(&rep("1:r:x")).unwrap();
        assert_eq!(j.report(&rep("1:d:x")).unwrap().finished.len(), 1);
        assert!(j.report(&rep("")).unwrap().finished.is_empty());
    }

    #[test]
    fn summary_counts_live_jobs() {
        let mut j = PaneJobs::with_token(JobsToken::from_text(T));
        assert_eq!(j.summary(), None);
        j.report(&rep("1:r:a")).unwrap();
        assert_eq!(j.summary().unwrap(), "1 job running");
        j.report(&rep("1:r:a,2:s:b,3:d:c")).unwrap();
        assert_eq!(j.summary().unwrap(), "2 jobs: 1 running · 1 stopped");
        j.report(&rep("2:s:b,4:s:d")).unwrap();
        assert_eq!(j.summary().unwrap(), "2 jobs stopped");
    }
}
