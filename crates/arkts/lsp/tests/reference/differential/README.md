# HAPX syntax and mixed-project baselines

This directory holds offline baselines for HAPX's syntax, module-fact and
cross-file analysis behavior. The tests read the committed manifests, fixture
bytes and JSON baselines, run HAPX over them, and compare exact observable
answers. No external executable, network access or installed toolchain is
needed.

## Layout

- `syntax_cases.json` — 16 positive and negative TS, `.d.ts`, ETS and
  package-form parser inputs.
- `syntax_baseline.json` — for every case, the exact HAPX diagnostic count,
  kind, byte range and message, plus the normalized module facts. Clean cases
  carry empty diagnostic arrays, so a new or removed diagnostic is a baseline
  change rather than an untested regression.
- `mixed_project_cases.json` — the `.ets` → `.ts` barrel → `.d.ts` fixture and
  the definition, completion and hover queries.
- `mixed_project_baseline.json` — exact HAPX observations for the initial
  project and after the dependency file is edited: diagnostics by file,
  definition URI/range, member completion names and hover type headlines.
- `tests/fixtures/differential/` — the committed mixed project and its edited
  dependency overlay.

The syntax and mixed baselines are bound to the exact case-manifest bytes. The
mixed baseline also records a SHA-256 for every fixture file, so changing a
fixture requires re-recording the observations deliberately.

## Mixed-project behavior

The page imports type-only bindings through a barrel that re-exports and aliases
`.d.ts` declarations. The initial baseline records `label`/`value` member
completion and the optional `sampleLabel` type. Overwriting the dependency with
the edited `.d.ts` adds a required `label` and optional `tag`; the edited
baseline must then record `label`/`tag`/`value` completion. The test re-runs the
initial observations against the captured pre-edit snapshot after the edit to
prove the snapshot did not change underneath it.

## Current limits pinned by the baselines

- A lazy named import is accepted without an imported binding in module facts.
- The package-form probe is parsed with the same ArkTS configuration as ETS and
  reports one lexical diagnostic for the package statement.
- A struct declaration missing its name is recovered with no syntax diagnostic.
- A namespace export reports a malformed-export diagnostic while the indirect
  re-export is still recorded.
- Cross-file definitions for an aliased re-export and an imported call fall back
  to the local import-binding token.
- A generic return type stays uninstantiated (`Box<T>`) and inferred-member
  completion is empty.
- Reading an optional property reports `string` where the surrounding access is
  optional.
- Cross-file diagnostics report only the primitive assignment mismatch.

## Commands

Run from `crates/arkts/lsp` (Cargo finds the workspace root from there):

```sh
cargo test -p arkts-lsp --test differential_baseline
cargo fmt --all -- --check
cargo clippy -p arkts-lsp --test differential_baseline -- -D warnings
```

The tests are deterministic and offline. Baseline edits are review events: when
HAPX behavior intentionally changes, update the corresponding JSON rows and the
fixture/manifest hashes together.
