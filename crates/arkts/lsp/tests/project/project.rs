//! Pure unit tests for the project module (design §8.1).
//!
//! Manifest parsing is exercised with explicit strings; discovery is tested
//! against hermetic fixture projects copied into tempdirs. The fixture corpus
//! has no generated golden files, so these tests assert structural properties
//! directly.
//!
//! Fixture discovery and copying come from `arkts-lsp-test-support`: the
//! shared helpers live in a dev-only library crate, so a binary that uses only
//! some of them is not a `dead_code` error and there is no local copy to
//! drift.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use arkts_lsp::project::collect_files;
use arkts_lsp::project::manifest::{
    ManifestError, ModuleDependencySpelling, SdkVersions, parse_app_json5, parse_build_profile,
    parse_lock_json5, parse_module_json5, parse_oh_package,
};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::project::model::ProjectSeverity;
use arkts_lsp::project::model::config_digest;
use arkts_lsp::project::walk_and_collect_with_cancellation;
use arkts_lsp::project::{CANCEL_CHECK_ENTRIES, WalkBudget, walk_and_collect};
use arkts_lsp::text::LanguageKind;
use arkts_lsp::text::path_to_uri;
use arkts_lsp::text::uri_to_path;
use arkts_lsp_test_support::fixtures::{copy_dir, fixture_root_in, load_cases_in};
use serde::Deserialize;

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// ---------------------------------------------------------------------------
// Fixture-specific metadata and helpers; directory walking/copying is shared.
// ---------------------------------------------------------------------------

/// Fixture metadata (`case.json`); strict JSON per design §7.
#[derive(Debug, Clone, Deserialize)]
struct Case {
    #[serde(default)]
    tags: Vec<String>,
    request: String,
}

impl Case {
    fn load(dir: &Path) -> Result<Case, Box<dyn std::error::Error>> {
        let text = std::fs::read_to_string(dir.join("case.json"))?;
        let case: Case = serde_json::from_str(&text)?;
        Ok(case)
    }
}

/// `tests/fixtures/project`, resolved against this crate's manifest dir.
fn fixture_root() -> PathBuf {
    fixture_root_in(env!("CARGO_MANIFEST_DIR"), "project")
}

/// All fixture case dirs, sorted by name.
fn load_cases() -> Vec<PathBuf> {
    load_cases_in(&fixture_root())
}

/// Copy `project/` from the case dir into a fresh tempdir and return it.
fn project_tempdir(case_dir: &Path) -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    copy_dir(&case_dir.join("project"), temp.path());
    temp
}

fn fixture_dir(name: &str) -> PathBuf {
    let cases = load_cases();
    let dir = cases
        .iter()
        .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some(name))
        .unwrap_or_else(|| panic!("fixture `{name}` not found in tests/fixtures/project"));
    dir.clone()
}

/// Discover the named fixture (copied to a fresh tempdir) and return the
/// model plus the tempdir so it stays alive.
fn discover_fixture(name: &str) -> (tempfile::TempDir, ProjectModel) {
    let temp = project_tempdir(&fixture_dir(name));
    let model = ProjectModel::discover(temp.path())
        .unwrap_or_else(|err| panic!("fixture `{name}` failed discovery: {err}"));
    (temp, model)
}

/// Assert that discovering a fixture returns a hard error whose message
/// starts with `message_prefix` and whose field is `field`.
fn assert_fixture_error(name: &str, field: Option<&str>, message_prefix: &str) {
    let temp = project_tempdir(&fixture_dir(name));
    let err = ProjectModel::discover(temp.path()).expect_err(name);
    assert!(
        err.message.starts_with(message_prefix),
        "fixture `{name}`: expected message starting with `{message_prefix}`, got `{}`",
        err.message
    );
    assert_eq!(
        err.field.as_deref(),
        field,
        "fixture `{name}` field context"
    );
}

fn parse_err(result: Result<impl std::fmt::Debug, ManifestError>, field: &str) -> ManifestError {
    let err = result.expect_err("expected a manifest error");
    assert_eq!(err.field.as_deref(), Some(field), "field context");
    err
}

// ---------------------------------------------------------------------------
// Pure manifest parsing.
// ---------------------------------------------------------------------------

#[test]
fn parse_build_profile_minimal() {
    let text = r#"{
        "app": { "signingConfigs": [] },
        "modules": [
            { "name": "entry", "srcPath": "./entry", "targets": [{ "name": "default" }] }
        ]
    }"#;
    let profile = parse_build_profile(text, Path::new("/p/build-profile.json5")).unwrap();
    assert_eq!(profile.modules.len(), 1);
    assert_eq!(profile.modules[0].name, "entry");
    assert_eq!(profile.modules[0].src_path, "./entry");
    assert_eq!(
        profile.modules[0].targets,
        [arkts_lsp::project::TargetRef {
            name: "default".to_string(),
            apply_to_products: None,
        }]
    );
    assert!(profile.products.is_empty());
    assert!(profile.sdk.compile.is_none());
}

#[test]
fn parse_build_profile_keeps_an_absent_binding_apart_from_a_declared_one() {
    // `applyToProducts` absent, declared empty and declared with products are
    // three different facts: the first is the `default` product's target, the
    // second is no product's, and only the document can tell them apart.
    let text = r#"{
        "modules": [{ "name": "entry", "srcPath": "./entry", "targets": [
            { "name": "unbound" },
            { "name": "empty", "applyToProducts": [] },
            { "name": "bound", "applyToProducts": ["default", "beta"] }
        ]}]
    }"#;
    let profile = parse_build_profile(text, Path::new("/p/build-profile.json5")).unwrap();
    let bindings: Vec<(String, Option<Vec<String>>)> = profile.modules[0]
        .targets
        .iter()
        .map(|target| (target.name.clone(), target.apply_to_products.clone()))
        .collect();
    assert_eq!(
        bindings,
        [
            ("unbound".to_string(), None),
            ("empty".to_string(), Some(Vec::new())),
            (
                "bound".to_string(),
                Some(vec!["default".to_string(), "beta".to_string()])
            ),
        ]
    );
}

#[test]
fn parse_build_profile_missing_modules_is_error() {
    let err = parse_err(
        parse_build_profile(r#"{ "app": { "signingConfigs": [] } }"#, Path::new("/p")),
        "modules",
    );
    assert_eq!(err.message, "missing required field `modules`");
}

#[test]
fn parse_build_profile_missing_module_fields_are_errors() {
    let err = parse_err(
        parse_build_profile(
            r#"{ "modules": [{ "srcPath": "./entry" }] }"#,
            Path::new("/p"),
        ),
        "modules[0].name",
    );
    assert_eq!(err.message, "missing required field `name`");

    let err = parse_err(
        parse_build_profile(r#"{ "modules": [{ "name": "entry" }] }"#, Path::new("/p")),
        "modules[0].srcPath",
    );
    assert_eq!(err.message, "missing required field `srcPath`");
}

#[test]
fn parse_build_profile_invalid_json5_reports_syntax() {
    let err = parse_build_profile("{ modules: [ ", Path::new("/p")).expect_err("syntax error");
    assert!(err.field.is_none());
    assert!(err.message.starts_with("invalid JSON5:"));
}

#[test]
fn parse_build_profile_duplicate_module_names_is_error() {
    let err = parse_err(
        parse_build_profile(
            r#"{
                "modules": [
                    { "name": "entry", "srcPath": "./entry" },
                    { "name": "entry", "srcPath": "./entry2" }
                ]
            }"#,
            Path::new("/p"),
        ),
        "modules[1].name",
    );
    assert_eq!(
        err.message,
        "duplicate module name `entry` (first declared at modules[0])"
    );
}

#[test]
fn parse_build_profile_products_and_sdk() {
    let text = r#"{
        "compileSdkVersion": "5.0.0(12)",
        "modules": [{ "name": "entry", "srcPath": "./entry" }],
        "products": [
            { "name": "default", "modules": ["entry"], "buildOption": { "targetSdkVersion": "5.0.0(12)" } }
        ]
    }"#;
    let profile = parse_build_profile(text, Path::new("/p")).unwrap();
    assert_eq!(profile.products.len(), 1);
    assert_eq!(profile.products[0].name, "default");
    assert_eq!(profile.products[0].modules, ["entry"]);
    assert_eq!(profile.sdk.compile.as_deref(), Some("5.0.0(12)"));
    assert_eq!(profile.sdk.target.as_deref(), Some("5.0.0(12)"));
    assert!(profile.sdk.compatible.is_none());
}

#[test]
fn parse_build_profile_app_sdk_fallback() {
    let text = r#"{
        "app": { "compatibleSdkVersion": "4.1.0(11)", "signingConfigs": [] },
        "modules": [{ "name": "entry", "srcPath": "./entry" }]
    }"#;
    let profile = parse_build_profile(text, Path::new("/p")).unwrap();
    assert_eq!(profile.sdk.compatible.as_deref(), Some("4.1.0(11)"));
}

#[test]
fn parse_build_profile_missing_product_name_is_error() {
    let err = parse_err(
        parse_build_profile(
            r#"{ "modules": [], "products": [{ "modules": [] }] }"#,
            Path::new("/p"),
        ),
        "products[0].name",
    );
    assert_eq!(err.message, "missing required field `name`");
}

#[test]
fn parse_app_json5_wrapped_and_flat() {
    let wrapped = parse_app_json5(
        r#"{ "app": { "bundleName": "com.example.demo", "versionCode": 1000000, "versionName": "1.0.0" } }"#,
        Path::new("/p/AppScope/app.json5"),
    )
    .unwrap();
    assert_eq!(wrapped.bundle_name.as_deref(), Some("com.example.demo"));
    assert_eq!(wrapped.version_code, Some(1_000_000));
    assert_eq!(wrapped.version_name.as_deref(), Some("1.0.0"));

    let flat = parse_app_json5(
        r#"{ "bundleName": "flat.example", "versionCode": 2 }"#,
        Path::new("/p/AppScope/app.json5"),
    )
    .unwrap();
    assert_eq!(flat.bundle_name.as_deref(), Some("flat.example"));
    assert_eq!(flat.version_code, Some(2));
    assert!(flat.version_name.is_none());
}

/// The real Stage shape: the module body is nested under `module`. Reading the
/// document as if the body were flat dropped every one of these fields and
/// answered with an empty manifest.
#[test]
fn parse_module_json5_reads_the_stage_module_wrapper() {
    let manifest = parse_module_json5(
        r#"{
            "module": {
                "name": "entry",
                "deviceTypes": ["phone"],
                "language": "ts",
                "srcEntry": "./ts/Entry.ts"
            }
        }"#,
        Path::new("/p/entry/src/main/module.json5"),
    )
    .unwrap();
    assert_eq!(manifest.name, "entry");
    assert_eq!(manifest.device_types, ["phone"]);
    assert_eq!(manifest.language.as_deref(), Some("ts"));
    assert_eq!(manifest.src_entry.as_deref(), Some("./ts/Entry.ts"));
    assert!(manifest.dependencies.is_empty());
}

/// The wrapper is the Stage body and wins over a top-level duplicate, so a
/// document cannot shadow the real fields with a stray flat key.
#[test]
fn parse_module_json5_keeps_the_wrapper_over_a_flat_duplicate() {
    let manifest = parse_module_json5(
        r#"{
            "name": "flat-entry",
            "language": "ets",
            "module": { "name": "wrapped-entry", "language": "ts" }
        }"#,
        Path::new("/p/entry/src/main/module.json5"),
    )
    .unwrap();
    assert_eq!(manifest.name, "wrapped-entry");
    assert_eq!(manifest.language.as_deref(), Some("ts"));
}

/// A wrapper that declares only its `name`: the optional fields stay empty and
/// the Stage keys this parser does not model are ignored, never misread.
#[test]
fn parse_module_json5_missing_optional_fields_and_unknown_keys() {
    let manifest = parse_module_json5(
        r#"{
            "module": {
                "name": "entry",
                "type": "entry",
                "mainElement": "EntryAbility",
                "pages": "$profile:main_pages",
                "abilities": [{ "name": "EntryAbility", "srcEntry": "./ets/a.ets" }],
                "virtualMachine": "ark",
            }
        }"#,
        Path::new("/p/entry/src/main/module.json5"),
    )
    .unwrap();
    assert_eq!(manifest.name, "entry");
    assert!(manifest.device_types.is_empty());
    assert!(manifest.language.is_none());
    assert!(manifest.src_entry.is_none());
    assert!(manifest.dependencies.is_empty());

    // The wrapper may be the only structural fact a document has: an empty
    // Stage body is still a module manifest, and it declares no optional field.
    let empty = parse_module_json5(
        r#"{ "module": {} }"#,
        Path::new("/p/entry/src/main/module.json5"),
    )
    .unwrap();
    assert_eq!(empty.name, "");
    assert!(empty.device_types.is_empty());
    assert!(empty.language.is_none());
    assert!(empty.src_entry.is_none());
    assert!(empty.dependencies.is_empty());
}

/// The flat spelling predates the Stage wrapper and stays readable as a
/// **documented compatibility path** — but only for a document that actually
/// spells a module field; a flat document that spells none is reported below.
#[test]
fn parse_module_json5_reads_the_documented_flat_compatibility_spelling() {
    let manifest = parse_module_json5(
        r#"{
            "name": "entry",
            "type": "entry",
            "srcEntry": "./ets/entryability/EntryAbility.ets",
            "language": "ets",
            "deviceTypes": ["phone", "tablet", "2in1"]
        }"#,
        Path::new("/p/entry/src/main/module.json5"),
    )
    .unwrap();
    assert_eq!(manifest.name, "entry");
    assert_eq!(manifest.language.as_deref(), Some("ets"));
    assert_eq!(manifest.device_types, ["phone", "tablet", "2in1"]);
    assert_eq!(
        manifest.src_entry.as_deref(),
        Some("./ets/entryability/EntryAbility.ets")
    );
}

/// A document with no module body is a structured error, not an empty
/// manifest: an `app.json5` handed in as a `module.json5`, or a document whose
/// wrapper key is misspelled, must be diagnosable.
#[test]
fn parse_module_json5_without_a_module_body_is_reported() {
    let path = Path::new("/p/entry/src/main/module.json5");

    let err = parse_err(parse_module_json5("{}", path), "module");
    assert_eq!(err.message, "missing required field `module`");
    assert!(err.to_string().contains("/p/entry/src/main/module.json5"));

    let err = parse_err(
        parse_module_json5(r#"{ "app": { "bundleName": "com.example" } }"#, path),
        "module",
    );
    assert_eq!(err.message, "missing required field `module`");
    assert!(err.to_string().contains("/p/entry/src/main/module.json5"));
}

/// Wrong field types and broken JSON5 carry the manifest path, so a discovery
/// warning can name the file it read ( failure path).
#[test]
fn parse_module_json5_type_and_syntax_errors_name_the_path() {
    let path = Path::new("/p/entry/src/main/module.json5");

    let err = parse_module_json5(r#"{ "module": { "deviceTypes": "phone" } }"#, path)
        .expect_err("a scalar where the manifest declares a list is a type error");
    assert!(err.field.is_none());
    assert!(err.message.starts_with("invalid JSON5:"));
    assert!(err.to_string().contains("/p/entry/src/main/module.json5"));

    let err = parse_module_json5(r#"{ "module": { "name": "entry", "#, path)
        .expect_err("an unterminated document is a syntax error");
    assert!(err.field.is_none());
    assert!(err.message.starts_with("invalid JSON5:"));
    assert!(err.to_string().contains("/p/entry/src/main/module.json5"));
}

/// The two HSP spellings are parsed as **declared** — the parser keeps what
/// the manifest said and does not resolve it, because resolution is the project
/// model's job and it needs the module list.
#[test]
fn the_hsp_dependency_spellings_are_parsed_as_declared() {
    let profile = parse_build_profile(
        r#"{
            "modules": [
                { "name": "entry", "srcPath": "./entry",
                  "dependencies": [
                    { "srcPath": "./library", "targets": [{ "name": "default" }] },
                    { "moduleName": "elsewhere", "versionCode": 10000 },
                    { "targets": [] }
                  ] }
            ]
        }"#,
        Path::new("/p/build-profile.json5"),
    )
    .unwrap();
    let declared = &profile.modules[0].dependencies;
    assert_eq!(declared.len(), 2, "the entry that names nothing is dropped");
    assert_eq!(declared[0].src_path.as_deref(), Some("./library"));
    assert_eq!(
        declared[0].spelling(),
        ModuleDependencySpelling::ProjectPath
    );
    assert_eq!(declared[0].declared().as_deref(), Some("library"));
    assert_eq!(declared[1].module_name.as_deref(), Some("elsewhere"));
    assert_eq!(declared[1].spelling(), ModuleDependencySpelling::ModuleName);
    assert_eq!(declared[1].declared().as_deref(), Some("elsewhere"));

    let manifest = parse_module_json5(
        r#"{
            "module": {
                "name": "entry",
                "dependencies": [ { "moduleName": "library", "versionCode": 10000 } ]
            }
        }"#,
        Path::new("/p/entry/src/main/module.json5"),
    )
    .unwrap();
    assert_eq!(manifest.dependencies.len(), 1);
    assert_eq!(
        manifest.dependencies[0].declared().as_deref(),
        Some("library")
    );
    assert!(
        parse_module_json5(r#"{ "module": { "name": "entry" } }"#, Path::new("/p"))
            .unwrap()
            .dependencies
            .is_empty()
    );
}

#[test]
fn parse_oh_package_merges_dev_dependencies() {
    let package = parse_oh_package(
        r#"{
            "name": "entry",
            "version": "1.0.0",
            "dependencies": { "@ohos/hypium": "1.0.19", "shared": "1.0.0" },
            "devDependencies": { "@ohos/mock": "2.0.0", "shared": "9.9.9" }
        }"#,
        Path::new("/p/entry/oh-package.json5"),
    )
    .unwrap();
    assert_eq!(package.name, "entry");
    assert_eq!(package.version, "1.0.0");
    let mut expected = BTreeMap::new();
    expected.insert("@ohos/hypium".to_string(), "1.0.19".to_string());
    expected.insert("@ohos/mock".to_string(), "2.0.0".to_string());
    // `dependencies` wins on conflicts.
    expected.insert("shared".to_string(), "1.0.0".to_string());
    assert_eq!(package.dependencies, expected);
}

#[test]
fn parse_lock_json5_packages() {
    let lock = parse_lock_json5(
        r#"{
            "lockfileVersion": 1,
            "packages": {
                "@ohos/hypium": { "version": "1.0.19", "integrity": "sha512-AbCg==" },
                "plain-pkg": "3.2.1"
            }
        }"#,
        Path::new("/p/entry/oh_modules/.ohpm/lock.json5"),
    )
    .unwrap();
    let mut expected = BTreeMap::new();
    expected.insert("@ohos/hypium".to_string(), "1.0.19".to_string());
    expected.insert("plain-pkg".to_string(), "3.2.1".to_string());
    assert_eq!(lock.packages, expected);
}

#[test]
fn manifest_error_display_includes_path_and_field() {
    let err = parse_err(
        parse_build_profile(r#"{ "app": {} }"#, Path::new("/proj/build-profile.json5")),
        "modules",
    );
    let rendered = err.to_string();
    assert!(rendered.contains("modules"), "{rendered}");
    assert!(rendered.contains("/proj/build-profile.json5"), "{rendered}");
}

// ---------------------------------------------------------------------------
// File traversal.
// ---------------------------------------------------------------------------

#[test]
fn collect_files_skips_noise_and_keeps_oh_modules() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let write = |rel: &str, content: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write("build-profile.json5", "{}");
    write(".git/config", "x");
    write(".idea/workspace.xml", "x");
    write(".hvigor/cache/out.ets", "x");
    write("node_modules/pkg/index.js", "x");
    write("build/output.ets", "x");
    write("ohosTest/Test.ets", "x");
    write("oh_modules/.ohpm/lock.json5", "{}");
    write("oh_modules/@ohos/dep/index.d.ets", "x");
    write("entry/src/main/ets/pages/Index.ets", "x");
    write("entry/src/main/ets/util.ts", "x");
    write("README.md", "ignored");

    let (files, report) = collect_files(root, WalkBudget::default()).unwrap();
    assert!(
        !report.truncated,
        "a small fixture tree is enumerated whole"
    );
    let rel: Vec<String> = files
        .iter()
        .map(|file| {
            file.strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/")
        })
        .collect();
    assert_eq!(
        rel,
        [
            "build-profile.json5",
            "entry/src/main/ets/pages/Index.ets",
            "entry/src/main/ets/util.ts",
            "oh_modules/.ohpm/lock.json5",
            "oh_modules/@ohos/dep/index.d.ets",
        ]
    );
    assert_eq!(
        collect_files(root, WalkBudget::default()).unwrap(),
        (files, report)
    );
}

#[test]
fn collect_files_errors_on_missing_root() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("does-not-exist");
    assert!(collect_files(&missing, WalkBudget::default()).is_err());
}

/// A cancelled walk stops at its **checkpoint density**, not at the end of the
/// tree, and reports the stop as cancellation rather than as a budget
/// truncation.
///
/// The predicate is a counter, not a clock: the second read is the one that
/// fires, and the walk has visited exactly [`CANCEL_CHECK_ENTRIES`] entries at
/// that point (the root included). The tree holds three times that many, so a
/// walk that ignored the predicate would report a much larger prefix.
#[test]
fn a_cancelled_walk_stops_at_its_checkpoint_density() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for index in 0..CANCEL_CHECK_ENTRIES * 3 {
        std::fs::write(root.join(format!("file_{index:04}.ets")), "x").unwrap();
    }

    let calls = std::sync::atomic::AtomicUsize::new(0);
    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect_with_cancellation(
        root,
        &mut |path| seen.push(path.to_path_buf()),
        WalkBudget::default(),
        &|| calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 >= 2,
    );

    assert!(
        report.cancelled,
        "the predicate fired, so the walk says it was cancelled"
    );
    assert!(
        !report.truncated,
        "a stop is not a budget cut: the two facts stay distinct"
    );
    assert_eq!(
        report.entries, CANCEL_CHECK_ENTRIES,
        "the second checkpoint is the second read, after exactly one density window"
    );
    assert_eq!(
        seen.len(),
        CANCEL_CHECK_ENTRIES,
        "the visitor saw exactly the entries the report counted"
    );
    assert!(
        report.entries < CANCEL_CHECK_ENTRIES * 3,
        "the walk stopped strictly inside the tree"
    );

    // The same tree with a predicate that never fires walks every entry, and
    // the delegating `walk_and_collect` is that same walk.
    let full = walk_and_collect(root, &mut |_| {}, WalkBudget::default());
    let also_full =
        walk_and_collect_with_cancellation(root, &mut |_| {}, WalkBudget::default(), &|| false);
    assert_eq!(full, also_full);
    assert!(full.entries >= CANCEL_CHECK_ENTRIES * 3);
    assert!(!full.cancelled);
}

#[test]
fn walk_and_collect_visits_root_first_in_sorted_order() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("b")).unwrap();
    std::fs::write(root.join("b/f2.ets"), "x").unwrap();
    std::fs::write(root.join("f1.ets"), "x").unwrap();
    std::fs::create_dir_all(root.join("a")).unwrap();

    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(
        root,
        &mut |path| seen.push(path.to_path_buf()),
        WalkBudget::default(),
    );
    assert_eq!(seen.first().unwrap(), root);
    // Children visited depth-first, sorted: `a` dir before `b` dir before
    // `f1.ets` (files and dirs share one sorted sequence per directory).
    let after_root: Vec<String> = seen[1..]
        .iter()
        .map(|path| slash_path(path.strip_prefix(root).unwrap()))
        .collect();
    assert_eq!(after_root, ["a", "b", "b/f2.ets", "f1.ets"]);
    // The whole tree, under the default bounds: every entry counted once.
    assert_eq!(report.entries, 5);
    assert!(!report.truncated);
    assert_eq!(report.budget, WalkBudget::default());

    let mut second: Vec<PathBuf> = Vec::new();
    let second_report = walk_and_collect(
        root,
        &mut |path| second.push(path.to_path_buf()),
        WalkBudget::default(),
    );
    assert_eq!(second, seen);
    assert_eq!(second_report, report);
}

/// The depth cap bounds the walk, and the report says it did.
///
/// The tree is deeper than any real project and far deeper than the cap, so a
/// walk that ignored the cap would visit the bottom and report `truncated:
/// false`. Mutation evidence: dropping the `depth >= budget.max_depth` arm makes
/// this test fail in-process (`truncated` is `false` and the deepest visited
/// entry is the bottom directory, not the one at the cap), with no abort.
#[test]
fn walk_stops_at_the_depth_cap_and_says_so() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // 200 levels below the root: each level is one two-character name, so the
    // absolute path stays well inside the platform's path length limit.
    let mut deepest = root.to_path_buf();
    for _ in 0..200 {
        deepest.push("d");
    }
    std::fs::create_dir_all(&deepest).unwrap();

    let cap = WalkBudget::default().max_depth;
    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(
        root,
        &mut |path| seen.push(path.to_path_buf()),
        WalkBudget::default(),
    );

    assert!(
        report.truncated,
        "a tree past the cap is a prefix: {report:?}"
    );
    // The walk visits every directory level up to the cap and stops there: the
    // entry at the cap is visited but not listed, so nothing below it appears.
    let deepest_seen = seen
        .iter()
        .map(|path| path.components().count())
        .max()
        .expect("the root is visited");
    assert_eq!(deepest_seen, root.components().count() + cap);
    assert!(
        !seen.iter().any(|path| path.starts_with(&deepest)),
        "nothing below the cap is visited"
    );
    let message = report.truncation_message();
    assert!(
        message.contains("depth cap") && message.contains(&cap.to_string()),
        "the warning names the bound it hit: {message}"
    );
}

/// The entry cap bounds the walk, and the report says it did.
///
/// A tiny budget rather than a 100 000-entry fixture: the bound is a value the
/// walk is given, so a hermetic fixture can reach it. Mutation evidence: dropping
/// the `report.entries >= budget.max_entries` arm makes this test fail
/// in-process (`entries` is the whole tree and `truncated` is `false`).
#[test]
fn walk_stops_at_the_entry_cap_and_says_so() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for name in ["a.ets", "b.ets", "c.ets"] {
        std::fs::write(root.join(name), "x").unwrap();
    }
    std::fs::create_dir_all(root.join("d")).unwrap();
    std::fs::write(root.join("d/e.ets"), "x").unwrap();

    let budget = WalkBudget {
        max_depth: 8,
        max_entries: 3,
    };
    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(root, &mut |path| seen.push(path.to_path_buf()), budget);

    assert!(
        report.truncated,
        "a spent entry cap is a prefix: {report:?}"
    );
    assert_eq!(report.entries, 3, "the cap counts entries, not attempts");
    assert_eq!(seen.len(), 3, "a truncated walk visits exactly the budget");
    assert_eq!(report.budget, budget);
    let message = report.truncation_message();
    assert!(
        message.contains("entry cap") && message.contains("3"),
        "the warning names the bound it hit: {message}"
    );
}

/// A single **wide** directory is bounded by the remaining budget, not by its
/// width: the walk retains only the smallest children it could still visit and
/// trims the work stack to the same budget.
///
/// `peak_pending` is the **work stack's** high-water mark, and it is the
/// observable this test pins: with the pre-fix shape (the whole listing
/// `collect`ed, sorted and pushed before the cap is consulted) the root alone
/// pushes all 2 000 children, so `peak_pending` is 2 000 while the budget says
/// 3. The assertion is **exact**, so a walk that stopped reporting its stack
/// would redden rather than pass an upper bound. What it does not see is a
/// listing materialised and then truncated before the push — that bound is a
/// property of the loop's shape, registered as an unpinned residual in design
/// §12.3. This test claims the stack and the sorted prefix, and no more.
#[test]
fn walk_streams_a_wide_directory_within_its_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    const WIDTH: usize = 2_000;
    for index in 0..WIDTH {
        std::fs::write(root.join(format!("f{index:05}.ets")), "x").unwrap();
    }

    let budget = WalkBudget {
        max_depth: 8,
        max_entries: 3,
    };
    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(root, &mut |path| seen.push(path.to_path_buf()), budget);

    assert!(
        report.truncated,
        "a spent entry cap is a prefix: {report:?}"
    );
    assert_eq!(report.entries, 3);
    assert_eq!(seen.len(), 3);
    assert_eq!(
        report.peak_pending, 2,
        "the work stack holds exactly the two retained children: {report:?}"
    );
    // The retained set is the sorted prefix, not the filesystem's order: the
    // two smallest names are visited after the root.
    let names: Vec<String> = seen[1..]
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["f00000.ets", "f00001.ets"]);
}

/// Pending work is capped at what the budget can still visit, not only per
/// directory: a nested directory cannot make the stack hold more entries than
/// the walk could ever pop.
///
/// The shape: the root's four smallest children are kept, and the first of them
/// — a directory — contributes three more, so the stack would hold six entries
/// against a budget of five. The visited set is the same sorted prefix either
/// way, which is why `peak_pending` — the work stack's high-water mark, pinned
/// here exactly rather than by an upper bound — is the observable this pins.
#[test]
fn walk_trims_pending_work_to_the_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("a")).unwrap();
    for name in ["a/a1.ets", "a/a2.ets", "a/a3.ets"] {
        std::fs::write(root.join(name), "x").unwrap();
    }
    for name in ["b.ets", "c.ets", "d.ets", "e.ets"] {
        std::fs::write(root.join(name), "x").unwrap();
    }

    let budget = WalkBudget {
        max_depth: 8,
        max_entries: 5,
    };
    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(root, &mut |path| seen.push(path.to_path_buf()), budget);

    assert!(report.truncated, "{report:?}");
    assert_eq!(
        report.peak_pending, 4,
        "pending work holds exactly the budget's remaining reach: {report:?}"
    );
    let rel: Vec<String> = seen
        .iter()
        .map(|path| {
            path.strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/")
        })
        .collect();
    assert_eq!(
        rel,
        ["", "a", "a/a1.ets", "a/a2.ets", "a/a3.ets"],
        "the visited set is the sorted prefix, trimmed stack and all"
    );
}

/// A directory **at** the depth cap is only a truncation when it holds
/// something: an empty directory at the cap left nothing out, so the walk must
/// not report an incomplete file list for it.
///
/// The two arms are built side by side so the assertion cannot be satisfied by
/// a walk that simply never truncates at the depth cap: the non-empty tree
/// still reports the cap it hit.
#[test]
fn an_empty_directory_at_the_depth_cap_is_not_a_truncation() {
    let cap = WalkBudget::default().max_depth;

    let empty = tempfile::tempdir().unwrap();
    let mut deepest = empty.path().to_path_buf();
    for _ in 0..cap {
        deepest.push("d");
    }
    std::fs::create_dir_all(&deepest).unwrap();
    let report = walk_and_collect(empty.path(), &mut |_| {}, WalkBudget::default());
    assert!(
        !report.truncated,
        "an empty directory at the cap left nothing out: {report:?}"
    );

    let occupied = tempfile::tempdir().unwrap();
    let mut deepest = occupied.path().to_path_buf();
    for _ in 0..cap {
        deepest.push("d");
    }
    std::fs::create_dir_all(&deepest).unwrap();
    std::fs::write(deepest.join("below.ets"), "x").unwrap();
    let report = walk_and_collect(occupied.path(), &mut |_| {}, WalkBudget::default());
    assert!(
        report.truncated,
        "a directory at the cap that holds a file is a prefix: {report:?}"
    );
}

/// A **file** whose name is on the skip list is an ordinary entry: the skip
/// rule is about directories, and the streaming enumeration decides it by name
/// first, so this pins the case that optimisation must not swallow.
#[test]
fn a_file_named_like_a_skipped_directory_is_still_visited() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(root.join("build"), "x").unwrap();
    std::fs::write(root.join("keep.ets"), "x").unwrap();
    std::fs::create_dir_all(root.join("build-dir")).unwrap();

    let mut seen: Vec<String> = Vec::new();
    let report = walk_and_collect(
        root,
        &mut |path| {
            if let Ok(rel) = path.strip_prefix(root) {
                seen.push(slash_path(rel));
            }
        },
        WalkBudget::default(),
    );

    assert!(!report.truncated, "{report:?}");
    assert!(
        seen.iter().any(|path| path == "build"),
        "a file named `build` is visited: {seen:?}"
    );
    assert!(seen.iter().any(|path| path == "keep.ets"), "{seen:?}");
}

/// The skip list is a rule about a directory's **children**, never about the
/// walk root: a project checked out at a path whose final component is
/// `build`, `node_modules`, `.git` or any other skipped name is an ordinary
/// project and must discover. Before this guard the pop-time skip check also
/// fired on the root, so such a project enumerated **nothing**
/// (`entries == 0, truncated == false`) and `ProjectModel::discover` failed
/// with "missing required file build-profile.json5".
///
/// The child filter must stay in force, so the fixture also puts a source file
/// under a skipped-named subdirectory and asserts it is neither enumerated nor
/// descended into — the fix moves the skip decision, it does not weaken it.
#[test]
fn discover_visits_a_project_root_named_like_a_skipped_directory() {
    for root_name in [
        ".git",
        ".hvigor",
        ".idea",
        "build",
        "node_modules",
        "ohosTest",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(root_name);
        std::fs::create_dir_all(root.join("entry/src/main/ets")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(
            root.join("build-profile.json5"),
            r#"{ "modules": [{ "name": "entry", "srcPath": "./entry" }] }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("entry/src/main/ets/Index.ets"),
            "export const x = 1;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules/pkg/Dep.ets"),
            "export const y = 1;\n",
        )
        .unwrap();

        let (files, report) = collect_files(&root, WalkBudget::default()).unwrap();
        assert!(
            !report.truncated,
            "root `{root_name}`: an ordinary project is not truncated: {report:?}"
        );
        assert!(
            report.entries >= 3,
            "root `{root_name}`: the root and its children are visited: {report:?}"
        );
        let relative: Vec<String> = files
            .iter()
            .filter_map(|path| path.strip_prefix(&root).ok())
            .map(slash_path)
            .collect();
        assert!(
            relative
                .iter()
                .any(|path| path == "entry/src/main/ets/Index.ets"),
            "root `{root_name}`: the source file is enumerated: {relative:?}"
        );
        assert!(
            !relative.iter().any(|path| path.starts_with("node_modules")),
            "root `{root_name}`: a skipped-named child directory is still filtered: {relative:?}"
        );

        let model = ProjectModel::discover(&root)
            .unwrap_or_else(|err| panic!("root `{root_name}` must discover: {err}"));
        assert_eq!(model.module_names(), ["entry"], "root `{root_name}`");
    }
}

/// A symlink cycle terminates **without spending the budget**, because the
/// visited set is keyed on the directory's identity rather than on its spelling.
///
/// This is the guard for the identity set, and it is an in-process red: with a
/// lexical visited set (`visit_identity` replaced by `|path| path.to_path_buf()`)
/// every round of the cycle has a *new* spelling, so the walk descends
/// `<root>/alias/loop/alias/loop/…` until the platform's path length limit stops
/// it — roughly 150 rounds of the same directory. `truncated` stays `false`
/// there, so the red is the visit-count assertions: the looping link is seen
/// many times instead of once, and a `loop/loop` spelling appears. No abort.
#[cfg(unix)]
#[test]
fn walk_terminates_on_a_symlink_loop_without_truncating() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/Index.ets"), "x").unwrap();
    // A directory holding a link back to the project root: the classic loop.
    std::os::unix::fs::symlink(root, root.join("src/loop")).unwrap();
    // And a second link to the same directory, to show the identity set
    // collapses two spellings into one visit of the target.
    std::os::unix::fs::symlink(root.join("src"), root.join("alias")).unwrap();

    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(
        root,
        &mut |path| seen.push(path.to_path_buf()),
        WalkBudget::default(),
    );

    assert!(
        !report.truncated,
        "a symlink cycle must not spend the caps: {report:?}"
    );
    // The loop is visited as an entry (it is a real directory entry) but never
    // descended into, so no `<root>/src/loop/loop` appears. The messages report
    // counts and one offending path rather than the whole list: a lexical visited
    // set makes this list grow into the hundreds, and a red should be readable.
    let looping = seen.iter().filter(|path| path.ends_with("loop")).count();
    assert_eq!(
        looping,
        1,
        "the looping link is entered once, not {looping} times ({} entries seen)",
        seen.len()
    );
    let nested = seen
        .iter()
        .find(|path| path.to_string_lossy().contains("loop/loop"));
    assert!(
        nested.is_none(),
        "the loop is not followed, but this spelling was entered: {}",
        nested
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    );
    // `src` is reached twice (directly and through `alias`) and enumerated once.
    let files = seen
        .iter()
        .filter(|path| path.ends_with("Index.ets"))
        .count();
    assert_eq!(files, 1, "one file, one visit, not {files}");
    assert_eq!(seen.len(), report.entries);
}

/// A very deep tree is walked to its bottom when the budget allows it, which is
/// what the explicit work stack buys: depth costs heap, not stack frames.
///
/// Honest boundary: this test cannot redden the work stack itself. A hermetic
/// fixture cannot be deep enough to overflow a thread stack (the platform's path
/// length limit stops directory nesting around a few hundred levels, and a few
/// hundred frames do not overflow), so the recursion this replaces would pass
/// here too. What is reddened is the bound: see
/// [`walk_stops_at_the_depth_cap_and_says_so`], which fails in-process when the
/// depth cap is dropped.
#[test]
fn walk_reaches_the_bottom_of_a_deep_tree_within_its_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut deepest = root.to_path_buf();
    for _ in 0..200 {
        deepest.push("d");
    }
    std::fs::create_dir_all(&deepest).unwrap();
    std::fs::write(deepest.join("bottom.ets"), "x").unwrap();

    let budget = WalkBudget {
        max_depth: 256,
        max_entries: 1_000,
    };
    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(root, &mut |path| seen.push(path.to_path_buf()), budget);

    assert!(!report.truncated, "{report:?}");
    assert!(seen.contains(&deepest.join("bottom.ets")));
    assert_eq!(report.entries, 202, "200 directories, one file, one root");
}

/// `is_skipped_dir` matches an entry's **spelling**, not what it resolves to:
/// this pins the rule and the one way it can be bypassed, neither of which this
/// change alters.
///
/// A directory *named* `build` is skipped, and a link named something else that
/// points at it is not — so a skipped directory's contents are still reachable
/// through another spelling, and the skip list is a work-avoidance rule rather
/// than a boundary. The reverse holds too: a link *named* `ohosTest` pointing at
/// real sources is skipped with its target. The identity set changes neither
/// direction: skipping happens when a child is pushed, before any identity is
/// taken.
#[cfg(unix)]
#[test]
fn skipped_directories_are_matched_by_spelling_not_by_target() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/Index.ets"), "x").unwrap();
    std::fs::create_dir_all(root.join("build")).unwrap();
    std::fs::write(root.join("build/output.ets"), "x").unwrap();
    // A real `build` directory reached as `outputs`: entered, because the skip
    // list is applied to the name the entry has here.
    std::os::unix::fs::symlink(root.join("build"), root.join("outputs")).unwrap();
    // A source directory reached through a link *named* `ohosTest`: skipped by
    // spelling, so the target is never entered through this link.
    std::os::unix::fs::symlink(root.join("src"), root.join("ohosTest")).unwrap();

    let mut seen: Vec<PathBuf> = Vec::new();
    let report = walk_and_collect(
        root,
        &mut |path| seen.push(path.to_path_buf()),
        WalkBudget::default(),
    );
    assert!(!report.truncated, "{report:?}");

    let rel: Vec<String> = seen
        .iter()
        .map(|path| {
            path.strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !rel.iter().any(|path| path == "build"),
        "a directory named `build` is skipped: {rel:?}"
    );
    assert!(
        rel.iter().any(|path| path == "outputs/output.ets"),
        "a skipped directory is entered by another spelling: {rel:?}"
    );
    assert!(
        !rel.iter().any(|path| path.starts_with("ohosTest")),
        "a link named as a skipped directory is skipped with its target: {rel:?}"
    );
    assert!(
        rel.iter().any(|path| path == "src/Index.ets"),
        "the source directory is still enumerated under its own name: {rel:?}"
    );
}

// ---------------------------------------------------------------------------
// ProjectModel discovery.
// ---------------------------------------------------------------------------

#[test]
fn discover_minimal_valid_project() {
    let (_temp, model) = discover_fixture("minimal-valid");
    assert!(model.root.is_absolute());
    assert_eq!(uri_to_path(&model.workspace_uri), Some(model.root.clone()));

    assert_eq!(model.module_names(), ["entry"]);
    let module = &model.modules[0];
    assert_eq!(module.name, "entry");
    assert_eq!(module.language, LanguageKind::ArkTs);
    assert!(module.root.ends_with("entry"));
    assert!(module.source_root.ends_with("entry/src/main/ets"));
    assert!(module.dependencies.is_empty());
    assert!(module.oh_modules_roots.is_empty());
    assert!(module.sdk.is_none());

    // The `app.products` block mirrors a real HarmonyOS profile so the vendor
    // standard LSP session (standardIndex.js) indexes the project instead of
    // returning empty final diagnostics (indexTime 0 without products).
    assert_eq!(model.products.len(), 1);
    assert_eq!(model.products[0].name, "default");
    assert!(model.products[0].modules.is_empty());
    // Product-level SDK fields feed the project-wide resolution.
    assert_eq!(model.sdk.target.as_deref(), Some("6.0.2(22)"));
    assert_eq!(model.sdk.compatible.as_deref(), Some("6.0.2(22)"));
    assert!(model.sdk.compile.is_none());

    // Optional manifests are soft warnings, not errors, sorted by message.
    let messages: Vec<&str> = model
        .issues
        .iter()
        .map(|issue| issue.message.as_str())
        .collect();
    assert_eq!(
        messages,
        [
            "missing optional file entry/oh-package.json5",
            "missing optional file entry/oh_modules/.ohpm/lock.json5",
        ]
    );
    assert!(
        model
            .issues
            .iter()
            .all(|issue| issue.severity == ProjectSeverity::Warning)
    );
    assert_eq!(model.config_digest.len(), 64);
}

#[test]
fn discover_all_optional_files_has_no_issues() {
    let (_temp, model) = discover_fixture("all-optional-files");
    assert!(model.issues.is_empty());
    let module = &model.modules[0];
    assert_eq!(
        module.dependencies.get("@ohos/hypium").map(String::as_str),
        Some("1.0.19")
    );
    assert_eq!(
        module.dependencies.get("@ohos/mock").map(String::as_str),
        Some("2.0.0")
    );
    // `compileSdkVersion` from the `app` object fallback.
    assert_eq!(model.sdk.compile.as_deref(), Some("5.0.0(12)"));
}

#[test]
fn discover_module_with_oh_modules_roots() {
    let (_temp, model) = discover_fixture("module-oh-modules-dirs");
    assert!(model.issues.is_empty());
    let module = &model.modules[0];
    assert_eq!(module.oh_modules_roots.len(), 2);
    assert!(module.oh_modules_roots[0].ends_with("entry/oh_modules"));
    assert!(module.oh_modules_roots[1].ends_with("entry/oh_modules/default"));
}

#[test]
fn discover_language_and_ts_modules() {
    let (_temp, model) = discover_fixture("module-language-field");
    assert_eq!(model.modules[0].language, LanguageKind::ArkTs);

    // `ts-language-module` spells a Stage `module` body with an explicit `ts`
    // `language` and `srcEntry` while `src/main/ets` **also** exists, so the
    // source root and the language both have to come from the wrapper: a
    // reader that dropped it would fall back to the `ets` directory and answer
    // `ArkTs`.
    let (_temp, model) = discover_fixture("ts-language-module");
    assert_eq!(model.modules[0].language, LanguageKind::TypeScript);
    assert!(model.modules[0].source_root.ends_with("entry/src/main/ts"));
    let module_root = &model.modules[0].root;
    assert!(module_root.join("src/main/ets").is_dir());
    assert!(module_root.join("src/main/ts").is_dir());

    // No `language` field; derived from the existing `src/main/ts` dir.
    let (_temp, model) = discover_fixture("ts-only-sources");
    assert_eq!(model.modules[0].language, LanguageKind::TypeScript);
    assert!(model.modules[0].source_root.ends_with("entry/src/main/ts"));
}

#[test]
fn discover_missing_source_root_warns() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(
        root.join("build-profile.json5"),
        r#"{ "modules": [{ "name": "entry", "srcPath": "./entry" }] }"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("entry/src/main")).unwrap();
    let model = ProjectModel::discover(root).unwrap();
    let source_issues: Vec<&str> = model
        .issues
        .iter()
        .filter(|issue| issue.message.starts_with("missing source root"))
        .map(|issue| issue.message.as_str())
        .collect();
    assert_eq!(
        source_issues,
        ["missing source root entry/src/main/ets for module `entry`"]
    );
}

#[test]
fn discover_hard_errors() {
    assert_fixture_error(
        "missing-build-profile",
        None,
        "missing required file build-profile.json5",
    );
    assert_fixture_error(
        "missing-modules-array",
        Some("modules"),
        "missing required field `modules`",
    );
    assert_fixture_error(
        "module-dir-missing",
        Some("modules[0].srcPath"),
        "module directory does not exist",
    );
    assert_fixture_error(
        "duplicate-module-names",
        Some("modules[1].name"),
        "duplicate module name `entry`",
    );
    assert_fixture_error("invalid-build-profile-syntax", None, "invalid JSON5:");
}

#[test]
fn discover_missing_entry_oh_package_warns_sorted() {
    let (_temp, model) = discover_fixture("missing-entry-oh-package");
    let messages: Vec<&str> = model
        .issues
        .iter()
        .map(|issue| issue.message.as_str())
        .collect();
    assert_eq!(messages.len(), 4);
    let mut sorted = messages.clone();
    sorted.sort();
    assert_eq!(messages, sorted, "issues are sorted by message");
    assert_eq!(
        messages,
        [
            "missing optional file AppScope/app.json5",
            "missing optional file entry/oh-package.json5",
            "missing optional file entry/oh_modules/.ohpm/lock.json5",
            "missing optional file entry/src/main/module.json5",
        ]
    );
}

#[test]
fn discover_invalid_required_manifests_error_while_missing_ones_warn() {
    let (_temp, model) = discover_fixture("invalid-optional-manifest");
    assert_eq!(model.module_names(), ["entry"]);
    let messages: Vec<&str> = model
        .issues
        .iter()
        .map(|issue| issue.message.as_str())
        .collect();
    assert_eq!(messages.len(), 3);
    assert!(
        messages.iter().any(|message| message
            .starts_with("required project input AppScope/app.json5 could not be parsed:")),
        "the broken app manifest is named and classified: {messages:?}"
    );
    assert!(
        messages.iter().any(|message| message.starts_with(
            "required project input entry/src/main/module.json5 could not be parsed:"
        )),
        "the broken module manifest is named and classified: {messages:?}"
    );
    assert!(
        messages.contains(&"missing optional file entry/oh_modules/.ohpm/lock.json5"),
        "the absent optional lock stays a warning: {messages:?}"
    );
    let severity_of = |needle: &str| {
        model
            .issues
            .iter()
            .find(|issue| issue.message.contains(needle))
            .map(|issue| issue.severity)
            .expect("the issue is present")
    };
    assert_eq!(
        severity_of("module.json5"),
        ProjectSeverity::Error,
        "a present but unparseable required input is an error, not a soft warning"
    );
    assert_eq!(
        severity_of("lock.json5"),
        ProjectSeverity::Warning,
        "a missing optional file stays a warning"
    );
}

#[test]
fn discover_products_and_sdk() {
    let (_temp, model) = discover_fixture("product-list");
    let names: Vec<&str> = model
        .products
        .iter()
        .map(|product| product.name.as_str())
        .collect();
    assert_eq!(names, ["default", "tablet"]);
    assert_eq!(model.products[0].modules, ["entry"]);

    let (_temp, model) = discover_fixture("sdk-versions");
    assert_eq!(model.sdk.compile.as_deref(), Some("5.0.0(12)"));
    // `app.compatibleSdkVersion` fallback.
    assert_eq!(model.sdk.compatible.as_deref(), Some("5.0.0(12)"));
    // `products[0].buildOption.targetSdkVersion`.
    assert_eq!(model.sdk.target.as_deref(), Some("5.0.0(12)"));
}

#[test]
fn effective_context_retains_product_sdk_bundle_and_module_targets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("entry/src/main/ets")).unwrap();
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        r#"{ module: { name: 'entry', deviceTypes: ['phone', 'tablet'] } }"#,
    )
    .unwrap();
    std::fs::write(
        root.join("entry/src/main/ets/Index.ets"),
        "export const ready = true;
",
    )
    .unwrap();
    std::fs::write(
        root.join("build-profile.json5"),
        r#"{
            app: {
                bundleType: 'app',
                products: [
                    {
                        name: 'default',
                        compileSdkVersion: '5.0.0(12)',
                        compatibleSdkVersion: '5.0.0(10)',
                        targetSdkVersion: '5.0.0(11)',
                        compatibleSdkVersionStage: 'beta2',
                        bundleType: 'atomicService',
                        runtimeOS: 'HarmonyOS',
                        buildOption: { strictMode: { apiCompatibilityCheck: 'error' } },
                    },
                    { name: 'tablet', compileSdkVersion: '5.0.0(14)' },
                ],
            },
            modules: [{
                name: 'entry',
                srcPath: 'entry',
                targets: [
                    { name: 'default' },
                    { name: 'phone', applyToProducts: ['default'] },
                ],
            }],
        }"#,
    )
    .unwrap();

    let model = ProjectModel::discover(root).expect("the project discovers");
    let default = &model.effective.products["default"];
    assert_eq!(default.sdk.compile.as_deref(), Some("5.0.0(12)"));
    assert_eq!(default.sdk.compatible.as_deref(), Some("5.0.0(10)"));
    assert_eq!(default.sdk.target.as_deref(), Some("5.0.0(11)"));
    assert_eq!(default.bundle_type.as_deref(), Some("atomicService"));
    assert_eq!(default.runtime_os.as_deref(), Some("HarmonyOS"));
    assert_eq!(default.compatible_stage.as_deref(), Some("beta2"));
    assert_eq!(
        default.build_option["strictMode"],
        "{\"apiCompatibilityCheck\":\"error\"}"
    );
    assert_eq!(
        model.effective.products["tablet"].sdk.compile.as_deref(),
        Some("5.0.0(14)")
    );
    assert_eq!(model.effective.app.bundle_type.as_deref(), Some("app"));

    let entry = &model.effective.modules["entry"];
    assert_eq!(entry.device_types, ["phone", "tablet"]);
    assert_eq!(
        entry.targets["phone"],
        Some(vec!["default".to_owned()]),
        "the declared applyToProducts is retained"
    );
    assert_eq!(
        entry.targets["default"], None,
        "a target with no applyToProducts stays the default product's target"
    );
}

#[test]
fn discover_empty_project() {
    let (temp, model) = discover_fixture("empty-project");
    assert!(model.modules.is_empty());
    assert!(model.products.is_empty());
    assert!(model.issues.is_empty());
    // `ProjectIssue` carries no code, so the exact assertion available for an
    // issue-free project is the empty vector plus the model's *identity*: an
    // empty project is still this project, not a default-shaped stand-in. A
    // discovery that returned empty modules/products/issues from a wrong root
    // or without hashing the manifests would satisfy the three assertions
    // above and nothing else.
    assert_eq!(model.issues, Vec::new());
    assert_eq!(model.root.as_path(), temp.path());
    assert_eq!(model.workspace_uri, path_to_uri(temp.path()));
    assert_eq!(model.config_digest.len(), 64, "a SHA-256 hex digest");
    assert!(
        model.config_digest.chars().all(|ch| ch.is_ascii_hexdigit()),
        "the config digest is hex: {:?}",
        model.config_digest
    );
    assert_eq!(model.sdk, SdkVersions::default());
}

#[test]
fn discover_crlf_and_invalid_utf8_sources_are_ignored() {
    let (_temp, model) = discover_fixture("crlf-invalid-utf8");
    // Source bytes (CRLF, broken UTF-8) are never read by discovery; only the
    // manifest-level lock warning surfaces. The CRLF manifest parses fine.
    assert_eq!(model.module_names(), ["entry"]);
    assert_eq!(model.issues.len(), 1);
    assert_eq!(
        model.issues[0].message,
        "missing optional file entry/oh_modules/.ohpm/lock.json5"
    );
    // Both byte-styled sources are still collected as project files.
    let (files, report) = collect_files(
        &model.root.join("entry/src/main/ets"),
        WalkBudget::default(),
    )
    .unwrap();
    assert!(!report.truncated);
    assert_eq!(files.len(), 2, "CRLF.ets and broken-bytes.ets");
}

#[test]
fn discover_ignores_unknown_json5_files() {
    let (_temp, model) = discover_fixture("unknown-json5-files");
    assert_eq!(model.module_names(), ["entry"]);
    // Root `oh-package.json5` and `hvigor/*.json5` files are not module
    // manifests and must not surface as warnings.
    let messages: Vec<&str> = model
        .issues
        .iter()
        .map(|issue| issue.message.as_str())
        .collect();
    assert_eq!(
        messages,
        [
            "missing optional file entry/oh-package.json5",
            "missing optional file entry/oh_modules/.ohpm/lock.json5",
        ]
    );
}

#[test]
fn module_for_file_selects_owning_module() {
    let (_temp, model) = discover_fixture("nested-sources");
    let member = |rel: &str| {
        model
            .module_for_file(&model.root.join(rel))
            .map(|module| module.name.as_str())
    };

    assert_eq!(
        member("entry/src/main/ets/pages/detail/DetailPage.ets"),
        Some("entry")
    );
    assert_eq!(
        member("entry/src/main/ets/common/components/List.ets"),
        Some("entry")
    );
    // Relative paths resolve against the project root.
    assert!(
        model
            .module_for_file(Path::new("entry/src/main/ets/model/User.ets"))
            .is_some()
    );
    // Outside any source root.
    assert!(
        model
            .module_for_file(&model.root.join("entry/oh-package.json5"))
            .is_none()
    );
    assert!(
        model
            .module_for_file(&model.root.join("other.ets"))
            .is_none()
    );
}

#[test]
fn module_for_file_prefers_deepest_source_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // Module `outer` owns `m/src/main/ets`; module `inner` is nested inside
    // it with root `outer/src/main/ets/inner` and its own `src/main/ets`.
    std::fs::write(
        root.join("build-profile.json5"),
        r#"{
            "modules": [
                { "name": "outer", "srcPath": "./outer" },
                { "name": "inner", "srcPath": "./outer/src/main/ets/inner" }
            ]
        }"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("outer/src/main/ets/inner/src/main/ets")).unwrap();
    std::fs::write(
        root.join("outer/src/main/ets/inner/src/main/ets/deep.ets"),
        "x",
    )
    .unwrap();
    let model = ProjectModel::discover(root).unwrap();
    assert_eq!(model.module_names(), ["inner", "outer"]);

    let deep = model
        .module_for_file(&root.join("outer/src/main/ets/inner/src/main/ets/deep.ets"))
        .unwrap();
    assert_eq!(deep.name, "inner", "deepest source_root wins");
}

#[test]
fn discover_with_error_wraps_manifest_errors() {
    let temp = project_tempdir(&fixture_dir("missing-build-profile"));
    let err = ProjectModel::discover_with_error(temp.path()).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("missing required file build-profile.json5"),
        "{message}"
    );
}

/// A one-module project at `root` whose `modules[0].srcPath` is `src_path`.
///
/// `entry/` is a real module directory in every case, so a refusal can only come
/// from confinement — never from a directory that happens not to exist.
fn write_project_with_src_path(root: &Path, src_path: &str) {
    std::fs::create_dir_all(root.join("entry/src/main/ets")).unwrap();
    std::fs::write(root.join("entry/src/main/ets/Index.ets"), "x").unwrap();
    std::fs::write(
        root.join("build-profile.json5"),
        format!(
            "{{\n  \"app\": {{ \"products\": [{{ \"name\": \"default\" }}] }},\n  \
             \"modules\": [{{ \"name\": \"entry\", \"srcPath\": \"{src_path}\" }}]\n}}\n"
        ),
    )
    .unwrap();
}

/// A `srcPath` that climbs out of the project root is refused, naming the field.
///
/// The escaped directory **exists** and holds a module-shaped tree, so the
/// refusal cannot be confused with the "module directory does not exist" error
/// this field already produces. Mutation evidence: restoring the old
/// `clean_relative` join makes `discover` return `Ok` (the module root is the
/// sibling directory outside the project) and this test fails in-process on
/// `unwrap_err`.
#[test]
fn discover_refuses_a_src_path_that_climbs_out_of_the_project_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let outside = temp.path().join("outside");
    write_project_with_src_path(&outside, "./entry");
    write_project_with_src_path(&root, "../outside");

    let err = ProjectModel::discover(&root).unwrap_err();
    assert_eq!(
        err.field.as_deref(),
        Some("modules[0].srcPath"),
        "the error names the offending field: {err}"
    );
    assert!(
        err.message.contains("escapes the project root"),
        "the message uses the crate's escape vocabulary: {err}"
    );
    assert!(
        err.message.contains("../outside"),
        "the message quotes the spelling that escaped: {err}"
    );
    assert!(
        err.message.contains(&root.display().to_string()),
        "the message names the root it escaped: {err}"
    );
    assert!(
        err.path.ends_with("build-profile.json5"),
        "the error points at the manifest that declared it: {err}"
    );
}

/// An **absolute** `srcPath` outside the root is refused too: `Path::join` with
/// an absolute path replaces the whole path, so this is the same hole spelled
/// without `..`.
#[test]
fn discover_refuses_an_absolute_src_path_outside_the_project_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let outside = temp.path().join("outside");
    write_project_with_src_path(&outside, "./entry");
    write_project_with_src_path(&root, &outside.display().to_string());

    let err = ProjectModel::discover(&root).unwrap_err();
    assert_eq!(err.field.as_deref(), Some("modules[0].srcPath"), "{err}");
    assert!(
        err.message.contains("escapes the project root"),
        "an absolute path is refused by the same rule: {err}"
    );
}

/// A `srcPath` that stays inside is normalized, not refused: `./`-style
/// prefixes and interior `..` still resolve to the directory they name, which is
/// what the field is documented to accept.
#[test]
fn discover_normalizes_a_src_path_that_stays_inside_the_root() {
    for spelling in ["./entry", "entry", "entry/../entry", "./entry/."] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        write_project_with_src_path(&root, spelling);

        let model = ProjectModel::discover(&root).unwrap();
        assert_eq!(model.module_names(), ["entry"], "srcPath {spelling}");
        assert_eq!(
            model.modules[0].root,
            root.join("entry"),
            "srcPath {spelling} normalizes to the module directory"
        );
    }
}

/// The standalone [`config_digest`] reads no manifest outside the project root
/// for a `srcPath` that escapes.
///
/// The digest is a fingerprint of the manifests the model *holds*; a file outside
/// the project is not one of them, and reading it would be the same escape
/// through a second door (`digest_for` joins `srcPath` too). Mutation evidence:
/// dropping the confinement there makes the digest change when the outside
/// manifest changes, and this test fails in-process.
#[test]
fn config_digest_reads_no_manifest_outside_the_project_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    write_project_with_src_path(&root, "../outside");
    std::fs::write(
        outside.join("oh-package.json5"),
        "{ \"name\": \"outside\", \"version\": \"1.0.0\" }\n",
    )
    .unwrap();

    let before = config_digest(&root);
    std::fs::write(
        outside.join("oh-package.json5"),
        "{ \"name\": \"outside\", \"version\": \"2.0.0\" }\n",
    )
    .unwrap();
    assert_eq!(
        config_digest(&root),
        before,
        "an out-of-root manifest contributes nothing to the project digest"
    );
}

/// A truncated enumeration never becomes a claim that the required manifest is
/// absent: discovery still succeeds, and says the file list is a prefix.
///
/// The budget is pinned to one entry, so the walk visits the root and nothing
/// else — the state a root with more entries than the cap produces. Mutation
/// evidence: dropping the truncated-walk fallback (always answering from the
/// enumeration) makes `discover_within` fail with `missing required file
/// build-profile.json5` while the file is right there, and this test fails
/// in-process.
#[test]
fn discover_does_not_read_a_truncated_enumeration_as_a_missing_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    write_project_with_src_path(&root, "./entry");

    let model = ProjectModel::discover_within(
        &root,
        WalkBudget {
            max_depth: 4,
            max_entries: 1,
        },
    )
    .unwrap();
    assert_eq!(model.module_names(), ["entry"]);
    let messages: Vec<&str> = model
        .issues
        .iter()
        .map(|issue| issue.message.as_str())
        .collect();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("enumeration stopped at a prefix")),
        "the truncation is recorded, not hidden: {messages:?}"
    );
    assert!(
        model
            .issues
            .iter()
            .all(|issue| issue.severity == ProjectSeverity::Warning),
        "a truncated walk is a soft problem: {:?}",
        model.issues
    );

    // The same truncated walk still refuses a root that really has no manifest:
    // the fallback is a probe, not a bypass.
    let bare = temp.path().join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    let err = ProjectModel::discover_within(
        &bare,
        WalkBudget {
            max_depth: 4,
            max_entries: 1,
        },
    )
    .unwrap_err();
    assert!(
        err.message
            .contains("missing required file build-profile.json5"),
        "{err}"
    );
}

#[test]
fn config_digest_tracks_manifests_only() {
    let temp = project_tempdir(&fixture_dir("minimal-valid"));
    let root = temp.path();

    let first = ProjectModel::discover(root).unwrap();
    assert_eq!(first.config_digest.len(), 64);
    let second = ProjectModel::discover(root).unwrap();
    assert_eq!(second.config_digest, first.config_digest);
    // The standalone function agrees with discovery.
    assert_eq!(config_digest(root), first.config_digest);

    // Touching a source file must not change the digest.
    let index_path = root.join("entry/src/main/ets/pages/Index.ets");
    std::fs::write(&index_path, "// changed\n").unwrap();
    let after_source_edit = ProjectModel::discover(root).unwrap();
    assert_eq!(after_source_edit.config_digest, first.config_digest);

    // Touching a manifest must change the digest.
    let build_path = root.join("build-profile.json5");
    let mut text = std::fs::read_to_string(&build_path).unwrap();
    text.push_str("// touched\n");
    std::fs::write(&build_path, text).unwrap();
    let after_manifest_edit = ProjectModel::discover(root).unwrap();
    assert_ne!(after_manifest_edit.config_digest, first.config_digest);
}

// ---------------------------------------------------------------------------
// `strictMode.caseSensitiveCheck`
// ---------------------------------------------------------------------------

/// A build profile whose only product spells `strictMode`, in either the
/// DevEco `app.products` layout or the flat `products` one.
fn strict_mode_profile(products: &str) -> String {
    format!(
        "{{\n  \"modules\": [\n    {{ \"name\": \"entry\", \"srcPath\": \"./entry\" }}\n  ],\n{products}\n}}\n"
    )
}

#[test]
fn strict_mode_is_read_from_either_product_layout() {
    // The layout DevEco writes (and the sample project carries): the products
    // live under `app`, and `strictMode` is a `buildOption` of one of them.
    let nested = strict_mode_profile(
        "  \"app\": {\n    \"products\": [\n      {\n        \"name\": \"default\",\n        \
         \"buildOption\": {\n          \"strictMode\": { \"caseSensitiveCheck\": true }\n        \
         }\n      }\n    ]\n  }",
    );
    assert!(
        parse_build_profile(&nested, Path::new("/p/build-profile.json5"))
            .expect("nested products")
            .strict_mode
            .case_sensitive_check,
        "the app.products spelling is the sample's own"
    );

    // The flat spelling some projects use, and the one this repository's own
    // `sdk-versions` fixture carries.
    let flat = strict_mode_profile(
        "  \"products\": [\n    {\n      \"name\": \"default\",\n      \"buildOption\": {\n        \
         \"strictMode\": { \"caseSensitiveCheck\": true }\n      }\n    }\n  ]",
    );
    assert!(
        parse_build_profile(&flat, Path::new("/p/build-profile.json5"))
            .expect("flat products")
            .strict_mode
            .case_sensitive_check,
        "the top-level products spelling is read the same way"
    );
}

#[test]
fn strict_mode_defaults_to_off_and_only_a_boolean_declares_it() {
    // No products at all: the flag is off, which is the state a project that
    // declares nothing is in.
    assert!(
        !parse_build_profile(
            &strict_mode_profile("  \"products\": []"),
            Path::new("/p/build-profile.json5")
        )
        .expect("no products")
        .strict_mode
        .case_sensitive_check
    );

    // `strictMode` without the field, the field spelled without the object,
    // and a value that is not a boolean are all "not declared" — the scan
    // continues rather than inventing an answer.
    for products in [
        "  \"products\": [ { \"name\": \"default\", \"buildOption\": { \"strictMode\": {} } } ]",
        "  \"products\": [ { \"name\": \"default\", \"buildOption\": { \"strictMode\": { \"caseSensitiveCheck\": \"true\" } } } ]",
        "  \"products\": [ { \"name\": \"default\", \"buildOption\": { \"strictMode\": true } } ]",
    ] {
        let profile = parse_build_profile(
            &strict_mode_profile(products),
            Path::new("/p/build-profile.json5"),
        )
        .unwrap_or_else(|err| panic!("{products}: {err}"));
        assert!(
            !profile.strict_mode.case_sensitive_check,
            "{products} must leave the flag off"
        );
    }

    // Explicitly off is a declaration too, and it is honored: the rule stays
    // off rather than defaulting on.
    let off = strict_mode_profile(
        "  \"products\": [ { \"name\": \"default\", \"buildOption\": { \"strictMode\": { \
         \"caseSensitiveCheck\": false } } } ]",
    );
    assert!(
        !parse_build_profile(&off, Path::new("/p/build-profile.json5"))
            .expect("explicitly off")
            .strict_mode
            .case_sensitive_check
    );
}

/// The **first** product that declares the field decides, which is the one
/// order the document itself gives (the same one `resolve_sdk` reads a version
/// from), so a later product never overrides an earlier one.
#[test]
fn the_first_declaring_product_decides() {
    let profile = strict_mode_profile(
        "  \"products\": [\n    { \"name\": \"default\", \"buildOption\": { \"strictMode\": { \
         \"caseSensitiveCheck\": false } } },\n    { \"name\": \"tablet\", \"buildOption\": { \
         \"strictMode\": { \"caseSensitiveCheck\": true } } }\n  ]",
    );
    assert!(
        !parse_build_profile(&profile, Path::new("/p/build-profile.json5"))
            .expect("two products")
            .strict_mode
            .case_sensitive_check,
        "the first declaration wins"
    );
    // A product that declares no `strictMode` is skipped rather than treated as
    // an off declaration, so a later one that does declare it still decides.
    let skipped = strict_mode_profile(
        "  \"products\": [\n    { \"name\": \"default\" },\n    { \"name\": \"tablet\", \
         \"buildOption\": { \"strictMode\": { \"caseSensitiveCheck\": true } } }\n  ]",
    );
    assert!(
        parse_build_profile(&skipped, Path::new("/p/build-profile.json5"))
            .expect("one declaring product")
            .strict_mode
            .case_sensitive_check,
        "a product that declares nothing does not shadow a later declaration"
    );
}

/// The model reads the flag through an [`InputView`], never through the
/// filesystem: a manifest a load published answers, and a view that holds
/// nothing answers `false` — the off state, not an invented rule.
#[test]
fn case_sensitive_check_is_read_through_the_view() {
    use arkts_lsp::base_db::Inputs;

    let (_temp, discovered) = discover_fixture("sdk-versions");
    let profile_text =
        std::fs::read_to_string(discovered.root.join("build-profile.json5")).expect("profile");

    // The published manifest answers the flag.
    let mut inputs = Inputs::new();
    inputs.set_file(
        &discovered.root.join("build-profile.json5"),
        std::sync::Arc::from(profile_text),
        None,
        None,
    );
    assert!(
        discovered.case_sensitive_check(&inputs),
        "the fixture's own profile turns the flag on"
    );

    // A view that holds no manifest leaves it off: silence is not a
    // declaration.
    assert!(
        !discovered.case_sensitive_check(&Inputs::new()),
        "an unconfigured view must not gain a rule from silence"
    );

    // A manifest that parses but declares nothing is the same state.
    let mut empty = Inputs::new();
    empty.set_file(
        &discovered.root.join("build-profile.json5"),
        std::sync::Arc::from("{ \"modules\": [] }"),
        None,
        None,
    );
    assert!(!discovered.case_sensitive_check(&empty));
}

// ---------------------------------------------------------------------------
// Fixture integrity (non-golden).
// ---------------------------------------------------------------------------

#[test]
fn project_fixtures_are_well_formed() {
    let cases = load_cases();
    assert!(
        cases.len() >= 20,
        "expected >=20 project fixtures, got {}",
        cases.len()
    );
    for dir in &cases {
        let case = Case::load(dir)
            .unwrap_or_else(|err| panic!("bad case.json in {}: {err}", dir.display()));
        assert_eq!(case.request, "project", "{}", dir.display());
        assert!(!case.tags.is_empty(), "{}: tags required", dir.display());
        assert!(
            dir.join("project").is_dir(),
            "{}: project/ tree required",
            dir.display()
        );
        assert!(
            !dir.join("expected.json").exists(),
            "{}: fixture tests use direct assertions, not expected.json",
            dir.display()
        );
    }
}
