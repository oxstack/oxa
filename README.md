# oxa

`oxa` is a fast, native Rust coding-agent harness shipping both the standalone `oxa` CLI (interactive, print, JSON, and RPC modes) and the lean `oxa-host` stdio runtime built into OX. It connects directly to cloud providers (OpenAI, Anthropic, OpenRouter, OpenCode Go, ChatGPT plans, and compatible Chat Completions / Responses / Messages servers) as well as local model servers.

## Highlights

- **Native speed & small footprint**: zero Node/Python runtime dependencies, ~1 ms CLI cold start, ~6 ms host turn overhead, and parallel 8-thread local file & symbol indexing.
- **Fast-path coding tools**:
  - `outline`: pure-Rust mtime-cached symbol outlines & directory-wide `query` search across 15+ languages, with `include_body: true` to fetch definitions in one call.
  - `read_many`: parallel water-filling multi-file reads.
  - `edit`, `edit_many`, `apply_patch`: exact & whitespace/indentation-tolerant edits with optional inline `check` (`"fast"`, `"targeted"`, `"auto"`, or a shell command) to edit and verify in a single turn.
  - `verify`: project-aware fast/targeted/full verification with companion test auto-discovery, Rust `--test <stem>` targeting, test-name `filter`, and structured diagnostic jump headers.
  - `lsp`: pure-Rust on-demand LSP client (`definition`, `references`, `hover`, `diagnostics`) automatically enabled when a real server matching the workspace manifest (`rust-analyzer`, `gopls`, `typescript-language-server`, `basedpyright`/`pyright`, `clangd`) is on `PATH` (skipping uninstalled `rustup` stubs; override with `--no-lsp` or `--tools +lsp`).
  - `checkpoint` & zero-boot in-process parallel read-only `subagent` (`oxa-host`) / `--tools +explore` (`oxa`).
- **Token & prompt-cache efficiency**:
  - Turn-0 workspace profile (detected build/test stacks, top-level layout, and compact `Files:` map on small repos).
  - Wire-live unchanged-read deduplication (replaces duplicate unchanged reads with a short pointer).
  - Mid-stream speculative reads overlapping tool I/O with model token generation.
  - Provider prompt-cache keys (`prompt_cache_key`), Anthropic `1h` cache TTL, and runtime self-calibrating cloud reasoning/cache profiles.
- **Long-run durability**: branching JSONL session trees, surgical pre-compaction superseded-output elision, `<verified-state>` verification ledgers, and working-set outlines preserved across compactions.
- **User-controlled trust & extensibility**: standard account access by default, optional Linux `bubblewrap` and macOS `seatbelt` sandboxes (`--sandbox`), skills, JavaScript extensions, and MCP servers.

## Quickstart

See the [installation guide](docs/pages/install.md). To build from source from the repository root:

```console
$ cargo build --release --locked -p oxa-cli -p oxa-host
$ export PATH="$PWD/target/release:$PATH"
$ cd ~/project
$ oxa
```

Choose a model source in the [quickstart](docs/pages/quickstart.md). Use `OXA_ENGINE_URL` for any compatible server such as `http://127.0.0.1:8080/v1`, configure a cloud provider key, or add a local GGUF via `oxa local add`.

Direct sessions default to `standard` mode (your account's shell and filesystem access). Pass `--sandbox` to isolate Bash, `--ask` to approve commands and writes, or `--permission-mode plan` for read-only work. For scripted single-shot runs, use print mode:

```console
$ oxa -p --tools read,ls "List the files"
```

## Documentation

Full documentation lives in [docs/](docs/README.md):

- [install](docs/pages/install.md), [quickstart](docs/pages/quickstart.md) and [modes](docs/pages/modes.md): install, model setup, first prompt, permission modes
- [usage](docs/pages/usage.md): interactive interface, keys, and slash commands
- [cli](docs/pages/cli.md) and [settings](docs/pages/settings.md): flags, environment variables, and configuration keys
- [tools](docs/pages/tools.md), [tools and context](docs/pages/tools-context.md), [sessions](docs/pages/sessions.md), and [compaction](docs/pages/compaction.md)
- [skills](docs/pages/skills.md), [extensions](docs/pages/extensions.md), and [mcp](docs/pages/mcp.md)
- [security](docs/pages/security.md) and [SECURITY.md](SECURITY.md): permission modes, sandboxing, offline mode, and vulnerability reporting
- [rpc](docs/pages/rpc.md): print/JSON output, RPC protocol, and Rust client
- [Development and releases](docs/development.md) and [harness benchmarks](tools/bench/README.md) (`tools/bench/harness_compare.py`)

## Workspace layout

| Crate | Layer | What |
|---|---|---|
| `oxa-proto` | 0 | shared types and traits (wire format, events, hooks, errors) |
| `oxa-http` | 0 | bounded HTTP/1.1 and SSE framing |
| `oxa-engine` | 1 | model adapters, HTTP/SSE transport, native Anthropic/OpenAI codecs, and request serialization |
| `oxc-gateway` | 1 | cloud provider routing, prompt-cache keys/TTL, accounting, and secret storage |
| `oxc-local` | 1 | optional local GGUF engine supervision and native runtime admission |
| `oxa-session` | 1 | branching JSON Lines session trees and transcript folding |
| `oxa-tools` | 1 | built-in tools (`read`, `read_many`, `outline`, `edit`, `edit_many`, `apply_patch`, `write`, `bash`, `verify`, `checkpoint`, `grep`, `find`, `ls`, `ask`, auto-detected `lsp`) and structured failure shaping |
| `oxa-sandbox` | 1 | `bubblewrap` (Linux) and `seatbelt` (macOS) sandboxes with per-session read-only spill mounts |
| `oxa-perm` | 1 | permission modes, access policy, and project trust |
| `oxa-compact` | 1 | compaction, verified-state ledger, and branch-summary policy |
| `oxa-config` | 1 | settings, keybindings, model endpoints, environment, and directories |
| `oxa-resources` | 1 | context files, skills, prompt templates, packages, and built-in skills |
| `oxa-script` | 1 | embedded QuickJS runtime |
| `oxa-ext` | 2 | JavaScript extensions and exec hooks |
| `oxa-codemode` | 2 | codemode scripts, `tool_search`, and `call_tool` |
| `oxa-mcp` | 2 | MCP client: stdio and HTTP transports, OAuth |
| `oxa-web` | 2 | `web_search` tool (Brave Search) |
| `oxa-core` | 3 | agent loop, Turn-0 repo profile, wire-live read deduplication, speculative reads & compaction, self-calibrating cloud profile, in-process parallel read-only subagents, session runtime |
| `oxa-tui` | 4 | terminal UI library: components, editor, markdown, themes |
| `oxa-interactive` | 5 | interactive mode: layouts, selectors, dialogs, slash commands |
| `oxa-rpc` | 5 | print, JSON, and RPC modes; Rust RPC client |
| `oxa-export` | 5 | HTML export of sessions |
| `oxa-work` | 5 | unattended git-worktree tasks and work-board runtime |
| `oxa-orchestrator` | 5 | Linux process-control and follow journal primitives |
| `oxa-host` | 6 | lean stdio runtime binary built into OX |
| `oxa-cli` | 6 | standalone `oxa` binary |
| `oxa-fake` | test | fake and scripted engines, invariant checks, test isolation |
| `oxa-parity` | test | end-to-end CLI, tool, TUI, and compaction behavior suite |

## Build and test

```console
$ cargo fmt --all -- --check
$ cargo check --locked --workspace --all-targets --all-features
$ cargo build --locked -p oxa-cli -p oxa-host -p oxa-fake
$ OXA_REQUIRE_BWRAP=1 cargo test --locked --workspace --no-fail-fast
```

Tests requiring `bwrap` are skipped when it is absent unless `OXA_REQUIRE_BWRAP=1` is set (as in CI). The release profile unwinds on panic so panics stay contained at tool and extension boundaries.

## Notes

- `!cmd` in interactive mode and stdio MCP servers run with your user permissions outside the bash sandbox (in `--offline` mode they run inside `bubblewrap` without network).
- Package caches left writable by `--sandbox` are shared with your local builds.
- Use `oxa update` to update a writable standalone install.

## License

MIT. See `LICENSE` for terms and `NOTICE` for attribution (including original lineage from the MIT-licensed pi coding agent and third-party crates).
