//! Structured SDK API-annotation facts, end to end.
//!
//! # What this file pins
//!
//! The owning module (`analysis::sdk_surface`) parses a declaration's leading
//! JSDoc **once** and projects it twice: [`Doc`] for readers and
//! [`DeclAnnotations`] for applicability. This fixture proves the four
//! acceptance facts of the issue over a hermetic SDK and project:
//!
//! * **stable declaration identity** — the same declaration reached through a
//!   kit barrel's re-export and through the declaring module answers the same
//!   [`DeclIdentity`], a `type` alias keeps an identity of its own, and each
//!   overload of one function group keeps a distinct identity (so one
//!   overload's markers never stand for the group);
//! * **`@atomicservice` as a support fact** — the marker is a positive,
//!   versioned capability of the API; its absence never hides an API and its
//!   presence never narrows one;
//! * **device mapping with a content generation** — the mapping comes from the
//!   SDK's own `api/device-define/*.json`, is unknown when the area is absent
//!   or the device is undeclared, and its generation follows the content;
//! * **`Doc` and the semantic tags are separate projections** — the hover
//!   documentation keeps its concise form and carries no `@syscap`/
//!   `@atomicservice`, while the facts do.
//!
//! # Honesty
//!
//! Every input is a temporary `.d.ts`/`.json` fixture and every read goes
//! through the in-memory provider; nothing here claims a real IDE or device was
//! exercised. The pinned real SDK's own declarations are covered by the
//! optional `real_sdk_e2e` gate, not by this file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::LoadedModule;
use arkts_lsp::analysis::sdk_surface::{
    AnnotationFacts, ApiVersion, AppModel, DeclAnnotations, DeclIdentity, DeviceFacts, SdkSurface,
    Support, SupportQuery, Unknown, Unsupported,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::{DeviceLookup, SdkModel};
use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

const ROOT: &str = "/annotations/project";
const ETS: &str = "/annotations/project/entry/src/main/ets";
const OH_MODULES: &str = "/annotations/project/oh_modules";
const PAGE: &str = "/annotations/project/entry/src/main/ets/Index.ets";

const SDK_ROOT: &str = "/annotations/sdk";
const SDK_PKG: &str = "/annotations/sdk/sdk-pkg.json";
const ANNOTATIONS_DTS: &str = "/annotations/sdk/openharmony/ets/api/@ohos.annotations.d.ts";
const KIT_DTS: &str = "/annotations/sdk/openharmony/ets/kits/@kit.Example.d.ts";
const DEFAULT_DEVICE: &str = "/annotations/sdk/openharmony/ets/api/device-define/default.json";
const TABLET_DEVICE: &str = "/annotations/sdk/openharmony/ets/api/device-define/tablet.json";

const SDK_PKG_TEXT: &str = "{\"meta\":{\"version\":\"1.0.0\"},\"data\":{\"apiVersion\":\"26\",\"platformVersion\":\"26.0.0\"}}";

/// The declarations the tests read: a two-overload function whose blocks
/// repeat per version (with a qualified `@syscap` and a qualified
/// `@atomicservice`), a class whose members carry their own markers (one of
/// them `@systemapi`), and a `type` alias.
const ANNOTATIONS_DTS_TEXT: &str = "\
/**
 * Gets a string value.
 * @since 9
 * @syscap SystemCapability.Example.Core
 * @stagemodelonly
 */
export declare function sample(value: string): string;
/**
 * Gets a number value.
 * @since 10
 * @syscap SystemCapability.Example.Core
 * @syscap SystemCapability.Example.Extra [since 18]
 * @atomicservice [since 11]
 */
export declare function sample(value: number): number;
/**
 * A widget.
 * @since 9
 * @syscap SystemCapability.Example.Core
 * @atomicservice
 */
export declare class Widget {
    /**
     * The width.
     * @since 9
     * @syscap SystemCapability.Example.Core
     */
    width: number;
    /**
     * A system-only action.
     * @since 10
     * @systemapi
     */
    hidden(): void;
    /**
     * Creates a widget.
     * @since 9
     * @syscap SystemCapability.Example.Core
     */
    constructor();
    /**
     * Creates a sized widget.
     * @since 10
     * @systemapi
     */
    constructor(value: number);
}
/**
 * The widget alias.
 * @since 9
 */
export type WidgetAlias = Widget;
/**
 * A base widget: the pinned SDK's `TextAttribute extends CommonMethod<T>`
 * shape, where each declaration keeps its own blocks.
 * @since 9
 * @syscap SystemCapability.Example.Core
 * @atomicservice
 */
export declare class BaseWidget {
    /**
     * The base width.
     * @since 9
     * @syscap SystemCapability.Example.Core
     */
    width: number;
    /**
     * Resizes the base widget.
     * @since 10
     * @systemapi
     */
    resize(): void;
}
/**
 * A derived widget: a member's markers are its own, never the base class's,
 * and an overriding member keeps the derived declaration's block.
 * @since 12
 */
export declare class DerivedWidget extends BaseWidget {
    /**
     * The derived height.
     * @since 12
     */
    height: number;
    /**
     * A derived member with no tags of its own.
     */
    plain(): void;
    bare(): void;
    /**
     * The derived override.
     * @since 14
     */
    resize(): void;
}
";

/// The kit barrel forwards the function, so a project import reaches the very
/// declaration in `@ohos.annotations` (never a copy).
const KIT_DTS_TEXT: &str = "export { sample } from '@ohos.annotations';\n";

const PAGE_TEXT: &str = "import { sample } from '@kit.Example';\nconst total = sample('x');\n";

const DEFAULT_DEVICE_TEXT: &str = "{\n  \"SysCaps\": [\n    \
    \"SystemCapability.Example.Core\",\n    \"SystemCapability.Example.Extra\"\n  ]\n}\n";
const TABLET_DEVICE_TEXT: &str = "{\n  \"SysCaps\": [\n    \
    \"SystemCapability.Example.Core\"\n  ]\n}\n";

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
        config_digest: "sdk-annotations".to_string(),
    })
}

/// The base provider: the project page, the SDK declarations and both device
/// maps.
fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(ANNOTATIONS_DTS, ANNOTATIONS_DTS_TEXT)
        .add_file(KIT_DTS, KIT_DTS_TEXT)
        .add_file(DEFAULT_DEVICE, DEFAULT_DEVICE_TEXT)
        .add_file(TABLET_DEVICE, TABLET_DEVICE_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    io
}

/// One loaded project: the host every query reads through, and its SDK model.
struct Fixture {
    host: AnalysisHost,
    sdk: Arc<SdkModel>,
}

impl Fixture {
    fn open(io: Arc<MemLoaderIo>) -> Fixture {
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        let mut host = AnalysisHost::with_loader_io(project(), Arc::clone(&sdk), io);
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the fixture preload reports no failure: {:?}",
            load.report.failures
        );
        host.open(Document::from_path(
            path_to_uri(Path::new(PAGE)),
            Path::new(PAGE),
            1,
            PAGE_TEXT,
        ));
        Fixture { host, sdk }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// The page's module and the graph over one snapshot.
fn surface_of(snapshot: &AnalysisSnapshot) -> (ModuleGraph<'_>, Arc<LoadedModule>) {
    let graph = ModuleGraph::new(snapshot);
    let module = graph.load(Path::new(PAGE)).expect("the page loads");
    (graph, module)
}

fn level(major: u32) -> ApiVersion {
    ApiVersion {
        major,
        minor: 0,
        patch: 0,
    }
}

#[test]
fn a_reexport_reaches_the_declaring_identity() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_of(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let through_kit = surface
        .resolve_name_in(&page, "sample")
        .expect("`sample` resolves through the kit barrel");
    assert_eq!(
        through_kit.module.path,
        PathBuf::from(ANNOTATIONS_DTS),
        "the kit re-export never becomes a declaration of its own"
    );
    let annotations_module = graph
        .load(Path::new(ANNOTATIONS_DTS))
        .expect("the declaring module loads");
    let direct = surface
        .resolve_name_in(&annotations_module, "sample")
        .expect("`sample` resolves in its declaring module");
    let identity = DeclIdentity::of(&through_kit);
    assert_eq!(identity, DeclIdentity::of(&direct));
    assert_eq!(identity.kind, ItemKind::Function);
    assert_eq!(identity.name.as_deref(), Some("sample"));

    // A `type` alias is a declaration of its own; reading through it resolves
    // to the aliased declaration, which is the documented difference.
    let alias = surface
        .resolve_name_in(&annotations_module, "WidgetAlias")
        .expect("the alias resolves");
    assert_ne!(DeclIdentity::of(&alias), {
        let widget = surface
            .resolve_name_in(&annotations_module, "Widget")
            .expect("the class resolves");
        DeclIdentity::of(&widget)
    });
    assert_eq!(alias.kind, ItemKind::TypeAlias);
}

#[test]
fn each_overload_keeps_its_own_blocks() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_of(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let annotations_module = graph
        .load(Path::new(ANNOTATIONS_DTS))
        .expect("the declaring module loads");
    let decl = surface
        .resolve_name_in(&annotations_module, "sample")
        .expect("`sample` resolves in its declaring module");
    let overloads = surface.overload_annotations(&decl);
    assert_eq!(overloads.len(), 2, "each overload is its own declaration");
    let first = &overloads[0];
    let second = &overloads[1];
    assert_eq!(
        first.identity,
        DeclIdentity::of(&first.declaration),
        "an overload's identity is the canonical identity of its declaration"
    );
    assert_eq!(second.identity, DeclIdentity::of(&second.declaration));
    assert_ne!(
        first.identity, second.identity,
        "the item path separates the two overloads"
    );
    assert_ne!(first.declaration.range, second.declaration.range);
    assert_eq!(first.facts.blocks.len(), 1);
    assert_eq!(first.facts.blocks[0].version, Some(level(9)));
    assert_eq!(
        first
            .facts
            .syscaps()
            .iter()
            .map(|claim| claim.capability.as_str())
            .collect::<Vec<_>>(),
        vec!["SystemCapability.Example.Core"]
    );
    let second_caps: Vec<(String, u32)> = second
        .facts
        .syscaps()
        .iter()
        .map(|claim| (claim.capability.clone(), claim.range.from.major))
        .collect();
    assert_eq!(
        second_caps,
        vec![
            ("SystemCapability.Example.Core".to_string(), 10),
            ("SystemCapability.Example.Extra".to_string(), 18),
        ],
        "the qualified claim keeps its own start; it is not attached to the block's @since"
    );
    assert_eq!(second.facts.blocks[0].version, Some(level(10)));
    assert!(
        second.facts.atomic_service().supports(level(11)),
        "the `@atomicservice [since 11]` support fact is read per block"
    );
    assert!(!first.facts.atomic_service().supports(level(9)));
}

#[test]
fn the_documentation_projection_stays_concise_and_never_decides_availability() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_of(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let decl = surface
        .resolve_name_in(&page, "sample")
        .expect("`sample` resolves");
    let doc = surface
        .decl_docs(&decl)
        .expect("the declaration is documented");
    assert_eq!(
        doc.description,
        vec!["Gets a string value.".to_string()],
        "the description is the reader-facing projection"
    );
    assert_eq!(doc.since, vec!["9".to_string()]);
    let rendered = arkts_lsp::analysis::sdk_surface::render_docs(&[doc]);
    let rendered = rendered.expect("the documentation renders");
    for noise in ["@syscap", "@atomicservice", "@stagemodelonly"] {
        assert!(
            !rendered.contains(noise),
            "the display projection drops packaging tags: {rendered}"
        );
    }
    // The same declaration's structured facts do carry them.
    let facts = surface
        .decl_annotations(&decl)
        .expect("the declaration has annotation facts");
    assert_eq!(facts.syscaps().len(), 1);
    assert!(
        !facts
            .unknown_tags()
            .iter()
            .any(|(_, entry)| entry.name == "syscap")
    );
    assert!(facts.complete);
}

#[test]
fn the_device_mapping_is_raw_sdk_content_with_a_content_generation() {
    let fixture = Fixture::open(fixture_io());
    let mapping = fixture.sdk.device_capabilities();
    assert_eq!(
        mapping.names().collect::<Vec<_>>(),
        vec!["default", "tablet"],
        "the device names are exactly the files the SDK ships"
    );
    assert!(mapping.has_device_area());
    assert!(mapping.is_complete());
    assert!(mapping.generation().starts_with("device-define:"));
    let DeviceLookup::Known(tablet) = mapping.lookup("tablet") else {
        panic!("the SDK declares the tablet device");
    };
    assert_eq!(tablet.name(), "tablet");
    assert!(tablet.syscaps().contains("SystemCapability.Example.Core"));
    assert!(!tablet.syscaps().contains("SystemCapability.Example.Extra"));
    assert_eq!(
        tablet.sources(),
        &[PathBuf::from(TABLET_DEVICE)],
        "each declaring file is recorded as provenance"
    );

    // The same inputs produce the same generation.
    let again = Fixture::open(fixture_io());
    assert_eq!(
        again.sdk.device_capabilities().generation(),
        mapping.generation()
    );

    // A changed capability set is a new generation, and the new fact is read.
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(ANNOTATIONS_DTS, ANNOTATIONS_DTS_TEXT)
        .add_file(KIT_DTS, KIT_DTS_TEXT)
        .add_file(DEFAULT_DEVICE, DEFAULT_DEVICE_TEXT)
        .add_file(
            TABLET_DEVICE,
            "{\n  \"SysCaps\": [\n    \"SystemCapability.Example.Core\",\n    \
             \"SystemCapability.Example.Extra\"\n  ]\n}\n",
        )
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    let changed = Fixture::open(io);
    assert_ne!(
        changed.sdk.device_capabilities().generation(),
        mapping.generation()
    );
    assert!(matches!(
        changed.sdk.device_capabilities().lookup("tablet"),
        DeviceLookup::Known(_)
    ));

    // No device area at all is *unknown*, never "every device has nothing".
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(ANNOTATIONS_DTS, ANNOTATIONS_DTS_TEXT)
        .add_file(KIT_DTS, KIT_DTS_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    let absent = Fixture::open(io);
    let mapping = absent.sdk.device_capabilities();
    assert!(!mapping.has_device_area());
    assert_eq!(mapping.lookup("tablet"), DeviceLookup::NoMapping);
    assert!(
        !matches!(mapping.lookup("tablet"), DeviceLookup::Known(_)),
        "a device nobody declared is not declared by a missing area"
    );
}

#[test]
fn applicability_reads_the_sdk_mapping_and_reports_unknowns() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_of(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let annotations_module = graph
        .load(Path::new(ANNOTATIONS_DTS))
        .expect("the declaring module loads");
    let group_decl = surface
        .resolve_name_in(&annotations_module, "sample")
        .expect("`sample` resolves");
    let group = surface.overload_annotations(&group_decl);
    assert_eq!(group.len(), 2);
    let first = &group[0];
    let second = &group[1];
    let mapping = fixture.sdk.device_capabilities();
    let DeviceLookup::Known(tablet) = mapping.lookup("tablet") else {
        panic!("tablet");
    };
    let tablet_facts = DeviceFacts::Known {
        device: "tablet",
        syscaps: tablet.syscaps(),
    };

    // API 9 and 10: the first and second overloads, both on the tablet.
    assert!(matches!(
        surface.decl_support(
            &first.declaration,
            &SupportQuery {
                api_level: level(9),
                model: Some(AppModel::Stage),
                device: tablet_facts,
            }
        ),
        Some(Support::Supported(_))
    ));
    // Below the declaration's first version the answer is a real "no".
    assert_eq!(
        surface.decl_support(
            &first.declaration,
            &SupportQuery {
                api_level: level(8),
                model: Some(AppModel::Stage),
                device: tablet_facts,
            }
        ),
        Some(Support::Unsupported(Unsupported::NoBlockAtLevel))
    );
    // The second overload's `@syscap …Extra [since 18]` is not satisfied by
    // the tablet's capability set at 18 or at 20.
    for api_level in [level(18), level(20)] {
        assert_eq!(
            surface.decl_support(
                &second.declaration,
                &SupportQuery {
                    api_level,
                    model: Some(AppModel::Stage),
                    device: tablet_facts,
                }
            ),
            Some(Support::Unsupported(Unsupported::SysCapMissing {
                capability: "SystemCapability.Example.Extra".to_string(),
                device: "tablet".to_string(),
            }))
        );
    }
    // On `default`, which declares the extra capability, the same query is a
    // "yes" — and `@atomicservice` is reported as a support fact beside it.
    let DeviceLookup::Known(default) = mapping.lookup("default") else {
        panic!("default");
    };
    match surface.decl_support(
        &second.declaration,
        &SupportQuery {
            api_level: level(18),
            model: Some(AppModel::Stage),
            device: DeviceFacts::Known {
                device: "default",
                syscaps: default.syscaps(),
            },
        },
    ) {
        Some(Support::Supported(evidence)) => assert!(evidence.atomic_service),
        other => panic!("expected support on `default`, got {other:?}"),
    }
    // An undeclared device and a model the marker needs are unknowns, not
    // "unsupported".
    assert_eq!(
        surface.decl_support(
            &first.declaration,
            &SupportQuery {
                api_level: level(9),
                model: None,
                device: DeviceFacts::Undeclared { device: "car" },
            }
        ),
        Some(Support::Unknown(Unknown::ModelUndeclared)),
        "the stage-model marker is decided before the device is consulted"
    );
    assert_eq!(
        surface.decl_support(
            &first.declaration,
            &SupportQuery {
                api_level: level(9),
                model: Some(AppModel::Stage),
                device: DeviceFacts::Undeclared { device: "car" },
            }
        ),
        Some(Support::Unknown(Unknown::DeviceUndeclared {
            device: "car".to_string()
        }))
    );
    // A member's own markers are read from the member declaration, never the
    // class's block: `hidden` is a system API while the class is not.
    let widget = surface
        .resolve_name_in(&annotations_module, "Widget")
        .expect("the class resolves");
    let members = surface.members_of(&widget);
    let hidden = members.member("hidden").expect("the member is declared");
    assert_eq!(
        surface.decl_support(
            &hidden.declaration,
            &SupportQuery {
                api_level: level(10),
                model: Some(AppModel::Stage),
                device: tablet_facts,
            }
        ),
        Some(Support::Unsupported(Unsupported::SystemApiOnly))
    );
    let width = members.member("width").expect("the field is declared");
    assert!(matches!(
        surface.decl_support(
            &width.declaration,
            &SupportQuery {
                api_level: level(9),
                model: Some(AppModel::Stage),
                device: tablet_facts,
            }
        ),
        Some(Support::Supported(_))
    ));
}

#[test]
fn facts_are_shared_between_surfaces_and_freed_with_the_last_consumer() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_of(&snapshot);
    let facts = AnnotationFacts::default();
    let weak = facts.weak();
    let decl = {
        let surface = SdkSurface::with_facts(&snapshot, &graph, Default::default(), facts.clone());
        surface
            .resolve_name_in(&page, "sample")
            .expect("`sample` resolves")
    };
    let surface_a = SdkSurface::with_facts(&snapshot, &graph, Default::default(), facts.clone());
    let surface_b = SdkSurface::with_facts(&snapshot, &graph, Default::default(), facts.clone());
    assert_eq!(facts.consumers(), 3);
    let first = surface_a
        .decl_annotations(&decl)
        .expect("the declaration has facts");
    assert_eq!(
        facts.len(),
        2,
        "one holder retains each overload's facts separately"
    );
    let second = surface_b
        .decl_annotations(&decl)
        .expect("the declaration has facts");
    assert!(
        Arc::ptr_eq(&first, &second),
        "two surfaces sharing one holder read one parse"
    );
    // The cached fact set is raw: no project, device or API-level answer.
    assert!(first.blocks.iter().all(|block| block.version.is_some()));
    drop(first);
    drop(second);
    drop(surface_a);
    drop(surface_b);
    assert!(weak.is_alive());
    drop(facts);
    assert!(
        !weak.is_alive(),
        "the last consumer owns the fact holder; nothing stays behind"
    );
}

#[test]
fn a_constructor_keeps_its_own_identity_and_markers() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_of(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let annotations_module = graph
        .load(Path::new(ANNOTATIONS_DTS))
        .expect("the declaring module loads");
    let widget = surface
        .resolve_name_in(&annotations_module, "Widget")
        .expect("the class resolves");
    let members = surface.members_of(&widget);
    let constructor = members
        .member("constructor")
        .expect("the class declares constructors");
    let identity = DeclIdentity::of(&constructor.declaration);
    assert_eq!(identity.kind, ItemKind::Function);
    assert_eq!(identity.name.as_deref(), Some("constructor"));
    // Both overloads are declarations of their own, with their own blocks.
    let overloads = surface.overload_annotations(&constructor.declaration);
    assert_eq!(overloads.len(), 2);
    for overload in &overloads {
        assert_eq!(
            overload.identity,
            DeclIdentity::of(&overload.declaration),
            "each constructor overload reports the canonical identity of its own declaration"
        );
    }
    assert_ne!(overloads[0].identity, overloads[1].identity);
    assert_eq!(overloads[0].facts.blocks[0].version, Some(level(9)));
    assert_eq!(overloads[1].facts.blocks[0].version, Some(level(10)));
    assert!(
        overloads[1].facts.system_api().supports(level(10)),
        "the second constructor's system-API marker is its own"
    );
    // `decl_annotations` reports the same generation for the constructor the
    // member surface resolved (the first overload), not a stale ordinal.
    let facts = surface
        .decl_annotations(&constructor.declaration)
        .expect("the constructor has facts");
    assert!(Arc::ptr_eq(&facts, &overloads[0].facts));
    let mapping = fixture.sdk.device_capabilities();
    let DeviceLookup::Known(tablet) = mapping.lookup("tablet") else {
        panic!("the fixture declares the tablet device");
    };
    assert_eq!(
        surface.decl_support(
            &overloads[1].declaration,
            &SupportQuery {
                api_level: level(10),
                model: Some(AppModel::Stage),
                device: DeviceFacts::Known {
                    device: "tablet",
                    syscaps: tablet.syscaps(),
                },
            }
        ),
        Some(Support::Unsupported(Unsupported::SystemApiOnly))
    );
}

/// The same declarations with one overload's documentation rewritten: the
/// fact generation follows the input, and an older snapshot keeps its answer.
const EDITED_ANNOTATIONS_DTS_TEXT: &str = "\
/**
 * Gets a string value.
 * @since 20
 * @syscap SystemCapability.Example.New
 */
export declare function sample(value: string): string;
/**
 * Gets a number value.
 * @since 10
 * @syscap SystemCapability.Example.Core
 * @syscap SystemCapability.Example.Extra [since 18]
 * @atomicservice [since 11]
 */
export declare function sample(value: number): number;
";

#[test]
fn an_edited_declaration_is_a_new_generation_through_the_snapshot() {
    let mut fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_of(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let decl = surface
        .resolve_name_in(&page, "sample")
        .expect("`sample` resolves");
    let before = surface
        .decl_annotations(&decl)
        .expect("the declaration has facts");
    assert_eq!(before.blocks[0].version, Some(level(9)));
    assert_eq!(
        before.syscaps()[0].capability,
        "SystemCapability.Example.Core"
    );

    fixture.host.open(Document::from_path(
        path_to_uri(Path::new(ANNOTATIONS_DTS)),
        Path::new(ANNOTATIONS_DTS),
        2,
        EDITED_ANNOTATIONS_DTS_TEXT,
    ));
    let edited = fixture.snapshot();
    let (edited_graph, edited_page) = surface_of(&edited);
    let edited_surface = SdkSurface::new(&edited, &edited_graph);
    let edited_decl = edited_surface
        .resolve_name_in(&edited_page, "sample")
        .expect("`sample` still resolves");
    let after = edited_surface
        .decl_annotations(&edited_decl)
        .expect("the edited declaration has facts");
    assert_eq!(
        after.blocks[0].version,
        Some(level(20)),
        "the fact set follows the edited input instead of the old generation"
    );
    assert_eq!(
        after.syscaps()[0].capability,
        "SystemCapability.Example.New"
    );
    // The snapshot that was taken before the edit keeps its own answer.
    assert_eq!(before.blocks[0].version, Some(level(9)));
}

/// The same declarations with one leading line prepended: every block keeps its
/// exact bytes but moves to a new offset, exactly as an edit above the
/// declaration does.
fn shifted_annotations_text() -> String {
    format!("// a new leading comment shifts every following line\n{ANNOTATIONS_DTS_TEXT}")
}

#[test]
fn an_edited_or_shifted_declaration_never_answers_stale_ranges_through_a_shared_holder() {
    let mut fixture = Fixture::open(fixture_io());
    let facts = AnnotationFacts::default();
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_of(&snapshot);
    let surface = SdkSurface::with_facts(&snapshot, &graph, Default::default(), facts.clone());
    let decl = surface
        .resolve_name_in(&page, "sample")
        .expect("`sample` resolves");
    let before = surface
        .decl_annotations(&decl)
        .expect("the declaration has facts");
    let before_start = usize::from(before.blocks[0].range.start());
    assert_eq!(
        before_start,
        ANNOTATIONS_DTS_TEXT.find("/**").expect("the first block"),
        "the fact points at the block's own offset"
    );

    let shifted = shifted_annotations_text();
    fixture.host.open(Document::from_path(
        path_to_uri(Path::new(ANNOTATIONS_DTS)),
        Path::new(ANNOTATIONS_DTS),
        2,
        &shifted,
    ));
    let edited = fixture.snapshot();
    let (edited_graph, edited_page) = surface_of(&edited);
    let edited_surface =
        SdkSurface::with_facts(&edited, &edited_graph, Default::default(), facts.clone());
    let edited_decl = edited_surface
        .resolve_name_in(&edited_page, "sample")
        .expect("`sample` still resolves");
    let after = edited_surface
        .decl_annotations(&edited_decl)
        .expect("the shifted declaration has facts");
    assert!(
        !Arc::ptr_eq(&before, &after),
        "identical block bytes at a new offset are a new generation"
    );
    assert_eq!(
        usize::from(after.blocks[0].range.start()),
        shifted.find("/**").expect("the shifted first block"),
        "the cached facts must carry the new source range"
    );
    assert_eq!(
        after.blocks[0].version, before.blocks[0].version,
        "only the offset changed, not the fact content"
    );
}

#[test]
fn inheritance_and_overrides_read_the_declaring_members_own_blocks() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_of(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = graph
        .load(Path::new(ANNOTATIONS_DTS))
        .expect("the declaring module loads");
    let base = surface
        .resolve_name_in(&module, "BaseWidget")
        .expect("the base class resolves");
    let derived = surface
        .resolve_name_in(&module, "DerivedWidget")
        .expect("the derived class resolves");
    let derived_members = surface.members_of(&derived);
    let base_start = usize::from(base.range.start());
    let derived_start = usize::from(derived.range.start());
    assert!(base_start < derived_start);

    // The derived member's markers are its own block, never the class's.
    let height = derived_members
        .member("height")
        .expect("the derived class declares `height`");
    let height_facts = surface
        .decl_annotations(&height.declaration)
        .expect("`height` has facts");
    assert_eq!(height_facts.blocks[0].version, Some(level(12)));
    assert!(height_facts.system_api() == arkts_lsp::analysis::sdk_surface::TagSupport::Absent);

    // An inherited member keeps the block of the declaration that declares it.
    let width = derived_members
        .member("width")
        .expect("the derived surface keeps the inherited `width`");
    assert!(
        usize::from(width.declaration.range.start()) < derived_start,
        "the inherited member is the base declaration"
    );
    let width_facts = surface
        .decl_annotations(&width.declaration)
        .expect("the inherited member has facts");
    assert_eq!(width_facts.blocks[0].version, Some(level(9)));
    assert_eq!(
        width_facts.syscaps()[0].capability,
        "SystemCapability.Example.Core"
    );

    // An override reads the derived declaration's block; the base's block is
    // not merged into it.
    let resize = derived_members
        .member("resize")
        .expect("the derived class overrides `resize`");
    assert!(
        usize::from(resize.declaration.range.start()) > derived_start,
        "the override is the derived declaration"
    );
    let resize_facts = surface
        .decl_annotations(&resize.declaration)
        .expect("the override has facts");
    assert_eq!(resize_facts.blocks[0].version, Some(level(14)));
    assert_eq!(
        resize_facts.system_api(),
        arkts_lsp::analysis::sdk_surface::TagSupport::Absent,
        "the base `@systemapi` marker never leaks into the override"
    );

    let query = SupportQuery {
        api_level: level(12),
        model: None,
        device: DeviceFacts::NoMapping,
    };
    // A block that states no version is missing metadata, not a restriction.
    let plain = derived_members
        .member("plain")
        .expect("the derived class declares `plain`");
    let plain_facts = surface
        .decl_annotations(&plain.declaration)
        .expect("`plain` has facts");
    assert_eq!(plain_facts.blocks.len(), 1);
    assert_eq!(plain_facts.blocks[0].version, None);
    assert_eq!(
        plain_facts.support(&query),
        Support::Unknown(Unknown::NoBlockVersion),
        "no readable version is unknown, never explicitly unsupported"
    );
    // A member with no leading block at all is the missing case too.
    let bare = derived_members
        .member("bare")
        .expect("the derived class declares `bare`");
    let bare_facts = surface
        .decl_annotations(&bare.declaration)
        .expect("`bare` has (empty) facts");
    assert!(bare_facts.is_empty());
    assert_eq!(
        bare_facts.support(&query),
        Support::Unknown(Unknown::NoAnnotations)
    );
    assert!(
        surface.decl_support(&bare.declaration, &query).is_none(),
        "the surface guard and the fact-level answer agree"
    );
}

const CORRUPT_DTS: &str = "/annotations/sdk/openharmony/ets/api/@ohos.corrupt.d.ts";

/// A declaration whose leading trivia contains `/**` with no `*/` after it: the
/// scanner cannot tell the line comment apart from an unterminated block, so it
/// records an `UnterminatedBlock` fact. The declaration itself still parses,
/// which makes the malformed fact reachable end to end.
fn corrupt_text(tag: &str) -> String {
    format!("// /** {tag}\nexport declare function corrupt(value: string): string;\n")
}

fn open_corrupt(fixture: &mut Fixture, text: &str, version: i32) {
    fixture.host.open(Document::from_path(
        path_to_uri(Path::new(CORRUPT_DTS)),
        Path::new(CORRUPT_DTS),
        version,
        text,
    ));
}

#[test]
fn a_same_length_corrupt_rewrite_is_a_new_generation_through_a_shared_holder() {
    let mut fixture = Fixture::open(fixture_io());
    // Open the declaration as a document: only graph-known files can be read
    // through `SdkSurface`, and this file is not imported by the fixture page.
    open_corrupt(&mut fixture, &corrupt_text("aaa"), 1);
    let facts = AnnotationFacts::default();
    let read = |fixture: &Fixture| -> Arc<DeclAnnotations> {
        let snapshot = fixture.snapshot();
        let (graph, _page) = surface_of(&snapshot);
        let module = graph
            .load(Path::new(CORRUPT_DTS))
            .expect("the corrupt module loads");
        let surface = SdkSurface::with_facts(&snapshot, &graph, Default::default(), facts.clone());
        let decl = surface
            .resolve_name_in(&module, "corrupt")
            .expect("the declaration resolves");
        surface
            .decl_annotations(&decl)
            .expect("the declaration has facts")
    };

    let first = read(&fixture);
    assert!(!first.complete);
    assert_eq!(first.malformed.len(), 1);
    assert_eq!(first.malformed[0].text, "/** aaa");

    // Same length, same declaration offset, same item path and identity: only
    // the malformed text differs, so only the digest can tell them apart.
    let rewritten = corrupt_text("bbb");
    assert_eq!(corrupt_text("aaa").len(), rewritten.len());
    open_corrupt(&mut fixture, &rewritten, 2);
    let second = read(&fixture);
    assert_eq!(second.malformed.len(), 1);
    assert_eq!(second.malformed[0].text, "/** bbb");
    assert!(
        !Arc::ptr_eq(&first, &second),
        "a changed corrupt text is a new fact set, not a stale cache hit"
    );
}
