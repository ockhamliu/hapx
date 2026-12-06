//! Same-scope overload identity and safe rename.
//!
//! Every declaration of a same-scope `function` overload group must share one
//! symbol identity, so `references`, `definition`, `documentHighlight` and
//! `rename` report all of them. Renaming from a call site must rewrite every
//! signature and the implementation, not just the first signature and the
//! call; a partial edit is silently broken code.
//!
//! The tests below cover both directions the hazard takes: false edits (a
//! same-named symbol in another scope, in another declaration space, or a
//! property name, must not be rewritten) and missed edits (a declaration token
//! left behind, or an occurrence in a file the query cannot see).
//!
//! Reference evidence is the DevEco-shipped customized TypeScript language
//! service (`getRenameInfo`/`findRenameLocations`/`getDefinitionAtPosition`).
//! Cases marked *reference-verified* below reproduce its answers; the shapes it
//! cannot answer (the LSP-layer `textDocument/definition` shape, and the
//! `define` of a closed file) carry an explicit note instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{InvalidRename, RenameError, prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::answers::edits_for;
use arkts_lsp_test_support::answers::ranges_of;
use arkts_lsp_test_support::answers::touched_uris;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use lsp_server::{Connection, Message, Notification, Request, RequestId};

const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

/// The canonical overload group: two signatures and the implementation,
/// called twice. Reference `findRenameLocations` from *any* of the five
/// tokens names all five.
const OVERLOADS: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "const first = pick(1);\n",
    "const second = pick('a');\n",
);

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A hermetic temporary project with explicit modules, plus the analysis host
/// over it (the `crossfile_navigation.rs` convention: no manifest discovery).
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
            config_digest: "overload-identity".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    /// Write `rel` to disk without opening it: a *closed* file.
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    /// Write `rel` and open it as a document: an *open* file.
    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Replace an open document's whole text through the LSP change path.
    fn edit(&mut self, rel: &str, text: &str) {
        let path = self.path(rel);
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

    /// The current snapshot over a **preloaded** project: every file written
    /// under the module source root is a check target, so the file table is
    /// provably the whole fixture and a cross-file rename may cross it. The
    /// precondition is asserted, not assumed: without it the same request is
    /// refused instead of answered (`rename_closure_safety.rs`).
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

/// A module-less project over one document opened at `uri` (the
/// `unit_features.rs` convention): it is the project's only check target, so
/// the file table is provably the whole project and a rename of an exported
/// declaration may answer.
fn snapshot_for_at(uri: &str, source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(uri, 1, source));
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "the open document is the project: {:?}",
        host.input_completeness()
    );
    host.snapshot()
}

// divergence: the signature differs from arkts_lsp_test_support::snapshot::snapshot_for (arity or return type).
fn snapshot_for(source: &str) -> AnalysisSnapshot {
    snapshot_for_at(URI, source)
}

/// A snapshot whose document is pinned to an explicit source-root feature
/// set.
fn snapshot_with_features(
    source: &str,
    features: arkts_lsp::syntax::SyntaxFeatureSet,
) -> AnalysisSnapshot {
    use arkts_lsp::base_db::{SourceRootConfig, SourceRootId};

    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(URI, 1, source));
    let root = SourceRootId::from_raw(1);
    host.set_file_source_root(URI, root);
    host.set_source_root_config(
        root,
        SourceRootConfig {
            syntax_features: features,
            ..SourceRootConfig::arkts()
        },
    );
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "the open document is the project: {:?}",
        host.input_completeness()
    );
    host.snapshot()
}

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "overload-identity".to_string(),
    })
}

// ---------------------------------------------------------------------------
// Position and edit helpers
// ---------------------------------------------------------------------------

fn location(uri: &str, source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

/// The renamed ranges a `textDocument/rename` answer carries for `uri`,
/// asserting every edit spells `new_name`.
fn renamed_ranges(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> Vec<lsp_types::Range> {
    let edit = rename(snapshot, uri, position, new_name)
        .expect("valid rename name")
        .expect("rename resolves");
    edits_for(&edit, uri)
        .into_iter()
        .map(|edit| {
            assert_eq!(edit.new_text, new_name, "every edit spells the new name");
            edit.range
        })
        .collect()
}

/// The renamed ranges of `source`'s `occurrences` of `needle`, sorted like
/// [`renamed_ranges`].
fn expected_ranges(source: &str, needle: &str, occurrences: &[usize]) -> Vec<lsp_types::Range> {
    let mut out = ranges_of(source, needle, occurrences);
    out.sort_by_key(|range| (range.start.line, range.start.character));
    out
}

/// The full sorted edit content of a rename, across every touched document:
/// the determinism comparison of [`renamed_ranges`], without the
/// `HashMap`-iteration nondeterminism of the raw `changes` map.
fn edit_snapshot(edit: &lsp_types::WorkspaceEdit) -> Vec<(String, Vec<lsp_types::TextEdit>)> {
    touched_uris(edit)
        .into_iter()
        .map(|uri| {
            let edits = edits_for(edit, &uri);
            (uri, edits)
        })
        .collect()
}

/// The numeric diagnostic codes of `uri`, sorted.
fn diagnostic_codes(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<i32> {
    let (_, diagnostics) =
        arkts_lsp::features::diagnostics::document_diagnostics(snapshot, uri, None);
    let mut codes: Vec<i32> = diagnostics
        .iter()
        .filter_map(|diagnostic| match &diagnostic.code {
            Some(lsp_types::NumberOrString::Number(code)) => Some(*code),
            _ => None,
        })
        .collect();
    codes.sort();
    codes
}

// ---------------------------------------------------------------------------
// Overload identity: every declaration of the group is one symbol
// ---------------------------------------------------------------------------

#[test]
fn rename_from_every_occurrence_rewrites_the_whole_overload_group() {
    // Reference-verified: renaming from any of the five tokens rewrites all
    // five — the two signatures, the implementation, and both calls.
    let snapshot = snapshot_for(OVERLOADS);
    let expected = expected_ranges(OVERLOADS, "pick", &[0, 1, 2, 3, 4]);
    for occurrence in 0..5 {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(OVERLOADS, "pick", occurrence),
                "choose"
            ),
            expected,
            "renaming from occurrence #{occurrence} must rewrite the whole overload group"
        );
    }
}

#[test]
fn references_from_every_occurrence_report_every_overload_declaration() {
    // Reference-verified: `findReferences` from any token answers all five
    // occurrences.
    let snapshot = snapshot_for(OVERLOADS);
    let all: Vec<lsp_types::Location> = (0..5)
        .map(|occurrence| location(URI, OVERLOADS, "pick", occurrence))
        .collect();
    for occurrence in 0..5 {
        assert_eq!(
            references(
                &snapshot,
                URI,
                position_of(OVERLOADS, "pick", occurrence),
                true
            ),
            all,
            "references from occurrence #{occurrence}"
        );
    }
    // Without the declaration the four use sites stay: the group contributes
    // exactly one declaration each for the two signatures and the
    // implementation.
    assert_eq!(
        references(&snapshot, URI, position_of(OVERLOADS, "pick", 3), false),
        vec![
            location(URI, OVERLOADS, "pick", 3),
            location(URI, OVERLOADS, "pick", 4),
        ]
    );
}

#[test]
fn definition_reports_every_overload_declaration() {
    // The reference answers `getDefinitionAtPosition` with a *single*
    // location for an overload group (the implementation from a signature, the
    // first signature from a call), while its reference search reports every
    // declaration of the merged name. The full group is the answer pinned
    // here: it is a superset that never names a declaration the reference
    // would not, and it matches the reference's own answer at an export
    // specifier and at an `export { … }` token (all three declarations).
    let snapshot = snapshot_for(OVERLOADS);
    let expected: Vec<lsp_types::Location> = (0..3)
        .map(|occurrence| location(URI, OVERLOADS, "pick", occurrence))
        .collect();
    for occurrence in 0..5 {
        assert_eq!(
            definitions(&snapshot, URI, position_of(OVERLOADS, "pick", occurrence)),
            expected,
            "definitions from occurrence #{occurrence}"
        );
        // The single-location accessor keeps the earliest declaration, the
        // historical answer for a position on the group leader.
        assert_eq!(
            definition(&snapshot, URI, position_of(OVERLOADS, "pick", occurrence)),
            Some(expected[0].clone())
        );
    }
}

#[test]
fn highlight_reports_every_overload_declaration() {
    // Every anchor of the group highlights all five tokens, not only the caret
    // token: the group is one symbol for `documentHighlight` too.
    let snapshot = snapshot_for(OVERLOADS);
    let expected: Vec<lsp_types::Range> = (0..5)
        .map(|occurrence| range_of(OVERLOADS, "pick", occurrence))
        .collect();
    for occurrence in 0..5 {
        let highlighted: Vec<lsp_types::Range> =
            document_highlight(&snapshot, URI, position_of(OVERLOADS, "pick", occurrence))
                .into_iter()
                .map(|highlight| highlight.range)
                .collect();
        assert_eq!(
            highlighted, expected,
            "highlight at occurrence #{occurrence} must report the whole group"
        );
    }
}

#[test]
fn prepare_rename_keeps_the_caret_token_as_placeholder() {
    let snapshot = snapshot_for(OVERLOADS);
    for occurrence in 0..5 {
        assert_eq!(
            prepare_rename(&snapshot, URI, position_of(OVERLOADS, "pick", occurrence)),
            Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
                range: range_of(OVERLOADS, "pick", occurrence),
                placeholder: "pick".to_string(),
            }),
            "prepareRename at occurrence #{occurrence}"
        );
    }
}

// ---------------------------------------------------------------------------
// Missed-edit cases: every shape an overload occurrence can take
// ---------------------------------------------------------------------------

/// A second overload group, recursion inside the implementation, a call from
/// another function, and two value references (a binding and a callback).
const CALLS_AND_VALUES: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return pick(value);\n",
    "}\n",
    "function use(value: number): string {\n",
    "  return pick(value);\n",
    "}\n",
    "const asValue = pick;\n",
    "const mapped = [1].map(pick);\n",
);

#[test]
fn overload_called_from_another_function_and_recursively() {
    // Reference-verified: the rename set is the three declarations, the
    // recursive call, the call from `use`, and both value references.
    let snapshot = snapshot_for(CALLS_AND_VALUES);
    let every = [0, 1, 2, 3, 4, 5, 6];
    let expected = expected_ranges(CALLS_AND_VALUES, "pick", &every);
    for occurrence in every {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(CALLS_AND_VALUES, "pick", occurrence),
                "choose"
            ),
            expected,
            "renaming from occurrence #{occurrence}"
        );
    }
}

#[test]
fn exotic_use_sites_are_all_rewritten() {
    // A default parameter, a computed key, a nested arrow and a method body
    // are all uses of the group, not only calls and plain value references.
    let source = concat!(
        "function route(v: number): string;\n",
        "function route(v: string): string;\n",
        "function route(v: number | string): string { return String(v); }\n",
        "function grab(x: string = route(1)): string { return x; }\n",
        "const keyed = { [route(2)]: 1 };\n",
        "const arrow = () => route(3);\n",
        "class D { m(): string { return route(4); } }\n",
    );
    let snapshot = snapshot_for(source);
    let expected = expected_ranges(source, "route", &[0, 1, 2, 3, 4, 5, 6]);
    for occurrence in 0..7 {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(source, "route", occurrence),
                "guide"
            ),
            expected,
            "occurrence #{occurrence}"
        );
    }
}

#[test]
fn a_decorator_token_is_a_use_of_the_group() {
    // The decorator token renames with the two declarations it decorates and
    // with the held value.
    let source = concat!(
        "function mark(target: Object): void;\n",
        "function mark(target: Object): void { }\n",
        "@mark\n",
        "class Decorated { }\n",
        "const held = mark;\n",
    );
    let snapshot = snapshot_for(source);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "mark", 0), "tag"),
        expected_ranges(source, "mark", &[0, 1, 2, 3])
    );
}

/// An exported group and an `export { … }` clause (local export table entry).
const EXPORTED_CLAUSE: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "export { pick };\n",
    "export { pick as select };\n",
    "const called = pick(1);\n",
);

#[test]
fn overload_reexported_from_the_same_file_rewrites_the_local_specifiers() {
    // Reference-verified: `findRenameLocations` from a declaration includes
    // the `export { pick }` token, and the alias token (`select`) is never
    // touched.
    let snapshot = snapshot_for(EXPORTED_CLAUSE);
    let expected = expected_ranges(EXPORTED_CLAUSE, "pick", &[0, 1, 2, 3, 4, 5]);
    let edit = rename(
        &snapshot,
        URI,
        position_of(EXPORTED_CLAUSE, "pick", 5),
        "choose",
    )
    .expect("valid name")
    .expect("rename resolves");
    assert_eq!(touched_uris(&edit), vec![URI.to_string()]);
    assert_eq!(edits_for(&edit, URI), text_edits(&expected, "choose"));
    // The exported alias `select` is a name of its own: renaming the group
    // leaves it alone (`edits_for` above proves it: only `pick` tokens).
    assert!(
        !edits_for(&edit, URI)
            .iter()
            .any(|edit| edit.range == range_of(EXPORTED_CLAUSE, "select", 0)),
        "the export alias keeps its spelling"
    );
}

// divergence: the signature differs from arkts_lsp_test_support::answers::text_edits (arity or return type).
/// The expected edit list for `ranges`, sorted like [`edits_for`].
fn text_edits(ranges: &[lsp_types::Range], new_name: &str) -> Vec<lsp_types::TextEdit> {
    let mut edits: Vec<lsp_types::TextEdit> = ranges
        .iter()
        .map(|range| lsp_types::TextEdit {
            range: *range,
            new_text: new_name.to_string(),
        })
        .collect();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    edits
}

/// Exported overloads plus an importer that calls them and holds one as a
/// value.
const LIB_EXPORTED: &str = concat!(
    "export function pick(value: number): string;\n",
    "export function pick(value: string): string;\n",
    "export function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
);

const MAIN_IMPORTING: &str = concat!(
    "import { pick } from './lib';\n",
    "const a = pick(1);\n",
    "const held = pick;\n",
);

#[test]
fn exported_overloads_rename_across_two_open_files() {
    // Reference-verified: renaming from the declaring file rewrites the three
    // declarations *and* every importer token — the specifier and the two
    // uses. (This implementation additionally renames the declaring file when
    // the anchor is an importer use, which keeps the export name and the
    // specifier consistent; the reference stays local from an importer use,
    // leaving them inconsistent.)
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib = project.open("entry/src/main/ets/pages/lib.ets", LIB_EXPORTED);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_IMPORTING);
    let snapshot = project.snapshot();

    let edit = rename(
        &snapshot,
        &lib,
        position_of(LIB_EXPORTED, "pick", 1),
        "choose",
    )
    .expect("valid name")
    .expect("rename resolves");
    let mut expected_uris = vec![lib.clone(), main.clone()];
    expected_uris.sort();
    assert_eq!(touched_uris(&edit), expected_uris);
    assert_eq!(
        edits_for(&edit, &lib),
        text_edits(&expected_ranges(LIB_EXPORTED, "pick", &[0, 1, 2]), "choose")
    );
    assert_eq!(
        edits_for(&edit, &main),
        text_edits(
            &expected_ranges(MAIN_IMPORTING, "pick", &[0, 1, 2]),
            "choose"
        )
    );
}

#[test]
fn overload_declared_in_a_closed_file_renames_from_an_open_call() {
    // The declaring file is on disk only (never opened). The module graph
    // reads it for the query and its whole token stream is scanned, so the
    // overload group is complete in that direction.
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_IMPORTING);
    let lib_path = project.write("entry/src/main/ets/pages/lib.ets", LIB_EXPORTED);
    let lib = path_to_uri(&lib_path);
    let snapshot = project.snapshot();

    let edit = rename(
        &snapshot,
        &main,
        position_of(MAIN_IMPORTING, "pick", 1),
        "choose",
    )
    .expect("valid name")
    .expect("rename resolves");
    let mut expected_uris = vec![lib.clone(), main.clone()];
    expected_uris.sort();
    assert_eq!(touched_uris(&edit), expected_uris);
    assert_eq!(
        edits_for(&edit, &lib),
        text_edits(&expected_ranges(LIB_EXPORTED, "pick", &[0, 1, 2]), "choose")
    );
    assert_eq!(
        edits_for(&edit, &main),
        text_edits(
            &expected_ranges(MAIN_IMPORTING, "pick", &[0, 1, 2]),
            "choose"
        )
    );
}

/// A barrel re-export in the middle of the chain.
#[test]
fn overloads_reach_through_a_reexport_barrel() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let base = project.open("entry/src/main/ets/pages/base.ets", LIB_EXPORTED);
    let barrel = project.open(
        "entry/src/main/ets/pages/barrel.ets",
        "export { pick } from './base';\n",
    );
    let user_src = "import { pick } from './barrel';\nconst a = pick(1);\nconst held = pick;\n";
    let user = project.open("entry/src/main/ets/pages/user.ets", user_src);
    let snapshot = project.snapshot();

    let edit = rename(
        &snapshot,
        &base,
        position_of(LIB_EXPORTED, "pick", 2),
        "choose",
    )
    .expect("valid name")
    .expect("rename resolves");
    let mut expected_uris = vec![base.clone(), barrel.clone(), user.clone()];
    expected_uris.sort();
    assert_eq!(touched_uris(&edit), expected_uris);
    assert_eq!(
        edits_for(&edit, &base),
        text_edits(&expected_ranges(LIB_EXPORTED, "pick", &[0, 1, 2]), "choose")
    );
    assert_eq!(
        edits_for(&edit, &barrel),
        text_edits(
            &expected_ranges("export { pick } from './base';\n", "pick", &[0]),
            "choose"
        )
    );
    assert_eq!(
        edits_for(&edit, &user),
        text_edits(&expected_ranges(user_src, "pick", &[0, 1, 2]), "choose")
    );
}

// ---------------------------------------------------------------------------
// False-edit cases: what must NOT be rewritten
// ---------------------------------------------------------------------------

/// An inner function of the same name in a nested function body.
const SHADOWED_INNER: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "function caller(): string {\n",
    "  function pick(value: boolean): string {\n",
    "    return String(value);\n",
    "  }\n",
    "  return pick(true) + pick('a');\n",
    "}\n",
    "const outer = pick(1);\n",
);

#[test]
fn an_inner_function_shadowing_the_group_is_a_symbol_of_its_own() {
    // Reference-verified: the module group's rename set is { three
    // declarations, the call after `caller` }; the inner function's is { its
    // declaration, its two calls }.
    let snapshot = snapshot_for(SHADOWED_INNER);
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(SHADOWED_INNER, "pick", 0),
            "choose"
        ),
        expected_ranges(SHADOWED_INNER, "pick", &[0, 1, 2, 6])
    );
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(SHADOWED_INNER, "pick", 4),
            "choose"
        ),
        expected_ranges(SHADOWED_INNER, "pick", &[3, 4, 5])
    );
    // The inner declaration token binds the inner function, not the group.
    assert_eq!(
        definitions(&snapshot, URI, position_of(SHADOWED_INNER, "pick", 3)),
        vec![location(URI, SHADOWED_INNER, "pick", 3)]
    );
}

/// A block-scoped function of the same name inside a function body.
const SHADOWED_BLOCK: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "function outer(): string {\n",
    "  { function pick(): string { return 'inner'; } pick(); }\n",
    "  return pick(1);\n",
    "}\n",
);

#[test]
fn a_block_scoped_function_is_not_part_of_the_outer_group() {
    // Reference-verified: same split.
    let snapshot = snapshot_for(SHADOWED_BLOCK);
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(SHADOWED_BLOCK, "pick", 1),
            "choose"
        ),
        expected_ranges(SHADOWED_BLOCK, "pick", &[0, 1, 2, 5])
    );
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(SHADOWED_BLOCK, "pick", 3),
            "choose"
        ),
        expected_ranges(SHADOWED_BLOCK, "pick", &[3, 4])
    );

    // Two sibling blocks each declare their own `pick`: neither reaches the
    // other.
    let siblings = concat!(
        "function outer(): string {\n",
        "  { function pick(): string { return 'a'; } return pick(); }\n",
        "}\n",
        "function other(): string {\n",
        "  { function pick(): string { return 'b'; } return pick(); }\n",
        "}\n",
    );
    let snapshot = snapshot_for(siblings);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(siblings, "pick", 0), "choose"),
        expected_ranges(siblings, "pick", &[0, 1])
    );
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(siblings, "pick", 2), "choose"),
        expected_ranges(siblings, "pick", &[2, 3])
    );
}

/// A same-named local variable in another scope.
const SHADOWED_LOCAL: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "function other(): number {\n",
    "  const pick = 2;\n",
    "  return pick;\n",
    "}\n",
    "const called = pick(1);\n",
);

#[test]
fn a_same_named_local_variable_is_never_rewritten() {
    // Reference-verified: the object's local `pick` binding and its read form
    // their own rename set.
    let snapshot = snapshot_for(SHADOWED_LOCAL);
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(SHADOWED_LOCAL, "pick", 0),
            "choose"
        ),
        expected_ranges(SHADOWED_LOCAL, "pick", &[0, 1, 2, 5])
    );
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(SHADOWED_LOCAL, "pick", 3),
            "choose"
        ),
        expected_ranges(SHADOWED_LOCAL, "pick", &[3, 4])
    );
}

/// A function group, an interface of the same name, and a namespace of the
/// same name: the three declaration spaces.
const THREE_SPACES: &str = concat!(
    "function Shape(a: number): string;\n",
    "function Shape(a: string): string;\n",
    "function Shape(a: number | string): string {\n",
    "  return String(a);\n",
    "}\n",
    "interface Shape { kind: number }\n",
    "namespace Shape { export const unit = 1; }\n",
    "const made = Shape(1);\n",
);

#[test]
fn a_same_named_interface_keeps_its_own_identity() {
    // Reference-verified: from the interface token the rename set is the
    // interface token alone. (The namespace token is a *residual*: the
    // reference merges `namespace Shape` into the function's symbol and
    // renames it together with the group, while this implementation merges
    // `function` declarations only — see the residual note in
    // `analysis::scope::merge_function_identities`. Renaming only the function
    // group still leaves valid code: the namespace keeps its own name.)
    let snapshot = snapshot_for(THREE_SPACES);
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(THREE_SPACES, "Shape", 3),
            "Form"
        ),
        expected_ranges(THREE_SPACES, "Shape", &[3])
    );
    // The function group never touches the interface, and the reference's
    // own function-group answer excludes it too.
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(THREE_SPACES, "Shape", 0),
            "Form"
        ),
        expected_ranges(THREE_SPACES, "Shape", &[0, 1, 2, 5])
    );
    assert_eq!(
        definitions(&snapshot, URI, position_of(THREE_SPACES, "Shape", 3)),
        vec![location(URI, THREE_SPACES, "Shape", 3)]
    );
}

#[test]
fn interface_type_uses_stay_out_of_the_function_group() {
    // The interface's own rename set is its declaration, the type-alias use
    // and the annotation; the function group's is the three declarations and
    // the call. No cross-space edit in either direction.
    let source = concat!(
        "interface route { kind: number }\n",
        "type alias = route;\n",
        "function route(v: number): string;\n",
        "function route(v: string): string;\n",
        "function route(v: number | string): string { return String(v); }\n",
        "let held: route = { kind: 1 };\n",
        "const x = route(1);\n",
    );
    let snapshot = snapshot_for(source);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "route", 0), "guide"),
        expected_ranges(source, "route", &[0, 1, 5])
    );
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "route", 2), "guide"),
        expected_ranges(source, "route", &[2, 3, 4, 6])
    );
    assert_eq!(
        definitions(&snapshot, URI, position_of(source, "route", 0)),
        vec![location(URI, source, "route", 0)]
    );
}

/// A property name spelling the group's name.
const PROPERTY_NAME: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "const holder = { pick: 1 };\n",
    "const called = pick(1);\n",
);

#[test]
fn a_same_named_property_name_stays_out_of_the_group() {
    // The object-literal key `{ pick: 1 }` must stay out of the group's edit
    // set: the reference gives that key a symbol of its own (`kind =
    // property`), and the group's rename answers its three declarations and
    // the call alone. An object literal's non-shorthand property name is a
    // name, not a reference, and is excluded by the property-name rule in
    // `features::navigation`, in the reference's exact shape.
    let snapshot = snapshot_for(PROPERTY_NAME);
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(PROPERTY_NAME, "pick", 0),
            "choose"
        ),
        expected_ranges(PROPERTY_NAME, "pick", &[0, 1, 2, 4]),
        "the group's declarations and call; the object key stays `pick`"
    );
    // The key's own caret names the **property symbol** it declares
    // (`R0-OBJECT-PROPERTY-SYMBOL`): its edits are the key and the access, never
    // the same-named function group.
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(PROPERTY_NAME, "pick", 3),
            "choose"
        ),
        expected_ranges(PROPERTY_NAME, "pick", &[3]),
        "the key's own caret names the property it declares"
    );

    // A member *read* through an object literal joins that property, never the
    // function group: the group's rename leaves both the key and the read in
    // place, and the property's own rename rewrites exactly the two.
    let accessed = concat!(
        "function pick(value: number): string;\n",
        "function pick(value: string): string;\n",
        "function pick(value: number | string): string { return String(value); }\n",
        "const holder = { pick: 1 };\n",
        "const got = holder.pick;\n",
        "const called = pick(1);\n",
    );
    let snapshot = snapshot_for(accessed);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(accessed, "pick", 0), "choose"),
        expected_ranges(accessed, "pick", &[0, 1, 2, 5]),
        "the key and the `holder.pick` read stay `pick`"
    );
    for caret in [3, 4] {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(accessed, "pick", caret),
                "choose"
            ),
            expected_ranges(accessed, "pick", &[3, 4]),
            "the property caret #{caret} answers the key and its access"
        );
    }
}

#[test]
fn renaming_into_an_existing_name_emits_the_edits_without_a_collision_check() {
    // Current behaviour. The reference API has no new-name input at all
    // (`getRenameInfo`/`findRenameLocations` take the old position only), so
    // no collision refusal is observable there either; the
    // rename is applied and the duplicate is left to the checker. We validate
    // the new name's *syntax* only, and answer the edit set.
    let source = format!(
        "{OVERLOADS}function choose(value: number): string {{\n  return String(value);\n}}\n"
    );
    let snapshot = snapshot_for(&source);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(&source, "pick", 3), "choose"),
        expected_ranges(OVERLOADS, "pick", &[0, 1, 2, 3, 4])
    );
    // The syntactic validation is still the only refusal: a reserved word or
    // a malformed identifier is an `InvalidRename` protocol error.
    assert!(matches!(
        rename(&snapshot, URI, position_of(&source, "pick", 3), "class"),
        Err(RenameError::Invalid(InvalidRename(_)))
    ));
    assert!(matches!(
        rename(&snapshot, URI, position_of(&source, "pick", 3), "1bad"),
        Err(RenameError::Invalid(InvalidRename(_)))
    ));
}

// ---------------------------------------------------------------------------
// Closed files: the completeness boundary, from both sides
// ---------------------------------------------------------------------------

#[test]
fn a_closed_importer_is_rewritten_once_the_project_is_preloaded() {
    // A closed importer must still be rewritten. Two properties make it work,
    // and the test pins both: the fixture preloads the project (asserted by
    // `Project::snapshot`), and the occurrence enumeration walks the whole
    // file table (`known_paths`) instead of the open documents. When the
    // precondition is *absent* the request is refused outright rather than
    // answered partially — that half lives in `rename_closure_safety.rs`
    // (`an_incomplete_project_refuses_a_rename_that_can_cross_files`).
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib = project.open("entry/src/main/ets/pages/lib.ets", LIB_EXPORTED);
    let main_path = project.write("entry/src/main/ets/pages/main.ets", MAIN_IMPORTING);
    let main = path_to_uri(&main_path);
    assert!(
        !project.snapshot().is_open(&main),
        "the importer stays closed"
    );
    let snapshot = project.snapshot();

    let edit = rename(
        &snapshot,
        &lib,
        position_of(LIB_EXPORTED, "pick", 0),
        "choose",
    )
    .expect("valid name")
    .expect("rename resolves");
    let mut expected_uris = vec![lib.clone(), main.clone()];
    expected_uris.sort();
    assert_eq!(
        touched_uris(&edit),
        expected_uris,
        "the closed importer is covered by the edit"
    );
    assert_eq!(
        edits_for(&edit, &lib),
        text_edits(&expected_ranges(LIB_EXPORTED, "pick", &[0, 1, 2]), "choose")
    );
    assert_eq!(
        edits_for(&edit, &main),
        text_edits(
            &expected_ranges(MAIN_IMPORTING, "pick", &[0, 1, 2]),
            "choose"
        ),
        "the importer's specifier and both call sites"
    );
    // A `WorkspaceEdit` is applied by the client: the query itself never
    // writes the closed file.
    assert_eq!(
        std::fs::read_to_string(&main_path).expect("read importer"),
        MAIN_IMPORTING,
        "a workspace edit never writes the file itself"
    );
}

// ---------------------------------------------------------------------------
// Language modes and feature gates
// ---------------------------------------------------------------------------

#[test]
fn typescript_mode_renames_the_same_overload_group() {
    // Reference-verified (`.ts` files): the rename set is identical to the
    // ArkTS one.
    let uri = "file:///workspace/project/src/page.ts";
    let snapshot = snapshot_for_at(uri, OVERLOADS);
    let expected = expected_ranges(OVERLOADS, "pick", &[0, 1, 2, 3, 4]);
    for occurrence in 0..5 {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                uri,
                position_of(OVERLOADS, "pick", occurrence),
                "choose"
            ),
            expected,
            "TypeScript mode, occurrence #{occurrence}"
        );
    }
}

/// JavaScript has no overload signatures, so a "group" there is a set of
/// duplicate `function` declarations (legal in JavaScript; the later one
/// wins at run time).
const JS_DUPLICATE_FUNCTIONS: &str = concat!(
    "function pick(a) { return a; }\n",
    "function pick(b) { return b; }\n",
    "const x = pick(1);\n",
);

#[test]
fn javascript_mode_duplicate_functions_share_one_identity() {
    // Reference-verified: `findRenameLocations` from either declaration or
    // from the call rewrites both declarations and the call;
    // `getDefinitionAtPosition` answers both declarations.
    let uri = "file:///workspace/project/src/page.js";
    let snapshot = snapshot_for_at(uri, JS_DUPLICATE_FUNCTIONS);
    let expected = expected_ranges(JS_DUPLICATE_FUNCTIONS, "pick", &[0, 1, 2]);
    for occurrence in 0..3 {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                uri,
                position_of(JS_DUPLICATE_FUNCTIONS, "pick", occurrence),
                "choose"
            ),
            expected,
            "JavaScript mode, occurrence #{occurrence}"
        );
    }
    assert_eq!(
        definitions(
            &snapshot,
            uri,
            position_of(JS_DUPLICATE_FUNCTIONS, "pick", 2)
        ),
        vec![
            location(uri, JS_DUPLICATE_FUNCTIONS, "pick", 0),
            location(uri, JS_DUPLICATE_FUNCTIONS, "pick", 1),
        ]
    );

    // The same identity holds in `.jsx` files.
    let jsx = "file:///workspace/project/src/page.jsx";
    let snapshot = snapshot_for_at(jsx, JS_DUPLICATE_FUNCTIONS);
    for occurrence in 0..3 {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                jsx,
                position_of(JS_DUPLICATE_FUNCTIONS, "pick", occurrence),
                "choose"
            ),
            expected,
            "JSX mode, occurrence #{occurrence}"
        );
    }
}

#[test]
fn the_arkui_feature_gate_does_not_change_overload_identity() {
    // `ParseConfig` exposes `SyntaxFeature::ArkUiDsl`; the name binder must be
    // gate-independent, so the rename set is the same with the gate on
    // (`SyntaxFeatureSet::ARKTS_DEFAULT`) and off.
    use arkts_lsp::syntax::{SyntaxFeature, SyntaxFeatureSet};

    let on = snapshot_with_features(OVERLOADS, SyntaxFeatureSet::ARKTS_DEFAULT);
    let off = snapshot_with_features(
        OVERLOADS,
        SyntaxFeatureSet::ARKTS_DEFAULT.without(SyntaxFeature::ArkUiDsl),
    );
    let expected = expected_ranges(OVERLOADS, "pick", &[0, 1, 2, 3, 4]);
    for snapshot in [&on, &off] {
        assert_eq!(
            renamed_ranges(snapshot, URI, position_of(OVERLOADS, "pick", 4), "choose"),
            expected
        );
        assert_eq!(
            definitions(snapshot, URI, position_of(OVERLOADS, "pick", 3)),
            (0..3)
                .map(|occurrence| location(URI, OVERLOADS, "pick", occurrence))
                .collect::<Vec<_>>()
        );
    }
}

// ---------------------------------------------------------------------------
// UTF-16 ranges
// ---------------------------------------------------------------------------

/// Non-BMP characters (`😀`, a surrogate pair) before renamed identifiers, on
/// their own lines: every returned range must be a UTF-16 range.
const NON_BMP: &str = concat!(
    "/* 😀 */ function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "const called = '😀' + pick(1);\n",
);

#[test]
fn rename_ranges_are_utf16_columns_after_non_bmp_text() {
    let snapshot = snapshot_for(NON_BMP);
    let ranges = renamed_ranges(&snapshot, URI, position_of(NON_BMP, "pick", 3), "choose");
    assert_eq!(ranges, expected_ranges(NON_BMP, "pick", &[0, 1, 2, 3]));
    // The declaration on the emoji comment line: `/* 😀 */ function ` is 17
    // code points but 18 UTF-16 units, so the name starts at character 18. A
    // byte- or code-point-based range would answer 20 or 17.
    assert_eq!(
        ranges[0].start,
        lsp_types::Position {
            line: 0,
            character: 18
        }
    );
    assert_eq!(
        ranges[3].start,
        lsp_types::Position {
            line: 5,
            character: 22
        }
    );
    assert_eq!(ranges[0].end.character, 22);
    assert_eq!(ranges[3].end.character, 26);
}

// ---------------------------------------------------------------------------
// Determinism
// ---------------------------------------------------------------------------

#[test]
fn repeated_renames_and_a_body_only_edit_are_deterministic() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open("entry/src/main/ets/pages/page.ets", OVERLOADS);
    let at = position_of(OVERLOADS, "pick", 3);

    let snapshot = project.snapshot();
    let first = rename(&snapshot, &page, at, "choose")
        .expect("valid name")
        .expect("rename resolves");
    // Same snapshot again: identical.
    let second = rename(&snapshot, &page, at, "choose")
        .expect("valid name")
        .expect("rename resolves");
    assert_eq!(edit_snapshot(&first), edit_snapshot(&second));
    // Every anchor of the group answers the same edit set.
    for occurrence in 0..5 {
        let edit = rename(
            &snapshot,
            &page,
            position_of(OVERLOADS, "pick", occurrence),
            "choose",
        )
        .expect("valid name")
        .expect("rename resolves");
        assert_eq!(
            edit_snapshot(&edit),
            edit_snapshot(&first),
            "anchor #{occurrence}"
        );
    }

    // An unrelated body-only edit that keeps every `pick` token in place (the
    // implementation body grows on its own line): a fresh snapshot, the same
    // edit set.
    let edited = OVERLOADS.replace("return String(value);", "return String(value) + '';");
    assert_ne!(edited, OVERLOADS);
    project.edit("entry/src/main/ets/pages/page.ets", &edited);
    let after = project.snapshot();
    assert_ne!(after.revision, snapshot.revision, "the edit is visible");
    let third = rename(&after, &page, at, "choose")
        .expect("valid name")
        .expect("rename resolves");
    assert_eq!(
        edit_snapshot(&third),
        edit_snapshot(&first),
        "a body-only edit must not move or change the overload edits"
    );
}

// ---------------------------------------------------------------------------
// Protocol: the client-visible definition shape
// ---------------------------------------------------------------------------

/// A hermetic project on disk for the LSP session (`ServerConfig` discovers it
/// from `build-profile.json5`).
fn protocol_project() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    std::fs::create_dir_all(root.join("entry/src/main/ets/pages")).expect("dirs");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"app\": { \"signingConfigs\": [] },\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [ { \"name\": \"default\" } ] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/page.ets\",\n  \"deviceTypes\": [\"phone\"]\n}\n",
    )
    .expect("module manifest");
    temp
}

fn protocol_uri(root: &Path) -> String {
    path_to_uri(&root.join("project/entry/src/main/ets/pages/page.ets"))
}

fn start_server(root: &Path) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    let config =
        arkts_lsp::ServerConfig::new(root.join("project"), root.join("sdk"), root.join("cache"));
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    (client, handle)
}

fn send(connection: &Connection, message: Message) {
    connection.sender.send(message).expect("send message");
}

// divergence: the signature differs from arkts_lsp_test_support::protocol::receive_response (arity or return type).
fn receive_response(connection: &Connection, id: i32) -> serde_json::Value {
    loop {
        let message = connection.receiver.recv().expect("server response");
        match message {
            Message::Response(response) if response.id == RequestId::from(id) => {
                return response.response_result.expect("success response");
            }
            Message::Response(_) | Message::Request(_) | Message::Notification(_) => {}
        }
    }
}

#[test]
fn protocol_definition_uses_the_array_shape_for_one_declaration_and_a_group() {
    let temp = protocol_project();
    let root = temp.path();
    let (connection, handle) = start_server(root);
    let uri_string = protocol_uri(root);

    send(
        &connection,
        Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_string(),
            lsp_types::InitializeParams {
                capabilities: lsp_types::ClientCapabilities::default(),
                workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                    uri: path_to_uri(&root.join("project")).parse().expect("uri"),
                    name: "overload-identity".to_string(),
                }]),
                ..lsp_types::InitializeParams::default()
            },
        )),
    );
    let _ = receive_response(&connection, 1);
    send(
        &connection,
        Message::Notification(Notification::new(
            "initialized".to_string(),
            lsp_types::InitializedParams {},
        )),
    );
    send(
        &connection,
        Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri_string.parse().expect("uri"),
                    language_id: "arkts".to_string(),
                    version: 1,
                    text: OVERLOADS.to_string(),
                },
            },
        )),
    );

    let definition_request = |id: i32, source: &str, needle: &str, occurrence: usize| {
        Message::Request(Request::new(
            RequestId::from(id),
            "textDocument/definition".to_string(),
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri_string.parse().expect("uri"),
                    },
                    position: position_of(source, needle, occurrence),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
    };

    // A call to an overload group: every declaration, in the array shape.
    send(&connection, definition_request(2, OVERLOADS, "pick", 3));
    let grouped: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(receive_response(&connection, 2)).expect("definition result");
    assert_eq!(
        grouped,
        Some(lsp_types::GotoDefinitionResponse::Array(
            (0..3)
                .map(|occurrence| location(&uri_string, OVERLOADS, "pick", occurrence))
                .collect()
        ))
    );

    // A declaration of a plain function keeps the same array shape as the
    // reference server, even though it has one location.
    let plain = "function single(): number {\n  return 1;\n}\nconst used = single();\n";
    send(
        &connection,
        Message::Notification(Notification::new(
            "textDocument/didChange".to_string(),
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri_string.parse().expect("uri"),
                    version: 2,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: plain.to_string(),
                }],
            },
        )),
    );
    send(&connection, definition_request(3, plain, "single", 0));
    let raw_array = receive_response(&connection, 3);
    let raw_locations = raw_array.as_array().expect("a Location array");
    assert_eq!(raw_locations.len(), 1, "exactly one Location: {raw_array}");
    let object = raw_locations[0].as_object().expect("a Location object");
    assert_eq!(object.len(), 2, "exactly `uri` and `range`: {raw_array}");
    assert_eq!(object["uri"], serde_json::json!(uri_string));
    let answer: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(raw_array).expect("definition result");
    assert_eq!(
        answer,
        Some(lsp_types::GotoDefinitionResponse::Array(vec![location(
            &uri_string,
            "function single(): number {\n  return 1;\n}\nconst used = single();\n",
            "single",
            0
        )]))
    );

    // A position that is not an identifier answers `null`.
    send(&connection, definition_request(5, plain, "{", 0));
    assert_eq!(
        receive_response(&connection, 5),
        serde_json::Value::Null,
        "a non-identifier position names no definition"
    );

    send(
        &connection,
        Message::Request(Request::new(
            RequestId::from(4),
            "shutdown".to_string(),
            serde_json::Value::Null,
        )),
    );
    let _ = receive_response(&connection, 4);
    send(
        &connection,
        Message::Notification(Notification::new(
            "exit".to_string(),
            serde_json::Value::Null,
        )),
    );
    let _ = handle.join().expect("server thread");
}

// ---------------------------------------------------------------------------
// Residuals: shapes deliberately not merged into one scope identity
// ---------------------------------------------------------------------------

/// Overloads declared inside a `namespace` body. They are *members* of the
/// document-symbol projection, not scope symbols, so
/// `analysis::scope::merge_function_identities` leaves them alone; the token
/// scan still reaches every one of them through the member-name fallback,
/// including a qualified `util.pick` access from outside the body.
const NAMESPACE_OVERLOADS: &str = concat!(
    "namespace util {\n",
    "  export function pick(value: number): string;\n",
    "  export function pick(value: string): string;\n",
    "  export function pick(value: number | string): string {\n",
    "    return String(value);\n",
    "  }\n",
    "  export const used = pick(1);\n",
    "}\n",
    "const out = util.pick(2);\n",
);

#[test]
fn namespace_member_overloads_rename_like_the_reference() {
    // Reference-verified: the three members, the unqualified call and the
    // qualified `util.pick(2)` access are one rename set. This implementation
    // reaches the same answer through the document-symbol fallback (the first
    // symbol of the name is the group's identity for unqualified member
    // tokens), not through a merged scope identity.
    let snapshot = snapshot_for(NAMESPACE_OVERLOADS);
    let expected = expected_ranges(NAMESPACE_OVERLOADS, "pick", &[0, 1, 2, 3, 4]);
    for occurrence in [0, 3, 4] {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(NAMESPACE_OVERLOADS, "pick", occurrence),
                "choose"
            ),
            expected,
            "namespace occurrence #{occurrence}"
        );
    }
}

#[test]
fn a_namespace_member_access_binds_its_own_namespace() {
    // A namespace and a function group can share a name. The qualifier of
    // `route.unit` resolves the *namespace*, so each half owns its own tokens
    // and neither rename leaves the qualifier behind: the group's rename keeps
    // `namespace route` intact, and the namespace's rename moves the
    // declaration and its qualifier together.
    let source = concat!(
        "function route(v: number): string;\n",
        "function route(v: string): string;\n",
        "function route(v: number | string): string { return String(v); }\n",
        "namespace route { export const unit = 1; }\n",
        "const a = route(1);\n",
        "const b = route.unit;\n",
    );
    let snapshot = snapshot_for(source);
    for occurrence in [0, 1, 2, 4] {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(source, "route", occurrence),
                "guide"
            ),
            expected_ranges(source, "route", &[0, 1, 2, 4]),
            "the group owns its declarations and its call; the qualifier () binds the namespace"
        );
    }
    for occurrence in [3, 5] {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(source, "route", occurrence),
                "guide"
            ),
            expected_ranges(source, "route", &[3, 5]),
            "the namespace declaration and the qualifier that binds it move together"
        );
    }
}

#[test]
fn default_export_overloads_are_one_group() {
    // `export default function` declarations form an ordinary same-scope
    // overload group.
    let source = concat!(
        "export default function route(v: number): string;\n",
        "export default function route(v: string): string;\n",
        "export default function route(v: number | string): string { return String(v); }\n",
        "const called = route(1);\n",
    );
    let snapshot = snapshot_for(source);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "route", 0), "guide"),
        expected_ranges(source, "route", &[0, 1, 2, 3])
    );
}

/// Two classes with a same-named method.
const TWO_CLASSES: &str = concat!(
    "class First {\n",
    "  move(): string { return 'a'; }\n",
    "}\n",
    "class Second {\n",
    "  move(): string { return 'b'; }\n",
    "}\n",
    "const a = new First().move();\n",
    "const b = new Second().move();\n",
);

#[test]
fn same_named_members_of_different_classes_keep_their_own_sets() {
    // Each class's member owns its identity: the reference gives each class's
    // `move` its own symbol — `First.move` is its declaration and
    // `new First().move()`, `Second.move` its own pair, and no caret reaches
    // the other class's tokens. A member declaration token binds the body that
    // declares it, and a receiver proving another type body is excluded.
    let snapshot = snapshot_for(TWO_CLASSES);
    for (caret, expected) in [
        (0, expected_ranges(TWO_CLASSES, "move", &[0, 2])),
        (2, expected_ranges(TWO_CLASSES, "move", &[0, 2])),
        (1, expected_ranges(TWO_CLASSES, "move", &[1, 3])),
        (3, expected_ranges(TWO_CLASSES, "move", &[1, 3])),
    ] {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(TWO_CLASSES, "move", caret),
                "shift"
            ),
            expected,
            "caret #{caret} answers its own class's pair (reference: First `[2:3, 7:23]`, Second `[5:3, 8:24]`)"
        );
    }
}

#[test]
fn members_of_a_class_with_overloads_rename_as_one_group() {
    // Reference-verified: the rename set of a method overload group is its
    // three declarations plus the `this.` and instance uses. Reached here
    // through the member fallback, like the namespace case above.
    let method_overloads = concat!(
        "class Calc {\n",
        "  pick(value: number): string;\n",
        "  pick(value: string): string;\n",
        "  pick(value: number | string): string {\n",
        "    return String(value);\n",
        "  }\n",
        "  run(): string {\n",
        "    return this.pick(1);\n",
        "  }\n",
        "}\n",
        "const made = new Calc().pick('a');\n",
    );
    let snapshot = snapshot_for(method_overloads);
    let expected = expected_ranges(method_overloads, "pick", &[0, 1, 2, 3, 4]);
    for occurrence in 0..5 {
        assert_eq!(
            renamed_ranges(
                &snapshot,
                URI,
                position_of(method_overloads, "pick", occurrence),
                "choose"
            ),
            expected,
            "method occurrence #{occurrence}"
        );
    }
    // The group is one declaration group in the duplicate rule too: two
    // bodyless signatures plus their implementation are a legal overload set,
    // and the reference reports **nothing** for it (DevEco 26.0.0.821 probe of
    // `class Calc { pick(v: number): string; pick(v: string): string;
    // pick(v: number | string): string { … } }` through the committed
    // `tests/reference/types/type_oracle.js`: zero semantic diagnostics — TS 2393,
    // "Duplicate function implementation.", is the code two *implementations*
    // draw, and this group has one). This used to be a recorded residual of two
    // fabricated TS 2300 reports; see
    // `crates/arkts/lsp/tests/analysis/scope.rs` for the per-shape binder evidence.
    assert_eq!(
        diagnostic_codes(&snapshot, URI),
        Vec::<i32>::new(),
        "a legal member overload group draws no duplicate report"
    );
}

#[test]
fn interface_member_overloads_with_a_call_site_rename_as_one_group() {
    // Same-named `function` members of one interface body share one
    // declaration group, exactly like module-scope overloads: every caret
    // answers both signatures and the call.
    let source = concat!(
        "interface Calc {\n",
        "  route(v: number): string;\n",
        "  route(v: string): string;\n",
        "}\n",
        "declare const calc: Calc;\n",
        "const x = calc.route(1);\n",
    );
    let snapshot = snapshot_for(source);
    let expected = expected_ranges(source, "route", &[0, 1, 2]);
    for caret in 0..3 {
        assert_eq!(
            renamed_ranges(&snapshot, URI, position_of(source, "route", caret), "guide"),
            expected,
            "caret #{caret} answers both signatures and the call"
        );
    }
}

#[test]
fn a_class_member_and_a_toplevel_group_keep_their_own_sets() {
    // A class member and a module-scope overload group that share a name are
    // two symbols: the group's four tokens and the member's pair never merge.
    let source = concat!(
        "class C { pick(): string { return 'c'; } }\n",
        "function pick(v: number): string;\n",
        "function pick(v: string): string;\n",
        "function pick(v: number | string): string { return String(v); }\n",
        "const x = pick(1);\n",
        "const y = new C().pick();\n",
    );
    let snapshot = snapshot_for(source);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "pick", 1), "choose"),
        expected_ranges(source, "pick", &[1, 2, 3, 4]),
        "the group's three declarations and its call"
    );
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "pick", 0), "choose"),
        expected_ranges(source, "pick", &[0, 5]),
        "the member's declaration and `new C().pick()`"
    );
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "pick", 5), "choose"),
        expected_ranges(source, "pick", &[0, 5]),
        "the use site anchors the member"
    );
}

/// An export clause that renames the exported name: `export { pick as select }`
/// with an importer spelling `select`.
const EXPORT_ALIASED: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): string;\n",
    "function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "export { pick as select };\n",
);

const IMPORT_ALIASED_EXPORT: &str = concat!(
    "import { select } from './lib';\n",
    "const a = select(1);\n",
);

#[test]
fn an_export_alias_importer_keeps_the_published_name() {
    // The local declaration group and its export clause are one rename set.
    // Importers spell the published alias, which is a separate identity.
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib = project.open("entry/src/main/ets/pages/lib.ets", EXPORT_ALIASED);
    let main = project.open("entry/src/main/ets/pages/main.ets", IMPORT_ALIASED_EXPORT);
    let snapshot = project.snapshot();

    let edit = rename(
        &snapshot,
        &lib,
        position_of(EXPORT_ALIASED, "pick", 0),
        "choose",
    )
    .expect("valid name")
    .expect("rename resolves");
    assert_eq!(
        edits_for(&edit, &lib),
        text_edits(
            &expected_ranges(EXPORT_ALIASED, "pick", &[0, 1, 2, 3]),
            "choose"
        )
    );
    assert_eq!(
        edits_for(&edit, &main),
        Vec::new(),
        "the importer keeps spelling the unchanged exported alias"
    );

    // The same identity rule holds without overloads.
    let single = "function helper(): string {\n  return 'x';\n}\nexport { helper as alias };\n";
    let single_import = "import { alias } from './lib2';\nconst b = alias();\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib2 = project.open("entry/src/main/ets/pages/lib2.ets", single);
    let main2 = project.open("entry/src/main/ets/pages/main2.ets", single_import);
    let snapshot = project.snapshot();
    let edit = rename(
        &snapshot,
        &lib2,
        position_of(single, "helper", 0),
        "renamed",
    )
    .expect("valid name")
    .expect("rename resolves");
    assert_eq!(
        edits_for(&edit, &main2),
        Vec::new(),
        "renaming the local helper leaves the published alias untouched"
    );
}
// ---------------------------------------------------------------------------
// The group is legal code: no fabricated duplicate diagnostic
// ---------------------------------------------------------------------------

#[test]
fn an_overload_group_is_not_reported_as_a_duplicate_declaration() {
    // The reference accepts this shape as legal: the `function-overloads`
    // positive syntax case parses with no diagnostics and the
    // `fn-overload-decl` type-oracle case has zero semantic diagnostics. The
    // module-scope duplicate check must not report `duplicate declaration of
    // 'pick'` on the second and third declaration (code 3005) — a fabricated
    // error on legal code that would also make the "one declaration group"
    // claim hollow in the diagnostics layer.
    //
    // The exemption is kind-aware: `function`/`function` unless the pair is an
    // overload relationship (one bodyless signature), plus a `function` after
    // a *type-only* declaration (`interface`/`type`), which shares no
    // declaration space with it. A collision with a value-space declaration
    // (`const`/`let`/`var`/`class`/`namespace`) still reports — see the shapes
    // at the end of this test.
    let snapshot = snapshot_for(OVERLOADS);
    let (_, diagnostics) =
        arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, URI, None);
    let duplicate_names: Vec<&lsp_types::Diagnostic> = diagnostics
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                Some(lsp_types::NumberOrString::Number(3005))
            )
        })
        .collect();
    assert!(
        duplicate_names.is_empty(),
        "legal overload group must not be reported as a duplicate: {duplicate_names:#?}"
    );
    // The call side is legal code too: the type stage relates `pick('a')` to
    // the signature the shared overload selection chose (`value: string`), not
    // to the group's first declaration. Before the checker took the
    // first signature, so this source carried one fabricated 2345
    // (`Argument of type 'string' is not assignable to parameter of type
    // 'number'.`) on a call the reference accepts; the shared selection is what
    // removes it, and the reference is silent here.
    let call_diagnostics: Vec<&lsp_types::Diagnostic> = diagnostics
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                Some(lsp_types::NumberOrString::Number(2345))
            )
        })
        .collect();
    assert!(
        call_diagnostics.is_empty(),
        "the selected overload signature accepts `pick('a')`: {call_diagnostics:#?}"
    );

    // Other legal shapes report no duplicate either: a lone signature with its
    // implementation, an ambient `declare function` pair, an exported declare
    // pair, and two identical signatures followed by the implementation.
    let legal: [(&str, &str); 4] = [
        (
            "signature + implementation",
            "function route(value: number): string;\nfunction route(value: number | string): string { return String(value); }\n",
        ),
        (
            "declare function pair",
            "declare function route(value: number): string;\ndeclare function route(value: string): string;\n",
        ),
        (
            "export declare pair",
            "export declare function route(value: number): string;\nexport declare function route(value: string): string;\n",
        ),
        (
            "two identical signatures + implementation",
            "function route(value: number): string;\nfunction route(value: number): string;\nfunction route(value: number | string): string { return String(value); }\n",
        ),
    ];
    for (name, source) in legal {
        let snapshot = snapshot_for(source);
        assert!(
            !diagnostic_codes(&snapshot, URI).contains(&3005),
            "{name} must not report a duplicate declaration"
        );
    }
    // An ambient pair in a `.d.ts` is legal too.
    let dts = "file:///workspace/project/entry/src/main/ets/types.d.ts";
    let snapshot = snapshot_for_at(
        dts,
        "declare function route(value: number): string;\ndeclare function route(value: string): string;\nconst x = route(1);\n",
    );
    assert_eq!(diagnostic_codes(&snapshot, dts), Vec::<i32>::new());

    // A repeated `const` (and a repeat of any other kind) still reports the
    // module-scope duplicate message.
    let duplicated_const = "const x = 1;\nconst x = 2;\n";
    let snapshot = snapshot_for(duplicated_const);
    let (_, diagnostics) =
        arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, URI, None);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].range,
        range_of(duplicated_const, "x", 1),
        "the later declaration is still the anchor"
    );

    // Two *implementations* are not an overload relationship: the reference
    // reports TS 2393 there, and the module-scope report stays
    // (`binder-duplicate-function` pins the same fixture shape; the message
    // convention for TS 2393 is still deferred).
    let duplicate_implementations = "function dup(): number {\n  return 1;\n}\nfunction dup(): number {\n  return 2;\n}\nconst used = dup();\n";
    let snapshot = snapshot_for(duplicate_implementations);
    assert_eq!(
        diagnostic_codes(&snapshot, URI),
        vec![3005],
        "the module-scope report stays"
    );
    let (_, diagnostics) =
        arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, URI, None);
    assert_eq!(
        diagnostics[0].range,
        range_of(duplicate_implementations, "dup", 1)
    );
    assert_eq!(
        diagnostics[0].message, "duplicate declaration of 'dup'",
        "the module-scope wording is unchanged"
    );
    // …and the pair is nevertheless one symbol for rename, like the reference's
    // binder.
    assert_eq!(
        renamed_ranges(
            &snapshot,
            URI,
            position_of(duplicate_implementations, "dup", 0),
            "renamed"
        ),
        expected_ranges(duplicate_implementations, "dup", &[0, 1, 2])
    );
}

#[test]
fn a_value_space_collision_before_an_overload_group_is_still_reported() {
    // Regression guard for the kind-aware exemption: an *earlier non-function*
    // declaration must not be silenced just because a later declaration is a
    // bodyless overload signature. Reference: `const`/`let`/`var` before an
    // overload list report `Duplicate identifier 'route'.` three times, a
    // `class` TS2813 + TS2814 twice, and a `namespace` TS2434. This layer keeps
    // the module-scope wording and reports the two *later* declarations of
    // each shape, which is the presence half of that evidence; the
    // message/count fidelity remains follow-up work.
    let colliding: [(&str, &str); 5] = [
        (
            "const",
            "const route = 1;\nfunction route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
        (
            "let",
            "let route = 1;\nfunction route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
        (
            "var",
            "var route = 1;\nfunction route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
        (
            "class",
            "class route { static unit = 1; }\nfunction route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
        (
            "namespace",
            "namespace route { export const unit = 1; }\nfunction route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
    ];
    for (name, source) in colliding {
        let snapshot = snapshot_for(source);
        let (_, diagnostics) =
            arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, URI, None);
        assert_eq!(
            diagnostic_codes(&snapshot, URI),
            vec![3005, 3005],
            "{name} before an overload list must report the signature and the implementation: {diagnostics:#?}"
        );
        assert_eq!(
            diagnostics[0].range,
            range_of(source, "route", 1),
            "{name}: anchored on the signature"
        );
        assert_eq!(
            diagnostics[1].range,
            range_of(source, "route", 2),
            "{name}: anchored on the implementation"
        );
        assert_eq!(
            diagnostics[0].message, "duplicate declaration of 'route'",
            "{name}: the module-scope wording"
        );
    }

    // The reverse order reports the `const`-side collision too: one report,
    // anchored on the later declaration of the pair.
    let reverse = "function route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\nconst route = 1;\n";
    let snapshot = snapshot_for(reverse);
    assert_eq!(diagnostic_codes(&snapshot, URI), vec![3005]);

    // The other side of the boundary: an earlier declaration that occupies
    // only the *type* space shares nothing with the function group, so it
    // stays silent — in the signature/implementation shape
    // and in the body-only variant (reference: zero diagnostics for both).
    for (name, source) in [
        (
            "interface before",
            "interface route { kind: number }\nfunction route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
        (
            "type before",
            "type route = number;\nfunction route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
        (
            "interface before a body-only function",
            "interface route { kind: number }\nfunction route(v: number | string): string { return String(v); }\n",
        ),
        (
            "type before a body-only function",
            "type route = number;\nfunction route(v: number | string): string { return String(v); }\n",
        ),
    ] {
        let snapshot = snapshot_for(source);
        let (_, diagnostics) =
            arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, URI, None);
        assert_eq!(
            diagnostics,
            Vec::new(),
            "{name}: a type-only declaration never collides with a function"
        );
    }

    // The retired residual: a type-only declaration declared *after* the group
    // used to draw the module-scope report, because that exemption was keyed on
    // the *incoming* declaration. Declaration merging now covers the pair in
    // both orders (the reference reports zero diagnostics for both).
    for (name, source) in [
        (
            "interface after",
            "function route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\ninterface route { kind: number }\n",
        ),
        (
            "type after",
            "function route(v: number): string;\nfunction route(v: number | string): string { return String(v); }\ntype route = number;\n",
        ),
    ] {
        let snapshot = snapshot_for(source);
        let (_, diagnostics) =
            arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, URI, None);
        assert_eq!(diagnostics, Vec::new(), "{name}");
    }
}

#[test]
fn merged_vars_share_one_identity_without_touching_the_function_group() {
    // `var` merging is another identity group: renaming it rewrites every
    // merged token, while a same-named function group keeps its own identity.
    let source = "var state = 1;\nvar state = 2;\nconst read = state;\n";
    let snapshot = snapshot_for(source);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "state", 0), "flag"),
        expected_ranges(source, "state", &[0, 1, 2])
    );
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "state", 2), "flag"),
        expected_ranges(source, "state", &[0, 1, 2])
    );

    let mixed = concat!(
        "var route = 1;\n",
        "function route(v: number): string;\n",
        "function route(v: number | string): string { return String(v); }\n",
        "const use = route;\n",
    );
    let snapshot = snapshot_for(mixed);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(mixed, "route", 0), "guide"),
        expected_ranges(mixed, "route", &[0]),
        "the var keeps its own identity"
    );
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(mixed, "route", 1), "guide"),
        expected_ranges(mixed, "route", &[1, 2, 3])
    );
}

#[test]
fn an_import_shadowed_by_a_local_group_stays_two_symbols() {
    let lib_src =
        "export function route(v: number): string;\nexport function route(v: string): string;\n";
    let main_src = concat!(
        "import { route } from './lib';\n",
        "function route(v: boolean): string;\n",
        "function route(v: boolean): string { return String(v); }\n",
        "const called = route(true);\n",
    );
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib = project.open("entry/src/main/ets/pages/lib.ets", lib_src);
    let main = project.open("entry/src/main/ets/pages/main.ets", main_src);
    let snapshot = project.snapshot();

    // The import binding token renames the remote declarations; the local
    // group is a different symbol.
    let edit = rename(&snapshot, &main, position_of(main_src, "route", 0), "guide")
        .expect("valid name")
        .expect("rename resolves");
    let mut expected_uris = vec![lib.clone(), main.clone()];
    expected_uris.sort();
    assert_eq!(touched_uris(&edit), expected_uris);
    assert_eq!(
        edits_for(&edit, &lib),
        text_edits(&expected_ranges(lib_src, "route", &[0, 1]), "guide")
    );
    assert_eq!(
        edits_for(&edit, &main),
        text_edits(&expected_ranges(main_src, "route", &[0]), "guide")
    );
    assert_eq!(
        renamed_ranges(&snapshot, &main, position_of(main_src, "route", 1), "guide"),
        expected_ranges(main_src, "route", &[1, 2, 3]),
        "the local group's declaration and its call stay together"
    );
}

#[test]
fn a_parameter_owns_the_nested_group_name() {
    // The parameter's set is the parameter and its read; the nested overload
    // group is a symbol of its own.
    let source = concat!(
        "function outer(route: number): number {\n",
        "  function route(): string;\n",
        "  function route(): string { return 'x'; }\n",
        "  return route;\n",
        "}\n",
    );
    let snapshot = snapshot_for(source);
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "route", 0), "choose"),
        expected_ranges(source, "route", &[0, 3])
    );
    assert_eq!(
        renamed_ranges(&snapshot, URI, position_of(source, "route", 1), "choose"),
        expected_ranges(source, "route", &[1, 2])
    );
}

/// A merged `var` group exported through a local export clause.
const LIB_MERGED_VAR: &str = concat!(
    "var state = 1;\n",
    "var state = 2;\n",
    "export { state };\n",
);

const MAIN_IMPORTING_STATE: &str =
    concat!("import { state } from './lib';\n", "const read = state;\n",);

#[test]
fn a_merged_var_export_is_not_canonicalized_and_the_gap_is_pinned() {
    // Current behaviour, a *narrower* guarantee than the function overload
    // group gets. `scope::canonical_identity` resolves a function group by
    // finding the declaration that owns the export table's item range; a
    // merged `var` group cannot be resolved that way, because the binder
    // replaced the merged declaration's own name token with the group identity
    // (`scope::hoist_vars`), so the later declaration's ItemTree range is
    // owned by no symbol and passes through unchanged. An importer therefore
    // binds the *later* declaration while in-file navigation uses the first:
    // `definitions` from the importer answers `lib@1:4` only, and a rename
    // from the importer rewrites that declaration plus the importer while the
    // first declaration and the export clause stay stale. Recorded so the gap
    // is not mistaken for the canonicalized behaviour the module graph
    // documents.
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let lib = project.open("entry/src/main/ets/pages/lib.ets", LIB_MERGED_VAR);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_IMPORTING_STATE);
    let snapshot = project.snapshot();

    let later = location(&lib, LIB_MERGED_VAR, "state", 1);
    for occurrence in 0..2 {
        assert_eq!(
            definitions(
                &snapshot,
                &main,
                position_of(MAIN_IMPORTING_STATE, "state", occurrence)
            ),
            vec![later.clone()],
            "the importer binds the later declaration, not the group identity"
        );
    }

    let edit = rename(
        &snapshot,
        &main,
        position_of(MAIN_IMPORTING_STATE, "state", 1),
        "flag",
    )
    .expect("valid name")
    .expect("rename resolves");
    let lib_edits = edits_for(&edit, &lib);
    assert_eq!(
        lib_edits,
        text_edits(&expected_ranges(LIB_MERGED_VAR, "state", &[1]), "flag"),
        "only the later declaration is rewritten in the declaring file"
    );
    assert_eq!(
        edits_for(&edit, &main),
        text_edits(
            &expected_ranges(MAIN_IMPORTING_STATE, "state", &[0, 1]),
            "flag"
        )
    );
    for stale in [
        range_of(LIB_MERGED_VAR, "state", 0),
        range_of(LIB_MERGED_VAR, "state", 2),
    ] {
        assert!(
            !lib_edits.iter().any(|edit| edit.range == stale),
            "the first declaration and the export clause keep the old name: {stale:?}"
        );
    }
}
