//! Semantic tokens: the absolute classification behind `full`, `range` and the
//! delta model.
//!
//! The server colours an ArkTS file by *semantic identity* — what a token
//! **is** (an interface, a parameter, a property, an ArkUI component, an SDK
//! declaration) rather than only what the Tree-sitter grammar says its shape
//! is. Zed and VS Code keep the grammar as the base colouring and lay these
//! tokens on top; the client decides the blend (`combined`/`full`).
//!
//! # The three requests, and the one classification
//!
//! `textDocument/semanticTokens/full` encodes every token of the document.
//! `textDocument/semanticTokens/range` classifies the same tokens and keeps the
//! ones whose byte span intersects a strictly mapped UTF-16 range — each kept
//! token whole, never clipped. `textDocument/semanticTokens/full/delta` is not a
//! second classifier: it diffs the **absolute** [`RawToken`] sequences (the
//! protocol's relative encoding undone) with the longest common prefix/suffix,
//! then encodes one edit. The session owns the bounded cache of previous
//! answers (`server::semantic_tokens`); this module owns every pure step and
//! holds no cross-request state.
//!
//! # The frozen legend
//!
//! [`legend`] is the single source of truth: the `initialize` capability
//! ([`crate::server::capabilities`]) and the encoder here both read
//! [`TOKEN_TYPES`] / [`TOKEN_MODIFIERS`], so the advertised legend cannot
//! drift from the indices in `SemanticTokens.data`. Every emitted token type is
//! the index of a [`TokenType`] variant, and the legend tests pin the
//! discriminants to the arrays.
//!
//! The type set is the issue's required minimum (namespace, type, class, enum,
//! interface, typeParameter, parameter, property, enumMember, function,
//! method, variable). Two mappings are deliberate and documented:
//!
//! * a `struct` declaration is a [`TokenType::Class`] — in ArkTS a `struct` is
//!   an ArkUI component declaration, which is what "class" means to a reader;
//! * `SymbolKind::Function` inside a **type body** is a [`TokenType::Method`];
//!   the same kind at module/statement scope is a [`TokenType::Function`].
//!
//! # Where the identity comes from
//!
//! Nothing here re-resolves a name. The classification reads the surfaces the
//! rest of the server already owns:
//!
//! * the **binder** ([`crate::analysis::scope`]): a declaration token is the
//!   symbol's own `name_range` in the scope tree; a use token is resolved by
//!   [`lookup_symbol`] — the same lexical lookup the navigation core's anchor
//!   uses — filtered by the occurrence's [`Namespace`]. An import clause
//!   binds its **local alias** there (`import { a as b }` binds `b`), so a
//!   use of an alias resolves like any other in-file name;
//! * the **CST namespace index** ([`NamespaceIndex`]): whether an occurrence is
//!   a type or a value, so `interface Shape {}` and `const Shape = 1` colour
//!   the same spelling by its own space;
//! * the **module graph** ([`ModuleGraph`]): an import binding is resolved by
//!   [`ModuleGraph::resolve_binding`] and an ambient (SDK) name by
//!   [`ModuleGraph::resolve_ambient`], and the resolved declaration's own
//!   symbol kind is projected — the identity `definition`/`hover` report;
//! * the **ItemTree import model**
//!   ([`crate::analysis::item_tree::ImportBinding`]): the alias and
//!   imported-name tokens of an import clause, so the clause itself colours by
//!   the binding's target rather than by the statement ([`import_table`]).
//!   The imported-name token of an `as` alias is not a declaration of the
//!   scope tree, so this table is what names it; the local-alias token is the
//!   binder's own import symbol;
//! * the **ArkUI HIR** ([`ArkUiHir`]): a component callee is the name of a call
//!   with a trailing body, which is the component identity the rest of the
//!   feature layer uses.
//!
//! # JSDoc inline links
//!
//! A documentation comment's `{@link …}` tags are a second identity surface,
//! and they are **not** read here: [`doc_link_tokens`] consumes the shared
//! inline-link model, which
//! parsed and resolved the file's tags once, and projects each resolved entry's
//! own byte ranges. So a link target is coloured by the declaration the model
//! resolved — through the binder's one item-kind table
//! ([`symbol_kind_for_item`]) — rather than by a scan of the comment text, and
//! semantic tokens, Go to Definition and hover cannot disagree
//! about what a tag names.
//!
//! Two shapes are emitted per resolved `module:symbol` target: the **module
//! part** as a `namespace` (a module specifier names a declaration module) and
//! the **symbol part** as the resolved declaration's own kind. A URL, a refused
//! scheme and an unresolved target emit nothing at all; the tag name, the
//! braces and a label stay comment text. The `defaultLibrary` modifier follows
//! the declaration's own file, exactly as a code token's does.
//!
//! # Fail closed
//!
//! A token this layer cannot prove produces **no token**, never a guessed
//! colour. Deliberately uncoloured, each for the reason named:
//!
//! * an unresolved identifier, and an unresolvable import binding (a missing
//!   module or export) — there is no declaration to name;
//! * every configuration document (`.json`/`.json5`): the server
//!   serves that family too and a client asks for tokens per document, so the
//!   answer is an explicit empty set, never tokens an ArkTS classifier derived
//!   from JSON text. The **protocol** entry that answers that empty set is
//!   [`crate::features::routing::document_semantic_tokens`]; the classifier
//!   below only ever classifies a source document (a configuration document has
//!   no source parse, so it answers `None` here);
//! * an identifier a use-site import lookup resolves but whose syntax role the
//!   CST does not prove is a read (an object-literal key or method name, a
//!   member name, a label) — the lexical lookup is role-blind, so
//!   [`Classifier::is_reference`] refuses it rather than bind a same-named
//!   import;
//! * a type-body **member read** (`count` inside a method, without `.`): type
//!   members are document symbols, not lexical bindings, so no proof exists
//!   without the member-resolution machinery; `this.count` is a member
//!   position and *is* coloured `property`;
//! * an object-literal key or method name (`{ key: 1 }`, `{ key() {} }`) and a
//!   destructuring key — property names with no proven declaration;
//! * a decorator name (`@Component`), an annotation declaration, a whole-module
//!   target, and every reserved word;
//! * every `{@link …}` tag the inline-link model did not resolve — a URL, a
//!   refused scheme, and a name no declaration answers — and, inside a resolved
//!   tag, the tag name, the braces and the display label.
//!
//! An object-literal member's **value**, **method body** and **computed key**
//! are ordinary expression nodes, so a read there is proven by its
//! own node and *is* coloured; only the property name itself stays uncoloured,
//! as the bullets above say.
//!
//! # Budget
//!
//! One full request lexes, parses, binds and classifies one document. The
//! classification is one pass over the token stream; in-file uses go through
//! the binder's lexical lookup, and import/ambient names are memoized per
//! request, so a name is resolved at most once. `tests/performance/semantic_tokens.rs`
//! pins the token count, the wall time and a peak-allocation ceiling over a
//! large synthetic file.
//!
//! The JSDoc inline links add **one** query per request
//! ([`AnalysisSnapshot::doc_links_of`]) and no scan of their own: the model is
//! memoized per snapshot, so a repeat request projects the same index instead
//! of parsing and resolving the file's tags again, and the query reads the
//! snapshot's published inputs only, so `provider_reads()` does not move. The
//! projection itself is one pass over the file's entries.
//!
//! One path is superlinear by construction and deliberately narrow: an
//! identifier the lexical lookup resolves to an import binding is proven a
//! read by one [`crate::analysis::syntax_role::role_at`] walk of the CST
//! ([`Classifier::is_reference`]). It is the file's import uses — never every
//! token — and the alternative (colouring a property key as the import) would
//! be a wrong colour, which the fail-closed rule forbids.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use lsp_types::{
    SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokens, SemanticTokensEdit,
    SemanticTokensLegend, SemanticTokensRangeResult, SemanticTokensResult,
};
use sha2::{Digest, Sha256};

use super::lsp_projection::to_lsp_range;
use super::request::RequestContext;
use super::resolver::is_reserved_word;
use crate::analysis::doc_links::DocLinkDecl;
use crate::analysis::module_graph::{LoadedModule, ModuleGraph, ResolvedDeclaration};
use crate::analysis::scope::{Scope, lookup_symbol, symbol_kind_for_item};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::analysis::syntax_role::{SyntaxRole, role_at};
use crate::syntax::TokenKind;
use crate::syntax::green::GreenNode;
use crate::text::{TextPosition, TextRange};

/// The legend's token types, in protocol-index order. This is the **one**
/// declaration of the set: [`TokenType`]'s discriminants index into it and
/// [`crate::server::capabilities`] advertises it through [`legend`].
pub const TOKEN_TYPES: [SemanticTokenType; 12] = [
    SemanticTokenType::NAMESPACE,
    SemanticTokenType::TYPE,
    SemanticTokenType::CLASS,
    SemanticTokenType::ENUM,
    SemanticTokenType::INTERFACE,
    SemanticTokenType::TYPE_PARAMETER,
    SemanticTokenType::PARAMETER,
    SemanticTokenType::PROPERTY,
    SemanticTokenType::ENUM_MEMBER,
    SemanticTokenType::FUNCTION,
    SemanticTokenType::METHOD,
    SemanticTokenType::VARIABLE,
];

/// The legend's token modifiers, in protocol-index order. The bitset the
/// encoder emits is the bit at each entry's index (see
/// `the_modifier_bits_match_the_legend`).
pub const TOKEN_MODIFIERS: [SemanticTokenModifier; 2] = [
    SemanticTokenModifier::DECLARATION,
    SemanticTokenModifier::DEFAULT_LIBRARY,
];

/// The `declaration` modifier's bit: the token is the declared name itself.
const MODIFIER_DECLARATION: u32 = 1 << 0;
/// The `defaultLibrary` modifier's bit: the token resolves into the SDK.
const MODIFIER_DEFAULT_LIBRARY: u32 = 1 << 1;

/// The legend the capability and the encoder share.
pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: TOKEN_TYPES.to_vec(),
        token_modifiers: TOKEN_MODIFIERS.to_vec(),
    }
}

/// The semantic kind of one emitted token, as a legend index. The discriminants
/// are the indices into [`TOKEN_TYPES`], in the same order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TokenType {
    Namespace = 0,
    Type = 1,
    Class = 2,
    Enum = 3,
    Interface = 4,
    TypeParameter = 5,
    Parameter = 6,
    Property = 7,
    EnumMember = 8,
    Function = 9,
    Method = 10,
    Variable = 11,
}

impl TokenType {
    fn index(self) -> u32 {
        self as u32
    }
}

/// One classified token before delta encoding, in the document's own
/// coordinates.
///
/// This is the **absolute** token the delta model diffs: the protocol's
/// relative encoding undone. Equality is protocol-token equality, so two
/// sequences can be compared without the running cursor turning one early row
/// change into a diff of every later token.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RawToken {
    line: u32,
    start: u32,
    length: u32,
    token_type: u32,
    modifiers: u32,
}

/// One classified token together with the byte span that produced it. The byte
/// span is what a range request intersects; it is not part of the token's
/// identity (see [`RawToken`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ClassifiedToken {
    range: TextRange,
    token: RawToken,
}

/// `textDocument/semanticTokens/full` for `uri`: the semantic tokens of the
/// document, or `None` when the snapshot holds no such source document (a URI
/// nothing opened or published), which the protocol answers as `null`.
///
/// This is the **source classifier**, not the protocol route: a configuration
/// document (`.json`/`.json5`) has no source parse and answers `None` here,
/// while [`crate::features::routing::document_semantic_tokens`] — the entry the
/// dispatcher calls — turns that into the protocol's explicit **empty** token
/// set for a document the classifier does not own.
///
/// The result carries a `resultId` derived from the **answer** — the encoded
/// token data plus the legend fingerprint — so a client that supports delta
/// updates can name this answer as its next base. The id cannot be derived from
/// the document text: a token's colour can depend on a cross-file fact (an
/// import binding's target kind, an ambient SDK declaration) that changes while
/// the document text does not, and two different answers must never share an
/// id. The `full/delta` answer and its session cache are the session layer's
/// (`server::semantic_tokens`); this module owns the pure encoding.
pub fn semantic_tokens(snapshot: &AnalysisSnapshot, uri: &str) -> Option<SemanticTokensResult> {
    let tokens = classify(snapshot, uri, None)?;
    let data = encode(&tokens);
    Some(SemanticTokensResult::Tokens(SemanticTokens {
        result_id: Some(result_id_for(&data)),
        data,
    }))
}

/// `textDocument/semanticTokens/range` for `uri`: the tokens that **intersect**
/// `range`, whole, in document order.
///
/// The range is mapped strictly by
/// [`strict_byte_range`](super::caret::strict_byte_range): a position the text
/// does not contain answers an empty set rather than a guessed span, and an
/// empty or reversed span answers nothing. A token whose byte span crosses a
/// boundary is emitted **whole**, never clipped: a range answer returns
/// complete tokens, so a client never receives half a token's identity. A
/// configuration or unclaimed document is handled by the caller's document
/// policy (the protocol answers the empty set), and a source document the
/// snapshot holds no input for answers `None` (the protocol `null`).
pub(crate) fn semantic_tokens_range(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    range: lsp_types::Range,
) -> Option<SemanticTokensRangeResult> {
    let tokens = classify(snapshot, uri, Some(range))?;
    Some(SemanticTokensRangeResult::Tokens(SemanticTokens {
        result_id: None,
        data: encode(&tokens),
    }))
}

/// The document's absolute tokens, or `None` when the snapshot holds no source
/// document for `uri`.
///
/// `range` restricts the classification to tokens whose byte span intersects
/// it; the classifier still proves every token it emits from the document's own
/// surfaces, and a token is never clipped to the range.
fn classify(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    range: Option<lsp_types::Range>,
) -> Option<Vec<RawToken>> {
    let context = RequestContext::new(snapshot);
    let module = context.graph().load_uri(uri)?;
    let doc = &module.document;
    let window = match range {
        Some(range) => match super::caret::strict_byte_range(doc.line_index(), doc.text(), range) {
            Some(window) => Some(window),
            // A span the text does not contain names no token. Answering an
            // empty set keeps the request a query rather than an error, and
            // nothing hashes the whole text for an answer it will not use.
            None => return Some(Vec::new()),
        },
        None => None,
    };
    // The request's lexer memo: the same lex a caret query of this request
    // shares.
    let lexed = context.lexer().lexed(doc);
    let parsed = snapshot.parse_uri(uri);
    let components = component_callees(snapshot, uri, parsed.as_deref());
    let declarations = declaration_table(&module);
    let import_ranges = import_table(&module);
    let classifier = Classifier {
        module: &module,
        graph: context.graph(),
        snapshot,
        root: parsed.as_deref().map(|parsed| &parsed.output.green),
        declarations,
        components,
        import_ranges,
        resolved_imports: RefCell::new(HashMap::new()),
        resolved_ambient: RefCell::new(HashMap::new()),
    };

    let text = doc.text();
    let mut tokens: Vec<RawToken> = Vec::new();
    for (index, token) in lexed.tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident {
            continue;
        }
        if window.is_some_and(|window| !intersects(window, token.range)) {
            continue;
        }
        let Some(identifier) =
            text.get(usize::from(token.range.start())..usize::from(token.range.end()))
        else {
            continue;
        };
        let member = index > 0
            && matches!(
                lexed.tokens[index - 1].kind,
                TokenKind::Dot | TokenKind::QuestionDot
            );
        if let Some(classification) = classifier.classify(token.range, identifier, member)
            && let Some(classified) = raw_token(doc, token.range, classification)
        {
            tokens.push(classified.token);
        }
    }
    // The file's JSDoc inline links: the shared model's own entries, projected
    // onto their precise sub-ranges.
    tokens.extend(
        doc_link_tokens(snapshot, &module.path, doc)
            .into_iter()
            .filter(|classified| window.is_none_or(|window| intersects(window, classified.range)))
            .map(|classified| classified.token),
    );
    tokens.sort_unstable_by_key(|token| (token.line, token.start));
    tokens.dedup_by(|left, right| left.line == right.line && left.start == right.start);

    Some(tokens)
}

/// Whether a token's byte span intersects `window`: the half-open rule, so a
/// token ending exactly at the window's start (or starting at its end) is
/// outside it, and an empty window intersects nothing.
fn intersects(window: TextRange, token: TextRange) -> bool {
    !window.is_empty() && token.start() < window.end() && window.start() < token.end()
}

/// The absolute token sequence the protocol's relative encoding stands for.
///
/// This is the inverse of [`encode`], and it is what the session's delta cache
/// stores: a cached previous answer can be compared with the current one only
/// after the running cursor is undone. Malformed arithmetic saturates rather
/// than panicking; the server encoded the data itself, so saturation is
/// unreachable for a real answer and is a guard, not a policy.
pub(crate) fn absolute_tokens(data: &[SemanticToken]) -> Vec<RawToken> {
    let mut tokens = Vec::with_capacity(data.len());
    let mut line = 0u32;
    let mut start = 0u32;
    for token in data {
        line = line.saturating_add(token.delta_line);
        start = if token.delta_line == 0 {
            start.saturating_add(token.delta_start)
        } else {
            token.delta_start
        };
        tokens.push(RawToken {
            line,
            start,
            length: token.length,
            token_type: token.token_type,
            modifiers: token.token_modifiers_bitset,
        });
    }
    tokens
}

/// The delta between two absolute token sequences: one edit that replaces the
/// changed middle after the longest common prefix and suffix, or `None` when
/// the delta is not **smaller** than the full answer, in which case the caller
/// legally falls back to `full`.
///
/// The diff works on absolute tokens on purpose. Diffing the protocol's
/// relative arrays would let one changed early line shift every later
/// `deltaLine`, turning a one-token edit into a rewrite of the tail. The
/// inserted slice is encoded relative to the token immediately before it (the
/// last token of the common prefix), which is the base the specification's
/// edit application expects; at the array's start it is encoded absolutely.
pub(crate) fn delta_edits(
    previous: &[RawToken],
    next: &[RawToken],
) -> Option<Vec<SemanticTokensEdit>> {
    let prefix = previous
        .iter()
        .zip(next)
        .take_while(|(left, right)| left == right)
        .count();
    // The suffix may not overlap the prefix: `min` bounds it even when the two
    // sequences share their whole shorter side.
    let suffix = previous
        .iter()
        .rev()
        .zip(next.iter().rev())
        .take(previous.len().min(next.len()) - prefix)
        .take_while(|(left, right)| left == right)
        .count();
    if prefix == previous.len() && prefix == next.len() {
        return Some(Vec::new());
    }
    // The token immediately after the changed middle is re-encoded too, when
    // there is one: its flat `deltaLine`/`deltaStart` were relative to the old
    // predecessor, and an edit that spliced only the middle would leave that
    // token pointing past a predecessor the client no longer has. The token
    // itself is unchanged, so the rest of the common suffix stays valid.
    let boundary = usize::from(suffix > 0);
    let inserted = &next[prefix..next.len() - suffix + boundary];
    let deleted = previous.len() - prefix - suffix + boundary;
    // `full` answers `5 * tokens` integers. A delta whose inserted slice is not
    // strictly smaller pays no benefit, and an equal-size edit is not worth a
    // second representation.
    if inserted.len() * 5 >= next.len() * 5 {
        return None;
    }
    let data = if prefix == 0 {
        encode_from(inserted, 0, 0)
    } else {
        let before = next[prefix - 1];
        encode_from(inserted, before.line, before.start)
    };
    Some(vec![SemanticTokensEdit {
        start: u32::try_from(prefix.checked_mul(5)?).ok()?,
        delete_count: u32::try_from(deleted.checked_mul(5)?).ok()?,
        data: (!data.is_empty()).then_some(data),
    }])
}

/// [`encode`] with an explicit starting cursor: the running `(line, start)`
/// the first emitted token is relative to.
fn encode_from(
    tokens: &[RawToken],
    mut previous_line: u32,
    mut previous_start: u32,
) -> Vec<SemanticToken> {
    let mut data = Vec::with_capacity(tokens.len());
    for token in tokens {
        let delta_line = token.line - previous_line;
        let delta_start = if delta_line == 0 {
            token.start - previous_start
        } else {
            token.start
        };
        data.push(SemanticToken {
            delta_line,
            delta_start,
            length: token.length,
            token_type: token.token_type,
            token_modifiers_bitset: token.modifiers,
        });
        previous_line = token.line;
        previous_start = token.start;
    }
    data
}

/// A stable fingerprint of the advertised legend, for the session cache's
/// "legend 版本不匹配" check. The legend is a build-time constant today, so the
/// check only guards a future legend change: a cached answer encoded under one
/// legend must never be the base of a delta encoded under another.
pub(crate) fn legend_fingerprint() -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    for name in TOKEN_TYPES
        .iter()
        .map(SemanticTokenType::as_str)
        .chain(TOKEN_MODIFIERS.iter().map(SemanticTokenModifier::as_str))
    {
        for byte in name.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        // A separator, so `["ab", "c"]` and `["a", "bc"]` cannot collide.
        hash ^= 0xff;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// The name ranges of the ArkUI component calls of the document (a call with a
/// trailing body), read from the ArkUI HIR. Empty when the document's parse
/// config is unavailable, so no component rule applies.
fn component_callees(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    parsed: Option<&crate::analysis::query::ParsedFile>,
) -> HashSet<TextRange> {
    let (Some(parsed), Some(config)) = (parsed, snapshot.parse_config_for_uri(uri)) else {
        return HashSet::new();
    };
    snapshot
        .arkui_hir_of_output(&parsed.output, config)
        .components
        .iter()
        .map(|component| component.name_range)
        .collect()
}

/// One classified token's protocol projection: its line/character/length in
/// UTF-16 units. `None` when the span cannot be projected as a single-line,
/// non-empty token — an identifier never spans lines, so this is a total
/// function for real tokens and a guard against a damaged range.
fn raw_token(
    doc: &crate::text::document::Document,
    range: TextRange,
    classification: Classification,
) -> Option<ClassifiedToken> {
    let projected = to_lsp_range(doc, range);
    if projected.start.line != projected.end.line
        || projected.end.character <= projected.start.character
    {
        return None;
    }
    Some(ClassifiedToken {
        range,
        token: RawToken {
            line: projected.start.line,
            start: projected.start.character,
            length: projected.end.character - projected.start.character,
            token_type: classification.token_type.index(),
            modifiers: classification.modifiers,
        },
    })
}

/// The semantic tokens of one file's JSDoc inline links.
///
/// The links come from the shared inline-link model
/// ([`AnalysisSnapshot::doc_links_of`]) — the one parse and the one resolution
/// of this file's `{@link …}` tags — so nothing here reads the
/// comment text again: an entry's own `symbol_range`/`module_range` is the
/// token span and the resolved declaration's `kind` is the token type. Each
/// rule has a reason:
///
/// * **only a resolved tag produces a token.** A URL, a refused scheme and an
///   unresolved name answer no declaration — the model's own
///   [`names_a_declaration`] predicate says so — and a fabricated colour is
///   what the fail-closed rule forbids;
/// * **only the target's own sub-ranges are emitted**, never the whole tag: the
///   tag name, the braces and the display label stay comment text, so no token
///   overlaps the comment's trivia and a label is never coloured;
/// * **a `module:symbol` target's module part is a `namespace`**, because the
///   specifier names a declaration module — the one standard token type that
///   says so — and it is emitted only for a tag that resolved;
/// * **the symbol part takes the resolved declaration's own kind**, through the
///   binder's one item-kind table ([`symbol_kind_for_item`]) and the legend
///   translation ([`token_type_for_kind`]), so a link target cannot disagree
///   with the declaration it names. A kind this layer deliberately leaves
///   uncoloured (an annotation, an import clause) emits nothing.
///
/// [`names_a_declaration`]:
///     crate::analysis::doc_links::DocLinkOutcome::names_a_declaration
fn doc_link_tokens(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    doc: &crate::text::document::Document,
) -> Vec<ClassifiedToken> {
    let Some(index) = snapshot.doc_links_of(path) else {
        return Vec::new();
    };
    let mut tokens = Vec::new();
    for entry in index.entries() {
        // The model's own "this outcome names a declaration" predicate, and the
        // value it is about read beside it: the two are one fact, and a future
        // divergence between them must degrade to no token rather than to a
        // guess.
        if !entry.outcome.names_a_declaration() {
            continue;
        }
        let Some(declaration) = entry.outcome.declaration() else {
            continue;
        };
        let modifiers = doc_link_modifiers(snapshot, declaration);
        if let Some(range) = entry.link.module_range {
            tokens.extend(range_tokens(
                doc,
                range,
                Classification::new(TokenType::Namespace, modifiers),
            ));
        }
        if let Some(range) = entry.link.symbol_range
            && let Some(token_type) = doc_link_token_type(&declaration.kind)
        {
            tokens.extend(range_tokens(
                doc,
                range,
                Classification::new(token_type, modifiers),
            ));
        }
    }
    tokens
}

/// The token type of one resolved doc-link declaration, from its item kind: the
/// binder's own kind ([`symbol_kind_for_item`]) translated through the legend's
/// one kind table ([`token_type_for_kind`]), so a link target cannot disagree
/// with the declaration it names. `None` for an item kind that declares no name
/// and for a kind this layer deliberately leaves uncoloured.
///
/// `in_type_body` is `false` because the inline-link model reports a
/// declaration's **item kind**, which does not record whether a `function` is a
/// type-body member; a linked method therefore takes `function`, the honest
/// reading of the one fact available, rather than a guessed `method`.
fn doc_link_token_type(kind: &crate::syntax::ast::ItemKind) -> Option<TokenType> {
    symbol_kind_for_item(kind).and_then(|kind| token_type_for_kind(kind, false))
}

/// The modifier bitset of one doc-link target: `defaultLibrary` when the
/// resolved declaration lives in an SDK declaration file, nothing otherwise.
///
/// A link target is a **reference**, never the declaration itself, so the
/// `declaration` modifier is deliberately absent; `defaultLibrary` is the same
/// SDK-vs-project distinction [`Classifier::classification_of_declaration`]
/// sets for a code token, and the two must not disagree about one declaration.
fn doc_link_modifiers(snapshot: &AnalysisSnapshot, declaration: &DocLinkDecl) -> u32 {
    if snapshot.sdk.owns_declaration_path(&declaration.module.path) {
        MODIFIER_DEFAULT_LIBRARY
    } else {
        0
    }
}

/// The protocol tokens of one byte range of `doc`, one per line the range
/// covers, in document order.
///
/// A doc-link target's own text never contains whitespace — the parser ends a
/// target at its first space, tab, break or `|` — so every range handed here is
/// single-line today. The split is nevertheless this projection's rule rather
/// than the parser's promise: a range that does cross a line is emitted as one
/// token per line with UTF-16 columns, a line's terminator (`\n`, or the `\r\n`
/// pair) excluded exactly as the protocol counts it, and a zero-width slice
/// emits nothing rather than an empty token.
fn range_tokens(
    doc: &crate::text::document::Document,
    range: TextRange,
    classification: Classification,
) -> Vec<ClassifiedToken> {
    let projected = to_lsp_range(doc, range);
    let mut tokens = Vec::new();
    for line in projected.start.line..=projected.end.line {
        let start = if line == projected.start.line {
            projected.start.character
        } else {
            0
        };
        let end = if line == projected.end.line {
            projected.end.character
        } else {
            line_units(doc, line)
        };
        if end > start {
            let line_range =
                line_byte_range(doc, range, line, projected.start.line, projected.end.line);
            tokens.push(ClassifiedToken {
                range: line_range,
                token: RawToken {
                    line,
                    start,
                    length: end - start,
                    token_type: classification.token_type.index(),
                    modifiers: classification.modifiers,
                },
            });
        }
    }
    tokens
}

/// The byte span one per-line piece of a multi-line `range` covers: the clipped
/// piece of `range` on `line`, terminator excluded. The piece is what a range
/// request intersects, so a multi-line doc-link token can still answer with the
/// lines the client asked for rather than all of them.
fn line_byte_range(
    doc: &crate::text::document::Document,
    range: TextRange,
    line: u32,
    first_line: u32,
    last_line: u32,
) -> TextRange {
    let index = doc.line_index();
    let Some(line_start) = index.line_start(line) else {
        return range;
    };
    let line_text_end = index
        .line_text(doc.text(), line)
        .map_or(u32::from(line_start), |text| {
            u32::from(line_start) + text.len() as u32
        });
    let start = if line == first_line {
        u32::from(range.start()).max(u32::from(line_start))
    } else {
        u32::from(line_start)
    };
    let end = if line == last_line {
        u32::from(range.end()).min(line_text_end)
    } else {
        line_text_end
    };
    TextRange::new(start.into(), end.into())
}

/// The UTF-16 length of `line`'s own text, its terminator excluded, or `0` for a
/// line this document's index cannot vouch for.
fn line_units(doc: &crate::text::document::Document, line: u32) -> u32 {
    doc.line_index()
        .line_text(doc.text(), line)
        .map_or(0, |text| text.encode_utf16().count() as u32)
}

/// Delta-encode [`RawToken`]s into the protocol's flat 5-tuples. The caller
/// must have sorted and deduplicated them.
fn encode(tokens: &[RawToken]) -> Vec<SemanticToken> {
    encode_from(tokens, 0, 0)
}

/// The `resultId` of one semantic-token answer: the first 16 bytes of
/// SHA-256(legend fingerprint ‖ the encoded token data), hex encoded.
///
/// The **answer** is the identity, not the document text. A token's colour can
/// depend on a cross-file fact — an import binding's target kind, an ambient
/// SDK declaration — and such a change alters the answer while the document
/// text stays byte-identical. A text-derived id would then name two different
/// answers, and a delta base could be silently replaced.
///
/// The id is stable for an identical answer and different for every different
/// answer, so a `previousResultId` resolves to exactly the data it was issued
/// for. It is deliberately **not** a numerically monotonic counter: no session
/// state is required to name an answer, identical repeats keep their id, and
/// the cache's hard bounds make the id space unable to grow with client input.
/// That is the deviation from the issue's wording "resultId 单调" and its
/// safety argument, recorded here and in the PR.
fn result_id_for(data: &[SemanticToken]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(legend_fingerprint().to_be_bytes());
    for token in data {
        for value in [
            token.delta_line,
            token.delta_start,
            token.length,
            token.token_type,
            token.token_modifiers_bitset,
        ] {
            hasher.update(value.to_be_bytes());
        }
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The document's **import token table**, read from the ItemTree the binder
/// lowers ([`crate::analysis::item_tree::ImportBinding`]): each binding's
/// alias token span and its imported-name token span, keyed to the binding's
/// local name.
///
/// The binder binds the local alias, so the alias token is already a
/// declaration of the scope tree ([`SymbolKind::Import`], uncoloured by kind);
/// the imported-name token of an `as` alias is no declaration at all, and this
/// table is what lets the clause colour by the binding's target. Both tokens
/// spell an occurrence of the target: an unaliased clause's two roles share one
/// span, so the second insert is the same entry.
fn import_table(module: &LoadedModule) -> HashMap<TextRange, String> {
    let mut ranges = HashMap::new();
    for binding in &module.tree.imports {
        ranges.insert(binding.binding_range, binding.binding.clone());
        ranges.insert(binding.imported_name_range(), binding.binding.clone());
    }
    ranges
}

/// One classified token: the legend index and the modifier bitset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Classification {
    token_type: TokenType,
    modifiers: u32,
}

impl Classification {
    fn new(token_type: TokenType, modifiers: u32) -> Classification {
        Classification {
            token_type,
            modifiers,
        }
    }

    /// A declaration token: `kind` (or `None` when the kind is deliberately
    /// uncoloured), with the `declaration` modifier.
    fn declaration(kind: SymbolKind, in_type_body: bool) -> Option<Classification> {
        token_type_for_kind(kind, in_type_body)
            .map(|token_type| Classification::new(token_type, MODIFIER_DECLARATION))
    }
}

/// The per-request classifier: the document's identity surfaces plus the
/// per-request resolution memos.
struct Classifier<'a> {
    module: &'a LoadedModule,
    graph: &'a ModuleGraph<'a>,
    snapshot: &'a AnalysisSnapshot,
    /// The document's CST root, for the syntax-role guard
    /// ([`Classifier::is_reference`]).
    root: Option<&'a GreenNode>,
    /// Every declaration token of the file (scope symbols, type-body members,
    /// class-expression members), keyed by its own `name_range`.
    declarations: HashMap<TextRange, Classification>,
    /// The component callee name ranges from the ArkUI HIR.
    components: HashSet<TextRange>,
    /// The alias and imported-name token spans of each import binding, keyed to
    /// the binding's local name (see [`import_table`]).
    import_ranges: HashMap<TextRange, String>,
    /// Import-binding resolutions, keyed by the local name (at most one
    /// resolution per distinct name per request).
    resolved_imports: RefCell<HashMap<String, Option<Classification>>>,
    /// Ambient (SDK) resolutions, keyed by name.
    resolved_ambient: RefCell<HashMap<String, Option<Classification>>>,
}

impl Classifier<'_> {
    /// Classify one identifier token. `member` is whether the token directly
    /// follows a `.`/`?.` (a member position).
    fn classify(&self, range: TextRange, identifier: &str, member: bool) -> Option<Classification> {
        // A declaration's own token is the strongest identity and never needs
        // resolution.
        if let Some(declaration) = self.declarations.get(&range) {
            return Some(*declaration);
        }
        // The alias token of an import binding is the binding's own
        // declaration, and the imported-name token of an `as` alias spells the
        // same target; the ItemTree names both ([`import_table`]).
        if let Some(binding) = self.import_ranges.get(&range) {
            return self.classify_import(binding);
        }
        if is_reserved_word(identifier) {
            return None;
        }
        // A member position (`this.count`, `Text(…).fontSize`, `Color.Red`)
        // names a property. Proving a method/property distinction needs the
        // member-resolution machinery, so the conservative, documented answer
        // is `property` for every member position.
        if member {
            return Some(Classification::new(TokenType::Property, 0));
        }
        let position = TextPosition::from(u32::from(range.start()));
        let namespace = self.module.namespaces.namespace_at(position);
        if let Some(symbol) = lookup_symbol(&self.module.scope, position, identifier, namespace) {
            if symbol.kind == SymbolKind::Import {
                // The binder resolves an import use by the binding's local
                // alias for every clause shape, including `import { a as b }`.
                // The lexical lookup is role-blind — it answers for any token
                // that spells the alias — so the syntax-role guard still
                // decides whether this token is a **read**: an object-literal
                // key that merely spells the alias is refused, not coloured as
                // the import.
                return self.import_use(range, identifier);
            }
            return Classification::declaration(symbol.kind, false).map(|mut classification| {
                // A use is not a declaration; only the modifier differs.
                classification.modifiers = 0;
                classification
            });
        }
        // An ArkUI component callee: the HIR's component identity.
        if self.components.contains(&range) {
            return Some(Classification::new(TokenType::Class, 0));
        }
        // An ambient SDK name the file does not bind (`TextAttribute`,
        // `Hilog`): the declaration-driven identity `definition` reports.
        if let Some(ambient) = self.resolve_ambient(identifier) {
            return Some(ambient);
        }
        // A type position with no declaration is a type reference; a value
        // position with no declaration is unproven and stays uncoloured.
        match namespace {
            Namespace::Type => Some(Classification::new(TokenType::Type, 0)),
            Namespace::Value => None,
        }
    }

    /// The classification of a use site the binder resolved to an import
    /// binding: the target's own kind, but only where the syntax proves the
    /// token is a **read** of the binding ([`Self::is_reference`]). `None` —
    /// fail closed — for an object-literal key, a member name, a label, or a
    /// token the CST does not carry.
    fn import_use(&self, range: TextRange, name: &str) -> Option<Classification> {
        self.is_reference(range)
            .then(|| self.classify_import(name))
            .flatten()
    }

    /// Whether the syntax proves the token at `range` is a **read** of a
    /// binding: an expression use, a type reference, or a re-export specifier
    /// — never a property key, a member name, a declaration name, a label, a
    /// write target or a decorator. This is the crate's one syntax-role
    /// classifier answering
    /// exactly [`SyntaxRole::Reference`].
    ///
    /// The document highlight projects the same answer with one wider kind: it
    /// renders [`SyntaxRole::Member`] as `Read` as well, because a member
    /// access reads the qualifier's surface. The two features therefore differ
    /// on that one role by construction, and the difference is **unobservable**
    /// here only because [`Classifier::classify`] short-circuits every member
    /// position to `property` above, before this guard is reached; the
    /// occurrence this guard sees is never a `Member`. A shared predicate would
    /// have to widen to `Reference | Member` to say the same thing, which would
    /// colour a member as the import if that short-circuit ever moved — so the
    /// dependency is recorded here instead of being hidden in the mapping.
    ///
    /// `false` when the CST does not carry the token or its role is undecidable
    /// — fail closed.
    fn is_reference(&self, range: TextRange) -> bool {
        self.root.is_some_and(|root| {
            role_at(root, &self.module.namespaces, range) == SyntaxRole::Reference
        })
    }

    /// The classification of an import binding's local name: resolve the
    /// binding through the module graph and project the target declaration's
    /// own kind. `None` — fail closed — when the binding does not resolve.
    fn classify_import(&self, name: &str) -> Option<Classification> {
        if let Some(cached) = self.resolved_imports.borrow().get(name) {
            return *cached;
        }
        let resolved = self
            .module
            .tree
            .imports
            .iter()
            .find(|binding| binding.binding == name)
            .and_then(|binding| self.graph.resolve_binding(self.module, binding))
            .and_then(|declaration| self.classification_of_declaration(&declaration));
        self.resolved_imports
            .borrow_mut()
            .insert(name.to_string(), resolved);
        resolved
    }

    /// The classification of an ambient SDK name, through the module graph's
    /// declaration index. `None` when the SDK declares no such name.
    fn resolve_ambient(&self, name: &str) -> Option<Classification> {
        if let Some(cached) = self.resolved_ambient.borrow().get(name) {
            return *cached;
        }
        let resolved = self
            .graph
            .resolve_ambient(name)
            .and_then(|declaration| self.classification_of_declaration(&declaration));
        self.resolved_ambient
            .borrow_mut()
            .insert(name.to_string(), resolved);
        resolved
    }

    /// The classification of a cross-file declaration: its own symbol kind in
    /// its declaring file, or `namespace` for a whole-module (namespace
    /// import) target. A declaration whose kind is deliberately uncoloured
    /// answers `None`.
    ///
    /// The `defaultLibrary` modifier is set when the declaring file is an SDK
    /// declaration (`SdkModel::owns_declaration_path`), which is what makes an
    /// SDK symbol visually distinct from a project symbol of the same kind.
    fn classification_of_declaration(
        &self,
        declaration: &ResolvedDeclaration,
    ) -> Option<Classification> {
        let modifiers = if self
            .snapshot
            .sdk
            .owns_declaration_path(&declaration.file.path)
        {
            MODIFIER_DEFAULT_LIBRARY
        } else {
            0
        };
        if declaration.module_target {
            return Some(Classification::new(TokenType::Namespace, modifiers));
        }
        let symbol = declaration
            .file
            .scope
            .symbols
            .iter()
            .find(|symbol| {
                symbol.name_range == declaration.name_range
                    || symbol.identity == declaration.name_range
            })
            .or_else(|| {
                declaration.name.as_deref().and_then(|name| {
                    declaration
                        .file
                        .scope
                        .symbols
                        .iter()
                        .find(|symbol| symbol.name == name)
                })
            })?;
        token_type_for_kind(symbol.kind, false)
            .map(|token_type| Classification::new(token_type, modifiers))
    }
}

/// The token type of one binder symbol kind. `in_type_body` distinguishes a
/// method (a `function` member of a class/struct/interface) from a function,
/// and a `struct` colours as a class (an ArkTS component declaration).
/// `None` for the kinds this layer deliberately leaves uncoloured (an
/// annotation declaration, an import binding).
fn token_type_for_kind(kind: SymbolKind, in_type_body: bool) -> Option<TokenType> {
    Some(match kind {
        SymbolKind::Namespace | SymbolKind::Module => TokenType::Namespace,
        SymbolKind::TypeAlias => TokenType::Type,
        SymbolKind::Class | SymbolKind::Struct => TokenType::Class,
        SymbolKind::Interface => TokenType::Interface,
        SymbolKind::Enum => TokenType::Enum,
        SymbolKind::EnumMember => TokenType::EnumMember,
        SymbolKind::TypeParameter => TokenType::TypeParameter,
        SymbolKind::Parameter => TokenType::Parameter,
        SymbolKind::Field => TokenType::Property,
        SymbolKind::Function if in_type_body => TokenType::Method,
        SymbolKind::Function => TokenType::Function,
        SymbolKind::Const | SymbolKind::Let | SymbolKind::Var => TokenType::Variable,
        SymbolKind::Annotation | SymbolKind::Import => return None,
    })
}

/// Every declaration token of the loaded module, keyed by its own `name_range`.
/// The first symbol to claim a range wins: a `var` merged into a same-named
/// parameter adopts the parameter's range, and the parameter is the declaration
/// token the file actually spells.
fn declaration_table(module: &LoadedModule) -> HashMap<TextRange, Classification> {
    let mut out = HashMap::new();
    collect_scope_declarations(&module.scope, &mut out);
    for body in module.expression_bodies.iter() {
        // A class expression's members: the body itself is not a scope, so its
        // members are members of a type body.
        collect_member_declarations(&body.children, true, &mut out);
    }
    out
}

/// Collect the declarations of one scope and, recursively, its statement
/// scopes. A scope symbol's `children` are a type body's members when the
/// symbol is a class/struct/interface/annotation.
fn collect_scope_declarations(scope: &Scope, out: &mut HashMap<TextRange, Classification>) {
    for symbol in &scope.symbols {
        insert_declaration(symbol, false, out);
        collect_member_declarations(&symbol.children, is_type_body(symbol), out);
    }
    for child in &scope.child_scopes {
        collect_scope_declarations(child, out);
    }
}

/// Collect the members of one type body (or namespace body) recursively.
/// `in_type_body` says whether the parent is a class/struct/interface/
/// annotation; a `function` member there is a method, while a namespace's
/// `function` member is a function.
fn collect_member_declarations(
    symbols: &[Symbol],
    in_type_body: bool,
    out: &mut HashMap<TextRange, Classification>,
) {
    for symbol in symbols {
        insert_declaration(symbol, in_type_body, out);
        collect_member_declarations(&symbol.children, is_type_body(symbol), out);
    }
}

/// Record one declaration token, first-wins.
fn insert_declaration(
    symbol: &Symbol,
    in_type_body: bool,
    out: &mut HashMap<TextRange, Classification>,
) {
    if let Some(classification) = Classification::declaration(symbol.kind, in_type_body) {
        out.entry(symbol.name_range).or_insert(classification);
    }
}

/// Whether a symbol's children are a **type body's** members (as opposed to a
/// namespace's or module's children).
fn is_type_body(symbol: &Symbol) -> bool {
    matches!(
        symbol.kind,
        SymbolKind::Class | SymbolKind::Struct | SymbolKind::Interface | SymbolKind::Annotation
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The legend array and the discriminants are one source of truth: each
    /// variant's index names exactly the protocol type it claims.
    #[test]
    fn the_legend_matches_the_token_type_indices() {
        for (index, expected) in [
            (TokenType::Namespace, SemanticTokenType::NAMESPACE),
            (TokenType::Type, SemanticTokenType::TYPE),
            (TokenType::Class, SemanticTokenType::CLASS),
            (TokenType::Enum, SemanticTokenType::ENUM),
            (TokenType::Interface, SemanticTokenType::INTERFACE),
            (TokenType::TypeParameter, SemanticTokenType::TYPE_PARAMETER),
            (TokenType::Parameter, SemanticTokenType::PARAMETER),
            (TokenType::Property, SemanticTokenType::PROPERTY),
            (TokenType::EnumMember, SemanticTokenType::ENUM_MEMBER),
            (TokenType::Function, SemanticTokenType::FUNCTION),
            (TokenType::Method, SemanticTokenType::METHOD),
            (TokenType::Variable, SemanticTokenType::VARIABLE),
        ] {
            assert_eq!(
                TOKEN_TYPES[index.index() as usize],
                expected,
                "legend entry {} must be {}",
                index.index(),
                expected.as_str()
            );
        }
        assert_eq!(TOKEN_TYPES.len(), 12, "the legend's type set is pinned");
        assert_eq!(legend().token_types, TOKEN_TYPES);
    }

    /// The modifier bitset is the bit at each modifier's legend index, and the
    /// declaration/defaultLibrary constants are exactly those bits.
    #[test]
    fn the_modifier_bits_match_the_legend() {
        assert_eq!(TOKEN_MODIFIERS[0], SemanticTokenModifier::DECLARATION);
        assert_eq!(TOKEN_MODIFIERS[1], SemanticTokenModifier::DEFAULT_LIBRARY);
        assert_eq!(MODIFIER_DECLARATION, 1 << 0);
        assert_eq!(MODIFIER_DEFAULT_LIBRARY, 1 << 1);
        assert_eq!(legend().token_modifiers, TOKEN_MODIFIERS);
    }

    /// Every classification an encoder can receive names a legend entry.
    #[test]
    fn every_classification_is_inside_the_legend() {
        for kind in [
            SymbolKind::Namespace,
            SymbolKind::Module,
            SymbolKind::TypeAlias,
            SymbolKind::Class,
            SymbolKind::Struct,
            SymbolKind::Interface,
            SymbolKind::Enum,
            SymbolKind::EnumMember,
            SymbolKind::TypeParameter,
            SymbolKind::Parameter,
            SymbolKind::Field,
            SymbolKind::Function,
            SymbolKind::Const,
            SymbolKind::Let,
            SymbolKind::Var,
        ] {
            for in_type_body in [false, true] {
                if let Some(classification) = Classification::declaration(kind, in_type_body) {
                    assert!(
                        (classification.token_type.index() as usize) < TOKEN_TYPES.len(),
                        "{kind:?} escapes the legend"
                    );
                }
            }
        }
    }

    /// Delta encoding is the protocol's running `(line, start)` cursor, and a
    /// new line resets the start to an absolute column.
    #[test]
    fn encoding_uses_a_running_cursor_and_resets_on_a_new_line() {
        let tokens = [
            RawToken {
                line: 0,
                start: 4,
                length: 3,
                token_type: 9,
                modifiers: 1,
            },
            RawToken {
                line: 0,
                start: 10,
                length: 2,
                token_type: 11,
                modifiers: 1,
            },
            RawToken {
                line: 2,
                start: 6,
                length: 5,
                token_type: 4,
                modifiers: 0,
            },
        ];
        let data = encode(&tokens);
        assert_eq!(data.len(), 3);
        assert_eq!(
            data[0],
            SemanticToken {
                delta_line: 0,
                delta_start: 4,
                length: 3,
                token_type: 9,
                token_modifiers_bitset: 1,
            }
        );
        assert_eq!(data[1].delta_line, 0);
        assert_eq!(
            data[1].delta_start, 6,
            "same line: relative to the previous"
        );
        assert_eq!(data[2].delta_line, 2);
        assert_eq!(data[2].delta_start, 6, "new line: absolute column");
    }

    /// The `resultId` is stable for one answer and changes with **any** token
    /// difference, including a type change that keeps line, start and length
    /// identical (the cross-file reclassification shape).
    #[test]
    fn the_result_id_follows_the_answer() {
        let first = encode(&[absolute(0, 0, 5, 9)]);
        let same = encode(&[absolute(0, 0, 5, 9)]);
        let reclassified = encode(&[absolute(0, 0, 5, 11)]);
        let moved = encode(&[absolute(1, 0, 5, 9)]);
        assert_eq!(result_id_for(&first), result_id_for(&same));
        assert_ne!(result_id_for(&first), result_id_for(&reclassified));
        assert_ne!(result_id_for(&first), result_id_for(&moved));
        assert_eq!(result_id_for(&[]).len(), 32);
    }

    /// A `struct` declaration is a class token, and a function member of a type
    /// body is a method while a namespace function stays a function.
    #[test]
    fn struct_and_member_kinds_map_to_the_documented_token_types() {
        assert_eq!(
            token_type_for_kind(SymbolKind::Struct, false),
            Some(TokenType::Class)
        );
        assert_eq!(
            token_type_for_kind(SymbolKind::Function, true),
            Some(TokenType::Method)
        );
        assert_eq!(
            token_type_for_kind(SymbolKind::Function, false),
            Some(TokenType::Function)
        );
        assert_eq!(token_type_for_kind(SymbolKind::Annotation, false), None);
        assert_eq!(token_type_for_kind(SymbolKind::Import, false), None);
    }

    /// A doc-link target takes the binder's own kind for the declaration's item
    /// kind, and an item kind that declares nothing takes no colour. This is
    /// the projection's own half of the "one kind table" rule: it asserts the
    /// mapping the wire tests then see end to end.
    #[test]
    fn doc_link_targets_take_the_binder_item_kinds() {
        use crate::syntax::ast::ItemKind;
        for (kind, expected) in [
            (ItemKind::Namespace, Some(TokenType::Namespace)),
            (ItemKind::Class, Some(TokenType::Class)),
            (ItemKind::Struct, Some(TokenType::Class)),
            (ItemKind::Interface, Some(TokenType::Interface)),
            (ItemKind::Enum, Some(TokenType::Enum)),
            (ItemKind::EnumMember, Some(TokenType::EnumMember)),
            (ItemKind::TypeAlias, Some(TokenType::Type)),
            (ItemKind::Field, Some(TokenType::Property)),
            (ItemKind::Function, Some(TokenType::Function)),
            (ItemKind::ArrowFunction, Some(TokenType::Function)),
            (ItemKind::Const, Some(TokenType::Variable)),
            (ItemKind::Let, Some(TokenType::Variable)),
            (ItemKind::Var, Some(TokenType::Variable)),
            (ItemKind::Annotation, None),
            (ItemKind::Import, None),
            (ItemKind::Statement, None),
            (ItemKind::Expression, None),
        ] {
            assert_eq!(
                doc_link_token_type(&kind),
                expected,
                "{kind:?} must project to {expected:?}"
            );
        }
    }

    /// A range split across lines is one token per line, with UTF-16 columns and
    /// the line terminator excluded — a CRLF break and a non-BMP character
    /// included. A zero-width slice emits nothing.
    #[test]
    fn ranges_split_by_line_and_count_utf16_units() {
        let text = "ab\r\n\u{1F600}c\r\ndef\r\n";
        let document = crate::text::document::Document::new("file:///range.ets", 1, text);
        let classification = Classification::new(TokenType::Property, 0);
        // `b\r\n😀c\r\nde` — from `b` (line 0, column 1) to `e` (line 2,
        // column 2, exclusive): the astral character on line 1 is two UTF-16
        // units, and no token may include its line's `\r\n`.
        let range = TextRange::new(1u32.into(), 13u32.into());
        let tokens: Vec<RawToken> = range_tokens(&document, range, classification)
            .into_iter()
            .map(|classified| classified.token)
            .collect();
        assert_eq!(
            tokens,
            vec![
                RawToken {
                    line: 0,
                    start: 1,
                    length: 1,
                    token_type: TokenType::Property.index(),
                    modifiers: 0,
                },
                RawToken {
                    line: 1,
                    start: 0,
                    length: 3,
                    token_type: TokenType::Property.index(),
                    modifiers: 0,
                },
                RawToken {
                    line: 2,
                    start: 0,
                    length: 2,
                    token_type: TokenType::Property.index(),
                    modifiers: 0,
                },
            ]
        );
        // Each per-line piece owns the byte span of its own line's text, which
        // is what a range request intersects.
        let byte_ranges: Vec<(u32, u32)> = range_tokens(&document, range, classification)
            .into_iter()
            .map(|classified| {
                (
                    u32::from(classified.range.start()),
                    u32::from(classified.range.end()),
                )
            })
            .collect();
        assert_eq!(byte_ranges, vec![(1, 2), (4, 9), (11, 13)]);
        assert!(
            range_tokens(&document, TextRange::empty(4u32.into()), classification).is_empty(),
            "a zero-width range emits no token"
        );
    }

    /// Since all tests below are about the delta model, spell a token short.
    fn absolute(line: u32, start: u32, length: u32, token_type: u32) -> RawToken {
        RawToken {
            line,
            start,
            length,
            token_type,
            modifiers: 0,
        }
    }

    /// A token intersects a half-open window only when the overlap is
    /// non-empty: a token ending exactly at the window's start and one starting
    /// exactly at its end are neighbours, not members, and an empty window
    /// intersects nothing (a caret query is not a range query).
    #[test]
    fn a_range_intersects_only_tokens_it_overlaps() {
        let token = TextRange::new(5u32.into(), 8u32.into());
        assert!(intersects(TextRange::new(0u32.into(), 6u32.into()), token));
        assert!(intersects(TextRange::new(7u32.into(), 9u32.into()), token));
        assert!(intersects(TextRange::new(5u32.into(), 8u32.into()), token));
        assert!(!intersects(TextRange::new(0u32.into(), 5u32.into()), token));
        assert!(!intersects(
            TextRange::new(8u32.into(), 20u32.into()),
            token
        ));
        assert!(!intersects(TextRange::empty(6u32.into()), token));
    }

    /// Decoding is the exact inverse of the protocol's relative encoding.
    #[test]
    fn the_absolute_encoding_round_trips() {
        let tokens = vec![
            absolute(0, 0, 5, 9),
            absolute(0, 7, 3, 11),
            absolute(2, 4, 6, 4),
        ];
        assert_eq!(absolute_tokens(&encode(&tokens)), tokens);
        assert!(absolute_tokens(&[]).is_empty());
    }

    /// Flatten a wire answer the way a client applies edits: five integers per
    /// token, in order.
    fn flat(data: &[SemanticToken]) -> Vec<u32> {
        data.iter()
            .flat_map(|token| {
                [
                    token.delta_line,
                    token.delta_start,
                    token.length,
                    token.token_type,
                    token.token_modifiers_bitset,
                ]
            })
            .collect()
    }

    /// Apply the server's one edit to the previous wire data and decode the
    /// result, exactly as the specification says a client does.
    fn apply_edits(previous: &SemanticTokens, edits: &[SemanticTokensEdit]) -> Vec<RawToken> {
        let mut data = flat(&previous.data);
        for edit in edits.iter().rev() {
            let start = edit.start as usize;
            let deleted = edit.delete_count as usize;
            let inserted = edit.data.as_deref().map_or_else(Vec::new, flat);
            data.splice(start..start + deleted, inserted);
        }
        // The flat array is a relative encoding; decode it through the same
        // chunking the protocol uses.
        let tokens: Vec<SemanticToken> = data
            .chunks_exact(5)
            .map(|chunk| SemanticToken {
                delta_line: chunk[0],
                delta_start: chunk[1],
                length: chunk[2],
                token_type: chunk[3],
                token_modifiers_bitset: chunk[4],
            })
            .collect();
        absolute_tokens(&tokens)
    }

    /// The three success paths — insertion, deletion and reclassification — all
    /// produce an edit whose application is **byte-for-byte** the new full
    /// answer. The diff works on absolute tokens, so a change early in the file
    /// cannot rewrite the tail.
    #[test]
    fn a_delta_applies_to_the_previous_answer_for_every_edit_shape() {
        let previous = SemanticTokens {
            result_id: Some("previous".to_string()),
            data: encode(&[
                absolute(0, 0, 5, 9),
                absolute(0, 7, 3, 11),
                absolute(1, 2, 6, 4),
                absolute(3, 4, 8, 7),
            ]),
        };
        let cases: Vec<(&str, Vec<RawToken>)> = vec![
            (
                "insertion in the middle",
                vec![
                    absolute(0, 0, 5, 9),
                    absolute(0, 7, 3, 11),
                    absolute(1, 2, 6, 4),
                    absolute(2, 2, 1, 6),
                    absolute(3, 4, 8, 7),
                ],
            ),
            (
                "deletion in the middle",
                vec![
                    absolute(0, 0, 5, 9),
                    absolute(0, 7, 3, 11),
                    absolute(3, 4, 8, 7),
                ],
            ),
            (
                "reclassification",
                vec![
                    absolute(0, 0, 5, 9),
                    absolute(0, 7, 3, 11),
                    absolute(1, 2, 6, 5),
                    absolute(3, 4, 8, 7),
                ],
            ),
            (
                "change at the file's first token",
                vec![
                    absolute(0, 0, 2, 9),
                    absolute(0, 7, 3, 11),
                    absolute(1, 2, 6, 4),
                    absolute(3, 4, 8, 7),
                ],
            ),
            (
                "change at the file's last token",
                vec![
                    absolute(0, 0, 5, 9),
                    absolute(0, 7, 3, 11),
                    absolute(1, 2, 6, 4),
                    absolute(3, 4, 8, 12),
                ],
            ),
        ];
        for (name, next) in cases {
            let next = encode(&next);
            let edits = delta_edits(&absolute_tokens(&previous.data), &absolute_tokens(&next))
                .unwrap_or_else(|| panic!("{name}: the delta must be served"));
            assert_eq!(
                apply_edits(&previous, &edits),
                absolute_tokens(&next),
                "{name}: applying the delta must reproduce the new full answer"
            );
            for edit in &edits {
                assert_eq!(edit.start % 5, 0, "{name}: an edit starts at a token");
                assert_eq!(
                    edit.delete_count % 5,
                    0,
                    "{name}: an edit deletes whole tokens"
                );
            }
        }
    }

    /// An unchanged answer is an empty edit list (the client keeps its data),
    /// while a rewrite that is no smaller than `full` is refused so the caller
    /// answers `full`.
    #[test]
    fn a_delta_that_is_not_smaller_falls_back_to_full() {
        let previous = vec![absolute(0, 0, 5, 9), absolute(1, 0, 3, 11)];
        assert_eq!(
            delta_edits(&previous, &previous),
            Some(Vec::new()),
            "no change is the smallest delta"
        );
        let complete_rewrite = vec![absolute(0, 0, 2, 1), absolute(2, 0, 4, 2)];
        assert!(
            delta_edits(&previous, &complete_rewrite).is_none(),
            "a rewrite of every token is not smaller than full"
        );
        assert!(
            delta_edits(&[], &previous).is_none(),
            "with no previous answer there is no base to save anything"
        );
        let appended = vec![
            absolute(0, 0, 5, 9),
            absolute(1, 0, 3, 11),
            absolute(2, 0, 4, 2),
        ];
        assert!(
            delta_edits(&previous, &appended).is_some(),
            "one appended token is a smaller answer"
        );
    }

    /// The legend fingerprint is stable and content-sensitive in its own
    /// construction: two calls agree, and an empty name would change it.
    #[test]
    fn the_legend_fingerprint_is_stable() {
        assert_eq!(legend_fingerprint(), legend_fingerprint());
        assert_ne!(legend_fingerprint(), 0);
    }
}
