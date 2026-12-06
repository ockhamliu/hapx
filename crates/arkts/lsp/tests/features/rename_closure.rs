//! Closure safety for project-wide rename.
//!
//! The rule under test: *project-wide references/rename must be predicated on a
//! complete project file table and reverse-dependency graph; when the closure
//! is incomplete the tool must refuse, degrade to an explicit local rename, or
//! complete the index first — never answer a WorkspaceEdit that looks
//! successful while leaving a closed file's importer behind.*
//!
//! Two behaviours carry the rule:
//!
//! * **fail closed** — a rename whose edit set may reach a document outside the
//!   file table is refused with [`RenameError::IncompleteProject`] while
//!   [`AnalysisSnapshot::project_inputs_complete`] is false; the server maps it
//!   to a `RequestFailed` error response, never to an empty or partial edit.
//! * **cover the table** — once the project *is* preloaded, the same rename
//!   rewrites an importer that is closed on disk, because the occurrence
//!   enumeration walks the whole file table and not only the open documents.
//!
//! A rename that is provably in-file (an unexported declaration, a body-local
//! binding, a label, a member whose owning type body no export path publishes
//! **and which no exported value of that type reaches**, an aliased import's
//! local alias) keeps working on an incomplete project: the rule degrades to
//! *local*, it does not disable rename. The value-export clause is a refusal in
//! **every** table state, so the shapes it covers are not local: this file pins
//! them at the shape's own message in
//! [`a_factory_result_receiver_is_refused_through_its_exported_function`].
//!
//! Coverage per the repository test contract:
//! * success — the preloaded cross-file rename covers the closed importer, byte
//!   for byte, and the same edit set is refused before the preload;
//! * boundary — the predicate matrix over every export and import shape
//!   (`export` modifier, `export { x }`, `export { x as y }`, `export default`,
//!   `export =`, namespace, overload and `var` merges, member, label, parameter,
//!   body-local binding, aliased/unaliased/default/namespace/unresolved import),
//!   plus `prepareRename` agreeing with `rename` in every state;
//! * failure — an incomplete table (never preloaded, and a target that cannot be
//!   read on the real server path) answers an error, never a partial edit;
//! * protocol — an in-memory connection drives the real server through
//!   `initialize`/`didOpen`/`textDocument/rename` and pins the WorkspaceEdit and
//!   the error code + message;
//! * cleanup — the completeness gate reads the snapshot's captured signal, so a
//!   preload after the fact is what moves the behavior, and no state leaks
//!   between requests.
//!
//! The **imported shorthand** closure is covered in its own section at
//! the end of this file: a complete table expands the importer's
//! `{ pick }` into `{ pick: renamed }` per `TextEdit` — for an exported function
//! and an exported value, through the unaliased and the aliased importer, and at
//! the shorthand caret itself — while a shorthand token inside a brace group the
//! CST cannot place refuses the whole round in whatever document spells it, and a
//! same-named token of another symbol does not. The probe reads the round's own
//! occurrence set, so those three are one rule: the refusal is tied to the edit
//! the answer would carry, never to the name's spelling anywhere in the project.
//! The load-failure path stays where the suite already pins it
//! ([`the_server_refuses_an_incomplete_project_with_request_failed`]).
//!
//!  adds the **member** whose far spelling proves nothing: the shape-level
//! refusal, `prepareRename` agreeing with it, and `references` keeping its own
//! contract (it reports the table's facts; the fail-closed gate lives on the
//! edit channel). The whole corpus of unprovable and provable far spellings
//! lives next to the rule they belong to in
//! `tests/analysis/member_receiver_inference.rs`.
//!
//!  closes the declarator-alias half of that member shape: with the page
//! aliasing the exported factory (`const f = makeHolder; f().box.run()`) the
//! type-body axis now follows the alias, so the complete table answers the
//! whole set (`a_declarator_alias_far_spelling_answers_the_whole_set_on_a_complete_table`,
//! both carets and the applied text of both files) and the incomplete table
//! keeps refusing through its own gate
//! (`a_declarator_alias_far_spelling_still_refuses_while_the_table_is_incomplete`).
//!
//! Residuals this file *measures* rather than fixes, each one a passing pin on
//! today's wrong or partial edit set with the defect named in the assertion:
//!
//! * an open importer outside every source root is never enumerated, so its use
//!   keeps the old name while the table reports itself complete;
//! * a module-scope declaration named by an export alias has its local edit
//!   rewrite the exported name, so the shape stays fail-closed on purpose.
//!
//! The former residuals are closed and their pins **flipped**:
//! `R0-QUALIFIED-MEMBER-CROSS-FILE-USE` (a namespace member read through an
//! imported qualifier is enumerated, or refused when the qualifier cannot
//! resolve the member) and `R0-OBJECT-PROPERTY-SYMBOL` (an object literal's key
//! is a property symbol of its own, refused in every table state when the value
//! carrying the literal can leave the module). The module-target half of the
//! same rule — `export * as ns from './lib'` resolving exactly as `import * as
//! ns from './lib'` does, so `ns.pick` is enumerated — was measured as a
//! residual by `a_module_reexported_as_a_namespace_still_leaves_its_qualified_use_behind`
//! and is closed here; its pin is flipped in
//! `a_module_reexported_as_a_namespace_rewrites_its_qualified_use`.
//!
//! The alias closure delivered has one adjacent boundary closed here
//! (, `R0-EXPORT-ALIAS-LOCAL-NAME`): a clause that publishes a binding
//! **under its own local name** — `import { a as b }; export { b };` and the
//! self-import `import { a as a }; export { a };` — puts the published name and
//! the local alias on **one span**, which both halves of the closure read. The
//! rule that closes it is about the clause, not the shape: a local name its own
//! file publishes under its own spelling is **not private**, so it follows the
//! declaration (`import { zz as zz }; export { zz };`), while a clause that gave
//! the published name a token of its own — the self-alias `export { b as b }`
//! and the container alias `export { b as ns }` — keeps the alias private
//! exactly as before. Its pins are in
//! `a_local_alias_that_is_the_export_name_renames_consistently` and the section
//! it heads, and its **closure** is proved by
//! `the_local_alias_export_product_is_resolved_closed_in_every_spelling`, which
//! applies the edits, re-analyses the result and asks `definition` and
//! `references` of it — the string comparisons beside it are happy with a
//! product that does not re-parse. That repair does not move the alias-side
//! refusal ([`rename_refuses_exported_local_alias`]): the two own opposite
//! anchors on one shape, and
//! `the_declaration_rename_and_the_alias_rename_answer_differently_on_one_shape`
//! pins both verdicts on a single fixture — at each of the three anchors its
//! barrel spells — so neither can drift into a claim about the other.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{LoaderIo, MemLoaderIo};
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{
    IncompleteProject, InvalidRename, RenameError, prepare_rename, rename,
    rename_requires_complete_project,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::contains_edit_payload;
use arkts_lsp_test_support::answers::edits_for;
use arkts_lsp_test_support::answers::text_edits;
use arkts_lsp_test_support::answers::touched_uris;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_after;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::prepare_rename_request;
use arkts_lsp_test_support::protocol::receive_response;
use arkts_lsp_test_support::protocol::rename_request;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::send_did_open as did_open;
use arkts_lsp_test_support::protocol::spawn_server_with_io;
use lsp_server::Connection;

// ------------------------------------------------------------------ fixtures

/// The declaration file the anchors sit in: an exported, same-scope overload
/// group plus a file-local use.
const LIB: &str = concat!(
    "export function pick(value: number): string;\n",
    "export function pick(value: string): string;\n",
    "export function pick(value: number | string): string {\n",
    "  return String(value);\n",
    "}\n",
    "export const calls = pick(1);\n",
);

/// The importer: written to disk, **never opened**.
const IMPORTER: &str = concat!(
    "import { pick } from '../lib';\n",
    "export const first = pick(1);\n",
    "export const second = pick('a');\n",
);

const PAGE_URI: &str = "file:///workspace/project/entry/src/main/ets/pages/page.ets";

/// A hermetic temporary project (the `crossfile_navigation.rs` convention): one
/// `entry` module whose source root is `entry/src/main/ets`, real files on disk,
/// and an [`AnalysisHost`] over it.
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
            config_digest: "rename-closure-safety".to_string(),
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

    /// The production preload: enumerate the source root and read the import
    /// closure. Asserts the signal the whole policy keys on.
    /// Publish the import closure of `rel` through the host's provider
    /// (`AnalysisHost::load_reachable`).
    ///
    /// The query phase reads only open documents and published inputs, so a
    /// fixture whose shape analysis must see a **closed** dependency publishes
    /// it here, the way the server's own load does. Deliberately not
    /// [`preload`](Self::preload): a bounded closure leaves the project table
    /// *incomplete*, so every "the table is incomplete" assertion in this file
    /// still holds.
    fn publish(&mut self, rel: &str) {
        let path = self.path(rel);
        self.host.load_reachable(&[path]);
    }

    fn preload(&mut self) {
        self.host.preload_project();
        assert!(
            self.host.project_inputs_complete(),
            "the fixture preload must publish a complete table: {:?}",
            self.host.input_completeness()
        );
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// A module-less project over one open document (the `unit_features.rs`
/// convention): nothing was preloaded, so the table proves nothing.
fn document_snapshot(source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project_model(), Arc::new(SdkModel::empty()));
    host.open(Document::new(PAGE_URI, 1, source));
    assert!(
        !host.project_inputs_complete(),
        "a host that never preloaded has an unproven file table"
    );
    host.snapshot()
}

/// The same document on a host whose preload published it: the module-less
/// project's one check target is the open document itself, so the table is
/// complete (and the two snapshots differ in nothing else).
fn preloaded_document_snapshot(source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project_model(), Arc::new(SdkModel::empty()));
    host.open(Document::new(PAGE_URI, 1, source));
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "an open document is a checked target: {:?}",
        host.input_completeness()
    );
    host.snapshot()
}

fn project_model() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "rename-closure-safety".to_string(),
    })
}

// ------------------------------------------------------------------- helpers

/// Whether the rename at `position` is refused for want of a complete project
/// table, as the **request path** decides it.
///
/// The predicate `rename_requires_complete_project` exists so the decision is
/// testable shape by shape; this observation exists so the matrix rows can also
/// be checked against the behavior they claim to explain. The two are asserted
/// together, so they cannot drift apart.
fn needs_complete_table(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> bool {
    rename(snapshot, uri, position, "renamed").is_err()
}

/// The row's two answers: what the exposed predicate says, and what the request
/// path does. A row passes only when both agree with the expectation.
fn assert_row(row: &Row, snapshot: &AnalysisSnapshot, uri: &str, position: lsp_types::Position) {
    assert_eq!(
        rename_requires_complete_project(snapshot, uri, position),
        row.needs_complete,
        "{}: predicate: {}",
        row.shape,
        row.source
    );
    assert_eq!(
        needs_complete_table(snapshot, uri, position),
        row.needs_complete,
        "{}: refusal: {}",
        row.shape,
        row.source
    );
}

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

/// The refusal message of a rename the policy must reject.
fn refusal(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> String {
    match rename(snapshot, uri, position, new_name) {
        Err(RenameError::IncompleteProject(IncompleteProject(message))) => message,
        other => panic!("expected an incomplete-project refusal, got {other:?}"),
    }
}

/// The text `uri` would contain after `edit` is applied: the edits for that URI
/// taken in descending range order, so earlier offsets stay valid.
fn applied_source(source: &str, edit: &lsp_types::WorkspaceEdit, uri: &str) -> String {
    let byte_of = |position: lsp_types::Position| {
        let mut start = 0usize;
        for _ in 0..position.line {
            start = source[start..].find('\n').expect("line") + start + 1;
        }
        start + position.character as usize
    };
    let mut edits: Vec<lsp_types::TextEdit> = edit
        .changes
        .as_ref()
        .expect("changes are keyed per document")
        .iter()
        .filter(|(found, _)| found.as_str() == uri)
        .flat_map(|(_, edits)| edits.clone())
        .collect();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    let mut applied = source.to_string();
    for edit in edits.iter().rev() {
        applied.replace_range(
            byte_of(edit.range.start)..byte_of(edit.range.end),
            &edit.new_text,
        );
    }
    applied
}

/// The implementation's own message for `snapshot`: the test never spells the
/// counts, so text and signal can never drift apart.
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

/// The implementation's message for the **value-export** refusal: the shape's
/// own reason, spelled out here in full so the pin asserts the contract's text
/// and not a call into the implementation that would agree with itself.
fn value_export_refusal(member: &str, exported: &str) -> String {
    format!(
        "cannot rename '{member}': the declaring module exports '{exported}', which gives an importer a way to reach the type body that declares this member without naming it, so a file outside the snapshot cannot be proven to be included in the edit; member rename is limited to members no exported value of the owning type can reach"
    )
}

/// The implementation's message for the **named re-export clause** refusal
/// the clause's own token is the caret, and the forward it republishes is
/// not one the declaration-side enumeration can faithfully cover. Spelled out in
/// full here, like the other message pins, so the text is asserted and not
/// derived.
///
/// The refusal is **per reason**: the three shapes are structurally different,
/// and a test that pinned one wording for all of them would hide a message that
/// lies about the shape it reports.
#[derive(Clone, Copy)]
enum ReExportRefusalShape {
    /// The forward does not resolve at all.
    Unresolved,
    /// The forward resolves to a whole module (`export * as …`).
    WholeModule,
}

fn re_export_clause_refusal(shape: ReExportRefusalShape, name: &str, location: &str) -> String {
    match shape {
        ReExportRefusalShape::Unresolved => format!(
            "cannot rename '{name}': the re-export clause at {location} does not resolve to a published declaration, so the declaration it republishes and the importers of that name cannot be proven to be in the edit; rename is limited to re-export clauses whose target resolves"
        ),
        ReExportRefusalShape::WholeModule => format!(
            "cannot rename '{name}': the re-export clause at {location} forwards to a whole module ('export * as …'), whose alias token the occurrence scan does not enumerate, so a rename here would leave the module that publishes the alias behind; rename is limited to re-export clauses that forward to a single declaration"
        ),
    }
}

/// The refusal an incomplete table must give a shape whose edits may reach
/// another document: the exposed predicate, `prepareRename` and the request
/// path all agree, and the message is the policy's own, built from the
/// snapshot's captured completeness signal.
fn assert_refused_without_table(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    old_name: &str,
    new_name: &str,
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
        refusal(snapshot, uri, position, new_name),
        expected_refusal(snapshot, old_name),
        "the request path must refuse with the table's message ({old_name})"
    );
}

// ------------------------------------------------- the predicate: the matrix

/// One predicate row: the source, the anchor, and whether renaming it needs a
/// complete project table.
struct Row {
    source: &'static str,
    anchor: (&'static str, usize),
    needs_complete: bool,
    /// What the shape is, for the failure message.
    shape: &'static str,
}

/// The export shapes: what another file can bind, and what it cannot.
const EXPORT_SHAPES: &[Row] = &[
    Row {
        source: "export const x = 1;\n",
        anchor: ("x", 0),
        needs_complete: true,
        shape: "`export` modifier on the declaration",
    },
    Row {
        source: "const x = 1;\nexport { x };\n",
        anchor: ("x", 0),
        needs_complete: true,
        shape: "`export { x }` clause",
    },
    Row {
        source: "const x = 1;\nexport { x as y };\n",
        anchor: ("x", 0),
        needs_complete: true,
        shape: "`export { x as y }` clause",
    },
    Row {
        source: "export default function foo() {}\n",
        anchor: ("foo", 0),
        needs_complete: true,
        shape: "named `export default function foo`",
    },
    Row {
        source: "export default class Box {}\n",
        anchor: ("Box", 0),
        needs_complete: true,
        shape: "named `export default class Box`",
    },
    Row {
        source: "export function pick(value: number): string;\nexport function pick(value: string): string;\nexport function pick(value: string): string {\n  return value;\n}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "exported same-scope overload group",
    },
    Row {
        source: "var x = 1;\nexport var x = 2;\n",
        anchor: ("x", 0),
        needs_complete: true,
        shape: "`var` merge whose export row carries the spelling",
    },
    Row {
        source: "export namespace N { export const v = 1; }\n",
        anchor: ("N", 0),
        needs_complete: true,
        shape: "exported namespace declaration",
    },
    Row {
        source: "export class Box {\n  size() {}\n}\n",
        anchor: ("size", 0),
        needs_complete: true,
        shape: "member of an exported class (the owning type body's export edge)",
    },
    // The two shapes that name no importable binding: the reference they hold
    // is an in-file use, which the occurrence scan already rewrites.
    Row {
        source: "const x = 1;\nexport default x;\n",
        anchor: ("x", 0),
        needs_complete: true,
        shape: "`export default <identifier>` (a default reference edge)",
    },
    Row {
        source: "const x = 1;\nexport = x;\n",
        anchor: ("x", 0),
        needs_complete: false,
        shape: "`export = <identifier>` (no export row at all)",
    },
    Row {
        source: "export let pick = 1;\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export let` declaration",
    },
    Row {
        source: "export var pick = 1;\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export var` declaration",
    },
    Row {
        source: "export { pick };\nconst pick = 1;\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export { pick }` clause written before the declaration",
    },
    Row {
        source: "const pick = 1;\nexport { pick as default };\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export { pick as default }` clause",
    },
    Row {
        source: "const pick = 1;\nexport type { pick };\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export type { pick }` clause",
    },
    Row {
        source: "export async function pick() {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export async function`",
    },
    Row {
        source: "export function* pick() {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export function*` generator",
    },
    Row {
        source: "export class pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export class`",
    },
    Row {
        source: "export abstract class pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export abstract class`",
    },
    Row {
        source: "export default abstract class pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "named `export default abstract class`",
    },
    Row {
        source: "export interface pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export interface`",
    },
    Row {
        source: "export default interface pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "named `export default interface`",
    },
    Row {
        source: "export type pick = number;\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export type` alias",
    },
    Row {
        source: "export enum pick {\n  A = 1,\n}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export enum`",
    },
    Row {
        source: "export const enum pick {\n  A = 1,\n}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export const enum`",
    },
    Row {
        source: "export declare const pick = 1;\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export declare const`",
    },
    Row {
        source: "export namespace pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export namespace` declaration",
    },
    Row {
        source: "export struct pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`export struct`",
    },
    Row {
        source: "@Observed\nexport class pick {}\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "decorated `export class`",
    },
    Row {
        source: "export const first = 1, pick = 2;\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "second declarator of an exported `const` list",
    },
    Row {
        source: "function pick(value: number): string;\nfunction pick(value: number | string): string {\n  return String(value);\n}\nexport { pick };\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "overload group whose `export { pick }` row sources a signature",
    },
    Row {
        source: "class pick {}\nexport { pick as chosen };\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "class named by an `export { pick as chosen }` clause",
    },
    Row {
        source: "interface pick {}\nexport { pick };\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "interface named by an `export { pick }` clause",
    },
    Row {
        source: "var pick = 1;\nexport { pick };\n",
        anchor: ("pick", 0),
        needs_complete: true,
        shape: "`var` merge named by an `export { pick }` clause",
    },
];

/// The in-file shapes: rename never needs the table, because no other file can
/// spell the symbol.
const LOCAL_SHAPES: &[Row] = &[
    Row {
        source: "const x = 1;\nconst y = x + 1;\n",
        anchor: ("x", 0),
        needs_complete: false,
        shape: "unexported top-level declaration",
    },
    Row {
        source: "function outer() {\n  const inner = 1;\n  return inner;\n}\n",
        anchor: ("inner", 1),
        needs_complete: false,
        shape: "body-local binding",
    },
    Row {
        source: "function outer(value: number) {\n  return value;\n}\n",
        anchor: ("value", 1),
        needs_complete: false,
        shape: "parameter",
    },
    Row {
        source: "outer: for (;;) {\n  break outer;\n}\n",
        anchor: ("outer", 0),
        needs_complete: false,
        shape: "label",
    },
    Row {
        source: "function pick(value: number) {\n  return value;\n}\nconst used = pick(1);\n",
        anchor: ("pick", 0),
        needs_complete: false,
        shape: "unexported same-scope overload group",
    },
    // The container edge: a namespace member names no importable binding of its
    // own, but its exported container does (`import { N } from './lib'; N.v`),
    // so the member is reachable from another file and needs the table.
    Row {
        source: "export namespace N { export const v = 1; }\n",
        anchor: ("v", 0),
        needs_complete: true,
        shape: "member of an exported namespace (the container's export edge)",
    },
    Row {
        source: "class A {\n  run() {}\n}\n",
        anchor: ("run", 0),
        needs_complete: false,
        shape: "member of a file-local class",
    },
];

#[test]
fn the_predicate_requires_the_table_for_every_export_shape() {
    for row in EXPORT_SHAPES.iter().chain(LOCAL_SHAPES) {
        let snapshot = document_snapshot(row.source);
        let position = position_of(row.source, row.anchor.0, row.anchor.1);
        assert_row(row, &snapshot, PAGE_URI, position);
    }
}

#[test]
fn prepare_rename_answers_null_for_exactly_the_positions_rename_refuses() {
    // The incomplete project: an exported declaration is refused by both entry
    // points, the in-file shapes stay available to both.
    for row in EXPORT_SHAPES.iter().chain(LOCAL_SHAPES) {
        let snapshot = document_snapshot(row.source);
        let position = position_of(row.source, row.anchor.0, row.anchor.1);
        let prepared = prepare_rename(&snapshot, PAGE_URI, position);
        let renamed = rename(&snapshot, PAGE_URI, position, "renamed");
        if row.needs_complete {
            assert_eq!(prepared, None, "{}\n{}", row.shape, row.source);
            assert!(
                renamed.is_err(),
                "{}: the rename must refuse too, got {renamed:?}",
                row.shape
            );
        } else {
            let range =
                prepared.unwrap_or_else(|| panic!("{}: prepare must answer, got null", row.shape));
            let lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } =
                range
            else {
                panic!("{}: expected a range with placeholder", row.shape);
            };
            assert_eq!(
                range,
                lsp_types::Range {
                    start: position,
                    end: position_at(
                        row.source,
                        offset_of(row.source, row.anchor.0, row.anchor.1) + row.anchor.0.len()
                    ),
                },
                "{}: the advertised range is the caret token",
                row.shape
            );
            assert_eq!(placeholder, row.anchor.0, "{}", row.shape);
            assert!(
                matches!(renamed, Ok(Some(_))),
                "{}: the rename must answer too, got {renamed:?}",
                row.shape
            );
        }
    }
}

#[test]
fn prepare_rename_answers_the_range_on_a_complete_project() {
    for row in EXPORT_SHAPES {
        let snapshot = preloaded_document_snapshot(row.source);
        let position = position_of(row.source, row.anchor.0, row.anchor.1);
        assert!(
            prepare_rename(&snapshot, PAGE_URI, position).is_some(),
            "a complete table advertises the rename again: {}",
            row.shape
        );
        assert!(matches!(
            rename(&snapshot, PAGE_URI, position, "renamed"),
            Ok(Some(_))
        ));
    }
}

#[test]
fn an_unresolvable_position_never_needs_a_complete_table() {
    let source = "export const x = 1;\nconst between = 0;\n";
    let snapshot = document_snapshot(source);
    let between = position_at(source, source.find("= 0").expect("anchor"));
    assert_eq!(rename(&snapshot, PAGE_URI, between, "renamed"), Ok(None));
    assert!(!needs_complete_table(&snapshot, PAGE_URI, between));
    assert_eq!(prepare_rename(&snapshot, PAGE_URI, between), None);
}

// ------------------------------------------------- the predicate: import edges

#[test]
fn the_predicate_requires_the_table_for_import_bindings() {
    // A resolved unaliased binding, a resolved default binding and an
    // unresolved binding all rename the *remote* declaration, so the table must
    // be complete. A resolved aliased binding anchored on its alias, and a
    // namespace binding, rename a name only this file spells: the edit is
    // decided by the binding's own spans, so the table proves nothing.
    struct ImportRow {
        page: &'static str,
        lib: &'static str,
        anchor: (&'static str, usize),
        needs_complete: bool,
        shape: &'static str,
    }
    let rows = [
        ImportRow {
            page: "import { pick } from '../lib';\nexport const first = pick(1);\n",
            lib: "export function pick(value: number) { return value; }\n",
            anchor: ("pick", 1),
            needs_complete: true,
            shape: "resolved unaliased import use",
        },
        ImportRow {
            page: "import { pick } from '../lib';\nexport const first = pick(1);\n",
            lib: "export function pick(value: number) { return value; }\n",
            anchor: ("pick", 0),
            needs_complete: true,
            shape: "resolved unaliased import specifier",
        },
        ImportRow {
            page: "import pick from '../lib';\nexport const first = pick(1);\n",
            lib: "export default function pick(value: number) { return value; }\n",
            anchor: ("pick", 1),
            needs_complete: true,
            shape: "resolved default import use",
        },
        ImportRow {
            page: "import { pick as choose } from '../lib';\nexport const first = choose(1);\n",
            lib: "export function pick(value: number) { return value; }\n",
            anchor: ("choose", 0),
            needs_complete: false,
            shape: "aliased import, anchored on the local alias",
        },
        ImportRow {
            page: "import { pick as choose } from '../lib';\nexport const first = choose(1);\n",
            lib: "export function pick(value: number) { return value; }\n",
            anchor: ("pick", 0),
            needs_complete: true,
            shape: "aliased import, anchored on the imported name",
        },
        ImportRow {
            page: "import * as grp from '../lib';\nexport const first = grp.pick(1);\n",
            lib: "export function pick(value: number) { return value; }\n",
            anchor: ("grp", 1),
            needs_complete: false,
            shape: "namespace import use (whole-module target)",
        },
        ImportRow {
            page: "import { missing } from '../nowhere';\nexport const first = missing(1);\n",
            lib: "",
            anchor: ("missing", 1),
            needs_complete: true,
            shape: "unresolved import use",
        },
        ImportRow {
            page: "import { missing as alias } from '../nowhere';\nexport const first = alias(1);\n",
            lib: "",
            anchor: ("alias", 0),
            needs_complete: true,
            shape: "unresolved aliased import, anchored on the alias",
        },
        ImportRow {
            page: "import { pick as pick } from '../lib';\nexport const first = pick(1);\n",
            lib: "export function pick(value: number) { return value; }\n",
            anchor: ("pick", 0),
            needs_complete: true,
            shape: "self-aliased import, anchored on the imported name",
        },
        ImportRow {
            page: "import { pick as pick } from '../lib';\nexport const first = pick(1);\n",
            lib: "export function pick(value: number) { return value; }\n",
            anchor: ("pick", 1),
            needs_complete: false,
            shape: "self-aliased import, anchored on the local alias",
        },
    ];
    for row in rows {
        let mut project = Project::new();
        if !row.lib.is_empty() {
            project.open("entry/src/main/ets/lib.ets", row.lib);
        }
        let page_uri = project.open("entry/src/main/ets/pages/page.ets", row.page);
        // Publish the page's closure: the closed `../lib` a row needs must be
        // an input, because the query phase does not read it on demand
        // (`R1-NO-QUERY-IO`). A closure load does not claim completeness, so the
        // "never preloaded" assertion below still pins an incomplete table.
        project.publish("entry/src/main/ets/pages/page.ets");
        let snapshot = project.snapshot();
        assert!(
            !snapshot.project_inputs_complete(),
            "the fixture never preloaded"
        );
        let position = position_of(row.page, row.anchor.0, row.anchor.1);
        assert_eq!(
            rename_requires_complete_project(&snapshot, &page_uri, position),
            row.needs_complete,
            "{}: predicate",
            row.shape
        );
        assert_eq!(
            needs_complete_table(&snapshot, &page_uri, position),
            row.needs_complete,
            "{}: refusal",
            row.shape
        );
    }
}

#[test]
fn a_self_import_needs_the_table_even_when_its_chain_stays_in_one_file() {
    // The span edge cannot see this shape: the resolved declaration, the
    // binding token and the use all live in the declaring document, so the
    // rename set never crosses a document. The import-binding edge is what
    // refuses it — a file that imports this one could still be outside the
    // table, and the rename rewrites the *exported* declaration it binds.
    const SELF: &str = concat!(
        "export function pick(v: number): number { return v; }\n",
        "import { pick } from './self';\n",
        "export const used = pick(1);\n",
    );
    let mut project = Project::new();
    let uri = project.open("entry/src/main/ets/self.ets", SELF);
    project.preload();
    let snapshot = project.snapshot();
    assert!(snapshot.project_inputs_complete());
    // The binding token of an unaliased import: `anchor_target` answers the
    // import before any same-named declaration, so this is the in-file
    // full-chain anchor.
    let at = position_of(SELF, "pick", 1);
    assert!(rename_requires_complete_project(&snapshot, &uri, at));
    let edit = renamed_edit(&snapshot, &uri, at, "choose");
    assert_eq!(
        touched_uris(&edit),
        vec![uri.clone()],
        "the whole chain is in this document"
    );
    assert_eq!(
        edits_for(&edit, &uri),
        text_edits(SELF, "pick", &[0, 1, 2], "choose")
    );

    // The same file *without* preload refuses it, even though the edit would
    // have stayed in one document: the table is what proves no other file
    // binds the export.
    let mut unproven = Project::new();
    let unproven_uri = unproven.open("entry/src/main/ets/self.ets", SELF);
    let unproven_snapshot = unproven.snapshot();
    assert!(!unproven_snapshot.project_inputs_complete());
    assert_eq!(
        refusal(&unproven_snapshot, &unproven_uri, at, "choose"),
        expected_refusal(&unproven_snapshot, "pick")
    );
}

// ------------------------------------------------------ fail closed, stay local

/// A source enumeration cut by the **directory budget** leaves the same table
/// as a budget-truncated walk: a prefix of the project. A rename that can cross
/// files must therefore be refused for the completeness reason, not answered
/// over the prefix.
///
/// Since `max_dir_entries` is a *page size*, not a per-directory
/// cut: a one-entry page size would enumerate the whole source root in pages
/// and be complete. The genuinely unrecoverable bound is `max_dirs`, which
/// stops the walk before the `pages` directory is ever listed.
#[test]
fn a_truncated_source_enumeration_refuses_a_cross_file_rename() {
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
        config_digest: "rename-truncated-enumeration".to_string(),
    });
    let mut host =
        AnalysisHost::new(project, Arc::new(SdkModel::empty())).with_load_budget(LoadBudget {
            // The source root holds `lib.ets` and the `pages` directory; a
            // one-directory budget stops after the root, so the `pages`
            // listing is never fetched and the closed importer stays outside
            // the table.
            max_dirs: 1,
            ..LoadBudget::default()
        });
    let lib_path = root.join("entry/src/main/ets/lib.ets");
    let lib_uri = project_open(&mut host, &lib_path, LIB);
    // The closed importer: written to disk, never opened, and below a
    // directory the truncated listing never reaches.
    let importer = root.join("entry/src/main/ets/pages/main.ets");
    std::fs::create_dir_all(importer.parent().expect("importer parent")).expect("create dir");
    std::fs::write(&importer, IMPORTER).expect("write importer");

    host.preload_project();
    let snapshot = host.snapshot();
    assert!(
        !snapshot.project_inputs_complete(),
        "the enumeration is a prefix of the project"
    );
    assert!(
        snapshot.input_completeness().truncated,
        "the truncated listing is the incompleteness cause"
    );

    let position = position_of(LIB, "pick", 0);
    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, position),
        "an exported declaration needs the whole table"
    );
    let error = rename(&snapshot, &lib_uri, position, "choose")
        .expect_err("a truncated project must refuse a cross-file rename");
    assert!(
        matches!(error, RenameError::IncompleteProject(_)),
        "the refusal is the completeness gate: {error:?}"
    );
    assert_eq!(
        prepare_rename(&snapshot, &lib_uri, position),
        None,
        "prepareRename fails closed on the same table"
    );
}

/// Write `path` and open it as a document on `host`, returning its URI.
fn project_open(host: &mut AnalysisHost, path: &Path, text: &str) -> String {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create dir");
    }
    std::fs::write(path, text).expect("write file");
    let uri = path_to_uri(path);
    host.open(Document::from_path(uri.clone(), path, 1, text));
    uri
}

#[test]
fn an_incomplete_project_refuses_a_rename_that_can_cross_files() {
    // The declaration file is open, the importer is on disk and closed, and no
    // preload ever enumerated the project: an edit that covers only the open
    // file would look successful and leave `IMPORTER` spelling the old name.
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let importer = project.write("entry/src/main/ets/pages/main.ets", IMPORTER);
    assert!(!project.snapshot().is_open(&path_to_uri(&importer)));
    let snapshot = project.snapshot();
    let position = position_of(LIB, "pick", 0);

    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, position),
        "an exported declaration needs the table"
    );
    assert!(needs_complete_table(&snapshot, &lib_uri, position));
    let message = refusal(&snapshot, &lib_uri, position, "choose");
    assert_eq!(message, expected_refusal(&snapshot, "pick"));
    assert_eq!(prepare_rename(&snapshot, &lib_uri, position), None);
}

#[test]
fn a_preloaded_project_rewrites_the_closed_importer() {
    // The same fixture, preloaded: the file table now holds the closed
    // importer, so the edit set must cover it — declaration group, the file's
    // own use, the import specifier and both use sites.
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let importer = project.write("entry/src/main/ets/pages/main.ets", IMPORTER);
    let importer_uri = path_to_uri(&importer);
    project.preload();
    assert!(
        !project.snapshot().is_open(&importer_uri),
        "the importer stays closed"
    );
    let snapshot = project.snapshot();
    let position = position_of(LIB, "pick", 0);

    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, position),
        "the shape needs the table even when it is complete"
    );
    let edit = renamed_edit(&snapshot, &lib_uri, position, "choose");
    let mut expected_uris = vec![lib_uri.clone(), importer_uri.clone()];
    expected_uris.sort();
    assert_eq!(touched_uris(&edit), expected_uris);
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB, "pick", &[0, 1, 2, 3], "choose"),
        "the declaring file's declaration group and its own use"
    );
    assert_eq!(
        edits_for(&edit, &importer_uri),
        text_edits(IMPORTER, "pick", &[0, 1, 2], "choose"),
        "the closed importer's specifier and both use sites"
    );
}

#[test]
fn a_closed_importer_is_invisible_until_the_project_is_preloaded() {
    // The before/after of the same request: the *only* difference between the
    // refusal and the six-edit answer is the preload, which is what makes the
    // safety gate a precondition instead of a heuristic.
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let importer = project.write("entry/src/main/ets/pages/main.ets", IMPORTER);
    let importer_uri = path_to_uri(&importer);
    let position = position_of(LIB, "pick", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete());
    assert!(
        matches!(
            rename(&before, &lib_uri, position, "choose"),
            Err(RenameError::IncompleteProject(_))
        ),
        "no edits without a proven table"
    );

    project.preload();
    let after = project.snapshot();
    assert!(after.project_inputs_complete());
    let edit = renamed_edit(&after, &lib_uri, position, "choose");
    assert_eq!(touched_uris(&edit), {
        let mut uris = vec![lib_uri, importer_uri];
        uris.sort();
        uris
    });
}

#[test]
fn an_incomplete_project_keeps_renaming_file_local_symbols() {
    // The rule degrades to *local*; it does not disable rename. A binding that
    // cannot cross files keeps its full edit set, including the use sites and
    // the declaration group.
    const LOCAL: &str = concat!(
        "function pick(value: number): string;\n",
        "function pick(value: string): string;\n",
        "function pick(value: number | string): string {\n",
        "  return String(value);\n",
        "}\n",
        "const calls = pick(1);\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LOCAL);
    let snapshot = project.snapshot();
    assert!(!snapshot.project_inputs_complete());
    let position = position_of(LOCAL, "pick", 0);
    assert!(!rename_requires_complete_project(
        &snapshot, &lib_uri, position
    ));
    assert!(!needs_complete_table(&snapshot, &lib_uri, position));
    let edit = renamed_edit(&snapshot, &lib_uri, position, "choose");
    assert_eq!(touched_uris(&edit), vec![lib_uri.clone()]);
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LOCAL, "pick", &[0, 1, 2, 3], "choose")
    );
    assert!(prepare_rename(&snapshot, &lib_uri, position).is_some());
}

#[test]
fn an_incomplete_project_keeps_renaming_a_local_alias() {
    // `import { pick as choose }`: renaming the alias rewrites a name only this
    // file spells — the imported name and the remote declaration stay — so the
    // local-alias degradation is an honest, complete answer without a table.
    let mut project = Project::new();
    project.open(
        "entry/src/main/ets/lib.ets",
        "export function pick(value: number) { return value; }\n",
    );
    const PAGE: &str =
        "import { pick as choose } from '../lib';\nexport const first = choose(1);\n";
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    // The closed `../lib` must be published for the alias to be *provably*
    // local; the query phase will not read it on demand (`R1-NO-QUERY-IO`).
    // Publishing one closure leaves the project table incomplete, which the
    // assertion below pins.
    project.publish("entry/src/main/ets/pages/page.ets");
    let snapshot = project.snapshot();
    assert!(!snapshot.project_inputs_complete());
    let position = position_of(PAGE, "choose", 0);
    assert!(!rename_requires_complete_project(
        &snapshot, &page_uri, position
    ));
    assert!(!needs_complete_table(&snapshot, &page_uri, position));
    let edit = renamed_edit(&snapshot, &page_uri, position, "select");
    assert_eq!(touched_uris(&edit), vec![page_uri.clone()]);
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "choose", &[0, 1], "select")
    );
}

#[test]
fn an_incomplete_project_refuses_an_unresolved_import_binding() {
    // The unresolved binding is the case the table's silence *creates*: a
    // complete table might resolve `./lib`, and the rename would then have to
    // rewrite the remote declaration. It fails closed instead of degrading.
    let mut project = Project::new();
    const PAGE: &str = "import { pick } from '../lib';\nexport const first = pick(1);\n";
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    let snapshot = project.snapshot();
    let position = position_of(PAGE, "pick", 1);
    assert!(rename_requires_complete_project(
        &snapshot, &page_uri, position
    ));
    assert!(needs_complete_table(&snapshot, &page_uri, position));
    assert_eq!(
        refusal(&snapshot, &page_uri, position, "choose"),
        expected_refusal(&snapshot, "pick")
    );
}

#[test]
fn a_complete_table_resolves_the_same_binding_and_renames_it() {
    // The mirror image: with the table, the binding resolves and the refusal
    // disappears — same source, same request, different state.
    let mut project = Project::new();
    let lib_uri = project.open(
        "entry/src/main/ets/lib.ets",
        "export function pick(value: number) { return value; }\n",
    );
    const PAGE: &str = "import { pick } from '../lib';\nexport const first = pick(1);\n";
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let position = position_of(PAGE, "pick", 1);
    let edit = renamed_edit(&snapshot, &page_uri, position, "choose");
    let mut expected = vec![lib_uri.clone(), page_uri.clone()];
    expected.sort();
    assert_eq!(touched_uris(&edit), expected);
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(
            "export function pick(value: number) { return value; }\n",
            "pick",
            &[0],
            "choose"
        )
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0, 1], "choose")
    );
}

#[test]
fn an_exported_symbol_never_needs_the_table_when_nothing_can_import_it() {
    // The predicate is about reachability, not about the `export` keyword: a
    // declaration the file's export surface does not carry keeps renaming.
    let mut project = Project::new();
    const LIB_TEXT: &str = "export function pick(value: number) { return value; }\nfunction helper(value: number) { return value; }\n";
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB_TEXT);
    let snapshot = project.snapshot();
    let position = position_of(LIB_TEXT, "helper", 0);
    assert!(!rename_requires_complete_project(
        &snapshot, &lib_uri, position
    ));
    assert!(!needs_complete_table(&snapshot, &lib_uri, position));
    let edit = renamed_edit(&snapshot, &lib_uri, position, "assist");
    assert_eq!(touched_uris(&edit), vec![lib_uri.clone()]);
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB_TEXT, "helper", &[0], "assist")
    );
}

#[test]
fn the_default_export_identifier_is_an_export_edge() {
    // `export default x` publishes the fixed name `default`, but a default
    // importer binds the referenced declaration and this layer renames that
    // importer's local spelling with it. The reference row is therefore an
    // export edge: an incomplete table must refuse instead of editing the
    // declaring file alone.
    const SOURCE: &str = "const x = 1;\nexport default x;\n";
    let snapshot = document_snapshot(SOURCE);
    let position = position_of(SOURCE, "x", 0);
    assert!(rename_requires_complete_project(
        &snapshot, PAGE_URI, position
    ));
    assert!(needs_complete_table(&snapshot, PAGE_URI, position));
    assert!(
        rename(&snapshot, PAGE_URI, position, "renamed").is_err(),
        "the incomplete table refuses the default reference"
    );
}

#[test]
fn the_export_assignment_identifier_is_a_measured_in_file_reference() {
    // `export = x` is the CommonJS shape: it records no export row at all, so
    // the declaration keeps renaming without a table, and the assignment's
    // reference is rewritten with it.
    const SOURCE: &str = "const x = 1;\nexport = x;\n";
    let snapshot = document_snapshot(SOURCE);
    let position = position_of(SOURCE, "x", 0);
    assert!(!rename_requires_complete_project(
        &snapshot, PAGE_URI, position
    ));
    assert!(!needs_complete_table(&snapshot, PAGE_URI, position));
    let edit = renamed_edit(&snapshot, PAGE_URI, position, "renamed");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SOURCE, "x", &[0, 1], "renamed"),
        "both the declaration and the `export =` reference"
    );
}

#[test]
fn name_validation_still_reports_invalid_params_semantics() {
    // The completeness refusal is a different error from the name check: a
    // malformed request keeps answering `InvalidRename` (mapped to
    // `InvalidParams`), whatever the table says.
    let snapshot = document_snapshot("export const x = 1;\n");
    let position = position_of("export const x = 1;\n", "x", 0);
    assert_eq!(
        rename(&snapshot, PAGE_URI, position, "1bad"),
        Err(RenameError::Invalid(InvalidRename(
            "'1bad' is not a valid ArkTS identifier".to_string()
        )))
    );
    assert_eq!(
        rename(&snapshot, PAGE_URI, position, "class"),
        Err(RenameError::Invalid(InvalidRename(
            "'class' is a reserved word and cannot be used as a name".to_string()
        )))
    );
    // The same position with a valid name is the table's fault.
    assert!(matches!(
        rename(&snapshot, PAGE_URI, position, "chosen"),
        Err(RenameError::IncompleteProject(_))
    ));
    // A caret on a reserved word is a request error, not a table refusal, even
    // on an incomplete table.
    let keyword = position_of("export const x = 1;\n", "export", 0);
    assert!(matches!(
        rename(&snapshot, PAGE_URI, keyword, "chosen"),
        Err(RenameError::Invalid(_))
    ));
}

// --------------------------------------------------------------- the protocol

/// A project on disk for the real server path: a manifest-discoverable
/// HarmonyOS module (the server fixture shape).
struct ServerFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    lib: PathBuf,
    importer: PathBuf,
    /// A third source file that is never opened.
    broken: PathBuf,
    io: Arc<MemLoaderIo>,
}

const SERVER_LIB: &str = "export function pick(value: number) { return value; }\n";
const SERVER_IMPORTER: &str = "import { pick } from '../lib';\nexport const first = pick(1);\n";
const SERVER_BROKEN: &str = "export const broken = 1;\n";

fn server_fixture() -> ServerFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n",
    )
    .expect("module manifest");
    let lib = ets.join("lib.ets");
    let importer = ets.join("pages/main.ets");
    let broken = ets.join("broken.ets");
    std::fs::write(&lib, SERVER_LIB).expect("lib");
    std::fs::write(&importer, SERVER_IMPORTER).expect("importer");
    std::fs::write(&broken, SERVER_BROKEN).expect("broken");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&lib, SERVER_LIB)
        .add_file(&importer, SERVER_IMPORTER)
        .add_file(&broken, SERVER_BROKEN);
    ServerFixture {
        _temp: temp,
        root,
        lib,
        importer,
        broken,
        io,
    }
}

// divergence: the fixture owns the project layout (root/sdk/cache), so this
// adapter builds the `ServerConfig` the shared `spawn_server_with_io` takes;
// the local name and signature are kept because every call site passes a
// `ServerFixture`.
fn spawn_server(
    fixture: &ServerFixture,
    io: Arc<dyn LoaderIo>,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    spawn_server_with_io(server_config(fixture), io)
}

/// The `ServerConfig` a fixture's project layout implies.
fn server_config(fixture: &ServerFixture) -> ServerConfig {
    ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    )
}

fn initialize(connection: &Connection, workspace: &Path) {
    connection
        .sender
        .send(request(
            1,
            "initialize",
            lsp_types::InitializeParams {
                process_id: None,
                capabilities: lsp_types::ClientCapabilities::default(),
                workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                    uri: path_to_uri(workspace).parse().expect("uri"),
                    name: "rename-closure-safety".to_string(),
                }]),
                ..lsp_types::InitializeParams::default()
            },
        ))
        .unwrap();
    receive_response(connection, 1);
    connection
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .unwrap();
}

fn shutdown(connection: &Connection) {
    connection
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    receive_response(connection, 90);
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
}

#[test]
fn the_server_rewrites_a_closed_importer_after_preloading() {
    let fixture = server_fixture();
    let (client, handle) = spawn_server(&fixture, fixture.io.clone());
    initialize(&client, &fixture.root);
    // `initialize` preloaded the project: both readable sources are inputs.
    did_open(&client, &fixture.lib, SERVER_LIB);

    let position = position_of(SERVER_LIB, "pick", 0);
    client
        .sender
        .send(rename_request(2, &fixture.lib, position, "choose"))
        .unwrap();
    let result = receive_response(&client, 2)
        .response_result
        .expect("the preloaded project answers with an edit");
    let edit: lsp_types::WorkspaceEdit = serde_json::from_value(result).expect("workspace edit");

    let lib_uri = path_to_uri(&fixture.lib);
    let importer_uri = path_to_uri(&fixture.importer);
    let mut expected = vec![lib_uri.clone(), importer_uri.clone()];
    expected.sort();
    assert_eq!(touched_uris(&edit), expected);
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(SERVER_LIB, "pick", &[0], "choose")
    );
    assert_eq!(
        edits_for(&edit, &importer_uri),
        text_edits(SERVER_IMPORTER, "pick", &[0, 1], "choose"),
        "the closed importer is rewritten through the protocol"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn the_server_refuses_an_incomplete_project_with_request_failed() {
    // One source target cannot be read, so the preload reports a failure and
    // the table is not complete. The real server path must answer an error
    // response — not `null`, not a partial edit.
    let fixture = server_fixture();
    fixture.io.fail(&fixture.broken, "permission denied");
    let (client, handle) = spawn_server(&fixture, fixture.io.clone());
    initialize(&client, &fixture.root);
    did_open(&client, &fixture.lib, SERVER_LIB);

    let position = position_of(SERVER_LIB, "pick", 0);
    client
        .sender
        .send(prepare_rename_request(2, &fixture.lib, position))
        .unwrap();
    let prepared = receive_response(&client, 2);
    assert_eq!(
        prepared
            .response_result
            .expect("prepareRename always answers"),
        serde_json::Value::Null,
        "prepareRename refuses exactly what rename refuses"
    );

    client
        .sender
        .send(rename_request(3, &fixture.lib, position, "choose"))
        .unwrap();
    let response = receive_response(&client, 3);
    let raw = serde_json::to_value(&response).expect("serialize the response");
    let error = response
        .response_result
        .expect_err("an incomplete project answers an error, never an edit");
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::RequestFailed as i32,
        "a well-formed request this snapshot cannot answer is RequestFailed"
    );
    assert_ne!(error.code, lsp_server::ErrorCode::InvalidParams as i32);
    assert!(
        raw.get("result").is_none() && !contains_edit_payload(&raw),
        "no edit payload may survive a refusal: {raw}"
    );
    assert_eq!(
        error.message,
        "cannot rename 'pick': the project file table is incomplete (2 of 3 check targets loaded, 1 path(s) could not be read), so an importer in a file outside it cannot be proven to be included in the edit; rename is limited to symbols that cannot cross files until the project is preloaded",
        "the message names the incomplete table and the counts the preload reported"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn the_server_still_renames_a_file_local_symbol_without_a_complete_table() {
    // The local degradation over the protocol: the same incomplete project
    // answers a normal WorkspaceEdit for a symbol that cannot cross files.
    let fixture = server_fixture();
    fixture.io.fail(&fixture.broken, "permission denied");
    let (client, handle) = spawn_server(&fixture, fixture.io.clone());
    initialize(&client, &fixture.root);

    const LOCAL: &str = "function local(value: number) { return value; }\nconst used = local(1);\n";
    let local = fixture.root.join("entry/src/main/ets/local.ets");
    did_open(&client, &local, LOCAL);
    let position = position_of(LOCAL, "local", 0);
    client
        .sender
        .send(prepare_rename_request(2, &local, position))
        .unwrap();
    let prepared = receive_response(&client, 2)
        .response_result
        .expect("prepareRename answers with a range");
    assert_ne!(prepared, serde_json::Value::Null);

    client
        .sender
        .send(rename_request(3, &local, position, "renamed"))
        .unwrap();
    let result = receive_response(&client, 3)
        .response_result
        .expect("an in-file rename still answers");
    let edit: lsp_types::WorkspaceEdit = serde_json::from_value(result).expect("workspace edit");
    assert_eq!(
        edits_for(&edit, &path_to_uri(&local)),
        text_edits(LOCAL, "local", &[0, 1], "renamed")
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ---------------------------------------------------------------------------
// Whole-module targets: `import * as ns` and `export * as ns`
// ---------------------------------------------------------------------------
//
// A module-scope export reached through a whole-module target (`ns.pick`) is no
// import binding and no re-export row, so the import/export enumeration cannot
// see the use. It is enumerated by the shared qualified-member reader instead,
// and `export * as ns from './lib'` reaches the same module target as
// `import * as ns from './lib'` through `resolve_export` — one identity rule,
// two spellings.

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`, module-target half, ).
/// `export * as ns from './lib'` resolves to the **re-exported module** exactly
/// as `import * as ns from './lib'` does, so the module-scope export reached as
/// `ns.pick(1)` is enumerated and a complete table rewrites the closed
/// importer. The importer spells `pick` after the namespace alias and never as
/// an import binding, so the import/export enumeration alone would leave it
/// stale — the partial edit the former residual
/// `a_module_reexported_as_a_namespace_still_leaves_its_qualified_use_behind`
/// pinned.
#[test]
fn a_module_reexported_as_a_namespace_rewrites_its_qualified_use() {
    const BARREL: &str = "export * as ns from './lib';\n";
    const NS_IMPORTER: &str = "import { ns } from '../barrel';\nexport const v = ns.pick(1);\n";
    let mut project = Project::new();
    let lib_text = "export function pick(value: number) { return value; }\n";
    let lib_uri = project.open("entry/src/main/ets/lib.ets", lib_text);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", NS_IMPORTER);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(
        &snapshot,
        &lib_uri,
        position_of(lib_text, "pick", 0),
        "renamed",
    );
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the declaring file and the closed importer's `ns.pick(1)`"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(NS_IMPORTER, "pick", &[0], "renamed"),
        "the qualified use is rewritten; the namespace alias `ns` is not"
    );

    // The importing file's own caret anchors the same declaration through the
    // whole-module target, so the answer agrees with the declaration's caret.
    let edit = renamed_edit(
        &snapshot,
        &page_uri,
        position_of(NS_IMPORTER, "pick", 0),
        "renamed",
    );
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the qualified use's own caret reaches the declaration and its own file"
    );
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(lib_text, "pick", &[0], "renamed"),
        "the declaration is rewritten from the use caret"
    );
}

/// The two spellings of a whole-module target agree: `import * as ns from
/// './lib'` and `export * as ns from './lib'` reach the same module, so the same
/// qualified use is rewritten through either, and only the alias token's own
/// file differs.
#[test]
fn an_imported_module_target_rewrites_the_same_qualified_use() {
    const DIRECT: &str = "import * as ns from '../lib';\nexport const v = ns.pick(1);\n";
    const RE_EXPORTED: &str = "import { ns } from '../barrel';\nexport const v = ns.pick(1);\n";
    let mut project = Project::new();
    let lib_text = "export function pick(value: number) { return value; }\n";
    let lib_uri = project.open("entry/src/main/ets/lib.ets", lib_text);
    project.open(
        "entry/src/main/ets/barrel.ets",
        "export * as ns from './lib';\n",
    );
    let direct = project.write("entry/src/main/ets/pages/direct.ets", DIRECT);
    let direct_uri = path_to_uri(&direct);
    let re_exported = project.write("entry/src/main/ets/pages/reexported.ets", RE_EXPORTED);
    let re_exported_uri = path_to_uri(&re_exported);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(
        &snapshot,
        &lib_uri,
        position_of(lib_text, "pick", 0),
        "renamed",
    );
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), direct_uri.clone(), re_exported_uri.clone()];
            uris.sort();
            uris
        },
        "one declaration, two whole-module spellings, both rewritten"
    );
    for (uri, source) in [(&direct_uri, DIRECT), (&re_exported_uri, RE_EXPORTED)] {
        assert_eq!(
            edits_for(&edit, uri),
            text_edits(source, "pick", &[0], "renamed"),
            "{uri}: the qualified use"
        );
    }
}

/// `export { N as ns }` is **not** the module-target shape: the named clause
/// re-exports the namespace declaration `N` under the alias `ns`, so `ns.v` is
/// a member of an imported **container**, resolved by the shared
/// namespace-member reader in the container spelling — not by a whole-module
/// target. Pinned beside the `export * as ns` tests so the two semantics stay
/// distinct: only the star form makes the qualifier a module.
#[test]
fn a_named_namespace_reexport_is_not_a_module_target() {
    const LIB: &str = "export namespace N { export const v = 1; }\n";
    const RE_EXPORT: &str = "export { N as ns } from './lib';\n";
    const FORWARD: &str = "import { N } from './lib';\nexport { N as ns };\n";
    const PAGE: &str = "import { ns } from '../barrel';\nexport const u = ns.v;\n";
    for (label, barrel) in [
        ("a re-export clause", RE_EXPORT),
        ("an import-forwarded clause", FORWARD),
    ] {
        let mut project = Project::new();
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.open("entry/src/main/ets/barrel.ets", barrel);
        let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
        let page_uri = path_to_uri(&page);
        project.preload();
        let snapshot = project.snapshot();
        let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "v", 0), "renamed");
        assert_eq!(
            touched_uris(&edit),
            {
                let mut uris = vec![lib_uri.clone(), page_uri.clone()];
                uris.sort();
                uris
            },
            "{label}: the declaration and the container member's qualified use \
             (`N` keeps its exported alias)"
        );
        assert_eq!(
            edits_for(&edit, &page_uri),
            text_edits(PAGE, "v", &[0], "renamed"),
            "{label}: the qualified member, not the namespace alias"
        );
    }
}

/// A nested re-export still reaches the same module target: `mid` forwards
/// `./lib` with a fallthrough `export *`, and the barrel re-exports `mid` as a
/// namespace, so `ns.pick(1)` resolves hop by hop to the declaration in `lib`
/// and the whole closure is rewritten.
#[test]
fn a_nested_module_reexport_rewrites_its_qualified_use() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const MID: &str = "export * from './lib';\n";
    const BARREL: &str = "export * as ns from './mid';\n";
    const PAGE: &str = "import { ns } from '../barrel';\nexport const v = ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/mid.ets", MID);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the declaration and the far qualified use; the forwarding files name no `pick`"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "the qualified use, resolved through the nested re-export"
    );
}

/// A re-export cycle beside the route does not stop the enumeration: `a`
/// re-exports `lib` as `ns` and `b` as `loop`, and `b` re-exports `a`, so the
/// module graph is cyclic while `ns.pick(1)` still resolves to `lib`. The rename
/// terminates and rewrites the far use — the resolution chain's path guard is
/// what keeps the walk finite, and the cycle is not on this member's route.
#[test]
fn a_reexport_cycle_does_not_hide_the_qualified_use() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const A: &str = "export * as ns from './lib';\nexport * as loop from './b';\n";
    const B: &str = "export * as back from './a';\n";
    const PAGE: &str = "import { ns } from '../a';\nexport const v = ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/a.ets", A);
    project.open("entry/src/main/ets/b.ets", B);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the cycle terminates and the qualified use is still rewritten"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed")
    );
}

/// A three-name chain through a whole-module target (`ns.sub.pick`) is not
/// enumerated — only a chain's head is resolved — so the closure cannot be
/// proven and the rename must refuse. The assertion is that **no edit is
/// returned**: a declaring-file-only `WorkspaceEdit` is exactly the partial
/// rename the repository forbids, so the shape-level refusal is the only
/// acceptable answer.
#[test]
fn an_unprovable_deeper_qualified_chain_refuses_instead_of_a_partial_edit() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const PAGE: &str = "import * as ns from '../lib';\nexport const v = ns.sub.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.write("entry/src/main/ets/pages/page.ets", PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let at = position_of(LIB, "pick", 0);
    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, at),
        "the access may name this member, so the closure needs the whole table"
    );
    let message = refusal(&snapshot, &lib_uri, at, "renamed");
    assert!(
        message.contains("cannot be resolved to this member"),
        "the refusal names the unprovable access: {message}"
    );
    assert!(message.contains("page.ets"), "and its location: {message}");
}

/// The module-target qualified use refuses while the file table is incomplete:
/// the declaration is export-reachable, so the predicate demands the whole
/// project, and the request path answers the readable incomplete-project
/// refusal instead of the declaring file alone.
#[test]
fn a_module_target_qualified_use_refuses_while_the_table_is_incomplete() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\n";
    const PAGE: &str = "import { ns } from '../barrel';\nexport const v = ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let before = project.snapshot();
    assert!(
        !before.project_inputs_complete(),
        "the fixture never preloaded"
    );
    let at = position_of(LIB, "pick", 0);
    assert!(
        rename_requires_complete_project(&before, &lib_uri, at),
        "the export edge reaches a file outside the unpublished table"
    );
    let message = refusal(&before, &lib_uri, at, "renamed");
    assert!(
        message.contains("incomplete"),
        "the refusal says the table is incomplete: {message}"
    );
}

// ---------------------------------------------------------------------------
// Transitive module-target reachability: barrel-aliased deep chains
// ---------------------------------------------------------------------------
//
//  closed the **direct** whole-module target (`ns.pick`). A chain whose head
// is a module that re-exports the declaring module under a namespace alias
// (`barrel` does `export * as ns from './lib'`, the page writes
// `import * as M from './barrel'; M.ns.pick(1)`) was left *silent*: the use was
// neither enumerated (only a chain's head was resolved) nor refused, so a
// "complete" rename answered the declaring file alone — the partial edit this
// repository forbids. The shared reader now follows whole-module re-export hops
// transitively, under a deterministic hop budget, and refuses whenever it
// cannot prove the member; either way the answer is the whole closure or a
// readable refusal, never a prefix.

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`, transitive half, ).
/// The barrel publishes the declaring module under the namespace alias `ns`,
/// and the page reaches it through a whole-module import of the barrel, so the
/// use spells two qualifiers (`M.ns.pick`). The shared reader follows `ns` to
/// the declaring module, enumerates the use, and the declaring caret rewrites
/// both files — the shape the former silent residual left stale.
#[test]
fn a_barrel_aliased_deep_qualified_chain_is_rewritten() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\n";
    const PAGE: &str = "import * as M from '../barrel';\nexport const v = M.ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    let at = position_of(LIB, "pick", 0);
    // The incomplete table refuses rather than answer the declaring file alone:
    // the deep use may live in the closed importer the table cannot prove.
    let before = project.snapshot();
    assert!(
        !before.project_inputs_complete(),
        "the fixture never preloaded"
    );
    assert_refused_without_table(&before, &lib_uri, at, "pick", "renamed");
    project.preload();
    let snapshot = project.snapshot();
    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, at),
        "the declaration is export-reachable, so its closure needs the table"
    );
    let edit = renamed_edit(&snapshot, &lib_uri, at, "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the declaring file and the deep qualified use, never the declaring file alone"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "`M.ns.pick` is rewritten; the qualifiers `M` and `ns` keep their names"
    );
}

/// The transitive walk follows whole-module hops however the intermediate
/// barrels spell them: `mid` re-exports `lib` under `deep`, `barrel` forwards
/// `mid` with a fallthrough `export *`, and the page names the whole path as
/// `M.deep.pick`.
#[test]
fn a_multi_level_barrel_alias_chain_is_rewritten() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const MID: &str = "export * as deep from './lib';\n";
    const BARREL: &str = "export * from './mid';\n";
    const PAGE: &str = "import * as M from '../barrel';\nexport const v = M.deep.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/mid.ets", MID);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the declaration and the use, resolved through the fallthrough re-export"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "`M.deep.pick` is the qualified use"
    );
}

/// The same transitive reachability through a **named** binding of the
/// re-exported alias: `import { ns } from '../barrel'` binds the module target
/// `ns`, and the page still spells the deep chain `ns.deep.pick`.
#[test]
fn a_named_binding_of_a_deep_module_target_is_rewritten() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const MID: &str = "export * as deep from './lib';\n";
    const BARREL: &str = "export * as ns from './mid';\n";
    const PAGE: &str = "import { ns } from '../barrel';\nexport const v = ns.deep.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/mid.ets", MID);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the named binding of `ns` is a module target the walk still follows"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "`ns.deep.pick` is the qualified use"
    );
}

/// A **self-referential** barrel (`export * as self from './barrel'`) makes the
/// module graph cyclic on the chain itself; a chain is finite, so the walk
/// terminates and still rewrites the far use.
#[test]
fn a_self_referential_barrel_alias_chain_is_rewritten() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\nexport * as self from './barrel';\n";
    const PAGE: &str = "import * as M from '../barrel';\nexport const v = M.self.ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the self-cycle terminates and the far use is still rewritten"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "`M.self.ns.pick` is the qualified use"
    );
}

/// A **mutual** re-export cycle on the route terminates the same way: `a`
/// aliases `lib` as `ns` and `b` as `loop`, `b` aliases `a` as `back`, and the
/// page walks `M.loop.back.ns.pick`.
#[test]
fn a_mutual_barrel_cycle_on_the_route_is_rewritten() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const A: &str = "export * as ns from './lib';\nexport * as loop from './b';\n";
    const B: &str = "export * as back from './a';\n";
    const PAGE: &str = "import * as M from '../a';\nexport const v = M.loop.back.ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/a.ets", A);
    project.open("entry/src/main/ets/b.ets", B);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the cycle on the route terminates and the far use is rewritten"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "`M.loop.back.ns.pick` is the qualified use"
    );
}

/// Same-name shadowing: two sibling modules publish a same-named declaration
/// and the barrel aliases both as whole modules. Each rename follows its own
/// module target and never rewrites the other's use.
#[test]
fn a_same_named_declaration_in_a_sibling_module_is_not_rewritten() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const SHADOW: &str = "export function pick(value: string) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\nexport * as other from './shadow';\n";
    const PAGE: &str = "import * as M from '../barrel';\n\
                        export const a = M.ns.pick(1);\n\
                        export const b = M.other.pick('x');\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let shadow_uri = project.open("entry/src/main/ets/shadow.ets", SHADOW);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the `lib` rename covers `M.ns.pick` and never the sibling's file"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "only `M.ns.pick` is the `lib` declaration's use"
    );

    let edit = renamed_edit(
        &snapshot,
        &shadow_uri,
        position_of(SHADOW, "pick", 0),
        "renamed",
    );
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![shadow_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the `shadow` rename covers `M.other.pick` alone"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "pick", &[1], "renamed"),
        "only `M.other.pick` is the `shadow` declaration's use"
    );
}

/// A chain past the reader's deterministic hop budget is **refused**, not
/// silently dropped: the declaring file must never come back alone. The
/// reader's budget is 16 whole-module hops; the fixture is longer than any
/// budget this reader may reasonably carry, so the test fails loudly if the
/// budget is ever raised past it without revisiting this shape.
#[test]
fn a_chain_past_the_hop_budget_refuses_instead_of_a_partial_edit() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const HOPS: usize = 40;
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let mut chain = String::new();
    for hop in 0..HOPS {
        let next = if hop + 1 == HOPS {
            "./lib".to_string()
        } else {
            format!("./m{:02}", hop + 1)
        };
        let alias = format!("n{:02}", hop + 1);
        project.open(
            &format!("entry/src/main/ets/m{:02}.ets", hop),
            &format!("export * as {alias} from '{next}';\n"),
        );
        chain.push('.');
        chain.push_str(&alias);
    }
    let page_text = format!("import * as M from '../m00';\nexport const v = M{chain}.pick(1);\n");
    project.write("entry/src/main/ets/pages/page.ets", &page_text);
    project.preload();
    let snapshot = project.snapshot();
    let at = position_of(LIB, "pick", 0);
    let message = refusal(&snapshot, &lib_uri, at, "renamed");
    assert!(
        message.contains("cannot be resolved to this member"),
        "the truncated walk refuses by shape: {message}"
    );
    assert!(
        message.contains("page.ets"),
        "and names the location: {message}"
    );
}

/// The rule exists to keep: a same-named qualified use the reader cannot
/// prove is **refused**, never answered with an edit that leaves it stale. Each
/// shape below spells `pick` in a chain that reaches — or may reach — the
/// declaring module; an `Ok` answer must cover the page, an unprovable one must
/// refuse. A declaring-file-only `WorkspaceEdit` is exactly the partial rename
/// the repository forbids, so the assertion is that one never appears.
#[test]
fn a_deep_qualified_chain_never_yields_a_partial_edit() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\n";
    let shapes = [
        (
            "provable barrel alias",
            "import * as M from '../barrel';\nexport const v = M.ns.pick(1);\n",
            true,
        ),
        (
            "barrel alias with an unresolvable segment",
            "import * as M from '../barrel';\nexport const v = M.ns.sub.pick(1);\n",
            false,
        ),
        (
            "direct whole-module alias with an unresolvable segment",
            "import * as ns from '../lib';\nexport const v = ns.sub.pick(1);\n",
            false,
        ),
    ];
    for (label, page_text, provable) in shapes {
        let mut project = Project::new();
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.open("entry/src/main/ets/barrel.ets", BARREL);
        let page = project.write("entry/src/main/ets/pages/page.ets", page_text);
        let page_uri = path_to_uri(&page);
        project.preload();
        let snapshot = project.snapshot();
        let at = position_of(LIB, "pick", 0);
        match rename(&snapshot, &lib_uri, at, "renamed") {
            Ok(Some(edit)) => {
                assert!(
                    provable,
                    "{label}: an unprovable chain must refuse, got {edit:?}"
                );
                assert!(
                    touched_uris(&edit).contains(&page_uri),
                    "{label}: a partial edit leaves the page's use stale: {edit:?}"
                );
            }
            Ok(None) => panic!("{label}: the rename must not answer no anchor"),
            Err(RenameError::IncompleteProject(IncompleteProject(message))) => {
                assert!(
                    !provable,
                    "{label}: the provable chain must be rewritten: {message}"
                );
                assert!(
                    message.contains("cannot be resolved to this member"),
                    "{label}: the refusal must be the shape's: {message}"
                );
            }
            Err(other) => panic!("{label}: unexpected refusal {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// The **use-site** caret of a deep qualified chain
// ---------------------------------------------------------------------------
//
//  made the **declaration** caret rewrite the far use `M.ns.pick`. The use's
// own caret was still silent: `anchor.rs::imported_qualified_member` read only a
// chain's head, so `rename` at `pick` of `M.ns.pick` answered `Ok(None)` — a
// "nothing to rename here" the declaration side flatly contradicts. The caret
// reader now asks the same `qualified_chain_outcome` the enumeration does, so
// the two entry points answer one set or a readable refusal, never a prefix and
// never a silent miss.

/// The two answers of one rename: the files it touches and, per file, the edits
/// it carries. Two anchors that resolve to the same symbol must agree on both.
fn rename_answers(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> (Vec<String>, BTreeMap<String, Vec<lsp_types::TextEdit>>) {
    let edit = renamed_edit(snapshot, uri, position, new_name);
    let uris = touched_uris(&edit);
    let mut edits = BTreeMap::new();
    for touched in &uris {
        edits.insert(touched.clone(), edits_for(&edit, touched));
    }
    (uris, edits)
}

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`, use-site half, ). The
/// use-site caret of the barrel-aliased deep chain resolves to the declaring
/// declaration, so `prepareRename` and `rename` answer the **same set** the
/// declaration caret does — and `rename` is explicitly not the silent `Ok(None)`
/// this issue is about.
#[test]
fn a_deep_qualified_use_caret_anchors_the_declaration_and_never_answers_null() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\n";
    const PAGE: &str = "import * as M from '../barrel';\nexport const v = M.ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let use_caret = position_of(PAGE, "pick", 0);
    // The explicit pin: the use-site caret resolves; it is not `Ok(None)`.
    match rename(&snapshot, &page_uri, use_caret, "renamed") {
        Ok(Some(_)) => {}
        Ok(None) => panic!("the use-site caret of `M.ns.pick` must anchor the declaration"),
        Err(error) => panic!("the provable chain must rename, got {error:?}"),
    }
    assert!(
        prepare_rename(&snapshot, &page_uri, use_caret).is_some(),
        "prepareRename advertises a use the request can rename"
    );

    let (use_uris, use_edits) = rename_answers(&snapshot, &page_uri, use_caret, "renamed");
    let (declared_uris, declared_edits) =
        rename_answers(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(
        use_uris, declared_uris,
        "the use-site caret and the declaration caret cover the same files"
    );
    assert_eq!(use_edits, declared_edits, "and the same per-file edits");
    assert_eq!(
        edits_for(
            &renamed_edit(&snapshot, &page_uri, use_caret, "renamed"),
            &page_uri
        ),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "the use's `pick` is rewritten; the qualifiers `M` and `ns` keep their names"
    );
    assert_eq!(
        edits_for(
            &renamed_edit(&snapshot, &page_uri, use_caret, "renamed"),
            &lib_uri
        ),
        text_edits(LIB, "pick", &[0], "renamed"),
        "the declaration is rewritten from the use caret"
    );
}

/// A chain through **multi-level barrels** anchors the same declaration from the
/// use-site caret: `mid` aliases `lib` as `deep`, `barrel` forwards `mid` with a
/// fallthrough `export *`, and `M.deep.pick` still resolves hop by hop.
#[test]
fn a_multi_level_barrel_use_caret_anchors_the_declaration() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const MID: &str = "export * as deep from './lib';\n";
    const BARREL: &str = "export * from './mid';\n";
    const PAGE: &str = "import * as M from '../barrel';\nexport const v = M.deep.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/mid.ets", MID);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let (use_uris, use_edits) = rename_answers(
        &snapshot,
        &page_uri,
        position_of(PAGE, "pick", 0),
        "renamed",
    );
    let (declared_uris, declared_edits) =
        rename_answers(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(use_uris, declared_uris, "the use caret covers the closure");
    assert_eq!(
        use_edits, declared_edits,
        "with the declaration caret's edits"
    );
    assert_eq!(
        edits_for(
            &renamed_edit(
                &snapshot,
                &page_uri,
                position_of(PAGE, "pick", 0),
                "renamed"
            ),
            &page_uri
        ),
        text_edits(PAGE, "pick", &[0], "renamed"),
        "`M.deep.pick` is the qualified use"
    );
}

/// A **self-referential** barrel (`export * as self from './barrel'`) puts a
/// cycle on the chain itself; the caret's walk is finite and still anchors the
/// far declaration.
#[test]
fn a_self_referential_barrel_use_caret_anchors_the_declaration() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\nexport * as self from './barrel';\n";
    const PAGE: &str = "import * as M from '../barrel';\nexport const v = M.self.ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let (use_uris, use_edits) = rename_answers(
        &snapshot,
        &page_uri,
        position_of(PAGE, "pick", 0),
        "renamed",
    );
    let (declared_uris, _) =
        rename_answers(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(use_uris, declared_uris, "the self-cycle terminates");
    assert_eq!(
        use_edits.get(&page_uri),
        Some(&text_edits(PAGE, "pick", &[0], "renamed")),
        "`M.self.ns.pick` is the qualified use"
    );
}

/// A **mutual** re-export cycle on the route terminates the same way: `a`
/// aliases `lib` as `ns` and `b` as `loop`, `b` aliases `a` as `back`, and the
/// use-site caret of `M.loop.back.ns.pick` anchors `lib`'s declaration.
#[test]
fn a_mutual_barrel_cycle_use_caret_anchors_the_declaration() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const A: &str = "export * as ns from './lib';\nexport * as loop from './b';\n";
    const B: &str = "export * as back from './a';\n";
    const PAGE: &str = "import * as M from '../a';\nexport const v = M.loop.back.ns.pick(1);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/a.ets", A);
    project.open("entry/src/main/ets/b.ets", B);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let (use_uris, use_edits) = rename_answers(
        &snapshot,
        &page_uri,
        position_of(PAGE, "pick", 0),
        "renamed",
    );
    let (declared_uris, _) =
        rename_answers(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(use_uris, declared_uris, "the cycle on the route terminates");
    assert_eq!(
        use_edits.get(&page_uri),
        Some(&text_edits(PAGE, "pick", &[0], "renamed")),
        "`M.loop.back.ns.pick` is the qualified use"
    );
}

/// Same-name shadowing resolves to **each** module's own declaration from the
/// use-site caret: `M.ns.pick` is `lib`'s, `M.other.pick` is `shadow`'s, and
/// neither caret ever answers the other's edit set.
#[test]
fn a_same_named_sibling_use_caret_anchors_its_own_module() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const SHADOW: &str = "export function pick(value: string) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\nexport * as other from './shadow';\n";
    const PAGE: &str = "import * as M from '../barrel';\n\
                        export const a = M.ns.pick(1);\n\
                        export const b = M.other.pick('x');\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let shadow_uri = project.open("entry/src/main/ets/shadow.ets", SHADOW);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let (lib_uris, lib_edits) = rename_answers(
        &snapshot,
        &page_uri,
        position_of(PAGE, "pick", 0),
        "renamed",
    );
    assert_eq!(
        lib_uris,
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "`M.ns.pick` anchors `lib` alone"
    );
    assert_eq!(
        lib_edits.get(&page_uri),
        Some(&text_edits(PAGE, "pick", &[0], "renamed")),
        "and rewrites occurrence 0"
    );

    let (shadow_uris, shadow_edits) = rename_answers(
        &snapshot,
        &page_uri,
        position_of(PAGE, "pick", 1),
        "renamed",
    );
    assert_eq!(
        shadow_uris,
        {
            let mut uris = vec![shadow_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "`M.other.pick` anchors `shadow` alone"
    );
    assert_eq!(
        shadow_edits.get(&page_uri),
        Some(&text_edits(PAGE, "pick", &[1], "renamed")),
        "and rewrites occurrence 1"
    );
}

/// A chain past the reader's deterministic hop budget cannot be proven from the
/// **use-site caret** either: the caret answers the shape's readable refusal,
/// not the silent `Ok(None)` and not a partial edit. The fixture outruns any
/// budget this reader may reasonably carry, so the test fails loudly if the
/// budget is raised past it without revisiting the shape.
#[test]
fn a_chain_past_the_hop_budget_use_caret_refuses_instead_of_null() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const HOPS: usize = 40;
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let mut chain = String::new();
    for hop in 0..HOPS {
        let next = if hop + 1 == HOPS {
            "./lib".to_string()
        } else {
            format!("./m{:02}", hop + 1)
        };
        let alias = format!("n{:02}", hop + 1);
        project.open(
            &format!("entry/src/main/ets/m{:02}.ets", hop),
            &format!("export * as {alias} from '{next}';\n"),
        );
        chain.push('.');
        chain.push_str(&alias);
    }
    let page_text = format!("import * as M from '../m00';\nexport const v = M{chain}.pick(1);\n");
    let page = project.write("entry/src/main/ets/pages/page.ets", &page_text);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let at = position_of(&page_text, "pick", 0);
    assert_eq!(
        prepare_rename(&snapshot, &page_uri, at),
        None,
        "the truncated chain is not advertised"
    );
    let message = refusal(&snapshot, &page_uri, at, "renamed");
    assert!(
        message.contains("cannot be resolved to this member"),
        "the truncated walk refuses by shape from the use caret: {message}"
    );
    assert!(
        message.contains("page.ets"),
        "and names the use's own location: {message}"
    );
}

/// The dangerous half of the same rule: an unprovable chain whose historical
/// bare-name fallback would bind a **same-named local**. The refusal is asked
/// before the caret resolves, so `pick` of `M.ns.missing.pick` refuses instead
/// of renaming the unrelated `const pick`.
#[test]
fn a_same_named_local_at_an_unprovable_use_caret_is_never_renamed() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\n";
    const PAGE: &str = "import * as M from '../barrel';\n\
                        const pick = 1;\n\
                        export const v = M.ns.missing.pick(1);\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let at = position_of(PAGE, "pick", 1);
    assert_eq!(
        prepare_rename(&snapshot, &page_uri, at),
        None,
        "the chain cannot be proven, so no rename is advertised"
    );
    let message = refusal(&snapshot, &page_uri, at, "renamed");
    assert!(
        message.contains("cannot be resolved to this member"),
        "the unprovable chain refuses by shape: {message}"
    );
    assert!(
        message.contains("page.ets"),
        "and names the chain's own location: {message}"
    );
}

/// The `` **container hop** from the use-site caret: `M.NS.pick` reaches the
/// declaring module `lib` through the module alias `NS`, but `pick` is a member
/// of `lib`'s namespace, not a module export, so the chain is one this reader
/// owns and cannot resolve. The caret refuses in words — the same answer the
/// declaration side gives — instead of falling back to a same-named binding.
#[test]
fn a_container_hop_use_caret_refuses_instead_of_null() {
    const LIB: &str =
        "export namespace NS { export function pick(value: number) { return value; } }\n";
    const BARREL: &str = "export * as NS from './lib';\n";
    const PAGE: &str = "import * as M from '../barrel';\nexport const v = M.NS.pick(1);\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let at = position_of(PAGE, "pick", 0);
    assert_eq!(
        prepare_rename(&snapshot, &page_uri, at),
        None,
        "the container hop is not advertised"
    );
    let message = refusal(&snapshot, &page_uri, at, "renamed");
    assert!(
        message.contains("cannot be resolved to this member"),
        "the container hop refuses by shape: {message}"
    );
}

// ---------------------------------------------------------------------------
// Container member hops: nested namespace chains
// ---------------------------------------------------------------------------
//
//  made the *whole-module* half of a deeper chain transitive; gave the
// use-site caret of that chain the declaration side's answer or a readable
// refusal. A chain that steps through a **container** — the namespace/enum a
// named import introduces, or the one a module-scope export names
// (`import { NS } from './lib'; NS.nested.v`, `import * as M …; M.NS.v`) — was
// still outside the walk: the declaration side refused it (never enumerating the
// use) and the use-site caret answered the silent `Ok(None)`. The walk now
// follows a container's own children (`Symbol::children`, through
// `declaration_lookup::container_child`, the ownership rule the container-member
// enumeration already uses), under the same hop budget, so the chain answers the
// same set the declaration side does or the same readable refusal — never the
// silent fallback.

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`, container-member half,
/// The issue's own repro: `NS.nested.v` through a **named import** of the
/// namespace. The declaration caret now enumerates the use and the use-site
/// caret anchors the declaration — one set, byte for byte — instead of the
/// declaration-side refusal and the use-side silent `Ok(None)` the probe on
/// `70b4743c` measured.
#[test]
fn a_named_import_nested_container_chain_is_rewritten() {
    const LIB: &str =
        "export namespace NS {\n  export namespace nested {\n    export function v() {}\n  }\n}\n";
    const PAGE: &str = "import { NS } from '../lib';\nexport const use = NS.nested.v();\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let declaration = position_of(LIB, "v", 0);
    let use_caret = position_of(PAGE, "v", 0);

    // The explicit pin: the use-site caret of `NS.nested.v` anchors the
    // declaration; it is not the silent `Ok(None)` this issue is about.
    match rename(&snapshot, &page_uri, use_caret, "renamed") {
        Ok(Some(_)) => {}
        Ok(None) => panic!("the use-site caret of `NS.nested.v` must anchor the declaration"),
        Err(error) => panic!("the provable container chain must rename, got {error:?}"),
    }
    assert!(
        prepare_rename(&snapshot, &page_uri, use_caret).is_some(),
        "prepareRename advertises a use the request can rename"
    );
    // `definition` is the third entry point the same caret feeds: it answers the
    // declaration the chain proved, not the silent null.
    assert_eq!(
        definition(&snapshot, &page_uri, use_caret)
            .as_ref()
            .map(spelling_of),
        Some(("lib.ets".to_string(), 2, 20)),
        "definition at the use caret answers `v`'s declaration in `lib.ets`"
    );

    let edit = renamed_edit(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the declaring file and the nested container use, never the declaring file alone"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "v", &[0], "renamed"),
        "`NS.nested.v` is rewritten; the containers `NS` and `nested` keep their names"
    );
    let (use_uris, use_edits) = rename_answers(&snapshot, &page_uri, use_caret, "renamed");
    let (declared_uris, declared_edits) =
        rename_answers(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        use_uris, declared_uris,
        "the use-site caret and the declaration caret cover the same files"
    );
    assert_eq!(use_edits, declared_edits, "and the same per-file edits");
}

/// The same walk from a **whole-module target**: `M.NS.v` where `NS` is a
/// namespace the module exports, reached directly and through a fallthrough
/// `export *` barrel. The container hop is one step of the module-target walk,
/// so both spellings answer the declaration's own set.
#[test]
fn a_module_target_container_chain_is_rewritten() {
    const LIB: &str = "export namespace NS {\n  export function v() {}\n}\n";
    const BARREL: &str = "export * from './lib';\n";
    const DIRECT: &str = "import * as M from '../lib';\nexport const direct = M.NS.v();\n";
    const FORWARDED: &str = "import * as M from '../barrel';\nexport const forwarded = M.NS.v();\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let direct = project.write("entry/src/main/ets/pages/direct.ets", DIRECT);
    let direct_uri = path_to_uri(&direct);
    let forwarded = project.write("entry/src/main/ets/pages/forwarded.ets", FORWARDED);
    let forwarded_uri = path_to_uri(&forwarded);
    project.preload();
    let snapshot = project.snapshot();

    let declaration = position_of(LIB, "v", 0);
    let edit = renamed_edit(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), direct_uri.clone(), forwarded_uri.clone()];
            uris.sort();
            uris
        },
        "the declaration and both module-target container hops"
    );
    for (uri, source) in [(&direct_uri, DIRECT), (&forwarded_uri, FORWARDED)] {
        assert_eq!(
            edits_for(&edit, uri),
            text_edits(source, "v", &[0], "renamed"),
            "{uri}: `M.NS.v` is the qualified use"
        );
        let use_caret = position_of(source, "v", 0);
        // The container hop owns the caret, so the use answers the declaration's
        // set rather than the silent null.
        assert!(
            matches!(rename(&snapshot, uri, use_caret, "renamed"), Ok(Some(_))),
            "{uri}: the use-site caret of `M.NS.v` must anchor the declaration"
        );
        let (use_uris, use_edits) = rename_answers(&snapshot, uri, use_caret, "renamed");
        let (declared_uris, declared_edits) =
            rename_answers(&snapshot, &lib_uri, declaration, "renamed");
        assert_eq!(use_uris, declared_uris, "{uri}: the same files");
        assert_eq!(use_edits, declared_edits, "{uri}: and the same edits");
    }
}

/// Multi-level containers, every import shape, one rename: named, aliased
/// (through a named re-export) and whole-module imports all step through
/// `NS.a.b` to the same declaration, so one declaration caret rewrites all of
/// them and each use caret answers the whole set.
#[test]
fn a_multi_level_container_chain_is_rewritten_from_each_import_shape() {
    const LIB: &str = "export namespace NS {\n  export namespace a {\n    export namespace b {\n      export function v() {}\n    }\n  }\n}\n";
    const BARREL: &str = "export { NS } from './lib';\n";
    const NAMED: &str = "import { NS } from '../lib';\nexport const named = NS.a.b.v();\n";
    const ALIASED: &str =
        "import { NS as Alias } from '../barrel';\nexport const aliased = Alias.a.b.v();\n";
    const MODULE: &str = "import * as M from '../lib';\nexport const module_ = M.NS.a.b.v();\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    let named = project.write("entry/src/main/ets/pages/named.ets", NAMED);
    let named_uri = path_to_uri(&named);
    let aliased = project.write("entry/src/main/ets/pages/aliased.ets", ALIASED);
    let aliased_uri = path_to_uri(&aliased);
    let module_ = project.write("entry/src/main/ets/pages/module.ets", MODULE);
    let module_uri = path_to_uri(&module_);
    project.preload();
    let snapshot = project.snapshot();

    let declaration = position_of(LIB, "v", 0);
    let edit = renamed_edit(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![
                lib_uri.clone(),
                named_uri.clone(),
                aliased_uri.clone(),
                module_uri.clone(),
            ];
            uris.sort();
            uris
        },
        "one declaration, three container chains, all rewritten"
    );
    for (uri, source) in [
        (&named_uri, NAMED),
        (&aliased_uri, ALIASED),
        (&module_uri, MODULE),
    ] {
        assert_eq!(
            edits_for(&edit, uri),
            text_edits(source, "v", &[0], "renamed"),
            "{uri}: the deep container member is the qualified use"
        );
        let use_caret = position_of(source, "v", 0);
        match rename(&snapshot, uri, use_caret, "renamed") {
            Ok(Some(_)) => {}
            Ok(None) => panic!("{uri}: the use caret of a deep container chain must anchor"),
            Err(error) => panic!("{uri}: the provable chain must rename, got {error:?}"),
        }
        let (use_uris, use_edits) = rename_answers(&snapshot, uri, use_caret, "renamed");
        let (declared_uris, declared_edits) =
            rename_answers(&snapshot, &lib_uri, declaration, "renamed");
        assert_eq!(use_uris, declared_uris, "{uri}: the same files");
        assert_eq!(use_edits, declared_edits, "{uri}: and the same edits");
    }
}

/// Same-name shadowing: two sibling modules publish the identical container
/// chain `NS.nested.v`. Each rename follows its own module's container and never
/// rewrites the other's use, from the declaration caret and from the use caret
/// alike.
#[test]
fn a_same_named_container_chain_in_a_sibling_module_is_not_rewritten() {
    const CHAIN: &str =
        "export namespace NS {\n  export namespace nested {\n    export function v() {}\n  }\n}\n";
    const PAGE: &str = "import { NS } from '../lib';\n\
                        import { NS as Other } from '../shadow';\n\
                        export const a = NS.nested.v();\n\
                        export const b = Other.nested.v();\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", CHAIN);
    let shadow_uri = project.open("entry/src/main/ets/shadow.ets", CHAIN);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let lib_edit = renamed_edit(&snapshot, &lib_uri, position_of(CHAIN, "v", 0), "renamed");
    assert_eq!(
        touched_uris(&lib_edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the `lib` rename covers its own container use and never the sibling's file"
    );
    assert_eq!(
        edits_for(&lib_edit, &page_uri),
        text_edits(PAGE, "v", &[0], "renamed"),
        "only `NS.nested.v` is the `lib` declaration's use"
    );

    let shadow_edit = renamed_edit(
        &snapshot,
        &shadow_uri,
        position_of(CHAIN, "v", 0),
        "renamed",
    );
    assert_eq!(
        touched_uris(&shadow_edit),
        {
            let mut uris = vec![shadow_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the `shadow` rename covers its own container use alone"
    );
    assert_eq!(
        edits_for(&shadow_edit, &page_uri),
        text_edits(PAGE, "v", &[1], "renamed"),
        "only `Other.nested.v` is the `shadow` declaration's use"
    );

    // The use carets agree: occurrence 0 is `lib`'s chain, occurrence 1 is
    // `shadow`'s, and neither answers the other's set.
    let (lib_uris, lib_edits) =
        rename_answers(&snapshot, &page_uri, position_of(PAGE, "v", 0), "renamed");
    assert_eq!(
        lib_uris,
        touched_uris(&lib_edit),
        "the first use anchors `lib`"
    );
    assert_eq!(
        lib_edits.get(&page_uri),
        Some(&text_edits(PAGE, "v", &[0], "renamed")),
        "and rewrites occurrence 0"
    );
    let (shadow_uris, shadow_edits) =
        rename_answers(&snapshot, &page_uri, position_of(PAGE, "v", 1), "renamed");
    assert_eq!(
        shadow_uris,
        touched_uris(&shadow_edit),
        "the second use anchors `shadow`"
    );
    assert_eq!(
        shadow_edits.get(&page_uri),
        Some(&text_edits(PAGE, "v", &[1], "renamed")),
        "and rewrites occurrence 1"
    );
}

/// A **module re-export cycle on the route** of a container chain terminates the
/// same way: `a` aliases `lib` as `ns` and `b` as `loop`, `b` aliases `a` as
/// `back`, and the page walks `M.loop.back.ns.NS.nested.v`. The module hops are
/// bounded and the container hops after them still resolve.
#[test]
fn a_container_chain_through_a_reexport_cycle_is_rewritten() {
    const LIB: &str =
        "export namespace NS {\n  export namespace nested {\n    export function v() {}\n  }\n}\n";
    const A: &str = "export * as ns from './lib';\nexport * as loop from './b';\n";
    const B: &str = "export * as back from './a';\n";
    const PAGE: &str =
        "import * as M from '../a';\nexport const u = M.loop.back.ns.NS.nested.v();\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/a.ets", A);
    project.open("entry/src/main/ets/b.ets", B);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let declaration = position_of(LIB, "v", 0);
    let edit = renamed_edit(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the cycle on the route terminates and the far use is rewritten"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "v", &[0], "renamed"),
        "`M.loop.back.ns.NS.nested.v` is the qualified use"
    );
    let (use_uris, use_edits) =
        rename_answers(&snapshot, &page_uri, position_of(PAGE, "v", 0), "renamed");
    assert_eq!(
        use_uris,
        touched_uris(&edit),
        "the use caret covers the same files"
    );
    assert_eq!(
        use_edits.get(&page_uri),
        Some(&text_edits(PAGE, "v", &[0], "renamed"))
    );
}

/// A chain of nested containers past the reader's deterministic hop budget is
/// **refused**, not silently dropped: the container hops count against the same
/// budget the whole-module hops do, so the declaring file never comes back alone
/// and the use caret never answers the silent `Ok(None)`. The fixture is deeper
/// than any budget this reader may reasonably carry, so the test fails loudly if
/// the budget is ever raised past it without revisiting the shape.
#[test]
fn a_container_chain_past_the_hop_budget_refuses_instead_of_null() {
    const HOPS: usize = 20;
    let mut lib = String::from("export namespace NS {\n");
    for hop in 1..=HOPS {
        lib.push_str(&format!("  export namespace n{hop:02} {{\n"));
    }
    lib.push_str("    export function v() {}\n");
    for _ in 1..=HOPS {
        lib.push_str("  }\n");
    }
    lib.push_str("}\n");
    let mut chain = String::new();
    for hop in 1..=HOPS {
        chain.push_str(&format!(".n{hop:02}"));
    }
    let page_text = format!("import {{ NS }} from '../lib';\nexport const u = NS{chain}.v();\n");

    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", &lib);
    let page = project.write("entry/src/main/ets/pages/page.ets", &page_text);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let at = position_of(&page_text, "v", 0);
    assert_eq!(
        prepare_rename(&snapshot, &page_uri, at),
        None,
        "the truncated container chain is not advertised"
    );
    assert!(
        !matches!(rename(&snapshot, &page_uri, at, "renamed"), Ok(None)),
        "the use caret of a truncated container chain must not answer the silent null"
    );
    let message = refusal(&snapshot, &page_uri, at, "renamed");
    assert!(
        message.contains("cannot be resolved to this member"),
        "the truncated container walk refuses by shape from the use caret: {message}"
    );
    assert!(
        message.contains("page.ets"),
        "and names the use's own location: {message}"
    );

    let message = refusal(&snapshot, &lib_uri, position_of(&lib, "v", 0), "renamed");
    assert!(
        message.contains("cannot be resolved to this member"),
        "and the declaration side refuses the same chain: {message}"
    );
    assert!(
        message.contains("page.ets"),
        "naming the use it cannot cover: {message}"
    );
}

/// The failure half of the container hop: a chain the reader owns but cannot
/// resolve — a child the container does not declare, and an intermediate that is
/// no container — is **refused**, never answered with the silent null or a
/// partial edit. Without the refusal the use would stay stale, because the
/// occurrence scan cannot enumerate what the walk cannot prove.
#[test]
fn an_unprovable_container_hop_refuses_instead_of_null() {
    let shapes = [
        (
            "a child the container does not declare",
            "export namespace NS {\n  export namespace nested {\n    export function v() {}\n  }\n}\n",
            "import { NS } from '../lib';\nexport const u = NS.missing.v();\n",
        ),
        (
            "an intermediate that is no container",
            "export namespace NS {\n  export namespace nested {\n    export function v() {}\n    export function helper() {}\n  }\n}\n",
            "import { NS } from '../lib';\nexport const u = NS.nested.helper.v();\n",
        ),
    ];
    for (label, lib, page_text) in shapes {
        let mut project = Project::new();
        let lib_uri = project.open("entry/src/main/ets/lib.ets", lib);
        let page = project.write("entry/src/main/ets/pages/page.ets", page_text);
        let page_uri = path_to_uri(&page);
        project.preload();
        let snapshot = project.snapshot();

        let declaration = position_of(lib, "v", 0);
        assert!(
            rename_requires_complete_project(&snapshot, &lib_uri, declaration),
            "{label}: the access may name this member, so the closure needs the whole table"
        );
        let message = refusal(&snapshot, &lib_uri, declaration, "renamed");
        assert!(
            message.contains("cannot be resolved to this member"),
            "{label}: the declaration side refuses by shape: {message}"
        );
        assert!(
            message.contains("page.ets"),
            "{label}: and names the unprovable access: {message}"
        );

        let at = position_of(page_text, "v", 0);
        assert_eq!(
            prepare_rename(&snapshot, &page_uri, at),
            None,
            "{label}: the unprovable chain is not advertised"
        );
        match rename(&snapshot, &page_uri, at, "renamed") {
            Ok(None) => panic!("{label}: the use caret must not answer the silent null"),
            Err(RenameError::IncompleteProject(IncompleteProject(message))) => {
                assert!(
                    message.contains("cannot be resolved to this member"),
                    "{label}: the use caret refuses by shape: {message}"
                );
                assert!(
                    message.contains("page.ets"),
                    "{label}: and names its own location: {message}"
                );
            }
            other => panic!("{label}: expected the readable refusal, got {other:?}"),
        }
    }
}

/// Cleanup: one container-chain rename carries exactly the qualified uses it
/// proves — no duplicate edit for a use, no edit for a same-named local, and no
/// edit for a sibling member the chain does not name — and the declaring file
/// carries its own token once, from the declaration caret and from the use caret
/// alike.
#[test]
fn a_container_chain_rename_carries_no_duplicate_or_partial_edit() {
    const LIB: &str = "export namespace NS {\n  export namespace nested {\n    export function v() {}\n    export function other() {}\n  }\n}\n";
    const PAGE: &str = "import { NS } from '../lib';\n\
                        const v = 1;\n\
                        export const a = NS.nested.v();\n\
                        export const b = NS.nested.v();\n\
                        export const c = NS.nested.other();\n\
                        export const d = v;\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let declaration = position_of(LIB, "v", 0);
    let edit = renamed_edit(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "exactly the declaring file and the page, each named once"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "v", &[1, 2], "renamed"),
        "both container uses and neither the local `v` nor the sibling `other`"
    );
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB, "v", &[0], "renamed"),
        "the declaration token once"
    );
    // The product re-parses and keeps every other name: the local `v` and the
    // sibling member `other` are untouched, so nothing was renamed by accident.
    assert_eq!(
        applied_source(PAGE, &edit, &page_uri),
        PAGE.replace("NS.nested.v", "NS.nested.renamed"),
        "no partial or doubled edit"
    );
    assert_eq!(
        applied_source(LIB, &edit, &lib_uri),
        LIB.replace("function v", "function renamed"),
        "and the declaration is rewritten once"
    );

    // The use caret answers the same edit set, so the cleanup path is the same
    // question asked from the other end.
    let use_caret = position_of(PAGE, "v", 1);
    let use_edit = renamed_edit(&snapshot, &page_uri, use_caret, "renamed");
    assert_eq!(
        edits_for(&use_edit, &page_uri),
        text_edits(PAGE, "v", &[1, 2], "renamed"),
        "the use caret carries both uses once each"
    );
    assert_eq!(
        edits_for(&use_edit, &lib_uri),
        text_edits(LIB, "v", &[0], "renamed"),
        "and the declaration token once"
    );
    assert_eq!(
        touched_uris(&use_edit),
        touched_uris(&edit),
        "no extra file appears through the use caret"
    );
}

// ---------------------------------------------------------------------------
// The **right boundary** of a qualified use caret
// ---------------------------------------------------------------------------
//
// The caret on an identifier's right boundary (`offset == identifier.range.end`)
// is the position directly after the token. When punctuation follows it
// immediately (`M.pick(2)`, the shape this issue was filed on) the caret lexer
// answers the token that *starts* at the caret, so `identifier_at` returns
// nothing at all; when the next token is further on (a line break, a space) the
// containment probe in `anchor()` finds no token. Both boundaries used to answer
// the silent `Ok(None)` while the identifier's start caret anchored the
// declaration, and the unprovable chain beside them silently resolved nothing
// instead of refusing. The anchor now asks `caret_identifier` — `identifier_at`,
// else the identifier whose token ends exactly at the caret — and drives every
// downstream reader from that token's own start, the coordinate
// `qualified_member_refusal_at` reads, so the two boundaries answer one symbol
// and one refusal. `identifier_at`'s own boundary rule is untouched.

/// FLIPPED PIN (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`, use-site half, ). The
/// issue's own repro at the issue's own caret: `M.pick(2)` next to a same-named
/// local `pick`, so a fallback to the bare-name resolution would rewrite the
/// wrong symbol. The right-boundary caret (directly before `(`, where the caret
/// lexer names the parenthesis) anchors the declaration — never the local — and
/// answers the start caret's exact edit set. The line-break shape is pinned
/// beside it: both right boundaries are the same question.
#[test]
fn a_two_segment_qualified_use_caret_at_the_right_boundary_anchors_the_declaration() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    let shapes = [
        (
            "punctuation",
            "import * as M from '../lib';\nconst pick = 1;\nexport const v = M.pick(2);\n",
        ),
        (
            "line break",
            "import * as M from '../lib';\nconst pick = 1;\nexport const v = M.pick\n",
        ),
    ];
    for (label, page_text) in shapes {
        let mut project = Project::new();
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        let page = project.write("entry/src/main/ets/pages/page.ets", page_text);
        let page_uri = path_to_uri(&page);
        project.preload();
        let snapshot = project.snapshot();

        let start = position_of(page_text, "pick", 1);
        let right = position_after(page_text, "pick", 1);
        assert_eq!(
            right,
            position_at(page_text, offset_of(page_text, "pick", 1) + "pick".len()),
            "{label}: the right-boundary caret is exactly the identifier's end"
        );
        // The explicit pin: the right-boundary caret is not `Ok(None)` and
        // never the same-named local.
        match rename(&snapshot, &page_uri, right, "renamed") {
            Ok(Some(_)) => {}
            Ok(None) => {
                panic!("{label}: the right-boundary caret of `M.pick` must anchor the declaration")
            }
            Err(error) => panic!("{label}: the provable chain must rename, got {error:?}"),
        }
        assert!(
            prepare_rename(&snapshot, &page_uri, right).is_some(),
            "{label}: prepareRename advertises a caret the request can rename"
        );

        let (start_uris, start_edits) = rename_answers(&snapshot, &page_uri, start, "renamed");
        let (right_uris, right_edits) = rename_answers(&snapshot, &page_uri, right, "renamed");
        assert_eq!(
            right_uris, start_uris,
            "{label}: the right boundary covers the same files"
        );
        assert_eq!(
            right_edits, start_edits,
            "{label}: and the same per-file edits"
        );
        let (declared_uris, declared_edits) =
            rename_answers(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
        assert_eq!(
            right_uris, declared_uris,
            "{label}: the right boundary anchors the declaration"
        );
        assert_eq!(right_edits, declared_edits, "{label}: byte for byte");
        assert_eq!(
            edits_for(
                &renamed_edit(&snapshot, &page_uri, right, "renamed"),
                &page_uri
            ),
            text_edits(page_text, "pick", &[1], "renamed"),
            "{label}: only the qualified use is rewritten; the local `pick` keeps its name"
        );
    }
}

/// The deep half of the same rule: `M.ns.pick(1)` through a barrel alias answers
/// the declaration from the right-boundary caret too, with the start caret's
/// exact edit set — the offset the anchor reads no longer stops at the chain's
/// first segment, in either boundary shape.
#[test]
fn a_deep_qualified_use_caret_at_the_right_boundary_anchors_the_declaration() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\n";
    let shapes = [
        (
            "punctuation",
            "import * as M from '../barrel';\nexport const v = M.ns.pick(1);\n",
        ),
        (
            "line break",
            "import * as M from '../barrel';\nexport const v = M.ns.pick\n",
        ),
    ];
    for (label, page_text) in shapes {
        let mut project = Project::new();
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.open("entry/src/main/ets/barrel.ets", BARREL);
        let page = project.write("entry/src/main/ets/pages/page.ets", page_text);
        let page_uri = path_to_uri(&page);
        project.preload();
        let snapshot = project.snapshot();

        let start = position_of(page_text, "pick", 0);
        let right = position_after(page_text, "pick", 0);
        assert!(
            matches!(rename(&snapshot, &page_uri, right, "renamed"), Ok(Some(_))),
            "{label}: the right-boundary caret of `M.ns.pick` must anchor the declaration"
        );
        let (right_uris, right_edits) = rename_answers(&snapshot, &page_uri, right, "renamed");
        let (start_uris, start_edits) = rename_answers(&snapshot, &page_uri, start, "renamed");
        assert_eq!(
            right_uris, start_uris,
            "{label}: the deep chain covers the same files"
        );
        assert_eq!(
            right_edits, start_edits,
            "{label}: with the start caret's edits"
        );
        let (declared_uris, declared_edits) =
            rename_answers(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
        assert_eq!(right_uris, declared_uris, "{label}: and the declaration's");
        assert_eq!(right_edits, declared_edits, "{label}: byte for byte");
        assert_eq!(
            edits_for(
                &renamed_edit(&snapshot, &page_uri, right, "renamed"),
                &page_uri
            ),
            text_edits(page_text, "pick", &[0], "renamed"),
            "{label}: `M.ns.pick` is the qualified use"
        );
    }
}

/// The failure half of: an unprovable chain under the right-boundary caret
/// answers the shape's readable refusal — never the silent `Ok(None)` and never
/// a partial edit. The refusal is asked from the same token the anchor names, so
/// the caret and the refusal agree at this boundary too.
#[test]
fn an_unprovable_chain_use_caret_at_the_right_boundary_refuses_instead_of_null() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const BARREL: &str = "export * as ns from './lib';\n";
    let shapes = [
        (
            "punctuation",
            "import * as M from '../barrel';\nexport const v = M.ns.sub.pick(1);\n",
        ),
        (
            "line break",
            "import * as M from '../barrel';\nexport const v = M.ns.sub.pick\n",
        ),
    ];
    for (label, page_text) in shapes {
        let mut project = Project::new();
        project.open("entry/src/main/ets/lib.ets", LIB);
        project.open("entry/src/main/ets/barrel.ets", BARREL);
        let page = project.write("entry/src/main/ets/pages/page.ets", page_text);
        let page_uri = path_to_uri(&page);
        project.preload();
        let snapshot = project.snapshot();

        let right = position_after(page_text, "pick", 0);
        assert_eq!(
            prepare_rename(&snapshot, &page_uri, right),
            None,
            "{label}: the truncated chain is not advertised"
        );
        match rename(&snapshot, &page_uri, right, "renamed") {
            Ok(None) => panic!("{label}: the right-boundary caret must not answer the silent null"),
            Err(RenameError::IncompleteProject(IncompleteProject(message))) => {
                assert!(
                    message.contains("cannot be resolved to this member"),
                    "{label}: the unprovable chain refuses by shape: {message}"
                );
                assert!(
                    message.contains("page.ets"),
                    "{label}: and names the use's own location: {message}"
                );
                assert!(
                    message.contains("'pick'"),
                    "{label}: and names the identifier the caret is on: {message}"
                );
            }
            other => panic!("{label}: expected the readable refusal, got {other:?}"),
        }
    }
}

/// The string-key branch is **not** the identifier branch: a caret inside
/// `M['pick']` is read from the string token whose range holds the name, so it
/// always carried that token and the fix must leave it exactly as it was. The
/// module-alias string key is not a spelling this layer reads (the same
/// `Ok(None)` at the content's start, middle and right boundary), while a
/// string key it does read (`new Box()['run']`) still answers at its right
/// boundary with the start caret's edit set.
#[test]
fn a_string_key_caret_at_its_right_boundary_keeps_the_branch_answer() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const PAGE: &str = "import * as M from '../lib';\nexport const v = M['pick'];\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let content = offset_of(PAGE, "pick", 0);
    for (label, offset) in [
        ("start", content),
        ("middle", content + 2),
        ("right boundary", content + "pick".len()),
    ] {
        let at = position_at(PAGE, offset);
        assert_eq!(
            prepare_rename(&snapshot, &page_uri, at),
            None,
            "`M['pick']` is not advertised at the string content's {label}"
        );
        assert!(
            matches!(rename(&snapshot, &page_uri, at, "renamed"), Ok(None)),
            "`M['pick']` keeps its historical answer at the string content's {label}"
        );
    }

    const MEMBER: &str = "export class Box {\n  run() {}\n}\nexport const u = new Box()['run'];\n";
    let snapshot = preloaded_document_snapshot(MEMBER);
    let member_content = offset_of(MEMBER, "run", 1);
    let start = position_at(MEMBER, member_content);
    let right = position_at(MEMBER, member_content + "run".len());
    let (start_uris, start_edits) = rename_answers(&snapshot, PAGE_URI, start, "go2");
    let (right_uris, right_edits) = rename_answers(&snapshot, PAGE_URI, right, "go2");
    assert_eq!(right_uris, start_uris, "the read string key still resolves");
    assert_eq!(
        right_edits, start_edits,
        "at its right boundary as at its start"
    );
    assert_eq!(
        edits_for(&renamed_edit(&snapshot, PAGE_URI, right, "go2"), PAGE_URI),
        text_edits(MEMBER, "run", &[0, 1], "go2"),
        "the member's declaration and the string key, and nothing else"
    );
}

/// FLIPPED PIN: the identifier's token ends exactly at **end of file**,
/// so the lexer's zero-width `Eof` token sits on the caret. That is the same
/// right boundary as `M.pick(2)`'s — the anchor names the identifier ending
/// there — so the file-end caret answers the declaration with the start caret's
/// exact edit set instead of the silent `Ok(None)`.
#[test]
fn a_qualified_use_caret_at_end_of_file_anchors_the_declaration() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const PAGE: &str = "import * as M from '../lib';\nexport const v = M.pick";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let at_eof = position_at(PAGE, PAGE.len());
    assert_eq!(
        at_eof,
        position_after(PAGE, "pick", 0),
        "the identifier's right boundary is the file's end"
    );
    assert!(
        prepare_rename(&snapshot, &page_uri, at_eof).is_some(),
        "the end-of-file caret is advertised"
    );
    let (eof_uris, eof_edits) = rename_answers(&snapshot, &page_uri, at_eof, "renamed");
    let (start_uris, start_edits) = rename_answers(
        &snapshot,
        &page_uri,
        position_of(PAGE, "pick", 0),
        "renamed",
    );
    let (declared_uris, declared_edits) =
        rename_answers(&snapshot, &lib_uri, position_of(LIB, "pick", 0), "renamed");
    assert_eq!(eof_uris, start_uris, "end of file covers the start's files");
    assert_eq!(eof_edits, start_edits, "and its edits");
    assert_eq!(eof_uris, declared_uris, "and anchors the declaration");
    assert_eq!(eof_edits, declared_edits, "byte for byte");
}

/// Cleanup: the caret's token decision is per-request state, so a right-boundary
/// request leaves the start caret's answer untouched — the same snapshot and a
/// fresh one both answer the boundary edit set, and the start caret answers what
/// it answered before.
#[test]
fn a_right_boundary_request_leaves_the_start_caret_answer_unchanged() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const PAGE: &str =
        "import * as M from '../lib';\nconst pick = 1;\nexport const v = M.pick(2);\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let page = project.write("entry/src/main/ets/pages/page.ets", PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    let start = position_of(PAGE, "pick", 1);
    let right = position_after(PAGE, "pick", 1);
    let before = rename_answers(&snapshot, &page_uri, start, "renamed");
    let boundary = rename_answers(&snapshot, &page_uri, right, "renamed");
    let after = rename_answers(&snapshot, &page_uri, start, "renamed");
    assert_eq!(
        boundary, before,
        "the boundary answers the start caret's set"
    );
    assert_eq!(after, before, "and the boundary request leaks no state");
    let fresh = project.snapshot();
    assert_eq!(
        rename_answers(&fresh, &page_uri, right, "renamed"),
        boundary,
        "a fresh snapshot over the same table agrees"
    );
}

// ---------------------------------------------------------------------------
// Residuals measured but not fixed
// ---------------------------------------------------------------------------
//
// Each test below locks *today's* answer for a destructive rename defect. They
// are expectations, not endorsements: the fix reverses them, and the assertion
// says which edit is wrong and which is missing. They live here because the
// closure gate has to be honest about what completeness does *not* buy.

#[test]
fn a_namespace_member_is_reachable_through_the_import_model() {
    // `R0-QUALIFIED-MEMBER-CROSS-FILE-USE` (flipped pin). Renaming the namespace
    // member `v` at its declaration rewrites the qualified use `N.v` in the
    // importing file, and the importing file's own caret anchors the same
    // declaration. The predicate sees the **container's** export edge — the
    // member names no importable binding of its own, but `N` does — so an
    // incomplete table refuses instead of answering the declaring file alone.
    const LIB: &str = "export namespace N {\n  export const v = 1;\n}\n";
    const PAGE: &str = "import { N } from '../lib';\nexport const used = N.v;\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", PAGE);
    project.preload();
    let snapshot = project.snapshot();

    let at_declaration = position_of(LIB, "v", 0);
    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, at_declaration),
        "the exported container is the edge that reaches another file"
    );
    let edit = renamed_edit(&snapshot, &lib_uri, at_declaration, "renamed");
    let mut expected = vec![lib_uri.clone(), page_uri.clone()];
    expected.sort();
    assert_eq!(touched_uris(&edit), expected);
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB, "v", &[0], "renamed")
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE, "v", &[0], "renamed"),
        "the importer's qualified use is rewritten"
    );

    // The importing file's own caret anchors the declaration across the import.
    let edit = renamed_edit(&snapshot, &page_uri, position_of(PAGE, "v", 0), "renamed");
    assert_eq!(touched_uris(&edit), {
        let mut uris = vec![lib_uri.clone(), page_uri.clone()];
        uris.sort();
        uris
    });
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB, "v", &[0], "renamed")
    );
}

/// Two classes with one member name keep their own occurrence sets: renaming
/// `A.run` rewrites only `A.run`'s declaration and its `new A().run()` call,
/// never `B.run`'s. The member declaration token resolves to the body that
/// **declares** it, and the receiver proof excludes a receiver whose body is
/// provably another type body, so each class's `run` answers exactly its own
/// pair (`A.run` -> `1:11+3, 3:19+3`; `B.run` -> `2:11+3, 4:19+3`).
#[test]
fn two_classes_keep_their_own_member_occurrence_sets() {
    const SOURCE: &str = concat!(
        "class A { run() {} }\n",
        "class B { run() {} }\n",
        "const x = new A().run();\n",
        "const y = new B().run();\n",
    );
    let mut project = Project::new();
    let uri = project.open("entry/src/main/ets/lib.ets", SOURCE);
    project.preload();
    let snapshot = project.snapshot();
    for (caret, expected, shape) in [
        (0, [0, 2], "the declaration caret of `A.run`"),
        (2, [0, 2], "the `new A().run()` caret"),
        (1, [1, 3], "the declaration caret of `B.run`"),
        (3, [1, 3], "the `new B().run()` caret"),
    ] {
        let edit = renamed_edit(
            &snapshot,
            &uri,
            position_of(SOURCE, "run", caret),
            "renamed",
        );
        assert_eq!(
            edits_for(&edit, &uri),
            text_edits(SOURCE, "run", &expected, "renamed"),
            "{shape} answers that class's own pair (A `[1:11, 3:19]`, B `[2:11, 4:19]`)"
        );
    }
}

/// Same-scope `function` overloads share one identity, and same-named
/// `function` **members** of one type body merge into one declaration group
/// (`analysis::scope::merge_member_function_identities`), so every caret on
/// either signature answers both (`1:15+1, 1:35+1`; with a call site the group
/// answers `[2:3, 3:3, 6:16]` from all three carets).
#[test]
fn interface_member_overload_declarations_without_a_call_site_share_one_group() {
    const SOURCE: &str = "interface I { f(a: number): void; f(a: string): void; }\n";
    let mut project = Project::new();
    let uri = project.open("entry/src/main/ets/lib.ets", SOURCE);
    project.preload();
    let snapshot = project.snapshot();
    for caret in [0, 1] {
        let edit = renamed_edit(&snapshot, &uri, position_of(SOURCE, "f", caret), "renamed");
        assert_eq!(
            edits_for(&edit, &uri),
            text_edits(SOURCE, "f", &[0, 1], "renamed"),
            "caret #{caret} answers both signatures ([1:15, 1:35])"
        );
    }
}

// ================= exported local aliases and spelling edges ==============
//
// Two rules the tests below pin:
//
// * an aliased import's local alias is normally table-free, but an export
//   clause that names that alias makes the name exported: an importer binding
//   it lies outside the local-alias edit, and no table state makes that edit
//   complete. Renaming the alias is refused in every table state — never
//   answered with a local edit that changes an exported name.
// * the "spelling" export edge follows the export row's **source declaration**
//   (identity, including the `var` merge, whose later declarator is a second
//   item of one binding), not the declaration's name. A body-local binding, a
//   parameter and a member that merely share a name with an export row still
//   rename in-file; every export spelling that really names the declaration
//   keeps failing closed.

const FIXUP_LIB_REL: &str = "entry/src/main/ets/lib.ets";
const FIXUP_PAGE_REL: &str = "entry/src/main/ets/pages/page.ets";
const FIXUP_OTHER_REL: &str = "entry/src/main/ets/pages/other.ets";
const FIXUP_LIB_TEXT: &str = "export function pick(value: number) { return value; }\n";

/// A module project with the lib and the page open, not preloaded.
fn module_project(page: &str) -> (Project, String) {
    let mut project = Project::new();
    project.open(FIXUP_LIB_REL, FIXUP_LIB_TEXT);
    let uri = project.open(FIXUP_PAGE_REL, page);
    // Publish the page's closure so the closed `../lib` is in the table: the
    // query phase does not read it on demand (`R1-NO-QUERY-IO`). The table
    // stays incomplete, so the shape/table distinction these tests draw is
    // unchanged.
    project.publish(FIXUP_PAGE_REL);
    (project, uri)
}

/// The implementation's message for the exported-alias refusal. The refusal is
/// the shape's, not the table's — an alias an export clause names cannot be
/// answered with a local edit whatever the table holds — so the message names
/// that shape instead of counting check targets.
fn exported_alias_refusal(name: &str) -> String {
    format!(
        "cannot rename '{name}': this file names the local alias in an export clause, so the name is exported and an importer binding it lies outside the local-alias edit; rename is limited to symbols that cannot cross files"
    )
}

// ------------------------------------------------ the exported-alias edge

/// `import { pick as choose } …; export { choose };` with a closed importer of
/// the exported `choose`.
///
/// Both table states refuse it: before the preload the shape fails closed;
/// after it the local-alias edit set — this file's tokens — structurally
/// cannot cover the importer the export clause creates. A complete table that
/// answered the local edit would rename the export clause's `choose` while the
/// closed importer kept the old name: exactly the "looks successful, leaves a
/// closed importer behind" WorkspaceEdit the rule forbids.
#[test]
fn an_exported_local_alias_is_refused_before_and_after_the_preload() {
    const PAGE: &str = concat!(
        "import { pick as choose } from '../lib';\n",
        "export { choose };\n",
        "export const used = choose(1);\n",
    );
    const OTHER: &str = "import { choose } from './page';\nexport const v = choose(2);\n";
    let (mut project, page_uri) = module_project(PAGE);
    let other = project.write(FIXUP_OTHER_REL, OTHER);
    let alias = position_of(PAGE, "choose", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete());
    assert!(
        rename_requires_complete_project(&before, &page_uri, alias),
        "an alias an export clause names is not table-free"
    );
    assert_eq!(prepare_rename(&before, &page_uri, alias), None);
    assert_eq!(
        refusal(&before, &page_uri, alias, "selected"),
        exported_alias_refusal("choose")
    );

    project.preload();
    let after = project.snapshot();
    assert!(after.project_inputs_complete());
    assert!(!after.is_open(&path_to_uri(&other)));
    assert!(
        OTHER.contains("import { choose } from './page';"),
        "the closed importer really does bind the exported name"
    );
    assert!(
        rename_requires_complete_project(&after, &page_uri, alias),
        "a complete table does not make the local-alias edit set complete"
    );
    assert_eq!(prepare_rename(&after, &page_uri, alias), None);
    assert_eq!(
        refusal(&after, &page_uri, alias, "selected"),
        exported_alias_refusal("choose")
    );
}

/// Every export spelling that can name the local alias, refused in both table
/// states. The rows include the clause whose *exported* token is the alias
/// (`export { other as choose }`), the doubled specifier
/// (`export { choose as choose }`), and the re-export clause, whose renamed
/// token is another module's imported name.
#[test]
fn every_export_edge_that_names_the_local_alias_is_refused() {
    let import_line = "import { pick as choose } from '../lib';\n";
    let shapes: &[(&str, &str)] = &[
        (
            "export { choose };\nexport const used = choose(1);\n",
            "`export { choose }`: the exported name is the alias token",
        ),
        (
            "export { choose as choose };\nexport const used = choose(1);\n",
            "`export { choose as choose }`: two tokens, one exported name",
        ),
        (
            "const other = 1;\nexport { other as choose };\nexport const used = choose(1);\n",
            "`export { other as choose }`: the exported name is the alias",
        ),
        (
            "export { choose as other };\nexport const used = choose(1);\n",
            "`export { choose as other }`: the alias is the clause's source name",
        ),
        (
            "export { choose as default };\nexport const used = choose(1);\n",
            "`export { choose as default }`",
        ),
        (
            "export default choose;\nexport const used = choose(1);\n",
            "`export default choose`",
        ),
        (
            "export = choose;\nexport const used = choose(1);\n",
            "`export = choose`",
        ),
        (
            "export type { choose };\nexport const used = choose(1);\n",
            "`export type { choose }`",
        ),
        (
            "export { choose } from '../lib';\nexport const used = choose(1);\n",
            "a re-export clause naming the alias",
        ),
        (
            "export * as choose from '../lib';\nexport const used = choose(1);\n",
            "`export * as choose from`: the alias token of a star re-export",
        ),
    ];
    for (body, shape) in shapes {
        let page = format!("{import_line}{body}");
        let (mut project, page_uri) = module_project(&page);
        let alias = position_of(&page, "choose", 0);
        let before = project.snapshot();
        assert!(
            rename_requires_complete_project(&before, &page_uri, alias),
            "FAIL-OPEN: {shape}\n{page}"
        );
        assert_eq!(
            refusal(&before, &page_uri, alias, "selected"),
            exported_alias_refusal("choose"),
            "{shape}"
        );
        project.preload();
        let after = project.snapshot();
        assert!(
            matches!(
                rename(&after, &page_uri, alias, "selected"),
                Err(RenameError::IncompleteProject(_))
            ),
            "PARTIAL EDIT: {shape} answered on a complete table; the local alias edit \
             rewrites the clause without its importers\n{page}"
        );
        assert_eq!(
            refusal(&after, &page_uri, alias, "selected"),
            exported_alias_refusal("choose"),
            "{shape}: the complete state refuses with the shape's message too"
        );
        assert_eq!(
            prepare_rename(&after, &page_uri, alias),
            None,
            "prepareRename must not advertise {shape}"
        );
    }
}

/// The shapes the alias refusal must **not** catch: an export clause that does
/// not name the binding, a same-named local declaration that shadows the alias
/// (the clause names *it*, not the import), and an object-literal key.
#[test]
fn an_export_clause_that_does_not_name_the_alias_stays_local() {
    const NO_CLAUSE: &str =
        "import { pick as choose } from '../lib';\nexport const used = choose(1);\n";
    const UNRELATED: &str = "import { pick as choose } from '../lib';\nconst other = 1;\nexport { other };\nexport const used = choose(1);\n";
    const SHADOWED: &str =
        "import { pick as choose } from '../lib';\nconst choose = 9;\nexport { choose };\n";
    const OBJECT_KEY: &str =
        "import { pick as choose } from '../lib';\nexport const box = { choose: 1 };\n";
    const ALIASED_OTHER: &str = "import { pick as choose } from '../lib';\nconst other = 1;\nexport { other as shown };\nexport const used = choose(1);\n";
    let shapes: &[(&str, &str)] = &[
        (NO_CLAUSE, "no export clause at all"),
        (UNRELATED, "an export clause naming another declaration"),
        (
            ALIASED_OTHER,
            "an export clause aliasing another declaration, not under the alias name",
        ),
        (
            SHADOWED,
            "a local declaration the export clause names instead",
        ),
        (OBJECT_KEY, "an object-literal key"),
    ];
    for (page, shape) in shapes {
        let (mut project, page_uri) = module_project(page);
        let alias = position_of(page, "choose", 0);
        let before = project.snapshot();
        assert!(
            !rename_requires_complete_project(&before, &page_uri, alias),
            "OVER-REFUSAL: {shape}\n{page}"
        );
        let edit = renamed_edit(&before, &page_uri, alias, "selected");
        assert_eq!(
            touched_uris(&edit),
            vec![page_uri.clone()],
            "{shape}: the alias rename stays in its own file"
        );
        project.preload();
        let after = project.snapshot();
        assert!(
            !rename_requires_complete_project(&after, &page_uri, alias),
            "OVER-REFUSAL after the preload: {shape}"
        );
        let edit = renamed_edit(&after, &page_uri, alias, "selected");
        assert_eq!(touched_uris(&edit), vec![page_uri.clone()], "{shape}");
    }
    // The shadowed row is the sharp one: the clause must keep the *local*
    // `choose` and only the import's alias token may change.
    let (project, page_uri) = module_project(SHADOWED);
    let snapshot = project.snapshot();
    let edit = renamed_edit(
        &snapshot,
        &page_uri,
        position_of(SHADOWED, "choose", 0),
        "selected",
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(SHADOWED, "choose", &[0], "selected"),
        "the export clause's `choose` is the shadowing local's name"
    );
}

// ------------------------------------- the spelling edge is identity-keyed

/// Four shapes whose rename provably stays in its own document: a body-local
/// binding and a parameter that spell an exported name, and a member that
/// spells an exported name or an export alias.
///
/// Three of the four rename on an incomplete table, with the same edit a
/// complete table produces. The **member** row needs the table: its shape
/// spelling is in-file, but the type body that owns it is exported, so a closed
/// page can bind the body and keep the member's old name — the member's rename
/// needs the table exactly as the body's own rename does. On a complete table
/// the same request answers the same single-token edit.
#[test]
fn the_four_spelling_shapes_rename_in_file_without_a_table() {
    struct Case {
        source: &'static str,
        anchor: (&'static str, usize),
        edits: &'static [usize],
        shape: &'static str,
        /// An anchor of the same file that must keep failing closed.
        exported: (&'static str, usize),
        /// Whether the **shape** itself needs the table, whatever its state.
        needs_complete: bool,
    }
    let cases = [
        Case {
            source: "const pick = 1;\nfunction outer() {\n  const pick = 2;\n  return pick;\n}\nexport { pick };\n",
            anchor: ("pick", 1),
            edits: &[1, 2],
            shape: "a body-local binding spelling an exported name",
            exported: ("pick", 0),
            needs_complete: false,
        },
        Case {
            source: "const pick = 1;\nfunction outer(pick: number) {\n  return pick + 1;\n}\nexport { pick as shown };\n",
            anchor: ("pick", 1),
            edits: &[1, 2],
            shape: "a parameter spelling an exported name",
            exported: ("pick", 0),
            needs_complete: false,
        },
        Case {
            source: "export const size = 1;\nexport class Box {\n  size() {}\n}\n",
            anchor: ("size", 1),
            edits: &[1],
            shape: "a member spelling an exported name",
            exported: ("size", 0),
            needs_complete: true,
        },
        Case {
            source: "const other = 1;\nfunction outer() {\n  const pick = 2;\n  return pick;\n}\nexport { other as pick };\n",
            anchor: ("pick", 0),
            edits: &[0, 1],
            shape: "a body-local binding spelling an export alias",
            exported: ("other", 0),
            needs_complete: false,
        },
    ];
    for case in cases {
        let position = position_of(case.source, case.anchor.0, case.anchor.1);
        let incomplete = document_snapshot(case.source);
        if case.needs_complete {
            assert_refused_without_table(&incomplete, PAGE_URI, position, case.anchor.0, "renamed");
        } else {
            assert!(
                !rename_requires_complete_project(&incomplete, PAGE_URI, position),
                "OVER-REFUSAL: {}\n{}",
                case.shape,
                case.source
            );
            assert!(
                prepare_rename(&incomplete, PAGE_URI, position).is_some(),
                "prepareRename must offer {}",
                case.shape
            );
            let edit = renamed_edit(&incomplete, PAGE_URI, position, "renamed");
            assert_eq!(
                touched_uris(&edit),
                vec![PAGE_URI.to_string()],
                "{} stays in its file",
                case.shape
            );
            assert_eq!(
                edits_for(&edit, PAGE_URI),
                text_edits(case.source, case.anchor.0, case.edits, "renamed"),
                "{}",
                case.shape
            );
        }
        // The complete table answers the same in-file edit for every row —
        // including the member, whose own shape answer stays "needs the table"
        // while the table's presence is what lets the request through.
        let complete = preloaded_document_snapshot(case.source);
        assert_eq!(
            rename_requires_complete_project(&complete, PAGE_URI, position),
            case.needs_complete,
            "the shape's answer is table-independent: {}",
            case.shape
        );
        assert!(
            prepare_rename(&complete, PAGE_URI, position).is_some(),
            "a complete table advertises {} again",
            case.shape
        );
        let edit = renamed_edit(&complete, PAGE_URI, position, "renamed");
        assert_eq!(
            touched_uris(&edit),
            vec![PAGE_URI.to_string()],
            "{} stays in its file with the table present too",
            case.shape
        );
        assert_eq!(
            edits_for(&edit, PAGE_URI),
            text_edits(case.source, case.anchor.0, case.edits, "renamed"),
            "{}",
            case.shape
        );
        // The narrowing may only release declarations no export row sources:
        // the same file's exported declaration still fails closed.
        let exported = position_of(case.source, case.exported.0, case.exported.1);
        assert!(
            rename_requires_complete_project(&document_snapshot(case.source), PAGE_URI, exported),
            "the edge must not widen: {} exports `{}`",
            case.shape,
            case.exported.0
        );
    }
}

/// The `var` merge is the one same-scope group whose export row sources a
/// *different item* than the anchor's identity (the merge does not canonicalize
/// the items). Both declarators name one binding, so both must keep failing
/// closed — the pin for the identity mapping the edge relies on.
#[test]
fn the_var_merge_needs_the_table_from_both_declarators() {
    const SOURCE: &str = "var pick = 1;\nexport var pick = 2;\n";
    let snapshot = document_snapshot(SOURCE);
    for occurrence in [0, 1] {
        let position = position_of(SOURCE, "pick", occurrence);
        assert!(
            rename_requires_complete_project(&snapshot, PAGE_URI, position),
            "FAIL-OPEN: `var` declarator #{occurrence} is the exported binding"
        );
        assert_eq!(
            refusal(&snapshot, PAGE_URI, position, "renamed"),
            expected_refusal(&snapshot, "pick")
        );
    }
}

/// The residual the narrowing leaves: a **module-scope** declaration whose name
/// an export clause uses as its *exported* name (`export { other as pick }`).
/// The clause's `pick` token is an occurrence of any same-named module-scope
/// declaration in the occurrence model, so a local rename would rewrite the
/// exported name. The edge stays conservative for exactly that shape, and the
/// complete-table edit below measures why: it renames the export clause's
/// exported name.
#[test]
fn a_module_scope_declaration_spelled_by_an_export_alias_still_fails_closed() {
    const SOURCE: &str = "const pick = 1;\nconst other = 2;\nexport { other as pick };\n";
    let top = position_of(SOURCE, "pick", 0);
    let snapshot = document_snapshot(SOURCE);
    assert!(
        rename_requires_complete_project(&snapshot, PAGE_URI, top),
        "the exported-name token `pick` is a use of this declaration, \
         so the local edit would rename the export alias"
    );
    assert!(matches!(
        rename(&snapshot, PAGE_URI, top, "renamed"),
        Err(RenameError::IncompleteProject(_))
    ));
    let complete = preloaded_document_snapshot(SOURCE);
    let edit = renamed_edit(&complete, PAGE_URI, top, "renamed");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SOURCE, "pick", &[0, 1], "renamed"),
        "MEASURED MISS: the answered edit rewrites the export clause's exported name"
    );
}

// ==================== cross-file member occurrence sets ====================

/// The module project the cross-file member fixtures use: the declaring file
/// under the source root and the page one directory down (`'../lib'`).
const MEMBER_LIB_REL: &str = "entry/src/main/ets/lib.ets";
const MEMBER_PAGE_REL: &str = "entry/src/main/ets/pages/page.ets";
const MEMBER_A_REL: &str = "entry/src/main/ets/a.ets";
const MEMBER_B_REL: &str = "entry/src/main/ets/b.ets";
const MEMBER_LIB_TEXT: &str = "export class Box {\n  run() {}\n}\n";

//
// A member declaration token anchors the member it declares, and the member's
// occurrence set is read with member resolution on both sides: the declaring
// file's scan classifies every same-text token that *is* a member occurrence —
// a member's own name token in a type body, or a property access (`this.m`,
// `obj.m`, `new C().m`, `x?.m`) — by the file's token-level member
// approximation, the same symbol the caret rule answers. Every other token
// keeps the lexical rule, so a same-named module-scope declaration's own token
// stays out. Other files of the table contribute the uses whose receiver
// resolves to the member's type body: `new Box()`, `Box.member` and
// `new ns.Box()` through a named, default, re-exported or namespace binding.
//
// The set a member's rename answers is its declaration token plus its uses, or
// a refusal — never the declaration token alone:
//
// * `const run = 1; export class Box { run() {} go() { return this.run(); } }
//   export const u = run;`, caret on `run() {}` → the *member's* two tokens
//   only (`lib.ets:2+2`, `lib.ets:3+21`); the module-scope `run` declaration
//   and its use stay, and the caret on `const run` answers the module-scope
//   pair instead — two distinct symbols.
// * the non-exported `const`/`function` variants answer the same member pair.
// * a use-free member answers its declaration token alone.
// * the exported-collision fixture (`export const size = 1; export class Box {
//   size() {} } export const n = new Box().size();`) answers `{2+2, 4+27}`:
//   the member declaration and the `new Box().size()` use, not the exported
//   `size` declaration.
// * across files, the member set follows the *member*: `a.ets`'s declaration
//   and its `this.run()` plus `b.ets`'s `new Box().run()`.
//
// The receiver shapes this layer cannot resolve are the **fail-closed**
// boundary: a declared-type parameter (`b.run()` with `b: Box`), a subclass's
// `this`, a factory result and a second class that might inherit. In a file
// that can bind the member's type body those are candidates this model cannot
// decide, so the rename is refused with a shape-specific message (the
// candidate's location included) in every table state, instead of answering
// the declaring file's tokens and leaving them stale.

/// A member declaration token anchors the member, and the member's uses stay in
/// the edit set even when a same-named module-scope binding is visible where a
/// use sits. The answer is the member's whole occurrence set: its declaration
/// token and its `this.`/instance uses, with the same-named module-scope binding
/// untouched.
///
/// Where the owning type body is exported (rows 1, 4 and 5) that set may reach
/// a closed importer, so the incomplete table refuses it and the preload is what
/// answers; the rows whose body no export path publishes (rows 2 and 3) keep the
/// in-file answer in both table states.
#[test]
fn a_member_rename_covers_its_use_when_a_same_named_binding_shadows_it() {
    struct Case {
        source: &'static str,
        member: usize,
        edits: &'static [usize],
        shape: &'static str,
        /// Whether an export path publishes the owning type body.
        needs_complete: bool,
        /// Tokens of the same-named module-scope binding, which must stay out
        /// of the member's set and which its own caret must answer.
        module_scope: &'static [usize],
    }
    let cases = [
        Case {
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() { return this.run(); }\n}\nexport const u = run;\n",
            member: 1,
            edits: &[1, 2],
            shape: "an exported class member next to a module-scope `const`",
            needs_complete: true,
            module_scope: &[0, 3],
        },
        Case {
            source: "const run = 1;\nclass Box {\n  run() {}\n  go() { return this.run(); }\n}\nexport const u = run;\n",
            member: 1,
            edits: &[1, 2],
            shape: "a file-local class member next to a module-scope `const`",
            needs_complete: false,
            module_scope: &[0, 3],
        },
        Case {
            source: "function run() {}\nclass Box {\n  run() {}\n  go() { return this.run(); }\n}\nexport const u = run;\n",
            member: 1,
            edits: &[1, 2],
            shape: "a class member next to a module-scope `function`",
            needs_complete: false,
            module_scope: &[0, 3],
        },
        Case {
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() { return new Box().run(); }\n}\nexport const u = run;\n",
            member: 1,
            edits: &[1, 2],
            shape: "a member reached through `new Box().run()`",
            needs_complete: true,
            module_scope: &[0, 3],
        },
        Case {
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() { return this?.run(); }\n}\nexport const u = run;\n",
            member: 1,
            edits: &[1, 2],
            shape: "a member reached through optional chaining",
            needs_complete: true,
            module_scope: &[0, 3],
        },
        Case {
            source: "function run() { return 1; }\nexport class Box {\n  run() {}\n  go() { return this.run(); }\n}\nexport const u = new Box().run() + run();\n",
            member: 1,
            edits: &[1, 2, 3],
            shape: "a module-scope `function` next to a member with both use spellings",
            needs_complete: true,
            module_scope: &[0, 4],
        },
    ];
    for case in cases {
        let member = position_of(case.source, "run", case.member);
        let incomplete = document_snapshot(case.source);
        if case.needs_complete {
            assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");
        } else {
            assert!(
                !rename_requires_complete_project(&incomplete, PAGE_URI, member),
                "FAIL-OPEN: {} — a body no export path publishes stays in-file",
                case.shape
            );
            assert!(
                prepare_rename(&incomplete, PAGE_URI, member).is_some(),
                "{}: prepareRename offers the member",
                case.shape
            );
            let edit = renamed_edit(&incomplete, PAGE_URI, member, "go2");
            assert_eq!(
                touched_uris(&edit),
                vec![PAGE_URI.to_string()],
                "{}: the member's edit stays in its file",
                case.shape
            );
            assert_eq!(
                edits_for(&edit, PAGE_URI),
                text_edits(case.source, "run", case.edits, "go2"),
                "FAIL-OPEN: {} — the member's own use must be in the edit set",
                case.shape
            );
        }
        // The preload is what answers the exported rows; every row's edit set
        // is unchanged by the table.
        let complete = preloaded_document_snapshot(case.source);
        assert_eq!(
            rename_requires_complete_project(&complete, PAGE_URI, member),
            case.needs_complete,
            "the shape's answer is table-independent: {}",
            case.shape
        );
        assert!(
            prepare_rename(&complete, PAGE_URI, member).is_some(),
            "{}: a complete table offers the member again",
            case.shape
        );
        let edit = renamed_edit(&complete, PAGE_URI, member, "go2");
        assert_eq!(
            edits_for(&edit, PAGE_URI),
            text_edits(case.source, "run", case.edits, "go2"),
            "FAIL-OPEN: {} — the member's own use must be in the edit set",
            case.shape
        );
        assert_eq!(
            touched_uris(&edit),
            vec![PAGE_URI.to_string()],
            "{}: the member's edit stays in its file",
            case.shape
        );
        // The same-named module-scope binding keeps its own tokens, and its own
        // caret answers exactly them: the two symbols stay disjoint.
        let actual = edits_for(&edit, PAGE_URI);
        for module_edit in text_edits(case.source, "run", case.module_scope, "go2") {
            assert!(
                !actual.iter().any(|edit| edit.range == module_edit.range),
                "{}: the module-scope token at {:?} stays out",
                case.shape,
                module_edit.range.start
            );
        }
        let module_anchor = position_of(case.source, "run", case.module_scope[0]);
        let module_edit = renamed_edit(&complete, PAGE_URI, module_anchor, "go2");
        assert_eq!(
            edits_for(&module_edit, PAGE_URI),
            text_edits(case.source, "run", case.module_scope, "go2"),
            "{}: the module-scope anchor answers its own tokens alone",
            case.shape
        );
    }
}

/// A member with **no use at all**: the declaration token is the whole
/// occurrence set, so the fix must not widen it — the reference answers
/// `{1+2}` alone. The owning body is exported, so the set is a *shape* that
/// needs the table even though it happens to touch one document: the
/// incomplete table refuses, and the preload answers the same single token.
#[test]
fn a_use_free_member_still_renames_without_a_table() {
    const SOURCE: &str = "export const size = 1;\nexport class Box {\n  size() {}\n}\n";
    let member = position_of(SOURCE, "size", 1);
    let incomplete = document_snapshot(SOURCE);
    assert_refused_without_table(&incomplete, PAGE_URI, member, "size", "extent");

    let complete = preloaded_document_snapshot(SOURCE);
    assert!(
        rename_requires_complete_project(&complete, PAGE_URI, member),
        "the shape needs the table whatever its state"
    );
    assert!(prepare_rename(&complete, PAGE_URI, member).is_some());
    let edit = renamed_edit(&complete, PAGE_URI, member, "extent");
    assert_eq!(
        touched_uris(&edit),
        vec![PAGE_URI.to_string()],
        "the member rename stays in this file"
    );
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SOURCE, "size", &[1], "extent")
    );
}

/// The sharper instance: renaming a member that shares its name with an
/// **exported** declaration. The answer is the member's own set — the member's
/// declaration and its `new Box().size()` use, never the exported `size`
/// declaration (whose own caret answers the declaration alone). The member's
/// owning body is exported, so the incomplete table refuses and the complete
/// table answers the pair.
#[test]
fn an_exported_collision_turns_a_refusal_into_a_complete_member_edit() {
    const SOURCE: &str = concat!(
        "export const size = 1;\n",
        "export class Box {\n",
        "  size() {}\n",
        "}\n",
        "export const n = new Box().size();\n",
    );
    let member = position_of(SOURCE, "size", 1);
    let incomplete = document_snapshot(SOURCE);
    assert!(
        !incomplete.project_inputs_complete(),
        "the fixture's first state is the incomplete table"
    );
    assert_refused_without_table(&incomplete, PAGE_URI, member, "size", "extent");

    let complete = preloaded_document_snapshot(SOURCE);
    assert!(
        rename_requires_complete_project(&complete, PAGE_URI, member),
        "the member's owning body is the exported `Box`, so the shape needs the table"
    );
    let edit = renamed_edit(&complete, PAGE_URI, member, "extent");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SOURCE, "size", &[1, 2], "extent"),
        "the member's own use is in the edit set, the exported `size` is not"
    );
}

/// The module-scope direction of a member collision: anchoring the exported
/// `size` declaration answers its own token alone, while the same-named member
/// keeps its own pair.
#[test]
fn the_module_scope_direction_of_a_member_collision_stays_in_its_own_scope() {
    const SOURCE: &str = concat!(
        "export const size = 1;\n",
        "export class Box {\n",
        "  size() {}\n",
        "}\n",
        "export const n = new Box().size();\n",
    );
    let snapshot = preloaded_document_snapshot(SOURCE);
    let edit = renamed_edit(
        &snapshot,
        PAGE_URI,
        position_of(SOURCE, "size", 0),
        "extent",
    );
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SOURCE, "size", &[0], "extent"),
        "the exported declaration alone ([1:14+4]); the member and its use are the member's own set"
    );
    let member = renamed_edit(
        &snapshot,
        PAGE_URI,
        position_of(SOURCE, "size", 1),
        "extent",
    );
    assert_eq!(
        edits_for(&member, PAGE_URI),
        text_edits(SOURCE, "size", &[1, 2], "extent"),
        "and the member answers its own declaration and use ([3:3+4, 5:28+4])"
    );
}

/// The cross-file half of the member occurrence set: `a.ets`'s declaration and
/// its `this.run()` plus `b.ets`'s `new Box().run()` are one rename, while the
/// member of a same-named **other** class in the same page is not.
///
/// The snapshot's file table is what decides which files can be enumerated: the
/// closed importer is invisible before the preload, and the member's owning body
/// is exported — a closed page can bind `Box` and keep `run()`'s old spelling —
/// so the incomplete table refuses and the preload is what answers the exact
/// two-file set.
#[test]
fn a_member_use_in_another_file_is_rewritten_on_a_complete_table() {
    const LIB_TEXT: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  go() { return this.run(); }\n",
        "}\n",
    );
    const PAGE_TEXT: &str = "import { Box } from '../lib';\nexport const n = new Box().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, LIB_TEXT);
    let page = project.write(MEMBER_PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(LIB_TEXT, "run", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete());
    assert_refused_without_table(&before, &lib_uri, member, "run", "go");

    project.preload();
    let after = project.snapshot();
    let edit = renamed_edit(&after, &lib_uri, member, "go");
    assert_eq!(
        touched_uris(&edit),
        vec![lib_uri.clone(), page_uri.clone()],
        "the complete table rewrites the closed importer's member use"
    );
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB_TEXT, "run", &[0, 1], "go")
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE_TEXT, "run", &[0], "go"),
        "`new Box().run()` is a use of this member"
    );
}

/// A page that binds **two** classes with one member name. The receiver proof
/// resolves each construction to its own body, so the two members answer two
/// disjoint sets: `new A().run()` is `A.run` and `new B().run()` is `B.run`
/// (`A` -> `[1:2, 2:25]`; `B` -> `[1:2, 3:25]`), each its own declaration plus
/// its own page use.
///
/// The heritage control stays fail-closed: `B extends A` makes the access
/// undecidable again (its header *may* inherit the member, and the chain is only
/// followed when it names the member's body).
#[test]
fn a_distinguishable_receiver_in_the_importer_is_excluded_by_proof() {
    const A_TEXT: &str = "export class A {\n  run() {}\n}\n";
    const B_TEXT: &str = "export class B {\n  run() {}\n}\n";
    const PAGE_TEXT: &str = concat!(
        "import { A } from '../a';\n",
        "import { B } from '../b';\n",
        "export const x = new A().run();\n",
        "export const y = new B().run();\n",
    );
    let mut project = Project::new();
    let a_uri = project.open(MEMBER_A_REL, A_TEXT);
    let b_uri = project.open(MEMBER_B_REL, B_TEXT);
    let page = project.write(MEMBER_PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(A_TEXT, "run", 0);

    // With every file closed, the page is not in the file table at all, so the
    // declaring file's own set would be the answer. The member's owning body is
    // exported, though, so a closed page can bind `A` and keep `run()`'s old
    // spelling: the incomplete table refuses for the table instead of answering
    // it.
    let closed = project.snapshot();
    assert!(!closed.project_inputs_complete());
    assert_refused_without_table(&closed, &a_uri, member, "run", "go");

    project.preload();
    let complete = project.snapshot();
    assert!(
        rename_requires_complete_project(&complete, &a_uri, member),
        "the exported body's member still needs the table"
    );
    let edit = renamed_edit(&complete, &a_uri, member, "go");
    assert_eq!(
        touched_uris(&edit),
        vec![a_uri.clone(), page_uri.clone()],
        "`new B().run()` is excluded by proof, so the set is A's tokens only"
    );
    assert_eq!(
        edits_for(&edit, &a_uri),
        text_edits(A_TEXT, "run", &[0], "go")
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE_TEXT, "run", &[0], "go"),
        "the page's `new A().run()` is the member's use; `new B().run()` is not"
    );

    // B's own caret answers B's own pair: the two sets are disjoint, so no
    // access is swallowed by the other body.
    let b_member = position_of(B_TEXT, "run", 0);
    let b_edit = renamed_edit(&complete, &b_uri, b_member, "go");
    assert_eq!(
        touched_uris(&b_edit),
        vec![b_uri.clone(), page_uri.clone()],
        "B's set is B's declaration and the page's `new B().run()`"
    );
    assert_eq!(
        edits_for(&b_edit, &b_uri),
        text_edits(B_TEXT, "run", &[0], "go")
    );
    assert_eq!(
        edits_for(&b_edit, &page_uri),
        text_edits(PAGE_TEXT, "run", &[1], "go"),
        "B.run rewrites the second page access only"
    );

    // The heritage control: once `B` carries an `extends` clause the proof of
    // "another body" is gone — the chain would have to be followed to the
    // member's own body, which this layer does only when the clause names it —
    // so the access is undecidable again and the rename fails closed.
    const B_EXTENDS: &str = "import { A } from '../a';\nexport class B extends A {}\n";
    let mut project = Project::new();
    let a_uri = project.open(MEMBER_A_REL, A_TEXT);
    project.write(MEMBER_B_REL, B_EXTENDS);
    project.write(MEMBER_PAGE_REL, PAGE_TEXT);
    project.preload();
    let snapshot = project.snapshot();
    let member = position_of(A_TEXT, "run", 0);
    let message = refusal(&snapshot, &a_uri, member, "go");
    assert!(
        message.contains("cannot be resolved to this member"),
        "the heritage control still refuses by shape: {message}"
    );
}

/// The qualified receiver a namespace import makes readable: `ns.Box` is the
/// declaring file's export of the type body, so `new ns.Box().run()` is the
/// member's use. The closed page binds that same exported body, so the
/// incomplete table refuses the rename and the preload answers the set.
#[test]
fn a_namespace_qualified_member_use_is_rewritten_on_a_complete_table() {
    const LIB_TEXT: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  go() { return this.run(); }\n",
        "}\n",
    );
    const PAGE_TEXT: &str = "import * as ns from '../lib';\nexport const n = new ns.Box().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, LIB_TEXT);
    let page = project.write(MEMBER_PAGE_REL, PAGE_TEXT);
    let page_uri = path_to_uri(&page);
    let member = position_of(LIB_TEXT, "run", 0);

    let before = project.snapshot();
    assert!(!before.project_inputs_complete());
    assert_refused_without_table(&before, &lib_uri, member, "run", "go");

    project.preload();
    let after = project.snapshot();
    let edit = renamed_edit(&after, &lib_uri, member, "go");
    assert_eq!(
        touched_uris(&edit),
        vec![lib_uri.clone(), page_uri.clone()],
        "`ns.Box` resolves to the declaring file's export of the type body"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE_TEXT, "run", &[0], "go"),
        "`new ns.Box().run()` is a use of this member"
    );

    // A chain of three names (`ns.sub.Box`) stays on the conservative side of
    // the same rule: it cannot be resolved to this member in either state.
    const DEEP_PAGE: &str =
        "import * as ns from '../lib';\nexport const u = new ns.sub.Box().run();\n";
    let mut deep = Project::new();
    let deep_lib = deep.open(MEMBER_LIB_REL, LIB_TEXT);
    deep.open(MEMBER_PAGE_REL, DEEP_PAGE);
    // Publish the page's closure so the shape can be *decided* from inputs: the
    // three-name chain's refusal must be the shape's own, and the query phase
    // no longer resolves `../lib` from the provider on demand
    // (`R1-NO-QUERY-IO`). A closure load claims no completeness, so this state
    // is still the incomplete one.
    deep.publish(MEMBER_PAGE_REL);
    let deep_incomplete = deep.snapshot();
    deep.preload();
    let deep_complete = deep.snapshot();
    for (state, snapshot) in [
        ("incomplete", &deep_incomplete),
        ("preloaded", &deep_complete),
    ] {
        let message = refusal(snapshot, &deep_lib, member, "go");
        assert!(
            message.contains("cannot be resolved to this member"),
            "[{state}]: a three-name chain is refused by shape: {message}"
        );
    }
}

/// An importer that is **open** on an incomplete table: the member's edit set
/// now reaches a second document, so the span edge refuses the rename instead of
/// answering the declaring file's tokens alone. Once the table is complete the
/// same request answers the full set — the fail-closed/covers-the-table pair the
/// rule is built on.
#[test]
fn an_open_importer_makes_the_member_rename_fail_closed_without_the_table() {
    const LIB_TEXT: &str = "export class Box {\n  run() {}\n}\n";
    const PAGE_TEXT: &str = "import { Box } from '../lib';\nexport const n = new Box().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, LIB_TEXT);
    let page = project.open(MEMBER_PAGE_REL, PAGE_TEXT);
    let member = position_of(LIB_TEXT, "run", 0);

    let before = project.snapshot();
    assert!(
        rename_requires_complete_project(&before, &lib_uri, member),
        "the member's edit set reaches the open importer"
    );
    assert_eq!(prepare_rename(&before, &lib_uri, member), None);
    assert_eq!(
        refusal(&before, &lib_uri, member, "go"),
        expected_refusal(&before, "run")
    );

    project.preload();
    let after = project.snapshot();
    assert!(
        rename_requires_complete_project(&after, &lib_uri, member),
        "the set crosses documents, so it is the table the answer is trusted against"
    );
    assert!(after.project_inputs_complete());
    let edit = renamed_edit(&after, &lib_uri, member, "go");
    assert_eq!(touched_uris(&edit), vec![lib_uri.clone(), page.clone()]);
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB_TEXT, "run", &[0], "go")
    );
    assert_eq!(
        edits_for(&edit, &page),
        text_edits(PAGE_TEXT, "run", &[0], "go")
    );
}

/// `R0-MEMBER-FACTORY-EXPRESSION` / `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`,
/// **resolved across documents**: a closed importer whose factory is
/// a function expression (`const make = () => new Box()`) or an object-literal
/// method (`const o = { make(): Box { … } }`) now proves the member's body, so
/// the page's `make().run()` joins the member's set and the page is edited like
/// any other readable receiver. This is the transition the two `fails_closed`
/// pins below no longer describe: they now carry a factory whose **body** hands
/// out a value no declaration spells.
#[test]
fn a_factory_expression_result_now_joins_the_member_across_files() {
    const ARROW_PAGE: &str = "import { Box } from '../lib';\nconst make = () => new Box();\nexport const n = make().run();\n";
    const METHOD_PAGE: &str = "import { Box } from '../lib';\nconst o = { make(): Box { return new Box(); } };\nexport const n = o.make().run();\n";
    for (label, page_text, access) in [
        ("arrow factory", ARROW_PAGE, 0usize),
        ("object-literal method", METHOD_PAGE, 0usize),
    ] {
        let mut project = Project::new();
        let lib_uri = project.open(MEMBER_LIB_REL, MEMBER_LIB_TEXT);
        let page = project.open(MEMBER_PAGE_REL, page_text);
        let member = position_of(MEMBER_LIB_TEXT, "run", 0);
        let before = project.snapshot();
        assert!(
            rename_requires_complete_project(&before, &lib_uri, member),
            "{label}: the page's use is in the file table, so the shape needs it"
        );
        assert!(
            refusal(&before, &lib_uri, member, "go").contains("project file table is incomplete"),
            "{label}: the incomplete answer is the table's"
        );
        project.preload();
        let after = project.snapshot();
        assert!(
            after.project_inputs_complete(),
            "{label}: the preload publishes the closed page"
        );
        let edit = renamed_edit(&after, &lib_uri, member, "go");
        assert_eq!(
            touched_uris(&edit),
            vec![lib_uri.clone(), page.clone()],
            "{label}: the factory result joins the member's set, so the page is edited"
        );
        assert_eq!(
            edits_for(&edit, &page),
            text_edits(page_text, "run", &[access], "go"),
            "{label}: the access's own token"
        );
    }
}

/// The **async** counterpart of
/// [`a_factory_expression_result_now_joins_the_member_across_files`]:
/// `const make = async () => new Box()` hands the page a `Promise<Box>`, so the
/// page's `make().run()` is not the member's access, and the precise identity
/// axis fails closed on the attribute instead of binding it
/// (`R0-MEMBER-FACTORY-EXPRESSION`). The shape refuses in **both** table states
/// — the refusal is the shape's, never the table's — for the concise arrow, the
/// block-bodied function expression and the **annotated** function expression
/// (the written-annotation door) alike.
#[test]
fn an_async_factory_expression_result_never_joins_the_member_across_files() {
    const ASYNC_ARROW_PAGE: &str = "import { Box } from '../lib';\nconst make = async () => new Box();\nexport const n = make().run();\n";
    const ASYNC_FUNCTION_PAGE: &str = "import { Box } from '../lib';\nconst make = async function () { return new Box(); };\nexport const n = make().run();\n";
    const ASYNC_ANNOTATED_FUNCTION_PAGE: &str = "import { Box } from '../lib';\nconst make = async function (): Box { return new Box(); };\nexport const n = make().run();\n";
    for (label, page_text) in [
        ("async arrow factory", ASYNC_ARROW_PAGE),
        ("async function expression factory", ASYNC_FUNCTION_PAGE),
        (
            "async annotated function expression factory",
            ASYNC_ANNOTATED_FUNCTION_PAGE,
        ),
    ] {
        let mut project = Project::new();
        let lib_uri = project.open(MEMBER_LIB_REL, MEMBER_LIB_TEXT);
        // The page is **open** and published, so the incomplete table already
        // holds the candidate: a shape refusal, not a table refusal.
        project.open(MEMBER_PAGE_REL, page_text);
        project.publish(MEMBER_PAGE_REL);
        let member = position_of(MEMBER_LIB_TEXT, "run", 0);
        let incomplete = project.snapshot();
        project.preload();
        let complete = project.snapshot();
        for (state, snapshot) in [("incomplete", &incomplete), ("preloaded", &complete)] {
            assert!(
                rename_requires_complete_project(snapshot, &lib_uri, member),
                "{label} [{state}]: the candidate's membership cannot be decided"
            );
            assert_eq!(
                prepare_rename(snapshot, &lib_uri, member),
                None,
                "{label} [{state}]: prepareRename must refuse what rename refuses"
            );
            let message = refusal(snapshot, &lib_uri, member, "go");
            assert!(
                !message.contains("project file table is incomplete"),
                "{label} [{state}]: the refusal is the shape's, not the table's: {message}"
            );
        }
    }
}

/// A page that binds the class and carries a same-named access this model
/// cannot decide — a factory written as a function expression whose body hands
/// out a value no declaration spells (`() => pick()` with `pick` a number). The
/// shape refuses by shape in **both** table states rather than answer a set that
/// would leave the access stale. A receiver whose own annotation proves the body
/// (`b: Box`) is proved and answered; the set crosses documents, so the
/// incomplete table refuses it with the table's message. The readable factory
/// expression (`() => new Box()`) is the case
/// [`a_factory_expression_result_now_joins_the_member_across_files`] covers.
#[test]
fn an_unprovable_member_use_in_an_importing_file_fails_closed() {
    // The **declared-type** parameter is provable: the receiver's own
    // annotation (`b: Box`) proves the body, so the use joins the member's set.
    // The set crosses documents, so the table decides: refused while the open
    // importer's table is unproven, answered on the preloaded one.
    const DECLARED_TYPE_PAGE: &str =
        "import { Box } from '../lib';\nexport function f(b: Box) { return b.run(); }\n";
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, MEMBER_LIB_TEXT);
    let page_uri = project.open(MEMBER_PAGE_REL, DECLARED_TYPE_PAGE);
    let member = position_of(MEMBER_LIB_TEXT, "run", 0);
    let before = project.snapshot();
    assert!(
        rename_requires_complete_project(&before, &lib_uri, member),
        "the page's use is in the file table: the shape needs the table"
    );
    assert!(
        refusal(&before, &lib_uri, member, "go").contains("project file table is incomplete"),
        "the incomplete answer is the table's"
    );
    project.preload();
    let after = project.snapshot();
    let edit = renamed_edit(&after, &lib_uri, member, "go");
    assert_eq!(
        touched_uris(&edit),
        vec![lib_uri.clone(), page_uri.clone()],
        "a receiver whose declared type is the body is provable"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(DECLARED_TYPE_PAGE, "run", &[0], "go"),
        "the declared-type parameter's use is part of the member's set"
    );

    // A receiver that really is undecidable: a factory written as a **function
    // expression** whose body hands out a value no declaration spells
    // (`pick` is a number). Reading the initializer
    //  proves ` => new Box`; the
    // shape here has no result to read, so it refuses by shape in **both** table
    // states rather than answer a set that would leave the access stale.
    let shape = "a factory expression whose result no declaration spells";
    let page_text = "import { Box } from '../lib';\nfunction pick(): number { return 1; }\nconst make = () => pick();\nexport function f() { return make().run(); }\n";
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, MEMBER_LIB_TEXT);
    // The page is **open**, so the incomplete table already holds the
    // candidate: a closed importer is invisible until the preload.
    project.open(MEMBER_PAGE_REL, page_text);
    // Publish the page's closure: the undecidable-factory refusal is the
    // *shape's* in both table states, and the published table is what lets the
    // shape analysis reach that verdict instead of refusing for want of inputs
    // (`R1-NO-QUERY-IO`).
    project.publish(MEMBER_PAGE_REL);
    let member = position_of(MEMBER_LIB_TEXT, "run", 0);
    let incomplete = project.snapshot();
    project.preload();
    let complete = project.snapshot();
    for (state, snapshot) in [("incomplete", &incomplete), ("preloaded", &complete)] {
        assert!(
            rename_requires_complete_project(snapshot, &lib_uri, member),
            "{shape} [{state}]: the candidate's membership cannot be decided"
        );
        assert_eq!(
            prepare_rename(snapshot, &lib_uri, member),
            None,
            "{shape} [{state}]: prepareRename must refuse what rename refuses"
        );
        let message = refusal(snapshot, &lib_uri, member, "go");
        assert!(
            !message.contains("project file table is incomplete"),
            "{shape} [{state}]: the refusal is the shape's, not the table's: {message}"
        );
    }
}

/// The member refusal over the wire, on a **complete** project: the page
/// carries a same-named access this model cannot decide — a factory written as a
/// function expression whose body hands out a value no declaration spells
/// (`const make = () => pick(); make().run()` with `pick` a number). The client
/// must receive a `RequestFailed` error whose message is the shape's — never the
/// table's — with no `result` and no edit payload at any depth, and
/// `prepareRename` must answer `null`: a refusal that reaches the editor instead
/// of a partial WorkspaceEdit. The **readable** factory expression
/// (`const make = () => new Box();`) answers the full set instead and is covered
/// by [`a_factory_expression_result_now_joins_the_member_across_files`].
#[test]
fn the_server_refuses_an_unprovable_member_use_with_no_edit_payload() {
    const MEMBER_TEXT: &str = "export class Box {\n  run() {}\n}\n";
    const MEMBER_PAGE_TEXT: &str = concat!(
        "import { Box } from '../member';\n",
        "function pick(): number { return 1; }\n",
        "const make = () => pick();\n",
        "export function f() { return make().run(); }\n",
    );
    let fixture = server_fixture();
    let member = fixture.root.join("entry/src/main/ets/member.ets");
    let member_page = fixture.root.join("entry/src/main/ets/pages/member.ets");
    std::fs::write(&member, MEMBER_TEXT).expect("member");
    std::fs::write(&member_page, MEMBER_PAGE_TEXT).expect("member page");
    fixture.io.add_file(&member, MEMBER_TEXT);
    fixture.io.add_file(&member_page, MEMBER_PAGE_TEXT);
    let (client, handle) = spawn_server(&fixture, fixture.io.clone());
    initialize(&client, &fixture.root);
    did_open(&client, &member, MEMBER_TEXT);

    let position = position_of(MEMBER_TEXT, "run", 0);
    client
        .sender
        .send(prepare_rename_request(2, &member, position))
        .unwrap();
    assert_eq!(
        receive_response(&client, 2)
            .response_result
            .expect("prepareRename always answers"),
        serde_json::Value::Null,
        "prepareRename refuses exactly what rename refuses"
    );

    client
        .sender
        .send(rename_request(3, &member, position, "go"))
        .unwrap();
    let response = receive_response(&client, 3);
    let raw = serde_json::to_value(&response).expect("serialize the response");
    let error = response
        .response_result
        .expect_err("an undecidable member access answers an error, never a partial edit");
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(
        error.message.contains("cannot be resolved to this member"),
        "the message names the shape: {}",
        error.message
    );
    assert!(
        !error.message.contains("project file table is incomplete"),
        "the project is complete here: the refusal must not blame the table: {}",
        error.message
    );
    assert!(
        raw.get("result").is_none() && !contains_edit_payload(&raw),
        "no edit payload may survive the member refusal: {raw}"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ============ member occurrence sets are read by proof, not spelling ============

/// A member's occurrence set is read by **proof**, not by spelling: a
/// same-named property access in the declaring file joins the member's set only
/// when its receiver is provably the member's own type body.
///
/// The receiver `o` is a local object literal, and this layer has no type
/// inference: the access is **not provable**, so it keeps the historical lexical
/// rule — which is exactly what shields it here (the module-scope `size` owns
/// the token). A refusal instead would refuse a rename the reference answers
/// with an edit.
///
/// The member's owning body is exported, so the *incomplete* table refuses
/// before the receiver question is ever reached; the reference's `{2+2}` set is
/// the complete table's answer below.
#[test]
fn an_unprovable_receiver_stays_out_of_the_member_set() {
    const SOURCE: &str = concat!(
        "const size = 1;\n",
        "export class Box {\n",
        "  size() {}\n",
        "}\n",
        "const o = { size: 1 };\n",
        "export const n = o.size + size;\n",
    );
    let member = position_of(SOURCE, "size() {}", 0);
    let incomplete = document_snapshot(SOURCE);
    assert_refused_without_table(&incomplete, PAGE_URI, member, "size", "extent");

    let snapshot = preloaded_document_snapshot(SOURCE);
    assert!(
        rename_requires_complete_project(&snapshot, PAGE_URI, member),
        "the shape's answer is table-independent"
    );
    assert!(
        prepare_rename(&snapshot, PAGE_URI, member).is_some(),
        "and the position is still offered"
    );
    let edit = renamed_edit(&snapshot, PAGE_URI, member, "extent");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SOURCE, "size", &[1], "extent"),
        "the false edit is repaired: `o.size` at 5+19 is `o`'s property, not \
         `Box.size`; the reference rewrites the member's own declaration only"
    );
    // The module-scope declaration, its use and the object key stay out.
    let actual = edits_for(&edit, PAGE_URI);
    for out in text_edits(SOURCE, "size", &[0, 2, 3, 4], "extent") {
        assert!(
            !actual.iter().any(|edit| edit.range == out.range),
            "the unrelated token at {:?} stays out",
            out.range.start
        );
    }
    // The applied source still resolves `o.size`: the literal keeps both of its
    // own spellings.
    let applied = applied_source(SOURCE, &edit, PAGE_URI);
    assert!(
        applied.contains("const o = { size: 1 };") && applied.contains("o.size + size;"),
        "the literal's key and access keep their spelling: {applied}"
    );
}

/// The mirrors of the same rule: the receivers this layer **can** prove keep the
/// member's use in the set, whatever lexical declaration shares the name — the
/// member's own body (`this.m`, `this?.m`), the body's name (`new Box().m`,
/// `Box.m`), and a receiver whose own declaration proves its type (`b.m` with
/// `b: Box`, `const b = new Box()`). Each row is the reference's set: the
/// member's declaration token plus its one use, with the module-scope
/// declaration untouched. Every row's body is exported, so the incomplete table
/// refuses the rename and the preload is what answers the set.
#[test]
fn a_provable_receiver_keeps_the_members_use_in_the_set() {
    struct Case {
        shape: &'static str,
        source: &'static str,
        /// The member's own tokens (occurrence indices of `run`).
        member: &'static [usize],
    }
    let cases = [
        Case {
            shape: "`this.run()`",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() { return this.run(); }\n}\nexport const u = run;\n",
            member: &[1, 2],
        },
        Case {
            shape: "`this?.run()`",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() { return this?.run(); }\n}\n",
            member: &[1, 2],
        },
        Case {
            shape: "an optional call (`this.run?.()`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() { return this.run?.(); }\n}\n",
            member: &[1, 2],
        },
        Case {
            shape: "`new Box().run()`",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() { return new Box().run(); }\n}\nexport const u = run;\n",
            member: &[1, 2],
        },
        Case {
            shape: "the static `Box.run()`",
            source: "const run = 1;\nexport class Box {\n  static run() {}\n}\nexport const u = Box.run();\n",
            member: &[1, 2],
        },
        Case {
            shape: "a declared-type parameter (`b: Box`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n}\nexport function f(b: Box) { return b.run(); }\n",
            member: &[1, 2],
        },
        Case {
            shape: "a construction-typed local (`const b = new Box()`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n}\nconst b = new Box();\nexport const u = b.run();\n",
            member: &[1, 2],
        },
    ];
    for case in cases {
        let member = position_of(case.source, "run", case.member[0]);
        let incomplete = document_snapshot(case.source);
        assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");

        let snapshot = preloaded_document_snapshot(case.source);
        assert!(
            rename_requires_complete_project(&snapshot, PAGE_URI, member),
            "{}: the exported body's member needs the table",
            case.shape
        );
        let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
        assert_eq!(
            edits_for(&edit, PAGE_URI),
            text_edits(case.source, "run", case.member, "go2"),
            "{}: the proven receiver keeps the member's own use in the set",
            case.shape
        );
        let actual = edits_for(&edit, PAGE_URI);
        for module_scope in text_edits(case.source, "run", &[0], "go2") {
            assert!(
                !actual.iter().any(|edit| edit.range == module_scope.range),
                "{}: the module-scope declaration stays out",
                case.shape
            );
        }
    }
}

/// The **object pattern** and **string-key** spellings of a member: `const { m }
/// = new Box()` and `new Box()['m']` are uses of the member, and the reference
/// rewrites both. A candidate rule that read only `receiver.name` left both
/// spellings stale in **every** table state with no refusal — the silent partial
/// edit the member rule forbids.
///
/// A shorthand pattern key spells the member *and* the local it binds, so its
/// edit keeps the local: the answer writes `new_name: m` (`{ m: local }` and the
/// string keys are plain rewrites). The member's own declaration is in every
/// row, and the local binding's own uses are not (they name a different symbol).
///
/// Every row's owning body is exported, so the incomplete table refuses the
/// rename and the preload answers the reference's exact set.
#[test]
fn an_object_pattern_and_a_string_key_are_member_spellings() {
    struct Case {
        shape: &'static str,
        source: &'static str,
        /// `(occurrence of the name, new text)` per edit, in source order.
        edits: &'static [(usize, &'static str)],
    }
    let cases = [
        Case {
            shape: "a shorthand destructuring key",
            source: "export class Box {\n  run() {}\n}\nexport const { run } = new Box();\n",
            edits: &[(0, "go2"), (1, "go2: run")],
        },
        Case {
            shape: "a renamed destructuring key",
            source: "export class Box {\n  run() {}\n}\nexport const { run: local } = new Box();\nexport const u = local;\n",
            edits: &[(0, "go2"), (1, "go2")],
        },
        Case {
            shape: "a destructuring key with a default",
            source: "export class Box {\n  run() {}\n}\nexport const { run = 1 } = new Box();\n",
            edits: &[(0, "go2"), (1, "go2: run")],
        },
        Case {
            shape: "a single-quoted string key",
            source: "export class Box {\n  run() {}\n}\nexport const u = new Box()['run'];\n",
            edits: &[(0, "go2"), (1, "go2")],
        },
        Case {
            shape: "a double-quoted string key",
            source: "export class Box {\n  run() {}\n}\nexport const u = new Box()[\"run\"];\n",
            edits: &[(0, "go2"), (1, "go2")],
        },
        Case {
            shape: "a destructuring key of a construction-typed local",
            source: "export class Box {\n  run() {}\n}\nconst b = new Box();\nexport const { run } = b;\n",
            edits: &[(0, "go2"), (1, "go2: run")],
        },
        Case {
            shape: "a destructuring parameter typed as the body",
            source: "export class Box {\n  run() {}\n}\nexport function f({ run }: Box) { return run; }\n",
            edits: &[(0, "go2"), (1, "go2: run")],
        },
    ];
    for case in cases {
        let member = position_of(case.source, "run", 0);
        let incomplete = document_snapshot(case.source);
        assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");

        let snapshot = preloaded_document_snapshot(case.source);
        assert!(
            rename_requires_complete_project(&snapshot, PAGE_URI, member),
            "{}: the exported body's member needs the table",
            case.shape
        );
        let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
        let expected: Vec<lsp_types::TextEdit> = case
            .edits
            .iter()
            .map(|(occurrence, new_text)| {
                let start = offset_of(case.source, "run", *occurrence);
                lsp_types::TextEdit {
                    range: lsp_types::Range {
                        start: position_at(case.source, start),
                        end: position_at(case.source, start + "run".len()),
                    },
                    new_text: (*new_text).to_string(),
                }
            })
            .collect();
        assert_eq!(
            edits_for(&edit, PAGE_URI),
            expected,
            "{}: the member's declaration and the spelling, and nothing else",
            case.shape
        );
    }
}

/// The same spellings across files, with the receiver proven by the import: on a
/// **complete** table the page's pattern key or string key joins the member's
/// set; without the table the set crosses documents, so the rename refuses with
/// the table's message instead of answering the declaring file alone — the
/// fail-closed/covers-the-table pair every cross-file member use obeys.
#[test]
fn a_member_spelling_in_another_file_is_covered_on_a_complete_table() {
    let cases = [
        (
            "a destructuring key",
            "import { Box } from '../lib';\nexport const { run } = new Box();\n",
            15,
            "go2: run",
        ),
        (
            "a string key",
            "import { Box } from '../lib';\nexport const u = new Box()['run'];\n",
            28,
            "go2",
        ),
    ];
    for (shape, page_text, column, new_text) in cases {
        let mut project = Project::new();
        let lib_uri = project.open(MEMBER_LIB_REL, MEMBER_LIB_TEXT);
        // An **open** importer: the incomplete table already holds the page, so
        // the answer is decided by the table's completeness.
        let page_uri = project.open(MEMBER_PAGE_REL, page_text);
        let member = position_of(MEMBER_LIB_TEXT, "run", 0);

        let before = project.snapshot();
        assert!(
            rename_requires_complete_project(&before, &lib_uri, member),
            "{shape}: the page's use is in the file table, so the shape needs the table"
        );
        assert!(
            refusal(&before, &lib_uri, member, "go").contains("project file table is incomplete"),
            "{shape}: the incomplete answer is the table's, never a partial edit"
        );

        project.preload();
        let after = project.snapshot();
        let edit = renamed_edit(&after, &lib_uri, member, "go2");
        assert_eq!(
            touched_uris(&edit),
            vec![lib_uri.clone(), page_uri.clone()],
            "{shape}: the declaring file and the importer"
        );
        assert_eq!(
            edits_for(&edit, &page_uri),
            vec![lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 1,
                        character: column,
                    },
                    end: lsp_types::Position {
                        line: 1,
                        character: column + 3,
                    },
                },
                new_text: new_text.to_string(),
            }],
            "{shape}: the page's spelling is rewritten (the local kept for a shorthand key)"
        );
    }
}

/// The other side of the spelling rule: a pattern key or string key whose
/// **value or type source** this layer cannot resolve is refused, in both table
/// states, with a message that names the candidate — never answered as a partial
/// edit. The shapes below have a source (`= other`, `b['run']`), so they *may*
/// be the member; `function f({ run })` has none and is not a candidate (no
/// value or type relates an untyped pattern to a member).
#[test]
fn an_undecidable_member_spelling_fails_closed() {
    let cases = [
        (
            "a destructuring key of an unresolved value",
            "export class Box {\n  run() {}\n}\nconst other = { run() {} };\nexport const { run } = other;\n",
            2,
        ),
        (
            "a string key on an unresolvable receiver",
            "export class Box {\n  run() {}\n}\nexport function f(b: unknown) { return b['run']; }\n",
            1,
        ),
    ];
    for (shape, source, occurrence) in cases {
        let member = position_of(source, "run", 0);
        let position = position_of(source, "run", occurrence);
        for snapshot in [
            document_snapshot(source),
            preloaded_document_snapshot(source),
        ] {
            assert!(
                rename_requires_complete_project(&snapshot, PAGE_URI, member),
                "{shape}: the undecidable spelling is in the declaring file"
            );
            assert_eq!(
                prepare_rename(&snapshot, PAGE_URI, member),
                None,
                "{shape}: prepareRename refuses what rename refuses"
            );
            let message = refusal(&snapshot, PAGE_URI, member, "go");
            assert!(
                message.contains("cannot be resolved to this member"),
                "{shape}: the refusal names the shape: {message}"
            );
            assert!(
                !message.contains("project file table is incomplete"),
                "{shape}: and it never blames a table the fixture keeps whole: {message}"
            );
            assert!(
                message.contains(&format!(":{}+{}", position.line, position.character)),
                "{shape}: the candidate's location is reported: {message}"
            );
        }
    }

    // A pattern with **no** source is not a candidate at all: the reference
    // cannot relate an untyped destructuring parameter to the member either, so
    // the rename keeps answering (and the key stays out of the set). The body is
    // exported, though, so the *incomplete* table refuses for the table's reason
    // and the preload answers the member's declaration token.
    const UNSOURCED: &str =
        "export class Box {\n  run() {}\n}\nexport function f({ run }) { return run; }\n";
    let member = position_of(UNSOURCED, "run", 0);
    let incomplete = document_snapshot(UNSOURCED);
    assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");

    let snapshot = preloaded_document_snapshot(UNSOURCED);
    assert!(
        rename_requires_complete_project(&snapshot, PAGE_URI, member),
        "the shape's answer is table-independent"
    );
    let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(UNSOURCED, "run", &[0], "go2"),
        "the key and the local's use name a different symbol"
    );
}

/// The residual for the **declaring file's** unprovable accesses: when a
/// same-named lexical binding claims the token of a genuine use whose receiver
/// has no readable type source, the use keeps its old name and the rename still
/// answers — refusing the declaring file's unprovable accesses would refuse the
/// reference's own answer for that fixture.
///
/// The **factory-result** partner this test used to carry (`export function
/// g(): Box` + `const b = g(); b.run()`) left when the value-export route was
/// arbitrated: the declaring module publishes a value of the member's body
/// through `g`, so the shape is refused in **both** table states and there is no
/// longer an answered rename for the miss to hide in. It is pinned at that
/// stronger contract in
/// [`a_factory_result_receiver_is_refused_through_its_exported_function`].
///
/// The owning body is exported, so the incomplete table refuses this shape for
/// the body's export edge; the complete table's answer is below.
///
/// The subclass's `this.run()` is read through the **heritage clause** as a type
/// source (`Sub extends Box` names the member's own body), so the complete table
/// answers the reference's set — the member declaration `2:2` and the subclass's
/// use `5:21`, and nothing else (`run` at module scope is a different symbol and
/// stays out). The incomplete table keeps refusing, and the refusal is the
/// **table's**, which is the honest answer once the shape itself is decidable.
#[test]
fn a_subclass_this_receiver_is_proved_rather_than_left_stale() {
    const SOURCE: &str = "const run = 1;\nexport class Box {\n  run() {}\n}\nexport class Sub extends Box {\n  go() { return this.run(); }\n}\nexport const u = run;\n";
    let member = position_of(SOURCE, "run", 1);
    let incomplete = document_snapshot(SOURCE);
    assert!(
        rename_requires_complete_project(&incomplete, PAGE_URI, member),
        "the exported body's member still needs the table"
    );
    assert_eq!(
        prepare_rename(&incomplete, PAGE_URI, member),
        None,
        "prepareRename answers null rather than inviting a refused rename"
    );
    assert_eq!(
        refusal(&incomplete, PAGE_URI, member, "go2"),
        expected_refusal(&incomplete, "run"),
        "the incomplete answer is the table's: the shape itself is decidable now"
    );

    let snapshot = preloaded_document_snapshot(SOURCE);
    assert!(
        rename_requires_complete_project(&snapshot, PAGE_URI, member),
        "the exported body's member needs the table"
    );
    let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SOURCE, "run", &[1, 2], "go2"),
        "the heritage clause proves the subclass's `this`: declaration + use, nothing else"
    );
    assert!(
        !needs_complete_table(&snapshot, PAGE_URI, member),
        "on a complete table the shape is answered, not refused"
    );

    // The importing-file form: the page is **open**, so its heritage clause is
    // readable and the chain crosses the import binding.
    const PAGE_TEXT: &str = "import { Box } from '../lib';\nexport class Sub extends Box {\n  go() { return this.run(); }\n}\n";
    const LIB_TEXT: &str = "export class Box {\n  run() {}\n}\n";
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, LIB_TEXT);
    let page_uri = project.open(MEMBER_PAGE_REL, PAGE_TEXT);
    let cross = position_of(LIB_TEXT, "run", 0);
    let incomplete = project.snapshot();
    project.preload();
    let complete = project.snapshot();
    assert!(
        rename_requires_complete_project(&incomplete, &lib_uri, cross),
        "the exported body needs the table"
    );
    assert!(
        refusal(&incomplete, &lib_uri, cross, "go2").contains("project file table is incomplete"),
        "the incomplete answer is the table's"
    );
    let edit = renamed_edit(&complete, &lib_uri, cross, "go2");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the declaring file's member and the importing file's subclass `this`"
    );
    assert_eq!(
        edits_for(&edit, &page_uri),
        text_edits(PAGE_TEXT, "run", &[0], "go2"),
        "the page's own `this.run()` is the one rewritten there"
    );
}

/// The **factory-result receiver** after split the value-export
/// arbitration by which question the route answers: the declaring module exports
/// `g`, whose return annotation proves it hands out instances of the member's
/// body, and the receiver is bound one step from the call (`const b = g();
/// b.run()`). The occurrence scan reads that chain back through the import
/// binding, so the route is the **file table's** question — the incomplete
/// snapshot refuses with the table's own message, and the preloaded one answers
/// the member's own in-file occurrences exactly, never a set that leaves a
/// genuine use behind. The same choice the contract now makes for
/// `export function make(): Box`; `export const box = new Box()` keeps the
/// shape refusal.
#[test]
fn a_factory_result_receiver_is_refused_through_its_exported_function() {
    const SOURCE: &str = "const run = 1;\nexport class Box {\n  run() {}\n}\nexport function g(): Box { return new Box(); }\nconst b = g();\nexport const u = b.run();\n";
    const SHIELDED_LOCAL: &str = "export class Box {\n  run() {}\n}\nexport function g(): Box { return new Box(); }\nexport function h() {\n  const run = 1;\n  const b = g();\n  return b.run() + run;\n}\n";
    const SHIELDED_PARAMETER: &str = "export class Box {\n  run() {}\n}\nexport function g(): Box { return new Box(); }\nexport function h(run: number) {\n  const b = g();\n  return b.run() + run;\n}\n";
    let cases = [
        ("the bare factory result", SOURCE, 1, &[1, 2][..]),
        (
            "a factory result shielded by a body-local binding",
            SHIELDED_LOCAL,
            0,
            &[0, 2][..],
        ),
        (
            "a factory result shielded by a parameter",
            SHIELDED_PARAMETER,
            0,
            &[0, 2][..],
        ),
    ];
    for (shape, source, anchor, answered) in cases {
        let member = position_of(source, "run", anchor);
        let incomplete = document_snapshot(source);
        assert!(
            rename_requires_complete_project(&incomplete, PAGE_URI, member),
            "[incomplete/{shape}]: `g` is a value route to the member, so the predicate must need the table"
        );
        assert_eq!(
            prepare_rename(&incomplete, PAGE_URI, member),
            None,
            "[incomplete/{shape}]: prepareRename answers null rather than inviting a refused rename"
        );
        assert!(
            refusal(&incomplete, PAGE_URI, member, "go2")
                .contains("project file table is incomplete"),
            "[incomplete/{shape}]: the call-result route is the table's question, not the shape's"
        );

        let preloaded = preloaded_document_snapshot(source);
        assert!(preloaded.project_inputs_complete());
        assert!(
            rename_requires_complete_project(&preloaded, PAGE_URI, member),
            "[preloaded/{shape}]: the route still needs the table"
        );
        let edit = renamed_edit(&preloaded, PAGE_URI, member, "go2");
        assert_eq!(
            touched_uris(&edit),
            vec![PAGE_URI.to_string()],
            "[preloaded/{shape}]: the set stays in the declaring file"
        );
        assert_eq!(
            edits_for(&edit, PAGE_URI),
            text_edits(source, "run", answered, "go2"),
            "[preloaded/{shape}]: the declaration and the genuine receiver use, and no shield token"
        );
        assert_eq!(
            applied_source(source, &edit, PAGE_URI),
            {
                let mut expected = source.to_string();
                for occurrence in answered.iter().rev() {
                    let start = offset_of(source, "run", *occurrence);
                    expected.replace_range(start..start + "run".len(), "go2");
                }
                expected
            },
            "[preloaded/{shape}]: the applied text renames the member and leaves every shield alone"
        );
    }
}

/// The **value-binding** half of the same axis, kept beside the call-result row
/// so the pair reads as one contract: `export const box: Box = new
/// Box()` gives an importer `box.run()`, which the receiver proof cannot follow
/// to a body in any state, so the shape refusal stands in **both** table states
/// and the in-file receiver never answers alone.
#[test]
fn a_value_binding_receiver_is_refused_in_every_table_state() {
    const SOURCE: &str = "const run = 1;\nexport class Box {\n  run() {}\n}\nexport const box: Box = new Box();\nconst b = box;\nexport const u = b.run();\n";
    let member = position_of(SOURCE, "run", 1);
    for (state, snapshot) in [
        ("incomplete", document_snapshot(SOURCE)),
        ("preloaded", preloaded_document_snapshot(SOURCE)),
    ] {
        assert_eq!(
            snapshot.project_inputs_complete(),
            state == "preloaded",
            "[{state}]: the fixture's table state"
        );
        assert!(
            rename_requires_complete_project(&snapshot, PAGE_URI, member),
            "[{state}]: the value binding is a route to the member, so the predicate needs the table"
        );
        assert_eq!(
            prepare_rename(&snapshot, PAGE_URI, member),
            None,
            "[{state}]: prepareRename answers null rather than inviting a refused rename"
        );
        assert_eq!(
            refusal(&snapshot, PAGE_URI, member, "go2"),
            value_export_refusal("run", "box"),
            "[{state}]: the value binding keeps the shape-level refusal, not the table's"
        );
    }
}

// ------------------------------------- the `this` boundary and the proof

/// The **`this` boundary**: the receiver proof of a `this.m` spelling must read
/// the *innermost* `this`-binding body, not the declaring type body's span. A
/// `this` inside a nested class, an object literal's method or a plain function
/// belongs to that body, so it is **excluded** (no edit, no refusal — the
/// reference's own answer: each fixture answers the member's own declaration
/// token alone, at `lib.ets:2+2`).
///
/// A `this` in the member's own body — including an arrow inside it, a bare
/// block, a parameter default, a getter and a static method — is the control and
/// keeps its use (see [`the_member_bodys_this_keeps_its_use_in_the_set`]).
///
/// The owning body is exported in every fixture, so the excluded-token answer is
/// the **complete** table's; the incomplete table refuses for the body's export
/// edge.
#[test]
fn the_this_proof_stops_at_an_intervening_body() {
    const NESTED_CLASS: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  go() {\n",
        "    class Inner {\n",
        "      m() { return this.run(); }\n",
        "    }\n",
        "    return new Inner().m();\n",
        "  }\n",
        "}\n",
    );
    const OBJECT_LITERAL: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  go() {\n",
        "    const o = { m() { return this.run(); } };\n",
        "    return o.m();\n",
        "  }\n",
        "}\n",
    );
    const FUNCTION_EXPRESSION: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  go() { function f() { return this.run(); } return f(); }\n",
        "}\n",
    );
    const NESTED_CLASS_OWN: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  go() {\n",
        "    class Inner {\n",
        "      run() {}\n",
        "      m() { return this.run(); }\n",
        "    }\n",
        "    return new Inner().m();\n",
        "  }\n",
        "}\n",
    );
    const OBJECT_LITERAL_OWN: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  go() {\n",
        "    const o = { run() {}, m() { return this.run(); } };\n",
        "    return o.m();\n",
        "  }\n",
        "}\n",
    );
    let cases: &[(&str, &str, &str)] = &[
        (
            "a class declared inside a method body",
            NESTED_CLASS,
            "`this` there is `Inner`'s instance",
        ),
        (
            "an object literal's method",
            OBJECT_LITERAL,
            "`this` there is the object literal",
        ),
        (
            "a plain function inside the body",
            FUNCTION_EXPRESSION,
            "`this` there is dynamic, not the instance",
        ),
        (
            "a nested class declaring its own same-named member",
            NESTED_CLASS_OWN,
            "`this` there reads `Inner.run`",
        ),
        (
            "an object literal declaring its own same-named member",
            OBJECT_LITERAL_OWN,
            "`this` there is the object literal's own member",
        ),
    ];
    for (shape, source, reason) in cases {
        let member = position_of(source, "run", 0);
        let incomplete = document_snapshot(source);
        assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");

        let snapshot = preloaded_document_snapshot(source);
        assert!(
            rename_requires_complete_project(&snapshot, PAGE_URI, member),
            "{shape}: the exported body's member needs the table"
        );
        let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
        assert_eq!(
            edits_for(&edit, PAGE_URI),
            text_edits(source, "run", &[0], "go2"),
            "{shape}: the member's own declaration token alone ({reason})"
        );
    }
}

/// The control of the pin above: every `this` that **is** the member's own
/// receiver keeps its use in the set, so the boundary cannot be satisfied by
/// dropping `this` support. Each row is the reference's set: the member's
/// declaration token plus the one use. Every row's body is exported, so the
/// incomplete table refuses and the preload answers this set.
#[test]
fn the_member_bodys_this_keeps_its_use_in_the_set() {
    struct Case {
        shape: &'static str,
        source: &'static str,
        /// The member's own tokens (occurrence indices of `run`).
        member: &'static [usize],
    }
    let cases = [
        Case {
            shape: "an arrow inside the member's body",
            source: "export class Box {\n  run() {}\n  go() { const f = () => this.run(); return f(); }\n}\n",
            member: &[0, 1],
        },
        Case {
            shape: "a bare statement block inside the body",
            source: "export class Box {\n  run() {}\n  go() { if (true) { return this.run(); } return 0; }\n}\n",
            member: &[0, 1],
        },
        Case {
            shape: "the member's own parameter default",
            source: "export class Box {\n  run() {}\n  go(x = this.run()) { return x; }\n}\n",
            member: &[0, 1],
        },
        Case {
            shape: "a getter's body",
            source: "export class Box {\n  run() {}\n  get g() { return this.run(); }\n}\n",
            member: &[0, 1],
        },
        Case {
            shape: "a static method's `this` over a static member",
            source: "export class Box {\n  static run() {}\n  static s() { return this.run(); }\n}\n",
            member: &[0, 1],
        },
    ];
    for case in cases {
        let member = position_of(case.source, "run", case.member[0]);
        let incomplete = document_snapshot(case.source);
        assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");

        let snapshot = preloaded_document_snapshot(case.source);
        assert!(
            rename_requires_complete_project(&snapshot, PAGE_URI, member),
            "{}: the exported body's member needs the table",
            case.shape
        );
        let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
        assert_eq!(
            edits_for(&edit, PAGE_URI),
            text_edits(case.source, "run", case.member, "go2"),
            "{}: the use belongs to the member",
            case.shape
        );
    }
}

/// Only a **top-level** object pattern key is a member spelling. `const { a: {
/// run } } = new Box()` binds a key of `Box.a`'s object, a different symbol, so
/// the nested key is not a candidate at all: it is neither edited (the false
/// edit a span-based walk measured) nor refused (the shape can be decided — the
/// reference answers the declaration alone at `lib.ets:1+2`). The top-level row
/// is the control that keeps the spelling itself.
///
/// "Not refused" is the spelling rule's answer on a **complete** table: the
/// member's owning body is exported, so the incomplete table refuses both rows
/// for the body's export edge.
#[test]
fn a_nested_pattern_key_is_not_a_member_spelling() {
    const NESTED: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  a = { run() {} };\n",
        "}\n",
        "const { a: { run } } = new Box();\n",
        "export const u = run;\n",
    );
    let member = position_of(NESTED, "run", 0);
    let incomplete = document_snapshot(NESTED);
    assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");

    let snapshot = preloaded_document_snapshot(NESTED);
    assert!(
        rename_requires_complete_project(&snapshot, PAGE_URI, member),
        "the exported body's member needs the table"
    );
    let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(NESTED, "run", &[0], "go2"),
        "the key at 4+13 destructures `Box.a`'s object, not `Box`"
    );

    // The control: the same name one level up is the member's own key.
    const TOP_LEVEL: &str =
        "export class Box {\n  run() {}\n}\nconst { run } = new Box();\nexport const u = run;\n";
    let member = position_of(TOP_LEVEL, "run", 0);
    let incomplete = document_snapshot(TOP_LEVEL);
    assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");
    let edit = renamed_edit(
        &preloaded_document_snapshot(TOP_LEVEL),
        PAGE_URI,
        member,
        "go2",
    );
    let mut expected = text_edits(TOP_LEVEL, "run", &[0], "go2");
    expected.extend(text_edits(TOP_LEVEL, "run", &[1], "go2: run"));
    expected.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        expected,
        "a top-level shorthand key is still the member's spelling"
    );

    // The same walk in another file: the page's nested key is neither edited nor
    // a reason to refuse — the rename still answers the declaring file's token.
    const CROSS_PAGE: &str =
        "import { Box } from '../lib';\nexport const { a: { run } } = new Box();\n";
    let mut project = Project::new();
    let cross_uri = project.open(MEMBER_LIB_REL, NESTED);
    let page_uri = project.open(MEMBER_PAGE_REL, CROSS_PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let cross_member = position_of(NESTED, "run", 0);
    // The nested key adds no undecidable candidate: the shape is still answered
    // with a complete table (the table itself is needed only because the owning
    // body is exported), and the page contributes nothing.
    let edit = renamed_edit(&snapshot, &cross_uri, cross_member, "go2");
    assert!(
        edits_for(&edit, &page_uri).is_empty(),
        "the page's nested key is not a member spelling: {:?}",
        rendered(&edit)
    );
    assert!(
        edits_for(&edit, &cross_uri).contains(&text_edits(NESTED, "run", &[0], "go2")[0]),
        "the declaring file's own token is edited"
    );
}

/// The scope probe in `unplaced_shorthand_value` is load-bearing rather than
/// defensive. The nested pattern key `run` at `const { a: { run } }` sits in a
/// group the CST cannot place, so it reads as an unplaced shorthand; without the
/// probe it vetoes a **complete-table** rename of the unrelated member `Box.run`
/// (`rename` → `Ok(None)`, `prepare_rename` → `None`) before the member's own
/// refusal and answer are consulted. The key declares a local of its own, so the
/// binding rules decide it and it vetoes nothing.
#[test]
fn a_nested_pattern_key_binding_never_vetoes_a_member_rename() {
    const NESTED: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "  a = { run() {} };\n",
        "}\n",
        "const { a: { run } } = new Box();\n",
        "export const u = run;\n",
    );
    let member = position_of(NESTED, "run", 0);
    let snapshot = preloaded_document_snapshot(NESTED);
    assert!(
        rename_requires_complete_project(&snapshot, PAGE_URI, member),
        "the exported body's member needs the table"
    );
    assert!(
        prepare_rename(&snapshot, PAGE_URI, member).is_some(),
        "the nested pattern key must not veto the member's advertised rename"
    );
    assert_eq!(
        edits_for(&renamed_edit(&snapshot, PAGE_URI, member, "go2"), PAGE_URI),
        text_edits(NESTED, "run", &[0], "go2"),
        "the nested pattern key is a binding, so the member edit is still produced"
    );
}

/// A key bound by a `for (const { m } of xs)` (or `in`) head has **no readable
/// value source**: the pattern's own group is a declarator pattern, but the
/// declarator binds an element of an iterable whose element type this layer
/// cannot read. The shape therefore **fails closed** in both table states — the
/// silent partial edit of answering the declaring file's token while the page's
/// key kept the old name is the one outcome the member rule forbids.
///
/// The reference rewrites the key (`lib.ets:1+2..1+5` plus
/// `pages/page.ets:2+13..2+16` with `suffixText` `: run`), so the refusal is a
/// measured **miss**, not a free win.
#[test]
fn a_for_of_pattern_key_fails_closed() {
    const FOR_OF: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "}\n",
        "declare const boxes: Box[];\n",
        "for (const { run } of boxes) {\n",
        "  break;\n",
        "}\n",
    );
    const FOR_IN: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "}\n",
        "declare const table: Map<string, Box>;\n",
        "for (const { run } in table) {\n",
        "  break;\n",
        "}\n",
    );
    const ARRAY_ELEMENT: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "}\n",
        "declare const boxes: Box[];\n",
        "const [{ run }] = boxes;\n",
        "export const u = run;\n",
    );
    for (shape, source) in [
        ("for-of", FOR_OF),
        ("for-in", FOR_IN),
        ("array element", ARRAY_ELEMENT),
    ] {
        let member = position_of(source, "run", 0);
        for snapshot in [
            document_snapshot(source),
            preloaded_document_snapshot(source),
        ] {
            assert!(
                rename_requires_complete_project(&snapshot, PAGE_URI, member),
                "{shape}: the key's value source cannot be read"
            );
            let message = refusal(&snapshot, PAGE_URI, member, "go2");
            assert!(
                message.contains("cannot be resolved to this member"),
                "{shape}: the refusal names the shape: {message}"
            );
            assert!(
                !message.contains("project file table is incomplete"),
                "{shape}: and never blames the table: {message}"
            );
            assert_eq!(
                prepare_rename(&snapshot, PAGE_URI, member),
                None,
                "{shape}: prepareRename and rename agree"
            );
        }
    }
}

/// A receiver this layer can **prove** is another type body is *excluded*, not
/// refused: with `Other` a local type body of the same file whose header carries
/// no heritage clause, `new Other()` cannot produce the member's type body (nor
/// a subtype of it), so `c.run()` is not a member use and must not block the
/// rename. The reference answers the member's own declaration token alone
/// (`a.ets:1+2..1+5` for the declaring-file shape, `lib.ets:1+2..1+5` for the
/// importing one).
///
/// A receiver whose declaration **does** carry a heritage clause keeps failing
/// closed when this layer cannot follow the chain (`class Sub extends Box`).
///
/// The owning body is exported in every row, so these are the **complete**
/// table's answers: the incomplete table refuses them for the body's export
/// edge, whatever the receiver proves.
#[test]
fn a_provably_other_receiver_is_excluded_not_refused() {
    const IN_FILE: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "}\n",
        "export class Other {}\n",
        "const c = new Other();\n",
        "export const u = c.run();\n",
    );
    let member = position_of(IN_FILE, "run", 0);
    let incomplete = document_snapshot(IN_FILE);
    assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");

    let snapshot = preloaded_document_snapshot(IN_FILE);
    assert!(
        rename_requires_complete_project(&snapshot, PAGE_URI, member),
        "the exported body's member needs the table"
    );
    let edit = renamed_edit(&snapshot, PAGE_URI, member, "go2");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(IN_FILE, "run", &[0], "go2"),
        "`Other` is a local type body with no heritage clause: the access is excluded"
    );

    // The sharper in-file variant: `Other` declares its own `run`, so the
    // excluded access names a different symbol of a different body.
    const IN_FILE_OWN: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "}\n",
        "export class Other {\n",
        "  run() {}\n",
        "}\n",
        "const c = new Other();\n",
        "export const u = c.run();\n",
    );
    let member = position_of(IN_FILE_OWN, "run", 0);
    assert_refused_without_table(
        &document_snapshot(IN_FILE_OWN),
        PAGE_URI,
        member,
        "run",
        "go2",
    );
    let edit = renamed_edit(
        &preloaded_document_snapshot(IN_FILE_OWN),
        PAGE_URI,
        member,
        "go2",
    );
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(IN_FILE_OWN, "run", &[0], "go2"),
        "`Other.run` is a different body's member: the access is excluded"
    );

    // The heritage control: `Sub` may inherit the member, so its receiver stays
    // unprovable — and `new Sub()` is read through the declaring file's own
    // name, which is where the reference answers the use too.
    const HERITAGE: &str = concat!(
        "export class Box {\n",
        "  run() {}\n",
        "}\n",
        "export class Sub extends Box {}\n",
        "const c = new Sub();\n",
        "export const u = c.run();\n",
    );
    let member = position_of(HERITAGE, "run", 0);
    let incomplete = document_snapshot(HERITAGE);
    assert_refused_without_table(&incomplete, PAGE_URI, member, "run", "go2");
    let edit = renamed_edit(
        &preloaded_document_snapshot(HERITAGE),
        PAGE_URI,
        member,
        "go2",
    );
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(HERITAGE, "run", &[0, 1], "go2"),
        "an unreadable heritage keeps the historical lexical rule in the declaring file"
    );

    // The imported receiver: `new Other()` resolves through the page's own
    // import binding to the body `other.ets` declares, and that body's header
    // carries no heritage clause — so the access is *excluded by proof*, not
    // refused. The reference separates by declared type on this fixture: the
    // member's caret answers the declaring module's declaration alone
    // (`[1:2]`), while `Other`'s own caret answers its declaration and use
    // (`[1:2, 3:19]`).
    //
    // A name this file only imports **with** a heritage clause stays
    // undecidable.
    const LIB_TEXT: &str = "export class Box {\n  run() {}\n}\n";
    const OTHER_TEXT: &str = "export class Other {\n  run() {}\n}\n";
    const PAGE_TEXT: &str = concat!(
        "import { Box } from '../lib';\n",
        "import { Other } from '../other';\n",
        "const c = new Other();\n",
        "export const u = c.run();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB_TEXT);
    project.write("entry/src/main/ets/other.ets", OTHER_TEXT);
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", PAGE_TEXT);
    project.preload();
    let snapshot = project.snapshot();
    let member = position_of(LIB_TEXT, "run", 0);
    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, member),
        "the exported body's member still needs the table"
    );
    let edit = renamed_edit(&snapshot, &lib_uri, member, "go2");
    assert_eq!(
        touched_uris(&edit),
        vec![lib_uri.clone()],
        "`new Other()` is another body with no heritage clause: the access is excluded"
    );
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB_TEXT, "run", &[0], "go2")
    );
    assert!(
        edits_for(&edit, &page_uri).is_empty(),
        "the page's `c.run()` is not this member"
    );
}

// ==================== the object literal's `this` boundary ====================

/// An object literal binds `this` **only inside its methods and accessors**. A
/// `this` written anywhere else in the literal — an arrow property, a plain
/// property value, a computed key, any nesting of those — belongs to whatever
/// encloses the literal, exactly as an arrow's `this` does. A walk that stopped
/// at the literal group called the token a *different* `this`, so the token was
/// `Excluded`: the rename answered and the use kept the old name.
///
/// The reference answers, caret on the member declaration:
///
/// * **excluded before, included by the fix** — an expression-bodied arrow
///   property (`{2+2, 4+30}`), a braced arrow property (`{2+2, 4+39}`), a nested
///   literal's arrow property (`{2+2, 4+35}`), a plain property value
///   (`{2+2, 4+24}`), an arrow chain (`{2+2, 4+36}`), an arrow in an argument
///   list inside a property value (`{2+2, 4+38}`), a literal built inside an
///   arrow (`{2+2, 4+46}`), an arrow property in a class field initializer
///   (`{2+2, 3+22}`) and a computed key (`{2+2, 4+22}`);
/// * **excluded by both** (the literal *does* own these `this` tokens) — the
///   literal's method (`{2+2}`), its accessor (`{2+2}`) and a method's parameter
///   default (`{2+2}`), which the walk answers through the function-like arm
///   with the literal as owner;
/// * **included by both** (the controls the fix must not move) — an arrow in an
///   argument list (`{2+2, 4+30}`), an array-literal element arrow
///   (`{2+2, 4+26}`), the static method (`{2+9, 3+28}`), and the member's own
///   parameter default (`{2+2, 3+14}`) and bare block (`{2+2, 4+11}`). A
///   `static { … }` block instead belongs to the class's static side, so its
///   `this.run()` is a *static* member's use and stays out of an instance
///   member's set.
///
/// Every row's owning body is exported, so the answers above are the **complete**
/// table's: the incomplete table refuses each position for the body's export
/// edge before any `this` is decided.
#[test]
fn a_this_outside_a_literals_methods_belongs_to_the_enclosing_body() {
    struct Row {
        shape: &'static str,
        source: &'static str,
        /// The member's own tokens (occurrence indices of `run`).
        member: &'static [usize],
    }
    let rows = [
        Row {
            shape: "an expression-bodied arrow property (reference `{2+2, 4+30}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f: () => this.run() };\n    return o.f() + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a braced arrow property (reference `{2+2, 4+39}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f: () => { return this.run(); } };\n    return o.f() + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a nested literal's arrow property (reference `{2+2, 4+35}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { a: { f: () => this.run() } };\n    return o.a.f() + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a plain property value (reference `{2+2, 4+24}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f: this.run() };\n    return o.f + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "an arrow chain (reference `{2+2, 4+36}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f: () => () => this.run() };\n    return o.f()() + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "an arrow in an argument list inside a property value (reference `{2+2, 4+38}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f: [1].map(() => this.run()) };\n    return o.f + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a literal built inside an arrow (reference `{2+2, 4+46}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = [1].map((n) => ({ f: () => this.run() }));\n    return o + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "an arrow property in a class field initializer (reference `{2+2, 3+22}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  o = { f: () => this.run() };\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a computed key (reference `{2+2, 4+22}`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { [this.run()]: 1 };\n    return o + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "the literal's method (the literal owns this `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f() { return this.run(); } };\n    return o.f() + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "the literal's accessor (the literal owns this `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { get f() { return this.run(); } };\n    return o.f + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "a literal method's parameter default (the literal owns this `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f(p = this.run()) { return p; } };\n    return o + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "an arrow inside a plain function (the function owns this `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    function f() { return (() => this.run())(); }\n    return f() + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "a class declared inside the body (the nested class owns this `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    class Inner { m() { return this.run(); } }\n    return new Inner();\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "an arrow in an argument list (control: stays in)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    return [1].map(() => this.run()) + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "an array-literal element arrow (control: stays in)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const a = [() => this.run()];\n    return a[0]() + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "the static method (control: stays in)",
            source: "const run = 1;\nexport class Box {\n  static run() {}\n  static go() { return this.run(); }\n}\n",
            member: &[1, 2],
        },
        Row {
            // A `static { … }` block is the class's own `this`, so its
            // `this.run()` is the **static** member's use and never the
            // instance member's. The reference answers the instance member's
            // declaration alone (`{1@2:2}`), and the block token's own caret is
            // `canRename: false` (`2339 Property 'run' does not exist on type
            // 'typeof Box'`). An earlier expectation encoded `[1, 2]`, the false
            // edit the reference disproves.
            shape: "a `static { … }` block (the class's own `this`: static)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  static { this.run(); }\n}\n",
            member: &[1],
        },
        Row {
            shape: "the member's own parameter default (control: stays in)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go(p = this.run()) { return p; }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a bare statement block (control: stays in)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    { this.run(); }\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a spread element (the literal binds no `this` there)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { ...this.run() };\n    return o + run;\n  }\n}\n",
            member: &[1, 2],
        },
        Row {
            shape: "a function expression property (the function owns that `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f: function() { return this.run(); } };\n    return o.f() + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "a class expression property (the class owns that `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { f: class { m() { return this.run(); } } };\n    return new o.f().m() + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "a nested literal inside a literal method (the method owns that `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { m() { const o2 = { n: () => this.run() }; return o2.n(); } };\n    return o.m() + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "a getter whose body holds an arrow (the getter owns that `this`)",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { get g() { const o2 = { f: () => this.run() }; return o2.f(); } };\n    return o.g + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "a literal method's parameter default holding an arrow",
            source: "const run = 1;\nexport class Box {\n  run() {}\n  go() {\n    const o = { m(f = () => this.run()) { return f(); } };\n    return o.m() + run;\n  }\n}\n",
            member: &[1],
        },
        Row {
            shape: "a `static { … }` block over a static member (the class's own `this`)",
            source: "const run = 1;\nexport class Box {\n  static run() {}\n  static { this.run(); }\n}\nexport const u = run;\n",
            member: &[1, 2],
        },
    ];
    for row in rows {
        let position = position_of(row.source, "run", 1);
        let incomplete = document_snapshot(row.source);
        assert_refused_without_table(&incomplete, PAGE_URI, position, "run", "go2");

        let snapshot = preloaded_document_snapshot(row.source);
        assert!(
            rename_requires_complete_project(&snapshot, PAGE_URI, position),
            "{}: the exported body's member needs the table",
            row.shape
        );
        assert_eq!(
            edits_for(
                &renamed_edit(&snapshot, PAGE_URI, position, "go2"),
                PAGE_URI
            ),
            text_edits(row.source, "run", row.member, "go2"),
            "{}: the token is decided, never refused",
            row.shape
        );
    }
}

// --------------------------------------------- migrated exhaustive properties

/// The answer a rename gave, classified the way the refusal contract cares.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    /// The new name was rejected (or the caret sat on a reserved word).
    Invalid(String),
    /// The incomplete-table refusal, with the message.
    Refused(String),
    /// The position does not resolve.
    Unresolved,
    /// An edit, rendered as `file:line+char->text` per token.
    Edited(Vec<String>),
}

fn answer(snapshot: &AnalysisSnapshot, uri: &str, position: lsp_types::Position) -> Answer {
    match rename(snapshot, uri, position, "zzz") {
        Err(RenameError::Invalid(InvalidRename(message))) => Answer::Invalid(message),
        Err(RenameError::IncompleteProject(IncompleteProject(message))) => Answer::Refused(message),
        Ok(None) => Answer::Unresolved,
        Ok(Some(edit)) => Answer::Edited(rendered(&edit)),
    }
}

/// An edit as a sorted list of `file:line+char->new_text` strings, so a pinned
/// answer is readable in an assertion message.
fn rendered(edit: &lsp_types::WorkspaceEdit) -> Vec<String> {
    let Some(changes) = edit.changes.as_ref() else {
        return Vec::new();
    };
    let mut keys: Vec<&lsp_types::Uri> = changes.keys().collect();
    keys.sort_by_key(|uri| uri.as_str().to_string());
    let mut out = Vec::new();
    for uri in keys {
        let mut edits = changes[uri].clone();
        edits.sort_by_key(|e| (e.range.start.line, e.range.start.character));
        for edit in edits {
            out.push(format!(
                "{}:{}+{}->{}",
                uri.as_str().rsplit('/').next().unwrap_or_default(),
                edit.range.start.line,
                edit.range.start.character,
                edit.new_text
            ));
        }
    }
    out.sort();
    out
}

/// What one [`assert_position_property`] run observed, for the non-vacuity
/// assertions each shape makes.
#[derive(Default, Debug)]
struct StateCounts {
    /// Positions the incomplete state refused (the gate fired).
    refused_incomplete: usize,
    /// Positions the incomplete state answered with an edit.
    answered_incomplete: usize,
    /// Positions the preloaded state answered with an edit.
    answered_preloaded: usize,
    /// Positions whose predicate is `true` **and** which the preloaded state
    /// answered: the shape needs the table, and the table's presence is what
    /// let the request through.
    predicate_and_answered: usize,
    /// Positions the preloaded state refused for the *shape* (the refusal is
    /// table-independent, so the incomplete state refused them too).
    shape_refused_preloaded: usize,
}

/// Every byte-boundary position of a source, in **both table states of the
/// same host**: the refusal must be exactly `predicate ∧ ¬complete`, a refused
/// position must never be answered, and an advertised position must always be.
///
/// The two states share the host, the tempdir and therefore every URI and
/// document: the only difference between them is the completeness signal the
/// preload published. The helper asserts the *shape* of the preloaded iteration
/// too: it must know the URI, and it must contain at least one position whose
/// predicate is `true` **and** whose rename answers — a mirror on another path
/// would answer `Unresolved` for every position and prove nothing.
fn assert_position_property(project: &mut Project, rel: &str, source: &str) -> StateCounts {
    let uri = path_to_uri(&project.path(rel));
    let incomplete = project.snapshot();
    assert!(
        !incomplete.project_inputs_complete(),
        "{rel}: the first snapshot must be the incomplete state"
    );
    project.preload();
    let complete = project.snapshot();
    assert!(
        complete.project_inputs_complete(),
        "{rel}: the preload must publish a complete table"
    );
    assert!(
        complete.document(&uri).is_some(),
        "{rel}: the preloaded state must know the anchor URI ({uri}); a mirror on another path \
         would answer `Unresolved` for every position and make this property vacuous"
    );

    let mut counts = StateCounts::default();
    // Positions the incomplete state refused. A refusal in the preloaded state
    // is legitimate only for a shape refusal, which is a property of the shape
    // and therefore refuses *there too*.
    let mut refused_without_table: Vec<usize> = Vec::new();
    for (state, snapshot) in [("incomplete", &incomplete), ("preloaded", &complete)] {
        for offset in 0..=source.len() {
            if !source.is_char_boundary(offset) {
                continue;
            }
            let position = position_at(source, offset);
            let predicate = rename_requires_complete_project(snapshot, &uri, position);
            let prepared = prepare_rename(snapshot, &uri, position);
            let answer = answer(snapshot, &uri, position);
            let refused = matches!(answer, Answer::Refused(_));
            let edited = matches!(answer, Answer::Edited(_));
            if state == "incomplete" {
                // The gate is exactly `predicate ∧ ¬complete`: on the
                // incomplete state, the exposed predicate *is* the refusal.
                assert_eq!(
                    predicate, refused,
                    "{rel}:{offset} ({position:?}) [{state}]: predicate {predicate} but {answer:?}"
                );
            } else if refused {
                // A complete table may still refuse a **shape**, in every table
                // state. Two invariants keep that class falsifiable: a refusal
                // that appears only with the table present means the gate
                // ignored its completeness signal, and a refusal that blames an
                // incomplete table while the table is complete is a lie about
                // its reason.
                assert!(
                    refused_without_table.contains(&offset),
                    "{rel}:{offset} [{state}]: refused only with the table present: {answer:?}"
                );
                if let Answer::Refused(message) = &answer {
                    assert!(
                        !message.contains("project file table is incomplete"),
                        "{rel}:{offset} [{state}]: the table is complete, but the refusal blames \
                         it: {message}"
                    );
                }
                counts.shape_refused_preloaded += 1;
            }
            if refused {
                counts.refused_incomplete += usize::from(state == "incomplete");
                if state == "incomplete" {
                    refused_without_table.push(offset);
                }
                assert!(
                    prepared.is_none(),
                    "{rel}:{offset} [{state}]: prepareRename advertised a refused rename"
                );
            }
            if let Some(ref prepared) = prepared {
                assert!(
                    edited,
                    "{rel}:{offset} [{state}]: prepareRename advertised {prepared:?} but rename \
                     answered {answer:?}"
                );
            }
            if predicate && edited {
                counts.predicate_and_answered += usize::from(state == "preloaded");
            }
            if edited {
                counts.answered_preloaded += usize::from(state == "preloaded");
                counts.answered_incomplete += usize::from(state == "incomplete");
            }
        }
    }
    counts
}

// ------------------------------------------------------- migrated coverage

#[test]
fn the_predicate_is_exactly_the_refusal_at_every_position() {
    let shapes: &[(&str, &str)] = &[
        (
            "entry/src/main/ets/lib.ets",
            "export function pick(value: number): string;\nexport function pick(value: number | string): string {\n  return String(value);\n}\nexport const calls = pick(1);\n",
        ),
        (
            "entry/src/main/ets/pages/page.ets",
            "import { pick } from '../lib';\nexport const first = pick(1);\n",
        ),
        (
            "entry/src/main/ets/lib.ets",
            "const hidden = 1;\nexport { hidden as shown };\nfunction outer(value: number) {\n  const inner = value + hidden;\n  return inner;\n}\n",
        ),
        (
            "entry/src/main/ets/lib.ets",
            "export class Box {\n  size() {}\n  run() { return this.size(); }\n}\n",
        ),
        (
            "entry/src/main/ets/lib.ets",
            "import { pick as choose } from '../lib';\nexport const used = choose(1);\n",
        ),
    ];
    for (rel, source) in shapes {
        let mut project = Project::new();
        project.open(
            "entry/src/main/ets/lib.ets",
            "export function pick(value: number) { return value; }\n",
        );
        project.open(rel, source);
        let counts = assert_position_property(&mut project, rel, source);
        // Non-vacuity, per shape and per state: the fixture must refuse
        // something while the table is unproven, and it must answer a
        // *table-dependent* position once the table is complete.
        assert!(
            counts.refused_incomplete > 0,
            "{rel}: the incomplete state refused nothing ({counts:?})"
        );
        assert!(
            counts.answered_preloaded > 0,
            "{rel}: the preloaded state answered nothing ({counts:?})"
        );
        assert!(
            counts.predicate_and_answered > 0,
            "{rel}: no position needed the table and was answered with it, so the preloaded \
             iteration proved nothing ({counts:?})"
        );
    }
}

#[test]
fn provably_in_file_symbols_keep_renaming_without_a_table() {
    struct Row {
        source: &'static str,
        anchor: (&'static str, usize),
        occurrences: &'static [usize],
        shape: &'static str,
    }
    let rows = [
        Row {
            source: "function outer() {\n  const inner = 1;\n  return inner;\n}\n",
            anchor: ("inner", 1),
            occurrences: &[0, 1],
            shape: "body-local binding",
        },
        Row {
            source: "function outer(value: number) {\n  return value;\n}\n",
            anchor: ("value", 1),
            occurrences: &[0, 1],
            shape: "parameter",
        },
        Row {
            source: "outer: for (;;) {\n  break outer;\n}\n",
            anchor: ("outer", 0),
            occurrences: &[0, 1],
            shape: "label",
        },
        Row {
            source: "const hidden = 1;\nconst used = hidden + 1;\n",
            anchor: ("hidden", 0),
            occurrences: &[0, 1],
            shape: "unexported declaration",
        },
        Row {
            source: "function helper(value: number) {\n  return value;\n}\nconst used = helper(1);\n",
            anchor: ("helper", 0),
            occurrences: &[0, 1],
            shape: "unexported overload-free function",
        },
    ];
    for row in rows {
        let mut project = Project::new();
        let uri = project.open("entry/src/main/ets/pages/page.ets", row.source);
        let snapshot = project.snapshot();
        assert!(!snapshot.project_inputs_complete());
        let position = position_of(row.source, row.anchor.0, row.anchor.1);
        assert!(
            !rename_requires_complete_project(&snapshot, &uri, position),
            "{}: the predicate must call it local",
            row.shape
        );
        let edit = renamed_edit(&snapshot, &uri, position, "renamed");
        assert_eq!(
            edits_for(&edit, &uri),
            text_edits(row.source, row.anchor.0, row.occurrences, "renamed"),
            "{}: the whole in-file set",
            row.shape
        );
        assert!(prepare_rename(&snapshot, &uri, position).is_some());
    }
}

#[test]
fn a_body_local_shadow_of_an_exported_alias_stays_in_file() {
    let page = concat!(
        "import { pick as choose } from '../lib';\n",
        "export { choose };\n",
        "function f() {\n",
        "  const choose = 1;\n",
        "  return choose;\n",
        "}\n",
    );
    let mut project = Project::new();
    project.open(
        "entry/src/main/ets/lib.ets",
        "export function pick(value: number) { return value; }\n",
    );
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", page);
    let local = position_of(page, "choose", 2);
    for (state, snapshot) in [
        ("incomplete", project.snapshot()),
        ("preloaded", {
            project.preload();
            project.snapshot()
        }),
    ] {
        assert!(
            prepare_rename(&snapshot, &page_uri, local).is_some(),
            "[{state}]: the shadowing binding is not the alias"
        );
        assert!(
            !rename_requires_complete_project(&snapshot, &page_uri, local),
            "[{state}]: the shadowing binding is in-file"
        );
        let edit = renamed_edit(&snapshot, &page_uri, local, "selected");
        assert_eq!(
            edits_for(&edit, &page_uri),
            text_edits(page, "choose", &[2, 3], "selected"),
            "[{state}]: the shadowing binding and its use, never the export clause"
        );
    }
}

#[test]
fn the_member_caret_and_the_use_caret_answer_the_same_symbol() {
    const SOURCE: &str = concat!(
        "const run = 1;\n",
        "export class Box {\n",
        "  run() {}\n",
        "  go() { return this.run(); }\n",
        "}\n",
        "export const u = run;\n",
    );
    let mut project = Project::new();
    let uri = project.open("entry/src/main/ets/lib.ets", SOURCE);
    project.preload();
    let snapshot = project.snapshot();
    let at_declaration = renamed_edit(&snapshot, &uri, position_of(SOURCE, "run", 1), "go2");
    let at_use = renamed_edit(&snapshot, &uri, position_of(SOURCE, "run", 2), "go2");
    assert_eq!(
        edits_for(&at_declaration, &uri),
        text_edits(SOURCE, "run", &[1, 2], "go2"),
        "the declaration caret answers the member's own set"
    );
    assert_eq!(
        edits_for(&at_use, &uri),
        text_edits(SOURCE, "run", &[1, 2], "go2"),
        "the use caret answers the member's own pair, not the module-scope binding"
    );
    assert_eq!(
        edits_for(&at_declaration, &uri),
        edits_for(&at_use, &uri),
        "both carets of the member answer one symbol"
    );
}

#[test]
fn a_member_of_a_namespace_nested_class_is_enumerated_and_fails_closed() {
    const LIB_TEXT: &str = "export namespace NS {\n  export class Box {\n    run() {}\n  }\n}\n";
    const PAGE_TEXT: &str = "import { NS } from '../lib';\nexport const u = new NS.Box().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB_TEXT);
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", PAGE_TEXT);
    let member = position_of(LIB_TEXT, "run", 0);
    let incomplete = project.snapshot();
    project.preload();
    let complete = project.snapshot();
    for (state, snapshot) in [("incomplete", &incomplete), ("preloaded", &complete)] {
        assert!(
            snapshot.is_open(&page_uri),
            "[{state}]: the page is in the file table"
        );
        assert!(
            rename_requires_complete_project(snapshot, &lib_uri, member),
            "[{state}]: the member's use crosses documents, and the page is in the table"
        );
    }
    let message = format!(
        "{:?}",
        rename(&incomplete, &lib_uri, member, "go")
            .expect_err("the use is in the table and the table is unproven")
    );
    assert!(
        message.contains("project file table is incomplete"),
        "the incomplete answer is the table's: {message}"
    );
    assert_eq!(prepare_rename(&incomplete, &lib_uri, member), None);
    let edit = rename(&complete, &lib_uri, member, "go")
        .expect("valid new name")
        .expect("the complete table answers the member");
    let mut edits: Vec<(lsp_types::Uri, lsp_types::TextEdit)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_iter()
        .flat_map(|(uri, edits)| edits.into_iter().map(move |edit| (uri.clone(), edit)))
        .collect();
    edits.sort_by_key(|(uri, edit)| (uri.as_str().to_string(), edit.range.start.line));
    assert_eq!(
        edits,
        vec![
            (
                lib_uri.parse().expect("valid URI"),
                text_edits(LIB_TEXT, "run", &[0], "go")[0].clone()
            ),
            (
                path_to_uri(&project.path("entry/src/main/ets/pages/page.ets"))
                    .parse()
                    .expect("valid URI"),
                text_edits(PAGE_TEXT, "run", &[0], "go")[0].clone()
            ),
        ],
        "the declaration and the page's qualified use"
    );
}

#[test]
fn an_unrelated_receiver_in_an_importing_file_is_excluded_not_refused() {
    const LIB_TEXT: &str = "export class Box {\n  run() {}\n}\n";
    const PAGE_TEXT: &str = concat!(
        "import { Box } from '../lib';\n",
        "const other = { run() {} };\n",
        "export const u = new Box().run() + other.run();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB_TEXT);
    let page_uri = project.open("entry/src/main/ets/pages/page.ets", PAGE_TEXT);
    let member = position_of(LIB_TEXT, "run", 0);
    let incomplete = project.snapshot();
    project.preload();
    let complete = project.snapshot();
    for (state, snapshot) in [("incomplete", &incomplete), ("preloaded", &complete)] {
        assert!(
            rename_requires_complete_project(snapshot, &lib_uri, member),
            "[{state}]: the edit crosses documents — the page's construction use is in the set"
        );
    }
    // The excluded access leaves no *undecidable* candidate, so the unproven
    // table refuses with the table's message — not the shape's.
    let message = format!(
        "{:?}",
        rename(&incomplete, &lib_uri, member, "go")
            .expect_err("the edit crosses documents on an unproven table")
    );
    assert!(
        message.contains("project file table is incomplete"),
        "the incomplete answer is the table's: {message}"
    );
    assert!(
        !message.contains("cannot be resolved to this member"),
        "and never the shape's: {message}"
    );
    assert_eq!(prepare_rename(&incomplete, &lib_uri, member), None);
    let edit = rename(&complete, &lib_uri, member, "go")
        .expect("valid new name")
        .expect("the complete table answers the member");
    let mut edits: Vec<(lsp_types::Uri, lsp_types::TextEdit)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_iter()
        .flat_map(|(uri, edits)| edits.into_iter().map(move |edit| (uri.clone(), edit)))
        .collect();
    edits.sort_by_key(|(uri, edit)| (uri.as_str().to_string(), edit.range.start.line));
    assert_eq!(
        edits,
        vec![
            (
                lib_uri.parse().expect("valid URI"),
                text_edits(LIB_TEXT, "run", &[0], "go")[0].clone()
            ),
            (
                page_uri.parse().expect("valid URI"),
                text_edits(PAGE_TEXT, "run", &[1], "go")[0].clone()
            ),
        ],
        "the declaration and the page's `new Box().run()`"
    );
}

#[test]
fn qualified_member_uses_are_rewritten_on_a_complete_table() {
    // FLIPPED PIN (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`): an enum member and a
    // module re-exported as a namespace are both reached from a closed importer
    // through the qualifier, so the complete table rewrites the far spelling.
    const ENUM: &str = "export enum E {\n  A = 1,\n  B = 2,\n}\nexport const used = E.A;\n";
    const ENUM_IMPORTER: &str = "import { E } from '../lib';\nexport const v = E.A;\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", ENUM);
    let page = project.write("entry/src/main/ets/pages/page.ets", ENUM_IMPORTER);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(ENUM, "A", 0), "renamed");
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(ENUM, "A", &[0, 1], "renamed"),
        "the declaring file's member and its own qualified use"
    );
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![lib_uri.clone(), page_uri.clone()];
            uris.sort();
            uris
        },
        "the closed importer's `E.A` is rewritten"
    );
}

#[test]
fn an_open_importer_outside_every_source_root_is_not_covered() {
    const OUTSIDE: &str = concat!(
        "import { pick } from '../entry/src/main/ets/lib';\n",
        "export const used = pick;\n",
    );
    let mut project = Project::new();
    let lib_text = "export const pick = 1;\n";
    let lib_uri = project.open("entry/src/main/ets/lib.ets", lib_text);
    let outside_uri = project.open("outside/page.ets", OUTSIDE);
    project.preload();
    let snapshot = project.snapshot();
    assert!(snapshot.project_inputs_complete());
    assert!(
        snapshot.is_open(&outside_uri),
        "the importer is open, so it is part of the file table"
    );
    let edit = renamed_edit(
        &snapshot,
        &lib_uri,
        position_of(lib_text, "pick", 0),
        "chosen",
    );
    assert_eq!(
        touched_uris(&edit),
        vec![lib_uri.clone()],
        "MEASURED MISS: the open importer outside the source roots keeps `pick`"
    );
}

/// FLIPPED PIN (`R0-OBJECT-PROPERTY-SYMBOL`). An object literal's key used to
/// offer no rename at all. It is a property symbol of its own now, so its caret
/// renames the key and every access the literal proves — unless the **value**
/// that carries the literal can leave the module, in which case an importer
/// could read the property without ever naming the literal and the rename
/// refuses in **every** table state.
#[test]
fn an_object_literal_key_renames_its_access_or_refuses_when_it_can_leave_the_module() {
    // Unexported: no other file can bind the literal, so the rename answers.
    const LOCAL: &str = "const box = { size: 1 };\nconst n = box.size;\n";
    let mut project = Project::new();
    let uri = project.open("entry/src/main/ets/lib.ets", LOCAL);
    project.preload();
    let snapshot = project.snapshot();
    let key = position_of(LOCAL, "size", 0);
    let edit = renamed_edit(&snapshot, &uri, key, "extent");
    assert_eq!(
        edits_for(&edit, &uri),
        text_edits(LOCAL, "size", &[0, 1], "extent"),
        "the key and the access it proves"
    );
    assert!(
        prepare_rename(&snapshot, &uri, key).is_some(),
        "the property is renamable while no other file can bind it"
    );

    // Exported: the literal leaves the module, so the far read cannot be
    // enumerated — refused with the property's own message, never a partial
    // edit and never `null` from the request path.
    const EXPORTED: &str = "export const box = { size: 1 };\nexport const n = box.size;\n";
    let mut project = Project::new();
    let uri = project.open("entry/src/main/ets/lib.ets", EXPORTED);
    project.preload();
    let snapshot = project.snapshot();
    let key = position_of(EXPORTED, "size", 0);
    assert_eq!(
        answer(&snapshot, &uri, key),
        Answer::Refused(
            "cannot rename 'size': the object value that declares this property leaves the module as \
             'box', so a file outside the snapshot can read the property without naming the literal \
             and no table state proves the edit complete; property rename is limited to properties of \
             object values no other file can bind"
                .to_string()
        )
    );
    assert_eq!(prepare_rename(&snapshot, &uri, key), None);
}

#[test]
fn a_complete_table_covers_every_closed_importer_it_can_resolve() {
    struct Case {
        name: &'static str,
        files: &'static [(&'static str, &'static str)],
        open: &'static [&'static str],
        anchor: &'static str,
        needle: &'static str,
        occurrences: usize,
        expected: &'static [(&'static str, &'static [usize])],
    }
    let cases = [
        Case {
            name: "re-export chain through a closed barrel",
            files: &[
                ("entry/src/main/ets/lib.ets", "export const pick = 1;\n"),
                (
                    "entry/src/main/ets/barrel.ets",
                    "export { pick } from './lib';\n",
                ),
                (
                    "entry/src/main/ets/pages/page.ets",
                    "import { pick } from '../barrel';\nexport const used = pick;\n",
                ),
            ],
            open: &["entry/src/main/ets/lib.ets"],
            anchor: "entry/src/main/ets/lib.ets",
            needle: "pick",
            occurrences: 0,
            expected: &[
                ("entry/src/main/ets/lib.ets", &[0usize]),
                ("entry/src/main/ets/barrel.ets", &[0]),
                ("entry/src/main/ets/pages/page.ets", &[0, 1]),
            ],
        },
        Case {
            name: "default import of a named default export",
            files: &[
                (
                    "entry/src/main/ets/lib.ets",
                    "export default function pick(value: number) { return value; }\n",
                ),
                (
                    "entry/src/main/ets/pages/page.ets",
                    "import pick from '../lib';\nexport const used = pick(1);\n",
                ),
            ],
            open: &["entry/src/main/ets/lib.ets"],
            anchor: "entry/src/main/ets/lib.ets",
            needle: "pick",
            occurrences: 0,
            expected: &[
                ("entry/src/main/ets/lib.ets", &[0usize]),
                ("entry/src/main/ets/pages/page.ets", &[0, 1]),
            ],
        },
        Case {
            name: "aliased import: the imported name is rewritten, the alias stays",
            files: &[
                (
                    "entry/src/main/ets/lib.ets",
                    "export function pick(value: number) { return value; }\n",
                ),
                (
                    "entry/src/main/ets/pages/page.ets",
                    "import { pick as choose } from '../lib';\nexport const used = choose(1);\n",
                ),
            ],
            open: &["entry/src/main/ets/lib.ets"],
            anchor: "entry/src/main/ets/lib.ets",
            needle: "pick",
            occurrences: 0,
            expected: &[
                ("entry/src/main/ets/lib.ets", &[0usize]),
                ("entry/src/main/ets/pages/page.ets", &[0]),
            ],
        },
        Case {
            name: "declaration file in a `.d.ts`",
            files: &[
                (
                    "entry/src/main/ets/lib.d.ts",
                    "export declare function pick(value: number): void;\n",
                ),
                (
                    "entry/src/main/ets/pages/page.ets",
                    "import { pick } from '../lib';\nexport const used = pick(1);\n",
                ),
            ],
            open: &["entry/src/main/ets/lib.d.ts"],
            anchor: "entry/src/main/ets/lib.d.ts",
            needle: "pick",
            occurrences: 0,
            expected: &[
                ("entry/src/main/ets/lib.d.ts", &[0usize]),
                ("entry/src/main/ets/pages/page.ets", &[0, 1]),
            ],
        },
    ];
    for case in cases {
        let mut project = Project::new();
        for (rel, text) in case.files {
            if case.open.contains(rel) {
                project.open(rel, text);
            } else {
                project.write(rel, text);
            }
        }
        project.preload();
        let snapshot = project.snapshot();
        let anchor_uri = path_to_uri(&project.path(case.anchor));
        let position = position_of(
            case.files
                .iter()
                .find(|(rel, _)| *rel == case.anchor)
                .expect("anchor file")
                .1,
            case.needle,
            case.occurrences,
        );
        let edit = renamed_edit(&snapshot, &anchor_uri, position, "chosen");
        let mut expected_uris: Vec<String> = case
            .expected
            .iter()
            .map(|(rel, _)| path_to_uri(&project.path(rel)))
            .collect();
        expected_uris.sort();
        assert_eq!(
            touched_uris(&edit),
            expected_uris,
            "{}: touched documents",
            case.name
        );
        for (rel, occurrences) in case.expected {
            let text = case
                .files
                .iter()
                .find(|(name, _)| name == rel)
                .expect("expected file")
                .1;
            let uri = path_to_uri(&project.path(rel));
            assert!(
                !snapshot.is_open(&uri) || case.open.contains(rel),
                "{}: {rel} is a closed importer in this fixture",
                case.name
            );
            assert_eq!(
                edits_for(&edit, &uri),
                text_edits(text, case.needle, occurrences, "chosen"),
                "{}: edits in {rel}",
                case.name
            );
        }
    }
}

const SERVER_LOCAL: &str =
    "function local(value: number) { return value; }\nconst used = local(1);\n";

#[test]
fn the_server_prepare_and_rename_agree_at_every_position() {
    let fixture = server_fixture();
    fixture.io.fail(&fixture.broken, "permission denied");
    let (client, handle) = spawn_server(&fixture, fixture.io.clone());
    initialize(&client, &fixture.root);
    did_open(&client, &fixture.lib, SERVER_LIB);
    let local = fixture.root.join("entry/src/main/ets/local.ets");
    did_open(&client, &local, SERVER_LOCAL);

    let mut id = 10;
    let mut checked = 0usize;
    let mut refused = 0usize;
    let mut answered = 0usize;
    for (path, text) in [
        (fixture.lib.clone(), SERVER_LIB),
        (local.clone(), SERVER_LOCAL),
    ] {
        for offset in 0..=text.len() {
            if !text.is_char_boundary(offset) {
                continue;
            }
            let position = position_at(text, offset);
            id += 1;
            client
                .sender
                .send(prepare_rename_request(id, &path, position))
                .unwrap();
            let prepared = receive_response(&client, id)
                .response_result
                .expect("prepareRename always answers");
            id += 1;
            client
                .sender
                .send(rename_request(id, &path, position, "chosen"))
                .unwrap();
            let response = receive_response(&client, id);
            let raw = serde_json::to_value(&response).expect("serialize");
            match &response.response_result {
                Ok(result) => {
                    answered += 1;
                    assert!(
                        prepared != serde_json::Value::Null || result == &serde_json::Value::Null,
                        "prepareRename answered null at {offset} but rename answered {result}"
                    );
                }
                Err(error) => {
                    refused += 1;
                    assert_eq!(
                        prepared,
                        serde_json::Value::Null,
                        "prepareRename advertised a rename that failed at {offset}: {error:?}"
                    );
                    assert!(
                        !error.message.is_empty(),
                        "a refused rename must explain itself at {offset}"
                    );
                    assert!(!contains_edit_payload(&raw));
                }
            }
            checked += 1;
        }
    }
    assert!(checked > 100, "the fixture exercised {checked} positions");
    assert!(
        refused > 0,
        "the protocol fixture never hit the refusal path"
    );
    assert!(answered > 0, "the protocol fixture never answered an edit");

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn a_refused_request_leaves_the_next_request_intact() {
    let fixture = server_fixture();
    fixture.io.fail(&fixture.broken, "permission denied");
    let (client, handle) = spawn_server(&fixture, fixture.io.clone());
    initialize(&client, &fixture.root);
    did_open(&client, &fixture.lib, SERVER_LIB);
    let local = fixture.root.join("entry/src/main/ets/local.ets");
    did_open(&client, &local, SERVER_LOCAL);

    // Refuse the exported one, then answer the local one, then refuse again:
    // the snapshot's signal must not move between requests.
    let mut id = 20;
    for _ in 0..2 {
        id += 1;
        client
            .sender
            .send(rename_request(
                id,
                &fixture.lib,
                position_of(SERVER_LIB, "pick", 0),
                "chosen",
            ))
            .unwrap();
        let response = receive_response(&client, id);
        assert!(response.response_result.is_err(), "still refused");
    }
    id += 1;
    client
        .sender
        .send(rename_request(
            id,
            &local,
            position_of(SERVER_LOCAL, "local", 0),
            "renamed",
        ))
        .unwrap();
    let result = receive_response(&client, id)
        .response_result
        .expect("the in-file rename still answers");
    let edit: lsp_types::WorkspaceEdit = serde_json::from_value(result).expect("workspace edit");
    assert_eq!(
        edits_for(&edit, &path_to_uri(&local)),
        text_edits(SERVER_LOCAL, "local", &[0, 1], "renamed")
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn the_server_refuses_the_exported_alias_with_no_edit_payload() {
    const ALIAS_LIB: &str = "export function pick(value: number) { return value; }\n";
    const ALIAS_PAGE: &str = "import { pick as choose } from '../aliaslib';\nexport { choose };\nexport const used = choose(1);\n";
    let fixture = server_fixture();
    let alias = fixture.root.join("entry/src/main/ets/pages/alias.ets");
    let alias_lib = fixture.root.join("entry/src/main/ets/aliaslib.ets");
    std::fs::write(&alias, ALIAS_PAGE).expect("alias");
    std::fs::write(&alias_lib, ALIAS_LIB).expect("alias lib");
    fixture.io.add_file(&alias, ALIAS_PAGE);
    fixture.io.add_file(&alias_lib, ALIAS_LIB);
    let (client, handle) = spawn_server(&fixture, fixture.io.clone());
    initialize(&client, &fixture.root);
    did_open(&client, &alias, ALIAS_PAGE);

    let position = position_of(ALIAS_PAGE, "choose", 0);
    client
        .sender
        .send(prepare_rename_request(2, &alias, position))
        .unwrap();
    assert_eq!(
        receive_response(&client, 2)
            .response_result
            .expect("prepareRename answers"),
        serde_json::Value::Null,
        "prepareRename refuses what rename refuses"
    );

    client
        .sender
        .send(rename_request(3, &alias, position, "selected"))
        .unwrap();
    let response = receive_response(&client, 3);
    let raw = serde_json::to_value(&response).expect("serialize the response");
    let error = response
        .response_result
        .expect_err("an exported alias is refused whatever the table says");
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert_eq!(error.message, exported_alias_refusal("choose"));
    assert!(
        !error.message.contains("project file table is incomplete"),
        "the project is complete here: the refusal must name the shape"
    );
    assert!(
        raw.get("result").is_none() && !contains_edit_payload(&raw),
        "no edit payload may survive the shape refusal: {raw}"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn an_unshielded_object_literal_access_is_excluded_with_its_key() {
    const SOURCE: &str = concat!(
        "export class Box {\n",
        "  size() {}\n",
        "}\n",
        "const o = { size: 1 };\n",
        "export const n = o.size;\n",
    );
    let mut project = Project::new();
    let uri = project.open("entry/src/main/ets/lib.ets", SOURCE);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &uri, position_of(SOURCE, "size", 0), "extent");
    assert_eq!(
        edits_for(&edit, &uri),
        text_edits(SOURCE, "size", &[0], "extent"),
        "the member's declaration alone; the key and the access are the literal's own property \
         symbol"
    );
    // The applied source keeps both property spellings, so the access still
    // resolves: renaming `o.size` while leaving the key would be the `2339` this
    // pin forbids.
    let applied = applied_source(SOURCE, &edit, &uri);
    assert!(
        applied.contains("const o = { size: 1 };"),
        "the literal's key keeps its spelling: {applied}"
    );
    assert!(
        applied.contains("export const n = o.size;"),
        "and so does the access, so `o.size` still exists: {applied}"
    );
    assert!(
        applied.contains("  extent() {}"),
        "while the member itself is renamed: {applied}"
    );
}

// ============ aliased re-exports: the container alias ================
//
// `export { X as ns } from './lib'` (and its import-forwarded spelling
// `import { X } from './lib'; export { X as ns };`) publishes the declaration
// under a **new** name. Before this batch the occurrence scan enumerated the
// clause's imported-name token and every importer of the alias, but not the
// alias token itself: renaming `X` rewrote `import { ns }` to `import { Y }`
// while the barrel kept exporting `ns` — internally inconsistent code, the
// `R0-EXPORT-ALIAS-RENAME` inconsistency reports.
//
// The alias is a spelling of the very symbol being renamed, so it joins the
// edit set: declaration, barrel's imported-name token, barrel's exported alias,
// and every importer (named, re-exported or read through a whole-module target)
// all rename together. The fixed publication name `default` is not a symbol
// spelling and stays; the `type` modifier does not narrow the identity (the
// resolver follows a `type`-modified row — `type_only_import.rs`, finding 2 —
// so the rename must too).

/// The rename's edits across several needles of one document, in document
/// order: the shape [`text_edits`] cannot express when one rename rewrites two
/// different names of a single file (`export { X as ns }` renames both `X` and
/// `ns`).
fn combined_text_edits(
    source: &str,
    spellings: &[(&str, &[usize])],
    new_name: &str,
) -> Vec<lsp_types::TextEdit> {
    let mut edits: Vec<lsp_types::TextEdit> = spellings
        .iter()
        .flat_map(|(needle, occurrences)| text_edits(source, needle, occurrences, new_name))
        .collect();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    edits
}

/// The issue's reproduction, byte for byte: the declaration, the barrel's
/// imported-name token **and** its exported alias, and the importer's local
/// name all move to the new name together, in both the direct re-export and the
/// import-forwarded spelling of the clause.
#[test]
fn an_aliased_re_export_renames_the_barrel_alias_and_its_importer() {
    const LIB: &str = "export const X = 1;\n";
    const MAIN: &str = "import { ns } from './barrel';\nconsole.log(ns);\n";
    const AFTER_LIB: &str = "export const Y = 1;\n";
    const AFTER_MAIN: &str = "import { Y } from './barrel';\nconsole.log(Y);\n";
    for (label, barrel, after_barrel) in [
        (
            "a re-export clause",
            "export { X as ns } from './lib';\n",
            "export { Y as Y } from './lib';\n",
        ),
        (
            "an import-forwarded clause",
            "import { X } from './lib';\nexport { X as ns };\n",
            "import { Y } from './lib';\nexport { Y as Y };\n",
        ),
    ] {
        let mut project = Project::new();
        project.write("entry/src/main/ets/barrel.ets", barrel);
        project.write("entry/src/main/ets/main.ets", MAIN);
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.preload();
        let snapshot = project.snapshot();
        let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");
        let barrel_uri = path_to_uri(&project.path("entry/src/main/ets/barrel.ets"));
        let main_uri = path_to_uri(&project.path("entry/src/main/ets/main.ets"));
        assert_eq!(
            applied_source(LIB, &edit, &lib_uri),
            AFTER_LIB,
            "{label}: the declaration"
        );
        assert_eq!(
            applied_source(barrel, &edit, &barrel_uri),
            after_barrel,
            "{label}: the barrel's imported name and its exported alias"
        );
        assert_eq!(
            applied_source(MAIN, &edit, &main_uri),
            AFTER_MAIN,
            "{label}: the importer of the alias"
        );
    }
}

/// The explicit "the barrel is not left behind" pin: the alias token of the
/// clause is an edit target of the rename, not only the imported-name token.
/// An implementation that enumerated the importer but not the clause would
/// answer `export { Y as ns }` beside `import { Y }` — the `TS2305` the
/// consistency rule forbids.
#[test]
fn an_aliased_re_export_never_leaves_the_barrel_alias_behind() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X as ns } from './lib';\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");
    assert_eq!(
        edits_for(&edit, &barrel_uri),
        combined_text_edits(BARREL, &[("X", &[0]), ("ns", &[0])], "Y"),
        "the clause's imported name and its exported alias are both rewritten"
    );
    assert!(
        applied_source(BARREL, &edit, &barrel_uri).contains("Y as Y"),
        "the alias token must not keep its old spelling"
    );
}

/// Value and `type`-modified re-exports publish different **meanings**, but the
/// rename identity is decided by the resolver, which follows a `type`-modified
/// row exactly as it follows an ordinary one (`type_only_import.rs`, finding 2):
/// the catalog's narrowing is not the occurrence model's. Both clauses
/// therefore rename their alias and its importer alike — including the
/// `export type { const }` case the catalog drops as an empty publication, whose
/// written importer still resolves and must not be left stale.
#[test]
fn a_value_and_a_type_only_re_export_rename_their_alias_alike() {
    struct Case {
        label: &'static str,
        lib: &'static str,
        barrel: &'static str,
        main: &'static str,
        after_main: &'static str,
        published: bool,
    }
    let cases = [
        Case {
            label: "`export { X as ns }` of a value",
            lib: "export const X = 1;\n",
            barrel: "export { X as ns } from './lib';\n",
            main: "import { ns } from './barrel';\nconsole.log(ns);\n",
            after_main: "import { Y } from './barrel';\nconsole.log(Y);\n",
            published: true,
        },
        Case {
            label: "`export type { X as ns }` of a class",
            lib: "export class X {}\n",
            barrel: "export type { X as ns } from './lib';\n",
            main: "import type { ns } from './barrel';\nconsole.log(ns);\n",
            after_main: "import type { Y } from './barrel';\nconsole.log(Y);\n",
            published: true,
        },
        Case {
            label: "`export type { X as ns }` of a value-only declaration",
            lib: "export const X = 1;\n",
            barrel: "export type { X as ns } from './lib';\n",
            main: "import type { ns } from './barrel';\nconsole.log(ns);\n",
            after_main: "import type { Y } from './barrel';\nconsole.log(Y);\n",
            published: false,
        },
    ];
    for case in cases {
        let mut project = Project::new();
        project.write("entry/src/main/ets/barrel.ets", case.barrel);
        project.write("entry/src/main/ets/main.ets", case.main);
        let lib_uri = project.open("entry/src/main/ets/lib.ets", case.lib);
        project.preload();
        let snapshot = project.snapshot();
        let edit = renamed_edit(&snapshot, &lib_uri, position_of(case.lib, "X", 0), "Y");
        let barrel_uri = path_to_uri(&project.path("entry/src/main/ets/barrel.ets"));
        let main_uri = path_to_uri(&project.path("entry/src/main/ets/main.ets"));
        assert!(
            applied_source(case.barrel, &edit, &barrel_uri).contains("Y as Y"),
            "{}: the alias renames with the declaration (published={})",
            case.label,
            case.published
        );
        assert_eq!(
            applied_source(case.main, &edit, &main_uri),
            case.after_main,
            "{}: the importer's specifier and every use move with the alias",
            case.label
        );
    }
}

/// A nested aliased chain renames every hop's alias together: `mid` publishes
/// `ns` for `lib`'s `X`, `barrel` publishes `outer` for `mid`'s `ns`, and the
/// page imports `outer`. The `export *` hop in the second case produces no
/// spelling of its own, so only the clauses that name a token are rewritten.
#[test]
fn a_nested_aliased_re_export_renames_every_hop() {
    struct Case {
        label: &'static str,
        mid: &'static str,
        after_mid: &'static str,
        barrel: &'static str,
        main: &'static str,
        after_main: &'static str,
    }
    let cases = [
        Case {
            label: "an aliased hop",
            mid: "export { X as ns } from './lib';\n",
            after_mid: "export { Y as Y } from './lib';\n",
            barrel: "export { ns as outer } from './mid';\n",
            main: "import { outer } from './barrel';\nconsole.log(outer);\n",
            after_main: "import { Y } from './barrel';\nconsole.log(Y);\n",
        },
        Case {
            label: "a fallthrough-star hop",
            mid: "export * from './lib';\n",
            after_mid: "export * from './lib';\n",
            barrel: "export { X as ns } from './mid';\n",
            main: "import { ns } from './barrel';\nconsole.log(ns);\n",
            after_main: "import { Y } from './barrel';\nconsole.log(Y);\n",
        },
    ];
    const LIB: &str = "export const X = 1;\n";
    for case in cases {
        let mut project = Project::new();
        project.write("entry/src/main/ets/mid.ets", case.mid);
        project.write("entry/src/main/ets/barrel.ets", case.barrel);
        project.write("entry/src/main/ets/main.ets", case.main);
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.preload();
        let snapshot = project.snapshot();
        let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");
        assert_eq!(
            applied_source(
                case.mid,
                &edit,
                &path_to_uri(&project.path("entry/src/main/ets/mid.ets"))
            ),
            case.after_mid,
            "{}: the intermediate hop",
            case.label
        );
        assert!(
            applied_source(
                case.barrel,
                &edit,
                &path_to_uri(&project.path("entry/src/main/ets/barrel.ets"))
            )
            .contains("Y as Y"),
            "{}: the barrel's alias",
            case.label
        );
        assert_eq!(
            applied_source(
                case.main,
                &edit,
                &path_to_uri(&project.path("entry/src/main/ets/main.ets"))
            ),
            case.after_main,
            "{}: the importer of the last hop's alias",
            case.label
        );
    }
}

// ------------------------------------------- the clause token's own anchor

/// ``: a caret on either token of `export { X as ns } from './lib'` anchors
/// the declaration the clause forwards to. `prepareRename` therefore answers a
/// `RangeWithPlaceholder` for the clause token itself — the silent `None` the
/// issue reports is gone — and `rename` produces exactly the declaration-side
/// edit set: the declaration, the clause's two tokens, and the importer of the
/// alias all move together.
#[test]
fn a_re_export_clause_token_anchors_the_declaration_side_set() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X as ns } from './lib';\n";
    const MAIN: &str = "import { ns } from './barrel';\nconsole.log(ns);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let main_uri = path_to_uri(&project.path("entry/src/main/ets/main.ets"));
    let declaration_edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");

    for (label, token) in [("the imported name", "X"), ("the exported alias", "ns")] {
        let at = position_of(BARREL, token, 0);
        match prepare_rename(&snapshot, &barrel_uri, at) {
            Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
                placeholder, ..
            }) => {
                assert_eq!(
                    placeholder, token,
                    "{label}: the clause token is advertised under its own spelling"
                );
            }
            other => panic!("{label}: the clause token must anchor, got {other:?}"),
        }
        let edit = renamed_edit(&snapshot, &barrel_uri, at, "Y");
        assert_eq!(
            touched_uris(&edit),
            touched_uris(&declaration_edit),
            "{label}: the same documents as the declaration-side rename"
        );
        assert_eq!(
            applied_source(LIB, &edit, &lib_uri),
            "export const Y = 1;\n",
            "{label}: the forwarded declaration itself is rewritten"
        );
        assert_eq!(
            applied_source(BARREL, &edit, &barrel_uri),
            "export { Y as Y } from './lib';\n",
            "{label}: the clause's imported name and exported alias both move"
        );
        assert_eq!(
            applied_source(MAIN, &edit, &main_uri),
            "import { Y } from './barrel';\nconsole.log(Y);\n",
            "{label}: the importer of the alias moves with the declaration"
        );
    }
}

/// Cleanup: the clause token's anchor is the declaration's rename set, and that
/// set carries one edit per spelling. `X` and `ns` are two distinct spans, so
/// the clause contributes exactly two edits — never the same token twice, and
/// never a third for the alias the importer spells.
#[test]
fn a_re_export_clause_caret_reports_no_duplicate_token() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X as ns } from './lib';\n";
    const MAIN: &str = "import { ns } from './barrel';\nconsole.log(ns);\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &barrel_uri, position_of(BARREL, "ns", 0), "Y");
    let barrel_edits = edits_for(&edit, &barrel_uri);
    assert_eq!(
        barrel_edits,
        combined_text_edits(BARREL, &[("X", &[0]), ("ns", &[0])], "Y"),
        "one edit per clause spelling, no duplicate"
    );
    assert_eq!(
        barrel_edits.len(),
        2,
        "the clause names two tokens and must be reported twice, no more"
    );
}

/// Boundary: the unaliased clause (`export { X } from './lib'`) collapses its
/// two tokens onto one span. A caret there anchors the declaration and the
/// rename rewrites the one token, not two.
#[test]
fn an_unaliased_re_export_clause_token_anchors_the_declaration_side_set() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X } from './lib';\n";
    const MAIN: &str = "import { X } from './barrel';\nconsole.log(X);\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let main_uri = path_to_uri(&project.path("entry/src/main/ets/main.ets"));
    let at = position_of(BARREL, "X", 0);
    assert!(
        prepare_rename(&snapshot, &barrel_uri, at).is_some(),
        "the unaliased clause token must anchor"
    );
    let edit = renamed_edit(&snapshot, &barrel_uri, at, "Y");
    assert_eq!(
        applied_source(BARREL, &edit, &barrel_uri),
        "export { Y } from './lib';\n",
        "the collapsed clause token is rewritten once"
    );
    assert_eq!(
        edits_for(&edit, &barrel_uri).len(),
        1,
        "the two roles share one span, so one edit covers both"
    );
    assert_eq!(
        applied_source(MAIN, &edit, &main_uri),
        "import { Y } from './barrel';\nconsole.log(Y);\n",
        "the importer moves with the declaration"
    );
}

/// Boundary: a `type`-modified clause publishes the declaration's type meaning,
/// but the clause token's rename identity is the resolver's, exactly as the
/// declaration side's is: a caret on `X` or `ns` anchors the class and
/// renames the whole chain.
#[test]
fn a_type_only_re_export_clause_token_anchors_the_declaration_side_set() {
    const LIB: &str = "export class X {}\n";
    const BARREL: &str = "export type { X as ns } from './lib';\n";
    const MAIN: &str = "import type { ns } from './barrel';\nconsole.log(ns);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let main_uri = path_to_uri(&project.path("entry/src/main/ets/main.ets"));
    let declaration_edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");
    for (label, token) in [("the imported name", "X"), ("the exported alias", "ns")] {
        let at = position_of(BARREL, token, 0);
        assert!(
            prepare_rename(&snapshot, &barrel_uri, at).is_some(),
            "{label}: the type-only clause token must anchor"
        );
        let edit = renamed_edit(&snapshot, &barrel_uri, at, "Y");
        assert_eq!(
            touched_uris(&edit),
            touched_uris(&declaration_edit),
            "{label}: the same documents as the declaration-side rename"
        );
        assert_eq!(
            applied_source(BARREL, &edit, &barrel_uri),
            "export type { Y as Y } from './lib';\n",
            "{label}: the type-only clause's two tokens both move"
        );
        assert_eq!(
            applied_source(MAIN, &edit, &main_uri),
            "import type { Y } from './barrel';\nconsole.log(Y);\n",
            "{label}: the type-only importer moves with the declaration"
        );
    }
}

/// Boundary: a nested clause. `mid` publishes `ns` for `lib`'s `X`, `barrel`
/// publishes `outer` for `mid`'s `ns`, and the page imports `outer`. A caret on
/// a token of either clause resolves through both hops to `lib`'s declaration
/// and produces the declaration-side set, so every hop's tokens are rewritten.
#[test]
fn a_nested_re_export_clause_token_anchors_every_hop() {
    const LIB: &str = "export const X = 1;\n";
    const MID: &str = "export { X as ns } from './lib';\n";
    const BARREL: &str = "export { ns as outer } from './mid';\n";
    const MAIN: &str = "import { outer } from './barrel';\nconsole.log(outer);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let mid_uri = project.open("entry/src/main/ets/mid.ets", MID);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let main_uri = path_to_uri(&project.path("entry/src/main/ets/main.ets"));
    let declaration_edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");

    for (label, uri, source, token) in [
        ("mid's exported alias", &mid_uri, MID, "ns"),
        ("barrel's exported alias", &barrel_uri, BARREL, "outer"),
    ] {
        let at = position_of(source, token, 0);
        assert!(
            prepare_rename(&snapshot, uri, at).is_some(),
            "{label}: the nested clause token must anchor"
        );
        let edit = renamed_edit(&snapshot, uri, at, "Y");
        assert_eq!(
            touched_uris(&edit),
            touched_uris(&declaration_edit),
            "{label}: the same documents as the declaration-side rename"
        );
        assert_eq!(
            applied_source(MID, &edit, &mid_uri),
            "export { Y as Y } from './lib';\n",
            "{label}: every hop's clause tokens move"
        );
        assert_eq!(
            applied_source(BARREL, &edit, &barrel_uri),
            "export { Y as Y } from './mid';\n",
            "{label}: every hop's clause tokens move"
        );
        assert_eq!(
            applied_source(MAIN, &edit, &main_uri),
            "import { Y } from './barrel';\nconsole.log(Y);\n",
            "{label}: the importer of the last hop's alias moves"
        );
    }
}

/// Failure: a clause whose forward target cannot be resolved — the imported
/// name is not published by the target module, or the specifier names no module
/// — is a **readable refusal**. `prepareRename` answers `None` (it has no
/// message channel) and `rename` answers the shape-level
/// `IncompleteProject`, never the silent `Ok(None)` the issue reports.
#[test]
fn an_unresolvable_re_export_clause_token_refuses_instead_of_null() {
    for (label, lib, barrel, token) in [
        (
            "the imported name is not published",
            Some("export const X = 1;\n"),
            "export { Missing } from './lib';\n",
            "Missing",
        ),
        (
            "the specifier names no module",
            None,
            "export { X } from './nope';\n",
            "X",
        ),
    ] {
        let mut project = Project::new();
        if let Some(lib) = lib {
            project.open("entry/src/main/ets/lib.ets", lib);
        }
        let barrel_uri = project.open("entry/src/main/ets/barrel.ets", barrel);
        project.preload();
        let snapshot = project.snapshot();
        let at = position_of(barrel, token, 0);
        let location = format!("{barrel_uri}:{}+{}", at.line, at.character);

        assert_eq!(
            prepare_rename(&snapshot, &barrel_uri, at),
            None,
            "{label}: the unresolvable clause token is not advertised"
        );
        match rename(&snapshot, &barrel_uri, at, "Y") {
            Err(RenameError::IncompleteProject(_)) => {}
            other => panic!("{label}: expected a readable refusal, got {other:?}"),
        }
        assert_eq!(
            refusal(&snapshot, &barrel_uri, at, "Y"),
            re_export_clause_refusal(ReExportRefusalShape::Unresolved, token, &location),
            "{label}: the refusal names the shape, not the file table and not the \
             qualified-member wording"
        );
    }
}

/// **The -review regression, shape A**: a named re-export whose forward
/// resolves to a **whole module** (`mid` publishes `export * as ns from
/// './other'`, `barrel` re-exports that name). The forward *resolves*, so an
/// implementation that anchors on resolution alone advertises a WorkspaceEdit —
/// and that edit is **partial**: the declaration-side enumeration cannot see
/// `mid`'s `export * as ns` alias token (`forward_target` answers `None` for an
/// `ExportSource::Star` row), so `barrel` and its importers move while `mid`
/// keeps publishing the old name.
///
/// The shape must therefore be refused, in every table state, with the
/// whole-module message — and the assertions below pin explicitly that `rename`
/// is **not** `Ok(Some(edit))`, which is the exact partial-edit failure.
#[test]
fn a_whole_module_re_export_clause_token_refuses_instead_of_a_partial_edit() {
    struct Case {
        label: &'static str,
        barrel: &'static str,
        main: &'static str,
        token: &'static str,
    }
    let cases = [
        Case {
            label: "the unaliased clause",
            barrel: "export { ns } from './mid';\n",
            main: "import { ns } from './barrel';\nconsole.log(ns.pick);\n",
            token: "ns",
        },
        Case {
            label: "the aliased clause",
            barrel: "export { ns as outer } from './mid';\n",
            main: "import { outer } from './barrel';\nconsole.log(outer.pick);\n",
            token: "outer",
        },
    ];
    const OTHER: &str = "export const pick = 1;\n";
    const MID: &str = "export * as ns from './other';\n";
    for case in cases {
        let mut project = Project::new();
        project.open("entry/src/main/ets/other.ets", OTHER);
        project.open("entry/src/main/ets/mid.ets", MID);
        let barrel_uri = project.open("entry/src/main/ets/barrel.ets", case.barrel);
        project.write("entry/src/main/ets/main.ets", case.main);
        project.preload();
        let snapshot = project.snapshot();
        let at = position_of(case.barrel, case.token, 0);
        let location = format!("{barrel_uri}:{}+{}", at.line, at.character);

        assert_eq!(
            prepare_rename(&snapshot, &barrel_uri, at),
            None,
            "{}: a whole-module forward is not advertised",
            case.label
        );
        match rename(&snapshot, &barrel_uri, at, "zz") {
            Err(RenameError::IncompleteProject(_)) => {}
            Ok(other) => panic!(
                "{}: a whole-module forward must never answer an edit — the declaration-side \
                 enumeration cannot see mid's `export * as ns` alias, so any edit is partial: \
                 {other:?}",
                case.label
            ),
            Err(other) => panic!("{}: expected a shape refusal, got {other:?}", case.label),
        }
        assert_eq!(
            refusal(&snapshot, &barrel_uri, at, "zz"),
            re_export_clause_refusal(ReExportRefusalShape::WholeModule, case.token, &location),
            "{}: the message names the whole-module forward, not a resolution failure",
            case.label
        );
    }
}

// ======== the whole-module clause boundary is declared and pinned ====
//
// A named re-export clause whose forward is a **whole module** is the one alias
// shape this layer cannot enumerate: the module-target identity is *the module*,
// not the published name (`import * as ns` and `import * as other_ns` in two
// files resolve to one identity, and so does every module's own
// `export * as <name>` of that target), while the publishing `export * as …` row
// has no identity of its own. The issue's two admissible conclusions are
// arbitrated to the second — a **bounded refusal**, declared as a product
// capability boundary in `docs/arkts-lsp.md` — and the four tests
// below pin it: the clause is refused in both table states, in every hop and
// spelling, with the readable whole-module message and never with an edit; the
// published star alias is not an anchor either (nothing is claimed, nothing is
// rewritten); the module-target identity the clause would have to anchor on is
// one identity for the whole module and its rename stays per file; and the
// single-declaration forward beside the boundary still renames its closure
// exactly once.

/// Success beside the boundary: a named re-export clause whose forward is one
/// **declaration** (`export { pick as chosen } from './other'`) still renames
/// the whole closure — the declaration, both clause tokens and the importer's
/// binding and use — and each spelling exactly once. `edits_for` compares the
/// edit list itself, so a duplicated occurrence fails here rather than being
/// applied twice.
#[test]
fn a_named_re_export_to_a_single_declaration_still_renames_its_closure() {
    const OTHER: &str = "export const pick = 1;\n";
    const BARREL: &str = "export { pick as chosen } from './other';\n";
    const MAIN: &str = "import { chosen } from './barrel';\nconsole.log(chosen);\n";
    let mut project = Project::new();
    let other_uri = project.open("entry/src/main/ets/other.ets", OTHER);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    let main_uri = path_to_uri(&project.write("entry/src/main/ets/main.ets", MAIN));
    project.preload();
    let snapshot = project.snapshot();
    let at = position_of(BARREL, "pick", 0);
    assert!(
        prepare_rename(&snapshot, &barrel_uri, at).is_some(),
        "a clause to a single declaration is advertised"
    );
    let edit = renamed_edit(&snapshot, &barrel_uri, at, "zz");
    assert_eq!(
        edits_for(&edit, &other_uri),
        text_edits(OTHER, "pick", &[0], "zz"),
        "the forwarded declaration, once"
    );
    let mut clause = text_edits(BARREL, "pick", &[0], "zz");
    clause.extend(text_edits(BARREL, "chosen", &[0], "zz"));
    clause.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    assert_eq!(
        edits_for(&edit, &barrel_uri),
        clause,
        "both clause tokens, each exactly once"
    );
    assert_eq!(
        edits_for(&edit, &main_uri),
        text_edits(MAIN, "chosen", &[0, 1], "zz"),
        "the importer's binding and use, each exactly once"
    );
}

/// **Boundary and failure**: the whole-module clause is refused by its shape,
/// not by the file table. Every spelling (`export { ns }`, and both tokens of
/// `export { ns as outer }`), every hop (a direct forward, a nested clause
/// `barrel_nested -> barrel -> mid`, and a clause reached through a fallthrough
/// `export * from './mid'`) answers the readable whole-module message in the
/// state that never preloaded **and** in the complete state. `prepareRename`
/// never advertises one, `definition` and `references` claim nothing for the
/// refused token, and `rename` answers the refusal, never an edit — so no
/// partial occurrence set exists to leak in either state.
#[test]
fn every_whole_module_re_export_clause_refuses_in_both_table_states() {
    const OTHER: &str = "export const pick = 1;\n";
    const MID: &str = "export * as ns from './other';\n";
    const BARREL: &str = "export { ns } from './mid';\n";
    const BARREL_ALIAS: &str = "export { ns as outer } from './mid';\n";
    const BARREL_NESTED: &str = "export { ns } from './barrel';\n";
    const STAR_HOP: &str = "export * from './mid';\n";
    const STAR_NESTED: &str = "export { ns } from './star_hop';\n";
    let mut project = Project::new();
    let other_uri = project.open("entry/src/main/ets/other.ets", OTHER);
    project.open("entry/src/main/ets/mid.ets", MID);
    project.open("entry/src/main/ets/star_hop.ets", STAR_HOP);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    let alias_uri = project.open("entry/src/main/ets/barrel_alias.ets", BARREL_ALIAS);
    let nested_uri = project.open("entry/src/main/ets/barrel_nested.ets", BARREL_NESTED);
    let star_nested_uri = project.open("entry/src/main/ets/star_nested.ets", STAR_NESTED);
    let cases = [
        ("the unaliased clause", &barrel_uri, BARREL, "ns"),
        (
            "the aliased clause's imported name",
            &alias_uri,
            BARREL_ALIAS,
            "ns",
        ),
        (
            "the aliased clause's exported alias",
            &alias_uri,
            BARREL_ALIAS,
            "outer",
        ),
        ("a nested clause", &nested_uri, BARREL_NESTED, "ns"),
        (
            "a clause behind a fallthrough star hop",
            &star_nested_uri,
            STAR_NESTED,
            "ns",
        ),
    ];
    let before = project.snapshot();
    assert!(
        !before.project_inputs_complete(),
        "the first state never preloaded"
    );
    project.preload();
    let after = project.snapshot();
    assert!(
        after.project_inputs_complete(),
        "the second state is the complete table"
    );
    for (label, uri, source, token) in cases {
        let at = position_of(source, token, 0);
        let location = format!("{uri}:{}+{}", at.line, at.character);
        let expected =
            re_export_clause_refusal(ReExportRefusalShape::WholeModule, token, &location);
        let module_target = lsp_types::Location {
            uri: other_uri.parse().expect("a valid module URI"),
            range: lsp_types::Range::new(
                lsp_types::Position::new(0, 0),
                lsp_types::Position::new(1, 0),
            ),
        };
        for (state, snapshot) in [("incomplete", &before), ("complete", &after)] {
            assert_eq!(
                prepare_rename(snapshot, uri, at),
                None,
                "{label} ({state}): a whole-module forward is not advertised"
            );
            assert_eq!(
                definition(snapshot, uri, at),
                Some(module_target.clone()),
                "{label} ({state}): the refused token names the whole module target"
            );
            assert_eq!(
                references(snapshot, uri, at, true),
                Vec::new(),
                "{label} ({state}): no occurrence is claimed for the refused token"
            );
            match rename(snapshot, uri, at, "zz") {
                Err(RenameError::IncompleteProject(IncompleteProject(message))) => assert_eq!(
                    message, expected,
                    "{label} ({state}): the message names the whole-module forward"
                ),
                other => panic!(
                    "{label} ({state}): a whole-module forward must never answer an edit; \
                     expected the readable refusal, got {other:?}"
                ),
            }
        }
    }
}

/// **Boundary (the star alias publication) and cleanup**: the alias token the
/// whole-module shape *publishes* (`mid`'s `ns` of `export * as ns from
/// './other'`) is not a rename anchor of this layer either. `prepareRename`
/// answers `None`, `rename` answers a no-op (`Ok(None)`, never a partial
/// `WorkspaceEdit`), and `definition`/`references` claim nothing for it. Two
/// modules publishing the same name for the same target (`mid` and `twin`) are
/// therefore two non-anchors, not one conflated symbol: nothing is enumerated
/// twice and nothing is rewritten.
#[test]
fn the_published_star_alias_is_not_a_rename_anchor() {
    const OTHER: &str = "export const pick = 1;\n";
    const MID: &str = "export * as ns from './other';\n";
    const TWIN: &str = "export * as ns from './other';\n";
    const BARREL: &str = "export { ns } from './mid';\n";
    const MAIN: &str = "import { ns } from './barrel';\nconsole.log(ns.pick);\n";
    let mut project = Project::new();
    let other_uri = project.open("entry/src/main/ets/other.ets", OTHER);
    let mid_uri = project.open("entry/src/main/ets/mid.ets", MID);
    let twin_uri = project.open("entry/src/main/ets/twin.ets", TWIN);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    for (label, uri, source) in [
        ("the publisher", &mid_uri, MID),
        ("the twin publisher", &twin_uri, TWIN),
    ] {
        let at = position_of(source, "ns", 0);
        assert_eq!(
            definition(&snapshot, uri, at),
            Some(lsp_types::Location {
                uri: other_uri.parse().expect("a valid module URI"),
                range: lsp_types::Range::new(
                    lsp_types::Position::new(0, 0),
                    lsp_types::Position::new(1, 0),
                ),
            }),
            "{label}: the published alias names its whole module target"
        );
        assert_eq!(
            references(&snapshot, uri, at, true),
            Vec::new(),
            "{label}: nothing is claimed for the published alias"
        );
        assert_eq!(
            prepare_rename(&snapshot, uri, at),
            None,
            "{label}: the published alias is not advertised"
        );
        match rename(&snapshot, uri, at, "zz") {
            Ok(None) => {}
            other => panic!("{label}: expected a no-op, never a partial edit, got {other:?}"),
        }
    }
}

/// **The reason the boundary is the fixed conclusion** (the design evidence):
/// the module-target identity the clause would have to anchor on is one
/// identity for **the module**, shared by every alias spelling that names it.
/// Two files binding the same module under the same alias word are still two
/// symbols for the rename: renaming one rewrites only its own file's alias and
/// uses and leaves the other file alone. A cross-file set built on that
/// identity would rewrite unrelated aliases of the same module, which is what
/// the whole-module clause refusal avoids.
#[test]
fn the_module_target_identity_is_one_module_and_its_rename_stays_per_file() {
    const LIB: &str = "export function pick(value: number) { return value; }\n";
    const PAGE: &str = "import * as ns from '../lib';\nexport const v = ns.pick(1);\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let one_uri = project.open("entry/src/main/ets/pages/one.ets", PAGE);
    let two_uri = path_to_uri(&project.write("entry/src/main/ets/pages/two.ets", PAGE));
    project.preload();
    let snapshot = project.snapshot();
    let at = position_of(PAGE, "ns", 0);
    assert!(
        prepare_rename(&snapshot, &one_uri, at).is_some(),
        "a namespace alias is a local rename anchor"
    );
    let edit = renamed_edit(&snapshot, &one_uri, at, "renamed");
    assert_eq!(
        touched_uris(&edit),
        vec![one_uri.clone()],
        "the same module bound under the same word in another file is another symbol"
    );
    assert_eq!(
        edits_for(&edit, &one_uri),
        text_edits(PAGE, "ns", &[0, 1], "renamed"),
        "the anchor file's alias and use, each exactly once"
    );
    assert!(
        edits_for(&edit, &two_uri).is_empty(),
        "the other file's alias keeps its spelling"
    );
}

/// **The -review regression, shape B**: `export { default as X } from
/// './lib'`. The clause's *imported* token is the fixed publication name
/// `default`, which is no symbol spelling — yet the occurrence enumeration
/// pushes a `ReExport` row's `imported_range` unconditionally, so it would rewrite
/// that token to the new name and leave `export { zz } from './lib'`, a clause
/// that names nothing.
///
///  must not add a second entry point to that enumeration defect, so the
/// clause token is refused here with its own message. The identical broken set is
/// `export { default as X } from './lib'` rename preserves the
/// `default` token. The bug was that the publication loop added an occurrence
/// for the `default` token, producing invalid edits like `export { zz } from
/// './lib'`. The fix skips the `default` imported name in the enumeration
/// (symmetric to the existing exported-name skip), so the rename now succeeds
/// and only rewrites the alias `X`.
#[test]
fn a_fixed_default_imported_name_preserves_the_default_token() {
    const LIB: &str = "export default 1;\n";
    const BARREL: &str = "export { default as X } from './lib';\n";
    const MAIN: &str = "import { X } from './barrel';\nconsole.log(X);\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let at = position_of(BARREL, "X", 0);

    // The rename should now succeed.
    let edit = rename(&snapshot, &barrel_uri, at, "zz")
        .expect("valid new name")
        .expect("renamable binding");

    // The barrel file: only the alias `X` should be renamed to `zz`, the
    // `default` token must stay untouched.
    let barrel_edits = edits_for(&edit, &barrel_uri);
    assert_eq!(barrel_edits.len(), 1, "only the alias is renamed");
    let barrel_edit = &barrel_edits[0];
    assert_eq!(
        barrel_edit.range,
        range_of(BARREL, "X", 0),
        "the edit targets the alias token"
    );
    assert_eq!(barrel_edit.new_text, "zz");
}

/// Coverage: a named clause whose target resolves through a **fallthrough
/// `export *` hop** (`mid` publishes `export * from './lib'`, `barrel` names `X`
/// through `mid`). Unlike shape A's `export * as ns`, a fallthrough star hop
/// republishes the *declaration itself* under its own name, so the forward is a
/// single declaration and every file that spells the name is enumerable: the
/// caret must produce the declaration-side set and rewrite `lib`, `barrel` and
/// the importer — never refuse.
#[test]
fn a_re_export_clause_through_a_star_hop_anchors_the_declaration_side_set() {
    const LIB: &str = "export const X = 1;\n";
    const MID: &str = "export * from './lib';\n";
    const BARREL: &str = "export { X as ns } from './mid';\n";
    const MAIN: &str = "import { ns } from './barrel';\nconsole.log(ns);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let mid_uri = project.open("entry/src/main/ets/mid.ets", MID);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let main_uri = path_to_uri(&project.path("entry/src/main/ets/main.ets"));
    let declaration_edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");

    for (label, token) in [("the imported name", "X"), ("the exported alias", "ns")] {
        let at = position_of(BARREL, token, 0);
        assert!(
            prepare_rename(&snapshot, &barrel_uri, at).is_some(),
            "{label}: a fallthrough-star forward is a single declaration and must anchor"
        );
        let edit = renamed_edit(&snapshot, &barrel_uri, at, "Y");
        assert_eq!(
            touched_uris(&edit),
            touched_uris(&declaration_edit),
            "{label}: the same documents as the declaration-side rename"
        );
        assert_eq!(
            applied_source(LIB, &edit, &lib_uri),
            "export const Y = 1;\n",
            "{label}: the declaration behind the star hop is rewritten"
        );
        assert_eq!(
            applied_source(MID, &edit, &mid_uri),
            MID,
            "{label}: a fallthrough star publishes no spelling of its own"
        );
        assert_eq!(
            applied_source(BARREL, &edit, &barrel_uri),
            "export { Y as Y } from './mid';\n",
            "{label}: the clause's two tokens both move"
        );
        assert_eq!(
            applied_source(MAIN, &edit, &main_uri),
            "import { Y } from './barrel';\nconsole.log(Y);\n",
            "{label}: the importer moves with the declaration"
        );
    }
}

/// Boundary: the EOF `default` alias (`export { X as default } …`) is not a
/// symbol spelling, and the clause's **imported-name** token still anchors — it
/// names the forwarded declaration, and that half is what this test pins.
///
/// The rest of the clause is **not** asserted here: a caret on the exported
/// `default` token is rejected by `caret_identifier`'s reserved-word filter
/// before any clause classification runs, so an assertion on it would pin the
/// lexer rather than this axis's `entry.exported != "default"` guard. That
/// guard's real effect is on the **enumeration** side (, `scan.rs`), which
/// `the_default_publication_name_is_not_rewritten` already covers.
#[test]
fn a_re_export_clause_default_alias_is_not_an_anchor() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X as default } from './lib';\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.preload();
    let snapshot = project.snapshot();
    assert!(
        prepare_rename(&snapshot, &barrel_uri, position_of(BARREL, "X", 0)).is_some(),
        "the clause's imported name still anchors"
    );
    assert_eq!(
        prepare_rename(&snapshot, &barrel_uri, position_of(BARREL, "default", 0)),
        None,
        "the exported `default` token is a reserved word: the caret answers nothing \
         (the lexer's exclusion, not this axis's guard)"
    );
}

/// The clause token is decided **before** the lexical fallbacks: a same-named
/// local declaration at module scope must not steal it, because the clause's
/// token names the forwarded declaration, not the local. The local tokens stay
/// untouched by the rename.
#[test]
fn a_same_named_local_does_not_steal_a_re_export_clause_token() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "const X = 2;\nconst ns = 3;\nexport { X as ns } from './lib';\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.preload();
    let snapshot = project.snapshot();
    for (label, token) in [("the imported name", "X"), ("the exported alias", "ns")] {
        // Occurrence 1 is the clause's own token; occurrence 0 is the local.
        let at = position_of(BARREL, token, 1);
        assert!(
            prepare_rename(&snapshot, &barrel_uri, at).is_some(),
            "{label}: the clause token anchors despite the same-named local"
        );
        let edit = renamed_edit(&snapshot, &barrel_uri, at, "Y");
        assert_eq!(
            applied_source(BARREL, &edit, &barrel_uri),
            "const X = 2;\nconst ns = 3;\nexport { Y as Y } from './lib';\n",
            "{label}: only the clause tokens move, never the same-named locals"
        );
    }
}

/// The unresolved half of the same rule: a same-named local at an unresolvable
/// clause token must not be renamed either. The caret answers the shape-level
/// refusal, so no edit ever targets the local.
#[test]
fn a_same_named_local_at_an_unresolvable_clause_token_is_never_renamed() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str =
        "const Missing = 1;\nexport { Missing } from './lib';\nexport const used = Missing;\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.preload();
    let snapshot = project.snapshot();
    // Occurrence 1 is the clause's imported name; occurrence 0 is the local.
    let at = position_of(BARREL, "Missing", 1);
    assert_eq!(
        prepare_rename(&snapshot, &barrel_uri, at),
        None,
        "the unresolvable clause token is not advertised, even beside a same-named local"
    );
    let location = format!("{barrel_uri}:{}+{}", at.line, at.character);
    assert_eq!(
        refusal(&snapshot, &barrel_uri, at, "Y"),
        re_export_clause_refusal(ReExportRefusalShape::Unresolved, "Missing", &location),
        "the caret refuses by shape instead of renaming the same-named local"
    );
}

/// Same-name shadowing stays out: a sibling module's own `export const X` is a
/// different declaration, and the barrel's local `ns` is a different symbol
/// again. Renaming either side rewrites only its own occurrences.
#[test]
fn a_shadowing_declaration_stays_out_of_the_alias_rename() {
    const LIB: &str = "export const X = 1;\n";
    const OTHER: &str = "export const X = 2;\n";
    const BARREL: &str = "export { X as ns } from './lib';\n";
    const MAIN: &str = "import { ns } from './barrel';\nconsole.log(ns);\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let other_uri = project.open("entry/src/main/ets/other.ets", OTHER);
    project.write("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    project.preload();
    let snapshot = project.snapshot();
    let barrel_uri = path_to_uri(&project.path("entry/src/main/ets/barrel.ets"));

    // Renaming `lib`'s X renames the alias chain, never the sibling's X.
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");
    assert_eq!(
        applied_source(OTHER, &edit, &other_uri),
        OTHER,
        "the sibling module's own `X` is a different declaration"
    );
    assert!(
        applied_source(BARREL, &edit, &barrel_uri).contains("Y as Y"),
        "the alias of the renamed declaration still moves"
    );

    // Renaming the sibling's X leaves the alias chain untouched: the barrel's
    // clause sources `lib`'s X, not the sibling's.
    let edit = renamed_edit(&snapshot, &other_uri, position_of(OTHER, "X", 0), "Z");
    assert_eq!(
        applied_source(LIB, &edit, &lib_uri),
        LIB,
        "the renamed sibling does not drag the declaration"
    );
    assert_eq!(
        applied_source(BARREL, &edit, &barrel_uri),
        BARREL,
        "the barrel's clause names the other module's X and stays"
    );

    // A same-named local declaration in the barrel is its own symbol: the
    // alias token is rewritten by span, the local is not.
    const LOCAL_BARREL: &str =
        "const ns = 9;\nexport const used = ns;\nexport { X as ns } from './lib';\n";
    let mut local = Project::new();
    let local_lib = local.open("entry/src/main/ets/lib.ets", LIB);
    let local_barrel = local.open("entry/src/main/ets/barrel.ets", LOCAL_BARREL);
    local.preload();
    let snapshot = local.snapshot();
    let edit = renamed_edit(&snapshot, &local_lib, position_of(LIB, "X", 0), "Y");
    assert_eq!(
        edits_for(&edit, &local_barrel),
        combined_text_edits(LOCAL_BARREL, &[("X", &[0]), ("ns", &[2])], "Y"),
        "the clause's alias token is rewritten, the local `ns` is not"
    );
}

/// An exported alias is also spellable through a whole-module target of the
/// module that publishes it: `import * as M from './barrel'; M.ns` names the
/// same declaration by the alias, and `export * as M from './barrel'` reaches
/// the same target through a re-export. Neither reading is a binding of the
/// barrel or a re-export row of the *importing* file, so the qualified reader
/// resolves them; leaving one out while renaming the alias would be exactly the
/// partial edit the rule forbids.
#[test]
fn a_qualified_read_of_an_exported_alias_is_rewritten() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X as ns } from './lib';\n";
    struct Case {
        label: &'static str,
        root: &'static str,
        main: &'static str,
        after_main: &'static str,
    }
    let cases = [
        Case {
            label: "a namespace import",
            root: "",
            main: "import * as M from './barrel';\nconsole.log(M.ns);\n",
            after_main: "import * as M from './barrel';\nconsole.log(M.Y);\n",
        },
        Case {
            label: "an `export * as` route",
            root: "export * as M from './barrel';\n",
            main: "import { M } from './root';\nconsole.log(M.ns);\n",
            after_main: "import { M } from './root';\nconsole.log(M.Y);\n",
        },
    ];
    for case in cases {
        let mut project = Project::new();
        project.write("entry/src/main/ets/barrel.ets", BARREL);
        if !case.root.is_empty() {
            project.write("entry/src/main/ets/root.ets", case.root);
        }
        project.write("entry/src/main/ets/main.ets", case.main);
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.preload();
        let snapshot = project.snapshot();
        let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");
        assert_eq!(
            applied_source(
                case.main,
                &edit,
                &path_to_uri(&project.path("entry/src/main/ets/main.ets"))
            ),
            case.after_main,
            "{}: the qualified read of the alias renames with it",
            case.label
        );
    }
}

/// The publication name `default` is not a spelling of the symbol: `export { X
/// as default }` publishes the module default, and renaming `X` must not turn
/// it into a named export. The default importer keeps its binding either way.
#[test]
fn the_default_publication_name_is_not_rewritten() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X as default } from './lib';\n";
    const MAIN: &str = "import value from './barrel';\nconsole.log(value);\n";
    let mut project = Project::new();
    project.write("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "X", 0), "Y");
    assert_eq!(
        applied_source(
            BARREL,
            &edit,
            &path_to_uri(&project.path("entry/src/main/ets/barrel.ets"))
        ),
        "export { Y as default } from './lib';\n",
        "the fixed default publication name stays `default`"
    );
}

/// An incomplete table refuses the cross-file alias rename with the table's own
/// message — the failure path is a refusal, never the barrel's imported name
/// alone. The complete table is what turns the same request into the full edit.
#[test]
fn an_incomplete_table_refuses_the_alias_rename_before_a_partial_edit() {
    const LIB: &str = "export const X = 1;\n";
    const BARREL: &str = "export { X as ns } from './lib';\n";
    let mut project = Project::new();
    project.write("entry/src/main/ets/barrel.ets", BARREL);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let incomplete = project.snapshot();
    assert_refused_without_table(&incomplete, &lib_uri, position_of(LIB, "X", 0), "X", "Y");

    project.preload();
    let complete = project.snapshot();
    let edit = renamed_edit(&complete, &lib_uri, position_of(LIB, "X", 0), "Y");
    assert_eq!(
        edits_for(
            &edit,
            &path_to_uri(&project.path("entry/src/main/ets/barrel.ets"))
        ),
        combined_text_edits(BARREL, &[("X", &[0]), ("ns", &[0])], "Y"),
        "the complete table answers the full clause, not a partial edit"
    );
}

// ============ the local alias IS the export name =====================
//
//  established the alias closure for a clause that publishes a declaration
// under a **new** name — `export { X as ns } from './lib'` and its
// import-forwarded spelling rename the clause's imported-name token, the
// exported alias and every importer together, because the alias is a span of
// its own that spells something other than the binding it forwards.
//
// The adjacent boundary is the clause that publishes the binding **under its
// own local name**, with no `as`:
//
// ```text
// import { a as b } from './lib';
// export { b };            // the published name IS the alias token
// ```
//
// …and its self-import `import { a as a }; export { a };`. Here the published
// name and the local alias are **one span**, and both halves of the closure see
// it: the importer scan reads the token as a use of the local alias, while the
// publication scan reads it as the name other files bind.
// [`Navigation::occurrences`]'s `(uri, range)` dedup keeps the first of the two,
// so whichever reader ran first decided the outcome: the declaration, the
// importer and the barrel's imported name all moved to the new name while
// `export { b }` kept `b` — the `R0-EXPORT-ALIAS-LOCAL-NAME` defect reports.
//
// **The rule now, and it is a rule about the clause rather than about the
// shape: a local name its own file publishes under its own spelling is not
// private.** The discriminator is whether the clause gave the published name a
// token of its own (`ExportEntry::publishes_local_name`, the analysis layer's
// one answer on it):
//
// * `export { b }` and `import { a as a }; export { a }` — no `as`, so there is
//   nothing a rename of the published name could rewrite without **inventing**
//   an `as` clause. The local name therefore *is* the exported name and moves
//   with the declaration: `import { zz as zz }; export { zz };`.
// * `export { b as b }` (the explicit self-alias) and `export { b as ns }`
//   (the container alias) — the published name has a span of its own, `b` keeps
//   meaning only inside this file, and today's answer stands unchanged:
//   `import { zz as b }; export { b as zz };`.
//
// The half that made the product **illegal** is the first one: renaming only
// the published name answered `import { zz as b }; export { zz };`, whose clause
// binds nothing and publishes nothing, leaving the page's `zz` dangling. That
// inconsistency is invisible to a string comparison and obvious to a re-analysis,
// which is why
// `the_local_alias_export_product_is_resolved_closed_in_every_spelling` applies
// the edits, re-analyses from scratch and asks `definition`/`references` of the
// result, while the tests beside it compare bytes.
//
// **The boundary with `rename_refuses_exported_local_alias` is the anchor, not
// the shape.** That refusal owns the **alias-side** rename — the caret on `b`
// in the barrel, whose edit set is this file's own tokens keyed by the alias's
// spans. Publishing the alias makes those tokens a name other files bind, and
// no table state can enumerate those importers into a file-local set, so it is
// refused in *every* table state. This section owns the **declaration-side**
// rename — the caret on `a` in the library, whose mode is the whole chain and
// whose closure *can* reach the barrel and the importer. Pinning both
// directions on one fixture is what keeps them from drifting into a claim about
// the same anchor.

/// The issue's reproduction, byte for byte, in all three spellings of the
/// boundary: `export { b }`, the explicit self-alias `export { b as b }` and
/// the self-import `import { a as a }; export { a }`.
///
/// The declaration, the barrel's **published name** and the importer all move
/// to the new name together, and **what the local alias does is decided by the
/// clause, not by the shape**: a clause that spells the published name with
/// its own local-name token (`export { b }`, `import { a as a }; export { a };`
/// — no `as` between them) has nothing else to rename, so the local name is
/// **not** private and follows the declaration to `zz`; a clause that gives
/// the published name a token of its own (`export { b as b }`, and the
/// container alias `export { b as ns }` below) keeps the local alias private
/// and writes `export { b as zz }`.
///
/// The first group is what makes the product re-parse: `import { zz as b };
/// export { zz };` binds no `zz`, so the barrel would publish nothing and the
/// importer's `zz` would dangle. See
/// `the_local_alias_export_product_is_resolved_closed_in_every_spelling` for
/// the closure proof that a string comparison cannot give.
#[test]
fn a_local_alias_that_is_the_export_name_renames_consistently() {
    const LIB: &str = "export const a = 1;\n";
    struct Case {
        label: &'static str,
        barrel: &'static str,
        after_barrel: &'static str,
        main: &'static str,
        after_main: &'static str,
    }
    let cases = [
        Case {
            label: "`export { b }`: the published name is the alias token",
            barrel: "import { a as b } from './lib';\nexport { b };\n",
            after_barrel: "import { zz as zz } from './lib';\nexport { zz };\n",
            main: "import { b } from './barrel';\nconsole.log(b);\n",
            after_main: "import { zz } from './barrel';\nconsole.log(zz);\n",
        },
        Case {
            label: "`export { b as b }`: the explicit self-alias",
            barrel: "import { a as b } from './lib';\nexport { b as b };\n",
            after_barrel: "import { zz as b } from './lib';\nexport { b as zz };\n",
            main: "import { b } from './barrel';\nconsole.log(b);\n",
            after_main: "import { zz } from './barrel';\nconsole.log(zz);\n",
        },
        Case {
            label: "`export { b as ns }`: the container alias stays private",
            barrel: "import { a as b } from './lib';\nexport { b as ns };\n",
            after_barrel: "import { zz as b } from './lib';\nexport { b as zz };\n",
            main: "import { ns } from './barrel';\nconsole.log(ns);\n",
            after_main: "import { zz } from './barrel';\nconsole.log(zz);\n",
        },
        Case {
            label: "`import { a as a }; export { a }`: the self-import",
            barrel: "import { a as a } from './lib';\nexport { a };\n",
            after_barrel: "import { zz as zz } from './lib';\nexport { zz };\n",
            main: "import { a } from './barrel';\nconsole.log(a);\n",
            after_main: "import { zz } from './barrel';\nconsole.log(zz);\n",
        },
    ];
    for case in cases {
        let mut project = Project::new();
        project.write("entry/src/main/ets/barrel.ets", case.barrel);
        project.write("entry/src/main/ets/main.ets", case.main);
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.preload();
        let snapshot = project.snapshot();
        let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "a", 0), "zz");
        assert_eq!(
            applied_source(LIB, &edit, &lib_uri),
            "export const zz = 1;\n",
            "{}: the declaration",
            case.label
        );
        assert_eq!(
            applied_source(
                case.barrel,
                &edit,
                &path_to_uri(&project.path("entry/src/main/ets/barrel.ets"))
            ),
            case.after_barrel,
            "{}: the barrel's published name moves with the declaration, and its \
             local alias joins it exactly when the clause published that very \
             token",
            case.label
        );
        assert_eq!(
            applied_source(
                case.main,
                &edit,
                &path_to_uri(&project.path("entry/src/main/ets/main.ets"))
            ),
            case.after_main,
            "{}: the importer binds the name the barrel now publishes, so no file \
             keeps the old one",
            case.label
        );
    }
}

/// The explicit "never a stale published name" pin: the clause's token is an
/// **edit target** of the rename, not only the import's imported-name token. An
/// implementation that enumerated the importer but left the clause alone would
/// answer `export { b }` beside `import { zz }` — the `TS2305` (the module does
/// not export `zz`) the consistency rule forbids.
///
/// The edit list is pinned exactly, because it is what separates the two
/// halves of the boundary token by token: the imported-name token is **always**
/// rewritten (the specifier must keep spelling the renamed export), the clause
/// token is rewritten (it is the published name), and the import's **alias**
/// token is rewritten **only when the clause published that same token** —
/// `export { b }` gives the barrel no other spelling of its published name, so
/// leaving `b` behind would produce code that does not parse, while
/// `export { b as b }` gave it one and keeps the alias private.
#[test]
fn a_local_alias_export_never_leaves_the_published_name_behind() {
    const LIB: &str = "export const a = 1;\n";
    struct Case {
        label: &'static str,
        barrel: &'static str,
        /// The `(needle, occurrence)` pairs the rename rewrites: the import's
        /// imported-name token, its alias token where the clause publishes it,
        /// and the clause's published token.
        edited: &'static [(&'static str, &'static [usize])],
        /// The import clause after the rename: the alias keeps its own spelling
        /// only where the clause gave the published name a token of its own.
        alias_clause: &'static str,
    }
    let cases = [
        Case {
            label: "`export { b }`: the alias token is the published name",
            barrel: "import { a as b } from './lib';\nexport { b };\n",
            edited: &[("a", &[0]), ("b", &[0, 1])],
            alias_clause: "import { zz as zz }",
        },
        Case {
            label: "`export { b as b }`: the alias token stays private",
            barrel: "import { a as b } from './lib';\nexport { b as b };\n",
            edited: &[("a", &[0]), ("b", &[2])],
            alias_clause: "import { zz as b }",
        },
        Case {
            label: "`import { a as a }; export { a }`: the self-import follows",
            barrel: "import { a as a } from './lib';\nexport { a };\n",
            edited: &[("a", &[0, 1, 2])],
            alias_clause: "import { zz as zz }",
        },
    ];
    for case in cases {
        let mut project = Project::new();
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        let barrel_uri = project.open("entry/src/main/ets/barrel.ets", case.barrel);
        project.preload();
        let snapshot = project.snapshot();
        let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "a", 0), "zz");
        assert_eq!(
            edits_for(&edit, &barrel_uri),
            combined_text_edits(case.barrel, case.edited, "zz"),
            "{}: the import's imported name and the clause's published name are both \
             rewritten, and the alias token joins them exactly when the clause \
             published it",
            case.label
        );
        assert!(
            applied_source(case.barrel, &edit, &barrel_uri).contains(case.alias_clause),
            "{}: the import clause's own alias shape",
            case.label
        );
    }
}

/// The boundary is **transitive**: a chain of barrels that each publish a
/// binding under its own local alias moves every hop at once. `mid` publishes
/// `b` for `lib`'s `a` and `barrel` publishes `c` for `mid`'s `b`; the page
/// imports `c`. Every published name lands on the new spelling and every
/// private alias keeps its own.
#[test]
fn a_three_file_local_alias_export_chain_renames_every_hop() {
    const LIB: &str = "export const a = 1;\n";
    const MID: &str = "import { a as b } from './lib';\nexport { b };\n";
    const BARREL: &str = "import { b as c } from './mid';\nexport { c };\n";
    const MAIN: &str = "import { c } from './barrel';\nconsole.log(c);\n";
    let mut project = Project::new();
    project.write("entry/src/main/ets/mid.ets", MID);
    project.write("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "a", 0), "zz");
    for (rel, source, expected) in [
        ("entry/src/main/ets/lib.ets", LIB, "export const zz = 1;\n"),
        (
            "entry/src/main/ets/mid.ets",
            MID,
            "import { zz as zz } from './lib';\nexport { zz };\n",
        ),
        (
            "entry/src/main/ets/barrel.ets",
            BARREL,
            "import { zz as zz } from './mid';\nexport { zz };\n",
        ),
        (
            "entry/src/main/ets/main.ets",
            MAIN,
            "import { zz } from './barrel';\nconsole.log(zz);\n",
        ),
    ] {
        assert_eq!(
            applied_source(source, &edit, &path_to_uri(&project.path(rel))),
            expected,
            "{rel}"
        );
    }
}

/// Identity, not spelling — the rule the publication must not over-read. A
/// sibling module's same-named declaration is a different symbol and stays out;
/// a **neighbouring binding** of the same file published under its own alias
/// stays out too, in both directions: renaming `lib`'s `a` moves only the `b`
/// entry of the clause, and renaming `other`'s `c` moves only the `d` one.
#[test]
fn a_neighbouring_binding_stays_out_of_the_publication_rename() {
    const LIB: &str = "export const a = 1;\n";
    const OTHER: &str = "export const c = 2;\n";
    const BARREL: &str =
        "import { a as b } from './lib';\nimport { c as d } from './other';\nexport { b, d };\n";
    const MAIN: &str = "import { b, d } from './barrel';\nconsole.log(b, d);\n";
    let mut project = Project::new();
    project.write("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    let other_uri = project.open("entry/src/main/ets/other.ets", OTHER);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.preload();

    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "a", 0), "zz");
    assert_eq!(
        applied_source(OTHER, &edit, &other_uri),
        OTHER,
        "the neighbouring module's own declaration is a different symbol"
    );
    assert_eq!(
        applied_source(
            BARREL,
            &edit,
            &path_to_uri(&project.path("entry/src/main/ets/barrel.ets"))
        ),
        "import { zz as zz } from './lib';\nimport { c as d } from './other';\nexport { zz, d };\n",
        "only the entry published for the renamed binding moves — and with it that \
         binding's own local alias, which this clause published under its own spelling, \
         while the neighbouring binding's alias `d` is untouched"
    );
    assert_eq!(
        applied_source(
            MAIN,
            &edit,
            &path_to_uri(&project.path("entry/src/main/ets/main.ets"))
        ),
        "import { zz, d } from './barrel';\nconsole.log(zz, d);\n",
        "and so does only its importer"
    );

    let snapshot = project.snapshot();
    let edit = renamed_edit(&snapshot, &other_uri, position_of(OTHER, "c", 0), "ee");
    assert_eq!(
        applied_source(
            BARREL,
            &edit,
            &path_to_uri(&project.path("entry/src/main/ets/barrel.ets"))
        ),
        "import { a as b } from './lib';\nimport { ee as ee } from './other';\nexport { b, ee };\n",
        "the same clause read from the other binding: identity decides, not spelling"
    );

    // A sibling declaration with the **same** name, in a module the barrel does
    // not import, is a different symbol too: renaming it drags nothing here.
    const SIBLING: &str = "export const a = 2;\n";
    let mut shadowed = Project::new();
    shadowed.write("entry/src/main/ets/barrel.ets", BARREL);
    let sibling_uri = shadowed.open("entry/src/main/ets/sibling.ets", SIBLING);
    shadowed.open("entry/src/main/ets/lib.ets", LIB);
    shadowed.preload();
    let snapshot = shadowed.snapshot();
    let edit = renamed_edit(&snapshot, &sibling_uri, position_of(SIBLING, "a", 0), "sib");
    assert_eq!(
        applied_source(
            BARREL,
            &edit,
            &path_to_uri(&shadowed.path("entry/src/main/ets/barrel.ets"))
        ),
        BARREL,
        "the clause names `lib`'s declaration, not the sibling's"
    );
}

/// The failure path is the table's own refusal, never a partial edit: before the
/// preload the shape is refused with the incompleteness message (the edit would
/// reach the closed barrel), and the complete table is what turns the same
/// request into the full edit. The gate reads the snapshot's captured signal,
/// so the preload — and nothing about the anchor — is what moves the behaviour.
#[test]
fn an_incomplete_table_refuses_the_local_alias_export_before_a_partial_edit() {
    const LIB: &str = "export const a = 1;\n";
    const BARREL: &str = "import { a as b } from './lib';\nexport { b };\n";
    const MAIN: &str = "import { b } from './barrel';\nconsole.log(b);\n";
    let mut project = Project::new();
    project.write("entry/src/main/ets/barrel.ets", BARREL);
    project.write("entry/src/main/ets/main.ets", MAIN);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let incomplete = project.snapshot();
    assert_refused_without_table(&incomplete, &lib_uri, position_of(LIB, "a", 0), "a", "zz");

    project.preload();
    let complete = project.snapshot();
    let edit = renamed_edit(&complete, &lib_uri, position_of(LIB, "a", 0), "zz");
    assert_eq!(
        applied_source(
            BARREL,
            &edit,
            &path_to_uri(&project.path("entry/src/main/ets/barrel.ets"))
        ),
        "import { zz as zz } from './lib';\nexport { zz };\n",
        "the complete table answers the whole closure, not the barrel's import alone"
    );
    assert_eq!(
        applied_source(
            MAIN,
            &edit,
            &path_to_uri(&project.path("entry/src/main/ets/main.ets"))
        ),
        "import { zz } from './barrel';\nconsole.log(zz);\n",
        "including the importer that binds the published name"
    );
}

/// The two answers on **one** fixture, which is what keeps the declaration-side
/// rewrite and the alias-side refusal from being read as two verdicts about the
/// same rename ('s acceptance criterion 3).
///
/// The barrel of this fixture holds three distinct `b` tokens, and each one is
/// a **different anchor** with its own verdict — pinning only one of them is how
/// the other two could drift without anything going red:
///
/// ```text
/// import { a as b } from './lib';   // (0) the alias token — `b` is bound here
/// export { b };                     // (1) the clause token — `b` is published here
/// export const used = b;            // (2) a plain local read of the alias
/// ```
///
/// Caret on `a` in the library: the whole-chain closure, answered with the
/// declaration, the published name and the importer together — and, because
/// clause (1) spells the published name with the very token that names the
/// binding, with the alias and its local read too.
///
/// Caret on any of the three `b` tokens — the alias token the library's rename
/// rewrites **from the other direction**, the clause token, and the plain read
/// — is the alias-side shape: its edit set is this file's own tokens keyed by
/// the alias's spans, the export clause makes those tokens a name other files
/// bind, and no table state can cover them. All three stay refused in **every**
/// table state, `prepareRename` included, with the shape's own message rather
/// than the table's. The boundary is the **anchor**, not the shape.
#[test]
fn the_declaration_rename_and_the_alias_rename_answer_differently_on_one_shape() {
    const LIB: &str = "export const a = 1;\n";
    const BARREL: &str = "import { a as b } from './lib';\nexport { b };\nexport const used = b;\n";
    const MAIN: &str = "import { b } from './barrel';\nconsole.log(b);\n";
    let mut project = Project::new();
    project.write("entry/src/main/ets/main.ets", MAIN);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.preload();
    let snapshot = project.snapshot();

    // The declaration side: consistent, and every spelling of the published name
    // moves with it.
    let edit = renamed_edit(&snapshot, &lib_uri, position_of(LIB, "a", 0), "zz");
    assert_eq!(
        applied_source(BARREL, &edit, &barrel_uri),
        "import { zz as zz } from './lib';\nexport { zz };\nexport const used = zz;\n",
        "this clause published the alias token itself, so the alias and its local use \
         follow the declaration with it — the local name was never private"
    );

    // The alias side: refused, in the same complete-table snapshot, at **each**
    // of the three anchors. The first one is the alias token the answer above
    // rewrote; the other two are the clause token and the plain local read.
    for (occurrence, what) in [
        (0, "the import's alias token"),
        (1, "the export clause's published token"),
        (2, "the barrel's plain local read"),
    ] {
        let anchor = position_of(BARREL, "b", occurrence);
        assert!(
            rename_requires_complete_project(&snapshot, &barrel_uri, anchor),
            "{what}: an alias an export clause names is not table-free"
        );
        assert_eq!(
            prepare_rename(&snapshot, &barrel_uri, anchor),
            None,
            "{what}: prepareRename must not advertise the alias-side rename"
        );
        assert_eq!(
            refusal(&snapshot, &barrel_uri, anchor, "other"),
            exported_alias_refusal("b"),
            "{what}: the alias-side refusal keeps its own message and its own scope"
        );
    }
}

/// The cleanup path: the closure leaves **one occurrence per token**.
///
/// The fix removes a stale reading of the clause token rather than adding a
/// second one on top of it, so the reference set still carries exactly one entry
/// per spelling — the import's imported name, the private alias, the clause's
/// published name, the barrel's local use, the importer's specifier and its use,
/// plus the declaration. A repair that had pushed the publication a second time
/// and left the dedup to arbitrate would report the clause twice; one that had
/// dropped the alias along with the use would lose the private spelling. Both
/// are visible here and nowhere else.
#[test]
fn the_local_alias_export_closure_leaves_one_occurrence_per_token() {
    const LIB: &str = "export const a = 1;\n";
    const BARREL: &str = "import { a as b } from './lib';\nexport { b };\nexport const used = b;\n";
    const MAIN: &str = "import { b } from './barrel';\nconsole.log(b);\n";
    let mut project = Project::new();
    project.write("entry/src/main/ets/main.ets", MAIN);
    let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
    project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.preload();
    let snapshot = project.snapshot();
    let found: Vec<(String, u32, u32)> =
        references(&snapshot, &lib_uri, position_of(LIB, "a", 0), true)
            .into_iter()
            .map(|location| {
                (
                    location
                        .uri
                        .path()
                        .to_string()
                        .rsplit('/')
                        .next()
                        .expect("a file name")
                        .to_string(),
                    location.range.start.line,
                    location.range.start.character,
                )
            })
            .collect();
    assert_eq!(
        found,
        vec![
            // the declaration, and the barrel's two tokens on line 0: the
            // imported name and the alias this clause publishes
            ("lib.ets".to_string(), 0, 13),
            ("barrel.ets".to_string(), 0, 9),
            ("barrel.ets".to_string(), 0, 14),
            // the clause's published name — reported once
            ("barrel.ets".to_string(), 1, 9),
            // the barrel's local read of that name
            ("barrel.ets".to_string(), 2, 20),
            // the importer's specifier and its use
            ("main.ets".to_string(), 0, 9),
            ("main.ets".to_string(), 1, 12),
        ],
        "one occurrence per spelling: no duplicate publication, and the published alias \
         still reported"
    );
}

/// A **fresh** analysis host over the sources a rename produced, and the URI of
/// each file.
///
/// The re-analysis is a new host over new files on purpose, and the reason is
/// load-bearing for every assertion below: [`AnalysisHost`] captures the
/// published inputs once (`preload_project` publishes a snapshot, it does not
/// watch the files), so re-opening the *edited* text in the *same* host would
/// leave the queries reading the pre-edit tree and the probe would pass for the
/// wrong reason. Nothing in this file is built on in-place reload, and nothing
/// claims it works.
///
/// `uris` is keyed by the fixture-relative path so a case can name the file it
/// wants to probe without carrying the temp root around.
fn reanalyse(sources: &[(&str, String)]) -> (Project, BTreeMap<String, String>) {
    let mut project = Project::new();
    let mut uris = BTreeMap::new();
    for (rel, text) in sources {
        uris.insert((*rel).to_string(), project.open(rel, text));
    }
    project.preload();
    (project, uris)
}

/// The `(file, line, character)` of a location, so a closure assertion reads as
/// the spelling it is about rather than as a URI with a temp root in it.
fn spelling_of(location: &lsp_types::Location) -> (String, u32, u32) {
    (
        location
            .uri
            .path()
            .to_string()
            .rsplit('/')
            .next()
            .expect("a file name")
            .to_string(),
        location.range.start.line,
        location.range.start.character,
    )
}

/// The **use** set of the anchor — every occurrence but the declaration — in
/// the same spelling coordinates.
fn use_spellings(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Vec<(String, u32, u32)> {
    references(snapshot, uri, position, false)
        .iter()
        .map(spelling_of)
        .collect()
}

/// The reference set of the anchor, declaration included, in the same spelling
/// coordinates.
fn reference_spellings(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Vec<(String, u32, u32)> {
    references(snapshot, uri, position, true)
        .iter()
        .map(spelling_of)
        .collect()
}

/// The position of the **last** whole-word `needle` in `source`.
///
/// Every applied barrel here publishes the renamed name exactly once, in its
/// export clause, and the clause's own spelling decides whether that token sits
/// before or after an `as` — so "the last one" is the published name in every
/// shape without the test having to spell a column per case.
fn last_of(source: &str, needle: &str) -> lsp_types::Position {
    let count = source
        .split_whitespace()
        .filter(|word| *word == needle)
        .count();
    position_of(source, needle, count - 1)
}

/// The **closure** probe, as opposed to the string comparison the rest of this
/// section does: the rename is applied to every file, the result is re-analysed
/// from scratch, and the answer is asked of the *re-analysed* tree.
///
/// The rule under test is the roadmap's, not this section's: a rename answers a
/// `WorkspaceEdit` whose product is **valid, resolved code**. Every pin
/// elsewhere in this section compares strings, and a string comparison is
/// perfectly happy to pin a product that does not compile — the product
/// `import { zz as b } from './lib'; export { zz };` renames nothing that
/// exists, publishes no name at all, and still reads exactly like the rule it
/// claims to follow. The three probes below are what a consumer of the
/// resulting file would actually see:
///
/// * `definition` on the **importer's** imported name lands back on the
///   **library declaration** — on the broken product it answered the importer's
///   own `zz`, because nothing resolves `zz` anywhere;
/// * `references` on the library declaration reaches the **importer** — on the
///   broken product it stopped at the barrel, missing both main and the
///   clause token the barrel renamed;
/// * `definition` on the **barrel's** clause token lands on the library
///   declaration too, which can only happen if the clause re-parsed into an
///   export row and that row still forwards to the declaration.
///
/// The first probe alone fails on the broken product, which is the point: it
/// is the assertion that no amount of "the strings look consistent" can
/// substitute for.
#[test]
fn the_local_alias_export_product_is_resolved_closed_in_every_spelling() {
    const LIB: &str = "export const a = 1;\n";
    const AFTER_LIB: &str = "export const zz = 1;\n";
    type Spelling = (String, u32, u32);
    const DECLARATION: (u32, u32) = (0, 13);
    fn at(spelling: &str, line: u32, character: u32) -> Spelling {
        (spelling.to_string(), line, character)
    }
    struct Case {
        label: &'static str,
        barrel: &'static str,
        main: &'static str,
        /// The use set the **page's** imported name must have: every other
        /// spelling of the one name the barrel published. It carries the
        /// clause's local-name token and — where the clause wrote an `as` —
        /// the published alias token too.
        uses: Vec<Spelling>,
        /// The whole reference set of the **library declaration**, declaration
        /// included.
        references: Vec<Spelling>,
    }
    // The four spellings of the boundary: the two with no `as` (where the
    // local name joins the rename) and the two with one (where it stays
    // private). All four must reach the same closure, which is the point:
    // a product that satisfies the strings can still differ in whether it
    // resolves.
    let cases = [
        Case {
            label: "`export { b }`",
            barrel: "import { a as b } from './lib';\nexport { b };\n",
            main: "import { b } from './barrel';\nconsole.log(b);\n",
            uses: vec![
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
            references: vec![
                at("lib.ets", DECLARATION.0, DECLARATION.1),
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
        },
        Case {
            label: "`import { a as a }; export { a }`",
            barrel: "import { a as a } from './lib';\nexport { a };\n",
            main: "import { a } from './barrel';\nconsole.log(a);\n",
            uses: vec![
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
            references: vec![
                at("lib.ets", DECLARATION.0, DECLARATION.1),
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
        },
        Case {
            label: "`export { b as b }`",
            barrel: "import { a as b } from './lib';\nexport { b as b };\n",
            main: "import { b } from './barrel';\nconsole.log(b);\n",
            uses: vec![
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("barrel.ets", 1, 14),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
            references: vec![
                at("lib.ets", DECLARATION.0, DECLARATION.1),
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("barrel.ets", 1, 14),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
        },
        Case {
            label: "`export { b as ns }`",
            barrel: "import { a as b } from './lib';\nexport { b as ns };\n",
            main: "import { ns } from './barrel';\nconsole.log(ns);\n",
            uses: vec![
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("barrel.ets", 1, 14),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
            references: vec![
                at("lib.ets", DECLARATION.0, DECLARATION.1),
                at("barrel.ets", 0, 9),
                at("barrel.ets", 0, 15),
                at("barrel.ets", 1, 9),
                at("barrel.ets", 1, 14),
                at("main.ets", 0, 9),
                at("main.ets", 1, 12),
            ],
        },
    ];
    for case in cases {
        let lib_rel = "entry/src/main/ets/lib.ets";
        let barrel_rel = "entry/src/main/ets/barrel.ets";
        let main_rel = "entry/src/main/ets/main.ets";
        let mut project = Project::new();
        project.write(barrel_rel, case.barrel);
        project.write(main_rel, case.main);
        let lib_uri = project.open(lib_rel, LIB);
        project.preload();
        let edit = renamed_edit(
            &project.snapshot(),
            &lib_uri,
            position_of(LIB, "a", 0),
            "zz",
        );
        let after_barrel =
            applied_source(case.barrel, &edit, &path_to_uri(&project.path(barrel_rel)));
        let after_main = applied_source(case.main, &edit, &path_to_uri(&project.path(main_rel)));
        assert_eq!(
            after_main, "import { zz } from './barrel';\nconsole.log(zz);\n",
            "{}: the page binds the name the barrel now publishes",
            case.label
        );

        // …the applied text, re-analysed from scratch.
        let (after, uris) = reanalyse(&[
            (lib_rel, AFTER_LIB.to_string()),
            (barrel_rel, after_barrel),
            (main_rel, after_main.clone()),
        ]);
        let snapshot = after.snapshot();

        assert_eq!(
            definition(
                &snapshot,
                &uris[main_rel],
                position_of(&after_main, "zz", 0)
            )
            .as_ref()
            .map(spelling_of),
            Some(at("lib.ets", DECLARATION.0, DECLARATION.1)),
            "{}: the page's `zz` must resolve THROUGH the barrel's export clause back \
             to the library declaration. The broken product — `import {{ zz as b }}; \
             export {{ zz }};`, which publishes nothing because `zz` binds nothing — \
             answered the page itself.",
            case.label
        );
        assert_eq!(
            use_spellings(
                &snapshot,
                &uris[main_rel],
                position_of(&after_main, "zz", 0)
            ),
            case.uses,
            "{}: the page's `zz` and the barrel's published name are one symbol, so the \
             clause is a publication of a name the page really binds",
            case.label
        );
        assert_eq!(
            reference_spellings(&snapshot, &uris[lib_rel], position_of(AFTER_LIB, "zz", 0)),
            case.references,
            "{}: the renamed declaration's reference set reaches every file that spells \
             it — the broken product stopped after the barrel",
            case.label
        );
    }
}

/// The same closure through a **chain** of barrels, where a broken hop is the
/// hardest product to see: each hop's published name is a name only the next
/// file binds, so a single stale hop leaves the page importing something two
/// modules no longer publish, and the first probe on the page answers the page
/// itself.
#[test]
fn a_local_alias_export_chain_stays_resolved_closed_at_every_hop() {
    const LIB: &str = "export const a = 1;\n";
    const MID: &str = "import { a as b } from './lib';\nexport { b };\n";
    const BARREL: &str = "import { b as c } from './mid';\nexport { c };\n";
    const MAIN: &str = "import { c } from './barrel';\nconsole.log(c);\n";
    let lib_rel = "entry/src/main/ets/lib.ets";
    let mid_rel = "entry/src/main/ets/mid.ets";
    let barrel_rel = "entry/src/main/ets/barrel.ets";
    let main_rel = "entry/src/main/ets/main.ets";
    let mut project = Project::new();
    project.write(mid_rel, MID);
    project.write(barrel_rel, BARREL);
    project.write(main_rel, MAIN);
    let lib_uri = project.open(lib_rel, LIB);
    project.preload();
    let edit = renamed_edit(
        &project.snapshot(),
        &lib_uri,
        position_of(LIB, "a", 0),
        "zz",
    );
    let after: Vec<(&str, String)> = vec![
        (lib_rel, "export const zz = 1;\n".to_string()),
        (
            mid_rel,
            applied_source(MID, &edit, &path_to_uri(&project.path(mid_rel))),
        ),
        (
            barrel_rel,
            applied_source(BARREL, &edit, &path_to_uri(&project.path(barrel_rel))),
        ),
        (
            main_rel,
            applied_source(MAIN, &edit, &path_to_uri(&project.path(main_rel))),
        ),
    ];
    let (after_project, uris) = reanalyse(&after);
    let snapshot = after_project.snapshot();
    assert_eq!(
        definition(
            &snapshot,
            &uris[main_rel],
            position_of(&after[3].1, "zz", 0)
        )
        .as_ref()
        .map(spelling_of),
        Some(("lib.ets".to_string(), 0, 13)),
        "the page's `zz` resolves through both barrels to the library declaration"
    );
    // Every hop's clause resolves too: `mid`'s `zz` is `barrel`'s import, and
    // `barrel`'s `zz` is the page's.
    assert_eq!(
        definition(&snapshot, &uris[mid_rel], last_of(&after[1].1, "zz"))
            .as_ref()
            .map(spelling_of),
        Some(("lib.ets".to_string(), 0, 13)),
        "`mid` re-publishes a resolvable name"
    );
    assert_eq!(
        definition(&snapshot, &uris[barrel_rel], last_of(&after[2].1, "zz"))
            .as_ref()
            .map(spelling_of),
        Some(("barrel.ets".to_string(), 0, 15)),
        "`barrel` re-publishes through its own local import binding"
    );
    assert_eq!(
        reference_spellings(&snapshot, &uris[lib_rel], position_of(&after[0].1, "zz", 0)),
        // Sorted by document URI, which is the layer's own deterministic order:
        // `barrel.ets` < `main.ets` < `mid.ets`.
        vec![
            ("lib.ets".to_string(), 0, 13),
            ("barrel.ets".to_string(), 0, 9),
            ("barrel.ets".to_string(), 0, 15),
            ("barrel.ets".to_string(), 1, 9),
            ("main.ets".to_string(), 0, 9),
            ("main.ets".to_string(), 1, 12),
            ("mid.ets".to_string(), 0, 9),
            ("mid.ets".to_string(), 0, 15),
            ("mid.ets".to_string(), 1, 9),
        ],
        "one occurrence per spelling at every hop of the chain"
    );
}

/// The **role** of the clause token is part of the repair and is otherwise
/// invisible: `textDocument/documentHighlight` reads `Role::ImportSpecifier`
/// as `WRITE` and a plain `Role::Use` through the CST classifier, so a clause
/// that became a publication shows up as a read becoming a write.
///
/// Pinned here because the change is load-bearing in both directions — the token
/// must stop reading as a local use (it is the name another file binds), and the
/// local read beside it must stay one (`export const used = b;` is still just a
/// read of a local binding). A repair that made the whole clause region a
/// publication would satisfy the first assertion and lose the second.
#[test]
fn the_local_alias_export_clause_token_is_a_publication_not_a_use() {
    const LIB: &str = "export const a = 1;\n";
    const BARREL: &str = "import { a as b } from './lib';\nexport { b };\nexport const used = b;\nexport { b as ns };\n";
    let mut project = Project::new();
    project.open("entry/src/main/ets/lib.ets", LIB);
    let barrel_uri = project.open("entry/src/main/ets/barrel.ets", BARREL);
    project.preload();
    let snapshot = project.snapshot();
    // The caret sits on the `export { b }` token, so the answer is this file's
    // own occurrences of the same symbol.
    let found: Vec<(u32, u32, Option<lsp_types::DocumentHighlightKind>)> =
        document_highlight(&snapshot, &barrel_uri, position_of(BARREL, "b", 1))
            .into_iter()
            .map(|highlight| {
                (
                    highlight.range.start.line,
                    highlight.range.start.character,
                    highlight.kind,
                )
            })
            .collect();
    assert_eq!(
        found,
        vec![
            // the import's imported-name token — a specifier this layer writes
            (0, 9, Some(lsp_types::DocumentHighlightKind::WRITE)),
            // the import's alias token — the local binding's own declaration
            (0, 14, Some(lsp_types::DocumentHighlightKind::WRITE)),
            // the `export { b }` token — THE publication, the role this
            // boundary moved it to
            (1, 9, Some(lsp_types::DocumentHighlightKind::WRITE)),
            // the barrel's own read of the local name — still a read
            (2, 20, Some(lsp_types::DocumentHighlightKind::READ)),
            // the container alias' local name — still a **local use**, the
            // other half of the same spelling in the same clause position
            (3, 9, Some(lsp_types::DocumentHighlightKind::READ)),
            // …and the published name beside it is the publication
            (3, 14, Some(lsp_types::DocumentHighlightKind::WRITE)),
        ],
        "one span, one role: the `export {{ b }}` token reads as the publication it is, \
         while the identical spelling in `export {{ b as ns }}` — where the clause gave \
         the published name a token of its own — stays a local read"
    );
}

/// A published local alias used as an **object literal shorthand** keeps the
/// property key: renaming the binding must not change the object's public shape.
///
/// The token `{ b }` carries two identities — the property key `b` and the
/// read of the local `b` — and renaming the *binding* rewrites only the second.
/// The ordinary lexical occurrence path already decides this with
/// `EditShape::of_local(self.local_shorthand(...))`; the import-binding scan must
/// reach the same conclusion instead of fixing every use site at
/// `EditShape::Plain`, which turns `{ b }` into `{ zz }` and silently renames the
/// property. The re-analysis closure test cannot see this: `{ zz }` is legal
/// syntax bound to a legal local, only the exported shape changed.
///
/// Both spellings are pinned because the defect is **older than this issue**: the
/// unaliased `import { a }; export { a };` half is measured producing
/// `export const o = { zz };` on `origin/main` (pre-) with no change of mine
/// involved — a use site of an unaliased binding was already renamable, so
/// `EditShape::Plain` already rewrote the key there. widened the exposure to
/// the span-aliased published alias by making its use sites renamable too; the
/// fix is the one missing call, which closes both halves at the same site.
#[test]
fn a_published_local_alias_shorthand_keeps_its_property_key() {
    const LIB: &str = "export const a = 1;\n";
    // The span-aliased spelling ('s own shape) and the unaliased one: both
    // publish the name, both spell it with a local token, both reach this scan.
    for (barrel, after) in [
        (
            "import { a as b } from './lib';\nexport { b };\nexport const o = { b };\n",
            "import { zz as zz } from './lib';\nexport { zz };\nexport const o = { b: zz };\n",
        ),
        (
            "import { a } from './lib';\nexport { a };\nexport const o = { a };\n",
            "import { zz } from './lib';\nexport { zz };\nexport const o = { a: zz };\n",
        ),
    ] {
        let mut project = Project::new();
        let barrel_rel = "entry/src/main/ets/barrel.ets";
        let lib_uri = project.open("entry/src/main/ets/lib.ets", LIB);
        project.write(barrel_rel, barrel);
        project.preload();
        let edit = renamed_edit(
            &project.snapshot(),
            &lib_uri,
            position_of(LIB, "a", 0),
            "zz",
        );
        assert_eq!(
            applied_source(barrel, &edit, &path_to_uri(&project.path(barrel_rel))),
            after,
            "the shorthand key is the object's own property name and survives the rename"
        );
    }
}

// ---------------------------------------- imported shorthand keys

/// The declaration file of the imported-shorthand fixtures: one exported
/// function, renamable from its declaration, from an importer's unaliased
/// specifier, and from an aliased importer's alias.
const SHORTHAND_LIB: &str = concat!(
    "export function pick(value: number): string {\n",
    "  return String(value);\n",
    "}\n",
);

/// The unaliased importer of [`SHORTHAND_LIB`]: a **closed** file whose nested
/// shorthand sits inside a method body, the shape reports. The token
/// spells the imported local *and* the property key of the inner literal, so
/// renaming the imported symbol has to expand it to `pick: renamed`.
const SHORTHAND_PAGE: &str = concat!(
    "import { pick } from '../lib';\n",
    "const o = { m() { return { a: { pick } }; } };\n",
);

/// The aliased importer of [`SHORTHAND_LIB`]: the same shape spelled by the
/// binding's **own** local name, which is the only name the alias direction
/// edits.
const SHORTHAND_ALIAS_PAGE: &str = concat!(
    "import { pick as choose } from '../lib';\n",
    "const o = { m() { return { a: { choose } }; } };\n",
);

/// The same nested shorthand inside a brace group the CST cannot place: the
/// parser recovers the damaged `{ a: : { pick } }`, and the group proves
/// neither a literal's property value nor a block.
const SHORTHAND_DAMAGED_PAGE: &str = concat!(
    "import { pick } from '../lib';\n",
    "const o = { m() { return { a: : { pick } }; } };\n",
);

/// A complete table answers the imported symbol's shorthand with the key kept,
/// per edit.
///
/// This is the issue's own reproduction: the declaration in `lib.ets`, an
/// unaliased importer closed on disk, and a *nested* shorthand inside an
/// object literal's method body. Before the repair the importer's edit was the
/// plain replacement the unproven group produced, so the applied file spelled
/// `{ a: { renamed } }` and the property key was silently gone. The edit is
/// pinned per `TextEdit` — the shape's contract is the text each range
/// receives, and an applied-source comparison alone would be happy with a
/// second, accidental rewrite that happened to restore the text.
#[test]
fn a_preloaded_import_shorthand_rename_keeps_the_property_key_edit_for_edit() {
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, SHORTHAND_LIB);
    let page_uri = path_to_uri(&project.path(MEMBER_PAGE_REL));
    project.write(MEMBER_PAGE_REL, SHORTHAND_PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let declaration = position_of(SHORTHAND_LIB, "pick", 0);
    let prepared = prepare_rename(&snapshot, &lib_uri, declaration)
        .expect("the exported declaration advertises its rename");
    let edit = renamed_edit(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        edits_for(&edit, &page_uri),
        {
            let mut expected = text_edits(SHORTHAND_PAGE, "pick", &[0], "renamed");
            expected.extend(text_edits(SHORTHAND_PAGE, "pick", &[1], "pick: renamed"));
            expected.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
            expected
        },
        "the importer's specifier renames alone, its shorthand keeps the key: {:?}",
        rendered(&edit)
    );
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(SHORTHAND_LIB, "pick", &[0], "renamed"),
        "the declaration is rewritten alone in its own file"
    );
    assert_eq!(
        applied_source(SHORTHAND_PAGE, &edit, &page_uri),
        concat!(
            "import { renamed } from '../lib';\n",
            "const o = { m() { return { a: { pick: renamed } }; } };\n",
        ),
        "the object's shape is preserved: the key stays `pick`"
    );
    assert_eq!(
        prepared,
        lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: text_edits(SHORTHAND_LIB, "pick", &[0], "renamed")[0].range,
            placeholder: "pick".to_string(),
        },
        "prepareRename advertises the token rename rewrites"
    );
}

/// The two **proven** spellings in one importer: a top-level shorthand and the
/// issue's nested, method-returned one. Both expand to `pick: renamed` in the
/// same round, and the round is answered rather than refused — the proof is per
/// token, not per file.
#[test]
fn a_top_level_and_a_nested_import_shorthand_both_keep_their_key() {
    const PAGE: &str = concat!(
        "import { pick } from '../lib';\n",
        "const direct = { pick };\n",
        "const nested = { m() { return { a: { pick } }; } };\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, SHORTHAND_LIB);
    let page_uri = path_to_uri(&project.path(MEMBER_PAGE_REL));
    project.write(MEMBER_PAGE_REL, PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(
        &snapshot,
        &lib_uri,
        position_of(SHORTHAND_LIB, "pick", 0),
        "renamed",
    );
    assert_eq!(
        applied_source(PAGE, &edit, &page_uri),
        concat!(
            "import { renamed } from '../lib';\n",
            "const direct = { pick: renamed };\n",
            "const nested = { m() { return { a: { pick: renamed } }; } };\n",
        ),
        "both proven spellings keep the literal's key: {:?}",
        rendered(&edit)
    );
}

/// The same closure over an exported **value** rather than a function: the
/// declaration's binding, its specifier and the importer's nested shorthand all
/// move, and the shorthand's property key stays where it was.
#[test]
fn an_exported_values_import_shorthand_keeps_its_key() {
    const VALUE_LIB: &str = "export const pick = 1;\n";
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, VALUE_LIB);
    let page_uri = path_to_uri(&project.path(MEMBER_PAGE_REL));
    project.write(MEMBER_PAGE_REL, SHORTHAND_PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let declaration = position_of(VALUE_LIB, "pick", 0);
    assert!(
        prepare_rename(&snapshot, &lib_uri, declaration).is_some(),
        "the exported value advertises its rename"
    );
    let edit = renamed_edit(&snapshot, &lib_uri, declaration, "renamed");
    assert_eq!(
        applied_source(SHORTHAND_PAGE, &edit, &page_uri),
        concat!(
            "import { renamed } from '../lib';\n",
            "const o = { m() { return { a: { pick: renamed } }; } };\n",
        ),
        "the value's importer keeps the key exactly as the function's does: {:?}",
        rendered(&edit)
    );
}

/// The aliased importer's two directions, on one fixture.
///
/// The **alias** direction (`import { pick as choose }`, caret on `choose`)
/// renames the local name alone, so the importer's shorthand keeps its key and
/// expands its value — `{ choose: renamed }`. The **declaration** and
/// **imported-name** directions rename the whole chain: the specifier follows
/// the exported name, while the inline alias is a private local name that the
/// full chain does not touch, shorthand key and all.
#[test]
fn an_aliased_importers_shorthand_keeps_its_key_in_both_directions() {
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, SHORTHAND_LIB);
    let page_uri = path_to_uri(&project.path(MEMBER_PAGE_REL));
    project.write(MEMBER_PAGE_REL, SHORTHAND_ALIAS_PAGE);
    project.preload();
    let snapshot = project.snapshot();

    // Direction one: the alias token is the caret, so the rename is the local
    // alias' own set — this file's alias and its uses.
    let alias = position_of(SHORTHAND_ALIAS_PAGE, "choose", 0);
    assert_eq!(
        prepare_rename(&snapshot, &page_uri, alias),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: text_edits(SHORTHAND_ALIAS_PAGE, "choose", &[0], "renamed")[0].range,
            placeholder: "choose".to_string(),
        }),
        "the alias caret advertises the local name, the token the edits rewrite"
    );
    let edit = renamed_edit(&snapshot, &page_uri, alias, "renamed");
    assert_eq!(
        applied_source(SHORTHAND_ALIAS_PAGE, &edit, &page_uri),
        concat!(
            "import { pick as renamed } from '../lib';\n",
            "const o = { m() { return { a: { choose: renamed } }; } };\n",
        ),
        "the alias direction expands the shorthand and keeps the key: {:?}",
        rendered(&edit)
    );
    assert!(
        edits_for(&edit, &lib_uri).is_empty(),
        "an alias rename never reaches the declaration"
    );

    // Direction two: the declaration, and the imported-name token of the
    // aliased specifier. Both rewrite the whole chain; neither may touch the
    // verifier's private alias or its shorthand key.
    let imported_name = position_of(SHORTHAND_ALIAS_PAGE, "pick", 0);
    for (label, uri, position, advertised) in [
        (
            "declaration",
            lib_uri.as_str(),
            position_of(SHORTHAND_LIB, "pick", 0),
            text_edits(SHORTHAND_LIB, "pick", &[0], "renamed")[0].range,
        ),
        (
            "imported name",
            page_uri.as_str(),
            imported_name,
            text_edits(SHORTHAND_ALIAS_PAGE, "pick", &[0], "renamed")[0].range,
        ),
    ] {
        let prepared = prepare_rename(&snapshot, uri, position)
            .unwrap_or_else(|| panic!("the {label} caret advertises its rename"));
        assert_eq!(
            prepared,
            lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
                range: advertised,
                placeholder: "pick".to_string(),
            },
            "the {label} caret names the exported spelling it rewrites"
        );
        let edit = renamed_edit(&snapshot, uri, position, "renamed");
        assert_eq!(
            applied_source(SHORTHAND_ALIAS_PAGE, &edit, &page_uri),
            concat!(
                "import { renamed as choose } from '../lib';\n",
                "const o = { m() { return { a: { choose } }; } };\n",
            ),
            "the {label} direction leaves the private alias alone: {:?}",
            rendered(&edit)
        );
    }
}

/// Several importers of one symbol, each keeping **its own** spelling: the
/// unaliased bindings follow the declaration while the aliased one keeps its
/// private local name — its shorthand key included — because the full chain
/// never rewrites an alias token.
#[test]
fn several_importers_keep_their_own_spelling_of_the_imported_shorthand() {
    const IMPORTER_A: &str = concat!(
        "import { pick } from '../lib';\n",
        "const a = { m() { return { z: { pick } }; } };\n",
    );
    const IMPORTER_B: &str = concat!(
        "import { pick as choose } from '../lib';\n",
        "const b = { m() { return { z: { choose } }; } };\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, SHORTHAND_LIB);
    let a_rel = "entry/src/main/ets/pages/a.ets";
    let b_rel = "entry/src/main/ets/pages/b.ets";
    project.write(a_rel, IMPORTER_A);
    project.write(b_rel, IMPORTER_B);
    project.preload();
    let snapshot = project.snapshot();
    let edit = renamed_edit(
        &snapshot,
        &lib_uri,
        position_of(SHORTHAND_LIB, "pick", 0),
        "renamed",
    );
    assert_eq!(
        applied_source(IMPORTER_A, &edit, &path_to_uri(&project.path(a_rel))),
        concat!(
            "import { renamed } from '../lib';\n",
            "const a = { m() { return { z: { pick: renamed } }; } };\n",
        ),
        "the unaliased importer follows the whole chain"
    );
    assert_eq!(
        applied_source(IMPORTER_B, &edit, &path_to_uri(&project.path(b_rel))),
        concat!(
            "import { renamed as choose } from '../lib';\n",
            "const b = { m() { return { z: { choose } }; } };\n",
        ),
        "the aliased importer's local name and its shorthand key both stay"
    );
}

/// The unplaced group is refused **in the document that spells it**, in every
/// direction, and the round is refused whole: no `WorkspaceEdit` is answered at
/// all.
///
/// The damaged `{ a: : { pick } }` is the boundary the flat run cannot decide:
/// it may be a nested literal's shorthand value (the key `pick` must then stay
/// and the token expand to `pick: renamed`) or a block's plain read (the token
/// alone). Rewriting the token alone would answer the first reading's edit with
/// the second reading's text, so the rename answers nothing. The probe is asked
/// of the round's **own occurrence set** — the importer's token, under the
/// importer's spelling — because that set is exactly the edit the answer would
/// carry; a scan of the declaration's file cannot reach it.
///
/// The control beside the refusal is a **placed** sibling importer: the same
/// complete table answers it with the key kept, so the refusal is the damaged
/// spelling's and not the presence of a cross-file importer's.
#[test]
fn an_unplaced_shorthand_in_an_occurrence_file_refuses_the_whole_round() {
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, SHORTHAND_LIB);
    let damaged_rel = "entry/src/main/ets/pages/damaged.ets";
    project.write(damaged_rel, SHORTHAND_DAMAGED_PAGE);
    project.write(MEMBER_PAGE_REL, SHORTHAND_PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let declaration = position_of(SHORTHAND_LIB, "pick", 0);
    assert_eq!(
        prepare_rename(&snapshot, &lib_uri, declaration),
        None,
        "the unprovable edit must not be advertised"
    );
    assert_eq!(
        rename(&snapshot, &lib_uri, declaration, "renamed"),
        Ok(None),
        "no partial or key-changing WorkspaceEdit is answered"
    );

    // The unaliased importer's own caret: the import binding is the anchor, and
    // the damaged token is one of its uses, so this round is refused too.
    let damaged_uri = path_to_uri(&project.path(damaged_rel));
    assert_eq!(
        prepare_rename(
            &snapshot,
            &damaged_uri,
            position_of(SHORTHAND_DAMAGED_PAGE, "pick", 1)
        ),
        None,
        "the damaged token's own caret is refused as well"
    );
    assert_eq!(
        rename(
            &snapshot,
            &damaged_uri,
            position_of(SHORTHAND_DAMAGED_PAGE, "pick", 1),
            "renamed"
        ),
        Ok(None),
        "the use-site direction answers nothing rather than the key-changing token rewrite"
    );
}

/// The declaration file is one of the round's occurrence documents too, so a
/// damaged shorthand beside the declaration refuses the round exactly as the
/// importer's does.
#[test]
fn an_unplaced_shorthand_in_the_declaring_file_refuses_the_round() {
    const DAMAGED_LIB: &str = concat!(
        "export function pick(value: number): string {\n",
        "  return String(value);\n",
        "}\n",
        "const q = { m() { return { a: : { pick } }; } };\n",
    );
    let snapshot = preloaded_document_snapshot(DAMAGED_LIB);
    let declaration = position_of(DAMAGED_LIB, "pick", 0);
    assert_eq!(
        prepare_rename(&snapshot, PAGE_URI, declaration),
        None,
        "the damaged group's own document vetoes the advertised rename"
    );
    assert_eq!(
        rename(&snapshot, PAGE_URI, declaration, "renamed"),
        Ok(None),
        "the group may be a literal's shorthand, so no edit is answered"
    );
}

/// A same-named token that is **not** an occurrence of the anchor is not a
/// reason to refuse: the probe reads the round's own edit set, so a damaged
/// shorthand spelled by another symbol's token cannot veto the rename.
///
/// The shadowing parameter's `pick` sits in the declaration file — the very
/// document a name-wide scan reads — but it binds the parameter, so the
/// function's occurrence set is its declaration token alone and the rename
/// answers it. The applied source pins that the damaged token is untouched: a
/// refusal here would have been a false veto, and an edit there would have been
/// another symbol's rewrite.
#[test]
fn an_unrelated_same_named_shorthand_does_not_veto_the_round() {
    const SHADOWED: &str = concat!(
        "export function pick(value: number): string {\n",
        "  return String(value);\n",
        "}\n",
        "function outer(pick: number) {\n",
        "  return { a: : { pick } };\n",
        "}\n",
    );
    let snapshot = preloaded_document_snapshot(SHADOWED);
    let declaration = position_of(SHADOWED, "pick", 0);
    let edit = renamed_edit(&snapshot, PAGE_URI, declaration, "renamed");
    assert_eq!(
        edits_for(&edit, PAGE_URI),
        text_edits(SHADOWED, "pick", &[0], "renamed"),
        "the shadowing parameter's token is another symbol: {:?}",
        rendered(&edit)
    );
    assert_eq!(
        applied_source(SHADOWED, &edit, PAGE_URI),
        concat!(
            "export function renamed(value: number): string {\n",
            "  return String(value);\n",
            "}\n",
            "function outer(pick: number) {\n",
            "  return { a: : { pick } };\n",
            "}\n",
        ),
        "the other symbol and its damaged shorthand are left alone"
    );
}

/// The importer's **shorthand caret** answers the literal's property, and
/// `prepareRename` agrees with `rename` about it: the advertised range is the
/// token's own and the edit is `{ renamed: pick }`, the property direction.
///
/// The token spells the property key and the imported local at once, so the
/// caret has to pick one; this layer's property symbol owns the key side
/// (`R0-OBJECT-PROPERTY-SYMBOL`), and the imported symbol's direction is the
/// declaration's — pinned above. What this test adds is the agreement: an
/// advertised caret whose rename silently answered the other direction, or
/// nothing at all, is exactly the drift `prepareRename` exists to prevent.
#[test]
fn an_importers_shorthand_caret_agrees_with_its_property_rename() {
    let mut project = Project::new();
    project.open(MEMBER_LIB_REL, SHORTHAND_LIB);
    let page_uri = path_to_uri(&project.path(MEMBER_PAGE_REL));
    project.write(MEMBER_PAGE_REL, SHORTHAND_PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let shorthand = position_of(SHORTHAND_PAGE, "pick", 1);
    assert_eq!(
        prepare_rename(&snapshot, &page_uri, shorthand),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: text_edits(SHORTHAND_PAGE, "pick", &[1], "renamed")[0].range,
            placeholder: "pick".to_string(),
        }),
        "the shorthand caret is advertised as the property it spells"
    );
    let edit = renamed_edit(&snapshot, &page_uri, shorthand, "renamed");
    assert_eq!(
        applied_source(SHORTHAND_PAGE, &edit, &page_uri),
        concat!(
            "import { pick } from '../lib';\n",
            "const o = { m() { return { a: { renamed: pick } }; } };\n",
        ),
        "the property direction renames the key and keeps the local: {:?}",
        rendered(&edit)
    );
}

/// The incomplete table keeps its existing gate over the same shape: the
/// importer is on disk but never published, so the edit set may leave it
/// behind and the request refuses with the table's own message while
/// `prepareRename` answers `null`.
#[test]
fn an_incomplete_table_still_gates_the_imported_shorthand() {
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, SHORTHAND_LIB);
    project.write(MEMBER_PAGE_REL, SHORTHAND_PAGE);
    assert!(
        !project.snapshot().project_inputs_complete(),
        "the closed importer was never published"
    );
    assert_refused_without_table(
        &project.snapshot(),
        &lib_uri,
        position_of(SHORTHAND_LIB, "pick", 0),
        "pick",
        "renamed",
    );
}

/// The fixture's temporary project is reclaimed when it drops: the hermetic
/// tree is the test's own, and no request leaves a file behind.
#[test]
fn the_shorthand_fixture_is_reclaimed_when_it_drops() {
    let project = Project::new();
    let root = project.root().to_path_buf();
    project.write(MEMBER_PAGE_REL, SHORTHAND_PAGE);
    assert!(root.is_dir(), "the fixture materialized the project tree");
    drop(project);
    assert!(
        !root.exists(),
        "dropping the fixture reclaims its temporary project"
    );
}

// ---------------------- the declarator alias value flow

/// 's shape: the page aliases the declaring module's exported factory into
/// a local before calling it (`const f = makeHolder; f().box.run()`). On a
/// **complete table** the type-body axis follows that declarator alias, so the
/// member's rename answers the reference's whole set — the declaration and the
/// page's far spelling in one `WorkspaceEdit` — and `prepareRename` advertises
/// it. Both carets (the declaration's and the page's own `run`) answer the same
/// two edits.
///
/// The fixture is the one pinned the refusal on: the alias is the only
/// thing that changed, so the upgrade is the alias hop's and nothing else's.
///
/// REFERENCE (DevEco 26.0.0.851, read-only `ts.LanguageService` probe
/// an isolated reference probe; compilerVersion 4.9.5, `typescript.js` sha256
/// `9475e93f3904bb0a6a83ec457cbb4926c28d02202bac7b1fb31dbc49af7d56a1`): the
/// declaration caret answers `lib.ets:1+2` and `page.ets:2+8`, and the page's
/// own `run` caret answers the same two — the whole set asserted below.
///
/// `R0-MEMBER-UNPROVABLE-FAR-SPELLING`, registered by 's slice A: this is a
/// known **miss**, not a defect, and closes its **declarator-alias** half.
/// The registration therefore anchors on the two tests below —
/// `a_declarator_alias_far_spelling_answers_the_whole_set_on_a_complete_table`
/// (the alias is proved, the whole set is answered from both carets) and
/// `a_declarator_alias_far_spelling_still_refuses_while_the_table_is_incomplete`
/// (the incomplete table keeps refusing through its **own** gate, with the
/// table's message). The shapes still on the miss list are the ones does
/// not read: an alias that proves nothing (a shadowing binding, an unbound
/// generic, a reassignable binding), a chain past the expression budget, and a
/// destructuring spelling over a value-flow read — each pinned in
/// `tests/analysis/member_receiver_inference.rs`.
#[test]
fn a_declarator_alias_far_spelling_answers_the_whole_set_on_a_complete_table() {
    const LIB: &str = concat!(
        "export class Box {\n",
        "  run(): void {}\n",
        "}\n",
        "export class Holder {\n",
        "  box: Box = new Box();\n",
        "}\n",
        "export function makeHolder(): Holder {\n",
        "  return new Holder();\n",
        "}\n",
    );
    const LIB_RENAMED: &str = concat!(
        "export class Box {\n",
        "  renamed(): void {}\n",
        "}\n",
        "export class Holder {\n",
        "  box: Box = new Box();\n",
        "}\n",
        "export function makeHolder(): Holder {\n",
        "  return new Holder();\n",
        "}\n",
    );
    const PAGE: &str = concat!(
        "import { makeHolder } from '../lib';\n",
        "const f = makeHolder;\n",
        "f().box.run();\n",
    );
    const PAGE_RENAMED: &str = concat!(
        "import { makeHolder } from '../lib';\n",
        "const f = makeHolder;\n",
        "f().box.renamed();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, LIB);
    let page_uri = project.open(MEMBER_PAGE_REL, PAGE);
    project.preload();
    let snapshot = project.snapshot();
    assert!(
        snapshot.project_inputs_complete(),
        "a complete table is what lets the whole set be proven"
    );
    let member = position_of(LIB, "run", 0);
    assert_eq!(
        prepare_rename(&snapshot, &lib_uri, member),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(LIB, "run", 0),
            placeholder: "run".to_string(),
        }),
        "the declaration advertises the whole-set rename"
    );
    let edit = renamed_edit(&snapshot, &lib_uri, member, "renamed");
    assert_eq!(
        edits_for(&edit, &lib_uri),
        text_edits(LIB, "run", &[0], "renamed"),
        "the declaration is rewritten: {:?}",
        rendered(&edit)
    );
    assert_eq!(
        applied_source(LIB, &edit, &lib_uri),
        LIB_RENAMED,
        "and only the member's own token changes there"
    );
    assert_eq!(
        applied_source(PAGE, &edit, &page_uri),
        PAGE_RENAMED,
        "the alias's far spelling is in the same edit — no stale importer: {:?}",
        rendered(&edit)
    );
    // The page's own caret answers the same two files: one proof, both sides.
    let page_edit = renamed_edit(&snapshot, &page_uri, position_of(PAGE, "run", 0), "renamed");
    assert_eq!(
        applied_source(LIB, &page_edit, &lib_uri),
        LIB_RENAMED,
        "the access caret reaches the declaration"
    );
    assert_eq!(
        applied_source(PAGE, &page_edit, &page_uri),
        PAGE_RENAMED,
        "and rewrites the access it sits on"
    );
}

/// The **incomplete** table keeps the same shape closed, through the table gate
/// rather than the shape gate: the page is an open document, so its spelling is
/// visible to the scan, and the edit set would cross into a file the table
/// cannot prove complete. `prepareRename` answers `None`, the message is the
/// table's own, and nothing is written to the page.
#[test]
fn a_declarator_alias_far_spelling_still_refuses_while_the_table_is_incomplete() {
    const LIB: &str = concat!(
        "export class Box {\n",
        "  run(): void {}\n",
        "}\n",
        "export class Holder {\n",
        "  box: Box = new Box();\n",
        "}\n",
        "export function makeHolder(): Holder {\n",
        "  return new Holder();\n",
        "}\n",
    );
    const PAGE: &str = concat!(
        "import { makeHolder } from '../lib';\n",
        "const f = makeHolder;\n",
        "f().box.run();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(MEMBER_LIB_REL, LIB);
    project.open(MEMBER_PAGE_REL, PAGE);
    let snapshot = project.snapshot();
    assert!(
        !snapshot.project_inputs_complete(),
        "the closed project was never preloaded"
    );
    let member = position_of(LIB, "run", 0);
    assert_eq!(
        prepare_rename(&snapshot, &lib_uri, member),
        None,
        "the table gate must not advertise the edit it refuses"
    );
    assert_eq!(
        refusal(&snapshot, &lib_uri, member, "renamed"),
        expected_refusal(&snapshot, "run"),
        "and the refusal is the table's own, not the shape's"
    );
    // The replaced every-state test also pinned `references`' own contract:
    // it reports the table's facts while the fail-closed gate lives on the
    // edit channel. Keep that half here (the complete state's edit assertions
    // are the sibling test above).
    let references: Vec<lsp_types::Range> = references(&snapshot, &lib_uri, member, true)
        .iter()
        .map(|location| location.range)
        .collect();
    assert_eq!(
        references,
        vec![range_of(LIB, "run", 0), range_of(PAGE, "run", 0)],
        "`references` reports the table's facts — the alias spelling is a proven \
         reference now — while the fail-closed gate stays on the edit channel"
    );
    assert_eq!(
        std::fs::read_to_string(project.path(MEMBER_PAGE_REL)).expect("the page is on disk"),
        PAGE,
        "a refusal writes nothing"
    );
}
