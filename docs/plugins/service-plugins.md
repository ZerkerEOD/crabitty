# Service plugins

A service plugin is a native executable. The terminal starts it in an OS sandbox and talks to it
over an inherited channel (no listening sockets, no names). Inside the sandbox it can read and write
only its own data directory and its install directory, cannot open network sockets, cannot start
programs; everything else goes through the host, which checks it against the granted capabilities
and logs it:

| Power | How | Capability |
|---|---|---|
| Read the user's files | `fs.open` (read) hands over an open file; `fs.stat` | `fs.read:<globs>` |
| Write the user's files | `fs.open` (write, append), `fs.replace` (atomic) | `fs.write:<globs>` |
| Run a program | `process.run`: the host resolves the program in fixed system directories (never your `PATH`), checks the arguments against a per-program schema, runs it without a terminal and with capped output and time | `process.spawn:<programs>` (never for unsigned or signed plugins) |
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
| `c.Call(name, args)` with `service.Encoder`/`service.NewDecoder` | any other function of the plugin API by its WIT name (`"ui.set-status"`), arguments in the wire encoding |
| `c.Granted()` | the capabilities granted for this process |

Errors from the host are `*service.Error` (`Kind`: `KindDenied`, `KindInvalid`, `KindGone`, ...;
`Error()` gives `denied: <why>`); a call the host could not run at all (unknown function, malformed
arguments) is `*service.CallFailed`.

`~` in paths means the user's home directory. Paths in the terminal's own configuration, data,
cache and state directories are refused whatever the globs say.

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
  process ends it when the terminal or the background session service ends. The kernel enforces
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
