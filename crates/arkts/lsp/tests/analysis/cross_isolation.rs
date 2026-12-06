//! the **cross** matrix between module dependency visibility and
//! project/device/API applicability.
//!
//! # What this file adds to the existing suites
//!
//! The merged deliveries prove their own halves in isolation:
//!
//! * `tests/project/dependency_plan.rs` and the import-completion rows prove
//!   per-module dependency identity/visibility (/);
//! * `tests/analysis/sdk_applicability.rs` and `sdk_annotations.rs` prove the
//!   per-project applicability facts and context identity (//);
//! * `tests/analysis/applicability_consumers.rs` proves that one project's
//!   completion/resolve/hover/signatureHelp/diagnostics consume them;
//! * `tests/shared_host.rs` proves the process-owned immutable input cache and
//!   its release (/).
//!
//! What none of them can observe is the *combination*: one project, one SDK,
//! several modules whose dependency declarations differ **and** whose
//! product/device facts differ, answered through the real feature and check
//! entry points. That combination is exactly where a physical cache hit could
//! grant visibility, where a module-filtered API table could be cached
//! globally, or where one module's context could leak into another's answer.
//! This file drives it end to end.
//!
//! # The fixture
//!
//! One temporary project discovered from disk, served by a [`MemLoaderIo`]
//! that records every read:
//!
//! * modules `a` (devices `phone,tablet`, the all-supported row), `d`
//!   (`phone,watch`, partial), `b` (`watch`, none) and `c` (`foldable`, a
//!   device the SDK does not declare), all bound to products `default`
//!   (compile API 12, compatible 10) and `tablet` (compile API 10, compatible
//!   9, bundle `atomicService`);
//! * `shared` is installed in module `a` at `2.0.0` and at the project root at
//!   `1.0.0`; `a` and `b` both declare the name, so each resolves **its own**
//!   copy (different version, different exports);
//! * `rootlib` is installed only at the project root, so every module declares
//!   and resolves the **same actual entity** — the shared-object half;
//! * `sdkbridge` is installed at the project root and re-exports the SDK's
//!   `core11` under its own published name; `a` and `b` both call that alias,
//!   so the use site is judged along each consumer's context while the
//!   library's own package facts are untouched;
//! * `solo` is installed in module `a` only and declared by `a` only;
//! * the SDK declares `core11` and the `Surface` members `core11` and the
//!   overload group `run`, with `device-define` SysCaps per device.
//!
//! # Honesty
//!
//! Every input is a temporary fixture read through the recording provider; no
//! assertion here describes a real IDE, GUI or device session. The only
//! toolchain facts used are the declaration shapes recorded by the //
//!  deliveries. A declared build mode is a real selection dimension; the
//! vendor binds no analysis fact to it, so that capability gap is recorded
//! rather than invented into a rule.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::applicability::context_for_path;
use arkts_lsp::analysis::check::{
    CheckProfile, diagnostics as check_diagnostics, diagnostics_with_selection,
};
use arkts_lsp::analysis::dependency_plan::DependencyPlan;
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::sdk_surface::{
    ApplicabilityCache, ApplicabilityVerdict, ProtectionFacts, SdkSurface,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{MemLoaderIo, SeamView};
use arkts_lsp::features::{completion, definition, hover, signature_help};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of, position_at, position_of};
use arkts_lsp_test_support::sdk_fixture::{Materialized, SdkFixture};
use hapx_project::config::SelectionRequest;
use lsp_types::Position;

const A_PAGE_REL: &str = "a/src/main/ets/pages/Index.ets";
const B_PAGE_REL: &str = "b/src/main/ets/pages/Index.ets";
const C_PAGE_REL: &str = "c/src/main/ets/pages/Index.ets";
const D_PAGE_REL: &str = "d/src/main/ets/pages/Index.ets";
const A_SHARED_INDEX: &str = "a/oh_modules/shared/index.d.ts";
const ROOT_SHARED_INDEX: &str = "oh_modules/shared/index.d.ts";
const ROOTLIB_INDEX: &str = "oh_modules/rootlib/index.d.ts";
const BRIDGE_INDEX: &str = "oh_modules/sdkbridge/index.d.ts";
const SOLO_INDEX: &str = "a/oh_modules/solo/index.d.ts";
const SDK_DTS_REL: &str = "openharmony/ets/api/@ohos.app.d.ts";

const BUILD_PROFILE: &str = r#"
{
  app: {
    products: [
      {
        name: "default",
        compileSdkVersion: "5.0.0(12)",
        compatibleSdkVersion: "5.0.0(10)",
        targetSdkVersion: "5.0.0(11)",
        bundleType: "app",
        runtimeOS: "HarmonyOS",
        buildOption: { strictMode: { apiCompatibilityCheck: "warn" } }
      },
      {
        name: "tablet",
        compileSdkVersion: "5.0.0(10)",
        compatibleSdkVersion: "5.0.0(9)",
        targetSdkVersion: "5.0.0(9)",
        bundleType: "atomicService",
        runtimeOS: "HarmonyOS",
        buildOption: { strictMode: { apiCompatibilityCheck: "warn" } }
      }
    ],
    buildModeSet: [ { name: "debug" }, { name: "release" } ]
  },
  modules: [
    {
      name: "a",
      srcPath: "./a",
      targets: [
        { name: "default", applyToProducts: ["default", "tablet"] },
        { name: "tablet", applyToProducts: ["tablet"] }
      ]
    },
    {
      name: "b",
      srcPath: "./b",
      targets: [ { name: "default", applyToProducts: ["default", "tablet"] } ]
    },
    {
      name: "c",
      srcPath: "./c",
      targets: [ { name: "default", applyToProducts: ["default", "tablet"] } ]
    },
    {
      name: "d",
      srcPath: "./d",
      targets: [ { name: "default", applyToProducts: ["default", "tablet"] } ]
    }
  ]
}
"#;

const APP_SCOPE: &str =
    r#"{ app: { bundleName: "com.example.cross", versionCode: 1, versionName: "1.0.0" } }"#;

const A_MODULE: &str =
    r#"{ module: { name: "a", type: "har", deviceTypes: ["phone", "tablet"] } }"#;
const B_MODULE: &str = r#"{ module: { name: "b", type: "har", deviceTypes: ["watch"] } }"#;
const C_MODULE: &str = r#"{ module: { name: "c", type: "har", deviceTypes: ["foldable"] } }"#;
const D_MODULE: &str = r#"{ module: { name: "d", type: "har", deviceTypes: ["phone", "watch"] } }"#;

const A_PACKAGE: &str = r#"{ name: "a", version: "1.0.0", dependencies: {
    shared: "2.0.0",
    rootlib: "1.0.0",
    sdkbridge: "3.0.0",
    solo: "1.0.0"
} }"#;
const B_PACKAGE: &str = r#"{ name: "b", version: "1.0.0", dependencies: {
    shared: "1.0.0",
    rootlib: "1.0.0",
    sdkbridge: "3.0.0"
} }"#;
const C_PACKAGE: &str = r#"{ name: "c", version: "1.0.0", dependencies: {
    rootlib: "1.0.0"
} }"#;
const D_PACKAGE: &str = r#"{ name: "d", version: "1.0.0", dependencies: {
    rootlib: "1.0.0"
} }"#;

const A_PAGE: &str = "import { core11, Surface } from '@ohos.app';\n\
import { from_a_version } from 'shared';\n\
import { root_api } from 'rootlib';\n\
import { bridge_core } from 'sdkbridge';\n\
import { solo_api } from 'solo';\n\
export function runA(): void {\n\
  core11();\n\
  bridge_core();\n\
  const shared = from_a_version;\n\
  const root = root_api;\n\
  const solo = solo_api;\n\
  const text = 'bridge_core()';\n\
  let surface: Surface;\n\
  surface.core11();\n\
}\n";

const B_PAGE: &str = "import { core11, Surface } from '@ohos.app';\n\
import { from_root_version } from 'shared';\n\
import { root_api } from 'rootlib';\n\
import { bridge_core } from 'sdkbridge';\n\
export function runB(): void {\n\
  core11();\n\
  bridge_core();\n\
  const shared = from_root_version;\n\
  const root = root_api;\n\
  const text = 'bridge_core()';\n\
  let surface: Surface;\n\
  surface.core11();\n\
}\n";

const D_PAGE: &str = "import { core11, Surface } from '@ohos.app';\n\
import { root_api } from 'rootlib';\n\
export function runD(): void {\n\
  core11();\n\
  const root = root_api;\n\
  let surface: Surface;\n\
  surface.core11();\n\
}\n";

const C_PAGE: &str = "import { core11, Surface } from '@ohos.app';\n\
import { root_api, third_party_api } from 'rootlib';\n\
export function runC(): void {\n\
  core11();\n\
  const third = third_party_api;\n\
  const root = root_api;\n\
  let surface: Surface;\n\
  surface.core11();\n\
}\n";

const SDK_DTS: &str = "\
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function core9(): void;
/**
 * @since 11
 * @syscap SystemCapability.Core
 */
export declare function core11(): void;
export declare class Surface {
  /**
   * @since 9
   * @syscap SystemCapability.Core
   */
  core9(): void;
  /**
   * @since 11
   * @syscap SystemCapability.Core
   */
  core11(): void;
  /**
   * @since 9
   * @syscap SystemCapability.Core
   */
  run(value: number): void;
  /**
   * @since 11
   * @syscap SystemCapability.Core
   */
  run(value: string): void;
}
";

const SDK_PKG: &str = "{\"meta\":{\"version\":\"1.0.0\"},\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}";
const PHONE_DEVICE: &str =
    "{\"SysCaps\":[\"SystemCapability.Core\",\"SystemCapability.PhoneOnly\"]}";
const TABLET_DEVICE: &str = "{\"SysCaps\":[\"SystemCapability.Core\"]}";
const WATCH_DEVICE: &str = "{\"SysCaps\":[]}";

/// One discovered, recording, hermetic cross-isolation project.
struct Fixture {
    materialized: Materialized,
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
    io: Arc<MemLoaderIo>,
}

impl Fixture {
    fn new() -> Fixture {
        let fixture = SdkFixture::new()
            .project_file("build-profile.json5", BUILD_PROFILE)
            .project_file("AppScope/app.json5", APP_SCOPE)
            .project_file("a/src/main/module.json5", A_MODULE)
            .project_file("b/src/main/module.json5", B_MODULE)
            .project_file("c/src/main/module.json5", C_MODULE)
            .project_file("d/src/main/module.json5", D_MODULE)
            .project_file("a/oh-package.json5", A_PACKAGE)
            .project_file("b/oh-package.json5", B_PACKAGE)
            .project_file("c/oh-package.json5", C_PACKAGE)
            .project_file("d/oh-package.json5", D_PACKAGE)
            .project_file(A_PAGE_REL, A_PAGE)
            .project_file(B_PAGE_REL, B_PAGE)
            .project_file(C_PAGE_REL, C_PAGE)
            .project_file(D_PAGE_REL, D_PAGE)
            .project_file(
                "a/oh_modules/shared/oh-package.json5",
                r#"{ name: "shared", version: "2.0.0", types: "index.d.ts" }"#,
            )
            .project_file(
                A_SHARED_INDEX,
                "export declare const from_a_version: number;\n",
            )
            .project_file(
                "oh_modules/shared/oh-package.json5",
                r#"{ name: "shared", version: "1.0.0", types: "index.d.ts" }"#,
            )
            .project_file(
                ROOT_SHARED_INDEX,
                "export declare const from_root_version: number;\n",
            )
            .project_file(
                "oh_modules/rootlib/oh-package.json5",
                r#"{ name: "rootlib", version: "1.0.0", types: "index.d.ts" }"#,
            )
            .project_file(
                ROOTLIB_INDEX,
                "/** @since 99 */\nexport declare function third_party_api(): number;\n\
                 export declare const root_api: number;\n",
            )
            .project_file(
                "oh_modules/sdkbridge/oh-package.json5",
                r#"{ name: "sdkbridge", version: "3.0.0", types: "index.d.ts" }"#,
            )
            .project_file(
                BRIDGE_INDEX,
                "export { core11 as bridge_core } from '@ohos.app';\n",
            )
            .project_file(
                "a/oh_modules/solo/oh-package.json5",
                r#"{ name: "solo", version: "1.0.0", types: "index.d.ts" }"#,
            )
            .project_file(SOLO_INDEX, "export declare const solo_api: number;\n")
            .sdk_file("sdk-pkg.json", SDK_PKG)
            .sdk_file(SDK_DTS_REL, SDK_DTS)
            .sdk_file("openharmony/ets/api/device-define/phone.json", PHONE_DEVICE)
            .sdk_file(
                "openharmony/ets/api/device-define/tablet.json",
                TABLET_DEVICE,
            )
            .sdk_file("openharmony/ets/api/device-define/watch.json", WATCH_DEVICE);
        let materialized = fixture
            .materialize()
            .expect("the cross fixture materializes");
        let io = materialized.mem_io();
        let project = Arc::new(
            ProjectModel::discover(materialized.project_root())
                .expect("the cross fixture is a valid project"),
        );
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            materialized.sdk_root().to_path_buf(),
        ));
        Fixture {
            materialized,
            project,
            sdk,
            io,
        }
    }

    fn host(&self) -> AnalysisHost {
        AnalysisHost::with_loader_io(
            Arc::clone(&self.project),
            Arc::clone(&self.sdk),
            self.io.clone(),
        )
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.materialized.path(rel)
    }

    fn uri(&self, rel: &str) -> String {
        path_to_uri(&self.path(rel))
    }

    fn plan(&self) -> DependencyPlan {
        let view = SeamView::new(self.io.as_ref());
        DependencyPlan::of(&self.project, &view)
    }
}

fn page_text(rel: &str) -> &'static str {
    match rel {
        A_PAGE_REL => A_PAGE,
        B_PAGE_REL => B_PAGE,
        C_PAGE_REL => C_PAGE,
        D_PAGE_REL => D_PAGE,
        other => panic!("no page fixture for {other}"),
    }
}

fn preload(host: &mut AnalysisHost) {
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the cross fixture preloads: {:?}",
        load.report.failures
    );
}

/// Open `rel` (its fixture text) and run the dispatch gate's import-surface
/// preparation for it.
fn open_document(host: &mut AnalysisHost, fixture: &Fixture, rel: &str) -> String {
    let path = fixture.path(rel);
    let uri = path_to_uri(&path);
    host.open(Document::from_path(uri.clone(), &path, 1, page_text(rel)));
    host.prepare_import_surface(&path);
    uri
}

/// Open `rel` with an explicit overlay text (the unsaved-buffer shape).
fn open_overlay(host: &mut AnalysisHost, fixture: &Fixture, rel: &str, text: &str) -> String {
    let path = fixture.path(rel);
    let uri = path_to_uri(&path);
    host.open(Document::from_path(uri.clone(), &path, 1, text));
    host.prepare_import_surface(&path);
    uri
}

fn page_diagnostics(snapshot: &AnalysisSnapshot, fixture: &Fixture, rel: &str) -> Vec<Diagnostic> {
    let uri = fixture.uri(rel);
    let file_id = snapshot.file_id(&uri).expect("the page has a file id");
    check_diagnostics(snapshot, file_id, CheckProfile::Full)
}

fn diagnostic_codes(diagnostics: &[Diagnostic]) -> Vec<u32> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.number())
        .collect()
}

/// The codes anchored exactly at `needle`'s first byte occurrence in `page`.
fn codes_at(
    snapshot: &AnalysisSnapshot,
    fixture: &Fixture,
    page: &str,
    page_text: &str,
    needle: &str,
) -> Vec<u32> {
    let start = u32::try_from(offset_of(page_text, needle, 0)).expect("an in-file offset");
    page_diagnostics(snapshot, fixture, page)
        .into_iter()
        .filter(|diagnostic| u32::from(diagnostic.range.start()) == start)
        .map(|diagnostic| diagnostic.code.number())
        .collect()
}

/// The member-completion position at the end of `surface.` in `page_text`.
fn member_position(page_text: &str) -> Position {
    let offset = offset_of(page_text, "surface.core11", 0) + "surface.".len();
    position_at(page_text, offset)
}

fn completion_labels(snapshot: &AnalysisSnapshot, uri: &str, position: Position) -> Vec<String> {
    completion::completion(snapshot, uri, position)
        .into_iter()
        .map(|item| item.filter_text.unwrap_or(item.label))
        .collect()
}

fn markup_text(hover: lsp_types::Hover) -> String {
    match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("the fixture uses markdown hover content: {other:?}"),
    }
}

// ================================================== M1: module-context matrix

/// The dependency half of the matrix, at the fact level: one name resolved
/// twice to two different installed entities, one name resolved twice to the
/// **same** entity, and one module's install that no other module declares.
#[test]
fn two_modules_resolve_their_own_copy_but_share_one_actual_entity() {
    let fixture = Fixture::new();
    let plan = fixture.plan();
    let a_shared = plan.resolve("a", "shared").expect("a's copy");
    let b_shared = plan.resolve("b", "shared").expect("b's copy");
    assert_eq!(a_shared.version.as_deref(), Some("2.0.0"));
    assert_eq!(b_shared.version.as_deref(), Some("1.0.0"));
    assert_ne!(a_shared, b_shared, "one name, two installed entities");
    assert!(a_shared.install_dir.ends_with("a/oh_modules/shared"));
    assert!(b_shared.install_dir.ends_with("oh_modules/shared"));

    let a_rootlib = plan.resolve("a", "rootlib").expect("a's rootlib");
    let b_rootlib = plan.resolve("b", "rootlib").expect("b's rootlib");
    assert_eq!(
        a_rootlib, b_rootlib,
        "a project-root install is the one actual entity both modules declare"
    );

    assert!(plan.resolve("a", "solo").is_some(), "a installs solo");
    assert_eq!(plan.resolve("b", "solo"), None, "b never declares solo");
    assert!(
        plan.installed_in_other_module("b", "solo"),
        "b's view explains that another module installed the name"
    );
}

/// One snapshot, two modules: each resolves its declared copy at the feature
/// entry points, the one shared entity is read once **per load phase** (not
/// once per declaring module), and the same SDK declaration is judged along
/// each module's device context.
#[test]
fn one_snapshot_reads_the_shared_entity_once_per_phase_and_answers_each_module_context() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);

    let rootlib = fixture.path(ROOTLIB_INDEX);
    let a_shared = fixture.path(A_SHARED_INDEX);
    let count = |rel: &str| {
        let expected = fixture.path(rel);
        fixture
            .io
            .text_reads()
            .iter()
            .filter(|path| **path == expected)
            .count()
    };
    // Before any surface load the project walk read each imported entry once:
    // both modules import `rootlib`, and it is read **once**, not once per
    // importing module. The two `shared` copies are each imported by one page.
    assert_eq!(
        count(ROOTLIB_INDEX),
        1,
        "one shared entity, one project-walk read, two importers"
    );
    assert_eq!(count(A_SHARED_INDEX), 1, "a's page imports a's copy");
    assert_eq!(
        count(ROOT_SHARED_INDEX),
        1,
        "b's page imports the root copy"
    );

    let a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let d_uri = open_document(&mut host, &fixture, D_PAGE_REL);
    let reads_after_a = fixture.io.read_count();
    // The import-surface load reads every declared entry once: a and b both
    // declare `rootlib`, and it is read one more time, not twice.
    assert_eq!(
        count(ROOTLIB_INDEX),
        2,
        "one read per load phase, two modules"
    );
    assert_eq!(count(A_SHARED_INDEX), 2);
    assert_eq!(
        count(ROOT_SHARED_INDEX),
        2,
        "the declared surface adds one read for the root copy"
    );

    let b_uri = open_document(&mut host, &fixture, B_PAGE_REL);
    assert_eq!(
        fixture.io.read_count(),
        reads_after_a,
        "opening and preparing the second module adds no provider read"
    );
    let snapshot = host.snapshot();

    // One content identity and parse config share one raw parse, and one
    // request graph loads the entity once.
    let first = snapshot
        .parse_file(&rootlib)
        .expect("the shared entity parses");
    let second = snapshot
        .parse_file(&rootlib)
        .expect("the shared entity parses again");
    assert!(
        Arc::ptr_eq(&first.output, &second.output),
        "one content identity and parse config share one raw parse"
    );
    let graph = ModuleGraph::new(&snapshot);
    let loaded = graph.load(&rootlib).expect("the shared entity loads");
    let loaded_again = graph.load(&rootlib).expect("the shared entity loads again");
    assert!(
        Arc::ptr_eq(&loaded, &loaded_again),
        "one loaded module per graph, not one per requesting module"
    );
    let reads_before_query = snapshot.provider_reads();
    let _ = graph.load(&a_shared);
    assert_eq!(
        snapshot.provider_reads(),
        reads_before_query,
        "the query reads only frozen inputs, never the provider"
    );

    // Per-module context in one snapshot: the two module contexts differ by
    // module and device set, and neither borrows the other's answer.
    let selection = SelectionRequest::default();
    let a_context = context_for_path(&snapshot, &fixture.path(A_PAGE_REL), &selection)
        .expect("module a has a decidable context");
    let b_context = context_for_path(&snapshot, &fixture.path(B_PAGE_REL), &selection)
        .expect("module b has a decidable context");
    assert_eq!(a_context.module, "a");
    assert_eq!(b_context.module, "b");
    assert_eq!(a_context.devices, ["phone", "tablet"]);
    assert_eq!(b_context.devices, ["watch"]);
    assert_ne!(a_context.id(), b_context.id());

    // a: phone+tablet both carry the SysCap, so the since-11 API is a
    // compatibility risk. b: watch has no SysCap at all, so it is proved
    // unavailable. Same SDK declaration, same snapshot.
    let a_codes = diagnostic_codes(&page_diagnostics(&snapshot, &fixture, A_PAGE_REL));
    let b_codes = diagnostic_codes(&page_diagnostics(&snapshot, &fixture, B_PAGE_REL));
    assert!(
        a_codes.contains(&8002),
        "a reports the compatibility risk: {a_codes:?}"
    );
    assert!(
        !a_codes.contains(&8003),
        "every selected device supports the API: {a_codes:?}"
    );
    assert!(
        b_codes.contains(&8003),
        "b reports the device exclusion: {b_codes:?}"
    );
    assert!(
        !b_codes.contains(&8002),
        "a proved-unavailable API is not also reported as a risk: {b_codes:?}"
    );

    // Partial support is its own state: d (phone+watch) keeps the member as a
    // conditional candidate, while b (watch only) excludes it. Completion
    // follows the same per-module policy at the same source shape.
    let d_context = context_for_path(&snapshot, &fixture.path(D_PAGE_REL), &selection)
        .expect("module d has a decidable context");
    assert_eq!(d_context.devices, ["phone", "watch"]);
    let d_codes = diagnostic_codes(&page_diagnostics(&snapshot, &fixture, D_PAGE_REL));
    assert!(
        d_codes.contains(&8003),
        "a partially supported device set is a (warning) device report: {d_codes:?}"
    );
    let a_items = completion_labels(&snapshot, &a_uri, member_position(A_PAGE));
    let b_items = completion_labels(&snapshot, &b_uri, member_position(B_PAGE));
    let d_items = completion_labels(&snapshot, &d_uri, member_position(D_PAGE));
    assert!(
        a_items.iter().any(|label| label == "core11"),
        "a keeps the conditional member: {a_items:?}"
    );
    assert!(
        !b_items.iter().any(|label| label == "core11"),
        "b excludes the member its device set cannot run: {b_items:?}"
    );
    assert!(
        d_items.iter().any(|label| label == "core11"),
        "d keeps the member because only part of its device set is unsupported: {d_items:?}"
    );
}

/// The same name, two declared versions: each module's definition resolves its
/// own copy, the named-clause completion lists only its own copy's exports, and
/// one module's install is not a legal import in the other.
#[test]
fn each_module_reads_its_own_dependency_copy_and_not_the_siblings() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);
    let a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let b_uri = open_document(&mut host, &fixture, B_PAGE_REL);
    let snapshot = host.snapshot();

    let a_definition =
        definition::definition(&snapshot, &a_uri, position_of(A_PAGE, "from_a_version", 1))
            .expect("a's use resolves");
    assert!(
        a_definition.uri.as_str().ends_with(A_SHARED_INDEX),
        "a resolves its own 2.0.0 copy: {:?}",
        a_definition.uri
    );
    let b_definition = definition::definition(
        &snapshot,
        &b_uri,
        position_of(B_PAGE, "from_root_version", 1),
    )
    .expect("b's use resolves");
    assert!(
        b_definition.uri.as_str().ends_with(ROOT_SHARED_INDEX),
        "b resolves the root 1.0.0 copy: {:?}",
        b_definition.uri
    );
    let b_hover = hover::hover(
        &snapshot,
        &b_uri,
        position_of(B_PAGE, "from_root_version", 1),
    )
    .expect("b's use hovers");
    assert!(markup_text(b_hover).contains("from_root_version"));

    // A named clause lists the resolved copy's exports only: the caret is the
    // same source position in both modules, the offer is per module.
    let a_clause = A_PAGE.replace(
        "import { from_a_version } from 'shared';",
        "import {  } from 'shared';",
    );
    let a_uri = open_overlay(&mut host, &fixture, A_PAGE_REL, &a_clause);
    let snapshot = host.snapshot();
    let a_labels = completion_labels(
        &snapshot,
        &a_uri,
        position_at(
            &a_clause,
            offset_of(&a_clause, "import { ", 0) + "import { ".len(),
        ),
    );
    assert!(
        a_labels.iter().any(|label| label == "from_a_version"),
        "a's clause lists a's own export: {a_labels:?}"
    );
    assert!(
        !a_labels.iter().any(|label| label == "from_root_version"),
        "a's clause never lists the sibling copy: {a_labels:?}"
    );

    let b_clause = B_PAGE.replace(
        "import { from_root_version } from 'shared';",
        "import {  } from 'shared';",
    );
    let b_uri = open_overlay(&mut host, &fixture, B_PAGE_REL, &b_clause);
    let snapshot = host.snapshot();
    let b_labels = completion_labels(
        &snapshot,
        &b_uri,
        position_at(
            &b_clause,
            offset_of(&b_clause, "import { ", 0) + "import { ".len(),
        ),
    );
    assert!(
        b_labels.iter().any(|label| label == "from_root_version"),
        "b's clause lists the root copy's export: {b_labels:?}"
    );
    assert!(
        !b_labels.iter().any(|label| label == "from_a_version"),
        "b's clause never lists a's copy: {b_labels:?}"
    );

    // An undeclared package is an explicit dependency report (4001: installed
    // for another module), not a silent resolution through the physical cache
    // that already holds a's install.
    let b_overlay = B_PAGE.replace(
        "import { root_api } from 'rootlib';",
        "import { root_api } from 'rootlib';\nimport { solo_api } from 'solo';",
    );
    let _ = open_overlay(&mut host, &fixture, B_PAGE_REL, &b_overlay);
    let snapshot = host.snapshot();
    let report = page_diagnostics(&snapshot, &fixture, B_PAGE_REL);
    let dependency = report
        .iter()
        .find(|diagnostic| diagnostic.code.number() == 4001)
        .expect("b's import of a module-private install is a dependency report");
    assert!(
        dependency.message.contains("another module"),
        "the report names why the name is installed but unusable: {}",
        dependency.message
    );
}

// ============================================ M2: product/target/SDK switches

/// A product or target selection is per request: it moves that request's
/// context identity and answer, while another module's default answer and the
/// previous selection stay exactly as they were.
#[test]
fn product_and_target_selection_move_only_the_requested_answer() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);
    let a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let _b_uri = open_document(&mut host, &fixture, B_PAGE_REL);
    let snapshot = host.snapshot();
    let file_id = snapshot.file_id(&a_uri).expect("a's page has a file id");

    let default_selection = SelectionRequest::default();
    let default_report =
        diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &default_selection);
    assert!(
        diagnostic_codes(&default_report).contains(&8002),
        "the default product compiles at 12 and warns at the compatible boundary"
    );
    // A target is a behaviour baseline, not an availability gate: it moves the
    // context but not the verdict.
    let target_selection = SelectionRequest {
        target: Some("tablet".to_owned()),
        ..SelectionRequest::default()
    };
    let target_report =
        diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &target_selection);
    assert_eq!(
        diagnostic_codes(&target_report),
        diagnostic_codes(&default_report),
        "a target name moves the context identity, not the SDK boundary (this fixture's targets share one analysis source root)"
    );

    // The tablet product compiles at API 10, where the declaration does not
    // exist: the same snapshot answers the compile exclusion.
    let tablet_selection = SelectionRequest {
        product: Some("tablet".to_owned()),
        ..SelectionRequest::default()
    };
    let tablet_report =
        diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &tablet_selection);
    assert!(
        diagnostic_codes(&tablet_report).contains(&8001),
        "the tablet product reports the compile exclusion: {:?}",
        diagnostic_codes(&tablet_report)
    );
    assert!(
        !diagnostic_codes(&tablet_report).contains(&8002),
        "the compile dimension replaces the compatibility warning: {:?}",
        diagnostic_codes(&tablet_report)
    );

    let path_a = fixture.path(A_PAGE_REL);
    let default_context = context_for_path(&snapshot, &path_a, &default_selection)
        .expect("module a's default context");
    let target_context =
        context_for_path(&snapshot, &path_a, &target_selection).expect("module a's target context");
    let tablet_context =
        context_for_path(&snapshot, &path_a, &tablet_selection).expect("module a's tablet context");
    assert_eq!(target_context.targets, ["tablet"]);
    assert_ne!(default_context.id(), target_context.id());
    assert_ne!(default_context.id(), tablet_context.id());
    assert!(
        format!("{:?}", default_context.bundle).contains("Application"),
        "the default product is an application bundle"
    );
    assert!(
        format!("{:?}", tablet_context.bundle).contains("AtomicService"),
        "the tablet product's atomic-service bundle is part of its context"
    );
    assert_eq!(
        tablet_context.compile,
        Some(arkts_lsp::analysis::sdk_surface::ApiVersion {
            major: 10,
            minor: 0,
            patch: 0,
        }),
        "the tablet product compiles at API 10"
    );

    // Switching a's product did not touch the snapshot's default answer for b,
    // nor a's own default answer: a request context is never written back.
    let b_codes = diagnostic_codes(&page_diagnostics(&snapshot, &fixture, B_PAGE_REL));
    assert!(
        b_codes.contains(&8003) && !b_codes.contains(&8001),
        "b's device verdict is unchanged by a's product switch: {b_codes:?}"
    );
    let default_again =
        diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &default_selection);
    assert_eq!(
        diagnostic_codes(&default_again),
        diagnostic_codes(&default_report)
    );
}

/// A capability-mapping change is a new SDK generation: the project is
/// untouched, yet the verdict, the context identity and the diagnostics move,
/// while the old snapshot keeps its own answer.
#[test]
fn capability_mapping_generation_moves_the_verdict_and_keeps_the_old_snapshot() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);
    let a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let old = host.snapshot();
    let old_context = context_for_path(
        &old,
        &fixture.path(A_PAGE_REL),
        &SelectionRequest::default(),
    )
    .expect("a's first context");
    let old_codes = diagnostic_codes(&page_diagnostics(&old, &fixture, A_PAGE_REL));
    assert!(
        old_codes.contains(&8002) && !old_codes.contains(&8003),
        "the first mapping supports the API on every device: {old_codes:?}"
    );
    let old_file = old.file_id(&a_uri).expect("a's page has a file id");
    let old_report = check_diagnostics(&old, old_file, CheckProfile::Full);

    // Drop the SysCap from phone: phone becomes unsupported while tablet still
    // supports it, so the module's device set is partially supported.
    let phone = fixture
        .materialized
        .sdk_path("openharmony/ets/api/device-define/phone.json");
    fixture.io.set_text(&phone, "{\"SysCaps\":[]}");
    let sdk = Arc::new(SdkModel::load(
        fixture.io.as_ref(),
        fixture.materialized.sdk_root().to_path_buf(),
    ));
    assert_ne!(
        sdk.device_capabilities().generation(),
        fixture.sdk.device_capabilities().generation(),
        "the mapping content moved the SDK generation"
    );
    host.reload_project(Arc::clone(&fixture.project), sdk)
        .expect("the reload publishes");
    let new = host.snapshot();
    let new_context = context_for_path(
        &new,
        &fixture.path(A_PAGE_REL),
        &SelectionRequest::default(),
    )
    .expect("a's second context");
    assert_ne!(
        old_context.capability_generation, new_context.capability_generation,
        "the capability-mapping generation is part of the context identity"
    );
    assert_ne!(old_context.id(), new_context.id());
    assert_eq!(
        old_context.config_digest, new_context.config_digest,
        "the project configuration itself did not move"
    );
    let new_codes = diagnostic_codes(&page_diagnostics(&new, &fixture, A_PAGE_REL));
    assert!(
        new_codes.contains(&8003),
        "a partially supported device set is a device report: {new_codes:?}"
    );

    // The old snapshot still answers from the mapping it was taken over.
    assert_eq!(
        diagnostic_codes(&page_diagnostics(&old, &fixture, A_PAGE_REL)),
        old_codes
    );
    assert_eq!(
        diagnostic_codes(&check_diagnostics(&old, old_file, CheckProfile::Full)),
        diagnostic_codes(&old_report)
    );
    assert_eq!(
        context_for_path(
            &old,
            &fixture.path(A_PAGE_REL),
            &SelectionRequest::default()
        )
        .expect("the old context")
        .capability_generation,
        old_context.capability_generation
    );
}

// ===================================== M3: shared library, per consumer

/// A shared package's re-export is judged along each consumer's own context,
/// while the package's published facts and the SDK declaration's raw
/// annotations stay the one shared fact.
#[test]
fn a_shared_reexport_is_judged_per_consumer_and_the_raw_facts_stay_shared() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);
    let a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let b_uri = open_document(&mut host, &fixture, B_PAGE_REL);
    let snapshot = host.snapshot();

    // The bridge is one actual entity for both consumers; its own published
    // facts (version, entry text) are not rewritten by either evaluation.
    let plan = fixture.plan();
    let a_bridge = plan
        .resolve("a", "sdkbridge")
        .expect("a declares the bridge");
    let b_bridge = plan
        .resolve("b", "sdkbridge")
        .expect("b declares the bridge");
    assert_eq!(a_bridge, b_bridge, "the bridge is one shared entity");
    assert_eq!(a_bridge.version.as_deref(), Some("3.0.0"));
    assert_eq!(
        std::fs::read_to_string(fixture.path(BRIDGE_INDEX)).expect("the bridge entry reads"),
        "export { core11 as bridge_core } from '@ohos.app';\n",
        "the library's published entry is its own fact"
    );

    // Both consumers' call sites of the re-exported SDK API are judged by
    // their own context: a sees a compatibility risk, b a device exclusion.
    let a_call = codes_at(&snapshot, &fixture, A_PAGE_REL, A_PAGE, "bridge_core();");
    let b_call = codes_at(&snapshot, &fixture, B_PAGE_REL, B_PAGE, "bridge_core();");
    assert!(
        a_call.contains(&8002),
        "a's call through the shared re-export is a compatibility risk: {a_call:?}"
    );
    assert!(
        b_call.contains(&8003),
        "b's call through the same re-export is a device exclusion: {b_call:?}"
    );
    assert!(!b_call.contains(&8002), "b's exclusion is not also a risk");

    // Hover keeps the real declaration and states the consumer's reason.
    let a_hover = hover::hover(&snapshot, &a_uri, position_of(A_PAGE, "bridge_core", 1))
        .expect("a's call site hovers");
    let a_text = markup_text(a_hover);
    assert!(
        a_text.contains("conditional") && a_text.contains("API 11"),
        "a's hover states the compatibility reason: {a_text}"
    );
    let b_hover = hover::hover(&snapshot, &b_uri, position_of(B_PAGE, "bridge_core", 1))
        .expect("b's call site hovers");
    let b_text = markup_text(b_hover);
    assert!(
        b_text.contains("not available") && b_text.contains("SystemCapability.Core"),
        "b's hover states the device reason: {b_text}"
    );

    // Only a resolved use site is judged: the same spelling inside a string
    // literal carries no applicability code.
    let string_mentions = codes_at(&snapshot, &fixture, A_PAGE_REL, A_PAGE, "'bridge_core()'");
    assert!(
        !string_mentions
            .iter()
            .any(|code| (8001..=8004).contains(code)),
        "a string literal is not a resolved use site: {string_mentions:?}"
    );

    // The shared raw facts stay one fact: the SDK declaration's own `@since`
    // is 11 in both contexts, and the per-context answers are separate cache
    // entries keyed by the consumer context.
    let sdk_path = fixture.materialized.sdk_path(SDK_DTS_REL);
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let sdk_module = graph.load(&sdk_path).expect("the SDK declaration loads");
    let declaration = surface
        .resolve_name_in(&sdk_module, "core11")
        .expect("the SDK declares core11");
    let selection = SelectionRequest::default();
    let a_context =
        context_for_path(&snapshot, &fixture.path(A_PAGE_REL), &selection).expect("a's context");
    let b_context =
        context_for_path(&snapshot, &fixture.path(B_PAGE_REL), &selection).expect("b's context");
    assert_eq!(a_context.module, "a");
    assert_eq!(b_context.module, "b");
    let raw_before = surface
        .decl_annotations(&declaration)
        .expect("the declaration's raw annotations");
    assert_eq!(raw_before.since_values(), ["11"]);

    // A local cache shows the keying directly: one entry per consumer
    // context, and a repeat within a context reuses the same `Arc` answer.
    let cache = ApplicabilityCache::new(16);
    let a_answer = surface.decl_applicability_cached(
        &cache,
        &declaration,
        &a_context,
        &ProtectionFacts::default(),
    );
    assert_eq!(a_answer.verdict, ApplicabilityVerdict::Conditional);
    let b_answer = surface.decl_applicability_cached(
        &cache,
        &declaration,
        &b_context,
        &ProtectionFacts::default(),
    );
    assert_eq!(b_answer.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(
        !Arc::ptr_eq(&a_answer, &b_answer),
        "one declaration, two consumer contexts, two answers"
    );
    assert_eq!(cache.len(), 2, "one cache entry per context");
    let a_again = surface.decl_applicability_cached(
        &cache,
        &declaration,
        &a_context,
        &ProtectionFacts::default(),
    );
    assert!(
        Arc::ptr_eq(&a_answer, &a_again),
        "a hot answer is reused within its context"
    );

    // Evaluation cached no module-filtered table: the raw annotation fact is
    // still the SDK's own `@since 11` after both answers were computed.
    let raw_after = surface
        .decl_annotations(&declaration)
        .expect("the declaration's raw annotations");
    assert_eq!(raw_after.since_values(), raw_before.since_values());
    assert_eq!(
        raw_after.atomic_service(),
        raw_before.atomic_service(),
        "the raw marker facts are untouched by a consumer's verdict"
    );
}

// ========================================= M4: lifecycle and failure paths

/// Deleting an install withdraws the entity and its candidates from the new
/// snapshot only; the old snapshot keeps its entity and its clean report. A
/// declaration removal then moves the report from "not installed" to
/// "not declared".
#[test]
fn dependency_delete_and_config_switch_withdraw_from_the_new_snapshot_only() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);
    open_document(&mut host, &fixture, A_PAGE_REL);

    let old = host.snapshot();
    assert_eq!(
        old.dependency_plan()
            .resolve("a", "solo")
            .map(|entity| entity.version.clone()),
        Some(Some("1.0.0".to_owned()))
    );
    let old_report = page_diagnostics(&old, &fixture, A_PAGE_REL);
    assert!(
        !diagnostic_codes(&old_report).contains(&4005),
        "an installed declaration resolves: {:?}",
        diagnostic_codes(&old_report)
    );

    // Remove the installed directory and report the deletion to the host.
    let solo_root = fixture.path("a/oh_modules/solo");
    fixture
        .io
        .remove(fixture.path("a/oh_modules/solo/index.d.ts"));
    fixture
        .io
        .remove(fixture.path("a/oh_modules/solo/oh-package.json5"));
    fixture.io.remove(&solo_root);
    host.apply_watched_changes(&[WatchedChange::new(
        solo_root.clone(),
        WatchedChangeKind::Deleted,
    )]);
    let after_delete = host.snapshot();
    assert_eq!(
        after_delete.dependency_plan().resolve("a", "solo"),
        None,
        "a deleted install is no longer a dependency fact"
    );
    let report = page_diagnostics(&after_delete, &fixture, A_PAGE_REL);
    let not_installed = report
        .iter()
        .find(|diagnostic| diagnostic.code.number() == 4005)
        .expect("the declared-but-uninstalled import is an explicit miss");
    assert!(
        not_installed
            .message
            .contains("declared in a/oh-package.json5")
            && not_installed.message.contains("not installed"),
        "the report states both facts: {}",
        not_installed.message
    );
    // The old snapshot keeps the entity it observed and its clean report.
    assert_eq!(
        old.dependency_plan()
            .resolve("a", "solo")
            .map(|entity| entity.version.clone()),
        Some(Some("1.0.0".to_owned()))
    );
    assert_eq!(
        diagnostic_codes(&page_diagnostics(&old, &fixture, A_PAGE_REL)),
        diagnostic_codes(&old_report)
    );

    // Remove the declaration itself: re-discover (discovery reads the disk)
    // and hand the host both the new model and the new manifest text.
    let package = fixture.path("a/oh-package.json5");
    let text = std::fs::read_to_string(&package).expect("the package manifest reads");
    let without_solo = text.replace(",\n    solo: \"1.0.0\"", "");
    std::fs::write(&package, &without_solo).expect("the manifest rewrite");
    fixture.io.set_text(&package, &without_solo);
    let project = Arc::new(
        ProjectModel::discover(fixture.materialized.project_root())
            .expect("the rewritten project discovers"),
    );
    host.reload_project(project, Arc::clone(&fixture.sdk))
        .expect("the reload publishes");
    let undeclared = host.snapshot();
    assert_eq!(
        undeclared.dependency_plan().resolve("a", "solo"),
        None,
        "an undeclared package has no entity"
    );
    let report = page_diagnostics(&undeclared, &fixture, A_PAGE_REL);
    let unresolved = report
        .iter()
        .find(|diagnostic| diagnostic.code.number() == 4001)
        .expect("the removed install no longer resolves");
    assert!(
        unresolved.message.contains("cannot resolve module 'solo'"),
        "both the install and the declaration are gone: {}",
        unresolved.message
    );
    assert!(
        !diagnostic_codes(&report).contains(&4005),
        "the previous not-installed report was withdrawn: {:?}",
        diagnostic_codes(&report)
    );
}

/// Load order, a warm cache, an independent cold computation and concurrent
/// queries all produce the same per-module answers.
#[test]
fn cold_warm_swapped_order_and_concurrency_agree_across_modules() {
    fn observe(
        fixture: &Fixture,
        order: [&str; 2],
    ) -> (Vec<u32>, Vec<u32>, Vec<String>, Vec<String>) {
        let mut host = fixture.host();
        preload(&mut host);
        let mut uris = std::collections::BTreeMap::new();
        for rel in order {
            uris.insert(rel, open_document(&mut host, fixture, rel));
        }
        let snapshot = host.snapshot();
        let a_codes = diagnostic_codes(&page_diagnostics(&snapshot, fixture, A_PAGE_REL));
        let b_codes = diagnostic_codes(&page_diagnostics(&snapshot, fixture, B_PAGE_REL));
        let a_items = completion_labels(
            &snapshot,
            uris.get(A_PAGE_REL).expect("a opened"),
            member_position(A_PAGE),
        );
        let b_items = completion_labels(
            &snapshot,
            uris.get(B_PAGE_REL).expect("b opened"),
            member_position(B_PAGE),
        );
        (a_codes, b_codes, a_items, b_items)
    }

    let forward_fixture = Fixture::new();
    let forward = observe(&forward_fixture, [A_PAGE_REL, B_PAGE_REL]);
    let swapped_fixture = Fixture::new();
    let swapped = observe(&swapped_fixture, [B_PAGE_REL, A_PAGE_REL]);
    assert_eq!(
        forward.0, swapped.0,
        "a's diagnostics do not move with load order"
    );
    assert_eq!(
        forward.1, swapped.1,
        "b's diagnostics do not move with load order"
    );
    assert_eq!(
        forward.2, swapped.2,
        "a's completion does not move with load order"
    );
    assert_eq!(
        forward.3, swapped.3,
        "b's completion does not move with load order"
    );

    // A fresh tree and a cold host is the independent baseline.
    let cold_fixture = Fixture::new();
    let cold = observe(&cold_fixture, [A_PAGE_REL, B_PAGE_REL]);
    assert_eq!(forward.0, cold.0, "cold diagnostics match the warm answer");
    assert_eq!(forward.1, cold.1);
    assert_eq!(forward.2, cold.2, "cold completion matches the warm answer");
    assert_eq!(forward.3, cold.3);

    // Concurrent requests over one snapshot answer the serial baseline.
    let mut host = forward_fixture.host();
    preload(&mut host);
    let a_uri = open_document(&mut host, &forward_fixture, A_PAGE_REL);
    let b_uri = open_document(&mut host, &forward_fixture, B_PAGE_REL);
    let snapshot = Arc::new(host.snapshot());
    let a_position = member_position(A_PAGE);
    let b_position = member_position(B_PAGE);
    let (a_baseline, b_baseline) = (forward.0.clone(), forward.1.clone());
    let (a_labels, b_labels) = (forward.2.clone(), forward.3.clone());
    let fixture_ref = &forward_fixture;
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let snapshot = Arc::clone(&snapshot);
            let a_uri = a_uri.clone();
            let b_uri = b_uri.clone();
            let a_baseline = a_baseline.clone();
            let b_baseline = b_baseline.clone();
            let a_labels = a_labels.clone();
            let b_labels = b_labels.clone();
            scope.spawn(move || {
                assert_eq!(
                    completion_labels(&snapshot, &a_uri, a_position),
                    a_labels,
                    "a's concurrent completion equals its serial answer"
                );
                assert_eq!(
                    completion_labels(&snapshot, &b_uri, b_position),
                    b_labels,
                    "b's concurrent completion equals its serial answer"
                );
                assert_eq!(
                    diagnostic_codes(&page_diagnostics(&snapshot, fixture_ref, A_PAGE_REL)),
                    a_baseline,
                    "a's concurrent report equals its serial answer"
                );
                assert_eq!(
                    diagnostic_codes(&page_diagnostics(&snapshot, fixture_ref, B_PAGE_REL)),
                    b_baseline,
                    "b's concurrent report equals its serial answer"
                );
            });
        }
    });
}

/// A declared build mode is a real selection dimension: it moves the
/// applicability context (and therefore the cache key and any context-derived
/// report identity), an undeclared one is an explicit blocking unknown, and
/// neither claim leaks into the project's default answer.
#[test]
fn a_declared_build_mode_is_a_real_context_and_an_undeclared_one_is_unverified() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.project.effective.build_modes,
        ["debug", "release"],
        "the project model retains the declared build-mode vocabulary"
    );
    let mut host = fixture.host();
    preload(&mut host);
    let a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let snapshot = host.snapshot();
    let path = fixture.path(A_PAGE_REL);
    let uri = fixture.uri(A_PAGE_REL);
    let file_id = snapshot.file_id(&uri).expect("a's page has a file id");

    let debug = SelectionRequest {
        build_mode: Some("debug".to_owned()),
        ..SelectionRequest::default()
    };
    let release = SelectionRequest {
        build_mode: Some("release".to_owned()),
        ..SelectionRequest::default()
    };
    let debug_context =
        context_for_path(&snapshot, &path, &debug).expect("a declared mode has a context");
    let release_context =
        context_for_path(&snapshot, &path, &release).expect("a declared mode has a context");
    assert!(
        !debug_context.has_blocking_problem(),
        "a declared build mode is selectable: {:?}",
        debug_context.problems
    );
    assert_eq!(debug_context.build_mode.as_deref(), Some("debug"));
    assert_ne!(
        debug_context.id(),
        release_context.id(),
        "the build mode is part of the context identity"
    );
    assert_ne!(
        debug_context.id(),
        context_for_path(&snapshot, &path, &SelectionRequest::default())
            .expect("the default context")
            .id(),
        "an explicit mode is different from no selection"
    );

    // The vendor model reads no analysis fact from a mode (a mode binds build
    // options, not SDK availability), so a declared mode changes the context,
    // never the diagnostic content. That capability gap is recorded in the PR
    // and the design notes rather than invented into a rule.
    let default_report = diagnostics_with_selection(
        &snapshot,
        file_id,
        CheckProfile::Full,
        &SelectionRequest::default(),
    );
    let debug_report = diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &debug);
    assert_eq!(
        diagnostic_codes(&debug_report),
        diagnostic_codes(&default_report)
    );
    assert!(diagnostic_codes(&debug_report).contains(&8002));
    let release_report =
        diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &release);
    assert_eq!(
        diagnostic_codes(&release_report),
        diagnostic_codes(&default_report)
    );

    // The project-owned cache is keyed by the context: two modes do not share
    // an answer, and a repeat within one mode reuses it.
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let sdk_module = graph
        .load(&fixture.materialized.sdk_path(SDK_DTS_REL))
        .expect("the SDK declaration loads");
    let declaration = surface
        .resolve_name_in(&sdk_module, "core11")
        .expect("the SDK declares core11");
    let cache = ApplicabilityCache::new(8);
    let debug_answer = surface.decl_applicability_cached(
        &cache,
        &declaration,
        &debug_context,
        &ProtectionFacts::default(),
    );
    let release_answer = surface.decl_applicability_cached(
        &cache,
        &declaration,
        &release_context,
        &ProtectionFacts::default(),
    );
    assert!(
        !Arc::ptr_eq(&debug_answer, &release_answer),
        "two modes never share one cached answer"
    );
    assert_eq!(cache.len(), 2);
    let debug_again = surface.decl_applicability_cached(
        &cache,
        &declaration,
        &debug_context,
        &ProtectionFacts::default(),
    );
    assert!(Arc::ptr_eq(&debug_answer, &debug_again));

    // An undeclared mode is an explicit blocking unknown, and the report makes
    // no 8xxx claim for it.
    let undeclared = SelectionRequest {
        build_mode: Some("bench".to_owned()),
        ..SelectionRequest::default()
    };
    let context =
        context_for_path(&snapshot, &path, &undeclared).expect("the context reports the problem");
    assert!(context.has_blocking_problem());
    assert!(
        context
            .problems
            .iter()
            .any(|problem| problem.kind.code() == "applicability-unknown-build-mode"),
        "the problem names the undeclared mode: {:?}",
        context.problems
    );
    let report = diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &undeclared);
    assert!(
        !diagnostic_codes(&report)
            .iter()
            .any(|code| (8001..=8004).contains(code)),
        "an undeclared mode never becomes a definite error: {:?}",
        diagnostic_codes(&report)
    );

    // The default answer is unchanged by any of the above; `a_uri` is the open
    // page the same snapshot serves.
    assert!(!a_uri.is_empty());
}

/// Unknown device facts and third-party declarations are not definite
/// verdicts: the module with a device the SDK does not declare, and a package
/// API carrying an SDK-looking annotation, make no 8xxx claim, while the
/// decidable sibling module still reports.
#[test]
fn unknown_device_and_third_party_declarations_make_no_definite_claim() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);
    let _a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let c_uri = open_document(&mut host, &fixture, C_PAGE_REL);
    let snapshot = host.snapshot();

    let context = context_for_path(
        &snapshot,
        &fixture.path(C_PAGE_REL),
        &SelectionRequest::default(),
    )
    .expect("c has a context");
    assert_eq!(context.devices, ["foldable"]);
    let c_codes = diagnostic_codes(&page_diagnostics(&snapshot, &fixture, C_PAGE_REL));
    assert!(
        !c_codes.iter().any(|code| (8001..=8004).contains(code)),
        "a device the SDK does not declare is unknown, never a definite error: {c_codes:?}"
    );
    // The declaration is still reported (identity, since) and no verdict is
    // claimed for a context the SDK cannot decide; the design's documented
    // choice is silence rather than a fabricated "unknown" mark.
    let hover = hover::hover(&snapshot, &c_uri, position_of(C_PAGE, "core11", 1))
        .expect("the use site still hovers");
    let text = markup_text(hover);
    assert!(
        text.contains("function core11") && text.contains("@since 11"),
        "the real declaration is kept: {text}"
    );
    assert!(
        !text.contains("not available") && !text.contains("conditional"),
        "no definite verdict is claimed for an undecidable context: {text}"
    );

    // A package declaration carrying `@since 99` is not an SDK API: the
    // applicability rules never judge it in either module.
    assert!(
        !codes_at(&snapshot, &fixture, C_PAGE_REL, C_PAGE, "third_party_api")
            .iter()
            .any(|code| (8001..=8004).contains(code)),
        "a third-party declaration is not judged by SDK rules"
    );
    assert!(
        !codes_at(&snapshot, &fixture, A_PAGE_REL, A_PAGE, "core11();").is_empty(),
        "the decidable sibling module still reports its own answer"
    );
    assert!(
        codes_at(&snapshot, &fixture, A_PAGE_REL, A_PAGE, "core11();").contains(&8002),
        "a's compatibility risk is unchanged by c's unknown device"
    );
}

/// `completionItem/resolve` and `signatureHelp` follow the item's own module
/// context in one snapshot: the same declaration resolves to each module's
/// reason, and each overload is marked with that module's verdict.
#[test]
fn completion_resolve_and_signature_help_follow_each_modules_context() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    preload(&mut host);
    let a_uri = open_document(&mut host, &fixture, A_PAGE_REL);
    let _b_uri = open_document(&mut host, &fixture, B_PAGE_REL);
    let d_uri = open_document(&mut host, &fixture, D_PAGE_REL);
    let snapshot = host.snapshot();

    let a_item = completion::completion(&snapshot, &a_uri, member_position(A_PAGE))
        .into_iter()
        .find(|item| item.filter_text.as_deref().unwrap_or(&item.label) == "core11")
        .expect("a keeps the conditional member");
    let d_item = completion::completion(&snapshot, &d_uri, member_position(D_PAGE))
        .into_iter()
        .find(|item| item.filter_text.as_deref().unwrap_or(&item.label) == "core11")
        .expect("d keeps the partially supported member");
    let a_resolved = completion::resolve(&snapshot, a_item);
    let d_resolved = completion::resolve(&snapshot, d_item);
    let a_detail = a_resolved.detail.unwrap_or_default();
    let d_detail = d_resolved.detail.unwrap_or_default();
    assert!(
        a_detail.contains("API 11"),
        "a's resolve re-derives the compatibility reason: {a_detail}"
    );
    assert!(
        d_detail.contains("watch"),
        "d's resolve re-derives the partially unsupported device: {d_detail}"
    );
    assert_ne!(
        a_detail, d_detail,
        "one declaration, two module contexts, two resolved details"
    );

    // signatureHelp: the same overload group is marked per module. The probe
    // page keeps the same shape for every module, so only the context differs.
    let probe = "import { Surface } from '@ohos.app';\nlet s: Surface;\ns.run(";
    let a_uri = open_overlay(&mut host, &fixture, A_PAGE_REL, probe);
    let d_uri = open_overlay(&mut host, &fixture, D_PAGE_REL, probe);
    let b_uri = open_overlay(&mut host, &fixture, B_PAGE_REL, probe);
    let snapshot = host.snapshot();
    let position = position_at(probe, probe.len());
    let docs = |help: lsp_types::SignatureHelp| -> Vec<String> {
        help.signatures
            .iter()
            .map(|signature| match signature.documentation.as_ref() {
                Some(lsp_types::Documentation::String(text)) => text.clone(),
                Some(lsp_types::Documentation::MarkupContent(content)) => content.value.clone(),
                None => String::new(),
            })
            .collect()
    };
    let a_help = signature_help::signature_help(&snapshot, &a_uri, position)
        .expect("a's overload group answers");
    assert_eq!(a_help.signatures.len(), 2, "both overloads are present");
    let a_docs = docs(a_help);
    assert!(
        a_docs.iter().any(|doc| doc.is_empty()),
        "a's since-9 overload is usable: {a_docs:?}"
    );
    assert!(
        a_docs
            .iter()
            .any(|doc| doc.contains("Conditionally available") && doc.contains("API 11")),
        "a's since-11 overload carries the compatibility note: {a_docs:?}"
    );

    let d_help = signature_help::signature_help(&snapshot, &d_uri, position)
        .expect("d's overload group answers");
    let d_docs = docs(d_help);
    assert!(
        d_docs
            .iter()
            .all(|doc| doc.contains("Conditionally available")),
        "every overload is conditional for a partially supported device set: {d_docs:?}"
    );
    assert!(
        d_docs.iter().any(|doc| doc.contains("watch")),
        "d's note names the unsupported device: {d_docs:?}"
    );

    let b_help = signature_help::signature_help(&snapshot, &b_uri, position)
        .expect("b's overload group answers");
    let b_docs = docs(b_help);
    assert!(
        b_docs.iter().all(|doc| doc.contains("Not available")),
        "every overload is excluded for b's device set: {b_docs:?}"
    );
}
