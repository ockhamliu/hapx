//! The hapx half of the configuration-validator differential.
//!
//! This module is the *only* place that turns hapx's own answers into the
//! normalized vocabulary the vendor oracle records, so the differential compares
//! one mapping against one vocabulary instead of re-deriving it at every call
//! site. It owns three things:
//!
//! * the diagnostic-code vocabulary the evaluator can emit, so a keyword can be
//!   checked against what hapx actually answers with;
//! * the vendor-keyword ↔ hapx-code map, keyword-first, never message-first;
//! * the projection of a [`ConfigDiagnostic`](crate::config_lang::ConfigDiagnostic)
//!   onto a vendor-style normalized instance path, using the same
//!   [`Cst::path_of`] walk the query paths use.
//!
//! The contract compares keyword, normalized instance path, missing property,
//! severity and range — never the vendor's English wording. A keyword hapx has
//! no code for is reported as `None` rather than folded into a neighbouring
//! code, and the differential archives it as unrepresented.
//!
//! # What this module does not do
//!
//! It does not patch, wrap or re-implement the vendor validator, and it never
//! writes to the DevEco installation. The vendor side stays in
//! `tests/reference/syntax/config_validator_oracle.js`, which drives the distribution's
//! own `ValidatorStore.addValidator`.
//!
//! # The measurement
//!
//! The comparison itself lives in the sibling module [`super::differential_measure`],
//! which owns [`super::differential_measure::measure`] (pure: manifest, baseline
//! and an already-loaded registry in, the differential out) and
//! [`super::differential_measure::known_divergences`]. The
//! two halves are separate so the vocabulary and the comparison can be reviewed
//! against each other without wading through the classification loop.

use serde_json::{Value, json};

use crate::config_lang::ConfigRole;
use crate::config_lang::syntax::ConfigDocument;
use crate::config_lang::{ConfigDiagnostic, DiagnosticSeverity};

/// The diagnostic codes the schema evaluator can emit.
///
/// The differential asserts that every vendor keyword maps to one of these or
/// is explicitly archived as unrepresented, so a code can never silently claim
/// to cover a keyword it does not evaluate.
pub fn diagnostic_codes() -> &'static [&'static str] {
    &[
        "schema-additional-items",
        "schema-additional-property",
        "schema-any-of",
        "schema-const",
        "schema-contains",
        "schema-dependency",
        "schema-deprecated",
        "schema-enum",
        "schema-false",
        "schema-max-items",
        "schema-max-length",
        "schema-max-properties",
        "schema-maximum",
        "schema-min-items",
        "schema-min-length",
        "schema-min-properties",
        "schema-minimum",
        "schema-multiple-of",
        "schema-not",
        "schema-one-of",
        "schema-pattern",
        "schema-required",
        "schema-type",
        "schema-unique-items",
    ]
}

/// The vendor keyword a hapx schema diagnostic code answers for.
///
/// `None` means the code has no vendor counterpart — a hapx-specific code
/// (`schema-budget`, `schema-depth`, `schema-deprecated`) or a code that answers
/// a keyword the vendor's ajv never emits for these schemas. The lookup reads the
/// same [`keyword_table`] the forward direction does, so the two can never drift
/// into a keyword that is reachable one way only.
pub fn hapx_keyword_for(code: &str) -> Option<&'static str> {
    keyword_table()
        .iter()
        .find(|(_, mapped)| *mapped == code)
        .map(|(vendor, _)| *vendor)
}

/// The full vendor-keyword ↔ hapx-code table, in the order it is documented.
///
/// A keyword is listed here only when hapx has a **code that actually appears in
/// the evaluator's emitted vocabulary**. Three vendor keywords are deliberately
/// absent — `propertyNames`, `exclusiveMinimum` and `exclusiveMaximum` — because
/// hapx has no code for them (it answers an undeclared member with `schema-enum`
/// on the member itself, and does not evaluate the two exclusive bounds as a
/// separate diagnostic). Mapping any of them would invent a code the evaluator
/// never emits; the differential records them as unrepresented and archives the
/// divergence instead.
fn keyword_table() -> &'static [(&'static str, &'static str)] {
    &[
        ("required", "schema-required"),
        ("type", "schema-type"),
        ("enum", "schema-enum"),
        ("const", "schema-const"),
        ("minimum", "schema-minimum"),
        ("maximum", "schema-maximum"),
        ("multipleOf", "schema-multiple-of"),
        ("minLength", "schema-min-length"),
        ("maxLength", "schema-max-length"),
        ("minItems", "schema-min-items"),
        ("maxItems", "schema-max-items"),
        ("uniqueItems", "schema-unique-items"),
        ("minProperties", "schema-min-properties"),
        ("maxProperties", "schema-max-properties"),
        ("pattern", "schema-pattern"),
        ("additionalProperties", "schema-additional-property"),
        ("additionalItems", "schema-additional-items"),
        ("anyOf", "schema-any-of"),
        ("oneOf", "schema-one-of"),
        ("not", "schema-not"),
        ("contains", "schema-contains"),
        ("dependencies", "schema-dependency"),
        ("false", "schema-false"),
    ]
}

/// The hapx code that answers a vendor keyword, or `None`.
///
/// `None` is a real answer: the vendor keyword is recorded as *unrepresented*
/// by hapx, which the differential archives instead of mapping to the nearest
/// code. The ajv wrapper keywords (`if`), the schema-meta keywords (`$ref`,
/// `$defs`, ...) and the vendor's unconditional `propertyNames` enumeration are
/// all in this set by design.
pub fn keyword_to_hapx_code(keyword: &str) -> Option<&'static str> {
    keyword_table()
        .iter()
        .find(|(vendor, _)| *vendor == keyword)
        .map(|(_, code)| *code)
}

/// Un-escape a JSON Pointer reference token, the way RFC 6901 spells it.
///
/// ajv's `instancePath` is a JSON Pointer, so a member name containing `/` is
/// escaped as `~1` and a `~` as `~0`. Comparing an escaped pointer with the
/// document's own member name would manufacture a difference out of a spelling
/// convention, so the differential decodes it before comparing.
pub fn unescape_pointer_token(token: &str) -> String {
    if !token.contains('~') {
        return token.to_string();
    }
    let mut decoded = String::with_capacity(token.len());
    let mut characters = token.chars();
    while let Some(character) = characters.next() {
        if character != '~' {
            decoded.push(character);
            continue;
        }
        match characters.next() {
            Some('0') => decoded.push('~'),
            Some('1') => decoded.push('/'),
            Some(other) => {
                decoded.push('~');
                decoded.push(other);
            }
            None => decoded.push('~'),
        }
    }
    decoded
}

/// The role a vendor entry-point row's `hapxRole` names, if hapx claims one.
///
/// `None` is the honest answer for the vendor families hapx does not answer
/// (`validate-config:*`, `hvigor:arkuiXConfig`, the `openharmony` component
/// variants): those rows exist in the entry-point table, and the differential
/// records them as uncovered roles rather than dropping them.
pub fn role_for(hapx_role: &str) -> Option<ConfigRole> {
    Some(match hapx_role {
        "project-build-profile" => ConfigRole::ProjectBuildProfile,
        "module-build-profile" => ConfigRole::ModuleBuildProfile,
        "project-package" => ConfigRole::ProjectPackage,
        "module-package" => ConfigRole::ModulePackage,
        "element-resource" => ConfigRole::ElementResource,
        "app-manifest" => ConfigRole::AppManifest,
        "module-manifest" => ConfigRole::ModuleManifest,
        "profile-main-pages" => ConfigRole::ProfileMainPages,
        "profile-backup-config" => ConfigRole::ProfileBackupConfig,
        "project-hvigor-config" => ConfigRole::ProjectHvigorConfig,
        "project-code-linter" => ConfigRole::ProjectCodeLinter,
        _ => return None,
    })
}

/// Project one hapx diagnostic onto the vendor's normalized vocabulary.
///
/// The instance path is the vendor's dotted form (`targets[0].name`) produced by
/// the same CST walk the query paths use, rendered with the vendor's own
/// spelling — a decimal segment as an array index in brackets, every other
/// segment as a dotted member — so a difference in path means a difference in
/// *what the diagnostic points at*, never a difference in how the two sides
/// spell the same location.
pub fn normalized_hapx_finding(diagnostic: &ConfigDiagnostic, document: &ConfigDocument) -> Value {
    let path = document
        .cst()
        .path_of_node_at(diagnostic.range.start())
        .as_deref()
        .map(render_path)
        .unwrap_or_default();
    json!({
        "keyword": hapx_keyword_for(diagnostic.code),
        "hapxCode": diagnostic.code,
        "path": path,
        "severity": severity_name(diagnostic.severity),
        "message": diagnostic.message,
    })
}

/// Render CST path segments the way the vendor's `addLocationInfo` spells them:
/// a member is a dotted segment, an array index is a bracketed one.
pub fn render_path(segments: &[String]) -> String {
    let mut rendered = String::new();
    for segment in segments {
        if segment.bytes().all(|byte| byte.is_ascii_digit()) && !segment.is_empty() {
            rendered.push('[');
            rendered.push_str(segment);
            rendered.push(']');
        } else if rendered.is_empty() {
            rendered.push_str(segment);
        } else {
            rendered.push('.');
            rendered.push_str(segment);
        }
    }
    rendered
}

/// The severity the vendor spells the same way: `error` for a schema finding.
pub fn severity_name(severity: DiagnosticSeverity) -> &'static str {
    match severity {
        DiagnosticSeverity::Error => "error",
        DiagnosticSeverity::Warning => "warning",
        DiagnosticSeverity::Information => "information",
        DiagnosticSeverity::Hint => "hint",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::ConfigDialect;

    #[test]
    fn every_mapped_code_is_a_real_diagnostic_code() {
        for (keyword, code) in keyword_table() {
            assert!(hapx_keyword_for(code) == Some(*keyword), "{code}");
            assert!(
                diagnostic_codes().contains(code),
                "{code} must be in the published vocabulary"
            );
        }
    }

    #[test]
    fn every_vendor_keyword_the_table_names_is_mapped_exactly_once() {
        let mut seen = Vec::new();
        for (keyword, _) in keyword_table() {
            assert!(
                !seen.contains(keyword),
                "duplicate vendor keyword {keyword}"
            );
            seen.push(keyword);
            assert_eq!(
                keyword_to_hapx_code(keyword),
                Some(
                    keyword_table()
                        .iter()
                        .find(|(name, _)| name == keyword)
                        .expect("the keyword")
                        .1
                )
            );
        }
    }

    /// The wrapper and meta keywords must stay unmapped: mapping them to a
    /// neighbouring code would manufacture agreement.
    #[test]
    fn the_wrapper_and_meta_keywords_are_unrepresented_by_design() {
        for keyword in [
            "if",
            "propertyNames",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "$ref",
            "$defs",
            "definitions",
            "title",
            "description",
            "default",
            "examples",
        ] {
            assert_eq!(keyword_to_hapx_code(keyword), None, "{keyword}");
        }
    }

    /// A keyword hapx has no code for must be *archived*, not quietly mapped.
    /// The evaluator really does not evaluate the two exclusive bounds as a
    /// separate diagnostic, so the differential has to say so.
    #[test]
    fn the_exclusive_bounds_are_unrepresented_because_hapx_has_no_code_for_them() {
        assert!(
            !diagnostic_codes().contains(&"schema-exclusive-minimum"),
            "hapx must not publish a code it does not emit"
        );
        assert!(
            !diagnostic_codes().contains(&"schema-exclusive-maximum"),
            "hapx must not publish a code it does not emit"
        );
        assert_eq!(hapx_keyword_for("schema-exclusive-minimum"), None);
        assert_eq!(hapx_keyword_for("schema-exclusive-maximum"), None);
    }

    /// hapx's own extra codes have no vendor counterpart and must not be
    /// invented into one.
    #[test]
    fn the_hapx_specific_codes_have_no_vendor_keyword() {
        for code in ["schema-budget", "schema-depth", "schema-deprecated"] {
            assert_eq!(hapx_keyword_for(code), None, "{code}");
        }
    }

    #[test]
    fn a_required_finding_points_at_the_object_that_is_missing_the_member() {
        // `targets` is required of `modules.items`, so the finding belongs to
        // the member object — the same node the vendor's `addLocationInfo`
        // resolves to.
        let text = r#"{"app":{},"modules":[{"name":"entry","srcPath":"./entry"}]}"#;
        let document = ConfigDocument::parse(text, ConfigDialect::Json);
        let range = document
            .cst()
            .member_value(
                document
                    .cst()
                    .member(document.cst().root_value().expect("root"), "modules")
                    .expect("modules"),
            )
            .expect("the modules value");
        let diagnostic = ConfigDiagnostic::new(
            document.cst().node_range(range),
            DiagnosticSeverity::Error,
            "schema-required",
            "missing required property `targets`",
            "schema",
        );
        let finding = normalized_hapx_finding(&diagnostic, &document);
        assert_eq!(finding["keyword"], json!("required"));
        assert_eq!(finding["hapxCode"], json!("schema-required"));
        assert_eq!(finding["severity"], json!("error"));
        assert_eq!(finding["path"], json!("modules"));
    }

    #[test]
    fn a_value_keyword_finding_points_at_the_offending_value() {
        let text = r#"{"src":["pages/Index",""]}"#;
        let document = ConfigDocument::parse(text, ConfigDialect::Json);
        let array = document
            .cst()
            .member_value(
                document
                    .cst()
                    .member(document.cst().root_value().expect("root"), "src")
                    .expect("src"),
            )
            .expect("the src value");
        let item = document
            .cst()
            .array_items(array)
            .into_iter()
            .nth(1)
            .expect("item");
        let diagnostic = ConfigDiagnostic::new(
            document.cst().node_range(item),
            DiagnosticSeverity::Error,
            "schema-min-length",
            "must NOT have fewer than 1 characters",
            "schema",
        );
        let finding = normalized_hapx_finding(&diagnostic, &document);
        assert_eq!(finding["keyword"], json!("minLength"));
        assert_eq!(finding["path"], json!("src[1]"));
    }

    /// The path spelling is the vendor's, so a difference in path is a
    /// difference in *what* the diagnostic points at and never a difference in
    /// how the two sides spell the same location.
    #[test]
    fn the_rendered_path_uses_the_vendors_array_index_spelling() {
        assert_eq!(render_path(&[]), "");
        assert_eq!(render_path(&["app".to_string()]), "app");
        assert_eq!(
            render_path(&[
                "app".to_string(),
                "signingConfigs".to_string(),
                "0".to_string(),
                "material".to_string(),
            ]),
            "app.signingConfigs[0].material"
        );
        assert_eq!(
            render_path(&["targets".to_string(), "0".to_string(), "name".to_string()]),
            "targets[0].name"
        );
    }

    /// ajv's `instancePath` is a JSON Pointer, so a member name containing `/`
    /// is escaped. Comparing the escaped form with the document's own member
    /// name would manufacture a difference out of a spelling convention.
    #[test]
    fn a_json_pointer_escape_is_decoded_before_the_path_is_compared() {
        assert_eq!(
            unescape_pointer_token("dependencies.@ohos~1hvigor"),
            "dependencies.@ohos/hvigor"
        );
        assert_eq!(unescape_pointer_token("a~0b"), "a~b");
        assert_eq!(unescape_pointer_token("plain"), "plain");
        assert_eq!(unescape_pointer_token("trailing~"), "trailing~");
    }
}
