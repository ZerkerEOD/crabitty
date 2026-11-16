#!/usr/bin/env bash
# Builds plugin.wasm, the component named in plugin.toml.
# Needs Go >= 1.27.1 and componentize-go 0.5.3 on PATH (sdk/go/README.md).
set -euo pipefail
cd "$(dirname "$0")"
componentize-go build -o plugin.wasm
ls -l plugin.wasm
