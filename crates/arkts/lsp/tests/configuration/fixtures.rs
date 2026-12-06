//! Hermetic coverage of the configuration pipeline over committed fixtures that
//! mirror a real HarmonyOS Stage-model project, plus the element-resource schema
//! path driven through the same loader the server uses.
//!
//! The fixtures live under `tests/fixtures/config/` and are read as text; no test
//! here touches an external installation. The real-DevEco variant is a separate
//! `#[ignore]`d test at the bottom, so the default run stays hermetic.
//!
//! # What the role assertions pin
//!
//! `ConfigLayout::role_of` is the only thing that decides which schema may answer
//! for a file, so a wrong role is a wrong answer waiting to happen: an
//! `AppScope/app.json5` that matched `ModuleManifest` would borrow a schema it was
//! never verified for. The table below therefore fixes every fixture's role.
//!
//! # What the schema assertions pin
//!
//! `app.json5` and `module.json5` are answered from the SDK's Stage-model
//! module-check schemas, which the adapter names explicitly (and which the
//! mapping test here pins without reading an installation); the FA-model
//! `HarmonyProfile.json` schemas are never borrowed for them. The
//! element-resource role gets a *hermetic* schema through `load_registry_with_plan`
//! so completion, hover and a validation diagnostic are exercised without
//! depending on the user's installation. The opt-in test at the bottom repeats
//! the same fixtures through the real adapter.

use std::path::{Path, PathBuf};

use arkts_lsp::config_lang::syntax::ConfigDocument;
use arkts_lsp::config_lang::{
    CompletionCompleteness, ConfigDialect, ConfigLayout, ConfigLimits, ConfigRole, FsSchemaReader,
    MemSchemaReader, RolePlan, RoleSchemaState, SchemaDialect, SchemaProduct, SchemaTarget,
    adapter_plan, load_registry, load_registry_with_plan,
};
use arkts_lsp::text::TextPosition;
use arkts_lsp_test_support::deveco;
use arkts_lsp_test_support::optin;
use sha2::{Digest, Sha256};

/// Every fixture, with the role its path must resolve to.
const FIXTURES: &[(&str, ConfigRole)] = &[
    ("build-profile.json5", ConfigRole::ProjectBuildProfile),
    ("oh-package.json5", ConfigRole::ProjectPackage),
    ("AppScope/app.json5", ConfigRole::AppManifest),
    ("entry/build-profile.json5", ConfigRole::ModuleBuildProfile),
    ("entry/oh-package.json5", ConfigRole::ModulePackage),
    ("entry/src/main/module.json5", ConfigRole::ModuleManifest),
    (
        "entry/src/main/resources/base/element/string.json",
        ConfigRole::ElementResource,
    ),
    (
        "entry/src/main/resources/base/element/color.json",
        ConfigRole::ElementResource,
    ),
    (
        "entry/src/main/resources/base/profile/main_pages.json",
        ConfigRole::ProfileMainPages,
    ),
    (
        "entry/src/main/resources/base/profile/backup_config.json",
        ConfigRole::ProfileBackupConfig,
    ),
    (
        "entry/src/main/resources/zh_CN/element/string.json",
        ConfigRole::ElementResource,
    ),
    // The two project-level build/lint configuration files. Their roles were
    // assigned by and their schemas were missing until wired them up.
    (
        "hvigor/hvigor-config.json5",
        ConfigRole::ProjectHvigorConfig,
    ),
    ("code-linter.json5", ConfigRole::ProjectCodeLinter),
];

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config")
}

fn layout() -> ConfigLayout {
    ConfigLayout::new(fixture_dir(), vec![fixture_dir().join("entry")])
}

/// The fixture's path and text. Panics with the path when it cannot be read, so
/// a renamed fixture fails loudly rather than silently skipping coverage.
fn fixture(relative: &str) -> (PathBuf, String) {
    let path = fixture_dir().join(relative);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    (path, text)
}

fn dialect_of(path: &Path) -> ConfigDialect {
    ConfigDialect::from_path(path).unwrap_or_else(|| panic!("{} names no dialect", path.display()))
}

/// Parse a fixture, require clean syntax and a sound semantic parse, and — when
/// the text is also strict JSON — require `serde_json` and the `json5` crate to
/// agree on the value.
fn assert_fixture_parses(relative: &str) {
    let (path, text) = fixture(relative);
    let document = ConfigDocument::parse(&text, dialect_of(&path));
    assert!(
        document.syntax_diagnostics().is_empty(),
        "{relative}: syntax errors {:?}",
        document.syntax_diagnostics()
    );
    assert!(
        document.degraded().is_empty(),
        "{relative}: degraded {:?}",
        document.degraded()
    );
    assert!(
        document.is_structurally_complete(),
        "{relative}: semantic parse failed: {:?}",
        document.semantic_error()
    );
    let semantic = document.semantic().expect("the semantic value");
    if let Ok(strict) = serde_json::from_str::<serde_json::Value>(&text) {
        assert_eq!(
            semantic, &strict,
            "{relative}: the json5 crate and serde_json disagree"
        );
    }
}

#[test]
fn every_fixture_gets_the_role_its_path_implies() {
    let layout = layout();
    for (relative, role) in FIXTURES {
        let (path, _) = fixture(relative);
        assert_eq!(layout.role_of(&path), *role, "{relative}");
    }
    // The project/module roots are exactly the two the fixture project has.
    assert_eq!(layout.project_root(), fixture_dir().as_path());
    assert_eq!(layout.module_roots(), &[fixture_dir().join("entry")]);
}

#[test]
fn every_fixture_parses_cleanly_and_agrees_across_parsers() {
    for (relative, _) in FIXTURES {
        assert_fixture_parses(relative);
    }
}

/// The hermetic element-resource schema: the subset of the real one the tests
/// below depend on, written here so the assertions do not move with the user's
/// DevEco build.
const ELEMENT_SCHEMA: &str = r##"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "title": "Element resource",
  "type": "object",
  "maxProperties": 1,
  "additionalProperties": false,
  "properties": {
    "string": {
      "type": "array",
      "description": "String resources.",
      "items": {
        "type": "object",
        "required": ["name", "value"],
        "additionalProperties": false,
        "properties": {
          "name": {"type": "string", "pattern": "^[A-Za-z][A-Za-z0-9_]*$"},
          "value": {"type": "string"}
        }
      }
    },
    "color": {
      "type": "array",
      "description": "Color resources.",
      "items": {
        "type": "object",
        "required": ["name", "value"],
        "additionalProperties": false,
        "properties": {
          "name": {"type": "string", "pattern": "^[A-Za-z][A-Za-z0-9_]*$"},
          "value": {"type": "string", "pattern": "^#[0-9A-Fa-f]{6,8}$"}
        }
      }
    }
  }
}"##;

/// Build an `ElementResource` registry from [`ELEMENT_SCHEMA`] through the real
/// loader, using a reader that keeps every byte in memory.
fn element_registry() -> arkts_lsp::config_lang::SchemaRegistry {
    let bytes = ELEMENT_SCHEMA.as_bytes().to_vec();
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let mut reader = MemSchemaReader::new();
    reader.insert("/schema/element.json", bytes);
    let plan = vec![RolePlan {
        role: ConfigRole::ElementResource,
        product: SchemaProduct::Resource,
        dialect: SchemaDialect::Draft07,
        expected_sha256: digest,
        target: SchemaTarget::File {
            path: "element.json".to_string(),
        },
    }];
    let load = load_registry_with_plan(
        Path::new("/schema"),
        &plan,
        "test",
        &reader,
        &ConfigLimits::default(),
    );
    assert!(
        load.registry
            .identity(ConfigRole::ElementResource)
            .is_some(),
        "the hermetic element schema must load: {:?}",
        load.warnings
    );
    assert_eq!(load.file_reads, 1);
    load.registry
}

#[test]
fn the_element_role_answers_completion_hover_and_validation() {
    let registry = element_registry();
    let role = ConfigRole::ElementResource;

    // 1. Property completion at the root of a half-written resource document.
    let text = "{ }";
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    let labels: Vec<&str> = analysis
        .completions
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(labels.contains(&"string"), "{labels:?}");
    assert!(labels.contains(&"color"), "{labels:?}");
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

    // 2. Hover on the top-level resource key of the real fixture.
    let (_, text) = fixture("entry/src/main/resources/base/element/string.json");
    let document = ConfigDocument::parse(&text, ConfigDialect::Json);
    let offset = TextPosition::new(text.find("\"string\"").expect("the key") as u32 + 1);
    let analysis = registry.analyze(&document, role, offset);
    let hover = analysis.hover.expect("hover on the `string` property");
    assert!(hover.markdown.contains("array"), "{}", hover.markdown);
    assert!(
        hover.markdown.contains("String resources."),
        "{}",
        hover.markdown
    );

    // 3. One real validation diagnostic, with its range on the offending key.
    let bad = r#"{"unknown": []}"#;
    let document = ConfigDocument::parse(bad, ConfigDialect::Json);
    let diagnostics = registry.validate(&document, role);
    let codes: Vec<&str> = diagnostics.iter().map(|d| d.code).collect();
    assert!(
        codes.contains(&"schema-additional-property"),
        "{diagnostics:?}"
    );
    let diagnostic = diagnostics
        .iter()
        .find(|d| d.code == "schema-additional-property")
        .expect("the additional-property diagnostic");
    assert_eq!(&bad[diagnostic.range], "\"unknown\"");
}

#[test]
fn a_nested_key_in_a_qualifier_resource_document_completes() {
    let registry = element_registry();
    let role = ConfigRole::ElementResource;
    let (_, text) = fixture("entry/src/main/resources/zh_CN/element/string.json");
    // Mid-typing shape of a qualifier-nested resource document: the second
    // element is being written and holds an empty key.
    let injected = text.replace("\n  ]\n}", ",\n    { \"\" }\n  ]\n}");
    assert_ne!(injected, text, "the injection point moved");
    let caret = TextPosition::new(injected.rfind("\"\"").expect("the empty key") as u32 + 1);
    let analysis = registry.analyze(
        &ConfigDocument::parse(&injected, ConfigDialect::Json),
        role,
        caret,
    );
    let labels: Vec<&str> = analysis
        .completions
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["name", "value"]);
}

#[test]
fn the_real_adapter_plan_routes_both_stage_manifests_to_sdk_modulecheck_schemas() {
    // The plan's targets are the real ones; only the hashes are recomputed so a
    // hermetic reader can stand in for the installation. The point of the test
    // is the *mapping*: `app.json5` and `module.json5` are answered from the SDK
    // module-check schemas the IDE itself uses, never from the FA
    // `HarmonyProfile.json` (`configcheck/configSchema_*.json`) lookalike.
    let root = Path::new("/toolchain");
    let mut reader = MemSchemaReader::new();
    let mut plan = adapter_plan();
    for entry in &mut plan {
        let SchemaTarget::File { path } = &entry.target else {
            continue;
        };
        assert!(
            !path.contains("configcheck/"),
            "{:?} must not answer from the FA HarmonyProfile.json schema",
            entry.role
        );
        let bytes = hermetic_schema_for(entry.role).as_bytes().to_vec();
        entry.expected_sha256 = Sha256::digest(&bytes).into();
        reader.insert(root.join(path), bytes);
    }
    for (role, path) in [
        (
            ConfigRole::AppManifest,
            "sdk/default/hms/toolchains/modulecheck/app.json",
        ),
        (
            ConfigRole::ModuleManifest,
            "sdk/default/hms/toolchains/modulecheck/module.json",
        ),
    ] {
        let entry = plan
            .iter()
            .find(|entry| entry.role == role)
            .expect("planned");
        assert_eq!(
            entry.target,
            SchemaTarget::File {
                path: path.to_string()
            },
            "{role:?}"
        );
    }
    let load = load_registry_with_plan(root, &plan, "test", &reader, &ConfigLimits::default());
    // Every file-backed role really loaded, so the answers below are the
    // mapping's, not a missing fixture. (The element-resource schema lives
    // inside a JAR and has its own hermetic reader above.)
    for role in [
        ConfigRole::ProjectBuildProfile,
        ConfigRole::ModuleBuildProfile,
        ConfigRole::ProjectPackage,
        ConfigRole::ModulePackage,
        ConfigRole::AppManifest,
        ConfigRole::ModuleManifest,
    ] {
        assert!(
            load.registry.identity(role).is_some(),
            "{role:?} should have loaded from the in-memory reader: {:?}",
            load.warnings
        );
    }
    // Only the profile payload keeps the honest schema-less answer.
    let state = load.registry.state(ConfigRole::ProfilePayload);
    assert!(
        matches!(state, RoleSchemaState::NoSchema { .. }),
        "{state:?}"
    );
    assert!(
        state.reason().is_some_and(|reason| reason.len() > 20),
        "the reason must explain why: {state:?}"
    );

    // Both committed Stage fixtures are answered from their role's schema: they
    // are correct documents, so validation is clean where the schema constrains
    // them, and hover reports the property the caret is on.
    for (relative, role, property) in [
        ("AppScope/app.json5", ConfigRole::AppManifest, "bundleName"),
        (
            "entry/src/main/module.json5",
            ConfigRole::ModuleManifest,
            "name",
        ),
    ] {
        let (path, text) = fixture(relative);
        assert_eq!(layout().role_of(&path), role, "{relative}");
        let document = ConfigDocument::parse(&text, dialect_of(&path));
        assert!(document.is_structurally_complete(), "{relative}");
        assert!(
            load.registry.validate(&document, role).is_empty(),
            "{relative}: {:?}",
            load.registry.validate(&document, role)
        );
        let offset = TextPosition::new(text.find(property).expect("the property") as u32 + 1);
        let analysis = load.registry.analyze(&document, role, offset);
        let hover = analysis.hover.expect("hover on the fixture property");
        assert!(
            !hover.markdown.contains("_Schema:"),
            "{relative}: hover carries no provenance trailer: {}",
            hover.markdown
        );
        // The identity the removed line used to render is still there, with the
        // same facts, and still feeds the diagnostic `resultId`.
        let identity = load
            .registry
            .identity(role)
            .unwrap_or_else(|| panic!("{relative}: the role loaded a schema"));
        assert!(
            identity.provenance().contains(&identity.origin),
            "{relative}: the identity keeps its origin: {}",
            identity.provenance()
        );
    }

    // A document that violates the served schema is diagnosed at the exact
    // ranges: a missing required property at the object, and a key its
    // `propertyNames` set forbids at the key.
    let missing = "{\"module\": {}}";
    let document = ConfigDocument::parse(missing, ConfigDialect::Json5);
    let diagnostics = load
        .registry
        .validate(&document, ConfigRole::ModuleManifest);
    let codes: Vec<&str> = diagnostics.iter().map(|item| item.code).collect();
    assert!(codes.contains(&"schema-required"), "{diagnostics:?}");
    let required = diagnostics
        .iter()
        .find(|item| item.code == "schema-required")
        .expect("the required-property diagnostic");
    assert_eq!(&missing[required.range], "{");

    // The recorded amendment widens the one unconditional enumeration the two
    // SDK components disagree on, and only that one: the value the `hms` bytes
    // lack is accepted, a typo is not.
    for (document_text, expected) in [
        (
            r#"{"module": {"name": "entry", "type": "entry", "extensionAbilities": [{"type": "sysPicker/camera"}]}}"#,
            None,
        ),
        (
            r#"{"module": {"name": "entry", "type": "entry", "extensionAbilities": [{"type": "bogus"}]}}"#,
            Some("schema-enum"),
        ),
    ] {
        let document = ConfigDocument::parse(document_text, ConfigDialect::Json5);
        let diagnostics = load
            .registry
            .validate(&document, ConfigRole::ModuleManifest);
        match expected {
            None => assert!(diagnostics.is_empty(), "{document_text}: {diagnostics:?}"),
            Some(code) => assert!(
                diagnostics.iter().any(|item| item.code == code),
                "{document_text}: {diagnostics:?}"
            ),
        }
    }

    let unknown = "{\"modul\": {}}";
    let document = ConfigDocument::parse(unknown, ConfigDialect::Json5);
    let diagnostics = load
        .registry
        .validate(&document, ConfigRole::ModuleManifest);
    let forbidden = diagnostics
        .iter()
        .find(|item| item.code == "schema-enum")
        .expect("the propertyNames diagnostic");
    assert_eq!(&unknown[forbidden.range], "\"modul\"");
}

/// A minimal schema for a file-backed role, used only to make the hermetic
/// reader load every role. The shape is irrelevant except for the two Stage
/// manifests, whose roles must be answerable: the dialect is not irrelevant,
/// because the loader refuses a schema that declares the wrong one.
fn hermetic_schema_for(role: ConfigRole) -> String {
    match role {
        ConfigRole::ProjectPackage | ConfigRole::ModulePackage => {
            r##"{"$schema":"http://json-schema.org/draft-04/schema#","type":"object","properties":{"name":{"type":"string"}}}"##
                .to_string()
        }
        ConfigRole::AppManifest => r##"{"$schema":"http://json-schema.org/draft-07/schema#","title":"JSON schema for app.json","type":"object","propertyNames":{"enum":["app"]},"required":["app"],"properties":{"app":{"type":"object","description":"The application-wide configuration.","required":["bundleName"],"properties":{"bundleName":{"type":"string","description":"The bundle name."},"versionCode":{"type":"integer"},"deviceTypes":{"type":"array","items":{"enum":["phone","tablet"]}}}}}}"##
            .to_string(),
        ConfigRole::ModuleManifest => r##"{"$schema":"http://json-schema.org/draft-07/schema#","title":"JSON schema for module.json","type":"object","propertyNames":{"enum":["module"]},"required":["module"],"properties":{"module":{"type":"object","description":"The module-wide configuration.","required":["name","type"],"properties":{"name":{"type":"string","description":"The module name."},"type":{"enum":["entry","feature","shared","har"]},"abilities":{"type":"array","items":{"type":"object","required":["name","srcEntry"],"properties":{"name":{"type":"string"},"srcEntry":{"type":"string"},"exported":{"type":"boolean"}}}},"extensionAbilities":{"type":"array","items":{"type":"object","properties":{"type":{"enum":["form","liveViewCard"]}}}}}}}}"##
            .to_string(),
        _ => format!(
            r##"{{"type":"object","properties":{{"{}":{{"type":"object"}}}}}}"##,
            role.name()
        ),
    }
}

/// The opt-in real-installation run. Not part of the default gates: it reads the
/// user's own DevEco Studio tree, whose schema bytes are not redistributable.
///
/// This is an `#[ignore]`d test, so running it is an explicit request: a missing
/// variable or an invalid root fails loudly (`HAPX-SKIP:`) rather than printing
/// a skip line and reporting `ok`.
#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn the_same_fixtures_load_through_the_real_adapter_when_available() {
    let root = deveco::required_root("the real-adapter fixture run");
    let version = root
        .version()
        .unwrap_or_else(|reason| optin::fail_missing(&reason))
        .value;
    let load = load_registry(
        root.contents(),
        &version,
        &FsSchemaReader,
        &ConfigLimits::default(),
    );
    assert!(
        load.registry
            .identity(ConfigRole::ElementResource)
            .is_some(),
        "the real element schema must load: {:?}",
        load.warnings
    );
    // The Stage-manifest roles load from the real SDK module-check schemas, and
    // only the profile payload stays schema-less.
    for role in [ConfigRole::AppManifest, ConfigRole::ModuleManifest] {
        let identity = load.registry.identity(role).unwrap_or_else(|| {
            panic!("{role:?} must load from the real plan: {:?}", load.warnings)
        });
        assert!(
            identity.origin.contains("toolchains/modulecheck/"),
            "{role:?}: {}",
            identity.origin
        );
        assert!(
            identity.provenance().contains(&version),
            "{role:?}: {}",
            identity.provenance()
        );
    }
    assert_eq!(
        load.registry.state(ConfigRole::ProfilePayload).name(),
        "no-schema"
    );
    // Both committed Stage manifests are *correct* documents for the real
    // schema: no diagnostic may be reported on them (this is the false-positive
    // guard for the schemas' degraded conditional keywords).
    for (relative, role) in [
        ("AppScope/app.json5", ConfigRole::AppManifest),
        ("entry/src/main/module.json5", ConfigRole::ModuleManifest),
    ] {
        let (path, text) = fixture(relative);
        assert_eq!(layout().role_of(&path), role, "{relative}");
        let document = ConfigDocument::parse(&text, dialect_of(&path));
        let diagnostics = load.registry.validate(&document, role);
        assert!(diagnostics.is_empty(), "{relative}: {diagnostics:?}");
    }
    // Every fixture still parses and still gets its role.
    let layout = layout();
    for (relative, role) in FIXTURES {
        let (path, text) = fixture(relative);
        assert_eq!(layout.role_of(&path), *role, "{relative}");
        let document = ConfigDocument::parse(&text, dialect_of(&path));
        assert!(
            document.syntax_diagnostics().is_empty(),
            "{relative}: {:?}",
            document.syntax_diagnostics()
        );
        assert!(document.is_structurally_complete(), "{relative}");
    }
    // The real element schema answers on a half-written resource document.
    let document = ConfigDocument::parse("{ }", ConfigDialect::Json);
    let analysis =
        load.registry
            .analyze(&document, ConfigRole::ElementResource, TextPosition::new(2));
    let labels: Vec<&str> = analysis
        .completions
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(labels.contains(&"string"), "{labels:?}");
}
