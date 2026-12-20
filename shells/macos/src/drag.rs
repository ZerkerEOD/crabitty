//! A tab dragged out of its strip, the parts that need no AppKit: the
//! private pasteboard type, the token the drag carries, the title of the
//! picture that follows the pointer, the operations AppKit is answered
//! with, and how an ended dragging session is told to the core
//! (`TabDragEnd`). `mac::tab_drag` does the rest.
//!
//! The drag carries one item of a private pasteboard type whose only
//! content is a token this process made for that one drag (a number of
//! this process, a serial and the key of the window the drag began in).
//! A window takes a tab drag only when the token is the one of the drag
//! this process runs now; anything else (another process of this program,
//! another program, a stale drag) is refused.

use crabitty_core::TabDragEnd;
use crabitty_core::layout::WindowId;

/// `NSDragOperationNone`.
pub(crate) const OP_NONE: usize = 0;
/// `NSDragOperationCopy`: dropped files and text type a copy of what was
/// dragged.
pub(crate) const OP_COPY: usize = 1;
/// `NSDragOperationMove`: a tab moves.
pub(crate) const OP_MOVE: usize = 16;

/// `NSDraggingContextWithinApplication`.
pub(crate) const WITHIN_APPLICATION: isize = 1;

/// The longest token a window reads from a pasteboard; a longer one is
/// not ours.
pub(crate) const TOKEN_MAX: usize = 96;

/// Characters of a tab's title on the picture that follows the pointer.
const TITLE_CHARS: usize = 40;

/// The private pasteboard type of a tab drag (a reverse-DNS name under the
/// application's identifier, as AppKit asks of private types).
pub(crate) fn pasteboard_type() -> String {
    format!("{}.tab-drag", crabitty_brand::APP_ID)
}

/// The token of one drag: this process's number, the drag's serial, the
/// key of the window it began in.
pub(crate) fn token(process: u64, serial: u64, window: u64) -> String {
    format!("{process:016x}.{serial}.{window}")
}

/// Whether `got`, read from a drag's pasteboard, is the token of the drag
/// this process runs now (`expected`).
pub(crate) fn token_matches(expected: Option<&str>, got: &str) -> bool {
    match expected {
        Some(e) => !e.is_empty() && got.len() <= TOKEN_MAX && got == e,
        None => false,
    }
}

/// The title the picture shows: without control characters, at most
/// [`TITLE_CHARS`] characters (cut with an ellipsis), "Tab" when nothing
/// is left.
pub(crate) fn image_title(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        return "Tab".to_owned();
    }
    if clean.chars().count() <= TITLE_CHARS {
        return clean.to_owned();
    }
    let mut cut: String = clean.chars().take(TITLE_CHARS - 1).collect();
    cut = cut.trim_end().to_owned();
    cut.push('\u{2026}');
    cut
}

/// What the source offers AppKit: a move inside this application, nothing
/// to other applications (they cannot read the token anyway).
pub(crate) fn source_operations(context: isize) -> usize {
    if context == WITHIN_APPLICATION {
        OP_MOVE
    } else {
        OP_NONE
    }
}

/// What AppKit said when the dragging session ended, and what this process
/// saw of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ended {
    /// A window of this process took the drop: its id and the place among
    /// its tabs.
    pub dropped: Option<(WindowId, Option<usize>)>,
    /// The operation the session ended with (`OP_NONE` when nothing took
    /// it).
    pub operation: usize,
    /// The session ended on Escape.
    pub escape: bool,
    /// The left button was still held when it ended (Escape, or the system
    /// ended the drag).
    pub button_held: bool,
    /// It ended over a window of this process (which did not take it).
    pub over_own_window: bool,
}

/// How the drag ended, for `TerminalWindow::tab_drag_ended`: onto the
/// window that took the drop; cancelled on Escape, when the system ended it
/// with the button held, or when a window of this process refused it;
/// outside every window when it was released anywhere else.
pub(crate) fn ending(e: Ended) -> TabDragEnd {
    if let Some((window, index)) = e.dropped
        && e.operation != OP_NONE
    {
        return TabDragEnd::Onto { window, index };
    }
    if e.escape || e.button_held || e.over_own_window {
        return TabDragEnd::Cancelled;
    }
    TabDragEnd::Outside
}

#[cfg(test)]
mod tests {
    use super::*;

    // Broken, this shows another process's drag (or a stale one) taken as
    // ours: a window would move a tab nobody dragged.
    #[test]
    fn only_the_token_of_the_drag_now_matches() {
        let t = token(0xabc, 3, 7);
        assert!(token_matches(Some(&t), &t));
        assert!(!token_matches(None, &t), "no drag runs now");
        assert!(
            !token_matches(Some(&t), &token(0xabc, 2, 7)),
            "a stale drag"
        );
        assert!(
            !token_matches(Some(&t), &token(0xabd, 3, 7)),
            "another process"
        );
        assert!(!token_matches(Some(""), ""));
        let long = "x".repeat(TOKEN_MAX + 1);
        assert!(!token_matches(Some(&long), &long));
    }

    // Broken, this shows the private type outside the application's own
    // name space, where another program could claim it.
    #[test]
    fn the_type_is_private_to_the_application() {
        let ty = pasteboard_type();
        assert!(ty.starts_with(crabitty_brand::APP_ID));
        assert!(ty.ends_with(".tab-drag"));
        assert!(!ty.starts_with("public."));
    }

    // Broken, this shows a picture with control characters in it, or one
    // as wide as a long title.
    #[test]
    fn the_picture_s_title_is_clean_and_short() {
        assert_eq!(image_title("  zsh  "), "zsh");
        assert_eq!(image_title("a\u{1b}[31mb"), "a [31mb");
        assert_eq!(image_title("\n\t"), "Tab");
        let long = image_title(&"y".repeat(100));
        assert_eq!(long.chars().count(), TITLE_CHARS);
        assert!(long.ends_with('\u{2026}'));
    }

    // Broken, this shows the source offering the drag to other programs, or
    // refusing its own windows.
    #[test]
    fn a_move_is_offered_inside_the_application_only() {
        assert_eq!(source_operations(WITHIN_APPLICATION), OP_MOVE);
        assert_eq!(source_operations(0), OP_NONE);
    }

    // Broken, this shows a refused drop or Escape turned into a new window,
    // or a release outside every window kept as nothing.
    #[test]
    fn each_ending_is_told_as_the_core_names_it() {
        let w = WindowId(4);
        let dropped = Ended {
            dropped: Some((w, Some(1))),
            operation: OP_MOVE,
            ..Ended::default()
        };
        assert_eq!(
            ending(dropped),
            TabDragEnd::Onto {
                window: w,
                index: Some(1)
            }
        );
        assert_eq!(ending(Ended::default()), TabDragEnd::Outside);
        for e in [
            Ended {
                escape: true,
                ..Ended::default()
            },
            Ended {
                button_held: true,
                ..Ended::default()
            },
            Ended {
                over_own_window: true,
                ..Ended::default()
            },
            // A drop AppKit ended with no operation is not a drop.
            Ended {
                dropped: Some((w, None)),
                over_own_window: true,
                ..Ended::default()
            },
        ] {
            assert_eq!(ending(e), TabDragEnd::Cancelled, "{e:?}");
        }
    }
}
