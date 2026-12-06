//! Import-aware completion contexts, read off the caret's own CST.
//!
//! Four positions a completion request can land in, and what each one means:
//!
//! * [`ImportCompletionContext::ModuleSpecifier`] — inside the string literal
//!   of a **static** `import … from '…'` / `export … from '…'` declaration (a
//!   side-effect `import '…'` included). A plain string, a template text, a
//!   comment and a dynamic `import('…')` argument are deliberately *not* this
//!   context: the first three are trivia or expressions with no module meaning,
//!   and the last is a call whose argument this server does not resolve.
//! * [`ImportCompletionContext::NamedBinding`] — inside the `{ … }` list of an
//!   import clause, in an **imported-name** position. The alias position of
//!   `import { Remote as Loc| }` is not one (the plan asks for local naming
//!   there, not remote exports).
//! * [`ImportCompletionContext::NamedExportBinding`] — inside the `{ … }` list
//!   of an `export { … } from '…'` re-export.
//! * [`ImportCompletionContext::UnboundName`] — an ordinary identifier use,
//!   with the symbol space the CST says it occupies (a type position, a value
//!   position).
//!
//! Every range here is derived from the clause records the ItemTree lowering
//! stores ([`ImportClause`]/[`ExportClause`]) and the caret's own token stream —
//! never from a search for a quote character or a substring. The replacement
//! range is the exact span a client must overwrite, in byte offsets the feature
//! layer projects to UTF-16 LSP positions.
//!
//! # What is deliberately not a context
//!
//! A member position (`receiver.|`), an object-literal key or type-member name
//! (`{ name: … }`), a comment, a string's text, a template's text, and a
//! reserved word are all `None`: the first two belong to their receiver or
//! their type, and the rest name nothing a module could export.

use crate::analysis::item_tree::{ExportClause, ImportClause, SymbolSpaces};
use crate::analysis::module_graph::{LoadedModule, ModuleGraph, declaration_item};
use crate::analysis::symbol::Namespace;
use crate::resolution::ambient::AmbientNameIndex;
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};

/// A decorator may already be supplied by the SDK without a local binding.
/// Its declaration excludes unrelated same-named module exports, while custom
/// decorators and ordinary uses of the name retain their import candidates.
#[derive(Clone, Copy)]
pub(crate) struct ImportNameContext {
    decorator: bool,
}

impl ImportNameContext {
    pub(crate) fn at(tokens: &[Token], range: TextRange) -> Self {
        let decorator = tokens
            .binary_search_by_key(&range.start(), |token| token.range.start())
            .ok()
            .and_then(|index| index.checked_sub(1))
            .is_some_and(|previous| tokens[previous].kind == TokenKind::At);
        Self { decorator }
    }

    pub(crate) fn is_decorator(self) -> bool {
        self.decorator
    }

    pub(crate) fn allows(
        self,
        ambient: &AmbientNameIndex,
        graph: &ModuleGraph<'_>,
        name: &str,
    ) -> bool {
        if !self.decorator {
            return true;
        }
        let sites = ambient.declarations_of(name);
        if sites.is_empty() {
            return true;
        }
        // A type-only SDK declaration does not bind the decorator's value.
        // Permit a module value only when every known ambient site proves
        // that distinction; an unpublished/recovered site stays ambiguous.
        let declarations = graph.resolve_ambient_group(name);
        declarations.len() == sites.len()
            && declarations.iter().all(|declaration| {
                declaration_item(declaration).is_some_and(|item| {
                    item.spaces.contains(SymbolSpaces::TYPE)
                        && !item.spaces.contains(SymbolSpaces::VALUE)
                })
            })
    }
}

/// Where the caret is, from the import features' point of view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportCompletionContext {
    /// A static module specifier's string content.
    ModuleSpecifier {
        /// The path text typed before the caret, used to filter.
        typed: String,
        /// The untyped text between the caret and the closing quote. A caret
        /// inside an existing specifier still knows the directory named by the
        /// right-hand segments, so completion can list that directory's
        /// children instead of the directory containing the whole literal.
        suffix: String,
        /// The span a client must replace: the whole string content, quotes
        /// excluded.
        replace: TextRange,
    },
    /// An imported-name position of an `import { … }` clause.
    NamedBinding(NamedClausePosition),
    /// An exported-name position of an `export { … } from '…'` clause.
    NamedExportBinding(NamedClausePosition),
    /// An ordinary identifier use that no scope binds (the caller decides
    /// whether it really is unbound).
    UnboundName {
        typed: String,
        replace: TextRange,
        namespace: Namespace,
    },
}

/// What a named-clause position needs to answer: which module's surface, what
/// prefix, what to replace, and which names are already in the clause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedClausePosition {
    /// The specifier the clause names (empty when it names none — then no
    /// remote surface can be resolved and the caller answers nothing).
    pub specifier: String,
    /// The typed prefix.
    pub typed: String,
    /// The span a client must replace: the whole identifier under the caret, or
    /// an empty range in the `{ … }` list.
    pub replace: TextRange,
    /// Whether the clause carries the `type` modifier.
    pub type_only: bool,
    /// The names the clause already pulls, so a repeated entry is not offered.
    /// The entry under the caret is excluded from this list and named by
    /// [`editing`](Self::editing) instead.
    pub already: Vec<String>,
    /// The imported name under the caret. It remains a valid completion even
    /// though the unedited document has already bound it.
    pub editing: Option<String>,
}

/// The caret's position and token stream, as the context classifier reads them.
///
/// A plain value rather than a `Caret`: this module is in `analysis` and must
/// not depend on the feature layer's caret type.
pub struct ImportContextInput<'a> {
    /// The caret file's loaded module (its ItemTree holds the clause records).
    pub file: &'a LoadedModule,
    /// The file's text.
    pub text: &'a str,
    /// The file's tokens.
    pub tokens: &'a [Token],
    /// The caret's byte offset.
    pub offset: TextPosition,
}

/// Classify the caret as one of the four import contexts, or `None`.
///
/// Clause contexts win over the ordinary-name context: a caret inside an
/// import clause's braces is never an unbound-name use, whatever the parser
/// recovered there.
pub fn classify_import_context(input: &ImportContextInput<'_>) -> Option<ImportCompletionContext> {
    let offset = u32::from(input.offset) as usize;
    for clause in &input.file.tree.import_clauses {
        if let Some(position) = module_specifier_position(input, clause.specifier_range, offset) {
            return Some(ImportCompletionContext::ModuleSpecifier {
                typed: position.0,
                suffix: position.1,
                replace: position.2,
            });
        }
        if clause
            .brace_range
            .is_some_and(|range| span_contains(range, offset))
            && let Some(position) = named_binding_position(
                input,
                clause.brace_range,
                clause.type_only,
                &clause.specifier,
                clause
                    .bindings
                    .iter()
                    .filter_map(|binding| match &binding.imported {
                        crate::analysis::item_tree::ImportedName::Named { name, .. } => Some((
                            name.clone(),
                            binding.binding_range,
                            binding.imported_name_range(),
                        )),
                        crate::analysis::item_tree::ImportedName::Default
                        | crate::analysis::item_tree::ImportedName::Namespace => None,
                    })
                    .collect(),
            )
        {
            return Some(ImportCompletionContext::NamedBinding(position));
        }
    }
    for clause in &input.file.tree.export_clauses {
        if let Some(position) = module_specifier_position(input, clause.specifier_range, offset) {
            return Some(ImportCompletionContext::ModuleSpecifier {
                typed: position.0,
                suffix: position.1,
                replace: position.2,
            });
        }
        if clause
            .brace_range
            .is_some_and(|range| span_contains(range, offset))
            && let Some(position) = named_export_position(input, clause)
        {
            return Some(ImportCompletionContext::NamedExportBinding(position));
        }
    }
    unbound_name(input, offset).map(|(typed, replace, namespace)| {
        ImportCompletionContext::UnboundName {
            typed,
            replace,
            namespace,
        }
    })
}

/// Whether `offset` sits inside an `import`/`export` declaration at all.
///
/// The caller uses this to keep completion quiet everywhere inside a clause,
/// including the positions the classifier answers nothing for: a default
/// binding, an alias, or a clause the parser recovered.
pub fn in_clause_declaration(file: &LoadedModule, offset: TextPosition) -> bool {
    let offset = u32::from(offset) as usize;
    file.tree
        .import_clauses
        .iter()
        .any(|clause| clause_declaration_contains(clause, offset))
        || file
            .tree
            .export_clauses
            .iter()
            .any(|clause| export_clause_contains(clause, offset))
}

/// Whether `offset` is on the declared name of an item. Completion at a
/// declaration site names no importable use and would otherwise project the
/// enclosing scope onto the identifier being declared.
pub fn declaration_name_at(input: &ImportContextInput<'_>, offset: usize) -> bool {
    fn symbols_contain(symbols: &[crate::analysis::symbol::Symbol], offset: usize) -> bool {
        symbols.iter().any(|symbol| {
            span_contains_or_at(symbol.name_range, offset)
                || symbols_contain(&symbol.children, offset)
        })
    }
    fn scopes_contain(scope: &crate::analysis::scope::Scope, offset: usize) -> bool {
        symbols_contain(&scope.symbols, offset)
            || scope
                .child_scopes
                .iter()
                .any(|child| scopes_contain(child, offset))
    }
    input
        .file
        .tree
        .items
        .iter()
        .any(|item| span_contains_or_at(item.name_range, offset))
        || scopes_contain(&input.file.scope, offset)
}

fn clause_declaration_contains(clause: &ImportClause, offset: usize) -> bool {
    // The clause's own span is not stored; its specifier and braces are, and a
    // caret between them is inside the declaration. A clause with neither (a
    // malformed bare `import x`) answers false, which is the conservative
    // direction: the caller then treats the position as an ordinary name use.
    clause
        .specifier_range
        .is_some_and(|range| span_contains_or_at(range, offset))
        || clause
            .brace_range
            .is_some_and(|range| span_contains_or_at(range, offset))
        || clause
            .default_binding_range
            .is_some_and(|range| span_contains_or_at(range, offset))
        || clause
            .namespace_binding_range
            .is_some_and(|range| span_contains_or_at(range, offset))
}

fn export_clause_contains(clause: &ExportClause, offset: usize) -> bool {
    clause
        .specifier_range
        .is_some_and(|range| span_contains_or_at(range, offset))
        || clause
            .brace_range
            .is_some_and(|range| span_contains_or_at(range, offset))
        || clause
            .names
            .iter()
            .any(|name| span_contains_or_at(name.entry_range(), offset))
}

/// The typed specifier content and the span to replace, when `offset` sits
/// inside the string token `range` names.
fn module_specifier_position(
    input: &ImportContextInput<'_>,
    range: Option<TextRange>,
    offset: usize,
) -> Option<(String, String, TextRange)> {
    let range = range?;
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    if offset < start || offset > end {
        return None;
    }
    let bytes = input.text.as_bytes();
    let content_start = if matches!(bytes.get(start), Some(b'\'') | Some(b'"')) {
        start + 1
    } else {
        start
    };
    let content_end =
        if end > content_start && matches!(bytes.get(end - 1), Some(b'\'') | Some(b'"')) {
            end - 1
        } else {
            end
        };
    let caret = offset.clamp(content_start, content_end);
    let typed = input.text.get(content_start..caret)?.to_string();
    let suffix = input.text.get(caret..content_end)?.to_string();
    Some((
        typed,
        suffix,
        TextRange::new((content_start as u32).into(), (content_end as u32).into()),
    ))
}

/// The imported-name position of an import clause, when `offset` is one.
///
/// `entries` is `(imported name, binding span, imported-name span)` per named
/// binding. The alias token of an aliased binding answers `None`: the caret
/// there names the *local* binding, and offering the remote surface again is
/// exactly the mis-report the plan forbids.
fn named_binding_position(
    input: &ImportContextInput<'_>,
    brace_range: Option<TextRange>,
    type_only: bool,
    specifier: &str,
    entries: Vec<(String, TextRange, TextRange)>,
) -> Option<NamedClausePosition> {
    let (typed, replace) = clause_prefix(input, brace_range)?;
    let mut already: Vec<String> = Vec::new();
    let mut editing = None;
    for (name, binding_range, imported_range) in &entries {
        let at_imported = span_contains(*imported_range, offset_of(input));
        let at_binding = span_contains(*binding_range, offset_of(input));
        let aliased = binding_range != imported_range;
        if aliased && at_binding && !at_imported {
            // The alias position: a local name is being typed.
            return None;
        }
        if at_imported || at_binding {
            // The entry under the caret is the one being completed. It is not
            // "already imported", but its current spelling remains a valid
            // candidate and must be removed from the file-bound exclusion.
            editing = Some(name.clone());
            continue;
        }
        already.push(name.clone());
    }
    Some(NamedClausePosition {
        specifier: specifier.to_string(),
        typed,
        replace,
        type_only,
        already,
        editing,
    })
}

/// The exported-name position of an `export { … } from '…'` clause.
fn named_export_position(
    input: &ImportContextInput<'_>,
    clause: &ExportClause,
) -> Option<NamedClausePosition> {
    let (typed, replace) = clause_prefix(input, clause.brace_range)?;
    let offset = offset_of(input);
    let mut already = Vec::new();
    let mut editing = None;
    for name in &clause.names {
        let at_name = span_contains(name.name_range, offset);
        let at_alias = name
            .alias_range
            .is_some_and(|range| span_contains(range, offset));
        if at_alias && !at_name {
            // `export { Remote as Loc| }`: the alias is a local spelling.
            return None;
        }
        if at_name || at_alias {
            editing = Some(name.name.clone());
            continue;
        }
        already.push(name.name.clone());
    }
    Some(NamedClausePosition {
        specifier: clause.specifier.clone(),
        typed,
        replace,
        type_only: clause.type_only,
        already,
        editing,
    })
}

/// The prefix and replacement range of a caret inside a `{ … }` clause: the
/// identifier token the caret extends when there is one inside the braces, an
/// empty range at the caret otherwise.
fn clause_prefix(
    input: &ImportContextInput<'_>,
    brace_range: Option<TextRange>,
) -> Option<(String, TextRange)> {
    let brace = brace_range?;
    let offset = offset_of(input);
    if let Some(range) = identifier_at(input, offset)
        && span_contains(brace, range_start(range))
        && let Some(text) = typed_identifier_at(input, range)
    {
        return Some((text, range));
    }
    Some((String::new(), TextRange::empty(input.offset)))
}

/// The ordinary-identifier context: the identifier token under or directly
/// before the caret, when it is a plain name use.
fn unbound_name(
    input: &ImportContextInput<'_>,
    offset: usize,
) -> Option<(String, TextRange, Namespace)> {
    let range = identifier_at(input, offset)?;
    let token = token_text_at(input, range)?;
    if is_reserved_name_word(&token) || is_member_name(input, range) {
        return None;
    }
    // A member position (`receiver.name`) belongs to its receiver.
    if let Some(index) = input
        .tokens
        .iter()
        .position(|candidate| candidate.range == range)
        && index > 0
        && matches!(
            input.tokens[index - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
    {
        return None;
    }
    // The symbol space is read at the identifier's **start**: a caret at the
    // end of `x: T|` has left the type span the token sits in, and asking there
    // would report a value use for a type annotation.
    let namespace = input
        .file
        .namespaces
        .namespace_at(TextPosition::from(u32::from(range.start())));
    Some((typed_identifier_at(input, range)?, range, namespace))
}

/// Whether the identifier is an object-literal key or a type-member name: the
/// next significant token is a `:` that introduces a value, not a ternary's
/// alternative.
///
/// The shapes this rejects are `{ name: … }`, `interface I { name: T }` and a
/// labelled statement — none of which names an importable symbol. The ternary
/// `cond ? name : other` is *not* rejected: its identifier is preceded by `?`,
/// which is the discriminator this checks. A label is not distinguished from
/// an object key (both are `name:` after a statement boundary); the residual is
/// registered in the module docs.
fn is_member_name(input: &ImportContextInput<'_>, range: TextRange) -> bool {
    let Some(index) = input
        .tokens
        .iter()
        .position(|candidate| candidate.range == range)
    else {
        return false;
    };
    let previous_is_question = index > 0 && input.tokens[index - 1].kind == TokenKind::Question;
    if previous_is_question {
        return false;
    }
    matches!(
        input.tokens.get(index + 1).map(|token| token.kind),
        Some(TokenKind::Colon)
    )
}

/// The identifier token at or directly before `offset`: its span.
/// `None` when the token there is not an identifier, in which case the caller's
/// context is not a name use.
///
/// The token **containing** the caret wins; among several (the lexer emits no
/// overlapping tokens, but a recovery stream can hold a zero-width one at the
/// same offset) the innermost, lowest-start token does. With no containing
/// token, the last non-zero-width token ending exactly at the caret is the one
/// the caret is extending.
fn identifier_at(input: &ImportContextInput<'_>, offset: usize) -> Option<TextRange> {
    // Among the **identifier** tokens that touch the caret (contain it, or end
    // exactly at it), the innermost wins, and a token that truly contains the
    // caret wins over one that merely ends there. A punctuation token at the
    // caret (the comma after `{ A|, B }`, say) is not a name and must not stop
    // the identifier before it from answering.
    let token = input
        .tokens
        .iter()
        .filter(|token| token.kind == TokenKind::Ident)
        .filter(|token| {
            let start = u32::from(token.range.start()) as usize;
            let end = u32::from(token.range.end()) as usize;
            start < end && start <= offset && offset <= end
        })
        .min_by_key(|token| {
            let start = u32::from(token.range.start());
            let end = u32::from(token.range.end());
            let contains = u32::from(token.range.start()) as usize <= offset
                && offset < u32::from(token.range.end()) as usize;
            (!contains, end - start, std::cmp::Reverse(start))
        })?;
    Some(token.range)
}

/// The typed part of `range`: the source between its start and the caret.
///
/// Completion filters by characters produced so far. A caret at the first
/// character has typed nothing, one inside the token has typed its left half,
/// and one at the right boundary has typed the whole token. The replacement
/// range remains the complete identifier.
fn typed_identifier_at(input: &ImportContextInput<'_>, range: TextRange) -> Option<String> {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    let caret = offset_of(input).clamp(start, end);
    input.text.get(start..caret).map(str::to_string)
}

/// The token's source text.
fn token_text_at(input: &ImportContextInput<'_>, range: TextRange) -> Option<String> {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    input.text.get(start..end).map(str::to_string)
}

fn offset_of(input: &ImportContextInput<'_>) -> usize {
    u32::from(input.offset) as usize
}

fn range_start(range: TextRange) -> usize {
    u32::from(range.start()) as usize
}

/// Half-open containment: `start <= offset < end`.
fn span_contains(range: TextRange, offset: usize) -> bool {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    start <= offset && offset < end
}

/// Containment that also admits the end offset: a caret directly after a
/// clause's closing brace is still "in" the declaration for suppression
/// purposes.
fn span_contains_or_at(range: TextRange, offset: usize) -> bool {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    start <= offset && offset <= end
}

/// Whether `word` is a reserved word that never names an importable symbol.
///
/// This is the table [`crate::features::caret::is_reserved_word`] re-exports:
/// the words the lexer classifies as identifiers that can neither be navigated
/// to nor completed as a name. It is deliberately not
/// [`crate::syntax::keyword::reserved_word`], which answers a different
/// question (can this word *be* a binding identifier?) and is the smaller set.
pub fn is_reserved_name_word(word: &str) -> bool {
    matches!(
        word,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "implements"
            | "in"
            | "instanceof"
            | "interface"
            | "let"
            | "new"
            | "null"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "static"
            | "struct"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "await"
            | "namespace"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reserved_name_table_covers_the_words_a_clause_cannot_bind() {
        for word in ["const", "class", "import", "return", "this", "true", "null"] {
            assert!(is_reserved_name_word(word), "{word} is not a name");
        }
        for word in ["type", "as", "get", "set", "async", "helper", "UIAbility"] {
            assert!(!is_reserved_name_word(word), "{word} is a usable name");
        }
    }

    #[test]
    fn clause_containment_admits_the_boundary_offset() {
        let range = TextRange::new(3u32.into(), 7u32.into());
        assert!(span_contains_or_at(range, 3));
        assert!(span_contains_or_at(range, 7));
        assert!(!span_contains_or_at(range, 8));
        assert!(span_contains(range, 3));
        assert!(!span_contains(range, 7));
    }
}
