---
name: hapx
description: Develop HarmonyOS (鸿蒙) apps with hapx and look up HarmonyOS, ArkTS, and ArkUI documentation. Use for HarmonyOS project creation, checking, building, device/UI operations, and DevEco toolchain or emulator setup; not generic Android, TypeScript, or web development.
---

Use the installed CLI as the command contract. `-h` lists the common options;
`--help` adds advanced network/performance flags and their limits. Help is
grouped by purpose (engineering selection, dependency preparation, device and
run, output control, project and toolchain, network, performance, plus a
command-specific scope group such as `check`'s analysis scope) and is
read-only. Do not assume planned commands exist.

Run project commands from the intended project/module directory, or use `hapx -C /path/to/project build`. A module directory scopes module selection. Discover available targets before guessing names.

| Task | Start here |
| --- | --- |
| Create an app | `hapx template list`, then `hapx new --help`. |
| Check ArkTS / lint | `hapx check` for native diagnostics; `hapx lint` for the toolchain Code Linter. The native check covers the implemented stages; it is not complete language equivalence or build validation. |
| Build / deploy / launch | `hapx build`, `hapx install`, `hapx run`. Install/run build by default and accept `--skip-build` to deploy existing artifacts; `run` also accepts `--reinstall` (best-effort uninstall first) and `--follow` (`hilog` after start). Select ambiguous modules/Abilities explicitly: `hapx run --modules entry --ability EntryAbility`. |
| Devices / UI | `hapx device list`, `hapx ui layout --depth 3`, `hapx ui screenshot`. Inspect before acting; select the device when multiple are connected. |
| Toolchains | `hapx toolchain current`, `hapx toolchain list`, `hapx toolchain --help`. Automatic discovery is temporary. |
| Emulators | `hapx emulator list`, then `hapx emulator --help` for images and lifecycle/actions. |
| Logs / hdc | `hapx run --follow` for app logs; `hapx exec hdc shell hilog` for device logs. The former log subcommand is removed. |
| Language server | `hapx serve lsp --help`: DevEco by default; `--experimental` selects native. `hapx serve lsp --experimental --shared` bridges stdio to an already-running `hapx serve lsp-host`; it never starts the host. |
| API / configuration docs | `hapx doc search app.json5 --limit 5`. Read [references/docs.md](references/docs.md) for retrieval/navigation or refresh. |

Device and emulator operations (`device`, `emulator`, `ui`, `install`, `run`,
and `exec hdc`) may not work correctly inside the sandbox, so run them outside
it and report failures instead of treating them as an empty list.

`--product`, `--modules` and `--build-mode` are one shared selection across
`build`, `sync`, `check`, `install` and `run`, with the same defaults
(`default`, `debug`) and completion. `install`/`run` add deployment inference:
deployable modules are `entry`/`feature`/`shared`, and `run` needs exactly one
UIAbility unless `--modules`/`--ability` disambiguates. `--registry` belongs to
dependency preparation and is refused by `hapx check`.

Prefer compact human-readable output, bounded depth/results, and relevant sections. Use `--json` or `--jq` for structured fields and `--verbose` to diagnose tool resolution/external failures. Report non-zero statuses.

Inspect components with `hapx toolchain component list --toolchain NAME` or `hapx toolchain component view jre --toolchain NAME`. Component commands require explicit `--toolchain` with an exact registered name (or the configured `default` alias), not a prefix. Component `link` associates an external JRE; `unlink` removes only the managed component link.

Toolchain unlink removes managed links, not external DevEco installations. Check targets before cleanup, uninstall, reset, or emulator data removal.
