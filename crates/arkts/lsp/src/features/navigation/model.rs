//! The family's shared vocabulary: every type two or more modules pass between
//! them is declared **here and only here**, so the coupling has one address.
//!
//! The model types are the boundary the axes speak in:
//!
//! * the **request surface** — [`Navigation`](super::Navigation)'s answers:
//!   [`Occurrence`], [`Role`], [`RenameMode`], [`ValueExportRoute`],
//!   [`UnprovableMemberUse`];
//! * the **anchor vocabulary** — [`Anchor`], [`AnchorTarget`], [`Qualified`],
//!   [`PropertyAnchor`], [`SymbolIdentity`];
//! * the **member model** the receiver axis decides in — [`Side`],
//!   [`Receiver`], [`MemberProof`], [`MemberScan`], [`ClassBindings`],
//!   [`MemberSpelling`], [`Undecided`], [`DestructuredKey`], [`PatternSource`];
//! * the two pure model helpers that need no token run at all — [`with_side`],
//!   [`spelling_of_side`].
//!
//! [`Occurrence`] is the family's **one** occurrence shape, and it carries
//! crate-internal coordinates: the document's URI (the key the file table and
//! the module graph are keyed by — the `FileId`-first key is the registered
//! follow-up `R2-INTERNAL-URI-IDENTITY`) and a byte [`TextRange`]. The scan
//! collects it, `rename` orders and dedups on it, and the protocol
//! `lsp_types::Location` is built from it **only** at the projection edge
//! ([`crate::features::lsp_projection`]). This module names no protocol type,
//! and neither does any other module of the family.
//!
//! This module depends on **nothing** in the family: it declares data and two
//! match arms over it. Every other module may name it.

use crate::analysis::item_tree::ImportBinding;
use crate::analysis::module_graph::{LoadedModule, ResolvedDeclaration};
use crate::analysis::symbol::Symbol;
use crate::features::resolver::Identifier;
use crate::text::TextRange;
use std::path::PathBuf;
use std::sync::Arc;

/// A way a member's owning type body leaves its declaring module as a **value**,
/// which is what makes the member reachable from a file the occurrence scan
/// cannot enumerate (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`, widened by
/// `R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP`). Both variants are refused in
/// **every** table state — the refusal is the shape's, not the load's, and the
/// request layer's message differs between them because the two are opposite
/// publications: a value that carries an instance versus the body itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ValueExportRoute {
    /// An export **row** publishes a binding whose value type the declaring
    /// file's own tokens prove (or conservatively mention) as the owning body;
    /// the payload is the name an importer binds (`box`, `widget`, `default`).
    Binding(String),
    /// The module's **export assignment** publishes the body itself
    /// (`export = Box`). The item tree records no export row for it, so it is
    /// read off the declaring file's tokens; the payload is the assignment's
    /// expression text, which is what an importer's binding resolves to.
    Assignment(String),
}

/// An **object-literal property** this layer can name: the brace group of the
/// literal value and the key token that declares one of its properties
/// (`R0-OBJECT-PROPERTY-SYMBOL`).
///
/// The key token's range is the symbol's **identity** — the same coordinate a
/// type-body member's declaration token gets — so `definition`, `references`,
/// `documentHighlight` and `rename` share one identity for the key and every
/// access this layer can prove reads it. `open`/`close` bound the literal
/// value, which is what the export-reachability edge reads: a literal bound to a
/// name another file can import gives that file a way to reach the property
/// without naming either the literal or the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ObjectProperty {
    /// The key token's range: the symbol's identity and its declaration edit
    /// target.
    pub(super) key: TextRange,
    /// Whether the key is the **shorthand** `{ name }`, which spells the
    /// property *and* the local it binds: the edit has to keep the local name
    /// (`new_name: name`).
    pub(super) shorthand: bool,
    /// The literal's opening brace token index.
    pub(super) open: usize,
    /// The literal's closing brace token index.
    pub(super) close: usize,
}

/// One token's **object-property spelling**: the property it reads (the
/// declaring key's identity) and the range a rename rewrites there.
///
/// A key token, a dotted access, a string-key access and an object binding
/// pattern key are four spellings of one property, and only the key token *is*
/// the declaration: `range` is the access token, the string's content or the
/// pattern key, while `identity` is always the declaring key's range
/// (`R0-OBJECT-PROPERTY-SYMBOL`).
#[derive(Debug, Clone)]
pub(super) struct ObjectPropertySpelling {
    /// The declaring key token's range: the property's identity.
    pub(super) identity: TextRange,
    /// The token range this spelling rewrites.
    pub(super) range: TextRange,
    /// Whether the spelling also binds a local of its own name (a shorthand
    /// object pattern key), whose spelling the edit keeps.
    pub(super) preserve_local: bool,
}

/// What a use-site occurrence denotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// The declaration itself.
    Declaration,
    /// The imported-name token inside an import/export clause.
    ImportSpecifier,
    /// A plain identifier use.
    Use,
}

/// How a rename rewrites one occurrence's token.
///
/// Most tokens spell a single name, so the edit is the new name alone. A
/// **shorthand** token spells *two* names at once — a property key and a local
/// binding — and the two rename directions have to preserve opposite sides of
/// it: renaming the **member** keeps the local (`const { m } = …` →
/// `new: m`), and renaming the **local** keeps the key (`{ m }` in a literal,
/// or the binding token of `const { m } = …`, → `m: new`). The shape is decided
/// where the occurrence is classified and rendered by
/// [`Occurrence::edit_text`], so no protocol adapter re-derives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum EditShape {
    /// The token spells one name: the edit replaces it with the new name.
    #[default]
    Plain,
    /// The token is a shorthand **key** renamed through its member: the local
    /// it also spells stays (`const { m } = …` → `new_name: m`).
    KeepLocal,
    /// The token is the **local** side of a shorthand renamed through the
    /// local: the property key it also spells stays (`{ m }`, and the binding
    /// token of `const { m } = …`, → `m: new_name`).
    KeepKey,
}

impl EditShape {
    /// The edit of a shorthand **key** token, whose own local the member
    /// rename keeps: [`EditShape::KeepLocal`] when the key is shorthand,
    /// [`EditShape::Plain`] when the token spells a key alone.
    pub(super) const fn of_key(shorthand: bool) -> EditShape {
        match shorthand {
            true => EditShape::KeepLocal,
            false => EditShape::Plain,
        }
    }

    /// The edit of the **local** side of a shorthand, whose property key the
    /// local rename keeps: [`EditShape::KeepKey`] when the token is shorthand,
    /// [`EditShape::Plain`] otherwise.
    pub(super) const fn of_local(shorthand: bool) -> EditShape {
        match shorthand {
            true => EditShape::KeepKey,
            false => EditShape::Plain,
        }
    }
}

/// One symbol occurrence in one document, in the crate's own coordinates.
///
/// The record the whole family passes around and the answer the feature layer
/// projects: `rename` sorts and dedups on `(uri, range)` — the crate-internal
/// key, not the protocol one — and [`crate::features::lsp_projection`] turns it
/// into the `lsp_types::Location` a request answers with. There is no second,
/// "raw" shape: this *is* the pre-projection record.
#[derive(Debug, Clone)]
pub(crate) struct Occurrence {
    /// The occurrence document's URI — the key the snapshot's file table and
    /// the module graph are keyed by.
    pub(crate) uri: String,
    /// The occurrence's byte range in that document. A declaration that names
    /// no identifier (the declaration side of an anonymous `export default`, a
    /// whole-module target) carries an empty range, and `rename` drops it
    /// rather than splice text in.
    pub(crate) range: TextRange,
    /// Whether renaming the anchor rewrites this occurrence. The alias side
    /// of an aliased import binding (`a` in `import { x as a }`) and its
    /// uses are references of the original symbol, but their text is the
    /// local alias and stays when the symbol is renamed.
    pub(crate) renamable: bool,
    /// The role the occurrence plays (declaration, import specifier, use);
    /// the local-alias rename set keys on it to never rewrite an
    /// imported-name token that is a distinct span from the alias token.
    pub(crate) role: Role,
    /// The source text the occurrence's token spells.
    pub(crate) text: String,
    /// How the rename rewrites this occurrence's token. A shorthand token
    /// spells the property key *and* the local it binds, so the edit writes
    /// both — see [`EditShape`] and [`Occurrence::edit_text`], the one place
    /// the shape becomes text.
    pub(crate) edit: EditShape,
}

impl Occurrence {
    /// The text this occurrence's edit writes for `new_name`: the new name
    /// alone, or the new name beside the shorthand side the direction
    /// preserves (`new_name: local`, `key: new_name`). This is the **one**
    /// rendering of [`EditShape`]; the rename adapter only applies the ranges.
    pub(crate) fn edit_text(&self, new_name: &str) -> String {
        match self.edit {
            EditShape::Plain => new_name.to_string(),
            EditShape::KeepLocal => format!("{new_name}: {}", self.text),
            EditShape::KeepKey => format!("{}: {new_name}", self.text),
        }
    }
}

/// Which files an occurrence enumeration may read.
///
/// The two feature families ask the same question with different completeness
/// requirements, and the difference is **scope**, not semantics: in either scope
/// the same anchor and identity predicates decide which token is an occurrence
/// of the anchor's symbol.
///
/// The scope is a parameter of the query rather than a filter on its answer, so
/// a feature that needs one document cannot pay for — or accidentally keep — the
/// project's occurrences. Filtering after the fact is what removed:
/// it paid the whole walk and then dropped most of the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OccurrenceScope<'a> {
    /// Every file of the snapshot's file table (`AnalysisSnapshot::known_paths`:
    /// the published inputs plus the open documents). The **complete** reverse
    /// query `references` and `rename` answer with, because an importer in a
    /// closed published file is still a use site.
    Table,
    /// One document only. The anchor's **identity** is still resolved across
    /// files — an import binding, a re-export chain, an SDK ambient declaration —
    /// because a token is only an occurrence once the two are one symbol, but no
    /// other file's tokens join the set and no other file is loaded for the scan.
    Document(&'a std::path::Path),
}

/// The canonical identity of a resolved symbol, used to match use sites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SymbolIdentity {
    /// Defining file + declaration name span.
    Declaration {
        path: PathBuf,
        name_range: TextRange,
    },
    /// An unresolved import binding, identified by specifier + alias.
    Binding { specifier: String, binding: String },
}

/// The symbol an anchor position resolves to.
pub(crate) struct Anchor {
    pub(crate) file: Arc<LoadedModule>,
    pub(crate) identifier: Identifier,
    pub(crate) target: AnchorTarget,
    /// Whether Definition answers the declaration group or only its identity.
    ///
    /// A member reached through an expression projection is one callable face
    /// even when its declaration site participates in an overload group. The
    /// frozen reference selects the group's first declaration for that member
    /// spelling. Other anchors keep the complete group shared with references
    /// and rename.
    pub(crate) definition_cardinality: DefinitionCardinality,
    /// The member declaration of **every** constituent when the caret's
    /// receiver is a **union** of type bodies
    /// (`function make(): Box | Other; make().run()`): the token names the
    /// member of each constituent, and a rename rewrites the union of their
    /// occurrence sets (`R0-MEMBER-RECEIVER-UNION-CARET`). The anchor's
    /// [`target`](Self::target) is the first constituent; this list carries the
    /// whole answer, including the first, so the occurrence scan can answer
    /// every constituent rather than a partial edit of one. Empty for every
    /// other anchor, where `target` is the whole answer.
    pub(super) union_members: Vec<(PathBuf, TextRange)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefinitionCardinality {
    Group,
    Identity,
}

#[derive(Debug)]
pub(crate) enum AnchorTarget {
    /// A declaration in the anchor file (lexical or member fallback).
    Local {
        path: PathBuf,
        name_range: TextRange,
    },
    /// An import binding of the anchor file, and where it resolves to.
    Imported {
        binding: ImportBinding,
        resolved: Option<ResolvedDeclaration>,
        /// Whether the anchor sits on the imported-name token of an aliased
        /// binding — the token that spells the exported name, distinct from
        /// the alias token. That token navigates to the remote declaration
        /// (like the alias token) and renames with the whole chain, so the
        /// specifier keeps spelling the renamed export; the alias token
        /// keeps the local-only rename.
        on_imported_name: bool,
    },
}

/// What a token that is part of a dotted **namespace path** names
/// ([`Navigation::qualified_namespace`]).
pub(super) enum Qualified {
    /// Not a qualified namespace spelling: the historical resolution decides.
    No,
    /// The token names the namespace/enum declaration at its own position of a
    /// proven path — the head (`route` of `route.unit`), or a nested
    /// namespace's name (`route` of `outer.route.unit`).
    Container { identity: TextRange },
    /// The token is the member at the end of a proven path.
    Member { identity: TextRange },
    /// A proven container that declares no member of the token's name (or has
    /// one only in the other declaration space): the token reads nothing this
    /// layer can name, and it is refused rather than bound to a same-named
    /// declaration of another scope.
    Unresolved,
}

/// Which token of a file a resolution is asked about: the question is the
/// same for the caret and for an occurrence-scan token. A **type body's
/// member** is a document symbol rather than a lexical binding, so an
/// identifier on a member's own name token binds that member wherever it is
/// asked about ([`member_at_token`]) — the caret and the occurrence scan agree
/// by construction (`R0-MEMBER-OCCURRENCE-SCOPE`). A member's *uses* are
/// classified by what their receiver can be proven to read
/// ([`Navigation::member_spelling`]).
/// What a caret on a property spelling resolves to
/// ([`Navigation::property_anchor`]).
pub(super) enum PropertyAnchor {
    /// The token names a member of a type body: the anchor is the declaring
    /// file's path and the member's declaration identity — the caret's own file
    /// for a local body, another file of the table when the receiver was
    /// imported.
    Member(PathBuf, TextRange),
    /// The member of an expression-projected receiver. Definition selects this
    /// declaration itself rather than expanding its same-scope overload group.
    ProjectedMember(PathBuf, TextRange),
    /// The token names the member of **every** constituent of a **union**
    /// receiver (`function make(): Box | Other; make().run()`): the anchor is
    /// the whole list — in receiver order, never empty — and a rename rewrites
    /// the union of the constituents' occurrence sets
    /// (`R0-MEMBER-RECEIVER-UNION-CARET`). A union whose constituent does not
    /// declare the member is no such anchor: the token is [`Self::Unnamed`]
    /// instead.
    Members(Vec<(PathBuf, TextRange)>),
    /// The token is provably a property this layer cannot name (an object
    /// **type**'s member, an access into a literal that declares no key of the
    /// name, a read of a value that is no lexical binding): nothing is
    /// renamable there, and answering a same-named binding would advertise an
    /// edit the rename does not make.
    Unnamed,
    /// The token is no property spelling, or its receiver is undecidable: the
    /// lexical resolution decides, as it always did.
    Lexical,
}

/// The rename scope an anchor resolves into.
pub(crate) enum RenameMode {
    /// The whole chain: declaration, specifiers, unaliased binding uses.
    FullChain,
    /// An aliased import binding: alias and uses in this file only, keyed by
    /// the binding's local name (the alias side, never the imported name —
    /// an unresolved anchor degrades to the same local set).
    LocalAlias {
        /// The local alias the rename set spells.
        local_name: String,
    },
}

/// A same-named **member use in another file whose membership cannot be
/// decided**: a property access (`receiver.name`) in a file that can bind the
/// member's type body, whose receiver this model cannot resolve to that type
/// body (a declared-type parameter, a subclass's `this`, a namespace import, a
/// call result, …). The reference resolves such receivers; this layer has no
/// heritage and no declared-type resolution, so the rename refuses instead of
/// answering an edit set that may leave the use stale (the fail-closed rename rule).
pub(crate) struct UnprovableMemberUse {
    /// `uri:line+character` of the undecided candidate (0-based), the
    /// rendering the refusal message quotes.
    pub location: String,
}

/// How a file of the table can bind a type body from another file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct ClassBindings {
    /// Local aliases that resolve to the type body's declaration:
    /// `import { Box [as B] } from './lib'`, a default import, or a re-export
    /// chain. `new B()`, `B.member` and a bare receiver `B` resolve through
    /// one of these.
    pub(super) named: Vec<String>,
    /// Namespace aliases of the declaring module (`import * as ns from
    /// './lib'`): `new ns.Box()` resolves through the declaring file's export
    /// table.
    pub(super) namespaces: Vec<String>,
}

impl ClassBindings {
    /// Whether the file can name the type body at all.
    pub(super) fn is_empty(&self) -> bool {
        self.named.is_empty() && self.namespaces.is_empty()
    }
}

/// The member a scan is proving spellings for, together with the aliases the
/// file under scan can name its type body by: the invariant context every
/// spelling proof reads ([`Navigation::member_spelling`]).
pub(super) struct MemberProof<'a> {
    /// The file whose tokens are being read: the declaring file itself, or
    /// another file of the table.
    pub(super) file: &'a Arc<LoadedModule>,
    /// The file that declares the member (the identity's file).
    pub(super) declaring: &'a Arc<LoadedModule>,
    /// The member's type body.
    pub(super) class: &'a Symbol,
    /// The member itself: the identity a member declaration token of `file`
    /// has to resolve to before its file's token approximation may call it a
    /// spelling of this member ([`Navigation::member_declaration_is_member`]).
    pub(super) member: &'a Symbol,
    /// Which side of `class` the member is declared on
    /// ([`Navigation::member_side_of`]). A receiver proof that resolves to the
    /// member's own body on the **other** side names the same-named member of
    /// that side — a different symbol — so the side is what keeps a `static`
    /// member and an instance member of one name apart
    /// (`R0-MEMBER-THIS-STATIC-SCOPE`). `None` when the declaring file's tokens
    /// do not carry the declaration's head: every sided proof then fails closed.
    pub(super) side: Option<Side>,
    /// How `file` can bind `class` ([`Navigation::class_bindings`]).
    pub(super) bindings: &'a ClassBindings,
}

/// What a member's scan of one file found: the uses it could prove, and the
/// first candidate it could not decide.
#[derive(Default)]
pub(super) struct MemberScan {
    pub(super) uses: Vec<Occurrence>,
    pub(super) unprovable: Option<UnprovableMemberUse>,
}

/// What one same-named token of a file spells about a member, as far as this
/// layer can prove ([`Navigation::member_spelling`]).
pub(super) enum MemberSpelling {
    /// A proven use of the member: the token reads the member's own type body,
    /// or is a member's own declaration token inside a type body.
    Member {
        /// The range the rename rewrites: the token itself, or a string key's
        /// content without its quotes.
        range: TextRange,
        /// Whether the token is a shorthand object pattern key, whose own name
        /// the edit has to keep (`{ m }` → `{ new: m }`).
        preserve_local: bool,
        /// Whether the token is a **member declaration token** of a type body
        /// rather than a use. Only those are read through the file's
        /// token-level member approximation, so only they can name another
        /// body's same-named member (see
        /// [`Navigation::member_declaration_is_member`]).
        declaration: bool,
    },
    /// A same-named token the **historical lexical rule** still reads: an
    /// undecidable property access in the declaring file (see
    /// [`Undecided::Lexical`]). The caller classifies it exactly as it did
    /// before the member classification existed.
    LexicalRule,
    /// A same-named token that provably names a **different** symbol
    /// ([`Receiver::Different`]): the rename neither rewrites it nor refuses
    /// for it — the token is out of the member's set by proof, not by silence.
    Excluded,
    /// A spelling whose value or type source cannot be resolved to the member's
    /// type body: the rename fails closed rather than answer an edit set that
    /// may leave the token stale.
    Undecided {
        /// The range the refusal names (`uri:line+character`).
        range: TextRange,
    },
}

/// What an **undecidable property access** becomes.
///
/// The declaring file keeps the lexical rule ([`Undecided::Lexical`]): the token
/// then binds whatever lexical declaration is visible there, which is what keeps
/// an unrelated `o.size` beside a module-scope `size` out of the member's set,
/// matching the reference answer, while a
/// genuine use the rule does reach stays in it. Refusing the declaring file's
/// own accesses would refuse the shapes the reference answers with an edit.
/// Every other file fails closed ([`Undecided::Refuse`]): its lexical rule binds
/// nothing of the member's, so it cannot separate a genuine use from an
/// unrelated access.
///
/// The pattern and string-key spellings ignore this: no lexical rule ever read
/// them, so they always fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Undecided {
    /// Classify the access with the historical lexical rule.
    Lexical,
    /// Refuse the rename: the access may be a use of the member.
    Refuse,
}

/// The **object binding pattern key** the token at `index` is
/// ([`destructured_key`]), with the value or type source that can prove which
/// type body the key reads.
pub(super) struct DestructuredKey {
    /// Whether the pattern spells the key's own name (`{ m }`, `{ m = 1 }`):
    /// the edit has to keep it as the local binding (`new: m`).
    pub(super) shorthand: bool,
    /// What the pattern offers as the key's value or type source.
    pub(super) source: PatternSource,
}

/// The value or type source of an object binding pattern key
/// ([`destructured_key`]).
pub(super) enum PatternSource {
    /// A `const`/`let`/`var` declarator's own pattern: the declarator's
    /// initializer (`const { m } = <receiver>`), its annotation
    /// (`const { m }: <Type> = …`), or both.
    Declarator {
        /// The last token of the initializer.
        receiver_end: Option<usize>,
        /// The annotation's dotted chain `[start, end]`.
        annotation: Option<(usize, usize)>,
    },
    /// A parameter's own pattern: the annotation after the parameter list
    /// (`function f({ m }: <Type>)`).
    Parameter {
        /// The annotation's dotted chain `[start, end]`.
        annotation: (usize, usize),
    },
    /// A pattern whose value source this layer cannot read: the `of`/`in` head
    /// of a `for (const { m } of xs)` (`xs`'s element type is not modelled) and
    /// a pattern nested in a list (`const [{ m }] = xs`). The key is a
    /// candidate that **fails closed** — never one silently dropped.
    Unreadable,
}

/// Which **side** of a type body a member is declared on, or a receiver
/// expression reads (`R0-MEMBER-THIS-STATIC-SCOPE`).
///
/// A `static` and an instance member of one name are two symbols: their
/// declaration tokens are two spans, and every receiver proof has to say which
/// side it reads before a token can join either edit set. The side is read off
/// the tokens only — the `static` modifier of the declaration's own head
/// ([`member_side`]) and the class element the receiver sits in
/// ([`element_head_side`]) — so a shape whose side the layer cannot read fails
/// closed instead of merging the two symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    /// The instance side: a member declared without `static`, and the value a
    /// construction, a value receiver or an instance-typed annotation reads.
    Instance,
    /// The static side: a member declared with `static`, and the value the type
    /// body's own name reads (`C.m`, `ns.C.m`).
    Static,
}

/// How a candidate's receiver relates to the member's type body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Receiver {
    /// The receiver resolves to the member's own type body **on this side**: the
    /// token is a use of the member when the side is the member's own, and of
    /// the same-named member of the other side when it is not
    /// ([`Navigation::member_spelling`]).
    Same(Side),
    /// The receiver is provably **another** value or type body: the token names
    /// a different symbol, so the rename neither rewrites it nor lets it block
    /// the member's own edit set ([`MemberSpelling::Excluded`]). The proofs that
    /// reach this outcome are consequences of the declaration the receiver
    /// reads, never of a missing one: a `this` whose innermost binding body is
    /// not the member's (see [`Navigation::this_receiver_proof`]) and a type
    /// body that is not the member's own with no heritage clause to inherit
    /// through.
    Different,
    /// The receiver is not provably that type body (an unresolved chain, a
    /// declared-type value, `this`, a subclass, …): the token may still be a
    /// use of the member, so the rename fails closed.
    Unprovable,
}

/// Rewrite a proof's side: `Same(_)` becomes `Same(side)`, every other outcome
/// is already decided and stays. The callers that know which side their
/// expression reads — an annotation names an instance, a `new` a construction
/// — stamp it on the type-body proof this way, so the proof itself stays about
/// *which body* was found.
pub(super) fn with_side(receiver: Receiver, side: Side) -> Receiver {
    match receiver {
        Receiver::Same(_) => Receiver::Same(side),
        other => other,
    }
}

/// The spelling a **sided** receiver proof produces: the member itself when the
/// receiver reads the member's own side, and [`MemberSpelling::Excluded`] when
/// it reads the same-named member of the other side — a different symbol, so
/// the rename neither rewrites it nor refuses for it
/// (`R0-MEMBER-THIS-STATIC-SCOPE`). A member whose own side the declaring
/// file's tokens do not carry (`None`) cannot be compared: the token may still
/// belong to it, so it is left [`MemberSpelling::Undecided`] — the caller's
/// fail-closed outcome — rather than excluded by silence.
pub(super) fn spelling_of_side(
    receiver: Side,
    member: Option<Side>,
    range: TextRange,
    preserve_local: bool,
    declaration: bool,
) -> MemberSpelling {
    match member {
        Some(side) if side == receiver => MemberSpelling::Member {
            range,
            preserve_local,
            declaration,
        },
        Some(_) => MemberSpelling::Excluded,
        None => MemberSpelling::Undecided { range },
    }
}

/// The anchor ↔ identity comparison: whether a use-site target and a symbol
/// identity (or a resolved declaration) denote the same symbol, and the
/// identity an anchor carries.
///
/// They live beside [`SymbolIdentity`] because that is the vocabulary they
/// compare against; `Navigation` is the family's one state type and the
/// methods are the type's, not a module's (see the family's module map).
impl super::Navigation<'_> {
    /// Whether a use-site target and a symbol identity denote the same
    /// symbol.
    pub(super) fn matches_identity(
        &self,
        target: &AnchorTarget,
        identity: &SymbolIdentity,
    ) -> bool {
        match (target, identity) {
            (
                AnchorTarget::Imported { resolved, .. },
                SymbolIdentity::Declaration { path, name_range },
            ) => resolved
                .as_ref()
                .is_some_and(|found| found.path == *path && found.name_range == *name_range),
            (
                AnchorTarget::Local {
                    path, name_range, ..
                },
                SymbolIdentity::Declaration {
                    path: expected_path,
                    name_range: expected,
                },
            ) => path == expected_path && *name_range == *expected,
            _ => false,
        }
    }

    /// Whether a use-site target and a resolved declaration denote the same
    /// symbol.
    pub(super) fn target_matches(
        &self,
        target: &AnchorTarget,
        resolved: &ResolvedDeclaration,
    ) -> bool {
        self.matches_identity(
            target,
            &SymbolIdentity::Declaration {
                path: resolved.path.clone(),
                name_range: resolved.name_range,
            },
        )
    }

    pub(super) fn identity(&self, anchor: &Anchor) -> SymbolIdentity {
        match &anchor.target {
            AnchorTarget::Local {
                path, name_range, ..
            } => SymbolIdentity::Declaration {
                path: path.clone(),
                name_range: *name_range,
            },
            AnchorTarget::Imported {
                binding, resolved, ..
            } => match resolved {
                Some(decl) => SymbolIdentity::Declaration {
                    path: decl.path.clone(),
                    name_range: decl.name_range,
                },
                None => SymbolIdentity::Binding {
                    specifier: binding.specifier.clone(),
                    binding: binding.binding.clone(),
                },
            },
        }
    }
}

/// What a value object literal's **written context** proves about the type its
/// keys belong to.
///
/// The three outcomes are the three honest answers, not a coercion: an
/// unannotated literal has an inferred shape no body owns, a written context
/// this layer can read names the bodies its keys may belong to, and a written
/// context it cannot pin down may be the caller's body — so a key inside it is
/// a candidate the rename must refuse rather than silently drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ObjectLiteralContext {
    /// No written context: the literal's type is inferred, so its keys name no
    /// type body's member.
    Inferred,
    /// The written context names exactly these type bodies (none for a name the
    /// type system settles without one, all constituents of a union or
    /// intersection).
    Bodies(Vec<(PathBuf, TextRange)>),
    /// A written context this layer cannot pin down. A key inside it may be the
    /// member's spelling, so the answer fails closed.
    Ambiguous,
}

/// The `type X = …` alias declarations one written-type walk is **inside**,
/// outermost first.
///
/// A site is the declaration's `(path, name_range)` — its position, not its
/// spelling — so two same-named aliases of different files are two steps, and
/// meeting a site already on the path is a cycle (`type A = A`,
/// `type A = B; type B = A`, and an alias reached again through a chain).
/// The length is the walk's budget, the same
/// [`MAX_ALIAS_DEPTH`](crate::analysis::sdk_surface::MAX_ALIAS_DEPTH) the SDK
/// member surface spends on its own alias expansion, so a legal chain and a
/// cycle are both bounded by one number rather than by the process stack.
///
/// The path is popped when the caller's step returns, so two sibling uses of
/// one alias both expand; a never-popped visited set would refuse the second
/// and turn a plain DAG into a needless refusal.
#[derive(Default)]
pub(super) struct AliasWalk {
    open: Vec<(PathBuf, TextRange)>,
}

impl AliasWalk {
    /// Whether `site` is already on the path or the budget is spent. `false`
    /// refuses the step (fail closed); `true` pushes it, and the caller must
    /// call [`Self::leave`] when the step returns.
    pub(super) fn enter(&mut self, site: (PathBuf, TextRange)) -> bool {
        if self.open.contains(&site)
            || self.open.len() >= crate::analysis::sdk_surface::MAX_ALIAS_DEPTH
        {
            return false;
        }
        self.open.push(site);
        true
    }

    /// Pop the last [`Self::enter`]ed site.
    pub(super) fn leave(&mut self) {
        self.open.pop();
    }
}
