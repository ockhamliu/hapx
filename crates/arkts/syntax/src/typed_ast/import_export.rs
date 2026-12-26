//! Typed views over the module-structure declarations: `import`, `export …
//! from`, and `export =`.
//!
//! The production parser emits these declarations as **flat token runs**: the
//! CST has no `ImportClause`, `ImportSpecifier`, `NamedExports` or
//! `ExportAssignment` wrapper nodes. The views here
//! give that run one structural reading, so the lowering that fills the
//! `ItemTree` import/export tables consumes a typed node instead
//! of carrying a clause reader of its own. They are views, not a second tree:
//! each stores one [`NodeRef`] (an arena handle plus a position) and reads the
//! node's own child tokens through the arena, so no source is re-lexed, no
//! signature string is reparsed and no green subtree is copied.
//!
//! # Shapes and their facts
//!
//! * [`ImportDeclaration::clause`] — one `import` clause: the optional ArkTS
//!   `lazy` modifier, the optional `type` modifier, the
//!   default/namespace/named bindings (each with the space its own element
//!   occupies), the module specifier token, and the `{ … }` span a
//!   position-based consumer edits.
//! * [`ExportClause::cast`] — one `export { … } [from '…']` /
//!   `export * [as ns] from '…'` / `export type …` clause: the named entries,
//!   their `as` aliases, the star shape, the specifier and the `{ … }` span.
//!   A local list (`export { a }`, no specifier) is a clause too — it is the
//!   export table's input — while a declaration modifier (`export const x`) is
//!   not an `ExportDeclaration` node at all. [`ExportClause::spelling_of`]
//!   answers the clause's coarse *spelling* per identifier token (alias side,
//!   published name, local list), which is the fact the occurrence reader
//!   projects; it is not a semantic role.
//! * [`ExportAssignment::identifier`] — the lone identifier of
//!   `export = <identifier>;` (the reference's `ExportAssignment`).
//!
//! Malformed input is read the way the parser left it: missing closers,
//! missing specifiers and dangling `as` keep the visible bindings/names and
//! report `None` only for the token that is really absent. That is the same
//! contract the lowering had while it read tokens directly; the difference is
//! that both the typed view and the lowering now read it in one place.
//!
//! # Why the modifiers are decided here
//!
//! `import type X` versus a default binding named `type`, `import lazy X`
//! versus a default binding named `lazy`, and `{ type X }` versus a name
//! `type` aliased to `X`, are the ambiguous modifier spellings. The parser
//! decides them with [`import_type_modifier`] /
//! [`crate::tree::import_lazy_modifier`] / [`inline_type_modifier`]
//! ([`crate::tree`]). For `lazy` it also marks the consumed modifier token as
//! [`TokenKind::LazyKeyword`], so the view reads the parser's decision rather
//! than the token text (and only an ArkTS parse can carry that marker).

use super::declarations::{ElementSpan, NodeRef, TokenRef};
use crate::keyword::can_start_binding;
use crate::text::TextRange;
use crate::tree::{import_lazy_clause_rejected, import_type_modifier, inline_type_modifier};
use crate::{SyntaxKind, TokenKind};

/// One `import …;` declaration node.
#[derive(Debug, Clone)]
pub struct ImportDeclaration {
    node: NodeRef,
}

impl ImportDeclaration {
    pub fn cast(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::ImportDeclaration).then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The clause reading of this declaration, or `None` when the node does not
    /// start with the `import` keyword (a recovered node the parser produced
    /// around some other expression).
    pub fn clause(&self) -> Option<ImportClause> {
        read_import_clause(&self.node)
    }

    /// Whether the clause carried the `type` modifier (`import type …`), which
    /// narrows every binding it produced.
    pub fn is_type_only(&self) -> bool {
        self.clause().is_some_and(|clause| clause.is_type_only())
    }

    /// Whether the clause carried the ArkTS `lazy` modifier
    /// (`import lazy …`). The modifier changes loading, not the name or space
    /// a binding occupies.
    pub fn is_lazy(&self) -> bool {
        self.clause().is_some_and(|clause| clause.is_lazy())
    }

    /// The declaration's module specifier token (quotes included), when one is
    /// spelled.
    pub fn specifier(&self) -> Option<TokenRef> {
        self.clause().and_then(|clause| clause.specifier())
    }

    /// Every binding the clause produced, in source order.
    pub fn bindings(&self) -> Vec<ImportBinding> {
        self.clause()
            .map(|clause| clause.bindings().to_vec())
            .unwrap_or_default()
    }
}

/// One `import` clause's structural reading.
#[derive(Debug, Clone)]
pub struct ImportClause {
    specifier: Option<TokenRef>,
    brace_range: Option<TextRange>,
    default_binding_range: Option<TextRange>,
    namespace_binding_range: Option<TextRange>,
    lazy: bool,
    type_only: bool,
    bindings: Vec<ImportBinding>,
}

impl ImportClause {
    /// The specifier string token, quotes included.
    pub fn specifier(&self) -> Option<TokenRef> {
        self.specifier.clone()
    }

    /// The specifier token's span, quotes included.
    pub fn specifier_range(&self) -> Option<TextRange> {
        self.specifier.as_ref().map(TokenRef::range)
    }

    /// The `{ … }` span of a named clause; `None` for a default, namespace or
    /// side-effect clause.
    pub fn brace_range(&self) -> Option<TextRange> {
        self.brace_range
    }

    /// Span of the default binding token (`import X from …`), when present.
    pub fn default_binding_range(&self) -> Option<TextRange> {
        self.default_binding_range
    }

    /// Span of the namespace alias token (`import * as ns from …`), when
    /// present.
    pub fn namespace_binding_range(&self) -> Option<TextRange> {
        self.namespace_binding_range
    }

    /// Whether the clause header carried the `type` modifier.
    pub fn is_type_only(&self) -> bool {
        self.type_only
    }

    /// Whether the clause header carried the ArkTS `lazy` modifier.
    pub fn is_lazy(&self) -> bool {
        self.lazy
    }

    pub fn bindings(&self) -> &[ImportBinding] {
        &self.bindings
    }
}

/// What an import binding pulls from the target module.
#[derive(Debug, Clone)]
pub enum ImportedName {
    /// `import name from 'spec'`: the module's default export.
    Default,
    /// `import { name [as alias] } from 'spec'`: the imported-name token.
    Named(TokenRef),
    /// `import * as ns from 'spec'`: the whole target module.
    Namespace,
}

/// One imported binding: the local name token and the imported name it reads.
#[derive(Debug, Clone)]
pub struct ImportBinding {
    binding: TokenRef,
    imported: ImportedName,
    type_only: bool,
}

impl ImportBinding {
    /// The local binding token.
    pub fn binding(&self) -> TokenRef {
        self.binding.clone()
    }

    /// The imported side of the binding.
    pub fn imported(&self) -> &ImportedName {
        &self.imported
    }

    /// Whether this binding is narrowed to its type meaning — by the clause's
    /// `type` modifier or by this element's inline one (`import { type X }`).
    /// The two modifiers compose: either one narrows the element.
    pub fn is_type_only(&self) -> bool {
        self.type_only
    }
}

fn read_import_clause(node: &NodeRef) -> Option<ImportClause> {
    let clause = Clause::new(node.elements());
    let mut index = if clause.word(0) == Some("import") {
        1
    } else {
        return None;
    };
    // The parser marks a consumed `lazy` modifier as `LazyKeyword`; an
    // unmarked `lazy` stays a default binding (`import lazy from …`).
    let lazy = clause.lazy_modifier_at(index);
    if lazy {
        // HAPX rejects a lazy namespace binding (including after a default
        // binding) and a lazy + `type` modifier combination. The parser marks
        // the modifier and recovers the clause but records no binding for
        // those names, so the typed view reads the same shared shape decision
        // and returns the same empty binding list. `type` after `lazy` remains
        // an ordinary default-binding name when it is followed by `from` or a
        // named list (`import lazy type, { X } from …`).
        let rejected = import_lazy_clause_rejected(
            |offset| {
                clause
                    .kind(index + 1 + offset)
                    .zip(clause.text_of(index + 1 + offset))
            },
            can_start_binding,
        );
        if rejected {
            return Some(ImportClause {
                specifier: clause.string_token_from(0),
                brace_range: None,
                default_binding_range: None,
                namespace_binding_range: None,
                lazy,
                type_only: false,
                bindings: Vec::new(),
            });
        }
        index += 1;
    }
    // `import type X from …` / `import type { … }` / `import type * as ns`:
    // the modifier binds nothing and narrows the whole clause.
    let type_only = clause.type_modifier_at(index);
    if type_only {
        index += 1;
    }
    let mut bindings = Vec::new();
    let mut default_binding_range = None;
    let mut namespace_binding_range = None;
    let mut brace_range = None;

    // Default binding: the identifier before a comma/brace/star.
    if clause.kind(index) == Some(TokenKind::Ident)
        && clause.word(index) != Some("as")
        && clause.kind(index + 1) != Some(TokenKind::LBrace)
        && let Some(token) = clause.token(index)
    {
        let binding_range = token.range();
        default_binding_range = Some(binding_range);
        bindings.push(ImportBinding {
            binding: token,
            imported: ImportedName::Default,
            type_only,
        });
        index += 1;
        if clause.kind(index) == Some(TokenKind::Comma) {
            index += 1;
        }
    }

    // Namespace binding: `* as ns`.
    if clause.kind(index) == Some(TokenKind::Star) {
        if clause.word(index + 1) == Some("as")
            && clause.kind(index + 2) == Some(TokenKind::Ident)
            && let Some(token) = clause.token(index + 2)
        {
            namespace_binding_range = Some(token.range());
            bindings.push(ImportBinding {
                binding: token,
                imported: ImportedName::Namespace,
                type_only,
            });
        }
    } else if clause.kind(index) == Some(TokenKind::LBrace) {
        let open = clause.range_of(index).unwrap_or_default();
        let mut close = open;
        index += 1;
        while index < clause.len() && clause.kind(index) != Some(TokenKind::RBrace) {
            // `from` before the closing brace means the list ended without
            // one; the rest is the specifier.
            if clause.word(index) == Some("from") {
                break;
            }
            // An inline `type` narrows this element alone.
            let element_type_only = if clause.inline_type_modifier_at(index) {
                index += 1;
                true
            } else {
                false
            };
            if clause.kind(index) != Some(TokenKind::Ident) {
                index += 1;
                continue;
            }
            let Some(imported_token) = clause.token(index) else {
                break;
            };
            let imported_range = imported_token.range();
            close = imported_range;
            let binding = if clause.word(index + 1) == Some("as")
                && clause.kind(index + 2) == Some(TokenKind::Ident)
            {
                let alias_token = clause
                    .token(index + 2)
                    .expect("the identifier kind and its token agree");
                close = alias_token.range();
                alias_token
            } else {
                imported_token.clone()
            };
            bindings.push(ImportBinding {
                binding,
                imported: ImportedName::Named(imported_token),
                type_only: type_only || element_type_only,
            });
            index += if clause.word(index + 1) == Some("as") {
                3
            } else {
                1
            };
            if clause.kind(index) == Some(TokenKind::Comma) {
                index += 1;
            }
        }
        if clause.kind(index) == Some(TokenKind::RBrace)
            && let Some(close_range) = clause.range_of(index)
        {
            close = close_range;
        }
        brace_range = Some(TextRange::new(open.start(), close.end()));
    }

    // The specifier is the clause's first string token.
    let specifier = clause.string_token_from(0);
    Some(ImportClause {
        specifier,
        brace_range,
        default_binding_range,
        namespace_binding_range,
        lazy,
        type_only,
        bindings,
    })
}

/// One `export { … } [from '…']` / `export * [as ns] from '…'` clause.
///
/// [`ExportClause::cast`] answers `None` for an `ExportDeclaration` node that
/// is not one of those shapes (a recovered node with no `*`/`{` after
/// `export`), and for a star clause with no specifier token at all: both are
/// nodes the lowering has no export-table row for.
#[derive(Debug, Clone)]
pub struct ExportClause {
    node: NodeRef,
    specifier: Option<TokenRef>,
    brace_range: Option<TextRange>,
    type_only: bool,
    star_alias: Option<TokenRef>,
    star: bool,
    names: Vec<ExportSpecifier>,
}

impl ExportClause {
    pub fn cast(node: NodeRef) -> Option<Self> {
        if node.syntax().kind() != SyntaxKind::ExportDeclaration {
            return None;
        }
        read_export_clause(&node)
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The specifier string token, quotes included; `None` for a local
    /// `export { … }` list.
    pub fn specifier(&self) -> Option<TokenRef> {
        self.specifier.clone()
    }

    pub fn specifier_range(&self) -> Option<TextRange> {
        self.specifier.as_ref().map(TokenRef::range)
    }

    /// The `{ … }` span of a named list; `None` for `export * …`.
    pub fn brace_range(&self) -> Option<TextRange> {
        self.brace_range
    }

    /// Whether the clause header carried the `type` modifier.
    pub fn is_type_only(&self) -> bool {
        self.type_only
    }

    /// The alias token of `export * as alias from '…'`.
    pub fn star_alias(&self) -> Option<TokenRef> {
        self.star_alias.clone()
    }

    /// Whether this is `export * …` without an alias (a fallthrough star).
    pub fn is_star(&self) -> bool {
        self.star
    }

    /// The named entries of `export { … }` / `export { … } from '…'`, in
    /// source order.
    pub fn names(&self) -> &[ExportSpecifier] {
        &self.names
    }

    /// The spelling class of one of this clause's own direct tokens: the
    /// occurrence reader only ever asks about identifier tokens, but the span
    /// is matched against **every** direct token of the clause node (a caller
    /// that hands in a keyword or punctuation token gets that token's class
    /// back, `None` only for a span no direct token occupies).
    ///
    /// This is the clause's **spelling contract**, not a semantic role: the
    /// occurrence reader (`analysis::syntax_role` in the language server)
    /// projects it to declaration/reference/undecidable. The three answers are
    /// the clause vocabulary's own:
    ///
    /// * [`ExportSpelling::AliasSide`] — the token follows an `as` keyword.
    ///   That is the alias the clause publishes (and, in a damaged list, the
    ///   token the parser could not attach to a name); it names neither a
    ///   binding of this file nor a reference to one.
    /// * [`ExportSpelling::Published`] — the clause spells `from`, so its
    ///   identifiers publish another module's names (`export { X } from '…'`).
    ///   The test is the **spelling**, kept even when the specifier token is
    ///   missing (`export { X } from`, the truncated re-export): the coarse
    ///   reader has always answered "declares" there, and a rename that
    ///   assumed otherwise would edit a published name it cannot follow.
    /// * [`ExportSpelling::Local`] — a local `export { … }` list: the
    ///   identifier reads the binding it spells.
    ///
    /// `None` when `range` is not a direct token of this clause.
    pub fn spelling_of(&self, range: TextRange) -> Option<ExportSpelling> {
        let tokens = self.tokens();
        let position = tokens.iter().position(|token| token.range() == range)?;
        if position > 0 && tokens[position - 1].text() == "as" {
            return Some(ExportSpelling::AliasSide);
        }
        if tokens.iter().any(|token| token.text() == "from") {
            return Some(ExportSpelling::Published);
        }
        Some(ExportSpelling::Local)
    }

    /// The clause node's direct, non-trivia tokens in source order — the run
    /// the spelling contract above is written over. The accessors read the same
    /// run through [`Clause`]; no second copy of it is kept.
    fn tokens(&self) -> Vec<TokenRef> {
        self.node
            .elements()
            .tokens()
            .map(|(_, token)| token)
            .collect()
    }
}

/// The coarse spelling of one token of an export clause.
///
/// See [`ExportClause::spelling_of`] for the contract. The enum is deliberately
/// about *spelling* — `as` adjacency, a written `from`, a local list — because
/// that is the whole fact the occurrence reader is allowed to read: mapping a
/// clause identifier to the declaration it forwards to is the resolver's job,
/// not the syntax view's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportSpelling {
    /// The token follows an `as` keyword (the published alias side).
    AliasSide,
    /// The clause spells `from`: the identifiers name another module's names.
    Published,
    /// A local `export { … }` list: the identifier reads a local binding.
    Local,
}

/// One `name [as alias]` element of an export list.
#[derive(Debug, Clone)]
pub struct ExportSpecifier {
    name: TokenRef,
    alias: Option<TokenRef>,
    type_only: bool,
}

impl ExportSpecifier {
    /// The name token as spelled before any `as`.
    pub fn name(&self) -> TokenRef {
        self.name.clone()
    }

    /// The alias token, when the element spells `name as alias`.
    pub fn alias(&self) -> Option<TokenRef> {
        self.alias.clone()
    }

    /// The token a consumer sees for this entry: the alias when one is
    /// spelled, the name itself otherwise.
    pub fn effective(&self) -> TokenRef {
        self.alias.clone().unwrap_or_else(|| self.name.clone())
    }

    /// Whether this element carried the inline `type` modifier
    /// (`export { type X }`), narrowing this entry alone.
    pub fn is_type_only(&self) -> bool {
        self.type_only
    }
}

fn read_export_clause(node: &NodeRef) -> Option<ExportClause> {
    let clause = Clause::new(node.elements());
    let mut index = 0;
    // Find `export` (recovered spans may carry decorators before it).
    while index < clause.len() {
        if clause.word(index) == Some("export") {
            break;
        }
        index += 1;
    }
    if index >= clause.len() {
        return None;
    }
    index += 1;
    let mut type_only = false;
    if clause.word(index) == Some("type")
        && matches!(
            clause.kind(index + 1),
            Some(TokenKind::Star | TokenKind::LBrace)
        )
    {
        // `export type { … }` / `export type * from …`: the modifier binds
        // nothing beyond the clause itself.
        type_only = true;
        index += 1;
    }
    if clause.kind(index) == Some(TokenKind::Star) {
        // `export * [as alias] from 'spec'`.
        let specifier = clause.string_token_from(index)?;
        let alias = if clause.word(index + 1) == Some("as")
            && clause.kind(index + 2) == Some(TokenKind::Ident)
        {
            clause.token(index + 2)
        } else {
            None
        };
        return Some(ExportClause {
            node: node.clone(),
            specifier: Some(specifier),
            brace_range: None,
            type_only,
            star: alias.is_none(),
            star_alias: alias,
            names: Vec::new(),
        });
    }
    if clause.kind(index) != Some(TokenKind::LBrace) {
        return None;
    }
    let open = clause.range_of(index).unwrap_or_default();
    let mut close = open;
    index += 1;
    let mut names = Vec::new();
    while index < clause.len() && clause.kind(index) != Some(TokenKind::RBrace) {
        if clause.word(index) == Some("from") {
            break;
        }
        // An inline `type` narrows this entry alone; it is consumed here and
        // never becomes an exported name (`export { type X, Y }`).
        let entry_type_only = if clause.inline_type_modifier_at(index) {
            index += 1;
            true
        } else {
            false
        };
        if clause.kind(index) != Some(TokenKind::Ident) {
            index += 1;
            continue;
        }
        let Some(name) = clause.token(index) else {
            break;
        };
        let name_range = name.range();
        let (alias, entry_close) = if clause.word(index + 1) == Some("as")
            && clause.kind(index + 2) == Some(TokenKind::Ident)
        {
            let Some(alias) = clause.token(index + 2) else {
                break;
            };
            let close = alias.range();
            index += 2;
            (Some(alias), close)
        } else {
            (None, name_range)
        };
        close = entry_close;
        names.push(ExportSpecifier {
            name,
            alias,
            type_only: entry_type_only,
        });
        index += 1;
        if clause.kind(index) == Some(TokenKind::Comma) {
            index += 1;
        }
    }
    if clause.kind(index) == Some(TokenKind::RBrace)
        && let Some(close_range) = clause.range_of(index)
    {
        close = close_range;
    }
    let specifier = clause.string_token_from(index);
    Some(ExportClause {
        node: node.clone(),
        specifier,
        brace_range: Some(TextRange::new(open.start(), close.end())),
        type_only,
        star_alias: None,
        star: false,
        names,
    })
}

/// One `export = <expression>;` node (the reference's `ExportAssignment`).
#[derive(Debug, Clone)]
pub struct ExportAssignment {
    node: NodeRef,
}

impl ExportAssignment {
    pub fn cast(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::ExportAssignment).then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The identifier of a lone `export = <identifier>;`, when the assignment
    /// is exactly that one reference (its terminating `;` aside). An object
    /// literal, call, member path or literal assignment exposes no single
    /// binding and answers `None`.
    pub fn identifier(&self) -> Option<TokenRef> {
        let span = self.node.elements();
        let mut direct = span.tokens().map(|(_, token)| token);
        let export = direct.next()?;
        if export.kind() != SyntaxKind::Token(TokenKind::Ident) || export.text() != "export" {
            return None;
        }
        let equals = direct.next()?;
        if equals.kind() != SyntaxKind::Token(TokenKind::Eq) {
            return None;
        }
        let rest: Vec<TokenRef> = direct.collect();
        let children: Vec<NodeRef> = span.nodes().collect();
        match (children.as_slice(), rest.as_slice()) {
            // The expression is kept as direct tokens (`export = Thing;`).
            ([], [identifier]) if identifier.kind() == SyntaxKind::Token(TokenKind::Ident) => {
                Some(identifier.clone())
            }
            ([], [identifier, semi])
                if identifier.kind() == SyntaxKind::Token(TokenKind::Ident)
                    && semi.kind() == SyntaxKind::Token(TokenKind::Semi) =>
            {
                Some(identifier.clone())
            }
            // The parser wraps the expression in its own node. Only a node
            // whose whole significant content is one identifier is a binding
            // reference; a call, a member path, an operator or a parenthesized
            // expression has more tokens and answers `None`.
            ([expression], rest)
                if expression.syntax().kind() == SyntaxKind::IdentifierExpression
                    && rest
                        .iter()
                        .all(|token| token.kind() == SyntaxKind::Token(TokenKind::Semi))
                    && rest.len() <= 1 =>
            {
                // The whole expression must *be* one identifier. Asking the
                // node kind first is what keeps `export = Thing as X` from
                // reading the `as` **keyword** as the identifier: an
                // `AsExpression` node has that token as its first direct
                // token, so a token-only check would answer `as`.
                let elements = expression.elements();
                let mut tokens = elements.tokens();
                let (_, token) = tokens.next()?;
                if tokens.next().is_some() {
                    return None;
                }
                (token.kind() == SyntaxKind::Token(TokenKind::Ident)).then_some(token)
            }
            _ => None,
        }
    }
}

/// The significant-token cursor the clause readers share. Positions are list
/// positions, not CST slots: the readers address a clause by "token after
/// `import`", exactly the way the reference's parse functions do.
struct Clause {
    tokens: Vec<TokenRef>,
}

impl Clause {
    fn new(span: ElementSpan) -> Self {
        Self {
            tokens: span.tokens().map(|(_, token)| token).collect(),
        }
    }

    fn len(&self) -> usize {
        self.tokens.len()
    }

    fn token(&self, index: usize) -> Option<TokenRef> {
        self.tokens.get(index).cloned()
    }

    fn kind(&self, index: usize) -> Option<TokenKind> {
        match self.tokens.get(index)?.kind() {
            SyntaxKind::Token(kind) => Some(kind),
            _ => None,
        }
    }

    fn text_of(&self, index: usize) -> Option<&str> {
        self.tokens.get(index).map(TokenRef::text)
    }

    fn word(&self, index: usize) -> Option<&str> {
        if self.kind(index) == Some(TokenKind::Ident) {
            self.text_of(index)
        } else {
            None
        }
    }

    fn range_of(&self, index: usize) -> Option<TextRange> {
        self.tokens.get(index).map(TokenRef::range)
    }

    /// The first string token at or after `from`, with the token itself.
    fn string_token_from(&self, from: usize) -> Option<TokenRef> {
        self.tokens[from.min(self.len())..]
            .iter()
            .find(|token| token.kind() == SyntaxKind::Token(TokenKind::String))
            .cloned()
    }

    /// Whether the token at `index` is an import clause's `type` **modifier**
    /// rather than a binding name.
    fn type_modifier_at(&self, index: usize) -> bool {
        self.word(index) == Some("type")
            && import_type_modifier(
                self.kind(index + 1).zip(self.text_of(index + 1)),
                can_start_binding,
            )
    }

    /// Whether the token at `index` is the parser-marked ArkTS `lazy` import
    /// modifier.
    fn lazy_modifier_at(&self, index: usize) -> bool {
        self.kind(index) == Some(TokenKind::LazyKeyword)
    }

    /// Whether the `type` token at `index` is one named element's **inline**
    /// type-only modifier rather than the imported/exported name `type`.
    fn inline_type_modifier_at(&self, index: usize) -> bool {
        self.word(index) == Some("type")
            && inline_type_modifier(|offset| {
                let at = index + 1 + offset;
                match self.kind(at) {
                    None | Some(TokenKind::Comma | TokenKind::RBrace | TokenKind::Eof) => None,
                    Some(kind) => self.text_of(at).map(|text| (kind, text)),
                }
            })
    }
}
