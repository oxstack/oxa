# Security policy

Report vulnerabilities privately through [the repository's security advisory form](https://github.com/oxstack/oxa/security/advisories/new).
Include the Oxa version, permission mode, relevant settings, and the steps to
reproduce. Describe credentials and session contents without including their values.

## Trust model

Oxa runs a developer's coding agent on their machine. The model is the user's
advisor and acts within the authority the operator gives it. The local OS
account controls the installation and its files. Same-account processes already
have that account's access. An operator may grant commands host access and
choose a model provider, MCP server, or extension to work with.

Standard is the full-access default for direct sessions. Bash and file tools
use the operator's account permissions. The operator can choose approval,
workspace isolation, read-only work, or offline execution independently where
supported. A child inherits explicit isolation and receives only the authority
granted by its launcher. Unattended entry points default to auto when the
operator has not selected a mode.

Other local accounts, unauthenticated remote callers, and services the
operator has not configured have no access by default. A configured service
receives only what its integration and the operator's choices grant. Project
configuration and tool results do not themselves grant authority to change
user-only settings, open a network listener, or answer an owner approval.

## Report

- Oxa discloses credentials through its own logs, request routing, diagnostic
  surfaces, or integration plumbing outside the destination or process the
  operator chose.
- Oxa sends session content, files or terminal output to a provider, service
  or host the operator did not choose.
- Web, RPC or agent-to-agent entry points expose data or operations beyond a
  caller's grant, confuse session identities, or accept a forged owner reply.
- A project, extension or child session gains authority beyond the operator's
  grant. Examples include overriding user-only settings or bypassing an
  explicitly selected read-only, sandboxed or offline mode.
- An install or release path accepts a substituted artifact, or a build or
  workflow exposes credentials to an untrusted consumer.

## Integration boundaries

- The memory store keeps its directory at `0700` and its files at `0600`.
  The next save tightens an existing directory with broader permissions.
- A protected user key authorizes an actual Go model argument, including one
  passed to a delegated `oxa work` worker or nested child. No project-selected
  or restored model enables it without an explicit `oxa.cloud.opencode.enabled: true`.
- Persisted headless runs with a pursuing goal and persisted work workers can
  consume plain `oxa send` messages with `oxa.inbox.headless` set to `true` by
  default. This user-only setting can opt out. Project settings cannot enable or
  disable it. Non-persisted sessions, ordinary sessions without a pursuing goal,
  and sessions using the managed-steering path do not mount the plain inbox watcher.

## Accepted behavior

Actions within the selected access are ordinary use, including edits,
commands, network use, and publication initiated by the operator or their agent.
Oxa trusts the model within the authority the operator grants. Prompted approval,
offline mode, and isolation are operator choices. Their documented guarantees
still count when enabled.

Before proposing a new block or prompt, name the irreversible harm it prevents
that the operator did not choose. If a product guardrail is warranted, provide an
operator-controlled override. The [user security guide](docs/pages/security.md)
describes current controls, platform limits and defaults.
