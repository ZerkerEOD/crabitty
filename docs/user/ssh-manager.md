# The SSH Manager

The SSH Manager is a plugin that comes with Crabitty. It lists the hosts of your ssh
configuration, connects to them in a new tab, and adds or edits hosts for you. Its actions are
in the palette: **SSH: Connect to…**, **SSH: Manage hosts**, **SSH: Add host** and the others
that start with "SSH:". Each host it lists is also offered in the new-tab menu.

This page is about the two settings it keeps for the history: whether a host is searched by the
[history search](history.md), and whether a connection sends it command marks. Both are off for
every host until you switch them on.

## Groups, tags and environments

Open **SSH: Manage hosts** and edit a host. Its form has **Group** (the heading the host is
listed under), **Tags** (separated by commas) and **Environment** (prod, stage or lab). These are
kept by the SSH Manager, not in your ssh configuration. The history search uses them:
`on:group:acme`, `on:tag:dns` and `on:env:prod` name the hosts that have them.

## Include in history search

A host with **Include in history search** switched on is a "marked computer": a search with
**Search remote systems** on (one group, one tag or chosen computers at a time), or with
`on:remote`, may read its audit log. The
form says: "When the history search includes remote systems, this computer is contacted without
a password prompt and your search words are sent to it."

To mark a whole group, switch on **Include every host in group acme in history search** in the
form of one of its hosts, or run **SSH: Include a group in history search…** and choose the
group. Running that action on a group that is already included asks "Take group acme out of
history search?"; hosts you included one by one stay in it.

A host in the history search shows the badge **history search** in the list. Only computers
where Crabitty is installed have a log to read; see [Searching what ran](history.md).

## Command marks

Command marks are short signals a shell sends at the start and the end of each command, which
is how the terminal knows where one command ends and the next begins. With command marks on, a
connection you open from the SSH Manager asks the shell on the host to send them for that login,
so every command you type there gets its own entry in this computer's audit log, with its exit
status and its output, labelled with the host you connected to.

**What the host sees.** To do this, ssh starts the login with one long command line instead of a
plain login. That command line is visible on the host while you are connected (for example in
`ps`), and its monitoring or auditing may record it. It names no secret and writes no file there,
but it can look unusual to a client's security tools. Switch command marks on only for hosts
where that is acceptable. The host's startup files run as usual. Because ssh is given a command,
the host may not show its message of the day or its "Last login" line.

The form's **Command marks** has four choices:

- **As the group** (the default): on only when the host's group sends command marks.
- **On**: always for this host.
- **Off**: never.
- **Windows (PowerShell)**: for a Windows server whose ssh starts PowerShell.

To switch them on for a whole group, use **Send command marks to every host in group acme** in a
host's form, or run **SSH: Send command marks to a group…**. Hosts whose **Command marks** is set
to **On** keep them when the group's are switched off. A host that sends command marks shows the
badge **command marks** in the list.

### Which shells get them

The host's login shell decides:

- **bash 4 or later, zsh and fish** get command marks.
- **A Windows server** gets them when its **Command marks** is set to **Windows (PowerShell)**.
  Without that choice, a Windows server does not accept the marks (see below).
- **Any other shell** (sh, dash, ksh, tcsh, and bash older than 4, such as the `/bin/bash` that
  comes with macOS) gets a normal login. Its commands are not marked, so entries are cut at each
  Enter instead, as they are for every connection without command marks.

Cutting at each Enter needs the audit log's setting **Store output of panes without shell
integration**, which is on unless you switched it off. Only the moment you pressed Enter is used:
your keys are not recorded, though what the host echoes back is part of its output.

**zsh.** To keep its own start out of the host's shell history, zsh is started with the option
that leaves out lines typed with a leading space. Unless your own zsh files set that option, it
stays on for that login: commands you type with a leading space are not kept in the host's
history. If your files switch it off, one long line of the start is kept in that host's history.

### When command marks are not sent

A connection goes without command marks, as a plain `ssh`, when:

- the host's ssh settings do not allow a command at login: `RemoteCommand`, `RequestTTY no`, a
  `SessionType` other than the default, `StdinNull` or `ForkAfterAuthentication`. The SSH
  Manager's log says which setting it was.
- your ssh configuration has `Match exec` lines and you decline the question "Run the Match exec
  commands?" (checking the host's settings runs those commands);
- you open the host from the new-tab menu and the SSH Manager could not check its settings
  beforehand: it checks at most 32 such hosts each time it reads your configuration, and none
  when the configuration has `Match exec` lines;
- the host comes from a WSL distribution: such hosts never get command marks and are never in
  the history search;
- shell integration is switched off (`shell_integration.enabled = false`);
- the pane is in a session window of another computer or another account, or of a session daemon
  older than this terminal;
- you type `ssh` yourself in a pane. Only connections opened by the SSH Manager, from the palette,
  its list or its entries in the new-tab menu, send command marks.

### When the host does not accept them

If the command on the host ends with an error within three seconds, before any mark has come,
the pane stays open and says "The host did not accept the command marks. Press Enter to
connect without command marks or another key to close." Enter connects to the host again in the
same place without them.

A host set to **As the group** is then set to connect without command marks from then on; its
form shows **Off**. Choose **As the group** or **On** to try again. A host set to **On** or
**Windows (PowerShell)** keeps its setting, and you are told once: "Command marks did not work on
web1. Set Command marks to Off for it to connect without them."

This is not done when ssh itself fails: a host that is down, a name that is not found, a key or
password that is refused, or a connection you give up at the password prompt ends as any ssh
does, and the host's setting stays as it is. A device that refuses every command at login
(some network equipment does) looks like that too, so set **Command marks** to **Off** for it
yourself.

### Panes started again

A pane is never started again with command marks. When a restored window, a layout file or a
session starts an SSH Manager connection again, it connects without command marks; it
still knows which host it is connected to while the SSH Manager lists that host. A session that
is resurrected after the daemon stopped comes back with a shell and a line that says what ran
there, not with the connection. A window that becomes a session, and a live upgrade of the
session daemon, keep a connection as it was.

### What is recorded

[Commands over ssh](audit-log.md#commands-over-ssh) describes what the audit log keeps for such a
connection. In short: the host you connected to is what this terminal knows; the command, its
folder, its exit status and its output are what the host reports, and a host can forge them.
