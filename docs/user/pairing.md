# Pairing a device with a daemon

A daemon only lets in devices it knows. Pairing records a device's key in the daemon's **device
registry** with a role. After that the device reaches the daemon directly over TLS (for example
over your own VPN) or through a **broker** (the hosted channel), and attaches to sessions as it
would on the same machine.

> **Nothing hosted is deployed yet.** Every path on this page works with programs you run
> yourself: the daemon's own TLS listener, and a broker you start from the `crabitty-services`
> repository ([Self-hosting the services](self-hosting.md)). A "device" is another machine with
> Crabitty installed, or the phone app, which is not published yet ([The phone app](mobile.md)).

## Roles

| Role | Can |
|---|---|
| read-only (`ro`) | list sessions, watch them, read history, receive notifications and pushes |
| read-write (`rw`, the default) | everything above, plus typing, layout changes, new sessions and plugin channels |
| admin | everything above, plus renaming and ending sessions, disconnecting other clients, the size policy, stopping the daemon, invitations, device management, key rotation, service settings, relay and watch requests, secrets, tmux adoption and pushed notification rules |

A local client and an SSH client of the daemon are always admin. A read-write device cannot
rename or end a session, disconnect other clients, change a session's size policy or stop the
daemon: give it admin for that. Give a device the least role it needs; you can change it later
([Devices](devices.md)).

Other accounts on the same machine are not paired devices: they get access through a list of
their own ([Sharing with another account](sharing.md)).

A changed role applies from the device's next connection. Lowering it closes the device's open
connections, so it reconnects at once with the new role; a session it resumes never gets more
than it had, so after a role is raised again the device attaches again to use it. The phone app
follows the role the host gives it, also one raised above the role it was paired with: there is
no need to pair it again.

## Let devices reach the daemon

Pick at least one way in.

**Directly (TLS on an address you choose).** Off by default. Bind it to an address on your VPN or
LAN:

```toml
[sessiond.listen]
enabled = true
address = "100.64.12.7:7342"     # an explicit ip:port
```

The daemon refuses a wildcard (`0.0.0.0`, `::`) or public address unless you also set
`allow_public_bind = "i-understand"`. Loopback, private (RFC 1918), shared VPN ranges
(100.64.0.0/10), IPv6 unique-local and link-local addresses are accepted. The setting is live:
enabling binds, disabling closes the listener and every connection it accepted.

**Through a broker.** The daemon keeps one connection open to a broker you run; devices connect
to the broker and the broker joins the two connections. The broker only forwards encrypted bytes:
the TLS session runs between the device and the daemon, and the broker holds no key that opens
it. Set it up as in [Self-hosting the services](self-hosting.md):

```toml
[services]
tunnel = "https://broker.example.org"

[broker]
enabled = true
```

## Show an invitation

On the daemon's machine (or from an admin device, see below):

```sh
crabitty pair                    # read-write, offers the TLS listener's address
crabitty pair --role ro          # read-only
crabitty pair --broker           # also offer the route through the broker
crabitty pair -H build-server    # an invitation from that host's daemon (over SSH)
```

`pair` prints a QR code in the terminal and the same invitation as a `crabitty-pair:` URI. The
invitation is single use, lasts 120 seconds by default (`--ttl`, at most 600), and is burned after
five wrong proofs. A daemon keeps at most four open invitations, in memory only: restarting the
daemon cancels them.

`pair` then waits until a device pairs, prints its name, platform and role, and exits; if the
invitation expires first it exits with status 1. `--no-wait` prints the invitation and exits at
once. The GUI's "Pair a device" dialog closes the same way when the device has paired.

The URI contains a secret. Treat it like a password: show it, paste it into the device, then let
it expire. It is never sent over a network connection; the device uses it to prove that it saw
the invitation, bound to the TLS connection it is pairing on.

An admin device's GUI can show an invitation for a daemon it is connected to (the host menu of a
session window, or the devices page) without a terminal on that host.

## Accept on the device

```sh
crabitty pair accept < invitation.txt
```

The URI (or a short code, below) is read from standard input or `--file`, never from the command
line, so it does not end up in your shell history or the process list. The device checks that the
daemon's key matches the one named in the invitation, proves the invitation, and records the
daemon in its list of known daemons. Then it can attach:

```sh
crabitty attach -D build-server            # direct when the daemon has an address, else through the broker
crabitty attach -D build-server --via hosted
```

## Without a camera: the short code

When you cannot scan or paste, `pair` also shows a short code such as
`XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXX` and the daemon's key fingerprint (`SHA256:` and 22
characters). Give the code to `pair accept` on standard input together with the daemon's address
(`--address ADDR`); the device then connects, shows the fingerprint it received and asks you to
compare it with the one the daemon shows. That connection shows the daemon the device's public
key, as every connection does, and nothing else is sent until you confirm: not the code, not
the device's name. Without a terminal to ask on,
pass the fingerprint you read on the daemon with `--fingerprint SHA256:…`; a different one stops
the pairing. A short-code address must be an IP address, not a host name.

## The first device over SSH

If you can already SSH into the host, pair your machine as admin without an invitation:

```sh
crabitty remote add build-server
```

It runs over the SSH connection you already trust (whoever can SSH in as you owns the daemon
anyway) and records the daemon's key; the daemon is then reached by its SSH alias.

## Joining settings sync while pairing

`crabitty pair --join` on a desktop whose local daemon runs [settings sync](sync.md) adds a sync
join secret to the invitation, so the new device also joins sync. It works only for the local
daemon (`-H` with `--join` is refused). The secret is only in the QR or URI; neither the daemon nor
the sync server sees it.

## When a device is removed

`crabitty devices revoke DEVICE` closes the device's connections at once ([Devices](devices.md)).
The device learns why on its next try: the daemon answers that it does not know this device, the
same answer a device that never paired gets ("this device is not paired with this host"), and
closes. The phone app shows the host as "No longer
paired" and offers "Pair again" or "Remove host", and stops connecting to it until you choose.
To use the daemon again, the device needs a new invitation.

## What can go wrong

- **"daemon key changed"**: the daemon's key is not the one the device paired with. Either the
  daemon rotated its key and this device missed the switch ([Devices](devices.md)), or something
  else answers at that address. The device refuses to connect; pair again.
- **The invitation expired or was burned**: show a new one.
- **Too many attempts**: the listener limits handshakes and unpaired connections per address
  (10 handshakes and 5 unpaired connections a minute). Through the broker every device shares
  the broker's address, so these limits apply to the broker as a whole.

Not built yet: `pair -H HOST --join`; the GUI's list of paired daemons to attach to (use
`attach -D` from a terminal); automatic renewal of a device's broker ticket (a ticket lasts at most
24 hours; a device that only reaches the daemon through the broker needs to connect within that
time or pair again).
