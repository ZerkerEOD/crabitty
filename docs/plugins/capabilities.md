# Capabilities

A plugin can do nothing it does not declare. Every host function that touches the user's
terminal, data, screen or network needs a **capability**, listed in the manifest's `capabilities`
and granted by the user. A call without its capability fails with `error::denied(<capability>)`
(Rust `Error::Denied`, Go `types.Denied`) and nothing happens. A capability the manifest does not
list can never be granted. Every use of a capability goes into a capability log the user can
read (which plugin, which capability, which pane, host or file, when; never content). The log is
`plugins/capability-log.jsonl` in the terminal's state folder, one JSON object a line: `t` (seconds
since 1970), `plugin`, `cap`, `target`, and `denied` for a refused attempt. The first use of
anything is written at once. The same use again (same plugin, capability and target, allowed or
refused alike) within 60 seconds of its last line is counted instead, and the next line for it has
the count in `more`: `"more": 7` means eight uses, the line's own and seven since the line before.
A line without `more` is one use. Two processes that write the log (the window and the session
daemon) each count their own.

Syntax: a name, optionally `:` and a comma-separated scope:
`"pane.open:ssh,mosh"`, `"net:https://api.example.com/*"`, `"fs.read:~/.ssh/config"`. A name
may appear more than once; scopes are merged. At most 64 capabilities, 512 bytes each.

## The capabilities

| Capability | Lets the plugin | Functions | Risk |
|---|---|---|---|
| `ui.notify` | show desktop notifications (through the terminal's notification policy and rate limit; attributed to the plugin) | `ui.notify` | low |
| `ui.status` | fill the status items its manifest declares, and (API 1.7) name an icon for each from the terminal's list | `ui.set-status`, `ui2.set-status-icon`, (API 1.8) `ui3.set-status-icon` | low |
| `ui.prompt` | ask confirm, text and pick questions | `ui.open-prompt`, `ui.close-prompt` | low |
| `ui.panel` | open the panels its manifest declares | `ui.show-*-panel`, `ui.close-panel` | low |
| `ui.file-dialog` | ask the user for a file, and read or write that one file | `ui.choose-file`, `files.*` | low |
| `clipboard.write` | put text on the clipboard | `clipboard.write-text` | low |
| `clipboard.read` | read the clipboard | `clipboard.read-text` | high (asked at first use, every session) |
| `terminal.info` | list panes and see their titles, directories, foreground program names, focus; focus a pane; pane, focus, title, directory and bell events; (API 1.4) where a pane runs: here, or the ids of its session and pane in the session daemon that runs it and how the window reaches that service | `terminal.list-panes`, `pane`, `focus`, `sessions3.pane-place`; events `panes`, `pane-state`, `bell` | medium |
| `terminal.commands` | receive finished commands with their command lines and exit codes | events `commands` | high, indicator |
| `scrollback.read` | read pane text and completed output lines | `terminal.read-rows`; events `output` | high, indicator |
| `terminal.record` | receive raw output of panes the user switched recording on for | events `recording` | high, indicator |
| `pty.write` | type or paste into panes **this plugin opened** | `terminal.send-text` | high, indicator |
| `pty.write:any` | type or paste into any pane | `terminal.send-text` | high, indicator; never for unsigned or signed plugins |
| `pane.open` | open tabs, splits and windows from profiles | `terminal.open` with a profile | medium |
| `pane.open:<exe>,...` | also open panes running these programs, never through a shell added by the host. **Such a program runs as the user, outside the plugin's sandbox.** A plugin that does not come with the terminal names a program without a folder, and it is looked up on the user's `PATH`; (API 1.8) a plugin that comes with the terminal can open its own program; (API 1.6) with `ssh`, panes that connect to a host by its ssh alias, the program built by the terminal (with `wsl` too, from a WSL distribution) | `terminal.open` with `argv`, `windows.open-window` with `argv`, `own-program.open`, `terminal3.open-ssh` | medium |
| `profiles` | contribute profiles to the new-tab menu (each profile's program must be on `pane.open:`; (API 1.6) a profile with ssh facts needs `pane.open:ssh`) | `profiles.set-profiles`, `profiles2.set-profiles` | medium |
| `secrets` | store secrets in the OS keychain under this plugin's own namespace | `secrets.*` | medium |
| `net:<pattern>,...` | HTTPS requests to URLs matching the patterns, made by the host | `net.fetch` | medium |
| `fs.read:<glob>,...` | (service plugins) read matching files, opened by the host; list the matching names of a folder, also (API 1.5) with each entry's kind, size and time, newest first | `fs.open` (read), `fs.stat`, `fs.list-dir`, `fs2.list-dir-timed` | high |
| `fs.write:<glob>,...` | (service plugins) write matching files | `fs.open` (write, append), `fs.replace` | high |
| `process.spawn:<prog>,...` | (service plugins) have the host run these programs with checked arguments; (API 1.8) `git` only for the state of the repository a pane's folder is in, whatever folder that is, never with arguments | `process.run`; `git.pane-state` (`git`, with `terminal.info`) | high; never for unsigned or signed plugins |
| `agent.sock` | (service plugins) programs the host runs for it may use the SSH agent | - | high; bundled only |
| `events.read:<pattern>,...` | (API 1.1) subscribe to bus events whose types the patterns cover (`command.*` covers `command.finished`; at most 32 patterns per subscription) | `events2.subscribe`; `onEvent:<pattern>` | medium; high, indicator, for patterns reaching `command.*` or `output.*` |
| `events.emit` | (API 1.1) raise events `plugin:<own id>/<name>`: a JSON object of at most 4 KiB, every field marked untrusted, at most 10 per second | `events2.emit` | low |
| `terminal.processes` | (API 1.1) see the process id of a pane's program | `sessions.pane-info2` (`pid`) | high |
| `net.connect:<host>:<port>,...` | (API 1.1, service plugins) a TCP socket to exactly these targets, connected by the host within 10 s; private, loopback and link-local addresses only when named literally; a name resolving to such an address is refused | `net-connect.connect` | high; service plugins only (a component can never hold it); never for unsigned or signed plugins; not available on Windows yet |
| `plugins.capability-log` | (API 1.1) every plugin's use of high-risk capabilities and refused calls, summarised at most every 10 s | `terminal2.subscribe` (`capability-use`) | high; bundled and trusted only |
| `windows.read` | (API 1.2) see the windows of this process: name, kind, number of tabs, panes, size in cells, state, monitor and workspace, and which one has the focus; what the desktop lets a window be given; how many windows of the last run can be brought back; the names of the saved layouts, with how many windows, panes and programs each has. Never a title or a folder | `windows.list-windows`, `windows.can-place`, `windows.restore-pending`, `windows.list-layouts`; window events | low |
| `windows.manage` | (API 1.2) open a window and say where it should be; move or resize a window; bring back the windows of the last run; open a saved layout by name (the user is asked first when it starts programs, unless the plugin is bundled); save the open windows as a layout that starts no program, replacing a layout of that name when asked to. Never closes, hides or focuses a window | `windows.open-window`, `windows.place`, `windows.restore`, `windows.apply-layout`, `windows.save-layout` | medium |
| `sessions.create` | (API 1.2) start a background session on this computer with a profile's program, never a program of its own | `sessions2.create-session` | medium |
| `ui.view` | (API 1.3) open the views its manifest declares (`[[views]]`) as tabs of a terminal window, drawn by the terminal from the plugin's answers to search, timeline and details | `views.open-view`, `views.close-view`, `views.invalidate` | low |
| `terminal.capture` | (API 1.3) the output of every command in every pane the host runs, as the program wrote it, cut and bounded by the host | `capture.set-capture`; capture events | high; bundled plugins only (never granted at any other trust level) |
| `processes.list:<prog>,...` | (API 1.5, service plugins) see which of these programs run under the account the host runs as: process id, parent, start time, working folder and the chain of parents; never their arguments or environment, and nothing of any other program or account | `processes.list-running` | high; service plugins only |

`terminal.record` also covers `terminal2.set-recording` (switch a pane's recording on or off, as
the user's "record this pane" does; a repeated request changes nothing) and the
`recording-resized` events; `terminal.commands` also covers `command-started`. `terminal.info`
also covers `capture.run-info` (what this process run is). `terminal.commands` also covers
the capture events `begin`, `elevated` and `end` (API 1.3, `capture-guest.on-capture-events`):
a plugin that holds it, subscribes to `commands` and exports `capture-guest` is told when a
command starts (where it ran, the titles, the pane's profile and the account that owns the
pane), when it is seen running with other rights, and when it ends (with its end mark, when
the next command started without one, or with its pane). `channels3.open-host` (API 1.3: a
channel to the local session daemon or to a host by its ssh alias, without attaching a session)
needs the same `[[channel]]` declaration as `channels.open` and no capability; it counts against
the same limit of 16 channels a plugin opens, and in the daemon answers `unsupported`. The
local session daemon is only connected to, never started; a host named by its ssh alias is
reached as listing its sessions reaches it, so its session daemon may be started for it and ends
again by its own idle rule. A host by its ssh alias is only for plugins that come with the
terminal (any other plugin is answered `denied`): it makes the terminal connect out, which no
network capability of the plugin covers. Why such a channel could not be opened or was lost is one sentence:
`channels3.close-detail` gives it once to the plugin that opened the channel, and the plugin's log
keeps it. `channels4.open-host-quiet` (API 1.6) opens such a channel to a host by its ssh alias
without asking the person anything (no password, passphrase or host key window; a host that does
not answer in the given time, 1 to 30 seconds, is given up), with the same declaration, the same
limit and the same rule that only plugins that come with the terminal may use it;
`channels4.close-kind` then gives once why a channel to a host closed, as one of nine kinds
(`offline`, `needs-sign-in`, `host-key-unknown`, `host-key-changed`, `no-program`, `too-old`,
`no-plugin`, `refused`, `other`). `shares.read` (API 1.6) reads a file another plugin
published: both must come with the terminal and declare the share (`[[share]]`, see the
[manifest](manifest.md)), and the publisher must be switched on; no capability is needed.
A program named in `pane.open:` is matched by its basename as its system compares names: on
Windows the case of letters does not matter and a trailing `.exe` is optional, so
`pane.open:wsl` covers `wsl.exe`; on Linux and macOS the name has to be the same, letter for
letter.

What runs in a pane is not in the plugin's sandbox: it runs as the user, like anything typed into
a shell, and the install dialog says so. So a plugin that does not come with the terminal can only
name a program, never a file: in `terminal.open`, `windows.open-window` and `set-profiles` an
`argv[0]` with `/`, `\` or `:` in it, or one that starts with a dot, is refused with `invalid`, and
the variables a contributed profile sets may not include `PATH`, `PATHEXT` or a name starting with
`LD_` or `DYLD_`. The name is looked up on the user's `PATH`; on Windows a name without an ending
finds `.exe`, `.cmd` and `.bat` files, in that order in each folder. The capability log keeps `argv[0]` as
it was given, refused ones included.

`terminal3.open-ssh` (API 1.6) needs `pane.open:ssh`; command marks sent to the host are
honoured only for plugins that come with the terminal, any other plugin's pane connects plainly.
A plugin that holds `terminal.capture` is also told (whether or not it stores output now), through
`capture2-guest.on-pane-via`, what the terminal knows about each pane that connects with ssh
this way: the alias, the WSL distribution, what `ssh -G` printed, the jump hosts, the group,
whether command marks were sent, and which plugin opened it. `terminal.capture` covers `capture.set-capture`: while any plugin that holds it asks,
the host keeps the output of every command of every pane it runs (in the terminal window not the
panes of a session, which the daemon captures) and delivers it in order through
`capture-guest.on-capture-events`: a command's `begin`, its output as `data` events of at most
64 KiB (the first part, a `cut` saying how many bytes were not kept and the colours in force
after it, then the last part), a `fullscreen` marker instead of a full-screen program's bytes
unless `keep` was asked, `resize` when the pane's size changed, then its `end` with every byte
the command wrote. Panes without shell integration are delivered as time slices (`slice`,
`slice-end`) when `unmarked` is asked. Head and tail are each held to 4 KiB to 8 MiB; the host
keeps at most 64 MiB not yet delivered, and output it could not keep is a `lost` event. A slow
plugin gets less of the middle of each command, never out of order. The first and last parts
are cut where the terminal's parser was between sequences (at the end of a read from the
program, or before a mark), so each is valid terminal input on its own; they may therefore be
somewhat shorter than the limits and need not begin or end at a line end. In this version
the other API 1.3 functions check their capability or declaration and then answer `unsupported`: the
types and names are fixed, the behaviour comes later. Hooks, served
channels and notification channel kinds need no capability but a manifest declaration
([manifest](manifest.md)); in the daemon, `ui.*` (except `ui.notify`, delivered as a
desktop notification), `palette` and `clipboard` answer `unsupported`, and first-use questions go
to the most recently active read-write client, or are denied when none is attached. The session daemon never offers "always" in those questions.

In the daemon, a plugin that holds `terminal.commands` gets a `commands` event for each
command that ended with the shell's end mark, as in a window. With `terminal.commands` and an
`events2` subscription whose pattern names them (`shell.*` or the exact type; `*` does not cover
them), it also gets the bus events `shell.prompt`, `shell.command_started` and
`shell.command_ended`, one for every prompt and command of a shell. These events never start a
plugin. All of it is what the pane printed: a program can print the same marks as a shell, so a
plugin must not take a command line or an exit code from them as a fact.

In the daemon, `terminal.send-text` returns only once the daemon has decided. What a
plugin was actually given (rows it read, and the command lines, folders, pane titles and lines
of output delivered to it) is kept for a minute; text no plugin received is not kept. A write
that contains one of those lines unchanged (16 bytes or more, with a space) is held, and the person attached to the session is asked to allow exactly those bytes. Only "Allow
once" writes it; with nobody attached, a denial, no answer within a minute, or after three denials
in a row (a pause that starts at 30 seconds), nothing is written and the call answers `denied`
with the reason. This holds for every plugin, bundled or not, and cannot be turned off. Every read
and write of a daemon plugin is in the daemon's access log.

Session panes in the application window (API 1.1 hosts): a pane of a session attached
read-only takes no input from plugins, whatever was granted: `terminal.send-text` answers
`denied` (`pty.write: the pane's session is attached read-only`), and `terminal.open` into such
a window works only with placement `new-window`.

Needs no capability: `log`, `storage` (the plugin's own directory), `settings` (its own settings),
`palette` (its own actions), `timers`, and every export. The activation info lists what was granted
(`info.granted`, `info.has(...)`), so a plugin can hide features it was not given.

### `net:` patterns

`scheme://host[:port]/path`, where the host may start with `*.` (any one or more labels) and the
path may end with `*` (prefix). Examples: `net:https://api.example.com/*`,
`net:https://*.example.org/v2/*`. The host refuses loopback, link-local and private addresses unless
the pattern names them literally (`net:http://127.0.0.1:8080/*` allows plain HTTP to that loopback
port only). Redirects are followed only to URLs that match too. No cookies, no cache; bodies up to
8 MiB, 60 s at most, 4 requests at a time. Errors name the request's origin only, never its path
or query (which may hold a token): a refused URL is `denied: net:<scheme>://<host>:<port>`, and
other failure texts have the URL cut to its origin.

### `fs.` globs (service plugins)

Absolute paths or `~/...` (the home directory); `*` matches within one path component; no `**`.
Paths inside the terminal's own configuration, data, cache and state directories are refused for
every plugin, whatever the glob says.

## What the user sees: trust levels and grant modes

How a capability is granted depends on the plugin's **trust level**:

- **Bundled**: shipped with the terminal.
- **Trusted**: signed by a publisher key the project endorsed for the plugin's id prefix.
- **Signed**: signed by any other key (the key is pinned at install; a different key on update
  needs explicit confirmation).
- **Unsigned**: no signature, or a development directory (`+plugin dev`).

Signed and Unsigned plugins are "untrusted": the install dialog warns, they carry a visible badge,
high-risk capabilities are confirmed one by one, and the user can block them entirely
(`plugins.allow_untrusted = false`).

| Capability | Bundled | Trusted | Signed, Unsigned |
|---|---|---|---|
| `ui.notify`, `ui.status`, `ui.prompt`, `ui.panel`, `ui.view`, `ui.file-dialog`, `clipboard.write` | declared | install | install |
| `terminal.info`, `pane.open[:exe]`, `profiles`, `secrets`, `net:` | declared | install | individual |
| `clipboard.read` | declared | first use | first use |
| `terminal.commands`, `scrollback.read`, `terminal.record`, `pty.write` | declared | individual | individual |
| `pty.write:any` | declared | individual | **never** |
| `fs.read:`, `fs.write:` (service) | declared | individual | individual |
| `process.spawn:`, `agent.sock` (service) | declared | individual | **never** |
| `processes.list:` (service) | declared | individual | individual |
| `terminal.capture` | declared | **never** | **never** |

- **declared**: granted by the declaration itself (listed in the plugin's card, under Permissions).
- **install**: listed in the install dialog and granted by its one consent.
- **individual**: its own unticked checkbox in the install dialog; the user may install without it.
- **first use**: asked in a dialog the first time the plugin uses it in a session; a "no" holds
  for the session.
- **never**: cannot be granted at that trust level.

Consequences for authors:

- Expect any capability marked "individual" or "first use" to be missing. Check `info.granted` (or
  handle `denied`) and degrade: show a status text instead of failing, offer the feature again
  later.
- The user can revoke a stored grant at any time from the plugin's card; the plugin is restarted
  with the smaller set and its calls start returning `denied`.
- An update that asks for new capabilities asks the user again for exactly those; declining keeps
  the old version.

## High-risk use is visible

While a plugin uses `terminal.commands`, `scrollback.read`, `terminal.record` or `pty.write`, the
terminal shows an indicator with the plugin's name and the capability, drawn by the terminal
itself (a plugin cannot hide it); text a plugin typed into a pane lights that pane's indicator. Use
these capabilities only for what the plugin is for.

## Ask for little

- Prefer `pty.write` (panes you opened) over `pty.write:any`.
- Scope `pane.open:` to the programs you start (a shell or an interpreter there can run anything as
  the user) and `net:` to the exact host and path prefix.
- Do not subscribe to `output` or `commands` to compute something `terminal.info` already gives.
- Keep secrets in `secrets`, never in `storage` or settings.
