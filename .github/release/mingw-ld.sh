#!/usr/bin/env bash
# mingw-ld.sh: builds the GNU ld that .github/pins.env names and puts it where x86_64-w64-mingw32-gcc
# finds its linker. Rust from 1.101 on needs 2.44 or later for Windows (native thread-local storage):
# what an older one links, such as Ubuntu 24.04's, crashes at start wherever Windows moves it.
set -euo pipefail
. "$(dirname "$0")/../pins.env"
name=binutils-$BINUTILS_VERSION
work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/mingw-ld.XXXXXX")
cd "$work"

fetch() {
	local wait base
	for wait in 0 15 45; do
		sleep "$wait"
		for base in https://ftp.gnu.org/gnu/binutils https://sourceware.org/pub/binutils/releases; do
			if curl -fsSL --connect-timeout 20 --speed-limit 1000 --speed-time 30 -o "$name.tar.xz" "$base/$name.tar.xz" &&
				echo "$BINUTILS_SHA256  $name.tar.xz" | sha256sum -c -; then
				return
			fi
			echo "::warning::couldn't fetch $name from $base"
		done
	done
	echo "::error::no source had $name with the pinned checksum"
	return 1
}

fetch
tar -xJf "$name.tar.xz"
mkdir build
cd build
if ! { "../$name/configure" --target=x86_64-w64-mingw32 --disable-nls --disable-werror --disable-gprofng --without-zstd &&
	make -j"$(nproc)" all-ld MAKEINFO=true; } >build.log 2>&1; then
	tail -40 build.log
	exit 1
fi
ld=$(readlink -f "$(x86_64-w64-mingw32-gcc -print-prog-name=ld)")
sudo install -m 755 ld/ld-new "$ld"
line=$("$(x86_64-w64-mingw32-gcc -print-prog-name=ld)" --version | head -1)
echo "$ld: $line"
case $line in
"GNU ld (GNU Binutils) $BINUTILS_VERSION" | "GNU ld (GNU Binutils) $BINUTILS_VERSION."*) ;;
*)
	echo "::error::x86_64-w64-mingw32-gcc doesn't link with GNU ld $BINUTILS_VERSION"
	exit 1
	;;
esac
