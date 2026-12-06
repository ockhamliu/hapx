//! The bounded SDK ambient/prelude bootstrap, **loader side** (see
//! `docs/arkts-lsp-design.md`).
//!
//! A page uses `Text`/`Column`/`Resource` with no import. The project preload
//! must publish the declarations of those ambient globals into the frozen input
//! table — bounded, name-driven and honest about what it could not do — so a
//! query afterwards resolves them with no provider read.
//!
//! Coverage:
//! * success — a page naming `Text`/`Column`/`Resource` publishes exactly
//!   `component/text.d.ts`, `component/column.d.ts` and
//!   `api/global/resource.d.ts`, and the project table stays complete;
//! * boundary — a name no declaration answers publishes nothing (no invented
//!   input); an `api/@ohos.*.d.ts` module declaration is never ambient; a spent
//!   file budget truncates the ambient batch honestly; the plan is pure and both
//!   its caps hold at the documented boundary, each reporting the cut;
//! * degradation — no SDK means exactly the pre-bootstrap load;
//! * production — the same publication through `AnalysisHost::new` +
//!   `SdkModel::new` over a real tempdir SDK tree;
//! * no query IO — after the preload, the queries that exist today read nothing
//!   from the provider.
//!
//! Sibling S5b wires the *query* side (ambient scope resolution, definition on
//! `Text`). This file owns the loader half: what the preload publishes. The
//! no-IO check therefore measures queries that exist today
//! (`internal_diagnostics`, `document_symbols`) and proves the ambient
//! declarations are frozen inputs; definition-on-`Text` becomes the S5b
//! assertion without changing this fixture.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::base_db::{InputView, MemLoaderIo};
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::document_symbol::document_symbols;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::ambient::MAX_AMBIENT_REEXPORT_PASSES;
use arkts_lsp::resolution::bootstrap::{
    MAX_AMBIENT_NAMES, MAX_BOOTSTRAP_ALIAS_FILES, MAX_BOOTSTRAP_FILES, SdkBootstrapPlan,
    ambient_candidate_names,
};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ParseConfig;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/amb/project";
const ETS: &str = "/amb/project/entry/src/main/ets";
const PAGE: &str = "/amb/project/entry/src/main/ets/Index.ets";

const SDK_ROOT: &str = "/amb/sdk";
const SDK_SUBROOT: &str = "/amb/sdk/openharmony/ets";
const SDK_COMPONENT: &str = "/amb/sdk/openharmony/ets/component";
const SDK_TOP: &str = "/amb/sdk/openharmony/ets/global.d.ts";
const SDK_API_DECL: &str = "/amb/sdk/openharmony/ets/api/@ohos.ability.d.ts";

const COMPONENT_TEXT: &str = "/amb/sdk/openharmony/ets/component/text.d.ts";
const COMPONENT_COLUMN: &str = "/amb/sdk/openharmony/ets/component/column.d.ts";
const COMPONENT_BUTTON: &str = "/amb/sdk/openharmony/ets/component/button.d.ts";
const COMPONENT_DUPLICATE: &str = "/amb/sdk/openharmony/ets/component/zz_dup.d.ts";
const GLOBAL_RESOURCE: &str = "/amb/sdk/openharmony/ets/api/global/resource.d.ts";

const COMPONENT_TEXT_TEXT: &str =
    "export interface TextInterface { }\ndeclare const Text: TextInterface;\n";
const COMPONENT_COLUMN_TEXT: &str = "declare class Column { }\ndeclare class ColumnAttribute { }\n";
const COMPONENT_BUTTON_TEXT: &str = "declare const Button: ButtonInterface;\n";
const GLOBAL_RESOURCE_TEXT: &str = "export interface Resource { id: number; }\n";
const GLOBAL_TOP_TEXT: &str = "declare interface GlobalThing { }\n";
const API_DECL_TEXT: &str = "export declare const ability: number;\n";

/// The page names three ambient globals and imports nothing: the exact shape
/// the bootstrap exists for.
const PAGE_TEXT: &str = "const column = new Column();\n\
                          const text = new Text('hi');\n\
                          const res: Resource = source;\n";

/// The requested names as the plan's `&[String]` argument.
fn asked_names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| name.to_string()).collect()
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
            oh_modules_roots: vec![PathBuf::from(ROOT).join("oh_modules")],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "ambient-bootstrap".to_string(),
    })
}

/// The Hermetic SDK tree plus the page: the three ambient areas the plan seeds
/// from, an `api/` module declaration that must never be ambient, and an
/// unused component.
fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(COMPONENT_TEXT, COMPONENT_TEXT_TEXT)
        .add_file(COMPONENT_COLUMN, COMPONENT_COLUMN_TEXT)
        .add_file(COMPONENT_BUTTON, COMPONENT_BUTTON_TEXT)
        .add_file(GLOBAL_RESOURCE, GLOBAL_RESOURCE_TEXT)
        .add_file(SDK_TOP, GLOBAL_TOP_TEXT)
        .add_file(SDK_API_DECL, API_DECL_TEXT);
    io
}

fn sdk_for(io: &Arc<MemLoaderIo>) -> Arc<SdkModel> {
    Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)))
}

fn preloaded(io: Arc<MemLoaderIo>, sdk: Arc<SdkModel>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    host.preload_project();
    host
}

fn open_page(host: &mut AnalysisHost) {
    host.open(Document::from_path(
        path_to_uri(Path::new(PAGE)),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
}

/// The published file inputs, sorted: the exact set the preload froze.
fn published(host: &AnalysisHost) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = host.snapshot().inputs().file_paths().cloned().collect();
    paths.sort();
    paths
}

// --------------------------------------------------------------- publication

/// The core contract: a page that imports nothing but names `Text`, `Column`
/// and `Resource` makes the preload publish exactly the files that **declare**
/// them, and the project table stays complete.
#[test]
fn a_page_naming_ambient_globals_publishes_their_declaration_files() {
    let io = fixture_io();
    let sdk = sdk_for(&io);
    assert!(
        sdk.declaration_subroot() == Some(Path::new(SDK_SUBROOT)),
        "the fixture SDK's ambient areas hang off the subroot"
    );
    let mut expected = vec![
        PathBuf::from(PAGE),
        PathBuf::from(COMPONENT_TEXT),
        PathBuf::from(COMPONENT_COLUMN),
        PathBuf::from(GLOBAL_RESOURCE),
    ];
    expected.sort();
    let host = preloaded(io, sdk);
    assert_eq!(
        published(&host),
        expected,
        "the page plus exactly the three declaring files; nothing else"
    );
    assert!(
        host.snapshot()
            .inputs()
            .file(Path::new(COMPONENT_BUTTON))
            .is_none(),
        "an ambient file no name asks for stays unpublished"
    );
    assert!(
        host.snapshot().inputs().file(Path::new(SDK_TOP)).is_none(),
        "a top-level declaration no name asks for stays unpublished"
    );

    let completeness = host.input_completeness();
    assert_eq!(
        completeness.targets, 1,
        "the page is the only check target: {completeness:?}"
    );
    assert_eq!(completeness.loaded, 1);
    assert!(!completeness.truncated);
    assert_eq!(completeness.failures, 0);
    assert!(
        host.project_inputs_complete(),
        "an ambient batch that all resolved keeps the table complete"
    );
}

/// A page name no declaration answers publishes nothing extra and invents
/// nothing: the walk's existing closure is the whole publication, the name is
/// recorded as unmatched, and the table still completes because the fixture SDK
/// surface was observed completely.
#[test]
fn a_name_no_declaration_answers_publishes_nothing() {
    const UNMATCHED: &str = "const thing = new NotARealComponent();\n";
    let io = fixture_io();
    io.set_text(PAGE, UNMATCHED);
    let sdk = sdk_for(&io);
    let host = preloaded(io, sdk);

    assert_eq!(
        published(&host),
        vec![PathBuf::from(PAGE)],
        "only the page; no invented input for `NotARealComponent`"
    );
    assert!(
        host.inputs()
            .file_paths()
            .all(|path| path != Path::new(COMPONENT_BUTTON)),
        "not even a nearby ambient file is pulled in"
    );
    assert!(host.project_inputs_complete());
}

/// `api/@ohos.*.d.ts` is a module declaration, never an ambient global: a page
/// naming `Ability` (or `Ohos`) must not publish it. This is the negative that
/// keeps `api/`'s module declarations out of the bootstrap.
#[test]
fn an_api_module_declaration_is_never_ambient() {
    let io = fixture_io();
    io.set_text(PAGE, "const ability = makeAbility();\nconst ohos = 1;\n");
    let sdk = sdk_for(&io);
    let host = preloaded(io, sdk);
    assert!(
        host.inputs().file(Path::new(SDK_API_DECL)).is_none(),
        "the @ohos.* declaration is not published for a bare name: {:?}",
        published(&host)
    );
    // The ambient surface excludes `api/`'s module declarations entirely, so no
    // spelling of the module can reach one.
    let sdk = sdk_for(&fixture_io());
    for name in ["Ability", "Ohos", "@ohos.ability", "ohos.ability"] {
        assert!(
            SdkBootstrapPlan::from_names(&sdk, &[name.to_string()])
                .files()
                .iter()
                .all(|path| path != Path::new(SDK_API_DECL)),
            "{name} must not resolve to the api module declaration"
        );
    }
}

/// A spent file budget cuts the ambient batch at a prefix and says so: the
/// page is published, the ambient declarations are not, and the table is
/// explicitly incomplete rather than silently short.
#[test]
fn a_spent_file_budget_truncates_the_ambient_batch_honestly() {
    let io = fixture_io();
    let mut host =
        AnalysisHost::with_loader_io(project(), sdk_for(&io), io).with_load_budget(LoadBudget {
            max_files: 1,
            max_dirs: 1024,
            max_rounds: 8,
            ..LoadBudget::default()
        });
    let load = host.preload_project();

    assert!(load.report.truncated, "the budget cut the ambient batch");
    assert_eq!(
        load.report.files, 1,
        "the page was published; the ambient batch is the honest prefix"
    );
    assert_eq!(published(&host), vec![PathBuf::from(PAGE)]);
    assert!(
        !host.project_inputs_complete(),
        "a truncated batch must not claim a complete table"
    );
}

/// An ambient area nobody can read makes every name it might have declared
/// **unknown**, and that reaches the load report, the snapshot and the plan —
/// never a silent "not found". The project closure itself stays complete, so
/// the two completeness axes are visibly independent.
#[test]
fn an_unreadable_ambient_area_reaches_the_load_report_and_the_snapshot() {
    let io = fixture_io();
    io.fail(COMPONENT_BUTTON, "unreadable");
    let sdk = sdk_for(&io);
    assert!(
        !sdk.ambient_index().is_complete(),
        "the model records the unreadable candidate"
    );
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();

    assert!(
        load.report.ambient_incomplete,
        "the plan could not prove the ambient surface: {:?}",
        load.report.ambient_unmatched
    );
    assert!(
        host.project_inputs_complete(),
        "the project closure is whole: the ambient axis is a separate claim"
    );
    assert!(
        !host.sdk_ambient_complete(),
        "the host must not claim a complete SDK surface"
    );
    assert!(
        !host.snapshot().sdk_ambient_complete(),
        "the snapshot carries the same claim, and it is false"
    );
    assert!(
        !host.snapshot().input_completeness().sdk_ambient_complete(),
        "the completeness record has its own SDK predicate"
    );
    assert!(
        host.snapshot().input_completeness().is_complete(),
        "and the SDK axis must not leak into the project-table claim"
    );
}

/// An unlistable ambient **area** is unknown surface too: no candidate below it
/// was ever recorded, so the model says so instead of reporting an empty area.
#[test]
fn an_unlistable_ambient_area_makes_the_surface_incomplete() {
    let io = fixture_io();
    io.fail(SDK_COMPONENT, "unlistable");
    let sdk = sdk_for(&io);
    assert!(!sdk.ambient_index().is_complete());
    assert_eq!(
        sdk.ambient_index().discovery().unlistable,
        vec![PathBuf::from(SDK_COMPONENT)]
    );
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        !host.sdk_ambient_complete(),
        "the load cannot claim what the model could not observe"
    );
    assert!(
        load.report.ambient_incomplete,
        "and the report says the ambient batch is not proof"
    );
}

/// A name past the **file** cap is a visible cut, not a silent one: the report
/// says the batch is incomplete and the unmatched trace names what it kept.
#[test]
fn a_name_past_the_file_cap_reports_the_cut() {
    let io = fixture_io();
    // One more **distinct declaring file** than the batch may publish, each
    // declaring one name, so every requested name genuinely exists and each
    // needs its own file.
    let mut page = String::new();
    for index in 0..=MAX_BOOTSTRAP_FILES {
        io.add_file(
            format!("{SDK_COMPONENT}/cap{index}.d.ts"),
            format!("declare const Cap{index}: number;\n"),
        );
        page.push_str(&format!("const used{index} = Cap{index};\n"));
    }
    io.set_text(PAGE, &page);
    let mut host = AnalysisHost::with_loader_io(project(), sdk_for(&io), io);
    let load = host.preload_project();

    assert_eq!(
        load.report.files,
        1 + MAX_BOOTSTRAP_FILES,
        "the page plus exactly the capped batch"
    );
    assert!(
        load.report.ambient_incomplete,
        "the batch stopped at the cap and must say so"
    );
    assert!(
        !host.sdk_ambient_complete(),
        "a cut batch is not a complete ambient answer"
    );
}

/// A merged name publishes every contributing file in sorted path order, and
/// the multi-file page keeps that group at the name's discovery position.
#[test]
fn merged_declarations_publish_every_site_and_pages_keep_discovery_order() {
    let io = fixture_io();
    // `Text` is declared by a second ambient file that sorts after
    // `component/text.d.ts`; both sites carry the merged public surface.
    io.add_file(
        COMPONENT_DUPLICATE,
        "declare const Text: TextInterface;\ndeclare const ZzExtra: number;\n",
    )
    .set_text(
        PAGE,
        "const a = new Text('x');\nconst b = new Column();\nconst c: Resource = r;\n",
    );
    let sdk = sdk_for(&io);
    let plan = SdkBootstrapPlan::from_names(
        &sdk,
        &[
            "Text".to_string(),
            "Column".to_string(),
            "Resource".to_string(),
        ],
    );
    assert_eq!(
        plan.files(),
        &[
            PathBuf::from(COMPONENT_TEXT),
            PathBuf::from(COMPONENT_DUPLICATE),
            PathBuf::from(COMPONENT_COLUMN),
            PathBuf::from(GLOBAL_RESOURCE),
        ],
        "the merged `Text` group keeps path order, and the rest keep discovery order"
    );
    assert!(plan.is_complete(), "a duplicate is not an incompleteness");

    let mut host = preloaded(io, sdk);
    open_page(&mut host);
    assert_eq!(
        published(&host),
        {
            let mut expected = vec![
                PathBuf::from(PAGE),
                PathBuf::from(COMPONENT_TEXT),
                PathBuf::from(COMPONENT_DUPLICATE),
                PathBuf::from(COMPONENT_COLUMN),
                PathBuf::from(GLOBAL_RESOURCE),
            ];
            expected.sort();
            expected
        },
        "every merged declaration site is published once"
    );
    assert!(host.sdk_ambient_complete());
}

/// No SDK degrades byte for byte: an empty plan adds nothing to the frontier,
/// so only the page is published and the walk is the pre-bootstrap one.
#[test]
fn no_sdk_publishes_nothing_extra() {
    let io = fixture_io();
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io);
    host.preload_project();
    assert_eq!(
        published(&host),
        vec![PathBuf::from(PAGE)],
        "with no SDK the ambient bootstrap is a no-op"
    );
    assert!(host.project_inputs_complete());
}

// --------------------------------------------------------------- the plan itself

/// The plan is pure and deterministic, and both caps hold at the documented
/// boundary — each reporting its cut instead of silently shorting.
#[test]
fn the_plan_is_pure_and_its_caps_hold() {
    let sdk = sdk_for(&fixture_io());

    // Determinism: same inputs, identical files.
    let names: Vec<String> = ["Text", "Column", "Resource"]
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(
        SdkBootstrapPlan::from_names(&sdk, &names).files(),
        SdkBootstrapPlan::from_names(&sdk, &names).files(),
        "the plan is pure: same SDK and names, same files"
    );

    // The name cap: a text past the bound contributes exactly its first
    // `MAX_AMBIENT_NAMES` distinct capitalized tokens.
    let mut text = String::new();
    for index in 0..(MAX_AMBIENT_NAMES + 7) {
        text.push_str(&format!("const Name{index} = 1;\n"));
    }
    let scanned = ambient_candidate_names(&text, ParseConfig::arkts());
    assert_eq!(scanned.len(), MAX_AMBIENT_NAMES);
    assert!(scanned.is_truncated(), "a capped scan reports the cut");
    assert_eq!(scanned.names()[0], "Name0", "source order");
    assert_eq!(
        scanned.names()[MAX_AMBIENT_NAMES - 1],
        format!("Name{}", MAX_AMBIENT_NAMES - 1)
    );

    // The file cap: a page naming more ambient declarations than the cap
    // yields exactly `MAX_BOOTSTRAP_FILES`, a deterministic prefix.
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..(MAX_BOOTSTRAP_FILES + 5) {
        io.add_file(
            format!("{SDK_COMPONENT}/c{index}.d.ts"),
            format!("declare const C{index}: number;\n"),
        );
    }
    let big = sdk_for(&io);
    let asked: Vec<String> = (0..(MAX_BOOTSTRAP_FILES + 5))
        .map(|index| format!("C{index}"))
        .collect();
    let plan = SdkBootstrapPlan::from_names(&big, &asked);
    let first = PathBuf::from(format!("{SDK_COMPONENT}/c0.d.ts"));
    let last = PathBuf::from(format!("{SDK_COMPONENT}/c{}.d.ts", MAX_BOOTSTRAP_FILES - 1));
    assert_eq!(
        plan.len(),
        MAX_BOOTSTRAP_FILES,
        "the file cap is the documented bound"
    );
    assert!(
        !plan.is_complete(),
        "a plan the cap cut must not claim completeness"
    );
    assert_eq!(plan.files().first(), Some(&first));
    assert_eq!(
        plan.files().last(),
        Some(&last),
        "the plan is the requested prefix, not an arbitrary subset"
    );
}

// ----------------------------------------------------------- alias closure

/// The alias closure at the plan level: a **published** declaration file that
/// names a `type` alias publishes the file the alias is declared in, and a file
/// that nothing published references stays unpublished.
///
/// This is the guard that keeps "an SDK declaration is the answer, never the
/// question": the alias edge may only be read from a file the plan already
/// publishes. `component/column.d.ts` is published because the page names
/// `Column`; its alias reference reaches `used_alias.d.ts`; `unused_alias.d.ts`
/// is referenced by nobody and must stay out.
#[test]
fn an_alias_reference_publishes_its_declaration_but_never_seeds_one() {
    const COLUMN_TEXT: &str = "\
declare class Column { }
declare class ColumnAttribute {
  width(value: UsedAlias): void;
}
";
    const USED_ALIAS_TEXT: &str = "declare type UsedAlias = number | string;\n";
    const UNUSED_ALIAS_TEXT: &str = "declare type UnusedAlias = number;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, "const column = new Column();\n")
        .add_file(COMPONENT_COLUMN, COLUMN_TEXT)
        // The `api/global` area must be listable, or the SDK surface itself is
        // reported incomplete and the plan cannot claim completeness for a
        // reason unrelated to the alias closure.
        .add_file(GLOBAL_RESOURCE, GLOBAL_RESOURCE_TEXT)
        .add_file(format!("{SDK_COMPONENT}/used_alias.d.ts"), USED_ALIAS_TEXT)
        .add_file(
            format!("{SDK_COMPONENT}/unused_alias.d.ts"),
            UNUSED_ALIAS_TEXT,
        );
    let sdk = sdk_for(&io);

    let plan = SdkBootstrapPlan::from_names(&sdk, &asked_names(&["Column"]));
    assert!(
        plan.is_complete(),
        "no bound was hit, so the plan is complete: {plan:?}"
    );
    assert_eq!(
        plan.files(),
        [
            PathBuf::from(COMPONENT_COLUMN),
            PathBuf::from(format!("{SDK_COMPONENT}/used_alias.d.ts")),
        ],
        "the named declaration plus the alias its file needs — in that order"
    );

    let host = preloaded(io, sdk);
    let files = published(&host);
    assert!(
        files.contains(&PathBuf::from(format!("{SDK_COMPONENT}/used_alias.d.ts"))),
        "the aliased declaration is a frozen input: {files:?}"
    );
    assert!(
        !files.contains(&PathBuf::from(format!("{SDK_COMPONENT}/unused_alias.d.ts"))),
        "an alias nothing published names is not published: {files:?}"
    );
}

/// The alias closure has its **own** budget: a published file aliasing more
/// declarations than [`MAX_BOOTSTRAP_ALIAS_FILES`] publishes exactly the bound
/// and reports the plan incomplete — it neither eats the name/heritage budget
/// nor claims completeness it does not have.
#[test]
fn the_alias_closure_reports_its_own_budget() {
    let mut column = String::from("declare class Column { }\n");
    let mut aliases = String::from("declare type Aggregate = ");
    for index in 0..(MAX_BOOTSTRAP_ALIAS_FILES + 2) {
        aliases.push_str(&format!("Alias{index} | "));
    }
    aliases.push_str("number;\n");
    column.push_str(&aliases);
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, "const column = new Column();\n")
        .add_file(COMPONENT_COLUMN, column)
        .add_file(GLOBAL_RESOURCE, GLOBAL_RESOURCE_TEXT);
    for index in 0..(MAX_BOOTSTRAP_ALIAS_FILES + 2) {
        io.add_file(
            format!("{SDK_COMPONENT}/alias{index}.d.ts"),
            format!("declare type Alias{index} = number;\n"),
        );
    }
    let sdk = sdk_for(&io);
    let plan = SdkBootstrapPlan::from_names(&sdk, &asked_names(&["Column"]));
    assert!(
        !plan.is_complete(),
        "a plan the alias budget cut must not claim completeness"
    );
    assert_eq!(
        plan.len(),
        1 + MAX_BOOTSTRAP_ALIAS_FILES,
        "the seed file plus exactly the alias budget"
    );

    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.ambient_incomplete,
        "the cut reaches the load report as an explicit incompleteness"
    );
    assert!(
        !host.sdk_ambient_complete(),
        "the snapshot's SDK completeness axis reports the same cut"
    );
}

// ----------------------------------------------------- production provider

/// The same publication over real files: a tempdir project discovered from its
/// manifests and a tempdir SDK read by `SdkModel::new`, both through
/// `AnalysisHost::new` (the production `FsLoaderIo`).
#[test]
fn the_production_provider_publishes_the_ambient_declarations() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ets = temp.path().join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(
        temp.path().join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        temp.path().join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n",
    )
    .expect("module manifest");
    let page = ets.join("pages/Index.ets");
    std::fs::write(&page, PAGE_TEXT).expect("page");

    let sdk_root = temp.path().join("sdk");
    let component = sdk_root.join("openharmony/ets/component");
    let global = sdk_root.join("openharmony/ets/api/global");
    std::fs::create_dir_all(&component).expect("component area");
    std::fs::create_dir_all(&global).expect("global area");
    let text = component.join("text.d.ts");
    let column = component.join("column.d.ts");
    let resource = global.join("resource.d.ts");
    std::fs::write(&text, COMPONENT_TEXT_TEXT).expect("text declaration");
    std::fs::write(&column, COMPONENT_COLUMN_TEXT).expect("column declaration");
    std::fs::write(&resource, GLOBAL_RESOURCE_TEXT).expect("resource declaration");

    let project = Arc::new(ProjectModel::discover_with_error(temp.path()).expect("the project"));
    let sdk = Arc::new(SdkModel::new(sdk_root));
    assert!(
        sdk.ambient_files().contains(&text),
        "the production model records the ambient areas: {:?}",
        sdk.ambient_files()
    );
    let mut host = AnalysisHost::new(project, sdk);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "a real SDK tree reads cleanly: {:?}",
        load.report.failures
    );

    // The project's own dependency manifests are published inputs too: the
    // declared HSP graph is a *fact about the project*, and a query must be able
    // to read it without going back to the disk.
    let mut expected = vec![
        page,
        temp.path().join("build-profile.json5"),
        temp.path().join("entry/src/main/module.json5"),
        text,
        column,
        resource,
    ];
    expected.sort();
    assert_eq!(published(&host), expected);
    assert!(host.project_inputs_complete());
}

// ----------------------------------------------------------- no query reads

/// After the preload the ambient declarations are frozen inputs, and the
/// queries that exist today read nothing from the provider.
///
/// The caveat is explicit: S5b owns definition-on-`Text`, so this measures
/// `internal_diagnostics` and `document_symbols` on an open page plus the fact
/// that the declaration text is answerable from the frozen view.
#[test]
fn a_preloaded_ambient_declaration_answers_without_a_provider_read() {
    let io = fixture_io();
    let mut host = preloaded(io.clone(), sdk_for(&io));
    open_page(&mut host);
    let snapshot = host.snapshot();

    // The frozen view answers the declaration's text itself: the input is
    // published, not merely listed.
    assert!(
        snapshot.inputs().file(Path::new(COMPONENT_TEXT)).is_some(),
        "the ambient declaration is a published input"
    );
    assert_eq!(
        snapshot
            .input_view()
            .text(Path::new(COMPONENT_TEXT))
            .as_deref(),
        Some(COMPONENT_TEXT_TEXT)
    );

    let before = snapshot.provider_reads();
    assert_eq!(before, 0, "the fresh snapshot starts from frozen inputs");
    let _ = internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)));
    let _ = document_symbols(&snapshot, &path_to_uri(Path::new(PAGE)));
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "the queries read nothing: the ambient publication is complete"
    );
}

/// The ambient areas are read exactly one level deep, so a declaration nested
/// below an ambient area is **not** preloaded: the scan never recurses into the
/// declaration tree, which is what keeps the bootstrap from becoming the whole
/// `ets` tree preload it exists to avoid.
#[test]
fn a_nested_declaration_below_an_ambient_area_is_not_preloaded() {
    let io = fixture_io();
    let nested = format!("{SDK_COMPONENT}/nested/deep.d.ts");
    io.add_file(&nested, "declare const DeepGlobal: number;\n")
        .set_text(PAGE, "const used = new DeepGlobal();\n");
    let sdk = sdk_for(&io);
    assert!(
        !sdk.ambient_files().contains(&PathBuf::from(&nested)),
        "the ambient area is one level deep: {:?}",
        sdk.ambient_files()
    );
    assert!(
        sdk.ambient_index().get("DeepGlobal").is_none(),
        "a nested declaration is not an ambient global"
    );
    let plan = SdkBootstrapPlan::from_names(&sdk, &["DeepGlobal".to_string()]);
    assert!(
        plan.is_empty(),
        "and the plan publishes nothing for it: {:?}",
        plan.files()
    );
    let mut host = preloaded(io, sdk);
    open_page(&mut host);
    assert!(
        !published(&host).contains(&PathBuf::from(&nested)),
        "nothing below the first level enters the frozen inputs: {:?}",
        published(&host)
    );
}

// ------------------------------------------------- ambient re-exports (item 三)

/// A name an ambient file only **re-exports** resolves to the file that
/// *declares* it, never to the barrel: `export { X } from './text'` and
/// `export { Resource as AltResource } from '../api/global/resource'` publish
/// the declaring files, and the plan looks them up exactly like a locally
/// declared name.
#[test]
fn a_reexported_name_publishes_the_declaring_file_not_the_barrel() {
    let io = fixture_io();
    let barrel = format!("{SDK_COMPONENT}/barrel.d.ts");
    io.add_file(
        &barrel,
        "export { Text } from './text';\n\
         export { Resource as AltResource } from '../api/global/resource';\n",
    );
    let sdk = sdk_for(&io);
    let index = sdk.ambient_index();
    assert!(index.is_complete(), "{:?}", index.discovery());
    assert_eq!(
        index.get("Text").map(|(path, _)| path),
        Some(Path::new(COMPONENT_TEXT)),
        "the re-exported name points at the declaration, not the barrel"
    );
    assert_eq!(
        index.get("AltResource").map(|(path, _)| path),
        Some(Path::new(GLOBAL_RESOURCE)),
        "an aliased re-export publishes the target's declaration"
    );

    let plan = SdkBootstrapPlan::from_names(&sdk, &asked_names(&["AltResource"]));
    assert_eq!(
        plan.files(),
        &[PathBuf::from(GLOBAL_RESOURCE)],
        "the plan publishes the declaring file for a re-exported name"
    );
    assert!(plan.is_complete());
    assert!(plan.unmatched().is_empty());
}

/// `export * from` and `export type { X as Y } from` publish the target's
/// names, and a **type-only** re-export is indexed like any other: the index
/// does not re-decide the space a name occupies.
///
/// The value-only target is the boundary the decision is measured on (issue
/// finding 1). The import catalog narrows `export type { const }` to the
/// empty space set and publishes no clause for it; this index still records the
/// alias, because its question is *which file declares the name*, and it runs
/// before the module graph, so it cannot see the target declaration's spaces.
/// Dropping the edge would remove the **type** alias case too (`export type {
/// Shape as Alias }`), so the space-agnostic indexing is the correct reading of
/// one table by two differently-questioned readers.
#[test]
fn star_and_type_only_reexports_are_indexed() {
    let io = fixture_io();
    io.add_file(
        format!("{SDK_COMPONENT}/typed.d.ts"),
        "export interface TypedGlobal { id: number; }\n",
    )
    .add_file(
        format!("{SDK_COMPONENT}/valueonly.d.ts"),
        "export const TypedValue = 1;\n",
    )
    .add_file(
        format!("{SDK_COMPONENT}/typeonly.d.ts"),
        "export type { TypedGlobal as TypedAlias } from './typed';\n\
         export type { TypedValue as TypedValueAlias } from './valueonly';\n",
    )
    .add_file(
        format!("{SDK_COMPONENT}/star.d.ts"),
        "export * from './typed';\n",
    );
    let sdk = sdk_for(&io);
    let index = sdk.ambient_index();
    assert!(index.is_complete(), "{:?}", index.discovery());
    assert_eq!(
        index.get("TypedAlias").map(|(path, _)| path),
        Some(Path::new(&format!("{SDK_COMPONENT}/typed.d.ts"))),
        "a type-only alias is indexed and points at the declaration"
    );
    assert_eq!(
        index.get("TypedValueAlias").map(|(path, _)| path),
        Some(Path::new(&format!("{SDK_COMPONENT}/valueonly.d.ts"))),
        "the index is space-agnostic: a value-only target behind `export type` \
         is still indexed, exactly as the catalog refuses to offer it"
    );
    assert_eq!(
        index.get("TypedValue").map(|(path, _)| path),
        Some(Path::new(&format!("{SDK_COMPONENT}/valueonly.d.ts"))),
        "the target's own declaration is indexed directly, so the edge only ever \
         adds the alias"
    );
    assert_eq!(
        index.get("TypedGlobal").map(|(path, _)| path),
        Some(Path::new(&format!("{SDK_COMPONENT}/typed.d.ts"))),
        "`export *` publishes the target's names at the declaration"
    );
}

/// A **diamond** re-export (`a` -> `b` -> `d`, `a` -> `c` -> `d`) resolves the
/// shared declaration once, deterministically, and reports a complete surface.
#[test]
fn a_diamond_reexport_resolves_the_shared_declaration_once() {
    let io = fixture_io();
    let declaration = format!("{SDK_COMPONENT}/dd_decl.d.ts");
    io.add_file(&declaration, "export interface Diamond { }\n")
        .add_file(
            format!("{SDK_COMPONENT}/cc_barrel.d.ts"),
            "export * from './dd_decl';\n",
        )
        .add_file(
            format!("{SDK_COMPONENT}/bb_barrel.d.ts"),
            "export * from './dd_decl';\n",
        )
        .add_file(
            format!("{SDK_COMPONENT}/aa_barrel.d.ts"),
            "export * from './bb_barrel';\nexport * from './cc_barrel';\n",
        );
    let sdk = sdk_for(&io);
    let index = sdk.ambient_index();
    assert!(index.is_complete(), "{:?}", index.discovery());
    assert_eq!(
        index.get("Diamond").map(|(path, _)| path),
        Some(Path::new(&declaration))
    );
    assert_eq!(
        index.declarations_of("Diamond").len(),
        1,
        "the same declaration reached by two routes is recorded once"
    );
    assert_eq!(
        sdk.ambient_index().get("Diamond").map(|(path, _)| path),
        Some(Path::new(&declaration)),
        "the answer is deterministic across builds"
    );
}

/// A **cyclic** barrel (`a` re-exports `b` re-exports `a`) terminates and the
/// cycle is not itself an incompleteness: whatever a third file declares is
/// still reachable.
#[test]
fn a_cyclic_barrel_surface_stays_complete() {
    let io = fixture_io();
    let a = format!("{SDK_COMPONENT}/cycle_a.d.ts");
    io.add_file(
        &a,
        "export * from './cycle_b';\nexport interface FromA { }\n",
    )
    .add_file(
        format!("{SDK_COMPONENT}/cycle_b.d.ts"),
        "export * from './cycle_a';\n",
    );
    let sdk = sdk_for(&io);
    let index = sdk.ambient_index();
    assert!(
        index.is_complete(),
        "a lexical re-export cycle is not a truncation: {:?}",
        index.discovery()
    );
    assert_eq!(
        index.get("FromA").map(|(path, _)| path),
        Some(Path::new(&a))
    );
}

/// Two ambient files that declare the same name **merge**: the first file in
/// sorted path order remains the canonical single-site answer, both
/// declarations are in the group, and the plan publishes both sites while
/// staying complete.
#[test]
fn same_name_declarations_in_two_files_merge_and_publish_both_sites() {
    let io = fixture_io();
    let first = format!("{SDK_COMPONENT}/aa_merged.d.ts");
    let second = format!("{SDK_COMPONENT}/zz_merged.d.ts");
    io.add_file(&first, "interface Merged { a: number; }\n")
        .add_file(&second, "interface Merged { b: number; }\n");
    let sdk = sdk_for(&io);
    let index = sdk.ambient_index();
    assert!(index.is_complete(), "{:?}", index.discovery());
    assert_eq!(
        index.get("Merged").map(|(path, _)| path),
        Some(Path::new(&first)),
        "the first file in sorted path order is canonical"
    );
    assert_eq!(
        index.declarations_of("Merged").len(),
        2,
        "both declarations survive in the merged group"
    );
    let plan = SdkBootstrapPlan::from_names(&sdk, &asked_names(&["Merged"]));
    assert_eq!(
        plan.files(),
        &[PathBuf::from(&first), PathBuf::from(&second)]
    );
    assert!(plan.is_complete(), "merging is not an incompleteness");
    assert!(plan.unmatched().is_empty());
}

/// Nested `namespace` members are indexed as **qualified** names
/// (`ohos.Want`), and a class/interface body publishes its direct members and
/// its same-file `extends` bases' members under the derived type.
#[test]
fn nested_namespace_and_class_members_are_qualified_ambient_names() {
    let io = fixture_io();
    let nested = format!("{SDK_COMPONENT}/nested_members.d.ts");
    io.add_file(
        &nested,
        "declare namespace ohos {\n\
         \x20 interface Want { bundleName: string; }\n\
         }\n\
         interface Base { id: number; }\n\
         interface Leaf extends Base { name: string; }\n",
    );
    let sdk = sdk_for(&io);
    let index = sdk.ambient_index();
    assert!(index.is_complete(), "{:?}", index.discovery());
    for name in [
        "ohos",
        "ohos.Want",
        "ohos.Want.bundleName",
        "Leaf",
        "Leaf.name",
        "Leaf.id",
    ] {
        assert_eq!(
            index.get(name).map(|(path, _)| path),
            Some(Path::new(&nested)),
            "`{name}` is indexed as a qualified ambient name"
        );
    }
    assert!(
        index.get("Want").is_none(),
        "a namespace member is reachable qualified, not as a bare global"
    );
}

/// A re-export chain past the pass budget is a **visible** cut: the surface is
/// explicitly incomplete, so a name it could not reach is unknown rather than
/// absent.
#[test]
fn a_reexport_chain_past_the_pass_budget_reports_incomplete() {
    let io = fixture_io();
    let depth = MAX_AMBIENT_REEXPORT_PASSES + 4;
    for index in 0..depth {
        // The successor's name, zero-padded so the sorted scan order follows
        // the chain and each pass advances exactly one link.
        let text = if index + 1 < depth {
            format!("export {{ Deep }} from './chain{:03}';\n", index + 1)
        } else {
            "export interface Deep { }\n".to_string()
        };
        io.add_file(format!("{SDK_COMPONENT}/chain{index:03}.d.ts"), text);
    }
    let sdk = sdk_for(&io);
    assert!(
        !sdk.ambient_index().is_complete(),
        "a chain past the pass budget must not claim completeness"
    );
    assert!(
        sdk.ambient_index().discovery().reexport_truncated,
        "the re-export budget is the reason: {:?}",
        sdk.ambient_index().discovery()
    );
    let plan = SdkBootstrapPlan::from_names(&sdk, &asked_names(&["Deep"]));
    assert!(
        !plan.is_complete(),
        "the plan carries the incomplete surface rather than proving `Deep` absent"
    );
}

/// An unreadable file a re-export points at makes the surface incomplete and
/// **fabricates nothing**: the re-exported name is unknown, not resolved to
/// some other file.
#[test]
fn an_unreadable_reexport_target_makes_the_surface_incomplete() {
    let io = fixture_io();
    let target = format!("{SDK_COMPONENT}/unreadable_target.d.ts");
    io.add_file(
        format!("{SDK_COMPONENT}/unreadable_barrel.d.ts"),
        "export { Hidden } from './unreadable_target';\n",
    )
    .add_file(&target, "export interface Hidden { }\n");
    io.fail(&target, "unreadable");
    let sdk = sdk_for(&io);
    let index = sdk.ambient_index();
    assert!(
        index.get("Hidden").is_none(),
        "a re-export whose target could not be read declares nothing"
    );
    assert!(!index.is_complete(), "the unreadable candidate is recorded");
    assert!(
        index
            .discovery()
            .unreadable
            .contains(&PathBuf::from(&target))
    );
    let plan = SdkBootstrapPlan::from_names(&sdk, &asked_names(&["Hidden"]));
    assert!(
        plan.unmatched().contains(&"Hidden".to_string()),
        "the unmatched trace names it: {:?}",
        plan.unmatched()
    );
    assert!(
        !plan.is_complete(),
        "but the plan must not report it as positively not ambient"
    );
}

#[test]
fn an_optional_hms_area_proved_absent_does_not_hide_unknown_names() {
    let io = fixture_io();
    io.add_file(
        "/amb/sdk/hms/ets/api/@hms.extra.d.ts",
        "export class Extra {}\n",
    );
    let sdk = sdk_for(&io);
    assert!(
        sdk.ambient_index().is_complete(),
        "{:?}",
        sdk.ambient_index().discovery()
    );
    // A declared but unreadable area is still unknown, even in an optional
    // root. Its parent's listing proves presence, never an empty surface.
    io.add_file(
        "/amb/sdk/hms/ets/component/widget.d.ts",
        "declare class Widget {}\n",
    );
    io.fail("/amb/sdk/hms/ets/component", "permission denied");
    let sdk = sdk_for(&io);
    assert!(!sdk.ambient_index().is_complete());
    assert!(
        sdk.ambient_index()
            .discovery()
            .unlistable
            .contains(&PathBuf::from("/amb/sdk/hms/ets/component"))
    );
}

#[test]
fn escaped_ambient_identifiers_cannot_prove_negative_name_lookups() {
    let io = fixture_io();
    let path = PathBuf::from(SDK_COMPONENT).join("escaped.d.ts");
    io.add_file(
        &path,
        r"export {}; declare \u0067lobal { interface Nav {} }",
    );
    let sdk = sdk_for(&io);
    assert!(!sdk.ambient_index().is_complete());
    assert_eq!(
        sdk.ambient_index().discovery().unmodelled_identifiers,
        [path]
    );
}

#[test]
fn a_core_sdk_without_ambient_areas_remains_incomplete() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_API_DECL, API_DECL_TEXT);
    let sdk = sdk_for(&io);
    assert!(!sdk.ambient_index().is_complete());
    assert!(
        sdk.ambient_index()
            .discovery()
            .unlistable
            .contains(&PathBuf::from(SDK_COMPONENT))
    );
}
