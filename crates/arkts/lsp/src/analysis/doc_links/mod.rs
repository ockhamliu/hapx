//! The **JSDoc inline-link model**: the one place an ArkTS documentation
//! comment's `{@link …}` tags are read, and the one place their targets are
//! resolved to the declarations they name.
//!
//! Before this module the documentation *text* was modelled
//! ([`crate::analysis::sdk_surface::Doc`]) but the `{@link …}` references
//! inside it were not: a consumer had a string, no tag, no target and no
//! coordinate, so `{@link ./@ohos.uri:uri}` could not be highlighted, navigated
//! to or rendered. This module is the single source of truth for all three, so
//! the later consumers — semantic tokens, Go to Definition and
//! hover rendering — read one parse and one resolution instead of each
//! inventing its own scan.
//!
//! # The two halves, and why they are apart
//!
//! * [`parse`] is **pure**: text plus a comment's byte range in, [`DocLink`]
//!   values out. It reads no snapshot, resolves nothing and cannot fail — a
//!   tag it cannot read is simply absent, so no consumer can accidentally
//!   tokenize or navigate a malformed one.
//! * [`resolve`] needs the project, so it goes through the snapshot's frozen
//!   inputs and the shared resolvers ([`ModuleGraph`], [`SdkSurface`]) and
//!   answers a [`DocLinkOutcome`]: a declaration, a URL, a refused scheme, or an
//!   explicit [`UnresolvedReason`]. It never guesses — an unresolved link
//!   produces no target rather than a plausible-looking one.
//! * [`render`] is the third consumer, and pure over those two: it splices the
//!   resolved tags back into the declaration's own documentation text for a
//!   reader ([`render_docs_linked`]), which is what turns the model into hover
//!   content without a second scan of the comment.
//!
//! # The one entry point
//!
//! [`AnalysisSnapshot::doc_links_of`] answers one file's [`DocLinkIndex`]:
//! every well-formed tag of every `/** … */` comment in it, with its
//! resolution, in source order. The index is memoized **per snapshot**
//! ([`DocLinkMemo`]) under the parse it was computed from, so hover, definition
//! and semantic tokens asking about one file share one build, while an edit, an
//! overlay close or an SDK reload — each of which produces a new snapshot — can
//! never be answered from the old one.
//!
//! # What a link looks like
//!
//! ```text
//! {@link ./@ohos.uri:uri}          module `./@ohos.uri`, symbol `uri`
//! {@link uri:URI|the URI type}     module `uri`, symbol `URI`, label
//! {@link Hilog.info}               local name, resolved where the comment is
//! {@link https://example.com/x}    a URL, never a symbol
//! {@link javascript:alert(1)}      a scheme the model refuses
//! ```
//!
//! The `module:symbol` colon is the documentation's separator, not a URI
//! scheme: `./@ohos.uri:uri` names the declaration module `./@ohos.uri` and the
//! name `uri` in it, and the target is resolved relative to **the file the
//! comment lives in** — for an SDK declaration that is its own directory, which
//! is what makes `./@ohos.uri` find `@ohos.uri.d.ts`.
//!
//! # Cost
//!
//! A query reads only published inputs and open documents
//! ([`AnalysisSnapshot::parse_id`] and [`ModuleGraph::load`] have no provider
//! fallback), so `provider_reads()` does not move;
//! `tests/features/doc_links.rs` pins that, the memo's reuse, and every resolution rule
//! above.
//!
//! [`AnalysisSnapshot::doc_links_of`]: crate::analysis::snapshot::AnalysisSnapshot::doc_links_of
//! [`AnalysisSnapshot::parse_id`]: crate::analysis::snapshot::AnalysisSnapshot::parse_id
//! [`ModuleGraph`]: crate::analysis::module_graph::ModuleGraph
//! [`SdkSurface`]: crate::analysis::sdk_surface::SdkSurface

mod parse;
mod render;
mod resolve;
mod types;

use crate::syntax::{ParseOutput, SyntaxKind};
use crate::text::{TextPosition, TextRange};

pub use parse::{DocLink, DocLinkTarget, InlineTagKind, MAX_DOC_LINKS_PER_FILE, parse_links};
pub use render::{DocSource, render_docs_linked};
pub use resolve::{
    DocLinkDecl, DocLinkEntry, DocLinkIndex, DocLinkOutcome, DocLinkPart, DocLinkStats,
    DocTypeDecl, DocTypeDeclKind, DocTypeEntry, DocTypeOutcome, UnresolvedReason,
};
pub use types::{
    DocTypeIdentifier, DocTypeImport, DocTypeParse, DocTypeReference, DocTypeTag,
    MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT, parse_type_references,
};

pub(crate) use resolve::{
    DocLinkMemo, NamedDocOccurrences, build, named_occurrences as build_named,
};

/// Every documentation comment of `parse`, as byte ranges into `text`.
///
/// Only a **block** comment that opens with `/**` is documentation (JSDoc's own
/// rule, and the rule [`crate::analysis::sdk_surface::extract_doc`] already uses
/// for the text it models); a `/* … */` block is an ordinary comment and
/// contributes no links.
pub(crate) fn doc_comments<'a>(
    parse: &'a ParseOutput,
    text: &'a str,
    end: TextPosition,
) -> impl Iterator<Item = TextRange> + 'a {
    parse
        .green
        .tokens_iter()
        .scan(TextPosition::new(0), |offset, token| {
            let range = TextRange::new(*offset, *offset + token.text_len());
            *offset = range.end();
            Some((token, range))
        })
        .take_while(move |(_, range)| range.start() < end)
        .filter(|(token, _)| token.kind() == SyntaxKind::BlockComment)
        .map(|(_, range)| range)
        .filter(move |range| {
            text.get(usize::from(range.start())..usize::from(range.end()))
                .is_some_and(|comment| comment.starts_with("/**"))
        })
}
