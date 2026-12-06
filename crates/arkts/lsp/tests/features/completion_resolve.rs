//! `completionItem/resolve` contract over the cross-file completion items
//! (gap plan task N6-a; design §15 M2 "completion/completion resolve").
//!
//! The lazy half of the completion contract: `textDocument/completion`
//! returns cross-file candidates carrying a `CompletionItem.data` envelope
//! that names the candidate (requesting document, candidate file, name,
//! origin, and the informational module-specifier note), and
//! `completionItem/resolve` re-derives `documentation`/`detail` for the
//! candidate from the *current* snapshot. Every other field of the item
//! belongs to the client and is returned untouched.
//!
//! Coverage per the repository test contract:
//! * success — the exact data schema, documentation/detail re-derivation
//!   (including a re-export whose declaration lives in a third file), the
//!   "never less complete than the inline item" guarantee, determinism, and
//!   idempotence;
//! * boundary — items without data, malformed/unknown data, invalid URIs, a
//!   document that is not open, an unknown origin, and a missing name;
//! * failure — the requesting document was closed, the candidate file
//!   disappeared, the name is no longer exported, the candidate is no longer
//!   reachable, and hostile data values never panic;
//! * recovery — repeated resolve returns identical results and a stale
//!   envelope never produces stale documentation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::completion::{completion, resolve};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::position_at;
use lsp_types::{CompletionItem, CompletionItemKind, Documentation};
use serde_json::{Value, json};

// ---------------------------------------------------------------- fixture

/// A temporary project with explicit modules, written and opened
/// hermetically (the `crossfile_completion.rs` convention): no manifest
/// discovery, so the fixture needs no manifests at all. Closed dependencies
/// are invisible to the frozen query graph until a load publishes them
/// ([`Project::publish`](Project::publish)).
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new(modules: &[ModuleSpec]) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let models: Vec<ModuleModel> = modules
            .iter()
            .map(|spec| ModuleModel {
                name: spec.name.to_string(),
                root: root.join(spec.dir),
                source_root: root.join(spec.source_root),
                language: arkts_lsp::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: spec.oh_modules.iter().map(|rel| root.join(rel)).collect(),
                sdk: None,
            })
            .collect();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: models,
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "completion-resolve".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Write `rel` under the project root and open it as a document.
    fn open(&mut self, rel: &str, text: &str) -> String {
        self.write(rel, text);
        let path = self.root().join(rel);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Write `rel` under the project root without opening it: a closed
    /// dependency.
    fn write(&self, rel: &str, text: &str) {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
    }

    /// The absolute path of `rel`: the spelling `load_reachable` seeds take.
    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.root()
            .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    /// Publish the import closure reachable from `seeds`, exactly as the
    /// production server's `initialize` does for the request it serves.
    ///
    /// The query-phase module graph reads only the open documents and the
    /// frozen inputs a load already published — it has no provider seam at all
    /// — so a *closed* dependency is invisible to `completion`/`resolve` until
    /// it is published. `load_reachable` is the bounded, closure-only
    /// publication that does not claim the whole project is loaded.
    fn publish(&mut self, seeds: &[&str]) {
        let paths: Vec<std::path::PathBuf> = seeds.iter().map(|rel| self.path(rel)).collect();
        self.host.load_reachable(&paths);
    }

    /// Reload the whole project (the manifest-publishing load), as the
    /// server's `initialize` does.
    fn preload(&mut self) {
        self.host.preload_project();
    }

    /// Overwrite an already opened file with an LSP full change.
    fn rewrite(&mut self, rel: &str, text: &str) -> String {
        self.write(rel, text);
        let uri = path_to_uri(&self.root().join(rel));
        let version = self
            .host
            .document(&uri)
            .map(|state| state.doc.version() + 1)
            .unwrap_or(1);
        self.host
            .change(
                &uri,
                version,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            )
            .expect("apply change");
        uri
    }

    /// Close an open document (the client went away).
    fn close(&mut self, rel: &str) {
        let uri = path_to_uri(&self.root().join(rel));
        self.host.close(&uri);
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

struct ModuleSpec {
    name: &'static str,
    dir: &'static str,
    source_root: &'static str,
    oh_modules: Vec<&'static str>,
}

impl ModuleSpec {
    fn module(name: &'static str, dir: &'static str) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
            oh_modules: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------- sources

const MAIN: &str = "import { anchor } from './helpers';\nconst probe = hel";
const HELPERS: &str = concat!(
    "export const anchor = 0;\n",
    "export function helper(): number {\n",
    "  return 1;\n",
    "}\n",
    "export class Builder {\n",
    "  build(): void {}\n",
    "}\n",
);

/// A re-export: the candidate is reached through `./bar`, but the
/// declaration (and its signature) lives in `./helpers`.
const MAIN_REEXPORT: &str = "import { anchor } from './bar';\nconst probe = hel";
const BAR: &str = "export { helper } from './helpers';\n";

const MAIN_REL: &str = "entry/src/main/ets/pages/main.ets";
const HELPERS_REL: &str = "entry/src/main/ets/pages/helpers.ets";
const BAR_REL: &str = "entry/src/main/ets/pages/bar.ets";

// ---------------------------------------------------------------- helpers

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first (`helper(): number`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}

/// The single completion item whose label names the declaration `label`.
fn item_named<'a>(items: &'a [CompletionItem], label: &str) -> &'a CompletionItem {
    let matches: Vec<&CompletionItem> = items
        .iter()
        .filter(|item| label_head(&item.label) == label)
        .collect();
    assert_eq!(matches.len(), 1, "exactly one item labelled {label}");
    matches[0]
}

/// The plaintext documentation of an item.
fn documentation(item: &CompletionItem) -> String {
    match item.documentation.as_ref() {
        Some(Documentation::String(note)) => note.clone(),
        other => panic!("expected string documentation, got {other:?}"),
    }
}

/// The data envelope of an item as a JSON object.
fn data_of(item: &CompletionItem) -> serde_json::Map<String, Value> {
    item.data
        .as_ref()
        .expect("cross-file items carry data")
        .as_object()
        .expect("data is a JSON object")
        .clone()
}

/// An item carrying `data` (and nothing else), for malformed-data cases.
fn item_with_data(data: Value) -> CompletionItem {
    CompletionItem {
        label: "helper".to_string(),
        data: Some(data),
        ..CompletionItem::default()
    }
}

// divergence: same signature as arkts_lsp_test_support::coords::position_at_end, but the body means something the shared one must not.
/// LSP position at the end of the source (the caret after the trailing
/// identifier the fixture ends with).
fn position_at_end(source: &str) -> lsp_types::Position {
    position_at(source, source.len())
}

/// The completed cross-file item labelled `helper` for `MAIN` over the
/// `HELPERS` dependency, plus its snapshot.
fn helpers_fixture() -> (Project, AnalysisSnapshot, String, CompletionItem) {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open(MAIN_REL, MAIN);
    project.write(HELPERS_REL, HELPERS);
    // The candidate lives in a closed dependency: publish the `./helpers`
    // closure so the frozen snapshot offers it at all.
    project.publish(&[MAIN_REL]);
    let snapshot = project.snapshot();
    let items = completion(&snapshot, &main, position_at_end(MAIN));
    let helper = item_named(&items, "helper").clone();
    (project, snapshot, main, helper)
}

// ---------------------------------------------------------------------------
// Success: the data schema and lazy documentation/detail re-derivation
// ---------------------------------------------------------------------------

#[test]
fn import_items_carry_the_documented_data_envelope() {
    let (mut project, snapshot, main, helper) = helpers_fixture();

    // The eager fields are computed without resolve: the declaration's kind,
    // its short signature, and the source note. The import edit itself is also
    // eager — resolve never carries it.
    assert_eq!(helper.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(
        helper.detail.as_deref(),
        Some("export function helper(): number")
    );
    assert_eq!(documentation(&helper), "from './helpers'");
    assert_eq!(
        helper
            .label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("from './helpers'"),
        "the label details name the source module"
    );
    assert!(
        helper.text_edit.is_some() && helper.additional_text_edits.is_some(),
        "the complete edit is in the initial answer, not deferred to resolve"
    );

    // The data envelope is the documented schema, version 2: POD only.
    let data = data_of(&helper);
    let keys: BTreeSet<&str> = data.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "schema",
            "version",
            "origin",
            "uri",
            "specifier",
            "target",
            "module",
            "config",
            "exported",
            "local",
            "form",
            "declaration",
        ]),
        "the data schema is locked"
    );
    assert_eq!(data["schema"], json!("arkts-lsp/completion-item"));
    assert_eq!(data["version"], json!(3));
    assert_eq!(data["origin"], json!("import"));
    assert_eq!(data["uri"], json!(main));
    assert_eq!(data["specifier"], json!("./helpers"));
    assert_eq!(data["exported"], json!("helper"));
    assert_eq!(data["local"], json!("helper"));
    assert_eq!(data["form"], json!("named"));
    assert_eq!(
        data["target"],
        json!(project.path(HELPERS_REL).display().to_string())
    );
    assert_eq!(data["module"], json!("entry"));
    assert_eq!(
        data["config"],
        json!(
            snapshot
                .dependency_plan()
                .active_config("entry")
                .expect("the entry module has a served configuration")
                .id
                .as_str()
        )
    );
    let declaration = data["declaration"].as_object().expect("declaration object");
    assert_eq!(
        declaration["path"],
        json!(project.path(HELPERS_REL).display().to_string()),
        "the declaration site is the declaring file"
    );
    assert!(
        declaration["start"].is_number() && declaration["end"].is_number(),
        "the declaration identity carries its name span: {declaration:?}"
    );
    assert!(
        !keys.contains("documentation") && !keys.contains("detail"),
        "documentation is computed on resolve, never smuggled through data"
    );

    // Items that resolve nothing lazily carry no data: the auto-import items
    // are the only ones that defer anything.
    let items = completion(&snapshot, &main, position_at_end(MAIN));
    assert_eq!(
        items.iter().filter(|item| item.data.is_some()).count(),
        1,
        "only import candidates defer work to resolve"
    );

    // Eager items — the scope symbols, the import binding, and the keywords
    // of the same document — carry no envelope at all.
    let eager_source = "import { anchor } from './helpers';\nconst probe = 1;\n";
    let eager_uri = project.rewrite(MAIN_REL, eager_source);
    let eager = completion(
        &project.snapshot(),
        &eager_uri,
        position_at_end(eager_source),
    );
    assert!(item_named(&eager, "probe").data.is_none());
    assert!(item_named(&eager, "anchor").data.is_none());
    assert!(item_named(&eager, "const").data.is_none());
    assert!(eager.iter().all(|item| item.data.is_none()));
}

#[test]
fn resolve_fills_documentation_and_detail_from_the_current_snapshot() {
    let (_project, snapshot, main, helper) = helpers_fixture();

    // A client may show an item without the eagerly computed fields; resolve
    // re-derives both from the current snapshot.
    let stripped = CompletionItem {
        documentation: None,
        detail: None,
        ..helper.clone()
    };
    let resolved = resolve(&snapshot, stripped.clone());
    assert_eq!(resolved.label, helper.label, "the label is the client's");
    assert_eq!(resolved.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(
        resolved.detail.as_deref(),
        Some("export function helper(): number")
    );
    assert!(
        documentation(&resolved).starts_with("from './helpers'"),
        "got {:?}",
        documentation(&resolved)
    );
    assert!(documentation(&resolved).contains("Declared in"));
    assert_eq!(resolved.data, helper.data, "the envelope survives resolve");
    assert_eq!(
        resolved.text_edit, helper.text_edit,
        "resolve keeps the edit the initial answer carried"
    );
    assert_eq!(resolved.additional_text_edits, helper.additional_text_edits);

    // Resolving the item as returned by completion keeps every eager field
    // equal (never less complete) and enriches the detail with the
    // declaration signature.
    let inline = resolve(&snapshot, helper.clone());
    assert_eq!(inline.kind, helper.kind);
    assert_eq!(inline.label, helper.label);
    assert_eq!(
        inline.detail.as_deref(),
        Some("export function helper(): number")
    );

    // The envelope still names the requesting document.
    assert_eq!(data_of(&resolved)["uri"], json!(main));
}

#[test]
fn a_re_exported_candidate_resolves_to_its_declaring_signature() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open(MAIN_REL, MAIN_REEXPORT);
    project.write(BAR_REL, BAR);
    project.write(HELPERS_REL, HELPERS);
    // The closure walk follows `./bar` to its `./helpers` re-export, so both
    // the candidate file and its declaring file are published.
    project.publish(&[MAIN_REL]);
    let snapshot = project.snapshot();

    let items = completion(&snapshot, &main, position_at_end(MAIN_REEXPORT));
    // Both reachable modules publish `helper` — the barrel that re-exports it
    // and the file that declares it — so both candidates are offered and the
    // test picks the barrel's, which is the one the fixture is about.
    assert_eq!(
        items
            .iter()
            .filter(|item| label_head(&item.label) == "helper")
            .count(),
        2,
        "a name published by two modules is offered once per module"
    );
    let helper = items
        .iter()
        .find(|item| {
            label_head(&item.label) == "helper" && documentation(item).starts_with("from './bar'")
        })
        .expect("the barrel's candidate")
        .clone();
    assert_eq!(documentation(&helper), "from './bar'");
    let data = data_of(&helper);
    assert_eq!(
        data["target"],
        json!(project.path(BAR_REL).display().to_string())
    );
    assert_eq!(data["specifier"], json!("./bar"));
    let declaration = data["declaration"].as_object().expect("declaration object");
    assert_eq!(
        declaration["path"],
        json!(project.path(HELPERS_REL).display().to_string()),
        "the declaration identity points through the re-export"
    );

    let resolved = resolve(&snapshot, helper);
    assert!(
        documentation(&resolved).starts_with("from './bar'"),
        "the note names the module the user imports from"
    );
    assert!(
        documentation(&resolved).contains(&project.path(HELPERS_REL).display().to_string()),
        "the documentation names the declaring file"
    );
    assert_eq!(
        resolved.detail.as_deref(),
        Some("export function helper(): number"),
        "the signature comes from the declaring file, not the re-exporting one"
    );
}

/// **, end to end.** The candidate list and the lazy half must agree
/// at the duplicate-row boundary of the type-only narrowing. The catalog
/// publishes `box` through the later ordinary row (the earlier `export type`
/// row is narrowed to nothing over a value-only declaration), so the import
/// candidate is offered — and `completionItem/resolve` must describe that same
/// row, not return the item untouched for a name the build already served.
#[test]
fn resolve_describes_the_row_the_catalog_published_past_a_narrowed_one() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = "import { anchor } from './barrel';\nconst probe = box";
    let barrel = "export const anchor = 1;\n\
                  class Box { build(): void {} }\n\
                  const box = new Box();\n\
                  export type { box };\n\
                  export { box };\n";
    let main = project.open(MAIN_REL, page);
    project.open(BAR_REL, barrel);
    project.publish(&[MAIN_REL]);
    let snapshot = project.snapshot();

    // The build's own answer, which the candidate list is derived from: the
    // later ordinary row, never the narrowed one.
    let catalog = snapshot.import_catalog();
    let published = catalog
        .modules()
        .iter()
        .find(|module| module.target == project.path(BAR_REL))
        .and_then(|module| {
            module
                .exports
                .iter()
                .find(|export| export.exported_name == "box")
        })
        .expect("the catalog publishes `box` through the later row");
    assert!(!published.form.is_type_only());

    let items = completion(&snapshot, &main, position_at_end(page));
    let candidate = item_named(&items, "box").clone();
    let resolved = resolve(&snapshot, candidate.clone());
    assert!(
        documentation(&resolved).contains("Declared in"),
        "resolve must describe the candidate the catalog published: {resolved:?}"
    );
    assert_eq!(
        data_of(&resolved)["declaration"]["start"],
        json!(u32::from(published.declaration.name_range.start())),
        "and it must name the declaration site the build published"
    );
}

#[test]
fn resolve_is_deterministic_and_idempotent() {
    let (_project, snapshot, _main, helper) = helpers_fixture();

    let first = resolve(&snapshot, helper.clone());
    let second = resolve(&snapshot, helper.clone());
    assert_eq!(first, second, "repeated resolve is byte-identical");
    let again = resolve(&snapshot, first.clone());
    assert_eq!(again, first, "resolving a resolved item changes nothing");
}

#[test]
fn resolve_never_trusts_the_envelope_specifier_or_the_client_documentation() {
    let (_project, snapshot, _main, helper) = helpers_fixture();

    // A client may rewrite the item's own display fields: resolve recomputes
    // them from the snapshot, so the tampered ones never survive.
    let mut tampered = helper.clone();
    tampered.documentation = Some(Documentation::String("from './evil'".to_string()));
    tampered.detail = Some("evil".to_string());
    let resolved = resolve(&snapshot, tampered);
    assert!(
        documentation(&resolved).starts_with("from './helpers'"),
        "documentation is recomputed from the current snapshot"
    );
    assert_eq!(
        resolved.detail.as_deref(),
        Some("export function helper(): number")
    );

    // A tampered *envelope* is a different statement: the specifier no longer
    // resolves to the module the envelope names, so resolve refuses the whole
    // envelope and returns the item exactly as received.
    let mut retargeted = helper.clone();
    retargeted.data.as_mut().expect("data")["specifier"] = json!("./evil");
    assert_eq!(resolve(&snapshot, retargeted.clone()), retargeted);
}

// ---------------------------------------------------------------------------
// Boundary: no data, malformed data, unknown schema, invalid URIs
// ---------------------------------------------------------------------------

#[test]
fn items_without_data_are_returned_unchanged() {
    let (mut project, _snapshot, _main, _helper) = helpers_fixture();
    const EAGER: &str = "import { anchor } from './helpers';\nconst probe = 1;\n";
    let uri = project.rewrite(MAIN_REL, EAGER);
    let snapshot = project.snapshot();
    let items = completion(&snapshot, &uri, position_at_end(EAGER));

    // A scope symbol, an import binding, and a keyword: eager items, no
    // envelope, and resolve returns them untouched.
    for label in ["probe", "anchor", "const"] {
        let item = item_named(&items, label).clone();
        assert!(item.data.is_none(), "{label} carries no data");
        assert_eq!(resolve(&snapshot, item.clone()), item);
    }
    // An item that never came from this server (no data at all).
    let invented = CompletionItem {
        label: "helper".to_string(),
        kind: Some(CompletionItemKind::FUNCTION),
        ..CompletionItem::default()
    };
    assert_eq!(resolve(&snapshot, invented.clone()), invented);
}

#[test]
fn malformed_and_unknown_data_returns_the_item_unchanged() {
    let (_project, snapshot, main, helper) = helpers_fixture();
    let base = helper.data.clone().expect("data");
    let module = json!(base["module"].clone());
    let target = json!(base["target"].clone());
    let config = json!(base["config"].clone());
    let declaration = base["declaration"].clone();

    let valid = |version: Value, origin: &str| {
        json!({
            "schema": "arkts-lsp/completion-item",
            "version": version,
            "origin": origin,
            "uri": main,
            "specifier": "./helpers",
            "target": target,
            "module": module,
            "config": config,
            "exported": "helper",
            "local": "helper",
            "form": "named",
            "declaration": declaration,
        })
    };

    let mut cases: Vec<Value> = vec![
        // Not an object at all.
        json!(null),
        json!(true),
        json!(7),
        json!("arkts-lsp/completion-item"),
        json!(["import"]),
        json!({}),
        // Unknown schema, version, and origin.
        json!({
            "schema": "arkts-lsp/other", "version": 3, "origin": "import",
            "uri": main, "specifier": "./helpers", "target": target,
            "module": module, "config": config,
            "exported": "helper", "declaration": declaration,
        }),
        valid(json!(1), "import"),
        valid(json!(2), "import"),
        valid(json!(4), "import"),
        valid(json!(3), "cross-file"),
        valid(json!(3), "scope"),
        // Fields of the wrong type.
        valid(json!("3"), "import"),
        json!({
            "schema": "arkts-lsp/completion-item", "version": 3, "origin": "import",
            "uri": 3, "specifier": "./helpers", "target": target,
            "module": module, "config": config,
            "exported": "helper", "declaration": declaration,
        }),
        // A document that exists but never served this completion.
        json!({
            "schema": "arkts-lsp/completion-item", "version": 3, "origin": "import",
            "uri": "file:///workspace/never-opened.ets", "specifier": "./helpers",
            "target": target, "module": module, "config": config,
            "exported": "helper", "declaration": declaration,
        }),
    ];
    // Every required field removed in turn.
    for field in [
        "schema",
        "version",
        "origin",
        "uri",
        "specifier",
        "target",
        "module",
        "config",
        "exported",
        "declaration",
    ] {
        let mut object = base.clone();
        object.as_object_mut().expect("object").remove(field);
        cases.push(object);
    }

    for data in cases {
        let candidate = item_with_data(data.clone());
        assert_eq!(
            resolve(&snapshot, candidate.clone()),
            candidate,
            "data {data} must leave the item untouched"
        );
    }
}

#[test]
fn hostile_data_values_never_panic() {
    let (_project, snapshot, _main, _helper) = helpers_fixture();
    let deep = json!({
        "schema": "arkts-lsp/completion-item",
        "version": 2,
        "origin": "import",
        "uri": "file:///",
        "specifier": {"nested": ["\u{0}", 1e308, null]},
        "module": "file:///",
        "exported": "🦀".repeat(64),
        "local": null,
        "form": ["named"],
        "declaration": {"path": {"deep": [1, 2, 3]}, "start": -1, "end": 1e300},
        "extra": {"deep": {"deeper": {"deepest": [1, 2, 3]}}},
    });
    for data in [deep, json!({"schema": [1, 2]})] {
        let candidate = item_with_data(data);
        assert_eq!(resolve(&snapshot, candidate.clone()), candidate);
    }
}

#[test]
fn a_closed_document_envelope_is_not_resolved() {
    let (mut project, _snapshot, _main, helper) = helpers_fixture();

    // The requesting document is gone: the envelope cannot be re-derived.
    project.close(MAIN_REL);
    let snapshot = project.snapshot();
    assert_eq!(resolve(&snapshot, helper.clone()), helper);
}

// ---------------------------------------------------------------------------
// Failure: stale envelopes never produce stale documentation
// ---------------------------------------------------------------------------

#[test]
fn a_name_that_is_no_longer_exported_stays_untouched() {
    let (mut project, _snapshot, _main, helper) = helpers_fixture();

    // The closed dependency loses the export: the fresh snapshot no longer
    // offers the name, so the envelope must not be documented from the old
    // one. A frozen snapshot never re-reads the disk, so the change becomes
    // visible only when a load observes it — the same reload the server runs —
    // which republishes `helpers.ets` without the export.
    project.write(HELPERS_REL, "export const anchor = 0;\n");
    project.publish(&[MAIN_REL]);
    let snapshot = project.snapshot();
    assert_eq!(resolve(&snapshot, helper.clone()), helper);
}

#[test]
fn a_candidate_that_is_no_longer_reachable_stays_untouched() {
    let (mut project, _snapshot, _main, helper) = helpers_fixture();

    // The dependency is renamed away: `./helpers` no longer resolves to the
    // module the envelope names, so the stale envelope stays untouched rather
    // than being documented from a target the current snapshot cannot reach.
    std::fs::rename(
        project.root().join(HELPERS_REL),
        project.root().join("entry/src/main/ets/pages/renamed.ets"),
    )
    .expect("rename dependency");
    project.publish(&[MAIN_REL]);
    let snapshot = project.snapshot();
    assert_eq!(resolve(&snapshot, helper.clone()), helper);
}

#[test]
fn a_deleted_candidate_file_stays_untouched() {
    let (mut project, _snapshot, _main, helper) = helpers_fixture();

    // The candidate file disappears from disk. A frozen snapshot never
    // re-reads the disk, so the deletion becomes an input only when a load
    // observes it — the same reload the server runs — which publishes the
    // absent candidate and withdraws the old text. The stale envelope must
    // then stay untouched rather than be documented from the withdrawn input.
    std::fs::remove_file(project.root().join(HELPERS_REL)).expect("remove dependency");
    project.publish(&[MAIN_REL]);
    let snapshot = project.snapshot();
    assert_eq!(resolve(&snapshot, helper.clone()), helper);
}

// ---------------------------------------------------------------------------
// Type-only re-exports
// ---------------------------------------------------------------------------

/// **A type-only candidate resolves without touching its edits.** The barrel's
/// `export type { Widget }` publishes the class's type meaning; the envelope
/// names the type-only form, resolve fills the detail and documentation from
/// the declaring file, and the `textEdit`/`additionalTextEdits` the initial
/// answer carried survive byte-identically — a client that skips resolve still
/// has the whole edit.
#[test]
fn a_type_only_re_export_resolves_without_mutating_its_edits() {
    const SOURCE: &str = "import './barrel';\nconst probe: Wid = null as unknown as Wid;\n";
    const LEAF: &str = "export class Widget {\n  build(): void {}\n}\n";
    const BARREL: &str = "export type { Widget } from './leaf';\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", SOURCE);
    project.write("entry/src/main/ets/pages/leaf.ets", LEAF);
    project.write("entry/src/main/ets/pages/barrel.ets", BARREL);
    // `./barrel` is closed: publish its closure, exactly as `initialize` does.
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    // The caret at the end of the annotation's `Wid` — a type position, and the
    // one the type-only clause is offered for.
    let caret = {
        let offset = SOURCE.find("Wid").expect("the annotation names Wid") + 3;
        position_at(SOURCE, offset)
    };
    let items = completion(&snapshot, &main, caret);
    // Both publishing modules offer the name — the barrel as a type-only form,
    // the declaring leaf as an ordinary one — so the fixture takes the
    // barrel's, which is the candidate this test is about.
    let item = items
        .iter()
        .find(|candidate| {
            candidate.label == "Widget"
                && candidate
                    .data
                    .as_ref()
                    .is_some_and(|data| data.get("form") == Some(&json!("type-only-named")))
        })
        .expect("the barrel's type-only candidate")
        .clone();
    let data = data_of(&item);
    assert_eq!(data["form"], json!("type-only-named"));
    assert_eq!(data["specifier"], json!("./barrel"));
    assert_eq!(
        data["declaration"]["path"],
        json!(
            project
                .path("entry/src/main/ets/pages/leaf.ets")
                .display()
                .to_string()
        ),
        "the envelope's declaration identity reaches through the re-export"
    );
    let additional = item
        .additional_text_edits
        .clone()
        .expect("the initial answer carries the import edit");
    assert_eq!(additional.len(), 1);
    assert_eq!(
        additional[0].new_text, "import type { Widget } from './barrel';\n",
        "the planned clause is the type-only one"
    );

    // Resolve re-derives detail/documentation from the declaring file …
    let swapped = CompletionItem {
        documentation: None,
        detail: None,
        ..item.clone()
    };
    let resolved = resolve(&snapshot, swapped);
    assert_eq!(resolved.label, "Widget");
    assert_eq!(
        resolved.detail.as_deref(),
        Some("export class Widget"),
        "the signature comes from the declaring file"
    );
    let note = documentation(&resolved);
    assert!(note.starts_with("from './barrel'"), "got {note:?}");
    assert!(note.contains("(type-only)"), "the form is named: {note:?}");
    assert!(
        note.contains(
            &project
                .path("entry/src/main/ets/pages/leaf.ets")
                .display()
                .to_string()
        ),
        "the declaring file is named: {note:?}"
    );

    // … and never touches the edits the initial answer carried.
    assert_eq!(
        resolved.text_edit, item.text_edit,
        "resolve keeps the identifier edit"
    );
    assert_eq!(
        resolved.additional_text_edits, item.additional_text_edits,
        "resolve keeps the type-only import edit"
    );
    assert_eq!(resolved.data, item.data, "the envelope survives resolve");

    // Idempotent, twice over: resolving the resolved item changes nothing.
    let again = resolve(&snapshot, resolved.clone());
    assert_eq!(again, resolved, "resolve is idempotent");
    assert_eq!(resolve(&snapshot, item.clone()), resolved);
}

/// A configuration envelope from before a dependency generation move is
/// rejected: `ModuleConfigId` includes the generation, so one
/// comparison covers a declaration, lock, install-layout or selection move.
#[test]
fn a_stale_configuration_envelope_is_not_resolved() {
    let (mut project, snapshot, main, helper) = helpers_fixture();
    assert!(
        resolve(&snapshot, helper.clone()).detail.is_some(),
        "the fresh envelope resolves"
    );
    let old_config = data_of(&helper)["config"].clone();
    assert!(old_config.is_string(), "the envelope carries a config id");

    // Publish a module manifest that did not exist when the item was built: its
    // package identity is part of the dependency-fact generation.
    project.write(
        "entry/src/main/ets/oh-package.json5",
        r#"{ name: "entry", version: "2.0.0" }"#,
    );
    project.preload();
    let after = project.snapshot();
    let current = after
        .dependency_plan()
        .active_config("entry")
        .expect("the entry module has a served configuration")
        .id
        .as_str()
        .to_string();
    assert_ne!(
        old_config,
        json!(current),
        "the dependency generation moved with the manifest"
    );
    assert_eq!(
        resolve(&after, helper.clone()),
        helper,
        "a stale configuration envelope is returned unchanged"
    );

    // A fresh item from the current snapshot still resolves: fail-closed is not
    // fail-always.
    let items = completion(&after, &main, position_at_end(MAIN));
    let fresh = item_named(&items, "helper").clone();
    assert!(resolve(&after, fresh).detail.is_some());
}
