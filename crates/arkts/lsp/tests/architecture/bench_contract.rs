//! The contract decisions of `examples/zed_e2e_bench.rs`, pinned as tests.
//!
//! finding D1: the harness's "contract checks" were
//! print-only — the reviewer mutated the cross-module target predicate so no
//! sample ever resolved, observed `cross_file_resolved_samples=0 of 6`, and
//! the process still exited 0, with no `cargo test` target running the
//! decision at all. The decisions now live in
//! [`arkts_lsp_test_support::bench_contract`] as pure functions; the harness
//! consumes them and exits non-zero on a violation, and this file drives the
//! same functions over corpus-shaped answers, so breaking a decision reddens
//! `cargo test -p arkts-lsp` here.
//!
//! Everything is hermetic: the inputs are the JSON answers themselves, built
//! to the shape the corpus-shaped scenario produces (`uri` + `range` locations
//! over the synthetic project's file names). No server, no editor, no process.

use arkts_lsp_test_support::bench_contract::{
    CROSS_MODULE_TARGET, ContractGates, METHOD_NOT_FOUND, count_cross_targets,
    cross_target_resolved,
};
use serde_json::{Value, json};

/// The warm document of the harness session: module 0's second unit, opened
/// first and jumped from repeatedly.
const WARM_URI: &str = "file:///project/module_0/unit_0_001.ets";
/// The cross-file scenario's anchor: module 1's first unit, which imports
/// `BasePart` declared in module 0's first unit.
const ANCHOR_URI: &str = "file:///project/module_1/unit_1_000.ets";
/// The declaration the anchor imports — the only legitimate cross-module
/// answer, and the target `CROSS_MODULE_TARGET` names by file name.
const CROSS_URI: &str = "file:///project/module_0/unit_0_000.ets";

/// One `Location` in the shape `textDocument/definition` answers with.
fn sample_location(uri: &str) -> Value {
    json!({
        "uri": uri,
        "range": {
            "start": {"line": 3, "character": 9},
            "end": {"line": 3, "character": 17}
        }
    })
}

/// A resolved sample: the jump left the anchor file and landed on the
/// declared common-module target.
fn cross_sample() -> Vec<Value> {
    vec![sample_location(CROSS_URI)]
}

/// An unresolved sample: the jump stayed on a declaration inside the anchor
/// file itself — the shape the mutation ran produced at scale.
fn anchor_sample() -> Vec<Value> {
    vec![sample_location(ANCHOR_URI)]
}

#[test]
fn the_cross_target_predicate_accepts_the_declared_common_module_answer() {
    // The issue- scenario's whole point: the jump crosses the module
    // boundary onto the `BasePart` declaration. A build whose predicate stops
    // accepting this is the mutation ran; it must redden here.
    assert!(CROSS_URI.ends_with(CROSS_MODULE_TARGET));
    assert!(
        cross_target_resolved(&cross_sample(), WARM_URI),
        "an answer in the common module's first unit resolves the scenario"
    );
}

#[test]
fn the_cross_target_predicate_accepts_the_sessions_warm_document() {
    assert!(
        cross_target_resolved(&[sample_location(WARM_URI)], WARM_URI),
        "landing on the session's warm document left the anchor file too"
    );
}

#[test]
fn the_cross_target_predicate_rejects_everything_that_never_left_the_anchor() {
    assert!(
        !cross_target_resolved(&anchor_sample(), WARM_URI),
        "a same-file answer is not a cross-module resolution"
    );
    assert!(
        !cross_target_resolved(&[], WARM_URI),
        "an empty answer resolves nothing"
    );
    assert!(
        !cross_target_resolved(&[json!({"range": null})], WARM_URI),
        "a malformed location without a uri is no answer"
    );
    assert!(
        !cross_target_resolved(&[sample_location("file:///other/unit_0_000.ts")], WARM_URI),
        "the file-name match is on the scenario's `.ets` unit, not any path \
         that happens to contain the module name"
    );
}

#[test]
fn the_sample_count_is_what_the_harness_reports() {
    let mut samples = vec![cross_sample(); 4];
    samples.push(anchor_sample());
    samples.push(vec![]);
    assert_eq!(
        count_cross_targets(&samples, WARM_URI),
        4,
        "only resolved samples count toward cross_file_resolved_samples"
    );
    assert_eq!(count_cross_targets(&[], WARM_URI), 0);
}

#[test]
fn zero_of_six_resolved_samples_is_a_named_violation() {
    // The review-386 probe end to end: six timed samples, none of them left
    // the anchor file. The count comes out 0 and the gate says so loudly —
    // this is what the print-only harness could not express.
    let samples = vec![anchor_sample(); 6];
    let resolved = count_cross_targets(&samples, WARM_URI);
    assert_eq!(resolved, 0);
    let mut gates = ContractGates::new();
    gates.cross_file_resolved(resolved, samples.len());
    let violations = gates.violations();
    assert_eq!(violations.len(), 1, "the run is a failure, not a printout");
    assert_eq!(violations[0].gate, "cross_file_resolved");
    assert!(
        violations[0].detail.contains("0 of 6"),
        "the detail carries the counts: {}",
        violations[0].detail
    );
    assert!(!gates.is_clean());
}

#[test]
fn every_gate_is_clean_on_its_passing_shape() {
    let mut gates = ContractGates::new();
    gates.warm_target(true, 2);
    gates.scenario_samples("warm", 30, 30);
    gates.cross_file_resolved(6, 6);
    gates.contention_responses(30, 30);
    gates.type_definition_advertised(true);
    gates.type_definition_answered(None);
    gates.cancellation(4, 0, 0);
    gates.soak(0, 100);
    gates.reload_answer(true);
    gates.clean_shutdown(true, Some(0));
    assert!(
        gates.is_clean(),
        "unexpected violations: {:?}",
        gates.violations()
    );
    assert_eq!(gates.status_line(), "contract status=pass violations=0");
    assert!(gates.report_lines().is_empty());
}

#[test]
fn every_gate_records_a_named_violation_on_its_failing_shape() {
    let mut gates = ContractGates::new();
    gates.warm_target(false, 600);
    gates.scenario_samples("post_edit", 29, 30);
    gates.cross_file_resolved(5, 6);
    gates.contention_responses(28, 30);
    gates.type_definition_advertised(false);
    gates.type_definition_answered(Some(METHOD_NOT_FOUND));
    gates.cancellation(4, 1, 1);
    gates.soak(2, 100);
    gates.reload_answer(false);
    gates.clean_shutdown(false, Some(101));
    let gates_recorded: Vec<&str> = gates
        .violations()
        .iter()
        .map(|violation| violation.gate.as_str())
        .collect();
    assert_eq!(
        gates_recorded,
        vec![
            "warm_target",
            "samples[post_edit]",
            "cross_file_resolved",
            "contention_responses",
            "typedefinition_not_advertised",
            "typedefinition_answered",
            "cancellation",
            "cancellation",
            "soak",
            "no_stale_reuse_after_reload",
            "shutdown",
        ],
        "every gate's failure is named, in the order recorded, and a clean \
         input records nothing for it"
    );
    // The counts travel with the name: an operator reading only the violation
    // lines can see what the run asked for and what it got.
    let details: Vec<&str> = gates
        .violations()
        .iter()
        .map(|violation| violation.detail.as_str())
        .collect();
    assert!(details[0].contains("600"), "{:?}", details[0]);
    assert!(details[1].contains("29"), "{:?}", details[1]);
    assert!(details[2].contains("5 of 6"), "{:?}", details[2]);
    assert!(details[3].contains("2"), "{:?}", details[3]);
    assert!(details[6].contains("1 of 4"), "{:?}", details[6]);
    assert!(details[7].contains("1 of 4"), "{:?}", details[7]);
    assert!(details[8].contains("2 of 100"), "{:?}", details[8]);
    assert!(details[10].contains("Some(101)"), "{:?}", details[10]);
}

#[test]
fn a_refusal_with_the_wrong_code_is_not_the_contract() {
    // The method is served, so any error is a broken answer; the pre-
    // MethodNotFound refusal is no longer the contract.
    let mut gates = ContractGates::new();
    gates.type_definition_answered(Some(-32603));
    assert_eq!(gates.violations().len(), 1);
    assert!(
        gates.violations()[0]
            .gate
            .starts_with("typedefinition_answered")
    );
    assert!(gates.violations()[0].detail.contains("-32603"));
    assert_eq!(METHOD_NOT_FOUND, -32601, "the JSON-RPC code is pinned");
}

#[test]
fn the_report_lines_and_verdict_name_every_failure() {
    let mut gates = ContractGates::new();
    gates.soak(3, 100);
    gates.reload_answer(false);
    assert_eq!(gates.status_line(), "contract status=fail violations=2");
    let lines = gates.report_lines();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("contract_violation gate=soak"));
    assert!(lines[1].contains("no_stale_reuse_after_reload"));
}

#[test]
fn a_sample_starved_scenario_cannot_report_a_percentile_as_evidence() {
    // `p50` of an empty or short list summarizes nothing; the gate names the
    // scenario and the shortfall so a truncated run cannot masquerade as the
    // 30-sample baseline the issue asks for.
    let mut gates = ContractGates::new();
    gates.scenario_samples("cross_file", 0, 30);
    let violations = gates.violations();
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].gate, "samples[cross_file]");
    assert!(violations[0].detail.contains("expected 30"));
}
