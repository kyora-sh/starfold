#!/usr/bin/env bash
# The one list of what a release attaches, and the only place the targets are named.
#
#   expected-files.sh <version> <flavour...>
#     every file, as <artifact directory>/<file>, one per line: each flavour's archive for each target
#     and its .sha256 (directory: the archive's name), the Python client's wheel and sdist and
#     starfold-server's pure wheel, which its platform wheels are made from (starfold-python-<version>),
#     the embeddable client's tarball (starfold-web-embed-<version>), the npm packages: the four that
#     carry the default binary, the client and @starfold/server (starfold-npm-<version>), starfold-server's
#     platform wheels (starfold-wheels-<version>; the Linux ones only with LINUX_WHEELS=1, the default)
#     and sources (x264-source), each file with a .sha256. The release attaches exactly these.
#   expected-files.sh archive <version> <flavour> <target>
#     the archive file name of that flavour and target; fails for a target not listed here.
#   expected-files.sh native <version>
#     one line per target: <target> <npm package suffix> <archive> <npm tarball> <wheel>, the last
#     three as <artifact directory>/<file>, the wheel "-" when LINUX_WHEELS=0 leaves it out. The
#     archive is the default (MIT) flavour's, which is the only one the packages carry.
#   expected-files.sh x264-source <version>
#     x264, libaom, Opus, libyuv, patches, vcpkg ports and vendored crates.
set -euo pipefail
targets=(x86_64-linux:tar.gz aarch64-linux:tar.gz aarch64-macos:tar.gz x86_64-windows:zip)
# target, @starfold/server-<suffix>, the wheel's platform tag. The macOS tag carries the binary's
# LC_BUILD_VERSION minos, which python-platform-wheel.py reads: a new minos fails the release
# check until it is written here.
packages=(
	"x86_64-linux linux-x64-gnu manylinux_2_39_x86_64"
	"aarch64-linux linux-arm64-gnu manylinux_2_39_aarch64"
	"aarch64-macos darwin-arm64 macosx_11_0_arm64"
	"x86_64-windows win32-x64 win_amd64"
)
sources() {
	local pin linked file pins commit rev
	pins=$(dirname "$0")/../pins.env
	commit=$(sed -n 's/^X264_COMMIT=//p' "$pins")
	rev=$(sed -n 's/^X264_REV=//p' "$pins")
	[[ $commit =~ ^[0-9a-f]{40}$ && $rev =~ ^r[0-9]+$ ]] || fail "invalid x264 pins"
	pin=$(git -C "$(dirname "$0")/../.." ls-tree HEAD crates/starfold-aom-sys/aom | awk '$1 == "160000" {print $3}')
	[[ $pin =~ ^[0-9a-f]{40}$ ]] || fail "no libaom gitlink in HEAD"
	x264_source=(
		"x264-$commit.tar.gz"
		"x264-starfold-$rev-patches.tar.gz"
		"x264-starfold-$rev-vcpkg-port.tar.gz"
		"libaom-$pin.tar.gz"
		starfold-aom-sys-patches.tar.gz
		"starfold-$1-crates.tar.xz"
	)
	linked=$("$(dirname "$0")/linked-sources.sh" files)
	while read -r file; do x264_source+=("$file"); done <<<"$linked"
}
fail() {
	echo "expected-files.sh: $*" >&2
	exit 1
}
case ${LINUX_WHEELS:-1} in 0 | 1) ;; *) fail "LINUX_WHEELS is 0 or 1, not $LINUX_WHEELS" ;; esac
archive() {
	local t
	for t in "${targets[@]}"; do
		if [ "${t%%:*}" = "$3" ]; then
			echo "$2-$1-$3.${t#*:}"
			return
		fi
	done
	fail "no target $3"
}
native() {
	local line target suffix tag name wheel
	for line in "${packages[@]}"; do
		read -r target suffix tag <<<"$line"
		name=$(archive "$1" starfold "$target") || return 1
		wheel=starfold-wheels-$1/starfold_server-$1-py3-none-$tag.whl
		case $target in *-linux) [ "${LINUX_WHEELS:-1}" = 1 ] || wheel=- ;; esac
		echo "$target $suffix starfold-$1-$target/$name starfold-npm-$1/starfold-server-$suffix-$1.tgz $wheel"
	done
}
case ${1:?usage: expected-files.sh <version> <flavour...> | archive <version> <flavour> <target> | native <version> | x264-source <version>} in
archive)
	[ $# = 4 ] || fail "usage: expected-files.sh archive <version> <flavour> <target>"
	archive "$2" "$3" "$4"
	;;
native)
	[ $# = 2 ] || fail "usage: expected-files.sh native <version>"
	native "$2"
	;;
x264-source)
	sources "${2:?missing version}"
	printf '%s\n' "${x264_source[@]}"
	;;
*)
	version=$1
	shift
	[ $# -gt 0 ] || fail "no flavours"
	for flavour in "$@"; do
		for t in "${targets[@]}"; do
			name=$(archive "$version" "$flavour" "${t%%:*}")
			echo "${name%."${t#*:}"}/$name"
			echo "${name%."${t#*:}"}/$name.sha256"
		done
	done
	for f in "starfold-$version-py3-none-any.whl" "starfold-$version.tar.gz" "starfold_server-$version-py3-none-any.whl"; do
		echo "starfold-python-$version/$f"
		echo "starfold-python-$version/$f.sha256"
	done
	echo "starfold-web-embed-$version/starfold-web-embed-$version.tgz"
	echo "starfold-web-embed-$version/starfold-web-embed-$version.tgz.sha256"
	native_files=$(native "$version")
	while read -r _ _ _ tgz wheel; do
		echo "$tgz"
		echo "$tgz.sha256"
		if [ "$wheel" != - ]; then
			echo "$wheel"
			echo "$wheel.sha256"
		fi
	done <<<"$native_files"
	for f in "starfold-$version.tgz" "starfold-server-$version.tgz"; do
		echo "starfold-npm-$version/$f"
		echo "starfold-npm-$version/$f.sha256"
	done
	sources "$version"
	for f in "${x264_source[@]}"; do
		echo "x264-source/$f"
		echo "x264-source/$f.sha256"
	done
	;;
esac
