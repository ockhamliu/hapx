//! The CLI's **lenient** projection of the same manifest documents.
//!
//! This module exists because the two consumers deliberately accept different
//! documents, and does not unify them. It is the named compatibility
//! strategy for the CLI's historical reader:
//!
//! * a `build-profile.json5` module entry without a string `name` is skipped
//!   rather than making the whole profile invalid;
//! * a missing `srcPath` defaults to the module's own name;
//! * duplicate module names are tolerated (the CLI keeps declaration order;
//!   lookup is the caller's first/longest match);
//! * a module's `type` and `abilities` are read **only** from the Stage
//!   `module` wrapper (`/module/type`, `/module/abilities`), never from the
//!   flat compatibility spelling;
//! * the product/build-mode completion names are read only from the DevEco
//!   `app` object (`app.products`, `app.buildModeSet`), not from a top-level
//!   `products` array — the strict LSP profile prefers the top-level spelling
//!   and falls back to `app.products`;
//! * the application bundle name is read only from the Stage `app` wrapper.
//!
//! The strict typed model is [`crate::manifest`]. Those functions take text and
//! reject missing/duplicate fields; these take an already-parsed
//! [`serde_json::Value`] and answer the CLI's lenient facts. Keeping both in
//! this crate is what makes the difference explicit instead of leaving a
//! second copy of the document vocabulary in the CLI project module.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::Value;

use crate::manifest::TargetRef;

/// One module entry the CLI accepts, with its defaulted source path and target
/// names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatModule {
    pub name: String,
    /// The declared `srcPath`, or the module name when the entry omits it.
    pub src_path: String,
    /// `targets[].name`, in declaration order, skipping entries without a name.
    pub targets: Vec<String>,
}

/// The CLI's lenient module list from a parsed `build-profile.json5`.
///
/// Entries that are not objects, or that have no string `name`, are skipped;
/// this is the historical `filter_map` shape and is pinned by
/// [`tests::module_entries_without_a_name_are_skipped`].
pub fn build_profile_modules(profile: &Value) -> Vec<CompatModule> {
    profile
        .get("modules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|module| {
            let name = module.get("name")?.as_str()?.to_owned();
            let src_path = module
                .get("srcPath")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| name.clone());
            let targets = module
                .get("targets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|target| {
                    target
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            Some(CompatModule {
                name,
                src_path,
                targets,
            })
        })
        .collect()
}

/// The dependency spellings a manifest-like object declares.
///
/// `build-profile.json5` module entries spell an HSP edge as `srcPath` or
/// `moduleName`; `module.json5` uses `moduleName` (with `srcPath` accepted as
/// the lenient spelling). The order is declaration order, duplicates kept for
/// the caller's resolution pass to place or report.
pub fn dependency_spellings(value: &Value) -> Vec<String> {
    // `module.json5` wraps its fields under `module`; a build-profile module
    // entry is already the object that carries `dependencies`.
    let value = value.get("module").unwrap_or(value);
    value
        .get("dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|dependency| {
            ["srcPath", "moduleName", "name"]
                .into_iter()
                .find_map(|key| dependency.get(key).and_then(Value::as_str))
                .map(str::to_owned)
        })
        .collect()
}

/// Module name → declared dependency spellings from a parsed
/// `build-profile.json5`, in declaration order.
///
/// This is the same lenient module projection [`build_profile_modules`] uses:
/// entries without a string `name` are skipped, and a dependency is the first
/// of `srcPath`/`moduleName`/`name` it spells. Resolution against the project's
/// module list stays the caller's job.
pub fn module_dependency_spellings(profile: &Value) -> BTreeMap<String, Vec<String>> {
    let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for module in profile
        .get("modules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = module.get("name").and_then(Value::as_str) else {
            continue;
        };
        let dependencies = dependency_spellings(module);
        if !dependencies.is_empty() {
            edges
                .entry(name.to_owned())
                .or_default()
                .extend(dependencies);
        }
    }
    edges
}

/// Every `targets[]` declaration of the module entries named `module_name`, in
/// declaration order.
///
/// [`build_profile_modules`] keeps only target *names*, which is all the CLI's
/// artifact lookup needed before product-scoped preparation. A consumer that
/// applies [`crate::target_selection::target_selected`] also needs each target's
/// `applyToProducts` binding, so this projection keeps the strict model's
/// [`TargetRef`] shape while following the same lenient rules: entries that are
/// not objects or carry no string `name` are skipped, duplicate module entries
/// all contribute (their bindings union in
/// [`crate::target_selection::merged_target_bindings`]), and a non-array
/// `applyToProducts` is read as undeclared rather than as an invented binding.
///
/// This is a projection, not a second rule: which targets a product builds stays
/// [`crate::target_selection`]'s decision.
pub fn module_target_refs(profile: &Value, module_name: &str) -> Vec<TargetRef> {
    profile
        .get("modules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|module| module.get("name").and_then(Value::as_str) == Some(module_name))
        .flat_map(|module| {
            module
                .get("targets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|target| {
            let name = target.get("name")?.as_str()?.to_owned();
            let apply_to_products =
                target
                    .get("applyToProducts")
                    .and_then(Value::as_array)
                    .map(|products| {
                        products
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    });
            Some(TargetRef {
                name,
                apply_to_products,
            })
        })
        .collect()
}

/// Whether the document declares a `modules` array. The CLI's parent-directory
/// discovery uses this as the project-root marker.
pub fn has_modules_array(profile: &Value) -> bool {
    profile.get("modules").is_some_and(Value::is_array)
}

/// The bundle name from a parsed `AppScope/app.json5`, read only from the Stage
/// `app` wrapper.
pub fn app_bundle_name(app: &Value) -> Option<String> {
    app.get("app")?
        .get("bundleName")?
        .as_str()
        .map(str::to_owned)
}

/// The product names a selection may use.
///
/// This follows the **strict** model's preference rather than the completion
/// projection's: a top-level `products` array wins, and `app.products` is read
/// only when the document declares no top-level one
/// ([`crate::manifest::parse_build_profile`]). Validation has to accept exactly
/// the products hvigor would resolve, so a project that spells its products at
/// the top level is not rejected; completion keeps offering the `app` wrapper's
/// names because that is the spelling DevEco writes and the one the CLI has
/// always offered.
pub fn product_names(profile: &Value) -> Vec<String> {
    let section = profile
        .get("products")
        .filter(|value| value.is_array())
        .or_else(|| profile.get("app").and_then(|app| app.get("products")));
    section
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("name")?.as_str().map(str::to_owned))
        .collect()
}

/// The modules whose `build-profile.json5` product declaration opts in to
/// static ETS (`arkTSVersion: "1.2"`).
///
/// This is the CLI's lenient projection of the same shared rule the strict
/// project model applies ([`crate::manifest::module_opts_into_static_ets`]):
/// a product covers a module when its `modules` list names it or is empty, and
/// every product covering a module must declare `arkTSVersion: "1.2"`.
/// Products are read with the strict model's preference — top-level `products`
/// wins over `app.products` — while every other field keeps the CLI's tolerant
/// shape handling. An unknown version is not an opt-in.
pub fn static_ets_modules(profile: &Value) -> BTreeSet<String> {
    let section = profile
        .get("products")
        .filter(|value| value.is_array())
        .or_else(|| profile.get("app").and_then(|app| app.get("products")));
    let products: Vec<(Vec<String>, Option<String>)> = section
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|product| {
            // Absent `modules` and an empty array both cover every module.
            // A present non-array, or an array containing a non-string, is
            // malformed coverage: skip the product instead of reading it as
            // "empty" and silently opting every module into static ETS.
            let modules = match product.get("modules") {
                None => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut names = Vec::with_capacity(items.len());
                    for item in items {
                        names.push(item.as_str()?.to_owned());
                    }
                    names
                }
                Some(_) => return None,
            };
            let version = product
                .get("arkTSVersion")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((modules, version))
        })
        .collect();
    build_profile_modules(profile)
        .into_iter()
        .filter(|module| {
            crate::manifest::module_opts_into_static_ets(
                products
                    .iter()
                    .map(|(modules, version)| (modules.as_slice(), version.as_deref())),
                &module.name,
            )
        })
        .map(|module| module.name)
        .collect()
}

/// The names of `app.<section>` entries (the CLI's completion source).
///
/// This intentionally does **not** look at a top-level `<section>`: the strict
/// [`crate::manifest::parse_build_profile`] prefers top-level `products` and
/// falls back to `app.products`, and the CLI's completion projection never did.
pub fn profile_names(profile: &Value, section: &str) -> Vec<String> {
    profile
        .get("app")
        .and_then(|app| app.get(section))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("name")?.as_str().map(str::to_owned))
        .collect()
}

/// The Stage `module.type` of a parsed `module.json5`, or `None`.
///
/// Only the wrapper is read; the flat compatibility spelling is not accepted
/// for the CLI's kind/ability checks.
pub fn module_type(manifest: &Value) -> Option<String> {
    manifest
        .pointer("/module/type")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The Stage `module.abilities[].name` values of a parsed `module.json5`.
pub fn module_abilities(manifest: &Value) -> Vec<String> {
    manifest
        .pointer("/module/abilities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("name")?.as_str().map(str::to_owned))
        .collect()
}

/// The module directory the CLI builds from an entry's source spelling.
///
/// The CLI joins the spelling verbatim (`root.join(src_path)`), so an absolute
/// or escaping `srcPath` keeps its historical meaning here. Confinement is the
/// strict model's rule ([`crate::paths::module_root`]), not the CLI's.
pub fn module_directory(root: &std::path::Path, src_path: &str) -> PathBuf {
    root.join(src_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn modules(value: Value) -> Vec<CompatModule> {
        build_profile_modules(&value)
    }

    #[test]
    fn module_entries_without_a_name_are_skipped_and_src_path_defaults() {
        let profile = json!({
            "modules": [
                { "name": "entry" },
                { "srcPath": "./missing-name" },
                "invalid",
                { "name": "shared", "srcPath": "./libs/shared", "targets": [{ "name": "default" }, {}] }
            ]
        });

        assert_eq!(
            modules(profile),
            vec![
                CompatModule {
                    name: "entry".into(),
                    src_path: "entry".into(),
                    targets: Vec::new(),
                },
                CompatModule {
                    name: "shared".into(),
                    src_path: "./libs/shared".into(),
                    targets: vec!["default".into()],
                },
            ]
        );
    }

    #[test]
    fn duplicate_module_names_are_tolerated_in_declaration_order() {
        let profile = json!({
            "modules": [
                { "name": "entry", "srcPath": "./first" },
                { "name": "entry", "srcPath": "./second" }
            ]
        });

        assert_eq!(
            modules(profile)
                .into_iter()
                .map(|module| module.src_path)
                .collect::<Vec<_>>(),
            ["./first", "./second"]
        );
    }

    #[test]
    fn product_names_follow_the_strict_top_level_preference() {
        assert_eq!(
            product_names(&json!({
                "products": [{ "name": "top" }, {}],
                "app": { "products": [{ "name": "nested" }] }
            })),
            ["top"],
            "a top-level products array wins, exactly as the strict model reads it"
        );
        assert_eq!(
            product_names(&json!({ "app": { "products": [{ "name": "nested" }] } })),
            ["nested"]
        );
        assert_eq!(
            product_names(&json!({ "products": "invalid" })),
            Vec::<String>::new()
        );
        assert_eq!(
            product_names(
                &json!({ "products": [], "app": { "products": [{ "name": "nested" }] } })
            ),
            Vec::<String>::new(),
            "a declared-but-empty top-level array is the document's answer, not a fallback trigger"
        );
    }

    #[test]
    fn completion_names_read_only_the_app_wrapper() {
        let profile = json!({
            "products": [{ "name": "top-level" }],
            "app": {
                "products": [{ "name": "app-level" }, {}],
                "buildModeSet": [{ "name": "benchmark" }]
            }
        });

        assert_eq!(profile_names(&profile, "products"), ["app-level"]);
        assert_eq!(profile_names(&profile, "buildModeSet"), ["benchmark"]);
        assert_eq!(
            profile_names(
                &json!({ "products": [{ "name": "top-level" }] }),
                "products"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn target_refs_keep_the_product_binding_of_every_declaration() {
        let profile = json!({
            "modules": [
                {
                    "name": "entry",
                    "targets": [
                        { "name": "default", "applyToProducts": ["default"] },
                        { "name": "tablet", "applyToProducts": ["tablet"] },
                        { "name": "unbound" },
                        { "name": "empty", "applyToProducts": [] },
                        { "applyToProducts": ["nameless"] },
                        "invalid"
                    ]
                },
                { "name": "entry", "targets": [{ "name": "default" }] },
                { "name": "other", "targets": [{ "name": "default" }] }
            ]
        });

        assert_eq!(
            module_target_refs(&profile, "entry"),
            vec![
                TargetRef {
                    name: "default".into(),
                    apply_to_products: Some(vec!["default".into()]),
                },
                TargetRef {
                    name: "tablet".into(),
                    apply_to_products: Some(vec!["tablet".into()]),
                },
                TargetRef {
                    name: "unbound".into(),
                    apply_to_products: None,
                },
                TargetRef {
                    name: "empty".into(),
                    apply_to_products: Some(Vec::new()),
                },
                TargetRef {
                    name: "default".into(),
                    apply_to_products: None,
                },
            ],
            "duplicate entries contribute, a non-array binding is undeclared, and other modules are excluded"
        );
        assert_eq!(
            module_target_refs(&json!({ "modules": [] }), "entry"),
            Vec::new()
        );
        assert_eq!(
            module_target_refs(&json!({ "modules": "invalid" }), "entry"),
            Vec::new()
        );
    }

    #[test]
    fn the_bundle_name_comes_from_the_stage_app_wrapper() {
        assert_eq!(
            app_bundle_name(&json!({ "app": { "bundleName": "com.example.demo" } })),
            Some("com.example.demo".into())
        );
        assert_eq!(app_bundle_name(&json!({ "bundleName": "flat" })), None);
        assert_eq!(app_bundle_name(&json!({ "app": {} })), None);
    }

    #[test]
    fn module_type_and_abilities_read_only_the_stage_wrapper() {
        let wrapped = json!({
            "module": { "type": "entry", "abilities": [{ "name": "EntryAbility" }, {}] }
        });
        assert_eq!(module_type(&wrapped).as_deref(), Some("entry"));
        assert_eq!(module_abilities(&wrapped), ["EntryAbility"]);

        let flat = json!({ "type": "entry", "abilities": [{ "name": "FlatAbility" }] });
        assert_eq!(module_type(&flat), None);
        assert_eq!(module_abilities(&flat), Vec::<String>::new());
    }

    #[test]
    fn the_root_marker_is_exactly_a_modules_array() {
        assert!(has_modules_array(&json!({ "modules": [] })));
        assert!(!has_modules_array(&json!({ "modules": {} })));
        assert!(!has_modules_array(&json!({ "products": [] })));
    }

    #[test]
    fn static_ets_modules_follow_the_strict_product_coverage_rule() {
        let profile = json!({
            "modules": [
                { "name": "entry", "srcPath": "./entry" },
                { "name": "shared", "srcPath": "./shared" }
            ],
            "products": [
                { "name": "default", "modules": ["entry"], "arkTSVersion": "1.2" },
                { "name": "all", "modules": [], "arkTSVersion": "1.2" }
            ]
        });
        assert_eq!(
            static_ets_modules(&profile),
            ["entry", "shared"].into_iter().map(str::to_owned).collect()
        );

        // An empty `modules` list covers every module, and every covering
        // product must declare the static version.
        let missing_version = json!({
            "modules": [{ "name": "entry" }, { "name": "shared" }],
            "products": [
                { "name": "entry-only", "modules": ["entry"], "arkTSVersion": "1.2" },
                { "name": "all", "modules": [] }
            ]
        });
        assert!(static_ets_modules(&missing_version).is_empty());

        let nested = json!({
            "modules": [{ "name": "entry" }],
            "app": { "products": [{ "name": "default", "arkTSVersion": "1.2" }] }
        });
        assert_eq!(
            static_ets_modules(&nested),
            ["entry"].into_iter().map(str::to_owned).collect()
        );

        let unsupported = json!({
            "modules": [{ "name": "entry" }],
            "products": [{ "name": "default", "arkTSVersion": "1.1" }]
        });
        assert!(static_ets_modules(&unsupported).is_empty());
    }

    #[test]
    fn malformed_product_modules_do_not_cover_every_module() {
        for modules in [json!("entry"), json!([{ "name": "entry" }])] {
            let profile = json!({
                "modules": [{ "name": "entry" }, { "name": "shared" }],
                "products": [{
                    "name": "default",
                    "modules": modules.clone(),
                    "arkTSVersion": "1.2"
                }]
            });
            assert!(
                static_ets_modules(&profile).is_empty(),
                "a malformed modules field is not covers-all: {modules}"
            );
        }

        // A valid product can still opt a module in explicitly; skipping the
        // malformed product must not poison the valid product's coverage.
        let mixed = json!({
            "modules": [{ "name": "entry" }],
            "products": [
                { "name": "valid", "modules": ["entry"], "arkTSVersion": "1.2" },
                { "name": "bad", "modules": "entry", "arkTSVersion": "1.2" }
            ]
        });
        assert_eq!(
            static_ets_modules(&mixed),
            ["entry"].into_iter().map(str::to_owned).collect()
        );
    }
}
