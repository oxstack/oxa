#!/usr/bin/env bash
# Check a staged or installed Oxa binary without a model or engine.
# Usage: smoke.sh [OXA_BINARY]
set -euo pipefail
binary=${1:-/usr/bin/oxa}
expected=${SMOKE_VERSION:-0.2.1}
sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
run() { env -i PATH=/usr/bin:/bin HOME="$sandbox" LC_ALL=C "$binary" "$@"; }

magic=$(od -An -tx1 -N4 "$binary" | tr -d ' \n')
[ "$magic" = 7f454c46 ] || { echo "expected a native Linux executable: $binary" >&2; exit 1; }
version=$(run --version)
case $version in *"$expected"*) ;; *) echo "unexpected Oxa version: $version" >&2; exit 1;; esac
run --help > /dev/null
[ -z "$(ls -A "$sandbox")" ] || { echo "Oxa wrote unexpected user state" >&2; exit 1; }
echo "$version"
