//! No sentence a window shows from a constant holds a run of spaces, a
//! line break or a tab: a string literal broken across lines without its
//! continuation mark would carry the next line's indent into the banner.

use super::{applied, close, controls, session, sessions_ui, toast};

fn check(texts: &[&str]) {
    for t in texts {
        assert!(!t.is_empty());
        assert!(!t.contains("  "), "{t:?} holds a run of spaces");
        assert!(
            !t.contains(['\n', '\r', '\t']),
            "{t:?} holds a line break or a tab"
        );
        assert_eq!(t.trim(), *t, "{t:?} starts or ends with a space");
    }
}

#[test]
fn window_texts_hold_no_run_of_spaces_or_line_break() {
    check(&[
        applied::NOTE_NOT_STARTED,
        close::ENDING,
        close::NAME_RULE,
        controls::HEADER_MANAGE,
        controls::HEADER_VIEW,
        controls::DISCONNECTED,
        crate::session::controls::DISCONNECT_DETAIL,
        session::NOT_ADMIN,
        sessions_ui::NOT_AN_ACCOUNT,
        sessions_ui::ROOT_ACCOUNT,
        toast::COPIED,
        toast::PROGRAM_COPIED,
        toast::CONFIG_RELOADED,
    ]);
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn promote_texts_hold_no_run_of_spaces_or_line_break() {
    use super::promote::transfer::{
        DETACHING, NO_HOST, NOT_TAKEN, PROMOTING, STOPPED, STOPPED_FIRST, STOPPING, UNKNOWN,
    };
    check(&[
        DETACHING,
        NO_HOST,
        NOT_TAKEN,
        PROMOTING,
        STOPPED,
        STOPPED_FIRST,
        STOPPING,
        UNKNOWN,
    ]);
}

/// The refusals of a disconnect, in both lengths, for every cause.
#[test]
fn disconnect_refusals_hold_no_run_of_spaces_or_line_break() {
    use crate::session::KickOutcome;
    use crate::session::controls::{
        KICK_CLOSED, KICK_LOST, KICK_NO_CONTROL, KICK_RECONNECTING, KICK_TOO_MANY, KickShown,
        KickStanding, kick_refusal,
    };
    let outcomes = [
        KickOutcome::NotFound,
        KickOutcome::Forbidden,
        KickOutcome::Failed(KICK_LOST.into()),
        KickOutcome::Failed(KICK_CLOSED.into()),
        KickOutcome::Failed(KICK_RECONNECTING.into()),
        KickOutcome::Failed(KICK_TOO_MANY.into()),
        KickOutcome::Failed(KICK_NO_CONTROL.into()),
        KickOutcome::Failed("the daemon's own words".into()),
    ];
    for o in &outcomes {
        for (read_only, admin) in [(false, true), (true, true), (false, false)] {
            for shown in [KickShown::Window, KickShown::Line] {
                let t = kick_refusal(o, KickStanding { read_only, admin }, shown).unwrap();
                check(&[&t]);
            }
        }
    }
}
