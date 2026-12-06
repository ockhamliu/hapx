// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The one result model `hapx check` renders.
//!
//! `hapx check` does not run a compiler. It answers a narrower, honest question:
//! **did the in-process configuration/ArkTS analysis run to completion over the
//! selected project context, and did it find any diagnostic at or above the
//! failure threshold?** This module turns the facts of one run — the effective
//! context, the SDK it could (or could not) index, the files and stages it
//! covered, the diagnostics and the incompleteness reasons — into one immutable
//! [`CheckResult`].
//!
//! `human`, `short`, `json`, `jq` and `sarif` are projections of that one value
//! ([`CheckResult::render`], [`CheckResult::to_json`]); no format re-derives a
//! fact or decides success on its own. The JSON document is versioned with
//! [`SCHEMA`] (`hapx-check/3`), and `docs/commands.md#check` documents the fields
//! and the migration.
//!
//! # Exit codes
//!
//! | Code | Meaning |
//! | --- | --- |
//! | `0` | the run completed within its implemented scope and no diagnostic reached `--fail-on` |
//! | `1` | the run completed and at least one diagnostic reached `--fail-on` |
//! | `2` | usage, discovery, selection or configuration error: nothing ran |
//! | `3` | the run is incomplete: cancelled, an input/stage was skipped, the SDK is missing, or an internal failure |
//!
//! Incompleteness always wins: a run that could not examine what it claims to
//! examine is `3`, never `0`, and never loses the diagnostics it did produce.
//! A run is only [`Outcome::Success`] when it covered every stage and file it
//! planned to, under this module's [`UNSUPPORTED`] statement of what it does
//! not implement.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::check::{CHECK_STRATEGY_REVISION, CheckProfile, Stage};
use arkts_lsp::check::excerpt::{DiagnosticSpan, SourceExcerpt};
use arkts_lsp::check::render::{DiagnosticBlock, RenderOptions, render_blocks};
use arkts_lsp::check::{
    ApiGate, EXIT_DIAGNOSTICS, EXIT_INTERNAL, EXIT_OK, FailOn, Format, SARIF_SCHEMA, SARIF_VERSION,
};
use serde::Serialize;

/// The JSON schema identifier every `--json` document carries.
///
/// `hapx-check/3` replaced `hapx-check/2` when configuration diagnostics joined
/// the native stream. A `hapx-check/3` document has no
/// `preparation`/`compile` fields — they described an external tool this command
/// does not run — and describes the native analysis' SDK state, coverage and
/// unsupported capabilities instead. The field list is documented in
/// `docs/commands.md#check`; a change to it is a schema change and must bump this
/// value and document the migration.
pub(crate) const SCHEMA: &str = "hapx-check/3";

/// The backend that produced the diagnostics: the in-process native analysis.
pub(crate) const BACKEND: &str = "arkts-native";

/// The stage prefix the in-process analysis runs.
///
/// It is fixed (not a user option): the broadest set of stages the analysis
/// core implements. No public flag selects a narrower or wider prefix.
pub(crate) const ANALYSIS_PROFILE: &str = "full";

/// What this check deliberately does **not** prove, part of the document so a
/// consumer cannot read `outcome: success` as "the project compiles".
///
/// The list is stable and ordered; `docs/commands.md#check` explains each entry.
pub(crate) const UNSUPPORTED: &[&str] = &[
    "profile payload configuration schema",
    "compiler-equivalent ArkTS/ArkUI type coverage",
    "native compilation",
    "resource compilation",
    "packaging and signing",
    "device installation and execution",
];

/// Where the run happened, as the run actually saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EffectiveContext {
    /// Project root the analysis ran in.
    pub project: PathBuf,
    /// Effective product: the same value `hapx build` would use.
    pub product: String,
    /// Effective build mode.
    pub build_mode: String,
    /// Effective module specs (`module` or `module@target`), in selection order.
    pub modules: Vec<String>,
    /// The SDK declarations the analysis did or did not index.
    pub sdk: SdkReport,
}

/// The toolchain an invocation used, by name and root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ToolchainRef {
    pub name: String,
    pub root: PathBuf,
}

/// What the run could say about the SDK declarations it was given.
///
/// The four states are deliberately distinct:
///
/// * [`SdkStatus::Resolved`] — the analysis indexed at least one SDK package,
///   so the SDK-dependent rules had their inputs.
/// * [`SdkStatus::NotApplicable`] — no rule the run reaches needs an SDK
///   declaration (today: a run with no ArkTS targets). This is **not** a
///   missing SDK and must not be reported as one.
/// * [`SdkStatus::Missing`] — the run reaches SDK-dependent rules and no SDK
///   package was indexed. The run is incomplete, even though it still reports
///   every configuration/syntax diagnostic it could produce.
/// * [`SdkStatus::Unknown`] — the analysis session could not be built, so the
///   SDK state was never observed. This is neither "resolved" nor "missing" and
///   must not be reported as "not applicable"; the run is incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SdkStatus {
    Resolved,
    NotApplicable,
    Missing,
    Unknown,
}

/// The SDK facts, as the run observed them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SdkReport {
    pub status: SdkStatus,
    /// The SDK root the run used, when one was resolved or supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    /// The toolchain that supplied the root, when a toolchain did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<ToolchainRef>,
    /// Why the SDK is absent or not applicable. Absent for a resolved SDK.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One diagnostic from the native analysis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Diagnostic {
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub offset: u32,
    /// `error`, `warning`, `information` or `hint`.
    pub severity: &'static str,
    /// The numeric ArkTS diagnostic code, when the producer has one.
    /// Configuration codes are strings and live in `rule`; `code` is absent
    /// for them instead of being a fake zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<u32>,
    /// The stable machine-readable rule id: the ArkTS code as a string, or
    /// `config.<code>` for a configuration diagnostic. SARIF's `ruleId` and
    /// the human `[rule]` field use this value.
    pub rule: String,
    pub message: String,
    /// The producing stage: `arkts`, `json5`, `schema`, `resource`, `path` or
    /// `name`.
    pub source: &'static str,
    /// The validated half-open range in byte and UTF-16 coordinates. Not part
    /// of the machine document; the human block is its only consumer.
    #[serde(skip)]
    pub span: Option<DiagnosticSpan>,
    /// The shared excerpt captured from the check-time text. Not serialized:
    /// the JSON/SARIF contracts stay source-free.
    #[serde(skip)]
    pub excerpt: Option<Arc<SourceExcerpt>>,
}

/// One pipeline stage and whether the run could complete it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct StageReport {
    /// The stage spelling this document uses (`lexicalSyntax`, `declaration`,
    /// `resolution`, `types`, `restrictions`, `arkui`).
    pub name: &'static str,
    /// `ran` or `partial`.
    pub status: &'static str,
    /// Why the stage is only partial. Absent for a fully-run stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One enumerated source target and its coverage status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FileCoverage {
    pub path: String,
    /// `checked`, `unreadable` or `not-checked`.
    pub status: &'static str,
}

/// One source/generated input whose static determinability matters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GeneratedSource {
    /// Module name, or `(project)` for a project-level declaration.
    pub module: String,
    /// Root-relative path (or `hvigorfile.ts`).
    pub path: String,
    /// `enumerated`, `missing`, `unreadable` or `dynamic`.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Observation-only timings; never used by the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PerformanceReport {
    pub elapsed_ms: u64,
    pub peak_rss_bytes: u64,
}

/// What the analysis covered, and why a term is not a whole-project claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CoverageReport {
    /// The modules whose sources/config this run analysed: the selected
    /// modules plus their declared local dependency closure.
    pub analysis_modules: Vec<String>,
    /// Per-target coverage: every enumerated source target and whether the
    /// snapshot answered it.
    pub files: Vec<FileCoverage>,
    /// Declared/generated source inputs and whether they could be enumerated.
    pub generated_sources: Vec<GeneratedSource>,
    /// Enumerated check targets: project source files only.
    pub targets: usize,
    /// Targets whose text and parse config the snapshot answered.
    pub checked: usize,
    /// Enumeration targets the run could not read. **Not** clean.
    pub unreadable: Vec<String>,
    /// The read budget cut the load short.
    pub truncated: bool,
    /// Input reads that failed during the load.
    pub input_failures: usize,
    /// The SDK API-level gate state (`applied`, `not-required`,
    /// `unavailable`, `unknown-level`).
    pub api_gate: &'static str,
    /// The stage prefix the run reached, and its per-stage status.
    pub stages: Vec<StageReport>,
    /// The project configuration descriptor pass.
    pub config: ConfigCoverage,
}

/// What the configuration descriptor pass examined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ConfigCoverage {
    /// Descriptor documents the load published and this pass examined.
    pub files: usize,
    /// At least one descriptor role loaded a verified schema. When false, the
    /// syntax/path/resource/name stages ran but schema rules did not.
    pub schema: bool,
}

/// The verdict of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The run completed and no policy rejected a diagnostic.
    Success,
    /// The run completed and at least one diagnostic reached `--fail-on`.
    Failed { reason: String },
    /// The run did not get as far as a complete analysis.
    Incomplete { reason: String },
}

impl Outcome {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed { .. } => "failed",
            Self::Incomplete { .. } => "incomplete",
        }
    }
}

/// One check run, as every renderer sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckResult {
    pub context: EffectiveContext,
    pub coverage: CoverageReport,
    /// Observation-only timings; the verdict does not read them.
    pub performance: PerformanceReport,
    pub diagnostics: Vec<Diagnostic>,
    /// Soft project issues the analysis core reported (not compiler failures).
    pub issues: Vec<String>,
    /// The capabilities this check does not implement.
    pub unsupported: Vec<&'static str>,
    /// The policy the run's exit status was decided under.
    pub fail_on: FailOn,
    pub outcome: Outcome,
    /// The run stopped because its cancellation token was set. Not serialized;
    /// the watch uses it to distinguish `round-cancelled` from an ordinary
    /// incomplete round.
    pub cancelled: bool,
    /// Environment and project notices to print on stderr. Not serialized;
    /// the document carries the same facts in `context.sdk`/`issues`.
    pub notices: Vec<String>,
}

impl CheckResult {
    /// Whether the run completed and no policy rejected a diagnostic.
    pub(crate) fn succeeded(&self) -> bool {
        self.outcome == Outcome::Success
    }

    /// The reason a non-success run has, or `None` for success.
    pub(crate) fn reason(&self) -> Option<&str> {
        match &self.outcome {
            Outcome::Success => None,
            Outcome::Failed { reason } | Outcome::Incomplete { reason } => Some(reason),
        }
    }

    /// Whether the check produced a definitive result for every planned stage.
    pub(crate) fn is_complete(&self) -> bool {
        !matches!(self.outcome, Outcome::Incomplete { .. })
    }

    /// The process status this result earns.
    pub(crate) fn exit_code(&self) -> i32 {
        match self.outcome {
            Outcome::Success => EXIT_OK,
            Outcome::Failed { .. } => EXIT_DIAGNOSTICS,
            Outcome::Incomplete { .. } => EXIT_INTERNAL,
        }
    }

    /// The notices a run prints on stderr, in a stable order.
    pub(crate) fn notices(&self) -> Vec<String> {
        self.notices.clone()
    }

    /// The `--json` / `--jq` document.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let reason = self.reason();
        let document = JsonReport {
            schema: SCHEMA,
            backend: BACKEND,
            policy: PolicyReport {
                fail_on: self.fail_on.as_str(),
                analysis_profile: ANALYSIS_PROFILE,
                strategy_revision: CHECK_STRATEGY_REVISION,
            },
            context: &self.context,
            coverage: &self.coverage,
            performance: &self.performance,
            diagnostics: &self.diagnostics,
            issues: &self.issues,
            unsupported: &self.unsupported,
            completeness: JsonCompleteness {
                complete: self.is_complete(),
                reason,
            },
            outcome: self.outcome.label(),
            reason,
        };
        serde_json::to_value(document).expect("the check report document serializes")
    }

    /// Render the result in one of the four output formats.
    ///
    /// The human block defaults to no colour because this entry point cannot
    /// know which stream the caller will write to; the CLI's `run` uses
    /// [`CheckResult::render_with_options`] with the colour it resolved from
    /// stdout.
    pub(crate) fn render(&self, format: Format) -> String {
        self.render_with_options(format, &RenderOptions::default())
    }

    /// Render the result, with explicit options for the human format.
    ///
    /// `short`, `json`, `jq` and `sarif` ignore the options: they are machine
    /// formats and never carry ANSI or a source excerpt.
    pub(crate) fn render_with_options(&self, format: Format, options: &RenderOptions) -> String {
        match format {
            Format::Human => self.render_human(options),
            Format::Short => self.render_short(),
            Format::Json => format!(
                "{}\n",
                serde_json::to_string_pretty(&self.to_json())
                    .expect("the check report document serializes")
            ),
            Format::Sarif => self.render_sarif(),
        }
    }

    fn render_human(&self, options: &RenderOptions) -> String {
        render_blocks(self.human_blocks(), options)
    }

    /// The human rendering of the diagnostics a streaming presentation did not
    /// already print.
    ///
    /// The final rendering stays authoritative for the late facts — the
    /// configuration descriptor pass runs after the analysis, and a stream
    /// write may have failed — because the caller answers from the same
    /// diagnostic identities the stream recorded. The block formatter is the
    /// same one the stream uses; this method only selects a subset.
    pub(crate) fn render_human_excluding(
        &self,
        options: &RenderOptions,
        exclude: impl Fn(&Diagnostic) -> bool,
    ) -> String {
        render_blocks(
            self.diagnostics
                .iter()
                .filter(|diagnostic| !exclude(diagnostic))
                .map(Self::block_of),
            options,
        )
    }

    fn human_blocks(&self) -> impl Iterator<Item = DiagnosticBlock<'_>> {
        self.diagnostics.iter().map(Self::block_of)
    }

    fn block_of(diagnostic: &Diagnostic) -> DiagnosticBlock<'_> {
        DiagnosticBlock {
            severity: diagnostic.severity,
            rule: Cow::Borrowed(&diagnostic.rule),
            message: &diagnostic.message,
            path: &diagnostic.path,
            line: diagnostic.line,
            column: diagnostic.column,
            span: diagnostic.span.as_ref(),
            excerpt: diagnostic.excerpt.as_deref(),
            label: None,
        }
    }

    fn render_short(&self) -> String {
        self.diagnostics
            .iter()
            .map(|diagnostic| {
                format!(
                    "{}:{}:{}\n",
                    diagnostic.path, diagnostic.line, diagnostic.column
                )
            })
            .collect()
    }

    /// The SARIF 2.1.0 log.
    ///
    /// Always emitted, including for a clean run: the outcome, the effective
    /// context, the coverage and the unsupported capabilities are part of the
    /// record, and a consumer deciding whether to trust an empty `results`
    /// needs them. Incompleteness is an unsuccessful invocation with a warning
    /// notification; it is not a static-analysis finding.
    fn render_sarif(&self) -> String {
        let reason = self.reason();
        let notifications = {
            let mut notifications = Vec::new();
            if let Some(reason) = reason {
                notifications.push(serde_json::json!({
                    "level": if self.is_complete() { "error" } else { "warning" },
                    "message": { "text": reason },
                }));
            }
            for notice in &self.notices {
                notifications.push(serde_json::json!({
                    "level": "warning",
                    "message": { "text": notice },
                }));
            }
            notifications
        };
        let results = self
            .diagnostics
            .iter()
            .map(|diagnostic| {
                serde_json::json!({
                    "ruleId": diagnostic.rule,
                    "level": sarif_level(diagnostic.severity),
                    "message": { "text": diagnostic.message },
                    "locations": [{
                        "physicalLocation": {
                            "artifactLocation": { "uri": uri_for(&diagnostic.path) },
                            "region": {
                                "startLine": diagnostic.line,
                                "startColumn": diagnostic.column,
                            },
                        }
                    }],
                })
            })
            .collect::<Vec<_>>();
        let document = serde_json::json!({
            "$schema": SARIF_SCHEMA,
            "version": SARIF_VERSION,
            "runs": [{
                "tool": {
                    "driver": {
                        "name": "hapx-check",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                },
                "invocations": [{
                    "executionSuccessful": self.succeeded(),
                    "toolExecutionNotifications": notifications,
                }],
                "properties": {
                    "schema": SCHEMA,
                    "backend": BACKEND,
                    "policy": {
                        "failOn": self.fail_on.as_str(),
                        "analysisProfile": ANALYSIS_PROFILE,
                        "strategyRevision": CHECK_STRATEGY_REVISION,
                    },
                    "context": self.context,
                    "coverage": self.coverage,
                    "issues": self.issues,
                    "unsupported": self.unsupported,
                    "complete": self.is_complete(),
                    "outcome": self.outcome.label(),
                    "reason": reason,
                },
                "results": results,
            }],
        });
        format!(
            "{}\n",
            serde_json::to_string_pretty(&document).expect("the SARIF log serializes")
        )
    }

    /// Count of diagnostics at or above a `--fail-on` threshold.
    pub(crate) fn diagnostics_at_or_above(&self, fail_on: FailOn) -> usize {
        match fail_on {
            FailOn::None => 0,
            FailOn::Warning => self
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.severity == "error" || diagnostic.severity == "warning"
                })
                .count(),
            FailOn::Error => self
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == "error")
                .count(),
        }
    }
}

/// The JSON field order is stable and load-bearing.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonReport<'a> {
    schema: &'static str,
    backend: &'static str,
    policy: PolicyReport,
    context: &'a EffectiveContext,
    coverage: &'a CoverageReport,
    performance: &'a PerformanceReport,
    diagnostics: &'a [Diagnostic],
    issues: &'a [String],
    unsupported: &'a [&'static str],
    completeness: JsonCompleteness<'a>,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

/// The decision rule and the pipeline revision a document was produced under.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PolicyReport {
    fail_on: &'static str,
    analysis_profile: &'static str,
    strategy_revision: &'static str,
}

#[derive(Serialize)]
struct JsonCompleteness<'a> {
    complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

/// The per-stage coverage of the fixed profile.
///
/// The lexical/syntax stage is always fully run by the pipeline; the ArkUI
/// stage is the only one whose API-gated rules can stay silent because of the
/// SDK. Reporting `partial` there is how a consumer tells "ran everything" from
/// "ran everything the environment allowed".
pub(crate) fn stage_coverage(profile: CheckProfile, api_gate: ApiGate) -> Vec<StageReport> {
    let stages = [
        (Stage::LexicalSyntax, "lexicalSyntax"),
        (Stage::Declaration, "declaration"),
        (Stage::Resolution, "resolution"),
        (Stage::Types, "types"),
        (Stage::Restrictions, "restrictions"),
        (Stage::ArkUi, "arkui"),
    ];
    stages
        .iter()
        .filter(|(stage, _)| profile.includes(*stage))
        .map(|(stage, name)| {
            let (status, reason) = match (*stage, api_gate) {
                (Stage::ArkUi, ApiGate::Unavailable) => (
                    "partial",
                    Some(
                        "the SDK indexed no package, so the API-gated ArkUI rules stayed silent"
                            .to_owned(),
                    ),
                ),
                (Stage::ArkUi, ApiGate::UnknownLevel) => (
                    "partial",
                    Some(
                        "the SDK declares no readable API level, so the API-gated ArkUI rules \
                         stayed silent"
                            .to_owned(),
                    ),
                ),
                _ => ("ran", None),
            };
            StageReport {
                name,
                status,
                reason,
            }
        })
        .collect()
}

fn sarif_level(severity: &str) -> &'static str {
    match severity {
        "error" => "error",
        "warning" => "warning",
        _ => "note",
    }
}

/// A project-relative artifact URI, percent-encoded per RFC 3986.
fn uri_for(path: &str) -> String {
    arkts_lsp::text::relative_path_to_uri(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkts_lsp::check::api_gate_name;

    fn context() -> EffectiveContext {
        EffectiveContext {
            project: PathBuf::from("/fixture/project"),
            product: "default".to_owned(),
            build_mode: "debug".to_owned(),
            modules: vec!["entry".to_owned()],
            sdk: SdkReport {
                status: SdkStatus::Resolved,
                root: Some(PathBuf::from("/fixture/sdk")),
                toolchain: Some(ToolchainRef {
                    name: "api-6.0.0.1-ide-1.0".to_owned(),
                    root: PathBuf::from("/fixture/toolchain"),
                }),
                reason: None,
            },
        }
    }

    fn success() -> CheckResult {
        CheckResult {
            context: context(),
            coverage: CoverageReport {
                analysis_modules: vec!["entry".to_owned()],
                files: vec![FileCoverage {
                    path: "entry/src/main/ets/pages/Index.ets".to_owned(),
                    status: "checked",
                }],
                generated_sources: Vec::new(),
                targets: 1,
                checked: 1,
                unreadable: Vec::new(),
                truncated: false,
                input_failures: 0,
                api_gate: api_gate_name(ApiGate::Applied),
                stages: stage_coverage(CheckProfile::Full, ApiGate::Applied),
                config: ConfigCoverage {
                    files: 5,
                    schema: true,
                },
            },
            performance: PerformanceReport {
                elapsed_ms: 1,
                peak_rss_bytes: 1,
            },
            diagnostics: Vec::new(),
            issues: Vec::new(),
            unsupported: UNSUPPORTED.to_vec(),
            fail_on: FailOn::Error,
            outcome: Outcome::Success,
            cancelled: false,
            notices: Vec::new(),
        }
    }

    fn diagnostic(severity: &'static str) -> Diagnostic {
        Diagnostic {
            path: "entry/src/main/ets/pages/Index.ets".to_owned(),
            line: 1,
            column: 24,
            offset: 23,
            severity,
            code: Some(1109),
            rule: "1109".to_owned(),
            message: "Expression expected.".to_owned(),
            source: "arkts",
            span: None,
            excerpt: None,
        }
    }

    #[test]
    fn a_clean_run_renders_an_empty_human_and_short_report() {
        let result = success();
        assert_eq!(result.render(Format::Human), "");
        assert_eq!(result.render(Format::Short), "");
        assert!(result.succeeded());
        assert_eq!(result.exit_code(), EXIT_OK);
    }

    #[test]
    fn one_document_carries_the_backend_policy_context_coverage_and_exit_facts() {
        let document = success().to_json();
        assert_eq!(document["schema"], SCHEMA);
        assert_eq!(document["backend"], "arkts-native");
        assert_eq!(document["policy"]["failOn"], "error");
        assert_eq!(document["policy"]["analysisProfile"], "full");
        assert_eq!(
            document["policy"]["strategyRevision"],
            CHECK_STRATEGY_REVISION
        );
        assert_eq!(document["context"]["product"], "default");
        assert_eq!(document["context"]["buildMode"], "debug");
        assert_eq!(document["context"]["modules"], serde_json::json!(["entry"]));
        assert_eq!(document["context"]["sdk"]["status"], "resolved");
        assert_eq!(document["coverage"]["targets"], 1);
        assert_eq!(document["coverage"]["checked"], 1);
        assert_eq!(document["coverage"]["apiGate"], "applied");
        assert_eq!(document["coverage"]["config"]["files"], 5);
        assert_eq!(document["coverage"]["config"]["schema"], true);
        assert_eq!(document["coverage"]["stages"][0]["name"], "lexicalSyntax");
        assert_eq!(document["coverage"]["stages"][5]["name"], "arkui");
        assert_eq!(document["completeness"]["complete"], true);
        assert_eq!(document["outcome"], "success");
        assert!(document.get("reason").is_none());
        assert!(
            document.get("compile").is_none() && document.get("preparation").is_none(),
            "hapx-check/3 must not carry the removed compile/preparation facts"
        );
        assert_eq!(document["unsupported"], serde_json::json!(UNSUPPORTED));
    }

    #[test]
    fn the_sdk_states_are_distinct_and_not_applicable_is_not_missing() {
        let mut result = success();
        result.context.sdk = SdkReport {
            status: SdkStatus::NotApplicable,
            root: None,
            toolchain: None,
            reason: Some("the run has no ArkTS targets".to_owned()),
        };
        result.coverage.targets = 0;
        result.coverage.checked = 0;
        let document = result.to_json();
        assert_eq!(document["context"]["sdk"]["status"], "notApplicable");
        assert_eq!(
            document["context"]["sdk"]["reason"],
            "the run has no ArkTS targets"
        );

        result.context.sdk = SdkReport {
            status: SdkStatus::Missing,
            root: None,
            toolchain: None,
            reason: Some("no toolchain was found".to_owned()),
        };
        let document = result.to_json();
        assert_eq!(document["context"]["sdk"]["status"], "missing");

        result.context.sdk = SdkReport {
            status: SdkStatus::Unknown,
            root: None,
            toolchain: None,
            reason: Some("the analysis session could not be built".to_owned()),
        };
        let document = result.to_json();
        assert_eq!(document["context"]["sdk"]["status"], "unknown");
    }

    #[test]
    fn a_failed_run_is_complete_and_exit_one() {
        let mut result = success();
        result.diagnostics = vec![diagnostic("error")];
        result.outcome = Outcome::Failed {
            reason: "1 diagnostic(s) at or above --fail-on error".to_owned(),
        };

        assert_eq!(result.exit_code(), EXIT_DIAGNOSTICS);
        assert!(result.is_complete());
        let document = result.to_json();
        assert_eq!(document["outcome"], "failed");
        assert_eq!(document["completeness"]["complete"], true);
        assert_eq!(document["diagnostics"][0]["source"], "arkts");
        assert_eq!(document["diagnostics"][0]["rule"], "1109");

        let sarif: serde_json::Value = serde_json::from_str(&result.render(Format::Sarif)).unwrap();
        assert_eq!(sarif["version"], "2.1.0");
        assert_eq!(
            sarif["runs"][0]["invocations"][0]["executionSuccessful"],
            false
        );
        assert_eq!(sarif["runs"][0]["properties"]["outcome"], "failed");
        assert_eq!(sarif["runs"][0]["properties"]["schema"], SCHEMA);
    }

    #[test]
    fn a_cancelled_or_unfinished_run_is_incomplete_and_exit_three() {
        let mut result = success();
        result.outcome = Outcome::Incomplete {
            reason: "the run was cancelled".to_owned(),
        };
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
        assert!(!result.is_complete());
        let document = result.to_json();
        assert_eq!(document["outcome"], "incomplete");
        assert_eq!(document["completeness"]["complete"], false);
        assert_eq!(document["completeness"]["reason"], "the run was cancelled");
        assert!(result.render(Format::Human).is_empty());
    }

    #[test]
    fn an_incomplete_run_keeps_its_diagnostics_and_never_renders_clean() {
        let mut result = success();
        result.diagnostics = vec![diagnostic("error")];
        result.coverage.truncated = true;
        result.outcome = Outcome::Incomplete {
            reason: "the project load was truncated".to_owned(),
        };
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
        assert_eq!(
            result.render(Format::Human),
            concat!(
                "error[1109]: Expression expected.\n",
                " --> entry/src/main/ets/pages/Index.ets:1:24\n",
                "  |\n",
                "  = note: the diagnostic has no usable source range; only its start position is shown\n",
                "  |\n",
            )
        );
        assert_eq!(
            result.to_json()["diagnostics"][0]["code"],
            serde_json::json!(1109)
        );
    }

    #[test]
    fn fail_on_gates_the_diagnostics_and_none_keeps_an_incomplete_run_incomplete() {
        let mut result = success();
        result.diagnostics = vec![diagnostic("warning")];
        assert_eq!(result.diagnostics_at_or_above(FailOn::None), 0);
        assert_eq!(result.diagnostics_at_or_above(FailOn::Warning), 1);
        assert_eq!(result.diagnostics_at_or_above(FailOn::Error), 0);

        result.diagnostics = vec![diagnostic("error")];
        assert_eq!(result.diagnostics_at_or_above(FailOn::Warning), 1);
        assert_eq!(result.diagnostics_at_or_above(FailOn::Error), 1);

        result.outcome = Outcome::Incomplete {
            reason: "the SDK is missing".to_owned(),
        };
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
    }

    #[test]
    fn diagnostics_render_in_every_text_format_with_the_same_facts() {
        let mut result = success();
        result.diagnostics = vec![diagnostic("error")];

        assert_eq!(
            result.render(Format::Human),
            concat!(
                "error[1109]: Expression expected.\n",
                " --> entry/src/main/ets/pages/Index.ets:1:24\n",
                "  |\n",
                "  = note: the diagnostic has no usable source range; only its start position is shown\n",
                "  |\n",
            )
        );
        assert_eq!(
            result.render(Format::Short),
            "entry/src/main/ets/pages/Index.ets:1:24\n"
        );
        let json = result.render(Format::Json);
        let document: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(document["diagnostics"][0]["code"], 1109);
        assert_eq!(document["diagnostics"][0]["severity"], "error");

        let sarif: serde_json::Value = serde_json::from_str(&result.render(Format::Sarif)).unwrap();
        let sarif_result = &sarif["runs"][0]["results"][0];
        assert_eq!(sarif_result["ruleId"], "1109");
        assert_eq!(sarif_result["level"], "error");
        assert_eq!(sarif_result["message"]["text"], "Expression expected.");
        assert_eq!(
            sarif_result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "entry/src/main/ets/pages/Index.ets"
        );
        assert_eq!(
            sarif_result["locations"][0]["physicalLocation"]["region"]["startColumn"],
            24
        );
    }

    #[test]
    fn an_unavailable_sdk_makes_the_arkui_stage_partial() {
        let stages = stage_coverage(CheckProfile::Full, ApiGate::Unavailable);
        let arkui = stages.iter().find(|stage| stage.name == "arkui").unwrap();
        assert_eq!(arkui.status, "partial");
        assert!(arkui.reason.as_deref().unwrap().contains("SDK"));
        assert!(
            stages
                .iter()
                .filter(|stage| stage.name != "arkui")
                .all(|stage| stage.status == "ran")
        );
    }
}
