//! Config `$type:name` resource references.
//!
//! A configuration value such as `"$string:app_name"` names the same
//! [`ResourceId`](super::model::ResourceId) that an ETS
//! `$r('app.string.app_name')` call does. This module reads those references
//! from the tolerant CST — the only place the decoded value's source bytes are
//! still known — completes their type and name segments
//! ([`config_reference_completion`]) and checks them against a
//! [`ResourceVisibility`], the same dependency-merged answer the ETS `$r`
//! queries read, so the config file and the ETS file can never disagree about
//! what a module sees.
//!
//! # Completeness
//!
//! [`config_diagnostics`] returns **only** real reference diagnostics: it never
//! fabricates an "answer is incomplete" diagnostic, and it suppresses
//! `resource-missing` while the merged visibility is not complete — an
//! incomplete index, an unobserved dependency, a cycle or an exhausted
//! dependency budget can each make a present resource look absent. The
//! visibility's own [`completeness`](ResourceVisibility::completeness) is the
//! honest signal for that state and channel C surfaces it separately.

use crate::config_lang::syntax::{DecodedString, StringToken};
use crate::config_lang::{ConfigDiagnostic, ConfigDocument, ConfigRole, DiagnosticSeverity};
use crate::text::{TextPosition, TextRange};

use super::model::{
    RCompletionItem, RCompletionOutcome, ResourceId, ResourceKind, ResourceLimits,
    parse_config_reference,
};
use super::query::{completeness_degraded, escape_segment};
use super::visibility::ResourceVisibility;

/// One `$type:name` reference found in a configuration document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigResourceRef {
    pub id: ResourceId,
    /// The exact source byte range of the reference. When the decoded→source
    /// map cannot represent it (the span cuts an escape), this is the whole
    /// string literal and `widened` is true.
    pub range: TextRange,
    /// The decoded reference text, e.g. `$string:app_name`.
    pub value: String,
    /// The whole string literal that contains the reference.
    pub literal: TextRange,
    /// Whether `range` had to be widened to `literal`.
    pub widened: bool,
    /// The exact source byte range of the **name segment** (the text after
    /// the `:`), or `None` when the decoded→source map cannot represent it
    /// (the span cuts an escape). A rename rewrites exactly this range;
    /// `None` means the reference can be listed but not edited.
    pub name_range: Option<TextRange>,
}

/// Every `$type:name` reference in `document`, in source order.
pub fn config_references(document: &ConfigDocument) -> Vec<ConfigResourceRef> {
    let mut references = Vec::new();
    for token in document.cst().strings() {
        let Some(id) = parse_config_reference(&token.decoded.value) else {
            continue;
        };
        let value = token.decoded.value.clone();
        let mapped = token.decoded.source_span(0..value.len());
        // The name segment starts after the first `:` — `parse_config_reference`
        // only accepts `$type:name`, so the separator is present and the type
        // segment cannot contain one.
        let name_range = value
            .find(':')
            .and_then(|colon| token.decoded.source_span(colon + 1..value.len()));
        let widened = mapped.is_none();
        references.push(ConfigResourceRef {
            id,
            range: mapped.unwrap_or(token.full),
            value,
            literal: token.full,
            widened,
            name_range,
        });
    }
    references
}

/// Real reference diagnostics for `document`, checked against `visibility`.
///
/// `role` decides whether this document can carry resource references at all:
/// a `build-profile.json5` or `oh-package.json5` value that happens to look
/// like `$string:x` is not a resource reference, so those roles report nothing.
/// Only element files, the two manifests and profile documents are read.
///
/// `visibility` is the referencing document's dependency-merged answer — the
/// same one the ETS `$r` queries read — so a config value and an `$r` call in
/// one module resolve against exactly the same set: a name a declared
/// dependency declares resolves, and a name only an unreachable module
/// declares stays missing.
pub fn config_diagnostics(
    visibility: &ResourceVisibility,
    document: &ConfigDocument,
    role: ConfigRole,
) -> Vec<ConfigDiagnostic> {
    if !carries_references(role) {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    for reference in config_references(document) {
        if !visibility.variants(&reference.id).is_empty() {
            continue;
        }
        // A present resource could be hiding in the part of the project the
        // merged answer did not reach; "missing" is only a fact over a
        // complete one.
        if !visibility.is_complete() {
            continue;
        }
        diagnostics.push(ConfigDiagnostic::new(
            reference.range,
            DiagnosticSeverity::Error,
            "resource-missing",
            format!("resource {} is not declared", reference.id.display()),
            "resource",
        ));
    }
    diagnostics
}

/// `resource-duplicate` diagnostics for declarations in this exact file.
///
/// The duplicate half is per file: two modules may legally declare the same
/// identity in different scopes, and a query on one file must not publish
/// another file's duplicate. Only real duplicates (two declarations seen) are
/// reported, never a truncation-derived guess.
pub fn config_duplicate_diagnostics(
    visibility: &ResourceVisibility<'_>,
    file: &std::path::Path,
) -> Vec<ConfigDiagnostic> {
    visibility
        .duplicate_declarations()
        .into_iter()
        .filter(|declaration| declaration.file == file)
        .map(|declaration| {
            ConfigDiagnostic::new(
                declaration.name_range,
                DiagnosticSeverity::Error,
                "resource-duplicate",
                format!(
                    "resource {} is declared more than once in the same scope and variant",
                    declaration.id.display()
                ),
                "resource",
            )
        })
        .collect()
}

/// Whether `role` documents can carry `$type:name` resource references.
pub fn carries_references(role: ConfigRole) -> bool {
    matches!(
        role,
        ConfigRole::ElementResource
            | ConfigRole::AppManifest
            | ConfigRole::ModuleManifest
            | ConfigRole::ProfileMainPages
            | ConfigRole::ProfileBackupConfig
            | ConfigRole::FormConfig
            | ConfigRole::ProfilePayload
    )
}

// --------------------------------------------------------------- completion

/// Segment-aware completion inside a `$type:name` reference.
///
/// The two segments are completed the way the ETS `$r` literal's are
/// ([`super::query::r_completion`]): the replacement range covers only the
/// segment being typed — never the `$`, the `:`, the quotes or the surrounding
/// text — and the candidates are the names the **one** merged
/// [`ResourceVisibility`] carries, so completion cannot offer a resource the
/// hover, definition and diagnostics answers would call invisible (or the
/// other way round). Inserted text is escaped for the literal's own quote.
///
/// `None` when `offset` is not inside a string literal this layer reads as a
/// resource reference: a role that cannot carry one ([`carries_references`]), a
/// plain string, or a `$`-literal whose type segment is neither empty nor a
/// prefix of a known [`ResourceKind`] (`$rawfile:icon`, `$sys.string.x`, an
/// amount). The caller keeps its schema answer there, so a position this layer
/// does not own is answered exactly as it was before.
///
/// `Some` means the position **is** a resource reference's segment, even when
/// it has no candidate (a name segment under an unknown-but-prefix-compatible
/// kind, or a project that declares nothing): ownership is a fact about the
/// position, so a short resource answer must not be replaced by the schema's.
pub fn config_reference_completion(
    visibility: &ResourceVisibility,
    document: &ConfigDocument,
    role: ConfigRole,
    offset: TextPosition,
    limits: &ResourceLimits,
) -> Option<RCompletionOutcome> {
    if !carries_references(role) {
        return None;
    }
    for token in document.cst().strings() {
        if !contains(token.full, offset) {
            continue;
        }
        return reference_completion(visibility, &token, offset, limits);
    }
    None
}

/// The completion for `offset`, known to be inside `token`'s literal.
fn reference_completion(
    visibility: &ResourceVisibility,
    token: &StringToken,
    offset: TextPosition,
    limits: &ResourceLimits,
) -> Option<RCompletionOutcome> {
    let value = token.decoded.value.as_str();
    if !value.starts_with('$') {
        return None;
    }
    // Everything between `$` and the first `:` is the type segment; with no
    // colon yet it is the whole rest, because that is where the kind is being
    // typed.
    let colon = value.find(':');
    let type_end = colon.unwrap_or(value.len());
    let type_segment = &value[1..type_end];
    // `$` alone, or a type segment still growing towards a known kind, is a
    // reference in progress. An unknown type is a different spellings family
    // (`$rawfile:`, `$sys.`) this layer must not answer with resource names.
    if !type_segment.is_empty()
        && !ResourceKind::ALL
            .iter()
            .any(|kind| kind.name().starts_with(type_segment))
    {
        return None;
    }
    let caret = decoded_offset(&token.decoded, token.content, offset);
    let (segment, prefix) = if caret <= type_end {
        let bound = caret.clamp(1, type_end);
        (1..type_end, &value[1..bound])
    } else {
        let start = colon.map_or(type_end, |index| index + 1);
        let bound = caret.clamp(start, value.len());
        (start..value.len(), &value[start..bound])
    };
    let mut items: Vec<RCompletionItem> = if caret <= type_end {
        ResourceKind::ALL
            .iter()
            .filter(|kind| kind.name().starts_with(prefix))
            .map(|kind| RCompletionItem {
                label: kind.name().to_string(),
                kind: Some(*kind),
                detail: Some("resource kind".to_string()),
                insert_text: kind.name().to_string(),
            })
            .collect()
    } else {
        match ResourceKind::from_element_key(&value[1..type_end]) {
            Some(kind) => visibility
                .names_of(kind)
                .into_iter()
                .filter(|(name, _)| name.starts_with(prefix))
                .map(|(name, count)| RCompletionItem {
                    label: name.clone(),
                    kind: Some(kind),
                    detail: Some(format!(
                        "{count} declaration{}",
                        if count == 1 { "" } else { "s" }
                    )),
                    insert_text: escape_segment(&name, token.quote),
                })
                .collect(),
            None => Vec::new(),
        }
    };
    let Some(replace) = segment_span(token, segment) else {
        return Some(RCompletionOutcome {
            items: Vec::new(),
            replace: TextRange::empty(offset),
            is_incomplete: true,
            degraded: vec!["cannot map the typed segment back to source".to_string()],
        });
    };
    let mut degraded = completeness_degraded(visibility.completeness());
    let mut is_incomplete = !visibility.is_complete();
    if items.len() > limits.max_completions {
        items.truncate(limits.max_completions);
        is_incomplete = true;
        degraded.push(format!(
            "stopped at the {} completion budget",
            limits.max_completions
        ));
    }
    Some(RCompletionOutcome {
        items,
        replace,
        is_incomplete,
        degraded,
    })
}

/// Whether `offset` sits inside `range` (both ends are caret positions).
fn contains(range: TextRange, offset: TextPosition) -> bool {
    range.start() <= offset && offset <= range.end()
}

/// The decoded value's offset the source caret `offset` maps to.
///
/// The inverse of [`DecodedString::source_span`]: a byte inside a literal run
/// maps by offset arithmetic, and a caret anywhere inside an escape spelling
/// maps to the start of that spelling's decoded run, because half an escape has
/// no decoded offset of its own.
fn decoded_offset(decoded: &DecodedString, content: TextRange, offset: TextPosition) -> usize {
    if offset <= content.start() {
        return 0;
    }
    let relative = offset - content.start();
    for segment in &decoded.segments {
        let start = segment.source.start() - content.start();
        let end = segment.source.end() - content.start();
        if start <= relative && relative <= end {
            return if segment.literal {
                segment.decoded.start + usize::from(relative - start)
            } else {
                segment.decoded.start
            };
        }
    }
    decoded.value.len()
}

/// The source range of a decoded segment.
///
/// A non-empty segment is [`DecodedString::source_span`]'s answer. An **empty**
/// one — the caret between two segments, or a segment not typed yet — is a
/// zero-width insertion point, which `source_span` cannot express: it answers
/// [`DecodedString::source_at`]'s one-byte range (or its whole escape), and
/// an edit that replaced that byte would eat the `:` the caret sits on. The
/// point is the start of that range, or the literal's content end for the
/// end-of-value position that no segment covers.
fn segment_span(token: &StringToken, decoded: std::ops::Range<usize>) -> Option<TextRange> {
    if decoded.is_empty() {
        if decoded.start >= token.decoded.value.len() {
            return Some(TextRange::empty(token.content.end()));
        }
        let at = token.decoded.source_at(decoded.start)?;
        return Some(TextRange::empty(at.start()));
    }
    token.decoded.source_span(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::ConfigDialect;
    use crate::resources::ResourceInputs;
    use crate::resources::index::{ResourceIndex, build_index};
    use crate::resources::model::{
        ResourceDependencyKind, ResourceLimits, ResourceRoot, ResourceScope,
    };
    use crate::resources::visibility::{ResourceDependencies, ResourceDependency};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn document(text: &str) -> ConfigDocument {
        ConfigDocument::parse(text, ConfigDialect::Json5)
    }

    fn index_with(files: &[(&str, &str)]) -> ResourceIndex {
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

    /// The merged answer for `module` over an **undeclared** graph: the module
    /// plus `AppScope`, the same set the pre-dependency rule answered with.
    fn visibility<'a>(index: &'a ResourceIndex, module: Option<&str>) -> ResourceVisibility<'a> {
        ResourceVisibility::new(
            index,
            &ResourceDependencies::default(),
            module,
            &ResourceLimits::default(),
        )
    }

    #[test]
    fn references_are_read_with_exact_ranges() {
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:b\" } ] }";
        let references = config_references(&document(text));
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].id.display(), "app.string.b");
        assert_eq!(&text[references[0].range], "$string:b");
        assert!(!references[0].widened);
    }

    #[test]
    fn a_present_target_reports_nothing() {
        let index = index_with(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"b\", \"value\": \"v\" } ] }",
        )]);
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:b\" } ] }";
        assert!(
            config_diagnostics(
                &visibility(&index, Some("entry")),
                &document(text),
                ConfigRole::ElementResource,
            )
            .is_empty()
        );
    }

    #[test]
    fn a_missing_target_reports_the_exact_range() {
        let index = index_with(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"b\", \"value\": \"v\" } ] }",
        )]);
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:gone\" } ] }";
        let diagnostics = config_diagnostics(
            &visibility(&index, Some("entry")),
            &document(text),
            ConfigRole::ElementResource,
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "resource-missing");
        assert_eq!(&text[diagnostics[0].range], "$string:gone");
    }

    #[test]
    fn an_incomplete_index_does_not_report_missing() {
        let inputs = ResourceInputs {
            roots: vec![ResourceRoot {
                dir: PathBuf::from("missing"),
                scope: ResourceScope::AppScope,
            }],
            ..ResourceInputs::default()
        };
        let index = build_index(&inputs, &ResourceLimits::default());
        assert!(!index.completeness().is_complete());
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:gone\" } ] }";
        assert!(
            config_diagnostics(
                &visibility(&index, Some("entry")),
                &document(text),
                ConfigRole::ElementResource,
            )
            .is_empty()
        );
    }

    #[test]
    fn a_build_profile_role_is_not_read_for_references() {
        let index = index_with(&[]);
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:gone\" } ] }";
        assert!(
            config_diagnostics(
                &visibility(&index, Some("entry")),
                &document(text),
                ConfigRole::ProjectBuildProfile,
            )
            .is_empty()
        );
    }

    #[test]
    fn a_form_config_still_reports_and_completes_its_resource_references() {
        let index = index_with(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"app_name\", \"value\": \"v\" } ] }",
        )]);
        let visibility = visibility(&index, Some("entry"));
        let text = "{ \"forms\": [ { \"displayName\": \"$string:app_name\" } ] }";
        assert!(
            config_diagnostics(&visibility, &document(text), ConfigRole::FormConfig).is_empty(),
            "a declared form label resolves"
        );
        let missing = "{ \"forms\": [ { \"displayName\": \"$string:gone\" } ] }";
        let diagnostics =
            config_diagnostics(&visibility, &document(missing), ConfigRole::FormConfig);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, "resource-missing");
        assert_eq!(&missing[diagnostics[0].range], "$string:gone");

        let start = text.find("$string:app_name").expect("the reference");
        let outcome = config_reference_completion(
            &visibility,
            &document(text),
            ConfigRole::FormConfig,
            TextPosition::new(u32::try_from(start + 16).expect("a small fixture offset")),
            &ResourceLimits::default(),
        )
        .expect("the name segment is inside a form-config reference");
        assert_eq!(outcome_labels(&outcome), vec!["app_name"]);
    }

    #[test]
    fn a_qualifier_only_name_is_not_missing() {
        let index = index_with(&[(
            "r/en_US/element/string.json",
            "{ \"string\": [ { \"name\": \"b\", \"value\": \"v\" } ] }",
        )]);
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:b\" } ] }";
        assert!(
            config_diagnostics(
                &visibility(&index, Some("entry")),
                &document(text),
                ConfigRole::ElementResource,
            )
            .is_empty()
        );
    }

    /// Two module roots plus an `AppScope` root, so cross-module visibility is
    /// testable with an explicit dependency map.
    fn three_scope_index() -> ResourceIndex {
        let files = [
            (
                PathBuf::from("entry/base/element/string.json"),
                Arc::from("{ \"string\": [ { \"name\": \"entry_only\", \"value\": \"v\" } ] }"),
            ),
            (
                PathBuf::from("share/base/element/string.json"),
                Arc::from("{ \"string\": [ { \"name\": \"share_only\", \"value\": \"v\" } ] }"),
            ),
            (
                PathBuf::from("app/base/element/string.json"),
                Arc::from("{ \"string\": [ { \"name\": \"scope_only\", \"value\": \"v\" } ] }"),
            ),
        ];
        let inputs = ResourceInputs {
            roots: vec![
                ResourceRoot {
                    dir: PathBuf::from("entry"),
                    scope: ResourceScope::Module("entry".to_string()),
                },
                ResourceRoot {
                    dir: PathBuf::from("share"),
                    scope: ResourceScope::Module("share".to_string()),
                },
                ResourceRoot {
                    dir: PathBuf::from("app"),
                    scope: ResourceScope::AppScope,
                },
            ],
            files: files.into_iter().collect(),
            directories: BTreeSet::from([
                PathBuf::from("entry/base/element"),
                PathBuf::from("share/base/element"),
                PathBuf::from("app/base/element"),
            ]),
            degraded: Vec::new(),
            sys: None,
        };
        build_index(&inputs, &ResourceLimits::default())
    }

    #[test]
    fn a_name_only_an_unreachable_module_declares_is_missing() {
        let index = three_scope_index();
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:share_only\" } ] }";
        // From `entry` with no declared graph, `share`'s declaration is
        // invisible: a query never resolves into a scope the graph does not
        // reach, so the reference fails closed.
        let diagnostics = config_diagnostics(
            &visibility(&index, Some("entry")),
            &document(text),
            ConfigRole::ElementResource,
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "resource-missing");
        // From `share` it resolves.
        assert!(
            config_diagnostics(
                &visibility(&index, Some("share")),
                &document(text),
                ConfigRole::ElementResource,
            )
            .is_empty()
        );
        // With no module context only `AppScope` is visible, so it is missing.
        assert_eq!(
            config_diagnostics(
                &visibility(&index, None),
                &document(text),
                ConfigRole::ElementResource,
            )
            .len(),
            1
        );
        // An `AppScope` declaration is visible from every module.
        let scope_text =
            "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:scope_only\" } ] }";
        assert!(
            config_diagnostics(
                &visibility(&index, Some("entry")),
                &document(scope_text),
                ConfigRole::ElementResource,
            )
            .is_empty()
        );
    }

    /// The declared graph is what makes a sibling's resource visible: with an
    /// edge from `entry` to `share`, the same reference resolves and the
    /// answer stays complete.
    #[test]
    fn a_declared_dependency_resolves_the_reference() {
        let index = three_scope_index();
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Module,
                name: "share".to_string(),
                resource_root: Some(PathBuf::from("share")),
            }],
        );
        let visibility = ResourceVisibility::new(
            &index,
            &ResourceDependencies::from_map(by_module),
            Some("entry"),
            &ResourceLimits::default(),
        );
        assert!(visibility.is_complete());
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:share_only\" } ] }";
        assert!(
            config_diagnostics(&visibility, &document(text), ConfigRole::ElementResource)
                .is_empty()
        );
    }

    /// An unobserved declared dependency degrades the answer instead of
    /// inventing a missing: nothing in the merged set proved the target absent,
    /// so no `resource-missing` may be claimed.
    #[test]
    fn an_unobserved_dependency_suppresses_missing_rather_than_faking_it() {
        let index = three_scope_index();
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Package,
                name: "not-installed".to_string(),
                resource_root: None,
            }],
        );
        let visibility = ResourceVisibility::new(
            &index,
            &ResourceDependencies::from_map(by_module),
            Some("entry"),
            &ResourceLimits::default(),
        );
        assert!(!visibility.is_complete());
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"$string:share_only\" } ] }";
        assert!(
            config_diagnostics(&visibility, &document(text), ConfigRole::ElementResource)
                .is_empty()
        );
    }

    /// The completion for `text` at byte `offset`, as the element role's.
    fn complete(
        visibility: &ResourceVisibility,
        text: &str,
        offset: usize,
        limits: &ResourceLimits,
    ) -> Option<RCompletionOutcome> {
        config_reference_completion(
            visibility,
            &document(text),
            ConfigRole::ElementResource,
            TextPosition::new(u32::try_from(offset).expect("a small fixture offset")),
            limits,
        )
    }

    /// The slice of `text` an outcome's replacement range covers.
    fn replaced<'a>(text: &'a str, outcome: &RCompletionOutcome) -> &'a str {
        &text[usize::from(outcome.replace.start())..usize::from(outcome.replace.end())]
    }

    fn outcome_labels(outcome: &RCompletionOutcome) -> Vec<&str> {
        outcome
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect()
    }

    #[test]
    fn the_segment_under_the_caret_is_the_one_replaced() {
        let index = index_with(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"app_name\", \"value\": \"v\" } ] }",
        )]);
        let visibility = visibility(&index, Some("entry"));
        let text = "{ \"string\": [ { \"name\": \"x\", \"value\": \"$string:app_name\" } ] }";
        let start = text.find("$string:app_name").expect("the reference");

        // Inside the type segment the types are offered and only that segment is
        // replaced, so the `$`, the `:` and the name survive the edit.
        for caret in [1, 4, 7] {
            let outcome = complete(&visibility, text, start + caret, &ResourceLimits::default())
                .unwrap_or_else(|| panic!("caret {caret} is inside the reference"));
            assert!(
                outcome_labels(&outcome).contains(&"string"),
                "caret {caret}: {:?}",
                outcome_labels(&outcome)
            );
            assert_eq!(replaced(text, &outcome), "string", "caret {caret}");
            assert!(!outcome.is_incomplete);
        }

        // Inside the name segment the visible names are offered, and only that
        // segment is replaced.
        let outcome = complete(&visibility, text, start + 16, &ResourceLimits::default())
            .expect("the name's end is inside the reference");
        assert_eq!(outcome_labels(&outcome), vec!["app_name"]);
        assert_eq!(replaced(text, &outcome), "app_name");
        assert_eq!(outcome.items[0].insert_text, "app_name");

        // The `$` itself is a candidate position: the kind set is inserted after
        // it, never over it.
        let outcome = complete(&visibility, text, start, &ResourceLimits::default())
            .expect("the `$` is inside the reference");
        assert!(outcome_labels(&outcome).contains(&"string"));
        assert_eq!(replaced(text, &outcome), "string");

        // A `$`-literal whose type segment is not a known kind is not a resource
        // reference: the position is not claimed.
        let other = "{ \"string\": [ { \"name\": \"x\", \"value\": \"$rawfile:icon\" } ] }";
        let rawfile = other.find("$rawfile:icon").expect("the rawfile value") + 12;
        assert!(complete(&visibility, other, rawfile, &ResourceLimits::default()).is_none());
        // Nor is a plain string value.
        let plain = text.find("\"x\"").expect("the plain value") + 1;
        assert!(complete(&visibility, text, plain, &ResourceLimits::default()).is_none());
    }

    #[test]
    fn the_completion_budget_is_observable() {
        let index = index_with(&[(
            "r/base/element/string.json",
            "{ \"string\": [ { \"name\": \"a\", \"value\": \"v\" }, \
               { \"name\": \"b\", \"value\": \"v\" } ] }",
        )]);
        let visibility = visibility(&index, Some("entry"));
        let text = "{ \"string\": [ { \"name\": \"x\", \"value\": \"$string:\" } ] }";
        let caret = text.find("$string:").expect("the reference") + 8;

        let whole = complete(&visibility, text, caret, &ResourceLimits::default())
            .expect("the reference is completed");
        assert_eq!(outcome_labels(&whole), vec!["a", "b"]);
        assert!(!whole.is_incomplete);

        let limits = ResourceLimits {
            max_completions: 1,
            ..ResourceLimits::default()
        };
        let truncated =
            complete(&visibility, text, caret, &limits).expect("the reference is completed");
        assert_eq!(outcome_labels(&truncated), vec!["a"]);
        assert!(
            truncated.is_incomplete,
            "a capped list says so instead of looking whole"
        );
        assert!(
            truncated
                .degraded
                .iter()
                .any(|reason| reason.contains("completion budget")),
            "{:?}",
            truncated.degraded
        );
    }

    #[test]
    fn an_unobserved_dependency_marks_the_completion_incomplete() {
        let index = three_scope_index();
        let mut by_module = BTreeMap::new();
        by_module.insert(
            "entry".to_string(),
            vec![ResourceDependency {
                kind: ResourceDependencyKind::Package,
                name: "not-installed".to_string(),
                resource_root: None,
            }],
        );
        let visibility = ResourceVisibility::new(
            &index,
            &ResourceDependencies::from_map(by_module),
            Some("entry"),
            &ResourceLimits::default(),
        );
        let text = "{ \"string\": [ { \"name\": \"x\", \"value\": \"$string:\" } ] }";
        let caret = text.find("$string:").expect("the reference") + 8;
        let outcome = complete(&visibility, text, caret, &ResourceLimits::default())
            .expect("the reference is completed");
        assert_eq!(
            outcome_labels(&outcome),
            vec!["entry_only", "scope_only"],
            "the observed scopes still answer"
        );
        assert!(
            outcome.is_incomplete,
            "the unobserved dependency is observable: {:?}",
            outcome.degraded
        );
    }
}
