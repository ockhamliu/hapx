//! Protocol-agnostic `$r` queries: completion, definition, hover, diagnostics.
//!
//! Every function here is pure: it reads a [`ResourceVisibility`] — the
//! dependency-merged, priority-ordered answer the state owner's frozen inputs
//! imply — and the [`RCall`]s of one document, and returns byte ranges. The LSP
//! projection layer converts those to UTF-16 ranges through the document's
//! [`LineIndex`](crate::text::LineIndex).
//!
//! # Module scope
//!
//! Every query takes the referencing document's [`ResourceVisibility`], built
//! from the current module, its declared HSP/HAR/ohpm dependencies and
//! `AppScope` in the one merge order
//! ([`ResourceVisibility`](crate::resources::ResourceVisibility)); shadowing
//! follows that priority and nothing else. A `visibility` scoped to `None` is
//! the no-module-context case and sees `AppScope` only, so a query never leaks
//! a module the reference does not actually reach.
//!
//! # Completeness is observable end to end
//!
//! A merged answer is only as strong as the inputs behind it: an incomplete
//! index, a missing dependency, a dependency cycle and an exhausted budget all
//! keep [`ResourceVisibility::is_complete`] false, and every query says so in
//! its own channel — `is_incomplete`/`degraded` on completion and hover, and a
//! **suppressed** `resource-missing` on diagnostics, because "not found" over a
//! set that may be short is never a definite error.
//!
//! # Budgets are observable
//!
//! A budget hit or an incomplete answer is never silent: [`RCompletionOutcome`]
//! carries `is_incomplete` and the reasons in `degraded`, and
//! [`r_hover`]'s truncation appears in its `degraded` too. Diagnostics are
//! capped at [`ResourceLimits::max_diagnostics`], and truncation there follows
//! from the caller having chosen a budget.

use crate::config_lang::{ConfigDiagnostic, DiagnosticSeverity};
use crate::text::{TextPosition, TextRange, path_to_uri};

use super::ets::{DecodedLiteral, RCall, ResourceRefParse, decode_literal};
use super::index::{
    CompletionSuppression, ResourceCompletionRequest, ResourceIndex, ScopeCoverage,
};
use super::model::{
    RCompletionItem, RCompletionOutcome, RDefinitionOutcome, RDefinitionTarget, RHoverOutcome,
    ResourceDecl, ResourceKind, ResourceLimits,
};
use super::sys_raw::{self, SysResourceKind};
use super::visibility::{ResourceVisibility, VisibilityCompleteness};

/// Whether `offset` sits inside `range` (both ends are caret positions).
fn contains(range: TextRange, offset: TextPosition) -> bool {
    range.start() <= offset && offset <= range.end()
}

/// The innermost call whose range contains `offset`.
///
/// `in_argument` narrows the test to the reference literal; otherwise any part
/// of the call (including `$r` itself) counts, which is what a Cmd-click on the
/// callee wants.
pub(crate) fn call_covering(
    calls: &[RCall],
    offset: TextPosition,
    in_argument: bool,
) -> Option<&RCall> {
    calls
        .iter()
        .filter(|call| {
            let range = if in_argument {
                call.argument_range
            } else {
                call.call_range
            };
            contains(range, offset)
        })
        .min_by_key(|call| call.call_range.len())
}

/// Segment-aware completion inside a `$r` literal.
///
/// The replacement range covers only the segment being typed: completing
/// `$r('app.string.ap')` replaces `ap`, never `app.string.`. The inserted text
/// is escaped for the literal's quote.
///
/// A caret at a segment boundary inside a quote-terminated literal that still
/// has a later segment (`$r('app.|string.key')`) points into an existing path,
/// not at the edge where typing continues. Completion returns empty there so
/// the later spelling is not replaced by a different namespace, kind or key.
///
/// `visibility` decides the candidate set: only names a visible scope declares
/// are offered, and an incomplete merged answer marks the list incomplete
/// rather than presenting a short set as the whole truth.
///
/// Every call is also accounted on the index's completion account: the
/// request count, the scope coverage of the query's own scope, the pre-filter
/// candidate count, the declarations the visibility scope gate withheld, the
/// offered item count, the bytes of names the filter examined and the gate that
/// suppressed the request, if any. `enumerated`/`offered` are descriptive; the
/// independent gate evidence is `hidden` (taken inside
/// [`ResourceVisibility::names_of`]'s scope gate) and `suppressed` (taken where
/// each early return refuses the request). Recording is measurement only; no
/// answer reads a counter.
pub fn r_completion(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
    limits: &ResourceLimits,
) -> RCompletionOutcome {
    let (outcome, accounting) = r_completion_accounted(visibility, calls, offset, limits);
    visibility
        .index()
        .completion_metrics()
        .record(ResourceCompletionRequest {
            coverage: accounting.coverage,
            enumerated: accounting.enumerated,
            hidden: accounting.hidden,
            offered: outcome.items.len(),
            examined_bytes: accounting.examined_bytes,
            suppressed: accounting.suppressed,
        });
    outcome
}

/// One request's own accounting, before it is folded into the index account.
///
/// `coverage` is `Some` only when the request asked the app table for scoped
/// names (`app.<kind>.<prefix>`); namespace/kind levels read a static list and
/// a `sys.*` name level reads the SDK table, so neither claims app coverage.
#[derive(Default)]
struct RCompletionAccounting {
    coverage: Option<ScopeCoverage>,
    enumerated: usize,
    hidden: usize,
    examined_bytes: usize,
    suppressed: CompletionSuppression,
}

/// [`r_completion`] with its own accounting returned beside the answer.
fn r_completion_accounted(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
    limits: &ResourceLimits,
) -> (RCompletionOutcome, RCompletionAccounting) {
    let Some(call) = call_covering(calls, offset, true) else {
        return (
            RCompletionOutcome::empty(offset),
            RCompletionAccounting {
                suppressed: CompletionSuppression::NoCall,
                ..RCompletionAccounting::default()
            },
        );
    };
    if call.shadowed {
        return (
            RCompletionOutcome::empty(offset),
            RCompletionAccounting {
                suppressed: CompletionSuppression::Shadowed,
                ..RCompletionAccounting::default()
            },
        );
    }
    if matches!(
        call.parsed,
        ResourceRefParse::Rawfile(_) | ResourceRefParse::Dynamic
    ) {
        return (
            RCompletionOutcome::empty(offset),
            RCompletionAccounting {
                suppressed: CompletionSuppression::NonResource,
                ..RCompletionAccounting::default()
            },
        );
    }
    let decoded = decode_literal(&call.raw);
    let base = call.argument_range.start();
    let caret = offset.clamp(call.argument_range.start(), call.argument_range.end());
    let decoded_caret = source_to_decoded(&decoded, base, caret);
    let before = &decoded.value[..decoded_caret];
    let dots = before.matches('.').count();
    let current = before.rsplit('.').next().unwrap_or("");
    let has_later_segment = decoded.value[decoded_caret..]
        .chars()
        .any(|character| character != '.');
    if call.literal_is_closed() && current.is_empty() && has_later_segment {
        let (is_incomplete, degraded) = completion_completeness(visibility, before);
        return (
            RCompletionOutcome {
                items: Vec::new(),
                replace: TextRange::empty(offset),
                is_incomplete,
                degraded,
            },
            RCompletionAccounting {
                suppressed: CompletionSuppression::ClosedLiteral,
                ..RCompletionAccounting::default()
            },
        );
    }
    let segment_start = before.rfind('.').map_or(0, |position| position + 1);
    let segment_end = decoded.value[decoded_caret..]
        .find('.')
        .map_or(decoded.value.len(), |position| decoded_caret + position);

    let mut items: Vec<RCompletionItem> = Vec::new();
    let mut accounting = RCompletionAccounting::default();
    match dots {
        0 => {
            accounting.enumerated = 2;
            accounting.examined_bytes = "app".len() + "sys".len();
            if "app".starts_with(current) {
                items.push(RCompletionItem {
                    label: "app".to_string(),
                    kind: None,
                    detail: Some("resource namespace".to_string()),
                    insert_text: "app".to_string(),
                });
            }
            if "sys".starts_with(current) {
                items.push(RCompletionItem {
                    label: "sys".to_string(),
                    kind: None,
                    detail: Some("system resource namespace".to_string()),
                    insert_text: "sys".to_string(),
                });
            }
        }
        1 if before.starts_with("app.") => {
            accounting.enumerated = ResourceKind::ALL.len();
            accounting.examined_bytes =
                ResourceKind::ALL.iter().map(|kind| kind.name().len()).sum();
            for kind in ResourceKind::ALL {
                if kind.name().starts_with(current) {
                    items.push(RCompletionItem {
                        label: kind.name().to_string(),
                        kind: Some(*kind),
                        detail: Some("resource kind".to_string()),
                        insert_text: kind.name().to_string(),
                    });
                }
            }
        }
        1 if before.starts_with("sys.") => {
            accounting.enumerated = SysResourceKind::ALL.len();
            accounting.examined_bytes = SysResourceKind::ALL
                .iter()
                .map(|kind| kind.name().len())
                .sum();
            for kind in SysResourceKind::ALL {
                if kind.name().starts_with(current) {
                    items.push(RCompletionItem {
                        label: kind.name().to_string(),
                        kind: None,
                        detail: Some("system resource kind".to_string()),
                        insert_text: kind.name().to_string(),
                    });
                }
            }
        }
        2 if before.starts_with("app.") => {
            if let Some(kind) = before
                .split('.')
                .nth(1)
                .and_then(ResourceKind::from_element_key)
            {
                accounting.coverage = Some(visibility.scope_coverage());
                let (names, hidden) = visibility.names_of_accounted(kind);
                accounting.enumerated = names.len();
                accounting.hidden = hidden;
                accounting.examined_bytes = names.iter().map(|(name, _)| name.len()).sum();
                for (name, count) in names {
                    if !name.starts_with(current) {
                        continue;
                    }
                    items.push(RCompletionItem {
                        label: name.clone(),
                        kind: Some(kind),
                        detail: Some(format!(
                            "{count} declaration{}",
                            if count == 1 { "" } else { "s" }
                        )),
                        insert_text: escape_segment(&name, call.quote),
                    });
                }
            } else {
                accounting.suppressed = CompletionSuppression::UnsupportedContext;
            }
        }
        2 if before.starts_with("sys.") => {
            if let Some(kind) = before.split('.').nth(1).and_then(SysResourceKind::from_key) {
                let names = visibility.index().sys().names_of(kind);
                accounting.enumerated = names.len();
                accounting.examined_bytes = names.iter().map(|(name, _)| name.len()).sum();
                items.extend(sys_raw::sys_name_candidates(
                    visibility.index(),
                    kind,
                    current,
                    call.quote,
                ));
            } else {
                accounting.suppressed = CompletionSuppression::UnsupportedContext;
            }
        }
        _ => {
            accounting.suppressed = CompletionSuppression::UnsupportedContext;
        }
    }

    let Some(replace) = decoded
        .source_span(segment_start..segment_end)
        .map(|span| shift(base, span))
    else {
        accounting.suppressed = CompletionSuppression::Unmapped;
        return (
            RCompletionOutcome {
                items: Vec::new(),
                replace: TextRange::empty(offset),
                is_incomplete: true,
                degraded: vec!["cannot map the typed segment back to source".to_string()],
            },
            accounting,
        );
    };

    let (mut is_incomplete, mut degraded) = completion_completeness(visibility, before);
    if items.len() > limits.max_completions {
        items.truncate(limits.max_completions);
        is_incomplete = true;
        degraded.push(format!(
            "stopped at the {} completion budget",
            limits.max_completions
        ));
    }
    (
        RCompletionOutcome {
            items,
            replace,
            is_incomplete,
            degraded,
        },
        accounting,
    )
}

/// Completion completeness for the app and system resource surfaces.
fn completion_completeness(
    visibility: &ResourceVisibility<'_>,
    before: &str,
) -> (bool, Vec<String>) {
    let mut degraded = completeness_degraded(visibility.completeness());
    let mut is_incomplete = !visibility.is_complete();
    if before.starts_with("sys.") {
        // A sys-name answer is bounded by the system surface, not the app
        // visibility: an unpublished or truncated table makes the candidate
        // list short, and the list says so.
        let completeness = visibility.index().sys().completeness();
        if !completeness.is_complete() {
            is_incomplete = true;
            degraded.push(format!("system-resource surface: {}", completeness.token()));
            for reason in completeness.reasons().iter().take(8) {
                degraded.push(reason.clone());
            }
            if completeness.reasons().len() > 8 {
                degraded.push("…".to_string());
            }
        }
    }
    (is_incomplete, degraded)
}

/// Every declaration the reference at `offset` resolves to, `base` first, in
/// the merge order.
///
/// `visibility` decides which scopes' declarations are returned: the current
/// module, its declared dependencies and `AppScope`, nearest first — so a
/// shadowed same-name declaration never wins over the nearer scope's, and a
/// module the reference does not reach never leaks in.
pub fn r_definition(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
) -> Option<RDefinitionOutcome> {
    let call = call_covering(calls, offset, false)?;
    let id = call.id()?;
    let variants = visibility.variants(id);
    if variants.is_empty() {
        return None;
    }
    Some(RDefinitionOutcome {
        targets: variants
            .into_iter()
            .map(|declaration| RDefinitionTarget {
                file: declaration.file.clone(),
                range: declaration.name_range,
                id: declaration.id.clone(),
                variant: declaration.variant.clone(),
                module: declaration.module().map(str::to_string),
            })
            .collect(),
    })
}

/// A bounded hover for the reference at `offset`.
///
/// The frozen signature carries no limits, so the hover renders under
/// [`ResourceLimits::default`]'s `max_hover_bytes`; a truncation is reported in
/// `degraded`. `visibility` scopes the declarations the same way
/// [`r_definition`]'s does.
///
/// A media identity appends one preview per visible declaration after that
/// metadata. Its `data:` payload is bounded separately by
/// [`preview::MAX_PREVIEW_BYTES`](super::preview::MAX_PREVIEW_BYTES): the loader
/// read those bytes once at load time and this query only reads the frozen
/// index, so `max_hover_bytes` truncates the metadata summary and never cuts
/// an image payload in half.
///
/// # Why this bound stays
///
/// The display-truncation cleanup removed the budgets that cut a **parsed
/// document** at a fixed prefix (the SDK JSDoc block, a configuration hover
/// body, a callable's overload list). This one is a different class of answer:
/// the rendered text is the index's own metadata summary for one identity
/// (`kind`, value kind, base value, declaring file, the variant list), and the
/// variant list is aggregated across every file the index scanned — bounded by
/// [`ResourceLimits::max_files`]/[`max_declarations`], not by one declaration
/// document — while the `base value` string is bounded by
/// [`ResourceLimits::max_string_bytes`]. The bound therefore caps an
/// index-sized aggregate rather than re-cutting a document the reader already
/// parsed in full, and it never masks itself: the cut appends the visible `…`
/// marker to the markdown and records `hover truncated to N bytes` in
/// `degraded`. Removing it would let one pathological index produce an
/// unbounded hover message; keeping it costs a reader nothing at any realistic
/// index size.
pub fn r_hover(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
) -> Option<RHoverOutcome> {
    let call = call_covering(calls, offset, false)?;
    let id = call.id()?;
    let variants = visibility.variants(id);
    if variants.is_empty() {
        return None;
    }
    let max = ResourceLimits::default().max_hover_bytes;
    let (markdown, truncated) = render_hover(visibility.index(), id, &variants, max);
    let mut degraded = completeness_degraded(visibility.completeness());
    if truncated {
        degraded.push(format!("hover truncated to {max} bytes"));
    }
    Some(RHoverOutcome {
        markdown,
        range: call.argument_range,
        degraded,
    })
}

/// Missing-reference and duplicate-declaration diagnostics.
///
/// `resource-missing` is only claimed over a **complete** merged answer: an
/// incomplete index, an unobserved dependency, a dependency cycle or an
/// exhausted dependency budget can all hide a present resource, and the plan
/// forbids turning "not found" into a definite error over a set that may be
/// short. Duplicates are reported whenever two declarations were actually seen,
/// because a truncation can drop a duplicate but can never invent one.
///
/// `visibility` decides what the referencing document can see: a name that only
/// an unreachable module declares is missing here, because a query never
/// resolves into a scope the declared graph does not reach. The duplicate half
/// follows the same rule: only the duplicates of the scopes
/// [`ResourceVisibility::duplicate_declarations`] merges are a fact about this
/// document — one file's resource half never publishes another module's
/// duplicate, so an unrelated module's duplicate cannot move this file's
/// resource report or its `document_id`.
pub fn r_diagnostics(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    limits: &ResourceLimits,
) -> Vec<ConfigDiagnostic> {
    let mut diagnostics = Vec::new();
    if visibility.is_complete() {
        for call in calls {
            if call.shadowed {
                continue;
            }
            let ResourceRefParse::Static(id) = &call.parsed else {
                continue;
            };
            // `$r('app.string.')` is the mid-typing state; it is not a missing
            // resource.
            if id.name.is_empty() || !visibility.variants(id).is_empty() {
                continue;
            }
            diagnostics.push(ConfigDiagnostic::new(
                call.argument_range,
                DiagnosticSeverity::Error,
                "resource-missing",
                format!("resource {} is not declared", id.display()),
                "resource",
            ));
        }
    }
    for duplicate in visibility.duplicate_declarations() {
        diagnostics.push(ConfigDiagnostic::new(
            duplicate.name_range,
            DiagnosticSeverity::Error,
            "resource-duplicate",
            format!(
                "resource {} is declared more than once in the same scope and variant",
                duplicate.id.display()
            ),
            "resource",
        ));
    }
    diagnostics.sort_by(|left, right| {
        (left.range.start(), left.code).cmp(&(right.range.start(), right.code))
    });
    diagnostics.dedup_by(|left, right| left.range == right.range && left.code == right.code);
    diagnostics.truncate(limits.max_diagnostics);
    diagnostics
}

/// The decoded value's offset the source `caret` maps to.
pub(crate) fn source_to_decoded(
    decoded: &DecodedLiteral,
    base: TextPosition,
    caret: TextPosition,
) -> usize {
    let relative = usize::from(caret - base);
    if relative <= decoded.content.start {
        return 0;
    }
    if relative >= decoded.content.end {
        return decoded.value.len();
    }
    for segment in &decoded.segments {
        if segment.source.contains(&relative) {
            return if segment.literal {
                segment.decoded.start + (relative - segment.source.start)
            } else {
                segment.decoded.start
            };
        }
    }
    decoded.value.len()
}

/// Translate a decoded→source span (relative to the literal) into an absolute
/// range.
pub(crate) fn shift(base: TextPosition, span: std::ops::Range<usize>) -> TextRange {
    let start = u32::try_from(span.start).unwrap_or(u32::MAX);
    let end = u32::try_from(span.end).unwrap_or(u32::MAX);
    TextRange::new(
        base + TextPosition::new(start),
        base + TextPosition::new(end),
    )
}

/// Escape `text` so it can be inserted into a literal quoted with `quote`.
///
/// Shared with the configuration `$type:name` completion
/// ([`super::config_refs::config_reference_completion`]): both spellings insert into a
/// quoted literal, so both escape the same way.
pub(crate) fn escape_segment(text: &str, quote: char) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other if other == quote => {
                escaped.push('\\');
                escaped.push(other);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// The declared value's text, quoted from the index's published file text.
fn declared_value(index: &ResourceIndex, declaration: &ResourceDecl) -> Option<String> {
    let range = declaration.value_range?;
    let text = index.text_of(&declaration.file)?;
    let slice = text.get(usize::from(range.start())..usize::from(range.end()))?;
    let mut summary: String = slice
        .chars()
        .take(160)
        .map(|character| match character {
            '\n' | '\r' | '\t' => ' ',
            '`' => '\'',
            other => other,
        })
        .collect();
    if slice.chars().count() > 160 {
        summary.push('…');
    }
    Some(summary)
}

/// The hover markdown and whether it was cut to `max` bytes.
fn render_hover(
    index: &ResourceIndex,
    id: &super::model::ResourceId,
    variants: &[&ResourceDecl],
    max: usize,
) -> (String, bool) {
    let base = variants
        .iter()
        .find(|declaration| declaration.is_base())
        .copied()
        .unwrap_or(variants[0]);
    let mut markdown = String::new();
    markdown.push_str(&format!(
        "### {}\n\n",
        super::preview::escape_heading_text(&id.display())
    ));
    markdown.push_str(&format!("- kind: `{}`\n", id.kind.name()));
    markdown.push_str(&format!("- value kind: `{}`\n", base.value_kind.name()));
    if let Some(value) = declared_value(index, base) {
        markdown.push_str(&format!("- base value: `{value}`\n"));
    }
    markdown.push_str(&format!(
        "- declared in: `{}`\n",
        super::preview::escape_code_span_text(&base.file.display().to_string())
    ));
    markdown.push_str(&format!(
        "- variant: {}\n",
        super::preview::escape_markdown_text(base.variant.as_deref().unwrap_or("base"))
    ));
    if variants.len() > 1 {
        let mut names: Vec<&str> = variants
            .iter()
            .map(|declaration| declaration.variant.as_deref().unwrap_or("base"))
            .collect();
        names.dedup();
        markdown.push_str(&format!(
            "- variants: {} ({})\n",
            variants.len(),
            names
                .iter()
                .map(|name| super::preview::escape_markdown_text(name))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if markdown.len() > max {
        let mut end = max;
        while end > 0 && !markdown.is_char_boundary(end) {
            end -= 1;
        }
        markdown.truncate(end);
        markdown.push_str("\n\n…");
        return (markdown, true);
    }
    // The preview section is appended after the metadata it must preserve. It
    // is not part of the `max` byte budget: an image payload is bounded by the
    // loader's preview bound, not by the size of a textual summary. A metadata
    // block that itself spent the budget gets no preview (the truncation above
    // already reported it).
    if id.kind == ResourceKind::Media {
        append_media_previews(index, variants, &mut markdown);
    }
    (markdown, false)
}

/// Append one preview per visible media declaration, in the merge order the
/// metadata above used.
///
/// The link destination is the one URI encoder
/// ([`path_to_uri`](crate::text::path_to_uri)) produces, angle-bracketed so a
/// path component that is a legal URI byte but ends a Markdown destination
/// (`(` / `)`) cannot break the link. The image is a `data:` URL because that
/// is the only image source the hover client's Markdown renders without a file
/// resolver: a `file:` image destination is silently dropped there. A media
/// file with no loaded preview bytes — a non-image resource, an image over the
/// loader's bound, or a provider that could not read it — keeps the textual
/// resource metadata and names the unavailable preview instead of emitting a
/// broken image.
fn append_media_previews(index: &ResourceIndex, variants: &[&ResourceDecl], markdown: &mut String) {
    use super::preview::{
        MAX_PREVIEW_HOVER_MARKDOWN_BYTES, bracketed_destination, data_uri, escape_alt_text,
        image_mime,
    };

    markdown.push_str("\n#### Preview\n");
    for declaration in variants {
        let qualifier = declaration.variant.as_deref().unwrap_or("base");
        let file_name = declaration
            .file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("media");
        let uri = path_to_uri(&declaration.file);
        let destination = bracketed_destination(&uri);
        let anchor = escape_alt_text(file_name);
        let alt = escape_alt_text(&format!("{} ({qualifier})", declaration.id.name));
        let header = format!(
            "\n**{}** · [{anchor}]({destination})\n",
            super::preview::escape_markdown_text(qualifier)
        );
        let data = data_uri(
            &declaration.file,
            index
                .preview_bytes(&declaration.file)
                .map_or(&[][..], |bytes| bytes.as_ref()),
        );
        let image_line = data
            .as_ref()
            .map(|preview| format!("\n![{alt}]({preview})\n"));
        if let Some(line) = image_line.filter(|line| {
            markdown.len() + header.len() + line.len() <= MAX_PREVIEW_HOVER_MARKDOWN_BYTES
        }) {
            markdown.push_str(&header);
            markdown.push_str(&line);
            continue;
        }
        markdown.push_str(&header);
        if data.is_some() {
            // The bytes are a legitimate preview but the hover has no room
            // left for them. Say so; never emit a payload the hover client would truncate.
            markdown.push_str("\nPreview omitted: the hover preview size budget is exhausted.\n");
        } else {
            let reason = if image_mime(&declaration.file).is_none() {
                "not a previewable image format"
            } else {
                "image bytes are unavailable in this snapshot \
                 (over the preview read bound or unreadable)"
            };
            markdown.push_str(&format!("\nPreview unavailable: {reason}.\n"));
        }
    }
}

/// The merged answer's incompleteness as observable strings; empty when
/// complete.
///
/// This is the one channel by which a missing dependency, a cycle, an
/// exhausted dependency budget and an incomplete index reach the protocol: the
/// list is marked incomplete and these reasons accompany it. Shared with the
/// configuration `$type:name` completion so both channels report the same
/// reasons for the same state.
pub(crate) fn completeness_degraded(completeness: &VisibilityCompleteness) -> Vec<String> {
    if completeness.is_complete() {
        return Vec::new();
    }
    let mut degraded = vec![format!("resource visibility: {}", completeness.token())];
    for reason in completeness.reasons().iter().take(8) {
        degraded.push(reason.clone());
    }
    if completeness.reasons().len() > 8 {
        degraded.push("…".to_string());
    }
    degraded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::ResourceInputs;
    use crate::resources::ets::r_calls_in;
    use crate::resources::index::build_index;
    use crate::resources::model::{
        ResourceDependencyKind, ResourceLimits, ResourceRoot, ResourceScope,
    };
    use crate::resources::visibility::{ResourceDependencies, ResourceDependency};
    use crate::syntax::parse;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn index(files: &[(&str, &str)]) -> ResourceIndex {
        let inputs = ResourceInputs {
            roots: vec![ResourceRoot {
                dir: PathBuf::from("r"),
                scope: ResourceScope::Module("entry".to_string()),
            }],
            files: files
                .iter()
                .map(|(path, text)| (PathBuf::from(path), Arc::from(*text)))
                .collect::<BTreeMap<_, _>>(),
            directories: BTreeSet::from([PathBuf::from("r/base/element")]),
            degraded: Vec::new(),
            sys: None,
        };
        build_index(&inputs, &ResourceLimits::default())
    }

    /// The merged answer for `module` over an index with **no** declared
    /// dependencies: the current module plus `AppScope`, exactly the
    /// pre-dependency set, because an empty graph merges nothing.
    fn visibility<'a>(index: &'a ResourceIndex, module: Option<&str>) -> ResourceVisibility<'a> {
        ResourceVisibility::new(
            index,
            &ResourceDependencies::default(),
            module,
            &ResourceLimits::default(),
        )
    }

    /// An index whose roots carry the given scopes, for tests that ask the
    /// merged set directly.
    fn scoped_index(files: &[(&str, &str, ResourceScope)]) -> (ResourceIndex, BTreeSet<PathBuf>) {
        let mut inputs = ResourceInputs::default();
        let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
        for (path, text, scope) in files {
            let root_dir = PathBuf::from(path)
                .components()
                .take(1)
                .collect::<PathBuf>();
            let root = ResourceRoot {
                dir: root_dir.clone(),
                scope: scope.clone(),
            };
            if !inputs.roots.contains(&root) {
                inputs.roots.push(root);
            }
            inputs.files.insert(PathBuf::from(path), Arc::from(*text));
            let leaf = PathBuf::from(path)
                .parent()
                .map(|parent| parent.to_path_buf())
                .unwrap_or_default();
            directories.insert(leaf);
        }
        inputs.directories = directories.clone();
        let built = build_index(&inputs, &ResourceLimits::default());
        (built, directories)
    }

    fn calls(source: &str) -> Vec<RCall> {
        r_calls_in(&parse(source).green, TextPosition::new(0))
    }

    #[test]
    fn completion_replaces_only_the_typed_segment() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"apple\", \"value\": \"v\" } ] }",
        )]);
        let source = "const x = $r('app.string.ap');";
        let calls = calls(source);
        let outcome = r_completion(
            &visibility(&index, Some("entry")),
            &calls,
            TextPosition::new(source.find("ap')").expect("caret") as u32 + 2),
            &ResourceLimits::default(),
        );
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].label, "apple");
        assert_eq!(&source[outcome.replace], "ap");
    }

    /// Completion inside a closed literal replaces the **whole segment around
    /// the caret**, not only the typed prefix, so an existing suffix can never
    /// be left behind. The candidate list is still filtered by the prefix.
    #[test]
    fn a_closed_literal_completes_the_whole_segment_around_the_caret() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"present\", \"value\": \"v\" } ] }",
        )]);
        let source = "const a = $r('app.string.present');";
        let source_calls = calls(source);
        let caret = TextPosition::new(
            source.find("app.string.present").expect("argument") as u32
                + "app.string.pre".len() as u32,
        );
        let outcome = r_completion(
            &visibility(&index, Some("entry")),
            &source_calls,
            caret,
            &ResourceLimits::default(),
        );
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].label, "present");
        assert_eq!(
            &source[outcome.replace], "present",
            "the replacement covers the whole segment, not just the typed prefix"
        );
    }

    /// A caret at an internal segment boundary of a closed literal points into
    /// an existing path: the later segment is not the edge where typing
    /// continues, so no namespace, kind or key is offered there.
    #[test]
    fn a_closed_literal_does_not_complete_at_an_internal_segment_boundary() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"present\", \"value\": \"v\" } ] }",
        )]);
        let source = "const a = $r('app.string.present');";
        let source_calls = calls(source);
        let caret = TextPosition::new(
            source.find("app.string.present").expect("argument") as u32 + "app.".len() as u32,
        );
        let outcome = r_completion(
            &visibility(&index, Some("entry")),
            &source_calls,
            caret,
            &ResourceLimits::default(),
        );
        assert!(outcome.items.is_empty(), "{:?}", outcome.items);
        assert_eq!(
            index.completion_metrics().reading().last.suppressed,
            CompletionSuppression::ClosedLiteral,
            "the closed-literal gate, not an empty namespace list, refused this caret"
        );
    }

    /// Every request records one request, one pre-filter candidate per name the
    /// answering level enumerated, and one offered item per surviving name.
    /// `covered` is the frozen table's scope coverage, not a cache hit.
    #[test]
    fn completion_records_enumerated_offered_and_scope_coverage() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"apple\", \"value\": \"v\" }, \
             { \"name\": \"apricot\", \"value\": \"v\" }, \
             { \"name\": \"banana\", \"value\": \"v\" } ] }",
        )]);
        let visibility = visibility(&index, Some("entry"));
        let source = "const x = $r('app.string.ap');";
        let outcome = r_completion(
            &visibility,
            &calls(source),
            TextPosition::new(
                source.find("app.string.ap").expect("argument") as u32
                    + "app.string.ap".len() as u32,
            ),
            &ResourceLimits::default(),
        );
        assert_eq!(outcome.items.len(), 2);
        let reading = index.completion_metrics().reading();
        assert_eq!(reading.requests, 1);
        assert_eq!(reading.scopes_covered, 1);
        assert_eq!(reading.scopes_unobserved, 0);
        assert_eq!(reading.last.coverage, Some(ScopeCoverage::Covered));
        assert_eq!(
            reading.last.enumerated, 3,
            "every name of the kind is enumerated"
        );
        assert_eq!(reading.last.hidden, 0);
        assert_eq!(
            reading.last.offered, 2,
            "only the prefix matches are offered"
        );
        assert_eq!(
            reading.last.examined_bytes,
            "apple".len() + "apricot".len() + "banana".len()
        );
    }

    /// A module the load never observed is `unobserved` coverage: the answer is
    /// still empty, and the account says which scope the table did not cover.
    #[test]
    fn completion_records_unobserved_scope_coverage() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"apple\", \"value\": \"v\" } ] }",
        )]);
        let visibility = visibility(&index, Some("ghost"));
        let source = "const x = $r('app.string.ap');";
        let outcome = r_completion(
            &visibility,
            &calls(source),
            TextPosition::new(
                source.find("app.string.ap").expect("argument") as u32
                    + "app.string.ap".len() as u32,
            ),
            &ResourceLimits::default(),
        );
        assert!(outcome.items.is_empty());
        let reading = index.completion_metrics().reading();
        assert_eq!(reading.requests, 1);
        assert_eq!(reading.scopes_covered, 0);
        assert_eq!(reading.scopes_unobserved, 1);
        assert_eq!(reading.last.coverage, Some(ScopeCoverage::Unobserved));
        assert_eq!(reading.last.enumerated, 0);
        assert_eq!(reading.last.offered, 0);
    }

    /// A sibling module's declarations are the visibility gate's rejects: the
    /// count is taken where `names_of` drops the invisible scope, so it can
    /// show a candidate was blocked rather than merely not enumerated.
    #[test]
    fn completion_counts_the_declarations_the_visibility_gate_hides() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"apple\", \"value\": \"v\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "sibling/base/element/string.json",
                "{ \"string\": [ { \"name\": \"apricot\", \"value\": \"v\" } ] }",
                ResourceScope::Module("sibling".to_string()),
            ),
        ]);
        let visibility = visibility(&index, Some("entry"));
        let source = "const x = $r('app.string.ap');";
        let outcome = r_completion(
            &visibility,
            &calls(source),
            TextPosition::new(
                source.find("app.string.ap").expect("argument") as u32
                    + "app.string.ap".len() as u32,
            ),
            &ResourceLimits::default(),
        );
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].label, "apple");
        let reading = index.completion_metrics().reading();
        assert_eq!(reading.last.enumerated, 1);
        assert_eq!(
            reading.last.hidden, 1,
            "the sibling's apricot was rejected by the scope gate"
        );
        assert_eq!(reading.last.offered, 1);
    }

    /// A request that returns empty outside the resource grammar records the
    /// gate that refused it, so `0/0/None` is not mistaken for an empty table.
    #[test]
    fn completion_records_the_gate_that_suppressed_the_answer() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"apple\", \"value\": \"v\" } ] }",
        )]);
        let visibility = visibility(&index, Some("entry"));

        r_completion(
            &visibility,
            &calls("const x = 1;"),
            TextPosition::new(11),
            &ResourceLimits::default(),
        );
        assert_eq!(
            index.completion_metrics().reading().last.suppressed,
            CompletionSuppression::NoCall
        );

        let shadowed = "function f($r: string) { return $r('app.string.ap'); }";
        r_completion(
            &visibility,
            &calls(shadowed),
            TextPosition::new(shadowed.find("ap')").expect("argument") as u32 + "ap".len() as u32),
            &ResourceLimits::default(),
        );
        assert_eq!(
            index.completion_metrics().reading().last.suppressed,
            CompletionSuppression::Shadowed
        );

        let unsupported = "const x = $r('app.nope.ap');";
        r_completion(
            &visibility,
            &calls(unsupported),
            TextPosition::new(
                unsupported.find("ap')").expect("argument") as u32 + "ap".len() as u32,
            ),
            &ResourceLimits::default(),
        );
        assert_eq!(
            index.completion_metrics().reading().last.suppressed,
            CompletionSuppression::UnsupportedContext
        );
        assert_eq!(index.completion_metrics().reading().suppressed, 3);
    }

    /// An empty answer outside a `$r` argument still counts as one request, but
    /// claims no scope coverage: the table was never asked. This test locks the
    /// pure query API; `features::resource_completion` returns before calling
    /// it when the caret cannot name a resource.
    #[test]
    fn completion_records_no_call_without_claiming_scope_coverage() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"apple\", \"value\": \"v\" } ] }",
        )]);
        let visibility = visibility(&index, Some("entry"));
        let outcome = r_completion(
            &visibility,
            &calls("const x = 1;"),
            TextPosition::new(11),
            &ResourceLimits::default(),
        );
        assert!(outcome.items.is_empty());
        let reading = index.completion_metrics().reading();
        assert_eq!(reading.requests, 1);
        assert_eq!(reading.last.coverage, None);
        assert_eq!(reading.scopes_covered + reading.scopes_unobserved, 0);
        assert_eq!(reading.last.enumerated, 0);
        assert_eq!(reading.last.hidden, 0);
        assert_eq!(reading.last.offered, 0);
        assert_eq!(reading.examined_bytes, 0);
    }

    /// Repeating one request adds exactly one request's worth to every total,
    /// and the index revision does not move: the table was reused, not rebuilt.
    #[test]
    fn repeated_identical_completions_accumulate_exactly_once_each() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"apple\", \"value\": \"v\" }, \
             { \"name\": \"apricot\", \"value\": \"v\" } ] }",
        )]);
        let revision = index.revision();
        let scanned = index.scanned_bytes();
        let files = index.files_examined();
        let visibility = visibility(&index, Some("entry"));
        let source = "const x = $r('app.string.ap');";
        let caret = TextPosition::new(
            source.find("app.string.ap").expect("argument") as u32 + "app.string.ap".len() as u32,
        );
        let first = r_completion(
            &visibility,
            &calls(source),
            caret,
            &ResourceLimits::default(),
        );
        let after_first = index.completion_metrics().reading();
        let second = r_completion(
            &visibility,
            &calls(source),
            caret,
            &ResourceLimits::default(),
        );
        let after_second = index.completion_metrics().reading();
        assert_eq!(first, second, "the answer is a pure function of the inputs");
        assert_eq!(after_second.requests, 2);
        assert_eq!(after_second.scopes_covered, 2);
        assert_eq!(after_second.enumerated, 2 * after_first.enumerated);
        assert_eq!(after_second.hidden, 2 * after_first.hidden);
        assert_eq!(after_second.offered, 2 * after_first.offered);
        assert_eq!(after_second.examined_bytes, 2 * after_first.examined_bytes);
        assert_eq!(
            index.revision(),
            revision,
            "a repeat must not rebuild the table"
        );
        assert_eq!(index.scanned_bytes(), scanned);
        assert_eq!(index.files_examined(), files);
    }

    /// The build's own work is recorded once: files examined and the bytes of
    /// their text, under the same per-root rule the scan uses.
    #[test]
    fn an_index_records_the_files_and_bytes_its_build_examined() {
        let first = "{ \"string\": [ { \"name\": \"a\", \"value\": \"v\" } ] }";
        let second = "{ \"string\": [ { \"name\": \"b\", \"value\": \"v\" } ] }";
        let index = index(&[
            ("r/base/element/string.json", first),
            ("r/base/element/plural.json", second),
        ]);
        assert_eq!(index.files_examined(), 2);
        assert_eq!(index.scanned_bytes(), first.len() + second.len());
        assert_eq!(index.text_bytes(), first.len() + second.len());
    }

    #[test]
    fn definition_returns_every_variant_base_first() {
        let index = index(&[
            (
                "r/en_US/element/string.json",
                "{ \"string\": [ { \"name\": \"a\", \"value\": \"q\" } ] }",
            ),
            (
                "r/base/element/string.json",
                "{ \"string\": [ { \"name\": \"a\", \"value\": \"b\" } ] }",
            ),
        ]);
        let source = "const x = $r('app.string.a');";
        let calls = calls(source);
        let outcome = r_definition(
            &visibility(&index, Some("entry")),
            &calls,
            TextPosition::new(12),
        )
        .expect("definition");
        assert_eq!(outcome.targets.len(), 2);
        assert!(outcome.targets[0].variant.is_none());
        assert_eq!(outcome.targets[1].variant.as_deref(), Some("en_US"));
        for target in &outcome.targets {
            // The `name` value `a` inside `"name": "a"` occupies bytes 25..26.
            assert_eq!(target.range, TextRange::new(25.into(), 26.into()));
        }
    }

    #[test]
    fn hover_names_the_declaration() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"a\", \"value\": \"Hello\" } ] }",
        )]);
        let source = "const x = $r('app.string.a');";
        let calls = calls(source);
        let outcome = r_hover(
            &visibility(&index, Some("entry")),
            &calls,
            TextPosition::new(12),
        )
        .expect("hover");
        assert!(outcome.markdown.contains("app.string.a"));
        assert!(outcome.markdown.contains("Hello"));
        assert!(outcome.markdown.contains("base value"));
    }

    #[test]
    fn a_missing_reference_is_diagnosed() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"b\", \"value\": \"v\" } ] }",
        )]);
        let source = "const x = $r('app.string.gone');";
        let calls = calls(source);
        let diagnostics = r_diagnostics(
            &visibility(&index, Some("entry")),
            &calls,
            &ResourceLimits::default(),
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "resource-missing");
        assert_eq!(&source[diagnostics[0].range], "'app.string.gone'");
    }

    #[test]
    fn a_duplicate_is_diagnosed_on_the_second_declaration() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"a\", \"value\": \"1\" }, { \"name\": \"a\", \"value\": \"2\" } ] }",
        )]);
        let diagnostics = r_diagnostics(
            &visibility(&index, Some("entry")),
            &[],
            &ResourceLimits::default(),
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "resource-duplicate");
    }

    /// The duplicate half is scoped to what the referencing document's module
    /// can see: a duplicate in a sibling module the declared graph
    /// never reaches is not a fact about this file.
    #[test]
    fn a_duplicate_in_a_module_the_document_cannot_see_is_not_reported() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"own\", \"value\": \"1\" }, { \"name\": \"own\", \"value\": \"2\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "other/base/element/string.json",
                "{ \"string\": [ { \"name\": \"foreign\", \"value\": \"1\" }, { \"name\": \"foreign\", \"value\": \"2\" } ] }",
                ResourceScope::Module("other".to_string()),
            ),
        ]);
        let diagnostics = r_diagnostics(
            &visibility(&index, Some("entry")),
            &[],
            &ResourceLimits::default(),
        );
        let names: Vec<String> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.clone())
            .collect();
        assert_eq!(
            diagnostics.len(),
            1,
            "only the visible module's duplicate is a fact about this file: {names:?}"
        );
        assert!(
            diagnostics[0].message.contains("app.string.own"),
            "and it is the document's own module's: {names:?}"
        );
        assert_eq!(diagnostics[0].code, "resource-duplicate");
    }

    /// The other direction of the same rule: a duplicate in a
    /// module the document *can* see — a declared, observed dependency — must
    /// still be reported. Narrowing the half must not lose it.
    #[test]
    fn a_duplicate_in_a_visible_dependency_is_still_reported() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"mine\", \"value\": \"m\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "dep/base/element/string.json",
                "{ \"string\": [ { \"name\": \"theirs\", \"value\": \"1\" }, { \"name\": \"theirs\", \"value\": \"2\" } ] }",
                ResourceScope::Module("dep".to_string()),
            ),
            (
                "other/base/element/string.json",
                "{ \"string\": [ { \"name\": \"unreached\", \"value\": \"1\" }, { \"name\": \"unreached\", \"value\": \"2\" } ] }",
                ResourceScope::Module("other".to_string()),
            ),
        ]);
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Module,
                name: "dep".to_string(),
                resource_root: Some(PathBuf::from("dep")),
            }],
        );
        let dependencies = ResourceDependencies::from_map(by_module);
        let visibility = ResourceVisibility::new(
            &index,
            &dependencies,
            Some("entry"),
            &ResourceLimits::default(),
        );
        assert!(visibility.is_complete(), "{:?}", visibility.completeness());
        let diagnostics = r_diagnostics(&visibility, &[], &ResourceLimits::default());
        assert_eq!(
            diagnostics.len(),
            1,
            "the visible dependency's duplicate is reported, the unreached \
             module's is not: {diagnostics:?}"
        );
        assert!(
            diagnostics[0].message.contains("app.string.theirs"),
            "{diagnostics:?}"
        );
    }

    /// `AppScope` is the last tier of every merged answer, so an application-wide
    /// duplicate stays visible from every module.
    #[test]
    fn an_app_scope_duplicate_stays_visible_from_every_module() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"mine\", \"value\": \"m\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "AppScope/base/element/string.json",
                "{ \"string\": [ { \"name\": \"shared\", \"value\": \"1\" }, { \"name\": \"shared\", \"value\": \"2\" } ] }",
                ResourceScope::AppScope,
            ),
        ]);
        let diagnostics = r_diagnostics(
            &visibility(&index, Some("entry")),
            &[],
            &ResourceLimits::default(),
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("app.string.shared"),
            "{diagnostics:?}"
        );
    }

    /// A document no module owns fails closed instead of falling back to the
    /// whole index: the pre-dependency rule answers `AppScope` only, so a module
    /// duplicate is not claimed for it.
    #[test]
    fn a_document_with_no_module_context_does_not_fall_back_to_the_whole_index() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"mine\", \"value\": \"1\" }, { \"name\": \"mine\", \"value\": \"2\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "AppScope/base/element/string.json",
                "{ \"string\": [ { \"name\": \"shared\", \"value\": \"1\" }, { \"name\": \"shared\", \"value\": \"2\" } ] }",
                ResourceScope::AppScope,
            ),
        ]);
        let visibility = visibility(&index, None);
        assert_eq!(visibility.scopes(), [ResourceScope::AppScope]);
        let diagnostics = r_diagnostics(&visibility, &[], &ResourceLimits::default());
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("app.string.shared"),
            "the module duplicate is not claimed without a module context: {diagnostics:?}"
        );
    }

    /// The same name declared once in two different modules is a shadow, not a
    /// duplicate: the scoped duplicate half must not turn a
    /// cross-module override into a `resource-duplicate`.
    #[test]
    fn the_same_name_in_two_modules_is_not_a_duplicate() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"title\", \"value\": \"e\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "dep/base/element/string.json",
                "{ \"string\": [ { \"name\": \"title\", \"value\": \"d\" } ] }",
                ResourceScope::Module("dep".to_string()),
            ),
        ]);
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Module,
                name: "dep".to_string(),
                resource_root: Some(PathBuf::from("dep")),
            }],
        );
        let visibility = ResourceVisibility::new(
            &index,
            &ResourceDependencies::from_map(by_module),
            Some("entry"),
            &ResourceLimits::default(),
        );
        let source = "const x = $r('app.string.title');";
        let diagnostics = r_diagnostics(&visibility, &calls(source), &ResourceLimits::default());
        assert!(
            diagnostics.is_empty(),
            "one declaration per scope is an override, not a duplicate: {diagnostics:?}"
        );
    }

    /// A duplicate that lives only in the module the document actually
    /// references must still be reported: narrowing the half to
    /// the visible scopes may not drop the referenced module's own fact.
    #[test]
    fn a_duplicate_in_the_referenced_module_is_reported_through_its_reference() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"mine\", \"value\": \"m\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "dep/base/element/string.json",
                "{ \"string\": [ { \"name\": \"shared\", \"value\": \"1\" }, { \"name\": \"shared\", \"value\": \"2\" } ] }",
                ResourceScope::Module("dep".to_string()),
            ),
        ]);
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Module,
                name: "dep".to_string(),
                resource_root: Some(PathBuf::from("dep")),
            }],
        );
        let visibility = ResourceVisibility::new(
            &index,
            &ResourceDependencies::from_map(by_module),
            Some("entry"),
            &ResourceLimits::default(),
        );
        let source = "const x = $r('app.string.shared');";
        let diagnostics = r_diagnostics(&visibility, &calls(source), &ResourceLimits::default());
        assert_eq!(
            diagnostics.len(),
            1,
            "the referenced dependency's duplicate is reported and the name resolves: {diagnostics:?}"
        );
        assert_eq!(diagnostics[0].code, "resource-duplicate");
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != "resource-missing"),
            "the referenced name resolved, so nothing is missing: {diagnostics:?}"
        );
    }

    #[test]
    fn a_shadowed_call_is_never_a_reference() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"a\", \"value\": \"v\" } ] }",
        )]);
        let source = "function f() { const $r = (s: string) => s; return $r('app.string.a'); }";
        let calls = calls(source);
        let definition = r_definition(
            &visibility(&index, Some("entry")),
            &calls,
            TextPosition::new(source.find("app").unwrap() as u32),
        );
        assert!(definition.is_none());
        assert_eq!(
            r_diagnostics(
                &visibility(&index, Some("entry")),
                &calls,
                &ResourceLimits::default()
            ),
            Vec::new()
        );
    }

    /// The dependency-merged set answers the queries: a declaration of a
    /// visible dependency resolves, and one of an unreachable module does not.
    #[test]
    fn a_visible_dependency_contributes_to_every_query() {
        let (index, _) = scoped_index(&[
            (
                "entry/base/element/string.json",
                "{ \"string\": [ { \"name\": \"mine\", \"value\": \"m\" } ] }",
                ResourceScope::Module("entry".to_string()),
            ),
            (
                "dep/base/element/string.json",
                "{ \"string\": [ { \"name\": \"theirs\", \"value\": \"t\" } ] }",
                // A *placed* HSP dependency is indexed under its module scope —
                // that is the scope `ResourceDependency::scope()` resolves to
                // when the root exists, and the only one the merge can match.
                ResourceScope::Module("dep".to_string()),
            ),
            (
                "other/base/element/string.json",
                "{ \"string\": [ { \"name\": \"unreached\", \"value\": \"u\" } ] }",
                ResourceScope::Module("other".to_string()),
            ),
        ]);
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Module,
                name: "dep".to_string(),
                resource_root: Some(PathBuf::from("dep")),
            }],
        );
        let dependencies = ResourceDependencies::from_map(by_module);
        let visibility = ResourceVisibility::new(
            &index,
            &dependencies,
            Some("entry"),
            &ResourceLimits::default(),
        );
        assert!(
            visibility.is_complete(),
            "every declared scope was indexed: {:?}",
            visibility.completeness()
        );
        let source = "const a = $r('app.string.');\nconst b = $r('app.string.theirs');\nconst c = $r('app.string.unreached');";
        let calls = calls(source);
        let completion = r_completion(
            &visibility,
            &calls,
            TextPosition::new(source.find("app.string.'").expect("caret") as u32 + 11),
            &ResourceLimits::default(),
        );
        let labels: Vec<&str> = completion
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect();
        assert!(labels.contains(&"mine"), "{labels:?}");
        assert!(labels.contains(&"theirs"), "{labels:?}");
        assert!(
            !labels.contains(&"unreached"),
            "an unreachable module never completes in: {labels:?}"
        );
        let theirs = calls
            .iter()
            .find(|call| call.raw.contains("theirs"))
            .expect("call");
        let definition = r_definition(&visibility, &calls, theirs.argument_range.start())
            .expect("the dependency's declaration resolves");
        assert_eq!(definition.targets.len(), 1);
        let unreached = calls
            .iter()
            .find(|call| call.raw.contains("unreached"))
            .expect("call");
        assert!(
            r_definition(&visibility, &calls, unreached.argument_range.start()).is_none(),
            "and a module the graph does not reach stays invisible"
        );
    }

    /// An incomplete merged answer is observable: completion says so, and
    /// diagnostics suppress `resource-missing` instead of claiming a definite
    /// absence over a set that may be short.
    #[test]
    fn an_incomplete_visibility_is_observable_not_a_false_missing() {
        let index = index(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"here\", \"value\": \"v\" } ] }",
        )]);
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Package,
                name: "gone".to_string(),
                resource_root: None,
            }],
        );
        let dependencies = ResourceDependencies::from_map(by_module);
        let visibility = ResourceVisibility::new(
            &index,
            &dependencies,
            Some("entry"),
            &ResourceLimits::default(),
        );
        assert!(!visibility.is_complete());
        let source = "const x = $r('app.string.gone');";
        let calls = calls(source);
        let caret = TextPosition::new(source.find("gone").expect("caret") as u32);
        let completion = r_completion(&visibility, &calls, caret, &ResourceLimits::default());
        assert!(completion.is_incomplete, "the gap is observable");
        assert!(
            completion
                .degraded
                .iter()
                .any(|reason| reason.contains("gone")),
            "{:?}",
            completion.degraded
        );
        let diagnostics = r_diagnostics(&visibility, &calls, &ResourceLimits::default());
        assert!(
            diagnostics.is_empty(),
            "an incomplete set never produces a definite missing: {diagnostics:?}"
        );
    }
}
