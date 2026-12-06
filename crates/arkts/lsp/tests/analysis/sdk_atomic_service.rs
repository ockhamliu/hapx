//! Atomic-service API eligibility over a hermetic SDK and project.
//!
//! # What this file pins
//!
//! * the **missing rule**: a complete SDK declaration at or above the vendor's
//!   rule epoch with no `@atomicservice` entry is `NotSupported`, while a
//!   project/third-party declaration is not constrained at all;
//! * the **version rule**: the marker's own interval is the atomic-service
//!   start, not the declaration's raw `@since`; a start after the asked level is
//!   `SupportedSince`, and the compile and minimum-compatible levels are
//!   answered separately;
//! * **no inheritance**: a tagged namespace/class does not lend its tag to a
//!   member or to a derived class, and a member's own tag does not exempt its
//!   container;
//! * **overloads/reexports**: each overload is evaluated from its own block and
//!   an alias/reexport reads the declaring declaration's facts;
//! * **unknown/incomplete**: malformed facts, unknown project facts and levels
//!   below the rule epoch stay `Unknown`, never a definite "not supported";
//! * **A/B isolation**: the same facts answer an atomic-service project and a
//!   normal application differently in one process, in any call order.
//!
//! # Honesty
//!
//! Every input is a temporary `.d.ts`/`.ts` fixture read through
//! [`MemLoaderIo`]; nothing here claims a real IDE or device was exercised. The
//! real toolchain evidence is recorded in
//! `docs/arkts-lsp-design.md` §11.9 and was gathered by loading the pinned
//! DevEco declarations with the vendor checker, not by a GUI session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::LoadedModule;
use arkts_lsp::analysis::sdk_surface::{
    ATOMIC_SERVICE_RULE_EPOCH, AnnotationFacts, ApiVersion, AtomicServiceBundle,
    AtomicServiceEligibility, AtomicServiceProject, AtomicServiceRefusal, AtomicServiceRuntime,
    AtomicServiceSubject, AtomicServiceUnknown, DeclIdentity, SdkSurface,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{MemLoaderIo, path_key};
use arkts_lsp::config_lang::schema::overlay::{ConfigFacts, FactValue};
use arkts_lsp::config_lang::schema::overlay_facts::{BUILD_PROFILE_CONTEXT, project_config_facts};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::text::TextRange;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

const ROOT: &str = "/atomic/project";
const ETS: &str = "/atomic/project/entry/src/main/ets";
const OH_MODULES: &str = "/atomic/project/oh_modules";
const PAGE: &str = "/atomic/project/entry/src/main/ets/Index.ets";
const LOCAL_DTS: &str = "/atomic/project/entry/src/main/ets/local.d.ts";
const BUILD_PROFILE: &str = "/atomic/project/build-profile.json5";

const SDK_ROOT: &str = "/atomic/sdk";
const SDK_PKG: &str = "/atomic/sdk/sdk-pkg.json";
const ATOMIC_DTS: &str = "/atomic/sdk/openharmony/ets/api/@ohos.atomic.d.ts";
const ALIAS_DTS: &str = "/atomic/sdk/openharmony/ets/api/@ohos.atomicAlias.d.ets";
const KIT_DTS: &str = "/atomic/sdk/openharmony/ets/kits/@kit.Atomic.d.ts";

const SDK_PKG_TEXT: &str = "{\"meta\":{\"version\":\"1.0.0\"},\"data\":{\"apiVersion\":\"26\",\"platformVersion\":\"26.0.0\"}}";

/// The declarations the tests read. The blocks mirror the real SDK shapes: the
/// marker is repeated in later blocks, a marker can start later than the block's
/// `@since`, and members/containers carry their own blocks.
const ATOMIC_DTS_TEXT: &str = "\
/**
 * @since 9
 */
export declare function untagged(): void;

/**
 * @since 10
 * @atomicservice [since 11]
 */
export declare function taggedLater(): void;

/**
 * @since 9
 * @atomicservice
 */
export declare function taggedEarly(): void;

/**
 * @since 9
 * @atomicservice [since 9 - 10]
 */
export declare function closedRange(): void;

/**
 * @since 9
 */
/**
 * @since 10
 * @atomicservice
 */
export declare function multiBlock(): void;

export declare function bare(): void;

/**
 * @since 10
 * @atomicservice [since abc]
 */
export declare function malformed(): void;

/**
 * @since 8
 * @atomicservice
 */
export declare namespace TaggedNs {
    function untaggedMember(): void;
    /**
     * @since 9
     * @atomicservice
     */
    function taggedMember(): void;
}

declare namespace PlainNs {
    /**
     * @since 9
     * @atomicservice
     */
    function taggedMember(): void;
}

/**
 * @since 9
 * @atomicservice
 */
export declare class TaggedClass {
    untaggedField: number;
    /**
     * @since 9
     * @atomicservice
     */
    taggedField: number;
}

/**
 * @since 9
 * @atomicservice
 */
export declare class Base {
    /**
     * @since 9
     * @atomicservice
     */
    taggedInherited(): void;
}

/**
 * @since 9
 */
export declare class Derived extends Base {}

/**
 * @since 9
 * @atomicservice
 */
export declare class Constructed {
    /**
     * @since 9
     * @atomicservice
     */
    constructor(x: number);
    /**
     * @since 9
     */
    constructor(x: string);
}

/**
 * @since 9
 */
export type PlainAlias = TaggedClass;

/**
 * @since 9
 * @atomicservice
 */
export type TaggedAlias = TaggedClass;

/**
 * @since 9
 */
export declare function overloaded(x: number): number;

/**
 * @since 9
 * @atomicservice
 */
export declare function overloaded(x: string): string;
";

/// A declaration module that forwards names instead of declaring them: the
/// surface must read the declaring declaration's facts, never the alias name's
/// absent block.
const ALIAS_DTS_TEXT: &str =
    "export { taggedLater as renamed, untagged as renamedUntagged } from '@ohos.atomic';\n";

const KIT_DTS_TEXT: &str = "export {\n  untagged,\n  taggedLater,\n  taggedEarly,\n  closedRange,\n  bare,\n  malformed,\n  TaggedNs,\n  PlainNs,\n  TaggedClass,\n  Base,\n  Derived,\n  overloaded,\n} from '@ohos.atomic';\n";

/// A project declaration outside the SDK roots: the vendor checker never reads
/// it, so its missing marker must not disable it.
const LOCAL_DTS_TEXT: &str = "export declare function localUntagged(): void;\n";

const BUILD_PROFILE_TEXT: &str = "{\n  app: {\n    products: [\n      {\n        name: 'default',\n        runtimeOS: 'HarmonyOS',\n        compileSdkVersion: '5.0.0(12)',\n        compatibleSdkVersion: '5.0.0(10)',\n        bundleType: 'atomicService',\n      },\n    ],\n  },\n}\n";

const PAGE_TEXT: &str = "\
import {
    untagged,
    taggedLater,
    taggedEarly,
    closedRange,
    bare,
    malformed,
    TaggedNs,
    PlainNs,
    TaggedClass,
    Base,
    Derived,
    Constructed,
    PlainAlias,
    TaggedAlias,
    multiBlock,
    overloaded,
} from '@kit.Atomic';
import { renamed, renamedUntagged, renamed as aliasProbe } from '@ohos.atomicAlias';
import { localUntagged } from './local';
const use = [untagged, taggedLater, taggedEarly, closedRange, multiBlock, bare, malformed, TaggedNs, PlainNs, TaggedClass, Base, Derived, Constructed, PlainAlias, TaggedAlias, overloaded, renamed, renamedUntagged, localUntagged, aliasProbe];
";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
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
        effective: Default::default(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "sdk-atomic-service".to_string(),
    })
}

fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(BUILD_PROFILE, BUILD_PROFILE_TEXT)
        .add_file(LOCAL_DTS, LOCAL_DTS_TEXT)
        .add_file(ATOMIC_DTS, ATOMIC_DTS_TEXT)
        .add_file(ALIAS_DTS, ALIAS_DTS_TEXT)
        .add_file(KIT_DTS, KIT_DTS_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    io
}

struct Fixture {
    host: AnalysisHost,
}

impl Fixture {
    fn open(io: Arc<MemLoaderIo>) -> Fixture {
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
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
        Fixture { host }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

fn level(major: u32) -> ApiVersion {
    ApiVersion {
        major,
        minor: 0,
        patch: 0,
    }
}

fn atomic_project(compile: u32, compatible: Option<u32>) -> AtomicServiceProject {
    AtomicServiceProject {
        bundle: AtomicServiceBundle::AtomicService,
        runtime_os: AtomicServiceRuntime::HarmonyOs,
        compile_level: Some(level(compile)),
        compatible_level: compatible.map(level),
    }
}

fn application_project() -> AtomicServiceProject {
    AtomicServiceProject {
        bundle: AtomicServiceBundle::Application,
        runtime_os: AtomicServiceRuntime::HarmonyOs,
        compile_level: Some(level(12)),
        compatible_level: None,
    }
}

/// The page module and a surface over one snapshot. The caller keeps the
/// snapshot alive, so the graph and surface borrow it here.
fn surface_context(snapshot: &AnalysisSnapshot) -> (ModuleGraph<'_>, Arc<LoadedModule>) {
    let graph = ModuleGraph::new(snapshot);
    let page = graph.load(Path::new(PAGE)).expect("the page loads");
    (graph, page)
}

fn declaring_module<'a>(graph: &ModuleGraph<'a>, path: &str) -> Arc<LoadedModule> {
    graph
        .load(Path::new(path))
        .expect("the declaration module loads")
}

#[test]
fn the_marker_interval_is_the_atomic_start_not_the_raw_since() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_context(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = declaring_module(&graph, ATOMIC_DTS);

    let tagged_later = surface
        .resolve_name_in(&module, "taggedLater")
        .expect("taggedLater resolves");
    let project = atomic_project(12, Some(10));
    let assessment = surface.decl_atomic_service_eligibility(&tagged_later, &project);
    assert_eq!(
        assessment.compile,
        AtomicServiceEligibility::Supported { since: level(11) },
        "the marker starts at 11 even though the API's own @since is 10"
    );
    assert_eq!(
        assessment.compatible,
        Some(AtomicServiceEligibility::SupportedSince { since: level(11) }),
        "a device at the minimum compatible level 10 is below the atomic start"
    );

    let tagged_early = surface
        .resolve_name_in(&module, "taggedEarly")
        .expect("taggedEarly resolves");
    assert_eq!(
        surface.decl_atomic_service_eligibility(&tagged_early, &atomic_project(10, None)),
        arkts_lsp::analysis::sdk_surface::AtomicServiceAssessment {
            compile: AtomicServiceEligibility::Supported { since: level(9) },
            compatible: None,
        },
        "a marker can start before the vendor's rule epoch; the declaration is the evidence"
    );

    let closed = surface
        .resolve_name_in(&module, "closedRange")
        .expect("closedRange resolves");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&closed, &atomic_project(9, None))
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) }
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&closed, &atomic_project(12, None))
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::OutsideMarkerRange),
        "a closed support interval does not silently stay open"
    );

    let multi_block = surface
        .resolve_name_in(&module, "multiBlock")
        .expect("multiBlock resolves");
    let multi_facts = surface
        .decl_annotations(&multi_block)
        .expect("the declaration's facts load");
    assert_eq!(multi_facts.blocks.len(), 2, "both leading blocks are kept");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&multi_block, &atomic_project(9, None))
            .compile,
        AtomicServiceEligibility::SupportedSince { since: level(10) },
        "the marker block's own version is the support start, not the first block's"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&multi_block, &atomic_project(10, None))
            .compile,
        AtomicServiceEligibility::Supported { since: level(10) }
    );

    // The page itself confirms the module graph resolved the declarations; it
    // is not used as a declaration in these assertions.
    assert_eq!(
        surface
            .resolve_name_in(&page, "taggedLater")
            .expect("resolves through the kit barrel")
            .module
            .path,
        PathBuf::from(ATOMIC_DTS)
    );
}

#[test]
fn a_complete_sdk_declaration_without_the_marker_is_not_supported() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_context(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = declaring_module(&graph, ATOMIC_DTS);

    let untagged = surface
        .resolve_name_in(&module, "untagged")
        .expect("untagged resolves");
    let assessment =
        surface.decl_atomic_service_eligibility(&untagged, &atomic_project(12, Some(10)));
    assert_eq!(
        assessment.compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent)
    );
    assert_eq!(
        assessment.compatible,
        Some(AtomicServiceEligibility::Unknown(
            AtomicServiceUnknown::RuleEpochNotReached {
                since: ATOMIC_SERVICE_RULE_EPOCH,
            }
        )),
        "below the rule epoch, missing evidence is not a definite refusal"
    );

    let bare = surface
        .resolve_name_in(&module, "bare")
        .expect("bare resolves");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&bare, &atomic_project(12, None))
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent),
        "a declaration with no leading block is untagged, not a broken fact set"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&bare, &atomic_project(10, None))
            .compile,
        AtomicServiceEligibility::Unknown(AtomicServiceUnknown::RuleEpochNotReached {
            since: ATOMIC_SERVICE_RULE_EPOCH,
        }),
        "the toolchain does not apply the rule below API 11"
    );
}

#[test]
fn normal_applications_and_non_sdk_declarations_are_not_restricted() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_context(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = declaring_module(&graph, ATOMIC_DTS);
    let untagged = surface
        .resolve_name_in(&module, "untagged")
        .expect("untagged resolves");
    let tagged = surface
        .resolve_name_in(&module, "taggedLater")
        .expect("taggedLater resolves");
    let app = application_project();
    for declaration in [&untagged, &tagged] {
        assert_eq!(
            surface
                .decl_atomic_service_eligibility(declaration, &app)
                .compile,
            AtomicServiceEligibility::NotApplicable,
            "a normal application may use tagged and untagged SDK APIs"
        );
    }

    let local = surface
        .resolve_name_in(&page, "localUntagged")
        .expect("the project declaration resolves");
    assert_eq!(local.module.path, PathBuf::from(LOCAL_DTS));
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&local, &atomic_project(12, None))
            .compile,
        AtomicServiceEligibility::NotApplicable,
        "a project/third-party declaration is outside the SDK subset rule"
    );
}

#[test]
fn containers_members_and_derived_declarations_keep_their_own_markers() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_context(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = declaring_module(&graph, ATOMIC_DTS);
    let project = atomic_project(12, None);

    let tagged_ns = surface
        .resolve_name_in(&module, "TaggedNs")
        .expect("TaggedNs resolves");
    let tagged_ns_members = surface.members_of(&tagged_ns);
    let untagged_member = tagged_ns_members.member("untaggedMember").expect("member");
    let tagged_member = tagged_ns_members.member("taggedMember").expect("member");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&untagged_member.declaration, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent),
        "a tagged namespace does not exempt its untagged members"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&tagged_member.declaration, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) }
    );

    let plain_ns = surface
        .resolve_name_in(&module, "PlainNs")
        .expect("PlainNs resolves");
    let plain_members = surface.members_of(&plain_ns);
    let plain_tagged = plain_members.member("taggedMember").expect("member");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&plain_ns, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent),
        "an untagged container is not exempted by a tagged member"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&plain_tagged.declaration, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) }
    );

    let tagged_class = surface
        .resolve_name_in(&module, "TaggedClass")
        .expect("TaggedClass resolves");
    let class_members = surface.members_of(&tagged_class);
    let untagged_field = class_members.member("untaggedField").expect("field");
    let tagged_field = class_members.member("taggedField").expect("field");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&untagged_field.declaration, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent)
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&tagged_field.declaration, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) }
    );

    let constructed = surface
        .resolve_name_in(&module, "Constructed")
        .expect("Constructed resolves");
    let constructed_members = surface.members_of(&constructed);
    let constructor = constructed_members
        .member("constructor")
        .expect("the constructor member is declared");
    let constructors = surface.overload_annotations(&constructor.declaration);
    assert_eq!(
        constructors.len(),
        2,
        "each constructor is its own declaration"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&constructors[0].declaration, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) }
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&constructors[1].declaration, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent),
        "a tagged constructor does not exempt its untagged overload"
    );

    let derived = surface
        .resolve_name_in(&module, "Derived")
        .expect("Derived resolves");
    let derived_members = surface.members_of(&derived);
    let inherited = derived_members
        .member("taggedInherited")
        .expect("the base member is inherited");
    assert_eq!(
        inherited.declaration.module.path,
        PathBuf::from(ATOMIC_DTS),
        "the inherited member is still declared in the base"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&derived, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent),
        "a tagged base class does not make the derived class eligible"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&inherited.declaration, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) },
        "the inherited member is read from its own base declaration"
    );
}

#[test]
fn each_overload_and_reexport_reads_its_declaring_facts() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, page) = surface_context(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = declaring_module(&graph, ATOMIC_DTS);
    let project = atomic_project(12, None);

    let overload = surface
        .resolve_name_in(&module, "overloaded")
        .expect("overloaded resolves");
    let overloads = surface.overload_annotations(&overload);
    assert_eq!(overloads.len(), 2, "each overload is its own declaration");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&overloads[0].declaration, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent)
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&overloads[1].declaration, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) }
    );

    let plain_alias = surface
        .resolve_name_in(&module, "PlainAlias")
        .expect("PlainAlias resolves");
    let tagged_alias = surface
        .resolve_name_in(&module, "TaggedAlias")
        .expect("TaggedAlias resolves");
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&plain_alias, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent),
        "a type alias is its own declaration; the aliased class's tag does not cover it"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&tagged_alias, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(9) }
    );

    // `aliasProbe` is `renamed` from a forwarding declaration module, and
    // `renamed` itself reaches the page through the kit barrel: both routes
    // must land on the declaring declaration, not on a copy.
    let renamed = surface
        .resolve_name_in(&page, "aliasProbe")
        .expect("the forwarding reexport resolves");
    let untagged = surface
        .resolve_name_in(&page, "renamedUntagged")
        .expect("the kit reexport resolves");
    assert_eq!(renamed.module.path, PathBuf::from(ATOMIC_DTS));
    assert_eq!(
        DeclIdentity::of(&renamed),
        DeclIdentity::of(
            &surface
                .resolve_name_in(&module, "taggedLater")
                .expect("the declaring name resolves")
        ),
        "an alias/reexport keeps the declaring declaration's identity"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&renamed, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(11) },
        "the alias name contributes no block of its own"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&untagged, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent)
    );
}

#[test]
fn unknown_and_incomplete_project_or_declaration_facts_stay_unknown() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_context(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = declaring_module(&graph, ATOMIC_DTS);

    let malformed = surface
        .resolve_name_in(&module, "malformed")
        .expect("malformed resolves");
    let malformed_facts = surface
        .decl_annotations(&malformed)
        .expect("the declaration's facts load");
    assert!(
        !malformed_facts.complete,
        "the broken qualifier is reported"
    );
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&malformed, &atomic_project(12, None))
            .compile,
        AtomicServiceEligibility::Unknown(AtomicServiceUnknown::FactsIncomplete)
    );

    let untagged = surface
        .resolve_name_in(&module, "untagged")
        .expect("untagged resolves");
    let unknown_bundle = AtomicServiceProject {
        bundle: AtomicServiceBundle::Unknown("bundleType was not published"),
        ..atomic_project(12, None)
    };
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&untagged, &unknown_bundle)
            .compile,
        AtomicServiceEligibility::Unknown(AtomicServiceUnknown::BundleTypeUnknown(
            "bundleType was not published"
        ))
    );
    let unknown_runtime = AtomicServiceProject {
        runtime_os: AtomicServiceRuntime::Unknown("runtimeOS was not published"),
        ..atomic_project(12, None)
    };
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&untagged, &unknown_runtime)
            .compile,
        AtomicServiceEligibility::Unknown(AtomicServiceUnknown::RuntimeOsUnknown(
            "runtimeOS was not published"
        ))
    );
    let unknown_compile = AtomicServiceProject {
        compile_level: None,
        ..atomic_project(12, None)
    };
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&untagged, &unknown_compile)
            .compile,
        AtomicServiceEligibility::Unknown(AtomicServiceUnknown::CompileSdkUnknown)
    );

    // OpenHarmony is a known runtime value; the pinned gate has no runtimeOS
    // branch, so it is answered by the same declaration evidence.
    let open_harmony = AtomicServiceProject {
        runtime_os: AtomicServiceRuntime::OpenHarmony,
        ..atomic_project(12, None)
    };
    assert_eq!(
        surface
            .decl_atomic_service_eligibility(&once_tagged(&surface, &module), &open_harmony)
            .compile,
        AtomicServiceEligibility::Supported { since: level(11) }
    );
}

fn once_tagged(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
) -> arkts_lsp::analysis::sdk_surface::SurfaceDecl {
    surface
        .resolve_name_in(module, "taggedLater")
        .expect("taggedLater resolves")
}

#[test]
fn the_same_facts_answer_an_atomic_project_and_an_application_in_any_order() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let (graph, _page) = surface_context(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = declaring_module(&graph, ATOMIC_DTS);
    let declaration = surface
        .resolve_name_in(&module, "taggedLater")
        .expect("taggedLater resolves");

    let atomic = atomic_project(12, Some(10));
    let application = application_project();
    let first = surface.decl_atomic_service_eligibility(&declaration, &atomic);
    let second = surface.decl_atomic_service_eligibility(&declaration, &application);
    let third = surface.decl_atomic_service_eligibility(&declaration, &atomic);
    assert_eq!(
        first, third,
        "the second project cannot move the first project's answer"
    );
    assert_ne!(
        first.compile, second.compile,
        "the same declaration is eligible for the atomic project and not applicable for the app"
    );
    assert_eq!(
        second.compile,
        AtomicServiceEligibility::NotApplicable,
        "a normal app is not restricted by the atomic subset"
    );
    // The app answer is the same if it is asked first.
    assert_eq!(
        surface.decl_atomic_service_eligibility(&declaration, &application),
        second
    );

    // The facts are immutable and shared, so two projects can read them
    // concurrently; the answer depends only on the project argument.
    let facts = surface
        .decl_annotations(&declaration)
        .expect("the declaration's facts load");
    std::thread::scope(|scope| {
        let atomic_reader = scope.spawn(|| {
            facts.atomic_service_eligibility(AtomicServiceSubject::SdkDeclaration, &atomic)
        });
        let app_reader = scope.spawn(|| {
            facts.atomic_service_eligibility(AtomicServiceSubject::SdkDeclaration, &application)
        });
        assert_eq!(
            atomic_reader.join().expect("the atomic reader joins"),
            first
        );
        assert_eq!(
            app_reader.join().expect("the application reader joins"),
            second
        );
    });
}

#[test]
fn the_project_projection_normalizes_bundle_runtime_and_levels() {
    let mut facts = ConfigFacts::new();
    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["atomicService"],
        FactValue::Text("true".to_string()),
    );
    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["runtimeOS"],
        FactValue::Text("HarmonyOS".to_string()),
    );
    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["compileSdkVersion"],
        FactValue::Text("5.0.0(12)".to_string()),
    );
    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["compatibleSdkVersion"],
        FactValue::Text("5.0.0(10)".to_string()),
    );
    let projected = AtomicServiceProject::from_config_facts(&facts);
    assert_eq!(projected.bundle, AtomicServiceBundle::AtomicService);
    assert_eq!(projected.runtime_os, AtomicServiceRuntime::HarmonyOs);
    assert_eq!(projected.compile_level, Some(level(12)));
    assert_eq!(projected.compatible_level, Some(level(10)));

    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["atomicService"],
        FactValue::Text("false".to_string()),
    );
    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["runtimeOS"],
        FactValue::Text("OpenHarmony".to_string()),
    );
    assert_eq!(
        AtomicServiceProject::from_config_facts(&facts).bundle,
        AtomicServiceBundle::Application
    );
    assert_eq!(
        AtomicServiceProject::from_config_facts(&facts).runtime_os,
        AtomicServiceRuntime::OpenHarmony
    );

    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["atomicService"],
        FactValue::Unknown("the target product is absent"),
    );
    assert_eq!(
        AtomicServiceProject::from_config_facts(&facts).bundle,
        AtomicServiceBundle::Unknown("the target product is absent")
    );

    let empty = AtomicServiceProject::from_config_facts(&ConfigFacts::new());
    assert!(matches!(
        empty.bundle,
        AtomicServiceBundle::Unknown("the project publishes no build profile")
    ));
    assert!(matches!(
        empty.runtime_os,
        AtomicServiceRuntime::Unknown("the project states no runtimeOS")
    ));
    assert_eq!(empty.compile_level, None);
    assert_eq!(empty.compatible_level, None);
}

#[test]
fn an_edited_declaration_generation_is_not_reused() {
    let facts = AnnotationFacts::default();
    let identity = DeclIdentity {
        module: path_key(Path::new(ATOMIC_DTS)),
        path: vec![7],
        kind: ItemKind::Function,
        name: Some("edited".to_string()),
    };
    let tagged =
        "/**\n * @atomicservice\n * @since 11\n */\nexport declare function edited(): void;\n";
    let untagged = "/**\n * @since 11\n */\nexport declare function edited(): void;\n";
    let range = |text: &str| {
        let start = text.find("export").expect("the declaration keyword");
        TextRange::new(
            u32::try_from(start)
                .expect("the fixture fits in u32")
                .into(),
            u32::try_from(text.len())
                .expect("the fixture fits in u32")
                .into(),
        )
    };
    let first = facts.declarations(&identity, tagged, range(tagged));
    let second = facts.declarations(&identity, untagged, range(untagged));
    assert!(
        !Arc::ptr_eq(&first, &second),
        "an edited leading block is a new generation"
    );
    let project = atomic_project(12, None);
    assert_eq!(
        first
            .atomic_service_eligibility(AtomicServiceSubject::SdkDeclaration, &project)
            .compile,
        AtomicServiceEligibility::Supported { since: level(11) }
    );
    assert_eq!(
        second
            .atomic_service_eligibility(AtomicServiceSubject::SdkDeclaration, &project)
            .compile,
        AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent),
        "the old generation's marker cannot answer for the edited declaration"
    );
}

#[test]
fn the_projection_reads_the_published_json5_facts() {
    let fixture = Fixture::open(fixture_io());
    let snapshot = fixture.snapshot();
    let facts = project_config_facts(&snapshot);
    let projected = AtomicServiceProject::from_config_facts(&facts);
    assert_eq!(projected.bundle, AtomicServiceBundle::AtomicService);
    assert_eq!(projected.runtime_os, AtomicServiceRuntime::HarmonyOs);
    assert_eq!(projected.compile_level, Some(level(12)));
    assert_eq!(projected.compatible_level, Some(level(10)));

    let surface = {
        let (graph, _page) = surface_context(&snapshot);
        let surface = SdkSurface::new(&snapshot, &graph);
        let module = declaring_module(&graph, ATOMIC_DTS);
        let declaration = surface
            .resolve_name_in(&module, "taggedLater")
            .expect("taggedLater resolves");
        surface.decl_atomic_service_eligibility(&declaration, &projected)
    };
    assert_eq!(
        surface.compile,
        AtomicServiceEligibility::Supported { since: level(11) }
    );
    assert_eq!(
        surface.compatible,
        Some(AtomicServiceEligibility::SupportedSince { since: level(11) }),
        "the projected compatible level is below the marker's start"
    );
}

#[test]
fn the_rule_epoch_is_the_pinned_vendor_value() {
    assert_eq!(ATOMIC_SERVICE_RULE_EPOCH, level(11));
    // The subject type is part of the public contract / consume.
    assert_ne!(
        AtomicServiceSubject::SdkDeclaration,
        AtomicServiceSubject::NonSdkDeclaration
    );
}
