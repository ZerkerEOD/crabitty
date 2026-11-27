//! The control calls (feature `CONTROL`): a connection that works on a
//! session's panes for a program instead of showing them to a person.
//!
//! Such a connection opens a control attachment with `ControlOpen` in place
//! of `Attach`. It has no size, no focus and no place in the list of
//! clients; it reads rows and writes bytes through calls, each carrying a
//! number the caller chose (`call`) which the answer repeats.
//!
//! Everything a caller sends here is a request. What it may do is decided
//! by the daemon from the connection and from the owner's settings, never
//! from a field of a message: [`Rights`] in `ControlOpen` can only ask for
//! less.
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order.

use serde::{Deserialize, Serialize};

use crate::ids::Instance;

/// Most bytes of `ControlOpen.label` and of `ControlInfo.label`.
pub const LABEL_MAX: usize = 64;
/// Most bytes of `ControlInfo.token` (a token's name, never its value).
pub const TOKEN_NAME_MAX: usize = 64;
/// Most entries of `ControlNotice.controls`.
pub const CONTROLS_MAX: usize = 32;
/// Most bytes of `PaneSend.bytes`: 64 KiB less the room the other fields
/// of the message need, so that the whole body fits the 64 KiB cap of a
/// control message.
pub const SEND_MAX: usize = (64 << 10) - 32;
/// Most bytes of `PaneSend.bytes` when a person has to allow the write:
/// what a prompt can show in full.
pub const SEND_ASK_MAX: usize = 4096;
/// Most rows of one `PaneCaptured`.
pub const CAPTURE_ROWS_MAX: usize = 2000;
/// Most bytes of row text in one `PaneCaptured`.
pub const CAPTURE_TEXT_MAX: usize = 960 << 10;
/// Most bytes of `PaneRows.tail`: the row the cursor is on, cut.
pub const READ_TAIL_MAX: usize = 16 << 10;
/// The longest `PaneRead.wait_ms`; a longer wait is lowered to this.
pub const READ_WAIT_MAX_MS: u32 = 30_000;
/// Most conditions in one `PaneWait`.
pub const WAIT_CONDITIONS_MAX: usize = 4;
/// Most bytes of the text a `PaneWait` looks for.
pub const WAIT_TEXT_MAX: usize = 256;
/// The longest `PaneWait.timeout_ms`; a longer one is lowered to this.
pub const WAIT_TIMEOUT_MAX_MS: u32 = 600_000;
/// The shortest and the longest quiet time `WaitFor::Silence` may ask for.
pub const SILENCE_MS: std::ops::RangeInclusive<u32> = 250..=600_000;
/// Most bytes of `PaneRun.command`.
pub const RUN_COMMAND_MAX: usize = 4096;
/// The longest `PaneRun.timeout_ms`; a longer one is lowered to this.
pub const RUN_TIMEOUT_MAX_MS: u32 = 600_000;
/// The output a `PaneRun` returns when the caller sends `u32::MAX` as
/// `max_output`.
pub const RUN_OUTPUT_DEFAULT: usize = 64 << 10;
/// Most bytes of `PaneRan.output`.
pub const RUN_OUTPUT_MAX: usize = 960 << 10;
/// Most calls one connection may have waiting for their answer.
pub const CALLS_MAX: usize = 16;
/// Of those, most that wait for something in a pane (`PaneWait`, and
/// `PaneRead` with a wait).
pub const WAITS_MAX: usize = 8;

/// What a control attachment may do, as a set of bits.
///
/// The daemon grants the bits that the connection's ceiling, the owner's
/// grant and the caller's wish all hold. A bit this build does not know is
/// never granted: `1 << 2` is not used, so a value from before writing
/// stopped being asked for never holds a right through it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rights(pub u8);

impl Rights {
    /// The screen now and what appears from now on.
    pub const READ_SCREEN: u8 = 1 << 0;
    /// Scrollback from before, command records and their output.
    pub const READ_HISTORY: u8 = 1 << 1;
    /// Type into a pane (`PaneSend`, `PaneRun`).
    pub const WRITE: u8 = 1 << 3;
    /// Every bit this build knows.
    pub const KNOWN: u8 = Self::READ_SCREEN | Self::READ_HISTORY | Self::WRITE;
    /// The two bits that read.
    pub const READS: u8 = Self::READ_SCREEN | Self::READ_HISTORY;

    /// No right.
    pub const NONE: Self = Self(0);
    /// Every right this build knows.
    pub const ALL: Self = Self(Self::KNOWN);

    /// Whether every bit of `bits` is held.
    #[must_use]
    pub const fn has(self, bits: u8) -> bool {
        self.0 & bits == bits
    }

    /// Whether at least one bit of `bits` is held.
    #[must_use]
    pub const fn any(self, bits: u8) -> bool {
        self.0 & bits != 0
    }

    /// The rights both sets hold, unknown bits dropped.
    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        Self(self.0 & other.0 & Self::KNOWN)
    }

    /// No known right is held.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 & Self::KNOWN == 0
    }

    /// The names of the held rights in bit order, joined with commas
    /// (`read_screen,read_history`); empty for none.
    #[must_use]
    pub fn names(self) -> String {
        const NAMES: [(u8, &str); 3] = [
            (Rights::READ_SCREEN, "read_screen"),
            (Rights::READ_HISTORY, "read_history"),
            (Rights::WRITE, "write"),
        ];
        let mut out = String::new();
        for (bit, name) in NAMES {
            if self.0 & bit != 0 {
                if !out.is_empty() {
                    out.push(',');
                }
                out.push_str(name);
            }
        }
        out
    }
}

/// How the bytes of a `PaneSend` are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SendMode {
    /// As they are.
    Raw,
    /// As a paste of UTF-8 text: filtered as a paste from a person is, and
    /// bracketed when the pane's program asked for bracketed paste.
    Paste,
}

/// How a write came to be allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Approval {
    /// The caller may write without asking.
    NotNeeded,
    /// A person allowed this one write.
    Once,
    /// A person allowed writes to this pane for the session.
    SessionGrant,
}

impl Approval {
    /// The name the access log uses.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NotNeeded => "not_needed",
            Self::Once => "once",
            Self::SessionGrant => "session",
        }
    }
}

/// Most bytes of `ApprovalRequest.bytes`: a write a person has to allow
/// ([`SEND_ASK_MAX`], or a command line of [`RUN_COMMAND_MAX`]) with the
/// paste brackets and the carriage return the daemon adds.
pub const APPROVAL_BYTES_MAX: usize = SEND_ASK_MAX + 64;
/// How long a client's approval prompt takes no key after it opened, so
/// that typing meant for a pane cannot answer it.
pub const APPROVAL_KEY_DELAY_MS: u64 = 500;

/// What an `ApprovalRequest` asks a person to allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalKind {
    /// Bytes for a pane (`PaneSend`), written as they are or as a paste.
    Send {
        /// How the caller asked for them to be written.
        mode: SendMode,
    },
    /// A command line typed at a pane's prompt (`PaneRun`).
    Run,
    /// A token that writes without asking. The request names no pane; its
    /// `token` is the name the program gave, and its `bytes` are a
    /// [`MintAsk`]: what the token would hold, where, and until when.
    MintToken,
}

/// A person's answer to an `ApprovalRequest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalChoice {
    /// This one write.
    Once,
    /// This write and the later ones of the same program to the same pane,
    /// until the program disconnects or the pane's program ends. Read as
    /// [`ApprovalChoice::Deny`] when the request did not offer it.
    Session,
    /// No.
    Deny,
}

/// Why the daemon closed an approval prompt (`ApprovalClosed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalEnd {
    /// An answer was taken.
    Answered,
    /// Nobody answered in time.
    TimedOut,
    /// The program that asked withdrew the request or disconnected.
    Cancelled,
    /// The pane closed or its program ended.
    PaneGone,
    /// The session ended, the control calls were turned off, the daemon
    /// stops, or this client may no longer answer.
    Ended,
}

/// Shows bytes that a program wants to type, for a person to read:
/// printable text as it is, and everything that a terminal would act on,
/// hide or turn around in a visible escaped form. Control characters
/// (C0, DEL, C1) and escape sequences become `\x1b`, `\r`, `\n`, `\t` or
/// `\xNN`; invisible and direction-changing characters become `\u{...}`;
/// bytes that are not UTF-8 become `\xNN`; a backslash is doubled so that
/// nothing printed can pass for an escape. The result holds no control
/// character at all.
#[must_use]
pub fn shown_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 4);
    let mut rest = bytes;
    while !rest.is_empty() {
        let (good, bad) = match std::str::from_utf8(rest) {
            Ok(s) => (s, &[][..]),
            Err(e) => {
                let (a, b) = rest.split_at(e.valid_up_to());
                // The prefix was checked just above.
                (std::str::from_utf8(a).unwrap_or_default(), b)
            }
        };
        for c in good.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\r' => out.push_str("\\r"),
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || c as u32 == 0x7F => {
                    let _ = write!(out, "\\x{:02x}", c as u32);
                }
                c if (0x80..0xA0).contains(&(c as u32)) || hidden(c) => {
                    let _ = write!(out, "\\u{{{:x}}}", c as u32);
                }
                c => out.push(c),
            }
        }
        if bad.is_empty() {
            break;
        }
        // One byte that does not start valid UTF-8, then go on after it.
        let _ = write!(out, "\\x{:02x}", bad[0]);
        rest = &bad[1..];
    }
    out
}

/// Characters that draw nothing, join or split what is around them, or
/// change the direction of text: never shown as themselves in a prompt.
const fn hidden(c: char) -> bool {
    matches!(c as u32,
        0x00AD          // soft hyphen
        | 0x034F        // combining grapheme joiner
        | 0x061C        // Arabic letter mark
        | 0x115F | 0x1160 // Hangul fillers
        | 0x17B4 | 0x17B5
        | 0x180B..=0x180F // Mongolian selectors and vowel separator
        | 0x200B..=0x200F // zero widths, LRM, RLM
        | 0x2028..=0x202E // separators, embeddings, overrides
        | 0x205F..=0x206F // spaces, invisible operators, isolates
        | 0x3164        // Hangul filler
        | 0xFE00..=0xFE0F // variation selectors
        | 0xFEFF        // byte order mark
        | 0xFFA0
        | 0xFFF0..=0xFFFB // specials, interlinear annotation
        | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF // tags, variation selectors supplement
    ) || matches!(
        c as u32,
        0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD
    )
}

/// Which rows a `PaneCapture` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureWhat {
    /// What a client shows now: the active screen, primary or alternate.
    Screen,
    /// The last `rows` rows of the primary grid, history included.
    Tail {
        /// How many rows, counted from the newest.
        rows: u32,
    },
    /// `count` rows from row `first` of geometry epoch `epoch` of the
    /// primary grid.
    Rows {
        /// The geometry epoch the row id belongs to.
        epoch: u64,
        /// The first row.
        first: u64,
        /// How many rows.
        count: u32,
    },
    /// The output of one command record.
    Command {
        /// The record's id.
        record: u64,
    },
}

/// One row of a pane as text.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RowText {
    /// The row's text with trailing blanks removed; no colours, no styles.
    pub text: String,
    /// The line goes on in the next row.
    pub wrapped: bool,
}

/// A place in a pane's rows from which a later read goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReadCursor {
    /// The pane instance the row belongs to.
    pub instance: Instance,
    /// The geometry epoch the row id belongs to.
    pub epoch: u64,
    /// The first row not yet returned.
    pub row: u64,
}

/// Where a `PaneRead` without a cursor starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReadStart {
    /// At the end: no rows now, and a cursor to read on from.
    Now,
    /// At the top of the screen.
    Screen,
    /// At the oldest row the pane keeps.
    Oldest,
}

/// Why a `PaneRead` did not go on exactly where its cursor said.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Gap {
    /// Rows left the scrollback before they were read; `skipped` of them
    /// are missing. The answer starts at the oldest row kept.
    Evicted {
        /// How many rows are missing.
        skipped: u64,
    },
    /// The pane changed size and the cursor could not be carried over. The
    /// answer starts at the top of the screen.
    Resized,
    /// The pane's program was started again. The answer starts at the top
    /// of the screen.
    Respawned,
    /// The terminal was reset or its scrollback cleared.
    Reset,
}

/// One thing a `PaneWait` waits for.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WaitFor {
    /// The shell is at a prompt; met at once when it already is.
    Prompt,
    /// A command record closed. `Some(n)`: met at once when a closed record
    /// with an id above `n` exists. `None`: the first record that closes
    /// after the call arrived.
    CommandEnded {
        /// Only records with a larger id.
        after: Option<u64>,
    },
    /// `text` appears: a plain substring of at most [`WAIT_TEXT_MAX`]
    /// bytes, no pattern language.
    Text {
        /// What to look for.
        text: String,
        /// Where.
        scope: TextScope,
    },
    /// No output for `ms` milliseconds ([`SILENCE_MS`]).
    Silence {
        /// The quiet time.
        ms: u32,
    },
    /// The pane's program ended; met at once when it already has.
    Exit,
}

/// Where `WaitFor::Text` looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TextScope {
    /// What is written after the call arrived, a wrapped line read whole.
    New,
    /// The screen that is shown, now and after each change.
    Screen,
}

/// What ended a `PaneWait`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WaitResult {
    /// The shell is at a prompt.
    Prompt,
    /// This record closed.
    CommandEnded(crate::command::CommandRec),
    /// The text was found on this row (of the screen that was searched).
    Text {
        /// The row id where the text starts.
        row: u64,
    },
    /// The pane was quiet this long.
    Silence {
        /// Milliseconds without output.
        quiet_ms: u64,
    },
    /// The pane's program ended.
    Exit {
        /// Its exit code, when it had one.
        code: Option<i32>,
    },
    /// Nothing was met in time.
    TimedOut,
}

/// Why the output of a `PaneRun` may be incomplete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutputPartial {
    /// The command used the alternate screen; only what reached the main
    /// screen is there.
    AltScreen,
    /// Its first rows left the scrollback.
    Evicted,
    /// The screen was cleared; the output is empty.
    Erased,
    /// The daemon could not follow where the output was; it is empty.
    Untracked,
}

/// How a control attachment's connection reached the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ControlTransport {
    /// The daemon's local socket or pipe.
    Local,
    /// Through the SSH bridge.
    Ssh,
    /// A direct encrypted connection from a paired device.
    Tls,
    /// Through the hosted broker.
    Broker,
    /// Not a connection: a plugin that runs inside the session daemon
    /// (only in an `ApprovalRequest`, whose `label` is then the plugin's
    /// name from its manifest; never in a [`ControlInfo`]).
    Plugin,
}

/// One control attachment as the clients of its session see it.
///
/// `label` is whatever the caller wrote about itself; `pid` and `uid` are
/// what the daemon read from the connection.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ControlInfo {
    /// The control attachment's id.
    pub control: u64,
    /// What the caller calls itself, sanitised, at most [`LABEL_MAX`]
    /// bytes. A claim, not an identity.
    pub label: String,
    /// The process on the other end of a local connection.
    pub pid: Option<u32>,
    /// The user on the other end of a local connection.
    pub uid: Option<u32>,
    /// How the connection reached the daemon.
    pub transport: ControlTransport,
    /// What it was granted.
    pub rights: Rights,
    /// The name of the token it opened with, never the token; at most
    /// [`TOKEN_NAME_MAX`] bytes.
    pub token: Option<String>,
    /// Wall clock when it opened, in milliseconds since the Unix epoch.
    pub opened_ms: u64,
    /// How many writes it made.
    pub writes: u32,
    /// Wall clock of its last write.
    pub last_write_ms: Option<u64>,
    /// How many panes a person allowed it to write to for the session.
    pub session_grants: u16,
}

/// Most tokens a daemon keeps (`TokenListed.tokens`); one more mint is
/// answered `Limit`.
pub const TOKENS_MAX: usize = 64;
/// The life of a token minted with `life_s: 0`: 24 hours.
pub const TOKEN_LIFE_DEFAULT_S: u32 = 24 * 60 * 60;
/// The longest life of a token: 90 days. There is no token without an end.
pub const TOKEN_LIFE_MAX_S: u32 = 90 * 24 * 60 * 60;

/// Whether `name` is a token name: 1 to [`TOKEN_NAME_MAX`] characters of
/// `A` to `Z`, `a` to `z`, `0` to `9`, `.`, `_` and `-`.
#[must_use]
pub fn token_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= TOKEN_NAME_MAX
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// One token as `TokenListed` shows it: what it allows and how it was
/// used, never the token and never its hash.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenInfo {
    /// Its name (1 to [`TOKEN_NAME_MAX`] bytes).
    pub name: String,
    /// The rights it holds at most.
    pub rights: Rights,
    /// The one session it opens, by name; `None` for any session.
    pub session: Option<String>,
    /// Wall clock when it ends, in milliseconds since the Unix epoch.
    pub expires_ms: u64,
    /// Wall clock when it was minted.
    pub created_ms: u64,
    /// The process that minted it, on a local connection.
    pub created_pid: Option<u32>,
    /// The user that minted it, on a local connection.
    pub created_uid: Option<u32>,
    /// Wall clock of the last open with it.
    pub last_used_ms: Option<u64>,
    /// How many control attachments were opened with it.
    pub uses: u64,
}

/// What a person is asked to allow for a token that writes without
/// asking (`ApprovalRequest` of kind [`ApprovalKind::MintToken`]): the
/// request's `bytes` are this, encoded with [`MintAsk::encode`], and its
/// `sha256` is of those bytes. The token's name is the request's `token`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MintAsk {
    /// The rights the token would hold.
    pub rights: Rights,
    /// The one session it would open; `None` for any session.
    pub session: Option<String>,
    /// Wall clock when it would end, in milliseconds since the Unix epoch.
    pub until_ms: u64,
}

impl MintAsk {
    /// The bytes of an `ApprovalRequest` for this.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    /// What `bytes` ask, when they are exactly one encoded [`MintAsk`]
    /// whose session name is at most 64 bytes, written the one way
    /// [`MintAsk::encode`] writes it (an over-long number is refused, so
    /// that two different byte strings never show the same prompt).
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (m, rest): (Self, &[u8]) = postcard::take_from_bytes(bytes).ok()?;
        let session_ok = m
            .session
            .as_ref()
            .is_none_or(|s| s.len() <= crate::text::NAME_MAX);
        (rest.is_empty() && session_ok && m.encode() == bytes).then_some(m)
    }
}

/// The rights in plain words for a person, in bit order, joined with
/// commas; "no rights" for none.
#[must_use]
pub fn rights_words(r: Rights) -> String {
    const WORDS: [(u8, &str); 3] = [
        (Rights::READ_SCREEN, "read the screen"),
        (Rights::READ_HISTORY, "read earlier output and commands"),
        (Rights::WRITE, "type into panes"),
    ];
    let words: Vec<&str> = WORDS
        .iter()
        .filter(|(bit, _)| r.0 & bit != 0)
        .map(|(_, w)| *w)
        .collect();
    if words.is_empty() {
        "no rights".into()
    } else {
        words.join(", ")
    }
}

/// A wall-clock time in milliseconds since the Unix epoch as a date and a
/// time of day in UTC (`2026-11-27 14:05 UTC`).
#[must_use]
pub fn utc_text(ms: u64) -> String {
    let secs = ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX / 2);
    let in_day = secs % 86_400;
    // Days since 1970-01-01 to a civil date in the proleptic Gregorian
    // calendar (the usual era-based conversion).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        in_day / 3600,
        in_day % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rights_are_sets_of_the_three_known_bits() {
        assert_eq!(Rights::KNOWN, 0x0B);
        let all = Rights::ALL;
        assert!(all.has(Rights::WRITE | Rights::READ_SCREEN));
        let reads = Rights(Rights::READS);
        assert!(!reads.any(Rights::WRITE));
        assert!(reads.has(Rights::READ_HISTORY));
        assert!(!reads.has(Rights::READ_HISTORY | Rights::WRITE));
        // An unknown bit is never carried through an intersection, and a
        // set of unknown bits alone is empty.
        assert_eq!(Rights(0xFF).and(Rights(0xF0)), Rights::NONE);
        assert_eq!(Rights(0xFF).and(Rights(0xFF)), Rights::ALL);
        assert!(Rights(0xF0).is_empty());
        // The bit that once meant writing after a question is unknown.
        assert!(Rights(1 << 2).is_empty());
        assert_eq!(Rights(0x0F).and(Rights::ALL), Rights::ALL);
        assert_eq!(Rights::ALL.0, 0x0B);
    }

    #[test]
    fn right_names_follow_the_bit_order() {
        assert_eq!(Rights::NONE.names(), "");
        assert_eq!(Rights(Rights::READS).names(), "read_screen,read_history");
        assert_eq!(
            Rights::ALL.names(),
            "read_screen,read_history,write"
        );
        assert_eq!(Rights(1 << 2).names(), "");
        assert_eq!(Rights(0xF0 | Rights::WRITE).names(), "write");
    }

    /// Nothing a terminal acts on, hides or turns around is left in what
    /// a prompt shows.
    fn plain(shown: &str) -> bool {
        shown.chars().all(|c| !c.is_control() && !hidden(c))
    }

    #[test]
    fn shown_bytes_escape_every_control_character() {
        // Every C0 control and DEL.
        for b in (0u8..0x20).chain([0x7F]) {
            let got = shown_bytes(&[b]);
            let want = match b {
                b'\r' => "\\r".to_owned(),
                b'\n' => "\\n".to_owned(),
                b'\t' => "\\t".to_owned(),
                _ => format!("\\x{b:02x}"),
            };
            assert_eq!(got, want, "0x{b:02x}");
        }
        // Every C1 control, as UTF-8 and as a lone byte.
        for c in 0x80u32..0xA0 {
            let ch = char::from_u32(c).unwrap();
            let mut buf = [0; 4];
            assert_eq!(
                shown_bytes(ch.encode_utf8(&mut buf).as_bytes()),
                format!("\\u{{{c:x}}}")
            );
            assert_eq!(shown_bytes(&[c as u8]), format!("\\x{c:02x}"));
        }
    }

    #[test]
    fn shown_bytes_table() {
        let table: &[(&[u8], &str)] = &[
            (b"ls -la", "ls -la"),
            (b"echo hi\r", "echo hi\\r"),
            (b"\x1b[200~make\x1b[201~\r", "\\x1b[200~make\\x1b[201~\\r"),
            (b"\x1b]52;c;aGk=\x07", "\\x1b]52;c;aGk=\\x07"),
            (b"a\\x1b", "a\\\\x1b"),
            (
                "caf\u{e9} \u{65e5}\u{672c}".as_bytes(),
                "caf\u{e9} \u{65e5}\u{672c}",
            ),
            (
                "rm -rf /\u{202e}gpj.txt".as_bytes(),
                "rm -rf /\\u{202e}gpj.txt",
            ),
            ("a\u{200b}b".as_bytes(), "a\\u{200b}b"),
            ("\u{feff}x".as_bytes(), "\\u{feff}x"),
            ("\u{2066}x\u{2069}".as_bytes(), "\\u{2066}x\\u{2069}"),
            (b"\xff\xfe ok \xc3", "\\xff\\xfe ok \\xc3"),
            (b"\xe2\x80", "\\xe2\\x80"),
        ];
        for (bytes, want) in table {
            assert_eq!(&shown_bytes(bytes), want, "{bytes:?}");
        }
        for c in (0x202A..=0x202E)
            .chain(0x2066..=0x2069)
            .chain(0x200B..=0x200F)
            .chain([0xFEFF])
        {
            let ch = char::from_u32(c).unwrap();
            assert_eq!(
                shown_bytes(ch.to_string().as_bytes()),
                format!("\\u{{{c:x}}}")
            );
        }
    }

    #[test]
    fn shown_bytes_leave_nothing_plain_in_any_byte_string() {
        // Every single byte, every pair of bytes, and a long line.
        for a in 0u8..=255 {
            assert!(plain(&shown_bytes(&[a])), "{a}");
            for b in 0u8..=255 {
                assert!(plain(&shown_bytes(&[a, b])), "{a} {b}");
            }
        }
        let line: Vec<u8> = (0..4096u32).map(|i| (i * 37 % 256) as u8).collect();
        let shown = shown_bytes(&line);
        assert!(plain(&shown));
        assert!(shown.len() >= line.len());
        // A long line of text is shown whole, not cut.
        let text = "x".repeat(4096);
        assert_eq!(shown_bytes(text.as_bytes()), text);
    }

    #[test]
    fn token_names_follow_the_rule() {
        for ok in ["a", "build-bot_1.2", &"x".repeat(64)] {
            assert!(token_name_ok(ok), "{ok}");
        }
        for bad in [
            "",
            &"x".repeat(65),
            "a b",
            "a/b",
            "ä",
            "a\n",
            "~index",
            "a:b",
        ] {
            assert!(!token_name_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_mint_ask_decodes_only_whole_and_short() {
        let a = MintAsk {
            rights: Rights(Rights::WRITE | Rights::READ_SCREEN),
            session: Some("work".into()),
            until_ms: 1_800_000_000_000,
        };
        let b = a.encode();
        assert_eq!(MintAsk::decode(&b), Some(a.clone()));
        let mut longer = b.clone();
        longer.push(0);
        assert_eq!(MintAsk::decode(&longer), None);
        assert_eq!(MintAsk::decode(&b[..b.len() - 1]), None);
        // An over-long number (the fuzz finding) is refused.
        assert_eq!(
            MintAsk::decode(&[9, 1, 4, 0, 0, 0, 56, 255, 255, 255, 255, 0]),
            None
        );
        let long = MintAsk {
            session: Some("s".repeat(65)),
            ..a
        };
        assert_eq!(MintAsk::decode(&long.encode()), None);
    }

    #[test]
    fn rights_in_words_and_dates_in_utc() {
        assert_eq!(rights_words(Rights::NONE), "no rights");
        assert_eq!(
            rights_words(Rights(Rights::WRITE | Rights::READ_SCREEN)),
            "read the screen, type without asking"
        );
        assert_eq!(utc_text(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_text(951_782_400_000), "2000-02-29 00:00 UTC");
        assert_eq!(utc_text(1_798_761_599_000), "2026-12-31 23:59 UTC");
        assert_eq!(utc_text(4_107_542_400_000), "2100-03-01 00:00 UTC");
    }

    #[test]
    fn a_full_send_fits_a_control_message() {
        let m = crate::msg::ControlMsg::PaneSend {
            call: u32::MAX,
            pane: crate::ids::PaneId(u64::MAX),
            mode: SendMode::Paste,
            bytes: vec![0xFF; SEND_MAX],
        };
        let body = postcard::to_stdvec(&m).unwrap();
        assert!(body.len() <= 64 << 10, "{}", body.len());
    }
}
