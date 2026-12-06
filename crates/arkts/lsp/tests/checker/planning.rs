//! What the batch checker's planner reads of a check target — and what it must
//! not read.
//!
//! A module-graph load is the full per-file load: parse, ItemTree, DefMap,
//! binder, scope, namespace index, label index. The schedule needs one thing
//! out of a target — the specifiers it imports — plus the path those specifiers
//! resolve against, so a planner that loaded every target would perform nearly
//! all of its work for data planning never reads.
//!
//! This file holds that contract as falsifiable statements:
//!
//! * **Attribution** ([`planning_reads_imports_only_and_lowers_no_module`]): a
//!   planning pass over `N` published targets executes exactly `N`
//!   [`QueryKind::ModuleImports`] — the imports-only read — and **zero**
//!   [`QueryKind::ItemTree`], [`QueryKind::DefMap`] and
//!   [`QueryKind::ModuleGraphLoad`] executions. The `Parse` count is `N` too:
//!   the imports-only read goes through the snapshot's single parse entry
//!   point, so planning parses each target exactly once. Whether a later reader
//!   of that file is served without parsing again is the parse cache's business,
//!   not planning's.
//! * **Publication and identity**
//!   ([`both_import_reads_are_published_for_every_shape_and_agree_on_identity`]):
//!   every import shape publishes both the imports-only and the full read, and
//!   the two name the same path and URI.
//! * **Source truth** ([`planner_specifiers_are_the_loaders_outline_specifiers`],
//!   [`planner_specifiers_are_paired_to_their_clauses_by_span`]): the planner
//!   resolves only the specifiers the load's own extraction reported, paired to
//!   the bindings by clause span — not the clause walk's specifier set.
//! * **Frozen inputs only**
//!   ([`planning_skips_a_target_the_bounded_load_never_published_without_reading_it`]):
//!   a target the bounded load never published is skipped without a read. The
//!   pin is causal, not incidental: the fixture's unpublished target imports
//!   the published one, so a planner that read it from disk would produce a
//!   cycle group instead of the singleton groups the frozen inputs imply.
//!
//! What is **not** pinned here is wall clock: a timing assertion would be a
//! flake on a shared machine, while the counters above are exact and cannot
//! pass without the mechanism.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::check::diagnostics as kernel_diagnostics;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::item_tree::{ImportBinding, ImportedName, SymbolSpaces};
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::{QueryKind, QueryStat};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputView, MemLoaderIo};
use arkts_lsp::check::{CheckSession, PLANNING_CHUNK_TARGETS, ScheduleGroup};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ParseOutput;
use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::syntax::parse_with_config;
use arkts_lsp::text::{LanguageKind, TextRange, path_to_uri};

// ---------------------------------------------------------------- fixture

/// `build-profile.json5`: one product, one module under `./entry`.
const BUILD_PROFILE: &str = r#"{
  "app": {
    "products": [
      {
        "name": "default",
        "targetSdkVersion": "6.0.2(22)",
        "compatibleSdkVersion": "6.0.2(22)",
        "runtimeOS": "HarmonyOS"
      }
    ]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [{ "name": "default", "applyToProducts": ["default"] }]
    }
  ]
}
"#;

/// `entry/src/main/module.json5`.
const MODULE_MANIFEST: &str = r#"{
  "name": "entry",
  "type": "entry",
  "srcEntry": "./ets/entryability/EntryAbility.ets",
  "deviceTypes": ["phone"],
  "deliveryWithInstall": true,
  "installationFree": false
}
"#;

/// `AppScope/app.json5`.
const APP_SCOPE: &str = r#"{
  "app": {
    "bundleName": "com.example.check",
    "versionCode": 1,
    "versionName": "1.0.0"
  }
}
"#;

/// `entry/oh-package.json5`.
const OH_PACKAGE: &str = r#"{
  "name": "entry",
  "version": "1.0.0",
  "dependencies": {}
}
"#;

/// `entry/oh_modules/.ohpm/lock.json5`.
const LOCK_FILE: &str = r#"{
  "packages": {}
}
"#;

/// The source root of every fixture target.
const DIR: &str = "entry/src/main/ets/pages";

/// A temporary HarmonyOS project plus an isolated (empty) SDK root.
struct Fixture {
    project: tempfile::TempDir,
    sdk: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let fixture = Fixture {
            project: tempfile::tempdir().expect("project tempdir"),
            sdk: tempfile::tempdir().expect("sdk tempdir"),
        };
        fixture.write("build-profile.json5", BUILD_PROFILE);
        fixture.write("AppScope/app.json5", APP_SCOPE);
        fixture.write("entry/src/main/module.json5", MODULE_MANIFEST);
        fixture.write("entry/oh-package.json5", OH_PACKAGE);
        fixture.write("entry/oh_modules/.ohpm/lock.json5", LOCK_FILE);
        fixture
    }

    fn root(&self) -> &Path {
        self.project.path()
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }

    fn session(&self, profile: CheckProfile, budget: LoadBudget) -> CheckSession {
        CheckSession::new(self.root(), self.sdk.path(), profile, budget)
            .expect("the fixture must be a discoverable project")
    }
}

/// One fixture file: one `import { <dep>_value as <name>_dep<i> }` per
/// dependency plus an export per dependency, so the module is well-formed and
/// its import bindings are the only edges the planner can see.
fn module_source(name: &str, dependencies: &[&str]) -> String {
    let mut text = String::new();
    for (index, dependency) in dependencies.iter().enumerate() {
        text.push_str(&format!(
            "import {{ {dependency}_value as {name}_dep{index} }} from './{dependency}';\n"
        ));
    }
    text.push_str(&format!("export const {name}_value = 1;\n"));
    for (index, _) in dependencies.iter().enumerate() {
        text.push_str(&format!(
            "export const {name}_use{index} = {name}_dep{index};\n"
        ));
    }
    text
}

/// Five targets in four groups: `A ↔ B` (one cycle), `C → A`, `D → B`, and `E`
/// free-standing.
fn import_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/A.ets"), &module_source("A", &["B"]));
    fixture.write(&format!("{DIR}/B.ets"), &module_source("B", &["A"]));
    fixture.write(&format!("{DIR}/C.ets"), &module_source("C", &["A"]));
    fixture.write(&format!("{DIR}/D.ets"), &module_source("D", &["B"]));
    fixture.write(&format!("{DIR}/E.ets"), &module_source("E", &[]));
    fixture
}

/// A three-target cycle `g1 → g2 → g3 → g1` — but the load's file budget
/// publishes only `g1` (the seeds are walked in sorted order, so `g1` is read
/// first). `g2` and `g3` stay enumerated check targets the load never
/// published, which is the shape the frozen inputs rule has to hold on.
fn budget_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/g1.ets"), &module_source("g1", &["g2"]));
    fixture.write(&format!("{DIR}/g2.ets"), &module_source("g2", &["g3"]));
    fixture.write(&format!("{DIR}/g3.ets"), &module_source("g3", &["g1"]));
    fixture
}

/// `count` mutually independent targets: the chunked-planning shape.
fn independent_fixture(count: usize) -> Fixture {
    let fixture = Fixture::new();
    for index in 0..count {
        fixture.write(
            &format!("{DIR}/n{index:04}.ets"),
            &format!("export const n{index}_val = {index};\n"),
        );
    }
    fixture
}

/// `victor.ets` carries `clause`; `dep.ets` and `sub/thing.ets` are ordinary
/// targets, and `entry/libs/thing.ets` is a real file **outside** every source
/// root — no enumeration ever lists its directory, so only the load's own
/// probe of that ladder can publish it.
fn gap_clause_fixture(clause: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/victor.ets"), clause);
    fixture.write(&format!("{DIR}/dep.ets"), "export const dep_val = 1;\n");
    fixture.write(
        &format!("{DIR}/sub/thing.ets"),
        "export const thing_val = 1;\n",
    );
    fixture.write(
        "entry/libs/thing.ets",
        "export const thing_val = 1;\nexport const other_val = 2;\n",
    );
    fixture
}

/// `alpha.ets` carries `clause` and `zulu.ets` is an in-root target. The names
/// are chosen so the schedule *shows* whether the clause created an edge:
/// dependency-first emits `zulu` first when there is one, and the path
/// tie-break emits `alpha` first when there is not.
fn edge_clause_fixture(clause: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/alpha.ets"), clause);
    fixture.write(&format!("{DIR}/zulu.ets"), "export const zulu_val = 1;\n");
    fixture
}

/// A project with an installed package (`entry/oh_modules/pkg`, entry
/// `index.ets`), a target importing it by package name, and three ordinary
/// targets so a directory budget can be spent before the package's directory
/// is listed.
fn package_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "entry/oh_modules/pkg/oh-package.json5",
        "{ \"name\": \"pkg\", \"version\": \"1.0.0\", \"main\": \"index.ets\" }\n",
    );
    fixture.write(
        "entry/oh_modules/pkg/index.ets",
        "export const packed = 1;\n",
    );
    fixture.write(
        &format!("{DIR}/p.ets"),
        "import { packed } from 'pkg';\nexport const use = packed;\n",
    );
    for (name, next) in [("q1", "q2"), ("q2", "q3"), ("q3", "")] {
        let text = if next.is_empty() {
            "export const value = 1;\n".to_string()
        } else {
            format!("import {{ value as next }} from './{next}';\nexport const value = next;\n")
        };
        fixture.write(&format!("{DIR}/{name}.ets"), &text);
    }
    fixture
}

// ------------------------------------------------------------- assertions

/// The schedule as project-root-relative paths, group by group.
fn schedule_view(root: &Path, schedule: &[ScheduleGroup]) -> Vec<Vec<String>> {
    schedule
        .iter()
        .map(|group| {
            group
                .targets()
                .iter()
                .map(|path| {
                    path.strip_prefix(root)
                        .unwrap_or(path)
                        .components()
                        .map(|component| component.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .collect()
        })
        .collect()
}

fn page(name: &str) -> String {
    format!("{DIR}/{name}")
}

/// Every target of `groups`, flattened and sorted: the partition witness (a
/// schedule must lose and duplicate nothing).
fn flattened(groups: &[Vec<String>]) -> Vec<String> {
    let mut all: Vec<String> = groups.iter().flatten().cloned().collect();
    all.sort();
    all
}

// ------------------------------------------------------------- attribution

/// Planning lowers nothing: over the fixture's five targets it executes five
/// imports-only reads and **zero** module loads, ItemTrees or DefMaps.
///
/// This is the pin the planner exists for. A planner that called
/// [`ModuleGraph::load`] per target would instead report zero imports-only
/// reads and five of each lowering; the assertions below name every kind whose
/// count would move if planning went back to loading modules.
#[test]
fn planning_reads_imports_only_and_lowers_no_module() {
    let fixture = import_fixture();
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    assert_eq!(report.targets(), 5, "five files below the source root");
    assert_eq!(report.checked(), 5, "every target is answerable");
    let view = schedule_view(fixture.root(), &session.schedule());
    assert_eq!(
        view,
        vec![
            vec![page("A.ets"), page("B.ets")],
            vec![page("C.ets")],
            vec![page("D.ets")],
            vec![page("E.ets")],
        ],
        "the schedule itself: the cycle is one group, the two tails that depend on it follow, \
         and the free target is last by the path tie-break"
    );
    // The counters are a real read, not a hollow one: a reader that answered
    // "no bindings" would emit five singleton groups in path order instead.
    assert!(
        view.iter().any(|group| group.len() > 1),
        "a schedule with no multi-target group is the flat order an empty reader produces"
    );
    assert_eq!(
        flattened(&view),
        ["A.ets", "B.ets", "C.ets", "D.ets", "E.ets"]
            .iter()
            .map(|name| page(name))
            .collect::<Vec<_>>(),
        "the schedule partitions the targets: nothing lost, nothing duplicated"
    );

    // One imports-only read per planned target, and nothing else lowered.
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::new(5, 0),
        "planning reads the imports of every published target exactly once"
    );
    assert_eq!(
        session.planning_stat(QueryKind::ItemTree),
        QueryStat::ZERO,
        "planning must not lower an ItemTree"
    );
    assert_eq!(
        session.planning_stat(QueryKind::DefMap),
        QueryStat::ZERO,
        "planning must not lower a DefMap"
    );
    assert_eq!(
        session.planning_stat(QueryKind::ModuleGraphLoad),
        QueryStat::ZERO,
        "planning must not perform a full module load"
    );
    assert_eq!(
        session.planning_stat(QueryKind::Body),
        QueryStat::ZERO,
        "planning lowers no body map"
    );
    assert_eq!(
        session.planning_stat(QueryKind::Inference),
        QueryStat::ZERO,
        "planning runs no inference"
    );
    // The parse is still planning's: the imports-only read goes through the
    // snapshot's parse entry point, so each target is parsed once and every
    // later reader of that file asks the host's parse cache over the same key.
    assert_eq!(
        session.planning_stat(QueryKind::Parse),
        QueryStat::new(5, 0),
        "planning parses each target through the snapshot's parse entry point"
    );
    // The whole of planning's counted work is one parse and one clause walk per
    // target: nothing else scales with the target count.
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports).executions
            + session.planning_stat(QueryKind::Parse).executions,
        2 * report.targets(),
        "the whole of planning's counted work is one parse and one clause walk per target"
    );
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "planning reads the snapshot's frozen inputs, never the provider"
    );

    // The chunked-read bookkeeping is unchanged in meaning: one chunk, five
    // targets resident, no more of the project than that.
    assert_eq!(session.planning_chunks(), 1);
    assert_eq!(session.peak_planning_modules(), 5);
    assert_eq!(
        session.planning_stats(),
        QueryKind::ALL.map(|kind| session.planning_stat(kind)),
        "the array form and the per-kind form are the same numbers, in ALL order"
    );
}

// ------------------------------------------------------------- equivalence

/// The clause shapes every import pin below shares: the clause's source text,
/// and the specifiers a planner may resolve for it — the **load's** specifier
/// set, written out by hand from the two extraction rules, not read back from
/// either lowering.
///
/// The rule the list encodes: the load takes a clause's specifier from the
/// parser's outline (`Module::items[].module_path`), and the planner resolves a
/// clause's specifier once per binding the clause walk found. So a clause the
/// outline marks malformed with no specifier contributes nothing even when the
/// clause walk finds its string token, and a clause that binds no name (a
/// side-effect import) has no binding to resolve at all.
type Shape = (&'static str, &'static str, &'static [&'static str]);

const SHAPES: &[Shape] = &[
    ("Default", "import d from './x';\n", &["./x"]),
    ("Named", "import { a, b as c } from './x';\n", &["./x"]),
    ("Namespace", "import * as ns from './x';\n", &["./x"]),
    ("SideEffect", "import './x';\n", &[]),
    ("TypeOnly", "import type { T } from './x';\n", &["./x"]),
    (
        "TypeOnlyStar",
        "import type * as TS from './x';\n",
        &["./x"],
    ),
    ("DefaultAndNamed", "import d, { a } from './x';\n", &["./x"]),
    (
        "DefaultAndNamespace",
        "import d, * as ns from './x';\n",
        &["./x"],
    ),
    (
        "MultipleClauses",
        "import './x';\nimport { a } from './x';\n",
        &["./x"],
    ),
    (
        "ReExportClause",
        "export { a } from './x';\nexport * from './x';\n",
        &[],
    ),
    ("MalformedList", "import { from './x';\n", &[]),
    ("MalformedNoSpecifier", "import { a };\n", &[]),
    ("MalformedNoImport", "imports { a } from './x';\n", &[]),
    ("EmptyNames", "import {} from './x';\n", &[]),
    (
        "AliasedKeywordish",
        "import { as as type } from './x';\n",
        &["./x"],
    ),
    ("RequireForm", "import req = require('./x');\n", &[]),
    ("ImportTypeDefault", "import type D from './x';\n", &["./x"]),
    ("ImportEqualsNoString", "import req = require(x);\n", &[]),
    (
        "RequireAfterOrdinary",
        "import { a } from './x';\nimport req = require('./x');\n",
        &["./x"],
    ),
    // Shapes the clause walk and the outline can disagree about, plus shapes
    // whose clauses share a line, a newline or a CRLF.
    (
        "NamedNoAlias",
        "import { sierra } from './dep';\n",
        &["./dep"],
    ),
    (
        "DuplicatedBinding",
        "import { sierra } from './dep';\nimport { sierra } from './dep';\n",
        &["./dep", "./dep"],
    ),
    (
        "UnicodeSpecifier",
        "import { tango } from './d\u{e9}p';\n",
        &["./d\u{e9}p"],
    ),
    (
        "NewlineInsideClause",
        "import\n{\n  uniform\n}\nfrom\n'./dep';\n",
        &["./dep"],
    ),
    ("ExportStarFrom", "export * from './dep';\n", &[]),
    (
        "TypeOnlyNamed",
        "import type { Whiskey } from './dep';\n",
        &["./dep"],
    ),
    ("MalformedTruncated", "import { zulu, alfa as", &[]),
    ("EmptyFile", "", &[]),
    (
        "ParseErrorElsewhere",
        "import { bravo } from './dep';\nconst charlie: = 1;\nclass {{{ \n",
        &["./dep"],
    ),
    (
        "SeveralClausesAndCode",
        "import './dep';\nimport { delta } from './dep';\nimport echo from './dep';\n\
         export const foxtrot = delta + echo;\n",
        &["./dep", "./dep"],
    ),
    (
        "SideEffectOnly",
        "import './dep';\nexport const golf = 1;\n",
        &[],
    ),
    (
        "CrlfEverything",
        "import { hotel } from './dep';\r\nimport india from './dep';\r\n\
         export const juliett = hotel + india;\r\n",
        &["./dep", "./dep"],
    ),
];

/// How many shapes carry a binding whose specifier the load withheld: the two
/// import-equals forms and the clauses whose outline item has no specifier (the
/// malformed truncated forms and the require-after-ordinary clause). The list
/// above carries that many, so a shape list that stopped exercising the
/// disagreement fails.
///
/// The type-only default form used to be the second withheld shape; once the
/// outline records its specifier it moves into the ordinary half of the table
/// above.
const SHAPES_WITH_WITHHELD_SPECIFIERS: usize = 5;

/// Every import shape publishes **both** reads, and the two agree about the
/// file they answer for: same list, same order, same specifier text, same
/// binding kind, same imported name, same ranges.
///
/// What this pin can and cannot see, stated because it matters: a change the
/// two clause walks share is invisible to an implementation-vs-implementation
/// comparison. The independent, source-level property — the planner's
/// specifiers against the parser's own outline — is pinned by
/// [`planner_specifiers_are_the_loaders_outline_specifiers`] and
/// [`planner_specifiers_are_paired_to_their_clauses_by_span`], and the
/// whole-struct oracle derived from the source text is
/// [`imports_of_matches_bindings_derived_from_the_source_text`].
#[test]
fn both_import_reads_are_published_for_every_shape_and_agree_on_identity() {
    let fixture = Fixture::new();
    // Dependencies so every specifier names a real file.
    fixture.write(&format!("{DIR}/x.ets"), "export const a = 1;\n");
    fixture.write(&format!("{DIR}/dep.ets"), "export const delta = 1;\n");
    fixture.write(&format!("{DIR}/d\u{e9}p.ets"), "export const tango = 1;\n");
    for (name, text, _) in SHAPES {
        fixture.write(&format!("{DIR}/{name}.ets"), text);
    }

    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let mut compared = 0usize;
    let mut with_bindings = 0usize;
    for (name, _, _) in SHAPES {
        let path = fixture.root().join(page(&format!("{name}.ets")));
        let imports = graph
            .imports_of(&path)
            .unwrap_or_else(|| panic!("{name} must publish an imports-only read"));
        let loaded = graph
            .load(&path)
            .unwrap_or_else(|| panic!("{name} must publish a full load"));
        assert_eq!(
            imports.imports, loaded.tree.imports,
            "{name}: the imports-only lowering must answer exactly what ItemTree::imports \
             answers"
        );
        assert_eq!(imports.path, loaded.path, "{name}: same file identity");
        assert_eq!(imports.uri, loaded.uri, "{name}: same URI spelling");
        compared += 1;
        if !imports.imports.is_empty() {
            with_bindings += 1;
        }
    }
    assert_eq!(compared, SHAPES.len(), "every shape was compared");
    assert!(
        with_bindings >= 10,
        "only {with_bindings} of {compared} shapes produced bindings: the shape list stopped \
         exercising the clause walk"
    );

    // The two reads have their own memos: the imports-only answer was already
    // taken above, so a repeat is a hit on *its* memo, and the full load did
    // not answer for it (a full load is a different query).
    let before = snapshot.query_stat(QueryKind::ModuleImports);
    let before_loads = snapshot.query_stat(QueryKind::ModuleGraphLoad);
    assert!(
        graph
            .imports_of(&fixture.root().join(page("Default.ets")))
            .is_some()
    );
    assert_eq!(
        snapshot.query_stat(QueryKind::ModuleImports),
        QueryStat::new(before.executions, before.hits + 1),
        "a repeated imports-only read is served by its own memo"
    );
    assert_eq!(
        snapshot.query_stat(QueryKind::ModuleGraphLoad),
        before_loads,
        "an imports-only read records no module load, not even a hit"
    );
}

/// **The source-truth property: the planner resolves the load's specifiers,
/// not the clause walk's.**
///
/// Resolution is the only part of the planner's read that can leave the frozen
/// inputs, and it can only leave them for a specifier the **load** never
/// probed. The load takes its specifiers from the parser's outline
/// (`Module::items[].module_path`); the planner takes them from
/// [`ModuleImports::planner_specifiers`].
///
/// Two independent expectations hold this:
///
/// * the hand-written expectation per shape in [`SHAPES`], derived from the two
///   extraction rules rather than read back from either lowering — it is the
///   specification, so a common-mode change to both clause walks cannot satisfy
///   it;
/// * the source-derived direction, re-parsed here from the fixture's own text:
///   every specifier the planner may resolve is one the outline reported. The
///   converse does not hold for every clause — a side-effect import's specifier
///   is followed by the load but has no binding to resolve, and the planner has
///   never resolved one — so the expectation table, not the outline set, is the
///   exact oracle.
#[test]
fn planner_specifiers_are_the_loaders_outline_specifiers() {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/x.ets"), "export const a = 1;\n");
    for (name, text, _) in SHAPES {
        fixture.write(&format!("{DIR}/{name}.ets"), text);
    }

    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let mut compared = 0usize;
    let mut withheld_shapes = 0usize;
    for (name, text, expected) in SHAPES {
        let path = fixture.root().join(page(&format!("{name}.ets")));
        let imports = graph
            .imports_of(&path)
            .unwrap_or_else(|| panic!("{name} must publish an imports-only read"));

        let mut planned: Vec<String> = imports.planner_specifiers().map(str::to_string).collect();
        planned.sort();
        planned.dedup();
        let mut want: Vec<String> = expected
            .iter()
            .map(|specifier| (*specifier).to_string())
            .collect();
        want.sort();
        want.dedup();
        assert_eq!(
            planned, want,
            "{name}: the specifiers a planner may resolve must be the load's specifier set"
        );

        // The source-derived half: re-parse this file's own text and read the
        // outline the way the load reads it. The planner may resolve nothing
        // outside that set, whatever the expectation table says.
        let config = snapshot
            .parse_config_for_path(&path)
            .unwrap_or_else(|| panic!("{name} has a parse config"));
        let parsed = parse_with_config(text, config);
        let outline: Vec<String> = parsed
            .module
            .items
            .iter()
            .filter(|item| item.kind == ItemKind::Import)
            .filter_map(|item| item.module_path().map(str::to_string))
            .collect();
        for specifier in &planned {
            assert!(
                outline.contains(specifier),
                "{name}: the planner may not resolve {specifier:?}, which the load's own outline \
                 extraction never reported"
            );
        }
        if imports.imports().len() > imports.planner_specifiers().count() {
            withheld_shapes += 1;
        }
        compared += 1;
    }
    assert_eq!(compared, SHAPES.len(), "every shape was compared");
    assert_eq!(
        withheld_shapes, SHAPES_WITH_WITHHELD_SPECIFIERS,
        "the number of shapes carrying a withheld specifier moved: the shape list no longer \
         exercises the two extraction rules' disagreement"
    );
}

/// The `occurrence`-th occurrence of `needle` in `text`, as a byte range.
///
/// This is the independent oracle of the source-derived expectation below: the
/// ranges come from the source text, not from either lowering.
fn span(text: &str, needle: &str, occurrence: usize) -> TextRange {
    let mut from = 0usize;
    for seen in 0..=occurrence {
        let at = text[from..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} #{occurrence} not in {text:?}"))
            + from;
        if seen == occurrence {
            return range(at, at + needle.len());
        }
        from = at + needle.len();
    }
    unreachable!("the loop returns at `occurrence`")
}

fn range(start: usize, end: usize) -> TextRange {
    TextRange::new((start as u32).into(), (end as u32).into())
}

/// An expected binding whose ranges are located in `text` by occurrence.
fn expected(
    text: &str,
    binding: &str,
    binding_occurrence: usize,
    imported: ExpectedImport<'_>,
    specifier: &str,
) -> ImportBinding {
    let binding_range = span(text, binding, binding_occurrence);
    let imported = match imported {
        ExpectedImport::Default => ImportedName::Default,
        ExpectedImport::Namespace => ImportedName::Namespace,
        ExpectedImport::Named(name, occurrence) => ImportedName::Named {
            name: name.to_string(),
            name_range: span(text, name, occurrence),
        },
    };
    ImportBinding {
        binding: binding.to_string(),
        binding_range,
        imported,
        specifier: specifier.to_string(),
        // Every hand-written shape here is an **ordinary** clause, so its space
        // is the constant one. The space is the clause header's
        // (`importClause.isTypeOnly`), and stating it here rather than deriving
        // it keeps this oracle independent of the lowering it checks: a
        // `type`-modified shape added to the hand list would mismatch the
        // constant and force its own expectation, which is the intent.
        space: SymbolSpaces::VALUE | SymbolSpaces::TYPE,
    }
}

/// The imported name an expectation names.
enum ExpectedImport<'a> {
    Default,
    Namespace,
    Named(&'a str, usize),
}

/// Eight shapes whose expected bindings are written out by hand in one `.ets`
/// file (`shapes_hand.ets`), exercised as one file so the clause walk's
/// cross-clause behaviour is covered too.
const HAND_SHAPES: &str = "import delta from './dep';\nimport { echo as foxtrot } from './dep';\nimport * as golf from './dep';\nimport './dep';\nexport { hotel } from './dep';\nimport { india } from \"./dep\";\nimport /* note */ {\r\n  juliett, // trailing\r\n  kilo as lima\r\n} from './dep';\r\nconst mike = foxtrot;\n";

/// **Equivalence against the source text.** The same `shapes_hand.ets` file's
/// bindings, written out by hand with every range located in the source text
/// by token occurrence: a common-mode change to *both* clause walks (the shape
/// an implementation-vs-implementation comparison cannot see) still fails
/// here.
///
/// The comparison value is the **whole** [`ImportBinding`] struct
/// (`PartialEq` covers `binding`, `binding_range`, `imported` — including a
/// named import's `name_range` — `specifier` and `space`). Comparing text alone
/// would miss a range drift, which is what the diagnostic paths read.
#[test]
fn imports_of_matches_bindings_derived_from_the_source_text() {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/dep.ets"), "export const sierra = 1;\n");
    fixture.write(&format!("{DIR}/shapes_hand.ets"), HAND_SHAPES);
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let path = fixture.root().join(page("shapes_hand.ets"));
    let imports = graph.imports_of(&path).expect("shapes_hand is published");

    let text = HAND_SHAPES;
    let expected_bindings = vec![
        expected(text, "delta", 0, ExpectedImport::Default, "./dep"),
        expected(
            text,
            "foxtrot",
            0,
            ExpectedImport::Named("echo", 0),
            "./dep",
        ),
        expected(text, "golf", 0, ExpectedImport::Namespace, "./dep"),
        expected(text, "india", 0, ExpectedImport::Named("india", 0), "./dep"),
        expected(
            text,
            "juliett",
            0,
            ExpectedImport::Named("juliett", 0),
            "./dep",
        ),
        expected(text, "lima", 0, ExpectedImport::Named("kilo", 0), "./dep"),
    ];
    // The hand-written file also carries an `export { hotel } from './dep'`
    // (a re-export, which binds nothing here) and a side-effect-only clause
    // (`import './dep'`, which binds nothing at all).
    assert_eq!(
        imports.imports(),
        expected_bindings.as_slice(),
        "the eight-clause file's bindings, in source order, with ranges from the text"
    );
    assert_eq!(
        imports.imports().len(),
        6,
        "the re-export and the side-effect-only clause contribute no binding"
    );
    // The single-clause shapes, one hand-written expectation each: the same
    // checker, so a common-mode change to both clause walks still fails.
    check_hand_shape(
        &fixture,
        "hand_default",
        "import delta from './dep';\n",
        &[("delta", 0, ExpectedImport::Default, "./dep")],
    );
    check_hand_shape(
        &fixture,
        "hand_named_alias",
        "import { echo as foxtrot } from './dep';\n",
        &[("foxtrot", 0, ExpectedImport::Named("echo", 0), "./dep")],
    );
    check_hand_shape(
        &fixture,
        "hand_namespace",
        "import * as golf from './dep';\n",
        &[("golf", 0, ExpectedImport::Namespace, "./dep")],
    );
    check_hand_shape(&fixture, "hand_side_effect", "import './dep';\n", &[]);
    check_hand_shape(
        &fixture,
        "hand_export_from",
        "export { hotel } from './dep';\n",
        &[],
    );
    check_hand_shape(
        &fixture,
        "hand_double_quoted",
        "import { india } from \"./dep\";\n",
        &[("india", 0, ExpectedImport::Named("india", 0), "./dep")],
    );
    check_hand_shape(
        &fixture,
        "hand_crlf",
        "import {\r\n  juliett,\r\n  kilo as lima\r\n} from './dep';\r\n",
        &[
            ("juliett", 0, ExpectedImport::Named("juliett", 0), "./dep"),
            ("lima", 0, ExpectedImport::Named("kilo", 0), "./dep"),
        ],
    );
    check_hand_shape(
        &fixture,
        "hand_truncated_list",
        "import { from './dep';\n",
        &[],
    );
}

/// One hand-written shape: write it into the fixture, plan and load it, and
/// compare the imports-only answer against the expectations, whose ranges are
/// located in `text` by token occurrence.
fn check_hand_shape(
    fixture: &Fixture,
    name: &str,
    text: &str,
    bindings: &[(&str, usize, ExpectedImport<'_>, &str)],
) {
    fixture.write(&format!("{DIR}/{name}.ets"), text);
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let path = fixture.root().join(page(&format!("{name}.ets")));
    let imports = graph
        .imports_of(&path)
        .unwrap_or_else(|| panic!("{name} must publish an imports-only read"));
    let expected_bindings: Vec<ImportBinding> = bindings
        .iter()
        .map(|(binding, occurrence, imported, specifier)| {
            let imported = match imported {
                ExpectedImport::Default => ExpectedImport::Default,
                ExpectedImport::Namespace => ExpectedImport::Namespace,
                ExpectedImport::Named(imported, occurrence) => {
                    ExpectedImport::Named(imported, *occurrence)
                }
            };
            expected(text, binding, *occurrence, imported, specifier)
        })
        .collect();
    assert_eq!(
        imports.imports(),
        expected_bindings.as_slice(),
        "{name}: bindings and ranges derived from the source text"
    );
}

/// The specifiers the planner may resolve for `parsed`, derived **from the
/// parser's own outline** rather than from the reader: for each top-level
/// `import` item, that item's specifier repeated once per binding the clause
/// walk reported inside the item's own span.
///
/// This is the specification of the parallel list (the load's extraction paired
/// by clause span), written from the outline's item range and module specifier
/// plus the public binding list, so it catches a span pairing that would
/// silently drop a legitimate edge as well as a specifier that drifted from the
/// outline's text.
fn outline_expected_specifiers(
    parsed: &ParseOutput,
    imports: &[ImportBinding],
) -> Vec<Option<String>> {
    let mut expected = Vec::new();
    for item in parsed
        .module
        .items
        .iter()
        .filter(|item| item.kind == ItemKind::Import)
    {
        let count = imports
            .iter()
            .filter(|binding| {
                item.range.contains_range(binding.binding_range)
                    || item.range.contains_range(binding.imported_name_range())
            })
            .count();
        for _ in 0..count {
            expected.push(item.module_specifier.clone());
        }
    }
    expected
}

/// **The planner's specifier list is the outline's, per clause** (the span
/// pairing).
///
/// `ModuleImports` carries a second list, paired to the bindings by the
/// **clause span**: for each binding, the specifier the parser's own outline
/// item carrying that clause reported. This pin derives that expectation
/// independently — from the outline's item range and module specifier and the
/// public binding list, with its own span arithmetic — and compares. It
/// therefore catches three different failures: a span pairing that misses a
/// clause (the planner would silently drop a legitimate edge), a specifier text
/// that drifted from the outline's, and a per-clause binding count that does
/// not match.
///
/// The awkward shapes are the point: a clause with no semicolon, with a
/// trailing comment, at EOF, with a block comment before the `;`, two clauses
/// on one line, and a clause followed by a declaration on the same line — all
/// spans where a pairing that guessed could silently pair the wrong item.
///
/// The corpus's two extremes are spelled out at the end. The `require` form is
/// the one binding-bearing clause whose outline item reports **no** specifier,
/// so the planner withholds its edge (the fail-closed branch). The type-only
/// default form's clause walk specifier is unchanged, while the outline reports
/// the same text, so the planner carries exactly that one edge.
#[test]
fn planner_specifiers_are_paired_to_their_clauses_by_span() {
    const AWKWARD: &[(&str, &str)] = &[
        (
            "no_semicolon",
            "import { delta } from './dep'\nexport const x = delta;\n",
        ),
        (
            "trailing_comment",
            "import { delta } from './dep'; // note\nexport const x = delta;\n",
        ),
        ("eof_no_newline", "import { delta } from './dep';"),
        (
            "block_comment_before_semi",
            "import { delta } from './dep' /* c */;\nexport const x = delta;\n",
        ),
        (
            "two_clauses_one_line",
            "import { delta } from './dep'; import { sierra } from './dep';\nexport const x = delta;\n",
        ),
        (
            "clause_then_declaration_one_line",
            "import { delta } from './dep'; export const x = delta;\n",
        ),
        (
            "crlf_no_semicolon",
            "import { delta } from './dep'\r\nexport const x = delta;\r\n",
        ),
        (
            // Two clauses on one line with **different** specifier texts. This
            // is the shape a pairing that guessed (`outline.first()` /
            // `outline.last()`) gets wrong while every same-specifier corpus
            // still passes: it is what makes this pin own the span pairing, not
            // just the per-clause specifier text.
            "two_clauses_two_specifiers",
            "import { delta } from './dep'; import { tango } from './d\u{e9}p';\nexport const x = delta + tango;\n",
        ),
        (
            // A `type`-modified clause whose outline item reports no specifier:
            // the fail-closed branch of the pairing on the modifier path.
            "type_default_withheld",
            "import type { Whiskey };\n",
        ),
    ];

    let fixture = Fixture::new();
    fixture.write(
        &format!("{DIR}/dep.ets"),
        "export const delta = 1;\nexport const sierra = 2;\n",
    );
    fixture.write(&format!("{DIR}/d\u{e9}p.ets"), "export const tango = 1;\n");
    fixture.write(&format!("{DIR}/shapes_hand.ets"), HAND_SHAPES);
    for (name, text, _) in SHAPES {
        fixture.write(&format!("{DIR}/{name}.ets"), text);
    }
    for (name, text) in AWKWARD {
        fixture.write(&format!("{DIR}/{name}.ets"), text);
    }

    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let mut with_a_specifier = 0usize;
    let mut withheld_names: Vec<&str> = Vec::new();
    for name in std::iter::once("shapes_hand")
        .chain(SHAPES.iter().map(|(name, _, _)| *name))
        .chain(AWKWARD.iter().map(|(name, _)| *name))
    {
        let path = fixture.root().join(page(&format!("{name}.ets")));
        let parsed = snapshot.parse_file(&path).expect("parsed");
        let imports = graph.imports_of(&path).expect("published");
        // The expectation, from the outline: one entry per binding inside each
        // outline import item's own span, `None` where the item reported none.
        let expected_all = outline_expected_specifiers(&parsed.output, imports.imports());
        let expected: Vec<String> = expected_all.iter().flatten().cloned().collect();
        let got: Vec<String> = imports.planner_specifiers().map(str::to_string).collect();
        assert_eq!(
            got,
            expected,
            "{name}: the planner's specifier list must be the outline's, paired by clause span \
             (bindings: {:?})",
            imports
                .imports()
                .iter()
                .map(|binding| (&binding.binding, &binding.specifier))
                .collect::<Vec<_>>()
        );
        if !got.is_empty() {
            with_a_specifier += 1;
        }
        if expected_all.iter().any(Option::is_none) {
            withheld_names.push(name);
        }
    }
    assert_eq!(
        with_a_specifier, 28,
        "exactly the shapes whose outline reported a specifier for a clause with bindings produced \
         a planner specifier; a move here means the list or the pairing changed for ordinary \
         clauses"
    );
    withheld_names.sort_unstable();
    assert_eq!(
        withheld_names,
        [
            "ImportEqualsNoString",
            "MalformedNoSpecifier",
            "MalformedTruncated",
            "RequireAfterOrdinary",
            "RequireForm",
            "type_default_withheld",
        ],
        "exactly these shapes carry a binding-bearing clause whose outline item reported no \
         specifier, so exactly these exercise the pairing's fail-closed branch: the import-equals \
         forms plus the clauses that bind a name without an outline specifier. The exact set \
         means a corpus change cannot satisfy this assertion vacuously"
    );

    // The require form: the one clause form the load's extraction reports no
    // specifier for. The binding list keeps the clause walk's specifier; the
    // planner withholds it and the outline-derived expectation is a lone
    // `None`.
    {
        let path = fixture.root().join(page("RequireForm.ets"));
        let imports = graph.imports_of(&path).expect("published");
        assert_eq!(imports.imports().len(), 1, "RequireForm");
        assert_eq!(imports.imports()[0].binding, "req", "RequireForm");
        assert_eq!(
            imports.imports()[0].specifier,
            "./x",
            "RequireForm: the clause walk still reads the string token"
        );
        assert_eq!(
            imports.planner_specifiers().count(),
            0,
            "RequireForm: and the planner may not resolve it"
        );
        let parsed = snapshot.parse_file(&path).expect("parsed");
        assert_eq!(
            outline_expected_specifiers(&parsed.output, imports.imports()),
            vec![None],
            "RequireForm: the outline itself reports no specifier for the clause"
        );
    }

    // The type-only default form: the clause walk's specifier is unchanged, and
    // the outline reports the *same* text, so the planner carries exactly that
    // one edge.
    {
        let path = fixture.root().join(page("ImportTypeDefault.ets"));
        let imports = graph.imports_of(&path).expect("published");
        assert_eq!(imports.imports().len(), 1, "ImportTypeDefault");
        assert_eq!(
            imports.imports()[0].binding,
            "D",
            "ImportTypeDefault: the clause binds the default name, never the modifier"
        );
        assert_eq!(
            imports.imports()[0].specifier,
            "./x",
            "ImportTypeDefault: the clause walk still reads the string token"
        );
        assert_eq!(
            imports.planner_specifiers().collect::<Vec<_>>(),
            ["./x"],
            "ImportTypeDefault: the outline reports the specifier, so the planner carries it"
        );
        let parsed = snapshot.parse_file(&path).expect("parsed");
        assert_eq!(
            outline_expected_specifiers(&parsed.output, imports.imports()),
            vec![Some("./x".to_string())],
            "ImportTypeDefault: the outline-derived expectation is the same one specifier"
        );
    }
}

// ----------------------------------------------------------- frozen inputs

/// A target the bounded load never published is skipped, and skipped without a
/// read.
///
/// The load's file budget stops after `g1`, so `g2` and `g3` are enumerated as
/// check targets but have no published text; the checker itself answers
/// `unreadable` for them (it reads published inputs only). Planning must agree,
/// and must not quietly read the files from disk to plan them: the fixture is a
/// three-target cycle, so a planner that read the unpublished files would join
/// all three into one cycle group — while a planner that honours the frozen
/// inputs reads no imports of `g2` or `g3` at all and emits three singleton
/// groups, with only `g1`'s import of `g2` ordering one of them.
///
/// That is what makes this pin load-bearing rather than incidental: the
/// observable difference is a *schedule* difference, so an implementation that
/// reads the provider behind the load's budget cannot pass it, whatever its
/// counters say.
#[test]
fn planning_skips_a_target_the_bounded_load_never_published_without_reading_it() {
    let fixture = budget_fixture();
    let budget = LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    };
    let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
    let report = session.run();

    assert!(report.truncated(), "the file budget truncates the load");
    assert_eq!(
        report.targets(),
        3,
        "all three files are enumerated as targets"
    );
    assert_eq!(
        report.unreadable(),
        [
            "entry/src/main/ets/pages/g2.ets",
            "entry/src/main/ets/pages/g3.ets"
        ],
        "the checker answers `unreadable` for the unpublished pair"
    );
    assert_eq!(report.checked(), 1);

    assert_eq!(
        session.planning_provider_reads(),
        0,
        "planning must not reach the provider for a target the load left unpublished"
    );
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::new(1, 0),
        "only the published target is planned"
    );
    assert_eq!(
        session.planning_stat(QueryKind::ModuleGraphLoad),
        QueryStat::ZERO,
        "planning loads no module, published or not"
    );
    assert_eq!(
        schedule_view(fixture.root(), &session.schedule()),
        vec![
            vec![page("g2.ets")],
            vec![page("g1.ets")],
            vec![page("g3.ets")]
        ],
        "the unpublished targets contribute no edge of their own: g1's import of g2 still \
         resolves (against the published listing) and orders g2 first, but the three targets are \
         singletons — not the g1/g2/g3 cycle group that reading the unpublished files from the \
         provider would produce"
    );
    assert_eq!(session.peak_planning_modules(), 1);
    assert_eq!(session.planning_chunks(), 1);
}

/// A load that published nothing still plans nothing and reads nothing: the
/// outer gate is what makes the flat schedule of a zero-budget load an absence
/// of planning rather than a failure to plan.
#[test]
fn a_load_that_published_nothing_still_plans_nothing() {
    let fixture = import_fixture();
    let budget = LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    };
    let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
    let report = session.run();

    assert!(report.truncated());
    assert_eq!(report.checked(), 0);
    assert_eq!(
        session.planning_chunks(),
        0,
        "with nothing published there is no graph to read"
    );
    assert_eq!(session.peak_planning_modules(), 0);
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::ZERO,
        "planning reads no imports-only record either"
    );
    assert_eq!(
        session.planning_stat(QueryKind::Parse),
        QueryStat::ZERO,
        "and parses no target: there is nothing to plan"
    );
    assert_eq!(session.planning_provider_reads(), 0);
    let groups = schedule_view(fixture.root(), &session.schedule());
    assert_eq!(
        groups,
        ["A", "B", "C", "D", "E"]
            .iter()
            .map(|name| vec![page(&format!("{name}.ets"))])
            .collect::<Vec<_>>(),
        "an unplannable load schedules every target as its own group, in path order"
    );
}

/// `ModuleImports` is a distinct kind with a distinct name, and the planning
/// boundary attributes each run's reads to that run.
#[test]
fn module_imports_is_a_kind_of_its_own() {
    assert_eq!(QueryKind::ModuleImports.name(), "module_imports");
    assert_eq!(
        QueryKind::ALL[QueryKind::ModuleImports.index()],
        QueryKind::ModuleImports,
        "ALL lists the kind at its own index"
    );
    assert_eq!(QueryKind::COUNT, QueryKind::ALL.len());

    let fixture = import_fixture();
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::ZERO,
        "before a run, planning has read nothing"
    );
    session.run();
    let reads = session.planning_stat(QueryKind::ModuleImports);
    assert!(reads.executions > 0, "a run plans the published targets");
    assert_eq!(
        reads.hits, 0,
        "each target is planned once, so no imports-only read repeats inside one planning \
         graph"
    );

    // Two runs plan the same disk state identically, and the second run's
    // planning reads are attributed to the second run — the counters are
    // captured at that run's planning boundary, not accumulated across runs.
    session.run();
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        reads,
        "a second run over the same disk state plans with the same reads"
    );
}

/// A path the snapshot cannot answer for is not a read of any kind: the
/// imports-only entry point refuses it the same way a module load does.
#[test]
fn an_unanswerable_path_records_no_lowering() {
    let fixture = import_fixture();
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let before = snapshot.query_stat(QueryKind::ModuleImports);

    let missing = fixture.root().join(page("Nope.ets"));
    assert!(
        graph.imports_of(&missing).is_none(),
        "a path with no publishable text is refused"
    );
    assert_eq!(
        snapshot.query_stat(QueryKind::ModuleImports),
        QueryStat::new(before.executions + 1, before.hits),
        "the refusal is one execution — the same reading a failed module load gets"
    );
    assert_eq!(
        snapshot.query_stat(QueryKind::ItemTree),
        QueryStat::ZERO,
        "a refusal lowers nothing"
    );
}

/// The counted contract survives a chunk boundary: more targets than one chunk
/// holds are split into two chunks, and each target is still read exactly once
/// — a per-chunk graph means a per-chunk memo, and neither chunk repeats a read
/// the other already made (they see different targets).
#[test]
fn planning_is_one_imports_read_per_target_across_chunks() {
    let count = PLANNING_CHUNK_TARGETS + 8;
    let fixture = independent_fixture(count);
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    assert_eq!(report.targets(), count);
    assert_eq!(
        session.planning_chunks(),
        2,
        "{count} targets at {PLANNING_CHUNK_TARGETS} per chunk is two chunks"
    );
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::new(count, 0),
        "each of the {count} targets is read once, in whichever chunk holds it"
    );
    assert_eq!(
        session.planning_stat(QueryKind::ModuleGraphLoad),
        QueryStat::ZERO,
        "no chunk loads a module"
    );
    assert_eq!(
        session.peak_planning_modules(),
        PLANNING_CHUNK_TARGETS,
        "the peak is one chunk, never the whole project"
    );
    assert_eq!(
        session.schedule().len(),
        count,
        "independent targets are one group each"
    );
}

// ------------------------------------- the specifiers the load itself saw

/// **The specifier set is the load's, not the clause walk's.**
///
/// Resolution is the only part of the planner's read that can leave the frozen
/// inputs, and it can only leave them for a specifier the **load** never
/// probed. Two import extractions decide that: the load discovers specifiers
/// from the syntax outline (`Module::items[].module_path`), while the planner
/// discovers them from the CST clause walk.
///
/// The import-equals form `import x = require('…')` is the form they still
/// disagree on: its outline item is malformed with **no** specifier (the parser
/// reads the identifier after `import` as the default binding and never reaches
/// the string), while the clause walk scans the clause's tokens and finds it.
/// The load therefore never probes that specifier, and a planner that followed
/// the clause walk would resolve a ladder nothing published. The planner
/// resolves the load's specifier set instead, so nothing is resolved for a
/// clause the load never followed and the read disappears.
///
/// The type-only default form `import type X from '…'` used to be the second
/// such form; the outline now records its specifier, so it sits on the load's
/// side of the split: the identical ladder is probed, published, and resolved
/// without a read. Both clauses stay in the loop so the two directions are on
/// one instrument.
///
/// The control clause carries the *identical* specifier in the ordinary form:
/// the load probes that ladder, publishes it, and the planner still resolves it
/// without reading — the fix must not turn a working resolution off.
#[test]
fn planning_resolves_only_the_specifiers_the_load_reported() {
    for clause in [
        "import victor = require('../../../../libs/thing');\n",
        "import type Xray from '../../../../libs/thing';\n",
    ] {
        let fixture = gap_clause_fixture(clause);
        let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
        let report = session.run();
        assert_eq!(report.targets(), 3, "three files below the source root");
        assert_eq!(report.checked(), 3, "every target is answerable");
        assert_eq!(
            session.planning_provider_reads(),
            0,
            "planning resolves only specifiers the load's own extraction reported: {clause}"
        );
        assert_eq!(
            session.planning_stat(QueryKind::ModuleImports),
            QueryStat::new(3, 0),
            "every target is still read once: the read that disappeared was resolution, not \
             the imports-only read ({clause})"
        );
    }

    // The control: the same specifier in a clause the load does see.
    let control = gap_clause_fixture("import { thing_val } from '../../../../libs/thing';\n");
    let mut session = control.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "the load probed this ladder, so planning reads nothing"
    );
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let victor = control.root().join(page("victor.ets"));
    let imports = graph.imports_of(&victor).expect("victor is published");
    assert_eq!(
        imports.imports().len(),
        1,
        "one binding in the control clause"
    );
    assert_eq!(
        imports.planner_specifiers().collect::<Vec<_>>(),
        ["../../../../libs/thing"],
        "the ordinary clause's specifier is in the planner's list"
    );
    assert!(
        graph
            .resolve_specifier_from(
                imports.path(),
                &imports.imports()[0].specifier,
                TextRange::empty(0u32.into()),
            )
            .is_some(),
        "the ordinary clause still resolves — to a file outside the source roots, so still no edge"
    );
}

/// **The consequence in the schedule, pinned rather than assumed.** Restricting
/// the planner to the load's specifier set can drop an edge the clause walk
/// would have made: a malformed clause whose specifier names a *check target*.
/// The load never followed it (it extracted no specifier), so the planner now
/// models the load's dependency view and the two targets are independent —
/// while the identical specifier in an ordinary clause still orders the
/// dependency first.
///
/// This is the only schedule difference the restriction makes, and it is
/// deliberate: the planner's edges are the load's dependencies. The edge set
/// can only **shrink** relative to the clause walk's, and every removed edge is
/// one the load never followed; a smaller edge set can split a component and
/// reorder independent groups by the documented path tie-break, but it cannot
/// invent an edge, merge two components, or create a cycle. The answers cannot
/// depend on it either — each target is diagnosed from its own published text
/// and the profile — so the only observable is the group listing, which the
/// kernel comparison below confirms.
#[test]
fn a_clause_the_load_never_followed_creates_no_edge() {
    // `alpha → zulu` in the ordinary form: dependency-first emits zulu first.
    let with_edge = edge_clause_fixture("import { zulu_val } from './zulu';\n");
    let mut session = with_edge.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();
    assert_eq!(
        schedule_view(with_edge.root(), &session.schedule()),
        vec![vec![page("zulu.ets")], vec![page("alpha.ets")]],
        "an ordinary clause still orders its dependency first"
    );
    assert_eq!(report.checked(), 2);
    assert!(report.unreadable().is_empty());
    assert_eq!(session.planning_provider_reads(), 0);

    // The same specifier in the require form: the load follows nothing, so the
    // planner follows nothing, and the path tie-break decides.
    let no_edge = edge_clause_fixture("import alpha_req = require('./zulu');\n");
    let mut session = no_edge.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();
    assert_eq!(
        schedule_view(no_edge.root(), &session.schedule()),
        vec![vec![page("alpha.ets")], vec![page("zulu.ets")]],
        "a clause the load never followed contributes no edge"
    );
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "and the dropped edge costs no read: the planner never resolved that specifier"
    );
    assert_eq!(report.checked(), 2, "both targets are still checked");
    assert!(
        report.unreadable().is_empty(),
        "neither target became unreadable"
    );

    // The answer set is the kernel's own: recomputed here from the published
    // text and the profile, per target, with no plan involved. A schedule
    // difference therefore cannot move a diagnostic.
    let snapshot = session.snapshot();
    let mut kernel: Vec<(String, u32, String, String)> = Vec::new();
    for target in no_edge.root().join(DIR).read_dir().unwrap() {
        let path = target.expect("target entry").path();
        let Some(file_id) = snapshot.file_id_for_path(&path) else {
            continue;
        };
        for diagnostic in kernel_diagnostics(&snapshot, file_id, CheckProfile::SyntaxOnly) {
            kernel.push((
                page(
                    path.file_name()
                        .expect("file name")
                        .to_string_lossy()
                        .as_ref(),
                ),
                u32::from(diagnostic.range.start()),
                format!("{:?}", diagnostic.code),
                diagnostic.message,
            ));
        }
    }
    let mut reported: Vec<(String, u32, String, String)> = report
        .diagnostics()
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.path.clone(),
                diagnostic.offset,
                format!("{:?}", diagnostic.code),
                diagnostic.message.clone(),
            )
        })
        .collect();
    kernel.sort();
    reported.sort();
    assert_eq!(
        reported, kernel,
        "the report must be exactly the kernel's per-target answers: the plan decides when a \
         target is checked, never what it answers"
    );
    assert_eq!(
        reported.len(),
        1,
        "the malformed clause itself is the fixture's one diagnostic, and it survives the \
         dropped edge"
    );
}

/// **A published target whose specifier ladder misses reads nothing.**
///
/// A *published* target whose relative specifiers cannot be resolved from the
/// published inputs — one naming a file that does not exist, one naming an
/// extension-less candidate whose real file the load published — still costs
/// planning **zero** provider reads. Resolution is the one part of the
/// planner's read that can leave the frozen inputs, and `resolve_specifier_from`
/// is the entry point that would do it; the load already published the absent
/// candidate and the directory listing, so every probe is answered from them.
#[test]
fn a_published_target_whose_specifier_ladder_misses_reads_nothing() {
    let fixture = Fixture::new();
    fixture.write(
        &format!("{DIR}/a.ets"),
        "import { ghost_val } from './ghost';\nimport { ladder_val } from './ladder';\n\
         export const a_val = 1;\n",
    );
    fixture.write(
        &format!("{DIR}/ladder.ets"),
        "export const ladder_val = 1;\n",
    );
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();
    assert_eq!(report.targets(), 2);
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::new(2, 0),
        "both targets are published and read"
    );
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "resolution against the frozen inputs probes no disk: the load already published the \
         absent candidate and the directory listing"
    );

    // The same shape under a load truncated before the candidate file was
    // read: the published target's ladder still needs no read of its own.
    let fixture = Fixture::new();
    fixture.write(
        &format!("{DIR}/a.ets"),
        "import { ladder_val } from './ladder';\nexport const a_val = 1;\n",
    );
    fixture.write(
        &format!("{DIR}/ladder.ets"),
        "export const ladder_val = 1;\n",
    );
    let budget = LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    };
    let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
    let report = session.run();
    assert!(
        report.truncated(),
        "`ladder.ets` is outside the file budget"
    );
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::new(1, 0),
        "only the published target is planned"
    );
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "the refused candidate is resolved from the published listing, not from disk"
    );
}

/// **A truncated load is observable, and planning reads nothing.**
///
/// The budget cut is reported by the load (`report.truncated()`), so a caller
/// can tell a complete enumeration from a prefix of one. Planning itself now
/// costs **zero provider reads** on every shape: [`ModuleGraph::imports_of`] and
/// [`ModuleGraph::resolve_specifier_from`] are query-phase entries with no
/// provider seam (`R1-NO-QUERY-IO`), so a directory listing the load's budget
/// refused is a missing input, not a read. The reads are what the *load* spends,
/// and the recording provider below shows the load paying them before the
/// planner's zero-read loop runs.
///
/// OLD PREMISE: the planner used to fall back to the provider and re-read the
/// package directory listing (`package_entry_in`) when the truncated load had
/// not published it, so the planning read count was nonzero (measured 3/1/0/0 at
/// `max_dirs` 2/3/4/5) and the test was named "the one remaining planning read".
/// The query phase has no provider fallback now, so that read is structurally
/// gone; the assertions below keep the observability half (the truncation is
/// still reported and the same four targets are still checked) and pin the
/// zero-read planner.
#[test]
fn a_truncated_package_listing_is_observable_but_planning_reads_nothing() {
    let fixture = package_fixture();

    // The untruncated baseline: everything the planner resolves was published,
    // so it reads nothing.
    let mut full = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = full.run();
    assert!(!report.truncated(), "the default budget must not truncate");
    assert_eq!(
        full.planning_provider_reads(),
        0,
        "an untruncated load publishes every ladder the planner walks"
    );
    assert_eq!(report.targets(), 4);
    assert_eq!(report.checked(), report.targets());

    // The truncated shapes: the directory budget is spent before the package's
    // own directory is listed, and the cut is observable in the load's report.
    // Every case checks the same four targets, and planning never reads.
    for max_dirs in [2usize, 3, 4, 5] {
        let budget = LoadBudget {
            max_dirs,
            ..LoadBudget::default()
        };
        let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
        let report = session.run();
        assert!(
            report.truncated(),
            "max_dirs {max_dirs} must truncate this fixture"
        );
        assert_eq!(
            report.targets(),
            4,
            "the enumeration still found every target at max_dirs {max_dirs}"
        );
        assert_eq!(
            report.checked(),
            4,
            "and every target is still checked at max_dirs {max_dirs}: the truncation never moves \
             an answer"
        );
        assert!(report.unreadable().is_empty());
        assert_eq!(
            session.planning_provider_reads(),
            0,
            "at max_dirs {max_dirs} a query-phase import read is 0: the planner has no provider seam"
        );
    }

    // The **load** is what spends the reads; the planner's loop reads nothing.
    // On a recording provider over the same fixture the load's log grows, and
    // the planner's own delta over that snapshot is empty.
    let io = mem_io_of_tree(fixture.root());
    let project = Arc::new(ProjectModel::discover(fixture.root()).expect("the fixture discovers"));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone())
        .with_load_budget(LoadBudget {
            max_dirs: 2,
            ..LoadBudget::default()
        });
    let reads_before_load = io.read_count();
    let load = host.preload_project();
    assert!(
        load.report.truncated,
        "max_dirs 2 truncates the mem load too"
    );
    assert!(
        io.read_count() > reads_before_load,
        "the truncated load is what spent the reads"
    );
    let snapshot = host.snapshot();
    let reads_before_planner = io.read_count();
    let edges = load_specifier_planner_reads(&snapshot, &load.targets);
    assert_eq!(
        io.read_count(),
        reads_before_planner,
        "the planner's read loop reads nothing: its gate skips unpublished targets and the \
         published ladders are frozen inputs"
    );
    assert!(
        edges >= 1,
        "and it still plans the edges the frozen inputs can resolve ({edges} resolved)"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the planner's snapshot reads nothing"
    );
}

// ------------------------------------------- recording-provider probes

/// The project model the recording-provider probes load.
fn mem_project(root: &str, ets: &str) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(root),
        workspace_uri: path_to_uri(Path::new(root)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(root).join("entry"),
            source_root: PathBuf::from(ets),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "planning-load-fixture".to_string(),
    })
}

const MEM_ROOT: &str = "/planning-load/project";
const MEM_ETS: &str = "/planning-load/project/entry/src/main/ets";

/// The planner's per-target gate: published text, whatever the load published.
fn published(snapshot: &AnalysisSnapshot, path: &Path) -> bool {
    snapshot
        .file_id_for_path(path)
        .is_some_and(|file_id| snapshot.text(file_id).is_some())
}

/// The planner's read loop: the frozen-inputs gate, then an imports-only read
/// per published target, resolving the specifiers the load's own extraction
/// reported ([`ModuleImports::planner_specifiers`]).
///
/// This is the production read, transcribed over a snapshot the caller holds;
/// the counter it must agree with is
/// [`CheckSession::planning_provider_reads`].
fn load_specifier_planner_reads(snapshot: &AnalysisSnapshot, targets: &[PathBuf]) -> usize {
    let graph = ModuleGraph::new(snapshot);
    let mut edges = 0usize;
    for path in targets {
        if !published(snapshot, path) {
            continue;
        }
        let Some(imports) = graph.imports_of(path) else {
            continue;
        };
        for specifier in imports.planner_specifiers() {
            if graph
                .resolve_specifier_from(imports.path(), specifier, TextRange::empty(0u32.into()))
                .is_some()
            {
                edges += 1;
            }
        }
    }
    edges
}

/// A snapshot over `io` after one budget-truncated closure load from `seeds` —
/// a fresh snapshot, so a fresh read memo, so a query made on it cannot be
/// served by another snapshot's reads.
fn snapshot_after_load(
    io: &Arc<MemLoaderIo>,
    seeds: &[PathBuf],
    budget: LoadBudget,
    expect_truncated: bool,
) -> AnalysisSnapshot {
    let mut host = AnalysisHost::with_loader_io(
        mem_project(MEM_ROOT, MEM_ETS),
        Arc::new(SdkModel::empty()),
        io.clone(),
    )
    .with_load_budget(budget);
    let report = host.load_reachable(seeds);
    assert_eq!(
        report.truncated,
        expect_truncated,
        "the fixture's budget must {} the load",
        if expect_truncated {
            "truncate"
        } else {
            "allow"
        }
    );
    host.snapshot()
}

fn mem_file(name: &str) -> String {
    format!("{MEM_ETS}/{name}.ets")
}

/// A recording provider holding a copy of a real fixture tree, so the
/// production `ProjectModel` (its `oh_modules` roots included) can be driven
/// over an io whose every read is visible.
fn mem_io_of_tree(root: &Path) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("fixture directory") {
            let path = entry.expect("fixture entry").path();
            if path.is_dir() {
                io.add_dir(path.clone());
                stack.push(path);
            } else {
                let text = std::fs::read_to_string(&path).expect("fixture file text");
                io.add_file(path, text);
            }
        }
    }
    io
}

/// **The frozen-inputs gate and the read loop, where every read is visible.**
/// On one `max_files: 1` load over a three-target cycle: the planner's read
/// loop skips the two targets the load never published, reads the published
/// one through its imports-only entry point, and resolves its import against
/// the published directory listing — performing **zero** provider reads.
///
/// [`CheckSession`] hardcodes the production filesystem provider, so this pin
/// drives the same public entry points (`imports_of`, `resolve_specifier_from`)
/// over a snapshot the recording provider built; the production path is pinned
/// by
/// [`planning_skips_a_target_the_bounded_load_never_published_without_reading_it`].
#[test]
fn the_planner_read_loop_reads_no_provider_behind_the_frozen_inputs() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(mem_file("g1"), module_source("g1", &["g2"]));
    io.add_file(mem_file("g2"), module_source("g2", &["g3"]));
    io.add_file(mem_file("g3"), module_source("g3", &["g1"]));
    let budget = LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    };
    let seeds = vec![PathBuf::from(mem_file("g1"))];
    let targets: Vec<PathBuf> = ["g1", "g2", "g3"]
        .iter()
        .map(|name| PathBuf::from(mem_file(name)))
        .collect();

    let snapshot = snapshot_after_load(&io, &seeds, budget, true);
    assert!(published(&snapshot, &targets[0]), "g1 was published");
    assert!(
        !published(&snapshot, &targets[1]) && !published(&snapshot, &targets[2]),
        "the budget refused the unpublished pair"
    );
    let before = io.read_count();
    let edges = load_specifier_planner_reads(&snapshot, &targets);
    assert_eq!(
        io.read_count() - before,
        0,
        "the planner's loop reads nothing: its gate skips the unpublished targets and the \
         published target's ladder is in the listing the load published"
    );
    assert!(
        edges >= 1,
        "and it still plans the published target's edge ({edges} resolved)"
    );
}

/// **The session's `provider_reads` re-snapshots per call, so it is
/// structurally zero.** It takes a **fresh snapshot** on every call, and a
/// snapshot's read memo is created with it, so the number cannot report what a
/// run or a query did.
///
/// The pin proves the vacuity rather than asserting the zero: it makes a
/// snapshot read the provider (its own `provider_reads()` then moves) and shows
/// the session accessor still answering `0`.
/// [`CheckSession::planning_provider_reads`] is the measurement that is not
/// hollow, because it is captured on the snapshot the run actually planned on.
#[test]
fn session_provider_reads_re_snapshots_per_call() {
    let fixture = budget_fixture();
    let budget = LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    };
    let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
    session.run();

    assert_eq!(
        session.provider_reads(),
        0,
        "the accessor reports zero after a truncated run"
    );

    // Before a read: the fresh snapshot's memo is empty.
    let snapshot = session.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a fresh snapshot starts with an empty read memo"
    );
    // A **loading** read of a target the load enumerated but refused reaches
    // the provider through the snapshot's read memo, and the *snapshot's own*
    // counter moves. `g2.ets` is published in the parent listing the load
    // wrote, but the inputs hold no text for it, so this is a real read. A
    // *query* such as `ModuleGraph::load` would refuse it without reading
    // (`R1-NO-QUERY-IO`); the loading entry is deliberately kept here to show
    // what the re-snapshotting accessor cannot observe.
    let unpublished = fixture.root().join(page("g2.ets"));
    assert!(
        !published(&snapshot, &unpublished),
        "the load budget refused g2, so the snapshot holds no text for it"
    );
    let text = snapshot.input_view().text(&unpublished);
    assert!(
        text.is_some(),
        "the file exists on disk; the loading view reads it"
    );
    assert!(
        snapshot.provider_reads() > 0,
        "the snapshot really did read the provider: {} reads",
        snapshot.provider_reads()
    );
    // The query entry, by contrast, refuses without reading: the read above is
    // a loading read, not a query one.
    assert!(
        ModuleGraph::new(&snapshot).load(&unpublished).is_none(),
        "a query refuses the unpublished target instead of reading"
    );
    // The session accessor, called after the same read, still answers zero:
    // it is a different snapshot with a different memo.
    assert_eq!(
        session.provider_reads(),
        0,
        "the session accessor cannot observe any read: it re-snapshots per call"
    );
    assert!(
        session.planning_provider_reads() == 0 && snapshot.provider_reads() > 0,
        "the planning boundary counter and the re-snapshotting accessor measure different things"
    );
}

/// The dependency relation a watch round reuses along reads the **load's**
/// specifier set, not the planner's: a re-export clause and a literal dynamic
/// import name files that a clause-binding list does not carry, and an answer
/// carried across such an edge would miss a moved surface.
#[test]
fn named_specifiers_are_the_loads_set_not_the_planners() {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/x.ets"), "export const a = 1;\n");
    fixture.write(&format!("{DIR}/dep.ets"), "export const delta = 1;\n");
    fixture.write(
        &format!("{DIR}/Reexport.ets"),
        "export { a } from './x';\nexport * from './dep';\n",
    );
    fixture.write(
        &format!("{DIR}/Dynamic.ets"),
        "export const load = () => import('./dep');\n",
    );

    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();
    let snapshot = session.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let reexport = fixture.root().join(page("Reexport.ets"));
    let imports = graph
        .imports_of(&reexport)
        .expect("Reexport.ets publishes an imports-only read");
    assert_eq!(
        imports.named_specifiers().collect::<Vec<_>>(),
        vec!["./x", "./dep"],
        "both re-export clauses name their module"
    );
    assert!(
        imports.planner_specifiers().next().is_none(),
        "the planner's list carries no re-export specifier — this is the gap the relation covers"
    );

    let dynamic = fixture.root().join(page("Dynamic.ets"));
    let imports = graph
        .imports_of(&dynamic)
        .expect("Dynamic.ets publishes an imports-only read");
    assert_eq!(
        imports.named_specifiers().collect::<Vec<_>>(),
        vec!["./dep"],
        "a literal dynamic import names its module too"
    );
}
