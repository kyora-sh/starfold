#!/usr/bin/env bash
# stage the source, patches and overlay reproducibly in a new directory.
set -euo pipefail
export LC_ALL=C
out=${1:?usage: stage-x264-source.sh <out dir>}
here=$(cd "$(dirname "$0")" && pwd)
x264=$(cd "$here/../../third_party/x264" && pwd)
fail() {
	echo "::error::stage-x264-source.sh: $*"
	exit 1
}
archive() {
	tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --mode='u+rwX,go+rX,go-w' \
		-cf - "$@" | gzip -n
}
[ ! -e "$out" ] || fail "$out exists already"
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$x264"
files=$("$here/expected-files.sh" x264-source)
src=$(grep '^x264-[0-9a-f]\{40\}\.tar\.gz$' <<<"$files")
find README.md build.sh patches vcpkg-port "$src" ! -type d | sort >"$work/files"
[ -z "$(find README.md build.sh patches vcpkg-port "$src" ! -type d ! -type f)" ] || fail "non-regular source file"
for bits in 256 512; do
	manifest=SHA${bits}SUMS
	awk '{print $2}' "$manifest" | sort | diff -u "$work/files" - || fail "$manifest doesn't list exactly the source files"
	"sha${bits}sum" -c --strict "$manifest" || fail "$manifest doesn't check"
	awk '$2 !~ /^vcpkg-port\//' "$manifest" >"$work/$manifest"
done
./build.sh --vcpkg-port "$work/expected/vcpkg-port"
while read -r file; do
	case $file in
	"$src") cp "$src" "$out/$file" ;;
	*-patches.tar.gz) archive README.md build.sh patches -C "$work" SHA256SUMS SHA512SUMS >"$out/$file" ;;
	*-vcpkg-port.tar.gz) archive -C "$work/expected" vcpkg-port >"$out/$file" ;;
	*) fail "unknown source file $file" ;;
	esac
	(cd "$out" && sha256sum "$file" >"$file.sha256")
done <<<"$files"
mkdir "$work/check"
cp "$out/$src" "$work/check/"
tar -xzf "$out"/*-patches.tar.gz -C "$work/check"
(cd "$work/check" && sha256sum -c --strict SHA256SUMS && sha512sum -c --strict SHA512SUMS)
mkdir "$work/port"
tar -xzf "$out"/*-vcpkg-port.tar.gz -C "$work/port"
[ -z "$(find "$work/port" ! -type d ! -type f)" ] || fail "non-regular port file"
diff -qr "$work/expected" "$work/port" || fail "archive differs from the generated vcpkg port"
ls -l "$out"
