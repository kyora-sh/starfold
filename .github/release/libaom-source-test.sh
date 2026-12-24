#!/usr/bin/env bash
# Runs libaom-source.sh on a small repository with stand-ins for upstream and the mirror, no
# network: which source it takes, and that a cache or mirror without the pinned commit, or with
# other bytes, is never checked out.
# shellcheck disable=SC2016
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(mktemp -d "${TMPDIR:-/tmp}/libaom-test.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
export root PATH="$root/bin:$PATH"
export GIT_CONFIG_GLOBAL=$root/config GIT_CONFIG_NOSYSTEM=1 GIT_ALLOW_PROTOCOL=file
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
path=crates/starfold-aom-sys/aom
pack=$root/cache/libaom.pack
upstream=$(git config -f "$here/../../.gitmodules" "submodule.$path.url")
mirror=$(sed -n 's/^mirror=//p' "$here/libaom-source.sh")
git config --global init.defaultBranch main
git config --global "url.$root/upstream.insteadOf" "$upstream"
git config --global "url.$root/mirror.insteadOf" "$mirror"

# Between rounds, upstream comes back if the case asked for it.
mkdir "$root/bin"
cat >"$root/bin/sleep" <<'SLEEP'
#!/bin/sh
echo "$1" >>"$root/slept"
if [ "$1" != 0 ] && [ -d "$root/back" ]; then mv "$root/back" "$root/upstream"; fi
SLEEP
chmod +x "$root/bin/sleep"

git init -q "$root/aom"
for i in 1 2 3; do
	seq "$i" 400 >"$root/aom/file$i"
	git -C "$root/aom" add .
	git -C "$root/aom" commit -qm "$i"
done
commit=$(git -C "$root/aom" rev-parse HEAD~1)
other=$(git -C "$root/aom" rev-parse HEAD)

failures=0
check() {
	if eval "$2"; then echo "ok   $1"; else
		echo "FAIL $1"
		sed 's/^/     /' "$root/out"
		failures=$((failures + 1))
	fi
}
# setup <sources...>: a fresh checkout and cache, with those of upstream and mirror reachable.
setup() {
	rm -rf "$root/repo" "$root/cache" "$root/upstream" "$root/mirror" "$root/back" "$root/slept"
	mkdir "$root/cache"
	git init -q "$root/repo"
	cp "$here/../../.gitmodules" "$root/repo"
	git -C "$root/repo" add .
	pin "$commit"
	for source in "$@"; do cp -R "$root/aom" "$root/$source"; done
}
packed() { git -C "$root/aom" pack-objects -q --stdout >"$pack"; }
run() { (cd "$root/repo" && "$here/libaom-source.sh" "$@") >"$root/out" 2>&1; }
from() { grep -qxF "libaom $commit: from $1" "$root/out"; }
pinned() {
	[ "$(git -C "$root/repo" submodule status | cut -c 1-41)" = " $commit" ] &&
		[ -z "$(git -C "$root/repo" status --porcelain)" ] &&
		[ -f "$root/repo/$path/.git" ] &&
		[ "$(git -C "$root/repo/$path" write-tree)" = "$(git -C "$root/aom" rev-parse "$commit^{tree}")" ] &&
		git -C "$root/repo/$path" fsck --full >/dev/null 2>&1
}
refused() { [ ! -e "$root/repo/$path/file1" ]; }
pin() {
	git -C "$root/repo" update-index --add --cacheinfo "160000,$1,$path"
	git -C "$root/repo" commit -qm pin
}

setup upstream mirror
check "upstream is asked first" 'run "$pack" && from "$upstream" && pinned'
rm -rf "$root/repo" "$root/upstream" "$root/mirror"
mv "$root/cache" "$root/kept"
setup
rmdir "$root/cache"
mv "$root/kept" "$root/cache"
check "the pack it wrote is enough without any network" 'run "$pack" && from "$pack" && pinned'
check "a second run in the same checkout works" 'run "$pack" && pinned'
rm -rf "${root:?}/repo/$path"
check "a reused checkout without the submodule's directory" 'run "$pack" && pinned'

setup upstream
pin "$other"
run "$pack"
pin "$commit"
rm -rf "${root:?}/repo/$path"
git -C "$root/aom" rev-list --objects --no-walk "$commit" | packed
check "the same after the pin moved, from the pack" 'run "$pack" && from "$pack" && pinned'
pin "$other"
run "$pack"
pin "$commit"
rm -rf "${root:?}/repo/$path"
check "the same after the pin moved, from upstream" 'run && from "$upstream" && pinned'

setup mirror
check "upstream unreachable: the mirror, at once" 'run "$pack" && from "$mirror" && pinned && [ "$(cat "$root/slept")" = 0 ]'
setup mirror
check "without a pack to keep, none is written" 'run && from "$mirror" && pinned && [ ! -e "$pack" ]'
setup back
check "both unreachable, then upstream is back" 'run "$pack" && from "$upstream" && pinned'

setup
check "no source at all fails" '! run "$pack" && refused && grep -q "^::error::no source" "$root/out"'

# behind <sources...>: like setup, with a mirror that doesn't have the pinned commit yet.
behind() {
	setup "$@"
	git init -q "$root/mirror"
	seq 9 >"$root/mirror/file1"
	git -C "$root/mirror" add .
	git -C "$root/mirror" commit -qm old
}
behind upstream
check "a mirror behind the pin: upstream alone is enough" 'run "$pack" && from "$upstream" && pinned'
behind back
check "a mirror behind the pin while upstream is away for a round" 'run "$pack" && from "$upstream" && pinned'
behind
check "a mirror behind the pin and no upstream fails" '! run "$pack" && refused'

setup upstream
git -C "$root/aom" rev-list --objects --no-walk "$other" | packed
check "a pack of another commit isn't taken" 'run "$pack" && from "$upstream" && pinned'
setup
git -C "$root/aom" rev-list --objects --no-walk "$commit" | grep -v ' file2$' | packed
check "a pack that lacks a file isn't taken" '! run "$pack" && refused'
setup
git -C "$root/aom" rev-list --objects --no-walk "$commit" | packed
size=$(wc -c <"$pack")
printf 'x' | dd of="$pack" bs=1 seek=$((size / 2)) conv=notrunc 2>/dev/null
check "a pack with a changed byte isn't taken" '! run "$pack" && refused'

[ "$failures" = 0 ] || {
	echo "$failures failed"
	exit 1
}
echo "all passed"
