//! The products a project builds and the source sets they activate.
//!
//! # Where the facts come from
//!
//! A project's `build-profile.json5` declares its `products` (in the order a
//! build with no explicit selection uses: the first one) and each module
//! entry's `targets`, whose `applyToProducts` binds a target to the products
//! that build it. Those two lists are the **only** facts this module reads, and
//! it reads them through the caller's [`InputView`]: the state owner passes the
//! text a load already published, so a query answers from frozen inputs and
//! never touches the disk.
//!
//! # What a source set is, and what it is not
//!
//! A target names a source set only when the project's own layout proves the
//! directory: `<module>/src/<target>` must be observed **and hold an observed
//! `resources` directory**. A directory whose name no target declares is not a
//! source set — this module never guesses one from a directory listing — and a
//! target whose source set is not observed contributes nothing rather than a
//! claimed path.
//!
//! # Which source sets are visible
//!
//! Which of a module's targets a build of the served product selects is
//! [`target_selection`]'s rule, and it is the **same** rule the CLI's artifact
//! lookup applies (`hapx::project::artifacts::selected_targets`): this module
//! owns the plan, not a second copy of hvigor's mapping. It follows that
//!
//! * `src/main` is always visible: it is the base layer every module has;
//! * a target whose `applyToProducts` names the served product is visible;
//! * a target with **no** `applyToProducts` is visible only when the served
//!   product is `default` — not for every product;
//! * `ohosTest` is never visible in a product-scoped build: it is the test-only
//!   source set;
//! * a target bound only to other products is **not** visible. Its resources
//!   are not read, not indexed and not offered, so one product's same-named
//!   resource can never leak into another's answer.
//!
//! Within one module the visible source sets sort by target name, and the
//! resource layer gives them priority over `src/main` in that order: a
//! name-specific source set overlays the base layer, and two source sets of one
//! module break their tie by name. Both rules are recorded in
//! `docs/arkts-lsp-design.md`.
//!
//! # Degradation is reported
//!
//! When the project build-profile is not available in the view (the load never
//! read it, or a budget refused it) while the project model declares products,
//! when a source set's resource root cannot be probed at all (a budget stop, a
//! read failure — as opposed to a probed absence), or when a module declares
//! more targets than a plan reads, the plan says so in
//! [`ProductPlan::degraded`] and serves `src/main` only. A caller that turns
//! "not found" into a diagnostic must not do so from a degraded plan.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::base_db::{DirAnswer, InputView};

use super::layout;
use super::manifest::{self, ModuleRef};
use super::model::{ModuleModel, ProjectModel};
use super::target_selection;

/// How many targets one module may declare before a plan stops reading them.
///
/// A hand-written manifest cannot reach this; a generated or damaged one can,
/// and the bound is what keeps the per-module work finite. The value is a
/// field, not only a constant, so a hermetic test can drive the truncation path
/// with a one-target budget and assert the observable degradation.
pub const DEFAULT_MAX_TARGETS_PER_MODULE: usize = 64;

/// The bounds one [`ProductPlan`] is built under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductLimits {
    /// Targets read per module, in target-name order.
    pub max_targets_per_module: usize,
}

impl Default for ProductLimits {
    fn default() -> ProductLimits {
        ProductLimits {
            max_targets_per_module: DEFAULT_MAX_TARGETS_PER_MODULE,
        }
    }
}

/// One source set a module declares, and the products that activate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSetFact {
    /// The target's name, which is also the source set's directory name.
    pub name: String,
    /// The effective `applyToProducts` of this target, merged from the module's
    /// declarations of it: `None` when no declaration bound it at all (the
    /// `default` product's target), `Some` with the union of the declared names
    /// otherwise — possibly empty, which is a target no product builds and
    /// therefore never a fact here.
    pub applies_to: Option<Vec<String>>,
    /// `<module>/src/<name>`.
    pub root: PathBuf,
    /// `<module>/src/<name>/resources`, the directory whose observation proves
    /// the source set.
    pub resource_root: PathBuf,
}

/// The product a session serves and the source sets it activates.
///
/// Read [`ProductPlan::of`] to build one; every accessor is a pure read of the
/// frozen facts, so no consumer re-derives a priority or re-reads a manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProductPlan {
    /// Every declared product name, in declaration order.
    products: Vec<String>,
    /// The product a build with no explicit selection uses: the first declared.
    active: Option<String>,
    /// Module name -> visible source sets, in target-name order.
    source_sets: BTreeMap<String, Vec<SourceSetFact>>,
    /// Why this plan is not the whole truth; empty when it is.
    degraded: Vec<String>,
}

impl ProductPlan {
    /// The plan `project` implies, read through `view`.
    ///
    /// Pure with respect to the view: every fact it reads is an
    /// [`InputView`] answer and it consults no other source, so a state
    /// owner's **frozen inputs** make this a read-free query while a loader's
    /// provider-backed view makes the same call one bounded, memoized manifest
    /// read that the load publishes like every other input. It is deliberately
    /// [`text`](InputView::text), not
    /// [`held_text`](InputView::held_text): a loader's planning view holds
    /// nothing yet, so the read-free spelling would answer "unknown product" to
    /// every load and the source sets would never be walked at all.
    pub fn of(project: &ProjectModel, view: &dyn InputView, limits: &ProductLimits) -> ProductPlan {
        let profile_path = project.root.join("build-profile.json5");
        let declared: Vec<String> = project
            .products
            .iter()
            .map(|product| product.name.clone())
            .collect();
        let Some(text) = view.text(&profile_path) else {
            let degraded = if declared.is_empty() {
                Vec::new()
            } else {
                vec![format!(
                    "the project build-profile {} is not available in this load (it was not read, \
                     or a budget refused it), so the served product and its source sets are \
                     unknown; only src/main is visible",
                    profile_path.display()
                )]
            };
            return ProductPlan {
                products: declared,
                active: None,
                source_sets: BTreeMap::new(),
                degraded,
            };
        };
        let profile = match manifest::parse_build_profile(&text, &profile_path) {
            Ok(profile) => profile,
            Err(error) => {
                return ProductPlan {
                    products: declared,
                    active: None,
                    source_sets: BTreeMap::new(),
                    degraded: vec![format!(
                        "the project build-profile {} could not be read ({error}), so the served \
                         product and its source sets are unknown; only src/main is visible",
                        profile_path.display()
                    )],
                };
            }
        };
        let products: Vec<String> = profile
            .products
            .iter()
            .map(|product| product.name.clone())
            .collect();
        let active = products.first().cloned();
        let mut source_sets: BTreeMap<String, Vec<SourceSetFact>> = BTreeMap::new();
        let mut degraded: Vec<String> = Vec::new();
        for entry in &profile.modules {
            let Some(module) = project
                .modules
                .iter()
                .find(|module| module.name == entry.name)
            else {
                // A module entry the walk could not place owns no layout to
                // read a source set from; the project model already reports it.
                continue;
            };
            let facts = module_source_sets(
                module,
                entry,
                active.as_deref(),
                view,
                limits,
                &mut degraded,
            );
            if !facts.is_empty() {
                source_sets.insert(module.name.clone(), facts);
            }
        }
        ProductPlan {
            products,
            active,
            source_sets,
            degraded,
        }
    }

    /// Every declared product, in declaration order.
    pub fn products(&self) -> &[String] {
        &self.products
    }

    /// The product a build with no explicit selection uses.
    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// The source sets of `module` the served product activates, in target-name
    /// order. Empty for a module with none, which includes every module of a
    /// project whose targets are all bound to other products.
    pub fn source_sets_of(&self, module: &str) -> &[SourceSetFact] {
        self.source_sets.get(module).map_or(&[], Vec::as_slice)
    }

    /// Why this plan is not the whole truth; empty when it is.
    pub fn degraded(&self) -> &[String] {
        &self.degraded
    }
}

/// The visible source sets of one module, in target-name order.
pub(crate) fn module_source_sets(
    module: &ModuleModel,
    entry: &ModuleRef,
    active: Option<&str>,
    view: &dyn InputView,
    limits: &ProductLimits,
    degraded: &mut Vec<String>,
) -> Vec<SourceSetFact> {
    // The merge rule is the shared project model's: one entry per target name,
    // duplicate declarations union their `applyToProducts`, an omission adds no
    // binding, and a declared-but-empty binding stays `Some(&[])`.
    let bindings = target_selection::merged_target_bindings(&entry.targets);
    if bindings.len() > limits.max_targets_per_module {
        degraded.push(format!(
            "module `{}` declares {} targets, more than the {} one plan reads; the remaining \
             source sets are not visible",
            module.name,
            bindings.len(),
            limits.max_targets_per_module
        ));
    }
    let Some(active) = active else {
        // No product is served (`products` is absent), so no target-bound
        // source set is built: `default` is a *declared* product name, not an
        // implicit one (the CLI's artifact lookup requires the product it is
        // asked for to be declared too). `src/main` is not affected — it is
        // the base layer every module has.
        return Vec::new();
    };
    let mut facts: Vec<SourceSetFact> = Vec::new();
    for (name, applies_to) in bindings.into_iter().take(limits.max_targets_per_module) {
        if name == layout::MAIN_SOURCE_SET {
            // `<module>/src/main` is the base layer, not a source set the
            // target list activates; counting it twice would index its
            // resources under a second, nearer root.
            continue;
        }
        if !target_selection::target_selected(&name, applies_to.as_deref(), active, None) {
            continue;
        }
        let root = layout::source_set_root(&module.root, &name);
        let resource_root = layout::source_set_resource_root(&root);
        match view.answer_dir(&resource_root) {
            // The observation proves the source set.
            DirAnswer::Listed(_) => {}
            // The view answered that the path is not a directory — or answered
            // nothing at all, which a frozen view does for a listing no load
            // published. Neither is evidence that the target owns a source set,
            // and neither is a gap in *this* plan: the index's root-omission
            // rule handles an unobserved root, and `src/main` is always there.
            DirAnswer::Missing | DirAnswer::Unknown => continue,
            // The probe itself failed (a budget stop, a permissions error): the
            // plan cannot tell whether the source set exists, so it claims
            // nothing *and* says why, exactly as an unread build-profile does.
            DirAnswer::Unavailable(error) => {
                degraded.push(format!(
                    "the resource root {} of source set `{}` (module `{}`) could not be probed \
                     ({error}), so its resources are not visible",
                    resource_root.display(),
                    name,
                    module.name
                ));
                continue;
            }
        }
        facts.push(SourceSetFact {
            name,
            applies_to,
            root,
            resource_root,
        });
    }
    facts
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    use crate::base_db::{DirAnswer, DirListing, InputError, InputView};
    use crate::project::model::{ModuleModel, ProductModel};
    use crate::text::LanguageKind;

    use super::*;

    const ROOT: &str = "/w/project";
    const ENTRY: &str = "/w/project/entry";

    /// A frozen view over a literal project layout, so the plan is exercised
    /// with no filesystem and no loader.
    #[derive(Debug, Default)]
    struct View {
        texts: BTreeMap<PathBuf, Arc<str>>,
        dirs: BTreeMap<PathBuf, DirListing>,
        /// Directories a probe cannot answer for (a budget stop, an unreadable
        /// path): the shape the plan must tell apart from a probed absence.
        unavailable: BTreeMap<PathBuf, InputError>,
    }

    impl View {
        fn with_text(mut self, path: PathBuf, text: &str) -> View {
            self.texts.insert(path, Arc::from(text));
            self
        }

        fn with_dir(mut self, path: PathBuf) -> View {
            self.dirs
                .insert(path, DirListing::new(Vec::new(), Vec::new(), Vec::new()));
            self
        }

        fn with_unavailable_dir(mut self, path: PathBuf) -> View {
            self.unavailable.insert(
                path.clone(),
                InputError::unreadable(path, "the dir budget was reached"),
            );
            self
        }
    }

    impl InputView for View {
        fn dir(&self, dir: &Path) -> Option<DirListing> {
            self.dirs.get(dir).cloned()
        }

        fn answer_dir(&self, dir: &Path) -> DirAnswer {
            if let Some(error) = self.unavailable.get(dir) {
                return DirAnswer::Unavailable(error.clone());
            }
            match self.dirs.get(dir) {
                Some(listing) => DirAnswer::Listed(listing.clone()),
                None => DirAnswer::Missing,
            }
        }

        fn text(&self, file: &Path) -> Option<Arc<str>> {
            self.texts.get(file).cloned()
        }

        fn held_text(&self, file: &Path) -> Option<Arc<str>> {
            self.texts.get(file).cloned()
        }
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

    fn project(products: &[&str]) -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(ROOT),
            workspace_uri: format!("file://{ROOT}"),
            modules: vec![module()],
            products: products
                .iter()
                .map(|name| ProductModel {
                    name: (*name).to_string(),
                    modules: vec!["entry".to_string()],
                })
                .collect(),
            sdk: Default::default(),
            issues: Vec::new(),
            config_digest: "test".to_string(),
        }
    }

    const PROFILE: &str = r#"{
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
    }"#;

    /// The same project with the products declared the other way round, so the
    /// served product is `tablet` while the target bindings stay as they are.
    const PROFILE_TABLET_FIRST: &str = r#"{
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
    }"#;

    fn profile_path() -> PathBuf {
        PathBuf::from(ROOT).join("build-profile.json5")
    }

    fn view_with_profile(profile: &str, resource_roots: &[&str]) -> View {
        let mut view = View::default()
            .with_text(profile_path(), profile)
            .with_dir(PathBuf::from(ROOT));
        for root in resource_roots {
            view = view.with_dir(PathBuf::from(*root));
        }
        view
    }

    fn view_with(resource_roots: &[&str]) -> View {
        view_with_profile(PROFILE, resource_roots)
    }

    fn names(plan: &ProductPlan) -> Vec<String> {
        plan.source_sets_of("entry")
            .iter()
            .map(|fact| fact.name.clone())
            .collect()
    }

    #[test]
    fn the_first_declared_product_is_the_served_one() {
        let view = view_with(&[]);
        let plan = ProductPlan::of(
            &project(&["default", "tablet"]),
            &view,
            &ProductLimits::default(),
        );
        assert_eq!(plan.products(), ["default", "tablet"]);
        assert_eq!(plan.active(), Some("default"));
        assert!(plan.degraded().is_empty());
    }

    #[test]
    fn only_the_served_products_source_sets_are_visible() {
        let served = view_with(&[
            "/w/project/entry/src/default/resources",
            "/w/project/entry/src/phone/resources",
            "/w/project/entry/src/tablet/resources",
            "/w/project/entry/src/ohosTest/resources",
        ]);
        let plan = ProductPlan::of(
            &project(&["default", "tablet"]),
            &served,
            &ProductLimits::default(),
        );
        // `default` is served and `phone` is its unbound target; `tablet`
        // belongs to the other product; `ohosTest` is test-only and belongs to
        // no default build at all.
        assert_eq!(names(&plan), ["default", "phone"]);
    }

    /// The regression this module's rule exists for: an unbound target is the
    /// `default` product's, and `ohosTest` belongs to no product build. Serving
    /// `tablet` must therefore see `tablet` alone — the old "unbound means every
    /// product" reading saw `phone` and `ohosTest` here, and offering the
    /// test-only source set is what leaked `test_only` into main sources.
    #[test]
    fn an_unbound_target_and_the_test_target_are_visible_only_to_the_default_product() {
        let roots = [
            "/w/project/entry/src/default/resources",
            "/w/project/entry/src/phone/resources",
            "/w/project/entry/src/tablet/resources",
            "/w/project/entry/src/ohosTest/resources",
        ];
        let default_served = view_with(&roots);
        let default_plan = ProductPlan::of(
            &project(&["default", "tablet"]),
            &default_served,
            &ProductLimits::default(),
        );
        assert_eq!(default_plan.active(), Some("default"));
        assert_eq!(names(&default_plan), ["default", "phone"]);

        let tablet_served = view_with_profile(PROFILE_TABLET_FIRST, &roots);
        let tablet_plan = ProductPlan::of(
            &project(&["default", "tablet"]),
            &tablet_served,
            &ProductLimits::default(),
        );
        assert_eq!(tablet_plan.active(), Some("tablet"));
        assert_eq!(
            names(&tablet_plan),
            ["tablet"],
            "the unbound and test-only targets are not visible to a non-default product"
        );
    }

    /// A target the manifest bound to nothing (`"applyToProducts": []`) is
    /// built by no product; only a *missing* `applyToProducts` means the
    /// `default` product.
    #[test]
    fn a_declared_but_empty_product_binding_is_built_by_no_product() {
        let profile = r#"{
            "modules": [{ "name": "entry", "srcPath": "./entry", "targets": [
                { "name": "staging", "applyToProducts": [] }
            ]}],
            "products": [ { "name": "default" } ]
        }"#;
        let view = View::default()
            .with_text(profile_path(), profile)
            .with_dir(PathBuf::from("/w/project/entry/src/staging/resources"));
        let plan = ProductPlan::of(&project(&["default"]), &view, &ProductLimits::default());
        assert_eq!(plan.source_sets_of("entry"), []);
    }

    #[test]
    fn a_target_with_no_observed_source_set_directory_is_not_a_source_set() {
        // The manifest binds `default`, but the directory was never observed:
        // the plan claims nothing instead of inventing a path.
        let view = view_with(&["/w/project/entry/src/tablet/resources"]);
        let plan = ProductPlan::of(
            &project(&["default", "tablet"]),
            &view,
            &ProductLimits::default(),
        );
        assert_eq!(plan.source_sets_of("entry"), []);
    }

    #[test]
    fn a_directory_no_target_names_is_never_a_source_set() {
        let view = view_with(&["/w/project/entry/src/staging/resources"]);
        let plan = ProductPlan::of(&project(&["default"]), &view, &ProductLimits::default());
        assert_eq!(plan.source_sets_of("entry"), []);
    }

    #[test]
    fn a_project_with_no_products_serves_no_target_bound_source_set() {
        // A project whose manifest declares no products has no served product,
        // so no target-bound source set is built — `default` is a declared
        // product, not an implicit one, and the CLI's artifact lookup requires
        // the product it is asked for to be declared too. The model's own
        // product list is empty as well; an empty declared list is not a
        // degradation.
        let profile = r#"{
            "modules": [{
                "name": "entry",
                "srcPath": "./entry",
                "targets": [
                    { "name": "default", "applyToProducts": ["default"] },
                    { "name": "phone" },
                    { "name": "ohosTest" }
                ]
            }]
        }"#;
        let view = View::default()
            .with_text(profile_path(), profile)
            .with_dir(PathBuf::from("/w/project/entry/src/default/resources"))
            .with_dir(PathBuf::from("/w/project/entry/src/phone/resources"))
            .with_dir(PathBuf::from("/w/project/entry/src/ohosTest/resources"));
        let plan = ProductPlan::of(&project(&[]), &view, &ProductLimits::default());
        assert_eq!(plan.active(), None);
        assert!(plan.products().is_empty());
        assert_eq!(names(&plan), Vec::<String>::new());
        assert!(plan.degraded().is_empty());
    }

    #[test]
    fn an_unpublished_build_profile_degrades_to_the_base_source_set() {
        let view = View::default();
        let plan = ProductPlan::of(
            &project(&["default", "tablet"]),
            &view,
            &ProductLimits::default(),
        );
        assert_eq!(plan.active(), None);
        assert!(plan.source_sets_of("entry").is_empty());
        assert_eq!(plan.degraded().len(), 1, "{:?}", plan.degraded());
        assert!(plan.degraded()[0].contains("is not available"));
    }

    /// A probe the view cannot answer for is not a probed absence: the plan
    /// claims no source set for it *and* records why, so a consumer that fails
    /// closed on a degraded plan can tell the two apart.
    #[test]
    fn a_source_set_probe_the_view_could_not_answer_degrades() {
        let view = view_with_profile(PROFILE, &["/w/project/entry/src/default/resources"])
            .with_unavailable_dir(PathBuf::from("/w/project/entry/src/phone/resources"));
        let plan = ProductPlan::of(
            &project(&["default", "tablet"]),
            &view,
            &ProductLimits::default(),
        );
        assert_eq!(names(&plan), ["default"], "the unprobed set is not claimed");
        assert_eq!(plan.degraded().len(), 1, "{:?}", plan.degraded());
        assert!(
            plan.degraded()[0].contains("src/phone/resources")
                && plan.degraded()[0].contains("could not be probed"),
            "{:?}",
            plan.degraded()
        );
    }

    #[test]
    fn a_project_with_no_products_is_not_degraded_by_an_unread_profile() {
        let view = View::default();
        let plan = ProductPlan::of(&project(&[]), &view, &ProductLimits::default());
        assert!(plan.degraded().is_empty());
    }

    #[test]
    fn an_unparsable_build_profile_degrades_instead_of_guessing() {
        let view = View::default().with_text(profile_path(), "{ \"modules\": [");
        let plan = ProductPlan::of(&project(&["default"]), &view, &ProductLimits::default());
        assert!(plan.active().is_none());
        assert!(plan.degraded()[0].contains("could not be read"));
    }

    #[test]
    fn a_target_budget_truncates_observably_in_name_order() {
        let limits = ProductLimits {
            max_targets_per_module: 2,
        };
        let roots = [
            "/w/project/entry/src/default/resources",
            "/w/project/entry/src/phone/resources",
            "/w/project/entry/src/tablet/resources",
            "/w/project/entry/src/ohosTest/resources",
        ];
        let view = view_with(&roots);
        let plan = ProductPlan::of(&project(&["default", "tablet"]), &view, &limits);
        // Target-name order is `default`, `ohosTest`, `phone`, `tablet`, so the
        // two targets this plan reads are `default` and `ohosTest`, and `phone`
        // — the `default` product's unbound target — falls past the budget.
        assert_eq!(names(&plan), ["default"]);
        assert_eq!(plan.degraded().len(), 1, "{:?}", plan.degraded());
        assert!(plan.degraded()[0].contains("more than the 2"));
        // The same view under the full budget proves the shortfall was the
        // budget and not the visibility rule.
        let full = ProductPlan::of(
            &project(&["default", "tablet"]),
            &view,
            &ProductLimits::default(),
        );
        assert_eq!(names(&full), ["default", "phone"]);
        assert!(full.degraded().is_empty());
    }

    #[test]
    fn two_declarations_of_one_target_union_their_product_bindings() {
        let profile = r#"{
            "modules": [{
                "name": "entry",
                "srcPath": "./entry",
                "targets": [
                    { "name": "default" },
                    { "name": "default", "applyToProducts": ["tablet"] }
                ]
            }],
            "products": [ { "name": "tablet" } ]
        }"#;
        let view = View::default()
            .with_text(profile_path(), profile)
            .with_dir(PathBuf::from("/w/project/entry/src/default/resources"));
        let plan = ProductPlan::of(&project(&["tablet"]), &view, &ProductLimits::default());
        assert_eq!(names(&plan), ["default"]);
        assert_eq!(
            plan.source_sets_of("entry")[0].applies_to,
            Some(vec!["tablet".to_string()]),
            "a declaration that omits `applyToProducts` adds no binding"
        );
    }

    #[test]
    fn a_target_named_main_is_the_base_layer_not_a_second_source_set() {
        let profile = r#"{
            "modules": [{ "name": "entry", "srcPath": "./entry",
                "targets": [{ "name": "main", "applyToProducts": ["default"] }] }],
            "products": [ { "name": "default" } ]
        }"#;
        let view = View::default()
            .with_text(profile_path(), profile)
            .with_dir(PathBuf::from("/w/project/entry/src/main/resources"));
        let plan = ProductPlan::of(&project(&["default"]), &view, &ProductLimits::default());
        assert!(plan.source_sets_of("entry").is_empty());
        assert!(plan.degraded().is_empty());
    }
}
