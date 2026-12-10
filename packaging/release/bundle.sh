#!/usr/bin/env bash
# Standalone release archive plus the executable and metadata consumed by oxa update.
set -euo pipefail
version=${1:?release version}
platform=${2:?platform}
binary=${3:?binary}
out=${4:?output directory}
repo=$(cd "$(dirname "$0")/../.." && pwd)
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) native=linux-x86_64 ;;
  Linux-aarch64) native=linux-aarch64 ;;
  Darwin-x86_64) native=macos-x86_64 ;;
  Darwin-arm64) native=macos-aarch64 ;;
  *) exit 1 ;;
esac
test "$platform" = "$native"
test "$("$binary" --version)" = "oxa $version"
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
bash "$repo/packaging/release/stage.sh" "$stage/payload" "$binary"
bash "$repo/packaging/release/no-python.sh" "$stage/payload"
asset="oxa-$platform"
install -m 0755 "$stage/payload/usr/bin/oxa" "$out/$asset"
digest=$(shasum -a 256 "$out/$asset")
printf '{"version":"%s","sha256":"%s"}\n' "$version" "${digest%% *}" > "$out/$asset.json"
archive="$out/oxa-v$version-$platform.tar.gz"
if [[ "$platform" == linux-* ]]; then
  bash "$repo/packaging/release/archive.sh" "$stage/payload" "$archive"
else
  COPYFILE_DISABLE=1 tar -C "$stage/payload" -czf "$archive" usr
fi
mkdir "$stage/unpacked"
tar -xzf "$archive" -C "$stage/unpacked"
test "$("$stage/unpacked/usr/bin/oxa" --version)" = "oxa $version"
cmp "$out/$asset" "$stage/unpacked/usr/bin/oxa"
bash "$repo/packaging/release/test-update.sh" "$stage/unpacked/usr/bin/oxa" "$platform"
