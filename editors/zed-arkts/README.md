# ArkTS for Zed (`zed-arkts`)

ArkTS and ArkUI support for HarmonyOS projects in Zed. Tree-sitter provides
syntax highlighting for `.ets`, `.d.ets`, and `.d.ts`, including ArkUI
components, decorators, and `struct` declarations. JSON5 manifests and JSON
resource files are supported too.

For code intelligence, the extension runs the native Rust language server in
`hapx` (preview), which provides completion, hover, go-to-definition,
references, rename, diagnostics, quick fixes, formatting, and document or
workspace symbols. Open a project root, a parent workspace containing one, or
a subdirectory, and `hapx` discovers the project from Zed's workspace folders.

## Install

1. [Install `hapx` and a HarmonyOS toolchain](../../README.md#installation) and
   make sure `hapx` is on Zed's `PATH`.
2. In Zed, run **Install Dev Extension** and select `editors/zed-arkts` from this
   repository. See [Zed's local extension guide](https://zed.dev/docs/extensions/developing-extensions#developing-an-extension-locally).
3. Open a HarmonyOS project, a parent workspace containing one, or a
   subdirectory, then open an `.ets` file.

## Settings

Configure these under `lsp.hapx` in Zed's `settings.json`.

| Setting | Description |
| --- | --- |
| `binary.path` | Path to `hapx`. Defaults to `hapx` on `PATH`. |
| `binary.arguments` | Arguments passed to `hapx`. A non-empty list replaces the defaults. |
| `binary.env` | Environment variables for the `hapx` process. |
| `settings.launch.server` | `standalone` (default) or `shared`. |
| `settings.launch.transport` | `ipc` or `tcp` for shared mode. |
| `settings.launch.endpoint` | Shared-host endpoint, such as `unix:/tmp/hapx.sock`. |

If Zed can't find `hapx`, set its path:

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

### Pinning a project

By default, `hapx` discovers projects from the workspace (up to 8 levels deep
and 16 automatic projects). To pin one project, set `binary.arguments` to
`["serve", "lsp", "--experimental", "--project-path", "/path/to/app"]`. The
same setting accepts `--discovery`, `--scan-depth`, and `--max-projects`.

### ArkTS 1.2 (static ETS)

The extension does not choose an `.ets` grammar. A module uses static ETS only
when it is selected: by its project declaration, or for the session by
`--lang ets-static` in `binary.arguments`. The project selects it when every
product that covers the module declares `products[].arkTSVersion: "1.2"` in
`build-profile.json5`. That project declaration is re-read when the manifest
changes, so it needs no restart.

For a session-wide choice, add `--lang` to a **complete** argument list.
`binary.arguments` replaces the defaults rather than extending them:

```json
{
  "lsp": {
    "hapx": {
      "binary": {
        "arguments": ["serve", "lsp", "--experimental", "--lang", "ets-static"]
      }
    }
  }
}
```

`--lang ets-static` selects the static grammar and `--lang arkts` restores
ordinary ArkTS 1.1. The flag never changes `.ts`, `.d.ts` or `.js` parsing.
Because the choice is fixed at startup, restart the language server after
editing `binary.arguments`. In shared mode, include `--shared` (and any
`--transport`/`--endpoint`) in the same list so the bridge forwards the grammar
to the host.

The equivalent wire option for another LSP client is
`initializationOptions.hapx.languageMode` (`"arkts"` or `"ets-static"`). A
`--lang` in `binary.arguments` wins over the client value.

### Shared host

Set `settings.launch.server` to `shared` and start `hapx serve lsp-host` before
opening the project. The host and the extension must resolve to the same
endpoint. Set `transport` to use its default address or `endpoint` to specify
one; if both are set, the transport must match the endpoint scheme. The shared
host is a preview and serves a subset of methods.
