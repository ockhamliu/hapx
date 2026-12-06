// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Latency distributions, thresholds and the separate verdicts.
//!
//! # What is measured
//!
//! One sample is bracketed from just before a request frame is written to just
//! after its final response frame is parsed. That includes the driver's own
//! write/parse time; the summary records those sums separately so the protocol
//! number is not silently presented as server compute time.
//!
//! # What is not measured
//!
//! Compute time lives behind a server trace. This tool speaks standard LSP only,
//! so [`LatencyVerdict::compute`] is `inconclusive` with the reason, never a
//! fabricated number and never the whole round trip renamed "compute".
//!
//! # Verdicts are separate
//!
//! Correctness, latency and coverage are decided independently in
//! [`crate::run`]. A run where both servers are equally slow fails the latency
//! check even if every answer agrees; a run with few samples is
//! `inconclusive`, not `passed`.

use std::collections::BTreeMap;

use crate::jsonl::{
    LatencyRecord, LatencyVerdict, OverThreshold, TOP_N, Thresholds, TopCase, Verdict,
};

/// The phase a sample belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// The first usable answer of a session.
    Cold,
    /// Repeated requests after the first usable answer.
    Hot,
    /// A request preceded by a deterministic document edit.
    Edited,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Cold => "cold",
            Phase::Hot => "hot",
            Phase::Edited => "edited",
        }
    }
}

/// One timed case.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub case_id: String,
    pub ordinal: u64,
    pub method: String,
    pub phase: Phase,
    pub duration_ms: f64,
    /// A completed answer with no substantive result (null, [], empty list).
    /// Empty answers never enter a latency/performance verdict.
    pub empty: bool,
}

/// Nearest-rank percentile of an already sorted slice.
///
/// `percentile` is in `0..=100`. An empty slice has no percentile.
pub fn percentile(sorted: &[f64], percentile: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let clamped = percentile.clamp(0.0, 100.0);
    let rank = (clamped / 100.0 * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[index])
}

/// Summarize one sample set.
pub fn summarize(samples: &[Sample], over_threshold_ms: f64) -> LatencyRecord {
    let mut durations: Vec<f64> = samples.iter().map(|sample| sample.duration_ms).collect();
    durations.sort_by(f64::total_cmp);
    let mut slowest: Vec<&Sample> = samples.iter().collect();
    slowest.sort_by(|left, right| {
        right
            .duration_ms
            .total_cmp(&left.duration_ms)
            .then_with(|| left.ordinal.cmp(&right.ordinal))
    });
    let top_n: Vec<TopCase> = slowest
        .into_iter()
        .take(TOP_N)
        .map(|sample| TopCase {
            case_id: sample.case_id.clone(),
            ordinal: sample.ordinal,
            method: sample.method.clone(),
            duration_ms: sample.duration_ms,
        })
        .collect();
    let over = if samples.is_empty() {
        None
    } else {
        let count = durations
            .iter()
            .filter(|value| **value > over_threshold_ms)
            .count() as u64;
        Some(OverThreshold {
            threshold_ms: over_threshold_ms,
            count,
            ratio: count as f64 / samples.len() as f64,
        })
    };
    LatencyRecord {
        count: samples.len() as u64,
        p50_ms: percentile(&durations, 50.0),
        p95_ms: percentile(&durations, 95.0),
        p99_ms: percentile(&durations, 99.0),
        max_ms: durations.last().copied(),
        top_n,
        over_threshold: over,
    }
}

/// Summarize all samples into the latency section.
pub fn verdict(
    samples: &[Sample],
    thresholds: &Thresholds,
    driver_ms: f64,
    protocol_ms: f64,
) -> LatencyVerdict {
    let empty_samples = samples.iter().filter(|sample| sample.empty).count() as u64;
    let samples: Vec<Sample> = samples
        .iter()
        .filter(|sample| !sample.empty)
        .cloned()
        .collect();
    let samples = samples.as_slice();
    let mut per_method: BTreeMap<String, Vec<Sample>> = BTreeMap::new();
    let mut by_phase: BTreeMap<String, Vec<Sample>> = BTreeMap::new();
    for sample in samples {
        per_method
            .entry(sample.method.clone())
            .or_default()
            .push(sample.clone());
        by_phase
            .entry(sample.phase.as_str().to_owned())
            .or_default()
            .push(sample.clone());
    }
    let overall = summarize(samples, thresholds.p95_ms);
    let per_method: BTreeMap<String, LatencyRecord> = per_method
        .into_iter()
        .map(|(method, samples)| (method, summarize(&samples, thresholds.p95_ms)))
        .collect();
    let by_phase: BTreeMap<String, LatencyRecord> = by_phase
        .into_iter()
        .map(|(phase, samples)| (phase, summarize(&samples, thresholds.p95_ms)))
        .collect();
    let (status, detail) = latency_status(samples.len() as u64, &overall, thresholds);
    LatencyVerdict {
        status: status.to_owned(),
        samples: samples.len() as u64,
        empty_samples,
        overall,
        per_method,
        by_phase,
        driver_ms,
        protocol_ms,
        thresholds: thresholds.clone(),
        compute: Verdict::new(
            "inconclusive",
            "standard LSP exposes no compute phase and no server trace was captured; \
             the round-trip latency is not compute time",
        ),
        detail,
    }
}

fn latency_status(
    sample_count: u64,
    overall: &LatencyRecord,
    thresholds: &Thresholds,
) -> (&'static str, String) {
    if sample_count < thresholds.minimum_samples {
        return (
            "inconclusive",
            format!(
                "{sample_count} sample(s) is below the {} needed for a latency verdict",
                thresholds.minimum_samples
            ),
        );
    }
    let p95 = overall.p95_ms.unwrap_or(0.0);
    let p99 = overall.p99_ms.unwrap_or(0.0);
    if p95 > thresholds.p95_ms || p99 > thresholds.p99_ms {
        (
            "failed",
            format!(
                "P95 {p95:.1}ms (target <{:.1}ms) / P99 {p99:.1}ms (target <{:.1}ms)",
                thresholds.p95_ms, thresholds.p99_ms
            ),
        )
    } else {
        (
            "passed",
            format!("P95 {p95:.1}ms and P99 {p99:.1}ms are within the frozen targets",),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ordinal: u64, method: &str, phase: Phase, duration_ms: f64) -> Sample {
        Sample {
            case_id: format!("case-{ordinal}"),
            ordinal,
            method: method.to_owned(),
            phase,
            duration_ms,
            empty: false,
        }
    }

    #[test]
    fn percentiles_use_nearest_rank_and_are_none_for_no_samples() {
        let sorted = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        assert_eq!(percentile(&sorted, 50.0), Some(5.0));
        assert_eq!(percentile(&sorted, 95.0), Some(10.0));
        assert_eq!(percentile(&sorted, 99.0), Some(10.0));
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(percentile(&sorted[..1], 50.0), Some(1.0));
    }

    #[test]
    fn distributions_expose_p50_p95_p99_max_top_n_and_over_threshold() {
        let samples: Vec<Sample> = (0..100)
            .map(|ordinal| sample(ordinal, "textDocument/hover", Phase::Hot, ordinal as f64))
            .collect();
        let record = summarize(&samples, 80.0);
        assert_eq!(record.count, 100);
        assert_eq!(record.p50_ms, Some(49.0));
        assert_eq!(record.p95_ms, Some(94.0));
        assert_eq!(record.p99_ms, Some(98.0));
        assert_eq!(record.max_ms, Some(99.0));
        assert_eq!(record.top_n.len(), TOP_N);
        assert_eq!(record.top_n[0].duration_ms, 99.0);
        let over = record.over_threshold.unwrap();
        assert_eq!(over.count, 19);
        assert!((over.ratio - 0.19).abs() < 1e-9);
    }

    #[test]
    fn sparse_samples_are_inconclusive_not_passed() {
        let samples = vec![sample(0, "textDocument/hover", Phase::Cold, 5.0)];
        let verdict = verdict(&samples, &Thresholds::default(), 0.1, 4.9);
        assert_eq!(verdict.status, "inconclusive");
        assert!(verdict.detail.contains("below the 20"));
        assert_eq!(verdict.compute.status, "inconclusive");
        assert_eq!(verdict.samples, 1);
    }

    #[test]
    fn a_slow_run_fails_the_latency_verdict_even_if_all_answers_are_equal() {
        let samples: Vec<Sample> = (0..30)
            .map(|ordinal| sample(ordinal, "textDocument/hover", Phase::Hot, 200.0))
            .collect();
        let verdict = verdict(&samples, &Thresholds::default(), 0.0, 6000.0);
        assert_eq!(verdict.status, "failed");
        assert!(verdict.detail.contains("P95 200.0ms"));
        assert_eq!(verdict.per_method.len(), 1);
        assert_eq!(verdict.by_phase["hot"].count, 30);
    }

    #[test]
    fn phases_are_summarized_separately() {
        let samples = vec![
            sample(0, "textDocument/hover", Phase::Cold, 100.0),
            sample(1, "textDocument/hover", Phase::Hot, 10.0),
            sample(2, "textDocument/completion", Phase::Edited, 20.0),
        ];
        let verdict = verdict(&samples, &Thresholds::default(), 0.0, 130.0);
        assert_eq!(verdict.by_phase["cold"].count, 1);
        assert_eq!(verdict.by_phase["hot"].count, 1);
        assert_eq!(verdict.by_phase["edited"].count, 1);
        assert_eq!(verdict.per_method.len(), 2);
        assert_eq!(verdict.driver_ms, 0.0);
        assert_eq!(verdict.protocol_ms, 130.0);
    }
}

/// Methods that count as ordinary ready interaction.
pub const READY_INTERACTION_METHODS: &[&str] = &[
    "textDocument/hover",
    "textDocument/definition",
    "textDocument/completion",
    "textDocument/signatureHelp",
    "textDocument/documentHighlight",
];

/// Build the layered performance report.
///
/// References and cold preparation never contribute to `readyInteraction`:
/// their budgets are not frozen, so they are reported separately as
/// `inconclusive` and cannot make ordinary interaction pass or fail.
pub fn report(
    samples: &[Sample],
    sessions: &crate::jsonl::SessionSummary,
    thresholds: &Thresholds,
) -> crate::jsonl::PerformanceReport {
    let is_ready_method = |method: &str| READY_INTERACTION_METHODS.contains(&method);
    let completion_hot: Vec<Sample> = samples
        .iter()
        .filter(|sample| {
            sample.phase == Phase::Hot
                && sample.method == "textDocument/completion"
                && !sample.empty
        })
        .cloned()
        .collect();
    let completion_record = summarize(&completion_hot, thresholds.p95_ms);
    let ready_hot: Vec<Sample> = samples
        .iter()
        .filter(|sample| sample.phase == Phase::Hot && is_ready_method(&sample.method))
        .cloned()
        .collect();
    let ready_empty = ready_hot.iter().filter(|sample| sample.empty).count() as u64;
    let ready_completed = ready_hot.len() as u64;
    let ready_with_answers: Vec<Sample> = ready_hot
        .into_iter()
        .filter(|sample| !sample.empty)
        .collect();
    let ready_record = summarize(&ready_with_answers, thresholds.p95_ms);
    let (ready_status, ready_detail) = readiness(&ready_record, thresholds);
    let references: Vec<Sample> = samples
        .iter()
        .filter(|sample| sample.method == "textDocument/references")
        .cloned()
        .collect();
    let references_empty = references.iter().filter(|sample| sample.empty).count() as u64;
    let references_with_answers: Vec<Sample> = references
        .into_iter()
        .filter(|sample| !sample.empty)
        .collect();
    let mut references_record = summarize(&references_with_answers, thresholds.p95_ms);
    // References has no frozen budget: do not present an 80 ms over-threshold
    // ratio that would look like a judged target.
    references_record.over_threshold = None;
    crate::jsonl::PerformanceReport {
        budgets: crate::jsonl::PerformanceBudgets {
            hot_completion_compute: crate::jsonl::ComputedBudget {
                status: "inconclusive".to_owned(),
                reason: "standard LSP exposes no compute phase and no server trace was \
                         captured; the observed round trip is not compute time"
                    .to_owned(),
                observed_round_trip_p50_ms: completion_record.p50_ms,
                observed_round_trip_p95_ms: completion_record.p95_ms,
            },
            ready_interaction: crate::jsonl::ReadyInteractionBudget {
                status: ready_status.to_owned(),
                samples: ready_completed - ready_empty,
                completed_samples: ready_completed,
                empty_samples: ready_empty,
                p95_ms: ready_record.p95_ms,
                p99_ms: ready_record.p99_ms,
                thresholds: thresholds.clone(),
                detail: ready_detail,
            },
            references_completion: crate::jsonl::ReferencesBudget {
                status: "inconclusive".to_owned(),
                reason: "the references completion budget is not frozen yet; the 80 ms ready \
                         interaction target does not apply"
                    .to_owned(),
                empty_samples: references_empty,
                latency: references_record,
            },
            cold_preparation: crate::jsonl::ColdPreparationBudget {
                status: "inconclusive".to_owned(),
                reason: "no cold-preparation budget is frozen; session timings are descriptive"
                    .to_owned(),
                initialize_ms: sessions.initialize_ms,
                first_usable_ms: sessions.first_usable_ms,
            },
        },
    }
}

fn readiness(record: &LatencyRecord, thresholds: &Thresholds) -> (&'static str, String) {
    if record.count < thresholds.minimum_samples {
        (
            "inconclusive",
            format!(
                "{} hot ready sample(s) is below the {} needed for a verdict",
                record.count, thresholds.minimum_samples
            ),
        )
    } else {
        let p95 = record.p95_ms.unwrap_or(0.0);
        let p99 = record.p99_ms.unwrap_or(0.0);
        if p95 > thresholds.p95_ms || p99 > thresholds.p99_ms {
            (
                "failed",
                format!(
                    "hot ready interaction P95 {p95:.1}ms (target <{:.1}ms) / P99 \
                     {p99:.1}ms (target <{:.1}ms)",
                    thresholds.p95_ms, thresholds.p99_ms
                ),
            )
        } else {
            (
                "passed",
                format!(
                    "hot ready interaction P95 {p95:.1}ms and P99 {p99:.1}ms are within the \
                     frozen targets"
                ),
            )
        }
    }
}

/// An empty report for a run that never reached a session.
pub fn empty_report() -> crate::jsonl::PerformanceReport {
    crate::jsonl::PerformanceReport {
        budgets: crate::jsonl::PerformanceBudgets {
            hot_completion_compute: crate::jsonl::ComputedBudget {
                status: "inconclusive".to_owned(),
                reason: "no session ran".to_owned(),
                observed_round_trip_p50_ms: None,
                observed_round_trip_p95_ms: None,
            },
            ready_interaction: crate::jsonl::ReadyInteractionBudget {
                status: "inconclusive".to_owned(),
                samples: 0,
                completed_samples: 0,
                empty_samples: 0,
                p95_ms: None,
                p99_ms: None,
                thresholds: Thresholds::default(),
                detail: "no session ran".to_owned(),
            },
            references_completion: crate::jsonl::ReferencesBudget {
                status: "inconclusive".to_owned(),
                reason: "no session ran".to_owned(),
                empty_samples: 0,
                latency: summarize(&[], 80.0),
            },
            cold_preparation: crate::jsonl::ColdPreparationBudget {
                status: "inconclusive".to_owned(),
                reason: "no session ran".to_owned(),
                initialize_ms: 0.0,
                first_usable_ms: None,
            },
        },
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::jsonl::SessionSummary;

    fn sample(ordinal: u64, method: &str, phase: Phase, duration_ms: f64) -> Sample {
        Sample {
            case_id: format!("case-{ordinal}"),
            ordinal,
            method: method.to_owned(),
            phase,
            duration_ms,
            empty: false,
        }
    }

    fn report_for(samples: &[Sample]) -> crate::jsonl::PerformanceReport {
        report(samples, &SessionSummary::default(), &Thresholds::default())
    }

    #[test]
    fn slow_references_do_not_fail_ready_interaction() {
        let mut samples: Vec<Sample> = (0..30)
            .map(|index| sample(index, "textDocument/hover", Phase::Hot, 10.0))
            .collect();
        samples.extend(
            (30..40).map(|index| sample(index, "textDocument/references", Phase::Hot, 900.0)),
        );
        let report = report_for(&samples);
        assert_eq!(report.budgets.ready_interaction.status, "passed");
        assert_eq!(report.budgets.references_completion.status, "inconclusive");
        assert_eq!(
            report.budgets.references_completion.latency.p95_ms,
            Some(900.0)
        );
        assert_eq!(report.budgets.hot_completion_compute.status, "inconclusive");
        assert_eq!(report.budgets.cold_preparation.status, "inconclusive");
    }

    #[test]
    fn slow_hot_interaction_fails_even_when_references_is_fast() {
        let mut samples: Vec<Sample> = (0..30)
            .map(|index| sample(index, "textDocument/definition", Phase::Hot, 200.0))
            .collect();
        samples.extend(
            (30..35).map(|index| sample(index, "textDocument/references", Phase::Hot, 5.0)),
        );
        let report = report_for(&samples);
        assert_eq!(report.budgets.ready_interaction.status, "failed");
        assert!(report.budgets.ready_interaction.detail.contains("P95"));
    }

    #[test]
    fn cold_and_edited_samples_do_not_enter_ready_interaction() {
        let samples = vec![
            sample(0, "textDocument/hover", Phase::Cold, 1000.0),
            sample(1, "textDocument/hover", Phase::Edited, 1000.0),
            sample(2, "textDocument/hover", Phase::Hot, 10.0),
        ];
        let report = report_for(&samples);
        assert_eq!(report.budgets.ready_interaction.samples, 1);
        assert_eq!(report.budgets.ready_interaction.status, "inconclusive");
    }

    fn empty_sample(ordinal: u64, method: &str, phase: Phase, duration_ms: f64) -> Sample {
        Sample {
            empty: true,
            ..sample(ordinal, method, phase, duration_ms)
        }
    }

    #[test]
    fn empty_answers_never_enter_ready_interaction() {
        let samples: Vec<Sample> = (0..40)
            .map(|index| empty_sample(index, "textDocument/hover", Phase::Hot, 1.0))
            .collect();
        let report = report_for(&samples);
        assert_eq!(report.budgets.ready_interaction.status, "inconclusive");
        assert_eq!(report.budgets.ready_interaction.samples, 0);
        assert_eq!(report.budgets.ready_interaction.completed_samples, 40);
        assert_eq!(report.budgets.ready_interaction.empty_samples, 40);
    }

    #[test]
    fn a_few_empty_answers_do_not_pad_a_small_real_sample() {
        let mut samples: Vec<Sample> = (0..5)
            .map(|index| sample(index, "textDocument/hover", Phase::Hot, 10.0))
            .collect();
        samples.extend(
            (5..40).map(|index| empty_sample(index, "textDocument/hover", Phase::Hot, 1.0)),
        );
        let report = report_for(&samples);
        assert_eq!(report.budgets.ready_interaction.samples, 5);
        assert_eq!(report.budgets.ready_interaction.empty_samples, 35);
        assert_eq!(report.budgets.ready_interaction.status, "inconclusive");
    }

    #[test]
    fn completion_compute_reports_observed_round_trip_but_stays_inconclusive() {
        let samples: Vec<Sample> = (0..25)
            .map(|index| sample(index, "textDocument/completion", Phase::Hot, 12.0))
            .collect();
        let report = report_for(&samples);
        let budget = &report.budgets.hot_completion_compute;
        assert_eq!(budget.status, "inconclusive");
        assert_eq!(budget.observed_round_trip_p50_ms, Some(12.0));
        assert!(budget.reason.contains("no server trace"));
    }
}
