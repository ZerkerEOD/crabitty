# The relay: alerts when a host goes silent

A daemon cannot tell you that its own host died. A **relay** can: the host's daemon reports to it
at a fixed interval (a heartbeat), and when the reports stop for longer than the deadline, the
relay leaves a sealed notice for every **watcher**. A watcher is another daemon (usually your
desktop's) that polls the relay and raises `host.unreachable`, then `host.recovered` when the
reports resume. Route those events to a channel with a rule (see [Notifications](notifications.md)).

The relay is a separate program you host yourself: `relay serve` from the `crabitty-services`
repository (see its `docs/relay.md`). It sees key ids, timings and sealed notices, never host
labels, session names or notification text.

## Enrol a host

On the host you want watched:

```sh
crabitty relay enroll https://relay.example.org --token-file ~/relay-token
crabitty relay status
```

The enrolment token comes from the relay's operator. It is read from `--token-file` (first line
that is not blank or a `#` comment) or from standard input; on a terminal it is read without echo
(on Windows it is echoed). It is never stored.

```toml
[relay]
interval = "60s"            # heartbeat interval (1s to 1h)
deadline = "180s"           # alert after this long without a heartbeat (at least 2 × interval)
alert_on_clean_stop = false # a clean stop (planned reboot) says goodbye and alerts nobody
allow_http_private = false  # plain http to a LAN relay; see below
```

The enrolled relay recorded at enrolment is what the daemon uses; `relay.url` does not move an
enrolled key.

## Watch a host

On the watching machine (its local daemon becomes the watcher):

```sh
crabitty relay watch -H build-server
crabitty relay unwatch -H build-server
```

`watch` asks the host's daemon over SSH for a grant and installs it locally. If the host is
enrolled with a relay other than your own, the relay's address is shown and you must confirm it.
The watcher should run all the time, so install the daemon as a user service on the watching
machine ([The daemon](daemon.md)).

## What "host unreachable" means

It means: **the relay received no heartbeat from that host's daemon for longer than the
deadline.** Causes include the host being down, its network or the path to the relay being down,
the daemon having crashed or been stopped without saying goodbye, the host's keyring being
locked so the daemon cannot sign, or the relay state file being damaged (the relay service then
stays off and says why at start).

It does not mean the host is down for sure, and its absence does not mean the host is up: the
relay operator can delay or drop notices, and your watcher only hears about it when it can reach
the relay. A clean stop (`SIGTERM`, `kill-server`) sends a goodbye and does not alert unless
`alert_on_clean_stop` is set. `host.recovered` follows when heartbeats resume.

## Plain HTTP on a LAN

A relay on your LAN without a certificate your system trusts needs
`relay.allow_http_private = true`. Plain `http` is then allowed to private and link-local
addresses only (loopback always is). Signatures and sealing still protect the heartbeats and
notices, but the enrolment token and the request metadata cross the LAN in clear.
