#!/usr/bin/env bash
# mingw-ld.sh <archive>: builds the GNU ld that .github/pins.env names and puts it where
# x86_64-w64-mingw32-gcc finds its linker. The source is the file `archive`, which an earlier run
# wrote, if it has the pinned checksum; else it comes from one of two servers, into `archive`.
# Rust from 1.101 on needs 2.44 or later for Windows (native thread-local storage): what an older
# one, such as Ubuntu 24.04's, links of it crashes at start wherever Windows moves it.
set -euo pipefail
. "$(dirname "$0")/../pins.env"
archive=${1:?usage: mingw-ld.sh <archive>}
name=binutils-$BINUTILS_VERSION
work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/mingw-ld.XXXXXX")
mkdir -p "$(dirname "$archive")"

intact() { echo "$BINUTILS_SHA256  $archive" | sha256sum -c -; }
fetch() {
	local wait base
	for wait in 0 15 45; do
		sleep "$wait"
		for base in https://ftp.gnu.org/gnu/binutils https://sourceware.org/pub/binutils/releases; do
			if curl -fsSL --connect-timeout 20 --speed-limit 1000 --speed-time 30 --max-time 300 --max-filesize 100000000 -o "$archive" "$base/$name.tar.xz" && intact; then
				echo "$name: from $base"
				return
			fi
			echo "::warning::couldn't fetch $name from $base"
		done
	done
	echo "::error::no source had $name with the pinned checksum"
	return 1
}

if [ -f "$archive" ] && intact; then echo "$name: from $archive"; else fetch; fi
tar -xJf "$archive" -C "$work"
mkdir "$work/build"
cd "$work/build"
if ! { "../$name/configure" --target=x86_64-w64-mingw32 --disable-nls --disable-werror --disable-gprofng --without-zstd &&
	make -j"$(nproc)" all-ld MAKEINFO=true; } >build.log 2>&1; then
	tail -40 build.log
	exit 1
fi
ld=$(readlink -f "$(x86_64-w64-mingw32-gcc -print-prog-name=ld)")
sudo install -m 755 ld/ld-new "$ld"
# the linker's version as the exe's header has it: gcc must really link with this one
echo 'int main(void) { return 0; }' | x86_64-w64-mingw32-gcc -x c -o linked.exe -
header=$(od -An -tu4 -j60 -N4 linked.exe)
linked=$(od -An -tu1 -j$((header + 26)) -N2 linked.exe | awk '{ print $1 "." $2 }')
echo "$ld: x86_64-w64-mingw32-gcc links with GNU ld $linked"
if [ "$linked" != "$(cut -d. -f1,2 <<<"$BINUTILS_VERSION")" ]; then
	echo "::error::x86_64-w64-mingw32-gcc doesn't link with GNU ld $BINUTILS_VERSION"
	exit 1
fi
