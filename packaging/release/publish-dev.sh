#!/usr/bin/env bash
# Called only by the serialized main push job, after checks and all native builds pass.
set -euo pipefail
export GH_REPO="${GITHUB_REPOSITORY:?}"
version=$(bash packaging/release/version.sh)
[[ "$version" == *-dev.* ]]
assets=()
for platform in linux-x86_64 linux-aarch64 macos-x86_64 macos-aarch64; do
  binary="dist/oxa-$platform"
  archive="dist/oxa-$version-$platform.tar.gz"
  test -s "$archive"
  digest=$(sha256sum "$binary")
  jq -e --arg version "${version#v}" --arg digest "${digest%% *}" \
    '.version == $version and .sha256 == $digest' "$binary.json" >/dev/null
  assets+=("$binary" "$binary.json" "$archive")
done

# A rerun of an older workflow must never roll back the channel.
previous=$(git rev-parse --verify -q 'refs/tags/dev^{commit}' || true)
if [[ -n "$previous" ]] && ! git merge-base --is-ancestor "$previous" "$GITHUB_SHA"; then
  echo "Skipping stale dev build $version"
  exit 0
fi
api="repos/$GH_REPO"
old=$(gh api --paginate "$api/releases" --jq '.[] | select(.tag_name == "dev" and .draft == false) | .id')
stage="dev-stage-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
gh release create "$stage" --draft --prerelease --target "$GITHUB_SHA" \
  --title "Oxa $version" --notes "Rolling build from $GITHUB_SHA" "${assets[@]}"

# Never clobber individual live assets. Keep the previous payload until the
# complete new draft is published. The public URL can briefly return 404.
move_tag() {
  gh api --silent -X PATCH "$api/git/refs/tags/dev" -f sha="$1" -F force=true
}
if [[ -n "$previous" ]]; then
  move_tag "$GITHUB_SHA"
fi
if [[ -n "$old" ]]; then
  gh api --silent -X PATCH "$api/releases/$old" -F draft=true -f tag_name="$stage-old" || {
    move_tag "$previous"
    exit 1
  }
fi
if ! gh release edit "$stage" --tag dev --target "$GITHUB_SHA" --draft=false --prerelease --latest=false; then
  if [[ -n "$previous" ]]; then
    move_tag "$previous"
  fi
  if [[ -n "$old" ]]; then
    gh api --silent -X PATCH "$api/releases/$old" -F draft=false -f tag_name=dev -F prerelease=true
  fi
  exit 1
fi
if [[ -n "$old" ]]; then
  gh api --silent -X DELETE "$api/releases/$old"
fi
