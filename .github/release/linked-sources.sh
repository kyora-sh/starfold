#!/usr/bin/env bash
set -euo pipefail
fail() {
	echo "::error::linked sources: $*. Update .github/release/linked-sources.list" >&2
	exit 1
}
check() {
	[ "$2" = "$3" ] || fail "$1 found ${2:-nothing}, pinned $3"
}
files=()
sha256='' sha512='' libyuv='' vcpkg=''
while read -r file sum || [ -n "$file" ]; do
	case $file in '#'* | '') continue ;; esac
	if [[ $sum =~ ^[0-9a-f]{64}$ && $file =~ ^opus-([0-9]+\.[0-9]+\.[0-9]+)\.tar\.gz$ ]]; then
		version=${BASH_REMATCH[1]} sha256=$sum
	elif [[ $sum =~ ^[0-9a-f]{128}$ && $file =~ ^opus-[0-9]+\.[0-9]+\.[0-9]+-vcpkg\.tar\.gz$ ]]; then
		sha512=$sum
	elif [[ -z $sum && $file =~ ^libyuv-([0-9a-f]{40})\.tar\.gz$ ]]; then
		libyuv=${BASH_REMATCH[1]}
	elif [[ -z $sum && $file =~ ^vcpkg-ports-([0-9a-f]{40})\.tar\.gz$ ]]; then
		vcpkg=${BASH_REMATCH[1]}
	else
		fail "invalid pin for $file"
	fi
	files+=("$file")
done <"$(dirname "$0")/linked-sources.list"
[[ ${#files[@]} = 4 && -n $sha256 && -n $sha512 && -n $libyuv && -n $vcpkg ]] ||
	fail "expected two Opus archives, libyuv and the vcpkg ports"

case ${1:-} in
files) printf '%s\n' "${files[@]}" ;;
macos)
	info=$(brew info --json=v2 opus) || fail "brew info failed, pinned Opus $version"
	problem=$(python3 -I -c '
import json, re, sys
version, checksum = sys.argv[1:]
formula = json.load(sys.stdin)["formulae"][0]
stable = formula["versions"]["stable"]
linked = formula["linked_keg"]
for field, found, pinned in (
    ("SHA256", formula["urls"]["stable"]["checksum"], checksum),
    ("patches", formula["patches"], []),
    ("stable version", stable, version),
):
    if found != pinned:
        print(f"Opus {field} found {found}, pinned {pinned}")
        sys.exit(1)
if not linked or not re.fullmatch(re.escape(stable) + r"(_[0-9]+)?", linked):
    print("Opus linked keg found {}, pinned {}".format(linked or "nothing", version))
    sys.exit(1)
' "$version" "$sha256" <<<"$info") || fail "${problem:-invalid brew info, pinned Opus $version}"
	;;
windows)
	root=${2:?missing vcpkg root}
	check "vcpkg HEAD" "$(git -C "$root" rev-parse --verify HEAD)" "$vcpkg"
	check "Opus SHA512" "$(tr -d '\r' <"$root/ports/opus/portfile.cmake" | awk '$1 == "SHA512" {print $2}')" "$sha512"
	check "libyuv REF" "$(tr -d '\r' <"$root/ports/libyuv/portfile.cmake" | awk '$1 == "REF" {print $2}')" "$libyuv"
	;;
*) fail "usage: linked-sources.sh files | macos | windows <vcpkg root>" ;;
esac
