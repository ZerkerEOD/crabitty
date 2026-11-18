#!/usr/bin/env bash
# CI disk budget (the hosted Linux runner has about 14 GB free): deletes
# the test and binary executables in <target>/debug/deps once the step that
# ran them is over. Every integration test file is an executable of its own
# that links the whole daemon, so they are most of the target directory.
# Libraries, proc-macros and build-script outputs stay, so later steps
# reuse them; cargo builds an executable again if a later step needs it.
#
#   scripts/ci-free-test-binaries.sh [target-dir]   (default: $CARGO_TARGET_DIR or target)
set -euo pipefail
deps=${1:-${CARGO_TARGET_DIR:-target}}/debug/deps
[ -d "$deps" ] || exit 0
before=$(du -sm "$deps" | cut -f1)
find "$deps" -maxdepth 1 -type f -perm -u+x \
    ! -name '*.so' ! -name '*.rlib' ! -name '*.rmeta' ! -name '*.d' -delete
echo "executables removed from $deps: $before MB -> $(du -sm "$deps" | cut -f1) MB"
