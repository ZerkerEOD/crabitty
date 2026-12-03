#!/usr/bin/env bash
# The C compiler and archiver for aarch64-apple-darwin during `just
# check-macos` (check.sh), where no Apple SDK exists. It compiles nothing: as
# a compiler it writes an empty object to the `-o` path, as an archiver an
# empty archive. A type check links neither. Never use it for a build.
#
# The build scripts' C helper (the `cc` crate) first asks what kind of
# compiler this is: `-E` on a probe file is answered as clang, and the
# cl-style probe `-?` fails, so the helper passes clang-style flags.
set -euo pipefail
out=
archive=
prev=
for a in "$@"; do
    case $a in
    '-?') exit 1 ;;
    -E)
        echo '"clang"'
        exit 0
        ;;
    esac
    [ "$prev" = -o ] && out=$a
    case $a in
    *.a) [ -z "$archive" ] && archive=$a ;;
    esac
    prev=$a
done
if [ -n "$out" ]; then
    : >"$out"
elif [ -n "$archive" ]; then
    printf '!<arch>\n' >"$archive"
fi
