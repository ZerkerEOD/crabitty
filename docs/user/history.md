# Searching what ran

Every command your panes run is kept in the audit log (a plugin that comes with Crabitty), with
where and when it ran, how it ended and, when you allow it, what it printed. This page is about
finding those commands again: in the window's **History** tab, in the terminal client, with the
command `crabitty history`, and from an AI tool. It also explains how to search the computers of
one client at a time.

[The audit log's history](audit-log.md) describes the History tab itself: a pane's commands in
order, a command's details and what redaction hides. [The SSH Manager](ssh-manager.md) describes
how to mark the computers a search may read.

## Where the history comes from

A search reads these logs:

- **This computer.** Two logs: the one of your ordinary windows, and the one of your session
  daemon, which records the panes of session windows and of sessions you attach from a terminal.
  Together they are what the History tab calls "this computer".
- **Marked computers.** Hosts you marked in the SSH Manager with **Include in history search**,
  or a whole group of them. A marked computer can be read only when Crabitty is installed there:
  what is read is the log of its session daemon, so it holds what ran in sessions there, not what
  ran in its other terminals.
- **One computer for one search.** `on:NAME` in the search line reads the computer with that SSH
  alias for that search, marked or not.

Commands you ran on another computer through a connection the terminal opened for you are also
in this computer's own log. When that connection sent command marks (see [The SSH
Manager](ssh-manager.md#command-marks)), each command you typed there has its own entry here,
labelled with the host you connected to. So you can find what you did on a client's computers
even where Crabitty is not installed, without contacting them at all.

## The History tab

Open it with the audit log's item in the status bar, or **History** or **Audit Log** in the
palette.

### What a search reads

The first line of the tab always says what a search reads. Before you type, it reads, for
example, "A search reads this computer." or "A search reads this computer and 5 marked computers
in acme." Once you search, the same line says "Searching this computer and 5 marked computers in
acme." and, after "Press Enter to change what is searched.", how the computers answered: "5
computers searched." when all of them answered, or "3 of 5 computers searched, 1 offline, 1 needs
sign-in." when some could not be read.

When "Search remote systems" is on but you have not chosen which computers yet, the line says
"Searching this computer. Remote systems are on, but no computers are chosen yet." and no other
computer is contacted.

### Changing what is searched

Before you type, that first line is selected, so Enter opens the page **What is searched**. Once
a search has results, the first result is selected instead and Enter opens it; the first line
stays above it, one press of Up away. A search without results leaves the first line selected.

Press Enter on that first line. The page **What is searched** opens, one line for each thing you
can change. Press Enter on a line for its details, then the number in front of an action.

- **Search this computer: On** (or Off). **Turn off** leaves this computer's logs out, so only
  marked computers are read.
- **Search remote systems: Off** (or On). **Turn on** adds marked computers to the search. When
  none are chosen yet, the page comes back with the line **Marked computers to search** selected,
  so that you choose a group, a tag or a computer from the lines below it; no computer is
  contacted before you have chosen. (Going back from there without choosing leaves you at an
  empty search.)
- **Marked computers to search:** the group, the tag or the computers chosen, or "none chosen".
- One line for each group and each tag that has marked computers, such as "acme: 5 marked
  computers". **Search these computers** chooses that group or tag and turns **Search remote
  systems** on.
- One line for each marked computer, with its group, its environment and how it stands, such as
  "[x] web1 · acme · prod: 12 results", "[ ] db1 · acme: left out" or "[ ] db2 · other: not in
  this search". A computer that could not be read has no box: its line ends with the reason.

The actions on a computer's line are **Leave out of this search** (or **Include in this
search**), **Search only this computer** (it reads that computer alone and turns **Search this
computer** off), **Try again** when it could not be read, **Sign in to
NAME…** when it needs sign-in, and **Accept the new audit key** when its audit key changed. Each
action takes you back to your search, run again, except **Turn on** while nothing is chosen, as
said above.

The two switches start from the audit log's settings **Search this computer by default** (on)
and **Search remote systems by default** (off), on the Plugins page. What you change on this page
holds for that tab until you close it.

### One group at a time

Remote systems are searched one group, one tag or one set of chosen computers at a time. The
words you search for are sent to every computer that is read: choosing one client's group keeps
your search for that client away from another client's machines. To search every marked
computer at once, type `on:remote`.

### How a computer stands

Each marked computer in the search shows one of these:

| What it says | What it means |
|---|---|
| "12 results" | It answered; that many of its commands match. |
| "not read yet" | Nothing has asked it yet (the page was opened before a search). |
| "Connecting…" | It is being contacted. |
| "Offline: web1 did not answer within 8 seconds." | No answer in time. |
| "Offline: web1 could not be reached." | The connection was refused or the name was not found. |
| "Needs sign-in: web1 asks for a password or a key that is not loaded." | Use **Sign in to web1…**. |
| "Needs sign-in: the SSH host key of web1 is not known yet. Connect to it once to check the key." | ssh does not know this host yet. |
| "The SSH host key of web1 has changed, so it was not contacted." | Check the host before you connect to it. |
| "No Crabitty there: web1 has no Crabitty session daemon, so it keeps no audit log." | Crabitty is not installed there. |
| "Too old: Crabitty on web1 is too old to share its audit log; update it." | |
| "Only an administrator connection can read the audit log of web1." | The connection may not read the log. A computer that runs an older Crabitty also answers this way when its audit log is only switched off. |
| "web1 could not be read." | Any other failure. |

A computer is contacted only when you search and the search line has not changed for a moment.
It is contacted without any password prompt, with ssh in batch mode, and given 8 seconds: a
computer that would ask for a password, a passphrase or a host key check is listed "needs
sign-in" and left out. **Sign in to NAME…** opens the ordinary connection, which may ask for your
password; the searches after it use that connection while it lasts. On Windows only a computer
that signs in with a key can be searched: there a computer that needs sign-in offers no **Sign
in** action, and its details say "Windows can only search computers that sign in with a key. Add
a key with the SSH Manager, then try again."

A computer that failed is not contacted again for two minutes unless you choose **Try again**.
At most six computers are contacted at a time, and one search reads at most 512.

Reading a computer leaves a record of your reading in that computer's own log, and may start its
session daemon, which stops again by itself when idle.

### Results

The rows of this computer come first; the rows of marked computers join them as they answer. A
row read from a marked computer carries its name. A row of this computer that ran over a
connection the terminal opened carries a badge such as "web1 via ssh". When the same command is
in this computer's log and in that computer's own log (the command, its exit status and folder
are the same and the two starts are at most two seconds apart), it is shown once, and its
details say "Also recorded on this computer."

## The words of a search

Every plain word must match the command line, its folder, the host, the account, the session
name or the window or tab title, in any case. These words narrow the search or choose what is
read; put them anywhere in the line:

| Word | Example | Finds or reads |
|---|---|---|
| `exit:` | `exit:fail`, `exit:ok`, `exit:2` | commands that failed, succeeded, or ended with that status |
| `host:` | `host:web1` | commands whose host contains `web1`, or that ran over a connection to `web1` |
| `user:` | `user:alice` | commands run by an account whose name contains `alice` |
| `session:`, `window:`, `tab:` | `session:work` | commands in that session, window or tab |
| `elevated` | `elevated` | commands that ran as root or another account, or asked to |
| `running` | `running` | commands still running |
| `out:` | `out:error` | commands whose stored output contains `error` (slower) |
| `since:`, `before:` | `since:2h`, `before:2026-12-01` | commands started after (or before) that time: minutes, hours or days ago, or the start of a day, local time |
| `via:` | `via:web1` | commands run over a connection the terminal opened to `web1` |
| `group:` | `group:acme` | commands run over a connection the terminal opened to a host of group `acme` |
| `on:here` | `on:here make` | reads only the log of this computer's windows |
| `on:service` | `on:service make` | reads only the session daemon's log (`on:sessions` means the same) |
| `on:local` | `on:local make` | reads both logs of this computer |
| `on:remote` | `on:remote make` | reads every marked computer |
| `on:NAME` | `on:proxmox make` | reads the computer with that SSH alias, for this search only |
| `on:group:` | `on:group:acme reboot` | keeps the commands this computer ran on acme's hosts; with **Search remote systems** on (or with `on:remote`), also reads acme's marked computers |
| `on:tag:` | `on:tag:dns dig` | the same for the hosts with that tag |
| `on:env:` | `on:env:prod deploy` | the same for the hosts of that environment (prod, stage or lab) |
| `skip:` | `on:group:acme skip:web3` | leaves that computer out of this search |

Double quotes keep spaces together: `"make test"`, `host:"my box"`. A word with a key the list
does not know (`foo:bar`) is searched as it is written. An `on:` word other than a group, tag or
environment decides on its own what is read: the two switches are then not used.

A group, tag or environment matches the hosts of the SSH Manager by name, whole and without
regard to case, never as a pattern. One that names nothing says so ("No group called acme in the
SSH Manager.") and reads nothing; it never falls back to every host. For this computer's logs a
host counts by its SSH alias, its HostName, the machine name it gave when it was last read, and
the host a connection was made to.

## Searching one client's computers

Say a client has five servers and you want to find who restarted a service on them.

1. In the SSH Manager (**SSH: Manage hosts**), give each of the five hosts the same **Group**,
   for example `acme`.
2. Run **SSH: Include a group in history search…** and choose `acme`, or switch on **Include
   every host in group acme in history search** in one host's form.
3. In the History tab, type `on:group:acme systemctl restart`.

With **Search remote systems** off, this finds what this computer recorded of your work on those
hosts: the commands you typed there through a connection with command marks, each with the host
it ran on. A note under the results says how to read the computers themselves too. Turn **Search
remote systems** on (or add `on:remote`) and the search also reads each of the five computers
that has Crabitty installed and answers without a password: what ran in sessions there, by you or
by anyone else with a session there.

## The command `crabitty history`

The same search runs from a terminal or a script, on Linux, macOS and Windows. It reads the logs
itself and changes none of them; nothing new listens for it.

```
crabitty history search [WORDS...] [OPTIONS]
crabitty history show ID [--output] [--json] [--raw-output] [-H HOST]
crabitty history pane ID [--before N] [--after N] [--output] [--json] [-H HOST]
crabitty history panes [--since WHEN] [--remote] [--no-local] [--on WHICH]... [--json] [-H HOST]
crabitty history hosts [--check] [--json]
```

- `search` lists the commands with every word, newest first. It takes the words of the History
  tab, `on:` and `skip:` included. The first column, **ID**, is what `show` and `pane` take.
- `show` gives one command: where and when it ran, who ran it, and whether the signed log vouches
  for it.
- `pane` gives the commands of the pane that ran that command, in order, around it.
- `panes` lists the panes with history, newest first.
- `hosts` lists the marked computers with their group, tags and state; `--check` contacts each.

| Option | Meaning |
|---|---|
| `--on WHICH` | `here` (the windows' log), `service` or `sessions` (the session daemon's), `group:NAME`, `tag:NAME`, `env:NAME`, a host's alias, or `remote` for every marked computer. One group, tag, environment or list of hosts at a time. A group, tag or environment keeps only the commands this computer ran on its hosts and reads its marked computers. |
| `--remote` | Read marked computers too; say which with `--on`. |
| `--local-only` | Contact nobody: a group, tag or environment then only narrows this computer's commands. |
| `--no-local` | Leave this computer out. |
| `--since WHEN`, `--before WHEN` | `30m`, `2h`, `3d` or a date such as `2026-12-01`. |
| `--limit N` | At most N rows: 50 unless given, 2000 at most. |
| `--output-text` | Look for the words in stored output as well (slower). |
| `--output` | With `show` and `pane`: add what the command printed. |
| `--json` | One JSON object a line. |
| `--raw-output` | With `show --json --output` only: the stored bytes as well, in base64. |
| `-H HOST` | Ask the sessions of `HOST`, as if the command ran there. Only that computer's sessions are read. |

`crabitty history --help` prints the same list.

A search on this computer:

```
crabitty history search exit:fail since:1d
crabitty history show w3.17 --output
```

The commands of one client's computers, including the marked ones that answer:

```
crabitty history search --on group:acme "systemctl restart"
```

Failed commands of the last day for a script, one JSON object a line:

```
crabitty history search --json exit:fail since:1d | jq -r 'select(.type == "row") | .command'
```

Each JSON line has `"v": 1` and a `type`: `row` for a command, `details`, `output`, `pane`, `host`,
`source` (how each log or computer stood), `note` (a sentence), and `end` last. Text that a
program in a pane or another computer could choose is listed by key in `untrusted`. An error is
`{"v":1,"error":{…}}`.

Exit status: 0 commands were found, 1 none, 2 the command was not written correctly, 4 nothing
could be read, 6 a computer could not be read (the rest is printed), 7 refused.

Stored output is never written raw to your terminal. It is played back in a terminal of its own
and printed as text, in colour only when you print to a terminal; every string is cleaned of
control characters. Reading stored output may ask to unlock your keyring. Without the key the
commands are shown and one sentence says why their output is not.

The window's log is read from its files. The session daemon's log is asked of the daemon when it
runs, and read from its files when it does not; a search never starts the daemon. A marked
computer is contacted as the History tab does it: never with a password prompt, 8 seconds each,
four at a time. The first time a computer is read its audit key is remembered; a changed key is
reported, and only the History tab of a window can accept it.

`--of ACCOUNT` and `-D DEVICE` are refused: the audit log is read only by its owner.

## From an AI tool

`crabitty mcp` offers three tools for the history: `history_search`, `history_show` and
`history_pane`. Without anything more they read the commands of this computer only, with no
stored output. `--history-output` adds stored output, and `--history-remote` lets the tool read
marked computers. [AI tools over MCP](mcp.md#the-history-tools) says what each gives and when
the tools are offered.

## In the terminal client

When you attach to a session from a terminal, the prefix and then `h` opens the History screen:
the same search, a pane's commands and a command's details, as in the window's tab. [Sessions
from a terminal](sessions-terminal.md#the-history-screen) describes its keys and what it cannot
do.

## What it does not do

- Commands typed after an `ssh` you type yourself get no command marks. They are kept as the
  output of that one `ssh` command, unless the computer you connect to marks its commands by itself
  (see [Commands over ssh](audit-log.md#commands-over-ssh)).
- A nested `ssh` on the other computer, `sudo -i`, `su` and tmux there stay one entry each.
- Hosts that the SSH Manager finds in a WSL distribution are never searched as marked computers.
- The list of panes you see before you type is not limited by the two switches: it lists the
  panes of every log the tab has open.
- On a marked computer, what is read is the log of its session daemon only, never of its
  ordinary windows.
