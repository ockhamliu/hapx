//! The contract decisions of the end-to-end measurement harness.
//!
//! `examples/zed_e2e_bench.rs` launches the real server binary and prints one
//! `key=value` line per observation. Printing an observation is not a check: a
//! harness that reports `cross_file_resolved_samples=0 of 30` and still exits 0
//! tells the next reader nothing about whether the run was evidence or a
//! failure, and the decision itself lived in a file `cargo test` never runs.
//!
//! So the decisions live here instead, as **pure functions over the answers the
//! server sent**, and both consumers are wired to them:
//!
//! - the harness accumulates its verdicts in a [`ContractGates`] and exits
//!   non-zero when any gate is violated, printing the gate and the counts that
//!   explain it;
//! - `tests/architecture/bench_contract.rs` drives the same functions over corpus-shaped
//!   answers, so breaking a decision — the cross-module predicate at finding
//!   D1, or any gate's threshold — reddens `cargo test -p arkts-lsp` rather
//!   than quietly changing what a benchmark claims.
//!
//! Nothing here measures or prints: [`ContractGates`] collects violations as
//! data, and the rendering helpers return `String`s the caller writes out.

use serde_json::Value;

/// The JSON-RPC code a method the server does not serve is refused with.
pub const METHOD_NOT_FOUND: i32 = -32601;

/// The file a cross-module jump resolves into: the common module's first unit,
/// which declares the `BasePart` the scenario's anchor imports.
///
/// Matched by file name rather than by the full URI because the answer's URI is
/// the server's own: it is canonicalized from the temporary project root, which
/// on macOS is a symlinked `/var` path below a `/private/var` real one.
pub const CROSS_MODULE_TARGET: &str = "unit_0_000.ets";

/// Whether one `textDocument/definition` answer resolved the cross-module
/// scenario.
///
/// Two targets count, and both are jumps that left the anchor's own file:
/// [`CROSS_MODULE_TARGET`], the declaration the anchor actually imports, and
/// `warm_uri`, the warm document of the same session — the harness has answered
/// there in the past, and a run that lands on either one is a run whose
/// cross-module resolution worked. An answer that stays inside the anchor file,
/// an empty answer and an error are all `false`: the scenario's whole point is
/// that the jump crosses a module boundary.
pub fn cross_target_resolved(locations: &[Value], warm_uri: &str) -> bool {
    locations.iter().any(|location| {
        let Some(uri) = location.get("uri").and_then(Value::as_str) else {
            return false;
        };
        uri == warm_uri || uri.ends_with(CROSS_MODULE_TARGET)
    })
}

/// How many of a scenario's answers resolved the cross-module target.
///
/// One entry per timed sample, in the order the harness measured them, so the
/// count is the same number the harness reports as
/// `contract cross_file_resolved_samples`.
pub fn count_cross_targets(samples: &[Vec<Value>], warm_uri: &str) -> usize {
    samples
        .iter()
        .filter(|locations| cross_target_resolved(locations, warm_uri))
        .count()
}

/// One contract decision the run failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Which gate failed, with the scenario it was measured over when the gate
    /// is per-scenario (`samples[warm]`, `cross_file_resolved`, ...).
    pub gate: String,
    /// The counts that explain the failure, phrased as what the run asked for
    /// and what it got.
    pub detail: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "gate={} detail={}", self.gate, self.detail)
    }
}

/// The verdicts of one harness run.
///
/// Every gate is a decision the acceptance list of asks for; a gate
/// records a [`Violation`] instead of printing, so the harness can report every
/// failure of the run and then exit non-zero exactly once.
#[derive(Debug, Default)]
pub struct ContractGates {
    violations: Vec<Violation>,
}

impl ContractGates {
    /// A run with no verdicts yet: clean until a gate says otherwise.
    pub fn new() -> ContractGates {
        ContractGates::default()
    }

    /// Record one failed decision.
    pub fn record(&mut self, gate: impl Into<String>, detail: impl Into<String>) {
        self.violations.push(Violation {
            gate: gate.into(),
            detail: detail.into(),
        });
    }

    /// The warm-up target has to answer before any timed sample means anything.
    pub fn warm_target(&mut self, answered: bool, retries: usize) {
        if !answered {
            self.record(
                "warm_target",
                format!("the warm jump target never produced a definition after {retries} retries"),
            );
        }
    }

    /// A scenario with fewer samples than asked for summarizes nothing: a
    /// `p50` of an empty list is not a latency measurement.
    pub fn scenario_samples(&mut self, scenario: &str, samples: usize, expected: usize) {
        if samples < expected {
            self.record(
                format!("samples[{scenario}]"),
                format!("expected {expected} timed samples, measured {samples}"),
            );
        }
    }

    /// Every cross-module sample has to resolve; a partial count is the
    /// resolution being unreliable, which is what this scenario exists to show.
    pub fn cross_file_resolved(&mut self, resolved: usize, samples: usize) {
        if resolved != samples {
            self.record(
                "cross_file_resolved",
                format!(
                    "{resolved} of {samples} samples resolved a target outside the anchor file \
                     ({}/{samples} never left the module)",
                    samples.saturating_sub(resolved)
                ),
            );
        }
    }

    /// A contention round that never answered its definition is a lost request,
    /// not a slow one.
    pub fn contention_responses(&mut self, answered: usize, rounds: usize) {
        if answered != rounds {
            self.record(
                "contention_responses",
                format!(
                    "the definition went unanswered in {} of {rounds} rounds; \
                     a missing response has no latency to summarize",
                    rounds - answered
                ),
            );
        }
    }

    /// `textDocument/typeDefinition` is served, so it has to be advertised.
    pub fn type_definition_advertised(&mut self, advertised: bool) {
        if !advertised {
            self.record(
                "typedefinition_not_advertised",
                "initialize did not advertise typeDefinitionProvider for a method the server serves",
            );
        }
    }

    /// ... and the request has to answer, not fail.
    ///
    /// A `MethodNotFound` refusal is the pre- contract this server no longer
    /// keeps; any other error is a broken answer. A successful answer is the
    /// only passing shape.
    pub fn type_definition_answered(&mut self, error_code: Option<i32>) {
        match error_code {
            None => {}
            Some(code) => self.record(
                "typedefinition_answered",
                format!("typeDefinition failed with code {code}; a served method must answer"),
            ),
        }
    }

    /// A cancelled request may be answered or refused, but the request after it
    /// must answer normally and every probe must come back.
    pub fn cancellation(&mut self, probes: usize, poisoned: usize, unanswered: usize) {
        if poisoned > 0 {
            self.record(
                "cancellation",
                format!(
                    "{poisoned} of {probes} follow-up requests failed after a $/cancelRequest: \
                     cancellation corrupted the session"
                ),
            );
        }
        if unanswered > 0 {
            self.record(
                "cancellation",
                format!("{unanswered} of {probes} cancelled requests never came back"),
            );
        }
    }

    /// The soak's own conclusion: an edit → jump → close round that stops
    /// answering is a regression, however late in the run it lands.
    pub fn soak(&mut self, failures: usize, rounds: usize) {
        if failures > 0 {
            self.record(
                "soak",
                format!("{failures} of {rounds} soak rounds answered no definition"),
            );
        }
    }

    /// A new session must reproduce the last known-good answer.
    pub fn reload_answer(&mut self, reproduced: bool) {
        if !reproduced {
            self.record(
                "no_stale_reuse_after_reload",
                "a fresh session over the same project did not reproduce the previous \
                 session's answer: either the value is stale or the answer is not reproducible",
            );
        }
    }

    /// The server has to exit cleanly on `shutdown` + `exit`.
    pub fn clean_shutdown(&mut self, success: bool, code: Option<i32>) {
        if !success {
            self.record(
                "shutdown",
                format!("the server exited with {code:?} after shutdown + exit"),
            );
        }
    }

    /// Whether the run is evidence: every gate passed.
    pub fn is_clean(&self) -> bool {
        self.violations.is_empty()
    }

    /// Every failed decision, in the order it was recorded.
    pub fn violations(&self) -> &[Violation] {
        &self.violations
    }

    /// The one-line verdict the harness prints last.
    pub fn status_line(&self) -> String {
        if self.is_clean() {
            return "contract status=pass violations=0".to_string();
        }
        format!("contract status=fail violations={}", self.violations.len())
    }

    /// One line per failed decision, each naming the gate and its counts.
    pub fn report_lines(&self) -> Vec<String> {
        self.violations
            .iter()
            .map(|violation| format!("contract_violation {}", violation))
            .collect()
    }
}
