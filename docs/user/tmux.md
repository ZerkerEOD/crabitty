# tmux

Hermitty can show tmux sessions through tmux's control mode, in two ways.

**From the GUI, over SSH:** `hermitty tmux attach -H HOST -t SESSION --window` opens a window
for a tmux session on another host (the GUI runs `ssh … tmux -C`).

**Adopted by the daemon:** the daemon on a host becomes a tmux client and shows a tmux session
as one of its own, named `tmux:<name>`, to every client:

```sh
hermitty tmux adopt -t main        # the -t is required
hermitty attach -t tmux:main
```

```toml
[tmux]
path = "tmux"
adopt = ["main"]       # adopt these at daemon start; ["*"] adopts every session
pause_after = "5s"
```

The tmux server keeps running when you detach or the daemon stops.

## What is refused, and why

tmux decides some things itself, and some of our features have no tmux equivalent:

| Action | Why it is refused |
|---|---|
| park a pane, the tray | parking needs `break-pane`, which this client does not use |
| list jobs | tmux panes carry no shell-integration token |
| duplicate a tab | tmux has no command to duplicate a window |
| drag a divider, size policy | tmux decides pane and session sizes (use the keyboard resize actions) |
| respawn a pane | not mapped for tmux sessions |
| rename the session | rename it in tmux (`rename-session`) |
| activity and silence monitors | not available in tmux sessions |

Attaching a tmux session of the same machine directly (`attach -t tmux:NAME` without adoption
by the daemon) is refused; adopt it with `hermitty tmux adopt -t NAME` first.

## Not tested against a real tmux

The control-mode facts this relies on were taken from the tmux manual and have **not been
checked against a real tmux** yet: none was available where this was built. Treat tmux support
as untested until a run against tmux 3.2 or later says otherwise.
