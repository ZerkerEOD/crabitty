#!/bin/bash
# Probe: the hardened runtime and the plugin runtime. Precompiles a small
# component with wasm-compile, then signs copies of wasm-load ad hoc with
# the hardened runtime three ways (no entitlements, allow-jit,
# allow-unsigned-executable-memory) and runs each; a copy that is not
# re-signed is the baseline. On a failure it prints the newest crash
# report. Prints FACT lines; never fails the step for a "no".
#
# Usage: wasm-sign.sh PATH-TO-wasm-compile PATH-TO-wasm-load
set -u
compile=$1
load=$2
fact() { printf 'FACT wasm %s: %s\n' "$1" "$2"; }
flat() { tr '\n' ' ' | cut -c1-600; }
reports=$HOME/Library/Logs/DiagnosticReports

work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/wasm.XXXXXX")
"$compile" "$work/c.cwasm" || {
    fact compile "no answer (wasm-compile failed)"
    exit 0
}

for variant in baseline none allow-jit allow-unsigned-executable-memory; do
    exe=$work/load-$variant
    cp "$load" "$exe"
    case $variant in
    baseline) ;;
    none)
        out=$(codesign --force -s - --options runtime "$exe" 2>&1)
        fact "$variant sign" "exit $? $(printf %s "$out" | flat)"
        ;;
    *)
        cat >"$work/$variant.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.apple.security.cs.$variant</key>
  <true/>
</dict>
</plist>
EOF
        out=$(codesign --force -s - --options runtime --entitlements "$work/$variant.plist" "$exe" 2>&1)
        fact "$variant sign" "exit $? $(printf %s "$out" | flat)"
        ;;
    esac
    out=$(codesign -d --verbose=2 --entitlements - "$exe" 2>&1 | grep -E 'flags=|Signature|cs\.' )
    fact "$variant signature" "$(printf %s "$out" | flat)"
    before=$(ls -t "$reports" 2>/dev/null | head -1)
    "$exe" "$work/c.cwasm" "$variant"
    code=$?
    fact "$variant ran to the end" "$([ $code = 0 ] && echo yes || echo no) (exit $code)"
    if [ $code != 0 ]; then
        sleep 2
        newest=$(ls -t "$reports" 2>/dev/null | head -1)
        if [ -n "$newest" ] && [ "$newest" != "$before" ]; then
            echo "== newest crash report: $newest"
            head -c 4000 "$reports/$newest"
            echo
        else
            echo "== no new crash report"
        fi
    fi
done
rm -rf "$work"
