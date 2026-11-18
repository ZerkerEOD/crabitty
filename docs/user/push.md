# Push notifications to devices

A daemon can send short notifications to your paired devices through a relay, for example when a
long command finishes or when a watched host goes silent. The relay forwards a sealed payload it
cannot read to the device's push service.

> **Nothing hosted is deployed yet, and the phone apps come in a later phase.** Today push is
> built on the daemon and relay side and tested with a scripted device and the relay's test
> provider. To use it you run a relay yourself ([Self-hosting the services](self-hosting.md))
> with a push provider enabled.

## How it fits together

1. The device registers its push address with the relay (it gets back a random `push_id`).
2. The device tells each daemon it wants pushes from: "send to this `push_id` at this relay". The
   relay must be the one that daemon is enrolled with ([The relay](relay.md)); otherwise the
   daemon refuses the target.
3. A rule on the daemon sends an event to the built-in `push` channel. The daemon seals a small
   payload with a key only it and that device share (derived when they paired) and asks the relay
   to deliver it.
4. If the relay's dead-man's switch fires for a host whose watcher device registered for push,
   the relay also pushes the sealed alert, so you hear about a silent host without a desktop
   polling.

## The rule

The default rules push nothing. Add a rule that names the `push` channel:

```toml
[[notify.rule]]
name = "long commands"
events = ["command.finished"]
channels = ["push"]
```

`push` reaches every paired device that registered a push target with this daemon.

## What a push contains, and what the relay sees

The payload is at most 512 bytes before sealing: the event's id, its type, the session name
(at most 64 bytes), a title (at most 80 bytes) and the time. Never command text, never output.
The device drops repeats and anything older than 24 hours.

The relay stores, per registration, the `push_id`, the device's key id, the provider's name and
the provider's address for that device (a push token or a UnifiedPush endpoint). It sees when
pushes happen and their size. It never sees the payload in clear, session names or event text.

The `push_id` is a capability: whoever holds it can send to that device (rate limited by the
relay). A device that thinks it leaked deletes its registration and registers again.

## Providers

The relay operator enables providers with `--push-providers`:

| Provider | Status |
|---|---|
| `unifiedpush` | built; posts the sealed payload to the device's UnifiedPush endpoint (which must be `https` and a public address unless the operator allows private ones). **Unverified:** whether UnifiedPush distributors accept this request as is, or need the Web Push message encryption on top. |
| `fake` | for tests only: appends each delivery to a file |
| APNs, FCM | not yet (they need accounts for the phone apps, a later phase) |

## Revoked devices

Revoking a device ([Devices](devices.md)) stops the daemon from sealing notices and pushes for it
at once.

Not built yet: the phone apps that would receive these pushes; re-sealing a paired watch when its
notification key moves to a new epoch.
