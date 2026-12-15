# Development and releases

Run the same model-free checks as standalone CI.

```console
$ cargo fmt --all -- --check
$ cargo check --locked --workspace --all-targets --all-features
$ cargo build --locked -p oxa-cli -p oxa-fake --bins
$ OXA_BIN="$PWD/target/debug/oxa" OXA_FAKE_BIN="$PWD/target/debug/oxa-fake" cargo test --locked --workspace --no-fail-fast
```

The Linux test job installs Bubblewrap and strace. Use a temporary directory outside a checkout for the tests. On Linux, set `OXA_REQUIRE_BWRAP=1` to require working user namespaces in the sandbox tests.

## CI and artifacts

[Checks](../.github/workflows/checks.yml) runs formatting, compilation across all features, and the workspace suite on pull requests and `main`. [Standalone release](../.github/workflows/release.yml) builds and verifies native Linux x86-64 and AArch64 and macOS Apple Silicon and Intel artifacts. Its pull request and branch jobs upload artifacts to Actions.

Each platform provides a tarball with `usr/bin/oxa` and its licence files, an executable named `oxa-PLATFORM`, and a matching `oxa-PLATFORM.json` update manifest. The manifest records the build version and SHA-256 of that executable. The workflow compares the unpacked executable with the update asset.

Ox builds the private `oxa-host` binary from a pinned Oxa revision in its own
package pipeline. The standalone `oxa` release includes the terminal UI, direct
provider connections and account configuration. The Ox worker shares Oxa's
agent loop and native provider codecs, while the supervising Ox process owns
settings, credentials and HTTPS. Both builds can reuse prompt caches on native
Anthropic Messages and OpenAI Responses routes.

## Publishing

Set the workspace version in `Cargo.toml`, update `Cargo.lock`, and merge the release commit to `main`. When ready to publish, tag that commit `vMAJOR.MINOR.PATCH` and push the tag. The workflow requires the tag to match the workspace version and be on `main`. It publishes the GitHub Release after the workspace checks and all native package jobs succeed.

Pushes to `main` run the same checks and package jobs. The workflow stages all four platforms in a draft and publishes them together as the rolling `dev` prerelease. Each binary and manifest uses `MAJOR.MINOR.PATCH-dev.RUN+SHA` with the release workflow run number and short commit SHA. When replacing a previous release, the workflow keeps its assets for rollback until publication succeeds. The dev download URL may briefly return 404 during the switch.

Both channels supply [`oxa update`](pages/install.md#updating-and-removing-oxa).
