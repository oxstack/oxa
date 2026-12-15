# Oxa with the local OXE router

Start the router first. With no configured engine or in-process selection, a direct
session probes the loopback catalog on port 8090. To select it explicitly, run

```console
$ export OXA_ENGINE_URL=http://127.0.0.1:8090/v1
$ oxa models
$ oxa --model qwen4-35b-a3b-local
```

`OXA_ENGINE_URL` wins first. If unset, Oxa uses the default HTTP endpoint in
`~/.oxa/agent/models.json` (or the first valid endpoint if no default matches).
Either choice selects that engine for the session and model listings, even with
cloud keys or native local models configured. To make OXE the default, use

```json
{
  "default": "oxe",
  "providers": {
    "oxe": {"baseUrl": "http://127.0.0.1:8090/v1", "api": "openai-completions"}
  }
}
```

With neither setting, native local and cloud routing keeps priority over the
loopback probe. A missing model on an explicit engine never triggers cloud fallback.

The ordinary OpenAI-compatible engine path remains available. Remote endpoints need
the owner's remote-engine setting and are unavailable offline. Configure credentials
in [models.json](settings.md). Oxa separates image, realtime, audio, transcription
and speech rows from the chat selector using the catalog's `kind` field.

## Switching speed

| Action | Effect |
|---|---|
| `/speed strict` | Use the unsuffixed alias |
| `/speed fast` or `/speed turbo` | Select that exact advertised sibling |
| `/speed` or Alt+T | Cycle available tiers in order. Rebind `app.model.speed` to change the key |
| `/speed auto` | Use turbo in plan mode, falling back to fast. Use strict in other modes |
| `/model minicpm5-15b-local` | Switch chat families using the usual context checks |

Switch while idle. Auto is opt-in, shows **AUTO** with the active tier, and lasts
until a manual model or speed selection or session change. It follows the session's
explicit mode. It does not classify prompt text or route workers independently.
The server controls quality, residency and cache retention. Different model families
may need to load weights and prefill the conversation.

For sibling changes, Oxa keeps the session ID, checks the rendered prefix hash
and skips the forced rebase when the bytes match. Tool definitions stay sorted.
The environment note uses the family name. Changed facts and clock updates appear
only in new messages. The HUD shows the active tier, last reported cache fraction
and decode speed when space permits. The speed uses engine timings when available
and otherwise estimates local decode throughput from the first output to completion.

The OXE adapter uses session and turn-kind headers. It sends a prompt cache key
when advertised. A server advertising zero-token prefill can warm the initial
prefix, drafts and idle context. A resumed local session can also warm its history
when the engine advertises snapshots. Background work uses background priority,
keeps a snapshot when supported and yields to user input. Set `cacheWarming` to
`off` to skip warming. Changed tools, system sections and context compaction can
still invalidate a prefix.

## Images in the conversation

```console
$ OXA_IMAGE_MODEL=flux2-klein:fast oxa --model qwen4-35b-a3b-local
```

Try `/image A tiny red sailboat on a blue lake, minimalist poster`. The command
runs the active `generate_image` tool through the session's access checks. The
result records the model, byte count and relative path in the conversation. The
next chat turn uses the same chat session. The router may hibernate the text model
during generation and wake it on the next request. The generation notice describes
the request phase. It cannot confirm a memory transition without server telemetry.

The model can also call `edit_image` with a PNG path in `image` and a `prompt`.
Both tools accept an optional `model` and create a fresh owner-only PNG in
`output/`. Editing sends the input PNG to the configured engine. Oxa prefers advertised
`:fast` image models and lists one choice per family in both tool descriptions.
Set `OXA_IMAGE_MODEL` to override the default. An explicit tool `model` takes precedence.
The endpoint must support JSON generations or multipart edits and return
`data[0].b64_json` containing PNG bytes. URL-only responses are unsupported.
An explicit tool allowlist must include the desired tools.

## Voice

Use `/voice` in the TUI or run `oxa voice`. A realtime or audio catalog row
selects the default model. Pass `--model ID` for an untyped catalog. The client
connects to the configured engine's realtime WebSocket, streams mono 24 kHz
PCM16, displays transcript deltas and levels, and sends `response.cancel` when
server VAD detects speech during an active response. Use headphones to avoid echo.
Enter toggles capture in `--ptt` mode. Type `q` and Enter to leave.

```console
$ oxa voice --ptt
$ oxa voice --input-wav question.wav --output-wav answer.wav
$ oxa voice --model "$TTS_MODEL" --speech "Hello" --output-wav greeting.wav
$ oxa voice --model "$ASR_MODEL" --transcribe --input-wav question.wav
```

The last two commands use the HTTP speech and transcription endpoints. Set the
model variables to the server's actual IDs. For microphone or speaker access,
install PipeWire utilities, ALSA utilities or SoX (including on macOS). Using both
WAV flags avoids audio devices. TTFA measures time from audio commit or end of
speech to the first returned audio. RTF divides elapsed response time by audio
duration. A value below one means faster than playback.

## Live measurements

One local OXE 0.7.0 run on 2026-12-14 used the debug CLI over RPC, tools disabled,
in a single session. Qwen wrote a Rust doubling function, supplied two tests and
answered `18` for `double(9)`. Run `python3 tools/bench/oxe_cache.py` from the
checkout after building the CLI to repeat the sequence. TTFT here includes RPC
dispatch through the first streamed message update. These are single observations,
sensitive to system load and prompt content.

| Turn | Tier | Cached / prompt | Hit | TTFT | RPC switch |
|---|---|---:|---:|---:|---:|
| Function | Strict | 0 / 2,325 | 0% | 16,347 ms | — |
| First test | Strict | 2,343 / 2,367 | 98.99% | 1,107 ms | — |
| Zero test | Turbo | 2,388 / 2,409 | 99.13% | 809 ms | 2.07 ms |
| Answer | Strict | 2,404 / 2,452 | 98.04% | 982 ms | 2.55 ms |

A new prompt includes fresh tokens. Against the previous turn's prompt plus
completion minus one, turbo reused 2,388 of 2,388 tokens. The return to strict
reused 2,404 of 2,429. Neither switch opened a new prefix epoch. The server did
not expose a reload counter or guarantee full reuse.

A repeat with the checked-in benchmark during a workspace build gave 47,051 ms
on the first turn and 4,024, 2,285 and 4,028 ms thereafter. The two switches took
2.00 and 2.79 ms. Prompt hit rates stayed high at 98.50%, 99.14% and 98.26%.
Use the same machine load when comparing runs.

In a separate TUI run, Qwen recorded the constant 73. The sailboat command above
returned a 512 × 512 RGB PNG (787,072 bytes) in 35.73 seconds. Qwen then answered
`73` in 19.50 seconds, with 2,478 of 2,570 prompt tokens cached (96.42%),
matching all 2,478 previously reusable tokens.

The live router returned 404 for `/props` and `/_local/status` and listed no voice
model. Warming via advertised hints, image edits, HTTP speech, transcription and realtime interruption were
tested against local fixtures. The realtime integration test runs with
`cargo test --locked -p oxa-cli --test voice_realtime`. Physical audio devices
and a live Fish Audio service were not exercised.
