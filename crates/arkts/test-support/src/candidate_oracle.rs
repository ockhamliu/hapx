//! The completion candidate oracle: what an empty candidate list means.
//!
//! # Why an empty list needs its own verdict
//!
//! The layered interaction SLO records a per-sample semantic oracle so a
//! fast answer that says nothing can never be a pass. For completion the
//! dangerous shape is the **empty list**: `completion member` and
//! `completion ArkUI` at the shipped workload anchors returned no candidate at
//! all (`0/5000` in the baseline), and an empty list has three very different
//! meanings:
//!
//! * the fixture **proves** the candidate exists, so an empty answer is an
//!   engine defect — a failed oracle;
//! * the fixture **proves** no candidate can exist at that position (the
//!   receiver type is not part of the measured surface), so the run did not
//!   measure the capability at all — the sample must carry **no** oracle and
//!   stay unjudged, never `passed`;
//! * the fixture says nothing either way — which is the case a report must not
//!   silently accept, so this type has no constructor for it.
//!
//! [`CandidateOracle`] is that three-way decision. A caller states what the
//! fixture proves ([`CandidateOracle::expects`], [`CandidateOracle::forbids`],
//! [`CandidateOracle::unmeasurable`]) and [`CandidateOracle::judge`] turns one
//! answer into a [`CandidateVerdict`]. The verdict maps onto the report's
//! `Option<bool>` oracle: [`CandidateVerdict::oracle`] is `None` exactly when
//! nothing was measured, so an unmeasurable capability is `unjudged` rather
//! than a false `0/5000` failure *or* a false pass.

/// What the fixture proves about the candidate list at one anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateOracle {
    /// The fixture proves `label` must be offered.
    Expects {
        /// The candidate label the fixture declares and the caret can reach.
        label: String,
        /// Why the fixture proves it: the declaration the label comes from.
        proof: String,
    },
    /// The fixture proves a candidate whose label **contains** `needle` must be
    /// offered. A module specifier and an import row are matched by their
    /// stable part rather than an exact label the engine is free to spell.
    ExpectsContaining {
        /// The substring the fixture proves a label carries.
        needle: String,
        /// Why the fixture proves it.
        proof: String,
    },
    /// The fixture proves **no** candidate can be offered here.
    Forbids {
        /// Why no candidate can exist (an unresolved receiver, an absent SDK
        /// surface, …).
        proof: String,
    },
    /// The fixture cannot measure this capability, so a sample from it carries
    /// no oracle. `proof` says which fixture fact makes the measurement
    /// impossible; an answer is neither a pass nor a failure.
    Unmeasurable {
        /// The fixture fact that makes the anchor unmeasurable.
        proof: String,
    },
}

impl CandidateOracle {
    /// The fixture proves `label` is reachable at this anchor.
    pub fn expects(label: impl Into<String>, proof: impl Into<String>) -> CandidateOracle {
        CandidateOracle::Expects {
            label: label.into(),
            proof: proof.into(),
        }
    }

    /// The fixture proves a label carrying `needle` is reachable.
    pub fn expects_containing(
        needle: impl Into<String>,
        proof: impl Into<String>,
    ) -> CandidateOracle {
        CandidateOracle::ExpectsContaining {
            needle: needle.into(),
            proof: proof.into(),
        }
    }

    /// The fixture proves no candidate can be offered at this anchor.
    pub fn forbids(proof: impl Into<String>) -> CandidateOracle {
        CandidateOracle::Forbids {
            proof: proof.into(),
        }
    }

    /// The fixture cannot measure this anchor; state the fact that blocks it.
    pub fn unmeasurable(proof: impl Into<String>) -> CandidateOracle {
        CandidateOracle::Unmeasurable {
            proof: proof.into(),
        }
    }

    /// Judge one answer's candidate labels.
    ///
    /// `labels` is every candidate label the answer carried (not only the
    /// expected one, so `Forbids` can see an unexpected list), and `complete`
    /// is the engine's own completeness bit, carried into the reason so a
    /// truncated list is diagnosable.
    pub fn judge(&self, labels: &[String], complete: bool) -> CandidateVerdict {
        match self {
            CandidateOracle::Expects { label, proof } => {
                if labels.iter().any(|candidate| candidate == label) {
                    CandidateVerdict::Passed {
                        label: label.clone(),
                    }
                } else if labels.is_empty() {
                    CandidateVerdict::Failed {
                        reason: format!(
                            "empty candidate list, but {proof} (expected {label:?}); complete={complete}"
                        ),
                    }
                } else {
                    CandidateVerdict::Failed {
                        reason: format!(
                            "{label:?} is missing from {} candidate(s), but {proof}; complete={complete}",
                            labels.len()
                        ),
                    }
                }
            }
            CandidateOracle::ExpectsContaining { needle, proof } => {
                if labels.iter().any(|candidate| candidate.contains(needle)) {
                    CandidateVerdict::Passed {
                        label: needle.clone(),
                    }
                } else if labels.is_empty() {
                    CandidateVerdict::Failed {
                        reason: format!(
                            "empty candidate list, but {proof} (expected a label containing {needle:?}); complete={complete}"
                        ),
                    }
                } else {
                    CandidateVerdict::Failed {
                        reason: format!(
                            "no label contains {needle:?} among {} candidate(s), but {proof}; complete={complete}",
                            labels.len()
                        ),
                    }
                }
            }
            CandidateOracle::Forbids { proof } => {
                if labels.is_empty() {
                    CandidateVerdict::Passed {
                        label: String::new(),
                    }
                } else {
                    CandidateVerdict::Failed {
                        reason: format!(
                            "{} candidate(s) offered, but {proof}; complete={complete}",
                            labels.len()
                        ),
                    }
                }
            }
            CandidateOracle::Unmeasurable { proof } => CandidateVerdict::Unjudged {
                reason: format!("not measurable: {proof}"),
            },
        }
    }
}

/// One answer's oracle verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateVerdict {
    /// The answer agreed with the fixture's proof.
    Passed {
        /// The candidate that passed (empty for [`CandidateOracle::Forbids`]).
        label: String,
    },
    /// The answer contradicted the fixture's proof.
    Failed {
        /// What contradicted it, in one diagnosable line.
        reason: String,
    },
    /// The anchor measures nothing, so the sample carries no oracle.
    Unjudged {
        /// Why the anchor is not measurable.
        reason: String,
    },
}

impl CandidateVerdict {
    /// Whether the answer agreed with the fixture.
    pub const fn is_pass(&self) -> bool {
        matches!(self, CandidateVerdict::Passed { .. })
    }

    /// Whether the answer contradicted the fixture.
    pub const fn is_failure(&self) -> bool {
        matches!(self, CandidateVerdict::Failed { .. })
    }

    /// Whether the anchor measured nothing.
    pub const fn is_unjudged(&self) -> bool {
        matches!(self, CandidateVerdict::Unjudged { .. })
    }

    /// The report's oracle reading: `Some(true)`/`Some(false)`, or `None` when
    /// the anchor measured nothing.
    ///
    /// This is the single place the three-way verdict becomes the report's
    /// two-way oracle, which is why an unmeasurable anchor cannot leak into a
    /// pass: `None` is counted as "no oracle" by
    /// [`Stats::oracle_checked`](crate::interaction_slo::Stats), and a cell
    /// with no oracle is unjudged.
    pub fn oracle(&self) -> Option<bool> {
        match self {
            CandidateVerdict::Passed { .. } => Some(true),
            CandidateVerdict::Failed { .. } => Some(false),
            CandidateVerdict::Unjudged { .. } => None,
        }
    }

    /// One line for a report or a test message.
    pub fn reason(&self) -> &str {
        match self {
            CandidateVerdict::Passed { label } => label,
            CandidateVerdict::Failed { reason } | CandidateVerdict::Unjudged { reason } => reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    /// The success path: the expected candidate is present.
    #[test]
    fn a_present_candidate_passes() {
        let oracle = CandidateOracle::expects(
            "idOf",
            "the page declares SampleRecord.idOf and types permit as SampleRecord",
        );
        let verdict = oracle.judge(&labels(&["id", "idOf", "status"]), true);
        assert!(verdict.is_pass(), "{verdict:?}");
        assert_eq!(verdict.oracle(), Some(true));
    }

    /// The failure path: the fixture proves the candidate exists, the answer is
    /// empty. This is the shape the baseline recorded as `0/5000`.
    #[test]
    fn an_explainable_empty_answer_still_fails_when_the_candidate_is_required() {
        let oracle = CandidateOracle::expects(
            "idOf",
            "the page declares SampleRecord.idOf and types permit as SampleRecord",
        );
        let verdict = oracle.judge(&[], true);
        assert!(verdict.is_failure(), "{verdict:?}");
        assert_eq!(verdict.oracle(), Some(false));
        assert!(
            verdict.reason().contains("idOf")
                && verdict.reason().contains("empty candidate list")
                && verdict.reason().contains("SampleRecord"),
            "the failure names the candidate and the proof: {}",
            verdict.reason()
        );
    }

    /// A non-empty list that lacks the candidate is a failure too: `items > 0`
    /// is not the oracle.
    #[test]
    fn a_non_empty_list_without_the_candidate_fails() {
        let oracle = CandidateOracle::expects("idOf", "the fixture declares it");
        let verdict = oracle.judge(&labels(&["id", "status"]), false);
        assert!(verdict.is_failure());
        assert!(verdict.reason().contains("missing"));
        assert!(verdict.reason().contains("complete=false"));
    }

    /// A substring expectation: the specifier an engine may spell with a
    /// prefix or a suffix still matches, and an empty list still fails.
    #[test]
    fn a_containing_expectation_matches_the_stable_part_of_a_label() {
        let oracle = CandidateOracle::expects_containing(
            "SampleCategory",
            "the page imports ./SampleCategory and the sibling file exists",
        );
        assert!(oracle.judge(&labels(&["./SampleCategory"]), true).is_pass());
        let empty = oracle.judge(&[], true);
        assert!(empty.is_failure());
        assert!(empty.reason().contains("SampleCategory"));
        assert_eq!(empty.oracle(), Some(false));
    }

    /// A proven-absent candidate: an empty list passes, a non-empty one fails.
    #[test]
    fn a_forbidden_candidate_only_passes_on_an_empty_list() {
        let oracle = CandidateOracle::forbids("the receiver type is an interface with no members");
        assert!(oracle.judge(&[], true).is_pass());
        let verdict = oracle.judge(&labels(&["id"]), true);
        assert!(verdict.is_failure());
        assert_eq!(verdict.oracle(), Some(false));
    }

    /// An unmeasurable anchor carries **no** oracle: it is neither a pass nor a
    /// failure, which is what keeps a `0/5000` run from counting as evidence.
    #[test]
    fn an_unmeasurable_anchor_carries_no_oracle() {
        let oracle = CandidateOracle::unmeasurable(
            "the hermetic SDK declares no ArkUI component or attribute surface",
        );
        for answer in [&[][..], &["fontSize"][..]] {
            let verdict = oracle.judge(&labels(answer), true);
            assert!(verdict.is_unjudged(), "{verdict:?}");
            assert!(!verdict.is_pass());
            assert!(!verdict.is_failure());
            assert_eq!(
                verdict.oracle(),
                None,
                "an unmeasurable anchor must not become a pass"
            );
            assert!(verdict.reason().contains("not measurable"));
        }
    }
}
