# Security notes

## Who can reach your sessions

The daemon serves one user. Its socket lives in a private (0700) directory, and every connection
is checked to come from the same user. Anything that runs **as your user** on that host (other
programs, a compromised tool, malware) can attach to your sessions, read their screens and
scrollback, type into them, and read the daemon's state directory and secrets that are not in a
locked keyring: as with any terminal multiplexer, a daemon on a shared host protects you from
other users, not from yourself. Root on that host can do the same.

Over SSH, the remote daemon is reached through your own `ssh` login on that host; forwarding of
your agent and X11 is turned off for these connections. A host you attach to can show you any
content in its session windows and ask for your clipboard (you are always asked first), but
cannot read your files or run programs on your machine.

## Read-only attachments

`attach -r` (or `read_only = true` for a host) shows a session without being able to change it.
The daemon refuses a read-only client's input, layout changes, plugin-channel data, prompt
answers and permission answers; the client refuses them too. A read-only client still sees
everything, including agent transcripts and the relay status.

## Scrollback on disk

With `[sessiond] persist_scrollback = true` the scrollback of every pane is written to disk
unencrypted (0600 files). It is off by default; turning it off deletes the files. Without a
keyring, secrets are stored the same way under `<state>/secrets/`.

## The access log

The daemon records who did what: creating, attaching, detaching, resuming, killing and renaming
sessions, stopping the daemon, relay enrolment and watches, and refused requests, with the
client kind, role, transport, process id, user id and, over SSH, the client's address. The log
is `<state>/sessiond/access.log` (one file per month, kept 90 days). Each record chains to the
previous one by SHA-256, and checkpoints are signed with the daemon's identity key once it has
one, so editing or deleting records is detected:

```sh
hermitty sessiond --verify-log
# ok: 1234 records, 3 checkpoints (3 signed)
```

It exits 1 and names the first bad record when the chain is broken. Someone with your user's
rights can still replace the whole log and key; the log shows tampering, it does not prevent it.

## Plugins in the daemon

Plugins in the daemon get the same capabilities and prompts as in the GUI; a prompt is shown
only to a read-write client, and is refused when none is attached. Grants and plugin activity on
a headless host are visible only when someone attaches.
