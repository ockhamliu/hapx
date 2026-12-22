//! Cross-file navigation over a hermetic temporary project (gap plan §7
//! task N1, task package N1 "跨文件符号基础").
//!
//! A temporary HarmonyOS-style project is written to a tempdir and opened in
//! an [`AnalysisHost`]; every file is an open document **and** the fixture
//! preloads the project before each snapshot, so the snapshot's file table is
//! the whole fixture — the precondition cross-file rename needs before it may
//! leave the anchor's document (the fail-closed rename rule). The navigation
//! features (`definition`, `references`,
//! `rename`) are driven through the same entry points the server dispatch
//! uses, and the assertions are exact UTF-16 locations and per-file
//! WorkspaceEdits — no normalization, no LSP protocol layer in between.
//!
//! Coverage per the repository test contract and task N1's scenario list:
//! * success — relative-path import, aliased import, default import,
//!   namespace import, `oh_modules` package import, cross-module import,
//!   circular imports;
//! * boundary — aliased rename stays local (also when both specifier tokens
//!   spell the same word, `import { a as a }`: the two-token span decides,
//!   not the name), shadow rule (a local declaration
//!   wins over an import of the same name) for definition, references and
//!   rename, and the imported-name token of an aliased import (it navigates
//!   to the remote export and renames with the full chain, while the alias
//!   token stays local);
//! * default imports — an anonymous `export default` declares no name
//!   token, so its declaration side never receives a rename edit (no edit
//!   targets an empty span), while a named default (`export default
//!   function foo`) renames the declaration and the import binding alike;
//! * prepareRename placeholders spell the token the rename rewrites (the
//!   degraded local alias for whole-module and unresolved anchors), never
//!   a word the edits leave untouched;
//! * failure — an unresolvable import silently falls back to the in-file
//!   import binding (never panics, never reports a wrong file), from the
//!   binding token and from the imported-name token of an aliased import
//!   alike;
//! * cleanup/freshness — editing a dependency file is picked up by the next
//!   snapshot: queries always compute from the latest snapshot (the
//!   invalidation contract locked here until a per-file query cache exists),
//!   and only the edited file's per-file revision moves.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{InvalidRename, RenameError, prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{position_at_end, position_of};
use arkts_lsp_test_support::coords::{range_of, range_of_any};

// ---------------------------------------------------------------- fixture

/// A temporary project with explicit modules, written and opened hermetically.
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    /// Build the project model by hand (the unit_resolution convention): no
    /// manifest discovery, so the fixture needs no manifests at all.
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
            config_digest: "crossfile".to_string(),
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

    /// Write `rel` under the project root without opening it (manifests,
    /// package entries and other non-source fixture files).
    fn write(&self, rel: &str, text: &str) -> std::path::PathBuf {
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

    /// The current snapshot, over a **preloaded** project (roadmap R1).
    ///
    /// Every file this fixture writes under the module source root becomes a
    /// database input, so the snapshot's file table is the whole project — the
    /// precondition cross-file `rename` requires before it may edit a document
    /// other than the anchor's (the fail-closed rename rule / `R0-RENAME-SAFETY`). The
    /// precondition is asserted rather than assumed: a fixture that silently
    /// ran an incomplete preload would make these tests pass for the wrong
    /// reason.
    fn snapshot(&mut self) -> AnalysisSnapshot {
        self.host.preload_project();
        assert!(
            self.host.project_inputs_complete(),
            "the fixture's source root is the project: {:?}",
            self.host.input_completeness()
        );
        self.host.snapshot()
    }

    /// [`snapshot`](Self::snapshot) for the two fixtures that build their
    /// truncation on purpose — a dangling symlink and a directory the loader
    /// cannot read. Those tests pin what the loader *reports* about an
    /// incomplete table (the export-chain and star-branch bounds), so the
    /// completeness assertion is the wrong instrument there; every rename
    /// fixture goes through [`snapshot`](Self::snapshot).
    fn snapshot_of_incomplete_project(&mut self) -> AnalysisSnapshot {
        self.host.preload_project();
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

    fn with_oh_modules(
        name: &'static str,
        dir: &'static str,
        oh_modules: &'static str,
    ) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
            oh_modules: vec![oh_modules],
        }
    }
}

// ---------------------------------------------------------------- helpers

fn location(uri: &str, source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

/// A module target spans its first source item through the document end.
fn module_location(uri: &str, source: &str, first: &str) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: lsp_types::Range {
            start: position_of(source, first, 0),
            end: position_at_end(source),
        },
    }
}

// divergence: the signature differs from arkts_lsp_test_support::answers::edits_for (arity or return type).
/// The per-file edits of a workspace edit for `uri`; the edit must be keyed
/// by exactly the URIs in `touched` (sorted) and `uri` must be one of them.
/// Edits are sorted by range start for order-insensitive comparison.
fn edits_for(
    edit: lsp_types::WorkspaceEdit,
    touched: &[&str],
    uri: &str,
) -> Vec<lsp_types::TextEdit> {
    // The edit map's `Uri` keys carry interior mutability, so they are
    // converted to strings before any comparison (see features::rename).
    let mut groups = edit
        .changes
        .map(|changes| {
            changes
                .into_iter()
                .map(|(key, edits)| (key.as_str().to_string(), edits))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    let expected = {
        let mut expected = touched.to_vec();
        expected.sort_unstable();
        expected
    };
    assert_eq!(
        groups
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        expected,
        "rename must touch exactly {expected:?}"
    );
    let mut edits = groups
        .into_iter()
        .find(|(key, _)| key == uri)
        .map(|(_, edits)| edits)
        .unwrap_or_default();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    edits
}

// ---------------------------------------------------------------------------
// Relative-path import: definition / references / rename across two files
// ---------------------------------------------------------------------------

const INDEX_RELATIVE: &str = "import { helper, createPair as pair } from './helpers';\nconst used = helper() + pair().length;\n";
const HELPERS: &str =
    "export function helper(): number {\n  return 1;\n}\nexport const createPair = [1, 2];\n";

#[test]
fn relative_import_definition_lands_on_the_exported_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_RELATIVE);
    let helpers = project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();

    // A use site of the imported name navigates to the declaration in the
    // exporting file.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_RELATIVE, "helper", 1)),
        Some(location(&helpers, HELPERS, "helper", 0)),
    );
    // The aliased binding `pair` navigates to `createPair`.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_RELATIVE, "pair", 1)),
        Some(location(&helpers, HELPERS, "createPair", 0)),
    );
    // From the import binding itself: the same cross-file target.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_RELATIVE, "pair", 0)),
        Some(location(&helpers, HELPERS, "createPair", 0)),
    );
    // From the declaration: the local declaration (unchanged in-file rule).
    assert_eq!(
        definition(&snapshot, &helpers, position_of(HELPERS, "helper", 0)),
        Some(location(&helpers, HELPERS, "helper", 0)),
    );
}

/// A caret on a statement keyword answers the declaration the statement
/// introduces, and the same set the name itself answers.
#[test]
fn a_statement_keyword_caret_answers_the_declaration_it_introduces() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let helpers_rel = "entry/src/main/ets/pages/helpers.ets";
    let helpers = "export function helper() {}\n";
    let helpers_uri = project.open(helpers_rel, helpers);
    let index_rel = "entry/src/main/ets/pages/Index.ets";
    let index_text = "\
import { helper } from './helpers';
export const status: number = 1;
function body() {
  let local = 0;
  local = helper();
}
// trailing note
";
    let index = project.open(index_rel, index_text);
    let snapshot = project.snapshot();

    let helper_uses = vec![
        location(&helpers_uri, helpers, "helper", 0),
        location(&index, index_text, "helper", 0),
        location(&index, index_text, "helper", 1),
    ];
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(index_text, "import", 0),
            true
        ),
        helper_uses
    );
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(index_text, "import", 0),
            true
        ),
        references(
            &snapshot,
            &index,
            position_of(index_text, "helper", 0),
            true
        ),
        "the keyword caret answers exactly the binding's own set"
    );
    assert_eq!(
        references(&snapshot, &index, position_of(index_text, "from", 0), true),
        vec![lsp_types::Location {
            uri: index.parse().expect("valid URI"),
            range: range_of(index_text, "./helpers", 0),
        }],
        "a `from` caret answers the clause's module specifier"
    );
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(index_text, "export", 0),
            true
        ),
        vec![location(&index, index_text, "status", 0)],
        "an `export` caret answers the declaration it modifies"
    );
    assert_eq!(
        references(&snapshot, &index, position_of(index_text, "const", 0), true),
        vec![location(&index, index_text, "status", 0)]
    );
    assert_eq!(
        references(&snapshot, &index, position_of(index_text, "let", 0), true),
        vec![
            location(&index, index_text, "local", 0),
            location(&index, index_text, "local", 1),
        ],
        "a `let` caret inside a body answers that body's binding, not the file's first name"
    );
    assert!(
        references(&snapshot, &index, position_of(index_text, "note", 0), true).is_empty(),
        "a non-keyword caret keeps answering nothing"
    );
}

/// Shapes the product answers with nothing stay empty: a multi-binding import
/// names no single binding, and a `struct` keyword caret is not a declaration
/// name. The official server returns empty for both (fixed 1,000-point cases
/// `0a907b1f50d317f7` and the eleven `struct` carets), so admitting either
/// would manufacture native-only targets. `export struct` is a separate,
/// still-unfixed residual: the product answers its 1–5 targets and this
/// keyword path currently does not.
#[test]
fn a_multi_binding_import_and_a_struct_keyword_answer_nothing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let helpers_rel = "entry/src/main/ets/pages/helpers.ets";
    let helpers = "export function helper() {}\nexport function other() {}\n";
    project.open(helpers_rel, helpers);
    let index_rel = "entry/src/main/ets/pages/Index.ets";
    let index_text = "\
import { helper, other } from './helpers';
struct Local {
  field: number
}
";
    let index = project.open(index_rel, index_text);
    let snapshot = project.snapshot();

    assert!(
        references(
            &snapshot,
            &index,
            position_of(index_text, "import", 0),
            true
        )
        .is_empty(),
        "a multi-binding import names no single binding"
    );
    assert!(
        references(
            &snapshot,
            &index,
            position_of(index_text, "struct", 0),
            true
        )
        .is_empty(),
        "a `struct` keyword caret names no declaration"
    );
}

#[test]
fn references_cross_files_collect_binding_and_uses() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_RELATIVE);
    let helpers = project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();

    // References of the exported `helper`: declaration, the unaliased import
    // specifier in Index.ets, and its call site.
    assert_eq!(
        references(&snapshot, &helpers, position_of(HELPERS, "helper", 0), true),
        vec![
            location(&helpers, HELPERS, "helper", 0),
            location(&index, INDEX_RELATIVE, "helper", 0),
            location(&index, INDEX_RELATIVE, "helper", 1),
        ]
    );
    // From the use site in the importer: the same set (declaration included
    // on request only).
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(INDEX_RELATIVE, "helper", 1),
            false
        ),
        vec![
            location(&index, INDEX_RELATIVE, "helper", 0),
            location(&index, INDEX_RELATIVE, "helper", 1),
        ]
    );
}

#[test]
fn rename_rewrites_the_export_chain_per_file() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_RELATIVE);
    let helpers = project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();

    // Renaming the exported `helper` from the declaration rewrites the
    // declaration and the unaliased import specifier + uses in Index.ets.
    let edit = rename(
        &snapshot,
        &helpers,
        position_of(HELPERS, "helper", 0),
        "assist",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    let helpers_edits = edits_for(edit.clone(), &[&helpers, &index], &helpers);
    assert_eq!(
        helpers_edits,
        vec![lsp_types::TextEdit {
            range: range_of(HELPERS, "helper", 0),
            new_text: "assist".to_string(),
        }]
    );
    let index_edits = edits_for(edit, &[&helpers, &index], &index);
    assert_eq!(
        index_edits,
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "helper", 0),
                new_text: "assist".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "helper", 1),
                new_text: "assist".to_string(),
            },
        ]
    );

    // Renaming the aliased binding `pair` stays in the importing file: the
    // alias and its uses change, the exported name in helpers.ets does not.
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_RELATIVE, "pair", 1),
        "duo",
    )
    .expect("valid new name")
    .expect("renamable binding");
    let index_edits = edits_for(edit, &[&index], &index);
    assert_eq!(
        index_edits,
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "pair", 0),
                new_text: "duo".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "pair", 1),
                new_text: "duo".to_string(),
            },
        ]
    );

    // Renaming the exported `createPair` from helpers.ets rewrites the
    // import specifier in Index.ets but keeps the local alias `pair`.
    let edit = rename(
        &snapshot,
        &helpers,
        position_of(HELPERS, "createPair", 0),
        "duo",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    let helpers_edits = edits_for(edit.clone(), &[&helpers, &index], &helpers);
    assert_eq!(
        helpers_edits,
        vec![lsp_types::TextEdit {
            range: range_of(HELPERS, "createPair", 0),
            new_text: "duo".to_string(),
        }]
    );
    let index_edits = edits_for(edit, &[&helpers, &index], &index);
    assert_eq!(
        index_edits,
        vec![lsp_types::TextEdit {
            // The specifier `createPair` inside `createPair as pair`.
            range: range_of(INDEX_RELATIVE, "createPair", 0),
            new_text: "duo".to_string(),
        }]
    );
}

// ---------------------------------------------------------------------------
// the local alias of `import { anchor as renamed }` is the binding
// ---------------------------------------------------------------------------

const ALIAS_HELPERS: &str = "export const anchor = 1;\n";
const ALIAS_INDEX: &str = "import { anchor as renamed } from './helpers';\nconst x = renamed;\n";

/// The exact shape was filed on: an aliased import whose local alias
/// is used in the importing file. The alias use is reachable, and a rename of
/// the exported declaration rewrites the clause's imported-name token — so the
/// import stays bound and no partial edit can be produced. A rename anchored on
/// the alias itself stays inside the importing file and leaves the exported
/// declaration untouched.
#[test]
fn an_aliased_import_is_reachable_and_renames_without_a_partial_edit() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", ALIAS_INDEX);
    let helpers = project.open("entry/src/main/ets/pages/helpers.ets", ALIAS_HELPERS);
    let snapshot = project.snapshot();

    // definition: the alias use site lands on the exported declaration.
    assert_eq!(
        definition(&snapshot, &index, position_of(ALIAS_INDEX, "renamed", 1)),
        Some(location(&helpers, ALIAS_HELPERS, "anchor", 0)),
    );
    // references of the exported declaration from the use site: the aliased
    // clause's imported-name token, the alias token, and the alias use.
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(ALIAS_INDEX, "renamed", 1),
            false
        ),
        vec![
            location(&index, ALIAS_INDEX, "anchor", 0),
            location(&index, ALIAS_INDEX, "renamed", 0),
            location(&index, ALIAS_INDEX, "renamed", 1),
        ]
    );

    // Renaming the exported declaration rewrites the declaration and the
    // clause's imported-name token. The edit is complete: the alias use would
    // be the partial-edit failure mode, but the alias token itself is this
    // file's own name and stays.
    let edit = rename(
        &snapshot,
        &helpers,
        position_of(ALIAS_HELPERS, "anchor", 0),
        "anchored",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&helpers, &index], &helpers),
        vec![lsp_types::TextEdit {
            range: range_of(ALIAS_HELPERS, "anchor", 0),
            new_text: "anchored".to_string(),
        }]
    );
    assert_eq!(
        edits_for(edit, &[&helpers, &index], &index),
        vec![lsp_types::TextEdit {
            range: range_of(ALIAS_INDEX, "anchor", 0),
            new_text: "anchored".to_string(),
        }]
    );

    // Renaming the alias stays in the importing file: the alias token and its
    // use change together, the exported declaration does not.
    let edit = rename(
        &snapshot,
        &index,
        position_of(ALIAS_INDEX, "renamed", 1),
        "alias",
    )
    .expect("valid new name")
    .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(ALIAS_INDEX, "renamed", 0),
                new_text: "alias".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(ALIAS_INDEX, "renamed", 1),
                new_text: "alias".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Imported-name token of an aliased import: navigates like the alias token
// ---------------------------------------------------------------------------

#[test]
fn imported_name_token_navigates_to_the_exported_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_RELATIVE);
    let helpers = project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();

    // The aliased form: the `createPair` token inside `createPair as pair`
    // navigates to the remote exported declaration, exactly like the alias
    // token does.
    assert_eq!(
        definition(
            &snapshot,
            &index,
            position_of(INDEX_RELATIVE, "createPair", 0)
        ),
        Some(location(&helpers, HELPERS, "createPair", 0)),
    );
    // The unaliased form: the specifier token is both alias and imported
    // name; it already navigated and keeps doing so.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_RELATIVE, "helper", 0)),
        Some(location(&helpers, HELPERS, "helper", 0)),
    );
}

#[test]
fn imported_name_token_references_cover_every_use_site() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_RELATIVE);
    let helpers = project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();

    // From the imported-name token: the remote declaration, the specifier
    // token itself, the local alias token, and the alias's use site.
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(INDEX_RELATIVE, "createPair", 0),
            true
        ),
        vec![
            location(&helpers, HELPERS, "createPair", 0),
            location(&index, INDEX_RELATIVE, "createPair", 0),
            location(&index, INDEX_RELATIVE, "pair", 0),
            location(&index, INDEX_RELATIVE, "pair", 1),
        ]
    );
    // The alias token answers with the same symbol and the same set.
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(INDEX_RELATIVE, "pair", 0),
            true
        ),
        vec![
            location(&helpers, HELPERS, "createPair", 0),
            location(&index, INDEX_RELATIVE, "createPair", 0),
            location(&index, INDEX_RELATIVE, "pair", 0),
            location(&index, INDEX_RELATIVE, "pair", 1),
        ]
    );
    // Without the declaration: only use sites, from either token.
    for at in [
        position_of(INDEX_RELATIVE, "createPair", 0),
        position_of(INDEX_RELATIVE, "pair", 0),
    ] {
        assert_eq!(
            references(&snapshot, &index, at, false),
            vec![
                location(&index, INDEX_RELATIVE, "createPair", 0),
                location(&index, INDEX_RELATIVE, "pair", 0),
                location(&index, INDEX_RELATIVE, "pair", 1),
            ]
        );
    }
}

#[test]
fn rename_from_imported_name_token_rewrites_the_full_chain() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_RELATIVE);
    let helpers = project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();

    // Renaming from the aliased specifier token follows the FullChain
    // semantics: the remote declaration and every use site that binds it
    // unaliased change, and this file's specifier token changes so the
    // import stays bound. The local alias `pair` is this file's own name
    // and stays (the same rule a rename from the declaration follows).
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_RELATIVE, "createPair", 0),
        "duo",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    let helpers_edits = edits_for(edit.clone(), &[&helpers, &index], &helpers);
    assert_eq!(
        helpers_edits,
        vec![lsp_types::TextEdit {
            range: range_of(HELPERS, "createPair", 0),
            new_text: "duo".to_string(),
        }]
    );
    let index_edits = edits_for(edit, &[&helpers, &index], &index);
    assert_eq!(
        index_edits,
        vec![lsp_types::TextEdit {
            // Only the specifier token: `import { duo as pair }`.
            range: range_of(INDEX_RELATIVE, "createPair", 0),
            new_text: "duo".to_string(),
        }]
    );

    // The unaliased specifier token renames like the declaration does: the
    // declaration, the specifier, and the use sites.
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_RELATIVE, "helper", 0),
        "assist",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    let helpers_edits = edits_for(edit.clone(), &[&helpers, &index], &helpers);
    assert_eq!(
        helpers_edits,
        vec![lsp_types::TextEdit {
            range: range_of(HELPERS, "helper", 0),
            new_text: "assist".to_string(),
        }]
    );
    let index_edits = edits_for(edit, &[&helpers, &index], &index);
    assert_eq!(
        index_edits,
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "helper", 0),
                new_text: "assist".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "helper", 1),
                new_text: "assist".to_string(),
            },
        ]
    );

    // The alias token keeps its local-only rename (unchanged behavior).
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_RELATIVE, "pair", 0),
        "duo",
    )
    .expect("valid new name")
    .expect("renamable binding");
    let index_edits = edits_for(edit, &[&index], &index);
    assert_eq!(
        index_edits,
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "pair", 0),
                new_text: "duo".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_RELATIVE, "pair", 1),
                new_text: "duo".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// oh_modules package import
// ---------------------------------------------------------------------------

const INDEX_PACKAGE: &str = "import { version } from 'simple';\nconst shown = version;\n";
const PACKAGE_INDEX: &str = "export const version = '1.0.0';\n";

#[test]
fn package_import_navigates_into_the_package_index() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules(
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_PACKAGE);
    let package = project.open("oh_modules/simple/index.ets", PACKAGE_INDEX);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_PACKAGE, "version", 1)),
        Some(location(&package, PACKAGE_INDEX, "version", 0)),
    );
    // References from the package declaration reach the importer's binding
    // and use site.
    assert_eq!(
        references(
            &snapshot,
            &package,
            position_of(PACKAGE_INDEX, "version", 0),
            true
        ),
        vec![
            location(&package, PACKAGE_INDEX, "version", 0),
            location(&index, INDEX_PACKAGE, "version", 0),
            location(&index, INDEX_PACKAGE, "version", 1),
        ]
    );
    // Renaming from the package file rewrites the import specifier too.
    let edit = rename(
        &snapshot,
        &package,
        position_of(PACKAGE_INDEX, "version", 0),
        "release",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&package, &index], &package),
        vec![lsp_types::TextEdit {
            range: range_of(PACKAGE_INDEX, "version", 0),
            new_text: "release".to_string(),
        }]
    );
    assert_eq!(
        edits_for(edit, &[&package, &index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_PACKAGE, "version", 0),
                new_text: "release".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_PACKAGE, "version", 1),
                new_text: "release".to_string(),
            },
        ]
    );
}

const INDEX_PACKAGE_MODULE: &str = "import { version } from 'simple';\nconst shown = version;\n";
const PACKAGE_MODULE: &str = "\
/* package header */
export const version = '3.0.0';
export const next = version;
";

/// A package specifier as well as a direct relative specifier answer the target
/// module's complete top-level span, while the package's named import still
/// answers the declaration.
#[test]
fn relative_and_package_specifiers_answer_complete_module_spans() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules(
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_PACKAGE_MODULE);
    let rel = project.open(
        "entry/src/main/ets/pages/rel.ets",
        "export const relative = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/indexed.ets",
        "export const relative = 2;\n",
    );
    let package = project.open("oh_modules/simple/index.ets", PACKAGE_MODULE);
    let relative_source = "import { relative } from './rel';\nexport const used = relative;\n";
    let relative_page = project.open(
        "entry/src/main/ets/pages/RelativeModule.ets",
        relative_source,
    );
    let snapshot = project.snapshot();

    assert_eq!(
        definition(
            &snapshot,
            &index,
            position_of(INDEX_PACKAGE_MODULE, "simple", 0),
        ),
        Some(module_location(
            &package,
            PACKAGE_MODULE,
            "export const version"
        )),
    );
    assert_eq!(
        definition(
            &snapshot,
            &index,
            position_of(INDEX_PACKAGE_MODULE, "version", 1),
        ),
        Some(location(&package, PACKAGE_MODULE, "version", 0)),
    );
    assert_eq!(
        definitions(
            &snapshot,
            &relative_page,
            position_of(relative_source, "rel", 0),
        ),
        vec![module_location(
            &rel,
            "export const relative = 1;\n",
            "export",
        )],
    );
}

const INDEX_PACKAGE_MAIN: &str = "import { version } from 'main-lib';\nconst shown = version;\n";
const PACKAGE_MAIN_ENTRY: &str = "export const version = '2.0.0';\n";

#[test]
fn package_import_follows_the_oh_package_main_entry() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules(
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_PACKAGE_MAIN);
    // The manifest is JSON5 (comment + trailing comma) and points at a file
    // that is not an `index.*`.
    project.write(
        "oh_modules/main-lib/oh-package.json5",
        "{\n  // package entry\n  name: 'main-lib',\n  main: './src/Version.ets',\n}\n",
    );
    let package = project.open("oh_modules/main-lib/src/Version.ets", PACKAGE_MAIN_ENTRY);
    // An index file exists too and must lose to `main`.
    project.open(
        "oh_modules/main-lib/index.ets",
        "export const version = '0.0.0';\n",
    );
    let snapshot = project.snapshot();

    assert_eq!(
        definition(
            &snapshot,
            &index,
            position_of(INDEX_PACKAGE_MAIN, "version", 1)
        ),
        Some(location(&package, PACKAGE_MAIN_ENTRY, "version", 0)),
    );
}

// ---------------------------------------------------------------------------
// Member calls: declaration-group cardinality
// ---------------------------------------------------------------------------

const OVERLOAD_MEMBERS: &str = "interface Source {\n  create(options?: number): string;\n  create(callback: string): void;\n  create(options: number, callback: string): void;\n}\ndeclare const source: Source;\nconst value = source.create();\n";

/// A member call answers every declaration of the member's overload group.
/// Definition shares the member's symbol identity with references and rename,
/// so a call-site-selected signature here would make the caret disagree with
/// the edit set.
#[test]
fn a_member_call_definition_answers_the_whole_overload_group() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open("entry/src/main/ets/pages/Index.ets", OVERLOAD_MEMBERS);
    let snapshot = project.snapshot();

    assert_eq!(
        definitions(&snapshot, &page, position_of(OVERLOAD_MEMBERS, "create", 3)),
        vec![
            location(&page, OVERLOAD_MEMBERS, "create", 0),
            location(&page, OVERLOAD_MEMBERS, "create", 1),
            location(&page, OVERLOAD_MEMBERS, "create", 2),
        ],
    );
}

// ---------------------------------------------------------------------------
// Symlinked paths: lexical module identity
// ---------------------------------------------------------------------------

#[cfg(unix)]
const INDEX_SYMLINK: &str = "import { value as direct } from './lib';\nimport { value as aliased } from './link';\nconst total = direct + aliased;\n";
#[cfg(unix)]
const LIB_VALUE: &str = "export const value = 1;\n";

/// A symlinked path and the real path it points at are two module identities
/// (the resolved lexical path, not the filesystem inode): each import
/// specifier lands on the URI it spelled, the same physical bytes are read
/// twice, and no query panics or loops. The rule is documented on
/// `analysis::module_graph`; this test locks it.
#[cfg(unix)]
#[test]
fn symlinked_path_and_real_path_are_distinct_module_identities() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let real = project.open("entry/src/main/ets/pages/lib.ets", LIB_VALUE);
    let link_path = project.root().join("entry/src/main/ets/pages/link.ets");
    std::os::unix::fs::symlink(
        project.root().join("entry/src/main/ets/pages/lib.ets"),
        &link_path,
    )
    .expect("create symlink");
    // Both identities are open documents; the snapshot keeps them apart.
    let link_uri = project.open("entry/src/main/ets/pages/link.ets", LIB_VALUE);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_SYMLINK);
    let snapshot = project.snapshot();
    assert_ne!(real, link_uri);

    // The `./lib` specifier lands on the real identity, `./link` on the
    // symlink identity; both deterministic and both on the same text.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_SYMLINK, "direct", 1)),
        Some(location(&real, LIB_VALUE, "value", 0)),
    );
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_SYMLINK, "aliased", 1)),
        Some(location(&link_uri, LIB_VALUE, "value", 0)),
    );
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let real_module = graph.load(&project.root().join("entry/src/main/ets/pages/lib.ets"));
    let link_module = graph.load(&link_path);
    let (real_module, link_module) = (real_module.expect("real"), link_module.expect("link"));
    assert_ne!(real_module.path, link_module.path);
    assert_ne!(real_module.uri, link_module.uri);
    assert!(real_module.open && link_module.open);
    assert_eq!(
        graph
            .reverse_dependencies(&real_module.path)
            .iter()
            .map(|importer| importer.binding.binding.clone())
            .collect::<Vec<_>>(),
        vec!["direct".to_string()],
        "only the real-path import is a reverse dependency of the real path"
    );

    // References stay within each identity: the real declaration never sees
    // the symlink import, and the symlink declaration never sees the real
    // one. Both calls repeat bit-for-bit.
    let real_refs = references(&snapshot, &real, position_of(LIB_VALUE, "value", 0), true);
    assert_eq!(
        real_refs,
        vec![
            location(&real, LIB_VALUE, "value", 0),
            location(&index, INDEX_SYMLINK, "value", 0),
            location(&index, INDEX_SYMLINK, "direct", 0),
            location(&index, INDEX_SYMLINK, "direct", 1),
        ]
    );
    assert_eq!(
        references(&snapshot, &real, position_of(LIB_VALUE, "value", 0), true),
        real_refs
    );
    let link_refs = references(
        &snapshot,
        &link_uri,
        position_of(LIB_VALUE, "value", 0),
        true,
    );
    assert_eq!(
        link_refs,
        vec![
            location(&link_uri, LIB_VALUE, "value", 0),
            location(&index, INDEX_SYMLINK, "value", 1),
            location(&index, INDEX_SYMLINK, "aliased", 0),
            location(&index, INDEX_SYMLINK, "aliased", 1),
        ]
    );
}

/// A symlinked directory (`link -> .`) turns a `./link/a` re-export into a
/// chain whose every hop is a *different* lexical path for the same physical
/// file. The visited guard alone cannot stop it, so the chain depth bound
/// must: the query answers `None` instead of recursing without end.
#[cfg(unix)]
#[test]
fn symlinked_directory_reexport_chain_terminates() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let dir = project.root().join("entry/src/main/ets/pages");
    project.open(
        "entry/src/main/ets/pages/a.ets",
        "export * from './link/a';\n",
    );
    std::os::unix::fs::symlink(&dir, dir.join("link")).expect("create symlink");
    project.open(
        "entry/src/main/ets/pages/Index.ets",
        "import { missing } from './a';\nconst used = missing;\n",
    );
    let snapshot = project.snapshot_of_incomplete_project();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);

    let a_path = project.root().join("entry/src/main/ets/pages/a.ets");
    // The star chain never finds `missing`; the depth bound returns `None`
    // instead of recursing forever, and the answer is stable.
    assert!(graph.resolve_export(&a_path, "missing").is_none());
    assert!(graph.resolve_export(&a_path, "missing").is_none());
    // The importer's binding resolves to nothing rather than looping, so the
    // navigation query stays defined and falls back in-file.
    let index_path = project.root().join("entry/src/main/ets/pages/Index.ets");
    let module = graph.load(&index_path).expect("Index loads");
    let binding = module
        .tree
        .imports
        .first()
        .expect("Index imports `missing` from ./a");
    assert_eq!(binding.binding, "missing");
    assert!(graph.resolve_binding(&module, binding).is_none());
}

// ---------------------------------------------------------------------------
// Re-export chain guard (gap plan §9.16 P2: the visited path stack)
// ---------------------------------------------------------------------------

/// Write `rel` under the project root with raw bytes. An invalid-UTF-8 file is
/// a shape the resolver *finds* (the name is in the parent directory listing)
/// but cannot load, so the export-chain frame for it must return without
/// leaving anything behind on the chain's path.
fn write_raw(project: &Project, rel: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = project.root().join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create dir");
    }
    std::fs::write(&path, bytes).expect("write file");
    path
}

/// A chain guard is a *path* stack: a module stays on it only while its own
/// frame runs. Seventy sibling star re-exports that cannot be loaded must not
/// consume the depth budget of the live frame, so the branch after them still
/// resolves — the regression the leaky accumulation produced (each failed
/// `load` pushed without popping, the matching pop then removed the leaked
/// entry instead of the frame's own path).
#[test]
fn unreadable_star_branches_do_not_consume_the_live_depth_budget() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let mut barrel = String::new();
    for index in 0..70 {
        let name = format!("broken{index}.ets");
        write_raw(
            &project,
            &format!("entry/src/main/ets/pages/{name}"),
            &[0xff, 0xfe, 0x00],
        );
        barrel.push_str(&format!("export * from './broken{index}';\n"));
    }
    barrel.push_str("export * from './real';\n");
    project.open("entry/src/main/ets/pages/barrel.ets", &barrel);
    project.open(
        "entry/src/main/ets/pages/real.ets",
        "export const found = 1;\n",
    );
    let snapshot = project.snapshot_of_incomplete_project();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);

    let barrel_path = project.root().join("entry/src/main/ets/pages/barrel.ets");
    let resolved = graph
        .resolve_export(&barrel_path, "found")
        .expect("the live branch resolves after 70 unloadable branches");
    assert_eq!(
        resolved.path,
        project.root().join("entry/src/main/ets/pages/real.ets")
    );
}

/// A star diamond resolves through its first branch and stays resolvable
/// through the shared leaf on a repeated query: a module is re-enterable by a
/// sibling branch once its own frame has returned.
#[test]
fn star_diamond_resolves_the_shared_leaf() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.open(
        "entry/src/main/ets/pages/barrel.ets",
        "export * from './left';\nexport * from './right';\n",
    );
    project.open(
        "entry/src/main/ets/pages/left.ets",
        "export * from './shared';\n",
    );
    project.open(
        "entry/src/main/ets/pages/right.ets",
        "export * from './shared';\n",
    );
    project.open(
        "entry/src/main/ets/pages/shared.ets",
        "export const found = 1;\n",
    );
    let snapshot = project.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let barrel_path = project.root().join("entry/src/main/ets/pages/barrel.ets");
    let real = project.root().join("entry/src/main/ets/pages/shared.ets");

    for _ in 0..2 {
        let resolved = graph
            .resolve_export(&barrel_path, "found")
            .expect("the shared leaf resolves");
        assert_eq!(resolved.path, real);
    }
}

/// The depth bound in hop counts: a 63-hop star chain resolves, the 64th hop
/// is refused, and longer chains answer `None` (after the same amount of work)
/// instead of recursing without end.
#[test]
fn export_chain_depth_bound_is_sixty_three_hops() {
    fn chain_project(hops: usize) -> (Project, std::path::PathBuf) {
        let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
        for hop in 0..hops {
            project.open(
                &format!("entry/src/main/ets/pages/m{hop}.ets"),
                &format!("export * from './m{}';\n", hop + 1),
            );
        }
        project.open(
            &format!("entry/src/main/ets/pages/m{hops}.ets"),
            "export const found = 1;\n",
        );
        let start = project.root().join("entry/src/main/ets/pages/m0.ets");
        (project, start)
    }

    let (mut short, start) = chain_project(63);
    let snapshot = short.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    assert!(
        graph.resolve_export(&start, "found").is_some(),
        "63 hops resolve"
    );

    for hops in [64, 200] {
        let (mut long, start) = chain_project(hops);
        let snapshot = long.snapshot();
        let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
        assert!(
            graph.resolve_export(&start, "found").is_none(),
            "{hops} hops are refused by the depth bound"
        );
        assert!(
            graph.resolve_export(&start, "found").is_none(),
            "{hops} hops answer the same on a repeated query"
        );
    }
}

/// Cycles terminate: a two-module star cycle, a self re-export, and a
/// self-referential symlink all answer `None` without hanging, and a symbol
/// declared beside the cycle still resolves.
#[test]
fn export_chain_cycles_terminate() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.open(
        "entry/src/main/ets/pages/cycle.ets",
        "export * from './ping';\nexport const found = 1;\n",
    );
    project.open(
        "entry/src/main/ets/pages/ping.ets",
        "export * from './pong';\n",
    );
    project.open(
        "entry/src/main/ets/pages/pong.ets",
        "export * from './ping';\n",
    );
    project.open(
        "entry/src/main/ets/pages/self.ets",
        "export * from './self';\n",
    );
    // A file symlink to itself is found by the directory probe but cannot be
    // loaded; the chain must return, not spin.
    #[cfg(unix)]
    {
        let pages = project.root().join("entry/src/main/ets/pages");
        let self_link = pages.join("loop.ets");
        std::os::unix::fs::symlink(&self_link, &self_link).expect("create self symlink");
    }
    let snapshot = project.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let pages = project.root().join("entry/src/main/ets/pages");

    // The cycle is cut, so an absent name answers `None` deterministically.
    for entry in ["cycle.ets", "ping.ets", "pong.ets", "self.ets"] {
        assert!(
            graph
                .resolve_export(&pages.join(entry), "missing")
                .is_none(),
            "{entry} terminates without resolving `missing`"
        );
    }
    // The local declaration beside the cycle still resolves.
    let resolved = graph
        .resolve_export(&pages.join("cycle.ets"), "found")
        .expect("the local export is found before the star fallthrough");
    assert_eq!(resolved.name.as_deref(), Some("found"));

    #[cfg(unix)]
    {
        let self_link = pages.join("loop.ets");
        assert!(graph.resolve_export(&self_link, "missing").is_none());
    }
}

/// The work bound in frames: a wide reconvergent fan-out that is exhausted
/// before the query reaches its last star branch answers `None` rather than
/// exploring every route (the same graph with a shallow fan-out still
/// resolves). The depth bound alone cannot cut this graph — it is shallower
/// than 64 hops.
#[test]
fn export_chain_frame_budget_bounds_reconvergent_fan_out() {
    /// `bucket` star-exports a diamond ladder and then the module that
    /// declares `found`; the ladder exports nothing the query wants, so the
    /// search must walk all of it before the last branch is reached.
    fn fan_out_project(levels: usize) -> (Project, std::path::PathBuf) {
        let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
        for level in 0..levels {
            project.open(
                &format!("entry/src/main/ets/pages/a{level}.ets"),
                &format!("export * from './b{level}';\nexport * from './c{level}';\n"),
            );
            for branch in ["b", "c"] {
                project.open(
                    &format!("entry/src/main/ets/pages/{branch}{level}.ets"),
                    &format!("export * from './a{}';\n", level + 1),
                );
            }
        }
        project.open(
            &format!("entry/src/main/ets/pages/a{levels}.ets"),
            "export const other = 1;\n",
        );
        project.open(
            "entry/src/main/ets/pages/deep.ets",
            "export const found = 1;\n",
        );
        project.open(
            "entry/src/main/ets/pages/bucket.ets",
            "export * from './a0';\nexport * from './deep';\n",
        );
        let start = project.root().join("entry/src/main/ets/pages/bucket.ets");
        (project, start)
    }

    // 8 levels cost `2^10 - 3 = 1021` frames, well inside the budget: the
    // branch after the ladder still resolves.
    let (mut shallow, start) = fan_out_project(8);
    let snapshot = shallow.snapshot_of_incomplete_project();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let resolved = graph
        .resolve_export(&start, "found")
        .expect("a shallow ladder does not exhaust the frame budget");
    assert_eq!(
        resolved.path,
        shallow.root().join("entry/src/main/ets/pages/deep.ets")
    );

    // 12 levels cost `2^14 - 3 = 16381` frames: the budget is exhausted inside
    // the ladder, so the last branch is refused and the query answers `None`.
    // The deepest route is 26 frames, so the depth bound cannot be what cut
    // it — the bound under test is the frame budget.
    let (mut wide, start) = fan_out_project(12);
    let snapshot = wide.snapshot_of_incomplete_project();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    assert!(
        graph.resolve_export(&start, "found").is_none(),
        "a fan-out past the frame budget answers None instead of exploring every route"
    );
    assert!(graph.resolve_export(&start, "found").is_none());
}

// ---------------------------------------------------------------------------
// Cross-module import (Harmony multi-module project)
// ---------------------------------------------------------------------------

const INDEX_CROSS_MODULE: &str = "import { sharedValue } from '../../../../../feature/src/main/ets/shared';\nconst total = sharedValue + 1;\n";
const SHARED: &str = "export const sharedValue = 42;\n";

#[test]
fn cross_module_relative_import_navigates_across_modules() {
    let mut project = Project::new(&[
        ModuleSpec::module("entry", "entry/src/main/ets"),
        ModuleSpec::module("feature", "feature/src/main/ets"),
    ]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_CROSS_MODULE);
    let shared = project.open("feature/src/main/ets/shared.ets", SHARED);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(
            &snapshot,
            &index,
            position_of(INDEX_CROSS_MODULE, "sharedValue", 1)
        ),
        Some(location(&shared, SHARED, "sharedValue", 0)),
    );
    let edit = rename(
        &snapshot,
        &shared,
        position_of(SHARED, "sharedValue", 0),
        "total",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&shared, &index], &shared),
        vec![lsp_types::TextEdit {
            range: range_of(SHARED, "sharedValue", 0),
            new_text: "total".to_string(),
        }]
    );
    assert_eq!(
        edits_for(edit, &[&shared, &index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_CROSS_MODULE, "sharedValue", 0),
                new_text: "total".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_CROSS_MODULE, "sharedValue", 1),
                new_text: "total".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Circular imports
// ---------------------------------------------------------------------------

const CIRCULAR_A: &str =
    "import { fromB } from './b';\nexport function fromA(): number {\n  return fromB();\n}\n";
const CIRCULAR_B: &str =
    "import { fromA } from './a';\nexport function fromB(): number {\n  return fromA();\n}\n";

#[test]
fn circular_imports_resolve_without_hanging_or_panicking() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let a = project.open("entry/src/main/ets/pages/a.ets", CIRCULAR_A);
    let b = project.open("entry/src/main/ets/pages/b.ets", CIRCULAR_B);
    let snapshot = project.snapshot();

    // Definition crosses the cycle in both directions.
    assert_eq!(
        definition(&snapshot, &a, position_of(CIRCULAR_A, "fromB", 1)),
        Some(location(&b, CIRCULAR_B, "fromB", 0)),
    );
    assert_eq!(
        definition(&snapshot, &b, position_of(CIRCULAR_B, "fromA", 1)),
        Some(location(&a, CIRCULAR_A, "fromA", 0)),
    );
    // References from `fromA` cover the declaration, the specifier token in
    // b.ets, and its use; the cyclic import edge never hangs the query.
    assert_eq!(
        references(&snapshot, &a, position_of(CIRCULAR_A, "fromA", 0), true),
        vec![
            location(&a, CIRCULAR_A, "fromA", 0),
            location(&b, CIRCULAR_B, "fromA", 0),
            location(&b, CIRCULAR_B, "fromA", 1),
        ]
    );
    // Rename crosses the cycle too: the declaration in a.ets and the import
    // specifier in b.ets.
    let edit = rename(
        &snapshot,
        &a,
        position_of(CIRCULAR_A, "fromA", 0),
        "fromAlpha",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&a, &b], &a),
        vec![lsp_types::TextEdit {
            range: range_of(CIRCULAR_A, "fromA", 0),
            new_text: "fromAlpha".to_string(),
        }]
    );
    assert_eq!(
        edits_for(edit, &[&a, &b], &b),
        vec![
            lsp_types::TextEdit {
                range: range_of(CIRCULAR_B, "fromA", 0),
                new_text: "fromAlpha".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(CIRCULAR_B, "fromA", 1),
                new_text: "fromAlpha".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Shadow rule: a local declaration wins over an import of the same name
// ---------------------------------------------------------------------------

const INDEX_SHADOW: &str =
    "import { label } from './labels';\nconst label = 'local';\nconst out = label;\n";
const LABELS: &str = "export const label = 'imported';\n";

#[test]
fn local_declaration_shadows_the_import_for_definition() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_SHADOW);
    let labels = project.open("entry/src/main/ets/pages/labels.ets", LABELS);
    let snapshot = project.snapshot();

    // A use site of the shadowing local resolves to the local declaration,
    // never across files.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_SHADOW, "label", 2)),
        Some(location(&index, INDEX_SHADOW, "label", 1)),
    );
    // The import binding itself still navigates to the exported symbol.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_SHADOW, "label", 0)),
        Some(location(&labels, LABELS, "label", 0)),
    );
    // References of the exported symbol: declaration + the import specifier.
    // The shadowing local's use site must NOT be attributed to the import.
    assert_eq!(
        references(&snapshot, &labels, position_of(LABELS, "label", 0), true),
        vec![
            location(&labels, LABELS, "label", 0),
            location(&index, INDEX_SHADOW, "label", 0),
        ]
    );
    // Renaming the local const stays in the importing file and never touches
    // the import clause or the exporting file.
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_SHADOW, "label", 2),
        "tag",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_SHADOW, "label", 1),
                new_text: "tag".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_SHADOW, "label", 2),
                new_text: "tag".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Unresolved import: silent fallback to the in-file binding
// ---------------------------------------------------------------------------

const INDEX_UNRESOLVED: &str = "import { ghost } from './nowhere';\nconst kept = ghost;\n";

#[test]
fn unresolved_import_falls_back_to_the_import_binding() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_UNRESOLVED);
    // A same-named export in another project file. The specifier `./nowhere`
    // resolves to nothing, so a fallback that searched the project by name
    // would land on this file while the old fixture (no same-named export
    // anywhere) could never expose that bug.
    let foreign = project.open(
        "entry/src/main/ets/pages/helpers.ets",
        "export const ghost = 1;\n",
    );
    let snapshot = project.snapshot();
    assert!(
        snapshot.document(&foreign).is_some(),
        "the same-named foreign file is part of the project table"
    );

    // Definition on the binding and on its use: the import statement's
    // binding token, never a wrong file, never a panic.
    for at in [
        position_of(INDEX_UNRESOLVED, "ghost", 0),
        position_of(INDEX_UNRESOLVED, "ghost", 1),
    ] {
        assert_eq!(
            definition(&snapshot, &index, at),
            Some(location(&index, INDEX_UNRESOLVED, "ghost", 0)),
        );
    }
    assert_eq!(
        references(
            &snapshot,
            &index,
            position_of(INDEX_UNRESOLVED, "ghost", 1),
            true
        ),
        vec![
            location(&index, INDEX_UNRESOLVED, "ghost", 0),
            location(&index, INDEX_UNRESOLVED, "ghost", 1),
        ]
    );
    // An export name the target file does not export is the same silent
    // fallback (the specifier resolves, the name does not).
    let _ = &snapshot;
}

const INDEX_MISSING_EXPORT: &str = "import { absent } from './helpers';\nconst tried = absent;\n";

#[test]
fn missing_export_name_falls_back_to_the_import_binding() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_MISSING_EXPORT);
    project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    // `helpers` resolves but does not export `absent`; a *different* project
    // file does. The fallback must stay on the in-file binding, not search the
    // project for the same name.
    let foreign = project.open(
        "entry/src/main/ets/pages/other.ets",
        "export const absent = 1;\n",
    );
    let snapshot = project.snapshot();
    assert!(
        snapshot.document(&foreign).is_some(),
        "the same-named foreign file is part of the project table"
    );

    assert_eq!(
        definition(
            &snapshot,
            &index,
            position_of(INDEX_MISSING_EXPORT, "absent", 1)
        ),
        Some(location(&index, INDEX_MISSING_EXPORT, "absent", 0)),
    );
    // Rename of an unresolvable binding stays local and never touches the
    // existing helpers.ets.
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_MISSING_EXPORT, "absent", 1),
        "phantom",
    )
    .expect("valid new name")
    .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_MISSING_EXPORT, "absent", 0),
                new_text: "phantom".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_MISSING_EXPORT, "absent", 1),
                new_text: "phantom".to_string(),
            },
        ]
    );
}

// The same fallback for the imported-name token of an aliased import: an
// unresolvable specifier or a missing export name degrades to the in-file
// binding token behavior on every feature — the aliased token itself is not
// a binding, so the queries answer exactly as they do from the alias token.

const INDEX_ALIAS_UNRESOLVED: &str =
    "import { ghost as spirit } from './nowhere';\nconst kept = spirit;\n";
const INDEX_ALIAS_MISSING: &str =
    "import { absent as alias } from './helpers';\nconst tried = alias;\n";

#[test]
fn unresolved_aliased_import_falls_back_from_the_imported_name_token() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_ALIAS_UNRESOLVED);
    let snapshot = project.snapshot();
    let at = position_of(INDEX_ALIAS_UNRESOLVED, "ghost", 0);

    // Definition lands on the binding token (the alias), never a wrong file.
    assert_eq!(
        definition(&snapshot, &index, at),
        Some(location(&index, INDEX_ALIAS_UNRESOLVED, "spirit", 0)),
    );
    // References equal the alias token's answer: the binding and its use.
    assert_eq!(
        references(&snapshot, &index, at, true),
        vec![
            location(&index, INDEX_ALIAS_UNRESOLVED, "spirit", 0),
            location(&index, INDEX_ALIAS_UNRESOLVED, "spirit", 1),
        ]
    );
    // Rename degrades to the local binding rename: the alias and its use,
    // the specifier token (which spells the never-resolved import) untouched.
    let edit = rename(&snapshot, &index, at, "wraith")
        .expect("valid new name")
        .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_ALIAS_UNRESOLVED, "spirit", 0),
                new_text: "wraith".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_ALIAS_UNRESOLVED, "spirit", 1),
                new_text: "wraith".to_string(),
            },
        ]
    );
    // prepareRename matches that degraded set: the placeholder is the alias
    // the rename rewrites, not the caret word `ghost`.
    assert_eq!(
        prepare_rename(&snapshot, &index, at),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(INDEX_ALIAS_UNRESOLVED, "ghost", 0),
            placeholder: "spirit".to_string(),
        })
    );
}

#[test]
fn missing_export_aliased_import_falls_back_from_the_imported_name_token() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_ALIAS_MISSING);
    project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();
    let at = position_of(INDEX_ALIAS_MISSING, "absent", 0);

    assert_eq!(
        definition(&snapshot, &index, at),
        Some(location(&index, INDEX_ALIAS_MISSING, "alias", 0)),
    );
    assert_eq!(
        references(&snapshot, &index, at, true),
        vec![
            location(&index, INDEX_ALIAS_MISSING, "alias", 0),
            location(&index, INDEX_ALIAS_MISSING, "alias", 1),
        ]
    );
    let edit = rename(&snapshot, &index, at, "phantom")
        .expect("valid new name")
        .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_ALIAS_MISSING, "alias", 0),
                new_text: "phantom".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_ALIAS_MISSING, "alias", 1),
                new_text: "phantom".to_string(),
            },
        ]
    );
}

// The keyed star re-export (`export * as grp`) makes the imported-name token
// of `import { grp as g }` a whole-module anchor: it navigates exactly like
// the alias token, and a rename from it degrades to the binding's local
// rename set — the alias and its uses change, the specifier token (the caret
// word `grp`) does not, so the import stays bound (a module target has no
// declaration to rename).

const INDEX_STAR_AS_KEYED: &str = "import { grp as g } from './starry';\nconst x = g;\n";
const STARRY: &str = "export * as grp from './inner';\n";
const STAR_INNER: &str = "export const thing = 1;\n";

#[test]
fn keyed_star_export_imported_name_renames_the_local_alias() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_STAR_AS_KEYED);
    project.open("entry/src/main/ets/pages/starry.ets", STARRY);
    let star_inner = project.open("entry/src/main/ets/pages/inner.ets", STAR_INNER);
    let snapshot = project.snapshot();
    // Both tokens of the aliased binding land on the whole-module target.
    let module_location = module_location(&star_inner, STAR_INNER, "export");
    assert_eq!(
        definition(
            &snapshot,
            &index,
            position_of(INDEX_STAR_AS_KEYED, "grp", 0)
        ),
        Some(module_location.clone()),
    );
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_STAR_AS_KEYED, "g", 0)),
        Some(module_location),
    );
    // A rename from the imported-name token rewrites the local alias and its
    // uses — never the specifier token, so `grp` keeps spelling the export.
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_STAR_AS_KEYED, "grp", 0),
        "nn",
    )
    .expect("valid new name")
    .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_STAR_AS_KEYED, "g", 0),
                new_text: "nn".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_STAR_AS_KEYED, "g", 1),
                new_text: "nn".to_string(),
            },
        ]
    );
    // prepareRename keeps protocol consistency with that edit set: the
    // placeholder is the token the rename rewrites (`g`, the local alias),
    // not the caret word `grp` (a whole-module target renames the local
    // binding only). The reported range stays the identifier under the
    // caret.
    assert_eq!(
        prepare_rename(
            &snapshot,
            &index,
            position_of(INDEX_STAR_AS_KEYED, "grp", 0)
        ),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(INDEX_STAR_AS_KEYED, "grp", 0),
            placeholder: "g".to_string(),
        })
    );
    // The alias token's own placeholder is its name, unchanged.
    assert_eq!(
        prepare_rename(&snapshot, &index, position_of(INDEX_STAR_AS_KEYED, "g", 0)),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(INDEX_STAR_AS_KEYED, "g", 0),
            placeholder: "g".to_string(),
        })
    );
}

// ---------------------------------------------------------------------------
// Same-name alias: `import { val as val }` binds through two distinct tokens
// ---------------------------------------------------------------------------

// The two specifier tokens spell the same word, but they are two separate
// spans: the imported-name token (before `as`) and the alias token (after
// `as`). Aliasedness is a span property, not a name property, so the
// documented rename rules hold exactly as for `import { a as b }`:
// * FullChain (from the declaration or the imported-name token) rewrites
//   the declaration and the imported-name token; the alias token and its
//   uses keep spelling the local name, so the import stays bound;
// * from the alias token or a use site the rename stays local (alias +
//   uses), never rewriting the imported-name token or the declaration.

const INDEX_SAME_ALIAS: &str = "import { val as val } from './vals';\nconst used = val;\n";
const VALS: &str = "export const val = 1;\nconst check = val;\n";

#[test]
fn same_name_alias_full_chain_rename_from_the_declaration_side() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_SAME_ALIAS);
    let vals = project.open("entry/src/main/ets/pages/vals.ets", VALS);
    let snapshot = project.snapshot();

    // Renaming the exported `val` rewrites the declaration and vals.ets's
    // own use, plus the imported-name token in Index.ets — and nothing
    // else: the alias token and its use keep `val` (the local binding),
    // producing `import { renamed as val }`.
    let edit = rename(&snapshot, &vals, position_of(VALS, "val", 0), "renamed")
        .expect("valid new name")
        .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&vals, &index], &vals),
        vec![
            lsp_types::TextEdit {
                range: range_of(VALS, "val", 0),
                new_text: "renamed".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(VALS, "val", 1),
                new_text: "renamed".to_string(),
            },
        ]
    );
    assert_eq!(
        edits_for(edit, &[&vals, &index], &index),
        vec![lsp_types::TextEdit {
            // Only the imported-name token: `import { renamed as val }`.
            range: range_of(INDEX_SAME_ALIAS, "val", 0),
            new_text: "renamed".to_string(),
        }]
    );
}

#[test]
fn same_name_alias_full_chain_rename_from_the_imported_name_token() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_SAME_ALIAS);
    let vals = project.open("entry/src/main/ets/pages/vals.ets", VALS);
    let snapshot = project.snapshot();

    // The imported-name token (occurrence 0) renames with the whole chain,
    // like any aliased specifier token.
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_SAME_ALIAS, "val", 0),
        "relay",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&vals, &index], &vals),
        vec![
            lsp_types::TextEdit {
                range: range_of(VALS, "val", 0),
                new_text: "relay".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(VALS, "val", 1),
                new_text: "relay".to_string(),
            },
        ]
    );
    assert_eq!(
        edits_for(edit, &[&vals, &index], &index),
        vec![lsp_types::TextEdit {
            range: range_of(INDEX_SAME_ALIAS, "val", 0),
            new_text: "relay".to_string(),
        }]
    );
}

#[test]
fn same_name_alias_renames_locally_from_the_alias_token_and_its_uses() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_SAME_ALIAS);
    project.open("entry/src/main/ets/pages/vals.ets", VALS);
    let snapshot = project.snapshot();

    // From the alias token (occurrence 1) and from a use site (occurrence
    // 2): the local rename set — alias and uses change, the imported-name
    // token and the declaration stay, producing `import { val as marked }`.
    for at in [
        position_of(INDEX_SAME_ALIAS, "val", 1),
        position_of(INDEX_SAME_ALIAS, "val", 2),
    ] {
        let edit = rename(&snapshot, &index, at, "marked")
            .expect("valid new name")
            .expect("renamable binding");
        assert_eq!(
            edits_for(edit, &[&index], &index),
            vec![
                lsp_types::TextEdit {
                    range: range_of(INDEX_SAME_ALIAS, "val", 1),
                    new_text: "marked".to_string(),
                },
                lsp_types::TextEdit {
                    range: range_of(INDEX_SAME_ALIAS, "val", 2),
                    new_text: "marked".to_string(),
                },
            ]
        );
    }
}

// The unresolved form degrades the same way: renaming the same-name
// imported-name token (`val` in `import { val as val } from './nowhere'`)
// yields the binding's local rename set — the alias and its uses change,
// the imported-name token (the caret word) does not, so the import clause
// keeps spelling the never-resolved imported name.

const INDEX_SAME_ALIAS_UNRESOLVED: &str =
    "import { val as val } from './nowhere';\nconst used = val;\n";

#[test]
fn unresolved_same_name_alias_degrades_to_the_local_alias_rename() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(
        "entry/src/main/ets/pages/Index.ets",
        INDEX_SAME_ALIAS_UNRESOLVED,
    );
    let snapshot = project.snapshot();

    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_SAME_ALIAS_UNRESOLVED, "val", 0),
        "marked",
    )
    .expect("valid new name")
    .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            // The alias token and the use — never the imported-name token.
            lsp_types::TextEdit {
                range: range_of(INDEX_SAME_ALIAS_UNRESOLVED, "val", 1),
                new_text: "marked".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_SAME_ALIAS_UNRESOLVED, "val", 2),
                new_text: "marked".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Default import: the declaration side of an anonymous default names no token
// ---------------------------------------------------------------------------

// `import dflt from './defaults'` binds the exported name `default`. For
// `export default 2;` the export site has no name token: its declaration
// occurrence is an empty span, and no rename edit may target an empty span
// (inserting there would splice the new name into the declaration text).
// The rename rewrites the alias — for a default import the specifier token
// doubles as the alias token — and the alias's uses only; the module keeps
// exporting the nameless default.

const INDEX_DEFAULT: &str = "import dflt from './defaults';\nconst used = dflt;\n";
const DEFAULTS_ANON: &str = "export default 2;\n";

#[test]
fn anonymous_default_rename_never_edits_the_empty_declaration_span() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_DEFAULT);
    let defaults = project.open("entry/src/main/ets/pages/defaults.ets", DEFAULTS_ANON);
    let snapshot = project.snapshot();

    // From the alias token and from its use alike: only this file changes.
    for at in [
        position_of(INDEX_DEFAULT, "dflt", 0),
        position_of(INDEX_DEFAULT, "dflt", 1),
    ] {
        let edit = rename(&snapshot, &index, at, "duo")
            .expect("valid new name")
            .expect("renamable binding");
        assert_eq!(
            edits_for(edit, &[&index], &index),
            vec![
                lsp_types::TextEdit {
                    range: range_of(INDEX_DEFAULT, "dflt", 0),
                    new_text: "duo".to_string(),
                },
                lsp_types::TextEdit {
                    range: range_of(INDEX_DEFAULT, "dflt", 1),
                    new_text: "duo".to_string(),
                },
            ]
        );
    }
    // No edit may carry the empty declaration span (line 0, column 0 of
    // defaults.ets), whatever else the edit set contains.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_DEFAULT, "dflt", 0)),
        Some(lsp_types::Location {
            uri: defaults.parse().expect("valid URI"),
            range: lsp_types::Range {
                start: lsp_types::Position::new(0, 0),
                end: lsp_types::Position::new(0, 0),
            },
        }),
    );
}

// ---------------------------------------------------------------------------
// Default import of a named declaration: a real name token renames
// ---------------------------------------------------------------------------

// `export default function handler() {}` has a real identifier at the
// declaration side: the FullChain rename rewrites the declaration name, the
// specifier token (which doubles as the local alias), and the alias's uses —
// initiated from the declaration or from the import alike.

const INDEX_DEFAULT_NAMED: &str = "import dflt from './handlers';\nconst out = dflt;\n";
const HANDLERS_NAMED: &str = "export default function handler() {\n  return 1;\n}\n";

#[test]
fn named_default_rename_rewrites_the_declaration_and_the_binding() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_DEFAULT_NAMED);
    let handlers = project.open("entry/src/main/ets/pages/handlers.ets", HANDLERS_NAMED);
    let snapshot = project.snapshot();

    // From the declaration: the function name changes and the default
    // import follows (`import reply from './handlers'`).
    let edit = rename(
        &snapshot,
        &handlers,
        position_of(HANDLERS_NAMED, "handler", 0),
        "reply",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&handlers, &index], &handlers),
        vec![lsp_types::TextEdit {
            range: range_of(HANDLERS_NAMED, "handler", 0),
            new_text: "reply".to_string(),
        }]
    );
    assert_eq!(
        edits_for(edit, &[&handlers, &index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_DEFAULT_NAMED, "dflt", 0),
                new_text: "reply".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_DEFAULT_NAMED, "dflt", 1),
                new_text: "reply".to_string(),
            },
        ]
    );

    // From the import binding: the same full chain.
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_DEFAULT_NAMED, "dflt", 0),
        "reply",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&handlers, &index], &handlers),
        vec![lsp_types::TextEdit {
            range: range_of(HANDLERS_NAMED, "handler", 0),
            new_text: "reply".to_string(),
        }]
    );
    assert_eq!(
        edits_for(edit, &[&handlers, &index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_DEFAULT_NAMED, "dflt", 0),
                new_text: "reply".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_DEFAULT_NAMED, "dflt", 1),
                new_text: "reply".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Re-exports through a barrel module and namespace imports
// ---------------------------------------------------------------------------

const INDEX_BARREL: &str = "import { inner } from './barrel';\nconst got = inner();\n";
const BARREL: &str = "export { inner } from './inner';\nexport * from './extra';\n";
const INNER: &str = "export function inner(): number {\n  return 1;\n}\n";
const EXTRA: &str = "export const extra = 9;\n";

#[test]
fn re_exported_symbols_resolve_to_the_declaring_file() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_BARREL);
    let barrel = project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let inner = project.open("entry/src/main/ets/pages/inner.ets", INNER);
    project.open("entry/src/main/ets/pages/extra.ets", EXTRA);
    let snapshot = project.snapshot();

    // A barrel-hop use answers its importing binding. The graph still resolves
    // that binding through the re-export chain to the declaring file.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_BARREL, "inner", 1)),
        Some(location(&index, INDEX_BARREL, "inner", 0)),
    );
    // References from the declaration reach through the barrel to the final
    // importer (declaration first, then by URI and position).
    assert_eq!(
        references(&snapshot, &inner, position_of(INNER, "inner", 0), true),
        vec![
            location(&inner, INNER, "inner", 0),
            location(&index, INDEX_BARREL, "inner", 0),
            location(&index, INDEX_BARREL, "inner", 1),
            location(&barrel, BARREL, "inner", 0),
        ]
    );
    // Renaming the symbol rewrites the barrel's re-export specifier too.
    let edit = rename(&snapshot, &inner, position_of(INNER, "inner", 0), "core")
        .expect("valid new name")
        .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&index, &barrel, &inner], &inner),
        vec![lsp_types::TextEdit {
            range: range_of(INNER, "inner", 0),
            new_text: "core".to_string(),
        }]
    );
    assert_eq!(
        edits_for(edit.clone(), &[&index, &barrel, &inner], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_BARREL, "inner", 0),
                new_text: "core".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_BARREL, "inner", 1),
                new_text: "core".to_string(),
            },
        ]
    );
    assert_eq!(
        edits_for(edit, &[&index, &barrel, &inner], &barrel),
        vec![lsp_types::TextEdit {
            range: range_of(BARREL, "inner", 0),
            new_text: "core".to_string(),
        }]
    );
}

const INDEX_NAMESPACE: &str = "import * as utils from './utils';\nconst done = utils.ready;\n";
const UTILS: &str = "export const ready = true;\n";

#[test]
fn namespace_import_binding_navigates_to_the_module_file() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_NAMESPACE);
    let utils = project.open("entry/src/main/ets/pages/utils.ets", UTILS);
    let snapshot = project.snapshot();

    // The namespace alias navigates to the target module's complete span.
    assert_eq!(
        definition(&snapshot, &index, position_of(INDEX_NAMESPACE, "utils", 0)),
        Some(module_location(&utils, UTILS, "export")),
    );
    // Renaming a namespace alias stays in the importing file. (The whole
    // occurrence list of `utils` includes the `./utils` specifier string;
    // occurrence 2 is the receiver use.)
    let edit = rename(
        &snapshot,
        &index,
        position_of(INDEX_NAMESPACE, "utils", 2),
        "tools",
    )
    .expect("valid new name")
    .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&index], &index),
        vec![
            lsp_types::TextEdit {
                range: range_of(INDEX_NAMESPACE, "utils", 0),
                new_text: "tools".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(INDEX_NAMESPACE, "utils", 2),
                new_text: "tools".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Freshness: queries always compute from the latest snapshot
// ---------------------------------------------------------------------------

const FRESHNESS_A_BEFORE: &str = "export const value = 1;\n";
const FRESHNESS_A_AFTER: &str = "export const renamed = 1;\n";
const FRESHNESS_B: &str = "import { value } from './dep';\nconst current = value;\n";

#[test]
fn editing_the_dependency_file_updates_the_next_snapshot() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let dep = project.open("entry/src/main/ets/pages/dep.ets", FRESHNESS_A_BEFORE);
    let user = project.open("entry/src/main/ets/pages/user.ets", FRESHNESS_B);
    let before = project.snapshot();
    assert_eq!(
        definition(&before, &user, position_of(FRESHNESS_B, "value", 1)),
        Some(location(&dep, FRESHNESS_A_BEFORE, "value", 0)),
    );

    // The dependency file renames its export; the importer now binds a name
    // the target no longer exports.
    project.edit("entry/src/main/ets/pages/dep.ets", FRESHNESS_A_AFTER);
    let after = project.snapshot();

    // The new snapshot reflects the edit: resolution falls back silently.
    assert_eq!(
        definition(&after, &user, position_of(FRESHNESS_B, "value", 1)),
        Some(location(&user, FRESHNESS_B, "value", 0)),
    );
    // The captured snapshot keeps its own view (immutability).
    assert_eq!(
        definition(&before, &user, position_of(FRESHNESS_B, "value", 1)),
        Some(location(&dep, FRESHNESS_A_BEFORE, "value", 0)),
    );

    // Per-file revisions move only for the edited file (the invalidation
    // primitive for a future reverse-closure cache).
    let dep_id = before.file_id(&dep).expect("dep file id");
    let user_id = before.file_id(&user).expect("user file id");
    let dep_before = before.file_revision(dep_id).expect("dep revision");
    let user_before = before.file_revision(user_id).expect("user revision");
    let dep_after = after.file_revision(dep_id).expect("dep revision");
    let user_after = after.file_revision(user_id).expect("user revision");
    assert!(dep_after > dep_before, "dependency revision must move");
    assert_eq!(user_after, user_before, "importer revision must not move");
}

#[test]
fn rename_errors_are_unchanged_for_unresolvable_positions() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", INDEX_SHADOW);
    project.open("entry/src/main/ets/pages/labels.ets", LABELS);
    let snapshot = project.snapshot();

    // A keyword never renames.
    let keyword = position_of(INDEX_SHADOW, "const", 0);
    assert_eq!(
        rename(&snapshot, &index, keyword, "x"),
        Err(RenameError::Invalid(InvalidRename(
            "cannot rename the reserved word 'const'".to_string()
        )))
    );
    // An invalid new name is rejected before anything else.
    assert_eq!(
        rename(
            &snapshot,
            &index,
            position_of(INDEX_SHADOW, "label", 0),
            "1bad"
        ),
        Err(RenameError::Invalid(InvalidRename(
            "'1bad' is not a valid ArkTS identifier".to_string()
        )))
    );
}

// ---------------------------------------------------------------------------
// Export-through-import (the `@kit.*` barrel shape): `import { X } …;
// export { X };` forwards the binding, and resolution reaches the declaration
// the forwarded binding names — not the barrel, and not the import site.
// ---------------------------------------------------------------------------

const FORWARD_IMPL: &str = "export const forwarded = 1;\n";
const FORWARD_BARREL: &str = "import { forwarded } from './impl';\nexport { forwarded };\n";
const FORWARD_PAGE: &str = "import { forwarded } from './barrel';\nconst total = forwarded + 1;\n";

/// The base barrel: the page's import resolves through the barrel's
/// import-forwarded export to the declaration in `impl.ets`. The `definition`
/// feature, the module graph and the DefMap all answer the one identity.
#[test]
fn an_import_forwarded_export_resolves_to_the_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", FORWARD_IMPL);
    let barrel_path = project.write("entry/src/main/ets/pages/barrel.ets", FORWARD_BARREL);
    let barrel = project.open("entry/src/main/ets/pages/barrel.ets", FORWARD_BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", FORWARD_PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    // A barrel-hop use answers its importing binding; the binding token itself
    // reaches the declaration.
    assert_eq!(
        definition(&snapshot, &page, position_of(FORWARD_PAGE, "forwarded", 1)),
        Some(location(&page, FORWARD_PAGE, "forwarded", 0)),
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(FORWARD_PAGE, "forwarded", 0)),
        Some(location(&impl_uri, FORWARD_IMPL, "forwarded", 0)),
    );
    // From inside the barrel, both spellings — the forwarded import binding and
    // the export-list name — reach the same declaration.
    assert_eq!(
        definition(
            &snapshot,
            &barrel,
            position_of(FORWARD_BARREL, "forwarded", 0)
        ),
        Some(location(&impl_uri, FORWARD_IMPL, "forwarded", 0)),
    );
    assert_eq!(
        definition(
            &snapshot,
            &barrel,
            position_of(FORWARD_BARREL, "forwarded", 1)
        ),
        Some(location(&impl_uri, FORWARD_IMPL, "forwarded", 0)),
    );

    // The graph and the DefMap agree on the identity the feature answered.
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let page_path = project.root().join("entry/src/main/ets/pages/page.ets");
    let page_file = graph.load(&page_path).expect("the page loads");
    let binding = page_file
        .tree
        .imports
        .first()
        .expect("the page has one binding");
    let resolved = graph
        .resolve_binding(&page_file, binding)
        .expect("the barrel forwards `forwarded`");
    assert_eq!(resolved.path, impl_path);
    // "export const forwarded = 1;\n": the declaration's own name token.
    assert_eq!(
        resolved.name_range,
        arkts_lsp::text::TextRange::new(13u32.into(), 22u32.into())
    );
    let def = graph
        .resolve_binding_def(&page_file, binding)
        .expect("the same identity at the DefMap level");
    assert_eq!(def.file.path, impl_path);
    assert_eq!(def.id.map(|id| id.index()), Some(0));
    assert!(!def.module_target);

    // The barrel itself is a real file identity, not an alias of `impl`.
    assert_ne!(path_to_uri(&barrel_path), impl_uri);
}

/// An aliased forwarding changes both directions independently: the barrel
/// imports `original as alias` and exports it as `shown`, so the page's
/// `shown` reaches `original` in the declaring file.
#[test]
fn an_import_forwarded_alias_reaches_the_forwarded_name() {
    const IMPL: &str = "export const original = 1;\n";
    const BARREL: &str =
        "import { original as alias } from './impl';\nexport { alias as shown };\n";
    const PAGE: &str = "import { shown } from './barrel';\nconst total = shown + 1;\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "shown", 1)),
        Some(location(&page, PAGE, "shown", 0)),
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "shown", 0)),
        Some(location(&impl_uri, IMPL, "original", 0)),
    );
}

/// A default binding forwards the same way: `export { Thing }` after
/// `import Thing from './impl'` reaches the declaration the default export
/// names.
#[test]
fn an_import_forwarded_default_reaches_the_declaration() {
    const IMPL: &str = "export default class Thing {}\n";
    const BARREL: &str = "import Thing from './impl';\nexport { Thing };\n";
    const PAGE: &str = "import { Thing } from './barrel';\nconst made = new Thing();\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "Thing", 1)),
        Some(location(&page, PAGE, "Thing", 0)),
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "Thing", 0)),
        Some(location(&impl_uri, IMPL, "Thing", 0)),
    );
}

/// A two-barrel import-forwarding cycle terminates: the name the cycle carries
/// answers `None` (the path guard refuses to re-enter a module), while a
/// declaration beside the cycle still resolves.
#[test]
fn an_import_forwarding_cycle_terminates() {
    const A: &str = "import { X } from './b';\nexport { X };\nexport const beside = 1;\n";
    const B: &str = "import { X } from './a';\nexport { X };\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let a = project.write("entry/src/main/ets/pages/a.ets", A);
    project.open("entry/src/main/ets/pages/b.ets", B);
    let snapshot = project.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);

    assert!(
        graph.resolve_export(&a, "X").is_none(),
        "the cycle is cut, not resolved to a wrong location"
    );
    assert!(
        graph.resolve_export(&a, "X").is_none(),
        "a repeated query answers the same"
    );
    assert!(
        graph
            .resolve_export(&a, "beside")
            .is_some_and(|resolved| resolved.name.as_deref() == Some("beside")),
        "the declaration beside the cycle still resolves"
    );
}

/// The forwarding chain shares the export chain's depth and frame budgets: a
/// 63-hop forwarding barrel resolves, the 64th hop is refused, and a longer
/// chain answers `None` instead of recursing without end. (Each hop is one
/// frame, the same accounting the star chain uses, so the bound is the same
/// number of hops.)
#[test]
fn an_import_forwarding_chain_shares_the_export_depth_budget() {
    fn chain_project(hops: usize) -> (Project, std::path::PathBuf) {
        let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
        for hop in 0..hops {
            project.open(
                &format!("entry/src/main/ets/pages/m{hop}.ets"),
                &format!(
                    "import {{ found }} from './m{}';\nexport {{ found }};\n",
                    hop + 1
                ),
            );
        }
        project.open(
            &format!("entry/src/main/ets/pages/m{hops}.ets"),
            "export const found = 1;\n",
        );
        let start = project.root().join("entry/src/main/ets/pages/m0.ets");
        (project, start)
    }

    let (mut short, start) = chain_project(63);
    let snapshot = short.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    assert!(
        graph.resolve_export(&start, "found").is_some(),
        "63 forwarding hops resolve"
    );

    for hops in [64, 200] {
        let (mut long, start) = chain_project(hops);
        let snapshot = long.snapshot();
        let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
        assert!(
            graph.resolve_export(&start, "found").is_none(),
            "{hops} forwarding hops are refused by the depth bound"
        );
    }
}

/// References and rename follow the forwarded export: the barrel's import
/// specifier *and* its export-list name are occurrences of the declaration, and
/// renaming the declaration rewrites both barrel tokens plus the page's
/// binding and use.
#[test]
fn references_and_rename_follow_an_import_forwarded_export() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_uri = project.open("entry/src/main/ets/pages/impl.ets", FORWARD_IMPL);
    let barrel = project.open("entry/src/main/ets/pages/barrel.ets", FORWARD_BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", FORWARD_PAGE);
    let snapshot = project.snapshot();

    assert_eq!(
        references(
            &snapshot,
            &impl_uri,
            position_of(FORWARD_IMPL, "forwarded", 0),
            true
        ),
        vec![
            location(&impl_uri, FORWARD_IMPL, "forwarded", 0),
            location(&barrel, FORWARD_BARREL, "forwarded", 0),
            location(&barrel, FORWARD_BARREL, "forwarded", 1),
            location(&page, FORWARD_PAGE, "forwarded", 0),
            location(&page, FORWARD_PAGE, "forwarded", 1),
        ]
    );

    let edit = rename(
        &snapshot,
        &impl_uri,
        position_of(FORWARD_IMPL, "forwarded", 0),
        "fwd",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_for(edit.clone(), &[&barrel, &impl_uri, &page], &barrel),
        vec![
            lsp_types::TextEdit {
                range: range_of(FORWARD_BARREL, "forwarded", 0),
                new_text: "fwd".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(FORWARD_BARREL, "forwarded", 1),
                new_text: "fwd".to_string(),
            },
        ]
    );
    assert_eq!(
        edits_for(edit, &[&barrel, &impl_uri, &page], &page),
        vec![
            lsp_types::TextEdit {
                range: range_of(FORWARD_PAGE, "forwarded", 0),
                new_text: "fwd".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(FORWARD_PAGE, "forwarded", 1),
                new_text: "fwd".to_string(),
            },
        ]
    );
}

/// Fail closed: a barrel that forwards a binding whose downstream export does
/// not exist resolves to nothing. The definition falls back to the in-file
/// import binding — never to a wrong file, and never to the barrel's own
/// export-list token as if it were the declaration.
#[test]
fn an_import_forwarded_export_that_resolves_nowhere_fails_closed() {
    const IMPL: &str = "export const present = 1;\n";
    const BARREL: &str = "import { missing } from './impl';\nexport { missing };\n";
    const PAGE: &str = "import { missing } from './barrel';\nconst total = missing + 1;\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "missing", 1)),
        Some(location(&page, PAGE, "missing", 0)),
        "an unresolvable forwarded export falls back to the import site"
    );
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    assert!(
        graph
            .resolve_export(Path::new(&impl_uri), "missing")
            .is_none(),
        "the declaring file really has no `missing` export"
    );
    assert!(
        graph
            .resolve_export(
                &project.root().join("entry/src/main/ets/pages/barrel.ets"),
                "missing"
            )
            .is_none(),
        "the barrel must not invent a declaration for the forwarded name"
    );
}

/// The `type` modifier narrows the space a clause exports, not the identity it
/// names: `import { Forwarded } …; export type { Forwarded };` and
/// `export type { Forwarded } from '…'` both reach the declaration in
/// `impl.ets` — from the importer's type-position use, from both tokens of the
/// forwarding barrel, and at the graph level. A type position navigates exactly
/// like a value position.
#[test]
fn a_type_only_export_clause_reaches_the_declaration_like_the_value_spelling() {
    const IMPL: &str = "export interface Forwarded {\n  id: number;\n}\n";
    const FORWARD_BARREL: &str =
        "import { Forwarded } from './impl';\nexport type { Forwarded };\n";
    const DIRECT_BARREL: &str = "export type { Forwarded } from './impl';\n";
    const PAGE: &str =
        "import { Forwarded } from './forward_barrel';\nconst value: Forwarded = { id: 1 };\n";
    const DIRECT_PAGE: &str =
        "import { Forwarded } from './direct_barrel';\nconst value: Forwarded = { id: 1 };\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    let direct_barrel_path =
        project.write("entry/src/main/ets/pages/direct_barrel.ets", DIRECT_BARREL);
    let forward_barrel = project.open(
        "entry/src/main/ets/pages/forward_barrel.ets",
        FORWARD_BARREL,
    );
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let direct_page = project.open("entry/src/main/ets/pages/direct_page.ets", DIRECT_PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    // A barrel-hop use answers the importer binding. The binding token and both
    // tokens of the forwarding barrel reach the declaration in `impl.ets`.
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "Forwarded", 1)),
        Some(location(&page, PAGE, "Forwarded", 0)),
    );
    for (uri, source, occurrence) in [
        (&page, PAGE, 0),
        (&forward_barrel, FORWARD_BARREL, 0),
        (&forward_barrel, FORWARD_BARREL, 1),
    ] {
        assert_eq!(
            definition(&snapshot, uri, position_of(source, "Forwarded", occurrence)),
            Some(location(&impl_uri, IMPL, "Forwarded", 0)),
            "{uri} occurrence {occurrence}",
        );
    }
    assert_eq!(
        definition(
            &snapshot,
            &direct_page,
            position_of(DIRECT_PAGE, "Forwarded", 1)
        ),
        Some(location(&direct_page, DIRECT_PAGE, "Forwarded", 0)),
        "the page keeps its importing binding across the direct re-export hop",
    );

    // The graph answers one identity for both barrels, and it is a
    // declaration, not a module target.
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    for barrel in [
        project
            .root()
            .join("entry/src/main/ets/pages/forward_barrel.ets"),
        direct_barrel_path,
    ] {
        let resolved = graph
            .resolve_export(&barrel, "Forwarded")
            .unwrap_or_else(|| panic!("{} exports `Forwarded`", barrel.display()));
        assert_eq!(resolved.path, impl_path, "{}", barrel.display());
        assert_eq!(
            resolved.name.as_deref(),
            Some("Forwarded"),
            "{}",
            barrel.display()
        );
        assert!(!resolved.module_target, "{}", barrel.display());
    }
}

/// One list, two declarations: `export { forwarded, type Other };` names the
/// value binding `forwarded` in `impl.ets` and the type binding `Other` in
/// `other.ets`. Each entry forwards on its own — the inline `type` marker does
/// not re-point the entry beside it, and the type-marked entry still resolves.
#[test]
fn a_mixed_export_list_forwards_each_entry_to_its_own_declaration() {
    const IMPL: &str = "export const forwarded = 1;\n";
    const OTHER: &str = "export interface Other {\n  id: number;\n}\n";
    const BARREL: &str = "import { forwarded } from './impl';\n\
                           import { Other } from './other';\n\
                           export { forwarded, type Other };\n";
    const PAGE: &str = "import { forwarded, Other } from './barrel';\n\
                        const total = forwarded + 1;\n\
                        const value: Other = { id: 1 };\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    let other_path = project.write("entry/src/main/ets/pages/other.ets", OTHER);
    let barrel = project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let other_uri = path_to_uri(&other_path);
    let snapshot = project.snapshot();

    for needle in ["forwarded", "Other"] {
        assert_eq!(
            definition(&snapshot, &page, position_of(PAGE, needle, 1)),
            Some(location(&page, PAGE, needle, 0)),
            "{page}: {needle} use"
        );
    }
    for (uri, source, needle, occurrence, target_uri, target_source, target) in [
        (
            &barrel,
            BARREL,
            "forwarded",
            1,
            &impl_uri,
            IMPL,
            "forwarded",
        ),
        (&barrel, BARREL, "Other", 1, &other_uri, OTHER, "Other"),
    ] {
        assert_eq!(
            definition(&snapshot, uri, position_of(source, needle, occurrence)),
            Some(location(target_uri, target_source, target, 0)),
            "{uri}: {needle} occurrence {occurrence}",
        );
    }
}

/// An import-forwarded diamond: `top` forwards `found` through two barrels,
/// `left` and `right`, that each forward the one binding from `shared`. Both
/// routes reconverge on the one declaration and answer the same location, and a
/// repeated query stays resolvable — `shared` is re-enterable by the sibling
/// route once its own frame has returned, which a permanent visited set would
/// forbid.
#[test]
fn an_import_forwarded_diamond_reaches_the_shared_declaration() {
    const SHARED: &str = "export const found = 1;\n";
    const LEFT: &str = "import { found } from './shared';\nexport { found };\n";
    const RIGHT: &str = "import { found } from './shared';\nexport { found };\n";
    const TOP: &str = "import { found } from './left';\nexport { found };\n\
                       import { found as other } from './right';\nexport { other };\n";
    const PAGE: &str = "import { found, other } from './top';\nconst total = found + other;\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let shared_path = project.write("entry/src/main/ets/pages/shared.ets", SHARED);
    project.open("entry/src/main/ets/pages/left.ets", LEFT);
    project.open("entry/src/main/ets/pages/right.ets", RIGHT);
    project.open("entry/src/main/ets/pages/top.ets", TOP);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let snapshot = project.snapshot();

    // Both barrel-hop uses answer their importing bindings. The graph still
    // reconverges both routes on the one declaration in `shared.ets`.
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "found", 1)),
        Some(location(&page, PAGE, "found", 0)),
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "other", 1)),
        Some(location(&page, PAGE, "other", 0)),
    );

    // The graph reconverges on the same declaration on a repeated query, and
    // terminates: the second route re-enters `shared` after the first frame
    // returned.
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let top_path = project.root().join("entry/src/main/ets/pages/top.ets");
    for _ in 0..2 {
        for name in ["found", "other"] {
            let resolved = graph
                .resolve_export(&top_path, name)
                .unwrap_or_else(|| panic!("`{name}` resolves through the diamond"));
            assert_eq!(resolved.path, shared_path, "{name}");
            assert_eq!(resolved.name.as_deref(), Some("found"), "{name}");
        }
    }
}

/// A named import of the default export forwards on its own: the barrel's
/// `import { default as forwarded }` binds the target's `default`, and
/// `export { forwarded as renamed }` forwards it. The page's `renamed` reaches
/// the declaration the default export names — from the page's binding and use,
/// and from the barrel's import and export-list *name* tokens.
#[test]
fn an_aliased_default_import_forwarded_export_reaches_the_declaration() {
    const IMPL: &str = "export default class Thing {}\n";
    const BARREL: &str =
        "import { default as forwarded } from './impl';\nexport { forwarded as renamed };\n";
    const PAGE: &str = "import { renamed } from './barrel';\nconst made = new renamed();\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    let barrel = project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    // The page's use keeps its binding identity; the binding token and the
    // barrel's name tokens reach the default declaration.
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "renamed", 1)),
        Some(location(&page, PAGE, "renamed", 0)),
        "the page use keeps its importing binding",
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "renamed", 0)),
        Some(location(&impl_uri, IMPL, "Thing", 0)),
        "the page binding token reaches the default declaration",
    );
    // Inside the barrel the *name* token before `as` is the reference — once in
    // the import clause, once in the export list. (The exported alias token
    // after `as` is not a reference in this codebase, the same as for a plain
    // local export alias, so it is deliberately not asserted here.)
    for occurrence in [0, 1] {
        assert_eq!(
            definition(
                &snapshot,
                &barrel,
                position_of(BARREL, "forwarded", occurrence)
            ),
            Some(location(&impl_uri, IMPL, "Thing", 0)),
            "the barrel `forwarded` occurrence {occurrence}",
        );
    }
}

/// The inverse spelling: a default import forwarded *as* the barrel's own
/// default (`import Thing …; export { Thing as default };`). A page that
/// default-imports the barrel reaches the declaration, so the barrel's
/// `default` key forwards through the import binding rather than naming a
/// module target.
#[test]
fn a_default_import_forwarded_as_the_default_reaches_the_declaration() {
    const IMPL: &str = "export default class Thing {}\n";
    const BARREL: &str = "import Thing from './impl';\nexport { Thing as default };\n";
    const PAGE: &str = "import renamed from './barrel';\nconst made = new renamed();\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "renamed", 0)),
        Some(location(&impl_uri, IMPL, "Thing", 0)),
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "renamed", 1)),
        Some(location(&page, PAGE, "renamed", 0)),
    );

    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let barrel_path = project.root().join("entry/src/main/ets/pages/barrel.ets");
    let resolved = graph
        .resolve_export(&barrel_path, "default")
        .expect("the barrel re-exports its default");
    assert_eq!(resolved.path, impl_path);
    assert_eq!(resolved.name.as_deref(), Some("Thing"));
    assert!(!resolved.module_target);
}

/// Exported module singletons carry their member surface through the
/// constructor written in the initializer, even when neither the export nor a
/// local alias writes an annotation.
#[test]
fn imported_singleton_initializers_expose_field_and_method_declarations() {
    const LIB: &str = "class State {\n\
                       \x20 value: number = 0;\n\
                       }\n\
                       class LoggerUtil {\n\
                       \x20 info(...args: string[]): void {}\n\
                       }\n\
                       export const state = new State();\n\
                       export const Logger = new LoggerUtil();\n";
    const PAGE: &str = "import { Logger, state } from './lib';\n\
                        state.value = 1;\n\
                        Logger.info('ready');\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry")]);
    let lib_uri = project.open("entry/lib.ets", LIB);
    let page_uri = project.open("entry/page.ets", PAGE);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page_uri, position_of(PAGE, "value", 0),),
        Some(location(&lib_uri, LIB, "value", 0))
    );
    assert_eq!(
        definition(&snapshot, &page_uri, position_of(PAGE, "info", 0),),
        Some(location(&lib_uri, LIB, "info", 0))
    );
}

/// A truthiness guard narrows a generic `get` result away from `undefined`; the
/// guarded receiver's field still names the generic value type's declaration.
#[test]
fn a_guarded_generic_get_result_exposes_the_value_type_field() {
    const LIB: &str = "export class Lookup<K, V> {\n\
                       \x20 get(key: K): V | undefined {\n\
                       \x20   return undefined;\n\
                       \x20 }\n\
                       }\n\
                       export class SampleItem {\n\
                       \x20 buyNum: number = 0;\n\
                       }\n";
    const PAGE: &str = "import { SampleItem, Lookup } from './lib';\n\
                        const foods = new Lookup<string, SampleItem>();\n\
                        let item = foods.get('id');\n\
                        if (item) {\n\
                        \x20 item.buyNum++;\n\
                        }\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry")]);
    let lib_uri = project.open("entry/lib.ets", LIB);
    let page_uri = project.open("entry/page.ets", PAGE);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page_uri, position_of(PAGE, "buyNum", 0),),
        Some(location(&lib_uri, LIB, "buyNum", 0))
    );
}

/// An unannotated local constructed from a default-imported class keeps that
/// construction's cross-file nominal identity when one of its fields is read.
#[test]
fn a_field_on_a_local_of_a_default_imported_construction_reaches_its_declaration() {
    const LIB: &str = "export default class AccountInfo {\n\
                       \x20 phone: string = '';\n\
                       }\n";
    const PAGE: &str = "import AccountInfo from './lib';\n\
                        function update() {\n\
                        \x20 let accountInfo = new AccountInfo();\n\
                        \x20 accountInfo.phone = '';\n\
                        }\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry")]);
    let lib_uri = project.open("entry/lib.ets", LIB);
    let page_uri = project.open("entry/page.ets", PAGE);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page_uri, position_of(PAGE, "phone", 0),),
        Some(location(&lib_uri, LIB, "phone", 0))
    );
}

/// Fail closed on an unresolvable **specifier**: a barrel whose forwarded
/// import names a module that does not exist answers nothing — the page falls
/// back to its own import binding, the barrel's export-list token falls back to
/// the barrel's import binding, and the graph answers `None` for the export row
/// and for the entry's forward target. No answer invents a declaration.
#[test]
fn an_import_forwarded_export_with_an_unresolvable_specifier_fails_closed() {
    const BARREL: &str = "import { gone } from './nowhere';\nexport { gone };\n";
    const PAGE: &str = "import { gone } from './barrel';\nconst total = gone + 1;\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let barrel = project.open("entry/src/main/ets/pages/barrel.ets", BARREL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "gone", 1)),
        Some(location(&page, PAGE, "gone", 0)),
        "the page falls back to its own binding"
    );
    assert_eq!(
        definition(&snapshot, &barrel, position_of(BARREL, "gone", 1)),
        Some(location(&barrel, BARREL, "gone", 0)),
        "the barrel's export-list token falls back to its import binding"
    );

    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let barrel_path = project.root().join("entry/src/main/ets/pages/barrel.ets");
    assert!(
        graph.resolve_export(&barrel_path, "gone").is_none(),
        "the missing module is not a declaration"
    );
    let file = graph.load(&barrel_path).expect("the barrel loads");
    let entry = file
        .tree
        .exports
        .iter()
        .find(|entry| entry.exported == "gone")
        .expect("the barrel keeps the forwarding row");
    assert!(
        graph.forward_target(&file, entry).is_none(),
        "an unresolvable specifier forwards nowhere"
    );
}

// ------------------------------------------------------- closed files (item 1)

/// **Contract.** A caret request on a **closed** project file answers exactly
/// what the same request on the open buffer answers.
///
/// The anchor reads its text from the loaded module — the frozen input a
/// preload published — instead of the open-document overlay, so `definition`,
/// `references` and `rename` all work when the client has never opened the
/// file. The occurrence set is the snapshot's file table, which the preload
/// made the whole project.
#[test]
fn a_closed_project_file_answers_like_the_open_one() {
    const LIB: &str = "export function helper(): number { return 1; }\n";
    const PAGE: &str = "import { helper } from './lib';\nexport const value = helper();\n";

    let mut closed = Project::new(&[ModuleSpec::module("entry", "entry")]);
    let lib_uri = closed.open("entry/lib.ets", LIB);
    let page_path = closed.write("entry/pages.ets", PAGE);
    let page_uri = path_to_uri(&page_path);
    let snapshot = closed.snapshot();
    assert!(
        !snapshot.is_open(&page_uri),
        "the fixture page is a published input, not an overlay"
    );

    let at = position_of(PAGE, "helper", 1);
    let declaration = location(&lib_uri, LIB, "helper", 0);
    let use_site = location(&page_uri, PAGE, "helper", 1);
    assert_eq!(
        definition(&snapshot, &page_uri, at),
        Some(declaration.clone()),
        "a closed file's use site resolves its cross-file declaration"
    );
    let closed_references = references(&snapshot, &page_uri, at, true);
    assert!(
        closed_references.contains(&declaration) && closed_references.contains(&use_site),
        "references from the closed file cover declaration and use: {closed_references:?}"
    );
    let edit = rename(&snapshot, &page_uri, at, "renamed")
        .expect("the closed file's rename is not refused")
        .expect("the closed file's rename produces edits");
    let touched: Vec<String> = {
        let mut uris: Vec<String> = edit
            .changes
            .as_ref()
            .expect("changes")
            .keys()
            .map(|uri| uri.as_str().to_string())
            .collect();
        uris.sort();
        uris
    };
    assert_eq!(
        touched,
        {
            let mut expected = vec![lib_uri.clone(), page_uri.clone()];
            expected.sort();
            expected
        },
        "rename from the closed file edits both files"
    );

    // The same fixture with the page open answers the same thing: the answers
    // are compared by their path suffix (the two fixtures are different
    // tempdirs), their ranges and their cardinality.
    let mut opened = Project::new(&[ModuleSpec::module("entry", "entry")]);
    opened.open("entry/lib.ets", LIB);
    let open_page = opened.open("entry/pages.ets", PAGE);
    let open_snapshot = opened.snapshot();
    assert!(open_snapshot.is_open(&open_page));
    let open_definition = definition(&open_snapshot, &open_page, at).expect("open definition");
    assert_eq!(
        open_definition.uri.as_str(),
        path_to_uri(&opened.root().join("entry/lib.ets")),
        "the open buffer's declaration is the same file"
    );
    assert_eq!(
        open_definition.range, declaration.range,
        "the open buffer answers the same declaration range"
    );
    let open_references = references(&open_snapshot, &open_page, at, true);
    assert_eq!(
        open_references.len(),
        closed_references.len(),
        "the open buffer answers the same number of references"
    );
    let mut open_ranges: Vec<lsp_types::Range> =
        open_references.iter().map(|item| item.range).collect();
    let mut closed_ranges: Vec<lsp_types::Range> =
        closed_references.iter().map(|item| item.range).collect();
    open_ranges.sort_by_key(|range| (range.start.line, range.start.character));
    closed_ranges.sort_by_key(|range| (range.start.line, range.start.character));
    assert_eq!(
        open_ranges, closed_ranges,
        "the open buffer answers the same reference ranges"
    );
}

/// **Contract.** A request about a URI the snapshot does not hold answers
/// nothing and never panics; a repeated request over published inputs adds no
/// provider read.
#[test]
fn closed_file_requests_fail_closed_and_repeat_without_reading() {
    const LIB: &str = "export function helper(): number { return 1; }\n";
    const PAGE: &str = "import { helper } from './lib';\nexport const value = helper();\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry")]);
    project.open("entry/lib.ets", LIB);
    let page_path = project.write("entry/pages.ets", PAGE);
    let page_uri = path_to_uri(&page_path);
    let snapshot = project.snapshot();
    let at = position_of(PAGE, "helper", 1);

    // Published, closed: the answer is stable across repeats and reads nothing.
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preload froze every input"
    );
    let first = definition(&snapshot, &page_uri, at);
    let second = definition(&snapshot, &page_uri, at);
    assert_eq!(first, second, "a repeated closed-file request is stable");
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "repeating a closed-file request over published inputs reads nothing"
    );

    // An unpublished path: empty, not an error, and no invented location.
    let missing = path_to_uri(&project.root().join("entry/missing.ets"));
    assert_eq!(definition(&snapshot, &missing, at), None);
    assert!(references(&snapshot, &missing, at, true).is_empty());
    assert_eq!(hover(&snapshot, &missing, at), None);
    let after_missing = snapshot.provider_reads();

    // An unusable URI is refused before any read.
    assert_eq!(definition(&snapshot, "not a uri", at), None);
    assert!(references(&snapshot, "not a uri", at, true).is_empty());
    assert_eq!(hover(&snapshot, "not a uri", at), None);
    assert_eq!(
        snapshot.provider_reads(),
        after_missing,
        "refusing a bad URI is not a provider read"
    );
}

/// **Contract.** Closed-file navigation is path-spelling independent: a
/// project file whose directory and file name contain spaces and non-ASCII
/// characters resolves its import exactly like an ASCII path.
#[test]
fn a_closed_file_under_a_spaced_unicode_path_answers_like_an_ascii_one() {
    const LIB: &str = "export function helper(): number { return 1; }\n";
    const PAGE: &str = "import { helper } from './lib';\nexport const value = helper();\n";
    const DIR: &str = "entry/src/main/ets/My Páginas";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib_uri = project.open(&format!("{DIR}/lib.ets"), LIB);
    let page_path = project.write(&format!("{DIR}/page.ets"), PAGE);
    let page_uri = path_to_uri(&page_path);
    let snapshot = project.snapshot();
    assert!(!snapshot.is_open(&page_uri), "the page stays closed");
    assert_eq!(
        definition(&snapshot, &page_uri, position_of(PAGE, "helper", 1)),
        Some(location(&lib_uri, LIB, "helper", 0)),
        "spaces and Unicode in the path do not affect resolution"
    );
    assert_eq!(snapshot.provider_reads(), 0, "the answer reads no provider");
}

// ---------------------------------------------------------------------------
// re-export `default` token preservation
// ---------------------------------------------------------------------------

/// `export { default as X } from './lib'` re-exports the default export of
/// `./lib` under the name `X`. When renaming the symbol `X` refers to, the
/// `default` token in the re-export clause must not be rewritten — only the
/// alias `X` should change. The bug was that the publication loop added an
/// occurrence for the `default` token, producing invalid edits like
/// `export { NewName as X } from './lib'`.
const LIB_WITH_DEFAULT: &str = "export default function helper(): number { return 1; }\n";
const BARREL_REEXPORT: &str = "export { default as helper } from './lib';\n";
const INDEX_IMPORT: &str = "import { helper } from './barrel';\nconst used = helper();\n";

#[test]
fn reexport_default_rename_preserves_the_default_token() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB_WITH_DEFAULT);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL_REEXPORT);
    project.open("entry/src/main/ets/pages/Index.ets", INDEX_IMPORT);
    let snapshot = project.snapshot();

    // Rename initiated from the alias `helper` in the barrel file.
    let at = position_of(BARREL_REEXPORT, "helper", 0);
    let edit = rename(&snapshot, &barrel_uri, at, "renamed")
        .expect("valid new name")
        .expect("renamable binding");

    // The barrel file: only the alias `helper` should be renamed to `renamed`,
    // the `default` token must stay untouched. This is the key assertion for
    let barrel_edits = edits_for(edit, &[&barrel_uri, &lib_uri], &barrel_uri);
    assert_eq!(barrel_edits.len(), 1, "only the alias is renamed");
    let barrel_edit = &barrel_edits[0];
    assert_eq!(
        barrel_edit.range,
        range_of(BARREL_REEXPORT, "helper", 0),
        "the edit targets the alias token"
    );
    assert_eq!(barrel_edit.new_text, "renamed");
}

#[test]
fn reexport_default_rename_from_the_declaration_preserves_default() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB_WITH_DEFAULT);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL_REEXPORT);
    project.open("entry/src/main/ets/pages/Index.ets", INDEX_IMPORT);
    let snapshot = project.snapshot();

    // Rename initiated from the declaration in the lib file.
    let at = position_of(LIB_WITH_DEFAULT, "helper", 0);
    let edit = rename(&snapshot, &lib_uri, at, "renamed")
        .expect("valid new name")
        .expect("renamable binding");

    // The barrel file: only the alias `helper` should be renamed, not `default`.
    // This is the key assertion for.
    let barrel_edits = edits_for(edit, &[&barrel_uri, &lib_uri], &barrel_uri);
    assert_eq!(barrel_edits.len(), 1, "only the alias is renamed");
    let barrel_edit = &barrel_edits[0];
    assert_eq!(
        barrel_edit.range,
        range_of(BARREL_REEXPORT, "helper", 0),
        "the edit targets the alias token"
    );
    assert_eq!(barrel_edit.new_text, "renamed");
}

// ---------------------------------------------------------------------------
// A whole-module target is carved by the name it is spelled by
// ---------------------------------------------------------------------------

// A whole-module target is one identity per **module**, but no module declares
// the names it is reached under: `import * as ns from './mid'` and `import * as
// other_ns from './mid'` bind the same module under two local names, and
// `export * as ns` / `export * as other_ns` publish it under two more. None of
// those names is a declaration of the module, so 's identity conflated them
// and `references` answered every alias of the module from a caret on one. The
// enumeration now carries the name the anchor spells the module by, and answers
// only the sites that spell that same name.

const CARVE_OTHER: &str = "export const pick = 1;\n";
const CARVE_MID: &str = "export * as ns from './other';\nexport * as other_ns from './other';\n";
const CARVE_MAIN: &str = "import * as ns from './mid';\nimport * as other_ns from './mid';\nconsole.log(ns.pick, other_ns.pick);\n";

/// The declaration side of a whole-module reference set is the module file
/// itself, represented by its empty declaration span.
fn module_declaration(uri: &str) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: lsp_types::Range::new(
            lsp_types::Position::new(0, 0),
            lsp_types::Position::new(0, 0),
        ),
    }
}

#[test]
fn module_target_references_answer_only_the_anchor_alias() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.open("entry/src/main/ets/pages/other.ets", CARVE_OTHER);
    let mid = project.open("entry/src/main/ets/pages/mid.ets", CARVE_MID);
    let main = project.open("entry/src/main/ets/pages/main.ets", CARVE_MAIN);
    let snapshot = project.snapshot();

    // Success: the alias the caret names, and nothing else. The pre- answer
    // added `other_ns`'s binding, its use, and this module's sibling
    // publication rows.
    assert_eq!(
        references(&snapshot, &main, position_of(CARVE_MAIN, "ns", 0), true),
        vec![
            module_declaration(&mid),
            location(&main, CARVE_MAIN, "ns", 0),
            location(&main, CARVE_MAIN, "ns", 1),
        ],
    );
    // The sibling alias is a symbol of its own: same module, same shape, the
    // other name — and neither answer contains the other's positions.
    let sibling = references(
        &snapshot,
        &main,
        position_of(CARVE_MAIN, "other_ns", 0),
        true,
    );
    assert_eq!(
        sibling,
        vec![
            module_declaration(&mid),
            location(&main, CARVE_MAIN, "other_ns", 0),
            location(&main, CARVE_MAIN, "other_ns", 1),
        ],
    );
    // Cleanup: the carve removes occurrences rather than duplicating them — the
    // exact vectors above are the whole answer, and the declaration-only query
    // is the same set minus the module's empty-span declaration.
    assert_eq!(
        references(&snapshot, &main, position_of(CARVE_MAIN, "ns", 0), false),
        vec![
            location(&main, CARVE_MAIN, "ns", 0),
            location(&main, CARVE_MAIN, "ns", 1),
        ],
    );
}

// The carve is by **name**, not by file or by binding: two files that bind the
// same module under the same alias word spell the same name, while a third file
// that spells it differently is a different symbol. This is the口径 the issue
// fixes (`references` only answers positions spelling the anchor's alias); the
// remaining cross-file merge of one name is the documented residue.
const CARVE_LIB: &str = "export const pick = 1;\n";
const CARVE_ONE: &str = "import * as ns from './lib';\nexport const a = ns.pick;\n";
const CARVE_TWO: &str = "import * as ns from './lib';\nexport const b = ns.pick;\n";
const CARVE_THREE: &str = "import * as other_ns from './lib';\nexport const c = other_ns.pick;\n";

#[test]
fn module_target_references_carve_by_name_across_files() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib = project.open("entry/src/main/ets/pages/lib.ets", CARVE_LIB);
    let one = project.open("entry/src/main/ets/pages/one.ets", CARVE_ONE);
    let two = project.open("entry/src/main/ets/pages/two.ets", CARVE_TWO);
    let three = project.open("entry/src/main/ets/pages/three.ets", CARVE_THREE);
    let snapshot = project.snapshot();

    let answer = references(&snapshot, &one, position_of(CARVE_ONE, "ns", 0), true);
    assert_eq!(
        answer,
        vec![
            module_declaration(&lib),
            location(&one, CARVE_ONE, "ns", 0),
            location(&one, CARVE_ONE, "ns", 1),
            location(&two, CARVE_TWO, "ns", 0),
            location(&two, CARVE_TWO, "ns", 1),
        ],
        "the same module under the same alias word is one reference set"
    );
    assert!(
        answer.iter().all(|found| found.uri.as_str() != three),
        "the sibling alias of another name is carved out"
    );
}

// The publication axis is carved the same way: one barrel that publishes one
// module under two names holds two symbols, so the caret on one alias answers
// that alias's row and its importers — never the other row, and never the
// imported token that spells the neighbour's name.
const CARVE_BARREL: &str =
    "export { ns as one } from './mid';\nexport { ns as two } from './mid';\n";
const CARVE_ONE_MAIN: &str = "import { one } from './barrel';\nconsole.log(one.pick);\n";

#[test]
fn module_target_references_carve_the_re_export_axis() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let other = project.open("entry/src/main/ets/pages/other.ets", CARVE_OTHER);
    project.open("entry/src/main/ets/pages/mid.ets", CARVE_MID);
    let barrel = project.open("entry/src/main/ets/pages/barrel.ets", CARVE_BARREL);
    let main = project.open("entry/src/main/ets/pages/main.ets", CARVE_ONE_MAIN);
    let snapshot = project.snapshot();

    // The alias still forwards to the module the star row publishes and reports
    // that module's complete span.
    assert_eq!(
        definition(&snapshot, &main, position_of(CARVE_ONE_MAIN, "one", 0)),
        Some(module_location(&other, CARVE_OTHER, "export")),
    );
    assert_eq!(
        references(
            &snapshot,
            &main,
            position_of(CARVE_ONE_MAIN, "one", 0),
            true
        ),
        vec![
            module_declaration(&other),
            location(&barrel, CARVE_BARREL, "one", 0),
            location(&main, CARVE_ONE_MAIN, "one", 0),
            location(&main, CARVE_ONE_MAIN, "one", 1),
        ],
        "the `two` row and the rows' `ns` imported tokens spell other names"
    );
}

// The `documentHighlight`口径 follows the corrected `references` (,
// expectation 4): the in-file answer of one alias never highlights the
// sibling alias of the same module.
#[test]
fn module_target_highlight_agrees_with_the_carved_references() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.open("entry/src/main/ets/pages/other.ets", CARVE_OTHER);
    project.open("entry/src/main/ets/pages/mid.ets", CARVE_MID);
    let main = project.open("entry/src/main/ets/pages/main.ets", CARVE_MAIN);
    let snapshot = project.snapshot();

    let ranges = |position| {
        document_highlight(&snapshot, &main, position)
            .into_iter()
            .map(|highlight| highlight.range)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ranges(position_of(CARVE_MAIN, "ns", 0)),
        vec![range_of(CARVE_MAIN, "ns", 0), range_of(CARVE_MAIN, "ns", 1)],
    );
    assert_eq!(
        ranges(position_of(CARVE_MAIN, "other_ns", 0)),
        vec![
            range_of(CARVE_MAIN, "other_ns", 0),
            range_of(CARVE_MAIN, "other_ns", 1),
        ],
    );
}

// The **published star alias** itself (`mid`'s `ns` of `export * as ns from
// './other'`) names its target module for Definition. It remains outside the
// rename/reference symbol sets: the module is not a declaration token and the
// published alias cannot be renamed without a second resolution identity.
#[test]
fn the_published_star_alias_defines_its_module_without_entering_symbol_sets() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let other = project.open("entry/src/main/ets/pages/other.ets", CARVE_OTHER);
    let mid = project.open("entry/src/main/ets/pages/mid.ets", CARVE_MID);
    project.open("entry/src/main/ets/pages/main.ets", CARVE_MAIN);
    let snapshot = project.snapshot();

    for token in ["ns", "other_ns"] {
        let at = position_of(CARVE_MID, token, 0);
        assert_eq!(
            definition(&snapshot, &mid, at),
            Some(module_location(&other, CARVE_OTHER, "export")),
            "{token}: the published alias names the complete target module"
        );
        assert_eq!(
            references(&snapshot, &mid, at, true),
            Vec::new(),
            "{token}: nothing is claimed for the published alias"
        );
        assert_eq!(prepare_rename(&snapshot, &mid, at), None, "{token}");
        match rename(&snapshot, &mid, at, "zz") {
            Ok(None) => {}
            other => panic!("{token}: expected a no-op, never a partial edit, got {other:?}"),
        }
    }
}

// A **nested hop**: two barrels forward the same module target under two names
// (`export { ns } from './mid'` and `export { ns as other_ns } from './mid'`,
// `mid` publishing `ns` as `./other`). The caret on one published name answers
// that name's clause tokens and importers; the sibling's published name is
// carved out, while the inner hop token — which spells the very name the caret
// resolves through — stays.
const CARVE_HOP_A: &str = "export { ns } from './mid';\n";
const CARVE_HOP_B: &str = "export { ns as other_ns } from './mid';\n";
const CARVE_HOP_MAIN: &str = "import { ns } from './hop_a';\nimport { other_ns } from './hop_b';\nconsole.log(ns.pick, other_ns.pick);\n";

#[test]
fn module_target_references_carve_a_nested_hop_by_name() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let other = project.open("entry/src/main/ets/pages/other.ets", CARVE_OTHER);
    project.open("entry/src/main/ets/pages/mid.ets", CARVE_MID);
    let hop_a = project.open("entry/src/main/ets/pages/hop_a.ets", CARVE_HOP_A);
    let hop_b = project.open("entry/src/main/ets/pages/hop_b.ets", CARVE_HOP_B);
    let main = project.open("entry/src/main/ets/pages/main.ets", CARVE_HOP_MAIN);
    let snapshot = project.snapshot();

    assert_eq!(
        references(&snapshot, &main, position_of(CARVE_HOP_MAIN, "ns", 0), true),
        vec![
            module_declaration(&other),
            location(&hop_a, CARVE_HOP_A, "ns", 0),
            location(&hop_b, CARVE_HOP_B, "ns", 0),
            location(&main, CARVE_HOP_MAIN, "ns", 0),
            location(&main, CARVE_HOP_MAIN, "ns", 1),
        ],
        "the inner hop spells the caret's name; the sibling's published name does not"
    );
    assert_eq!(
        references(
            &snapshot,
            &main,
            position_of(CARVE_HOP_MAIN, "other_ns", 0),
            true
        ),
        vec![
            module_declaration(&other),
            location(&hop_b, CARVE_HOP_B, "other_ns", 0),
            location(&main, CARVE_HOP_MAIN, "other_ns", 0),
            location(&main, CARVE_HOP_MAIN, "other_ns", 1),
        ],
        "the mirror question answers the sibling's own published name only"
    );
}

// An **outer binding of a sibling alias's name**: a local `other_ns` beside the
// `ns` import of the same module is a symbol of its own. The carve keeps the
// module's sibling out of the local's set and the local out of the module
// alias's set, in both directions.
const CARVE_SHADOW: &str =
    "import * as ns from './mid';\nconst other_ns = 1;\nconsole.log(other_ns, ns.pick);\n";

#[test]
fn module_target_references_ignore_a_same_named_outer_binding() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.open("entry/src/main/ets/pages/other.ets", CARVE_OTHER);
    let mid = project.open("entry/src/main/ets/pages/mid.ets", CARVE_MID);
    let main = project.open("entry/src/main/ets/pages/main.ets", CARVE_SHADOW);
    let snapshot = project.snapshot();

    assert_eq!(
        references(&snapshot, &main, position_of(CARVE_SHADOW, "ns", 0), true),
        vec![
            module_declaration(&mid),
            location(&main, CARVE_SHADOW, "ns", 0),
            location(&main, CARVE_SHADOW, "ns", 1),
        ],
        "the local of the sibling alias's name is not a spelling of the module"
    );
    assert_eq!(
        references(
            &snapshot,
            &main,
            position_of(CARVE_SHADOW, "other_ns", 0),
            true
        ),
        vec![
            location(&main, CARVE_SHADOW, "other_ns", 0),
            location(&main, CARVE_SHADOW, "other_ns", 1),
        ],
        "the local is its own symbol, in its own file only"
    );
}

// The carve is a `references`/`documentHighlight`口径 only. `rename` keeps the
// / conclusion: a whole-module alias renames as the anchor file's own
// local alias, whatever names its siblings spell — the carve cannot make the
// edit reach another file or another alias (, acceptance 3).
#[test]
fn the_carve_keeps_the_module_target_rename_per_file() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.open("entry/src/main/ets/pages/other.ets", CARVE_OTHER);
    project.open("entry/src/main/ets/pages/mid.ets", CARVE_MID);
    let main = project.open("entry/src/main/ets/pages/main.ets", CARVE_MAIN);
    let snapshot = project.snapshot();

    let edit = rename(&snapshot, &main, position_of(CARVE_MAIN, "ns", 0), "tools")
        .expect("valid new name")
        .expect("renamable binding");
    assert_eq!(
        edits_for(edit, &[&main], &main),
        vec![
            lsp_types::TextEdit {
                range: range_of(CARVE_MAIN, "ns", 0),
                new_text: "tools".to_string(),
            },
            lsp_types::TextEdit {
                range: range_of(CARVE_MAIN, "ns", 1),
                new_text: "tools".to_string(),
            },
        ],
        "the anchor file's alias and uses, each exactly once, and no sibling alias"
    );
}

// Test sources live outside the production source root. Root-installed test
// dependencies still have a real declaration surface; module-private installs
// must not leak into that project-level context.
#[test]
fn test_sources_navigate_root_dependencies_without_borrowing_a_module_index() {
    let mut project = Project::new(&[ModuleSpec {
        name: "entry",
        dir: "entry",
        source_root: "entry/src/main/ets",
        oh_modules: vec![],
    }]);
    project.write(
        "oh-package.json5",
        "{ devDependencies: { checks: '1.0.0' } }",
    );
    project.write(
        "entry/oh_modules/checks/oh-package.json5",
        "{ types: 'index.d.ts' }",
    );
    project.write(
        "entry/oh_modules/checks/index.d.ts",
        "export declare function moduleOnly(): void;",
    );
    project.write(
        "oh_modules/checks/oh-package.json5",
        "{ name: 'checks', types: 'index.d.ts' }",
    );
    let declarations = "export declare function expect(actual: string): boolean;\n";
    let declaration_path = project.write("oh_modules/checks/index.d.ts", declarations);
    let source = "import { expect } from 'checks';\nexpect('value');\n";
    let path = project.write("entry/src/test/LocalUnit.test.ets", source);
    let uri = path_to_uri(&path);
    project.host.preload_project();
    project
        .host
        .open_document(Document::from_path(uri.clone(), &path, 1, source));
    let snapshot = project.host.snapshot();
    assert_eq!(
        definition(&snapshot, &uri, position_of(source, "expect", 0)),
        Some(location(
            &path_to_uri(&declaration_path),
            declarations,
            "expect",
            0
        ))
    );
    assert!(hover(&snapshot, &uri, position_of(source, "expect", 1)).is_some());
    assert!(
        arkts_lsp::features::signature_help::signature_help(
            &snapshot,
            &uri,
            lsp_types::Position::new(1, 7)
        )
        .is_some()
    );
}

#[test]
fn project_dependency_exports_refresh_after_overlay_and_close() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.write("oh-package.json5", "{ devDependencies: { checks: '1' } }");
    project.write(
        "oh_modules/checks/oh-package.json5",
        "{ types: 'index.d.ts' }",
    );
    let declaration = "export declare function expect(value: string): boolean;\n";
    let dependency = project.open("oh_modules/checks/index.d.ts", declaration);
    let source = "import { expect as verify } from 'checks';\nverify('value');\n";
    let path = project.write("entry/src/test/test.ets", source);
    let uri = path_to_uri(&path);
    project.host.preload_project();
    project
        .host
        .open_document(Document::from_path(uri.clone(), &path, 1, source));
    let at = position_of(source, "verify", 1);
    let before = project.host.snapshot();
    assert_eq!(
        definition(&before, &uri, at),
        Some(location(&dependency, declaration, "expect", 0))
    );
    project
        .host
        .change(
            &dependency,
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "export declare const other: number;\n".into(),
            }],
        )
        .expect("edit dependency overlay");
    let removed = project.host.snapshot();
    assert_ne!(
        definition(&removed, &uri, at),
        Some(location(&dependency, declaration, "expect", 0))
    );
    assert!(
        arkts_lsp::features::signature_help::signature_help(
            &removed,
            &uri,
            lsp_types::Position::new(1, 7)
        )
        .is_none()
    );
    project.host.close(&dependency);
    project
        .host
        .load_reachable(&[project.root().join("oh_modules/checks/index.d.ts")]);
    let restored = project.host.snapshot();
    assert_eq!(
        definition(&restored, &uri, at),
        Some(location(&dependency, declaration, "expect", 0))
    );
    assert_eq!(
        definition(&before, &uri, at),
        Some(location(&dependency, declaration, "expect", 0)),
        "older snapshots retain their own inputs"
    );
}

#[test]
fn project_test_named_import_completion_reads_the_resolved_export_surface() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.write("oh-package.json5", "{ devDependencies: { checks: '1' } }");
    project.write(
        "oh_modules/checks/oh-package.json5",
        "{ types: 'index.d.ts' }",
    );
    project.write(
        "oh_modules/checks/index.d.ts",
        "export declare function it(name: string): void;\nexport declare const ignored: boolean;\n",
    );
    let source = "import { i } from 'checks';\n";
    let path = project.write("entry/src/test/test.ets", source);
    let uri = path_to_uri(&path);
    project.host.preload_project();
    project
        .host
        .open_document(Document::from_path(uri.clone(), &path, 1, source));
    project.host.prepare_import_surface(&path);
    let items = arkts_lsp::features::completion::completion(
        &project.host.snapshot(),
        &uri,
        lsp_types::Position::new(0, 10),
    );
    assert!(
        items.iter().any(|item| label_head(&item.label) == "it"),
        "{items:?}"
    );
    let selected = items
        .iter()
        .find(|item| label_head(&item.label) == "it")
        .expect("it completion");
    assert!(
        selected
            .additional_text_edits
            .as_ref()
            .is_none_or(Vec::is_empty)
    );
    let Some(lsp_types::CompletionTextEdit::Edit(edit)) = &selected.text_edit else {
        panic!("one primary replacement");
    };
    assert_eq!(
        edit.range,
        lsp_types::Range::new(
            lsp_types::Position::new(0, 9),
            lsp_types::Position::new(0, 10)
        )
    );
    assert_eq!(edit.new_text, "it");
    assert!(
        !items
            .iter()
            .any(|item| label_head(&item.label) == "moduleOnly")
    );
}

#[test]
fn test_sources_follow_relative_aliases_and_refresh_removed_exports() {
    let mut project = Project::new(&[ModuleSpec {
        name: "entry",
        dir: "entry",
        source_root: "entry/src/main/ets",
        oh_modules: vec![],
    }]);
    let declaration = "export function lookup(value: string): boolean { return true; }\n";
    let target = project.open("entry/src/main/ets/Model.ts", declaration);
    let barrel = "export { lookup as find } from './Model';\n";
    project.open("entry/src/main/ets/index.ets", barrel);
    for (index, path) in [
        "entry/src/test/Model.test.ets",
        "entry/src/ohosTest/ets/test/Model.test.ets",
    ]
    .into_iter()
    .enumerate()
    {
        let specifier = if path.contains("ohosTest") {
            "../../../main/ets/index"
        } else {
            "../main/ets/index"
        };
        let source = format!("import {{ find as check }} from '{specifier}';\ncheck('ok');\n");
        let uri = project.open(path, &source);
        project.host.load_reachable(&[project.root().join(path)]);
        let before = project.snapshot();
        let at = position_of(&source, "check", 1);
        assert_eq!(
            definition(&before, &uri, at),
            Some(location(&uri, &source, "check", 0))
        );
        assert!(hover(&before, &uri, at).is_some());
        project
            .host
            .change(
                &target,
                2 + index as i32 * 2,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "export const other = 1;\n".into(),
                }],
            )
            .expect("remove export");
        assert_ne!(
            definition(&project.host.snapshot(), &uri, at),
            Some(location(&target, declaration, "lookup", 0))
        );
        assert_eq!(
            definition(&before, &uri, at),
            Some(location(&uri, &source, "check", 0))
        );
        project
            .host
            .change(
                &target,
                3 + index as i32 * 2,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: declaration.into(),
                }],
            )
            .expect("restore export");
        assert_eq!(
            definition(&project.host.snapshot(), &uri, at),
            Some(location(&uri, &source, "check", 0))
        );
    }
}

/// Automatic semicolon insertion terminates a declarator's initializer: the
/// construction still proves the receiver's type body, so the member use on
/// the next line navigates to the class's declaration.
#[test]
fn an_asi_terminated_construction_proves_the_member_receiver() {
    const IMPL: &str = "export default class Thing {\n  value: number = 1;\n}\n";
    const PAGE: &str = "import Thing from './impl';\nfunction f() {\n  let made = new Thing()\n  made.value = 2\n}\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_path = project.write("entry/src/main/ets/pages/impl.ets", IMPL);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let impl_uri = path_to_uri(&impl_path);
    let snapshot = project.snapshot();

    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "value", 0)),
        Some(location(&impl_uri, IMPL, "value", 0)),
    );
}

/// A function-valued member navigates to the anonymous function its
/// initializer spells, not to the property name: the reference service answers
/// the arrow expression for `this.onSend`.
#[test]
fn a_function_valued_member_answers_its_anonymous_function() {
    const IMPL: &str = "export class Voice {\n  onSend = (text: string, type: number): void => {\n  };\n  run() {\n    this.onSend('x', 1);\n  }\n}\n";
    const PAGE: &str =
        "import { Voice } from './impl';\nconst voice = new Voice();\nvoice.run();\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let impl_uri = project.open("entry/src/main/ets/pages/impl.ets", IMPL);
    project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let snapshot = project.snapshot();

    let expected = lsp_types::Location {
        uri: impl_uri.parse().expect("valid URI"),
        range: range_of_any(IMPL, "(text: string, type: number): void => {\n  }", 0),
    };
    assert_eq!(
        definition(&snapshot, &impl_uri, position_of(IMPL, "onSend", 1)),
        Some(expected),
    );
}

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first (`it(name: string): void`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}

/// `export @interface` is a declaration in the module export table: the import
/// binding, the decorator use in the importing file and the decorator use in
/// the declaring file must all answer the same declaration identity — before
/// the parser accepted the modifier form, the declaration was only a local
/// statement and neither cross-file occurrence had that identity.
#[test]
fn an_exported_annotation_keeps_one_declaration_identity_across_files() {
    const LIB: &str =
        "export @interface Ann {\n  value: number\n}\n@Ann({ value: 1 })\nexport class Marked {}\n";
    const PAGE: &str = "import { Ann, Marked } from './annotations';\n@Ann({ value: 2 })\nclass Page {}\nconst marked: Marked = new Marked();\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open("entry/src/main/ets/pages/Index.ets", PAGE);
    let annotations = project.open("entry/src/main/ets/pages/annotations.ets", LIB);
    let snapshot = project.snapshot();

    fn sorted(mut locations: Vec<lsp_types::Location>) -> Vec<lsp_types::Location> {
        locations.sort_by_key(|location| {
            (
                location.uri.as_str().to_string(),
                location.range.start.line,
                location.range.start.character,
            )
        });
        locations
    }

    let declaration = location(&annotations, LIB, "Ann", 0);
    let import_binding = location(&page, PAGE, "Ann", 0);
    let decorator_use = location(&page, PAGE, "Ann", 1);
    let local_decorator_use = location(&annotations, LIB, "Ann", 1);
    let expected = sorted(vec![
        declaration.clone(),
        import_binding.clone(),
        decorator_use.clone(),
        local_decorator_use.clone(),
    ]);

    for (uri, source, occurrence) in [
        (&annotations, LIB, 0),
        (&annotations, LIB, 1),
        (&page, PAGE, 0),
        (&page, PAGE, 1),
    ] {
        let at = position_of(source, "Ann", occurrence);
        assert_eq!(
            definition(&snapshot, uri, at),
            Some(declaration.clone()),
            "{uri}: occurrence {occurrence} resolves to the exported declaration"
        );
        assert_eq!(
            sorted(references(&snapshot, uri, at, true)),
            expected,
            "{uri}: occurrence {occurrence} shares the declaration's reference set"
        );
    }

    // The exported class next to the annotation still resolves independently.
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE, "Marked", 0)),
        Some(location(&annotations, LIB, "Marked", 0))
    );
}

/// The same identity rule for the struct's type and value use sites, so the
/// exported `struct` declaration is one symbol for an imported type
/// annotation and an imported `new` expression.
#[test]
fn an_exported_struct_keeps_one_declaration_identity_across_files() {
    const LIB: &str = "export struct Card { value: number }\n";
    const PAGE: &str = "import { Card } from './card';\nconst card: Card = new Card();\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open("entry/src/main/ets/pages/Index.ets", PAGE);
    let card = project.open("entry/src/main/ets/pages/card.ets", LIB);
    let snapshot = project.snapshot();

    let declaration = location(&card, LIB, "Card", 0);
    for occurrence in 0..3 {
        let at = position_of(PAGE, "Card", occurrence);
        assert_eq!(
            definition(&snapshot, &page, at),
            Some(declaration.clone()),
            "occurrence {occurrence} resolves to the exported struct"
        );
        let refs = references(&snapshot, &page, at, true);
        assert_eq!(refs.len(), 4, "{refs:?}");
        assert_eq!(
            refs.iter()
                .filter(|location| **location == declaration)
                .count(),
            1,
            "the declaration name occurs once in its own reference set"
        );
        assert!(
            refs.iter()
                .all(|location| { location.uri.as_str() == card || location.uri.as_str() == page }),
            "{refs:?}"
        );
    }
}
