//! The language server's user-facing, accounted cache-memory envelope.
//!
//! The envelope covers byte-budgeted caches whose residents have exact
//! accounting. It is not an RSS limit: mapped files, allocator metadata,
//! parser temporaries and derived indexes without byte accounting remain
//! outside it. Keeping that distinction in the type and the runtime report
//! prevents a small configured budget from being described as a hard process
//! memory limit.

/// The default accounted-cache envelope.
///
/// A native server applies it to one LSP session. A shared host applies one
/// copy to its process. It is large enough to preserve the interactive working
/// set on the reference project while removing the old independently stacked
/// 1.25 GiB theoretical ceiling. Users can lower it when memory is scarce,
/// accepting recomputation.
pub const DEFAULT_LSP_MEMORY_BYTES: usize = 1024 * 1024 * 1024;

/// The smallest accepted user envelope. Smaller values leave no useful
/// partition for active input text and every request would fail closed.
pub const MIN_LSP_MEMORY_BYTES: usize = 8 * 1024 * 1024;

/// One exact partition of the session's accounted cache budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LspMemoryBudget {
    total_bytes: usize,
    shared_inputs_bytes: usize,
    private_inputs_bytes: usize,
    parse_cache_bytes: usize,
    semantic_cache_bytes: usize,
    inference_memo_bytes: usize,
    member_candidates_bytes: usize,
    module_loads_bytes: usize,
    unassigned_bytes: usize,
}

/// One resident owner above its configured partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionViolation {
    pub partition: &'static str,
    pub resident_bytes: usize,
    pub limit_bytes: usize,
}

impl LspMemoryBudget {
    /// Partition `total_bytes` across the byte-budgeted caches.
    ///
    /// Input payloads receive 3/16 of the default and medium envelopes, while
    /// member candidates and full-module shells receive 1/16 each. Small
    /// envelopes keep a 128 MiB private-input floor capped at one quarter of
    /// the total, so the project read cannot be starved before analysis caches
    /// receive their remaining share. Parse and semantic retention split the
    /// rest after reserving the existing 1/129 inference ratio. The integer
    /// partitions always sum exactly to `total_bytes`.
    pub const fn balanced(total_bytes: usize) -> Self {
        let shared_inputs_bytes = total_bytes / 16;
        let preferred_private_inputs_bytes = total_bytes / 8;
        let private_inputs_quarter = total_bytes / 4;
        let private_inputs_floor = if private_inputs_quarter < 128 * 1024 * 1024 {
            private_inputs_quarter
        } else {
            128 * 1024 * 1024
        };
        let private_inputs_bytes = if private_inputs_floor > preferred_private_inputs_bytes {
            private_inputs_floor
        } else {
            preferred_private_inputs_bytes
        };
        let member_candidates_bytes = total_bytes / 16;
        let module_loads_bytes = total_bytes / 16;
        let analysis_bytes = total_bytes
            .saturating_sub(shared_inputs_bytes)
            .saturating_sub(private_inputs_bytes)
            .saturating_sub(member_candidates_bytes)
            .saturating_sub(module_loads_bytes);
        let inference_memo_bytes = analysis_bytes / 129;
        let summary_bytes = analysis_bytes - inference_memo_bytes;
        let parse_cache_bytes = summary_bytes / 2;
        let semantic_cache_bytes = summary_bytes - parse_cache_bytes;
        Self {
            total_bytes,
            shared_inputs_bytes,
            private_inputs_bytes,
            parse_cache_bytes,
            semantic_cache_bytes,
            inference_memo_bytes,
            member_candidates_bytes,
            module_loads_bytes,
            unassigned_bytes: 0,
        }
    }

    pub const fn total_bytes(self) -> usize {
        self.total_bytes
    }

    pub const fn shared_inputs_bytes(self) -> usize {
        self.shared_inputs_bytes
    }

    pub const fn private_inputs_bytes(self) -> usize {
        self.private_inputs_bytes
    }

    pub const fn parse_cache_bytes(self) -> usize {
        self.parse_cache_bytes
    }

    pub const fn semantic_cache_bytes(self) -> usize {
        self.semantic_cache_bytes
    }

    pub const fn inference_memo_bytes(self) -> usize {
        self.inference_memo_bytes
    }

    pub const fn member_candidates_bytes(self) -> usize {
        self.member_candidates_bytes
    }

    pub const fn module_loads_bytes(self) -> usize {
        self.module_loads_bytes
    }

    pub const fn analysis_cache_bytes(self) -> usize {
        self.parse_cache_bytes + self.semantic_cache_bytes + self.inference_memo_bytes
    }

    /// Reapportion the analysis share to at most `bytes`.
    ///
    /// Lowering this legacy per-analysis override leaves the unused part of the
    /// envelope unassigned. It never expands beyond the profile's analysis
    /// share, so the total envelope remains a ceiling.
    pub const fn with_analysis_cache_bytes(self, bytes: usize) -> Self {
        let analysis_bytes = if bytes < self.analysis_cache_bytes() {
            bytes
        } else {
            self.analysis_cache_bytes()
        };
        let inference_memo_bytes = analysis_bytes / 129;
        let summary_bytes = analysis_bytes - inference_memo_bytes;
        let parse_cache_bytes = summary_bytes / 2;
        let semantic_cache_bytes = summary_bytes - parse_cache_bytes;
        Self {
            parse_cache_bytes,
            semantic_cache_bytes,
            inference_memo_bytes,
            unassigned_bytes: self.analysis_cache_bytes() - analysis_bytes,
            ..self
        }
    }

    /// Envelope bytes not assigned to retention after a smaller legacy
    /// analysis override.
    pub const fn unassigned_bytes(self) -> usize {
        self.unassigned_bytes
    }

    /// The sum of the independently bounded resident partitions.
    pub const fn accounted_partition_bytes(self) -> usize {
        self.shared_inputs_bytes
            + self.private_inputs_bytes
            + self.parse_cache_bytes
            + self.semantic_cache_bytes
            + self.inference_memo_bytes
            + self.member_candidates_bytes
            + self.module_loads_bytes
    }

    /// Return every resident owner above this envelope's partition.
    ///
    /// The caller supplies owners that are independently bounded. Equal
    /// resident and limit bytes are accepted, so a cap is inclusive.
    pub fn partition_violations(
        self,
        residents: impl IntoIterator<Item = (&'static str, usize)>,
    ) -> Vec<PartitionViolation> {
        residents
            .into_iter()
            .filter_map(|(partition, resident_bytes)| {
                let limit_bytes = self.partition_bytes(partition)?;
                (resident_bytes > limit_bytes).then_some(PartitionViolation {
                    partition,
                    resident_bytes,
                    limit_bytes,
                })
            })
            .collect()
    }

    fn partition_bytes(self, partition: &str) -> Option<usize> {
        match partition {
            "sharedInputsBytes" => Some(self.shared_inputs_bytes),
            "privateInputsBytes" => Some(self.private_inputs_bytes),
            "parseCacheBytes" => Some(self.parse_cache_bytes),
            "semanticCacheBytes" => Some(self.semantic_cache_bytes),
            "inferenceMemoBytes" => Some(self.inference_memo_bytes),
            "memberCandidatesBytes" => Some(self.member_candidates_bytes),
            "moduleLoadsBytes" => Some(self.module_loads_bytes),
            _ => None,
        }
    }

    /// The stable runtime-statistics projection.
    pub fn as_json(self) -> serde_json::Value {
        serde_json::json!({
            "scope": "native-session-accounted-cache",
            "totalBytes": self.total_bytes,
            "partitioning": {
                "kind": "exact-session-share",
                "sumEqualsTotal": true,
                "independentCeilings": true
            },
            "partitions": {
                "sharedInputsBytes": self.shared_inputs_bytes,
                "privateInputsBytes": self.private_inputs_bytes,
                "parseCacheBytes": self.parse_cache_bytes,
                "semanticCacheBytes": self.semantic_cache_bytes,
                "inferenceMemoBytes": self.inference_memo_bytes,
                "memberCandidatesBytes": self.member_candidates_bytes,
                "moduleLoadsBytes": self.module_loads_bytes,
                "unassignedBytes": self.unassigned_bytes,
            },
            "outsideBudget": [
                "mappedFiles",
                "allocatorMetadata",
                "parserTemporaries",
                "derivedIndexesWithoutByteAccounting"
            ]
        })
    }
}

impl Default for LspMemoryBudget {
    fn default() -> Self {
        Self::balanced(DEFAULT_LSP_MEMORY_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_partition_is_exact_and_non_overlapping() {
        for bytes in [
            1,
            1024,
            DEFAULT_LSP_MEMORY_BYTES,
            2 * DEFAULT_LSP_MEMORY_BYTES + 17,
        ] {
            let budget = LspMemoryBudget::balanced(bytes);
            assert_eq!(budget.accounted_partition_bytes(), bytes);
            assert_eq!(budget.unassigned_bytes(), 0);
            assert_eq!(budget.total_bytes(), bytes);
        }
    }

    #[test]
    fn the_default_balances_inputs_analysis_and_candidates() {
        let budget = LspMemoryBudget::default();
        assert_eq!(budget.total_bytes(), 1024 * 1024 * 1024);
        assert_eq!(budget.shared_inputs_bytes(), 64 * 1024 * 1024);
        assert_eq!(budget.private_inputs_bytes(), 128 * 1024 * 1024);
        assert_eq!(budget.member_candidates_bytes(), 64 * 1024 * 1024);
        assert_eq!(budget.module_loads_bytes(), 64 * 1024 * 1024);
        assert!(budget.parse_cache_bytes() > 256 * 1024 * 1024);
        assert_eq!(
            budget.parse_cache_bytes()
                + budget.semantic_cache_bytes()
                + budget.inference_memo_bytes(),
            704 * 1024 * 1024
        );
    }

    #[test]
    fn a_tiny_budget_degrades_by_recomputation_not_by_a_larger_claim() {
        let budget = LspMemoryBudget::balanced(64 * 1024);
        assert_eq!(budget.accounted_partition_bytes(), 64 * 1024);
        assert!(budget.analysis_cache_bytes() < 64 * 1024);
        assert!(budget.inference_memo_bytes() < 1024);
    }

    #[test]
    fn a_medium_budget_keeps_the_reference_private_input_floor() {
        let budget = LspMemoryBudget::balanced(512 * 1024 * 1024);
        assert_eq!(budget.private_inputs_bytes(), 128 * 1024 * 1024);
        assert_eq!(budget.analysis_cache_bytes(), 288 * 1024 * 1024);
        assert_eq!(budget.accounted_partition_bytes(), 512 * 1024 * 1024);
    }

    #[test]
    fn a_legacy_analysis_override_cannot_expand_the_envelope() {
        let base = LspMemoryBudget::default();
        let smaller = base.with_analysis_cache_bytes(128 * 1024 * 1024);
        assert_eq!(smaller.total_bytes(), base.total_bytes());
        assert_eq!(smaller.analysis_cache_bytes(), 128 * 1024 * 1024);
        assert_eq!(
            smaller.accounted_partition_bytes() + smaller.unassigned_bytes(),
            smaller.total_bytes()
        );
        assert_eq!(base.with_analysis_cache_bytes(base.total_bytes() * 2), base);
    }

    #[test]
    fn partition_violations_include_an_exact_overrun_and_accept_the_boundary() {
        let budget = LspMemoryBudget::default();
        assert!(
            budget
                .partition_violations([("parseCacheBytes", budget.parse_cache_bytes())])
                .is_empty()
        );
        assert_eq!(
            budget.partition_violations([("parseCacheBytes", budget.parse_cache_bytes() + 1)]),
            vec![PartitionViolation {
                partition: "parseCacheBytes",
                resident_bytes: budget.parse_cache_bytes() + 1,
                limit_bytes: budget.parse_cache_bytes(),
            }]
        );
    }
}
