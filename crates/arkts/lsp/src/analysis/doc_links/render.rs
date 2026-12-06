//! The **documentation renderer** that consumes the inline-link model: a
//! declaration's JSDoc as a reader sees it, with every `{@link …}` tag the
//! shared index resolved rendered as what it names.
//!
//! # Shared parsing and resolution
//!
//! Hover asks the shared model for resolutions within the declaration's
//! documentation. Definition and semantic tokens use the whole-file index.
//! The renderer splices the author's **own spans**
//! ([`DocLink::range`](super::DocLink::range)) with the text the model already
//! decided they mean, so a tag the parser refused stays exactly as it was and a
//! resolved one cannot disagree with what semantic tokens or Go to
//! Definition read.
//!
//! The index is asked for the file the **documentation comes from** — the
//! declaring file — never for the file the hover was asked in. An SDK
//! declaration's links therefore resolve in the SDK's own directory (a
//! `./@ohos.uri:uri` written in `@ohos.uri.d.ts` names its sibling declaration),
//! and a project hover on the same API is unaffected by the page it was asked
//! from.
//!
//! # What a reader sees
//!
//! * a resolved declaration renders as `[label](file:///…/x.d.ts#L12)` — the
//!   file **and** the declaration's own line, so a client that understands a
//!   line fragment opens the declaration itself rather than its file;
//! * an `http`/`https` URL renders as `[label](url)` and stays clickable;
//! * a `linkcode` label is a code span inside the link, a `link`/`linkplain`
//!   one is plain link text;
//! * the label is the author's own display text when the tag wrote one, and the
//!   target as written otherwise (the symbol part of a `module:symbol` target,
//!   which is the name a reader recognizes — JSDoc's own rule);
//! * an **unresolved** target (no module, no symbol, ambiguous) and an
//!   **unsupported** scheme (`javascript:`, `command:`, `mailto:`, …) never
//!   become links: the reader gets the readable text and the raw tag stops
//!   leaking into the hover. A refused scheme is refused by the *model*
//!   ([`DocLinkOutcome::Unsupported`]), not by a second list here, so a scheme
//!   the model refuses cannot be re-admitted by this module.
//!
//! The rendering is per [`DocMarkup`]: a Markdown client gets links and escaped
//! author text, a plain-text client gets the readable labels alone, because a
//! client that asked for no Markdown reads `[…](…)` and `` `…` `` as the
//! characters they are.
//!
//! # Why the tags are rewritten before the documentation is extracted
//!
//! The rendered form is spliced into the declaration's **leading documentation
//! text**, and the result is extracted and rendered by
//! [`crate::analysis::sdk_surface::extract_doc`]/[`render_docs_as`] exactly as
//! the literal documentation would be. That is what keeps the existing tag
//! filtering, per-name `@param` merge and verbatim-document dedup semantics
//! untouched: a rewritten comment is still a comment, and only the tag's own
//! bytes moved.
//!
//! Two properties make the splice safe:
//!
//! * the replacement is inserted as a **placeholder token**, not as Markdown.
//!   Markdown in the source could open a documentation block (a label
//!   containing `*/`), read as a tag (`@` at a line start) or have its code
//!   delimiters escaped by the Markdown renderer's backtick escaping; the token
//!   is a private-use character that not one byte of the file or of any
//!   replacement carries (see [`placeholder`]), and the expansions happen once,
//!   after the block is rendered;
//! * the tokens are keyed **by their replacement text**, so two identical
//!   comments rewritten in two declarations still render the same text and the
//!   renderer's whole-document dedup keeps merging them.
//!
//! A source whose file has no index in this snapshot (no published text for it)
//! renders its literal documentation, which is what the hover showed before this
//! module existed: a missing index is a degradation, never a fabricated link.
//!
//! # Cost
//!
//! Everything is derived from the snapshot's frozen inputs: the index is
//! memoized per snapshot and file, the file text is already in hand, and no
//! provider read happens ([`AnalysisSnapshot::provider_reads`] does not move).
//!
//! # Line anchors
//!
//! The `#L<line>` fragment is the LSP-adjacent convention editors implement for
//! a file URI (`vscode`-style); it names the declaration's own line so a client
//! that understands it lands on the declaration instead of the top of a
//! multi-thousand-line `.d.ts`. Support is the **client's**, so a client that
//! ignores the fragment still opens the right file — the link is never the only
//! coordinate (see `docs/arkts-lsp-design.md`).

use std::path::Path;

use crate::analysis::sdk_surface::{
    Doc, DocMarkup, extract_doc, leading_block_ranges, render_docs_as,
};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::text::{TextPosition, TextRange};

use super::{DocLinkDecl, DocLinkEntry, DocLinkOutcome, InlineTagKind};

/// One declaration's documentation together with the file context its inline
/// tags resolve in.
///
/// The caller extracts the [`Doc`] once (it may need it to drop a document a
/// second declaration repeats verbatim); this struct carries the extraction,
/// the declaring file's text and path, and the declaration span it is bound to,
/// which is everything the renderer needs to re-extract the *rewritten* form.
pub struct DocSource<'a> {
    /// The document as extracted from the literal text.
    pub doc: Doc,
    /// The declaring file's own text.
    pub text: &'a str,
    /// The declaring file's path — the key
    /// [`AnalysisSnapshot::doc_links_of`] answers the link index for — or `None`
    /// when the URI names no file this snapshot can key an index by.
    ///
    /// An unnamed declaring file is the same degradation as a file with no
    /// published index: [`render_docs_linked`] renders the documentation
    /// **literally**, with the author's raw `{@link …}` spellings, because
    /// nothing can be resolved without a file to resolve in. The documentation
    /// itself is never dropped for want of a path.
    pub path: Option<&'a Path>,
    /// The declaration span the documentation is bound to (the same span
    /// [`extract_doc`] was called with).
    pub declaration: TextRange,
}

/// Render `sources` as one documentation block, with every inline link the
/// snapshot resolved rendered as a link and every tag it refused rendered as
/// readable text.
///
/// Returns `None` exactly when [`render_docs_as`] does: the sources carry no
/// reader-facing documentation.
pub fn render_docs_linked(
    snapshot: &AnalysisSnapshot,
    sources: &[DocSource<'_>],
    markup: DocMarkup,
) -> Option<String> {
    let plans: Vec<Option<Plan>> = sources
        .iter()
        .map(|source| plan(snapshot, source, markup))
        .collect();
    if plans.iter().all(Option::is_none) {
        let docs: Vec<Doc> = sources.iter().map(|source| source.doc.clone()).collect();
        return render_docs_as(&docs, markup);
    }
    // The free character is chosen from **every** text and **every** replacement
    // the block will carry, because the tokens all share it. No candidate free
    // is a state the model cannot render links in (a file spelling the whole
    // private-use area), and it degrades to the literal documentation rather
    // than to a corrupted label.
    let Some(placeholder) = placeholder(&plans, sources) else {
        let docs: Vec<Doc> = sources.iter().map(|source| source.doc.clone()).collect();
        return render_docs_as(&docs, markup);
    };
    let mut links = LinkTable::default();
    let mut docs: Vec<Doc> = Vec::with_capacity(sources.len());
    for (source, plan) in sources.iter().zip(&plans) {
        docs.push(match plan {
            Some(plan) => plan.render(source, placeholder, &mut links),
            None => source.doc.clone(),
        });
    }
    let rendered = render_docs_as(&docs, markup)?;
    Some(links.expand(rendered))
}

/// The rewrite plan of one source: what to replace, computed **before** the
/// placeholder character exists.
///
/// Splitting the work this way is what makes the placeholder collision-free:
/// every replacement is known before one character is chosen to stand for them.
struct Plan {
    /// The leading documentation span the rewrite happens in,
    /// `[first block start, declaration start)`.
    slice: TextRange,
    /// One `(tag span, rendered text)` per link, in source order.
    rewrites: Vec<(TextRange, String)>,
}

impl Plan {
    /// The source's documentation with its link tags replaced by tokens: the
    /// exact text the shared extractor renders, minus the raw tags.
    ///
    /// The rewrite cannot change what the extractor reads — it replaces a tag's
    /// own bytes with one token and moves nothing else — so a failed extraction
    /// is impossible; the literal document is still the fallback rather than an
    /// empty answer, because an empty answer would silently drop documentation
    /// the reader had before this module existed.
    fn render(&self, source: &DocSource<'_>, placeholder: char, links: &mut LinkTable) -> Doc {
        let text = source.text;
        let start = usize::from(self.slice.start());
        let end = usize::from(self.slice.end());
        let mut rewritten = String::with_capacity(end.saturating_sub(start));
        let mut cursor = start;
        for (range, replacement) in &self.rewrites {
            let at = usize::from(range.start());
            let stop = usize::from(range.end());
            if let Some(before) = text.get(cursor..at) {
                rewritten.push_str(before);
            }
            rewritten.push_str(&links.token(placeholder, replacement));
            cursor = stop;
        }
        if let Some(tail) = text.get(cursor..end) {
            rewritten.push_str(tail);
        }
        let at = TextPosition::new(rewritten.len() as u32);
        extract_doc(&rewritten, TextRange::empty(at)).unwrap_or_else(|| source.doc.clone())
    }
}

/// The plan for one source, or `None` when there is nothing to rewrite: no
/// published index for the file (no links can be resolved), no leading
/// documentation block, or no link tag inside it.
fn plan(snapshot: &AnalysisSnapshot, source: &DocSource<'_>, markup: DocMarkup) -> Option<Plan> {
    // No path names no file, and no file names no index: the source degrades to
    // its literal documentation exactly like a file the snapshot published
    // nothing for.
    let at = usize::from(source.declaration.start()).min(source.text.len());
    let blocks = leading_block_ranges(source.text, at);
    let start = blocks.first()?.start();
    // All recognized inline links start with this marker. A plain JSDoc block
    // cannot need the whole file's parsed and resolved link index.
    if !source.text.get(usize::from(start)..at)?.contains("{@") {
        return None;
    }
    let path = source.path?;
    let parsed = snapshot.parse_id(snapshot.file_id_for_path(path)?)?;
    let slice = TextRange::new(start, (at as u32).into());
    let rewrites: Vec<(TextRange, String)> =
        super::resolve::build_in_range(snapshot, path, &parsed, slice)
            .iter()
            .map(|entry| render_link(entry, source.text, markup))
            .collect();
    (!rewrites.is_empty()).then_some(Plan { slice, rewrites })
}

/// The first private-use character that appears in **no** source text and in
/// **no** rendered replacement — the one byte the tokens are built from.
///
/// Private-use characters exist to stand for nothing else in a text, so a file
/// that does not already spell one cannot be confused by the token; the scan is
/// the honesty check rather than an assumption.
fn placeholder(plans: &[Option<Plan>], sources: &[DocSource<'_>]) -> Option<char> {
    ('\u{E000}'..='\u{F8FF}').find(|candidate| {
        let candidate = *candidate;
        sources
            .iter()
            .all(|source| !source.text.contains(candidate))
            && plans.iter().flatten().all(|plan| {
                plan.rewrites
                    .iter()
                    .all(|(_, rendered)| !rendered.contains(candidate))
            })
    })
}

/// One link's source range and replacement text.
///
/// JSDoc's documented `[display text]{@link target}` spelling keeps the display
/// text outside the tag. Replacing only the tag would leave that text beside a
/// second copy of the target's symbol. The rewrite therefore consumes the
/// immediately preceding square-bracket label when there is one and uses it as
/// the link label.
fn render_link(entry: &DocLinkEntry, text: &str, markup: DocMarkup) -> (TextRange, String) {
    let preceding = preceding_link_label(text, entry.link.range.start());
    let label = entry
        .link
        .label
        .clone()
        .or_else(|| preceding.map(|(_, label)| label.to_owned()))
        .unwrap_or_else(|| default_link_label(entry, text));
    let range = preceding.map_or(entry.link.range, |(start, _)| {
        TextRange::new(start.into(), entry.link.range.end())
    });
    let rendered = match (&entry.outcome, markup) {
        // A declaration the snapshot holds: the link names the file that
        // declares it and the declaration's own line in it.
        (DocLinkOutcome::Resolved(decl), DocMarkup::Markdown) => {
            markdown_link(&label, &declaration_url(decl), code(entry))
        }
        (DocLinkOutcome::Resolved(_), DocMarkup::PlainText) => label,
        // An `http`/`https` URL: clickable, and not a declaration.
        (DocLinkOutcome::Url(url), DocMarkup::Markdown) => markdown_link(&label, url, code(entry)),
        (DocLinkOutcome::Url(_), DocMarkup::PlainText) => label,
        // A refused scheme and an unresolved target are **not** links in either
        // markup: the reader keeps the readable text and the target does not
        // leak as prose.
        (DocLinkOutcome::Unsupported(_) | DocLinkOutcome::Unresolved(_), DocMarkup::Markdown) => {
            if code(entry) {
                code_span(&label)
            } else {
                escape_link_text(&label)
            }
        }
        (DocLinkOutcome::Unsupported(_) | DocLinkOutcome::Unresolved(_), DocMarkup::PlainText) => {
            label
        }
    };
    (range, rendered)
}

fn code(entry: &DocLinkEntry) -> bool {
    entry.link.kind == InlineTagKind::LinkCode
}

/// The immediately preceding Markdown label `[text]`, when the tag directly
/// follows its closing bracket.
fn preceding_link_label(text: &str, tag_start: impl Into<usize>) -> Option<(u32, &str)> {
    let end = tag_start.into();
    let prefix = text.get(..end)?;
    let inner = prefix.strip_suffix(']')?;
    let open = inner.rfind('[')?;
    if open > 0 && inner.as_bytes().get(open - 1) == Some(&b'!') {
        return None;
    }
    let label = inner.get(open + 1..)?;
    if label.is_empty()
        || label
            .chars()
            .any(|character| matches!(character, '[' | ']' | '\n' | '\r'))
    {
        return None;
    }
    Some((u32::try_from(open).ok()?, label))
}

/// The link text fallback when neither the tag nor an adjacent Markdown label
/// wrote one: the symbol part of a qualified JSDoc target, or the target name.
fn default_link_label(entry: &DocLinkEntry, text: &str) -> String {
    // A `Owner#member` target names the member for a reader; the owner is
    // context, not the link text. The member span is the declaration's own
    // name, so it is the label even when the target also carries a signature.
    let range = entry
        .link
        .member_range
        .or(entry.link.symbol_range)
        .unwrap_or(entry.link.target_range);
    slice(text, range).to_string()
}

/// The URL a resolved declaration is linked by: its file URI and the
/// declaration's own line, so a client that understands the fragment opens the
/// declaration rather than the file's first line.
fn declaration_url(decl: &DocLinkDecl) -> String {
    let at = if decl.name_range.is_empty() {
        decl.range.start()
    } else {
        decl.name_range.start()
    };
    let line = decl.module.document.line_index().line_of(at) + 1;
    format!("{}#L{line}", decl.module.uri)
}

/// One Markdown link, with the author's label escaped for link text and the
/// destination escaped so a bracket, a parenthesis or a space cannot end the
/// link early.
fn markdown_link(label: &str, url: &str, code: bool) -> String {
    let text = if code {
        code_span(label)
    } else {
        escape_link_text(label)
    };
    format!("[{text}]({})", escape_link_destination(url))
}

/// The author's label as Markdown **link text**: the characters that would end
/// the text or start an inline construct are backslash-escaped, which is the
/// spelling CommonMark defines for them.
fn escape_link_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '`' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// The author's label as a Markdown **code span**, which is what `linkcode`
/// means.
///
/// A code span cannot contain its own delimiter, so the span is built from a run
/// of backticks one longer than the longest run the label holds; a label that
/// begins or ends with a backtick gets the padding space CommonMark strips
/// again, which is what keeps that backtick inside the code instead of next to
/// the delimiter. The label's own backticks therefore reach the reader
/// literally — they are author text, and a code span is where they belong.
fn code_span(text: &str) -> String {
    let longest = longest_backtick_run(text);
    let fence = "`".repeat(longest + 1);
    if text.starts_with('`') || text.ends_with('`') {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    }
}

/// The length of the longest run of backticks in `text`.
fn longest_backtick_run(text: &str) -> usize {
    let mut longest = 0usize;
    let mut current = 0usize;
    for c in text.chars() {
        if c == '`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    longest
}

/// A link destination that stays one destination: every character CommonMark
/// would read as the end of it (a space, a bracket pair, an angle or a quoting
/// character, a backtick) is percent-encoded, which is the URL spelling of the
/// same character.
fn escape_link_destination(url: &str) -> String {
    let mut escaped = String::with_capacity(url.len());
    for c in url.chars() {
        match c {
            c if c.is_whitespace() => escaped.push_str("%20"),
            '(' => escaped.push_str("%28"),
            ')' => escaped.push_str("%29"),
            '<' => escaped.push_str("%3C"),
            '>' => escaped.push_str("%3E"),
            '"' => escaped.push_str("%22"),
            '`' => escaped.push_str("%60"),
            '\\' => escaped.push_str("%5C"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// The tag text `range` spans, or `""` when it is not a slice of `text` (a
/// damaged range is not a label, and an empty one is visible as an empty link
/// rather than as a wrong name).
fn slice(text: &str, range: TextRange) -> &str {
    text.get(usize::from(range.start())..usize::from(range.end()))
        .unwrap_or_default()
}

/// The placeholder tokens of one rendering, keyed by the text they stand for.
///
/// Keying by text is what keeps a documentation block's dedup intact across two
/// declarations that repeat one comment: the same link renders the same token,
/// so the two rewritten comments are still byte-equal. The expansion runs once,
/// after the block is rendered, and a token can only stand for its own
/// replacement (the shared character appears in no replacement).
#[derive(Default)]
struct LinkTable {
    /// `(token, replacement)`, in first-seen order.
    entries: Vec<(String, String)>,
}

impl LinkTable {
    /// The token for `replacement`, allocating one when the replacement is new.
    fn token(&mut self, placeholder: char, replacement: &str) -> String {
        if let Some((token, _)) = self.entries.iter().find(|(_, known)| known == replacement) {
            return token.clone();
        }
        let token = format!("{placeholder}{}{placeholder}", self.entries.len());
        self.entries.push((token.clone(), replacement.to_string()));
        token
    }

    /// `rendered` with every token replaced by what it stands for.
    fn expand(&self, rendered: String) -> String {
        let mut expanded = rendered;
        for (token, replacement) in &self.entries {
            expanded = expanded.replace(token.as_str(), replacement);
        }
        expanded
    }
}
