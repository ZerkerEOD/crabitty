//! Control-mode fixtures.
//!
//! HAND-WRITTEN from the tmux manual page (CONTROL MODE section and the
//! FORMATS variable names), NOT recorded from a real tmux: tmux is not
//! installed on the development machine or the CI host
//! (docs/specs/remote-sessions.md 23.5 item 7). Times, command numbers,
//! ids and layout checksums are invented; the checksums are not real tmux
//! checksums (this crate does not verify them). Replace or extend with
//! recordings once the CI tmux matrix exists.

#![allow(dead_code)]

/// Attach, the startup reply, a version query, a window listing, a split.
pub const ATTACH: &[u8] = b"%begin 1700000000 263 0\n\
%end 1700000000 263 0\n\
%session-changed $0 main\n\
%begin 1700000001 264 1\n\
3.4\n\
%end 1700000001 264 1\n\
%begin 1700000001 265 1\n\
$0 @1 0 1 0 b25d,80x24,0,0{40x24,0,0,1,39x24,41,0,2} editor\n\
$0 @2 1 0 0 a1f0,80x24,0,0,3 my shell\n\
%end 1700000001 265 1\n\
%output %1 hello\\015\\012\n\
%window-pane-changed @1 %2\n\
%layout-change @1 c0de,80x24,0,0[80x12,0,0,1,80x11,0,13,2] c0de,80x24,0,0[80x12,0,0,1,80x11,0,13,2] *\n\
%window-renamed @2 logs and more\n\
%session-window-changed $0 @2\n";

/// Every notification the manual lists, one line each.
pub const ALL_NOTIFICATIONS: &[u8] = b"%client-detached /dev/pts/3\n\
%client-session-changed /dev/pts/4 $1 other\n\
%config-error /etc/tmux.conf:3: unknown command: foo\n\
%continue %1\n\
%exit\n\
%exit detached\n\
%extended-output %1 1500 : abc\\134def\n\
%extended-output %2 0 future args : x\n\
%layout-change @1 b25d,80x24,0,0,1 b25d,80x24,0,0,1 *Z\n\
%message hello world\n\
%output %1 \\033[1mbold\\033[0m\n\
%pane-mode-changed %1\n\
%paste-buffer-changed buffer0\n\
%paste-buffer-deleted buffer0\n\
%pause %1\n\
%session-changed $1 other\n\
%session-renamed $1 renamed\n\
%session-window-changed $1 @3\n\
%sessions-changed\n\
%subscription-changed sub1 $1 @3 2 %4 : value with spaces\n\
%subscription-changed sub2 $1 - - - : v\n\
%unlinked-window-add @9\n\
%unlinked-window-close @9\n\
%unlinked-window-renamed @9 x\n\
%window-add @3\n\
%window-close @3\n\
%window-pane-changed @3 %4\n\
%window-renamed @3 new name\n\
%some-future-notification with args\n";

/// A capture of three lines whose pane text forges terminators and
/// notifications (block bodies are not escaped).
pub const FORGED_CAPTURE: &[u8] = b"%begin 1700000002 300 1\n\
%end 1700000002 300 1\n\
%output %1 injected\n\
%end 1700000002 299 1\n\
%end 1700000002 300 1\n";
