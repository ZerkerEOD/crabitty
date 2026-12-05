#!/bin/bash
# Probe: data files (a .toml and a .wasm) inside an app bundle and code
# signing. Two layouts: the files under Contents/MacOS/plugins/x/ and under
# Contents/Resources/plugins/x/. For each, an ad hoc signature of the
# bundle, then `codesign --verify --strict --deep`, then the same after a
# round trip through `ditto -c -k` and `unzip`. Prints FACT lines; never
# fails the step for a "no".
set -u
fact() { printf 'FACT sign %s: %s\n' "$1" "$2"; }
flat() { tr '\n' ' ' | cut -c1-400; }

work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/sign.XXXXXX")
printf 'int main(void) { return 0; }\n' >"$work/main.c"
if ! cc -o "$work/main" "$work/main.c"; then
    fact build "no answer (the C compiler failed)"
    exit 0
fi

for layout in MacOS Resources; do
    app="$work/$layout/Probe.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$app/Contents/$layout/plugins/x"
    cp "$work/main" "$app/Contents/MacOS/Probe"
    cat >"$app/Contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>Probe</string>
  <key>CFBundleIdentifier</key>
  <string>local.facts.probe</string>
  <key>CFBundleName</key>
  <string>Probe</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.0.0</string>
</dict>
</plist>
EOF
    printf 'name = "x"\nversion = "0.0.0"\n' >"$app/Contents/$layout/plugins/x/plugin.toml"
    printf '\000asm\001\000\000\000' >"$app/Contents/$layout/plugins/x/x.wasm"

    out=$(codesign --force -s - "$app" 2>&1)
    fact "$layout sign" "exit $? $(printf %s "$out" | flat)"
    out=$(codesign --verify --strict --deep --verbose=2 "$app" 2>&1)
    fact "$layout verify" "exit $? $(printf %s "$out" | flat)"

    (cd "$work/$layout" && ditto -c -k --keepParent Probe.app Probe.zip)
    mkdir -p "$work/$layout/unzipped"
    (cd "$work/$layout/unzipped" && unzip -q ../Probe.zip)
    out=$(codesign --verify --strict --deep --verbose=2 "$work/$layout/unzipped/Probe.app" 2>&1)
    fact "$layout verify after ditto and unzip" "exit $? $(printf %s "$out" | flat)"
done
rm -rf "$work"
