#!/usr/bin/env bash
set -euo pipefail

declare +x token=${GITHUB_TOKEN:-}
unset GITHUB_TOKEN
case ${1:-} in
libaom | x264 | vcpkg | opus | dav1d | bench | tools) ;;
*) echo "usage: source-update.sh libaom|x264|vcpkg|opus|dav1d|bench|tools" >&2; exit 2 ;;
esac
work=$(mktemp -d "${TMPDIR:-/tmp}/source-update.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
out=${RUNNER_TEMP:?}/update
[ ! -e "$out" ] || { echo "$out already exists" >&2; exit 1; }
git diff --quiet HEAD
git rev-parse HEAD >"$work/base"
python3 -B "$(dirname "$0")/sources/$1.py" "$work" <<<"$token"
status=up-to-date
if [ -f "$work/title" ]; then
	git diff --cached --binary --no-renames HEAD >"$work/update.diff"
	test -s "$work/update.diff"
	status=updated
	echo "$status" >"$work/status"
	mkdir "$out"
	cp "$work"/{update.diff,title,body,draft,status,base} "$out/"
	cat "$out/title" "$out/body"
fi
echo "status=$status"
if [ -n "${GITHUB_OUTPUT:-}" ]; then echo "status=$status" >>"$GITHUB_OUTPUT"; fi
