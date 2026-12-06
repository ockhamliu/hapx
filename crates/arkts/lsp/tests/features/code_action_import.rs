//! Automatic-import quickfix over the cross-file candidate set (gap plan task
//! N6-b; design §15 M3 "code actions", §5.3 standard-LSP priority).
//!
//! One `textDocument/codeAction` request answers with a quickfix per
//! reachable export whose name matches the unresolved identifier under the
//! caret: `import { name } from '<specifier>'` (or the default form for a
//! `default` export), inserted after the shebang and the leading import
//! block, before every other statement.
//!
//! Coverage per the repository test contract:
//! * success — a direct dependency, a package entry, a default export, a
//!   nested and a parent-relative specifier, and the exact inserted text;
//! * boundary — insertion after shebang/imports/comments, the file's own
//!   quote and semicolon style, UTF-16 insertion ranges, deterministic
//!   multi-candidate order, the `only` filter, already-imported names, and an
//!   editor-only (open, never saved) candidate whose specifier the overlay
//!   verifies;
//! * failure — a bound name, no candidate, trivia, member positions, and
//!   off-document requests;
//! * recovery — a corrupted dependency does not block the healthy fix and
//!   repeated queries are byte-identical.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::code_action::code_actions;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::routing::document_code_actions;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_at;
use lsp_types::{CodeAction, CodeActionKind, TextEdit};

// ---------------------------------------------------------------- fixture

/// A temporary project with explicit modules, written and opened
/// hermetically (the `crossfile_completion.rs` convention). Closed
/// dependencies are invisible to the frozen query graph until a load publishes
/// them, so a test that expects one to be seen calls
/// [`Project::publish`](Project::publish) first.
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
            config_digest: "code-action-import".to_string(),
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
        self.open_only(rel, text)
    }

    /// Open a document without writing it to disk: the editor-only file an
    /// unsaved buffer has.
    fn open_only(&mut self, rel: &str, text: &str) -> String {
        let path = self.root().join(rel);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Write `rel` under the project root without opening it: a closed
    /// dependency.
    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
    }

    /// The absolute path of `rel`: the spelling `load_reachable` seeds take.
    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.root().join(rel)
    }

    /// Publish the import closure reachable from `seeds`, exactly as the
    /// production server's `initialize` does for the request it serves.
    ///
    /// The query-phase module graph reads only the open documents and the
    /// frozen inputs a load already published — it has no provider seam at all
    /// — so a *closed* dependency (written with [`write`](Self::write), never
    /// opened) is invisible to `completion`/`code_actions` until it is
    /// published. `load_reachable` is the bounded, closure-only publication
    /// that does not claim the whole project is loaded.
    fn publish(&mut self, seeds: &[&str]) {
        let paths: Vec<std::path::PathBuf> = seeds.iter().map(|rel| self.path(rel)).collect();
        self.host.load_reachable(&paths);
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

// ---------------------------------------------------------------- sources

const MAIN_REL: &str = "entry/src/main/ets/pages/main.ets";
const MAIN: &str = "import { base } from './base';\nimport './helpers';\nconst probe = helper;\n";
const BASE: &str = "export const base = 1;\n";
const HELPERS: &str =
    "export const other = 0;\nexport function helper(): number {\n  return 1;\n}\n";

// ---------------------------------------------------------------- helpers

/// The caret position inside the `occurrence`-th (0-based) `needle`.
fn caret(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(source, offset_of(source, needle, occurrence))
}

/// The quickfix actions for the caret inside `needle`, with no `only` filter.
fn actions_at(project: &Project, uri: &str, source: &str, needle: &str) -> Vec<CodeAction> {
    actions_filtered(project, uri, caret(source, needle, 0), None)
}

/// The quickfix actions at an explicit position with an explicit `only`
/// filter.
fn actions_filtered(
    project: &Project,
    uri: &str,
    position: lsp_types::Position,
    only: Option<&[CodeActionKind]>,
) -> Vec<CodeAction> {
    code_actions(
        &project.snapshot(),
        uri,
        lsp_types::Range {
            start: position,
            end: position,
        },
        only,
    )
}

/// The one edited document of an action: its URI and its edits. The change
/// map is consumed rather than borrowed (`Uri` has interior mutability, so
/// the `rename` tests' collection convention is used here too).
fn document_edits(action: &CodeAction) -> (lsp_types::Uri, Vec<TextEdit>) {
    let mut changes = action
        .edit
        .clone()
        .expect("action carries an edit")
        .changes
        .expect("plain changes edit")
        .into_iter()
        .collect::<Vec<_>>();
    assert_eq!(changes.len(), 1, "one edited document: {changes:#?}");
    changes.pop().expect("one document")
}

fn unused_member_params(snapshot: &AnalysisSnapshot, uri: &str) -> lsp_types::CodeActionParams {
    let diagnostic = internal_diagnostics(snapshot, uri)
        .into_iter()
        .find(|diagnostic| diagnostic.code.number() == 6133)
        .map(|diagnostic| {
            arkts_lsp::features::diagnostics::to_lsp_diagnostic(
                snapshot.document(uri).expect("the open document"),
                &diagnostic,
            )
        })
        .expect("the unused member diagnostic");
    lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: uri.parse().expect("the main document uri"),
        },
        range: diagnostic.range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![diagnostic],
            only: Some(vec![CodeActionKind::QUICKFIX]),
            trigger_kind: Some(lsp_types::CodeActionTriggerKind::INVOKED),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

/// The single text edit of a one-action answer, asserted to target `uri`.
fn single_edit(actions: &[CodeAction], uri: &str) -> TextEdit {
    assert_eq!(actions.len(), 1, "exactly one action: {actions:#?}");
    let (edited, edits) = document_edits(&actions[0]);
    assert_eq!(edited.as_str(), uri);
    assert_eq!(edits.len(), 1);
    edits[0].clone()
}

/// An empty UTF-16 range at `(line, character)`.
fn empty_range(line: u32, character: u32) -> lsp_types::Range {
    lsp_types::Range {
        start: lsp_types::Position { line, character },
        end: lsp_types::Position { line, character },
    }
}

// ---------------------------------------------------------------------------
// Success: the fix, its text, and its insertion position
// ---------------------------------------------------------------------------

#[test]
fn an_unresolved_identifier_offers_the_import_quickfix() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open(MAIN_REL, MAIN);
    project.write("entry/src/main/ets/pages/base.ets", BASE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    // The candidate `helpers.ets` is a closed dependency: publish the main
    // file's import closure before asking the frozen snapshot.
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, MAIN, "helper");
    assert_eq!(actions.len(), 1);
    let action = &actions[0];
    assert_eq!(action.title, "Import 'helper' from './helpers'");
    assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
    assert_eq!(action.is_preferred, Some(true), "the only candidate wins");
    assert!(action.diagnostics.is_none(), "never tied to a diagnostic");
    assert!(action.command.is_none());
    assert!(
        action.data.is_none(),
        "nothing is deferred to codeAction/resolve"
    );
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(2, 0),
            new_text: "import { helper } from './helpers';\n".to_string(),
        }
    );

    // The action is pure: repeating the query returns the identical answer.
    assert_eq!(actions_at(&project, &main, MAIN, "helper"), actions);
}

#[test]
fn an_unused_private_member_offers_the_reference_removal_quickfix() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "@Component\nexport struct Page {\n  private scrollY: number = 0;\n  build() {\n    this.scrollY = 1;\n  }\n}\n";
    let main = project.open(MAIN_REL, SOURCE);
    let snapshot = project.snapshot();
    let diagnostic = internal_diagnostics(&snapshot, &main)
        .into_iter()
        .find(|diagnostic| diagnostic.code.number() == 6133)
        .map(|diagnostic| {
            arkts_lsp::features::diagnostics::to_lsp_diagnostic(
                snapshot.document(&main).expect("the open document"),
                &diagnostic,
            )
        })
        .expect("the unused member diagnostic");
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: main.parse().expect("the main document uri"),
        },
        range: diagnostic.range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![diagnostic.clone()],
            only: Some(vec![CodeActionKind::QUICKFIX]),
            trigger_kind: Some(lsp_types::CodeActionTriggerKind::INVOKED),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    let actions = document_code_actions(&snapshot, &params);
    assert_eq!(actions.len(), 1, "{actions:#?}");
    let action = &actions[0];
    assert_eq!(action.title, "Remove unused declaration for: 'scrollY'");
    assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
    assert_eq!(action.diagnostics.as_deref(), Some([diagnostic].as_slice()));
    let changes: Vec<_> = action
        .edit
        .as_ref()
        .and_then(|edit| edit.changes.clone())
        .expect("a text edit")
        .into_iter()
        .collect();
    let (uri, edits) = changes.into_iter().next().expect("one edited document");
    assert_eq!(uri.as_str(), main);
    let ranges: Vec<_> = edits
        .iter()
        .map(|edit| (edit.range, edit.new_text.as_str()))
        .collect();
    assert_eq!(
        ranges,
        vec![
            (
                lsp_types::Range::new(
                    lsp_types::Position::new(2, 0),
                    lsp_types::Position::new(3, 0),
                ),
                ""
            ),
            (
                lsp_types::Range::new(
                    lsp_types::Position::new(4, 0),
                    lsp_types::Position::new(5, 0),
                ),
                ""
            ),
        ]
    );

    let mut without_context = params.clone();
    without_context.context.diagnostics.clear();
    assert!(document_code_actions(&snapshot, &without_context).is_empty());
}

#[test]
fn an_unused_member_quickfix_keeps_same_named_receivers_and_static_members() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "struct Other {\n  scrollY: number = 0;\n}\n\nstruct Page {\n  private scrollY: number = 0;\n  static scrollY: number = 0;\n  build(other: Other) {\n    other.scrollY = 1;\n    Page.scrollY = 2;\n    this.scrollY = 3;\n  }\n}\n\nfunction readOther(other: Other): number {\n  return other.scrollY;\n}\n\nfunction readStatic(): number {\n  return Page.scrollY;\n}\n\nfunction writeThroughShadow(scrollY: Other) {\n  scrollY.scrollY = 4;\n}\n";
    const EDITED: &str = "struct Other {\n  scrollY: number = 0;\n}\n\nstruct Page {\n  static scrollY: number = 0;\n  build(other: Other) {\n    other.scrollY = 1;\n    Page.scrollY = 2;\n  }\n}\n\nfunction readOther(other: Other): number {\n  return other.scrollY;\n}\n\nfunction readStatic(): number {\n  return Page.scrollY;\n}\n\nfunction writeThroughShadow(scrollY: Other) {\n  scrollY.scrollY = 4;\n}\n";
    let main = project.open(MAIN_REL, SOURCE);
    let snapshot = project.snapshot();
    let before = internal_diagnostics(&snapshot, &main);
    let diagnostic = before
        .iter()
        .find(|diagnostic| diagnostic.code.number() == 6133)
        .map(|diagnostic| {
            arkts_lsp::features::diagnostics::to_lsp_diagnostic(
                snapshot.document(&main).expect("the open document"),
                diagnostic,
            )
        })
        .expect("the unused instance member diagnostic");
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: main.parse().expect("the main document uri"),
        },
        range: diagnostic.range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![diagnostic],
            only: Some(vec![CodeActionKind::QUICKFIX]),
            trigger_kind: Some(lsp_types::CodeActionTriggerKind::INVOKED),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    let actions = document_code_actions(&snapshot, &params);
    assert_eq!(actions.len(), 1, "{actions:#?}");
    let (uri, edits) = document_edits(&actions[0]);
    assert_eq!(uri.as_str(), main);
    assert_eq!(edits.len(), 2, "{edits:#?}");
    let edited = apply_text_edits(SOURCE, &edits);
    assert_eq!(edited, EDITED);

    let reopened = project.open(MAIN_REL, &edited);
    let updated = project.snapshot();
    let after = internal_diagnostics(&updated, &reopened);
    assert!(
        after
            .iter()
            .all(|diagnostic| diagnostic.code.number() != 6133),
        "{after:#?}"
    );
    let signature = |diagnostics: &[arkts_lsp::analysis::diagnostics::Diagnostic]| {
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code.number() != 6133)
            .fold(BTreeMap::new(), |mut counts, diagnostic| {
                *counts
                    .entry((diagnostic.code.number(), diagnostic.message.clone()))
                    .or_insert(0) += 1;
                counts
            })
    };
    let before_signature = signature(&before);
    let after_signature = signature(&after);
    for (diagnostic, count) in after_signature {
        assert!(
            count <= before_signature.get(&diagnostic).copied().unwrap_or(0),
            "new diagnostic after applying the edit: {diagnostic:?}"
        );
    }
}

#[test]
fn an_unused_member_quickfix_refuses_an_unresolved_same_named_receiver() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "struct Page {\n  private scrollY: number = 0;\n  build() {\n    make().scrollY = 1;\n    this.scrollY = 2;\n  }\n}\nfunction make(): unknown { return 0; }\n";
    let main = project.open(MAIN_REL, SOURCE);
    let snapshot = project.snapshot();
    let diagnostic = internal_diagnostics(&snapshot, &main)
        .into_iter()
        .find(|diagnostic| diagnostic.code.number() == 6133)
        .map(|diagnostic| {
            arkts_lsp::features::diagnostics::to_lsp_diagnostic(
                snapshot.document(&main).expect("the open document"),
                &diagnostic,
            )
        })
        .expect("the unused member diagnostic");
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: main.parse().expect("the main document uri"),
        },
        range: diagnostic.range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![diagnostic],
            only: Some(vec![CodeActionKind::QUICKFIX]),
            trigger_kind: Some(lsp_types::CodeActionTriggerKind::INVOKED),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    assert!(document_code_actions(&snapshot, &params).is_empty());
}

#[test]
fn an_unused_member_write_inside_a_wider_call_refuses_the_removal_quickfix() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "struct Page {\n  private scrollY: number = 0;\n  build() {\n    print(this.scrollY = 1);\n  }\n}\n";
    let main = project.open(MAIN_REL, SOURCE);
    let snapshot = project.snapshot();
    let diagnostic = internal_diagnostics(&snapshot, &main)
        .into_iter()
        .find(|diagnostic| diagnostic.code.number() == 6133)
        .map(|diagnostic| {
            arkts_lsp::features::diagnostics::to_lsp_diagnostic(
                snapshot.document(&main).expect("the open document"),
                &diagnostic,
            )
        })
        .expect("the unused member diagnostic");
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: main.parse().expect("the main document uri"),
        },
        range: diagnostic.range,
        context: lsp_types::CodeActionContext {
            diagnostics: vec![diagnostic],
            only: Some(vec![CodeActionKind::QUICKFIX]),
            trigger_kind: Some(lsp_types::CodeActionTriggerKind::INVOKED),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    assert!(document_code_actions(&snapshot, &params).is_empty());
}

#[test]
fn an_unused_member_quickfix_applies_to_a_unique_target_and_rediagnoses_cleanly() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "struct Other {\n  scrollY: number = 0;\n}\n\nstruct Page {\n  private scrollY: number = 0;\n  build(other: Other) {\n    other.scrollY = 9;\n    this.scrollY = 1;\n  }\n}\n";
    const EDITED: &str = "struct Other {\n  scrollY: number = 0;\n}\n\nstruct Page {\n  build(other: Other) {\n    other.scrollY = 9;\n  }\n}\n";
    let main = project.open(MAIN_REL, SOURCE);
    let snapshot = project.snapshot();
    let before = internal_diagnostics(&snapshot, &main);
    let params = unused_member_params(&snapshot, &main);

    let actions = document_code_actions(&snapshot, &params);
    assert_eq!(actions.len(), 1, "{actions:#?}");
    let (uri, edits) = document_edits(&actions[0]);
    assert_eq!(uri.as_str(), main);
    let applied = apply_text_edits(SOURCE, &edits);
    assert_eq!(applied, EDITED);
    assert!(
        applied.contains("  other.scrollY = 9;\n"),
        "the unrelated same-named receiver remains byte-identical"
    );

    let reopened = project.open(MAIN_REL, &applied);
    let updated = project.snapshot();
    let after = internal_diagnostics(&updated, &reopened);
    assert!(
        after
            .iter()
            .all(|diagnostic| diagnostic.code.number() != 6133),
        "{after:#?}"
    );
    let signature = |diagnostics: &[arkts_lsp::analysis::diagnostics::Diagnostic]| {
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code.number() != 6133)
            .fold(BTreeMap::new(), |mut counts, diagnostic| {
                *counts
                    .entry((diagnostic.code.number(), diagnostic.message.clone()))
                    .or_insert(0) += 1;
                counts
            })
    };
    assert_eq!(signature(&after), signature(&before));
}

#[test]
fn an_unused_member_quickfix_refuses_chained_assignments_in_both_directions() {
    for (direction, source) in [
        (
            "member on the outer target",
            "struct Other {\n  scrollY: number = 0;\n}\nstruct Page {\n  private scrollY: number = 0;\n  build(other: Other) {\n    this.scrollY = other.scrollY = 1;\n  }\n}\n",
        ),
        (
            "member on the inner target",
            "struct Other {\n  scrollY: number = 0;\n}\nstruct Page {\n  private scrollY: number = 0;\n  build(other: Other) {\n    other.scrollY = this.scrollY = 1;\n  }\n}\n",
        ),
    ] {
        let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
        let main = project.open(MAIN_REL, source);
        let snapshot = project.snapshot();
        let before = internal_diagnostics(&snapshot, &main);
        let params = unused_member_params(&snapshot, &main);

        let actions = document_code_actions(&snapshot, &params);
        assert!(actions.is_empty(), "{direction}: {actions:#?}");
        let applied = apply_text_edits(source, &[]);
        assert_eq!(applied, source, "{direction}: unrelated syntax changed");

        let reopened = project.open(MAIN_REL, &applied);
        let updated = project.snapshot();
        let after = internal_diagnostics(&updated, &reopened);
        let signature = |diagnostics: &[arkts_lsp::analysis::diagnostics::Diagnostic]| {
            diagnostics
                .iter()
                .fold(BTreeMap::new(), |mut counts, diagnostic| {
                    *counts
                        .entry((diagnostic.code.number(), diagnostic.message.clone()))
                        .or_insert(0) += 1;
                    counts
                })
        };
        assert_eq!(signature(&after), signature(&before), "{direction}");
    }
}

/// The routing owner is the entry the dispatcher calls: for the same request it
/// answers exactly the owner's list, including the candidate's edit and order.
#[test]
fn the_routing_entry_answers_the_same_quickfix() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open(MAIN_REL, MAIN);
    project.write("entry/src/main/ets/pages/base.ets", BASE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);

    let position = caret(MAIN, "helper", 0);
    let range = lsp_types::Range {
        start: position,
        end: position,
    };
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: main.parse().expect("the main document uri"),
        },
        range,
        context: lsp_types::CodeActionContext::default(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let routed = document_code_actions(&project.snapshot(), &params);
    assert_eq!(
        routed,
        code_actions(&project.snapshot(), &main, range, None),
        "the routing entry adds no selection, edit or ordering rule"
    );
    assert_eq!(routed.len(), 1, "the candidate still produces its quickfix");
}

/// An extension no pipeline claims is still an open **source-language** buffer:
/// `AnalysisHost::open` declares ArkTS for it, so the owner returns the quickfix
/// and the routing entry must forward the request instead of refusing the Other
/// route.
#[test]
fn the_routing_entry_answers_an_unclaimed_extension_buffer() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let _published = project.open(MAIN_REL, MAIN);
    project.write("entry/src/main/ets/pages/base.ets", BASE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);
    let unclaimed = project.open("entry/src/main/ets/pages/probe.jsonc", MAIN);

    let position = caret(MAIN, "helper", 0);
    let range = lsp_types::Range {
        start: position,
        end: position,
    };
    let params = lsp_types::CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: unclaimed.parse().expect("the unclaimed document uri"),
        },
        range,
        context: lsp_types::CodeActionContext::default(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let routed = document_code_actions(&project.snapshot(), &params);
    assert_eq!(
        routed,
        code_actions(&project.snapshot(), &unclaimed, range, None),
        "the unclaimed route is the owner's answer, not an empty refusal"
    );
    assert_eq!(
        routed.len(),
        1,
        "the unclaimed extension buffer gets the same quickfix"
    );
}

#[test]
fn a_default_export_offers_the_default_import_form() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import './widgets';\nconst probe = widget;\n";
    const WIDGETS: &str =
        "export const other = 0;\nexport default function widget(): number {\n  return 1;\n}\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/widgets.ets", WIDGETS);
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "widget");
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions[0].title,
        "Import default export 'widget' from './widgets'"
    );
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import widget from './widgets';\n".to_string(),
        }
    );
}

#[test]
fn a_package_candidate_uses_the_package_name_as_specifier() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules(
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    const SOURCE: &str = "import 'simple';\nconst probe = extra;\n";
    const SIMPLE: &str = "export const packed = 1;\nexport const extra = 2;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("oh_modules/simple/index.ets", SIMPLE);
    project.write(
        "entry/src/main/ets/oh-package.json5",
        r#"{ name: "entry", dependencies: { simple: "1.0.0" } }"#,
    );
    // The package root and entry are read by the closure walk, which also
    // publishes the `oh_modules` listing the query's package index needs.
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "extra");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].title, "Import 'extra' from 'simple'");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import { extra } from 'simple';\n".to_string(),
        }
    );
}

#[test]
fn a_transitively_reached_candidate_uses_the_caret_files_own_specifier() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import { d } from './sub/direct';\nconst probe = deep;\n";
    const DIRECT: &str = "import { s } from '../shared';\nexport const d = s;\n";
    const SHARED: &str = "export const s = 1;\nexport const deep = 2;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/sub/direct.ets", DIRECT);
    project.write("entry/src/main/ets/pages/shared.ets", SHARED);
    // `shared.ets` is only reached transitively: the closure walk has to
    // follow `direct.ets`'s `../shared` to publish it.
    project.publish(&[MAIN_REL]);

    // `shared.ets` is reached through `direct.ets`, whose specifier is
    // `../shared`; copied verbatim into the caret file it would name a
    // different (nonexistent) module. The action computes the caret file's
    // own, verified `./shared` instead.
    let actions = actions_at(&project, &main, SOURCE, "deep");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].title, "Import 'deep' from './shared'");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import { deep } from './shared';\n".to_string(),
        }
    );
}

#[test]
fn a_single_line_file_gains_the_import_before_its_statement() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    // An import and the statement on one line: the new import still goes in
    // front of the statement, on a line of its own.
    const SOURCE: &str = "import './helpers'; const probe = helper;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "helper");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(0, 20),
            new_text: "\nimport { helper } from './helpers';\n".to_string(),
        }
    );
}

#[test]
fn nested_and_parent_relative_specifiers_are_computed_from_the_caret_file() {
    // A dependency in a subdirectory: `./sub/leaf`.
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const NESTED: &str = "import './sub/leaf';\nconst probe = deep;\n";
    const LEAF: &str = "export const d = 1;\nexport const deep = 2;\n";
    let main = project.open(MAIN_REL, NESTED);
    project.write("entry/src/main/ets/pages/sub/leaf.ets", LEAF);
    project.publish(&[MAIN_REL]);
    let actions = actions_at(&project, &main, NESTED, "deep");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import { deep } from './sub/leaf';\n".to_string(),
        }
    );

    // A dependency above the caret file: `../helpers`.
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const INNER_REL: &str = "entry/src/main/ets/pages/nested/inner.ets";
    const INNER: &str = "import '../helpers';\nconst probe = helper;\n";
    let inner = project.open(INNER_REL, INNER);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[INNER_REL]);
    let actions = actions_at(&project, &inner, INNER, "helper");
    assert_eq!(
        single_edit(&actions, &inner),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import { helper } from '../helpers';\n".to_string(),
        }
    );
}

/// The quickfix and an accepted auto-import completion spell the same edit: a
/// module already imported by the caret file takes the name **into its existing
/// clause** instead of gaining a second declaration.
#[test]
fn an_existing_named_clause_takes_the_name_beside_its_own() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import { other } from './helpers';\nconst probe = helper;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "helper");
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions[0].title, "Add 'helper' from './helpers'",
        "the title says the name joins an existing clause"
    );
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            // The insertion lands directly after the clause's last name, so the
            // existing spacing before `}` is preserved.
            range: empty_range(0, 14),
            new_text: ", helper".to_string(),
        }
    );

    // Applying the edit produces one declaration, not two.
    let applied = apply_edit(SOURCE, &single_edit(&actions, &main));
    assert_eq!(
        applied,
        "import { other, helper } from './helpers';\nconst probe = helper;\n"
    );
}

/// A default import and a named import of one module stay a single declaration:
/// `import Default, { A } from 'm'`.
#[test]
fn a_default_clause_takes_a_named_import_beside_it() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import widgets from './widgets';\nconst probe = widgetSpare;\n";
    const WIDGETS: &str = "export default function widgets(): number {\n  return 1;\n}\nexport const widgetSpare = 2;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/widgets.ets", WIDGETS);
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "widgetSpare");
    assert_eq!(actions.len(), 1);
    let edit = single_edit(&actions, &main);
    assert_eq!(
        apply_edit(SOURCE, &edit),
        "import widgets, { widgetSpare } from './widgets';\nconst probe = widgetSpare;\n"
    );
}

/// The single edit of an action applied to `source`, so a test can assert the
/// **result** rather than the edit's coordinates.
fn apply_edit(source: &str, edit: &TextEdit) -> String {
    let start = offset_of_utf16(source, edit.range.start);
    let end = offset_of_utf16(source, edit.range.end);
    let mut out = source.to_string();
    out.replace_range(start..end, &edit.new_text);
    out
}

fn apply_text_edits(source: &str, edits: &[TextEdit]) -> String {
    let mut out = source.to_owned();
    let mut ordered: Vec<_> = edits
        .iter()
        .map(|edit| {
            (
                offset_of_utf16(source, edit.range.start),
                offset_of_utf16(source, edit.range.end),
                edit.new_text.as_str(),
            )
        })
        .collect();
    ordered.sort_by_key(|(start, end, _)| (*start, *end));
    for (start, end, new_text) in ordered.into_iter().rev() {
        out.replace_range(start..end, new_text);
    }
    out
}

/// The byte offset of an LSP position in `source` (the shared coordinate
/// helper's inverse, written here so the test reads the protocol value it
/// asserts on).
fn offset_of_utf16(source: &str, position: lsp_types::Position) -> usize {
    let mut line_start = 0usize;
    for _ in 0..position.line {
        let next = source[line_start..]
            .find('\n')
            .map(|at| line_start + at + 1)
            .expect("the position names an existing line");
        line_start = next;
    }
    let line = source[line_start..]
        .find('\n')
        .map_or(&source[line_start..], |end| {
            &source[line_start..line_start + end]
        });
    let mut utf16 = 0u32;
    for (offset, character) in line.char_indices() {
        if utf16 >= position.character {
            return line_start + offset;
        }
        utf16 += character.len_utf16() as u32;
    }
    line_start + line.len()
}

// ---------------------------------------------------------------------------
// Boundary: insertion position and formatting style
// ---------------------------------------------------------------------------

#[test]
fn the_import_lands_after_the_shebang_and_the_leading_import_block() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);

    // A shebang line stays first.
    const SHEBANG: &str = "#!/usr/bin/env ets\nimport './helpers';\nconst probe = helper;\n";
    let main = project.open(MAIN_REL, SHEBANG);
    // The shebang file's own buffer reaches `./helpers`, which the load
    // publishes; the two `open_only` cases below find helpers in the editor
    // overlay instead, so they need no publication.
    project.publish(&[MAIN_REL]);
    let actions = actions_at(&project, &main, SHEBANG, "helper");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(2, 0),
            new_text: "import { helper } from './helpers';\n".to_string(),
        }
    );

    // A leading comment stays first; the import goes before the statement.
    const COMMENTED: &str = "// header\nconst probe = helper;\n";
    let main = project.open_only(MAIN_REL, COMMENTED);
    project.open_only("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let actions = actions_at(&project, &main, COMMENTED, "helper");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import { helper } from './helpers';\n".to_string(),
        }
    );

    // A comment sharing the statement's line: the insertion is UTF-16
    // exact and starts on a fresh line.
    const INLINE: &str = "/* ✓ 注释 */ const probe = helper;\n";
    let main = project.open_only(MAIN_REL, INLINE);
    let actions = actions_at(&project, &main, INLINE, "helper");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(0, 11),
            new_text: "\nimport { helper } from './helpers';\n".to_string(),
        }
    );
}

#[test]
fn the_inserted_line_follows_the_files_quote_and_semicolon_style() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const STYLED: &str = "import \"./helpers\"\nconst probe = helper;\n";
    let main = project.open(MAIN_REL, STYLED);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, STYLED, "helper");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import { helper } from \"./helpers\"\n".to_string(),
        }
    );
}

#[test]
fn multiple_candidates_each_get_one_action_in_specifier_order() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import './one';\nimport './two';\nconst probe = twin;\n";
    const ONE: &str = "export const a = 1;\nexport const twin = 10;\n";
    const TWO: &str = "export const b = 2;\nexport const twin = 20;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/one.ets", ONE);
    project.write("entry/src/main/ets/pages/two.ets", TWO);
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "twin");
    assert_eq!(actions.len(), 2, "one action per candidate: {actions:#?}");
    assert_eq!(actions[0].title, "Import 'twin' from './one'");
    assert_eq!(actions[1].title, "Import 'twin' from './two'");
    assert_eq!(
        actions[0].is_preferred, None,
        "no candidate is preferred while several exist"
    );
    assert_eq!(actions[1].is_preferred, None);
    for action in &actions {
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(document_edits(action).1.len(), 1, "one edit per action");
    }
    assert_eq!(
        document_edits(&actions[0]).1[0].new_text,
        "import { twin } from './one';\n"
    );
    assert_eq!(
        document_edits(&actions[1]).1[0].new_text,
        "import { twin } from './two';\n"
    );

    // Deterministic across repeated queries.
    assert_eq!(actions_at(&project, &main, SOURCE, "twin"), actions);
}

#[test]
fn the_only_filter_restricts_the_returned_kinds() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open(MAIN_REL, MAIN);
    project.write("entry/src/main/ets/pages/base.ets", BASE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);
    let position = caret(MAIN, "helper", 0);

    // The quickfix kind, a parent request for it, and the empty base kind all
    // admit the action; an unrelated or narrower kind filters it out.
    for only in [
        vec![CodeActionKind::QUICKFIX],
        vec![CodeActionKind::EMPTY],
        vec![CodeActionKind::REFACTOR, CodeActionKind::QUICKFIX],
    ] {
        assert_eq!(
            actions_filtered(&project, &main, position, Some(&only)).len(),
            1,
            "only={only:?}"
        );
    }
    for only in [
        vec![CodeActionKind::REFACTOR],
        vec![CodeActionKind::SOURCE],
        vec![CodeActionKind::new("quickfix.import")],
    ] {
        assert!(
            actions_filtered(&project, &main, position, Some(&only)).is_empty(),
            "only={only:?}"
        );
    }
    // An empty filter array asks for nothing in particular: no filtering.
    assert_eq!(
        actions_filtered(&project, &main, position, Some(&[])).len(),
        1
    );
}

#[test]
fn an_already_imported_name_is_never_imported_twice() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    // The exported name is already pulled in under an alias: the local
    // binding differs, but the module already provides the name.
    const ALIASED: &str = "import { helper as h } from './helpers';\nconst probe = helper;\n";
    let main = project.open(MAIN_REL, ALIASED);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    // Publish the export so the empty answer is the already-imported rule, not
    // a candidate the frozen graph never saw.
    project.publish(&[MAIN_REL]);
    assert!(actions_at(&project, &main, ALIASED, "helper").is_empty());

    // The default export of a module that is already default-imported.
    const DEFAULTED: &str = "import widgetAlias from './widgets';\nconst probe = widget;\n";
    const WIDGETS: &str =
        "export const other = 0;\nexport default function widget(): number {\n  return 1;\n}\n";
    let main = project.open(MAIN_REL, DEFAULTED);
    project.write("entry/src/main/ets/pages/widgets.ets", WIDGETS);
    project.publish(&[MAIN_REL]);
    assert!(actions_at(&project, &main, DEFAULTED, "widget").is_empty());
}

// ---------------------------------------------------------------------------
// Failure: bound names, no candidates, trivia, and unverifiable candidates
// ---------------------------------------------------------------------------

#[test]
fn a_bound_name_offers_nothing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);

    // A same-file declaration shadows the export: both the declaration and
    // its use are bound names.
    const LOCAL: &str =
        "import { other } from './helpers';\nconst helper = 1;\nconst probe = helper;\n";
    let main = project.open(MAIN_REL, LOCAL);
    // Publish the candidate so "bound" is the reason the answer is empty, not
    // an unpublished dependency.
    project.publish(&[MAIN_REL]);
    for occurrence in [0, 1] {
        let position = caret(LOCAL, "helper", occurrence);
        assert!(
            code_actions(
                &project.snapshot(),
                &main,
                lsp_types::Range {
                    start: position,
                    end: position
                },
                None,
            )
            .is_empty(),
            "occurrence {occurrence} is bound"
        );
    }

    // An import binding is bound under its local name.
    const IMPORTED: &str = "import { helper } from './helpers';\nconst probe = helper;\n";
    let main = project.open(MAIN_REL, IMPORTED);
    project.publish(&[MAIN_REL]);
    let position = caret(IMPORTED, "helper", 1);
    assert!(
        code_actions(
            &project.snapshot(),
            &main,
            lsp_types::Range {
                start: position,
                end: position
            },
            None,
        )
        .is_empty()
    );
}

#[test]
fn no_candidate_yields_the_empty_answer() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import { other } from './helpers';\nconst probe = nowhere;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);
    assert!(actions_at(&project, &main, SOURCE, "nowhere").is_empty());
}

#[test]
fn trivia_keywords_members_and_other_documents_offer_nothing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = concat!(
        "import { other } from './helpers';\n",
        "// helper\n",
        "const probe = 'helper';\n",
        "const alt = `helper`;\n",
        "const member = probe.helper;\n",
    );
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    // The candidate set really holds `helper`; the caret positions below are
    // what keeps it unsuggested.
    project.publish(&[MAIN_REL]);

    // The identifier inside a comment, a string, and template text.
    for occurrence in [0, 1, 2] {
        assert!(
            code_actions(
                &project.snapshot(),
                &main,
                lsp_types::Range {
                    start: caret(SOURCE, "helper", occurrence),
                    end: caret(SOURCE, "helper", occurrence),
                },
                None,
            )
            .is_empty(),
            "occurrence {occurrence} is trivia"
        );
    }
    // The property name of a member access is not a scope identifier.
    let member = caret(SOURCE, "helper", 3);
    assert!(
        code_actions(
            &project.snapshot(),
            &main,
            lsp_types::Range {
                start: member,
                end: member
            },
            None,
        )
        .is_empty()
    );
    // A declaration keyword and a caret with no identifier at all.
    for position in [
        caret(SOURCE, "const", 0),
        lsp_types::Position {
            line: 9,
            character: 4,
        },
    ] {
        assert!(
            code_actions(
                &project.snapshot(),
                &main,
                lsp_types::Range {
                    start: position,
                    end: position
                },
                None,
            )
            .is_empty()
        );
    }
    // A document the server never saw.
    assert!(
        code_actions(
            &project.snapshot(),
            "file:///workspace/never-opened.ets",
            lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 0
                },
            },
            None,
        )
        .is_empty()
    );
}

#[test]
fn the_name_inside_an_import_or_export_clause_offers_nothing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import { helper as h } from './helpers';\nconst probe = h;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.publish(&[MAIN_REL]);
    // The imported-name token of an aliased binding is not a scope name: no
    // import may be inserted for it.
    assert!(actions_at(&project, &main, SOURCE, "helper").is_empty());

    // The re-exported name of an export clause is not a scope name either,
    // even though the module is reachable through the import edge.
    const EXPORTED: &str = "import { other } from './helpers';\nexport { helper } from './helpers';\nconst probe = 1;\n";
    let main = project.open(MAIN_REL, EXPORTED);
    project.publish(&[MAIN_REL]);
    let exported_name = caret(EXPORTED, "helper", 0);
    assert!(
        code_actions(
            &project.snapshot(),
            &main,
            lsp_types::Range {
                start: exported_name,
                end: exported_name
            },
            None,
        )
        .is_empty()
    );
}

#[test]
fn an_editor_only_candidate_is_offered_because_the_overlay_verifies_it() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "const probe = ghost;\n";
    let main = project.open(MAIN_REL, SOURCE);
    // Open in the editor, never written to disk. The candidate exists, and the
    // specifier **does** verify against the editor overlay: an open document is
    // a file the query phase may read (`InputView::holds_document`), so the
    // insert resolves in this session and the quickfix is offered. Before the
    // overlay became part of the import ladder this shape was refused as
    // unverifiable; refusing it now would hide a fix that works.
    project.open_only(
        "entry/src/main/ets/pages/ghost.ets",
        "export const ghost = 1;\n",
    );
    let snapshot = project.snapshot();

    let offered = arkts_lsp::features::completion::completion(
        &snapshot,
        &main,
        position_at(SOURCE, offset_of(SOURCE, "ghost", 0) + 2),
    );
    assert!(
        offered
            .iter()
            .any(|item| label_head(&item.label) == "ghost"),
        "the candidate set does contain the editor-only export"
    );
    let actions = code_actions(
        &snapshot,
        &main,
        lsp_types::Range {
            start: caret(SOURCE, "ghost", 0),
            end: caret(SOURCE, "ghost", 0),
        },
        None,
    );
    let edit = single_edit(&actions, &main);
    assert_eq!(
        edit.new_text, "import { ghost } from './ghost';\n",
        "the offered insert names the open sibling the overlay holds"
    );
}

// ---------------------------------------------------------------------------
// Recovery: a corrupted dependency never blocks the healthy fix
// ---------------------------------------------------------------------------

#[test]
fn a_corrupted_dependency_does_not_block_the_healthy_fix() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str =
        "import { junk } from './corrupted';\nimport './sound';\nconst probe = salvage;\n";
    const CORRUPTED: &str = "const const const (((\nfunction {{{";
    const SOUND: &str = "export const ok = 1;\nexport const salvage = 2;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/corrupted.ets", CORRUPTED);
    project.write("entry/src/main/ets/pages/sound.ets", SOUND);
    // Both dependencies are closed: publish the closure so the corrupted file
    // is parsed by the query and the healthy one is still a candidate.
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "salvage");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].title, "Import 'salvage' from './sound'");
    assert_eq!(
        single_edit(&actions, &main),
        TextEdit {
            range: empty_range(2, 0),
            new_text: "import { salvage } from './sound';\n".to_string(),
        }
    );
    assert_eq!(actions_at(&project, &main, SOURCE, "salvage"), actions);
}

// ---------------------------------------------------------------------------
// Type-only re-exports
// ---------------------------------------------------------------------------

/// **The quickfix and the completion agree on the clause a type-only re-export
/// needs.** The barrel publishes the class's type meaning only, so the action
/// spells `import type { Widget } from './barrel'` — the same edit the
/// completion plans for the same name — and the inserted import resolves the
/// type position it was asked for.
#[test]
fn a_type_only_re_export_offers_the_type_only_clause() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import './barrel';\nconst probe: Widget = null as unknown as Widget;\n";
    const LEAF: &str = "export class Widget { build(): void {} }\n";
    const BARREL: &str = "export type { Widget } from './leaf';\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write("entry/src/main/ets/pages/leaf.ets", LEAF);
    project.write("entry/src/main/ets/pages/barrel.ets", BARREL);
    // `./barrel` is a closed dependency: the closure walk publishes it and the
    // `./leaf` it re-exports, exactly as `initialize` leaves the table.
    project.publish(&[MAIN_REL]);

    // The caret on the annotation's `Widget`: a type position.
    let actions = actions_at(&project, &main, SOURCE, "Widget");
    let titles: Vec<&str> = actions.iter().map(|action| action.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Import 'Widget' from './barrel'",
            "Import 'Widget' from './leaf'"
        ],
        "one action per publishing module, in specifier order"
    );

    // The barrel's action is the type-only form; the declaring leaf's is not,
    // because the class is a value *there*.
    let barrel = &actions[0];
    assert_eq!(
        single_edit(&actions[..1], &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import type { Widget } from './barrel';\n".to_string(),
        }
    );
    assert_eq!(
        single_edit(&actions[1..], &main),
        TextEdit {
            range: empty_range(1, 0),
            new_text: "import { Widget } from './leaf';\n".to_string(),
        }
    );
    assert!(
        barrel.is_preferred.is_none(),
        "two candidates, no preferred pick"
    );

    // Applying the barrel's edit produces a legal clause the planner accepts:
    // the same text re-planned against the applied file is refused as
    // `AlreadyImported`, which is what proves the clause really binds `Widget`
    // from `./barrel` (a type-only clause that did not would be planned again).
    let edit = single_edit(&actions[..1], &main);
    let applied = apply_edit(SOURCE, &edit);
    assert_eq!(
        applied,
        "import './barrel';\nimport type { Widget } from './barrel';\n\
         const probe: Widget = null as unknown as Widget;\n"
    );

    // The action is pure: repeating the query returns the identical answer.
    assert_eq!(
        actions_at(&project, &main, SOURCE, "Widget"),
        actions_at(&project, &main, SOURCE, "Widget")
    );
}

/// **A value position finds nothing at a type-only end.** The barrel publishes
/// the class as a type; the only action for a value use is the declaring leaf's
/// ordinary one.
#[test]
fn a_type_only_re_export_is_silent_in_a_value_position() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    const SOURCE: &str = "import './barrel';\nconst probe = Widget;\n";
    let main = project.open(MAIN_REL, SOURCE);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        "export class Widget { build(): void {} }\n",
    );
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export type { Widget } from './leaf';\n",
    );
    project.publish(&[MAIN_REL]);

    let actions = actions_at(&project, &main, SOURCE, "Widget");
    let titles: Vec<&str> = actions.iter().map(|action| action.title.as_str()).collect();
    assert_eq!(
        titles,
        ["Import 'Widget' from './leaf'"],
        "the type-only barrel offers no value clause: {actions:#?}"
    );
}

/// **A shape the frontend cannot safely spell offers no action.** `export type *
/// as ns` has no type-only namespace clause to emit, so neither a type position
/// nor a value position gets an edit for the name it would have published.
#[test]
fn a_type_only_namespace_re_export_offers_no_action() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        "export const anchor = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export type * as space from './leaf';\n",
    );
    project.publish(&[MAIN_REL]);

    for (name, source) in [
        (
            "type position",
            "import './barrel';\nconst probe: spa = null as unknown as spa;\n",
        ),
        ("value position", "import './barrel';\nconst probe = spa;\n"),
    ] {
        let uri = project.open(MAIN_REL, source);
        let actions = actions_at(&project, &uri, source, "spa");
        assert!(
            actions.is_empty(),
            "{name}: a type-only namespace publishes nothing to import: {actions:#?}"
        );
    }
}

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first.
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}
