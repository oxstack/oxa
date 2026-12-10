# Permission modes

`standard` is the full-access default for direct Oxa sessions. The model works with your
account's filesystem access and ordinary shell environment. `--yolo` is an alias.

| Mode | Tool access | Bash |
|---|---|---|
| `standard` | Host filesystem access without routine prompts | Host access by default |
| `auto` | Routine actions are allowed. Protected file paths and project configuration rules apply | Host access for direct sessions by default. Workspace sandbox for unattended runs by default |
| `ask` | Prompts before commands and writes. Protected paths still apply | Same sandbox selection as auto |
| `plan` | Read-only file tools and read-only commands | Read-only sandbox where supported |

Interactive sessions and direct CLI prompts use host Bash by default.
Unattended workers use Bubblewrap by default on Linux. Ownerless RPC and other
unattended entry points start in auto unless the owner selects a different mode.
Subagents inherit the permissions of their parent.

Use `--sandbox` or `--no-sandbox` to select the workspace sandbox for one run.
An explicit sandbox selection applies in standard and follows delegated work.
The last sandbox flag wins. `--offline` still applies in every mode.

Auto protects built-in file tools. Choose `--auto --sandbox` when you also want Bash confined to the workspace. In ask, commands require approval before they run.

Set `oxa.approval.dangerous` in user settings to enable additional shell approvals
in auto or ask. Oxa masks known credential values in shell output and passes ordinary
environment variables, including the SSH agent socket, to unrestricted standard Bash.

## Choosing and switching

```console
$ oxa --standard
$ oxa --auto --sandbox
$ oxa --ask
$ oxa --permission-mode plan
```

Use `/mode` to open the picker, `/mode <mode>` to change modes, or
`/mode <mode> --save` to save your default in `permissions.defaultMode`.
Project settings can lower the owner's mode. An explicit command-line flag
sets the mode for that run.

See [security](security.md) for project trust, credential handling, and platform behavior.
