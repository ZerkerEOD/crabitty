//! The calls of a control attachment that read a pane with its colours and
//! modes (`PaneCapture2`, answered `PaneCaptured2`) and type text, pastes
//! and named keys into it (`PaneInput`, answered `PaneInputDone`; feature
//! `AUTOMATION`). They follow the rules of `PaneCapture` and `PaneSend`
//! in the same order: what can be said of the message alone, the rights
//! of the attachment and its rate, its session's panes only, then the
//! access log, and for a write the bytes last. A `PaneInput` is one write
//! of the attachment's write budget, made in the order of its writes; its
//! bytes are built for the pane's keyboard modes at its turn
//! (`control::keys`).
//!
//! A peer from another account keeps its entry's role here as everywhere:
//! a read-only one holds no right to write, so its `PaneInput` is refused,
//! and its attachment reaches only a session of its entry.

use crabitty_session_proto::automation::{
    CaptureWhat2, HISTORY_ROWS_MAX, InputItem, PASTE_TEXT_MAX, check_input,
};
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::SendMode;
use crabitty_session_proto::control::{CaptureWhat, ReadCursor, Rights};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use crabitty_session_proto::{ProtoError, features};

use super::Actor;
use super::control::{NO_PANE, NOT_NEGOTIATED, What, selection};
use crate::control;
use crate::msg::ConnId;

/// The answer to a call of a connection that did not negotiate the bit
/// (its reader refuses the kind before it gets here).
const NO_AUTOMATION: &str = "the commands of programs that drive sessions were not negotiated";

/// The answer to a `PanePaste` of a connection that did not negotiate the
/// control calls and the large paste.
const NO_PASTE: &str = "a large paste was not negotiated on this connection";

impl Actor {
    /// Whether `conn` negotiated both the control calls and the bit;
    /// otherwise it is answered.
    fn automation_negotiated(&self, conn: ConnId) -> bool {
        if !self.control_negotiated(conn) {
            self.error(
                conn,
                ErrorCode::Unsupported,
                NOT_NEGOTIATED,
                ErrorAbout::Request,
            );
            return false;
        }
        let yes = self
            .h
            .port(conn)
            .is_some_and(|i| i.features & features::AUTOMATION != 0);
        if !yes {
            self.error(
                conn,
                ErrorCode::Unsupported,
                NO_AUTOMATION,
                ErrorAbout::Request,
            );
        }
        yes
    }

    /// `PaneCapture2`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn pane_capture2(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        what: CaptureWhat2,
        max_rows: u16,
        max_bytes: u32,
        styled: bool,
    ) {
        if !self.automation_negotiated(conn) {
            return;
        }
        // 1. What can be said of the message alone.
        let (old, history) = match what {
            CaptureWhat2::Screen => (CaptureWhat::Screen, 0),
            CaptureWhat2::ScreenWithHistory { rows } => (CaptureWhat::Screen, rows),
            CaptureWhat2::Tail { rows } => (CaptureWhat::Tail { rows }, 0),
            CaptureWhat2::Rows {
                epoch,
                first,
                count,
            } => (
                CaptureWhat::Rows {
                    epoch,
                    first,
                    count,
                },
                0,
            ),
            CaptureWhat2::Command { record } => (CaptureWhat::Command { record }, 0),
        };
        let (right, empty) = match what {
            CaptureWhat2::Screen => (Rights::READ_SCREEN, false),
            CaptureWhat2::ScreenWithHistory { rows } => (Rights::READ_HISTORY, rows == 0),
            CaptureWhat2::Tail { rows } => (Rights::READ_HISTORY, rows == 0),
            CaptureWhat2::Rows { count, .. } => (Rights::READ_HISTORY, count == 0),
            CaptureWhat2::Command { .. } => (Rights::READ_HISTORY, false),
        };
        if empty {
            self.call_error(
                conn,
                call,
                Refusal::Invalid,
                "at least one row has to be asked for",
            );
            return;
        }
        if history > HISTORY_ROWS_MAX {
            self.call_error(
                conn,
                call,
                Refusal::Invalid,
                "at most 2000 rows of history can be asked for",
            );
            return;
        }
        // 2. The rights, and 3. the rate.
        let Some((id, session)) = self.control_admit_read(conn, call, right) else {
            return;
        };
        // 4. The pane. One whose program ended can be read for as long as
        // it is shown.
        let handle = self.control_pane(session, pane);
        let (Some(h), Some(st)) = (handle, self.panes.get_mut(&pane)) else {
            self.call_error(conn, call, Refusal::NotFound, NO_PANE);
            return;
        };
        let instance = h.instance();
        let got = {
            let p = h.pane();
            let mut t = p.lock();
            selection(old, &mut st.records, &mut t).and_then(|sel| {
                control::styled::capture2(&t, sel, history, max_rows, max_bytes, styled).map_err(
                    |name| {
                        let m = match name {
                            Refusal::Gap => "these rows are no longer kept, or were never written",
                            _ => "at least one row has to be asked for",
                        };
                        (name, m)
                    },
                )
            })
        };
        let c = match got {
            Ok(c) => c,
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                return;
            }
        };
        let rows = u32::try_from(c.part.rows.len() + c.part.history.len()).unwrap_or(u32::MAX);
        let bytes = c.bytes as u64;
        self.control_read(id, pane, rows, bytes, || {
            let texts: Vec<&str> = c
                .part
                .history
                .iter()
                .chain(&c.part.rows)
                .map(|r| r.text.as_str())
                .collect();
            control::sha256_hex(texts.join("\n").as_bytes())
        });
        self.send(
            conn,
            ControlMsg::PaneCaptured2 {
                call,
                pane,
                instance,
                epoch: c.epoch,
                first: c.first,
                cursor_row: c.cursor_row,
                part: c.part,
                truncated: c.truncated,
                next: ReadCursor {
                    instance,
                    epoch: c.next_epoch,
                    row: c.next,
                },
            },
        );
    }

    /// `PaneInput`.
    pub(super) fn pane_input(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        items: Vec<InputItem>,
    ) {
        if !self.automation_negotiated(conn) {
            return;
        }
        // 1. What can be said of the message alone (the codec checked it
        // too; a path that skips the codec is covered here).
        if let Err(e) = check_input(&items) {
            let (name, m) = match e {
                ProtoError::TooLarge { .. } => (
                    Refusal::TooLarge,
                    "an input is at most 256 items and its text at most the size of a write",
                ),
                _ => (
                    Refusal::Invalid,
                    "an input needs one item at least, and only known keys and modifiers",
                ),
            };
            self.call_error(conn, call, name, m);
            return;
        }
        // 2. The rights, and 3. the rate (one write of the budget), and
        // the rest in the order of the writes of this attachment: the pane,
        // the bytes for its modes, the access log, the write.
        let Some(id) = self.control_admit_write(conn, call) else {
            return;
        };
        self.write_arrived(id, call, pane, What::Input { items });
    }

    /// `PanePaste`: one paste of up to [`PASTE_TEXT_MAX`] bytes, as a
    /// `PaneSend` of a paste in everything but its size. The whole text
    /// came in one message (the codec reassembled its frames within the
    /// kind's own cap), so nothing is collected here between messages. It
    /// goes the way of every write of the attachment: in order, one write of
    /// the budget, one access-log record with its size before the bytes,
    /// then one write to the pane, which the pane's writer hands to the
    /// program whole before anything queued after it.
    pub(super) fn pane_paste(&mut self, conn: ConnId, call: u32, pane: PaneId, text: String) {
        let negotiated = self
            .h
            .port(conn)
            .is_some_and(|i| i.features & features::PASTE != 0);
        if !self.control_negotiated(conn) || !negotiated {
            self.error(conn, ErrorCode::Unsupported, NO_PASTE, ErrorAbout::Request);
            return;
        }
        // 1. What can be said of the message alone (the codec checked it
        // too; a path that skips the codec is covered here).
        if text.len() > PASTE_TEXT_MAX {
            let m = format!("a paste is at most {PASTE_TEXT_MAX} bytes");
            self.call_error(conn, call, Refusal::TooLarge, &m);
            return;
        }
        let bytes = text.into_bytes();
        if let Err(e) = control::check_send(SendMode::Paste, &bytes) {
            self.call_error(conn, call, Refusal::Invalid, e.message());
            return;
        }
        // 2. The rights, and 3. the rate (one write of the budget), and
        // the rest in the order of the writes of this attachment.
        let Some(id) = self.control_admit_write(conn, call) else {
            return;
        };
        self.write_arrived(
            id,
            call,
            pane,
            What::Send {
                mode: SendMode::Paste,
                bytes,
            },
        );
    }
}

#[cfg(test)]
mod tests;
