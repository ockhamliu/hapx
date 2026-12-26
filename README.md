# hapx

`hapx` is a Rust CLI for creating, building, checking, and running HarmonyOS apps.

## Goals

`hapx` began as a direct Rust port of
[OpenHarmony SIG's DevEco CLI](https://gitcode.com/openharmony-sig/deveco-cli)
and has since been extensively reworked.

- Align the CLI's command conventions and workflows with
  [Cargo](https://github.com/rust-lang/cargo) wherever practical.
- Implement the ArkTS language server entirely in Rust. Follow the
  [Language Server Protocol (LSP)](https://microsoft.github.io/language-server-protocol/)
  as closely as possible and aim for parity with DevEco's official analysis results.
- Design commands, arguments, and output for both developers and AI coding agents.

## Installation

With Rustup installed, run these commands from the root of this repository:

```sh
cargo install --locked --path crates/hapx
hapx --version
```

Use the DevEco Studio or Command Line Tools version required by your project.
Run `hapx toolchain current` to see the selected toolchain. If none is found,
register your installation with `hapx toolchain link <path>`.

## Quick start

Run commands from the root of your HarmonyOS project. To create one, run
`hapx new --app-name MyApp` followed by `cd MyApp`.

Run `hapx build` to build the app without a device. With signing configured
and a device connected, `hapx run` builds, installs, and launches the app.
Replace `entry` with your module name if needed.

```sh
hapx run --modules entry
```

## Commands

| Command | What it does |
| --- | --- |
| `new` | Create a HarmonyOS app project. |
| `template` | Browse bundled project templates. |
| `sync` | Install dependencies and synchronize the build configuration. |
| `build` | Build a HarmonyOS project. |
| `clean` | Remove project build outputs. |
| `check` | Run project diagnostics with native analysis. |
| `lint` | Run the toolchain's Code Linter. |
| `fmt` | Format source and configuration files. Use `--check` to verify formatting. |
| `run` | Build, install, and launch the app on a device. |
| `install` | Build and install selected modules. |
| `uninstall` | Remove an app or selected modules from a device. |
| `device` | List and inspect connected devices. |
| `emulator` | Manage emulator instances. |
| `ui` | Inspect and control the device UI. |
| `toolchain` | Register, inspect, and select DevEco toolchains. |
| `exec` | Run a toolchain executable. |
| `config` | Read and update hapx settings. |
| `metadata` | Read project metadata as JSON offline. |
| `code` | Query ArkTS symbols, definitions, and references. |
| `doc` | Browse and search HarmonyOS documentation. |
| `serve` | Start the language server or shared LSP host. |
| `agent` | Manage the bundled skill for AI coding agents. |
| `shellenv` | Print shell completion setup. |
| `self` | Inspect or reset hapx's local data. |
| `debug` | Debug hapx itself. Available in debug builds. |

Run `hapx <command> --help` for options and subcommands.

## ArkTS language server & Zed

The native ArkTS language server is written in Rust and available as a technical
preview. It supports completion, hover, diagnostics, go-to-definition,
references, rename, and formatting.

The [`editors/zed-arkts`](editors/zed-arkts) extension adds ArkTS/ArkUI syntax
highlighting, JSON5 support, and automatic project discovery for HarmonyOS
projects in Zed. Install `hapx` and follow the
[Zed extension guide](editors/zed-arkts/README.md) to set it up.

To use the server from another LSP client over stdio:

```sh
hapx serve lsp --experimental
```

The server takes its workspace from the client's `initialize` request and
discovers projects inside it. Use `--project-path /path/to/project` to pin an
exact project root.

## Project compiler settings

The project's `tsconfig.json` is part of the analysis configuration that
`hapx` reads. An inherited `strictNullChecks: false` (directly or through an
`extends` base) suppresses the strict-null type diagnostics while independent
ArkTS restriction checks keep running. Editing `tsconfig.json` or one of its
bases is picked up through the watched-file path, without restarting the
server and without changing the selected project or SDK. A base outside the
workspace is registered as a relative watcher when the client advertises
`relative_pattern_support`; otherwise the server refreshes it when the client
reports the external path. A base introduced after the registration was sent
is picked up after a client event or a server restart. The effective value
and the file that supplied it are reported in `arkts/workspaceStatus`; external
paths are rendered relative to the project rather than as absolute host paths.

Discovery mode, scan depth, project budget and SDK selection are fixed when the
server initializes. Restart the server after changing those settings or the
selected toolchain.

## Project status

`hapx` is pre-1.0. Commands and configuration may change between releases.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
