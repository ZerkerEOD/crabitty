#!/usr/bin/env bash
# `just mobile-brand [mobile-root]` (docs/specs/mobile.md 19.3): writes the
# mobile repository's brand files from crabitty-brand (Gradle properties,
# Android values, iOS xcconfig). Default root: ../<mobile repo>.
set -euo pipefail
cd "$(dirname "$0")/../.."
gen() { cargo run -q --offline -p crabitty-brand --features gen --bin brand-gen -- "$@"; }
root=${1:-"$(pwd)/../$(gen mobile-repo-name)"}
gen mobile "$root"
