//! `R0-MEMBER-VALUE-EXPORT-REACHABILITY` — the **value-export route** of a
//! member rename, pinned shape by shape in **every** measured state, and split
//! since by which question the route answers.
//!
//! # The value-binding half: refused in every state
//!
//! A member rename whose declaring module publishes the owning body through a
//! **value binding** is refused **in every table state** — predicate `true`,
//! `prepareRename` `null`, `rename` `Err(IncompleteProject)` — in the unproven
//! table *and* on a complete one, because the occurrence enumeration follows a
//! far receiver only through the body's **name** and an importer of the binding
//! never spells it:
//!
//! ```text
//! lib.ets:  class Box { run() {} } export const box = new Box();
//! page.ets: import { box } from '../lib'; export const u = box.run();
//! ```
//!
//! Why this is a refusal and not a table question: the preloaded table *does*
//! contain the page, yet the receiver proof cannot follow an imported name to a
//! value declarator's type (`resolved_type_body_identity` reads a type body or
//! the class expression a declarator holds, and a value declarator is neither),
//! and the page binds `box`, not `Box`. The only two honest answers are "refuse"
//! and "enumerate value flow"; this layer refuses, because a partial
//! `WorkspaceEdit` that leaves a closed importer stale is worse than no edit (no
//! 看似成功的残缺 edit, no local downgrade + annotation). The cost — the
//! single-file hand-feel of these shapes — is deliberate, and its intended
//! resolution is an index-first rename, not a partial edit.
//!
//! The reference toolchain answers **two** rename locations on this fixture
//! (the member declaration and `page.ets (1,21)`) and reports `TS2339
//! Property 'run' does not exist on type 'Box'` on the page **once the partial
//! lib-only edit is applied** — the bad code on apply this refusal prevents.
//! The reference resolves the same family for `export let box: Box`, `export
//! default new Box()`, `export const box = { run() {} } as Box`, `const box =
//! new Box(); export { box }` and `export { box as widget }`, and none of those
//! is a route the enumeration here can walk.
//!
//! # The call-result half: the table's question
//!
//! `export function make(): Box`, an inferred `return`, and a declarator whose
//! function-like initializer proves the body leave the module as a **call
//! result**. The page then spells `make().run()`, whose callee resolves through
//! its import binding to the very declaration the export row sources, and the
//! occurrence scan reads that declaration's result with the same cross-file
//! reader the caret uses — so the far spelling *is* enumerable, and one the
//! reader cannot read is an undecidable candidate the scan refuses the whole
//! rename for, never a silent drop. Treating these rows as the
//! value-binding refusal was the over-rejection records: the reference
//! answers the same two locations, and a factory declared in a third module
//! (where no value route exists) already answered. Those rows are listed in
//! [`CALL_RESULT_ROUTES`]: the unproven table refuses them with the **table's**
//! message and a complete table answers their measured occurrences exactly.
//!
//! **The measured families, one contract.** `R0-MEMBER-VALUE-EXPORT-REACHABILITY`
//! is the route above; the review of its repair falsified the claim that the
//! refusal was *unconditional* by measuring more spellings that still answered
//! the declaring token alone — registered as
//! `R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP` and closed here:
//!
//! * a type position that **mentions** the body, which the first repair's
//!   "annotation is a bare chain to the body" proof could not read:
//!   `Box | null`, `Box | undefined`, a union with no initializer, `Box[]`,
//!   `Record<string, Box>`, `() => Box` — the reference answers two locations
//!   for each and reports `TS2339` on the page after the partial edit;
//! * `export function make() { return new Box(); }`, whose return type is
//!   **inferred**: there is no annotation to read, and the reference likewise
//!   answers two locations;
//! * `export = Box` (the export assignment), which the item tree models as *no*
//!   export row at all, so the first repair's row walk could not see it. It is
//!   the one route refused with its own wording, because it is the opposite
//!   publication: the module *names* the body — as the module itself — and what
//!   this layer cannot do is enumerate the files that bind it.
//!
//!  re-read this widening against the occurrence scan's own capability: the
//! spellings whose value leaves the module as a **call result the shared
//! cross-file reader reads back** are the [`CALL_RESULT_ROUTES`] rows and answer
//! the table's question; every spelling the reader refuses (an array, generic or
//! `async` result, an overload group with no readable body, a method-like header,
//! a composite value) keeps the value-binding refusal. The split is measured
//! rather than asserted: a row that started answering *fewer* tokens than its
//! measured occurrence set fails the state matrix below.
//!
//! The next gap (`R0-MEMBER-VALUE-EXPORT-EXPRESSION-INITIALIZER-GAP`) is the
//! **function-like initializer**: `export const f = function () { return new
//! Box(); }`, its arrow-block, `let`/`var`, annotated, conditional-return,
//! parenthesised, IIFE and `export default () => {{ … }}` spellings answered the
//! declaring token alone because the return clause is gated on a
//! function *declaration* item — a function/arrow **expression** is the
//! declarator item, with no `body_range` and no annotation, so its inferred
//! result is written only in its own body. The reference answers two locations
//! for every one of them and the page reports `TS2339` after the partial edit.
//! The clause that closes it reads a block body's `return`
//! expressions exactly as the declaration clause does, and a **concise** arrow
//! body as the expression it is — including through redundant parentheses.
//! A further position closed the two spellings the expression clause left open
//! and their relatives: a **method-like header**, i.e. the `)` of a member's
//! parameter list before its brace block. That is what an object-literal or class member
//! spells (`{{ f() {{ … }} }}`, `{{ get f() {{ … }} }}`, `{{ set f(v) {{ … }} }}`,
//! `{{ f(): Box {{ … }} }}`, computed and string keys, the
//! `async`/generator/`static` variants) and what a statement header spells too
//! (`if (…) {{ … }}`). The proof stays **enumerative over the positions that
//! introduce a function body** — a `function` keyword, an `arrow`, and this
//! header — and proves their `return` expressions with the same helper as an
//! exported function declaration's; it is never a search for the body's *name*,
//! which is why a method whose `return` proves something else (`N9`), a shielded
//! genuine use (`N10`) and a parameter annotation (`N11`) all stay local. A
//! position outside that list is not covered — the honest residual of an
//! enumerative proof, and the reason the real fix stays an index-first rename.
//!
//! The method-body family's last measured spellings close through the
//! mechanism behind them: the body brace is the first depth-zero `{` that
//! does **not** continue a type (`member_body_brace`), so a return annotation's
//! own brace groups (`f(): {{ a: Box }} {{ … }}`, `f(): ({{ a: Box }}) {{ … }}`)
//! no longer hide the body, and such an annotation's *mention* of the body is
//! itself a route (Q1/Q2); and a **field-initializer position** reads a member's
//! `=` inside a class-expression or object-literal span, proving the expression,
//! recursing into a function-like initializer, and following a **bare
//! identifier** to its own declaration's type region (Q3 `class {{ make =
//! factory; }}`). Both are the same enumeration, two more positions.
//!
//! The widening is **conservative by construction**: a mention is not a proof
//! that the value really carries an instance (`export let box: Other | null =
//! new Box()` refuses although the reference answers lib-only there, because its
//! page is already `TS2339`), and a body of `return` expressions is read without
//! the function's inferred type. Every clause can only refuse *more*, never
//! less, so none reintroduces a partial edit. Two shapes stay **answered**, and
//! both are pinned below rather than left implicit: a **destructuring**
//! declarator (`export const {{ run }} = new Box()`) publishes the pattern's own
//! binding, not a value of the body, and
//! its applied text keeps the export name stable; and a **type-only** export
//! (`export type Boxes = Box[]`) or a **parameter** annotation publishes no
//! value of the body at all.
//!
//! Coverage per the repository test contract:
//! * success — the **local** negative controls still answer their exact edit
//!   sets in both table states, including one measured in **UTF-16** columns;
//! * boundary — every value-export spelling (`const`/`let` declarator, default
//!   expression, factory return annotation, type assertion, plain and aliased
//!   export clause, the union/optional/array/type-argument/function-type
//!   annotation family, the inferred return, `export =`, the block-bodied
//!   function/arrow expression initializers, the method-like header position
//!   (object and class members, getters/setters, computed and string keys,
//!   return annotations including object types, `async`/generator spellings),
//!   the class/object **field-initializer** position, and the same shapes
//!   *with* an in-file receiver use) crossed with **four** measured states:
//!   unproven/complete table × closed/open importer, in **ArkTS and TypeScript**
//!   modules alike;
//! * failure — the exact refusal message, never a partial `WorkspaceEdit`, and
//!   the on-disk text left untouched;
//! * contrast — the type-side route (`export class Box`) still *covers* the
//!   closed page on a complete table, with the applied text of both files
//!   spelled out, so the value-export widening did not swallow the route that
//!   does have an enumerator.
//!
//! Every expectation is an exact value — an error message, a `None`, a URI set,
//! a rounded range, an applied text — never a count, so a change that alters
//! *which* file or *which* span is edited cannot pass by arithmetic.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{
    IncompleteProject, RenameError, prepare_rename, rename, rename_requires_complete_project,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::edits_for;
use arkts_lsp_test_support::answers::touched_uris;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::coords::position_of;

// ------------------------------------------------------------------ fixtures

/// The two module shapes the family is measured under, so the route cannot be
/// an artifact of one language mode: an ArkTS module (`.ets`, ArkTS grammar)
/// and a TypeScript module (`.ts`, plain TypeScript root config).
const LANGUAGES: [(LanguageKind, &str, &str, &str); 2] = [
    (
        LanguageKind::ArkTs,
        "entry/src/main/ets",
        "entry/src/main/ets/lib.ets",
        "entry/src/main/ets/pages/page.ets",
    ),
    (
        LanguageKind::TypeScript,
        "entry/src/main/ts",
        "entry/src/main/ts/lib.ts",
        "entry/src/main/ts/pages/page.ts",
    ),
];

/// A hermetic temporary project: one `entry` module of `language`, real files on
/// disk, an [`AnalysisHost`] over it.
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
    lib_rel: &'static str,
    page_rel: &'static str,
}

impl Project {
    fn new(language: LanguageKind) -> Project {
        let (_, source_root_rel, lib_rel, page_rel) = *LANGUAGES
            .iter()
            .find(|(candidate, ..)| *candidate == language)
            .expect("the language table covers every measured module");
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join(source_root_rel),
                language,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "member-value-export-safety".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
            lib_rel,
            page_rel,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.temp.path().join(rel)
    }

    fn text(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).expect("the fixture file is on disk")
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

    /// The production preload, with a non-vacuous precondition: the fixture
    /// must enumerate **real** targets and load every one of them, or the
    /// "complete table" state would be a lie in either direction.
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

// divergence: same signature as arkts_lsp_test_support::answers::text_edits, but the body means something the shared one must not.
/// The edits renaming `source`'s `occurrences` of `needle` to `new_name`.
fn text_edits(
    source: &str,
    needle: &str,
    occurrences: &[usize],
    new_name: &str,
) -> Vec<lsp_types::TextEdit> {
    let named: Vec<(usize, &str)> = occurrences.iter().map(|at| (*at, new_name)).collect();
    text_edits_named(source, needle, &named)
}

/// The edits for `source`'s `needle` occurrences with **per-occurrence** new
/// text: a shorthand object pattern key keeps the local it binds
/// (`renamed: run`), so one row's texts are not all the same string.
fn text_edits_named(
    source: &str,
    needle: &str,
    edits: &[(usize, &str)],
) -> Vec<lsp_types::TextEdit> {
    let mut out: Vec<lsp_types::TextEdit> = edits
        .iter()
        .map(|(occurrence, new_text)| {
            let start = offset_of(source, needle, *occurrence);
            lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: position_at(source, start),
                    end: position_at(source, start + needle.len()),
                },
                new_text: (*new_text).to_string(),
            }
        })
        .collect();
    out.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    out
}

// divergence: same signature as arkts_lsp_test_support::answers::apply_edits, but the body means something the shared one must not.
/// Apply `edits` to `source`, right to left so earlier spans stay valid.
fn apply_edits(source: &str, edits: &[lsp_types::TextEdit]) -> String {
    let mut ordered: Vec<&lsp_types::TextEdit> = edits.iter().collect();
    ordered
        .sort_by_key(|edit| std::cmp::Reverse((edit.range.start.line, edit.range.start.character)));
    let mut out = source.to_string();
    for edit in ordered {
        let offsets: Vec<usize> = [edit.range.start, edit.range.end]
            .iter()
            .map(|position| utf16_offset(source, *position))
            .collect();
        out.replace_range(offsets[0]..offsets[1], &edit.new_text);
    }
    out
}

/// The byte offset of a UTF-16 LSP position in `source`.
fn utf16_offset(source: &str, position: lsp_types::Position) -> usize {
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (at, character) in source.char_indices() {
        if line == position.line {
            break;
        }
        if character == '\n' {
            line += 1;
            line_start = at + 1;
        }
    }
    let mut units = 0u32;
    for (at, character) in source[line_start..].char_indices() {
        if units >= position.character {
            return line_start + at;
        }
        units += character.len_utf16() as u32;
    }
    source.len()
}

/// The rename answer, unwrapped: the edit for an answered rename.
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

// ------------------------------------------------------- the refusal message

/// The implementation's own message for the **`export =`** refusal: the module
/// publishes the body itself, so the wording cannot claim the importer never
/// names it — what is unenumerable is the binding, not the name.
fn export_assignment_refusal(member: &str, exported: &str) -> String {
    format!(
        "cannot rename '{member}': the declaring module publishes the type body that declares this member as its export assignment ('export = {exported}'), a binding this layer cannot enumerate across files, so no table state proves the edit complete; member rename is limited to members whose importers the occurrence scan can follow"
    )
}

/// The implementation's own message for the value-export refusal, spelled out
/// here in full: this file pins the **contract's** text, not a call into the
/// implementation that would agree with itself.
fn value_export_refusal(member: &str, exported: &str) -> String {
    format!(
        "cannot rename '{member}': the declaring module exports '{exported}', which gives an importer a way to reach the type body that declares this member without naming it, so a file outside the snapshot cannot be proven to be included in the edit; member rename is limited to members no exported value of the owning type can reach"
    )
}

/// The refusal every value-export shape must answer in `state`: the exposed
/// predicate, `prepareRename` and the request path agree, and the message is the
/// value-export one (never the table's, and never an edit).
fn assert_value_export_refused(
    state: &str,
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    row: &ValueExport,
    note: &str,
) {
    assert!(
        rename_requires_complete_project(snapshot, uri, position),
        "[{state}] {note}: the predicate must treat the value route as reachable from another file"
    );
    assert_eq!(
        prepare_rename(snapshot, uri, position),
        None,
        "[{state}] {note}: prepareRename answers null rather than inviting a refused rename"
    );
    assert_eq!(
        rename(snapshot, uri, position, "renamed"),
        Err(RenameError::IncompleteProject(IncompleteProject(
            row.refusal()
        ))),
        "[{state}] {note}: the shape is refused with the route's own message"
    );
}

/// A **call-result** route's complete-table answer: the route still needs
/// the whole table — the exposed predicate says so — and the answer is exactly
/// the row's measured `(lib, page)` occurrences, which are the reference's own
/// locations.
///
/// The page's applied text is asserted as well, and it is the point of the row:
/// every `run` the reference rewrites on the page is rewritten here, so the
/// closed importer the value-export refusal used to protect cannot be left stale
/// (`TS2339`) by this answer.
fn assert_value_export_answered(
    state: &str,
    project: &Project,
    row: &ValueExport,
    lib: &[usize],
    page: &[usize],
    note: &str,
) {
    let snapshot = project.snapshot();
    let lib_uri = path_to_uri(&project.path(project.lib_rel));
    let page_uri = path_to_uri(&project.path(project.page_rel));
    let member = position_of(row.lib, "run", row.anchor);
    assert!(
        rename_requires_complete_project(&snapshot, &lib_uri, member),
        "[{state}] {note}: a call-result route is reachable from another file, so the answer needs \
         the whole table"
    );
    assert!(
        prepare_rename(&snapshot, &lib_uri, member).is_some(),
        "[{state}] {note}: a complete table answers the call-result route, so prepareRename must \
         advertise it"
    );
    let edit = renamed_edit(&snapshot, &lib_uri, member, "renamed");
    let mut expected_uris = vec![lib_uri.clone()];
    if !page.is_empty() {
        expected_uris.push(page_uri.clone());
    }
    expected_uris.sort();
    assert_eq!(
        touched_uris(&edit),
        expected_uris,
        "[{state}] {note}: the answer covers exactly the declaring file and its importer"
    );
    assert_eq!(
        canonical(&edits_for(&edit, &lib_uri)),
        canonical(&text_edits(row.lib, MEMBER, lib, "renamed")),
        "[{state}] {note}: the declaring file's edits are the member's own occurrences"
    );
    if !page.is_empty() {
        assert_eq!(
            canonical(&edits_for(&edit, &page_uri)),
            canonical(&text_edits(row.page, MEMBER, page, "renamed")),
            "[{state}] {note}: the page's edits are the occurrences the reference answers there"
        );
        assert_eq!(
            apply_edits(row.page, &edits_for(&edit, &page_uri)),
            row.page.replace(MEMBER, "renamed"),
            "[{state}] {note}: the page's applied text names the renamed member, so the reference \
             reports no TS2339 on it"
        );
    }
}

/// A set of edits as an order-free canonical form: `(line, character, new text)`
/// sorted, so two answers are compared as sets of rewrites rather than as
/// sequences the transport happened to order.
fn canonical(edits: &[lsp_types::TextEdit]) -> Vec<(u32, u32, String)> {
    let mut out: Vec<(u32, u32, String)> = edits
        .iter()
        .map(|edit| {
            (
                edit.range.start.line,
                edit.range.start.character,
                edit.new_text.clone(),
            )
        })
        .collect();
    out.sort();
    out
}

// ------------------------------------------------------- the value-export rows

/// One value-export shape: a declaring module (`lib`) and — unless the row
/// measures the same shape without any importer — a closed page.
struct ValueExport {
    id: &'static str,
    lib: &'static str,
    page: &'static str,
    /// The name the refusal must spell: the exported binding an importer binds,
    /// or (for `export =`) the assignment's expression.
    exported: &'static str,
    /// Which `run` occurrence of `lib` the caret sits on.
    anchor: usize,
    /// Whether the route is the module's `export =` assignment, which is
    /// refused with its own wording (it *does* name the body).
    assignment: bool,
    note: &'static str,
}

impl ValueExport {
    /// The exact refusal this row must answer, for the rows that are refused.
    fn refusal(&self) -> String {
        match self.assignment {
            true => export_assignment_refusal(MEMBER, self.exported),
            false => value_export_refusal(MEMBER, self.exported),
        }
    }
}

/// The `run` occurrences of this row's two files that a **complete** table
/// answers for a **call-result** route, `(lib, page)`: the reference's own
/// measured locations, spelled out per file — never a count, never a derived
/// set.
///
/// `None` marks a **value-binding** route, which is refused in every state: an
/// importer reaches those members through a name the receiver proof cannot
/// follow to a body, so no preload puts the far spelling into the edit.
type Answered = (&'static [usize], &'static [usize]);

/// The value-export rows whose value leaves the declaring module as a **call
/// result** the occurrence scan reads back — `export function make(): Box`, an
/// inferred `return`, a declarator whose function-like initializer proves the
/// body.
///
/// These rows are the *other* half of `R0-MEMBER-VALUE-EXPORT-REACHABILITY`: an
/// importer spells `make().run()`, the callee resolves through its import
/// binding to the very declaration the export row sources, and the scan reads
/// that declaration's result with the same cross-file reader — so the far
/// spelling is enumerable, and the route is the **file table's** question.
/// Refusing it whatever the table holds is the over-rejection records: a
/// module-declared factory disagreed with a third-module one, although the
/// reference answers both locations for either.
///
/// The measurement is the state matrix below: the unproven table refuses with
/// the **table's** message, and a complete table answers exactly the row's
/// `(lib, page)` occurrences — which is the reference's own answer for every
/// row here (each row's note records the measured two locations).
///
/// The list is keyed by [`ValueExport::id`] on purpose: a row whose id changes
/// stops being found and is measured as a value binding, so the test fails
/// loudly rather than quietly weakening the row.
const CALL_RESULT_ROUTES: &[(&str, Answered)] = &[
    ("V4 `export function make(): Box`", (&[0], &[0])),
    (
        "V9 factory with an in-file receiver use (no page)",
        (&[0, 1], &[]),
    ),
    (
        "V11 one-step chain over an exported factory (`const b = g(); b.run()`)",
        (&[0, 1], &[]),
    ),
    (
        "V12 shielded chain over an exported body and factory",
        (&[1, 2], &[]),
    ),
    (
        "B5 function-type annotation `export const f: () => Box = () => new Box()`",
        (&[0], &[0]),
    ),
    (
        "B9 inferred factory `export function make() { return new Box(); }`",
        (&[0], &[0]),
    ),
    (
        "E1 `export const f = function () { return new Box(); }`",
        (&[0], &[0]),
    ),
    (
        "E2 `export const f = () => { return new Box(); }`",
        (&[0], &[0]),
    ),
    (
        "E3 `export const f = function (): Box { return new Box(); }`",
        (&[0], &[0]),
    ),
    (
        "E4 `export let f = function () { return new Box(); }`",
        (&[0], &[0]),
    ),
    (
        "E9 `export var f = function () { return new Box(); }`",
        (&[0], &[0]),
    ),
    (
        "P10 concise arrow with a **parenthesised** body `() => (new Box())`",
        (&[0], &[0]),
    ),
    (
        "A1 concise arrow body `export const f = () => new Box()`",
        (&[0], &[0]),
    ),
    (
        "A2 function expression asserted to a function type `as () => Box`",
        (&[0], &[0]),
    ),
    (
        "M3 overload signature with an implementation returning the body",
        (&[0], &[0]),
    ),
    (
        "M4 overload signature with a differently shaped implementation",
        (&[0], &[0]),
    ),
    (
        "M13 ambient `export declare function make(): Box;`",
        (&[0], &[0]),
    ),
    ("M14 overload-only ambient members", (&[0], &[0])),
];

/// The row's table-vs-shape classification and its answered occurrences.
fn call_result_route(row: &ValueExport) -> Option<Answered> {
    CALL_RESULT_ROUTES
        .iter()
        .find(|(id, _)| *id == row.id)
        .map(|(_, answered)| *answered)
}

/// The member the caret sits on in every fixture of this file.
const MEMBER: &str = "run";

const VALUE_EXPORTS: [ValueExport; 66] = [
    ValueExport {
        id: "V1 `export const box = new Box()`",
        lib: "class Box {\n  run() {}\n}\nexport const box = new Box();\n",
        page: "import { box } from '../lib';\nexport const u = box.run();\n",
        exported: "box",
        assignment: false,
        anchor: 0,
        note: "the minimal reproduction of the route",
    },
    ValueExport {
        id: "V2 `export let box: Box` (annotation, not initializer)",
        lib: "class Box {\n  run() {}\n}\nexport let box: Box = new Box();\n",
        page: "import { box } from '../lib';\nexport const u = box.run();\n",
        exported: "box",
        assignment: false,
        anchor: 0,
        note: "the annotation is the proof, not the `new`",
    },
    ValueExport {
        id: "V3 `export default new Box()`",
        lib: "class Box {\n  run() {}\n}\nexport default new Box();\n",
        page: "import box from '../lib';\nexport const u = box.run();\n",
        exported: "default",
        assignment: false,
        anchor: 0,
        note: "the nameless statement row carries the expression itself",
    },
    ValueExport {
        id: "V4 `export function make(): Box`",
        lib: "class Box {\n  run() {}\n}\nexport function make(): Box {\n  return new Box();\n}\n",
        page: "import { make } from '../lib';\nexport const u = make().run();\n",
        exported: "make",
        assignment: false,
        anchor: 0,
        note: "a closed page reaches the member through the call result",
    },
    ValueExport {
        id: "V5 `export const box = { run() {} } as Box`",
        lib: "class Box {\n  run() {}\n}\nexport const box = { run() {} } as Box;\n",
        page: "import { box } from '../lib';\nexport const u = box.run();\n",
        exported: "box",
        assignment: false,
        anchor: 0,
        note: "the assertion is the only proof the value is a Box — and the reference \
               rewrites the object-literal key too, which this layer does not model",
    },
    ValueExport {
        id: "V6 `const box = new Box(); export { box }`",
        lib: "class Box {\n  run() {}\n}\nconst box = new Box();\nexport { box };\n",
        page: "import { box } from '../lib';\nexport const u = box.run();\n",
        exported: "box",
        assignment: false,
        anchor: 0,
        note: "the clause row sources the declarator",
    },
    ValueExport {
        id: "V7 `const box = new Box(); export { box as widget }`",
        lib: "class Box {\n  run() {}\n}\nconst box = new Box();\nexport { box as widget };\n",
        page: "import { widget } from '../lib';\nexport const u = widget.run();\n",
        exported: "widget",
        assignment: false,
        anchor: 0,
        note: "the exported name is the alias, and the message must spell it",
    },
    ValueExport {
        id: "V8 value export with an in-file receiver use (no page)",
        lib: "class Box {\n  run() {}\n}\nexport const box = new Box();\nexport const v = box.run();\n",
        page: "",
        exported: "box",
        assignment: false,
        anchor: 0,
        note: "the measured receiver row: the in-file use joins the set, and the closed \
               importer the value also admits cannot — so the shape is refused",
    },
    ValueExport {
        id: "V9 factory with an in-file receiver use (no page)",
        lib: "class Box {\n  run() {}\n}\nexport function make(): Box {\n  return new Box();\n}\nexport const v = make().run();\n",
        page: "",
        exported: "make",
        assignment: false,
        anchor: 0,
        note: "the same row for the factory route",
    },
    // ------------------------------------- annotations that mention the body
    ValueExport {
        id: "B1 union annotation `export let box: Box | null = new Box()`",
        lib: "class Box {\n  run() {}\n}\nexport let box: Box | null = new Box();\n",
        page: "import { box } from '../lib';\nexport const u = box!.run();\n",
        exported: "box",
        anchor: 0,
        assignment: false,
        note: "the declared type is a union that mentions the body: an importer's `box!.run()` \
               reaches the member (reference: 2 locations, TS2339 on the page after the partial \
               edit)",
    },
    ValueExport {
        id: "B2 optional annotation `export let box: Box | undefined = new Box()`",
        lib: "class Box {\n  run() {}\n}\nexport let box: Box | undefined = new Box();\n",
        page: "import { box } from '../lib';\nexport const u = box!.run();\n",
        exported: "box",
        anchor: 0,
        assignment: false,
        note: "the same union in the `| undefined` spelling",
    },
    ValueExport {
        id: "B3 union annotation without an initializer `export let box: Box | null;`",
        lib: "class Box {\n  run() {}\n}\nexport let box: Box | null;\n",
        page: "import { box } from '../lib';\nexport const u = box!.run();\n",
        exported: "box",
        anchor: 0,
        assignment: false,
        note: "no initializer and no bare-chain annotation: only the type position carries the \
               route",
    },
    ValueExport {
        id: "B4 annotation names another body, initializer proves the body",
        lib: "class Box {\n  run() {}\n}\nclass Other {\n  pick() {}\n}\nexport let box: Other | null = new Box();\n",
        page: "import { box } from '../lib';\nexport const u = box!.run();\n",
        exported: "box",
        anchor: 0,
        assignment: false,
        note: "ACCEPTED OVER-REJECTION: the discarded initializer is read again, so this refuses \
               although the reference answers the declaring token alone (its page is already \
               TS2339 because the declared type is `Other`) — the same over-approximation the \
               pre-existing `export let box: Other = new Box()` reading makes, and it can only \
               refuse more",
    },
    ValueExport {
        id: "B5 function-type annotation `export const f: () => Box = () => new Box()`",
        lib: "class Box {\n  run() {}\n}\nexport const f: () => Box = () => new Box();\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the body appears inside a function type; `f().run()` reaches the member (reference: \
               2 locations)",
    },
    ValueExport {
        id: "B6 type argument `export const boxes: Record<string, Box>`",
        lib: "class Box {\n  run() {}\n}\nexport const boxes: Record<string, Box> = { a: new Box() };\n",
        page: "import { boxes } from '../lib';\nexport const u = boxes.a.run();\n",
        exported: "boxes",
        anchor: 0,
        assignment: false,
        note: "the body is a type argument, so the `,` inside `<…>` must not end the type region \
               (reference: 2 locations)",
    },
    ValueExport {
        id: "B7 array annotation `export const boxes: Box[]`",
        lib: "class Box {\n  run() {}\n}\nexport const boxes: Box[] = [new Box()];\n",
        page: "import { boxes } from '../lib';\nexport const u = boxes[0].run();\n",
        exported: "boxes",
        anchor: 0,
        assignment: false,
        note: "an array of the body is a value that carries instances (reference: 2 locations)",
    },
    ValueExport {
        id: "B8 `export = Box` (export assignment)",
        lib: "class Box {\n  run() {}\n}\nexport = Box;\n",
        page: "import Box = require('../lib');\nexport const u = new Box().run();\n",
        exported: "Box",
        anchor: 0,
        assignment: true,
        note: "the item tree records no export row for `export =`, so the route is read off the \
               tokens; the reference answers 2 locations and the page reports TS2339 after the \
               partial edit (it already reports TS1202 for the import form itself)",
    },
    ValueExport {
        id: "B9 inferred factory `export function make() { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport function make() {\n  return new Box();\n}\n",
        page: "import { make } from '../lib';\nexport const u = make().run();\n",
        exported: "make",
        anchor: 0,
        assignment: false,
        note: "no return annotation exists: the returned expression is the only proof (reference: \
               2 locations)",
    },
    // ------------------------------------- function-like initializers
    ValueExport {
        id: "E1 `export const f = function () { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport const f = function () {\n  return new Box();\n};\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "a block-bodied function **expression** as the initializer: the item is the \
               declarator, so the function's inferred result is written only in its own body, and \
               the shared result reader follows it (reference: 2 locations)",
    },
    ValueExport {
        id: "E2 `export const f = () => { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport const f = () => {\n  return new Box();\n};\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the arrow spelling of the same block body",
    },
    ValueExport {
        id: "E3 `export const f = function (): Box { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport const f = function (): Box {\n  return new Box();\n};\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the function expression's own return annotation does not help: the declarator has \
               no annotation, and the body is the proof",
    },
    ValueExport {
        id: "E4 `export let f = function () { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport let f = function () {\n  return new Box();\n};\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the `let` declarator kind the value-space and kind gates both admit",
    },
    ValueExport {
        id: "E5 conditional `return new Box()` inside the initializer body",
        lib: "class Box {\n  run() {}\n}\nlet v = true;\nexport const f = function () {\n  if (v) return new Box();\n  return null;\n};\n",
        page: "import { f } from '../lib';\nexport const u = f()!.run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "any proving `return` is enough, exactly as for a function declaration",
    },
    ValueExport {
        id: "E6 parenthesised `export const f = (function () { return new Box(); })`",
        lib: "class Box {\n  run() {}\n}\nexport const f = (function () {\n  return new Box();\n});\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the wrapping parenthesis makes the initializer's last token a `)`, so the \
               function-like clause — not the last-token proof — is what answers",
    },
    ValueExport {
        id: "E7 IIFE `export const box = (function () { return new Box(); })()`",
        lib: "class Box {\n  run() {}\n}\nexport const box = (function () {\n  return new Box();\n})();\n",
        page: "import { box } from '../lib';\nexport const u = box.run();\n",
        exported: "box",
        anchor: 0,
        assignment: false,
        note: "the function expression is the call's callee, so the body is nested inside the \
               initializer expression rather than being it",
    },
    ValueExport {
        id: "E8 `export default () => { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport default () => {\n  return new Box();\n};\n",
        page: "import d from '../lib';\nexport const u = d().run();\n",
        exported: "default",
        anchor: 0,
        assignment: false,
        note: "the nameless default row reaches the same clause through its expression span; the \
               named `export default function () {{ … }}` spelling is a positive control and \
               keeps its own (Function-item) proof",
    },
    ValueExport {
        id: "E9 `export var f = function () { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport var f = function () {\n  return new Box();\n};\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the `var` declarator kind the value-space and kind gates both admit, and the result \
               reader follows (reference: 2 locations)",
    },
    ValueExport {
        id: "E10 async function expression (ACCEPTED OVER-REJECTION)",
        lib: "class Box {\n  run() {}\n}\nexport const f = async function () {\n  return new Box();\n};\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "ACCEPTED OVER-REJECTION: an `async` function hands out a promise, so the reference \
               answers the declaring token alone and its page is already TS2339 — this layer \
               refuses because the body does contain `return new Box()`; the clause can only \
               refuse more, and the reference has no obligation here",
    },
    ValueExport {
        id: "E11 generator function expression (ACCEPTED OVER-REJECTION)",
        lib: "class Box {\n  run() {}\n}\nexport const f = function* () {\n  return new Box();\n};\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "ACCEPTED OVER-REJECTION, same shape as the async row: a generator's `return` is \
               not the call's result, and the reference answers lib-only with an already-broken \
               page",
    },
    ValueExport {
        id: "E12 nested function expression `return function () { return new Box(); }`",
        lib: "class Box {\n  run() {}\n}\nexport const f = function () {\n  return function () {\n    return new Box();\n  };\n};\n",
        page: "import { f } from '../lib';\nexport const u = f()().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the inner `return new Box()` is inside the outer body's range, and the reference \
               answers 2 locations (`f()()` really does return a Box), so refusing is right",
    },
    ValueExport {
        id: "E13 function expression inside an exported object literal",
        lib: "class Box {\n  run() {}\n}\nexport const ns = { make: function () {\n  return new Box();\n} };\n",
        page: "import { ns } from '../lib';\nexport const u = ns.make().run();\n",
        exported: "ns",
        anchor: 0,
        assignment: false,
        note: "the `function` keyword is found anywhere inside the initializer span, so a method \
               value of an exported object counts (reference: 2 locations)",
    },
    // ------------------------------------------ method-like headers
    ValueExport {
        id: "P1 plain method shorthand `{{ f() {{ return new Box(); }} }}`",
        lib: "class Box {\n  run() {}\n}\nexport const obj = { f() {\n  return new Box();\n} };\n",
        page: "import { obj } from '../lib';\nexport const u = obj.f().run();\n",
        exported: "obj",
        anchor: 0,
        assignment: false,
        note: "a method-like header: the `)` of the member's parameter list before its brace \
               body, which carries the value's result (reference: 2 locations, TS2339 on the page \
               after the partial edit)",
    },
    ValueExport {
        id: "P2 getter `{{ get f() {{ return new Box(); }} }}`",
        lib: "class Box {\n  run() {}\n}\nexport const obj = { get f() {\n  return new Box();\n} };\n",
        page: "import { obj } from '../lib';\nexport const u = obj.f.run();\n",
        exported: "obj",
        anchor: 0,
        assignment: false,
        note: "the getter's body is the same brace block, and \
               the reference answers 2 locations",
    },
    ValueExport {
        id: "P3 string-keyed method `{{ 'f'() {{ … }} }}`",
        lib: "class Box {\n  run() {}\n}\nexport const obj = { 'f'() {\n  return new Box();\n} };\n",
        page: "import { obj } from '../lib';\nexport const u = obj.f().run();\n",
        exported: "obj",
        anchor: 0,
        assignment: false,
        note: "only the member's name shape changes; the body position is the same `)` + `{{`",
    },
    ValueExport {
        id: "P4 computed method `{{ [key]() {{ … }} }}`",
        lib: "class Box {\n  run() {}\n}\nconst key = 'f' as const;\nexport const obj = { [key]() {\n  return new Box();\n} };\n",
        page: "import { obj } from '../lib';\nexport const u = obj.f().run();\n",
        exported: "obj",
        anchor: 0,
        assignment: false,
        note: "the `]` of the computed key is irrelevant to the position",
    },
    ValueExport {
        id: "P5 method with a return annotation `{{ f(): Box {{ … }} }}`",
        lib: "class Box {\n  run() {}\n}\nexport const obj = { f(): Box {\n  return new Box();\n} };\n",
        page: "import { obj } from '../lib';\nexport const u = obj.f().run();\n",
        exported: "obj",
        anchor: 0,
        assignment: false,
        note: "the `)` is followed by the annotation rather than the brace, so the position is \
               recognised through `:` as well",
    },
    ValueExport {
        id: "P6 getter in a class expression `class {{ get f() {{ … }} }}`",
        lib: "class Box {\n  run() {}\n}\nexport const C = class {\n  get f() {\n    return new Box();\n  }\n};\n",
        page: "import { C } from '../lib';\nexport const u = new C().f.run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "a class-expression member has the same header shape",
    },
    ValueExport {
        id: "P7 method of an exported class expression `class {{ make() {{ … }} }}`",
        lib: "class Box {\n  run() {}\n}\nexport const C = class {\n  make() {\n    return new Box();\n  }\n};\n",
        page: "import { C } from '../lib';\nexport const u = new C().make().run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "the declared member `run` belongs to \
               `Box`, and the exported class expression hands one out through `make()` (reference: \
               2 locations)",
    },
    ValueExport {
        id: "P10 concise arrow with a **parenthesised** body `() => (new Box())`",
        lib: "class Box {\n  run() {}\n}\nexport const f = () => (new Box());\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the concise body's outer `)` is not the expression that proves the body, so the \
               proof descends through the redundant wrapping parentheses (reference: 2 locations)",
    },
    ValueExport {
        id: "P8 async method (ACCEPTED OVER-REJECTION)",
        lib: "class Box {\n  run() {}\n}\nexport const obj = { async f() {\n  return new Box();\n} };\n",
        page: "import { obj } from '../lib';\nexport const u = obj.f().run();\n",
        exported: "obj",
        anchor: 0,
        assignment: false,
        note: "ACCEPTED OVER-REJECTION, the method spelling of the async function expression: the \
               reference answers the declaring token alone and its page is already TS2339 because \
               the call hands out a promise",
    },
    ValueExport {
        id: "P9 generator method (ACCEPTED OVER-REJECTION)",
        lib: "class Box {\n  run() {}\n}\nexport const obj = { *f() {\n  return new Box();\n} };\n",
        page: "import { obj } from '../lib';\nexport const u = obj.f().run();\n",
        exported: "obj",
        anchor: 0,
        assignment: false,
        note: "ACCEPTED OVER-REJECTION, same shape as P8",
    },
    // -------------------- return annotations and the field-initializer position
    ValueExport {
        id: "Q1 object-type return annotation `f(): {{ a: Box }} {{ return {{ a: new Box() }}; }}`",
        lib: "class Box {\n  run() {}\n}\nexport const o = {\n  f(): { a: Box } {\n    return { a: new Box() };\n  }\n};\n",
        page: "import { o } from '../lib';\nexport const u = o.f().a.run();\n",
        exported: "o",
        anchor: 0,
        assignment: false,
        note: "the return annotation opens brace groups of its own, so the body brace is the first \
               depth-zero `{{` that does **not** continue a type; the annotation's mention of the \
               body is itself a route (the returned object literal cannot be proved) — reference: 2 \
               locations, TS2339 on the page after the partial edit",
    },
    ValueExport {
        id: "Q2 parenthesised object-type annotation `f(): ({{ a: Box }}) {{ … }}`",
        lib: "class Box {\n  run() {}\n}\nexport const o = {\n  f(): ({ a: Box }) {\n    return { a: new Box() };\n  }\n};\n",
        page: "import { o } from '../lib';\nexport const u = o.f().a.run();\n",
        exported: "o",
        anchor: 0,
        assignment: false,
        note: "the annotation is wrapped in parentheses; the type's brace group is preceded by `(` \
               and the body's by `)`, which is what separates them",
    },
    ValueExport {
        id: "Q3 class field holding a function value `class {{ make = factory; }}`",
        lib: "class Box {\n  run() {}\n}\nfunction factory(): Box {\n  return new Box();\n}\nexport const C = class {\n  make = factory;\n};\n",
        page: "import { C } from '../lib';\nexport const u = new C().make().run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "the field-initializer position: the bare identifier `factory` is followed to its own \
               declaration's type region, which mentions the body (reference: 2 locations, TS2339 \
               on the page after the partial edit)",
    },
    // --------------------- the over-rejection boundary (in-file use or a chain)
    ValueExport {
        id: "V10 value export with an in-file receiver use and a closed importer",
        lib: "class Box {\n  run() {}\n}\nexport const box = new Box();\nexport const v = box.run();\n",
        page: "import { box } from '../lib';\nexport const u = box.run();\n",
        exported: "box",
        anchor: 0,
        assignment: false,
        note: "the in-file use joins the set, and the closed importer the value also admits cannot — \
               so an in-file occurrence does not make the shape local",
    },
    ValueExport {
        id: "V11 one-step chain over an exported factory (`const b = g(); b.run()`)",
        lib: "class Box {\n  run() {}\n}\nexport function g(): Box {\n  return new Box();\n}\nconst b = g();\nexport const u = b.run();\n",
        page: "",
        exported: "g",
        anchor: 0,
        assignment: false,
        note: "the receiver is bound one step away from the exported call: the declarator's own \
               initializer carries the call, so the in-file use answers with the declaration and \
               the far spelling is the table's question",
    },
    ValueExport {
        id: "V12 shielded chain over an exported body and factory",
        lib: "const run = 1;\nexport class Box {\n  run() {}\n}\nexport function g(): Box {\n  return new Box();\n}\nconst b = g();\nexport const u = b.run() + run;\n",
        page: "",
        exported: "g",
        anchor: 1,
        assignment: false,
        note: "the exported factory's result is bound one step away and the lexical `run` shields the \
               member token: the declaration and the genuine use answer, and both shield tokens stay \
               out of the set",
    },
    // ------------------------------------ more annotation and initializer shapes
    ValueExport {
        id: "A1 concise arrow body `export const f = () => new Box()`",
        lib: "class Box {\n  run() {}\n}\nexport const f = () => new Box();\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the initializer's last token is the `new` call the receiver walk proves (reference: 2 \
               locations)",
    },
    ValueExport {
        id: "A2 function expression asserted to a function type `as () => Box`",
        lib: "class Box {\n  run() {}\n}\nexport const f = function () {\n  return new Box();\n} as () => Box;\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the assertion's type is the initializer's value type, so the body is reachable \
               (reference: 2 locations)",
    },
    ValueExport {
        id: "A3 anonymous default function declaration",
        lib: "class Box {\n  run() {}\n}\nexport default function () {\n  return new Box();\n}\n",
        page: "import d from '../lib';\nexport const u = d().run();\n",
        exported: "default",
        anchor: 0,
        assignment: false,
        note: "the default row's anonymous function keeps a `return`-bearing Function item \
               (reference: 2 locations)",
    },
    ValueExport {
        id: "A4 inferred declaration with a conditional return",
        lib: "class Box {\n  run() {}\n}\nlet v = true;\nexport function make() {\n  if (v) return new Box();\n  return null;\n}\n",
        page: "import { make } from '../lib';\nexport const u = make()!.run();\n",
        exported: "make",
        anchor: 0,
        assignment: false,
        note: "any proving `return` is enough, exactly as for a block-bodied initializer \
               (reference: 2 locations)",
    },
    // ------------------------------ getters, overloads and decorations on a header
    ValueExport {
        id: "M1 class getter with a string key `get 'make'()`",
        lib: "class Box {\n  run() {}\n}\nexport const C = class {\n  get 'make'() {\n    return new Box();\n  }\n};\n",
        page: "import { C } from '../lib';\nexport const u = new C().make.run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "the string-keyed getter has the same header position (reference: 2 locations)",
    },
    ValueExport {
        id: "M2 class getter with a computed literal key `get ['make']()`",
        lib: "class Box {\n  run() {}\n}\nexport const C = class {\n  get ['make']() {\n    return new Box();\n  }\n};\n",
        page: "import { C } from '../lib';\nexport const u = new C().make.run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "the computed literal key changes only the name shape (reference: 2 locations)",
    },
    ValueExport {
        id: "M3 overload signature with an implementation returning the body",
        lib: "class Box {\n  run() {}\n}\nexport function make(): Box;\nexport function make() {\n  return new Box();\n}\n",
        page: "import { make } from '../lib';\nexport const u = make().run();\n",
        exported: "make",
        anchor: 0,
        assignment: false,
        note: "the implementation carries the `return` the declaration clause reads (reference: 2 \
               locations)",
    },
    ValueExport {
        id: "M4 overload signature with a differently shaped implementation",
        lib: "class Box {\n  run() {}\n}\nexport function make(): Box;\nexport function make(x?: number) {\n  return new Box();\n}\n",
        page: "import { make } from '../lib';\nexport const u = make().run();\n",
        exported: "make",
        anchor: 0,
        assignment: false,
        note: "the implementation's own parameter list does not hide its `return` (reference: 2 \
               locations)",
    },
    ValueExport {
        id: "M5 static block assigning a function field",
        lib: "class Box {\n  run() {}\n}\nfunction factory(): Box {\n  return new Box();\n}\nexport const C = class {\n  static make: () => Box;\n  static {\n    this.make = factory;\n  }\n};\n",
        page: "import { C } from '../lib';\nexport const u = C.make().run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "the field's `=>` type annotation is read as a concise body, so the shape is refused \
               (reference: 2 locations, TS2339 on the page after the partial edit)",
    },
    ValueExport {
        id: "M6 function-typed object return annotation `f(): () => {{ a: Box }}`",
        lib: "class Box {\n  run() {}\n}\nexport const o = {\n  f(): () => { a: Box } {\n    return () => ({ a: new Box() });\n  }\n};\n",
        page: "import { o } from '../lib';\nexport const u = o.f()().a.run();\n",
        exported: "o",
        anchor: 0,
        assignment: false,
        note: "the annotation mentions the body inside a function type, which the mention scan reads \
               (reference: 2 locations)",
    },
    ValueExport {
        id: "M7 class body in a parameter default whose method returns the body",
        lib: "class Box {\n  run() {}\n}\nexport const f = (C = class {\n  make() {\n    return new Box();\n  }\n}) => new C().make();\n",
        page: "import { f } from '../lib';\nexport const u = f().run();\n",
        exported: "f",
        anchor: 0,
        assignment: false,
        note: "the class body sits in a parameter default, and its method returns the body \
               (reference: 2 locations)",
    },
    ValueExport {
        id: "M8 constructor parameter property `constructor(public make: () => Box)`",
        lib: "class Box {\n  run() {}\n}\nexport const C = class {\n  constructor(public make: () => Box) {}\n};\n",
        page: "import { C } from '../lib';\nexport const u = new C(null as any).make().run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "the parameter property's annotation mentions the body (reference: 2 locations)",
    },
    ValueExport {
        id: "M9 decorated method on an exported class expression",
        lib: "class Box {\n  run() {}\n}\ndeclare function dec(target: unknown, key: string, descriptor: unknown): void;\nexport const C = class {\n  @dec\n  make() {\n    return new Box();\n  }\n};\n",
        page: "import { C } from '../lib';\nexport const u = new C().make().run();\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "the decorator precedes the header without hiding it (reference: 2 locations)",
    },
    ValueExport {
        id: "M10 non-literal computed method key `{{ [getName()]() {{ … }} }}`",
        lib: "class Box {\n  run() {}\n}\nexport function getName(): string {\n  return 'f';\n}\nexport const o = {\n  [getName()]() {\n    return new Box();\n  }\n};\n",
        page: "import { o, getName } from '../lib';\nexport const u = o[getName()]().run();\n",
        exported: "o",
        anchor: 0,
        assignment: false,
        note: "the key expression is not a literal, and the body position is unchanged \
               (reference: 2 locations)",
    },
    ValueExport {
        id: "M11 private method (ACCEPTED OVER-REJECTION)",
        lib: "class Box {\n  run() {}\n}\nexport const C = class {\n  #make() {\n    return new Box();\n  }\n};\n",
        page: "import { C } from '../lib';\nexport const u = 1;\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "ACCEPTED OVER-REJECTION: a private member is unreachable from another file, so the \
               reference answers one location; this layer refuses rather than risk a partial edit",
    },
    ValueExport {
        id: "M12 private field (ACCEPTED OVER-REJECTION)",
        lib: "class Box {\n  run() {}\n}\nfunction factory(): Box {\n  return new Box();\n}\nexport const C = class {\n  #make = factory;\n};\n",
        page: "import { C } from '../lib';\nexport const u = 1;\n",
        exported: "C",
        anchor: 0,
        assignment: false,
        note: "ACCEPTED OVER-REJECTION, same shape as M11 through a private field",
    },
    ValueExport {
        id: "M13 ambient `export declare function make(): Box;`",
        lib: "class Box {\n  run() {}\n}\nexport declare function make(): Box;\n",
        page: "import { make } from '../lib';\nexport const u = make().run();\n",
        exported: "make",
        anchor: 0,
        assignment: false,
        note: "the ambient declaration's return annotation mentions the body (reference: 2 locations)",
    },
    ValueExport {
        id: "M14 overload-only ambient members",
        lib: "class Box {\n  run() {}\n}\nexport declare function make(): Box;\nexport declare function make(x: number): Box;\n",
        page: "import { make } from '../lib';\nexport const u = make().run();\n",
        exported: "make",
        anchor: 0,
        assignment: false,
        note: "every ambient overload's return annotation mentions the body (reference: 2 locations)",
    },
    ValueExport {
        id: "M15 a `type`-modified local export of the value (`const box = new Box(); export type { box }`)",
        lib: "class Box {\n  run() {}\n}\nconst box = new Box();\nexport type { box };\n",
        page: "import { box } from '../lib';\nexport const u = box.run();\n",
        exported: "box",
        anchor: 0,
        assignment: false,
        note: "the catalog publishes no clause for the narrowed row, but the resolver still binds \
               a written `import { box }` through it \
               (tests/resolution/type_only_import.rs::a_written_binding_still_resolves_through_a_type_only_row), \
               so the value route is real and this refusal must ignore `entry.type_only` \
               (, finding 2)",
    },
];

/// Every value-export spelling is measured in **four** states: the unproven
/// table and the complete one, each with the importer **closed** and **open**.
/// The state matrix is the point — a refusal that only holds while the page is
/// invisible would be a table answer, not the shape answer this contract needs.
///
/// The matrix now separates the route's **two halves**:
///
/// * a **value binding** ([`CALL_RESULT_ROUTES`] does not name the row) is
///   refused in all four states with the route's own message — the shape
///   refusal `R0-MEMBER-VALUE-EXPORT-REACHABILITY` still owns;
/// * a **call result** is refused in the two unproven states as a **table**
///   question and answered, exactly, in the two complete ones. The complete
///   states are the ones that prove it is not a partial edit: the edit set is
///   the row's own measured `(lib, page)` occurrences, so the closed page the
///   reference covers is in the edit rather than left stale.
///
/// The open-importer states are the strictest: the page *is* in the snapshot and
/// `is_open` is true, so nothing but the enumeration's own limit stands between
/// the edit and the stale spelling.
#[test]
fn every_value_export_spelling_is_measured_in_every_table_state() {
    for (language, ..) in LANGUAGES {
        for row in &VALUE_EXPORTS {
            let mut project = Project::new(language);
            let lib_uri = project.open(project.lib_rel, row.lib);
            if !row.page.is_empty() {
                project.write(project.page_rel, row.page);
            }
            let page_uri = page_uri_of(&project, row);
            let member = position_of(row.lib, "run", row.anchor);
            let note = format!("{} [{}]: {}", row.id, language_name(language), row.note);
            let answered = call_result_route(row);

            // 1. Unproven table, importer closed (the page exists on disk only).
            let snapshot = project.snapshot();
            assert!(
                !snapshot.project_inputs_complete(),
                "[unproven/closed] {note}: the first state is the unproven table"
            );
            if let Some(page_uri) = page_uri.as_deref() {
                assert!(
                    !snapshot.is_open(page_uri),
                    "[unproven/closed] {note}: the page is not open"
                );
            }
            match answered {
                // A **value binding**: the shape refusal, in all four states.
                None => assert_value_export_refused(
                    "unproven/closed",
                    &snapshot,
                    &lib_uri,
                    member,
                    row,
                    &note,
                ),
                // A **call result**: the table's question. The unproven table
                // refuses with the table's own message; the complete states
                // answer the row's measured occurrences (below).
                Some(_) => assert_refused_as_a_table_question(
                    "unproven/closed",
                    &snapshot,
                    &lib_uri,
                    member,
                    &note,
                ),
            }
            assert_fixture_text_unchanged(&project, row, &note);

            // 2. Unproven table, importer **open**: the page is in the snapshot
            //    as a document, and the refusal is unchanged.
            if let Some(text) = Some(row.page).filter(|text| !text.is_empty()) {
                project.open(project.page_rel, text);
                let snapshot = project.snapshot();
                assert!(
                    !snapshot.project_inputs_complete(),
                    "[unproven/open] {note}: opening a document is not a preload"
                );
                match answered {
                    None => assert_value_export_refused(
                        "unproven/open",
                        &snapshot,
                        &lib_uri,
                        member,
                        row,
                        &note,
                    ),
                    Some(_) => assert_refused_as_a_table_question(
                        "unproven/open",
                        &snapshot,
                        &lib_uri,
                        member,
                        &note,
                    ),
                }
            }

            // 3. Complete table, importer closed: the page is in the file table
            //    but not open. A value binding's far spelling is still not
            //    enumerable, so the refusal stands; a call result's *is*, so the
            //    answer covers the closed page exactly as the reference does.
            let mut complete = Project::new(language);
            let complete_lib = complete.open(complete.lib_rel, row.lib);
            if !row.page.is_empty() {
                complete.write(complete.page_rel, row.page);
            }
            let complete_page = page_uri_of(&complete, row);
            complete.preload();
            let snapshot = complete.snapshot();
            assert!(
                snapshot.project_inputs_complete(),
                "[complete/closed] {note}: the second table state"
            );
            // The page is closed (in the file table's loaded inputs, not an
            // open buffer). `AnalysisSnapshot::documents` lists only the
            // snapshot's *documents*, so reachability of a closed page is what
            // `a_published_type_body_still_covers_its_closed_page` measures on
            // the same layout: there the closed page's `run` really is
            // enumerated and rewritten, so "closed" here is not "invisible".
            if let Some(page_uri) = complete_page.as_ref() {
                assert!(
                    !snapshot.is_open(page_uri),
                    "[complete/closed] {note}: the page is closed, and the complete table still \
                     cannot enumerate its receiver"
                );
            }
            match answered {
                None => assert_value_export_refused(
                    "complete/closed",
                    &snapshot,
                    &complete_lib,
                    position_of(row.lib, "run", row.anchor),
                    row,
                    &note,
                ),
                Some((lib, page)) => assert_value_export_answered(
                    "complete/closed",
                    &complete,
                    row,
                    lib,
                    page,
                    &note,
                ),
            }

            // 4. Complete table, importer open: the strictest state — the
            //    snapshot holds the page as an *open* document that spells
            //    `box.run()`. A value binding is still refused; a call result is
            //    answered exactly as in state 3, so the open buffer cannot move
            //    the answer.
            if !row.page.is_empty() {
                complete.open(complete.page_rel, row.page);
                let snapshot = complete.snapshot();
                assert!(
                    snapshot.project_inputs_complete(),
                    "[complete/open] {note}: the preload survives a didOpen"
                );
                match answered {
                    None => assert_value_export_refused(
                        "complete/open",
                        &snapshot,
                        &complete_lib,
                        position_of(row.lib, "run", row.anchor),
                        row,
                        &note,
                    ),
                    Some((lib, page)) => assert_value_export_answered(
                        "complete/open",
                        &complete,
                        row,
                        lib,
                        page,
                        &note,
                    ),
                }
            }
        }
    }
}

/// The page's URI **in this project's** temporary directory: each measured
/// state owns a fresh project (the preload is what moves the table), so a URI
/// from one project must never be compared against another's file table.
fn page_uri_of(project: &Project, row: &ValueExport) -> Option<String> {
    match row.page.is_empty() {
        true => None,
        false => Some(path_to_uri(&project.path(project.page_rel))),
    }
}

/// A refusal applies nothing, so both fixture files keep the text they were
/// written with: the "applied text" of a refused rename is *no text at all*,
/// which is what keeps the closed importer's `run` resolving.
fn assert_fixture_text_unchanged(project: &Project, row: &ValueExport, note: &str) {
    assert_eq!(
        project.text(project.lib_rel),
        row.lib,
        "[{note}]: a refusal applies nothing to the declaring file"
    );
    if !row.page.is_empty() {
        assert_eq!(
            project.text(project.page_rel),
            row.page,
            "[{note}]: and nothing to the importer"
        );
    }
}

/// The open-importer state is only meaningful if the page is really open; a
/// helper keeps the assertion text honest about which state a row measured.
fn language_name(language: LanguageKind) -> &'static str {
    match language {
        LanguageKind::ArkTs => "ArkTS module",
        LanguageKind::TypeScript => "TypeScript module",
        other => panic!("the language table measures ArkTS and TypeScript, not {other:?}"),
    }
}

// ------------------------------------------------------------- local controls

/// One shape that must **keep** answering, with the exact edits it answers.
struct Control {
    id: &'static str,
    source: &'static str,
    /// Which `run` occurrence the caret sits on (the member's declaration).
    anchor: usize,
    /// The member's own tokens, as `(occurrence of run, new text)`.
    edits: &'static [(usize, &'static str)],
    note: &'static str,
}

const CONTROLS: [Control; 18] = [
    Control {
        id: "N1 an unexported body with only in-file uses",
        source: "class Box {\n  run() {}\n  go() { return this.run(); }\n}\n",
        anchor: 0,
        edits: &[(0, "renamed"), (1, "renamed")],
        note: "no export row publishes the body and no exported value carries it",
    },
    Control {
        id: "N3 an exported value of a **different** body",
        source: "class Box {\n  run() {}\n}\nclass Other {\n  pick() {}\n}\nexport const other = new Other();\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "`other` is not a Box, so it is not a route to `run`",
    },
    Control {
        id: "N4 an exported function whose return type is not the body",
        source: "class Box {\n  run() {}\n}\nexport function f() {\n  const b: Box = new Box();\n  return b.run();\n}\n",
        anchor: 0,
        edits: &[(0, "renamed"), (1, "renamed")],
        note: "`f`'s return type is inferred, and the annotation inside proves only the \
               inner receiver",
    },
    Control {
        id: "N6 an exported **destructuring** of a fresh value (`export const { run } = new Box()`)",
        source: "class Box {\n  run() {}\n}\nexport const { run } = new Box();\n",
        anchor: 0,
        edits: &[(0, "renamed"), (1, "renamed: run")],
        note: "the nameless export row publishes the pattern's own binding, not a value of the \
               body: the item tree records a destructured declaration without a name too, and only \
               a span that really starts `export default` is an expression route",
    },
    Control {
        id: "N7 a **type-only** export that mentions the body (`export type Boxes = Box[]`)",
        source: "class Box {\n  run() {}\n}\nexport type Boxes = Box[];\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "a type alias publishes a type, not a value: it occupies no value space, so the \
               mention scan must not read it",
    },
    Control {
        id: "N8 a **parameter** annotation that mentions the body (`function f(b: Box)`)",
        source: "class Box {\n  run() {}\n}\nexport function f(b: Box) {\n  return 1;\n}\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "the return type is inferred from `return 1`, and the type region starts after the \
               parameter list, so a parameter's own annotation is never the return type",
    },
    Control {
        id: "N9 a method whose `return` proves something else (`{{ f() {{ return 1; }} }}`)",
        source: "class Box {\n  run() {}\n}\nexport const obj = { f() {\n  return 1;\n} };\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "the position is read, but no `return` proves the body — the reference answers the \
               declaring token alone, so refusing would be an over-rejection with no basis",
    },
    Control {
        id: "N10 a method whose `return` is a shielded genuine use (`return b.run()`)",
        source: "class Box {\n  run() {}\n}\nexport const obj = { f() {\n  const b: Box = new Box();\n  return b.run();\n} };\n",
        anchor: 0,
        edits: &[(0, "renamed"), (1, "renamed")],
        note: "the N4 analogue on the method position: the returned expression is the member's \
               own call result, not the body",
    },
    Control {
        id: "N11 a method whose only body mention is a **parameter** annotation",
        source: "class Box {\n  run() {}\n}\nexport const obj = { f(b: Box) {\n  return 1;\n} };\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "the N8P analogue: a parameter annotation publishes no value of the body, so the \
               position's proof must not read it",
    },
    Control {
        id: "N12 a **setter**-only class expression (no `return` at all)",
        source: "class Box {\n  run() {}\n}\nexport const C = class {\n  set f(v) {\n    this.v = v;\n  }\n};\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "a setter's body hands nothing out; the position exists, the proof does not fire",
    },
    Control {
        id: "N13 a class field holding a **call** (`class {{ make = factory(); }}`)",
        source: "class Box {\n  run() {}\n}\nfunction factory(): Box {\n  return new Box();\n}\nexport const C = class {\n  make = factory();\n};\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "the field's value is the call's result, not the callee: the reference answers one \
               location and its page already reports TS2349, so the position must not fire",
    },
    Control {
        id: "N14 a **static** class field holding a call",
        source: "class Box {\n  run() {}\n}\nfunction factory(): Box {\n  return new Box();\n}\nexport const C = class {\n  static make = factory();\n};\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "same as N13 through the static spelling",
    },
    Control {
        id: "N15 an `accessor` class field holding a call",
        source: "class Box {\n  run() {}\n}\nfunction factory(): Box {\n  return new Box();\n}\nexport const C = class {\n  accessor make = factory();\n};\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "same as N13 through the `accessor` spelling (the reference's page reports TS6234 \
               before any edit)",
    },
    Control {
        id: "N16 a string-keyed **setter** (`set 'make'(v: Box) {{}}`)",
        source: "class Box {\n  run() {}\n}\nexport const C = class {\n  set 'make'(v: Box) {}\n};\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "the position is a method-like header and its body is read, but a setter hands \
               nothing out and the parameter's annotation is never read: reference 1 location",
    },
    Control {
        id: "N5 an exported call **result** (`export const u = new Box().run()`)",
        source: "const run = 1;\nclass Box {\n  run() {}\n}\nexport const u = new Box().run();\n",
        anchor: 1,
        edits: &[(1, "renamed"), (2, "renamed")],
        note: "the exported value is what `run()` returns, not the body — the shape that separates \
               a value-typed export from an expression that merely mentions one — and the in-file \
               `new Box().run()` receiver stays proven",
    },
    Control {
        id: "N17 a type-only alias of the body (`export type Alias = Box;`)",
        source: "class Box {\n  run() {}\n}\nexport type Alias = Box;\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "a type alias occupies no value space, so it publishes no value of the body; the \
               reference answers one location (local)",
    },
    Control {
        id: "N18 a method whose return is a shielded genuine use",
        source: "class Box {\n  run() {}\n}\nconst b = new Box();\nexport const o = {\n  f() {\n    const run = 1;\n    return b.run() + run;\n  }\n};\n",
        anchor: 0,
        // The member declaration and the genuine `b.run()` — the reference's own
        // two in-file locations. The body-local `const run` and the `+ run` use
        // are the **method body's** binding, not the member's.
        edits: &[(0, "renamed"), (2, "renamed")],
        note: "the method's `return b.run() + run` proves nothing about the body, so the shape \
               stays local. The **method body is a lexical scope** since  — the binder \
               binds the literal's method as the declarator's `SymbolKind::Function` child on the \
               class-method path, body declarations included ( binder half) — so the \
               body-local `const run` is a distinct binding and neither it nor the `+ run` use is an \
               occurrence of the member. The former token-level **over-edit** divergence (four \
               in-file tokens against the reference's two) is gone: the set is the reference's, and \
               it still carries every genuine reference",
    },
    Control {
        id: "N19 a class body in a parameter default whose value is the class",
        source: "class Box {\n  run() {}\n}\nexport const f = (x = class {}) => x;\n",
        anchor: 0,
        edits: &[(0, "renamed")],
        note: "the returned value is the class, not the body, so the reference answers one location \
               (local) and this layer agrees",
    },
];

/// The negative controls: a member whose declaring module publishes neither the
/// type nor a value of it keeps renaming in-file, in **both** table states. The
/// contract must not have been bought by refusing every member — and each row's
/// exact edit set (not a count) is what proves the edit is still the same one.
#[test]
fn a_member_no_value_export_reaches_keeps_its_exact_edits() {
    for (language, ..) in LANGUAGES {
        for control in &CONTROLS {
            let mut project = Project::new(language);
            let uri = project.open(project.lib_rel, control.source);
            let member = position_of(control.source, "run", control.anchor);
            let note = format!("{} [{}]", control.id, language_name(language));
            for state in ["incomplete", "preloaded"] {
                if state == "preloaded" {
                    project.preload();
                }
                let snapshot = project.snapshot();
                assert_eq!(
                    snapshot.project_inputs_complete(),
                    state == "preloaded",
                    "[{state}] {note}: the fixture's table state"
                );
                assert!(
                    !rename_requires_complete_project(&snapshot, &uri, member),
                    "[{state}] {note}: {}",
                    control.note
                );
                assert!(
                    prepare_rename(&snapshot, &uri, member).is_some(),
                    "[{state}] {note}: an in-file member rename is still offered"
                );
                let edit = renamed_edit(&snapshot, &uri, member, "renamed");
                assert_eq!(
                    touched_uris(&edit),
                    vec![uri.clone()],
                    "[{state}] {note}: the set stays in the declaring file"
                );
                assert_eq!(
                    edits_for(&edit, &uri),
                    text_edits_named(control.source, "run", control.edits),
                    "[{state}] {note}: {}",
                    control.note
                );
            }
        }
    }
}

/// The type route **without** a page: `export class Box` publishes the body
/// itself, so the shape is the table's question rather than this contract's —
/// refused while the table is unproven (with the **table's** message, not the
/// value-export one) and answered exactly once the table is complete. This row
/// is what keeps the value-export widening from swallowing the route that does
/// have an enumerator: the two refusals are distinct answers, and the second is
/// not a refusal at all.
#[test]
fn a_published_type_body_needs_the_table_and_then_answers_exactly() {
    const SOURCE: &str = "export class Box {\n  run() {}\n  go() { return this.run(); }\n}\n";
    for (language, ..) in LANGUAGES {
        let mut project = Project::new(language);
        let uri = project.open(project.lib_rel, SOURCE);
        let member = position_of(SOURCE, "run", 0);
        let note = language_name(language);

        let before = project.snapshot();
        assert!(!before.project_inputs_complete());
        assert!(
            rename_requires_complete_project(&before, &uri, member),
            "[{note}]: a published body's member may cross files"
        );
        let refused = rename(&before, &uri, member, "renamed");
        assert!(
            matches!(refused, Err(RenameError::IncompleteProject(_))),
            "[{note}]: the unproven table refuses the type route — measured: {refused:?}"
        );
        assert_ne!(
            refused,
            Err(RenameError::IncompleteProject(IncompleteProject(
                value_export_refusal("run", "Box")
            ))),
            "[{note}]: and it is refused as a **table** question, not through the value route"
        );

        project.preload();
        let after = project.snapshot();
        assert!(after.project_inputs_complete());
        let edit = renamed_edit(&after, &uri, member, "renamed");
        assert_eq!(
            touched_uris(&edit),
            vec![uri.clone()],
            "[{note}]: the complete table keeps the set in the declaring file"
        );
        assert_eq!(
            edits_for(&edit, &uri),
            text_edits(SOURCE, "run", &[0, 1], "renamed"),
            "[{note}]: both in-file spellings, and nothing else"
        );
        assert_eq!(
            apply_edits(SOURCE, &edits_for(&edit, &uri)),
            SOURCE.replace("run", "renamed"),
            "[{note}]: the applied text"
        );
    }
}

/// The **destructuring exclusion**: `export const {{ run }} = new Box()` must
/// keep its answered behaviour, and
/// the pin says why the widening is not allowed to swallow it — with the closed
/// page present, not only in the lib-only control above.
///
/// A destructured declaration is recorded as a **nameless** export row, the same
/// shape `export default <expression>` produces, and the value route's nameless
/// clause reads only a span that really starts `export default`. That exclusion
/// is what the applied-text check measured as *not* a partial edit: the
/// shorthand key rewrites to `renamed: run`, so the pattern's local binding —
/// and with it the exported name the page imports — keeps spelling `run`. The
/// page's own `run()` call resolves to the destructured binding, so the applied
/// text is valid code; the reference additionally rewrites the page's import
/// specifier and call (4 locations), which is a *miss* in this layer's identity
/// model, not a bad edit.
///
/// The assertions therefore pin the whole applied outcome, not just the spans:
/// the declaring file's key keeps the binding, the page file is untouched, and
/// its import still resolves.
#[test]
fn the_destructured_export_keeps_its_answer_and_stays_valid_on_apply() {
    const LIB: &str = "class Box {\n  run() {}\n}\nexport const { run } = new Box();\n";
    const PAGE: &str = "import { run } from '../lib';\nexport const u = run();\n";
    for (language, ..) in LANGUAGES {
        let mut project = Project::new(language);
        let lib_uri = project.open(project.lib_rel, LIB);
        project.write(project.page_rel, PAGE);
        let member = position_of(LIB, "run", 0);
        let note = language_name(language);
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            assert!(
                !rename_requires_complete_project(&snapshot, &lib_uri, member),
                "[{state}] {note}: the nameless row publishes the pattern's binding, not a value \
                 of the body, so the value route must not fire"
            );
            assert!(
                prepare_rename(&snapshot, &lib_uri, member).is_some(),
                "[{state}] {note}: the rename stays offered"
            );
            let edit = renamed_edit(&snapshot, &lib_uri, member, "renamed");
            assert_eq!(
                touched_uris(&edit),
                vec![lib_uri.clone()],
                "[{state}] {note}: the declaring file alone"
            );
            assert_eq!(
                edits_for(&edit, &lib_uri),
                text_edits_named(LIB, "run", &[(0, "renamed"), (1, "renamed: run")]),
                "[{state}] {note}: the member token AND the shorthand key, which keeps the local \
                 binding it spells"
            );
            let applied = apply_edits(LIB, &edits_for(&edit, &lib_uri));
            assert_eq!(
                applied,
                "class Box {\n  renamed() {}\n}\nexport const { renamed: run } = new Box();\n",
                "[{state}] {note}: the applied text still exports `run`, so the page's import \
                 keeps resolving"
            );
            assert_eq!(
                project.text(project.page_rel),
                PAGE,
                "[{state}] {note}: the page is untouched, and it does not need an edit"
            );
        }
    }
}

/// The **method-body position** of the value route, pinned *as closed*: a getter
/// in an exported object literal and a method of an exported class expression
/// refuse in every table state with the value-export message, exactly like the
/// rest of the family.
///
/// The proof reads the position the body is introduced at — the `)` of a
/// member's parameter list before its brace block — and proves the block's
/// `return` expressions with the same helper as an exported function
/// declaration's, so no name search is involved: a method whose `return` proves
/// something else stays local (see the `N9`/`N10`/`N11` controls).
#[test]
fn the_getter_and_method_expression_initializers_are_refused_in_every_measured_state() {
    let rows: Vec<&ValueExport> = VALUE_EXPORTS
        .iter()
        .filter(|row| row.id.starts_with("P2 ") || row.id.starts_with("P7 "))
        .collect();
    assert_eq!(
        rows.len(),
        2,
        "the two method-family spellings are pinned by this test by name"
    );
    for (language, ..) in LANGUAGES {
        for row in &rows {
            let mut project = Project::new(language);
            let lib_uri = project.open(project.lib_rel, row.lib);
            project.write(project.page_rel, row.page);
            let member = position_of(row.lib, "run", row.anchor);
            let note = format!("{} [{}]: {}", row.id, language_name(language), row.note);
            for state in ["incomplete", "preloaded"] {
                if state == "preloaded" {
                    project.preload();
                }
                let snapshot = project.snapshot();
                assert_value_export_refused(state, &snapshot, &lib_uri, member, row, &note);
            }
        }
    }
}

/// The **UTF-16** control: the same local shape with a CJK + astral comment
/// before **both** `run` tokens on their lines, so byte columns and UTF-16
/// columns disagree for the declaration and the use alike (19 vs 13 on line 1,
/// 38 vs 32 on line 2). A byte-counting implementation answers the wrong range
/// for the use token in the old single-prefix fixture, but a range that is
/// only wrong for the *declaration* (the token with no prefix before it) stayed
/// invisible; the widened fixture catches both directions.
#[test]
fn a_local_member_rename_counts_utf16_columns_not_bytes() {
    const SOURCE: &str =
        "class Box {\n  /* 你好🙂 */ run() {}\n  /* 你好🙂 */ go() { return this.run(); }\n}\n";
    let mut project = Project::new(LanguageKind::ArkTs);
    let uri = project.open(project.lib_rel, SOURCE);
    let member = position_of(SOURCE, "run", 0);
    let second = position_of(SOURCE, "run", 1);
    assert_eq!(
        member,
        lsp_types::Position {
            line: 1,
            character: 13
        },
        "the fixture's first `run` sits at UTF-16 column 13 (byte column 19): the \
         declaration token has a wide prefix too"
    );
    assert_eq!(
        second,
        lsp_types::Position {
            line: 2,
            character: 32
        },
        "the fixture's second `run` sits at UTF-16 column 32 (byte column 38)"
    );
    for state in ["incomplete", "preloaded"] {
        if state == "preloaded" {
            project.preload();
        }
        let snapshot = project.snapshot();
        assert!(
            !rename_requires_complete_project(&snapshot, &uri, member),
            "[{state}]: the body is unexported and no value carries it"
        );
        let edit = renamed_edit(&snapshot, &uri, member, "renamed");
        assert_eq!(
            edits_for(&edit, &uri),
            text_edits(SOURCE, "run", &[0, 1], "renamed"),
            "[{state}]: both in-file spellings, in UTF-16 columns"
        );
        assert_eq!(
            apply_edits(SOURCE, &edits_for(&edit, &uri)),
            SOURCE.replace("run", "renamed"),
            "[{state}]: the applied text renames exactly the member's two tokens"
        );
    }
}

// ---------------------------------------------- the type-route contrast (page)

/// The **type-route contrast**: `export class Box` publishes the body itself, so
/// its closed page is enumerated by name and the complete table answers a real
/// two-file edit — the behaviour the value-export widening must not have
/// swallowed. The applied text of both files is asserted, so the row is about
/// the code the client ends up with, not about spans alone.
#[test]
fn a_published_type_body_still_covers_its_closed_page() {
    const LIB: &str = "export class Box {\n  run() {}\n}\n";
    const PAGE: &str = "import { Box } from '../lib';\nexport const u = new Box().run();\n";
    for (language, ..) in LANGUAGES {
        let mut project = Project::new(language);
        let lib_uri = project.open(project.lib_rel, LIB);
        let page = project.write(project.page_rel, PAGE);
        let page_uri = path_to_uri(&page);
        let member = position_of(LIB, "run", 0);

        let before = project.snapshot();
        assert!(!before.project_inputs_complete());
        assert_refused_as_a_table_question(
            "unproven",
            &before,
            &lib_uri,
            member,
            "a published body",
        );

        project.preload();
        let after = project.snapshot();
        assert!(after.project_inputs_complete());
        assert!(!after.is_open(&page_uri), "the page stays closed");
        assert!(
            rename_requires_complete_project(&after, &lib_uri, member),
            "a published body's member needs the whole table"
        );
        let edit = renamed_edit(&after, &lib_uri, member, "renamed");
        let mut expected_uris = vec![lib_uri.clone(), page_uri.clone()];
        expected_uris.sort();
        assert_eq!(
            touched_uris(&edit),
            expected_uris,
            "[{}]: the complete table covers the closed page",
            language_name(language)
        );
        assert_eq!(
            apply_edits(LIB, &edits_for(&edit, &lib_uri)),
            LIB.replace("run", "renamed"),
            "[{}]: the declaring file's applied text",
            language_name(language)
        );
        assert_eq!(
            apply_edits(PAGE, &edits_for(&edit, &page_uri)),
            PAGE.replace("run", "renamed"),
            "[{}]: the page's applied text names the renamed member, so the reference reports no \
             TS2339 on it",
            language_name(language)
        );
    }
}

/// The unproven table must refuse a route the **file table** owns as a table
/// question: the message is the table's own, and never the value-export refusal
/// — a published body (the type route) and a call result both reach an
/// importer the table can enumerate, which is what makes a preload the
/// difference between the refusal and the answer.
fn assert_refused_as_a_table_question(
    state: &str,
    snapshot: &AnalysisSnapshot,
    uri: &str,
    member: lsp_types::Position,
    note: &str,
) {
    match rename(snapshot, uri, member, "renamed") {
        Err(RenameError::IncompleteProject(IncompleteProject(message))) => {
            assert_ne!(
                message,
                value_export_refusal(MEMBER, "Box"),
                "[{state}] {note}: a table route is not the value-binding refusal"
            );
            assert!(
                message.contains("the project file table is incomplete"),
                "[{state}] {note}: the unproven table must refuse with the table's own message, \
                 got: {message}"
            );
        }
        other => panic!(
            "[{state}] {note}: the unproven table must refuse this route as a table question, \
             got {other:?}"
        ),
    }
}

// ------------------------------------------------- published type-body shapes

/// The published type-body shapes: when the declaring module exports the body
/// **itself** (a class declaration or expression, a namespace member, a default
/// class, a named export clause or a barrel re-export), the member is enumerated
/// by name. The unproven table refuses as a **table** question; the complete
/// table answers the declaring file plus the closed page's one use, byte for
/// byte. The value-export widening must not have swallowed any of them.
#[test]
fn published_type_body_shapes_keep_their_complete_table_answers() {
    struct PublishedShape {
        id: &'static str,
        lib_rel: &'static str,
        lib: &'static str,
        page: &'static str,
        /// A module the page imports through (`barrel`).
        extra: Option<(&'static str, &'static str)>,
    }
    const ARKTS_LIB: &str = "entry/src/main/ets/lib.ets";
    const ARKTS_PAGE: &str = "entry/src/main/ets/pages/page.ets";
    const SHAPES: [PublishedShape; 8] = [
        PublishedShape {
            id: "`export namespace NS { export class Box { run() {} } }`",
            lib_rel: ARKTS_LIB,
            lib: "export namespace NS {\n  export class Box {\n    run() {}\n  }\n}\n",
            page: "import { NS } from '../lib';\nexport const u = new NS.Box().run();\n",
            extra: None,
        },
        PublishedShape {
            id: "`export const C = class { run() {} }`",
            lib_rel: ARKTS_LIB,
            lib: "export const C = class {\n  run() {}\n};\n",
            page: "import { C } from '../lib';\nexport const u = new C().run();\n",
            extra: None,
        },
        PublishedShape {
            id: "declaring file outside every source root",
            lib_rel: "outside/lib.ets",
            lib: "export class Box {\n  run() {}\n}\n",
            page: "import { Box } from '../../../../../outside/lib';\nexport const u = new Box().run();\n",
            extra: None,
        },
        PublishedShape {
            id: "`export namespace NS { class Box { run() {} } }`",
            lib_rel: ARKTS_LIB,
            lib: "export namespace NS {\n  class Box {\n    run() {}\n  }\n}\n",
            page: "import { NS } from '../lib';\nexport const u = new NS.Box().run();\n",
            extra: None,
        },
        PublishedShape {
            id: "`export default class Box { run() {} }`",
            lib_rel: ARKTS_LIB,
            lib: "export default class Box {\n  run() {}\n}\n",
            page: "import Box from '../lib';\nexport const u = new Box().run();\n",
            extra: None,
        },
        PublishedShape {
            id: "`class Box { run() {} } export { Box }`",
            lib_rel: ARKTS_LIB,
            lib: "class Box {\n  run() {}\n}\nexport { Box };\n",
            page: "import { Box } from '../lib';\nexport const u = new Box().run();\n",
            extra: None,
        },
        PublishedShape {
            id: "`class Box { run() {} } export { Box as Widget }`",
            lib_rel: ARKTS_LIB,
            lib: "class Box {\n  run() {}\n}\nexport { Box as Widget };\n",
            page: "import { Widget } from '../lib';\nexport const u = new Widget().run();\n",
            extra: None,
        },
        PublishedShape {
            id: "`export * from './lib'` bound by the page",
            lib_rel: ARKTS_LIB,
            lib: "export class Box {\n  run() {}\n}\n",
            page: "import { Box } from '../barrel';\nexport const u = new Box().run();\n",
            extra: Some(("entry/src/main/ets/barrel.ets", "export * from './lib';\n")),
        },
    ];
    for shape in &SHAPES {
        let mut project = Project::new(LanguageKind::ArkTs);
        let lib_uri = project.open(shape.lib_rel, shape.lib);
        if let Some((rel, text)) = shape.extra {
            project.write(rel, text);
        }
        let page = project.write(ARKTS_PAGE, shape.page);
        let page_uri = path_to_uri(&page);
        let member = position_of(shape.lib, MEMBER, 0);

        let before = project.snapshot();
        assert!(!before.project_inputs_complete(), "{}", shape.id);
        assert_refused_as_a_table_question(
            "unproven",
            &before,
            &lib_uri,
            member,
            "a published body",
        );

        project.preload();
        let after = project.snapshot();
        assert!(after.project_inputs_complete(), "{}", shape.id);
        assert!(
            !after.is_open(&page_uri),
            "{}: the page stays closed",
            shape.id
        );
        let edit = renamed_edit(&after, &lib_uri, member, "renamed");
        let mut expected = vec![lib_uri.clone(), page_uri.clone()];
        expected.sort();
        assert_eq!(
            touched_uris(&edit),
            expected,
            "{}: the declaring file and the closed page",
            shape.id
        );
        assert_eq!(
            edits_for(&edit, &lib_uri),
            text_edits(shape.lib, MEMBER, &[0], "renamed"),
            "{}: the declaring file's member token",
            shape.id
        );
        assert_eq!(
            edits_for(&edit, &page_uri),
            text_edits(shape.page, MEMBER, &[0], "renamed"),
            "{}: the closed page's one use",
            shape.id
        );
        assert_eq!(
            apply_edits(shape.page, &edits_for(&edit, &page_uri)),
            shape.page.replace(MEMBER, "renamed"),
            "{}: the page's applied text",
            shape.id
        );
    }
}

// ------------------------------------------------------- UTF-16 anchoring

/// The refusal is anchored by its UTF-16 position even when the member token
/// follows CJK + astral text: a byte-counting caret would land off the
/// identifier and answer a different symbol, not the refusal.
#[test]
fn a_value_export_refusal_is_anchored_in_utf16_columns() {
    const LIB: &str = "class Box {\n  /* 你好🙂 */ run() {}\n}\nexport const box = new Box();\n";
    const PAGE: &str = "import { box } from '../lib';\nexport const u = box.run();\n";
    let mut project = Project::new(LanguageKind::ArkTs);
    let uri = project.open(project.lib_rel, LIB);
    project.write(project.page_rel, PAGE);
    let member = position_of(LIB, MEMBER, 0);
    assert_eq!(
        member,
        lsp_types::Position {
            line: 1,
            character: 13
        }
    );
    let snapshot = project.snapshot();
    assert!(rename_requires_complete_project(&snapshot, &uri, member));
    assert_eq!(prepare_rename(&snapshot, &uri, member), None);
    assert_eq!(
        rename(&snapshot, &uri, member, "renamed"),
        Err(RenameError::IncompleteProject(IncompleteProject(
            value_export_refusal(MEMBER, "box")
        )))
    );
}

// ------------------------------------------------------ non-member renaming

/// The route is a **member** predicate: a module-scope declaration (the exported
/// binding itself) and a body-local binding keep renaming exactly as before —
/// the widening must not have become a file-level gate.
#[test]
fn a_module_scope_binding_and_a_body_local_still_rename() {
    const VALUE_LIB: &str =
        "class Box {\n  run() {}\n}\nexport const box = new Box();\nexport const v = box;\n";
    const LOCAL: &str =
        "export class Box {\n  run() {\n    const tmp = 1;\n    return tmp;\n  }\n}\n";
    for (language, ..) in LANGUAGES {
        let mut project = Project::new(language);
        let uri = project.open(project.lib_rel, VALUE_LIB);
        let binding = position_of(VALUE_LIB, "box", 0);
        let unproven = project.snapshot();
        let refused = rename(&unproven, &uri, binding, "renamed");
        assert!(
            matches!(refused, Err(RenameError::IncompleteProject(_))),
            "[{}]: an exported module-scope binding is the export edge's question, refused on the \
             unproven table — measured: {refused:?}",
            language_name(language)
        );
        assert_ne!(
            refused,
            Err(RenameError::IncompleteProject(IncompleteProject(
                value_export_refusal("box", "box")
            ))),
            "[{}]: the value route (a member predicate) must not fire for it",
            language_name(language)
        );
        project.preload();
        let complete = project.snapshot();
        assert!(
            rename_requires_complete_project(&complete, &uri, binding),
            "[{}]: the export edge needs the table",
            language_name(language)
        );
        let edit = renamed_edit(&complete, &uri, binding, "renamed");
        assert_eq!(
            touched_uris(&edit),
            vec![uri.clone()],
            "[{}]: the module-scope binding stays in file",
            language_name(language)
        );
        assert_eq!(
            edits_for(&edit, &uri),
            text_edits(VALUE_LIB, "box", &[0, 1], "renamed"),
            "[{}]: both module-scope spellings",
            language_name(language)
        );

        // A local variable in a member body: untouched by the member route.
        let mut project = Project::new(language);
        let uri = project.open(project.lib_rel, LOCAL);
        let tmp = position_of(LOCAL, "tmp", 0);
        let snapshot = project.snapshot();
        assert!(
            !rename_requires_complete_project(&snapshot, &uri, tmp),
            "[{}]: a body-local binding is not a member",
            language_name(language)
        );
        let edit = renamed_edit(&snapshot, &uri, tmp, "renamed");
        assert_eq!(
            edits_for(&edit, &uri),
            text_edits(LOCAL, "tmp", &[0, 1], "renamed"),
            "[{}]: a body-local binding still renames",
            language_name(language)
        );
    }
}

// ------------------------------- navigation reaches through a value binding

/// Navigation is not part of the rename gate. Definition can follow an imported
/// value binding to the member declared on its initializer, while references
/// and document highlights retain their narrower spelling-based identity.
#[test]
fn navigation_reaches_members_through_imported_value_bindings() {
    const LIB: &str = "class Box {\n  run() {}\n}\nexport const box = new Box();\n";
    const PAGE: &str = "import { box } from '../lib';\nexport const u = box.run();\n";
    let mut project = Project::new(LanguageKind::ArkTs);
    let lib_uri = project.open(project.lib_rel, LIB);
    let page_uri = project.open(project.page_rel, PAGE);
    let member = position_of(LIB, MEMBER, 0);
    let snapshot = project.snapshot();

    let refs = references(&snapshot, &lib_uri, member, true);
    let uris: Vec<String> = refs
        .iter()
        .map(|location| location.uri.as_str().to_string())
        .collect();
    assert_eq!(
        refs.len(),
        1,
        "`references` answers the declaring member alone — the importer's `box.run()` is not \
         enumerable by the same scan the rename gate refuses on; measured: {refs:?}"
    );
    assert!(uris.contains(&lib_uri), "the declaration itself: {uris:?}");

    let highlights = document_highlight(&snapshot, &lib_uri, member);
    assert_eq!(
        highlights.len(),
        1,
        "the declaring file has one `run` token (the member declaration) — measured: {highlights:?}"
    );

    let from_member = definition(&snapshot, &lib_uri, member);
    assert_eq!(
        from_member.map(|location| location.uri.as_str().to_string()),
        Some(lib_uri.clone()),
        "`definition` on the member resolves to itself"
    );

    let from_page = position_of(PAGE, MEMBER, 0);
    assert_eq!(
        definition(&snapshot, &page_uri, from_page)
            .map(|location| location.uri.as_str().to_string()),
        Some(lib_uri.clone()),
        "the imported value's initializer proves the member declaration"
    );
    assert_eq!(
        definitions(&snapshot, &page_uri, from_page).len(),
        1,
        "the definition list contains the same single declaration"
    );
}

// ---------------------------------------------- the composite-value residual

/// One composite-value shape: an exported value that **contains** the body in a
/// nested position rather than being the body, so the enumeration's
/// "is this expression the body?" proofs do not reach it while a closed importer
/// still spells the member.
struct CompositeValue {
    id: &'static str,
    lib: &'static str,
    page: &'static str,
    anchor: usize,
    note: &'static str,
}

const COMPOSITE_VALUES: [CompositeValue; 3] = [
    CompositeValue {
        id: "K1 arrow returning an object literal `() => ({{ a: new Box() }})`",
        lib: "class Box {\n  run() {}\n}\nexport const f = () => ({ a: new Box() });\n",
        page: "import { f } from '../lib';\nexport const u = f().a.run();\n",
        anchor: 0,
        note: "a concise arrow whose body is an object literal holding the body",
    },
    CompositeValue {
        id: "K2 object method returning an object literal (no annotation)",
        lib: "class Box {\n  run() {}\n}\nexport const o = {\n  f() {\n    return { a: new Box() };\n  }\n};\n",
        page: "import { o } from '../lib';\nexport const u = o.f().a.run();\n",
        anchor: 0,
        note: "the same literal returned from a method-like body with no return annotation",
    },
    CompositeValue {
        id: "K9 object-literal property value `{{ make: factory }}`",
        lib: "class Box {\n  run() {}\n}\nfunction factory(): Box {\n  return new Box();\n}\nexport const o = {\n  make: factory\n};\n",
        page: "import { o } from '../lib';\nexport const u = o.make().run();\n",
        anchor: 0,
        note: "a property value written with `:`, not the field-initializer `=` the enumeration \
               reads",
    },
];

/// The composite family **as measured now**: every row is read as a **route**,
/// so `prepareRename` declines (the route is a refusal in every table state) and
/// `rename` refuses rather than rewriting the declaring token alone. The R0
/// contract this complements is
/// [`no_composite_value_shape_may_answer_a_partial_edit`], which fails the
/// moment a row answers the declaring token alone again.
#[test]
fn composite_value_shapes_are_read_as_value_export_routes() {
    for (language, ..) in LANGUAGES {
        for row in &COMPOSITE_VALUES {
            let mut project = Project::new(language);
            let lib_uri = project.open(project.lib_rel, row.lib);
            project.write(project.page_rel, row.page);
            let member = position_of(row.lib, MEMBER, row.anchor);
            let note = format!("{} [{}]: {}", row.id, language_name(language), row.note);
            for state in ["incomplete", "preloaded"] {
                if state == "preloaded" {
                    project.preload();
                }
                let snapshot = project.snapshot();
                assert!(
                    prepare_rename(&snapshot, &lib_uri, member).is_none(),
                    "[{state}] {note}: the composite value publishes the body, so the route refuses \
                     before inviting an edit"
                );
                match rename(&snapshot, &lib_uri, member, "renamed") {
                    Err(RenameError::IncompleteProject(_)) => {}
                    other => panic!(
                        "[{state}] {note}: a composite value must refuse, never partially edit: \
                         {other:?}"
                    ),
                }
                assert_eq!(
                    project.text(project.page_rel),
                    row.page,
                    "[{state}] {note}: the closed importer keeps its spelling on disk"
                );
            }
        }
    }
}

/// The contract for `R0-MEMBER-VALUE-EXPORT-COMPOSITE-VALUE-GAP`: no row of the
/// composite family may answer a partial edit — it must refuse, or cover the
/// closed importer the reference covers. The enumeration now reads the composite
/// positions (arrow returning an object literal, unannotated method returning
/// one, object-literal property value), so every row refuses rather than
/// rewriting the declaring token alone.
#[test]
fn no_composite_value_shape_may_answer_a_partial_edit() {
    for (language, ..) in LANGUAGES {
        for row in &COMPOSITE_VALUES {
            let mut project = Project::new(language);
            let lib_uri = project.open(project.lib_rel, row.lib);
            project.write(project.page_rel, row.page);
            let page_uri = path_to_uri(&project.path(project.page_rel));
            let member = position_of(row.lib, MEMBER, row.anchor);
            let note = format!("{} [{}]: {}", row.id, language_name(language), row.note);
            for state in ["incomplete", "preloaded"] {
                if state == "preloaded" {
                    project.preload();
                }
                let snapshot = project.snapshot();
                match rename(&snapshot, &lib_uri, member, "renamed") {
                    Err(RenameError::IncompleteProject(_)) => {}
                    Err(other) => panic!("[{state}] {note}: unexpected refusal: {other:?}"),
                    Ok(None) => panic!("[{state}] {note}: the anchor must resolve"),
                    Ok(Some(edit)) => assert!(
                        touched_uris(&edit).contains(&page_uri),
                        "[{state}] {note}: a partial edit — the declaring file alone while the \
                         closed importer reaches the member; the reference answers two locations"
                    ),
                }
            }
        }
    }
}

/// The composite reader is **identity-sensitive**: a nested `new Box()` that
/// resolves to a same-named **inner** body is not the member's body, so the
/// composite value is no route. The closed page reaches the inner body, so the
/// outer member's rename must never touch it — never a partial edit that
/// renames the outer member while the page's spelling belongs to the inner one.
///
/// The two table states differ, and is why: without the preload the page
/// is not in the table and the outer member stays a provably in-file
/// declaration, so its declaration is the whole edit; once the page is
/// preloaded its access is an **undecidable candidate** (the layer cannot prove
/// it names the inner member rather than the outer one), so the rename refuses
/// rather than answer the declaring file alone. The reference answers the
/// declaring file alone in both states, so the preloaded refusal is a measured
/// **miss** this rule accepts — the declaration-alone answer is exactly the
/// partial edit forbids the moment the undecidable token is a real use.
///
/// `R0-MEMBER-COMPOSITE-VALUE-SHADOWED-BODY`, registered by 's slice A:
/// this is a known **miss**, not a defect. Today's behavior is the wholesale
/// refusal above in the preloaded state; the upgrade path — proving the
/// shadowed nested body's identity well enough to answer the whole set — is
///  (declarator-alias value-flow proof).
#[test]
fn a_composite_value_whose_nested_body_is_shadowed_is_no_route() {
    const LIB: &str = "class Box {\n  run() {}\n}\nexport const f = () => {\n  class Box {\n    run() {}\n  }\n  return { a: new Box() };\n};\n";
    const PAGE: &str = "import { f } from '../lib';\nexport const u = f().a.run();\n";
    for (language, ..) in LANGUAGES {
        let mut project = Project::new(language);
        let lib_uri = project.open(project.lib_rel, LIB);
        project.write(project.page_rel, PAGE);
        let page_uri = path_to_uri(&project.path(project.page_rel));
        let member = position_of(LIB, MEMBER, 0);
        let note = format!("shadowed nested body [{}]", language_name(language));
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            // The page's access names the **inner** body, a different symbol —
            // but this layer cannot prove that: the shadowed composite read
            // refuses, and the caller cannot separate that refusal from a
            // receiver it cannot place at all. Once the page is in the table
            // (the preloaded state) its token is therefore an **undecidable
            // candidate**, and 's rule refuses the outer rename rather than
            // answer the declaring file alone. The reference answers the
            // declaring file alone, so the refusal is a measured **miss** the
            // rule accepts: the layer never proved the page's spelling is not
            // the outer member's, and the answer it used to give was the silent
            // partial edit forbids the moment it is. Before the preload the
            // page is not in the table at all, so nothing changes there.
            match (state, rename(&snapshot, &lib_uri, member, "renamed")) {
                ("preloaded", Err(RenameError::IncompleteProject(message))) => assert!(
                    message.0.contains("cannot be resolved to this member"),
                    "[{state}] {note}: the refusal names the undecidable access: {}",
                    message.0
                ),
                ("preloaded", other) => panic!(
                    "[{state}] {note}: the page's access is an undecidable candidate in the table, \
                     so the rename must refuse rather than answer the declaring file alone, which \
                     is the reference's answer and a potential partial edit: {other:?}"
                ),
                // The page is not in the table yet: the outer member is provably
                // in-file, and its declaration is the whole edit.
                (_, Ok(Some(edit))) => {
                    assert!(
                        !touched_uris(&edit).contains(&page_uri),
                        "[{state}] {note}: the page reaches the inner body, so the outer rename \
                         must not edit it"
                    );
                    assert_eq!(
                        edits_for(&edit, &lib_uri),
                        text_edits(LIB, MEMBER, &[0], "renamed"),
                        "[{state}] {note}: the outer member's declaration alone"
                    );
                }
                (_, other) => panic!("[{state}] {note}: the anchor must resolve: {other:?}"),
            }
        }
    }
}

/// A **cyclic** composite value terminates and never answers a partial edit:
/// `export const f = () => ({ a: f() })` reads its own call, which proves
/// nothing, so the reader neither loops nor fires a route. The caret's rename is
/// the declaring file's question and must not hang or leave the closed page
/// stale.
#[test]
fn a_cyclic_composite_value_terminates_and_is_no_route() {
    const LIB: &str = "class Box {\n  run() {}\n}\nexport const f = () => ({ a: f() });\n";
    const PAGE: &str = "import { f } from '../lib';\nexport const u = f().a.run();\n";
    for (language, ..) in LANGUAGES {
        let mut project = Project::new(language);
        let lib_uri = project.open(project.lib_rel, LIB);
        project.write(project.page_rel, PAGE);
        let page_uri = path_to_uri(&project.path(project.page_rel));
        let member = position_of(LIB, MEMBER, 0);
        let note = format!("cyclic composite [{}]", language_name(language));
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            match rename(&snapshot, &lib_uri, member, "renamed") {
                Err(RenameError::IncompleteProject(_)) => {}
                Err(other) => panic!("[{state}] {note}: unexpected refusal: {other:?}"),
                Ok(None) => panic!("[{state}] {note}: the anchor must resolve"),
                Ok(Some(edit)) => assert!(
                    !touched_uris(&edit).contains(&page_uri),
                    "[{state}] {note}: the page's access proves nothing, so a page edit would be a \
                     partial edit; the reader must not have fired a route"
                ),
            }
        }
    }
}

/// A composite value nested **past the expression budget** is not read: the
/// route does not fire, and the access that reaches through it cannot be proved
/// either, so the member rename fails closed — never a partial edit. This is the
/// honest residual of an enumerative proof, pinned as a **safety** property:
/// truncation costs a rename, never a stale importer.
#[test]
fn a_composite_value_past_the_expression_budget_never_answers_a_partial_edit() {
    const LIB: &str = "class Box {\n  run() {}\n}\nexport const f = () => () => () => () => ({ a: new Box() });\n";
    const PAGE: &str = "import { f } from '../lib';\nexport const u = f()()()().a.run();\n";
    for (language, ..) in LANGUAGES {
        let mut project = Project::new(language);
        let lib_uri = project.open(project.lib_rel, LIB);
        project.write(project.page_rel, PAGE);
        let page_uri = path_to_uri(&project.path(project.page_rel));
        let member = position_of(LIB, MEMBER, 0);
        let note = format!("past-budget composite [{}]", language_name(language));
        for state in ["incomplete", "preloaded"] {
            if state == "preloaded" {
                project.preload();
            }
            let snapshot = project.snapshot();
            match rename(&snapshot, &lib_uri, member, "renamed") {
                Err(RenameError::IncompleteProject(_)) => {}
                Err(other) => panic!("[{state}] {note}: unexpected refusal: {other:?}"),
                Ok(None) => panic!("[{state}] {note}: the anchor must resolve"),
                Ok(Some(edit)) => assert!(
                    touched_uris(&edit).contains(&page_uri),
                    "[{state}] {note}: the truncated reader must refuse rather than answer the \
                     declaring file alone while the page reaches the member"
                ),
            }
        }
    }
}
