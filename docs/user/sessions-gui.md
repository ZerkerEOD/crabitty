# Sessions in the GUI

A session can be shown in a GUI window instead of a terminal. A **session window** shows one
session: its tabs, splits and tray belong to the session daemon, so every change you make (split,
close, zoom, rename, park) is made in the session and every other client sees it. Local tabs and
session tabs never mix in one window.

Use a session when you want the shells to outlive the window. Closing a window asks what to do
with its programs; see [Closing a window](#closing-a-window).

## Opening a session window

- From the new-tab menu (the arrow next to the new-tab button): "New Session…" asks for a name
  and opens a new session, "Sessions…" lists the sessions you can attach to, and "Overview…"
  shows every window, session, tab and pane with a preview (see [The overview](#the-overview)).
- From any terminal: `crabitty attach -t work --window`, or `crabitty new -s work --window`.
  Add `-H HOST` for a session on another machine.
- From the in-terminal client, when it runs in a Crabitty window on this machine: the prefix
  (`Ctrl+B`), then `w`. The session opens in a session window and the client detaches (see
  [Sessions from a terminal](sessions-terminal.md)).
- From the command palette:
  - "Sessions: Attach…" lists the local daemon's sessions. Pick one to open it in a new window,
    or pick "New session…".
  - "Sessions: New…" asks for a name (leave it empty to let the daemon choose) and opens a new
    session of the local daemon.
  - "Sessions on Host…" asks for an SSH alias, then lists that host's sessions the same way.

  `open_palette:sessions`, `open_palette:session_new` and `open_palette:session_hosts` open them
  directly from a key binding.
- From a link: Ctrl+click a `crabitty://session/<alias>` link (the modifier is
  `links.modifier`). Crabitty always asks first, whatever `links.confirm` says: "List the
  sessions on the SSH host “<alias>”? This connects to that host with ssh." On yes it lists that
  host's sessions; opening one is a further pick. A link whose alias is not a valid SSH alias is
  refused.
- From the SSH manager plugin: "SSH: Attach sessions on…" on a host opens a tab that runs
  `crabitty attach -H <alias> --window`.

Session-window actions: "Detach This Window (Its Programs Keep Running)" (`session_detach`,
`Ctrl+Shift+X`, also "Detach Session" in the pane's right-click menu), "Kill This Session…"
(`session_kill`, asks first) and "Follow or Unfollow the Session's View" (`session_follow`: with
an independent view you look around without moving the others). In a session window, "Sessions:
Attach…" also offers these, and "Size policy: smallest", "active" and "largest" for the session.
Detaching closes the window and leaves the session running; attach again to get it back, or
find it in the overview. "Detach Pane" and "Detach Tab" make one pane or one tab a session of its
own, and "End All Sessions…" ends every session (see [Closing a window](#closing-a-window)).

Each session in "Sessions…" says how long it has been idle ("idle for 3 hours": no typing, no
output, no attach or detach), or "running" when a program other than the shell runs in one of
its panes or Crabitty cannot tell. Sessions are never ended on their own, so sessions you leave
behind add up. When at least one listed session is detached and runs no program, the list
offers "End Idle Sessions…": it asks once, naming the sessions, and ends them; Cancel is the
default. The palette action "End Idle Sessions…" (`session_end_idle`) does the same for the
local daemon's sessions. A session that gains a client or starts a program before you answer is
kept, and the banner says why. A program in the background of a shell (started with `&`) does
not count as running and ends with its session.

An ordinary window can become a session without restarting anything in it, on Linux, macOS and
Windows. "Make This
Window a Session" (`session_promote`, also in the new-tab menu) moves the window's running
programs into a new session of the daemon and keeps the window open as that session's window.
"Detach This Window" (in the new-tab menu; in the palette with "(Its Programs Keep Running)")
does the same in an ordinary window and then closes the window. The programs are not
interrupted, and keys typed meanwhile arrive afterwards. While the banner says "Detaching…" or
"Making this window a session…", choose the same entry again to stop. If it cannot be done, the
window stays as it was and a banner says why.

On Windows a window can become a session only if its panes were started by the helper program
installed beside Crabitty (each pane is kept by one, so that it can move to the daemon);
otherwise the window says so and stays as it is. On macOS and Windows a window becoming a
session has run on the project's build machines, not yet on a person's own computer.

Every ordinary window has a name from the moment it opens (`<profile>-<number>`, for example
`default-1`). The window shows it where a session window shows its session's name, and
"Sessions…" lists the open windows that are not sessions yet under their names, with their
tabs and panes (this one as "this window, not a session yet", the others as "open window, not
a session yet"); picking one makes it a session where it is. The name becomes the session's
name. "Rename This Window or Its Session…" (`rename_window`) changes it beforehand; in a session
window the same action renames the session. From a terminal, `crabitty ls` lists these windows,
`crabitty promote -t NAME` makes one a session and `crabitty attach -t NAME` makes it a session
and attaches to it (see [Sessions from a terminal](sessions-terminal.md)).
`crabitty attach -t NAME --window` with the name of such a window, when no session has that
name, makes the window a session where it is and brings it to the front instead of opening a
second window.

A session made from the window itself (Detach in the close question, "Detach This Window", "Make
This Window a Session", or `sessions.on_close = "detach"`) is named after the folder of the
active pane instead: a window in `~/work/api` becomes the session `api`. Characters other than
letters, digits, `.`, `_` and `-` become `-`, and the name is cut to 48 characters. If another
open window or a session already has that name, a number is added (`api-2`). The window's own
name is used when the folder is your home folder or `/`, when no folder is known, or when you
renamed the window: a name you gave wins. `crabitty promote`, `crabitty attach -t` and the
Sessions list keep using the window's name, or the one you give with `--name`.

## The overview

"Overview…" (`open_overview`, `Ctrl+Shift+Space`, also in the new-tab menu and the command
palette) fills the window with a tree of everything you can go to, and a live preview of the
selected pane on the right. Your panes keep running underneath and are not resized; nothing you
type reaches them while the overview is open.

The tree lists:

- "Windows here": this application's windows, their tabs and panes, and their parked panes. A
  window that shows a session is listed under that session's daemon instead, once the
  daemon's sessions are listed.
- "Sessions on this computer": the daemon's sessions, with their tabs, panes and parked panes.
  A session that a window shows is listed once, under its daemon, and the row says where it is
  shown (see below). The daemon is never started just to show the overview: when it is not
  running, the overview says so. The last row, "End all sessions…", ends every session of this
  computer (see [Ending every session](#ending-every-session)); it is there only while a
  session runs.
- Hosts you reach over SSH, paired hosts and other accounts' sessions. They stay closed and are
  contacted only when you open them, because SSH may ask for a password. A host whose sessions
  could not be listed says why and is not asked again until you press `Ctrl+R` or open it
  again.
- "Another host…" asks for an SSH alias and adds that host. "Another account…" asks for an
  account that shares its sessions with you.

When the overview opens, the rows of this computer's sessions are open as far as
`overview.expand` says (Settings, Overview, "Rows open at first"): `all` (the default) shows
every session with its tabs and their panes, `sessions` shows each session with its tabs only,
and `none` shows the sessions alone.

```toml
[overview]
expand = "all"       # "all", "sessions" or "none"
enter = "window"     # what Enter does: "window" or "here" (see the keys below)
```

A row you open or close yourself stays that way the next time you open the overview, in any
window, until the application quits.

Each session row says where the session is shown, after its name:

| Words | Meaning |
|---|---|
| this window | the window the overview is open in shows it |
| another window | another window of this application shows it |
| open in 2 other clients: window, terminal client | a window of another program, a terminal client, a phone or a program shows it |
| detached | nothing shows it |

Other words on a row keep their meaning: "running" (a program other than the shell runs),
"parked", "ended", "read-only", "tmux" and "saved" (a session the daemon kept after a restart,
which runs nowhere until it is started again).

Keys:

| Key | What it does |
|---|---|
| Enter | Goes to where the row is shown, or opens it in a window of its own (see below) |
| Shift+Enter | Brings the row into this window (see [Bringing a session, tab or pane here](#bringing-a-session-tab-or-pane-here)) |
| Space, while the filter is empty | Brings the row into this window, as Shift+Enter does |
| Delete (on a Mac, Command+Backspace) | Ends the session, or closes the pane, tab or window, after the usual question |
| F2 | Renames the session or the tab (a pane's row renames its tab) |
| Right-click | A menu of what can be done with the row: Go There, Bring Here, Bring Here as a Tab (a pane's row), Rename…, Detach, End…; what cannot be done is greyed out |
| `?` | Shows or hides the list of every key ("Keys of the overview") |
| Typing | Filters the tree; the windows, sessions and tabs around a match stay visible |
| Backspace | Removes the filter's last character |
| Up, Down, Page Up, Page Down, Home, End | Move the selection |
| Right, Tab | Opens the selected row, or goes to its first row |
| Left | Closes the selected row, or goes to the row it belongs to |
| `Ctrl+R` | Asks every listed host again |
| Esc | Hides the list of keys, then clears the filter, then closes the overview |

`overview.enter = "here"` swaps Enter and Shift+Enter: Enter brings the row here, Shift+Enter
goes to it. Two lines at the bottom of the overview repeat the main keys, and they stay while a
message is shown there.

A click selects a row, a double click goes there, and the wheel scrolls the tree. While the
overview is open the only other keys that work are the ones bound to `open_overview` (closes
it), `new_window`, `close_window`, `quit`, `toggle_fullscreen` and `open_settings`.

Enter on:

- a pane, tab or window of this window or another window here: that window comes to the front
  with that tab and pane in focus;
- a parked pane: its window comes to the front and the pane is restored beside the focused one;
- a session, tab or pane of a session that a window here shows: that window comes to the front
  and focuses the pane (a read-only window only moves its own view);
- a session that a window of another Crabitty program shows (another instance, started with
  its own `--config`, for example): the daemon asks that window to come forward with that tab
  and pane, and the overview says "Asked the other window to come forward." When no such window
  can be raised within a few seconds, a new window opens here instead (see below for when a
  window asked to come forward may stay behind);
- a session that no window here shows: it opens in a new session window, which focuses that
  pane (or restores that parked pane) once the session has arrived. When the session is also
  open somewhere else, the new window says where, for example "Also open in: the terminal
  client on this computer, a phone."

A window that is asked to come forward (another window of this application, or another
Crabitty program's) is given the right to take the focus from the window you pressed Enter in.
Whether it really comes to the front is the system's decision:

- **Wayland**: the compositor decides, and may refuse when that right is old or was not given
  for your last key press or click. A compositor without the activation protocol never lets the
  window come forward.
- **X11**: the window manager may refuse when you typed in another program in the meantime.
- **macOS 14 and newer**: refused unless the asking window was Crabitty's and no other app was
  used in between; the Dock icon then bounces. macOS 13 and older does not refuse.
- **Windows**: refused unless your last key press or click went to the asking window; the
  window's taskbar button then flashes until you choose it.

A greyed entry of a row's menu gives its reason: on Linux when you point at the entry, on macOS
as the entry's tooltip, and on Windows in a tooltip beside the pointer while the entry is
highlighted.

Delete and F2 work in the window that shows the row: another window here comes forward and asks
there. Ending a session from its row asks "End session 'NAME'?" and says how many programs run in
it. A session that no window here shows can be ended or renamed from the overview when it runs
on this computer or on a host over SSH; one of a paired host or of another account only from a
window that shows it. A tab or a pane can be closed or renamed only while a window here shows its
session.

### Bringing a session, tab or pane here

"Bring here" (Shift+Enter, Space, or Bring Here in the row's menu) moves what the row names
into the session this window shows, without stopping any program in it:

- a session: all of its tabs become tabs of this window's session, and the session it came from
  goes away once it is empty;
- a tab: that tab, with all its panes;
- a pane: that pane, shown or parked, split beside the focused pane. "Bring Here as a Tab" in
  the row's menu brings it as a tab of its own instead.

The overview then says "Brought 'NAME' here. To put it back, right-click it in the overview."
For a tab, the row's menu offers "Put It Back", which returns the tab to the session it came
from, or "Move Back to a Window of Its Own" when that session went away meanwhile.

An ordinary window is not a session yet, so it can take only sessions of this computer.
Bringing something into it asks first: "This window becomes a session so that 'NAME' can join
it." On Bring Here the window becomes a session of this computer's daemon (as "Make This Window
a Session" does) and then takes what you brought.

The daemon asks for your word, in a question titled "Bring here?", when:

- a whole session moves ("All of 'build' moves into 'work' and 'build' goes away. No program is
  ended."), also when the last tab of a session that has parked panes moves, which takes the
  whole session with it;
- the session you bring into is shared with other accounts and the one you take from is not:
  what moves becomes visible to them;
- the session you take from is open in a window or a client: what moves leaves it there.

A window whose session was brought into another one says "This session was brought into
'NAME'." and offers "Go There", which opens that session and closes this window. When another
window here already shows that session, the window closes without a word.

What can be brought:

- Tabs and panes can only be brought into a session of the same daemon: a session of this
  computer into a window of a session of this computer, a session of a host into a window of a
  session of that host. A session of another account never moves, and nothing moves into a
  window that shows another account's session.
- Only the owner of the sessions, or a paired device with the admin role, may move them; a
  read-only window cannot.
- A saved session must be started first: press Enter on it.
- Nothing of a tmux session moves, and nothing moves into one.
- A daemon of an older version cannot move tabs or panes. Update it with "Update now" in the
  window's bar (see [An older session daemon](#an-older-session-daemon)) or with `crabitty
  sessiond --upgrade`; your sessions keep running.

When a move cannot be made the overview says why in a sentence, for example "The connection to
the session daemon is being restored. Try again in a moment." or "Too many moves are waiting
for the session daemon. Try again in a moment." If the connection was lost before the daemon
answered, the overview says that the move may or may not have been made: look at the tree again.

The preview shows the pane's screen in its own colours at the window's font size. A pane larger
than the space shows its top-left part; a smaller one is centred. In a window smaller than 60
columns by 12 lines the preview is left out. The header above the preview says the pane's
title, folder, program, size, how long the session has been idle and how many clients it has.
When there is nothing to show, a sentence says why (for example "No preview: this host's
daemon is older.").

## Closing a window

Every way of closing a window (its close button, "Close Window", `Alt+F4`, the taskbar, closing
its last tab or its last pane) is decided in one place, and when the window asks, it asks one
question, "Close this window?", with three answers and Cancel:

| Answer | A session window | An ordinary window |
|---|---|---|
| Detach (the default button) | the session and its programs keep running in the background; the window closes | its programs keep running in a new session with the name in the field; the window closes |
| Close | the session ends, with every program in it | the programs end |
| Close all | every session and every window ends, after a second question (see [Ending every session](#ending-every-session)) | the same |
| Cancel | nothing happens | nothing happens |

"What is the difference?" in the question unfolds a few sentences on the three answers. Under
them the question lists your other sessions on this computer, one line each with what runs in
it and where it is shown, for example "build: runs cargo, open in a terminal" or "notes: nothing
is running, detached". The places it names are "open in a window here", "open in a window of
another program", "open in a terminal", "open on a phone" and "another account is attached".
When there is none it says "No other session is running." On Linux the question opens at once
and the list follows a moment later; on macOS and Windows the question waits up to two seconds
for the list and then opens, saying so when the list did not come in time.

When does it ask?

- **A session window always asks**, whether or not something runs in it, unless an answer was
  kept with "Do not ask again" (or `sessions.on_idle_close` says otherwise, see below). The question says how to come back: run `crabitty attach -t
  NAME`, or choose "Sessions…" in the new-tab menu, or find the session in the overview.
- **A window that may not end its session** closes without a question and leaves the session
  running: a read-only window, a window on another account's session, and a window whose
  session is disconnected or has ended.
- **An ordinary window asks when a program or a parked task is still running.** With nothing
  but shells at their prompts it closes, and the shells end. It shows the name of the new
  session in a field you can change before you choose Detach (Enter in the field is Detach).
  While the name has characters other than letters, digits, `.`, `_` and `-`, or is longer than
  64 characters, Detach is greyed out and the rule shows. If a session of that name exists, a
  number is added to it. If the programs cannot be moved to a session, the window stays open and
  a banner says why.
- **When a window cannot be detached**, the question has no Detach and says why in one line in
  its place: for example when the daemon is not available, or a pane does not run a local
  program. Close and Close all remain.

Tick "Do not ask again" to keep Detach or Close; Close all is never kept. The answer is stored in
`sessions.on_close`, which you can also set in Settings (Sessions, "When a window closes") or in
the config file:

```toml
[sessions]
on_close = "ask"         # "ask", "detach" or "close"
on_idle_close = "ask"    # "ask", "end" or "keep"
```

A kept answer applies to every close of a session window from then on, whether something runs
in it or not: `detach` lets the session run on, `close` ends it, and nothing is asked. For an
ordinary window, `detach` hands its programs to the daemon when something runs and otherwise
closes it (its shells end), and `close` ends its programs; neither asks. To be asked again, set
`on_close` back to `ask`.

| `sessions.on_close` | A session window | An ordinary window where something runs | An ordinary window with only shells at their prompts |
|---|---|---|---|
| `ask` (default) | asks | asks | closes, its shells end (asks first with `tabs.confirm_close = "always"`) |
| `detach` | detaches without a question | detaches without a question | closes, its shells end |
| `close` | ends the session without a question | ends the programs without a question | closes, its shells end |

`sessions.on_idle_close` is for a window that is a session only because new windows are kept
running (see [When every window is a session](#when-every-window-is-a-session)), and only
while `on_close` is `ask`. In Settings it is "Closing an idle kept window".

"Quit" (`quit`, no key by default) closes every window and asks one question for all of them,
about the session windows and the ordinary windows where something runs. The other windows close
as they would on their own, whatever you answer: an ordinary window where nothing is running
ends its shells, and a window that may not end its session leaves it running. The question says
so. When nothing is asked about, nothing is asked. Close all in that question opens the second
question of [Ending every session](#ending-every-session).

A window whose last shell exits closes without a question.

### Closing or detaching a tab or a pane

Closing a tab or a pane in which a program runs asks "Close this tab?" or "Close this pane?",
with Detach, Close and Cancel. Detach makes it a session of its own that keeps running in the
background, without a window; Close ends what runs in it. The window then says "Detached as
'NAME'. Find it in the overview." A tab or a pane with only a shell at its prompt closes without
a question. `tabs.confirm_close` decides as before: `never` closes without asking, `always` asks
every time. Closing the last tab or the last pane of a window asks the window's question
instead, and `sessions.on_close` does not change what a tab or a pane asks.

To detach without closing, use "Detach Pane" (`detach_pane`, also in the pane's right-click
menu) or "Detach Tab" (`detach_tab`); neither has a key unless you give it one. Detaching the last
pane or the last tab of a window detaches the window.

- In a session window the pane or the tab leaves the session and becomes a session of its own on
  the same daemon. The pane keeps its program and its screen.
- In an ordinary window the pane or the tab is handed to this computer's daemon, as a window is
  when it is detached.
- The new session is named after the folder of the pane (`api` for a pane in `~/work/api`), by
  the rule of [the session made from a window](#opening-a-session-window), with a number added
  when the name is taken.

When a pane or a tab cannot be detached, its question has no Detach and says why: a read-only
window, a pane of another account's session, a window whose daemon is not connected, or a
daemon of an older version ("The session daemon is older and cannot detach a pane. Update it
with `crabitty sessiond --upgrade`; your sessions keep running.").

A session's last tab cannot leave while panes of the session are parked: move the whole session
instead (see [Bringing a session, tab or pane here](#bringing-a-session-tab-or-pane-here)).

### Ending every session

Close all in the close question, "End All Sessions…" (`session_end_all`) in the palette and in a
pane's right-click menu, and the row "End all sessions…" at the end of "Sessions on this
computer" in the overview all open the same second question, "End all sessions?". It never has a
"Do not ask again", and its default button is Cancel. It lists:

- what ends: every session of this computer's daemon, with what runs in it and where it is
  shown, and every window of this application, with the sessions on other computers that those
  windows show;
- what is not touched, and why: "Sessions on other computers that no window here shows are not
  touched." Another account's session that a window here shows is not ended, and neither is a
  session a window here shows read-only; those windows only close.

The button that ends everything ("End all 3 sessions") works only after you tick the box above
it ("I understand that 3 sessions and what runs in them will end"). On macOS the button cannot
be greyed out: pressed without the tick, the question comes back and says "Tick the box first
to end every session." On yes the window says "Ending every session…", the sessions end, and
every window of this application closes. When a session could not be ended, or one was started
while the others were ending, one more question names it with the reason and asks whether to
close every window all the same.

## What the window tells you

A chip shows `<session> @ <host>` after a small picture of the connection's state: a green check
mark while it is connected. In any other state the picture changes and the chip says the state in
words (reconnecting, connecting, ssh prompt, detached, ended, disconnected); `read-only` and
`independent` are always written out. A long name is cut in the chip: hold the pointer over it to
read the state in a sentence, the whole name, the computer and how many clients are attached.
[The status pills](#the-status-pills) below lists every picture. Click the chip for a menu: in a session window "Rename Session…",
"Detach", "Overview…" and "End Session…"; in an ordinary window, which shows its own name there,
"Rename Window…", "Make This Window a Session" and "Overview…". Banners explain changes:

| Banner | Meaning |
|---|---|
| Connecting to the session… | first connection |
| Waiting for an answer to the SSH prompt | `ssh` asked for a password or a host key |
| Connection lost; reconnecting in N s | the transport dropped; the session lives on. If it says input may be lost, keys typed just before the drop are not resent |
| Disconnected: … | the window gave up; the reason follows |
| The session ended (exit code N). Close the window. | the last pane exited |
| Detached by another client. The session lives on. | someone ran `attach -d` or `detach -s` |
| NAME disconnected you from this session or changed your access to it. | in a window on another account's session: that account disconnected you, took you or this session off its list, lowered you to watching, or turned sharing off. The window cannot tell which, and does not reconnect |
| The session daemon could not read your config file; it keeps the settings it had. | the config file you saved has a mistake; the session daemon goes on with the settings it had (see [Settings and the config file](settings.md#when-the-session-daemon-cannot-read-the-file)) |
| This window is from an older build than the session daemon. Restart Crabitty to use the update. | the session daemon was updated, and this program not yet |
| Restart Crabitty to use the update. | an install replaced Crabitty's program while it ran; each window it opens says so once |

### An older session daemon

When the session daemon is from an older build than Crabitty, a session window offers to update
it; your sessions keep running. A bar at the top says "The session daemon is from an older
build. Update it now? Your sessions keep running.", with "Update now" and "Not now". It appears
once for each start of the session daemon, in the first window that hears of it. "Update now"
runs the live upgrade ([Live upgrade](daemon.md#live-upgrade)): the window says "Updating the
session daemon…", then "Session daemon updated." or why it was not. Only windows of your own
session daemon on this computer offer it. [Settings and the config
file](settings.md#an-older-session-daemon) gives every sentence.

While another account of this machine is attached to the session ([Sharing](sharing.md)), a
pill after the chip shows two people and how many other accounts are attached, and adds
`· can type` when one of them may type. Click it to see who is attached: "dana · watching", "sam · can type · typing now". A short message
appears when another account comes or goes ("dana is now watching build", "dana left build").
Your paired devices do not count.

### The status pills

The chip and the items after it in the tab bar are the status pills. Each shows a small picture
and, where it helps, a number. While all is well a pill shows no words; when something needs
you, its picture changes colour and the words come back. Hold the pointer over a pill to read
everything it stands for.

| Picture | Where | Meaning |
|---|---|---|
| green check mark | the chip | connected |
| amber triangle | the chip | connecting, reconnecting, waiting at an ssh prompt, or detached; the words follow |
| red cross | the chip | disconnected or ended; the words follow |
| two people and a number | after the chip | that many other accounts are attached ([Sharing](sharing.md)) |
| plug and a number | after the chip | that many programs are attached (see below) |
| robot and a number | a plugin's item | that many agents are running ([Agents](agents.md)); the robot turns amber with a red dot while one waits for you |
| branch and a name | a plugin's item | the branch of the repository the focused pane is in ([Repositories](repositories.md)); amber with changed files, red with conflicts |
| shield | a plugin's item | the audit log is on ([The audit log](audit-log.md)); amber with two words when something is wrong |
| red dot in a ring | a plugin's item | the audit log is recording a pane's output |

The pills never flicker. A pill keeps its width for three seconds after its content became
shorter, and a plugin's item changes at most once a second, except that a warning shows at
once.

Where the tab bar has no room for a pill's whole text, the text is shortened in the middle with
`…`, and only when not even a few characters fit is the pill left out; hold the pointer over a
shortened pill to read all of it.

To read the words all the time, set "Status pills" to "Icons and words" on the Settings page of
the tab bar (`tabs.status_pills = "words"`). Each pill then shows its picture and its full
words, for example `build @ buildbox · connected`, `shared`, `read by a program`,
`15 agents` and `Audit on`. The terminal client (`crabitty attach`) always shows words.

### Programs that control the session

A program can read a session and type into it without attaching to it: a script that runs
`crabitty send` or `crabitty run`, the MCP server for an AI tool, another tool. While one or
more programs do, a mark after the chip (after the sharing pill, when there is one) shows a plug
and how many programs are attached. It ends in `· can type`, in the warning colour, when one of
them may type into panes: it holds the `write` right. Programs are never counted with the clients
attached to the session.

The mark stays for ten seconds after the last program left, and shows the most programs that
were attached at once during that time. A program that reads a pane for a moment every few
seconds is therefore one steady mark, not one that comes and goes. Hold the pointer over the
mark to read who is attached now: "Read by 1 program." when none of them can type, "Controlled
by 1 program, which can type." when one can, and "No program is attached now. The last one left a
moment ago." while the mark is only being kept.

Click the mark to see the list. "Sessions: Programs in Control…" in the command palette, and
"Programs controlling this session…" in "Sessions…" of a session window, show it too. Each line
shows how the program reached the session (on this computer, over SSH, from another account,
from a paired device, through the relay), who is behind it where the daemon knows
(the account's name for another account on your allow list; the name you gave a paired device,
in a window that may manage the session), its process number when it runs on this computer,
the name it gives itself,
what it may do (read the screen, read earlier output and commands, type into panes), the name of
the token it used, when it connected, how often it typed and when it last did. The name comes
from the program itself, so it is shown as its claim, in quotes after "calls itself": any program
can call itself anything. Everything else on the line comes from the daemon.

To disconnect a program, pick its line and confirm with Disconnect. Its connection to the session
closes. It can connect again; to keep it out, revoke its token or stop the program. Only a window
that may manage the session offers Disconnect: not a read-only window, and not a paired device
that is not an admin. Other windows show the list only. A window on another account's session,
and a window on Windows, shows no list.

A short message appears when a program starts to control one of your sessions ("A program now
controls build"), but only when no program controlled it during the last ten minutes. Later
changes, such as each time a program types, show nothing.

### When a program types

A program that may type does so at once, as you would at the keyboard. No question appears in
any window, whether or not anyone is attached to the session. What still protects your panes:

- `crabitty run` types only at a prompt the shell reported, never into a running program or a
  full-screen one.
- Every write is recorded in the daemon's access log before it is typed, and
  `crabitty sessiond --verify-log` checks that no record was changed or removed (see [Security
  notes](security.md#the-access-log)).
- A token can narrow what a program may do, and `sessiond.control.default_rights` sets what a
  program without a token may do: leave out `write` and such programs can only read (see
  [Sessions from a terminal](sessions-terminal.md#driving-a-pane-from-a-script)).
- The list above shows every connected program and can disconnect it.

Crabitty does not ask before an AI tool connected through `crabitty mcp` types either: the AI
tool's own permission question is the safeguard (see [AI tools over MCP](mcp.md)).

When the local daemon has sessions with no client attached, the first window after the
application starts shows "You have N detached sessions. To reattach, choose Sessions… in the
new-tab menu." ("1 detached session" for one). Turn it off with `session.reattach_banner = false`.

When the window is larger than the session, the rest is filled (letterbox). The session size
follows `[sessiond] size_policy` (`smallest` by default: the smallest attached client decides).

When the window is smaller than the session, it shows a part of the session and follows the
cursor: the part moves just far enough to keep the cursor of the focused pane in view. While that
pane shows no cursor (a program hid it, or you scrolled into its history), the part stays where it
is. When the focus moves to such a pane, its top left corner is brought into view. Scrolling
through a pane's history never moves the part.

A coloured line marks every edge of the window beyond which the session goes on. Click one of
these lines to look further in that direction: the part moves by half the window's width or
height, and stays there until the cursor moves or the focus changes. Mouse clicks, selections and
divider drags act on the cells you see. Panes that lie wholly outside the part are not drawn.

## Which pane has the focus

Keys, pasted text and the actions of the menu go to the focused pane; its cursor is solid, and
the cursor of every other pane is hollow.

**The pointer.** The pane under the pointer takes the focus when you move the pointer
(Settings, Tabs and splits, "Focus follows mouse", on by default):

```toml
[splits]
focus_follows_mouse = true   # false: only a press or a key moves the focus
```

It takes the focus only when the pointer really moves, so nothing changes under a pointer that
lies still:

- After you move the focus with a key or a command, open a split, close a pane or change the
  tab, the pane under the pointer does not take the focus back. Move the pointer a little
  (more than about 8 pixels) and it follows the pointer again.
- While a mouse button is held, while you drag a selection, a divider or a tab, and while the
  command palette, the search bar or the overview is open, the focus stays where it is.
- Only the window that has the keyboard follows the pointer.
- A zoomed pane keeps the focus: it is the only pane under the pointer.

**A press.** A press in a pane that does not have the focus gives it the focus and acts at once,
as it would in the focused pane: drag to select, double-click a word, middle-click to paste,
click a link with its modifier held. No click to choose the pane first. Where the program in
that pane uses the mouse, the press goes to the program, as every click there does. A plain
click clears what was selected in that pane, as a click always does.

Windows that follow the same session share one focused pane, so moving the pointer in one of
them moves the focus in the others. A window in its own view, and a read-only window, move only
their own.

## Right-click in a program that uses the mouse

A right-click in a pane opens the window's menu. Some programs ask the terminal for the mouse
(editors, file managers, coding assistants such as Claude Code); while such a program has it,
`mouse.right_click` decides what a right-click does (Settings, Clipboard and mouse, "Right-click
in mouse programs"):

```toml
[mouse]
right_click = "ask"   # "ask", "menu" or "program"
```

| Value | A right-click | Shift+right-click |
|---|---|---|
| `ask` (default) | opens the menu | goes to the program |
| `menu` | opens the menu | goes to the program |
| `program` | goes to the program | opens the menu |

With `ask`, the first right-click in such a program opens the menu and also shows a bar over the
terminal: "This program asked for the mouse. What should a right-click do while a program has the
mouse?", with the buttons "Open Crabitty's menu", "Give it to the program" and "Not now". The
first two keep your answer in `mouse.right_click` (`menu` or `program`) and every window follows
it; with "Not now" the question comes again in another window, or after the application starts
again. To change the answer later, use Settings, Clipboard and mouse, "Right-click in mouse
programs". This is the same on Linux, macOS and Windows. Shift is
not passed on to the program, and the press and the release of one click always go to the same
place. While you drag a selection, the mouse is the window's.

When the menu opened but you meant the click for the program, "Send Right-Click to the Program",
at the top of the menu, sends it the click the window kept. A right-click in a pane that does not
have the focus focuses it and then acts as it would in the focused pane. On macOS, Control+click
counts as a right-click.

## Moving panes and tabs

A pane or a tab can change its place without stopping what runs in it. The program carries on,
its screen and its history go with it, and only its place changes.

### Inside one window

Right-click a pane for the first three; all of them are in the command palette, and none has a
key until you give it one (see [keys](keys.md)).

| Action | What it does |
|---|---|
| Move Pane to New Tab (`pane_to_tab`) | The pane leaves its split and becomes a tab of its own, where new tabs open. |
| Move Pane to Tab… (`move_pane_to_tab`) | A list of the window's other tabs; the pane joins the one you pick, beside that tab's focused pane, along its longer side. With one other tab the menu names it and the pane goes at once. |
| Swap Pane Left, Right, Up, Down (`swap_pane:left` and so on) | The pane changes places with its neighbour on that side. Each takes the other's size; the focus stays with the pane you moved. |

A pane that is alone in its tab is a tab already, so "Move Pane to New Tab" is greyed, and the
pointer held over it says so. When the tab you pick has no room for another pane, nothing moves
and the window says why. To make a pane a tab straight from the overview, right-click its row
and choose "Bring Here as a Tab" ("Bring Here" makes it a split).

### To another window

| Action | What it does |
|---|---|
| Move Tab to Window… (`move_tab_to_window`, in the tab's right-click menu) | A list of your other windows; the tab goes to the one you pick. |
| Move Pane to Window… (`move_pane_to_window`, in the pane's right-click menu) | The same list; the pane arrives there as a tab of its own. |

With one other window the menu names it ("Move Tab to 'work'") and moves at once; with none the
item is greyed. The window that takes it comes to the front with the tab selected, and the
window it left says "Moved to 'NAME'." A window's only tab takes the whole window along, parked
panes too, and the emptied window closes.

**Dragging a tab.** Drag a tab along its row to reorder it, as before. Drag it off the row and
it follows the pointer:

- dropped on another window's tab row, it goes to the place the thin bar marks;
- dropped on another window's panes, it becomes that window's last tab;
- released outside every window, it becomes a window of its own (as "Move Tab to New Window");
- Escape, or a drop back on its own window, leaves it where it was.

What can and cannot move:

- Two session windows of the same session daemon, and two ordinary windows, move tabs and
  panes freely.
- An ordinary window beside a session window: the ordinary one becomes a session first ("Making
  this window a session first…"), then the move goes on. It cannot when the session is on
  another computer or belongs to another account.
- Windows of two session daemons (a window on another computer, say) do not exchange anything.
- The session daemon asks before a move when the window you move into is shared with other
  accounts and yours is not, when a second window shows the session you take from, and when a
  window's only tab takes parked panes along.
- A plugin's page stays in its window. A tmux session's panes move with tmux's own commands. A
  read-only window moves nothing.
- With `instance.mode = "multiple"` (each window its own process) the list also holds the
  session windows of the other processes, and those windows are asked to come forward after a
  move; a tab cannot be dragged between two processes, and ordinary windows of other processes
  cannot take anything.
- A session daemon of an older version does not know the pane moves: the items are greyed and
  say so, until you run `crabitty sessiond --upgrade`.

On Linux under Wayland, pressing Escape while the dragged tab is outside every window may end
the drag as a release there, which opens a new window; drag the tab back, or press Escape while
the pointer is over a window.

## Parking a pane

Parking moves a pane out of the way without stopping it. Use it when a long command (a build, a
scan, a download) is running and you want a shell in its place. The pane goes into the **tray**,
a band at the bottom of the window, as a card that shows its last few lines while it keeps
running. When other panes share its tab, they take its space and the pane you used before it
gets the focus; when it is the only pane of its tab, a fresh shell of the same profile takes its
place.

A parked pane comes back beside the focused pane, along that pane's longer side; when there is
no room for a split, it comes back in a new tab. Restoring never closes a pane: "Restore Here
(Swap)" puts the parked pane in the focused pane's place and moves that pane into the tray.

| To | Do |
|---|---|
| park the focused pane | `Ctrl+Shift+B`, or "Park Pane" in the pane's right-click menu |
| park a running command | `Ctrl+Z` while the command runs |
| bring a parked pane back beside the focused pane | click its card, or `Ctrl+Shift+J`, or "Restore Parked Pane…" in the right-click menu |
| swap it with the focused pane, bring it back in a new tab, or dismiss it | right-click its card: "Restore Here (Swap)", "Restore in a New Tab", "Dismiss" (a middle click dismisses too) |
| show or hide the previews | `Ctrl+Shift+Y`, or the button at the right end of the tray |

With several panes parked, `Ctrl+Shift+J` opens a list with four rows for each: restore beside,
restore here (swapping with the focused pane), restore in a new tab, and unpark and close. Type
to filter it.

The first time you park a pane in a window, a banner says how to bring it back.

**Ctrl+Z.** When a command is running in a shell with shell integration, `Ctrl+Z` parks the pane
instead of suspending the command. Press `Ctrl+Z` again within a second to undo the park: the
pane comes back where it was, its neighbours give back the space, and the command gets the
`Ctrl+Z` as its usual suspend. When the park can no longer be undone (the tab changed meanwhile),
the second `Ctrl+Z` does nothing and a banner says so. At a prompt, in full-screen programs such as
editors and pagers, and in programs that read the keyboard in their own way, `Ctrl+Z` goes to the
program as before. To keep the shell's own `Ctrl+Z` everywhere, set
`parking.ctrl_z = false` (Settings, "Ctrl+Z parks a running command").

When a parked command finishes, its card says so. A banner tells you too, and a desktop
notification when the window is in the background; `parking.notify = false` turns both off.

Limits:

- The tray holds at most 16 parked panes per window. Restore or dismiss one to park another.
- The tray belongs to the window: every tab of the window shares it, and moving a tab to a new
  window leaves the tray behind.
- Closing the window asks what to do with its programs, the parked ones included: Detach keeps
  them, Close ends them (see [Closing a window](#closing-a-window)).
- In a session window the tray belongs to the session, so every client sees the same cards. An
  adopted tmux session has no tray, and a read-only attachment cannot park or restore.

The keys can be changed in `[keybinds]` (`park_pane`, `restore_parked`, `restore_parked_here`,
`restore_parked_tab`, `toggle_tray`), and the `[parking]` settings choose the preview lines.

## When every window is a session

A new window is a session of the daemon from its first frame: you can detach
it, list it with `crabitty ls` and drive it from a program, as any session. This is the setting
"Keep new windows running" in Settings, `[sessiond] default_persistent`, which is on unless you
turn it off. Such a window behaves like an ordinary window wherever you did not ask for a
session:

- **Which windows.** The first window, a window opened from another `crabitty` launch, "New
  Window", a plugin's window, a restored window and a window of a layout file are sessions. A
  window started with `--config`, `-o` or a one-off command (`crabitty -e htop`, a launcher
  entry's command) stays an ordinary window. A new tab is always a tab of the window it opens
  in, and `instance.open = "tab"` still opens tabs. The session is named after the profile and
  the first free number (`session-1`, `work-2`); the daemon picks the number, so windows that
  open at the same moment never ask for the same name.
- **Restored windows and layout files.** A restored window, and a window of a layout file, comes
  back as one session with all its tabs and splits. Above each prompt a restored window shows
  what an ordinary restored window shows: its kept text (`restore.persist_scrollback`, see
  [Restoring windows](restore.md#kept-text)) and lines such as that a command was not started
  again or that a folder is gone. The kept text of all the panes of one window together is cut
  to its newest 768 KiB, the oldest lines of the longest panes first. If the daemon that runs is older and cannot show kept text, a window with kept text comes back as
  an ordinary window instead, so that its text is not lost. A window
  that was a session the last time attaches to that session again while it still runs, and only
  to that very session: if another session has taken its name since (after the session
  daemon was restarted, for example), the window comes back as a new session and the
  other session is left alone.
- **Project layouts.** The bar that offers a project's layout file appears in such a window as
  it does in an ordinary window (see [layout files](layouts.md)), but not in a session you asked
  for.
- **Its programs' environment.** The panes get the window's whole environment, as an ordinary
  window's shells do (see [the session daemon](daemon.md#how-it-is-started)).
- **Settings.** Changes you save in Settings or in the config file reach new tabs, panes and
  windows of your sessions at once, as they reach ordinary windows; panes already running keep
  the shell and scrollback they started with. The session daemon's limits, its rule for bringing
  sessions back after a restart (`sessiond.resurrect`), the tmux program and the host label and
  tags apply when the session daemon restarts. [Settings and the config
  file](settings.md#what-the-session-daemon-takes-and-when) lists what it takes when.
- **When the daemon is not there.** If the session cannot be made (the daemon does not start,
  refuses, or is older than this window), the window becomes an ordinary window with its shell
  running, and a notice says why in plain words (for example that the daemon could not be
  started, or that a folder it uses is not safe) and that closing the window ends its programs. A session you asked for by name instead shows why it is not connected, and stays a
  session window.
- **When its last shell exits**, the window does what `shell.on_exit` says, as an ordinary
  window does: it closes, or holds and closes on a key.
- **Closing it while nothing runs** asks the question of every session window, unless
  `sessions.on_idle_close` says otherwise (Settings, Sessions, "Closing an idle kept window"):

  ```toml
  [sessions]
  on_idle_close = "ask"   # "ask", "end" or "keep"
  ```

  | Value | Closing such a window where nothing runs |
  |---|---|
  | `ask` (default) | asks: Detach, Close, Close all or Cancel |
  | `end` | ends the session without a question, as closing an ordinary window ends its shells |
  | `keep` | leaves the session running in the background without a question |

  It applies only while `sessions.on_close` is `ask`: a kept Detach or Close applies to every
  close. With `end` or `keep`, `tabs.confirm_close = "always"` still brings the question. The
  window asks, whatever this setting says, when you named the session, renamed it, detached it
  yourself or attached to it by name, when another window, device or account is attached to it,
  when a program controls it, when something runs in it, and when the daemon has not said yet
  whether something runs.
- **Saving a layout.** A layout file saved from such a window holds what one saved from an
  ordinary window holds: with `--with-commands`, the program a layout started in a pane, and a
  comment with the program running in a pane's shell (see [layout files](layouts.md)).
- **Its audit log.** "Record This Pane" works, and the status item counts the panes the
  session daemon records for the window, also those switched on from another
  window. The record list and an export hold the daemon's records with the window's own (see
  [the audit log](audit-log.md#your-sessions-and-other-computers)).
- **Moving a tab out.** "Move Tab to New Window" in any session window makes the tab a session of
  its own, with its programs still running, and opens a window on it. The new session is named
  as a new window's is (`session-2`, the first free number). A session's last tab cannot be
  moved out while panes of the session are parked: move the whole session instead. To move a
  tab or a pane into another window that is open, see
  [Moving panes and tabs](#moving-panes-and-tabs).

**After an upgrade.** Windows that were open before you upgraded stay ordinary windows until you
close them; `crabitty promote --all` makes every one of them a session now. New windows are
sessions from then on. To keep new windows ordinary, turn off "Keep new windows running" in
Settings, or write:

```toml
[sessiond]
default_persistent = false
```

Ordinary windows' panes carry `CRABITTY_WINDOW` with the window's name (the name `crabitty ls`
lists under its windows); a pane of a session never carries it. `crabitty promote -t NAME` takes
that name, and `crabitty promote --all` makes every ordinary window of the running instance a
session, one after the other. Programs that were already running in a window keep the
environment they started with, `CRABITTY_WINDOW` included.

## Persistent profiles

Mark a profile `persistent` and every new window of it becomes a session window on the local
daemon, so its shells can outlive the window:

```toml
[profile.work]
program = "/bin/zsh"
persistent = true
```

`[sessiond] default_persistent`, on unless you turn it off, does the same for every profile (see
[When every window is a session](#when-every-window-is-a-session)). The session is named after
the profile and the first free number: `work-1`, `work-2`, … (`session-1` without a profile).
A persistent profile's window is the session you asked for: closing it asks, as every session
window does, whatever `sessions.on_idle_close` says. What else a profile sets, such as its
font, opacity and cursor shape, is described in [Settings and the config
file](settings.md#profiles).

## Read-only attachments

`attach -r --window`, or `read_only = true` for a host in `[session.host."<alias>"]`, attaches
read-only: you see everything, but typing, pasting, resizing panes, layout changes and plugin
writes are refused.

Clipboard writes from programs (OSC 52) go to the client that typed last; reads always ask you
first.

## Another account's sessions

Another account of the same machine can share its sessions with yours (it lists your
account with `crabitty access allow`; see [Sharing sessions](sharing.md)). You can then open one
of those sessions in a window of your own.

- From the new-tab menu or the command palette: "Sessions…" (or "Sessions: Attach…"), then
  "Sessions of another account…". Type the account's name, or `#` and its number (for example
  `#1001`). The list shows the sessions that account shares with yours; pick one to open it in a
  new window. Nothing can be created there.
- From any terminal: `crabitty attach --of ACCOUNT -t SESSION --window`. Add `-r` to watch only,
  or `--independent` to look around without moving the others. `-H`, `-D` and `-d` cannot be used
  with `--of`.

Once the account is found on this machine, every way of not getting through says the same:
"cannot reach NAME's sessions: NAME is not sharing with this account, or has no sessions running".
It does not tell whether the account shares at all or runs a daemon. A name that cannot
be an account's is refused before anything is looked up, and a name that no account has gets "no
account named NAME". When the account shares nothing that is running, the window says so.

A window on another account's session:

- shows whose session it is after the chip: "NAME's session · watching" or "NAME's session · can
  type";
- does not offer to kill or rename the session, to set its size policy or to detach the other
  clients; those are for the owner;
- closes without a question and only leaves: the session keeps running;
- never receives the session's clipboard writes, clipboard reads, notifications or questions,
  and takes none of your profile names: a new tab or split starts the other account's default
  shell;
- is not brought back when the application starts again, and is not written into a layout file;
- reconnects after a lost connection to the same account's socket only, with the same checks.
  When the owner disconnects you or changes your access, the window says "NAME disconnected you
  from this session or changed your access to it." and does not reconnect.

This is offered on Linux, macOS and Windows. On Windows the account is named as in the list of
[Sharing sessions](sharing.md) (`name`, `DOMAIN\name`, `name@domain` or a security identifier);
from the window it has not yet been run between two real accounts on macOS or Windows (the
commands for it have, on both).
