#!/usr/bin/env bash
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(mktemp -d "${TMPDIR:-/tmp}/source-test.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
export root TMPDIR=$root PATH="$root/bin:$PATH" GITHUB_REPOSITORY=example/project
export GIT_CONFIG_GLOBAL=$root/config GIT_CONFIG_NOSYSTEM=1 GIT_ALLOW_PROTOCOL=file
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
unset GITHUB_OUTPUT
mkdir "$root/bin"
cd "$root"
fail() { echo "FAIL $*" >&2; exit 1; }
has() { grep -Fq -- "$1" "$2" || fail "missing $1 in $2"; }

remote() {
	git init -q -b stable "$1"
	git config --global "url.$root/$1.insteadOf" "$2"
	git -C "$1" commit -q --allow-empty -m base
}
remote aom https://aomedia.googlesource.com/aom
remote x264 https://code.videolan.org/videolan/x264.git
remote ports https://github.com/microsoft/vcpkg.git
remote dav1d https://github.com/videolan/dav1d.git
aom=$(git -C aom rev-parse HEAD)
x264=$(git -C x264 rev-parse HEAD)
mkdir aom/aom
echo old >aom/aom/new.h
git -C aom add .
# shellcheck disable=SC2016
git -C aom commit -qm 'CVE-2030-1234 fixes @name #123 `bad` $(touch injected)'
git -C aom tag -a v98.1.0 -m release
git -C aom tag v99.0.0-rc1
git -C x264 commit -q --allow-empty -m CVE-2030-1234
new=$(git -C x264 rev-parse HEAD)
git -C ports tag 2099.01.01
git -C dav1d tag 98.2.0
git -C dav1d tag 99.0.0-rc1

mkdir seed
cd "$here/../.."
tar -cf - .github/pins.env .github/release/linked-sources.list .github/workflows/ci.yml \
	third_party/x264 README.md THIRD_PARTY.md CHANGELOG.md docs/content/docs/install/server.mdx \
	crates/starfold-aom-sys/{build.rs,src/lib.rs,Cargo.toml,patches} crates/starfold-server/Cargo.toml \
	Cargo.lock packages/web/dav1d | tar -xf - -C "$root/seed"
cd "$root/seed"
sys=crates/starfold-aom-sys
old=$(sed -n 's/^const COMMIT: .*"\([a-f0-9]*\)";$/\1/p' "$sys/build.rs")
sed -i.bak "s/$old/$aom/g" "$sys/build.rs" "$sys/src/lib.rs" README.md THIRD_PARTY.md
cat >"$sys/patches/test.patch" <<'PATCH'
--- a/aom/new.h
+++ b/aom/new.h
@@ -1,1 +1,1 @@
-old
+patched
PATCH
find "$sys/patches" -name '0*.patch' -delete
old=$(sed -n 's/^X264_COMMIT=//p' .github/pins.env)
short=$(echo "$old" | cut -c1-7)
sed -i.bak "s/$old/$x264/g; s/$short/$(echo "$x264" | cut -c1-7)/g" \
	.github/pins.env third_party/x264/{README.md,build.sh,vcpkg-port/portfile.cmake}
mv "third_party/x264/x264-$old.tar.gz" "third_party/x264/x264-$x264.tar.gz"
tar -xzf "third_party/x264/x264-$x264.tar.gz" -C "$root"
mv "$root/x264-$old" "$root/x264-$new"
tar -czf "$root/source.tar.gz" -C "$root" "x264-$new"
find . -name '*.bak' -delete
build=packages/web/dav1d/build.sh
sed -i.bak '/^fetch()/,$d' "$build"
cat >>"$build" <<'BUILD'
test -s "$1/dav1d.tar.gz" && test -s "$1/wasi-sdk.tar.gz"
if [ -f "$root/broken" ]; then
	echo 'failed @user #42 fixes `cmd` $(touch injected)'
	exit 1
fi
printf '\0wasm-test' >"$here/dav1d.wasm"
BUILD
git init -q -b main
git add .
git update-index --add --cacheinfo "160000,$aom,$sys/aom"
git commit -qm seed
git clone -q --bare . "$root/origin"
cd "$root"

cat >bin/curl <<'CURL'
#!/usr/bin/env bash
set -eu
[ ! -f "$root/offline" ] || exit 22
while [ $# -gt 1 ]; do
	if [ "$1" = -o ]; then out=$2; shift; fi
	shift
done
case $1 in
*/libyuv/+log/*) echo ")]}'"; echo '{"log":[{"message":"CVE-2030-4567"}]}' ;;
*/compare/*) echo '{"total_commits":1,"commits":[{"commit":{"message":"CVE-2030-1234 fixes #1 @name `cmd` $(touch injected)"}}]}' ;;
*/x264/-/archive/*) cp "$root/source.tar.gz" "$out" ;;
*/x264.json) echo '{"versions":{"stable":"123"}}' ;;
*/x264/vcpkg.json) echo '{"version":"456"}' ;;
*/ports/opus/vcpkg.json) echo '{"version":"98.0.0"}' ;;
*/ports/opus/portfile.cmake) printf '    SHA512 %0128d\n' 1 ;;
*/ports/libyuv/portfile.cmake) printf '    REF %040d\n' 2 ;;
*/opus.json)
	if [ -f "$root/current" ]; then
		read -r archive sha < <(grep '^opus-[0-9.]*\.tar\.gz ' .github/release/linked-sources.list)
		v=${archive#opus-}
		v=${v%.tar.gz}
	else
		v=98.0.0
		sha=$(printf '%064d' 3)
	fi
	echo "{\"versions\":{\"stable\":\"$v\"},\"urls\":{\"stable\":{\"url\":\"https://example.org/opus-$v.tar.gz\",\"checksum\":\"$sha\"}},\"patches\":[]}" ;;
*/wasi-sdk/releases/latest) echo '{"tag_name":"wasi-sdk-99","body":"CVE-2030-1234"}' ;;
*/dav1d/archive/* | */wasi-sdk/releases/download/*) echo "$1" >"$out" ;;
*/channel-rust-stable.toml) echo 'pkg.rust.version = "98.0.0 (stable)"' ;;
*/RELEASES.md) echo "CVE-2030-1234" ;;
*/uv/releases/latest) echo '{"tag_name":"98.1.0","body":"notes"}' ;;
*/bun/releases/latest) echo '{"tag_name":"bun-v98.2.0","body":"notes"}' ;;
*/dist/index.json) echo '[{"version":"v24.99.0","lts":"a"},{"version":"v26.1.0","lts":"b"}]' ;;
*/crates/cargo-about) echo '{"crate":{"max_stable_version":"98.3.0"}}' ;;
*/npm) echo '{"versions":{"11.99.0":{},"12.0.0":{},"11.99.1-rc":{}}}' ;;
*/twine/json) echo '{"info":{"version":"98.4.0"}}' ;;
*) exit 22 ;;
esac
CURL
cat >bin/gh <<'GH'
#!/usr/bin/env bash
set -eu
echo "$*" >>"$root/calls"
case "$1 $2" in
'api --paginate') cat "$root/pulls" ;;
'pr create' | 'pr edit') cat >"$root/sent" ;;
'run list') cat "$root/runs" ;;
'workflow run' | 'pr ready') ;;
*) exit 2 ;;
esac
GH
chmod +x bin/*
echo '[[]]' >pulls
echo 0 >runs

checkout() {
	cd "$root"
	export RUNNER_TEMP=$root/run-$1
	mkdir "$RUNNER_TEMP"
	git clone -q "$root/origin" "$RUNNER_TEMP/work"
	cd "$RUNNER_TEMP/work"
	out=$RUNNER_TEMP/update
	diff=$out/update.diff
}
prepare() {
	checkout "$1"
	"$here/source-update.sh" "$1"
	grep -qx 'false' "$out/draft"
	grep -Eq '^(build|bump|chore|ci|docs|feat|fix|perf|refactor|revert|style|test)(\([^[:space:]()]+\))?!?: [^[:space:]].*$' "$out/title"
	has CVE-2030-1234 "$out/body"
	if [ -e injected ] || grep -Eq '[@#`$]|fixes' "$out/body"; then fail "unsafe text"; fi
}
open_pr() {
	(cd "$root/run-open/work" && git read-tree HEAD && python3 -I "$here/open-update.py" "$1" "$out")
}
checkout open
checkout no-update
touch "$root/current"
"$here/source-update.sh" opus
[ ! -e "$out" ] || fail "nothing newer"
mv "$root/current" "$root/offline"
if "$here/source-update.sh" opus >log 2>&1 || [ -e "$out" ] || [ -e "$root/calls" ]; then fail network; fi
mv "$root/offline" "$root/online"
echo "ok   current and offline"

prepare libaom
has "Subproject commit $(git -C "$root/aom" rev-parse HEAD)" "$diff"
has '+version = "' "$diff"
has '+libaom.98.1.0' "$diff"
has 'aom/new.h' "$out/body"
checkout shifted
echo extra >"$root/aom/aom/new.h"
echo old >>"$root/aom/aom/new.h"
git -C "$root/aom" commit -qam shifted
git -C "$root/aom" tag v98.1.1
"$here/source-update.sh" libaom
grep -qx true "$out/draft"
has test.patch "$out/body"
open_pr libaom
has --draft "$root/calls"
has test.patch "$root/sent"
[ "$(git -C "$root/origin" rev-parse "update/libaom:$sys/aom")" = "$(git -C "$root/aom" rev-parse HEAD)" ]
echo "ok   prerelease ignored and shifted hunk rejected"

prepare x264
has "x264-$new.tar.gz" "$diff"
has '+X264_REV=r2' "$diff"
has "Debian unstable unavailable" "$out/body"
(cd third_party/x264 && sha256sum -c SHA256SUMS && sha512sum -c SHA512SUMS) >/dev/null
open_pr x264
git -C "$root/origin" cat-file -e "update/x264:third_party/x264/x264-$new.tar.gz"
checkout broken-x264
patch=$(basename third_party/x264/patches/0001-*)
echo "not a patch" >"third_party/x264/patches/$patch"
git commit -qam broken
"$here/source-update.sh" x264
grep -qx true "$out/draft"
has "$patch" "$out/body"

prepare vcpkg
has CVE-2030-4567 "$out/body"
has "+VCPKG_COMMIT=$(git -C "$root/ports" rev-parse HEAD)" "$diff"
has '+opus-98.0.0-vcpkg.tar.gz' "$diff"
has "+libyuv-$(printf '%040d' 2)" "$diff"
open_pr vcpkg
prepare tools
for pin in RUST_TOOLCHAIN=98.0.0 UV_VERSION=98.1.0 BUN_VERSION=98.2.0 NODE_VERSION=24.99.0 \
	CARGO_ABOUT=98.3.0 NPM_VERSION=11.99.0 TWINE_VERSION=98.4.0; do
	has "+$pin" "$diff"
done
open_pr tools
prepare dav1d
has '+DAV1D=98.2.0' "$diff"
has '+WASI_SDK=99' "$diff"
has 'GIT binary patch' "$diff"
open_pr dav1d
checkout broken-build
touch "$root/broken"
"$here/source-update.sh" dav1d
grep -qx true "$out/draft"
has 'dav1d build.sh' "$out/body"
has 'failed' "$out/body"
if grep -Eq '[@#`$]|fixes' "$out/body"; then fail "unsafe draft"; fi

echo '[[{"head":{"repo":{"full_name":"example/project"}},"number":8,"title":"chore: dav1d 97.0.0","state":"open","body":"","draft":false}]]' >"$root/pulls"
open_pr dav1d
has "pr edit 8" "$root/calls"
has "pr ready 8 --undo" "$root/calls"
has "failed" "$root/sent"
: >"$root/calls"
prepare opus
has '+opus-98.0.0.tar.gz' "$diff"
echo bad >>.github/workflows/ci.yml
git diff .github/workflows/ci.yml >>"$diff"
if open_pr opus >log 2>&1; then fail workflows; fi
has 'refusing changes to .github/workflows' log
git diff --cached --binary >"$diff"
echo 'chore: Opus 1.2.3' >"$out/title"
if open_pr opus >log 2>&1; then fail "mismatched title"; fi
has 'title does not match' log
echo 'chore: Opus 98.0.0' >"$out/title"
checkout publisher
out=$root/run-opus/update
pull() {
	echo "[[{\"head\":{\"repo\":{\"full_name\":\"example/project\"},\"sha\":\"$head\"},\"title\":\"chore: Opus 98.0.0\",\"state\":\"$1\",\"merged_at\":null,\"body\":\"\"}]]" >"$root/pulls"
}
head=$(git rev-parse HEAD)
pull closed
open_pr opus
if git -C "$root/origin" rev-parse --verify -q update/opus; then fail closed; fi
echo '[[]]' >"$root/pulls"
open_pr opus
has 'pr create --base main --head update/opus' "$root/calls"
has 'workflow run ci.yml --ref update/opus' "$root/calls"
has 'workflow run release.yml --ref update/opus -f dry_run=true' "$root/calls"
has CVE-2030-1234 "$root/sent"
head=$(git -C "$root/origin" rev-parse update/opus)
pull open
echo 1 >"$root/runs"
: >"$root/calls"
open_pr opus
if grep -Eq '^pr |^workflow ' "$root/calls"; then fail duplicate; fi
human=$(git commit-tree "HEAD^{tree}" -p HEAD -m human)
git push -q -f origin "$human:refs/heads/update/opus"
echo '[[]]' >"$root/pulls"
open_pr opus >log
has 'human commits' log
[ "$(git -C "$root/origin" rev-parse update/opus)" = "$human" ] || fail human
[ "$(git -C "$root/origin" rev-parse main)" = "$(git -C "$root/seed" rev-parse HEAD)" ] || fail main
echo "all passed"
