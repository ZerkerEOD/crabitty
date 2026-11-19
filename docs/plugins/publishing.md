# Publishing to a self-hosted registry

A registry is a static tree of files served over HTTPS (or read from a local directory with
`file://`): a signed index and the packages. Nothing is uploaded through an API; publishing means
adding your release to the index and re-signing it. The terminal contacts a registry only when the
user configured one and asked (search, install, update); there are no background checks.

## Layout

```text
<base>/v1/index.json           the index (format 1)
<base>/v1/index.json.minisig   its signature, made with the registry's key
<base>/<path>/<file>.crabitty-plugin           a package; the path is free
<base>/<path>/<file>.crabitty-plugin.minisig   the publisher's signature (required when the release names a key)
```

## The index (`v1/index.json`)

UTF-8 JSON, at most 32 MiB. **Unknown fields are errors.**

```json
{
  "format": 1,
  "serial": 42,
  "generated": 1790000000,
  "artifact_hosts": ["cdn.example.org"],
  "plugins": [
    {
      "id": "dev.example.hello",
      "name": "Hello",
      "description": "Says hello.",
      "publisher": "Example",
      "releases": [
        {
          "version": "0.1.0",
          "api": "1.0.0-draft.1",
          "kind": "component",
          "capabilities": ["ui.notify"],
          "url": "packages/dev.example.hello/0.1.0.crabitty-plugin",
          "size": 63738,
          "sha256": "<64 lower-case hex digits of the package>",
          "key": "<the publisher's minisign public key, optional>",
          "yanked": false
        }
      ]
    }
  ]
}
```

| Field | Rules |
|---|---|
| `format` | `1` |
| `serial` | increases with every published index; clients refuse an index with a lower serial than they saw (rollback protection) |
| `generated` | Unix seconds; clients warn when it is older than 30 days |
| `artifact_hosts` | optional, up to 16 lower-case `host` or `host:port` that absolute package URLs may use |
| `plugins[]` | up to 10 000, ids unique; `name` 1..128 plain-text characters; `description` up to 1024; `publisher` up to 128 |
| `releases[]` | 1..256 per plugin, versions unique |
| `version` | semver without build metadata; must equal the package manifest's `version` |
| `api`, `kind`, `capabilities` | must equal the package manifest's (the client checks; the install dialog shows what the package declares) |
| `url` | a path relative to `<base>` (no `..`, `.`, empty segments, `?`, `#`, `\`), or an absolute `https` URL on the registry's host or an `artifact_hosts` host |
| `size`, `sha256` | of the package file; checked before anything else is read |
| `key` | the publisher's public key; when present, `<url>.minisig` must exist and verify |
| `yanked` | hidden from new installs and updates; installed copies are flagged |

## Signing the index

The registry operator holds the registry key (a minisign key, separate from publishers' keys). The
signature is minisign's pre-hashed format over the exact bytes served, with the trusted comment
exactly:

```text
crabitty-registry-index-v1 serial=<serial>
```

```sh
minisign -S -H -s registry.key -m v1/index.json -t "crabitty-registry-index-v1 serial=42"
```

## Using it

Users point the terminal at the registry and pin its key once (the operator publishes the key out
of band; the index never carries it):

```toml
[plugins]
registry_url = "https://plugins.example.org"    # or file:///srv/registry
```

```sh
crabitty +plugin registry key RWQ...           # pins the registry's public key (shows its fingerprint)
crabitty +plugin search hello
crabitty +plugin install dev.example.hello     # or dev.example.hello@0.1.0
crabitty +plugin outdated
crabitty +plugin update
```

The client verifies, in order: the index signature with the pinned key, the trusted comment's serial
against the file's, the strict format, the serial against the highest seen; then for a package: its
size and SHA-256 against the index, the publisher signature (when `key` is given), the package's own
checks, and that its manifest matches the index entry. The last good index is cached and verified
again on every read, so `search --offline` and `outdated --offline` work without network.

## Publishing a release

1. Bump `version` in `plugin.toml`, build, `pack`, `sign` ([packaging](packaging-and-signing.md)).
2. Copy the package and its `.minisig` into the tree.
3. Add a release entry with the package's `size` and `sha256` (`sha256sum`), the manifest's `api`,
   `kind` and `capabilities`, and your public key in `key`.
4. Increase `serial`, set `generated`, re-sign `v1/index.json` with the registry key.
5. Serve the tree. A mirror is a copy of the tree (relative URLs keep working).

Never re-use a version number with different bytes, and never lower the serial: clients that saw a
higher serial refuse the index.
