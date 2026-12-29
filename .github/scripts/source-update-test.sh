#!/usr/bin/env bash
# shellcheck disable=SC2016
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
mkdir -p aom/aom/internal aom/third_party/{fastfeat,x86inc}
echo old >aom/aom/internal/nested.h
git -C aom add .
git -C aom commit -qm nested
aom=$(git -C aom rev-parse HEAD)
x264=$(git -C x264 rev-parse HEAD)
for notice in aom/{LICENSE,PATENTS} aom/third_party/{fastfeat,x86inc}/LICENSE; do
	echo "new $notice" >"$notice"
done
echo old >aom/aom/new.h
echo new >aom/aom/internal/nested.h
git -C aom add .
git -C aom commit -qm 'CVE-2030-1234 fixes @name #123 `bad` $(touch injected)'
git -C aom tag -a v98.1.0 -m release
git -C aom tag v99.0.0-rc1
git -C ports tag 2099.01.01
git -C dav1d tag -a 98.2.0 -m release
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
sed -i.bak "s/$old/$aom/g" "$sys/build.rs" "$sys/src/lib.rs" docs/content/docs/install/server.mdx THIRD_PARTY.md
sed -E -i.bak 's/((libaom\.|v)[0-9.]+)-[0-9]+-g[0-9a-f]+/\1/g' \
	"$sys/Cargo.toml" Cargo.lock "$sys/build.rs" "$sys/src/lib.rs"
sed -E -i.bak 's/upstream libaom main \(unreleased, after (v[0-9.]+)\)/libaom \1/; s/ starfold will move to the next release tag\.//' \
	docs/content/docs/install/server.mdx THIRD_PARTY.md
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
	THIRD_PARTY.md CHANGELOG.md docs/content/docs/install/server.mdx
short=$(echo "$old" | cut -c1-7)
sed -i.bak "s/$old/$x264/g; s/$short/$(echo "$x264" | cut -c1-7)/g" \
	.github/pins.env third_party/x264/{README.md,build.sh,vcpkg-port/portfile.cmake}
mv "third_party/x264/x264-$old.tar.gz" "third_party/x264/x264-$x264.tar.gz"
tar -xzf "third_party/x264/x264-$x264.tar.gz" -C "$root"
cp -R "$root/x264-$old/." "$root/x264/"
(
	cd "$root/x264"
	sed -i.bak '1a\
touch "$root/executed"; exit 1
' version.sh
	awk '{ print } !done && /^fi$/ {print "touch \"$root/executed\"; exit 1"; done=1}' configure >configure.tmp
	cat configure.tmp >configure
	rm version.sh.bak configure.tmp
	echo '$(shell touch "$$root/executed")' >Makefile
	echo ignored >ignored
	echo '$Format:%H$' >substitute
	printf 'ignored export-ignore\nsubstitute export-subst\n' >.gitattributes
	git add -f .
	git commit -qm CVE-2030-1234
)
new=$(git -C "$root/x264" rev-parse HEAD)
git -C "$root/x264" -c tar.umask=0002 archive --format=tar.gz --prefix="x264-$new/" HEAD >"$root/source.tar.gz"
git config --global tar.umask 0077
build=packages/web/dav1d/build.sh
has 'https://github.com/videolan/dav1d/archive/$DAV1D_COMMIT.tar.gz' "$build"
sed -i.bak '/^fetch()/,$d' "$build"
echo 'touch "$root/executed"' >>"$build"
sed -i.bak '2i\
if env | grep -q test-token || grep -q test-token; then touch "$root/leaked"; exit 1; fi
' third_party/x264/build.sh
find . -name '*.bak' -delete
git init -q -b main
git add .
git update-index --add --cacheinfo "160000,$aom,$sys/aom"
git commit -qm seed
git clone -q --bare . "$root/origin"
cd "$root"

export real_git real_tar
real_git=$(command -v git)
real_tar=$(command -v tar)
mkdir guard forbidden
cat >guard/sitecustomize.py <<'GUARD'
import sys

def check(event, args):
    if event == "subprocess.Popen":
        command, argv = args[:2]
        if (command == "git" and ("clone" in argv or "checkout" in argv)) or (command == "curl" and "-o" in argv):
            assert sys.modules["update"].token is None, "token retained"

sys.addaudithook(check)
GUARD
cat >guard/git <<'GUARD'
#!/bin/bash
set -eu
if env | grep -q test-token || grep -q test-token; then touch "$root/leaked"; exit 1; fi
case "$0" in */tar)
	if [[ "$RUNNER_TEMP" == */run-dav1d ]]; then touch "$root/executed"; exit 1; fi
	exec "$real_tar" "$@" ;;
esac
case "$*" in
*checkout*FETCH_HEAD*)
	[[ "$*" == *core.symlinks=false* ]] || exit 1
	"$real_git" "$@"
	echo worktree >LICENSE
	exit ;;
*clone*stable*) [[ "$*" == *core.symlinks=false* ]] || exit 1 ;;
"cat-file blob "*:x264.h) echo "$3" >"$root/git-header" ;;
*" archive "*) if [ -f "$root/archive-error" ]; then "$real_git" "$@"; exit 1; fi ;;
*diff*':(glob)aom/*.h'*) if [ -e "$root/header" ]; then printf 'aom/https://bad.h\0'; exit; fi ;;
*"apply -v"*) if [ -e "$root/spoof" ]; then echo "applying patches/https://bad"; exit 1; fi ;;
esac
exec "$real_git" "$@"
GUARD
cp guard/git guard/tar
for cmd in bash meson ninja; do
	printf '#!/bin/sh\ntouch "$root/executed"\nexit 1\n' >"forbidden/$cmd"
done
chmod +x guard/* forbidden/*
cat >bin/curl <<'CURL'
#!/bin/bash
set -eu
[ ! -f "$root/offline" ] || exit 22
case "$*" in *test-token*) echo "token on command line" >&2; exit 1 ;; esac
config=
redirect=no
limit=
while [ $# -gt 1 ]; do
	case $1 in --location | -L* | -[!-]*L*) redirect=yes ;; esac
	if [ "$1" = --config ]; then [ "$2" = - ]; config=$(cat); shift; fi
	if [ "$1" = --max-filesize ]; then limit=$2; shift; fi
	if [ "$1" = -o ]; then out=$2; shift; fi
	shift
done
if [ -n "${out:-}" ]; then [ "$limit" = 500000000 ] || exit 1; fi
case "$RUNNER_TEMP:$1" in
*/run-dav1d:https://api.github.com/* | */run-vcpkg:https://api.github.com/*)
	[ "$redirect" = no ] || exit 1
	[ "$config" = 'header = "Authorization: Bearer test-token"' ] || exit 1 ;;
*) [ -z "$config" ] || exit 1 ;;
esac
case $1 in
*/libyuv/+log/*) echo ")]}'"; echo '{"log":[{"message":"CVE-2030-4567"}]}' ;;
*/compare/*) echo '{"total_commits":1,"commits":[{"commit":{"message":"CVE-2030-1234 CVE-2030-12345678 fixes #1 @name `cmd` $(touch injected)"}}]}' ;;
*/x264/-/archive/*) cp "$root/source.tar.gz" "$out" ;;
*/src/x264/) echo '{"versions":[{"suites":["sid"],"version":"1.WwW"}]}' ;;
*/x264.json) echo '{"versions":{"stable":"123:r1.0+build~rc"}}' ;;
*/x264/vcpkg.json) printf '{"version":"%065d"}\n' 1 ;;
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
*/bun/releases/latest) echo '{"tag_name":"bun-v98.2.0","body":"CVE-2030-5678"}' ;;
*/dist/index.json) echo '[{"version":"v24.99.0","lts":"a"},{"version":"v26.1.0","lts":"b"}]' ;;
*/crates/cargo-about) echo '{"crate":{"max_stable_version":"98.3.0"}}' ;;
*/npm) echo '{"versions":{"11.99.0":{},"12.0.0":{},"11.99.1-rc":{}}}' ;;
*/twine/json) echo '{"info":{"version":"98.4.0"}}' ;;
*/auditwheel/json) echo '{"info":{"version":"98.5.0"}}' ;;
*/gnu/binutils/) echo '<a href="binutils-2.9.1.tar.xz">a</a> <a href="binutils-98.10.tar.xz">b</a> <a href="binutils-98.6.tar.xz">c</a> <a href="binutils-99.1.tar.xz.sig">d</a>' ;;
*sourceware.org/*/binutils-98.10.tar.xz) if [ -f "$root/other-binutils" ]; then echo other; else echo binutils; fi >"$out" ;;
*/binutils-98.10.tar.xz) echo binutils >"$out" ;;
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
'pr ready') if [ "$3" = 8 ] && [ "${4:-}" = --undo ]; then git -C "$root/origin" rev-parse update/dav1d >"$root/before-draft"; fi ;;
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
	' "${2:-$workflow}" | bash -e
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
	local token='' draft=false
	case $1 in dav1d | vcpkg | x264 | libaom) token=test-token ;; esac
	if [ "$1" = dav1d ]; then
		draft=true
		export PATH="$root/forbidden:$PATH"
	fi
	PYTHONPATH="$root/guard" PATH="$root/guard:$PATH" /bin/bash "$here/source-update.sh" "$1" <<<"$token"
	grep -qx updated "$out/status" || fail "updated status for $1"
	grep -qx "$draft" "$out/draft" || fail "unexpected draft for $1"
	[ "$(cat "$out/base")" = "$(git rev-parse HEAD)" ] || fail base
	grep -Eq '^(build|bump|chore|ci|docs|feat|fix|perf|refactor|revert|style|test)(\([^[:space:]()]+\))?!?: [^[:space:]].*$' "$out/title"
	has CVE-2030-1234 "$out/body"
	if [ -e injected ] || grep -Eq '[@#`$]|fixes|CVE-2030-12345678' "$out/body"; then fail "unsafe text"; fi
}
open_pr() {
	(cd "${2:-$root/run-open/work}" && git read-tree HEAD && python3 -IB "$here/open-update.py" "$1" "$out")
}
checkout open
has "if: always() && matrix.source != 'audit'" "$workflow"
[ "$(grep -Fc 'name: update-${{ matrix.source }}-${{ github.run_attempt }}' "$workflow")" = 2 ] || fail "artifact names"
if grep -Eq 'pattern:|actions: write|sudo|GITHUB_TOKEN:' "$workflow"; then fail workflow; fi
[ "$(grep -c 'persist-credentials: false' "$workflow")" = 2 ] || fail "checkout credentials"
mkdir -p .github/scripts "$RUNNER_TEMP/updates/update-opus-1"
has '          TOKEN: ${{ github.token }}' "$workflow"
cat >.github/scripts/source-update.sh <<'SH'
#!/bin/bash
set -eu
read -r token
test "$1" = opus
test "$token" = test-token
test -z "${TOKEN+x}"
echo "::error::prepare"
SH
chmod +x .github/scripts/source-update.sh
SOURCE=opus TOKEN=test-token step "Prepare update" >log
grep -Eq '^::stop-commands::[0-9a-f]{32}$' log
[ "$(sed 1d log)" = "::error::prepare" ] || fail "prepare commands"
sed -n '/name: Audit Bun/,/name: Prepare/p' "$workflow" | grep -A1 'run: |' | grep -q 'stop-commands' || fail "audit commands"
if grep -q 'git diff --exit-code' "$here/../workflows/ci.yml"; then fail "dav1d diff output"; fi
(
	mkdir -p "$root/workflow/packages/web"
	cp -R packages/web/dav1d "$root/workflow/packages/web/"
	cd "$root/workflow"
	mkdir mock
	export PATH="$PWD/mock:$PATH"
	printf '#!/bin/sh\n/usr/bin/mktemp -d "$root/build.XXXXXXXX"\n' >mock/mktemp
	cat >mock/sudo <<'SH'
#!/bin/bash
set -eu
case "$*" in
"chown nobody "*) exit ;;
"pkill -KILL -u nobody") touch killed; exit 1 ;;
"-u nobody env "*) rm -f killed ;;
"-u nobody test "* | "-u nobody head "*) test -f killed; echo "$3" >>checks ;;
*) exit 1 ;;
esac
shift 2
exec "$@"
SH
	chmod +x mock/*
	cat >packages/web/dav1d/build.sh <<'SH'
#!/bin/bash
set -eu
cd "$HOME"
test -z "${stop+x}"
printf '::error::upstream'
head -c 5000000 /dev/zero >dav1d.wasm
head -c 65536 /dev/zero >COPYING-dav1d
case $bad in
link) ln -sf COPYING-dav1d dav1d.wasm ;;
directory) rm COPYING-dav1d; mkdir COPYING-dav1d ;;
failed) exit 1 ;;
?*) printf x >>"$bad" ;;
esac
SH
	ci=$here/../workflows/ci.yml
	bad='' step "Build dav1d" "$ci" >log
	stop=$(sed -n '1s/^::stop-commands:://p' log)
	[[ $stop =~ ^[0-9a-f]{32}$ ]] || fail "dav1d stop"
	printf '::stop-commands::%s\n::error::upstream' "$stop" | cmp - log
	[ "$(grep -c test checks)" = 4 ] && [ "$(grep -c head checks)" = 2 ] || fail "checks as nobody"
	for bad in link directory failed dav1d.wasm COPYING-dav1d; do
		if bad=$bad step "Build dav1d" "$ci" >log 2>&1; then fail "dav1d $bad"; fi
	done
)
echo updated >"$RUNNER_TEMP/updates/update-opus-1/status"
echo 'import sys; print(sys.argv[-1])' >.github/scripts/open-update.py
open_step="Open or update the pull request"
mv "$out/status" "$out/missing"
if (SOURCE=opus step "$open_step") >log 2>&1; then fail "another attempt"; fi
has "Rerun all jobs" log
echo updated >"$out/status"
[ "$(SOURCE=opus step "$open_step")" = "$out" ] || fail "current attempt"
for status in failed up-to-date; do
	echo "$status" >"$out/status"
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
if python3 -B -c '
import sys
sys.path.insert(0, sys.argv.pop())
import update
update.drop_token()
assert update.token is None
update.api("https://api.github.com/compare/test")
' "$root" "$here/sources" <<<test-token >log 2>&1; then fail "late API call"; fi
has "API phase finished" log
echo "ok   current and offline"

jobs=()
for source in libaom x264 vcpkg tools rust bench dav1d opus; do
	prepare "$source" &
	jobs+=("$!")
done
failed=0
for job in "${jobs[@]}"; do wait "$job" || failed=1; done
[ "$failed" = 0 ] || fail prepare
[ ! -e "$root/leaked" ] || fail "token leaked"
[ ! -e "$root/executed" ] || fail "upstream code ran"

reject() {
	if open_pr "$1" >log 2>&1; then fail "accepted $1 $2"; fi
	has "$2" log
}
bad_diff() {
	case $2 in
	*"in $x/build.sh" | *"in $x/README.md" | *"in $x/vcpkg-port/"*)
		(
			cd "$x"
			for bits in 256 512; do
				"sha${bits}sum" README.md build.sh patches/* vcpkg-port/* x264-*.tar.gz >"SHA${bits}SUMS"
			done
		) ;;
	esac
	git diff --binary --no-renames HEAD >"$diff"
	reject "$1" "$2"
	if [ "$1" = x264 ]; then git restore "$x"/SHA*SUMS; fi
	git diff --cached --binary --no-renames HEAD >"$diff"
}
extra_lines() {
	local source=$1 path
	prepared "$source"
	shift
	for path in "$@"; do
		echo injected >>"$path"
		bad_diff "$source" "unexpected content in $path"
		git restore "$path"
	done
}
pins=.github/pins.env
linked=.github/release/linked-sources.list
x=third_party/x264
extra_lines libaom "$sys"/{Cargo.toml,build.rs,src/lib.rs} Cargo.lock crates/starfold-server/Cargo.toml docs/content/docs/install/server.mdx THIRD_PARTY.md
extra_lines x264 "$pins" CHANGELOG.md THIRD_PARTY.md docs/content/docs/install/server.mdx \
	"$x"/{build.sh,README.md,vcpkg-port/portfile.cmake,vcpkg-port/vcpkg.json,SHA256SUMS,SHA512SUMS}
extra_lines vcpkg "$pins" "$linked"
extra_lines opus "$linked"
extra_lines dav1d "$build"
extra_lines tools "$pins"
extra_lines rust "$pins"
extra_lines bench bench/arms/libs.sh
echo "ok   extra lines"

prepared dav1d
for key in DAV1D DAV1D_COMMIT DAV1D_SHA256; do
	sed -i.bak "s/^$key=.*/$(grep "^$key=" "$root/seed/$build")/" "$build"
	bad_diff dav1d "inconsistent dav1d pins"
	git restore "$build"
done
sed -i.bak 's/^DAV1D_COMMIT=./DAV1D_COMMIT=z/' "$build"
bad_diff dav1d "expected one match"
git restore "$build"
for file in packages/web/dav1d/{dav1d.wasm,COPYING-dav1d}; do
	echo added >>"$file"
	bad_diff dav1d "unexpected path"
	git restore "$file"
done
sed -i.bak '/^A maintainer/d' "$out/body"
reject dav1d "missing dav1d instructions"
mv "$out/body.bak" "$out/body"
sed -i.bak 's/^WASI_SDK=99$/WASI_SDK=1/' "$build"
sed -i.bak 's/99/1/g' "$out/body"
bad_diff dav1d "version did not increase"
mv "$out/body.bak" "$out/body"
git restore "$build"
sdk=$(sed -n 's/^WASI_SDK=//p' "$root/seed/$build")
sed -i.bak "s/^WASI_SDK=99$/WASI_SDK=$sdk/" "$build"
sed -i.bak '/^wasi-sdk /d; /WebAssembly/d' "$out/body"
bad_diff dav1d "checksum changed without a new version"
mv "$out/body.bak" "$out/body"
git restore "$build"
chmod -x "$build"
bad_diff dav1d "unexpected mode"
git restore "$build"

prepared opus
for edit in '$a\
https://example.com
' 's|github.com|other.com|' 's|...v98|...v97|' 's|https://|prefix https://|' '/https:/d'; do
	sed -i.bak "$edit" "$out/body"
	reject opus "compare link"
	mv "$out/body.bak" "$out/body"
done
bad_body() {
	prepared "$1"
	cp "$out/body" "$out/saved"
	for line in "${@:2}"; do
		echo "$line" >>"$out/body"
		reject "$1" "invalid update body"
		cp "$out/saved" "$out/body"
	done
}
bad_body libaom 'Failed at absent.patch' 'Updated third_party/libaom/README' 'aom/../bad.h'
bad_body x264 'Failed at build.sh' 'Homebrew ships 1~test' 'Homebrew ships 1..0' 'vcpkg ships 1.WWW' \
	"Debian unstable ships $(printf '%065d' 1)" 'Unknown ships 1.0'
bad_body vcpkg 'Windows Opus unchanged' 'libyuv unchanged'
bad_body opus 'More notes' 'Homebrew Opus 1.0.0 to 97.0.0' 'CVE-2030-1234, CVE-2030-12345678' \
	"$(python3 -c 'print(", ".join(["CVE-2030-1234"] * 151))')" \
	'Failed at test.patch' 'Homebrew unavailable' 'Changed headers' 'aom/new.h' 'libyuv unchanged'
sed -i.bak 's/98\.0\.0/98.0.0-rc/' "$linked"
bad_diff opus "expected one match"
git restore "$linked"
sed -i.bak '/^opus-.*-vcpkg/s/.$/x/' "$linked"
bad_diff opus "unexpected content"
git restore "$linked"

prepared vcpkg
sed -i.bak '/^vcpkg-ports-/s/[a-f0-9]\{40\}/0000000000000000000000000000000000000000/' "$linked"
bad_diff vcpkg "vcpkg commits disagree"
git restore "$linked"
sed -i.bak 's/^opus-98.0.0-vcpkg/opus-0.1.0-vcpkg/' "$linked"
sed -i.bak 's/98\.0\.0/0.1.0/g' "$out/body"
bad_diff vcpkg "version did not increase"
mv "$out/body.bak" "$out/body"
git restore "$linked"

prepared libaom
git diff --cached --binary --no-renames HEAD -- . ":(exclude)$sys/aom" >"$diff"
reject libaom "missing libaom gitlink"
git diff --cached --binary --no-renames HEAD >"$diff"
: >"$root/calls"
open_pr libaom
has --draft "$root/calls"
head=$(git -C "$root/origin" rev-parse update/libaom)
cat >"$root/pulls" <<PULL
[[{"head":{"repo":{"full_name":"example/project"},"sha":"$head"},"number":7,"title":"chore: libaom 98.1.0",
"state":"open","draft":false,"body":$(jq -Rs . "$root/sent")}]]
PULL
: >"$root/calls"
open_pr libaom
if grep -q '^pr ready' "$root/calls"; then fail "reviewed notices"; fi
echo true >"$out/draft"
open_pr libaom
has "pr ready 7 --undo" "$root/calls"
echo false >"$out/draft"
echo '[[]]' >"$root/pulls"
notice=third_party/libaom/LICENSE
for bad in control utf8 size executable symlink; do
	case $bad in
	control) printf '\001' >>"$notice" ;;
	utf8) printf '\377' >>"$notice" ;;
	size) printf '%65537s' '' >"$notice" ;;
	executable) chmod +x "$notice" ;;
	symlink) rm "$notice"; ln -s PATENTS "$notice" ;;
	esac
	bad_diff libaom 'invalid notice'
	git restore "$notice"
done
sed -i.bak '/^version = /s/^version = "[0-9.]*+/version = "1.2.3+/' "$sys/Cargo.toml"
bad_diff libaom "unexpected content"
git restore "$sys/Cargo.toml"

prepared x264
old_archive="$x/x264-$x264.tar.gz"
git restore --source=HEAD --staged --worktree "$old_archive"
bad_diff x264 "invalid archive change"
git rm -q "$old_archive"
chmod +x "$x/x264-$new.tar.gz"
bad_diff x264 "invalid archive change"
git restore "$x/x264-$new.tar.gz"
for file in "$x"/{SHA256SUMS,SHA512SUMS,vcpkg-port/portfile.cmake}; do
	python3 - "$file" <<'PYTHON'
from pathlib import Path
import re
import sys

path = Path(sys.argv[1])
path.write_text(re.sub("[0-9a-f]{64,128}", lambda m: "0" * len(m[0]), path.read_text(), count=1))
PYTHON
	bad_diff x264 "unexpected content in $file"
	git restore "$file"
done
other="$x/x264-$(printf '%040d' 42).tar.gz"
cp "$x/x264-$new.tar.gz" "$other"
git add -f "$other"
bad_diff x264 "unexpected path"
git restore --staged "$other"
git diff --cached --binary --no-renames HEAD >"$diff"
echo "ok   reconstructed files and body"

prepared libaom
has "Subproject commit $(git -C "$root/aom" rev-parse HEAD)" "$diff"
has '+version = "' "$diff"
has '+libaom.98.1.0' "$diff"
has 'aom/new.h' "$out/body"
if grep -Fq 'internal/nested.h' "$out/body"; then fail "nested header listed"; fi
has '+new aom/LICENSE' "$diff"
for notice in third_party/libaom/*; do
	has "Updated $notice" "$out/body"
	has "+$(cat "$notice")" "$diff"
done
checkout shifted
cp third_party/libaom/{LICENSE,PATENTS} "$root/aom/"
for lib in fastfeat x86inc; do
	cp "third_party/libaom/LICENSE-$lib" "$root/aom/third_party/$lib/LICENSE"
done
echo extra >"$root/aom/aom/new.h"
echo old >>"$root/aom/aom/new.h"
git -C "$root/aom" commit -qam shifted
git -C "$root/aom" tag v98.1.1
"$here/source-update.sh" libaom
grep -qx true "$out/draft"
has test.patch "$out/body"
if grep -q 'third_party/libaom/' "$diff"; then fail "shifted patch changed notices"; fi
: >"$root/calls"
open_pr libaom
has --draft "$root/calls"
has test.patch "$root/sent"
[ "$(git -C "$root/origin" rev-parse "update/libaom:$sys/aom")" = "$(git -C "$root/aom" rev-parse HEAD)" ]
echo "ok   prerelease ignored and shifted hunk rejected"
checkout missing-notice
git -C "$root/aom" rm -q third_party/x86inc/LICENSE
git -C "$root/aom" commit -qm missing
git -C "$root/aom" tag v98.1.2
if "$here/source-update.sh" libaom >log 2>&1; then fail "missing notice"; fi
grep -qx failed "$out/status" || fail "missing notice status"
has "missing upstream notice third_party/x86inc/LICENSE" log

checkout binutils-sources
touch "$root/other-binutils"
if "$here/source-update.sh" tools >log 2>&1; then fail "differing binutils"; fi
has "binutils: the two sources differ" log
rm "$root/other-binutils"

checkout header-url
touch "$root/header"
if PATH="$root/guard:$PATH" "$here/source-update.sh" libaom >log 2>&1; then fail "header URL"; fi
has "expected aom/" log
rm "$root/header"

for bad in symlink executable parent header; do
	checkout "notice-$bad"
	(
		cd "$root/aom"
		git checkout -q v98.1.0
		case $bad in
		symlink) rm third_party/x86inc/LICENSE; ln -s ../fastfeat/LICENSE third_party/x86inc/LICENSE ;;
		executable) chmod +x LICENSE ;;
		parent) git rm -qr third_party/x86inc; ln -s fastfeat third_party/x86inc ;;
		header) touch aom/bad-name.h ;;
		esac
		git add -A
		git commit -qm "$bad"
		git tag -f v98.1.3
	)
	if "$here/source-update.sh" libaom >log 2>&1; then fail "libaom $bad"; fi
	case $bad in
	parent) has "missing upstream notice third_party/x86inc/LICENSE" log ;;
	header) has "expected aom/" log ;;
	*) has "expected 100644 blob" log ;;
	esac
done

git -C "$root/aom" checkout -q v98.1.0
git -C "$root/aom" tag v98.2.0
git -C "$root/aom" commit -q --allow-empty -m pin
pin=$(git -C "$root/aom" rev-parse HEAD)
description=98.2.0-1-g${pin:0:10}
pin_libaom() {
	checkout "$1"
	local version
	version=$(sed -n 's/^version = ".*+libaom\.\([0-9.]*\)"$/\1/p' "$sys/Cargo.toml")
	sed -i.bak "s/+libaom.$version/+libaom.$description/" "$sys/Cargo.toml" Cargo.lock
	sed -i.bak "s/$aom/$pin/g; s/v$version/v$description/g; s/\"v$description\"/\"v98.2.0\"/" \
		"$sys/build.rs" "$sys/src/lib.rs"
	sed -i.bak "s/$aom/$pin/g; s/libaom v$version/upstream libaom main (unreleased, after v98.2.0)/; /$pin/s/$/ starfold will move to the next release tag./" \
		docs/content/docs/install/server.mdx THIRD_PARTY.md
	git update-index --cacheinfo "160000,$pin,$sys/aom"
	git commit -qam pin
}
pin_libaom pinned
"$here/source-update.sh" libaom
grep -qx up-to-date "$out/status"
git diff --exit-code HEAD
pin_libaom moved
git update-index --cacheinfo "160000,$aom,$sys/aom"
git commit -qm moved
if "$here/source-update.sh" libaom >log 2>&1; then fail "moved pin"; fi
has "libaom pin moved" log
for hash in "${pin:0:9}" "${pin}0"; do
	description=98.2.0-1-g$hash pin_libaom "pin-${#hash}"
	if "$here/source-update.sh" libaom >log 2>&1; then fail "pin length ${#hash}"; fi
	has "expected one match" log
done

for release in 98.2.1 98.2.2 98.2.3; do
	git -C "$root/origin" update-ref -d refs/heads/update/libaom
	rm -f "$root/sent"
	pin_libaom "pin-$release"
	if [ "$release" = 98.2.3 ]; then git -C "$root/aom" checkout -q v98.2.0; fi
	if [ "$release" != 98.2.1 ]; then git -C "$root/aom" commit -q --allow-empty -m release; fi
	git -C "$root/aom" tag "v$release"
	"$here/source-update.sh" libaom
	grep -qx updated "$out/status"
	has "libaom $description to $release" "$out/body"
	has "/+log/$pin..$(git -C "$root/aom" rev-parse HEAD)" "$out/body"
	for file in "$sys/Cargo.toml" Cargo.lock; do has "+libaom.$release\"" "$file"; done
	if [ "$release" = 98.2.1 ]; then
		if grep -Fq 'Subproject commit' "$diff"; then fail "tag on pin changed gitlink"; fi
		has 'assert_eq!(version, "v98.2.0")' "$sys/src/lib.rs"
		open_pr libaom "$PWD"
		has "libaom $description to $release" "$root/sent"
	else
		has "assert_eq!(version, \"v$release\")" "$sys/src/lib.rs"
	fi
	for file in docs/content/docs/install/server.mdx THIRD_PARTY.md; do has "libaom v$release at commit" "$file"; done
	note="does not contain the pinned commit"
	if [ "$release" = 98.2.3 ]; then
		has "$note" "$out/body"
		open_pr libaom "$PWD"
		has "$note" "$root/sent"
	elif grep -Fq "$note" "$out/body"; then
		fail "release contains pin"
	fi
done
echo "ok   libaom commit pin and release ancestry"

checkout unsafe-archive
touch "$root/archive-error"
if PATH="$root/guard:$PATH" "$here/source-update.sh" x264 >log 2>&1; then fail "git archive exit"; fi
has "git archive failed" log
rm "$root/archive-error"
python3 -B - "$here/sources" "$root" "$new" <<'PY'
import gzip
import io
from pathlib import Path
import sys
import tarfile

sys.path.insert(0, sys.argv[1])
from archive import check_archive, x264_abi
from edits import feed_line

for value in (None, "1..0", "1:2:3", "r1a", "1.WwW", "1" * 65):
    assert feed_line("vcpkg", value) == "vcpkg unavailable"
assert feed_line("vcpkg", "1" * 64) == "vcpkg ships " + "1" * 64

root = Path(sys.argv[2])
sha = sys.argv[3]
prefix = f"x264-{sha}/"
data = gzip.decompress((root / "source.tar.gz").read_bytes())
tar = tarfile.open(fileobj=io.BytesIO(data))
bad = root / "bad.tar.gz"


def reject(reason, func, *args):
    try:
        func(*args)
    except SystemExit as exc:
        assert reason in str(exc), exc
    else:
        sys.exit(f"expected {reason}")


def differs(raw):
    bad.write_bytes(gzip.compress(raw, 1))
    reject("differs from git", check_archive, bad, root / "x264", sha)


assert tar.extractfile(prefix + "substitute").read().strip() == sha.encode()
for name in ("configure", "substitute"):
    pos = tar.getmember(prefix + name).offset_data
    differs(data[:pos] + b"!" + data[pos + 1:])
differs(data + b"extra")
differs(data[:-1])
bad.write_bytes(gzip.compress(b"!" * 131072) + b"broken")
reject("differs from git", check_archive, bad, root / "x264", sha)
longname = tarfile.TarInfo(prefix + "a" * 110).tobuf(tarfile.GNU_FORMAT)[:-512]
member = tarfile.TarInfo(prefix + "short")
member.pax_headers = {"path": prefix + "other"}
pos = tar.getmember(prefix + "configure").offset
conflict = data[:pos] + longname + member.tobuf() + data[pos:]
differs(conflict)
reject("unsafe", x264_abi, io.BytesIO(gzip.compress(conflict)), sha)


def check(member, reason="unsafe", base=data[:pos]):
    raw = base + member.tobuf(tarfile.GNU_FORMAT if member.size < 0 else tarfile.PAX_FORMAT)
    reject(reason, x264_abi, io.BytesIO(gzip.compress(raw)), sha)


check(tarfile.TarInfo(prefix[:-1]), base=b"")
for name in ("other/file", prefix + "../bad", prefix + ".GiT/config", prefix + "Makefile"):
    check(tarfile.TarInfo(name))
for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.CHRTYPE):
    member = tarfile.TarInfo(prefix + "bad")
    member.type = kind
    check(member)
for key in ("linkpath", "GNU.sparse.name"):
    member = tarfile.TarInfo(prefix + "bad")
    member.pax_headers = {key: prefix + "test"}
    check(member)
member = tarfile.TarInfo(prefix + "big")
member.size = 64_000_000
check(member)
member.size = -512
member.type = tarfile.DIRTYPE
check(member)
member = tarfile.TarInfo(prefix + "x264.h")
member.size = 1_000_001
check(member, "oversized")
start = tar.getmember(prefix.rstrip("/")).offset
reject("missing", x264_abi, io.BytesIO(gzip.compress(data[start + 512:])), sha)
reject("missing", x264_abi, io.BytesIO(gzip.compress(data[:pos])), sha)
PY
touch "$root/spoof"
PATH="$root/guard:$PATH" "$here/source-update.sh" x264
has "Failed at patches/0001-" "$out/body"
if grep -q '://bad' "$out/body"; then fail "spoofed patch"; fi
rm "$root/spoof"
echo "ok   notices, headers, archive and patch names"


prepared x264
has "x264-$new.tar.gz" "$diff"
has '+X264_REV=r2' "$diff"
has "Debian unstable unavailable" "$out/body"
has "Homebrew ships 123:r1.0+build-rc" "$out/body"
grep -Fxq "$new:x264.h" "$root/git-header"
has "vcpkg unavailable" "$out/body"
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
	open_pr x264 "$PWD"
done

checkout symlink
ln -s configure "$root/x264/link"
git -C "$root/x264" add link
git -C "$root/x264" commit -qm symlink
ref=$(git -C "$root/x264" rev-parse HEAD)
git -C "$root/x264" -c tar.umask=0002 archive --format=tar.gz --prefix="x264-$ref/" HEAD >"$root/source.tar.gz"
if "$here/source-update.sh" x264 >log 2>&1; then fail "x264 symlink"; fi
has "unsupported x264 git entry" log

prepared vcpkg
has CVE-2030-4567 "$out/body"
has "+VCPKG_COMMIT=$(git -C "$root/ports" rev-parse HEAD)" "$diff"
has '+opus-98.0.0-vcpkg.tar.gz' "$diff"
has "+libyuv-$(printf '%040d' 2)" "$diff"
open_pr vcpkg
prepared rust
grep -qx 'chore: Rust toolchain' "$out/title" || fail "rust title"
[ "$(grep -c '^+[A-Z]' "$diff")" = 1 ] || fail "rust changes more than its pin"
has '+RUST_TOOLCHAIN=98.0.0' "$diff"
has 'https://github.com/rust-lang/rust/releases/tag/98.0.0' "$out/body"
sed -i.bak 's/^NODE_VERSION=.*/NODE_VERSION=24.99.0/' "$pins"
bad_diff rust "unexpected content in $pins"
git restore "$pins"
: >"$root/calls"
open_pr rust
has 'pr create' "$root/calls"
has '<!-- source-update rust RUST_TOOLCHAIN=98.0.0 -->' "$root/sent"
git -C "$root/origin" rev-parse -q --verify update/rust >/dev/null || fail "no update/rust branch"
cat >"$root/pulls" <<PULL
[[{"head":{"repo":{"full_name":"example/project"},"sha":"$(printf '%040d' 9)"},"state":"closed","merged_at":null,
"title":"chore: Rust toolchain","body":"<!-- source-update rust RUST_TOOLCHAIN=97.0.0 -->"}]]
PULL
: >"$root/calls"
open_pr rust
has 'pr create' "$root/calls"
echo '[[]]' >"$root/pulls"
grep -q 'options: .*rust' "$workflow" || fail "rust option"
[ "$(grep -c 'source: .*"rust"' "$workflow")" = 2 ] || fail "rust matrices"
prepared tools
has CVE-2030-5678 "$out/body"
if grep -Eq '^[-+]RUST_TOOLCHAIN=' "$diff"; then fail "tools changed the Rust pin"; fi
sed -i.bak 's/^RUST_TOOLCHAIN=.*/RUST_TOOLCHAIN=98.0.0/' "$pins"
bad_diff tools "unexpected content in $pins"
git restore "$pins"
sed -i.bak "s/^BINUTILS_SHA256=.*/$(grep '^BINUTILS_SHA256=' "$root/seed/$pins")/" "$pins"
bad_diff tools "inconsistent binutils pins"
git restore "$pins"
for pin in UV_VERSION=98.1.0 BUN_VERSION=98.2.0 NODE_VERSION=24.99.0 \
	CARGO_ABOUT=98.3.0 NPM_VERSION=11.99.0 TWINE_VERSION=98.4.0 AUDITWHEEL_VERSION=98.5.0 BINUTILS_VERSION=98.10 \
	"BINUTILS_SHA256=$(echo binutils | sha256sum | cut -d' ' -f1)"; do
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
sed -i.bak 's/98\.1\.0/98.1.1/g' "$out/body"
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
	before=$(awk -v url="https://github.com/$repo.git" '$2 == url { print $4 }' "$root/seed/$libs")
	after=$(git -C "$root/${repo##*/}" rev-parse HEAD)
	has "fetch https://github.com/$repo.git v98.10.0 $after" "$diff"
	has "https://github.com/$repo/compare/$before...$after" "$out/body"
done
open_pr bench
for edit in 's/v98.10.0/v98.10.0-rc1/' 's/v98.10.0 /v98.10.0 f/' 's/v98.10.0 ./v98.10.0 z/' \
	's/webmproject/other/' 's/libx265-dev/other/'; do
	sed -i.bak "$edit" "$libs"
	git diff HEAD -- "$libs" >"$diff"
	mv "$libs.bak" "$libs"
	if open_pr bench >log 2>&1; then fail "accepted $edit"; fi
	grep -Eq "expected one match|unexpected content" log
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
dav1d=$(git -C "$root/dav1d" rev-parse HEAD)
previous=$(sed -n 's/^DAV1D_COMMIT=//p' "$root/seed/$build")
has "+DAV1D_COMMIT=$dav1d" "$diff"
has "https://github.com/videolan/dav1d/compare/$previous...$dav1d" "$out/body"
has "+DAV1D_SHA256=$(sha videolan/dav1d/archive/$dav1d.tar.gz)" "$diff"
has "+WASI_SDK_SHA256=$(sha WebAssembly/wasi-sdk/releases/download/wasi-sdk-99/wasi-sdk-99.0-x86_64-linux.tar.gz)" "$diff"
[ "$(git diff --cached --name-only)" = "$build" ] || fail "dav1d files"
has "dav1d.wasm and COPYING-dav1d" "$out/body"
has "dav1d-build" "$out/body"
echo false >"$out/draft"
: >"$root/calls"
open_pr dav1d
has --draft "$root/calls"
checkout changed-download
sed -i.bak 's/^DAV1D=.*/DAV1D=98.2.0/' "$build"
git commit -qam "same version"
if "$here/source-update.sh" dav1d >log 2>&1; then fail "changed download"; fi
grep -qx failed "$out/status" || fail "changed download status"
has 'dav1d checksum changed without a new version' log
sed -i.bak "s/^DAV1D_SHA256=.*/DAV1D_SHA256=$(sha videolan/dav1d/archive/$previous.tar.gz)/" "$build"
git commit -qam "sdk only"
"$here/source-update.sh" dav1d
if grep -q '^+DAV1D' "$diff"; then fail "sdk changed dav1d"; fi
prepared dav1d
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
dav1d_pr true
if grep -q '^pr ready' "$root/calls"; then fail "draft unchanged"; fi
checkout dav1d-next
git -C "$root/dav1d" tag 98.2.1
"$here/source-update.sh" dav1d
echo false >"$out/draft"
dav1d_pr false
has "pr ready 8 --undo" "$root/calls"
[ "$(cat "$root/before-draft")" = "$head" ] || fail "pushed before draft"
[ "$(git -C "$root/origin" rev-parse update/dav1d)" != "$head" ] || fail "no push after draft"
git clone -q -b update/dav1d "$root/origin" "$root/maintainer"
(
	cd "$root/maintainer"
	printf '\0wasm-new' >packages/web/dav1d/dav1d.wasm
	echo new >packages/web/dav1d/COPYING-dav1d
	git commit -qam "update outputs"
	git push -q origin HEAD
)
open_pr dav1d >log
has "human commits" log
[ "$(git -C "$root/origin" rev-parse update/dav1d)" = "$(git -C "$root/maintainer" rev-parse HEAD)" ] || fail wasm
checkout dav1d-merged
git merge -q --squash origin/update/dav1d
git commit -qm "squash dav1d"
head=$(git rev-parse origin/update/dav1d)
cat >"$root/pulls" <<PULL
[[{"head":{"repo":{"full_name":"example/project"},"sha":"$head"},"state":"closed",
"merged_at":"2030-01-01T00:00:00Z","body":$(jq -Rs . "$root/sent")}]]
PULL
git -C "$root/dav1d" commit -q --allow-empty -m next
git -C "$root/dav1d" tag 98.2.2
"$here/source-update.sh" dav1d
git -C "$root/maintainer" commit -q --allow-empty -m "after merge"
git -C "$root/maintainer" push -q origin HEAD
: >"$root/calls"
open_pr dav1d "$PWD" >log
has "human commits" log
[ "$(git -C "$root/origin" rev-parse update/dav1d)" = "$(git -C "$root/maintainer" rev-parse HEAD)" ] || fail "after merge"
git -C "$root/origin" update-ref refs/heads/update/dav1d "$head"
open_pr dav1d "$PWD"
has 'pr create --base main --head update/dav1d' "$root/calls"
[ "$(git -C "$root/origin" rev-parse update/dav1d^)" = "$(git rev-parse HEAD)" ] || fail "squashed parent"
git -C "$root/origin" show "update/dav1d:$build" | grep -x 'DAV1D=98.2.2'
echo '[[]]' >"$root/pulls"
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
tail -n 2 "$root/sent" >commands
printf '%s\n' 'gh workflow run ci.yml --ref update/opus' 'gh workflow run release.yml --ref update/opus -f dry_run=true' | cmp - commands
has CVE-2030-1234 "$root/sent"
pull open
: >"$root/calls"
open_pr opus
if grep -q '^pr ' "$root/calls"; then fail "duplicate PR"; fi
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
if grep -q '^pr ' "$root/calls"; then fail duplicate; fi
sed -i.bak 's/CVE-2030-1234/CVE-2030-1234, CVE-2030-5678/' "$out/body"
open_pr opus
has "pr edit 9" "$root/calls"
has "CVE-2030-5678" "$root/sent"
[ "$(git -C "$root/origin" rev-parse update/opus)" = "$head" ] || fail "body alone caused a push"
pull open true
open_pr opus
grep -Fxq 'pr ready 9' "$root/calls" || fail "opus not marked ready"
[ "$(git -C "$root/origin" rev-parse update/opus^)" = "$(cat "$out/base")" ] || fail "stale parent"
echo '[[]]' >"$root/pulls"
advance_main
: >"$root/calls"
open_pr opus
[ "$(git -C "$root/origin" rev-parse update/opus^)" = "$(cat "$out/base")" ] || fail "stale parent without PR"
has 'pr create --base main --head update/opus' "$root/calls"
for author in "$GIT_AUTHOR_EMAIL" '41898282+github-actions[bot]@users.noreply.github.com'; do
	human=$(GIT_AUTHOR_EMAIL=$author git commit-tree "HEAD^{tree}" -p HEAD -m human)
	git push -q -f origin "$human:refs/heads/update/opus"
	open_pr opus >log
	has 'human commits' log
	[ "$(git -C "$root/origin" rev-parse update/opus)" = "$human" ] || fail human
done
[ "$(git -C "$root/origin" rev-parse main)" = "$(git -C "$root/seed" rev-parse HEAD)" ] || fail main
echo "all passed"
