# The audit log's history

The audit log (a plugin that comes with Crabitty) keeps a signed record of every command your panes
run, with what each command printed. Its **History** tab lets you find a command across every
pane, see one pane's commands in order with their output, and read one command's details. It
reads the same way the log of your session daemon, and the log of another computer
you reach over ssh. [Searching what ran](history.md) explains which computers a search reads,
how to search the computers of one client, and the same search from a terminal, the terminal
client and an AI tool.

## Opening it

- Click the audit log's item in the status bar, or run **Audit Log** from the palette. Both open the
  History tab of the window. **History** in the palette does the same.
- **Audit Log: Open the Record List** opens the list of every record, with its **Filter…**,
  **Verify**, **Export…** and **Export with output…** buttons, as before.
- A window that cannot show this kind of tab opens the record list instead.

## Finding a command

The first line of the tab says what a search reads, for example "A search reads this
computer."; Enter on it lets you change that (see [Searching what ran](history.md#the-history-tab)).
Below it, the tab opens on an empty search: one line per pane that ran commands, the most recent first,
with how many commands it ran and when the last one started. A pane is named by its session, or
by its window and tab title, then its number. A pane running a command now is marked
**running**. After the panes come the other computers you added, then **Read another computer's
audit log…**.

Type to search. Every word must match the command line, its folder, the host, the account, the
session name or the window or tab title, in any case. These words narrow the search; put them
anywhere in the line:

| Word | Finds |
|---|---|
| `exit:ok`, `exit:fail`, `exit:2` | commands that succeeded, failed, or ended with that status |
| `host:web1` | commands whose host name contains `web1`, or that ran over a connection the terminal opened to `web1` |
| `user:alice` | commands run by an account whose name contains `alice` |
| `session:work`, `window:main`, `tab:build` | commands in that session, window or tab |
| `elevated` | commands that ran as root or another account, or asked to (sudo and the like) |
| `running` | commands still running |
| `out:error` | commands whose stored output contains `error` (slower: the line at the bottom says "Still searching…" while it reads) |
| `on:here`, `on:service`, `on:proxmox` | only this computer's windows' log, the daemon's, or that computer's |
| `on:group:acme`, `on:tag:dns`, `on:env:prod`, `on:remote`, `skip:web3` | the hosts of a group, tag or environment of the SSH Manager, every marked computer, or all but one (see [The words of a search](history.md#the-words-of-a-search)) |
| `via:web1`, `group:acme` | commands run over a connection the terminal opened to `web1`, or to a host of group `acme` |
| `since:30m`, `since:2h`, `since:3d`, `since:2026-11-28` | commands started after that (minutes, hours or days ago, or the start of that day, local time) |
| `before:…` | the same, before that time |

Double quotes keep spaces together: `"make test"`, `host:"my box"`. A word with a key the list
does not know (`foo:bar`) is searched as it is written.

Each result shows the command, then where it ran (session, window and tab, pane, host, account),
when, and its folder (or, for an `out:` search, the line of output that matched).

## A pane's play-by-play

Enter (or a double click) on a result opens that pane's commands in order, scrolled to that
command; on a pane's line it opens the pane's newest commands. Each command shows its start time,
the command line, its exit status when it failed, how long it took, and what it printed, in the
colours it printed them, at the width the pane had then. Scroll up for earlier commands.

What you may see in place of output:

- "The command wrote nothing."
- "Not stored: storing output was off, or this terminal cannot pass it on." (**Store command
  output** is off in the plugin's settings, or the terminal that ran the command could not pass
  its output on.)
- "Stored, but it cannot be read: its key is not in the keyring." Stored output is encrypted with
  a key in your system keyring; without that key it cannot be read.
- "The output was removed on <date> after the time set for keeping it."
- "··· 3.0 MiB not stored ···" between the start and the end of a long output: the middle was
  not kept (see **Output kept per command** in the plugin's settings). The same line marks output
  the terminal could not keep up with.
- "(a full-screen program was running: its screen is not shown)" after a program such as vim or
  htop.
- "Output not shown here: open the command's details." when a page holds too much output.

A command still running is the last one, marked **running**; its output so far is shown for this
window's own panes, and when it has ended for the others. A command that has just ended can stay
marked **running** for about two seconds (in a session window, a little longer), or until the
next command starts: its stored output waits for the next command line (see **What redaction
cannot see**).

## A command's details

Enter (or a double click) on a command shows its details: the command, when it started and ended,
how long it took, its exit status, its folder, host, account, session, window and tab, whether it
ran elevated, who typed it, what redaction hid, a summary of its output, and its place in the log
with whether that place is signed: "Verified: signed by this computer's audit key", "Not signed
yet" (the next checkpoint will cover it), or "Could not be verified: …".

Press the number in front of an action:

1. **Show this pane's history**: that pane's commands, at this one.
2. **Search this folder**, **Search this host**, **Search this session**, **Search this account**:
   a search with that word filled in (each only when the command has that fact).

## Your sessions and other computers

Panes of session windows are recorded by the audit log of the daemon, not by
the window's. The History tab reads that log too: its panes and commands are listed with the
others, marked **session daemon**.

In a session window, **Audit Log: Open the Record List** lists the daemon's records
with the window's own, in one list by time, the daemon's marked **session daemon**: the
commands of session panes, the start and stop of their recordings, and everything else that log
holds. While they load, the first line says "Loading the session daemon's
records…" and the window's own records are listed already; when they cannot be read, the first
line says "The session daemon's records are not shown." with the reason under it.
The filter applies to both logs; a pane number is a pane of either log, and each row says which
log it is from. **Details** on a daemon row asks the daemon for the record and says whether it
checks out against the daemon's audit key. **Verify** checks the window's log, then shows the
daemon's own check of its log. **Export…** and **Export with output…** write the window's log,
then the daemon's log after a line that marks it as the daemon's; the daemon's
stored output is not in the file. The notice says when the daemon's records could not be read
(the file then holds the window's log only), and when its oldest records did not fit in 64 MiB.
`crab audit verify FILE` checks both parts of such a file. Other computers' logs are not in the
record list: read them in the History tab.

**Audit Log: Record This Pane (on/off)** works in a session window too. The session daemon records the pane's output, in its own log and its own recordings folder, with the same
rules as in an ordinary window: secrets the rules recognise are hidden before anything is
written, input is never recorded, a recording keeps nothing past its size limit, and it ends
when the pane closes or when the daemon stops. A recording goes on while no window
shows the pane. The status item of a session window turns into a red dot in a ring while the
daemon records for that window, and holding the pointer over it says how many panes, also those
switched on from another window. It
cannot be switched from a window that shows a session of another computer or of another account,
from a window attached read-only, or for a pane that mirrors a tmux session; the message says
which.

To read the audit log of computers you connect to with ssh every time you search, mark them in the
SSH Manager and switch on **Search remote systems**: [Searching what ran](history.md) explains
how. To read one computer for one search, type `on:` and its SSH alias in the search line, run
**Audit Log: Read Another Computer's Log…** from the palette, or open **Read another computer's
audit log…** in the tab and press Enter, then 1. Type the computer's SSH alias, as your ssh
configuration names it. The tab then searches `on:` that alias, and its panes and commands are
listed with yours, marked with its name. This works when Crabitty is installed on that computer:
what you read is the log of its session daemon, so it holds only what ran in sessions of the
daemon there, not what ran in its other terminals. Reading may start that session daemon, which
stops again by itself when idle, and leaves a record of your reading in that computer's log.

The first time you read a computer's log, its audit key is remembered. If that key changes later,
the computer's line says "The audit key of proxmox has changed." and its commands no longer read
as verified; the action **Accept the new audit key** remembers the new one. Only that key is kept
on disk, with the machine name the computer gave: what you read from another computer stays in
memory while the tab is open. The list of computers you added this way is not kept either: add
them again after a restart, or mark them in the SSH Manager.

When a computer cannot be read, its line says why, for example "proxmox has no Crabitty session
daemon, so it keeps no audit log." or "Only an administrator connection can read the audit log
of proxmox." Its details offer **Stop reading this computer**.

## Commands over ssh

### Connections the SSH Manager opens

When the SSH Manager connects you to a host, the terminal starts the `ssh` itself, so it knows
which host you asked for. Every command recorded in that pane carries that fact, and its rows show
a badge such as **web1 via ssh**, in the record list and in the History tab. The command's details
keep what the terminal knows apart from what the host says:

- **Known to this terminal**: for example "Connected with ssh to web1 (deploy@10.0.0.5:22,
  through bastion) from the SSH Manager. Command marks: sent to the host." The part in brackets is
  where ssh's own settings said it would connect, and the jump host when there is one; a host from
  a WSL distribution reads "Connected with ssh in WSL (Ubuntu) to web1". The last sentence is one
  of "Command marks: sent to the host.", "Command marks: not sent; entries are cut at each
  Enter." and "Command marks: not sent."
- **Reported by the host (it can forge these)**: "Host, folder, command, exit status and output."
  These come from the computer at the other end. A host that wants to can send a false command
  line or exit status inside a correctly labelled entry.

With command marks (see [The SSH Manager](ssh-manager.md#command-marks)), each command you type on
the host is its own entry, with its exit status and output. Without them, a new entry starts each
time you press Enter (while **Store output of panes without shell integration** is on, as it is
unless you switched it off). Either way, what the host prints between commands is kept too, so a host
cannot hide output by sending false marks; when more than 20 commands start in one second, they
are not followed as commands and their output is kept as it comes, with a note in the log that
commands were lost. The account a command ran as on the host is not recorded, and `elevated`
finds such a command only when its own line asks for it (`sudo …`).

`via:web1` and `group:acme` in the History tab find the commands of these connections; `host:web1`
finds them too.

### An `ssh` you type yourself

An `ssh` typed at a prompt sends no command marks. What you do on the other computer is the
output of that one `ssh` command, unless the shell there marks its commands by itself (fish 4
does, and so does a shell whose startup files load shell integration of this kind). Then each of its commands is
listed after the `ssh` command, with a badge such as **inside ssh web1** (the first nine
characters of the command it ran inside) and a **Ran inside** field in its details, and the `ssh`
command keeps its own end and exit status.

This needs shell integration in your local shell: bash, zsh and fish with `jobs.enabled` on (the
default), or PowerShell. A PowerShell pane taken over by a live upgrade of the session daemon, or
by a window that became a session, loses this until it is started again. Without it, the other
computer's commands are recorded as the pane's own, and the `ssh` command's entry ends at the
first of them.

### Still one entry

Inside a connection, these stay one entry each, with everything that happened in them as their
output: an `ssh` from that host to a further one, `sudo -i`, `su`, and tmux on the host.

## What redaction hides, and what it cannot

Before anything reaches the disk, the audit log hides the secrets its rules recognise: a value
after a name such as `PASSWORD=` or `--token`, a password in a link, an `Authorization` header,
a private key, and the shapes of the tokens of common services. Each is replaced by a marker
such as `[REDACTED:env-assignment]`, which names the rule and never the secret. This applies to
command lines, to stored output and to recordings.

- Output is checked as you would read it on the screen. The terminal's own escape sequences
  (colours, the marks your shell sets around each prompt, the folder it reports) are skipped
  wherever they fall, and so is the way the output was split while it arrived.
- A line is held until it ends, so the rules see it whole. A recording still replays each piece
  at the time it was printed, and keeps the escape sequences, so it looks as it did; only the
  characters of a secret are left out.
- When the rules recognise a value, pieces of it four characters or longer are hidden too where
  they stand nearby without their name. In a recording they become `*`, one for each byte, in
  what was recorded since the last command started and in what follows for ten seconds. In
  stored output they are hidden when the next command line, run within two seconds, shows the
  whole value.
- A recording leaves out what a program writes to your clipboard.

### What redaction cannot see

A secret is recognised by its shape, or by the name in front of it, such as `PASSWORD=`. Text
where the name is missing is not recognised: a value a program prints on its own, or a password
typed before its prompt appeared, which the shell then shows as a command.

### Keys a program echoes

On Linux and macOS, the terminal's echo of keys you type or paste into a program that reads them
with echo on (such as `cat`, or a password typed before its prompt appears) is left out of
recordings and of stored command output. The screen still shows it. This happens only while a
recording or stored output is on: keys typed before either was switched on can still appear.

What a program draws itself is its own output and is recorded: the line editor of a shell,
editors, interactive interpreters and finders show what you type by drawing it, not through the
terminal's echo. A line typed into a shell without a line editor, between its prompt and the
start of the command, is kept too, because that is the command line the audit log records.

The echo can be kept, and so recorded, when:

- it comes more than a second after the keys, or after more than 16 KiB of other output; or,
  once it has started, more than a second or 4 KiB of other output passes before the rest of it;
- it belongs to one paste of more than 64 KiB (the part beyond 64 KiB);
- the program's output breaks it off within its first 16 characters, before it is recognised
  (unless it follows straight on from the echo of keys sent just before);
- the system dropped part of it (macOS does this with a long paste when output is not read as
  fast as it comes): where the echo goes on after a dropped part, its first few characters
  (usually at most three) can be kept, until four of them have come in a row, and more where
  many parts were dropped and the lines of the paste begin alike;
- it is written by a terminal on another computer (over `ssh`, `docker exec`, WSL, or in an
  adopted tmux session), because there the echo is part of what that computer sends;
- the program runs on Windows: the system does not mark which output is echo, so keys a program
  reads with echo on stay in recordings there.

On macOS, while a recording or stored output is on, a paste is written to the program 256
characters at a time, each piece once the echo of the piece before it has been read, so that the
system has no reason to drop echo. A paste does not arrive noticeably later: the terminal echoes
each piece as the program takes it, and the next piece follows as soon as the screen has read
that echo. If the echo of a piece has not come after a fifth of a second (a program whose echo
does not look as expected), the rest of that paste is written at once, as before. On a macOS
build machine this held for every piece of a 10 KiB paste, and none of its echo was dropped.

The terminal may echo a long paste a few characters at a time, with the program's own output in
between and even inside a line; the echo is followed through those pieces. Where a line's end
from the echo and one from the program stand side by side, either may be the one left out: the
characters are the same. Output a program prints between pieces of the echo can lose a few
characters in what is stored when it begins with exactly the characters typed next. A long paste
into a program that prints the same text straight back, as `cat` does, can lose a few characters
of the program's copy in what is stored, or keep a few of the echo: where the terminal breaks its
echo off inside a line and the program's copy follows, the two are the same characters and
nothing tells them apart. `[plugins] hide_typed_echo = false` turns this off. A plugin cannot
switch it off for itself.

This has run on the project's Linux and macOS build machines, on real terminals: a password
typed ahead of its prompt, `cat`, a program that draws its keys itself, a shell line, and a
paste of 10 KiB into a program that answers every line, which left nothing of the paste in the
recording (twenty times in a row on Linux). In one run macOS dropped one part of the paste's
echo: the recording then held every answer and at most 32 characters of the paste.

### Pieces of a secret on the screen

Where the echo is not left out, keys you type while a program is still running are shown by the
terminal as you type them, but only in part: keys that came while the program had their display
switched off, as a password prompt does, are never shown. A secret typed this way can stand on
the screen in pieces, without its name. Those pieces are hidden only when the whole line is
recognised soon after, as it is when the shell then shows the line you typed:

- in stored output, when that line is run within two seconds of the end of the program that was
  running;
- in a recording, when the pieces were recorded since the last command started, within the last
  4 MiB of the recording, or within ten seconds after the line was recognised;
- never for a piece shorter than four characters.

### Other limits

- Redaction is best effort. A secret its rules do not recognise is stored and shown.
- It looks at one line at a time. A secret split across two lines, drawn out of order with
  cursor movement, or corrected with backspace may not be recognised. A line longer than 4 KiB
  is checked 4 KiB at a time.
- When the terminal kept only the start and the end of a long output, or could not keep up
  with it, what comes after the gap is checked on its own.
- It guards against accidents, not against a program that wants a secret stored: a program can
  always print a secret in a form no rule recognises, for example one character per line.

What you can do: wait for the prompt before you type a line that holds a secret, and check
recordings with `crab audit scan-recordings` and a `--pattern` of your own that matches the
secret's shape (below).

Recordings made by earlier versions were checked in pieces as the output arrived, with the
terminal's escape sequences still in them. The shell's own escape sequences, or a pause while
a line was printed, could split a secret so that no rule saw it whole, and then the secret was
written to the recording. To find such recordings, run:

```
crab audit scan-recordings
```

With no folder named, it reads both of the audit log's data folders: the one that holds what your
windows recorded and the one that holds what the daemon recorded ([crab](crab.md) lists them). It
reads every recording there, checks it with today's rules, and
prints the file and line numbers where it finds text that a rule matches and that is not hidden,
with the rule's name. It never prints that text, and it changes nothing. Add `--pattern` before
each of your own redaction patterns to check those too. What you do with a recording it names is
up to you: recordings are files beside the log, not part of its signed chain, so the log still
verifies without them.

## What it does not do

- Nothing in the tab shows a secret the audit log hid: command lines and output are shown as they
  were stored, after redaction. Redaction is best effort; a secret its rules do not recognise is
  stored and shown.
- A plain `ssh` in a pane records nothing on the other computer. Only sessions of the session
  daemon there are recorded.
- A pane of another computer that is still running shows its output only when the command ends,
  and a remote log is read again when you search or open a pane ten seconds or more after the
  last time.
