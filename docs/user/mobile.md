# The phone app

The Crabitty phone app (Android and iPhone) shows the sessions running on your own computers:
it pairs with a host's session daemon, lists its sessions, attaches to one, lets you type and
read, tells you when something you care about happens, and shows the agents running there.
Everything happens between your phone and your own hosts; the app has no account.

**Status.** The app is not published in any store and has not been installed on a real phone
yet. The Android version has been built and run on an emulator against a real host; the iPhone
version has never been compiled (that needs a Mac). Nothing hosted is deployed either: there is no public relay,
broker or sync server; every service mentioned below is one you run yourself
([Self-hosting the services](self-hosting.md)). This page describes how the app is built to
behave; where something has only been tested without a phone, it says so.

## Pairing a host

A phone becomes a device of a host the same way any other device does ([Pairing](pairing.md)):
the host makes an invitation, the phone proves it saw it. On the host:

```sh
crabitty pair                    # full access, offers the TLS listener's address
crabitty pair --role ro          # view only
crabitty pair --role admin       # admin (needed to answer agent permission requests)
crabitty pair --broker           # also offer the route through your broker
```

The invitation shows a QR code, the same invitation as a pairing link, and a short code; it is
valid for 120 seconds by default. In the app, "Pair with a host" offers three ways:

- **Scan the QR code** with the camera. The app asks for the camera only when this screen opens;
  if you refuse, the other two ways still work.
- **Paste the link** (from another device, a message to yourself or a password manager).
- **Type the short code** and the host's address (an IP address or a host name, with the port).

For the first two, a sheet shows what you are about to pair with before anything is sent: the
host's name, its **fingerprint** (`SHA256:` followed by 22 characters), the role offered (view
only, full access or admin), how the phone will reach it (directly, through the broker, or
both), and how long the invitation is still valid. "Pair" goes ahead.

With the short code the phone first connects to the address you typed and shows the
fingerprint the host presented, in large type, with the question "Does the host show the same
fingerprint?". Compare it with what `crabitty pair` printed on the host. That first connection
shows the host your phone's public key, as every connection does, and sends nothing else: not
the code, not the phone's name. This screen shows the address, not the host's name, because
the phone has not learned the name yet. Only "Same" connects again and sends the proof; if the
fingerprints differ, someone may be between you and the host: choose "Different" and nothing
more is sent.

What can go wrong, in the app's words: the invitation has expired, the code is wrong (the host
counts the failure), the host cannot be reached, "this host is already paired with another key:
forget it first", the host refused the pairing.

The role decides what the phone may do: **view only** watches; **full access** also types,
pastes and creates sessions, but cannot rename or end a session, disconnect others, change the
size policy or stop the host's daemon; **admin** may do those too, and also answer agent
permission requests and plugin prompts. Change it later on the host with `crabitty devices role DEVICE ro|rw|admin`
([Devices](devices.md)).

A new role takes effect on the phone's next connection. When you lower it, the host closes the
phone's open connections, so that next connection comes at once: the phone reconnects with
the new role (view only turns off the keyboard), and the host list shows it. When you raise it, the
host list shows the new role after the phone's next connection, and a session that was already
open keeps its old role until you attach to it again. The phone follows the role the host gives
it, also one above the role it was paired with: to make a phone admin, raise its role; there is
no need to pair it again.

## Hosts and sessions

The home screen lists your paired hosts: name, how they are reached (direct, hosted, both), the
phone's role, and a warning when something needs you: "key changed", "No longer paired",
"hosted route expired", "push not set up". Per host you can rename it on the phone, choose the route (automatic, direct
only, hosted only), turn its notifications on or off, and forget it.

Tap a host to see its sessions: name, tabs and panes, size, who else is attached, and markers
for dormant and tmux sessions. Tap one to attach; "New session" makes one (not for view-only
phones). "Agents" opens the agent screens.

**When a host removes this phone.** After `crabitty devices revoke` on the host, the phone's
connections close. The next time the phone tries to connect, the host answers that it does not
know this phone, and the app marks the host "No longer paired". Its session list then says the
host removed this phone and offers two buttons: **Pair again** (a new invitation from the host)
and **Remove host** (forgets it on this phone only; the host already dropped it). Until you do
one of these the app does not try to connect to that host again, also after a restart. A
phone whose pairing expired on the host looks the same.

**Direct or hosted.** A host you reach over your own network or a VPN (WireGuard, Tailscale and
the like) is reached directly, with end-to-end TLS pinned to the host's key. A host behind a
broker you run is reached through it; the broker forwards encrypted bytes it cannot read. With
both, the app tries the direct route first. The hosted route uses a ticket that lasts at most a
day; the app renews it every time it connects and, when the system lets it, about every 12
hours in the background. A phone that was not used for more than a day loses the hosted route
until it connects once directly, or until you pair it again; the host's row says so.

## The terminal

The terminal fills the screen above the keyboard.

- **Key row** above the keyboard: Esc, Tab, Ctrl and Alt (tap for the next key, double tap to
  lock), arrows, `|`, `~`, `/`, `-`, Home, End, Page Up, Page Down, a page of F1 to F12, paste,
  and hide keyboard. You can change it in Settings. Hardware keyboards work too.
- **Gestures**: drag to scroll back (in full-screen programs the drag becomes mouse wheel or
  arrow keys, as the program expects); pinch to change the font size (6 to 32 points); tap to
  show the keyboard, to click when the program uses the mouse, or to open a link; long press to
  start a selection, then drag its handles; double tap selects a word; swipe with two fingers to
  go to the next or previous pane; the top bar has a tab and pane picker.
- **Copy and paste**: selected text goes to the clipboard only when you choose Copy. A paste of
  several lines asks "Paste N lines?" unless the program asked for bracketed paste. Control
  characters are removed from pasted text.
- **Links**: tapping a link opens a sheet that shows the full address, never only its text, with
  Open and Copy. Only `https`, `http` and `mailto` links open; others can only be copied.
- **Clipboard requests from programs**: a program may ask to put text on your clipboard (OSC
  52). By default the app asks you each time; Settings can allow or refuse them always. A
  program can never read your clipboard through the app.
- **View only**: no keyboard, no key row, a "View only" banner. The phone refuses input locally,
  and the host refuses it too.
- **Prompts**: when a plugin on the host asks for permission (for example to type into a
  shell), the question goes only to admin devices; an admin phone shows it as a dialog.
- **Search** finds text in the pane's history.
- **Connection**: a thin bar shows connecting, live (direct or hosted), reconnecting with a
  countdown, detached or ended. When the phone switches between Wi-Fi and mobile data it
  reconnects at once and nothing printed meanwhile is lost.

When you leave the app, the attachment stays for a short while (about 30 seconds on Android, up
to 25 seconds on an iPhone) so a quick switch to another app does not disconnect you. After that
the phone detaches; the session keeps running on the host. When you come back the app attaches
again to the same session and pane. After the phone closed the app, it reopens where you were.

On Android 15 the system closes the app's connections about 5 seconds after you leave it, even
within those 30 seconds. When you come back the app reconnects by itself and you lose nothing,
but you may see "reconnecting" for a moment. Keeping the connection open would need a
permanent notification while the app is in the background; that is not decided yet.

## Notifications

Notifications come from the host's own rules ([Push](push.md)): the host decides which events
reach the phone. The app shows, per host, a snippet you can add to the host's configuration:

```toml
[[notify.rule]]
name = "Phone"
events = ["command.finished", "session.exited", "plugin:agents/permission", "plugin:agents/waiting"]
channels = ["push"]
```

`push` is a channel built into the session daemon, so the rule needs no channel table of its
own; the host must be enrolled with your relay ([The relay](relay.md)). Notifications come only
from panes of sessions.

The host also tells the phone when it stops answering ("Host unreachable") and when it is back,
through the relay's watch, without any rule.

How it travels: the host seals each event for this phone only; your relay passes the sealed
bytes to Apple's or Google's push service (or to a UnifiedPush distributor on Android), which
delivers them to the phone, where the app opens them. The relay and the push services never see
the content: not the host's name, the session's name, the event or its title.

**What a notification shows**: the kind of event as a sentence ("Command finished", "Session
ended", "Host unreachable"), the host's name as you named it on the phone, the session's name
and the title from the host's rule. Never a command line or any output.

**On the lock screen** you see only "Activity on a host" unless you turn on "Show notification
details on the lock screen" (off by default). On an iPhone the system's own preview setting
applies as well.

Tapping a notification opens that session (or the host's session list when the session is
gone, or the agents screen for agent events). When the app opens it also asks the relay for
alerts the push service may have lost, so you still see them. Repeats of the same alert are
shown once.

To receive notifications, set your relay in Settings, turn notifications on, and allow them when
the system asks. On Android you choose how they are delivered: Firebase (the Play build),
UnifiedPush with the distributor you installed, or none. The app offers only what your relay
has turned on ([Push](push.md#providers)); the relay's Apple, Firebase and Web Push senders have
not been tried against the real services yet.

## Agents

Host → Agents lists the coding agents (Claude Code, Codex) running in that host's panes, as the
[agents plugin](agents.md) sees them: the agent, its title, its working directory, and whether
it is working, waiting for you, needs attention or has finished. Tap one to read its transcript;
tool calls and their results are folded until you open them. You can send it a prompt from a
full-access or admin phone.

A permission request ("may I run this command?") appears as a card at the top with the tool and
what it wants to do. **Only an admin phone can answer it**: approving a tool call runs a command
as you on that host. Other phones show "Approvals need an admin pairing". A request waits for an
answer only while an admin is watching that agent; when you leave the screen or the app, the
agent asks in its own terminal as usual. The app never answers for you, and never on a timer.

The agent screens need no open terminal session.

## Theme sync

If you use encrypted settings sync ([Sync](sync.md)), the phone can join it to receive your
terminal themes: either at pairing, when the invitation includes sync, or later in Settings →
Theme sync with a join code from another device. The phone only reads: it takes the synced
themes and the theme and font size from your settings, and never uploads, deletes or changes
anything. "Leave" removes the sync key and the synced themes from the phone.

## Settings worth knowing

- **Relay URL**: one field. If your relay gave you an access code, put it in the URL:
  `https://CODE@relay.example.org`. Once saved, the code is shown hidden. There is no other
  service field: broker routes come from pairing.
- **Privacy**: hide the terminal in the app switcher and in screenshots (on by default); app
  lock with your fingerprint, face or the phone's passcode, immediately or after 1, 5 or 15
  minutes in the background (off by default); clear copied text from the clipboard after 2
  minutes (on by default); notification details on the lock screen (off by default); clipboard
  requests from programs (ask, allow, never).
- **Appearance**: the terminal theme, the font size, the cursor, the key row.
- **This device**: the name hosts see, the fingerprint of this phone's key, and where the key
  is stored. Before the first pairing there is no key, and the row says "No key yet". After
  that it says where the key actually is: "Stored in StrongBox", "Stored in the phone's secure
  hardware", "Stored in the Secure Enclave", or "Stored in software, not in secure hardware".
- **About**: version, licences, "Show welcome screen", and "Copy diagnostics", a short text
  without host names, addresses, keys or session names that you can attach to a bug report.

## Forgetting

- **Forget a host** (on its row): removes everything the phone knows about it, its keys and its
  notification set-up. With "also tell the host", the phone first tells the host to remove it
  from its device list (when the host can be reached within 10 seconds).
- **Forget all hosts and keys** (Settings → This device): does that for every host, removes this
  phone's notification registrations at your relays, then deletes the phone's own key and all
  the app's data. The phone is then a new device that has to be paired again.

If the phone is lost or stolen, remove it from a computer: `crabitty devices revoke DEVICE`
closes its connections, refuses its tickets and stops its notifications; if it had joined sync,
run `crabitty sync rotate` as well ([Devices](devices.md)). The app lock makes a stolen,
unlocked phone harder to use, but only revoking it on the host takes its access away.

## What is stored on the phone, and what never leaves it

| What | Where | Leaves the phone? |
|---|---|---|
| The phone's own key | the phone's security hardware (Android Keystore, StrongBox when present; the iPhone's Secure Enclave), or the keychain on phones without one | never; it cannot be exported |
| Notification keys, hosted-route tickets, the relay access part, service grants, the sync key, the Web Push keys | the key store: on Android encrypted with a hardware key in a folder that is never backed up; on an iPhone keychain items for this device only, shared only with the app's notification extension | never; each is used only to talk to the host or service it belongs to |
| Paired hosts (name, key, addresses, route), settings, notification set-up, the last screen | the app's private files | never |
| What you see in the terminal | memory only | never written to a file |

Nothing is included in backups or moved to a new phone: a phone restored from a backup has no
keys and pairs again (our choice: a copied key would be a second phone you cannot tell apart).
The app never sends usage data, crash reports or analytics. In the background it only opens
notifications and renews hosted-route tickets.

## Not checked yet

Everything above was tested with the phone's shared code on a computer, against a real host
daemon and the real relay and broker running locally. The Android app was also run on an
emulator against a real host: pairing with the short code, view-only pairing, the session list,
attaching and typing, coming back from the background, reopening after the app was closed, a
host removing the phone, the app lock, rotation, the key row, copy and paste. On the emulator
the terminal was drawn with OpenGL ES 3.1; phones that only have OpenGL ES 3.0 should work but
have not been tried. Not tried on the emulator: notifications, the hosted route through a
broker, theme sync, and the agent screens with real agents. Not yet tried on a real phone: the
camera scan, the keyboards (Gboard, SwiftKey, Samsung Keyboard, the iPhone keyboard, Chinese and
Japanese input), TalkBack and VoiceOver, notifications on a locked phone, the app lock, the
app-switcher cover, battery and memory use, and every iPhone behaviour.
