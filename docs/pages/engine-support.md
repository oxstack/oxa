# Engine support

Oxa runs its agent loop through a common model interface. Built-in cloud adapters and standard
Chat Completions endpoints support streaming and tool calling. Set
`OXA_ENGINE_URL=http://127.0.0.1:8080/v1` to use a local server, or configure an HTTPS
`openai-completions` endpoint in `models.json` with its `baseUrl` and `apiKey`. A remote
engine requires `oxa.engine.allowRemote` in user settings and is unavailable in offline mode.
The standard route uses `/v1/models` and `/v1/chat/completions` and estimates context usage
when the server provides no tokenizer.

Standard requests send `max_tokens` by default. For endpoints or models that require
`max_completion_tokens`, set `"maxTokensField": "max_completion_tokens"` on the provider
entry in `models.json`. `maxOutputTokens` sets the budget independently of the field name.

Oxa uses the model catalog's input modalities when the endpoint advertises them. Set
`"imageInput": true` on a provider to enable vision when its models accept images and its catalog
omits that capability. Set it to `false` to use text only with that endpoint.

## Optional OXE capabilities

A managed OXE server has one engine slot: one model request is in flight at a time for the whole
instance. A request that arrives while the slot is busy queues, and the screen shows its
position. Subagents run one at a time, never in parallel, because they share the slot.
Thinking, image input, context size, and output limits depend on the chosen model and its
advertised capabilities. A Flash model can delegate if an agent is configured.
The table records supported engine behavior from `PARITY.md`. Each row has an id in the first
column, of the form `AREA-NNN`: the row's key in oxa's internal parity table, shown so that a row can be referred
to. The text of the rows does not cite the internal work items.

## Engine rows

| id | behaviour | note |
|---|---|---|
| ENG-001 | One oxa instance never has two model requests in flight: the run, the summary, the idle prefill and extension / codemode model calls pass one gate | one engine slot; a second request would only queue and park the first one's state |
| ENG-002 | Input from the user (a queued steering or follow-up message, an abort) cancels this instance's own in-flight background request: the threshold compaction summary and the idle prefill. A cancelled prefill is skipped silently; a cancelled summary is decided again after the next run; the queued input then runs (`Session:prompt` before it returns, `Session:run_queued` after a navigation or `/compact`). Summaries the user waits on (`/compact`, overflow recovery, the compaction before a model switch, a branch summary) are foreground and end only by an abort | orders the queue but does not cut a running request; the engine keeps the prefill progress of a cancelled request |
| ENG-003 | Engine busy with another client: the `: queued [pos=<n>] wait_s=<s>` comments (and the two older forms) are shown as `queued #<pos>` or `queued <s>s` (activity line and footer; `engine_queue` record `{pos, waitS}` in JSON / RPC), never time out while they arrive, and do not change the exit code. An error after the early `200` (SSE `error` event) is classified like a status: overflow -> compaction, 4xx final, 5xx retried; `503` (`engine_busy`) is retried after its `Retry-After` with the same `Idempotency-Key` | controller queue (round-robin per session, cap 8 waiters per principal) |
| ENG-004 | `/model`, `set_model`, the cycle key and extension `setModel` to a model whose hard limit (`cap - max_output - reserveTokens`) is below the current context: nothing is sent to the target above it. Interactive: the user sees both numbers and chooses compact first / fork / cancel. Everywhere else (RPC, extensions): compact first. Compact first = a foreground summary on the SOURCE model, sized for the target; the switch happens only when the rebased head fits, else the model is unchanged | Flash 16K vs 128K; the switch itself is a new epoch whose one notice prints the cold re-prefill tokens and estimated seconds for the whole wire |
| ENG-005 | Context window, compaction threshold and maximum output come from `/_local/status` `model_limits[<model>]`; no per-model table in oxa; an engine without it uses the provisional minimum rule | per-alias limits |
| ENG-006 | Every request names its session (`X-Session-Id`); idle prefill, the park and `X-Oxe-Snapshot: keep` are sent only when advertised: `model_limits[<model>].capabilities` (known before the model loads), else `/props` `oxe_hints`, re-read once after the first reply and after a recovered `503`. `preserve_thinking` is not sent to a model without that capability (Flash). A null `snap_pos` is one info notice | parked sessions and round-robin are keyed by the session; an engine without would sample a token |
| ENG-010 | Subagent tasks using a local engine share one local slot. Remote children can run concurrently up to `oxa.subagent.remoteConcurrency`. Results stay in call order | local serialization preserves the engine's session state |
| ENG-011 | Eight children per parent session (a warning threshold) over the whole tree: more than 8 `tasks` or `chain` steps, or children that run or wait over every call in flight, still run (queued) and the result ends with a warning naming `oxa.subagent.maxChildren` | pi caps only the `tasks` array |
| ENG-012 | Each child sends `X-Session-Id: <parent>.s<n>` (n counts up per parent session), `X-Oxe-Priority: background` and turn kind `subagent`. On a local model its first request also continues the parent's frozen prefix and wire, so the engine keeps the session's state instead of evicting it; a cloud child, a cloud session and `oxa.subagent.isolated` keep the isolated child | the engine parks and restores per session; a human at another prompt goes first |
| ENG-013 | Depth 1: a child never loads `builtin:subagent`, so it cannot spawn one (a fork child's shared prefix lists the tool, and calling it is an unknown tool) | a nested child would park its parent's child |
| ENG-014 | The child can use an agent's configured `model:` when the parent or child model is remote. Two different local models share the parent’s model | local model swaps replace the loaded model and can trigger a cold prefill |
| ENG-015 | An isolated child's soft compaction limit = min(`oxa.subagent.softTokens` 24000, the parent's `compact_at`, cap - 1); a fork child starts at the session's context and takes the session's own compaction point. Either compacts like any session | each isolated child prefills its own context, so a call with children takes longer than one prompt |
| ENG-016 | The tool result is each child's final assistant text only, capped at `oxa.subagent.resultCap` (6 KiB; scaled with a cloud window unless set) with a note naming the spill file | the result is prefilled at the parent's depth (no timings) |
| ENG-017 | A configured subagent tool stays available across model switches, including small-context and Flash models | Flash: 16K context, disk parks only |
| ENG-018 | Before the first isolated child of a call the parent is parked: one zero-token request with `X-Oxe-Snapshot: keep` (skipped when the engine does not advertise it); the parent's next request reuses exactly the parked tokens. A fork child needs no park: it continues the session's state. After every child, also a failed or aborted one, its engine state is cleared by its hint; the parent's state and shared blocks stay | the park and the hint clear use the snapshot and clear-by-hint requests |
| ENG-019 | Abort or shutdown kills the child's process group (TERM, then KILL after 2 s) and starts no further task; the closed connection cancels the child's engine request | cancel propagation |

## Other rows that depend on the one-slot engine

| id | behaviour | note |
|---|---|---|
| CMP-015 | `compaction.modelOverrides` per model | engine model ids. an override naming another model than the session's is ignored with a warning; the summary runs on the session model (one slot: a swap unloads the model and cold-prefills the whole wire on the other one) |
| MCP-015 | Resource tools `list_mcp_resources`, `list_mcp_resource_templates`, `read_mcp_resource` | text-only engine: image / audio / binary content blocks of any MCP result become the fixed placeholder line |
| EXT-093 | Example ports: plan-mode, permission-gate, custom-compaction, todo, status-line | each loads and passes a scripted session. pi's custom-compaction summarises with a second (cloud) model; the port sends no model request of its own (one model, one slot) and supplies custom instructions to the summary request |
