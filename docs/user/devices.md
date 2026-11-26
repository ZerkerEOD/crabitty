# Managing paired devices

Every daemon keeps its own **device registry**: the devices that paired with it ([Pairing](pairing.md)),
each with a name, platform, role, when it was added and when it was last seen. The registry lives in
the daemon's state directory (`sessiond/devices.json`, mode 0600) and is never synced.

All of these commands need admin rights on the daemon: run them on its machine, over SSH
(`-H HOST`), or from an admin device. `DEVICE` is the device's name, its `SHA256:` fingerprint or
its key id in hex.

```sh
crabitty devices                          # list (same as `devices ls`)
crabitty devices -H build-server
crabitty devices rename DEVICE "work phone"
crabitty devices role DEVICE ro           # ro | rw | admin
crabitty devices revoke DEVICE            # asks first; -y to skip the question
```

The GUI's devices page shows the same list per daemon (your local daemon and every paired or SSH
host) with rename, role and revoke.

A device with the `rw` role types, changes layouts and creates sessions, but cannot rename or
end a session, disconnect other clients, change a session's size policy or stop the daemon. Those
need `admin`; before this release a read-write device could do them too. See the role table in
[Pairing](pairing.md#roles).

## Revoking a device

Revoke a device you lost, sold or no longer trust. Before the command returns, the daemon:

1. removes the device from the registry;
2. closes every live connection that device has open, direct or through a broker;
3. tells the broker to refuse that device's tickets from then on;
4. stops sending it notifications and pushes;
5. if this daemon holds a credential for a service, asks that service to stop granting access to
   the device's key (best effort; the daemon log says if it failed).

The device's key is then an unknown key to the daemon: it can only pair again with a new
invitation. Revoking one device leaves the others untouched.

If the device also took part in [settings sync](sync.md), it still holds the sync key: run
`crabitty sync rotate` on a remaining device so it cannot read future settings.

## Rotating the daemon's key

The daemon's own key identifies it to every paired device. To replace it:

```sh
crabitty devices rotate-daemon-key            # starts the rotation window
crabitty devices rotate-daemon-key --status   # which devices acknowledged the new key
crabitty devices rotate-daemon-key --switch   # switch once they did (--force to switch anyway)
```

While the window is open, each device that connects learns the new key over its authenticated
connection and acknowledges it. At the switch the daemon starts using the new key and its broker
connection registers again with it. A device that missed the window refuses the new key
("daemon key changed") and must pair again; it never accepts a changed key silently.

## Rotating the broker route

Devices reach a daemon through the broker by a random **route** id. If you think a route leaked
(for example in a screenshot of a broker log), give the daemon a new one:

```sh
crabitty devices rotate-route        # asks first; -y to skip the question
```

Every device then needs the new route, which it receives the next time it connects to this
daemon directly or through the broker with a ticket that is still valid.

## Not built yet

- `devices rotate-key` (a device rotating its own key) exits saying so; the protocol exists, the
  command does not. Rotating a device's key from the GUI is not built either.
- `device.revoked` and `device.auth_failed` events.
- The "daemon key changed" mark is kept in memory only and is lost when the daemon restarts.
