# ArkTS for Zed (`zed-arkts`)

This preview extension adds ArkTS and ArkUI syntax highlighting and connects Zed
to the native Rust language server in `hapx`. The extension's Rust launcher
compiles to WebAssembly, and Tree-sitter provides syntax highlighting.

## Install and use

1. [Install hapx and set up the HarmonyOS toolchain](../../README.md#installation).
   Make sure `hapx` is on Zed's `PATH`.
2. In Zed, run **Install Dev Extension** and select `editors/zed-arkts` from this
   repository. See [Zed's instructions for local extensions](https://zed.dev/docs/extensions/developing-extensions#developing-an-extension-locally).
3. Open the HarmonyOS project root containing `build-profile.json5`, then open an
   `.ets` file. Zed starts `hapx serve lsp --experimental` with that project root.
   Try completion or go-to-definition.

## Settings

These optional settings go in Zed's `settings.json`.

| Setting | Purpose |
| --- | --- |
| `lsp.hapx.binary.path` | Absolute path to the `hapx` executable. Defaults to looking up `hapx` on Zed's `PATH`. |
| `lsp.hapx.binary.arguments` | Array of command-line arguments. A non-empty array replaces all generated arguments. |
| `lsp.hapx.binary.env` | Object mapping environment variable names to string values for the `hapx` process. |
| `lsp.hapx.settings.launch.server` | `standalone` (default) starts a native server for the project. `shared` connects to a running host. |
| `lsp.hapx.settings.launch.transport` | `ipc` or loopback `tcp`. Selects the default address when no endpoint is configured. Shared mode only. |
| `lsp.hapx.settings.launch.endpoint` | Explicit address that also determines the transport, such as `unix:/tmp/hapx.sock` or `tcp:127.0.0.1:9257`. Shared mode only. |

For shared mode, start `hapx serve lsp-host` before opening the project in Zed.
The host and the extension must resolve to the same endpoint. Set just
`transport` to use its default address, or just `endpoint` to specify an
address. If you set both, the transport must match the endpoint's scheme.

If Zed cannot find `hapx`, set its absolute path:

```json
{
  "lsp": {
    "hapx": {
      "binary": {
        "path": "/absolute/path/to/hapx"
      }
    }
  }
}
```
