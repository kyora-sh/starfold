#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail() {
	echo "FAIL $*" >&2
	exit 1
}
reject() {
	local message=$1
	shift
	if "$@" >"$work/log" 2>&1; then fail "accepted $message"; fi
	grep -Fq "$message" "$work/log" && grep -Fq 'Update .github/release/linked-sources.list' "$work/log" ||
		fail "wanted '$message', got $(cat "$work/log")"
	echo "ok   rejected $message"
}
cd "$work"
mkdir -p ports/opus ports/libyuv .github/release
cp "$here/../pins.env" .github/
cp "$here"/{linked-sources.sh,linked-sources.list,expected-files.sh} .github/release/
check=.github/release/linked-sources.sh
pins=.github/release/linked-sources.list
read -r opus sha256 < <(grep '^opus-[0-9.]*\.tar\.gz ' "$pins")
version=${opus#opus-}
version=${version%.tar.gz}
sha512=$(awk '/-vcpkg.tar.gz / {print $2}' "$pins")
libyuv=$(sed -n 's/^libyuv-\(.*\)\.tar\.gz$/\1/p' "$pins")
vcpkg=$(sed -n 's/^vcpkg-ports-\(.*\)\.tar\.gz$/\1/p' "$pins")

cat >brew <<'BREW'
#!/usr/bin/env bash
[ "$*" = "info --json=v2 opus" ] || exit 2
cat info
BREW
cat >git <<'GIT'
#!/usr/bin/env bash
case $3 in
rev-parse) cat "$2/HEAD" ;;
ls-tree) echo "160000 commit $(cat HEAD) crates/starfold-aom-sys/aom" ;;
*) exit 2 ;;
esac
GIT
chmod +x brew git
export PATH="$work:$PATH"

formula() {
	local linked_keg=null
	if [ -n "$3" ]; then linked_keg="\"$3\""; fi
	cat >info <<JSON
{"formulae":[{"versions":{"stable":"$version"},"urls":{"stable":{"checksum":"$1"}},
"patches":$2,"linked_keg":$linked_keg,
"installed":[{"version":"0.0.1"},{"version":"$version"},{"version":"${version}_2"}]}]}
JSON
}
formula "$sha256" '[]' "$version"
"$check" macos
formula "$sha256" '[]' "${version}_2"
"$check" macos
echo "ok   Homebrew Opus with and without a revision"
formula wrong '[]' "$version"
reject "SHA256 found wrong, pinned $sha256" "$check" macos
formula "$sha256" '[{"data":true}]' "$version"
reject "patches found [{'data': True}], pinned []" "$check" macos
formula "$sha256" '[]' "0.0.1"
reject "linked keg found 0.0.1, pinned $version" "$check" macos
formula "$sha256" '[]' "${version}_bad"
reject "linked keg found ${version}_bad, pinned $version" "$check" macos
formula "$sha256" '[]' ""
reject "linked keg found nothing, pinned $version" "$check" macos

echo "$vcpkg" >HEAD
echo "    SHA512 $sha512" >ports/opus/portfile.cmake
echo "    REF $libyuv" >ports/libyuv/portfile.cmake
"$check" windows "$work"
echo "ok   vcpkg and both ports"
printf '    SHA512 %s\r\n' "$sha512" >ports/opus/portfile.cmake
printf '    REF %s\r\n' "$libyuv" >ports/libyuv/portfile.cmake
"$check" windows "$work"
echo "ok   ports with CRLF line endings"
echo wrong >HEAD
reject "HEAD found wrong, pinned $vcpkg" "$check" windows "$work"
echo "$vcpkg" >HEAD
echo "    SHA512 wrong" >ports/opus/portfile.cmake
reject "SHA512 found wrong, pinned $sha512" "$check" windows "$work"
echo "    SHA512 $sha512" >ports/opus/portfile.cmake
echo "    REF wrong" >ports/libyuv/portfile.cmake
reject "REF found wrong, pinned $libyuv" "$check" windows "$work"

echo unknown.tar.gz >>"$pins"
reject "invalid pin for unknown.tar.gz" .github/release/expected-files.sh x264-source 0.0.1
: >"$pins"
reject "expected two Opus archives" .github/release/expected-files.sh x264-source 0.0.1
