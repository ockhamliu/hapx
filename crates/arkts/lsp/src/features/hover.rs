//! Hover (`textDocument/hover`) over the in-file model (design §10.1, gap
//! plan §P5, task package N6 second slice; ArkUI consumer from N7 second
//! slice).
//!
//! The identifier at the requested position resolves against the in-file
//! binder: the first same-named symbol in source order (import symbols
//! included), except that an identifier naming an **import binding** is
//! resolved through the navigation core first, so the hover can describe the
//! declaration in another file (see the cross-file contract below). The
//! hover is a single markdown block in the style of the other
//! features' output: the symbol kind plus name (the `document_symbols`
//! detail text), the decorators applied to the declaration, and — for
//! import symbols — the module specifier the AST exposes. The declaration's
//! own leading JSDoc, when it has one, is rendered between the fenced
//! declaration and the location line: the same declaration-bound documentation
//! the SDK surface renders, so a declaration hovered in its own file and the
//! identical symbol reached across a file boundary agree about their docs.
//! The declaration's `name_range` start is rendered as an LSP position
//! (0-based line, UTF-16 character), and the hover `range` covers the
//! identifier under the cursor so clients can highlight it.
//!
//! # The cross-file contract (task package S2 item 5, S4 hover half)
//!
//! The in-file path above is a *lexical, name-keyed* lookup. An identifier
//! that names an in-file **import binding** needs the module graph instead,
//! because the declaration it ultimately reads can live in another file. The
//! same is true of a name with **no in-file declaration at all**: once the
//! SDK model carries it, an ambient/global name (`Text`, `Column`,
//! `Resource`) resolves in the graph too. So the navigation core is asked
//! whenever the in-file lookup cannot offer a non-import declaration of the
//! name — an in-file import binding, or no in-file symbol of that name. For
//! those cases hover resolves the caret through the request's navigation core
//! ([`RequestContext::navigation`]) and, when the resolved declaration is in
//! another file, describes **that declaration** instead of the import
//! statement. The content contract is:
//!
//! ````text
//! ```ets
//! [@decorator … ]<kind detail> <name>
//! ```
//!
//! [the declaring declaration's bound documentation, when it has any]
//!
//! declared at line <L>, character <C> in <declaring file name>
//! ````
//!
//! * the headline is the resolved declaration's own decorators, kind detail
//!   and name, read from the **declaring file's** symbol tree — never the
//!   import statement's specifier;
//! * the documentation is the declaring declaration's own leading JSDoc, read
//!   from the **declaring file's** text through the same declaration-bound
//!   model the in-file path and the SDK surface render; it is absent when the
//!   declaration leads with none;
//! * the location line is the declaration's own `name_range` start projected
//!   through the **declaring file's** line index. Compared with the in-file
//!   line it carries one extra clause, ` in <file name>`, naming the
//!   declaring file by its **file name** (the last path component). That is
//!   the whole difference: the file name is deliberately not a path, so the
//!   answer is stable under temporary/workspace paths, and there is still
//!   exactly one location line;
//! * the inferred `type:` line, when body inference has one under the caret,
//!   is unchanged and is still read in the **anchor** document — it describes
//!   the expression under the cursor, not the declaration;
//! * the hover `range` still covers the identifier under the cursor in the
//!   anchor document.
//!
//! The resolved declaration is the **first declaration location
//! `textDocument/definition` answers**: hover reads the same anchor and the
//! same declaration-set query definition answers with
//! ([`Navigation::declarations`]), so the two features cannot disagree about
//! *where* a symbol is declared. The target file may be **closed** (a
//! preloaded project file, or an SDK declaration under a frozen input table):
//! its text is read through the snapshot — the module graph's load, never
//! `std::fs` in the query path — so a preloaded snapshot answers with no
//! unbudgeted provider read and a repeated hover reads again at most once.
//!
//! The fallbacks are the failures' contract, not a second answer:
//!
//! * a **local declaration shadows** a same-named import binding, exactly as
//!   navigation resolves it; the in-file rendering then describes the local
//!   declaration and is byte-identical to the pre-cross-file output;
//! * an import binding that does **not** resolve keeps today's
//!   import-statement hover (kind `Import` plus the module specifier) — the
//!   same in-file fallback `definition` performs;
//! * a position whose name the in-file scope declares as a non-import
//!   symbol, or that resolves to no declaration this layer can render, stays
//!   on the in-file path; a position with no identity at all answers `None`.
//!   Fail closed: a declaration this layer cannot name is never invented.
//! * the ArkUI fallbacks keep their order **relative to each other**: the
//!   component-callee summary still runs after a navigation attempt that
//!   named nothing, and the attribute summary still wins over a same-named
//!   in-file field. One refinement is deliberate: a navigation answer that
//!   names a declaration in **another file** (the ambient SDK
//!   `<Component>Attribute` class) wins over the attribute summary, because
//!   the summary is a synthesized convention while the resolved declaration
//!   is a real one.
//!
//! [`Navigation::declarations`]: super::navigation::Navigation::declarations
//!
//! The declaration-set query answers the declaring file's merged declaration
//! group — for an unresolved import binding, its own binding token — and never
//! enumerates a use site, so it never walks the snapshot's file table: a hover
//! that asks the navigation core pays for the declaration it names and for the
//! identity resolution the caret already needed, not for a scan of the project
//! Only a name the in-file scope declares as a non-import symbol skips
//! the graph entirely.
//!
//! When the caret lies inside one of the file's lowered bodies (task N4:
//! top-level declarator initializers and function bodies), the hover
//! additionally appends the inferred type of the expression under the caret
//! — the `display` string of the [`expr_type_in_file`] POD façade, so the
//! feature never re-derives types. A queried type line never replaces or
//! rewords the declaration content: positions outside lowered bodies
//! (import statements, function declaration names, files without top-level
//! bodies) produce byte-identical output to the declaration-only hover.
//! Nothing is shown (`None`) when the position is not on a navigable
//! identifier or the name has no declaration in the file (or in the file
//! navigation resolves it to). Recovery
//! `error`/`unknown` types never surface as hover information.
//!
//! # ArkUI HIR consumer
//!
//! The same parse that feeds the symbol tree is lowered into [`ArkUiHir`],
//! and two positions get a deterministic ArkUI summary:
//!
//! * an **attribute name** (`.width` in a component chain) renders the
//!   attribute, the component it applies to, which side of the trailing body
//!   it was written on, and its argument count. Attribute names are member
//!   positions, so this summary wins over a same-named in-file field — unless
//!   the module graph resolves the member to a **declaration in another
//!   file** (an ambient SDK attribute class), which is the more truthful
//!   answer and wins in turn (see the cross-file contract above);
//! * a **component callee** that has no same-named in-file declaration
//!   renders the component name, whether it has a trailing body, its ordered
//!   attribute names, and the enclosing `@Component`/`@Entry` metadata
//!   headline. A callee that *does* name an in-file declaration keeps the
//!   declaration hover — the declaration is the more useful answer there.
//!
//! Ordinary calls without a trailing block are not ArkUI components, so
//! `Text('hi')` (no block) gets no ArkUI summary here; when the callee is an
//! SDK name (or an SDK member of an SDK name) the declaration-driven surface
//! answer below still applies. No new capability is advertised: this only
//! changes what `textDocument/hover` returns.
//!
//! # SDK type surface (plan item §10.5-5)
//!
//! The last resort before `None` — reached only when the position binds no
//! in-file declaration and the ArkUI summary is silent — is the shared
//! resolver in [`crate::analysis::sdk_surface`]. It renders, from the
//! declaration's own text and with the file identity navigation already
//! reports:
//!
//! * an **ambient name** (`Text` in a page that never imports it) renders
//!   the declaration headline of the `declare const`/`interface`/`namespace`
//!   the SDK publishes for it, plus `declared at line L, character C in
//!   <file>`;
//! * a **member** (`Hilog.info`, `Text('x').fontSize`) renders the member's
//!   kind and declared signature — the receiver is the token before the
//!   `.`/`?.`, and a call receiver (`Text('x').`) is resolved through the
//!   callee's declared return type, never through a curated list;
//! * a **namespace child** (`Hilog.info`) is the same member case, rendered
//!   from the namespace's own declaration.
//!
//! Each of those bodies also carries the declaration's **bound JSDoc** when it
//! has any — the description, its `@param` entries, `@returns`, `@since` and
//! `@deprecated`, with the SDK's machine-readable noise tags (`@syscap`,
//! `@crossplatform`, `@systemapi`, …) filtered out and Markdown specials in
//! the prose escaped. A value renders the documentation of both its own
//! declaration and the type it is annotated with (`declare const Text:
//! TextInterface` documents both), and documentation repeated verbatim across
//! a value's overloads is rendered once. Neither block is cut on the way out:
//! the prose is rendered in full — filtering the noise tags and deduplicating
//! are the only shaping — and **every** published call overload is listed, in
//! source order. Scrolling is the client's business; the server does not
//! re-cut a document it already parsed in full. The only bounds that remain
//! are the resource protections *behind* the content (the input size, the
//! member/heritage/depth traversal bounds the surface reports as
//! [`Degradation`](crate::analysis::sdk_surface::Degradation) instead of
//! hiding), never a display budget on the answer.
//!
//! A name or member the surface cannot resolve, and a surface the resolver
//! could not fully traverse, produce no fabricated output (see
//! [`crate::analysis::sdk_surface::Degradation`]). This branch sits *after*
//! navigation and the ArkUI attribute summary, so any position they already
//! answered keeps its existing output byte-for-byte (pinned by
//! `tests/features/hover.rs`).
//!
//! # Inline links in the rendered documentation
//!
//! Every documentation block this feature renders — the in-file declaration's,
//! the cross-file declaration's, the SDK member's and the SDK value's — goes
//! through [`render_docs_linked`], which consumes the shared
//! [`DocLinkIndex`](crate::analysis::doc_links::DocLinkIndex) of the file the
//! documentation comes from and splices each well-formed `{@link …}` /
//! `{@linkcode …}` / `{@linkplain …}` tag with what the model resolved it to.
//! Nothing here scans for a tag or re-parses a comment: the model's own spans
//! are what a rendering substitutes.
//!
//! Three properties are deliberate, and each one is a contract rather than an
//! implementation detail:
//!
//! * **the declaring file is the resolution origin.** The index is asked for
//!   the file the documentation is written in — the anchor for a local
//!   declaration, the declaration's own file across a boundary, the SDK
//!   declaration's own file for an SDK answer — so an SDK comment's
//!   `./@ohos.uri:uri` resolves among the SDK's declarations even when the
//!   hover was asked from a project page, and the answer does not depend on
//!   where the reader's cursor is;
//! * **a link is what the model proved.** A resolved declaration renders as a
//!   link to that declaration's file with its own line, an `http`/`https` URL
//!   renders as a clickable link, and an unresolved target or a refused scheme
//!   renders as readable text with no link at all — the model's
//!   [`DocLinkOutcome`](crate::analysis::doc_links::DocLinkOutcome) is the only
//!   decision, so a `javascript:`/`command:` target can never be turned into a
//!   link by a renderer;
//! * **nothing is cut and nothing leaks.** The documentation keeps the tags'
//!   filtering and dedup semantics and its full length; the raw
//!   `{@link …}` spelling is what disappears. A label's Markdown specials are
//!   escaped, and a `linkcode` label is a code span whose delimiters are
//!   derived from the label itself, so neither can break the hover's own
//!   Markdown — including the signature fence that precedes the documentation.
//!
//! # One semantic session per request
//!
//! The binder scope and every SDK-surface read come from the request's semantic
//! facade ([`RequestContext::semantics`]): the facade borrows the navigation
//! core's module graph and the request's module memo, so hover opens no second
//! graph, binds no second scope and constructs no bare `SdkSurface`. The
//! declaration identity still comes from the navigation core until the PR-C
//! migration; only the binder and the surface reads moved behind the facade.
//!
//! The rendered **form** follows the client: [`hover`] answers Markdown, and
//! [`hover_as`] answers the markup kind the session negotiated
//! (`textDocument.hover.contentFormat`, see
//! `crate::server::capabilities::negotiate_hover_markup`). A plain-text client
//! gets the same declaration, documentation and inferred type without fence
//! characters, link syntax or escape backslashes — characters it would show
//! literally instead of rendering.

use super::caret::{Caret, is_reserved_word};
use super::lsp_projection::to_lsp_range;
use super::navigation::{Occurrence, symbol_answers_at, visible_declaration_at};
use super::request::RequestContext;
use super::resolver::{Identifier, symbols};
use crate::analysis::arkui::{
    ArkUiHir, AttributeCall, ComponentCall, ComponentMetadata, ExtendDef,
};
use crate::analysis::doc_links::{DocSource, render_docs_linked};
use crate::analysis::infer::expr_type_in_file;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::query::ParsedFile;
use crate::analysis::receiver::{call_callee_name_index, callee_result};
use crate::analysis::sdk_surface::{
    Doc, DocMarkup, ExpressionType, SdkSurface, SurfaceDecl, SurfaceMember, SurfaceType,
    canonical_member_name, extract_doc,
};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::syntax::ast::{Item, ItemKind, Module};
use crate::syntax::tree::first_significant_token;
use crate::syntax::{GreenElement, GreenNode, ParseOutput, SyntaxKind, Token, TokenKind};
use crate::text::document::Document;
use crate::text::{TextPosition, TextRange, uri_to_path};
use std::path::Path;
use std::sync::Arc;

use crate::analysis::applicability::ApplicabilitySession;
use crate::analysis::sdk_surface::ProtectionFacts;

/// `textDocument/hover` for `uri`: a markdown summary of the resolved
/// declaration — in another file when the caret's name resolves through the
/// module graph (an import binding, or an ambient SDK name with no in-file
/// declaration) — plus the inferred type of the expression under the caret when
/// body inference has one, and the ArkUI summary on component/attribute names.
/// `None` when no identifier is under `position` or the name resolves to no
/// declaration.
pub fn hover(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::Hover> {
    hover_as(snapshot, uri, position, lsp_types::MarkupKind::Markdown)
}

/// [`hover`] in the markup kind the client negotiated
///
/// The kind changes **presentation** only: the declaration, its documentation
/// and the inferred type line are the same. A plain-text client reads the
/// readable labels without fence characters, escapes or link syntax; what the
/// documentation *says* is invariant (see
/// [`crate::analysis::doc_links::render_docs_linked`]).
pub fn hover_as(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    markup: lsp_types::MarkupKind,
) -> Option<lsp_types::Hover> {
    let markup = match markup {
        lsp_types::MarkupKind::PlainText => DocMarkup::PlainText,
        lsp_types::MarkupKind::Markdown => DocMarkup::Markdown,
    };
    // The caret's text is the open overlay when the client has it open, else
    // the published input a load froze ([`AnalysisSnapshot::input_document`]);
    // an unpublished path answers `None` (fail closed), never provider IO.
    let input;
    let doc: &Document = match snapshot.document(uri) {
        Some(doc) => doc,
        None => {
            input = snapshot.input_document(uri)?;
            &input
        }
    };
    // The declaring file the hover reads documentation from: the anchor here,
    // the resolved declaration's own file on the cross-file and SDK paths. It
    // is the key the doc-link index is asked for, never the request's URI.
    let anchor_path = uri_to_path(uri);
    // The caret comes from the request context, whose lexer memo the other
    // questions of this request share.
    let context = RequestContext::new(snapshot);
    let semantics = context.semantics();
    let caret = context.caret(doc, position);
    if caret.identifier().is_none()
        && let Some(keyword) = caret
            .word()
            .filter(|word| matches!(word.text.as_str(), "function" | "class"))
        && let Some(index) = caret
            .tokens()
            .iter()
            .position(|token| token.range == keyword.range)
        && let Some(name_token) = caret.tokens()[index + 1..]
            .iter()
            .find(|token| token.kind != TokenKind::Star)
            .filter(|token| token.kind == TokenKind::Ident)
        && let Some(name) = caret
            .text()
            .get(
                u32::from(name_token.range.start()) as usize
                    ..u32::from(name_token.range.end()) as usize,
            )
            .filter(|name| !is_reserved_word(name))
    {
        let main = semantics.graph().load_uri(uri)?;
        let declaration = semantics
            .surface()
            .declaration_at(&main, name_token.range)?;
        let parsed = snapshot.parse_uri(uri)?;
        let binder = semantics.binder_bundle_of_parsed(&parsed);
        let symbol = visible_declaration_at(
            &binder.scope,
            name_token.range.start(),
            name,
            binder.namespaces.namespace_at(name_token.range.start()),
        )?;
        let mut value = code_block(&declaration.headline, markup);
        if let Some(documentation) = symbol_doc(
            doc.text(),
            anchor_path.as_deref(),
            Some(&parsed.output.module),
            symbol,
        )
        .and_then(|source| render_docs_linked(snapshot, &[source], markup))
        {
            value.push_str("\n\n");
            value.push_str(&documentation);
        }
        let start = to_lsp_range(doc, name_token.range).start;
        value.push_str(&format!(
            "\n\ndeclared at line {}, character {}",
            start.line, start.character
        ));
        return Some(markup_hover(doc, keyword.range, value, markup));
    }
    if caret.identifier().is_none()
        && let Some(word) = caret.word().filter(|word| word.text == "this")
    {
        let parsed = snapshot.parse_uri(uri)?;
        return this_expression(&parsed.output.green, word.range)
            .then(|| markup_hover(doc, word.range, code_block("this: this", markup), markup));
    }
    if let Some(identifier) = caret.identifier()
        && crate::analysis::arkui::is_two_way_this(&identifier.text)
    {
        return Some(markup_hover(
            doc,
            identifier.range,
            two_way_binding_documentation(markup),
            markup,
        ));
    }
    let module_specifier = if caret.identifier().is_none()
        && caret.token().is_some_and(|token| {
            token.contains && caret.tokens()[token.index].kind == TokenKind::String
        }) {
        super::definition::static_specifier_target(&context, uri, position)
    } else {
        None
    };
    // A keyword names the declaration it introduces rather than itself: `new`
    // names its constructor's type, and the `export default` pair names the
    // exported value. The reserved-word policy keeps those words out of
    // [`Caret::identifier`], so the answer is read from the target token and
    // the rest of the request treats that token as the caret's name.
    let keyword_target = caret
        .identifier()
        .is_none()
        .then(|| keyword_reference(&caret))
        .flatten();
    let (identifier, literal_key_index) = match caret.identifier().or(keyword_target) {
        Some(identifier) => (identifier, None),
        None => match literal_object_key_identifier(&caret) {
            Some((identifier, index)) => (identifier, Some(index)),
            None => {
                let (range, target) = module_specifier?;
                let target = target?;
                let headline = format!("module {}", target.path.display());
                return Some(markup_hover(
                    doc,
                    range,
                    code_block(&headline, markup),
                    markup,
                ));
            }
        },
    };
    let applicable = context.applicability(uri);
    let hover_args = HoverArgs {
        snapshot,
        applicable: applicable.as_ref(),
        uri,
        identifier: &identifier,
        tokens: caret.tokens(),
        text: caret.text(),
        markup,
    };
    // A key in a call-argument object literal names the parameter type's
    // member, not a same-named lexical or ambient symbol. The navigation core
    // owns both the literal shape and the call projection, so this path is
    // still one semantic session and fails closed unless all candidate
    // signatures name one member declaration.
    let contextual_key_index = literal_key_index
        .or_else(|| identifier_index(caret.tokens(), &identifier))
        .filter(|&index| {
            literal_key_index.is_some()
                || index.checked_sub(1).is_some_and(|before| {
                    matches!(
                        caret.tokens()[before].kind,
                        TokenKind::LBrace | TokenKind::Comma
                    )
                }) && caret
                    .tokens()
                    .get(index + 1)
                    .is_some_and(|after| matches!(after.kind, TokenKind::Colon | TokenKind::LParen))
        });
    if let Some(index) = contextual_key_index
        && let Some(main) = context.graph().load_uri(uri)
    {
        // A quoted key's semantic name excludes its delimiters, while the
        // client-facing hover range covers the whole key token.
        let range = caret
            .tokens()
            .get(index)
            .map_or(identifier.range, |token| token.range);
        match context.navigation().call_contextual_object_key_member(
            &main,
            caret.tokens(),
            index,
            &identifier.text,
            super::navigation::UnionNarrowing::ShapeOnly,
        ) {
            super::navigation::CallContextualKeyMemberResult::Unique(member) => {
                let value =
                    call_contextual_member_value(&hover_args, &semantics.surface(), &member);
                return Some(markup_hover(doc, range, value, markup));
            }
            super::navigation::CallContextualKeyMemberResult::UniqueInline(member) => {
                let value = inline_call_contextual_member_value(&member, markup);
                return Some(markup_hover(doc, range, value, markup));
            }
            super::navigation::CallContextualKeyMemberResult::Inferred(member) => {
                let value = inferred_call_contextual_member_value(&member, markup);
                return Some(markup_hover(doc, range, value, markup));
            }
            super::navigation::CallContextualKeyMemberResult::NoProof => {
                if let Some(value) = context.navigation().inferred_object_literal_property(
                    &main,
                    caret.tokens(),
                    index,
                    &identifier.text,
                ) {
                    let key = caret
                        .tokens()
                        .get(index)
                        .filter(|token| token.kind == crate::syntax::TokenKind::String)
                        .map(|token| token_spelling(caret.text(), token.range))
                        .unwrap_or(identifier.text.as_str());
                    let value = code_block(&format!("(property) {key}: {}", value.ty), markup);
                    return Some(markup_hover(doc, range, value, markup));
                }
            }
        }
    }
    if literal_key_index.is_some() {
        if let Some((range, Some(target))) = &module_specifier {
            let headline = format!("module {}", target.path.display());
            return Some(markup_hover(
                doc,
                *range,
                code_block(&headline, markup),
                markup,
            ));
        }
        return None;
    }
    let config = snapshot.parse_config_for_uri(uri)?;
    let parsed = snapshot.parse_uri(uri)?;
    let binder = semantics.binder_bundle_of_parsed(&parsed);
    let in_file: Vec<&Symbol> = symbols(&binder.scope);
    let declared_here = in_file
        .iter()
        .copied()
        .find(|symbol| symbol.name_range == identifier.range);
    let caret_position = super::caret::offset(doc, position);
    let namespace = binder.namespaces.namespace_at(caret_position);
    let lexical =
        visible_declaration_at(&binder.scope, caret_position, &identifier.text, namespace);

    // A type-only import binding (`import type { X }`, `import { type X }`,
    // `import type * as ns`) introduces no value, so a **value** occurrence
    // must fail closed rather than describe a declaration the caret's binding
    // does not offer. The type diagnostics stage reports the use itself
    // (TS 2693 / TS 1361); the hover answers nothing, through the same shared
    // gate the navigation core refuses with. A type position, an ordinary
    // clause and the clause's own tokens are untouched by the gate.
    if hidden_import_binding(
        &semantics,
        uri,
        &identifier,
        caret.tokens(),
        caret.text(),
        &in_file,
    ) {
        return None;
    }

    // A **union (or intersection) receiver's** member belongs to the operator
    // type, not to an in-file name: the member face the shared type surface
    // folds is the only answer — the same face `completion` lists and the
    // navigation family reads. A face without the name answers nothing (TS2339)
    // rather than the first constituent's declaration, the partial answer
    // forbids.
    let explicit_receiver_end = member_receiver_end(caret.tokens(), &identifier);
    let omitted_receiver = explicit_receiver_end.is_some()
        && super::navigation::has_omitted_receiver(&parsed.output.green, identifier.range);
    let receiver_end = (!omitted_receiver)
        .then_some(explicit_receiver_end)
        .flatten();
    let receiver = receiver_end.and_then(|end| {
        let main = semantics.graph().load_uri(uri)?;
        semantics
            .surface()
            .project_expression(&main, caret.text(), caret.tokens(), end)
    });
    let compound_receiver = receiver.as_ref().is_some_and(|value| {
        matches!(
            value.ty,
            SurfaceType::Union(_) | SurfaceType::Intersection(_)
        )
    });
    let member = receiver
        .as_ref()
        .and_then(|value| value.members.member(&identifier.text).cloned());
    // A member of an `any` receiver has the type `any`: the model proves the
    // intrinsic, so the answer is the type alone (what the official server
    // renders), and a receiver the surface cannot project still fails closed.
    if receiver
        .as_ref()
        .is_some_and(|value| intrinsic_any(&value.ty))
    {
        return Some(markup_hover(
            doc,
            identifier.range,
            code_block("any", markup),
            markup,
        ));
    }
    if compound_receiver {
        let value = sdk_member_value(&hover_args, &semantics.surface(), member.as_ref()?, true);
        return Some(markup_hover(doc, identifier.range, value, markup));
    }
    if omitted_receiver
        && let Some(index) = identifier_index(caret.tokens(), &identifier)
        && index
            .checked_sub(1)
            .is_some_and(|dot| caret.tokens()[dot].kind == TokenKind::Dot)
        && let Some(main) = context.graph().load_uri(uri)
        && let Some(member) = context.navigation().implicit_attribute_member(
            &main,
            caret.tokens(),
            index,
            &identifier.text,
            false,
        )
    {
        let value = sdk_member_value(&hover_args, &semantics.surface(), &member, true);
        return Some(markup_hover(doc, identifier.range, value, markup));
    }

    // The cross-file and ambient questions share one trigger: ask the
    // navigation core when the in-file lookup cannot offer a non-import
    // declaration — the name is an in-file import binding, or no in-file symbol
    // spells it at all (an ambient/global SDK name; with an empty SDK the answer
    // is `None`). The answer is the declaration location definition reads.
    //
    // A **member position** (`this.count`, `Box.run`) asks it too when the
    // anchor file spells the name more than once: the name lookup answers the
    // first body, while the navigation core proves which body the receiver is
    // and the resolved range selects the symbol below. A name the
    // file spells once stays on the historical name-keyed path, which also keeps
    // member positions out of the receiver proofs a cyclic alias makes
    // expensive.
    let ambiguous_member = receiver_end.is_some()
        && in_file
            .iter()
            .filter(|symbol| symbol.name == identifier.text)
            .count()
            > 1;
    let resolved = if ambiguous_member
        || (lexical.is_none() && needs_navigation(&in_file, &identifier.text))
    {
        navigation_declaration(&context, uri, position)
    } else {
        None
    };

    // A declaration in another file is rendered from *that* file, not from the
    // import statement here. A same-file answer (a local declaration shadowing
    // the import, or the unresolved import's binding token) renders in-file.
    if let Some((declaration, anchor)) = &resolved
        && declaration.uri != anchor.uri
    {
        // An SDK-owned declaration renders from the shared declaration surface:
        // the declared value type, bounded call overloads, the returned
        // attribute type, the owner-qualified member and the bound
        // documentation. The surface is asked for a **member** position and for
        // a bare name the anchor module does not bind; an import binding keeps
        // the lighter cross-file rendering.
        let resolved_target = context.graph().load_uri(&declaration.uri);
        let sdk_owned = resolved_target
            .as_ref()
            .is_some_and(|file| snapshot.sdk.owns_declaration_path(&file.path));
        let bound_in_file = in_file.iter().any(|symbol| symbol.name == identifier.text);
        let anchor_import = in_file
            .iter()
            .any(|symbol| symbol.name == identifier.text && symbol.kind == SymbolKind::Import);
        let merged_value_site = resolved_target.as_ref().is_some_and(|target| {
            semantics
                .surface()
                .resolve_group_in(target, &identifier.text)
                .into_iter()
                .any(|declaration| is_value_declaration(declaration.kind))
        });
        if sdk_owned
            && (!bound_in_file || receiver_end.is_some() || merged_value_site)
            && let Some(value) = sdk_surface_value(
                &hover_args,
                &semantics,
                receiver_end.is_some(),
                member.as_ref(),
            )
        {
            return Some(markup_hover(doc, identifier.range, value, markup));
        }
        if let Some(value) = cross_file_value(&hover_args, &semantics, declaration, anchor_import) {
            return Some(markup_hover(doc, identifier.range, value, markup));
        }
    }

    // The ArkUI summaries can only answer for a name token the parse proves to
    // be one (see `arkui_candidate`); every other position — a lexical
    // declaration, a module specifier, an ordinary expression identifier — is
    // answered without lowering the whole file.
    let hir = arkui_candidate(&parsed.output, caret.tokens(), &identifier)
        .then(|| snapshot.arkui_hir_of(&parsed, config));
    if let Some(hir) = &hir
        && let Some(value) =
            attribute_hover(hir, doc.text(), &identifier.text, identifier.range, markup)
    {
        return Some(markup_hover(doc, identifier.range, value, markup));
    }

    // The declaration the caret actually binds wins over the first same-named
    // symbol in source order: a local declaration shadows an import binding,
    // and for an unresolved import the navigation answer is the binding token.
    // A declaration's own token names that exact symbol even when another
    // owner declares the same member name.
    // The name lookup is the historical fallback for positions navigation does
    // not answer.
    let symbol = declared_here
        .or_else(|| {
            resolved.as_ref().and_then(|(declaration, _)| {
                in_file
                    .iter()
                    .copied()
                    .find(|symbol| symbol.name_range == declaration.range)
                    .or_else(|| lexical.filter(|symbol| symbol.name_range == declaration.range))
            })
        })
        .or_else(|| receiver_end.is_none().then_some(lexical).flatten())
        .or_else(|| {
            lexical_member_fallback(
                &semantics,
                uri,
                &identifier,
                caret.tokens(),
                caret.text(),
                &in_file,
            )
        });
    let Some(symbol) = symbol else {
        // No in-file declaration: a component callee still has a useful ArkUI
        // answer, and an SDK name/member gets the declaration-driven answer.
        if let Some(hir) = &hir
            && let Some(value) = component_hover(hir, &identifier.text, identifier.range, markup)
        {
            return Some(markup_hover(doc, identifier.range, value, markup));
        }
        if let Some(value) = sdk_surface_value(
            &hover_args,
            &semantics,
            receiver_end.is_some(),
            member.as_ref(),
        ) {
            return Some(markup_hover(doc, identifier.range, value, markup));
        }
        // `undefined` is an ECMAScript global **value**, not a project or SDK
        // declaration, so the declaration-driven lookup has nothing to name.
        // The official server renders that implicit global as `var undefined`;
        // a member position keeps its own answer above, and a **type** position
        // spells the undefined *type*, which official leaves unanswered. The
        // occurrence's namespace is the file's own syntactic classification, so
        // neither a name nor a file is special-cased here.
        if receiver_end.is_some() || identifier.text != "undefined" {
            return None;
        }
        let occurrence = TextPosition::new(u32::from(identifier.range.start()));
        if binder.namespaces.namespace_at(occurrence) == Namespace::Type {
            return None;
        }
        return Some(markup_hover(
            doc,
            identifier.range,
            code_block("var undefined", markup),
            markup,
        ));
    };
    let specifier = if symbol.kind == SymbolKind::Import {
        import_specifier(&parsed.output.module, symbol)
    } else {
        None
    };
    let annotation = declaration_annotation_suffix(symbol, caret.tokens(), caret.text());
    let inferred = inferred_type(snapshot, uri, identifier.range.start());
    let scalar_declaration = matches!(
        symbol.kind,
        SymbolKind::Var | SymbolKind::Let | SymbolKind::Const | SymbolKind::Parameter
    );
    let headline = crate::analysis::sdk_surface::enclosing_type_member(
        &parsed.output.module.items,
        symbol.name_range,
    )
    .and_then(|(owner, member)| {
        crate::analysis::sdk_surface::render_type_member_headline(doc.text(), owner, member)
    })
    .unwrap_or_else(|| {
        let mut headline = declaration_headline(symbol, specifier);
        if let Some(annotation) = annotation {
            headline.push_str(annotation);
        } else if scalar_declaration && let Some(display) = &inferred {
            headline.push_str(": ");
            headline.push_str(display);
        }
        headline
    });
    let start = to_lsp_range(doc, symbol.name_range).start;
    let mut value = code_block(&headline, markup);
    // The declaration-bound documentation, read from the anchor file's own text
    // at the symbol's span — the same model the SDK surface renders, so same-file
    // and cross-file answers cannot disagree. Its inline links resolve in the
    // declaring file.
    let documentation = symbol_doc(
        doc.text(),
        anchor_path.as_deref(),
        Some(&parsed.output.module),
        symbol,
    )
    .and_then(|source| render_docs_linked(snapshot, &[source], markup))
    .or_else(|| inherited_member_document(snapshot, &parsed, uri, &semantics, symbol, markup));
    if let Some(documentation) = documentation {
        value.push_str("\n\n");
        value.push_str(&documentation);
    }
    value.push_str(&format!(
        "\n\ndeclared at line {}, character {}",
        start.line, start.character
    ));
    // The inferred type under the caret, queried at the identifier's start so
    // the answer does not depend on the caret column; `None` outside lowered
    // bodies, where the hover stays declaration-only.
    if !scalar_declaration && let Some(display) = inferred {
        value.push_str("\n\ntype: ");
        value.push_str(&display);
    }
    Some(markup_hover(doc, identifier.range, value, markup))
}

fn inline_call_contextual_member_value(
    member: &crate::analysis::sdk_surface::SurfaceMemberShape,
    markup: DocMarkup,
) -> String {
    let optional = if member.optional { "?" } else { "" };
    let detail = match (&member.ty, member.method) {
        (crate::analysis::sdk_surface::SurfaceType::Function { parameters, ret }, true) => {
            format!(
                "{}{optional}({}): {}",
                member.name,
                parameters
                    .iter()
                    .map(crate::analysis::sdk_surface::SurfaceType::display)
                    .collect::<Vec<_>>()
                    .join(", "),
                ret.display()
            )
        }
        _ => format!("{}{optional}: {}", member.name, member.ty.display()),
    };
    code_block(&format!("(property) {detail}"), markup)
}

/// The lexical, **name-keyed** fallback: the first in-file symbol spelling the
/// caret's name. It is the historical answer for a position navigation does not
/// resolve, and it is blind to the receiver — which is why it must ask the
/// shared receiver conclusion before answering a **member** position.
///
/// `make().run()` names `run`, and some in-file `Box` declares it, so the
/// name-keyed lookup answers `Box.run` for a `Promise<Box>` receiver — while
/// `definition`, `references`, `rename` and `prepareRename` refuse that access
/// and `completion` lists no member. The fallback therefore answers nothing when
/// the receiver is a wrapper the model does not project through
/// ([`crate::analysis::receiver`]).
///
/// A **proved-absent two-way member** is refused for the same reason: when
/// the receiver is `$$this` and the complete component instance surface does
/// not carry the caret's name (and the name is not supplied by the implicit
/// `Object` prototype), the read has no declaration to answer — the check
/// reports TS 2339 and `definition` answers nothing — so a same-named
/// declaration of the file must not be substituted. Every surface that cannot
/// prove absence keeps the historical lookup.
///
/// Only the **wrapped** and **proved-absent two-way** receivers are refused:
/// an unqualified name, a receiver this layer cannot project, and a call
/// result of its declared type keep the historical lookup.
fn lexical_member_fallback<'a>(
    semantics: &Semantics<'_, '_>,
    uri: &str,
    identifier: &Identifier,
    tokens: &[Token],
    text: &str,
    in_file: &[&'a Symbol],
) -> Option<&'a Symbol> {
    if let Some(receiver_end) = member_receiver_end(tokens, identifier)
        && (wrapped_receiver(semantics, uri, tokens, text, receiver_end, in_file)
            || two_way_member_is_absent(
                semantics,
                uri,
                tokens,
                text,
                receiver_end,
                &identifier.text,
            ))
    {
        return None;
    }
    in_file
        .iter()
        .copied()
        .find(|symbol| symbol.name == identifier.text)
}

/// Whether the `$$this` receiver ending at `tokens[receiver_end]` is a complete
/// component instance surface that proves `member` absent.
///
/// A missing two-way member must not fall back to a same-named declaration of
/// the file: the check ([`crate::analysis::two_way_binding`]) reports TS 2339
/// for that read, and `definition` already answers nothing. `false` for every
/// other receiver and for every surface that cannot prove absence, so the
/// historical fallback is unchanged where the model is not certain.
fn two_way_member_is_absent(
    semantics: &Semantics<'_, '_>,
    uri: &str,
    tokens: &[Token],
    text: &str,
    receiver_end: usize,
    member: &str,
) -> bool {
    let Some(receiver) = tokens
        .get(receiver_end)
        .map(|token| token_spelling(text, token.range))
    else {
        return false;
    };
    if !crate::analysis::arkui::is_two_way_this(receiver) {
        return false;
    }
    let Some(main) = semantics.graph().load_uri(uri) else {
        return false;
    };
    let Some(projection) =
        semantics
            .surface()
            .project_expression(&main, text, tokens, receiver_end)
    else {
        return false;
    };
    crate::analysis::two_way_binding::proves_member_absent(&projection, member)
}

/// Whether the anchor file binds **the name the caret's answer would go
/// through** — the caret's occurrence, or the head of the member chain
/// (`ns.Widget`'s `ns`) — by an import binding that does not answer that
/// occurrence, so the hover must fail closed.
///
/// The question is the shared gate's ([`symbol_answers_at`],
/// [`ImportBinding::introduces_value`], the scope's shadowing rule): only an
/// [`SymbolKind::Import`] candidate can be refused, and a file the graph cannot
/// load keeps the historical answer rather than failing closed on a read error.
///
/// The **binder read comes first, and the graph only when it can matter**: a
/// file that binds neither name as an import answers `false` without loading the
/// module graph, the in-file cost contract a same-file declaration hover has
/// (`a_same_file_declaration_hover_pays_no_module_load` in
/// `tests/features/hover_declaration_scope.rs`). The head check keeps hover
/// consistent with definition, references and rename on a qualified spelling:
/// `ns.Widget` names no value member because `ns` is no value.
///
/// [`ImportBinding::introduces_value`]:
///     crate::analysis::item_tree::ImportBinding::introduces_value
fn hidden_import_binding(
    semantics: &Semantics<'_, '_>,
    uri: &str,
    identifier: &Identifier,
    tokens: &[Token],
    text: &str,
    in_file: &[&Symbol],
) -> bool {
    let head = member_chain_head(tokens, identifier);
    let binds_import = |name: &str| {
        in_file
            .iter()
            .any(|symbol| symbol.kind == SymbolKind::Import && symbol.name == name)
    };
    let head_name = head.map(|head| token_spelling(text, tokens[head].range));
    if !binds_import(&identifier.text) && !head_name.is_some_and(binds_import) {
        return false;
    }
    let Some(main) = semantics.graph().load_uri(uri) else {
        return false;
    };
    let hidden = |name: &str, offset: TextPosition| {
        in_file
            .iter()
            .any(|symbol| symbol.name == name && !symbol_answers_at(&main, symbol, offset))
    };
    if hidden(&identifier.text, identifier.range.start()) {
        return true;
    }
    let Some(head) = head else {
        return false;
    };
    hidden(
        token_spelling(text, tokens[head].range),
        tokens[head].range.start(),
    )
}

/// The index of the **head** token of the member chain the caret's identifier
/// ends: `ns.Widget` -> `ns`, `ns.deep.pick` -> `ns`, `Text('x').id` -> `None`
/// (a call result heads no name). `None` for an unqualified caret.
fn member_chain_head(tokens: &[Token], identifier: &Identifier) -> Option<usize> {
    let mut head = member_receiver_end(tokens, identifier)?;
    while head >= 2
        && matches!(
            tokens[head - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
    {
        head -= 2;
    }
    (tokens[head].kind == TokenKind::Ident).then_some(head)
}

/// Whether the value the receiver expression ending at `tokens[receiver_end]`
/// hands out is a **wrapper** rather than the type its callee declares.
///
/// Two routes reach the one conclusion, because the deciding declaration may
/// live in either file: the **declaration-driven surface**
/// ([`SdkSurface::expression_wraps_its_result`]) reaches a cross-file callee, and
/// the **anchor file's own tokens** ([`crate::analysis::receiver::callee_result`])
/// reach a callee the surface cannot project through — `f.make()` with
/// `const f = new Factory()` has no declared type to walk, while the `make` it
/// calls still spells its own result.
///
/// `false` whenever neither route can answer. A file may spell `make` twice and
/// only one declaration is the one `f.make()` reaches, so the token route
/// narrows to the receiver's own type body and demands **one** survivor (the
/// rule is stated at [`crate::analysis::receiver::callee_result`]). A wrapper is
/// therefore denied only on the shared axis's own answer, never on a failed
/// read.
fn wrapped_receiver(
    semantics: &Semantics<'_, '_>,
    uri: &str,
    tokens: &[Token],
    text: &str,
    receiver_end: usize,
    in_file: &[&Symbol],
) -> bool {
    let surface = semantics.surface();
    if let Some(main) = semantics.graph().load_uri(uri)
        && surface.expression_wraps_its_result(&main, text, tokens, receiver_end)
    {
        return true;
    }
    let Some(callee) = call_callee_name_index(tokens, receiver_end) else {
        return false;
    };
    let Some(spelled) = tokens
        .get(callee)
        .map(|token| token_spelling(text, token.range))
    else {
        return false;
    };
    // The call **could** reach the file's function-like symbols of that name —
    // the member `make` for `f.make()`, the function `make` for `make()`. Which
    // one it actually reaches is [`crate::analysis::receiver::callee_result`]'s
    // question, and it answers `None` (so this gate refuses nothing) when the
    // tokens cannot pin the declaration.
    let candidates: Vec<TextRange> = in_file
        .iter()
        .filter(|symbol| symbol.kind == SymbolKind::Function && symbol.name == spelled)
        .map(|symbol| symbol.name_range)
        .collect();
    callee_result(tokens, text, callee, &candidates).is_some_and(|result| result.is_wrapped())
}

/// The source text one token spells. `None`-free by construction (lexer ranges
/// are on character boundaries), so a damaged run matches no declaration name.
fn token_spelling(text: &str, range: TextRange) -> &str {
    let start = usize::from(range.start());
    let end = usize::from(range.end());
    text.get(start..end).unwrap_or_default()
}

/// Whether the caret's name needs the navigation core: the in-file module
/// scope binds it as an import binding, or binds no symbol of that name at all.
///
/// The first disjunct is the cross-file question, the second the ambient/global
/// one a bare SDK name asks. A name with an in-file **non-import** declaration
/// stays on the in-file path — unless the same file also imports it, the shadow
/// case navigation has to decide.
fn needs_navigation(in_file: &[&Symbol], name: &str) -> bool {
    let mut named = false;
    let mut import = false;
    for symbol in in_file {
        if symbol.name != name {
            continue;
        }
        named = true;
        import |= symbol.kind == SymbolKind::Import;
    }
    !named || import
}

/// The declaration the caret binds, through the request's navigation core,
/// together with the anchor file it was resolved in.
///
/// The question is [`RequestContext::declaration_at`]'s — the declaration-set
/// query [`Navigation::definition_locations`] projects — so hover and definition
/// answer the same location. It lives there because signature help asks it too
/// for a member callee: one reader, so the two cannot disagree.
///
/// [`Navigation::definition_locations`]: super::navigation::Navigation::definition_locations
fn navigation_declaration(
    context: &RequestContext<'_>,
    uri: &str,
    position: lsp_types::Position,
) -> Option<(Occurrence, Arc<LoadedModule>)> {
    context.declaration_at(uri, position)
}

/// The per-request inputs every hover renderer reads.
///
/// Bundled so one hover request threads one snapshot/session/token stream and
/// the renderers keep a small argument list.
struct HoverArgs<'q, 'a, 'g> {
    snapshot: &'q AnalysisSnapshot,
    applicable: Option<&'q ApplicabilitySession<'a, 'g>>,
    uri: &'q str,
    identifier: &'q Identifier,
    tokens: &'q [Token],
    text: &'q str,
    markup: DocMarkup,
}

/// How a hover names the file that declares the answer.
///
/// An ordinary project file keeps its **name** (stable under temporary roots); a
/// file inside an installed package is named by its **package-relative** path
/// from the first `oh_modules` segment, because a bare `index.d.ts` cannot tell
/// a package entry from the nested dependency a re-export resolves into.
fn declaring_file_label(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut inside_oh_modules = false;
    for component in path.components() {
        let text = component.as_os_str().to_string_lossy();
        if inside_oh_modules {
            parts.push(text.into_owned());
        } else if text == "oh_modules" {
            inside_oh_modules = true;
        }
    }
    if inside_oh_modules && !parts.is_empty() {
        return parts.join("/");
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether a declaration publishes a runtime value. Interfaces and type aliases
/// occupy only the type space and must not replace a merged value site.
fn is_value_declaration(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Class
            | ItemKind::Struct
            | ItemKind::Function
            | ItemKind::Const
            | ItemKind::Let
            | ItemKind::Var
            | ItemKind::Enum
            | ItemKind::Namespace
    )
}

/// The hover body for a declaration resolved in **another file**: the
/// declaration's own headline and position there, plus the inferred type under
/// the caret (still read in the anchor document — it describes the cursor).
///
/// `None` — fail closed, never invent a target — when the declaring file cannot
/// be loaded or its symbol tree carries no symbol at the declaration's range.
fn cross_file_value(
    args: &HoverArgs<'_, '_, '_>,
    semantics: &Semantics<'_, '_>,
    declaration: &Occurrence,
    anchor_import: bool,
) -> Option<String> {
    let mut target = semantics.graph().load_uri(&declaration.uri)?;
    let mut name_range = declaration.range;
    // A merged ambient name can have a value declaration and type declaration
    // at different sites (`declare var Math: Math` plus `interface Math`).
    // A value occurrence must describe the value site, as the reference does;
    // the first declaration site alone can select the interface.
    if !anchor_import
        && let Some(value) = semantics
            .surface()
            .resolve_group_in(&target, &args.identifier.text)
            .into_iter()
            .find(|declaration| is_value_declaration(declaration.kind))
    {
        target = value.module;
        name_range = value.name_range;
    }
    let symbol = symbols(&target.scope)
        .into_iter()
        .find(|symbol| symbol.name_range == name_range)?;
    let start = to_lsp_range(&target.document, symbol.name_range).start;
    // The declaring file's name, or its package-relative path inside an
    // installed package (see `declaring_file_label`).
    let file = declaring_file_label(&target.path);
    // The declaration-bound documentation, read from the **declaring** file's
    // own text at the declaration's span; its memoized parse widens a
    // declarator's span back to its statement. The headline stays the binder's
    // lighter one for an import binding; only the docs join it, and their inline
    // links resolve in the **declaring** file.
    let declaring = args.snapshot.parse_uri(&target.uri);
    let module = declaring.as_ref().map(|parsed| &parsed.output.module);
    // A member reached through an imported receiver keeps the same owner and
    // member shape as the same-file path. Falling back to the binder's bare
    // `field value` / `function run` loses the receiver identity the declaration
    // already carries in its parsed owner.
    let headline = module
        .and_then(|module| {
            crate::analysis::sdk_surface::enclosing_type_member(&module.items, symbol.name_range)
        })
        .and_then(|(owner, member)| {
            crate::analysis::sdk_surface::render_type_member_headline(
                target.document.text(),
                owner,
                member,
            )
        })
        .unwrap_or_else(|| {
            let mut headline = declaration_headline(symbol, None);
            if let Some(annotation) = source_type_annotation(symbol, target.document.text()) {
                headline.push_str(": ");
                headline.push_str(annotation);
            }
            headline
        });
    let mut value = code_block(&headline, args.markup);
    if let Some(documentation) =
        symbol_doc(target.document.text(), Some(&target.path), module, symbol)
            .and_then(|source| render_docs_linked(args.snapshot, &[source], args.markup))
    {
        value.push_str("\n\n");
        value.push_str(&documentation);
    }
    // The SDK half of the cross-file path is still a real declaration of the
    // SDK surface: append the project-context requirements, never replace the
    // declaration or hide it.
    if args.snapshot.sdk.owns_declaration_path(&target.path)
        && let Some(declaration) = semantics
            .surface()
            .declaration_at(&target, symbol.name_range)
        && let Some(section) = applicability_footer(args.applicable, &declaration)
    {
        value.push_str(&section);
    }
    value.push_str(&format!(
        "\n\ndeclared at line {}, character {} in {file}",
        start.line, start.character
    ));
    if let Some(display) = inferred_type(args.snapshot, args.uri, args.identifier.range.start()) {
        value.push_str("\n\ntype: ");
        value.push_str(&display);
    }
    Some(value)
}

/// The declaration headline shared by every hover answer: the decorators,
/// the kind detail and the name, plus — for an import binding — the module
/// specifier the AST exposes.
fn declaration_headline(symbol: &Symbol, specifier: Option<&str>) -> String {
    let mut headline = String::new();
    for decorator in &symbol.decorators {
        headline.push('@');
        headline.push_str(decorator);
        headline.push(' ');
    }
    if symbol.kind == SymbolKind::Parameter {
        headline.push_str("(parameter)");
    } else {
        headline.push_str(symbol.kind.detail());
    }
    headline.push(' ');
    headline.push_str(&symbol.name);
    if let Some(specifier) = specifier {
        headline.push_str(" from \"");
        headline.push_str(specifier);
        headline.push('"');
    }
    headline
}

/// The written type annotation following a scalar declaration's name in a
/// resolved target file. Cross-file Hover has no token stream for that file,
/// but the declaration span still bounds an exact source scan.
fn source_type_annotation<'a>(symbol: &Symbol, text: &'a str) -> Option<&'a str> {
    if !matches!(
        symbol.kind,
        SymbolKind::Var | SymbolKind::Let | SymbolKind::Const | SymbolKind::Parameter
    ) {
        return None;
    }
    let rest = text.get(usize::from(symbol.name_range.end())..usize::from(symbol.range.end()))?;
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix('?')
        .or_else(|| rest.strip_prefix('!'))
        .unwrap_or(rest)
        .trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let mut depth = 0usize;
    let mut end = rest.len();
    let mut characters = rest.char_indices().peekable();
    while let Some((offset, character)) = characters.next() {
        if character == '=' && characters.peek().is_some_and(|(_, next)| *next == '>') {
            // Consume every function-type arrow as one token. Otherwise the
            // `>` half would close a still-open nested parameter group.
            characters.next();
            continue;
        }
        match character {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => {
                end = offset;
                break;
            }
            ';' | ',' if depth == 0 => {
                end = offset;
                break;
            }
            _ => {}
        }
    }
    let annotation = rest[..end].trim();
    (!annotation.is_empty()).then_some(annotation)
}

/// The written type suffix of a local declaration, preserving details such as
/// optional markers, arrays, generics and function types that `SymbolKind`'s
/// compact detail does not carry. The scan stops at the declarator boundary and
/// is paid only for the kinds whose own syntax can hold such a suffix.
fn declaration_annotation_suffix<'a>(
    symbol: &Symbol,
    tokens: &[Token],
    text: &'a str,
) -> Option<&'a str> {
    if !matches!(
        symbol.kind,
        SymbolKind::Var | SymbolKind::Let | SymbolKind::Const | SymbolKind::Parameter
    ) {
        return None;
    }
    let name_start = symbol.name_range.start();
    let name_index = tokens
        .binary_search_by(|token| token.range.start().cmp(&name_start))
        .ok()?;
    let mut cursor = name_index + 1;
    if tokens
        .get(cursor)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        cursor += 1;
    }
    if tokens.get(cursor)?.kind != TokenKind::Colon {
        return None;
    }

    let mut depth = 0usize;
    let mut end = None;
    for token in &tokens[cursor..] {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1;
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            TokenKind::GtGt => {
                if depth < 2 {
                    break;
                }
                depth -= 2;
            }
            TokenKind::GtGtGt => {
                if depth < 3 {
                    break;
                }
                depth -= 3;
            }
            TokenKind::Eq | TokenKind::Comma | TokenKind::Semi if depth == 0 => break,
            _ => {}
        }
        end = Some(token.range.end());
    }
    let start = usize::from(symbol.name_range.end());
    let end = usize::from(end?);
    text.get(start..end)
}

/// The declaration-bound documentation of `symbol`, read from the text of the
/// file that declares it, as a renderable source: the contiguous `/** … */`
/// blocks immediately above the declaration's span, together with the file
/// context its inline links resolve in.
///
/// `path` is the declaring file's own path — the doc-link index key — and `None`
/// for a URI the snapshot cannot name a file for, in which case links are not
/// rendered. `module` is the declaring file's syntax tree, used only to widen a
/// declarator's span back to its statement ([`declaration_range`]).
///
/// `None` when the declaration leads with no JSDoc, and for an
/// [`SymbolKind::Import`], whose range spans the `import` statement so a JSDoc
/// above it is never attributed to the binding.
fn symbol_doc<'a>(
    text: &'a str,
    path: Option<&'a Path>,
    module: Option<&Module>,
    symbol: &Symbol,
) -> Option<DocSource<'a>> {
    if symbol.kind == SymbolKind::Import {
        return None;
    }
    let declaration = module.map_or(symbol.range, |module| declaration_range(module, symbol));
    if let Some(doc) = extract_doc(text, declaration) {
        return Some(DocSource {
            doc,
            text,
            path,
            declaration,
        });
    }
    // A parameter carries no `/** … */` of its own: its documentation is the
    // enclosing callable's `@param` entry for it.
    if symbol.kind == SymbolKind::Parameter {
        return parameter_doc(text, path, module?, symbol);
    }
    None
}

/// The documentation an undecorated class member inherits from the base its
/// class extends. `aboutToAppear` and `onPageShow` are declared once on
/// `CustomComponent` and repeated by every component; the declaration has no
/// JSDoc of its own, so the base member's document is the answer.
fn inherited_member_document(
    snapshot: &AnalysisSnapshot,
    parsed: &Arc<ParsedFile>,
    uri: &str,
    semantics: &Semantics<'_, '_>,
    symbol: &Symbol,
    markup: DocMarkup,
) -> Option<String> {
    if symbol.kind != SymbolKind::Function {
        return None;
    }
    fn enclosing(items: &[Item], target: TextRange) -> Option<&Item> {
        for item in items {
            if matches!(item.kind, ItemKind::Class | ItemKind::Struct)
                && item.range.start() <= target.start()
                && target.end() <= item.range.end()
            {
                return Some(item);
            }
            if let Some(found) = enclosing(&item.members, target) {
                return Some(found);
            }
        }
        None
    }
    let class = enclosing(&parsed.output.module.items, symbol.range)?;
    let name = class.name.as_deref()?;
    let heritage = snapshot.body_map_of(parsed).class_heritage(name)?.clone();
    let base = match heritage {
        crate::analysis::body::Heritage::Named(base) => base,
        crate::analysis::body::Heritage::None if class.kind == ItemKind::Struct => {
            "CustomComponent".into()
        }
        _ => return None,
    };
    let surface = semantics.surface();
    let module = semantics.graph().load_uri(uri)?;
    let base = surface
        .resolve_name_in(&module, &base)
        .or_else(|| surface.ambient_group(&base).into_iter().next())?;
    let member = surface.member_of(&base, &symbol.name)?;
    let doc = surface.decl_docs(&member.declaration)?;
    let source = surface_doc_source(&member.declaration, doc);
    render_docs_linked(snapshot, &[source], markup)
}

/// The `@param` entry documenting one parameter, as the parameter's own
/// document. The tag is projected as the body because the hover is about the
/// parameter, not the callable.
fn parameter_doc<'a>(
    text: &'a str,
    path: Option<&'a Path>,
    module: &Module,
    symbol: &Symbol,
) -> Option<DocSource<'a>> {
    fn owner(items: &[Item], target: TextRange) -> Option<&Item> {
        for item in items {
            if let Some(signature) = &item.signature
                && signature.parameters.iter().any(|parameter| {
                    parameter.range.start() <= target.start()
                        && target.end() <= parameter.range.end()
                })
            {
                return Some(item);
            }
            if let Some(found) = owner(&item.members, target) {
                return Some(found);
            }
        }
        None
    }
    let function = owner(&module.items, symbol.name_range)?;
    let doc = extract_doc(text, function.range)?;
    let parameter = doc
        .params
        .iter()
        .find(|parameter| parameter.name == symbol.name.as_ref())?;
    if parameter.description.is_empty() {
        return None;
    }
    Some(DocSource {
        doc: Doc {
            description: vec![parameter.description.clone()],
            ..Doc::default()
        },
        text,
        path,
        declaration: symbol.range,
    })
}

/// The documentation of one SDK surface declaration as a renderable source: its
/// own file's text, its own span, and its own path — so a link written in an SDK
/// declaration resolves among the SDK's declarations, not in the hover's page.
fn surface_doc_source<'a>(declaration: &'a SurfaceDecl, doc: Doc) -> DocSource<'a> {
    DocSource {
        doc,
        text: declaration.module.document.text(),
        path: Some(&declaration.module.path),
        declaration: declaration.range,
    }
}

/// The span whose leading `/** … */` blocks document `symbol`.
///
/// Usually the symbol's own span. A `const`/`let`/`var`/field **declarator** is
/// bound with only the declarator's span, so its documentation sits above the
/// whole declaration statement — the span [`extract_doc`] must scan from
/// ([`crate::analysis::scope::bind_module`]'s declarator-list rule). Falls back
/// to the symbol's span when the tree names no enclosing declaration.
fn declaration_range(module: &Module, symbol: &Symbol) -> TextRange {
    fn find(items: &[Item], target: TextRange) -> Option<TextRange> {
        for item in items {
            if item.range == target {
                return Some(item.range);
            }
            if is_declarator_list(item) && item.members.iter().any(|member| member.range == target)
            {
                return Some(item.range);
            }
            if let Some(found) = find(&item.members, target) {
                return Some(found);
            }
        }
        None
    }
    find(&module.items, symbol.range).unwrap_or(symbol.range)
}

/// Whether `item` is a declaration whose members are its per-declarator items
/// (the binder's declarator-list rule): the one shape whose symbol span stops
/// short of the documented statement.
fn is_declarator_list(item: &Item) -> bool {
    matches!(
        item.kind,
        ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field
    ) && !item.members.is_empty()
}

/// The display string of the inferred type of the expression at `at` in
/// `uri`, or `None` outside the file's lowered bodies and for recovery
/// `error`/`unknown` types.
fn inferred_type(snapshot: &AnalysisSnapshot, uri: &str, at: TextPosition) -> Option<String> {
    snapshot
        .file_id(uri)
        .and_then(|file| expr_type_in_file(snapshot, file, at))
        .filter(|at| !at.is_recovery)
        .map(|at| at.display)
}

/// The declaration a **keyword** names, for the words the reserved-word policy
/// keeps out of [`Caret::identifier`].
///
/// `new` names the constructed value's type (`new Box()` answers at `Box`), and
/// the `export default` pair names the exported value. Both are the positions
/// the official server answers from the declaration. A keyword with no modelled
/// target, or the same word used as a member name, answers `None` (fail closed).
fn keyword_reference(caret: &Caret<'_>) -> Option<Identifier> {
    let word = caret.word()?;
    let tokens = caret.tokens();
    let index = tokens.iter().position(|token| token.range == word.range)?;
    // `value.new` names a member, not the operator.
    if index.checked_sub(1).is_some_and(|before| {
        matches!(tokens[before].kind, TokenKind::Dot | TokenKind::QuestionDot)
    }) {
        return None;
    }
    let spelling = |index: usize| token_spelling(caret.text(), tokens[index].range);
    match word.text.as_str() {
        "new" => new_expression_callee(caret, index),
        "export"
            if tokens
                .get(index + 1)
                .is_some_and(|next| token_spelling(caret.text(), next.range) == "default") =>
        {
            default_export_target(caret, index + 1)
        }
        "default" if index > 0 && spelling(index - 1) == "export" => {
            default_export_target(caret, index)
        }
        _ => None,
    }
}

/// The callee of the `new` expression whose keyword token is at `index`: the
/// last name of a possibly qualified, possibly generic type expression
/// (`new ns.Box<T>(...)` -> `Box`). `None` for any other shape.
fn new_expression_callee(caret: &Caret<'_>, index: usize) -> Option<Identifier> {
    let tokens = caret.tokens();
    let mut cursor = index + 1;
    loop {
        if tokens.get(cursor)?.kind != TokenKind::Ident {
            return None;
        }
        let name = cursor;
        cursor += 1;
        if tokens.get(cursor)?.kind != TokenKind::Dot {
            let token = &tokens[name];
            return Some(Identifier {
                text: token_spelling(caret.text(), token.range).to_string(),
                range: token.range,
            });
        }
        cursor += 1;
    }
}

/// The value a `default` token at `index` exports. A bare value or a `new`
/// expression is modelled; a declared class or function keeps the keyword
/// answer rather than guessing which name its declaration introduces.
fn default_export_target(caret: &Caret<'_>, index: usize) -> Option<Identifier> {
    let tokens = caret.tokens();
    let next = index + 1;
    let token = tokens.get(next)?;
    if token.kind != TokenKind::Ident {
        return None;
    }
    let text = token_spelling(caret.text(), token.range);
    if text == "new" {
        return new_expression_callee(caret, next);
    }
    if is_reserved_word(text) {
        return None;
    }
    Some(Identifier {
        text: text.to_string(),
        range: token.range,
    })
}

/// Whether the surface names the intrinsic `any` type (as opposed to a type
/// the walk could not read, which stays unknown and must not answer as `any`).
fn intrinsic_any(ty: &SurfaceType) -> bool {
    matches!(
        ty,
        SurfaceType::Name { path, args } if args.is_empty() && path.len() == 1 && path[0] == "any"
    )
}

/// The index of the identifier token under the caret in the caret's own token
/// stream. `None` when the identifier's range is not a token of that stream,
/// which cannot happen for a caret-produced identifier.
fn identifier_index(tokens: &[Token], identifier: &Identifier) -> Option<usize> {
    tokens
        .iter()
        .position(|token| token.range == identifier.range)
}

/// A quoted or numeric object-literal key under the caret, with its token index.
///
/// Hover's ordinary identifier reader intentionally ignores these tokens.
/// Contextual keys are the one value position where the literal token itself
/// has declaration identity and a source-key hover range.
fn literal_object_key_identifier(caret: &Caret<'_>) -> Option<(Identifier, usize)> {
    let at = caret.token()?;
    if !at.contains {
        return None;
    }
    let kind = caret.tokens()[at.index].kind;
    let identifier = match kind {
        TokenKind::String => super::navigation::contextual_string_key_identifier(
            caret.tokens(),
            caret.text(),
            at.index,
        )?,
        TokenKind::Number | TokenKind::BigInt => Identifier {
            text: canonical_member_name(
                kind,
                token_spelling(caret.text(), caret.tokens()[at.index].range),
            )?,
            range: caret.tokens()[at.index].range,
        },
        _ => return None,
    };
    Some((identifier, at.index))
}

/// The index of the last token of the **receiver expression** when the
/// identifier is a member position: `Text('x').fontSize` names `fontSize` of
/// the receiver ending at the `)`. `None` for an unqualified name.
///
/// This is syntax only; the receiver's *semantics* come from
/// [`SdkSurface::member_of_expression`], which walks the tokens backwards one
/// declared type at a time.
fn member_receiver_end(tokens: &[Token], identifier: &Identifier) -> Option<usize> {
    let index = identifier_index(tokens, identifier)?;
    if index < 2
        || !matches!(
            tokens[index - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
    {
        return None;
    }
    Some(index - 2)
}

/// The hover body for an SDK name or member the in-file model and the ArkUI
/// summaries do not answer: the declaration the shared
/// [`SdkSurface`](crate::analysis::sdk_surface) projects, rendered from its own
/// declaration text and file, so this hover agrees with `definition`'s first
/// target, completion's `detail` and signature help's label.
///
/// `None` — fail closed — when the surface resolves nothing: an empty SDK model,
/// an undeclared ambient name, or a member the projected type does not declare.
fn sdk_surface_value(
    args: &HoverArgs<'_, '_, '_>,
    semantics: &Semantics<'_, '_>,
    member_position: bool,
    member: Option<&SurfaceMember>,
) -> Option<String> {
    let surface = semantics.surface();
    if member_position {
        return Some(sdk_member_value(args, &surface, member?, true));
    }
    let main = semantics.graph().load_uri(args.uri)?;
    let expression = surface.project_expression(
        &main,
        args.text,
        args.tokens,
        identifier_index(args.tokens, args.identifier)?,
    )?;
    let declaration = expression.declaration.as_ref()?;
    Some(sdk_value(args, &surface, declaration, &expression))
}

/// One resolved SDK **member**'s hover: the owner-qualified headline plus the
/// member declaration's own bound documentation.
fn sdk_member_value(
    args: &HoverArgs<'_, '_, '_>,
    surface: &SdkSurface<'_, '_>,
    member: &SurfaceMember,
    qualify_owner: bool,
) -> String {
    let sdk_owned = args
        .snapshot
        .sdk
        .owns_declaration_path(&member.declaration.module.path);
    let headline = member_headline(surface, member, qualify_owner, sdk_owned);
    let documentation = surface.decl_docs(&member.declaration).and_then(|doc| {
        render_docs_linked(
            args.snapshot,
            &[surface_doc_source(&member.declaration, doc)],
            args.markup,
        )
    });
    sdk_hover_body(
        args,
        &member.declaration,
        &headline,
        documentation.as_deref(),
        applicability_footer(args.applicable, &member.declaration).as_deref(),
    )
}

fn call_contextual_member_value(
    args: &HoverArgs<'_, '_, '_>,
    surface: &SdkSurface<'_, '_>,
    found: &super::navigation::CallContextualKeyMember,
) -> String {
    let member = &found.member;
    let owner = if member.qualifies_owner() {
        let declared = surface.hover_member_owner(member);
        let contextual = found.owner.trim();
        // A module-qualified contextual owner (`router.RouterOptions`) keeps
        // the module prefix the official hover spells; the declaring owner
        // replaces a contextual owner that named a derived type instead.
        match declared {
            Some(declared)
                if contextual == declared || contextual.ends_with(&format!(".{declared}")) =>
            {
                contextual.to_owned()
            }
            Some(declared) => declared,
            None => contextual.to_owned(),
        }
    } else {
        String::new()
    };
    let qualified = if owner.is_empty() {
        member.detail.clone()
    } else {
        format!("{owner}.{}", member.detail)
    };
    let detail = if !owner.is_empty() && member.detail.starts_with(&format!("{owner}.")) {
        member.detail.clone()
    } else {
        qualified
    };
    let kind = match member.kind {
        ItemKind::Function => "(method)",
        _ => "(property)",
    };
    let headline = format!("{kind} {detail}");
    let documentation = surface.decl_docs(&member.declaration).and_then(|doc| {
        render_docs_linked(
            args.snapshot,
            &[surface_doc_source(&member.declaration, doc)],
            args.markup,
        )
    });
    sdk_hover_body(
        args,
        &member.declaration,
        &headline,
        documentation.as_deref(),
        applicability_footer(args.applicable, &member.declaration).as_deref(),
    )
}

/// A contextual union whose branches disagree on the key's declaration still
/// has one source-level property value. Render that value's inferred type
/// without attaching a branch's declaration or documentation.
fn inferred_call_contextual_member_value(
    found: &super::navigation::InferredCallContextualKeyMember,
    markup: DocMarkup,
) -> String {
    code_block(&format!("(property) {}: {}", found.name, found.ty), markup)
}

/// One resolved SDK **value**'s hover: the declared value type, every bounded
/// call overload, and the documentation of the value declaration and of the type
/// it is annotated with (`declare const Text: TextInterface` documents both).
///
/// A type that repeats its value's comment verbatim contributes it once:
/// [`render_docs_linked`] renders the two documents as one block, so an
/// identical `Doc` is dropped first. The dedup is whole-document, and each
/// document keeps its **own** declaring file for its inline links.
fn sdk_value(
    args: &HoverArgs<'_, '_, '_>,
    surface: &SdkSurface<'_, '_>,
    declaration: &SurfaceDecl,
    expression: &ExpressionType,
) -> String {
    let headline = callable_headline(declaration, expression);
    let mut docs: Vec<DocSource<'_>> = Vec::new();
    if let Some(doc) = surface.decl_docs(declaration) {
        docs.push(surface_doc_source(declaration, doc));
    }
    // The official hover documents a callable value with the value's own
    // comment and the first call signature's comment. The annotated type's
    // comment is only a fallback: a component interface documents its call
    // shape on the signatures, not on the interface itself.
    let type_decl = surface.value_type_decl(declaration);
    // Kept alive until the render below: `docs` borrows the declaration and
    // its document.
    let signature = type_decl.as_ref().and_then(|type_decl| {
        surface
            .call_signature_declarations(type_decl)
            .into_iter()
            .next()
    });
    if let Some(type_decl) = &type_decl {
        let signature_doc = signature
            .as_ref()
            .and_then(|signature| surface.decl_docs(signature));
        if docs.is_empty() {
            // An undocumented value is documented by its call signature before
            // the annotated interface: the interface's comment describes the
            // type, not the callable, so it must not replace the signature.
            if let (Some(signature), Some(doc)) = (&signature, signature_doc) {
                docs.push(surface_doc_source(signature, doc));
            } else if let Some(doc) = surface.decl_docs(type_decl) {
                docs.push(surface_doc_source(type_decl, doc));
            }
        } else if let (Some(signature), Some(doc)) = (&signature, signature_doc)
            && !docs.iter().any(|source| source.doc == doc)
        {
            docs.push(surface_doc_source(signature, doc));
        }
    }
    let documentation = render_docs_linked(args.snapshot, &docs, args.markup);
    sdk_hover_body(
        args,
        declaration,
        &headline,
        documentation.as_deref(),
        applicability_footer(args.applicable, declaration).as_deref(),
    )
}

/// The rendered headline of one SDK declaration: the declaration's own line,
/// plus one line per published call overload for a callable value.
///
/// The list is bounded by what the declaration file publishes (its own text,
/// under the input-size limit), not a display budget, so a hover never drops an
/// overload the reader could have read in the `.d.ts`.
fn callable_headline(declaration: &SurfaceDecl, expression: &ExpressionType) -> String {
    let mut headline = declaration.headline.clone();
    let Some(signatures) = &expression.call_signatures else {
        return headline;
    };
    for signature in &signatures.signatures {
        headline.push('\n');
        headline.push_str(&signature.label);
    }
    headline
}

/// The owner-qualified headline of one resolved member: an enum member is
/// `VerticalAlign.Center` (never a bare `Center`), a callable member renders
/// its first declared signature and overload count — substituted through the
/// projected owner — and any other member renders its own declared
/// `name: Type`.
fn member_headline(
    surface: &SdkSurface<'_, '_>,
    member: &SurfaceMember,
    qualify_owner: bool,
    sdk_owned: bool,
) -> String {
    if member.kind == ItemKind::EnumMember
        && let SurfaceType::Name { path, .. } = &member.ty
        && !path.is_empty()
    {
        return format!("{}.{}", path.join("."), member.name);
    }
    if member.kind != ItemKind::Function {
        if !sdk_owned {
            return member.detail.clone();
        }
        let owner = qualify_owner
            .then(|| surface.hover_member_owner(member))
            .flatten();
        let detail = match owner {
            Some(owner) => format!("{owner}.{}", member.detail),
            None => member.detail.clone(),
        };
        return format!("(property) {detail}");
    }
    let prefix = if qualify_owner {
        "(method) "
    } else {
        "function "
    };
    let owner = qualify_owner
        .then(|| surface.hover_member_owner(member))
        .flatten();
    let render = |label: &str| match &owner {
        Some(owner) => format!("{prefix}{owner}.{label}"),
        None => format!("{prefix}{label}"),
    };
    let mut headline = render(&member.detail);
    let extra = member.signatures.len().saturating_sub(1);
    if extra > 0 {
        headline.push_str(&format!(
            " (+{extra} overload{})",
            if extra == 1 { "" } else { "s" }
        ));
    }
    headline
}

/// The one Markdown body every SDK hover shares: the fenced declaration, the
/// bound documentation when there is any, the declaring file and position, and
/// the inferred type of the expression under the caret when body inference has
/// one (still read in the anchor document).
fn sdk_hover_body(
    args: &HoverArgs<'_, '_, '_>,
    declaration: &SurfaceDecl,
    headline: &str,
    documentation: Option<&str>,
    applicability: Option<&str>,
) -> String {
    let start = to_lsp_range(&declaration.module.document, declaration.name_range).start;
    let file = declaring_file_label(&declaration.module.path);
    let mut value = code_block(headline, args.markup);
    if let Some(documentation) = documentation {
        value.push_str("\n\n");
        value.push_str(documentation);
    }
    if let Some(applicability) = applicability {
        value.push_str(applicability);
    }
    value.push_str(&format!(
        "\n\ndeclared at line {}, character {} in {file}",
        start.line, start.character
    ));
    if let Some(display) = inferred_type(args.snapshot, args.uri, args.identifier.range.start()) {
        value.push_str("\n\ntype: ");
        value.push_str(&display);
    }
    value
}

/// The project-context block a hover appends for an SDK declaration.
///
/// `None` when the declaration is available (ordinary output is unchanged),
/// when the facts cannot decide, or when the declaration is not SDK-owned. The
/// declaration itself is always reported; the block only adds why it is
/// conditional or unusable, so definition/hover never lose the real site.
fn applicability_footer(
    applicable: Option<&ApplicabilitySession<'_, '_>>,
    declaration: &SurfaceDecl,
) -> Option<String> {
    let session = applicable?;
    if !session.is_sdk_declaration(declaration) {
        return None;
    }
    let group = session.overload_group(declaration);
    let facts = session.evaluate_group(&group, &ProtectionFacts::default());
    match facts.verdict {
        crate::analysis::applicability::CandidateVerdict::Conditional
        | crate::analysis::applicability::CandidateVerdict::Excluded => facts
            .answers
            .first()
            .and_then(|answer| crate::analysis::applicability::hover_section(answer)),
        _ => None,
    }
}

/// The declaration block of a hover body: the fenced `ets` headline a Markdown
/// client renders, and the bare headline for a plain-text client, which would
/// otherwise read the fence characters as part of the declaration.
fn code_block(headline: &str, markup: DocMarkup) -> String {
    match markup {
        DocMarkup::Markdown => format!("```ets\n{headline}\n```"),
        DocMarkup::PlainText => headline.to_string(),
    }
}

/// The hover body of the ArkUI two-way-binding receiver `$$this`: the
/// operator's own documentation, not a declaration (the operator declares no
/// symbol). Clients get the operator's meaning followed by the `Two-way
/// binding` topic name; Markdown clients see the fenced headline and plain-text
/// clients the bare one.
fn two_way_binding_documentation(markup: DocMarkup) -> String {
    let prose = "The $$ operator passes a reference to a state variable of the enclosing \
                 component and keeps it synchronized with the component's internal state.";
    format!(
        "{}\n\n{prose} See Two-way binding.",
        code_block("(operator) $$this: this", markup)
    )
}

/// One hover with contents covering `range`, in the markup `markup` names.
fn markup_hover(
    doc: &crate::text::document::Document,
    range: TextRange,
    value: String,
    markup: DocMarkup,
) -> lsp_types::Hover {
    lsp_types::Hover {
        contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
            kind: match markup {
                DocMarkup::Markdown => lsp_types::MarkupKind::Markdown,
                DocMarkup::PlainText => lsp_types::MarkupKind::PlainText,
            },
            value,
        }),
        range: Some(to_lsp_range(doc, range)),
    }
}

/// Whether the lowered ArkUI HIR can answer for the caret identifier, i.e.
/// whether the hover has to lower the file at all.
///
/// The two HIR lookups ([`attribute_hover`], [`component_hover`]) match the
/// identifier's range against exactly two kinds of token, and both are owned by
/// an `EtsComponentExpression`: the component call's **name token** (the
/// expression's first significant token, which is the head call's callee token
/// even for a malformed chain) and an **attribute name** (a name token directly
/// after a `.` in the head chain or after the trailing body). A token inside the
/// innermost component's own trailing **body** is proved unable to match
/// either — the name sits at the expression head and the attributes sit outside
/// the body — so it is answered without lowering the whole file. A position
/// outside every component expression is proved unable to match at all.
///
/// Two cases deliberately still lower, because proving they cannot match needs
/// the lowering's own chain decomposition: an argument expression of the head
/// call (`Column({ f: a.b() })`) and a `.` member token outside the body. They
/// cost at most an unnecessary lowering, never a wrong answer. The gate is
/// otherwise exact, including the ArkUI names that merely *look* lexical
/// (`Foo!() {}` keeps lowering because `Foo` is the component's first token).
fn arkui_candidate(parsed: &ParseOutput, tokens: &[Token], identifier: &Identifier) -> bool {
    let Some((component, start, child)) =
        containing_component_expression(&parsed.green, identifier.range.start())
    else {
        return false;
    };
    // The innermost expression's trailing body holds no HIR name token. A
    // nested component's own name/attribute is a position of *that* expression,
    // which the descent already selected as the innermost one.
    if child.is_some_and(|kind| kind == SyntaxKind::BlockStatement) {
        return false;
    }
    if first_significant_token(&component, start)
        .is_some_and(|(_, range)| range == identifier.range)
    {
        return true;
    }
    identifier_index(tokens, identifier)
        .is_some_and(|index| index > 0 && tokens[index - 1].kind == TokenKind::Dot)
}

/// The innermost `EtsComponentExpression` whose span contains `offset`: the
/// node, its start position, and the kind of the node child the offset is in
/// (`None` for a direct token child — the after-body attribute region).
///
/// The descent follows the one child that contains the offset at each level, so
/// it costs the branching factor of the path to the caret instead of a walk of
/// the file. `GreenNode` is a handle over immutable arenas, so the result is a
/// refcount bump.
fn containing_component_expression(
    root: &GreenNode,
    offset: TextPosition,
) -> Option<(GreenNode, TextPosition, Option<SyntaxKind>)> {
    let mut component = None;
    let mut node = root.clone();
    let mut start = TextPosition::new(0);
    loop {
        let mut cursor = start;
        let mut next = None;
        for child in node.children() {
            let end = cursor + child.text_len();
            if cursor <= offset && offset < end {
                next = Some((child, cursor));
                break;
            }
            cursor = end;
        }
        let child_kind = match &next {
            Some((GreenElement::Node(child), _)) => Some(child.kind()),
            Some((GreenElement::Token(_), _)) => None,
            None => None,
        };
        if node.kind() == SyntaxKind::EtsComponentExpression {
            component = Some((node.clone(), start, child_kind));
        }
        match next {
            Some((GreenElement::Node(child), child_start)) => {
                node = child;
                start = child_start;
            }
            Some((GreenElement::Token(_), _)) | None => break,
        }
    }
    component
}

/// The ArkUI summary for an attribute-name identifier, or `None` when the
/// identifier is not the name token of any lowered attribute.
fn attribute_hover(
    hir: &ArkUiHir,
    text: &str,
    name: &str,
    range: TextRange,
    markup: DocMarkup,
) -> Option<String> {
    for component in &hir.components {
        for attribute in &component.attributes {
            if attribute.name_range == range && attribute.name == name {
                if let Some(extension) = hir.extend_defs.iter().rev().find(|extension| {
                    extension.decorator.name == "Extend"
                        && extension.name.as_deref() == Some(name)
                        && extension.component.as_deref() == Some(component.name.as_str())
                }) {
                    return Some(extend_value(text, extension, markup));
                }
                return Some(attribute_value(component, attribute, markup));
            }
        }
    }
    None
}

/// A local `@Extend(Component)` method is a real callable declaration. The
/// reference renders that declaration, including its synthesized component
/// attribute return type, instead of the synthesized ArkUI attribute summary.
fn extend_value(text: &str, extension: &ExtendDef, markup: DocMarkup) -> String {
    let parameters = extension
        .parameters
        .iter()
        .map(|parameter| parameter.text.trim())
        .collect::<Vec<_>>()
        .join(", ");
    let return_type = extension
        .return_type_range
        .map(|range| token_spelling(text, range).trim().to_owned())
        .or_else(|| {
            extension
                .component
                .as_ref()
                .map(|component| format!("{component}Attribute"))
        })
        .unwrap_or_else(|| "void".to_owned());
    code_block(
        &format!(
            "function {}({parameters}): {return_type}",
            extension.name.as_deref().unwrap_or("<anonymous>")
        ),
        markup,
    )
}

/// The ArkUI summary for a component-callee identifier, or `None` when the
/// identifier is not the callee token of any lowered component.
fn component_hover(
    hir: &ArkUiHir,
    name: &str,
    range: TextRange,
    markup: DocMarkup,
) -> Option<String> {
    let component = hir
        .components
        .iter()
        .find(|component| component.name_range == range && component.name == name)?;
    Some(component_value(hir, component, markup))
}

fn attribute_value(
    component: &ComponentCall,
    attribute: &AttributeCall,
    markup: DocMarkup,
) -> String {
    let mut value = code_block(&format!("ArkUI attribute {}", attribute.name), markup);
    value.push('\n');
    value.push_str("\napplies to component: ");
    value.push_str(&component.name);
    value.push_str(if attribute.before_body {
        "\nwritten: before the trailing body"
    } else {
        "\nwritten: after the trailing body"
    });
    value.push_str(&format!("\narguments: {}", attribute.args.len()));
    value
}

fn component_value(hir: &ArkUiHir, component: &ComponentCall, markup: DocMarkup) -> String {
    let mut value = code_block(&format!("ArkUI component {}", component.name), markup);
    value.push('\n');
    value.push_str(if component.has_trailing_body() {
        "\ntrailing body: present"
    } else {
        "\ntrailing body: absent"
    });
    let attributes: Vec<&str> = component
        .attributes
        .iter()
        .map(|attribute| attribute.name.as_str())
        .collect();
    if attributes.is_empty() {
        value.push_str("\nattributes (0): none");
    } else {
        value.push_str(&format!(
            "\nattributes ({}): {}",
            attributes.len(),
            attributes.join(", ")
        ));
    }
    if let Some(metadata) = enclosing_metadata(hir, component) {
        value.push_str("\ncomponent: ");
        value.push_str(&metadata_headline(metadata));
    }
    value
}

/// The innermost `struct`/`class` declaration decorator metadata containing
/// the component call.
fn enclosing_metadata<'a>(
    hir: &'a ArkUiHir,
    component: &ComponentCall,
) -> Option<&'a ComponentMetadata> {
    hir.metadata
        .iter()
        .filter(|metadata| {
            metadata.range.start() <= component.range.start()
                && component.range.end() <= metadata.range.end()
        })
        .min_by_key(|metadata| metadata.range.len())
}

/// The declaration headline used by the ArkUI summary: the decorator names
/// followed by the declaration kind and name (`@Entry @Component struct Page`).
fn metadata_headline(metadata: &ComponentMetadata) -> String {
    let mut out = String::new();
    for decorator in &metadata.decorators {
        out.push('@');
        out.push_str(&decorator.name);
        out.push(' ');
    }
    out.push_str(match metadata.kind {
        crate::analysis::arkui::ComponentDeclKind::Struct => "struct",
        crate::analysis::arkui::ComponentDeclKind::Class => "class",
    });
    out.push(' ');
    out.push_str(metadata.name.as_deref().unwrap_or("<anonymous>"));
    out
}

/// The module specifier of the import statement a resolved import symbol
/// came from, matched by item span (the binder copies `Item::range` onto the
/// symbol). Import declarations are top-level, so only top-level items need
/// to be searched.
fn import_specifier<'a>(module: &'a Module, symbol: &Symbol) -> Option<&'a str> {
    let import = module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Import && item.range == symbol.range)?;
    import.module_specifier.as_deref()
}

fn this_expression(root: &GreenNode, range: TextRange) -> bool {
    let mut node = root.clone();
    let mut start = TextPosition::new(0);
    loop {
        let mut cursor = start;
        let child = node.children().into_iter().find(|child| {
            let end = cursor + child.text_len();
            if range.start() < end {
                true
            } else {
                cursor = end;
                false
            }
        });
        match child {
            Some(GreenElement::Node(child)) => {
                node = child;
                start = cursor;
            }
            Some(GreenElement::Token(_)) => {
                return node.kind() == SyntaxKind::IdentifierExpression
                    && first_significant_token(&node, start)
                        .is_some_and(|(_, token_range)| token_range == range);
            }
            None => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_annotation(source: &str, name: &str, kind: SymbolKind) -> String {
        let start = source.find(name).expect("symbol name");
        let name_range =
            TextRange::new((start as u32).into(), ((start + name.len()) as u32).into());
        let symbol = Symbol {
            name: name.to_owned(),
            kind,
            range: TextRange::new(0u32.into(), (source.len() as u32).into()),
            name_range,
            identity: name_range,
            children: Vec::new(),
            decorators: Vec::new(),
        };
        source_type_annotation(&symbol, source)
            .expect("the declaration carries a type annotation")
            .to_owned()
    }

    /// **Contract.** The source-only cross-file scan keeps a parameter's
    /// function type and stops before the next parameter. It also keeps the
    /// same `=>` and comma boundaries for the first declarator of a `var`
    /// statement, and stops at a semicolon-terminated declaration.
    #[test]
    fn source_function_types_stop_at_parameter_and_var_declarator_boundaries() {
        assert_eq!(
            source_annotation(
                "function run(parameter: (value: number) => string, sibling: number) {}",
                "parameter",
                SymbolKind::Parameter,
            ),
            "(value: number) => string"
        );
        assert_eq!(
            source_annotation(
                "var first: (value: number) => string, second: (value: number) => number;",
                "first",
                SymbolKind::Var,
            ),
            "(value: number) => string"
        );
        assert_eq!(
            source_annotation(
                "declare let callback: (value: number) => string;",
                "callback",
                SymbolKind::Let,
            ),
            "(value: number) => string"
        );
        assert_eq!(
            source_annotation(
                "export const callback: (handler: (value: number) => string) => number = \
                 handler => handler(1);",
                "callback",
                SymbolKind::Const,
            ),
            "(handler: (value: number) => string) => number"
        );
    }

    /// The identifier the `occurrence`-th (0-based) `needle` names in an ASCII
    /// fixture; the gate reads only the range and the token stream around it.
    fn identifier(source: &str, needle: &str, occurrence: usize) -> Identifier {
        let mut search = 0;
        let mut offset = 0;
        for _ in 0..=occurrence {
            offset = source[search..].find(needle).expect("needle") + search;
            search = offset + needle.len();
        }
        Identifier {
            text: needle.to_string(),
            range: TextRange::new(
                (offset as u32).into(),
                ((offset + needle.len()) as u32).into(),
            ),
        }
    }

    fn candidate(source: &str, needle: &str, occurrence: usize) -> bool {
        let parsed = crate::syntax::parse(source);
        let lexed = crate::syntax::lex(source);
        arkui_candidate(
            &parsed,
            &lexed.tokens,
            &identifier(source, needle, occurrence),
        )
    }

    /// **Contract.** Lowering is paid only where the HIR could answer: a
    /// component call's own name token or a `.`-member token outside the
    /// component's trailing body. Declarations, argument property names, calls
    /// without a trailing block and every token in the body are answered
    /// without it.
    #[test]
    fn the_arkui_lowering_gate_keeps_only_hir_name_tokens() {
        let page = "function helper() {\n  return 1;\n}\n\n@Component\nstruct Page {\n  build() {\n    Column({ space: helper() }) {\n      Text('a')\n    }\n    .width(12)\n  }\n}\n";
        assert!(
            candidate(page, "Column", 0),
            "the component name token lowers"
        );
        assert!(
            candidate(page, "width", 0),
            "an after-body attribute name token lowers"
        );
        assert!(
            !candidate(page, "Page", 0),
            "a struct declaration does not lower"
        );
        assert!(
            !candidate(page, "build", 0),
            "a method declaration does not lower"
        );
        assert!(
            !candidate(page, "space", 0),
            "a property name inside the arguments does not lower"
        );
        assert!(
            !candidate(page, "helper", 0),
            "a top-level declaration in a page file does not lower"
        );
        assert!(
            !candidate(page, "Text", 0),
            "a call without a trailing block is no HIR name and sits in the body"
        );
        assert!(
            !candidate("function f() {\n  return f();\n}\n", "f", 0),
            "a file without components never lowers"
        );
    }

    /// **Contract.** The gate follows the HIR's own reading of the trailing
    /// body: a member token in the body is no attribute, so `this.title` inside
    /// `build()` does not lower; a nested component's own name still does.
    #[test]
    fn the_arkui_lowering_gate_skips_the_component_body() {
        let page = "@Component\nstruct Page {\n  build() {\n    Column() {\n      Text(this.title)\n      Row() {\n        Text('a')\n      }\n    }\n  }\n}\n";
        assert!(
            !candidate(page, "title", 0),
            "a member token inside the body does not lower"
        );
        assert!(
            candidate(page, "Row", 0),
            "a nested component's name token lowers"
        );
        assert!(
            candidate(page, "Column", 0),
            "the outer component's name token lowers"
        );
        assert!(
            !candidate(page, "Text", 0),
            "a call token inside the body does not lower"
        );
    }

    /// **Contract.** The gate is exact for the shapes whose component name is
    /// not the syntactic callee: `foo.bar() {}` names `foo` in the HIR, so
    /// `foo` keeps lowering; a token in that body still does not.
    #[test]
    fn the_arkui_lowering_gate_keeps_malformed_component_heads() {
        let chained = "function f() {\n  foo.bar() {\n    Text('a')\n  }\n}\n";
        assert!(
            candidate(chained, "foo", 0),
            "the malformed chain's first token is the component name"
        );
        assert!(
            !candidate(chained, "Text", 0),
            "that component's body still does not lower"
        );
        let asserted = "function f() {\n  Foo!() {\n    Text('a')\n  }\n}\n";
        assert!(
            candidate(asserted, "Foo", 0),
            "a non-null callee's first token is the component name"
        );
    }

    /// The head call's argument expressions are deliberately still lowered: the
    /// proof they cannot hold an attribute name needs the lowering's own chain
    /// decomposition, so the gate over-approximates there (never a wrong answer).
    #[test]
    fn the_arkui_lowering_gate_keeps_head_call_arguments() {
        let page = "function f() {\n  Column({ width: other.wide }) {\n  }\n}\n";
        assert!(candidate(page, "wide", 0));
    }
}
