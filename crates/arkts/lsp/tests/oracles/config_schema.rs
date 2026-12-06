//! Real-DevEco oracle for the configuration schema pipeline.
//!
//! These tests read the user's own installation; they are `#[ignore]`d like the
//! repository's other real-SDK oracles and are run explicitly:
//!
//! ```text
//! HAPX_DEVECO_ROOT='/path/to/DevEco Studio.app/Contents' \
//!   cargo test -p arkts-lsp --test oracle_config_schema -- --ignored --nocapture
//! ```
//!
//! `HAPX_DEVECO_VERSION` may be set when the version is not spelled by the path
//! (the test says so when it cannot derive one).
//!
//! What they prove, and what they cannot: they prove the adapter's recorded
//! paths, hashes and dialects match this installation, and that the compiled
//! element-resource schema produces real completions and diagnostics on a
//! realistic `element/*.json` document. They say nothing about a *different*
//! DevEco build; the adapter reports that build's roles as `Unavailable` with
//! the mismatch, which the hermetic tests in `schema::registry` cover.

use arkts_lsp::config_lang::syntax::ConfigDocument;
use arkts_lsp::config_lang::{
    ADAPTER, CompletionCompleteness, ConfigDialect, ConfigLimits, ConfigRole, FsSchemaReader,
    RoleSchemaState, SchemaCompleteness, SchemaDialect, SchemaProduct, load_registry,
};
use arkts_lsp::text::TextPosition;
use arkts_lsp_test_support::deveco::{self, DevEcoRoot};
use arkts_lsp_test_support::optin;

fn root() -> DevEcoRoot {
    deveco::required_root("the real element-schema oracle")
}

/// The installation's version, with the explicit override and the path parse
/// the shared [`deveco`] contract owns.
fn version(root: &DevEcoRoot) -> String {
    root.version()
        .unwrap_or_else(|reason| optin::fail_missing(&reason))
        .value
}

/// The eleven roles with a verified schema: role, product, dialect, SHA-256 and
/// the origin's file name. If the installation changes, this test fails with
/// the new hash — which is the point.
const VERIFIED: &[(ConfigRole, SchemaProduct, SchemaDialect, &str, &str)] = &[
    (
        ConfigRole::ProjectBuildProfile,
        SchemaProduct::Hvigor,
        SchemaDialect::Unspecified,
        "43a7c026e12ba7e98b7058dd9fb3854f1a69b3b7d085be59a70b725148971e04",
        "ohos-project-build-profile-schema.json",
    ),
    (
        ConfigRole::ModuleBuildProfile,
        SchemaProduct::Hvigor,
        SchemaDialect::Unspecified,
        "138c0c14b2869a107744b29d26092bd349ace85669141bf08a0fbe3b18c9e20d",
        "ohos-module-build-profile-schema.json",
    ),
    (
        ConfigRole::ProjectPackage,
        SchemaProduct::Ohpm,
        SchemaDialect::Draft04,
        "53116bba579fed05b376522de47cf8d73940834129cae1ef9224eac8ac96e8f1",
        "oh-package-json5-schema-project.json",
    ),
    (
        ConfigRole::ModulePackage,
        SchemaProduct::Ohpm,
        SchemaDialect::Draft04,
        "711e0887f8ae29687796d3020d9ba587d5207a2e528bf9100b42405f65ab3ba3",
        "oh-package-json5-schema.json",
    ),
    (
        ConfigRole::ElementResource,
        SchemaProduct::Resource,
        SchemaDialect::Draft07,
        "69c18f0b2ce0cfeb1c748246466d6b119e41b4d3a38e0cb473776c03846ca325",
        "elementResourceSchema.json",
    ),
    (
        ConfigRole::AppManifest,
        SchemaProduct::HarmonyStage,
        SchemaDialect::Draft07,
        "f1b367e07231cfb616b05a097f57ab78bd7206d7ac91ef05747ef550e552b848",
        "toolchains/modulecheck/app.json",
    ),
    (
        ConfigRole::ModuleManifest,
        SchemaProduct::HarmonyStage,
        SchemaDialect::Draft07,
        "85ac44d502cf190f8e9999c56c1df98f09e8b2e77df8ecac5a5ca0e63281cfce",
        "toolchains/modulecheck/module.json",
    ),
    // The two verified profile purposes, kept from the profile-schema change.
    // `pages.json` is the openharmony component's file for a pages profile and
    // `backup_config.json` is the hms component's; each name occurs in exactly
    // one `modulecheck` directory.
    (
        ConfigRole::ProfileMainPages,
        SchemaProduct::HarmonyStage,
        SchemaDialect::Draft07,
        "58fbc36ae9a1401fb5ab7a18f504ebbd5eb564cb9b6927f659d53de7b8c69a91",
        "modulecheck/pages.json",
    ),
    (
        ConfigRole::ProfileBackupConfig,
        SchemaProduct::HarmonyStage,
        SchemaDialect::Draft07,
        "fdc31ca9b0841fb9e2dc8c04504db008e9258626b5317310aba7807e588d326d",
        "modulecheck/backup_config.json",
    ),
    // The two project-level roles wired by. The hvigor config schema is a
    // file beside hvigor (`tools/hvigor/hvigor/res/`, no declared `$schema`);
    // the code-linter schema is a member of the same version-stamped
    // `ohos-resource-*.jar` the element-resource role reads, and its origin
    // ends with the member's leaf name.
    (
        ConfigRole::ProjectHvigorConfig,
        SchemaProduct::Hvigor,
        SchemaDialect::Unspecified,
        "e3ec1f04678c5f67d914105634c2e01f89e73e0015e14c5144fd4f075582a018",
        "tools/hvigor/hvigor/res/hvigor-config-schema.json",
    ),
    (
        ConfigRole::ProjectCodeLinter,
        SchemaProduct::HarmonyStage,
        SchemaDialect::Draft07,
        "ab2a8b8fcda211fa9c5c00441e3574aa55c06b811ebe2b2b231485fa5da399f0",
        "code_linter_schema.json",
    ),
];

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn every_verified_role_loads_from_the_installed_toolchain() {
    let root = root();
    println!(
        "DevEco root {} ({})",
        root.contents().display(),
        root.shape().name()
    );
    let version = version(&root);
    let load = load_registry(
        root.contents(),
        &version,
        &FsSchemaReader,
        &ConfigLimits::default(),
    );
    assert_eq!(
        load.file_reads,
        VERIFIED.len(),
        "exactly one read per verified role"
    );
    assert_eq!(
        load.registry.completeness(),
        &SchemaCompleteness::Complete,
        "warnings: {:?}",
        load.warnings
    );
    for (role, product, dialect, sha256, file_name) in VERIFIED {
        let state = load.registry.state(*role);
        let RoleSchemaState::Loaded(_) = &state else {
            panic!("{role:?} did not load: {state:?}");
        };
        let identity = load.registry.identity(*role).expect("identity");
        println!(
            "{} {} {} {} {}",
            role.name(),
            identity.product.name(),
            identity.dialect.name(),
            identity.sha256_hex(),
            identity.origin
        );
        assert_eq!(identity.product, *product);
        assert_eq!(identity.dialect, *dialect);
        assert_eq!(identity.sha256_hex(), *sha256);
        assert_eq!(identity.version, version);
        assert_eq!(identity.adapter, ADAPTER);
        assert!(
            identity.origin.ends_with(file_name),
            "{} does not end with {file_name}",
            identity.origin
        );
        assert!(load.registry.compiled(*role).is_some());
    }
    // The one role that must still report no schema at all. It may not borrow
    // the FA `HarmonyProfile.json` lookalike either, which the loop above
    // already excludes by naming the module-check paths.
    let profile_payload = ConfigRole::ProfilePayload;
    let state = load.registry.state(profile_payload);
    assert_eq!(state.name(), "no-schema", "{profile_payload:?}: {state:?}");
    assert!(
        state.reason().expect("reason").len() > 20,
        "{profile_payload:?} must explain why"
    );
    for role in [ConfigRole::AppManifest, ConfigRole::ModuleManifest] {
        let identity = load.registry.identity(role).expect("loaded");
        assert!(
            !identity.origin.contains("configcheck"),
            "{role:?} must not answer from HarmonyProfile.json: {}",
            identity.origin
        );
        assert!(
            identity.license.contains("not redistributed"),
            "{role:?}: {}",
            identity.license
        );
    }
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn the_real_element_schema_answers_on_a_resource_document() {
    let root = root();
    let version = version(&root);
    let load = load_registry(
        root.contents(),
        &version,
        &FsSchemaReader,
        &ConfigLimits::default(),
    );
    let registry = load.registry;
    let role = ConfigRole::ElementResource;
    assert!(
        registry.compiled(role).is_some(),
        "the element schema must load: {:?}",
        load.warnings
    );

    // 1. Property completion at the root of a half-written resource file.
    let text = "{ }";
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    let labels: Vec<&str> = analysis
        .completions
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    println!("root property completions: {labels:?}");
    for expected in [
        "color", "string", "integer", "float", "intarray", "strarray", "boolean", "plural", "theme",
    ] {
        assert!(
            labels.contains(&expected),
            "missing {expected} in {labels:?}"
        );
    }
    assert_eq!(
        analysis.completions.completeness,
        CompletionCompleteness::Complete
    );
    assert!(
        analysis
            .completions
            .items
            .iter()
            .all(|item| item.replace.start() == TextPosition::new(2))
    );

    // 2. Correct documents validate cleanly. The real schema carries
    //    `maxProperties: 1`, which is exactly how HarmonyOS resource files
    //    work: one element file declares one resource type.
    for good in [
        r##"{"color": [{ "name": "brand", "value": "#FF0000" }]}"##,
        r#"{"string": [{ "name": "app_name", "value": "App" }]}"#,
        r#"{"integer": [{ "name": "count", "value": "$string:app_name" }]}"#,
        r#"{"boolean": [{ "name": "on", "value": true }]}"#,
        r#"{"string": [{"name": "long", "value": ["a", "b"]}]}"#,
    ] {
        let document = ConfigDocument::parse(good, ConfigDialect::Json);
        assert!(document.is_structurally_complete(), "{good}");
        let diagnostics = registry.validate(&document, role);
        assert!(
            diagnostics.is_empty(),
            "{good} must validate cleanly: {diagnostics:?}"
        );
    }

    // 3. Real violations are reported with real byte ranges.
    // text, code, the exact bytes the range must cover, and a message fragment.
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            r#"{"unknown": []}"#,
            "schema-additional-property",
            "\"unknown\"",
            "`unknown` is not allowed",
        ),
        (
            // `value` is required, so the answer points at the object whose
            // member is missing.
            r#"{"color": [{"name": "brand"}]}"#,
            "schema-required",
            "{",
            "missing required property `value`",
        ),
        (
            r#"{"string": {"name": "a", "value": "b"}}"#,
            "schema-type",
            "{\"name\": \"a\", \"value\": \"b\"}",
            "expected array, found object",
        ),
        (
            r#"{"color": [{"name": "brand", "value": "red"}]}"#,
            "schema-pattern",
            "\"red\"",
            "does not match",
        ),
        (
            // The real schema allows exactly one top-level resource type.
            r#"{"color": [], "string": []}"#,
            "schema-max-properties",
            "{\"color\": [], \"string\": []}",
            "at most 1 properties",
        ),
    ];
    for (text, expected_code, expected_slice, expected_message) in cases {
        let document = ConfigDocument::parse(text, ConfigDialect::Json);
        let diagnostics = registry.validate(&document, role);
        let codes: Vec<&str> = diagnostics.iter().map(|d| d.code).collect();
        assert!(codes.contains(expected_code), "{text}: {diagnostics:?}");
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == *expected_code)
            .expect("the expected code");
        assert_eq!(
            &text[diagnostic.range], *expected_slice,
            "{text}: the range must cover exactly the offending bytes"
        );
        assert!(
            diagnostic.message.contains(expected_message),
            "{text}: {:?} does not contain {expected_message:?}",
            diagnostic.message
        );
    }

    // 4. Hover describes a named declaration from the real schema.
    let text = r#"{"color": []}"#;
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    let hover = analysis.hover.expect("hover on `color`");
    println!("hover: {}", hover.markdown);
    assert!(hover.markdown.contains("array"), "{}", hover.markdown);
    assert_eq!(&text[hover.range], "\"color\"");
}

/// The Stage-manifest oracle: the real SDK module-check schemas answer hover,
/// completion and diagnostics on `app.json5`/`module.json5`, and — the point the
/// Issue cares about most — they report **nothing** on a correct document. The
/// schemas lean on conditionals (`allOf.if/then/else`) that this evaluator
/// records as degraded rather than evaluating, so the guard below is what
/// proves the degraded branches do not turn into invented diagnostics.
#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn the_real_stage_manifest_schemas_answer_without_inventing_diagnostics() {
    let root = root();
    let version = version(&root);
    let load = load_registry(
        root.contents(),
        &version,
        &FsSchemaReader,
        &ConfigLimits::default(),
    );
    let registry = load.registry;
    for role in [ConfigRole::AppManifest, ConfigRole::ModuleManifest] {
        assert!(
            registry.compiled(role).is_some(),
            "{role:?} must load: {:?}",
            load.warnings
        );
    }

    // 1. Correct documents: no diagnostic at all, and hover names the schema it
    //    answered from.
    let app = r#"{
      "app": {
        "bundleName": "com.example.myapplication",
        "vendor": "example",
        "versionCode": 1000000,
        "versionName": "1.0.0",
        "icon": "$media:app_icon",
        "label": "$string:app_name"
      }
    }"#;
    let document = ConfigDocument::parse(app, ConfigDialect::Json5);
    assert!(document.is_structurally_complete());
    let diagnostics = registry.validate(&document, ConfigRole::AppManifest);
    assert!(diagnostics.is_empty(), "correct app.json5: {diagnostics:?}");
    let hover = registry
        .analyze(
            &document,
            ConfigRole::AppManifest,
            TextPosition::new(app.find("bundleName").expect("the property") as u32 + 1),
        )
        .hover
        .expect("hover on `bundleName`");
    println!("app.json5 bundleName hover:\n{}", hover.markdown);
    assert!(hover.markdown.contains("string"), "{}", hover.markdown);
    assert!(
        !hover.markdown.contains("_Schema:"),
        "hover must not append the provenance trailer: {}",
        hover.markdown
    );
    // The identity the removed line used to render is unchanged: the product,
    // the source member and the build are still the ones that answered.
    let identity = registry
        .identity(ConfigRole::AppManifest)
        .expect("the app-manifest identity");
    let provenance = identity.provenance();
    assert!(
        provenance.contains("harmony-stage · toolchain"),
        "the identity names the product and the source: {provenance}"
    );
    assert!(
        provenance.contains("modulecheck/app.json"),
        "the identity names the exact file: {provenance}"
    );
    assert!(
        provenance.contains(&version),
        "the identity names the build: {provenance}"
    );
    assert_eq!(&app[hover.range], "\"bundleName\"");

    let module = r#"{
      "module": {
        "name": "entry",
        "type": "entry",
        "deviceTypes": ["phone", "tablet"],
        "deliveryWithInstall": true,
        "pages": "$profile:main_pages"
      }
    }"#;
    let document = ConfigDocument::parse(module, ConfigDialect::Json5);
    assert!(document.is_structurally_complete());
    let diagnostics = registry.validate(&document, ConfigRole::ModuleManifest);
    assert!(
        diagnostics.is_empty(),
        "correct module.json5: {diagnostics:?}"
    );

    // 2. Completions: a half-written `app` object offers its properties and
    //    never re-offers the ones already present.
    let draft = "{\n  \"app\": {\n    \"bundleName\": \"com.example\",\n    \n  }\n}";
    let caret = TextPosition::new(draft.rfind("\n  }").expect("the close") as u32 - 2);
    let analysis = registry.analyze(
        &ConfigDocument::parse(draft, ConfigDialect::Json5),
        ConfigRole::AppManifest,
        caret,
    );
    let labels: Vec<&str> = analysis
        .completions
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    println!("app property completions: {labels:?}");
    assert!(labels.contains(&"versionName"), "{labels:?}");
    assert!(!labels.contains(&"bundleName"), "{labels:?}");

    // 3. Real violations, with the exact bytes in the range.
    for (text, role, code, slice) in [
        (
            r#"{"app": {"bundleName": "com.example", "versionCode": 1}}"#,
            ConfigRole::AppManifest,
            "schema-required",
            "{",
        ),
        (
            r#"{"app": {"bundleName": "com.example", "versionCode": "one", "versionName": "1.0.0", "icon": "i", "label": "l"}}"#,
            ConfigRole::AppManifest,
            "schema-type",
            "\"one\"",
        ),
        (
            r#"{"application": {}}"#,
            ConfigRole::AppManifest,
            "schema-enum",
            "\"application\"",
        ),
        (
            r#"{"module": {"name": "entry", "type": "entree"}}"#,
            ConfigRole::ModuleManifest,
            "schema-enum",
            "\"entree\"",
        ),
        (
            r#"{"modul": {}}"#,
            ConfigRole::ModuleManifest,
            "schema-enum",
            "\"modul\"",
        ),
    ] {
        let document = ConfigDocument::parse(text, ConfigDialect::Json5);
        let diagnostics = registry.validate(&document, role);
        let codes: Vec<&str> = diagnostics.iter().map(|item| item.code).collect();
        assert!(codes.contains(&code), "{text}: {diagnostics:?}");
        let diagnostic = diagnostics
            .iter()
            .find(|item| item.code == code)
            .expect("the expected code");
        assert_eq!(
            &text[diagnostic.range], slice,
            "{text}: the range must cover exactly the offending bytes"
        );
    }

    // 4. The component-ambiguity amendment: the SDK ships two components whose
    //    module-check schemas disagree on exactly one unconditional enumeration
    //    (`extensionAbilities[].type`). The adapter answers from `hms`, so the
    //    value only the `openharmony` component lists is legal here too — the
    //    reviewer's minimal reproduction — while a typo stays an error.
    let ambiguity = r#"{"module":{"name":"entry","type":"entry","deviceTypes":["phone"],"extensionAbilities":[{"name":"CameraExt","srcEntry":"./ets/camera.ets","type":"sysPicker/camera"}]}}"#;
    for good in [
        ambiguity,
        r#"{"module":{"name":"entry","type":"entry","extensionAbilities":[{"name":"CardExt","srcEntry":"./ets/card.ets"}]}}"#,
    ] {
        let document = ConfigDocument::parse(good, ConfigDialect::Json5);
        let diagnostics = registry.validate(&document, ConfigRole::ModuleManifest);
        assert!(diagnostics.is_empty(), "{good}: {diagnostics:?}");
    }
    for bad in ["bogus", "sysPickr/camera"] {
        let text = format!(
            r#"{{"module":{{"name":"entry","type":"entry","extensionAbilities":[{{"name":"E","srcEntry":"./ets/e.ets","type":"{bad}"}}]}}}}"#
        );
        let document = ConfigDocument::parse(&text, ConfigDialect::Json5);
        let diagnostics = registry.validate(&document, ConfigRole::ModuleManifest);
        let code = diagnostics
            .iter()
            .find(|item| item.code == "schema-enum")
            .unwrap_or_else(|| panic!("{bad} must stay an error: {diagnostics:?}"));
        let expect = format!("\"{bad}\"");
        assert_eq!(&text[code.range], expect, "{bad}");
    }
    let amended = registry
        .identity(ConfigRole::ModuleManifest)
        .expect("loaded");
    assert!(
        amended.amendment.is_some(),
        "the widening must be recorded in the identity: {amended:?}"
    );
    assert!(
        amended.provenance().contains("amended"),
        "and visible in the provenance: {}",
        amended.provenance()
    );

    // 5. The `hms` variant really lists the value the amendment adds, and the
    //    `openharmony` variant really lists the one already there: the union is
    //    what makes both components' correct documents answer the same way.
    for (component, expected) in [("hms", "liveViewCard"), ("openharmony", "sysPicker/camera")] {
        let path = root.contents().join(format!(
            "sdk/default/{component}/toolchains/modulecheck/module.json"
        ));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert!(
            text.contains(expected),
            "{} no longer lists {expected}",
            path.display()
        );
    }

    // 6. The abilities' unconditional `required` (`name`, `srcEntry`,
    //    `startWindowIcon`, `startWindowBackground`) is identical in both
    //    components and every ability the installed build ships satisfies it, so
    //    keeping the check is the vendor's own rule rather than an inference of
    //    ours. (`startWindow` is an additional allowed key, not a replacement,
    //    and the schema declares no conditional waiver: an "ability without the
    //    two start fields" is reported by the IDE's own schema as well.)
    for component in ["hms", "openharmony"] {
        let path = root.contents().join(format!(
            "sdk/default/{component}/toolchains/modulecheck/module.json"
        ));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let value: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let required = value
            .pointer("/properties/module/properties/abilities/items/required")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| panic!("{}: no unconditional abilities required", path.display()));
        let required: Vec<&str> = required
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(
            required,
            vec![
                "name",
                "srcEntry",
                "startWindowIcon",
                "startWindowBackground"
            ],
            "{}",
            path.display()
        );
    }
    let mut abilities_seen = 0usize;
    for (path, role) in stage_manifest_templates(root.contents()) {
        if role != ConfigRole::ModuleManifest {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        if !text.contains("\"abilities\"") {
            continue;
        }
        abilities_seen += 1;
        assert!(
            text.contains("startWindowIcon") && text.contains("startWindowBackground"),
            "{}: a shipped ability omits the two start fields the schema requires",
            path.display()
        );
    }
    assert!(
        abilities_seen > 0,
        "no shipped manifest declares an ability; this guard would be vacuous"
    );

    // 7. The false-positive guard: every Stage-manifest template the installed
    //    build ships is a *correct* document for the schema this adapter names,
    //    so none of them may produce a schema diagnostic. This is the check that
    //    would catch a wrong SDK component or a wrongly evaluated conditional.
    let mut checked = 0usize;
    for (path, role) in stage_manifest_templates(root.contents()) {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let document = ConfigDocument::parse(&text, ConfigDialect::Json5);
        assert!(
            document.is_structurally_complete(),
            "{}: the template does not parse",
            path.display()
        );
        let diagnostics = registry.validate(&document, role);
        assert!(
            diagnostics.is_empty(),
            "{} must not be diagnosed: {diagnostics:?}",
            path.display()
        );
        checked += 1;
    }
    println!("template manifests checked: {checked}");
    assert!(
        checked > 0,
        "no manifest template was found under {}",
        root.contents().display()
    );
}

/// The Stage-manifest templates the installed build ships, discovered with a
/// bound rather than by trusting a fixed list: `(path, role)` for the
/// `app.json5`/`module.json5` files under the two template roots DevEco Studio
/// uses. A build that moved them yields an empty list and fails the caller
/// loudly, which is the honest answer — not a silent pass.
fn stage_manifest_templates(contents: &std::path::Path) -> Vec<(std::path::PathBuf, ConfigRole)> {
    const MAX_ENTRIES: usize = 20_000;
    const MAX_DEPTH: usize = 12;
    let roots = [
        contents.join("plugins/codegenie-plugin/previewProjectTemplate"),
        contents.join("plugins/codegenie-plugin/previewProject"),
        contents.join("plugins/harmony/lib/templates"),
    ];
    let mut found = Vec::new();
    let mut visited = 0usize;
    let mut stack: Vec<(std::path::PathBuf, usize)> = roots
        .iter()
        .filter(|root| root.is_dir())
        .cloned()
        .map(|root| (root, 0))
        .collect();
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH || visited >= MAX_ENTRIES {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited >= MAX_ENTRIES {
                break;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let name = entry.file_name();
                if name == "node_modules" || name == "oh_modules" || name == ".git" {
                    continue;
                }
                stack.push((path, depth + 1));
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let role = match name {
                "app.json5" => ConfigRole::AppManifest,
                "module.json5" => ConfigRole::ModuleManifest,
                _ => continue,
            };
            found.push((path, role));
        }
    }
    found.sort();
    found
}

/// The two profile purposes against the **real** vendor bytes: what the shipped
/// schemas constrain must be reported, and what they do not constrain must not
/// be invented.
///
/// The backup schema is the interesting one. It declares a single property
/// (`includes`) with no `required`, no `propertyNames` and no
/// `additionalProperties`, and its `pattern` uses look-ahead
/// (`^(?!.*/el3/)(?!.*/el4/).*`). The bounded ECMAScript engine in
/// `schema/ecma_regex.rs` honours that look-around, so an `includes` entry that
/// contains `/el3/` or `/el4/` is now reported as a `schema-pattern` violation —
/// the same verdict DevEco's own AJV `RegExp.test` returns — instead of the
/// earlier silent under-report. The vendor's own preview template ships
/// `{"allowToBackupRestore": true}`, which is *not* one of its properties; a
/// report on that document would be a false positive on Huawei's own file, so it
/// is still asserted clean here.
#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn the_real_profile_schemas_answer_without_inventing_constraints() {
    let root = root();
    let version = version(&root);
    let load = load_registry(
        root.contents(),
        &version,
        &FsSchemaReader,
        &ConfigLimits::default(),
    );
    println!("warnings: {:?}", load.warnings);
    let registry = load.registry;

    // --- the pages purpose -------------------------------------------------
    let pages = ConfigRole::ProfileMainPages;
    assert!(
        registry.compiled(pages).is_some(),
        "the real pages schema must load: {:?}",
        load.warnings
    );
    for (text, expected) in [
        (r#"{"src": ["pages/Index"]}"#, None),
        (r#"{}"#, Some("schema-required")),
        (r#"{"src": []}"#, Some("schema-min-items")),
        (r#"{"src": "pages/Index"}"#, Some("schema-type")),
        (r#"{"src": ["a", "a"]}"#, Some("schema-unique-items")),
    ] {
        let document = ConfigDocument::parse(text, ConfigDialect::Json);
        assert!(document.is_structurally_complete(), "{text}");
        let diagnostics = registry.validate(&document, pages);
        let codes: Vec<&str> = diagnostics.iter().map(|d| d.code).collect();
        println!("pages {text} -> {codes:?}");
        match expected {
            Some(code) => assert!(codes.contains(&code), "{text}: {diagnostics:?}"),
            None => assert!(diagnostics.is_empty(), "{text}: {diagnostics:?}"),
        }
    }
    // The key whitelist is `propertyNames.enum`. Whether the evaluator reports
    // its membership as a diagnostic, an unknown key must not pass silently:
    // `src` is still required.
    let text = r#"{"srcx": []}"#;
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    let codes: Vec<&str> = registry
        .validate(&document, pages)
        .iter()
        .map(|d| d.code)
        .collect();
    println!("pages unknown key -> {codes:?}");
    assert!(codes.contains(&"schema-required"), "{text}: {codes:?}");

    // --- the backup purpose ------------------------------------------------
    let backup = ConfigRole::ProfileBackupConfig;
    assert!(
        registry.compiled(backup).is_some(),
        "the real backup schema must load: {:?}",
        load.warnings
    );
    // The vendor's own template document: an undeclared key, allowed by
    // default, and not reported.
    let template = r#"{"allowToBackupRestore": true}"#;
    let document = ConfigDocument::parse(template, ConfigDialect::Json);
    let diagnostics = registry.validate(&document, backup);
    assert!(
        diagnostics.is_empty(),
        "the vendor template must validate cleanly: {diagnostics:?}"
    );
    for (text, expected) in [
        (r#"{"includes": ["files/a"]}"#, None),
        (r#"{"includes": "files"}"#, Some("schema-type")),
        (r#"{"includes": ["files/a", 7]}"#, Some("schema-type")),
        (r#"{}"#, None),
        // The issue's repro: the vendor look-ahead forbids an `/el3/` or `/el4/`
        // segment, and DevEco's AJV `RegExp.test` reports `pattern` for it. The
        // bounded ECMAScript engine must agree on the real bytes.
        (
            r#"{"includes": ["/storage/el3/private"]}"#,
            Some("schema-pattern"),
        ),
        (
            r#"{"includes": ["/storage/el4/private"]}"#,
            Some("schema-pattern"),
        ),
        (r#"{"includes": ["/storage/el2/private"]}"#, None),
        (r#"{"includes": ["/el3"]}"#, None),
        (r#"{"includes": ["/A/EL3/B"]}"#, None),
    ] {
        let document = ConfigDocument::parse(text, ConfigDialect::Json);
        assert!(document.is_structurally_complete(), "{text}");
        let diagnostics = registry.validate(&document, backup);
        let codes: Vec<&str> = diagnostics.iter().map(|d| d.code).collect();
        println!("backup {text} -> {codes:?}");
        match expected {
            Some(code) => assert!(codes.contains(&code), "{text}: {diagnostics:?}"),
            None => assert!(diagnostics.is_empty(), "{text}: {diagnostics:?}"),
        }
    }
    // The declared `pattern` uses look-ahead, which the `regex` crate cannot
    // compile; the bounded ECMAScript engine honours it, so it is no longer
    // recorded as a degradation on the real vendor bytes. An unenforceable rule
    // must not become a false positive either, so this assertion is only made
    // for a pattern this engine actually evaluated.
    let degraded = registry
        .compiled(backup)
        .expect("the backup schema")
        .degraded()
        .to_vec();
    println!("backup degradations: {degraded:?}");
    assert!(
        !degraded
            .iter()
            .any(|reason| reason.contains("did not compile")),
        "the look-ahead pattern is enforced by the ECMAScript engine, so it must \
         not be recorded as a degradation: {degraded:?}"
    );
    let text = r#"{"includes": ["/storage/el3/private"]}"#;
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    let codes: Vec<&str> = registry
        .validate(&document, backup)
        .iter()
        .map(|d| d.code)
        .collect();
    println!("backup {text} -> {codes:?}");
    assert!(
        codes.contains(&"schema-pattern"),
        "the instance the issue reports must be reported on the real schema: {codes:?}"
    );
}
