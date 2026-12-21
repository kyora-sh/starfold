#!/usr/bin/env bash
set -euo pipefail

unset GITHUB_TOKEN
declare +x token=
if [[ ! -t 0 ]]; then IFS= read -r token || :; fi
exec </dev/null
case ${1:-} in
libaom | x264 | vcpkg | opus | dav1d | bench | tools | rust) ;;
*) echo "usage: source-update.sh libaom|x264|vcpkg|opus|dav1d|bench|tools|rust" >&2; exit 2 ;;
esac
work=$(mktemp -d "${TMPDIR:-/tmp}/source-update.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
out=${RUNNER_TEMP:?}/update
if [[ -L $out || ! -f $out/status || -L $out/status || $(cat "$out/status") != failed ]] ||
	[ -n "$(find "$out" -mindepth 1 ! -name status -print -quit)" ]; then
	echo "expected only a failed status in $out" >&2
	exit 1
fi
git diff --quiet HEAD
git rev-parse HEAD >"$work/base"
python3 -B "$(dirname "$0")/sources/$1.py" "$work" <<<"$token"
unset token
status=up-to-date
if [ -f "$work/title" ]; then
	git diff --cached --binary --no-renames HEAD >"$work/update.diff"
	test -s "$work/update.diff"
	status=updated
	cp "$work"/{update.diff,title,body,draft,base} "$out/"
	cat "$out/title" "$out/body"
fi
echo "status=$status"
echo "$status" >"$work/status"
mv "$work/status" "$out/status"
