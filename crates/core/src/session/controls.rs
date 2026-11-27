//! The list of programs that control a session (feature `CONTROL`), as
//! the window and the in-terminal client show it: the mark on the
//! session while the list is not empty, and one line per program.
//!
//! A line is built so that a program cannot make its own row read as
//! something else. It starts with what the daemon measured about the
//! connection, in this module's words (how it reached the daemon, the
//! process id); then the program's own label after "calls itself", in
//! quotes; then the rest the daemon measured (the rights, the token's
//! name, when it connected, its writes and its panes). The label and the
//! token's name are shown through [`shown_bytes`](super::shown_bytes)
//! (control, invisible and direction-changing characters escaped), with
//! every quote and the column separator escaped as well, and cut to
//! [`LABEL_SHOWN`] characters: they can neither end their quotes early,
//! nor start a column, nor reach a second line. Nothing here is ever used
//! as anything but text, and the only value a row carries back is its
//! `control` id.

use crabitty_session_proto::control::{
    ControlTransport, Rights, rights_words, shown_bytes, utc_text,
};

use super::{ControlMember, KickOutcome};

/// Most characters of a label or a token's name shown.
pub const LABEL_SHOWN: usize = 64;

/// The column separator of a line.
pub const SEP: &str = " \u{b7} ";

/// `text` as a quoted claim's inside: visibly escaped, quotes and the
/// separator escaped too, cut to [`LABEL_SHOWN`] characters (an escape is
/// never cut in half); `…` marks a cut.
fn quoted(text: &str) -> String {
    let mut out = String::new();
    for (shown, c) in text.chars().enumerate() {
        if shown >= LABEL_SHOWN {
            out.push('\u{2026}');
            break;
        }
        match c {
            '"' => out.push_str("\\\""),
            '\u{201c}' | '\u{201d}' | '\u{b7}' | '\u{2022}' | '|' => {
                out.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
            }
            c => out.push_str(&shown_bytes(c.encode_utf8(&mut [0; 4]).as_bytes())),
        }
    }
    out
}

/// What the program calls itself, as shown: `calls itself "…"`, or words
/// of this module's own when the label is empty.
#[must_use]
pub fn label_claim(label: &str) -> String {
    if label.trim().is_empty() {
        "gave no name".to_owned()
    } else {
        format!("calls itself \"{}\"", quoted(label))
    }
}

/// How a program reached the daemon, in words.
#[must_use]
pub const fn transport_words(t: ControlTransport) -> &'static str {
    match t {
        ControlTransport::Local => "on this computer",
        ControlTransport::Ssh => "over SSH",
        ControlTransport::Tls => "from a paired device",
        ControlTransport::Broker => "through the relay",
        ControlTransport::Shared => "from another account",
    }
}

/// Who is at the other end, in this module's words around the name the
/// daemon gave: `account "dana"` for another account, `device "Pixel"` for
/// a paired device; `None` when the daemon sent no name. The name is
/// escaped and cut as a label is.
#[must_use]
pub fn who_column(m: &ControlMember) -> Option<String> {
    let who = m.who.as_deref().filter(|w| !w.trim().is_empty())?;
    Some(match m.transport {
        ControlTransport::Shared => format!("account \"{}\"", quoted(who)),
        ControlTransport::Tls | ControlTransport::Broker => {
            format!("device \"{}\"", quoted(who))
        }
        ControlTransport::Local | ControlTransport::Ssh => return None,
    })
}

/// The rights in the words of the user documents: "may read the screen,
/// type into panes".
#[must_use]
pub fn rights_text(r: Rights) -> String {
    if r.is_empty() {
        "no rights".to_owned()
    } else {
        format!("may {}", rights_words(r))
    }
}

/// Whether the program can type into the session's panes: it holds
/// `write`. Nobody is asked before it types.
#[must_use]
pub const fn may_type(m: &ControlMember) -> bool {
    m.rights.has(Rights::WRITE)
}

/// The columns the daemon measured about the connection, before the
/// claim: how it reached the daemon, who is at the other end where the
/// daemon named it, and its process id where given.
#[must_use]
pub fn head_columns(m: &ControlMember) -> Vec<String> {
    let mut v = vec![transport_words(m.transport).to_owned()];
    v.extend(who_column(m));
    if let Some(pid) = m.pid {
        v.push(format!("process {pid}"));
    }
    v
}

/// The columns the daemon measured after the claim: rights, the token's
/// name, when it connected, its writes, its panes.
#[must_use]
pub fn detail_columns(m: &ControlMember) -> Vec<String> {
    let mut v = vec![rights_text(m.rights)];
    if let Some(t) = &m.token {
        v.push(format!("token \"{}\"", quoted(t)));
    }
    v.push(format!("connected {}", utc_text(m.opened_ms)));
    v.push(match (m.writes, m.last_write_ms) {
        (0, _) => "no writes".to_owned(),
        (1, Some(at)) => format!("1 write, at {}", utc_text(at)),
        (n, Some(at)) => format!("{n} writes, the last at {}", utc_text(at)),
        (1, None) => "1 write".to_owned(),
        (n, None) => format!("{n} writes"),
    });
    v
}

/// Every column the daemon measured, in order (head, then detail).
#[must_use]
pub fn measured_columns(m: &ControlMember) -> Vec<String> {
    let mut v = head_columns(m);
    v.extend(detail_columns(m));
    v
}

/// [`detail_columns`] as one line.
#[must_use]
pub fn detail_text(m: &ControlMember) -> String {
    detail_columns(m).join(SEP)
}

/// One line for `m`: the connection's columns, the claim, the rest. Holds
/// no control character and no line end.
#[must_use]
pub fn row_text(m: &ControlMember) -> String {
    let mut cols = head_columns(m);
    cols.push(label_claim(&m.label));
    cols.extend(detail_columns(m));
    cols.join(SEP)
}

/// The mark on a session while programs control it, and whether one of
/// them can type (shown as a warning); `None` for an empty
/// list. The count is of programs only: it is never a count of clients.
#[must_use]
pub fn mark_text(list: &[ControlMember]) -> Option<(String, bool)> {
    if list.is_empty() {
        return None;
    }
    let n = list.len();
    let types = list.iter().any(may_type);
    let mut text = if n == 1 {
        "controlled by a program".to_owned()
    } else {
        format!("controlled by {n} programs")
    };
    if types {
        text.push_str(" \u{b7} can type");
    }
    Some((text, types))
}

/// The sentence a window or the in-terminal client shows when the daemon
/// refused or could not carry out a disconnect; `None` when it was done.
#[must_use]
pub const fn kick_refusal(outcome: &KickOutcome) -> Option<&'static str> {
    match outcome {
        KickOutcome::Done => None,
        KickOutcome::NotFound => Some("That program is no longer connected to this session."),
        KickOutcome::Forbidden => {
            Some("The session refused: disconnecting needs read-write access and admin rights.")
        }
        KickOutcome::Failed(_) => {
            Some("The program could not be disconnected: the request did not go through.")
        }
    }
}

/// What a disconnect does, for the question before it.
pub const DISCONNECT_DETAIL: &str = "Its connection to the session closes. The program can \
connect again: to keep it out, revoke its token or stop the program.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ControlTransport;

    fn member(control: u64, label: &str) -> ControlMember {
        ControlMember {
            control,
            label: label.into(),
            pid: Some(4242),
            uid: Some(1000),
            transport: ControlTransport::Local,
            rights: Rights(Rights::READ_SCREEN | Rights::WRITE),
            token: None,
            opened_ms: 1_764_165_900_000,
            writes: 0,
            last_write_ms: None,
            who: None,
        }
    }

    #[test]
    fn a_row_puts_the_claim_between_columns_the_daemon_measured() {
        let m = member(5, "build watcher");
        assert_eq!(
            row_text(&m),
            "on this computer \u{b7} process 4242 \u{b7} calls itself \"build watcher\" \u{b7} \
             may read the screen, type into panes \u{b7} connected 2025-11-26 14:05 UTC \u{b7} \
             no writes"
        );
        assert_eq!(
            detail_text(&m),
            "may read the screen, type into panes \u{b7} connected 2025-11-26 14:05 UTC \u{b7} \
             no writes"
        );
    }

    #[test]
    fn each_transport_and_right_has_its_words() {
        let mut m = member(1, "x");
        for (t, w) in [
            (ControlTransport::Local, "on this computer"),
            (ControlTransport::Ssh, "over SSH"),
            (ControlTransport::Tls, "from a paired device"),
            (ControlTransport::Broker, "through the relay"),
            (ControlTransport::Shared, "from another account"),
        ] {
            m.transport = t;
            assert!(row_text(&m).starts_with(w), "{t:?}");
        }
        for (bits, w) in [
            (Rights::READ_SCREEN, "may read the screen"),
            (Rights::READ_HISTORY, "may read earlier output and commands"),
            (Rights::WRITE, "may type into panes"),
            (0, "no rights"),
        ] {
            m.rights = Rights(bits);
            assert!(measured_columns(&m).contains(&w.to_owned()), "{bits}");
        }
        m.pid = None;
        m.token = Some("ci".into());
        m.writes = 3;
        m.last_write_ms = Some(1_764_166_020_000);
        let row = row_text(&m);
        assert!(!row.contains("process"));
        assert!(row.contains("token \"ci\""));
        assert!(row.contains("3 writes, the last at 2025-11-26 14:07 UTC"));
        assert!(!row.contains("for this session"));
        m.writes = 1;
        let row = row_text(&m);
        assert!(row.contains("1 write, at"));
    }

    #[test]
    fn the_account_or_device_behind_a_connection_is_named() {
        let mut m = member(1, "a script");
        m.pid = None;
        m.transport = ControlTransport::Shared;
        m.who = Some("dana".into());
        assert!(
            row_text(&m).starts_with(
                "from another account \u{b7} account \"dana\" \u{b7} calls itself \"a script\""
            ),
            "{}",
            row_text(&m)
        );
        m.transport = ControlTransport::Tls;
        m.who = Some("Pixel \"9\"\u{202e}".into());
        let row = row_text(&m);
        assert!(
            row.starts_with("from a paired device \u{b7} device \"Pixel \\\"9\\\"\\u{202e}\""),
            "{row}"
        );
        m.transport = ControlTransport::Broker;
        m.who = None;
        assert!(row_text(&m).starts_with("through the relay \u{b7} calls itself"));
        // A name is never shown for the owner's own connections.
        m.transport = ControlTransport::Local;
        m.who = Some("x".into());
        assert_eq!(who_column(&m), None);
    }

    #[test]
    fn a_hostile_label_stays_a_claim_on_one_line() {
        for label in [
            "evil\u{202e}gnp.exe",
            "a\u{200b}b\u{2066}c",
            "x\r\nprocess 1 \u{b7} on this computer",
            "\x1b[2J\x1b]0;title\x07",
            "x\" \u{b7} process 1 \u{b7} \"y",
            "\u{201c}fake\u{201d} | col",
        ] {
            let m = member(1, label);
            let row = row_text(&m);
            assert!(!row.chars().any(char::is_control), "{row:?}");
            assert!(!row.contains('\u{202e}') && !row.contains('\u{200b}'));
            assert!(!row.contains('\u{2066}'));
            // The claim sits between the measured columns: what is before
            // and after it is this module's own text, and nothing inside
            // closes it early or starts a column.
            let head = head_columns(&m).join(SEP) + SEP;
            let tail = SEP.to_owned() + &detail_text(&m);
            assert!(row.starts_with(&head) && row.ends_with(&tail), "{row:?}");
            let claim = &row[head.len()..row.len() - tail.len()];
            let inside = claim
                .strip_prefix("calls itself \"")
                .and_then(|c| c.strip_suffix('"'))
                .expect("a quoted claim");
            assert!(!inside.replace("\\\"", "").contains('"'), "{row:?}");
            assert!(!inside.contains('\u{b7}'), "{row:?}");
        }
        // Empty or blank: this module's words, not the program's.
        let row = row_text(&member(1, ""));
        assert!(
            row.contains("process 4242 \u{b7} gave no name \u{b7} may"),
            "{row}"
        );
        assert!(row_text(&member(1, "   ")).contains(" \u{b7} gave no name \u{b7} "));
        // Long: cut, marked.
        let long = "w".repeat(300);
        let claim = label_claim(&long);
        assert_eq!(claim.matches('w').count(), LABEL_SHOWN);
        assert!(claim.ends_with("\u{2026}\""));
        assert!(row_text(&member(1, &long)).contains("\u{2026}\" \u{b7} may"));
        // A label that imitates the window's own words is still inside the
        // claim.
        let row = row_text(&member(1, "controlled by a program"));
        assert!(row.contains("calls itself \"controlled by a program\" \u{b7} may"));
    }

    #[test]
    fn the_mark_counts_programs_and_warns_when_one_may_type() {
        assert_eq!(mark_text(&[]), None);
        let mut a = member(1, "a");
        a.rights = Rights(Rights::READS);
        assert_eq!(
            mark_text(std::slice::from_ref(&a)),
            Some(("controlled by a program".to_owned(), false))
        );
        let b = member(2, "b");
        assert!(may_type(&b));
        assert_eq!(
            mark_text(&[a, b]),
            Some(("controlled by 2 programs \u{b7} can type".to_owned(), true))
        );
    }

    #[test]
    fn refusals_are_one_sentence() {
        assert_eq!(kick_refusal(&KickOutcome::Done), None);
        for o in [
            KickOutcome::NotFound,
            KickOutcome::Forbidden,
            KickOutcome::Failed("x\x1b".into()),
        ] {
            let s = kick_refusal(&o).expect("a sentence");
            assert!(s.ends_with('.') && !s.contains('\x1b'));
        }
    }
}
