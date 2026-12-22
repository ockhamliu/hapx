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

### ArkTS 1.2 (static ETS) preview

An `.ets` module uses the explicit static ETS grammar only when a selector
names it, for example the project's product declaration, `--lang ets-static`,
or an LSP client's `initializationOptions.hapx.languageMode`. The project
selects it through the products that cover the module: every covering product
must declare `products[].arkTSVersion: "1.2"` in `build-profile.json5`. The
command line can select the grammar for one run with `--lang ets-static`, and
`--lang arkts` restores ordinary ArkTS 1.1. The selection applies to `.ets`
sources; `.ts`, `.d.ts` and `.js` files keep their own grammar under either
value.

```sh
hapx check --lang ets-static
hapx fmt --lang ets-static
hapx code definition entry/src/main/ets/Page.ets --at 12:7 --experimental --lang ets-static
hapx serve lsp --experimental --lang ets-static
```

An LSP client may send the same choice as
`initializationOptions.hapx.languageMode` (`"arkts"` or `"ets-static"`). A
`--lang` on the command line wins over the client value, and the project
declaration decides when neither is present. The choice is fixed when a session
starts, so restart the server (or the Zed language server) after changing
`--lang` or `binary.arguments`. A `build-profile.json5` change is a watched file:
the server re-reads the project declaration and moves the affected modules
without a restart.

The Zed extension needs no mode setting. Select static ETS per project with
`arkTSVersion`, or put the complete argument list in
`lsp.hapx.binary.arguments` as shown in the
[extension README](editors/zed-arkts/README.md#arkts-12-static-ets).

## Project status

`hapx` is pre-1.0. Commands and configuration may change between releases.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
