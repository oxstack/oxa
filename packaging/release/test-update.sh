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
printf '{"version":"99999.0.0-dev.42+abc1234","sha256":"%s"}\n' "${digest%% *}" > "$root/dev"
cat > "$root/bin/curl" <<'SH'
#!/bin/sh
for url; do :; done
case "$url" in
  "https://github.com/oxstack/oxa/releases/latest/download/oxa-$UPDATE_PLATFORM.json")
    cat "$UPDATE_FIXTURE/manifest" ;;
  "https://github.com/oxstack/oxa/releases/download/v99999.0.0/oxa-$UPDATE_PLATFORM")
    cat "$UPDATE_FIXTURE/executable" ;;
  "https://github.com/oxstack/oxa/releases/download/dev/oxa-$UPDATE_PLATFORM.json")
    cat "$UPDATE_FIXTURE/dev" ;;
  "https://github.com/oxstack/oxa/releases/download/dev/oxa-$UPDATE_PLATFORM")
    cat "$UPDATE_FIXTURE/executable" ;;
  *) exit 1 ;;
esac
SH
chmod +x "$root/bin/curl"
run() {
  HOME="$root/home" OXA_AGENT_DIR="$root/home/agent" UPDATE_FIXTURE="$root" \
    UPDATE_PLATFORM="$platform" PATH="$root/bin:/usr/bin:/bin" "$root/oxa" "$@"
}
case "$(run --version)" in
  *-dev.*) expected=99999.0.0-dev.42+abc1234 ;;
  *) expected=99999.0.0 ;;
esac
run update --check | grep -F "$expected is available"
run update | grep -F "to $expected"
if run update --check --channel invalid > "$root/invalid.log" 2>&1; then
  echo "invalid channel accepted" >&2
  exit 1
fi
grep -F -- '--channel stable|dev' "$root/invalid.log"
run update --check --channel dev | grep -F '99999.0.0-dev.42+abc1234 is available'
run update --channel stable --self | grep -F 'to 99999.0.0'
run update --self --channel dev | grep -F 'to 99999.0.0-dev.42+abc1234'
cmp "$root/oxa" "$root/executable"
test "$(run --version)" = "$("$binary" --version)"
if OXA_OFFLINE=1 run update > "$root/offline.log" 2>&1; then
  echo "update unexpectedly succeeded offline" >&2
  exit 1
fi
grep -F "offline mode is on" "$root/offline.log"
