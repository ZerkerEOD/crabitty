#!/bin/bash
# Probe: a second account on the runner. Makes the account `crabguest1`
# (uid 601, group staff, a home folder), runs `id` as it, has it make a Unix
# socket in its home's .local/state/x/, and checks what root (through sudo)
# can do with that folder and socket, and what getpeereid reports on each
# end. Prints FACT lines; never fails the step for a "no". The workflow
# removes the account in a step that always runs (`second-account.sh
# remove`).
#
# Usage: second-account.sh PATH-TO-facts-macos | remove
set -u
name=crabguest1
home=/Users/$name
fact() { printf 'FACT account %s: %s\n' "$1" "$2"; }
flat() { tr '\n' ' ' | cut -c1-400; }
step() {
    label=$1
    shift
    out=$("$@" 2>&1)
    code=$?
    fact "$label" "exit $code $(printf %s "$out" | flat)"
    return $code
}

if [ "${1:-}" = remove ]; then
    sudo -n pkill -9 -u 601 2>/dev/null
    sudo -n dscl . -delete "/Users/$name" 2>/dev/null
    sudo -n rm -rf "$home"
    echo "account $name removed"
    exit 0
fi

src=$1
step create sudo -n dscl . -create "/Users/$name"
step shell sudo -n dscl . -create "/Users/$name" UserShell /bin/zsh
step real-name sudo -n dscl . -create "/Users/$name" RealName "Facts guest"
step uid sudo -n dscl . -create "/Users/$name" UniqueID 601
step group sudo -n dscl . -create "/Users/$name" PrimaryGroupID 20
step home-record sudo -n dscl . -create "/Users/$name" NFSHomeDirectory "$home"
step home-folder sudo -n mkdir -p "$home"
step home-owner sudo -n chown 601:20 "$home"
step home-mode sudo -n chmod 700 "$home"
step id sudo -n -u "$name" -H id
step home-variable sudo -n -u "$name" -H sh -c 'echo "$HOME"'

# A copy of the probe program every account can run.
bindir=$(mktemp -d /tmp/facts-bin.XXXXXX)
chmod 755 "$bindir"
cp "$src" "$bindir/facts"
chmod 755 "$bindir/facts"

step state-folder sudo -n -u "$name" -H mkdir -p "$home/.local/state/x"
sock=$home/.local/state/x/s
sudo -n -u "$name" -H "$bindir/facts" sock-listen "$sock" &
listener=$!
for _ in $(seq 50); do
    sudo -n test -S "$sock" && break
    sleep 0.1
done
step root-stat-folder sudo -n stat "$home/.local/state/x"
step root-list-folder sudo -n ls -la "$home/.local/state/x"
step runner-stat-folder stat "$home/.local/state/x"
# The runner's own account first (expected to be refused by the home
# folder's mode), then root.
"$bindir/facts" sock-connect "$sock"
sudo -n "$bindir/facts" sock-connect "$sock"
wait "$listener"
rm -rf "$bindir"
