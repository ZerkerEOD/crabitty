#!/usr/bin/env bash
# Sharing sessions between real accounts: the job for a throwaway rootful
# container. It makes three accounts (the owner, uid 1000, and two others,
# 1001 and 1002), builds the workspace as the owner, and runs the test
# binary `crates/sessiond/tests/two_accounts.rs` as root, which starts the
# daemon as the owner and each client as its account with `setpriv`.
#
# It changes the system it runs on (accounts, /tmp, /run), so it refuses to
# run anywhere but inside a container, and only when asked by name:
#
#   TWO_ACCOUNTS_IN_CONTAINER=yes scripts/two-accounts.sh /path/to/checkout
#
# Nothing else calls this script, and no other recipe runs it.
set -euo pipefail

die() {
    echo "two-accounts: $*" >&2
    exit 2
}

[ "${TWO_ACCOUNTS_IN_CONTAINER:-}" = yes ] ||
    die "set TWO_ACCOUNTS_IN_CONTAINER=yes, inside a throwaway container only"
[ "$(id -u)" = 0 ] || die "it must run as root inside the container"
# A container leaves one of these marks; a host normally has none.
if [ ! -f /.dockerenv ] && [ ! -f /run/.containerenv ] &&
    ! grep -qaE '(docker|podman|containerd|lxc|libpod)' /proc/1/cgroup 2>/dev/null; then
    die "this does not look like a container; refusing to add accounts here"
fi
command -v setpriv >/dev/null || die "setpriv is needed (util-linux)"
command -v useradd >/dev/null || die "useradd is needed (shadow-utils / passwd)"

src=${1:?the checkout to build, as an absolute path}
[ -d "$src/crates/sessiond" ] || die "$src is not a checkout of the workspace"

owner=share-owner
guest1=share-guest1
guest2=share-guest2

make_account() { # name uid (another free number when that one is taken)
    getent passwd "$1" >/dev/null && return
    if getent passwd "$2" >/dev/null; then
        useradd --create-home --user-group --shell /bin/bash "$1"
    else
        useradd --create-home --uid "$2" --user-group --shell /bin/bash "$1"
    fi
}
make_account "$owner" 1000
make_account "$guest1" 1001
make_account "$guest2" 1002

# The owner builds in its own copy, with its own target folder.
work=/home/$owner/checkout
rm -rf "$work"
cp -a "$src" "$work"
chown -R "$owner:$owner" "$work"
# The toolchain must be readable by the owner (the container's image puts
# it there; nothing is installed here).
cargo_home=${CARGO_HOME:-/root/.cargo}
rustup_home=${RUSTUP_HOME:-/root/.rustup}
as_owner() {
    setpriv --reuid="$(id -u "$owner")" --regid="$(id -g "$owner")" --clear-groups -- \
        env -i HOME="/home/$owner" USER="$owner" PATH="$cargo_home/bin:/usr/local/bin:/usr/bin:/bin" \
        CARGO_HOME="$cargo_home" RUSTUP_HOME="$rustup_home" CARGO_TARGET_DIR="$work/target" \
        bash -c "cd '$work' && $*"
}
as_owner "cargo build --workspace --all-features --bins && cargo test -p crabitty-sessiond --test two_accounts --no-run"

# The guests run the built programs and the test binary itself.
chmod o+x "/home/$owner" "$work"
chmod -R a+rX "$work/target"

bin=$(find "$work/target/debug/deps" -maxdepth 1 -type f -perm -u+x -name 'two_accounts-*' | head -n 1)
[ -n "$bin" ] || die "the test binary was not built"

# The container's real /tmp is the base: nothing points it elsewhere.
unset CRABITTY_SHARE_BASE
export CRABITTY_TEST_ACCOUNTS="$owner,$guest1,$guest2"
export CRABITTY_TEST_BIN_DIR="$work/target/debug"
# Each test on its own, so one that fails leaves the others to run.
failed=""
for t in sharing_between_real_accounts a_paired_read_write_device_is_not_an_admin \
    a_root_service_ignores_a_guests_folders; do
    echo "== $t"
    code=0
    "$bin" --ignored --exact --test-threads=1 --nocapture "$t" || code=$?
    echo "OBSERVED: $t exit $code"
    [ "$code" = 0 ] || failed="$failed $t"
done
if [ -n "$failed" ]; then
    echo "two-accounts: failed:$failed"
    exit 1
fi
echo "two-accounts: passed"
