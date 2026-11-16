//! OSC 52 policy (renderer spec section 9.7; owner spec 5.5 and 7).
//!
//! vt-core always runs with `write = Allow`, `read = Ask`; these pure
//! functions apply the user's live `clipboard.osc52_*` settings to each
//! request. Target mapping (our choice where xterm leaves it to the
//! configuration): `c` is the clipboard; `p` and `s` are the primary
//! selection; a request naming only `q` or cut buffers uses the clipboard.

use hermitty_config::model::{Osc52Read, Osc52Write};
use hermitty_vt_core::event::ClipboardTargets;

use crate::ClipboardKind;

/// Where an allowed OSC 52 write goes; empty when the policy denies it.
pub fn write_targets(policy: Osc52Write, targets: ClipboardTargets) -> Vec<ClipboardKind> {
    if policy == Osc52Write::Deny {
        return Vec::new();
    }
    let mut out = Vec::new();
    if targets.clipboard {
        out.push(ClipboardKind::Clipboard);
    }
    if targets.primary || targets.select {
        out.push(ClipboardKind::Primary);
    }
    if out.is_empty() {
        out.push(ClipboardKind::Clipboard);
    }
    out
}

/// What to do with an OSC 52 read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadAction {
    /// Answer "no" at once.
    Refuse,
    /// Read this clipboard and answer.
    Read(ClipboardKind),
    /// Ask the user first, then read this clipboard.
    Ask(ClipboardKind),
}

/// The decision for one OSC 52 read. `prompt_open`: a prompt is already
/// showing; further requests are refused while it is (one prompt at a
/// time, our choice).
pub fn read_action(policy: Osc52Read, targets: ClipboardTargets, prompt_open: bool) -> ReadAction {
    let kind = if !targets.clipboard && (targets.primary || targets.select) {
        ClipboardKind::Primary
    } else {
        ClipboardKind::Clipboard
    };
    match policy {
        Osc52Read::Deny => ReadAction::Refuse,
        Osc52Read::Allow => ReadAction::Read(kind),
        Osc52Read::Ask if prompt_open => ReadAction::Refuse,
        Osc52Read::Ask => ReadAction::Ask(kind),
    }
}

/// The text an OSC 52 write puts on a clipboard: the payload as UTF-8,
/// invalid sequences replaced.
pub fn write_text(data: &[u8]) -> String {
    String::from_utf8_lossy(data).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(c: bool, p: bool, s: bool) -> ClipboardTargets {
        ClipboardTargets {
            clipboard: c,
            primary: p,
            select: s,
            ..ClipboardTargets::default()
        }
    }

    #[test]
    fn writes() {
        use ClipboardKind::{Clipboard, Primary};
        assert_eq!(
            write_targets(Osc52Write::Allow, t(true, false, false)),
            [Clipboard]
        );
        assert_eq!(
            write_targets(Osc52Write::Allow, t(false, true, false)),
            [Primary]
        );
        assert_eq!(
            write_targets(Osc52Write::Allow, t(false, false, true)),
            [Primary]
        );
        assert_eq!(
            write_targets(Osc52Write::Allow, t(true, true, true)),
            [Clipboard, Primary]
        );
        assert_eq!(
            write_targets(Osc52Write::Allow, t(false, false, false)),
            [Clipboard]
        );
        assert!(write_targets(Osc52Write::Deny, t(true, true, true)).is_empty());
        assert_eq!(write_text(b"ok\xff"), "ok\u{fffd}");
    }

    #[test]
    fn reads() {
        use ClipboardKind::{Clipboard, Primary};
        assert_eq!(
            read_action(Osc52Read::Deny, t(true, false, false), false),
            ReadAction::Refuse
        );
        assert_eq!(
            read_action(Osc52Read::Allow, t(true, false, false), true),
            ReadAction::Read(Clipboard)
        );
        assert_eq!(
            read_action(Osc52Read::Ask, t(false, true, false), false),
            ReadAction::Ask(Primary)
        );
        assert_eq!(
            read_action(Osc52Read::Ask, t(true, false, false), true),
            ReadAction::Refuse
        );
    }
}
