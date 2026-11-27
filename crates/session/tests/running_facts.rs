//! Whether a program runs in a pane, as a window attached to the session
//! learns it: the real daemon process in a private root, a real shell
//! without integration on a real pseudoterminal, and a client attached
//! through the session client library. A window decides with this fact
//! whether closing it asks, so it must follow a program that starts and
//! ends without any change to the layout.
//!
//! Linux only (the daemon guard of the harness).
#![cfg(target_os = "linux")]

#[macro_use]
mod support;

use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::Role;
use support::Root;
use support::linked::Linked;

/// What the client's last layout says of `p`.
fn running(c: &Linked, p: PaneId) -> Option<bool> {
    c.view()
        .facts
        .iter()
        .find(|(_, f)| f.pane == p)
        .and_then(|(_, f)| f.program_running)
}

#[test]
fn a_program_that_prints_nothing_is_seen_to_start_and_to_end() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let made = root.ctl(&["new", "-s", "work", "-d"]);
    assert_eq!(made.code, 0, "{made}");
    let mut c = root.link("work", Role::ReadWrite, 100, 30);
    let p = c.wire_panes()[0];
    // The shell's prompt: nothing runs.
    c.wait("the idle shell", |c| running(c, p) == Some(false));
    // A program that prints nothing: only the echo of its command line
    // comes before it, and nothing changes in the layout.
    c.type_into(p, b"sleep 3\r");
    c.wait("the running program", |c| running(c, p) == Some(true));
    let doc = c.doc();
    let facts = doc.panes.iter().find(|f| f.pane == p).expect("the pane");
    assert_eq!(facts.command_since_ms, None, "no integration tells it");
    // It ends; the shell prints its prompt again.
    c.wait("the program's end", |c| running(c, p) == Some(false));
}
