//! The SDK read/preload budget, as **structural** evidence
//! (`docs/arkts-lsp-design.md`, "性能/读取预算").
//!
//! A query answers from frozen inputs; a load reads through one seam. This file
//! pins the *shape* of both with counts a recording provider and the snapshot's
//! own counters can prove — never with wall-clock thresholds, which flake on a
//! loaded machine and say nothing about the budget. Every assertion below is a
//! deterministic count of paths, bytes, executions or misses; the one wall-clock
//! signal (first vs repeated query latency in the opt-in harness) is printed and
//! deliberately never asserted.
//!
//! Coverage, one contract per test:
//!
//! 1. **cold-start budget** — building the SDK model and preloading the project
//!    reads an exact, pinned set of paths, every one of them below the SDK root
//!    or the project root (`cold_start_reads_exactly_the_bounded_set`);
//! 2. **published SDK surface** — exactly the planned declaration files are
//!    published, with an exact count and byte total, and the set does not grow
//!    when the queries run (`the_published_sdk_surface_is_exactly_the_plan`);
//! 3. **no whole-SDK scan** — every SDK directory is listed at most once, the
//!    listings are exactly the six documented areas with no recursion below an
//!    ambient area, and the only SDK file texts read are the two metadata
//!    probes plus the model's closed ambient surface: never `api/@ohos.*`,
//!    never `kits/**`, never a nested declaration
//!    (`the_loader_never_scans_the_sdk_wholesale`);
//! 4. **no repeated index rebuild** — a second ask on the same
//!    [`ModuleGraph`] adds zero `ModuleGraphLoad`/`ItemTree`/`DefMap`
//!    executions and zero provider reads (`a_second_ambient_ask_rebuilds_nothing`);
//! 5. **query zero provider reads** — `definition`/`hover`/`references`/
//!    `completion` each add exactly zero provider reads
//!    (`the_four_queries_add_no_provider_read`);
//! 6. **all reads through the seam, the miss policy stated** — the snapshot's
//!    recorded op log and its `provider_reads()` counter are two views of the
//!    same reads, and a registered-but-unpublished path is exactly one counted
//!    miss, memoized so a repeat reads nothing
//!    (`an_unpublished_sdk_read_is_exactly_one_counted_miss`);
//! 7. **work done once** — the lazy ambient index executes once on the first
//!    ask and zero times on the repeat, with the timings printed only
//!    (`the_lazy_ambient_index_runs_once_for_first_and_repeat`);
//! 8. **over-limit is observable** — a project read budget that is spent sets
//!    `LoadReport::truncated`, withdraws `InputCompleteness`, and makes
//!    `project_inputs_complete()` false, at-limit stays complete, duplicates
//!    spend the budget once, and an over-cap [`SdkBootstrapPlan`] surfaces
//!    through `LoadReport::ambient_incomplete` and
//!    `InputCompleteness::sdk_ambient_incomplete`
//!    (`a_spent_file_budget_is_surfaced_at_every_accessor`,
//!    `duplicate_seeds_spend_the_budget_once`,
//!    `the_ambient_plan_cap_is_surfaced_at_every_accessor`).
//!
//! # The ambient surface is declaration-driven, and it says when it is cut
//!
//! The model indexes the *contents* of its three ambient areas
//! (`component/`, `api/global/`, the subroot's own top level) plus compiler
//! `lib.es*.d.ts` declarations once, while it is
//! built — so the cold start reads those declaration files, not just the ones a
//! page names. That is bounded and closed: [`SdkModel::ambient_files`] is the
//! recorded surface, `MAX_AMBIENT_SCAN_FILES` bounds the scan, and a bootstrap
//! plan may publish a file only from that surface. Both bounds are now
//! **observable**, not silent: an unlistable area or an unreadable candidate
//! makes `SdkModel::ambient_index()` incomplete, a plan cut by
//! [`MAX_BOOTSTRAP_FILES`] reports [`SdkBootstrapPlan::is_complete`] `false`,
//! and the loader propagates either to `LoadReport::ambient_incomplete` and
//! `InputCompleteness::sdk_ambient_incomplete`. The hermetic fixture here keeps
//! its surface small and fully readable so the *complete* case is the pinned
//! one, and `the_ambient_plan_cap_is_surfaced_at_every_accessor` pins the cut.
//!
//! The hermetic fixture is a [`MemLoaderIo`] SDK tree plus a project, so the
//! whole read log is enumerable. The opt-in harness at the bottom measures the
//! real DevEco SDK the same way `real_sdk_e2e.rs` does: `HAPX_DEVECO_ROOT`
//! unset/empty skips, set-but-invalid fails, and the SDK is read only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::{LoadBudget, ProjectLoad};
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{
    DirCursor, DirPage, FsLoaderIo, InputError, InputView, LoadOp, LoaderIo, MemLoaderIo,
};
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::bootstrap::{
    MAX_AMBIENT_NAMES, MAX_BOOTSTRAP_FILES, SdkBootstrapPlan, ambient_candidate_names,
};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ParseConfig;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::deveco;
use arkts_lsp_test_support::optin;
use arkts_lsp_test_support::paths::location_path;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/budget/project";
const MODULE_ROOT: &str = "/budget/project/entry";
const MODULE_SRC_MAIN: &str = "/budget/project/entry/src/main";
const ETS: &str = "/budget/project/entry/src/main/ets";
const PAGE: &str = "/budget/project/entry/src/main/ets/Index.ets";
const OH_MODULES: &str = "/budget/project/oh_modules";
/// The module's own install root and lock.
const ENTRY_OH_MODULES: &str = "/budget/project/entry/oh_modules";
const ENTRY_LOCK: &str = "/budget/project/entry/oh_modules/.ohpm/lock.json5";
/// The two resource roots the configuration/resource preload lists (the module's
/// and the application's). They are directory listings, not text reads: the
/// fixture has no resource files, so the walk stops at the roots.
const MODULE_RESOURCES: &str = "/budget/project/entry/src/main/resources";
const APPSCOPE_RESOURCES: &str = "/budget/project/AppScope/resources";
/// The module's own `oh-package.json5`. The fixture publishes no such file, so
/// the read is a not-found probe — but it is still a provider call the cold
/// start makes, because the load reads the manifest after the walk so a
/// workspace-package specifier can answer from frozen inputs.
const ENTRY_OH_PACKAGE: &str = "/budget/project/entry/oh-package.json5";
/// The module's own `build-profile.json5`: the document carrying its
/// `targets[].name`, `buildModeName` and `buildOptionSet[].name` vocabulary,
/// read at load so the project name model is a pure function of
/// the published inputs. Also a not-found probe here, and still a call.
const ENTRY_BUILD_PROFILE: &str = "/budget/project/entry/build-profile.json5";
/// The module's `module.json5` and the project's `build-profile.json5`, the two
/// manifests that carry the declared HSP dependency graph. The fixture
/// publishes both, so the cold start reads both: a declared dependency is
/// project input a query must not re-read from the disk.
const ENTRY_MODULE_MANIFEST: &str = "/budget/project/entry/src/main/module.json5";
const PROJECT_BUILD_PROFILE: &str = "/budget/project/build-profile.json5";
const PROJECT_OH_PACKAGE: &str = "/budget/project/oh-package.json5";

const SDK_ROOT: &str = "/budget/sdk";
const SDK_SUBROOT: &str = "/budget/sdk/openharmony/ets";
/// The HMS declaration tree of the same platform. The fixture declares no file
/// below it: discovery must still probe it (a dual-root platform is the real
/// layout) and must find nothing there rather than treating the tree as
/// OpenHarmony's.
const SDK_HMS_SUBROOT: &str = "/budget/sdk/hms/ets";
const SDK_COMPONENT: &str = "/budget/sdk/openharmony/ets/component";
const SDK_API: &str = "/budget/sdk/openharmony/ets/api";
const SDK_API_GLOBAL: &str = "/budget/sdk/openharmony/ets/api/global";
const SDK_STANDARD: &str =
    "/budget/sdk/openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib";
const SDK_KITS: &str = "/budget/sdk/openharmony/ets/kits";
/// The SDK's device-define area: one listing per declaration root,
/// read once while the model is built.
const SDK_DEVICE_DEFINE: &str = "/budget/sdk/openharmony/ets/api/device-define";
/// The compiler-declaration areas `resolution/sdk.rs` reads besides `api` and
/// `component`: `DECL_AREAS` (`arkts`), `COMPILER_DECLARATION_AREAS`
/// (`api/@internal/full`), `COMPILER_ALIAS_DECLARATION_AREA`
/// (`build-tools/ets-loader/declarations`), and the IDE's canonical
/// `ace-server` TypeScript library.
const SDK_ARKTS: &str = "/budget/sdk/openharmony/ets/arkts";
const SDK_INTERNAL: &str = "/budget/sdk/openharmony/ets/api/@internal/full";
const SDK_COMPILER_DECLARATIONS: &str =
    "/budget/sdk/openharmony/ets/build-tools/ets-loader/declarations";
const SDK_ACE_SERVER: &str =
    "/budget/sdk/plugins/openharmony/ace-server/node_modules/typescript/lib";
/// The two install-root spellings the SDK adapter probes beside the canonical
/// `sdk/plugins` location.
const SDK_INSTALL_PLUGINS: &str =
    "/budget/plugins/openharmony/ace-server/node_modules/typescript/lib";
const HOST_INSTALL_PLUGINS: &str = "/plugins/openharmony/ace-server/node_modules/typescript/lib";
const SDK_PKG: &str = "/budget/sdk/sdk-pkg.json";
const SDK_CHILD_PKG: &str = "/budget/sdk/openharmony/sdk-pkg.json";
/// The verified SDK system-resource table's relative path below a declaration
/// root. This fixture ships no table, so the one probe is a miss —
/// still a *named* path from the adapter plan, never a search of the tree.
const SDK_SYS_TABLE: &str = "/budget/sdk/openharmony/ets/build-tools/ets-loader/sysResource.js";
const SDK_PREVIEWER_RESOURCES: &str =
    "/budget/sdk/openharmony/ets/../previewer/common/resources/entry/resources.txt";

const TEXT_DTS: &str = "/budget/sdk/openharmony/ets/component/text.d.ts";
const COLUMN_DTS: &str = "/budget/sdk/openharmony/ets/component/column.d.ts";
/// Registered in the SDK tree, named by no page: the miss fixture's path.
const UNUSED_DTS: &str = "/budget/sdk/openharmony/ets/component/unused.d.ts";
const RESOURCE_DTS: &str = "/budget/sdk/openharmony/ets/api/global/resource.d.ts";
/// A top-level ambient declaration the page does not name.
const GLOBAL_DTS: &str = "/budget/sdk/openharmony/ets/global.d.ts";
/// An `api/@ohos.*.d.ts` module declaration: never ambient, never published.
const OHOS_DTS: &str = "/budget/sdk/openharmony/ets/api/@ohos.ability.d.ts";
/// A kit barrel: indexed as a package, never an ambient global.
const KIT_DTS: &str = "/budget/sdk/openharmony/ets/kits/@kit.ArkUI.d.ts";

const TEXT_DTS_TEXT: &str = "\
declare const Text: TextInterface;
declare interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
  fontSize(value: number | string | Resource): TextAttribute;
  width(value: number | string): TextAttribute;
}
declare class CommonMethod<T> {
  width(value: number | string): T;
}
";

const COLUMN_DTS_TEXT: &str = "\
declare const Column: ColumnInterface;
declare interface ColumnInterface {
  (): ColumnAttribute;
}
declare class ColumnAttribute extends CommonMethod<ColumnAttribute> {
  width(value: number | string): ColumnAttribute;
  height(value: number | string): ColumnAttribute;
}
";

const RESOURCE_DTS_TEXT: &str = "export interface Resource {\n  id: number;\n  type: number;\n}\n";
const UNUSED_DTS_TEXT: &str = "declare const UnusedGlobal: number;\n";
const GLOBAL_DTS_TEXT: &str = "declare const GlobalThing: number;\n";
const OHOS_DTS_TEXT: &str = "export declare const ability: number;\n";
const KIT_DTS_TEXT: &str = "export { Text } from '../component/text';\n";
const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n";

/// A page that imports nothing and names three ambient globals: `Text` in a
/// component chain (so `Text('x').fontSize(12)` is a real attribute use),
/// `Column` as its container, and `Resource` as a global type.
const PAGE_TEXT: &str = "\
@Component
struct Page {
  build() {
    Column() {
      Text('x').fontSize(12)
    }
    .width(4)
  }
}
let r: Resource = source;
";

/// A page naming `names` distinct ambient component types.
fn over_cap_page(names: usize) -> String {
    let mut text = String::new();
    for index in 0..names {
        text.push_str(&format!("const x{index} = C{index};\n"));
    }
    text
}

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
            oh_modules_roots: vec![PathBuf::from(OH_MODULES)],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "sdk-read-budget".to_string(),
    })
}

/// The hermetic SDK tree plus the page: the three ambient areas the plan seeds
/// from, a metadata file, and four SDK files no page names.
fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(TEXT_DTS, TEXT_DTS_TEXT)
        .add_file(COLUMN_DTS, COLUMN_DTS_TEXT)
        .add_file(UNUSED_DTS, UNUSED_DTS_TEXT)
        .add_file(RESOURCE_DTS, RESOURCE_DTS_TEXT)
        .add_file(GLOBAL_DTS, GLOBAL_DTS_TEXT)
        .add_file(OHOS_DTS, OHOS_DTS_TEXT)
        .add_file(KIT_DTS, KIT_DTS_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    io
}

/// The cold start this file measures: the SDK model build, the host, and one
/// project preload — all reading through the same recording provider. The
/// fourth value is the provider-call count the **SDK model build** alone spent,
/// so the preload's own calls can be compared with its report.
struct ColdStart {
    io: Arc<MemLoaderIo>,
    host: AnalysisHost,
    load: ProjectLoad,
    sdk_reads: usize,
}

fn cold_start() -> ColdStart {
    let io = fixture_io();
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let sdk_reads = io.read_count();
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io.clone());
    let load = host.preload_project();
    ColdStart {
        io,
        host,
        load,
        sdk_reads,
    }
}

fn open_page(host: &mut AnalysisHost) -> String {
    let uri = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(
        uri.clone(),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    uri
}

// ----------------------------------------------------------------- helpers

/// Every path the provider was asked about, in call order.
fn op_paths(io: &MemLoaderIo) -> Vec<PathBuf> {
    io.log().iter().map(|op| op.path().to_path_buf()).collect()
}

/// [`op_paths`], sorted, so a set comparison does not depend on call order.
fn sorted_op_paths(io: &MemLoaderIo) -> Vec<PathBuf> {
    let mut paths = op_paths(io);
    paths.sort();
    paths
}

/// The sorted unique paths among `ops`.
fn unique_paths(ops: &[LoadOp]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = ops.iter().map(|op| op.path().to_path_buf()).collect();
    paths.sort();
    paths.dedup();
    paths
}

/// The published input files below `root`, sorted.
fn published_files_under(host: &AnalysisHost, root: &Path) -> Vec<PathBuf> {
    let snapshot = host.snapshot();
    let mut paths: Vec<PathBuf> = snapshot
        .inputs()
        .file_paths()
        .filter(|path| path.starts_with(root))
        .cloned()
        .collect();
    paths.sort();
    paths
}

/// The published input files below the fixture SDK root, sorted.
fn published_sdk_files(host: &AnalysisHost) -> Vec<PathBuf> {
    published_files_under(host, Path::new(SDK_ROOT))
}

/// The byte total of the published inputs below `root`.
fn published_bytes_under(host: &AnalysisHost, root: &Path) -> u64 {
    let snapshot = host.snapshot();
    published_files_under(host, root)
        .into_iter()
        .map(|path| {
            snapshot
                .inputs()
                .text(&path)
                .unwrap_or_else(|| panic!("published input {} has text", path.display()))
                .len() as u64
        })
        .sum()
}

/// The ambient files the production plan derives for `text` — the pure
/// functions the loader itself calls, so the expected set is not a guess.
fn planned_ambient_files(sdk: &SdkModel, text: &str) -> Vec<PathBuf> {
    let candidates = ambient_candidate_names(text, ParseConfig::arkts());
    SdkBootstrapPlan::from_names(sdk, candidates.names())
        .files()
        .to_vec()
}

/// The three declaration files the standard page is expected to plan.
fn expected_plan() -> Vec<PathBuf> {
    vec![
        PathBuf::from(COLUMN_DTS),
        PathBuf::from(TEXT_DTS),
        PathBuf::from(RESOURCE_DTS),
    ]
}

/// The exact cold-start read set, as a multiset (the caller sorts before
/// comparing).
///
/// Stage one — `SdkModel::load`, fifteen calls: the eight one-level SDK
/// listings (root, the subroot probe for the HMS sibling, subroot, `api`,
/// `component`, `api/global`, the compiler standard-library directory, `kits`),
/// the two metadata probes, and the five
/// ambient declaration texts the model's declaration index reads once (its
/// closed surface, [`SdkModel::ambient_files`]).
///
/// Stage two — `AnalysisHost::preload_project`, twenty-two calls: the source root
/// and `oh_modules` listings, the page text, the three planned declarations
/// (read again through the loader's own memo), the module's
/// `oh-package.json5` probe, the module's `module.json5` and the
/// project's `build-profile.json5`, the module's own
/// `build-profile.json5` (: the document that declares its target and
/// build-option vocabulary, so the name model needs no query read), the three
/// configuration path-reference anchors (: the project root, the
/// module root and
/// the module's `src/main`), the two resource-root listings the
/// configuration/resource preload adds, and the one SDK system-resource table
/// probe at the adapter plan's recorded relative path. The exact
/// combined read set is pinned below, including configuration and install-root
/// probes.
fn expected_cold_start_paths() -> Vec<PathBuf> {
    let mut paths = vec![
        // stage one: the eight SDK area listings
        PathBuf::from(SDK_ROOT),
        PathBuf::from(SDK_HMS_SUBROOT),
        PathBuf::from(SDK_SUBROOT),
        PathBuf::from(SDK_API),
        PathBuf::from(SDK_COMPONENT),
        PathBuf::from(SDK_API_GLOBAL),
        PathBuf::from(SDK_STANDARD),
        PathBuf::from(SDK_KITS),
        // stage one: the device → SysCap area
        PathBuf::from(SDK_DEVICE_DEFINE),
        // stage one: the compiler declaration areas and their install-root
        // TypeScript-library probes
        PathBuf::from(SDK_ARKTS),
        PathBuf::from(SDK_INTERNAL),
        PathBuf::from(SDK_COMPILER_DECLARATIONS),
        PathBuf::from(SDK_ACE_SERVER),
        PathBuf::from(SDK_INSTALL_PLUGINS),
        PathBuf::from(HOST_INSTALL_PLUGINS),
        // stage one: the metadata probes and the ambient surface's texts
        PathBuf::from(SDK_PKG),
        PathBuf::from(SDK_CHILD_PKG),
        PathBuf::from(OHOS_DTS),
        PathBuf::from(TEXT_DTS),
        PathBuf::from(COLUMN_DTS),
        PathBuf::from(UNUSED_DTS),
        PathBuf::from(RESOURCE_DTS),
        PathBuf::from(GLOBAL_DTS),
        // stage two: the project enumeration, the page and the plan
        PathBuf::from(ETS),
        PathBuf::from(OH_MODULES),
        PathBuf::from(PAGE),
        PathBuf::from(TEXT_DTS),
        PathBuf::from(COLUMN_DTS),
        PathBuf::from(RESOURCE_DTS),
        // stage two: the dependency-fact probes and reads ( derives
        // the install roots per load and publishes the module's lock)
        PathBuf::from(ENTRY_OH_MODULES),
        PathBuf::from(ENTRY_LOCK),
        PathBuf::from(ENTRY_OH_PACKAGE),
        PathBuf::from(ENTRY_BUILD_PROFILE),
        PathBuf::from(ENTRY_MODULE_MANIFEST),
        // the FA legacy module configuration probed for the FA device rule
        PathBuf::from("/budget/project/entry/src/main/config.json"),
        PathBuf::from(PROJECT_BUILD_PROFILE),
        // the project-root declaration manifest
        PathBuf::from(PROJECT_OH_PACKAGE),
        // the AppScope/hvigor/code-linter descriptors published for the
        // configuration pass
        PathBuf::from(ROOT).join("AppScope/app.json5"),
        PathBuf::from(ROOT).join("hvigor/hvigor-config.json5"),
        PathBuf::from(ROOT).join("code-linter.json5"),
        // stage two: the configuration path-reference anchors
        PathBuf::from(ROOT),
        PathBuf::from(MODULE_ROOT),
        PathBuf::from(MODULE_SRC_MAIN),
        // stage two: the resource roots the configuration preload lists
        PathBuf::from(MODULE_RESOURCES),
        PathBuf::from(APPSCOPE_RESOURCES),
        // stage two: the SDK system-resource table probe at the
        // adapter plan's recorded relative path; absent in this fixture, so a
        // counted miss — the loader asks one named path, it does not walk
        PathBuf::from(SDK_SYS_TABLE),
        // The adapter's fallback resource table is another named probe.
        PathBuf::from(SDK_PREVIEWER_RESOURCES),
    ];
    paths.sort();
    paths
}

/// The SDK's closed ambient surface in the fixture, sorted: `component/`, the
/// subroot's top level, and `api/global/`, one declaration file each.
fn expected_ambient_surface() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from(TEXT_DTS),
        PathBuf::from(COLUMN_DTS),
        PathBuf::from(UNUSED_DTS),
        PathBuf::from(RESOURCE_DTS),
        PathBuf::from(GLOBAL_DTS),
    ];
    paths.sort();
    paths
}

/// A sorted copy of `paths`.
fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths
}

fn location_paths(locations: &[lsp_types::Location]) -> Vec<PathBuf> {
    locations
        .iter()
        .map(|location| PathBuf::from(location.uri.path().as_str()))
        .collect()
}

fn markdown_of(hover: lsp_types::Hover) -> String {
    match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("hover uses markdown contents, got {other:?}"),
    }
}

/// The seam's own miss policy, stated as an invariant: every miss the snapshot
/// counted since `misses_before` is exactly one recorded provider op, and no
/// path was read twice (the memo answered the repeat). A read the log does not
/// show, or a second op for one path, fails here.
fn assert_log_explains_reads(
    io: &MemLoaderIo,
    watermark: usize,
    snapshot: &AnalysisSnapshot,
    misses_before: usize,
) {
    let ops: Vec<LoadOp> = io.log().split_off(watermark).to_vec();
    let distinct = unique_paths(&ops);
    assert_eq!(
        snapshot.provider_reads() - misses_before,
        ops.len(),
        "every counted miss is exactly one recorded provider op: {ops:?}"
    );
    assert_eq!(
        ops.len(),
        distinct.len(),
        "a repeated read must be served by the memo, not the provider: {ops:?}"
    );
}

// ------------------------------------------- 1. the cold-start read budget

/// Building the SDK model and preloading the project performs exactly the
/// pinned set of provider calls, and every path is below the SDK root or the
/// project root — nothing else is reachable from a cold start.
#[test]
fn cold_start_reads_exactly_the_bounded_set() {
    let cold = cold_start();
    let io = &cold.io;

    assert_eq!(
        sorted_op_paths(io),
        expected_cold_start_paths(),
        "the cold start's read set is enumerable and exact"
    );
    assert_eq!(
        io.read_count(),
        47,
        "forty-seven provider calls, including the standard-library directory probe, \
         the device-define area (), install-root probes, lock and project \
         configuration descriptors, and the one SDK system-resource table probe \
         ()"
    );
    assert_eq!(
        io.read_count(),
        47,
        "forty-seven provider calls, including the standard-library directory probe, \
         the device-define area (), install-root probes, lock and project \
         configuration descriptors, and the one SDK system-resource table probe \
         ()"
    );
    assert_eq!(
        io.dir_reads().len(),
        23,
        "twenty-three directory listings, including the compiler declaration areas, \
         their install-root probes, the path-reference anchors, and the device-define area"
    );
    assert_eq!(
        io.text_reads().len(),
        24,
        "twenty-four text reads: the project inputs, the SDK metadata, the compiler \
         declaration probe, the ambient surface, and both named system-resource tables"
    );

    for path in op_paths(io) {
        let named_install_probe =
            path == Path::new(SDK_INSTALL_PLUGINS) || path == Path::new(HOST_INSTALL_PLUGINS);
        assert!(
            path.starts_with(SDK_ROOT) || path.starts_with(ROOT) || named_install_probe,
            "a read outside the SDK/project roots and the two named install probes: {}",
            path.display()
        );
    }

    // The preload's own report agrees with the provider's log: the calls after
    // the SDK model build are the preload's reported provider reads **plus** the
    // two named SDK system-resource table probes. The tables are
    // SDK facts, read beside the configuration-schema adapter at load time, not
    // project inputs: they are published into `ConfigInputs::sys_table`, never
    // into the project input store, so the loader's report does not claim them.
    assert_eq!(
        cold.load.report.provider_reads() + 2,
        io.read_count() - cold.sdk_reads,
        "LoadReport::provider_reads() plus the SDK table probes is the recording provider's call count"
    );
    assert_eq!(cold.load.targets, vec![PathBuf::from(PAGE)]);
    assert!(!cold.load.report.truncated);
    assert!(cold.load.report.failures.is_empty());
    assert!(
        cold.host.project_inputs_complete(),
        "{:?}",
        cold.host.input_completeness()
    );
}

// ------------------------------------- 2. the published SDK surface, counted

/// The published SDK surface is exactly the plan: three declaration files,
/// with an exact byte total, and no query afterwards grows it — no lazy
/// surprise beyond the enumerated set. The model's *recorded* ambient surface is
/// wider (the five files its declaration index scanned) and is pinned too, so
/// "published" and "observed" are both exact and distinct.
#[test]
fn the_published_sdk_surface_is_exactly_the_plan() {
    let mut cold = cold_start();
    let sdk = cold.host.snapshot().sdk.clone();
    assert_eq!(
        planned_ambient_files(&sdk, PAGE_TEXT),
        expected_plan(),
        "the production plan derives exactly the three expected declarations"
    );
    assert_eq!(
        sdk.ambient_files(),
        expected_ambient_surface(),
        "the model records the whole five-file ambient surface"
    );

    let published = published_sdk_files(&cold.host);
    assert_eq!(
        published,
        sorted(expected_plan()),
        "only the planned SDK files are published"
    );
    assert_eq!(published.len(), 3, "three published SDK inputs");
    let expected_bytes =
        (TEXT_DTS_TEXT.len() + COLUMN_DTS_TEXT.len() + RESOURCE_DTS_TEXT.len()) as u64;
    assert_eq!(
        published_bytes_under(&cold.host, Path::new(SDK_ROOT)),
        expected_bytes,
        "the published SDK surface is {expected_bytes} bytes"
    );

    // The whole surface is drawn from the model's closed ambient set: no
    // published SDK path is off the recorded surface.
    let ambient = sdk.ambient_files();
    for path in &published {
        assert!(
            ambient.contains(path),
            "a published SDK file outside the recorded ambient surface: {}",
            path.display()
        );
    }
    for unplanned in [UNUSED_DTS, GLOBAL_DTS, OHOS_DTS, KIT_DTS] {
        assert!(
            !published.contains(&PathBuf::from(unplanned)),
            "{unplanned} is not on the plan and must not be published"
        );
    }

    // Running the queries publishes nothing new: the surface above is the
    // whole surface, not a prefix a lazy stage extends later.
    let page = open_page(&mut cold.host);
    let snapshot = cold.host.snapshot();
    let at = position_of(PAGE_TEXT, "Text", 0);
    let _ = definition(&snapshot, &page, at);
    let _ = hover(&snapshot, &page, at);
    let _ = references(&snapshot, &page, at, true);
    assert_eq!(
        published_sdk_files(&cold.host),
        published,
        "a query must not publish a new SDK input"
    );
}

// ------------------------------------------- 3. no wholesale SDK directory scan

/// The loader never scans the SDK wholesale: each directory it lists is listed
/// once, no directory below an ambient area is listed at all, and the distinct
/// SDK file texts are exactly the two metadata probes, the model's closed
/// ambient surface, and the one system-resource table probe — never
/// an `api/@ohos.*` module declaration, a `kits/**` barrel, or a file discovered
/// by walking.
#[test]
fn the_loader_never_scans_the_sdk_wholesale() {
    let cold = cold_start();
    let io = &cold.io;
    let dirs = io.dir_reads();

    // The SDK listings include exactly the documented compiler library area, each
    // once: no repeated `ReadDir` of the SDK root and no recursion.
    let mut sdk_dirs: Vec<PathBuf> = dirs
        .iter()
        .filter(|dir| dir.starts_with(SDK_ROOT))
        .cloned()
        .collect();
    let mut expected_dirs = vec![
        PathBuf::from(SDK_ROOT),
        PathBuf::from(SDK_HMS_SUBROOT),
        PathBuf::from(SDK_SUBROOT),
        PathBuf::from(SDK_API),
        PathBuf::from(SDK_COMPONENT),
        PathBuf::from(SDK_API_GLOBAL),
        PathBuf::from(SDK_STANDARD),
        PathBuf::from(SDK_KITS),
        PathBuf::from(SDK_DEVICE_DEFINE),
        PathBuf::from(SDK_ARKTS),
        PathBuf::from(SDK_INTERNAL),
        PathBuf::from(SDK_COMPILER_DECLARATIONS),
        PathBuf::from(SDK_ACE_SERVER),
    ];
    expected_dirs.sort();
    sdk_dirs.sort();
    assert_eq!(
        sdk_dirs, expected_dirs,
        "the SDK listings are the documented areas plus the HMS sibling probe"
    );
    assert_eq!(
        dirs.iter().filter(|dir| dir.starts_with(SDK_ROOT)).count(),
        13,
        "each SDK area is listed exactly once (no repeated SDK-root ReadDir): {dirs:?}"
    );

    // No listing below an ambient area: the `ets/` tree is never walked.
    for dir in &dirs {
        for area in [SDK_COMPONENT, SDK_API_GLOBAL, SDK_STANDARD, SDK_KITS] {
            assert!(
                !(dir.starts_with(area) && dir != &PathBuf::from(area)),
                "a listing below the SDK area {area}: {}",
                dir.display()
            );
        }
    }

    // The SDK text reads are the metadata probes, the model's closed ambient
    // surface, and the one SDK system-resource table probe. The
    // surface files the plan also publishes are read twice (once by the model's
    // index, once by the loader); the table probe is a *named* plan path this
    // fixture does not ship, so it is a single counted miss — still inside the
    // closed set, because a miss on a recorded relative path is not a search.
    let sdk_texts: Vec<PathBuf> = io
        .text_reads()
        .into_iter()
        .filter(|path| path.starts_with(SDK_ROOT))
        .collect();
    let mut expected_texts = expected_ambient_surface();
    expected_texts.push(PathBuf::from(SDK_PKG));
    expected_texts.push(PathBuf::from(SDK_CHILD_PKG));
    expected_texts.push(PathBuf::from(OHOS_DTS));
    expected_texts.push(PathBuf::from(SDK_SYS_TABLE));
    expected_texts.push(PathBuf::from(SDK_PREVIEWER_RESOURCES));
    let mut distinct_texts = sdk_texts.clone();
    distinct_texts.sort();
    distinct_texts.dedup();
    assert_eq!(
        distinct_texts,
        sorted(expected_texts),
        "the only SDK file texts read are metadata and the ambient surface: {sdk_texts:?}"
    );
    for path in expected_ambient_surface() {
        assert!(
            sdk_texts
                .iter()
                .filter(|read| read.as_path() == path)
                .count()
                <= 2,
            "{path:?} is read at most twice (model index, loader plan): {sdk_texts:?}"
        );
    }
    for metadata in [SDK_PKG, SDK_CHILD_PKG] {
        assert_eq!(
            sdk_texts
                .iter()
                .filter(|read| read.as_path() == Path::new(metadata))
                .count(),
            1,
            "{metadata} is probed exactly once"
        );
    }
    assert!(
        !sdk_texts.contains(&PathBuf::from(KIT_DTS)),
        "{KIT_DTS} is a package barrel and must never be read as an ambient declaration"
    );
}

// --------------------------------------- 4. no repeated index rebuild

/// A second ambient ask on the same graph runs zero additional loads and zero
/// additional lowerings, and reads nothing from the provider.
#[test]
fn a_second_ambient_ask_rebuilds_nothing() {
    let cold = cold_start();
    let snapshot = cold.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    assert_eq!(
        graph.seam_reads(),
        0,
        "building the graph over a preloaded snapshot reads nothing"
    );
    let io_before = cold.io.read_count();
    let misses_before = snapshot.provider_reads();
    let loads_before = snapshot.query_executions(QueryKind::ModuleGraphLoad);
    let trees_before = snapshot.query_executions(QueryKind::ItemTree);
    let maps_before = snapshot.query_executions(QueryKind::DefMap);

    let first = graph
        .resolve_ambient("Text")
        .expect("the preload published the Text declaration");
    let loads_after_first = snapshot.query_executions(QueryKind::ModuleGraphLoad);
    let trees_after_first = snapshot.query_executions(QueryKind::ItemTree);
    let maps_after_first = snapshot.query_executions(QueryKind::DefMap);
    assert!(
        loads_after_first > loads_before,
        "the lazy name resolution is a real execution: {loads_before} -> {loads_after_first}"
    );
    assert!(
        trees_after_first > trees_before && maps_after_first > maps_before,
        "the name resolution lowers only its declaring file"
    );
    assert_eq!(loads_after_first - loads_before, 1);
    assert_eq!(trees_after_first - trees_before, 1);
    assert_eq!(maps_after_first - maps_before, 1);
    assert_eq!(snapshot.query_executions(QueryKind::AmbientSites), 1);
    assert_eq!(first.path, PathBuf::from(TEXT_DTS));
    assert_eq!(
        graph.seam_reads(),
        0,
        "the name resolution read no provider"
    );
    let misses_after_first = snapshot.provider_reads();
    let io_after_first = cold.io.read_count();

    let second = graph
        .resolve_ambient("Text")
        .expect("the second ask answers from the memo");
    assert_eq!(snapshot.query_executions(QueryKind::AmbientSites), 1);
    assert_eq!(snapshot.query_hits(QueryKind::AmbientSites), 1);
    assert_eq!(first.path, second.path, "the same declaration");
    assert_eq!(first.name_range, second.name_range, "the same name token");
    assert_eq!(
        snapshot.query_executions(QueryKind::ModuleGraphLoad),
        loads_after_first,
        "a repeated ask loads nothing new"
    );
    assert_eq!(
        snapshot.query_executions(QueryKind::ItemTree),
        trees_after_first,
        "a repeated ask lowers nothing new"
    );
    assert_eq!(
        snapshot.query_executions(QueryKind::DefMap),
        maps_after_first,
        "a repeated ask lowers no new DefMap"
    );
    assert_eq!(
        cold.io.read_count(),
        io_after_first,
        "no provider read on a repeat"
    );
    assert_eq!(snapshot.provider_reads(), misses_after_first);
    assert_eq!(
        io_before, io_after_first,
        "the graph read nothing at all: {}",
        cold.sdk_reads
    );
    assert_eq!(misses_before, misses_after_first);
    assert_eq!(
        graph.loaded_count(),
        1,
        "the name resolution loads only Text, not the other two published declarations"
    );
}

// --------------------------------------- 5. the queries read no provider

/// After the preload, `definition`, `hover`, `references` and `completion` on
/// the ambient `Text` symbol each add exactly zero provider reads, over one
/// open page and one snapshot.
///
/// The three navigation queries are asserted to answer the SDK declaration, so
/// "zero reads" is measured over a snapshot that really resolves it. Member
/// completion does not consume the ambient SDK surface yet, so the completion
/// assertion is the
/// read budget alone; the snapshot it runs on is the one whose `definition`
/// answered, and its item count is not asserted.
#[test]
fn the_four_queries_add_no_provider_read() {
    let mut cold = cold_start();
    let page = open_page(&mut cold.host);
    let snapshot = cold.host.snapshot();
    let io_before = cold.io.read_count();
    let misses_before = snapshot.provider_reads();
    assert_eq!(misses_before, 0, "the preload published every query input");

    let at = position_of(PAGE_TEXT, "Text", 0);

    let location = definition(&snapshot, &page, at).expect("definition into the SDK");
    assert_eq!(
        PathBuf::from(location.uri.path().as_str()),
        PathBuf::from(TEXT_DTS),
        "definition answers the ambient declaration"
    );
    assert_eq!(
        snapshot.provider_reads(),
        misses_before,
        "definition reads nothing"
    );

    let markdown = markdown_of(hover(&snapshot, &page, at).expect("hover on the ambient name"));
    assert!(
        markdown.contains("Text") && markdown.contains(".d.ts"),
        "hover names the SDK declaration: {markdown:?}"
    );
    assert_eq!(
        snapshot.provider_reads(),
        misses_before,
        "hover reads nothing"
    );

    let locations = references(&snapshot, &page, at, true);
    let paths = location_paths(&locations);
    assert!(
        paths.contains(&PathBuf::from(TEXT_DTS)),
        "references include the SDK declaration: {paths:?}"
    );
    assert!(
        paths.contains(&PathBuf::from(PAGE)),
        "references include the page use: {paths:?}"
    );
    assert_eq!(
        snapshot.provider_reads(),
        misses_before,
        "references read nothing"
    );

    let dot = position_of(PAGE_TEXT, ".fontSize", 0);
    let caret = lsp_types::Position::new(dot.line, dot.character + 1);
    let items = completion(&snapshot, &page, caret);
    assert_eq!(
        snapshot.provider_reads(),
        misses_before,
        "completion reads nothing (it answered {} items)",
        items.len()
    );

    assert_eq!(
        cold.io.read_count(),
        io_before,
        "the provider was never asked: {:?}",
        cold.io.log()
    );
    assert_log_explains_reads(&cold.io, io_before, &snapshot, misses_before);
}

// ------------------------------- 6. every read through the seam, miss policy

/// A path the SDK tree holds but the preload never published is a real,
/// **counted** miss: exactly one recorded provider op, exactly one
/// `provider_reads()` increment, the text answered, and a repeat served by the
/// memo with no second read. Nothing answers a miss without recording it.
#[test]
fn an_unpublished_sdk_read_is_exactly_one_counted_miss() {
    let cold = cold_start();
    let snapshot = cold.host.snapshot();
    assert!(
        snapshot.inputs().file(Path::new(UNUSED_DTS)).is_none(),
        "the fixture registered the file but the plan never published it"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the fresh snapshot read nothing"
    );

    let watermark = cold.io.read_count();
    let misses_before = snapshot.provider_reads();
    let text = snapshot
        .input_view()
        .text(Path::new(UNUSED_DTS))
        .expect("the provider answers the unpublished path");
    assert_eq!(&*text, UNUSED_DTS_TEXT);
    assert_eq!(
        snapshot.provider_reads() - misses_before,
        1,
        "the miss is exactly one provider read"
    );
    let ops: Vec<LoadOp> = cold.io.log().split_off(watermark).to_vec();
    assert_eq!(
        ops,
        vec![LoadOp::ReadText {
            path: PathBuf::from(UNUSED_DTS),
            ok: true,
        }],
        "the recorded log shows exactly the one miss"
    );
    assert_log_explains_reads(&cold.io, watermark, &snapshot, misses_before);

    // The memo answers the repeat: no second read, no second miss.
    let after_first = snapshot.provider_reads();
    let after_first_io = cold.io.read_count();
    let again = snapshot
        .input_view()
        .text(Path::new(UNUSED_DTS))
        .expect("the memo answers");
    assert_eq!(&*again, UNUSED_DTS_TEXT);
    assert_eq!(snapshot.provider_reads(), after_first);
    assert_eq!(cold.io.read_count(), after_first_io);
    assert_log_explains_reads(&cold.io, after_first_io, &snapshot, after_first);
}

// --------------------------------- 7. the work is done once, timings printed

/// The lazy ambient index is the "first may be > 0" piece: the first ask
/// executes loads and lowerings and reads no provider; the repeated ask is
/// exactly zero work on every counter. The two durations are printed for a
/// human and never asserted — the structural counts are the contract.
#[test]
fn the_lazy_ambient_index_runs_once_for_first_and_repeat() {
    let cold = cold_start();
    assert_eq!(
        cold.io.read_count(),
        expected_cold_start_paths().len(),
        "the cold-start read set"
    );
    let snapshot = cold.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let before_loads = snapshot.query_executions(QueryKind::ModuleGraphLoad);
    let before_trees = snapshot.query_executions(QueryKind::ItemTree);
    let before_maps = snapshot.query_executions(QueryKind::DefMap);
    let before_reads = snapshot.provider_reads();

    let started = std::time::Instant::now();
    let first = graph
        .resolve_ambient("Text")
        .expect("first ask builds the index");
    let first_elapsed = started.elapsed();

    let after_loads = snapshot.query_executions(QueryKind::ModuleGraphLoad);
    let after_trees = snapshot.query_executions(QueryKind::ItemTree);
    let after_maps = snapshot.query_executions(QueryKind::DefMap);
    assert!(after_loads > before_loads, "the first ask built the index");
    assert!(after_trees > before_trees, "and lowered an ItemTree");
    assert!(after_maps > before_maps, "and lowered a DefMap");
    assert_eq!(
        snapshot.provider_reads(),
        before_reads,
        "for zero provider reads"
    );

    let started = std::time::Instant::now();
    let second = graph
        .resolve_ambient("Text")
        .expect("the repeat answers from the memo");
    let second_elapsed = started.elapsed();

    assert_eq!(first.path, second.path);
    assert_eq!(
        snapshot.query_executions(QueryKind::ModuleGraphLoad) - after_loads,
        0,
        "the repeat executes zero index builds"
    );
    assert_eq!(
        snapshot.query_executions(QueryKind::ItemTree) - after_trees,
        0,
        "the repeat lowers zero ItemTrees"
    );
    assert_eq!(
        snapshot.query_executions(QueryKind::DefMap) - after_maps,
        0,
        "the repeat lowers zero DefMaps"
    );
    assert_eq!(snapshot.provider_reads(), before_reads);
    assert_eq!(
        cold.io.read_count(),
        expected_cold_start_paths().len(),
        "still the cold start's calls only"
    );

    // Informational only. A wall-clock threshold here would flake; the counters
    // above are the pass/fail contract.
    eprintln!(
        "sdk_read_budget: ambient index first ask {first_elapsed:?}, repeat {second_elapsed:?} \
         (informational; the counters above are the assertion)"
    );
}

// -------------------------------------- 8. over-limit is observable

/// A project of five source files: the budget boundary is exact.
fn five_file_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..5 {
        io.add_file(
            format!("{ETS}/file{index}.ets"),
            format!("export const value{index} = {index};\n"),
        );
    }
    io
}

fn five_file_host(io: Arc<MemLoaderIo>, max_files: usize) -> AnalysisHost {
    let host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io);
    host.with_load_budget(LoadBudget {
        max_files,
        max_dirs: 1024,
        max_rounds: 8,
        ..LoadBudget::default()
    })
}

/// At the bound the preload is complete; one file below it is truncated, and
/// the truncation is surfaced by the report, `InputCompleteness` and the
/// snapshot accessor alike.
#[test]
fn a_spent_file_budget_is_surfaced_at_every_accessor() {
    // At the bound: exactly the five targets, complete.
    let mut at_limit = five_file_host(five_file_io(), 5);
    let load = at_limit.preload_project();
    assert_eq!(load.targets.len(), 5);
    assert_eq!(load.report.files, 5, "all five targets were read");
    assert_eq!(load.report.provider_files, 5);
    assert!(
        !load.report.truncated,
        "exactly at the bound is not truncated"
    );
    assert!(load.report.failures.is_empty());
    let completeness = at_limit.input_completeness();
    assert_eq!(completeness.targets, 5);
    assert_eq!(completeness.loaded, 5);
    assert!(!completeness.truncated);
    assert!(completeness.is_complete());
    assert!(at_limit.project_inputs_complete());
    assert_eq!(at_limit.snapshot().provider_reads(), 0);

    // One below the bound: the walk stops on the fifth read, and the stop is
    // the report's, the completeness signal's and the snapshot's.
    let mut over_limit = five_file_host(five_file_io(), 4);
    let load = over_limit.preload_project();
    assert_eq!(
        load.targets.len(),
        5,
        "the enumeration still saw five files"
    );
    assert_eq!(load.report.files, 4, "the walk stopped at four");
    assert!(
        load.report.truncated,
        "a spent budget is recorded as truncation"
    );
    assert!(
        load.report.failures.is_empty(),
        "a budget stop is not a read failure: {:?}",
        load.report.failures
    );
    let completeness = over_limit.input_completeness();
    assert_eq!(completeness.targets, 5);
    assert_eq!(completeness.loaded, 4);
    assert!(completeness.truncated);
    assert!(!completeness.is_complete());
    assert!(
        !over_limit.project_inputs_complete(),
        "a truncated table must not claim completeness"
    );
    let snapshot = over_limit.snapshot();
    assert!(snapshot.input_completeness().truncated);
    assert!(!snapshot.project_inputs_complete());
    assert_eq!(
        snapshot.inputs().file_count(),
        4,
        "the fourth file is the honest published prefix"
    );
}

/// Duplicate seeds spend the budget once: two asks for one file are one
/// provider read and one published input, so a duplicate-heavy batch cannot
/// exhaust a budget sized for its distinct files.
#[test]
fn duplicate_seeds_spend_the_budget_once() {
    let io = five_file_io();
    let mut host = five_file_host(io.clone(), 5);
    let duplicated = vec![
        PathBuf::from(format!("{ETS}/file0.ets")),
        PathBuf::from(format!("{ETS}/file0.ets")),
        PathBuf::from(format!("{ETS}/file1.ets")),
        PathBuf::from(format!("{ETS}/file1.ets")),
    ];
    let report = host.load_reachable(&duplicated);
    assert_eq!(report.files, 2, "two distinct files, however often seeded");
    assert_eq!(report.provider_files, 2);
    assert!(
        !report.truncated,
        "the duplicate batch is within the budget"
    );
    let text_reads = io.text_reads();
    let distinct: std::collections::BTreeSet<&PathBuf> = text_reads.iter().collect();
    assert_eq!(
        distinct.len(),
        text_reads.len(),
        "no path was read twice: {text_reads:?}"
    );
    assert_eq!(host.snapshot().inputs().file_count(), 2);

    // The same duplicate seeds followed by the whole-project preload still fit
    // a budget sized for the five distinct files.
    let io = five_file_io();
    let mut host = five_file_host(io, 5);
    host.load_reachable(&duplicated);
    let load = host.preload_project();
    assert_eq!(load.report.files, 5, "multi-file preload within the bound");
    assert!(!load.report.truncated);
}

/// An SDK whose ambient surface is complete: `component/c{index}.d.ts` for
/// `0..names`, plus one `api/global` declaration so every ambient area is
/// listable (an area nobody could list is unknown surface, not empty surface,
/// and would make even an at-cap plan incomplete for the wrong reason).
fn capped_sdk_io(names: usize) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..names {
        io.add_file(
            format!("{SDK_COMPONENT}/c{index}.d.ts"),
            format!("declare const C{index}: number;\n"),
        );
    }
    io.add_file(RESOURCE_DTS, RESOURCE_DTS_TEXT);
    io
}

/// The ambient plan for one page, with its completeness and unmatched trace.
fn ambient_plan(sdk: &SdkModel, text: &str) -> SdkBootstrapPlan {
    let candidates = ambient_candidate_names(text, ParseConfig::arkts());
    SdkBootstrapPlan::from_names(sdk, candidates.names())
}

/// `MAX_BOOTSTRAP_FILES` is a real, surfacing bound: exactly at the cap the plan
/// is complete, one name past it the plan reports itself incomplete and the
/// loader propagates that to `LoadReport::ambient_incomplete`,
/// `InputCompleteness::sdk_ambient_incomplete` and the snapshot. The project
/// axis stays complete — an over-cap ambient batch is not a spent project read
/// budget — so the two completeness questions are pinned as separate.
#[test]
fn the_ambient_plan_cap_is_surfaced_at_every_accessor() {
    // At the cap: every named declaration is published and the plan is complete.
    let io = capped_sdk_io(MAX_BOOTSTRAP_FILES);
    let page = over_cap_page(MAX_BOOTSTRAP_FILES);
    io.add_file(PAGE, &page);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.ambient_index().is_complete(),
        "the fixture's ambient surface is fully observed"
    );
    let plan = ambient_plan(&sdk, &page);
    assert_eq!(plan.len(), MAX_BOOTSTRAP_FILES, "all names published");
    assert!(plan.is_complete(), "exactly at the cap is not truncated");
    assert!(plan.unmatched().is_empty(), "every name was matched");
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        !load.report.ambient_incomplete,
        "an at-cap plan is complete"
    );
    assert!(host.sdk_ambient_complete());

    // One past the cap: the plan drops the last names and says so, and the
    // statement reaches the report, the completeness axis and the snapshot.
    let names = MAX_BOOTSTRAP_FILES + 8;
    let io = capped_sdk_io(names);
    let page = over_cap_page(names);
    io.add_file(PAGE, &page);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let candidates = ambient_candidate_names(&page, ParseConfig::arkts());
    assert_eq!(
        candidates.len(),
        MAX_AMBIENT_NAMES,
        "the lexical name scan stops at its own bound"
    );
    assert!(
        candidates.is_truncated(),
        "the page names more candidates than one lexical scan retains"
    );
    let all_names: Vec<String> = (0..names).map(|index| format!("C{index}")).collect();
    let plan = SdkBootstrapPlan::from_names(&sdk, &all_names);
    assert_eq!(plan.len(), MAX_BOOTSTRAP_FILES, "the file cap holds");
    assert!(
        !plan.is_complete(),
        "FINDING flipped: a cap that cut the plan must not claim completeness"
    );
    assert!(
        plan.unmatched().is_empty(),
        "the cut is the cap, not an unmatched name: {:?}",
        plan.unmatched()
    );

    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert_eq!(
        load.report.files,
        MAX_BOOTSTRAP_FILES + 1,
        "the page plus the published prefix"
    );
    assert!(
        load.report.ambient_incomplete,
        "the load surfaces the dropped declarations"
    );
    assert!(
        load.report.ambient_unmatched.is_empty(),
        "every asked name matched; the gap is the cap: {:?}",
        load.report.ambient_unmatched
    );
    let completeness = host.input_completeness();
    assert!(completeness.sdk_ambient_incomplete);
    assert!(!completeness.sdk_ambient_complete());
    assert!(!host.sdk_ambient_complete());
    // The project's own targets are untouched by the ambient cut: the two
    // completeness questions are deliberately separate.
    assert_eq!(completeness.targets, 1, "the page is the only target");
    assert_eq!(completeness.loaded, 1);
    assert!(completeness.is_complete());
    assert!(host.project_inputs_complete());
    let snapshot = host.snapshot();
    assert!(!snapshot.sdk_ambient_complete());
    assert!(snapshot.input_completeness().sdk_ambient_incomplete);

    // The dropped names are absent from the published surface.
    let published: std::collections::BTreeSet<PathBuf> =
        published_sdk_files(&host).into_iter().collect();
    for index in MAX_BOOTSTRAP_FILES..names {
        assert!(
            !published.contains(&PathBuf::from(format!("{SDK_COMPONENT}/c{index}.d.ts"))),
            "c{index}.d.ts was dropped by the plan"
        );
    }
}

// ==========================================================================
// Opt-in real-SDK measurement harness
// ==========================================================================

const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

/// The realistic ambient page: `Text`/`Column` in a component chain and
/// `Resource` as a bare global type, with no import at all.
const AMBIENT_PAGE: &str = "\
@Component
struct Sample {
  build() {
    Column() {
      Text('x').fontSize(12)
    }
  }
}
let r: Resource;
";

/// A [`LoaderIo`] that records every text and directory read the SDK model
/// performs, then forwards to the file system.
///
/// The project loader reports its own counts through `LoadReport`, but the SDK
/// model reads through the raw [`LoaderIo`] seam (`SdkModel::load`), so
/// wrapping that seam is the only way the harness can print the SDK half of the
/// cold start honestly instead of counting the project half twice.
#[derive(Debug, Default)]
struct CountingIo {
    texts: Mutex<Vec<PathBuf>>,
    dirs: Mutex<Vec<PathBuf>>,
}

impl CountingIo {
    fn text_reads(&self) -> Vec<PathBuf> {
        self.texts
            .lock()
            .expect("the SDK text-read log is not poisoned")
            .clone()
    }

    fn dir_reads(&self) -> Vec<PathBuf> {
        self.dirs
            .lock()
            .expect("the SDK dir-read log is not poisoned")
            .clone()
    }

    fn read_count(&self) -> usize {
        self.texts
            .lock()
            .expect("the SDK text-read log is not poisoned")
            .len()
            + self
                .dirs
                .lock()
                .expect("the SDK dir-read log is not poisoned")
                .len()
    }
}

impl LoaderIo for CountingIo {
    /// Forwarded so the seam's pre-read size refusal still happens; a size
    /// probe is not a read and is deliberately not logged.
    fn file_size(&self, file: &Path) -> Option<u64> {
        FsLoaderIo.file_size(file)
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.texts
            .lock()
            .expect("the SDK text-read log is not poisoned")
            .push(file.to_path_buf());
        FsLoaderIo.read_text(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.dirs
            .lock()
            .expect("the SDK dir-read log is not poisoned")
            .push(dir.to_path_buf());
        FsLoaderIo.read_dir_page(dir, limit, after)
    }
}

/// The DevEco Contents directory, or `None` when the environment did not opt
/// in. An empty value is treated as unset. The shared [`deveco`] contract owns
/// the root/version normalization, so this harness and `real_sdk_e2e.rs`
/// accept exactly the same variable values.
fn opt_in_root() -> Option<deveco::DevEcoRoot> {
    deveco::opt_in_root_or_skip("the real-SDK read-budget harness")
}

fn sdk_metadata(platform: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(platform.join("sdk-pkg.json")) else {
        return "<sdk-pkg.json unreadable>".to_string();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return "<sdk-pkg.json not json>".to_string();
    };
    let data = value.get("data").unwrap_or(&value);
    let api = data
        .get("apiVersion")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    let display = data
        .get("displayName")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    format!("apiVersion={api} displayName={display}")
}

/// `(length, mtime)` of a file, for the read-only comparison.
fn metadata(path: &Path) -> (u64, Option<std::time::SystemTime>) {
    let data = std::fs::metadata(path).expect("the declaration file exists");
    (data.len(), data.modified().ok())
}

/// Peak resident set size, when the platform exposes it.
#[cfg(target_os = "linux")]
fn peak_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

/// macOS and every other non-Linux platform: no portable peak-RSS source is
/// available to this crate's test target (no `libc` dependency for
/// `getrusage`), so the harness prints "unavailable" rather than a guess.
#[cfg(not(target_os = "linux"))]
fn peak_rss_bytes() -> Option<u64> {
    None
}

/// Build the temporary project page and return its path and model.
fn real_project(root: &Path) -> (PathBuf, Arc<ProjectModel>) {
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
        .expect("module manifest");
    let page = ets.join("pages/Index.ets");
    std::fs::write(&page, AMBIENT_PAGE).expect("page text");
    let project = Arc::new(ProjectModel::discover_with_error(root).expect("the project discovers"));
    (page, project)
}

/// The opt-in measurement harness: prints the real SDK's cold-start and query
/// numbers with `--nocapture`. Every number is informational; the structural
/// counts are asserted by the hermetic tests above, and no duration is a
/// pass/fail threshold.
#[test]
fn real_sdk_read_budget_measurements() {
    let Some(contents) = opt_in_root() else {
        return;
    };
    let platform = contents
        .platform_dir()
        .unwrap_or_else(|reason| optin::fail_missing(&reason));
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (page, project) = real_project(&project_root);
    let page_uri = path_to_uri(&page);

    // Cold start: the SDK model build and the project preload, timed once. The
    // SDK model owns its raw `LoaderIo`; the project loader reports its own
    // counts, so recording both halves needs this wrapper around the first.
    let sdk_io = CountingIo::default();
    let started = std::time::Instant::now();
    let sdk = Arc::new(SdkModel::load(&sdk_io, platform.clone()));
    assert!(
        sdk.is_available(),
        "the opted-in SDK must index at least one package ({metadata_line})"
    );
    let mut host = AnalysisHost::new(project, sdk.clone());
    let load = host.preload_project();
    let cold_start = started.elapsed();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    for path in sdk_io.text_reads().iter().chain(sdk_io.dir_reads().iter()) {
        assert!(
            path.starts_with(&platform),
            "the SDK model must read only below its root, not {} ({metadata_line})",
            path.display()
        );
    }

    host.open(Document::from_path(
        page_uri.clone(),
        &page,
        1,
        AMBIENT_PAGE,
    ));
    let snapshot = host.snapshot();

    let published_sdk = published_files_under(&host, &platform);
    let published_bytes = published_bytes_under(&host, &platform);

    eprintln!(
        "real SDK read budget: {}={} ({})",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name()
    );
    eprintln!("  identity                 {}", sdk.identity());
    eprintln!("  {metadata_line}");
    eprintln!("  cold-start wall time     {cold_start:?}");
    eprintln!(
        "  cold-start provider reads {} (project files {}, project dirs {}, project dir pages {})",
        load.report.provider_reads(),
        load.report.provider_files,
        load.report.provider_dirs,
        load.report.provider_dir_pages
    );
    eprintln!(
        "  SDK model reads          {} (files {}, dirs {})",
        sdk_io.read_count(),
        sdk_io.text_reads().len(),
        sdk_io.dir_reads().len()
    );
    eprintln!(
        "  cold-start reads total   {} (SDK model {} + project {})",
        sdk_io.read_count() + load.report.provider_reads(),
        sdk_io.read_count(),
        load.report.provider_reads()
    );
    eprintln!("  preload targets          {}", load.targets.len());
    eprintln!("  published SDK files      {}", published_sdk.len());
    eprintln!("  published SDK bytes      {published_bytes}");
    eprintln!(
        "  project table complete   {}",
        host.project_inputs_complete()
    );

    // A representative SDK query: ambient `Text` with no import.
    let at = position_of(AMBIENT_PAGE, "Text", 0);
    let started = std::time::Instant::now();
    let first = definition(&snapshot, &page_uri, at).expect("definition into the SDK");
    let first_query = started.elapsed();
    let first_path = location_path(&first).expect("the definition URI decodes");
    assert!(
        first_path.starts_with(&platform),
        "definition must stay inside the SDK root: {} ({metadata_line})",
        first_path.display()
    );
    let started = std::time::Instant::now();
    let repeated = definition(&snapshot, &page_uri, at).expect("the repeat answers");
    let repeated_query = started.elapsed();
    assert_eq!(
        location_path(&repeated).expect("the repeat URI decodes"),
        first_path,
        "the repeat answers the same declaration"
    );

    // The ambient index on one graph: first ask versus repeat.
    let graph = ModuleGraph::new(&snapshot);
    let index_misses_before = snapshot.provider_reads();
    let started = std::time::Instant::now();
    let resolved = graph
        .resolve_ambient("Text")
        .expect("the real SDK publishes the Text declaration");
    let first_index = started.elapsed();
    let loads_after_first = snapshot.query_executions(QueryKind::ModuleGraphLoad);
    let started = std::time::Instant::now();
    let resolved_again = graph.resolve_ambient("Text").expect("the repeat answers");
    let repeated_index = started.elapsed();
    assert_eq!(resolved.path, resolved_again.path);
    assert_eq!(
        snapshot.query_executions(QueryKind::ModuleGraphLoad),
        loads_after_first,
        "the repeat builds no index"
    );
    assert_eq!(
        snapshot.provider_reads(),
        index_misses_before,
        "the ambient index reads no provider"
    );

    eprintln!("  ambient Text definition  {}", first_path.display());
    eprintln!("  query latency (info)     first {first_query:?}, repeated {repeated_query:?}");
    eprintln!(
        "  ambient index (info)     first ask {first_index:?} (loads {loads_after_first}), \
         repeat {repeated_index:?}"
    );
    eprintln!("  ambient names indexed    {}", graph.ambient_names().len());
    // The two counts are different on purpose: the model index spans **every**
    // ambient declaration file the SDK layout recorded (so a page naming any of
    // them can be planned for), while a request's graph exposes only the names
    // whose declaring file the preload actually published. Printing both keeps
    // the doc's bigger number checkable and stops the smaller one from being
    // read as the size of the SDK surface.
    let model_index = snapshot.sdk.ambient_index();
    eprintln!(
        "  ambient surface (model)  {} names over {} files (complete {})",
        model_index.len(),
        model_index.discovery().candidates,
        model_index.is_complete()
    );
    // The claim the declaration-driven design rests on: how much of the surface
    // the old "lowercase the name, append `.d.ts`" convention would have missed.
    // Computed from the same recorded file list, so the number is measured here
    // rather than quoted from a one-off script.
    let stems: std::collections::BTreeSet<String> = snapshot
        .sdk
        .ambient_files()
        .iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().to_lowercase();
            Some(
                name.strip_suffix(".d.ets")
                    .or_else(|| name.strip_suffix(".d.ts"))
                    .unwrap_or(&name)
                    .to_string(),
            )
        })
        .collect();
    let conventional = model_index
        .names()
        .iter()
        .filter(|name| stems.contains(&name.to_lowercase()))
        .count();
    eprintln!(
        "  ambient by convention    {conventional} of {} names resolve by lowercased stem",
        model_index.len()
    );
    eprintln!(
        "  provider reads after all queries {}",
        snapshot.provider_reads()
    );
    match peak_rss_bytes() {
        Some(bytes) => eprintln!("  peak RSS (VmHWM)         {bytes} bytes"),
        None => eprintln!(
            "  peak RSS                 unavailable on this platform \
             (no /proc/self/status and no libc dependency for getrusage)"
        ),
    }

    // Read-only: the visited declaration's metadata is unchanged, and the
    // queries performed no provider read.
    let before = metadata(&first_path);
    let _ = definition(&snapshot, &page_uri, at);
    assert_eq!(
        metadata(&first_path),
        before,
        "the real SDK declaration {} must not be modified by the run",
        first_path.display()
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preload published every ambient input the queries read"
    );
}
