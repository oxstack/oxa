# Install Oxa

Install a standalone archive from [GitHub Releases](https://github.com/oxstack/oxa/releases) or build from source. Release archives contain Oxa and its licence files. Choose the package for Linux or macOS and your CPU architecture.

## From a release

Unpack the archive for your platform and put its executable on your path.

```console
$ tar -xzf oxa-vVERSION-PLATFORM.tar.gz
$ mkdir -p ~/.local/bin
$ install -m 0755 usr/bin/oxa ~/.local/bin/oxa
$ oxa --version
```

The supported platforms are Linux x86-64 and AArch64, and macOS Apple Silicon and Intel. Linux release builds use Ubuntu 22.04 (glibc 2.35). macOS release builds use macOS 15.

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

The terminal client can use cloud providers or an engine you configure. See [macOS permission behavior](security.md#the-bash-sandbox) for platform-specific limits.

## Updating and removing Oxa

`oxa update` follows the installed build’s channel. Versions containing `-dev.` follow the [rolling dev prerelease](https://github.com/oxstack/oxa/releases/tag/dev) from green pushes to `main`. Other builds follow stable releases.

```console
$ oxa update --check --channel dev
$ oxa update --self --channel dev
$ oxa update --self --channel stable
```

Switching channels explicitly can install a lower version. Subsequent updates follow the newly installed channel. Within dev, a higher run number or a replacement commit for the same run identifies a new build. `oxa update --check` reports the available version without installing it. Self-update requires `curl` and permission to write beside the executable. It reads the release manifest over HTTPS and checks the downloaded executable’s SHA-256 before starting the downloaded executable with `--version` and replacing the installed file. GitHub’s release access controls establish who can publish assets. The previous executable stays in place if verification or installation fails.

Use `oxa update --extensions` for declared packages, `oxa update <source>` for one package, or `oxa update --all` for the executable and packages. If your install is managed by a package manager, use that package manager to update it. For a source checkout, build and install the revision you want.

Removing the executable leaves settings and sessions in `~/.oxa/agent/` or `OXA_AGENT_DIR`. See [session management](sessions.md) for removing stored conversations and [development and releases](../development.md) for the release process.
