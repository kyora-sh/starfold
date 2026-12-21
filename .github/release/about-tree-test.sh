#!/usr/bin/env bash
set -euo pipefail
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cat >"$work/cargo" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$calls"
printf 'example v1.0.0\t%s\n' "$licence"
case " $* " in
*' --color never '*) printf 'example v1.0.0\t%s (*)\n' "$licence" ;;
*) printf 'example v1.0.0\t%s\033[2m (*)\033[0m\n' "$licence" ;;
esac
EOF
chmod +x "$work/cargo"
export PATH="$work:$PATH" calls="$work/calls"
run() { licence=$1 python3 -I "$(dirname "$0")/about-tree.py" >"$work/log" 2>&1; }
run 'MIT OR (Apache-2.0 WITH LLVM-exception AND ISC)'
for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin x86_64-pc-windows-gnu; do
	printf 'tree --color never --locked --features x264 --target %s --edges normal --prefix none --format {p}\t{l}\n' "$target"
done | diff -u - "$calls"
echo "ok   checked normal x264 dependencies on all four targets"
for expression in 'MIT AND LicenseRef-Unknown' '' 'Apache-2.0 WITH Unknown-exception'; do
	if run "$expression"; then
		echo "FAIL accepted '$expression'"
		exit 1
	fi
	grep -Fqx "::error::x86_64-unknown-linux-gnu: example v1.0.0 has an unapproved licence: $expression" "$work/log"
	echo "ok   rejected '$expression'"
done
