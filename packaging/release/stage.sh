#!/usr/bin/env bash
# Stage the standalone /usr payload from a built Oxa executable.
# Usage: stage.sh DESTINATION [OXA_BINARY]
set -euo pipefail
[ "$#" -ge 1 ] && [ "$#" -le 2 ] || { echo "usage: stage.sh DESTINATION [OXA_BINARY]" >&2; exit 2; }
root=$(cd "$(dirname "$0")/../.." && pwd)
binary=${2:-"$root/target/release/oxa"}
[ ! -e "$1" ] || { echo "destination must be fresh" >&2; exit 1; }
[ -f "$binary" ] && [ -x "$binary" ] || { echo "missing executable: $binary" >&2; exit 1; }
install -d -m 0755 "$1/usr/bin" "$1/usr/share/licenses/oxa"
install -m 0755 "$binary" "$1/usr/bin/oxa"
for name in LICENSE NOTICE LICENSE-QuickJS.txt LICENSE-TLS.txt LICENSE-syntect.txt; do
  install -m 0644 "$root/$name" "$1/usr/share/licenses/oxa/$name"
done
