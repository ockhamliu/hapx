//! the LSP feature layer consumes the type-space model of and
//! fails closed for a **type-only import binding in a value position**.
//!
//!  collapsed type-only import semantics onto the ItemTree — one predicate
//! (`ImportBinding::introduces_value`) and one lookup
//! (`ItemTree::import_binding`) — and taught the value half of inference and
//! the type diagnostics stage to read them. The six LSP features answered from
//! the **token** layer instead, so a `type`-modified clause (`import type { X }`,
//! `import { type X }`, `import type * as ns`) still answered go-to-definition,
//! hover, references, documentHighlight, rename and completion in a value
//! position, where the name carries no value at all.
//!
//! The contract pinned here is the one the issue states and the one the shared
//! gate implements:
//!
//! * a **value** position answers **nothing** for a type-only binding — no
//!   definition, no hover, no reference, no highlight, no rename (no
//!   `prepareRename` and no edit) and no completion item — across the named,
//!   inline, aliased, namespace and re-export shapes, and through a shadowing
//!   declaration the answer is the **shadowing** symbol (the gate must not
//!   misread a scope-resolved local as the import);
//! * a **type** position is unchanged: definition, hover, references,
//!   highlights, rename and completion answer the declaration the clause names;
//! * the clause's **own tokens** (the alias token, and the imported-name token
//!   of an aliased clause) keep answering, so the declaration a type-only clause
//!   introduces keeps navigating — the failure closure is about *uses*;
//! * an **unresolvable** type-only clause fails closed at a value use while its
//!   own binding token keeps the historical import-statement answer;
//! * a later snapshot that drops the `type` modifier answers again: the gate
//!   reads the current tree, never a cached verdict.
//!
//! The refusal is the **caret's**, and it is deliberately not a change to the
//! occurrence **set**: a rename anchored at the *declaration* still rewrites the
//! value-position spelling, because that token does spell the alias and leaving
//! it behind would swap one error for a stale identifier — the silent partial
//! edit the R0 closure rule forbids (`tests/features/rename_closure.rs` pins the
//! same shape for a `type`-only re-export). The test
//! `the_caret_refusal_does_not_shrink_the_declaration_set` below pins the
//! distinction next to the fix it constrains.
//!
//! Coverage:
//! * success — type positions and the clause's own tokens answer the
//!   declaration in the closed sibling file;
//! * boundary — inline `type` inside a mixed clause (the ordinary element of
//!   the same clause stays untouched), an alias, a type-only namespace import
//!   (head and member), a re-export chain behind the clause, and a same-named
//!   parameter that shadows the import;
//! * failure — value positions fail closed on all six features, and an
//!   unresolvable type-only clause keeps only its binding-token answer;
//! * cleanup/freshness — dropping the `type` modifier in a later snapshot
//!   answers again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{position_of, range_of};

// ---------------------------------------------------------------- fixture

/// A temporary project with explicit modules, written and opened hermetically
/// (the `crossfile_navigation.rs` / `crossfile_hover.rs` harness): the fixture
/// preloads the project before every snapshot, so the file table is the whole
/// project — the precondition a cross-file rename needs.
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
                oh_modules_roots: Vec::new(),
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
            config_digest: "type-only-value-position".to_string(),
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
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Write `rel` under the project root **without** opening it: a closed
    /// sibling the preload freezes as an input.
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    /// Overwrite an already written file on disk and apply the new text as an
    /// LSP change (the same state path an editor edit takes).
    fn edit(&mut self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        std::fs::write(&path, text).expect("write file");
        let uri = path_to_uri(&path);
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
    }

    /// The current snapshot over a **preloaded** project; completeness is
    /// asserted rather than assumed, because a fixture whose preload silently
    /// stopped covering the source root would make the cross-file rename
    /// assertions pass for the wrong reason.
    fn snapshot(&mut self) -> AnalysisSnapshot {
        self.host.preload_project();
        assert!(
            self.host.project_inputs_complete(),
            "the fixture's source root is the project: {:?}",
            self.host.input_completeness()
        );
        self.host.snapshot()
    }
}

struct ModuleSpec {
    name: &'static str,
    dir: &'static str,
    source_root: &'static str,
}

impl ModuleSpec {
    fn module(name: &'static str, dir: &'static str) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
        }
    }
}

// The fixture files: a module root, an exporting sibling, and a barrel.
const LIB: &str = "entry/src/main/ets/pages/lib.ets";
const LIB_TEXT: &str =
    "export class Widget {\n  run(): void {}\n}\nexport interface Shape {\n  x: number;\n}\n";
const BARREL: &str = "entry/src/main/ets/pages/barrel.ets";
const BARREL_TEXT: &str = "export { Widget } from './lib';\n";
const PAGE: &str = "entry/src/main/ets/pages/page.ets";

// ---------------------------------------------------------------- helpers

fn project() -> Project {
    Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")])
}

/// The location of a **whole-module** target: its first source item through the
/// document end.
fn module_location(uri: &str, text: &str) -> lsp_types::Location {
    let document = Document::new(uri.to_owned(), 1, text);
    let end = document.line_index().position(
        text,
        u32::try_from(text.len())
            .expect("the fixture fits a u32 byte offset")
            .into(),
    );
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: lsp_types::Range {
            start: position_of(text, "export", 0),
            end,
        },
    }
}

/// The LSP location of the `occurrence`-th whole-word `needle` in `text`.
fn location(uri: &str, text: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(text, needle, occurrence),
    }
}

/// Every completion item at `position` whose label spells `name`.
fn completion_labels(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    name: &str,
) -> Vec<lsp_types::CompletionItem> {
    completion(snapshot, uri, position)
        .into_iter()
        .filter(|item| item.filter_text.as_deref().unwrap_or(&item.label) == name)
        .collect()
}

/// The six value-position questions, asserted to fail closed together: this is
/// the issue's central acceptance shape, so it is one helper rather than six
/// copies — a feature that starts answering again fails every caller.
fn assert_fails_closed(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    page: &str,
    name: &str,
    occurrence: usize,
) {
    let position = position_of(page, name, occurrence);
    assert_eq!(
        definition(snapshot, uri, position),
        None,
        "{name}#{occurrence}: go-to-definition must not answer a type-only binding in a value position"
    );
    assert!(
        definitions(snapshot, uri, position).is_empty(),
        "{name}#{occurrence}: no definition answer"
    );
    assert_eq!(
        hover(snapshot, uri, position),
        None,
        "{name}#{occurrence}: hover must not describe a declaration the clause does not offer as a value"
    );
    assert!(
        references(snapshot, uri, position, true).is_empty(),
        "{name}#{occurrence}: no reference answer"
    );
    assert!(
        document_highlight(snapshot, uri, position).is_empty(),
        "{name}#{occurrence}: no highlight answer"
    );
    assert_eq!(
        prepare_rename(snapshot, uri, position),
        None,
        "{name}#{occurrence}: no rename may be advertised"
    );
    assert_eq!(
        rename(snapshot, uri, position, "Zed"),
        Ok(None),
        "{name}#{occurrence}: no rename edit may be produced"
    );
    assert!(
        completion_labels(snapshot, uri, position, name).is_empty(),
        "{name}#{occurrence}: the value position must not complete the type-only binding"
    );
}

/// The same six questions at a **type** position, asserted to answer the
/// declaration the clause names: the gate may not narrow the type space.
fn assert_answers_the_declaration(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    page: &str,
    name: &str,
    occurrence: usize,
    expected: &lsp_types::Location,
) {
    let position = position_of(page, name, occurrence);
    assert_eq!(
        definition(snapshot, uri, position),
        Some(expected.clone()),
        "{name}#{occurrence}: a type position keeps its definition"
    );
    assert!(
        hover(snapshot, uri, position).is_some(),
        "{name}#{occurrence}: a type position keeps its hover"
    );
    assert!(
        !references(snapshot, uri, position, true).is_empty(),
        "{name}#{occurrence}: a type position keeps its references"
    );
    assert!(
        !document_highlight(snapshot, uri, position).is_empty(),
        "{name}#{occurrence}: a type position keeps its highlights"
    );
    assert!(
        prepare_rename(snapshot, uri, position).is_some(),
        "{name}#{occurrence}: a type position keeps advertising its rename"
    );
    assert!(
        !completion_labels(snapshot, uri, position, name).is_empty(),
        "{name}#{occurrence}: a type position keeps completing the binding"
    );
}

// ------------------------------------------------- success / failure pairs

/// **A type-only named binding answers a type position and fails closed in a
/// value position.** The clause token itself is neither: it is the clause's
/// declaration and keeps navigating to the declaration it introduces.
#[test]
fn a_type_only_named_binding_is_closed_in_a_value_position() {
    let page = "import type { Widget } from './lib';\nexport const v = Widget;\nlet a: Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    let lib = project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let lib_uri = path_to_uri(&lib);

    assert_fails_closed(&snapshot, &uri, page, "Widget", 1);
    assert_answers_the_declaration(
        &snapshot,
        &uri,
        page,
        "Widget",
        2,
        &location(&lib_uri, LIB_TEXT, "Widget", 0),
    );
    // The clause's own alias token keeps answering: the failure closure is
    // about uses, not about the declaration the clause introduces.
    assert_eq!(
        definition(&snapshot, &uri, position_of(page, "Widget", 0)),
        Some(location(&lib_uri, LIB_TEXT, "Widget", 0)),
    );
}

/// **The explicit acceptance assertion.** The two questions the issue names are
/// pinned on their own, so a change that made only one of them fail closed
/// (or only for one clause shape) cannot hide behind the aggregate helper.
#[test]
fn a_value_position_produces_no_rename_edit_and_no_definition_answer() {
    let page = "import type { Widget } from './lib';\nexport const v = Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let position = position_of(page, "Widget", 1);

    assert_eq!(
        rename(&snapshot, &uri, position, "Zed"),
        Ok(None),
        "renaming a type-only binding from a value position must produce no edit at all"
    );
    assert_eq!(
        definitions(&snapshot, &uri, position),
        Vec::new(),
        "a value position must produce no definition answer for a type-only binding"
    );
}

/// **The caret refuses; the occurrence set still spells.** The value-position
/// token answers nothing *at that position* (the test above), but it is a
/// spelling of the alias, so the declaration's reference set keeps it and a
/// rename of the declaration rewrites it. The distinction is the whole reason
/// the refusal lives at the caret entry rather than in the bare-name
/// resolution the occurrence scan shares.
#[test]
fn the_caret_refusal_does_not_shrink_the_declaration_set() {
    let page = "import type { Widget } from './lib';\nexport const v = Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    let lib = project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let lib_uri = path_to_uri(&lib);
    let declaration = position_of(LIB_TEXT, "Widget", 0);

    // The caret at the value position answered `None` above; the declaration's
    // own reference set still names the token.
    assert!(
        references(&snapshot, &lib_uri, declaration, true)
            .contains(&location(&uri, page, "Widget", 1)),
        "the declaration's reference set keeps the alias's value-position spelling"
    );
    // And the rename keeps it too: no edit leaves the alias renamed while the
    // use still spells the old name.
    let edit = rename(&snapshot, &lib_uri, declaration, "Zed")
        .expect("the declaration renames")
        .expect("the declaration rename produces an edit");
    let mut ranges = Vec::new();
    for (key, edits) in edit.changes.iter().flatten() {
        if key.as_str() == uri {
            ranges.extend(edits.iter().map(|edit| edit.range));
        }
    }
    assert!(
        ranges.contains(&range_of(page, "Widget", 1)),
        "the value-position spelling is rewritten with the declaration: {ranges:?}"
    );
}

/// **An inline `type` element is closed while the ordinary element of the same
/// clause keeps answering.** The two elements carry different spaces, so the
/// mixed list cannot be narrowed as a whole.
#[test]
fn an_inline_type_element_is_closed_and_its_ordinary_sibling_is_not() {
    let page = "import { type Shape, Widget } from './lib';\n\
                export const v = Shape;\n\
                let a: Shape;\n\
                export const w = Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    let lib = project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let lib_uri = path_to_uri(&lib);

    assert_fails_closed(&snapshot, &uri, page, "Shape", 1);
    assert_answers_the_declaration(
        &snapshot,
        &uri,
        page,
        "Shape",
        2,
        &location(&lib_uri, LIB_TEXT, "Shape", 0),
    );
    // The ordinary element of the same clause is a value binding: it keeps
    // every answer, including at the value position.
    assert_eq!(
        definition(&snapshot, &uri, position_of(page, "Widget", 1)),
        Some(location(&lib_uri, LIB_TEXT, "Widget", 0)),
    );
    assert!(
        !completion_labels(&snapshot, &uri, position_of(page, "Widget", 1), "Widget").is_empty(),
        "the ordinary element keeps completing"
    );
}

/// **An aliased type-only binding is closed under its local alias**, while both
/// specifier tokens of the clause keep navigating to the declaration.
#[test]
fn an_aliased_type_only_binding_is_closed_under_its_alias() {
    let page = "import type { Widget as W } from './lib';\nexport const v = W;\nlet a: W;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    let lib = project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let lib_uri = path_to_uri(&lib);
    let target = location(&lib_uri, LIB_TEXT, "Widget", 0);

    assert_fails_closed(&snapshot, &uri, page, "W", 1);
    assert_answers_the_declaration(&snapshot, &uri, page, "W", 2, &target);
    // The alias token (the local declaration) and the imported-name token (a
    // reference to the exported name) both navigate to the remote export.
    assert_eq!(
        definition(&snapshot, &uri, position_of(page, "W", 0)),
        Some(target.clone())
    );
    assert_eq!(
        definition(&snapshot, &uri, position_of(page, "Widget", 0)),
        Some(target.clone()),
    );
    assert_eq!(
        hover(&snapshot, &uri, position_of(page, "W", 0)).and_then(|hover| hover.range),
        Some(range_of(page, "W", 0)),
        "the clause token keeps its cross-file hover"
    );
}

/// **A type-only namespace binding is closed in a value position** — both the
/// qualifier that heads the chain and the member the chain spells — and keeps
/// answering in a type position.
#[test]
fn a_type_only_namespace_binding_is_closed_in_a_value_position() {
    let page =
        "import type * as ns from './lib';\nexport const v = ns.Widget;\nlet a: ns.Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    let lib = project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let lib_uri = path_to_uri(&lib);

    // The head of the chain (`ns`) and its member (`Widget`) are one question.
    assert_fails_closed(&snapshot, &uri, page, "ns", 1);
    assert_fails_closed(&snapshot, &uri, page, "Widget", 0);
    // The head of a namespace binding names the **module** it imports; the
    // member names the declaration the module publishes.
    assert_answers_the_declaration(
        &snapshot,
        &uri,
        page,
        "ns",
        2,
        &module_location(&lib_uri, LIB_TEXT),
    );
    assert_answers_the_declaration(
        &snapshot,
        &uri,
        page,
        "Widget",
        1,
        &location(&lib_uri, LIB_TEXT, "Widget", 0),
    );
}

/// **A type-only clause whose target arrives through a re-export is closed
/// too.** The clause is the file's own, and the re-export hop behind it does
/// not change the space the clause binds.
#[test]
fn a_type_only_import_through_a_re_export_is_closed_in_a_value_position() {
    let page =
        "import type { Widget } from './barrel';\nexport const v = Widget;\nlet a: Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    project.write(LIB, LIB_TEXT);
    project.write(BARREL, BARREL_TEXT);
    let snapshot = project.snapshot();
    let lib_uri = path_to_uri(&project.root().join(LIB));

    assert_fails_closed(&snapshot, &uri, page, "Widget", 1);
    // The clause token reaches the declaration. The type-position use keeps its
    // importing binding because the declaration is behind a barrel hop.
    assert_eq!(
        definition(&snapshot, &uri, position_of(page, "Widget", 0)),
        Some(location(&lib_uri, LIB_TEXT, "Widget", 0)),
    );
    assert_eq!(
        definition(&snapshot, &uri, position_of(page, "Widget", 2)),
        Some(location(&uri, page, "Widget", 0)),
    );
}

// -------------------------------------------------------------- boundaries

/// **A shadowing declaration keeps its own answer.** A same-named parameter
/// owns the uses inside its scope, so the gate must not read the scope-resolved
/// local as the import and refuse a value position that names a real value.
#[test]
fn a_shadowing_declaration_keeps_its_own_answer() {
    let page = "import type { Widget } from './lib';\n\
                export function pick(Widget: number): number {\n\
                  return Widget;\n\
                }\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();

    // `Widget#0` is the clause token, `` the parameter's declaration and
    // `` the read inside the body: the read names the parameter, so the
    // in-file answer stands.
    let read = position_of(page, "Widget", 2);
    assert_eq!(
        definition(&snapshot, &uri, read),
        Some(location(&uri, page, "Widget", 1)),
        "the read binds the shadowing parameter"
    );
    assert!(
        hover(&snapshot, &uri, read).is_some(),
        "the shadowing parameter keeps its hover"
    );
    assert!(
        !completion_labels(&snapshot, &uri, read, "Widget").is_empty(),
        "the shadowing parameter keeps completing"
    );
}

// ----------------------------------------------------------------- failure

/// **An unresolvable type-only clause fails closed at a value use and keeps its
/// binding token's historical answer.** The gate is the clause's own space, so
/// an unresolved target changes nothing about the value position — while the
/// clause token keeps rendering the import statement hover has always given.
#[test]
fn an_unresolvable_type_only_clause_keeps_only_its_binding_token_answer() {
    let page = "import type { Widget } from './missing';\nexport const v = Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    let snapshot = project.snapshot();

    assert_fails_closed(&snapshot, &uri, page, "Widget", 1);
    assert_eq!(
        definition(&snapshot, &uri, position_of(page, "Widget", 0)),
        Some(location(&uri, page, "Widget", 0)),
        "the unresolved clause's own token is its in-file declaration anchor"
    );
    assert!(
        hover(&snapshot, &uri, position_of(page, "Widget", 0)).is_some(),
        "the unresolved clause keeps its import-statement hover"
    );
}

// ----------------------------------------------------------------- cleanup

/// **Dropping the `type` modifier answers again on the next snapshot.** The gate
/// reads the current file's tree, never a verdict cached from an earlier one.
#[test]
fn dropping_the_type_modifier_answers_again() {
    let page = "import type { Widget } from './lib';\nexport const v = Widget;\n";
    let mut project = project();
    let uri = project.open(PAGE, page);
    let lib = project.write(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    assert_fails_closed(&snapshot, &uri, page, "Widget", 1);

    let edited = "import { Widget } from './lib';\nexport const v = Widget;\n";
    project.edit(PAGE, edited);
    let snapshot = project.snapshot();
    assert_eq!(
        definition(&snapshot, &uri, position_of(edited, "Widget", 1)),
        Some(location(&path_to_uri(&lib), LIB_TEXT, "Widget", 0)),
        "the ordinary clause answers the value position again"
    );
}
