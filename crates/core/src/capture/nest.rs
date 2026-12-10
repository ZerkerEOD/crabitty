//! Entries under a running command: the one rule the window, the session
//! daemon and the output capture apply to every prompt mark of a pane
//! (session-control spec 2.3).
//!
//! The shell the terminal starts signs its marks with the pane's secret
//! (the integration scripts add `k=<secret>`; vt-core reports the mark as
//! signed). While a command its shell signed runs, a mark without the
//! secret is not the shell's: a program in that command wrote it (the
//! shell of a host reached with a typed `ssh`, a shell started by hand).
//! Such marks never end or supersede the command: they open and close
//! entries under it. A pane whose shell never signed follows every mark as
//! before; a pane connected with ssh by the terminal itself (a
//! connection's fact) has no local shell and never gets here
//! ([`MarkNest::route`] is not asked for it).

use std::time::Instant;

use super::{MarkFlood, PromptKind};

/// Where one prompt mark of a pane goes ([`MarkNest::route`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkRoute {
    /// The pane's own mark: followed as every mark was before.
    Own,
    /// A mark without the secret while a command the shell signed runs:
    /// it opens or closes an entry under that command.
    Inner,
    /// An entry's start past [`super::MAX_MARKS_PER_SECOND`] in a second,
    /// or a mark of an entry while such a flood lasts: not followed (an
    /// entry open when the flood began ends at its start; what follows is
    /// kept between entries).
    Flooded,
    /// A mark without the secret in a pane whose shell signs, while no
    /// command it signed runs: not the shell's, and nothing runs that it
    /// could belong to (a shell or a prompt theme that also writes marks of
    /// its own beside the signed ones, as fish 4 does). Also an output
    /// start without the secret that no prompt start or command line start
    /// of an entry came before (such a second mark right after the
    /// command's own). Not followed.
    Skip,
}

/// The state [`MarkNest::route`] keeps for one pane. Each of the window,
/// the session daemon and the capture keeps one per pane and feeds it the
/// same marks, so they agree.
#[derive(Clone, Debug, Default)]
pub struct MarkNest {
    /// The pane's shell sent a signed mark.
    signs: bool,
    /// A command started by a signed output start runs.
    outer: bool,
    /// A prompt start or a command line start of an entry came under that
    /// command since its last entry started: the next output start without
    /// the secret starts an entry.
    ready: bool,
    /// The rule against a flood of entries.
    flood: MarkFlood,
}

impl MarkNest {
    /// Where a mark of `kind` goes, `signed` when it carried the pane's
    /// secret, at `now`. A signed mark is always the pane's own: an output
    /// start starts the command entries go under, a prompt start or a
    /// command end ends it.
    pub fn route(&mut self, kind: PromptKind, signed: bool, now: Instant) -> MarkRoute {
        if signed {
            self.signs = true;
            match kind {
                PromptKind::OutputStart => self.outer = true,
                PromptKind::PromptStart | PromptKind::CommandEnd => self.outer = false,
                PromptKind::CommandStart => {}
            }
            self.ready = false;
            return MarkRoute::Own;
        }
        if !self.signs {
            return MarkRoute::Own;
        }
        if !self.outer {
            return MarkRoute::Skip;
        }
        if kind == PromptKind::OutputStart {
            // An entry has a prompt of its own: an output start straight
            // after the command's own (a second set of marks the shell
            // writes beside the signed ones) starts nothing.
            if !std::mem::take(&mut self.ready) {
                return MarkRoute::Skip;
            }
            return if self.flood.start(now) {
                MarkRoute::Inner
            } else {
                MarkRoute::Flooded
            };
        }
        if self.flood.flooding(now) {
            return MarkRoute::Flooded;
        }
        if matches!(kind, PromptKind::PromptStart | PromptKind::CommandStart) {
            self.ready = true;
        }
        MarkRoute::Inner
    }

    /// Whether the pane's shell signed a mark.
    pub fn signs(&self) -> bool {
        self.signs
    }

    /// Whether a command the shell signed runs (entries go under it).
    pub fn outer(&self) -> bool {
        self.outer
    }

    /// Entry starts not followed in a flood that is over at `now`, once.
    pub fn take_flood(&mut self, now: Instant) -> Option<u64> {
        self.flood.take_ended(now)
    }

    /// When the flood that lasts ends, while an entry was not followed.
    pub fn flood_ends(&self) -> Option<Instant> {
        self.flood.ends()
    }

    /// The program of the pane ended: nothing runs any more.
    pub fn exited(&mut self) {
        self.outer = false;
        self.ready = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use PromptKind::{CommandEnd as D, CommandStart as B, OutputStart as C, PromptStart as A};

    #[test]
    fn a_pane_whose_shell_never_signed_follows_every_mark() {
        // Broken, this shows a pane without the new scripts (or a shell
        // started by hand) losing marks or nesting them: its records would
        // change.
        let mut n = MarkNest::default();
        let now = Instant::now();
        for k in [A, B, C, A, C, D, D, A] {
            assert_eq!(n.route(k, false, now), MarkRoute::Own);
        }
        assert!(!n.signs() && !n.outer());
    }

    #[test]
    fn unsigned_marks_inside_a_signed_command_are_entries_under_it() {
        // Broken, this shows a remote shell's own marks ending the local
        // `ssh` command (the fault), or the signed end not ending it.
        let mut n = MarkNest::default();
        let now = Instant::now();
        assert_eq!(n.route(A, true, now), MarkRoute::Own);
        assert_eq!(n.route(B, true, now), MarkRoute::Own);
        assert_eq!(n.route(C, true, now), MarkRoute::Own);
        assert!(n.outer());
        for k in [A, B, C, D, A, B, C, D, A] {
            assert_eq!(n.route(k, false, now), MarkRoute::Inner, "{k:?}");
        }
        assert!(n.outer(), "no unsigned mark ends it");
        assert_eq!(n.route(D, true, now), MarkRoute::Own);
        assert!(!n.outer());
        // An unsigned start right after the signed one (marks the shell
        // writes beside its signed ones) is no entry; an entry needs a
        // prompt of its own.
        n.route(C, true, now);
        assert_eq!(n.route(C, false, now), MarkRoute::Skip);
        assert_eq!(n.route(D, false, now), MarkRoute::Inner, "ends no entry");
        assert_eq!(n.route(B, false, now), MarkRoute::Inner);
        assert_eq!(n.route(C, false, now), MarkRoute::Inner);
        assert_eq!(n.route(C, false, now), MarkRoute::Skip, "used once");
        n.route(D, true, now);
        // Between commands an unsigned mark is not the shell's.
        assert_eq!(n.route(A, false, now), MarkRoute::Skip);
        assert_eq!(n.route(C, false, now), MarkRoute::Skip);
        assert!(!n.outer(), "an unsigned start starts nothing");
        // A signed prompt start ends a command whose end was lost.
        n.route(C, true, now);
        assert_eq!(n.route(A, true, now), MarkRoute::Own);
        assert!(!n.outer());
        n.route(C, true, now);
        n.exited();
        assert!(!n.outer());
    }

    #[test]
    fn more_than_twenty_entries_a_second_are_not_followed() {
        // Broken, this shows a host flooding entry starts being followed
        // without limit, or a flood never ending.
        let mut n = MarkNest::default();
        let t0 = Instant::now();
        n.route(C, true, t0);
        for i in 0..super::super::MAX_MARKS_PER_SECOND {
            assert_eq!(n.route(A, false, t0), MarkRoute::Inner, "{i}");
            assert_eq!(n.route(C, false, t0), MarkRoute::Inner, "{i}");
            assert_eq!(n.route(D, false, t0), MarkRoute::Inner);
        }
        assert_eq!(n.route(A, false, t0), MarkRoute::Inner);
        assert_eq!(n.route(C, false, t0), MarkRoute::Flooded);
        assert_eq!(n.route(D, false, t0), MarkRoute::Flooded);
        assert_eq!(n.route(A, false, t0), MarkRoute::Flooded);
        assert!(n.flood_ends().is_some());
        assert_eq!(n.take_flood(t0), None, "told when it is over");
        let later = t0 + Duration::from_secs(1);
        assert_eq!(n.take_flood(later), Some(1));
        assert_eq!(n.take_flood(later), None);
        assert_eq!(n.route(B, false, later), MarkRoute::Inner);
        assert_eq!(n.route(C, false, later), MarkRoute::Inner);
        // Signed marks are never held back by the flood.
        let mut n = MarkNest::default();
        n.route(C, true, t0);
        for _ in 0..=super::super::MAX_MARKS_PER_SECOND {
            n.route(A, false, t0);
            n.route(C, false, t0);
        }
        assert_eq!(n.route(D, true, t0), MarkRoute::Own);
    }
}
