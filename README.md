# oxa

`oxa` is a standalone terminal coding agent for cloud and local models. It connects to OpenAI, Anthropic, OpenRouter, OpenCode Go, a ChatGPT plan, and compatible Chat Completions servers. It can also manage a separate OXE installation for local GGUF models. It reads and edits projects, runs shell commands with optional Linux sandboxing, keeps sessions as trees, and compacts context to fit the model. It runs in interactive, print, JSON, and RPC modes, with support for skills, extensions, and MCP servers.

Oxa began as a Rust port of the pi coding agent (MIT). See `LICENSE` and `NOTICE` for the licence and the attribution.

## Quickstart

See the [installation guide](docs/pages/install.md). To build from source, run these commands from the repository root.

```console
$ cargo build --release --locked -p oxa-cli
$ export PATH="$PWD/target/release:$PATH"
$ cd ~/project
$ oxa
```

Choose a model source in the [quickstart](docs/pages/quickstart.md). Use `OXA_ENGINE_URL` for a local Chat Completions server such as `http://127.0.0.1:8080/v1`, or configure a hosted [HTTPS endpoint](docs/pages/engine-support.md). Oxa can also start an installed OXE server if you add a GGUF with `oxa local add`.

Direct sessions default to standard mode and use your account’s shell and filesystem access. Choose `--sandbox` to isolate Bash or `--ask` to prompt before commands and writes. For one answer from a script, use print mode.

```console
$ oxa -p --tools read,ls "List the files"
```

## Documentation

The documentation is in [docs/](docs/README.md):

- [install](docs/pages/install.md), [quickstart](docs/pages/quickstart.md) and [modes](docs/pages/modes.md): install, cloud and local models, first prompt, permission modes
- [usage](docs/pages/usage.md): the interface, keys and slash commands
- [cli](docs/pages/cli.md) and [settings](docs/pages/settings.md): every flag, variable and key
- [sessions](docs/pages/sessions.md), [compaction](docs/pages/compaction.md) and [tools and context](docs/pages/tools-context.md)
- [tools](docs/pages/tools.md), [skills](docs/pages/skills.md), [extensions](docs/pages/extensions.md) and [mcp](docs/pages/mcp.md)
- [security](docs/pages/security.md) and [SECURITY.md](SECURITY.md): permission modes, the sandbox, network and offline mode, and how to report a vulnerability
- [rpc](docs/pages/rpc.md): print and JSON output, and the RPC protocol

## Layout

| Crate | Layer | What |
|---|---|---|
| `oxa-proto` | 0 | shared types and traits (the wire, events, hooks, errors) |
| `oxa-http` | 0 | bounded HTTP/1.1 and SSE framing |
| `oxa-engine` | 1 | Model adapters, HTTP and SSE transport, native Anthropic/OpenAI codecs, and request serialization |
| `oxc-gateway` | 1 | cloud provider routing, prompt-cache keys/TTL, accounting, and secret storage |
| `oxc-local` | 1 | local GGUF engine supervision and native runtime admission |
| `oxa-session` | 1 | session files (JSON Lines tree), transcript fold, tree operations |
| `oxa-tools` | 1 | built-in tools (`read`, `read_many`, `outline`, `edit`, `edit_many`, `apply_patch`, `write`, `bash`, `verify`, `checkpoint`, `grep`, `find`, `ls`, `ask`, workspace-auto-detected `lsp`) and structured failure shaping |
| `oxa-sandbox` | 1 | `bubblewrap` (Linux) and `seatbelt` (macOS) sandboxes with per-session read-only spill mounts |
| `oxa-perm` | 1 | permission modes, access policy, project trust |
| `oxa-compact` | 1 | compaction, verified-state ledger, and branch-summary policy |
| `oxa-config` | 1 | settings, keybindings, model endpoints, environment, directories |
| `oxa-resources` | 1 | context files, skills, prompt templates, packages, built-in skills |
| `oxa-script` | 1 | embedded QuickJS runtime |
| `oxa-ext` | 2 | JavaScript extensions and exec hooks |
| `oxa-codemode` | 2 | codemode scripts, `tool_search` and `call_tool` |
| `oxa-mcp` | 2 | MCP client: stdio and HTTP transports, OAuth |
| `oxa-web` | 2 | the `web_search` tool (Brave Search) |
| `oxa-core` | 3 | agent loop, Turn-0 repo profile, wire-live read deduplication, speculative reads & compaction, cloud adaptive thinking, in-process parallel read-only subagents, session runtime |
| `oxa-tui` | 4 | terminal UI library: components, editor, markdown, themes |
| `oxa-interactive` | 5 | interactive mode: layouts, selectors, dialogs, slash commands |
| `oxa-rpc` | 5 | print, JSON and RPC modes; Rust RPC client |
| `oxa-export` | 5 | HTML export of sessions |
| `oxa-work` | 5 | unattended git-worktree tasks and work-board runtime |
| `oxa-orchestrator` | 5 | Linux process-control and follow journal primitives |
| `oxa-host` | 6 | lean stdio runtime binary built into OX (with `outline`, `verify`, `checkpoint`, and zero-boot in-process parallel read-only `subagent`) |
| `oxa-cli` | 6 | the standalone `oxa` binary |
| `oxa-fake` | test | fake and scripted engines, invariant checks, test isolation |
| `oxa-parity` | test | behaviour suite run against the built binary |

The core uses the shared engine interface. Provider transport and optional OXE process supervision live in the model adapters.

## Files that steer the work

- `PARITY.md`: oxa’s behavior regression contracts, retaining historical row IDs and pi provenance (P: inherited behavior; A: adapted behavior), with the tests that check them.
- `docs/fake-script.md`: the script format of the fake engine.
- [Development and releases](docs/development.md) covers active CI, packaging and updates.
- [Harness benchmarks](tools/bench/README.md) (`tools/bench/harness_compare.py`) provides reproducible multi-harness head-to-head benchmarks across single-prompt and multi-prompt coding sessions.

## Build and test

```console
$ cargo check --workspace --all-targets
$ cargo build -p oxa-cli -p oxa-fake
$ OXA_REQUIRE_BWRAP=1 cargo test --workspace --no-fail-fast
```

The tests that need `bwrap` are skipped with a message when it is missing, unless `OXA_REQUIRE_BWRAP=1` makes a missing `bwrap` a failure. CI sets it. The release profile unwinds on panic, so that panics stay contained at their boundaries.

## OXE acceleration

- The OXE adapter names its session (`X-Session-Id`). The idle prefill, the park before a subagent and the boot preload (a zero-token prefill of the frozen prefix when a session opens) carry `X-Oxe-Snapshot: keep` when the engine advertises checkpoints, and only then.
- A `subagent` child is a separate `oxa` process with its own session id and background priority. It dies with its parent (parent-death signal), and an abort ends its process group.

## Known limits

- `!cmd` in the interface and stdio MCP servers run with your rights and outside the bash sandbox. In offline mode they run through `bubblewrap` without network, and they are not otherwise limited.
- The package caches that the sandbox leaves writable are shared with your own builds.
- Use `oxa update` for a writable standalone install.

## Licence

MIT. See `LICENSE` for the terms and `NOTICE` for the attribution to the pi coding agent and the other third-party code in the tree.
