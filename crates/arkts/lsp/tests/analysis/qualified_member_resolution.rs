//! Namespace-qualified member resolution (`R0-QUALIFIED-MEMBER-RESOLUTION`).
//!
//! A **namespace path** — `route.unit`, `outer.route.unit` — is resolved from
//! its qualifier down: the head names a namespace/enum declaration of the file,
//! every segment before the last is one of that container's own children, and
//! the last segment is the member the token spells. Before this slice the
//! rightmost segment was looked up by **bare name** (`Navigation::anchor_target`
//! → the lexical rule, then the document-symbol fallback), so a namespace member
//! merged with a same-named member of another namespace, with a same-named
//! module-scope binding, and with a same-named enum member; a qualifier also
//! merged with a same-named *function group*, which made one rename rewrite
//! `route.unit` while leaving `namespace route` behind — code that no longer
//! resolves.
//!
//! # Reference evidence (DevEco r551, read-only `ts.LanguageService`)
//!
//! Probe `/tmp/hapx-probe-c/probe.js` (`getRenameInfo` +
//! `findRenameLocations` + `getDefinitionAtPosition` + `findReferences`, with
//! `getScriptKind -> ts.ScriptKind.ETS`), identity
//! `compilerVersion 4.9.5`, `packageVersion
//! 4.9.5-h1.AllScenario.devecostudio.r551`, `typescript.js` sha256
//! `11a4f95e1b224b76d38370dd9a0ba4b7f0ed8e007418ce6830ce4bbf066b35de`:
//!
//! * `plain_two_namespaces_same_member` — `unit` of `namespace route` answers
//!   `{1:32+4, 3:17+4}` (its declaration and `route.unit`), `unit` of
//!   `namespace guide` answers `{2:32+4, 4:17+4}`; neither ever reaches the
//!   other. `route` answers `{1:11+5, 3:11+5}` (declaration and qualifier).
//!   Zero syntactic and semantic diagnostics on either applied text.
//! * `function_group_and_namespace_same_name` — r551 merges a `function route`
//!   group with `namespace route` (TypeScript declaration merging): every caret
//!   on any of the six `route` tokens answers all six, and `unit` answers
//!   `{4:32+4, 7:17+4}`. This layer keeps the two declarations apart — the
//!   narrower answer the `R0-MEMBER-THIS-STATIC-SCOPE`-style residual note in
//!   `tests/analysis/overload_identity.rs::a_same_named_interface_keeps_its_own_identity`
//!   already records — but it must never rewrite the qualifier without the
//!   declaration: on the text this layer's pre-fix rename produced
//!   (`namespace route` left beside `const b = other.unit;`) r551 reports
//!   `2339 Property 'unit' does not exist on type '{ (v: number): string; (v:
//!   string): string; }'`, while both post-fix directions leave it at zero
//!   diagnostics.
//! * `bare_use_inside_namespace_with_module_collision` — the module `const unit`
//!   answers `{1:7+4}` alone; route's member answers `{2:32+4, 2:63+4, 3:17+4}`
//!   (declaration, the bare read inside the body, `route.unit`).
//! * `bare_namespace_member_use_at_module_scope` — the read `const c = unit`
//!   outside the body answers `canRename: false` (`You cannot rename this
//!   element.`) and no locations; r551's own diagnostic is
//!   `2304 Cannot find name 'unit'`.
//! * `parameter_shadowing_namespace_name` — under `function f(route: number)`
//!   the read `route.unit` answers `canRename: false` and no locations.
//! * `enum_member_with_module_collision` — the module `const A` answers
//!   `{1:7+1}`; the enum member answers `{2:10+1, 3:13+1}`.
//! * `regression_controls_value_function_class_type` and
//!   `regression_controls_enum_member` — the collision-free controls below are
//!   already right at the base commit and stay right: `v` `{1:29+1, 5:14+1}`,
//!   `g` `{1:52+1, 6:4+1}`, `Box` `{1:72+3, 7:8+3}`, `run` `{1:78+3, 7:14+3}`,
//!   `T` `{1:101+1, 8:11+1}`, `ns` all five qualifiers, enum `A` `{1:10+1,
//!   2:13+1}` and `E` `{1:6+1, 2:11+1, 3:11+1}`.
//!
//! Every assertion below is an exact `(uri, range)` pair or an exact applied
//! text — never a count. The cross-file half of the namespace model
//! (`import { N } from './lib'` + `N.v`) is now resolved by the import-binding
//! reader (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`), so the in-file fail-closed
//! pins here stay about *in-file* shadowing and unresolvable qualifiers; the
//! cross-file half is pinned by
//! `tests/features/rename_closure.rs::a_namespace_member_is_reachable_through_the_import_model`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::position_after;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;

const URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "qualified-member-resolution".to_string(),
    })
}

// divergence: the signature differs from arkts_lsp_test_support::snapshot::snapshot_for (arity or return type).
/// A snapshot over one open document in a **preloaded** project: the document is
/// the whole file table, so a rename is allowed to answer (the fail-closed rename rule).
fn snapshot_for(source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(URI, 1, source));
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "the open document is the project: {:?}",
        host.input_completeness()
    );
    host.snapshot()
}

/// A hermetic two-file project: the
/// library is written to disk, the page is the open document, and the snapshot
/// is taken over a **preloaded** project so the file table is provably complete.
struct Project {
    _temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let module_root = root.join("entry/src/main/ets");
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: module_root.clone(),
                source_root: module_root,
                language: arkts_lsp::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "qualified-member-resolution".to_string(),
        });
        Project {
            _temp: temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self._temp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("dirs");
        }
        std::fs::write(&path, text).expect("write");
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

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

// ---------------------------------------------------------------- positions

fn location(source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: URI.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

// ------------------------------------------------------------------ queries

/// The edits a rename from `needle#occurrence` answers, as exact
/// `(range, new_text)` pairs in source order, for any document of the fixture.
fn rename_edits_at(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> Vec<(lsp_types::Range, String)> {
    let Some(edit) = rename(
        snapshot,
        uri,
        position_of(source, needle, occurrence),
        new_name,
    )
    .expect("a valid new name") else {
        return Vec::new();
    };
    let mut edits: Vec<(lsp_types::Range, String)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| (edit.range, edit.new_text))
        .collect();
    edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    edits
}

/// The same edits labelled by the needle occurrence they rewrite, so an
/// assertion reads against the source.
fn rename_labels(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> Vec<String> {
    rename_labels_at(snapshot, URI, source, needle, occurrence, new_name)
}

/// [`rename_labels`] for a document other than the single-file fixture's `URI`.
fn rename_labels_at(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> Vec<String> {
    rename_edits_at(snapshot, uri, source, needle, occurrence, new_name)
        .into_iter()
        .map(|(range, _)| {
            (0..)
                .find(|index| range_of(source, needle, *index) == range)
                .unwrap_or_else(|| panic!("edit {range:?} is no {needle:?} occurrence"))
                .to_string()
        })
        .collect()
}

/// The document the rename produces, with every edit applied (descending, so
/// earlier ranges stay valid).
fn applied_text(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> String {
    applied_text_at(snapshot, URI, source, needle, occurrence, new_name)
}

/// [`applied_text`] for a document other than the single-file fixture's `URI`.
fn applied_text_at(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> String {
    let mut text = source.to_string();
    for (range, new_text) in rename_edits_at(snapshot, uri, source, needle, occurrence, new_name)
        .into_iter()
        .rev()
    {
        let start = offset_of_position(source, range.start);
        let end = offset_of_position(source, range.end);
        text.replace_range(start..end, &new_text);
    }
    text
}

fn offset_of_position(source: &str, position: lsp_types::Position) -> usize {
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (index, byte) in source.bytes().enumerate() {
        if line == position.line {
            break;
        }
        if byte == b'\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    let mut utf16 = 0u32;
    for (offset, character) in source[line_start..].char_indices() {
        if utf16 == position.character {
            return line_start + offset;
        }
        utf16 += character.len_utf16() as u32;
    }
    source.len()
}

/// The declaration locations of `needle#occurrence`, exact and in order.
fn definition_locations(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Location> {
    definitions(snapshot, URI, position_of(source, needle, occurrence))
}

fn single_definition(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Location> {
    single_definition_at(snapshot, URI, source, needle, occurrence)
}

/// [`single_definition`] for a document other than the single-file fixture's
/// `URI`.
fn single_definition_at(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Location> {
    definition(snapshot, uri, position_of(source, needle, occurrence))
}

/// The highlight ranges of `needle#occurrence`, exact and ascending.
fn highlight_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> =
        document_highlight(snapshot, URI, position_of(source, needle, occurrence))
            .into_iter()
            .map(|highlight| highlight.range)
            .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// The reference ranges of `needle#occurrence`, exact and ascending.
fn reference_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> =
        references(snapshot, URI, position_of(source, needle, occurrence), true)
            .into_iter()
            .map(|found| found.range)
            .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

// ------------------------------------------------------------ fixture A/B/G

const TWO_NAMESPACES: &str = concat!(
    "namespace route { export const unit = 1; }\n",
    "namespace guide { export const unit = 2; }\n",
    "const a = route.unit;\n",
    "const b = guide.unit;\n",
);

const FUNCTION_AND_NAMESPACE: &str = concat!(
    "function route(v: number): string;\n",
    "function route(v: string): string;\n",
    "function route(v: number | string): string { return String(v); }\n",
    "namespace route { export const unit = 1; }\n",
    "namespace guide { export const unit = 2; }\n",
    "const a = route(1);\n",
    "const b = route.unit;\n",
);

const BARE_USE_IN_BODY: &str = concat!(
    "const unit = 2;\n",
    "namespace route { export const unit = 1; export const other = unit; }\n",
    "const a = route.unit;\n",
);

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). Two namespaces declare a member
/// of the same name; the rightmost segment of `route.unit` used to be looked up
/// by bare name, so one member's rename rewrote the other namespace's member and
/// its access (the document-symbol fallback answered *the first same-named
/// symbol of the file*).
///
/// REFERENCE (r551, probe group `plain_two_namespaces_same_member`, zero
/// syntactic and semantic diagnostics on both applied texts): caret on route's
/// `unit` -> `{1:32+4, 3:17+4}`; caret on guide's `unit` -> `{2:32+4, 4:17+4}`;
/// caret on either `route.unit` member -> route's pair; caret on `route` ->
/// `{1:11+5, 3:11+5}`.
#[test]
fn two_namespaces_with_a_same_named_member_stay_separate() {
    let snapshot = snapshot_for(TWO_NAMESPACES);
    for (occurrence, expected) in [
        (0usize, vec!["0", "2"]),
        (1, vec!["1", "3"]),
        (2, vec!["0", "2"]),
        (3, vec!["1", "3"]),
    ] {
        assert_eq!(
            rename_labels(&snapshot, TWO_NAMESPACES, "unit", occurrence, "renamed"),
            expected,
            "r551: route's `unit` is {{1:32+4, 3:17+4}}, guide's is {{2:32+4, 4:17+4}}"
        );
    }
    assert_eq!(
        applied_text(&snapshot, TWO_NAMESPACES, "unit", 0, "renamed"),
        concat!(
            "namespace route { export const renamed = 1; }\n",
            "namespace guide { export const unit = 2; }\n",
            "const a = route.renamed;\n",
            "const b = guide.unit;\n",
        )
    );
    assert_eq!(
        applied_text(&snapshot, TWO_NAMESPACES, "unit", 1, "renamed"),
        concat!(
            "namespace route { export const unit = 1; }\n",
            "namespace guide { export const renamed = 2; }\n",
            "const a = route.unit;\n",
            "const b = guide.renamed;\n",
        )
    );
    // The namespace declaration and its qualifiers are one symbol already: the
    // rename of `route` rewrites the declaration and `route.unit`'s qualifier
    // (r551 `{1:11+5, 3:11+5}`).
    assert_eq!(
        rename_labels(&snapshot, TWO_NAMESPACES, "route", 0, "other"),
        vec!["0", "1"]
    );
    assert_eq!(
        applied_text(&snapshot, TWO_NAMESPACES, "route", 0, "other"),
        concat!(
            "namespace other { export const unit = 1; }\n",
            "namespace guide { export const unit = 2; }\n",
            "const a = other.unit;\n",
            "const b = guide.unit;\n",
        )
    );
}

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). The shape the gap plan records:
/// a `function route` group beside `namespace route` and a `route.unit` read.
/// This layer keeps the function group and the namespace apart (r551 merges
/// them — see the module note), but the qualifier of `route.unit` must bind the
/// **namespace**, so that renaming either half rewrites its own tokens and the
/// file keeps resolving. Before this slice the group's rename rewrote
/// `route.unit` while `namespace route` stayed, and the namespace's own rename
/// left `route.unit` behind.
///
/// REFERENCE (r551, probe group `function_group_and_namespace_same_name`):
/// every caret on the six `route` tokens answers all six, and on the text the
/// pre-fix group rename produced (`namespace route` beside `const b =
/// other.unit;`) the reference reports `2339 Property 'unit' does not exist on
/// type '{ (v: number): string; (v: string): string; }'`. Both post-fix
/// directions leave it at zero syntactic and semantic diagnostics.
#[test]
fn a_namespace_declaration_and_its_qualifier_rename_together() {
    let snapshot = snapshot_for(FUNCTION_AND_NAMESPACE);
    // The function group: its three declarations and the call. The qualifier of
    // `route.unit` binds the *namespace*, so the group's rename never rewrites
    // it — the narrower-then-r551 answer that keeps the file resolvable.
    for occurrence in [0, 1, 2, 4] {
        assert_eq!(
            rename_labels(
                &snapshot,
                FUNCTION_AND_NAMESPACE,
                "route",
                occurrence,
                "other"
            ),
            vec!["0", "1", "2", "4"],
            "the function group owns its declarations and its call ({occurrence})"
        );
    }
    assert_eq!(
        applied_text(&snapshot, FUNCTION_AND_NAMESPACE, "route", 0, "other"),
        concat!(
            "function other(v: number): string;\n",
            "function other(v: string): string;\n",
            "function other(v: number | string): string { return String(v); }\n",
            "namespace route { export const unit = 1; }\n",
            "namespace guide { export const unit = 2; }\n",
            "const a = other(1);\n",
            "const b = route.unit;\n",
        ),
        "the namespace keeps its name, so `route.unit` still resolves"
    );
    // The namespace declaration and the qualifier that binds it.
    for occurrence in [3, 5] {
        assert_eq!(
            rename_labels(
                &snapshot,
                FUNCTION_AND_NAMESPACE,
                "route",
                occurrence,
                "other"
            ),
            vec!["3", "5"],
            "the namespace declaration and its qualifier are one symbol ({occurrence})"
        );
    }
    assert_eq!(
        applied_text(&snapshot, FUNCTION_AND_NAMESPACE, "route", 3, "other"),
        concat!(
            "function route(v: number): string;\n",
            "function route(v: string): string;\n",
            "function route(v: number | string): string { return String(v); }\n",
            "namespace other { export const unit = 1; }\n",
            "namespace guide { export const unit = 2; }\n",
            "const a = route(1);\n",
            "const b = other.unit;\n",
        ),
        "the declaration and its qualifier move together"
    );
    // The member itself never drags the other namespace's member along.
    for occurrence in [0, 2] {
        assert_eq!(
            rename_labels(
                &snapshot,
                FUNCTION_AND_NAMESPACE,
                "unit",
                occurrence,
                "renamed"
            ),
            vec!["0", "2"],
            "r551: `unit` answers {{4:32+4, 7:17+4}}, never guide's member ({occurrence})"
        );
    }
}

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). A namespace body puts its own
/// members in scope for the occurrences inside it, ahead of the module scope:
/// with a module-level `const unit` declared first, the bare read inside
/// `namespace route` was bound to the module binding, so the member's rename
/// missed it and the module binding's rename rewrote it — a partial edit in one
/// direction and a cross-scope false edit in the other.
///
/// REFERENCE (r551, probe group
/// `bare_use_inside_namespace_with_module_collision`, zero diagnostics): the
/// module `const unit` answers `{1:7+4}` alone; route's member answers
/// `{2:32+4, 2:63+4, 3:17+4}` — declaration, the bare read and `route.unit`.
#[test]
fn a_bare_read_inside_a_namespace_body_is_the_namespaces_own_member() {
    let snapshot = snapshot_for(BARE_USE_IN_BODY);
    assert_eq!(
        rename_labels(&snapshot, BARE_USE_IN_BODY, "unit", 0, "renamed"),
        vec!["0"],
        "the module binding owns its own declaration alone (r551 {{1:7+4}})"
    );
    assert_eq!(
        rename_labels(&snapshot, BARE_USE_IN_BODY, "unit", 1, "renamed"),
        vec!["1", "2", "3"],
        "route's member owns its declaration, the bare read and `route.unit`"
    );
    for occurrence in [2, 3] {
        assert_eq!(
            rename_labels(&snapshot, BARE_USE_IN_BODY, "unit", occurrence, "renamed"),
            vec!["1", "2", "3"],
            "either spelling anchors the same set ({occurrence})"
        );
    }
    assert_eq!(
        applied_text(&snapshot, BARE_USE_IN_BODY, "unit", 1, "renamed"),
        concat!(
            "const unit = 2;\n",
            "namespace route { export const renamed = 1; export const other = renamed; }\n",
            "const a = route.renamed;\n",
        )
    );
    assert_eq!(
        applied_text(&snapshot, BARE_USE_IN_BODY, "unit", 0, "renamed"),
        concat!(
            "const renamed = 2;\n",
            "namespace route { export const unit = 1; export const other = unit; }\n",
            "const a = route.unit;\n",
        )
    );
}

// --------------------------------------------------- fail-closed namespace

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). A bare read of a namespace member
/// **outside** its body names nothing: r551 answers `canRename: false` (`You
/// cannot rename this element.`) and its own diagnostic is
/// `2304 Cannot find name 'unit'`. The document-symbol fallback used to answer
/// the namespace's child by bare name, so the caret resolved, the read joined
/// the member's set, and the rename produced `const c = renamed;` next to
/// `namespace route` — a name the file cannot spell.
#[test]
fn a_bare_namespace_member_read_outside_the_body_stays_unresolved() {
    const OUTSIDE: &str = concat!(
        "namespace route { export const unit = 1; }\n",
        "const c = unit;\n",
    );
    let snapshot = snapshot_for(OUTSIDE);
    assert_eq!(
        rename(&snapshot, URI, position_of(OUTSIDE, "unit", 1), "renamed"),
        Ok(None),
        "r551: canRename false, no locations"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(OUTSIDE, "unit", 1)),
        None
    );
    assert_eq!(single_definition(&snapshot, OUTSIDE, "unit", 1), None);
    // The declaration keeps its own set: the outside read is no occurrence.
    assert_eq!(
        rename_labels(&snapshot, OUTSIDE, "unit", 0, "renamed"),
        vec!["0"]
    );
    assert_eq!(
        definition_locations(&snapshot, OUTSIDE, "unit", 0),
        vec![location(OUTSIDE, "unit", 0)]
    );
}

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). A parameter that shadows the
/// namespace's name is no namespace: r551 answers `canRename: false` for the
/// read `route.unit` inside such a function. The bare-name fallback used to
/// answer the namespace's member anyway.
#[test]
fn a_qualifier_shadowed_by_a_parameter_stays_unresolved() {
    const SHADOWED: &str = concat!(
        "namespace route { export const unit = 1; }\n",
        "function f(route: number) { return route.unit; }\n",
    );
    let snapshot = snapshot_for(SHADOWED);
    assert_eq!(
        rename(&snapshot, URI, position_of(SHADOWED, "unit", 1), "renamed"),
        Ok(None),
        "r551: canRename false, no locations"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(SHADOWED, "unit", 1)),
        None
    );
    assert_eq!(single_definition(&snapshot, SHADOWED, "unit", 1), None);
    // The parameter keeps its own pair: the shadowed read is no namespace use.
    assert_eq!(
        rename_labels(&snapshot, SHADOWED, "route", 1, "other"),
        vec!["1", "2"]
    );
    assert_eq!(
        applied_text(&snapshot, SHADOWED, "route", 0, "other"),
        concat!(
            "namespace other { export const unit = 1; }\n",
            "function f(route: number) { return route.unit; }\n",
        )
    );
}

// ------------------------------------------------ member vs module binding

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). Section 9.23's correction records
/// this as the remaining defect of the row: a namespace member and a same-named
/// **module-scope** binding were one occurrence set, because the rightmost
/// segment of `ns.v` was looked up by bare name.
///
/// REFERENCE (r551, probe group `regression_controls_value_function_class_type`
/// with the module `const v` added): the namespace's `v` answers `{1:29+1,
/// 5:14+1}` and the module's `v` answers `{2:7+1}` alone.
#[test]
fn a_qualified_member_does_not_merge_with_a_same_named_module_binding() {
    const COLLIDED: &str = concat!(
        "namespace ns { export const v = 1; }\n",
        "const v = 2;\n",
        "const x = ns.v;\n",
    );
    let snapshot = snapshot_for(COLLIDED);
    for occurrence in [0, 2] {
        assert_eq!(
            rename_labels(&snapshot, COLLIDED, "v", occurrence, "renamed"),
            vec!["0", "2"],
            "the namespace's member owns its declaration and `ns.v` ({occurrence})"
        );
    }
    assert_eq!(
        rename_labels(&snapshot, COLLIDED, "v", 1, "renamed"),
        vec!["1"],
        "the module binding owns its declaration alone"
    );
    assert_eq!(
        definition_locations(&snapshot, COLLIDED, "v", 2),
        vec![location(COLLIDED, "v", 0)],
        "r551: definition on `ns.v` answers the namespace member"
    );
    assert_eq!(
        applied_text(&snapshot, COLLIDED, "v", 0, "renamed"),
        concat!(
            "namespace ns { export const renamed = 1; }\n",
            "const v = 2;\n",
            "const x = ns.renamed;\n",
        )
    );
    assert_eq!(
        applied_text(&snapshot, COLLIDED, "v", 1, "renamed"),
        concat!(
            "namespace ns { export const v = 1; }\n",
            "const renamed = 2;\n",
            "const x = ns.v;\n",
        )
    );
}

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). The same merge through an
/// **enum**: `E.A` and a module-scope `const A` were one set.
///
/// REFERENCE (r551, probe group `enum_member_with_module_collision`): the module
/// `const A` answers `{1:7+1}`; the enum member answers `{2:10+1, 3:13+1}` in
/// both rename directions.
#[test]
fn an_enum_member_access_does_not_merge_with_a_same_named_module_binding() {
    const COLLIDED: &str = concat!(
        "const A = 2;\n",
        "enum E { A = 1, B = 2 }\n",
        "const x = E.A;\n",
    );
    let snapshot = snapshot_for(COLLIDED);
    assert_eq!(
        rename_labels(&snapshot, COLLIDED, "A", 0, "renamed"),
        vec!["0"],
        "the module binding owns its declaration alone (r551 {{1:7+1}})"
    );
    for occurrence in [1, 2] {
        assert_eq!(
            rename_labels(&snapshot, COLLIDED, "A", occurrence, "renamed"),
            vec!["1", "2"],
            "the enum member owns its declaration and `E.A` ({occurrence})"
        );
    }
    assert_eq!(
        applied_text(&snapshot, COLLIDED, "A", 2, "renamed"),
        concat!(
            "const A = 2;\n",
            "enum E { renamed = 1, B = 2 }\n",
            "const x = E.renamed;\n",
        )
    );
    assert_eq!(
        definition_locations(&snapshot, COLLIDED, "A", 2),
        vec![location(COLLIDED, "A", 1)]
    );
}

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). A **nested** namespace's
/// head is in scope only inside the body that declares it: r551 answers
/// `canRename: false` and no locations for `route.unit` read outside `outer`,
/// with its own diagnostic `2552 Cannot find name 'route'. Did you mean
/// 'outer'?`, while the member's declaration keeps its own token. The bare-name
/// fallback used to answer the member anyway.
///
/// REFERENCE (r551, probe group
/// `nested_namespace_head_used_outside_its_parent`; the inside case the
/// regression controls pin is `nested_namespace_head_used_inside_its_parent`,
/// where both spellings answer `{1:57+4, 1:92+4}`).
#[test]
fn a_nested_namespace_head_read_outside_its_parent_stays_unresolved() {
    const OUTSIDE_PARENT: &str = concat!(
        "namespace outer { export namespace route { export const unit = 1; } }\n",
        "const b = route.unit;\n",
    );
    let snapshot = snapshot_for(OUTSIDE_PARENT);
    assert_eq!(
        rename(
            &snapshot,
            URI,
            position_of(OUTSIDE_PARENT, "unit", 1),
            "renamed"
        ),
        Ok(None),
        "r551: canRename false, no locations"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(OUTSIDE_PARENT, "unit", 1)),
        None
    );
    assert_eq!(
        single_definition(&snapshot, OUTSIDE_PARENT, "unit", 1),
        None
    );
    assert_eq!(
        rename(
            &snapshot,
            URI,
            position_of(OUTSIDE_PARENT, "route", 1),
            "other"
        ),
        Ok(None),
        "the head itself is no name there either"
    );
    // The declaration keeps its own token, exactly as the reference answers.
    assert_eq!(
        rename_labels(&snapshot, OUTSIDE_PARENT, "unit", 0, "renamed"),
        vec!["0"]
    );

    // The same path **inside** its parent resolves: the control half.
    const INSIDE_PARENT: &str = "namespace outer { export namespace route { export const unit = 1; } export const x = route.unit; }\n";
    let snapshot = snapshot_for(INSIDE_PARENT);
    for occurrence in [0, 1] {
        assert_eq!(
            rename_labels(&snapshot, INSIDE_PARENT, "unit", occurrence, "renamed"),
            vec!["0", "1"],
            "r551: `{{1:57+4, 1:92+4}}` ({{occurrence}})"
        );
    }
}

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-RESOLUTION`). An **aliased import** of a
/// namespace is no in-file namespace: `r` is an import binding, so the read
/// `r.unit` never binds a same-named in-file namespace's member. The in-file
/// namespace keeps its own pair. (The fixture's `'./lib'` does not resolve from
/// `pages/page.ets`, so the aliased read answers `null` here; a resolving alias
/// reaches the library's member through
/// [`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`]'s reader, pinned by
/// `tests/features/occurrence_scope.rs`.)
///
/// REFERENCE (r551, probe group
/// `aliased_namespace_import_vs_in_file_namespace`, zero diagnostics): `r.unit`
/// answers the **library's** member `{lib.ets 1:39+4, page.ets 3:13+4}` (the
/// reference follows the alias across files), while the in-file namespace's
/// member answers `{page.ets 2:32+4, 4:17+4}` — never the aliased read.
#[test]
fn an_aliased_namespace_keeps_its_own_binding() {
    const LIB: &str = "export namespace route { export const unit = 1; }\n";
    const PAGE: &str = concat!(
        "import { route as r } from './lib';\n",
        "namespace route { export const unit = 9; }\n",
        "const b = r.unit;\n",
        "const c = route.unit;\n",
    );
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let page = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let snapshot = project.snapshot();

    // The aliased read: no answer, and above all no in-file member.
    assert_eq!(
        rename(&snapshot, &page, position_of(PAGE, "unit", 1), "renamed"),
        Ok(None),
        "r551 reaches the library through the alias; the cross-file half is the pinned residual"
    );
    assert_eq!(
        prepare_rename(&snapshot, &page, position_of(PAGE, "unit", 1)),
        None
    );
    assert_eq!(
        single_definition_at(&snapshot, &page, PAGE, "unit", 1),
        None
    );

    // The in-file namespace's member: its declaration and its own read only.
    for occurrence in [0, 2] {
        assert_eq!(
            rename_labels_at(&snapshot, &page, PAGE, "unit", occurrence, "renamed"),
            vec!["0", "2"],
            "r551: `{{2:32+4, 4:17+4}}`, never the aliased read ({{occurrence}})"
        );
    }
    assert_eq!(
        applied_text_at(&snapshot, &page, PAGE, "unit", 0, "renamed"),
        concat!(
            "import { route as r } from './lib';\n",
            "namespace route { export const renamed = 9; }\n",
            "const b = r.unit;\n",
            "const c = route.renamed;\n",
        )
    );
}

// ------------------------------------------------------ regression controls

/// REGRESSION CONTROL. The collision-free shapes the row's correction measured
/// as *already correct at the base commit*: `ns.v`, `ns.g`, `new ns.Box()`,
/// `ns.Box` in a construction, `new ns.Box().run()`, `ns.T` in type position and
/// the namespace's own qualifiers. Every assertion is the reference's exact pair.
///
/// REFERENCE (r551, probe group `regression_controls_value_function_class_type`,
/// zero diagnostics): `ns` `{1:10+2, 5:11+2, 6:0+2, 7:4+2, 8:7+2}`; `v`
/// `{1:29+1, 5:14+1}`; `g` `{1:52+1, 6:4+1}`; `Box` `{1:72+3, 7:8+3}`; `run`
/// `{1:78+3, 7:14+3}`; `T` `{1:101+1, 8:11+1}`.
#[test]
fn qualified_value_function_class_and_type_controls_are_unchanged() {
    const CONTROLS: &str = concat!(
        "namespace ns { export const v = 1; export function g() {} export class Box { run() {} } export type T = number; }\n",
        "const x = ns.v;\n",
        "ns.g();\n",
        "new ns.Box().run();\n",
        "let t: ns.T;\n",
    );
    let snapshot = snapshot_for(CONTROLS);
    for occurrence in [0, 1] {
        assert_eq!(
            rename_labels(&snapshot, CONTROLS, "v", occurrence, "renamed"),
            vec!["0", "1"],
            "ns.v: the member's declaration and its qualified read"
        );
    }
    for occurrence in [0, 1] {
        assert_eq!(
            rename_labels(&snapshot, CONTROLS, "g", occurrence, "renamed"),
            vec!["0", "1"],
            "ns.g(): the member's declaration and its qualified call"
        );
    }
    for occurrence in [0, 1] {
        assert_eq!(
            rename_labels(&snapshot, CONTROLS, "Box", occurrence, "Crate"),
            vec!["0", "1"],
            "new ns.Box(): the nested class and its qualified construction"
        );
    }
    for occurrence in [0, 1] {
        assert_eq!(
            rename_labels(&snapshot, CONTROLS, "run", occurrence, "renamed"),
            vec!["0", "1"],
            "new ns.Box().run(): the member and the access through the construction"
        );
    }
    for occurrence in [0, 1] {
        assert_eq!(
            rename_labels(&snapshot, CONTROLS, "T", occurrence, "Renamed"),
            vec!["0", "1"],
            "ns.T in type position: the alias and its qualified read"
        );
    }
    assert_eq!(
        rename_labels(&snapshot, CONTROLS, "ns", 0, "other"),
        vec!["0", "1", "2", "3", "4"],
        "the namespace declaration owns every qualifier that binds it"
    );
    assert_eq!(
        definition_locations(&snapshot, CONTROLS, "Box", 1),
        vec![location(CONTROLS, "Box", 0)]
    );
    assert_eq!(
        highlight_ranges(&snapshot, CONTROLS, "run", 1),
        vec![range_of(CONTROLS, "run", 0), range_of(CONTROLS, "run", 1)]
    );
    assert_eq!(
        reference_ranges(&snapshot, CONTROLS, "v", 1),
        vec![range_of(CONTROLS, "v", 0), range_of(CONTROLS, "v", 1)]
    );
}

/// REGRESSION CONTROL. A plain enum's member pair, unchanged by this slice.
///
/// REFERENCE (r551, probe group `regression_controls_enum_member`): `A`
/// `{1:10+1, 2:13+1}`, `E` `{1:6+1, 2:11+1, 3:11+1}`.
#[test]
fn an_enum_member_access_resolves_to_its_own_enum() {
    const ENUM: &str = concat!(
        "enum E { A = 1, B = 2 }\n",
        "const x = E.A;\n",
        "const y = E.B;\n",
    );
    let snapshot = snapshot_for(ENUM);
    for occurrence in [0, 1] {
        assert_eq!(
            rename_labels(&snapshot, ENUM, "A", occurrence, "renamed"),
            vec!["0", "1"],
            "the member's declaration and `E.A` ({occurrence})"
        );
    }
    assert_eq!(
        rename_labels(&snapshot, ENUM, "B", 1, "renamed"),
        vec!["0", "1"]
    );
    for occurrence in [0, 1, 2] {
        assert_eq!(
            rename_labels(&snapshot, ENUM, "E", occurrence, "Renamed"),
            vec!["0", "1", "2"],
            "the enum declaration and both qualifiers ({occurrence})"
        );
    }
}

/// REGRESSION CONTROL. A member of a **nested** namespace: the path's middle
/// segment is a namespace of its own, and both it and the outer namespace are
/// rewritten with their qualifiers.
///
/// REFERENCE (r551, probe group `nested_namespace_member`): `unit` `{1:57+4,
/// 2:23+4}`; `route` `{1:36+5, 2:17+5}`; `outer` `{1:11+5, 2:11+5}`.
#[test]
fn a_nested_namespace_member_resolves_through_every_segment() {
    const NESTED: &str = concat!(
        "namespace outer { export namespace route { export const unit = 1; } }\n",
        "const b = outer.route.unit;\n",
    );
    let snapshot = snapshot_for(NESTED);
    assert_eq!(
        rename_labels(&snapshot, NESTED, "unit", 0, "renamed"),
        vec!["0", "1"]
    );
    assert_eq!(
        rename_labels(&snapshot, NESTED, "unit", 1, "renamed"),
        vec!["0", "1"]
    );
    assert_eq!(
        rename_labels(&snapshot, NESTED, "route", 0, "other"),
        vec!["0", "1"]
    );
    assert_eq!(
        rename_labels(&snapshot, NESTED, "outer", 0, "wrapper"),
        vec!["0", "1"]
    );
    assert_eq!(
        applied_text(&snapshot, NESTED, "unit", 0, "renamed"),
        concat!(
            "namespace outer { export namespace route { export const renamed = 1; } }\n",
            "const b = outer.route.renamed;\n",
        )
    );
}

/// The **right boundary** of a qualified namespace path's last segment:
/// the caret directly after `unit` names the same member the caret at its start
/// does — for a two-segment path and for a nested one. The anchor used to hand
/// the raw caret offset to the path reader, so the right boundary answered
/// nothing while the start caret answered the member's own declaration pair.
#[test]
fn a_qualified_namespace_path_right_boundary_caret_resolves_the_member() {
    let cases = [
        (
            "two segments before punctuation",
            "namespace route { export const unit = 1; }\nconst a = route.unit;\n",
        ),
        (
            "two segments before a line break",
            "namespace route { export const unit = 1; }\nconst a = route.unit\n",
        ),
        (
            "nested segments before punctuation",
            "namespace outer { export namespace route { export const unit = 1; } }\n\
             const b = outer.route.unit;\n",
        ),
    ];
    for (label, source) in cases {
        let snapshot = snapshot_for(source);
        let start = position_of(source, "unit", 1);
        let right = position_after(source, "unit", 1);
        assert_eq!(
            range_of(source, "unit", 1).end,
            right,
            "{label}: the right-boundary caret is the token's end"
        );
        assert_eq!(
            rename_labels(&snapshot, source, "unit", 1, "renamed"),
            vec!["0", "1"],
            "{label}: the start caret names the member pair"
        );
        let start_edit = rename(&snapshot, URI, start, "renamed").expect("a valid new name");
        let right_edit = rename(&snapshot, URI, right, "renamed").expect("a valid new name");
        assert!(
            right_edit.is_some(),
            "{label}: the right boundary must resolve, not answer null"
        );
        assert_eq!(
            right_edit, start_edit,
            "{label}: and answers the start caret's exact edit"
        );
        assert!(
            prepare_rename(&snapshot, URI, right).is_some(),
            "{label}: prepareRename advertises the right boundary"
        );
    }
}
