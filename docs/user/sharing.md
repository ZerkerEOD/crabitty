# Sharing sessions with another account

There are two ways to use a session from somewhere else. Most people only need the first.

## Your own account: nothing to set up

When you log in to a machine as yourself, from another terminal, from another window or over
SSH, you already reach every session your account runs there:

```sh
crabitty ls
crabitty attach -t work
crabitty attach -H build-server -t work     # from your laptop, over your own SSH login
```

Nothing on this page is needed for that.

## Another account on the same machine

You can let a co-worker's account on the same machine attach to your sessions with their own
client. There is no invitation, code or key to pass on: you put their account on a list, and the
daemon lets that account in. Sharing works on Linux, macOS and Windows. On Windows and on macOS
it has run between three real accounts on the project's build machines, not yet between people
at their own computers.

### Giving access

```sh
crabitty access allow dana                  # dana can watch every session of yours
crabitty access allow dana -t build         # only the session called build
crabitty access allow dana -t build -t deploy
crabitty access allow sam --rw              # sam can also type (asks you first)
```

`USER` is the name of an account on this machine. For an account the system cannot look up,
give its number instead: `crabitty access allow '#1001'`. On Windows, accounts in the list are
named `name`, `DOMAIN\name`, `name@domain` or by their security identifier (`S-1-5-21-…`), and
SYSTEM cannot be listed, because it can already reach every session on the machine. Only one
person's account can be listed by its security identifier there (`S-1-5-21-…`, or `S-1-12-1-…`
for a work or school account); a group such as Administrators (`S-1-5-32-544`) or a built-in
identity cannot. A group of a domain, or one an administrator made on the machine, has an
identifier of the same form: `crabitty access allow` asks Windows what the identifier is and
refuses it when Windows says it is a group or another kind of account that is not one person's.
A group given by its name is refused with the same sentence.
An entry like that written into the file by hand is not used, and `crabitty access ls` and the
access log say so. An identifier Windows cannot look up at the moment (an account of a domain
that cannot be reached, for example) is taken as before, as one person's account. On a Windows
build machine the machine's own group "None" was refused this way; it has not been tried with a
domain. Names do not depend on case on Windows:
`Dana` and `dana` are the same entry.
Root cannot be listed: root can reach
every session on the machine without a list (see [Root](#root)), so listing it would suggest a
control that does not exist.

Without `--rw` the account can **watch**: it sees the screen and can scroll back through
earlier output, including what was shown before it attached. Its keys do nothing, and it cannot
change the layout. Its terminal or window never changes the size of your session. Inline
images in your session are not shown to it, whether it watches or types.

With `--rw` the account can **type**. Read this before you give it: whatever is typed in your
session runs as you. A person who can type there can read, change and delete your files, use
your saved logins and SSH keys, and start programs that keep running after you take the access
away. Taking the access away later does not undo anything already done. This is true even when
the access is limited to some sessions, because a program started in one of them can do
anything you can. Give it only to someone you would hand your unlocked computer to. The command
prints this warning and asks you to type `yes`; `--yes` skips the question, and without a
terminal to ask in, `--rw` needs `--yes`.

A read-write account can also open and close tabs and panes in your session, and its terminal
or window counts when the session's size is chosen, as yours does (see `size_policy`). It cannot
create new sessions, rename or end a session, disconnect other people, change the size policy or
stop the daemon. Ending the last shell of a session still ends that session, as it would for you.

Sessions saved from before a restart, and tmux sessions you opened here, are never shared.

The list is kept in your configuration, in `local.toml` beside your settings file (or in your
settings file when the list is already there). It belongs to this machine only and is never
synced. You can edit it by hand too:

```toml
[sharing]
accounts = [
  { user = "dana", role = "read-only" },
  { user = "sam",  role = "read-write", sessions = ["build", "deploy"] },
]
```

The daemon applies a change as soon as the file is saved. A file with a mistake in it is not
applied: the list stays as it was until the file is fixed. `crabitty access allow` and `deny`
check the file before they save it.

### What your co-worker types

Your co-worker logs in to the same machine as themselves (with SSH if they sit elsewhere) and
runs:

```sh
crabitty ls --of alex                # the sessions alex shares with this account
crabitty attach --of alex -t build   # attach to one of them
crabitty attach --of alex            # the one attached most recently
```

`alex` is your account's name. `crabitty access allow` prints the exact line for them. They see
only the sessions their entry names. A session they may not see and a session that does not
exist give the same answer.

When `alex` is an account on this machine but cannot be reached, the answer is always the same:
"cannot reach alex's sessions: alex is not sharing with this account, or has no sessions
running". That covers an account that is not listed, a daemon that is not running, and
everything in between. A name that is no account on this machine gets "no account named alex".

They can also read and, with read-write access, type from a script, with the commands of
[Driving a pane from a script](sessions-terminal.md#driving-a-pane-from-a-script) and
`--of alex`:

```sh
crabitty capture --of alex -t build          # what the build session shows
crabitty run --of alex -t build -- make      # read-write only: run it at the prompt
crabitty mcp --of alex                       # an AI tool, on alex's sessions
```

The same entry decides: only the sessions it names, and with the read-only role only the reading
commands (`capture`, `wait`, `watch` for the rows, `commands`); `send` and `run` are then refused
with a sentence that says so. Nobody is asked before a write: a read-write account's script
types at once, as its keyboard would. These programs never use a token, never see the list of
programs that control your sessions and cannot disconnect one, and they appear in that list
under the account's name (see [Seeing and disconnecting these
programs](sessions-terminal.md#driving-a-pane-from-a-script)). Other accounts' programs have a
pool of their own (8 on one session) and never take a place your own programs need.

Their status line shows whose session it is: `[alex: watching]` or `[alex: can type]`. When you
disconnect them, take the access away or change it while they are attached, they see "alex
disconnected you from this session or changed your access to it."

### Seeing who is there

While another account is attached to a session, everyone attached to it can see so.

- In a terminal, the status line shows `[shared: dana]`, or `[shared: 3]` for three accounts.
  When one of them can type, it reads `[shared rw: sam]` or `[shared rw: 3]`.
- In a session window, a pill next to the session's name shows two people and how many other
  accounts are attached, and adds `· can type` when one of them can type (with "Status pills"
  set to "Icons and words" it reads `shared`, or `shared · can type`). Click it for the list: "dana · watching", "sam · can type ·
  typing now".
- A short message appears when another account comes or goes: "dana is now watching build",
  "sam can now type in build", "dana left build".

The list shows who is attached and whether someone typed in the last few seconds. It never
shows what anybody types.

```sh
crabitty access ls
```

lists every account on your list, its role, its sessions, where it is attached right now, and
whether sharing works. This holds on Windows too, also for an account given by its security
identifier, and there `crabitty access deny` also tells you how many connections it closed. A
daemon of an older version cannot say who is attached for an account that the list names only
by its security identifier.

### Taking access away

```sh
crabitty access deny dana             # remove dana from the list
crabitty access deny dana -t deploy   # take one session away; the others stay
```

The account is disconnected at once (with `-t`, only where it is attached to a session you took
away), and the command tells you how many connections it closed. That includes its scripts and
AI tools: a write they had sent and that was not typed yet is not typed, and they are told
that their access was taken away. A command they had already typed keeps running. Lowering an account from `--rw`
to watching (`crabitty access allow sam --ro`) also disconnects it; it can attach again and then
only watch. Programs it started while it could type keep running: look for them yourself.

To cut everyone off from one session at once, run `crabitty detach -s NAME`. `crabitty
kill-server` ends every session.

### How it works, and what it costs

While your list is not empty, the daemon opens a second socket that other accounts can reach:
`/tmp/crabitty-share-<your uid>/s` (on macOS `/private/tmp/crabitty-share-<your uid>/s`, the
folder its `/tmp` stands for). It is the only way in for another account; your own
socket stays private. Every local account can see that this folder exists, and so can learn
that you share something, but not with whom. The daemon decides on every connection by the
account the system reports for it, never by file permissions, and closes any connection of an
account that is not on the list without reading from it. When the list becomes empty, the
socket and its folder are removed.

On Windows the daemon opens a shared pipe instead, `\\.\pipe\crabitty-share-` followed by your
account's security identifier. Windows decides who may open it from its access list, which the
daemon builds from the accounts on your list and rebuilds when the list changes; the daemon then
checks every connection's account as well. Your co-worker's client checks that the pipe belongs
to you before it sends anything.

If another account made that folder before your daemon did, sharing cannot start until the
folder is removed (by that account or by root). `crabitty access ls` then says why. The daemon
tries again whenever the list changes and every ten seconds. After `access allow` or `access
deny`, the command returns once the daemon has applied the list it saved, roles and sessions
included, so a connection made right after it gets the new access. It waits at most two
seconds; if the daemon has not applied the change by then, the command says so ("The session
daemon has not applied this change within 2 seconds; until it does, connections get the access
from before."), and the change still applies when the daemon reads the file. The command also
reports what the daemon does after the change, such as a shared socket that cannot be made.
With `--json`, the answer has `"applied": true` or `"applied": false`. A daemon of an older version
does not say which list it applied: with it the commands wait, as before, only for what its
report can show, and a change of role or sessions of an account already listed can still reach
it a moment after the command has returned. Your
co-worker's client checks that the socket really belongs to you before it sends anything, so a
socket made by someone else is never used.

Sharing stops when your daemon stops, for example when you log out and your system ends your
programs at logout. `loginctl enable-linger` keeps your daemon and your sessions running while
you are logged out; `crabitty access allow` reminds you when it is off.

Root can reach every session on the machine whatever the list says; see [Root](#root).

There are limits, so that other accounts can never crowd you out: at most 32 accounts can be
listed, one account can hold 4 connections at a time, all other accounts together 16, and at
most 8 of their clients can be attached to one session. Your own clients do not count toward
these.

### Root

Root on this machine can reach your sessions without being on your list, and no setting keeps it
out: root can read every file and every terminal of the machine in any case, so the product
shows you when it is there instead. As root, `crabitty attach --of YOURNAME` attaches to your
sessions through your own private socket, never through the shared one, and only after it has
checked that the socket belongs to you. It never starts your session daemon.

Root can do what an account on your list with `--rw` and every session can do: watch, type, open
and close tabs and panes, and use `crabitty send`, `run` and `crabitty mcp` with `--of`. It cannot
end or rename a session, disconnect your clients or start a session of yours.

You see root as you see any other account: `[shared rw: root]` in a terminal's status line,
"root · can type" in a session window's list of who is there, a short message when it comes or
goes, and "root is attached to: build." in `crabitty access ls`. Its attaches and detaches are in
your access log under the name root.

As root, `crabitty ls --users` lists the live sessions of every account whose session daemon
answers, with a USER column. A daemon of an older version does not let root in, and `ls --users`
says so for that account. The session window does not open another account's sessions while it
runs as root: use `crabitty attach --of ACCOUNT` in a terminal.

On macOS root reaches other accounts' sessions as on Linux. `ls --users` finds an account by its
running daemon (a process named like the session daemon), and looks for its socket only in the
account's default folders: a daemon started with another state or runtime folder is not found,
because root does not know that account's settings. On a macOS build machine root has listed
another account's sessions this way, typed into one, read its screen and attached to it.

On Windows, root's place is held by an administrator, but only from an elevated (Run as
administrator) prompt; an administrator's ordinary prompt is treated like any other account. An
elevated window has a session daemon of its own, separate from your ordinary one, and that daemon
shares nothing. From an elevated prompt, `crabitty ls --users` also lists other administrators'
elevated daemons, named with "(administrator)" after the account, apart from that account's
ordinary daemon. The sessions of SYSTEM cannot be reached from another account. On a build
machine an administrator has listed another account's daemon, typed into its session and read
it; other administrators' elevated daemons and SYSTEM have not yet been run.

A session of another account can show anything that account's programs print. So, for root and
for every account that attaches to someone else's session, the client never writes to your
clipboard, shows a notification only in its own status line, answers every question from that
session with no without showing it, and opens no link from it. It also shows no inline images
there: root, and an account on your list, see no pictures in a session of yours they are
attached to.

### What is written to the access log

The daemon's access log ([Security notes](security.md#the-access-log)) records:

- every change of the list as the daemon applies it (an account added, removed, given more or
  less), and the whole list each time the daemon starts;
- on Windows, an entry that is not used because Windows says its account is a group or another
  kind that is not one person's, once when the entry first appears;
- when the shared socket opens, closes or cannot be made, and why;
- every program another account connects to a session and every write it makes, with the
  account's name, and when you take its access away, why it was disconnected;
- every attach and detach of another account, root included (under the name root), with its
  account, role and session, and for a
  detach the reason, for example: it left, it was removed from the list, its role was lowered,
  the session was renamed out of its reach, someone disconnected it, its connection was lost,
  the session ended, or the daemon stopped;
- a listed account asking for something it may not have, such as a session outside its list,
  at most once a minute per connection with a count;
- another account's overview showing the screen of one of your panes, with its account, the
  session and the pane: one record when it starts looking at a pane, and at most one a minute
  while it keeps looking (looking at a pane is not attaching to it, so it adds nobody to the
  list of who is there);
- connections from accounts that are not listed, as one summary a minute at most with the
  accounts that tried most often.

Nothing your co-worker types or sees is written, and neither is anybody's typing or focus.
