# Packaging and signing

The commands on this page are those of the plugin tool, run as `crab plugin COMMAND`
([crab](../user/crab.md)). Where `crab` is not installed, `crabitty +plugin COMMAND` does the same.

## The package

A package is one file, `<name>.crabitty-plugin`: a gzip-compressed tar archive with `plugin.toml`
first, then the files the manifest names (the component, or the service executables), and anything
else the plugin ships (themes, a `NOTICE` file). Limits: 64 MiB archive; no symbolic links, hidden
files (names starting with `.`), absolute paths or `..`.

```sh
mkdir -p pkg
cp plugin.toml pkg/
cp target/wasm32-wasip2/release/my_plugin.wasm pkg/<the [entry] component name>
crab plugin check pkg                        # manifest valid? what will each capability need?
crab plugin pack pkg my-plugin.crabitty-plugin
```

`pack` puts **every** file of the directory into the package and refuses hidden ones, so use a
directory that holds only what ships. It checks that the files the manifest names are there; a
package that packs also installs. Packing is reproducible (the same files give the same bytes).

## Installing

```sh
crab plugin install my-plugin.crabitty-plugin            # shows what it asks for, then asks "Install?"
crab plugin install my-plugin.crabitty-plugin --yes --grant scrollback.read
crab plugin list
crab plugin info dev.example.hello
crab plugin disable dev.example.hello                    # live, in running windows
crab plugin enable dev.example.hello
crab plugin grants dev.example.hello [--revoke CAP]
crab plugin remove dev.example.hello [--purge]           # --purge also deletes its data and secrets
```

The installer verifies the package (and its signature, if any), shows the plugin's trust level and
the capabilities with how each is granted ([capabilities](capabilities.md)), and installs after
consent: `--yes` consents to the "install" capabilities, `--grant CAP` to an "individual" one. It
compiles the component ahead of time, so the first activation is fast. Installed plugins are
recorded with their archive's SHA-256 in `plugins.lock` next to the config file;
`crab plugin sync` installs exactly what a lock file pins (for example on another machine).

Updating: install a newer version of the same id. A lower version is refused unless
`--allow-downgrade`; new capabilities are asked for again; for signed plugins a different key needs
`--allow-key-change`.

## Developer mode

`plugins.developer_mode = true` in the `[plugins]` table of the config file, then
`crab plugin dev DIR` registers an unpacked plugin directory (`plugin.toml` plus the component).
It is loaded as Unsigned with a "dev" badge and reloaded whenever the directory changes: the running
instance is asked for `save-state`, stopped, the component recompiled, and the new instance
activated with that state in `restored-state`. `crab plugin dev` lists development directories;
`crab plugin dev --remove ID` forgets one. Development directories are never bundled ids and
never come from a registry.

## Signing

Unsigned plugins work, but the user sees an "Unsigned" badge and a warning, and can block them
(`plugins.allow_untrusted = false`). A signature makes the plugin **Signed**: its key is pinned at
install, so an update signed with another key needs the user's explicit confirmation. A key the
project endorses for your id prefix makes it **Trusted** (the endorsement process is not open yet).

Signatures use the [minisign](https://jedisct1.github.io/minisign/) format (Ed25519, pre-hashed),
with a **statement** in the trusted comment binding the signature to your plugin's id and version,
so a signature cannot be moved to another plugin or version:

```text
trusted comment: crabitty-plugin-signature-v1 id=dev.example.hello version=0.1.0
```

Create a key pair once (keep the secret key offline; anyone holding it can publish as you):

```sh
minisign -G -W -p my.pub -s my.key     # -W: no password (the tool refuses password-protected keys)
```

Sign a package (writes `FILE.minisig`):

```sh
crab plugin sign my-plugin.crabitty-plugin --key my.key
# or, with minisign itself:
minisign -S -H -s my.key -m my-plugin.crabitty-plugin \
    -t "crabitty-plugin-signature-v1 id=dev.example.hello version=0.1.0"
```

Verify, as a user would (`--key` takes the public key file or the key itself):

```sh
crab plugin verify my-plugin.crabitty-plugin my-plugin.crabitty-plugin.minisig --key my.pub
crab plugin install my-plugin.crabitty-plugin --key my.pub
```

Ship `FILE.minisig` next to the package; the installer looks for it automatically. Legacy
(non-pre-hashed) minisign signatures are refused.

Bundled plugins need no signature: their trust comes from the installation.
