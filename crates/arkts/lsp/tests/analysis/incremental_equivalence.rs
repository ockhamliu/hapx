//! an incrementally edited [`AnalysisHost`] and a **fresh**
//! [`AnalysisHost`] built from the same final file set answer the same
//! semantic questions.
//!
//! The previous evidence was narrower: `incremental_reparse` pins the CST, and
//! `query_cache`/`semantic_reuse` pin cache counters. Neither answers the
//! question this file exists for — after a sequence of edits, does the host
//! that *saw* the edits still answer definition, references, hover and
//! diagnostics exactly like a host that was **cold-started** on the resulting
//! files?
//!
//! # The comparison
//!
//! Every case is a fixed file set plus at least two steps. A step changes the
//! warm host's **own provider** (its in-memory disk) and then notifies the
//! production watcher entry [`AnalysisHost::apply_watched_changes`], which plans
//! the reads, refreshes the parent listing and publishes one
//! [`InputTransaction`]. Deleting a file therefore also removes it from the
//! provider and refreshes the directory that named it: a change that only
//! mutated a string in memory would leave a stale listing behind and prove
//! nothing. After each step:
//!
//! 1. the warm host takes a snapshot, and every file's published text is
//!    asserted to be exactly the case's expected text (the edit really landed,
//!    including the deletion and re-addition cases);
//! 2. `definition`, `references` (declarations included), `hover` and the full
//!    [`CheckProfile::Full`] diagnostics are collected for a fixed probe list;
//! 3. an **independent** host is built from a **fresh** [`MemLoaderIo`] holding
//!    exactly that step's expected files. It shares no input store, no parse
//!    cache and no semantic cache with the warm host — the test asserts the
//!    cache pointers differ and that the cold host really read its own
//!    provider (`provider_files > 0`), so "cold" is measured rather than
//!    assumed. A cold host that quietly answered from the warm host's cache
//!    would make the whole equivalence vacuous;
//! 4. the two projections are compared. The comparison is *differential*, so
//!    the projection itself is anchored by
//!    [`the_projection_keeps_ranges_symbols_and_diagnostic_content`], which
//!    pins one exact location, its exact UTF-16 range, the hover text and a
//!    broken file's diagnostic instead of trusting the two sides to agree.
//!
//! # Normalization is deliberately narrow
//!
//! The only normalizations are the two the issue allows:
//!
//! * the temporary workspace root URI is replaced by `$ROOT`
//!   ([`canonical_uri`]) — both hosts use the same root, so this is an
//!   identity in practice and only makes the projection root-independent;
//! * unordered sets (locations, diagnostics) are sorted, never deduplicated.
//!
//! Ranges are rendered position by position, hover keeps its own range and the
//! symbol text, and diagnostics keep code, severity, message and byte range. A
//! normalizer that dropped ranges would make the two sides agree trivially, so
//! the canary test below pins a range explicitly.
//!
//! # The matrix
//!
//! [`cases`] holds the fixed sequences, each at
//! least two steps. [`the_matrix_covers_every_required_scenario`] is the guard:
//! it counts the matrix per scenario, rejects a duplicate case id, a one-step
//! case, a step that changes nothing, and a scenario with no case. The case
//! ids are stable so a failure names the sequence:
//!
//! `case \`dep-export-rename-then-import\` step 2/3 \`import the new name\`
//! source.../main.ets: probe \`helperByTwo\` at line 0 char 9: references
//! differ — warm: [...], cold: [...]`
//!
//! # Reuse is a separate contract
//!
//! [`an_unrelated_edit_reuses_every_lowered_file`] and
//! [`a_dependency_edit_rebuilds_exactly_the_dependency`] pin the host-owned
//! semantic cache counters without a clock and without a sleep: an edit to a
//! file the answered query never read must not build anything, and a dependency
//! edit rebuilds exactly the dependency. The counters are deterministic; the
//! assertions are deltas on builds plus monotonic hits, so they measure reuse
//! rather than a particular internal hit count.
//!
//! Everything is hermetic: two in-memory providers, no network, no SDK, no
//! user directory, no temporary files on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputTransaction, MemLoaderIo};
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::text::{LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::{position_at, range_of};
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/project";
const ETS: &str = "/project/entry/src/main/ets";
const MAIN: &str = "/project/entry/src/main/ets/main.ets";
const LIB: &str = "/project/entry/src/main/ets/lib.ets";
const OTHER: &str = "/project/entry/src/main/ets/other.ets";
const SHADOW: &str = "/project/entry/src/main/ets/shadow.ets";
const PAGE: &str = "/project/entry/src/main/ets/page.ets";
const TEMP: &str = "/project/entry/src/main/ets/temp.ets";
/// The target of a barrel's `export * from`, absent until one step publishes it.
const DEEP: &str = "/project/entry/src/main/ets/deep.ets";
/// A competing entry file for `./lib`: `.ets` wins while [`LIB`] exists, and
/// this one takes over when it does not.
const LIB_TS: &str = "/project/entry/src/main/ets/lib.ts";
/// An import target that never exists. It is published as **absent** in both
/// hosts, so an unresolved import is answered from inputs instead of turning a
/// caret query into a provider read.
const MISSING: &str = "/project/entry/src/main/ets/missing.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "cold-equivalence".to_string(),
    })
}

// ------------------------------------------------------------ fixture texts

const MAIN_V0: &str =
    "import { helper } from './lib';\n\nexport function main(): number {\n  return helper();\n}\n";
const MAIN_V1: &str = "import { helper } from './lib';\n\nexport function main(): number {\n  return helper() + helper();\n}\n";
const MAIN_V2: &str = "import { helper } from './lib';\n\nexport function run(): number {\n  return helper() + helper();\n}\n";
const MAIN_V3: &str = "import { helper } from './lib';\n\nexport function run(): number {\n  const total = helper() + helper();\n  return total;\n}\n";
const MAIN_V4: &str = "import { helper } from './lib';\n\nexport function main(): number {\n  const helper = 5;\n  return helper;\n}\n";
const MAIN_V5: &str = "import { helper } from './other';\n\nexport function main(): number {\n  return helper();\n}\n";
const MAIN_V6: &str = "import { helper } from './missing';\n\nexport function main(): number {\n  return helper();\n}\n";
const MAIN_V7: &str =
    "import { helper } from './lib';\n\nexport function main(): number {\n  return helper(;\n}\n";
const MAIN_V8: &str = "import { helper } from './lib';\nimport { extra } from './lib';\n\nexport function main(): number {\n  return helper() + extra;\n}\n";
const MAIN_V9: &str = "import { helperByTwo } from './lib';\n\nexport function main(): number {\n  return helperByTwo();\n}\n";
const MAIN_V10: &str = "import { helper } from './lib';\nimport { helper as otherHelper } from './other';\n\nexport function main(): number {\n  return helper() + otherHelper();\n}\n";
const MAIN_TEMP: &str =
    "import { temp } from './temp';\n\nexport function main(): number {\n  return temp;\n}\n";

const LIB_V0: &str = "export function helper(): number {\n  return 1;\n}\n";
const LIB_V1: &str = "export function helper(): number {\n  return 2;\n}\n";
const LIB_V2: &str = "export function helper(): string {\n  return 'one';\n}\n";
const LIB_V3: &str = "export function helperByTwo(): number {\n  return 2;\n}\n";
const LIB_V4: &str =
    "export function helper(): number {\n  return 1;\n}\nexport const extra = 4;\n";
const LIB_V5: &str = "export const helper = 1;\n";
const LIB_V6: &str = "export function helper(): number {\n  return 1;\n";
const LIB_V7: &str = "export function helper(): number { return 1; }\n";

const OTHER_V0: &str =
    "export function helper(): number {\n  return 2;\n}\nexport const otherValue = 3;\n";
const OTHER_V1: &str =
    "export function helper(): number {\n  return 20;\n}\nexport const otherValue = 3;\n";

const SHADOW_V0: &str = "import { helper } from './lib';\n\nexport function pick(): number {\n  const helper = 7;\n  return helper;\n}\n";
const SHADOW_V1: &str = "import { helper } from './lib';\n\nexport function pick(): number {\n  const helper2 = 7;\n  return helper2;\n}\n";
const SHADOW_V2: &str = "import { helper } from './lib';\n\nexport function pick(): number {\n  const before = helper();\n  const helper = 7;\n  return before + helper;\n}\n";
const SHADOW_V3: &str =
    "import { helper } from './lib';\n\nexport function pick(): number {\n  return helper();\n}\n";

/// An astral character and a CJK run **before** two identifiers on the same
/// line: every probe in this file is behind UTF-16 offsets a byte-based
/// implementation gets wrong.
const PAGE_V0: &str = "export function banner(): string {\n  const text: string = '😀 世界'; const label = text;\n  return label;\n}\n";
const PAGE_V1: &str = "export function banner(): string {\n  const text: string = '😀😀 世界'; const label = text;\n  return label;\n}\n";
const PAGE_V2: &str = "export function banner(): string {\n  const text: string = '😀 世界🌏'; const label = text;\n  return label;\n}\n";
const PAGE_V3: &str = "export function banner(): string {\n  const text: string = '😀 世界'; const bannerLabel = text;\n  return bannerLabel;\n}\n";
const PAGE_V4: &str = "export function banner(): string {\n  const text: string = '😀 世界; const label = text;\n  return label;\n}\n";
const PAGE_V5: &str = "export function banner(): string {\n  const text: string = '世界'; const label = text;\n  return label;\n}\n";
const PAGE_V6: &str = "export function banner(): string {\n  const text: string = '😀 世界世界'; const label = text;\n  return label;\n}\n";

/// A barrel that reaches its export through `export * from './deep'`: the
/// dependency is an **export edge**, which an inference follows exactly like an
/// import clause.
const STAR_LIB: &str = "export * from './deep';\n";
const STAR_MAIN: &str =
    "import { thing } from './lib';\n\nexport function use(): number {\n  return thing();\n}\n";
const STAR_DEEP: &str = "export function thing(): number {\n  return 1;\n}\n";
/// The same declaration surface, one different expression: the barrel's
/// consumers keep their answer.
const STAR_DEEP_V1: &str = "export function thing(): number {\n  return 2;\n}\n";

/// The same specifier, a different entry file, a different surface.
const LIB_TS_V0: &str = "export function helper(): string {\n  return 'a';\n}\n";

const TEMP_V0: &str = "export const temp = 1;\n";
const TEMP_V1: &str = "export const temp = 2;\n";

/// The `import lazy` sequence: one page whose clause shape changes between
/// named, aliased, default, default+named and malformed, against one dependency.
const LAZY_PAGE: &str = "/project/entry/src/main/ets/lazy_page.ets";
const LAZY_DEP: &str = "/project/entry/src/main/ets/lazy_dep.ets";
const LAZY_PAGE_V0: &str = "import lazy { helper } from './lazy_dep';\n\nexport function use(): number {\n  return helper();\n}\n";
const LAZY_PAGE_V1: &str = "import lazy { helper as lazyHelper } from './lazy_dep';\n\nexport function use(): number {\n  return lazyHelper();\n}\n";
const LAZY_PAGE_V2: &str =
    "import lazy make from './lazy_dep';\n\nexport function use(): number {\n  return make();\n}\n";
const LAZY_PAGE_V3: &str = "import lazy make, { helper } from './lazy_dep';\n\nexport function use(): number {\n  return make() + helper();\n}\n";
const LAZY_PAGE_V4: &str =
    "import lazy { helper }\n\nexport function use(): number {\n  return helper();\n}\n";
const LAZY_DEP_V0: &str = "export function helper(): number {\n  return 1;\n}\nexport default function make(): number {\n  return 2;\n}\n";

/// A mixed-extension shape: an `.ets` consumer reaches a `.ts` barrel and then
/// a `.d.ts` generic surface. The declaration edit adds a member beside the one
/// the page reads, so the closure is re-read without changing any path in the
/// fixture.
const MIXED_PAGE: &str = "/project/entry/src/main/ets/pages/Mixed.ets";
const MIXED_BARREL: &str = "/project/entry/src/main/ets/lib/barrel.ts";
const MIXED_MODEL: &str = "/project/entry/src/main/ets/lib/model.d.ts";
const MIXED_PAGE_TEXT: &str = "\
import type { Envelope, WrappedEnvelope } from '../lib/barrel';
import { wrap } from '../lib/barrel';

const count: number = 7;
const wrapped = wrap(count);
const direct: Envelope<number> = wrapped;
const aliased: WrappedEnvelope<number> = wrapped;
const payload = wrapped.payload;
const label = wrapped.label;
export const done = payload;
";
const MIXED_BARREL_TEXT: &str = "\
export type { Envelope as WrappedEnvelope } from './model';
export * from './model';
";
const MIXED_MODEL_TEXT: &str = "\
export interface Envelope<T> {
  readonly payload: T;
  label?: string;
}
export type PayloadOf<T> = T extends Envelope<infer Payload> ? Payload : never;
export type OptionalEnvelope<T> = { [K in keyof T]?: T[K] };
export declare function wrap<T>(value: T): Envelope<T>;
";
const MIXED_MODEL_EDITED_TEXT: &str = "\
export interface Envelope<T> {
  readonly payload: T;
  label?: string;
  tag?: string;
}
export type PayloadOf<T> = T extends Envelope<infer Payload> ? Payload : never;
export type OptionalEnvelope<T> = { [K in keyof T]?: T[K] };
export declare function wrap<T>(value: T): Envelope<T>;
";

fn base_files() -> Vec<(&'static str, &'static str)> {
    vec![
        (MAIN, MAIN_V0),
        (LIB, LIB_V0),
        (OTHER, OTHER_V0),
        (SHADOW, SHADOW_V0),
        (PAGE, PAGE_V0),
    ]
}

fn files_with(overrides: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut files = base_files();
    for (path, text) in overrides {
        match files.iter_mut().find(|(candidate, _)| candidate == path) {
            Some(slot) => slot.1 = text,
            None => files.push((path, text)),
        }
    }
    files
}

// ------------------------------------------------------------- the matrix

/// The scenarios names. A case lists every scenario it exercises,
/// so a sequence that changes a dependency export *and* the import that reads
/// it counts in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scenario {
    /// A declaration or use in the file that is being read.
    DeclarationUse,
    /// A dependency's export body, name, kind or type changes.
    DependencyExport,
    /// A same-named declaration shadows an import or another declaration.
    Shadowing,
    /// The module an import clause points at changes.
    ImportTarget,
    /// A file is removed and later published again.
    DeleteReadd,
    /// Valid source becomes broken and is repaired.
    BrokenRecovery,
    /// The last step restores the original text, so answers return to step 1.
    Undo,
}

impl Scenario {
    const ALL: [Scenario; 7] = [
        Scenario::DeclarationUse,
        Scenario::DependencyExport,
        Scenario::Shadowing,
        Scenario::ImportTarget,
        Scenario::DeleteReadd,
        Scenario::BrokenRecovery,
        Scenario::Undo,
    ];
}

#[derive(Debug, Clone, Copy)]
enum Edit {
    Set(&'static str, &'static str),
    Delete(&'static str),
}

fn set(path: &'static str, text: &'static str) -> Edit {
    Edit::Set(path, text)
}

fn delete(path: &'static str) -> Edit {
    Edit::Delete(path)
}

#[derive(Debug)]
struct Step {
    label: &'static str,
    edits: Vec<Edit>,
}

fn step(label: &'static str, edits: Vec<Edit>) -> Step {
    Step { label, edits }
}

#[derive(Debug, Clone, Copy)]
struct Probe {
    path: &'static str,
    needle: &'static str,
    occurrence: usize,
}

const fn probe(path: &'static str, needle: &'static str, occurrence: usize) -> Probe {
    Probe {
        path,
        needle,
        occurrence,
    }
}

/// Every probe a base case asks, one per semantic shape the issue names:
/// a use through an import, a local declaration, the dependency's declaration,
/// a shadowed local binding, the same name exported by another module, and two
/// identifiers behind UTF-16 offsets.
fn base_probes() -> Vec<Probe> {
    vec![
        probe(MAIN, "helper", 1),
        probe(MAIN, "main", 0),
        probe(LIB, "helper", 0),
        probe(SHADOW, "helper", 2),
        probe(OTHER, "helper", 0),
        probe(PAGE, "label", 1),
        probe(PAGE, "text", 0),
    ]
}

fn probes_with(extras: &[Probe]) -> Vec<Probe> {
    let mut probes = base_probes();
    probes.extend_from_slice(extras);
    probes
}

#[derive(Debug)]
struct Case {
    id: &'static str,
    scenarios: &'static [Scenario],
    files: Vec<(&'static str, &'static str)>,
    steps: Vec<Step>,
    probes: Vec<Probe>,
    /// Step whose snapshot is held to the end; the pinned snapshot must keep
    /// answering from its own generation and equal a cold host of that step.
    pin_at: Option<usize>,
    /// The last step restores the first step's file set, so its answers must
    /// equal step 1's answers exactly.
    undo_at_end: bool,
    /// The sequence edits the astral/CJK page fixture.
    utf16: bool,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            id: "decl-add-call-and-rename",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("add a second call", vec![set(MAIN, MAIN_V1)]),
                step("rename the function", vec![set(MAIN, MAIN_V2)]),
                step("bind the sum locally", vec![set(MAIN, MAIN_V3)]),
            ],
            probes: probes_with(&[probe(MAIN, "run", 0), probe(MAIN, "total", 0)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "decl-rename-and-undo",
            scenarios: &[Scenario::DeclarationUse, Scenario::Undo],
            files: base_files(),
            steps: vec![
                step("rename the function", vec![set(MAIN, MAIN_V2)]),
                step("restore the original", vec![set(MAIN, MAIN_V0)]),
            ],
            probes: probes_with(&[probe(MAIN, "run", 0)]),
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
        Case {
            id: "body-edit-keeps-the-surface",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("add a call", vec![set(MAIN, MAIN_V1)]),
                step("bind the sum", vec![set(MAIN, MAIN_V3)]),
                step("drop the binding again", vec![set(MAIN, MAIN_V1)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "local-shadow-replaces-import",
            scenarios: &[Scenario::DeclarationUse, Scenario::Shadowing],
            files: base_files(),
            steps: vec![
                step("declare a local helper", vec![set(MAIN, MAIN_V4)]),
                step("remove the local declaration", vec![set(MAIN, MAIN_V0)]),
            ],
            probes: probes_with(&[probe(MAIN, "helper", 2)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "dep-body-edit",
            scenarios: &[Scenario::DependencyExport],
            files: base_files(),
            steps: vec![
                step("change the dependency body", vec![set(LIB, LIB_V1)]),
                step("restore the dependency", vec![set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "dep-return-type-edit",
            scenarios: &[Scenario::DependencyExport, Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("change the exported return type", vec![set(LIB, LIB_V2)]),
                step("restore the numeric export", vec![set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "mixed-extension-barrel",
            scenarios: &[
                Scenario::DependencyExport,
                Scenario::DeclarationUse,
                Scenario::Undo,
            ],
            files: vec![
                (MIXED_PAGE, MIXED_PAGE_TEXT),
                (MIXED_BARREL, MIXED_BARREL_TEXT),
                (MIXED_MODEL, MIXED_MODEL_TEXT),
            ],
            steps: vec![
                step(
                    "add a declaration member",
                    vec![set(MIXED_MODEL, MIXED_MODEL_EDITED_TEXT)],
                ),
                step(
                    "restore the declaration",
                    vec![set(MIXED_MODEL, MIXED_MODEL_TEXT)],
                ),
            ],
            probes: vec![
                probe(MIXED_PAGE, "payload", 1),
                probe(MIXED_PAGE, "label", 1),
                probe(MIXED_PAGE, "wrap", 1),
                probe(MIXED_BARREL, "WrappedEnvelope", 0),
                probe(MIXED_MODEL, "Envelope", 0),
                probe(MIXED_MODEL, "payload", 0),
            ],
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
        Case {
            id: "dep-export-rename-then-import",
            scenarios: &[
                Scenario::DependencyExport,
                Scenario::ImportTarget,
                Scenario::Undo,
            ],
            files: base_files(),
            steps: vec![
                step("rename the dependency export", vec![set(LIB, LIB_V3)]),
                step("import the new name", vec![set(MAIN, MAIN_V9)]),
                step(
                    "restore both files",
                    vec![set(LIB, LIB_V0), set(MAIN, MAIN_V0)],
                ),
            ],
            probes: probes_with(&[probe(LIB, "helperByTwo", 0), probe(MAIN, "helperByTwo", 0)]),
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
        Case {
            id: "dep-adds-export-then-use",
            scenarios: &[Scenario::DependencyExport, Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("add an export", vec![set(LIB, LIB_V4)]),
                step("import and use it", vec![set(MAIN, MAIN_V8)]),
            ],
            probes: probes_with(&[probe(LIB, "extra", 0), probe(MAIN, "extra", 1)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "dep-function-becomes-const",
            scenarios: &[Scenario::DependencyExport],
            files: base_files(),
            steps: vec![
                step("replace the function with a const", vec![set(LIB, LIB_V5)]),
                step("restore the function", vec![set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "dep-one-line-form",
            scenarios: &[Scenario::DependencyExport],
            files: base_files(),
            steps: vec![
                step(
                    "collapse the dependency onto one line",
                    vec![set(LIB, LIB_V7)],
                ),
                step("restore the multi-line form", vec![set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "import-target-switches",
            scenarios: &[Scenario::ImportTarget],
            files: base_files(),
            steps: vec![
                step(
                    "import the same name from another module",
                    vec![set(MAIN, MAIN_V5)],
                ),
                step(
                    "switch back to the original module",
                    vec![set(MAIN, MAIN_V0)],
                ),
            ],
            probes: probes_with(&[probe(MAIN, "helper", 1)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "import-target-missing-recover",
            scenarios: &[Scenario::ImportTarget, Scenario::BrokenRecovery],
            files: base_files(),
            steps: vec![
                step(
                    "point the import at a missing file",
                    vec![set(MAIN, MAIN_V6)],
                ),
                step("repair the import target", vec![set(MAIN, MAIN_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "import-two-same-named-exports",
            scenarios: &[Scenario::ImportTarget, Scenario::Shadowing],
            files: base_files(),
            steps: vec![
                step("import both same-named exports", vec![set(MAIN, MAIN_V10)]),
                step("drop the second import", vec![set(MAIN, MAIN_V0)]),
            ],
            probes: probes_with(&[probe(MAIN, "otherHelper", 1)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "shadow-declared-after-use",
            scenarios: &[Scenario::Shadowing, Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step(
                    "declare the local after its use",
                    vec![set(SHADOW, SHADOW_V2)],
                ),
                step("remove the shadow", vec![set(SHADOW, SHADOW_V3)]),
                step("restore the shadow", vec![set(SHADOW, SHADOW_V0)]),
            ],
            probes: probes_with(&[probe(SHADOW, "helper", 3)]),
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
        Case {
            id: "shadow-local-renamed",
            scenarios: &[Scenario::Shadowing],
            files: base_files(),
            steps: vec![
                step("rename the local binding", vec![set(SHADOW, SHADOW_V1)]),
                step("remove the local binding", vec![set(SHADOW, SHADOW_V3)]),
                step("restore the local binding", vec![set(SHADOW, SHADOW_V1)]),
            ],
            probes: probes_with(&[probe(SHADOW, "helper2", 1)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "shadow-local-removed-then-restored",
            scenarios: &[Scenario::Shadowing, Scenario::Undo],
            files: base_files(),
            steps: vec![
                step("remove the local binding", vec![set(SHADOW, SHADOW_V3)]),
                step("restore the original shadow", vec![set(SHADOW, SHADOW_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
        Case {
            id: "delete-readd-dependency",
            scenarios: &[Scenario::DeleteReadd],
            files: base_files(),
            steps: vec![
                step("delete the dependency", vec![delete(LIB)]),
                step("add it back", vec![set(LIB, LIB_V0)]),
                step("rewrite it after the re-add", vec![set(LIB, LIB_V1)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "export-star-target-arrives",
            scenarios: &[Scenario::ImportTarget],
            files: files_with(&[(MAIN, STAR_MAIN), (LIB, STAR_LIB)]),
            steps: vec![
                step("publish the star target", vec![set(DEEP, STAR_DEEP)]),
                step("rewrite the target's body", vec![set(DEEP, STAR_DEEP_V1)]),
            ],
            probes: vec![probe(MAIN, "thing", 1)],
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "entry-file-replacement",
            scenarios: &[Scenario::ImportTarget],
            files: files_with(&[(LIB_TS, LIB_TS_V0)]),
            steps: vec![
                step("drop the .ets so the .ts wins", vec![delete(LIB)]),
                step("restore the .ets", vec![set(LIB, LIB_V0)]),
            ],
            probes: vec![probe(MAIN, "helper", 1)],
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "delete-readd-imported-file",
            scenarios: &[Scenario::DeleteReadd],
            files: files_with(&[(MAIN, MAIN_TEMP), (TEMP, TEMP_V0)]),
            steps: vec![
                step("delete the imported file", vec![delete(TEMP)]),
                step("add it back with new content", vec![set(TEMP, TEMP_V1)]),
                step(
                    "delete and re-add in one transaction",
                    vec![delete(TEMP), set(TEMP, TEMP_V0)],
                ),
            ],
            probes: probes_with(&[probe(TEMP, "temp", 0)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "delete-readd-unrelated",
            scenarios: &[Scenario::DeleteReadd],
            files: base_files(),
            steps: vec![
                step("delete an unrelated file", vec![delete(OTHER)]),
                step("add a changed copy back", vec![set(OTHER, OTHER_V1)]),
                step("restore it", vec![set(OTHER, OTHER_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "broken-main-recovers",
            scenarios: &[Scenario::BrokenRecovery],
            files: base_files(),
            steps: vec![
                step("break the call expression", vec![set(MAIN, MAIN_V7)]),
                step("repair the file", vec![set(MAIN, MAIN_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "broken-lib-recovers",
            scenarios: &[Scenario::BrokenRecovery, Scenario::DependencyExport],
            files: base_files(),
            steps: vec![
                step("leave the dependency unclosed", vec![set(LIB, LIB_V6)]),
                step("close the dependency again", vec![set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "broken-page-string-recovers",
            scenarios: &[Scenario::BrokenRecovery],
            files: base_files(),
            steps: vec![
                step(
                    "open the string that holds an astral character",
                    vec![set(PAGE, PAGE_V4)],
                ),
                step("repair the page", vec![set(PAGE, PAGE_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: true,
        },
        Case {
            id: "undo-multi-file",
            scenarios: &[Scenario::Undo, Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step(
                    "edit the use and the dependency",
                    vec![set(MAIN, MAIN_V1), set(LIB, LIB_V1)],
                ),
                step(
                    "edit both again",
                    vec![set(MAIN, MAIN_V3), set(LIB, LIB_V4)],
                ),
                step(
                    "restore both originals",
                    vec![set(MAIN, MAIN_V0), set(LIB, LIB_V0)],
                ),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
        Case {
            id: "utf16-add-emoji",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step(
                    "add an emoji before the identifiers",
                    vec![set(PAGE, PAGE_V1)],
                ),
                step("remove it again", vec![set(PAGE, PAGE_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: true,
        },
        Case {
            id: "utf16-insert-astral-at-end",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("append an astral character", vec![set(PAGE, PAGE_V2)]),
                step("restore the page", vec![set(PAGE, PAGE_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: true,
        },
        Case {
            id: "utf16-rename-after-astral",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step(
                    "rename the identifier behind the astral string",
                    vec![set(PAGE, PAGE_V3)],
                ),
                step("restore the identifier", vec![set(PAGE, PAGE_V0)]),
            ],
            probes: probes_with(&[probe(PAGE, "bannerLabel", 0), probe(PAGE, "bannerLabel", 1)]),
            pin_at: None,
            undo_at_end: false,
            utf16: true,
        },
        Case {
            id: "utf16-remove-emoji",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("remove the astral character", vec![set(PAGE, PAGE_V5)]),
                step("put it back", vec![set(PAGE, PAGE_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: true,
        },
        Case {
            id: "utf16-widen-cjk",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("widen the CJK run", vec![set(PAGE, PAGE_V6)]),
                step("narrow it again", vec![set(PAGE, PAGE_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: false,
            utf16: true,
        },
        Case {
            id: "utf16-with-dependency-edit",
            scenarios: &[Scenario::DependencyExport, Scenario::Undo],
            files: base_files(),
            steps: vec![
                step(
                    "edit the astral page and the dependency",
                    vec![set(PAGE, PAGE_V1), set(LIB, LIB_V1)],
                ),
                step("restore both", vec![set(PAGE, PAGE_V0), set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: None,
            undo_at_end: true,
            utf16: true,
        },
        Case {
            id: "old-snapshot-across-dependency-edits",
            scenarios: &[Scenario::DependencyExport],
            files: base_files(),
            steps: vec![
                step("change the dependency body", vec![set(LIB, LIB_V1)]),
                step("change the dependency type", vec![set(LIB, LIB_V2)]),
                step("restore the dependency", vec![set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: Some(0),
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "old-snapshot-across-delete",
            scenarios: &[Scenario::DeleteReadd],
            files: base_files(),
            steps: vec![
                step("delete the dependency", vec![delete(LIB)]),
                step("add the dependency back", vec![set(LIB, LIB_V0)]),
            ],
            probes: base_probes(),
            pin_at: Some(0),
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "old-snapshot-across-rename",
            scenarios: &[Scenario::DeclarationUse],
            files: base_files(),
            steps: vec![
                step("rename the function", vec![set(MAIN, MAIN_V2)]),
                step("bind the sum locally", vec![set(MAIN, MAIN_V3)]),
                step("restore the original", vec![set(MAIN, MAIN_V0)]),
            ],
            probes: probes_with(&[probe(MAIN, "run", 0), probe(MAIN, "total", 0)]),
            pin_at: Some(0),
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "old-snapshot-across-break",
            scenarios: &[Scenario::BrokenRecovery],
            files: base_files(),
            steps: vec![
                step("break the call expression", vec![set(MAIN, MAIN_V7)]),
                step("repair the file", vec![set(MAIN, MAIN_V0)]),
            ],
            probes: base_probes(),
            pin_at: Some(0),
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "import-aliased-two-modules",
            scenarios: &[Scenario::ImportTarget, Scenario::Shadowing],
            files: base_files(),
            steps: vec![
                step("import both modules", vec![set(MAIN, MAIN_V10)]),
                step("drop one alias", vec![set(MAIN, MAIN_V0)]),
                step("import both again", vec![set(MAIN, MAIN_V10)]),
            ],
            probes: probes_with(&[probe(MAIN, "otherHelper", 1)]),
            pin_at: None,
            undo_at_end: false,
            utf16: false,
        },
        Case {
            id: "dep-extra-then-undo",
            scenarios: &[
                Scenario::DependencyExport,
                Scenario::ImportTarget,
                Scenario::Undo,
            ],
            files: base_files(),
            steps: vec![
                step(
                    "add an export and use it",
                    vec![set(LIB, LIB_V4), set(MAIN, MAIN_V8)],
                ),
                step(
                    "restore both files",
                    vec![set(LIB, LIB_V0), set(MAIN, MAIN_V0)],
                ),
            ],
            probes: probes_with(&[probe(LIB, "extra", 0), probe(MAIN, "extra", 1)]),
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
        Case {
            id: "lazy-import-shapes-and-malformed-clause",
            scenarios: &[
                Scenario::DeclarationUse,
                Scenario::ImportTarget,
                Scenario::BrokenRecovery,
                Scenario::Undo,
            ],
            files: files_with(&[(LAZY_PAGE, LAZY_PAGE_V0), (LAZY_DEP, LAZY_DEP_V0)]),
            steps: vec![
                step(
                    "alias the lazy named import",
                    vec![set(LAZY_PAGE, LAZY_PAGE_V1)],
                ),
                step(
                    "use the lazy default import",
                    vec![set(LAZY_PAGE, LAZY_PAGE_V2)],
                ),
                step(
                    "use a lazy default and named import",
                    vec![set(LAZY_PAGE, LAZY_PAGE_V3)],
                ),
                step("break the lazy clause", vec![set(LAZY_PAGE, LAZY_PAGE_V4)]),
                step(
                    "restore the named lazy import",
                    vec![set(LAZY_PAGE, LAZY_PAGE_V0)],
                ),
            ],
            probes: probes_with(&[
                probe(LAZY_PAGE, "helper", 1),
                probe(LAZY_PAGE, "lazyHelper", 1),
                probe(LAZY_PAGE, "make", 1),
                probe(LAZY_PAGE, "use", 0),
                probe(LAZY_DEP, "helper", 0),
                probe(LAZY_DEP, "make", 0),
            ]),
            pin_at: None,
            undo_at_end: true,
            utf16: false,
        },
    ]
}

/// Every path the case's input set ever mentions, plus the permanently absent
/// import target. Both hosts publish an absence for any of these paths that is
/// not in the step's expected set, so the two input stores describe the same
/// final file set and an unresolved import never turns into a provider read.
fn known_paths(case: &Case) -> BTreeSet<&'static str> {
    let mut known: BTreeSet<&'static str> = case.files.iter().map(|(path, _)| *path).collect();
    for step in &case.steps {
        for edit in &step.edits {
            match edit {
                Edit::Set(path, _) | Edit::Delete(path) => {
                    known.insert(path);
                }
            }
        }
    }
    known.insert(MISSING);
    known
}

fn expected_after(
    files: &[(&'static str, &'static str)],
    edits: &[Edit],
) -> BTreeMap<&'static str, &'static str> {
    let mut expected: BTreeMap<&'static str, &'static str> = files.iter().copied().collect();
    for edit in edits {
        match edit {
            Edit::Set(path, text) => {
                expected.insert(path, text);
            }
            Edit::Delete(path) => {
                expected.remove(path);
            }
        }
    }
    expected
}

// ------------------------------------------------------------ the projection

/// One probe resolved against one text: the position is what both hosts are
/// asked about, so the comparison is asked at the *same* place.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeAnswer {
    path: &'static str,
    needle: &'static str,
    occurrence: usize,
    position: Option<lsp_types::Position>,
    definitions: Vec<String>,
    references: Vec<String>,
    hover: Option<String>,
}

/// Everything observable about one step. `diagnostics` covers every file in the
/// step's expected set, not only the probed ones, so a file the probes never
/// navigate still contributes its full diagnostic content.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pic {
    files: Vec<&'static str>,
    probes: Vec<ProbeAnswer>,
    diagnostics: Vec<(&'static str, Vec<String>)>,
}

/// The temporary workspace root URI, normalized to a stable token.
const ROOT_URI: &str = "file:///project";

/// The only URI normalization: the temporary root becomes `$ROOT`. It is an
/// identity when both hosts share a root (they do), and it is the *only* text
/// rewrite the comparison performs.
fn canonical_uri(value: &str) -> String {
    value.replace(ROOT_URI, "$ROOT")
}

fn render_location(location: &lsp_types::Location) -> String {
    format!(
        "{}@{}:{}..{}:{}",
        canonical_uri(location.uri.as_str()),
        location.range.start.line,
        location.range.start.character,
        location.range.end.line,
        location.range.end.character,
    )
}

fn render_hover(hover: &lsp_types::Hover) -> String {
    let range = match hover.range {
        Some(range) => format!(
            "{}:{}..{}:{}",
            range.start.line, range.start.character, range.end.line, range.end.character
        ),
        None => "none".to_string(),
    };
    let mut text = String::new();
    match &hover.contents {
        lsp_types::HoverContents::Scalar(marked) => text.push_str(&markup(marked)),
        lsp_types::HoverContents::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    text.push('\n');
                }
                text.push_str(&markup(item));
            }
        }
        lsp_types::HoverContents::Markup(content) => text.push_str(&content.value),
    }
    format!("{range}|{}", canonical_uri(&text))
}

fn markup(marked: &lsp_types::MarkedString) -> String {
    match marked {
        lsp_types::MarkedString::String(text) => text.clone(),
        lsp_types::MarkedString::LanguageString(value) => value.value.clone(),
    }
}

fn render_diagnostic(diagnostic: &Diagnostic) -> String {
    format!(
        "{}|{:?}|{}..{}|{}",
        diagnostic.code.number(),
        diagnostic.severity,
        u32::from(diagnostic.range.start()),
        u32::from(diagnostic.range.end()),
        diagnostic.message,
    )
}

/// A sorted list: sorting is the only order normalization, and duplicates are
/// kept on purpose so a duplicate-report regression cannot hide behind a set.
fn sorted(mut rendered: Vec<String>) -> Vec<String> {
    rendered.sort();
    rendered
}

/// The UTF-16 position of the `occurrence`-th whole-word `needle` in `text`,
/// or `None` when the step removed the needle. Missing probes are compared as
/// missing; they never silently drop out of the projection.
fn word_position(text: &str, needle: &str, occurrence: usize) -> Option<lsp_types::Position> {
    let bytes = text.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let mut search = 0usize;
    let mut found = None;
    for _ in 0..=occurrence {
        loop {
            let at = text[search..].find(needle)? + search;
            let end = at + needle.len();
            if (at == 0 || !is_word(bytes[at - 1])) && (end == bytes.len() || !is_word(bytes[end]))
            {
                found = Some(at);
                search = end;
                break;
            }
            search = at + 1;
        }
    }
    found.map(|offset| position_at(text, offset))
}

fn answer_at(
    snapshot: &AnalysisSnapshot,
    probe: Probe,
    position: Option<lsp_types::Position>,
) -> ProbeAnswer {
    let Some(position) = position else {
        return ProbeAnswer {
            path: probe.path,
            needle: probe.needle,
            occurrence: probe.occurrence,
            position: None,
            definitions: Vec::new(),
            references: Vec::new(),
            hover: None,
        };
    };
    let uri = uri(probe.path);
    ProbeAnswer {
        path: probe.path,
        needle: probe.needle,
        occurrence: probe.occurrence,
        position: Some(position),
        definitions: sorted(
            definitions(snapshot, &uri, position)
                .iter()
                .map(render_location)
                .collect(),
        ),
        references: sorted(
            references(snapshot, &uri, position, true)
                .iter()
                .map(render_location)
                .collect(),
        ),
        hover: hover(snapshot, &uri, position).map(|hover| render_hover(&hover)),
    }
}

/// The full diagnostic projection of one file.
fn render_diagnostics(
    snapshot: &AnalysisSnapshot,
    path: &'static str,
    context: &str,
) -> Vec<String> {
    let Some(file_id) = snapshot.file_id_for_path(Path::new(path)) else {
        panic!("{context}: the expected file `{path}` is not interned in the snapshot");
    };
    sorted(
        check_diagnostics(snapshot, file_id, CheckProfile::Full)
            .iter()
            .map(render_diagnostic)
            .collect(),
    )
}

fn observe(
    snapshot: &AnalysisSnapshot,
    expected: &BTreeMap<&'static str, &'static str>,
    probes: &[Probe],
    context: &str,
) -> Pic {
    let files: Vec<&'static str> = expected.keys().copied().collect();
    let probes = probes
        .iter()
        .map(|probe| {
            let position = expected
                .get(probe.path)
                .and_then(|text| word_position(text, probe.needle, probe.occurrence));
            answer_at(snapshot, *probe, position)
        })
        .collect();
    let diagnostics = files
        .iter()
        .map(|path| (*path, render_diagnostics(snapshot, path, context)))
        .collect();
    Pic {
        files,
        probes,
        diagnostics,
    }
}

/// Re-ask an already planned picture: the same files and the same positions,
/// so a pinned snapshot can be asked again after the host moved on. This is
/// what makes the old-snapshot cases measure the snapshot and not a re-plan.
fn requery(snapshot: &AnalysisSnapshot, plan: &Pic, context: &str) -> Pic {
    Pic {
        files: plan.files.clone(),
        probes: plan
            .probes
            .iter()
            .map(|plan| {
                answer_at(
                    snapshot,
                    Probe {
                        path: plan.path,
                        needle: plan.needle,
                        occurrence: plan.occurrence,
                    },
                    plan.position,
                )
            })
            .collect(),
        diagnostics: plan
            .files
            .iter()
            .map(|path| (*path, render_diagnostics(snapshot, path, context)))
            .collect(),
    }
}

// --------------------------------------------------------------- the hosts

/// The host under test: it owns the provider ("disk") the steps mutate, so a
/// deletion removes the file from the disk **and** notifies the watcher, exactly
/// like the production file-watch batch.
struct Warm {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
}

/// A warm host: the initial file set read from its own provider. Every step
/// afterwards is a provider mutation plus a watcher notification, so the host
/// observes the change through the production input entry.
fn warm_host(case: &Case, known: &BTreeSet<&'static str>) -> Warm {
    let io = Arc::new(MemLoaderIo::new());
    for (path, text) in &case.files {
        io.add_file(*path, *text);
    }
    let mut host = host_with(project(), Arc::clone(&io));
    let seeds: Vec<PathBuf> = case
        .files
        .iter()
        .map(|(path, _)| PathBuf::from(path))
        .collect();
    let report = host.load_reachable(&seeds);
    assert!(
        !report.truncated,
        "case `{}`: the warm fixture load was truncated",
        case.id
    );
    publish_absences(&mut host, case.files.iter().map(|(path, _)| *path), known);
    Warm { host, io }
}

/// Apply one step: write or remove the file on the warm host's disk, then let
/// the host's own watcher batch read and publish it. A deletion removes the
/// file from the provider first, so the parent listing the resolver probes is
/// refreshed to the truth instead of keeping the deleted name.
fn apply_step(warm: &mut Warm, step: &Step) {
    let mut changes = Vec::with_capacity(step.edits.len());
    for edit in &step.edits {
        match edit {
            Edit::Set(path, text) => {
                if !warm.io.set_text(*path, *text) {
                    warm.io.add_file(*path, *text);
                }
                changes.push(WatchedChange::new(*path, WatchedChangeKind::Changed));
            }
            Edit::Delete(path) => {
                assert!(
                    warm.io.remove(*path),
                    "step `{}` deletes `{path}`, which the fixture disk holds",
                    step.label
                );
                changes.push(WatchedChange::new(*path, WatchedChangeKind::Deleted));
            }
        }
    }
    let distinct: BTreeSet<PathBuf> = changes.iter().map(|change| change.path.clone()).collect();
    let report = warm.host.apply_watched_changes(&changes);
    assert_eq!(
        report.events,
        changes.len(),
        "step `{}`: the watcher batch carried every event",
        step.label
    );
    assert_eq!(
        report.paths,
        distinct.len(),
        "step `{}`: every distinct path is planned once",
        step.label
    );
}

/// A cold host: a brand-new [`MemLoaderIo`], a brand-new [`AnalysisHost`], and
/// the step's expected files read through `load_reachable`. It shares no input
/// store, parse cache or semantic cache with the host under test.
struct Cold {
    host: AnalysisHost,
    /// Text reads that reached the cold host's own provider. A cold host that
    /// answered from the warm host's cache would show zero here.
    provider_files: usize,
}

fn cold_host(
    expected: &BTreeMap<&'static str, &'static str>,
    known: &BTreeSet<&'static str>,
) -> Cold {
    let io = Arc::new(MemLoaderIo::new());
    for (path, text) in expected {
        io.add_file(*path, *text);
    }
    let mut host = host_with(project(), io);
    publish_absences(&mut host, expected.keys().copied(), known);
    let seeds: Vec<PathBuf> = expected.keys().map(PathBuf::from).collect();
    let report = host.load_reachable(&seeds);
    assert!(
        !report.truncated,
        "the cold fixture load over {} files was truncated",
        expected.len()
    );
    Cold {
        host,
        provider_files: report.provider_files,
    }
}

/// Publish an absence for every known path the host's file set does not
/// contain, so an unresolved import is answered from inputs.
fn publish_absences(
    host: &mut AnalysisHost,
    present: impl IntoIterator<Item = &'static str>,
    known: &BTreeSet<&'static str>,
) {
    let present: BTreeSet<&'static str> = present.into_iter().collect();
    let mut transaction = InputTransaction::new();
    for path in known {
        if !present.contains(path) {
            transaction.set_absent_file(*path);
        }
    }
    host.apply(transaction);
}

fn assert_warm_texts(
    case: &Case,
    step_index: usize,
    expected: &BTreeMap<&'static str, &'static str>,
    known: &BTreeSet<&'static str>,
    snapshot: &AnalysisSnapshot,
) {
    let context = format!(
        "case `{}` step {}/{}",
        case.id,
        step_index + 1,
        case.steps.len()
    );
    for (path, text) in expected {
        let actual = snapshot.text_for_path(Path::new(path));
        assert_eq!(
            actual.as_deref(),
            Some(*text),
            "{context}: the warm host did not publish the expected text of `{path}`"
        );
    }
    for path in known {
        if !expected.contains_key(path) {
            assert!(
                snapshot.text_for_path(Path::new(path)).is_none(),
                "{context}: `{path}` should be absent from the warm host"
            );
        }
    }
}

fn assert_cold_texts(
    case: &Case,
    step_index: usize,
    expected: &BTreeMap<&'static str, &'static str>,
    snapshot: &AnalysisSnapshot,
) {
    let context = format!(
        "case `{}` step {}/{}",
        case.id,
        step_index + 1,
        case.steps.len()
    );
    for (path, text) in expected {
        let actual = snapshot.text_for_path(Path::new(path));
        assert_eq!(
            actual.as_deref(),
            Some(*text),
            "{context}: the cold host did not hold the expected text of `{path}`"
        );
    }
}

fn fail(context: &str, field: &str, warm: &dyn Debug, cold: &dyn Debug) -> ! {
    panic!(
        "{context}: {field} differ between the edited host and the cold host\n  warm: {warm:#?}\n  cold: {cold:#?}"
    );
}

/// Compare every observable surface, naming the case, the step and the source
/// file on the first difference.
fn assert_equivalent(case: &Case, step_index: usize, step: &Step, warm: &Pic, cold: &Pic) {
    let prefix = format!(
        "case `{}` step {}/{} `{}`",
        case.id,
        step_index + 1,
        case.steps.len(),
        step.label
    );
    assert_eq!(
        warm.files, cold.files,
        "{prefix}: the two hosts hold different file sets"
    );
    assert_eq!(
        warm.probes.len(),
        cold.probes.len(),
        "{prefix}: the two hosts were asked different probe counts"
    );
    for (warm, cold) in warm.probes.iter().zip(&cold.probes) {
        let at = match warm.position {
            Some(position) => format!("line {} char {}", position.line, position.character),
            None => "absent".to_string(),
        };
        let context = format!(
            "{prefix} source `{}` probe `{}`#{} at {at}",
            warm.path, warm.needle, warm.occurrence
        );
        if warm.position != cold.position {
            fail(&context, "probe positions", &warm.position, &cold.position);
        }
        if warm.definitions != cold.definitions {
            fail(
                &context,
                "definitions",
                &warm.definitions,
                &cold.definitions,
            );
        }
        if warm.references != cold.references {
            fail(&context, "references", &warm.references, &cold.references);
        }
        if warm.hover != cold.hover {
            fail(&context, "hover", &warm.hover, &cold.hover);
        }
    }
    assert_eq!(
        warm.diagnostics.len(),
        cold.diagnostics.len(),
        "{prefix}: the two hosts reported diagnostics for different file counts"
    );
    for ((warm_path, warm_diags), (cold_path, cold_diags)) in
        warm.diagnostics.iter().zip(&cold.diagnostics)
    {
        if warm_path != cold_path || warm_diags != cold_diags {
            let context = format!("{prefix} source `{warm_path}` diagnostics");
            fail(&context, "diagnostics", warm_diags, cold_diags);
        }
    }
}

// ---------------------------------------------------------------- the cases

/// A non-vacuity ledger for the whole run: how many probes actually answered,
/// and how many steps changed the observable picture. The differential test
/// would pass trivially if every probe were missing or every step were a no-op,
/// so the run asserts minima on these counts.
#[derive(Default)]
struct Coverage {
    definitions: usize,
    references: usize,
    hover: usize,
    diagnostics: usize,
    changed_steps: usize,
}

impl Coverage {
    fn observe(&mut self, pic: &Pic) {
        self.definitions += pic
            .probes
            .iter()
            .filter(|probe| !probe.definitions.is_empty())
            .count();
        self.references += pic
            .probes
            .iter()
            .filter(|probe| !probe.references.is_empty())
            .count();
        self.hover += pic
            .probes
            .iter()
            .filter(|probe| probe.hover.is_some())
            .count();
        self.diagnostics += pic
            .diagnostics
            .iter()
            .filter(|(_, diagnostics)| !diagnostics.is_empty())
            .count();
    }
}

/// The acceptance criterion: each fixed sequence, after every step, answers
/// exactly like an independently created host over that step's final files.
#[test]
fn every_fixed_edit_sequence_matches_a_cold_start() {
    let mut executed = 0usize;
    let mut coverage = Coverage::default();
    for case in cases() {
        let known = known_paths(&case);
        let mut warm = warm_host(&case, &known);
        let initial_expected: BTreeMap<&'static str, &'static str> =
            case.files.iter().copied().collect();
        let initial_context = format!("case `{}` initial snapshot", case.id);
        let initial_pic = observe(
            &warm.host.snapshot(),
            &initial_expected,
            &case.probes,
            &initial_context,
        );
        let mut pin: Option<(AnalysisSnapshot, Pic, BTreeMap<&'static str, &'static str>)> = None;
        let mut previous_pic: Option<Pic> = None;

        for (step_index, step) in case.steps.iter().enumerate() {
            apply_step(&mut warm, step);
            let expected = expected_after(&case.files, &flat_edits(&case, step_index));
            let snapshot = warm.host.snapshot();
            assert_warm_texts(&case, step_index, &expected, &known, &snapshot);

            let context = format!(
                "case `{}` step {}/{} `{}`",
                case.id,
                step_index + 1,
                case.steps.len(),
                step.label
            );
            let warm_pic = observe(&snapshot, &expected, &case.probes, &context);
            assert_eq!(
                snapshot.provider_reads(),
                0,
                "{context}: the warm host read its provider while answering the published inputs"
            );

            let cold = cold_host(&expected, &known);
            assert!(
                cold.provider_files >= expected.len(),
                "{context}: the cold host read {} provider files for {} expected files; \
                 a cold host must load its own inputs",
                cold.provider_files,
                expected.len()
            );
            assert!(
                !Arc::ptr_eq(warm.host.parse_cache(), cold.host.parse_cache()),
                "{context}: the cold host shares the warm host's parse cache"
            );
            assert!(
                !Arc::ptr_eq(warm.host.semantic_cache(), cold.host.semantic_cache()),
                "{context}: the cold host shares the warm host's semantic cache"
            );
            let cold_snapshot = cold.host.snapshot();
            assert_cold_texts(&case, step_index, &expected, &cold_snapshot);
            let cold_pic = observe(&cold_snapshot, &expected, &case.probes, &context);
            assert_eq!(
                cold_snapshot.provider_reads(),
                0,
                "{context}: the cold host read its provider after the load published its inputs"
            );

            assert_equivalent(&case, step_index, step, &warm_pic, &cold_pic);
            coverage.observe(&warm_pic);
            if previous_pic
                .as_ref()
                .is_some_and(|previous| previous != &warm_pic)
            {
                coverage.changed_steps += 1;
            }
            previous_pic = Some(warm_pic.clone());

            if case.pin_at == Some(step_index) {
                pin = Some((snapshot.clone(), warm_pic.clone(), expected.clone()));
            }
            executed += 1;
        }

        if case.undo_at_end {
            let last = case
                .steps
                .last()
                .expect("an undo case has at least one step");
            let final_expected =
                expected_after(&case.files, &flat_edits(&case, case.steps.len() - 1));
            assert_eq!(
                final_expected,
                initial_expected,
                "case `{}` step {}/{} `{}`: the undo sequence must restore the initial file set",
                case.id,
                case.steps.len(),
                case.steps.len(),
                last.label
            );
            let snapshot = warm.host.snapshot();
            let context = format!(
                "case `{}` step {}/{} `{}` (undo)",
                case.id,
                case.steps.len(),
                case.steps.len(),
                last.label
            );
            let final_pic = requery(&snapshot, &initial_pic, &context);
            assert_eq!(
                final_pic, initial_pic,
                "{context}: the host did not return to its initial answers after undoing every edit"
            );
        }

        if let Some((pinned_snapshot, pinned_pic, pinned_files)) = pin {
            let context = format!("case `{}` pinned snapshot", case.id);
            assert!(
                warm.host.revision() > pinned_snapshot.revision,
                "{context}: the host must have moved on before the pinned snapshot is re-asked"
            );
            let reasked = requery(&pinned_snapshot, &pinned_pic, &context);
            assert_eq!(
                reasked, pinned_pic,
                "{context}: the snapshot pinned before later edits changed its answers"
            );
            assert_eq!(
                pinned_snapshot.provider_reads(),
                0,
                "{context}: the pinned snapshot read the edited host's mutated provider"
            );
            let cold = cold_host(&pinned_files, &known);
            let cold_snapshot = cold.host.snapshot();
            let cold_pic = requery(&cold_snapshot, &pinned_pic, &context);
            assert_eq!(
                cold_pic, pinned_pic,
                "{context}: the pinned snapshot and a cold start over its own files differ"
            );
        }
    }
    assert!(
        executed >= 60,
        "the matrix must execute at least 60 steps (30 sequences x 2 steps); it executed {executed}"
    );
    assert!(
        coverage.definitions >= 500,
        "the run must observe at least 500 non-empty definitions; it observed {}",
        coverage.definitions
    );
    assert!(
        coverage.references >= 500,
        "the run must observe at least 500 non-empty references; it observed {}",
        coverage.references
    );
    assert!(
        coverage.hover >= 500,
        "the run must observe at least 500 hovers; it observed {}",
        coverage.hover
    );
    assert!(
        coverage.diagnostics >= 60,
        "the run must observe at least 60 files with diagnostics; it observed {}",
        coverage.diagnostics
    );
    assert!(
        coverage.changed_steps >= 35,
        "the matrix must move the observable answers on at least 35 steps; it moved them on {}",
        coverage.changed_steps
    );
}

/// The steps up to `step_index`, flattened: the expected file set after a step
/// is the initial set plus every edit of every step so far, so a failure and a
/// later repair compose exactly like the host's own publications.
fn flat_edits(case: &Case, step_index: usize) -> Vec<Edit> {
    case.steps
        .iter()
        .take(step_index + 1)
        .flat_map(|step| step.edits.iter().copied())
        .collect()
}

/// The matrix guard: at least 30 sequences, at least two steps each, every
/// required scenario covered, and the UTF-16 / old-snapshot quotas the issue
/// states.
#[test]
fn the_matrix_covers_every_required_scenario() {
    let cases = cases();
    assert!(
        cases.len() >= 30,
        " requires at least 30 fixed edit sequences; the matrix has {}",
        cases.len()
    );
    let mut ids = BTreeSet::new();
    let mut scenarios: BTreeMap<Scenario, usize> = BTreeMap::new();
    let mut utf16 = 0usize;
    let mut pins = 0usize;
    let mut undo = 0usize;
    for case in &cases {
        assert!(
            ids.insert(case.id),
            "duplicate case id `{}`: a failure message must identify one sequence",
            case.id
        );
        assert!(
            case.steps.len() >= 2,
            "case `{}` has {} step(s); every sequence needs at least two",
            case.id,
            case.steps.len()
        );
        assert!(
            !case.probes.is_empty(),
            "case `{}` has no semantic probe",
            case.id
        );
        let mut previous: BTreeMap<&'static str, &'static str> =
            case.files.iter().copied().collect();
        for (step_index, step) in case.steps.iter().enumerate() {
            assert!(
                !step.label.is_empty(),
                "case `{}` step {} has no label",
                case.id,
                step_index + 1
            );
            assert!(
                !step.edits.is_empty(),
                "case `{}` step {} has no edit, so it is not a sequence step",
                case.id,
                step_index + 1
            );
            let next = expected_after(&case.files, &flat_edits(case, step_index));
            assert_ne!(
                next,
                previous,
                "case `{}` step {} `{}` changes no file; a fixed sequence must change the input",
                case.id,
                step_index + 1,
                step.label
            );
            previous = next;
        }
        if case.utf16 {
            utf16 += 1;
            assert!(
                case.steps.iter().any(|step| step
                    .edits
                    .iter()
                    .any(|edit| matches!(edit, Edit::Set(path, _) if *path == PAGE))),
                "case `{}` is tagged UTF-16 but never edits the astral page",
                case.id
            );
        }
        if case.pin_at.is_some() {
            pins += 1;
        }
        if case.undo_at_end {
            undo += 1;
        }
        for scenario in case.scenarios {
            *scenarios.entry(*scenario).or_default() += 1;
        }
    }
    for scenario in Scenario::ALL {
        assert!(
            scenarios.get(&scenario).copied().unwrap_or(0) > 0,
            "no case covers the {scenario:?} scenario"
        );
    }
    assert!(
        utf16 >= 6,
        " requires at least 6 UTF-16/multi-byte sequences; the matrix has {utf16}"
    );
    assert!(
        pins >= 4,
        " requires at least 4 old-snapshot sequences; the matrix has {pins}"
    );
    assert!(
        undo >= 2,
        "the matrix must cover undo-to-original in at least 2 sequences; it has {undo}"
    );
    assert!(
        scenarios[&Scenario::DeleteReadd] >= 2,
        "delete-then-re-add needs more than one shape"
    );
    assert!(
        scenarios[&Scenario::BrokenRecovery] >= 2,
        "valid -> broken -> recovered needs more than one shape"
    );
}

// ------------------------------------------------------- reuse is a contract

/// The narrow answer shape used by the counter contracts: one definition and
/// one hover read `main.ets` and its dependency `lib.ets`, and nothing else.
#[derive(Debug, PartialEq, Eq)]
struct Narrow {
    definition: Option<String>,
    hover: Option<String>,
}

fn narrow_answers(snapshot: &AnalysisSnapshot) -> Narrow {
    let main = uri(MAIN);
    let use_position = word_position(MAIN_V0, "helper", 1).expect("the use site");
    let decl_position = word_position(MAIN_V0, "main", 0).expect("the declaration");
    Narrow {
        definition: definitions(snapshot, &main, use_position)
            .first()
            .map(render_location),
        hover: hover(snapshot, &main, decl_position).map(|hover| render_hover(&hover)),
    }
}

fn counter_host() -> (AnalysisHost, Arc<MemLoaderIo>) {
    let io = Arc::new(MemLoaderIo::new());
    for (path, text) in base_files() {
        io.add_file(path, text);
    }
    let mut host = host_with(project(), Arc::clone(&io));
    let seeds: Vec<PathBuf> = base_files()
        .iter()
        .map(|(path, _)| PathBuf::from(path))
        .collect();
    let report = host.load_reachable(&seeds);
    assert!(!report.truncated, "the counter fixture loads completely");
    (host, io)
}

fn publish(host: &mut AnalysisHost, path: &'static str, text: &'static str) {
    let mut transaction = InputTransaction::new();
    transaction.set_file(path, Arc::from(text), None, Some(LanguageKind::ArkTs));
    host.apply(transaction);
}

/// An unrelated edit must not rebuild anything: `page.ets` is not in the read
/// set of the definition/hover/references answers, so those answers stay fresh
/// and every lowering is served by a resident entry. The counters are exact
/// work counts, not wall-clock measurements, so no sleep or retry is involved.
#[test]
fn an_unrelated_edit_reuses_every_lowered_file() {
    let (mut host, _io) = counter_host();
    let baseline_pic = {
        let snapshot = host.snapshot();
        let answers = narrow_answers(&snapshot);
        assert!(answers.definition.is_some(), "the use site resolves");
        answers
    };
    let baseline = host.semantic_cache().stats();
    assert_eq!(
        baseline.lowering_builds, 2,
        "the first query sequence lowers main and its dependency once each"
    );

    // The same queries on a second snapshot hit the same entries: no build.
    let repeated = {
        let snapshot = host.snapshot();
        narrow_answers(&snapshot)
    };
    assert_eq!(
        repeated, baseline_pic,
        "a second snapshot answers identically"
    );
    let after_repeat = host.semantic_cache().stats();
    assert_eq!(
        after_repeat.lowering_builds, baseline.lowering_builds,
        "a repeated request must be a hit, not a rebuild"
    );
    assert!(
        after_repeat.lowering_hits > baseline.lowering_hits,
        "the repeated request must be served by a resident entry"
    );

    // Edit a file no query in the sequence reads.
    publish(&mut host, PAGE, PAGE_V1);
    let after_unrelated_edit = {
        let snapshot = host.snapshot();
        narrow_answers(&snapshot)
    };
    assert_eq!(
        after_unrelated_edit, baseline_pic,
        "an unrelated edit must not change the answers"
    );
    let after_edit = host.semantic_cache().stats();
    assert_eq!(
        after_edit.lowering_builds, baseline.lowering_builds,
        "an unrelated edit must not rebuild main or lib"
    );
    assert_eq!(
        after_edit.binder_builds, baseline.binder_builds,
        "an unrelated edit must not re-bind main or lib"
    );
    assert!(
        after_edit.lowering_hits > after_repeat.lowering_hits,
        "the unchanged files must still be served from the cache"
    );

    // The edited file *is* rebuilt when it is actually read, once.
    let snapshot = host.snapshot();
    let page_position = word_position(PAGE_V1, "label", 1).expect("the page use site");
    assert!(
        hover(&snapshot, &uri(PAGE), page_position).is_some(),
        "the page caret is answered"
    );
    let after_page = host.semantic_cache().stats();
    assert_eq!(
        after_page.lowering_builds,
        baseline.lowering_builds + 1,
        "reading the edited page rebuilds exactly that one file"
    );
}

/// A dependency edit rebuilds exactly the dependency: `main.ets` is not
/// re-lowered and its answers are served from the resident entry, while the
/// edited `lib.ets` is rebuilt once per changed generation.
#[test]
fn a_dependency_edit_rebuilds_exactly_the_dependency() {
    let (mut host, _io) = counter_host();
    {
        let snapshot = host.snapshot();
        let _ = narrow_answers(&snapshot);
    }
    let baseline = host.semantic_cache().stats();
    assert_eq!(
        baseline.lowering_builds, 2,
        "the first query sequence lowers main and lib"
    );

    publish(&mut host, LIB, LIB_V1);
    {
        let snapshot = host.snapshot();
        let _ = narrow_answers(&snapshot);
    }
    let after_body = host.semantic_cache().stats();
    assert_eq!(
        after_body.lowering_builds,
        baseline.lowering_builds + 1,
        "a dependency body edit rebuilds exactly the dependency"
    );
    assert_eq!(
        after_body.binder_builds,
        baseline.binder_builds + 1,
        "the rebuilt dependency is bound again, and only it"
    );
    assert!(
        after_body.lowering_hits > baseline.lowering_hits,
        "the importer is still served from the cache"
    );

    publish(&mut host, LIB, LIB_V2);
    {
        let snapshot = host.snapshot();
        let _ = narrow_answers(&snapshot);
    }
    let after_type = host.semantic_cache().stats();
    assert_eq!(
        after_type.lowering_builds,
        baseline.lowering_builds + 2,
        "a dependency type edit rebuilds exactly the dependency again"
    );

    // A body edit in the importer rebuilds the importer, not the dependency.
    publish(&mut host, MAIN, MAIN_V1);
    {
        let snapshot = host.snapshot();
        let _ = narrow_answers(&snapshot);
    }
    let after_importer = host.semantic_cache().stats();
    assert_eq!(
        after_importer.lowering_builds,
        baseline.lowering_builds + 3,
        "an importer edit rebuilds the importer, not the dependency"
    );
    assert!(
        after_importer.binder_builds <= baseline.binder_builds + 3,
        "no binder bundle is built for a file the request did not need"
    );
}

// ------------------------------------------------------- projection canaries

/// The canary that keeps the differential comparison honest: the projection
/// retains exact UTF-16 ranges, symbol text and diagnostic content. Without
/// this test, a normalizer that dropped ranges would make every equivalence
/// above pass trivially.
#[test]
fn the_projection_keeps_ranges_symbols_and_diagnostic_content() {
    let (host, _io) = counter_host();
    let snapshot = host.snapshot();

    let use_position = word_position(MAIN_V0, "helper", 1).expect("the use site");
    let found = definitions(&snapshot, &uri(MAIN), use_position);
    assert_eq!(found.len(), 1, "one declaration of `helper`");
    assert_eq!(found[0].uri.as_str(), uri(LIB));
    assert_eq!(
        found[0].range,
        range_of(LIB_V0, "helper", 0),
        "the location keeps the declaration's exact UTF-16 range"
    );
    assert_eq!(
        render_location(&found[0]),
        "$ROOT/entry/src/main/ets/lib.ets@0:16..0:22",
        "the rendered projection keeps the declaration's exact range"
    );

    let refs = references(&snapshot, &uri(MAIN), use_position, true);
    let rendered_refs: Vec<(String, lsp_types::Range)> = refs
        .iter()
        .map(|location| (location.uri.as_str().to_string(), location.range))
        .collect();
    assert!(
        rendered_refs.contains(&(uri(MAIN), range_of(MAIN_V0, "helper", 1))),
        "references keep the use site's range"
    );
    assert!(
        rendered_refs.contains(&(uri(LIB), range_of(LIB_V0, "helper", 0))),
        "references keep the declaration's range"
    );

    let hovered = hover(&snapshot, &uri(MAIN), use_position).expect("the use site hovers");
    assert_eq!(
        hovered.range,
        Some(range_of(MAIN_V0, "helper", 1)),
        "hover keeps the caret range"
    );
    let hover_text = render_hover(&hovered);
    assert!(
        hover_text.starts_with("3:9..3:15|"),
        "the rendered hover keeps its range: {hover_text}"
    );
    assert!(
        hover_text.contains("helper"),
        "hover keeps the symbol text: {hover_text}"
    );

    // A broken file's diagnostic keeps code, severity, message and byte range.
    let broken_files = files_with(&[(MAIN, MAIN_V7)]);
    let broken_expected: BTreeMap<&'static str, &'static str> =
        broken_files.iter().copied().collect();
    let mut broken_known: BTreeSet<&'static str> =
        broken_files.iter().map(|(path, _)| *path).collect();
    broken_known.insert(MISSING);
    let broken = cold_host(&broken_expected, &broken_known);
    let broken_snapshot = broken.host.snapshot();
    let diagnostics = render_diagnostics(&broken_snapshot, MAIN, "the canary");
    assert!(
        !diagnostics.is_empty(),
        "a broken call expression reports a syntax diagnostic"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.contains("1005")
                || diagnostic.contains("1009")
                || diagnostic.contains("1109")
        }),
        "the diagnostic keeps its code: {diagnostics:#?}"
    );
    assert!(
        diagnostics.iter().any(
            |diagnostic| diagnostic.split('|').nth(2).is_some_and(|range| {
                range
                    .split_once("..")
                    .is_some_and(|(start, end)| start != end)
            })
        ),
        "the diagnostic keeps a non-empty byte range: {diagnostics:#?}"
    );
}
