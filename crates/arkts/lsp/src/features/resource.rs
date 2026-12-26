//! The resource (`$r`) LSP projection.
//!
//! This module turns the protocol-agnostic resource answers
//! ([`crate::resources::query`]) into `lsp_types` values, and only that:
//! every byte range is projected through the answering file's line index
//! ([`to_lsp_range_in`]) and every path becomes a `file://` URI through the
//! crate's one encoder.
//!
//! # Where the inputs come from
//!
//! Every `$r` query answers through the snapshot's [`ResourceVisibility`]: the
//! merged, nearest-scope-wins view of the current module, its declared HSP/HAR/
//! package dependencies and AppScope, built from the resource index and the
//! dependency edges the state owner publishes **together** in the snapshot's
//! configuration inputs ([`AnalysisSnapshot::config`],
//! [`AnalysisSnapshot::resource_visibility`]). The `$r(...)` occurrences are
//! read from the document's own parse ([`AnalysisSnapshot::parse_uri`]) — the
//! same green tree the ArkTS check pipeline lowers, so a `$r` occurrence is a
//! syntactic fact, not a text scan. Neither read touches the filesystem: an
//! unpublished file answers `None` (fail closed), which is what keeps `$r`
//! queries IO-free (`R1-NO-QUERY-IO`).
//!
//! # What this answers
//!
//! `$r` completion, definition and hover over the whole visible scope set;
//! missing/duplicate resource diagnostics when that visibility is complete —
//! an incomplete one (a missing manifest, a traversal budget hit) degrades the
//! answer instead of ever claiming a name is missing. `sys.*` and `$rawfile`
//! answer through [`crate::resources::sys_raw`]'s own identity families:
//! [`call_family`](crate::resources::call_family) is the single dispatch, each
//! caret asks its owning query, and the projections below are shared — so
//! completion, hover, definition and diagnostics agree per family.
//!
//! # References and rename
//!
//! `references` and `rename` answer for **app element identities** — a
//! [`ResourceId`] within one owning [`ResourceScope`]. The rules live in the
//! pure [`crate::resources::rename`] module; this layer collects the
//! occurrence facts from one snapshot's file table into an
//! [`OccurrenceTable`](crate::resources::OccurrenceTable) (zero IO: it reads
//! only published parses, published config text and the frozen index), and
//! projects the answers into `lsp_types`. A `$r` argument that is not exactly
//! one string-literal token (a template literal, a concatenation, a cast, a
//! method call) is an opaque dynamic risk: its run-time value is not a
//! syntactic fact, so no static answer may claim it is somebody else's
//! spelling. References never refuse — they report what the frozen table holds
//! and carry the completeness verdict in the pure outcome; rename **fails
//! closed**, refusing (never partially editing) whenever the edit set could be
//! short or wrong. `sys.*`/`$rawfile` references/rename, dynamic references and
//! resource **file** rename remain out of scope; a caret on one of those
//! answers nothing here.
//!
//! [`AnalysisSnapshot::config`]: crate::analysis::snapshot::AnalysisSnapshot::config
//! [`AnalysisSnapshot::resource_visibility`]: crate::analysis::snapshot::AnalysisSnapshot::resource_visibility
//! [`AnalysisSnapshot::parse_uri`]: crate::analysis::snapshot::AnalysisSnapshot::parse_uri
//! [`ResourceVisibility`]: crate::resources::ResourceVisibility
//! [`to_lsp_range_in`]: crate::features::lsp_projection::to_lsp_range_in

use std::path::PathBuf;
use std::sync::Arc;

use crate::analysis::module_graph::query_trace_enabled;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::config_lang::{ConfigDiagnostic, ConfigDocument, ConfigLimits};
use crate::features::config::{document_kind, to_lsp_config_diagnostic};
use crate::features::lsp_projection::to_lsp_range_in;
use crate::features::rename::{IncompleteProject, InvalidRename, RenameError};
use crate::resources::query::{call_covering, shift};
use crate::resources::rename::{
    DynamicRisk, OccurrenceRole, OccurrenceTable, ReferenceOccurrence, RenameTarget,
    ResourceRenameRefusal,
};
use crate::resources::{
    CallFamily, RCall, ResourceLimits, ResourceLocation, ResourceRefParse, ResourceVisibility,
    ScopeCoverage, call_family, carries_references, config_references, decode_literal, r_calls_in,
    r_completion, r_definition, r_diagnostics, r_hover, rawfile_completion, rawfile_definition,
    rawfile_diagnostics, rawfile_hover, sys_definition, sys_diagnostics, sys_hover,
};
use crate::syntax::TokenKind;
use crate::text::{
    Document, DocumentKind, LineIndex, TextPosition, TextRange, path_to_uri, uri_to_path,
};

/// One document's `$r` query inputs: its text and the parsed calls.
struct ResourceQuery {
    document: Document,
    calls: Vec<RCall>,
    /// The module the referencing document lives in, for resource visibility
    /// (`None` means the document is outside a known module, so AppScope is
    /// the only scope the query may see).
    module: Option<String>,
}

/// Resolve the source document `uri` names, without walking its parse for
/// resource calls.
fn source_document(snapshot: &AnalysisSnapshot, uri: &str) -> Option<Document> {
    if !document_kind(uri).is_source() {
        return None;
    }
    match snapshot.document(uri) {
        Some(document) => Some((**document).clone()),
        None => snapshot.input_document(uri),
    }
}

/// Resolve `uri` to its `$r` query inputs, or `None` when the document is not
/// a source document this snapshot has parsed.
fn query(snapshot: &AnalysisSnapshot, uri: &str) -> Option<ResourceQuery> {
    let document = source_document(snapshot, uri)?;
    // The parse is the query entry: no provider fallback, so an unparsed or
    // unpublished file answers `None` instead of reading.
    let parsed = snapshot.parse_uri(uri)?;
    let calls = r_calls_in(&parsed.output.green, TextPosition::new(0));
    let module = crate::features::config::document_module(snapshot, uri);
    Some(ResourceQuery {
        document,
        calls,
        module,
    })
}

/// The visibility this snapshot's `$r` queries answer through: the merged
/// scope set of the querying document's module, its declared dependencies and
/// AppScope, from the index and dependency edges published as one atomic
/// surface. The feature layer neither walks the dependency graph
/// nor re-reads the disk — it hands the query the snapshot's own shape.
fn visibility<'a>(snapshot: &'a AnalysisSnapshot, query: &ResourceQuery) -> ResourceVisibility<'a> {
    snapshot.resource_visibility(query.module.as_deref())
}

/// `$r(...)`/`$rawfile(...)` completion for a source document, projected.
///
/// `None` when the document is not a source document or has no parse; a source
/// document with no `$r` at the caret gets the empty (but non-`None`) answer
/// `r_completion` returns, so a caller can merge it with the ArkTS candidates
/// without special-casing "not a resource position". A rawfile caret is
/// dispatched by [`call_family`] to [`rawfile_completion`], and a `sys.`
/// segment completes from the SDK table inside [`r_completion`] itself.
///
/// The caret's token stream is asked first. Unless it sits in the direct string
/// argument of `$r`/`$rawfile`, the answer is empty and the full CST is not
/// walked to collect unrelated call sites.
pub fn resource_completion(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::CompletionList> {
    let document = source_document(snapshot, uri)?;
    // Preserve the feature's fail-closed contract: an unpublished parse
    // answers `None`, while a published parse outside a resource argument
    // answers the empty (but present) completion list below.
    let parsed = snapshot.parse_uri(uri)?;
    let caret = crate::features::caret::Lexer::new().caret(&document, position);
    let offset = caret.offset();
    let walks_parse = completion_can_name_resource(&caret);
    if !walks_parse {
        if resource_trace_enabled() {
            eprintln!("hapx-resource-completion cst_walked=false calls=0");
        }
        return Some(lsp_types::CompletionList {
            is_incomplete: false,
            items: Vec::new(),
        });
    }
    let calls = r_calls_in(&parsed.output.green, TextPosition::new(0));
    let query = ResourceQuery {
        module: crate::features::config::document_module(snapshot, uri),
        document,
        calls,
    };
    let visibility = visibility(snapshot, &query);
    if resource_trace_enabled() {
        let index = visibility.index();
        eprintln!(
            "hapx-resource-completion cst_walked=true calls={} index_rev={} index_files={} \
             index_scanned_bytes={} index_text_bytes={}",
            query.calls.len(),
            index.revision(),
            index.files_examined(),
            index.scanned_bytes(),
            index.text_bytes()
        );
    }
    let limits = ResourceLimits::default();
    let outcome = match call_family(&query.calls, offset) {
        Some(CallFamily::Rawfile) => rawfile_completion(&visibility, &query.calls, offset, &limits),
        // App and system identities complete through the one `$r` entry:
        // `r_completion` walks the namespace/kind/name segments itself and
        // routes a `sys.` spelling to the SDK table's names.
        _ => {
            let outcome = r_completion(&visibility, &query.calls, offset, &limits);
            if resource_trace_enabled() {
                let reading = visibility.index().completion_metrics().reading();
                eprintln!(
                    "hapx-resource-completion-answer scope={} enumerated={} hidden={} offered={} \
                     examined_bytes={} suppressed={} requests={} scopes_covered={} \
                     scopes_unobserved={}",
                    match reading.last.coverage {
                        Some(ScopeCoverage::Covered) => "covered",
                        Some(ScopeCoverage::Unobserved) => "unobserved",
                        None => "none",
                    },
                    reading.last.enumerated,
                    reading.last.hidden,
                    reading.last.offered,
                    reading.last.examined_bytes,
                    reading.last.suppressed.token(),
                    reading.requests,
                    reading.scopes_covered,
                    reading.scopes_unobserved
                );
            }
            outcome
        }
    };
    Some(lsp_types::CompletionList {
        is_incomplete: outcome.is_incomplete,
        items: outcome
            .items
            .iter()
            .map(|item| lsp_types::CompletionItem {
                label: item.label.clone(),
                kind: Some(match item.kind {
                    // The `app` namespace is the first segment; a kind or a
                    // name is a value under it.
                    None => lsp_types::CompletionItemKind::MODULE,
                    Some(_) => lsp_types::CompletionItemKind::VALUE,
                }),
                detail: item.detail.clone(),
                text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                    range: to_lsp_range_in(
                        query.document.text(),
                        query.document.line_index(),
                        outcome.replace,
                    ),
                    new_text: item.insert_text.clone(),
                })),
                sort_text: Some(item.label.clone()),
                ..lsp_types::CompletionItem::default()
            })
            .collect(),
    })
}

/// Resource completion only answers inside the first string argument of a
/// `$r`/`$rawfile` call. Every other caret can be rejected from the token
/// stream without walking the full CST for call sites.
fn completion_can_name_resource(caret: &crate::features::caret::Caret<'_>) -> bool {
    let Some(at) = caret.token() else {
        return false;
    };
    let tokens = caret.tokens();
    if tokens[at.index].kind != TokenKind::String {
        return false;
    }
    let Some(callee) = at.index.checked_sub(2) else {
        return false;
    };
    let name_range = tokens[callee].range;
    let start = u32::from(name_range.start()) as usize;
    let end = u32::from(name_range.end()) as usize;
    tokens
        .get(at.index - 1)
        .is_some_and(|token| token.kind == TokenKind::LParen)
        && tokens[callee].kind == TokenKind::Ident
        && caret
            .text()
            .get(start..end)
            .is_some_and(|name| matches!(name, "$r" | "$rawfile"))
}

fn resource_trace_enabled() -> bool {
    query_trace_enabled()
}

/// `$r(...)`/`$rawfile(...)` hover, projected through the one dispatch in
/// [`call_family`]: an `app.*` caret answers from [`r_hover`], a `sys.*` caret
/// from [`sys_hover`] (with its SDK/API provenance), and a `$rawfile` caret
/// from [`rawfile_hover`]. The three answers share [`RHoverOutcome`]
/// ([`crate::resources::RHoverOutcome`]), so the projection below — and the
/// editor's rendering — cannot diverge between the families.
///
/// A media identity's answer also carries the previews `r_hover` rendered from
/// the loader-published bytes: a `data:` image per visible declaration (the
/// only image source the hover client's Markdown renders) with this crate's encoded
/// `file:` URI beside it. The metadata stays first; a media file without
/// loaded bytes — not an image, over the preview bound, unreadable — keeps
/// that textual metadata and names the unavailable preview instead.
pub fn resource_hover(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::Hover> {
    let query = query(snapshot, uri)?;
    let offset = crate::features::caret::Lexer::new()
        .caret(&query.document, position)
        .offset();
    let visibility = visibility(snapshot, &query);
    let hover = match call_family(&query.calls, offset) {
        Some(CallFamily::Sys) => sys_hover(&visibility, &query.calls, offset),
        Some(CallFamily::Rawfile) => rawfile_hover(&visibility, &query.calls, offset),
        _ => r_hover(&visibility, &query.calls, offset),
    }?;
    Some(lsp_types::Hover {
        contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: hover.markdown,
        }),
        range: Some(to_lsp_range_in(
            query.document.text(),
            query.document.line_index(),
            hover.range,
        )),
    })
}

/// [`resource_hover`] rendered for the hover markup the client negotiated.
///
/// A Markdown client receives the previews unchanged. A client that negotiated
/// `PlainText` receives the same resource facts with the Markdown syntax and
/// the embedded image payload removed: the preview falls back to its
/// percent-encoded `file:` URI, which a plain-text hover can still show (and a
/// terminal can still open). The metadata, completeness notes and the
/// "Preview unavailable" reason survive this projection word for word.
pub fn resource_hover_as(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    markup: lsp_types::MarkupKind,
) -> Option<lsp_types::Hover> {
    Some(project_hover_markup(
        resource_hover(snapshot, uri, position)?,
        markup,
    ))
}

/// Project one already-rendered Markdown hover onto the negotiated markup.
///
/// The configuration `$media:` hover shares its renderer with the ETS `$r`
/// hover, so it needs the exact same PlainText fallback without a second text
/// renderer. A Markdown client gets the hover untouched; a `PlainText` client
/// gets [`plain_text_hover`]'s syntax-free form and the file URI in place of
/// the embedded image.
pub(crate) fn project_hover_markup(
    mut hover: lsp_types::Hover,
    markup: lsp_types::MarkupKind,
) -> lsp_types::Hover {
    if markup == lsp_types::MarkupKind::PlainText
        && let lsp_types::HoverContents::Markup(contents) = &mut hover.contents
    {
        contents.kind = lsp_types::MarkupKind::PlainText;
        contents.value = plain_text_hover(&contents.value);
    }
    hover
}

/// The resource answers are one fixed Markdown subset (headings, bullets,
/// backticked facts, one inline link per preview, and the image line). This
/// removes that syntax for a plain-text hover without parsing Markdown: image
/// lines are dropped (their link line above already names the file), heading
/// markers, emphasis and code ticks disappear, and `[label](<uri>)` becomes
/// `label (uri)`.
fn plain_text_hover(markdown: &str) -> String {
    let mut lines = Vec::new();
    for line in markdown.lines() {
        // An image line is rendering-only: the data payload is not text a
        // reader can use, while the link line before it carries the file URI.
        if line.starts_with("![") {
            continue;
        }
        let line = line.trim_start_matches('#').trim_start();
        let line = line.replace("**", "").replace('`', "");
        lines.push(unwrap_markdown_link(&line));
    }
    lines.join("\n")
}

/// Turn every `[label](<destination>)` in `line` into `label (destination)`.
///
/// The loop only commits a replacement when the whole link spelling is there;
/// otherwise the rest is copied verbatim, so a resource name containing `[`
/// can never make the projection lose text.
fn unwrap_markdown_link(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find("](") else {
            out.push_str(rest);
            return out;
        };
        let after_destination = &after[close + 2..];
        // An angle-bracketed destination may itself contain `)`, so find the
        // closing `>` first; only a bare destination ends at the first `)`.
        let (destination, next) = if let Some(inner) = after_destination.strip_prefix('<') {
            let Some(close_angle) = inner.find('>') else {
                out.push_str(rest);
                return out;
            };
            if !inner[close_angle + 1..].starts_with(')') {
                out.push_str(rest);
                return out;
            }
            (&inner[..close_angle], close_angle + 3)
        } else {
            let Some(end) = after_destination.find(')') else {
                out.push_str(rest);
                return out;
            };
            (&after_destination[..end], end + 1)
        };
        out.push_str(&rest[..open]);
        out.push_str(&after[..close]);
        out.push_str(" (");
        out.push_str(destination);
        out.push(')');
        rest = &after_destination[next..];
    }
    out.push_str(rest);
    out
}

/// `$r(...)`/`$rawfile(...)` definition: every declaration of the reference,
/// base first, as `Location`s in the declaration files' own coordinates.
///
/// Dispatch follows [`call_family`], the same decision hover and diagnostics
/// use: an `app.*` caret answers from [`r_definition`], a `sys.*` caret from
/// [`sys_definition`] (the SDK table's own declaration files, when the table
/// carried locations), and a `$rawfile` caret from [`rawfile_definition`]
/// (the file itself). All three yield the same (file, range) pair and share
/// [`project_locations`] below.
///
/// The declaration file's text comes from the snapshot (overlay first); a
/// binary media file has no text, so its zero range projects to `(0,0)-(0,0)`
/// and the location still names the file the editor can open.
pub fn resource_definitions(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Vec<lsp_types::Location> {
    let Some(query) = query(snapshot, uri) else {
        return Vec::new();
    };
    let offset = crate::features::caret::Lexer::new()
        .caret(&query.document, position)
        .offset();
    let visibility = visibility(snapshot, &query);
    let locations: Vec<ResourceLocation> = match call_family(&query.calls, offset) {
        Some(CallFamily::Sys) => sys_definition(&visibility, &query.calls, offset),
        Some(CallFamily::Rawfile) => rawfile_definition(&visibility, &query.calls, offset),
        _ => r_definition(&visibility, &query.calls, offset)
            .map(|outcome| {
                outcome
                    .targets
                    .into_iter()
                    .map(|target| ResourceLocation {
                        file: target.file,
                        range: target.range,
                    })
                    .collect()
            })
            .unwrap_or_default(),
    };
    project_locations(snapshot, &locations)
}

/// Every **resolved** `$r`/`$rawfile`/`sys.*` reference in a source document:
/// the reference's own value range and the file the owning query names.
///
/// The reference set is the document's real parse (`r_calls_in`), the family
/// decision is [`call_family`], and each target is the first answer of exactly
/// the query the caret-based surfaces use ([`r_definition`],
/// [`rawfile_definition`], [`sys_definition`]) — so a link and a definition of
/// the same reference cannot name different files. An unresolved, shadowed or
/// dynamic reference contributes nothing; this reader never invents a target
/// from a partial resource surface.
pub(crate) fn resource_link_targets(
    snapshot: &AnalysisSnapshot,
    uri: &str,
) -> Vec<(crate::text::TextRange, PathBuf)> {
    let Some(query) = query(snapshot, uri) else {
        return Vec::new();
    };
    let visibility = visibility(snapshot, &query);
    let mut targets = Vec::new();
    for call in &query.calls {
        let Some(range) = literal_content(call) else {
            continue;
        };
        let offset = call.argument_range.start();
        let Some(family) = call_family(&query.calls, offset) else {
            continue;
        };
        let location = match family {
            CallFamily::Sys => sys_definition(&visibility, &query.calls, offset)
                .into_iter()
                .next(),
            CallFamily::Rawfile => rawfile_definition(&visibility, &query.calls, offset)
                .into_iter()
                .next(),
            CallFamily::App => r_definition(&visibility, &query.calls, offset)
                .and_then(|outcome| outcome.targets.into_iter().next())
                .map(|target| ResourceLocation {
                    file: target.file,
                    range: target.range,
                }),
        };
        let Some(location) = location else {
            continue;
        };
        targets.push((range, location.file));
    }
    targets
}

/// The span between a resource literal's quotes, when the argument is the
/// string literal [`call_family`] resolved.
fn literal_content(call: &RCall) -> Option<crate::text::TextRange> {
    let range = call.argument_range;
    if u32::from(range.len()) < 2 || !matches!(call.quote, '\'' | '"') {
        return None;
    }
    Some(crate::text::TextRange::new(
        range.start() + text_size::TextSize::from(1),
        range.end() - text_size::TextSize::from(1),
    ))
}

/// Project `(file, range)` answers into `Location`s, resolving each file's
/// text through the snapshot (overlay first).
fn project_locations(
    snapshot: &AnalysisSnapshot,
    locations: &[ResourceLocation],
) -> Vec<lsp_types::Location> {
    locations
        .iter()
        .filter_map(|target| {
            let uri: lsp_types::Uri = path_to_uri(&target.file).parse().ok()?;
            // A system-resource declaration lives in the SDK table, whose file
            // is not part of the project inputs and is never read by a query:
            // the verified text traveled with the frozen source record, so the
            // byte range projects to the declaration's own line/character
            // without IO. Every other target's text comes from the snapshot.
            let text = match snapshot.text_for_path(&target.file) {
                Some(text) => text,
                None => snapshot
                    .config()
                    .sys_table
                    .source_for(&target.file)
                    .map(|source| Arc::clone(&source.text))
                    .unwrap_or_default(),
            };
            let index = crate::text::LineIndex::new(&text);
            Some(lsp_types::Location {
                uri,
                range: to_lsp_range_in(&text, &index, target.range),
            })
        })
        .collect()
}

/// `$r`/`$rawfile` diagnostics for a source document, plus the **content
/// identity** of that report half.
///
/// The identity is what the pull-diagnostics result id for an ETS document
/// folds in: a resource file changing on disk must invalidate a
/// cached report even when the ETS text did not move. It is a digest of exactly
/// what this half publishes — the projected diagnostics in the order they were
/// merged and sorted in, plus whether the visibility they were read through was
/// complete — so it is a pure function of the snapshot's frozen inputs: two
/// processes over the same bytes derive the same identity, and a repeat pull on
/// one snapshot derives it again. A resource change that does not move this
/// file's items (an unrelated module's string table, say) leaves the identity
/// alone, so it cannot cause a full re-publication this report does not need.
///
/// Deliberately **not** [`ResourceIndex::revision`](crate::resources::ResourceIndex::revision):
/// that is a process-global monotone build counter whose module docs make it
/// incomparable across processes, so folding it into a result id would move the
/// id on every restart and on every rebuild that changed nothing this report
/// publishes.
///
/// Three claims, one per identity family, merged in source order by range:
/// [`r_diagnostics`] over app ids, [`sys_diagnostics`] over `sys.*` (silent
/// unless the SDK table is complete — a missing SDK never mass-reports), and
/// [`rawfile_diagnostics`] over `$rawfile` (case-exact existence plus
/// out-of-bounds spellings). They share `RCall` inputs and the same
/// `ConfigDiagnostic` shape, so a caret's hover, definition and diagnostic
/// answer come from the same frozen facts.
pub fn resource_diagnostics(
    snapshot: &AnalysisSnapshot,
    uri: &str,
) -> (Vec<lsp_types::Diagnostic>, String) {
    // No resource surface at all (a non-source document, an unpublished or
    // unparsed file): the empty items carry the empty identity, and no
    // visibility answer took part in deriving it.
    let Some(query) = query(snapshot, uri) else {
        return (Vec::new(), report_identity(&[], "no-visibility"));
    };
    let visibility = visibility(snapshot, &query);
    let limits = ResourceLimits::default();
    let mut diagnostics: Vec<ConfigDiagnostic> = r_diagnostics(&visibility, &query.calls, &limits);
    diagnostics.extend(sys_diagnostics(&visibility, &query.calls, &limits));
    diagnostics.extend(rawfile_diagnostics(&visibility, &query.calls, &limits));
    diagnostics.sort_by_key(|diagnostic| diagnostic.range.start());
    let items: Vec<lsp_types::Diagnostic> = diagnostics
        .iter()
        .map(|diagnostic| to_lsp_config_diagnostic(&query.document, diagnostic))
        .collect();
    let identity = report_identity(&items, visibility.completeness().token());
    (items, identity)
}

/// The recipe version of [`report_identity`].
///
/// It is hashed with the content so a future change to *how* the identity is
/// derived cannot collide with an id an older build handed out: a client
/// holding the old id earns a full report instead of an `Unchanged` for a
/// report whose recipe moved.
const REPORT_IDENTITY_RECIPE: &str = "resource-report-content-v1";

/// The cross-process-stable content identity of one resource report half.
///
/// The parts are exactly the facts the published items are — every field
/// [`to_lsp_config_diagnostic`] fills: the range, the severity, the code, the
/// source and the message — for each item in order, plus the visibility token,
/// so a completeness statement that changes what the same empty item list means
/// also moves the identity. A field that projection starts publishing needs a
/// [`REPORT_IDENTITY_RECIPE`] bump beside it, or two different reports could
/// derive the same identity.
///
/// The parts are separated by [`super::diagnostics::digest`], so no message can
/// forge a boundary (0xff is not valid UTF-8). Nothing process-local takes
/// part: no build revision, no interned id, no hash-map order.
fn report_identity(items: &[lsp_types::Diagnostic], completeness: &str) -> String {
    let mut fields: Vec<String> = Vec::with_capacity(items.len() * 5 + 2);
    fields.push(REPORT_IDENTITY_RECIPE.to_string());
    fields.push(completeness.to_string());
    for item in items {
        fields.push(format!(
            "range:{},{}-{},{}",
            item.range.start.line,
            item.range.start.character,
            item.range.end.line,
            item.range.end.character
        ));
        fields.push(format!("severity:{:?}", item.severity));
        fields.push(match &item.code {
            Some(lsp_types::NumberOrString::String(code)) => format!("code:{code}"),
            Some(lsp_types::NumberOrString::Number(code)) => format!("code:#{code}"),
            None => "code:none".to_string(),
        });
        fields.push(format!("source:{:?}", item.source));
        fields.push(format!("message:{}", item.message));
    }
    let parts: Vec<&[u8]> = fields.iter().map(|field| field.as_bytes()).collect();
    super::diagnostics::digest(&parts)
}
// ----------------------------------------------------- references and rename
//
// The rules live in the pure `resources::rename` module; this layer only
// collects the occurrence facts from one snapshot (zero IO) and projects the
// answers..

/// The resource identity a caret names, plus the exact source range of the
/// name token under the caret (the token a `prepareRename` advertises and a
/// rename rewrites). `None` range means the decoded→source map cannot place it.
struct CaretTarget {
    target: RenameTarget,
    name_range: Option<TextRange>,
}

/// Whether `offset` sits inside `range` (both ends are caret positions).
fn contains_offset(range: TextRange, offset: TextPosition) -> bool {
    range.start() <= offset && offset <= range.end()
}

/// The exact source range of a static `$r` call's **name segment** (the third
/// dot-segment), or `None` when the decoded→source map cannot represent it (the
/// span cuts an escape). A rename rewrites exactly this range.
fn ets_name_range(call: &RCall) -> Option<TextRange> {
    let decoded = decode_literal(&call.raw);
    let value_len = decoded.value.len();
    let name_start = decoded.value.rfind('.')? + 1;
    if name_start >= value_len {
        return None;
    }
    let span = decoded.source_span(name_start..value_len)?;
    Some(shift(call.argument_range.start(), span))
}

/// The longest static, escape-free prefix of a dynamic (`$r`) argument's value.
///
/// A template literal carries everything before its first interpolation; a
/// backslash in that prefix makes it opaque (the empty prefix), because this
/// layer does not decode escapes it cannot prove. An empty prefix means "could
/// spell any identity" — the conservative, fail-closed reading.
fn dynamic_prefix(call: &RCall) -> String {
    let inner = call
        .raw
        .strip_prefix('`')
        .and_then(|trimmed| trimmed.strip_suffix('`'))
        .unwrap_or(&call.raw);
    let before = inner.split("${").next().unwrap_or("");
    if before.contains('\\') {
        String::new()
    } else {
        before.to_string()
    }
}

/// Project one byte range in `path` into an LSP range through that file's own
/// text (overlay first) and line index.
fn project_range(
    snapshot: &AnalysisSnapshot,
    path: &std::path::Path,
    range: TextRange,
) -> Option<lsp_types::Range> {
    let text = snapshot.text_for_path(path)?;
    let index = LineIndex::new(&text);
    Some(to_lsp_range_in(&text, &index, range))
}

/// Resolve the caret at `uri`/`position` to the app-resource identity it names,
/// or `None` when the caret is not on one (an ArkTS symbol, a `sys.*`/`$rawfile`
/// reference, a dynamic call, plain text). This reads only the caret document's
/// own parse and the frozen index — never the whole file table — so it is cheap
/// enough for the request gate to ask.
fn caret_target(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<CaretTarget> {
    let path = uri_to_path(uri)?;
    let module = crate::features::config::document_module(snapshot, uri);
    match document_kind(uri) {
        DocumentKind::Source(_) => {
            let query = query(snapshot, uri)?;
            let offset = crate::features::caret::Lexer::new()
                .caret(&query.document, position)
                .offset();
            let call = call_covering(&query.calls, offset, false)?;
            // `id()` is `Some` only for a non-shadowed static `app.*` reference,
            // so a `sys.*`/`$rawfile`/dynamic caret answers `None` here.
            let id = call.id()?;
            let name_range = ets_name_range(call);
            Some(CaretTarget {
                target: RenameTarget {
                    id: id.clone(),
                    owner: None,
                    caret_module: module,
                },
                name_range,
            })
        }
        DocumentKind::Json | DocumentKind::Json5 => {
            let document = match snapshot.document(uri) {
                Some(document) => (**document).clone(),
                None => snapshot.input_document(uri)?,
            };
            let offset = crate::features::caret::Lexer::new()
                .caret(&document, position)
                .offset();
            // A caret on an element file's own `name` value names the
            // declaration directly, so the owning scope is a fact.
            let index = snapshot.config().resources.as_ref();
            if let Some(declaration) = index.declarations().find(|declaration| {
                declaration.file == path
                    && !declaration.name_range.is_empty()
                    && contains_offset(declaration.name_range, offset)
            }) {
                return Some(CaretTarget {
                    target: RenameTarget {
                        id: declaration.id.clone(),
                        owner: Some(declaration.scope.clone()),
                        caret_module: module,
                    },
                    name_range: Some(declaration.name_range),
                });
            }
            // Otherwise a caret on a `$type:name` reference value — but only in
            // a document the scan also reads static uses from, or `prepareRename`
            // could advertise a caret the rename's edit set omits. The role
            // rule is `carries_references`'s, the same one `occurrence_table`
            // applies.
            if !carries_references(snapshot.config().layout.role_of(&path)) {
                return None;
            }
            let dialect = DocumentKind::from_path(&path).config_dialect()?;
            let parsed = ConfigDocument::parse_with_config_limits(
                document.text(),
                dialect,
                &ConfigLimits::default(),
            );
            let reference = config_references(&parsed)
                .into_iter()
                .find(|reference| contains_offset(reference.range, offset))?;
            Some(CaretTarget {
                target: RenameTarget {
                    id: reference.id.clone(),
                    owner: None,
                    caret_module: module,
                },
                name_range: reference.name_range,
            })
        }
        DocumentKind::Other => None,
    }
}

/// Collect every static resource occurrence in the snapshot's file table into
/// the pure planner's [`OccurrenceTable`], plus the completeness facts (unparsed
/// documents, stale declaration files, table completeness) the refusal rules
/// read. Zero IO: it reads only published parses, published config text and the
/// frozen index, never the provider.
fn occurrence_table(snapshot: &AnalysisSnapshot) -> OccurrenceTable {
    let mut table = OccurrenceTable {
        table_complete: snapshot.project_inputs_complete(),
        ..OccurrenceTable::default()
    };
    for path in snapshot.known_paths() {
        let uri = path_to_uri(&path);
        let module = crate::features::config::document_module(snapshot, &uri);
        match DocumentKind::from_path(&path) {
            DocumentKind::Source(_) => {
                let Some(parsed) = snapshot.parse_uri(&uri) else {
                    // A published source whose parse the snapshot cannot answer:
                    // its uses are unknown, so the table is short.
                    table.unparsed.push(path);
                    continue;
                };
                let calls = r_calls_in(&parsed.output.green, TextPosition::new(0));
                for call in &calls {
                    if call.shadowed {
                        continue;
                    }
                    match &call.parsed {
                        ResourceRefParse::Static(id) => {
                            table.references.push(ReferenceOccurrence {
                                file: path.clone(),
                                module: module.clone(),
                                id: id.clone(),
                                name_range: ets_name_range(call),
                                literal_range: call.argument_range,
                                role: OccurrenceRole::EtsUse,
                            })
                        }
                        // A template literal: a risk bounded by its static prefix.
                        ResourceRefParse::Dynamic => table.dynamic.push(DynamicRisk {
                            file: path.clone(),
                            range: call.argument_range,
                            static_prefix: dynamic_prefix(call),
                        }),
                        // Every shape that is not a single string literal is
                        // opaque: the argument's run-time value is not a
                        // syntactic fact, so any expression spelling
                        // (`'app.string.' + suffix`, `'x'.toString()`,
                        // `'x' as string`) could evaluate to the identity and
                        // must not be presented as "some other spelling". A
                        // literal string that is not an app reference is
                        // provably fixed and contributes nothing.
                        _ if !call.string_literal => table.dynamic.push(DynamicRisk {
                            file: path.clone(),
                            range: call.argument_range,
                            static_prefix: String::new(),
                        }),
                        _ => {}
                    }
                }
            }
            DocumentKind::Json | DocumentKind::Json5 => {
                let role = snapshot.config().layout.role_of(&path);
                if !carries_references(role) {
                    continue;
                }
                let Some(dialect) = DocumentKind::from_path(&path).config_dialect() else {
                    continue;
                };
                let Some(text) = snapshot.text_for_path(&path) else {
                    continue;
                };
                let parsed = ConfigDocument::parse_with_config_limits(
                    &text,
                    dialect,
                    &ConfigLimits::default(),
                );
                if parsed.cst().is_degraded() {
                    // A tree a budget cut short can hide a reference, so this
                    // document's uses are unknown rather than empty.
                    table.unparsed.push(path);
                    continue;
                }
                for reference in config_references(&parsed) {
                    table.references.push(ReferenceOccurrence {
                        file: path.clone(),
                        module: module.clone(),
                        id: reference.id.clone(),
                        name_range: reference.name_range,
                        literal_range: reference.range,
                        role: OccurrenceRole::ConfigUse,
                    });
                }
            }
            DocumentKind::Other => {}
        }
    }
    // A declaration file whose frozen index text and current document text
    // disagree (an unsaved overlay) may hold a stale declaration set. Only an
    // element file has frozen text in the index: a media/profile declaration's
    // name is the file name, so it has no declaration text to go stale and the
    // index never stores any.
    let index = snapshot.config().resources.as_ref();
    let mut seen: Vec<&std::path::Path> = Vec::new();
    for declaration in index.declarations() {
        if seen.contains(&declaration.file.as_path()) {
            continue;
        }
        seen.push(&declaration.file);
        let Some(frozen) = index.text_of(&declaration.file) else {
            continue;
        };
        if snapshot.text_for_path(&declaration.file).as_deref() != Some(frozen) {
            table.stale.push(declaration.file.clone());
        }
    }
    table
}

/// Project the pure reference locations into `Location`s, resolving each file's
/// text through the snapshot (overlay first).
fn project_reference_locations(
    snapshot: &AnalysisSnapshot,
    locations: &[crate::resources::rename::ResourceReferenceLocation],
) -> Vec<lsp_types::Location> {
    let as_resource: Vec<ResourceLocation> = locations
        .iter()
        .map(|location| ResourceLocation {
            file: location.file.clone(),
            range: location.range,
        })
        .collect();
    project_locations(snapshot, &as_resource)
}

/// `textDocument/references` for an app-resource caret: the identity's
/// declarations (when `include_declaration`) plus every static use that resolves
/// to it. `None` when the caret is not on an app resource. References never
/// refuse — the pure outcome carries the completeness verdict; the projection
/// reports what the frozen table holds.
pub fn resource_references(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    include_declaration: bool,
) -> Option<Vec<lsp_types::Location>> {
    let caret = caret_target(snapshot, uri, position)?;
    let table = occurrence_table(snapshot);
    let outcome = crate::resources::rename::resource_references(
        &snapshot.config().resources,
        &snapshot.config().dependencies,
        &ResourceLimits::default(),
        &caret.target,
        &table,
        include_declaration,
    );
    Some(project_reference_locations(snapshot, &outcome.locations))
}

/// `textDocument/prepareRename` for an app-resource caret: advertises the name
/// token a rename would rewrite, or `None` where a rename would refuse (the
/// convention the navigation half follows too — never advertise an edit the
/// rename would reject).
pub fn resource_prepare_rename(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::PrepareRenameResponse> {
    let caret = caret_target(snapshot, uri, position)?;
    let table = occurrence_table(snapshot);
    crate::resources::rename::prepare_resource_rename(
        &snapshot.config().resources,
        &snapshot.config().dependencies,
        &ResourceLimits::default(),
        &caret.target,
        &table,
    )
    .ok()
    .flatten()?;
    // Advertise the name token under the caret; an unmappable range advertises
    // nothing (the rename would refuse it too).
    let path = uri_to_path(uri)?;
    let range = caret.name_range?;
    let lsp_range = project_range(snapshot, &path, range)?;
    Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
        range: lsp_range,
        placeholder: caret.target.id.name.clone(),
    })
}

/// `textDocument/rename` for an app-resource caret: a complete
/// [`lsp_types::WorkspaceEdit`] rewriting every declaration of the identity in
/// the owning scope and every static use that resolves to it, or a
/// [`RenameError`] refusal. `Ok(None)` means the caret names no app resource at
/// all, so the caller may fall through to the navigation half; a caret on an
/// app-resource spelling always answers an edit or a refusal, never `Ok(None)`.
///
/// A refusal is **never** a partial edit: the pure planner returns no edits at
/// all when the set could be short or wrong, and the refusal is surfaced as an
/// invalid-name (`InvalidParams`) or incomplete-project (`RequestFailed`) error.
pub fn resource_rename(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> Result<Option<lsp_types::WorkspaceEdit>, RenameError> {
    let Some(caret) = caret_target(snapshot, uri, position) else {
        return Ok(None);
    };
    let table = occurrence_table(snapshot);
    let plan = crate::resources::rename::plan_resource_rename(
        &snapshot.config().resources,
        &snapshot.config().dependencies,
        &ResourceLimits::default(),
        &caret.target,
        new_name,
        &table,
    );
    match plan {
        Ok(Some(plan)) => match build_workspace_edit(snapshot, &plan, new_name) {
            Some(edit) => Ok(Some(edit)),
            None => Err(RenameError::IncompleteProject(IncompleteProject(format!(
                "cannot rename '{}': an edit of the plan cannot be placed in its document, so the edit set would be partial",
                caret.target.id.display()
            )))),
        },
        Ok(None) => Ok(None),
        Err(refusal) => {
            let message = refusal.message(&caret.target.id, new_name);
            Err(match refusal {
                ResourceRenameRefusal::InvalidName(_) => {
                    RenameError::Invalid(InvalidRename(message))
                }
                _ => RenameError::IncompleteProject(IncompleteProject(message)),
            })
        }
    }
}

/// Group a rename plan's edits into a [`lsp_types::WorkspaceEdit`], projecting
/// each edit's byte range through its file's own text and line index. Every
/// edit's new text is the new name (a resource name needs no escaping).
///
/// `None` when any edit cannot be placed (no text for its file, or an
/// unparsable URI): a workspace edit that silently dropped one occurrence
/// would be the partial edit the fail-closed rule forbids, so the caller
/// refuses instead.
fn build_workspace_edit(
    snapshot: &AnalysisSnapshot,
    plan: &crate::resources::rename::ResourceRenamePlan,
    new_name: &str,
) -> Option<lsp_types::WorkspaceEdit> {
    // Group per occurrence URI (the historical grouping: `Uri` has interior
    // mutability and cannot serve as a hash key under `clippy::mutable_key_type`).
    let mut groups: Vec<(lsp_types::Uri, Vec<lsp_types::TextEdit>)> = Vec::new();
    for edit in &plan.edits {
        let uri: lsp_types::Uri = path_to_uri(&edit.file).parse().ok()?;
        let range = project_range(snapshot, &edit.file, edit.range)?;
        let text_edit = lsp_types::TextEdit {
            range,
            new_text: new_name.to_string(),
        };
        match groups.iter_mut().find(|(known, _)| *known == uri) {
            Some((_, edits)) => edits.push(text_edit),
            None => groups.push((uri, vec![text_edit])),
        }
    }
    Some(lsp_types::WorkspaceEdit {
        changes: Some(groups.into_iter().collect()),
        document_changes: None,
        change_annotations: None,
    })
}

/// Whether the caret names an app resource at all (used by the request gate to
/// decide if a whole-project table load is warranted before a rename).
pub fn is_resource_caret(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> bool {
    caret_target(snapshot, uri, position).is_some()
}

#[cfg(test)]
mod tests {
    use super::unwrap_markdown_link;

    #[test]
    fn link_unwrapping_keeps_parentheses_inside_an_angle_destination() {
        assert_eq!(
            unwrap_markdown_link("[icon.png](<file:///a(b).png>)"),
            "icon.png (file:///a(b).png)"
        );
    }
    use super::*;

    #[test]
    fn completion_only_walks_the_parse_for_resource_call_literals() {
        let text = "const call = fn('ordinary');\nconst value = $r('app.string.app_name');\nconst file = $rawfile('pages/index.ets');\n";
        let document = Document::from_lsp("file:///resource-completion.ets", "ets", 1, text);
        let lexer = crate::features::caret::Lexer::new();
        let position = |line, character| lsp_types::Position { line, character };

        assert!(!completion_can_name_resource(
            &lexer.caret(&document, position(0, 18))
        ));
        assert!(completion_can_name_resource(
            &lexer.caret(&document, position(1, 20))
        ));
        assert!(completion_can_name_resource(
            &lexer.caret(&document, position(2, 25))
        ));
    }

    fn item(message: &str) -> lsp_types::Diagnostic {
        lsp_types::Diagnostic {
            range: lsp_types::Range::new(
                lsp_types::Position::new(1, 2),
                lsp_types::Position::new(1, 9),
            ),
            severity: Some(lsp_types::DiagnosticSeverity::ERROR),
            code: Some(lsp_types::NumberOrString::String(
                "resource-missing".to_string(),
            )),
            source: Some("resource".to_string()),
            message: message.to_string(),
            ..lsp_types::Diagnostic::default()
        }
    }

    /// The identity is a pure function of the published content: equal items
    /// and an equal completeness statement derive the same token every time,
    /// and any published field moving derives a different one.
    #[test]
    fn the_report_identity_is_a_function_of_the_published_content() {
        let same = report_identity(&[item("resource app.string.a is not declared")], "complete");
        assert_eq!(
            same,
            report_identity(&[item("resource app.string.a is not declared")], "complete"),
            "the same content derives the same identity"
        );
        assert_ne!(
            same,
            report_identity(&[item("resource app.string.b is not declared")], "complete"),
            "the message is part of the identity"
        );
        assert_ne!(
            same,
            report_identity(
                &[item("resource app.string.a is not declared")],
                "incomplete"
            ),
            "the visibility the answer was read through is part of the identity"
        );
        assert_ne!(
            same,
            report_identity(&[], "complete"),
            "an empty report half is not the report that carries an item"
        );
        assert_ne!(
            same,
            report_identity(
                &[
                    item("resource app.string.a is not declared"),
                    item("resource app.string.a is not declared"),
                ],
                "complete"
            ),
            "two identical items are not one"
        );
        assert_ne!(
            same,
            report_identity(
                &[lsp_types::Diagnostic {
                    severity: Some(lsp_types::DiagnosticSeverity::WARNING),
                    ..item("resource app.string.a is not declared")
                }],
                "complete"
            ),
            "the severity is part of the identity"
        );
        assert_ne!(
            same,
            report_identity(
                &[lsp_types::Diagnostic {
                    range: lsp_types::Range::new(
                        lsp_types::Position::new(0, 0),
                        lsp_types::Position::new(1, 9),
                    ),
                    ..item("resource app.string.a is not declared")
                }],
                "complete"
            ),
            "the range is part of the identity"
        );
        assert_eq!(
            report_identity(&[], "complete"),
            report_identity(&[], "complete"),
            "a clean file's report half has one stable identity"
        );
        assert_eq!(
            report_identity(&[], "complete").len(),
            64,
            "the identity is one sha256 hex digest"
        );
    }

    /// A message cannot forge the field boundary between two items: the digest
    /// separates its parts with a byte no UTF-8 message can contain.
    #[test]
    fn a_message_cannot_forge_an_item_boundary() {
        let first = report_identity(&[item("a"), item("b")], "complete");
        let second = report_identity(&[item("a\u{ff}b")], "complete");
        assert_ne!(
            first, second,
            "two items spelled apart are not the one item spelled together"
        );
    }
}
