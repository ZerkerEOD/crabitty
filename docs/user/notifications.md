# Notifications

Each daemon watches its own panes and raises **events** (a command finished, a bell, a program's
notification, a pane exited, activity or silence, a host became unreachable, …). **Rules** decide
which events go to which **channels**: your desktop, a log, your paired phone, or a service such
as ntfy or Slack. Rules and channels live in the configuration of the host whose daemon raises
the event.

The GUI does the same for its local panes (tabs that are not session windows): it raises their
events and evaluates the `[notify]` rules, triggers and channels of its own configuration, even
when no daemon runs. Events of session panes come from their daemon only.

`notify.default_rules = true` (the default) adds built-in rules that reproduce the earlier
notifications: finished long commands, bells and program notifications go to the desktop, and so
does the exit of a parked pane. In the GUI they are shown as before, under the `[notifications]`
settings. With `default_rules = false` the GUI shows finished commands, bells and program
notifications only when one of your rules sends them to `desktop`; the exit notice of a parked
pane stays (it follows `parking.notify`).

## Rules

```toml
[notify]
long_command = "10s"          # a command counts as long after this; "0s" turns it off
default_rules = true
log_text = false              # true: the event log also keeps titles and matched output

[[notify.rule]]
name = "failed deploys"
events = ["command.finished"]
when.all = [{ exit_code_ne = 0 }, { session_name = "deploy*" }]
when.none = [{ time_window = { from = "22:00", to = "07:00" } }]
channels = ["phone"]
cooldown = "5m"
include_command = false        # the command text is sent only when true
stop = false                   # true: later rules do not see this event
```

`events` takes patterns such as `command.*`, `host.unreachable` or `plugin:<id>/*`. Conditions
(in `when.any`, `when.all`, `when.none`, at most 32 in all):

| Condition | Value |
|---|---|
| `session_focused`, `pane_visible`, `client_attached`, `app_running`, `parked` | true or false |
| `idle_minutes_gte` | minutes |
| `host_tag`, `host_label`, `session_name`, `origin` | glob |
| `time_window` | `{ from = "HH:MM", to = "HH:MM", days = ["mon", …], tz = "local" or "UTC" }` |
| `exit_code_eq`, `exit_code_ne`, `exit_code_in` | number(s) |
| `duration_gte` | duration |
| `data` | `{ key = "…", equals = "…" }` |

Triggers raise `output.matched` when a completed output line matches:

```toml
[[notify.trigger]]
name = "deploy-done"
regex = 'Deployment (succeeded|failed)'
panes = { session_name = "deploy*" }
cooldown = "1m"
```

Triggers on local panes in the GUI work whether plugins are on or off.

Watch events live with `crabitty events tail` (`--json`, `--type PATTERN`, `-H HOST`).

`session.exited` says in `data.reason` why a session went away: `exited` (its last program
ended), `killed`, `server-exit` (the daemon stopped), or `merged` when all of it was brought into
another session (`crabitty join`, the overview's "Bring here"). With `merged` no program ended,
and the built-in rules do not notify about it.

### Prompts and commands of a shell

Three event types follow the shell of a pane in a session: `shell.prompt` (the shell
shows its prompt), `shell.command_started` (the output of a command starts) and
`shell.command_ended` (a command ends; `data.end` is `finished`, `superseded` when the next
prompt or command came with no end, or `pane_exited`, and `data.exit_code` is a number only for
`finished`). They are raised for every prompt and command of a shell with shell integration.
`data.command` is the command line as the screen showed it, cut to 256 bytes like every text a
program controls in an event.

The session daemon also keeps the last 128 commands of each pane in memory: the command line,
the folder, the exit code, the times and where the output is in the scrollback. They are gone
when the daemon restarts or is upgraded.

These events and records are what the pane printed. A program that prints the same marks as a
shell gets the same events and records, and nothing in them says which of the two it was. Do
not take an exit code or a command line from them as proof of anything.

They are for watching and for tools, not for notifications: a rule cannot name them, `*` in a
rule does not match them, and they are not written to the event log or sent to a channel.
`crabitty events tail` prints them only when a `--type` names them (`--type 'shell.*'` or the
exact type). At most 20 a second are sent for one pane (40 in a burst); after that they are
dropped, and the next one that is sent carries the count in `data.dropped`.

## Channels

```toml
[[notify.channel]]
name = "phone"
kind = "ntfy"
options = { topic = "my-alerts", server = "https://ntfy.example.org" }
secret = "ntfy-token"          # the name of a stored secret, never the secret itself
rate_limit = "30/h"
burst = 10
template = "short"             # short | full | json
allow_private = false
```

| Kind | Options (`*` required) | Secret |
|---|---|---|
| `desktop` | — (built in) | — |
| `log` | — (built in: the daemon's event log) | — |
| `push` | — (built in: your paired devices, through the relay; see [Push](push.md)) | — |
| `ntfy` | `topic`*, `server`, `priority` | access token, optional |
| `gotify` | `server`*, `priority` | application token |
| `pushover` | `user`*, `priority`, `device` | application token |
| `matrix` | `homeserver`*, `room`* | access token |
| `discord` | — | the webhook URL |
| `slack` | — | the webhook URL |
| `telegram` | `chat_id`* | bot token |
| `webhook` | `url`* | signing secret |

The service kinds come from the bundled Notification Channels plugin. Their request formats were
written from each service's documentation and have not been tried against the real services
yet.

`desktop`, `log` and `push` need no `[[notify.channel]]` table: a rule names them as they are.
Push notifications are sent only for panes of sessions, by their session daemon. A rule of a
window's own panes (tabs that are not session windows) that names `push` sends nothing, and the
reason given is "Push notifications are sent by the session daemon, for the panes of sessions
only; this pane is not in a session, so nothing was sent."

E-mail notifications were removed. A channel of the kind `email` still loads, so the rest of the
file works, but it sends nothing; the daemon notes this in its event log when it starts, the rows
of the rules and channels in Settings say so, and `crabitty notify test` answers "Email
notifications were removed, so this channel sends nothing; the channel kinds that exist are
desktop, log and push, and ntfy, gotify, pushover, matrix, discord, slack, telegram and webhook
from the bundled Notification Channels plugin."

Test a channel without rules: `crabitty notify test phone`. `crabitty notify test push` says
"No paired device has turned on push notifications, so the test was not sent anywhere; pair a
phone and turn on notifications in its app first." when no paired device has turned push
notifications on.

## Secrets

Store a channel's secret on the host whose daemon delivers, from standard input (never as an
argument, and never typed on the terminal):

```sh
pass show ntfy | crabitty notify secret set ntfy-token
crabitty notify secret delete ntfy-token
```

They go to the keyring (Secret Service) when one is available and unlocked, else
`systemd-creds`, else 0600 files under `<state>/secrets/` (Windows: Credential Manager). A
keyring that runs but is locked gives the daemon no secrets until it is unlocked.

On macOS they go to the login keychain and nowhere else, never to files. The daemon cannot
answer a Keychain question, so while the login keychain is locked, or while it asks to allow
the program (after an update, for entries stored by the earlier version), each call is refused
with a sentence that says so: unlock the login keychain (`security unlock-keychain` over SSH)
or allow the program in Keychain Access. This macOS path has not yet been run on a Mac.

## Endpoints and private addresses

A channel's plugin may connect, for that one delivery, to exactly the endpoint you configured
for the channel (scheme, host and port). Addresses on your LAN, loopback or plain `http` are
refused unless the channel has `allow_private = true`; set it for self-hosted ntfy, Gotify or a
local webhook. Errors in logs never contain URL paths, queries or secrets.

## Desktop notifications

The `desktop` channel shows the notification in an attached GUI (or in every in-terminal client
with `client.desktop_notifications = true`); when no client takes it, the daemon shows it
through the desktop's notification service itself, under the `[notifications]` policy and rate
limits. A notification older than 60 s is dropped.

## Confirmations in the window

Some actions answer with a short note at the bottom of the window. It goes away by itself after
about a second and a half, and it takes no clicks or keys: what is under it works as usual.

- "Copied", or "Copied 3 lines", after you copy a selection with the copy key or the menu, or
  copy a command's output.
- "Config reloaded" after "Reload Config" read your configuration without a problem.
- "A program copied to the clipboard" when a program in the terminal put text on your clipboard
  (OSC 52) and `clipboard.osc52_write` allows it.
- "Detached as 'NAME'. Find it in the overview." after a pane or a tab became a session of its
  own, and "Brought 'NAME' here." after the overview brought something into the window.

Selecting text with `clipboard.copy_on_select` shows no note, and problems are still shown in
the banner at the top of the window. To turn the notes off, switch off "Show confirmations"
under Window in Settings, or set:

```toml
[window]
toasts = false
```
