//! One HarmonyOS SDK, **two sibling declaration trees**.
//!
//! A real platform directory (`…/sdk/default`) declares its API surface twice:
//! OpenHarmony's `openharmony/ets` and the HMS tree `hms/ets`. The model used to
//! pick a single "winning declaration subroot" through `first_subroot`, so
//! `hms/ets/kits/@kit.UIDesignKit.d.ts` was never indexed and
//! `import { ScrollEffectType } from '@kit.UIDesignKit'` was reported as
//! `cannot resolve module '@kit.UIDesignKit' [4001]` — not one missing Kit, but
//! a whole missing declaration area.
//!
//! What this file pins, in the four directions the issue asks for:
//!
//! * **success** — a dual-root fixture resolves packages unique to each side
//!   (`@kit.*` from both `kits/` areas, `@ohos.*` from OpenHarmony's `api/`,
//!   `@hms.*` from HMS's), the HMS barrel resolves to the HMS file, and the
//!   `@hms.*` re-export chain reaches the declaration through the module graph
//!   and over the public surface (`sdk_multi_root_resolves_packages_of_both_trees`,
//!   `the_hms_kit_barrel_reaches_its_hms_declaration`);
//! * **boundary** — the historical single-root shapes (direct `ets`, an
//!   `openharmony`-only tree, the SDK-root-with-platform-child shape, and the
//!   direct subroot) keep indexing exactly what they indexed before, a
//!   same-named package in both trees selects deterministically whichever order
//!   the directory listing came back in, and the two spellings of one platform
//!   directory (`…/sdk` and `…/sdk/default`) model the same SDK
//!   (`single_root_shapes_are_unchanged`, `a_same_named_package_selects_the_same_way_in_any_listing_order`);
//! * **failure** — an HMS root whose listing fails is *unknown* surface: the
//!   model still answers every OpenHarmony package, reports the unreadable root
//!   instead of fabricating its packages, and the ambient surface is honestly
//!   incomplete (`an_unreadable_hms_root_is_reported_and_fabricates_nothing`);
//! * **cleanup/reload** — reloading with the HMS tree removed withdraws its
//!   packages, its ambient files and its identity contribution
//!   (`reloading_without_the_hms_tree_withdraws_it`).
//!
//! Everything here is hermetic: a [`MemLoaderIo`] tree under virtual paths, no
//! real SDK and no filesystem, so the default `cargo test` never depends on an
//! installation. The real-SDK half of the acceptance lives behind
//! `HAPX_DEVECO_ROOT` in `real_sdk_e2e.rs` and `sdk_read_budget.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::catalog::{
    ImportCatalog, find_export, sdk_package_is_importable,
};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::{is_sdk_owned_document, workspace_report_once};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::imports::{ImportResolution, resolve_import_probed_in};
use arkts_lsp::resolution::sdk::{SdkArea, SdkModel};
use arkts_lsp::text::{LanguageKind, TextRange, path_to_uri};

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/multi/project";
const ETS: &str = "/multi/project/entry/src/main/ets";
const PAGE: &str = "/multi/project/entry/src/main/ets/Index.ets";
const OH_MODULES: &str = "/multi/project/oh_modules";

/// The SDK root that holds the platform directory: the `--sdk-root …/sdk`
/// shape.
const SDK_ROOT: &str = "/multi/sdk";
/// The platform directory itself: the `--sdk-root …/sdk/default` shape.
const PLATFORM: &str = "/multi/sdk/default";
const SDK_PKG: &str = "/multi/sdk/default/sdk-pkg.json";
const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"26\",\"platformVersion\":\"26.0.0\"}}\n";

/// OpenHarmony's declaration tree.
const OH_ROOT: &str = "/multi/sdk/default/openharmony/ets";
/// HMS's declaration tree: the sibling the single-root model dropped.
const HMS_ROOT: &str = "/multi/sdk/default/hms/ets";

/// An OpenHarmony `@ohos.*` module declaration.
const OHOS_DECL: &str = "/multi/sdk/default/openharmony/ets/api/@ohos.ability.d.ts";
const OHOS_DECL_TEXT: &str =
    "export declare const ability: AbilityInfo;\nexport interface AbilityInfo { name: string; }\n";
/// An OpenHarmony Kit barrel that forwards the `@ohos.*` declaration.
const OHOS_KIT: &str = "/multi/sdk/default/openharmony/ets/kits/@kit.AbilityKit.d.ts";
const OHOS_KIT_TEXT: &str = "export { ability } from '@ohos.ability';\n";
/// A component declaration: an ambient area, so it is indexed as a package name
/// but is not an importable module.
const OHOS_COMPONENT: &str = "/multi/sdk/default/openharmony/ets/component/text.d.ts";
const OHOS_COMPONENT_TEXT: &str = "declare const Text: TextInterface;\ndeclare interface TextInterface { (content?: string): void; }\n";

/// An HMS module declaration: unique to the HMS tree.
const HMS_DECL: &str = "/multi/sdk/default/hms/ets/api/@hms.hds.hdsBaseComponent.d.ets";
const HMS_DECL_TEXT: &str =
    "export declare enum ScrollEffectType {\n  COMMON_BLUR = 0,\n  GRADIENT_BLUR = 1,\n}\n";
/// The HMS Kit barrel that forwards the HMS declaration — the barrel the
/// issue's `@kit.UIDesignKit` import names.
const HMS_KIT: &str = "/multi/sdk/default/hms/ets/kits/@kit.UIDesignKit.d.ts";
const HMS_KIT_TEXT: &str = "export { ScrollEffectType } from '@hms.hds.hdsBaseComponent';\n";
/// An HMS ambient component: proves the ambient areas of the second tree are
/// scanned too.
const HMS_COMPONENT: &str = "/multi/sdk/default/hms/ets/component/hds.d.ts";
const HMS_COMPONENT_TEXT: &str = "declare const HdsNavigation: HdsNavigationInterface;\ndeclare interface HdsNavigationInterface { (): void; }\n";
/// An HMS-only ambient declaration under `api/global/`: an ambient area, so it
/// never enters the package table. It lets the identity's coverage of the root
/// set be tested without the HMS tree contributing a fresh package name.
const HMS_GLOBAL: &str = "/multi/sdk/default/hms/ets/api/global/hmsGlobal.d.ts";
const HMS_GLOBAL_TEXT: &str = "declare const hmsGlobal: number;\n";

/// A package name declared by **both** trees: the precedence fixture. The two
/// declarations export differently-named symbols, so the resolved file says
/// which tree won.
const SHARED_NAME: &str = "@kit.SharedKit";
const OHOS_SHARED: &str = "/multi/sdk/default/openharmony/ets/kits/@kit.SharedKit.d.ts";
const OHOS_SHARED_TEXT: &str = "export declare const fromOpenHarmony: number;\n";
const HMS_SHARED: &str = "/multi/sdk/default/hms/ets/kits/@kit.SharedKit.d.ts";
const HMS_SHARED_TEXT: &str = "export declare const fromHms: number;\n";

/// The page that names the HMS barrel, with a use site for `ScrollEffectType`.
const PAGE_TEXT: &str = "import { ScrollEffectType } from '@kit.UIDesignKit';\nconst effect = ScrollEffectType.COMMON_BLUR;\n";

/// One `oh_modules`-free project with a single ArkTS module.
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
            compile: Some("26.0.0(26)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "sdk-multi-root".to_string(),
    })
}

/// The dual-root SDK tree: OpenHarmony's `@ohos.*`/`@kit.AbilityKit`, HMS's
/// `@hms.*`/`@kit.UIDesignKit`, one component per tree, and one Kit name both
/// trees declare.
fn dual_root_io() -> MemLoaderIo {
    let io = MemLoaderIo::new();
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(OHOS_DECL, OHOS_DECL_TEXT)
        .add_file(OHOS_KIT, OHOS_KIT_TEXT)
        .add_file(OHOS_COMPONENT, OHOS_COMPONENT_TEXT)
        .add_file(HMS_DECL, HMS_DECL_TEXT)
        .add_file(HMS_KIT, HMS_KIT_TEXT)
        .add_file(HMS_COMPONENT, HMS_COMPONENT_TEXT)
        .add_file(OHOS_SHARED, OHOS_SHARED_TEXT)
        .add_file(HMS_SHARED, HMS_SHARED_TEXT);
    io
}

fn sdk_of(io: &MemLoaderIo, root: &str) -> SdkModel {
    SdkModel::load(io, PathBuf::from(root))
}

/// The `@ohos.`/`@hms.`/`@kit.` package names the model indexes, sorted.
fn package_names(model: &SdkModel) -> Vec<String> {
    model.packages().into_iter().map(str::to_string).collect()
}

/// Resolve `specifier` from the project page against `model`, through the
/// production ladder and a fresh view.
fn resolve(model: &SdkModel, io: &MemLoaderIo, specifier: &str) -> ImportResolution {
    let project = project();
    let packages = arkts_lsp::resolution::packages::PackageIndex::default();
    resolve_import_probed_in(
        &arkts_lsp::base_db::SeamView::new(io),
        &project,
        model,
        &packages,
        specifier,
        Path::new(PAGE),
        TextRange::new(0.into(), (specifier.len() as u32).into()),
    )
    .resolution
    .expect("resolution answers rather than erroring")
}

// ------------------------------------------------------- 1. the success path

/// Both trees are indexed, merged into one package table, and are classified by
/// the same vocabulary: an HMS Kit answers [`SdkArea::Kits`] exactly like an
/// OpenHarmony one.
#[test]
fn sdk_multi_root_resolves_packages_of_both_trees() {
    let io = dual_root_io();
    let model = sdk_of(&io, SDK_ROOT);

    assert_eq!(
        model.declaration_roots(),
        vec![Path::new(OH_ROOT), Path::new(HMS_ROOT)],
        "the platform base declares two roots, OpenHarmony first"
    );
    assert_eq!(
        model.declaration_subroot(),
        Some(Path::new(OH_ROOT)),
        "the primary root keeps the historical single-root contract"
    );
    assert!(
        model.incomplete_roots().is_empty(),
        "both roots were read, so nothing is unknown"
    );
    assert_eq!(
        package_names(&model),
        vec![
            "@hms.hds.hdsBaseComponent",
            "@kit.AbilityKit",
            "@kit.SharedKit",
            "@kit.UIDesignKit",
            "@ohos.ability",
            "hds",
            "text",
        ],
        "packages unique to each tree are merged into one index"
    );
    assert_eq!(
        model.resolve_package("@hms.hds.hdsBaseComponent"),
        Some(&PathBuf::from(HMS_DECL)),
        "the HMS declaration is indexed from the HMS tree"
    );
    assert_eq!(
        model.resolve_package("@ohos.ability"),
        Some(&PathBuf::from(OHOS_DECL)),
        "the OpenHarmony declaration still resolves"
    );
    assert_eq!(model.area_of(Path::new(HMS_KIT)), SdkArea::Kits);
    assert_eq!(model.area_of(Path::new(OHOS_KIT)), SdkArea::Kits);
    assert_eq!(model.area_of(Path::new(HMS_DECL)), SdkArea::Api);
    assert_eq!(model.area_of(Path::new(HMS_COMPONENT)), SdkArea::Component);
    assert!(
        sdk_package_is_importable(&model, Path::new(HMS_KIT)),
        "an HMS Kit is an importable module, not an ambient global"
    );
    assert!(
        !sdk_package_is_importable(&model, Path::new(HMS_COMPONENT)),
        "an HMS component declaration stays ambient"
    );

    // Both spellings of one platform directory model the same SDK.
    let platform = sdk_of(&io, PLATFORM);
    assert_eq!(
        package_names(&platform),
        package_names(&model),
        "`…/sdk` and `…/sdk/default` index the same platform"
    );
    assert_eq!(
        platform.identity().split(':').next_back(),
        model.identity().split(':').next_back(),
        "the two spellings of one platform give the same package digest"
    );
    assert_eq!(
        platform.compile_sdk_level(),
        Some(26),
        "the API level is still read from the platform metadata"
    );

    // Ownership covers both trees without a second rule.
    for path in [OHOS_DECL, OHOS_KIT, HMS_DECL, HMS_KIT, HMS_COMPONENT] {
        assert!(
            model.owns_declaration_file(Path::new(path)),
            "{path} is an SDK-owned declaration"
        );
    }
    assert!(
        !model.owns_declaration_file(Path::new(PAGE)),
        "a project file is not owned by either tree"
    );

    // Both trees' ambient areas are recorded, and the bootstrap sees them.
    let ambient = model.ambient_files();
    for path in [OHOS_COMPONENT, HMS_COMPONENT] {
        assert!(
            ambient.contains(&PathBuf::from(path)),
            "{path} is on the ambient surface"
        );
    }
    assert!(
        model.ambient_index().get("HdsNavigation").is_some(),
        "an ambient global of the HMS tree is indexed"
    );
    assert!(
        model.ambient_index().get("Text").is_some(),
        "an ambient global of the OpenHarmony tree is still indexed"
    );
}

/// The issue's own reproduction, hermetic: the barrel resolves to the HMS file,
/// the `@hms.*` re-export chain reaches the declaration through the module
/// graph, and the whole chain is on the catalog's public surface.
#[test]
fn the_hms_kit_barrel_reaches_its_hms_declaration() {
    let io = Arc::new(dual_root_io());
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));

    match resolve(&sdk, &io, "@kit.UIDesignKit") {
        ImportResolution::Found(targets) => assert_eq!(
            targets,
            vec![arkts_lsp::resolution::target::ModuleTarget::File(
                PathBuf::from(HMS_KIT)
            )],
            "`@kit.UIDesignKit` resolves to the HMS barrel"
        ),
        other => panic!("the HMS barrel must resolve, got {other:?}"),
    }
    // `@hms.*` is a real specifier, not a relative path inside the SDK.
    match resolve(&sdk, &io, "@hms.hds.hdsBaseComponent") {
        ImportResolution::Found(targets) => assert_eq!(
            targets,
            vec![arkts_lsp::resolution::target::ModuleTarget::File(
                PathBuf::from(HMS_DECL)
            )],
        ),
        other => panic!("the HMS declaration must resolve, got {other:?}"),
    }

    let mut host = AnalysisHost::with_loader_io(project(), sdk, io.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the preload reports no failure: {:?}",
        load.report
    );
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph
        .load(Path::new(HMS_KIT))
        .expect("the preload published the HMS barrel");
    let declaration = graph
        .load(Path::new(HMS_DECL))
        .expect("the barrel's own `@hms.*` import published the declaration");
    assert_eq!(declaration.path, PathBuf::from(HMS_DECL));

    let catalog = ImportCatalog::build(&snapshot, &graph);
    let exported = find_export(&graph, &barrel, "ScrollEffectType")
        .expect("the HMS barrel publishes `ScrollEffectType`");
    assert_eq!(
        exported.declaration.path,
        PathBuf::from(HMS_DECL),
        "the public symbol reaches the declaration in `@hms.hds.hdsBaseComponent.d.ets`"
    );
    assert!(
        catalog
            .modules()
            .iter()
            .any(|module| module.target == Path::new(HMS_KIT)),
        "the HMS barrel is a catalog module"
    );
}

// ----------------------------------------------------- 2. the boundary paths

/// The historical single-root shapes answer exactly what they answered before
/// this change: one root, the same packages, the same primary subroot.
#[test]
fn single_root_shapes_are_unchanged() {
    // (a) the direct `ets` shape: `<root>/ets`.
    let direct = MemLoaderIo::new();
    direct.add_file(
        "/single/ets/api/@ohos.direct.d.ts",
        "export declare const direct: number;\n",
    );
    direct.add_file("/single/ets/kits/@kit.DirectKit.d.ts", "");
    let model = sdk_of(&direct, "/single");
    assert_eq!(
        model.declaration_roots(),
        vec![Path::new("/single/ets")],
        "a direct `ets` tree is the only root"
    );
    assert_eq!(model.declaration_subroot(), Some(Path::new("/single/ets")));
    assert_eq!(
        package_names(&model),
        vec!["@kit.DirectKit", "@ohos.direct"]
    );

    // (b) an `openharmony`-only tree below the root.
    let openharmony = MemLoaderIo::new();
    openharmony.add_file(
        "/only/openharmony/ets/api/@ohos.only.d.ts",
        "export declare const only: number;\n",
    );
    let model = sdk_of(&openharmony, "/only");
    assert_eq!(
        model.declaration_roots(),
        vec![Path::new("/only/openharmony/ets")],
        "no HMS sibling means exactly one root"
    );
    assert_eq!(package_names(&model), vec!["@ohos.only"]);

    // (c) the SDK root that holds a platform child: the searched shape.
    let io = dual_root_io();
    let model = sdk_of(&io, SDK_ROOT);
    assert_eq!(model.declaration_subroot(), Some(Path::new(OH_ROOT)));

    // (d) the legacy bare-platform shape: `<root>/openharmony` holding the
    // declaration areas directly, with no `ets` level.
    let legacy = MemLoaderIo::new();
    legacy.add_file(
        "/legacy/openharmony/api/@ohos.legacy.d.ts",
        "export declare const legacy: number;\n",
    );
    legacy.add_file(
        "/legacy/hms/ets/api/@hms.legacy.d.ts",
        "export declare const hmsLegacy: number;\n",
    );
    let model = sdk_of(&legacy, "/legacy");
    assert_eq!(
        model.declaration_roots(),
        vec![
            Path::new("/legacy/openharmony"),
            Path::new("/legacy/hms/ets")
        ],
        "the legacy platform directory is the primary root, its HMS sibling still joins"
    );
    assert_eq!(
        package_names(&model),
        vec!["@hms.legacy", "@ohos.legacy"],
        "both trees of the legacy shape are modelled"
    );

    // (e) a directory declaring nothing stays unavailable, not half-available.
    let empty = MemLoaderIo::new();
    empty.add_dir("/nothing/default");
    let model = sdk_of(&empty, "/nothing");
    assert!(!model.is_available());
    assert!(model.root_is_dir());
    assert!(model.declaration_roots().is_empty());
    assert!(model.incomplete_roots().is_empty());
}

/// A package name both trees declare selects by the fixed tree order —
/// OpenHarmony before HMS — and the answer does not depend on the order the
/// directory listing came back in.
#[test]
fn a_same_named_package_selects_the_same_way_in_any_listing_order() {
    let io = dual_root_io();
    let model = sdk_of(&io, SDK_ROOT);
    assert_eq!(
        model.resolve_package(SHARED_NAME),
        Some(&PathBuf::from(OHOS_SHARED)),
        "the first root in the fixed tree order owns the shared name"
    );
    assert_eq!(model.area_of(Path::new(OHOS_SHARED)), SdkArea::Kits);
    assert_eq!(
        model.area_of(Path::new(HMS_SHARED)),
        SdkArea::Kits,
        "the shadowed file is still classified against its own root"
    );

    // The `kits/` child order of each root is what a directory enumeration can
    // vary; the *root* order is a constant. `@kit.SharedKit` must therefore
    // keep answering the OpenHarmony file however the entries came back — and
    // the fixture's `add_file` order is the enumeration order a memory store
    // hands back, so two trees built in opposite orders must agree.
    let reversed = MemLoaderIo::new();
    reversed
        .add_file(HMS_COMPONENT, HMS_COMPONENT_TEXT)
        .add_file(HMS_SHARED, HMS_SHARED_TEXT)
        .add_file(HMS_KIT, HMS_KIT_TEXT)
        .add_file(HMS_DECL, HMS_DECL_TEXT)
        .add_file(OHOS_COMPONENT, OHOS_COMPONENT_TEXT)
        .add_file(OHOS_SHARED, OHOS_SHARED_TEXT)
        .add_file(OHOS_KIT, OHOS_KIT_TEXT)
        .add_file(OHOS_DECL, OHOS_DECL_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    let reversed = sdk_of(&reversed, SDK_ROOT);
    assert_eq!(
        package_names(&reversed),
        package_names(&model),
        "the package set is independent of insertion order"
    );
    assert_eq!(
        reversed.resolve_package(SHARED_NAME),
        Some(&PathBuf::from(OHOS_SHARED)),
        "and so is the precedence answer"
    );
    assert_eq!(reversed.identity(), model.identity());
}

/// The identity covers the declaration-root set, not only the package table
/// Here the HMS root contributes **only** a
/// same-named package that loses precedence plus an HMS-only ambient
/// declaration, so the dual-root model and the OpenHarmony-only model have
/// byte-identical package tables and the same winning target — yet the model
/// surface, ownership and ambient completeness differ, and the identity must
/// say so.
#[test]
fn the_identity_changes_when_a_shadowed_root_is_added() {
    let dual_io = MemLoaderIo::new();
    dual_io
        .add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(OHOS_SHARED, OHOS_SHARED_TEXT)
        .add_file(HMS_SHARED, HMS_SHARED_TEXT)
        .add_file(HMS_GLOBAL, HMS_GLOBAL_TEXT);
    let dual = sdk_of(&dual_io, SDK_ROOT);

    // The same OpenHarmony tree with the HMS tree entirely absent: the state a
    // reload after an HMS uninstall produces.
    let single_io = MemLoaderIo::new();
    single_io
        .add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(OHOS_SHARED, OHOS_SHARED_TEXT);
    let single = sdk_of(&single_io, SDK_ROOT);

    assert_eq!(
        package_names(&dual),
        package_names(&single),
        "the HMS root declares only a shadowed name, so the package table is equal"
    );
    assert_eq!(
        dual.resolve_package(SHARED_NAME),
        Some(&PathBuf::from(OHOS_SHARED)),
        "the winning target is the OpenHarmony file in both models"
    );
    assert_eq!(
        single.resolve_package(SHARED_NAME),
        dual.resolve_package(SHARED_NAME)
    );
    assert_ne!(
        dual.declaration_roots(),
        single.declaration_roots(),
        "the declaration-root set differs even though the package table does not"
    );
    assert!(
        dual.ambient_files()
            .iter()
            .any(|path| path.ends_with("hmsGlobal.d.ts")),
        "the HMS-only ambient declaration is on the dual model's surface: {:?}",
        dual.ambient_files()
    );
    assert!(
        !single
            .ambient_files()
            .iter()
            .any(|path| path.ends_with("hmsGlobal.d.ts")),
        "and it is absent from the single-root model"
    );
    assert_ne!(
        dual.identity(),
        single.identity(),
        "adding the shadowed HMS root must change the identity"
    );
}

// ------------------------------------------------------ 3. the failure paths

/// An HMS root the provider cannot list is *unknown* surface: the readable tree
/// still answers, the unreadable one is reported, its packages are never
/// fabricated, and the ambient surface is honestly incomplete.
#[test]
fn an_unreadable_hms_root_is_reported_and_fabricates_nothing() {
    let io = dual_root_io();
    io.fail(HMS_ROOT, "injected unreadable HMS tree");
    let model = sdk_of(&io, SDK_ROOT);

    assert_eq!(
        model.declaration_roots(),
        vec![Path::new(OH_ROOT), Path::new(HMS_ROOT)],
        "the unreadable root is still recorded: it exists"
    );
    assert_eq!(
        model.incomplete_roots(),
        vec![Path::new(HMS_ROOT)],
        "and it is reported as unknown surface"
    );
    assert_eq!(
        package_names(&model),
        vec!["@kit.AbilityKit", "@kit.SharedKit", "@ohos.ability", "text"],
        "every OpenHarmony package is still indexed, and no HMS package is invented"
    );
    assert_eq!(
        model.resolve_package(SHARED_NAME),
        Some(&PathBuf::from(OHOS_SHARED)),
        "the readable tree still owns the shared name"
    );
    assert_eq!(model.resolve_package("@kit.UIDesignKit"), None);
    assert!(
        !model.ambient_index().is_complete(),
        "an unreadable declaration area must make the ambient surface incomplete"
    );
    assert!(
        model.ambient_index().get("Text").is_some(),
        "…while the readable tree's ambient globals still resolve"
    );
    assert!(
        model.is_available(),
        "one readable tree keeps the SDK available"
    );

    let host = {
        let mut host =
            AnalysisHost::with_loader_io(project(), Arc::new(model), Arc::new(dual_root_io()));
        host.preload_project();
        host
    };
    assert!(
        !host.snapshot().sdk_ambient_complete(),
        "the incompleteness reaches the snapshot's ambient claim"
    );
}

/// Completeness enters the identity: the same declared packages from a model
/// whose HMS sibling is readable and one whose HMS sibling exists but cannot be
/// listed must not share an identity — the second model's surface is *unknown*,
/// not equal.
#[test]
fn the_identity_distinguishes_a_readable_root_from_an_unreadable_one() {
    let readable_io = MemLoaderIo::new();
    readable_io
        .add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(OHOS_SHARED, OHOS_SHARED_TEXT)
        .add_file(HMS_GLOBAL, HMS_GLOBAL_TEXT);
    let readable = sdk_of(&readable_io, SDK_ROOT);

    let unreadable_io = MemLoaderIo::new();
    unreadable_io
        .add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(OHOS_SHARED, OHOS_SHARED_TEXT)
        .add_file(HMS_GLOBAL, HMS_GLOBAL_TEXT);
    unreadable_io.fail(HMS_ROOT, "injected unreadable HMS tree");
    let unreadable = sdk_of(&unreadable_io, SDK_ROOT);

    assert_eq!(
        unreadable.declaration_roots(),
        readable.declaration_roots(),
        "the same two roots exist in both models"
    );
    assert_eq!(
        package_names(&unreadable),
        package_names(&readable),
        "the readable root declares the same packages either way"
    );
    assert!(
        readable.incomplete_roots().is_empty(),
        "the readable model is complete"
    );
    assert_eq!(
        unreadable.incomplete_roots(),
        vec![Path::new(HMS_ROOT)],
        "the unreadable model reports the unknown root"
    );
    assert_ne!(
        unreadable.identity(),
        readable.identity(),
        "a readable root becoming unreadable must change the identity"
    );
}

/// A barrel whose `@hms.*` dependency is absent is an unresolved re-export, not
/// a fabricated declaration: the barrel resolves (it exists) and the missing
/// dependency reports `NotFound`.
#[test]
fn a_missing_hms_dependency_is_unresolved_and_never_fabricated() {
    let io = MemLoaderIo::new();
    io.add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(OHOS_DECL, OHOS_DECL_TEXT)
        .add_file(HMS_KIT, HMS_KIT_TEXT);
    let model = sdk_of(&io, SDK_ROOT);

    assert_eq!(
        model.resolve_package("@kit.UIDesignKit"),
        Some(&PathBuf::from(HMS_KIT)),
        "the barrel itself is indexed"
    );
    assert_eq!(
        model.resolve_package("@hms.hds.hdsBaseComponent"),
        None,
        "the dependency the tree does not declare is not invented"
    );
    match resolve(&model, &io, "@hms.hds.hdsBaseComponent") {
        ImportResolution::NotFound(candidates) => assert!(
            candidates.is_empty(),
            "an undeclared SDK package offers no candidate path: {candidates:?}"
        ),
        other => panic!("a missing HMS dependency must not resolve, got {other:?}"),
    }
}

// -------------------------------------------------- 4. cleanup and reloading

/// Removing the HMS tree and reloading withdraws every trace of it: its
/// packages, its ambient files, its area classification and its share of the
/// identity.
#[test]
fn reloading_without_the_hms_tree_withdraws_it() {
    let io = Arc::new(dual_root_io());
    let dual = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(dual.resolve_package("@kit.UIDesignKit").is_some());
    assert_eq!(dual.declaration_roots().len(), 2);

    let mut host = AnalysisHost::with_loader_io(project(), dual.clone(), io.clone());
    host.preload_project();
    assert!(
        host.snapshot().inputs().file(Path::new(HMS_KIT)).is_some(),
        "the dual-root preload publishes the HMS barrel"
    );

    // The HMS tree disappears from the input store — the whole tree, as an
    // uninstall leaves it: the same root now models a single-root SDK.
    assert!(io.remove(HMS_COMPONENT));
    assert!(io.remove(HMS_KIT));
    assert!(io.remove(HMS_DECL));
    assert!(io.remove(HMS_ROOT));
    let single = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert_eq!(
        single.declaration_roots(),
        vec![Path::new(OH_ROOT)],
        "the removed tree is no longer a declaration root"
    );
    assert_eq!(single.resolve_package("@kit.UIDesignKit"), None);
    assert_eq!(single.declaration_subroot(), Some(Path::new(OH_ROOT)));
    assert!(
        single
            .ambient_files()
            .iter()
            .all(|path| !path.starts_with(HMS_ROOT)),
        "no ambient file of the removed tree lingers: {:?}",
        single.ambient_files()
    );
    assert!(
        single.ambient_index().get("HdsNavigation").is_none(),
        "an ambient name only the removed tree declared is gone"
    );
    assert_eq!(single.area_of(Path::new(HMS_KIT)), SdkArea::Other);
    assert!(!single.owns_declaration_file(Path::new(HMS_KIT)));
    assert_ne!(
        single.identity(),
        dual.identity(),
        "the identity follows the merged package set"
    );
    assert_eq!(
        single.resolve_package(SHARED_NAME),
        Some(&PathBuf::from(OHOS_SHARED)),
        "the surviving tree keeps the shared name"
    );

    host.reload_project(project(), single.clone())
        .expect("the reload publishes");
    let snapshot = host.snapshot();
    assert_eq!(snapshot.sdk.identity(), single.identity());
    assert!(
        !snapshot.sdk.owns_declaration_file(Path::new(HMS_KIT)),
        "the reloaded snapshot's ownership follows the new model"
    );
    assert!(
        resolve(&snapshot.sdk, &io, "@kit.UIDesignKit") == ImportResolution::NotFound(Vec::new()),
        "the removed barrel no longer resolves"
    );
}

/// No SDK declaration of either tree is ever a diagnostic target, whatever the
/// tree it came from.
#[test]
fn neither_tree_publishes_a_diagnostic() {
    let io = Arc::new(dual_root_io());
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io.clone());
    host.preload_project();

    for path in [OHOS_DECL, OHOS_KIT, HMS_DECL, HMS_KIT, HMS_COMPONENT] {
        assert!(
            is_sdk_owned_document(&host.snapshot(), &path_to_uri(Path::new(path))),
            "{path} must be treated as SDK-owned"
        );
    }
    let report = workspace_report_once(&host.snapshot(), &[], &[]);
    let published: Vec<String> = report
        .reports
        .iter()
        .filter_map(|item| match item {
            lsp_types::WorkspaceDocumentDiagnosticReport::Full(full) => {
                (!full.full_document_diagnostic_report.items.is_empty())
                    .then(|| full.uri.path().as_str().to_string())
            }
            _ => None,
        })
        .collect();
    assert!(
        published.iter().all(|uri| uri.starts_with(ROOT)),
        "no diagnostic is published for an SDK declaration: {published:?}"
    );
}
