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

use crabitty_session_proto::control::{ControlTransport, Rights, rights_words, shown_bytes};

use super::{ControlMember, KickOutcome};
use crate::shown_time::ShownZone;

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
/// name, when it connected, its writes, its panes. Times are shown in
/// `zone`.
#[must_use]
pub fn detail_columns(m: &ControlMember, zone: &ShownZone) -> Vec<String> {
    let mut v = vec![rights_text(m.rights)];
    if let Some(t) = &m.token {
        v.push(format!("token \"{}\"", quoted(t)));
    }
    let time = |ms| zone.text_ms_or_unknown(ms);
    v.push(format!("connected {}", time(m.opened_ms)));
    v.push(match (m.writes, m.last_write_ms) {
        (0, _) => "no writes".to_owned(),
        (1, Some(at)) => format!("1 write, at {}", time(at)),
        (n, Some(at)) => format!("{n} writes, the last at {}", time(at)),
        (1, None) => "1 write".to_owned(),
        (n, None) => format!("{n} writes"),
    });
    v
}

/// Every column the daemon measured, in order (head, then detail).
#[must_use]
pub fn measured_columns(m: &ControlMember, zone: &ShownZone) -> Vec<String> {
    let mut v = head_columns(m);
    v.extend(detail_columns(m, zone));
    v
}

/// [`detail_columns`] as one line.
#[must_use]
pub fn detail_text(m: &ControlMember, zone: &ShownZone) -> String {
    detail_columns(m, zone).join(SEP)
}

/// One line for `m`: the connection's columns, the claim, the rest. Holds
/// no control character and no line end.
#[must_use]
pub fn row_text(m: &ControlMember, zone: &ShownZone) -> String {
    let mut cols = head_columns(m);
    cols.push(label_claim(&m.label));
    cols.extend(detail_columns(m, zone));
    cols.join(SEP)
}

/// The mark on a session while programs are attached, and whether one of
/// them can type (shown as a warning); `None` for an empty list. The
/// count is of programs only: it is never a count of clients.
#[must_use]
pub fn mark_text(list: &[ControlMember]) -> Option<(String, bool)> {
    if list.is_empty() {
        return None;
    }
    let types = list.iter().any(may_type);
    Some((mark_words(list.len(), types), types))
}

/// The mark's words for `n` programs: "read by a program" while none of
/// them can type (a program that only reads is not in control), and
/// "controlled by a program · can type" when one can.
#[must_use]
pub fn mark_words(n: usize, can_type: bool) -> String {
    let verb = if can_type { "controlled by" } else { "read by" };
    let mut text = if n == 1 {
        format!("{verb} a program")
    } else {
        format!("{verb} {n} programs")
    };
    if can_type {
        text.push_str(" \u{b7} can type");
    }
    text
}

/// Why a disconnect could not be asked, as the link says it
/// ([`KickOutcome::Failed`]): the connection to the session was lost.
pub const KICK_LOST: &str = "the connection was lost";
/// The link closed while the disconnect waited.
pub const KICK_CLOSED: &str = "the session link closed";
/// The link is reconnecting.
pub const KICK_RECONNECTING: &str = "the connection is being restored";
/// Too many disconnects wait for their answer.
pub const KICK_TOO_MANY: &str = "too many requests at once";
/// The daemon did not grant the control calls.
pub const KICK_NO_CONTROL: &str = "the daemon did not negotiate the control calls";

/// What a client knows of itself when a disconnect is refused: whether it
/// is attached read-only, and whether its connection has the admin role
/// (a link that cannot know says it has).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KickStanding {
    /// Attached read-only.
    pub read_only: bool,
    /// The connection has the admin role.
    pub admin: bool,
}

/// Where a refusal is shown, which decides its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KickShown {
    /// A window's banner: the full sentence.
    Window,
    /// The in-terminal client's status line: at most
    /// [`KICK_LINE_MAX`] characters.
    Line,
}

/// Most characters of a refusal on the in-terminal status line.
pub const KICK_LINE_MAX: usize = 80;

/// Most characters of the daemon's own reason kept in a window's sentence.
const KICK_REASON_MAX: usize = 200;

/// The sentence a window or the in-terminal client shows when the daemon
/// refused or could not carry out a disconnect; `None` when it was done.
/// `me` names the refusal when the client knows why (read-only, or not an
/// admin); a reason of the link or the daemon is said, cleaned and cut.
#[must_use]
pub fn kick_refusal(outcome: &KickOutcome, me: KickStanding, shown: KickShown) -> Option<String> {
    let window = shown == KickShown::Window;
    let pick = |full: &str, short: &str| Some(if window { full } else { short }.to_owned());
    match outcome {
        KickOutcome::Done => None,
        KickOutcome::NotFound => pick(
            "That program is no longer connected to this session.",
            "That program is no longer connected to this session.",
        ),
        KickOutcome::Forbidden if me.read_only => pick(
            "This window is attached read-only, and disconnecting a program needs read-write \
             access.",
            "Read-only: disconnecting a program needs read-write access.",
        ),
        KickOutcome::Forbidden if !me.admin => pick(
            "Only a device with the admin role may disconnect a program, and this device does \
             not have it.",
            "Only an admin device may disconnect a program.",
        ),
        KickOutcome::Forbidden => pick(
            "The session refused: disconnecting a program needs read-write access and the admin \
             role.",
            "The session refused: disconnecting needs read-write access and admin rights.",
        ),
        KickOutcome::Failed(why) => match why.as_str() {
            KICK_LOST => pick(
                "The program could not be disconnected: the connection to the session was lost.",
                "Not disconnected: the connection to the session was lost.",
            ),
            KICK_CLOSED => pick(
                "The program could not be disconnected: the connection to the session closed.",
                "Not disconnected: the connection to the session closed.",
            ),
            KICK_RECONNECTING => pick(
                "The program could not be disconnected while the window reconnects to the \
                 session. Try again once it is connected.",
                "Not disconnected: reconnecting to the session. Try again soon.",
            ),
            KICK_TOO_MANY => pick(
                "The program could not be disconnected: too many disconnects are still waiting \
                 for an answer. Try again in a moment.",
                "Not disconnected: too many requests at once. Try again soon.",
            ),
            KICK_NO_CONTROL => pick(
                "The program could not be disconnected: the session daemon is too \
                 old for this.",
                "Not disconnected: the session daemon is too old.",
            ),
            other => {
                let reason: String = other
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                let reason = reason.trim().trim_end_matches('.').trim_end();
                if reason.is_empty() {
                    return pick(
                        "The program could not be disconnected: the request did not go through.",
                        "Not disconnected: the request did not go through.",
                    );
                }
                let (head, max) = if window {
                    ("The program could not be disconnected: ", KICK_REASON_MAX)
                } else {
                    (
                        "Not disconnected: ",
                        KICK_LINE_MAX - "Not disconnected: .".len(),
                    )
                };
                let mut cut: String = reason.chars().take(max).collect();
                if reason.chars().count() > max {
                    cut.pop();
                    cut.push('\u{2026}');
                }
                Some(format!("{head}{cut}."))
            }
        },
    }
}

/// What a disconnect does, for the question before it.
pub const DISCONNECT_DETAIL: &str = "Its connection to the session closes. The program can \
connect again: to keep it out, revoke its token or stop the program.";

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows in UTC, named: a zone that was not read.
    const UTC: ShownZone = ShownZone::unread();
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
            row_text(&m, &UTC),
            "on this computer \u{b7} process 4242 \u{b7} calls itself \"build watcher\" \u{b7} \
             may read the screen, type into panes \u{b7} connected 2025-11-26 14:05 UTC \u{b7} \
             no writes"
        );
        assert_eq!(
            detail_text(&m, &UTC),
            "may read the screen, type into panes \u{b7} connected 2025-11-26 14:05 UTC \u{b7} \
             no writes"
        );
        // In the machine's own zone: local time, no zone name.
        let local = ShownZone::of(crate::shown_time::Zone::fixed(3600));
        assert_eq!(
            detail_text(&m, &local),
            "may read the screen, type into panes \u{b7} connected 2025-11-26 15:05 \u{b7} \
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
            assert!(row_text(&m, &UTC).starts_with(w), "{t:?}");
        }
        for (bits, w) in [
            (Rights::READ_SCREEN, "may read the screen"),
            (Rights::READ_HISTORY, "may read earlier output and commands"),
            (Rights::WRITE, "may type into panes"),
            (0, "no rights"),
        ] {
            m.rights = Rights(bits);
            assert!(measured_columns(&m, &UTC).contains(&w.to_owned()), "{bits}");
        }
        m.pid = None;
        m.token = Some("ci".into());
        m.writes = 3;
        m.last_write_ms = Some(1_764_166_020_000);
        let row = row_text(&m, &UTC);
        assert!(!row.contains("process"));
        assert!(row.contains("token \"ci\""));
        assert!(row.contains("3 writes, the last at 2025-11-26 14:07 UTC"));
        assert!(!row.contains("for this session"));
        m.writes = 1;
        let row = row_text(&m, &UTC);
        assert!(row.contains("1 write, at"));
    }

    #[test]
    fn the_account_or_device_behind_a_connection_is_named() {
        let mut m = member(1, "a script");
        m.pid = None;
        m.transport = ControlTransport::Shared;
        m.who = Some("dana".into());
        assert!(
            row_text(&m, &UTC).starts_with(
                "from another account \u{b7} account \"dana\" \u{b7} calls itself \"a script\""
            ),
            "{}",
            row_text(&m, &UTC)
        );
        m.transport = ControlTransport::Tls;
        m.who = Some("Pixel \"9\"\u{202e}".into());
        let row = row_text(&m, &UTC);
        assert!(
            row.starts_with("from a paired device \u{b7} device \"Pixel \\\"9\\\"\\u{202e}\""),
            "{row}"
        );
        m.transport = ControlTransport::Broker;
        m.who = None;
        assert!(row_text(&m, &UTC).starts_with("through the relay \u{b7} calls itself"));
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
            let row = row_text(&m, &UTC);
            assert!(!row.chars().any(char::is_control), "{row:?}");
            assert!(!row.contains('\u{202e}') && !row.contains('\u{200b}'));
            assert!(!row.contains('\u{2066}'));
            // The claim sits between the measured columns: what is before
            // and after it is this module's own text, and nothing inside
            // closes it early or starts a column.
            let head = head_columns(&m).join(SEP) + SEP;
            let tail = SEP.to_owned() + &detail_text(&m, &UTC);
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
        let row = row_text(&member(1, ""), &UTC);
        assert!(
            row.contains("process 4242 \u{b7} gave no name \u{b7} may"),
            "{row}"
        );
        assert!(row_text(&member(1, "   "), &UTC).contains(" \u{b7} gave no name \u{b7} "));
        // Long: cut, marked.
        let long = "w".repeat(300);
        let claim = label_claim(&long);
        assert_eq!(claim.matches('w').count(), LABEL_SHOWN);
        assert!(claim.ends_with("\u{2026}\""));
        assert!(row_text(&member(1, &long), &UTC).contains("\u{2026}\" \u{b7} may"));
        // A label that imitates the window's own words is still inside the
        // claim.
        let row = row_text(&member(1, "controlled by a program"), &UTC);
        assert!(row.contains("calls itself \"controlled by a program\" \u{b7} may"));
    }

    #[test]
    fn the_mark_counts_programs_and_warns_when_one_may_type() {
        // Broken, a program that only reads would be named as controlling
        // the session, or one that can type would not be warned of.
        assert_eq!(mark_text(&[]), None);
        let mut a = member(1, "a");
        a.rights = Rights(Rights::READS);
        assert_eq!(
            mark_text(std::slice::from_ref(&a)),
            Some(("read by a program".to_owned(), false))
        );
        assert_eq!(mark_words(3, false), "read by 3 programs");
        assert_eq!(
            mark_words(1, true),
            "controlled by a program \u{b7} can type"
        );
        let b = member(2, "b");
        assert!(may_type(&b));
        assert_eq!(
            mark_text(&[a, b]),
            Some(("controlled by 2 programs \u{b7} can type".to_owned(), true))
        );
    }

    const ME: KickStanding = KickStanding {
        read_only: false,
        admin: true,
    };

    /// Every refusal in both lengths: one sentence each, the short one
    /// within the status line's 80 columns, the window's the full one.
    #[test]
    fn refusals_are_one_sentence_in_both_lengths() {
        for shown in [KickShown::Window, KickShown::Line] {
            assert_eq!(kick_refusal(&KickOutcome::Done, ME, shown), None);
        }
        let causes = [
            (KickOutcome::NotFound, ME),
            (
                KickOutcome::Forbidden,
                KickStanding {
                    read_only: true,
                    admin: true,
                },
            ),
            (
                KickOutcome::Forbidden,
                KickStanding {
                    read_only: false,
                    admin: false,
                },
            ),
            (KickOutcome::Forbidden, ME),
            (KickOutcome::Failed(KICK_LOST.into()), ME),
            (KickOutcome::Failed(KICK_CLOSED.into()), ME),
            (KickOutcome::Failed(KICK_RECONNECTING.into()), ME),
            (KickOutcome::Failed(KICK_TOO_MANY.into()), ME),
            (KickOutcome::Failed(KICK_NO_CONTROL.into()), ME),
            (KickOutcome::Failed("no such pane\x1b[2J".into()), ME),
            (KickOutcome::Failed("x".repeat(500)), ME),
            (KickOutcome::Failed(" . ".into()), ME),
        ];
        for (o, me) in &causes {
            let full = kick_refusal(o, *me, KickShown::Window).expect("a sentence");
            let short = kick_refusal(o, *me, KickShown::Line).expect("a sentence");
            for s in [&full, &short] {
                assert!(s.ends_with('.') && !s.ends_with(".."), "{s:?}");
                assert!(!s.chars().any(char::is_control), "{s:?}");
                assert!(!s.contains("  "), "{s:?}");
            }
            assert!(short.chars().count() <= KICK_LINE_MAX, "{short:?}");
            assert!(full.chars().count() >= short.chars().count(), "{o:?}");
        }
    }

    /// The sentence says the cause where the client knows it.
    #[test]
    fn refusals_name_the_cause() {
        let w = |o: KickOutcome, me| kick_refusal(&o, me, KickShown::Window).unwrap();
        let l = |o: KickOutcome, me| kick_refusal(&o, me, KickShown::Line).unwrap();
        let read_only = KickStanding {
            read_only: true,
            admin: false,
        };
        let device = KickStanding {
            read_only: false,
            admin: false,
        };
        assert_eq!(
            w(KickOutcome::Forbidden, read_only),
            "This window is attached read-only, and disconnecting a program needs read-write access."
        );
        assert_eq!(
            l(KickOutcome::Forbidden, read_only),
            "Read-only: disconnecting a program needs read-write access."
        );
        assert_eq!(
            w(KickOutcome::Forbidden, device),
            "Only a device with the admin role may disconnect a program, and this device does not \
             have it."
        );
        assert_eq!(
            l(KickOutcome::Forbidden, device),
            "Only an admin device may disconnect a program."
        );
        assert_eq!(
            w(KickOutcome::Forbidden, ME),
            "The session refused: disconnecting a program needs read-write access and the admin role."
        );
        assert_eq!(
            l(KickOutcome::Forbidden, ME),
            "The session refused: disconnecting needs read-write access and admin rights."
        );
        assert_eq!(
            w(KickOutcome::Failed(KICK_LOST.into()), ME),
            "The program could not be disconnected: the connection to the session was lost."
        );
        assert_eq!(
            l(KickOutcome::Failed(KICK_RECONNECTING.into()), ME),
            "Not disconnected: reconnecting to the session. Try again soon."
        );
        assert_eq!(
            w(KickOutcome::Failed(KICK_TOO_MANY.into()), ME),
            "The program could not be disconnected: too many disconnects are still waiting for an \
             answer. Try again in a moment."
        );
        assert_eq!(
            l(KickOutcome::Failed(KICK_NO_CONTROL.into()), ME),
            "Not disconnected: the session daemon is too old."
        );
        // The daemon's own reason, cleaned and cut.
        assert_eq!(
            w(KickOutcome::Failed("no such pane\x1b[2J.".into()), ME),
            "The program could not be disconnected: no such pane [2J."
        );
        let long = l(KickOutcome::Failed("y".repeat(300)), ME);
        assert_eq!(long.chars().count(), KICK_LINE_MAX);
        assert!(long.ends_with("\u{2026}."), "{long:?}");
        assert_eq!(
            w(KickOutcome::Failed(String::new()), ME),
            "The program could not be disconnected: the request did not go through."
        );
    }
}
