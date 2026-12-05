# Security notes

## Who can reach your sessions

The daemon serves one user. Its socket lives in a private (0700) directory, and every connection
is checked to come from the same user. The one exception is an account you list yourself
([Sharing with another account](#sharing-with-another-account)). Anything that runs **as your user** on that host (other
programs, a compromised tool, malware) can attach to your sessions, read their screens and
scrollback, type into them, and read the daemon's state directory and secrets that are not in a
locked keyring: as with any terminal multiplexer, a daemon on a shared host protects you from
other users, not from yourself. Root on that host can do the same.

Over SSH, the remote daemon is reached through your own `ssh` login on that host; forwarding of
your agent and X11 is turned off for these connections. A host you attach to can show you any
content in its session windows and ask for your clipboard (you are always asked first), but
cannot read your files or run programs on your machine.

## Sharing with another account

`crabitty access allow` lets another account of the same machine attach to your sessions
([Sharing](sharing.md)). What each choice gives:

- **Watching** (the default) shows everything in the listed sessions: the screen, earlier
  output still in the scrollback (also from before the account attached), titles, folder names
  in prompts, images, and who else is attached. Its scripts and AI tools can read the same with
  `crabitty capture`, `wait`, `watch`, `commands` and `crabitty mcp` (`--of`), and type nothing. It does not get your clipboard, your
  notifications, your other sessions or a count of them, your profiles or your plugins.
- **Typing** (`--rw`) runs whatever is typed as you. Someone who can type in your session can
  do anything your account can: read and change your files, use your saved logins and SSH keys,
  run your own `crabitty` commands, and leave programs running after you take the access away.
  Its scripts and AI tools can type too (`crabitty send`, `run` and `crabitty mcp` with
  `--of`), at once and without a question, in the listed sessions.
  Limiting it to some sessions does not limit that. Give it only to someone you would hand your
  unlocked computer to.

While the list is not empty, the daemon listens on a second socket in a folder of its own under
`/tmp` (`/tmp/crabitty-share-<uid>/s`), because no other place can be reached by other accounts
without root. Each connection is let in or closed by the account the system reports for it,
never by file permissions; an account that is not listed is closed before anything is read.
Any local user can see that the folder exists; a user who creates it first can stop your
sharing from starting, but cannot make your daemon or your co-worker's client use theirs.

Root can reach every session on the machine: it attaches as a guest named root, with the rights
of an account allowed to type, through your own socket, and no setting keeps it out. You see it
in the list of who is attached and in your access log. It cannot be listed. See
[Root](sharing.md#root).

Taking the access away (`crabitty access deny`) disconnects the account at once. It does not
undo what it did, and it does not stop programs it started.

## Read-only attachments

`attach -r` (or `read_only = true` for a host) shows a session without being able to change it.
The daemon refuses a read-only client's input, layout changes, plugin-channel data, prompt
answers and permission answers; the client refuses them too. A read-only client still sees
everything, including agent transcripts and the relay status.

## Scrollback on disk

With `[sessiond] persist_scrollback = true` the scrollback of every pane is written to disk
unencrypted (0600 files). It is off by default; turning it off deletes the files. Without a
keyring, secrets are stored the same way under `<state>/secrets/`, except on macOS, where
secrets are kept only in the login keychain and are refused when it cannot be used.

## The access log

The daemon records who did what: creating, attaching, detaching, resuming, killing and renaming
sessions, stopping the daemon, relay enrolment and watches, and refused requests, with the
client kind, role, transport, process id, user id and, over SSH, the client's address. On macOS
the system does not always still tell who was at the other end of a connection that has already
been closed: where it tells the user id but not the process id, the record has no process id;
where it tells neither, the daemon closes the connection without reading from it. A program that
waits for its answer, as every command of the product does, is always known. The user id alone
decides who may connect. For
sharing with another account it also records each change of the list, the shared socket opening
and closing, each attach and detach of another account with the reason it ended, each program
of another account with the account's name, and refused attempts in a summary at most once a
minute ([Sharing](sharing.md#what-is-written-to-the-access-log)).
Programs that control a session (a script that runs `crabitty send` or `crabitty run`, the MCP
server for an AI tool, a plugin) are recorded too: each connection, each write before it is
typed, with the pane, its length and a fingerprint of the text, and each refused write with the
reason. The text itself is kept only with `sessiond.control.log_text = true`. Nobody is asked
before such a program types (see [Driving a pane from a
script](sessions-terminal.md#driving-a-pane-from-a-script)), so this log is the record of what
it did. Nothing you type at the keyboard is recorded. The log
is `<state>/sessiond/access.log` (one file per month, kept 90 days). Each record chains to the
previous one by SHA-256, and checkpoints are signed with the daemon's identity key once it has
one, so editing or deleting records is detected:

```sh
crabitty sessiond --verify-log
# ok: 1234 records, 3 checkpoints (3 signed)
```

It exits 1 and names the first bad record when the chain is broken. It asks the running daemon,
or, when no daemon runs, reads the log's files itself and says so; it never starts a daemon.
Without the daemon's identity key at hand (a locked keyring, for example) any valid signature
is accepted, and the answer says that too. Someone with your user's
rights can still replace the whole log and key; the log shows tampering, it does not prevent it.

## Plugins in the daemon

Plugins in the daemon get the same capabilities and prompts as in the GUI; a prompt is shown
only to a read-write client, and is refused when none is attached. Grants and plugin activity on
a headless host are visible only when someone attaches.

## Running as root

Root can have sessions of its own. Start a root shell with `sudo -i` (or log in as root), then
use the product as usual: the first command that needs the session daemon starts
root's own, and root's windows and terminal clients attach to it.

A program running as root takes no folder from its environment. `HOME`, `XDG_CONFIG_HOME`,
`XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `XDG_RUNTIME_DIR`, `XDG_CONFIG_DIRS`,
`CRABITTY_CONFIG` and `CRABITTY_SESSIOND_SOCKET` are ignored; the folders are under root's home
as the account database names it, and the runtime folder is `/run/user/0` only when it belongs
to root and only root can open it. Each ignored variable that names another place is said once
on standard error. `--config` on the command line is still used.

Every config file a root program reads, and root's state, secrets and socket folders, must belong
to root from `/` down, with no symbolic link and nothing another account can write. Otherwise
the program does not read the file, or the daemon does not start, and the message names the
folder or file that failed.

The session daemon of root does not:

- run plugins (`[sessiond] plugins` is off for root; writing `plugins = true` stops it);
- listen for other devices (`[sessiond.listen]`), connect to a broker (`[broker]`) or report to
  a relay (`[relay] url`);
- adopt tmux sessions (`[tmux] adopt`, or `crabitty tmux adopt`);
- share root's sessions with other accounts (`[sharing]`, or `crabitty access allow`);
- show desktop notifications while no window is attached;
- keep secrets in a desktop keyring: they stay in root's own state folder.

Each setting above that is turned on stops root's daemon from starting, or, when it is changed
while the daemon runs, is not applied; the message says which. New panes get `HOME`, `USER`,
`LOGNAME` and `SHELL` from the account database, not from the environment the daemon was
started in. No program of the product runs when its real and effective user ids differ.

On macOS root's folders are under `/private/var/root` and its system config file is
`/private/etc/xdg/crabitty/config.toml`; root's daemon is always started directly, never by
launchd as a login item, and is never started at login on any system. On macOS a daemon of
root's own and root reaching another account's sessions have both run on the project's build
machines. On Windows root's place is held by an elevated administrator:
a window run as administrator has a daemon of its own, which shares nothing with other accounts
([Windows](windows.md)).
