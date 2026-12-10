# Modes: standard, auto, yolo and plan

The permission mode decides how much the agent may do without asking you. This page says what each mode does and what it does not do. The rules behind the modes (the permission table, the sandbox, the deny-list, project trust) are in [security.md](security.md).

Interactive sessions and direct CLI prompts use host Bash by default. Unattended workers use Bubblewrap by default on Linux. Use `--sandbox` or `--no-sandbox` to choose the model Bash workspace sandbox for one run. Set `oxa.approval.dangerous` in your user settings to opt into extra command approvals.

## The four modes

| Mode | Asks you | Bash | File tools |
|---|---|---|---|
| `standard` | before a write outside the project, a read outside it, and other steps that reach beyond the project | no OS sandbox interactively; sandboxed when unattended | refuse credentials and protected paths |
| `auto` (default) | no routine questions; protected configuration still asks | no OS sandbox interactively; sandboxed when unattended | refuse credentials and protected paths |
| `yolo` | none | host filesystem access | host file access |
| `plan` | as `standard` | read-only commands only | no writes |

The status bar always shows the mode. In print, JSON and RPC mode it is written to stderr at start.

## standard

Work inside the project runs without a routine question: reading, editing, and bash. In an interactive CLI session, bash runs with your user rights. In an unattended standard run, bash uses the OS sandbox. oxa also asks before it reads or writes outside the project and before an extension command that wants the network. An extension command that runs in a directory outside the project asks too, like a write there (yolo does not ask). It offers "Allow once", "Allow for this session", "Always allow" and "Deny". A session grant is kept in memory and is gone when the session ends.

Choose it when you want to see each step that leaves the project.

## auto

`auto` is the default of a fresh install. It allows routine work without a permission question:

- interactive bash runs with your user rights; unattended bash keeps the sandbox unless the run is yolo;
- the file tools still refuse `~/.ssh`, `~/.gnupg`, cloud and git credentials, `~/.config/oxc`, browser profiles and the agent directory;
- `.git/hooks` and `.git/config` are never written;
- a write to the project's `.oxa` configuration still asks.

The questions that `auto` answers for you are counted, and the status bar shows the count.

Bash has network access by default, in `auto` as in `standard`. A command can send what it can read to a host. Set `oxa.sandbox.net` to `off`, or start with `--offline`, to take the network away.

## yolo

`yolo` gives Bash and the file tools your filesystem permissions. Commands use your ordinary
shell environment, including your `PATH` and SSH agent socket address. Credential variables and Oxa's internal controls
use their dedicated paths. Oxa still masks known credential values in shell output.

Plan mode keeps its read-only policy. `--offline` still applies to commands with host filesystem
access. See [network settings](security.md#network) for the behavior of `oxa.sandbox.net`.

The status bar shows a flame and `YOLO full access`, and the first switch to yolo in a session prints a one-line notice.

## plan

`plan` is for reading and planning. It refuses writes, the `subagent` tool, `web_search` and every command that is not read-only. Yolo does not lift it.

## macOS

On macOS there is no OS sandbox, in any mode. This is the honest picture:

- Bash and exec hooks run as `bash -c` with your full user rights. Every result is marked as unsandboxed, and oxa says so at start and tells the model.
- The guards that live inside oxa stay on in `standard` and `auto`: the file tools still refuse credentials and protected paths, and permissions and project trust work as on Linux.
- Bash starts from the same cleared environment as in the Linux sandbox, so the credential variables of the oxa process are not passed on.
- oxa cannot take the network from bash there. When `--offline` or `oxa.sandbox.net: "off"` asks for that, bash is turned off for the run instead.

So on macOS a bash command can read any file you can read, in `standard` and `auto` too. The file tools protect your credentials; bash does not. To approve each command yourself, start with `--permission-mode ask`.

On Linux, the workspace sandbox requires a usable `bwrap`. If it is unavailable, Oxa disables Bash for runs using that sandbox. Interactive sessions use host Bash by default.

## Choosing and switching

At start, for one run:

```console
$ oxa --standard
$ oxa --auto
$ oxa --yolo
$ oxa --permission-mode plan
```

As your default, in the user settings:

```json
{ "permissions": { "defaultMode": "standard" } }
```

In a session:

| Action | How |
|---|---|
| open the mode picker | `/mode` |
| switch | `/mode standard`, `/mode auto`, `/mode yolo`, `/mode plan` |
| switch and keep as default | `/mode <mode> --save` |
| cycle standard, auto, yolo | Alt+M |
| toggle yolo | `/yolo`, or Ctrl+Alt+O; turning it off returns to the mode before it |

A project's settings can lower the mode, for example to `standard`. They can never raise it.

## Workers, subagents and background jobs

- Starting or resuming a goal from the CLI uses the same sandbox policy as an ordinary prompt.
- A subagent gets the mode its parent has when it starts.
- A background job keeps the rights it started with. Switching the mode changes the commands that come after, not a process that is already running.
- An `oxa work` worker runs in the sandbox by default. It runs in yolo only when your own user settings say `permissions.defaultMode` is `yolo`. A project cannot raise it. See [work.md](../work.md).

## What no mode changes

- **Project trust.** A project's own code (extensions, hooks, MCP servers) loads only in a project you trust, in every mode.
- **Offline.** `--offline` refuses oxa's own network connections in every mode.
- **User-only settings.** A project file cannot choose the engine, the provider keys, the budget or the sandbox settings, in any mode.
