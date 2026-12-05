#!/bin/bash
# Sharing sessions between real accounts on a macOS CI runner: the job of
# the macOS workflow. It makes three ordinary accounts with dscl (the
# owner and two others), copies the built programs and the test binary of
# `crates/sessiond/tests/two_accounts.rs` to a folder owned by root that
# every account can read (the runner's home is not readable by others),
# and runs that binary as root through sudo; the binary starts the daemon
# as the owner and each client as its account (`sudo -n -u NAME -H`).
#
# It changes the machine it runs on (accounts, /Users, /tmp, root's own
# folders), so it refuses to run anywhere but on a GitHub Actions macOS
# runner. The accounts get no password: nobody can log in as them; root
# starts their processes. `remove` takes away everything `run` made and is
# meant for a workflow step that always runs.
#
#   scripts/two-accounts-macos.sh run TARGET-FOLDER   (e.g. target/debug)
#   scripts/two-accounts-macos.sh remove
#
# Every check prints what it saw on a line starting with OBSERVED; a step
# that cannot run prints SKIPPED with the reason. `run` exits 1 when a
# test failed, 0 when every test passed or none could run.
set -u

die() {
    echo "two-accounts: $*" >&2
    exit 2
}

[ "${CI:-}" = true ] || die "refusing: CI is not true (this runs on a CI runner only)"
[ "${GITHUB_ACTIONS:-}" = true ] || die "refusing: GITHUB_ACTIONS is not true"
[ "${RUNNER_OS:-}" = macOS ] || die "refusing: RUNNER_OS is not macOS"
[ "$(uname -s)" = Darwin ] || die "refusing: this is not macOS"
sudo -n true 2>/dev/null || die "sudo without a password is needed"

# The product's names (crates/brand): the test binary reads its variables
# under this prefix, and root's own daemon keeps its folders under this
# name.
prefix=CRABITTY
dir_name=crabitty

names="share-owner share-guest1 share-guest2"
bindir=/private/var/two-accounts-bin
rundir=/private/var/run/$dir_name-two-accounts
# The uids, once made, for `remove` (which runs in another step).
uid_file=${RUNNER_TEMP:-/tmp}/two-accounts-uids

uid_of() { # name -> uid, or nothing
    dscl . -read "/Users/$1" UniqueID 2>/dev/null | awk '{print $2}'
}

remove() {
    for name in $names; do
        uid=$(uid_of "$name")
        if [ -z "$uid" ] && [ -f "$uid_file" ]; then
            uid=$(awk -v n="$name" '$1 == n {print $2}' "$uid_file")
        fi
        if [ -n "$uid" ]; then
            sudo -n pkill -9 -u "$uid" 2>/dev/null
            sudo -n rm -rf "/private/tmp/$dir_name-share-$uid" \
                "/private/tmp/two-accounts-ro-$uid" "/private/tmp/two-accounts-rw-$uid" \
                "/private/tmp/two-accounts-root-$uid" "/private/tmp/two-accounts-sent-$uid" \
                "/private/tmp/two-accounts-plant-$uid"
        fi
        if dscl . -read "/Users/$name" >/dev/null 2>&1; then
            sudo -n dscl . -delete "/Users/$name" && echo "two-accounts: account $name removed"
        fi
        sudo -n rm -rf "/Users/$name"
    done
    # Root's own daemon and what it left in root's folders.
    sudo -n pkill -9 -u 0 -x "$dir_name-session" 2>/dev/null
    for d in .local/state .local/share .cache .config; do
        sudo -n rm -rf "/private/var/root/$d/$dir_name"
    done
    sudo -n rm -rf "$bindir" "$rundir"
    rm -f "$uid_file"
    echo "two-accounts: removed"
}

if [ "${1:-}" = remove ]; then
    remove
    exit 0
fi
[ "${1:-}" = run ] || die "usage: $0 run TARGET-FOLDER | remove"
target=${2:?the target folder the programs were built in, such as target/debug}

echo "OBSERVED: $(sw_vers -productName) $(sw_vers -productVersion) build $(sw_vers -buildVersion), $(uname -m)"
echo "OBSERVED: runner $(id)"
echo "OBSERVED: sudo $(sudo -V 2>/dev/null | head -n 1)"

cli=$target/$dir_name
session=$target/$dir_name-session
test_bin=$(find "$target/deps" -maxdepth 1 -type f -perm +111 -name 'two_accounts-*' ! -name '*.d' 2>/dev/null | head -n 1)
for f in "$cli" "$session" "$test_bin"; do
    if [ -z "$f" ] || [ ! -x "$f" ]; then
        echo "SKIPPED: two accounts: a built program is missing (${f:-the test binary}); the build step failed"
        exit 0
    fi
done

# A uid from 550 up that no account has.
free_uid() {
    taken=$(dscl . -list /Users UniqueID | awk '{print $2}')
    u=$1
    while printf '%s\n' "$taken" | grep -qx "$u"; do
        u=$((u + 1))
    done
    echo "$u"
}

: >"$uid_file"
next=550
for name in $names; do
    if dscl . -read "/Users/$name" >/dev/null 2>&1; then
        echo "SKIPPED: two accounts: an account $name exists already on this runner"
        exit 0
    fi
    uid=$(free_uid "$next")
    next=$((uid + 1))
    home=/Users/$name
    made=yes
    for args in "" "UserShell /bin/bash" "RealName Sharing-test" "UniqueID $uid" \
        "PrimaryGroupID 20" "NFSHomeDirectory $home"; do
        # shellcheck disable=SC2086 # the attribute and its value are two words
        if ! sudo -n dscl . -create "/Users/$name" $args; then
            echo "OBSERVED: dscl -create /Users/$name $args failed"
            made=no
        fi
    done
    sudo -n mkdir -p "$home" && sudo -n chown "$uid:20" "$home" && sudo -n chmod 700 "$home" || made=no
    echo "$name $uid" >>"$uid_file"
    if [ "$made" != yes ]; then
        echo "SKIPPED: two accounts: the account $name could not be made"
        exit 0
    fi
    echo "OBSERVED: account $name: $(sudo -n -u "$name" -H id 2>&1), HOME $(sudo -n -u "$name" -H sh -c 'echo "$HOME"' 2>&1)"
done
owner=$(echo "$names" | awk '{print $1}')

# The programs, where every account can read and run them.
sudo -n rm -rf "$bindir"
sudo -n mkdir -p "$bindir"
sudo -n cp "$cli" "$session" "$bindir/"
sudo -n cp "$test_bin" "$bindir/two_accounts"
sudo -n chown -R root:wheel "$bindir"
sudo -n chmod 755 "$bindir" "$bindir"/*
ls -l "$bindir"

# Before anything ran: root's process table names no daemon of the owner.
echo "OBSERVED: daemons running before the tests: $(pgrep -lf "$dir_name-session" | tr '\n' ' ')"

failed=""
# Most seconds one test may take; then it and what it started are ended
# and it counts as failed (the step's own limit would end the whole job:
# three tests at this limit stay inside the step's 30 minutes).
limit=420
run_test() { # test name
    echo "== $1"
    (
        # Ended by the lines after the test: the wait is given up and the
        # sleep ended, and nothing more is said.
        trap 'kill "$sleeper" 2>/dev/null; exit 0' TERM
        sleep "$limit" &
        sleeper=$!
        wait "$sleeper"
        echo "OBSERVED: $1 still ran after $limit s; ended"
        sudo -n pkill -9 -f "$bindir/two_accounts"
    ) &
    watchdog=$!
    sudo -n /usr/bin/env -i \
        PATH=/usr/local/bin:/usr/bin:/bin HOME=/private/var/root USER=root LOGNAME=root \
        CI=true GITHUB_ACTIONS=true RUNNER_OS=macOS \
        "${prefix}_TEST_ACCOUNTS=$(echo "$names" | tr ' ' ',')" \
        "${prefix}_TEST_BIN_DIR=$bindir" \
        ${TWO_ACCOUNTS_RUN_AS:+"${prefix}_TEST_ACCOUNTS_RUN_AS=$TWO_ACCOUNTS_RUN_AS"} \
        "$bindir/two_accounts" --ignored --exact --test-threads=1 --nocapture "$1"
    code=$?
    kill "$watchdog" 2>/dev/null
    wait "$watchdog" 2>/dev/null
    # What the test started as the accounts and did not end.
    for name in $names; do
        uid=$(uid_of "$name")
        left=$(pgrep -lu "$uid" 2>/dev/null | tr '\n' ' ')
        if [ -n "$left" ]; then
            echo "OBSERVED: $1 left running as $name: $left"
            sudo -n pkill -9 -u "$uid"
        fi
    done
    echo "OBSERVED: $1 exit $code"
    [ "$code" = 0 ] || failed="$failed $1"
}
# Each test on its own, so one that fails or hangs leaves the others to run.
run_test sharing_between_real_accounts
run_test a_paired_read_write_device_is_not_an_admin
run_test a_root_service_ignores_a_guests_folders

echo "OBSERVED: the owner's state folder after the tests:"
sudo -n ls -la "/Users/$owner/.local/state/$dir_name" 2>&1 | sed 's/^/  /'
echo "OBSERVED: root's state folder after the tests:"
sudo -n ls -la "/private/var/root/.local/state/$dir_name" 2>&1 | sed 's/^/  /'

if [ -n "$failed" ]; then
    echo "two-accounts: failed:$failed"
    exit 1
fi
echo "two-accounts: passed"
