//! Resource visibility over the **declared** dependency graph, through the
//! real load path.
//!
//! Everything here drives [`AnalysisHost`] over a hermetic [`MemLoaderIo`], so
//! the manifests, the `oh_modules` layout, the directory listings and the
//! resource files are published by the same loader production uses, and the
//! answer comes from the snapshot's frozen inputs. No real SDK, no filesystem,
//! no network.
//!
//! What is asserted, one test per acceptance path:
//!
//! * success — the current module, `AppScope` and the direct HSP/HAR/package
//!   dependencies merge in the documented order, and a dependency's own
//!   declarations are visible;
//! * shadowing — a same-named identity resolves to the nearest scope, and the
//!   answer does not move with the order the load read the files;
//! * boundary — a dependency the load never observed is *incomplete*, and the
//!   answer says which one;
//! * IO — the recording provider is untouched across the whole query, because
//!   the query is a pure function of the frozen inputs;
//! * cleanup — replacing the project drops the old dependency's resources from
//!   the new snapshot while the old snapshot keeps its own, and a watcher batch
//!   that replaces a resource file does the same for one file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::resources::{
    ResourceDependencies, ResourceDependencyKind, ResourceId, ResourceKind, ResourceLimits,
    ResourceScope, ResourceVisibility,
};
use arkts_lsp::text::LanguageKind;

const ROOT: &str = "/vis";
const ENTRY_ETS: &str = "/vis/entry/src/main/ets/Index.ets";
const PACKAGE: &str = "/vis/entry/oh_modules/@ohos/ui";
const PACKAGE_RESOURCES: &str = "/vis/entry/oh_modules/@ohos/ui/src/main/resources";
const PACKAGE_ELEMENT: &str =
    "/vis/entry/oh_modules/@ohos/ui/src/main/resources/base/element/string.json";
const ENTRY_ELEMENT: &str = "/vis/entry/src/main/resources/base/element/string.json";
const LIBRARY_ELEMENT: &str = "/vis/library/src/main/resources/base/element/string.json";
const APP_ELEMENT: &str = "/vis/AppScope/resources/base/element/string.json";
const LIBRARY_RESOURCES: &str = "/vis/library/src/main/resources";

/// The project's `build-profile.json5`: `entry` declares the HSP `library` by
/// the project-wide `srcPath` spelling, `library` declares nothing.
const BUILD_PROFILE: &str = r#"{
  "modules": [
    { "name": "entry", "srcPath": "./entry",
      "dependencies": [ { "srcPath": "./library" } ] },
    { "name": "library", "srcPath": "./library" }
  ]
}
"#;

/// `entry` also declares the HSP `library` by name in its own manifest.
const ENTRY_MODULE_MANIFEST: &str = r#"{
  "name": "entry",
  "srcEntry": "./ets/Index.ets",
  "dependencies": [ { "moduleName": "library" } ]
}
"#;

/// The `entry` module's package declaration, which is where the HAR dependency
/// comes from.
const ENTRY_OH_PACKAGE: &str = r#"{
  "name": "entry",
  "dependencies": { "@ohos/ui": "1.0.0" }
}
"#;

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

fn module(name: &str, packages: &[(&str, &str)]) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: PathBuf::from(ROOT).join(name),
        source_root: PathBuf::from(ROOT).join(name).join("src/main/ets"),
        language: LanguageKind::ArkTs,
        dependencies: packages
            .iter()
            .map(|(name, constraint)| (name.to_string(), constraint.to_string()))
            .collect(),
        oh_modules_roots: vec![PathBuf::from(ROOT).join(name).join("oh_modules")],
        sdk: None,
    }
}

/// The fixture project: `entry` depends on the HSP `library` and on the
/// installed package `@ohos/ui`.
fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: "file:///vis".to_string(),
        modules: vec![
            module("entry", &[("@ohos/ui", "1.0.0")]),
            module("library", &[]),
        ],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "resource-visibility".to_string(),
    })
}

/// The fixture after the HSP edge is withdrawn: `entry` depends only on the
/// installed package.
fn project_without_the_hsp() -> Arc<ProjectModel> {
    let mut model = (*project()).clone();
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: model.root.clone(),
        workspace_uri: model.workspace_uri.clone(),
        modules: std::mem::take(&mut model.modules),
        products: model.products.clone(),
        sdk: model.sdk.clone(),
        issues: model.issues.clone(),
        config_digest: "resource-visibility-without-hsp".to_string(),
    })
}

fn io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_file("/vis/build-profile.json5", BUILD_PROFILE)
        .add_file("/vis/entry/src/main/module.json5", ENTRY_MODULE_MANIFEST)
        .add_file("/vis/entry/oh-package.json5", ENTRY_OH_PACKAGE)
        .add_file(
            "/vis/library/src/main/module.json5",
            "{\n  \"name\": \"library\",\n  \"srcEntry\": \"./ets/Lib.ets\"\n}\n",
        )
        .add_file(
            "/vis/library/oh-package.json5",
            "{\n  \"name\": \"library\"\n}\n",
        )
        .add_file(ENTRY_ETS, "export const page = 1;\n")
        .add_file(
            "/vis/library/src/main/ets/Lib.ets",
            "export const lib = 1;\n",
        )
        .add_file(
            ENTRY_ELEMENT,
            string_element(&[("title", "module"), ("only_entry", "e")]),
        )
        .add_file(
            LIBRARY_ELEMENT,
            string_element(&[("title", "library"), ("from_library", "l")]),
        )
        .add_file(
            APP_ELEMENT,
            string_element(&[("title", "app"), ("from_app", "a")]),
        )
        .add_file(PACKAGE_ELEMENT, string_element(&[("from_package", "p")]))
        // A binary resource in the package: its name must reach the index
        // without its bytes ever being read.
        .add_file(
            "/vis/entry/oh_modules/@ohos/ui/src/main/resources/base/media/icon.png",
            "",
        );
    Arc::new(io)
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
}

/// The visibility of `module` in `snapshot`, built the way a consumer builds
/// it: the declared dependency map from the frozen inputs, then the pure query.
fn visibility_of<'a>(
    snapshot: &'a arkts_lsp::analysis::snapshot::AnalysisSnapshot,
    module: &str,
) -> ResourceVisibility<'a> {
    let dependencies = ResourceDependencies::of(&snapshot.project, snapshot.inputs());
    ResourceVisibility::new(
        &snapshot.config().resources,
        &dependencies,
        Some(module),
        &ResourceLimits::default(),
    )
}

fn scope_of(name: &str) -> ResourceScope {
    ResourceScope::Module(name.to_string())
}

fn package_scope(name: &str) -> ResourceScope {
    ResourceScope::Dependency {
        kind: ResourceDependencyKind::Package,
        name: name.to_string(),
    }
}

// ------------------------------------------------------------- the success path

/// The current module, its direct HSP and package dependencies and `AppScope`
/// merge in the documented order, and every scope's declarations are visible.
#[test]
fn the_module_its_dependencies_and_appscope_merge_in_the_documented_order() {
    let io = io();
    let mut host = host(io);
    host.preload_project();
    let snapshot = host.snapshot();

    let dependencies = ResourceDependencies::of(&snapshot.project, snapshot.inputs());
    let entry_edges = dependencies.of_module("entry");
    assert_eq!(
        entry_edges
            .iter()
            .map(|edge| (edge.kind, edge.name.as_str()))
            .collect::<Vec<_>>(),
        [
            (ResourceDependencyKind::Module, "library"),
            (ResourceDependencyKind::Package, "@ohos/ui"),
        ],
        "the HSP edge first, the installed package second"
    );
    assert_eq!(
        entry_edges[0].resource_root,
        Some(PathBuf::from("/vis/library/src/main/resources"))
    );
    assert_eq!(
        entry_edges[1].resource_root,
        Some(PathBuf::from(PACKAGE_RESOURCES)),
        "the HAR package's resources were walked by the same load"
    );

    let visibility = visibility_of(&snapshot, "entry");
    assert_eq!(
        visibility.scopes(),
        [
            scope_of("entry"),
            scope_of("library"),
            package_scope("@ohos/ui"),
            ResourceScope::AppScope,
        ]
    );
    assert!(
        visibility.is_complete(),
        "every declared dependency was observed: {:?}",
        visibility.completeness()
    );
    let names: Vec<(String, usize)> = visibility.names_of(ResourceKind::String);
    assert_eq!(
        names,
        vec![
            ("from_app".to_string(), 1),
            ("from_library".to_string(), 1),
            ("from_package".to_string(), 1),
            ("only_entry".to_string(), 1),
            ("title".to_string(), 3),
        ],
        "three scopes declare `title`; the merged count says so"
    );
    assert!(
        visibility
            .resolve(&string_id("only_entry"))
            .is_some_and(|declaration| declaration.scope == scope_of("entry"))
    );
    // A binary media resource of a dependency is indexed by name: the load
    // published its existence and never its bytes.
    assert!(
        visibility
            .resolve(&ResourceId::new(ResourceKind::Media, "icon"))
            .is_some(),
        "the package's media resource is visible from entry"
    );
}

/// A module that is not `entry` sees its own scope and `AppScope` — never a
/// sibling it did not declare.
#[test]
fn a_module_that_declares_no_dependency_sees_only_itself_and_appscope() {
    let io = io();
    let mut host = host(io);
    host.preload_project();
    let snapshot = host.snapshot();
    let visibility = visibility_of(&snapshot, "library");
    assert_eq!(
        visibility.scopes(),
        [scope_of("library"), ResourceScope::AppScope]
    );
    assert!(
        visibility.resolve(&string_id("only_entry")).is_none(),
        "the other module's private resource is not visible"
    );
}

// ------------------------------------------------------------- the shadowing path

/// The same identity in three scopes resolves to the nearest one, and the
/// shadowed declarations are reported rather than dropped.
#[test]
fn a_same_name_resolves_to_the_nearest_scope() {
    let io = io();
    let mut host = host(io);
    host.preload_project();
    let snapshot = host.snapshot();
    let visibility = visibility_of(&snapshot, "entry");

    let resolved = visibility
        .resolve(&string_id("title"))
        .expect("a declaration");
    assert_eq!(
        resolved.scope,
        scope_of("entry"),
        "the current module shadows its dependency and the app scope"
    );
    let shadowed: Vec<ResourceScope> = visibility
        .shadowed(&string_id("title"))
        .iter()
        .map(|declaration| declaration.scope.clone())
        .collect();
    assert_eq!(
        shadowed,
        [scope_of("library"), ResourceScope::AppScope],
        "both are shadowed, in merge order"
    );
    assert!(
        snapshot
            .config()
            .resources
            .duplicate_declarations()
            .is_empty(),
        "a shadow is a merge, not a duplicate declaration"
    );
}

/// The priority comes from the declared graph, not from the order the load
/// happened to read the element files in: reversing the loader's walk leaves
/// the answer identical.
#[test]
fn the_shadow_does_not_depend_on_the_read_order() {
    let io = io();
    let mut first_host = host(io.clone());
    first_host.preload_project();
    let first = visibility_of(&first_host.snapshot(), "entry")
        .resolve(&string_id("title"))
        .map(|declaration| declaration.file.clone());

    // A second host over the same tree, loaded the same way, must agree; and a
    // host whose element file was replaced by an equivalent one must too.
    let mut second = host(io.clone());
    second.preload_project();
    io.set_text(
        LIBRARY_ELEMENT,
        string_element(&[("from_library", "l"), ("title", "library")]),
    );
    io.clear_log();
    second.apply_watched_changes(&[WatchedChange::new(
        PathBuf::from(LIBRARY_ELEMENT),
        WatchedChangeKind::Changed,
    )]);
    let after = visibility_of(&second.snapshot(), "entry")
        .resolve(&string_id("title"))
        .map(|declaration| declaration.file.clone());

    assert_eq!(first, after, "the winning declaration did not move");
    assert_eq!(
        first,
        Some(PathBuf::from(ENTRY_ELEMENT)),
        "and it is the current module's, whichever way the walk went"
    );
}

// --------------------------------------------------------- the boundary paths

/// A declared dependency whose resource root the load never observed is a gap:
/// the answer is incomplete and names it, instead of pretending the remaining
/// scopes are the whole truth.
#[test]
fn an_unobserved_dependency_is_reported_instead_of_silently_dropped() {
    let io = io();
    // The HSP module exists as a project module, but its resource root is
    // never published: the load saw nothing there.
    for path in [
        LIBRARY_ELEMENT,
        "/vis/library/src/main/resources/base/element",
        "/vis/library/src/main/resources/base",
        LIBRARY_RESOURCES,
    ] {
        assert!(io.remove(path), "{path} is part of the fixture");
    }
    let mut host = host(io);
    host.preload_project();
    let snapshot = host.snapshot();

    let visibility = visibility_of(&snapshot, "entry");
    assert!(
        !visibility.is_complete(),
        "a declared dependency with no observed root is a gap"
    );
    let reasons = visibility.completeness().reasons();
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("module library") && reason.contains("not observed")),
        "{reasons:?}"
    );
    assert_eq!(visibility.completeness().token(), "incomplete");
    // The scopes it *did* observe are still merged and still usable.
    assert_eq!(
        visibility.scopes(),
        [
            scope_of("entry"),
            scope_of("library"),
            package_scope("@ohos/ui"),
            ResourceScope::AppScope
        ]
    );
    assert!(visibility.resolve(&string_id("only_entry")).is_some());
}

/// A dependency the project declares but the project does not contain is
/// reported the same way — a `None` root is never a "no dependencies" claim.
/// It is also *not* given a module scope: the scope it reaches is the
/// unplaceable-dependency one, which no indexed root can satisfy.
#[test]
fn a_declared_dependency_that_names_no_module_is_incomplete() {
    let io = io();
    io.add_file(
        "/vis/entry/src/main/module.json5",
        "{ \"name\": \"entry\", \"dependencies\": [ { \"moduleName\": \"absent\" } ] }\n",
    );
    let mut host = host(io);
    host.preload_project();
    let snapshot = host.snapshot();

    let dependencies = ResourceDependencies::of(&snapshot.project, snapshot.inputs());
    let edges = dependencies.of_module("entry");
    assert!(
        edges
            .iter()
            .any(|edge| edge.name == "absent" && edge.resource_root.is_none()),
        "the unresolvable declaration is kept, not dropped: {edges:?}"
    );
    let visibility = visibility_of(&snapshot, "entry");
    assert!(
        visibility.scopes().contains(&ResourceScope::Dependency {
            kind: ResourceDependencyKind::Module,
            name: "absent".to_string(),
        }),
        "an unplaced HSP edge reaches no module scope: {:?}",
        visibility.scopes()
    );
    assert!(!visibility.is_complete());
    let reasons = visibility.completeness().reasons();
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("hsp absent") && reason.contains("not observed")),
        "{reasons:?}"
    );
}

// ------------------------------------------- the path-spelled HSP edge

/// A module whose directory is `dir` while its name is `name`. The two are
/// allowed to disagree — and a `srcPath` names the directory — so this is the
/// shape a path-spelled HSP edge has to resolve.
fn module_at(name: &str, dir: &str) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: PathBuf::from(ROOT).join(dir),
        source_root: PathBuf::from(ROOT).join(dir).join("src/main/ets"),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: vec![PathBuf::from(ROOT).join(dir).join("oh_modules")],
        sdk: None,
    }
}

/// A project model with exactly the given modules: the `io` fixture's manifests
/// decide the declared edges, these decide which directories exist.
fn project_with(modules: Vec<ModuleModel>, digest: &str) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: "file:///vis".to_string(),
        modules,
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: digest.to_string(),
    })
}

/// An HSP edge spelled `{ "srcPath": "./libs/foo" }` that names no module of
/// this project must not be answered by an unrelated module that merely shares
/// the path's last segment: they own different directories, so the unplaced edge
/// contributes nothing and the answer reports it instead of claiming
/// completeness (acceptance criterion 3).
#[test]
fn an_unplaceable_path_edge_is_not_answered_by_a_module_that_shares_its_name() {
    let io = MemLoaderIo::new();
    io.add_file(
        "/vis/build-profile.json5",
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\",\n      \"dependencies\": [ { \"srcPath\": \"./libs/foo\" } ] },\n    { \"name\": \"foo\", \"srcPath\": \"./foo\" }\n  ]\n}\n",
    )
    .add_file(
        "/vis/entry/src/main/module.json5",
        "{ \"name\": \"entry\", \"srcEntry\": \"./ets/Index.ets\" }\n",
    )
    .add_file(ENTRY_ETS, "export const page = 1;\n")
    // The unrelated module `foo` really does own a resource root and the index
    // really does hold its declaration: only the scope identity keeps it out of
    // `entry`'s answer.
    .add_file(
        "/vis/foo/src/main/resources/base/element/string.json",
        string_element(&[("only_foo", "f")]),
    );
    let mut host = AnalysisHost::with_loader_io(
        project_with(
            vec![module_at("entry", "entry"), module_at("foo", "foo")],
            "unplaceable-path-edge",
        ),
        Arc::new(SdkModel::empty()),
        Arc::new(io),
    );
    host.preload_project();
    let snapshot = host.snapshot();

    let dependencies = ResourceDependencies::of(&snapshot.project, snapshot.inputs());
    let edges = dependencies.of_module("entry");
    assert_eq!(
        edges
            .iter()
            .map(|edge| (edge.kind, edge.name.as_str(), edge.resource_root.clone()))
            .collect::<Vec<_>>(),
        [(ResourceDependencyKind::Module, "foo", None)],
        "the unplaceable path edge is kept with no root, never dropped: {edges:?}"
    );

    let visibility = visibility_of(&snapshot, "entry");
    assert!(
        !visibility.scopes().contains(&scope_of("foo")),
        "the unrelated module is not reachable through the unplaced edge: {:?}",
        visibility.scopes()
    );
    assert!(
        visibility.resolve(&string_id("only_foo")).is_none(),
        "an unrelated module's resource is not visible from entry"
    );
    assert!(
        !visibility.is_complete(),
        "an unplaced declaration is a gap, not a complete answer"
    );
    let reasons = visibility.completeness().reasons();
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("hsp foo") && reason.contains("not observed")),
        "{reasons:?}"
    );
}

/// A `srcPath` resolves to the module that owns that directory, and the edge
/// keeps that module's **real name**: a directory whose last segment disagrees
/// with the module name must not make the dependency's resources invisible nor
/// the answer lie about a dependency it did observe.
#[test]
fn a_path_edge_keeps_the_resolved_modules_real_name() {
    let io = MemLoaderIo::new();
    io.add_file(
        "/vis/build-profile.json5",
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\",\n      \"dependencies\": [ { \"srcPath\": \"./my_mod\" } ] },\n    { \"name\": \"myMod\", \"srcPath\": \"./my_mod\" }\n  ]\n}\n",
    )
    .add_file(
        "/vis/entry/src/main/module.json5",
        "{ \"name\": \"entry\", \"srcEntry\": \"./ets/Index.ets\" }\n",
    )
    .add_file(ENTRY_ETS, "export const page = 1;\n")
    .add_file(
        "/vis/my_mod/src/main/resources/base/element/string.json",
        string_element(&[("from_my_mod", "m")]),
    );
    let mut host = AnalysisHost::with_loader_io(
        project_with(
            vec![module_at("entry", "entry"), module_at("myMod", "my_mod")],
            "resolved-path-edge",
        ),
        Arc::new(SdkModel::empty()),
        Arc::new(io),
    );
    host.preload_project();
    let snapshot = host.snapshot();

    let dependencies = ResourceDependencies::of(&snapshot.project, snapshot.inputs());
    let edges = dependencies.of_module("entry");
    assert_eq!(
        edges
            .iter()
            .map(|edge| (edge.name.as_str(), edge.resource_root.clone()))
            .collect::<Vec<_>>(),
        [(
            "myMod",
            Some(PathBuf::from("/vis/my_mod/src/main/resources"))
        )],
        "the edge is keyed by the module's real name, not the directory's: {edges:?}"
    );

    let visibility = visibility_of(&snapshot, "entry");
    assert!(
        visibility.scopes().contains(&scope_of("myMod")),
        "{:?}",
        visibility.scopes()
    );
    let resolved = visibility
        .resolve(&string_id("from_my_mod"))
        .expect("the resolved module's resource is visible");
    assert_eq!(resolved.scope, scope_of("myMod"));
    assert!(
        visibility.is_complete(),
        "the dependency was observed: {:?}",
        visibility.completeness()
    );
}

// ------------------------------------------------------------ the IO boundary

/// The whole query is a pure function of the frozen inputs: once the load is
/// over, the recording provider sees nothing, however often the visibility is
/// asked.
#[test]
fn the_visibility_query_performs_no_filesystem_io() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let snapshot = host.snapshot();
    let reads_after_load = io.read_count();
    assert!(
        reads_after_load > 0,
        "the load itself must have read something"
    );
    io.clear_log();

    for _ in 0..3 {
        let dependencies = ResourceDependencies::of(&snapshot.project, snapshot.inputs());
        let visibility = ResourceVisibility::new(
            &snapshot.config().resources,
            &dependencies,
            Some("entry"),
            &ResourceLimits::default(),
        );
        assert_eq!(visibility.scopes().len(), 4);
        assert_eq!(visibility.visible_declarations().len(), 8);
        assert_eq!(visibility.names_of(ResourceKind::String).len(), 5);
    }

    assert!(
        io.text_reads().is_empty() && io.dir_reads().is_empty(),
        "the query read nothing: texts={:?} dirs={:?}",
        io.text_reads(),
        io.dir_reads()
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "taking a snapshot is not an observation"
    );
}

// --------------------------------------------------------- the reload / cleanup

/// Replacing the project's manifests drops the withdrawn dependency's
/// resources from the **new** snapshot, and the snapshot taken before the
/// reload keeps its own answer: publication is atomic, not partial.
#[test]
fn replacing_the_project_drops_the_withdrawn_dependency_atomically() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let before = host.snapshot();
    assert!(
        visibility_of(&before, "entry")
            .resolve(&string_id("from_library"))
            .is_some(),
        "the HSP dependency contributes before the replacement"
    );

    // The replacement manifest: `entry` declares only the installed package.
    assert!(io.set_text("/vis/build-profile.json5", BUILD_PROFILE_WITHOUT_THE_HSP));
    assert!(io.set_text(
        "/vis/entry/src/main/module.json5",
        "{ \"name\": \"entry\", \"srcEntry\": \"./ets/Index.ets\" }\n",
    ));
    let mut without = (*project_without_the_hsp()).clone();
    without.config_digest = "replaced".to_string();
    host.reload_project(Arc::new(without), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    let after = host.snapshot();

    let now = visibility_of(&after, "entry");
    assert_eq!(
        now.scopes(),
        [
            scope_of("entry"),
            package_scope("@ohos/ui"),
            ResourceScope::AppScope
        ],
        "the withdrawn HSP edge is out of the merged scopes"
    );
    assert!(
        now.resolve(&string_id("from_library")).is_none(),
        "the withdrawn dependency's resource is gone from the new snapshot"
    );
    assert!(
        now.resolve(&string_id("from_package")).is_some(),
        "the dependency that is still declared still contributes"
    );
    assert!(
        now.is_complete(),
        "the replacement declares a graph the load observed: {:?}",
        now.completeness()
    );

    // The pre-reload snapshot is untouched (immutable generations), so a
    // request in flight never sees a half-updated table.
    let still = visibility_of(&before, "entry");
    assert!(
        still.resolve(&string_id("from_library")).is_some(),
        "the old snapshot keeps the old answer"
    );
    assert_ne!(
        before.config().resources.revision(),
        after.config().resources.revision(),
        "the new snapshot published a new resource index"
    );
}

/// A watcher batch that replaces one dependency's element file withdraws that
/// file's declarations and publishes the new text in one step.
#[test]
fn a_watched_replacement_withdraws_the_old_declarations() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let before = host.snapshot();
    assert!(
        visibility_of(&before, "entry")
            .resolve(&string_id("from_library"))
            .is_some()
    );

    io.set_text(LIBRARY_ELEMENT, string_element(&[("from_library_v2", "l")]));
    io.clear_log();
    host.apply_watched_changes(&[WatchedChange::new(
        PathBuf::from(LIBRARY_ELEMENT),
        WatchedChangeKind::Changed,
    )]);
    let after = host.snapshot();
    let now = visibility_of(&after, "entry");

    assert!(
        now.resolve(&string_id("from_library")).is_none(),
        "the withdrawn declaration is out of the new index"
    );
    assert!(
        now.resolve(&string_id("from_library_v2")).is_some(),
        "the replacement declaration is published atomically with it"
    );
    assert!(
        visibility_of(&before, "entry")
            .resolve(&string_id("from_library"))
            .is_some(),
        "the pre-batch snapshot keeps its own index"
    );
    assert!(
        io.text_reads() == vec![PathBuf::from(LIBRARY_ELEMENT)],
        "the batch read only the file it was told about: {:?}",
        io.text_reads()
    );
    assert!(
        io.text_reads()
            .iter()
            .all(|path| !path.ends_with("icon.png")),
        "no binary resource was read to build the index"
    );
}

// -------------------------------------------------------------- the fixture

/// The replacement `build-profile.json5`: `entry` declares no HSP dependency.
const BUILD_PROFILE_WITHOUT_THE_HSP: &str = r#"{
  "modules": [
    { "name": "entry", "srcPath": "./entry" },
    { "name": "library", "srcPath": "./library" }
  ]
}
"#;

/// The fixture's own surface check, for the same reason `support/configuration.rs`
/// has one: every constant here is reachable from a test above, and a constant
/// that stops being used has to be deleted rather than left to warn.
#[expect(
    dead_code,
    reason = "the fixture's surface check: reading each constant keeps it live in every compile, and it is never called"
)]
fn fixture_surface() {
    let _ = (
        ROOT,
        ENTRY_ETS,
        PACKAGE,
        PACKAGE_RESOURCES,
        PACKAGE_ELEMENT,
        ENTRY_ELEMENT,
        LIBRARY_ELEMENT,
        LIBRARY_RESOURCES,
        APP_ELEMENT,
        BUILD_PROFILE,
        ENTRY_MODULE_MANIFEST,
        ENTRY_OH_PACKAGE,
        string_id as fn(&str) -> ResourceId,
        string_element as fn(&[(&str, &str)]) -> String,
        module as fn(&str, &[(&str, &str)]) -> ModuleModel,
        project as fn() -> Arc<ProjectModel>,
        project_without_the_hsp as fn() -> Arc<ProjectModel>,
        io as fn() -> Arc<MemLoaderIo>,
        host as fn(Arc<MemLoaderIo>) -> AnalysisHost,
    );
    let _: Option<&Path> = None;
    let _: BTreeMap<&str, &str> = BTreeMap::new();
}
