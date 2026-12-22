//! Committed syntax and mixed-project baselines for HAPX.
//!
//! The tests are offline: they read the manifests, fixture bytes and baseline
//! JSON in this directory, run HAPX's parser/analysis queries over them, and
//! compare exact observable answers. The syntax baseline pins diagnostic rows
//! and module facts for every case, including clean cases. The mixed-project
//! baseline pins definitions, member completion names, hover type headlines and
//! diagnostics before and after editing the dependency file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::item_tree::{ExportSource, ImportedName, ItemTree};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::FsLoaderIo;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::diagnostics::document_diagnostics;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ParseConfig, ParseOutput, parse_with_config};
use arkts_lsp::text::{Document, LanguageKind, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::position_at;
use lsp_types::{
    CompletionItemKind, Diagnostic, HoverContents, Location, MarkupKind, NumberOrString, Position,
    Range,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SYNTAX_CASES: &str = include_str!("../reference/differential/syntax_cases.json");
const SYNTAX_BASELINE: &str = include_str!("../reference/differential/syntax_baseline.json");
const MIXED_CASES: &str = include_str!("../reference/differential/mixed_project_cases.json");
const MIXED_BASELINE: &str = include_str!("../reference/differential/mixed_project_baseline.json");

const MODEL_PATH: &str = "entry/src/main/ets/model.d.ts";
const BARREL_PATH: &str = "entry/src/main/ets/barrel.ts";
const PAGE_PATH: &str = "entry/src/main/ets/pages/Index.ets";
const NEGATIVE_PATH: &str = "entry/src/main/ets/pages/Negative.ets";

const MODEL_TEXT: &str =
    include_str!("../fixtures/differential/mixed-project/entry/src/main/ets/model.d.ts");
const BARREL_TEXT: &str =
    include_str!("../fixtures/differential/mixed-project/entry/src/main/ets/barrel.ts");
const PAGE_TEXT: &str =
    include_str!("../fixtures/differential/mixed-project/entry/src/main/ets/pages/Index.ets");
const NEGATIVE_TEXT: &str =
    include_str!("../fixtures/differential/mixed-project/entry/src/main/ets/pages/Negative.ets");
const MODEL_EDITED_TEXT: &str =
    include_str!("../fixtures/differential/mixed-project-edited/entry/src/main/ets/model.d.ts");

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).expect("valid committed JSON")
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn range_json(range: Range) -> Value {
    json!({
        "start": {"line": range.start.line, "character": range.start.character},
        "end": {"line": range.end.line, "character": range.end.character},
    })
}

fn syntax_cases() -> Vec<Value> {
    parse_json(SYNTAX_CASES)["cases"]
        .as_array()
        .expect("syntax cases")
        .clone()
}

fn case_text<'a>(case: &'a Value, field: &str) -> &'a str {
    case[field].as_str().expect(field)
}

fn parse_hapx_case(case: &Value) -> ParseOutput {
    let config = match case_text(case, "language") {
        "ts" | "d.ts" => ParseConfig::typescript(),
        "ets" | "ets-package" => ParseConfig::arkts(),
        other => panic!("unsupported HAPX test language {other}"),
    };
    parse_with_config(case_text(case, "source"), config)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ModuleFacts {
    requested: Vec<(String, bool, bool)>,
    imports: Vec<(String, String, String, bool)>,
    reexports: Vec<(String, String, String, bool)>,
    local_exports: Vec<String>,
    stars: Vec<(String, bool)>,
}

fn sorted<T: Ord>(mut values: Vec<T>) -> Vec<T> {
    values.sort();
    values
}

fn hapx_facts(output: &ParseOutput) -> ModuleFacts {
    let tree = ItemTree::lower(output);
    let mut requested = Vec::new();
    for clause in &tree.import_clauses {
        requested.push((clause.specifier.clone(), clause.type_only, true));
    }
    for clause in &tree.export_clauses {
        requested.push((clause.specifier.clone(), clause.type_only, false));
    }
    let imports = tree
        .imports
        .iter()
        .map(|binding| {
            let (imported, is_type) = match &binding.imported {
                ImportedName::Named { name, .. } => (
                    name.clone(),
                    !binding
                        .space
                        .contains(arkts_lsp::analysis::item_tree::SymbolSpaces::VALUE),
                ),
                ImportedName::Default => (
                    "default".to_string(),
                    !binding
                        .space
                        .contains(arkts_lsp::analysis::item_tree::SymbolSpaces::VALUE),
                ),
                ImportedName::Namespace => (
                    "*".to_string(),
                    !binding
                        .space
                        .contains(arkts_lsp::analysis::item_tree::SymbolSpaces::VALUE),
                ),
            };
            (
                binding.specifier.clone(),
                imported,
                binding.binding.clone(),
                is_type,
            )
        })
        .collect();
    let mut reexports = Vec::new();
    let mut local_exports = Vec::new();
    for entry in &tree.exports {
        match &entry.source {
            ExportSource::ReExport {
                specifier,
                imported,
                ..
            } => reexports.push((
                specifier.clone(),
                imported.clone(),
                entry.exported.clone(),
                entry.type_only,
            )),
            ExportSource::Star { specifier, .. } => reexports.push((
                specifier.clone(),
                "*".to_string(),
                entry.exported.clone(),
                entry.type_only,
            )),
            ExportSource::Local(_) => local_exports.push(entry.exported.clone()),
            ExportSource::DefaultReference(_) | ExportSource::Import(_) => {}
        }
    }
    let stars = tree
        .stars
        .iter()
        .map(|star| (star.specifier.clone(), star.type_only))
        .collect();
    ModuleFacts {
        requested: sorted(requested),
        imports: sorted(imports),
        reexports: sorted(reexports),
        local_exports: sorted(local_exports),
        stars: sorted(stars),
    }
}

fn hapx_diagnostic_rows(output: &ParseOutput) -> Vec<Value> {
    output
        .errors
        .iter()
        .map(|error| {
            json!({
                "kind": error
                    .kind
                    .map(|kind| format!("{kind:?}"))
                    .unwrap_or_else(|| "UnexpectedToken".to_string()),
                "start": u32::from(error.range.start()),
                "end": u32::from(error.range.end()),
                "message": error.message,
            })
        })
        .collect()
}

#[test]
fn syntax_case_manifest_is_polar_and_deterministic() {
    let manifest = parse_json(SYNTAX_CASES);
    assert_eq!(manifest["schemaVersion"], 1);
    assert_eq!(manifest["caseKind"], "syntax-module-facts");
    let cases = syntax_cases();
    assert_eq!(cases.len(), 16, "the syntax case count is pinned");
    let mut ids = std::collections::BTreeSet::new();
    let mut languages = std::collections::BTreeSet::new();
    let mut intents = std::collections::BTreeSet::new();
    for case in &cases {
        let id = case_text(case, "id");
        assert!(ids.insert(id), "duplicate syntax case {id}");
        languages.insert(case_text(case, "language"));
        intents.insert(case_text(case, "intent"));
        assert!(!case_text(case, "source").is_empty(), "{id}: source");
        assert!(case["category"].is_string(), "{id}: category");
        assert!(
            matches!(case["intent"].as_str(), Some("positive" | "negative")),
            "{id}: intent"
        );
    }
    assert_eq!(
        languages,
        ["d.ts", "ets", "ets-package", "ts"].into_iter().collect()
    );
    assert_eq!(intents, ["negative", "positive"].into_iter().collect());
}

#[test]
fn syntax_baseline_matches_hapx_parser() {
    let baseline = parse_json(SYNTAX_BASELINE);
    assert_eq!(baseline["schemaVersion"], 1);
    assert_eq!(
        baseline["caseManifestSha256"],
        sha256_hex(SYNTAX_CASES.as_bytes()),
        "the syntax baseline is bound to the exact case manifest bytes"
    );
    let cases = syntax_cases();
    let results = baseline["results"].as_array().expect("syntax results");
    assert_eq!(results.len(), cases.len(), "syntax result count");
    for case in &cases {
        let id = case_text(case, "id");
        let result = results
            .iter()
            .find(|result| result["id"] == id)
            .unwrap_or_else(|| panic!("{id}: missing baseline result"));
        assert_eq!(result["language"], case["language"], "{id}: language");
        let output = parse_hapx_case(case);
        assert_eq!(
            json!(hapx_diagnostic_rows(&output)),
            result["diagnostics"],
            "{id}: HAPX syntax diagnostic rows changed; update the baseline deliberately"
        );
        assert_eq!(
            serde_json::to_value(hapx_facts(&output)).expect("serialize module facts"),
            result["module"],
            "{id}: HAPX module facts changed; update the baseline deliberately"
        );
    }
}

fn text_of<'a>(phase_files: &'a BTreeMap<&str, &'a str>, path: &str) -> &'a str {
    phase_files
        .get(path)
        .unwrap_or_else(|| panic!("fixture text for {path}"))
}

fn query_offset(text: &str, needle: &str, occurrence: u64, delta: u64) -> usize {
    let mut from = 0usize;
    let mut found = 0usize;
    for _ in 0..=occurrence {
        let at = text[from..]
            .find(needle)
            .unwrap_or_else(|| panic!("query needle {needle:?} #{occurrence} present in {text:?}"));
        found = from + at;
        from = found + needle.len();
    }
    found + delta as usize
}

fn query_position(text: &str, query: &Value) -> Position {
    let offset = query_offset(
        text,
        query["needle"].as_str().expect("query needle"),
        query["occurrence"].as_u64().expect("query occurrence"),
        query["delta"].as_u64().unwrap_or(0),
    );
    position_at(text, offset)
}

fn relative_file_path(root: &Path, uri: &str) -> String {
    let path = uri_to_path(uri).expect("definition URI is a file URI");
    let relative = path
        .strip_prefix(root)
        .unwrap_or_else(|_| panic!("definition path {path:?} is inside the fixture root"));
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

struct MixedFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    host: AnalysisHost,
    model_path: PathBuf,
}

impl MixedFixture {
    fn new() -> MixedFixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let entry = root.join("entry");
        let source_root = entry.join("src/main/ets");
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: entry,
                source_root,
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: None,
                target: None,
            },
            issues: Vec::new(),
            config_digest: "differential-baseline".to_string(),
        });
        let sdk_root = root.join("sdk");
        for (relative, text) in [
            (
                "ets/global.d.ts",
                "declare const console: Console;\n\
                 declare interface Console { log(message: string): void; }\n\
                 declare const GlobalThing: number;\n",
            ),
            ("ets/component/text.d.ts", "declare const Text: number;\n"),
            (
                "ets/api/global/resource.d.ts",
                "declare const resource: number;\n",
            ),
            (
                "ets/lib.d.ts",
                "interface Array<T> {}\ninterface Promise<T> {}\ninterface Map<K,V> {}\n\
                 interface Object {}\ninterface Date {}\ninterface Function {}\n\
                 interface Uint8Array {}\ndeclare var Map: Object;\n\
                 declare var Date: Object;\n",
            ),
        ] {
            let path = sdk_root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("sdk directory");
            }
            std::fs::write(&path, text).expect("sdk file");
        }
        let sdk = Arc::new(SdkModel::load(&FsLoaderIo, sdk_root));
        assert!(
            sdk.ambient_index().discovery().candidates > 0 && sdk.ambient_index().is_complete(),
            "the mixed fixture has an observed, complete ambient SDK surface: {:?}",
            sdk.ambient_index().discovery()
        );
        let mut host = AnalysisHost::with_loader_io(project, sdk, Arc::new(FsLoaderIo));
        for (relative, text) in [
            (MODEL_PATH, MODEL_TEXT),
            (BARREL_PATH, BARREL_TEXT),
            (PAGE_PATH, PAGE_TEXT),
            (NEGATIVE_PATH, NEGATIVE_TEXT),
        ] {
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture directory");
            }
            std::fs::write(&path, text).expect("fixture file");
        }
        let page_path = root.join(PAGE_PATH);
        let page_uri = path_to_uri(&page_path);
        host.open(Document::from_path(
            page_uri.clone(),
            &page_path,
            1,
            PAGE_TEXT,
        ));
        let negative_path = root.join(NEGATIVE_PATH);
        let negative_uri = path_to_uri(&negative_path);
        host.open(Document::from_path(
            negative_uri.clone(),
            &negative_path,
            1,
            NEGATIVE_TEXT,
        ));
        host.preload_project();
        assert!(
            host.project_inputs_complete(),
            "the mixed fixture project is fully enumerated: {:?}",
            host.input_completeness()
        );
        MixedFixture {
            _temp: temp,
            root: root.clone(),
            host,
            model_path: root.join(MODEL_PATH),
        }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn uri_for(&self, relative: &str) -> String {
        path_to_uri(&self.root.join(relative))
    }

    fn edit_dependency(&mut self) {
        std::fs::write(&self.model_path, MODEL_EDITED_TEXT).expect("write edited dependency");
        let _ = self.host.apply_watched_changes(&[WatchedChange::new(
            self.model_path.clone(),
            WatchedChangeKind::Changed,
        )]);
        assert!(
            self.host.project_inputs_complete(),
            "the edited fixture remains fully enumerated"
        );
    }
}

fn diagnostic_rows(diagnostics: &[Diagnostic]) -> Vec<Value> {
    let mut rows: Vec<Value> = diagnostics
        .iter()
        .map(|diagnostic| {
            let code = match &diagnostic.code {
                Some(NumberOrString::Number(code)) => u32::try_from(*code).expect("positive code"),
                other => panic!("expected numeric diagnostic code, got {other:?}"),
            };
            json!({
                "code": code,
                "start": {
                    "line": diagnostic.range.start.line,
                    "character": diagnostic.range.start.character,
                },
                "end": {
                    "line": diagnostic.range.end.line,
                    "character": diagnostic.range.end.character,
                },
            })
        })
        .collect();
    rows.sort_by_key(|row| {
        (
            row["code"].as_u64(),
            row["start"]["line"].as_u64(),
            row["start"]["character"].as_u64(),
            row["end"]["line"].as_u64(),
            row["end"]["character"].as_u64(),
        )
    });
    rows
}

fn member_completion_names(items: &[lsp_types::CompletionItem]) -> Vec<String> {
    let mut names: Vec<String> = items
        .iter()
        .filter(|item| {
            matches!(
                item.kind,
                Some(
                    CompletionItemKind::PROPERTY
                        | CompletionItemKind::FIELD
                        | CompletionItemKind::METHOD
                )
            )
        })
        .map(|item| {
            let end = item.label.find([':', '(', '<']).unwrap_or(item.label.len());
            item.label[..end].trim_end_matches('?').to_string()
        })
        .collect();
    names.sort();
    names
}

fn hover_value(snapshot: &AnalysisSnapshot, uri: &str, position: Position) -> String {
    let hovered = hover(snapshot, uri, position).expect("hover answers");
    let HoverContents::Markup(markup) = hovered.contents else {
        panic!("hover uses markdown contents");
    };
    assert_eq!(markup.kind, MarkupKind::Markdown);
    markup.value
}

fn hover_type_line(hover: &str) -> &str {
    let body = hover
        .strip_prefix("```ets\n")
        .expect("hover opens with an ets fence");
    let headline = body.lines().next().expect("hover has a headline");
    let (_, type_text) = headline
        .rsplit_once(": ")
        .unwrap_or_else(|| panic!("hover headline carries a type: {headline}"));
    type_text
}

fn phase_observations(
    fixture: &MixedFixture,
    snapshot: &AnalysisSnapshot,
    cases: &Value,
    phase_files: &BTreeMap<&str, &str>,
) -> Value {
    let mut diagnostics = serde_json::Map::new();
    for file in [PAGE_PATH, NEGATIVE_PATH] {
        let uri = fixture.uri_for(file);
        let (_id, observed) = document_diagnostics(snapshot, &uri, None);
        diagnostics.insert(file.to_string(), json!(diagnostic_rows(&observed)));
    }
    let mut definitions_by_query = serde_json::Map::new();
    let mut completions_by_query = serde_json::Map::new();
    let mut types_by_query = serde_json::Map::new();
    for query in cases["queries"].as_array().expect("queries") {
        let id = query["id"].as_str().expect("query id");
        let kind = query["kind"].as_str().expect("query kind");
        let file = query["file"].as_str().expect("query file");
        let text = text_of(phase_files, file);
        let uri = fixture.uri_for(file);
        if kind == "definition" {
            let position = query_position(text, query);
            let mut observed: Vec<Value> = definitions(snapshot, &uri, position)
                .into_iter()
                .map(|location: Location| {
                    json!({
                        "file": relative_file_path(&fixture.root, location.uri.as_str()),
                        "range": range_json(location.range),
                    })
                })
                .collect();
            observed.sort_by(|left, right| {
                left["file"]
                    .as_str()
                    .cmp(&right["file"].as_str())
                    .then(left["range"].to_string().cmp(&right["range"].to_string()))
            });
            definitions_by_query.insert(id.to_string(), json!(observed));
        } else if kind == "completion" {
            let position = query_position(text, query);
            completions_by_query.insert(
                id.to_string(),
                json!(member_completion_names(&completion(
                    snapshot, &uri, position
                ))),
            );
        } else if kind == "type" {
            let expression = query["expression"].as_str().expect("type expression");
            let position = position_at(text, query_offset(text, expression, 0, 0));
            let observed = hover_value(snapshot, &uri, position);
            types_by_query.insert(id.to_string(), json!(hover_type_line(&observed)));
        }
    }
    json!({
        "diagnostics": diagnostics,
        "definitions": definitions_by_query,
        "completions": completions_by_query,
        "types": types_by_query,
    })
}

fn assert_phase_matches_baseline(
    fixture: &MixedFixture,
    snapshot: &AnalysisSnapshot,
    expected: &Value,
    cases: &Value,
    phase_files: &BTreeMap<&str, &str>,
) {
    let observed = phase_observations(fixture, snapshot, cases, phase_files);
    for file in [PAGE_PATH, NEGATIVE_PATH] {
        assert_eq!(
            observed["diagnostics"][file], expected["diagnostics"][file],
            "diagnostic rows for {file}"
        );
    }
    for query in cases["queries"].as_array().expect("queries") {
        let id = query["id"].as_str().expect("query id");
        let kind = query["kind"].as_str().expect("query kind");
        match kind {
            "definition" => assert_eq!(
                observed["definitions"][id], expected["definitions"][id],
                "definition URI/range for {id}"
            ),
            "completion" => assert_eq!(
                observed["completions"][id], expected["completions"][id],
                "member completion for {id}"
            ),
            "type" => assert_eq!(
                observed["types"][id], expected["types"][id],
                "hover type for {id}"
            ),
            other => panic!("unsupported query kind {other}"),
        }
    }
}

#[test]
fn mixed_project_baseline_is_bound_to_committed_fixtures() {
    let cases = parse_json(MIXED_CASES);
    let baseline = parse_json(MIXED_BASELINE);
    assert_eq!(cases["schemaVersion"], 1);
    assert_eq!(cases["caseKind"], "mixed-project");
    assert_eq!(baseline["schemaVersion"], 1);
    assert_eq!(
        baseline["caseManifestSha256"],
        sha256_hex(MIXED_CASES.as_bytes()),
        "the mixed baseline is bound to the exact case manifest bytes"
    );
    let hashes = baseline["fixtureSha256"]
        .as_object()
        .expect("fixtureSha256");
    for (fixture, text) in [
        (
            "tests/fixtures/differential/mixed-project/entry/src/main/ets/model.d.ts",
            MODEL_TEXT,
        ),
        (
            "tests/fixtures/differential/mixed-project/entry/src/main/ets/barrel.ts",
            BARREL_TEXT,
        ),
        (
            "tests/fixtures/differential/mixed-project/entry/src/main/ets/pages/Index.ets",
            PAGE_TEXT,
        ),
        (
            "tests/fixtures/differential/mixed-project/entry/src/main/ets/pages/Negative.ets",
            NEGATIVE_TEXT,
        ),
        (
            "tests/fixtures/differential/mixed-project-edited/entry/src/main/ets/model.d.ts",
            MODEL_EDITED_TEXT,
        ),
    ] {
        assert_eq!(
            hashes[fixture],
            sha256_hex(text.as_bytes()),
            "baseline fixture hash: {fixture}"
        );
    }
    assert_eq!(
        baseline["results"]["initial"]["completions"]["completion-sample-member"],
        json!(["label", "value"])
    );
    assert_eq!(
        baseline["results"]["edited"]["completions"]["completion-sample-member"],
        json!(["label", "tag", "value"])
    );
    assert_eq!(
        baseline["results"]["initial"]["types"]["type-sample-label"],
        "string"
    );
    assert_ne!(
        baseline["results"]["initial"], baseline["results"]["edited"],
        "the edited dependency changes observations"
    );
}

#[test]
fn mixed_project_syntax_binds_type_only_reexports_and_aliases() {
    let page = parse_with_config(PAGE_TEXT, ParseConfig::arkts());
    assert!(page.errors.is_empty(), "page syntax: {:?}", page.errors);
    let barrel = parse_with_config(BARREL_TEXT, ParseConfig::typescript());
    assert!(
        barrel.errors.is_empty(),
        "barrel syntax: {:?}",
        barrel.errors
    );
    let model = parse_with_config(MODEL_TEXT, ParseConfig::typescript());
    assert!(model.errors.is_empty(), "model syntax: {:?}", model.errors);

    let page_tree = ItemTree::lower(&page);
    let page_imports: Vec<(String, String, String, bool)> = page_tree
        .imports
        .iter()
        .map(|binding| {
            let imported = match &binding.imported {
                ImportedName::Named { name, .. } => name.clone(),
                ImportedName::Default => "default".to_string(),
                ImportedName::Namespace => "*".to_string(),
            };
            (
                binding.binding.clone(),
                imported,
                binding.specifier.clone(),
                !binding.introduces_value(),
            )
        })
        .collect();
    assert_eq!(
        page_imports,
        vec![
            (
                "Box".to_string(),
                "Box".to_string(),
                "../barrel".to_string(),
                true
            ),
            (
                "Container".to_string(),
                "Container".to_string(),
                "../barrel".to_string(),
                true,
            ),
            (
                "Page".to_string(),
                "Page".to_string(),
                "../barrel".to_string(),
                true
            ),
            (
                "box".to_string(),
                "box".to_string(),
                "../barrel".to_string(),
                false
            ),
            (
                "page".to_string(),
                "page".to_string(),
                "../barrel".to_string(),
                false
            ),
        ],
        "page import bindings keep the type-only/value spaces and specifier"
    );

    let barrel_tree = ItemTree::lower(&barrel);
    let barrel_exports: Vec<(String, String, String, bool)> = barrel_tree
        .exports
        .iter()
        .map(|entry| {
            let (specifier, imported) = match &entry.source {
                ExportSource::ReExport {
                    specifier,
                    imported,
                    ..
                } => (specifier.clone(), imported.clone()),
                other => panic!("barrel export {} is a re-export: {other:?}", entry.exported),
            };
            (entry.exported.clone(), imported, specifier, entry.type_only)
        })
        .collect();
    assert_eq!(
        barrel_exports,
        vec![
            (
                "Box".to_string(),
                "Box".to_string(),
                "./model".to_string(),
                true
            ),
            (
                "Page".to_string(),
                "Page".to_string(),
                "./model".to_string(),
                true
            ),
            (
                "Maybe".to_string(),
                "Maybe".to_string(),
                "./model".to_string(),
                true
            ),
            (
                "Container".to_string(),
                "Box".to_string(),
                "./model".to_string(),
                true
            ),
            (
                "box".to_string(),
                "box".to_string(),
                "./model".to_string(),
                false
            ),
            (
                "page".to_string(),
                "page".to_string(),
                "./model".to_string(),
                false
            ),
        ],
        "the barrel distinguishes type-only re-exports from value re-exports and preserves the alias"
    );
    assert!(barrel_tree.stars.is_empty());

    let model_tree = ItemTree::lower(&model);
    let exported: Vec<&str> = model_tree
        .exports
        .iter()
        .map(|entry| entry.exported.as_str())
        .collect();
    assert_eq!(exported, vec!["Box", "Page", "box", "page", "Maybe"]);
}

#[test]
fn mixed_project_observations_match_baseline_and_refresh_after_edit() {
    let cases = parse_json(MIXED_CASES);
    let baseline = parse_json(MIXED_BASELINE);
    let mut fixture = MixedFixture::new();
    let initial_files: BTreeMap<&str, &str> = BTreeMap::from([
        (MODEL_PATH, MODEL_TEXT),
        (BARREL_PATH, BARREL_TEXT),
        (PAGE_PATH, PAGE_TEXT),
        (NEGATIVE_PATH, NEGATIVE_TEXT),
    ]);
    let initial_snapshot = fixture.snapshot();
    assert_phase_matches_baseline(
        &fixture,
        &initial_snapshot,
        &baseline["results"]["initial"],
        &cases,
        &initial_files,
    );

    fixture.edit_dependency();
    let edited_files: BTreeMap<&str, &str> = BTreeMap::from([
        (MODEL_PATH, MODEL_EDITED_TEXT),
        (BARREL_PATH, BARREL_TEXT),
        (PAGE_PATH, PAGE_TEXT),
        (NEGATIVE_PATH, NEGATIVE_TEXT),
    ]);
    let edited_snapshot = fixture.snapshot();
    assert_phase_matches_baseline(
        &fixture,
        &edited_snapshot,
        &baseline["results"]["edited"],
        &cases,
        &edited_files,
    );
    assert_phase_matches_baseline(
        &fixture,
        &initial_snapshot,
        &baseline["results"]["initial"],
        &cases,
        &initial_files,
    );
}
