# Frozen plugin API versions

Each released version of the WIT package `hermitty:plugin` is kept here, byte for byte, in a
directory named after the version (`1.0.0/`, later `1.1.0/`, ...), as plugins spec 6.10 requires.
Nothing is frozen yet: the owner freezes `1.0.0` at the Phase 4 exit (spec 15.3 item 3). Until
then the live package in `../wit/` is `1.0.0-draft.N` and may change freely.

`tests/wit_stability.rs` (run by `just ci`) enforces two rules:

1. **A frozen file never changes.** Every file of every directory here must match the SHA-256
   recorded for it in `FROZEN` in `tests/wit_stability.rs`. A directory without recorded digests,
   a missing or extra file, or a changed byte fails the test.
2. **The live package only grows.** `../wit/` must be a semver-compatible superset of every
   frozen version with the same major version (checked with `wit-parser`): the same package
   name, a version at least the frozen one; every frozen interface, world, world import and
   export, named type and function still there with an identical definition (records, variants,
   enums and flags never change, not even by an added case). New interfaces, functions, types and
   world imports or exports are allowed. A new major version (2.0) is a separate world the host
   serves beside 1.x and is not compared with 1.x.

## Freezing a version (owner decision)

1. Set the version in every `../wit/*.wit` `package` line (for example `1.0.0`) and update
   `API_VERSION` constants as the spec describes.
2. `mkdir crates/plugin-api/wit-frozen/1.0.0 && cp crates/plugin-api/wit/*.wit crates/plugin-api/wit-frozen/1.0.0/`
3. `cargo test -p hermitty-plugin-api --test wit_stability -- --nocapture print_digests` prints
   the lines to paste into `FROZEN`.
4. Commit the directory and the digests together, in their own commit.

A frozen directory is never edited afterwards. A mistake in a frozen version is fixed by a new
version, not by editing the old one.
