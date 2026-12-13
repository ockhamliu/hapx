//! The SARIF 2.1.0 rendering: the format a code-scanning platform consumes.
//!
//! [`render_sarif`] is a pure function of a [`CheckReport`], exactly like the
//! three text formats beside it (`crate::check::render`). Nothing here reads a
//! clock, names an absolute path the user did not type, iterates a hash map or
//! holds state between calls: the same report renders the same bytes every
//! time, which is the property a SARIF consumer needs when it diffs two runs
//! and the one the rest of this module guarantees for `human`/`short`/`json`
//! too.
//!
//! # Nothing is re-derived
//!
//! Every field below is a projection of a value the checker already computed:
//!
//! | SARIF | From |
//! | --- | --- |
//! | `results[]` order | [`CheckReport::diagnostics`], already sorted by path, byte offset, code, message |
//! | `result.level` | [`Severity`], the same value the JSON document calls `severity` |
//! | `result.ruleId` | [`DiagnosticCode::number`], the same value the JSON document calls `code` |
//! | `region.startLine` / `startColumn` | the report's 1-based line and its 1-based **UTF-16** column |
//! | `invocations[].executionSuccessful` | [`CheckReport::is_complete`] |
//! | `invocations[].toolExecutionNotifications[]` | [`incomplete_warnings`] — the same account stderr prints |
//! | `invocations[].toolConfigurationNotifications[]` | [`CheckReport::issues`] — the soft project discovery problems, at their own severity |
//! | `properties.*` | the `arkts-check/1` document's completeness fields, under the same names |
//!
//! Notifications live on the invocation and nowhere else. The `run` object is
//! `additionalProperties: false` in the schema this document declares and has
//! no `notifications` member, so a tool notification written there would be an
//! invalid document; `toolExecutionNotifications` carries the incompleteness
//! reasons and `toolConfigurationNotifications` the soft project issues, the
//! two invocation members the specification provides for exactly those facts.
//!
//! Rule descriptors are derived from the codes the report actually carries
//! (see [`rules_of`]), so the renderer has no rule catalogue to fall out of
//! step with the kernel: a code the report does not contain produces no
//! descriptor, and a descriptor exists for every code it does.
//!
//! # Deliberate omissions
//!
//! Three SARIF fields are **not** emitted, because emitting them would mean
//! claiming something this checker does not know:
//!
//! * **`region.endLine` / `endColumn`.** A [`CheckDiagnostic`] anchors a
//!   diagnostic on its **start**; the kernel's end offset never reaches the
//!   report, and turning it into a column would need the file text this pure
//!   renderer does not have. A start-only region is valid SARIF and states
//!   exactly what the report knows.
//! * **`reportingDescriptor.defaultConfiguration.level`.** Severity in this
//!   checker is a property of an *occurrence*, not of a code, so there is no
//!   per-rule default to report. `results[].level` carries the real level of
//!   every occurrence.
//! * **`tool.driver.informationUri` and `reportingDescriptor.helpUri`.** The
//!   repository publishes no canonical web URL for the tool, and an
//!   unverifiable link in every uploaded record is worse than none. `$schema`
//!   carries the specification's identity instead.
//!
//! # Relative URIs
//!
//! `artifactLocation.uri` is a **relative** reference, percent-encoded per
//! RFC 3986 by [`relative_path_to_uri`] and written in the project's own
//! coordinate space — the root the checker was pointed at. The document emits
//! neither `uriBaseId` nor `run.originalUriBaseIds`, so it asserts no base for
//! the consumer: SARIF 2.1.0 §3.4.4 says a top-level relative artifact `uri`
//! *should* carry a `uriBaseId`, and without one the specification leaves
//! resolution to the consumer's own rule (GitHub code scanning, for instance,
//! resolves it against the analysed repository root). That is the deliberate
//! trade here: a `file://` URI would leak the absolute path the user never
//! typed and make one report render differently on two machines, while every
//! `uri` this renderer emits stays in one consistent project-relative space.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::analysis::diagnostics::{DiagnosticCode, Severity};
use crate::check::cli::incomplete_warnings;
use crate::check::render::{api_gate_name, profile_name, severity_name};
use crate::check::session::{CheckDiagnostic, CheckIssue, CheckReport};
use crate::project::model::ProjectSeverity;
use crate::text::relative_path_to_uri;

/// The SARIF version every document declares (`version`).
pub const SARIF_VERSION: &str = "2.1.0";

/// The `$schema` every document carries: the OASIS-published SARIF 2.1.0
/// JSON Schema, which is the `$id` of the specification's own schema file.
pub const SARIF_SCHEMA: &str =
    "https://docs.oasis-open.org/sarif/sarif/v2.1.0/errata01/os/schemas/sarif-schema-2.1.0.json";

/// The `tool.driver.name` of every document.
///
/// The checker is a single tool behind every entry point — `arkts_check`,
/// `hapx check` — and the report is the same document either way, so one name
/// identifies it.
const TOOL_NAME: &str = "arkts_check";

/// The `tool.driver.version`: the analysis core that produced this build's
/// report.
///
/// A compile-time constant, so it is not per-run state; a release that bumps
/// it changes the bytes on purpose, because the tool version is part of what a
/// stored record says about the run that produced it.
const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Render the report as a SARIF 2.1.0 log.
///
/// An empty string means "nothing to report", the contract the other formats
/// share: a complete run with no diagnostics prints nothing in any format. An
/// **incomplete** run with zero diagnostics still prints its log — with
/// `results: []` and `executionSuccessful: false` — so a code-scanning
/// consumer is never handed an empty, successful-looking log for a run that
/// did not examine everything.
pub fn render_sarif(report: &CheckReport) -> String {
    if report.diagnostics().is_empty() && report.is_complete() {
        return String::new();
    }
    let rules = rules_of(report);
    let index_of = rule_index(&rules);
    let document = SarifLog {
        schema: SARIF_SCHEMA,
        version: SARIF_VERSION,
        runs: vec![SarifRun {
            tool: SarifTool {
                driver: SarifToolComponent {
                    name: TOOL_NAME,
                    version: TOOL_VERSION,
                    rules,
                },
            },
            // The unit of every `startColumn` below, declared rather than
            // assumed: SARIF defaults to code points, and these are UTF-16
            // code units, the unit an LSP position uses.
            column_kind: "utf16CodeUnits",
            invocations: vec![SarifInvocation {
                // The fail-closed term. `is_complete` is the one the exit code
                // follows, so a truncated load, an unreadable target, a
                // degraded watcher, a cancellation or an unrunnable API-gated
                // rule is never presented here as a successful analysis.
                execution_successful: report.is_complete(),
                tool_execution_notifications: notifications(incomplete_warnings(report), "error"),
                // The other half of the same channel: `run` has no
                // notification member at all (see the module docs), so the
                // soft project issues travel here, where the specification
                // puts tool configuration and environment notifications.
                tool_configuration_notifications: project_issue_notifications(report.issues()),
            }],
            results: report
                .diagnostics()
                .iter()
                .map(|diagnostic| result_of(diagnostic, &index_of))
                .collect(),
            properties: SarifRunProperties {
                profile: profile_name(report.profile()),
                targets: report.targets(),
                checked: report.checked(),
                truncated: report.truncated(),
                load_failures: report.failures(),
                unreadable: report.unreadable().to_vec(),
                api_gate: api_gate_name(report.api_gate()),
                watcher_degraded: report.watcher_degraded(),
                cancelled: report.cancelled(),
                complete: report.is_complete(),
                project_issues: report
                    .issues()
                    .iter()
                    .map(SarifProjectIssue::from)
                    .collect(),
            },
        }],
    };
    let mut out = serde_json::to_string_pretty(&document).expect("the SARIF document serializes");
    out.push('\n');
    out
}

/// The rule descriptors this report needs: one per **distinct** code, in
/// ascending numeric order.
///
/// Deriving the set from the report is what keeps the renderer free of a rule
/// catalogue: there is no second list of rules to keep in step with the kernel,
/// so no rule can be missing and none can be invented. `BTreeMap` on the
/// *number* is the stable order — the code enum's own order is by variant, not
/// by number, and two variants (1127) share one number.
fn rules_of(report: &CheckReport) -> Vec<SarifRule> {
    let mut codes: BTreeMap<u32, DiagnosticCode> = BTreeMap::new();
    for diagnostic in report.diagnostics() {
        codes
            .entry(diagnostic.code_number())
            .or_insert(diagnostic.code);
    }
    codes
        .into_values()
        .map(|code| {
            let name = rule_name(code);
            SarifRule {
                id: code.number().to_string(),
                short_description: SarifMessage {
                    text: read_as_a_sentence(&name),
                },
                name,
            }
        })
        .collect()
}

/// Where each rule's `ruleId` sits in `rules`, so every result can point at its
/// own descriptor.
///
/// The cross-reference is emitted (`result.ruleIndex`) rather than recomputed by
/// the consumer, and it is built from the same vector the descriptors came from,
/// so `rules[result.ruleIndex].id == result.ruleId` holds by construction.
fn rule_index(rules: &[SarifRule]) -> BTreeMap<u32, usize> {
    rules
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            (
                rule.id
                    .parse()
                    .expect("a rule id is the decimal code number"),
                index,
            )
        })
        .collect()
}

/// One result: the diagnostic, its rule, and the position it is anchored on.
fn result_of(diagnostic: &CheckDiagnostic, index_of: &BTreeMap<u32, usize>) -> SarifResult {
    let number = diagnostic.code_number();
    SarifResult {
        rule_id: number.to_string(),
        rule_index: index_of[&number],
        level: level_of(diagnostic.severity),
        message: SarifMessage {
            text: diagnostic.message.clone(),
        },
        locations: vec![SarifLocation {
            physical_location: SarifPhysicalLocation {
                artifact_location: SarifArtifactLocation {
                    uri: relative_path_to_uri(&diagnostic.path),
                },
                region: SarifRegion {
                    start_line: diagnostic.line,
                    start_column: diagnostic.column,
                },
            },
        }],
        properties: SarifResultProperties {
            // The JSON document's spelling of the same fact, kept beside the
            // encoded URI and the coarsened SARIF level so the two documents
            // can be compared item by item without decoding anything.
            path: diagnostic.path.clone(),
            offset: diagnostic.offset,
            severity: severity_name(diagnostic.severity),
            code: number,
        },
    }
}

/// SARIF `level` for a severity.
///
/// SARIF has four levels and this checker has four severities, but they do not
/// pair one to one: `information` and `hint` are both `note`, the level a
/// consumer ranks below `warning`. The lossy pair is why
/// `results[].properties.severity` repeats the exact spelling — a consumer
/// that needs to tell an `information` from a `hint` reads that, not the level.
fn level_of(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Information | Severity::Hint => "note",
    }
}

/// The stable rule name of a diagnostic code.
///
/// This is the code's own identifier, read out of the enum rather than copied
/// into a second table: there is no list of names anywhere that could disagree
/// with the variant it names.
fn rule_name(code: DiagnosticCode) -> String {
    format!("{code:?}")
}

/// A camel-cased rule identifier read as a short description.
///
/// Mechanical on purpose. The repository carries no hand-written rule catalogue,
/// and this renderer must not become the place one starts: a description
/// invented here would be a claim about what a code means, authored next to the
/// consumer instead of next to the rule. Splitting the identifier says the same
/// thing the identifier already says, and cannot drift from it. The cost is
/// visible — an acronym reads as its letters (`ArkUi…` → `Ark ui …`) — and is
/// preferable to prose no one owns.
fn read_as_a_sentence(identifier: &str) -> String {
    let mut words = Vec::new();
    let mut current = String::new();
    let characters: Vec<char> = identifier.chars().collect();
    for (index, character) in characters.iter().enumerate() {
        let previous = index.checked_sub(1).map(|index| characters[index]);
        let next = characters.get(index + 1).copied();
        let starts_word = match (previous, next) {
            // `lower|digit` then `Upper`: `expressionExpected` splits before
            // the `E`.
            (Some(previous), _) if (previous.is_lowercase() || previous.is_numeric()) => {
                character.is_uppercase()
            }
            // `Upper Upper lower`: the run before the last capital is its own
            // acronym (`ArkUi` → `Ark` + `Ui`), so the boundary is before the
            // *last* capital of the run, not the first.
            (Some(previous), Some(next)) if previous.is_uppercase() => {
                character.is_uppercase() && next.is_lowercase()
            }
            _ => false,
        };
        if starts_word && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(*character);
    }
    if !current.is_empty() {
        words.push(current);
    }
    let mut sentence = String::new();
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            sentence.push(' ');
        }
        if index == 0 {
            sentence.push_str(word);
        } else {
            sentence.push_str(&word.to_lowercase());
        }
    }
    sentence
}

/// The notifications for a list of already-written reasons, at one level.
fn notifications(messages: Vec<String>, level: &'static str) -> Vec<SarifNotification> {
    messages
        .into_iter()
        .map(|text| SarifNotification {
            level,
            message: SarifMessage { text },
        })
        .collect()
}

/// The project's soft discovery issues, as
/// `invocations[].toolConfigurationNotifications`.
///
/// They are **not** incompleteness: they travel at their own severity and
/// leave `executionSuccessful` alone, which is the distinction
/// [`CheckReport::is_complete`] draws. They cannot travel on `run` either:
/// the schema's `run` is `additionalProperties: false` and defines no
/// notification member, so `toolConfigurationNotifications` — the invocation
/// member for tool configuration and environment facts — is where the
/// specification puts them.
fn project_issue_notifications(issues: &[CheckIssue]) -> Vec<SarifNotification> {
    issues
        .iter()
        .map(|issue| SarifNotification {
            level: match issue.severity {
                ProjectSeverity::Warning => "warning",
                ProjectSeverity::Error => "error",
            },
            message: SarifMessage {
                text: issue.message.clone(),
            },
        })
        .collect()
}

// -------------------------------------------------------------- the document
//
// Field order is the document order above and is load-bearing: `serde` writes
// struct fields in declaration order, so this is the key order of every
// document, byte for byte.

/// The `sarifLog` object.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifLog {
    #[serde(rename = "$schema")]
    schema: &'static str,
    version: &'static str,
    runs: Vec<SarifRun>,
}

/// The `run` object. One checker run is one run.
///
/// It carries exactly the members SARIF 2.1.0 gives it and nothing else: the
/// schema declares `additionalProperties: false`, so an extra member is an
/// invalid document. Notifications in particular have no member here — they
/// belong to the invocation (see [`SarifInvocation`]).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRun {
    tool: SarifTool,
    column_kind: &'static str,
    invocations: Vec<SarifInvocation>,
    results: Vec<SarifResult>,
    properties: SarifRunProperties,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifTool {
    driver: SarifToolComponent,
}

/// The `toolComponent` of the run. `rules` is always present, even empty: a
/// report with results always has the descriptors those results reference.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifToolComponent {
    name: &'static str,
    version: &'static str,
    rules: Vec<SarifRule>,
}

/// A `reportingDescriptor` for one code this report carries.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRule {
    /// The decimal [`DiagnosticCode::number`], the value the `arkts-check/1`
    /// document carries as `code`.
    id: String,
    short_description: SarifMessage,
    name: String,
}

/// The `invocation` object: how the run itself went, as opposed to what it
/// found.
///
/// Both notification members are invocation members in SARIF 2.1.0 and are
/// omitted when empty: `toolExecutionNotifications` carries the reasons the run
/// is incomplete, `toolConfigurationNotifications` the soft project issues that
/// leave `executionSuccessful` alone.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifInvocation {
    /// `false` for every incomplete report — the fail-closed term.
    execution_successful: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_execution_notifications: Vec<SarifNotification>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_configuration_notifications: Vec<SarifNotification>,
}

/// A `notification`: a tool-level fact that is not a diagnostic, so it has no
/// location and no rule.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifNotification {
    level: &'static str,
    message: SarifMessage,
}

/// A `result`: one diagnostic.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifResult {
    rule_id: String,
    rule_index: usize,
    level: &'static str,
    message: SarifMessage,
    locations: Vec<SarifLocation>,
    properties: SarifResultProperties,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifResultProperties {
    path: String,
    offset: u32,
    severity: &'static str,
    code: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifLocation {
    physical_location: SarifPhysicalLocation,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifPhysicalLocation {
    artifact_location: SarifArtifactLocation,
    region: SarifRegion,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifArtifactLocation {
    /// Percent-encoded, project-root relative; see the module docs.
    uri: String,
}

/// The `region` a diagnostic is anchored on.
///
/// `startLine` and `startColumn` only, because a [`CheckDiagnostic`] knows
/// where a diagnostic **starts** and nothing more. See the module docs.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRegion {
    start_line: u32,
    /// 1-based, counted in UTF-16 code units — `run.columnKind` says so.
    start_column: u32,
}

/// A `message` object.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifMessage {
    text: String,
}

/// The run's `propertyBag`: the `arkts-check/1` document's completeness facts
/// under the same names, so the two documents answer the same questions with
/// the same keys, plus `complete` — the one term the JSON document only lets a
/// reader compute.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRunProperties {
    profile: &'static str,
    targets: usize,
    checked: usize,
    truncated: bool,
    load_failures: usize,
    unreadable: Vec<String>,
    api_gate: &'static str,
    watcher_degraded: bool,
    cancelled: bool,
    complete: bool,
    project_issues: Vec<SarifProjectIssue>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifProjectIssue {
    severity: &'static str,
    message: String,
}

impl From<&CheckIssue> for SarifProjectIssue {
    fn from(issue: &CheckIssue) -> SarifProjectIssue {
        SarifProjectIssue {
            severity: match issue.severity {
                ProjectSeverity::Warning => "warning",
                ProjectSeverity::Error => "error",
            },
            message: issue.message.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::check::CheckProfile;
    use crate::check::session::{ApiGate, CheckReportBuilder};
    use crate::project::model::ProjectSeverity;
    use clap::ValueEnum as _;

    /// One diagnostic, at the values a test does not care about spelled out.
    fn diagnostic(
        path: &str,
        line: u32,
        column: u32,
        offset: u32,
        severity: Severity,
        code: DiagnosticCode,
        message: &str,
    ) -> CheckDiagnostic {
        CheckDiagnostic {
            path: path.to_string(),
            line,
            column,
            offset,
            severity,
            code,
            message: message.to_string(),
            span: None,
            excerpt: None,
        }
    }

    /// The fixture every test builds on: one syntax profile, two targets, both
    /// read, and the one diagnostic the `arkts-check/1` example in
    /// [`crate::check::render`] documents.
    fn report_with_one_diagnostic() -> CheckReport {
        CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(2, 2)
            .diagnostics(vec![diagnostic(
                "entry/src/main/ets/pages/Index.ets",
                1,
                24,
                23,
                Severity::Error,
                DiagnosticCode::SyntaxExpressionExpected,
                "Expression expected.",
            )])
            .build()
    }

    /// The parse of the rendered log, so a test can assert on fields instead of
    /// on substrings.
    fn log(report: &CheckReport) -> serde_json::Value {
        let text = render_sarif(report);
        serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("the SARIF log is not JSON: {error}\n{text}"))
    }

    // ---------------------------------------------------------- the snapshot

    /// The pinned document: the exact bytes one diagnostic renders to.
    ///
    /// Every other test in this module asserts a *property* of the output; this
    /// one pins the bytes, so a change to the document shape, the key order, the
    /// indentation or a single field name is a visible diff rather than a
    /// silently different artifact. The input is the documented
    /// `arkts-check/1` example, so the two formats describe the same run.
    #[test]
    fn a_single_diagnostic_renders_the_pinned_document() {
        let text = render_sarif(&report_with_one_diagnostic());
        let expected = r#"{
  "$schema": "https://docs.oasis-open.org/sarif/sarif/v2.1.0/errata01/os/schemas/sarif-schema-2.1.0.json",
  "version": "2.1.0",
  "runs": [
    {
      "tool": {
        "driver": {
          "name": "arkts_check",
          "version": "__HAPX_VERSION__",
          "rules": [
            {
              "id": "1109",
              "shortDescription": {
                "text": "Syntax expression expected"
              },
              "name": "SyntaxExpressionExpected"
            }
          ]
        }
      },
      "columnKind": "utf16CodeUnits",
      "invocations": [
        {
          "executionSuccessful": true
        }
      ],
      "results": [
        {
          "ruleId": "1109",
          "ruleIndex": 0,
          "level": "error",
          "message": {
            "text": "Expression expected."
          },
          "locations": [
            {
              "physicalLocation": {
                "artifactLocation": {
                  "uri": "entry/src/main/ets/pages/Index.ets"
                },
                "region": {
                  "startLine": 1,
                  "startColumn": 24
                }
              }
            }
          ],
          "properties": {
            "path": "entry/src/main/ets/pages/Index.ets",
            "offset": 23,
            "severity": "error",
            "code": 1109
          }
        }
      ],
      "properties": {
        "profile": "syntax",
        "targets": 2,
        "checked": 2,
        "truncated": false,
        "loadFailures": 0,
        "unreadable": [],
        "apiGate": "not-required",
        "watcherDegraded": false,
        "cancelled": false,
        "complete": true,
        "projectIssues": []
      }
    }
  ]
}
"#
        .replace("__HAPX_VERSION__", env!("CARGO_PKG_VERSION"));
        assert_eq!(text, expected, "the SARIF document is pinned byte for byte");
    }

    /// The document parses as JSON and carries the specification's identity,
    /// the declared column unit, and a tool driver that names itself.
    #[test]
    fn the_document_carries_the_sarif_identity_the_column_unit_and_the_driver() {
        let value = log(&report_with_one_diagnostic());

        assert_eq!(value["$schema"], SARIF_SCHEMA);
        assert_eq!(value["version"], "2.1.0");
        assert_eq!(value["runs"].as_array().expect("runs is an array").len(), 1);

        let run = &value["runs"][0];
        assert_eq!(run["columnKind"], "utf16CodeUnits");
        let driver = &run["tool"]["driver"];
        assert_eq!(driver["name"], TOOL_NAME);
        assert_eq!(driver["version"], TOOL_VERSION);
        assert!(
            !driver["version"].as_str().unwrap_or_default().is_empty(),
            "the driver says which build produced the record"
        );
        // The optional fields the module docs say are deliberately absent: a
        // fabricated URL or a per-rule default level would be a claim the
        // checker cannot make.
        assert!(
            driver.get("informationUri").is_none(),
            "no informationUri: {value}"
        );
        assert!(driver["rules"][0].get("helpUri").is_none(), "{value}");
        assert!(
            driver["rules"][0].get("defaultConfiguration").is_none(),
            "{value}"
        );
    }

    // ------------------------------------------------------------- the rules

    /// Every result points at a descriptor that names its own rule, and the
    /// descriptors are the distinct codes in ascending numeric order.
    ///
    /// This is the "no unknown rule" pin. The renderer derives `rules` from the
    /// report, so a `ruleId` with no descriptor — or a descriptor no result
    /// uses — is the only way this could fail, and it fails in both directions
    /// here.
    #[test]
    fn every_result_names_a_rule_the_document_describes() {
        let report = CheckReportBuilder::new(CheckProfile::Full)
            .targets(3, 3)
            .diagnostics(vec![
                // Deliberately unsorted on input: the rules come out in code
                // order, the results in the report's order.
                diagnostic(
                    "b.ets",
                    1,
                    1,
                    0,
                    Severity::Error,
                    DiagnosticCode::TypeNotAssignable,
                    "not assignable",
                ),
                diagnostic(
                    "a.ets",
                    1,
                    1,
                    0,
                    Severity::Warning,
                    DiagnosticCode::ArkUiMainStructMissingDecorators,
                    "no decorator",
                ),
                diagnostic(
                    "a.ets",
                    2,
                    1,
                    1,
                    Severity::Information,
                    DiagnosticCode::SyntaxExpressionExpected,
                    "expression expected",
                ),
                diagnostic(
                    "a.ets",
                    3,
                    1,
                    2,
                    Severity::Hint,
                    DiagnosticCode::SyntaxUnexpectedEof,
                    "eof",
                ),
                diagnostic(
                    "b.ets",
                    1,
                    1,
                    0,
                    Severity::Error,
                    DiagnosticCode::TypeNotAssignable,
                    "not assignable again",
                ),
            ])
            .build();
        let value = log(&report);

        let rules = value["runs"][0]["tool"]["driver"]["rules"]
            .as_array()
            .expect("rules is an array");
        let ids: Vec<&str> = rules
            .iter()
            .map(|rule| rule["id"].as_str().expect("a rule id is a string"))
            .collect();
        assert_eq!(
            ids,
            vec!["1109", "2002", "2322", "7003"],
            "one descriptor per distinct code, in ascending numeric order"
        );

        let results = value["runs"][0]["results"]
            .as_array()
            .expect("results is an array");
        assert_eq!(results.len(), 5, "one result per diagnostic");
        for result in results {
            let index = result["ruleIndex"].as_u64().expect("a rule index") as usize;
            assert_eq!(
                rules[index]["id"], result["ruleId"],
                "the cross-reference names the result's own rule"
            );
            assert!(
                rules[index]["name"].is_string(),
                "a descriptor carries the rule's name: {value}"
            );
            assert!(
                rules[index]["shortDescription"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "a descriptor carries a short description: {value}"
            );
        }
    }

    /// Two variants that share one code number are one SARIF rule, described by
    /// the variant the report actually carried.
    ///
    /// `LexInvalidCharacter` and `LexUnicodeEscapeInvalid` are both 1127. A
    /// renderer with its own id table would have to pick one name for the pair;
    /// deriving the descriptor from the codes present means the record names the
    /// condition that actually fired, and both spellings still resolve to the
    /// `id` a CI allowlist keys on.
    #[test]
    fn two_codes_that_share_a_number_are_one_rule_described_by_the_one_that_fired() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(1, 1)
            .diagnostics(vec![
                diagnostic(
                    "a.ets",
                    1,
                    1,
                    0,
                    Severity::Error,
                    DiagnosticCode::LexUnicodeEscapeInvalid,
                    "Invalid character.",
                ),
                diagnostic(
                    "b.ets",
                    1,
                    1,
                    0,
                    Severity::Error,
                    DiagnosticCode::LexInvalidCharacter,
                    "Invalid character.",
                ),
            ])
            .build();
        let value = log(&report);

        let rules = value["runs"][0]["tool"]["driver"]["rules"]
            .as_array()
            .expect("rules is an array");
        assert_eq!(rules.len(), 1, "one rule id, so one descriptor");
        assert_eq!(rules[0]["id"], "1127");
        // The first occurrence in report order is the one described, and it is
        // deterministic: the report's own stable order decides.
        assert_eq!(rules[0]["name"], "LexUnicodeEscapeInvalid");
        assert_eq!(
            rules[0]["shortDescription"]["text"],
            "Lex unicode escape invalid"
        );
        assert_eq!(
            value["runs"][0]["results"][1]["ruleIndex"], 0,
            "the second occurrence points at the same descriptor"
        );
    }

    // ---------------------------------------------------------- severity

    /// Each severity maps to the level a code-scanning platform ranks, and the
    /// exact spelling survives beside it.
    #[test]
    fn severities_map_to_levels_and_the_exact_severity_travels_beside_them() {
        let severities = [
            (Severity::Error, "error", "error"),
            (Severity::Warning, "warning", "warning"),
            (Severity::Information, "note", "information"),
            (Severity::Hint, "note", "hint"),
        ];
        let report = CheckReportBuilder::new(CheckProfile::Semantic)
            .targets(1, 1)
            .diagnostics(
                severities
                    .iter()
                    .enumerate()
                    .map(|(index, (severity, _, _))| {
                        diagnostic(
                            "a.ets",
                            index as u32 + 1,
                            1,
                            index as u32,
                            *severity,
                            DiagnosticCode::SyntaxExpressionExpected,
                            "Expression expected.",
                        )
                    })
                    .collect(),
            )
            .build();
        let value = log(&report);

        for (index, (_, level, severity)) in severities.iter().enumerate() {
            let result = &value["runs"][0]["results"][index];
            assert_eq!(result["level"], *level, "{result}");
            assert_eq!(result["properties"]["severity"], *severity, "{result}");
        }
        assert_eq!(
            value["runs"][0]["tool"]["driver"]["rules"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "four occurrences of one code are still one rule"
        );
    }

    // ------------------------------------------------------- positions and URIs

    /// A column is UTF-16 code units, and the document says so.
    ///
    /// The fixture is the same one `crate::check::batch` measures: `中` is one
    /// UTF-16 code unit and one code point, and `🦀` is **two** UTF-16 code
    /// units but one code point. A renderer that copied the byte offset, or
    /// that counted code points, lands on a different number for both, and
    /// `columnKind` is what tells a consumer which unit the number is in.
    #[test]
    fn columns_are_utf16_code_units_and_the_document_declares_the_unit() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(1, 1)
            .diagnostics(vec![diagnostic(
                "src/页面/Index.ets",
                7,
                12,
                0,
                Severity::Error,
                DiagnosticCode::SyntaxExpressionExpected,
                "Expression expected.",
            )])
            .build();
        let value = log(&report);

        let region = &value["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"];
        assert_eq!(region["startLine"], 7);
        assert_eq!(
            region["startColumn"], 12,
            "the report's UTF-16 column is copied through unchanged"
        );
        assert!(
            region.get("endLine").is_none() && region.get("endColumn").is_none(),
            "a start anchor is all the report knows: {region}"
        );
        assert_eq!(value["runs"][0]["columnKind"], "utf16CodeUnits");
    }

    /// A path is percent-encoded in the URI and kept readable in the properties,
    /// so a space, a non-ASCII name and a URI delimiter all round-trip.
    #[test]
    fn paths_with_spaces_and_non_ascii_names_are_percent_encoded_in_the_uri() {
        let names = [
            "src/a b/Index.ets",
            "src/页面/Index.ets",
            "src/a#b?c.ets",
            "src/🦀.ets",
        ];
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(names.len(), names.len())
            .diagnostics(
                names
                    .iter()
                    .enumerate()
                    .map(|(index, name)| {
                        diagnostic(
                            name,
                            1,
                            1,
                            index as u32,
                            Severity::Error,
                            DiagnosticCode::SyntaxExpressionExpected,
                            "Expression expected.",
                        )
                    })
                    .collect(),
            )
            .build();
        let value = log(&report);

        for (index, name) in names.iter().enumerate() {
            let result = &value["runs"][0]["results"][index];
            let uri = result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
                .as_str()
                .expect("the uri is a string")
                .to_string();
            assert_eq!(uri, relative_path_to_uri(name), "{name:?}");
            assert!(
                !uri.contains(' ') && uri.is_ascii(),
                "a URI carries no space and no raw non-ASCII byte: {uri}"
            );
            assert_eq!(
                result["properties"]["path"], *name,
                "the readable path travels beside the encoded one"
            );
        }
        assert_eq!(
            value["runs"][0]["results"][1]["locations"][0]["physicalLocation"]["artifactLocation"]
                ["uri"],
            "src/%E9%A1%B5%E9%9D%A2/Index.ets"
        );
    }

    /// Results follow the report's order across several files, and the
    /// renderer contributes no order of its own.
    ///
    /// The input here is deliberately **not** in the checker's documented key
    /// (path, byte offset, code, message): it is the sort
    /// [`CheckSession::run`](crate::check::CheckSession::run) already applied,
    /// and the renderer must reproduce it entry for entry. Re-sorting inside the
    /// renderer would be a second, divergent account of "the order" — so this
    /// pins that the renderer copies rather than sorts.
    #[test]
    fn results_follow_the_report_order_across_several_files() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(3, 3)
            .diagnostics(vec![
                diagnostic(
                    "a.ets",
                    2,
                    1,
                    20,
                    Severity::Error,
                    DiagnosticCode::SyntaxMissingSemicolon,
                    "b",
                ),
                diagnostic(
                    "a.ets",
                    1,
                    1,
                    0,
                    Severity::Error,
                    DiagnosticCode::SyntaxExpressionExpected,
                    "a",
                ),
                diagnostic(
                    "b.ets",
                    1,
                    1,
                    0,
                    Severity::Warning,
                    DiagnosticCode::ArkUiMainStructMissingDecorators,
                    "c",
                ),
                diagnostic(
                    "b.ets",
                    4,
                    1,
                    30,
                    Severity::Hint,
                    DiagnosticCode::SyntaxUnexpectedEof,
                    "d",
                ),
            ])
            .build();
        let value = log(&report);

        let pairs: Vec<(&str, u32)> = value["runs"][0]["results"]
            .as_array()
            .expect("results is an array")
            .iter()
            .map(|result| {
                (
                    result["properties"]["path"].as_str().unwrap(),
                    result["properties"]["offset"].as_u64().unwrap() as u32,
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![("a.ets", 20), ("a.ets", 0), ("b.ets", 0), ("b.ets", 30)],
            "the renderer copies the report's order: nothing dropped, nothing reordered, \
             nothing invented"
        );
        let messages: Vec<&str> = value["runs"][0]["results"]
            .as_array()
            .expect("results is an array")
            .iter()
            .map(|result| result["message"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            messages,
            vec!["b", "a", "c", "d"],
            "one message per diagnostic"
        );
    }

    // ------------------------------------------------------- nothing to report

    /// The shared "nothing to report" contract: a complete run with no
    /// diagnostics prints nothing, in every format.
    #[test]
    fn a_complete_run_with_no_diagnostics_renders_nothing() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(3, 3)
            .build();
        assert!(report.is_complete());
        assert_eq!(render_sarif(&report), "");
        assert_eq!(
            crate::check::render(&report, crate::check::render::Format::Json),
            "",
            "sarif shares the contract with json"
        );
    }

    /// An **incomplete** run with zero diagnostics still writes a log: an empty
    /// `results` array, `executionSuccessful: false`, and the reasons. A
    /// consumer must never receive an empty, successful-looking log for a run
    /// that did not examine everything.
    #[test]
    fn an_incomplete_run_with_no_diagnostics_fails_closed() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(3, 2)
            .unreadable(&["entry/src/main/ets/pages/Ghost.ets"])
            .truncated()
            .build();
        assert!(!report.is_complete());

        let value = log(&report);
        let run = &value["runs"][0];
        assert_eq!(
            run["results"]
                .as_array()
                .expect("results is an array")
                .len(),
            0,
            "nothing was found, and nothing is invented for a target nobody read"
        );
        assert_eq!(run["invocations"][0]["executionSuccessful"], false);
        assert_eq!(run["properties"]["complete"], false);
        assert_eq!(run["properties"]["truncated"], true);
        assert_eq!(run["properties"]["checked"], 2);
        assert_eq!(run["properties"]["targets"], 3);
        assert_eq!(
            run["properties"]["unreadable"],
            serde_json::json!(["entry/src/main/ets/pages/Ghost.ets"])
        );

        let notifications = run["invocations"][0]["toolExecutionNotifications"]
            .as_array()
            .expect("the reasons are listed");
        assert_eq!(notifications.len(), 2, "one per false completeness term");
        for notification in notifications {
            assert_eq!(notification["level"], "error", "{notification}");
            assert!(
                notification["message"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "every reason says something: {notification}"
            );
        }
        assert!(
            notifications[0]["message"]["text"]
                .as_str()
                .expect("text")
                .contains("truncated"),
            "the truncation reason is first, in the documented term order: {notifications:?}"
        );
    }

    /// Each completeness term turns `executionSuccessful` off and is named once,
    /// so a reader can tell *which* term failed and not only that one did.
    #[test]
    fn every_completeness_term_fails_closed_on_its_own() {
        // A diagnostic is what makes the log print at all, so it rides along on
        // every shape: the question here is what the run says about *itself*.
        let found = diagnostic(
            "a.ets",
            1,
            1,
            0,
            Severity::Error,
            DiagnosticCode::SyntaxExpressionExpected,
            "Expression expected.",
        );
        // One per term of `is_complete`: truncation, unreadable targets, a
        // failed input read, a required-input Error issue, the API gate, a
        // degraded watcher, cancellation and an internal failure.
        let terms: [(&str, CheckReport); 8] = [
            (
                "truncated",
                CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                    .targets(2, 2)
                    .truncated()
                    .diagnostics(vec![found.clone()])
                    .build(),
            ),
            (
                "unreadable",
                CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                    .targets(2, 2)
                    .unreadable(&["a.ets"])
                    .diagnostics(vec![found.clone()])
                    .build(),
            ),
            (
                "input failure",
                CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                    .targets(2, 2)
                    .load_failures(1)
                    .diagnostics(vec![found.clone()])
                    .build(),
            ),
            (
                "required input",
                CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                    .targets(2, 2)
                    .issues(vec![CheckIssue {
                        severity: ProjectSeverity::Error,
                        message: "required project input module.json5 could not be parsed"
                            .to_string(),
                    }])
                    .diagnostics(vec![found.clone()])
                    .build(),
            ),
            (
                "API level",
                CheckReportBuilder::new(CheckProfile::Full)
                    .targets(2, 2)
                    .api_gate(ApiGate::UnknownLevel)
                    .diagnostics(vec![found.clone()])
                    .build(),
            ),
            (
                "watcher degraded",
                CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                    .targets(2, 2)
                    .watcher_degraded()
                    .diagnostics(vec![found.clone()])
                    .build(),
            ),
            (
                "cancelled",
                CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                    .targets(2, 1)
                    .cancelled()
                    .diagnostics(vec![found.clone()])
                    .build(),
            ),
            (
                "internal failure",
                CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                    .targets(2, 1)
                    .internal_failure("worker thread could not be started")
                    .diagnostics(vec![found])
                    .build(),
            ),
        ];
        for (term, report) in terms {
            assert!(!report.is_complete(), "{term} must be incomplete");
            let value = log(&report);
            let run = &value["runs"][0];
            assert_eq!(
                run["invocations"][0]["executionSuccessful"], false,
                "{term} fails closed"
            );
            let reasons = run["invocations"][0]["toolExecutionNotifications"]
                .as_array()
                .expect("the reason is listed");
            assert_eq!(reasons.len(), 1, "{term} is the only false term: {value}");
            assert!(
                !reasons[0]["message"]["text"]
                    .as_str()
                    .expect("text")
                    .is_empty(),
                "{term} says why"
            );
            assert_eq!(
                run["results"]
                    .as_array()
                    .expect("results is an array")
                    .len(),
                1,
                "{term} keeps the diagnostics it did find"
            );
        }
    }

    /// A load failure makes the run incomplete, and the log says exactly that.
    ///
    /// [`CheckReport::is_complete`] counts `failures` as a completeness term:
    /// the analysis is missing an input it was asked to load, so the run is not
    /// a whole-project claim. The renderer follows the report, so
    /// `executionSuccessful` is `false`, the reason is listed, and the
    /// diagnostics the run did find are still present.
    #[test]
    fn a_load_failure_makes_the_run_incomplete() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(2, 2)
            .load_failures(3)
            .diagnostics(vec![diagnostic(
                "a.ets",
                1,
                1,
                0,
                Severity::Error,
                DiagnosticCode::SyntaxExpressionExpected,
                "Expression expected.",
            )])
            .build();
        assert!(!report.is_complete());

        let value = log(&report);
        let run = &value["runs"][0];
        assert_eq!(run["invocations"][0]["executionSuccessful"], false);
        assert_eq!(run["properties"]["loadFailures"], 3);
        let reasons = run["invocations"][0]["toolExecutionNotifications"]
            .as_array()
            .expect("the read failure is reported");
        assert_eq!(reasons.len(), 1, "{value}");
        assert!(
            reasons[0]["message"]["text"]
                .as_str()
                .expect("text")
                .contains("input read(s) failed"),
            "{value}"
        );
        assert_eq!(
            run["results"]
                .as_array()
                .expect("results is an array")
                .len(),
            1,
            "the diagnostics are kept"
        );
    }

    /// A soft project issue is a notification, not an incompleteness: it is
    /// reported at its own level, on the invocation member the specification
    /// provides for it, and leaves `executionSuccessful` alone.
    ///
    /// This is the regression for the invalid document the first delivery
    /// produced: the issue used to travel on `run.notifications`, a member the
    /// schema's `additionalProperties: false` `run` does not define.
    #[test]
    fn a_soft_project_issue_is_reported_without_claiming_the_run_failed() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(2, 2)
            .issues(vec![CheckIssue {
                severity: ProjectSeverity::Warning,
                message: "AppScope/app.json5 is absent; bundle metadata is unknown".to_string(),
            }])
            .diagnostics(vec![diagnostic(
                "a.ets",
                1,
                1,
                0,
                Severity::Error,
                DiagnosticCode::SyntaxExpressionExpected,
                "Expression expected.",
            )])
            .build();
        assert!(report.is_complete(), "a soft issue is not incompleteness");

        let value = log(&report);
        let run = &value["runs"][0];
        assert_eq!(run["invocations"][0]["executionSuccessful"], true);
        assert!(
            run.get("notifications").is_none(),
            "`run` has no notification member in SARIF 2.1.0: {value}"
        );
        assert!(
            run["invocations"][0]
                .get("toolExecutionNotifications")
                .is_none(),
            "a complete run has nothing to report about itself: {value}"
        );
        let notifications = run["invocations"][0]["toolConfigurationNotifications"]
            .as_array()
            .expect("the soft issue is listed");
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0]["level"], "warning");
        assert_eq!(
            notifications[0]["message"]["text"],
            "AppScope/app.json5 is absent; bundle metadata is unknown"
        );
        assert_eq!(run["properties"]["projectIssues"][0]["severity"], "warning");
    }

    /// The members SARIF 2.1.0 allows on a `run`.
    ///
    /// Transcribed from the OASIS errata01 schema's `definitions.run`, the
    /// schema every document here declares as `$schema`; that definition is
    /// `additionalProperties: false`, so a member outside this list is exactly
    /// what makes a consumer reject the whole log. `notifications` is
    /// pointedly absent.
    const RUN_MEMBERS: &[&str] = &[
        "addresses",
        "artifacts",
        "automationDetails",
        "baselineGuid",
        "columnKind",
        "conversion",
        "defaultEncoding",
        "defaultSourceLanguage",
        "externalPropertyFileReferences",
        "graphs",
        "invocations",
        "language",
        "logicalLocations",
        "newlineSequences",
        "originalUriBaseIds",
        "policies",
        "properties",
        "redactionTokens",
        "results",
        "runAggregates",
        "specialLocations",
        "taxonomies",
        "threadFlowLocations",
        "tool",
        "translations",
        "versionControlProvenance",
        "webRequests",
        "webResponses",
    ];

    /// The members SARIF 2.1.0 allows on an `invocation`; see [`RUN_MEMBERS`].
    const INVOCATION_MEMBERS: &[&str] = &[
        "account",
        "arguments",
        "commandLine",
        "endTimeUtc",
        "environmentVariables",
        "executableLocation",
        "executionSuccessful",
        "exitCode",
        "exitCodeDescription",
        "exitSignalName",
        "exitSignalNumber",
        "machine",
        "notificationConfigurationOverrides",
        "processId",
        "processStartFailureMessage",
        "properties",
        "responseFiles",
        "ruleConfigurationOverrides",
        "startTimeUtc",
        "stderr",
        "stdin",
        "stdout",
        "stdoutStderr",
        "toolConfigurationNotifications",
        "toolExecutionNotifications",
        "workingDirectory",
    ];

    /// Every member the document puts on `run` and `invocation` is one the
    /// schema defines, and the emitted sets are pinned exactly, so a field
    /// cannot appear on either object without this test and the byte snapshot
    /// changing together.
    ///
    /// The shapes are read off the richest document — a soft project issue
    /// *and* an incomplete run — so both notification members are present at
    /// once and neither can hide behind an absent sibling.
    #[test]
    fn the_run_and_invocation_carry_only_members_the_schema_defines() {
        fn keys_of(object: &serde_json::Map<String, serde_json::Value>) -> Vec<&str> {
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys
        }

        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(3, 2)
            .truncated()
            .issues(vec![CheckIssue {
                severity: ProjectSeverity::Error,
                message: "a source root is absent".to_string(),
            }])
            .diagnostics(vec![diagnostic(
                "a.ets",
                1,
                1,
                0,
                Severity::Error,
                DiagnosticCode::SyntaxExpressionExpected,
                "Expression expected.",
            )])
            .build();
        assert!(!report.is_complete(), "the incomplete half is exercised");

        let value = log(&report);
        let run = value["runs"][0].as_object().expect("run is an object");
        let invocation = run["invocations"][0]
            .as_object()
            .expect("invocation is an object");

        for (object, members, allowed) in [
            ("run", run, RUN_MEMBERS),
            ("invocation", invocation, INVOCATION_MEMBERS),
        ] {
            for member in members.keys() {
                assert!(
                    allowed.contains(&member.as_str()),
                    "`{member}` is not a SARIF 2.1.0 `{object}` member: {value}"
                );
            }
        }

        assert_eq!(
            keys_of(run),
            vec!["columnKind", "invocations", "properties", "results", "tool"],
            "the run's emitted members are pinned: {value}"
        );
        assert_eq!(
            keys_of(invocation),
            vec![
                "executionSuccessful",
                "toolConfigurationNotifications",
                "toolExecutionNotifications",
            ],
            "the invocation's emitted members are pinned: {value}"
        );
    }

    /// Every SARIF level this renderer can emit is one of the four the
    /// specification defines. A typo here would produce a document that parses
    /// and means nothing.
    #[test]
    fn only_specification_levels_are_emitted() {
        for severity in [
            Severity::Error,
            Severity::Warning,
            Severity::Information,
            Severity::Hint,
        ] {
            assert!(
                matches!(level_of(severity), "none" | "note" | "warning" | "error"),
                "{severity:?} maps to a SARIF level"
            );
        }
        for issue in [ProjectSeverity::Warning, ProjectSeverity::Error] {
            let level = match issue {
                ProjectSeverity::Warning => "warning",
                ProjectSeverity::Error => "error",
            };
            assert!(matches!(level, "none" | "note" | "warning" | "error"));
        }
    }

    // ------------------------------------------------------------ determinism

    /// The same report renders the same bytes every time, and rendering one
    /// report leaves nothing behind for the next.
    ///
    /// The renderer holds no state and reads no clock, so both halves of this
    /// are structural — that is exactly why they are pinned: a future "cheap
    /// memo" or a buffer reused across calls would break the second half first.
    #[test]
    fn repeated_renders_are_byte_identical_and_leave_no_residual_state() {
        let first = report_with_one_diagnostic();
        let rendered = render_sarif(&first);

        for _ in 0..8 {
            assert_eq!(
                render_sarif(&first),
                rendered,
                "the same report renders the same bytes on every call"
            );
        }

        // A different, larger report in between must not change the bytes the
        // first report renders afterwards.
        let bigger = CheckReportBuilder::new(CheckProfile::Full)
            .targets(4, 4)
            .diagnostics(vec![
                diagnostic(
                    "other/页面/x.ets",
                    9,
                    4,
                    40,
                    Severity::Warning,
                    DiagnosticCode::ArkUiMainStructMissingDecorators,
                    "no decorator",
                ),
                diagnostic(
                    "other/x.ets",
                    1,
                    1,
                    0,
                    Severity::Hint,
                    DiagnosticCode::SyntaxUnexpectedEof,
                    "eof",
                ),
            ])
            .build();
        let before = render_sarif(&bigger);
        let _ = render_sarif(&bigger);
        let after = render_sarif(&bigger);
        assert_eq!(before, after, "a second render adds nothing");
        assert_eq!(
            render_sarif(&first),
            rendered,
            "an intervening render of another report leaves no residue"
        );

        assert!(
            rendered.ends_with('\n') && !rendered.ends_with("\n\n"),
            "the document ends in exactly one newline"
        );
    }

    /// The identifier-to-sentence reading, including the two boundaries that
    /// are easy to get wrong and the acronym it cannot rescue.
    #[test]
    fn a_rule_identifier_reads_as_the_sentence_it_can_be_derived_from() {
        assert_eq!(
            read_as_a_sentence("SyntaxExpressionExpected"),
            "Syntax expression expected"
        );
        assert_eq!(
            read_as_a_sentence("LexUnterminatedString"),
            "Lex unterminated string"
        );
        assert_eq!(
            read_as_a_sentence("TypeArgumentCount"),
            "Type argument count"
        );
        assert_eq!(
            read_as_a_sentence("LexBigIntMustBeInteger"),
            "Lex big int must be integer"
        );
        // Acronyms split per capital and come out lower-cased; this is the
        // documented cost of a mechanical reading, pinned so it stays visible.
        assert_eq!(
            read_as_a_sentence("ArkUiStructMissingDecorator"),
            "Ark ui struct missing decorator"
        );
        // A capital after a digit starts a word, as it does in camel case.
        assert_eq!(read_as_a_sentence("Foo123Bar"), "Foo123 bar");
        // A single word is left alone.
        assert_eq!(read_as_a_sentence("Hint"), "Hint");
    }

    /// `Format::Sarif` dispatches to this renderer and names itself, so the CLI
    /// needs no knowledge of the document.
    #[test]
    fn the_format_dispatch_reaches_the_sarif_renderer() {
        use crate::check::render::Format;
        let report = report_with_one_diagnostic();
        assert_eq!(
            render_sarif(&report),
            crate::check::render(&report, Format::Sarif)
        );
        assert_eq!(Format::Sarif.as_str(), "sarif");
        assert_eq!(
            Format::Sarif
                .to_possible_value()
                .expect("a clap value")
                .get_name(),
            "sarif",
            "`--format sarif` is a value of the checker's own format enum"
        );
    }
}
