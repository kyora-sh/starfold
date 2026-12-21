#!/usr/bin/env bash
# stage the release sources reproducibly in a new directory.
set -euo pipefail
export LC_ALL=C
out=${1:?usage: stage-x264-source.sh <out dir>}
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
sys=$root/crates/starfold-aom-sys
fail() {
	echo "::error::stage-x264-source.sh: $*"
	exit 1
}
pack() {
	tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --mode='u+rwX,go+rX,go-w' \
		-cf - "$@"
}
archive() { pack "$@" | gzip -n; }
libaom() (
	local pin=${1#libaom-}
	pin=${pin%.tar.gz}
	cd "$sys"
	[ -e aom/.git ] || fail "missing libaom submodule"
	[ "$(git -C aom rev-parse HEAD)" = "$pin" ] || fail "libaom HEAD isn't $pin"
	mkdir "$work/aom" "$work/tree"
	git -C aom archive "$pin" | tar -xf - -C "$work/aom"
	archive -C "$work/aom" . >"$out/$1"
	tar -xzf "$out/$1" -C "$work/tree"
	git -C "$work/tree" init -q
	git -C "$work/tree" -c core.autocrlf=false add -f .
	[ "$(git -C "$work/tree" write-tree)" = "$(git -C aom rev-parse "$pin^{tree}")" ] ||
		fail "extracted libaom tree differs from $pin"
)
aom_patches() (
	mkdir "$work/sys" "$work/patches"
	cd "$work/sys"
	git -C "$root" archive HEAD:crates/starfold-aom-sys patch.rs patches | tar -xf -
	python3 -I - <<'PY'
import re, sys
from pathlib import Path

if Path("patch.rs").is_symlink() or Path("patches").is_symlink():
    sys.exit("symlink in libaom patch sources")
table = Path("patch.rs").read_text().split("pub const PATCHES:", 1)[1].split("];", 1)[0]
names = re.findall(r'"([^"]+)"', table)
files = sorted(Path("patches").iterdir())
if any(p.is_symlink() or not p.is_file() or p.suffix != ".patch" for p in files):
    sys.exit("unexpected file in libaom patches")
if names != [s for p in files for s in (p.name, str(p))]:
    sys.exit("libaom patches differ from patch.rs")
PY
	cat >README <<'EOF'
Unpack in crates/starfold-aom-sys. build.rs copies aom/ and applies the
patches to the copy in the order listed in patch.rs. Each hunk must match
at the stated line, without fuzz. Do not patch aom/ yourself.
EOF
	printf '{"git":{"sha1":"%s"},"path_in_vcs":"crates/starfold-aom-sys"}\n' "$(git -C "$root" rev-parse HEAD)" >.cargo_vcs_info.json
	sha256sum README .cargo_vcs_info.json patches/*.patch >SHA256SUMS
	archive README .cargo_vcs_info.json patches SHA256SUMS >"$out/$1"
	cd "$work/patches"
	tar -xzf "$out/$1"
	sha256sum -c --strict SHA256SUMS
)
crates() (
	git -C "$root" diff --quiet HEAD -- Cargo.lock || fail "Cargo.lock differs from HEAD"
	mkdir -p "$work/crates/.cargo"
	cd "$work/crates"
	cargo vendor --locked --versioned-dirs --manifest-path "$root/Cargo.toml" vendor >.cargo/config.toml
	python3 -I - "$root/Cargo.lock" <<'PY'
import json, sys, tomllib
from pathlib import Path

for p in tomllib.loads(Path(sys.argv[1]).read_text())["package"]:
    if "source" not in p and p["name"] in ("starfold", "starfold-aom-sys"):
        continue
    crate = p["name"] + "-" + p["version"]
    if p.get("source") != "registry+https://github.com/rust-lang/crates.io-index":
        sys.exit(f"cannot vendor {crate} from {p.get('source', 'a path')}")
    checksum = Path("vendor", crate, ".cargo-checksum.json")
    if json.loads(checksum.read_text())["package"] != p["checksum"]:
        sys.exit(f"{crate} checksum differs from Cargo.lock")
PY
	pack .cargo vendor | xz -T1 -6 >"$out/$1"
	mkdir "$work/source" "$work/cargo-home"
	cd "$work/source"
	git -C "$root" archive HEAD | tar -xf -
	tar -xJf "$out/$1"
	CARGO_HOME="$work/cargo-home" cargo metadata --locked --offline --format-version 1 >/dev/null
)
[ ! -e "$out" ] || fail "$out exists already"
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$root/third_party/x264"
version=$(python3 -I "$here/versions.py" cargo "$root/crates/starfold-server/Cargo.toml")
files=$("$here/expected-files.sh" x264-source "$version")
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
	x264-*-patches.tar.gz) archive README.md build.sh patches -C "$work" SHA256SUMS SHA512SUMS >"$out/$file" ;;
	*-vcpkg-port.tar.gz) archive -C "$work/expected" vcpkg-port >"$out/$file" ;;
	libaom-*.tar.gz) libaom "$file" ;;
	starfold-aom-sys-patches.tar.gz) aom_patches "$file" ;;
	starfold-*-crates.tar.xz) crates "$file" ;;
	*) fail "unknown source file $file" ;;
	esac
	(cd "$out" && sha256sum "$file" >"$file.sha256")
done <<<"$files"
mkdir "$work/check"
cp "$out/$src" "$work/check/"
tar -xzf "$out"/x264-*-patches.tar.gz -C "$work/check"
(cd "$work/check" && sha256sum -c --strict SHA256SUMS && sha512sum -c --strict SHA512SUMS)
mkdir "$work/port"
tar -xzf "$out"/*-vcpkg-port.tar.gz -C "$work/port"
[ -z "$(find "$work/port" ! -type d ! -type f)" ] || fail "non-regular port file"
diff -qr "$work/expected" "$work/port" || fail "archive differs from the generated vcpkg port"
ls -l "$out"
