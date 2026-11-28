# The Plugins page

Open the settings window (**Settings** in the palette, Ctrl+, or a click on a plugin's red
indicator in the tab bar) and choose **Plugins** in the list on the left. The page lists every
installed plugin, one card each, then the `[plugins]` settings. **Install from file…** installs a
plugin package.

## One card per plugin

Some plugins come in two parts: one that runs in the window and one that runs in the background
session service, for your sessions. The two parts share one card, named after the part you meet in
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
  | Runs in the background session service | This part runs only there, not in the window. |
  | Stopped: … | It stopped, with the reason. **Restart** starts it again. |
  | Cannot start: … | It cannot run here, with the reason (for example, it needs a newer version). |
  | Off | You switched it off. |

  For a plugin in two parts, the line of the other part follows under the name; a part that runs
  only in the background session service reads "A part of it runs in the background session
  service." A plugin that runs both in the window and in the background session service says so in
  a quiet line.
- A red line while the plugin uses a high-risk permission (the red indicator in the tab bar is lit
  at the same time), and any problem the terminal found with the plugin.

Sections that open with a click (they stay open while you work on the page):

- **Settings (n)**: the plugin's settings, the same controls as every other setting. For a plugin in
  two parts, the settings of the part in the background session service come under "These apply to
  the background session service." A change reaches the service at once; it needs no restart.
  A search in the settings window finds them by their title or by
  the plugin's name; **Show in Plugins** on a result opens the card at that setting.
- **Permissions**: what the plugin may do, in words, each with how it was given: "Comes with
  Crabitty" (a plugin that comes with the terminal), "Allowed by its declaration" (a low-risk
  permission), "Allowed when installed" (you agreed when you installed it, with the time),
  "Asks the first time", "Allowed this session", "Refused this session". Hold the pointer over a
  permission to see its code (for example `scrollback.read`). **Revoke** is shown where you can take
  a permission back; the plugin restarts without it. A plugin that asks for nothing says "Needs no
  permissions."
- **Log**: the last lines the plugin wrote in this window. The log of a part in the background
  session service is not shown here.
- **About**: the plugin's identifier (each part's, for a plugin in two parts) and **Open plugin
  folder**.
