#!/usr/bin/env bash
# Replays committed fuzz seeds and regressions on stable, run by
# `just fuzz-regressions` and by CI (the same script, so the two cannot
# drift). See the justfile comment.
set -euo pipefail
cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml
cargo test -p hermitty-plugin-package --test archive_hostile -- fuzz_corpus_replays
cargo test -p hermitty-plugin-rpc --test wire_mutation -- fuzz_seeds_and_regressions_replay
cargo test -p hermitty-plugin-api --test manifest_fuzz_replay -- fuzz_seeds_and_regressions_replay
cargo test -p hermitty-config --test config_fuzz_replay -- fuzz_seeds_and_regressions_replay
cargo test -p hermitty-plugin-tool --test plain_http_fuzz_replay
cargo test -p hermitty-ipc --test hostile_bytes -- committed_seeds_and_regressions_replay
cargo test -p hermitty-plugin-audit-log --test record_mutation -- --exact fuzz_seeds_and_regressions_replay
cargo test -p hermitty-plugin-ssh-manager --test hostile -- --exact fuzz_seeds_and_regressions_replay
# The bodies are behind the phone core's `testing` feature.
cargo test -p hermitty-mobile-core --features testing --test fuzz_replay
cargo test -p hermitty-session-proto -p hermitty-tui -p hermitty-tmux-cc -p hermitty-notify \
    -p hermitty-relay-client -p hermitty-sessiond -p hermitty-plugin-agents \
    -p hermitty-mobile-push \
    -p hermitty-crypto -p hermitty-ws -p hermitty-qr -p hermitty-pairing -p hermitty-grant \
    -p hermitty-session-client -p hermitty-broker-client -p hermitty-sync \
    --test fuzz_replay
