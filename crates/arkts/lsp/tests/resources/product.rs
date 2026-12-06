//! Products, targets and the source sets they activate, through the real load
//! path.
//!
//! Everything drives `AnalysisHost` over a hermetic [`MemLoaderIo`], so the
//! project's `build-profile.json5`, the module manifests, the directory
//! listings and the resource files are published by the same loader production
//! uses. Nothing reads a real filesystem, an SDK or the network.
//!
//! What is asserted, one test per acceptance path:
//!
//! * roles — a source set the served product activates gets the module-manifest
//!   and element-resource roles; a source set bound to another product, the
//!   test-only `ohosTest` set and (for a product other than `default`) an
//!   unbound target claim neither;
//! * resources — a source set overlays `src/main` for the same identity, an
//!   unbound target is visible to the `default` product, and another product's
//!   resource is neither offered nor resolved;
//! * test-only — the `ohosTest` source set is the regression this file exists
//!   for: its declarations are not candidates for application code and a
//!   reference to one is a genuine `resource-missing`, not a silent false
//!   negative;
//! * protocol — completion, hover and definition read the same frozen index the
//!   visibility query does;
//! * switch — reordering the products in `build-profile.json5` and reloading
//!   republishes the whole set atomically: the old snapshot keeps its answer,
//!   the new one has the new product's resources and the old product's are
//!   gone (candidates and diagnostics included);
//! * degradation — a project whose build-profile was never published serves
//!   `src/main` only and says so, the index is `partial`, and a missing
//!   resource is **not** diagnosed over it;
//! * IO — every answer above is zero-read, because the plan is a pure function
//!   of the published inputs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::ConfigRole;
use arkts_lsp::features::resource;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProductModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::resources::{
    ResourceCompleteness, ResourceDependencies, ResourceId, ResourceKind, ResourceLimits,
    ResourceVisibility,
};
use arkts_lsp::text::{Document, LanguageKind};

const ROOT: &str = "/prod";
const ENTRY: &str = "/prod/entry";
const URI_A: &str = "file:///prod/entry/src/main/ets/pages/A.ets";
const URI_B: &str = "file:///prod/entry/src/main/ets/pages/B.ets";
const ETS_A: &str = "/prod/entry/src/main/ets/pages/A.ets";
const ETS_B: &str = "/prod/entry/src/main/ets/pages/B.ets";
const PROFILE: &str = "/prod/build-profile.json5";

const MAIN_MANIFEST: &str = "/prod/entry/src/main/module.json5";
const MAIN_ELEMENT: &str = "/prod/entry/src/main/resources/base/element/string.json";
const DEFAULT_MANIFEST: &str = "/prod/entry/src/default/module.json5";
const DEFAULT_ELEMENT: &str = "/prod/entry/src/default/resources/base/element/string.json";
const TABLET_MANIFEST: &str = "/prod/entry/src/tablet/module.json5";
const TABLET_ELEMENT: &str = "/prod/entry/src/tablet/resources/base/element/string.json";
const PHONE_MANIFEST: &str = "/prod/entry/src/phone/module.json5";
const PHONE_ELEMENT: &str = "/prod/entry/src/phone/resources/base/element/string.json";
const OHOS_TEST_MANIFEST: &str = "/prod/entry/src/ohosTest/module.json5";
const OHOS_TEST_ELEMENT: &str = "/prod/entry/src/ohosTest/resources/base/element/string.json";

/// The project's `build-profile.json5`: two products and one module whose
/// targets bind `default` and `tablet` to their own product, leave `phone`
/// unbound (so only `default` builds it) and leave `ohosTest` to be named
/// explicitly (no product build includes it). The **first** declared product is
/// the one a build with no explicit selection uses.
const BUILD_PROFILE: &str = r#"{
  "modules": [{
    "name": "entry",
    "srcPath": "./entry",
    "targets": [
      { "name": "default", "applyToProducts": ["default"] },
      { "name": "phone" },
      { "name": "tablet", "applyToProducts": ["tablet"] },
      { "name": "ohosTest" }
    ]
  }],
  "products": [ { "name": "default" }, { "name": "tablet" } ]
}
"#;

/// The same project with the products declared the other way round, so the
/// served product is `tablet`. The targets keep their bindings.
const BUILD_PROFILE_TABLET_FIRST: &str = r#"{
  "modules": [{
    "name": "entry",
    "srcPath": "./entry",
    "targets": [
      { "name": "default", "applyToProducts": ["default"] },
      { "name": "phone" },
      { "name": "tablet", "applyToProducts": ["tablet"] },
      { "name": "ohosTest" }
    ]
  }],
  "products": [ { "name": "tablet" }, { "name": "default" } ]
}
"#;

const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"srcEntry\": \"./ets/Index.ets\"\n}\n";

fn string_id(name: &str) -> ResourceId {
    ResourceId::new(ResourceKind::String, name)
}

fn string_element(entries: &[(&str, &str)]) -> String {
    let array = entries
        .iter()
        .map(|(name, value)| format!("{{ \"name\": \"{name}\", \"value\": \"{value}\" }}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{ \"string\": [{array}] }}\n")
}

fn module() -> ModuleModel {
    ModuleModel {
        name: "entry".to_string(),
        root: PathBuf::from(ENTRY),
        source_root: PathBuf::from(ENTRY).join("src/main/ets"),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    }
}

/// The fixture project. `products` is in the **model's** order, which the
/// project walk sorts by name; the plan reads the declaration order from the
/// published manifest instead, so the two are deliberately not the same fact.
fn project(config_digest: &str) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: "file:///prod".to_string(),
        modules: vec![module()],
        products: vec![
            ProductModel {
                name: "default".to_string(),
                modules: vec!["entry".to_string()],
            },
            ProductModel {
                name: "tablet".to_string(),
                modules: vec!["entry".to_string()],
            },
        ],
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: config_digest.to_string(),
    })
}

/// The fixture inputs: every source set on disk, so visibility is decided by
/// the plan and never by which directory happens to exist.
fn io() -> Arc<MemLoaderIo> {
    io_with_profile(BUILD_PROFILE)
}

/// The same fixture with another `build-profile.json5`, so the served product
/// (the first declared one) can be moved without touching the source sets.
fn io_with_profile(profile: &str) -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_file(PROFILE, profile)
        .add_file(MAIN_MANIFEST, MODULE_MANIFEST)
        .add_file(DEFAULT_MANIFEST, MODULE_MANIFEST)
        .add_file(TABLET_MANIFEST, MODULE_MANIFEST)
        .add_file(PHONE_MANIFEST, MODULE_MANIFEST)
        .add_file(OHOS_TEST_MANIFEST, MODULE_MANIFEST)
        .add_file(
            MAIN_ELEMENT,
            string_element(&[("title", "main"), ("only_main", "m")]),
        )
        .add_file(
            DEFAULT_ELEMENT,
            string_element(&[("title", "default"), ("only_default", "d")]),
        )
        .add_file(
            TABLET_ELEMENT,
            string_element(&[("title", "tablet"), ("only_tablet", "t")]),
        )
        .add_file(PHONE_ELEMENT, string_element(&[("only_phone", "p")]))
        .add_file(
            OHOS_TEST_ELEMENT,
            string_element(&[("only_ohos_test", "o")]),
        )
        .add_file(ETS_A, "export const page = 1;\n")
        .add_file(ETS_B, "export const page = 1;\n");
    Arc::new(io)
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project("resource-product"), Arc::new(SdkModel::empty()), io)
}

/// The visibility of `entry` in `snapshot`, built the way a consumer builds it:
/// the declared dependency map from the frozen inputs, then the pure query.
fn visibility_of(snapshot: &AnalysisSnapshot) -> ResourceVisibility<'_> {
    let dependencies = ResourceDependencies::of(&snapshot.project, snapshot.inputs());
    ResourceVisibility::new(
        &snapshot.config().resources,
        &dependencies,
        Some("entry"),
        &ResourceLimits::default(),
    )
}

/// The byte offset of `needle` in `text` as a protocol position.
fn at(text: &str, byte: usize) -> lsp_types::Position {
    let line_start = text[..byte].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let line = text[..byte].matches('\n').count() as u32;
    lsp_types::Position {
        line,
        character: (byte - line_start) as u32,
    }
}

fn open(host: &mut AnalysisHost, uri: &str, text: &str) {
    host.open_document(Document::from_lsp(uri, "ets", 1, text));
}

/// The labels `$r('<prefix>')` offers, sorted. The caret sits at the end of the
/// typed prefix, inside the quotes.
fn completion_labels(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    text: &str,
    prefix: &str,
) -> Vec<String> {
    let needle = format!("{prefix}');");
    let caret = text.find(&needle).expect("the reference") + prefix.len();
    let list = resource::resource_completion(snapshot, uri, at(text, caret)).expect("$r answers");
    let mut labels: Vec<String> = list.items.iter().map(|item| item.label.clone()).collect();
    labels.sort();
    labels
}

// ------------------------------------------------------------- roles and set

/// A source set the served product activates plays the module-manifest and
/// element-resource roles; a target bound to another product claims neither,
/// and the base source set keeps its roles.
#[test]
fn a_visible_source_set_claims_the_manifest_and_resource_roles() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    io.clear_log();
    let snapshot = host.snapshot();
    let layout = snapshot.config().layout.clone();

    for (path, role) in [
        (DEFAULT_MANIFEST, ConfigRole::ModuleManifest),
        (DEFAULT_ELEMENT, ConfigRole::ElementResource),
        (PHONE_MANIFEST, ConfigRole::ModuleManifest),
        (PHONE_ELEMENT, ConfigRole::ElementResource),
        (MAIN_MANIFEST, ConfigRole::ModuleManifest),
        (MAIN_ELEMENT, ConfigRole::ElementResource),
    ] {
        assert_eq!(layout.role_of(Path::new(path)), role, "{path}");
    }
    for path in [OHOS_TEST_MANIFEST, OHOS_TEST_ELEMENT] {
        assert_eq!(
            layout.role_of(Path::new(path)),
            ConfigRole::Unknown,
            "{path} is the test-only source set no product build selects"
        );
    }
    for path in [TABLET_MANIFEST, TABLET_ELEMENT] {
        assert_eq!(
            layout.role_of(Path::new(path)),
            ConfigRole::Unknown,
            "{path} belongs to a product this session does not serve"
        );
    }
    assert_eq!(io.read_count(), 0, "no query above read a provider");
}

/// The visibility matrix through the real load path: one row per served
/// product, one column per target kind. A target bound to the served product is
/// visible; an **unbound** target is visible only while `default` is served
/// (hvigor's rule — not "every product builds it"); the test-only `ohosTest`
/// target is visible for neither, so its declaration can never reach
/// application code.
#[test]
fn the_source_set_visibility_matrix_follows_hvigor_target_selection() {
    for (profile, served, visible, invisible) in [
        (
            BUILD_PROFILE,
            "default",
            vec!["only_default", "only_phone"],
            vec!["only_tablet", "only_ohos_test"],
        ),
        (
            BUILD_PROFILE_TABLET_FIRST,
            "tablet",
            vec!["only_tablet"],
            vec!["only_default", "only_phone", "only_ohos_test"],
        ),
    ] {
        let io = io_with_profile(profile);
        let mut host = host(io.clone());
        host.preload_project();
        let snapshot = host.snapshot();
        let visibility = visibility_of(&snapshot);
        for name in visible {
            assert!(
                visibility.resolve(&string_id(name)).is_some(),
                "`{name}` is declared by a source set `{served}` builds"
            );
        }
        for name in invisible {
            assert!(
                visibility.resolve(&string_id(name)).is_none(),
                "`{name}` is not declared by any source set `{served}` builds"
            );
        }
        // The roles follow the same matrix: only a visible source set's
        // manifest is a manifest.
        assert_eq!(
            snapshot.config().layout.role_of(Path::new(PHONE_MANIFEST)),
            if served == "default" {
                ConfigRole::ModuleManifest
            } else {
                ConfigRole::Unknown
            },
            "the unbound target's manifest role tracks whether `{served}` builds it"
        );
        for path in [OHOS_TEST_MANIFEST, OHOS_TEST_ELEMENT] {
            assert_eq!(
                snapshot.config().layout.role_of(Path::new(path)),
                ConfigRole::Unknown,
                "{path} is test-only and visible to no product build"
            );
        }
    }
}

// ---------------------------------------------------------------- resources

/// The served product's source set overlays `src/main` for the same identity,
/// the `default` product's unbound target is visible, and the other product's
/// resources are absent from every answer.
#[test]
fn the_served_products_source_set_overlays_main_and_never_leaks() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let snapshot = host.snapshot();
    io.clear_log();

    let visibility = visibility_of(&snapshot);
    assert!(visibility.is_complete(), "{:?}", visibility.completeness());

    let title = visibility
        .resolve(&string_id("title"))
        .expect("`title` is declared");
    assert_eq!(
        title.file,
        PathBuf::from(DEFAULT_ELEMENT),
        "the source set's declaration overlays the base layer's"
    );
    assert_eq!(
        visibility
            .shadowed(&string_id("title"))
            .iter()
            .map(|declaration| declaration.file.clone())
            .collect::<Vec<_>>(),
        [PathBuf::from(MAIN_ELEMENT)],
        "the base layer is shadowed, not dropped"
    );

    assert!(
        visibility.resolve(&string_id("only_default")).is_some(),
        "the served product's resource is visible"
    );
    assert!(
        visibility.resolve(&string_id("only_phone")).is_some(),
        "an unbound target is the `default` product's, and `default` is served"
    );
    assert!(
        visibility.resolve(&string_id("only_ohos_test")).is_none(),
        "the test-only source set is not part of a product build"
    );
    assert!(
        visibility.resolve(&string_id("only_tablet")).is_none(),
        "the other product's resource is not visible"
    );
    let names: Vec<String> = visibility
        .names_of(ResourceKind::String)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for absent in ["only_tablet", "only_ohos_test"] {
        assert!(
            !names.iter().any(|name| name == absent),
            "{absent} is not offered either: {names:?}"
        );
    }

    assert!(
        io.text_reads().is_empty() && io.dir_reads().is_empty(),
        "the visibility query read nothing: texts={:?} dirs={:?}",
        io.text_reads(),
        io.dir_reads()
    );
}

/// The regression behind visibility rule: the test-only source set
/// declares `only_ohos_test`, and a document of the main source set may neither
/// see it as a candidate nor reference it without a diagnostic. Under the old
/// "a target with no `applyToProducts` is built by every product" reading, the
/// candidate appeared and the reference was silently accepted.
#[test]
fn a_test_only_source_set_declaration_never_reaches_application_code() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let candidates = "const b = $r('app.string.o');\n";
    let reference = "const c = $r('app.string.only_ohos_test');\n";
    open(&mut host, URI_B, candidates);
    open(&mut host, URI_A, reference);
    let snapshot = host.snapshot();
    io.clear_log();

    assert_eq!(
        completion_labels(&snapshot, URI_B, candidates, "app.string.o"),
        ["only_default", "only_main", "only_phone"],
        "the test-only declaration is not a candidate"
    );

    let (diagnostics, _) = resource::resource_diagnostics(&snapshot, URI_A);
    assert_eq!(
        diagnostics.len(),
        1,
        "the test-only reference is missing, and the index is complete enough to say so: \
         {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].code,
        Some(lsp_types::NumberOrString::String(
            "resource-missing".to_string()
        ))
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// Completion, hover and definition answer from the same frozen index: the
/// other product's resource is not a candidate, and the source set's
/// declaration is the one definition and hover name.
#[test]
fn completion_hover_and_definition_use_the_served_products_source_set() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let text = "const a = $r('app.string.title');\nconst b = $r('app.string.o');\n";
    open(&mut host, URI_A, text);
    let snapshot = host.snapshot();
    io.clear_log();

    assert_eq!(
        completion_labels(&snapshot, URI_A, text, "app.string.o"),
        ["only_default", "only_main", "only_phone"],
        "the other product's resource and the test-only one are not candidates"
    );

    let position = at(text, text.find("app.string.title").expect("the reference"));
    let locations = resource::resource_definitions(&snapshot, URI_A, position);
    assert_eq!(
        locations
            .iter()
            .map(|location| location.uri.as_str().to_string())
            .collect::<Vec<_>>(),
        [
            format!("file://{DEFAULT_ELEMENT}"),
            format!("file://{MAIN_ELEMENT}"),
        ],
        "the source set first, then the base layer it overlays"
    );

    let hover = resource::resource_hover(&snapshot, URI_A, position).expect("a resource hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains(&format!(
            "- declared in: `{}`",
            arkts_lsp::text::normalize_path_spelling(DEFAULT_ELEMENT).to_string_lossy()
        )),
        "hover names the source set's declaration: {}",
        markup.value
    );
    assert!(
        markup.value.contains("- base value: `default`"),
        "hover reads the source set's value: {}",
        markup.value
    );
    assert!(
        !markup.value.contains("src/tablet"),
        "hover must not name a source set this product does not build: {}",
        markup.value
    );

    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

// --------------------------------------------------------------- the switch

/// Reordering the products in `build-profile.json5` and reloading republishes
/// the roles, the resources, the candidates and the diagnostics together; the
/// pre-reload snapshot keeps its own answer.
#[test]
fn switching_the_served_product_republishes_everything_atomically() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    // One document whose reference the served product cannot resolve yet, and
    // one whose caret asks for candidates.
    let reference = "const a = $r('app.string.only_tablet');\n";
    let candidates = "const b = $r('app.string.o');\n";
    open(&mut host, URI_A, reference);
    open(&mut host, URI_B, candidates);
    let before = host.snapshot();

    let (diagnostics, _) = resource::resource_diagnostics(&before, URI_A);
    assert_eq!(
        diagnostics.len(),
        1,
        "`only_tablet` is missing while `default` is served: {diagnostics:?}"
    );
    let offered = completion_labels(&before, URI_B, candidates, "app.string.o");
    assert_eq!(
        offered,
        ["only_default", "only_main", "only_phone"],
        "the served product's candidates are offered, the other product's and the test-only \
         one are not"
    );

    // The switch: the manifest now declares `tablet` first, and the project
    // model is the one a re-discovery of that manifest produces.
    assert!(io.set_text(PROFILE, BUILD_PROFILE_TABLET_FIRST));
    host.reload_project(
        project("resource-product-switched"),
        Arc::new(SdkModel::empty()),
    )
    .expect("the reload publishes");
    let after = host.snapshot();

    let layout = &after.config().layout;
    assert_eq!(
        layout.role_of(Path::new(TABLET_MANIFEST)),
        ConfigRole::ModuleManifest,
        "the newly served product's manifest is a manifest again"
    );
    assert_eq!(
        layout.role_of(Path::new(TABLET_ELEMENT)),
        ConfigRole::ElementResource
    );
    assert_eq!(
        layout.role_of(Path::new(DEFAULT_MANIFEST)),
        ConfigRole::Unknown,
        "the withdrawn product's manifest is no longer one"
    );

    let now = visibility_of(&after);
    assert_eq!(
        now.resolve(&string_id("title"))
            .expect("`title` is still declared")
            .file,
        PathBuf::from(TABLET_ELEMENT),
        "the newly served product's source set now overlays the base layer"
    );
    assert!(now.resolve(&string_id("only_tablet")).is_some());
    assert!(
        now.resolve(&string_id("only_default")).is_none(),
        "the withdrawn product's resource is gone from the new snapshot"
    );
    assert!(
        now.resolve(&string_id("only_phone")).is_none(),
        "the unbound target belongs to `default`, which is no longer served"
    );
    assert!(
        now.resolve(&string_id("only_ohos_test")).is_none(),
        "the test-only target is invisible whichever product is served"
    );

    // The reference the old product could not resolve is resolved now, so the
    // stale diagnostic is gone; the withdrawn product's resource is no longer
    // offered and its reference is genuinely missing, exactly once.
    let (diagnostics, _) = resource::resource_diagnostics(&after, URI_A);
    assert!(
        diagnostics.is_empty(),
        "the stale missing-resource diagnostic is cleared: {diagnostics:?}"
    );
    assert_eq!(
        completion_labels(&after, URI_B, candidates, "app.string.o"),
        ["only_main", "only_tablet"],
        "the withdrawn and unbound candidates are gone and the newly served one is offered"
    );
    open(
        &mut host,
        URI_A,
        "const a = $r('app.string.only_default');\n",
    );
    let withdrawn = host.snapshot();
    let (diagnostics, _) = resource::resource_diagnostics(&withdrawn, URI_A);
    assert_eq!(
        diagnostics.len(),
        1,
        "the withdrawn product's reference is missing exactly once: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].code,
        Some(lsp_types::NumberOrString::String(
            "resource-missing".to_string()
        ))
    );

    // The pre-switch snapshot is untouched: publication is atomic, and a
    // request in flight never sees a half-updated table.
    let still = visibility_of(&before);
    assert!(
        still.resolve(&string_id("only_default")).is_some(),
        "the old snapshot keeps the old product's answer"
    );
    assert!(still.resolve(&string_id("only_tablet")).is_none());
    assert_ne!(
        before.config().resources.revision(),
        after.config().resources.revision(),
        "the new snapshot published a new resource index"
    );
}

// ------------------------------------------------------------ the degradation

/// A project that declares products but whose build-profile was never published
/// serves `src/main` only, reports the shortfall in the index's completeness,
/// and fails closed: no missing-resource diagnostic is claimed over it.
#[test]
fn an_unpublished_build_profile_degrades_and_fails_closed() {
    // The same source sets, but no `build-profile.json5` for a load to publish.
    let io = MemLoaderIo::new();
    io.add_file(MAIN_MANIFEST, MODULE_MANIFEST)
        .add_file(DEFAULT_MANIFEST, MODULE_MANIFEST)
        .add_file(
            MAIN_ELEMENT,
            string_element(&[("title", "main"), ("only_main", "m")]),
        )
        .add_file(
            DEFAULT_ELEMENT,
            string_element(&[("title", "default"), ("only_default", "d")]),
        )
        .add_file(ETS_A, "export const page = 1;\n");
    let io = Arc::new(io);

    let mut host = AnalysisHost::with_loader_io(
        project("resource-product-degraded"),
        Arc::new(SdkModel::empty()),
        io.clone(),
    );
    host.preload_project();
    let text = "const a = $r('app.string.only_default');\n";
    open(&mut host, URI_A, text);
    let snapshot = host.snapshot();
    io.clear_log();

    // The plan could not prove the served product, so the source set is not a
    // source set at all: its manifest claims no role and its resource is not
    // offered.
    assert_eq!(
        snapshot
            .config()
            .layout
            .role_of(Path::new(DEFAULT_MANIFEST)),
        ConfigRole::Unknown
    );
    assert!(
        !completion_labels(&snapshot, URI_A, text, "app.string.only_default")
            .contains(&"only_default".to_string())
    );

    // ... and the answer says why, instead of presenting the short set as the
    // whole truth.
    let completeness = snapshot.config().resources.completeness();
    assert!(
        matches!(completeness, ResourceCompleteness::Partial { .. }),
        "{completeness:?}"
    );
    assert_eq!(completeness.token(), "partial");
    assert!(
        completeness.reasons().iter().any(|reason| {
            reason.replace('\\', "/").contains(PROFILE) && reason.contains("is not available")
        }),
        "the reason names the build-profile the load could not read: {:?}",
        completeness.reasons()
    );

    // The missing reference is **not** diagnosed over a partial index: the
    // shortfall is reported as degradation, not turned into "the resource does
    // not exist".
    let (diagnostics, _) = resource::resource_diagnostics(&snapshot, URI_A);
    assert!(
        diagnostics.is_empty(),
        "a partial index never turns `not found` into a diagnostic: {diagnostics:?}"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}
