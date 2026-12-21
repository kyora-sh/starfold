#!/usr/bin/env bash
# package.sh <version> <archive name> <binary> <tar.gz|zip> <out dir> [licence file or dir...]
# A release archive, <out dir>/<archive name>.<format>, and its .sha256. RELEASE_FLAVOURS (the
# flavour names, space-separated) must name the archive's flavour, and expected-files.sh must list
# the archive's name.
#
# The archive holds the binary, LICENSE, THIRD_PARTY.md, README.md, and licenses/ with the files
# notices.list names for it plus the given licence files and directories (the Rust crates', Rust's
# standard library's and the statically linked native libraries'). An x264 archive (starfold-x264-*)
# also gets COPYING (GPL-3.0), licenses/x264-COPYING.txt and SOURCE.txt.
#
# The archive must hold every notice its platform and flavour need (the list below and
# notices.list); a missing one fails, as does a file THIRD_PARTY.md links that notices.list lacks.
set -euo pipefail
version=${1:?usage: package.sh <version> <name> <binary> <tar.gz|zip> <out dir> [licence file or dir...]}
name=$2 bin=$3 format=$4
mkdir -p "$5"
out=$(cd "$5" && pwd)
shift 5
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
fail() {
	echo "::error::package.sh: $*"
	exit 1
}
# shellcheck disable=SC2086
expected=$("$here/expected-files.sh" "$version" ${RELEASE_FLAVOURS:?set RELEASE_FLAVOURS})
grep -q -x -F "$name/$name.$format" <<<"$expected" || fail "$name.$format isn't one of the release's files (expected-files.sh)"
case $name in
*-linux) platform=linux ;;
*-macos) platform=macos ;;
*-windows) platform=windows ;;
*) fail "no platform in $name" ;;
esac
case $name in
starfold-x264-*) x264=1 ;;
*) x264=0 ;;
esac

for link in $(grep -o -E '\]\([^)#]+\)' "$root/THIRD_PARTY.md" | sed 's/^](//; s/)$//' | grep -v -E '^[a-z]+:'); do
	awk -v l="$link" '$1 == l { f = 1 } END { exit !f }' "$here/notices.list" || fail "THIRD_PARTY.md links $link, which notices.list doesn't name"
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
dir=$work/$name
mkdir -p "$dir/licenses"
cp "$bin" "$dir/"
cp "$root/LICENSE" "$root/THIRD_PARTY.md" "$root/README.md" "$dir/"
required=()
while read -r path as where; do
	case $path in '#'* | '') continue ;; esac
	case $where in all | x264 | linux | macos | windows) ;; *) fail "notices.list: '$where' for $path isn't all, x264, linux, macos or windows" ;; esac
	[ -s "$root/$path" ] || fail "notices.list names $path, which is missing or empty"
	if [ "$where" = all ] || { [ "$where" = x264 ] && [ $x264 = 1 ]; } || [ "$where" = "$platform" ]; then
		cp "$root/$path" "$dir/licenses/$as"
		required+=("licenses/$as")
	fi
done <"$here/notices.list"
for f in "$@"; do
	cp -R "$f" "$dir/licenses/"
done

# What each binary compiles in, by platform and flavour: the Rust crates and standard library
# everywhere (std's COPYRIGHT and every licence text it refers to); libaom's notices everywhere
# (notices.list); Opus statically on macOS and Windows; on Linux glibc's and GCC's startup and runtime objects; on
# Windows libyuv, the MinGW-w64 runtime and GCC's runtime libraries. GCC's are GPL-3.0 with the GCC
# Runtime Library Exception, glibc's LGPL-2.1 with its own linking permission.
required+=(licenses/rust-crates.txt licenses/rust-std/COPYRIGHT-library.html)
for f in Apache-2.0 BSD-2-Clause CC-BY-SA-4.0 GCC-exception-3.1 GPL-2.0-only GPL-3.0-or-later ISC LLVM-exception MIT NCSA OFL-1.1 Unicode-3.0; do
	required+=("licenses/rust-std/$f.txt")
done
if [ $x264 = 1 ]; then
	pins=$here/../pins.env
	src=x264-$(sed -n 's/^X264_COMMIT=//p' "$pins")
	rev=$(sed -n 's/^X264_REV=//p' "$pins")
	baseline=$(sed -n 's/^VCPKG_BASELINE=//p' "$pins")
	cp "$root/third_party/GPL-3.0.txt" "$dir/COPYING"
	grep -q 'GNU GENERAL PUBLIC LICENSE' "$dir/COPYING" && grep -q 'Version 3, 29 June 2007' "$dir/COPYING" &&
		grep -q 'END OF TERMS AND CONDITIONS' "$dir/COPYING" ||
		fail "COPYING isn't the GPL-3.0"
	x264_copying=$dir/licenses/x264-COPYING.txt
	tar -xOzf "$root/third_party/x264/$src.tar.gz" "$src/COPYING" >"$x264_copying"
	grep -q 'GNU GENERAL PUBLIC LICENSE' "$x264_copying" && grep -q 'Version 2, June 1991' "$x264_copying" &&
		grep -q 'END OF TERMS AND CONDITIONS' "$x264_copying" ||
		fail "x264's COPYING isn't the GPL-2.0"
	tar -xOzf "$root/third_party/x264/$src.tar.gz" "$src/x264.h" |
		sed -n '4s/^ \* //p' >"$dir/licenses/x264-copyright.txt"
	tar -xOzf "$root/third_party/x264/$src.tar.gz" "$src/common/x86/x86inc.asm" |
		sed -En '4,21s/^;\* ?//p' >"$dir/licenses/x264-LICENSE-x86inc.txt"
	required+=(licenses/x264-copyright.txt licenses/x264-LICENSE-x86inc.txt)
	commit=$(git -C "$root" rev-parse HEAD)
	aom=$(grep '^x264-source/libaom-.*\.tar\.gz$' <<<"$expected")
	opus=$(grep '^x264-source/opus-[0-9.]*\.tar\.gz$' <<<"$expected")
	win_opus=$(grep '^x264-source/opus-.*-vcpkg\.tar\.gz$' <<<"$expected")
	libyuv=$(grep '^x264-source/libyuv-.*\.tar\.gz$' <<<"$expected")
	ports=$(grep '^x264-source/vcpkg-ports-.*\.tar\.gz$' <<<"$expected")
	cat >"$dir/SOURCE.txt" <<EOF
This binary is GPL-3.0-or-later as a combined work (COPYING).
starfold's own source and the default build are MIT (LICENSE).
See THIRD_PARTY.md for the other components.

Built from https://github.com/kyora-sh/starfold/tree/$commit
For published builds, the attachments are on release v${version}.

Unpack a fresh archive of that commit. Do not use a git clone.
Put the attachments and their .sha256 files beside the unpacked directory.
Check them there with sha256sum -c *.sha256 (macOS: shasum -a 256 -c *.sha256).

Native Linux build
Install Rust and the native dependencies in README.md. From the archive root,
restore libaom and unpack its patches and the locked Rust crates.
  mkdir -p crates/starfold-aom-sys/aom
  tar -xzf ../${aom#*/} -C crates/starfold-aom-sys/aom
  tar -xzf ../starfold-aom-sys-patches.tar.gz -C crates/starfold-aom-sys
  (cd crates/starfold-aom-sys && sha256sum -c SHA256SUMS)
  tar -xJf ../starfold-${version}-crates.tar.xz
The build applies the patches to a copy of libaom.

This binary statically links modified x264 $rev (GPL-2.0-or-later,
licenses/x264-COPYING.txt). Build x264 and then starfold offline.
  mkdir x264
  cp ../$src.tar.gz x264/
  tar -xzf ../x264-starfold-$rev-patches.tar.gz -C x264
  STARFOLD_X264_LIB=\$(x264/build.sh x264/out)
  export STARFOLD_X264_LIB
  cargo build --release --features x264 --locked --offline

.github/workflows/release.yml at that commit has the exact commands.
macOS: aarch64-apple-darwin, OPUS_STATIC=1, PKG_CONFIG_LIBDIR=\$(brew --prefix opus)/lib/pkgconfig
  Statically linked Opus (BSD-3-Clause) from Homebrew's ${opus#*/}.
Linux aarch64 (cross-built): aarch64-unknown-linux-gnu, --host aarch64-linux-gnu for x264, CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc, CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc, CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++, PKG_CONFIG_ALLOW_CROSS=1, PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig
Windows: x86_64-pc-windows-gnu, VCPKGRS_TRIPLET=x64-mingw-static, vcpkg $baseline with the x264 overlay (x264-starfold-$rev-vcpkg-port.tar.gz, --triplet x64-mingw-static)
  Statically linked Opus (${win_opus#*/}) and libyuv
  (${libyuv#*/}), both BSD-3-Clause.
  ${ports#*/} contains the patches vcpkg applies to both.
For building x264 offline with vcpkg see licenses/x264-source-README.md.
EOF
	required+=(COPYING licenses/x264-COPYING.txt SOURCE.txt)
fi
case $platform in
linux) required+=(licenses/glibc-copyright.txt licenses/LGPL-2.1.txt licenses/GCC-runtime-copyright.txt licenses/GPL-3.0.txt) ;;
macos) required+=(licenses/Opus-COPYING.txt) ;;
windows) required+=(licenses/Opus-COPYING.txt licenses/libyuv-LICENSE.txt licenses/MinGW-w64-copyright.txt
	licenses/GCC-runtime-copyright.txt licenses/GPL-3.0.txt) ;;
esac

for f in "${required[@]}"; do
	[ ! -e "$dir/$f" ] || [ -s "$dir/$f" ] || fail "$f is empty"
done
cd "$work"
# zip adds to an archive that exists; each archive starts from nothing.
rm -f "$out/$name.$format" "$out/$name.$format.sha256"
case $format in
tar.gz)
	tar -czf "$out/$name.tar.gz" "$name"
	listing=$(tar -tzf "$out/$name.tar.gz")
	;;
zip)
	zip -qr "$out/$name.zip" "$name"
	listing=$(unzip -Z1 "$out/$name.zip")
	;;
*) fail "unknown format $format" ;;
esac
missing=0
for f in "${required[@]}"; do
	if ! grep -q -x -F "$name/$f" <<<"$listing"; then
		echo "::error::$name.$format lacks $f"
		missing=1
	fi
done
if [ $missing = 1 ]; then
	rm -f "$out/$name.$format"
	exit 1
fi
echo "$name.$format holds all ${#required[@]} required notices"
cd "$out"
if command -v sha256sum >/dev/null; then
	sha256sum "$name.$format" >"$name.$format.sha256"
else
	shasum -a 256 "$name.$format" >"$name.$format.sha256"
fi
cat "$name.$format.sha256"
