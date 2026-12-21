#!/usr/bin/env bash
# check the installed port, including when vcpkg restored it from the binary cache.
set -euo pipefail
fail() {
	echo "::error::x264 source check: $*"
	exit 1
}
[ "${1:-}" = windows ] && [ $# = 2 ] || fail "usage: x264-source.sh windows <vcpkg root>"
abi=$2/installed/${VCPKGRS_TRIPLET:?}/share/x264/vcpkg_abi_info.txt
[ -s "$abi" ] || fail "missing or empty $abi"
x264=$(cd "$(dirname "$0")/../../third_party/x264" && pwd)
commit=$(sed -n 's/^X264_COMMIT=//p' "$(dirname "$0")/../pins.env")
port=$x264/vcpkg-port/portfile.cmake
grep -Fxq "set(ref $commit)" "$port" || fail "the port doesn't build $commit"
want=$(sed -n 's/^ *SHA512 \([0-9a-f]\{128\}\)$/\1/p' "$port")
got=$(sha512sum "$x264/x264-$commit.tar.gz" | cut -d' ' -f1)
[ "$got" = "$want" ] || fail "the attached archive doesn't match the port's SHA-512"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
"$x264/build.sh" --vcpkg-port "$work"
shopt -s dotglob
for file in "$work"/*; do
	name=${file##*/}
	sum=$(sha256sum "$file" | cut -d' ' -f1)
	line=$(awk -v name="$name" '$1 == name' "$abi")
	[ "$line" = "$name $sum" ] || fail "expected '$name $sum' in $abi, got '$line'"
done
echo "x264 source matches the installed port"
