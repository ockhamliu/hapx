//! The per-module dependency graph: package identity, module
//! isolation, declared facts, entry rules, product configurations and package
//! contexts.
//!
//! Every test here is a statement about **facts a load derives once**, so the
//! fixtures are the hermetic multi-module trees in
//! [`arkts_lsp_test_support::module_deps`] and the assertions read the frozen
//! [`DependencyPlan`] rather than a resolver's single answer.
//!
//! # The identity proof, in one sentence
//!
//! Two modules install `dayjs` at two versions; each module must resolve its
//! own copy, and reversing the order the modules are declared in
//! `build-profile.json5` must not move either answer. The pre- code keyed
//! one project-wide `name -> directory` map, so the answer was the module whose
//! name sorted first.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::dependency_plan::{DependencyPlan, PlanIssueKind};
use arkts_lsp::resolution::imports::package_entry_result_in;
use arkts_lsp_test_support::module_deps::DepsFixture;
use hapx_project::config::SelectionError;
use hapx_project::dependency::{DependencyCategory, DependencyTarget};
use hapx_project::package::EntryRule;
use hapx_project::package::PackageEntityId;
use hapx_project::package::parse_package_entry_manifest;

fn plan(fixture: &DepsFixture) -> DependencyPlan {
    let deps = fixture.discover();
    let view = deps.view();
    DependencyPlan::of(deps.project(), &view)
}

/// Read the text of an installed package file through the fixture's provider.
fn text_of(fixture: &DepsFixture, rel: &str) -> String {
    fixture
        .files()
        .iter()
        .find(|(path, _)| path == rel)
        .map(|(_, text)| text.clone())
        .unwrap_or_default()
}

// -------------------------------------------------- identity and isolation

#[test]
fn two_modules_resolve_their_own_copy_of_one_package_name() {
    let fixture = DepsFixture::two_modules_same_package("1.11.13", "1.11.11");
    let plan = plan(&fixture);

    let from_a = plan.resolve("a", "dayjs").expect("module a's dayjs");
    let from_b = plan.resolve("b", "dayjs").expect("module b's dayjs");
    assert_ne!(from_a, from_b, "one name, two installed entities");
    assert_eq!(from_a.version.as_deref(), Some("1.11.13"));
    assert_eq!(from_b.version.as_deref(), Some("1.11.11"));
    assert!(from_a.install_dir.ends_with("a/oh_modules/dayjs"));
    assert!(from_b.install_dir.ends_with("b/oh_modules/dayjs"));

    // The symbols prove it: each copy exports its own version fact, so a
    // consumer that reached the wrong directory would read the other symbol.
    assert!(text_of(&fixture, "a/oh_modules/dayjs/index.d.ts").contains("from_a"));
    assert!(text_of(&fixture, "b/oh_modules/dayjs/index.d.ts").contains("from_b"));

    // Visible sets are per module and disjoint by entity.
    assert!(plan.visible_packages("a").contains(from_a));
    assert!(!plan.visible_packages("a").contains(from_b));
    assert!(plan.visible_packages("b").contains(from_b));
}

#[test]
fn reversing_the_module_declaration_order_moves_no_answer() {
    let mut fixture = DepsFixture::two_modules_same_package("1.11.13", "1.11.11");
    let deps = fixture.discover();
    let forward = {
        let view = deps.view();
        DependencyPlan::of(deps.project(), &view)
    };

    // Rewrite the same materialized tree with the modules reversed, so the two
    // plans share one project root and a difference can only be a fact the
    // order moved.
    fixture.swap_module_order();
    std::fs::write(
        deps.path("build-profile.json5"),
        fixture.file("build-profile.json5").expect("the profile"),
    )
    .expect("rewrite the profile");
    let project = hapx_lsp_project(deps.project_root());
    let backward = {
        let view = deps.view();
        DependencyPlan::of(&project, &view)
    };

    for module in ["a", "b"] {
        let relative = |plan: &DependencyPlan| {
            plan.resolve(module, "dayjs")
                .map(|entity| entity_stamp(entity, plan.packages().project_root()))
        };
        assert_eq!(
            relative(&forward),
            relative(&backward),
            "module `{module}` keeps its own copy when the declaration order is reversed"
        );
    }
    assert_eq!(
        forward.generation().as_str(),
        backward.generation().as_str(),
        "the declaration order is not a dependency fact"
    );
}

/// Discover a project at `root` (the fixture's own discovery is equivalent, but
/// this test needs a **second** model over the same tree).
fn hapx_lsp_project(root: &std::path::Path) -> arkts_lsp::project::model::ProjectModel {
    arkts_lsp::project::model::ProjectModel::discover(root)
        .expect("the rewritten fixture is still a valid project")
}

#[test]
fn a_package_installed_in_one_module_is_invisible_to_the_other() {
    let mut fixture = DepsFixture::project();
    fixture.install(
        "b",
        "only_in_b",
        "1.0.0",
        r#"{ name: "only_in_b", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const b_only: number;\n".to_string(),
        )],
    );
    let plan = plan(&fixture);

    assert!(plan.resolve("b", "only_in_b").is_some());
    assert_eq!(
        plan.resolve("a", "only_in_b"),
        None,
        "module a never sees module b's install"
    );
    assert!(plan.visible_packages("a").is_empty());
}

#[test]
fn the_project_root_installs_everywhere_but_the_module_root_wins() {
    let mut fixture = DepsFixture::project();
    // The same name in the project's `oh_modules` and in module a's.
    fixture.project_file(
        "oh_modules/shared/oh-package.json5",
        r#"{ name: "shared", version: "1.0.0", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "oh_modules/shared/index.d.ts",
        "export declare const from_project: number;\n",
    );
    fixture.project_file(
        "a/oh_modules/shared/oh-package.json5",
        r#"{ name: "shared", version: "2.0.0", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "a/oh_modules/shared/index.d.ts",
        "export declare const from_module: number;\n",
    );
    // Both modules declare the name: the entity's identity (version) is a
    // declared-package fact, not a probe of an unneeded install.
    fixture.declare("a", "shared", "2.0.0");
    fixture.declare("b", "shared", "1.0.0");
    let plan = plan(&fixture);

    let a = plan.resolve("a", "shared").expect("module a's copy");
    let b = plan.resolve("b", "shared").expect("the project's copy");
    assert_eq!(a.version.as_deref(), Some("2.0.0"));
    assert!(a.install_dir.starts_with(plan_project_root(&plan)));
    assert_eq!(b.version.as_deref(), Some("1.0.0"));
    assert!(b.install_dir.ends_with("oh_modules/shared"));
}

#[test]
fn oh_modules_default_is_not_an_install_root() {
    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "a/oh_modules/default/legacy/oh-package.json5",
        r#"{ name: "legacy", version: "1.0.0", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "a/oh_modules/default/legacy/index.d.ts",
        "export declare const legacy: number;\n",
    );
    let plan = plan(&fixture);
    assert_eq!(
        plan.resolve("a", "legacy"),
        None,
        "the DevEco 26.0.0.851 probes never resolved oh_modules/default; it is not a root"
    );
}

// ------------------------------------------------------ declared facts (B)

#[test]
fn a_lock_resolved_version_is_the_entity_version() {
    let fixture = DepsFixture::lock_diverges_from_manifest();
    let plan = plan(&fixture);
    let entity = plan.resolve("a", "dayjs").expect("installed dayjs");
    assert_eq!(
        entity.version.as_deref(),
        Some("1.11.13"),
        "the lock resolves what the manifest constraint allows"
    );
    let facts = plan.module("a").expect("a's facts");
    assert_eq!(facts.package_name.as_deref(), Some("@app/a"));
    assert_eq!(facts.locked("dayjs"), Some("1.11.13"));
    assert_eq!(
        facts
            .declared_in(DependencyCategory::Dependency)
            .first()
            .and_then(|edge| edge.constraint.as_deref()),
        Some("^1.11.11"),
        "the declared constraint is retained, not the resolved version"
    );
}

#[test]
fn dev_dependencies_are_retained_as_a_category_and_stay_importable() {
    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "a/oh-package.json5",
        r#"{ name: "@app/a", version: "1.0.0", dependencies: { dep: "1.0.0" }, devDependencies: { dev: "2.0.0" } }"#,
    );
    fixture.install(
        "a",
        "dep",
        "1.0.0",
        r#"{ name: "dep", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const dep: number;\n".to_string(),
        )],
    );
    fixture.install(
        "a",
        "dev",
        "2.0.0",
        r#"{ name: "dev", version: "2.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const dev: number;\n".to_string(),
        )],
    );
    let plan = plan(&fixture);
    let facts = plan.module("a").expect("a's facts");
    assert_eq!(facts.declared_in(DependencyCategory::Dependency).len(), 1);
    assert_eq!(
        facts.declared_in(DependencyCategory::DevDependency).len(),
        1
    );
    // The oracle resolves a devDependency exactly like a dependency
    // (DevEco 26.0.0.851): no category filter is applied to reach.
    assert!(plan.resolve("a", "dev").is_some());
    assert!(plan.is_declared("a", "dev"));
    assert!(
        plan.declared_packages("a")
            .iter()
            .any(|entity| entity.name == "dev")
    );
}

#[test]
fn an_installed_undeclared_package_resolves_but_is_not_declared() {
    let mut fixture = DepsFixture::project();
    fixture.install(
        "a",
        "stray",
        "1.0.0",
        r#"{ name: "stray", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const stray: number;\n".to_string(),
        )],
    );
    let plan = plan(&fixture);
    // Reference behaviour (oracle): installation, not declaration, grants
    // resolution. hapx keeps that reach and exposes the narrower declared set
    // for the import surface.
    assert!(plan.resolve("a", "stray").is_some());
    assert!(!plan.is_declared("a", "stray"));
    assert!(plan.declared_packages("a").is_empty());
}

#[test]
fn a_declared_but_uninstalled_package_is_an_unplaced_edge_with_an_issue() {
    let mut fixture = DepsFixture::project();
    fixture.declare("a", "missing", "1.0.0");
    let plan = plan(&fixture);
    let edge = plan
        .direct("a")
        .iter()
        .find(|edge| edge.declared.name == "missing")
        .expect("the declaration stays an edge");
    assert_eq!(edge.target, DependencyTarget::Unplaced);
    assert!(plan.issues().iter().any(|issue| matches!(
        &issue.kind,
        PlanIssueKind::MissingPackage { name } if name == "missing"
    )));
}

// ------------------------------------------------- entry rules (settled)

#[test]
fn a_types_only_har_resolves_its_declaration_entry() {
    let fixture = DepsFixture::types_only_har();
    let deps = fixture.discover();
    let view = deps.view();
    let plan = DependencyPlan::of(deps.project(), &view);
    let entity = plan.resolve("a", "image_operation").expect("installed har");
    let entry = package_entry_result_in(&view, &entity.install_dir).expect("a types entry");
    assert_eq!(entry.rule, EntryRule::Types);
    assert!(entry.analysis.ends_with("Index.d.ets"));
    assert_eq!(entry.runtime, None, "no main, no index.js");
    // The `file:` declaration is retained but marked unverified: the reference
    // resolves the *installed* result, and sibling/alias precedence was not
    // settled by the fixed-toolchain probes.
    let declared = plan
        .direct("a")
        .iter()
        .map(|edge| &edge.declared)
        .find(|edge| edge.name == "image_operation")
        .expect("the declared edge");
    assert_eq!(declared.category, DependencyCategory::Dependency);
    assert_eq!(
        declared.evidence,
        hapx_project::dependency::Evidence::Unverified,
        "a `file:` edge is retained but marked unverified"
    );
}

#[test]
fn main_and_types_keeps_the_runtime_entry_separate() {
    let fixture = DepsFixture::main_and_types();
    let deps = fixture.discover();
    let view = deps.view();
    let plan = DependencyPlan::of(deps.project(), &view);
    let entity = plan.resolve("a", "dayjs").expect("installed dayjs");
    let entry = package_entry_result_in(&view, &entity.install_dir).expect("a types entry");
    assert_eq!(entry.rule, EntryRule::Types);
    assert!(entry.analysis.ends_with("index.d.ts"));
    assert!(
        entry
            .runtime
            .as_deref()
            .is_some_and(|runtime| runtime.ends_with("dayjs.min.js")),
        "the runtime bundle is kept as a separate fact: {:?}",
        entry.runtime
    );
}

#[test]
fn a_declared_types_file_that_is_missing_unresolves_the_package() {
    let mut fixture = DepsFixture::project();
    fixture.install(
        "a",
        "broken",
        "1.0.0",
        r#"{ name: "broken", version: "1.0.0", types: "Index.d.ets" }"#,
        &[(
            "index.d.ets",
            "export declare const x: number;\n".to_string(),
        )],
    );
    // The strict rule is a property of the selection function, so the same
    // fixture with the declared file removed proves it without inventing IO.
    let deps = fixture.discover();
    let view = deps.view();
    std::fs::remove_file(deps.path("a/oh_modules/broken/index.d.ets")).expect("remove the entry");
    let entity = PackageEntityId::new(
        "broken",
        Some("1.0.0".into()),
        deps.path("a/oh_modules/broken"),
    );
    let answer = package_entry_result_in(&view, &entity.install_dir);
    assert!(
        answer.is_err(),
        "a missing declared types file leaves the package unresolved: {answer:?}"
    );
    let manifest = parse_package_entry_manifest(
        r#"{ name: "broken", version: "1.0.0", types: "Index.d.ets" }"#,
        &entity.install_dir.join("oh-package.json5"),
    )
    .expect("the manifest parses");
    assert_eq!(manifest.types.as_deref(), Some("Index.d.ets"));
}

// ------------------------------------------------ package context (transitive)

#[test]
fn a_transitive_package_is_in_its_hosts_context_and_never_a_module_import() {
    let fixture = DepsFixture::transitive_package();
    let deps = fixture.discover();
    let view = deps.view();
    let plan = DependencyPlan::of(deps.project(), &view);
    let top = plan.resolve("a", "top").expect("top");
    let context = plan.package_context(top);
    assert_eq!(context.len(), 1, "top declares exactly one dependency");
    assert_eq!(context[0].declared.name, "inner");
    let inner = match &context[0].target {
        DependencyTarget::Package(entity) => entity,
        other => panic!("inner is installed inside top: {other:?}"),
    };
    assert!(inner.install_dir.ends_with("top/oh_modules/inner"));
    assert_eq!(
        plan.resolve("a", "inner"),
        None,
        "a transitive package is not a module-level import candidate"
    );
    assert!(
        plan.visible_packages("a")
            .iter()
            .all(|entity| entity.name != "inner")
    );
}

// ------------------------------------------------- configurations (E)

#[test]
fn a_module_in_two_products_gets_two_configurations_and_no_union() {
    let fixture =
        DepsFixture::product_matrix(&[("default", &["default"]), ("tablet", &["tablet"])]);
    let plan = plan(&fixture);

    let configs: Vec<(Option<String>, Vec<String>)> = plan
        .configs_of("a")
        .map(|config| (config.product.clone(), config.source_sets.clone()))
        .collect();
    assert_eq!(
        configs.len(),
        4,
        "one product-wide configuration per product, plus one per activated target"
    );
    let default = plan.config_for("a", Some("default")).expect("default");
    let tablet = plan.config_for("a", Some("tablet")).expect("tablet");
    assert_ne!(default.id, tablet.id);
    assert_eq!(default.source_sets, vec!["default".to_string()]);
    assert_eq!(tablet.source_sets, vec!["tablet".to_string()]);
    assert_eq!(
        plan.active_config("a").map(|config| config.id.as_str()),
        Some(default.id.as_str()),
        "the served configuration is the first declared product"
    );
    // Both configurations see the same installed packages and the same direct
    // edges: a product selects source sets, never a union of dependency facts.
    assert_eq!(
        plan.graph().visible_packages(&default.id),
        plan.graph().visible_packages(&tablet.id)
    );
}

#[test]
fn an_unknown_product_is_an_explicit_selection_error() {
    let fixture = DepsFixture::product_matrix(&[("default", &["default"])]);
    let plan = plan(&fixture);
    assert!(plan.selection_error().is_none());
    assert!(
        plan.config_for("a", Some("watch")).is_none(),
        "no configuration is invented for a product the project never declares"
    );
    let selection =
        hapx_project::config::ProductSelection::resolve(&["default".to_string()], Some("watch"));
    assert!(matches!(
        selection.error,
        Some(SelectionError::UnknownProduct { .. })
    ));
    assert!(
        selection
            .error
            .expect("an error")
            .message()
            .contains("unknown product `watch`")
    );
}

#[test]
fn duplicate_product_declarations_are_ambiguous_and_claim_no_served_config() {
    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "build-profile.json5",
        r#"{
            modules: [
                { name: "a", srcPath: "./a", targets: [ { name: "default" } ] },
                { name: "b", srcPath: "./b", targets: [ { name: "default" } ] }
            ],
            products: [ { name: "default" }, { name: "default" } ]
        }"#,
    );
    let plan = plan(&fixture);
    assert!(matches!(
        plan.selection_error(),
        Some(SelectionError::AmbiguousProduct { .. })
    ));
    assert!(plan.active_config("a").is_none());
    assert_eq!(plan.configs_of("a").count(), 1, "one config per spelling");
}

// ------------------------------------------------------------ projection (D)

#[test]
fn the_resource_projection_is_the_plan_and_not_a_second_parser() {
    let fixture = DepsFixture::two_modules_same_package("1.11.13", "1.11.11");
    let plan = plan(&fixture);
    let resources = plan.resource_dependencies();
    let a = resources.of_module("a");
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].name, "dayjs");
    assert!(
        a[0].resource_root
            .as_deref()
            .is_some_and(|root| root.ends_with("a/oh_modules/dayjs/src/main/resources")),
        "the root is module a's own copy: {:?}",
        a[0].resource_root
    );
    let b = resources.of_module("b");
    assert!(
        b[0].resource_root
            .as_deref()
            .is_some_and(|root| root.ends_with("b/oh_modules/dayjs/src/main/resources")),
        "and module b's projection is module b's copy: {:?}",
        b[0].resource_root
    );
}

fn entity_stamp(
    entity: &PackageEntityId,
    project_root: &std::path::Path,
) -> (String, Option<String>, String) {
    (
        entity.name.clone(),
        entity.version.clone(),
        entity
            .install_dir
            .strip_prefix(project_root)
            .unwrap_or(&entity.install_dir)
            .to_string_lossy()
            .to_string(),
    )
}

fn plan_project_root(plan: &DependencyPlan) -> std::path::PathBuf {
    plan.packages().project_root().to_path_buf()
}

// ------------------------------------ publication and generations (F, G)

/// The page a host test loads: one bare import, so the load scans packages.
const IMPORTING_PAGE: &str = "a/src/main/ets/uses.ets";

fn host_for(
    fixture: &DepsFixture,
) -> (
    arkts_lsp::analysis::host::AnalysisHost,
    Arc<arkts_lsp::base_db::MemLoaderIo>,
) {
    let deps = fixture.discover();
    let io = Arc::clone(deps.io());
    let host = arkts_lsp::analysis::host::AnalysisHost::with_loader_io(
        Arc::clone(deps.project()),
        Arc::new(arkts_lsp::resolution::sdk::SdkModel::empty()),
        io.clone() as Arc<dyn arkts_lsp::base_db::LoaderIo>,
    );
    // The `DiscoveredDeps` owns the temporary tree; the host and the provider
    // keep absolute paths into it, so leak the directory handle for the
    // duration of the test process (a few kilobytes, one per test).
    std::mem::forget(deps);
    (host, io)
}

#[test]
fn install_delete_and_reinstall_reach_the_facts_and_old_snapshots_keep_theirs() {
    use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        IMPORTING_PAGE,
        "import dayjs from 'dayjs';\n\nexport const stamp = dayjs;\n",
    );
    fixture.install(
        "a",
        "dayjs",
        "1.0.0",
        r#"{ name: "dayjs", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const dayjs: string;\n".to_string(),
        )],
    );
    fixture.declare("a", "dayjs", "^1.0.0");
    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let page = root.join(IMPORTING_PAGE);
    host.load_reachable(std::slice::from_ref(&page));

    let before = host.snapshot();
    let dayjs_v1 = before
        .dependency_plan()
        .resolve("a", "dayjs")
        .cloned()
        .expect("the installed package is a fact");
    assert_eq!(dayjs_v1.version.as_deref(), Some("1.0.0"));
    assert_eq!(
        before.dependency_plan().resolve("b", "dayjs"),
        None,
        "module b installs nothing"
    );
    let generation_before = before.dependency_plan().generation().clone();

    // A query over the frozen snapshot performs no provider read.
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&before);
    let _ = graph.package_entries_in(Some("a"));
    assert_eq!(
        before.provider_reads(),
        0,
        "a query resolves from the frozen plan, not the provider"
    );

    // Reinstall at a new version, reported as a change to the package's own
    // manifest — the install-layout fact the generation covers.
    let manifest = root.join("a/oh_modules/dayjs/oh-package.json5");
    io.set_text(
        &manifest,
        r#"{ name: "dayjs", version: "2.0.0", types: "index.d.ts" }"#,
    );
    io.add_file(
        root.join("a/oh_modules/dayjs/index.d.ts"),
        "export declare const dayjs: string;\n",
    );
    host.apply_watched_changes(&[WatchedChange::new(
        manifest.clone(),
        WatchedChangeKind::Changed,
    )]);

    let after = host.snapshot();
    let dayjs_v2 = after
        .dependency_plan()
        .resolve("a", "dayjs")
        .cloned()
        .expect("the reinstalled package");
    assert_eq!(dayjs_v2.version.as_deref(), Some("2.0.0"));
    assert_ne!(dayjs_v1, dayjs_v2, "a reinstall is a new entity");
    assert_ne!(
        generation_before,
        *after.dependency_plan().generation(),
        "a manifest change moves the dependency-fact generation"
    );
    // The old snapshot is untouched: it keeps its entity, its generation and
    // its answers.
    assert_eq!(
        before
            .dependency_plan()
            .resolve("a", "dayjs")
            .map(|entity| entity.version.clone()),
        Some(Some("1.0.0".to_string()))
    );
    assert_eq!(&generation_before, before.dependency_plan().generation());

    // Delete the installed directory: the fact is withdrawn.
    io.remove(root.join("a/oh_modules/dayjs/oh-package.json5"));
    io.remove(root.join("a/oh_modules/dayjs/index.d.ts"));
    io.remove(root.join("a/oh_modules/dayjs"));
    host.apply_watched_changes(&[WatchedChange::new(
        root.join("a/oh_modules/dayjs"),
        WatchedChangeKind::Deleted,
    )]);
    let deleted = host.snapshot();
    assert_eq!(
        deleted.dependency_plan().resolve("a", "dayjs"),
        None,
        "a deleted install is no longer a dependency fact"
    );
    assert_eq!(
        before
            .dependency_plan()
            .resolve("a", "dayjs")
            .map(|e| e.version.clone()),
        Some(Some("1.0.0".to_string())),
        "and the snapshot captured before the delete still answers"
    );
}

#[test]
fn an_oh_modules_directory_created_after_the_load_becomes_a_dependency_fact() {
    use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        IMPORTING_PAGE,
        "import late from 'late';\n\nexport const stamp = late;\n",
    );
    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    host.load_reachable(&[root.join(IMPORTING_PAGE)]);
    assert_eq!(
        host.snapshot().dependency_plan().resolve("a", "late"),
        None,
        "nothing is installed yet"
    );

    // The install appears after the load, exactly as ohpm would leave it: a
    // directory in the module's `oh_modules`, whose own manifest names it.
    io.add_dir(root.join("a/oh_modules/late"));
    io.add_file(
        root.join("a/oh_modules/late/oh-package.json5"),
        r#"{ name: "late", version: "3.0.0", types: "index.d.ts" }"#,
    );
    io.add_file(
        root.join("a/oh_modules/late/index.d.ts"),
        "export declare const late: string;\n",
    );
    host.apply_watched_changes(&[WatchedChange::new(
        root.join("a/oh_modules/late"),
        WatchedChangeKind::Created,
    )]);

    let entity = host
        .snapshot()
        .dependency_plan()
        .resolve("a", "late")
        .cloned()
        .expect("the appearance of the install reaches the dependency facts");
    assert!(entity.install_dir.ends_with("a/oh_modules/late"));
    assert_eq!(
        entity.version, None,
        "the package's own manifest has not been observed yet, so no version is claimed"
    );

    // Once the manifest itself is observed (what an import-surface load does
    // when it resolves the package's entry), the version is a fact.
    host.apply_watched_changes(&[WatchedChange::new(
        root.join("a/oh_modules/late/oh-package.json5"),
        WatchedChangeKind::Changed,
    )]);
    let entity = host
        .snapshot()
        .dependency_plan()
        .resolve("a", "late")
        .cloned()
        .expect("still installed");
    assert_eq!(entity.version.as_deref(), Some("3.0.0"));
}

// ------------------------------------ the resolver consumes the same plan

#[test]
fn resolution_from_each_module_lands_in_that_modules_own_copy() {
    let mut fixture = DepsFixture::two_modules_same_package("1.11.13", "1.11.11");
    for module in ["a", "b"] {
        fixture.project_file(
            &format!("{module}/src/main/ets/uses.ets"),
            "import dayjs from 'dayjs';\n\nexport const stamp = dayjs;\n",
        );
    }
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    host.load_reachable(&[root.join("a/src/main/ets/uses.ets")]);
    host.load_reachable(&[root.join("b/src/main/ets/uses.ets")]);

    let snapshot = host.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let from_a = graph
        .resolve_specifier_from(
            &root.join("a/src/main/ets/uses.ets"),
            "dayjs",
            arkts_lsp::text::TextRange::empty(0u32.into()),
        )
        .expect("module a resolves its own dayjs");
    let from_b = graph
        .resolve_specifier_from(
            &root.join("b/src/main/ets/uses.ets"),
            "dayjs",
            arkts_lsp::text::TextRange::empty(0u32.into()),
        )
        .expect("module b resolves its own dayjs");
    assert!(
        from_a.starts_with(root.join("a/oh_modules/dayjs")),
        "module a's import resolves inside module a's copy: {}",
        from_a.display()
    );
    assert!(
        from_b.starts_with(root.join("b/oh_modules/dayjs")),
        "module b's import resolves inside module b's copy: {}",
        from_b.display()
    );
    assert_ne!(from_a, from_b);

    // The catalog-facing inventory is module-scoped too: a module's completion
    // source lists its own entities, not another module's copy.
    let a_entries = graph.package_entries_in(Some("a"));
    assert_eq!(a_entries.len(), 1);
    assert_eq!(a_entries[0].0, "dayjs");
    assert!(a_entries[0].1.starts_with(root.join("a/oh_modules/dayjs")));
    assert_eq!(snapshot.provider_reads(), 0, "the query read nothing");
}

// ------------------------------------------------- deterministic load work

/// The deterministic work one dependency-fact load performs, as counters.
///
/// No wall clock is asserted: the numbers are the load's own report and the
/// provider's read log, which are reproducible. The test pins the two
/// properties the contract cares about — one bounded scan per load, and **zero**
/// provider reads for a query over the frozen plan — and prints the rest so a
/// reviewer can compare a run with the pre- code on the same fixture.
#[test]
fn a_dependency_load_is_one_bounded_scan_and_a_query_reads_nothing() {
    let mut fixture = DepsFixture::project();
    for module in ["a", "b"] {
        for index in 0..4 {
            let name = format!("pkg{index}");
            fixture.install(
                module,
                &name,
                "1.0.0",
                &format!(r#"{{ name: "{name}", version: "1.0.0", types: "index.d.ts" }}"#),
                &[(
                    "index.d.ts",
                    "export declare const value: number;\n".to_string(),
                )],
            );
            fixture.declare(module, &name, "1.0.0");
        }
        fixture.project_file(
            &format!("{module}/src/main/ets/uses.ets"),
            "import pkg0 from 'pkg0';\n\nexport const stamp = pkg0;\n",
        );
    }
    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();

    let read_kind = |path: &std::path::Path| -> &'static str {
        if path.extension().and_then(|extension| extension.to_str()) == Some("json5") {
            "manifest"
        } else if path
            .components()
            .any(|component| component.as_os_str() == "oh_modules")
        {
            "install-listing"
        } else {
            "source"
        }
    };

    let text_before = io.text_reads().len();
    let dirs_before = io.dir_reads().len();
    let project = host.preload_project();
    host.load_reachable(std::slice::from_ref(&root.join("a/src/main/ets/uses.ets")));
    host.load_reachable(std::slice::from_ref(&root.join("b/src/main/ets/uses.ets")));
    // The import surface is the load that publishes every visible package
    // entry — the surface completion and navigation read.
    let _surface = host.prepare_import_surface(&root.join("a/src/main/ets/uses.ets"));
    let cold_text: Vec<&str> = io.text_reads()[text_before..]
        .iter()
        .map(|path| read_kind(path))
        .collect();
    let cold_dirs = io.dir_reads().len() - dirs_before;
    eprintln!(
        "MEASURE cold: report files={} dirs={} provider_files={} provider_dirs={} dir_pages={} rounds={} truncated={} | text reads by kind: manifest={} install-listing={} source={} | dir reads={} | project load files={} dirs={}",
        project.report.files,
        project.report.dirs,
        project.report.provider_files,
        project.report.provider_dirs,
        project.report.provider_dir_pages,
        project.report.rounds,
        project.report.truncated,
        cold_text.iter().filter(|kind| **kind == "manifest").count(),
        cold_text
            .iter()
            .filter(|kind| **kind == "install-listing")
            .count(),
        cold_text.iter().filter(|kind| **kind == "source").count(),
        cold_dirs,
        project.report.files,
        project.report.dirs,
    );

    let snapshot = host.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    for module in ["a", "b"] {
        let entries = graph.package_entries_in(Some(module));
        assert_eq!(
            entries.len(),
            4,
            "module {module} lists its own four packages"
        );
        for (name, _) in entries {
            assert!(
                graph
                    .resolve_specifier_from(
                        &root.join(format!("{module}/src/main/ets/uses.ets")),
                        &name,
                        arkts_lsp::text::TextRange::empty(0u32.into()),
                    )
                    .is_some(),
                "module {module} resolves {name}"
            );
        }
    }
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a query over the plan reads nothing"
    );

    // One incremental manifest change: one listing/text read pair, no scan of
    // the whole project.
    let text_before = io.text_reads().len();
    let dirs_before = io.dir_reads().len();
    io.set_text(
        root.join("a/oh_modules/pkg0/oh-package.json5"),
        r#"{ name: "pkg0", version: "1.0.1", types: "index.d.ts" }"#,
    );
    host.apply_watched_changes(&[arkts_lsp::analysis::host::WatchedChange::new(
        root.join("a/oh_modules/pkg0/oh-package.json5"),
        arkts_lsp::analysis::host::WatchedChangeKind::Changed,
    )]);
    eprintln!(
        "MEASURE incremental manifest change: text reads={} dir reads={}",
        io.text_reads().len() - text_before,
        io.dir_reads().len() - dirs_before
    );
    assert_eq!(
        host.snapshot()
            .dependency_plan()
            .resolve("a", "pkg0")
            .and_then(|entity| entity.version.clone()),
        Some("1.0.1".to_string())
    );
}

// ------------------------------------- shared ohpm grammar

#[test]
fn container_layouts_are_classified_by_the_shared_grammar() {
    let mut fixture = DepsFixture::project();
    // A real unscoped install container (`dayjs@1.11.13`) at the module root.
    fixture.project_file(
        "a/oh_modules/dayjs@1.11.13/oh-package.json5",
        r#"{ name: "dayjs", version: "1.11.13", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "a/oh_modules/dayjs@1.11.13/index.d.ts",
        "export declare const dayjs: string;\n",
    );
    // A scoped store container (`@scope+pkg@1.0.0`).
    fixture.project_file(
        "a/oh_modules/@scope+pkg@1.0.0/oh_modules/@scope/pkg/oh-package.json5",
        r#"{ name: "@scope/pkg", version: "1.0.0", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "a/oh_modules/@scope+pkg@1.0.0/oh_modules/@scope/pkg/index.d.ts",
        "export declare const pkg: number;\n",
    );
    // A versioned container *inside* a scope directory (`@other/thing@2.0.0`).
    fixture.project_file(
        "a/oh_modules/@other/thing@2.0.0/oh-package.json5",
        r#"{ name: "@other/thing", version: "2.0.0", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "a/oh_modules/@other/thing@2.0.0/index.d.ts",
        "export declare const thing: number;\n",
    );
    fixture.declare("a", "dayjs", "1.11.13");
    fixture.declare("a", "@scope/pkg", "1.0.0");
    fixture.declare("a", "@other/thing", "2.0.0");
    let plan = plan(&fixture);

    let dayjs = plan
        .resolve("a", "dayjs")
        .expect("`dayjs@1.11.13` is `dayjs`");
    assert_eq!(dayjs.version.as_deref(), Some("1.11.13"));
    assert!(dayjs.install_dir.ends_with("dayjs@1.11.13"));
    assert_eq!(
        plan.resolve("a", "dayjs@1.11.13"),
        None,
        "the container spelling is not a package name"
    );

    let scoped = plan
        .resolve("a", "@scope/pkg")
        .expect("the scoped container");
    assert_eq!(scoped.version.as_deref(), Some("1.0.0"));
    assert!(
        scoped
            .install_dir
            .ends_with("@scope+pkg@1.0.0/oh_modules/@scope/pkg")
    );

    let nested_container = plan
        .resolve("a", "@other/thing")
        .expect("a versioned child inside a scope");
    assert_eq!(nested_container.version.as_deref(), Some("2.0.0"));
    assert_eq!(
        plan.resolve("a", "@other/thing@2.0.0"),
        None,
        "a scoped container child is not a package name"
    );
}

#[test]
fn the_oh_modules_default_directory_is_not_a_package() {
    let mut fixture = DepsFixture::project();
    // Even a directory that *looks* like a package must not be one.
    fixture.project_file(
        "a/oh_modules/default/oh-package.json5",
        r#"{ name: "default", version: "9.9.9", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "a/oh_modules/default/index.d.ts",
        "export declare const legacy: number;\n",
    );
    let plan = plan(&fixture);
    assert_eq!(
        plan.resolve("a", "default"),
        None,
        "`oh_modules/default` is the variant root, never a package"
    );
    assert!(
        plan.visible_packages("a")
            .iter()
            .all(|entity| entity.name != "default")
    );
}

// ------------------------------- package-context hoisting

#[test]
fn a_package_context_never_borrows_another_modules_copy() {
    let mut fixture = DepsFixture::project();
    // `top` lives in module a and declares `lib`; `lib` is installed only in b.
    fixture.install(
        "a",
        "top",
        "1.0.0",
        r#"{ name: "top", version: "1.0.0", types: "index.d.ts", dependencies: { lib: "1.0.0" } }"#,
        &[(
            "index.d.ts",
            "export declare const top: number;\n".to_string(),
        )],
    );
    fixture.install(
        "b",
        "lib",
        "1.0.0",
        r#"{ name: "lib", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const lib: number;\n".to_string(),
        )],
    );
    // `top` is module a's declared direct dependency: only a declared package
    // has a context in the bounded plan.
    fixture.declare("a", "top", "1.0.0");
    let unhoisted = plan(&fixture);
    let top = unhoisted.resolve("a", "top").expect("top");
    let edge = &unhoisted.package_context(top)[0];
    assert_eq!(
        edge.target,
        DependencyTarget::Unplaced,
        "module b's copy is not a hoisting source for module a's package"
    );

    // The project-root install *is* the global hoisting namespace.
    let mut fixture = DepsFixture::project();
    fixture.install(
        "a",
        "top",
        "1.0.0",
        r#"{ name: "top", version: "1.0.0", types: "index.d.ts", dependencies: { lib: "1.0.0" } }"#,
        &[(
            "index.d.ts",
            "export declare const top: number;\n".to_string(),
        )],
    );
    fixture.declare("a", "top", "1.0.0");
    fixture.project_file(
        "oh_modules/lib/oh-package.json5",
        r#"{ name: "lib", version: "1.0.0", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "oh_modules/lib/index.d.ts",
        "export declare const lib: number;\n",
    );
    let hoisted = plan(&fixture);
    let top = hoisted.resolve("a", "top").expect("top");
    match &hoisted.package_context(top)[0].target {
        DependencyTarget::Package(entity) => {
            assert!(
                entity
                    .install_dir
                    .starts_with(hoisted.packages().project_root())
            );
        }
        other => panic!("the project-root copy is the hoisted answer: {other:?}"),
    }
}

// ------------------------- declared spelling and depth-2 contexts

#[test]
fn a_module_dependency_retains_the_written_spelling() {
    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "build-profile.json5",
        r#"{
            modules: [
                { name: "a", srcPath: "./a", targets: [ { name: "default" } ],
                  dependencies: [ { srcPath: "./b" } ] },
                { name: "b", srcPath: "./b", targets: [ { name: "default" } ] }
            ],
            products: [ { name: "default" } ]
        }"#,
    );
    let plan = plan(&fixture);
    let edge = plan
        .direct("a")
        .iter()
        .find(|edge| edge.declared.kind == hapx_project::dependency::DependencyKind::Module)
        .expect("the HSP edge");
    assert_eq!(edge.declared.name, "b", "the resolved identity");
    assert_eq!(
        edge.declared.spelling, "./b",
        "the spelling is what the manifest wrote, not the resolved name"
    );
}

#[test]
fn a_depth_two_package_chain_has_contexts_and_manifest_versions() {
    let mut fixture = DepsFixture::project();
    fixture.install(
        "a",
        "top",
        "1.0.0",
        r#"{ name: "top", version: "1.0.0", types: "index.d.ts", dependencies: { inner: "2.0.0" } }"#,
        &[("index.d.ts", "export declare const top: number;\n".to_string())],
    );
    fixture.declare("a", "top", "1.0.0");
    fixture.project_file(
        "a/oh_modules/top/oh_modules/inner/oh-package.json5",
        r#"{ name: "inner", version: "2.0.0", types: "index.d.ts", dependencies: { deepest: "3.0.0" } }"#,
    );
    fixture.project_file(
        "a/oh_modules/top/oh_modules/inner/index.d.ts",
        "export declare const inner: number;\n",
    );
    fixture.project_file(
        "a/oh_modules/top/oh_modules/inner/oh_modules/deepest/oh-package.json5",
        r#"{ name: "deepest", version: "3.0.0", types: "index.d.ts" }"#,
    );
    fixture.project_file(
        "a/oh_modules/top/oh_modules/inner/oh_modules/deepest/index.d.ts",
        "export declare const deepest: number;\n",
    );
    let plan = plan(&fixture);
    let top = plan.resolve("a", "top").expect("top");
    let inner = match &plan.package_context(top)[0].target {
        DependencyTarget::Package(entity) => entity.clone(),
        other => panic!("inner is nested under top: {other:?}"),
    };
    assert_eq!(inner.version.as_deref(), Some("2.0.0"));
    let deepest = match &plan.package_context(&inner)[0].target {
        DependencyTarget::Package(entity) => entity.clone(),
        other => panic!("deepest is nested under inner: {other:?}"),
    };
    assert_eq!(deepest.version.as_deref(), Some("3.0.0"));
    assert!(plan.package_context(&deepest).is_empty());
}

// ------------------------- entry-error facts and diagnostics

#[test]
fn a_corrupt_package_manifest_is_an_entry_fact_and_a_named_diagnostic() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::features::diagnostics::stages;
    use arkts_lsp::text::path_to_uri;
    use hapx_project::package::EntryError;

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "a/oh_modules/broken/oh-package.json5",
        "{ main: \"unterminated }",
    );
    fixture.project_file("a/oh_modules/broken/index.ets", "export const x = 1;\n");
    fixture.declare("a", "broken", "1.0.0");
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import { x } from 'broken';\n\nexport const y = x;\n",
    );

    let deps = fixture.discover();
    let view = deps.view();
    let dir = deps.path("a/oh_modules/broken");
    let error = package_entry_result_in(&view, &dir).expect_err("a corrupt manifest");
    assert!(
        matches!(error, EntryError::Corrupt { .. }),
        "a present-but-unreadable manifest is Corrupt, not the index ladder: {error:?}"
    );
    drop(view);
    drop(deps);

    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    host.load_reachable(std::slice::from_ref(&root.join("a/src/main/ets/uses.ets")));
    let snapshot = host.snapshot();
    let page = root.join("a/src/main/ets/uses.ets");
    let uri = path_to_uri(&page);
    let config = snapshot.parse_config_for_uri(&uri).expect("parse config");
    let text = snapshot.text_for_path(&page).expect("published text");
    let parsed = arkts_lsp::syntax::parse_with_config(&text, config);
    let diagnostics = stages::resolution_diagnostics(&snapshot, &uri, &parsed.module);
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionPackageEntryUnusable)
        .expect("the found-but-entryless package is diagnosed, not silently accepted");
    assert!(
        diagnostic.message.contains("oh-package.json5"),
        "the message names the unreadable manifest: {}",
        diagnostic.message
    );
    let _ = io;
}

#[test]
fn an_escaping_types_entry_is_an_entry_fact_and_a_named_diagnostic() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::features::diagnostics::stages;
    use arkts_lsp::text::path_to_uri;
    use hapx_project::package::EntryError;

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "a/oh_modules/escaping/oh-package.json5",
        r#"{ name: "escaping", version: "1.0.0", types: "../outside.d.ets" }"#,
    );
    fixture.project_file(
        "a/oh_modules/outside.d.ets",
        "export declare const x: number;\n",
    );
    fixture.declare("a", "escaping", "1.0.0");
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import { x } from 'escaping';\n\nexport const y = x;\n",
    );

    let deps = fixture.discover();
    let view = deps.view();
    let dir = deps.path("a/oh_modules/escaping");
    let error = package_entry_result_in(&view, &dir).expect_err("an escaping entry");
    assert!(
        matches!(error, EntryError::EscapesPackage { field: "types", .. }),
        "the declared field is named: {error:?}"
    );
    drop(view);
    drop(deps);

    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    host.load_reachable(std::slice::from_ref(&root.join("a/src/main/ets/uses.ets")));
    let snapshot = host.snapshot();
    let page = root.join("a/src/main/ets/uses.ets");
    let uri = path_to_uri(&page);
    let config = snapshot.parse_config_for_uri(&uri).expect("parse config");
    let text = snapshot.text_for_path(&page).expect("published text");
    let parsed = arkts_lsp::syntax::parse_with_config(&text, config);
    let diagnostics = stages::resolution_diagnostics(&snapshot, &uri, &parsed.module);
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionPackageEntryUnusable)
        .expect("the escaping entry is diagnosed");
    assert!(
        diagnostic.message.contains("escapes the package directory"),
        "the message names the escape: {}",
        diagnostic.message
    );
    let _ = io;
}

// --------------------------- symlinked install forwarding

/// A package installed as a **directory symlink** (the real ohpm shape) must
/// forward its own relative barrels: the loader and the module graph resolve a
/// file inside an installed package through the index that owns that package,
/// not through the importing module's index.
#[cfg(unix)]
#[test]
fn a_symlinked_install_forwards_relative_barrels_through_the_owning_index() {
    use arkts_lsp::analysis::module_graph::ModuleGraph;
    use arkts_lsp::text::TextRange;

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "common/oh-package.json5",
        r#"{ name: "@ohos/common", version: "1.0.0", main: "Index.ets" }"#,
    );
    fixture.project_file(
        "common/Index.ets",
        "export * from './src/main/ets/BaseState';\n",
    );
    fixture.project_file(
        "common/src/main/ets/BaseState.ets",
        "export class BaseState { value: number = 1; }\n",
    );
    let page = "a/src/main/ets/uses.ets";
    fixture.project_file(
        page,
        "import { BaseState } from '@ohos/common';\n\nexport const state = new BaseState();\n",
    );

    let materialized = fixture.materialize().expect("materialize the fixture");
    let scope = materialized.path("a/oh_modules/@ohos");
    std::fs::create_dir_all(&scope).expect("the scope directory");
    std::os::unix::fs::symlink("../../../common", scope.join("common"))
        .expect("install @ohos/common as a directory symlink");

    let project = arkts_lsp::project::model::ProjectModel::discover(materialized.project_root())
        .expect("the fixture is a valid project");
    let io = materialized.mem_io();
    let root = materialized.project_root().to_path_buf();
    let mut host = arkts_lsp::analysis::host::AnalysisHost::with_loader_io(
        Arc::new(project),
        Arc::new(arkts_lsp::resolution::sdk::SdkModel::empty()),
        io,
    );
    host.preload_project();
    host.load_reachable(std::slice::from_ref(&root.join(page)));
    host.prepare_import_surface(&root.join(page));

    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let entry = root.join("a/oh_modules/@ohos/common/Index.ets");
    let target = graph
        .resolve_specifier_from(
            &entry,
            "./src/main/ets/BaseState",
            TextRange::empty(0u32.into()),
        )
        .expect("the installed barrel forwards through the package's own index");
    assert!(
        target.ends_with("a/oh_modules/@ohos/common/src/main/ets/BaseState.ets"),
        "the target stays inside the installed copy: {}",
        target.display()
    );
    assert!(
        snapshot.inputs().is_published_file(&target),
        "the load published the forwarded declaration"
    );
}

/// The real ohpm HAR layout links a module's `oh_modules/<name>` to a package
/// nested below the project-root `.ohpm` store. Navigation must publish and
/// follow that lexical install path instead of falling back to the import
/// binding merely because the files also exist under the store's canonical
/// path.
#[cfg(unix)]
#[test]
fn a_module_symlink_into_the_project_ohpm_store_resolves_its_package_symbol() {
    use arkts_lsp::analysis::module_graph::ModuleGraph;
    use arkts_lsp::features::definition::definitions;
    use arkts_lsp::text::{Document, path_to_uri};
    use arkts_lsp_test_support::coords::{offset_of, position_at};

    const STORE: &str = "oh_modules/.ohpm/image_operation@hash/oh_modules/image_operation";
    const PAGE: &str = "a/src/main/ets/pages/Index.ets";
    const SOURCE: &str = "import { cropImage } from 'image_operation';\n\
                          export const result = cropImage('source');\n";

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        &format!("{STORE}/oh-package.json5"),
        r#"{ name: "image_operation", version: "1.0.0", types: "Index.d.ets" }"#,
    );
    fixture.project_file(
        &format!("{STORE}/Index.d.ets"),
        "export { cropImage } from './src/main/ets/edit/Index';\n",
    );
    fixture.project_file(
        &format!("{STORE}/src/main/ets/edit/Index.d.ets"),
        "export declare function cropImage(source: string): string;\n",
    );
    fixture.project_file(PAGE, SOURCE);
    fixture.declare("a", "image_operation", "file:./har/image_operation.har");

    let materialized = fixture.materialize().expect("materialize the fixture");
    let install = materialized.path("a/oh_modules/image_operation");
    std::os::unix::fs::symlink(
        "../../oh_modules/.ohpm/image_operation@hash/oh_modules/image_operation",
        &install,
    )
    .expect("install image_operation through the project store");
    let project = arkts_lsp::project::model::ProjectModel::discover(materialized.project_root())
        .expect("the fixture is a valid project");
    let io = materialized.mem_io();
    let root = materialized.project_root().to_path_buf();
    let mut host = arkts_lsp::analysis::host::AnalysisHost::with_loader_io(
        Arc::new(project),
        Arc::new(arkts_lsp::resolution::sdk::SdkModel::empty()),
        io,
    );
    host.preload_project();
    let page = root.join(PAGE);
    host.load_reachable(std::slice::from_ref(&page));
    host.prepare_import_surface(&page);
    host.open(Document::from_path(path_to_uri(&page), &page, 1, SOURCE));

    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let file = graph.load(&page).expect("the page is published");
    let binding = file
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "cropImage")
        .expect("the named import binding");
    let resolved = graph
        .resolve_binding(&file, binding)
        .expect("the symlinked package binding resolves");
    assert!(
        resolved
            .path
            .ends_with("image_operation/src/main/ets/edit/Index.d.ets"),
        "the resolving path stays inside the installed package: {}",
        resolved.path.display()
    );

    let at = offset_of(SOURCE, "cropImage", 1) + 2;
    let locations = definitions(&snapshot, &path_to_uri(&page), position_at(SOURCE, at));
    assert_eq!(locations.len(), 1);
    assert_ne!(locations[0].uri.as_str(), path_to_uri(&page));
    assert!(
        locations[0]
            .uri
            .as_str()
            .contains("/oh_modules/image_operation/src/main/ets/edit/Index.d.ets")
    );
}

// ------------------------ the declared import surface

/// The declared surface is the **offer** set: module declarations ∪ project-root
/// declarations ∪ lock-only names, minus a name reachable only through another
/// package's context (a transitive package is analysable inside its owner and
/// never offered as a module specifier).
#[test]
fn the_declared_surface_excludes_transitives_but_keeps_declared_and_missing_names() {
    let mut fixture = DepsFixture::transitive_package();
    fixture.install(
        "a",
        "unused",
        "1.0.0",
        r#"{ name: "unused", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const unused_api: number;\n".to_string(),
        )],
    );
    fixture.declare("a", "unused", "1.0.0");
    fixture.declare("a", "ghost", "1.0.0");
    fixture.project_file(
        "oh-package.json5",
        r#"{ name: "@app/root", devDependencies: { "@ohos/hypium": "1.0.0" } }"#,
    );
    let plan = plan(&fixture);
    let surface = plan.declared_surface("a");
    assert!(surface.manifest_published, "a's manifest was published");
    assert!(surface.contains("top"), "declared direct package");
    assert!(
        surface.contains("unused"),
        "declared, installed and never imported: still offered"
    );
    assert!(
        surface.contains("ghost"),
        "declared but not installed stays a declared name (offered, marked)"
    );
    assert!(
        surface.contains("@ohos/hypium"),
        "the project-root declaration is importable from every module"
    );
    assert!(
        surface.from_root.contains("@ohos/hypium"),
        "the root declaration keeps its provenance"
    );
    assert!(
        !surface.contains("inner"),
        "a transitive package is not a module specifier"
    );
    assert!(surface.is_unresolved("ghost"), "declared, not installed");
    assert!(
        surface.is_unresolved("@ohos/hypium"),
        "root-declared but not installed is still an explicit miss"
    );
}

/// A bare import written **inside** an installed package resolves through that
/// package's own roots and is not a module-source specifier.
#[test]
fn a_package_internal_dependency_resolves_in_its_own_context_only() {
    use arkts_lsp::analysis::module_graph::ModuleGraph;
    use arkts_lsp::text::TextRange;

    let mut fixture = DepsFixture::transitive_package();
    fixture.project_file(
        "a/oh_modules/top/Use.ets",
        "export { inner_api } from 'inner';\n",
    );
    fixture.project_file("a/src/main/ets/uses.ets", "export const own = 1;\n");
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    host.load_reachable(std::slice::from_ref(&root.join("a/oh_modules/top/Use.ets")));
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let inside = graph
        .resolve_specifier_from(
            &root.join("a/oh_modules/top/Use.ets"),
            "inner",
            TextRange::empty(0u32.into()),
        )
        .expect("the package resolves its own nested dependency");
    assert!(
        inside.ends_with("a/oh_modules/top/oh_modules/inner/index.d.ts"),
        "the target is in the package's own context: {}",
        inside.display()
    );

    assert_eq!(
        graph.resolve_specifier_from(
            &root.join("a/src/main/ets/uses.ets"),
            "inner",
            TextRange::empty(0u32.into()),
        ),
        None,
        "a transitive package is not importable from module source"
    );
    // The plan nonetheless knows the context, so the answer is a stated fact,
    // not an accidental absence.
    let top = snapshot
        .dependency_plan()
        .resolve("a", "top")
        .expect("top is installed");
    assert!(
        !snapshot.dependency_plan().package_context(top).is_empty(),
        "the owning package's context holds its nested dependency"
    );
}

/// An undeclared, installed import still navigates (the reference resolves by
/// installation) and gets the explicit dependency diagnostic.
#[test]
fn an_undeclared_import_is_diagnosed_while_navigation_stays() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::analysis::module_graph::ModuleGraph;
    use arkts_lsp::features::diagnostics::stages;
    use arkts_lsp::text::{TextRange, path_to_uri};

    let mut fixture = DepsFixture::project();
    fixture.install(
        "a",
        "stray",
        "1.0.0",
        r#"{ name: "stray", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const stray_api: number;\n".to_string(),
        )],
    );
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import { stray_api } from 'stray';\n\nexport const y = stray_api;\n",
    );
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let snapshot = host.snapshot();
    let page = root.join("a/src/main/ets/uses.ets");

    // Navigation: the installed package is resolvable.
    let graph = ModuleGraph::new(&snapshot);
    let target = graph
        .resolve_specifier_from(&page, "stray", TextRange::empty(0u32.into()))
        .expect("installation-keyed resolution keeps navigation");
    assert!(target.ends_with("a/oh_modules/stray/index.d.ts"));

    let uri = path_to_uri(&page);
    let config = snapshot.parse_config_for_uri(&uri).expect("parse config");
    let text = snapshot.text_for_path(&page).expect("published text");
    let parsed = arkts_lsp::syntax::parse_with_config(&text, config);
    let diagnostics = stages::resolution_diagnostics(&snapshot, &uri, &parsed.module);
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionUndeclaredDependency)
        .expect("an installed but undeclared import is a dependency diagnostic");
    assert!(
        diagnostic
            .message
            .contains("module 'stray' is not declared in a/oh-package.json5"),
        "the message names the module and its manifest: {}",
        diagnostic.message
    );
    assert_eq!(diagnostic.range, parsed.module.items[0].range);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the diagnostic stage answers from the frozen inputs"
    );
}

/// A declared name with no installed entity is an explicit miss — no fabricated
/// symbol, no fallback to another module's copy.
#[test]
fn a_declared_but_uninstalled_import_is_an_explicit_miss() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::analysis::module_graph::ModuleGraph;
    use arkts_lsp::features::diagnostics::stages;
    use arkts_lsp::text::{TextRange, path_to_uri};

    let mut fixture = DepsFixture::project();
    fixture.declare("a", "ghost", "1.0.0");
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import { ghost_api } from 'ghost';\n\nexport const y = ghost_api;\n",
    );
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let snapshot = host.snapshot();
    let page = root.join("a/src/main/ets/uses.ets");

    assert_eq!(
        ModuleGraph::new(&snapshot).resolve_specifier_from(
            &page,
            "ghost",
            TextRange::empty(0u32.into())
        ),
        None,
        "no symbol is fabricated for a declared-but-uninstalled package"
    );

    let uri = path_to_uri(&page);
    let config = snapshot.parse_config_for_uri(&uri).expect("parse config");
    let text = snapshot.text_for_path(&page).expect("published text");
    let parsed = arkts_lsp::syntax::parse_with_config(&text, config);
    let diagnostics = stages::resolution_diagnostics(&snapshot, &uri, &parsed.module);
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionDependencyNotInstalled)
        .expect("the explicit miss is a diagnostic");
    assert!(
        diagnostic
            .message
            .contains("declared in a/oh-package.json5")
            && diagnostic.message.contains("not installed"),
        "the message states both facts: {}",
        diagnostic.message
    );
}

/// An incomplete load whose module manifest was **not** published must not turn
/// "not observed" into "not declared" (the fallback mirrored).
#[test]
fn an_unpublished_manifest_does_not_produce_false_undeclared_diagnostics() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::features::diagnostics::stages;
    use arkts_lsp::text::path_to_uri;

    let mut fixture = DepsFixture::project();
    fixture.remove_file("a/oh-package.json5");
    fixture.install(
        "a",
        "stray",
        "1.0.0",
        r#"{ name: "stray", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const stray_api: number;\n".to_string(),
        )],
    );
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import { stray_api } from 'stray';\n\nexport const y = stray_api;\n",
    );
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let snapshot = host.snapshot();
    assert!(
        !snapshot
            .dependency_plan()
            .declared_surface("a")
            .manifest_published,
        "the fixture really has no published a/oh-package.json5"
    );
    let page = root.join("a/src/main/ets/uses.ets");
    let uri = path_to_uri(&page);
    let config = snapshot.parse_config_for_uri(&uri).expect("parse config");
    let text = snapshot.text_for_path(&page).expect("published text");
    let parsed = arkts_lsp::syntax::parse_with_config(&text, config);
    let diagnostics = stages::resolution_diagnostics(&snapshot, &uri, &parsed.module);
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::ResolutionUndeclaredDependency),
        "an incomplete load must not claim the import is undeclared: {diagnostics:?}"
    );
}

/// The dayjs shape: `types` (declaration) wins over the `.js` runtime, and a
/// default import resolves through `export = dayjs`.
#[test]
fn a_dayjs_shaped_package_resolves_its_default_binding_through_the_export_assignment() {
    use arkts_lsp::analysis::module_graph::ModuleGraph;

    let mut fixture = DepsFixture::dayjs_shape();
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import dayjs from 'dayjs';\n\nexport const stamp = dayjs;\n",
    );
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    host.prepare_import_surface(&root.join("a/src/main/ets/uses.ets"));
    let snapshot = host.snapshot();

    let entity = snapshot
        .dependency_plan()
        .resolve("a", "dayjs")
        .expect("the declared package");
    let entry = package_entry_result_in(&snapshot.input_view(), &entity.install_dir)
        .expect("the types entry resolves");
    assert_eq!(entry.rule, EntryRule::Types);
    assert!(entry.analysis.ends_with("a/oh_modules/dayjs/index.d.ts"));
    assert!(
        entry
            .runtime
            .as_deref()
            .is_some_and(|runtime| runtime.ends_with("a/oh_modules/dayjs/dayjs.min.js")),
        "the runtime entry stays a separate fact: {:?}",
        entry.runtime
    );

    let graph = ModuleGraph::new(&snapshot);
    let page = root.join("a/src/main/ets/uses.ets");
    let file = graph.load(&page).expect("the page is published");
    let binding = file
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "dayjs")
        .expect("the default import binding");
    let resolved = graph
        .resolve_binding(&file, binding)
        .expect("the default binding resolves to the export assignment");
    assert!(resolved.path.ends_with("a/oh_modules/dayjs/index.d.ts"));
    assert_eq!(resolved.name.as_deref(), Some("dayjs"));
    let declaration_text = &resolved.file.document.text()
        [usize::from(resolved.name_range.start())..usize::from(resolved.name_range.end())];
    assert_eq!(declaration_text, "dayjs");
}

/// The `image_operation` HAR shape: `types: Index.d.ets`, no `main`, three
/// re-exported symbols. Entry selection, navigation per symbol, and the offer
/// are all asserted — "no module-not-found" alone is not acceptance.
#[test]
fn an_image_operation_shaped_types_har_resolves_all_three_symbols() {
    use arkts_lsp::analysis::module_graph::ModuleGraph;

    let mut fixture = DepsFixture::image_operation_har();
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import { cropImage, getPixelMapByUri, joinImages } from 'image_operation';\n\
         export const all = [cropImage, getPixelMapByUri, joinImages];\n",
    );
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    host.prepare_import_surface(&root.join("a/src/main/ets/uses.ets"));
    let snapshot = host.snapshot();

    let entity = snapshot
        .dependency_plan()
        .resolve("a", "image_operation")
        .expect("the declared HAR is installed");
    let entry = package_entry_result_in(&snapshot.input_view(), &entity.install_dir)
        .expect("the types entry resolves");
    assert_eq!(entry.rule, EntryRule::Types);
    assert!(entry.analysis.ends_with("image_operation/Index.d.ets"));
    assert_eq!(entry.runtime, None, "a types-only HAR has no runtime entry");

    let graph = ModuleGraph::new(&snapshot);
    let page = root.join("a/src/main/ets/uses.ets");
    let file = graph.load(&page).expect("the page is published");
    let mut resolved = Vec::new();
    for binding in &file.tree.imports {
        let target = graph
            .resolve_binding(&file, binding)
            .unwrap_or_else(|| panic!("{} resolves", binding.binding));
        resolved.push((
            binding.binding.clone(),
            target
                .path
                .strip_prefix(&root)
                .unwrap_or(&target.path)
                .to_string_lossy()
                .replace('\\', "/")
                .to_string(),
        ));
    }
    resolved.sort();
    assert_eq!(
        resolved,
        vec![
            (
                "cropImage".to_string(),
                "a/oh_modules/image_operation/src/main/ets/edit/Index.d.ets".to_string()
            ),
            (
                "getPixelMapByUri".to_string(),
                "a/oh_modules/image_operation/src/main/ets/readAndWrite/Index.d.ets".to_string()
            ),
            (
                "joinImages".to_string(),
                "a/oh_modules/image_operation/src/main/ets/edit/JoinImages.d.ets".to_string()
            ),
        ]
    );
    // The offer: one entry under the declared name.
    let entries = graph.package_entries_in(Some("a"));
    assert_eq!(
        entries
            .iter()
            .filter(|(name, _)| name == "image_operation")
            .count(),
        1
    );

    // Definition, hover and named-clause completion share that navigation core.
    let source = "import { cropImage, getPixelMapByUri, joinImages } from 'image_operation';\n\
                  export const all = [cropImage, getPixelMapByUri, joinImages];\n";
    let mut host = host;
    host.open(arkts_lsp::text::Document::from_path(
        arkts_lsp::text::path_to_uri(&page),
        &page,
        1,
        source,
    ));
    let snapshot = host.snapshot();
    let uri = arkts_lsp::text::path_to_uri(&page);
    for name in ["cropImage", "getPixelMapByUri", "joinImages"] {
        let offset = arkts_lsp_test_support::coords::offset_of(source, name, 1) + name.len() - 1;
        let position = arkts_lsp_test_support::coords::position_at(source, offset);
        let locations = arkts_lsp::features::definition::definitions(&snapshot, &uri, position);
        assert_eq!(locations.len(), 1, "definition for {name}: {locations:?}");
        assert!(
            locations[0]
                .uri
                .as_str()
                .contains("image_operation/src/main/ets"),
            "{name} navigates into the owning package: {}",
            locations[0].uri.as_str()
        );
        let hover = arkts_lsp::features::hover::hover(&snapshot, &uri, position)
            .unwrap_or_else(|| panic!("hover for {name}"));
        let text = match hover.contents {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => panic!("markdown hover for {name}: {other:?}"),
        };
        assert!(text.contains(name), "hover names {name}: {text}");
    }

    // The named-clause completion lists the package's exports from the written
    // specifier (the clause is explicit; only *offers* are declaration-gated).
    let clause = "import { crop } from 'image_operation';\n";
    let mut host2 = host;
    host2.open(arkts_lsp::text::Document::from_path(
        arkts_lsp::text::path_to_uri(&page),
        &page,
        2,
        clause,
    ));
    let snapshot = host2.snapshot();
    let uri = arkts_lsp::text::path_to_uri(&page);
    let offset = arkts_lsp_test_support::coords::offset_of(clause, "crop", 0) + 4;
    let position = arkts_lsp_test_support::coords::position_at(clause, offset);
    let items = arkts_lsp::features::completion::completion(&snapshot, &uri, position);
    assert!(
        items
            .iter()
            .any(|item| label_head(&item.label) == "cropImage"),
        "the clause offers the package's export: {:?}",
        items.iter().map(|item| &item.label).collect::<Vec<_>>()
    );
}

/// Install, delete and reinstall move the surface attempt: a
/// new dependency generation withdraws the "already attempted" fact so the next
/// demand loads the new entries, and a delete restores the miss.
#[test]
fn a_dependency_generation_move_rearms_the_import_surface_attempt() {
    use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        IMPORTING_PAGE,
        "import dayjs from 'dayjs';\n\nexport const stamp = dayjs;\n",
    );
    fixture.install(
        "a",
        "dayjs",
        "1.0.0",
        r#"{ name: "dayjs", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const dayjs: string;\n".to_string(),
        )],
    );
    fixture.declare("a", "dayjs", "^1.0.0");
    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let page = root.join(IMPORTING_PAGE);
    host.load_reachable(std::slice::from_ref(&page));
    host.prepare_import_surface(&page);
    assert!(
        host.import_surface_attempted(),
        "the one surface attempt ran"
    );
    let generation = host.snapshot().dependency_plan().generation().clone();

    // A reinstall at a new version moves the generation and re-arms the attempt.
    let manifest = root.join("a/oh_modules/dayjs/oh-package.json5");
    io.set_text(
        &manifest,
        r#"{ name: "dayjs", version: "2.0.0", types: "index.d.ts" }"#,
    );
    host.apply_watched_changes(&[WatchedChange::new(
        manifest.clone(),
        WatchedChangeKind::Changed,
    )]);
    assert_ne!(
        generation,
        *host.snapshot().dependency_plan().generation(),
        "the reinstall moved the dependency generation"
    );
    assert!(
        !host.import_surface_attempted(),
        "a dependency-generation move re-arms the surface attempt"
    );
    assert_eq!(
        host.snapshot()
            .dependency_plan()
            .resolve("a", "dayjs")
            .and_then(|entity| entity.version.clone()),
        Some("2.0.0".to_string())
    );

    // The next demand loads again and records the new generation; a source
    // change alone does not re-arm it.
    host.prepare_import_surface(&page);
    assert!(host.import_surface_attempted());
    let after_load = host.snapshot().dependency_plan().generation().clone();
    host.apply_watched_changes(&[WatchedChange::new(page.clone(), WatchedChangeKind::Changed)]);
    assert!(host.import_surface_attempted());
    assert_eq!(after_load, *host.snapshot().dependency_plan().generation());
}

/// The load-plan measurement: an installed package that no active
/// declaration and no import needs is probed only as metadata, never read as
/// source; a declared-but-unimported package's entry **is** read (the whole
/// point: declared ⇒ completable); and every query afterwards reads nothing.
#[test]
fn an_unneeded_install_is_never_read_as_source_by_the_surface_load() {
    let mut fixture = DepsFixture::project();
    fixture.project_file(
        IMPORTING_PAGE,
        "import { used_api } from 'used';\n\nexport const y = used_api;\n",
    );
    for (name, symbol) in [
        ("used", "used_api"),
        ("unused", "unused_api"),
        ("stray", "stray_api"),
    ] {
        fixture.install(
            "a",
            name,
            "1.0.0",
            &format!(r#"{{ name: "{name}", version: "1.0.0", types: "index.d.ts" }}"#),
            &[(
                "index.d.ts",
                format!("export declare const {symbol}: number;\n"),
            )],
        );
    }
    fixture.declare("a", "used", "1.0.0");
    fixture.declare("a", "unused", "1.0.0");
    // `stray` is installed and declared by nobody.
    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let text_before = io.text_reads().len();
    let _ = host.prepare_import_surface(&root.join(IMPORTING_PAGE));
    let reads: Vec<PathBuf> = io.text_reads()[text_before..].to_vec();

    let is_manifest = |path: &PathBuf| {
        path.file_name().and_then(|name| name.to_str()) == Some("oh-package.json5")
    };
    let reads_of = |path: &str| {
        reads
            .iter()
            .filter(|read| read.starts_with(root.join(path)))
            .collect::<Vec<_>>()
    };
    assert!(
        reads_of("a/oh_modules/stray").is_empty(),
        "a stray package contributes neither a source read nor a manifest read: {:?}",
        reads_of("a/oh_modules/stray")
    );
    assert!(
        reads_of("a/oh_modules/stray")
            .iter()
            .all(|read| !is_manifest(read)),
        "no package-manifest read for an unneeded install"
    );
    assert!(
        reads_of("a/oh_modules/unused")
            .iter()
            .any(|read| read.ends_with("index.d.ts")),
        "a declared-but-unimported package's entry is read: {:?}",
        reads_of("a/oh_modules/unused")
    );
    assert!(
        reads_of("a/oh_modules/used")
            .iter()
            .any(|read| read.ends_with("index.d.ts")),
        "the imported package's entry is read"
    );

    // Every query is read-free over the frozen snapshot.
    let snapshot = host.snapshot();
    assert_eq!(snapshot.provider_reads(), 0);
    let _ = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot)
        .package_entries_in(Some("a"));
    assert_eq!(snapshot.provider_reads(), 0);
}

/// An ambiguous product selection is stated, not guessed: a duplicate product
/// declaration leaves no served configuration, so a bare import reports 4003
#[test]
fn an_ambiguous_product_selection_is_a_diagnostic_per_bare_import() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::features::diagnostics::stages;
    use arkts_lsp::text::path_to_uri;

    let mut fixture = DepsFixture::project();
    fixture.project_file(
        "build-profile.json5",
        r#"{
            app: { products: [ { name: "default" }, { name: "default" } ] },
            modules: [
                { name: "a", srcPath: "./a", targets: [ { name: "default" } ] },
                { name: "b", srcPath: "./b", targets: [ { name: "default" } ] }
            ],
            products: [ { name: "default" }, { name: "default" } ]
        }"#,
    );
    fixture.install(
        "a",
        "dayjs",
        "1.0.0",
        r#"{ name: "dayjs", version: "1.0.0", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare const dayjs: string;\n".to_string(),
        )],
    );
    fixture.declare("a", "dayjs", "^1.0.0");
    fixture.project_file(
        "a/src/main/ets/uses.ets",
        "import dayjs from 'dayjs';\n\nexport const stamp = dayjs;\n",
    );
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let snapshot = host.snapshot();
    assert!(
        snapshot.dependency_plan().active_config("a").is_none(),
        "a duplicate product declaration claims no served configuration"
    );
    assert!(
        snapshot.dependency_plan().configs_of("a").next().is_some(),
        "the configurations still exist as facts"
    );
    let page = root.join("a/src/main/ets/uses.ets");
    let uri = path_to_uri(&page);
    let config = snapshot.parse_config_for_uri(&uri).expect("parse config");
    let text = snapshot.text_for_path(&page).expect("published text");
    let parsed = arkts_lsp::syntax::parse_with_config(&text, config);
    let diagnostics = stages::resolution_diagnostics(&snapshot, &uri, &parsed.module);
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionAmbiguousModule)
        .expect("the ambiguity is reported per bare import");
    assert!(
        diagnostic.message.contains("ambiguous") || diagnostic.message.contains("product"),
        "the message states the ambiguity: {}",
        diagnostic.message
    );

    // Completion reports uncertainty instead of presenting a union as complete.
    host.open(arkts_lsp::text::Document::from_path(
        uri.clone(),
        &page,
        1,
        text.as_ref(),
    ));
    let snapshot = host.snapshot();
    let source = snapshot.text_for_path(&page).expect("published text");
    let needle = "'dayjs";
    let offset = source.find(needle).expect("the specifier") + needle.len();
    let position = arkts_lsp_test_support::coords::position_at(&source, offset);
    let outcome = arkts_lsp::features::completion::completion_outcome(&snapshot, &uri, position);
    assert!(
        !outcome.complete,
        "an ambiguous configuration never projects a complete candidate list"
    );
}

/// An `oh_modules` install that appears **after discovery** must trigger the
/// surface load: the stale discovered `oh_modules_roots` vector is no longer the
/// only witness, and the declared package becomes available
/// without a project reload.
#[test]
fn an_install_after_discovery_still_triggers_the_surface_load() {
    use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};

    let mut fixture = DepsFixture::project();
    // The module declares the package from the start, but nothing is installed
    // and no `oh_modules` root exists at discovery time.
    fixture.declare("a", "late", "1.0.0");
    fixture.remove_dir("a/oh_modules");
    fixture.remove_dir("b/oh_modules");
    fixture.project_file(IMPORTING_PAGE, "export const own = 1;\n");
    let (mut host, io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    assert!(
        host.snapshot()
            .project
            .modules
            .iter()
            .all(|module| module.oh_modules_roots.is_empty()),
        "the discovered model really has no oh_modules root"
    );
    assert!(
        host.has_import_surface_to_load(),
        "a declared package makes the surface worth attempting even before an install is observed"
    );

    // Install after discovery; the provider publishes the new package tree.
    io.add_dir(root.join("a/oh_modules/late"));
    io.add_file(
        root.join("a/oh_modules/late/oh-package.json5"),
        r#"{ name: "late", version: "1.0.0", types: "index.d.ts" }"#.to_string(),
    );
    io.add_file(
        root.join("a/oh_modules/late/index.d.ts"),
        "export declare const late_api: number;\n".to_string(),
    );
    host.apply_watched_changes(&[WatchedChange::new(
        root.join("a/oh_modules/late"),
        WatchedChangeKind::Created,
    )]);
    let _ = host.prepare_import_surface(&root.join(IMPORTING_PAGE));
    let snapshot = host.snapshot();
    assert!(
        snapshot.dependency_plan().resolve("a", "late").is_some(),
        "the post-discovery install is a dependency fact: {:?}",
        snapshot.dependency_plan().issues()
    );
    assert!(
        snapshot
            .dependency_plan()
            .declared_surface("a")
            .names
            .contains("late"),
        "and it is on the declared surface"
    );
}

/// A package installed **only for another module** is neither offered nor a
/// plain "cannot resolve" typo: the importer gets the explicit dependency
/// diagnostic.
#[test]
fn another_modules_install_is_not_offered_and_is_an_explicit_dependency_diagnostic() {
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::features::diagnostics::stages;
    use arkts_lsp::text::{Document, path_to_uri};

    let mut fixture = DepsFixture::project();
    fixture.install(
        "a",
        "dayjs",
        "1.11.13",
        r#"{ name: "dayjs", version: "1.11.13", types: "index.d.ts" }"#,
        &[(
            "index.d.ts",
            "export declare function dayjs(): string;\nexport = dayjs;\n".to_string(),
        )],
    );
    fixture.declare("a", "dayjs", "^1.11.11");
    fixture.project_file(
        "b/src/main/ets/uses.ets",
        "import dayjs from 'dayjs';\n\nexport const stamp = dayjs;\n",
    );
    let (mut host, _io) = host_for(&fixture);
    let root = host.snapshot().project.root.clone();
    host.preload_project();
    let page = root.join("b/src/main/ets/uses.ets");
    host.prepare_import_surface(&page);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.dependency_plan().resolve("b", "dayjs"),
        None,
        "the name is installed for module a only"
    );

    // Module-string completion does not offer another module's install.
    let prefix_source = "import dayjs from 'dayjs";
    let uri = path_to_uri(&page);
    host.open(Document::from_path(uri.clone(), &page, 2, prefix_source));
    let snapshot = host.snapshot();
    let offset = prefix_source.len();
    let position = arkts_lsp_test_support::coords::position_at(prefix_source, offset);
    let items = arkts_lsp::features::completion::completion(&snapshot, &uri, position);
    assert!(
        items.iter().all(|item| item.label != "dayjs"),
        "another module's install is never offered: {:?}",
        items.iter().map(|item| &item.label).collect::<Vec<_>>()
    );

    // Diagnostics: the explicit dependency wording, not a generic 4001.
    let import_source = "import dayjs from 'dayjs';\n\nexport const stamp = dayjs;\n";
    host.open(Document::from_path(uri.clone(), &page, 3, import_source));
    let snapshot = host.snapshot();
    let parsed = arkts_lsp::syntax::parse_with_config(
        import_source,
        snapshot.parse_config_for_uri(&uri).expect("config"),
    );
    let diagnostics = stages::resolution_diagnostics(&snapshot, &uri, &parsed.module);
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| {
            diagnostic.code == DiagnosticCode::ResolutionModuleNotFound
                && diagnostic.message.contains("not declared")
        })
        .expect("the other-module install is diagnosed");
    assert!(
        diagnostic
            .message
            .contains("not declared in b/oh-package.json5")
            && diagnostic.message.contains("another module"),
        "the message states both facts: {}",
        diagnostic.message
    );
}

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first.
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}
