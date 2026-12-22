//! The deterministic drift audit for the LSP protocol coverage matrix.
//!
//! Four machine facts must agree for the committed matrix to be honest: the
//! catalog's per-method status and handler entry ([`catalog::METHODS`]), the
//! request capabilities advertised on the wire
//! ([`capabilities::advertised_request_methods`]), the routes the dispatch
//! table serves ([`dispatch::handled_request_methods`]), and the test evidence
//! recorded beside the catalog ([`catalog::TEST_EVIDENCE`]). The audit is a pure
//! function over those facts, so the fixture tests below prove each rule fails
//! on the smallest input that violates it, and the current-tree test proves the
//! repository has no drift.
//!
//! # Determinism
//!
//! Findings carry the method, the rule and a human-readable detail, and are
//! sorted before they are returned. Duplicate inputs are counted with
//! `BTreeMap`s, test evidence names crate-relative paths only, and no rule walks
//! the filesystem in an order that matters. Reordering the facts or running the
//! audit twice therefore returns the same report.

use super::catalog::{Direction, Entry, MethodEntry, Status, TestEvidence};
use std::collections::BTreeMap;

/// One violated coverage invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
    /// A capability is advertised for a method that has no catalog entry.
    AdvertisedWithoutEntry,
    /// The capability set names one method more than once.
    ///
    /// The wire extractor emits each advertised method once, so the current
    /// repository facts cannot reach this rule; it stays as a guard for
    /// fixture inputs and for an extractor that starts merging sources.
    DuplicateAdvertisement,
    /// The catalog lists one method more than once.
    DuplicateCatalogEntry,
    /// The evidence table names one method more than once.
    DuplicateEvidence,
    /// The handler table serves one method more than once.
    DuplicateRoute,
    /// A request-table entry's key is not the method's own name.
    EntryKeyMismatch,
    /// Test evidence is recorded for a method that is not `Supported`.
    EvidenceForUnsupportedMethod,
    /// A `Supported` request is served but not advertised.
    MissingCapability,
    /// A `Supported` request has no route.
    MissingHandler,
    /// A `Supported` method records no test evidence.
    MissingTestEvidence,
    /// A non-`Supported` method already has a route or an advertisement.
    PrematureDeclaration,
    /// The handler table serves a method that is not in the catalog.
    StaleHandler,
    /// A supported method that is not a client request declares a handler entry.
    StatusInconsistency,
    /// The recorded test evidence could not be resolved.
    UnresolvedTestEvidence,
}

impl Rule {
    /// The stable label used in reports and assertions.
    pub fn label(self) -> &'static str {
        match self {
            Rule::AdvertisedWithoutEntry => "advertised without a catalog entry",
            Rule::DuplicateAdvertisement => "duplicate capability advertisement",
            Rule::DuplicateCatalogEntry => "duplicate catalog entry",
            Rule::DuplicateEvidence => "duplicate test evidence",
            Rule::DuplicateRoute => "duplicate route",
            Rule::EntryKeyMismatch => "handler entry key mismatch",
            Rule::EvidenceForUnsupportedMethod => "test evidence for an unsupported method",
            Rule::MissingCapability => "missing capability",
            Rule::MissingHandler => "missing handler",
            Rule::MissingTestEvidence => "missing test evidence",
            Rule::PrematureDeclaration => "premature declaration",
            Rule::StaleHandler => "stale handler",
            Rule::StatusInconsistency => "status inconsistency",
            Rule::UnresolvedTestEvidence => "unresolved test evidence",
        }
    }
}

/// One audit finding: which method, which rule, and the concrete fact.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub method: String,
    pub rule: Rule,
    pub detail: String,
}

impl Finding {
    fn new(method: &str, rule: Rule, detail: impl Into<String>) -> Finding {
        Finding {
            method: method.to_string(),
            rule,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Finding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} [{}]: {}",
            self.method,
            self.rule.label(),
            self.detail
        )
    }
}

/// The machine facts one audit compares.
pub struct Facts<'a> {
    pub entries: &'a [MethodEntry],
    pub handlers: &'a [&'a str],
    pub advertised: &'a [&'a str],
    pub evidence: &'a [(&'a str, TestEvidence)],
    /// The filesystem resolution of every declared evidence entry.
    pub evidence_resolution: &'a BTreeMap<&'a str, Result<(), String>>,
}

/// Audit the four facts and return every finding, sorted by method, rule and
/// detail.
pub fn audit(facts: &Facts<'_>) -> Vec<Finding> {
    let mut findings = Vec::new();

    let mut entries: BTreeMap<&str, &MethodEntry> = BTreeMap::new();
    for entry in facts.entries {
        if entries.insert(entry.method, entry).is_some() {
            findings.push(Finding::new(
                entry.method,
                Rule::DuplicateCatalogEntry,
                "the method is listed more than once in the catalog",
            ));
        }
    }

    let handler_counts = counts(facts.handlers);
    for (method, count) in &handler_counts {
        if *count > 1 {
            findings.push(Finding::new(
                method,
                Rule::DuplicateRoute,
                format!("{count} handlers serve this method"),
            ));
        }
    }

    let advertised_counts = counts(facts.advertised);
    for (method, count) in &advertised_counts {
        if *count > 1 {
            findings.push(Finding::new(
                method,
                Rule::DuplicateAdvertisement,
                format!("the capability is advertised {count} times"),
            ));
        }
    }

    let mut evidence: BTreeMap<&str, &TestEvidence> = BTreeMap::new();
    for (method, declaration) in facts.evidence {
        if evidence.insert(*method, declaration).is_some() {
            findings.push(Finding::new(
                method,
                Rule::DuplicateEvidence,
                "the method records more than one test evidence entry",
            ));
        }
    }

    for (method, entry) in &entries {
        let supported = entry.status == Status::Supported;
        let client_request = entry.direction == Direction::ClientToServerRequest;
        let table_key = match entry.entry {
            Entry::RequestTable(key) => Some(key),
            Entry::SessionLoop | Entry::Absent => None,
        };
        let session_loop = matches!(entry.entry, Entry::SessionLoop);
        let handler_present = handler_counts.contains_key(method);
        let advertised_present = advertised_counts.contains_key(method);

        if let Some(key) = table_key.filter(|key| *key != *method) {
            findings.push(Finding::new(
                method,
                Rule::EntryKeyMismatch,
                format!("the request-table key is `{key}`"),
            ));
        }

        if supported {
            if client_request {
                if table_key.is_some() {
                    if !handler_present {
                        findings.push(Finding::new(
                            method,
                            Rule::MissingHandler,
                            "no handler in the dispatch table serves this request",
                        ));
                    }
                    if !advertised_present {
                        findings.push(Finding::new(
                            method,
                            Rule::MissingCapability,
                            "the request is served but not advertised",
                        ));
                    }
                } else if session_loop {
                    if advertised_present {
                        findings.push(Finding::new(
                            method,
                            Rule::PrematureDeclaration,
                            "a session-loop method is advertised as a request capability",
                        ));
                    }
                } else {
                    findings.push(Finding::new(
                        method,
                        Rule::MissingHandler,
                        "a supported request has no request-table or session-loop entry",
                    ));
                }
            }

            if !client_request && (table_key.is_some() || session_loop || handler_present) {
                findings.push(Finding::new(
                    method,
                    Rule::StatusInconsistency,
                    "a non-client-request method declares a handler entry",
                ));
            }

            if !evidence.contains_key(method) {
                findings.push(Finding::new(
                    method,
                    Rule::MissingTestEvidence,
                    "no test target is recorded for this supported method",
                ));
            } else {
                match facts.evidence_resolution.get(method) {
                    Some(Err(reason)) => findings.push(Finding::new(
                        method,
                        Rule::UnresolvedTestEvidence,
                        reason.clone(),
                    )),
                    Some(Ok(())) => {}
                    None => findings.push(Finding::new(
                        method,
                        Rule::UnresolvedTestEvidence,
                        "the evidence entry has no filesystem resolution",
                    )),
                }
            }
        } else {
            if handler_present {
                findings.push(Finding::new(
                    method,
                    Rule::PrematureDeclaration,
                    format!(
                        "a handler is registered while the status is {}",
                        entry.status.label()
                    ),
                ));
            }
            if table_key.is_some() || session_loop {
                findings.push(Finding::new(
                    method,
                    Rule::PrematureDeclaration,
                    format!(
                        "a handler entry is declared while the status is {}",
                        entry.status.label()
                    ),
                ));
            }
            if advertised_present {
                findings.push(Finding::new(
                    method,
                    Rule::PrematureDeclaration,
                    format!(
                        "the capability is advertised while the status is {}",
                        entry.status.label()
                    ),
                ));
            }
            if entry.gate.is_some() {
                findings.push(Finding::new(
                    method,
                    Rule::PrematureDeclaration,
                    format!(
                        "a client capability gate is declared while the status is {}",
                        entry.status.label()
                    ),
                ));
            }
        }
    }

    for method in handler_counts.keys() {
        if !entries.contains_key(method) {
            findings.push(Finding::new(
                method,
                Rule::StaleHandler,
                "the dispatch table serves a method the catalog does not list",
            ));
        }
    }

    for method in advertised_counts.keys() {
        if !entries.contains_key(method) {
            findings.push(Finding::new(
                method,
                Rule::AdvertisedWithoutEntry,
                "the capability is advertised but the catalog does not list the method",
            ));
        }
    }

    for method in evidence.keys() {
        match entries.get(method) {
            None => findings.push(Finding::new(
                method,
                Rule::EvidenceForUnsupportedMethod,
                "test evidence names a method the catalog does not list",
            )),
            Some(entry) if entry.status != Status::Supported => findings.push(Finding::new(
                method,
                Rule::EvidenceForUnsupportedMethod,
                format!(
                    "test evidence is recorded while the status is {}",
                    entry.status.label()
                ),
            )),
            Some(_) => {}
        }
    }

    findings.sort();
    findings.dedup();
    findings
}

/// Count every method occurrence, deterministically.
fn counts<'a>(methods: &'a [&'a str]) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for method in methods {
        *counts.entry(*method).or_insert(0) += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::catalog::{self, Section};
    use crate::server::{capabilities, dispatch};
    use std::path::Path;

    /// Resolve every declared evidence entry against the checkout.
    ///
    /// The result is keyed by method and keeps only crate-relative paths in its
    /// errors, so a report does not depend on the absolute checkout location.
    pub fn resolve_evidence<'a>(
        root: &Path,
        evidence: &'a [(&'a str, TestEvidence)],
    ) -> BTreeMap<&'a str, Result<(), String>> {
        evidence
            .iter()
            .map(|(method, declaration)| (*method, resolve_one(root, declaration)))
            .collect()
    }

    /// Resolve one evidence declaration: the target must exist, carry a `#[test]`,
    /// and still contain the anchor named beside it.
    fn resolve_one(root: &Path, evidence: &TestEvidence) -> Result<(), String> {
        if !evidence.path.starts_with("tests/") || !evidence.path.ends_with(".rs") {
            return Err(format!(
                "`{}` is not a crate-relative integration test target",
                evidence.path
            ));
        }
        // The report must not embed the absolute checkout path: an unreadable
        // target is a fact about the crate-relative path alone.
        let source = std::fs::read_to_string(root.join(evidence.path))
            .map_err(|_| format!("cannot read `{}`", evidence.path))?;
        if !source.contains("#[test]") {
            return Err(format!("`{}` contains no `#[test]`", evidence.path));
        }
        if !source.contains(evidence.anchor) {
            return Err(format!(
                "`{}` no longer contains the anchor `{}`",
                evidence.path, evidence.anchor
            ));
        }
        Ok(())
    }

    fn entry(
        method: &'static str,
        direction: Direction,
        status: Status,
        entry: Entry,
        gate: Option<&'static str>,
        reason: &'static str,
    ) -> MethodEntry {
        MethodEntry {
            section: Section::Language,
            method,
            direction,
            status,
            entry,
            gate,
            reason,
        }
    }

    fn supported_request(method: &'static str) -> MethodEntry {
        entry(
            method,
            Direction::ClientToServerRequest,
            Status::Supported,
            Entry::RequestTable(method),
            None,
            "fixture",
        )
    }

    fn supported_notification(method: &'static str) -> MethodEntry {
        entry(
            method,
            Direction::ClientToServerNotification,
            Status::Supported,
            Entry::Absent,
            None,
            "fixture",
        )
    }

    fn deferred_request(method: &'static str) -> MethodEntry {
        entry(
            method,
            Direction::ClientToServerRequest,
            Status::Deferred,
            Entry::Absent,
            None,
            "fixture",
        )
    }

    fn evidence(method: &'static str) -> (&'static str, TestEvidence) {
        (
            method,
            TestEvidence {
                path: "tests/fixture.rs",
                anchor: method,
            },
        )
    }

    fn resolved(method: &'static str) -> BTreeMap<&'static str, Result<(), String>> {
        let mut resolution = BTreeMap::new();
        resolution.insert(method, Ok(()));
        resolution
    }

    fn audit_of<'a>(
        entries: &'a [MethodEntry],
        handlers: &'a [&'a str],
        advertised: &'a [&'a str],
        evidence: &'a [(&'a str, TestEvidence)],
        resolution: &'a BTreeMap<&'a str, Result<(), String>>,
    ) -> Vec<Finding> {
        audit(&Facts {
            entries,
            handlers,
            advertised,
            evidence,
            evidence_resolution: resolution,
        })
    }

    fn rules(findings: &[Finding]) -> Vec<Rule> {
        findings.iter().map(|finding| finding.rule).collect()
    }

    #[test]
    fn a_supported_request_without_a_handler_fails() {
        let entries = [supported_request("textDocument/hover")];
        let evidence = [evidence("textDocument/hover")];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &[],
            &["textDocument/hover"],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.method == "textDocument/hover"
                    && finding.rule == Rule::MissingHandler)
        );
    }

    #[test]
    fn a_supported_request_without_a_capability_fails() {
        let entries = [supported_request("textDocument/hover")];
        let evidence = [evidence("textDocument/hover")];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &["textDocument/hover"],
            &[],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.method == "textDocument/hover"
                    && finding.rule == Rule::MissingCapability)
        );
    }

    #[test]
    fn a_supported_method_without_test_evidence_fails() {
        let entries = [supported_request("textDocument/hover")];
        let findings = audit_of(
            &entries,
            &["textDocument/hover"],
            &["textDocument/hover"],
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(rules(&findings), vec![Rule::MissingTestEvidence]);
        assert_eq!(findings[0].method, "textDocument/hover");
    }

    #[test]
    fn unresolved_test_evidence_names_the_reason() {
        let entries = [supported_request("textDocument/hover")];
        let evidence = [evidence("textDocument/hover")];
        let mut resolution = BTreeMap::new();
        resolution.insert(
            "textDocument/hover",
            Err(
                "`tests/fixture.rs` no longer contains the anchor `textDocument/hover`".to_string(),
            ),
        );
        let findings = audit_of(
            &entries,
            &["textDocument/hover"],
            &["textDocument/hover"],
            &evidence,
            &resolution,
        );
        assert_eq!(rules(&findings), vec![Rule::UnresolvedTestEvidence]);
        assert!(findings[0].detail.contains("no longer contains the anchor"));
    }

    /// Write one crate-relative fixture target below `root`.
    fn write_fixture(root: &Path, relative: &str, body: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("the target has a directory"))
            .expect("create the fixture directory");
        std::fs::write(path, body).expect("write the fixture target");
    }

    fn fixture_evidence(path: &'static str, anchor: &'static str) -> (&'static str, TestEvidence) {
        ("textDocument/hover", TestEvidence { path, anchor })
    }

    /// The resolver is the half of the evidence fact that reads the checkout:
    /// a missing target, a target without a test, and a vanished anchor are
    /// each a real failure, and every reason stays crate-relative so a report
    /// does not embed the absolute checkout path.
    #[test]
    fn a_missing_evidence_target_does_not_resolve() {
        let root = tempfile::tempdir().expect("fixture root");
        let evidence = [fixture_evidence("tests/missing.rs", "textDocument/hover")];
        let resolution = resolve_evidence(root.path(), &evidence);
        let reason = resolution
            .get("textDocument/hover")
            .expect("one resolution")
            .as_ref()
            .expect_err("a missing target must not resolve");
        assert!(
            reason.contains("cannot read `tests/missing.rs`"),
            "{reason}"
        );
        assert!(
            !reason.contains(root.path().to_str().expect("utf-8 root")),
            "the reason must not embed the absolute checkout: {reason}"
        );
    }

    #[test]
    fn an_evidence_target_without_a_test_does_not_resolve() {
        let root = tempfile::tempdir().expect("fixture root");
        write_fixture(
            root.path(),
            "tests/fixture.rs",
            "fn helper() {\n    // textDocument/hover\n}\n",
        );
        let evidence = [fixture_evidence("tests/fixture.rs", "textDocument/hover")];
        let resolution = resolve_evidence(root.path(), &evidence);
        let reason = resolution
            .get("textDocument/hover")
            .expect("one resolution")
            .as_ref()
            .expect_err("a target without a test must not resolve");
        assert!(reason.contains("contains no `#[test]`"), "{reason}");
    }

    #[test]
    fn a_vanished_evidence_anchor_does_not_resolve() {
        let root = tempfile::tempdir().expect("fixture root");
        write_fixture(
            root.path(),
            "tests/fixture.rs",
            "#[test]\nfn hover_is_served() {}\n",
        );
        let evidence = [fixture_evidence("tests/fixture.rs", "textDocument/hover")];
        let resolution = resolve_evidence(root.path(), &evidence);
        let reason = resolution
            .get("textDocument/hover")
            .expect("one resolution")
            .as_ref()
            .expect_err("a target without the anchor must not resolve");
        assert!(
            reason.contains("no longer contains the anchor `textDocument/hover`"),
            "{reason}"
        );
    }

    #[test]
    fn a_target_outside_tests_does_not_resolve() {
        let root = tempfile::tempdir().expect("fixture root");
        let evidence = [fixture_evidence("src/lib.rs", "textDocument/hover")];
        let resolution = resolve_evidence(root.path(), &evidence);
        let reason = resolution
            .get("textDocument/hover")
            .expect("one resolution")
            .as_ref()
            .expect_err("a non-tests target must not resolve");
        assert!(
            reason.contains("is not a crate-relative integration test target"),
            "{reason}"
        );
    }

    #[test]
    fn a_matching_evidence_target_resolves() {
        let root = tempfile::tempdir().expect("fixture root");
        write_fixture(
            root.path(),
            "tests/fixture.rs",
            "#[test]\nfn serve_hover() {\n    let _ = \"textDocument/hover\";\n}\n",
        );
        let evidence = [fixture_evidence("tests/fixture.rs", "textDocument/hover")];
        let resolution = resolve_evidence(root.path(), &evidence);
        assert_eq!(
            resolution
                .get("textDocument/hover")
                .expect("one resolution"),
            &Ok(())
        );
    }

    #[test]
    fn an_advertised_capability_without_a_catalog_entry_fails() {
        let entries = [supported_request("textDocument/hover")];
        let evidence = [evidence("textDocument/hover")];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &["textDocument/hover"],
            &["textDocument/hover", "textDocument/ghost"],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.method == "textDocument/ghost"
                    && finding.rule == Rule::AdvertisedWithoutEntry)
        );
    }

    #[test]
    fn a_duplicate_route_fails() {
        let entries = [supported_request("textDocument/hover")];
        let evidence = [evidence("textDocument/hover")];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &["textDocument/hover", "textDocument/hover"],
            &["textDocument/hover"],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.rule == Rule::DuplicateRoute)
        );
    }

    #[test]
    fn a_stale_handler_fails() {
        let findings = audit_of(&[], &["textDocument/stale"], &[], &[], &BTreeMap::new());
        assert_eq!(rules(&findings), vec![Rule::StaleHandler]);
        assert_eq!(findings[0].method, "textDocument/stale");
    }

    #[test]
    fn a_deferred_method_must_not_be_served_or_advertised() {
        let entries = [deferred_request("textDocument/ghost")];
        let findings = audit_of(
            &entries,
            &["textDocument/ghost"],
            &["textDocument/ghost"],
            &[],
            &BTreeMap::new(),
        );
        assert!(
            findings
                .iter()
                .filter(|finding| finding.rule == Rule::PrematureDeclaration)
                .count()
                >= 2,
            "a handler and an advertisement are both premature: {findings:?}"
        );
    }

    #[test]
    fn an_advertised_session_loop_request_is_premature() {
        let entries = [entry(
            "initialize",
            Direction::ClientToServerRequest,
            Status::Supported,
            Entry::SessionLoop,
            None,
            "fixture",
        )];
        let evidence = [evidence("initialize")];
        let resolution = resolved("initialize");
        let findings = audit_of(&entries, &[], &["initialize"], &evidence, &resolution);
        assert_eq!(rules(&findings), vec![Rule::PrematureDeclaration]);
        assert!(findings[0].detail.contains("session-loop"));
    }

    #[test]
    fn a_client_gate_on_an_unsupported_method_is_premature() {
        let entries = [entry(
            "workspace/didChangeConfiguration",
            Direction::ClientToServerNotification,
            Status::Planned,
            Entry::Absent,
            Some("workspace.configuration"),
            "fixture",
        )];
        let findings = audit_of(&entries, &[], &[], &[], &BTreeMap::new());
        assert_eq!(rules(&findings), vec![Rule::PrematureDeclaration]);
        assert!(findings[0].detail.contains("client capability gate"));
    }

    #[test]
    fn evidence_for_a_deferred_method_fails() {
        let entries = [deferred_request("textDocument/ghost")];
        let evidence = [evidence("textDocument/ghost")];
        let findings = audit_of(&entries, &[], &[], &evidence, &BTreeMap::new());
        assert_eq!(rules(&findings), vec![Rule::EvidenceForUnsupportedMethod]);
    }

    #[test]
    fn a_duplicate_catalog_entry_fails() {
        let entries = [
            supported_request("textDocument/hover"),
            supported_request("textDocument/hover"),
        ];
        let evidence = [evidence("textDocument/hover")];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &["textDocument/hover"],
            &["textDocument/hover"],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.rule == Rule::DuplicateCatalogEntry)
        );
    }

    #[test]
    fn a_request_table_key_mismatch_fails() {
        let entries = [entry(
            "textDocument/hover",
            Direction::ClientToServerRequest,
            Status::Supported,
            Entry::RequestTable("textDocument/other"),
            None,
            "fixture",
        )];
        let evidence = [evidence("textDocument/hover")];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &["textDocument/other"],
            &["textDocument/hover"],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.rule == Rule::EntryKeyMismatch)
        );
    }

    #[test]
    fn a_status_inconsistent_handler_entry_fails() {
        let entries = [entry(
            "window/logMessage",
            Direction::ServerToClientNotification,
            Status::Supported,
            Entry::SessionLoop,
            None,
            "fixture",
        )];
        let evidence = [evidence("window/logMessage")];
        let resolution = resolved("window/logMessage");
        let findings = audit_of(&entries, &[], &[], &evidence, &resolution);
        assert_eq!(rules(&findings), vec![Rule::StatusInconsistency]);
    }

    #[test]
    fn supported_notifications_need_evidence_and_need_no_route() {
        let entries = [supported_notification("window/logMessage")];
        let findings = audit_of(&entries, &[], &[], &[], &BTreeMap::new());
        assert_eq!(rules(&findings), vec![Rule::MissingTestEvidence]);

        let evidence = [evidence("window/logMessage")];
        let resolution = resolved("window/logMessage");
        let findings = audit_of(&entries, &[], &[], &evidence, &resolution);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn a_duplicate_advertisement_fails() {
        let entries = [supported_request("textDocument/hover")];
        let evidence = [evidence("textDocument/hover")];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &["textDocument/hover"],
            &["textDocument/hover", "textDocument/hover"],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.rule == Rule::DuplicateAdvertisement)
        );
    }

    #[test]
    fn duplicate_test_evidence_fails() {
        let entries = [supported_request("textDocument/hover")];
        let evidence = [
            evidence("textDocument/hover"),
            evidence("textDocument/hover"),
        ];
        let resolution = resolved("textDocument/hover");
        let findings = audit_of(
            &entries,
            &["textDocument/hover"],
            &["textDocument/hover"],
            &evidence,
            &resolution,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.rule == Rule::DuplicateEvidence)
        );
    }

    #[test]
    fn findings_are_sorted_and_independent_of_fact_order() {
        let first = [
            supported_request("textDocument/zulu"),
            supported_request("textDocument/alpha"),
        ];
        let evidence = [evidence("textDocument/alpha")];
        let resolution = resolved("textDocument/alpha");
        let handlers = ["textDocument/alpha"];
        let advertised = ["textDocument/zulu", "textDocument/alpha"];

        let findings = audit_of(&first, &handlers, &advertised, &evidence, &resolution);
        assert_eq!(
            findings,
            audit_of(&first, &handlers, &advertised, &evidence, &resolution),
            "the audit is repeatable"
        );

        let reordered_entries = [
            supported_request("textDocument/alpha"),
            supported_request("textDocument/zulu"),
        ];
        let reordered_handlers = ["textDocument/alpha"];
        let reordered_advertised = ["textDocument/alpha", "textDocument/zulu"];
        assert_eq!(
            findings,
            audit_of(
                &reordered_entries,
                &reordered_handlers,
                &reordered_advertised,
                &evidence,
                &resolution,
            ),
            "fact order must not change the report"
        );
        assert!(
            findings.windows(2).all(|pair| pair[0] <= pair[1]),
            "findings are sorted by the full (method, rule, detail) key: {findings:?}"
        );
        assert!(
            findings
                .iter()
                .filter(|finding| finding.method == "textDocument/zulu")
                .count()
                > 1,
            "the fixture exercises several rules for one method: {findings:?}"
        );
    }

    /// An absent capability must be an audit finding about the method, not an
    /// extractor panic: the real-facts path the fixture tests cannot reach.
    #[test]
    fn a_missing_capability_on_the_real_extractor_becomes_a_finding() {
        let mut capabilities =
            capabilities::capabilities(&lsp_types::ClientCapabilities::default());
        capabilities.base.execute_command_provider = None;
        let advertised = capabilities::advertised_request_methods(capabilities);
        assert!(
            !advertised.contains(&"workspace/executeCommand"),
            "an absent executeCommandProvider must omit the method: {advertised:?}"
        );

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let handlers = dispatch::handled_request_methods();
        let resolution = resolve_evidence(root, catalog::TEST_EVIDENCE);
        let findings = audit(&Facts {
            entries: catalog::METHODS,
            handlers: &handlers,
            advertised: &advertised,
            evidence: catalog::TEST_EVIDENCE,
            evidence_resolution: &resolution,
        });
        assert!(
            findings.iter().any(|finding| {
                finding.method == "workspace/executeCommand"
                    && finding.rule == Rule::MissingCapability
            }),
            "the audit must name the missing capability: {findings:?}"
        );
    }

    /// A capability that is present with the wrong shape still panics: the
    /// extractor cannot express "advertised without the required sub-option" as
    /// an absence, so this is an advertising bug rather than a missing method.
    #[test]
    #[should_panic(expected = "`prepareRename` is handled, so it must be advertised")]
    fn a_malformed_capability_shape_still_panics() {
        let mut capabilities =
            capabilities::capabilities(&lsp_types::ClientCapabilities::default());
        capabilities.base.rename_provider =
            Some(lsp_types::OneOf::Right(lsp_types::RenameOptions {
                prepare_provider: None,
                work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
            }));
        let _ = capabilities::advertised_request_methods(capabilities);
    }

    /// The repository's own facts are clean. This is the gate a new method
    /// trips when it forgets the handler, the capability, the evidence or the
    /// catalog entry.
    #[test]
    fn protocol_coverage_audit_is_clean() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        // A client that opted into file operations sees the negotiated
        // `workspace/willRenameFiles` advertisement; the catalog, handler
        // table, advertised set and test evidence must agree over that view.
        let client = lsp_types::ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                file_operations: Some(lsp_types::WorkspaceFileOperationsClientCapabilities {
                    will_rename: Some(true),
                    ..lsp_types::WorkspaceFileOperationsClientCapabilities::default()
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..lsp_types::ClientCapabilities::default()
        };
        let advertised =
            capabilities::advertised_request_methods(capabilities::capabilities(&client));
        let handlers = dispatch::handled_request_methods();
        let resolution = resolve_evidence(root, catalog::TEST_EVIDENCE);
        let findings = audit(&Facts {
            entries: catalog::METHODS,
            handlers: &handlers,
            advertised: &advertised,
            evidence: catalog::TEST_EVIDENCE,
            evidence_resolution: &resolution,
        });
        assert!(
            findings.is_empty(),
            "protocol coverage drift:\n{}",
            findings
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}
