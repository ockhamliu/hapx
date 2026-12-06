//! Project-level **name** declarations and references on the real protocol edge
//! hover, definition, completion and pull diagnostics for the
//! build-profile fields that name something the project itself declares —
//! `app.products[].name` / `signingConfig` / `applyToProducts`,
//! `app.signingConfigs[].name`, `app.buildModeSet[].name`, a module's
//! `targets[].name` / `buildOptionSet[].name` / `buildModeName`, and a
//! `buildModeBinder.mappings[]` entry.
//!
//! Every expectation is driven through [`arkts_lsp::features::config`] on a
//! preloaded [`AnalysisHost`] over a hermetic [`MemLoaderIo`], so a test asks the
//! same question a client does and proves the answer comes from the load-time
//! index plus the live overlay — never from a read.
//!
//! The counter-examples are part of the contract: `module.json5`'s module and
//! ability `name`, a package's `name` and `version`, a resource `string[].name`
//! and any other free string of the very same documents are **not** project
//! names. Nothing here matches on a key called `name`.

#[path = "../../support/configuration.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::AnalysisSnapshot;
use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::{
    CompletionCompleteness, CompletionOutcome, ConfigDialect, ConfigDocument, ConfigLimits,
    ConfigRole, Degraded, NameDocument, NameInputs, NameKind, NameLimits, NameModule, NameScan,
    NameScope, build_name_index, name_completion,
};
use arkts_lsp::features::config;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::{offset_at, position_at};
use arkts_lsp_test_support::protocol::path_uri;
use lsp_types::Position;

const ROOT: &str = "/n/name";
const PROJECT_PROFILE: &str = "/n/name/build-profile.json5";
const ENTRY: &str = "/n/name/entry";
const ENTRY_PROFILE: &str = "/n/name/entry/build-profile.json5";
const LIB: &str = "/n/name/lib";
const LIB_PROFILE: &str = "/n/name/lib/build-profile.json5";
const MANIFEST: &str = "/n/name/entry/src/main/module.json5";
const PACKAGE: &str = "/n/name/entry/oh-package.json5";
const ELEMENT: &str = "/n/name/entry/src/main/resources/base/element/string.json";
const PAGE: &str = "/n/name/entry/src/main/ets/pages/Index.ets";

/// The project build profile: two signing configs, two products (one of them
/// called `default`, which is also a module target name — a different
/// vocabulary, a different identity), two build modes, two modules each with
/// its own targets, and a binder mapping every vocabulary at once.
const PROJECT_TEXT: &str = r#"{
  "app": {
    "signingConfigs": [
      { "name": "sigRelease", "type": "harmonyos" },
      { "name": "sigDefault", "type": "harmonyos" }
    ],
    "products": [
      { "name": "default", "signingConfig": "sigDefault", "runtimeOS": "HarmonyOS" },
      { "name": "pdPhone", "signingConfig": "sigRelease", "runtimeOS": "HarmonyOS" }
    ],
    "buildModeSet": [
      { "name": "debug" },
      { "name": "releaseMode" }
    ]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [
        { "name": "default", "applyToProducts": ["default", "pdPhone"] },
        { "name": "entryTest", "applyToProducts": ["pdPhone"] }
      ]
    },
    {
      "name": "lib",
      "srcPath": "./lib",
      "targets": [ { "name": "default", "applyToProducts": ["default"] } ]
    }
  ],
  "buildModeBinder": {
    "mappings": [
      { "targetName": "default", "buildOptionName": "optEntry", "buildModeName": "debug" },
      { "targetName": "libOnly", "buildOptionName": "optLib", "buildModeName": "releaseMode" }
    ]
  }
}
"#;

/// `entry`'s own vocabulary: one build option and two targets, the second of
/// which names a project build mode.
const ENTRY_TEXT: &str = r#"{
  "apiType": "stageMode",
  "buildOptionSet": [ { "name": "optEntry", "arkOptions": {} } ],
  "targets": [
    { "name": "default" },
    { "name": "entryTest", "buildModeName": "debug" }
  ]
}
"#;

/// `lib` declares a target called `default` too — the same name in a different
/// scope, which is legal and is a different identity.
const LIB_TEXT: &str = r#"{
  "apiType": "stageMode",
  "buildOptionSet": [ { "name": "optLib" } ],
  "targets": [ { "name": "default" }, { "name": "libOnly" } ]
}
"#;

/// The counter-example documents: four `name` fields and one free string that
/// belong to no project vocabulary.
const MANIFEST_TEXT: &str = r#"{
  "module": {
    "name": "default",
    "type": "entry",
    "abilities": [ { "name": "sigDefault", "srcEntry": "./ets/pages/Index.ets" } ]
  }
}
"#;
const PACKAGE_TEXT: &str = r#"{
  "name": "optEntry",
  "main": "Index.ets",
  "version": "pdPhone"
}
"#;
const ELEMENT_TEXT: &str = r#"{
  "string": [ { "name": "releaseMode", "value": "sigRelease" } ]
}
"#;

fn project() -> Arc<ProjectModel> {
    let module = |name: &str| {
        let root = PathBuf::from(ROOT).join(name);
        ModuleModel {
            name: name.to_string(),
            source_root: root.join("src/main/ets"),
            root,
            language: LanguageKind::ArkTs,
            dependencies: std::collections::BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }
    };
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![module("entry"), module("lib")],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "config-lsp-names".to_string(),
    })
}

fn io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(format!("{ENTRY}/src/main/ets"))
        .add_dir(format!("{LIB}/src/main/ets"))
        .add_dir(format!("{ENTRY}/src/main/resources/base/element"))
        .add_file(PAGE, "export const index = 1;\n")
        .add_file(format!("{ENTRY}/Index.ets"), "export const entry = 1;\n")
        .add_file(PROJECT_PROFILE, PROJECT_TEXT)
        .add_file(ENTRY_PROFILE, ENTRY_TEXT)
        .add_file(LIB_PROFILE, LIB_TEXT)
        .add_file(MANIFEST, MANIFEST_TEXT)
        .add_file(PACKAGE, PACKAGE_TEXT)
        .add_file(ELEMENT, ELEMENT_TEXT);
    Arc::new(io)
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(support::DEVECO)))
        .with_schema_reader(Arc::new(support::schema_reader(support::MODULE_SCHEMA)))
        .with_schema_plan(support::plan(support::MODULE_SCHEMA));
    host.preload_project();
    host
}

fn open(host: &mut AnalysisHost, path: &str, version: i32, text: &str) {
    host.open_document(Document::from_lsp(path_uri(path), "json5", version, text));
}

/// The LSP range of the value of the `nth` spelling of `pattern`.
///
/// Expectations are read off the **fixture text**, never off the model: the
/// pattern is how the document spells the field (its key and, for an array
/// element, the element before it), and the returned range is the text between
/// the quotes of `value` inside that spelling. Coordinates go through the
/// harness' [`position_at`], i.e. through the production `LineIndex`, so a
/// fixture can never disagree with the server about UTF-16 columns.
fn value_span(text: &str, pattern: &str, nth: usize, value: &str) -> lsp_types::Range {
    let hits: Vec<usize> = text.match_indices(pattern).map(|(at, _)| at).collect();
    assert!(
        nth < hits.len(),
        "the fixture spells {pattern:?} {} times, asked for #{nth}",
        hits.len()
    );
    let quoted = format!("\"{value}\"");
    let inside = pattern
        .rfind(&quoted)
        .unwrap_or_else(|| panic!("pattern {pattern:?} does not spell the value {value:?}"));
    let start = hits[nth] + inside + 1;
    let end = start + value.len();
    assert_eq!(
        &text[start..end],
        value,
        "pattern {pattern:?} #{nth} does not hold {value:?} here"
    );
    lsp_types::Range {
        start: position_at(text, start),
        end: position_at(text, end),
    }
}

/// A caret inside the value of the `nth` `pattern`.
fn caret_in(text: &str, pattern: &str, nth: usize, value: &str) -> Position {
    value_span(text, pattern, nth, value).start
}

/// The text that results from replacing that value with `insert`.
fn replace_value(text: &str, pattern: &str, nth: usize, value: &str, insert: &str) -> String {
    let range = value_span(text, pattern, nth, value);
    // The inverse of the forward conversion above, again through the harness:
    // the edit range the server answers with is turned back into byte offsets of
    // the same text by the same index the server uses.
    let start = offset_at(text, range.start);
    let end = offset_at(text, range.end);
    let mut out = text[..start].to_string();
    out.push_str(insert);
    out.push_str(&text[end..]);
    out
}

fn location(path: &str, range: lsp_types::Range) -> lsp_types::Location {
    lsp_types::Location {
        uri: path_uri(path).parse().expect("a file uri"),
        range,
    }
}

fn labels(list: &lsp_types::CompletionList) -> Vec<String> {
    list.items.iter().map(|item| item.label.clone()).collect()
}

fn hover_markdown(hover: lsp_types::Hover) -> String {
    match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("markup hover expected: {other:?}"),
    }
}

/// Whether this hover is the name model's answer: it is the only surface that
/// names a vocabulary.
fn is_name_hover(snapshot: &AnalysisSnapshot, path: &str, position: Position) -> bool {
    match config::config_hover(snapshot, &path_uri(path), position) {
        Some(hover) => hover_markdown(hover).contains("vocabulary:"),
        None => false,
    }
}

/// The name model's diagnostics, with the range each one underlines.
fn name_findings(snapshot: &AnalysisSnapshot, path: &str) -> Vec<(String, lsp_types::Range)> {
    let report = config::config_pull_diagnostics(snapshot, &path_uri(path)).expect("a report");
    report
        .items
        .iter()
        .filter_map(|item| match &item.code {
            Some(lsp_types::NumberOrString::String(code)) if code.starts_with("project-name-") => {
                Some((code.clone(), item.range))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn project_name_declaration_vs_reference() {
    let io = io();
    let mut host = host(io.clone());
    open(&mut host, PROJECT_PROFILE, 1, PROJECT_TEXT);
    let snapshot = host.snapshot();
    io.clear_log();

    // --- a declaration answers as itself.
    // `app.products[0].name`: the product called `default` is also a module
    // target name in this project, and the declaration must not jump there.
    let product_declaration = value_span(PROJECT_TEXT, r#""name": "default""#, 0, "default");
    let caret = caret_in(PROJECT_TEXT, r#""name": "default""#, 0, "default");
    let hover =
        config::config_hover(&snapshot, &path_uri(PROJECT_PROFILE), caret).expect("a name hover");
    let markdown = hover_markdown(hover);
    assert!(
        markdown.contains("- position: declaration of the project"),
        "{markdown}"
    );
    assert!(markdown.contains("- declared here"), "{markdown}");
    assert!(
        markdown.contains("- declared by: `app.products[].name`"),
        "{markdown}"
    );
    assert!(
        !markdown.contains("- declaration: product"),
        "a declaration hovers as itself, not as a reference: {markdown}"
    );
    let definitions = config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret);
    assert_eq!(
        definitions,
        vec![location(PROJECT_PROFILE, product_declaration)],
        "a declaration defines exactly its own position"
    );
    // A declaration is not completed from the names its own scope already has.
    let completion = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), caret)
        .expect("a configuration document");
    assert!(
        !labels(&completion).iter().any(|label| label == "pdPhone"),
        "a declaration was offered the vocabulary it is declaring: {:?}",
        labels(&completion)
    );

    // --- a reference answers as what it points at.
    // `app.products[1].signingConfig`: a signing-config name, resolved in the
    // project scope.
    let signing_declaration = value_span(PROJECT_TEXT, r#""name": "sigRelease""#, 0, "sigRelease");
    let caret = caret_in(
        PROJECT_TEXT,
        r#""signingConfig": "sigRelease""#,
        0,
        "sigRelease",
    );
    let hover =
        config::config_hover(&snapshot, &path_uri(PROJECT_PROFILE), caret).expect("a name hover");
    let markdown = hover_markdown(hover);
    assert!(
        markdown.contains("- position: reference of the project"),
        "{markdown}"
    );
    assert!(
        markdown.contains("declaration: signing configuration `app.signingConfigs[0].name`"),
        "{markdown}"
    );
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        vec![location(PROJECT_PROFILE, signing_declaration)]
    );
    let completion = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), caret)
        .expect("a configuration document");
    assert_eq!(
        labels(&completion),
        vec!["sigRelease".to_string()],
        "a reference completes from its own vocabulary only"
    );
    let edit = completion.items[0].text_edit.as_ref().expect("a text edit");
    match edit {
        lsp_types::CompletionTextEdit::Edit(text_edit) => {
            assert_eq!(
                text_edit.range,
                value_span(
                    PROJECT_TEXT,
                    r#""signingConfig": "sigRelease""#,
                    0,
                    "sigRelease"
                )
            );
            assert_eq!(text_edit.new_text, "sigRelease");
        }
        other => panic!("a plain edit expected: {other:?}"),
    }

    // --- the other vocabularies, one offset each.
    // `modules[0].targets[0].applyToProducts[1]`: a product reference.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(
                PROJECT_TEXT,
                r#""applyToProducts": ["default", "pdPhone"]"#,
                0,
                "pdPhone"
            )
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, r#""name": "pdPhone""#, 0, "pdPhone")
        )]
    );
    // `app.buildModeSet[1].name`: a build-mode declaration.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(PROJECT_TEXT, r#""name": "releaseMode""#, 0, "releaseMode")
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, r#""name": "releaseMode""#, 0, "releaseMode")
        )]
    );
    // `buildModeBinder.mappings[1].buildModeName`: a build-mode reference.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(
                PROJECT_TEXT,
                r#""buildModeName": "releaseMode""#,
                0,
                "releaseMode"
            )
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, r#""name": "releaseMode""#, 0, "releaseMode")
        )]
    );
    // A module's own `targets[].name` declaration, and its `buildModeName`.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(ENTRY_PROFILE),
            caret_in(ENTRY_TEXT, r#""name": "entryTest""#, 0, "entryTest")
        ),
        vec![location(
            ENTRY_PROFILE,
            value_span(ENTRY_TEXT, r#""name": "entryTest""#, 0, "entryTest")
        )]
    );
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(ENTRY_PROFILE),
            caret_in(ENTRY_TEXT, r#""buildModeName": "debug""#, 0, "debug")
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, r#""name": "debug""#, 0, "debug")
        )]
    );

    // --- counter-examples: the same documents, and same-named `name` fields
    // elsewhere, are not project names.
    for (path, text, pattern, value) in [
        // A free string of the project build profile itself.
        (
            PROJECT_PROFILE,
            PROJECT_TEXT,
            r#""runtimeOS": "HarmonyOS""#,
            "HarmonyOS",
        ),
        (
            PROJECT_PROFILE,
            PROJECT_TEXT,
            r#""type": "harmonyos""#,
            "harmonyos",
        ),
        // `module.json5`: the module's own name, and an ability's name — both
        // spelled with texts this project declares in other vocabularies.
        (MANIFEST, MANIFEST_TEXT, r#""name": "default""#, "default"),
        (
            MANIFEST,
            MANIFEST_TEXT,
            r#""name": "sigDefault""#,
            "sigDefault",
        ),
        // A package name and a package version.
        (PACKAGE, PACKAGE_TEXT, r#""name": "optEntry""#, "optEntry"),
        (PACKAGE, PACKAGE_TEXT, r#""version": "pdPhone""#, "pdPhone"),
        // A resource string's name and value.
        (
            ELEMENT,
            ELEMENT_TEXT,
            r#""name": "releaseMode""#,
            "releaseMode",
        ),
        (
            ELEMENT,
            ELEMENT_TEXT,
            r#""value": "sigRelease""#,
            "sigRelease",
        ),
    ] {
        let caret = caret_in(text, pattern, 0, value);
        assert!(
            !is_name_hover(&snapshot, path, caret),
            "{path} {pattern} was answered by the name model"
        );
        assert!(
            config::config_definitions(&snapshot, &path_uri(path), caret).is_empty(),
            "{path} {pattern} jumped somewhere it should not"
        );
    }

    // The whole exercise read no file: the index was built at load.
    assert_eq!(snapshot.provider_reads(), 0, "a name query read a file");
    assert_eq!(io.read_count(), 0, "the provider saw a read");
}

#[test]
fn project_name_scope_collision() {
    let io = io();
    let mut host = host(io);
    open(&mut host, PROJECT_PROFILE, 1, PROJECT_TEXT);
    let snapshot = host.snapshot();

    // One text, two vocabularies: `default` is a product *and* a module target.
    // A product reference resolves in the product scope only.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(
                PROJECT_TEXT,
                r#""applyToProducts": ["default", "pdPhone"]"#,
                0,
                "default"
            )
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, r#""name": "default""#, 0, "default")
        )],
        "a product reference must not resolve to a same-named module target"
    );
    // And a target reference must not resolve to the product.
    let targets = config::config_definitions(
        &snapshot,
        &path_uri(PROJECT_PROFILE),
        caret_in(PROJECT_TEXT, r#""targetName": "default""#, 0, "default"),
    );
    assert!(
        !targets.iter().any(|one| one.range
            == value_span(PROJECT_TEXT, r#""name": "default""#, 0, "default")
            && one.uri.as_str() == path_uri(PROJECT_PROFILE)),
        "a target reference resolved into the product vocabulary: {targets:?}"
    );
    assert_eq!(targets.len(), 2, "{targets:?}");

    // The same name in one scope twice is a collision, and every site of it is
    // reported: the overlay declares `pdPhone` as a second product.
    let doubled = PROJECT_TEXT.replace(
        r#"{ "name": "pdPhone", "signingConfig": "sigRelease", "runtimeOS": "HarmonyOS" }"#,
        r#"{ "name": "pdPhone", "signingConfig": "sigRelease", "runtimeOS": "HarmonyOS" },
      { "name": "pdPhone", "signingConfig": "sigRelease", "runtimeOS": "HarmonyOS" }"#,
    );
    assert_ne!(doubled, PROJECT_TEXT, "the fixture shape moved");
    open(&mut host, PROJECT_PROFILE, 2, &doubled);
    let snapshot = host.snapshot();

    let findings = name_findings(&snapshot, PROJECT_PROFILE);
    let duplicate = value_span(&doubled, r#""name": "pdPhone""#, 0, "pdPhone");
    let twin = value_span(&doubled, r#""name": "pdPhone""#, 1, "pdPhone");
    assert_eq!(
        findings,
        vec![
            ("project-name-duplicate".to_string(), duplicate),
            ("project-name-duplicate".to_string(), twin)
        ],
        "one diagnostic per colliding site"
    );
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(&doubled, r#""targetName": "default""#, 0, "default")
        )
        .len(),
        2
    );
    // A reference to a collided name answers every site of it.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(
                &doubled,
                r#""applyToProducts": ["default", "pdPhone"]"#,
                0,
                "pdPhone"
            )
        ),
        vec![
            location(PROJECT_PROFILE, duplicate),
            location(PROJECT_PROFILE, twin)
        ]
    );
    // The hover of a collided declaration names the other one instead of
    // pretending there is a single `pdPhone`.
    let hover = config::config_hover(
        &snapshot,
        &path_uri(PROJECT_PROFILE),
        caret_in(&doubled, r#""name": "pdPhone""#, 0, "pdPhone"),
    )
    .expect("a name hover");
    let markdown = hover_markdown(hover);
    assert!(markdown.contains("also declared at"), "{markdown}");
    // Completion folds the collision into one row per **(name, scope)** and the
    // row says how many times that name is declared.
    let completion = config::config_completion(
        &snapshot,
        &path_uri(PROJECT_PROFILE),
        caret_in(
            &doubled,
            r#""applyToProducts": ["default", "pdPhone"]"#,
            0,
            "pdPhone",
        ),
    )
    .expect("a configuration document");
    assert_eq!(labels(&completion), vec!["pdPhone".to_string()]);
    assert!(
        completion.items[0]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("declared 2 times"),
        "{:?}",
        completion.items[0].detail
    );

    // Two scopes, one name: legal, and nobody's problem.
    let findings = name_findings(&snapshot, ENTRY_PROFILE);
    assert_eq!(findings, Vec::new(), "{findings:?}");
    let findings = name_findings(&snapshot, LIB_PROFILE);
    assert_eq!(findings, Vec::new(), "{findings:?}");
}

#[test]
fn project_name_completion_edit() {
    let io = io();
    let mut host = host(io);

    // An empty reference value is no name yet: it completes to the whole
    // in-scope set and claims no diagnostic. The empty spelling is written as an
    // escaped literal rather than a raw one, because a raw literal cannot end in
    // a quote — the content's closing `"` is read as the terminator, and the
    // search then lands on a truncated pattern.
    let emptied = PROJECT_TEXT.replace(
        r#""signingConfig": "sigDefault""#,
        "\"signingConfig\": \"\"",
    );
    open(&mut host, PROJECT_PROFILE, 1, &emptied);
    let snapshot = host.snapshot();
    let caret = caret_in(&emptied, "\"signingConfig\": \"\"", 0, "");
    let completion = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), caret)
        .expect("a configuration document");
    assert_eq!(
        labels(&completion),
        vec!["sigDefault".to_string(), "sigRelease".to_string()]
    );
    assert!(!completion.is_incomplete, "the project scope was proven");
    assert!(
        !name_findings(&snapshot, PROJECT_PROFILE)
            .iter()
            .any(|(code, _)| code == "project-name-unknown"),
        "an empty value is not an unknown name"
    );

    // Typing a prefix filters, and the edit replaces exactly the typed value.
    let partial = PROJECT_TEXT.replace(
        r#""signingConfig": "sigDefault""#,
        r#""signingConfig": "sig""#,
    );
    open(&mut host, PROJECT_PROFILE, 2, &partial);
    let snapshot = host.snapshot();
    let caret = caret_in(&partial, r#""signingConfig": "sig""#, 0, "sig");
    let completion = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), caret)
        .expect("a configuration document");
    assert_eq!(
        labels(&completion),
        vec!["sigDefault".to_string(), "sigRelease".to_string()]
    );
    let value_range = value_span(&partial, r#""signingConfig": "sig""#, 0, "sig");
    for item in &completion.items {
        let lsp_types::CompletionTextEdit::Edit(edit) =
            item.text_edit.as_ref().expect("a text edit")
        else {
            panic!("a plain edit expected: {:?}", item.text_edit);
        };
        assert_eq!(edit.range, value_range, "{}", item.label);
        assert_eq!(edit.new_text, item.label);
    }

    // Accepting the edit is the edit the user sees: the whole value is replaced,
    // and the result resolves — no unknown-name finding survives it.
    let chosen = replace_value(
        &partial,
        r#""signingConfig": "sig""#,
        0,
        "sig",
        "sigRelease",
    );
    assert!(
        chosen.contains(r#""signingConfig": "sigRelease""#),
        "{chosen}"
    );
    open(&mut host, PROJECT_PROFILE, 3, &chosen);
    let snapshot = host.snapshot();
    let caret = caret_in(&chosen, r#""signingConfig": "sigRelease""#, 0, "sigRelease");
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        vec![location(
            PROJECT_PROFILE,
            value_span(&chosen, r#""name": "sigRelease""#, 0, "sigRelease")
        )]
    );
    assert_eq!(name_findings(&snapshot, PROJECT_PROFILE), Vec::new());

    // A reference into a scope this load cannot prove completes to nothing and
    // says so, without reporting the project broken.
    let ghost = PROJECT_TEXT.replace(
        r#"    {
      "name": "lib",
      "srcPath": "./lib",
      "targets": [ { "name": "default", "applyToProducts": ["default"] } ]
    }
  ]"#,
        r#"    {
      "name": "lib",
      "srcPath": "./lib",
      "targets": [ { "name": "default", "applyToProducts": ["default"] } ]
    },
    {
      "name": "ghost",
      "srcPath": "./ghost",
      "targets": [ { "name": "onlyOne", "applyToProducts": ["default"] } ]
    }
  ]"#,
    );
    assert_ne!(ghost, PROJECT_TEXT, "the fixture shape moved");
    open(&mut host, PROJECT_PROFILE, 4, &ghost);
    let snapshot = host.snapshot();
    let caret = caret_in(&ghost, r#""name": "onlyOne""#, 0, "onlyOne");
    let completion = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), caret)
        .expect("a configuration document");
    assert!(
        completion.is_incomplete,
        "an unproven scope must not claim a complete answer"
    );
    assert!(labels(&completion).is_empty(), "{:?}", labels(&completion));
    let hover =
        config::config_hover(&snapshot, &path_uri(PROJECT_PROFILE), caret).expect("a name hover");
    let markdown = hover_markdown(hover);
    assert!(markdown.contains("not checked"), "{markdown}");
    assert!(
        !markdown.contains("unknown"),
        "an unproven scope is not reported broken: {markdown}"
    );
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        Vec::<lsp_types::Location>::new()
    );
    assert!(
        !name_findings(&snapshot, PROJECT_PROFILE)
            .iter()
            .any(|(code, _)| code == "project-name-unknown"),
        "a name nobody proved is not a broken name"
    );
}

#[test]
fn project_name_overlay_invalidation() {
    let io = io();
    let mut host = host(io.clone());

    // An unsaved product declaration is already the truth: a reference to it
    // resolves, and the definition lands on the overlay's own position.
    let with_new_product = PROJECT_TEXT.replace(
        r#"      { "name": "pdPhone", "signingConfig": "sigRelease", "runtimeOS": "HarmonyOS" }"#,
        r#"      { "name": "pdPhone", "signingConfig": "sigRelease", "runtimeOS": "HarmonyOS" },
      { "name": "pdTablet", "signingConfig": "sigRelease", "runtimeOS": "HarmonyOS" }"#,
    );
    let with_new_product = with_new_product.replace(
        r#""applyToProducts": ["pdPhone"]"#,
        r#""applyToProducts": ["pdTablet"]"#,
    );
    open(&mut host, PROJECT_PROFILE, 1, &with_new_product);
    let snapshot = host.snapshot();
    io.clear_log();

    let caret = caret_in(
        &with_new_product,
        r#""applyToProducts": ["pdTablet"]"#,
        0,
        "pdTablet",
    );
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        vec![location(
            PROJECT_PROFILE,
            value_span(&with_new_product, r#""name": "pdTablet""#, 0, "pdTablet")
        )],
        "a declaration the editor just wrote must resolve at once"
    );
    let completion = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), caret)
        .expect("a configuration document");
    assert_eq!(labels(&completion), vec!["pdTablet".to_string()]);
    assert_eq!(name_findings(&snapshot, PROJECT_PROFILE), Vec::new());
    assert_eq!(snapshot.provider_reads(), 0, "a name query read a file");
    assert_eq!(
        io.read_count(),
        0,
        "the overlay update needed a provider read"
    );

    // Renaming that declaration while still unsaved withdraws it: the reference
    // becomes unknown now, not after a save, and no cached target survives.
    let renamed = with_new_product.replace(r#""name": "pdTablet""#, r#""name": "pdTab""#);
    open(&mut host, PROJECT_PROFILE, 2, &renamed);
    let snapshot = host.snapshot();
    let findings = name_findings(&snapshot, PROJECT_PROFILE);
    assert_eq!(
        findings,
        vec![(
            "project-name-unknown".to_string(),
            value_span(
                &renamed,
                r#""applyToProducts": ["pdTablet"]"#,
                0,
                "pdTablet"
            )
        )]
    );
    let caret = caret_in(
        &renamed,
        r#""applyToProducts": ["pdTablet"]"#,
        0,
        "pdTablet",
    );
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        Vec::<lsp_types::Location>::new(),
        "a withdrawn declaration left a stale definition target"
    );
    let hover =
        config::config_hover(&snapshot, &path_uri(PROJECT_PROFILE), caret).expect("a name hover");
    let markdown = hover_markdown(hover);
    assert!(markdown.contains("- unknown"), "{markdown}");
    assert!(markdown.contains("pdTab"), "{markdown}");
    // The declaration's own new position still defines itself.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(&renamed, r#""name": "pdTab""#, 0, "pdTab")
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(&renamed, r#""name": "pdTab""#, 0, "pdTab")
        )]
    );

    // Closing falls back to the text the load published, with nothing left over.
    assert!(host.close(&path_uri(PROJECT_PROFILE)));
    let snapshot = host.snapshot();
    let findings = name_findings(&snapshot, PROJECT_PROFILE);
    assert_eq!(findings, Vec::new(), "{findings:?}");
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(
                PROJECT_TEXT,
                r#""applyToProducts": ["pdPhone"]"#,
                0,
                "pdPhone"
            )
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, r#""name": "pdPhone""#, 0, "pdPhone")
        )]
    );

    // A watcher change moves the frozen declarations and the report identity.
    let before = host.snapshot().config().names.revision();
    let before_id = config::config_pull_diagnostics(&host.snapshot(), &path_uri(ENTRY_PROFILE))
        .expect("a report")
        .result_id;
    io.set_text(
        LIB_PROFILE,
        LIB_TEXT.replace(r#""name": "libOnly""#, r#""name": "libRenamed""#),
    );
    io.clear_log();
    host.apply_watched_changes(&[WatchedChange::new(LIB_PROFILE, WatchedChangeKind::Changed)]);
    let snapshot = host.snapshot();
    assert_ne!(snapshot.config().names.revision(), before);
    assert_eq!(io.text_reads(), vec![PathBuf::from(LIB_PROFILE)]);
    let after_id = config::config_pull_diagnostics(&snapshot, &path_uri(ENTRY_PROFILE))
        .expect("a report")
        .result_id;
    assert_ne!(
        after_id, before_id,
        "a declaration moved on disk and the cached report did not notice"
    );
    // The binder reference into the renamed target is unknown now, and the old
    // target's location is gone with it.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(PROJECT_TEXT, r#""targetName": "libOnly""#, 0, "libOnly")
        ),
        Vec::<lsp_types::Location>::new()
    );
    let findings = name_findings(&snapshot, PROJECT_PROFILE);
    assert_eq!(
        findings,
        vec![(
            "project-name-unknown".to_string(),
            value_span(PROJECT_TEXT, r#""targetName": "libOnly""#, 0, "libOnly")
        )],
        "a rename on disk has to be reported where the reference is"
    );
}

#[test]
fn project_name_cross_scope_identity() {
    let io = io();
    let mut host = host(io);
    open(&mut host, PROJECT_PROFILE, 1, PROJECT_TEXT);
    open(&mut host, ENTRY_PROFILE, 1, ENTRY_TEXT);
    open(&mut host, LIB_PROFILE, 1, LIB_TEXT);
    let snapshot = host.snapshot();

    // One name, two modules: every answer keeps its own scope.
    let caret = caret_in(PROJECT_TEXT, r#""targetName": "default""#, 0, "default");
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        vec![
            location(
                ENTRY_PROFILE,
                value_span(ENTRY_TEXT, r#""name": "default""#, 0, "default")
            ),
            location(
                LIB_PROFILE,
                value_span(LIB_TEXT, r#""name": "default""#, 0, "default")
            )
        ],
        "a union scope names the target of each module that declares it"
    );
    let hover =
        config::config_hover(&snapshot, &path_uri(PROJECT_PROFILE), caret).expect("a name hover");
    let markdown = hover_markdown(hover);
    assert!(
        markdown.contains("declaration: module target `targets[0].name` of module `entry`"),
        "{markdown}"
    );
    assert!(
        markdown.contains("declaration: module target `targets[0].name` of module `lib`"),
        "{markdown}"
    );
    let completion = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), caret)
        .expect("a configuration document");
    assert_eq!(labels(&completion), vec!["default".to_string(); 2]);
    let details: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.detail.as_deref().unwrap_or_default())
        .collect();
    assert!(
        details.iter().any(|one| one.contains("module `entry`")),
        "{details:?}"
    );
    assert!(
        details.iter().any(|one| one.contains("module `lib`")),
        "{details:?}"
    );
    let sort_texts: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.sort_text.as_deref().unwrap_or_default())
        .collect();
    assert_eq!(
        sort_texts
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2,
        "two identities must not collapse into one sort key: {sort_texts:?}"
    );

    // A module-scoped reference resolves only in the module its enclosing
    // `modules[].name` spells: `lib`'s target (the third `"name": "default"` of
    // the project profile, after the product's and `entry`'s), never `entry`'s.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(PROJECT_TEXT, r#""name": "default""#, 2, "default")
        ),
        vec![location(
            LIB_PROFILE,
            value_span(LIB_TEXT, r#""name": "default""#, 0, "default")
        )],
        "a same-named target of another module was used instead"
    );
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(PROJECT_TEXT, r#""name": "default""#, 1, "default")
        ),
        vec![location(
            ENTRY_PROFILE,
            value_span(ENTRY_TEXT, r#""name": "default""#, 0, "default")
        )]
    );

    // Build options are a module vocabulary too, and the two names here belong
    // to different modules.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(
                PROJECT_TEXT,
                r#""buildOptionName": "optEntry""#,
                0,
                "optEntry"
            )
        ),
        vec![location(
            ENTRY_PROFILE,
            value_span(ENTRY_TEXT, r#""name": "optEntry""#, 0, "optEntry")
        )]
    );
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(PROJECT_TEXT, r#""buildOptionName": "optLib""#, 0, "optLib")
        ),
        vec![location(
            LIB_PROFILE,
            value_span(LIB_TEXT, r#""name": "optLib""#, 0, "optLib")
        )]
    );
    // No module owns the project profile's document, so a target declaration
    // spelled there is a scope nothing resolves — and the answer is silence.
    let findings = name_findings(&snapshot, PROJECT_PROFILE);
    assert_eq!(findings, Vec::new(), "{findings:?}");
    assert_eq!(name_findings(&snapshot, ENTRY_PROFILE), Vec::new());
    assert_eq!(name_findings(&snapshot, LIB_PROFILE), Vec::new());
}

#[test]
fn project_name_overlay_invalidation_no_stale_definition() {
    let io = io();
    let mut host = host(io.clone());
    open(&mut host, PROJECT_PROFILE, 1, PROJECT_TEXT);
    let snapshot = host.snapshot();

    // The reference and its target, before any edit.
    let reference = r#""signingConfig": "sigDefault""#;
    let declaration = r#""name": "sigDefault""#;
    let caret = caret_in(PROJECT_TEXT, reference, 0, "sigDefault");
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, declaration, 0, "sigDefault")
        )]
    );

    // The user renames the **declaration** while the file is still open. Only
    // the live overlay may be consulted from here: the index still holds the
    // old group for this path, and serving it would answer a question about a
    // name the buffer no longer contains.
    let renamed = PROJECT_TEXT.replace(declaration, r#""name": "sigChosen""#);
    open(&mut host, PROJECT_PROFILE, 2, &renamed);
    let snapshot = host.snapshot();
    io.clear_log();

    let caret = caret_in(&renamed, reference, 0, "sigDefault");
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret),
        Vec::<lsp_types::Location>::new(),
        "the stale index target was served after an unsaved rename"
    );
    assert_eq!(
        name_findings(&snapshot, PROJECT_PROFILE),
        vec![(
            "project-name-unknown".to_string(),
            value_span(&renamed, reference, 0, "sigDefault")
        )]
    );
    // The renamed declaration defines itself, at its new range, with no scope
    // substitution and no jump to a same-named object.
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(&renamed, r#""name": "sigChosen""#, 0, "sigChosen")
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(&renamed, r#""name": "sigChosen""#, 0, "sigChosen")
        )]
    );
    // And a reference the user retypes to the new name resolves against the
    // overlay, not the frozen group.
    let retyped = replace_value(&renamed, reference, 0, "sigDefault", "sigChosen");
    open(&mut host, PROJECT_PROFILE, 3, &retyped);
    let snapshot = host.snapshot();
    assert_eq!(
        name_findings(&snapshot, PROJECT_PROFILE),
        Vec::new(),
        "an overlay-only rename left a finding behind"
    );
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(&retyped, r#""signingConfig": "sigChosen""#, 0, "sigChosen")
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(&retyped, r#""name": "sigChosen""#, 0, "sigChosen")
        )]
    );
    assert_eq!(snapshot.provider_reads(), 0, "a name query read a file");
    assert_eq!(io.read_count(), 0, "the provider saw a read");

    // Closing the document withdraws the whole overlay group: the disk text
    // answers again exactly as it did before the session.
    assert!(host.close(&path_uri(PROJECT_PROFILE)));
    let snapshot = host.snapshot();
    assert_eq!(
        config::config_definitions(
            &snapshot,
            &path_uri(PROJECT_PROFILE),
            caret_in(PROJECT_TEXT, reference, 0, "sigDefault")
        ),
        vec![location(
            PROJECT_PROFILE,
            value_span(PROJECT_TEXT, declaration, 0, "sigDefault")
        )],
        "closing left the overlay's answer behind"
    );
    assert_eq!(name_findings(&snapshot, PROJECT_PROFILE), Vec::new());
    // And the name the overlay alone ever spelled leaves with it. The closed
    // document's text has no `sigChosen` to point a caret into, so the stale
    // answer is looked for where it would have to live: the published index.
    // Its signing-config vocabulary is exactly what the disk text declares, in
    // declaration order — one withdrawn name and no half-rebuilt group.
    let surviving: Vec<String> = snapshot
        .config()
        .names
        .declarations(NameKind::SigningConfig, &NameScope::Project)
        .into_iter()
        .map(|declaration| declaration.value().to_string())
        .collect();
    assert_eq!(
        surviving,
        vec!["sigRelease".to_string(), "sigDefault".to_string()],
        "the overlay-only declaration survived the close"
    );
}

/// A reference's candidates are the names of its legal scope restricted by the
/// prefix it has typed — 引用限制合法作用域 plus 前缀过滤, — and the
/// typed value itself is one of those candidates, so the moment the buffer
/// spells `one` every scope member called `one*` is still on offer. With a
/// budget of two over three such members the answer must come back
/// `Truncated` with a `Degraded::Budget` record: a candidate set the budget
/// shortened, reported as complete, would tell the user they are seeing every
/// name in scope.
#[test]
fn every_module_name_budget_is_reported_not_silently_cut() {
    let module = |name: &str| NameModule {
        name: name.to_string(),
        root: PathBuf::from(format!("{ROOT}/{name}")),
    };
    let profile = |name: &str, target: &str| NameDocument {
        path: PathBuf::from(format!("{ROOT}/{name}/build-profile.json5")),
        text: format!(r#"{{ "targets": [ {{ "name": "{target}" }} ] }}"#),
    };
    // The typed value is `one`, and prefix filtering against it is the rule a
    // reference follows, so the three
    // modules below all declare a target that survives it: the union scope holds
    // three candidates under a budget of two. The point is not how many rows come
    // back, it is that the cut is *said*.
    let inputs = NameInputs {
        project_profile: Some(NameDocument {
            path: PathBuf::from(PROJECT_PROFILE),
            text: r#"{ "buildModeBinder": { "mappings": [ { "targetName": "one" } ] } }"#
                .to_string(),
        }),
        modules: vec![module("entry"), module("lib"), module("shared")],
        module_profiles: vec![
            profile("entry", "one"),
            profile("lib", "oneAlpha"),
            profile("shared", "oneBeta"),
        ],
        limits: NameLimits {
            max_candidates: 2,
            ..NameLimits::default()
        },
    };
    let index = build_name_index(&inputs);
    let document = ConfigDocument::parse_with_config_limits(
        inputs.project_profile.as_ref().unwrap().text.as_str(),
        ConfigDialect::Json5,
        &ConfigLimits::default(),
    );
    let scan = NameScan::scan(
        &document,
        ConfigRole::ProjectBuildProfile,
        Path::new(PROJECT_PROFILE),
        &index,
    );
    let reference = scan
        .references()
        .iter()
        .find(|reference| reference.field().name() == "buildModeBinder targetName")
        .expect("the mapping's target name");
    // The union scope really holds three candidates that survive the prefix —
    // otherwise the two rows below would be the whole answer, not a cut one.
    let union: Vec<String> = index
        .declarations(NameKind::ModuleTarget, &NameScope::EveryModule)
        .into_iter()
        .map(|declaration| declaration.value().to_string())
        .collect();
    assert_eq!(
        union,
        vec![
            "one".to_string(),
            "oneAlpha".to_string(),
            "oneBeta".to_string()
        ],
        "three candidates survive the typed prefix, so a two-row answer is a cut one"
    );
    let outcome = name_completion(&scan, &index, reference.content_range().start())
        .expect("a reference answer");
    assert_eq!(
        outcome
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect::<Vec<_>>(),
        vec!["one".to_string(), "oneAlpha".to_string()],
        "{:?}",
        labels_of(&outcome)
    );
    assert_eq!(outcome.completeness, CompletionCompleteness::Truncated);
    assert_eq!(
        outcome.degraded,
        vec![Degraded::Budget {
            what: "name candidates",
            limit: 2
        }]
    );
}

fn labels_of(outcome: &CompletionOutcome) -> Vec<String> {
    outcome
        .items
        .iter()
        .map(|item| format!("{} of {}", item.label, item.detail.as_deref().unwrap_or("")))
        .collect()
}

#[test]
fn escaped_name_declarations_and_references_share_decoded_identity() {
    use arkts_lsp::config_lang::{NamePosition, name_definitions, name_diagnostics};
    let path = PathBuf::from(PROJECT_PROFILE);
    let text = r#"{app:{signingConfigs:[{name:"sig\u0041"}],products:[{name:"default",signingConfig:"sigA"},{name:"second",signingConfig:"sig\x41"}]}}"#;
    let index = build_name_index(&NameInputs {
        project_profile: Some(NameDocument {
            path: path.clone(),
            text: text.into(),
        }),
        ..Default::default()
    });
    for (query_path, query_text, role) in [
        (path.clone(), text, ConfigRole::ProjectBuildProfile),
        (
            PathBuf::from(ENTRY_PROFILE),
            r#"{app:{products:[{name:"other",signingConfig:"sigA"}]}}"#,
            ConfigRole::ProjectBuildProfile,
        ),
    ] {
        let document = ConfigDocument::parse(query_text, ConfigDialect::Json5);
        let scan = NameScan::scan(&document, role, &query_path, &index);
        assert!(arkts_lsp::config_lang::name_diagnostics(&scan, &index).is_empty());
        for reference in scan
            .references()
            .iter()
            .filter(|r| r.position() == NamePosition::Reference)
        {
            assert_eq!(reference.value(), "sigA");
            let definitions = name_definitions(&scan, &index, reference.content_range().start());
            assert_eq!(definitions.len(), 1);
            assert_eq!(definitions[0].file(), path);
            assert_eq!(&text[definitions[0].range()], r"sig\u0041");
        }
    }
    let duplicate_text = text.replace(
        r#"{name:"sig\u0041"}"#,
        r#"{name:"sig\u0041"},{name:"sigA"}"#,
    );
    let document = ConfigDocument::parse(&duplicate_text, ConfigDialect::Json5);
    let scan = NameScan::scan(&document, ConfigRole::ProjectBuildProfile, &path, &index);
    assert_eq!(name_diagnostics(&scan, &index).len(), 2);
}

#[test]
fn declaration_budget_does_not_turn_missing_evidence_into_unknown() {
    use arkts_lsp::config_lang::{name_definitions, name_diagnostics, name_hover};
    let path = PathBuf::from(PROJECT_PROFILE);
    let text = r#"{app:{signingConfigs:[{name:"first"}],buildModeSet:[{name:"release"}]}}"#;
    let query_path = PathBuf::from(ENTRY_PROFILE);
    let document = ConfigDocument::parse(r#"{buildModeName:"release"}"#, ConfigDialect::Json5);
    for budget in [0, 1, 2] {
        let index = build_name_index(&NameInputs {
            project_profile: Some(NameDocument {
                path: path.clone(),
                text: text.into(),
            }),
            limits: NameLimits {
                max_declarations: budget,
                ..Default::default()
            },
            ..Default::default()
        });
        let scan = NameScan::scan(
            &document,
            ConfigRole::ModuleBuildProfile,
            &query_path,
            &index,
        );
        let offset = scan.references()[0].content_range().start();
        assert!(name_diagnostics(&scan, &index).is_empty());
        let hover = name_hover(&scan, &index, offset).unwrap();
        assert!(!hover.markdown.contains("unknown:"));
        let completion = name_completion(&scan, &index, offset).unwrap();
        if budget < 2 {
            assert!(hover.markdown.contains("not checked:"));
            assert_eq!(completion.completeness, CompletionCompleteness::Truncated);
            assert!(name_definitions(&scan, &index, offset).is_empty());
        } else {
            assert!(hover.markdown.contains("declaration:"));
            assert_eq!(completion.completeness, CompletionCompleteness::Complete);
            assert_eq!(name_definitions(&scan, &index, offset).len(), 1);
        }
        let unknown = ConfigDocument::parse(r#"{buildModeName:"missing"}"#, ConfigDialect::Json5);
        let scan = NameScan::scan(
            &unknown,
            ConfigRole::ModuleBuildProfile,
            &query_path,
            &index,
        );
        let diagnostics = name_diagnostics(&scan, &index);
        assert_eq!(diagnostics.len(), usize::from(budget == 2));
        if let Some(diagnostic) = diagnostics.first() {
            assert_eq!(diagnostic.code, "project-name-unknown");
            assert_eq!(
                diagnostic.severity,
                arkts_lsp::config_lang::DiagnosticSeverity::Error
            );
        }
    }
}

#[test]
fn decoded_name_completion_preserves_json5_string_validity() {
    let path = PathBuf::from(PROJECT_PROFILE);
    let text = r#"{app:{signingConfigs:[{name:"quote\"slash\\apostrophe'"}]}}"#;
    let index = build_name_index(&NameInputs {
        project_profile: Some(NameDocument {
            path,
            text: text.into(),
        }),
        ..Default::default()
    });
    for quote in ['\'', '"'] {
        let query =
            format!(r#"{{app:{{products:[{{name:"other",signingConfig:{quote}{quote}}}]}}}}"#);
        let document = ConfigDocument::parse(&query, ConfigDialect::Json5);
        let scan = NameScan::scan(
            &document,
            ConfigRole::ProjectBuildProfile,
            Path::new(ENTRY_PROFILE),
            &index,
        );
        let offset = scan
            .references()
            .iter()
            .find(|reference| {
                reference.position() == arkts_lsp::config_lang::NamePosition::Reference
            })
            .unwrap()
            .content_range()
            .start();
        let completion = name_completion(&scan, &index, offset).unwrap();
        assert_eq!(
            completion.items.len(),
            1,
            "index: {index:?}; scan: {scan:?}"
        );
        let candidate = &completion.items[0];
        let mut edited = query.clone();
        let range: std::ops::Range<usize> = candidate.replace.into();
        edited.replace_range(range, &candidate.insert_text);
        let value: serde_json::Value = json5::from_str(&edited).unwrap();
        assert_eq!(
            value["app"]["products"][0]["signingConfig"],
            candidate.label
        );
        assert_eq!(candidate.label, "quote\"slash\\apostrophe'");
    }
}

#[test]
fn unfinished_name_reference_keeps_prefix_completion_and_source_edit() {
    use arkts_lsp::config_lang::{NamePosition, name_diagnostics};
    let text = r#"{app:{signingConfigs:[{name:"sigA"}]}}"#;
    let index = build_name_index(&NameInputs {
        project_profile: Some(NameDocument {
            path: PathBuf::from(PROJECT_PROFILE),
            text: text.into(),
        }),
        ..Default::default()
    });
    for spelling in ["sig", r"sig\u0041", "sig\\"] {
        let query = format!(r#"{{app:{{products:[{{name:"default",signingConfig:"{spelling}"#);
        let document = ConfigDocument::parse(&query, ConfigDialect::Json5);
        let scan = NameScan::scan(
            &document,
            ConfigRole::ProjectBuildProfile,
            Path::new(ENTRY_PROFILE),
            &index,
        );
        let reference = scan
            .references()
            .iter()
            .find(|reference| reference.position() == NamePosition::Reference)
            .unwrap();
        let completion = name_completion(&scan, &index, reference.content_range().end()).unwrap();
        assert!(name_diagnostics(&scan, &index).is_empty());
        if spelling.ends_with('\\') {
            assert!(completion.items.is_empty());
            continue;
        }
        assert_eq!(completion.items.len(), 1, "{spelling}");
        assert_eq!(completion.items[0].label, "sigA");
        let range: std::ops::Range<usize> = completion.items[0].replace.into();
        assert_eq!(&query[range.clone()], spelling);
        let mut edited = query;
        edited.replace_range(range, &completion.items[0].insert_text);
        edited.push_str("\"}]}}");
        let value: serde_json::Value = json5::from_str(&edited).unwrap();
        assert_eq!(value["app"]["products"][0]["signingConfig"], "sigA");
        assert!(name_diagnostics(&scan, &index).is_empty());
    }
}
