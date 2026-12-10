#!/usr/bin/env bash
# Exercise the installed CLI against a synthetic release response without network access.
set -euo pipefail
binary=${1:?built Oxa executable}
platform=${2:?release platform}
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir "$root/bin" "$root/home"
install -m 0755 "$binary" "$root/oxa"
cp "$binary" "$root/executable"
digest=$(shasum -a 256 "$root/executable")
printf '{"version":"99999.0.0","sha256":"%s"}\n' "${digest%% *}" > "$root/manifest"
cat > "$root/bin/curl" <<'SH'
#!/bin/sh
for url; do :; done
case "$url" in
  "https://github.com/oxstack/oxa/releases/latest/download/oxa-$UPDATE_PLATFORM.json")
    cat "$UPDATE_FIXTURE/manifest" ;;
  "https://github.com/oxstack/oxa/releases/download/v99999.0.0/oxa-$UPDATE_PLATFORM")
    cat "$UPDATE_FIXTURE/executable" ;;
  *) exit 1 ;;
esac
SH
chmod +x "$root/bin/curl"
run() {
  HOME="$root/home" OXA_AGENT_DIR="$root/home/agent" UPDATE_FIXTURE="$root" \
    UPDATE_PLATFORM="$platform" PATH="$root/bin:/usr/bin:/bin" "$root/oxa" "$@"
}
run update --check | grep -F '99999.0.0 is available'
run update | grep -F 'to 99999.0.0'
cmp "$root/oxa" "$root/executable"
test "$(run --version)" = "$("$binary" --version)"
if OXA_OFFLINE=1 run update > "$root/offline.log" 2>&1; then
  echo "update unexpectedly succeeded offline" >&2
  exit 1
fi
grep -F "offline mode is on" "$root/offline.log"
