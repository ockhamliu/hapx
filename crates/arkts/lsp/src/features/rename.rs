//! Rename (`textDocument/prepareRename` + `textDocument/rename`) over the
//! module graph (design §10.1, gap plan task N1).
//!
//! `prepare_rename` reports the identifier range and the placeholder for a
//! renamable symbol: the identifier under the cursor must resolve through the
//! shared navigation core ([`super::navigation`]) — a same-file declaration, an
//! import binding (resolvable or not), or a member. Reserved words, strings and
//! comments never rename. The placeholder spells the token the rename rewrites:
//! the caret word for a full-chain anchor, the binding's local alias for a
//! degraded local-alias anchor (a whole-module key or an unresolved imported
//! name), so the client's prefill never names a token the edits leave untouched.
//!
//! `rename` validates the new name and rewrites the occurrence set into a UTF-16
//! [`lsp_types::WorkspaceEdit`] keyed per document URI:
//!
//! * renaming an exported symbol (from its declaration or an unaliased use)
//!   rewrites the whole chain: the declaration, export/re-export specifiers and
//!   every use site of unaliased bindings. A re-export clause's **container
//!   alias** (`export { X as ns } from './lib'`, and the import-forwarded
//!   spelling) is one of those specifiers: imported name, exported alias, every
//!   importer of the alias and the alias read through a whole-module target move
//!   together. The fixed publication name `default` stays;
//! * renaming at the alias side of an aliased import (`import { a as b }`, and
//!   `import { a as a }` — distinct spans even when spelled alike) or one of its
//!   uses rewrites only that alias and its uses in this file; the exported name
//!   and declaration stay (tsserver convention), so the import stays bound —
//!   unless this file's export surface names the alias, which is refused in
//!   every table state;
//! * renaming at the imported-name token of an aliased import follows the
//!   full-chain semantics: remote declaration, every use site and the specifier
//!   token change together;
//! * an unresolvable import binding renames itself and its uses in-file, also
//!   when anchored at the imported-name token (the imported name resolves to
//!   nothing, so rewriting it would break the import);
//! * no edit targets an empty span: a declaration without a name token (an
//!   anonymous `export default`) and a whole-module target stand for no
//!   identifier and are skipped.
//!
//! Positions that do not resolve answer `null`, exactly like
//! definition/references. A reserved word under the caret and an invalid new
//! name are protocol errors ([`InvalidRename`], mapped to `InvalidParams` by the
//! server), as the LSP rename spec requires.
//!
//! # Completeness (fail-closed rename; RA architecture §12)
//!
//! A rename that may reach a document outside the snapshot's table is refused
//! with [`IncompleteProject`] (mapped to `RequestFailed`) while
//! [`AnalysisSnapshot::project_inputs_complete`] is false, and
//! [`prepare_rename`] answers `null` for exactly those positions. A rename that
//! is provably in-file — a body-local declaration, a label, an unexported
//! file-internal declaration, an aliased import's local alias, or a member whose
//! owning type body no export path publishes **and which no exported value of
//! that type reaches** — keeps working on an incomplete project.
//!
//! **Index-first** (`R2-RENAME-INDEX-FIRST`): before refusing, the request layer
//! asks [`index_first_path`] whether the shape is one a completed table *could*
//! answer; if so the host makes one bounded attempt to complete it. The gate is
//! a **published-input** decision (open documents and the frozen table, never the
//! provider), so it performs zero provider reads; the attempt's reads are
//! accounted by its [`LoadReport`](crate::analysis::loader::LoadReport). The
//! answer is then the unchanged pure function of the snapshot that attempt
//! published: a completed table answers the preloaded set, and a table that
//! stays incomplete answers the same refusal as without it. A
//! shape refused in **every** table state is not the table's fault, so the gate
//! declines it when the published inputs prove the refusal, and no load runs.
//!
//! # Member reachability and the export edge
//!
//! A **member** takes the export edge through the type body that owns it
//! (`R0-MEMBER-EXPORTED-BODY-NEEDS-TABLE`): a body another file can bind — its
//! own export row (`export class Box`), the declarator holding it as a class
//! expression (`export const C = class { … }`), or an exported namespace above
//! it — keeps the member's old spelling in closed importers
//! (`new Box().run()`), so the rename needs the table like the body's own
//! rename does. The edge reads the **type** body's publication paths, because
//! naming the body is what the receiver edge follows.
//!
//! A body no export path publishes leaves the member local only while no other
//! export route reaches its members. A module exporting a **value** of that type
//! (`export const box = new Box()`, `export function make(): Box`) gives a
//! closed importer a route the type-side edge does not read
//! (`import { box } from './lib'; box.run()` never names the body), and proving
//! the cross-file receiver would need value flow, which this layer does not
//! implement (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`). split the shape by
//! **which question the route answers**, the distinction the occurrence scan's
//! receiver proof draws:
//!
//! * a **value binding** is refused in **every** table state. It is a shape
//!   whose refusal is the shape's, not the table's: the scan follows a receiver
//!   only when a file binds the owning body's **name**, and `box.run()` names
//!   `box` instead — an imported name resolves to a type body or to the class
//!   expression a declarator holds, and a value declarator is neither. No
//!   preload can enumerate `box.run()`, and answering the declaring file's token
//!   alone would be the partial edit the rule forbids (the reference reports
//!   TS2339 there once applied);
//! * a **call result** (`export function make(): Box`, or a declarator whose
//!   function-like initializer proves the body) is the **table's** question:
//!   `make().run()` resolves the callee through the import binding to the
//!   declaration the export row sources, and the shared cross-file reader reads
//!   that declaration's result, so the spelling is enumerable. One the reader
//!   cannot read is an undecidable candidate and refuses the whole rename
//!   (, [`Navigation::first_unprovable_member_use`]), never a silent drop.
//!   Refusing it whatever the table held was the over-rejection records.
//!
//! Value-flow enumeration was the alternative and was not chosen; the
//! value-binding half still fails closed, and the intended resolution of that
//! cost is index-first rename, not a partial edit. The route's **spelling
//! coverage** is deliberately conservative
//! (`R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP`): a spelling the layer cannot *type*
//! is refused on the weaker ground that its type position **mentions** the body
//! (`export let box: Box | null`, `Box[]`, `Record<string, Box>`,
//! `() => Box`), a function with no readable return annotation is read through
//! its `return` expressions, a declarator's initializer is read even beside an
//! annotation this layer cannot parse, and `export = <expression>` (no item-tree
//! export row) is read off the declaring file's tokens. Every clause can only
//! refuse more, never less; each is pinned in
//! `tests/analysis/member_value_export_safety.rs`.
//!
//! A **member** whose same-named spellings cannot all be decided is refused for
//! its own sake and in every table state: the reference resolves a subclass's
//! `this`, a factory result and an unannotated value, while this layer resolves
//! a receiver to the member's type body only through the body's own name
//! (`this.m`, `new C().m`, `C.m`, `ns.C.m`), a receiver whose declaration spells
//! its type (`b: C`, `const b = new C()`) and the pattern/string-key spellings
//! of the same rule. A spelling it cannot decide may be a use of the member, so
//! answering the declaring file's tokens alone would be the silent partial edit
//! the R0 rule forbids ([`Navigation::first_unprovable_member_use`], named by
//! [`unprovable_member_message`]).
//!
//! The decision reads **every** file of the table, including one that binds
//! nothing followable: a page that aliases the declaring module's
//! exported factory (`const f = makeHolder; f().box.run()`) reaches the member
//! through a declarator value flow the receiver proof cannot read, so its
//! spelling is an undecidable candidate like a subclass's `this` — dropping it
//! would answer the declaring file alone while the page kept the old name. The
//! candidate is the occurrence axis's own `member_spelling`/`receiver_proof`
//! answer (the pair built so the caret's anchor and the edit set cannot
//! disagree), so this refusal adds no judgement of its own.
//!
//! A key of an object literal whose **written context** is the member's owning
//! type (`const value: C = { m: 0 }`, `this.value = { m: 1 }`) is the member's
//! spelling, not the literal's inferred property: it joins the
//! member's occurrence set through the same `member_spelling` axis, and a
//! context that may name the member but cannot be pinned (a union) refuses with
//! the unprovable-member message. An unannotated or neutral literal's key keeps
//! its own property symbol.
//!
//! An **object literal's property** (`R0-OBJECT-PROPERTY-SYMBOL`) follows the
//! same two rules: an unprovable same-named access refuses with the
//! unprovable-member message ([`Navigation::first_unprovable_object_property_use`]),
//! and a literal whose **value** another file can bind
//! ([`Navigation::object_property_export_route`] — `export const o = { … }`,
//! `const o = { … }; export { o }`, `export default { … }`, `export = { … }`)
//! refuses in every table state with [`object_property_export_message`], because
//! the far file never names the literal. A namespace/enum member reached through
//! an **imported qualifier** (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`) is
//! enumerated when the qualifier resolves the member and refused when it reaches
//! the declaring module without resolving it.
//!
//! A receiver the layer can **prove** names a different symbol is the third
//! outcome, neither edited nor refused (`R0-MEMBER-PROOF-CONVERGENCE`): a `this`
//! whose innermost enclosing body is not the member's, and a receiver whose
//! declaration binds another type body with no heritage clause, are excluded
//! rather than allowed to block the set.
//!
//! # Shorthands
//!
//! A shorthand token spells a property key and a local at once, so one rename
//! direction must preserve the other side. Renaming the **member** through a
//! shorthand pattern key (`const { m } = …`) keeps the local it spells —
//! `new_name: m`, the reference's `suffixText`. Renaming the **local** through
//! its own shorthand (`{ m }`, or the binding token of `const { m } = …`) keeps
//! the property key — `m: new_name` — because the key is the object's shape and
//! must not follow the local. Both are classified by the navigation core
//! ([`super::navigation::EditShape`]) and rendered by
//! [`super::navigation::Occurrence::edit_text`]; this adapter applies the range.
//!
//! A shorthand token inside a brace group the CST could not place is
//! **refused**, not guessed ([`Navigation::rename_refuses_unplaced_shorthand`]):
//! the group may be a literal's property value or a statement block, and
//! rewriting the token alone could change the object's shape
//! (`{ pick }` → `{ renamed }`). The refusal is asked of the round's **own
//! occurrence set**, so it covers every document that contributes an edit, each
//! under the name that document spells; a same-named token of another symbol is
//! not a reason to refuse. `prepareRename` answers `null` for exactly the
//! positions `rename` answers nothing for.
//!
//! One shape is refused in **every** table state: the local alias of an aliased
//! import that this file's own export surface names
//! (`import { pick as choose } from './lib'; export { choose };`). An export
//! clause turns the alias into an exported name other files bind, so the
//! local-alias edit set is short of those importers by construction, complete
//! table or not ([`Navigation::rename_refuses_exported_local_alias`]).

use std::path::PathBuf;

use super::lsp_projection::to_lsp_range;
use super::navigation::{
    Anchor, Navigation, ReExportClauseRefusal, ReExportRefusal, RenameMode, UnprovableMemberUse,
    ValueExportRoute,
};
use super::request::RequestContext;
use super::resolver::{caret_identifier, is_reserved_word, word_at};
use crate::analysis::snapshot::{AnalysisSnapshot, InputCompleteness};
use crate::index::posting::OccurrencePosting;
use crate::text::document::Document;
use crate::text::uri_to_path;

/// A structurally invalid rename request. The server maps this to an
/// `InvalidParams` error response carrying the message.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidRename(pub String);

impl InvalidRename {
    /// Validate a proposed rename target: a non-empty ArkTS identifier that is
    /// not a reserved word. Exposed so a caller can reject an impossible rename
    /// before discovery; the rename entry point still applies the same check.
    pub fn validate(new_name: &str) -> Result<(), InvalidRename> {
        let mut characters = new_name.chars();
        let valid = match characters.next() {
            None => false,
            Some(first) => {
                (first.is_alphabetic() || first == '_' || first == '$')
                    && characters.all(|character| {
                        character.is_alphanumeric() || character == '_' || character == '$'
                    })
            }
        };
        if !valid {
            return Err(InvalidRename(format!(
                "'{new_name}' is not a valid ArkTS identifier"
            )));
        }
        if is_reserved_word(new_name) {
            return Err(InvalidRename(format!(
                "'{new_name}' is a reserved word and cannot be used as a name"
            )));
        }
        Ok(())
    }
}

/// A rename the snapshot refuses to answer: either its edit set may reach a
/// document outside the project file table while the table is not provably
/// complete, or the shape itself leaves the edit set provably short of the
/// importers it would have to rewrite in **every** table state — an import
/// alias this file exports, an access whose receiver cannot be resolved to the
/// member, and a member the declaring module publishes through a value of its
/// owning type. The server maps this to a `RequestFailed` error response
/// carrying the message — deliberately **not** an [`InvalidRename`], which
/// certifies a malformed request rather than an unanswerable one.
#[derive(Debug, PartialEq, Eq)]
pub struct IncompleteProject(pub String);

/// Why `textDocument/rename` did not answer.
#[derive(Debug, PartialEq, Eq)]
pub enum RenameError {
    /// The request is unusable: the new name is not a valid ArkTS identifier,
    /// or the caret sits on a reserved word.
    Invalid(InvalidRename),
    /// The request is well formed but cannot be answered safely against this
    /// snapshot (see [`IncompleteProject`]).
    IncompleteProject(IncompleteProject),
}

impl From<InvalidRename> for RenameError {
    fn from(error: InvalidRename) -> RenameError {
        RenameError::Invalid(error)
    }
}

/// Whether a rename at `position` needs the **whole project file table** to be
/// provably complete: whether its edit set may reach a document the snapshot
/// does not hold (the fail-closed rename rule; RA architecture §12). `false` when the
/// position does not resolve or carries no edit.
///
/// This is the predicate [`rename`] gates on, exposed so the decision is
/// testable shape by shape instead of only through a request outcome. It
/// answers `true` for an exported declaration (any spelling of the export
/// edge), for an import binding whenever its rename is not the provably
/// in-file local alias, for a member the declaring module publishes through a
/// **value** of its owning type
/// (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`: `export const box = new Box()` and
/// `export function make(): Box` alike — the request layer consults the
/// **value-binding** half independently of the table too, because that half is
/// a shape refusal; the call-result half answers through this predicate like
/// every other table question, ), and for any set whose spans already cross
/// documents; the design matrix lives on
/// [`Navigation::rename_requires_complete_project`].
pub fn rename_requires_complete_project(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> bool {
    let navigation = Navigation::new(snapshot);
    let Some(anchor) = navigation.anchor(uri, position) else {
        return false;
    };
    // SDK ownership is already decisive; no project enumeration can make a
    // read-only declaration editable.
    if navigation.rename_refuses_sdk_declaration(&anchor) {
        return false;
    }
    let renamed = navigation.rename_occurrences(&anchor);
    !renamed.is_empty() && navigation.rename_requires_complete_project(&anchor, &renamed)
}

/// The declaring file whose project table a rename at `position` needs loaded,
/// or `None` when the request needs no whole-project table (roadmap
/// `R2-RENAME-INDEX-FIRST`).
///
/// This is the gate the request layer consults *before* answering, and it is a
/// **published-input** decision: it reads the open documents and the frozen
/// table and nothing else. It never falls back to the provider and never
/// reaches the loader, so the one budget a request spends is the bounded
/// attempt's ([`AnalysisHost::prepare_project_answer`] and its
/// [`LoadReport`](crate::analysis::loader::LoadReport)). The gate itself
/// performs zero provider reads, and the reads it does not make are not
/// hidden: a question whose text or listing no load published answers
/// "unpublished" instead of reading.
///
/// `Some(declaring path)` means one bounded host preparation at `path` may be
/// the difference between today's refusal and the complete answer, so the host
/// should attempt it; `None` means the answer is already decidable from this
/// snapshot, and a load would only spend reads.
///
/// The gate decides over [`RequestContext::snapshot`], a snapshot that sees the
/// published inputs and no provider. A decision the published view can make is
/// therefore one no read would have changed, and a decision that would need an
/// unpublished input is **not** made: the gate answers `Some(declaring path)`
/// and lets the bounded attempt publish the input and decide. That is why an
/// import binding the published table cannot resolve — the unaliased
/// `import { pick } from './lib'` of a single-file session — still asks for the
/// attempt, and why a refusal the published view only reaches through a
/// provider miss is downgraded to `Some`.
///
/// # Two snapshots, one of them cached
///
/// `snapshot` is the request's own; `published` is the read-free view over the
/// same revision, taken from the host's per-revision cache
/// ([`AnalysisHost::published_inputs_for`]) so the gate's deep copy of the
/// published input table is paid once per revision rather than once per
/// request. The gate itself constructs neither the view nor a graph: the caller
/// hands in a [`RequestContext`] over the published snapshot, and the graph
/// this gate needs is that context's own
/// ([`RequestContext::graph`]), so a request that also builds a graph over its
/// real snapshot still holds exactly one per view.
///
/// Four cases answer `None`:
///
/// * the table is already provably complete — there is nothing to load;
/// * the position does not resolve under the published inputs, or carries no
///   edit;
/// * the rename is provably in-file, so no file table can change the answer;
/// * the shape is refused in **every** table state — the exported local alias,
///   the member whose same-named access cannot be resolved, and the member the
///   declaring module publishes through a value of its owning type — and the
///   published inputs prove it. Those are *enumeration* gaps, not completeness
///   gaps: no load can turn them into an answer, and their refusal keeps the
///   shape's own message.
///
/// Every other case answers `Some(declaring path)`. The attempt is still
/// bounded by [`LoadBudget`](crate::analysis::loader::LoadBudget) and may fail;
/// the refusal an incomplete table always gave then stands unchanged.
///
/// Whether the index-first gate has anything to decide at all: the table does
/// not already prove itself, so a load could still change the answer.
///
/// This is [`index_first_path`]'s **first** decision, exposed as one predicate
/// because the request layer asks it too, and asks it *before* paying for the
/// gate's published-input view: a table that proves itself needs no view copy
/// per revision (see
/// [`AnalysisHost::published_inputs_for`](crate::analysis::host::AnalysisHost::published_inputs_for)),
/// and a complete project is the steady state a rename request arrives in. If
/// the two ever disagreed, a complete table would still be asked for a view and
/// the copy would be paid for nothing — so the predicate is one function, not
/// two copies of one condition.
pub fn index_first_is_warranted(snapshot: &AnalysisSnapshot) -> bool {
    !snapshot.project_inputs_complete()
}

/// [`AnalysisHost::prepare_project_answer`]:
///     crate::analysis::host::AnalysisHost::prepare_project_answer
pub fn index_first_path(
    snapshot: &AnalysisSnapshot,
    published: &RequestContext<'_>,
    uri: &str,
    position: lsp_types::Position,
) -> Option<PathBuf> {
    let published_snapshot = published.snapshot();
    if !index_first_is_warranted(published_snapshot) {
        return None;
    }
    // The anchor file's parser inputs must be the ones the real snapshot
    // gives it, or the published view would be deciding a different question.
    // Only the source-root *grammar* inputs matter: `api_level` is metadata
    // the parser does not read (see `analysis::project_roots`), and the
    // language mode and feature set are derived from the published language
    // both views share. A genuine mismatch means this view cannot copy the
    // configuration, and the gate then makes no decision at all.
    let real_config = snapshot.parse_config_for_uri(uri);
    let published_config = published_snapshot.parse_config_for_uri(uri);
    if real_config.map(|config| (config.language_mode, config.features))
        != published_config.map(|config| (config.language_mode, config.features))
    {
        return uri_to_path(uri);
    }
    let navigation = published.navigation();
    let anchor = navigation.anchor(uri, position)?;
    let declaring = uri_to_path(uri)?;
    // An import binding the published inputs cannot resolve carries the
    // degraded `LocalAlias` mode; a resolution could turn it into `FullChain`,
    // which needs the whole table. Only the alias token and the uses of an
    // aliased binding keep `LocalAlias` under every resolution, so only there
    // is the degraded answer the exact one; every other unresolved import goes
    // to the attempt.
    if unresolved_import_could_be_full_chain(published, &anchor) {
        return Some(declaring);
    }
    // The every-table-state refusals come first: the table is not their
    // obstacle, so a load is not warranted and must not happen.
    if navigation.rename_refuses_sdk_declaration(&anchor)
        || navigation.rename_refuses_exported_local_alias(&anchor)
    {
        return None;
    }
    let misses = published_snapshot.provider_reads();
    // The caret's own chain may be the unprovable one: the published view
    // refuses that shape by itself, so no table state can answer it and a load
    // is not warranted. Asked from the position, beside the declaration-side
    // probe, because the chain may resolve to no anchor at all.
    let chain_refusal = navigation.qualified_member_refusal_at(uri, position);
    let unprovable = navigation.first_unprovable_member_use(&anchor);
    let value_route = navigation.member_value_export_route(&anchor);
    let property_route = navigation.object_property_export_route(&anchor);
    if chain_refusal.is_some()
        || unprovable.is_some()
        || value_route.is_some()
        || property_route.is_some()
    {
        // A refusal the published view only reached by probing an unpublished
        // input is not a proof that no table state can answer the shape: the
        // bounded attempt may publish that input and decide. Only a refusal
        // proved from published inputs may skip the attempt.
        return match published_snapshot.provider_reads() == misses {
            true => None,
            false => Some(declaring),
        };
    }
    let misses = published_snapshot.provider_reads();
    let renamed = navigation.rename_occurrences(&anchor);
    let scan_read = published_snapshot.provider_reads() > misses;
    if renamed.is_empty() {
        return match scan_read {
            true => Some(declaring),
            false => None,
        };
    }
    let misses = published_snapshot.provider_reads();
    let requires = navigation.rename_requires_complete_project(&anchor, &renamed);
    if published_snapshot.provider_reads() > misses {
        return Some(declaring);
    }
    match requires {
        true => Some(declaring),
        false => None,
    }
}

/// Whether the anchor is an import binding the published-input view could not
/// resolve and whose [`RenameMode`] a resolved binding could turn into
/// [`RenameMode::FullChain`] — the mode that needs the whole project table.
///
/// A binding the published inputs **do** resolve needs no guard: `rename_mode`
/// is then the mode the real snapshot computes, whatever its shape (a namespace
/// import, for instance, is a module target and stays `LocalAlias` either way).
/// For a binding the published inputs cannot resolve, `rename_mode` answers
/// [`RenameMode::LocalAlias`] whatever its shape (the historical degradation:
/// an unresolved binding renames itself and its uses in-file), and a resolution
/// tells the shapes apart:
///
/// * a **use of an aliased binding**, and the **alias token** of an aliased
///   binding, stay `LocalAlias` whether or not the target resolves, so a
///   `LocalAlias` decision for them is the resolved one;
/// * an **unaliased binding**, and the **imported-name token** of an aliased
///   binding, become `FullChain` as soon as the target resolves, so a
///   `LocalAlias` answer for them may only mean "unpublished" and the gate must
///   leave the question to the attempt.
///
/// The binding is read off the anchor file's own `ItemTree`, and both the
/// resolution probe and the caret's file go through the published-input
/// snapshot, so the test costs no provider read.
///
/// The probe reads the **context's own** graph ([`RequestContext::graph`]),
/// which is a graph over the published snapshot — the same one the anchor was
/// resolved against. It used to build a second [`ModuleGraph`] over the same
/// snapshot here, which is exactly the "one view, one graph" invariant this
/// batch pins; the context is what makes it reachable.
fn unresolved_import_could_be_full_chain(published: &RequestContext<'_>, anchor: &Anchor) -> bool {
    let navigation = published.navigation();
    if !matches!(
        navigation.rename_mode(anchor),
        RenameMode::LocalAlias { .. }
    ) {
        return false;
    }
    let at = anchor.identifier.range.start();
    let Some(binding) = anchor.file.tree.imports.iter().find(|binding| {
        binding.binding_range.contains(at)
            || binding.imported_name_range().contains(at)
            || binding.binding == anchor.identifier.text
    }) else {
        return false;
    };
    // A binding the published inputs resolve makes the mode exact whatever its
    // shape (a namespace import, for instance, is a module target and stays
    // `LocalAlias` either way); only an unresolved binding carries the degraded
    // answer.
    if published
        .semantics()
        .import_binding_answer(&anchor.file, binding)
        .resolved
        .is_some()
    {
        return false;
    }
    let on_imported_name = binding.is_aliased() && binding.imported_name_range().contains(at);
    !binding.is_aliased() || on_imported_name
}

/// `textDocument/prepareRename` for `uri`: the identifier range and
/// placeholder of the symbol at `position`, or `None` when the position is
/// not on a resolvable identifier — **or** when the rename it advertises
/// could not be answered safely against this snapshot.
///
/// `None` is the answer for the incomplete-project case on purpose (roadmap
/// §8 R0; RA architecture §12): the two entry points must agree, and
/// `prepareRename`'s own contract already spells "this position cannot be
/// renamed" as `null`, which is what makes an editor stop offering the
/// command. Returning a range and then failing the `rename` that follows
/// would invite the edit and reject it one keystroke later; the precise
/// reason is not lost, because a client that calls `rename` anyway receives it
/// as a `RequestFailed` error message. The shapes refused whatever the table
/// holds — the SDK-owned declaration, the exported local alias, the member whose
/// same-named access cannot be resolved, the object property whose access cannot
/// be placed, the member the declaring module publishes through a value of its
/// owning type, the property whose literal value can leave the module, and the
/// shorthand token whose brace group the CST cannot place —
/// answer `null` the same way.
pub fn prepare_rename(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::PrepareRenameResponse> {
    // A cancelled request's inputs are refused boundary by boundary, so every
    // proof it could build is degenerate. Answering nothing is the only honest
    // reply: `Some` here would advertise an edit whose safety this snapshot can
    // no longer re-derive.
    if snapshot.cancelled() {
        return None;
    }
    let input;
    let document: &Document = match snapshot.document(uri) {
        Some(document) => document,
        None => {
            let document = snapshot.input_document(uri)?;
            input = document;
            &input
        }
    };
    if word_at(document, position).is_some_and(|word| is_reserved_word(&word.text)) {
        return None;
    }
    let navigation = Navigation::new(snapshot);
    if navigation.package_header_at(uri, position) {
        return None;
    }
    // The **use-site** half of the shape-level refusal: a caret on a
    // deeper chain this layer owns but cannot resolve must not advertise a
    // rename the request would then reject. Because that chain may resolve to
    // *no* anchor at all, the refusal is asked from the position, before the
    // caret's own `None` could swallow it.
    if navigation
        .qualified_member_refusal_at(uri, position)
        .is_some()
    {
        return None;
    }
    // The named re-export clause's own token has the same use-site shape
    // a clause whose forward cannot be resolved, or cannot be enumerated
    // faithfully, answers no anchor, so the refusal is read from the position
    // before that `None` could advertise a rename the request would then reject.
    if navigation
        .re_export_clause_refusal_at(uri, position)
        .is_some()
    {
        return None;
    }
    // A caret inside a **dynamic-import specifier literal** names a module,
    // and this model has no module symbol to rename: the answer would be a
    // no-op edit on the literal's own range, leaving the specifier spelling the
    // old name. Refused in every table state, like the SDK and
    // qualified-chain refusals beside it.
    if navigation.dynamic_import_refusal_at(uri, position) {
        return None;
    }
    let anchor = navigation.anchor(uri, position)?;
    // An SDK-owned declaration is refused in every table state (see
    // [`rename_refuses_sdk_declaration`](Navigation::rename_refuses_sdk_declaration)):
    // the SDK is read-only input, so `prepareRename` must not advertise an edit
    // the `rename` that follows would reject.
    if navigation.rename_refuses_sdk_declaration(&anchor) {
        return None;
    }
    if navigation.rename_refuses_exported_local_alias(&anchor) {
        return None;
    }
    // `prepareRename` answers `None` for every refusal and carries no message,
    // so this check and the two routes below may be asked in the order that
    // costs least; `rename` asks the value route first, so a shape both cover
    // keeps the route's own, more specific message.
    // A named shape already knows the names it rewrites; its qualified refusal
    // reads that lexical spelling scope instead of the shared candidate index.
    let disabled = snapshot.member_candidate_generation_disabled();
    // A local shape answers from its own document, whatever its spelling set
    // looks like; asking for the candidate scope first would scan the table's
    // text for a member it can decide locally. The `true` proof flag is sound
    // here because it only decides whether to skip that scan: the real refusal
    // is still asked below and in the safety probe.
    let local = !disabled && navigation.rename_edits_are_file_local(&anchor, true);
    let named_paths = if disabled || local {
        None
    } else {
        navigation.named_spelling_paths(&anchor)
    };
    // Only an **unknown, cross-file** spelling set needs the full-chain
    // closure. A local shape or a disabled generation never scans the table's
    // text.
    let spelling_paths = if disabled || local || named_paths.is_some() {
        None
    } else {
        navigation.full_chain_spelling_paths(&anchor)
    };
    let qualified_candidates = named_paths.or_else(|| spelling_paths.clone());
    let unprovable_member_use =
        navigation.first_unprovable_member_use_with(&anchor, qualified_candidates.as_deref());
    if unprovable_member_use.is_some() {
        return None;
    }
    // The value-export route's **value-binding** half is a refusal in every
    // table state, so it is decided from the anchor's own declaring file before
    // the project-wide safety probe runs: the occurrence scan
    // reaches a receiver only when a file names the owning body, and no preload
    // changes that. Its **call-result** half answers `None` here and is
    // decided by the table gate below, exactly like a published type body.
    if navigation.member_value_export_route(&anchor).is_some() {
        return None;
    }
    // An object literal's property has the same every-state refusal through the
    // value that carries the literal (`export const o = { … }`): the far file
    // reads the property without ever naming the literal, so no preload can put
    // it into the scan. Both routes are declared-file questions, so neither
    // pays the safety probe's occurrence set.
    if navigation.object_property_export_route(&anchor).is_some() {
        return None;
    }
    // A complete table allows the shorthand veto to inspect only the tokens the
    // rename can rewrite: a shape whose edits are confined to its own document
    // by construction is read from that document alone, and every other shape
    // from the lexical superset of files with a colon-preceded brace. Identity
    // and edit shapes still use the same readers; an unavailable candidate
    // proof or incomplete table retains the full occurrence set for the
    // completeness gate below.
    let renamed = navigation.prepare_rename_safety_occurrences(
        &anchor,
        unprovable_member_use.is_none(),
        spelling_paths.as_deref(),
    );
    if navigation.rename_refuses_unplaced_shorthand(&renamed) {
        return None;
    }
    if !snapshot.project_inputs_complete()
        && navigation.rename_requires_complete_project(&anchor, &renamed)
    {
        return None;
    }
    // The placeholder names the token the rename rewrites. FullChain
    // anchors rename the identifier under the caret itself; a degraded
    // local-alias anchor renames the binding's alias — the caret may sit on
    // the imported-name token (a whole-module key like `grp`, or an
    // unresolved imported name), whose text the edits leave untouched, so
    // the client's prefill must be the alias instead.
    let placeholder = match navigation.rename_mode(&anchor) {
        RenameMode::LocalAlias { local_name } => local_name,
        RenameMode::FullChain => anchor.identifier.text.clone(),
    };
    Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
        range: to_lsp_range(&anchor.file.document, anchor.identifier.range),
        placeholder,
    })
}

/// `textDocument/rename` for `uri`: a [`lsp_types::WorkspaceEdit`] renaming
/// the resolved symbol to `new_name` per the role rules above, or `None`
/// when the position does not resolve. The new name is validated first
/// (valid ArkTS identifier, not a reserved word), and a reserved word under
/// the caret is rejected before resolution — both as [`InvalidRename`]
/// protocol errors.
///
/// A rename whose edit set may reach a document outside the project file table
/// is refused with [`IncompleteProject`] while the snapshot cannot prove the
/// table complete: an edit that silently leaves an importer behind is worse
/// than no edit at all (the fail-closed rename rule; RA architecture §12). Symbols that are
/// provably in-file keep renaming without a complete table. A declaration the
/// **SDK** owns is refused with [`IncompleteProject`] in every table state —
/// the SDK is read-only input, so no preload makes an edit under it safe.
pub fn rename(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> Result<Option<lsp_types::WorkspaceEdit>, RenameError> {
    rename_with_posting(snapshot, None, uri, position, new_name)
}

/// [`rename`] with the session's persistent-generation occurrence posting.
///
/// The posting is keyed by the **declaration identity** the index rows already
/// carry; the navigation core uses it to name the modules whose clause resolves
/// to that identity, then runs the same reader on them. A posting never adds,
/// drops or re-roles an occurrence the live enumeration would produce — the
/// equivalence is pinned by `tests/features/occurrence_posting.rs` — so this is
/// the same edit set, not a second symbol truth.
pub fn rename_with_posting(
    snapshot: &AnalysisSnapshot,
    posting: Option<&OccurrencePosting>,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> Result<Option<lsp_types::WorkspaceEdit>, RenameError> {
    InvalidRename::validate(new_name)?;
    let navigation = Navigation::with_posting(snapshot, posting);
    if navigation.package_header_at(uri, position) {
        return Ok(None);
    }
    // The caret's text is the open overlay when the client has the buffer open,
    // else the published input a load froze: rename answers for a closed
    // project file exactly as it does for the open one (the occurrence set
    // already covers the whole frozen file table). An unpublished path answers
    // `None` without reading the provider.
    let input;
    let document: &Document = match snapshot.document(uri) {
        Some(document) => document,
        None => {
            let Some(document) = snapshot.input_document(uri) else {
                return Ok(None);
            };
            input = document;
            &input
        }
    };
    // The navigation core answers null for reserved words (the navigation
    // convention); rename must report them as errors instead, so the word
    // is located without the reserved-word filter first.
    if let Some(word) = word_at(document, position)
        && is_reserved_word(&word.text)
    {
        return Err(
            InvalidRename(format!("cannot rename the reserved word '{}'", word.text)).into(),
        );
    }
    // The caret's own chain may be the undecidable one: the refusal is a
    // question about the position, so it is asked before the anchor — a chain
    // that resolves to nothing at all answers the readable refusal rather than
    // the silent `Ok(None)`, and a chain whose historical fallback would bind a
    // same-named local never renames that local instead.
    if let Some(use_site) = navigation.qualified_member_refusal_at(uri, position) {
        // The name the message reports is the identifier the caret names, read
        // through the same `caret_identifier` the refusal itself uses: a
        // right-boundary caret is not `word_at`'s containing token, so reading
        // it there would name the refusable use `''`.
        let name = caret_identifier(document, position).map_or_else(String::new, |word| word.text);
        return Err(RenameError::IncompleteProject(IncompleteProject(
            unprovable_member_message(&name, &use_site),
        )));
    }
    // The named re-export clause's own token may name no declaration at all
    // (an unnamed specifier, or a name the target module does not publish), or a
    // forward the declaration-side enumeration cannot faithfully cover (a
    // whole-module target, the fixed `default` imported name) — so the refusal
    // is asked from the position before the anchor's `None` can answer the
    // silent `Ok(None)` the issue reports, and before a partial edit could be
    // advertised as complete.
    if let Some(refusal) = navigation.re_export_clause_refusal_at(uri, position) {
        let name = caret_identifier(document, position).map_or_else(String::new, |word| word.text);
        return Err(RenameError::IncompleteProject(IncompleteProject(
            re_export_clause_message(&name, &refusal),
        )));
    }
    let Some(anchor) = navigation.anchor(uri, position) else {
        return Ok(None);
    };
    // A dynamic-import specifier names a module, not a symbol: the anchor above
    // exists only so the caret has a location, and the edit it would produce is
    // the no-op `'./lib'` → `'renamed'` on the literal itself, which leaves the
    // specifier pointing at nothing. Answering no edit keeps the
    // client's prefill honest.
    if navigation.dynamic_import_refusal_at(uri, position) {
        return Ok(None);
    }
    // An SDK-owned declaration is refused in every table state: the SDK is
    // read-only input the loader re-publishes, so an edit under its
    // declaration subroot is discarded and a rename that claimed success would
    // leave every published copy stale.
    if navigation.rename_refuses_sdk_declaration(&anchor) {
        return Err(RenameError::IncompleteProject(IncompleteProject(
            sdk_declaration_message(&anchor.identifier.text),
        )));
    }
    // Ownership precedes the whole-project occurrence scan: even an SDK
    // member used by thousands of project files is refused without collecting
    // edits that can never be applied.
    // Every occurrence — declaration, specifiers, use sites — comes from the
    // navigation core; an empty list means the position does not resolve,
    // which answers null like definition. The rename set is the navigation
    // core's too: the full chain or the local alias per the anchor's role,
    // never an occurrence without a token span (an anonymous default's
    // declaration side names no identifier, so no edit inserts there).
    let occurrences = navigation.occurrences(&anchor, true);
    if occurrences.is_empty() {
        return Ok(None);
    }
    // The edit set is the round's own occurrences. A token of that set inside a
    // brace group the CST cannot place may be a shorthand property of an object
    // literal — in whatever document spells it, under that document's own name
    // for the symbol — and rewriting it in place would silently change that
    // object's key (`{ pick }` → `{ renamed }`). The edit is not provable, so the
    // rename answers nothing rather than guess.
    let renamed = navigation.rename_occurrences_from(&anchor, occurrences);
    if navigation.rename_refuses_unplaced_shorthand(&renamed) {
        return Ok(None);
    }
    // The exported local alias is refused in every table state: the local-alias
    // set is this file's tokens, and an export clause makes the alias a name
    // other files bind, so neither the edit nor a preload can cover them.
    if navigation.rename_refuses_exported_local_alias(&anchor) {
        return Err(RenameError::IncompleteProject(IncompleteProject(
            exported_local_alias_message(&anchor.identifier.text),
        )));
    }
    // The value-export route's **value-binding** half is refused in every table
    // state: an importer reaches the member through a value that never names the
    // owning body, and the occurrence scan enumerates a file only when it binds
    // that body — so even a complete table cannot put the far spelling into the
    // edit. Its **call-result** half answers `None` here and is decided by the
    // table gate below, because the scan does read the declaration's
    // result back through the importer's binding.
    //
    // Asked **before** the unprovable-member refusal so a shape both
    // gates cover keeps this route's own, more specific message: the exported
    // value is what makes the far receiver reachable, and the unprovable
    // spelling is its symptom. Neither order changes the decision — both are
    // refusals in every table state — only which reason the user is told.
    if let Some(route) = navigation.member_value_export_route(&anchor) {
        return Err(RenameError::IncompleteProject(IncompleteProject(
            value_export_message(&anchor.identifier.text, &route),
        )));
    }
    // The member whose same-named accesses cannot all be decided is refused in
    // every table state: the undecided candidate is in the table, and answering
    // the declaring file's tokens alone would be the silent partial edit the
    // R0 rule forbids. added the far file that proves **no** spelling —
    // `const f = makeHolder; f().box.run()`, a declarator value flow the
    // receiver proof cannot read — to the candidates this predicate sees, so a
    // declaration-side edit can no longer leave that page's spelling stale.
    if let Some(use_site) = navigation.first_unprovable_member_use(&anchor) {
        return Err(RenameError::IncompleteProject(IncompleteProject(
            unprovable_member_message(&anchor.identifier.text, &use_site),
        )));
    }
    // An object literal's property takes the same every-state refusal through
    // the exported value that carries the literal: an importer reads the
    // property by name without naming the literal, so the scan cannot enumerate
    // it in any table state.
    if let Some(route) = navigation.object_property_export_route(&anchor) {
        return Err(RenameError::IncompleteProject(IncompleteProject(
            object_property_export_message(&anchor.identifier.text, &route),
        )));
    }
    // Fail closed: the set that is about to become the edit is only provably
    // the whole rename when the file table is the whole project's.
    if !snapshot.project_inputs_complete()
        && navigation.rename_requires_complete_project(&anchor, &renamed)
    {
        return Err(RenameError::IncompleteProject(IncompleteProject(
            incomplete_project_message(&anchor.identifier.text, snapshot.input_completeness()),
        )));
    }
    // Group the edits per occurrence URI (the historical grouping: `Uri` has
    // interior mutability and cannot serve as a hash key under
    // `clippy::mutable_key_type`).
    let mut groups: Vec<(lsp_types::Uri, Vec<lsp_types::TextEdit>)> = Vec::new();
    for occurrence in renamed {
        // The token's own spelling decides the text: the navigation core
        // classified every occurrence's shorthand shape (`EditShape`) and this
        // adapter only applies it — a shorthand object property expands to
        // `new_name: local` (or `key: new_name` when the local is renamed)
        // rather than rewriting the one token, which would change the other
        // name the token spells.
        let new_text = occurrence.edit_text(new_name);
        // The edit set arrives in the navigation core's own coordinates; this
        // is the adapter edge that projects one into the protocol's location
        // (`R2-FEATURE-NAV-SPLIT`, task N3).
        let location = navigation.occurrence_location(&occurrence);
        let edit = lsp_types::TextEdit {
            range: location.range,
            new_text,
        };
        match groups.iter_mut().find(|(uri, _)| uri == &location.uri) {
            Some((_, edits)) => edits.push(edit),
            None => groups.push((location.uri, vec![edit])),
        }
    }
    Ok(Some(lsp_types::WorkspaceEdit {
        changes: Some(groups.into_iter().collect()),
        document_changes: None,
        change_annotations: None,
    }))
}

/// The message of the exported-local-alias refusal. It names the shape rather
/// than the file table, because the refusal does not depend on the table: the
/// local-alias edit set is this file's tokens, and an export clause makes the
/// alias a name other files bind — no preload can put those importers into it.
fn exported_local_alias_message(name: &str) -> String {
    format!(
        "cannot rename '{name}': this file names the local alias in an export clause, so the name is exported and an importer binding it lies outside the local-alias edit; rename is limited to symbols that cannot cross files"
    )
}

/// The message of the SDK-owned-declaration refusal. It names the declaration's
/// ownership rather than the file table, because the refusal does not depend on
/// the table: the SDK is read-only input the loader re-publishes, so an edit
/// under its declaration subroot is discarded and the rename can never be
/// answered safely — on a complete table or an incomplete one.
fn sdk_declaration_message(name: &str) -> String {
    format!(
        "cannot rename '{name}': the declaration is owned by the SDK, which is read-only input; rename is limited to project symbols"
    )
}

/// The message of the unprovable-member-use refusal. It names the undecided
/// candidate and why the layer cannot decide it, because the refusal is the
/// shape's — an access whose receiver this model cannot resolve to the member's
/// type body — rather than the file table's.
fn unprovable_member_message(name: &str, use_site: &UnprovableMemberUse) -> String {
    format!(
        "cannot rename '{name}': the access at {} cannot be resolved to this member, so the edit set would leave it stale; member rename is limited to members whose every same-named access resolves to the type body",
        use_site.location
    )
}

/// The message of the named-re-export-clause refusal. It names the shape
/// rather than the file table, because the clause's own token is what the caret
/// sits on and no preload changes what the declaration-side enumeration covers.
///
/// The wording is **per reason**: a reader of the error must learn which forward
/// could not be covered, not merely that one could not. The three shapes are
/// structurally different defects, and the whole-module / fixed-`default` half
/// are refusals of an edit the enumeration *would* produce but only partially —
/// so a message claiming the clause "does not resolve" would be false there.
///
/// Deliberately distinct from [`unprovable_member_message`]: this refusal is
/// about a re-export clause's forward edge, not about an access whose receiver is
/// unproven.
fn re_export_clause_message(name: &str, refusal: &ReExportClauseRefusal) -> String {
    let location = refusal.location();
    match refusal.reason() {
        ReExportRefusal::Unresolved => format!(
            "cannot rename '{name}': the re-export clause at {location} does not resolve to a published declaration, so the declaration it republishes and the importers of that name cannot be proven to be in the edit; rename is limited to re-export clauses whose target resolves"
        ),
        ReExportRefusal::WholeModule => format!(
            "cannot rename '{name}': the re-export clause at {location} forwards to a whole module ('export * as …'), whose alias token the occurrence scan does not enumerate, so a rename here would leave the module that publishes the alias behind; rename is limited to re-export clauses that forward to a single declaration"
        ),
    }
}

/// The message of the value-export refusal (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`
/// and its `R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP` widening) for the route's
/// **value-binding** half. It names the exported binding rather than the
/// file table, because that refusal does not depend on the table: an importer
/// reaches the member through the value (`export const box = new Box()`) without
/// ever naming the owning body, and the enumeration follows a receiver only
/// through the body's own name — so no preload can put the far spelling into the
/// edit. An exported **call result** never reaches this message: the scan reads
/// it back, so the table gate owns it and reports the load.
///
/// The `export =` route gets its own wording because it is the opposite
/// publication: the module *does* name the body, as the module itself, and what
/// the layer cannot do is enumerate the files that bind it — so a message that
/// claimed the importer never names the body would be false.
fn value_export_message(name: &str, route: &ValueExportRoute) -> String {
    match route {
        ValueExportRoute::Binding(exported) => format!(
            "cannot rename '{name}': the declaring module exports '{exported}', which gives an importer a way to reach the type body that declares this member without naming it, so a file outside the snapshot cannot be proven to be included in the edit; member rename is limited to members no exported value of the owning type can reach"
        ),
        ValueExportRoute::Assignment(exported) => format!(
            "cannot rename '{name}': the declaring module publishes the type body that declares this member as its export assignment ('export = {exported}'), a binding this layer cannot enumerate across files, so no table state proves the edit complete; member rename is limited to members whose importers the occurrence scan can follow"
        ),
    }
}

/// The message of the object-property value-export refusal
/// (`R0-OBJECT-PROPERTY-SYMBOL`). Like the type-body value route, the refusal is
/// the shape's rather than the table's: the literal leaves the module as a
/// value, and a file outside the snapshot reads the property without naming the
/// literal, so no preload can enumerate it.
fn object_property_export_message(name: &str, route: &ValueExportRoute) -> String {
    let exported = match route {
        ValueExportRoute::Binding(exported) | ValueExportRoute::Assignment(exported) => exported,
    };
    format!(
        "cannot rename '{name}': the object value that declares this property leaves the module as '{exported}', so a file outside the snapshot can read the property without naming the literal and no table state proves the edit complete; property rename is limited to properties of object values no other file can bind"
    )
}

/// The message of an [`IncompleteProject`] refusal: what could not be proven,
/// why the signal says so, and which files the answer does cover. The counts
/// come straight from [`InputCompleteness`], so the report and the error can
/// never disagree.
fn incomplete_project_message(name: &str, completeness: InputCompleteness) -> String {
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
