A session is a set of tabs and panes whose programs the daemon keeps running, whether or not a
window shows it. When you close a window that shows a session, {product} asks what you want:

- Detach: the window goes, and the session carries on with everything running in it.
- Close: the session ends, and so do its programs.
- Close all: every session ends and every window closes, after a second question that lists
  what will end and a box you tick. This answer is never remembered.

The question lists your other sessions too. "Do not ask again" keeps Detach or Close for every
window; Settings can change that later. Closing a pane or a tab in which a program runs asks
as well, and there Detach makes that pane or tab a session of its own, as
`action:detach_pane` and `action:detach_tab` do. `action:session_end_all` ends everything.

A detached session is in `action:open_overview`, marked "detached". In a terminal,
`{bin} ls` lists your sessions and `{bin} attach -t NAME` shows one.
