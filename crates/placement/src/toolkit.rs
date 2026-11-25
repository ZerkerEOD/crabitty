//! The adapter for a desktop that offers nothing: no socket, no request.
//!
//! The shell itself gives a window its size and makes it maximised or
//! full screen with the toolkit. This adapter only answers what cannot be
//! done, so that a window whose record names a workspace is counted as
//! not put back.

use crate::{
    Caps, Change, Desktop, Done, Expect, Facts, Handle, Part, PlaceError, Placement, Placer, Ticket,
};

/// The adapter that uses the toolkit alone.
#[derive(Debug)]
pub struct Toolkit {
    desktop: Desktop,
    next: u64,
}

impl Toolkit {
    /// The adapter for `desktop`.
    #[must_use]
    pub fn new(desktop: Desktop) -> Self {
        Self { desktop, next: 1 }
    }
}

fn failed_if(wanted: bool) -> Part {
    if wanted { Part::Failed } else { Part::NotAsked }
}

impl Placer for Toolkit {
    fn desktop(&self) -> Desktop {
        self.desktop.clone()
    }

    fn caps(&self) -> Caps {
        Caps::toolkit()
    }

    fn before_show(&mut self, w: &Expect, _want: &Placement) -> Result<Ticket, PlaceError> {
        Ok(Ticket {
            since: w.since,
            mapped: w.mapped,
            rule: None,
        })
    }

    /// Answers at once. A wanted workspace, a wanted floating state and a
    /// wanted position fail; the monitor and the size are the shell's
    /// own business with the toolkit.
    fn after_show(&mut self, _t: Ticket, want: &Placement) -> Result<Done, PlaceError> {
        let window = Handle(self.next);
        self.next += 1;
        Ok(Done {
            window,
            workspace: failed_if(want.workspace.is_some()),
            monitor: Part::NotAsked,
            floating: failed_if(want.floating == Some(true)),
            position: failed_if(want.position.is_some()),
            size: Part::NotAsked,
            facts: Facts::default(),
        })
    }

    fn poll(&mut self) -> Vec<Change> {
        Vec::new()
    }

    fn forget(&mut self, _w: Handle) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DesktopKind, Workspace};

    #[test]
    fn it_cannot_give_a_workspace_and_says_so() {
        let mut adapter = Toolkit::new(Desktop {
            kind: DesktopKind::Gnome,
            version: None,
            name: None,
            wayland: true,
            limit: None,
        });
        assert!(!adapter.caps().sets_before_show());
        assert_eq!(adapter.caps().workspace, crate::Cap::NONE);

        let nothing = Placement::default();
        let ticket = adapter.before_show(&Expect::now(), &nothing).unwrap();
        let done = adapter.after_show(ticket, &nothing).unwrap();
        assert!(done.complete());
        assert_eq!(done.facts, Facts::default());

        let want = Placement {
            workspace: Some(Workspace {
                name: "3".to_owned(),
                number: Some(3),
            }),
            monitor: Some("DP-1".to_owned()),
            floating: Some(true),
            position: Some((10, 20)),
            size: Some((640, 480)),
        };
        let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
        let second = adapter.after_show(ticket, &want).unwrap();
        assert!(!second.complete());
        assert_eq!(second.workspace, Part::Failed);
        assert_eq!(second.monitor, Part::NotAsked);
        assert_eq!(second.floating, Part::Failed);
        assert_eq!(second.position, Part::Failed);
        assert_ne!(second.window, done.window);
        assert!(adapter.poll().is_empty());
        adapter.forget(second.window);
    }
}
