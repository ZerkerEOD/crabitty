#!/usr/bin/env bash
# Exit test E9, static half (docs/specs/mobile.md 20.4, 6.2, 6.3, 15.2 P2,
# P6, P16): what the mobile repository's manifests, entitlements and
# sources promise about storage, read without a compiler.
#
# Android (android/app/src/main):
#   - the manifest says android:allowBackup="false" and
#     android:fullBackupContent="false" and names data extraction rules;
#     no other source manifest turns backups on;
#   - those rules exclude every domain from cloud backup and from device
#     transfer (root, file, database, sharedpref, external and the
#     device_ variants);
#   - the core's state directory is the app's files directory (excluded
#     above) and the wrapped key store keeps its files in the no-backup
#     directory.
# iOS (ios/):
#   - the app's and the extension's entitlements name exactly one keychain
#     access group, $(AppIdentifierPrefix)$(BRAND_KEYCHAIN_GROUP), and
#     exactly one App Group, $(BRAND_APP_GROUP);
#   - every keychain item the app writes is ...ThisDeviceOnly and none is
#     synchronizable;
#   - the state directories are marked excluded from backup.
#
# The repository is <ENV_PREFIX>_MOBILE_REPO, else the sibling checkout
# <BINARY_NAME>-mobile. Without it: a `skipping:` line (never a pass).
# Generated build output (build/, .gradle/) is ignored.
set -uo pipefail
cd "$(dirname "$0")/../.."
root=$(pwd)
prefix=$(sed -n 's/^pub const ENV_PREFIX: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
bin=$(sed -n 's/^pub const BINARY_NAME: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
var="${prefix}_MOBILE_REPO"
m=${!var:-}
if [ -z "$m" ]; then
    m="$root/../$bin-mobile"
    if [ ! -d "$m" ]; then
        main=$(git -C "$root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
        [ -n "$main" ] && m="$(dirname "$main")/../$bin-mobile"
    fi
fi
if [ ! -d "$m/android" ] || [ ! -d "$m/ios" ]; then
    echo "skipping: E9 static: the mobile repository was not found (set $var)"
    exit 0
fi
m=$(cd "$m" && pwd)
fail=0
bad() {
    echo "E9 static: $*"
    fail=1
}
ok() { echo "ok: $*"; }

# ------------------------------------------------------------- Android
man="$m/android/app/src/main/AndroidManifest.xml"
if [ ! -f "$man" ]; then
    bad "$man is missing"
else
    grep -q 'android:allowBackup="false"' "$man" && ok "allowBackup=false" || bad "allowBackup is not false"
    grep -q 'android:fullBackupContent="false"' "$man" && ok "fullBackupContent=false" ||
        bad "fullBackupContent is not false (Android 11 and lower)"
    rules=$(sed -n 's/.*android:dataExtractionRules="@xml\/\([^"]*\)".*/\1/p' "$man")
    if [ -z "$rules" ]; then
        bad "no android:dataExtractionRules"
    else
        f="$m/android/app/src/main/res/xml/$rules.xml"
        if [ ! -f "$f" ]; then
            bad "$f is missing"
        else
            for section in cloud-backup device-transfer; do
                body=$(perl -0777 -ne "print \$1 if /<$section>(.*?)<\/$section>/s" "$f")
                for d in root file database sharedpref external device_root device_file device_database device_sharedpref; do
                    grep -q "<exclude domain=\"$d\" path=\".\" */>" <<<"$body" ||
                        bad "$rules.xml: $section does not exclude domain $d"
                    grep -q '<include' <<<"$body" && bad "$rules.xml: $section includes something"
                done
            done
            [ "$fail" -eq 0 ] && ok "extraction rules exclude every domain"
        fi
    fi
fi
while IFS= read -r -d '' f; do
    if grep -q 'android:allowBackup="true"' "$f"; then
        bad "$f turns backups on"
    fi
done < <(find "$m/android" \( -name build -o -name .gradle \) -prune -o -name AndroidManifest.xml -print0)
appcore=$(grep -rl 'fun stateDir' "$m/android/app/src/main" 2>/dev/null | head -1)
if [ -n "$appcore" ] && grep -q 'fun stateDir(context: Context): String = context.filesDir' "$appcore"; then
    ok "the state directory is filesDir (excluded by the rules)"
else
    bad "the core's state directory is not the app's filesDir (check it is excluded from backup)"
fi
wks=$(grep -rl 'class WrappedKeyStore' "$m/android/app/src/main" | head -1)
if [ -n "$wks" ] && grep -q 'noBackupFilesDir' "$wks"; then
    ok "the wrapped key store lives in noBackupFilesDir"
else
    bad "the wrapped key store does not use noBackupFilesDir"
fi

# ------------------------------------------------------------------ iOS
for e in "$m/ios/App/App.entitlements" "$m/ios/NotificationService/NotificationService.entitlements"; do
    if [ ! -f "$e" ]; then
        bad "$e is missing"
        continue
    fi
    groups=$(perl -0777 -ne 'print "$1\n" while /<key>keychain-access-groups<\/key>\s*<array>(.*?)<\/array>/sg' "$e" |
        grep -o '<string>[^<]*</string>')
    [ "$groups" = '<string>$(AppIdentifierPrefix)$(BRAND_KEYCHAIN_GROUP)</string>' ] &&
        ok "$(basename "$e"): one keychain access group, the app's own" ||
        bad "$(basename "$e"): keychain access groups are not exactly the app's own: $groups"
    apps=$(perl -0777 -ne 'print "$1\n" while /<key>com.apple.security.application-groups<\/key>\s*<array>(.*?)<\/array>/sg' "$e" |
        grep -o '<string>[^<]*</string>')
    [ "$apps" = '<string>$(BRAND_APP_GROUP)</string>' ] &&
        ok "$(basename "$e"): one App Group" ||
        bad "$(basename "$e"): App Groups are not exactly the app's: $apps"
done
swift=$(find "$m/ios" \( -name build -o -name DerivedData \) -prune -o -name '*.swift' -print \
    | grep -v -E '/(AppTests|AppUITests)/')
writes=$(grep -l 'kSecAttrAccessible' $swift 2>/dev/null)
if [ -z "$writes" ]; then
    bad "no keychain item sets kSecAttrAccessible"
else
    for f in $writes; do
        if grep -n 'kSecAttrAccessible[A-Za-z]*' "$f" | grep -o 'kSecAttrAccessible[A-Za-z]*' |
            grep -v -x -E 'kSecAttrAccessible|kSecAttrAccessible[A-Za-z]*ThisDeviceOnly' | grep -q .; then
            bad "$f: a keychain accessibility that is not ...ThisDeviceOnly"
        fi
    done
    [ "$fail" -eq 0 ] && ok "keychain items are ThisDeviceOnly"
fi
if grep -n 'kSecAttrSynchronizable' $swift 2>/dev/null | grep -v -E 'kCFBooleanFalse|false' | grep -q .; then
    bad "a synchronizable keychain item"
fi
excluded=$(grep -l 'isExcludedFromBackup = true' $swift 2>/dev/null | wc -l)
[ "$excluded" -ge 2 ] && ok "the app's and the extension's state directories are excluded from backup" ||
    bad "the state directories are not both marked isExcludedFromBackup ($excluded files)"

[ "$fail" -eq 0 ] && echo "E9 static ok ($m)"
exit $fail
