#!/usr/bin/env bash
# check-notices.sh: fails unless notices.list names every file THIRD_PARTY.md links.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
bad=0
links=$(grep -o -E '\]\([^)#]+\)' "$root/THIRD_PARTY.md" | sed 's/^](//; s/)$//' | grep -v -E '^[a-z]+:')
for link in $links; do
	awk -v l="$link" '$1 == l { f = 1 } END { exit !f }' "$here/notices.list" || {
		echo "::error::THIRD_PARTY.md links $link, which notices.list doesn't name"
		bad=1
	}
done
exit $bad
