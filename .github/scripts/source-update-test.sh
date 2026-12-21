#!/usr/bin/env bash
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
workflow=$here/../workflows/source-updates.yml
root=$(mktemp -d "${TMPDIR:-/tmp}/source-test.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
export root TMPDIR=$root PATH="$root/bin:$PATH" GITHUB_REPOSITORY=example/project
export GIT_CONFIG_GLOBAL=$root/config GIT_CONFIG_NOSYSTEM=1 GIT_ALLOW_PROTOCOL=file
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
unset GITHUB_TOKEN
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
repos=(webmproject/libvpx AOMediaCodec/SVT-AV1 ultravideo/kvazaar)
for repo in "${repos[@]}"; do
	lib=${repo##*/}
	remote "$lib" "https://github.com/$repo.git"
	git -C "$lib" tag v98.9.0
	git -C "$lib" commit -q --allow-empty -m "$lib"
	git -C "$lib" tag -a v98.10.0 -m release
	git -C "$lib" tag v99.0.0-rc1
done
aom=$(git -C aom rev-parse HEAD)
x264=$(git -C x264 rev-parse HEAD)
mkdir -p aom/aom aom/third_party/{fastfeat,vector,x86inc}
for notice in aom/{LICENSE,PATENTS} aom/third_party/{fastfeat,vector,x86inc}/LICENSE; do
	echo "new $notice" >"$notice"
done
echo old >aom/aom/new.h
git -C aom add .
# shellcheck disable=SC2016
git -C aom commit -qm 'CVE-2030-1234 fixes @name #123 `bad` $(touch injected)'
git -C aom tag -a v98.1.0 -m release
git -C aom tag v99.0.0-rc1
git -C ports tag 2099.01.01
git -C dav1d tag 98.2.0
git -C dav1d tag 99.0.0-rc1

mkdir seed
cd "$here/../.."
tar -cf - .github/pins.env .github/release/linked-sources.list .github/workflows/ci.yml \
	third_party/{libaom,x264} README.md THIRD_PARTY.md CHANGELOG.md docs/content/docs/install/server.mdx \
	crates/starfold-aom-sys/{build.rs,src/lib.rs,Cargo.toml,patches} crates/starfold-server/Cargo.toml \
	Cargo.lock packages/web/dav1d bench/arms/libs.sh | tar -xf - -C "$root/seed"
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
rev=$(sed -n 's/^X264_REV=r//p' .github/pins.env)
sed -i.bak "s/r$rev/r1/g; s/$rev /1 /g; s/\.$rev\"/.1\"/" .github/pins.env third_party/x264/{README.md,build.sh,vcpkg-port/vcpkg.json} \
	README.md THIRD_PARTY.md CHANGELOG.md docs/content/docs/install/server.mdx
short=$(echo "$old" | cut -c1-7)
sed -i.bak "s/$old/$x264/g; s/$short/$(echo "$x264" | cut -c1-7)/g" \
	.github/pins.env third_party/x264/{README.md,build.sh,vcpkg-port/portfile.cmake}
mv "third_party/x264/x264-$old.tar.gz" "third_party/x264/x264-$x264.tar.gz"
tar -xzf "third_party/x264/x264-$x264.tar.gz" -C "$root"
cp -R "$root/x264-$old/." "$root/x264/"
git -C "$root/x264" add .
git -C "$root/x264" commit -qm CVE-2030-1234
new=$(git -C "$root/x264" rev-parse HEAD)
mv "$root/x264-$old" "$root/x264-$new"
tar -czf "$root/source.tar.gz" -C "$root" "x264-$new"
find . -name '*.bak' -delete
build=packages/web/dav1d/build.sh
sed -i.bak '/^fetch()/,$d' "$build"
cat >>"$build" <<'BUILD'
if env | grep -q test-token; then echo "token in rebuild"; exit 1; fi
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
case "$*" in *test-token*) echo "token on command line" >&2; exit 1 ;; esac
config=
redirect=no
while [ $# -gt 1 ]; do
	case $1 in --location | -L* | -[!-]*L*) redirect=yes ;; esac
	if [ "$1" = --config ]; then [ "$2" = - ]; config=$(cat); shift; fi
	if [ "$1" = -o ]; then out=$2; shift; fi
	shift
done
case "$RUNNER_TEMP:$1" in
*/run-dav1d:https://api.github.com/* | */run-vcpkg:https://api.github.com/*)
	[ "$redirect" = no ] || exit 1
	[ "$config" = 'header = "Authorization: Bearer test-token"' ] || exit 1 ;;
*) [ -z "$config" ] || exit 1 ;;
esac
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
*/auditwheel/json) echo '{"info":{"version":"98.5.0"}}' ;;
*) exit 22 ;;
esac
CURL
cat >bin/gh <<'GH'
#!/usr/bin/env bash
set -eu
echo "$*" >>"$root/calls"
case "$1 $2" in
'api --paginate') cat "$root/pulls" ;;
'pr create' | 'pr edit') cat >"$root/sent"; [ ! -f "$root/interrupt" ] ;;
'run list')
	[ "$3" = --workflow ] && [ "$5" = --commit ] || exit 2
	if [ -f "$root/$4-$6" ]; then echo 1; else echo 0; fi ;;
'pr ready') if [ "${4:-}" = --undo ]; then git -C "$root/origin" rev-parse update/dav1d >"$root/before-draft"; fi ;;
'workflow run') ;;
*) exit 2 ;;
esac
GH
chmod +x bin/*
echo '[[]]' >pulls

step() {
	awk -v name="$1" '
		$0 == "      - name: " name { found=1 }
		found && /^        run: \|/ { script=1; next }
		script && !/^          / { exit }
		script { print }
	' "$workflow" | bash -e
}
checkout() {
	cd "$root"
	export RUNNER_TEMP=$root/run-$1
	mkdir "$RUNNER_TEMP"
	step "Initialize update"
	git clone -q "$root/origin" "$RUNNER_TEMP/work"
	prepared "$1"
}
prepared() {
	cd "$root/run-$1/work"
	out=$root/run-$1/update
	diff=$out/update.diff
}
prepare() {
	checkout "$1"
	case $1 in dav1d | vcpkg) export GITHUB_TOKEN=test-token ;; esac
	"$here/source-update.sh" "$1"
	grep -qx updated "$out/status" || fail "updated status for $1"
	grep -qx 'false' "$out/draft" || fail "unexpected draft for $1"
	[ "$(cat "$out/base")" = "$(git rev-parse HEAD)" ] || fail base
	grep -Eq '^(build|bump|chore|ci|docs|feat|fix|perf|refactor|revert|style|test)(\([^[:space:]()]+\))?!?: [^[:space:]].*$' "$out/title"
	has CVE-2030-1234 "$out/body"
	if [ -e injected ] || grep -Eq '[@#`$]|fixes' "$out/body"; then fail "unsafe text"; fi
}
open_pr() {
	(cd "$root/run-open/work" && git read-tree HEAD && python3 -I "$here/open-update.py" "$1" "$out")
}
checkout open
has "if: always() && matrix.source != 'audit'" "$workflow"
mkdir -p .github/scripts "$RUNNER_TEMP/updates"
echo 'import sys; print(sys.argv[-1])' >.github/scripts/open-update.py
open_step="Open or update the pull request"
if (SOURCE=opus step "$open_step") >log 2>&1; then fail "missing artifact"; fi
has "No artifact for opus" log
first=$RUNNER_TEMP/updates/update-opus-1
second=$RUNNER_TEMP/updates/update-opus-2
mkdir "$first"
echo updated >"$first/status"
[ "$(SOURCE=opus step "$open_step")" = "$first" ] || fail "retry open"
mkdir "$second"
for status in failed up-to-date; do
	echo "$status" >"$second/status"
	[ "$(SOURCE=opus step "$open_step")" = "No update to open for opus" ] || fail "stale attempt"
done
checkout no-update
touch "$out/.extra"
if "$here/source-update.sh" opus >log 2>&1; then fail "unexpected artifact file"; fi
rm "$out/.extra"
touch "$root/current"
"$here/source-update.sh" opus
grep -qx up-to-date "$out/status" || fail "nothing newer"
checkout offline
mv "$root/current" "$root/offline"
if "$here/source-update.sh" opus >log 2>&1 || [ -e "$root/calls" ]; then fail network; fi
grep -qx failed "$out/status" || fail "failed status"
mv "$root/offline" "$root/online"
mkdir bin
printf '#!/bin/sh\nexit 1\n' >bin/cp
chmod +x bin/cp
if PATH="$PWD/bin:$PATH" "$here/source-update.sh" opus >log 2>&1; then fail "copy error"; fi
grep -qx failed "$out/status" || fail "published before copy"
echo "ok   current and offline"

jobs=()
for source in libaom x264 vcpkg tools bench dav1d opus; do
	prepare "$source" &
	jobs+=("$!")
done
failed=0
for job in "${jobs[@]}"; do wait "$job" || failed=1; done
[ "$failed" = 0 ] || fail prepare

prepared libaom
has "Subproject commit $(git -C "$root/aom" rev-parse HEAD)" "$diff"
has '+version = "' "$diff"
has '+libaom.98.1.0' "$diff"
has 'aom/new.h' "$out/body"
for notice in third_party/libaom/*; do
	has "Updated $notice" "$out/body"
	has "+$(cat "$notice")" "$diff"
done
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
checkout missing-notice
git -C "$root/aom" rm -q third_party/vector/LICENSE
git -C "$root/aom" commit -qm missing
git -C "$root/aom" tag v98.1.2
if "$here/source-update.sh" libaom >log 2>&1; then fail "missing notice"; fi
grep -qx failed "$out/status" || fail "missing notice status"
has "missing upstream notice third_party/vector/LICENSE" log

prepared x264
has "x264-$new.tar.gz" "$diff"
has '+X264_REV=r2' "$diff"
has "Debian unstable unavailable" "$out/body"
(cd third_party/x264 && sha256sum -c SHA256SUMS && sha512sum -c SHA512SUMS) >/dev/null
open_pr x264
git -C "$root/origin" cat-file -e "update/x264:third_party/x264/x264-$new.tar.gz"
checkout stale-x264
sed -i.bak 's/^X264_REV=r1$/X264_REV=r2/' .github/pins.env
git commit -qam stale
if "$here/source-update.sh" x264 >log 2>&1; then fail revision; fi
has 'revision did not increase' log
for patch in third_party/x264/{patches/0001-*,vcpkg-port/configure.patch,vcpkg-port/version.diff.in}; do
	checkout "broken-${patch##*/}"
	echo "not a patch" >"$patch"
	git commit -qam broken
	"$here/source-update.sh" x264
	grep -qx true "$out/draft" || fail "${patch##*/} did not give a draft"
	has "${patch##*/}" "$out/body"
done

prepared vcpkg
has CVE-2030-4567 "$out/body"
has "+VCPKG_COMMIT=$(git -C "$root/ports" rev-parse HEAD)" "$diff"
has '+opus-98.0.0-vcpkg.tar.gz' "$diff"
has "+libyuv-$(printf '%040d' 2)" "$diff"
open_pr vcpkg
prepared tools
for pin in RUST_TOOLCHAIN=98.0.0 UV_VERSION=98.1.0 BUN_VERSION=98.2.0 NODE_VERSION=24.99.0 \
	CARGO_ABOUT=98.3.0 NPM_VERSION=11.99.0 TWINE_VERSION=98.4.0 AUDITWHEEL_VERSION=98.5.0; do
	has "+$pin" "$diff"
done
open_pr tools
closed_tools() {
	cat >"$root/pulls" <<PULL
[[{"head":{"repo":{"full_name":"example/project"},"sha":"$1"},"state":"closed","merged_at":null,
"body":"<!-- source-update tools UV_VERSION=97.0.0 -->"}]]
PULL
	: >"$root/calls"
	open_pr tools
}
closed_tools "$(git rev-parse HEAD)"
has 'pr create' "$root/calls"
head=$(git -C "$root/origin" rev-parse update/tools)
closed_tools "$head"
if grep -q '^pr create' "$root/calls"; then fail "reopened closed update with stale marker"; fi
sed -i.bak 's/^+UV_VERSION=98.1.0$/+UV_VERSION=98.1.1/' "$diff"
closed_tools "$head"
has 'pr create' "$root/calls"
echo '[[]]' >"$root/pulls"

cp "$here/../release/python-platform-wheels.sh" .github/release/
wheel=.github/release/python-platform-wheels.sh
pure=starfold_server-1-py3-none-any.whl
touch "$pure"
echo 'print("starfold_server-1-py3-none-any.whl")' >.github/release/python-platform-wheel.py
for archive in starfold-1-{x86_64-linux,aarch64-linux,aarch64-macos}.tar.gz starfold-1-x86_64-windows.zip; do
	touch "$archive"
	sha256sum "$archive" >"$archive.sha256"
done
mkdir bin
printf '#!/bin/sh\necho Linux\n' >bin/uname
printf '#!/bin/sh\necho "$*" >uvx.args\n' >bin/uvx
chmod +x bin/*
for override in '' 98.6.0; do
	PATH="$PWD/bin:$PATH" LINUX_WHEELS=1 AUDITWHEEL_VERSION=$override bash "$wheel" 1 . "$pure" . >log
	grep -Fxq -- "--quiet auditwheel==${override:-98.5.0} show $pure" uvx.args || fail "auditwheel pin"
done

prepared bench
grep -q 'options: .*bench' "$workflow" || fail "bench option"
[ "$(grep -c 'source: .*"bench"' "$workflow")" = 2 ] || fail "bench matrices"
libs=bench/arms/libs.sh
grep -qx 'chore: benchmark libraries' "$out/title"
for repo in "${repos[@]}"; do
	tag=$(awk -v url="https://github.com/$repo.git" '$2 == url { print $3 }' "$root/seed/$libs")
	has "fetch https://github.com/$repo.git v98.10.0 $(git -C "$root/${repo##*/}" rev-parse HEAD)" "$diff"
	has "https://github.com/$repo/compare/$tag...v98.10.0" "$out/body"
done
open_pr bench
for edit in 's/v98.10.0/v98.10.0-rc1/' 's/v98.10.0 /v98.10.0 f/' 's/v98.10.0 ./v98.10.0 z/' \
	's/webmproject/other/' 's/libx265-dev/other/'; do
	sed -i.bak "$edit" "$libs"
	git diff HEAD -- "$libs" >"$diff"
	mv "$libs.bak" "$libs"
	if open_pr bench >log 2>&1; then fail "accepted $edit"; fi
	has 'invalid benchmark pin' log
done
checkout ahead
sed -i.bak '/libvpx.git/s/ v[0-9.]* / v99.0.0 /' "$libs"
git commit -qam ahead
before=$(grep 'libvpx.git' "$libs")
"$here/source-update.sh" bench
grep -Fxq "$before" "$libs" || fail "downgraded libvpx"

prepared dav1d
has '+DAV1D=98.2.0' "$diff"
has '+WASI_SDK=99' "$diff"
sha() { echo "https://github.com/$1" | sha256sum | cut -d' ' -f1; }
has "+DAV1D_SHA256=$(sha videolan/dav1d/archive/refs/tags/98.2.0.tar.gz)" "$diff"
has "+WASI_SDK_SHA256=$(sha WebAssembly/wasi-sdk/releases/download/wasi-sdk-99/wasi-sdk-99.0-x86_64-linux.tar.gz)" "$diff"
has 'GIT binary patch' "$diff"
open_pr dav1d
checkout changed-download
sed -i.bak 's/^DAV1D=.*/DAV1D=98.2.0/' "$build"
git commit -qam "same version"
if "$here/source-update.sh" dav1d >log 2>&1; then fail "changed download"; fi
grep -qx failed "$out/status" || fail "changed download status"
has 'dav1d checksum changed without a new version' log
checkout broken-build
touch "$root/broken"
"$here/source-update.sh" dav1d
grep -qx true "$out/draft"
has 'dav1d build.sh' "$out/body"
has 'failed' "$out/body"
if grep -Eq '[@#`$]|fixes' "$out/body"; then fail "unsafe draft"; fi

dav1d_pr() {
	head=$(git -C "$root/origin" rev-parse update/dav1d)
	cat >"$root/pulls" <<PULL
[[{"head":{"repo":{"full_name":"example/project"},"sha":"$head"},"number":8,"title":"chore: dav1d 98.2.0",
"state":"open","body":"<!-- source-update dav1d 98.2.0-99 -->","draft":$1}]]
PULL
	: >"$root/calls"
	open_pr dav1d
	has "pr edit 8" "$root/calls"
}
dav1d_pr false
has "pr ready 8 --undo" "$root/calls"
[ "$(cat "$root/before-draft")" = "$head" ] || fail "pushed before draft"
has "failed" "$root/sent"
[ "$(git -C "$root/origin" rev-parse update/dav1d)" != "$head" ] || fail "broken build not pushed"
dav1d_pr true
if grep -q '^pr ready' "$root/calls"; then fail "draft unchanged"; fi
prepared dav1d
dav1d_pr true
grep -qx "pr ready 8" "$root/calls" || fail "still draft"
if grep -q 'failed' "$root/sent"; then fail "stale body"; fi
git -C "$root/origin" show update/dav1d:packages/web/dav1d/dav1d.wasm | cmp - packages/web/dav1d/dav1d.wasm
dav1d_pr true
grep -qx "pr ready 8" "$root/calls" || fail "still draft"
: >"$root/calls"
prepared opus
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
git -C "$root/aom" rev-parse HEAD >"$out/base"
if open_pr opus >log 2>&1; then fail "stale base"; fi
has 'main moved' log
git rev-parse HEAD >"$out/base"
checkout publisher
out=$root/run-opus/update
pull() {
	cat >"$root/pulls" <<PULL
[[{"head":{"repo":{"full_name":"example/project"},"sha":"$head"},"number":9,"title":"chore: Opus 98.0.0",
"state":"$1","merged_at":null,"draft":${2:-false},"body":$(jq -Rs . "$root/sent")}]]
PULL
}
head=$(git rev-parse HEAD)
pull closed
open_pr opus
if git -C "$root/origin" rev-parse --verify -q update/opus; then fail closed; fi
echo '[[]]' >"$root/pulls"
touch "$root/interrupt"
if open_pr opus >log 2>&1; then fail "interrupted create"; fi
head=$(git -C "$root/origin" rev-parse update/opus)
mv "$root/interrupt" "$root/resume"
: >"$root/calls"
open_pr opus
[ "$(git -C "$root/origin" rev-parse update/opus)" = "$head" ] || fail "duplicate push"
has 'pr create --base main --head update/opus' "$root/calls"
has 'workflow run ci.yml --ref update/opus' "$root/calls"
has 'workflow run release.yml --ref update/opus -f dry_run=true' "$root/calls"
has CVE-2030-1234 "$root/sent"
pull open
touch "$root/ci.yml-$head"
: >"$root/calls"
open_pr opus
has 'workflow run release.yml --ref update/opus -f dry_run=true' "$root/calls"
if grep -Eq '^pr |^workflow run ci.yml' "$root/calls"; then fail "extra dispatch"; fi
touch "$root/release.yml-$head"
advance_main() (
	cd "$root/run-open/work"
	git read-tree HEAD
	echo unrelated >>README.md
	git commit -qam unrelated
	git rev-parse HEAD >"$out/base"
)
advance_main
: >"$root/calls"
open_pr opus
[ "$(git -C "$root/origin" rev-parse update/opus)" = "$head" ] || fail "main alone caused a push"
if grep -Eq '^pr |^workflow ' "$root/calls"; then fail duplicate; fi
echo "More notes" >>"$out/body"
open_pr opus
has "pr edit 9" "$root/calls"
has "More notes" "$root/sent"
[ "$(git -C "$root/origin" rev-parse update/opus)" = "$head" ] || fail "body alone caused a push"
pull open true
open_pr opus
has "pr ready 9" "$root/calls"
[ "$(git -C "$root/origin" rev-parse update/opus^)" = "$(cat "$out/base")" ] || fail "stale parent"
echo '[[]]' >"$root/pulls"
advance_main
: >"$root/calls"
open_pr opus
[ "$(git -C "$root/origin" rev-parse update/opus^)" = "$(cat "$out/base")" ] || fail "stale parent without PR"
has 'pr create --base main --head update/opus' "$root/calls"
has 'workflow run ci.yml --ref update/opus' "$root/calls"
for author in "$GIT_AUTHOR_EMAIL" '41898282+github-actions[bot]@users.noreply.github.com'; do
	human=$(GIT_AUTHOR_EMAIL=$author git commit-tree "HEAD^{tree}" -p HEAD -m human)
	git push -q -f origin "$human:refs/heads/update/opus"
	open_pr opus >log
	has 'human commits' log
	[ "$(git -C "$root/origin" rev-parse update/opus)" = "$human" ] || fail human
done
[ "$(git -C "$root/origin" rev-parse main)" = "$(git -C "$root/seed" rev-parse HEAD)" ] || fail main
echo "all passed"
