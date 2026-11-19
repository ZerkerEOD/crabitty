# Settings sync

Sync keeps your configuration file and your themes the same on every desktop you use. Each device
encrypts everything before it leaves the machine; the sync server stores sealed blobs under
random ids and cannot read them, not even their names.

> **Nothing hosted is deployed yet.** Sync needs a sync server: run `crabitty-sync` yourself as
> described in [Self-hosting the services](self-hosting.md) (it works with no key).

## What is synced, and what never is

Synced:

- your configuration file, **without** the host-only tables `[sessiond]`, `[relay]`,
  `[services]`, `[sync]` and `[broker]` and without per-host settings (`[session.host."…"]`):
  those stay as each machine has them;
- every file in your themes directory (at most 64, each at most 256 KiB).

Never synced: secrets, keys, credentials, grants, the device registry, the list of paired
daemons, state files, scrollback, and `local.toml`.

**`local.toml`** sits beside your configuration file and holds settings for this device only. It
is loaded above the synced file, so a key you put there wins on this device and never travels.

## Turn it on

```toml
[services]
sync = "https://sync.example.org"

[sync]
enabled = true
interval = "10m"        # 1 min to 24 h; a local change also syncs after 5 s
```

or `crabitty sync enable`, which writes `sync.enabled` into your configuration file. The first
device to enable sync creates the sync key. If the server uses the `static` authorizer, give the
desktop its credential with `crabitty service set sync` ([Self-hosting](self-hosting.md)).

```sh
crabitty sync status     # epoch, last round, last error
crabitty sync now        # a round now
```

## Add another device

The sync key never goes to the server or to a daemon you pair with, so a new device gets it from
one that has it, in one of two ways:

- **While pairing** the new device with this desktop's daemon: `crabitty pair --join` puts a
  one-time join secret into the invitation ([Pairing](pairing.md)).
- **Without pairing** (two desktops that already know each other, or after a rotation):

  ```sh
  crabitty sync invite                     # on a device that has the key: prints a URI once
  crabitty sync join < invite.txt          # on the new device: reads the URI from standard input
  ```

  The invitation leaves a sealed key in a mailbox on the sync server for at most 10 minutes;
  the secret that opens it is only in the URI. `join` refuses a URI for a sync server other than
  this device's `services.sync`, and one that expired.

## Conflicts

If the same file changed on two devices between rounds, the version that reached the server
first wins on both, and the other device keeps its own version beside the file as
`<name>.conflict-<UTC time>`. You get a `sync.conflict` event (route it to a channel with a rule,
[Notifications](notifications.md)). There is no merging inside a file: compare the two and keep
what you want; the next round syncs it.

## Losing a device

The device you lost still has the sync key. On a device you still have:

```sh
crabitty sync rotate      # asks first; -y to skip the question
```

This makes a new key and a new namespace on the server, re-encrypts and uploads everything, and
deletes the old namespace. Every remaining device then joins again with `sync invite` / `sync
join`; there is no automatic re-wrap yet.

## When no device is left

`crabitty sync recovery` prints a recovery code once (the namespace, epoch and key as groups of
letters and digits with a check symbol). Keep it somewhere safe and offline; with it, a new device
can recover your settings from the server. Whoever has the code can read your synced settings.

## What the server can do

It can see how many blobs you have, their sizes and when they change. It cannot read them,
cannot tell which blob is which file, and cannot make a device accept an older version of a blob
than one it has seen (a device refuses a rollback). It can withhold an update; a device cannot
detect that.

Not built yet: the GUI sync page's "invite a device" button (use `sync invite` from a terminal);
syncing a plugin's own files (the mechanism exists, no bundled plugin uses it).
