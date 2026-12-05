#!/usr/bin/env bash
# Signs a built application bundle and checks the signature strictly:
# `scripts/macos/sign.sh <path/to/Name.app> [identity]`. Runs on a Mac only.
#
# identity `-` (the default) signs ad hoc: no certificate, no timestamp,
# otherwise exactly as a release is signed (the hardened runtime, the same
# identifiers, the same entitlement files), so that every step of a release
# signature runs before a certificate exists. Any other identity (the name
# or SHA-1 hash of a "Developer ID Application" certificate in a keychain)
# signs with a secure timestamp from Apple, as notarisation requires.
#
# Environment:
#   SIGN_KEYCHAIN     the keychain holding the identity (default: the
#                     search list);
#   ENTITLEMENTS_DIR  the folder of entitlement files (default
#                     packaging/macos). A program named N is signed with
#                     N.entitlements from there when that file exists, and
#                     with no entitlements otherwise.
#
# No entitlement files are shipped: the window app and the background
# session service load precompiled plugin code under the hardened runtime
# without any (shown on GitHub's macOS 15 runner with an ad hoc signature).
# A file that would allow a debugger to attach (get-task-allow) is refused:
# notarisation rejects it.
#
# The order is inside out, and nothing is signed with --deep:
#   1. every program of a bundled plugin, wherever it lies under
#      Contents/MacOS/plugins or Contents/Resources/plugins, with the
#      identifier <bundle id>.plugin.<plugin id> (plus .<file name> when a
#      plugin has more than one program);
#   2. every other program in Contents/MacOS but the bundle's executable,
#      with the identifier <bundle id>.<name without the executable's name
#      and dash> (the window app is <bundle id>.gui, and so on);
#   3. the bundle itself, which signs its executable, with the bundle id.
# The identifiers never change between versions, so the designated
# requirement of each program stays the same and the Keychain keeps
# trusting the plugin tool across updates once the app is signed with a
# certificate.
#
# Then it verifies: the bundle with `codesign --verify --deep --strict`, and
# every program in the bundle on its own, each of which must carry the
# hardened runtime flag.
#
# `scripts/macos/sign.sh --notarise <Name.app | file.dmg>` sends an app or
# a disk image signed with a certificate to Apple's notary service, waits
# for the answer, prints Apple's log when it is not Accepted, and staples
# the ticket to it, so that Gatekeeper accepts it without asking Apple.
# (An app is sent packed in a zip, which cannot be stapled itself; the app
# is stapled.) It reads an App Store Connect API key from the environment:
#   NOTARY_KEY_FILE   the path of the key's .p8 file;
#   NOTARY_KEY_ID     the key's id;
#   NOTARY_ISSUER_ID  the issuer id of the team.
# Written for the bash 3.2 macOS ships.
set -euo pipefail

if [ "${1:-}" = --notarise ]; then
    target=${2:?usage: sign.sh --notarise <Name.app | file.dmg>}
    target=${target%/}
    : "${NOTARY_KEY_FILE:?the notary key file is not set}"
    : "${NOTARY_KEY_ID:?the notary key id is not set}"
    : "${NOTARY_ISSUER_ID:?the notary issuer id is not set}"
    auth=(--key "$NOTARY_KEY_FILE" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID")
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    case "$target" in
    *.app)
        upload="$work/$(basename "${target%.app}").zip"
        ditto -c -k --keepParent "$target" "$upload"
        ;;
    *.dmg) upload=$target ;;
    *)
        echo "sign: only an .app or a .dmg can be notarised and stapled" >&2
        exit 2
        ;;
    esac
    echo "sign: sending $(basename "$target") to the notary service"
    # notarytool exits 0 for every answer it received, Invalid included:
    # the status in its answer decides.
    xcrun notarytool submit "$upload" "${auth[@]}" --wait --timeout 1h \
        --output-format json >"$work/answer.json" || true
    cat "$work/answer.json"
    echo
    status=$(plutil -extract status raw -o - "$work/answer.json" 2>/dev/null || echo unknown)
    id=$(plutil -extract id raw -o - "$work/answer.json" 2>/dev/null || true)
    if [ "$status" != Accepted ]; then
        echo "sign: the notary service answered $status" >&2
        if [ -n "$id" ]; then
            xcrun notarytool log "$id" "${auth[@]}" || true
        fi
        exit 1
    fi
    if [ -n "$id" ]; then
        # Accepted can still carry warnings; the log lists them.
        xcrun notarytool log "$id" "${auth[@]}" || true
    fi
    xcrun stapler staple "$target"
    xcrun stapler validate "$target"
    case "$target" in
    *.app) spctl --assess --type execute --verbose=4 "$target" ;;
    *.dmg) spctl --assess --type open --context context:primary-signature --verbose=4 "$target" ;;
    esac
    echo "sign: $target notarised and stapled"
    exit 0
fi

app=${1:?usage: sign.sh <path/to/Name.app> [identity]}
identity=${2:--}
root=$(cd "$(dirname "$0")/../.." && pwd)
ent_dir=${ENTITLEMENTS_DIR:-$root/packaging/macos}
app=${app%/}
contents="$app/Contents"
plist="$contents/Info.plist"
if [ ! -f "$plist" ]; then
    echo "sign: $plist is missing; is $app an application bundle?" >&2
    exit 2
fi
app_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$plist")
main=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$plist")

if [ "$identity" = - ]; then
    timestamp=--timestamp=none
    kind="ad hoc"
else
    timestamp=--timestamp
    kind="with a certificate"
fi
# bash 3.2 treats an empty array as unset under `set -u`: the keychain
# arguments are expanded with ${kc[@]+...}.
kc=()
if [ -n "${SIGN_KEYCHAIN:-}" ]; then
    kc=(--keychain "$SIGN_KEYCHAIN")
fi

# Through a variable, not a pipe into `grep -q`: with pipefail, grep
# leaving early can fail the pipe.
is_macho() {
    case "$(file -b "$1")" in
    Mach-O*) return 0 ;;
    esac
    return 1
}

# sign_one <path> <identifier> <entitlement name>
sign_one() {
    local path=$1 ident=$2 ent_name=$3
    local ent="$ent_dir/$ent_name.entitlements"
    local args=(--force --sign "$identity" --options runtime "$timestamp" --identifier "$ident")
    if [ -f "$ent" ]; then
        if grep -q 'get-task-allow' "$ent"; then
            echo "sign: $ent allows a debugger to attach (get-task-allow); refused" >&2
            exit 1
        fi
        plutil -lint "$ent" >/dev/null
        args+=(--entitlements "$ent")
        echo "sign: $ident with $ent"
    else
        echo "sign: $ident"
    fi
    codesign "${args[@]}" ${kc[@]+"${kc[@]}"} "$path"
}

# Extended attributes (Finder information, quarantine marks) on any file
# make codesign refuse the bundle.
xattr -cr "$app"

# 1. The plugins' programs. The plugin id is the folder right under
#    `plugins`.
for plugins_dir in "$contents/MacOS/plugins" "$contents/Resources/plugins"; do
    [ -d "$plugins_dir" ] || continue
    for dir in "$plugins_dir"/*/; do
        [ -d "$dir" ] || continue
        dir=${dir%/}
        id=$(basename "$dir")
        progs="$(find "$dir" -type f | while IFS= read -r f; do
            if is_macho "$f"; then echo "$f"; fi
        done)"
        [ -n "$progs" ] || continue
        count=$(printf '%s\n' "$progs" | wc -l | tr -d ' ')
        printf '%s\n' "$progs" | while IFS= read -r f; do
            ident="$app_id.plugin.$id"
            if [ "$count" -gt 1 ]; then
                ident="$ident.$(basename "$f")"
            fi
            sign_one "$f" "$ident" "$(basename "$f")"
        done
    done
done

# 2. The programs beside the bundle's executable.
for f in "$contents/MacOS"/*; do
    [ -f "$f" ] || continue
    name=$(basename "$f")
    [ "$name" != "$main" ] || continue
    if ! is_macho "$f"; then
        echo "sign: $f is not a program; data belongs in Contents/Resources" >&2
        exit 1
    fi
    sign_one "$f" "$app_id.${name#"$main"-}" "$name"
done

# 3. The bundle, last: this signs its executable and seals every file.
sign_one "$app" "$app_id" "$main"

# The checks.
echo "sign: verifying the bundle"
codesign --verify --deep --strict --verbose=2 "$app"
failed=0
err=$(mktemp)
while IFS= read -r f; do
    is_macho "$f" || continue
    if ! codesign --verify --strict "$f" 2>"$err"; then
        echo "sign: FAILED: $f: $(cat "$err")" >&2
        failed=1
        continue
    fi
    flags=$(codesign -d --verbose=2 "$f" 2>&1 | sed -n 's/^CodeDirectory .*flags=\([^ ]*\).*/\1/p')
    case "$flags" in
    *runtime*) echo "sign: ok $f ($flags)" ;;
    *)
        echo "sign: FAILED: $f lacks the hardened runtime (flags $flags)" >&2
        failed=1
        ;;
    esac
done <<EOF
$(find "$contents" -type f)
EOF
rm -f "$err"
if [ "$failed" != 0 ]; then
    exit 1
fi
codesign -d --verbose=2 "$app" 2>&1 | grep -E '^(Identifier|Format|CodeDirectory|Signature|Authority|Timestamp|TeamIdentifier)' || true
echo "sign: $app signed $kind and verified"
