#!/usr/bin/env bash
# Replays committed fuzz seeds and regressions on stable, run by
# `just fuzz-regressions` and by CI (the same script, so the two cannot
# drift). See the justfile comment.
set -euo pipefail
cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml
cargo test -p crabitty-plugin-package --test archive_hostile -- fuzz_corpus_replays
cargo test -p crabitty-plugin-rpc --test wire_mutation -- fuzz_seeds_and_regressions_replay
cargo test -p crabitty-plugin-api --test manifest_fuzz_replay -- fuzz_seeds_and_regressions_replay
cargo test -p crabitty-config --test config_fuzz_replay -- fuzz_seeds_and_regressions_replay
cargo test -p crabitty-config --test layout_fuzz_replay -- layout_fuzz_seeds_and_regressions_replay
cargo test -p crabitty-config --test trust_fuzz_replay -- trust_fuzz_seeds_and_regressions_replay
cargo test -p crabitty-config --test account_fuzz_replay -- account_fuzz_seeds_and_regressions_replay
cargo test -p crabitty-plugin-tool --test plain_http_fuzz_replay
cargo test -p crabitty-ipc --test hostile_bytes -- committed_seeds_and_regressions_replay
cargo test -p crabitty-placement --test fuzz_replay
# What git prints and what a repository's own files hold.
cargo test -p crabitty-gitread --test fuzz_replay
cargo test -p crabitty-plugin-repositories --test read_fuzz_replay
# The session executable has no library: its replay test includes the MCP
# server's pure modules as files.
cargo test -p crabitty-session --test fuzz_replay
cargo test -p crabitty-plugin-audit-log --test record_mutation -- --exact fuzz_seeds_and_regressions_replay
cargo test -p crabitty-plugin-ssh-manager --test hostile -- --exact fuzz_seeds_and_regressions_replay
# The bodies are behind the phone core's `testing` feature.
cargo test -p crabitty-mobile-core --features testing --test fuzz_replay
cargo test -p crabitty-session-proto -p crabitty-tui -p crabitty-tmux-cc -p crabitty-notify \
    -p crabitty-relay-client -p crabitty-sessiond -p crabitty-plugin-agents \
    -p crabitty-mobile-push \
    -p crabitty-crypto -p crabitty-ws -p crabitty-qr -p crabitty-pairing -p crabitty-grant \
    -p crabitty-session-client -p crabitty-broker-client -p crabitty-sync \
    -p crabitty-core -p crabitty-pty \
    --test fuzz_replay
