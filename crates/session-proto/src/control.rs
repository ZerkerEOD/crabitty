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
/// never granted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rights(pub u8);

impl Rights {
    /// The screen now and what appears from now on.
    pub const READ_SCREEN: u8 = 1 << 0;
    /// Scrollback from before, command records and their output.
    pub const READ_HISTORY: u8 = 1 << 1;
    /// Write, each time after a person allowed it.
    pub const WRITE_ASK: u8 = 1 << 2;
    /// Write without asking.
    pub const WRITE: u8 = 1 << 3;
    /// Every bit this build knows.
    pub const KNOWN: u8 = Self::READ_SCREEN | Self::READ_HISTORY | Self::WRITE_ASK | Self::WRITE;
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
        const NAMES: [(u8, &str); 4] = [
            (Rights::READ_SCREEN, "read_screen"),
            (Rights::READ_HISTORY, "read_history"),
            (Rights::WRITE_ASK, "write_ask"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rights_are_sets_of_the_four_known_bits() {
        assert_eq!(Rights::KNOWN, 0x0F);
        let all = Rights::ALL;
        assert!(all.has(Rights::WRITE | Rights::READ_SCREEN));
        let reads = Rights(Rights::READS);
        assert!(!reads.any(Rights::WRITE | Rights::WRITE_ASK));
        assert!(reads.has(Rights::READ_HISTORY));
        assert!(!reads.has(Rights::READ_HISTORY | Rights::WRITE));
        // An unknown bit is never carried through an intersection, and a
        // set of unknown bits alone is empty.
        assert_eq!(Rights(0xFF).and(Rights(0xF0)), Rights::NONE);
        assert_eq!(Rights(0xFF).and(Rights(0xFF)), Rights::ALL);
        assert!(Rights(0xF0).is_empty());
        assert!(!Rights(Rights::WRITE_ASK).is_empty());
    }

    #[test]
    fn right_names_follow_the_bit_order() {
        assert_eq!(Rights::NONE.names(), "");
        assert_eq!(Rights(Rights::READS).names(), "read_screen,read_history");
        assert_eq!(
            Rights::ALL.names(),
            "read_screen,read_history,write_ask,write"
        );
        assert_eq!(Rights(0xF0 | Rights::WRITE).names(), "write");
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
