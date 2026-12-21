# C4 — OXK format/lint evaluation

**Decision: do not integrate OXK formatting, and do not start a lint pilot in
this batch.** HAPX keeps its native formatter and its existing Code Linter
path. A future **lint-only** evaluation is the only plausible OXK use, and it
should wait for the upstream gaps recorded below.

This is the C4 record requested by
[issue #9](https://github.com/ockhamliu/hapx/issues/9). The evaluation is
independent of C1–C3: it uses ordinary ArkTS 1.1 `.ets` inputs and does not
select the static-ETS mode.

## Pinned inputs

| Input | Pin |
| --- | --- |
| HAPX baseline | `bffd4d9` (this worktree) |
| OXK package | `@ohos-rs/oxk@0.10.0` |
| OXK npm `gitHead` | [`776f0c9`](https://github.com/ohos-rs/oxc-ark/tree/776f0c939ef02b2eb5b9c1da3606a967a1c29b8f) |
| OXK tarball | `sha256:929c142ff69217971b15a8c136147358a7cd9ee4446ef884018b0ceba9200677` |
| OXK npm integrity | `sha512-N1L4uKjMdxkZTGKPQksGS+5zFwP+c4s6D/cf8rM4/e1yVPxatFU65t2V8VjTtESzZGuEJ8HOywYEsi43K0xNTw==` |
| OXK OXC fork | `1526b2c` (OXC 0.159.0); the oxk-zed baseline's `Cargo.lock` pins the same revision |
| oxk-zed baseline | `177d6cc` |
| Format corpus | DevEco Studio `26.0.0.851` ArkTS fixtures under `crates/format/tests/fixtures/deveco/26.0.0.851` |

Environment used for the recorded runs: macOS arm64, Node `v24.22.0`, Rust
`1.95.0` (the repository's `rust-toolchain.toml` channel; `rustc 1.95.0
(59807616e 2026-04-14)`), HAPX debug build `0.0.1-alpha.2`. The npm package is
pinned by version and integrity; the native optional package used here was
`@ohos-rs/oxk-darwin-arm64@0.10.0`
(`sha256:9128e3a6996be21e031a758b5d7a6854b1d83bb388010cb4be15694533842148`).

`v0.3.0` is the newest GitHub release, but it has no `lint` command. `0.10.0`
is the newest npm release and includes the ArkTS lint rules and
`--lang ets-static`; its npm metadata points at `776f0c9`. There is no GitHub
tag or release for `0.10.0`, which is itself a reproducibility caveat.

## What was run

The shared corpus contains 22 ArkTS cases: 19 that format successfully, 2
malformed inputs that must be refused, and 1 empty file. Two runs are recorded
for every case:

1. OXK defaults;
2. OXK with flags chosen to approximate HAPX's layout: 2 spaces, 120 columns,
   LF, single quotes, no trailing commas, semicolons `as-needed`, bracket
   spacing. HAPX itself preserves the source's quote spelling, semicolons,
   line endings and final-newline state; flags cannot align those.

Each result is compared with HAPX's output and the committed DevEco
expectation. The harness also probes a mixed-quote fixture, a batch containing
one valid and one malformed file, lint diagnostics, lint fixes, and the LSP
formatting path. `run.py` and `lsp_probe.py` are the runnable records;
`package-lock.json` pins the npm dependency graph.

### Formatting results

| Measurement | OXK defaults | OXK aligned |
| --- | ---: | ---: |
| Output equals HAPX (all 22 cases) | 3/22 | 8/22 |
| Output equals HAPX (19 formatted cases) | 0/19 | 5/19 |
| Semicolons unchanged from input | 0/19 | 13/19 |
| Final-newline presence unchanged | 18/19 | 18/19 |
| Line-ending style unchanged | 18/19 | 18/19 |
| BOM unchanged | 19/19 | 19/19 |
| Idempotent second pass | 19/19 | not applicable |
| HAPX re-parses the output | — | 19/19 |

The “3/22” and “8/22” counts include the empty file and the two refused files,
which are unchanged. Among files OXK actually rewrites, the aligned output
matches HAPX on 5/19; the default output matches on none.

HAPX matched the committed expectation on all 22 cases. That includes the two
malformed inputs, where HAPX writes nothing and the expected bytes are the
original input.

#### Why the remaining differences matter

The differences are not only layout preferences. They touch HAPX's documented
formatter contract:

* [HAPX preserves semicolons exactly and never inserts or removes one](https://github.com/ockhamliu/hapx/blob/bffd4d9/crates/arkts/format/src/lib.rs#L38).
  OXK's default output changed semicolons in 19/19 rewritten files; even with
  `--semicolons as-needed` it changed 6/19. Examples:
  * `@State count: number = 0` became `@State count: number = 0;`
    (`success_arkui`);
  * `break;` became `break` (`success_control_flow`);
  * `const value = 1;` became `const value = 1` (`safety_asi`).
* [HAPX preserves the input's significant-token fingerprint, including
  spelling](https://github.com/ockhamliu/hapx/blob/bffd4d9/crates/arkts/format/src/lib.rs#L22).
  OXK normalizes quote style. With aligned `--quote-style single`, the
  mixed-quote fixture changed `const b = "double"` to
  `const b = 'double'`; with defaults it converted `const a = 'single'` to
  double quotes and kept the single-quoted string that contains double quotes.
* [HAPX preserves CRLF, BOM and the absence of a final newline from the source](https://github.com/ockhamliu/hapx/blob/bffd4d9/crates/arkts/format/src/lib.rs#L74).
  OXK has a global `endOfLine` (`lf`/`crlf`/`cr`; `"auto"` is explicitly
  unsupported) and a global `insertFinalNewline`. The CRLF fixture became LF
  with the aligned LF flag; a no-final-newline fixture gained a newline with both runs.
  A `.oxfmtrc` test confirmed that setting `"endOfLine": "crlf"` converts LF
  files too, and `"insertFinalNewline": false` removes the newline from files
  that had one. There is no per-file preservation.
* [HAPX preserves ASI-sensitive line breaks](https://github.com/ockhamliu/hapx/blob/bffd4d9/crates/arkts/format/src/lib.rs#L26).
  `return` followed by a newline stayed a line break in HAPX. OXK's default
  rewrote it as `return;` plus a following statement; the aligned
  `as-needed` mode kept the break but removed the unrelated semicolon above it.
  The semantics were unchanged in this fixture, but the token stream was not.
* HAPX formats blank-line grouping and chain breaking to its corpus, and keeps
  a one-member interface inline. OXK produced different layouts even with
  aligned options (`success_dts` expands the interface; `success_long_line`
  breaks an additional chain segment; `success_declaration` drops blank lines).
  These are legitimate style differences, but they mean an opt-in OXK formatter
  would produce a second, incompatible style.

#### Batch safety

With one valid and one malformed file in the same invocation:

| Tool | Exit | Valid file | Malformed file |
| --- | ---: | --- | --- |
| OXK `format` | 1 | **written** (`const a = 1;`) | left untouched |
| HAPX `fmt` | 1 | not written (`const a=1`) | left untouched |

OXK formats files concurrently and writes each result as it completes; the
source aborts remaining tasks when a parse error arrives but does not roll
back completed writes (oxc-ark@776f0c9: `crates/oxk/src/format/mod.rs`). HAPX validates every
candidate before the first write and uses atomic replacement
(`crates/hapx/src/fmt/mod.rs`). A formatting command that leaves a partially
formatted tree on failure is not acceptable as a drop-in `hapx fmt` backend.

#### CLI and editor behavior

* `oxk format` has no `--check`/dry-run/`--list-different` mode. It rewrites in
  place and prints `Formatted: ...`; malformed files are reported but do not
  prevent other files from being written.
* `hapx fmt` supports `--check` and `--list-different`, validates the whole
  plan before writing, and preserves source line endings/final-newline state.
* The OXK LSP server advertises `documentFormattingProvider` but not
  `documentRangeFormattingProvider`. HAPX advertises both.
* On the shared `success_arkui` fixture, the same `textDocument/formatting`
  request produced:

| Server | Edit | Output | Matches DevEco expectation |
| --- | ---: | ---: | --- |
| HAPX `serve lsp --experimental` | 1 | 505 bytes | yes (`54daa…`) |
| OXK `format --lsp` | 1 | 587 bytes | no (`82fd6…`) |

The wire-level probe is intentional: the pinned oxk-zed extension launches
`oxk format --lsp` and `oxk lint --lsp` as two separate servers
(oxk-zed@177d6cc: `src/lib.rs`), while the HAPX extension launches one
`hapx serve lsp --experimental` server and delegates formatting to it. The Zed
UI itself was not run in this environment; the protocol path that Zed uses was.

### Lint results

The pinned package's `configuration_schema.json` and source register **78**
ArkTS migration/API rules. Of those, **22 are registered with
`ArktsCheck::Noop`** in oxc-ark@776f0c9: `crates/lint/src/arkts.rs`; enabling them produces no
ArkTS diagnostic. The remaining 56 have an implementation, some conservative.
All ArkTS diagnostics are emitted with `fixes: None`, so `oxk lint --fix` cannot
migrate an ArkTS violation. OXK's core oxlint rules do have fixes; that is a
different rule set. `oxk lint --rules` lists 872 core rules (111 enabled by
default) but does not enumerate the virtual `arkts` plugin; the 78 names above
come from the shipped schema.

Observed on the committed `migration.ets` fixture:

* 14 diagnostics: 7 core `no-unused-vars` warnings and 7 ArkTS errors/warnings
  (`no-symbol`, `no-var`, `no-any-unknown`, `no-as-const`);
* `arkts(no-as-const)` is reported **twice at the same span** (source has both
  a generic `Expression::TSAsExpression` check and a
  `visit_ts_as_expression` check);
* `oxk lint --fix` changed nothing (the file hash was identical before and
  after), consistent with `fixes: None`;
* with no `.oxlintrc`, the same file produced 0 ArkTS diagnostics and 96 core
  rules. The ArkTS plugin rules must be enabled explicitly.

A separate manual probe on a file with `var old = 1`, `Symbol('id')` and
`debugger;` showed the same boundary: `--fix` changed nothing,
`--fix-suggestions` removed the `debugger;` statement (a semantic change), and
`--fix-dangerously` removed the two declarations. None of these is an ArkTS
migration fixer.

`system-api-version` behavior (the harness runs `system_api.ets` for the
default import, `system_api_named.ets` for the named import, and
`system_api_module.ets` for the module import):

| Input | `minApiVersion` | Result |
| --- | ---: | --- |
| `import promptAction from '@ohos.promptAction'` + `openCustomDialog` (member API 11) | 9 | reports `@ohos.promptAction.openCustomDialog` |
| `import { promptAction } from '@ohos.promptAction'` + the same call | 9 | **no diagnostic**; the key is built as `@ohos.promptAction.promptAction.openCustomDialog` |
| `import screenshot from '@ohos.screenshot'` (API 12) | 11 | reports `arkts(system-api-version)` |
| the same import | 12 | no diagnostic |

The default import's member key is checked correctly. The defect is narrower:
for a named import, the collector stores `module = @ohos.promptAction` and
`imported = promptAction`, then appends both, producing
`@ohos.promptAction.promptAction.openCustomDialog`, which is not in the table.
(oxc-ark@776f0c9: `crates/lint/src/arkts.rs`,
`collect_system_api_import_declaration`.) With the local override in
`fixtures/lint/oxlintrc-system-named-key.json` (`since: 12`), the named-import
fixture reports the doubled key at `minApiVersion: 9`, confirming the
construction; the built-in table has only the correct key.

The rule table is large (82,846 SDK entries), but named-import coverage is not
the same as API-usage coverage.

Two more limits are deliberate in the product but matter for a pilot:

* ArkTS rules run only for `.ets`; passing `.ts` produced only core oxlint
  diagnostics.
* The npm CLI embeds the oxlint JavaScript runtime for `.oxlintrc.json[c]`,
  `oxlint.config.ts`, plugins and globals; the cargo CLI is a pure-Rust runner
  with only JSON/JSONC config. A pilot has to choose and document one runtime.

#### The 22 no-op rules

`unique-names`, `no-structural-typing`, `no-inferred-generic-params`,
`no-untyped-obj-literals`, `no-obj-literals-as-types`,
`no-noninferrable-arr-literals`, `implements-only-iface`,
`no-method-reassignment`, `no-polymorphic-unops`, `instanceof-ref-types`,
`no-types-in-catch`, `no-extend-same-prop`, `no-decl-merging`,
`extends-only-class`, `no-enum-mixed-types`, `no-enum-merging`,
`no-ns-as-obj`, `no-ns-statements`, `no-func-props`, `no-ts-deps`,
`no-classes-as-obj`, `limited-esobj`.

The `noop.ets` probe enables `unique-names` and `no-decl-merging`; it produces
only the core parser's redeclaration error, not an `arkts(...)` diagnostic.

### Configuration comparison

| Area | OXK 0.10.0 | HAPX |
| --- | --- | --- |
| Formatter style | `.oxfmtrc.json`/`.jsonc` discovered upward, `--config`, `.editorconfig`, per-file `overrides`/`associations`, ignore patterns | fixed corpus layout defaults; source token/semicolon/newline state preserved; no style-file discovery and no `--config` |
| Semicolons/quotes | configurable global policy; normalizes tokens | preserved from the source |
| Line endings/final newline | global `endOfLine` (`lf`/`crlf`/`cr`) / `insertFinalNewline`; `"auto"` unsupported | per-source CRLF/LF and final-newline presence |
| Lint config | `.oxlintrc.json`/`.jsonc`, npm-only `oxlint.config.ts`, built-in plugins, JS plugins, globals, `--tsconfig` | `code-linter.json5` and the selected DevEco/Command Line Tools toolchain |
| Lint fixes | oxlint fix levels; ArkTS rules have no fixes | delegated to Code Linter |
| Check mode | none for format | `--check`, `--list-different` |
| Project range | path/glob selection; excludes and ignore files | project/module/`--all`/explicit paths, `.gitignore` and hard excludes |

OXK's formatter defaults are Prettier-like: 2 spaces, 100 columns, double
quotes, semicolons, trailing commas `all`, bracket spacing, LF, final newline.
HAPX's fixed layout defaults are 2 spaces and 120 columns; token spelling,
semicolons, line endings and final-newline state come from the source.
“Aligned” above means OXK was configured toward HAPX's layout; it cannot be
configured to preserve semicolons, quote spelling, or per-file newline state.

### Reproducibility

What is reproducible:

* HAPX builds from the git baseline and `Cargo.lock`; `cargo build -p hapx` and
  the formatter contract/safety tests are the local checks.
* OXK's npm package is exact-versioned with an integrity hash; the lockfile in
  this directory pins the dependency graph.
* OXK's second pass was byte-identical on all 19 successfully formatted cases.
* The harness records source/output SHA-256 values, so a future run can detect
  drift.

What is not yet reproducible enough for a product integration:

* The OXK version with lint (`0.10.0`) is npm-only; the GitHub release/tag
  series stops at `v0.3.0`, which is format-only.
* oxk-zed asks npm for the **latest** `@ohos-rs/oxk` and installs it when the
  installed version differs (oxk-zed@177d6cc: `src/lib.rs`, `ensure_npm_package`). That makes the
  editor behavior float independently of the HAPX revision.
* The npm CLI and cargo CLI have different config/plugin capabilities, and the
  native binary is a per-platform optional package. Only macOS arm64 was
  tested here.
* HAPX's Zed extension does not auto-download a server; it uses `hapx` on
  `PATH` (or an explicit `binary.path`), so its version is the user's pinned
  install.

## Decision

**Formatting: no.** OXK cannot be used as a formatter backend without weakening
the guarantees HAPX already tests: token preservation, semicolon preservation,
per-source line endings/final newline, whole-plan validation and atomic writes.
Running OXK first and then HAPX's validator would reject many of the outputs
above (or force a second normalization pass whose result is no longer OXK's
format), so the integration would not preserve the value it is meant to add.

**Lint: not now.** The 56 implemented ArkTS rules and the API version table are
real value, and a lint-only path would avoid the formatter conflict. But the
current package is not a safe drop-in:

* 22 advertised rules are no-ops;
* ArkTS rules are off unless a project opts in, and there is no recommended
  ArkTS preset;
* ArkTS rules have no fixes, and the available dangerous/suggestion modes can
  remove code;
* duplicate diagnostics and the named-import API-key defect need upstream
  fixes;
* the feature duplicates the official Code Linter path that `hapx lint`
  already owns, so a pilot needs a clear product boundary and a second
  configuration surface;
* the Zed path floats on npm `latest` and cannot be pinned by this repository.

A future lint-only evaluation is justified if upstream:

1. marks no-op rules honestly or implements them;
2. fixes duplicate spans and named-import `system-api-version` keys;
3. offers a documented recommended ArkTS rule set and safe migration fixes;
4. ships a tagged, immutable version that the Zed extension can pin; and
5. keeps the formatter out of the HAPX contract entirely.

## Reproduction

From the repository root:

```sh
cargo build -p hapx

cd docs/issue9/c4-oxk
npm ci --ignore-scripts
cd ../..

cargo test -p arkts-format --test format_contract --test safety

HAPX_BIN=target/debug/hapx python3 docs/issue9/c4-oxk/run.py
HAPX_BIN=target/debug/hapx python3 docs/issue9/c4-oxk/lsp_probe.py
```

`run.py` writes `docs/issue9/c4-oxk/out/report.json` and `summary.md`;
`lsp_probe.py` writes `out/lsp-report.json`. `out/` and `node_modules/` are
gitignored. `HAPX_BIN` and `OXK_CLI` may be set to other builds; the script
refuses an OXK version other than the one declared in `package.json`.

The commands above are the ones used for the recorded results. HAPX was built
with `cargo build -p hapx`; the formatter contract/safety tests reported 26 and
11 passing tests. `npm ci --ignore-scripts` installed the pinned package, and
`oxk --version` reported `v0.10.0`.

## Unresolved differences and limits

* OXK and HAPX layout rules differ on chain breaking, blank-line grouping and
  one-member interface expansion. These are style differences, not safety
  failures, but they prevent byte-for-byte replacement.
* OXK's aligned output is 5/19 exact versus HAPX; the remaining 14 differ for
  layout, semicolons, or both. The harness keeps the first 18 diff lines per
  case in `out/report.json`.
* OXK has no range formatting and no format check mode.
* The 22 no-op rules and the named-import API-key defect are source/behavior
  findings at `0.10.0`; they may change upstream.
* Static ETS (`--lang ets-static`) is present in OXK but was not evaluated
  here; C1–C3 own the static syntax work.
* Zed UI behavior was not exercised. The LSP wire behavior and the pinned
  extension's launch code were.
* Only macOS arm64 with Node 24 was tested; Linux, Windows and other Node
  versions are unverified.
* No product code or dependency was changed by C4; this is an evaluation
  record. The HAPX formatter and its guarantees are untouched.
