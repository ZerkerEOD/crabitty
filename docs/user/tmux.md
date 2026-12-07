# tmux

Crabitty can show tmux sessions through tmux's control mode, in two ways.

**On another host, over SSH:** `crabitty tmux attach -H HOST -t SESSION` shows a tmux session of
another host in this terminal; add `--window` to open it in a GUI window instead. Crabitty runs
`ssh … tmux -C attach` itself. Without `-t`, tmux picks the session to attach.

**Adopted by the daemon:** the daemon on a host becomes a tmux client and shows a tmux session
as one of its own, named `tmux:<name>`, to every client:

```sh
crabitty tmux adopt -t main        # the -t is required
crabitty attach -t tmux:main
```

```toml
[tmux]
path = "tmux"
adopt = ["main"]       # adopt these at daemon start; ["*"] adopts every session
pause_after = "5s"
```

The daemon follows a change of `adopt` when the file is saved: it adopts the sessions the list
names that are not adopted yet. Taking a name out of the list does not end its adoption. A changed `pause_after`
applies to adoptions started from then on, and a changed `path` only when the daemon starts
again.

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
| clear a tab's name | tmux windows always have a name |

Attaching a tmux server of this machine directly (`tmux attach` without `-H HOST`) is refused;
adopt the session with `crabitty tmux adopt -t NAME`, then `crabitty attach -t tmux:NAME`.

## Not tested against a real tmux

The control-mode facts this relies on were taken from the tmux manual and have **not been
checked against a real tmux** yet: none was available where this was built. Treat tmux support
as untested until a run against tmux 3.2 or later says otherwise.
