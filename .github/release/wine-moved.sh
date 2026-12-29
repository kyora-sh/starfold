#!/usr/bin/env bash
# wine-moved.sh <exe> [arguments...]: runs a 64-bit exe in Wine with the address it asks for taken
# (/base-taken.so, from base-taken.c), so that Wine loads it at another one, as Windows usually
# does. It fails when the exe does, and when Wine didn't move it.
set -euo pipefail
header=$(od -An -tu4 -j60 -N4 "$1")
wanted=$(od -An -tx8 -j$((header + 48)) -N8 "$1" | sed 's/^ *0*/0x/')
log=$(mktemp)
trap 'rm -f "$log"' EXIT
code=0
LD_PRELOAD=/base-taken.so WINEDEBUG=trace+module /usr/lib/wine/wine64 "$@" 2>"$log" || code=$?
at=$(sed -n "s/.*mapping PE file .*$(basename "$1")\" at \(0x[0-9a-f]*\)-.*/\1/p" "$log" | sort -u)
echo "exit code $code, asked for $wanted, loaded at ${at:-no address found}" >&2
[ "$code" = 0 ] || tail -5 "$log" >&2
if [ -z "$at" ] || grep -qx "$wanted" <<<"$at"; then
	echo "::error::Wine didn't move $1: the check shows nothing" >&2
	exit 1
fi
exit "$code"
