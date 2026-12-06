//! The two project-level configuration roles — `hvigor/hvigor-config.json5`
//! (`ConfigRole::ProjectHvigorConfig`) and `code-linter.json5`
//! (`ConfigRole::ProjectCodeLinter`) — end to end.
//!
//! Both roles are wired to the schemas the IDE itself ships (`deveco-res/5`).
//! This file pins, for each role:
//!
//! 1. **Role to vendor source** — the real adapter plan's targets: a named,
//!    hashed file under `tools/hvigor/hvigor/res/` for the hvigor config, and a
//!    named, hashed JAR member of the version-stamped `ohos-resource-*.jar`
//!    for the code-linter config. The bytes served here are the repository's
//!    hermetic fixtures under `tests/fixtures/config/schemas/` (documented
//!    there with the real source identity), so the default run reads no
//!    installation; the real bytes are checked by the `#[ignore]`d
//!    `oracle_config_schema` test.
//! 2. **What each schema answers** — property candidates, key/value hover with
//!    its provenance line, and every constraint class the vendor schema
//!    declares: required, type, enum, pattern, collection bounds and the
//!    code-linter rule-value `oneOf` (severity integer, severity string, or
//!    the `[severity, options]` tuple) including the `overrides` combinations.
//! 3. **What it must not answer** — the hvigor schema's misspelled
//!    `propertyName` (singular) is not a keyword, so the `logging` key
//!    whitelist is *not* enforced; the code-linter schema's look-ahead
//!    `ruleSetName` pattern cannot compile, so it is recorded as a degradation
//!    instead of producing a match diagnostic. Neither may become an invented
//!    diagnostic, and neither may pass silently.
//! 4. **No residue** — candidates and diagnostics follow the document through
//!    an edit, a close, a watched change and a deletion, and a schema that is
//!    no longer loaded leaves no stale hover, candidate or diagnostic.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::syntax::ConfigDocument;
use arkts_lsp::config_lang::{
    CompletionCompleteness, ConfigDialect, ConfigLayout, ConfigLimits, ConfigRole, Degraded,
    MemSchemaReader, RolePlan, SchemaDialect, SchemaProduct, SchemaRegistry, SchemaTarget,
    adapter_plan, load_registry_with_plan,
};
use arkts_lsp::features::config;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, TextPosition, path_to_uri, uri_to_path};
use arkts_lsp_test_support::jar::build_zip;
use arkts_lsp_test_support::snapshot::single_module_project;
use lsp_types::Position;
use sha2::{Digest, Sha256};

/// The project root of the hermetic fixture used for the protocol-level tests.
const PROJECT: &str = "/c/project";
const MODULE: &str = "/c/project/entry";
const ETS_ROOT: &str = "/c/project/entry/src/main/ets";
const PAGE: &str = "/c/project/entry/src/main/ets/pages/Index.ets";
/// The toolchain root the schema reader is addressed at. The version segment
/// is what makes the loader spell `ohos-resource-<version>.jar`, so it names a
/// build rather than the placeholder the support harness uses.
const DEVECO: &str = "/c/deveco/api-1.0-ide-26.0.0.851";
const VERSION: &str = "26.0.0.851";
/// `<project>/hvigor/hvigor-config.json5`, the hvigor build-system
/// configuration document.
const HVIGOR_CONFIG: &str = "/c/project/hvigor/hvigor-config.json5";
/// `<project>/code-linter.json5`, the code-linter configuration document.
const CODE_LINTER: &str = "/c/project/code-linter.json5";

/// The hvigor configuration document the schema's own examples describe: the
/// hvigor plugin dependency, a daemon/parallel execution choice and the log
/// level. It is a *correct* document, so it must validate cleanly.
const HVIGOR_CONFIG_TEXT: &str = r#"{
  // The hvigor plugin the project's build scripts are written against.
  "modelVersion": "5.0.0",
  "dependencies": {
    "@ohos/hvigor-ohos-plugin": "1.0.0"
  },
  "execution": {
    "daemon": true,
    "parallel": true,
    "optimizationStrategy": "performance"
  },
  "logging": {
    "level": "info"
  },
  "properties": {
    "hvigor.cacheDir": "./.hvigor"
  }
}"#;

/// A code-linter document using three of the seven keys, the severity string
/// spelling, the `[severity, options]` tuple and one `overrides` entry — the
/// combination the linter's own documentation shows.
const CODE_LINTER_TEXT: &str = r#"{
  "ruleSet": ["plugin:@typescript-eslint/recommended", "plugin:@performance/recommended"],
  "rules": {
    "@typescript-eslint/no-explicit-any": "error",
    "eqeqeq": 2,
    "@performance/no-high-loaded-frame-rate-range": ["error", { "exclude": [] }]
  },
  "overrides": [
    {
      "files": ["**/*.ets"],
      "rules": { "@hw-stylistic/quotes": "warn" }
    }
  ],
  "extRuleSet": [
    { "ruleSetName": "@scope/rules", "packagePath": "rules" }
  ]
}"#;

/// One hermetic fixture's bytes. The digests are recomputed below, so these are
/// the repository's derived subsets — never the vendor bytes (see the fixture
/// README for the recorded source identity, and the no-redistribution
/// assertion in [`project_registry`]).
fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/config/schemas")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// One project-level role's hermetic bytes: the repository's derived subset
/// under `tests/fixtures/config/schemas/`, never the vendor file itself.
fn role_bytes(role: ConfigRole) -> Vec<u8> {
    match role {
        ConfigRole::ProjectHvigorConfig => fixture("hvigor-config-schema.json"),
        ConfigRole::ProjectCodeLinter => fixture("code-linter-schema.json"),
        other => panic!("{other:?} is not a project-level role"),
    }
}

/// Place `bytes` where the plan's target actually reads them.
///
/// A `File` target reads them at its own path; a `JarMember` target reads the
/// **version-stamped archive** the loader spells from the target's directory
/// and stem (`<dir>/<stem><version>.jar`), so the hermetic reader is handed a
/// real ZIP containing the member rather than a file that merely happens to
/// share the member's name. Serving the member flat would leave the loader's
/// archive read — the bounded extraction, the member lookup, the duplicate and
/// budget refusals — unexercised and would silently degrade the role to
/// `not present`.
fn place(reader: &mut MemSchemaReader, root: &Path, target: &SchemaTarget, bytes: Vec<u8>) {
    match target {
        SchemaTarget::File { path } => {
            reader.insert(root.join(path), bytes);
        }
        SchemaTarget::JarMember { dir, stem, member } => {
            let jar = build_zip(&[(member.as_str(), 8, bytes.as_slice())]);
            reader.insert(root.join(dir).join(format!("{stem}{VERSION}.jar")), jar);
        }
        SchemaTarget::NoSchema { reason } => {
            panic!("a project-level role must name a vendor source, not no_schema: {reason}")
        }
    }
}

/// The real adapter plan's two project-level entries, with the fixture bytes
/// served where each entry's own target reads them.
///
/// The digests are recomputed over those bytes, so the loader's verification is
/// exercised on the real target shapes — a `File` beside hvigor, and a member
/// of the version-stamped `ohos-resource-<version>.jar` — without reading the
/// vendor installation.
fn project_plan_and_reader() -> (Vec<RolePlan>, MemSchemaReader) {
    let root = Path::new(DEVECO);
    let mut reader = MemSchemaReader::new();
    let mut plan: Vec<RolePlan> = adapter_plan()
        .into_iter()
        .filter(|entry| {
            matches!(
                entry.role,
                ConfigRole::ProjectHvigorConfig | ConfigRole::ProjectCodeLinter
            )
        })
        .collect();
    assert_eq!(
        plan.len(),
        2,
        "both project-level roles are planned, and nothing else"
    );
    for entry in &mut plan {
        let bytes = role_bytes(entry.role);
        entry.expected_sha256 = Sha256::digest(&bytes).into();
        place(&mut reader, root, &entry.target, bytes);
    }
    (plan, reader)
}

fn project_registry() -> SchemaRegistry {
    let (plan, reader) = project_plan_and_reader();
    let load = load_registry_with_plan(root(), &plan, VERSION, &reader, &ConfigLimits::default());
    assert!(load.warnings.is_empty(), "warnings: {:?}", load.warnings);
    assert_eq!(load.file_reads, 2, "one read per role");
    load.registry
}

fn root() -> &'static Path {
    Path::new(DEVECO)
}

fn labels(items: &[arkts_lsp::config_lang::ConfigCompletion]) -> Vec<&str> {
    items.iter().map(|item| item.label.as_str()).collect()
}

/// Property candidates in a stable, order-independent form: the projection
/// layer owns `sortText`, so an assertion on the set is the honest one here.
fn offered(items: &[arkts_lsp::config_lang::ConfigCompletion]) -> Vec<&str> {
    let mut labels = labels(items);
    labels.sort_unstable();
    labels
}

fn diagnostic_codes(diagnostics: &[arkts_lsp::config_lang::ConfigDiagnostic]) -> Vec<&'static str> {
    diagnostics.iter().map(|d| d.code).collect()
}

fn validate(registry: &SchemaRegistry, text: &str, role: ConfigRole) -> Vec<&'static str> {
    let document = ConfigDocument::parse(text, ConfigDialect::Json5);
    assert!(document.is_structurally_complete(), "{text}");
    diagnostic_codes(&registry.validate(&document, role))
}

/// The role-to-vendor-source mapping, on the real plan paths.
#[test]
fn each_project_level_role_names_its_verified_vendor_source() {
    let registry = project_registry();
    let layout = ConfigLayout::new(Path::new(PROJECT), vec![PathBuf::from(MODULE)]);

    // The project-side decision is the exact path, and nothing else: a
    // module-level `hvigor/hvigor-config.json5` is not this role.
    assert_eq!(
        layout.role_of(Path::new(HVIGOR_CONFIG)),
        ConfigRole::ProjectHvigorConfig
    );
    assert_eq!(
        layout.role_of(Path::new(CODE_LINTER)),
        ConfigRole::ProjectCodeLinter
    );
    assert_eq!(
        layout.role_of(Path::new("/c/project/entry/hvigor/hvigor-config.json5")),
        ConfigRole::Unknown
    );

    for (role, path) in [
        (
            ConfigRole::ProjectHvigorConfig,
            "tools/hvigor/hvigor/res/hvigor-config-schema.json".to_string(),
        ),
        (
            ConfigRole::ProjectCodeLinter,
            // The archive name carries the version the loader spells from the
            // plan's stem, and the member follows it after the `!/` separator.
            format!(
                "plugins/openharmony/lib/ohos-resource-{VERSION}.jar!/\
                 com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json"
            ),
        ),
    ] {
        // The plan's target is the real one (a file for the hvigor config, a
        // JAR member for the code-linter config), so a moved source fails the
        // loader instead of being answered from other bytes.
        let entry = adapter_plan()
            .into_iter()
            .find(|entry| entry.role == role)
            .expect("planned");
        assert!(
            matches!(
                entry.target,
                SchemaTarget::File { .. } | SchemaTarget::JarMember { .. }
            ),
            "{role:?} must name a real source: {:?}",
            entry.target
        );
        assert_ne!(
            entry.expected_sha256, [0; 32],
            "{role:?} must carry its verified digest"
        );

        let identity = registry
            .identity(role)
            .unwrap_or_else(|| panic!("{role:?} must load"));
        assert_eq!(identity.version, VERSION);
        assert_eq!(identity.adapter, "deveco-res/5");
        assert!(
            identity.origin.ends_with(path.as_str()),
            "{}",
            identity.origin
        );
        assert!(
            identity.license.contains("not redistributed"),
            "{role:?}: {}",
            identity.license
        );
    }

    assert_eq!(
        registry
            .identity(ConfigRole::ProjectHvigorConfig)
            .expect("loaded")
            .product,
        SchemaProduct::Hvigor
    );
    assert_eq!(
        registry
            .identity(ConfigRole::ProjectHvigorConfig)
            .expect("loaded")
            .dialect,
        SchemaDialect::Unspecified,
        "the vendor file declares no $schema, like the other hvigor schemas"
    );
    assert_eq!(
        registry
            .identity(ConfigRole::ProjectCodeLinter)
            .expect("loaded")
            .product,
        SchemaProduct::HarmonyStage
    );
    assert_eq!(
        registry
            .identity(ConfigRole::ProjectCodeLinter)
            .expect("loaded")
            .dialect,
        SchemaDialect::Draft07
    );

    // The bytes served here are the repository's derived subsets, not the
    // vendor's: no-redistribution expressed as an assertion, so an edit can
    // never quietly turn a fixture into a copy of the toolchain file.
    for (role, vendor) in [
        (
            ConfigRole::ProjectHvigorConfig,
            "e3ec1f04678c5f67d914105634c2e01f89e73e0015e14c5144fd4f075582a018",
        ),
        (
            ConfigRole::ProjectCodeLinter,
            "ab2a8b8fcda211fa9c5c00441e3574aa55c06b811ebe2b2b231485fa5da399f0",
        ),
    ] {
        assert_ne!(
            registry.identity(role).expect("loaded").sha256_hex(),
            vendor,
            "{role:?}: the fixture must stay a derived subset"
        );
    }
}

/// A schema that is missing, or whose bytes moved, is an explicit
/// `Unavailable`: the role degrades to no schema, the *other* project-level
/// role is unaffected, and no query borrows the wrong document's schema.
#[test]
fn a_missing_or_damaged_project_schema_degrades_that_role_only() {
    for (absent, expected_fragment) in [
        (ConfigRole::ProjectHvigorConfig, "not present"),
        (ConfigRole::ProjectCodeLinter, "does not match the verified"),
    ] {
        let root = root();
        let mut reader = MemSchemaReader::new();
        let mut plan: Vec<RolePlan> = adapter_plan()
            .into_iter()
            .filter(|entry| {
                matches!(
                    entry.role,
                    ConfigRole::ProjectHvigorConfig | ConfigRole::ProjectCodeLinter
                )
            })
            .collect();
        for entry in &mut plan {
            let bytes = role_bytes(entry.role);
            entry.expected_sha256 = Sha256::digest(&bytes).into();
            if entry.role == absent {
                // "not present" leaves the source out entirely (no file, no
                // archive); otherwise the source is present but holds other
                // bytes, which the digest check must catch.
                if expected_fragment == "not present" {
                    continue;
                }
                place(
                    &mut reader,
                    root,
                    &entry.target,
                    br#"{"moved":"bytes"}"#.to_vec(),
                );
                continue;
            }
            place(&mut reader, root, &entry.target, bytes);
        }
        let load = load_registry_with_plan(root, &plan, VERSION, &reader, &ConfigLimits::default());

        // The degradation is named, in the registry and in the load warnings.
        let degraded = load.registry.state(absent);
        assert_eq!(degraded.name(), "unavailable", "{degraded:?}");
        assert!(
            degraded
                .reason()
                .is_some_and(|reason| reason.contains(expected_fragment)),
            "{degraded:?}"
        );
        assert!(
            load.registry
                .completeness()
                .reasons()
                .iter()
                .any(|reason| reason.starts_with(&format!("{}:", absent.name()))),
            "{:?}",
            load.registry.completeness()
        );
        assert!(load.registry.compiled(absent).is_none());

        // The other role still answers, so the failure is local.
        let survivor = match absent {
            ConfigRole::ProjectHvigorConfig => ConfigRole::ProjectCodeLinter,
            _ => ConfigRole::ProjectHvigorConfig,
        };
        assert!(
            load.registry.compiled(survivor).is_some(),
            "{survivor:?} must be unaffected: {:?}",
            load.warnings
        );

        // And the degraded role answers nothing rather than borrowing it.
        let document = ConfigDocument::parse("{ }", ConfigDialect::Json5);
        let analysis = load
            .registry
            .analyze(&document, absent, TextPosition::new(2));
        assert!(analysis.completions.items.is_empty());
        assert_eq!(
            analysis.completions.completeness,
            CompletionCompleteness::Unavailable
        );
        assert!(analysis.hover.is_none());
        assert!(
            analysis.degraded.iter().any(
                |degraded| matches!(degraded, Degraded::NoSchema { role, .. } if *role == absent)
            ),
            "{:?}",
            analysis.degraded
        );
        assert!(load.registry.validate(&document, absent).is_empty());
    }
}

/// The hvigor configuration document: candidates, key/value hover, and every
/// constraint class the vendor schema declares — plus the two it does not.
#[test]
fn the_hvigor_config_role_answers_candidates_hover_and_its_constraints() {
    let registry = project_registry();
    let role = ConfigRole::ProjectHvigorConfig;

    // 1. Property candidates at the root of a half-written document, replaced
    //    exactly where the caret is.
    let draft = "{ }";
    let document = ConfigDocument::parse(draft, ConfigDialect::Json5);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    assert_eq!(
        offered(&analysis.completions.items),
        [
            "dependencies",
            "execution",
            "logging",
            "modelVersion",
            "parameterFile",
            "properties"
        ]
    );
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

    // 2. Candidates inside the `execution` object are exactly the six options
    //    the vendor's `propertyNames` whitelist names, and a written option is
    //    not re-offered.
    let draft = r#"{"modelVersion":"5.0.0","dependencies":{},"execution":{"parallel":true, }}"#;
    let document = ConfigDocument::parse(draft, ConfigDialect::Json5);
    let caret = TextPosition::new(draft.rfind('}').expect("the close") as u32 - 2);
    let analysis = registry.analyze(&document, role, caret);
    assert_eq!(
        offered(&analysis.completions.items),
        [
            "analyze",
            "daemon",
            "incremental",
            "optimizationStrategy",
            "typeCheck"
        ]
    );

    // 3. Hover on a key names its type and description but not the schema
    //    provenance: the answer is still attributable to the vendor schema, and
    //    the identity that carries the attribution keeps it for `resultId`.
    let text = r#"{"modelVersion":"5.0.0","dependencies":{}}"#;
    let document = ConfigDocument::parse(text, ConfigDialect::Json5);
    let offset = TextPosition::new(text.find("modelVersion").expect("the key") as u32 + 1);
    let hover = registry
        .analyze(&document, role, offset)
        .hover
        .expect("hover on `modelVersion`");
    assert!(hover.markdown.contains("string"), "{}", hover.markdown);
    assert!(
        hover
            .markdown
            .contains("Identifies the development version."),
        "{}",
        hover.markdown
    );
    assert!(
        !hover.markdown.contains("_Schema:"),
        "hover must not append the provenance trailer: {}",
        hover.markdown
    );
    let identity = registry.identity(role).expect("the hvigor identity");
    assert!(
        identity
            .provenance()
            .contains("tools/hvigor/hvigor/res/hvigor-config-schema.json"),
        "the identity keeps the exact file: {}",
        identity.provenance()
    );
    assert!(
        identity.provenance().contains(&format!("build {VERSION}")),
        "the identity keeps the build: {}",
        identity.provenance()
    );
    assert_eq!(&text[hover.range], "\"modelVersion\"");

    // 4. The correct document validates cleanly, in the JSON5 spelling the
    //    project actually uses (comments and all).
    assert!(
        validate(&registry, HVIGOR_CONFIG_TEXT, role).is_empty(),
        "{:?}",
        validate(&registry, HVIGOR_CONFIG_TEXT, role)
    );
    for good in [
        r#"{"modelVersion":"5.0.0","dependencies":{}}"#,
        r#"{"modelVersion":"5.0.0","dependencies":{},"execution":{"parallel":true}}"#,
        r#"{"modelVersion":"5.0.0","dependencies":{},"execution":{"analyze":"verbose"}}"#,
        r#"{"modelVersion":"5.0.0","dependencies":{},"parameterFile":"./hvigor.properties"}"#,
        r#"{"modelVersion":"5.0.0","dependencies":{},"logging":{"level":"debug"}}"#,
    ] {
        assert!(validate(&registry, good, role).is_empty(), "{good}");
    }

    // 5. Every constraint class the vendor schema declares, with the exact
    //    bytes the diagnostic must cover.
    let cases: &[(&str, &str, &str)] = &[
        // required, reported on the object that is missing the member
        ("{}", "schema-required", "{"),
        (r#"{"dependencies":{}}"#, "schema-required", "{"),
        // type, on the offending value
        (
            r#"{"modelVersion":5,"dependencies":{}}"#,
            "schema-type",
            "5",
        ),
        (
            r#"{"modelVersion":"5.0.0","dependencies":{"@ohos/hvigor-ohos-plugin":7}}"#,
            "schema-type",
            "7",
        ),
        // the build system's own reproduction: `execution.parallel` is a
        // boolean, so a string is reported rather than accepted
        (
            r#"{"modelVersion":"5.0.0","dependencies":{},"execution":{"parallel":"invalid"}}"#,
            "schema-type",
            "\"invalid\"",
        ),
        // enum, on the key the root whitelist forbids
        (
            r#"{"modelVersion":"5.0.0","dependencies":{},"unknown":true}"#,
            "schema-enum",
            "\"unknown\"",
        ),
        // enum, on the key the execution whitelist forbids
        (
            r#"{"modelVersion":"5.0.0","dependencies":{},"execution":{"daemon":true,"bogus":1}}"#,
            "schema-enum",
            "\"bogus\"",
        ),
        // a mixed-type enum: `true` satisfies `["string","boolean"]`, so it is
        // the enumeration — not the type — that rejects it
        (
            r#"{"modelVersion":"5.0.0","dependencies":{},"execution":{"analyze":true}}"#,
            "schema-enum",
            "true",
        ),
        // pattern, on the value that is not a relative or absolute path
        (
            r#"{"modelVersion":"5.0.0","dependencies":{},"parameterFile":"hvigor.properties"}"#,
            "schema-pattern",
            "\"hvigor.properties\"",
        ),
    ];
    for (text, expected, slice) in cases {
        let document = ConfigDocument::parse(text, ConfigDialect::Json5);
        assert!(document.is_structurally_complete(), "{text}");
        let diagnostics = registry.validate(&document, role);
        assert!(
            diagnostic_codes(&diagnostics).contains(expected),
            "{text}: {diagnostics:?}"
        );
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == *expected)
            .expect("the expected code");
        assert_eq!(&text[diagnostic.range], *slice, "{text}");
    }

    // 6. The `logging` section's whitelist is misspelled `propertyName`
    //    (singular) in the vendor schema, which the JSON Schema spec does not
    //    define: an undeclared key there is *not* reported, and the loader
    //    records the misspelling instead of inventing the check. A caller that
    //    asks for an analysis sees that degradation.
    let text = r#"{"modelVersion":"5.0.0","dependencies":{},"logging":{"bogus":true}}"#;
    assert!(
        validate(&registry, text, role).is_empty(),
        "an unenforceable key whitelist must not become a false positive: {text}"
    );
    let document = ConfigDocument::parse(text, ConfigDialect::Json5);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    assert!(
        analysis
            .degraded
            .iter()
            .any(|degraded| matches!(degraded, Degraded::Schema { reason } if reason.contains("propertyName"))),
        "the misspelled keyword must be recorded: {:?}",
        analysis.degraded
    );
    // The correctly spelled `execution` whitelist *is* enforced, so the two
    // sections cannot be confused with each other.
    assert!(
        validate(
            &registry,
            r#"{"modelVersion":"5.0.0","dependencies":{},"execution":{"bogus":true}}"#,
            role
        )
        .contains(&"schema-enum"),
        "the plural spelling is the schema's own keyword and must be enforced"
    );
}

/// The code-linter document: candidates, hover, and the rule-value shapes the
/// linter accepts — severity integer, severity string, the
/// `[severity, options]` tuple — plus the `overrides` combinations and the
/// key whitelists.
#[test]
fn the_code_linter_role_answers_candidates_hover_and_its_constraints() {
    let registry = project_registry();
    let role = ConfigRole::ProjectCodeLinter;

    // 1. Root candidates are the seven keys, and a half-written document is
    //    answered completely.
    let draft = "{ }";
    let document = ConfigDocument::parse(draft, ConfigDialect::Json5);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    assert_eq!(
        offered(&analysis.completions.items),
        [
            "extRuleSet",
            "files",
            "ignore",
            "overrides",
            "plugins",
            "ruleSet",
            "rules"
        ]
    );
    assert_eq!(
        analysis.completions.completeness,
        CompletionCompleteness::Complete
    );

    // 2. The rule names the schema declares are offered inside a half-written
    //    `rules` object, which is the completion a code-linter author wants.
    let draft = r#"{"rules":{ }}"#;
    let document = ConfigDocument::parse(draft, ConfigDialect::Json5);
    let caret = TextPosition::new(draft.rfind('}').expect("the close") as u32 - 2);
    let analysis = registry.analyze(&document, role, caret);
    assert_eq!(
        offered(&analysis.completions.items),
        [
            "@cross-device-app-dev/color-value",
            "@hw-stylistic/quotes",
            "@performance/no-high-loaded-frame-rate-range",
            "@security/no-unsafe-aes",
            "@typescript-eslint/no-explicit-any",
            "eqeqeq"
        ]
    );

    // 3. Hover on a key names its type and description, without a provenance
    //    trailer; the identity still names the member it was read from.
    let text = r#"{"overrides":[]}"#;
    let document = ConfigDocument::parse(text, ConfigDialect::Json5);
    let offset = TextPosition::new(text.find("overrides").expect("the key") as u32 + 1);
    let hover = registry
        .analyze(&document, role, offset)
        .hover
        .expect("hover on `overrides`");
    assert!(hover.markdown.contains("array"), "{}", hover.markdown);
    assert!(
        hover.markdown.contains("specific glob patterns"),
        "{}",
        hover.markdown
    );
    assert!(
        !hover.markdown.contains("_Schema:"),
        "hover must not append the provenance trailer: {}",
        hover.markdown
    );
    let identity = registry.identity(role).expect("the code-linter identity");
    assert!(
        identity.provenance().contains("harmony-stage · toolchain"),
        "{}",
        identity.provenance()
    );
    assert!(
        identity.provenance().contains("code_linter_schema.json"),
        "the identity names the member it was read from: {}",
        identity.provenance()
    );
    assert_eq!(&text[hover.range], "\"overrides\"");

    // 4. The correct document validates cleanly: the three key families, both
    //    severity spellings, the tuple form and one override.
    assert!(
        validate(&registry, CODE_LINTER_TEXT, role).is_empty(),
        "{:?}",
        validate(&registry, CODE_LINTER_TEXT, role)
    );
    // The schema declares no `required` and no `additionalProperties`, so an
    // empty document and any subset of its keys are valid.
    assert!(validate(&registry, "{}", role).is_empty());
    assert!(
        validate(
            &registry,
            r#"{"files":["**/*.ets"],"ignore":["**/node_modules/**"]}"#,
            role
        )
        .is_empty()
    );

    // 5. Every rule-value shape the linter accepts, and the ones it does not.
    //    A rule value is a `oneOf`, so a violation is reported as "matches 0 of
    //    the alternatives" on the value.
    for good in [
        r#"{"rules":{"eqeqeq":"error"}}"#,
        r#"{"rules":{"eqeqeq":"off"}}"#,
        r#"{"rules":{"eqeqeq":0}}"#,
        r#"{"rules":{"eqeqeq":3}}"#,
        r#"{"rules":{"eqeqeq":["error",{"allowNull":false}]}}"#,
        r#"{"rules":{"eqeqeq":["error"]}}"#,
        r#"{"rules":{"eqeqeq":["error","options-as-string"]}}"#,
    ] {
        assert!(validate(&registry, good, role).is_empty(), "{good}");
    }
    let severity_cases: &[(&str, &str, &str)] = &[
        // 4 is outside the integer severity range, and the string spelling is
        // a different branch of the `oneOf`: neither matches.
        (r#"{"rules":{"eqeqeq":4}}"#, "schema-one-of", "4"),
        (r#"{"rules":{"eqeqeq":"bad"}}"#, "schema-one-of", "\"bad\""),
        // the tuple form needs at least one item
        (r#"{"rules":{"eqeqeq":[]}}"#, "schema-one-of", "[]"),
        // a severity that is neither an integer nor a string
        (r#"{"rules":{"eqeqeq":true}}"#, "schema-one-of", "true"),
    ];
    for (text, expected, slice) in severity_cases {
        let document = ConfigDocument::parse(text, ConfigDialect::Json5);
        assert!(document.is_structurally_complete(), "{text}");
        let diagnostics = registry.validate(&document, role);
        assert!(
            diagnostic_codes(&diagnostics).contains(expected),
            "{text}: {diagnostics:?}"
        );
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == *expected)
            .expect("the expected code");
        assert_eq!(&text[diagnostic.range], *slice, "{text}");
    }

    // 6. The `overrides` combinations: the required `files` member, the
    //    non-empty glob list, the entry's own key whitelist, and the nested
    //    `rules` map that reuses the top-level rule schema.
    assert!(
        validate(
            &registry,
            r#"{"overrides":[{"files":["**/*.ets"],"excluded":["**/*.d.ets"],"rules":{"eqeqeq":"warn"}}]}"#,
            role
        )
        .is_empty()
    );
    let override_cases: &[(&str, &str, &str)] = &[
        // `files` is required by the vendor schema
        (r#"{"overrides":[{"rules":{}}]}"#, "schema-required", "{"),
        // `contains` demands at least one glob
        (r#"{"overrides":[{"files":[]}]}"#, "schema-contains", "[]"),
        // the entry's key whitelist
        (
            r#"{"overrides":[{"files":["**/*.ets"],"bogus":1}]}"#,
            "schema-enum",
            "\"bogus\"",
        ),
        // an override entry is an object
        (
            r#"{"overrides":[{"files":["**/*.ets"]},"nope"]}"#,
            "schema-type",
            "\"nope\"",
        ),
    ];
    for (text, expected, slice) in override_cases {
        let document = ConfigDocument::parse(text, ConfigDialect::Json5);
        assert!(document.is_structurally_complete(), "{text}");
        let diagnostics = registry.validate(&document, role);
        assert!(
            diagnostic_codes(&diagnostics).contains(expected),
            "{text}: {diagnostics:?}"
        );
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == *expected)
            .expect("the expected code");
        assert_eq!(&text[diagnostic.range], *slice, "{text}");
    }

    // 7. The remaining key whitelists and bounds.
    for (text, expected, slice) in [
        // the root whitelist
        (r#"{"unknown":true}"#, "schema-enum", "\"unknown\""),
        // the rule-set whitelist, at the offending item
        (
            r#"{"ruleSet":["plugin:@typescript-eslint/typo"]}"#,
            "schema-enum",
            "\"plugin:@typescript-eslint/typo\"",
        ),
        // the extRuleSet entry whitelist
        (
            r#"{"extRuleSet":[{"ruleSetName":"@scope/rules","bogus":1}]}"#,
            "schema-enum",
            "\"bogus\"",
        ),
        // the extRuleSet name's minimum length
        (
            r#"{"extRuleSet":[{"ruleSetName":""}]}"#,
            "schema-min-length",
            "\"\"",
        ),
        // the rule-set list is an array of strings
        (
            r#"{"ruleSet":"plugin:@typescript-eslint/recommended"}"#,
            "schema-type",
            "\"plugin:@typescript-eslint/recommended\"",
        ),
    ] {
        let document = ConfigDocument::parse(text, ConfigDialect::Json5);
        assert!(document.is_structurally_complete(), "{text}");
        let diagnostics = registry.validate(&document, role);
        assert!(
            diagnostic_codes(&diagnostics).contains(&expected),
            "{text}: {diagnostics:?}"
        );
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == expected)
            .expect("the expected code");
        assert_eq!(&text[diagnostic.range], slice, "{text}");
    }

    // 8. The `ruleSetName` pattern uses look-ahead, which the `regex` crate
    //    cannot compile: the rule is unenforceable, so a name it would forbid
    //    is *not* reported and the degradation is visible to a caller that
    //    asks for an analysis.
    let text = r#"{"extRuleSet":[{"ruleSetName":"1bad"}]}"#;
    assert!(
        validate(&registry, text, role).is_empty(),
        "an unenforceable pattern must not produce a match diagnostic: {text}"
    );
    let document = ConfigDocument::parse(text, ConfigDialect::Json5);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    assert!(
        analysis
            .degraded
            .iter()
            .any(|degraded| matches!(degraded, Degraded::Schema { reason } if reason.contains("did not compile"))),
        "the look-ahead pattern must be recorded as a degradation: {:?}",
        analysis.degraded
    );
}

/// A host over the fixture project whose two project-level documents are
/// published by the loader and whose schemas are the hermetic fixtures.
fn project_host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let project: Arc<ProjectModel> = single_module_project(
        Path::new(PROJECT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions::default(),
        "config-project-schema",
    );
    let (plan, reader) = project_plan_and_reader();
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(DEVECO)))
        .with_schema_reader(Arc::new(reader))
        .with_schema_plan(plan);
    host.preload_project();
    host
}

/// The fixture's project files: the two configuration documents plus the one
/// source file the project model names.
fn project_io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(ETS_ROOT)
        .add_file(PAGE, "const title = $r('app.string.app_name');\n")
        .add_file(HVIGOR_CONFIG, HVIGOR_CONFIG_TEXT)
        .add_file(CODE_LINTER, CODE_LINTER_TEXT);
    Arc::new(io)
}

fn at(line: u32, character: u32) -> Position {
    Position { line, character }
}

fn code_of(item: &lsp_types::Diagnostic) -> Option<&str> {
    match item.code.as_ref()? {
        lsp_types::NumberOrString::String(code) => Some(code.as_str()),
        lsp_types::NumberOrString::Number(_) => None,
    }
}

/// Candidates and diagnostics follow the document through an edit, a close, a
/// watched change and a deletion: no answer from a previous state survives,
/// and no query performs IO.
#[test]
fn project_candidates_and_diagnostics_do_not_outlive_the_document_state() {
    let io = project_io();
    let mut host = project_host(io.clone());
    let uri = path_to_uri(Path::new(HVIGOR_CONFIG));

    // 1. A half-written overlay: the schema answers with its candidates and
    //    reports the two missing required members.
    host.open_document(Document::from_lsp(&uri, "json5", 1, "{ }\n"));
    let draft = config::config_pull_diagnostics(&host.snapshot(), &uri).expect("diagnostics");
    assert!(
        draft
            .items
            .iter()
            .filter(|item| code_of(item) == Some("schema-required"))
            .count()
            >= 2,
        "the draft must report the missing `modelVersion` and `dependencies`: {:?}",
        draft.items
    );
    let completion = config::config_completion(&host.snapshot(), &uri, at(0, 2))
        .expect("the hvigor config answers");
    let mut offered: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    offered.sort_unstable();
    assert!(offered.contains(&"modelVersion"), "{offered:?}");

    // 2. The edit that supplies both members: the diagnostics are gone, the
    //    result id moved, and the edit itself reads nothing.
    io.clear_log();
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: HVIGOR_CONFIG_TEXT.to_string(),
        }],
    )
    .expect("the change applies");
    let edited = config::config_pull_diagnostics(&host.snapshot(), &uri).expect("diagnostics");
    assert!(
        edited.items.is_empty(),
        "the corrected document must not keep the old diagnostics: {:?}",
        edited.items
    );
    assert_ne!(draft.result_id, edited.result_id);
    assert_eq!(io.read_count(), 0, "an edit reads nothing");
    assert_eq!(host.snapshot().provider_reads(), 0, "nor any query");

    // 3. Hover on the key the schema describes, projected to an LSP range.
    let text = HVIGOR_CONFIG_TEXT;
    let line = text[..text.find("modelVersion").expect("the key")]
        .matches('\n')
        .count() as u32;
    let column = (text.find("modelVersion").expect("the key")
        - text[..text.find("modelVersion").expect("the key")]
            .rfind('\n')
            .map_or(0, |newline| newline + 1)) as u32
        + 1;
    let hover = config::config_hover(&host.snapshot(), &uri, at(line, column)).expect("hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("the hvigor hover must be markdown");
    };
    assert!(
        !markup.value.contains("_Schema:"),
        "hover must not append the provenance trailer: {}",
        markup.value
    );
    assert!(
        markup.value.contains("Identifies the development version."),
        "{}",
        markup.value
    );
    // The identity the removed line used to render still answers `resultId`.
    let hovered = host.snapshot();
    let identity = hovered
        .config()
        .registry
        .identity(ConfigRole::ProjectHvigorConfig)
        .expect("the hvigor identity");
    assert!(
        identity.provenance().contains("hvigor · toolchain"),
        "{}",
        identity.provenance()
    );
    assert_eq!(
        hover.range,
        Some(lsp_types::Range::new(at(line, 2), at(line, 16)))
    );

    // 4. Closing falls back to the published disk text, which is also correct:
    //    the overlay's document does not linger.
    host.close(&uri);
    let closed = config::config_pull_diagnostics(&host.snapshot(), &uri).expect("diagnostics");
    assert!(
        closed.items.is_empty(),
        "the cached draft must not survive the close: {:?}",
        closed.items
    );
    // The hover is recomputed after the close rather than replayed from the
    // overlay: it still carries no trailer and no stale answer.
    let closed_hover =
        config::config_hover(&host.snapshot(), &uri, at(line, column)).expect("hover after close");
    let lsp_types::HoverContents::Markup(closed_markup) = closed_hover.contents else {
        panic!("the closed hvigor hover must be markdown");
    };
    assert!(
        !closed_markup.value.contains("_Schema:"),
        "{}",
        closed_markup.value
    );
    assert_eq!(
        host.snapshot()
            .config()
            .layout
            .role_of(&uri_to_path(&uri).expect("a path")),
        ConfigRole::ProjectHvigorConfig
    );

    // 5. A watched change republishes the text: the report is the one the new
    //    bytes earn, and it states a *different* violation (`modelVersion` is
    //    no longer a string), so a lingering report cannot be confused with it.
    io.set_text(
        HVIGOR_CONFIG,
        "{\n  \"modelVersion\": 5,\n  \"dependencies\": {}\n}\n",
    );
    host.apply_watched_changes(&[WatchedChange::new(
        HVIGOR_CONFIG,
        WatchedChangeKind::Changed,
    )]);
    let reloaded = config::config_pull_diagnostics(&host.snapshot(), &uri).expect("diagnostics");
    let codes: Vec<&str> = reloaded.items.iter().filter_map(code_of).collect();
    assert!(
        codes.contains(&"schema-type"),
        "the reloaded text must be the one answered: {codes:?}"
    );
    assert_ne!(closed.result_id, reloaded.result_id);

    // 6. Deleting the file withdraws it: no candidates, no diagnostics, no
    //    stale report.
    assert!(io.remove(HVIGOR_CONFIG), "the fixture held the file");
    host.apply_watched_changes(&[WatchedChange::new(
        HVIGOR_CONFIG,
        WatchedChangeKind::Deleted,
    )]);
    assert!(
        config::config_pull_diagnostics(&host.snapshot(), &uri).is_none(),
        "a deleted configuration file must answer nothing"
    );
    assert!(
        config::config_completion(&host.snapshot(), &uri, at(0, 2)).is_none(),
        "a deleted configuration file must offer no candidates"
    );

    // 7. The other project-level document is a *different* role whose schema
    //    lives in the archive member, so neither the deleted hvigor file nor
    //    its schema may touch it. A path no load published and no client has
    //    opened answers nothing — the honest fail-closed case — and once a
    //    client opens it, it answers from its own role's schema.
    let unpublished = path_to_uri(Path::new("/no-such-project/unknown-config.json5"));
    assert!(
        config::config_pull_diagnostics(&host.snapshot(), &unpublished).is_none(),
        "a path no load published and no client opened must answer nothing"
    );
    // The project-level code-linter document is now published by the load
    // itself (the checker's descriptor pass reads the same text), so it answers
    // from its own role's schema without a client overlay.
    let linter = path_to_uri(Path::new(CODE_LINTER));
    host.open_document(Document::from_lsp(&linter, "json5", 1, CODE_LINTER_TEXT));
    let report = config::config_pull_diagnostics(&host.snapshot(), &linter).expect("diagnostics");
    assert!(
        report.items.is_empty(),
        "the code-linter document is correct: {:?}",
        report.items
    );
    let completion = config::config_completion(&host.snapshot(), &linter, at(0, 2))
        .expect("the code-linter document answers");
    let offered: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(
        offered.contains(&"files"),
        "the archive-member schema answers its own candidates: {offered:?}"
    );
}

/// A schema that is no longer loaded leaves no stale answer: the document keeps
/// its syntax diagnostics and its role, but no hover, no candidates and no
/// schema diagnostic survives the withdrawal.
#[test]
fn a_withdrawn_schema_leaves_no_stale_hover_candidate_or_diagnostic() {
    let loaded_io = project_io();
    let mut loaded = project_host(loaded_io.clone());
    loaded.open_document(Document::from_lsp(
        path_to_uri(Path::new(HVIGOR_CONFIG)),
        "json5",
        1,
        "{ }\n",
    ));
    let uri = path_to_uri(Path::new(HVIGOR_CONFIG));
    let position = at(0, 4);
    assert!(
        config::config_hover(&loaded.snapshot(), &uri, position).is_none(),
        "a half-written document has no key to hover — the check below is the answer, not this"
    );
    let before = config::config_pull_diagnostics(&loaded.snapshot(), &uri).expect("diagnostics");
    assert!(
        before
            .items
            .iter()
            .any(|item| code_of(item) == Some("schema-required")),
        "the loaded schema reports the missing members: {:?}",
        before.items
    );

    // The same host with a reader that holds **no** schema bytes: the loader
    // reports the role as unavailable instead of answering from nothing.
    let io = project_io();
    let project: Arc<ProjectModel> = single_module_project(
        Path::new(PROJECT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions::default(),
        "config-project-schema-withdrawn",
    );
    let mut withdrawn = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(DEVECO)))
        .with_schema_reader(Arc::new(MemSchemaReader::new()))
        .with_schema_plan(adapter_plan());
    withdrawn.preload_project();
    withdrawn.open_document(Document::from_lsp(&uri, "json5", 1, "{ }\n"));
    let snapshot = withdrawn.snapshot();
    let state = snapshot
        .config()
        .registry
        .state(ConfigRole::ProjectHvigorConfig);
    assert_eq!(state.name(), "unavailable", "{state:?}");

    let after = config::config_pull_diagnostics(&snapshot, &uri).expect("diagnostics");
    assert!(
        after
            .items
            .iter()
            .all(|item| code_of(item) != Some("schema-required")),
        "a withdrawn schema must leave no schema diagnostic: {:?}",
        after.items
    );
    assert_ne!(
        before.result_id, after.result_id,
        "the answer's identity moved with the schema"
    );

    // Candidates: the honest empty answer, marked incomplete.
    let completion = config::config_completion(&snapshot, &uri, position).expect("completion");
    assert!(completion.items.is_empty());
    assert!(
        completion.is_incomplete,
        "no schema means the empty answer is honest incompleteness, not 'nothing exists'"
    );

    // Hover on a key the withdrawn schema used to describe: the old body — and
    // the old provenance trailer or enum values with it — is not replayed. A
    // role with no schema answers no hover, not an empty one.
    withdrawn.open_document(Document::from_lsp(
        &uri,
        "json5",
        2,
        "{\"modelVersion\":\"5.0.0\",\"dependencies\":{}}\n",
    ));
    let snapshot = withdrawn.snapshot();
    assert!(
        config::config_hover(&snapshot, &uri, at(0, 4)).is_none(),
        "a withdrawn schema must not leave a stale hover behind"
    );
}
