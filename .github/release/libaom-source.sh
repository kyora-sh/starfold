#!/usr/bin/env bash
# libaom-source.sh [pack]: checks out the libaom submodule of the repository in the current
# directory at the commit it pins: from the file `pack`, which an earlier run wrote, if that holds
# it, else from upstream or a public mirror, in three rounds; a fetch then writes `pack`. None of
# them has to be trusted: git names every object by the hash of the bytes it received, so a source
# can lack the pinned commit or a file of it, which fails here, but can't pass off another one.
set -euo pipefail
pack=${1:-}
path=crates/starfold-aom-sys/aom
commit=$(git rev-parse "HEAD:$path")
url=$(git config -f .gitmodules "submodule.$path.url")
mirror=https://github.com/m-ab-s/aom

aom() { git -C "$path" "$@"; }

# index-pack hashes the objects, rev-list needs all the commit names; `shallow` then records that
# its parents are left out, as a fetch with --depth 1 does.
from_pack() {
	aom index-pack --stdin <"$pack" >/dev/null &&
		aom rev-list --objects --no-walk --quiet "$commit" &&
		echo "$commit" >>"$(aom rev-parse --absolute-git-dir)/shallow"
}

fetch() {
	local wait remote
	for wait in 0 15 45; do
		sleep "$wait"
		for remote in "$url" "$mirror"; do
			if aom -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=30 fetch -q --no-tags --depth 1 "$remote" "$commit"; then
				echo "libaom $commit: from $remote"
				return
			fi
			echo "::warning::couldn't fetch libaom $commit from $remote"
		done
	done
	echo "::error::no source had libaom $commit"
	return 1
}

git submodule --quiet init -- "$path"
# A reused checkout can have the submodule's repository but not its directory: git connects the
# two again, and fails after that if the pin has moved.
if [ ! -e "$path/.git" ] && [ -d "$(git rev-parse --git-path "modules/$path")" ]; then
	git submodule --quiet update --no-fetch -- "$path" 2>/dev/null || true
fi
[ -e "$path/.git" ] || git init -q "$path"
if [ -f "$pack" ] && from_pack; then
	echo "libaom $commit: from $pack"
else
	fetch
	if [ -n "$pack" ]; then
		mkdir -p "$(dirname "$pack")"
		aom rev-list --objects --no-walk "$commit" | aom pack-objects -q --stdout >"$pack"
	fi
fi
aom checkout -q --force --detach "$commit"
git submodule --quiet absorbgitdirs -- "$path"
