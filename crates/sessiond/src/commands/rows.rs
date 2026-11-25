//! The part of the command records that reads a terminal: where a mark
//! is, the pins on a record's two ends, and where a record's rows are when
//! somebody asks.
//!
//! Every function here runs under the pane's terminal lock and is bounded:
//! a mark is looked for in at most [`MARK_SCAN_ROWS`] rows, and an answer
//! looks at the two pins of each record.

use crabitty_session_proto::command::{CommandRec, CommandRows, CommandState, MarkLevel, RowsLost};
use crabitty_session_proto::ids::{Instance, PaneId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_vt_core::grid::{Grid, PromptKind, RowId};
use crabitty_vt_core::{Pin, PinLoss, Screen, Terminal};

use super::{Anchor, Clock, Mark, Open, Outcome, Record, Ring};

/// Rows looked at, from the bottom of the screen up, to find a mark.
pub const MARK_SCAN_ROWS: u64 = 512;

/// The column of the rightmost mark of `kind` on row `row`.
fn mark_on(g: &Grid, row: RowId, kind: PromptKind) -> Option<u16> {
    g.row_by_id(row)?
        .row()
        .prompt_marks()
        .iter()
        .filter(|m| m.kind == kind)
        .map(|m| m.col)
        .max()
}

/// The ids of the rows a mark is looked for in, newest first.
fn scan(g: &Grid) -> impl Iterator<Item = RowId> {
    let bottom = g.active_row_id(g.size().rows.saturating_sub(1)).0;
    let oldest = g.oldest_row_id().0;
    let from = bottom.saturating_sub(MARK_SCAN_ROWS - 1).max(oldest);
    (from..=bottom).rev().map(RowId)
}

/// Where the mark of `kind` that an event reported on `row` is now: on
/// that row if it still has one, else on the newest row that has one among
/// the last [`MARK_SCAN_ROWS`] rows of the primary screen. The event's row
/// can be stale: the program wrote on, and a resize gives rows new ids.
#[must_use]
pub fn find_mark(t: &Terminal, row: RowId, kind: PromptKind) -> Option<(RowId, u16)> {
    let g = t.primary_grid();
    if let Some(col) = mark_on(g, row, kind) {
        return Some((row, col));
    }
    scan(g).find_map(|r| mark_on(g, r, kind).map(|col| (r, col)))
}

/// The cursor of the primary screen, when that screen is shown.
fn cursor(t: &Terminal) -> Option<(RowId, u16)> {
    (t.active_screen() == Screen::Primary).then(|| {
        let c = t.cursor();
        (t.primary_grid().active_row_id(c.row), c.col)
    })
}

fn pin_at(t: &mut Terminal, at: Option<(RowId, u16)>) -> Option<Pin> {
    let (row, col) = at?;
    t.pin(row, col)
}

fn give_back(t: &mut Terminal, mut out: Outcome) -> Outcome {
    for p in out.release.drain(..) {
        t.unpin(p);
    }
    out
}

/// Notes the pins whose rows are gone and gives them back to the
/// terminal.
pub fn sweep(ring: &mut Ring, t: &mut Terminal) {
    let mut release = Vec::new();
    ring.sweep(
        |p| {
            t.pin_position(p)
                .is_none()
                .then(|| t.pin_loss(p).unwrap_or(PinLoss::Erased))
        },
        &mut release,
    );
    for p in release {
        t.unpin(p);
    }
}

/// A prompt start mark (A) reported on `row`.
pub fn prompt(ring: &mut Ring, t: &mut Terminal, row: RowId, at: Clock) -> Outcome {
    let end = if ring.running().is_some() {
        let pos = find_mark(t, row, PromptKind::PromptStart);
        pin_at(t, pos)
    } else {
        None
    };
    let out = ring.apply(Mark::Prompt, at, end);
    give_back(t, out)
}

/// A command line start mark (B).
pub fn input(ring: &mut Ring, at: Clock) {
    let _ = ring.apply(Mark::Input, at, None);
}

/// An output start mark (C) reported on `row`: opens the record `id` with
/// the command line and the folder given.
pub fn output(
    ring: &mut Ring,
    t: &mut Terminal,
    row: RowId,
    at: Clock,
    id: u64,
    command: Option<String>,
    cwd: Option<String>,
) -> Outcome {
    sweep(ring, t);
    let pos = find_mark(t, row, PromptKind::OutputStart);
    let end = if ring.running().is_some() {
        pin_at(t, pos)
    } else {
        None
    };
    let start = pin_at(t, pos);
    let open = Open {
        id,
        command,
        cwd,
        start,
    };
    let out = ring.apply(Mark::Output(open), at, end);
    give_back(t, out)
}

/// A command end mark (D) reported on `row`.
pub fn end(
    ring: &mut Ring,
    t: &mut Terminal,
    row: RowId,
    exit_code: Option<i32>,
    at: Clock,
) -> Outcome {
    let end = if ring.running().is_some() {
        let pos = find_mark(t, row, PromptKind::CommandEnd);
        pin_at(t, pos)
    } else {
        None
    };
    let out = ring.apply(Mark::End { exit_code }, at, end);
    give_back(t, out)
}

/// One prompt mark of the terminal, applied to `ring`. `open` is asked for
/// the new record's id, command line and folder, and only for an output
/// start mark.
pub fn mark(
    ring: &mut Ring,
    t: &mut Terminal,
    kind: PromptKind,
    row: RowId,
    exit_code: Option<i32>,
    at: Clock,
    open: impl FnOnce(&Terminal) -> (u64, Option<String>, Option<String>),
) -> Outcome {
    match kind {
        PromptKind::PromptStart => prompt(ring, t, row, at),
        PromptKind::CommandStart => {
            input(ring, at);
            Outcome::default()
        }
        PromptKind::OutputStart => {
            let (id, command, cwd) = open(t);
            output(ring, t, row, at, id, command, cwd)
        }
        PromptKind::CommandEnd => end(ring, t, row, exit_code, at),
    }
}

/// The active screen changed.
pub fn screen(ring: &mut Ring, at: Clock) {
    let _ = ring.apply(Mark::Screen, at, None);
}

/// The pane's program ended.
pub fn exited(ring: &mut Ring, t: &mut Terminal, at: Clock) -> Outcome {
    let end = if ring.running().is_some() {
        let pos = cursor(t);
        pin_at(t, pos)
    } else {
        None
    };
    let out = ring.apply(Mark::Exited, at, end);
    give_back(t, out)
}

/// What the old marks of a screen say, for a pane taken over with its
/// screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seed {
    /// The newest mark.
    pub kind: PromptKind,
    /// Its row.
    pub row: RowId,
    /// Its column.
    pub col: u16,
}

/// Reads the newest mark among the last [`MARK_SCAN_ROWS`] rows of the
/// primary screen and sets what it says in `ring`. No record is made from
/// an old mark.
pub fn seed(ring: &mut Ring, t: &Terminal) -> Option<Seed> {
    let g = t.primary_grid();
    let seed = scan(g).find_map(|row| {
        let r = g.row_by_id(row)?;
        let m = r.row().prompt_marks().last()?;
        Some(Seed {
            kind: m.kind,
            row,
            col: m.col,
        })
    })?;
    let (level, at_prompt) = match seed.kind {
        PromptKind::PromptStart | PromptKind::CommandStart => (MarkLevel::Prompt, true),
        PromptKind::OutputStart | PromptKind::CommandEnd => (MarkLevel::Full, false),
    };
    ring.seed(level, at_prompt);
    Some(seed)
}

enum End {
    At(u64),
    Never,
    Gone(PinLoss),
}

fn loss_of(t: &Terminal, pin: Pin) -> PinLoss {
    t.pin_loss(pin).unwrap_or(PinLoss::Erased)
}

fn lost(a: PinLoss, b: Option<PinLoss>) -> CommandRows {
    if a == PinLoss::Erased || b == Some(PinLoss::Erased) {
        CommandRows::Lost(RowsLost::Erased)
    } else {
        CommandRows::Lost(RowsLost::Evicted)
    }
}

/// Where the rows of `r` are now.
#[must_use]
pub fn rows_of(r: &Record, t: &Terminal) -> CommandRows {
    let g = t.primary_grid();
    let end = if r.state == CommandState::Running {
        // One past the cursor's row; while another screen is shown, one
        // past the last row of this one.
        let row = cursor(t).map_or_else(
            || g.active_row_id(g.size().rows.saturating_sub(1)),
            |(row, _)| row,
        );
        End::At(row.0 + 1)
    } else {
        match r.end {
            Anchor::Never => End::Never,
            Anchor::Gone(why) => End::Gone(why),
            Anchor::Live(p) => match t.pin_position(p) {
                Some((row, col)) => End::At(row.0 + u64::from(col > 0)),
                None => End::Gone(loss_of(t, p)),
            },
        }
    };
    let start = match r.start {
        Anchor::Never => return CommandRows::Lost(RowsLost::Untracked),
        Anchor::Gone(why) => Err(why),
        Anchor::Live(p) => t.pin_position(p).ok_or_else(|| loss_of(t, p)),
    };
    let epoch = g.geometry_epoch();
    match (start, end) {
        (_, End::Never) => CommandRows::Lost(RowsLost::Untracked),
        (Ok(_), End::Gone(why)) => lost(why, None),
        (Err(a), End::Gone(b)) => lost(a, Some(b)),
        (Ok((row, col)), End::At(end)) => {
            let marked = g.row_by_id(row).is_some_and(|x| {
                x.row()
                    .prompt_marks()
                    .iter()
                    .any(|m| m.kind == PromptKind::OutputStart && m.col == col)
            });
            if marked {
                CommandRows::Known {
                    epoch,
                    first: row.0,
                    end: end.max(row.0),
                    clipped: false,
                }
            } else {
                CommandRows::Lost(RowsLost::Erased)
            }
        }
        (Err(_), End::At(end)) => {
            let first = g.oldest_row_id().0;
            CommandRows::Known {
                epoch,
                first,
                end: end.max(first),
                clipped: true,
            }
        }
    }
}

/// `r` as it is sent.
#[must_use]
pub fn rec(r: &Record, instance: Instance, t: &Terminal) -> CommandRec {
    CommandRec {
        id: r.id,
        instance,
        state: r.state,
        command: r.command.clone(),
        cwd: r.cwd.clone(),
        exit_code: r.exit_code,
        started_ms: r.started_ms,
        ended_ms: r.ended_ms,
        duration_ms: r.duration_ms,
        alt_screen: r.alt_screen,
        rows: rows_of(r, t),
    }
}

/// The answer to a `CommandsRequest` about this pane.
pub fn reply(
    ring: &mut Ring,
    t: &mut Terminal,
    call: u32,
    pane: PaneId,
    instance: Instance,
    after: u64,
    max: usize,
) -> ControlMsg {
    let records = answer(ring, t, instance, after, max);
    ControlMsg::CommandsReply {
        call,
        pane,
        instance,
        marks: ring.level(),
        at_prompt: ring.at_prompt(),
        running: ring.running(),
        oldest: ring.oldest().map_or(0, |r| r.id),
        newest: ring.newest().map_or(0, |r| r.id),
        records,
    }
}

/// The records with an id above `after`, oldest first, at most `max`, as
/// they are sent.
pub fn answer(
    ring: &mut Ring,
    t: &mut Terminal,
    instance: Instance,
    after: u64,
    max: usize,
) -> Vec<CommandRec> {
    sweep(ring, t);
    ring.after(after, max)
        .map(|r| rec(r, instance, t))
        .collect()
}
