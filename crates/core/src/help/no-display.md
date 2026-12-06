Sessions do not need a window: the daemon runs their programs, so the same commands work in
any terminal, also over SSH on a computer where {product} is installed. The daemon starts by
itself the first time a command needs it.

- `{bin} new -s NAME` starts a session and shows it in this terminal.
- `{bin} new -s NAME -d` starts it without showing it, which also suits a script.
- `{bin} ls` lists your sessions, and `{bin} attach -t NAME` shows one.
- Ctrl+B and then d detaches the terminal; the session keeps running.
- `{bin} attach -t NAME --window` shows a session in a window instead.
- `{bin} attach -H HOST -t NAME` reaches a session on another computer over SSH.

In a terminal that shows a session, Ctrl+B followed by ? lists the keys, and followed by : opens
the command palette. `{bin} sessiond --at-login on` starts the daemon whenever you log in.
Sessions started this way appear in the overview of every window, ready to bring into one.
