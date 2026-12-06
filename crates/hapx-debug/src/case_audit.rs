// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Cross-check the frozen case ledgers used by the real-project LSP audit.
//!
//! The semantic ledger answers one question per raw disagreement. This module
//! adds the collection checks a release audit needs:
//!
//! * every input has a unique, non-empty `caseId`;
//! * the business subset exactly equals the ledger's substantive and unknown
//!   dispositions;
//! * latency breaches stay a separate set and report their overlap with the
//!   answer-difference set;
//! * every business row and latency breach resolves to an Issue owner through a
//!   caller-supplied, reason/category/method map.
//!
//! Reading JSONL and SHA-256 hashing live in the `case_audit` binary. This
//! module is pure so the collection invariants can be tested without the
//! multi-gigabyte recordings.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{jsonl, plan};

/// Schema emitted by this audit.
pub const CASE_AUDIT_SCHEMA: &str = "hapx-debug/case-audit";
/// Schema version emitted by this audit.
pub const CASE_AUDIT_VERSION: u32 = 2;
/// Schema emitted by a provenance manifest.
pub const PROVENANCE_SCHEMA: &str = "hapx-debug/case-audit-provenance";
/// Schema version accepted for a provenance manifest.
pub const PROVENANCE_VERSION: u32 = 1;
/// Maximum number of offending IDs retained in each diagnostic sample.
pub const CASE_AUDIT_SAMPLE_LIMIT: usize = 32;

/// Artifact roles bound by a provenance manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditArtifactRole {
    Ledger,
    Business,
    Latency,
    Categories,
}

/// A frozen manifest that binds case ledgers to one source revision and run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseAuditProvenance {
    pub schema: String,
    pub schema_version: u32,
    pub source: ProvenanceSource,
    pub run_header: ProvenanceRunHeader,
    pub artifacts: Vec<ProvenanceArtifact>,
    pub created_at_ms: u64,
}

/// Source revision and run identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceSource {
    pub git_head: String,
    pub run_id: String,
    pub generated_at_ms: u64,
}

/// Run-header facts that the manifest declares must equal the recorded run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceRunHeader {
    pub path: String,
    pub sha256: String,
    pub schema: String,
    pub schema_version: u32,
    pub plan_version: String,
    pub methods: Vec<String>,
    pub project_fingerprint: String,
    pub selection_fingerprint: String,
}

/// One artifact's role and exact content hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceArtifact {
    pub role: AuditArtifactRole,
    pub path: String,
    pub sha256: String,
}

/// The subset of a recorded run header needed for provenance checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHeaderIdentity {
    pub kind: String,
    pub schema: String,
    pub schema_version: u32,
    pub run_id: String,
    pub generated_at_ms: u64,
    pub plan_version: String,
    pub methods: Vec<String>,
    pub project_fingerprint: String,
    pub selection_fingerprint: String,
}

/// The run header and any parse error observed by the binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHeaderObservation {
    pub metadata: Option<InputMetadata>,
    pub identity: Option<RunHeaderIdentity>,
    pub error: Option<String>,
}

/// One supplied artifact and its observed content identity.
#[derive(Debug, Clone, Copy)]
pub struct ProvenanceArtifactObservation<'a> {
    pub role: AuditArtifactRole,
    pub metadata: &'a InputMetadata,
}

/// Inputs to the pure provenance verifier.
#[derive(Debug, Clone, Copy)]
pub struct ProvenanceInput<'a> {
    pub manifest: Option<&'a CaseAuditProvenance>,
    pub manifest_error: Option<&'a str>,
    pub manifest_metadata: Option<&'a InputMetadata>,
    pub expected_head: Option<&'a str>,
    pub run_header: Option<&'a RunHeaderObservation>,
    pub artifacts: &'a [ProvenanceArtifactObservation<'a>],
}

/// Whether an audit is bound to its frozen run or retained as history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProvenanceStatus {
    Verified,
    HistoricalUnbound,
}

/// One machine-readable provenance check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceCheck {
    pub code: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One provided artifact's binding to the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceArtifactAudit {
    pub role: AuditArtifactRole,
    pub path: String,
    pub sha256: String,
    pub modified_at_ms: u64,
}

/// Provenance facts carried by every audit report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceAudit {
    pub status: ProvenanceStatus,
    pub bound: bool,
    pub current_matrix: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ProvenanceSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<InputMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_header: Option<InputMetadata>,
    pub artifacts: Vec<ProvenanceArtifactAudit>,
    pub passed_checks: u64,
    pub failed_checks: u64,
    pub checks: Vec<ProvenanceCheck>,
}

impl ProvenanceAudit {
    /// Whether every provenance invariant passed.
    pub fn is_verified(&self) -> bool {
        self.bound && self.current_matrix && self.failed_checks == 0
    }
}

/// One row of a semantic or business-difference ledger.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerRecord {
    pub case_id: String,
    #[serde(default)]
    pub ordinal: Option<u64>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub prior_category: Option<String>,
    #[serde(default)]
    pub prior_status: Option<String>,
    #[serde(rename = "class", default)]
    pub class: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// One row from the complete latency-breach set.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyRecord {
    pub case_id: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<f64>,
    #[serde(default)]
    pub official_duration_ms: Option<f64>,
    #[serde(default)]
    pub ratio_to_official: Option<f64>,
}

/// Optional per-case category enrichment for a parent method ledger.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryRecord {
    pub case_id: String,
    #[serde(default)]
    pub method: Option<String>,
    pub category: String,
}

/// A stable identifier carried by every audited row.
pub trait CaseIdentified {
    fn case_id(&self) -> &str;
}

impl CaseIdentified for LedgerRecord {
    fn case_id(&self) -> &str {
        &self.case_id
    }
}

impl CaseIdentified for LatencyRecord {
    fn case_id(&self) -> &str {
        &self.case_id
    }
}

impl CaseIdentified for CategoryRecord {
    fn case_id(&self) -> &str {
        &self.case_id
    }
}

/// Input facts supplied by the streaming JSONL reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMetadata {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub lines: u64,
    pub blank_lines: u64,
    pub modified_at_ms: u64,
}

/// Input and case-set counts after JSONL parsing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputSummary {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub lines: u64,
    pub blank_lines: u64,
    pub records: u64,
    pub unique_case_ids: u64,
    pub duplicate_case_ids: u64,
    pub empty_case_ids: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub duplicate_samples: Vec<String>,
}

/// Metadata for the ledger files read by the command.
#[derive(Debug, Clone)]
pub struct AuditInputs<'a> {
    pub provenance: &'a ProvenanceAudit,
    pub ledger_metadata: &'a InputMetadata,
    pub business_metadata: &'a InputMetadata,
    pub latency_metadata: Option<&'a InputMetadata>,
    pub category_metadata: Option<&'a InputMetadata>,
    pub owner_metadata: Option<&'a InputMetadata>,
    pub ledger: &'a [LedgerRecord],
    pub business: &'a [LedgerRecord],
    pub latency: &'a [LatencyRecord],
    pub categories: &'a [CategoryRecord],
    pub owners: Option<&'a OwnerMap>,
}

/// Issue ownership rules used to prove every unresolved row has an owner.
///
/// Resolution order for an answer difference is category, reason, method
/// fallback, then the global umbrella. A latency breach has no semantic reason,
/// so it uses the method's latency fallback, method fallback, then umbrella.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerMap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub umbrella: Option<String>,
    #[serde(default)]
    pub umbrella_issues: Vec<String>,
    #[serde(default)]
    pub methods: BTreeMap<String, MethodOwners>,
}

/// Ownership rules for one LSP method.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodOwners {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_fallback: Option<String>,
    #[serde(default)]
    pub reasons: BTreeMap<String, String>,
    #[serde(default)]
    pub categories: BTreeMap<String, String>,
}

/// How an owner was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OwnerTier {
    Category,
    Reason,
    Method,
    LatencyMethod,
    Umbrella,
    Unmapped,
}

/// The complete case-collection audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseAuditReport {
    pub schema: String,
    pub version: u32,
    pub provenance: ProvenanceAudit,
    pub inputs: InputSummaries,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_map: Option<InputMetadata>,
    pub sets: SetAudit,
    pub by_method: BTreeMap<String, MethodAudit>,
    pub owners: OwnerAudit,
}

/// The summaries for every input file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputSummaries {
    pub ledger: InputSummary,
    pub business: InputSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency: Option<InputSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub categories: Option<InputSummary>,
}

/// Set relationships and exact business-subset checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAudit {
    pub ledger_cases: u64,
    pub business_cases: u64,
    pub latency_cases: u64,
    pub category_ledger_cases: u64,
    pub expected_business_cases: u64,
    pub missing_business_cases: u64,
    pub extra_business_cases: u64,
    pub business_row_mismatches: u64,
    pub latency_overlap_ledger: u64,
    pub latency_overlap_business: u64,
    pub latency_without_raw_disagreement: u64,
    pub business_missing_required_fields: u64,
    pub latency_missing_required_fields: u64,
    pub category_records_without_ledger_case: u64,
    pub category_ledger_coverage_for_business: u64,
    pub business_without_category_enrichment: u64,
    pub confirmation_pending_cases: u64,
    pub confirmed_cases: u64,
    pub missing_prior_status_cases: u64,
    pub missing_business_samples: Vec<String>,
    pub extra_business_samples: Vec<String>,
    pub business_row_mismatch_samples: Vec<String>,
    pub latency_without_raw_disagreement_samples: Vec<String>,
    pub invalid_business_samples: Vec<String>,
    pub invalid_latency_samples: Vec<String>,
}

impl SetAudit {
    /// Whether every collection invariant is satisfied.
    pub fn is_exact(&self) -> bool {
        self.missing_business_cases == 0
            && self.extra_business_cases == 0
            && self.business_row_mismatches == 0
            && self.business_missing_required_fields == 0
            && self.latency_missing_required_fields == 0
            && self.category_records_without_ledger_case == 0
    }
}

/// Counts for one LSP method.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodAudit {
    pub ledger_records: u64,
    pub business_records: u64,
    pub latency_breaches: u64,
    pub confirmation_pending_records: u64,
    pub classes: BTreeMap<String, u64>,
    pub reasons: BTreeMap<String, u64>,
}

/// Owner coverage across answer differences and latency breaches.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerAudit {
    pub business_cases: u64,
    pub business_owned: u64,
    pub business_unowned: u64,
    pub business_umbrella_only: u64,
    /// Cases whose only owner is a listed umbrella Issue, not a focused child.
    pub business_parent_issue_only: u64,
    pub latency_cases: u64,
    pub latency_owned: u64,
    pub latency_unowned: u64,
    pub by_owner: BTreeMap<String, OwnerCounts>,
    pub business_by_tier: BTreeMap<OwnerTier, u64>,
    pub latency_by_tier: BTreeMap<OwnerTier, u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unowned_business_samples: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unowned_latency_samples: Vec<String>,
}

impl OwnerAudit {
    /// Whether every business and latency row has an Issue owner.
    pub fn has_no_unowned_cases(&self) -> bool {
        self.business_unowned == 0 && self.latency_unowned == 0
    }
}

/// One owner's business and latency counts.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerCounts {
    pub business: u64,
    pub latency: u64,
    pub methods: BTreeMap<String, u64>,
}

/// Audit all input ledgers without changing them.
pub fn audit(inputs: AuditInputs<'_>) -> CaseAuditReport {
    let ledger_index = first_by_case_id(inputs.ledger);
    let business_index = first_by_case_id(inputs.business);
    let latency_index = first_by_case_id(inputs.latency);
    let category_index = first_by_case_id(inputs.categories);

    let ledger_ids: BTreeSet<&str> = ledger_index.keys().copied().collect();
    let business_ids: BTreeSet<&str> = business_index.keys().copied().collect();
    let latency_ids: BTreeSet<&str> = latency_index.keys().copied().collect();
    let category_ids: BTreeSet<&str> = category_index.keys().copied().collect();
    let expected_business_ids: BTreeSet<&str> = inputs
        .ledger
        .iter()
        .filter(|row| is_business_class(row.class.as_deref()))
        .map(|row| row.case_id.as_str())
        .filter(|case_id| !case_id.is_empty())
        .collect();

    let missing_business: Vec<&str> = expected_business_ids
        .difference(&business_ids)
        .copied()
        .take(CASE_AUDIT_SAMPLE_LIMIT)
        .collect();
    let extra_business: Vec<&str> = business_ids
        .difference(&expected_business_ids)
        .copied()
        .take(CASE_AUDIT_SAMPLE_LIMIT)
        .collect();
    let business_row_mismatch_ids: Vec<String> = expected_business_ids
        .intersection(&business_ids)
        .filter_map(|case_id| {
            let ledger = ledger_index.get(case_id)?;
            let business = business_index.get(case_id)?;
            (ledger.method != business.method
                || ledger.class != business.class
                || ledger.reason != business.reason)
                .then(|| (*case_id).to_owned())
        })
        .take(CASE_AUDIT_SAMPLE_LIMIT)
        .collect();
    let latency_without_raw: Vec<&str> = latency_ids
        .difference(&ledger_ids)
        .copied()
        .take(CASE_AUDIT_SAMPLE_LIMIT)
        .collect();
    let category_without_ledger = category_ids.difference(&ledger_ids).count();

    let invalid_business_samples: Vec<String> = inputs
        .business
        .iter()
        .filter(|row| {
            row.case_id.is_empty()
                || nonempty(row.method.as_deref()).is_none()
                || nonempty(row.class.as_deref()).is_none()
                || nonempty(row.reason.as_deref()).is_none()
        })
        .take(CASE_AUDIT_SAMPLE_LIMIT)
        .map(|row| display_case_id(&row.case_id))
        .collect();
    let invalid_business_count = inputs
        .business
        .iter()
        .filter(|row| {
            row.case_id.is_empty()
                || nonempty(row.method.as_deref()).is_none()
                || nonempty(row.class.as_deref()).is_none()
                || nonempty(row.reason.as_deref()).is_none()
        })
        .count();
    let invalid_latency_samples: Vec<String> = inputs
        .latency
        .iter()
        .filter(|row| row.case_id.is_empty() || nonempty(row.method.as_deref()).is_none())
        .take(CASE_AUDIT_SAMPLE_LIMIT)
        .map(|row| display_case_id(&row.case_id))
        .collect();
    let invalid_latency_count = inputs
        .latency
        .iter()
        .filter(|row| row.case_id.is_empty() || nonempty(row.method.as_deref()).is_none())
        .count();

    let business_without_category = business_ids
        .iter()
        .filter(|case_id| !category_index.contains_key(**case_id))
        .count();
    let category_coverage = business_ids
        .iter()
        .filter(|case_id| category_index.contains_key(**case_id))
        .count();
    let confirmation_pending_cases = inputs
        .ledger
        .iter()
        .filter(|row| row.prior_status.as_deref() == Some("needs_case_confirmation"))
        .filter(|row| !row.case_id.is_empty())
        .map(|row| row.case_id.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let confirmed_cases = inputs
        .ledger
        .iter()
        .filter(|row| {
            row.prior_status
                .as_deref()
                .is_some_and(|status| status.starts_with("confirmed_"))
        })
        .filter(|row| !row.case_id.is_empty())
        .map(|row| row.case_id.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let missing_prior_status_cases = inputs
        .ledger
        .iter()
        .filter(|row| nonempty(row.prior_status.as_deref()).is_none())
        .filter(|row| !row.case_id.is_empty())
        .map(|row| row.case_id.as_str())
        .collect::<BTreeSet<_>>()
        .len();

    let sets = SetAudit {
        ledger_cases: usize_to_u64(ledger_ids.len()),
        business_cases: usize_to_u64(business_ids.len()),
        latency_cases: usize_to_u64(latency_ids.len()),
        category_ledger_cases: usize_to_u64(category_ids.len()),
        expected_business_cases: usize_to_u64(expected_business_ids.len()),
        missing_business_cases: u64::try_from(
            expected_business_ids.difference(&business_ids).count(),
        )
        .unwrap_or(u64::MAX),
        extra_business_cases: u64::try_from(
            business_ids.difference(&expected_business_ids).count(),
        )
        .unwrap_or(u64::MAX),
        business_row_mismatches: u64::try_from(
            expected_business_ids
                .intersection(&business_ids)
                .filter(|case_id| {
                    ledger_index
                        .get(**case_id)
                        .zip(business_index.get(**case_id))
                        .is_some_and(|(ledger, business)| {
                            ledger.method != business.method
                                || ledger.class != business.class
                                || ledger.reason != business.reason
                        })
                })
                .count(),
        )
        .unwrap_or(u64::MAX),
        latency_overlap_ledger: usize_to_u64(latency_ids.intersection(&ledger_ids).count()),
        latency_overlap_business: usize_to_u64(latency_ids.intersection(&business_ids).count()),
        latency_without_raw_disagreement: usize_to_u64(latency_ids.difference(&ledger_ids).count()),
        business_missing_required_fields: u64::try_from(invalid_business_count).unwrap_or(u64::MAX),
        latency_missing_required_fields: u64::try_from(invalid_latency_count).unwrap_or(u64::MAX),
        category_records_without_ledger_case: u64::try_from(category_without_ledger)
            .unwrap_or(u64::MAX),
        category_ledger_coverage_for_business: u64::try_from(category_coverage).unwrap_or(u64::MAX),
        business_without_category_enrichment: u64::try_from(business_without_category)
            .unwrap_or(u64::MAX),
        confirmation_pending_cases: u64::try_from(confirmation_pending_cases).unwrap_or(u64::MAX),
        confirmed_cases: u64::try_from(confirmed_cases).unwrap_or(u64::MAX),
        missing_prior_status_cases: u64::try_from(missing_prior_status_cases).unwrap_or(u64::MAX),
        missing_business_samples: missing_business.into_iter().map(str::to_owned).collect(),
        extra_business_samples: extra_business.into_iter().map(str::to_owned).collect(),
        business_row_mismatch_samples: business_row_mismatch_ids,
        latency_without_raw_disagreement_samples: latency_without_raw
            .into_iter()
            .map(str::to_owned)
            .collect(),
        invalid_business_samples,
        invalid_latency_samples,
    };

    let mut by_method = BTreeMap::new();
    for row in inputs.ledger {
        let method = method_name(row.method.as_deref());
        let entry = by_method.entry(method).or_insert_with(MethodAudit::default);
        entry.ledger_records += 1;
        *entry
            .classes
            .entry(class_name(row.class.as_deref()))
            .or_default() += 1;
        *entry
            .reasons
            .entry(reason_name(row.reason.as_deref()))
            .or_default() += 1;
        if row.prior_status.as_deref() == Some("needs_case_confirmation") {
            entry.confirmation_pending_records += 1;
        }
    }
    for row in inputs.business {
        let method = method_name(row.method.as_deref());
        by_method
            .entry(method)
            .or_insert_with(MethodAudit::default)
            .business_records += 1;
    }
    for row in inputs.latency {
        let method = method_name(row.method.as_deref());
        by_method
            .entry(method)
            .or_insert_with(MethodAudit::default)
            .latency_breaches += 1;
    }

    let mut owners = OwnerAudit::default();
    if let Some(map) = inputs.owners {
        audit_owners(
            map,
            inputs.business,
            inputs.latency,
            &category_index,
            &mut owners,
        );
    }

    CaseAuditReport {
        schema: CASE_AUDIT_SCHEMA.to_owned(),
        version: CASE_AUDIT_VERSION,
        provenance: inputs.provenance.clone(),
        inputs: InputSummaries {
            ledger: summarize_input(
                inputs.ledger_metadata,
                inputs.ledger.iter().map(|row| row.case_id.as_str()),
            ),
            business: summarize_input(
                inputs.business_metadata,
                inputs.business.iter().map(|row| row.case_id.as_str()),
            ),
            latency: inputs.latency_metadata.map(|metadata| {
                summarize_input(
                    metadata,
                    inputs.latency.iter().map(|row| row.case_id.as_str()),
                )
            }),
            categories: inputs.category_metadata.map(|metadata| {
                summarize_input(
                    metadata,
                    inputs.categories.iter().map(|row| row.case_id.as_str()),
                )
            }),
        },
        owner_map: inputs.owner_metadata.cloned(),
        sets,
        by_method,
        owners,
    }
}

fn audit_owners(
    map: &OwnerMap,
    business: &[LedgerRecord],
    latency: &[LatencyRecord],
    categories: &BTreeMap<&str, &CategoryRecord>,
    owners: &mut OwnerAudit,
) {
    for row in business {
        owners.business_cases += 1;
        let category = categories
            .get(row.case_id.as_str())
            .map(|record| record.category.as_str());
        let resolved =
            resolve_business_owner(map, row.method.as_deref(), row.reason.as_deref(), category);
        match resolved {
            Some((owner, tier)) => {
                owners.business_owned += 1;
                if tier == OwnerTier::Umbrella {
                    owners.business_umbrella_only += 1;
                }
                if map.umbrella_issues.iter().any(|entry| entry == &owner) {
                    owners.business_parent_issue_only += 1;
                }
                let count = owners.business_by_tier.entry(tier).or_default();
                *count = count.saturating_add(1);
                record_owner(owners, &owner, method_name(row.method.as_deref()), true);
            }
            None => {
                owners.business_unowned += 1;
                if owners.unowned_business_samples.len() < CASE_AUDIT_SAMPLE_LIMIT {
                    owners.unowned_business_samples.push(format!(
                        "{} method={} reason={} category={}",
                        display_case_id(&row.case_id),
                        method_name(row.method.as_deref()),
                        reason_name(row.reason.as_deref()),
                        category.unwrap_or("<none>")
                    ));
                }
            }
        }
    }
    for row in latency {
        owners.latency_cases += 1;
        match resolve_latency_owner(map, row.method.as_deref()) {
            Some((owner, tier)) => {
                owners.latency_owned += 1;
                let count = owners.latency_by_tier.entry(tier).or_default();
                *count = count.saturating_add(1);
                record_owner(owners, &owner, method_name(row.method.as_deref()), false);
            }
            None => {
                owners.latency_unowned += 1;
                if owners.unowned_latency_samples.len() < CASE_AUDIT_SAMPLE_LIMIT {
                    owners.unowned_latency_samples.push(format!(
                        "{} method={}",
                        display_case_id(&row.case_id),
                        method_name(row.method.as_deref())
                    ));
                }
            }
        }
    }
}

fn record_owner(owners: &mut OwnerAudit, owner: &str, method: String, business: bool) {
    let entry = owners.by_owner.entry(owner.to_owned()).or_default();
    if business {
        entry.business += 1;
    } else {
        entry.latency += 1;
    }
    *entry.methods.entry(method).or_default() += 1;
}

fn resolve_business_owner(
    map: &OwnerMap,
    method: Option<&str>,
    reason: Option<&str>,
    category: Option<&str>,
) -> Option<(String, OwnerTier)> {
    let method = nonempty(method)?;
    if let (Some(category), Some(rules)) = (category, map.methods.get(method))
        && let Some(owner) = rules.categories.get(category)
    {
        return Some((owner.clone(), OwnerTier::Category));
    }
    if let (Some(reason), Some(rules)) = (reason, map.methods.get(method))
        && let Some(owner) = rules.reasons.get(reason)
    {
        return Some((owner.clone(), OwnerTier::Reason));
    }
    if let Some(owner) = map
        .methods
        .get(method)
        .and_then(|rules| rules.fallback.as_ref())
    {
        return Some((owner.clone(), OwnerTier::Method));
    }
    map.umbrella
        .as_ref()
        .cloned()
        .map(|owner| (owner, OwnerTier::Umbrella))
}

fn resolve_latency_owner(map: &OwnerMap, method: Option<&str>) -> Option<(String, OwnerTier)> {
    let method = nonempty(method)?;
    if let Some(owner) = map
        .methods
        .get(method)
        .and_then(|rules| rules.latency_fallback.as_ref())
    {
        return Some((owner.clone(), OwnerTier::LatencyMethod));
    }
    if let Some(owner) = map
        .methods
        .get(method)
        .and_then(|rules| rules.fallback.as_ref())
    {
        return Some((owner.clone(), OwnerTier::Method));
    }
    map.umbrella
        .as_ref()
        .cloned()
        .map(|owner| (owner, OwnerTier::Umbrella))
}

fn summarize_input<'a>(
    metadata: &InputMetadata,
    case_ids: impl Iterator<Item = &'a str>,
) -> InputSummary {
    let mut counts = BTreeMap::<&str, u64>::new();
    let mut empty = 0u64;
    let mut records = 0u64;
    for case_id in case_ids {
        records += 1;
        if case_id.is_empty() {
            empty += 1;
        } else {
            *counts.entry(case_id).or_default() += 1;
        }
    }
    let duplicate_case_ids = counts.values().filter(|count| **count > 1).count();
    let duplicate_samples = counts
        .iter()
        .filter(|(_, count)| **count > 1)
        .take(CASE_AUDIT_SAMPLE_LIMIT)
        .map(|(case_id, count)| format!("{case_id} x{count}"))
        .collect();
    InputSummary {
        path: metadata.path.clone(),
        bytes: metadata.bytes,
        sha256: metadata.sha256.clone(),
        lines: metadata.lines,
        blank_lines: metadata.blank_lines,
        records,
        unique_case_ids: usize_to_u64(counts.len()),
        duplicate_case_ids: usize_to_u64(duplicate_case_ids),
        empty_case_ids: empty,
        duplicate_samples,
    }
}

fn first_by_case_id<T: CaseIdentified>(rows: &[T]) -> BTreeMap<&str, &T> {
    let mut output = BTreeMap::new();
    for row in rows {
        let case_id = row.case_id();
        if case_id.is_empty() {
            continue;
        }
        output.entry(case_id).or_insert(row);
    }
    output
}

fn is_business_class(class: Option<&str>) -> bool {
    matches!(class, Some("substantive") | Some("unknown"))
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

fn method_name(value: Option<&str>) -> String {
    nonempty(value).unwrap_or("<missing-method>").to_owned()
}

fn class_name(value: Option<&str>) -> String {
    nonempty(value).unwrap_or("<missing-class>").to_owned()
}

fn reason_name(value: Option<&str>) -> String {
    nonempty(value).unwrap_or("<missing-reason>").to_owned()
}

fn display_case_id(value: &str) -> String {
    if value.is_empty() {
        "<empty-case-id>".to_owned()
    } else {
        value.to_owned()
    }
}

fn usize_to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// Verify source, run-header, artifact, fingerprint and timestamp provenance.
///
/// A missing manifest or any mismatch yields a historical audit. The binary
/// decides whether that result is accepted (`--allow-unbound`) or rejected.
pub fn audit_provenance(input: ProvenanceInput<'_>) -> ProvenanceAudit {
    let mut checks = Vec::new();
    let Some(manifest) = input.manifest else {
        let (code, detail) = input.manifest_error.map_or_else(
            || {
                (
                    "manifest.present",
                    "no provenance manifest was supplied".to_owned(),
                )
            },
            |error| ("manifest.readable", error.to_owned()),
        );
        push_check(&mut checks, code, false, Some(detail));
        return ProvenanceAudit {
            status: ProvenanceStatus::HistoricalUnbound,
            bound: false,
            current_matrix: false,
            warning: Some(
                "HISTORICAL UNBOUND AUDIT: do not report this result as a current matrix"
                    .to_owned(),
            ),
            expected_head: input.expected_head.map(str::to_owned),
            source: None,
            manifest: input.manifest_metadata.cloned(),
            run_header: input.run_header.and_then(|header| header.metadata.clone()),
            artifacts: provenance_artifacts(input.artifacts),
            passed_checks: 0,
            failed_checks: 1,
            checks,
        };
    };

    push_check(
        &mut checks,
        "manifest.schema",
        manifest.schema == PROVENANCE_SCHEMA,
        Some(format!(
            "manifest schema is {:?}, expected {PROVENANCE_SCHEMA:?}",
            manifest.schema
        )),
    );
    push_check(
        &mut checks,
        "manifest.schema_version",
        manifest.schema_version == PROVENANCE_VERSION,
        Some(format!(
            "manifest schemaVersion is {}, expected {PROVENANCE_VERSION}",
            manifest.schema_version
        )),
    );
    push_check(
        &mut checks,
        "manifest.created_at",
        manifest.created_at_ms > 0,
        Some("manifest createdAtMs must be greater than zero".to_owned()),
    );
    push_check(
        &mut checks,
        "manifest.metadata_present",
        input.manifest_metadata.is_some(),
        Some("the provenance manifest file metadata is missing".to_owned()),
    );

    let expected_head = input.expected_head;
    push_check(
        &mut checks,
        "source.expected_head_present",
        expected_head.is_some_and(is_git_head),
        Some("--expected-head must be a 40-character hexadecimal Git SHA".to_owned()),
    );
    push_check(
        &mut checks,
        "source.git_head_format",
        is_git_head(&manifest.source.git_head),
        Some("manifest source.gitHead must be a 40-character hexadecimal Git SHA".to_owned()),
    );
    push_check(
        &mut checks,
        "source.git_head_match",
        expected_head == Some(manifest.source.git_head.as_str()),
        Some(format!(
            "expected head {:?} does not equal manifest source.gitHead {:?}",
            expected_head.unwrap_or("<missing>"),
            manifest.source.git_head
        )),
    );
    push_check(
        &mut checks,
        "source.run_id",
        !manifest.source.run_id.is_empty(),
        Some("manifest source.runId must not be empty".to_owned()),
    );
    push_check(
        &mut checks,
        "source.generated_at",
        manifest.source.generated_at_ms > 0,
        Some("manifest source.generatedAtMs must be greater than zero".to_owned()),
    );

    let run_header = input.run_header;
    let header_metadata = run_header.and_then(|header| header.metadata.as_ref());
    let identity = run_header.and_then(|header| header.identity.as_ref());
    if let Some(error) = run_header.and_then(|header| header.error.as_deref()) {
        push_check(
            &mut checks,
            "run_header.readable",
            false,
            Some(error.to_owned()),
        );
    } else {
        push_check(&mut checks, "run_header.readable", identity.is_some(), None);
    }
    push_check(
        &mut checks,
        "run_header.sha256",
        header_metadata.is_some_and(|metadata| metadata.sha256 == manifest.run_header.sha256),
        Some("run-header file SHA-256 does not equal the provenance manifest".to_owned()),
    );
    push_check(
        &mut checks,
        "run_header.path",
        !manifest.run_header.path.is_empty(),
        Some("manifest runHeader.path must not be empty".to_owned()),
    );

    if let Some(identity) = identity {
        push_check(
            &mut checks,
            "run_header.type",
            identity.kind == "run",
            Some(format!(
                "run header type is {:?}, expected \"run\"",
                identity.kind
            )),
        );
        push_check(
            &mut checks,
            "run_header.schema",
            identity.schema == manifest.run_header.schema && identity.schema == jsonl::SCHEMA,
            Some(format!(
                "run header schema {:?} does not match manifest {:?} / expected {:?}",
                identity.schema,
                manifest.run_header.schema,
                jsonl::SCHEMA
            )),
        );
        push_check(
            &mut checks,
            "run_header.schema_version",
            identity.schema_version == manifest.run_header.schema_version
                && identity.schema_version == jsonl::SCHEMA_VERSION,
            Some(format!(
                "run header schemaVersion {} does not match manifest {} / expected {}",
                identity.schema_version,
                manifest.run_header.schema_version,
                jsonl::SCHEMA_VERSION
            )),
        );
        push_check(
            &mut checks,
            "run_header.run_id",
            identity.run_id == manifest.source.run_id,
            Some(format!(
                "run header runId {:?} does not match manifest source.runId {:?}",
                identity.run_id, manifest.source.run_id
            )),
        );
        push_check(
            &mut checks,
            "run_header.generated_at",
            identity.generated_at_ms == manifest.source.generated_at_ms,
            Some(format!(
                "run header generatedAtMs {} does not match manifest source.generatedAtMs {}",
                identity.generated_at_ms, manifest.source.generated_at_ms
            )),
        );
        push_check(
            &mut checks,
            "run_header.plan_version",
            identity.plan_version == manifest.run_header.plan_version
                && identity.plan_version == plan::PLAN_VERSION,
            Some(format!(
                "run header plan version {:?} does not match manifest {:?} / expected {:?}",
                identity.plan_version,
                manifest.run_header.plan_version,
                plan::PLAN_VERSION
            )),
        );

        let manifest_methods: BTreeSet<&str> = manifest
            .run_header
            .methods
            .iter()
            .map(String::as_str)
            .collect();
        let run_methods: BTreeSet<&str> = identity.methods.iter().map(String::as_str).collect();
        let method_counts_are_unique = manifest_methods.len() == manifest.run_header.methods.len()
            && run_methods.len() == identity.methods.len();
        push_check(
            &mut checks,
            "run_header.methods_unique",
            method_counts_are_unique,
            Some("run-header and manifest method lists must not contain duplicates".to_owned()),
        );
        push_check(
            &mut checks,
            "run_header.methods_nonempty",
            !manifest_methods.is_empty(),
            Some("the run header method set must not be empty".to_owned()),
        );
        push_check(
            &mut checks,
            "run_header.methods",
            manifest_methods == run_methods,
            Some(format!(
                "manifest methods {manifest_methods:?} do not equal run-header methods {run_methods:?}"
            )),
        );
        push_check(
            &mut checks,
            "run_header.project_fingerprint",
            !identity.project_fingerprint.is_empty()
                && identity.project_fingerprint == manifest.run_header.project_fingerprint,
            Some("run-header project fingerprint does not match the manifest".to_owned()),
        );
        push_check(
            &mut checks,
            "run_header.selection_fingerprint",
            !identity.selection_fingerprint.is_empty()
                && identity.selection_fingerprint == manifest.run_header.selection_fingerprint,
            Some("run-header selection fingerprint does not match the manifest".to_owned()),
        );
    } else {
        push_check(
            &mut checks,
            "run_header.identity",
            false,
            Some("run-header identity could not be parsed".to_owned()),
        );
    }

    let manifest_roles: BTreeSet<AuditArtifactRole> = manifest
        .artifacts
        .iter()
        .map(|artifact| artifact.role)
        .collect();
    let observed_roles: BTreeSet<AuditArtifactRole> = input
        .artifacts
        .iter()
        .map(|artifact| artifact.role)
        .collect();
    push_check(
        &mut checks,
        "artifacts.roles_unique",
        manifest_roles.len() == manifest.artifacts.len()
            && observed_roles.len() == input.artifacts.len(),
        Some("manifest and observed artifact roles must be unique".to_owned()),
    );
    push_check(
        &mut checks,
        "artifacts.roles_exact",
        manifest_roles == observed_roles,
        Some(format!(
            "manifest artifact roles {manifest_roles:?} do not equal supplied roles {observed_roles:?}"
        )),
    );

    let observations: BTreeMap<AuditArtifactRole, &InputMetadata> = input
        .artifacts
        .iter()
        .map(|artifact| (artifact.role, artifact.metadata))
        .collect();
    for artifact in &manifest.artifacts {
        let role_name = artifact_role_name(artifact.role);
        let observed = observations.get(&artifact.role).copied();
        push_check(
            &mut checks,
            &format!("artifacts.{role_name}.sha256"),
            observed.is_some_and(|metadata| {
                metadata.sha256 == artifact.sha256 && metadata.path == artifact.path
            }),
            Some(format!(
                "{role_name} artifact path/SHA-256 does not match the provenance manifest"
            )),
        );
        push_check(
            &mut checks,
            &format!("artifacts.{role_name}.path"),
            !artifact.path.is_empty(),
            Some(format!("{role_name} artifact path must not be empty")),
        );
    }

    let mut latest_artifact_ms = manifest.source.generated_at_ms;
    for artifact in input.artifacts {
        latest_artifact_ms = latest_artifact_ms.max(artifact.metadata.modified_at_ms);
        let role_name = artifact_role_name(artifact.role);
        push_check(
            &mut checks,
            &format!("artifacts.{role_name}.modified_after_run"),
            artifact.metadata.modified_at_ms >= manifest.source.generated_at_ms,
            Some(format!(
                "{role_name} artifact mtime {} is earlier than run generation {}",
                artifact.metadata.modified_at_ms, manifest.source.generated_at_ms
            )),
        );
    }
    if let Some(metadata) = header_metadata {
        latest_artifact_ms = latest_artifact_ms.max(metadata.modified_at_ms);
        push_check(
            &mut checks,
            "run_header.modified_after_run",
            metadata.modified_at_ms >= manifest.source.generated_at_ms,
            Some(format!(
                "run-header mtime {} is earlier than run generation {}",
                metadata.modified_at_ms, manifest.source.generated_at_ms
            )),
        );
    }
    push_check(
        &mut checks,
        "manifest.created_after_artifacts",
        manifest.created_at_ms >= latest_artifact_ms,
        Some(format!(
            "manifest createdAtMs {} is earlier than artifact/run time {latest_artifact_ms}",
            manifest.created_at_ms
        )),
    );
    if let Some(metadata) = input.manifest_metadata {
        push_check(
            &mut checks,
            "manifest.modified_after_artifacts",
            metadata.modified_at_ms >= latest_artifact_ms,
            Some(format!(
                "manifest mtime {} is earlier than artifact/run time {latest_artifact_ms}",
                metadata.modified_at_ms
            )),
        );
    }

    finish_provenance(input, manifest, checks)
}

fn finish_provenance(
    input: ProvenanceInput<'_>,
    manifest: &CaseAuditProvenance,
    checks: Vec<ProvenanceCheck>,
) -> ProvenanceAudit {
    let verified = checks.iter().all(|check| check.passed);
    let status = if verified {
        ProvenanceStatus::Verified
    } else {
        ProvenanceStatus::HistoricalUnbound
    };
    ProvenanceAudit {
        status,
        bound: verified,
        current_matrix: verified,
        warning: (!verified).then(|| {
            "HISTORICAL UNBOUND AUDIT: do not report this result as a current matrix".to_owned()
        }),
        expected_head: input.expected_head.map(str::to_owned),
        source: Some(manifest.source.clone()),
        manifest: input.manifest_metadata.cloned(),
        run_header: input.run_header.and_then(|header| header.metadata.clone()),
        artifacts: provenance_artifacts(input.artifacts),
        passed_checks: usize_to_u64(checks.iter().filter(|check| check.passed).count()),
        failed_checks: usize_to_u64(checks.iter().filter(|check| !check.passed).count()),
        checks,
    }
}

fn provenance_artifacts(
    artifacts: &[ProvenanceArtifactObservation<'_>],
) -> Vec<ProvenanceArtifactAudit> {
    artifacts
        .iter()
        .map(|artifact| ProvenanceArtifactAudit {
            role: artifact.role,
            path: artifact.metadata.path.clone(),
            sha256: artifact.metadata.sha256.clone(),
            modified_at_ms: artifact.metadata.modified_at_ms,
        })
        .collect()
}

fn push_check(checks: &mut Vec<ProvenanceCheck>, code: &str, passed: bool, detail: Option<String>) {
    checks.push(ProvenanceCheck {
        code: code.to_owned(),
        passed,
        detail: if passed { None } else { detail },
    });
}

fn artifact_role_name(role: AuditArtifactRole) -> &'static str {
    match role {
        AuditArtifactRole::Ledger => "ledger",
        AuditArtifactRole::Business => "business",
        AuditArtifactRole::Latency => "latency",
        AuditArtifactRole::Categories => "categories",
    }
}

fn is_git_head(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "e3cd85afdaab2248f97f4a361be5f19c55d825e5";

    fn metadata(path: &str) -> InputMetadata {
        InputMetadata {
            path: path.to_owned(),
            bytes: 128,
            sha256: "abc".to_owned(),
            lines: 4,
            blank_lines: 0,
            modified_at_ms: 1,
        }
    }

    fn unbound_provenance() -> ProvenanceAudit {
        audit_provenance(ProvenanceInput {
            manifest: None,
            manifest_error: None,
            manifest_metadata: None,
            expected_head: None,
            run_header: None,
            artifacts: &[],
        })
    }

    struct ProvenanceFixture {
        manifest: CaseAuditProvenance,
        manifest_metadata: InputMetadata,
        run_header: RunHeaderObservation,
        ledger_metadata: InputMetadata,
        business_metadata: InputMetadata,
    }

    impl ProvenanceFixture {
        fn new() -> Self {
            let mut manifest_metadata = metadata("manifest.json");
            manifest_metadata.modified_at_ms = 1_200;
            let mut ledger_metadata = metadata("ledger.jsonl");
            ledger_metadata.sha256 = "ledger-sha".to_owned();
            ledger_metadata.modified_at_ms = 1_100;
            let mut business_metadata = metadata("business.jsonl");
            business_metadata.sha256 = "business-sha".to_owned();
            business_metadata.modified_at_ms = 1_100;
            let mut header_metadata = metadata("compare.jsonl");
            header_metadata.sha256 = "run-header-sha".to_owned();
            header_metadata.modified_at_ms = 1_050;
            Self {
                manifest: CaseAuditProvenance {
                    schema: PROVENANCE_SCHEMA.to_owned(),
                    schema_version: PROVENANCE_VERSION,
                    source: ProvenanceSource {
                        git_head: HEAD.to_owned(),
                        run_id: "run-1".to_owned(),
                        generated_at_ms: 1_000,
                    },
                    run_header: ProvenanceRunHeader {
                        path: "compare.jsonl".to_owned(),
                        sha256: "run-header-sha".to_owned(),
                        schema: jsonl::SCHEMA.to_owned(),
                        schema_version: jsonl::SCHEMA_VERSION,
                        plan_version: plan::PLAN_VERSION.to_owned(),
                        methods: vec!["textDocument/documentSymbol".to_owned()],
                        project_fingerprint: "project-sha".to_owned(),
                        selection_fingerprint: "selection-sha".to_owned(),
                    },
                    artifacts: vec![
                        ProvenanceArtifact {
                            role: AuditArtifactRole::Ledger,
                            path: "ledger.jsonl".to_owned(),
                            sha256: "ledger-sha".to_owned(),
                        },
                        ProvenanceArtifact {
                            role: AuditArtifactRole::Business,
                            path: "business.jsonl".to_owned(),
                            sha256: "business-sha".to_owned(),
                        },
                    ],
                    created_at_ms: 1_200,
                },
                manifest_metadata,
                run_header: RunHeaderObservation {
                    metadata: Some(header_metadata),
                    identity: Some(RunHeaderIdentity {
                        kind: "run".to_owned(),
                        schema: jsonl::SCHEMA.to_owned(),
                        schema_version: jsonl::SCHEMA_VERSION,
                        run_id: "run-1".to_owned(),
                        generated_at_ms: 1_000,
                        plan_version: plan::PLAN_VERSION.to_owned(),
                        methods: vec!["textDocument/documentSymbol".to_owned()],
                        project_fingerprint: "project-sha".to_owned(),
                        selection_fingerprint: "selection-sha".to_owned(),
                    }),
                    error: None,
                },
                ledger_metadata,
                business_metadata,
            }
        }

        fn verify_with_head(&self, expected_head: Option<&str>) -> ProvenanceAudit {
            let artifacts = [
                ProvenanceArtifactObservation {
                    role: AuditArtifactRole::Ledger,
                    metadata: &self.ledger_metadata,
                },
                ProvenanceArtifactObservation {
                    role: AuditArtifactRole::Business,
                    metadata: &self.business_metadata,
                },
            ];
            audit_provenance(ProvenanceInput {
                manifest: Some(&self.manifest),
                manifest_error: None,
                manifest_metadata: Some(&self.manifest_metadata),
                expected_head,
                run_header: Some(&self.run_header),
                artifacts: &artifacts,
            })
        }

        fn verify(&self) -> ProvenanceAudit {
            self.verify_with_head(Some(HEAD))
        }
    }

    fn assert_check_failed(report: &ProvenanceAudit, code: &str) {
        assert!(!report.bound, "{code} unexpectedly left the audit bound");
        assert!(!report.current_matrix);
        assert_eq!(report.status, ProvenanceStatus::HistoricalUnbound);
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.code == code && !check.passed),
            "missing failed check {code}: {:?}",
            report.checks
        );
    }

    fn ledger(case_id: &str, method: &str, class: &str, reason: &str) -> LedgerRecord {
        LedgerRecord {
            case_id: case_id.to_owned(),
            ordinal: None,
            method: Some(method.to_owned()),
            file: None,
            prior_category: None,
            prior_status: None,
            class: Some(class.to_owned()),
            reason: Some(reason.to_owned()),
        }
    }

    fn latency(case_id: &str, method: &str) -> LatencyRecord {
        LatencyRecord {
            case_id: case_id.to_owned(),
            method: Some(method.to_owned()),
            duration_ms: Some(31.0),
            official_duration_ms: Some(1.0),
            ratio_to_official: Some(31.0),
        }
    }

    #[test]
    fn the_business_set_is_the_substantive_and_unknown_ledger_set() {
        let ledger_metadata = metadata("ledger.jsonl");
        let business_metadata = metadata("business.jsonl");
        let latency_metadata = metadata("latency.jsonl");
        let ledger_rows = vec![
            ledger("a", "textDocument/hover", "substantive", "code-differs"),
            ledger("b", "textDocument/hover", "equivalent", "unpacked-hover"),
            ledger(
                "c",
                "textDocument/completion",
                "unknown",
                "edit-form-differs",
            ),
        ];
        let business_rows = vec![ledger_rows[0].clone(), ledger_rows[2].clone()];
        let latency_rows = vec![
            latency("a", "textDocument/hover"),
            latency("d", "textDocument/references"),
        ];
        let owners = OwnerMap {
            umbrella: None,
            umbrella_issues: Vec::new(),
            methods: BTreeMap::from([
                (
                    "textDocument/hover".to_owned(),
                    MethodOwners {
                        fallback: Some("".to_owned()),
                        latency_fallback: Some("".to_owned()),
                        ..MethodOwners::default()
                    },
                ),
                (
                    "textDocument/completion".to_owned(),
                    MethodOwners {
                        fallback: Some("".to_owned()),
                        latency_fallback: Some("".to_owned()),
                        ..MethodOwners::default()
                    },
                ),
                (
                    "textDocument/references".to_owned(),
                    MethodOwners {
                        latency_fallback: Some("".to_owned()),
                        ..MethodOwners::default()
                    },
                ),
            ]),
        };
        let provenance = unbound_provenance();
        let report = audit(AuditInputs {
            provenance: &provenance,
            ledger_metadata: &ledger_metadata,
            business_metadata: &business_metadata,
            latency_metadata: Some(&latency_metadata),
            category_metadata: None,
            owner_metadata: None,
            ledger: &ledger_rows,
            business: &business_rows,
            latency: &latency_rows,
            categories: &[],
            owners: Some(&owners),
        });
        assert!(report.sets.is_exact());
        assert_eq!(report.sets.expected_business_cases, 2);
        assert_eq!(report.sets.latency_overlap_ledger, 1);
        assert_eq!(report.sets.latency_without_raw_disagreement, 1);
        assert_eq!(report.owners.business_owned, 2);
        assert_eq!(report.owners.business_unowned, 0);
        assert_eq!(report.owners.latency_owned, 2);
        assert_eq!(report.owners.latency_unowned, 0);
        assert_eq!(report.by_method["textDocument/hover"].ledger_records, 2);
    }

    #[test]
    fn category_ownership_precedes_reason_and_method_fallbacks() {
        let map = OwnerMap {
            umbrella: Some("".to_owned()),
            umbrella_issues: vec!["".to_owned()],
            methods: BTreeMap::from([(
                "textDocument/completion".to_owned(),
                MethodOwners {
                    fallback: Some("".to_owned()),
                    reasons: BTreeMap::from([("disjoint-labels".to_owned(), "".to_owned())]),
                    categories: BTreeMap::from([("import-binding".to_owned(), "".to_owned())]),
                    ..MethodOwners::default()
                },
            )]),
        };
        assert_eq!(
            resolve_business_owner(
                &map,
                Some("textDocument/completion"),
                Some("disjoint-labels"),
                Some("import-binding")
            ),
            Some(("".to_owned(), OwnerTier::Category))
        );
        assert_eq!(
            resolve_business_owner(
                &map,
                Some("textDocument/completion"),
                Some("disjoint-labels"),
                None
            ),
            Some(("".to_owned(), OwnerTier::Reason))
        );
    }

    #[test]
    fn duplicate_and_missing_identity_are_reported_without_panicking() {
        let ledger_metadata = metadata("ledger.jsonl");
        let business_metadata = metadata("business.jsonl");
        let ledger_rows = vec![
            ledger("a", "hover", "substantive", "code-differs"),
            ledger("a", "hover", "substantive", "code-differs"),
            ledger("", "hover", "substantive", "missing-native"),
        ];
        let business_rows = vec![ledger("a", "hover", "substantive", "code-differs")];
        let provenance = unbound_provenance();
        let report = audit(AuditInputs {
            provenance: &provenance,
            ledger_metadata: &ledger_metadata,
            business_metadata: &business_metadata,
            latency_metadata: None,
            category_metadata: None,
            owner_metadata: None,
            ledger: &ledger_rows,
            business: &business_rows,
            latency: &[],
            categories: &[],
            owners: None,
        });
        assert_eq!(report.inputs.ledger.records, 3);
        assert_eq!(report.inputs.ledger.unique_case_ids, 1);
        assert_eq!(report.inputs.ledger.duplicate_case_ids, 1);
        assert_eq!(report.inputs.ledger.empty_case_ids, 1);
        assert_eq!(report.sets.missing_business_cases, 0);
        assert_eq!(report.owners.business_cases, 0);
    }

    #[test]
    fn a_whitelist_of_resolved_classes_does_not_turn_into_business_work() {
        let ledger_metadata = metadata("ledger.jsonl");
        let business_metadata = metadata("business.jsonl");
        let rows = vec![
            ledger(
                "a",
                "textDocument/definition",
                "equivalent",
                "same-target-identity",
            ),
            ledger(
                "b",
                "textDocument/definition",
                "representational",
                "wire-shape",
            ),
            ledger(
                "c",
                "textDocument/definition",
                "toolchain",
                "toolchain-resolution",
            ),
        ];
        let provenance = unbound_provenance();
        let report = audit(AuditInputs {
            provenance: &provenance,
            ledger_metadata: &ledger_metadata,
            business_metadata: &business_metadata,
            latency_metadata: None,
            category_metadata: None,
            owner_metadata: None,
            ledger: &rows,
            business: &[],
            latency: &[],
            categories: &[],
            owners: None,
        });
        assert!(report.sets.is_exact());
        assert_eq!(report.sets.expected_business_cases, 0);
        assert_eq!(
            report.by_method["textDocument/definition"].ledger_records,
            3
        );
    }

    #[test]
    fn pending_and_confirmed_prior_status_are_counted_independently() {
        let ledger_metadata = metadata("ledger.jsonl");
        let business_metadata = metadata("business.jsonl");
        let mut pending = ledger(
            "a",
            "textDocument/completion",
            "substantive",
            "different-labels",
        );
        pending.prior_status = Some("needs_case_confirmation".to_owned());
        let mut confirmed = ledger(
            "b",
            "textDocument/hover",
            "equivalent",
            "empty-representation",
        );
        confirmed.prior_status = Some("confirmed_empty_equivalent".to_owned());
        let missing = ledger(
            "c",
            "textDocument/definition",
            "toolchain",
            "toolchain-resolution",
        );
        let rows = vec![pending.clone(), confirmed, missing];
        let provenance = unbound_provenance();
        let report = audit(AuditInputs {
            provenance: &provenance,
            ledger_metadata: &ledger_metadata,
            business_metadata: &business_metadata,
            latency_metadata: None,
            category_metadata: None,
            owner_metadata: None,
            ledger: &rows,
            business: &[pending],
            latency: &[],
            categories: &[],
            owners: None,
        });
        assert_eq!(report.sets.confirmation_pending_cases, 1);
        assert_eq!(report.sets.confirmed_cases, 1);
        assert_eq!(report.sets.missing_prior_status_cases, 1);
        assert_eq!(
            report.by_method["textDocument/completion"].confirmation_pending_records,
            1
        );
    }

    #[test]
    fn matching_provenance_binds_the_audit_to_the_expected_source_and_run() {
        let fixture = ProvenanceFixture::new();
        let report = fixture.verify();
        assert!(report.is_verified());
        assert_eq!(report.status, ProvenanceStatus::Verified);
        assert!(report.bound);
        assert!(report.current_matrix);
        assert_eq!(report.expected_head.as_deref(), Some(HEAD));
        assert_eq!(
            report.source.as_ref().map(|source| source.run_id.as_str()),
            Some("run-1")
        );
        assert_eq!(report.failed_checks, 0);
        assert!(report.warning.is_none());
    }

    #[test]
    fn a_missing_manifest_is_historical_and_never_a_current_matrix() {
        let report = unbound_provenance();
        assert_check_failed(&report, "manifest.present");
        assert!(report.source.is_none());
        assert!(
            report
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("HISTORICAL UNBOUND"))
        );
    }

    #[test]
    fn an_expected_head_is_required_and_must_match_the_manifest() {
        let fixture = ProvenanceFixture::new();
        let missing = fixture.verify_with_head(None);
        assert_check_failed(&missing, "source.expected_head_present");
        let mismatched = fixture.verify_with_head(Some(&"0".repeat(40)));
        assert_check_failed(&mismatched, "source.git_head_match");
    }

    #[test]
    fn run_header_sha_and_identity_mismatches_are_rejected() {
        let mut fixture = ProvenanceFixture::new();
        fixture.manifest.run_header.sha256 = "other-sha".to_owned();
        assert_check_failed(&fixture.verify(), "run_header.sha256");

        let mut fixture = ProvenanceFixture::new();
        fixture.manifest.source.run_id = "other-run".to_owned();
        assert_check_failed(&fixture.verify(), "run_header.run_id");

        let mut fixture = ProvenanceFixture::new();
        fixture.run_header.metadata.as_mut().unwrap().modified_at_ms = 999;
        assert_check_failed(&fixture.verify(), "run_header.modified_after_run");
    }

    #[test]
    fn artifact_role_path_and_sha_must_match_the_manifest() {
        let mut fixture = ProvenanceFixture::new();
        fixture.business_metadata.sha256 = "mixed-run-sha".to_owned();
        assert_check_failed(&fixture.verify(), "artifacts.business.sha256");

        let mut fixture = ProvenanceFixture::new();
        fixture.business_metadata.path = "mixed-business.jsonl".to_owned();
        assert_check_failed(&fixture.verify(), "artifacts.business.sha256");

        let mut fixture = ProvenanceFixture::new();
        fixture.manifest.artifacts.pop();
        assert_check_failed(&fixture.verify(), "artifacts.roles_exact");
    }

    #[test]
    fn a_malformed_run_header_does_not_hide_artifact_mismatches() {
        let mut fixture = ProvenanceFixture::new();
        fixture.run_header.identity = None;
        fixture.run_header.error = Some("malformed run header".to_owned());
        fixture.business_metadata.sha256 = "mixed-run-sha".to_owned();
        let report = fixture.verify();
        assert_check_failed(&report, "run_header.identity");
        assert_check_failed(&report, "artifacts.business.sha256");
    }

    #[test]
    fn run_schema_version_plan_methods_and_fingerprints_are_rejected_independently() {
        let mut fixture = ProvenanceFixture::new();
        fixture.run_header.identity.as_mut().unwrap().schema_version = 1;
        assert_check_failed(&fixture.verify(), "run_header.schema_version");

        let mut fixture = ProvenanceFixture::new();
        fixture.run_header.identity.as_mut().unwrap().plan_version = "old-plan".to_owned();
        assert_check_failed(&fixture.verify(), "run_header.plan_version");

        let mut fixture = ProvenanceFixture::new();
        fixture.run_header.identity.as_mut().unwrap().methods =
            vec!["textDocument/hover".to_owned()];
        assert_check_failed(&fixture.verify(), "run_header.methods");

        let mut fixture = ProvenanceFixture::new();
        fixture
            .run_header
            .identity
            .as_mut()
            .unwrap()
            .project_fingerprint = "other-project".to_owned();
        assert_check_failed(&fixture.verify(), "run_header.project_fingerprint");

        let mut fixture = ProvenanceFixture::new();
        fixture
            .run_header
            .identity
            .as_mut()
            .unwrap()
            .selection_fingerprint = "other-selection".to_owned();
        assert_check_failed(&fixture.verify(), "run_header.selection_fingerprint");
    }

    #[test]
    fn artifact_and_manifest_time_order_is_enforced() {
        let mut fixture = ProvenanceFixture::new();
        fixture.ledger_metadata.modified_at_ms = 999;
        assert_check_failed(&fixture.verify(), "artifacts.ledger.modified_after_run");

        let mut fixture = ProvenanceFixture::new();
        fixture.manifest.created_at_ms = 1_099;
        assert_check_failed(&fixture.verify(), "manifest.created_after_artifacts");

        let mut fixture = ProvenanceFixture::new();
        fixture.manifest_metadata.modified_at_ms = 1_099;
        assert_check_failed(&fixture.verify(), "manifest.modified_after_artifacts");
    }

    #[test]
    fn provenance_checks_are_machine_readable_in_the_audit_report() {
        let fixture = ProvenanceFixture::new();
        let provenance = fixture.verify();
        let ledger_metadata = metadata("ledger.jsonl");
        let business_metadata = metadata("business.jsonl");
        let report = audit(AuditInputs {
            provenance: &provenance,
            ledger_metadata: &ledger_metadata,
            business_metadata: &business_metadata,
            latency_metadata: None,
            category_metadata: None,
            owner_metadata: None,
            ledger: &[],
            business: &[],
            latency: &[],
            categories: &[],
            owners: None,
        });
        assert_eq!(report.provenance.status, ProvenanceStatus::Verified);
        assert!(report.provenance.current_matrix);
        assert_eq!(report.provenance.failed_checks, 0);
        assert!(report.provenance.checks.iter().all(|check| check.passed));
    }
}
