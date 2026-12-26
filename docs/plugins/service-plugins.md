# Service plugins

A service plugin is a native executable. The terminal starts it in an OS sandbox and talks to it
over an inherited channel (no listening sockets, no names). Inside the sandbox it can read and write
only its own data directory and its install directory, cannot open network sockets, cannot start
programs itself; everything else goes through the host, which checks it against the granted capabilities
and logs it:

| Power | How | Capability |
|---|---|---|
| Read the user's files | `fs.open` (read) hands over an open file; `fs.stat`; `fs.list-dir` and (API 1.5) `fs2.list-dir-timed`, a folder newest first | `fs.read:<globs>` |
| Write the user's files | `fs.open` (write, append), `fs.replace` (atomic) | `fs.write:<globs>` |
| Run a program | `process.run`: the host resolves the program in fixed system directories (never your `PATH`), checks the arguments against a per-program schema, runs it in the home folder, without a terminal and with capped output and time; a timeout ends everything the program started | `process.spawn:<programs>` (never for unsigned or signed plugins) |
| Open a program in a pane | `terminal.open`: it runs as the user, outside the sandbox. A plugin that does not come with the terminal names a program without a folder, found on the user's `PATH`; a path is refused | `pane.open:<programs>` |
| Open its own program in a pane | (API 1.8) `own-program.open`: only plugins that come with the terminal | `pane.open:<its file name>` |
| Know the branch and changes of a pane's folder | (API 1.8) `git.pane-state` | `process.spawn:git` with `terminal.info` (never for unsigned or signed plugins) |
| See which programs run | (API 1.5) `processes.list-running`: the processes of the account the host runs as whose program has one of the declared names | `processes.list:<programs>` |
| Everything a component can do | the same interfaces (`log`, `ui`, `terminal`, ...) over the channel | as for components |

Choose a service plugin only for these powers or for existing native code: components are cheaper
and work everywhere the terminal runs. Untrusted (signed or unsigned) service plugins run only where
the sandbox is strong (Linux with Landlock, Windows AppContainer, macOS with its system sandbox). On
macOS no service plugin runs without the sandbox, bundled ones included. Service plugins on macOS
have so far run only in the project's own macOS test runs (macOS 15.8 on Apple silicon), not yet
on a person's Mac.

## The Go SDK

Package `github.com/ZerkerEOD/crabitty/sdk/go/service` (standard library only). Template:
`sdk/go/templates/service`.

```go
package main

import (
	"fmt"
	"os"

	"github.com/ZerkerEOD/crabitty/sdk/go/service"
)

func main() {
	err := service.Run(service.Handlers{
		Activate: func(c *service.Conn, info service.Activation) error {
			return c.Log(service.LevelInfo, "activated by "+info.Reason)
		},
		Actions: map[string]service.ActionFunc{
			"size": func(c *service.Conn, a service.Action) error {
				st, err := c.FS.Stat("~/.bashrc")
				if err != nil {
					return err // a *service.Error: "denied: needs fs.read" and so on
				}
				return c.Notify("~/.bashrc", fmt.Sprintf("%d bytes", st.Size), service.UrgencyLow)
			},
		},
	})
	if err != nil {
		fmt.Fprintln(os.Stderr, "my-service:", err) // standard error goes to the plugin's log
		os.Exit(1)
	}
}
```

`service.Run` adopts the channel, answers the host's hello, serves calls until the host says
`Shutdown` or the channel closes, and answers the host's pings while your handlers run (each call
runs on its own goroutine; a process that stops answering pings for 2 s is killed). Unlike in a
component, goroutines and timers work normally here.

| API | Does |
|---|---|
| `service.Handlers{Activate, Deactivate, Actions, RunAction, Other, Shutdown}` | the exports; `Action{ID, Argument *string, Context}`, `a.Arg()` ("" without one) |
| `c.FS.Open(path, service.OpenRead / OpenWrite / OpenAppend) (*os.File, error)` | the host opens the file and passes the descriptor (a final symbolic link is not followed) |
| `c.FS.Stat(path) (service.Stat{Size, ModifiedMS, IsDir}, error)` | metadata |
| `c.FS.Replace(path, contents) error` | atomic replace (temporary file, fsync, rename), at most 16 MiB |
| `c.Process.Run(service.Command{Program, Args, Env, Stdin, TimeoutMS}) (service.Output{Code *int32, Stdout, Stderr, TimedOut}, error)` | the program by basename (`ssh`), up to 10 minutes, 4 MiB of output each |
| `c.Log(level, msg)`, `c.Notify(title, body, urgency)` | `log.write`, `ui.notify` |
| `c.SetStatusIcon(item, window *uint64, icon *service.StatusIcon, short *string) error` | `ui2.set-status-icon` (API 1.7): the icon (`service.IconRobot`, `IconShield`, ...) and short text of a status item; an older terminal answers `*service.CallFailed`, go on without it |
| `c.SetStatusIcon3(item, window, icon *service.StatusIcon3, short) error` | `ui3.set-status-icon` (API 1.8): the same with the icon `service.Icon3Branch` |
| `c.PaneState(pane uint64) (*service.RepositoryState, error)` | `git.pane-state` (API 1.8): nil when the folder is in no repository |
| `c.OpenOwnProgram(args []string, cwd *string, placement service.Placement, window *uint64) (uint64, error)` | `own-program.open` (API 1.8) |
| `c.Call(name, args)` with `service.Encoder`/`service.NewDecoder` | any other function of the plugin API by its WIT name (`"ui.set-status"`), arguments in the wire encoding |
| `c.Granted()` | the capabilities granted for this process |

Errors from the host are `*service.Error` (`Kind`: `KindDenied`, `KindInvalid`, `KindGone`, ...;
`Error()` gives `denied: <why>`); a call the host could not run at all (unknown function, malformed
arguments) is `*service.CallFailed`.

`~` in paths means the user's home directory. Paths in the terminal's own configuration, data,
cache and state directories are refused whatever the globs say.

## Folders with times and running programs (API 1.5)

Two calls a service plugin makes by name (`c.Call` in Go; in Rust the crate
`crabitty-plugin-rpc` has them as `PluginConn::list_dir_timed` and
`PluginConn::list_processes`, with the types in `crabitty_plugin_rpc::procs`).

`fs2.list-dir-timed(path)` answers what `fs.list-dir` answers, with each entry's name, whether
it is a folder, its size and its modification time in milliseconds since 1970. The list is sorted
newest first (by name among equal times) before it is cut to 4096 entries, so the newest files of
a folder take one call. A symbolic link is listed as itself, never as a folder. It needs the same
`fs.read:<dir>/<pattern>` grant.

`processes.list-running(names)` answers which programs run, for the names the manifest declares in
`processes.list:<name>,...` (an empty list asks for all of them; a name not declared refuses the
whole call). Only processes of the account the host runs as are described; another account's
processes, and every program without a declared name, are never mentioned. Each answer has:

| Field | What it is |
|---|---|
| `pid`, `parent` | the process id and its parent's (0 when it has none) |
| `started` | when it started, in the system's own unit (Linux: clock ticks since boot; macOS: microseconds since 1970; Windows: 100 nanoseconds since 1601); with the process id it names one process |
| `cwd` | its working folder, when the system tells it |
| `name` | the declared name it matched |
| `ancestors` | its parents, nearest first, at most 64, ending before the first process of another account; compare them with the process ids of panes (`sessions.pane-info2`, needs `terminal.processes`) to find the pane it runs in |

Never its arguments, never its environment. A process runs the program `N` when:

| How it runs | Matches `N` |
|---|---|
| a program file named `N` (Windows: `N.exe`, `N.cmd`, `N.bat`, case aside) | yes |
| Linux and macOS: a program whose process name or first argument is `N`, such as an install that links `N` to a file named after its version | yes |
| `node`, `nodejs`, `bun`, `deno` or `python3.12` and the like, whose first argument that is not an option is `N.js`, `N.mjs`, `N.cjs`, `N.py` or `N` | yes |
| Windows: `cmd.exe /c` running `N.cmd` or `N.bat` (an `npm` install started from the command prompt) | yes |
| Linux and macOS: a script runner running the file that `N` in the host's `PATH` links to (an `npm` install whose script has another name) | yes |
| `N-helper`, `myN`, a different case on Linux and macOS, `N.ps1` | no |

On Windows a program that PowerShell starts through an `npm` install's `N.ps1` runs `node.exe`
with the package's script directly, and is found only when that script is named `N`. The working
folder of another process is read from its memory on Windows (a 64-bit process of the same
account only); when that fails, `cwd` is empty.

At most 256 processes and 256 KiB per answer, at most 4 calls a second (`limited` beyond). The
names asked for are written to the capability log; what was found is not.

## A pane's repository, and the plugin's own program (API 1.8)

In Rust the crate `crabitty-plugin-rpc` has both calls as `PluginConn::pane_state` and
`PluginConn::open_own_program`, with the types in `crabitty_plugin_rpc::own`. A terminal older
than API 1.8 answers "unknown function".

`git.pane-state(pane)` answers which repository the folder of a pane is in and its state. You name a
pane, never a folder. The host answers only for a folder of this computer that a pane running here,
or in this account's own session daemon, reported; for any other pane (one that runs `ssh`, for
example) the answer is `unsupported`. A folder in no repository is an answer without a value, not an
error.

| Field | What it is |
|---|---|
| `root` | the top folder of the work tree |
| `branch` | the branch; empty when none is checked out |
| `commit` | the commit's first 12 characters, only when no branch is checked out |
| `follows`, `ahead`, `behind` | the branch it follows, the commits not pushed and the commits behind as of the last fetch; the host never fetches |
| `staged`, `changed`, `untracked`, `conflicts`, `stashes` | counts |
| `state-read`, `why-not` | false when git was not asked or did not answer; then the counts are 0 and `why-not` is `settings`, `no-git`, `failed` or `timed-out` |

Git can be told by a repository's own settings to run programs. So the host reads those settings
first and runs git only when they hold nothing of the kind; otherwise `why-not` is `settings` and
only the folder and the branch are known. Names in the answer come from the repository: treat them
as untrusted text. At most 4 calls a second, one at a time (`limited` beyond); a call ends after 5
seconds. The capability log has a `process.spawn` use only when git was started. There is no event for a
commit or a checkout: ask again when a pane reports its folder or
gets the focus, and now and then on a timer.

`own-program.open(args, cwd, placement, window)` starts the plugin's own executable (the one of its
`[entry]`) in a pane with these arguments, for a plugin whose face is a full-screen terminal
program. The service itself is started without arguments, so an argument tells the two apart. In the
pane it runs as the user, outside the sandbox, with the environment of any pane; what it needs to
know has to be in the arguments. A window that shows a session of another computer, another account
or tmux opens a new window of this computer for it. It needs `pane.open:<file name>` and is only for
plugins that come with the terminal.

## Manifest

```toml
manifest = 1
id = "dev.example.hello-service"
name = "Hello Service"
version = "0.1.0"
api = "1.0.0-draft.1"
kind = "service"
activation = ["onCommand:size"]
capabilities = ["ui.notify", "fs.read:~/.bashrc"]

[entry]
linux = "bin/hello-service"
windows = "bin/hello-service.exe"
```

Build both executables into the package directory (`GOOS=linux go build -o pkg/bin/hello-service .`,
`GOOS=windows go build -o pkg/bin/hello-service.exe .`), add `plugin.toml`, then `pack`; the Linux
executable is marked executable in the package. For macOS add `macos = "bin/hello-service-macos"`
to `[entry]` and build it with `GOOS=darwin GOARCH=arm64`; it is marked executable too. Hosts older
than the one that reads `macos` refuse a manifest that names it.

## The process

- Linux: started through the terminal's sandbox launcher with Landlock (read and execute on its
  install directory and the system libraries, read and write on its data directory), seccomp (no
  `ptrace`, no new processes, no sockets except Unix, no `execve`), no new privileges, its own
  session, and killed with the terminal. The channel is a Unix socket at descriptor 3
  (`CRABITTY_RPC_FD=3`); the environment is otherwise empty and the working directory unspecified.
- macOS: started through the same launcher, which applies the system sandbox to the plugin before
  it runs: everything is denied except reading and executing its install folder, reading and
  writing (never executing) its data folder, reading the system libraries and time zone files, and
  sending signals to itself. No network, no new processes, no other program's services, no facts
  about other processes. Its own session, at most 256 open files, no core files, and a watcher
  process ends it when the terminal or the session daemon ends. The kernel enforces
  no memory limit there: the host reads the plugin's memory use four times a second and stops it
  above 256 MiB. The channel and the environment are as on Linux.
- Windows: an AppContainer with no capabilities, a job object (one process, a memory limit, killed
  when the terminal exits), and two inherited pipe handles (`CRABITTY_RPC_HANDLES=<read>,<write>`).
- Memory: 256 MiB. Standard output and standard error go to the plugin's log (last 1000 lines).
- `guest.deactivate` is called when the plugin is switched off or reloaded, and `Shutdown`
  follows it. When the terminal quits, the process gets `Shutdown` alone, so work that must
  happen on every exit belongs in the `Shutdown` handler.
- The host pings every 5 s; `Shutdown` gives 2 s to exit; a crash or a protocol error ends the
  process, and the next activation event starts it again (3 failures in 5 minutes: off for the
  session).

## The wire, for other languages

The protocol is documented byte for byte in the repository (`crates/plugin-rpc/WIRE.md`, with golden
fixtures): length-prefixed frames on channels, a control channel with hello/ready/ping/pong/cancel/
shutdown, and call payloads in the component-model value encoding. The Go `service` package is an
implementation from that document; any language that implements it can be a service plugin.
