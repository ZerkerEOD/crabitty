//! Plain-language text for records: a sentence for every record kind of
//! [`crate::record::KINDS`] and every gap reason of [`GapReason::ALL`]. The
//! raw names (kinds, reasons, field names) are shown only in the details
//! view's raw record.

use crate::record::{Record, Val};
use crate::wit::Tone;

/// Why a `gap` record was written (FORMAT.md section 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapReason {
    /// The host reported dropped events.
    EventsLost,
    /// The host dropped events: this plugin did not keep up (API 1.1).
    QueueFull,
    /// Events happened while this plugin was not running (API 1.1).
    PluginInactive,
    /// The host could not produce events (API 1.1).
    HostLimit,
    /// The previous session did not end with a shutdown checkpoint.
    UncleanShutdown,
    /// A torn line was cut off at start.
    TornRecord,
    /// The wall clock jumped.
    ClockJump,
    /// No signing key (or a new one replaced an unreadable one).
    SigningUnavailable,
    /// The plugin was deactivated.
    PluginDisabled,
    /// A recording was cut or not started.
    RecordingTruncated,
    /// Records could not be written.
    WriteFailed,
}

impl GapReason {
    /// Every reason; a test checks each has a sentence.
    pub const ALL: &'static [Self] = &[
        Self::EventsLost,
        Self::QueueFull,
        Self::PluginInactive,
        Self::HostLimit,
        Self::UncleanShutdown,
        Self::TornRecord,
        Self::ClockJump,
        Self::SigningUnavailable,
        Self::PluginDisabled,
        Self::RecordingTruncated,
        Self::WriteFailed,
    ];

    /// The name written into records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EventsLost => "events-lost",
            Self::QueueFull => "queue-full",
            Self::PluginInactive => "plugin-inactive",
            Self::HostLimit => "host-limit",
            Self::UncleanShutdown => "unclean-shutdown",
            Self::TornRecord => "torn-record",
            Self::ClockJump => "clock-jump",
            Self::SigningUnavailable => "signing-unavailable",
            Self::PluginDisabled => "plugin-disabled",
            Self::RecordingTruncated => "recording-truncated",
            Self::WriteFailed => "write-failed",
        }
    }

    /// The reason of a record's name.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.as_str() == s)
    }

    /// What happened, in words. `detail` is the record's own note (it
    /// tells apart the cases of one reason).
    pub fn text(self, count: Option<u64>, kinds: &[String], detail: &str) -> Text {
        let n = |one: &str, many: &str| match count {
            Some(1) => format!("1 {one}"),
            Some(c) => format!("{c} {many}"),
            None => format!("Some {many}"),
        };
        let commands_only = kinds.len() == 1 && kinds[0] == "commands";
        let output = kinds.len() == 1 && kinds[0] == "output";
        let was = if count == Some(1) { "was" } else { "were" };
        match self {
            Self::EventsLost => Text::new(format!("{} {was} lost", n("event", "events")))
                .more("The terminal dropped them before they reached the audit log"),
            Self::QueueFull => Text::new(format!(
                "{} {was} dropped because the log could not keep up",
                n("event", "events")
            )),
            Self::PluginInactive if commands_only => Text::new(format!(
                "{} ran while the audit log was not running",
                n("command", "commands")
            )),
            Self::PluginInactive => Text::new(format!(
                "{} happened while the audit log was not running",
                n("event", "events")
            )),
            Self::HostLimit if output => Text::new("Command output was lost")
                .more("The terminal could not keep it. The commands are still logged"),
            Self::HostLimit => Text::new(format!(
                "{} {was} lost because the terminal hit a limit",
                n("event", "events")
            )),
            Self::UncleanShutdown => Text::new("The app did not shut down cleanly")
                .more("The end of the last run may be missing"),
            Self::TornRecord => Text::new("A damaged record was removed").more(match count {
                Some(b) => format!("{b} bytes at the end of the log could not be read"),
                None => "The end of the log could not be read".to_owned(),
            }),
            Self::ClockJump => {
                Text::new("The system clock jumped").more("Times near this point may be off")
            }
            Self::SigningUnavailable => {
                if detail.contains("unreadable") {
                    Text::new("A new signing key was made")
                        .more("The stored key could not be read. Save the new public key.")
                } else if detail.starts_with("could not store") {
                    Text::new("Not signed: the keyring would not keep the key")
                        .more("Checkpoints stay unsigned until the keyring works again")
                } else if detail.starts_with("keychain unavailable") {
                    Text::new("Not signed: the keyring could not be reached")
                        .more("Checkpoints stay unsigned until the keyring works again")
                } else {
                    Text::new("Not signed: no signing key could be made")
                        .more("Checkpoints stay unsigned until the next start")
                }
            }
            Self::PluginDisabled => Text::new("The audit log was switched off")
                .more("Commands run while it is off are counted and reported when it starts again"),
            Self::RecordingTruncated => {
                if detail.contains("size limit") {
                    Text::new("A recording reached its size limit")
                } else if detail.contains("already run") {
                    Text::new("A pane was not recorded: too many recordings at once")
                } else if detail.contains("could not start") {
                    Text::new("A recording could not be started")
                } else if detail.contains("write failed") {
                    Text::new("A recording stopped: it could not be saved")
                } else {
                    Text::new("A recording was cut short")
                }
            }
            Self::WriteFailed if output => Text::new("Command output could not be saved")
                .more("The disk may be full. Commands are still logged without their output"),
            Self::WriteFailed => Text::new(format!(
                "{} could not be saved to disk",
                n("record", "records")
            ))
            .more("The disk may be full"),
        }
    }

    /// Whether this gap means checkpoints are unsigned from here on.
    pub fn means_unsigned(self, detail: &str) -> bool {
        self == Self::SigningUnavailable && !detail.contains("unreadable")
    }
}

/// A title and an optional second sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    /// One line, about 60 characters at most.
    pub title: String,
    /// More, for the detail line or the details view.
    pub more: Option<String>,
}

impl Text {
    fn new(t: impl Into<String>) -> Self {
        Self {
            title: t.into(),
            more: None,
        }
    }

    fn more(mut self, m: impl Into<String>) -> Self {
        self.more = Some(m.into());
        self
    }
}

/// What a record says, with its tone and badges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Description {
    /// The words.
    pub text: Text,
    /// The row's tone.
    pub tone: Tone,
    /// Badges.
    pub badges: Vec<String>,
}

/// Title of a record of a kind this version cannot show.
pub const UNKNOWN: &str = "A record this version cannot show";

fn plural(n: u64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// A duration as a person says it.
pub fn duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{}.{} s", ms / 1000, (ms % 1000) / 100)
    } else if ms < 3_600_000 {
        format!("{} min {} s", ms / 60_000, (ms % 60_000) / 1000)
    } else {
        format!("{} h {} min", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    }
}

/// A size as a person reads it: `512 bytes`, `12.0 KiB`, `3.4 MiB`.
pub fn size(b: u64) -> String {
    let f = |d: u64, unit: &str| {
        let tenths = b.saturating_mul(10) / d;
        format!("{}.{} {unit}", tenths / 10, tenths % 10)
    };
    if b < 1024 {
        plural(b, "byte", "bytes")
    } else if b < 1 << 20 {
        f(1 << 10, "KiB")
    } else if b < 1 << 30 {
        f(1 << 20, "MiB")
    } else {
        f(1 << 30, "GiB")
    }
}

/// A command's or slice's output, in one line for Details (`None` for a
/// record without output fields).
pub fn output_line(r: &Record) -> Option<String> {
    let state = r.str("out_state")?;
    let written = r.u64("out_bytes");
    Some(match state {
        "stored" => {
            let mut s = String::from("Stored");
            if let Some(w) = written {
                s.push_str(&format!(", {} written", size(w)));
            }
            if let Some(c) = r.u64("out_cut").filter(|c| *c > 0) {
                s.push_str(&format!(", {} in the middle not kept", size(c)));
            }
            if let Some(l) = r.u64("out_lost").filter(|l| *l > 0) {
                s.push_str(&format!(", {} lost", size(l)));
            }
            if let Some(ms) = r.u64("out_fullscreen_ms").filter(|m| *m > 0) {
                s.push_str(&format!(", a full-screen program for {}", duration(ms)));
            }
            let counts = r
                .list("out_redacted")
                .iter()
                .filter_map(|x| {
                    let (rule, n) = x.rsplit_once(':')?;
                    Some((
                        rule == crate::redact_stream::STRINGS,
                        n.parse::<u64>().ok()?,
                    ))
                })
                .collect::<Vec<_>>();
            let hidden: u64 = counts.iter().filter(|c| !c.0).map(|c| c.1).sum();
            let strings: u64 = counts.iter().filter(|c| c.0).map(|c| c.1).sum();
            if hidden > 0 {
                s.push_str(&format!(
                    ". Recognised secrets were hidden {}",
                    plural(hidden, "time", "times")
                ));
            }
            if strings > 0 {
                s.push_str(&format!(
                    ". {} not stored",
                    plural(strings, "control string was", "control strings were")
                ));
            }
            s
        }
        "none" => "The command wrote nothing".to_owned(),
        "off" => {
            "Not stored: storing output was off, or this terminal cannot pass it on".to_owned()
        }
        "not-matched" => "Not stored: the audit log started while the command ran".to_owned(),
        "lost" => "Not stored: the output could not be kept or saved".to_owned(),
        "removed" => "Removed after the time or space set for keeping it".to_owned(),
        _ => "Unknown".to_owned(),
    })
}

/// A command's output in a few words for its list row (`None` when there
/// is nothing worth saying).
pub fn output_short(r: &Record) -> Option<String> {
    match r.str("out_state")? {
        "stored" => Some(format!("output {}", size(r.u64("out_bytes").unwrap_or(0)))),
        "lost" => Some("output lost".to_owned()),
        _ => None,
    }
}

/// How a command was seen elevated, in words: "ran as root (sudo)",
/// "ran as user postgres (sudo)", "asked for root (sudo), not seen", "in
/// a root shell". `None` for no mark or one this version does not know.
pub fn elevated(how: Option<&str>, by: Option<&str>) -> Option<String> {
    let by = by.map_or_else(String::new, |b| format!(" ({b})"));
    Some(match how? {
        "root" => format!("ran as root{by}"),
        "requested" => format!("asked for root{by}, not seen"),
        "root-shell" => "in a root shell".to_owned(),
        h => format!(
            "ran as user {}{by}",
            h.strip_prefix("user:").filter(|n| !n.is_empty())?
        ),
    })
}

/// Who typed into the pane before a command, in words.
pub fn typed_by(list: &[String]) -> Option<String> {
    let words: Vec<String> = list
        .iter()
        .map(|t| match t.split_once(':') {
            None if t == "local" => "this computer".to_owned(),
            None if t == "ssh" => "a connection over SSH".to_owned(),
            Some(("shared", a)) => format!("the account {a}"),
            Some(("device", d)) => format!("the device {d}"),
            Some(("plugin", _)) => "a plugin".to_owned(),
            _ => t.clone(),
        })
        .collect();
    (!words.is_empty()).then(|| words.join(", "))
}

/// The plugin id of the bundled SSH Manager (the `source` of the `remote`
/// records of the panes it opens).
pub const SSH_MANAGER: &str = "io.zerkersec.ssh-manager";

/// The label of what this terminal knows about a connection.
pub const KNOWN_LABEL: &str = "Known to this terminal";
/// The label of what the host on the other end said.
pub const REPORTED_LABEL: &str = "Reported by the host (it can forge these)";

/// What the person reads about a command's command marks.
pub fn marks_sentence(marks: &str) -> &'static str {
    match marks {
        crate::record::body2::MARKS_INJECTED => "Command marks: sent to the host.",
        crate::record::body2::MARKS_FALLBACK_ENTER => {
            "Command marks: not sent; entries are cut at each Enter."
        }
        _ => "Command marks: not sent.",
    }
}

/// The two blocks of Details for a command or a slice that ran over a
/// connection this terminal opened with ssh, each as (label, text): what
/// this terminal knows (it started the ssh), then what the host reported
/// (the record's host, folder, command line, exit status and output).
pub fn remote_blocks(v: &crate::record::body2::Via) -> [(String, String); 2] {
    let mut known = String::from("Connected with ssh");
    if let Some(d) = v.wsl() {
        known.push_str(&format!(" in WSL ({d})"));
    }
    known.push_str(&format!(" to {}", v.alias));
    match (&v.target, &v.jump) {
        (Some(t), Some(j)) => known.push_str(&format!(" ({t}, through {j})")),
        (Some(t), None) => known.push_str(&format!(" ({t})")),
        (None, Some(j)) => known.push_str(&format!(" (through {j})")),
        (None, None) => {}
    }
    if v.source == SSH_MANAGER {
        known.push_str(" from the SSH Manager.");
    } else {
        known.push_str(" from another plugin.");
    }
    known.push(' ');
    known.push_str(marks_sentence(&v.marks));
    [
        (KNOWN_LABEL.to_owned(), known),
        (
            REPORTED_LABEL.to_owned(),
            "Host, folder, command, exit status and output.".to_owned(),
        ),
    ]
}

/// [`remote_blocks`] as two sentences, each its label and its text:
/// "Known to this terminal: connected with ssh to …".
pub fn remote_sentences(v: &crate::record::body2::Via) -> [String; 2] {
    remote_blocks(v).map(|(label, text)| {
        let mut c = text.chars();
        let first = c.next().map(|f| f.to_lowercase().collect::<String>());
        format!("{label}: {}{}", first.unwrap_or_default(), c.as_str())
    })
}

/// How a command's record closed, in words; `None` for its end mark.
pub fn end_state(state: Option<&str>) -> Option<&'static str> {
    match state? {
        "superseded" => Some("It ended without an end mark: the next command started"),
        "pane-exited" => Some("It ended when the program in its pane ended"),
        "interrupted" => Some("It was still running when the audit log stopped"),
        _ => None,
    }
}

/// A directory as written by the shell, without an OSC 7 `file://host`
/// prefix.
pub fn folder(cwd: &str) -> &str {
    match cwd.strip_prefix("file://") {
        Some(rest) => rest.find('/').map_or(rest, |i| &rest[i..]),
        None => cwd,
    }
}

fn flag(r: &Record, name: &str) -> bool {
    matches!(r.get(name), Some(Val::B(true)))
}

/// A settings record in words; with the settings before it, only what
/// changed.
pub fn settings_text(cur: &Record, prev: Option<&Record>) -> String {
    let ct = flag(cur, "command_text");
    let days = cur.u64("retention_days").unwrap_or(0);
    // Whether output is stored depends on the terminal too, so the first
    // settings of a run do not claim it; changes to it are told.
    let out = cur.get("output_capture").is_some();
    let out_days = cur.u64("output_days").unwrap_or(0);
    let Some(prev) = prev else {
        return format!(
            "Command text {}, logs kept for {}",
            if ct { "stored" } else { "not stored" },
            plural(days, "day", "days")
        );
    };
    let mut parts = Vec::new();
    if ct != flag(prev, "command_text") {
        parts.push(if ct {
            "command text switched on".to_owned()
        } else {
            "command text switched off".to_owned()
        });
    }
    if Some(days) != prev.u64("retention_days") {
        parts.push(format!("logs now kept for {}", plural(days, "day", "days")));
    }
    let pats = cur.u64("redact_patterns").unwrap_or(0);
    if Some(pats) != prev.u64("redact_patterns") {
        parts.push(format!(
            "{} in use",
            plural(pats, "redaction pattern", "redaction patterns")
        ));
    }
    let profiles = cur.u64("recording_profiles").unwrap_or(0);
    if Some(profiles) != prev.u64("recording_profiles") {
        parts.push(format!(
            "{} recorded",
            plural(profiles, "profile is", "profiles are")
        ));
    }
    let mb = cur.u64("recording_max_mb").unwrap_or(0);
    if Some(mb) != prev.u64("recording_max_mb") {
        parts.push(format!("recordings now stop at {mb} MiB"));
    }
    if out
        && prev.get("output_capture").is_some()
        && flag(cur, "output_capture") != flag(prev, "output_capture")
    {
        parts.push(if flag(cur, "output_capture") {
            "storing output switched on".to_owned()
        } else {
            "storing output switched off".to_owned()
        });
    }
    if out && Some(out_days) != prev.u64("output_days") && prev.get("output_days").is_some() {
        parts.push(format!(
            "output now kept for {}",
            plural(out_days, "day", "days")
        ));
    }
    if out
        && prev.get("output_encrypt").is_some()
        && flag(cur, "output_encrypt") != flag(prev, "output_encrypt")
    {
        parts.push(if flag(cur, "output_encrypt") {
            "output encrypted".to_owned()
        } else {
            "output no longer encrypted".to_owned()
        });
    }
    let rejected = cur.u64("rejected_patterns").unwrap_or(0);
    if rejected > 0 && Some(rejected) != prev.u64("rejected_patterns") {
        parts.push(format!(
            "{} refused",
            plural(rejected, "redaction pattern was", "redaction patterns were")
        ));
    }
    if parts.is_empty() {
        return "Settings changed".to_owned();
    }
    let mut s = parts.join(", ");
    if let Some(c) = s.get(..1) {
        s = c.to_uppercase() + &s[1..];
    }
    s
}

/// A `chain` record in words.
fn chain_text(r: &Record) -> Text {
    let state = r.str("previous_state").unwrap_or("");
    if r.str("previous").is_none() {
        return Text::new("A new log was started");
    }
    let t = Text::new("The log continues in a new format");
    match state {
        "ok" => t.more("It follows on from the older log, which was found intact"),
        s if s.starts_with("forked") => t.more(
            "It follows on from the older log, in which two processes wrote at the same time",
        ),
        s if s.starts_with("not checked") => {
            t.more("It follows on from the older log, which was too large to check at the start")
        }
        _ => t.more("It follows on from the older log, which was found damaged"),
    }
}

/// What a record says. `prev_settings` is the settings record before a
/// `settings` record, when known.
pub fn describe(r: &Record, prev_settings: Option<&Record>) -> Description {
    let mut tone = Tone::Normal;
    let mut badges = Vec::new();
    let signed = r.str("sig").is_some();
    let text = match r.kind.as_str() {
        "segment" => Text::new(match r.str("reason").unwrap_or("") {
            "start" => "The log was created",
            "size" => "New log file: the last one was full",
            "day" => "New log file for a new day",
            "recovered" => "Log file reopened after a crash",
            _ => "New log file",
        })
        .more(if signed { "Signed" } else { "Not signed" }),
        "checkpoint" => Text::new(match r.str("reason").unwrap_or("") {
            "seal" => "Checkpoint as a log file was closed",
            "shutdown" => "Checkpoint as the audit log stopped",
            "export" => "Checkpoint before an export",
            "verify" => "Checkpoint before a check",
            _ => "Regular checkpoint",
        })
        .more(if signed { "Signed" } else { "Not signed" }),
        "session" => {
            let t = Text::new(if r.str("event") == Some("end") {
                "Audit log stopped"
            } else {
                "Audit log started"
            });
            if r.str("instance") == Some("secondary") {
                tone = Tone::Warning;
                t.more(
                    "Another process was writing the main log, so this one kept a log of its own",
                )
            } else {
                t
            }
        }
        "chain" => chain_text(r),
        "begin" => Text::new(r.str("command").map_or_else(
            || "A command started".to_owned(),
            |c| format!("Started: {c}"),
        )),
        "output" => {
            let t = Text::new(format!("Output of pane {}", r.u64("pane").unwrap_or(0)));
            match output_line(r) {
                Some(l) => t.more(l),
                None => t,
            }
        }
        "output-retention" => {
            let n = r.u64("files").unwrap_or(0);
            Text::new(format!(
                "{} of stored output removed",
                plural(n, "file", "files")
            ))
            .more(
                match (r.str("folder").is_some(), r.str("reason") == Some("budget")) {
                    (true, _) => "It was stored by a second audit log process that has ended",
                    (false, true) => "The space for stored output was full",
                    (false, false) => "The output was older than the time set for keeping it",
                },
            )
        }
        "access" => {
            if r.str("event") == Some("closed") {
                let t = Text::new("A connection stopped reading the log");
                match r.str("ended") {
                    Some("refused") => {
                        t.more("It was refused: only an administrator connection can read it")
                    }
                    _ => t.more(format!(
                        "{} answered, {} sent",
                        plural(r.u64("requests").unwrap_or(0), "request", "requests"),
                        plural(r.u64("bytes").unwrap_or(0), "byte", "bytes")
                    )),
                }
            } else {
                Text::new("A connection started reading the log")
            }
        }
        "settings" => Text::new(settings_text(r, prev_settings)),
        "command" => {
            match r.i64("exit") {
                Some(0) | None => {}
                Some(e) => {
                    badges.push(format!("Exit {e}"));
                    tone = Tone::Error;
                }
            }
            if !r.list("redacted").is_empty() {
                badges.push("Secret hidden".to_owned());
            }
            match r.str("elevated") {
                Some("root" | "root-shell") => badges.push("Root".to_owned()),
                Some(h) if h.starts_with("user:") => badges.push("Other account".to_owned()),
                _ => {}
            }
            Text::new(
                r.str("command")
                    .map_or_else(|| "Command text not stored".to_owned(), str::to_owned),
            )
        }
        "pane" => {
            let p = r.u64("pane").unwrap_or(0);
            let t = Text::new(if r.str("event") == Some("closed") {
                format!("Pane {p} closed")
            } else {
                format!("Pane {p} opened")
            });
            match r.str("profile") {
                Some(pr) => t.more(format!("Profile {pr}")),
                None => t,
            }
        }
        "gap" => {
            tone = Tone::Warning;
            let detail = r.str("detail").unwrap_or("");
            match GapReason::parse(r.str("reason").unwrap_or("")) {
                Some(g) => g.text(r.u64("count"), r.list("kinds"), detail),
                None => Text::new("Part of the log is missing"),
            }
        }
        "key" if r.get("previous") == Some(&Val::Null) => {
            Text::new("Signing started").more("Checkpoints are signed from here on")
        }
        "key" => {
            tone = Tone::Warning;
            Text::new("The signing key changed")
                .more("Later checkpoints are signed with a new key. Save its public key.")
        }
        "retention" if r.str("log").is_some_and(|l| l != "log") => {
            Text::new("The log of an ended second audit log process was removed").more(format!(
                "Its newest records were older than the {} set for keeping logs",
                plural(r.u64("days").unwrap_or(0), "day", "days")
            ))
        }
        "retention" if r.str("log").is_some() => {
            Text::new("The older log was removed").more(format!(
                "Its {} were past the {} set for keeping logs",
                plural(r.u64("segments").unwrap_or(0), "file", "files"),
                plural(r.u64("days").unwrap_or(0), "day", "days")
            ))
        }
        "retention" => {
            let n = r.u64("segments").unwrap_or(0);
            Text::new(format!(
                "{} removed",
                plural(n, "old log file", "old log files")
            ))
            .more(format!(
                "Logs are kept for {}",
                plural(r.u64("days").unwrap_or(0), "day", "days")
            ))
        }
        "recording" => {
            tone = Tone::Accent;
            let p = r.u64("pane").unwrap_or(0);
            Text::new(match r.str("event").unwrap_or("") {
                "start" => format!("Recording of pane {p} started"),
                "stop" => format!("Recording of pane {p} stopped"),
                _ => format!("Recording of pane {p} reached its size limit"),
            })
        }
        "remote" => match crate::record::body2::Remote::decode(r) {
            Ok(x) => {
                let [known, _] = remote_sentences(&x.via);
                Text::new(format!("Connected with ssh to {}", x.via.alias)).more(known)
            }
            Err(_) => Text::new("A connection over ssh"),
        },
        "nested" => match crate::record::body2::Nested::decode(r) {
            Ok(x) => Text::new(format!(
                "Command {} of pane {} ran inside command {}",
                x.cmd, x.pane, x.parent_cmd
            )),
            Err(_) => Text::new("A command ran inside another"),
        },
        "capability" => Text::new(format!(
            "Plugin {} used a permission {}",
            r.str("plugin").unwrap_or(""),
            match r.u64("count").unwrap_or(0) {
                1 => "once".to_owned(),
                n => format!("{n} times"),
            }
        )),
        _ => Text::new(UNKNOWN),
    };
    Description { text, tone, badges }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Body, KINDS, KINDS_V2, Ty, V1, V2};

    fn sample(v: u64, kind: &'static str) -> Record {
        let s = crate::record::schema_v(v, kind).unwrap();
        let values = s
            .iter()
            .map(|(_, ty)| match ty {
                Ty::U | Ty::OptU => Val::U(1),
                Ty::OptI => Val::I(1),
                Ty::S | Ty::OptS => Val::S("x".into()),
                Ty::B => Val::B(true),
                Ty::L => Val::L(vec![]),
                Ty::Hash | Ty::OptHash => Val::S("00".repeat(32)),
                Ty::Key | Ty::Sig => Val::Null,
            })
            .collect();
        Record::new(1, 2, [0; 32], &Body::new_v(v, kind, values))
    }

    /// Fails when a kind is added to the format without a sentence.
    #[test]
    fn every_kind_has_a_sentence() {
        for (v, table) in [(V1, KINDS), (V2, KINDS_V2)] {
            for (kind, _) in table {
                let d = describe(&sample(v, kind), None);
                assert_ne!(d.text.title, UNKNOWN, "{kind}");
                assert!(!d.text.title.is_empty(), "{kind}");
            }
        }
    }

    /// Fails when a reason is added without a sentence, or a sentence
    /// shows a raw name.
    #[test]
    fn every_gap_reason_has_a_sentence() {
        // Exhaustive: a new variant must be added here and to `ALL`.
        let listed = |g: GapReason| match g {
            GapReason::EventsLost
            | GapReason::QueueFull
            | GapReason::PluginInactive
            | GapReason::HostLimit
            | GapReason::UncleanShutdown
            | GapReason::TornRecord
            | GapReason::ClockJump
            | GapReason::SigningUnavailable
            | GapReason::PluginDisabled
            | GapReason::RecordingTruncated
            | GapReason::WriteFailed => GapReason::ALL.contains(&g),
        };
        for g in GapReason::ALL {
            assert!(listed(*g));
            assert_eq!(GapReason::parse(g.as_str()), Some(*g));
            for count in [None, Some(1), Some(12)] {
                for detail in ["", "keychain unavailable: x", "x reached its size limit"] {
                    let t = g.text(count, &["commands".into()], detail);
                    for s in std::iter::once(&t.title).chain(t.more.as_ref()) {
                        assert!(!s.contains(g.as_str()), "{s}");
                        assert!(!s.contains('-'), "{s}");
                        assert!(!s.contains(';'), "{s}");
                        assert!(
                            s.chars()
                                .next()
                                .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit()),
                            "{s}"
                        );
                    }
                    assert!(t.title.len() <= 64, "{}", t.title);
                }
            }
        }
        let t = GapReason::PluginInactive.text(Some(3), &["commands".into()], "");
        assert_eq!(
            t.title,
            "3 commands ran while the audit log was not running"
        );
        let t = GapReason::QueueFull.text(Some(1), &[], "");
        assert_eq!(
            t.title,
            "1 event was dropped because the log could not keep up"
        );
        let t = GapReason::SigningUnavailable.text(
            None,
            &[],
            "keychain unavailable: the keychain failed",
        );
        assert_eq!(t.title, "Not signed: the keyring could not be reached");
    }

    #[test]
    fn settings_in_words() {
        let at = |ct: bool, days: u64| {
            Record::new(
                1,
                2,
                [0; 32],
                &crate::record::body::settings(ct, days, 0, 0, 64, 0),
            )
        };
        assert_eq!(
            settings_text(&at(true, 90), None),
            "Command text stored, logs kept for 90 days"
        );
        assert_eq!(
            settings_text(&at(false, 90), Some(&at(true, 90))),
            "Command text switched off"
        );
        assert_eq!(
            settings_text(&at(true, 30), Some(&at(false, 90))),
            "Command text switched on, logs now kept for 30 days"
        );
        assert_eq!(
            settings_text(&at(true, 30), Some(&at(true, 30))),
            "Settings changed"
        );
    }

    #[test]
    fn small_helpers() {
        assert_eq!(duration(850), "850 ms");
        assert_eq!(duration(2_345), "2.3 s");
        assert_eq!(duration(245_000), "4 min 5 s");
        assert_eq!(duration(3_720_000), "1 h 2 min");
        assert_eq!(folder("file://web1/home/u"), "/home/u");
        assert_eq!(folder("/tmp"), "/tmp");
    }
}
