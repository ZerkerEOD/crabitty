//! Entries under a running command in a window (session-control spec
//! 2.3): a shell that signs its marks with the pane's secret, a program in
//! one of its commands (the shell of a host reached with a typed `ssh`)
//! that writes marks of its own.

mod support;

use crabitty_core::events::{CommandEvent, CommandRecord, EndState};
use crabitty_core::plugins::{CaptureEvent, CommandStart};
use support::{Harness, config};

const KEY: &str = "0123456789abcdef0123456789abcdef";

fn signed(k: &str) -> Vec<u8> {
    format!("\x1b]133;{k};k={KEY}\x07").into_bytes()
}

fn osc(k: &str) -> Vec<u8> {
    format!("\x1b]133;{k}\x07").into_bytes()
}

/// A window whose pane's shell signs with [`KEY`] when `keyed`.
fn window(keyed: bool) -> Harness {
    let h = Harness::with_config(60, 8, config());
    h.window.command_log().attach();
    if keyed {
        let (id, _) = h.window.layout().panes[0];
        h.window
            .pane_by_id(id)
            .expect("the pane")
            .lock()
            .set_mark_key(Some(KEY.as_bytes()));
    }
    h
}

fn captured(h: &Harness) -> (Vec<CommandStart>, Vec<CommandRecord>) {
    let mut b = Vec::new();
    let mut e = Vec::new();
    for x in h.window.command_log().drain_capture().events {
        match x {
            CaptureEvent::Begin(s) => b.push(*s),
            CaptureEvent::End(r) => e.push(*r),
            _ => {}
        }
    }
    (b, e)
}

/// `ssh host` typed at a prompt of the shell; the host's shell marks one
/// command by itself.
fn ssh_until_the_remote_command_ends(h: &mut Harness) {
    let mut s = signed("A");
    s.extend_from_slice(b"$ ");
    s.extend_from_slice(&signed("B"));
    s.extend_from_slice(b"ssh host\r\n");
    s.extend_from_slice(&signed("C"));
    s.extend_from_slice(b"banner\r\n");
    h.output(&s);
    let mut s = osc("A");
    s.extend_from_slice(b"h$ ");
    s.extend_from_slice(&osc("B"));
    s.extend_from_slice(b"ls\r\n");
    s.extend_from_slice(&osc("C"));
    s.extend_from_slice(b"a b\r\n");
    s.extend_from_slice(&osc("D;0"));
    s.extend_from_slice(&osc("A"));
    s.extend_from_slice(b"h$ ");
    h.output(&s);
}

/// Broken, this shows the fault: the host's own prompt ending the local
/// `ssh` record as superseded and what follows recorded as local, or the
/// entry not named as under it, or the command losing its real end.
#[test]
fn a_remote_shells_marks_are_entries_under_the_ssh_command() {
    let mut h = window(true);
    ssh_until_the_remote_command_ends(&mut h);
    let (b, e) = captured(&h);
    assert_eq!(b.len(), 2, "{b:?}");
    assert_eq!(b[0].command_line.as_deref(), Some("ssh host"));
    assert_eq!(b[0].facts.parent, None);
    assert_eq!(b[1].command_line.as_deref(), Some("ls"));
    assert_eq!(b[1].facts.parent, Some(b[0].facts.cmd), "under `ssh host`");
    assert!(b[1].facts.cmd > b[0].facts.cmd);
    assert_eq!(e.len(), 1, "only the entry ended: {e:?}");
    assert_eq!(e[0].facts.capture, b[1].facts.capture);
    assert_eq!(e[0].outcome.state, EndState::Finished);
    assert_eq!(e[0].exit_code, Some(0));
    // The host's shell ends, then the local command with its own status.
    let mut s = b"exit\r\nclosed\r\n".to_vec();
    s.extend_from_slice(&signed("D;7"));
    s.extend_from_slice(&signed("A"));
    s.extend_from_slice(b"$ ");
    h.output(&s);
    let (b2, e2) = captured(&h);
    assert!(b2.is_empty(), "{b2:?}");
    assert_eq!(e2.len(), 1, "{e2:?}");
    assert_eq!(e2[0].facts.capture, b[0].facts.capture);
    assert_eq!(e2[0].outcome.state, EndState::Finished);
    assert_eq!(e2[0].exit_code, Some(7), "the real end and status");
    // Both reached the 1.0 log as finished commands.
    let finished: Vec<Option<String>> = h
        .window
        .command_log()
        .drain()
        .into_iter()
        .filter_map(|x| match x {
            CommandEvent::Finished(r) => Some(r.command),
            _ => None,
        })
        .collect();
    assert_eq!(
        finished,
        [Some("ls".to_owned()), Some("ssh host".to_owned())]
    );
}

/// Broken, this shows an entry left running (or the command's record
/// before its entry's) when the shell's own mark ends the command, or
/// when the pane's program ends.
#[test]
fn an_entry_still_running_ends_before_its_command() {
    let mut h = window(true);
    ssh_until_the_remote_command_ends(&mut h);
    let mut s = b"sleep 9\r\n".to_vec();
    s.extend_from_slice(&osc("B"));
    s.extend_from_slice(&osc("C"));
    h.output(&s);
    let (b, _) = captured(&h);
    assert_eq!(b.len(), 3);
    // The connection drops: the shell's next prompt.
    let mut s = b"broken pipe\r\n".to_vec();
    s.extend_from_slice(&signed("D;255"));
    h.output(&s);
    let (_, e) = captured(&h);
    assert_eq!(e.len(), 2, "{e:?}");
    assert_eq!(e[0].facts.capture, b[2].facts.capture);
    assert_eq!(e[0].outcome.state, EndState::Superseded, "lost its end");
    assert_eq!(e[1].facts.capture, b[0].facts.capture);
    assert_eq!(e[1].exit_code, Some(255));
    // The same with the pane's program ending.
    let mut h = window(true);
    ssh_until_the_remote_command_ends(&mut h);
    let mut s = osc("B");
    s.extend_from_slice(&osc("C"));
    h.output(&s);
    let _ = captured(&h);
    h.input.post(crabitty_core::PaneEvent::Exited(None));
    h.wake();
    let (_, e) = captured(&h);
    assert_eq!(e.len(), 2, "{e:?}");
    assert!(e[0].facts.parent.is_some(), "the entry first");
    assert!(e[1].facts.parent.is_none());
    assert!(e.iter().all(|r| r.outcome.state == EndState::PaneExited));
}

/// Broken, this shows a program that does not know the secret ending the
/// shell's command with a mark that names some other key.
#[test]
fn a_mark_with_a_guessed_key_cannot_end_the_command() {
    let mut h = window(true);
    let mut s = signed("C");
    s.extend_from_slice(&format!("\x1b]133;D;0;k={}\x07", "f".repeat(32)).into_bytes());
    s.extend_from_slice(&osc("A"));
    h.output(&s);
    let (b, e) = captured(&h);
    assert_eq!(b.len(), 1);
    assert!(e.is_empty(), "still running: {e:?}");
    h.output(&signed("D;1"));
    let (_, e) = captured(&h);
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].exit_code, Some(1));
}

/// Broken, this shows a pane whose shell does not sign changed by the
/// rule: the same stream must give what it gave before (the host's prompt
/// ends `ssh host` as superseded, its command is one of the pane's own).
#[test]
fn a_pane_without_the_secret_follows_every_mark_as_before() {
    let mut h = window(false);
    ssh_until_the_remote_command_ends(&mut h);
    let (b, e) = captured(&h);
    assert_eq!(b.len(), 2, "{b:?}");
    assert!(b.iter().all(|x| x.facts.parent.is_none()));
    assert_eq!(e.len(), 2, "{e:?}");
    assert_eq!(e[0].command.as_deref(), Some("ssh host"));
    assert_eq!(e[0].outcome.state, EndState::Superseded);
    assert_eq!(e[1].command.as_deref(), Some("ls"));
    assert_eq!(e[1].outcome.state, EndState::Finished);
}

/// Broken, this shows more than twenty entries a second each followed,
/// or the command itself held back by a flood of its entries.
#[test]
fn a_flood_of_entries_is_not_followed() {
    let mut h = window(true);
    let mut s = signed("C");
    for i in 0..25 {
        s.extend_from_slice(&osc("A"));
        s.extend_from_slice(&osc("C"));
        s.extend_from_slice(format!("{i}\r\n").as_bytes());
        s.extend_from_slice(&osc("D;0"));
    }
    s.extend_from_slice(&signed("D;0"));
    h.output(&s);
    let (b, e) = captured(&h);
    assert_eq!(b.len(), 1 + 20, "the command and twenty entries");
    assert_eq!(e.len(), 1 + 20);
    let last = e.last().expect("the command's end");
    assert_eq!(last.facts.capture, b[0].facts.capture);
    assert_eq!(last.outcome.state, EndState::Finished);
}
