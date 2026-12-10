# Install Oxa

Build from this repository, or obtain a published artifact from its [GitHub releases](https://github.com/oxstack/oxa/releases). The standalone repository keeps the old monorepo build recipes under [CI reference](../ci-reference).

## From source

Use a Rust toolchain that meets the version in [Cargo.toml](../../Cargo.toml). From the repository root, run:

```console
$ cargo build --release --locked -p oxa-cli
$ ./target/release/oxa --version
```

To put the executable on your path, install it in a directory you already use for local binaries. For example, if `~/.local/bin` is on your path:

```console
$ mkdir -p ~/.local/bin
$ install -m 0755 target/release/oxa ~/.local/bin/oxa
```

Oxa runs in a terminal. Use the [quickstart](quickstart.md) to choose a provider or set up a local engine, then run `oxa` in the folder you want to work in.

## Linux

The standalone build stages only the `oxa` executable and its licence files. You can stage
a build with `bash packaging/release/stage.sh <destination>`.

Install Bubblewrap and enable unprivileged user namespaces when you want the OS sandbox. The sandbox is the default for delegated workers and ownerless RPC. Direct CLI sessions can opt in with `--sandbox`. See [permission modes](modes.md) and the [sandbox guide](security.md#the-bash-sandbox).

For local inference, point Oxa at a compatible server you already run or configure an optional OXE installation. Your model and server determine which hardware you need. See [engine support](engine-support.md).

## macOS

The terminal client can use cloud providers or an engine you configure. See [macOS permission behavior](modes.md#macos) for platform-specific limits.

## Updating and removing Oxa

To update a source install, build the revision you want and replace the installed executable. Removing that executable leaves settings and sessions in `~/.oxa/agent/`, or the directory specified by `OXA_AGENT_DIR`. See [session management](sessions.md) for removing stored conversations.
