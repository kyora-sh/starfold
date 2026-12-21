#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
shopt -s dotglob
unset CDPATH
here=$(cd "$(dirname "$0")" && pwd -P)
src=x264-b35605ace3ddf7c1a5d67a2eb553f034aef41d55
fail() {
	echo "build.sh: $*" >&2
	exit 1
}
usage() {
	fail "usage: build.sh [--stock | --check-patches] [--host <triplet>] <out dir> | --vcpkg-port <out dir>"
}
mode=patched
host=
while [ $# -gt 1 ]; do
	case $1 in
	--stock) mode=stock ;;
	--check-patches) mode=check ;;
	--host)
		[ $# -ge 3 ] && [ -n "$2" ] || usage
		host=$2
		shift
		;;
	--vcpkg-port)
		[ $# = 2 ] && [ "$mode" = patched ] && [ -z "$host" ] || usage
		mode=port
		;;
	*) usage ;;
	esac
	shift
done
[ $# = 1 ] && [ -n "$1" ] && [[ $1 != -* ]] || usage
mkdir -p "$1"
out=$(cd "$1" && pwd -P)
contents=$(ls -A "$out")
[ -z "$contents" ] || fail "$out isn't empty"

work=$(mktemp -d "${TMPDIR:-/tmp}/x264.XXXXXXXX")
work=$(cd "$work" && pwd -P)
exec 3>&2
cleanup() {
	if [ "$?" != 0 ]; then
		tail -n 60 "$work/build.log" >&3
	fi
	rm -rf "$work"
}
trap cleanup EXIT

check() {
	local file want got
	for file in "$@"; do
		want=$(awk -v f="$file" '$2 == f { print $1 }' SHA256SUMS)
		[ -n "$want" ] || fail "$file isn't in SHA256SUMS"
		got=$("${sha[@]}" "$file" | cut -d' ' -f1)
		[ "$got" = "$want" ] || fail "$file doesn't match SHA256SUMS"
	done
}

apply_patch() {
	local patch=$1 files file
	files=$(sed -n 's|^+++ b/||p' "$patch")
	[ -n "$files" ] || fail "$patch names no files"
	while IFS= read -r file; do
		cp "$file" "$file.before"
	done <<<"$files"
	git apply -v "$patch" 2>&1 | tee "$work/apply.log"
	if grep -Eiq 'offset|fuzz' "$work/apply.log"; then
		fail "$patch didn't apply exactly"
	fi
	while IFS= read -r file; do
		if cmp -s "$file" "$file.before"; then
			fail "$patch didn't change $file"
		elif [ "$?" != 1 ]; then
			fail "couldn't compare $file"
		fi
		rm "$file.before"
	done <<<"$files"
}

build() {
	cd "$here"
	sha=(sha256sum)
	if ! command -v sha256sum >/dev/null; then
		sha=(shasum -a 256)
	fi
	patches=(patches/*)
	awk '$2 ~ /^patches\// {print $2}' SHA256SUMS | sort | diff -u - <(printf '%s\n' "${patches[@]}") ||
		fail "patches/ doesn't match SHA256SUMS"
	check "$src.tar.gz" "${patches[@]}"
	if [ "$mode" = port ]; then
		port=(vcpkg-port/*)
		check "${port[@]}"
		[ "${#port[@]}" = "$(awk '$2 ~ /^vcpkg-port\// {n++} END {print n}' SHA256SUMS)" ] ||
			fail "incomplete vcpkg port"
		awk '
			$1 == "PATCHES" && NF == 1 {list=1; next}
			list && $1 == ")" {exit}
			list {for (i=1; i<=NF; i++) print $i}
		' vcpkg-port/portfile.cmake >"$work/patches"
		printf '%s\n' '"${CURRENT_BUILDTREES_DIR}/src/version-${VERSION}.diff"' \
			uwp-cflags.patch parallel-install.patch allow-clang-cl.patch configure.patch \
			"${patches[@]#patches/}" | diff -u - "$work/patches" || fail "unexpected vcpkg PATCHES order"
		cp "${port[@]}" "${patches[@]}" "$out/"
		return
	fi

	tar -xzf "$src.tar.gz" -C "$work"
	cd "$work/$src"
	# inside a parent checkout git apply can silently skip every file.
	unset GIT_DIR GIT_WORK_TREE
	GIT_CEILING_DIRECTORIES=$(cd .. && pwd -P)
	export GIT_CEILING_DIRECTORIES
	if [ "$mode" != stock ]; then
		for patch in "${patches[@]}"; do
			if [ "$mode" = check ]; then echo "applying $patch" >&3; fi
			apply_patch "$here/$patch"
		done
	fi

	if [ "$mode" = check ]; then return; fi

	# x264 writes the version into the stream, including in the stock comparison.
	sed -i.bak '1a\
# modified by the starfold project (https://github.com/kyora-sh/starfold) and contributors, 2026-12-21: set the version for r3222
s/^ver="x"$/ver="3222 b35605a"/
s/^version=""$/version=" r3222 b35605a"/' version.sh
	args=("--prefix=$out" --enable-static --disable-cli --enable-pic)
	if [ -n "$host" ]; then
		args+=("--host=$host" "--cross-prefix=$host-")
	fi
	if [ "$(uname -s)" = Darwin ]; then
		export MACOSX_DEPLOYMENT_TARGET=11.0
		# keep archive timestamps out of the stock comparison.
		export ZERO_AR_DATE=1
		args+=(--extra-cflags=-mmacosx-version-min=11.0 --extra-ldflags=-mmacosx-version-min=11.0)
	fi
	if [ "$(uname -s)" = Linux ] && [[ ${host:-$(uname -m)} == aarch64* ]]; then
		# rustc's link line doesn't resolve the helpers gcc calls for atomics.
		args+=(--extra-cflags=-mno-outline-atomics)
	fi
	./configure "${args[@]}"
	grep -Fxq '#define HAVE_THREAD 1' x264_config.h config.h || fail "threads are off"
	grep -Eq '^asm:[[:space:]]+yes$' config.log && grep -Eq '^#define HAVE_(MMX|NEON) 1$' config.h ||
		fail "assembly is off"
	grep -Fxq '#define X264_VERSION " r3222 b35605a"' x264_config.h &&
		grep -Eq '^#define X264_POINTVER "0\.[0-9]+\.3222 b35605a"$' x264_config.h ||
		fail "unexpected x264 version"
	make -j"$(getconf _NPROCESSORS_ONLN)" lib-static
	mkdir -p "$out/include" "$out/lib"
	install -m 644 x264.h x264_config.h "$out/include/"
	install -m 644 libx264.a "$out/lib/"
}
build >"$work/build.log" 2>&1
if [ "$mode" = stock ] || [ "$mode" = patched ]; then
	echo "$out/lib/libx264.a"
fi
