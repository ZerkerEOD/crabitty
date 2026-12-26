# The Plugins page

Open the settings window (**Settings** in the palette, Ctrl+, or a click on a plugin's red
indicator in the tab bar) and choose **Plugins** in the list on the left. The page lists every
installed plugin, one card each, then the `[plugins]` settings. **Install from file…** installs a
plugin package.

These plugins come with Crabitty and are on until you switch them off: SSH Manager, Agents
([The agents plugin](agents.md)), Audit Log ([The audit log's history](audit-log.md)), Repositories
([Repositories](repositories.md)), Layouts and Notification Channels.

## One card per plugin

Some plugins come in two parts: one that runs in the window and one that runs in the session
daemon, for your sessions. The two parts share one card, named after the part you meet in
the window; Agents is one such plugin. A part that names a plugin which is not installed, or which
is installed with another trust level, gets a card of its own with a line saying so.

A card shows, from the top:

- **The name**, and under it the version and where the plugin comes from: "Comes with Crabitty",
  "From a trusted publisher", "Signed by a publisher you have not trusted" or "Not signed". A
  plugin that is not signed, or whose publisher you have not trusted, has a warning sign in front
  of that line.
- **The switch**, on the right. It turns the plugin on or off, nothing else; for a plugin in two
  parts it turns both on or off. It writes `plugins.disabled` in your config file.
- **The line beside the switch** says what the plugin is doing:

  | Line | Meaning |
  |---|---|
  | Running | It is running now. |
  | Starting… | It is starting. |
  | Starts in a moment | It starts by itself shortly after the window opens. |
  | Starts when needed: … | It is not running; the line says what starts it (one of its commands, opening one of its windows, a link, a command you run, a session starting, …). |
  | Not running now; starts again when needed | It ran, and was stopped after a while with nothing to do. |
  | Runs in the session daemon | This part runs only there, not in the window. |
  | Stopped: … | It stopped, with the reason. **Restart** starts it again. |
  | Cannot start: … | It cannot run here, with the reason (for example, it needs a newer version). |
  | Off | You switched it off. |

  For a plugin in two parts, the line of the other part follows under the name; a part that runs
  only in the daemon reads "A part of it runs in the session daemon." A plugin that runs both in the window and in the daemon says so in
  a quiet line.
- A red line while the plugin uses a high-risk permission (the red indicator in the tab bar is lit
  at the same time), and any problem the terminal found with the plugin.

Sections that open with a click (they stay open while you work on the page):

- **Settings (n)**: the plugin's settings, the same controls as every other setting. For a plugin in
  two parts, the settings of the part in the daemon come under "These apply to
  the session daemon." A change reaches the daemon at once; it needs no restart.
  A search in the settings window finds them by their title or by
  the plugin's name; **Show in Plugins** on a result opens the card at that setting.
- **Permissions**: what the plugin may do, in words, each with how it was given: "Comes with
  Crabitty" (a plugin that comes with the terminal), "Allowed by its declaration" (a low-risk
  permission), "Allowed when installed" (you agreed when you installed it, with the time),
  "Asks the first time", "Allowed this session", "Refused this session". Hold the pointer over a
  permission to see its code (for example `scrollback.read`). **Revoke** is shown where you can take
  a permission back; the plugin restarts without it. A plugin that asks for nothing says "Needs no
  permissions." A plugin in the daemon may see which programs of certain names run under your
  account, and in which folders: the line names them ("See which of these programs are running,
  in which folders: claude, codex", in the Agents card) and adds "Only programs with these names,
  and never what they were started with." It is a high-risk permission.
- **Log**: the last lines the plugin wrote in this window. The log of a part in the session
  daemon is not shown here.
- **About**: the plugin's identifier (each part's, for a plugin in two parts) and **Open plugin
  folder**.

## A plugin's view in a tab

Some plugins show what they keep (the audit log's command history, for example: see
[The audit log's history](audit-log.md)) as a view: a tab
of the terminal window, drawn in the terminal's own style. Open it from the palette: it is listed
under its title. A view tab sits after the window's other tabs and has a magnifier before its
title. You select, cycle and close it like any other tab; a window shows at most 8 views.

A view has three screens, one after the other, and goes back the same way:

- **Search**: the line at the top is the query. Type to search; the results follow as you type.
  Each result is two lines: the command, then where and when it ran, with the matching line.
- **Timeline**: Enter on a result shows that pane's commands in order with their output, as the
  terminal showed them (colours included, but nothing the output asked the terminal to do: no
  title, no clipboard, no links it made, no bell). The line at the top shows where you are.
  Scrolling up or down loads earlier or later commands.
- **Details**: Enter on a command shows its details, and the actions the plugin offers: press the
  number in front of one to run it.

Keys in a view: Up and Down move the selection, Page Up and Page Down move it by ten, Home and End
go to the first and the last; Enter opens what is selected (Alt+Enter opens a command's details);
Esc or Alt+Left goes back. Esc in a search with text clears it; Esc on an empty search closes the
tab. A click selects a result or a command, a double click opens it. The line at the bottom says
how many results or commands there are, whether more are loading, and any problem.

Copy, Select All, the search bar (Ctrl+Shift+F) and jumping between commands work in a view as in
a terminal pane. A view is the window's own: it is not saved with the window, not restored at the
next start, not part of a session, and nothing typed into it reaches a program. Closing the window
closes its views. Views work on Windows too; there the code behind them has run in tests on a
build machine, but no view has been opened in a window.

## Plugins that manage windows

Plugins allowed to manage windows can open a window and give it its size, its monitor, its
position and whether it is maximised or full screen. On Windows an application cannot put a
window on a virtual desktop or snap it into a layout, so a window is never put on a workspace
and never tiled there; a plugin that asks for a workspace is told it was not done. macOS does
not let an application choose a Space either.

## What plugins see of what you type

On Linux and macOS, the terminal's echo of keys you type or paste into a program that reads them
with echo on is left out of what plugins record (recordings and stored command output); the
screen still shows it. `[plugins] hide_typed_echo = false` turns this off for every plugin, and
a plugin cannot switch it off for itself. On Windows the system does not mark which output is
echo, so it stays in what plugins record. [The audit log's history](audit-log.md#keys-a-program-echoes)
says what is left out and what is not.
