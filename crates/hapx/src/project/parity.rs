//! Base-HEAD behaviour snapshot for the shared project model.
//!
//! This is a *pre-refactor* oracle, not a specification: every value below was
//! produced by the CLI (`hapx`) and the ArkTS LSP (`arkts-lsp`) as they behaved
//! before the extraction, over one hermetic fixture matrix. The extraction is
//! behaviour-preserving only if both consumers still produce these values, so
//! the test fails on any difference rather than "accepting" a new baseline.
//!
//! Regenerate deliberately (the diff is then reviewed like source):
//!
//! ```text
//! HAPX_PARITY_BLESS=1 cargo test -p hapx project::parity -- --nocapture
//! ```
//!
//! The matrix deliberately contains the cases where the two consumers
//! **disagree**: both sides' acceptance conditions are part of the oracle, so a
//! refactor cannot "unify" them by accident. See
//! `docs/arkts-lsp-design.md` §11.0 for the named compatibility strategy.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use arkts_lsp::base_db::{DirAnswer, DirListing, InputView};
use arkts_lsp::project::{
    ProductLimits, ProductPlan, ProjectModel, model::config_digest as lsp_config_digest,
};

use super::{Project, build_modes_for, module_abilities, profile_names_for};

const GOLDEN: &str = "tests/fixtures/project_model_parity/golden.json";

struct Case {
    name: &'static str,
    files: Vec<(&'static str, &'static str)>,
    /// Relative path `Project::discover` is called from (the parent-walking
    /// CLI discovery, which the LSP does not have).
    discover_from: &'static str,
    /// A directory that exists and is used as the "current directory" for
    /// `modules_from`/`install_specs` inference.
    nested: &'static str,
}

fn file(path: &'static str, body: &'static str) -> (&'static str, &'static str) {
    (path, body)
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "single-module",
            files: vec![
                file(
                    "build-profile.json5",
                    r#"{
                        modules: [{
                            name: 'entry',
                            srcPath: './entry',
                            targets: [{ name: 'default' }, { name: 'tablet', applyToProducts: ['default'] }],
                        }],
                        products: [{ name: 'default' }],
                        compileSdkVersion: '5.0.0(12)',
                        compatibleSdkVersion: '5.0.0(12)',
                        targetSdkVersion: '5.0.0(12)',
                    }"#,
                ),
                file(
                    "AppScope/app.json5",
                    "{ app: { bundleName: 'com.example.single', versionCode: 3, versionName: '1.0.3' } }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{
                        module: {
                            name: 'entry',
                            type: 'entry',
                            deviceTypes: ['phone'],
                            language: 'ets',
                            srcEntry: './ets/entryability/EntryAbility.ets',
                            abilities: [{ name: 'EntryAbility' }],
                        },
                    }",
                ),
                file(
                    "entry/oh-package.json5",
                    "{ name: '@example/entry', version: '1.0.0', dependencies: { '@ohos/router': '1.0.0' }, devDependencies: { '@ohos/hypium': '1.0.19' } }",
                ),
                file(
                    "entry/oh_modules/.ohpm/lock.json5",
                    "{ packages: { '@ohos/router': { version: '1.0.0' }, '@ohos/hypium': '1.0.19' } }",
                ),
                file("entry/src/main/ets/pages/Index.ets", "const index = 1;\n"),
            ],
            discover_from: "entry/src/main/ets/pages",
            nested: "entry/src/main/ets/pages",
        },
        Case {
            name: "multi-module-aliases",
            files: vec![
                file(
                    "build-profile.json5",
                    r#"{
                        modules: [
                            { name: 'phone', srcPath: './features/phone', targets: [{ name: 'default' }] },
                            { name: 'wearable', srcPath: './wearable_module', targets: [{ name: 'default' }] },
                            { name: 'entry', srcPath: './entry' },
                        ],
                        products: [{ name: 'default' }, { name: 'tablet' }],
                        app: { products: [{ name: 'app-default' }] },
                    }"#,
                ),
                file(
                    "features/phone/src/main/module.json5",
                    "{ module: { name: 'phone', type: 'entry', language: 'ets', srcEntry: './ets/PhoneAbility.ets', abilities: [{ name: 'PhoneAbility' }] } }",
                ),
                file(
                    "wearable_module/src/main/module.json5",
                    "{ module: { name: 'wearable', type: 'entry', language: 'ts', abilities: [{ name: 'WearableAbility' }] } }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'feature', language: 'ets', dependencies: [{ moduleName: 'phone' }, { moduleName: 'missing' }] } }",
                ),
                file(
                    "features/phone/oh-package.json5",
                    "{ name: '@example/phone', version: '1.0.0' }",
                ),
                file(
                    "wearable_module/oh-package.json5",
                    "{ name: '@example/wearable', version: '1.0.0' }",
                ),
            ],
            discover_from: "features/phone/src/main",
            nested: "features/phone/src/main",
        },
        Case {
            name: "module-level-build-profile",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
                ),
                file("entry/build-profile.json5", "{ targets: [] }"),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry' } }",
                ),
            ],
            discover_from: "entry/src/main",
            nested: "entry/src/main",
        },
        Case {
            name: "missing-unknown-fields",
            files: vec![
                file(
                    "build-profile.json5",
                    r#"{
                        modules: [{
                            name: 'entry',
                            srcPath: './entry',
                            unknownModuleField: { nested: true },
                            targets: [{ name: 'default', unknownTargetField: 7 }],
                        }],
                        unknownTopLevel: 'ignored',
                    }"#,
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry', unknownField: { x: 1 } } }",
                ),
                file(
                    "entry/oh-package.json5",
                    "{ name: '@example/entry', unknownPackageField: [] }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "empty-modules",
            files: vec![
                file("build-profile.json5", "{ modules: [], products: [] }"),
                file(
                    "AppScope/app.json5",
                    "{ app: { bundleName: 'com.example.empty' } }",
                ),
            ],
            discover_from: ".",
            nested: ".",
        },
        Case {
            name: "no-modules-key",
            files: vec![file("build-profile.json5", "{ products: [] }")],
            discover_from: ".",
            nested: ".",
        },
        Case {
            name: "modules-not-array",
            files: vec![file("build-profile.json5", "{ modules: {} }")],
            discover_from: ".",
            nested: ".",
        },
        Case {
            name: "entry-without-name",
            files: vec![file(
                "build-profile.json5",
                "{ modules: [{ srcPath: './missing-name' }, { name: 'entry', srcPath: './entry' }] }",
            )],
            discover_from: ".",
            nested: ".",
        },
        Case {
            name: "duplicate-module-names",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', srcPath: './first' }, { name: 'entry', srcPath: './second' }] }",
                ),
                file(
                    "first/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry', abilities: [{ name: 'FirstAbility' }] } }",
                ),
                file(
                    "second/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry', abilities: [{ name: 'SecondAbility' }] } }",
                ),
            ],
            discover_from: ".",
            nested: "first/src/main",
        },
        Case {
            name: "missing-srcpath",
            files: vec![
                file("build-profile.json5", "{ modules: [{ name: 'entry' }] }"),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry' } }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "escaping-srcpath",
            files: vec![file(
                "build-profile.json5",
                "{ modules: [{ name: 'escape', srcPath: '../outside' }] }",
            )],
            discover_from: ".",
            nested: ".",
        },
        Case {
            name: "missing-source-root",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry', language: 'ets' } }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "default-srcpath",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', targets: [{ name: 'default' }] }] }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry' } }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "flat-module-manifest",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ name: 'entry', type: 'entry', deviceTypes: ['phone'], language: 'ts', srcEntry: './ts/Entry.ets', abilities: [{ name: 'FlatAbility' }] }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "types-only-manifest",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ type: 'entry', abilities: [{ name: 'OnlyAbility' }] }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "invalid-build-profile",
            files: vec![file("build-profile.json5", "{ broken:")],
            discover_from: ".",
            nested: ".",
        },
        Case {
            name: "invalid-module-manifest",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', srcPath: './entry' }, { name: 'library', srcPath: './library' }] }",
                ),
                file("entry/src/main/module.json5", "{ broken:"),
                file(
                    "library/src/main/module.json5",
                    "{ module: { name: 'library', type: 'har' } }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "products-at-top-level",
            files: vec![
                file(
                    "build-profile.json5",
                    r#"{
                        modules: [{
                            name: 'entry',
                            srcPath: './entry',
                            targets: [
                                { name: 'default' },
                                { name: 'default', applyToProducts: ['tablet'] },
                                { name: 'tablet', applyToProducts: ['tablet'] },
                                { name: 'phone' },
                                { name: 'ohosTest' },
                                { name: 'empty', applyToProducts: [] },
                            ],
                        }],
                        products: [
                            { name: 'default', buildOption: { strictMode: { caseSensitiveCheck: true } } },
                            { name: 'tablet' },
                        ],
                        compileSdkVersion: '5.0.0(12)',
                    }"#,
                ),
                file(
                    "AppScope/app.json5",
                    "{ app: { bundleName: 'com.example.products' } }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry', language: 'ets', abilities: [{ name: 'EntryAbility' }] } }",
                ),
                file("entry/src/default/resources/base/element/string.json", "{}"),
                file("entry/src/tablet/resources/base/element/string.json", "{}"),
                file("entry/src/phone/resources/base/element/string.json", "{}"),
                file("entry/src/empty/resources/base/element/string.json", "{}"),
                file(
                    "entry/src/ohosTest/resources/base/element/string.json",
                    "{}",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "products-under-app",
            files: vec![
                file(
                    "build-profile.json5",
                    r#"{
                        modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'tablet', applyToProducts: ['tablet'] }] }],
                        app: {
                            compileSdkVersion: '5.0.0(12)',
                            compatibleSdkVersion: '4.1.0(11)',
                            products: [
                                { name: 'tablet', buildOption: { compileSdkVersion: '6.0.0(20)', targetSdkVersion: '6.0.0(20)', strictMode: { caseSensitiveCheck: false } } },
                            ],
                        },
                    }"#,
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'entry', language: 'ets' } }",
                ),
                file("entry/src/tablet/resources/base/element/string.json", "{}"),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "no-app-scope",
            files: vec![
                file(
                    "build-profile.json5",
                    "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
                ),
                file(
                    "entry/src/main/module.json5",
                    "{ module: { name: 'entry', type: 'shared', language: 'ets' } }",
                ),
                file(
                    "entry/oh-package.json5",
                    "{ name: '@example/entry', version: '1.0.0', dependencies: { dep: 'file:../dep' } }",
                ),
            ],
            discover_from: ".",
            nested: "entry/src/main",
        },
        Case {
            name: "empty-directory",
            files: vec![],
            discover_from: ".",
            nested: ".",
        },
    ]
}

fn sdk_json(sdk: &arkts_lsp::project::SdkVersions) -> Value {
    json!({
        "compile": sdk.compile,
        "compatible": sdk.compatible,
        "target": sdk.target,
    })
}

fn path_json(path: &Path) -> Value {
    Value::String(path.display().to_string())
}

fn project_json(project: &Project) -> Value {
    json!({
        "root": path_json(&project.root),
        "bundle_name": project.bundle_name,
        "modules": project
            .modules
            .iter()
            .map(|module| {
                json!({
                    "name": module.name,
                    "source_dir": path_json(&module.source_dir),
                    "targets": module.targets,
                })
            })
            .collect::<Vec<_>>(),
    })
}

fn capture<T: fmt::Debug>(result: anyhow::Result<T>) -> Value {
    match result {
        Ok(value) => json!({ "ok": format!("{value:?}") }),
        Err(error) => json!({ "error": format!("{error:#}") }),
    }
}

fn cli_snapshot(case: &Case, root: &Path) -> Value {
    let discover = capture(Project::discover(&root.join(case.discover_from)));
    let load = match Project::load(root.to_path_buf()) {
        Ok(project) => {
            let names = project
                .modules
                .iter()
                .map(|module| module.name.clone())
                .collect::<Vec<_>>()
                .join(",");
            let first_target = project.modules.iter().find_map(|module| {
                module
                    .targets
                    .first()
                    .map(|target| (module.name.clone(), target.clone()))
            });
            let mut specs = BTreeMap::new();
            specs.insert("all", capture(project.module_specs(&[])));
            specs.insert(
                "names",
                capture(project.module_specs(std::slice::from_ref(&names))),
            );
            specs.insert(
                "first-target",
                capture(project.module_specs(&[first_target.as_ref().map_or_else(
                    || "entry@default".to_owned(),
                    |(name, target)| format!("{name}@{target}"),
                )])),
            );
            specs.insert(
                "missing",
                capture(project.module_specs(&["missing".to_owned()])),
            );

            let nested = root.join(case.nested);
            let mut install = BTreeMap::new();
            install.insert("root", capture(project.install_specs(&[], root)));
            install.insert("nested", capture(project.install_specs(&[], &nested)));
            install.insert(
                "explicit",
                capture(project.install_specs(&["missing".to_owned()], root)),
            );

            let mut from = BTreeMap::new();
            from.insert("root", json!(project.modules_from(&[], root)));
            from.insert("nested", json!(project.modules_from(&[], &nested)));
            from.insert(
                "requested",
                json!(project.modules_from(std::slice::from_ref(&names), &nested)),
            );

            let mut run = BTreeMap::new();
            run.insert("auto", capture(project.run_target(&[], None)));
            run.insert(
                "ability",
                capture(project.run_target(&[], Some("EntryAbility"))),
            );
            run.insert(
                "missing-ability",
                capture(project.run_target(&[], Some("MissingAbility"))),
            );

            json!({
                "ok": {
                    "project": project_json(&project),
                    "module_specs": specs,
                    "install_specs": install,
                    "modules_from": from,
                    "run_target": run,
                    "completions": {
                        // The public completion entries discover the project
                        // from the process working directory. This oracle
                        // projects the same derivation from an explicit
                        // `Project`, which is the whole of their answer once
                        // discovery has run.
                        "modules": completion_modules_for(&project),
                        "products": completion_products_for(&project),
                        "build_modes": build_modes_for(Some(&project)),
                        "abilities": completion_abilities_for(&project),
                    },
                }
            })
        }
        Err(error) => json!({ "error": format!("{error:#}") }),
    };
    json!({
        "discover": discover,
        "load": load,
    })
}

/// A filesystem `InputView`: the LSP's production views are frozen/loader
/// backed, but for a static fixture this is the same observation with the same
/// path identity (the plan and dependency queries are pure over it).
fn completion_modules_for(project: &Project) -> Vec<String> {
    project
        .modules
        .iter()
        .flat_map(|module| {
            let mut values = vec![module.name.clone()];
            values.extend(
                module
                    .targets
                    .iter()
                    .map(|target| format!("{}@{target}", module.name)),
            );
            values
        })
        .collect()
}

fn completion_products_for(project: &Project) -> Vec<String> {
    let mut values = profile_names_for(project, "products");
    if values.is_empty() {
        values.push("default".to_owned());
    }
    values
}

fn completion_abilities_for(project: &Project) -> Vec<String> {
    project.modules.iter().flat_map(module_abilities).collect()
}

struct FsView {
    root: PathBuf,
}

impl fmt::Debug for FsView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FsView")
            .field("root", &self.root)
            .finish()
    }
}

impl InputView for FsView {
    fn dir(&self, dir: &Path) -> Option<DirListing> {
        let entries = fs::read_dir(dir).ok()?;
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut other = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.is_file() {
                files.push(path);
            } else {
                other.push(path);
            }
        }
        Some(DirListing::new(files, dirs, other))
    }

    fn answer_dir(&self, dir: &Path) -> DirAnswer {
        match self.dir(dir) {
            Some(listing) => DirAnswer::Listed(listing),
            None => DirAnswer::Missing,
        }
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        fs::read_to_string(file).ok().map(Arc::from)
    }

    fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        self.text(file)
    }
}

fn lsp_snapshot(discover_path: &Path) -> Value {
    let view = FsView {
        root: discover_path.to_path_buf(),
    };
    match ProjectModel::discover(discover_path) {
        Ok(model) => {
            let dependencies = model
                .modules
                .iter()
                .map(|module| {
                    (
                        module.name.clone(),
                        model
                            .module_dependencies(&view, &module.name)
                            .into_iter()
                            .map(|dependency| {
                                json!({
                                    "name": dependency.name,
                                    "root": dependency.root.as_deref().map(path_json),
                                    "spelling": dependency.spelling.name(),
                                })
                            })
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            let plan = ProductPlan::of(&model, &view, &ProductLimits::default());
            let source_sets = model
                .modules
                .iter()
                .map(|module| {
                    (
                        module.name.clone(),
                        plan.source_sets_of(&module.name)
                            .iter()
                            .map(|fact| {
                                json!({
                                    "name": fact.name,
                                    "applies_to": fact.applies_to,
                                    "root": path_json(&fact.root),
                                    "resource_root": path_json(&fact.resource_root),
                                })
                            })
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            json!({
                "ok": {
                    "root": path_json(&model.root),
                    "workspace_uri": model.workspace_uri,
                    "modules": model
                        .modules
                        .iter()
                        .map(|module| {
                            json!({
                                "name": module.name,
                                "root": path_json(&module.root),
                                "source_root": path_json(&module.source_root),
                                "language": format!("{:?}", module.language),
                                "dependencies": module.dependencies,
                                "oh_modules_roots": module.oh_modules_roots.iter().map(|path| path_json(path)).collect::<Vec<_>>(),
                                "sdk": module.sdk.as_ref().map(sdk_json),
                            })
                        })
                        .collect::<Vec<_>>(),
                    "products": model
                        .products
                        .iter()
                        .map(|product| json!({ "name": product.name, "modules": product.modules }))
                        .collect::<Vec<_>>(),
                    "sdk": sdk_json(&model.sdk),
                    "issues": model
                        .issues
                        .iter()
                        .map(|issue| json!({ "severity": format!("{:?}", issue.severity), "message": issue.message }))
                        .collect::<Vec<_>>(),
                    "config_digest": model.config_digest,
                    "standalone_config_digest": lsp_config_digest(discover_path),
                    "case_sensitive_check": model.case_sensitive_check(&view),
                    "module_dependencies": dependencies,
                    "product_plan": {
                        "products": plan.products(),
                        "active": plan.active(),
                        "source_sets": source_sets,
                        "degraded": plan.degraded(),
                    },
                }
            })
        }
        Err(error) => json!({ "error": error.to_string() }),
    }
}

fn replace_in_value(value: &mut Value, replacements: &[(String, String)]) {
    match value {
        Value::String(text) => {
            for (from, to) in replacements {
                if text.contains(from) {
                    *text = text.replace(from, to);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_in_value(item, replacements);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                replace_in_value(item, replacements);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn stable_paths(value: &mut Value, root: &Path) {
    let mut replacements = vec![(root.display().to_string(), "<ROOT>".to_owned())];
    if let Ok(canonical) = root.canonicalize() {
        let canonical = canonical.display().to_string();
        if canonical != root.display().to_string() {
            replacements.push((canonical, "<ROOT>".to_owned()));
        }
    }
    // Longest first so a canonical path inside another spelling is replaced
    // whole rather than leaving a `..`-joined remainder.
    replacements.sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
    replace_in_value(value, &replacements);
}

fn write_fixture(case: &Case, root: &Path) {
    for (relative, body) in &case.files {
        let path = root.join(*relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }
    fs::create_dir_all(root.join(case.nested)).unwrap();
}

fn snapshot() -> Value {
    let mut matrix = serde_json::Map::new();
    for case in cases() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join(case.name);
        fs::create_dir_all(&root).unwrap();
        write_fixture(&case, &root);
        let discover_path = root.join(case.discover_from);
        let mut lsp = json!({ "root": lsp_snapshot(&root) });
        if discover_path != root {
            // The CLI walks parent directories; the LSP model never does. Put
            // both answers in the oracle so the difference is visible.
            lsp["from_cli_discover_path"] = lsp_snapshot(&discover_path);
        }
        let mut projection = json!({
            "cli": cli_snapshot(&case, &root),
            "lsp": lsp,
        });
        stable_paths(&mut projection, &root);
        matrix.insert(case.name.to_owned(), projection);
    }
    json!({
        "schema": "hapx project model parity v1",
        "cases": Value::Object(matrix),
    })
}

/// The oracle stores the CLI `Project` debug spelling, where Windows doubles
/// every path separator; the golden projection is POSIX. The model rules are
/// platform-independent and stay pinned by this test on Unix.
#[test]
fn the_cli_and_lsp_project_projections_match_the_base_head_snapshot() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(GOLDEN);
    let actual = snapshot();
    if std::env::var_os("HAPX_PARITY_BLESS").is_some() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, serde_json::to_string_pretty(&actual).unwrap() + "\n").unwrap();
        eprintln!("blessed {} ( base-HEAD oracle)", path.display());
        return;
    }
    let golden: Value = serde_json::from_str(
        &fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
    )
    .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
    assert_eq!(
        actual,
        golden,
        "the shared project model changed an observable CLI or LSP projection; \
         the base-HEAD oracle is {} (regenerate only with HAPX_PARITY_BLESS=1 and a reviewed diff)",
        path.display()
    );
}
