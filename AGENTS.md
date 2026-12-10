# Working on Oxa

Use the [documentation index](docs/README.md) to find the guide, implementation
and checks for your change.

## What Oxa is

Oxa is a power tool for developers. The model is the user's advisor and the user
decides. These principles come from [OX's agent guidance](https://github.com/oxstack/ox/blob/b9a6d0e1c79a3d9176e022f83eb5f57a7c79bc0e/AGENTS.md).

- Standard is the powerful default for direct sessions. Give the agent the
  operator's ordinary shell and filesystem access. Let it carry out authorized
  work end to end without routine approval prompts, arbitrary caps, or extra
  turns inserted by the harness.
- Trust the model with the access the user chose. Do not add defenses whose only
  purpose is to second-guess a model acting within that access.
- Make product guardrails user-controlled. Before adding a block, confirmation or
  limit, name the irreversible harm it prevents and ship a user override. Respect
  the boundaries the operator selected and the access a remote caller was granted.
  A worker inherits the permissions and explicit isolation of the session that
  launched it. An unattended entry point without that grant keeps narrower defaults.
- Keep the harness provider-neutral. Put OXE-specific behavior in its adapter and
  enable acceleration through advertised capabilities. Use each provider's supported
  interfaces and respect its technical limits and terms.
- Keep startup and tool execution on the shortest practical path. Keep stable
  prompt prefixes, avoid repeating tool schemas or instructions, and measure
  latency or token use when claiming an improvement.

## Development and review

- Test through the normal CLI, TUI or RPC entry point when changing behavior.
  Use the scripted engine for deterministic checks and the project's real
  provider or platform path when a claim depends on it.
- Keep existing tests meaningful. Diagnose failures and document anything you
  could not exercise. Give a file, line and failing input for review findings.
- Treat unexpected credential disclosure, unconfigured destinations, and access
  beyond a grant as defects. Follow [the security policy](SECURITY.md) for scope.
- Keep the memory store's directory owner-only (`0700`) and its files `0600`.
  Preserve the next-save behavior that tightens existing loose directory permissions.
- Group related changes and check current `main` for overlap before handing off. Merge, release and repository
  settings changes require the maintainer's direction.

## Local checks

```sh
cargo fmt --all -- --check
cargo build --locked -p oxa-cli -p oxa-fake
cargo test --locked --workspace --no-fail-fast
```

[Historical CI definitions](docs/ci-reference) describe the monorepo lanes.
Standalone Oxa does not currently run those definitions on GitHub.
