//! ItemTree lowering (ra-architecture §3.3): a per-file summary of the
//! top-level declarations that matter for cross-file semantics.
//!
//! The [`ItemTree`] is the POD contract the navigation features consume:
//! every top-level declaration becomes an [`ItemEntry`] with a stable
//! [`LocalId`] (source-order index within this file's tree), its name, kind,
//! symbol spaces, span, and body span. Function bodies are not lowered; the
//! signature span is derivable via [`ItemEntry::signature_range`]. On top of
//! the declarations the lowering records the module's binding structure:
//!
//! * [`ItemTree::exports`] — the export table: exported name → local
//!   declaration ([`ExportSource::Local`]), import-forwarded export
//!   (`export { X }` where `X` is an [`ItemTree::imports`] binding —
//!   [`ExportSource::Import`]), named re-export (`export { x }
//!   from 'spec'`), or keyed star re-export (`export * as ns from 'spec'`);
//! * [`ItemTree::stars`] — fallthrough star re-exports (`export * from
//!   'spec'`), consulted when no keyed entry for the name resolves (a keyed
//!   entry whose own target lacks the name falls through to them);
//! * [`ItemTree::imports`] — one binding per imported name: the local
//!   alias, the imported name (`default` for default imports, `*` for
//!   namespace imports), and the module specifier. Each binding has a stable
//!   source-order [`ImportId`], which is what [`ExportSource::Import`] names.
//!   The space each binding
//!   occupies is its own [`ImportBinding::space`]: an ordinary clause binds a
//!   name both a value and a type may be asked for, while a `type`-modified
//!   clause (`import type …`) binds **type space only** — see the field's
//!   docs.
//!
//! Lowering source (task N3): the lossless CST. [`ItemTree::lower`] walks
//! the green tree's top-level nodes — not the compatibility outline — and
//! computes byte ranges with a running cursor (the tree is lossless, so
//! token lengths sum to the source). Declarations are recorded first, then
//! the import/export clause tables (the N1 pass structure), so an
//! `export { x }` list may reference a declaration that appears later in
//! the file. Import/export clause structure, function declaration heads,
//! declaration spaces, anonymous default exports and the same-name function
//! overload groups are read through the typed views in `syntax::typed_ast`
//! not by token walks of this module's own; malformed input
//! yields whatever the views still see, and syntax errors stay with the parser.
//! Ranges play the role of rust-analyzer's `AstPtr`: the green tree carries
//! no node pointers, so the source map is the (LocalId ↔ range) pair.
//!
//! ID stability: ids are stable within one parse of a file. Cross-revision
//! identity is by (file path, name range) — what the module graph compares.
//!
//! Content summary (N4 groundwork): [`ItemTree::summary`] is the
//! signature-level content of the tree — kinds, names, spaces, normalized
//! signature text, and the import/export tables — deliberately excluding
//! every span. Editing a function body never changes it; editing a
//! signature does. That is the per-file invalidation key the incremental
//! ItemTree query will diff.

use std::collections::HashMap;

use crate::analysis::query::{QueryCounters, QueryKind};
use crate::syntax::ParseOutput;
use crate::syntax::ast::ItemKind;
use crate::syntax::green::{GreenElement, GreenNode, GreenToken};
use crate::syntax::kind::SyntaxKind;
use crate::syntax::lexer::TokenKind;
use crate::syntax::tree::{
    SigToken, child_nodes, children_with_ranges, direct_child_nodes, significant_tokens,
    strip_quotes,
};
use crate::syntax::typed_ast::declarations::{
    AnonymousDefaultExport, ContainerDecl as TypedContainerDecl, DeclarationSpaces,
    FunctionDecl as TypedFunctionDecl, NodeRef, overload_groups,
};
use crate::syntax::typed_ast::import_export::{
    ExportAssignment as TypedExportAssignment, ExportClause as TypedExportClause,
    ImportDeclaration as TypedImportDeclaration, ImportedName as TypedImportedName,
};
use crate::syntax::typed_ast::module_decls::{
    ModuleDecl as TypedModuleDecl, ModuleDeclKind, VariableKind,
};
use crate::syntax::typed_ast::{AstNode, SourceFile};
use crate::text::{TextPosition, TextRange};

/// Stable identity of one top-level declaration inside one file's ItemTree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalId(u32);

impl LocalId {
    /// The id's position in the file's declaration list (source order).
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Stable identity of one import binding inside one file's ItemTree: its
/// source-order index into [`ItemTree::imports`].
///
/// The identity exists so the export table can name an import binding as the
/// source of an export (`export { X }` after `import { X } from 'spec'`)
/// without pretending it is a local declaration. A bare name would force every
/// consumer to re-search the import list by spelling and could not
/// distinguish the two bindings of `import { a as b, b as a }`; the index is
/// the same source-map device [`LocalId`] is for declarations, and it is
/// stable within one parse of a file (cross-revision identity stays
/// `(path, range)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImportId(u32);

impl ImportId {
    /// The id's position in the file's import list (source order).
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// The symbol spaces a declaration occupies (TypeScript-style meaning
/// spaces, ArkTS subset): a class is both a value and a type, an interface
/// only a type, a namespace only a namespace, an enum all three.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SymbolSpaces(u8);

impl SymbolSpaces {
    /// The value meaning (`new C()`, `f()`, `x`).
    pub const VALUE: SymbolSpaces = SymbolSpaces(1 << 0);
    /// The type meaning (`let x: C`, `extends C`).
    pub const TYPE: SymbolSpaces = SymbolSpaces(1 << 1);
    /// The namespace meaning (qualified member access `N.inner`).
    pub const NAMESPACE: SymbolSpaces = SymbolSpaces(1 << 2);

    /// The spaces a declaration kind occupies. Annotations (`@interface`)
    /// are type meanings (they name the decorator's contract); namespaces
    /// are also values (they compile to objects, so `function f` +
    /// `namespace f` merges); enums carry all three (their members are
    /// unqualified value names).
    pub const fn for_kind(kind: ItemKind) -> SymbolSpaces {
        match kind {
            ItemKind::Function | ItemKind::ArrowFunction => SymbolSpaces::VALUE,
            ItemKind::Const | ItemKind::Let | ItemKind::Var => SymbolSpaces::VALUE,
            ItemKind::Class | ItemKind::Struct => {
                SymbolSpaces(SymbolSpaces::VALUE.0 | SymbolSpaces::TYPE.0)
            }
            ItemKind::Interface | ItemKind::TypeAlias | ItemKind::Annotation => SymbolSpaces::TYPE,
            ItemKind::Enum => SymbolSpaces(SymbolSpaces::VALUE.0 | SymbolSpaces::TYPE.0)
                .with(SymbolSpaces::NAMESPACE),
            ItemKind::Namespace => {
                SymbolSpaces(SymbolSpaces::VALUE.0).with(SymbolSpaces::NAMESPACE)
            }
            _ => SymbolSpaces::EMPTY,
        }
    }

    const EMPTY: SymbolSpaces = SymbolSpaces(0);

    const fn with(self, other: SymbolSpaces) -> SymbolSpaces {
        SymbolSpaces(self.0 | other.0)
    }

    /// The spaces both sets hold: `self` narrowed to `other`'s meanings.
    ///
    /// The `type`-modified re-export is the caller that needs it — an importer
    /// of `export type { C }` sees only the class's type meaning — and it is the
    /// one place the bit arithmetic of a narrowing lives, so no consumer
    /// re-derives which space survives.
    pub const fn intersect(self, other: SymbolSpaces) -> SymbolSpaces {
        SymbolSpaces(self.0 & other.0)
    }

    pub const fn contains(self, other: SymbolSpaces) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether the two sets share at least one meaning.
    pub const fn intersects(self, other: SymbolSpaces) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// The bits this set holds, for an on-disk format that must round-trip it
    /// exactly.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// The set a byte names, or `None` when it holds a bit this schema does not
    /// define (a corrupt or newer file). The three defined bits are the whole
    /// vocabulary, so an unknown bit is a refusal rather than a silent drop.
    pub const fn from_bits(bits: u8) -> Option<SymbolSpaces> {
        if bits & !(SymbolSpaces::VALUE.0 | SymbolSpaces::TYPE.0 | SymbolSpaces::NAMESPACE.0) != 0 {
            return None;
        }
        Some(SymbolSpaces(bits))
    }

    /// Project the syntax layer's [`DeclarationSpaces`] classification onto
    /// this set: the typed views own "which spaces does this declaration kind
    /// occupy?", this module keeps its POD bit set for the
    /// ItemTree/DefMap contracts.
    pub fn of_typed(spaces: DeclarationSpaces) -> SymbolSpaces {
        let mut out = SymbolSpaces::EMPTY;
        if spaces.contains(DeclarationSpaces::VALUE) {
            out = out | SymbolSpaces::VALUE;
        }
        if spaces.contains(DeclarationSpaces::TYPE) {
            out = out | SymbolSpaces::TYPE;
        }
        if spaces.contains(DeclarationSpaces::NAMESPACE) {
            out = out | SymbolSpaces::NAMESPACE;
        }
        out
    }
}

impl std::ops::BitOr for SymbolSpaces {
    type Output = SymbolSpaces;

    fn bitor(self, other: SymbolSpaces) -> SymbolSpaces {
        SymbolSpaces(self.0 | other.0)
    }
}

/// One top-level declaration summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemEntry {
    pub id: LocalId,
    pub name: Option<String>,
    pub kind: ItemKind,
    /// The spaces this declaration occupies.
    pub spaces: SymbolSpaces,
    /// Full span, including `export` modifiers and decorators.
    pub range: TextRange,
    /// Span of the name token; empty at `range.start()` for nameless
    /// declarations (anonymous default exports).
    pub name_range: TextRange,
    /// Brace body span; `None` for declarations without a brace body.
    pub body_range: Option<TextRange>,
    /// Normalized signature text: the declaration's tokens before the body
    /// brace, joined with single spaces (whitespace-insensitive). `None`
    /// for nameless statement entries (`export default <expression>`),
    /// which have no signature of their own.
    pub signature: Option<String>,
}

impl ItemEntry {
    /// The declaration's signature span: from the item start to the brace
    /// body (the whole span without one). Bodies are not lowered.
    pub fn signature_range(&self) -> TextRange {
        match self.body_range {
            Some(body) => TextRange::new(self.range.start(), body.start()),
            None => self.range,
        }
    }
}

/// What an exported name resolves to in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportSource {
    /// A top-level declaration of this file.
    Local(LocalId),
    /// `export { X }` where `X` is an import binding of this file (an
    /// *import-forwarded* export), the shape every `@kit.*` barrel uses:
    ///
    /// ```ts
    /// import AbilityConstant from '@ohos.app.ability.AbilityConstant';
    /// export { AbilityConstant };
    /// ```
    ///
    /// The entry carries the binding's [`ImportId`], not a copy of its name or
    /// specifier, so resolution reaches the target through the *same*
    /// [`ImportBinding`] the in-file import resolution uses — one identity for
    /// the export table, the DefMap, the workspace index and navigation. It is
    /// deliberately not [`Local`](Self::Local): the name is bound by an import
    /// clause, not declared by this file, and a reader that treated it as a
    /// local declaration would look for an [`ItemEntry`] that does not exist.
    Import(ImportId),
    /// `export default <identifier>;` — the row's exported name is `default`,
    /// and it sources the declaration the identifier **references**:
    ///
    /// ```ts
    /// declare namespace AbilityConstant { … }
    /// export default AbilityConstant;
    /// ```
    ///
    /// This is the shape every `@ohos.*` declaration ends with, and resolution
    /// follows it to the declaration — that is what makes `definition` and
    /// `hover` reach `declare namespace AbilityConstant` instead of an empty
    /// span on the export line.
    ///
    /// It is a **reference edge, not a declaration of an exported name**: the
    /// module publishes `default`, never the identifier's spelling, so another
    /// file cannot import this module *as* `AbilityConstant`. It is still an
    /// export edge for **rename**: a default importer binds the referenced
    /// declaration (`import X from './lib'`), and this layer rewrites the
    /// importer's local spelling with the declaration, so
    /// `const x = 1; export default x;` needs the project table exactly as a
    /// `Local` row does.
    DefaultReference(LocalId),
    /// `export { name [as alias] } from 'spec'`.
    ReExport {
        specifier: String,
        imported: String,
        /// Span of the imported-name token inside the export list.
        imported_range: TextRange,
    },
    /// `export * as alias from 'spec'`: the target module under one name.
    Star {
        specifier: String,
        /// Span of the alias token.
        alias_range: TextRange,
    },
}

/// One keyed export-table entry: exported name → source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEntry {
    /// The name importers spell (`default` for `export default`).
    pub exported: String,
    /// Span of the token that spells [`exported`](Self::exported): the clause's
    /// alias token when one is written (`export { x as y }`, the
    /// import-forwarded `export { x as y }`), the imported/declared name token
    /// otherwise. It is the positional half of the exported name and is the
    /// token a rename of that name rewrites, so a consumer never has to
    /// re-search the clause text for it. Empty when the entry stands for no
    /// identifier (an anonymous `export default`).
    pub exported_range: TextRange,
    /// Span of the token that names the entry's source **in this file** — the
    /// clause's left-hand name of a local list (`export { x }` and
    /// `export { x as y }`, either spelling), the declaration's own name token
    /// of a modifier export (`export const x = 1`), and `None` for the shapes
    /// that write no such token: a re-export clause
    /// (`export { x as y } from './m'` — its left-hand name is another
    /// module's export, not a local binding), a whole-module alias
    /// (`export * as ns from './m'`) and the fixed `default` rows.
    ///
    /// [`exported_range`](Self::exported_range)'s `alias_range.unwrap_or(name_range)`
    /// collapses the two, and with it the fact that a clause without an `as`
    /// spells its published name **with the very token that names the local
    /// binding**. Carrying the second span is what keeps that fact available to
    /// a reader that must decide whether the local name is private
    /// ([`publishes_local_name`](Self::publishes_local_name)) instead of
    /// re-deriving it from the clause text.
    pub local_name_range: Option<TextRange>,
    pub source: ExportSource,
    /// Whether the entry was narrowed to its type meaning: by the clause's
    /// `type` modifier (`export type { X }`, `export type { X } from 'spec'`)
    /// or by the entry's own inline one (`export { type X }`,
    /// `export { type X } from 'spec'`).
    ///
    /// The clause header's modifier reaches every entry that clause produced,
    /// and an element's inline modifier reaches that element alone; the two
    /// compose into this one bit ([`export_entries`]), exactly as an import
    /// clause's header and an element's inline modifier compose into
    /// [`ImportBinding::space`]. An importer of such an entry sees only the
    /// declaration's **type** meaning: the value half of a class is not
    /// published, and a declaration with no type meaning at all (a `const`) is
    /// not published by the entry at all. The catalog is where that narrowing
    /// happens ([`crate::analysis::imports::catalog`]); carrying the bit here is
    /// what lets it tell a narrowed entry from an ordinary one without
    /// re-reading the source.
    pub type_only: bool,
}

impl ExportEntry {
    /// Whether this row publishes its source **under the very token that names
    /// it** — the clause spelled no `as`, so the local-name reference and the
    /// published name are one span (`R0-EXPORT-ALIAS-LOCAL-NAME`):
    ///
    /// ```text
    /// import { a as b } from './lib';
    /// export { b };          // publishes_local_name — `b` is both
    /// export { b as b };     // false — the published name has its own token
    /// export { b as ns };    // false — a container alias, `b` stays private
    /// ```
    ///
    /// The distinction is **semantic, not stylistic**: with no separate
    /// published-name token there is nothing a rename of the published name
    /// could rewrite without inventing an `as` clause, so the local name is
    /// not a private spelling of this file at all — it *is* the name importers
    /// bind, and every spelling of it has to move with the declaration. With
    /// an `as` token the published name has a span of its own and the local
    /// name keeps meaning only inside this file.
    ///
    /// Answered from the two spans, so no caller re-reads the clause text to
    /// decide it: the rows that write no local-name reference at all (a
    /// re-export clause, a whole-module alias, a fixed `default` row) answer
    /// `false` because they carry no [`local_name_range`](Self::local_name_range).
    pub fn publishes_local_name(&self) -> bool {
        self.local_name_range == Some(self.exported_range)
    }
}

/// A fallthrough star re-export (`export * from 'spec'`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarEntry {
    pub specifier: String,
    /// Whether the star was spelled with the clause's `type` modifier
    /// (`export type * from 'spec'`). Every name the star expands is narrowed
    /// to its type meaning, exactly as an [`ExportEntry::type_only`] entry is.
    pub type_only: bool,
}

/// The spaces a publishing clause leaves for a declaration occupying
/// `declared`: a clause spelled with the `type` modifier
/// ([`ExportEntry::type_only`], [`StarEntry::type_only`]) keeps only the
/// declaration's **type** meaning, an ordinary one keeps every meaning.
///
/// This is the one place the narrowing's bit arithmetic is decided. The import
/// catalog's own `narrow_re_export` builds its published entry on top of it
/// (additionally picking the emitted `ImportForm`), and every other reader that
/// has to ask *whether a row publishes anything* asks here with the
/// declaration's own [`ItemEntry::spaces`] instead of re-deriving the
/// intersection. Two answers follow from one call:
///
/// * `published_spaces(declared, type_only).is_empty()` — the row publishes the
///   declaration **nowhere**, so no reader may surface the name. That is the
///   `const` behind `export type { const }`, which no clause can legally
///   import;
/// * `.contains(SymbolSpaces::VALUE)` — the row publishes the declaration's
///   **value** meaning, which is what a value-reachability reader asks.
///
/// It deliberately says nothing about the *target* of a re-export chain: only
/// the clause's own modifier is local here, and a chain narrows hop by hop, so
/// the catalog applies the rule once per hop rather than this function
/// following a specifier.
pub(crate) const fn published_spaces(declared: SymbolSpaces, type_only: bool) -> SymbolSpaces {
    if type_only {
        declared.intersect(SymbolSpaces::TYPE)
    } else {
        declared
    }
}

/// One named entry of an import or export clause: the name the clause spells
/// and, when an `as` follows it, the local alias the entry binds or exports.
///
/// The two spans are distinct on purpose. A consumer that edits the *local*
/// name (rename, an import-clause completion's replacement range) wants
/// [`effective_range`](Self::effective_range); one that resolves the *remote*
/// export wants [`name_range`](Self::name_range). Collapsing them is what makes
/// `import { Remote as Local }` resolve the wrong end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClauseName {
    /// The name token's text, as spelled before any `as`.
    pub name: String,
    /// Span of the name token.
    pub name_range: TextRange,
    /// The alias token's text, when the entry spells `name as alias`.
    pub alias: Option<String>,
    /// Span of the alias token; present exactly when [`alias`](Self::alias) is.
    pub alias_range: Option<TextRange>,
    /// Whether this one entry carried the inline `type` modifier
    /// (`export { type X }`), which narrows *this* entry alone — the export
    /// spelling of [`ImportBinding::space`]. The clause-level
    /// [`ExportClause::type_only`] narrows every entry; the two are separate
    /// bits so [`export_entries`] can compose them without losing which entry
    /// asked.
    pub type_only: bool,
}

impl ClauseName {
    /// The name a consumer sees for this entry: the alias when one is
    /// spelled, the name itself otherwise.
    pub fn effective(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }

    /// The span of the whole `name as alias` entry: from the name token to
    /// the end of whichever token spells the entry's last word.
    pub fn entry_range(&self) -> TextRange {
        TextRange::new(
            self.name_range.start(),
            self.alias_range.unwrap_or(self.name_range).end(),
        )
    }
}

/// The clause-level record of one `import` declaration: its specifier, the
/// clause spans a position-based consumer edits, and the bindings the clause
/// produced (the same list [`ItemTree::imports`] carries for this clause).
///
/// This is the range contract the import completion contexts read instead of
/// re-lexing the source or searching for a quote character: `specifier_range`
/// is the string token's own span (quotes included), and `brace_range` is the
/// `{ … }` span a named clause occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportClause {
    /// The specifier string with its quotes stripped; empty when the clause
    /// spells none (a malformed clause the parser still read bindings from).
    pub specifier: String,
    /// Span of the specifier's string token, quotes included; `None` when the
    /// clause spells no specifier.
    pub specifier_range: Option<TextRange>,
    /// The `{ … }` span of a named clause; `None` for a default, namespace or
    /// side-effect clause.
    pub brace_range: Option<TextRange>,
    /// Span of the default binding token (`import X from …`), when present.
    pub default_binding_range: Option<TextRange>,
    /// Span of the namespace alias token (`import * as ns from …`), when
    /// present.
    pub namespace_binding_range: Option<TextRange>,
    /// Whether the clause carried the `type` modifier (`import type …`), which
    /// narrows every binding it produced to type space.
    pub type_only: bool,
    /// The bindings this clause produced, in source order: the same list
    /// [`ItemTree::imports`] holds for it.
    pub bindings: Vec<ImportBinding>,
}

/// The clause-level record of one `export … from` declaration: its specifier,
/// its clause spans, and the named entries it re-exports.
///
/// Only clauses that spell a specifier are recorded (see
/// [`ItemTree::export_clauses`]): a local `export { A }` list is an export-table
/// entry, not a re-export, and nothing about it is positional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportClause {
    /// The specifier string with its quotes stripped; empty for a local
    /// `export { … }` list, which re-exports nothing.
    pub specifier: String,
    /// Span of the specifier's string token, quotes included; `None` for a
    /// local list.
    pub specifier_range: Option<TextRange>,
    /// The `{ … }` span of a named re-export list; `None` for `export * …`.
    pub brace_range: Option<TextRange>,
    /// Whether the clause carried the `type` modifier (`export type …`).
    pub type_only: bool,
    /// `export * as alias from '…'`: the alias entry the clause publishes.
    pub star_alias: Option<ClauseName>,
    /// `export * from '…'` without an alias: a fallthrough star re-export.
    pub star: bool,
    /// The named entries of `export { … } from '…'`, in source order.
    pub names: Vec<ClauseName>,
}

/// What an import binding pulls from the target module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedName {
    /// `import name from 'spec'`: the module's default export.
    Default,
    /// `import { name [as alias] } from 'spec'`.
    Named {
        name: String,
        /// Span of the imported-name token; differs from the alias token
        /// exactly when an `as` alias is present.
        name_range: TextRange,
    },
    /// `import * as ns from 'spec'`: the whole target module.
    Namespace,
}

/// One imported binding: `binding` is bound in this file to the exported
/// name `imported` of `specifier`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportBinding {
    /// The local alias bound by this import.
    pub binding: String,
    /// Span of the alias token.
    pub binding_range: TextRange,
    pub imported: ImportedName,
    /// The module specifier string (quotes stripped).
    pub specifier: String,
    /// The space this binding occupies — the space a lookup for the name has
    /// to be in to see it ([`clause_space`]).
    ///
    /// An **ordinary** clause (`import X from …`, `import { A as B } from …`,
    /// `import * as ns from …`) binds `VALUE | TYPE`: the clause's syntax does
    /// not say whether the target export is a value, a type, or both, and both
    /// a value position and a type position may name it — the same dual-space
    /// treatment [`crate::analysis::symbol::SymbolKind::accepts`] gives an
    /// import binding.
    ///
    /// A **`type`-modified** clause (`import type X from …`,
    /// `import type { A } from …`, `import type * as ns from …`) binds
    /// **`TYPE` only**, and so does an **inline `type` modifier** on one named
    /// element (`import { type A, B } from …` → `A` is `TYPE` only, `B` keeps
    /// `VALUE | TYPE`). The reference rejects a value use of such a name
    /// (r551/r578, TS 2693 for a default/named binding and TS 1361 for a
    /// namespace: `'X' only refers to a type, but is being used as a value
    /// here`), so a consumer that resolves value-space names must not see this
    /// binding. [`ImportBinding::introduces_value`] is the one predicate for
    /// that question; the value half of inference
    /// ([`crate::analysis::sdk_types`]) and the type diagnostics stage's
    /// value-use rule both read it rather than re-deriving the spaces.
    ///
    /// A clause's header (`importClause.isTypeOnly` in the reference) narrows
    /// every binding it produced, and an element's inline modifier narrows that
    /// element alone — the two narrowings compose into the one field. It used
    /// to be reachable only through a `ItemTree::import_space(index)` accessor
    /// over a second `Vec` kept index-aligned with [`ItemTree::imports`] by a
    /// `resize` at each clause — an invariant between two lists that nothing
    /// enforced, where one push without its matching resize silently shifts
    /// every later binding onto its neighbour's space. On the binding, that
    /// failure mode does not exist: there is one list, and each element carries
    /// its own space.
    pub space: SymbolSpaces,
}

impl ImportBinding {
    /// Whether this binding introduces a **value** meaning: `true` for an
    /// ordinary binding, `false` for a type-only one (a `type`-modified clause
    /// or an inline `type` element). This is the one shared answer to "may a
    /// value position see this name?", so the value half of inference and the
    /// type diagnostics stage cannot disagree about it.
    pub const fn introduces_value(&self) -> bool {
        self.space.contains(SymbolSpaces::VALUE)
    }

    /// Whether the alias token also spells the imported name (no `as`).
    /// Namespace imports always alias: they bind no exported name.
    pub fn is_aliased(&self) -> bool {
        match &self.imported {
            ImportedName::Named { name, .. } => *name != self.binding,
            ImportedName::Default | ImportedName::Namespace => false,
        }
    }

    /// The span of the token that spells the imported name inside the
    /// clause: the alias token itself when unaliased (it serves both roles),
    /// the imported-name token otherwise.
    pub fn imported_name_range(&self) -> TextRange {
        match &self.imported {
            ImportedName::Named { name_range, .. } => *name_range,
            ImportedName::Default | ImportedName::Namespace => self.binding_range,
        }
    }
}

/// The per-file ItemTree: top-level declarations plus the module's export
/// table, star re-exports, and import bindings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ItemTree {
    /// Every static ETS package declaration's span, including a duplicate or
    /// namespace-nested header that supplies no package identity. Header
    /// tokens spell no symbol, so the resolution and occurrence layers consult
    /// this list (not only [`Self::package`]'s first header).
    pub package_headers: Vec<TextRange>,
    /// The file's top-level static ETS package header, when it wrote one.
    ///
    /// A package declaration is module identity rather than a binding: it
    /// takes no [`ItemEntry`] and no export-table row. It is recorded here
    /// because package scope is a cross-file visibility rule
    /// ([`crate::analysis::static_ets`]): every module of one package sees
    /// every top-level declaration of the others, exported or not.
    pub package: Option<PackageIdentity>,
    pub items: Vec<ItemEntry>,
    pub exports: Vec<ExportEntry>,
    pub stars: Vec<StarEntry>,
    /// Every import binding of the file, each carrying the space its clause
    /// occupies ([`ImportBinding::space`]).
    pub imports: Vec<ImportBinding>,
    /// The clause-level records of the file's `import` declarations, in source
    /// order: each carries the specifier's own span and the clause spans a
    /// position-based consumer (import completion, the auto-import planner)
    /// reads instead of re-deriving them from the text.
    pub import_clauses: Vec<ImportClause>,
    /// The clause-level records of the file's `export … from` declarations, in
    /// source order. A local `export { … }` list with no specifier is not
    /// recorded: it is an export-table entry, and no consumer edits its spans.
    pub export_clauses: Vec<ExportClause>,
    /// The identifier a module-level `export = <identifier>` names, with its
    /// span. `export =` is CommonJS's default-export assignment
    /// (the dayjs declaration shape): lowering records no export-table row for
    /// it, so the module graph resolves a **default** import through this
    /// binding when no `default` row exists.
    pub export_assignment: Option<(String, TextRange)>,
    /// The file's same-name top-level `function` overload groups, in first
    /// appearance order. Each group lists its **bodyless** signatures'
    /// [`LocalId`]s in source order (the overload ordinal), read from the typed
    /// `FunctionDecl`/`OverloadGroup` views. A name whose
    /// group has no bodyless signature — a duplicate implementation pair — has
    /// no entry: that is the historical "no overload group" answer.
    pub function_overload_groups: Vec<FunctionOverloadGroup>,
}

/// The package a static ETS module declares (`package a.b;`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageIdentity {
    /// The dotted name exactly as written (`a.b`).
    pub name: String,
    /// The dotted run's span, from the first identifier through the last.
    pub name_range: TextRange,
}

/// One same-name module-level `function` overload group.
///
/// The group is an index over the file's own [`ItemEntry`] table, not a second
/// tree: it holds only the entry ids and their source order. A name merged with
/// a *value* declaration of another kind (`namespace f` + `function f`) is not
/// recorded, matching the selection rule (`analysis::infer`), which only forms
/// a group from the value-space function declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionOverloadGroup {
    /// The written name every declaration of the group shares.
    pub name: String,
    /// The bodyless declarations' ids, in source order (the overload ordinal).
    pub signatures: Vec<LocalId>,
}

impl ItemTree {
    /// Lower the parsed file's CST into an ItemTree.
    pub fn lower(parsed: &ParseOutput) -> ItemTree {
        ItemTree::lower_inner(parsed, None)
    }

    /// [`lower`](Self::lower) as one counted execution of
    /// [`QueryKind::ItemTree`]: the snapshot-driven paths (the module-graph
    /// load and the body lowering) go through this form, so the counter
    /// reports the lowering that actually ran.
    ///
    /// Recording is advisory measurement state and cannot change the tree
    /// (see [`crate::analysis::query`]).
    pub fn lower_counted(parsed: &ParseOutput, counters: &QueryCounters) -> ItemTree {
        ItemTree::lower_inner(parsed, Some(counters))
    }

    fn lower_inner(parsed: &ParseOutput, counters: Option<&QueryCounters>) -> ItemTree {
        if let Some(counters) = counters {
            counters.record_execution(QueryKind::ItemTree);
        }
        let mut lowering = Lowering::default();
        lowering.tree.package_headers = package_header_ranges(&parsed.module.items);
        lowering.root(&parsed.green);
        lowering.clauses(&parsed.green);
        lowering.finish();
        lowering.tree
    }

    /// The first (source order) top-level entry named `name`.
    pub fn find_by_name(&self, name: &str) -> Option<&ItemEntry> {
        self.items
            .iter()
            .find(|item| item.name.as_deref() == Some(name))
    }

    /// The bodyless `function` signatures of the module-level overload group
    /// `name` names, in source order (their [`LocalId`]s). `None` when the name
    /// is not a same-scope function overload group — the common case, and the
    /// reason an ordinary call keeps its historical path.
    pub fn function_overload_group(&self, name: &str) -> Option<&[LocalId]> {
        self.function_overload_groups
            .iter()
            .find(|group| group.name == name)
            .map(|group| group.signatures.as_slice())
    }

    /// The entry with `id` (source map, forward direction).
    pub fn get(&self, id: LocalId) -> Option<&ItemEntry> {
        self.items.get(id.0 as usize)
    }

    /// The import binding with `id` (source map, forward direction).
    pub fn import(&self, id: ImportId) -> Option<&ImportBinding> {
        self.imports.get(id.index())
    }

    /// The import binding `name` introduces, or `None` when the file has no
    /// clause binding it. The last clause that binds a name wins, matching the
    /// last-wins map the clause pass resolves exports against
    /// ([`Lowering::clauses`]); a duplicate binding is the binder's report, not
    /// this lookup's.
    ///
    /// This is the one name → binding lookup for consumers that have to ask
    /// what space a name was introduced in — the value half of inference
    /// ([`crate::analysis::sdk_types`]) and the value-use rule of the type
    /// diagnostics stage — so no consumer re-walks the clause tables or
    /// re-derives the inline/`type`-modified clause reading.
    pub fn import_binding(&self, name: &str) -> Option<&ImportBinding> {
        self.imports
            .iter()
            .rev()
            .find(|binding| binding.binding == name)
    }

    /// The entry whose name token spans `name_range` (source map, reverse
    /// direction). The green tree carries no node pointers, so ranges are
    /// the syntax pointers of this layer.
    pub fn item_at_name(&self, name_range: TextRange) -> Option<&ItemEntry> {
        self.items.iter().find(|item| item.name_range == name_range)
    }

    /// The entry whose full span contains `range` (source map, reverse
    /// direction, first match in source order).
    pub fn item_containing(&self, range: TextRange) -> Option<&ItemEntry> {
        self.items
            .iter()
            .find(|item| item.range.contains_range(range))
    }

    /// The names a local declaration id is exported under.
    pub fn exported_names(&self, id: LocalId) -> Vec<&str> {
        self.exports
            .iter()
            .filter(|entry| matches!(entry.source, ExportSource::Local(source) if source == id))
            .map(|entry| entry.exported.as_str())
            .collect()
    }

    /// The span-free content summary of this tree: kinds, names, spaces,
    /// normalized signature texts, and the import/export tables. Two trees
    /// with equal summaries have the same module-level semantics, so a body
    /// edit (which only shifts spans) keeps the summary stable — the diff
    /// key for the N4 incremental ItemTree query.
    pub fn summary(&self) -> ItemTreeSummary {
        ItemTreeSummary {
            package: self.package.as_ref().map(|package| package.name.clone()),
            items: self
                .items
                .iter()
                .map(|item| ItemSummary {
                    kind: item.kind,
                    name: item.name.clone(),
                    spaces: item.spaces,
                    signature: item.signature.clone(),
                })
                .collect(),
            exports: self
                .exports
                .iter()
                .map(|entry| SummaryExport {
                    exported: entry.exported.clone(),
                    source: match &entry.source {
                        ExportSource::Local(_) => SummarySource::Local,
                        // Distinct from `Local`: the two rows resolve the same
                        // way but mean different things to rename
                        // reachability, and a summary is a cache key — two
                        // files that differ only here must not compare equal.
                        ExportSource::DefaultReference(_) => SummarySource::DefaultReference,
                        // The id is an index into the `imports` list this same
                        // summary carries, so two summaries that agree on the
                        // id agree on the binding it names.
                        ExportSource::Import(id) => SummarySource::Import(*id),
                        ExportSource::ReExport {
                            specifier,
                            imported,
                            ..
                        } => SummarySource::ReExport {
                            specifier: specifier.clone(),
                            imported: imported.clone(),
                        },
                        ExportSource::Star { specifier, .. } => SummarySource::Star {
                            specifier: specifier.clone(),
                        },
                    },
                })
                .collect(),
            stars: self
                .stars
                .iter()
                .map(|star| star.specifier.clone())
                .collect(),
            export_assignment: self
                .export_assignment
                .as_ref()
                .map(|(name, _)| name.clone()),
            overload_groups: self
                .function_overload_groups
                .iter()
                .map(|group| SummaryOverloadGroup {
                    name: group.name.clone(),
                    signatures: group.signatures.clone(),
                })
                .collect(),
            imports: self
                .imports
                .iter()
                .map(|binding| SummaryImport {
                    binding: binding.binding.clone(),
                    imported: match &binding.imported {
                        ImportedName::Default => SummaryImported::Default,
                        ImportedName::Named { name, .. } => SummaryImported::Named(name.clone()),
                        ImportedName::Namespace => SummaryImported::Namespace,
                    },
                    specifier: binding.specifier.clone(),
                    // The modifier is module-level semantics (`import type X`
                    // rejects a value use of `X`), so it participates in the
                    // N4 diff key. It is the binding's own field now, so the
                    // summary cannot disagree with the binding about it.
                    space: binding.space,
                })
                .collect(),
        }
    }

    /// The module's **declaration surface** as one digest.
    ///
    /// This is [`surface_digest`](Self::surface_digest) over the tree itself:
    /// the same span-free content summary, the same fields, one pass.
    pub fn surface_digest(&self) -> u64 {
        self.summary().content_digest()
    }
}

impl ItemTreeSummary {
    /// A deterministic digest of the summary's content.
    ///
    /// The digest covers exactly the fields the summary carries — declaration
    /// kinds, names, spaces and normalized signature texts, the import and
    /// export tables, star exports, the `export =` binding and the same-name
    /// overload groups (by `LocalId`, which a body edit does not reorder) — and
    /// **no span**. Two generations of one file that differ only in a body therefore
    /// share a digest, while any change to a declaration head, signature,
    /// import or export moves it. That property is what lets an inference
    /// answer survive a text edit that leaves the public surface alone; see
    /// [`crate::analysis::inference_memo`].
    pub fn content_digest(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // Package identity changes which declarations another module sees, so
        // it is surface, not a span: moving a header moves the digest.
        self.package.hash(&mut hasher);
        for item in &self.items {
            // `ItemKind` is a fieldless enum, so its discriminant is a faithful
            // one-word encoding of the kind.
            (item.kind as u8).hash(&mut hasher);
            item.name.hash(&mut hasher);
            item.spaces.hash(&mut hasher);
            item.signature.hash(&mut hasher);
        }
        for export in &self.exports {
            export.exported.hash(&mut hasher);
            match &export.source {
                SummarySource::Local => 0u8.hash(&mut hasher),
                SummarySource::DefaultReference => 1u8.hash(&mut hasher),
                SummarySource::Import(id) => {
                    2u8.hash(&mut hasher);
                    id.index().hash(&mut hasher);
                }
                SummarySource::ReExport {
                    specifier,
                    imported,
                } => {
                    3u8.hash(&mut hasher);
                    specifier.hash(&mut hasher);
                    imported.hash(&mut hasher);
                }
                SummarySource::Star { specifier } => {
                    4u8.hash(&mut hasher);
                    specifier.hash(&mut hasher);
                }
            }
        }
        for star in &self.stars {
            star.hash(&mut hasher);
        }
        for import in &self.imports {
            import.binding.hash(&mut hasher);
            match &import.imported {
                SummaryImported::Default => 0u8.hash(&mut hasher),
                SummaryImported::Named(name) => {
                    1u8.hash(&mut hasher);
                    name.hash(&mut hasher);
                }
                SummaryImported::Namespace => 2u8.hash(&mut hasher),
            }
            import.specifier.hash(&mut hasher);
            import.space.hash(&mut hasher);
        }
        self.export_assignment.hash(&mut hasher);
        for group in &self.overload_groups {
            group.name.hash(&mut hasher);
            for signature in &group.signatures {
                signature.index().hash(&mut hasher);
            }
        }
        hasher.finish()
    }
}

/// The span-free content summary ([`ItemTree::summary`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemTreeSummary {
    /// The static ETS package header's dotted name, when the file has one.
    package: Option<String>,
    items: Vec<ItemSummary>,
    exports: Vec<SummaryExport>,
    stars: Vec<String>,
    imports: Vec<SummaryImport>,
    /// The `export = <identifier>` binding, when the module has one.
    export_assignment: Option<String>,
    /// The same-name function overload groups: name plus the bodyless
    /// signatures' ids, in source order.
    overload_groups: Vec<SummaryOverloadGroup>,
}

/// One overload group in the content summary. The ids are [`LocalId`]s into the
/// same tree the summary describes, so a body edit (which shifts spans but not
/// declaration order) keeps them stable.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SummaryOverloadGroup {
    name: String,
    signatures: Vec<LocalId>,
}

/// One declaration in the content summary.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ItemSummary {
    kind: ItemKind,
    name: Option<String>,
    spaces: SymbolSpaces,
    signature: Option<String>,
}

/// An export source in the content summary (`LocalId`s stay comparable:
/// body edits do not reorder declarations).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SummarySource {
    Local,
    /// `export default <identifier>;`: resolves to the same declaration a
    /// `Local` row would, but is not a name-based export edge.
    DefaultReference,
    /// The index names an element of the summary's own `imports` list.
    Import(ImportId),
    ReExport {
        specifier: String,
        imported: String,
    },
    Star {
        specifier: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SummaryExport {
    exported: String,
    source: SummarySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SummaryImported {
    Default,
    Named(String),
    Namespace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SummaryImport {
    binding: String,
    imported: SummaryImported,
    specifier: String,
    /// The clause's space ([`ImportBinding::space`]): `TYPE` for a
    /// `type`-modified clause, `VALUE | TYPE` otherwise.
    space: SymbolSpaces,
}

// ------------------------------------------------------------- lowering

/// One declaration head the lowering is about to attach: either a typed
/// container view's projection or the legacy token reading of a family batch C
/// still owns.
struct DeclarationHead {
    range: TextRange,
    kind: ItemKind,
    /// The syntax layer's space classification for the declaration kind,
    /// projected to [`SymbolSpaces`].
    spaces: SymbolSpaces,
    is_export: bool,
    is_default: bool,
    body: Option<TextRange>,
    signature: Option<String>,
    declarators: Vec<(Option<String>, TextRange, TextRange)>,
    /// The typed view of a `function` declaration, when this head is one: the
    /// lowering keeps it to build the file's same-name overload groups from
    /// the typed signature/implementation split.
    overload: Option<TypedFunctionDecl>,
}

/// CST-driven ItemTree lowering: walks the green tree with a running byte
/// cursor, so every recorded range is exact without re-lexing the source.
#[derive(Default)]
struct Lowering {
    tree: ItemTree,
    by_name: HashMap<String, LocalId>,
    /// `export default <identifier>;` statements, as `(identifier, export row)`:
    /// pass 1 cannot resolve the name (the declaration and import tables are
    /// pass 2's), so pass 3 re-points the row at whichever table binds it.
    default_identifier_rows: Vec<(String, usize)>,
    /// The file's top-level `function` declarations, with the entry id each
    /// lowering produced. The typed
    /// [`OverloadGroup`](crate::syntax::typed_ast::declarations::OverloadGroup)
    /// view groups them by name after pass 1.
    function_decls: Vec<(LocalId, TypedFunctionDecl)>,
}

impl Lowering {
    /// Pass 1: the declaration entries (import/export clause nodes are
    /// skipped; pass 2 builds their tables).
    ///
    /// The anonymous `export default <expression>;` statements are read once,
    /// up front, through [`SourceFile::anonymous_default_exports`]: the parser
    /// drops the item wrapper around the expression statement, so its
    /// `export`/`default` prefix is not part of the node and a typed view is
    /// the only structural reader of the pair.
    fn root(&mut self, root: &GreenNode) {
        let default_exports: HashMap<TextPosition, AnonymousDefaultExport> = SourceFile::cast(root)
            .map(|file| file.anonymous_default_exports())
            .unwrap_or_default()
            .into_iter()
            .map(|view| (view.statement().range().start(), view))
            .collect();
        let mut offset = TextPosition::default();
        for child in root.children() {
            let start = offset;
            offset += child.text_len();
            match child {
                GreenElement::Token(_) => {}
                GreenElement::Node(node) => {
                    let range = TextRange::new(start, offset);
                    match node.kind() {
                        SyntaxKind::ImportDeclaration | SyntaxKind::ExportDeclaration => {}
                        // A package header is module identity, not a
                        // declaration: no item and no export-table row. The
                        // first top-level header wins; a duplicate is not a
                        // second identity here.
                        SyntaxKind::PackageDeclaration => {
                            if self.tree.package.is_none() {
                                self.tree.package = package_identity(&node, range);
                            }
                        }
                        // `export = <expression>` declares no name and is not
                        // an anonymous default export either: it is the
                        // CommonJS `export =` shape (the reference's
                        // `ExportAssignment`), rejected later by the ESNext
                        // checker with TS 1203, so lowering records no entry
                        // and no export-table row.
                        SyntaxKind::ExportAssignment => {
                            // `export = <identifier>` names a binding without
                            // adding an export-table row; record it so a
                            // default import can resolve to that declaration.
                            self.tree.export_assignment =
                                export_assignment_identifier(&node, range);
                        }
                        _ => match default_exports.get(&start) {
                            Some(view) => self.anonymous_default_export(view),
                            None => self.top_node(&node, range),
                        },
                    }
                }
            }
        }
    }

    /// A nameless `export default <expression>;` entry: the historical outline
    /// contract records the statement when the expression is not a lone
    /// identifier, and pass 3 re-points an identifier row at the declaration it
    /// names.
    fn anonymous_default_export(&mut self, view: &AnonymousDefaultExport) {
        let range = view.range();
        self.push_nameless(range.start(), range.end(), ItemKind::Statement);
        if let Some(identifier) = view.identifier() {
            let row = self.tree.exports.len() - 1;
            self.default_identifier_rows
                .push((identifier.text().to_string(), row));
        }
    }

    /// Pass 2: the import/export clause tables, built after every
    /// declaration is known, so an `export { x }` list may reference a
    /// declaration that appears later in the file (the N1 pass structure).
    ///
    /// The pass itself runs in two sub-passes — every import clause first,
    /// then every export clause — because `export { X }` may name an import
    /// binding, and the languages puts no order between the two clauses:
    /// `export { X }; import { X } from 'spec';` is legal, and a single
    /// source-order walk would have to guess. Collecting the bindings first
    /// (with the name → [`ImportId`] map the export sub-pass resolves
    /// against) removes the order dependence entirely.
    fn clauses(&mut self, root: &GreenNode) {
        // Sub-pass 1: import bindings, in source order. The map is
        // last-wins, matching [`Lowering::by_name`]'s treatment of duplicate
        // declarations; a duplicate binding is a binder-reported error, and
        // either choice resolves to a real binding of the file.
        let mut by_import: HashMap<String, ImportId> = HashMap::new();
        let mut offset = TextPosition::default();
        for child in root.children() {
            let start = offset;
            offset += child.text_len();
            if let GreenElement::Node(node) = child
                && node.kind() == SyntaxKind::ImportDeclaration
            {
                // One list: every binding this clause produced carries
                // the clause's space, so there is no second list to
                // keep aligned with this one.
                let Some(clause) = import_clause(&node, start) else {
                    continue;
                };
                let base = self.tree.imports.len();
                for (offset, binding) in clause.bindings.iter().enumerate() {
                    let id = ImportId(u32::try_from(base + offset).expect("import count fits u32"));
                    by_import.insert(binding.binding.clone(), id);
                }
                self.tree.imports.extend(clause.bindings.iter().cloned());
                self.tree.import_clauses.push(clause);
            }
        }
        // Sub-pass 2: the export table.
        let mut offset = TextPosition::default();
        for child in root.children() {
            let start = offset;
            offset += child.text_len();
            if let GreenElement::Node(node) = child
                && node.kind() == SyntaxKind::ExportDeclaration
            {
                let (exports, stars) = export_entries(&node, start, &self.by_name, &by_import);
                self.tree.exports.extend(exports);
                self.tree.stars.extend(stars);
                // Only a clause that re-exports spells a specifier; a local
                // `export { … }` list is an export-table row and nothing about
                // it is positional.
                if let Some(clause) = export_clause(&node, start)
                    && clause.specifier_range.is_some()
                {
                    self.tree.export_clauses.push(clause);
                }
            }
        }
        // Sub-pass 3: `export default <identifier>;`. Pass 1 recorded the
        // statement as a nameless default row, because at that point neither
        // table existed. The identifier is not a new binding: it names a
        // declaration of this file (`declare namespace AbilityConstant { … }
        // export default AbilityConstant;`, the shape every `@ohos.*`
        // declaration uses) or one of its import bindings, exactly like
        // `export { X as default }`. Pointing the row at that binding is what
        // makes `default` resolve to the declaration instead of to an empty
        // span on the export line. The nameless row stays when the identifier
        // names neither (a hoisted declaration the walk has not seen, an
        // unknown name): the historical fallback, never a wrong declaration.
        for (name, row) in std::mem::take(&mut self.default_identifier_rows) {
            // The declaration the identifier names, if this file declares it. A
            // `Local` row is a name-based export edge; this one is a
            // **reference** edge (see [`ExportSource::DefaultReference`]): it
            // makes `default` resolve to the declaration without claiming the
            // declaration's spelling is importable.
            let local = self.by_name.get(&name).copied();
            let source = match (local, by_import.get(&name)) {
                (Some(id), _) => ExportSource::DefaultReference(id),
                (None, Some(id)) => ExportSource::Import(*id),
                (None, None) => continue,
            };
            if let Some(entry) = self.tree.exports.get_mut(row) {
                entry.source = source;
            }
        }
    }

    /// Pass 3: the same-name function overload groups, from the typed
    /// [`OverloadGroup`](crate::syntax::typed_ast::declarations::OverloadGroup)
    /// view over the declarations pass 1 collected.
    ///
    /// A group is recorded only when it has a bodyless signature, which is the
    /// selection rule (an implementation is never a candidate); a name merged
    /// with a value-space declaration of another kind is skipped, matching the
    /// DefMap value-space lookup the selection used before.
    fn finish(&mut self) {
        if self.function_decls.is_empty() {
            return;
        }
        let declarations: Vec<TypedFunctionDecl> = self
            .function_decls
            .iter()
            .map(|(_, declaration)| declaration.clone())
            .collect();
        let mut groups = Vec::new();
        for group in overload_groups(&declarations) {
            let signatures: Vec<LocalId> = group
                .signatures()
                .filter_map(|declaration| {
                    self.function_decls
                        .iter()
                        .find(|(_, candidate)| candidate.name_range() == declaration.name_range())
                        .map(|(id, _)| *id)
                })
                .collect();
            if signatures.is_empty() {
                continue;
            }
            let conflicts = self.tree.items.iter().any(|item| {
                item.name.as_deref() == Some(group.name())
                    && item.kind != ItemKind::Function
                    && item.spaces.contains(SymbolSpaces::VALUE)
            });
            if conflicts {
                continue;
            }
            groups.push(FunctionOverloadGroup {
                name: group.name().to_string(),
                signatures,
            });
        }
        self.tree.function_overload_groups = groups;
    }

    fn top_node(&mut self, node: &GreenNode, range: TextRange) {
        match node.kind() {
            SyntaxKind::FunctionDeclaration
            | SyntaxKind::VariableDeclaration
            | SyntaxKind::ClassDeclaration
            | SyntaxKind::StructDeclaration
            | SyntaxKind::InterfaceDeclaration
            | SyntaxKind::AnnotationDeclaration
            | SyntaxKind::EnumDeclaration
            | SyntaxKind::TypeAliasDeclaration
            | SyntaxKind::NamespaceDeclaration => self.declaration(node, range),
            _ => {}
        }
    }

    fn declaration(&mut self, node: &GreenNode, range: TextRange) {
        // A top-level function's head, body split, export modifiers and name
        // are read through the typed `FunctionDecl` view; its `has_body` split
        // is the overload signature/implementation fact.
        if let Some(decl) = TypedFunctionDecl::cast(NodeRef::new(node, range.start())) {
            let head = DeclarationHead {
                range,
                kind: ItemKind::Function,
                spaces: SymbolSpaces::of_typed(decl.spaces()),
                is_export: decl.is_exported(),
                is_default: decl.is_default(),
                body: decl.body_range(),
                signature: Some(decl.signature_text()),
                declarators: vec![(
                    decl.name().map(|name| name.text().to_string()),
                    decl.name_range(),
                    range,
                )],
                overload: Some(decl),
            };
            self.push_declaration(head);
            return;
        }
        // Struct/class/interface headers are one flat token run in the CST.
        // Their head, body split, export modifiers and name are read through
        // the typed declaration views; the remaining families go through
        // `ModuleDecl` below. The legacy token walk is kept as the defensive
        // path for a node the views refuse — with kind-based casts that is only
        // a `FunctionDeclaration` without its `function` keyword, which cannot
        // appear at module level — so no lowered field can silently disappear
        // if a future parser change produces such a node.
        let head = if let Some(decl) = TypedContainerDecl::cast(NodeRef::new(node, range.start())) {
            let kind = match decl.kind() {
                SyntaxKind::ClassDeclaration => ItemKind::Class,
                SyntaxKind::StructDeclaration => ItemKind::Struct,
                SyntaxKind::InterfaceDeclaration => ItemKind::Interface,
                _ => unreachable!("ContainerDecl only casts the three families"),
            };
            DeclarationHead {
                range,
                kind,
                spaces: SymbolSpaces::of_typed(decl.spaces()),
                is_export: decl.is_exported(),
                is_default: decl.is_default(),
                body: decl.body_range(),
                signature: Some(decl.signature_text()),
                declarators: vec![
                    decl.name()
                        .map(|name| (Some(name.text().to_string()), name.range(), range))
                        .unwrap_or((None, TextRange::empty(range.start()), range)),
                ],
                overload: None,
            }
        } else if let Some(decl) = TypedModuleDecl::cast(NodeRef::new(node, range.start())) {
            // The remaining declaration families (`const`/`let`/`var`, `enum`,
            // `namespace`/`module`, `type`, `@interface`) are read through the
            // typed view: name(s), export/default modifiers, body span and
            // signature text come from the node's own token run, exactly as the
            // legacy walk below read them (the oracle test compares field by
            // field). A variable statement keeps one entry per declarator.
            let kind = module_decl_item_kind(&decl);
            let declarators = match decl.kind() {
                ModuleDeclKind::Variable => decl
                    .declarators()
                    .into_iter()
                    .map(|declarator| {
                        (
                            declarator.name().map(|name| name.text().to_string()),
                            declarator.name_range(),
                            declarator.range(),
                        )
                    })
                    .collect(),
                _ => vec![(
                    decl.name().map(|name| name.text().to_string()),
                    decl.name_range(),
                    range,
                )],
            };
            DeclarationHead {
                range,
                kind,
                spaces: SymbolSpaces::of_typed(decl.spaces()),
                is_export: decl.is_exported(),
                is_default: decl.is_default(),
                body: decl.body_range(),
                signature: Some(decl.signature_text()),
                declarators,
                overload: None,
            }
        } else {
            let tokens = significant_tokens(node, range.start());
            let kind = entry_kind(node.kind(), &tokens);
            let body = body_kind(node.kind()).and_then(|_| body_range(node, range.start()));
            // A multi-declarator statement flattens to one entry per declarator
            // (`export const a = 1, b = 2` exports both names).
            let declarators: Vec<(Option<String>, TextRange, TextRange)> = match node.kind() {
                SyntaxKind::VariableDeclaration => variable_declarators(node, range.start()),
                _ => vec![
                    declaration_name(node, range.start())
                        .map(|(name, name_range)| (Some(name), name_range, range))
                        .unwrap_or((None, TextRange::empty(range.start()), range)),
                ],
            };
            DeclarationHead {
                range,
                kind,
                spaces: SymbolSpaces::of_typed(DeclarationSpaces::for_kind(node.kind())),
                is_export: is_exported(&tokens, node.kind()),
                is_default: is_default_export(&tokens, node.kind()),
                body,
                signature: Some(signature_text(&tokens, body)),
                declarators,
                overload: None,
            }
        };
        self.push_declaration(head);
    }

    /// Attach one lowered declaration (and its export rows) to the tree.
    fn push_declaration(&mut self, head: DeclarationHead) {
        let DeclarationHead {
            range,
            kind,
            spaces,
            is_export,
            is_default,
            body,
            signature,
            declarators,
            overload,
        } = head;
        let mut exported_default = false;
        let mut first_id = None;
        let single_declarator = declarators.len() == 1;
        for (name, name_range, entry_range) in declarators {
            let Some(name) = name else {
                // Nameless (anonymous default, destructured declaration):
                // the outline contract records it only when exported.
                if is_export && !exported_default {
                    self.push_nameless(range.start(), range.end(), kind);
                    exported_default = true;
                }
                continue;
            };
            let id = self.push_entry(ItemEntry {
                id: LocalId(u32::try_from(self.tree.items.len()).expect("item count fits u32")),
                name: Some(name.clone()),
                kind,
                spaces,
                range: entry_range,
                name_range,
                body_range: body,
                signature: signature.clone(),
            });
            first_id.get_or_insert(id);
            self.by_name.insert(name.clone(), id);
            if is_export {
                self.tree.exports.push(ExportEntry {
                    exported: if is_default {
                        "default".to_string()
                    } else {
                        name
                    },
                    // A named `export default class X` publishes the fixed name
                    // `default`; no token spells it, so the span is empty at the
                    // declaration (the anonymous shape keeps the same contract
                    // through [`Self::push_nameless`]).
                    exported_range: if is_default {
                        TextRange::empty(name_range.start())
                    } else {
                        name_range
                    },
                    // The declaration's own name token is both the local-name
                    // reference and the published name of a modifier export;
                    // an `export default X` names a fixed publication instead,
                    // so its row writes no local-name reference.
                    local_name_range: (!is_default).then_some(name_range),
                    source: ExportSource::Local(id),
                    // An `export` modifier on the declaration itself carries no
                    // `type` clause; only [`export_entries`] ever sets this.
                    type_only: false,
                });
            }
        }
        if let (Some(decl), Some(id), true) = (overload, first_id, single_declarator) {
            self.function_decls.push((id, decl));
        }
    }

    fn push_entry(&mut self, entry: ItemEntry) -> LocalId {
        let id = entry.id;
        self.tree.items.push(entry);
        id
    }

    /// A nameless exported entry: the default binding lands on the item's
    /// span start (the historical outline contract).
    fn push_nameless(&mut self, start: TextPosition, end: TextPosition, kind: ItemKind) {
        let id = LocalId(u32::try_from(self.tree.items.len()).expect("item count fits u32"));
        self.tree.items.push(ItemEntry {
            id,
            name: None,
            kind,
            spaces: SymbolSpaces::EMPTY,
            range: TextRange::new(start, end),
            name_range: TextRange::empty(start),
            body_range: None,
            signature: None,
        });
        self.tree.exports.push(ExportEntry {
            exported: "default".to_string(),
            exported_range: TextRange::empty(start),
            local_name_range: None,
            source: ExportSource::Local(id),
            type_only: false,
        });
    }
}

fn is_ident(token: &GreenToken) -> bool {
    token.kind() == SyntaxKind::Token(TokenKind::Ident)
}

/// The identifier `export = <identifier>` names, with its own span.
///
/// Only the lone-identifier shape qualifies: `export = { … }`, a call, a
/// member path or a literal assignment exposes no single binding a default
/// import could resolve to, and those keep `None`. The shape is read by
/// [`ExportAssignment::identifier`](crate::syntax::typed_ast::import_export::ExportAssignment::identifier).
fn export_assignment_identifier(node: &GreenNode, range: TextRange) -> Option<(String, TextRange)> {
    let assignment = TypedExportAssignment::cast(NodeRef::new(node, range.start()))?;
    let identifier = assignment.identifier()?;
    Some((identifier.text().to_string(), identifier.range()))
}

/// The dotted name of a `package a.b;` header, read off its token run.
///
/// The parser has already validated the shape (one identifier, then
/// `. identifier` repeats). Reading the tokens instead of a typed view keeps
/// this module's rule the same one the outline's package item uses: the
/// spelling is the source's, dots included, and the name span is the dotted
/// run rather than the whole declaration.
fn package_header_ranges(items: &[crate::syntax::ast::Item]) -> Vec<TextRange> {
    let mut out = Vec::new();
    let mut stack: Vec<&crate::syntax::ast::Item> = items.iter().collect();
    while let Some(item) = stack.pop() {
        if item.kind == ItemKind::Package {
            out.push(item.range);
        }
        stack.extend(item.members.iter());
    }
    out.sort_by_key(|range| range.start());
    out.dedup();
    out
}

fn package_identity(node: &GreenNode, range: TextRange) -> Option<PackageIdentity> {
    let mut parts: Vec<&str> = Vec::new();
    let mut name_range: Option<TextRange> = None;
    let mut saw_keyword = false;
    let mut offset = range.start();
    for child in node.children() {
        let start = offset;
        offset += child.text_len();
        let GreenElement::Token(token) = child else {
            continue;
        };
        if token.kind() != SyntaxKind::Token(TokenKind::Ident) {
            continue;
        }
        if !saw_keyword {
            saw_keyword = true;
            if token.text() == "package" {
                continue;
            }
        }
        parts.push(token.text());
        name_range = Some(match name_range {
            Some(existing) => TextRange::new(existing.start(), offset),
            None => TextRange::new(start, offset),
        });
    }
    Some(PackageIdentity {
        name: parts.join("."),
        name_range: name_range?,
    })
}

fn token_text(token: &GreenToken) -> &str {
    token.text()
}

/// The index of the first significant token with the given identifier text.
fn find_word(tokens: &[SigToken<'_>], word: &str) -> Option<usize> {
    tokens
        .iter()
        .position(|(token, _)| is_ident(token) && token_text(token) == word)
}

/// The index of the declaration's own keyword token (`const`/`let`/`var`
/// share one CST kind, so all three count; `module` is the ArkTS
/// `namespace` alias). The keyword anchors the `export`-modifier detection.
fn declaration_keyword_index(tokens: &[SigToken<'_>], kind: SyntaxKind) -> Option<usize> {
    let keywords: &[&str] = match kind {
        SyntaxKind::VariableDeclaration => &["const", "let", "var"],
        SyntaxKind::FunctionDeclaration => &["function"],
        SyntaxKind::ClassDeclaration => &["class"],
        SyntaxKind::StructDeclaration => &["struct"],
        SyntaxKind::InterfaceDeclaration | SyntaxKind::AnnotationDeclaration => &["interface"],
        SyntaxKind::EnumDeclaration => &["enum"],
        SyntaxKind::TypeAliasDeclaration => &["type"],
        SyntaxKind::NamespaceDeclaration => &["namespace", "module"],
        _ => return None,
    };
    tokens
        .iter()
        .position(|(token, _)| is_ident(token) && keywords.contains(&token_text(token)))
}

/// Whether the declaration carries an `export` modifier: an `export` token
/// before the declaration's own keyword (the outline parser sets `is_export`
/// only when the statement begins with `export` after decorators, so a
/// declaration *named* `export` stays unexported here too).
fn is_exported(tokens: &[SigToken<'_>], kind: SyntaxKind) -> bool {
    let Some(keyword_index) = declaration_keyword_index(tokens, kind) else {
        return false;
    };
    tokens[..keyword_index]
        .iter()
        .any(|(token, _)| is_ident(token) && token_text(token) == "export")
}

/// Whether the token stream starts `export default` (the parser folds
/// `export default` into the declaration node): an `export` token before
/// the keyword whose next token is `default`.
fn is_default_export(tokens: &[SigToken<'_>], kind: SyntaxKind) -> bool {
    let Some(keyword_index) = declaration_keyword_index(tokens, kind) else {
        return false;
    };
    tokens[..keyword_index]
        .iter()
        .enumerate()
        .find(|(_, (token, _))| is_ident(token) && token_text(token) == "export")
        .is_some_and(|(index, _)| {
            tokens
                .get(index + 1)
                .is_some_and(|(token, _)| is_ident(token) && token_text(token) == "default")
        })
}

/// The outline `ItemKind` of a CST declaration node. `const`/`let`/`var`
/// share one CST kind, so the keyword token decides.
fn entry_kind(kind: SyntaxKind, tokens: &[SigToken<'_>]) -> ItemKind {
    match kind {
        SyntaxKind::FunctionDeclaration => ItemKind::Function,
        SyntaxKind::ClassDeclaration => ItemKind::Class,
        SyntaxKind::StructDeclaration => ItemKind::Struct,
        SyntaxKind::InterfaceDeclaration => ItemKind::Interface,
        SyntaxKind::AnnotationDeclaration => ItemKind::Annotation,
        SyntaxKind::EnumDeclaration => ItemKind::Enum,
        SyntaxKind::TypeAliasDeclaration => ItemKind::TypeAlias,
        SyntaxKind::NamespaceDeclaration => ItemKind::Namespace,
        SyntaxKind::VariableDeclaration => {
            let keyword = tokens.iter().find_map(|(token, _)| {
                let text = token_text(token);
                matches!(text, "const" | "let" | "var").then_some(text)
            });
            match keyword {
                Some("const") => ItemKind::Const,
                Some("let") => ItemKind::Let,
                _ => ItemKind::Var,
            }
        }
        _ => ItemKind::Statement,
    }
}

/// The outline `ItemKind` of a typed module-declaration view: the keyword
/// decides `const`/`let`/`var` (a damaged statement with no keyword keeps the
/// historical `var` fallback), every other family is one node kind.
fn module_decl_item_kind(decl: &TypedModuleDecl) -> ItemKind {
    match decl.kind() {
        ModuleDeclKind::Variable => match decl.variable_kind() {
            Some(VariableKind::Const) => ItemKind::Const,
            Some(VariableKind::Let) => ItemKind::Let,
            Some(VariableKind::Var) | None => ItemKind::Var,
        },
        ModuleDeclKind::Enum => ItemKind::Enum,
        ModuleDeclKind::Namespace => ItemKind::Namespace,
        ModuleDeclKind::TypeAlias => ItemKind::TypeAlias,
        ModuleDeclKind::Annotation => ItemKind::Annotation,
    }
}

/// The declared name of a CST declaration node and its absolute range.
/// Mirrors the outline parser: skip the declaration's own keyword token,
/// then take the next identifier (generator `*` and accessors included).
fn declaration_name(node: &GreenNode, start: TextPosition) -> Option<(String, TextRange)> {
    let tokens = significant_tokens(node, start);
    let keyword = match node.kind() {
        SyntaxKind::FunctionDeclaration => "function",
        SyntaxKind::ClassDeclaration => "class",
        SyntaxKind::StructDeclaration => "struct",
        SyntaxKind::InterfaceDeclaration | SyntaxKind::AnnotationDeclaration => "interface",
        SyntaxKind::EnumDeclaration => "enum",
        SyntaxKind::TypeAliasDeclaration => "type",
        SyntaxKind::NamespaceDeclaration => {
            // `namespace Name` and the ArkTS `module Name` alias.
            return tokens
                .iter()
                .skip_while(|(token, _)| {
                    !(is_ident(token) && matches!(token_text(token), "namespace" | "module"))
                })
                .skip(1)
                .find(|(token, _)| is_ident(token))
                .map(|(token, range)| (token_text(token).to_string(), *range));
        }
        _ => return None,
    };
    let keyword_index = find_word(&tokens, keyword)?;
    tokens
        .iter()
        .skip(keyword_index + 1)
        .find(|(token, _)| is_ident(token))
        .map(|(token, range)| (token_text(token).to_string(), *range))
}

/// The per-declarator summaries of a variable declaration: name, name
/// range, and declarator span (absolute). Only identifier bindings name an
/// entry; destructured declarators stay nameless (the outline contract).
fn variable_declarators(
    node: &GreenNode,
    start: TextPosition,
) -> Vec<(Option<String>, TextRange, TextRange)> {
    let mut out = Vec::new();
    for (child, _child_start, child_range) in child_nodes(&children_with_ranges(node, start)) {
        if child.kind() != SyntaxKind::VariableDeclarator {
            continue;
        }
        let binding =
            direct_child_nodes(&child).find(|child| child.kind() == SyntaxKind::BindingIdentifier);
        let name = binding.and_then(|binding| {
            significant_tokens(&binding, child_range.start())
                .first()
                .map(|(token, range)| (token_text(token).to_string(), *range))
        });
        let (name, name_range) = match name {
            Some((name, name_range)) => (Some(name), name_range),
            None => (None, TextRange::empty(child_range.start())),
        };
        out.push((name, name_range, child_range));
    }
    out
}

/// The CST declaration kinds whose first top-level brace group is a body
/// (struct/class/interface/annotation/enum/namespace/function). Other
/// kinds (`const x = { ... }`) have no body; their braces are expressions.
fn body_kind(kind: SyntaxKind) -> Option<SyntaxKind> {
    matches!(
        kind,
        SyntaxKind::FunctionDeclaration
            | SyntaxKind::ClassDeclaration
            | SyntaxKind::StructDeclaration
            | SyntaxKind::InterfaceDeclaration
            | SyntaxKind::AnnotationDeclaration
            | SyntaxKind::EnumDeclaration
            | SyntaxKind::NamespaceDeclaration
    )
    .then_some(kind)
}

/// The brace body span of a body-bearing declaration: the first `{` token
/// outside parentheses (parameter patterns live inside the parameter list,
/// heritage type literals reproduce the outline parser's span) through its
/// matching `}` (or the node end when the brace never closes).
fn body_range(node: &GreenNode, start: TextPosition) -> Option<TextRange> {
    let tokens = significant_tokens(node, start);
    let mut paren_depth = 0usize;
    let mut open = None;
    let mut open_index = 0usize;
    for (index, (token, range)) in tokens.iter().enumerate() {
        match token.kind() {
            SyntaxKind::Token(TokenKind::LParen) => paren_depth += 1,
            SyntaxKind::Token(TokenKind::RParen) => paren_depth = paren_depth.saturating_sub(1),
            SyntaxKind::Token(TokenKind::LBrace) if paren_depth == 0 => {
                open = Some(*range);
                open_index = index;
                break;
            }
            _ => {}
        }
    }
    let open = open?;
    let mut brace_depth = 0usize;
    for (token, range) in &tokens[open_index..] {
        match token.kind() {
            SyntaxKind::Token(TokenKind::LBrace) => brace_depth += 1,
            SyntaxKind::Token(TokenKind::RBrace) => {
                brace_depth -= 1;
                if brace_depth == 0 {
                    return Some(TextRange::new(open.start(), range.end()));
                }
            }
            _ => {}
        }
    }
    Some(TextRange::new(open.start(), start + node.text_len()))
}

/// The normalized signature text: the declaration's tokens before the body
/// brace, joined with single spaces. A body edit never reaches this text.
fn signature_text(tokens: &[SigToken<'_>], body: Option<TextRange>) -> String {
    let end = body.map(|body| body.start());
    let mut parts = Vec::new();
    for (token, range) in tokens {
        if end.is_some_and(|end| range.start() >= end) {
            break;
        }
        parts.push(token_text(token));
    }
    parts.join(" ")
}

// ------------------------------------------------- import/export clauses

// The clause records below are projections of the typed views in
// `syntax::typed_ast::import_export` onto this module's POD contract. The
// views own the structural reading of the flat clause nodes (which token is
// the `type` modifier, which element is aliased, where a malformed list
// ends); this module only attaches the semantic fields — the symbol space a
// binding occupies, the export-table rows — and never re-walks the clause
// tokens itself.

/// Parse an import node into its bindings, each carrying the space it occupies
/// ([`ImportBinding::space`], [`clause_space`], the typed clause view's
/// per-element narrowing): `TYPE` for a binding of a `type`-modified clause or
/// of an inline-`type` element, `VALUE | TYPE` for every ordinary one. A node
/// that is not an import clause at all binds nothing.
///
/// # One implementation, two readers
///
/// This is the crate's **only** import-clause binding reader, and it is
/// `pub(crate)` for exactly that reason: the full lowering calls it in its
/// clause pass ([`Lowering::clauses`]) and the imports-only lowering
/// (`analysis/module_graph.rs::import_bindings_only`) calls it per
/// `ImportDeclaration` child. Before
/// `R1-SYNTAX-TRAVERSAL-SINGLE-SOURCE-FOLLOWUP` the second reader carried its
/// own mirror — its own `Clause`, its own significant-token walk and its own
/// string decoding — and the two were measured to be free to drift (the
/// planner's specifier set diverged from the load's, `R5-CHECK-PLANNING-LOAD-COST`).
///
/// What the two readers still own separately is the walk *around* the clause:
/// the full lowering's is part of the indivisible declaration pass (export
/// table, DefMap, binder), and the imports-only one pairs each clause with the
/// specifier the parser's outline reported. Sharing this function is what makes
/// the bindings they produce identical by construction; the
/// `tests/checker/planning.rs::both_import_reads_are_published_for_every_shape_and_agree_on_identity`
/// comparison over fourteen clause shapes now compares one implementation with
/// itself.
pub(crate) fn import_bindings(node: &GreenNode, start: TextPosition) -> Vec<ImportBinding> {
    import_clause(node, start)
        .map(|clause| clause.bindings)
        .unwrap_or_default()
}

/// Every import binding of a file, in source order: the CST walk that pairs
/// each [`SyntaxKind::ImportDeclaration`] child with its own span, then the
/// crate's only clause reader ([`import_clause`]) for that child.
///
/// This is the reader a consumer that needs a file's import bindings without
/// lowering the whole [`ItemTree`] uses. It no longer has a single caller: the
/// scope binder reaches it through [`crate::analysis::scope::bind_parsed`], and
/// the unused-import rule's stage
/// ([`crate::analysis::unused_imports::unused_import_diagnostics`]) reads the
/// same table. Both are pure functions of the CST, so recomputing the table
/// per consumer cannot make them disagree — only the cost repeats. The full
/// lowering builds the same list in its clause pass, through the same
/// [`import_clause`], so no two readers can disagree about a clause's local
/// alias, its imported name, or either token's span.
pub fn file_import_bindings(green: &GreenNode) -> Vec<ImportBinding> {
    let mut bindings = Vec::new();
    let mut offset = TextPosition::default();
    for child in green.children() {
        let start = offset;
        offset += child.text_len();
        if let GreenElement::Node(node) = child
            && node.kind() == SyntaxKind::ImportDeclaration
        {
            bindings.extend(import_bindings(&node, start));
        }
    }
    bindings
}

/// Parse one `import` node into its clause record: the specifier and its own
/// span, the clause spans, and the bindings (each carrying the space its clause
/// occupies, [`clause_space`]).
///
/// The structural reading is
/// [`ImportDeclaration::clause`](crate::syntax::typed_ast::import_export::ImportDeclaration::clause);
/// this function only attaches the semantic space and the owned strings the
/// records below carry. [`import_bindings`] is the bindings-only projection, so
/// the two cannot disagree about where a clause starts, where its specifier
/// sits, or which names it bound. A node that is not an import clause at all
/// answers `None`.
pub(crate) fn import_clause(node: &GreenNode, start: TextPosition) -> Option<ImportClause> {
    let view = TypedImportDeclaration::cast(NodeRef::new(node, start))?;
    let clause = view.clause()?;
    let specifier: String = clause
        .specifier()
        .map(|token| strip_quotes(token.text()).into())
        .unwrap_or_default();
    let bindings = clause
        .bindings()
        .iter()
        .map(|binding| {
            let local = binding.binding();
            let imported = match binding.imported() {
                TypedImportedName::Default => ImportedName::Default,
                TypedImportedName::Named(name) => ImportedName::Named {
                    name: name.text().to_string(),
                    name_range: name.range(),
                },
                TypedImportedName::Namespace => ImportedName::Namespace,
            };
            ImportBinding {
                binding: local.text().to_string(),
                binding_range: local.range(),
                imported,
                specifier: specifier.clone(),
                // The clause header and an element's inline modifier compose
                // into the binding's own narrowing in the typed view, exactly
                // as they used to here.
                space: clause_space(binding.is_type_only()),
            }
        })
        .collect();
    Some(ImportClause {
        specifier,
        specifier_range: clause.specifier_range(),
        brace_range: clause.brace_range(),
        default_binding_range: clause.default_binding_range(),
        namespace_binding_range: clause.namespace_binding_range(),
        type_only: clause.is_type_only(),
        bindings,
    })
}

/// The space a clause's bindings occupy: `TYPE` for a `type`-modified clause,
/// `VALUE | TYPE` for an ordinary one. See [`ImportBinding::space`].
///
/// `pub(crate)` because `analysis/module_graph.rs`'s imports-only mirror builds
/// the same record and must occupy the same space: one implementation, so the
/// two clause readers cannot disagree about what space a clause binds.
pub(crate) fn clause_space(type_only: bool) -> SymbolSpaces {
    if type_only {
        SymbolSpaces::TYPE
    } else {
        SymbolSpaces::VALUE | SymbolSpaces::TYPE
    }
}

/// Build the export-table entries of an `export` node. Local list entries
/// (`export { x }`) resolve by name against the file's declarations first and
/// its import bindings second; entries with a specifier and keyed star entries
/// record re-exports.
///
/// The order is the language's: a same-named top-level declaration and import
/// binding are a redeclaration error, but if a file has both, `export { x }`
/// names the *declaration* — the identity a consumer of this module binds —
/// while the import binding stays reachable only through its own clause. The
/// two identities are recorded differently ([`ExportSource::Local`] versus
/// [`ExportSource::Import`]), so no reader has to re-derive which one won.
fn export_entries(
    node: &GreenNode,
    start: TextPosition,
    by_name: &HashMap<String, LocalId>,
    by_import: &HashMap<String, ImportId>,
) -> (Vec<ExportEntry>, Vec<StarEntry>) {
    let clause = export_clause(node, start);
    let mut exports = Vec::new();
    let mut stars = Vec::new();
    let Some(clause) = clause else {
        return (exports, stars);
    };
    if clause.star || clause.star_alias.is_some() {
        match &clause.star_alias {
            Some(alias) => exports.push(ExportEntry {
                exported: alias.name.clone(),
                exported_range: alias.name_range,
                // A whole-module alias names no local binding of this file, so
                // the row carries no local-name reference to compare against.
                local_name_range: None,
                source: ExportSource::Star {
                    specifier: clause.specifier.clone(),
                    alias_range: alias.name_range,
                },
                type_only: clause.type_only,
            }),
            None => stars.push(StarEntry {
                specifier: clause.specifier.clone(),
                type_only: clause.type_only,
            }),
        }
        return (exports, stars);
    }
    // A trailing `from 'spec'` turns the list into re-exports.
    let re_export = clause.specifier_range.is_some();
    for name in &clause.names {
        // The clause's `type` modifier and the entry's inline one compose: an
        // entry narrowed by either publishes its type meaning only.
        let type_only = clause.type_only || name.type_only;
        if re_export {
            exports.push(ExportEntry {
                exported: name.effective().to_string(),
                exported_range: name.alias_range.unwrap_or(name.name_range),
                source: ExportSource::ReExport {
                    specifier: clause.specifier.clone(),
                    imported: name.name.clone(),
                    imported_range: name.name_range,
                },
                // A re-export clause writes another **module's** name: the
                // token is an import reference, never a local binding, so the
                // row is not a publication of a local name at all.
                local_name_range: None,
                type_only,
            });
        } else {
            // Declarations first, import bindings second: a same-named
            // declaration wins, and a name bound by neither contributes no
            // entry (the binder reports it as unresolved).
            if let Some(id) = by_name.get(&name.name).copied() {
                exports.push(ExportEntry {
                    exported: name.effective().to_string(),
                    exported_range: name.alias_range.unwrap_or(name.name_range),
                    // A local list clause always writes the token that names
                    // its source in this file, whether or not an `as` follows
                    // it — the whole discriminator of
                    // [`ExportEntry::publishes_local_name`], and it is recorded
                    // here so no reader compares spans to recover it.
                    local_name_range: Some(name.name_range),
                    source: ExportSource::Local(id),
                    type_only,
                });
            } else if let Some(id) = by_import.get(&name.name).copied() {
                exports.push(ExportEntry {
                    exported: name.effective().to_string(),
                    exported_range: name.alias_range.unwrap_or(name.name_range),
                    local_name_range: Some(name.name_range),
                    source: ExportSource::Import(id),
                    type_only,
                });
            }
        }
    }
    (exports, stars)
}

/// Parse one `export` node into its clause record: the specifier and its own
/// span, the clause spans, and the named entries the clause publishes.
///
/// `None` for a node that is not an `export` clause, and for a star clause
/// that spells no specifier. A local `export { … }` list (one with no `from`
/// specifier) **is** a clause: it is the export table's input, it just writes
/// no specifier and no position-based re-export span. [`export_entries`] is
/// this record's export-table projection, so the two readers cannot disagree
/// about which entries a clause has.
///
/// The structural reading is
/// [`ExportClause::cast`](crate::syntax::typed_ast::import_export::ExportClause::cast);
/// this function only attaches the owned strings and the flat [`ClauseName`]
/// shape the rest of this module consumes.
pub(crate) fn export_clause(node: &GreenNode, start: TextPosition) -> Option<ExportClause> {
    let view = TypedExportClause::cast(NodeRef::new(node, start))?;
    let specifier: String = view
        .specifier()
        .map(|token| strip_quotes(token.text()).into())
        .unwrap_or_default();
    let specifier_range = view.specifier_range();
    let star_alias = view.star_alias().map(|alias| ClauseName {
        name: alias.text().to_string(),
        name_range: alias.range(),
        alias: None,
        alias_range: None,
        // A whole-module alias is narrowed by the clause header alone.
        type_only: view.is_type_only(),
    });
    let names = view
        .names()
        .iter()
        .map(|name| ClauseName {
            name: name.name().text().to_string(),
            name_range: name.name().range(),
            alias: name.alias().map(|alias| alias.text().to_string()),
            alias_range: name.alias().map(|alias| alias.range()),
            type_only: name.is_type_only(),
        })
        .collect();
    Some(ExportClause {
        specifier,
        specifier_range,
        brace_range: view.brace_range(),
        type_only: view.is_type_only(),
        star_alias,
        star: view.is_star(),
        names,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::ast;
    use crate::syntax::{ParseConfig, parse_with_config};

    fn lower(text: &str) -> ItemTree {
        let parsed = parse_with_config(text, ParseConfig::arkts());
        ItemTree::lower(&parsed)
    }

    #[test]
    fn lowers_top_level_declarations_with_stable_ids() {
        let tree = lower("function first() {}\nclass Second {}\nconst third = 1, fourth = 2;\n");
        assert_eq!(tree.items.len(), 4, "declarators flatten to entries");
        assert_eq!(tree.items[0].name.as_deref(), Some("first"));
        assert_eq!(tree.items[0].id, LocalId(0));
        assert_eq!(tree.items[1].name.as_deref(), Some("Second"));
        assert_eq!(tree.items[2].name.as_deref(), Some("third"));
        assert_eq!(tree.items[3].name.as_deref(), Some("fourth"));
        // The signature of a function ends where its body begins.
        assert!(tree.items[0].signature_range().end() < tree.items[0].range.end());
        assert_eq!(
            tree.find_by_name("fourth").map(|entry| entry.id),
            Some(tree.items[3].id)
        );
    }

    #[test]
    fn export_modifier_and_list_build_the_export_table() {
        let tree = lower(
            "export const shown = 1;\nconst hidden = 2;\nexport { hidden, shown as alias };\n",
        );
        assert_eq!(tree.exports.len(), 3);
        assert_eq!(tree.exports[0].exported, "shown");
        // `export const shown` keys the entry to the declaration's own id; the
        // accessor that used to read that one entry (`export_of`) had no
        // consumer and was retired, so the same fact is asserted through the
        // surviving `exported_names` (which the list forms below use too).
        assert!(tree.exported_names(tree.items[0].id).contains(&"shown"));
        // `export { hidden }` and the aliased `shown as alias`.
        assert_eq!(tree.exports[1].exported, "hidden");
        assert_eq!(tree.exports[2].exported, "alias");
        assert!(tree.exported_names(tree.items[1].id).contains(&"hidden"));
    }

    #[test]
    fn default_export_is_keyed_under_default() {
        let tree = lower("export default function greet() {}\n");
        assert_eq!(tree.exports.len(), 1);
        assert_eq!(tree.exports[0].exported, "default");
        let default_item = match &tree.exports[0].source {
            ExportSource::Local(id) => tree.get(*id).expect("default entry"),
            other => panic!("expected a local default, got {other:?}"),
        };
        assert_eq!(default_item.name.as_deref(), Some("greet"));
    }

    #[test]
    fn named_imports_record_alias_bindings() {
        let tree = lower(
            "import value, { helper as h, plain } from './helpers';\nimport * as ns from './ns';\n",
        );
        assert_eq!(tree.imports.len(), 4);
        assert_eq!(tree.imports[0].binding, "value");
        assert!(matches!(tree.imports[0].imported, ImportedName::Default));
        assert_eq!(tree.imports[1].binding, "h");
        assert_eq!(
            match &tree.imports[1].imported {
                ImportedName::Named { name, .. } => name.as_str(),
                other => panic!("expected a named binding, got {other:?}"),
            },
            "helper"
        );
        assert!(tree.imports[1].is_aliased(), "`helper as h` is aliased");
        assert_eq!(tree.imports[2].binding, "plain");
        assert!(!tree.imports[2].is_aliased(), "`plain` is not aliased");
        assert_eq!(tree.imports[3].binding, "ns");
        assert!(matches!(tree.imports[3].imported, ImportedName::Namespace));
        // Every binding carries its module specifier.
        assert!(
            tree.imports
                .iter()
                .all(|binding| binding.specifier == "./helpers" || binding.specifier == "./ns")
        );
    }

    #[test]
    fn re_exports_are_recorded_with_specifier_and_imported_name() {
        let tree = lower(
            "export { helper as hh } from './helpers';\nexport * from './extra';\nexport * as extras from './extra';\n",
        );
        assert_eq!(tree.exports.len(), 2);
        match &tree.exports[0].source {
            ExportSource::ReExport {
                specifier,
                imported,
                ..
            } => {
                assert_eq!(
                    (specifier.as_str(), imported.as_str()),
                    ("./helpers", "helper")
                );
            }
            other => panic!("expected a re-export, got {other:?}"),
        }
        assert_eq!(tree.exports[0].exported, "hh");
        assert_eq!(tree.exports[1].exported, "extras");
        assert_eq!(tree.stars.len(), 1);
        assert_eq!(tree.stars[0].specifier, "./extra");
    }

    /// `import { X } from './dep'; export { X };` — the `@kit.*` barrel shape.
    /// The export entry must name the binding's [`ImportId`], and the id must
    /// read back the very binding the clause recorded: one identity, so
    /// resolution does not have to re-search the import list by spelling.
    #[test]
    fn an_export_of_an_import_binding_names_that_binding_by_id() {
        let tree = lower("import { imported } from './dep';\nexport { imported };\n");
        assert_eq!(tree.imports.len(), 1);
        assert_eq!(tree.exports.len(), 1);
        assert_eq!(tree.exports[0].exported, "imported");
        let ExportSource::Import(id) = tree.exports[0].source else {
            panic!("expected an import-forwarded export");
        };
        assert_eq!(id, ImportId(0));
        let binding = tree.import(id).expect("the id names the binding");
        assert_eq!(binding.binding, "imported");
        assert_eq!(binding.specifier, "./dep");
    }

    /// The two clauses carry no order between them in the language: the export
    /// list may be written before the import it forwards, and the two-sub-pass
    /// lowering still resolves it. A single source-order walk would read the
    /// export first and find no binding.
    #[test]
    fn an_export_list_may_precede_the_import_it_forwards() {
        let tree = lower("export { forwarded };\nimport { forwarded } from './dep';\n");
        assert_eq!(tree.exports.len(), 1);
        let ExportSource::Import(id) = tree.exports[0].source else {
            panic!("the forward reference resolves to the later import binding");
        };
        assert_eq!(
            tree.import(id).map(|binding| binding.binding.as_str()),
            Some("forwarded")
        );
    }

    /// A same-named top-level declaration and import binding are a
    /// redeclaration error, but the export table still has to pick one. The
    /// declaration wins, and it wins *as* a declaration
    /// ([`ExportSource::Local`]) — not by silently reusing the import's id.
    #[test]
    fn a_local_declaration_wins_over_a_same_named_import_binding() {
        let tree = lower("import { X } from './dep';\nconst X = 1;\nexport { X };\n");
        assert_eq!(tree.imports.len(), 1);
        let source = &tree.exports[0].source;
        let ExportSource::Local(id) = source else {
            panic!("the declaration wins the name, got {source:?}");
        };
        assert_eq!(
            tree.get(*id).and_then(|item| item.name.as_deref()),
            Some("X")
        );
    }

    /// `export default <identifier>;` names a binding, not a new declaration:
    /// the row points at the declaration the identifier names, so `default`
    /// resolves to that declaration's own name token rather than to an empty
    /// span on the export line. This is the shape every `@ohos.*` declaration
    /// ends with (`declare namespace X { … }` / `export default X;`). The row
    /// is a [`ExportSource::DefaultReference`], not a `Local`: it resolves the
    /// same way, but it does not claim the declaration's spelling is an
    /// exported name (rename reachability depends on that).
    #[test]
    fn an_identifier_default_export_points_at_the_declaration_it_names() {
        let tree =
            lower("declare namespace Thing {\n  const a: number;\n}\nexport default Thing;\n");
        assert_eq!(tree.exports.len(), 1);
        assert_eq!(tree.exports[0].exported, "default");
        let ExportSource::DefaultReference(id) = tree.exports[0].source else {
            panic!("the default export references the namespace declaration");
        };
        let item = tree.get(id).expect("the id names the declaration");
        assert_eq!(item.name.as_deref(), Some("Thing"));
        // The identifier's own token, not the export statement's empty span.
        assert_eq!(item.name_range.start(), 18u32.into());
    }

    /// The identifier may also name an import binding — the same forwarding
    /// `export { X as default }` records, reached through the import table.
    #[test]
    fn an_identifier_default_export_forwards_an_import_binding() {
        let tree = lower("import { forwarded } from './dep';\nexport default forwarded;\n");
        assert_eq!(tree.exports.len(), 1);
        let ExportSource::Import(id) = tree.exports[0].source else {
            panic!("the default export forwards the import binding");
        };
        assert_eq!(
            tree.import(id).map(|binding| binding.binding.as_str()),
            Some("forwarded")
        );
    }

    /// An `export default <expression>;` that is not a lone identifier keeps
    /// the historical nameless entry: a call or a member path names no binding
    /// of this file, so pointing the row at a same-named declaration would be
    /// the merge this table exists to avoid.
    #[test]
    fn an_expression_default_export_stays_nameless() {
        for source in [
            "const thing = 1;\nexport default thing + 1;\n",
            "function thing() { return 1; }\nexport default thing();\n",
        ] {
            let tree = lower(source);
            assert_eq!(tree.exports.len(), 1, "{source:?}");
            let ExportSource::Local(id) = tree.exports[0].source else {
                panic!("{source:?} records a nameless local row");
            };
            assert_eq!(
                tree.get(id).and_then(|item| item.name.as_deref()),
                None,
                "{source:?} stays nameless"
            );
        }
    }

    /// One list, two identities: each entry resolves on its own — the local
    /// declaration to a [`LocalId`], the import to an [`ImportId`] — and the
    /// exported name is the alias, not the forwarded name.
    #[test]
    fn a_mixed_export_list_resolves_each_entry_on_its_own() {
        let tree = lower(
            "const local = 1;\nimport { imported } from './dep';\nexport { local, imported as renamed };\n",
        );
        assert_eq!(tree.exports.len(), 2);
        assert_eq!(tree.exports[0].exported, "local");
        assert!(matches!(tree.exports[0].source, ExportSource::Local(_)));
        assert_eq!(tree.exports[1].exported, "renamed");
        let ExportSource::Import(id) = tree.exports[1].source else {
            panic!("the second entry forwards the import binding");
        };
        assert_eq!(
            tree.import(id).map(|binding| binding.binding.as_str()),
            Some("imported")
        );
    }

    /// Every clause shape forwards: a default binding, a named binding, an
    /// alias, a namespace, and a `type`-modified clause. The forwarded
    /// *imported* name is the binding's, not the exported spelling's, so an
    /// alias (`import { a as b }; export { b };`) still reaches `a`.
    #[test]
    fn import_forwarding_covers_every_clause_shape() {
        for (clause, binding, exported) in [
            ("import def from './dep';", "def", "def"),
            ("import { named } from './dep';", "named", "named"),
            (
                "import { original as alias } from './dep';",
                "alias",
                "alias",
            ),
            ("import * as ns from './dep';", "ns", "ns"),
            ("import type { Typed } from './dep';", "Typed", "Typed"),
            ("import type Typed from './dep';", "Typed", "Typed"),
        ] {
            let tree = lower(&format!("{clause}\nexport {{ {exported} }};\n"));
            assert_eq!(tree.imports.len(), 1, "one binding for {clause}");
            assert_eq!(tree.imports[0].binding, binding, "binding for {clause}");
            assert_eq!(tree.exports.len(), 1, "one export for {clause}");
            assert_eq!(tree.exports[0].exported, exported, "exported for {clause}");
            let ExportSource::Import(id) = tree.exports[0].source else {
                panic!("{clause} forwards its binding");
            };
            assert_eq!(id, ImportId(0), "the id names the only binding, {clause}");
        }
    }

    /// A name bound by neither a declaration nor an import contributes no
    /// entry: the export table never invents a source, and the binder reports
    /// the name. (A wrong entry here would hand navigation an identity that
    /// resolves to nothing, or worse to a same-named symbol elsewhere.)
    #[test]
    fn a_name_bound_by_neither_declaration_nor_import_yields_no_entry() {
        let tree = lower("export { nowhere };\nexport const present = 1;\n");
        assert_eq!(tree.exports.len(), 1);
        assert_eq!(tree.exports[0].exported, "present");
    }

    /// The discriminator of `R0-EXPORT-ALIAS-LOCAL-NAME`, decided here and
    /// nowhere else: a row publishes its source **under its own spelling** only
    /// when the clause wrote no `as`, so the local-name reference and the
    /// published name are one span.
    ///
    /// The rows that answer `false` are as load-bearing as the ones that answer
    /// `true`: the self-alias and the container alias give the published name a
    /// span of its own and keep the local name private, while a re-export clause
    /// and a whole-module alias name no local binding at all. A reader that
    /// inferred the answer from the exported **text** would get the self-alias
    /// (`export { b as b }`) wrong — it publishes the same word twice — which
    /// is exactly why the row carries both spans instead.
    #[test]
    fn only_a_clause_without_an_as_publishes_its_local_name() {
        for (clause, publishes) in [
            // The boundary: one token, both readings.
            ("import { a as b } from './dep';\nexport { b };\n", true),
            // A self-alias and a container alias each give the published name a
            // span of its own, so `b` keeps meaning only inside this file.
            (
                "import { a as b } from './dep';\nexport { b as b };\n",
                false,
            ),
            (
                "import { a as b } from './dep';\nexport { b as ns };\n",
                false,
            ),
            // A re-export clause's left-hand name is another module's export.
            ("export { b as ns } from './dep';\n", false),
            // A whole-module alias names no local binding.
            ("export * as ns from './dep';\n", false),
            // The fixed `default` publication has no token of its own.
            ("const b = 1;\nexport default b;\n", false),
            // A modifier export publishes the declaration's own name token, and
            // the local-name reference is that same token.
            ("export const b = 1;\n", true),
        ] {
            let tree = lower(clause);
            assert_eq!(
                tree.exports.len(),
                1,
                "the fixture writes one keyed export row: {clause}"
            );
            let entry = &tree.exports[0];
            assert_eq!(
                entry.publishes_local_name(),
                publishes,
                "publishes_local_name for {clause}"
            );
        }
    }

    /// The identity is an index into the file's own import list, and the
    /// accessor is total over it: an id past the end answers `None` rather
    /// than panicking, so a reader cannot be made to unwrap a dangling id.
    #[test]
    fn an_import_id_past_the_list_answers_none() {
        let tree = lower("import { only } from './dep';\n");
        assert!(tree.import(ImportId(0)).is_some());
        assert!(tree.import(ImportId(1)).is_none());
    }

    #[test]
    fn side_effect_and_malformed_imports_never_panic() {
        let tree = lower("import './side-effect';\nimport { broken from './x';\n");
        assert!(tree.items.is_empty());
        // The side-effect import binds nothing; the malformed one keeps its
        // visible binding.
        assert_eq!(tree.imports.len(), 1);
        assert_eq!(tree.imports[0].binding, "broken");
    }

    #[test]
    fn cst_ranges_reconstruct_the_source() {
        // The cursor-computed ranges must line up with the source text the
        // green tree reconstructs.
        let source = "export const shown = 1;\nclass Widget { value = 0 }\n";
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let tree = ItemTree::lower(&parsed);
        let shown = tree.find_by_name("shown").expect("shown");
        let start = u32::from(shown.range.start()) as usize;
        let end = u32::from(shown.range.end()) as usize;
        // Declarator entries span the declarator (the outline contract);
        // the `export const` prefix stays outside.
        assert_eq!(&source[start..end], "shown = 1");
        let name_start = u32::from(shown.name_range.start()) as usize;
        let name_end = u32::from(shown.name_range.end()) as usize;
        assert_eq!(&source[name_start..name_end], "shown");
        let widget = tree.find_by_name("Widget").expect("widget");
        let start = u32::from(widget.body_range.expect("class body").start()) as usize;
        let end = u32::from(widget.body_range.expect("class body").end()) as usize;
        assert_eq!(&source[start..end], "{ value = 0 }");
    }

    #[test]
    fn type_alias_namespace_and_annotation_kinds_lower() {
        let tree = lower("type Alias = number;\nnamespace Deep { const x = 1; }\n");
        assert_eq!(tree.items[0].kind, ast::ItemKind::TypeAlias);
        assert_eq!(tree.items[1].kind, ast::ItemKind::Namespace);
        assert!(tree.items[1].body_range.is_some());
    }

    /// The clause reader's half of the shared
    /// [`import_type_modifier`] decision.
    ///
    /// Pinned here rather than only through the outline: the token view
    /// [`Clause::type_modifier_at`] builds must span *every* token after
    /// `type`, and [`Clause::word`] answers `None` for anything that is not an
    /// identifier. Zipping `kind` with `word` therefore erases the `{` and `*`
    /// continuations, and every `import type { … }` would read as a clause
    /// whose default binding is `type` — one binding named `type` in VALUE|TYPE
    /// space instead of the named list in TYPE space. That regression is
    /// invisible in the outline (which is the parser's, not this reader's), so
    /// only a lowering assertion catches it.
    #[test]
    fn the_type_modifier_continuations_are_read_from_every_token_kind() {
        for (clause, space) in [
            ("import type { X } from './dep';", SymbolSpaces::TYPE),
            ("import type * as ns from './dep';", SymbolSpaces::TYPE),
            ("import type X from './dep';", SymbolSpaces::TYPE),
        ] {
            let tree = lower(&format!("{clause}\n"));
            assert_eq!(tree.imports.len(), 1, "one binding for {clause}");
            assert_ne!(
                tree.imports[0].binding, "type",
                "`type` is the modifier, not the default name, in {clause}"
            );
            assert_eq!(
                tree.imports[0].space, space,
                "the clause is type-space only for {clause}"
            );
        }
        // The two forms where `type` really is the default binding stay in
        // VALUE|TYPE space and keep the name.
        for clause in [
            "import type from './dep';",
            "import type, { a } from './dep';",
        ] {
            let tree = lower(&format!("{clause}\n"));
            assert_eq!(
                tree.imports[0].binding, "type",
                "`type` is the name in {clause}"
            );
            assert_eq!(
                tree.imports[0].space,
                SymbolSpaces::VALUE | SymbolSpaces::TYPE,
                "an ordinary clause binds both spaces for {clause}"
            );
        }
    }
    /// The typed module-declaration views answer exactly what the legacy token
    /// reading answered for the five families batch E migrates
    /// (`const`/`let`/`var`, `enum`, `namespace`/`module`, `type`,
    /// `@interface`), and the lowered entries are the same projection: name(s),
    /// name range, entry range, kind, spaces, body span and signature text are
    /// compared field by field against the frozen legacy walk. Shapes cover
    /// multi-declarator statements, destructured bindings, Unicode, decorators,
    /// a nested declaration in an initializer, and truncated / unclosed heads.
    #[test]
    fn module_declaration_headers_match_the_legacy_token_contract() {
        for source in [
            // const / let / var
            "const a = 1;",
            "let b: number = 2;",
            "var c;",
            "export const d = 1, e = 2;",
            "const { x, y } = obj;",
            "export const { p, q } = obj;",
            "const [head, ...tail] = values;",
            "const 名字 = '值';",
            "const f = () => { const inner = 1; };",
            "@Dec() const decorated = 1;",
            "const",
            // enum
            "enum E { A, B }",
            "export enum E { A = 1 }",
            "export default enum E {}",
            "enum 名字 { 值 }",
            // Parser-recovery shape: the close of the initializer's object
            // literal ends the declaration early and leaves an `Error` node
            // behind, so it is *not* evidence for the body rule (see the two
            // clean shapes below); it stays because a recovered head must keep
            // lowering identically too.
            "enum E { A = { x: 1 } }",
            "enum E { A",
            "enum",
            "@Dec(1) enum Decorated { A }",
            // namespace / module
            "namespace A { const x = 1; }",
            "export namespace A.B { }",
            "module A { }",
            "declare namespace X { }",
            "namespace A {",
            "namespace",
            // Cleanly parsing nested braces inside the body: the depth-paired
            // body rule is what keeps the span the whole body, and a
            // first-`}` reader would end it at the inner block.
            "namespace A { { } }",
            "namespace A { { { } } }",
            "namespace A { if (x) { } }",
            // Clean head whose first `{` sits inside the decorator's
            // parenthesised argument list: the paren-depth rule must skip it
            // and take the declaration's own body.
            "@Dec({ a: 1 }) enum E { A }",
            // type alias
            "type T = number;",
            "export type T = { a: number };",
            "type 名字 = string | number;",
            "type T = typeof ns.Value;",
            "type",
            // @interface annotation
            "@interface I { a: number }",
            "@interface I<T> { m(): T }",
            "export @interface I { a: number }",
            "@interface I {",
            "@interface",
        ] {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let tree = ItemTree::lower(&parsed);
            let mut offset = TextPosition::default();
            for child in parsed.green.children() {
                let start = offset;
                offset += child.text_len();
                let GreenElement::Node(node) = child else {
                    continue;
                };
                let range = TextRange::at(start, node.text_len());
                let Some(view) = TypedModuleDecl::cast(NodeRef::new(&node, range.start())) else {
                    continue;
                };
                let tokens = significant_tokens(&node, range.start());
                let legacy_body =
                    body_kind(node.kind()).and_then(|_| body_range(&node, range.start()));

                assert_eq!(
                    view.spaces(),
                    DeclarationSpaces::for_kind(node.kind()),
                    "{source}: spaces"
                );
                assert_eq!(
                    view.is_exported(),
                    is_exported(&tokens, node.kind()),
                    "{source}: export modifier"
                );
                assert_eq!(
                    view.is_default(),
                    is_default_export(&tokens, node.kind()),
                    "{source}: default modifier"
                );
                assert_eq!(view.body_range(), legacy_body, "{source}: body range");
                assert_eq!(
                    view.signature_text(),
                    signature_text(&tokens, legacy_body),
                    "{source}: signature text"
                );
                assert_eq!(
                    view.name()
                        .map(|name| (name.text().to_string(), name.range())),
                    declaration_name(&node, range.start()),
                    "{source}: name"
                );
                assert_eq!(
                    view.name_range(),
                    declaration_name(&node, range.start())
                        .map(|(_, name_range)| name_range)
                        .unwrap_or_else(|| TextRange::empty(range.start())),
                    "{source}: name range"
                );

                // The entry list `push_declaration` must produce, rebuilt from
                // the frozen legacy readers.
                let legacy_entries: Vec<(Option<String>, TextRange, TextRange)> =
                    if node.kind() == SyntaxKind::VariableDeclaration {
                        variable_declarators(&node, range.start())
                    } else {
                        match declaration_name(&node, range.start()) {
                            Some((name, name_range)) => {
                                vec![(Some(name), name_range, range)]
                            }
                            None => vec![(None, TextRange::empty(range.start()), range)],
                        }
                    };
                if node.kind() == SyntaxKind::VariableDeclaration {
                    let actual: Vec<(Option<String>, TextRange, TextRange)> = view
                        .declarators()
                        .into_iter()
                        .map(|declarator| {
                            (
                                declarator.name().map(|name| name.text().to_string()),
                                declarator.name_range(),
                                declarator.range(),
                            )
                        })
                        .collect();
                    assert_eq!(actual, legacy_entries, "{source}: declarators");
                    let expected_variable_kind = match entry_kind(node.kind(), &tokens) {
                        ItemKind::Const => Some(VariableKind::Const),
                        ItemKind::Let => Some(VariableKind::Let),
                        ItemKind::Var => Some(VariableKind::Var),
                        _ => None,
                    };
                    assert_eq!(
                        view.variable_kind(),
                        expected_variable_kind,
                        "{source}: variable keyword"
                    );
                }

                // Lowered entries: mimic `push_declaration`'s two paths.
                let kind = module_decl_item_kind(&view);
                let mut expected: Vec<ItemExpectation> = Vec::new();
                let mut nameless = false;
                for (name, name_range, entry_range) in legacy_entries {
                    match name {
                        Some(name) => expected.push(ItemExpectation {
                            name: Some(name),
                            name_range,
                            entry_range,
                            kind,
                            body: legacy_body,
                            signature: Some(signature_text(&tokens, legacy_body)),
                            spaces: SymbolSpaces::of_typed(DeclarationSpaces::for_kind(
                                node.kind(),
                            )),
                        }),
                        None if is_exported(&tokens, node.kind()) && !nameless => {
                            nameless = true;
                            expected.push(ItemExpectation {
                                name: None,
                                name_range: TextRange::empty(range.start()),
                                entry_range: range,
                                kind,
                                body: None,
                                signature: None,
                                spaces: SymbolSpaces::EMPTY,
                            });
                        }
                        None => {}
                    }
                }
                let actual: Vec<ItemExpectation> = tree
                    .items
                    .iter()
                    .filter(|item| {
                        item.range.start() >= range.start() && item.range.end() <= range.end()
                    })
                    .map(|item| ItemExpectation {
                        name: item.name.clone(),
                        name_range: item.name_range,
                        entry_range: item.range,
                        kind: item.kind,
                        body: item.body_range,
                        signature: item.signature.clone(),
                        spaces: item.spaces,
                    })
                    .collect();
                assert_eq!(actual, expected, "{source}: lowered entries");
            }
        }
    }

    /// The expected lowered entry for the oracle above.
    #[derive(Debug, PartialEq, Eq)]
    struct ItemExpectation {
        name: Option<String>,
        name_range: TextRange,
        entry_range: TextRange,
        kind: ItemKind,
        body: Option<TextRange>,
        signature: Option<String>,
        spaces: SymbolSpaces,
    }

    /// The typed container views answer exactly what the legacy token reading
    /// answered for the three migrated families, and the ItemTree entry is the
    /// same projection of them. The shapes deliberately include decorators,
    /// both heritage relations, generics, Unicode, an anonymous bodyless
    /// declaration and an unclosed body; only a header *type literal*
    /// (`class A<T extends { x: number }>`) is excluded, because that is the
    /// header/body split the legacy scan got wrong and the typed view now
    /// reads the way the parser does (pinned by `typed_ast_contract` and
    /// `tests/syntax/header_shapes.rs`).
    #[test]
    fn container_declaration_headers_match_the_legacy_token_contract() {
        for source in [
            "class A extends B implements I, J { x = 1; m() {} }",
            "export default class A<T> { constructor() {} }",
            "@Component struct S { build() {} }",
            "interface I extends A, B { x: string; }",
            "export interface I<T> { m(): T }",
            "class 页面 { value: string = 'x' }",
            "struct Empty {}",
            "interface Empty {}",
            "class NoBody",
            "class Broken { x: string;",
            "export struct S<T> extends Base<T> { value!: T }",
        ] {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let tree = ItemTree::lower(&parsed);
            let mut offset = TextPosition::default();
            for child in parsed.green.children() {
                let start = offset;
                offset += child.text_len();
                let GreenElement::Node(node) = child else {
                    continue;
                };
                let range = TextRange::at(start, node.text_len());
                let Some(view) = TypedContainerDecl::cast(NodeRef::new(&node, range.start()))
                else {
                    continue;
                };
                let tokens = significant_tokens(&node, range.start());
                let legacy_body =
                    body_kind(node.kind()).and_then(|_| body_range(&node, range.start()));
                assert_eq!(
                    view.is_exported(),
                    is_exported(&tokens, node.kind()),
                    "{source}: export modifier"
                );
                assert_eq!(
                    view.is_default(),
                    is_default_export(&tokens, node.kind()),
                    "{source}: default modifier"
                );
                assert_eq!(view.body_range(), legacy_body, "{source}: body range");
                assert_eq!(
                    view.signature_text(),
                    signature_text(&tokens, legacy_body),
                    "{source}: signature text"
                );
                assert_eq!(
                    view.name()
                        .map(|name| (name.text().to_string(), name.range())),
                    declaration_name(&node, range.start()),
                    "{source}: name"
                );
                let item = tree
                    .items
                    .iter()
                    .find(|item| item.range == range)
                    .unwrap_or_else(|| panic!("{source}: lowered item"));
                // A nameless (anonymous) entry keeps the historical outline
                // contract: recorded without a body span.
                let expected_body = if view.name().is_some() {
                    view.body_range()
                } else {
                    None
                };
                assert_eq!(item.body_range, expected_body, "{source}: lowered body");
                let expected_signature = view.name().is_some().then(|| view.signature_text());
                assert_eq!(
                    item.signature, expected_signature,
                    "{source}: lowered signature"
                );
                assert_eq!(
                    item.name,
                    view.name().map(|name| name.text().to_string()),
                    "{source}: lowered name"
                );
            }
        }
    }

    fn slice(source: &str, range: TextRange) -> &str {
        &source[usize::from(range.start())..usize::from(range.end())]
    }

    /// The typed function view answers exactly the legacy token reading for
    /// every shape whose body split the two agree on; the object-literal return
    /// type (where the legacy scan read the type literal as the body) is pinned
    /// separately below.
    #[test]
    fn function_declaration_headers_match_the_legacy_token_contract() {
        for source in [
            "function f() {}",
            "export function area(x: number) { return x; }",
            "export default function greet() {}",
            "export default function() {}",
            "function* gen<T>(x: T): T { return x }",
            "function 函数(): void {}",
            "function NoBody();",
            "declare function ambient(x: number): void;",
            "function Broken(",
            "export function 页面(value: string = 'x'): void {}",
        ] {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let tree = ItemTree::lower(&parsed);
            let mut offset = TextPosition::default();
            for child in parsed.green.children() {
                let start = offset;
                offset += child.text_len();
                let GreenElement::Node(node) = child else {
                    continue;
                };
                let range = TextRange::at(start, node.text_len());
                let Some(view) = TypedFunctionDecl::cast(NodeRef::new(&node, range.start())) else {
                    continue;
                };
                let tokens = significant_tokens(&node, range.start());
                let legacy_body =
                    body_kind(node.kind()).and_then(|_| body_range(&node, range.start()));
                assert_eq!(
                    view.is_exported(),
                    is_exported(&tokens, node.kind()),
                    "{source}: export modifier"
                );
                assert_eq!(
                    view.is_default(),
                    is_default_export(&tokens, node.kind()),
                    "{source}: default modifier"
                );
                assert_eq!(view.body_range(), legacy_body, "{source}: body range");
                assert_eq!(
                    view.signature_text(),
                    signature_text(&tokens, legacy_body),
                    "{source}: signature text"
                );
                assert_eq!(
                    view.name()
                        .map(|name| (name.text().to_string(), name.range())),
                    declaration_name(&node, range.start()),
                    "{source}: name"
                );
                let item = tree
                    .items
                    .iter()
                    .find(|item| item.range == range)
                    .unwrap_or_else(|| panic!("{source}: lowered item"));
                // A nameless (anonymous) entry keeps the historical outline
                // contract: recorded without a body span.
                let expected_body = if view.name().is_some() {
                    view.body_range()
                } else {
                    None
                };
                assert_eq!(item.body_range, expected_body, "{source}: lowered body");
                let expected_signature = view.name().is_some().then(|| view.signature_text());
                assert_eq!(
                    item.signature, expected_signature,
                    "{source}: lowered signature"
                );
                assert_eq!(
                    item.name,
                    view.name().map(|name| name.text().to_string()),
                    "{source}: lowered name"
                );
                // A nameless entry carries no spaces (the outline contract);
                // every named declaration's spaces is the syntax layer's
                // classification.
                if item.name.is_some() {
                    assert_eq!(
                        item.spaces,
                        SymbolSpaces::for_kind(item.kind),
                        "{source}: typed spaces and the ItemKind table agree"
                    );
                }
            }
        }
    }

    /// A return-type literal is a child node, so it is not the body: the typed
    /// split reads the parser's body brace, where the legacy scan took the
    /// first `{` outside parentheses. The ItemTree now records the corrected
    /// split (the signature keeps the whole return type, and a bodyless
    /// `function f(): { a: number };` is a signature, not an implementation).
    #[test]
    fn function_body_split_reads_the_body_brace_not_a_type_literal() {
        let source = "function f(): { a: number } { return { a: 1 }; }";
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let tree = ItemTree::lower(&parsed);
        let item = tree.find_by_name("f").expect("f lowers");
        assert_eq!(
            slice(source, item.body_range.expect("body")),
            "{ return { a: 1 }; }"
        );
        assert_eq!(
            item.signature.as_deref(),
            Some("function f ( ) : { a : number }")
        );

        let signature = "function g(): { a: number };";
        let parsed = parse_with_config(signature, ParseConfig::arkts());
        let tree = ItemTree::lower(&parsed);
        let item = tree.find_by_name("g").expect("g lowers");
        assert_eq!(item.body_range, None, "no brace body was written");
        assert_eq!(
            item.signature.as_deref(),
            Some("function g ( ) : { a : number } ;")
        );
    }

    /// The overload groups are the typed same-name sequences projected onto
    /// `LocalId`s: bodyless signatures in source order (the overload ordinal),
    /// the implementation excluded, and a name merged with another value-space
    /// declaration is not a function group.
    #[test]
    fn function_overload_groups_record_typed_signatures_in_source_order() {
        let tree = lower(
            "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(x: number | string) {}",
        );
        assert_eq!(
            tree.function_overload_group("f"),
            Some([LocalId(0), LocalId(1)].as_slice()),
            "the signatures' ids, in source order"
        );
        assert!(tree.items[2].body_range.is_some());
        assert_eq!(tree.function_overload_group("missing"), None);
        assert_eq!(
            tree.function_overload_group("f").map(<[LocalId]>::len),
            Some(2)
        );

        // A group of one signature is still a group; two implementations are
        // not (the later wins at run time and there is no signature set).
        let single = lower("function single(x: number): void;");
        assert_eq!(
            single.function_overload_group("single"),
            Some([LocalId(0)].as_slice())
        );
        let implementations = lower("function g() {}\nfunction g() {}");
        assert_eq!(implementations.function_overload_group("g"), None);

        // A value-space declaration of another kind beside the function keeps
        // the historical non-group answer.
        let merged = lower("namespace f { export const x = 1; }\nfunction f(): void;");
        assert_eq!(merged.function_overload_group("f"), None);

        // A type-space declaration shares no value space with the function, so
        // the function group still forms.
        let with_interface = lower("interface f { x: number }\nfunction f(): void;");
        assert_eq!(
            with_interface.function_overload_group("f"),
            Some([LocalId(1)].as_slice())
        );

        // The content summary carries the group's name and ids, and a body edit
        // does not change it.
        let before = lower("function h(x: number): void;\nfunction h(x: number) {}");
        let after = lower("function h(x: number): void;\nfunction h(x: number) { return; }");
        assert_eq!(before.summary(), after.summary());
        assert_eq!(
            before.function_overload_group("h"),
            Some([LocalId(0)].as_slice())
        );
    }

    /// Every family's `spaces` is the syntax layer's classification, projected
    /// onto the one ItemTree bit set (`SymbolSpaces::for_kind` stays the
    /// external contract and must agree family by family).
    #[test]
    fn declaration_spaces_match_the_symbol_space_table() {
        let tree = lower(
            "function fn() {}\nconst v = 1;\nlet l = 2;\nvar r = 3;\nclass C {}\nstruct S {}\ninterface I {}\ntype T = number;\n@annotation A\nenum E { X }\nnamespace N { export const x = 1; }\n",
        );
        for item in &tree.items {
            assert_eq!(
                item.spaces,
                SymbolSpaces::for_kind(item.kind),
                "{:?} {}: typed spaces and the ItemKind table agree",
                item.kind,
                item.name.as_deref().unwrap_or("<anonymous>")
            );
        }
    }

    /// The anonymous declaration families: the wrapper-less expression
    /// statement and the anonymous class/function declarations keep the
    /// historical nameless entries, while a named `export default function`
    /// stays a named declaration entry.
    #[test]
    fn anonymous_default_exports_keep_the_wrapper_and_no_wrapper_contract() {
        let source = "export default 1 + 2;\nexport default class { m() {} }\nexport default function() {}\nexport default function named() {}\n";
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let tree = ItemTree::lower(&parsed);
        assert_eq!(tree.items.len(), 4);
        assert_eq!(tree.items[0].kind, ItemKind::Statement);
        assert_eq!(tree.items[0].name, None);
        assert_eq!(slice(source, tree.items[0].range), "export default 1 + 2;");
        assert_eq!(tree.items[1].name, None);
        assert_eq!(tree.items[1].kind, ItemKind::Class);
        assert_eq!(
            slice(source, tree.items[1].range),
            "export default class { m() {} }"
        );
        assert_eq!(tree.items[2].name, None);
        assert_eq!(tree.items[2].kind, ItemKind::Function);
        assert_eq!(
            slice(source, tree.items[2].range),
            "export default function() {}"
        );
        assert_eq!(tree.items[3].name.as_deref(), Some("named"));
        assert!(tree.items[3].body_range.is_some());
        // Anonymous declarations keep the nameless outline contract: recorded
        // without a body span, whatever their node's braces are.
        assert_eq!(tree.items[1].body_range, None);
        assert_eq!(tree.items[2].body_range, None);
        // Every default row is keyed `default`; the named declaration's row is a
        // `Local` row and the expression's is the nameless local row.
        assert_eq!(tree.exports.len(), 4);
        assert!(tree.exports.iter().all(|row| row.exported == "default"));
    }
}
