//! `R0-MEMBER-EXPORTED-BODY-NEEDS-TABLE` — the export-surface closure of a type
//! body, pinned shape by shape.
//!
//! The rule: renaming a type body's **member** needs the complete project file
//! table exactly when some export path of the declaring module publishes the
//! **type** body that owns it, because that is exactly when another file can
//! form a binding **to the body** — `import { Box }`, `import { Widget }`,
//! `import Box`, `import { NS }`, `import * as ns` — and therefore contribute a
//! stale spelling of the member through a receiver this layer resolves
//! (`new Box().run()`). A member of a body no export path publishes stays as
//! local as it looks — **except** in the registered value-export hole below.
//!
//! The export edge covers the type body's **publication** paths and, since
//! `R0-MEMBER-VALUE-EXPORT-REACHABILITY` was arbitrated, the **value** routes
//! too. A module that exports a **value** of that type (`export const box =
//! new Box()`, `export function make(): Box`) gives a closed importer a route
//! that never names the body — `import { box } from '../lib'; box.run()` — so
//! no export row sources the body, and the cross-file receiver would need value
//! flow to prove it.
//!
//!  then split that arbitration by **which question the route answers**,
//! because only one half is fail-closed for every shape:
//!
//! * a **value binding** (`export const box = new Box()`, `export let box:
//!   Box | null`, `export default new Box()`) keeps the every-state refusal: the
//!   receiver proof cannot follow an imported name to a value declarator's type,
//!   so no preload can put that spelling into an edit set the enumeration cannot
//!   find;
//! * a **call result** (`export function make(): Box`, an inferred `return`, a
//!   declarator whose function-like initializer proves the body) is the
//!   **table's** question: `make().run()` resolves its callee to the export
//!   row's own declaration, whose result the shared cross-file reader reads, so
//!   the incomplete table refuses with the table's message and the preloaded
//!   table answers exactly. The pins in this file assert both halves — the exact
//!   refusal in both states for the first, the exact two-location answer for the
//!   second.
//!
//! The enumeration reads the value-flow positions `navigation.rs` documents
//! (annotation/initializer regions, returned values, function-like bodies,
//! method-like headers, member-level field initializers, `export =`); since
//!  a **composite** value that merely *contains* the body in a nested
//! position (an object literal's property values, an arrow or method returning
//! one) is read too, closing
//! `R0-MEMBER-VALUE-EXPORT-COMPOSITE-VALUE-GAP`.
//!
//! `rename_closure_safety.rs` pins related shapes on its own fixtures; this
//! file pins the **shapes that had no pin at all**, one per export path:
//!
//! * `export namespace NS { export class Box { run() {} } }`, bound through the
//!   namespace (`import { NS }` + `new NS.Box().run()`);
//! * `export namespace NS { class Box { run() {} } }`: the body is **not**
//!   exported by its namespace, yet the module's export table publishes `NS`,
//!   and `NS.Box` is what the importer binds — the shape that disproves the
//!   naive "read the body's own export row" rule;
//! * `export const C = class { run() {} }`, where the body has no name of its
//!   own and the declarator holding it is what the export row sources;
//! * `export default class Box`, `class Box {} export { Box }`,
//!   `class Box {} export { Box as Widget }`, each with a closed page importing
//!   under the name that spelling publishes;
//! * a declaring file **outside every source root** that a page inside one
//!   imports: it keeps its export path (an export row is an export row whatever
//!   root the file sits in), so the unproven table still refuses; a "no module
//!   identity, therefore local" reading would have answered the partial edit;
//! * a **barrel** (`export * from './lib'`) that re-exports the declaring module
//!   and is what the closed page imports.
//!
//! The negative controls are the other half of the contract: a body no export
//! path publishes must keep renaming in-file on an **incomplete** table, or the
//! edge would have been bought by refusing every member.
//!
//! The receiver proof is the boundary this file must not blur. This layer
//! **does** prove the one-step receivers **inside the declaring file** —
//! `const box = new Box()`, `make(): Box` on a direct call, an annotated local
//! `b: Box`, and the one-step chain `const b = g()` — so their uses join the
//! member's set and those rows answer `edits=[0,1]`, the member's declaration
//! and its use. What it cannot decide is a receiver in **another** file whose
//! type only value flow establishes (`import { box } from '../lib'; box.run()`),
//! and when the declaring module exports a value of the body's type those
//! in-file receiver rows are value-export shapes too, so they are pinned at
//! [`a_value_export_with_an_in_file_use_is_measured_in_every_table_state`] —
//! which is why the surviving controls only carry receivers the value route does
//! not publish. The narrower residual — `R0-MEMBER-RECEIVER-TYPE-INFERENCE`, the
//! in-file *shielded* chain, where a same-named lexical binding claims the
//! genuine use's token — is subsumed by that route for the exported-factory
//! spelling (see `rename_closure_safety.rs`).
//!
//! One more pre-existing gap is pinned rather than fixed: an **anonymous**
//! `export default class { run() {} }` publishes its body (default importers
//! bind it), but the member's declaration caret answers `Ok(None)` in both table
//! states, so no partial edit is produced — the separate caret-resolution gap
//! pinned below.
//!
//! Coverage per the repository test contract: success (the preloaded
//! cross-file set for every shape), boundary (each export path and each
//! negative control, both table states), failure (the unproven table's exact
//! refusal, `prepareRename` agreeing), and cleanup (the states share one host,
//! so the preload is the only difference between them). The two narrow clauses
//! get a dedicated single-shape pin each — the class-expression declarator and
//! the alias export clause — so a regression in either fails a test named for
//! the shape, not only one row of the table.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::rename::{
    IncompleteProject, RenameError, prepare_rename, rename, rename_requires_complete_project,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::edits_for;
use arkts_lsp_test_support::answers::text_edits;
use arkts_lsp_test_support::answers::touched_uris;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::coords::position_of;

// ------------------------------------------------------------------ fixtures

const LIB_REL: &str = "entry/src/main/ets/lib.ets";
const PAGE_REL: &str = "entry/src/main/ets/pages/page.ets";
/// A re-export module the barrel shape's closed page imports instead of the
/// declaring file.
const BARREL_REL: &str = "entry/src/main/ets/barrel.ets";
/// The declaring file one shape keeps **outside** the `entry` source root.
const OUTSIDE_REL: &str = "outside/lib.ets";
const OUTSIDE_PAGE_REL: &str = "entry/src/main/ets/pages/page.ets";

/// A hermetic temporary project: one `entry` module whose source root is
/// `entry/src/main/ets`, real files on disk, an [`AnalysisHost`] over it.
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "exported-body-table-edge".to_string(),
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

    /// Write `rel` to disk and open it as a document.
    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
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

    /// The production preload, with a non-vacuous precondition.
    fn preload(&mut self) {
        self.host.preload_project();
        let completeness = self.host.input_completeness();
        assert!(
            completeness.targets > 0 && completeness.loaded == completeness.targets,
            "the preload must enumerate and load real targets: {completeness:?}"
        );
        assert!(
            self.host.project_inputs_complete(),
            "the fixture preload must publish a complete table: {completeness:?}"
        );
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

// ------------------------------------------------------------------- helpers

/// The rename answer, unwrapped: the edit for a successful rename.
fn renamed_edit(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> lsp_types::WorkspaceEdit {
    rename(snapshot, uri, position, new_name)
        .expect("the rename is not refused")
        .expect("the rename resolves")
}

/// The implementation's own message for `snapshot`: the counts come from the
/// snapshot's captured completeness signal, so text and report cannot drift.
fn expected_refusal(snapshot: &AnalysisSnapshot, name: &str) -> String {
    let completeness = snapshot.input_completeness();
    let mut cause = String::new();
    if completeness.truncated {
        cause.push_str(", the load was truncated");
    }
    if completeness.failures > 0 {
        cause.push_str(&format!(
            ", {} path(s) could not be read",
            completeness.failures
        ));
    }
    format!(
        "cannot rename '{name}': the project file table is incomplete ({} of {} check targets loaded{cause}), so an importer in a file outside it cannot be proven to be included in the edit; rename is limited to symbols that cannot cross files until the project is preloaded",
        completeness.loaded, completeness.targets
    )
}

/// The refusal an incomplete table must give a shape whose edits may reach
/// another document: the exposed predicate, `prepareRename` and the request path
/// all agree, and the message is the policy's own.
fn assert_refused_without_table(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    old_name: &str,
) {
    assert!(
        rename_requires_complete_project(snapshot, uri, position),
        "the shape may cross files, so its predicate must need the table ({old_name})"
    );
    assert_eq!(
        prepare_rename(snapshot, uri, position),
        None,
        "prepareRename must not advertise a refused rename ({old_name})"
    );
    assert_eq!(
        rename(snapshot, uri, position, "renamed"),
        Err(RenameError::IncompleteProject(IncompleteProject(
            expected_refusal(snapshot, old_name)
        ))),
        "the request path must refuse with the table's message ({old_name})"
    );
}

/// One pinned shape's data, as the complete-table assertion needs it.
struct Pair<'a> {
    shape: &'a str,
    lib_uri: &'a str,
    lib_text: &'a str,
    page_uri: &'a str,
    page_text: &'a str,
    member: lsp_types::Position,
    needle: &'a str,
}

/// The two exact edits a member rename answers on a **complete** table when the
/// closed page binds the owning body: the declaration inside the declaring file
/// and the page's one use, both of the member's name.
fn assert_complete_pair(snapshot: &AnalysisSnapshot, pair: &Pair<'_>) {
    let Pair {
        shape,
        lib_uri,
        lib_text,
        page_uri,
        page_text,
        member,
        needle,
    } = *pair;
    assert!(
        rename_requires_complete_project(snapshot, lib_uri, member),
        "{shape}: the shape needs the table whatever its state"
    );
    let edit = renamed_edit(snapshot, lib_uri, member, "renamed");
    let mut expected_uris = vec![lib_uri.to_string(), page_uri.to_string()];
    expected_uris.sort();
    assert_eq!(
        touched_uris(&edit),
        expected_uris,
        "{shape}: the complete table covers the closed page"
    );
    assert_eq!(
        edits_for(&edit, lib_uri),
        text_edits(lib_text, needle, &[0], "renamed"),
        "{shape}: the owning body's member declaration token"
    );
    let page_edits = edits_for(&edit, page_uri);
    assert_eq!(
        page_edits,
        text_edits(page_text, needle, &[0], "renamed"),
        "{shape}: the closed page's `{needle}` use"
    );
    // The applied text, not just the spans: the page the closed file would end
    // up with spells the new name, so the reference reports no TS2339 on it.
    assert_eq!(
        apply_edits(page_text, &page_edits),
        replaced_once(page_text, needle, "renamed"),
        "{shape}: the closed page's applied text names the renamed member"
    );
    assert_eq!(
        apply_edits(lib_text, &edits_for(&edit, lib_uri)),
        replaced_once(lib_text, needle, "renamed"),
        "{shape}: the declaring file's applied text renames the member declaration"
    );
}

/// `source` with its first `needle` token replaced by `new_name`.
fn replaced_once(source: &str, needle: &str, new_name: &str) -> String {
    let at = offset_of(source, needle, 0);
    format!(
        "{}{}{}",
        &source[..at],
        new_name,
        &source[at + needle.len()..]
    )
}

// divergence: same signature as arkts_lsp_test_support::answers::apply_edits, but the body means something the shared one must not.
/// `source` with the `edits` for its document applied, in descending range
/// order: the text the client would end up with.
fn apply_edits(source: &str, edits: &[lsp_types::TextEdit]) -> String {
    let byte_of = |position: lsp_types::Position| {
        let mut start = 0usize;
        for _ in 0..position.line {
            start = source[start..].find('\n').expect("line") + start + 1;
        }
        start + position.character as usize
    };
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    let mut applied = source.to_string();
    for edit in sorted.iter().rev() {
        applied.replace_range(
            byte_of(edit.range.start)..byte_of(edit.range.end),
            &edit.new_text,
        );
    }
    applied
}

// ------------------------------------------------------- the export paths

/// One shape: the declaring file, the closed page, and the member's caret.
struct Shape {
    name: &'static str,
    lib: &'static str,
    page: &'static str,
}

#[test]
fn every_export_path_that_publishes_the_owning_body_needs_the_table() {
    let shapes = [
        Shape {
            name: "`export class Box { run() {} }`",
            lib: "export class Box {\n  run() {}\n}\n",
            page: "import { Box } from '../lib';\nexport const u = new Box().run();\n",
        },
        Shape {
            name: "`export namespace NS { export class Box { run() {} } }`",
            lib: "export namespace NS {\n  export class Box {\n    run() {}\n  }\n}\n",
            page: "import { NS } from '../lib';\nexport const u = new NS.Box().run();\n",
        },
        Shape {
            name: "`export namespace NS { class Box { run() {} } }` (body not exported, NS is)",
            lib: "export namespace NS {\n  class Box {\n    run() {}\n  }\n}\n",
            page: "import { NS } from '../lib';\nexport const u = new NS.Box().run();\n",
        },
        Shape {
            name: "`export const C = class { run() {} }`",
            lib: "export const C = class {\n  run() {}\n};\n",
            page: "import { C } from '../lib';\nexport const u = new C().run();\n",
        },
        Shape {
            name: "`export default class Box { run() {} }`",
            lib: "export default class Box {\n  run() {}\n}\n",
            page: "import Box from '../lib';\nexport const u = new Box().run();\n",
        },
        Shape {
            name: "`class Box { run() {} } export { Box }`",
            lib: "class Box {\n  run() {}\n}\nexport { Box };\n",
            page: "import { Box } from '../lib';\nexport const u = new Box().run();\n",
        },
        Shape {
            name: "`class Box { run() {} } export { Box as Widget }`",
            lib: "class Box {\n  run() {}\n}\nexport { Box as Widget };\n",
            page: "import { Widget } from '../lib';\nexport const u = new Widget().run();\n",
        },
    ];
    for shape in shapes {
        let mut project = Project::new();
        let lib_uri = project.open(LIB_REL, shape.lib);
        let page = project.write(PAGE_REL, shape.page);
        let page_uri = path_to_uri(&page);
        let member = position_of(shape.lib, "run", 0);

        let before = project.snapshot();
        assert!(
            !before.project_inputs_complete(),
            "{}: the first state is the unproven table",
            shape.name
        );
        assert_refused_without_table(&before, &lib_uri, member, "run");

        project.preload();
        let after = project.snapshot();
        assert!(after.project_inputs_complete(), "{}", shape.name);
        assert!(
            !after.is_open(&page_uri),
            "{}: the page stays closed",
            shape.name
        );
        assert_complete_pair(
            &after,
            &Pair {
                shape: shape.name,
                lib_uri: &lib_uri,
                lib_text: shape.lib,
                page_uri: &page_uri,
                page_text: shape.page,
                member,
                needle: "run",
            },
        );
    }
}

/// The declaring file sits **outside every source root**, so it has no module
/// identity of the kind a source root gives — and it still has an export row,
/// which is what the edge reads. A "no module identity, therefore local"
/// reading would have answered the declaring file's token alone here while the
/// page inside the root kept the old name.
#[test]
fn a_declaring_file_outside_every_source_root_still_needs_the_table() {
    const LIB_TEXT: &str = "export class Box {\n  run() {}\n}\n";
    const PAGE_TEXT: &str =
        "import { Box } from '../../../../../outside/lib';\nexport const u = new Box().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(OUTSIDE_REL, LIB_TEXT);
    let page = project.write(OUTSIDE_PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(LIB_TEXT, "run", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete());
    assert_refused_without_table(&before, &lib_uri, member, "run");

    // The preload enumerates the source root; the declaring file is open and
    // out of it, so the table is what decides — and the page's `new Box().run()`
    // is enumerated through the import the page spells.
    project.preload();
    let after = project.snapshot();
    assert!(after.project_inputs_complete());
    assert!(!after.is_open(&page_uri), "the page stays closed");
    assert_complete_pair(
        &after,
        &Pair {
            shape: "a declaring file outside every source root",
            lib_uri: &lib_uri,
            lib_text: LIB_TEXT,
            page_uri: &page_uri,
            page_text: PAGE_TEXT,
            member,
            needle: "run",
        },
    );
}

/// The closed page imports a **barrel** (`export * from './lib'`), not the
/// declaring module, so the body's publication path runs through the re-export.
/// The export row the edge reads lives in the declaring file either way, so the
/// shape is the table's and the complete table covers the page that never names
/// `lib`.
#[test]
fn a_barrel_reexport_path_needs_the_table() {
    const LIB_TEXT: &str = "export class Box {\n  run() {}\n}\n";
    const BARREL_TEXT: &str = "export * from './lib';\n";
    const PAGE_TEXT: &str = "import { Box } from '../barrel';\nexport const u = new Box().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, LIB_TEXT);
    project.write(BARREL_REL, BARREL_TEXT);
    let page = project.write(PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(LIB_TEXT, "run", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete(), "the unproven table");
    assert_refused_without_table(&before, &lib_uri, member, "run");

    project.preload();
    let after = project.snapshot();
    assert!(after.project_inputs_complete());
    assert!(!after.is_open(&page_uri), "the page stays closed");
    assert_complete_pair(
        &after,
        &Pair {
            shape: "a barrel `export * from './lib'`",
            lib_uri: &lib_uri,
            lib_text: LIB_TEXT,
            page_uri: &page_uri,
            page_text: PAGE_TEXT,
            member,
            needle: "run",
        },
    );
}

// ------------------------------------ one dedicated pin per narrow clause

/// `export const C = class { run() {} }` on its own.
///
/// The export-path table above already exercises this shape, but only as a row.
/// This dedicated test names the shape so a regression in the
/// **class-expression declarator** clause of
/// `type_body_reachable_from_another_file` (the clause that reads the export row
/// *sourcing the declarator* rather than the body's own name) fails a test
/// named for the shape instead of only one row of a loop. Like every export path
/// here the pin covers both table states: the unproven table refuses through all
/// three entry points, the preload answers the declaring token plus the closed
/// page's one use.
#[test]
fn a_class_expression_the_export_row_sources_needs_the_table() {
    const LIB_TEXT: &str = "export const C = class {\n  run() {}\n};\n";
    const PAGE_TEXT: &str = "import { C } from '../lib';\nexport const u = new C().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, LIB_TEXT);
    let page = project.write(PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(LIB_TEXT, "run", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete(), "the unproven table");
    assert_refused_without_table(&before, &lib_uri, member, "run");

    project.preload();
    let after = project.snapshot();
    assert!(after.project_inputs_complete());
    assert!(!after.is_open(&page_uri), "the page stays closed");
    assert_complete_pair(
        &after,
        &Pair {
            shape: "`export const C = class { run() {} }`",
            lib_uri: &lib_uri,
            lib_text: LIB_TEXT,
            page_uri: &page_uri,
            page_text: PAGE_TEXT,
            member,
            needle: "run",
        },
    );
}

/// `class Box { run() {} } export { Box as Widget }` on its own.
///
/// Same granularity argument as the class-expression pin above, for the
/// **alias export clause**: `export { Box as Widget }` publishes the body under
/// a name that is not the body's own, so an importer binds `Widget` while the
/// member's caret sits on a token of `Box`. The clause is carried by the
/// identity edge (`declaration_reachable_from_another_file`'s "row sources that
/// declaration"), which every other spelling shares; the dedicated pin makes a
/// regression in *that* edge fail on a test named for the alias spelling instead
/// of only inside the export-path table row.
#[test]
fn an_alias_export_clause_that_sources_the_body_needs_the_table() {
    const LIB_TEXT: &str = "class Box {\n  run() {}\n}\nexport { Box as Widget };\n";
    const PAGE_TEXT: &str =
        "import { Widget } from '../lib';\nexport const u = new Widget().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, LIB_TEXT);
    let page = project.write(PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(LIB_TEXT, "run", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete(), "the unproven table");
    assert_refused_without_table(&before, &lib_uri, member, "run");

    project.preload();
    let after = project.snapshot();
    assert!(after.project_inputs_complete());
    assert!(!after.is_open(&page_uri), "the page stays closed");
    assert_complete_pair(
        &after,
        &Pair {
            shape: "`class Box { run() {} } export { Box as Widget }`",
            lib_uri: &lib_uri,
            lib_text: LIB_TEXT,
            page_uri: &page_uri,
            page_text: PAGE_TEXT,
            member,
            needle: "run",
        },
    );
}

// ------------------------------------------------ the negative controls (local)

/// A body **no export path publishes and no exported value carries** cannot be
/// bound or reached by another file, so its member's rename is provably in-file
/// and keeps working on an unproven table. The table must not have been bought by
/// refusing every member.
///
/// The receiver rows whose *declaring module exports a value of the body's
/// type* — `export const box = new Box()` with an in-file `box.run()`,
/// `export function make(): Box` with an in-file `make().run()`, the one-step
/// chain over an exported `g(): Box`, and the shielded `b.run() + run` shape —
/// are value-export shapes rather than locals: a closed importer can spell the
/// member through those very values without naming the body. split them by
/// whether the occurrence scan enumerates that far spelling: a **value binding**
/// cannot be followed by the receiver proof in any table state and keeps the
/// shape-level refusal, while a **call result** is read back through the
/// importer's binding and is the table's question. Those rows are pinned in
/// [`a_value_export_with_an_in_file_use_is_measured_in_every_table_state`],
/// which replaces the weaker "answers exactly these in-file tokens" assertion.
/// What the table below still measures is the receiver proof itself on shapes
/// the value route does not publish — including the annotated local inside an
/// exported function, whose return type is *not* the body.
#[test]
fn a_body_no_export_path_publishes_stays_local() {
    struct Control {
        name: &'static str,
        source: &'static str,
        /// Which `run` occurrence the caret sits on (the member's declaration).
        anchor: usize,
        /// The member's own tokens, as occurrences of `run`.
        edits: &'static [usize],
        note: &'static str,
    }
    let controls = [
        Control {
            name: "an unexported body with an in-file `this.run()` use",
            source: "class Box {\n  run() {}\n  go() { return this.run(); }\n}\n",
            anchor: 0,
            edits: &[0, 1],
            note: "no export row names `Box`, so no importer can exist",
        },
        Control {
            name: "an unexported body with an in-file `new Box().run()` use",
            source: "class Box {\n  run() {}\n}\nexport const u = new Box().run();\n",
            anchor: 0,
            edits: &[0, 1],
            note: "the exported row sources `u`, not `Box`, so the body stays local",
        },
        Control {
            name: "`const C = class { run() {} }` with an in-file use",
            source: "const C = class {\n  run() {}\n};\nexport const u = new C().run();\n",
            anchor: 0,
            edits: &[0, 1],
            note: "the export row sources `u`, not the declarator holding the body",
        },
        Control {
            name: "a member of a body nested in an unexported namespace",
            source: "namespace NS {\n  class Box {\n    run() {}\n  }\n}\nexport const u = 1;\n",
            anchor: 0,
            edits: &[0],
            note: "`NS` itself is not exported, so the chain publishes nothing",
        },
        Control {
            name: "an annotated local inside an exported function proves `b.run()` in-file",
            source: "class Box {\n  run() {}\n}\nexport function f() {\n  const b: Box = new Box();\n  return b.run();\n}\n",
            anchor: 0,
            edits: &[0, 1],
            note: "the annotation proves the receiver, so the use joins the in-file set",
        },
    ];
    for control in controls {
        let mut project = Project::new();
        let uri = project.open(LIB_REL, control.source);
        let member = position_of(control.source, "run", control.anchor);
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            assert_eq!(
                snapshot.project_inputs_complete(),
                state == "preloaded",
                "{} [{state}]: the fixture's table state",
                control.name
            );
            assert!(
                !rename_requires_complete_project(&snapshot, &uri, member),
                "{} [{state}]: {}",
                control.name,
                control.note
            );
            assert!(
                prepare_rename(&snapshot, &uri, member).is_some(),
                "{} [{state}]: an in-file member rename is still offered",
                control.name
            );
            let edit = renamed_edit(&snapshot, &uri, member, "renamed");
            assert_eq!(
                touched_uris(&edit),
                vec![uri.clone()],
                "{} [{state}]: the set stays in the declaring file",
                control.name
            );
            assert_eq!(
                edits_for(&edit, &uri),
                text_edits(control.source, "run", control.edits, "renamed"),
                "{} [{state}]: {}",
                control.name,
                control.note
            );
        }
    }
}

/// The other side of the locality boundary: symbols that are not members of a
/// type body at all — a body-local binding, a parameter, a label — are outside
/// this edge's reach entirely, so the table gate must not fire on them in either
/// table state. The negative controls above are member renames of local bodies;
/// these are the plain locals a member-scoped predicate could over-reach.
#[test]
fn a_non_member_local_never_needs_the_table() {
    struct Local {
        name: &'static str,
        source: &'static str,
        needle: &'static str,
        /// The binding's own tokens, as occurrences of `needle`.
        edits: &'static [usize],
    }
    let locals = [
        Local {
            name: "a body-local binding",
            source: "class Box {\n  run() {\n    const tmp = 1;\n    return tmp;\n  }\n}\nexport const keep = 1;\n",
            needle: "tmp",
            edits: &[0, 1],
        },
        Local {
            name: "a parameter of an exported function",
            source: "export function f(param: number) {\n  return param + 1;\n}\n",
            needle: "param",
            edits: &[0, 1],
        },
        Local {
            name: "a label",
            source: "export function f() {\n  loop: for (let i = 0; i < 3; i++) {\n    break loop;\n  }\n}\n",
            needle: "loop",
            edits: &[0, 1],
        },
    ];
    for local in locals {
        let mut project = Project::new();
        let uri = project.open(LIB_REL, local.source);
        let anchor = position_of(local.source, local.needle, 0);
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            assert_eq!(
                snapshot.project_inputs_complete(),
                state == "preloaded",
                "{} [{state}]: the fixture's table state",
                local.name
            );
            assert!(
                !rename_requires_complete_project(&snapshot, &uri, anchor),
                "{} [{state}]: a non-member local cannot cross files",
                local.name
            );
            assert!(
                prepare_rename(&snapshot, &uri, anchor).is_some(),
                "{} [{state}]: an in-file rename is still offered",
                local.name
            );
            let edit = renamed_edit(&snapshot, &uri, anchor, "renamed");
            assert_eq!(
                touched_uris(&edit),
                vec![uri.clone()],
                "{} [{state}]: the set stays in the declaring file",
                local.name
            );
            assert_eq!(
                edits_for(&edit, &uri),
                text_edits(local.source, local.needle, local.edits, "renamed"),
                "{} [{state}]: exactly the binding's own tokens",
                local.name
            );
        }
    }
}

/// A pre-existing **caret** gap, pinned rather than fixed: an anonymous
/// `export default class { … }` publishes a body (default importers bind it),
/// but the member's declaration caret resolves to nothing — `rename` answers
/// `Ok(None)` and `prepareRename` answers `null` in **both** table states. No
/// partial edit is produced, which is why this is not this edge's defect; the
/// caret残 gap is registered separately (`ANONYMOUS-DEFAULT-CLASS-MEMBER-CARET`).
#[test]
fn the_anonymous_default_class_body_answers_no_caret() {
    const SOURCE: &str = "export default class {\n  run() {}\n}\n";
    let mut project = Project::new();
    let uri = project.open(LIB_REL, SOURCE);
    let member = position_of(SOURCE, "run", 0);
    for state in ["incomplete", "preloaded"] {
        if state == "preloaded" {
            project.preload();
        }
        let snapshot = project.snapshot();
        assert!(
            !rename_requires_complete_project(&snapshot, &uri, member),
            "[{state}]: no anchor means no edit to gate"
        );
        assert_eq!(
            prepare_rename(&snapshot, &uri, member),
            None,
            "[{state}]: PINNED GAP `ANONYMOUS-DEFAULT-CLASS-MEMBER-CARET`: the caret resolves to \
             nothing although the body is published"
        );
        assert_eq!(
            rename(&snapshot, &uri, member, "renamed"),
            Ok(None),
            "[{state}]: PINNED GAP `ANONYMOUS-DEFAULT-CLASS-MEMBER-CARET`: and the rename \
             resolves it to nothing, so no partial edit is produced"
        );
    }
}

/// The default-export spelling with a **name** is the contrast that keeps the
/// anonymous row a caret gap rather than a hole in the export edge: the named
/// form answers the caret and therefore needs the table.
#[test]
fn the_named_default_class_is_the_contrast_to_the_anonymous_gap() {
    const SOURCE: &str = "export default class Box {\n  run() {}\n}\n";
    let mut project = Project::new();
    let uri = project.open(LIB_REL, SOURCE);
    let member = position_of(SOURCE, "run", 0);
    let before = project.snapshot();
    assert_refused_without_table(&before, &uri, member, "run");
    project.preload();
    let snapshot = project.snapshot();
    assert!(
        rename_requires_complete_project(&snapshot, &uri, member),
        "the named form's body is published by the default export row"
    );
    let edit = renamed_edit(&snapshot, &uri, member, "renamed");
    assert_eq!(
        edits_for(&edit, &uri),
        text_edits(SOURCE, "run", &[0], "renamed"),
        "the member's own declaration token"
    );
}

// ------------------------------------------- the heritage receiver proof

/// The heritage clause is a readable type source, so a subclass's `this.run()`
/// is proved to read the base member's own body instead of being refused as an
/// unplaceable receiver. The incomplete table still refuses through the table
/// gate — the exported base body needs the whole file table — and the complete
/// table advertises the member's own caret and answers exactly the member
/// declaration plus the inherited use, never either module-scope `const run`
/// token.
#[test]
fn a_heritage_subclass_receiver_is_proved_and_needs_the_table() {
    const SOURCE: &str = "const run = 1;\nexport class Box {\n  run() {}\n}\nexport class Sub extends Box {\n  go() { return this.run(); }\n}\nexport const u = run;\n";
    let mut project = Project::new();
    let uri = project.open(LIB_REL, SOURCE);
    let member = position_of(SOURCE, "run", 1);

    let before = project.snapshot();
    assert_refused_without_table(&before, &uri, member, "run");

    project.preload();
    let after = project.snapshot();
    assert!(
        after.project_inputs_complete(),
        "the preload publishes the table"
    );
    assert!(
        rename_requires_complete_project(&after, &uri, member),
        "the exported base body's member needs the table whatever its state"
    );
    let member_start = offset_of(SOURCE, "run", 1);
    assert_eq!(
        prepare_rename(&after, &uri, member),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: lsp_types::Range {
                start: position_at(SOURCE, member_start),
                end: position_at(SOURCE, member_start + "run".len()),
            },
            placeholder: "run".to_string(),
        }),
        "the advertised caret is the member's own declaration token"
    );
    let edit = renamed_edit(&after, &uri, member, "renamed");
    assert_eq!(
        touched_uris(&edit),
        vec![uri.clone()],
        "the set stays in the declaring file"
    );
    assert_eq!(
        edits_for(&edit, &uri),
        text_edits(SOURCE, "run", &[1, 2], "renamed"),
        "the member declaration and the subclass's inherited use, never a `const run` token"
    );
    assert_eq!(
        apply_edits(SOURCE, &edits_for(&edit, &uri)),
        SOURCE
            .replacen("run() {}", "renamed() {}", 1)
            .replacen("this.run()", "this.renamed()", 1),
        "the applied text renames both member spellings and leaves `const run` alone"
    );
}

// --------------------------- the value-export route (arbitrated: fail closed)

/// The in-file receiver rows of the value-export route, pinned at their
/// stronger contract — **split by which question the route answers**.
///
/// Each fixture is a value-export shape — the declaring module exports a value
/// whose type the layer proves is the member's owning body — and each also
/// carries an in-file receiver the layer *can* prove, so a local-only reading
/// answers exactly those in-file tokens. That answer was the partial edit this
/// contract forbade while the route was a **shape** refusal. It is not any more
/// for the rows whose value leaves the module as a **call result**:
///
/// * a **value binding** (`export const box = new Box()`) is reached by an
///   importer that spells `box.run()`, which the receiver proof cannot follow to
///   a body in any table state, so the row keeps the shape-level refusal in both
///   states — exact message, exact exported binding named in it, `prepareRename`
///   `null`, and never an edit;
/// * a **call result** (`export function make(): Box`, the one-step chain, the
///   shielded chain) is reached by an importer that spells `make().run()`, which
///   the receiver proof *does* decide across files. The unproven table refuses it
///   as the **table's** question and the preloaded table answers the row's in-file
///   occurrences exactly — the declaration and the genuine receiver use, shield
///   excluded — which the reference answers too. The relaxation is measured, not
///   assumed: each row's exact edit set is asserted, so a shape that started
///   answering *fewer* tokens than it used to would fail here.
#[test]
fn a_value_export_with_an_in_file_use_is_measured_in_every_table_state() {
    struct Row {
        exported: &'static str,
        source: &'static str,
        /// Which `run` occurrence the caret sits on.
        anchor: usize,
        /// The `run` occurrences a complete table answers, or `None` for the
        /// shape refusal's rows.
        answered: Option<&'static [usize]>,
        note: &'static str,
    }
    let rows = [
        Row {
            exported: "box",
            source: "class Box {\n  run() {}\n}\nexport const box = new Box();\nexport const v = box.run();\n",
            anchor: 0,
            answered: None,
            note: "the declaration and the in-file value receiver",
        },
        Row {
            exported: "make",
            source: "class Box {\n  run() {}\n}\nexport function make(): Box { return new Box(); }\nexport const v = make().run();\n",
            anchor: 0,
            answered: Some(&[0, 1]),
            note: "the call-result receiver",
        },
        Row {
            exported: "g",
            source: "class Box {\n  run() {}\n}\nexport function g(): Box { return new Box(); }\nconst b = g();\nexport const v = b.run();\n",
            anchor: 0,
            answered: Some(&[0, 1]),
            note: "the one-step chain",
        },
        Row {
            exported: "g",
            source: "const run = 1;\nclass Box {\n  run() {}\n}\nexport function g(): Box { return new Box(); }\nconst b = g();\nexport const u = b.run() + run;\n",
            anchor: 1,
            answered: Some(&[1, 2]),
            note: "the shielded chain: a same-named module-scope binding claims the genuine use's \
                   token, but the exported factory's result still places it — and the shields stay \
                   out of the set",
        },
    ];
    for row in rows {
        let mut project = Project::new();
        let uri = project.open(LIB_REL, row.source);
        let member = position_of(row.source, "run", row.anchor);
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            assert_eq!(
                snapshot.project_inputs_complete(),
                state == "preloaded",
                "[{state}] {}: the fixture's table state",
                row.note
            );
            let measured = rename(&snapshot, &uri, member, "renamed");
            assert!(
                rename_requires_complete_project(&snapshot, &uri, member),
                "[{state}] R0-MEMBER-VALUE-EXPORT-REACHABILITY: `{}` is a value route to the \
                 member, so the predicate must need the table — measured: predicate=false, \
                 rename={measured:?}",
                row.exported
            );
            match row.answered {
                // The shape refusal: the same message in both table states.
                None => {
                    assert_eq!(
                        prepare_rename(&snapshot, &uri, member),
                        None,
                        "[{state}] {}: prepareRename must not advertise the refused rename",
                        row.note
                    );
                    assert_eq!(
                        rename(&snapshot, &uri, member, "renamed"),
                        Err(RenameError::IncompleteProject(IncompleteProject(
                            value_export_refusal("run", row.exported)
                        ))),
                        "[{state}] {}: no partial edit exists to apply",
                        row.note
                    );
                }
                // The table's question: the unproven table names the
                // load; a complete table answers the whole in-file set.
                Some(occurrences) => match state {
                    "incomplete" => {
                        assert_table_refusal("incomplete", &snapshot, &uri, member, row.note);
                    }
                    _ => {
                        let edit = renamed_edit(&snapshot, &uri, member, "renamed");
                        assert_eq!(
                            touched_uris(&edit),
                            vec![uri.clone()],
                            "[{state}] {}: the set stays in the declaring file",
                            row.note
                        );
                        assert_eq!(
                            edits_for(&edit, &uri),
                            text_edits(row.source, "run", occurrences, "renamed"),
                            "[{state}] {}: the declaration and the genuine receiver use, and no \
                             shield token",
                            row.note
                        );
                    }
                },
            }
        }
    }
}

/// The unproven table's refusal for a route the **file table** owns: the
/// message names the load, never the value-export shape (which answers the same
/// token in every state).
fn assert_table_refusal(
    state: &str,
    snapshot: &AnalysisSnapshot,
    uri: &str,
    member: lsp_types::Position,
    note: &str,
) {
    match rename(snapshot, uri, member, "renamed") {
        Err(RenameError::IncompleteProject(IncompleteProject(message))) => assert!(
            message.contains("the project file table is incomplete"),
            "[{state}] {note}: the unproven table must refuse a call-result route with the table's \
             own message, got: {message}"
        ),
        other => panic!(
            "[{state}] {note}: the unproven table must refuse the call-result route, got {other:?}"
        ),
    }
}

/// The refusal the **value-export route** must answer in *every* table state.
/// Unlike the table's message it names the shape and the exported binding, not
/// the load: the shape is unanswerable however complete the table is, because
/// the occurrence scanner reaches a receiver only when a file *names* the owning
/// body (`Navigation::class_bindings` needs an import of the declaring module
/// that resolves to that body), and `import { box } …; box.run()` never names
/// it.
fn value_export_refusal(member: &str, exported: &str) -> String {
    format!(
        "cannot rename '{member}': the declaring module exports '{exported}', which gives an importer a way to reach the type body that declares this member without naming it, so a file outside the snapshot cannot be proven to be included in the edit; member rename is limited to members no exported value of the owning type can reach"
    )
}

/// `R0-MEMBER-VALUE-EXPORT-REACHABILITY` — the **arbitrated contract**: fail
/// closed for every shape the enumeration reaches, not a partial edit and not
/// the value-flow alternative.
///
/// The declaring module exports a **value** of the body's type and the page is
/// *closed*, so the page reaches the member through that value and never names
/// the body. The export edge reads the type body's publication paths; a value of
/// the type is not one of them, and the cross-file receiver (`box.run()`) would
/// have to be found by value flow.
///
/// The complete table *does* contain the page, so a value-flow enumeration could
/// answer a full edit; what the contract forbids is the **partial** answer that
/// names only the declaring token while the closed page keeps `box.run()` — the
/// spelling a `TS2339 Property 'run' does not exist on type 'Box'` on the page
/// follows from. The pin therefore asserts the exact refusal — predicate,
/// `prepareRename` and the request path, in both table states, with the message
/// quoted literally rather than counted — and that no edit exists to apply: a
/// refusal cannot leave a stale `run` behind, which is the whole point of
/// failing closed. A stronger resolution (the value-flow enumeration) would have
/// to *cover* the page instead; that is a different arbitration and is not what
/// this pin encodes.
#[test]
fn a_value_export_of_the_owning_type_is_refused_in_every_table_state() {
    const LIB_TEXT: &str = "class Box {\n  run() {}\n}\nexport const box = new Box();\n";
    const PAGE_TEXT: &str = "import { box } from '../lib';\nexport const u = box.run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, LIB_TEXT);
    let page = project.write(PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(LIB_TEXT, "run", 0);

    // 1. The unproven table: the shape may reach a document outside it, so the
    //    honest answer is a refusal.
    let before = project.snapshot();
    assert!(
        !before.project_inputs_complete(),
        "the first state is the unproven table"
    );
    assert!(
        rename_requires_complete_project(&before, &lib_uri, member),
        "R0-MEMBER-VALUE-EXPORT-REACHABILITY [unproven table]: the closed page reaches `run` \
         through the exported value, so the shape may cross files and the predicate must need the \
         table"
    );
    assert_eq!(
        prepare_rename(&before, &lib_uri, member),
        None,
        "R0-MEMBER-VALUE-EXPORT-REACHABILITY [unproven table]: prepareRename must not advertise \
         the refused rename"
    );
    assert_eq!(
        rename(&before, &lib_uri, member, "renamed"),
        Err(RenameError::IncompleteProject(IncompleteProject(
            value_export_refusal("run", "box")
        ))),
        "R0-MEMBER-VALUE-EXPORT-REACHABILITY [unproven table]: the request path must refuse with \
         the value-export message"
    );

    // 2. The complete table: the closed page is *in* it, but the enumeration
    //    still cannot reach `box.run()` (no file names the body), so the
    //    refusal is the shape's and does not soften with the table. Answering
    //    the declaring file's one token here is the partial edit R0 forbids.
    project.preload();
    let after = project.snapshot();
    assert!(after.project_inputs_complete());
    assert!(
        !after.is_open(&page_uri),
        "the page stands in for the closed importer"
    );
    assert!(
        rename_requires_complete_project(&after, &lib_uri, member),
        "R0-MEMBER-VALUE-EXPORT-REACHABILITY [complete table]: no preload makes the enumeration \
         reach a receiver that never names the body, so the predicate must still need the table"
    );
    assert_eq!(
        prepare_rename(&after, &lib_uri, member),
        None,
        "R0-MEMBER-VALUE-EXPORT-REACHABILITY [complete table]: prepareRename must answer null here \
         too"
    );
    assert_eq!(
        rename(&after, &lib_uri, member, "renamed"),
        Err(RenameError::IncompleteProject(IncompleteProject(
            value_export_refusal("run", "box")
        ))),
        "R0-MEMBER-VALUE-EXPORT-REACHABILITY [complete table]: the shape is refused in both table \
         states"
    );

    // 3. The applied-text answer: there is no edit to apply, so the declaring
    //    file keeps its spelling and the closed page cannot be left stale. A
    //    partial set naming only the declaring file's `run` would leave the
    //    page's `box.run()` spelling stale, which is the `TS2339` above.
    assert_eq!(
        std::fs::read_to_string(project.path(LIB_REL)).expect("lib is on disk"),
        LIB_TEXT,
        "a refusal applies nothing, so the declaring file is untouched"
    );
    assert_eq!(
        std::fs::read_to_string(&page).expect("page is on disk"),
        PAGE_TEXT,
        "and the closed page keeps a spelling that still resolves"
    );
}

// ------------------------- the value-export route across files (fail closed)

/// Value-export shapes whose reachable spelling lives in a **closed page**: the
/// page binds the exported value or factory and calls the member through it, so
/// the member is reached without the page ever naming the owning body. The
/// refusal splits by the same question as the in-file rows:
///
/// * an exported **value receiver** (`box.run()`) is refused at the shape level
///   in both table states, and the message names the exported value rather than
///   the load — a preload would not have put the spelling into the edit;
/// * an exported **factory result** (`make().run()`, and the page-local one-step
///   chain `const b = g(); b.run()`) is the **table's** question: the unproven
///   table refuses with the table's message, and the preloaded table answers the
///   reference's two locations — the declaring member and the page's call — so
///   the closed page is edited rather than left with a `TS2339` spelling.
///
/// The shapes whose body is *also* exported are the interaction that matters: the
/// body's own export path gates on the table too, and the answer must be one
/// two-location edit rather than the body's route and the value route
/// disagreeing.
#[test]
fn a_cross_file_value_route_is_measured_in_every_table_state() {
    struct Route {
        name: &'static str,
        lib: &'static str,
        page: &'static str,
        exported: &'static str,
        /// The page's `run` occurrences the complete table answers, or `None`
        /// for the shapes whose far spelling no table state enumerates.
        answered: Option<&'static [usize]>,
    }
    let routes = [
        Route {
            name: "an exported value receiver, body not exported",
            lib: "class Box {\n  run() {}\n}\nexport const box = new Box();\n",
            page: "import { box } from '../lib';\nexport const u = box.run();\n",
            exported: "box",
            answered: None,
        },
        Route {
            name: "an exported value receiver, body also exported",
            lib: "export class Box {\n  run() {}\n}\nexport const box = new Box();\n",
            page: "import { box } from '../lib';\nexport const u = box.run();\n",
            exported: "box",
            answered: None,
        },
        Route {
            name: "an exported factory result, body not exported",
            lib: "class Box {\n  run() {}\n}\nexport function make(): Box { return new Box(); }\n",
            page: "import { make } from '../lib';\nexport const u = make().run();\n",
            exported: "make",
            answered: Some(&[0]),
        },
        Route {
            name: "an exported factory result, body also exported",
            lib: "export class Box {\n  run() {}\n}\nexport function make(): Box { return new Box(); }\n",
            page: "import { make } from '../lib';\nexport const u = make().run();\n",
            exported: "make",
            answered: Some(&[0]),
        },
        Route {
            name: "an exported factory result reached through a one-step chain in the closed page",
            lib: "export class Box {\n  run() {}\n}\nexport function g(): Box { return new Box(); }\n",
            page: "import { g } from '../lib';\nexport function f() {\n  const b = g();\n  return b.run();\n}\n",
            exported: "g",
            answered: Some(&[0]),
        },
    ];
    for route in routes {
        let mut project = Project::new();
        let lib_uri = project.open(LIB_REL, route.lib);
        let page = project.write(PAGE_REL, route.page);
        let page_uri = path_to_uri(&page);
        let member = position_of(route.lib, "run", 0);
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            assert_eq!(
                snapshot.project_inputs_complete(),
                state == "preloaded",
                "{} [{state}]: the fixture's table state",
                route.name
            );
            assert!(
                rename_requires_complete_project(&snapshot, &lib_uri, member),
                "{} [{state}]: `{}` is a value route to the member, so the predicate needs the \
                 table",
                route.name,
                route.exported
            );
            match (route.answered, state) {
                (None, _) => {
                    assert_eq!(
                        prepare_rename(&snapshot, &lib_uri, member),
                        None,
                        "{} [{state}]: prepareRename must not advertise the refused rename",
                        route.name
                    );
                    assert_eq!(
                        rename(&snapshot, &lib_uri, member, "renamed"),
                        Err(RenameError::IncompleteProject(IncompleteProject(
                            value_export_refusal("run", route.exported)
                        ))),
                        "{} [{state}]: the shape-level refusal, not the table's",
                        route.name
                    );
                }
                (Some(_), "incomplete") => {
                    assert_table_refusal("incomplete", &snapshot, &lib_uri, member, route.name)
                }
                (Some(page_occurrences), _) => {
                    let edit = renamed_edit(&snapshot, &lib_uri, member, "renamed");
                    let mut expected = vec![lib_uri.clone(), page_uri.clone()];
                    expected.sort();
                    assert_eq!(
                        touched_uris(&edit),
                        expected,
                        "{} [{state}]: the declaring file and the closed page",
                        route.name
                    );
                    assert_eq!(
                        edits_for(&edit, &lib_uri),
                        text_edits(route.lib, "run", &[0], "renamed"),
                        "{} [{state}]: the member declaration",
                        route.name
                    );
                    assert_eq!(
                        edits_for(&edit, &page_uri),
                        text_edits(route.page, "run", page_occurrences, "renamed"),
                        "{} [{state}]: the page's own spelling, so the reference reports no TS2339 \
                         on it",
                        route.name
                    );
                    assert_eq!(
                        apply_edits(route.page, &edits_for(&edit, &page_uri)),
                        route.page.replace("run", "renamed"),
                        "{} [{state}]: the page's applied text",
                        route.name
                    );
                }
            }
        }
        // A refused rename answers no edit, so neither file can be left with a
        // stale spelling.
        assert_eq!(
            std::fs::read_to_string(project.path(LIB_REL)).expect("lib is on disk"),
            route.lib,
            "{}: the declaring file is untouched",
            route.name
        );
        assert_eq!(
            std::fs::read_to_string(&page).expect("page is on disk"),
            route.page,
            "{}: the closed page is untouched",
            route.name
        );
    }
}

// ------------------------------------------- adjacent rename-edge overlays

/// An **export clause's local name** (`const local = 1; export { local as
/// pub }`) is refused on an unproven table by the pre-existing identity edge,
/// not by this file's member clause: renaming the local changes no exported
/// spelling (the clause becomes `export { renamed as pub }` and importers keep
/// binding `pub`), so the complete table renames all three in-file tokens and
/// touches no other file. The incomplete refusal is an over-refusal recorded as
/// measured, and the complete answer is pinned exactly beside it.
#[test]
fn an_export_clauses_local_name_is_refused_without_the_table() {
    const SOURCE: &str =
        "const local = 1;\nexport { local as pub };\nexport const v = local + 1;\n";
    let mut project = Project::new();
    let uri = project.open(LIB_REL, SOURCE);
    let caret = position_of(SOURCE, "local", 0);

    let before = project.snapshot();
    assert_refused_without_table(&before, &uri, caret, "local");

    project.preload();
    let after = project.snapshot();
    let edit = renamed_edit(&after, &uri, caret, "renamed");
    assert_eq!(
        edits_for(&edit, &uri),
        text_edits(SOURCE, "local", &[0, 1, 2], "renamed"),
        "the complete table renames all three in-file tokens"
    );
    assert_eq!(touched_uris(&edit), vec![uri.clone()]);
}

/// The refusal's exact frame is a contract, not an implementation detail: every
/// other assertion derives the counts from the snapshot's completeness signal,
/// so the literal wording is pinned here independently of the numbers.
#[test]
fn the_refusal_message_names_the_symbol_the_load_and_the_policy() {
    const SOURCE: &str = "export class Box {\n  run() {}\n}\n";
    let mut project = Project::new();
    let uri = project.open(LIB_REL, SOURCE);
    let caret = position_of(SOURCE, "run", 0);
    let snapshot = project.snapshot();
    let Err(RenameError::IncompleteProject(IncompleteProject(message))) =
        rename(&snapshot, &uri, caret, "renamed")
    else {
        panic!("an exported body's member must be refused without the table");
    };
    assert!(
        message.starts_with("cannot rename 'run': the project file table is incomplete ("),
        "the refusal names the symbol and the cause: {message:?}"
    );
    assert!(
        message.contains(
            "), so an importer in a file outside it cannot be proven to be included in the edit; \
             rename is limited to symbols that cannot cross files until the project is preloaded"
        ),
        "the refusal states the policy: {message:?}"
    );
    assert!(
        message.contains(" check targets loaded)"),
        "the refusal carries the completeness counts: {message:?}"
    );
}
