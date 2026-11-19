# Self-hosting the services, with no key

Three optional network services extend Crabitty beyond one machine:

| Service | Program | What it gives you |
|---|---|---|
| relay | `crabitty-relay` | alerts when a host goes silent ([The relay](relay.md)), and [push](push.md) to devices |
| sync | `crabitty-sync` | encrypted settings sync between your devices ([Sync](sync.md)) |
| broker | `crabitty-broker` | the hosted channel: reach a daemon without opening a port on it ([Pairing](pairing.md)) |

All three are open-source Go programs in the `crabitty-services` repository. **You can run every
one of them yourself, for free, with no key of any kind.** Nothing in the client checks for one:
a service decides who may use it, and the one you run decides that by your settings.

> **Nothing hosted is deployed yet.** There is no public relay, sync server or broker run by the
> project today. Everything on this page is about instances you run on your own machine, server
> or network.

None of the services can read your sessions or settings: the broker forwards an encrypted TLS
session that runs between the device and the daemon, the sync server stores sealed blobs under
random ids, and the relay stores sealed notices. What each one does see (addresses, timings,
sizes, key ids) is listed in its operator guide in `crabitty-services/docs/`.

## Build and start them

In a checkout of `crabitty-services` (Go only, no C compiler):

```sh
go build -trimpath -o bin/crabitty-broker ./cmd/broker
go build -trimpath -o bin/crabitty-sync   ./cmd/sync
go build -trimpath -o bin/crabitty-relay  ./cmd/relay
umask 077
for s in broker sync relay; do bin/crabitty-$s grant-key new --out $s-grant.key; done
```

Each service needs a **grant key** (an Ed25519 key, mode 0600, never shared with anyone else):
it signs the short-lived grants the service gives its users. Then choose an **authorizer**:
who may get those grants.

### `none`: anyone who can reach the service

For a service on a network you trust (your VPN, your LAN, loopback):

```sh
bin/crabitty-broker serve --listen 10.0.0.5:8790 --authorizer none \
    --grant-key broker-grant.key --db broker.db
bin/crabitty-sync serve --listen 10.0.0.5:8791 --authorizer none \
    --grant-key sync-grant.key --data /var/lib/crabitty-sync
bin/crabitty-relay serve --listen 10.0.0.5:8787 --db relay.db \
    --authorizer none --grant-key relay-grant.key --enroll-tokens tokens.txt
```

No credential exists and none is needed. Under `none`, anyone who can reach the broker can
register a daemon, and anyone who learns a sync namespace id can replace or delete its sealed
blobs (they stay unreadable). That is why `none` is never the default: you have to type it.

### `static`: credentials you issue

For a service others can reach, issue a credential per person or device group:

```sh
bin/crabitty-broker credential new
# credential: 5mQk…       give this to the user
# hash: 3f1a…             put this line into credentials.txt (mode 0600)
bin/crabitty-broker serve --listen 0.0.0.0:8790 --authorizer static \
    --credentials credentials.txt --grant-key broker-grant.key --db broker.db \
    --tls-cert cert.pem --tls-key key.pem
```

The file holds only hashes. A hash line may carry a label and named limits you choose (for
example how many clients may connect at once); the services enforce them, the client never
looks at them. Remove a line to stop a credential.

Serve TLS on anything beyond loopback (`--tls-cert`/`--tls-key`, or a TLS reverse proxy in front
with `--trusted-proxy`): the content is encrypted end to end anyway, but grants travel in a
header.

## Point your machines at them

On each machine, in the configuration file (these keys never hold a credential):

```toml
[services]
sync = "https://sync.example.org"
tunnel = "https://broker.example.org"

[broker]
enabled = true                  # this daemon registers with the [services] tunnel broker
# allow_plain_private = true    # only for a LAN broker on plain ws:// (no certificate)

[relay]
url = "https://relay.example.org"
```

Plain `http://` works without any setting only to loopback. For a LAN service without a
certificate, the relay has `relay.allow_http_private` and the broker `broker.allow_plain_private`.

If the instance uses `static`, give the daemon the URL **with** its credential once:

```sh
crabitty service set tunnel < url.txt      # url.txt: https://5mQk…@broker.example.org
crabitty service show                      # the URL shown redacted, the grant's expiry
```

The URL is read from standard input or `--file`, never from the command line. The credential
goes into the system key store, never into a configuration file, a log or a synced setting, and
is shown only redacted (`https://••••@broker.example.org`). The daemon then asks the service for
its grants and renews them before they expire. A host that should not hold the credential can get
grants from a device that does:

```sh
crabitty service needs -H build-server              # what the host needs a grant for
crabitty service deposit tunnel -H build-server < grant.txt
```

Under `none` there is nothing to set: no credential, no grant needed.

## Checking it works

- `crabitty service show` lists each service's state: no grant, ready, renewing, failed (with the
  service's reason) or ending.
- `crabitty pair --broker` shows an invitation with the broker route only once the daemon is
  registered with the broker.
- `crabitty sync status` shows the last round and its error, if any.
- `crabitty relay status` shows the last heartbeat's result.

## Tested

The project's exit test `exit_selfhost_nokey` runs the relay, sync server and broker on loopback
with `none` and then with `static` and operator credentials from `credential new`, with no
entitlement address configured and no other server running. It pairs devices over TLS and through
the broker, attaches and types, runs a settings sync round trip between two devices, raises a
host-silent alert by stopping a daemon, and then searches every state directory and process
environment of the test for any key in the format a hosted instance would use: there is none.
