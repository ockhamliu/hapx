// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Raw and normalized answer comparison.
//!
//! Two questions are answered separately and recorded separately:
//!
//! * **raw equality** — the JSON values are identical, including array order;
//! * **normalized equality** — they are identical after the documented
//!   normalization of unordered collections ([`crate::answers`]).
//!
//! A difference that survives normalization is reported as a list of JSON
//! pointer differences. The list is bounded for readability; the verdict is
//! computed from the complete normalized values, never from the reported
//! prefix.

use serde::Serialize;
use serde_json::Value;

use crate::{answers, jsonl::Divergence};

/// How many differences one comparison reports.
pub const DIVERGENCE_LIMIT: usize = 32;

/// The outcome of comparing one hapx answer with the official answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Comparison {
    pub raw_equal: bool,
    pub normalized_equal: bool,
    /// `agree`, `normalized_agree` or `disagree`.
    pub verdict: String,
    pub divergences: Vec<Divergence>,
}

/// Compare the two answers for `method`.
pub fn compare(method: &str, hapx: &Value, official: &Value) -> Comparison {
    let raw_equal = hapx == official;
    let normalized_hapx = answers::normalize(method, hapx);
    let normalized_official = answers::normalize(method, official);
    let normalized_equal = normalized_hapx == normalized_official;
    let divergences = if normalized_equal {
        Vec::new()
    } else {
        let mut divergences = Vec::new();
        diff_values(&normalized_hapx, &normalized_official, "", &mut divergences);
        divergences.truncate(DIVERGENCE_LIMIT);
        divergences
    };
    let verdict = if raw_equal {
        "agree"
    } else if normalized_equal {
        "normalized_agree"
    } else {
        "disagree"
    };
    Comparison {
        raw_equal,
        normalized_equal,
        verdict: verdict.to_owned(),
        divergences,
    }
}

/// Collect structural differences between two JSON values.
pub fn diff_values(
    hapx: &Value,
    official: &Value,
    pointer: &str,
    divergences: &mut Vec<Divergence>,
) {
    if divergences.len() >= DIVERGENCE_LIMIT {
        return;
    }
    match (hapx, official) {
        (Value::Object(left), Value::Object(right)) => {
            for key in left.keys() {
                let path = format!("{pointer}/{}", escape(key));
                match right.get(key) {
                    Some(value) => diff_values(&left[key], value, &path, divergences),
                    None => push(divergences, &path, "extra", Some(left[key].clone()), None),
                }
            }
            for key in right.keys() {
                if !left.contains_key(key) {
                    push(
                        divergences,
                        &format!("{pointer}/{}", escape(key)),
                        "missing",
                        None,
                        Some(right[key].clone()),
                    );
                }
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            for index in 0..left.len().max(right.len()) {
                let path = format!("{pointer}/{index}");
                match (left.get(index), right.get(index)) {
                    (Some(left), Some(right)) => diff_values(left, right, &path, divergences),
                    (Some(left), None) => {
                        push(divergences, &path, "extra", Some(left.clone()), None)
                    }
                    (None, Some(right)) => {
                        push(divergences, &path, "missing", None, Some(right.clone()))
                    }
                    (None, None) => {}
                }
            }
        }
        (left, right) if left == right => {}
        (Value::Null, right) => push(
            divergences,
            pointer,
            "missing",
            Some(Value::Null),
            Some(right.clone()),
        ),
        (left, Value::Null) => push(
            divergences,
            pointer,
            "extra",
            Some(left.clone()),
            Some(Value::Null),
        ),
        (left, right) => {
            let kind = if variant_name(left) == variant_name(right) {
                "value"
            } else {
                "type"
            };
            push(
                divergences,
                pointer,
                kind,
                Some(left.clone()),
                Some(right.clone()),
            );
        }
    }
}

fn push(
    divergences: &mut Vec<Divergence>,
    path: &str,
    kind: &str,
    hapx: Option<Value>,
    official: Option<Value>,
) {
    if divergences.len() >= DIVERGENCE_LIMIT {
        return;
    }
    divergences.push(Divergence {
        path: path.to_owned(),
        kind: kind.to_owned(),
        hapx,
        official,
    });
}

fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn variant_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// ---------------------------------------------------------------------------
// Semantic comparison
//
// The raw/normalized comparison above answers "are the answers equal?" and
// fails correctness on any surviving difference. It is deliberately strict and
// has no baseline. The comparison below answers a different question for the
// adjudication ledger: "after projecting both answers onto their target
// identity or semantic content, is the difference representation, a
// toolchain/configuration difference, or a substantive gap?".
//
// It never replaces the recorded raw or normalized values and never changes a
// run verdict; it is an offline view built from the raw answers in a v2 report.
// ---------------------------------------------------------------------------

use std::collections::{BTreeMap, BTreeSet};

/// Version of the semantic comparison contract.
pub const SEMANTIC_COMPARISON_VERSION: &str = "method-semantic-comparison-v3";

/// How one raw disagreement is classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticClass {
    /// The projection is equal: a representation difference (envelope, escaping,
    /// URI encoding, wire shape, ordering, metadata) explains it.
    Equivalent,
    /// The primary payload agrees but a secondary field differs (range end,
    /// vendor metadata tags, symbol kind). Not a content gap, but not equal.
    Representational,
    /// The only difference is the toolchain installation/library a target
    /// resolves into. Not equivalent; a configuration difference.
    Toolchain,
    /// The primary payload differs: a real-gap candidate that needs review.
    Substantive,
    /// The projection cannot decide (unsupported method, mixed edit forms,
    /// no positive context). Never silently blessed.
    Unknown,
}

impl SemanticClass {
    pub fn as_str(self) -> &'static str {
        match self {
            SemanticClass::Equivalent => "equivalent",
            SemanticClass::Representational => "representational",
            SemanticClass::Toolchain => "toolchain",
            SemanticClass::Substantive => "substantive",
            SemanticClass::Unknown => "unknown",
        }
    }
}

/// Everything the semantic comparison needs beyond the two raw answers.
///
/// The document bytes are the frozen request document when the adjudicator
/// could read it and verify it against the recorded content hash. They are only
/// used for applied-edit comparison; a missing document falls back to comparing
/// the normalized edits, which is equivalent while both sides edit the same
/// frozen document.
#[derive(Debug, Clone, Copy)]
pub struct SemanticContext<'a> {
    pub project_root: Option<&'a str>,
    /// The case's project-relative file, used as the implied file of a
    /// document-symbol tree and by the declaration-toggle check.
    pub request_file: Option<&'a str>,
    pub request_position: Option<answers::Position>,
    pub include_declaration: Option<bool>,
    /// The workspace/symbol query, used to identify the empty-query policy.
    pub query: Option<&'a str>,
    pub hapx_document: Option<&'a str>,
    pub official_document: Option<&'a str>,
    pub hapx_encoding: &'a str,
    pub official_encoding: &'a str,
}

impl<'a> SemanticContext<'a> {
    /// A context with no document, no request facts and the protocol default
    /// encoding.
    pub fn minimal() -> Self {
        Self {
            project_root: None,
            request_file: None,
            request_position: None,
            include_declaration: None,
            query: None,
            hapx_document: None,
            official_document: None,
            hapx_encoding: "utf-16",
            official_encoding: "utf-16",
        }
    }
}

/// The outcome of one semantic comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticComparison {
    pub class: SemanticClass,
    /// A stable machine reason; never prose.
    pub reason: &'static str,
    /// Rule ids that were applied, in contract order.
    pub rules: Vec<&'static str>,
    /// Unmatched hapx targets/items/keys.
    pub hapx_only: u64,
    /// Unmatched official targets/items/keys.
    pub official_only: u64,
    /// Matched targets/items/keys.
    pub shared: u64,
    /// Method-specific counters (counts and booleans only).
    pub detail: Value,
}

fn semantic(
    class: SemanticClass,
    reason: &'static str,
    rules: &[&'static str],
    hapx_only: u64,
    official_only: u64,
    shared: u64,
    detail: Value,
) -> SemanticComparison {
    SemanticComparison {
        class,
        reason,
        rules: rules.to_vec(),
        hapx_only,
        official_only,
        shared,
        detail,
    }
}

/// Compare two answers for `method` in the semantic view.
pub fn compare_semantic(
    method: &str,
    hapx: &Value,
    official: &Value,
    context: &SemanticContext<'_>,
) -> SemanticComparison {
    match method {
        "textDocument/hover" => compare_hover(hapx, official),
        "textDocument/definition" | "textDocument/references" => {
            compare_targets(method, hapx, official, context)
        }
        "textDocument/completion" => compare_completion(hapx, official, context),
        "textDocument/diagnostic" => compare_diagnostic(hapx, official),
        "textDocument/documentSymbol" => compare_symbols(hapx, official, context, false),
        "workspace/symbol" => compare_symbols(hapx, official, context, true),
        "textDocument/codeAction" => compare_code_action(hapx, official, context),
        _ => semantic(
            SemanticClass::Unknown,
            "unsupported-method",
            &[],
            0,
            0,
            0,
            serde_json::json!({ "method": method }),
        ),
    }
}

/// A raw tag difference that contains `@param`/`@returns` is the existing
/// documentation-tag projection, not vendor metadata, even when vendor tags
/// differ in the same payload. Vendor metadata is the
/// `@syscap`/`@crossplatform`/`@since` family the SDK adds to a declaration.
fn tags_differ_only_as_documentation(hapx: &BTreeSet<&str>, official: &BTreeSet<&str>) -> bool {
    let difference: Vec<&&str> = hapx.symmetric_difference(official).collect();
    !difference.is_empty()
        && difference
            .iter()
            .all(|tag| tag.starts_with("@param") || tag.starts_with("@returns"))
}

/// Whether the official payload carries a documentation tag whose text the
/// native body already projects. The tag sets can agree on the vendor tags and
/// still differ because native moved `@param`/`@returns` into the body.
fn documentation_tag_projection(hapx: &answers::HoverView, official: &BTreeSet<&str>) -> bool {
    official
        .iter()
        .any(|tag| tag.starts_with("@param") || tag.starts_with("@returns"))
        && (hapx.documentation.contains("@param") || hapx.documentation.contains("@returns"))
}

fn compare_hover(hapx: &Value, official: &Value) -> SemanticComparison {
    const RULES: &[&str] = &[
        "hover-vendor-plaintext-unpack",
        "hover-html-entity-unescape",
        "hover-native-annotation-strip",
        "hover-jsdoc-link-representation",
        "hover-code-documentation-tags",
        "hover-module-source-extension",
        "hover-official-reference-anomaly",
        "hover-code-import-specifier",
        "hover-code-reference-wrapper",
        "hover-code-native-declaration-detail",
        "hover-code-callable-aggregate",
        "hover-code-duplicate-signature",
        "hover-parameter-tag-separator",
    ];
    let hapx_view = answers::hover_view(hapx);
    let official_view = answers::hover_view(official);
    let hapx_code = hapx_view.comparable_code();
    let mut detail = serde_json::json!({
        "hapxEmpty": hapx_view.empty,
        "officialEmpty": official_view.empty,
        "hapxEmptyForm": hapx_view.empty_form,
        "officialEmptyForm": official_view.empty_form,
        "hapxCodeBytes": hapx_view.code.len(),
        "officialCodeBytes": official_view.code.len(),
        "hapxVendor": hapx_view.vendor,
        "officialVendor": official_view.vendor,
        "locationNotes": hapx_view.location_notes,
        "typeNotes": hapx_view.type_notes,
        "hapxTags": hapx_view.tags.len(),
        "officialTags": official_view.tags.len(),
        "hapxLinks": hapx_view.links.len(),
        "officialLinks": official_view.links.len(),
    });
    if hapx_view.empty && official_view.empty {
        return semantic(
            SemanticClass::Equivalent,
            "empty-representation",
            RULES,
            0,
            0,
            0,
            detail,
        );
    }
    if hapx_view.empty {
        return semantic(
            SemanticClass::Substantive,
            "missing-native",
            RULES,
            0,
            1,
            0,
            detail,
        );
    }
    if official_view.empty {
        if is_resource_or_module_hover(&hapx_view) {
            return semantic(
                SemanticClass::Unknown,
                "official-reference-anomaly",
                RULES,
                1,
                0,
                0,
                detail,
            );
        }
        return semantic(
            SemanticClass::Substantive,
            "missing-official",
            RULES,
            1,
            0,
            0,
            detail,
        );
    }
    let code_representation = if answers::hover_code_equal(&hapx_code, &official_view.code) {
        None
    } else {
        match answers::hover_code_representation(&hapx_code, &official_view.code) {
            Some(rule) => Some(rule),
            None => {
                return semantic(
                    SemanticClass::Substantive,
                    "code-differs",
                    RULES,
                    1,
                    1,
                    0,
                    detail,
                );
            }
        }
    };
    if !answers::hover_body_equal(&hapx_view.documentation, &official_view.documentation) {
        if answers::hover_body_equal_ignoring_duplicate_paragraphs(
            &hapx_view.documentation,
            &official_view.documentation,
        ) || answers::hover_body_equal_ignoring_duplicate_documents(&hapx_view, &official_view)
        {
            return semantic(
                SemanticClass::Representational,
                "documentation-duplicate",
                RULES,
                0,
                0,
                0,
                detail,
            );
        }
        if answers::hover_body_equal_ignoring_link_text_and_tags(
            &hapx_view.documentation,
            &official_view.documentation,
        ) && !answers::hover_links_equal(&hapx_view.links, &official_view.links)
        {
            if answers::hover_links_equal_resolved(&hapx_view.links, &official_view.links)
                && answers::hover_links_have_declaration_evidence(
                    &hapx_view.links,
                    &official_view.links,
                )
            {
                let shared = u64::try_from(hapx_view.links.len()).unwrap_or(u64::MAX);
                detail["linkSpelling"] = serde_json::json!(answers::hover_link_spelling_evidence(
                    &hapx_view.links,
                    &official_view.links
                ));
                return semantic(
                    SemanticClass::Representational,
                    "documentation-link-target-spelling",
                    RULES,
                    0,
                    0,
                    shared,
                    detail,
                );
            }
            return semantic(
                SemanticClass::Substantive,
                "documentation-link-targets",
                RULES,
                1,
                1,
                0,
                detail,
            );
        }
        if answers::hover_body_equal_ignoring_code_escapes(
            &hapx_view.documentation,
            &official_view.documentation,
        ) {
            return semantic(
                SemanticClass::Representational,
                "documentation-format",
                RULES,
                0,
                0,
                0,
                detail,
            );
        }
        if answers::hover_body_equal_ignoring_link_text_and_tags(
            &hapx_view.documentation,
            &official_view.documentation,
        ) {
            return semantic(
                SemanticClass::Representational,
                "hover-jsdoc-link-representation",
                RULES,
                0,
                0,
                u64::try_from(hapx_view.links.len()).unwrap_or(u64::MAX),
                detail,
            );
        }
        return semantic(
            SemanticClass::Substantive,
            "documentation-differs",
            RULES,
            1,
            1,
            0,
            detail,
        );
    }
    if !answers::hover_links_equal_resolved(&hapx_view.links, &official_view.links) {
        return semantic(
            SemanticClass::Substantive,
            "documentation-link-targets",
            RULES,
            1,
            1,
            0,
            detail,
        );
    }
    if !answers::hover_links_equal(&hapx_view.links, &official_view.links)
        && answers::hover_links_have_declaration_evidence(&hapx_view.links, &official_view.links)
    {
        let shared = u64::try_from(hapx_view.links.len()).unwrap_or(u64::MAX);
        detail["linkSpelling"] = serde_json::json!(answers::hover_link_spelling_evidence(
            &hapx_view.links,
            &official_view.links
        ));
        return semantic(
            SemanticClass::Representational,
            "documentation-link-target-spelling",
            RULES,
            0,
            0,
            shared,
            detail,
        );
    }
    let hapx_raw_tags: BTreeSet<&str> = hapx_view.tags.iter().map(String::as_str).collect();
    let official_raw_tags: BTreeSet<&str> = official_view.tags.iter().map(String::as_str).collect();
    let hapx_tags: BTreeSet<String> = hapx_view
        .tags
        .iter()
        .map(|tag| answers::normalize_hover_tag(tag))
        .filter(|tag| !tag.is_empty())
        .collect();
    let official_tags: BTreeSet<String> = official_view
        .tags
        .iter()
        .map(|tag| answers::normalize_hover_tag(tag))
        .filter(|tag| !tag.is_empty())
        .collect();
    if hapx_tags == official_tags {
        if hapx_raw_tags != official_raw_tags {
            return semantic(
                SemanticClass::Representational,
                if tags_differ_only_as_documentation(&hapx_raw_tags, &official_raw_tags)
                    || documentation_tag_projection(&hapx_view, &official_raw_tags)
                {
                    "hover-code-documentation-tags"
                } else {
                    "vendor-metadata"
                },
                RULES,
                0,
                set_len(&official_raw_tags),
                set_len(&hapx_raw_tags),
                detail,
            );
        }
        return if let Some(rule) = code_representation {
            semantic(
                SemanticClass::Representational,
                rule,
                RULES,
                0,
                0,
                0,
                detail,
            )
        } else {
            semantic(
                SemanticClass::Equivalent,
                "unpacked-hover",
                RULES,
                0,
                0,
                0,
                detail,
            )
        };
    }
    if hapx_tags.is_subset(&official_tags) {
        return semantic(
            SemanticClass::Representational,
            if tags_differ_only_as_documentation(&hapx_raw_tags, &official_raw_tags)
                || documentation_tag_projection(&hapx_view, &official_raw_tags)
            {
                "hover-code-documentation-tags"
            } else {
                "vendor-metadata"
            },
            RULES,
            0,
            set_len(&official_tags).saturating_sub(set_len(&hapx_tags)),
            set_len(&hapx_tags),
            detail,
        );
    }
    if official_tags.is_subset(&hapx_tags) {
        return semantic(
            SemanticClass::Representational,
            if tags_differ_only_as_documentation(&hapx_raw_tags, &official_raw_tags)
                || documentation_tag_projection(&hapx_view, &official_raw_tags)
            {
                "hover-code-documentation-tags"
            } else {
                "native-metadata"
            },
            RULES,
            set_len(&hapx_tags).saturating_sub(set_len(&official_tags)),
            0,
            set_len(&official_tags),
            detail,
        );
    }
    semantic(
        SemanticClass::Substantive,
        "documentation-tags",
        RULES,
        1,
        1,
        0,
        detail,
    )
}

fn set_len<T>(set: &BTreeSet<T>) -> u64 {
    u64::try_from(set.len()).unwrap_or(u64::MAX)
}

/// Native resource and module hover is richer than the API-26 reference that
/// returns an empty answer for these positions. The frozen category has a
/// stable shape; it is a reference anomaly rather than a native gap.
fn is_resource_or_module_hover(view: &answers::HoverView) -> bool {
    if !view.tags.is_empty() {
        return false;
    }
    if view.code.starts_with("module ") {
        return view.documentation.trim().is_empty();
    }
    if !view.code.is_empty() {
        return false;
    }
    let documentation = view.documentation.trim();
    let mut has_kind = false;
    let mut has_value = false;
    let mut has_location = false;
    for line in documentation.lines() {
        let line = line.trim_start();
        has_kind |= line.starts_with("- kind: `");
        has_value |= line.starts_with("- value: `") || line.starts_with("- value kind: `");
        has_location |=
            line.starts_with("- declared in: `") || line.starts_with("- provided by: `");
    }
    documentation.starts_with("### ") && has_kind && has_value && has_location
}
type Identity = (String, Option<answers::Position>);

fn multiset_counts<T: Ord>(items: impl IntoIterator<Item = T>) -> BTreeMap<T, u64> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(item).or_insert(0) += 1;
    }
    counts
}

fn is_multiset_subset<T: Ord>(left: &BTreeMap<T, u64>, right: &BTreeMap<T, u64>) -> bool {
    left.iter()
        .all(|(item, count)| right.get(item).is_some_and(|other| other >= count))
}

fn unmatched_targets<'a>(
    targets: &'a [answers::Target],
    other: &BTreeMap<Identity, u64>,
) -> Vec<&'a answers::Target> {
    let mut remaining = other.clone();
    let mut unmatched = Vec::new();
    for target in targets {
        match remaining.get_mut(&target.identity()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => unmatched.push(target),
        }
    }
    unmatched
}

fn neutral_key(target: &answers::Target) -> Option<(answers::FileTier, String)> {
    answers::toolchain_relative(&target.file)
}

fn compare_targets(
    method: &str,
    hapx: &Value,
    official: &Value,
    context: &SemanticContext<'_>,
) -> SemanticComparison {
    const RULES: &[&str] = &[
        "uri-percent-decode",
        "project-root-relative-target",
        "target-identity-uri-start",
        "location-locationlink-flatten",
        "toolchain-installation-relative",
    ];
    let hapx_targets = answers::targets(hapx, context.project_root);
    let official_targets = answers::targets(official, context.project_root);
    let hapx_identities: Vec<Identity> =
        hapx_targets.iter().map(answers::Target::identity).collect();
    let official_identities: Vec<Identity> = official_targets
        .iter()
        .map(answers::Target::identity)
        .collect();
    let hapx_counts = multiset_counts(hapx_identities.iter().cloned());
    let official_counts = multiset_counts(official_identities.iter().cloned());
    let unmatched_hapx = unmatched_targets(&hapx_targets, &official_counts);
    let unmatched_official = unmatched_targets(&official_targets, &hapx_counts);
    let hapx_only = u64::try_from(unmatched_hapx.len()).unwrap_or(u64::MAX);
    let official_only = u64::try_from(unmatched_official.len()).unwrap_or(u64::MAX);
    let shared = u64::try_from(hapx_identities.len())
        .unwrap_or(u64::MAX)
        .saturating_sub(hapx_only);
    let hapx_ranges = multiset_counts(
        hapx_targets
            .iter()
            .map(|target| (target.identity().0, target.range)),
    );
    let official_ranges = multiset_counts(
        official_targets
            .iter()
            .map(|target| (target.identity().0, target.range)),
    );
    let range_end_differs = hapx_ranges != official_ranges;
    let count_wire = |targets: &[answers::Target], wire| {
        u64::try_from(targets.iter().filter(|target| target.wire == wire).count())
            .unwrap_or(u64::MAX)
    };
    let detail = serde_json::json!({
        "method": method,
        "hapxTargets": hapx_targets.len(),
        "officialTargets": official_targets.len(),
        "hapxOnly": hapx_only,
        "officialOnly": official_only,
        "shared": shared,
        "rangeEndDiffers": range_end_differs,
        "hapxLocationLinks": count_wire(&hapx_targets, answers::LocationWire::LocationLink),
        "officialLocationLinks": count_wire(&official_targets, answers::LocationWire::LocationLink),
        "includeDeclaration": context.include_declaration,
        "hapxEncoding": context.hapx_encoding,
        "officialEncoding": context.official_encoding,
    });
    if hapx_counts == official_counts {
        let (class, reason) = if range_end_differs {
            (SemanticClass::Representational, "wire-shape")
        } else {
            (SemanticClass::Equivalent, "same-target-identity")
        };
        return semantic(class, reason, RULES, 0, 0, shared, detail);
    }
    if hapx_targets.is_empty() {
        return semantic(
            SemanticClass::Substantive,
            "missing-native",
            RULES,
            0,
            official_only,
            0,
            detail,
        );
    }
    if official_targets.is_empty() {
        return semantic(
            SemanticClass::Substantive,
            "missing-official",
            RULES,
            hapx_only,
            0,
            0,
            detail,
        );
    }
    if context.hapx_encoding != context.official_encoding {
        // Ranges were produced in different character units; comparing them
        // without the document text would guess. Keep the case reviewable.
        return semantic(
            SemanticClass::Unknown,
            "encoding-mismatch",
            RULES,
            hapx_only,
            official_only,
            shared,
            detail,
        );
    }
    let all_toolchain = unmatched_hapx
        .iter()
        .chain(unmatched_official.iter())
        .all(|target| neutral_key(target).is_some());
    if all_toolchain {
        // A pairing on the same installation-relative file with the same start
        // is two installations of one target. A same-file/different-start pair
        // is a range difference, not an installation difference.
        let same_file_different_start = unmatched_hapx.iter().any(|left| {
            unmatched_official
                .iter()
                .any(|right| match (neutral_key(left), neutral_key(right)) {
                    (Some((left_tier, left_path)), Some((right_tier, right_path))) => {
                        left_tier == right_tier
                            && left_path == right_path
                            && left.identity().1 != right.identity().1
                    }
                    _ => false,
                })
        });
        if !same_file_different_start {
            let hapx_neutral = multiset_counts(
                unmatched_hapx
                    .iter()
                    .map(|target| (neutral_key(target), target.identity().1)),
            );
            let official_neutral = multiset_counts(
                unmatched_official
                    .iter()
                    .map(|target| (neutral_key(target), target.identity().1)),
            );
            let reason = if hapx_neutral == official_neutral {
                "toolchain-copy"
            } else {
                "toolchain-resolution"
            };
            return semantic(
                SemanticClass::Toolchain,
                reason,
                RULES,
                hapx_only,
                official_only,
                shared,
                detail,
            );
        }
    }
    let declaration_toggle = context.include_declaration == Some(false)
        && ((hapx_only == 1 && official_only == 0 && unmatched_hapx.len() == 1)
            || (official_only == 1 && hapx_only == 0 && unmatched_official.len() == 1))
        && context
            .request_file
            .and_then(|file| answers::canonical_file(file, context.project_root))
            .is_some_and(|request_file| {
                let extra = unmatched_hapx
                    .first()
                    .or_else(|| unmatched_official.first());
                extra.is_some_and(|target| target.file == request_file)
            });
    if declaration_toggle {
        return semantic(
            SemanticClass::Substantive,
            "declaration-toggle-candidate",
            RULES,
            hapx_only,
            official_only,
            shared,
            detail,
        );
    }
    let (reason, class) = if is_multiset_subset(&hapx_counts, &official_counts) {
        ("partial-missing-native", SemanticClass::Substantive)
    } else if is_multiset_subset(&official_counts, &hapx_counts) {
        ("partial-extra-native", SemanticClass::Substantive)
    } else {
        ("different-targets", SemanticClass::Substantive)
    };
    semantic(
        class,
        reason,
        RULES,
        hapx_only,
        official_only,
        shared,
        detail,
    )
}

const OPERATIONAL_TOP: usize = 20;

fn item_by_label<'a>(
    items: &'a [answers::CompletionItemView],
    label: &str,
) -> Option<&'a answers::CompletionItemView> {
    items.iter().find(|item| item.label == label)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AppliedText {
    Edit {
        range: answers::Range,
        new_text: String,
    },
    Insert {
        position: Option<answers::Position>,
        new_text: String,
    },
}

fn applied_text(
    item: &answers::CompletionItemView,
    request: Option<answers::Position>,
) -> AppliedText {
    match &item.text_edit {
        Some(edit) => AppliedText::Edit {
            range: edit.range,
            new_text: edit.new_text.clone(),
        },
        None => AppliedText::Insert {
            position: request,
            new_text: item.insertion_text().to_owned(),
        },
    }
}

/// Whether the two items insert the same text into the frozen document.
///
/// A `textEdit`/`insertText` mix is client-policy dependent (editors disagree on
/// the replaced word range), so it only counts as equal when applying both to
/// the frozen document produces identical text; otherwise the caller records
/// the comparison as undecidable instead of guessing.
fn applied_text_equal(
    left: &answers::CompletionItemView,
    right: &answers::CompletionItemView,
    context: &SemanticContext<'_>,
) -> (bool, bool) {
    let left_applied = applied_text(left, context.request_position);
    let right_applied = applied_text(right, context.request_position);
    let mixed = matches!(
        (&left_applied, &right_applied),
        (AppliedText::Edit { .. }, AppliedText::Insert { .. })
            | (AppliedText::Insert { .. }, AppliedText::Edit { .. })
    );
    if left_applied == right_applied {
        return (true, mixed);
    }
    if mixed
        && let (Some(request), Some(hapx_document), Some(official_document)) = (
            context.request_position,
            context.hapx_document,
            context.official_document,
        )
    {
        let left_text =
            answers::applied_completion_text(hapx_document, request, left, context.hapx_encoding);
        let right_text = answers::applied_completion_text(
            official_document,
            request,
            right,
            context.official_encoding,
        );
        if let (Ok(left_text), Ok(right_text)) = (left_text, right_text) {
            return (left_text == right_text, mixed);
        }
    }
    (false, mixed)
}

fn compare_completion(
    hapx: &Value,
    official: &Value,
    context: &SemanticContext<'_>,
) -> SemanticComparison {
    const RULES: &[&str] = &[
        "completion-top20-labels",
        "completion-applied-edit",
        "completion-metadata-ignored",
    ];
    let hapx_view = answers::completion_view(hapx);
    let official_view = answers::completion_view(official);
    let hapx_top = &hapx_view.items[..hapx_view.items.len().min(OPERATIONAL_TOP)];
    let official_top = &official_view.items[..official_view.items.len().min(OPERATIONAL_TOP)];
    let labels = |items: &[answers::CompletionItemView]| -> BTreeSet<String> {
        items.iter().map(|item| item.label.clone()).collect()
    };
    let hapx_labels = labels(hapx_top);
    let official_labels = labels(official_top);
    let mut detail = serde_json::json!({
        "hapxItems": hapx_view.items.len(),
        "officialItems": official_view.items.len(),
        "hapxIsIncomplete": hapx_view.is_incomplete,
        "officialIsIncomplete": official_view.is_incomplete,
        "hapxTop": hapx_top.len(),
        "officialTop": official_top.len(),
    });
    if hapx_view.empty && official_view.empty {
        return semantic(
            SemanticClass::Equivalent,
            "empty-representation",
            RULES,
            0,
            0,
            0,
            detail,
        );
    }
    if hapx_view.empty {
        return semantic(
            SemanticClass::Substantive,
            "missing-native",
            RULES,
            0,
            u64::try_from(official_view.items.len()).unwrap_or(u64::MAX),
            0,
            detail,
        );
    }
    if official_view.empty {
        return semantic(
            SemanticClass::Substantive,
            "missing-official",
            RULES,
            u64::try_from(hapx_view.items.len()).unwrap_or(u64::MAX),
            0,
            0,
            detail,
        );
    }
    let mut compared = 0u64;
    let mut equal = 0u64;
    let mut mixed = false;
    for label in &hapx_labels {
        if let (Some(left), Some(right)) = (
            item_by_label(hapx_top, label),
            item_by_label(official_top, label),
        ) {
            compared += 1;
            let (is_equal, is_mixed) = applied_text_equal(left, right, context);
            mixed |= is_mixed;
            if is_equal {
                equal += 1;
            }
        }
    }
    if let Some(object) = detail.as_object_mut() {
        object.insert("appliedCompared".to_owned(), Value::from(compared));
        object.insert("appliedEqual".to_owned(), Value::from(equal));
        object.insert("mixedEditForm".to_owned(), Value::from(mixed));
    }
    if hapx_labels == official_labels {
        if equal == compared && compared == u64::try_from(hapx_labels.len()).unwrap_or(u64::MAX) {
            return semantic(
                SemanticClass::Equivalent,
                "top20-labels-and-applied-edit",
                RULES,
                0,
                0,
                compared,
                detail,
            );
        }
        if mixed {
            return semantic(
                SemanticClass::Unknown,
                "edit-form-differs",
                RULES,
                0,
                0,
                compared.saturating_sub(equal),
                detail,
            );
        }
        return semantic(
            SemanticClass::Substantive,
            "applied-edit-differs",
            RULES,
            0,
            0,
            compared.saturating_sub(equal),
            detail,
        );
    }
    let hapx_only =
        u64::try_from(hapx_labels.difference(&official_labels).count()).unwrap_or(u64::MAX);
    let official_only =
        u64::try_from(official_labels.difference(&hapx_labels).count()).unwrap_or(u64::MAX);
    let shared =
        u64::try_from(hapx_labels.intersection(&official_labels).count()).unwrap_or(u64::MAX);
    let reason = if shared == 0 {
        "disjoint-labels"
    } else if hapx_labels.is_subset(&official_labels) {
        "partial-missing-native-labels"
    } else if official_labels.is_subset(&hapx_labels) {
        "partial-extra-native-labels"
    } else {
        "different-labels"
    };
    semantic(
        SemanticClass::Substantive,
        reason,
        RULES,
        hapx_only,
        official_only,
        shared,
        detail,
    )
}

fn compare_diagnostic(hapx: &Value, official: &Value) -> SemanticComparison {
    const RULES: &[&str] = &["diagnostic-result-id-ignored", "diagnostic-item-fields"];
    let hapx_items = answers::diagnostic_items(hapx);
    let official_items = answers::diagnostic_items(official);
    let detail = serde_json::json!({
        "hapxItems": hapx_items.len(),
        "officialItems": official_items.len(),
        "hapxResultId": hapx.get("resultId").is_some(),
        "officialResultId": official.get("resultId").is_some(),
        "hapxKind": hapx.get("kind").and_then(Value::as_str),
        "officialKind": official.get("kind").and_then(Value::as_str),
    });
    if hapx_items.is_empty() && official_items.is_empty() {
        return semantic(
            SemanticClass::Equivalent,
            "empty-representation",
            RULES,
            0,
            0,
            0,
            detail,
        );
    }
    if hapx_items.is_empty() {
        return semantic(
            SemanticClass::Substantive,
            "missing-native",
            RULES,
            0,
            u64::try_from(official_items.len()).unwrap_or(u64::MAX),
            0,
            detail,
        );
    }
    if official_items.is_empty() {
        return semantic(
            SemanticClass::Substantive,
            "missing-official",
            RULES,
            u64::try_from(hapx_items.len()).unwrap_or(u64::MAX),
            0,
            0,
            detail,
        );
    }
    let hapx_counts = multiset_counts(hapx_items.iter().cloned());
    let official_counts = multiset_counts(official_items.iter().cloned());
    let shared = hapx_items
        .iter()
        .filter(|item| official_counts.contains_key(*item))
        .count();
    let hapx_only = u64::try_from(hapx_items.len().saturating_sub(shared)).unwrap_or(u64::MAX);
    let official_only =
        u64::try_from(official_items.len().saturating_sub(shared)).unwrap_or(u64::MAX);
    let class = if hapx_counts == official_counts {
        SemanticClass::Equivalent
    } else {
        SemanticClass::Substantive
    };
    let reason = if hapx_counts == official_counts {
        "same-diagnostic-items"
    } else {
        "different-diagnostic-items"
    };
    semantic(
        class,
        reason,
        RULES,
        hapx_only,
        official_only,
        u64::try_from(shared).unwrap_or(u64::MAX),
        detail,
    )
}

type SymbolKey = (String, String, Option<u32>);

fn symbol_key(entry: &answers::SymbolEntry) -> SymbolKey {
    (
        entry.name.clone(),
        entry.file.path.clone(),
        entry.start.map(|position| position.line),
    )
}

fn symbol_map(entries: &[answers::SymbolEntry]) -> BTreeMap<SymbolKey, &answers::SymbolEntry> {
    let mut map = BTreeMap::new();
    for entry in entries {
        map.entry(symbol_key(entry)).or_insert(entry);
    }
    map
}

fn compare_symbols(
    hapx: &Value,
    official: &Value,
    context: &SemanticContext<'_>,
    workspace: bool,
) -> SemanticComparison {
    const RULES: &[&str] = &[
        "symbol-tree-flattened",
        "symbol-key-name-file-start-line",
        "symbol-kind-selection-range",
    ];
    let method = if workspace {
        "workspace/symbol"
    } else {
        "textDocument/documentSymbol"
    };
    let request_file = if workspace {
        None
    } else {
        context.request_file
    };
    let hapx_entries = answers::symbol_entries(hapx, request_file, context.project_root);
    let official_entries = answers::symbol_entries(official, request_file, context.project_root);
    let hapx_keys: BTreeSet<SymbolKey> = hapx_entries.iter().map(symbol_key).collect();
    let official_keys: BTreeSet<SymbolKey> = official_entries.iter().map(symbol_key).collect();
    let shared_keys: Vec<&SymbolKey> = hapx_keys.intersection(&official_keys).collect();
    let hapx_map = symbol_map(&hapx_entries);
    let official_map = symbol_map(&official_entries);
    let kind_differs = shared_keys
        .iter()
        .filter(|key| {
            hapx_map
                .get(**key)
                .zip(official_map.get(**key))
                .is_some_and(|(left, right)| left.kind != right.kind)
        })
        .count();
    let selection_range_differs = shared_keys
        .iter()
        .filter(|key| {
            hapx_map
                .get(**key)
                .zip(official_map.get(**key))
                .is_some_and(|(left, right)| left.selection_range != right.selection_range)
        })
        .count();
    let detail = serde_json::json!({
        "method": method,
        "hapxEntries": hapx_entries.len(),
        "officialEntries": official_entries.len(),
        "hapxKeys": hapx_keys.len(),
        "officialKeys": official_keys.len(),
        "sharedKeys": shared_keys.len(),
        "hapxOnlyKeys": hapx_keys.difference(&official_keys).count(),
        "officialOnlyKeys": official_keys.difference(&hapx_keys).count(),
        "kindDiffers": kind_differs,
        "selectionRangeDiffers": selection_range_differs,
    });
    if hapx_entries.is_empty() && official_entries.is_empty() {
        return semantic(
            SemanticClass::Equivalent,
            "empty-representation",
            RULES,
            0,
            0,
            0,
            detail,
        );
    }
    if hapx_entries.is_empty() {
        return semantic(
            SemanticClass::Substantive,
            "missing-native",
            RULES,
            0,
            u64::try_from(official_keys.len()).unwrap_or(u64::MAX),
            0,
            detail,
        );
    }
    if official_entries.is_empty() {
        return semantic(
            SemanticClass::Substantive,
            if workspace && context.query.is_some_and(|query| query.trim().is_empty()) {
                "empty-query-policy"
            } else {
                "missing-official"
            },
            RULES,
            u64::try_from(hapx_keys.len()).unwrap_or(u64::MAX),
            0,
            0,
            detail,
        );
    }
    let hapx_only = u64::try_from(hapx_keys.difference(&official_keys).count()).unwrap_or(u64::MAX);
    let official_only =
        u64::try_from(official_keys.difference(&hapx_keys).count()).unwrap_or(u64::MAX);
    let shared = u64::try_from(shared_keys.len()).unwrap_or(u64::MAX);
    if hapx_keys == official_keys {
        let class = if kind_differs == 0 && selection_range_differs == 0 {
            SemanticClass::Equivalent
        } else {
            SemanticClass::Representational
        };
        let reason = if class == SemanticClass::Equivalent {
            "same-symbol-keys"
        } else {
            "symbol-metadata"
        };
        return semantic(class, reason, RULES, 0, 0, shared, detail);
    }
    let (class, reason) = if hapx_keys.is_subset(&official_keys) {
        (SemanticClass::Substantive, "partial-missing-native")
    } else if official_keys.is_subset(&hapx_keys) {
        (SemanticClass::Substantive, "partial-extra-native")
    } else {
        (SemanticClass::Substantive, "different-symbol-keys")
    };
    semantic(
        class,
        reason,
        RULES,
        hapx_only,
        official_only,
        shared,
        detail,
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CodeActionView {
    title: String,
    kind: Option<String>,
    /// Edits grouped by canonical file, in answer order.
    edits: Vec<(String, answers::TextEdit)>,
    /// `true` when the edit used a workspace edit shape this view does not
    /// model (create/rename/delete operations).
    unmodeled_edits: bool,
}

fn parse_workspace_edit(
    edit: &Value,
    project_root: Option<&str>,
) -> (Vec<(String, answers::TextEdit)>, bool) {
    let mut edits = Vec::new();
    let mut unmodeled = false;
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, file_edits) in changes {
            let Some(file) = answers::canonical_file(uri, project_root) else {
                continue;
            };
            for text_edit in file_edits.as_array().into_iter().flatten() {
                if let (Some(range), Some(new_text)) = (
                    text_edit.get("range").and_then(answers::parse_range),
                    text_edit.get("newText").and_then(Value::as_str),
                ) {
                    edits.push((
                        file.path.clone(),
                        answers::TextEdit {
                            range,
                            new_text: new_text.to_owned(),
                        },
                    ));
                }
            }
        }
    }
    if let Some(document_changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in document_changes {
            let Some(uri) = change
                .get("textDocument")
                .and_then(|document| document.get("uri"))
                .and_then(Value::as_str)
            else {
                unmodeled = true;
                continue;
            };
            let Some(file) = answers::canonical_file(uri, project_root) else {
                continue;
            };
            for text_edit in change
                .get("edits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match (
                    text_edit.get("range").and_then(answers::parse_range),
                    text_edit.get("newText").and_then(Value::as_str),
                ) {
                    (Some(range), Some(new_text)) => edits.push((
                        file.path.clone(),
                        answers::TextEdit {
                            range,
                            new_text: new_text.to_owned(),
                        },
                    )),
                    _ => unmodeled = true,
                }
            }
        }
    }
    (edits, unmodeled)
}

fn code_actions(value: &Value, project_root: Option<&str>) -> Vec<CodeActionView> {
    let items: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![value],
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            let title = object.get("title").and_then(Value::as_str)?.to_owned();
            let kind = object
                .get("kind")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let (edits, unmodeled_edits) = object
                .get("edit")
                .filter(|edit| edit.is_object())
                .map_or((Vec::new(), false), |edit| {
                    parse_workspace_edit(edit, project_root)
                });
            Some(CodeActionView {
                title,
                kind,
                edits,
                unmodeled_edits,
            })
        })
        .collect()
}

fn compare_code_action(
    hapx: &Value,
    official: &Value,
    context: &SemanticContext<'_>,
) -> SemanticComparison {
    const RULES: &[&str] = &["code-action-applied-edit", "code-action-title-kind-edit"];
    let hapx_actions = code_actions(hapx, context.project_root);
    let official_actions = code_actions(official, context.project_root);
    let mut unmodeled = hapx_actions
        .iter()
        .chain(official_actions.iter())
        .any(|action| action.unmodeled_edits);
    let mut applied_texts = |actions: &[CodeActionView], document: Option<&str>, encoding: &str| {
        let mut applied = Vec::new();
        for action in actions {
            let request_file = context
                .request_file
                .and_then(|file| answers::canonical_file(file, context.project_root));
            let matching: Vec<answers::TextEdit> = match &request_file {
                Some(request_file) => action
                    .edits
                    .iter()
                    .filter(|(file, _)| file == &request_file.path)
                    .map(|(_, edit)| edit.clone())
                    .collect(),
                None => Vec::new(),
            };
            let text = match (document, context.request_position) {
                (Some(document), Some(_)) if !matching.is_empty() => {
                    answers::apply_text_edits(document, &matching, encoding).ok()
                }
                _ => None,
            };
            unmodeled |= text.is_none() && !matching.is_empty();
            applied.push((
                action.title.clone(),
                action.kind.clone(),
                action.edits.clone(),
                text,
            ));
        }
        applied
    };
    let hapx_applied = applied_texts(&hapx_actions, context.hapx_document, context.hapx_encoding);
    let official_applied = applied_texts(
        &official_actions,
        context.official_document,
        context.official_encoding,
    );
    let detail = serde_json::json!({
        "hapxActions": hapx_actions.len(),
        "officialActions": official_actions.len(),
        "unmodeledEdits": unmodeled,
        "hapxApplied": hapx_applied.iter().filter(|action| action.3.is_some()).count(),
        "officialApplied": official_applied.iter().filter(|action| action.3.is_some()).count(),
    });
    if hapx_actions.is_empty() && official_actions.is_empty() {
        // An empty answer to an empty diagnostic context proves nothing about
        // quickfix quality: no positive case exists in the frozen plan.
        return semantic(
            SemanticClass::Unknown,
            "no-positive-context",
            RULES,
            0,
            0,
            0,
            detail,
        );
    }
    let class = if hapx_applied == official_applied {
        SemanticClass::Equivalent
    } else {
        SemanticClass::Substantive
    };
    let reason = if class == SemanticClass::Equivalent {
        "same-actions"
    } else {
        "different-actions"
    };
    let (hapx_only, official_only) = if class == SemanticClass::Equivalent {
        (0, 0)
    } else {
        (
            u64::try_from(hapx_actions.len()).unwrap_or(u64::MAX),
            u64::try_from(official_actions.len()).unwrap_or(u64::MAX),
        )
    };
    semantic(class, reason, RULES, hapx_only, official_only, 0, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn location(uri: &str, line: u64) -> Value {
        json!({
            "uri": uri,
            "range": {
                "start": { "line": line, "character": 0 },
                "end": { "line": line, "character": 1 },
            },
        })
    }

    #[test]
    fn identical_answers_agree_raw_and_normalized() {
        let answer = json!([location("file:///a.ets", 1)]);
        let comparison = compare("textDocument/references", &answer, &answer);
        assert!(comparison.raw_equal);
        assert!(comparison.normalized_equal);
        assert_eq!(comparison.verdict, "agree");
        assert!(comparison.divergences.is_empty());
    }

    #[test]
    fn reordered_unordered_collections_are_normalized_agreement() {
        let hapx = json!([location("file:///a.ets", 1), location("file:///b.ets", 2)]);
        let official = json!([location("file:///b.ets", 2), location("file:///a.ets", 1)]);
        let comparison = compare("textDocument/references", &hapx, &official);
        assert!(!comparison.raw_equal);
        assert!(comparison.normalized_equal);
        assert_eq!(comparison.verdict, "normalized_agree");
        assert!(comparison.divergences.is_empty());
    }

    #[test]
    fn losing_a_candidate_disagrees_and_names_the_path() {
        let hapx = json!([location("file:///a.ets", 1), location("file:///b.ets", 2)]);
        let official = json!([location("file:///a.ets", 1)]);
        let comparison = compare("textDocument/references", &hapx, &official);
        assert!(!comparison.normalized_equal);
        assert_eq!(comparison.verdict, "disagree");
        assert_eq!(comparison.divergences[0].path, "/1");
        assert_eq!(comparison.divergences[0].kind, "extra");
    }

    #[test]
    fn a_tampered_range_disagrees_at_the_exact_pointer() {
        let hapx = json!([location("file:///a.ets", 1)]);
        let official = json!([location("file:///a.ets", 9)]);
        let comparison = compare("textDocument/definition", &hapx, &official);
        assert_eq!(comparison.verdict, "disagree");
        assert!(comparison.divergences.iter().any(|divergence| {
            divergence.path == "/0/range/start/line" && divergence.kind == "value"
        }));
    }

    #[test]
    fn completion_order_is_meaningful_and_a_reorder_disagrees() {
        let hapx = json!({ "isIncomplete": false, "items": [{ "label": "a" }, { "label": "b" }] });
        let official =
            json!({ "isIncomplete": false, "items": [{ "label": "b" }, { "label": "a" }] });
        assert_eq!(
            compare("textDocument/completion", &hapx, &official).verdict,
            "disagree"
        );
    }

    #[test]
    fn null_and_empty_array_are_not_equal() {
        assert_eq!(
            compare("textDocument/hover", &json!(null), &json!([])).verdict,
            "disagree"
        );
        assert_eq!(
            compare("textDocument/hover", &json!(null), &json!(null)).verdict,
            "agree"
        );
    }

    #[test]
    fn module_hover_source_extension_is_equivalent() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nmodule /workspace/project/lib.ets\n```"
            },
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 3}
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {
                    "language": "ts",
                    "value": "module \"/workspace/project/lib\""
                },
                "data": [{"document": "", "tags": []}]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload},
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 3}
            }
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Equivalent);
        assert_eq!(comparison.reason, "unpacked-hover");
    }

    #[test]
    fn jsdoc_and_markdown_links_do_not_create_a_documentation_gap() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\n(method) DividerAttribute.color(value: ResourceColor): DividerAttribute\n```\n\nUse [WithTheme](file:///sdk/with_theme.d.ts#L9).\n\n@param value - Default is the theme value.\n@since 7"
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {
                    "language": "ts",
                    "value": "(method) DividerAttribute.color(value: ResourceColor): DividerAttribute"
                },
                "data": [{
                    "document": "Use [WithTheme]{@link WithTheme}.",
                    "tags": [
                        "@param value - Default is the theme value.",
                        "@since 7",
                        "@syscap SystemCapability.ArkUI.ArkUI.Full"
                    ]
                }]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(
            comparison.class,
            SemanticClass::Representational,
            "{comparison:#?}"
        );
        assert_eq!(comparison.reason, "vendor-metadata");
        assert!(
            comparison
                .rules
                .contains(&"hover-jsdoc-link-representation")
        );
    }

    #[test]
    fn different_documentation_text_remains_substantive() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nenum ButtonType\n```\n\nEnumerates the button types."
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {"language": "ts", "value": "enum ButtonType"},
                "data": [{"document": "Enumerates the button variants.", "tags": []}]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "documentation-differs");
    }

    #[test]
    fn different_link_destinations_remain_substantive() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nenum ButtonType\n```\n\nSee [the interface](file:///sdk/button.d.ts#L9)."
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {"language": "ts", "value": "enum ButtonType"},
                "data": [{
                    "document": "See [the interface](file:///sdk/unrelated.d.ts#L9).",
                    "tags": []
                }]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "documentation-link-targets");
    }

    #[test]
    fn a_resolved_link_spelling_is_representational_without_a_code_escape_difference() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("common.d.ts");
        std::fs::write(
            &path,
            "declare class CommonMethod {\n  borderRadius(): void;\n}\n",
        )
        .expect("write declaration");
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": format!("```ets\nclass CommonMethod\n```\n\nSee [borderRadius](file://{}#L2).", path.display())
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {"language": "ts", "value": "class CommonMethod"},
                "data": [{
                    "document": "See [borderRadius]{@link CommonMethod#borderRadius}.",
                    "tags": []
                }]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(
            comparison.class,
            SemanticClass::Representational,
            "{comparison:#?}"
        );
        assert_eq!(comparison.reason, "documentation-link-target-spelling");
        assert!(
            comparison
                .detail
                .get("linkSpelling")
                .is_some_and(|evidence| evidence.as_array().is_some_and(|items| !items.is_empty()))
        );
        let wrong_payload = serde_json::json!({
            "info": [{
                "code": {"language": "ts", "value": "class CommonMethod"},
                "data": [{
                    "document": "See [borderRadius]{@link CommonMethod#padding}.",
                    "tags": []
                }]
            }]
        })
        .to_string();
        let wrong = serde_json::json!({
            "contents": {"kind": "plaintext", "value": wrong_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &wrong,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "documentation-link-targets");
    }

    #[test]
    fn a_file_stem_prefix_does_not_equate_a_symbol_link() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nclass WidgetFactory\n```\n\nSee [WidgetFactory](file:///sdk/widget.d.ts#L99)."
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {"language": "ts", "value": "class WidgetFactory"},
                "data": [{
                    "document": "See [WidgetFactory]{@link WidgetFactory}.",
                    "tags": []
                }]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "documentation-link-targets");
    }

    #[test]
    fn an_official_resource_empty_answer_is_a_reference_anomaly() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "### app.color.accent\n\n- kind: `color`\n- value kind: `string`\n- base value: `#007DFF`\n- declared in: `/workspace/project/entry/src/main/resources/base/element/color.json`\n- variant: base"
            }
        });
        let official = serde_json::json!({"contents": []});
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Unknown);
        assert_eq!(comparison.reason, "official-reference-anomaly");
        assert!(
            comparison
                .rules
                .contains(&"hover-official-reference-anomaly")
        );
    }

    #[test]
    fn generic_documentation_that_starts_like_a_resource_is_not_an_anomaly() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "### app.Example is ordinary project documentation."
            }
        });
        let official = serde_json::json!({"contents": []});
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "missing-official");
    }

    #[test]
    fn a_reference_alias_wrapper_is_representational() {
        let hapx = serde_json::json!({
            "contents": {"kind": "markdown", "value": "```ets\nnamespace media\n```"}
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {"language": "ts", "value": "(alias) namespace media import media"},
                "data": [{"document": "", "tags": []}]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Representational);
        assert_eq!(comparison.reason, "hover-code-reference-wrapper");
    }

    #[test]
    fn a_native_separate_inferred_type_equals_the_reference_headline() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nlet coefficient\n```\n\ndeclared at line 3, character 8\n\ntype: number"
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {"language": "ts", "value": "let coefficient: number"},
                "data": [{"document": "", "tags": []}]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Equivalent);
        assert_eq!(comparison.reason, "unpacked-hover");
    }

    #[test]
    fn a_parameter_tag_separator_is_representational() {
        let hapx = serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\n(method) Math.abs(value: number): number\n```\n\nReturns the absolute value.\n\n@param value - A number."
            }
        });
        let official_payload = serde_json::json!({
            "info": [{
                "code": {
                    "language": "ts",
                    "value": "(method) Math.abs(value: number): number"
                },
                "data": [{
                    "document": "Returns the absolute value.",
                    "tags": ["@param value A\nnumber."]
                }]
            }]
        })
        .to_string();
        let official = serde_json::json!({
            "contents": {"kind": "plaintext", "value": official_payload}
        });
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Representational);
        assert_eq!(comparison.reason, "hover-code-documentation-tags");
    }

    #[test]
    fn a_callable_aggregate_representation_does_not_hide_different_overloads() {
        let native = |value: &str| {
            serde_json::json!({
                "contents": {"kind": "markdown", "value": format!("```ets\n{value}\n```")}
            })
        };
        let reference = |value: &str| {
            let payload = serde_json::json!({
                "info": [{
                    "code": {"language": "ts", "value": value},
                    "data": [{"document": "", "tags": []}]
                }]
            })
            .to_string();
            serde_json::json!({
                "contents": {"kind": "plaintext", "value": payload}
            })
        };
        let hapx = native(
            "const Navigation: NavigationInterface\n\
             (): NavigationAttribute\n\
             (pathInfos: NavPathStack): NavigationAttribute\n\
             (pathInfos: NavPathStack, home: HomePathInfo): NavigationAttribute",
        );
        let official = reference(
            "const Navigation: NavigationInterface\n\
             (): NavigationAttribute (+2 overloads)",
        );
        let comparison = compare_semantic(
            "textDocument/hover",
            &hapx,
            &official,
            &SemanticContext::minimal(),
        );
        assert_eq!(comparison.class, SemanticClass::Representational);
        assert_eq!(comparison.reason, "hover-code-callable-aggregate");

        let contradictory = reference(
            "const Navigation: NavigationInterface\n\
             (): NavigationAttribute (+3 overloads)",
        );
        assert_eq!(
            compare_semantic(
                "textDocument/hover",
                &hapx,
                &contradictory,
                &SemanticContext::minimal(),
            )
            .class,
            SemanticClass::Substantive
        );
    }

    #[test]
    fn missing_and_extra_keys_are_both_reported() {
        let hapx = json!({ "a": 1, "b": 2 });
        let official = json!({ "a": 1, "c": 3 });
        let comparison = compare("textDocument/hover", &hapx, &official);
        assert_eq!(comparison.divergences.len(), 2);
        assert_eq!(comparison.divergences[0].kind, "extra");
        assert_eq!(comparison.divergences[1].kind, "missing");
    }

    #[test]
    fn target_identity_uses_file_and_start_not_order_or_wire_shape() {
        let context = crate::diff::SemanticContext::minimal();
        let hapx = serde_json::json!([{
            "uri": "file:///workspace/project/a%40b.ets",
            "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 9}}
        }]);
        let official = serde_json::json!({
            "targetUri": "file:///workspace/project/a@b.ets",
            "targetSelectionRange": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 9}},
            "targetRange": {"start": {"line": 3, "character": 0}, "end": {"line": 4, "character": 0}}
        });
        let comparison = compare_semantic("textDocument/definition", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Equivalent);
        assert_eq!(comparison.reason, "same-target-identity");
    }

    #[test]
    fn a_range_end_difference_is_a_wire_shape_difference() {
        let context = crate::diff::SemanticContext::minimal();
        let hapx = serde_json::json!([{
            "uri": "file:///workspace/project/a.ets",
            "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 4}}
        }]);
        let official = serde_json::json!([{
            "uri": "file:///workspace/project/a.ets",
            "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 20}}
        }]);
        let comparison = compare_semantic("textDocument/definition", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Representational);
        assert_eq!(comparison.reason, "wire-shape");
        assert_eq!(
            comparison.detail["rangeEndDiffers"],
            serde_json::json!(true)
        );
    }

    #[test]
    fn a_different_start_position_is_a_substantive_target_difference() {
        let context = crate::diff::SemanticContext::minimal();
        let hapx = serde_json::json!([{
            "uri": "file:///workspace/project/a.ets",
            "range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 0}}
        }]);
        let official = serde_json::json!([{
            "uri": "file:///workspace/project/a.ets",
            "range": {"start": {"line": 3, "character": 9}, "end": {"line": 3, "character": 20}}
        }]);
        let comparison = compare_semantic("textDocument/definition", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "different-targets");
    }

    #[test]
    fn toolchain_installations_are_a_separate_class() {
        let context = crate::diff::SemanticContext::minimal();
        let hapx = serde_json::json!([{
            "uri": "file:///toolchain/hapx/ide/sdk/default/openharmony/ets/component/common.d.ts",
            "range": {"start": {"line": 397, "character": 14}, "end": {"line": 397, "character": 21}}
        }]);
        let official = serde_json::json!([{
            "uri": "file:///toolchain/deveco/sdk/default/openharmony/ets/component/common.d.ts",
            "range": {"start": {"line": 397, "character": 14}, "end": {"line": 397, "character": 21}}
        }]);
        let comparison = compare_semantic("textDocument/references", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Toolchain);
        assert_eq!(comparison.reason, "toolchain-copy");
    }

    #[test]
    fn a_declaration_off_by_one_is_flagged_not_silently_equal() {
        let context = crate::diff::SemanticContext {
            include_declaration: Some(false),
            request_file: Some("a.ets"),
            project_root: Some("/workspace/project"),
            ..crate::diff::SemanticContext::minimal()
        };
        let hapx = serde_json::json!([
            {"uri": "file:///workspace/project/a.ets", "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}}},
            {"uri": "file:///workspace/project/a.ets", "range": {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 3}}}
        ]);
        let official = serde_json::json!([
            {"uri": "file:///workspace/project/a.ets", "range": {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 3}}}
        ]);
        let comparison = compare_semantic("textDocument/references", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "declaration-toggle-candidate");
    }

    #[test]
    fn completion_with_the_same_labels_and_insertion_is_equivalent() {
        let context = crate::diff::SemanticContext {
            request_position: Some(crate::answers::Position {
                line: 1,
                character: 2,
            }),
            ..crate::diff::SemanticContext::minimal()
        };
        let hapx = serde_json::json!({"isIncomplete": true, "items": [
            {"label": "DemoItem", "detail": "import", "kind": 9},
            {"label": "DemoViewModel", "insertText": "DemoViewModel"}
        ]});
        let official = serde_json::json!({"isIncomplete": false, "items": [
            {"label": "DemoItem\n", "insertText": "DemoItem", "sortText": "0", "data": {"x": 1}},
            {"label": "DemoViewModel", "insertText": "DemoViewModel", "kind": 7}
        ]});
        let comparison = compare_semantic("textDocument/completion", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Equivalent);
        assert_eq!(comparison.reason, "top20-labels-and-applied-edit");
    }

    #[test]
    fn completion_text_edit_and_insert_text_mix_stays_unknown_without_a_document() {
        let context = crate::diff::SemanticContext {
            request_position: Some(crate::answers::Position {
                line: 1,
                character: 2,
            }),
            ..crate::diff::SemanticContext::minimal()
        };
        let hapx = serde_json::json!({"items": [{"label": "Abc", "textEdit": {
            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}},
            "newText": "Abc"
        }}]});
        let official = serde_json::json!({"items": [{"label": "Abc", "insertText": "Abc"}]});
        let comparison = compare_semantic("textDocument/completion", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Unknown);
        assert_eq!(comparison.reason, "edit-form-differs");
    }

    #[test]
    fn a_diagnostic_message_difference_is_substantive() {
        let context = crate::diff::SemanticContext::minimal();
        let hapx = serde_json::json!({"kind": "full", "items": [{
            "code": 6133, "source": "tsCheck", "severity": 2,
            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 5}},
            "message": "'a' is declared but never read."
        }]});
        let official = serde_json::json!({"kind": "full", "items": [{
            "code": 6133, "source": "tsCheck", "severity": 2,
            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 5}},
            "message": "'b' is declared but never read."
        }]});
        assert_eq!(
            compare_semantic("textDocument/diagnostic", &hapx, &official, &context).class,
            SemanticClass::Substantive
        );
    }

    #[test]
    fn symbol_kind_differences_on_shared_keys_are_representational() {
        let context = crate::diff::SemanticContext {
            project_root: Some("/workspace/project"),
            request_file: Some("a.ets"),
            ..crate::diff::SemanticContext::minimal()
        };
        let hapx = serde_json::json!([{"name": "DemoPage", "kind": 5, "range": {"start": {"line": 3, "character": 0}, "end": {"line": 9, "character": 1}}, "selectionRange": {"start": {"line": 3, "character": 14}, "end": {"line": 3, "character": 19}}}]);
        let official = serde_json::json!([{"name": "DemoPage", "kind": 23, "location": {"uri": "file:///workspace/project/a.ets", "range": {"start": {"line": 3, "character": 14}, "end": {"line": 3, "character": 19}}}}]);
        let comparison =
            compare_semantic("textDocument/documentSymbol", &hapx, &official, &context);
        assert_eq!(comparison.class, SemanticClass::Representational);
        assert_eq!(comparison.reason, "symbol-metadata");
        assert_eq!(comparison.detail["kindDiffers"], serde_json::json!(1));
    }

    #[test]
    fn empty_workspace_query_records_the_policy_difference() {
        let context = crate::diff::SemanticContext {
            query: Some(""),
            ..crate::diff::SemanticContext::minimal()
        };
        let hapx = serde_json::json!([{"name": "a", "kind": 12, "location": {"uri": "file:///workspace/project/a.ets", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}}]);
        let comparison =
            compare_semantic("workspace/symbol", &hapx, &serde_json::json!([]), &context);
        assert_eq!(comparison.class, SemanticClass::Substantive);
        assert_eq!(comparison.reason, "empty-query-policy");
        assert_eq!(comparison.hapx_only, 1);
        assert_eq!(comparison.detail["hapxEntries"], serde_json::json!(1));

        let empty = serde_json::json!([]);
        let comparison = compare_semantic("workspace/symbol", &empty, &empty, &context);
        assert_eq!(comparison.class, SemanticClass::Equivalent);
    }

    #[test]
    fn empty_code_action_context_is_unknown_not_equivalent() {
        let context = crate::diff::SemanticContext::minimal();
        let comparison = compare_semantic(
            "textDocument/codeAction",
            &serde_json::json!([]),
            &serde_json::json!([]),
            &context,
        );
        assert_eq!(comparison.class, SemanticClass::Unknown);
        assert_eq!(comparison.reason, "no-positive-context");
    }

    #[test]
    fn non_empty_code_actions_are_compared_by_the_applied_text() {
        let context = crate::diff::SemanticContext {
            project_root: Some("/workspace/project"),
            request_file: Some("a.ets"),
            request_position: Some(crate::answers::Position {
                line: 2,
                character: 4,
            }),
            hapx_document: Some("import x from 'y';\n\nconst a = 1;\n"),
            official_document: Some("import x from 'y';\n\nconst a = 1;\n"),
            ..crate::diff::SemanticContext::minimal()
        };
        let action = serde_json::json!([{
            "title": "Remove unused import",
            "kind": "quickfix",
            "edit": {"changes": {"file:///workspace/project/a.ets": [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
                "newText": ""
            }]}}
        }]);
        let comparison = compare_semantic("textDocument/codeAction", &action, &action, &context);
        assert_eq!(comparison.class, SemanticClass::Equivalent);
        assert_eq!(comparison.reason, "same-actions");
        let changed = serde_json::json!([{
            "title": "Remove unused import",
            "kind": "quickfix",
            "edit": {"changes": {"file:///workspace/project/a.ets": [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 6}},
                "newText": ""
            }]}}
        }]);
        assert_eq!(
            compare_semantic("textDocument/codeAction", &action, &changed, &context).class,
            SemanticClass::Substantive
        );
    }
}
