//! Version 4: what the instance answers to a layout request, and the caps
//! of those answers.
//!
//! A layout file's own text never travels in a request: `LayoutApply`
//! names the file and carries the SHA-256 of the bytes the client read, and
//! the instance reads the file itself and refuses when its bytes hash to
//! something else. The answers do carry text that came out of a file or out
//! of running programs (a session's name, an error line, a saved layout), so
//! every list and every string in them has a cap; the server cuts what it
//! sends to those caps ([`LayoutReport::bounded`]) and the client refuses an
//! answer that breaks one ([`LayoutReport::fits`]).

use serde::{Deserialize, Serialize};

use crate::window_name_is_valid;

/// Largest path of a layout file in a `LayoutApply`, in bytes.
pub const MAX_LAYOUT_PATH_BYTES: usize = 4096;

/// Most windows in a [`LayoutReport`] (a layout file holds no more).
pub const MAX_LAYOUT_WINDOWS: usize = 16;

/// Most error lines in a [`LayoutReport`] (a layout file reports no more).
pub const MAX_LAYOUT_LINES: usize = 20;

/// Largest error line and largest message in a [`LayoutReport`], in bytes
/// (a line names a file, a place in it and what is wrong there).
pub const MAX_LAYOUT_LINE_BYTES: usize = 8192;

/// Most parts in a window's `placed` or `not_placed` list.
pub const MAX_LAYOUT_PARTS: usize = 8;

/// Largest part name, in bytes.
pub const MAX_LAYOUT_PART_BYTES: usize = 32;

/// Largest note of one window, in bytes.
pub const MAX_LAYOUT_NOTE_BYTES: usize = 1024;

/// Largest saved layout, in bytes. A frame holds it with room to spare
/// ([`MAX_FRAME_BYTES`](crate::MAX_FRAME_BYTES)).
pub const MAX_LAYOUT_TEXT_BYTES: usize = 192 * 1024;

/// How an apply ended. The command line turns it into its exit status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutOutcome {
    /// Every window opened. Placement that could not be done is in the
    /// windows' lists, not here.
    #[default]
    Done,
    /// A window could not be opened, or the file could not be read.
    Failed,
    /// The layout file has errors; nothing was opened. The lines are in
    /// [`LayoutReport::details`].
    Errors,
    /// Refused; nothing was opened: the file is not trusted, its bytes are
    /// not the ones the client read, a limit, or a session that exists
    /// already and must not.
    Refused,
}

/// The answer to a `LayoutApply`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutReport {
    /// How it ended.
    pub outcome: LayoutOutcome,
    /// One sentence for anything but [`LayoutOutcome::Done`]; else empty.
    pub message: String,
    /// The layout file's errors, one per line, at most
    /// [`MAX_LAYOUT_LINES`].
    pub details: Vec<String>,
    /// One entry per window of the layout, in the file's order, as far as
    /// the apply came.
    pub windows: Vec<LayoutWindowReport>,
    /// Programs started.
    pub programs: u32,
}

/// What became of one window of an applied layout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutWindowReport {
    /// A session window's session, as it is named now (the name rule);
    /// `None` for a plain window.
    pub name: Option<String>,
    /// A session window.
    pub session: bool,
    /// What of the window's place was done (`"size"`, `"state"`, ...).
    pub placed: Vec<String>,
    /// What of it was asked for and not done.
    pub not_placed: Vec<String>,
    /// One sentence about what was not applied in this window.
    pub note: Option<String>,
}

/// The answer to a `LayoutSave`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutSaved {
    /// The layout, as the text of a layout file.
    Text(SavedLayout),
    /// `window` named no window of the instance.
    NoWindow,
}

/// A saved layout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLayout {
    /// The layout file's text, at most [`MAX_LAYOUT_TEXT_BYTES`].
    pub text: String,
    /// Windows written.
    pub windows: u32,
    /// Windows left out because a layout file cannot describe them (a
    /// window of another machine's session, for one).
    pub left_out: u32,
}

/// Cuts `s` to at most `max` bytes at a character boundary.
fn cut(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

fn part_is_valid(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_LAYOUT_PART_BYTES
        && p.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
}

impl LayoutWindowReport {
    fn fits(&self) -> bool {
        let parts = |list: &[String]| {
            list.len() <= MAX_LAYOUT_PARTS && list.iter().all(|p| part_is_valid(p))
        };
        self.name.as_deref().is_none_or(window_name_is_valid)
            && parts(&self.placed)
            && parts(&self.not_placed)
            && self
                .note
                .as_ref()
                .is_none_or(|n| n.len() <= MAX_LAYOUT_NOTE_BYTES)
    }

    fn bounded(mut self) -> Self {
        if self
            .name
            .as_deref()
            .is_some_and(|n| !window_name_is_valid(n))
        {
            self.name = None;
        }
        for list in [&mut self.placed, &mut self.not_placed] {
            list.retain(|p| part_is_valid(p));
            list.truncate(MAX_LAYOUT_PARTS);
        }
        if let Some(note) = &mut self.note {
            cut(note, MAX_LAYOUT_NOTE_BYTES);
        }
        self
    }
}

impl LayoutReport {
    /// A report that only says why nothing was done.
    #[must_use]
    pub fn refused(outcome: LayoutOutcome, message: impl Into<String>) -> Self {
        Self {
            outcome,
            message: message.into(),
            ..Self::default()
        }
    }

    /// Whether every list and string is within its cap (the client, before
    /// it believes an answer).
    #[must_use]
    pub fn fits(&self) -> bool {
        self.message.len() <= MAX_LAYOUT_LINE_BYTES
            && self.details.len() <= MAX_LAYOUT_LINES
            && self
                .details
                .iter()
                .all(|d| d.len() <= MAX_LAYOUT_LINE_BYTES)
            && self.windows.len() <= MAX_LAYOUT_WINDOWS
            && self.windows.iter().all(LayoutWindowReport::fits)
    }

    /// The report the server sends: every list and string cut to its cap
    /// (strings at a character boundary), so that it fits a frame and
    /// passes [`LayoutReport::fits`].
    #[must_use]
    pub fn bounded(mut self) -> Self {
        cut(&mut self.message, MAX_LAYOUT_LINE_BYTES);
        self.details.truncate(MAX_LAYOUT_LINES);
        for d in &mut self.details {
            cut(d, MAX_LAYOUT_LINE_BYTES);
        }
        self.windows.truncate(MAX_LAYOUT_WINDOWS);
        self.windows = self
            .windows
            .into_iter()
            .map(LayoutWindowReport::bounded)
            .collect();
        self
    }
}

impl LayoutSaved {
    /// Whether the text is within its cap.
    #[must_use]
    pub fn fits(&self) -> bool {
        match self {
            Self::Text(saved) => saved.text.len() <= MAX_LAYOUT_TEXT_BYTES,
            Self::NoWindow => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_FRAME_BYTES, Response, read_frame, write_frame};

    fn window(name: Option<&str>) -> LayoutWindowReport {
        LayoutWindowReport {
            name: name.map(str::to_owned),
            session: name.is_some(),
            placed: vec!["size".into(), "state".into()],
            not_placed: vec!["workspace".into()],
            note: Some("Its other tabs were not opened.".into()),
        }
    }

    fn report() -> LayoutReport {
        LayoutReport {
            outcome: LayoutOutcome::Done,
            message: String::new(),
            details: Vec::new(),
            windows: vec![window(Some("work")), window(None)],
            programs: 3,
        }
    }

    #[test]
    fn the_answers_round_trip_and_fit() {
        for a in [
            Response::LayoutApplied(report()),
            Response::LayoutApplied(LayoutReport::refused(
                LayoutOutcome::Refused,
                "the file is not trusted.",
            )),
            Response::LayoutSaved(LayoutSaved::NoWindow),
            Response::LayoutSaved(LayoutSaved::Text(SavedLayout {
                text: "version = 1\n".into(),
                windows: 1,
                left_out: 2,
            })),
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &a).unwrap();
            assert_eq!(read_frame::<Response>(&mut buf.as_slice()).unwrap(), a);
            assert!(a.check().is_ok(), "{a:?}");
        }
    }

    #[test]
    fn an_answer_over_a_cap_is_refused_by_the_client() {
        let long_name = "n".repeat(crate::MAX_WINDOW_NAME_BYTES + 1);
        let mut bad = Vec::new();
        let mut r = report();
        r.message = "m".repeat(MAX_LAYOUT_LINE_BYTES + 1);
        bad.push(r);
        let mut r = report();
        r.details = vec![String::new(); MAX_LAYOUT_LINES + 1];
        bad.push(r);
        let mut r = report();
        r.details = vec!["d".repeat(MAX_LAYOUT_LINE_BYTES + 1)];
        bad.push(r);
        let mut r = report();
        r.windows = vec![window(None); MAX_LAYOUT_WINDOWS + 1];
        bad.push(r);
        for name in [long_name.as_str(), "a b", "", "a\u{1b}[2J"] {
            let mut r = report();
            r.windows[0].name = Some(name.into());
            bad.push(r);
        }
        for part in [
            "",
            "Size",
            "a b",
            "x\n",
            &"p".repeat(MAX_LAYOUT_PART_BYTES + 1),
        ] {
            let mut r = report();
            r.windows[1].not_placed = vec![part.into()];
            bad.push(r);
        }
        let mut r = report();
        r.windows[0].placed = vec!["size".into(); MAX_LAYOUT_PARTS + 1];
        bad.push(r);
        let mut r = report();
        r.windows[0].note = Some("n".repeat(MAX_LAYOUT_NOTE_BYTES + 1));
        bad.push(r);
        for r in bad {
            assert!(!r.fits(), "{r:?}");
            assert!(Response::LayoutApplied(r).check().is_err());
        }
        let big = LayoutSaved::Text(SavedLayout {
            text: "t".repeat(MAX_LAYOUT_TEXT_BYTES + 1),
            ..SavedLayout::default()
        });
        assert!(!big.fits());
        assert!(Response::LayoutSaved(big).check().is_err());
    }

    /// The largest report there can be still goes into one frame, and what
    /// the server sends is cut to the caps at character boundaries.
    #[test]
    fn what_the_server_sends_is_cut_to_the_caps_and_fits_a_frame() {
        let wide = "\u{e9}";
        let mut w = window(Some("not a name"));
        w.placed = vec!["size".into(); MAX_LAYOUT_PARTS + 3];
        w.not_placed = vec!["BAD".into(), "monitor".into()];
        w.note = Some(wide.repeat(MAX_LAYOUT_NOTE_BYTES));
        let r = LayoutReport {
            outcome: LayoutOutcome::Errors,
            message: wide.repeat(MAX_LAYOUT_LINE_BYTES),
            details: vec![wide.repeat(MAX_LAYOUT_LINE_BYTES); MAX_LAYOUT_LINES + 5],
            windows: vec![w; MAX_LAYOUT_WINDOWS + 2],
            programs: u32::MAX,
        };
        assert!(!r.fits());
        let cut = Response::LayoutApplied(r).bounded();
        assert!(cut.check().is_ok());
        let Response::LayoutApplied(r) = &cut else {
            panic!("{cut:?}")
        };
        assert_eq!(r.outcome, LayoutOutcome::Errors);
        assert_eq!(r.details.len(), MAX_LAYOUT_LINES);
        assert!(r.details[0].len() <= MAX_LAYOUT_LINE_BYTES);
        assert!(r.details[0].chars().all(|c| c == '\u{e9}'));
        assert_eq!(r.windows.len(), MAX_LAYOUT_WINDOWS);
        assert_eq!(r.windows[0].name, None);
        assert_eq!(r.windows[0].placed.len(), MAX_LAYOUT_PARTS);
        assert_eq!(r.windows[0].not_placed, ["monitor"]);
        let mut buf = Vec::new();
        write_frame(&mut buf, &cut).unwrap();
        assert!(buf.len() < MAX_FRAME_BYTES as usize);
        assert_eq!(read_frame::<Response>(&mut buf.as_slice()).unwrap(), cut);

        // A saved layout too long to send becomes a plain failure.
        let big = Response::LayoutSaved(LayoutSaved::Text(SavedLayout {
            text: "t".repeat(MAX_LAYOUT_TEXT_BYTES + 1),
            windows: 1,
            left_out: 0,
        }))
        .bounded();
        assert!(matches!(&big, Response::Failed(_)), "{big:?}");
        // The largest one that is sent fits a frame.
        let most = Response::LayoutSaved(LayoutSaved::Text(SavedLayout {
            text: "t".repeat(MAX_LAYOUT_TEXT_BYTES),
            windows: 16,
            left_out: 0,
        }));
        let mut buf = Vec::new();
        write_frame(&mut buf, &most).unwrap();
        assert_eq!(read_frame::<Response>(&mut buf.as_slice()).unwrap(), most);
    }
}
