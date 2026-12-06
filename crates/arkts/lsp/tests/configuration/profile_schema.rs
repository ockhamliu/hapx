//! The two verified `profile/` purposes, end to end.
//!
//! `resources/base/profile/` holds documents of unrelated purposes, and a
//! profile file's **purpose** is what selects a schema. This file owns that
//! mapping and everything that depends on it:
//!
//! 1. **Purpose to vendor file** — the layout assigns
//!    [`ConfigRole::ProfileMainPages`]/[`ConfigRole::ProfileBackupConfig`] from
//!    the exact file name, and the adapter's real plan entries for those roles
//!    name the vendor `modulecheck` files. The bytes here are shape-faithful
//!    hermetic subsets, so the *paths and roles* are the real ones while the
//!    assertions do not move with the reader's DevEco build; the real bytes are
//!    checked by the `#[ignore]`d `oracle_config_schema` test.
//! 2. **What the schemas answer** — property candidates, a value candidate, key
//!    hover, and the required/type/collection/numeric diagnostics. The pages
//!    schema's key whitelist is `propertyNames.enum`, whose membership half is
//!    the evaluator's property-name membership check; the assertions here do not
//!    depend on that check's outcome, because an unknown key still breaks the
//!    schema's required `src`.
//! 3. **What they must not answer** — an unverified profile payload stays
//!    schema-less and keeps syntax plus resource references, and the backup
//!    schema must not invent a constraint it does not declare: its real
//!    document's `allowToBackupRestore` is not one of its `properties`, and its
//!    `pattern` uses look-ahead, which the `regex` crate cannot compile but the
//!    bounded ECMAScript engine in `schema/ecma_regex.rs` honours, so it is
//!    enforced rather than degraded.
//! 4. **No residue** — candidates and diagnostics follow the document through an
//!    edit, a close, a watched change and a deletion.
//!
//! The fixture project and the hermetic schema bytes come from the shared
//! `support/configuration.rs` harness, so this file drives exactly the load path the
//! server drives.

#[path = "../support/configuration.rs"]
mod support;

use std::path::{Path, PathBuf};

use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};
use arkts_lsp::config_lang::syntax::ConfigDocument;
use arkts_lsp::config_lang::{
    CompletionCompleteness, ConfigCompletion, ConfigDiagnostic, ConfigDialect, ConfigLayout,
    ConfigLimits, ConfigRole, Degraded, MemSchemaReader, RolePlan, RoleSchemaState, SchemaDialect,
    SchemaProduct, SchemaRegistry, SchemaTarget, adapter_plan, load_registry_with_plan,
};
use arkts_lsp::features::config;
use arkts_lsp::text::{Document, TextPosition, path_to_uri, uri_to_path};
use lsp_types::Position;
use sha2::{Digest, Sha256};

fn at(line: u32, character: u32) -> Position {
    Position { line, character }
}

/// How the hermetic reader behind the real plan is populated.
#[derive(Clone, Copy)]
enum ProfileBytes {
    /// Every profile file present, with bytes matching the plan's digest.
    Intact,
    /// The backup purpose's file is absent: a missing schema.
    MissingBackup,
    /// The backup purpose's file is present with different bytes: a damaged
    /// schema, which the digest check must catch.
    DamagedBackup,
}

/// The real adapter plan for the three profile roles, plus a reader holding the
/// harness's hermetic bytes under the plan's own paths.
///
/// The digests are recomputed over those bytes so the loader's verification is
/// exercised on real paths without the vendor files; `state` removes or
/// corrupts the backup purpose's file to drive the degradation paths.
///
/// `Unavailable` is the loader's answer for a role the plan omits, so filtering
/// the plan to the profile roles keeps every other role out of the assertions
/// rather than turning it into a false `NoSchema`.
fn profile_plan_and_reader(state: ProfileBytes) -> (Vec<RolePlan>, MemSchemaReader) {
    let root = Path::new("/toolchain");
    let mut reader = MemSchemaReader::new();
    let mut plan: Vec<RolePlan> = adapter_plan()
        .into_iter()
        .filter(|entry| {
            matches!(
                entry.role,
                ConfigRole::ProfileMainPages
                    | ConfigRole::ProfileBackupConfig
                    | ConfigRole::ProfilePayload
            )
        })
        .collect();
    assert_eq!(
        plan.len(),
        3,
        "the adapter must plan all three profile roles"
    );
    for entry in &mut plan {
        let SchemaTarget::File { path } = &entry.target else {
            continue;
        };
        let bytes = hermetic_profile_bytes(entry.role);
        entry.expected_sha256 = Sha256::digest(&bytes).into();
        match (state, entry.role) {
            (ProfileBytes::MissingBackup, ConfigRole::ProfileBackupConfig) => continue,
            (ProfileBytes::DamagedBackup, ConfigRole::ProfileBackupConfig) => {
                reader.insert(root.join(path), br#"{"different":"bytes"}"#.to_vec());
                continue;
            }
            _ => {}
        }
        reader.insert(root.join(path), bytes);
    }
    (plan, reader)
}

fn profile_registry() -> SchemaRegistry {
    let (plan, reader) = profile_plan_and_reader(ProfileBytes::Intact);
    let load = load_registry_with_plan(
        Path::new("/toolchain"),
        &plan,
        "26.0.0.851",
        &reader,
        &ConfigLimits::default(),
    );
    assert!(load.warnings.is_empty(), "warnings: {:?}", load.warnings);
    load.registry
}

fn hermetic_profile_bytes(role: ConfigRole) -> Vec<u8> {
    match role {
        ConfigRole::ProfileMainPages => support::MAIN_PAGES_SCHEMA.as_bytes().to_vec(),
        ConfigRole::ProfileBackupConfig => support::BACKUP_CONFIG_SCHEMA.as_bytes().to_vec(),
        other => panic!("{other:?} is not a file-backed profile purpose"),
    }
}

fn labels(items: &[ConfigCompletion]) -> Vec<&str> {
    items.iter().map(|item| item.label.as_str()).collect()
}

/// Property candidates in a stable, order-independent form: the projection
/// layer owns `sortText`, so an assertion on the set is the honest one here.
fn offered(items: &[ConfigCompletion]) -> Vec<&str> {
    let mut labels = labels(items);
    labels.sort_unstable();
    labels
}

fn diagnostic_codes(diagnostics: &[ConfigDiagnostic]) -> Vec<&'static str> {
    diagnostics.iter().map(|d| d.code).collect()
}

fn validate(registry: &SchemaRegistry, text: &str, role: ConfigRole) -> Vec<&'static str> {
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    assert!(document.is_structurally_complete(), "{text}");
    diagnostic_codes(&registry.validate(&document, role))
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config")
}

fn fixture_text(relative: &str) -> String {
    let path = fixture_dir().join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// The purpose-to-vendor-file mapping, on the real plan paths.
#[test]
fn each_profile_purpose_names_its_verified_vendor_file() {
    let registry = profile_registry();
    let layout = ConfigLayout::new(fixture_dir(), vec![fixture_dir().join("entry")]);
    let profile = fixture_dir().join("entry/src/main/resources/base/profile");

    for (role, project_file, vendor_path) in [
        (
            ConfigRole::ProfileMainPages,
            "main_pages.json",
            "sdk/default/openharmony/toolchains/modulecheck/pages.json",
        ),
        (
            ConfigRole::ProfileBackupConfig,
            "backup_config.json",
            "sdk/default/hms/toolchains/modulecheck/backup_config.json",
        ),
    ] {
        // The project-side decision is the exact file name, and nothing else.
        assert_eq!(
            layout.role_of(&profile.join(project_file)),
            role,
            "{project_file}"
        );
        // The vendor-side decision is a named, hashed, draft-07 file.
        let identity = registry
            .identity(role)
            .unwrap_or_else(|| panic!("{role:?} must load"));
        assert_eq!(identity.origin, vendor_path);
        assert_eq!(identity.product, SchemaProduct::HarmonyStage);
        assert_eq!(identity.dialect, SchemaDialect::Draft07);
        assert_ne!(identity.sha256_hex(), "0".repeat(64));
    }

    // A name no source names stays schema-less rather than borrowing either
    // verified file: the two live in different SDK components and serve two
    // different documents.
    assert_eq!(
        layout.role_of(&profile.join("router_map.json")),
        ConfigRole::ProfilePayload
    );
    assert!(
        registry.compiled(ConfigRole::ProfilePayload).is_none(),
        "an unverified profile payload must not reach a schema"
    );
}

/// A profile schema that is missing or whose bytes moved is an explicit
/// `Unavailable`: the purpose degrades to no schema, the *other* purpose is
/// unaffected, and no query borrows the wrong document's schema.
#[test]
fn a_missing_or_damaged_profile_schema_degrades_that_purpose_only() {
    for (state, expected_fragment) in [
        (ProfileBytes::MissingBackup, "not present"),
        (ProfileBytes::DamagedBackup, "does not match the verified"),
    ] {
        let (plan, reader) = profile_plan_and_reader(state);
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &plan,
            "26.0.0.851",
            &reader,
            &ConfigLimits::default(),
        );

        // The degradation is named, not silent.
        let degraded = load.registry.state(ConfigRole::ProfileBackupConfig);
        assert_eq!(degraded.name(), "unavailable", "{degraded:?}");
        assert!(
            degraded
                .reason()
                .is_some_and(|reason| reason.contains(expected_fragment)),
            "{degraded:?}"
        );
        assert!(
            load.warnings
                .iter()
                .any(|warning| warning.starts_with("profile-backup-config:")),
            "{:?}",
            load.warnings
        );
        assert!(
            load.registry
                .completeness()
                .reasons()
                .iter()
                .any(|reason| reason.contains("profile-backup-config")),
            "{:?}",
            load.registry.completeness()
        );

        // The other purpose still answers, so the failure is local.
        assert!(
            load.registry
                .compiled(ConfigRole::ProfileMainPages)
                .is_some(),
            "the pages purpose must be unaffected: {:?}",
            load.warnings
        );

        // And the degraded purpose answers nothing rather than borrowing it.
        let document = ConfigDocument::parse("{ }", ConfigDialect::Json);
        let analysis = load.registry.analyze(
            &document,
            ConfigRole::ProfileBackupConfig,
            TextPosition::new(2),
        );
        assert!(analysis.completions.items.is_empty());
        assert_eq!(
            analysis.completions.completeness,
            CompletionCompleteness::Unavailable
        );
        assert!(
            analysis
                .degraded
                .iter()
                .any(|degraded| matches!(degraded, Degraded::NoSchema { role, .. } if *role == ConfigRole::ProfileBackupConfig)),
            "{:?}",
            analysis.degraded
        );
        assert!(
            load.registry
                .validate(&document, ConfigRole::ProfileBackupConfig)
                .is_empty()
        );
    }
}

/// The pages purpose: candidates, hover, and the constraints the vendor schema
/// really declares (a required `src`, a bounded unique array, a key whitelist).
#[test]
fn the_pages_purpose_answers_candidates_hover_and_its_constraints() {
    let registry = profile_registry();
    let role = ConfigRole::ProfileMainPages;

    // 1. Property candidates at the root of a half-written document, replaced
    //    exactly where the caret is.
    let draft = "{ }";
    let document = ConfigDocument::parse(draft, ConfigDialect::Json);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    assert_eq!(offered(&analysis.completions.items), ["src", "window"]);
    assert_eq!(
        analysis.completions.completeness,
        CompletionCompleteness::Complete
    );
    assert!(
        analysis.degraded.is_empty(),
        "the pages schema declares nothing this engine must degrade: {:?}",
        analysis.degraded
    );
    assert!(
        analysis
            .completions
            .items
            .iter()
            .all(|item| item.replace.start() == TextPosition::new(2))
    );

    // 2. A value candidate: `window.autoDesignWidth` is a boolean, and the
    //    evaluator offers the two literals rather than guessing one.
    let nested = "{\"window\": {\"autoDesignWidth\": }}";
    let caret = TextPosition::new(nested.find("}}").expect("the value slot") as u32);
    let document = ConfigDocument::parse(nested, ConfigDialect::Json);
    let analysis = registry.analyze(&document, role, caret);
    assert_eq!(offered(&analysis.completions.items), ["false", "true"]);

    // 3. Hover on a key the schema describes.
    let text = support::MAIN_PAGES_TEXT;
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    let key = TextPosition::new(text.find("\"src\"").expect("the key") as u32 + 1);
    let hover = registry
        .analyze(&document, role, key)
        .hover
        .expect("hover on `src`");
    assert!(hover.markdown.contains("array"), "{}", hover.markdown);
    assert!(hover.markdown.contains("page routes"), "{}", hover.markdown);

    // 4. A correct document — including the `window` object — validates cleanly.
    assert!(validate(&registry, text, role).is_empty());
    assert!(
        validate(
            &registry,
            "{\"src\": [\"pages/Index\"], \"window\": {\"designWidth\": 720, \"autoDesignWidth\": true}}",
            role
        )
        .is_empty()
    );

    // 5. Every constraint class the vendor schema states is reported.
    //
    //    The schema's key whitelist is `propertyNames.enum`, whose *membership*
    //    half is the evaluator's property-name membership check. This file does
    //    not depend on that check's outcome for an unknown key: `src` is still
    //    required, so `{"srcx": []}` is reported either way, and the assertions
    //    below pin the classes the base engine enforces (required, type,
    //    collection bounds, numeric minimum).
    let cases: &[(&str, &str, &str)] = &[
        // text, expected code, the exact bytes the diagnostic must cover
        ("{}", "schema-required", "{"),
        ("{\"srcx\": []}", "schema-required", "{"),
        (
            "{\"src\": \"pages/Index\"}",
            "schema-type",
            "\"pages/Index\"",
        ),
        ("{\"src\": []}", "schema-min-items", "[]"),
        ("{\"src\": [\"a\", \"a\"]}", "schema-unique-items", "\"a\""),
        (
            "{\"src\": [\"a\"], \"window\": {\"designWidth\": -1}}",
            "schema-minimum",
            "-1",
        ),
        (
            "{\"src\": [\"a\"], \"window\": {\"designWidth\": true}}",
            "schema-type",
            "true",
        ),
    ];
    for (text, expected, slice) in cases {
        let document = ConfigDocument::parse(text, ConfigDialect::Json);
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
}

/// The backup purpose: the vendor schema declares one property and no
/// `required`/`additionalProperties`, so its own real-world document must not be
/// reported, a declared type violation must be, and the pattern it cannot
/// enforce must be reported as a degradation rather than silently dropped.
#[test]
fn the_backup_purpose_allows_what_it_does_not_declare_and_enforces_its_lookahead_pattern() {
    let registry = profile_registry();
    let role = ConfigRole::ProfileBackupConfig;

    // 1. The real template document: `allowToBackupRestore` is not in the
    //    vendor schema's `properties`, and with no `propertyNames` and no
    //    `additionalProperties:false` an undeclared key is allowed. Reporting it
    //    would be the false positive this test exists to prevent.
    let real = fixture_text("entry/src/main/resources/base/profile/backup_config.json");
    assert!(
        real.contains("allowToBackupRestore") && !real.contains("includes"),
        "the fixture is the vendor template's own document: {real}"
    );
    assert!(
        validate(&registry, &real, role).is_empty(),
        "the undeclared shortcut key must not be reported"
    );
    // The schema declares no `required`, so the empty document is valid too.
    assert!(validate(&registry, "{}", role).is_empty());

    // 2. The one constraint it does declare, on the property and on the items.
    assert_eq!(
        validate(&registry, r#"{"includes": "files"}"#, role),
        ["schema-type"]
    );
    assert_eq!(
        validate(&registry, r#"{"includes": ["files/a", 7]}"#, role),
        ["schema-type"]
    );
    assert!(validate(&registry, r#"{"includes": ["files/a"]}"#, role).is_empty());

    // 3. The `pattern` uses look-ahead, which the `regex` crate cannot compile
    //    but the bounded ECMAScript engine honours: the forbidden segments are
    //    now reported as `schema-pattern` — the verdict DevEco's own AJV
    //    `RegExp.test` returns — and nothing is recorded as a degradation, so
    //    the rule is enforced instead of silently dropped.
    let forbidden = r#"{"includes": ["files/vendor/x"]}"#;
    assert_eq!(
        validate(&registry, forbidden, role),
        ["schema-pattern"],
        "a look-ahead pattern is enforced by the ECMAScript engine: {forbidden}"
    );
    assert_eq!(
        validate(&registry, r#"{"includes": ["files/private/x"]}"#, role),
        ["schema-pattern"]
    );
    // What the pattern permits stays clean, including the boundary fragments it
    // deliberately does not forbid: the look-ahead only rejects a bracketed
    // `/vendor/` or `/private/` segment, not a name that merely contains it.
    assert!(validate(&registry, r#"{"includes": ["files/vendors/x"]}"#, role).is_empty());
    assert!(validate(&registry, r#"{"includes": ["files/el3/x"]}"#, role).is_empty());
    let text = r#"{"includes": ["files/vendor/x"]}"#;
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    assert!(
        !analysis
            .degraded
            .iter()
            .any(|degraded| matches!(degraded, Degraded::Schema { reason } if reason.contains("did not compile"))),
        "an enforced pattern must not be reported as a degradation: {:?}",
        analysis.degraded
    );
    // The violation is attributed to the offending item, not the whole array.
    let diagnostics = registry.validate(&document, role);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        text[diagnostics[0].range].contains("vendor"),
        "the range must cover the item that broke the pattern: {:?}",
        &text[diagnostics[0].range]
    );
}

/// An unverified profile payload keeps the capability it had: no schema, but
/// syntax and resource references still answer.
#[test]
fn an_unverified_profile_payload_keeps_syntax_and_resource_references() {
    let registry = profile_registry();
    let role = ConfigRole::ProfilePayload;

    let state = registry.state(role);
    assert!(
        matches!(state, RoleSchemaState::NoSchema { .. }),
        "{state:?}"
    );
    assert!(
        state.reason().is_some_and(|reason| reason.len() > 20),
        "the state must explain why: {state:?}"
    );

    // A payload whose syntax is broken still reports its syntax diagnostics,
    // and the schema stage adds nothing.
    let broken = "{ \"routerMap\": [ }\n";
    let document = ConfigDocument::parse(broken, ConfigDialect::Json);
    assert!(
        !document.syntax_diagnostics().is_empty(),
        "syntax diagnostics must survive a schema-less profile payload"
    );
    assert!(registry.validate(&document, role).is_empty());
    let analysis = registry.analyze(&document, role, TextPosition::new(2));
    assert!(analysis.completions.items.is_empty());
    assert_eq!(
        analysis.completions.completeness,
        CompletionCompleteness::Unavailable,
        "an empty answer with no schema means unknown, not 'nothing exists'"
    );
}

/// Candidates and diagnostics follow the document through an edit, a close, a
/// watched change and a deletion: no answer from a previous state survives.
#[test]
fn profile_candidates_and_diagnostics_do_not_outlive_the_document_state() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let uri = path_to_uri(&PathBuf::from(support::MAIN_PAGES));

    // 1. A half-written overlay: the schema answers with its candidates and
    //    reports the missing required property.
    host.open_document(Document::from_lsp(&uri, "json", 1, "{ }\n"));
    let draft = config::config_pull_diagnostics(&host.snapshot(), &uri).expect("diagnostics");
    assert!(
        draft
            .items
            .iter()
            .any(|item| code_of(item) == Some("schema-required")),
        "the draft must report the missing `src`: {:?}",
        draft.items
    );
    let completion = config::config_completion(&host.snapshot(), &uri, at(0, 2))
        .expect("the profile file answers");
    let mut offered: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    offered.sort_unstable();
    assert_eq!(offered, ["src", "window"]);

    // 2. The edit that supplies `src`: the required diagnostic is gone and the
    //    result id moved, so a client holding the old report is refreshed.
    io.clear_log();
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: support::MAIN_PAGES_TEXT.to_string(),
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

    // 3. Closing falls back to the published disk text, which is valid: the
    //    overlay's document does not linger, and the role (so the schema) is
    //    still the profile purpose.
    host.close(&uri);
    let closed = config::config_pull_diagnostics(&host.snapshot(), &uri).expect("diagnostics");
    assert!(
        closed.items.is_empty(),
        "the cached draft must not survive the close: {:?}",
        closed.items
    );
    assert_eq!(
        host.snapshot()
            .config()
            .layout
            .role_of(&uri_to_path(&uri).expect("a path")),
        ConfigRole::ProfileMainPages
    );

    // 4. A watched change to the closed file republishes its text: the report
    //    is the one the new bytes earn, and the previous answer is gone. The new
    //    text states a *different* violation (`src` is no longer an array), so a
    //    lingering report is impossible to confuse with the fresh one.
    io.set_text(support::MAIN_PAGES, "{\n  \"src\": \"pages/Index\"\n}\n");
    host.apply_watched_changes(&[WatchedChange::new(
        support::MAIN_PAGES,
        WatchedChangeKind::Changed,
    )]);
    let reloaded = config::config_pull_diagnostics(&host.snapshot(), &uri).expect("diagnostics");
    let codes: Vec<&str> = reloaded.items.iter().filter_map(code_of).collect();
    assert_eq!(
        codes,
        ["schema-type"],
        "the reloaded text must be the one answered: {:?}",
        reloaded.items
    );
    assert_ne!(closed.result_id, reloaded.result_id);

    // 5. Deleting the file withdraws it: no candidates, no diagnostics, no
    //    stale report.
    assert!(io.remove(support::MAIN_PAGES), "the fixture held the file");
    host.apply_watched_changes(&[WatchedChange::new(
        support::MAIN_PAGES,
        WatchedChangeKind::Deleted,
    )]);
    assert!(
        config::config_pull_diagnostics(&host.snapshot(), &uri).is_none(),
        "a deleted profile file must answer nothing"
    );
    assert!(
        config::config_completion(&host.snapshot(), &uri, at(0, 2)).is_none(),
        "a deleted profile file must offer no candidates"
    );
}

/// The unverified payload's resource references still resolve through the same
/// index the ETS side uses — the capability a profile payload had before this
/// change.
#[test]
fn an_unverified_profile_payload_still_resolves_its_resource_references() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let uri = path_to_uri(&PathBuf::from(support::ROUTER_MAP));
    host.open_document(Document::from_lsp(
        &uri,
        "json",
        1,
        support::ROUTER_MAP_TEXT,
    ));
    let snapshot = host.snapshot();
    io.clear_log();

    assert_eq!(
        snapshot
            .config()
            .layout
            .role_of(&uri_to_path(&uri).expect("a path")),
        ConfigRole::ProfilePayload
    );

    let text = support::ROUTER_MAP_TEXT;
    let reference = text.find("$string").expect("the reference");
    let line_start = text[..reference]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let position = at(2, (reference - line_start) as u32 + 1);
    let locations = config::config_definitions(&snapshot, &uri, position);
    assert!(
        !locations.is_empty(),
        "a schema-less profile payload still resolves `$string:app_name`"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

fn code_of(item: &lsp_types::Diagnostic) -> Option<&str> {
    match item.code.as_ref()? {
        lsp_types::NumberOrString::String(code) => Some(code.as_str()),
        lsp_types::NumberOrString::Number(_) => None,
    }
}
