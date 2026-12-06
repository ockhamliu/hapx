//! The layered interaction SLO contract and machine-readable report.
//!
//! # What this module is
//!
//! The contract is **layered**: an interactive request's end-to-end P95 must be
//! under 80 ms and its P99 under 150 ms on a frozen reference machine, while
//! whole-project work (references, diagnostics, formatting, indexing) gets its
//! own budgets, and cold start is reported separately from warm samples. This
//! module is the one definition of those layers, the one aggregation of samples
//! into cells, and the one JSON document the report consumers read.
//!
//! It is pure: no clock, no IO, no session. The example harness collects
//! [`Sample`]s and asks this module to [`summarize`](Series::summarize) them;
//! `cargo test` can therefore pin every decision — the percentile algorithm, the
//! forced separation of cold from warm, the refusal to judge an unfrozen run —
//! without starting a server.
//!
//! # Three clocks, never conflated
//!
//! [`Clock`] has three variants and every cell names exactly one:
//!
//! * [`Clock::EditorEndToEnd`] — the client's send → response-read wall time,
//!   the only clock the 80/150 SLO is judged on;
//! * [`Clock::ProtocolReceiveToWrite`] — the server's own `receive → write`
//!   bracket, available only from a debug build's protocol trace;
//! * [`Clock::ServerCompute`] — the server's compute bracket, likewise
//!   trace-only.
//!
//! A release build records no trace, so a release report carries the protocol
//! and compute clocks as `unavailable` cells with a reason, never as zeroes and
//! never silently mixed into the editor clock.
//!
//! # Cold and warm are separate cells
//!
//! [`Temperature`] separates cold start, first-usable, ready, hot and
//! edit-after states. Only [`Temperature::is_warm`] temperatures are judged by
//! the 80/150 envelope; the others are reported with their own sample counts and
//! stay unjudged until their budgets are frozen. [`Report::validate`] refuses a
//! report whose cold samples were folded into a warm cell.
//!
//! # Unfrozen means unjudged, and unjudged means incomplete
//!
//! [`Identity`] is the frozen header: release SHA, build identity, SDK/config
//! hash, the verified reference-machine declaration, cache/index mode, workload
//! version, repeats and budgets. [`Identity::unfrozen_reasons`] names every
//! missing field, and a cell whose report is unfrozen is [`Judgement::Unjudged`]
//! with that reason — a measured, unfrozen number is reported but never called a
//! pass.
//!
//! [`Report::verdict`] is the explicit answer: `clean` only when the header is
//! frozen, every budget is frozen, the repetition meets the contract, every
//! driven capability has cells, and every cell the contract judges is `met`.
//! Anything else is `incomplete`, with [`Report::incomplete_reasons`] naming
//! each missing piece. A busy-laptop run of one round of five requests is
//! therefore `incomplete`, not `clean`.
//!
//! # Audit samples
//!
//! Cells that exceed the 80 ms threshold, fail, are cancelled or fail their
//! semantic oracle keep their raw per-request samples in [`SampleRetention`],
//! capped at [`MAX_RETAINED_SAMPLES`] with an explicit `truncated` fact — never
//! silently dropped. The aggregates remain the source of the percentiles; the
//! retained samples are the audit trail for a tail or a failing verdict.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The report schema name.
pub const REPORT_SCHEMA: &str = "arkts-lsp/layered-interaction-slo";
/// The report schema version.
///
/// Version 2 added a `driven` reading to every [`CapabilityRow`]. Version 3
/// adds the checked reference-machine fields to [`Identity`], the retained
/// audit samples on [`Cell`] and the explicit [`Verdict`] with its
/// `incomplete_reasons`. A version-2 consumer would read a header that does not
/// say which profile was checked, so the version is bumped rather than extended
/// silently.
pub const REPORT_VERSION: u32 = 3;
/// The interactive end-to-end P95 budget, in milliseconds.
pub const INTERACTIVE_P95_MS: f64 = 80.0;
/// The interactive end-to-end P99 budget, in milliseconds.
pub const INTERACTIVE_P99_MS: f64 = 150.0;
/// The most raw samples one cell retains for audit. A cell with more qualifying
/// samples keeps the slowest ones and records `truncated = true` with the total
/// in `matched`; it never drops them silently.
pub const MAX_RETAINED_SAMPLES: usize = 256;
/// Measured hot rounds per cell.
pub const HOT_ROUNDS: u32 = 5;
/// Requests per hot round.
pub const REQUESTS_PER_ROUND: u32 = 1_000;
/// Cold/restart runs per cold cell.
pub const COLD_RUNS: u32 = 20;
/// The day this layer contract was written, before the first measurement.
pub const FROZEN_ON: &str = "2026-10-26";

/// Which clock a cell's durations were taken on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clock {
    /// Client send → response read: the editor's end-to-end clock.
    EditorEndToEnd,
    /// Server receive → response write, from the debug protocol trace.
    ProtocolReceiveToWrite,
    /// Server compute, from the debug protocol trace.
    ServerCompute,
}

impl Clock {
    /// Every clock, in report order.
    pub const ALL: [Clock; 3] = [
        Clock::EditorEndToEnd,
        Clock::ProtocolReceiveToWrite,
        Clock::ServerCompute,
    ];

    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Clock::EditorEndToEnd => "editor_end_to_end",
            Clock::ProtocolReceiveToWrite => "protocol_receive_to_write",
            Clock::ServerCompute => "server_compute",
        }
    }

    /// Whether this clock is the one the 80/150 SLO judges.
    pub const fn is_slo_clock(self) -> bool {
        matches!(self, Clock::EditorEndToEnd)
    }
}

/// The lifecycle state a sample was taken in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Temperature {
    /// The session's first request after `initialize`, before it is usable.
    ColdStart,
    /// The first request that could produce an answer.
    FirstUsable,
    /// The project generation is ready and the cache was primed.
    Ready,
    /// A repeated request inside one ready generation.
    Hot,
    /// The first request after a body edit, across the new snapshot.
    EditAfter,
}

impl Temperature {
    /// Every temperature, in report order.
    pub const ALL: [Temperature; 5] = [
        Temperature::ColdStart,
        Temperature::FirstUsable,
        Temperature::Ready,
        Temperature::Hot,
        Temperature::EditAfter,
    ];

    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Temperature::ColdStart => "cold_start",
            Temperature::FirstUsable => "first_usable",
            Temperature::Ready => "ready",
            Temperature::Hot => "hot",
            Temperature::EditAfter => "edit_after",
        }
    }

    /// Whether this is a warm sample the 80/150 envelope may judge.
    pub const fn is_warm(self) -> bool {
        matches!(
            self,
            Temperature::Ready | Temperature::Hot | Temperature::EditAfter
        )
    }

    /// Whether this is a cold sample that must stay outside the warm cells.
    pub const fn is_cold(self) -> bool {
        matches!(self, Temperature::ColdStart | Temperature::FirstUsable)
    }
}

/// Whether the server serves a capability at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Availability {
    /// The server serves it; the harness must drive it.
    Served,
    /// The server deliberately does not serve it. `issue` names the existing
    /// tracking issue, if one exists; the reason names the owning document.
    Deferred {
        /// The existing issue that owns the missing capability.
        issue: Option<u32>,
        /// Why it is deferred and where that is recorded.
        reason: String,
    },
}

impl Availability {
    /// The stable spelling (`served` or `deferred`).
    pub const fn name(&self) -> &'static str {
        match self {
            Availability::Served => "served",
            Availability::Deferred { .. } => "deferred",
        }
    }
}

/// Whether the reference-machine harness drives a capability.
///
/// This is the second half of the denominator contract: the capability list is
/// fixed (`Capability::ALL`), and this says which rows the harness can actually
/// record cells for. A row that is `Undriven` names its owner issue, so an
/// unimplemented capability is *tracked*, not dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Driven {
    /// The harness records at least one cell for the capability.
    Driven,
    /// The harness cannot record a cell; `owner_issue` names the existing issue
    /// that owns the missing implementation or fixture.
    Undriven {
        /// Why no cell can be recorded today.
        reason: String,
        /// The existing issue that owns delivering it.
        owner_issue: Option<u32>,
    },
}

impl Driven {
    /// The stable spelling (`driven` or `undriven`).
    pub const fn name(&self) -> &'static str {
        match self {
            Driven::Driven => "driven",
            Driven::Undriven { .. } => "undriven",
        }
    }

    /// Whether the harness drives the capability.
    pub const fn is_driven(&self) -> bool {
        matches!(self, Driven::Driven)
    }
}

/// One capability the layered contract covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// `initialize` handshake.
    Initialize,
    /// Opening a document (`textDocument/didOpen`).
    Open,
    /// A document change (`textDocument/didChange`).
    Change,
    /// Closing a document (`textDocument/didClose`).
    Close,
    /// Scope-level completion.
    CompletionScope,
    /// Member-access completion.
    CompletionMember,
    /// Auto-import completion.
    CompletionImport,
    /// Relative module-path completion.
    CompletionPath,
    /// `$r(...)` resource completion.
    CompletionResource,
    /// ArkUI attribute completion.
    #[serde(rename = "completion_arkui")]
    CompletionArkUi,
    /// `completionItem/resolve`.
    CompletionResolve,
    /// Hover.
    Hover,
    /// Definition inside the open file.
    Definition,
    /// Same-file navigation (definition and its aliases).
    SameFileNavigation,
    /// Cross-file navigation inside the project.
    CrossFileNavigation,
    /// Navigation into an SDK declaration.
    SdkNavigation,
    /// Document highlight.
    Highlight,
    /// Signature help.
    SignatureHelp,
    /// Workspace references.
    References,
    /// Rename and prepare-rename.
    Rename,
    /// Document symbols.
    Symbols,
    /// Semantic tokens (full).
    Tokens,
    /// Pull diagnostics.
    Diagnostics,
    /// Document formatting.
    Formatting,
    /// `$/cancelRequest` under load.
    Cancel,
    /// A reload that must not reuse a stale answer.
    Reload,
    /// Shutdown and exit.
    Shutdown,
}

impl Capability {
    /// Every capability the contract names, in report order.
    pub const ALL: [Capability; 27] = [
        Capability::Initialize,
        Capability::Open,
        Capability::Change,
        Capability::Close,
        Capability::CompletionScope,
        Capability::CompletionMember,
        Capability::CompletionImport,
        Capability::CompletionPath,
        Capability::CompletionResource,
        Capability::CompletionArkUi,
        Capability::CompletionResolve,
        Capability::Hover,
        Capability::Definition,
        Capability::SameFileNavigation,
        Capability::CrossFileNavigation,
        Capability::SdkNavigation,
        Capability::Highlight,
        Capability::SignatureHelp,
        Capability::References,
        Capability::Rename,
        Capability::Symbols,
        Capability::Tokens,
        Capability::Diagnostics,
        Capability::Formatting,
        Capability::Cancel,
        Capability::Reload,
        Capability::Shutdown,
    ];

    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Capability::Initialize => "initialize",
            Capability::Open => "open",
            Capability::Change => "change",
            Capability::Close => "close",
            Capability::CompletionScope => "completion_scope",
            Capability::CompletionMember => "completion_member",
            Capability::CompletionImport => "completion_import",
            Capability::CompletionPath => "completion_path",
            Capability::CompletionResource => "completion_resource",
            Capability::CompletionArkUi => "completion_arkui",
            Capability::CompletionResolve => "completion_resolve",
            Capability::Hover => "hover",
            Capability::Definition => "definition",
            Capability::SameFileNavigation => "same_file_navigation",
            Capability::CrossFileNavigation => "cross_file_navigation",
            Capability::SdkNavigation => "sdk_navigation",
            Capability::Highlight => "highlight",
            Capability::SignatureHelp => "signature_help",
            Capability::References => "references",
            Capability::Rename => "rename",
            Capability::Symbols => "symbols",
            Capability::Tokens => "tokens",
            Capability::Diagnostics => "diagnostics",
            Capability::Formatting => "formatting",
            Capability::Cancel => "cancel",
            Capability::Reload => "reload",
            Capability::Shutdown => "shutdown",
        }
    }

    /// Whether the server serves the capability, and if not, who owns it.
    ///
    /// Every capability in the contract's list is **served**: the last deferred
    /// row, `textDocument/formatting`, was delivered by
    /// (`docs/verification.md` records both full and range
    /// formatting as Supported). Whether a run *measures* a served capability is
    /// a separate fact, and that one lives in [`Capability::driven`] — the
    /// report carries both, and an unmeasured row is never folded into the
    /// measured subset.
    pub fn availability(self) -> Availability {
        Availability::Served
    }

    /// Whether the hermetic SLO harness drives the capability, and if not, who
    /// owns the missing measurement.
    ///
    /// This is the **driven matrix** asks for, next to
    /// [`availability`](Self::availability): availability says whether the
    /// server serves a capability at all, and `driven` says whether the
    /// reference-machine harness records cells for it. A capability the harness
    /// cannot drive stays in [`Capability::ALL`] with its owner issue — the
    /// denominator never shrinks to the measured subset.
    ///
    /// The matrix is a declaration, not a guess: `examples/scale_slo_bench.rs`
    /// records cells for every `Interactive`/`WholeFile` capability (its
    /// lifecycle, matrix, prefix, cancel and reload cells). `formatting` is the
    /// one undriven row because the SLO harness has no formatting probe yet:
    /// `docs/verification.md` records the server side as
    /// Supported while remains the open fmt parent, so the row is
    /// tracked against instead of being dropped.
    pub fn driven(self) -> Driven {
        match self {
            Capability::Formatting => Driven::Undriven {
                reason: "the SLO harness has no formatting probe yet, so no formatting cell \
                         can be measured;  remains the open fmt parent and the protocol \
                         coverage doc records the server side as Supported ()"
                    .to_owned(),
                owner_issue: Some(149),
            },
            _ => Driven::Driven,
        }
    }

    /// The layer the capability belongs to.
    pub const fn layer(self) -> Layer {
        match self {
            Capability::Initialize
            | Capability::Open
            | Capability::Change
            | Capability::Close
            | Capability::Cancel
            | Capability::Reload
            | Capability::Shutdown => Layer::Lifecycle,
            Capability::CompletionScope
            | Capability::CompletionMember
            | Capability::CompletionImport
            | Capability::CompletionPath
            | Capability::CompletionResource
            | Capability::CompletionArkUi
            | Capability::CompletionResolve
            | Capability::Hover
            | Capability::Definition
            | Capability::SameFileNavigation
            | Capability::CrossFileNavigation
            | Capability::SdkNavigation
            | Capability::Highlight
            | Capability::SignatureHelp => Layer::Interactive,
            Capability::References
            | Capability::Rename
            | Capability::Symbols
            | Capability::Tokens => Layer::WholeFile,
            Capability::Diagnostics | Capability::Formatting => Layer::WholeProject,
        }
    }

    /// Whether the 80/150 envelope judges this capability's warm editor cells.
    ///
    /// Whole-project work and whole-file sweeps are explicitly *not* judged by
    /// "complete within 80 ms": they get their own budgets once frozen.
    pub const fn judged_by_interactive_slo(self) -> bool {
        matches!(self.layer(), Layer::Interactive)
    }

    /// The stable name of the wire method the capability drives, when it has
    /// one.
    pub const fn method(self) -> Option<&'static str> {
        Some(match self {
            Capability::Initialize => "initialize",
            Capability::Open => "textDocument/didOpen",
            Capability::Change => "textDocument/didChange",
            Capability::Close => "textDocument/didClose",
            Capability::CompletionScope
            | Capability::CompletionMember
            | Capability::CompletionImport
            | Capability::CompletionPath
            | Capability::CompletionResource
            | Capability::CompletionArkUi => "textDocument/completion",
            Capability::CompletionResolve => "completionItem/resolve",
            Capability::Hover => "textDocument/hover",
            Capability::Definition
            | Capability::SameFileNavigation
            | Capability::CrossFileNavigation
            | Capability::SdkNavigation => "textDocument/definition",
            Capability::Highlight => "textDocument/documentHighlight",
            Capability::SignatureHelp => "textDocument/signatureHelp",
            Capability::References => "textDocument/references",
            Capability::Rename => "textDocument/rename",
            Capability::Symbols => "textDocument/documentSymbol",
            Capability::Tokens => "textDocument/semanticTokens/full",
            Capability::Diagnostics => "textDocument/diagnostic",
            Capability::Formatting => "textDocument/formatting",
            Capability::Cancel => "$/cancelRequest",
            Capability::Reload => "initialize",
            Capability::Shutdown => "shutdown",
        })
    }
}

/// The layer a capability belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    /// Lifecycle and control messages.
    Lifecycle,
    /// Local interactive requests the 80/150 envelope judges.
    Interactive,
    /// Whole-file sweeps (references/rename/symbols/tokens).
    WholeFile,
    /// Whole-project work (diagnostics/formatting).
    WholeProject,
}

impl Layer {
    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Layer::Lifecycle => "lifecycle",
            Layer::Interactive => "interactive",
            Layer::WholeFile => "whole_file",
            Layer::WholeProject => "whole_project",
        }
    }
}

/// How one request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Terminal {
    /// Answered, and the answer was the oracle's answer.
    Answered,
    /// Cancelled; exactly one terminal state, and no answer is claimed.
    Cancelled,
    /// Failed (an error response or no response).
    Failed,
    /// Retried after a transient failure; the retry's own latency is the sample.
    Retried,
}

/// One timed observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// Duration in microseconds. Microseconds are the storage unit so a report
    /// keeps sub-millisecond samples exactly until it renders milliseconds.
    pub micros: u64,
    /// How the request ended.
    pub terminal: Terminal,
    /// The semantic oracle's verdict, when the scenario has one.
    pub oracle: Option<bool>,
    /// The sample's ordinal inside its cell's series. [`Series::push`] stamps it;
    /// a retained audit sample keeps it so a reader can tell which request it
    /// was even when the retained set is truncated.
    #[serde(default)]
    pub index: u64,
}

impl Sample {
    /// A timed answered sample.
    pub const fn answered(micros: u64, oracle: bool) -> Sample {
        Sample {
            micros,
            terminal: Terminal::Answered,
            oracle: Some(oracle),
            index: 0,
        }
    }

    /// A timed answered sample whose oracle is **optional**: a completion
    /// anchor that measures nothing carries `None`, so it is unjudged instead
    /// of becoming a pass (see [`crate::candidate_oracle`]).
    pub const fn answered_with_oracle(micros: u64, oracle: Option<bool>) -> Sample {
        Sample {
            micros,
            terminal: Terminal::Answered,
            oracle,
            index: 0,
        }
    }

    /// A terminal sample with no oracle (a control message).
    pub const fn terminal(terminal: Terminal, micros: u64) -> Sample {
        Sample {
            micros,
            terminal,
            oracle: None,
            index: 0,
        }
    }

    /// The duration in milliseconds, rounded to three decimals.
    pub fn millis(self) -> f64 {
        let millis = self.micros as f64 / 1_000.0;
        (millis * 1_000.0).round() / 1_000.0
    }
}

/// The nearest-rank percentile of a sorted ascending series.
///
/// `rank = ceil(p/100 * n)`, one-indexed, clamped to `1..=n`, and the sample at
/// that rank is the percentile. No interpolation: a percentile is always one of
/// the observed samples, which is what makes `p99` reproducible from the raw
/// samples the report retains. An empty series has no percentile.
pub fn nearest_rank(sorted: &[f64], percent: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (percent / 100.0 * sorted.len() as f64).ceil() as usize;
    let index = rank.clamp(1, sorted.len()) - 1;
    Some(sorted[index])
}

/// The aggregate of one sample series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// Samples observed.
    pub count: u64,
    /// Nearest-rank P50, in milliseconds.
    pub p50_ms: Option<f64>,
    /// Nearest-rank P95, in milliseconds.
    pub p95_ms: Option<f64>,
    /// Nearest-rank P99, in milliseconds.
    pub p99_ms: Option<f64>,
    /// The slowest sample, in milliseconds.
    pub max_ms: Option<f64>,
    /// Samples at or above the 80 ms interactive budget.
    pub at_or_above_80ms: u64,
    /// Samples at or above the 150 ms interactive budget.
    pub at_or_above_150ms: u64,
    /// Cancelled samples.
    pub cancelled: u64,
    /// Failed samples.
    pub failed: u64,
    /// Retried samples.
    pub retried: u64,
    /// Samples with a semantic oracle verdict.
    pub oracle_checked: u64,
    /// Samples whose oracle verdict was `true`.
    pub oracle_passed: u64,
}

impl Stats {
    /// The empty series.
    pub const EMPTY: Stats = Stats {
        count: 0,
        p50_ms: None,
        p95_ms: None,
        p99_ms: None,
        max_ms: None,
        at_or_above_80ms: 0,
        at_or_above_150ms: 0,
        cancelled: 0,
        failed: 0,
        retried: 0,
        oracle_checked: 0,
        oracle_passed: 0,
    };
}

/// One series of samples for one (capability, temperature, clock) cell.
#[derive(Debug, Clone, Default)]
pub struct Series {
    samples: Vec<Sample>,
}

impl Series {
    /// An empty series.
    pub fn new() -> Series {
        Series::default()
    }

    /// Add one observation. The sample's [`Sample::index`] is stamped with its
    /// position in this series, so a retained sample names the request it was.
    pub fn push(&mut self, sample: Sample) {
        let mut sample = sample;
        sample.index = self.samples.len() as u64;
        self.samples.push(sample);
    }

    /// How many observations the series holds.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether the series holds no observation.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Every observation, in recording order. The report retains them so a
    /// slow-tail sample can be inspected, not just counted.
    pub fn samples(&self) -> &[Sample] {
        &self.samples
    }

    /// Aggregate the series.
    pub fn summarize(&self) -> Stats {
        if self.samples.is_empty() {
            return Stats::EMPTY;
        }
        // A failed sample has no duration: its `micros` is a placeholder, and
        // folding it in as 0 would pull every percentile down exactly when the
        // run is failing. Failures are counted in `failed`, never timed.
        let mut millis: Vec<f64> = self
            .samples
            .iter()
            .filter(|sample| sample.terminal != Terminal::Failed)
            .map(|sample| sample.millis())
            .collect();
        millis.sort_by(|left, right| left.total_cmp(right));
        let count = u64::try_from(self.samples.len()).unwrap_or(u64::MAX);
        Stats {
            count,
            p50_ms: nearest_rank(&millis, 50.0),
            p95_ms: nearest_rank(&millis, 95.0),
            p99_ms: nearest_rank(&millis, 99.0),
            max_ms: millis.last().copied(),
            at_or_above_80ms: u64::try_from(
                millis
                    .iter()
                    .filter(|value| **value >= INTERACTIVE_P95_MS)
                    .count(),
            )
            .unwrap_or(u64::MAX),
            at_or_above_150ms: u64::try_from(
                millis
                    .iter()
                    .filter(|value| **value >= INTERACTIVE_P99_MS)
                    .count(),
            )
            .unwrap_or(u64::MAX),
            cancelled: count_terminal(&self.samples, Terminal::Cancelled),
            failed: count_terminal(&self.samples, Terminal::Failed),
            retried: count_terminal(&self.samples, Terminal::Retried),
            oracle_checked: u64::try_from(
                self.samples
                    .iter()
                    .filter(|sample| sample.oracle.is_some())
                    .count(),
            )
            .unwrap_or(u64::MAX),
            oracle_passed: u64::try_from(
                self.samples
                    .iter()
                    .filter(|sample| sample.oracle == Some(true))
                    .count(),
            )
            .unwrap_or(u64::MAX),
        }
    }
}

fn count_terminal(samples: &[Sample], terminal: Terminal) -> u64 {
    u64::try_from(
        samples
            .iter()
            .filter(|sample| sample.terminal == terminal)
            .count(),
    )
    .unwrap_or(u64::MAX)
}

/// The raw samples a cell keeps so its verdict can be audited.
///
/// A cell qualifies when at least one request was at or above
/// [`INTERACTIVE_P95_MS`], failed, was cancelled or failed its semantic oracle.
/// The retained set is capped at [`MAX_RETAINED_SAMPLES`]: when more samples
/// qualify, the slowest are kept (ties by recording order) and `truncated` says
/// so with the full count in `matched`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleRetention {
    /// The threshold a timed sample had to reach to qualify, in milliseconds.
    pub threshold_ms: f64,
    /// How many samples qualified before the cap.
    pub matched: usize,
    /// How many samples are in `samples`.
    pub retained: usize,
    /// Whether the cap dropped qualifying samples. The count is in `matched`.
    pub truncated: bool,
    /// Why the cell qualified (`at_or_above_80ms`, `failed`, `cancelled`,
    /// `oracle_failed`, `verdict_missed`).
    pub reasons: Vec<String>,
    /// The retained observations, in recording order.
    pub samples: Vec<Sample>,
}

/// Build the retained audit set for one cell, or `None` when nothing qualified.
///
/// `verdict_missed` is defensive: every path that makes a cell `missed` (a
/// failed/cancelled sample, a failed oracle, an out-of-envelope percentile)
/// also qualifies at least one sample, but a future judgement rule must not be
/// able to produce a missed cell with no audit trail.
fn retention_for(series: &Series, judgement: &Judgement) -> Option<SampleRetention> {
    let mut reasons = std::collections::BTreeSet::new();
    let mut qualifying: Vec<Sample> = Vec::new();
    for sample in series.samples() {
        let mut qualifies = false;
        if sample.terminal != Terminal::Failed && sample.millis() >= INTERACTIVE_P95_MS {
            reasons.insert("at_or_above_80ms");
            qualifies = true;
        }
        if sample.terminal == Terminal::Failed {
            reasons.insert("failed");
            qualifies = true;
        }
        if sample.terminal == Terminal::Cancelled {
            reasons.insert("cancelled");
            qualifies = true;
        }
        if sample.oracle == Some(false) {
            reasons.insert("oracle_failed");
            qualifies = true;
        }
        if qualifies {
            qualifying.push(*sample);
        }
    }
    if matches!(judgement, Judgement::Missed { .. }) {
        reasons.insert("verdict_missed");
        if qualifying.is_empty() {
            qualifying = series.samples().to_vec();
        }
    }
    if qualifying.is_empty() {
        return None;
    }
    let matched = qualifying.len();
    let truncated = matched > MAX_RETAINED_SAMPLES;
    if truncated {
        // Keep the slowest tail: a failing P95 is audited by its worst requests,
        // not by whichever happened to run first.
        qualifying.sort_by(|left, right| {
            right
                .micros
                .cmp(&left.micros)
                .then(left.index.cmp(&right.index))
        });
        qualifying.truncate(MAX_RETAINED_SAMPLES);
        qualifying.sort_by_key(|sample| sample.index);
    }
    Some(SampleRetention {
        threshold_ms: INTERACTIVE_P95_MS,
        matched,
        retained: qualifying.len(),
        truncated,
        reasons: reasons.into_iter().map(str::to_owned).collect(),
        samples: qualifying,
    })
}

/// The verdict of one cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Judgement {
    /// The cell met its budget.
    Met {
        /// The cell's P95.
        p95_ms: Option<f64>,
        /// The cell's P99.
        p99_ms: Option<f64>,
    },
    /// The cell missed its budget.
    Missed {
        /// The cell's P95.
        p95_ms: Option<f64>,
        /// The cell's P99.
        p99_ms: Option<f64>,
        /// What failed, in the contract's words.
        reason: String,
    },
    /// No verdict: the sample floor was not met, the identity was unfrozen, or
    /// no semantic oracle was recorded. Missing evidence — a report with one of
    /// these is [`Verdict::Incomplete`].
    Unjudged {
        /// Why no verdict is possible.
        reason: String,
    },
    /// Deliberately outside the judged population: the contract assigns this
    /// cell no 80/150 verdict (a lifecycle/control cell, a whole-file sweep
    /// whose separate budget is pending, or a server-clock cell). It is
    /// recorded, and its absence of a verdict is not missing evidence.
    NotJudged {
        /// Why the contract does not judge it.
        reason: String,
    },
}

impl Judgement {
    /// Whether the cell met its budget.
    pub const fn is_met(&self) -> bool {
        matches!(self, Judgement::Met { .. })
    }

    /// Whether the cell was judged at all (`met` or `missed`).
    pub const fn is_judged(&self) -> bool {
        matches!(self, Judgement::Met { .. } | Judgement::Missed { .. })
    }

    /// Whether the contract deliberately assigns this cell no verdict.
    pub const fn is_not_judged(&self) -> bool {
        matches!(self, Judgement::NotJudged { .. })
    }
}

/// The frozen identity header. A result without a complete one is "unfrozen".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    /// The release commit the harness ran at.
    pub release_sha: Option<String>,
    /// The build identity: profile, version and binary digest, as the harness
    /// names it.
    pub build_identity: Option<String>,
    /// The corpus/SDK/configuration hash the sample was taken over.
    pub sdk_config_hash: Option<String>,
    /// Operating system name and version.
    pub os: Option<String>,
    /// Machine architecture.
    pub arch: Option<String>,
    /// Total physical memory in bytes.
    pub memory_bytes: Option<u64>,
    /// Logical CPUs the machine offers.
    pub cpus: Option<usize>,
    /// The machine model and CPU the live host reported (`ExampleModel /
    /// Example CPU`). Recorded on every run; required for a reference run.
    pub machine: Option<String>,
    /// The harness's own build profile (`release` or `debug`).
    pub build_profile: Option<String>,
    /// The **measured binary's** own build profile, from its `--version` line.
    /// Separate from `build_profile`: a release harness can launch a debug
    /// server, and a reference run refuses that mismatch.
    pub server_build_profile: Option<String>,
    /// Whether this machine is the contract's fixed reference machine. True
    /// only after a committed profile was checked field by field against the
    /// live host (`reference_machine::MachineProfile::verify`).
    pub reference_machine: bool,
    /// The verified reference profile: id, reviewer and review date. Present
    /// only for a verified reference run.
    pub reference_profile: Option<String>,
    /// The verified power/thermal declaration.
    pub power: Option<String>,
    /// The verified CPU concurrency policy (declared, not probeable).
    pub cpu_concurrency: Option<String>,
    /// The verified editor applicability, including the owning issues.
    pub editor: Option<String>,
    /// The cache/index profile the run used (`default`, `none`, `small`, …).
    pub cache_index_mode: Option<String>,
    /// The workload version: corpus label plus tree hash.
    pub workload_version: Option<String>,
    /// The repetition the run was configured for.
    pub repeats: Repeats,
    /// The budgets in force.
    pub budgets: Budgets,
}

/// The repetition policy a run declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repeats {
    /// Measured hot rounds.
    pub hot_rounds: u32,
    /// Requests per hot round.
    pub requests_per_round: u32,
    /// Cold/restart runs.
    pub cold_runs: u32,
}

impl Repeats {
    /// The contract's repetition: five rounds of a thousand requests, twenty
    /// cold runs.
    pub const CONTRACT: Repeats = Repeats {
        hot_rounds: HOT_ROUNDS,
        requests_per_round: REQUESTS_PER_ROUND,
        cold_runs: COLD_RUNS,
    };

    /// The smallest warm sample count that can be judged.
    pub const fn hot_sample_floor(&self) -> u64 {
        self.hot_rounds as u64 * self.requests_per_round as u64
    }
}

/// The budgets in force. `None` is "not frozen yet", never "no budget".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Budgets {
    /// Interactive editor end-to-end P95, in milliseconds.
    pub interactive_p95_ms: f64,
    /// Interactive editor end-to-end P99, in milliseconds.
    pub interactive_p99_ms: f64,
    /// The first-usable budget, once frozen.
    pub first_usable_ms: Option<f64>,
    /// The ready budget, once frozen.
    pub ready_ms: Option<f64>,
    /// The full references completion budget, once frozen.
    pub references_complete_ms: Option<f64>,
    /// The steady RSS budget, once frozen.
    pub steady_rss_bytes: Option<u64>,
    /// The peak RSS budget, once frozen.
    pub peak_rss_bytes: Option<u64>,
}

impl Budgets {
    /// The contract's budgets: only the interactive pair is frozen; the cold,
    /// references and memory budgets are explicitly not yet frozen.
    pub const CONTRACT: Budgets = Budgets {
        interactive_p95_ms: INTERACTIVE_P95_MS,
        interactive_p99_ms: INTERACTIVE_P99_MS,
        first_usable_ms: None,
        ready_ms: None,
        references_complete_ms: None,
        steady_rss_bytes: None,
        peak_rss_bytes: None,
    };
}

impl Identity {
    /// Every field that is missing, in report order. Empty means frozen.
    pub fn unfrozen_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.release_sha.is_none() {
            reasons.push("release_sha".to_owned());
        }
        if self.build_identity.is_none() {
            reasons.push("build_identity".to_owned());
        }
        if self.sdk_config_hash.is_none() {
            reasons.push("sdk_config_hash".to_owned());
        }
        if self.os.is_none() {
            reasons.push("os".to_owned());
        }
        if self.arch.is_none() {
            reasons.push("arch".to_owned());
        }
        if self.memory_bytes.is_none() {
            reasons.push("memory_bytes".to_owned());
        }
        if self.cpus.is_none() {
            reasons.push("cpus".to_owned());
        }
        if self.cache_index_mode.is_none() {
            reasons.push("cache_index_mode".to_owned());
        }
        if self.workload_version.is_none() {
            reasons.push("workload_version".to_owned());
        }
        if self.machine.is_none() {
            reasons.push("machine".to_owned());
        }
        if self.build_profile.is_none() {
            reasons.push("build_profile".to_owned());
        }
        if self.server_build_profile.is_none() {
            reasons.push("server_build_profile".to_owned());
        }
        if !self.reference_machine {
            reasons.push("reference_machine".to_owned());
        } else {
            // A reference claim is only frozen when the profile that verified it
            // and the facts it declared are in the header. A bare `true` with no
            // profile is exactly the untrusted flag this field replaced.
            if self.reference_profile.is_none() {
                reasons.push("reference_profile".to_owned());
            }
            if self.power.is_none() {
                reasons.push("power".to_owned());
            }
            if self.cpu_concurrency.is_none() {
                reasons.push("cpu_concurrency".to_owned());
            }
            if self.editor.is_none() {
                reasons.push("editor".to_owned());
            }
        }
        reasons
    }

    /// The budgets the contract says are frozen *after* the baseline, not with
    /// the interactive envelope: cold start, full references completion and the
    /// memory ceilings. Their absence does not make the interactive header
    /// unfrozen; it is reported as pending, and every cold cell stays unjudged
    /// until the budget is frozen.
    pub fn pending_budgets(&self) -> Vec<&'static str> {
        let mut pending = Vec::new();
        if self.budgets.first_usable_ms.is_none() {
            pending.push("first_usable_ms");
        }
        if self.budgets.ready_ms.is_none() {
            pending.push("ready_ms");
        }
        if self.budgets.references_complete_ms.is_none() {
            pending.push("references_complete_ms");
        }
        if self.budgets.steady_rss_bytes.is_none() {
            pending.push("steady_rss_bytes");
        }
        if self.budgets.peak_rss_bytes.is_none() {
            pending.push("peak_rss_bytes");
        }
        pending
    }

    /// Whether every field the frozen header needs is present.
    pub fn is_frozen(&self) -> bool {
        self.unfrozen_reasons().is_empty()
    }
}

/// One capability's row in the manifest: it stays in the denominator even when
/// the harness drives no cell for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityRow {
    /// The capability.
    pub capability: String,
    /// Its layer.
    pub layer: String,
    /// The wire method it drives.
    pub method: Option<String>,
    /// Whether the server serves it.
    pub availability: Availability,
    /// Whether the harness drives it in this run, and if not, who owns the
    /// missing measurement.
    pub driven: Driven,
    /// Cells the report carries for it.
    pub cells: usize,
    /// Whether the 80/150 envelope judges its warm editor cells.
    pub judged_by_interactive_slo: bool,
}

/// The corpus a report was measured over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusRef {
    /// The corpus label (`1m`, `5m`, `10m`, `custom-…`).
    pub label: String,
    /// The requested line floor.
    pub target_lines: u64,
    /// The lines actually generated.
    pub source_lines: u64,
    /// The `.ets` file count.
    pub source_files: u64,
    /// Total bytes.
    pub bytes: u64,
    /// The manifest's tree hash.
    pub tree_hash: String,
    /// The manifest's SDK/config hash.
    pub sdk_config_hash: String,
    /// The workload page fixture the capability probes anchor in, when the run
    /// wrote one. It is part of the measured project but not of the generator's
    /// manifest, so it is reported here instead of being silently omitted.
    pub workload_page: Option<WorkloadPage>,
}

/// The hand-written workload fixture the capability probes anchor in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadPage {
    /// Its project-relative path.
    pub relative: String,
    /// Files the fixture adds (the page and its two siblings).
    pub files: u64,
    /// Lines those files add.
    pub lines: u64,
    /// Bytes those files add.
    pub bytes: u64,
}

/// One cell of the report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cell {
    /// The capability.
    pub capability: Capability,
    /// The lifecycle state.
    pub temperature: Temperature,
    /// The clock.
    pub clock: Clock,
    /// The aggregate.
    #[serde(flatten)]
    pub stats: Stats,
    /// The verdict.
    pub judgement: Judgement,
    /// Raw samples retained for audit, when the cell exceeded the 80 ms
    /// threshold, failed, was cancelled or failed its oracle. Absent means
    /// nothing qualified, not that the series was discarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<SampleRetention>,
}

/// One row of the `SamplePage.ets:21` prefix sequence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrefixRow {
    /// The typed prefix (`R`, `Re`, `Res`, `Resi`, or the full token).
    pub prefix: String,
    /// The lifecycle state (hot repeat or edit-after).
    pub temperature: Temperature,
    /// The clock.
    pub clock: Clock,
    /// The aggregate.
    #[serde(flatten)]
    pub stats: Stats,
    /// The verdict.
    pub judgement: Judgement,
}

/// One cold phase's timing (`T_first_usable`, `T_ready`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColdPhase {
    /// The phase name (`first_usable`, `ready`).
    pub phase: String,
    /// The aggregate over the cold runs.
    #[serde(flatten)]
    pub stats: Stats,
    /// The verdict against the phase budget, when one is frozen.
    pub judgement: Judgement,
}

/// One memory reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRow {
    /// The phase the reading was taken at (`startup`, `ready`, `hot`, `churn`).
    pub phase: String,
    /// Steady live heap, when the counting allocator was registered.
    pub steady_bytes: Option<u64>,
    /// Peak live heap inside the phase.
    pub peak_bytes: Option<u64>,
    /// Resident set size, when the platform reports one.
    pub rss_bytes: Option<u64>,
    /// Pinned bytes (the hot working set), when the owning module exposes it.
    pub pinned_bytes: Option<u64>,
    /// Queued bytes, when the scheduler exposes it.
    pub queued_bytes: Option<u64>,
    /// Running bytes, when the scheduler exposes it.
    pub running_bytes: Option<u64>,
    /// Bytes per additional million source lines, when two sizes were measured.
    pub per_million_loc_bytes: Option<u64>,
    /// Bytes per open file, when that increment was measured.
    pub per_open_file_bytes: Option<u64>,
    /// Quantities this reading could not provide, with the reason.
    pub unavailable: Vec<String>,
}

/// Every memory row and the measurements that were unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryReport {
    /// The rows, in phase order.
    pub rows: Vec<MemoryRow>,
    /// Measurements the platform could not provide, with the reason.
    pub unavailable: Vec<String>,
}

/// The report's explicit verdict. `Clean` is evidence; every other outcome is
/// `Incomplete` with named reasons — never silently "clean".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Frozen header, frozen budgets, contract repetition, every driven
    /// capability measured, and every judged cell `met`.
    Clean,
    /// At least one piece of required evidence is missing or failed; the
    /// reasons are in [`Report::incomplete_reasons`].
    Incomplete,
}

impl Verdict {
    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Verdict::Clean => "clean",
            Verdict::Incomplete => "incomplete",
        }
    }
}

/// Independent scenario denominator of the scale harness.
pub const WORKLOAD_SCENARIOS: [&str; 8] = [
    "multi_edit_recovery_cold_oracle",
    "first_unvisited_file",
    "large_directory",
    "sdk_reload",
    "config_reload",
    "mixed_background",
    "cache_pressure",
    "ten_million_functional_oracle",
];

/// An independently driven workload; samples never join the warm capability cells.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadCell {
    /// Stable scenario name, including unavailable scenarios in the denominator.
    pub scenario: String,
    /// Only the client round-trip is measured by this driver.
    pub clock: Clock,
    /// Planned request attempts, including errors and cancellations.
    pub expected_requests: u64,
    /// Every terminal attempt, without retry replacement or success filtering.
    pub samples: Vec<Sample>,
    /// Summary over exactly the retained attempts.
    pub stats: Stats,
    /// These functional scenarios have no frozen latency budget of their own.
    pub judgement: Judgement,
    /// One hash per observed answer; failed/cancelled attempts carry `None`.
    pub output_hashes: Vec<Option<String>>,
    /// Fresh-session oracle answers for the matching mutation input sequence.
    pub cold_oracle_hashes: Vec<Option<String>>,
    /// Native runtime snapshots, preserving each metric's availability/unit.
    pub runtime_snapshots: Vec<serde_json::Value>,
    /// Actual LSP document versions sent by the scenario.
    pub versions: Vec<i32>,
    /// Content identities in the same order as the versions or reloads.
    pub input_hashes: Vec<String>,
    /// Publication revisions returned by explicit reloads.
    pub generations: Vec<u64>,
    /// Whether documents, changed inputs and the child were cleaned up.
    pub cleaned_up: bool,
    /// Missing clocks, unexecuted scenarios or unobserved cache eviction.
    pub unavailable: Vec<String>,
}

/// Functional evidence is independent of machine identity and numeric SLO budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionalSummary {
    pub passed: bool,
    pub applicable: usize,
    pub skipped: Vec<String>,
    pub reasons: Vec<String>,
}

/// Judge only applicable functional answers, attempt completeness and cleanup.
pub fn summarize_workloads(rows: &[WorkloadCell], source_lines: u64) -> FunctionalSummary {
    let mut summary = FunctionalSummary {
        passed: false,
        applicable: 0,
        skipped: Vec::new(),
        reasons: Vec::new(),
    };
    if rows.len() != WORKLOAD_SCENARIOS.len()
        || WORKLOAD_SCENARIOS
            .iter()
            .any(|name| rows.iter().filter(|row| row.scenario == *name).count() != 1)
    {
        summary
            .reasons
            .push("scenario denominator is missing, duplicated or unknown".to_owned());
    }
    for row in rows {
        if row.scenario == "ten_million_functional_oracle" && source_lines < 10_000_000 {
            summary.skipped.push(row.scenario.clone());
            continue;
        }
        summary.applicable += 1;
        let mut observed = Series::new();
        for sample in &row.samples {
            observed.push(*sample);
        }
        if observed.summarize() != row.stats || row.output_hashes.len() != row.samples.len() {
            summary
                .reasons
                .push(format!("{}: inconsistent raw evidence", row.scenario));
        }
        if !row.cleaned_up
            || row.stats.count == 0
            || row.stats.count != row.expected_requests
            || row.samples.len() as u64 != row.stats.count
            || row.stats.oracle_passed != row.stats.count
        {
            summary.reasons.push(format!(
                "{}: missing/failed answers or cleanup",
                row.scenario
            ));
        }
    }
    summary.passed = summary.applicable > 0 && summary.reasons.is_empty();
    summary
}

/// The machine-readable interaction report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// [`REPORT_SCHEMA`].
    pub schema: String,
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// The frozen header.
    pub identity: Identity,
    /// The corpus, when the run generated one.
    pub corpus: Option<CorpusRef>,
    /// Every capability, driven or not: the denominator.
    pub capabilities: Vec<CapabilityRow>,
    /// The warm and lifecycle cells.
    pub cells: Vec<Cell>,
    /// The prefix sequence.
    pub prefix: Vec<PrefixRow>,
    /// Independent mutation, reload and pressure scenario denominator.
    #[serde(default)]
    pub workloads: Vec<WorkloadCell>,
    /// Applicable functional verdict; never implies a clean SLO report.
    #[serde(default)]
    pub functional: Option<FunctionalSummary>,
    /// The cold phases.
    pub cold: Vec<ColdPhase>,
    /// The memory readings.
    pub memory: MemoryReport,
    /// What the report does and does not claim.
    pub notes: Vec<String>,
    /// What remains for, in the report's own words.
    pub deferrals: Vec<String>,
    /// The explicit verdict. `clean` only when every piece of evidence exists.
    pub verdict: Verdict,
    /// Every reason the verdict is `incomplete`, in report order. Empty exactly
    /// when the verdict is `clean`.
    pub incomplete_reasons: Vec<String>,
    /// The [`Report::is_clean`] aggregate, serialized so a consumer does not
    /// have to reimplement the rule. Always equals `verdict == clean`.
    pub clean: bool,
    /// Whether the identity header is frozen (`clean` requires it).
    pub frozen: bool,
}

impl Report {
    /// The cells the 80/150 envelope may judge.
    pub fn warm_cells(&self) -> impl Iterator<Item = &Cell> {
        self.cells.iter().filter(|cell| cell.temperature.is_warm())
    }

    /// Whether the report is evidence: the identity is frozen, every budget is
    /// frozen, the repetition meets the contract, every driven capability has at
    /// least one cell, and every cell the contract judges is `met`.
    ///
    /// An unfrozen header, a pending budget, a short repetition, a missing
    /// driven cell, an unjudged cell or a single missed cell all make this
    /// `false`. `false` is the honest answer for a partial run; it never means
    /// the report is invalid.
    pub fn is_clean(&self) -> bool {
        self.incomplete_reasons().is_empty()
    }

    /// Every reason the report is not evidence, in report order.
    ///
    /// This is the explicit `incomplete` encoding: the four rules that used to
    /// hide behind a `clean` bool — a pending budget, a repetition below the
    /// contract, an unjudged cell and a header that is not frozen — each name
    /// themselves here instead of being skipped by an `all(met)` filter.
    pub fn incomplete_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        for field in self.identity.unfrozen_reasons() {
            reasons.push(format!("identity field `{field}` is not frozen"));
        }
        let pending = self.identity.pending_budgets();
        if !pending.is_empty() {
            reasons.push(format!("budgets not frozen: {}", pending.join(", ")));
        }
        let repeats = self.identity.repeats;
        let contract = Repeats::CONTRACT;
        if repeats.hot_rounds < contract.hot_rounds
            || repeats.requests_per_round < contract.requests_per_round
        {
            reasons.push(format!(
                "warm repetition {}×{} is below the contract {}×{}",
                repeats.hot_rounds,
                repeats.requests_per_round,
                contract.hot_rounds,
                contract.requests_per_round
            ));
        }
        if repeats.cold_runs < contract.cold_runs {
            reasons.push(format!(
                "{} cold run(s) is below the contract {}",
                repeats.cold_runs, contract.cold_runs
            ));
        }
        if let Err(problems) = self.validate() {
            for problem in problems {
                reasons.push(format!("report contradicts itself: {problem}"));
            }
        }
        for row in &self.workloads {
            if let Judgement::Unjudged { reason } = &row.judgement {
                reasons.push(format!("workload `{}` is unjudged: {reason}", row.scenario));
            }
            if row.samples.len() as u64 != row.expected_requests
                || row.stats.failed > 0
                || row.stats.oracle_passed != row.stats.count
                || !row.cleaned_up
            {
                reasons.push(format!(
                    "workload `{}` has incomplete or failed attempts",
                    row.scenario
                ));
            }
            if row.samples.is_empty() {
                reasons.push(format!("workload `{}` was not driven", row.scenario));
            }
        }
        for row in &self.capabilities {
            if row.driven.is_driven() && row.cells == 0 {
                reasons.push(format!(
                    "driven capability `{}` has no cell",
                    row.capability
                ));
            }
        }
        for cell in &self.cells {
            match &cell.judgement {
                Judgement::Met { .. } => {}
                Judgement::Missed { reason, .. } => reasons.push(format!(
                    "cell {}/{}/{} missed: {reason}",
                    cell.capability.name(),
                    cell.temperature.name(),
                    cell.clock.name()
                )),
                Judgement::Unjudged { reason } => reasons.push(format!(
                    "cell {}/{}/{} is unjudged: {reason}",
                    cell.capability.name(),
                    cell.temperature.name(),
                    cell.clock.name()
                )),
                Judgement::NotJudged { .. } => {
                    // A deliberate `not_judged` is not missing evidence, but it
                    // must not hide a budget the contract *has* frozen: that
                    // would let a cell opt out of a judgement that exists.
                    if (cell.capability == Capability::References
                        || cell.capability == Capability::Rename)
                        && cell.temperature.is_warm()
                        && cell.clock.is_slo_clock()
                        && self.identity.budgets.references_complete_ms.is_some()
                    {
                        reasons.push(format!(
                            "cell {}/{}/{} is not judged although the references budget is frozen",
                            cell.capability.name(),
                            cell.temperature.name(),
                            cell.clock.name()
                        ));
                    }
                }
            }
        }
        for row in &self.prefix {
            match &row.judgement {
                Judgement::Met { .. } | Judgement::NotJudged { .. } => {}
                Judgement::Missed { reason, .. } => reasons.push(format!(
                    "prefix row `{}`/{} missed: {reason}",
                    row.prefix,
                    row.temperature.name()
                )),
                Judgement::Unjudged { reason } => reasons.push(format!(
                    "prefix row `{}`/{} is unjudged: {reason}",
                    row.prefix,
                    row.temperature.name()
                )),
            }
        }
        for phase in &self.cold {
            match &phase.judgement {
                Judgement::Met { .. } | Judgement::NotJudged { .. } => {}
                Judgement::Missed { reason, .. } => {
                    reasons.push(format!("cold phase `{}` missed: {reason}", phase.phase));
                }
                Judgement::Unjudged { reason } => {
                    reasons.push(format!(
                        "cold phase `{}` is unjudged: {reason}",
                        phase.phase
                    ));
                }
            }
        }
        reasons
    }

    /// Every way the report contradicts itself.
    ///
    /// The important one is cold/warm separation: a cell with a cold
    /// [`Temperature`] may not carry a verdict, and a `met` verdict may not sit
    /// on a non-warm temperature or a non-editor clock. Cold phases live in
    /// [`Report::cold`], so a cold sample cannot be silently counted as warm.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        if self.schema != REPORT_SCHEMA {
            problems.push(format!(
                "schema is {:?}, expected {REPORT_SCHEMA:?}",
                self.schema
            ));
        }
        if self.version != REPORT_VERSION {
            problems.push(format!(
                "version is {}, expected {REPORT_VERSION}",
                self.version
            ));
        }
        if self.capabilities.len() != Capability::ALL.len() {
            problems.push(format!(
                "the denominator lists {} capabilities, the contract names {}",
                self.capabilities.len(),
                Capability::ALL.len()
            ));
        }
        let functional = (!self.workloads.is_empty()).then(|| {
            summarize_workloads(
                &self.workloads,
                self.corpus.as_ref().map_or(0, |corpus| corpus.source_lines),
            )
        });
        if self.functional != functional {
            problems.push("functional summary contradicts applicable workload evidence".to_owned());
        }
        if !self.workloads.is_empty() {
            if self.workloads.len() != WORKLOAD_SCENARIOS.len() {
                problems.push(
                    "workload denominator population differs from the scenario contract".to_owned(),
                );
            }
            for name in WORKLOAD_SCENARIOS {
                if self
                    .workloads
                    .iter()
                    .filter(|row| row.scenario == name)
                    .count()
                    != 1
                {
                    problems.push(format!(
                        "workload `{name}` is missing or duplicated in denominator"
                    ));
                }
            }
            for row in &self.workloads {
                if row.clock != Clock::EditorEndToEnd
                    || matches!(
                        row.judgement,
                        Judgement::Met { .. } | Judgement::Missed { .. }
                    )
                {
                    problems.push(format!(
                        "workload `{}` claims an unmeasured clock or unfrozen latency verdict",
                        row.scenario
                    ));
                }
                let mut series = Series::new();
                for sample in &row.samples {
                    series.push(*sample);
                }
                if series.summarize() != row.stats || row.output_hashes.len() != row.samples.len() {
                    problems.push(format!(
                        "workload `{}` counters/answer hashes disagree with attempts",
                        row.scenario
                    ));
                }
            }
        }
        for capability in Capability::ALL {
            if !self
                .capabilities
                .iter()
                .any(|row| row.capability == capability.name())
            {
                problems.push(format!(
                    "capability {:?} is missing from the denominator",
                    capability.name()
                ));
            }
        }
        for row in &self.capabilities {
            match &row.driven {
                Driven::Undriven {
                    owner_issue,
                    reason,
                } => {
                    if owner_issue.is_none() {
                        problems.push(format!(
                            "capability {:?} is undriven without an owning issue",
                            row.capability
                        ));
                    }
                    if reason.trim().is_empty() {
                        problems.push(format!(
                            "capability {:?} is undriven without a reason",
                            row.capability
                        ));
                    }
                    if row.cells > 0 {
                        problems.push(format!(
                            "capability {:?} is undriven but carries {} cell(s)",
                            row.capability, row.cells
                        ));
                    }
                }
                Driven::Driven => {
                    // A driven row with zero cells is a *partial run*, not a
                    // contradiction: `is_clean` refuses to call such a report
                    // evidence, while `validate` only rejects statements that
                    // contradict themselves.
                    if !matches!(row.availability, Availability::Served) {
                        problems.push(format!(
                            "capability {:?} is driven while the server does not serve it",
                            row.capability
                        ));
                    }
                }
            }
        }
        let mut seen: BTreeMap<(Capability, Temperature, Clock), usize> = BTreeMap::new();
        for cell in &self.cells {
            if cell.temperature.is_cold() && cell.judgement.is_judged() {
                problems.push(format!(
                    "cold cell {}/{}/{} carries a verdict; a cold sample can never be judged by                      the warm envelope",
                    cell.capability.name(),
                    cell.temperature.name(),
                    cell.clock.name()
                ));
            }
            if !cell.temperature.is_warm() && cell.judgement.is_met() {
                problems.push(format!(
                    "cell {}/{}/{} is judged met outside a warm temperature",
                    cell.capability.name(),
                    cell.temperature.name(),
                    cell.clock.name()
                ));
            }
            *seen
                .entry((cell.capability, cell.temperature, cell.clock))
                .or_default() += 1;
        }
        for (key, count) in seen {
            if count > 1 {
                problems.push(format!(
                    "cell {}/{}/{} appears {count} times; a cell is one series",
                    key.0.name(),
                    key.1.name(),
                    key.2.name()
                ));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    /// One JSON document.
    pub fn json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// The report as Markdown, for `docs/performance/`.
    pub fn to_markdown(&self) -> String {
        let mut text = String::new();
        text.push_str("# Layered interaction SLO report\n\n");
        text.push_str(&format!(
            "Schema `{}` version {}; frozen header: **{}**; verdict: **{}**\n\n",
            self.schema,
            self.version,
            if self.identity.is_frozen() {
                "frozen"
            } else {
                "UNFROZEN"
            },
            self.verdict.name()
        ));
        if !self.incomplete_reasons.is_empty() {
            text.push_str("Incomplete reasons:\n");
            for reason in &self.incomplete_reasons {
                text.push_str(&format!("- {reason}\n"));
            }
            text.push('\n');
        }
        if let Some(corpus) = &self.corpus {
            text.push_str(&format!(
                "Corpus `{}`: {} lines, {} files, {} bytes, tree `{}`.\n\n",
                corpus.label,
                corpus.source_lines,
                corpus.source_files,
                corpus.bytes,
                corpus.tree_hash
            ));
        }
        if !self.identity.is_frozen() {
            text.push_str("Unfrozen fields:");
            for reason in self.identity.unfrozen_reasons() {
                text.push_str(&format!(" `{reason}`"));
            }
            text.push_str("\n\n");
        }
        text.push_str("## Warm cells (editor end-to-end judged by 80/150 ms)\n\n");
        text.push_str(
            "| capability | temperature | clock | n | P50 ms | P95 ms | P99 ms | max ms | \
             ≥80 ms | ≥150 ms | cancel | fail | retry | oracle | verdict |\n\
             | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | \
             ---: | --- | --- |\n",
        );
        for cell in &self.cells {
            text.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}/{} | {} |\n",
                cell.capability.name(),
                cell.temperature.name(),
                cell.clock.name(),
                cell.stats.count,
                render_ms(cell.stats.p50_ms),
                render_ms(cell.stats.p95_ms),
                render_ms(cell.stats.p99_ms),
                render_ms(cell.stats.max_ms),
                cell.stats.at_or_above_80ms,
                cell.stats.at_or_above_150ms,
                cell.stats.cancelled,
                cell.stats.failed,
                cell.stats.retried,
                cell.stats.oracle_passed,
                cell.stats.oracle_checked,
                render_judgement(&cell.judgement),
            ));
        }
        for cell in &self.cells {
            if let Some(retention) = &cell.samples {
                text.push_str(&format!(
                    "\nRetained audit samples for {}/{}/{}: {} of {} qualifying sample(s), cap {} \
                     (truncated: {}); reasons: {}.\n",
                    cell.capability.name(),
                    cell.temperature.name(),
                    cell.clock.name(),
                    retention.retained,
                    retention.matched,
                    MAX_RETAINED_SAMPLES,
                    retention.truncated,
                    retention.reasons.join(", ")
                ));
            }
        }
        if !self.prefix.is_empty() {
            text.push_str("\n## SamplePage.ets:21 prefix sequence\n\n");
            text.push_str(
                "| prefix | temperature | n | P50 ms | P95 ms | P99 ms | max ms | ≥80 ms | oracle | \
                 verdict |\n\
                 | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |\n",
            );
            for row in &self.prefix {
                text.push_str(&format!(
                    "| `{}` | {} | {} | {} | {} | {} | {} | {} | {}/{} | {} |\n",
                    row.prefix,
                    row.temperature.name(),
                    row.stats.count,
                    render_ms(row.stats.p50_ms),
                    render_ms(row.stats.p95_ms),
                    render_ms(row.stats.p99_ms),
                    render_ms(row.stats.max_ms),
                    row.stats.at_or_above_80ms,
                    row.stats.oracle_passed,
                    row.stats.oracle_checked,
                    render_judgement(&row.judgement),
                ));
            }
        }
        if let Some(summary) = &self.functional {
            text.push_str(&format!("\nFunctional oracle summary: passed={}, applicable={}, skipped={:?}. This is independent of the SLO verdict.\n",summary.passed,summary.applicable,summary.skipped));
        }
        if !self.workloads.is_empty() {
            text.push_str("\n## Independent functional workloads\n\n| Scenario | Planned | Observed | Oracle pass | Failed | Cancelled | Retried | Cleanup | Judgement |\n| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |\n");
            for row in &self.workloads {
                text.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                    row.scenario,
                    row.expected_requests,
                    row.stats.count,
                    row.stats.oracle_passed,
                    row.stats.failed,
                    row.stats.cancelled,
                    row.stats.retried,
                    row.cleaned_up,
                    render_judgement(&row.judgement)
                ));
            }
            let unavailable: Vec<_> = self
                .workloads
                .iter()
                .flat_map(|row| {
                    row.unavailable
                        .iter()
                        .map(move |reason| format!("- {}: {}\n", row.scenario, reason))
                })
                .collect();
            if !unavailable.is_empty() {
                text.push_str("\nUnavailable evidence (unjudged, never a pass):\n\n");
                for line in unavailable {
                    text.push_str(&line);
                }
            }
        }
        if !self.cold.is_empty() {
            text.push_str("\n## Cold phases (separate; not mixed into warm)\n\n");
            text.push_str("| phase | runs | P50 ms | P95 ms | max ms | verdict |\n");
            text.push_str("| --- | ---: | ---: | ---: | ---: | --- |\n");
            for phase in &self.cold {
                text.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} |\n",
                    phase.phase,
                    phase.stats.count,
                    render_ms(phase.stats.p50_ms),
                    render_ms(phase.stats.p95_ms),
                    render_ms(phase.stats.max_ms),
                    render_judgement(&phase.judgement),
                ));
            }
        }
        if !self.memory.rows.is_empty() || !self.memory.unavailable.is_empty() {
            text.push_str("\n## Memory\n\n");
            text.push_str(
                "| phase | steady | peak | rss | pinned | queued | running | per 1M LOC | per open \
                 file |\n\
                 | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n",
            );
            for row in &self.memory.rows {
                text.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                    row.phase,
                    render_bytes(row.steady_bytes),
                    render_bytes(row.peak_bytes),
                    render_bytes(row.rss_bytes),
                    render_bytes(row.pinned_bytes),
                    render_bytes(row.queued_bytes),
                    render_bytes(row.running_bytes),
                    render_bytes(row.per_million_loc_bytes),
                    render_bytes(row.per_open_file_bytes),
                ));
            }
            for reason in &self.memory.unavailable {
                text.push_str(&format!("\nMemory unavailable: {reason}\n"));
            }
        }
        if !self.deferrals.is_empty() {
            text.push_str("\n## Remaining work\n\n");
            for deferral in &self.deferrals {
                text.push_str(&format!("- {deferral}\n"));
            }
        }
        text
    }
}

fn render_ms(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.3}"),
        None => "—".to_owned(),
    }
}

fn render_bytes(value: Option<u64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "unavailable".to_owned(),
    }
}

fn render_judgement(judgement: &Judgement) -> String {
    match judgement {
        Judgement::Met { .. } => "met".to_owned(),
        Judgement::Missed { reason, .. } => format!("MISSED: {reason}"),
        Judgement::Unjudged { reason } => format!("unjudged: {reason}"),
        Judgement::NotJudged { reason } => format!("not judged: {reason}"),
    }
}

/// The parts of a report the collector does not derive from samples.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportExtras {
    /// The `SamplePage.ets:21` prefix rows.
    pub prefix: Vec<PrefixRow>,
    /// Independent workload scenario cells.
    pub workloads: Vec<WorkloadCell>,
    /// The cold phases.
    pub cold: Vec<ColdPhase>,
    /// The memory readings.
    pub memory: MemoryReport,
    /// What the report does and does not claim.
    pub notes: Vec<String>,
    /// What remains for.
    pub deferrals: Vec<String>,
}

impl ReportExtras {
    /// No prefix rows, no cold phases, no memory rows.
    pub fn empty() -> ReportExtras {
        ReportExtras::default()
    }
}

/// The collector that turns observations into a [`Report`].
///
/// The harness records samples through this type; it owns the separation of
/// cold and warm cells, because the caller names a [`Temperature`] and cannot
/// fold a cold run into a warm series without it showing up in
/// [`Report::validate`].
#[derive(Debug, Default)]
pub struct Collector {
    series: BTreeMap<(Capability, Temperature, Clock), Series>,
}

impl Collector {
    /// An empty collector.
    pub fn new() -> Collector {
        Collector::default()
    }

    /// Record one sample.
    pub fn record(
        &mut self,
        capability: Capability,
        temperature: Temperature,
        clock: Clock,
        sample: Sample,
    ) {
        self.series
            .entry((capability, temperature, clock))
            .or_default()
            .push(sample);
    }

    /// The series recorded for one cell.
    pub fn series(
        &self,
        capability: Capability,
        temperature: Temperature,
        clock: Clock,
    ) -> Option<&Series> {
        self.series.get(&(capability, temperature, clock))
    }

    /// Every recorded cell key.
    pub fn keys(&self) -> impl Iterator<Item = &(Capability, Temperature, Clock)> {
        self.series.keys()
    }

    /// Build the report.
    pub fn finish(
        self,
        identity: Identity,
        corpus: Option<CorpusRef>,
        extras: ReportExtras,
    ) -> Report {
        let unfrozen = identity.unfrozen_reasons();
        let mut cells = Vec::with_capacity(self.series.len());
        for ((capability, temperature, clock), series) in self.series {
            let stats = series.summarize();
            let judgement =
                judge_cell(capability, temperature, clock, &stats, &identity, &unfrozen);
            let samples = retention_for(&series, &judgement);
            cells.push(Cell {
                capability,
                temperature,
                clock,
                stats,
                judgement,
                samples,
            });
        }
        let mut capabilities = Vec::with_capacity(Capability::ALL.len());
        for capability in Capability::ALL {
            let cells = cells
                .iter()
                .filter(|cell| cell.capability == capability)
                .count();
            capabilities.push(CapabilityRow {
                capability: capability.name().to_owned(),
                layer: capability.layer().name().to_owned(),
                method: capability.method().map(str::to_owned),
                availability: capability.availability(),
                driven: capability.driven(),
                cells,
                judged_by_interactive_slo: capability.judged_by_interactive_slo(),
            });
        }
        let functional = (!extras.workloads.is_empty()).then(|| {
            summarize_workloads(
                &extras.workloads,
                corpus.as_ref().map_or(0, |corpus| corpus.source_lines),
            )
        });
        let mut report = Report {
            schema: REPORT_SCHEMA.to_owned(),
            version: REPORT_VERSION,
            identity,
            corpus,
            capabilities,
            cells,
            prefix: extras.prefix,
            workloads: extras.workloads,
            functional,
            cold: extras.cold,
            memory: extras.memory,
            notes: extras.notes,
            deferrals: extras.deferrals,
            verdict: Verdict::Incomplete,
            incomplete_reasons: Vec::new(),
            clean: false,
            frozen: false,
        };
        report.frozen = report.identity.is_frozen();
        report.incomplete_reasons = report.incomplete_reasons();
        report.verdict = if report.incomplete_reasons.is_empty() {
            Verdict::Clean
        } else {
            Verdict::Incomplete
        };
        report.clean = report.verdict == Verdict::Clean;
        report
    }
}

/// The verdict for one series, for a consumer that owns its own row (the
/// `SamplePage.ets:21` prefix sequence does).
///
/// Fail-closed order: unfrozen identity, then missing semantic oracle, then the
/// sample floor, then the budget. A row that cannot be judged says why.
pub fn judge_samples(
    capability: Capability,
    temperature: Temperature,
    clock: Clock,
    stats: &Stats,
    identity: &Identity,
) -> Judgement {
    let unfrozen = identity.unfrozen_reasons();
    judge_cell(capability, temperature, clock, stats, identity, &unfrozen)
}

/// The verdict for one cell.
///
/// Fail-closed order: unfrozen identity, then a failed/cancelled answer, then
/// the semantic-oracle coverage, then the contract's judged population, then the
/// sample floor, then the budget. A cell that cannot be judged says why.
///
/// [`Judgement::Unjudged`] means **missing evidence** and makes the report
/// incomplete. [`Judgement::NotJudged`] means the contract deliberately assigns
/// no 80/150 verdict (cold/lifecycle/whole-file/server-clock cells); that is
/// recorded, not missing, and it never hides a failure: the failure and oracle
/// checks run before it.
///
/// The failure check comes **before** the oracle-coverage check because a
/// terminal failed or cancelled sample is not an answer at all: it carries no
/// oracle by design (see [`Sample::terminal`]), so counting it as "unchecked"
/// would turn a cell with a dropped answer into `unjudged` and hide the failure
/// from `Report::is_clean`; the contract is that a failure is never a pass.
fn judge_cell(
    capability: Capability,
    temperature: Temperature,
    clock: Clock,
    stats: &Stats,
    identity: &Identity,
    unfrozen: &[String],
) -> Judgement {
    if !unfrozen.is_empty() {
        return Judgement::Unjudged {
            reason: format!("identity unfrozen: {}", unfrozen.join(", ")),
        };
    }
    if stats.count == 0 {
        return Judgement::Unjudged {
            reason: "no samples".to_owned(),
        };
    }
    if stats.failed > 0 {
        return Judgement::Missed {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
            reason: format!("{} failed samples are not answers", stats.failed),
        };
    }
    if stats.cancelled > 0 {
        // A control capability is the one place where cancellation is the
        // **expected** terminal state: `$/cancelRequest` is supposed to end its
        // request cancelled, so a cancelled sample there is the answer, not a
        // dropped answer. It has no budget, so the contract does not judge it
        // (docs/verification.md#layered-interaction-slo: control cells are
        // reported, never folded into the warm interactive cells).
        if matches!(capability, Capability::Cancel) {
            return Judgement::NotJudged {
                reason: "cancellation is the expected terminal state of a cancel request; the \
                         contract assigns this control no 80/150 verdict"
                    .to_owned(),
            };
        }
        return Judgement::Missed {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
            reason: format!("{} cancelled samples are not answers", stats.cancelled),
        };
    }
    // Only a **dropped** answer (a failure or a cancellation) is excluded from
    // the coverage population: that terminal state carries no oracle by design
    // and was already refused above. A retried sample stays **inside** the
    // population — its latency is still one of the samples the percentile is
    // computed over — so a retried sample without an oracle makes its cell
    // unjudged instead of leaving a met cell that silently contains an
    // unverified answer. Fail-closed: the population may only shrink by what
    // the previous branch already judged.
    let answered = stats.count.saturating_sub(stats.failed + stats.cancelled);
    if stats.oracle_checked == 0 {
        return Judgement::Unjudged {
            reason: "no semantic oracle was recorded; an unverified answer is not a pass"
                .to_owned(),
        };
    }
    if stats.oracle_checked != answered {
        return Judgement::Unjudged {
            reason: format!(
                "{} of {answered} answered samples carry no semantic oracle; a partially checked \
                 cell is not a pass",
                answered.saturating_sub(stats.oracle_checked)
            ),
        };
    }
    if stats.oracle_passed != stats.oracle_checked {
        return Judgement::Missed {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
            reason: format!(
                "semantic oracle failed on {} of {} samples",
                stats.oracle_checked - stats.oracle_passed,
                stats.oracle_checked
            ),
        };
    }
    if !temperature.is_warm() {
        return Judgement::NotJudged {
            reason: format!(
                "temperature {} is a cold phase; it is reported in its own row and is not part of \
                 the warm interactive envelope",
                temperature.name()
            ),
        };
    }
    if !clock.is_slo_clock() {
        return Judgement::NotJudged {
            reason: format!(
                "{} is not the editor end-to-end clock; the SLO is judged there only",
                clock.name()
            ),
        };
    }
    // References and rename are whole-file sweeps: they are not judged by the
    // 80/150 interactive envelope, but the contract gives them their own
    // full-completion budget once it is frozen. Until then the cell is
    // `unjudged` (missing evidence), never a silent pass.
    if matches!(capability, Capability::References | Capability::Rename) {
        let Some(budget) = identity.budgets.references_complete_ms else {
            return Judgement::Unjudged {
                reason: "the full references/rename completion budget is not frozen; the samples \
                         are reported as-is"
                    .to_owned(),
            };
        };
        let max = stats.max_ms.unwrap_or(f64::INFINITY);
        if max >= budget {
            return Judgement::Missed {
                p95_ms: stats.p95_ms,
                p99_ms: stats.p99_ms,
                reason: format!(
                    "{max:.3} ms full-completion max is outside the frozen {budget:.3} ms budget"
                ),
            };
        }
        return Judgement::Met {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
        };
    }
    if !capability.judged_by_interactive_slo() {
        return Judgement::NotJudged {
            reason: format!(
                "{} is {} work; the 80/150 envelope judges interactive requests only and this \
                 capability's separate budget is pending",
                capability.name(),
                capability.layer().name()
            ),
        };
    }
    let floor = identity.repeats.hot_sample_floor();
    if stats.count < floor {
        return Judgement::Unjudged {
            reason: format!(
                "{} samples is below the frozen floor of {floor} ({} rounds × {} requests)",
                stats.count, identity.repeats.hot_rounds, identity.repeats.requests_per_round
            ),
        };
    }
    let p95 = stats.p95_ms.unwrap_or(f64::INFINITY);
    let p99 = stats.p99_ms.unwrap_or(f64::INFINITY);
    if p95 >= identity.budgets.interactive_p95_ms || p99 >= identity.budgets.interactive_p99_ms {
        return Judgement::Missed {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
            reason: format!(
                "P95 {p95:.3} ms / P99 {p99:.3} ms is outside the frozen {:.0} ms / {:.0} ms \
                 envelope",
                identity.budgets.interactive_p95_ms, identity.budgets.interactive_p99_ms
            ),
        };
    }
    Judgement::Met {
        p95_ms: stats.p95_ms,
        p99_ms: stats.p99_ms,
    }
}

/// Judge one cold phase against its budget.
pub fn judge_cold_phase(
    phase: &str,
    stats: &Stats,
    budget_ms: Option<f64>,
    identity: &Identity,
) -> Judgement {
    let unfrozen = identity.unfrozen_reasons();
    if !unfrozen.is_empty() {
        return Judgement::Unjudged {
            reason: format!("identity unfrozen: {}", unfrozen.join(", ")),
        };
    }
    if stats.count == 0 {
        return Judgement::Unjudged {
            reason: "no runs".to_owned(),
        };
    }
    let Some(budget) = budget_ms else {
        return Judgement::Unjudged {
            reason: format!("the {phase} budget is not frozen; the samples are reported as-is"),
        };
    };
    let p95 = stats.p95_ms.unwrap_or(f64::INFINITY);
    if p95 >= budget {
        Judgement::Missed {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
            reason: format!("{phase} P95 {p95:.3} ms is outside the frozen {budget:.3} ms budget"),
        }
    } else {
        Judgement::Met {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frozen_identity() -> Identity {
        Identity {
            release_sha: Some("9cb87332".to_owned()),
            build_identity: Some("release/hapx-0.0.1".to_owned()),
            sdk_config_hash: Some("abc".to_owned()),
            os: Some("macOS 15".to_owned()),
            arch: Some("aarch64".to_owned()),
            memory_bytes: Some(64 * 1024 * 1024 * 1024),
            cpus: Some(10),
            machine: Some("ExampleModel / Example CPU".to_owned()),
            build_profile: Some("release".to_owned()),
            server_build_profile: Some("release".to_owned()),
            reference_machine: true,
            reference_profile: Some(
                "test-profile declared by ci-reviewer at 2026-11-04".to_owned(),
            ),
            power: Some("supply ac; AC attached".to_owned()),
            cpu_concurrency: Some("all 10 logical CPUs".to_owned()),
            editor: Some("not applicable — / (protocol harness)".to_owned()),
            cache_index_mode: Some("default".to_owned()),
            workload_version: Some("1m/abcdef".to_owned()),
            repeats: Repeats::CONTRACT,
            budgets: Budgets {
                first_usable_ms: Some(5_000.0),
                ready_ms: Some(60_000.0),
                references_complete_ms: Some(10_000.0),
                steady_rss_bytes: Some(4_000_000_000),
                peak_rss_bytes: Some(8_000_000_000),
                ..Budgets::CONTRACT
            },
        }
    }

    fn warm_samples(series: &mut Series, count: u64, millis: u64) {
        for _ in 0..count {
            series.push(Sample::answered(millis * 1_000, true));
        }
    }

    /// A report with one hot cell for every driven capability: the shape a
    /// fully measured matrix takes. `samples` is the per-cell sample count.
    fn full_report(mut identity: Identity, samples: u64) -> Report {
        let mut collector = Collector::new();
        for capability in Capability::ALL {
            if !capability.driven().is_driven() {
                continue;
            }
            let mut series = Series::new();
            if capability == Capability::Cancel {
                for _ in 0..samples {
                    series.push(Sample::terminal(Terminal::Cancelled, 1_000));
                }
            } else {
                warm_samples(&mut series, samples, 1);
            }
            for sample in series.samples() {
                collector.record(capability, Temperature::Hot, Clock::EditorEndToEnd, *sample);
            }
        }
        identity.repeats = if samples >= 5_000 {
            Repeats::CONTRACT
        } else {
            Repeats {
                hot_rounds: 1,
                requests_per_round: u32::try_from(samples).unwrap_or(u32::MAX),
                cold_runs: 1,
            }
        };
        collector.finish(identity, None, ReportExtras::empty())
    }

    #[test]
    fn the_percentile_is_nearest_rank_over_the_observed_samples() {
        let sorted = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(nearest_rank(&sorted, 50.0), Some(3.0));
        assert_eq!(nearest_rank(&sorted, 95.0), Some(5.0));
        assert_eq!(nearest_rank(&sorted, 100.0), Some(5.0));
        assert_eq!(nearest_rank(&sorted, 1.0), Some(1.0));
        assert_eq!(nearest_rank(&[], 50.0), None);
        let ten: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(nearest_rank(&ten, 99.0), Some(10.0));
        assert_eq!(nearest_rank(&ten, 50.0), Some(5.0));
    }

    #[test]
    fn a_summary_keeps_the_tail_and_terminal_counts() {
        let mut series = Series::new();
        warm_samples(&mut series, 99, 10);
        series.push(Sample::answered(200_000, true));
        series.push(Sample::terminal(Terminal::Failed, 4_000));
        let stats = series.summarize();
        assert_eq!(stats.count, 101);
        assert_eq!(stats.p50_ms, Some(10.0));
        assert_eq!(stats.p99_ms, Some(10.0));
        assert_eq!(stats.max_ms, Some(200.0));
        assert_eq!(stats.at_or_above_80ms, 1);
        assert_eq!(stats.at_or_above_150ms, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.oracle_checked, 100);
        assert_eq!(stats.oracle_passed, 100);
    }

    #[test]
    fn a_failed_sample_is_counted_but_never_timed() {
        let mut series = Series::new();
        for _ in 0..99 {
            series.push(Sample::answered(10_000, true));
        }
        series.push(Sample::terminal(Terminal::Failed, 0));
        let stats = series.summarize();
        assert_eq!(stats.count, 100);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.p50_ms, Some(10.0));
        assert_eq!(stats.p99_ms, Some(10.0));
        assert_eq!(
            stats.max_ms,
            Some(10.0),
            "a 0 µs failure must not become the minimum or the maximum"
        );
        assert_eq!(stats.at_or_above_80ms, 0);
    }

    /// A failed answer is a missed cell, not an unjudged one: its terminal state
    /// carries no oracle by design, so the oracle-coverage rule must not absorb
    /// it and hide the failure from `Report::is_clean`.
    #[test]
    fn a_failed_answer_is_missed_even_when_every_answer_was_checked() {
        let mut series = Series::new();
        warm_samples(&mut series, 4_999, 10);
        series.push(Sample::terminal(Terminal::Failed, 0));
        let stats = series.summarize();
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.oracle_checked, 4_999);
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        match judgement {
            Judgement::Missed { reason, .. } => {
                assert!(
                    reason.contains("1 failed samples are not answers"),
                    "{reason}"
                );
            }
            other => panic!("a failed answer must be missed, got {other:?}"),
        }
        // The same series with a cancelled sample is a miss as well.
        let mut cancelled = Series::new();
        warm_samples(&mut cancelled, 4_999, 10);
        cancelled.push(Sample::terminal(Terminal::Cancelled, 0));
        let stats = cancelled.summarize();
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        match judgement {
            Judgement::Missed { reason, .. } => {
                assert!(
                    reason.contains("1 cancelled samples are not answers"),
                    "{reason}"
                )
            }
            other => panic!("an answer cell with a cancelled sample must be missed, got {other:?}"),
        }
    }

    /// A retried sample stays in the coverage population: its latency is part
    /// of the series, so without an oracle it must make the cell unjudged rather
    /// than ride along in a met cell.
    #[test]
    fn a_retried_sample_without_an_oracle_makes_the_cell_unjudged() {
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 10);
        series.push(Sample::terminal(Terminal::Retried, 0));
        let stats = series.summarize();
        assert_eq!(stats.count, 5_001);
        assert_eq!(stats.retried, 1);
        assert_eq!(stats.oracle_checked, 5_000);
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        match judgement {
            Judgement::Unjudged { reason } => assert!(
                reason.contains("1 of 5001 answered samples carry no semantic oracle"),
                "{reason}"
            ),
            other => panic!("a retried sample without an oracle must not be met, got {other:?}"),
        }
    }

    /// A control cell's cancellation is its answer, not a dropped answer: with a
    /// frozen identity it is recorded and deliberately not judged (`not_judged`),
    /// never missed and never counted as missing evidence.
    #[test]
    fn a_cancel_control_cell_is_not_judged_not_missed() {
        let mut series = Series::new();
        for _ in 0..5 {
            series.push(Sample::terminal(Terminal::Cancelled, 1_000));
        }
        let stats = series.summarize();
        assert_eq!(stats.cancelled, 5);
        let judgement = judge_samples(
            Capability::Cancel,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        match &judgement {
            Judgement::NotJudged { reason } => {
                assert!(reason.contains("expected terminal state"), "{reason}");
                assert!(reason.contains("no 80/150 verdict"), "{reason}");
            }
            other => panic!("a cancel control cell must be not judged, got {other:?}"),
        }
        assert!(!judgement.is_judged());
        assert!(judgement.is_not_judged());
    }

    /// The report-level consequence: a frozen report whose only non-answered
    /// samples are the cancel control's expected cancellations is still clean,
    /// while the same report with a failed answer is not.
    #[test]
    fn a_frozen_report_with_only_expected_cancellations_is_clean() {
        let mut collector = Collector::new();
        for capability in Capability::ALL {
            if !capability.driven().is_driven() {
                continue;
            }
            let mut series = Series::new();
            if capability == Capability::Cancel {
                for _ in 0..5 {
                    series.push(Sample::terminal(Terminal::Cancelled, 1_000));
                }
            } else {
                warm_samples(&mut series, 5_000, 1);
            }
            for sample in series.samples() {
                collector.record(capability, Temperature::Hot, Clock::EditorEndToEnd, *sample);
            }
        }
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        let cancel = report
            .cells
            .iter()
            .find(|cell| cell.capability == Capability::Cancel)
            .expect("the cancel control is measured");
        assert!(cancel.judgement.is_not_judged(), "{:?}", cancel.judgement);
        assert!(
            report.is_clean(),
            "an expected cancellation is not a dropped answer: {:?}",
            report.incomplete_reasons()
        );
    }

    /// The report-level consequence: a frozen report whose cells are all
    /// measured but one of them contains a failed answer is **not** clean.
    #[test]
    fn a_frozen_report_with_a_failed_answer_is_not_clean() {
        let mut collector = Collector::new();
        for capability in Capability::ALL {
            if !capability.driven().is_driven() {
                continue;
            }
            let mut series = Series::new();
            if capability == Capability::Hover {
                warm_samples(&mut series, 4_999, 1);
                series.push(Sample::terminal(Terminal::Failed, 0));
            } else {
                warm_samples(&mut series, 5_000, 1);
            }
            for sample in series.samples() {
                collector.record(capability, Temperature::Hot, Clock::EditorEndToEnd, *sample);
            }
        }
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        assert!(
            report.validate().is_ok(),
            "a failure is not a self-contradiction: {:?}",
            report.validate()
        );
        let hover = report
            .cells
            .iter()
            .find(|cell| cell.capability == Capability::Hover)
            .expect("hover is measured");
        assert!(
            matches!(hover.judgement, Judgement::Missed { .. }),
            "{:?}",
            hover.judgement
        );
        assert!(
            !report.is_clean(),
            "a report with a failed answer can never be evidence"
        );
    }

    #[test]
    fn the_serialized_aggregates_match_the_computed_verdict() {
        let mut collector = Collector::new();
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 1);
        collector.series.insert(
            (Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd),
            series,
        );
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        assert!(report.frozen);
        assert_eq!(report.frozen, report.identity.is_frozen());
        assert_eq!(report.clean, report.is_clean());
        assert!(
            !report.clean,
            "most capabilities have no cell, so the report is not clean"
        );
        let json = report.json().expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(value["clean"], serde_json::json!(report.clean));
        assert_eq!(value["frozen"], serde_json::json!(report.frozen));
    }

    #[test]
    fn a_prefix_row_is_judged_by_the_shared_rule() {
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 1);
        let verdict = judge_samples(
            Capability::CompletionScope,
            Temperature::EditAfter,
            Clock::EditorEndToEnd,
            &series.summarize(),
            &frozen_identity(),
        );
        assert!(verdict.is_met(), "{verdict:?}");
        let short = {
            let mut series = Series::new();
            warm_samples(&mut series, 10, 1);
            judge_samples(
                Capability::CompletionScope,
                Temperature::EditAfter,
                Clock::EditorEndToEnd,
                &series.summarize(),
                &frozen_identity(),
            )
        };
        match short {
            Judgement::Unjudged { reason } => assert!(reason.contains("floor of 5000")),
            other => panic!("expected the sample floor to refuse a 10-sample row, got {other:?}"),
        }
    }

    #[test]
    fn cold_samples_never_enter_the_warm_cells() {
        let mut collector = Collector::new();
        warm_samples(
            collector
                .series
                .entry((Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd))
                .or_default(),
            5_000,
            5,
        );
        collector.record(
            Capability::Hover,
            Temperature::ColdStart,
            Clock::EditorEndToEnd,
            Sample::answered(900_000, true),
        );
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        assert_eq!(
            report.warm_cells().count(),
            1,
            "the cold series is its own cell"
        );
        let hot = report.warm_cells().next().expect("one warm cell");
        assert_eq!(hot.temperature, Temperature::Hot);
        assert_eq!(hot.stats.count, 5_000, "cold samples are not folded in");
        let cold = report
            .cells
            .iter()
            .find(|cell| cell.temperature.is_cold())
            .expect("the cold cell is retained");
        assert!(
            !cold.judgement.is_judged(),
            "cold is reported, not judged warm"
        );
        assert!(report.validate().is_ok());
    }

    #[test]
    fn an_unfrozen_identity_makes_every_cell_unjudged() {
        let mut collector = Collector::new();
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 5);
        collector.series.insert(
            (Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd),
            series,
        );
        let mut identity = frozen_identity();
        identity.reference_machine = false;
        let report = collector.finish(identity, None, ReportExtras::empty());
        let cell = &report.cells[0];
        match &cell.judgement {
            Judgement::Unjudged { reason } => {
                assert!(reason.contains("reference_machine"), "{reason}");
            }
            other => panic!("expected unjudged, got {other:?}"),
        }
        assert!(!report.is_clean());
    }

    #[test]
    fn a_frozen_warm_cell_is_met_or_missed_by_its_budget() {
        for (millis, should_meet) in [(5u64, true), (81, false)] {
            let mut collector = Collector::new();
            let mut series = Series::new();
            warm_samples(&mut series, 5_000, millis);
            collector.series.insert(
                (Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd),
                series,
            );
            let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
            assert_eq!(report.cells[0].judgement.is_met(), should_meet);
        }
    }

    #[test]
    fn a_cell_without_an_oracle_is_not_a_pass() {
        let mut collector = Collector::new();
        let series = collector
            .series
            .entry((Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd))
            .or_default();
        for _ in 0..5_000 {
            series.push(Sample::terminal(Terminal::Answered, 1_000));
        }
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        match &report.cells[0].judgement {
            Judgement::Unjudged { reason } => assert!(reason.contains("semantic oracle")),
            other => panic!("expected unjudged, got {other:?}"),
        }
    }

    #[test]
    fn a_short_series_is_unjudged_even_when_it_is_fast() {
        let mut collector = Collector::new();
        let mut series = Series::new();
        warm_samples(&mut series, 4_999, 1);
        collector.series.insert(
            (Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd),
            series,
        );
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        match &report.cells[0].judgement {
            Judgement::Unjudged { reason } => assert!(reason.contains("floor of 5000")),
            other => panic!("expected unjudged, got {other:?}"),
        }
    }

    #[test]
    fn whole_file_work_uses_its_own_completion_budget() {
        let mut identity = frozen_identity();
        identity.budgets.references_complete_ms = None;
        let mut collector = Collector::new();
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 1);
        collector.series.insert(
            (
                Capability::References,
                Temperature::Hot,
                Clock::EditorEndToEnd,
            ),
            series,
        );
        let report = collector.finish(identity, None, ReportExtras::empty());
        match &report.cells[0].judgement {
            Judgement::Unjudged { reason } => {
                assert!(
                    reason.contains("completion budget is not frozen"),
                    "{reason}"
                )
            }
            other => panic!("expected unjudged while the budget is pending, got {other:?}"),
        }

        // Once frozen, the whole-file cell is judged against its own ceiling,
        // never against the 80/150 interactive envelope.
        for (millis, should_meet) in [(1u64, true), (20_000, false)] {
            let mut collector = Collector::new();
            let mut series = Series::new();
            warm_samples(&mut series, 5_000, millis);
            collector.series.insert(
                (
                    Capability::References,
                    Temperature::Hot,
                    Clock::EditorEndToEnd,
                ),
                series,
            );
            let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
            assert_eq!(report.cells[0].judgement.is_met(), should_meet);
        }
    }

    #[test]
    fn the_denominator_names_every_capability_and_maps_formatting() {
        let report = Collector::new().finish(frozen_identity(), None, ReportExtras::empty());
        assert_eq!(report.capabilities.len(), Capability::ALL.len());
        let formatting = report
            .capabilities
            .iter()
            .find(|row| row.capability == "formatting")
            .expect("formatting is in the denominator");
        // The server serves formatting (, protocol coverage doc); what is
        // missing is the SLO harness's probe, which the row states separately as
        // `driven` with as the owning fmt issue.
        assert_eq!(formatting.availability, Availability::Served);
        assert!(!formatting.driven.is_driven());
        match &formatting.driven {
            Driven::Undriven { owner_issue, .. } => assert_eq!(*owner_issue, Some(149)),
            other => panic!("expected undriven, got {other:?}"),
        }
        assert!(report.validate().is_ok(), "{:?}", report.validate());
    }

    /// A cell whose samples were not all evaluated by a semantic oracle is not
    /// a pass: the unchecked samples make the cell unjudged, so a report cannot
    /// claim an answer was verified when only part of it was.
    #[test]
    fn a_partially_checked_cell_is_not_a_pass() {
        let mut series = Series::new();
        series.push(Sample::answered(1_000, true));
        series.push(Sample::answered_with_oracle(1_000, None));
        let stats = series.summarize();
        assert_eq!(stats.oracle_checked, 1);
        assert_eq!(stats.count, 2);
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        match judgement {
            Judgement::Unjudged { reason } => {
                assert!(
                    reason.contains("1 of 2 answered samples carry no semantic oracle"),
                    "{reason}"
                )
            }
            other => panic!("a partially checked cell must be unjudged, got {other:?}"),
        }
    }

    /// No oracle at all is the same rule: unjudged, never met. This is the shape
    /// the debug trace's server-clock cells take for an anchor that measures
    /// nothing (an unmeasurable candidate oracle).
    #[test]
    fn a_cell_with_no_check_at_all_is_never_met() {
        let mut series = Series::new();
        for _ in 0..5 {
            series.push(Sample::answered_with_oracle(1_000, None));
        }
        let stats = series.summarize();
        assert_eq!(stats.oracle_checked, 0);
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        assert!(
            matches!(judgement, Judgement::Unjudged { .. }),
            "{judgement:?}"
        );
    }

    /// The report's coverage rule is `driven`, not `availability`: today every
    /// capability is served while formatting is not driven, so a report that
    /// measured every driven row is clean even though the served-but-undriven
    /// row has no cell. Dropping one driven row's cell makes it not-clean.
    #[test]
    fn the_coverage_rule_follows_the_driven_matrix() {
        let mut collector = Collector::new();
        for capability in Capability::ALL {
            if !capability.driven().is_driven() {
                continue;
            }
            let mut series = Series::new();
            warm_samples(&mut series, 5_000, 1);
            for sample in series.samples() {
                collector.record(capability, Temperature::Hot, Clock::EditorEndToEnd, *sample);
            }
        }
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        let formatting = report
            .capabilities
            .iter()
            .find(|row| row.capability == "formatting")
            .expect("formatting stays in the denominator");
        assert_eq!(formatting.cells, 0, "the undriven row carries no cell");
        assert!(
            report.is_clean(),
            "a report that measured every driven row is clean; the undriven row is not a zero: {:?}",
            report.incomplete_reasons()
        );

        let mut missing = Collector::new();
        let mut dropped = false;
        for capability in Capability::ALL {
            if !capability.driven().is_driven() {
                continue;
            }
            if !dropped && capability == Capability::Hover {
                dropped = true;
                continue;
            }
            let mut series = Series::new();
            warm_samples(&mut series, 5_000, 1);
            for sample in series.samples() {
                missing.record(capability, Temperature::Hot, Clock::EditorEndToEnd, *sample);
            }
        }
        let report = missing.finish(frozen_identity(), None, ReportExtras::empty());
        assert!(
            !report.is_clean(),
            "a driven row without a cell is not evidence"
        );
    }

    /// The driven matrix is the second half of the denominator contract: every
    /// capability is either driven by the harness or names the issue that owns
    /// its missing measurement, and an undriven capability stays in the
    /// denominator with that issue instead of being dropped.
    #[test]
    fn the_driven_matrix_keeps_every_capability_and_names_its_owner() {
        assert_eq!(Capability::ALL.len(), 27);
        let undriven: Vec<Capability> = Capability::ALL
            .into_iter()
            .filter(|capability| !capability.driven().is_driven())
            .collect();
        assert_eq!(undriven, vec![Capability::Formatting], "the undriven row");
        match Capability::Formatting.driven() {
            Driven::Undriven {
                reason,
                owner_issue,
            } => {
                assert_eq!(owner_issue, Some(149));
                assert!(reason.contains("formatting"), "{reason}");
            }
            other => panic!("expected undriven, got {other:?}"),
        }
        for capability in Capability::ALL {
            // Availability and driven are independent facts: every capability is
            // served today, while the harness drives all but formatting.
            assert_eq!(capability.availability(), Availability::Served);
            if let Driven::Undriven {
                owner_issue,
                reason,
            } = capability.driven()
            {
                assert!(!reason.is_empty(), "{} has no reason", capability.name());
                assert!(
                    owner_issue.is_some(),
                    "{} is undriven without an owning issue",
                    capability.name()
                );
                // Undriven rows are never silently deleted from the list.
                assert!(
                    Capability::ALL.contains(&capability),
                    "{} left the denominator",
                    capability.name()
                );
            }
        }
        assert_eq!(Driven::Driven.name(), "driven");
        assert_eq!(
            Driven::Undriven {
                reason: String::new(),
                owner_issue: None
            }
            .name(),
            "undriven"
        );
    }

    #[test]
    fn a_duplicated_cell_or_a_cold_cell_in_the_matrix_is_refused() {
        let mut collector = Collector::new();
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 1);
        collector.series.insert(
            (Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd),
            series,
        );
        let mut report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        let duplicate = report.cells[0].clone();
        report.cells.push(duplicate);
        assert!(
            report
                .validate()
                .expect_err("duplicate cell")
                .iter()
                .any(|problem| problem.contains("appears 2 times"))
        );
        report.cells.pop();
        report.cells[0].temperature = Temperature::ColdStart;
        assert!(
            report
                .validate()
                .expect_err("cold verdict")
                .iter()
                .any(|problem| problem.contains("cold cell"))
        );
    }

    #[test]
    fn the_json_round_trips() {
        let mut collector = Collector::new();
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 3);
        collector.series.insert(
            (Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd),
            series,
        );
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        let json = report.json().expect("serialize");
        let back: Report = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, report);
        assert!(back.to_markdown().contains("## Warm cells"));
    }

    /// The explicit `incomplete` encoding: pending budgets, a short repetition
    /// and an unjudged cell each name themselves instead of being skipped.
    #[test]
    fn a_report_is_incomplete_when_budgets_are_pending() {
        let mut identity = frozen_identity();
        identity.budgets.references_complete_ms = None;
        let report = full_report(identity, 5_000);
        assert_eq!(report.verdict, Verdict::Incomplete);
        assert!(!report.clean);
        assert!(
            report
                .incomplete_reasons
                .iter()
                .any(|reason| reason.contains("budgets not frozen")
                    && reason.contains("references_complete_ms")),
            "{:?}",
            report.incomplete_reasons
        );
        assert!(!report.is_clean());
    }

    #[test]
    fn a_report_is_incomplete_when_the_repetition_is_below_the_contract() {
        let report = full_report(frozen_identity(), 5);
        assert_eq!(report.verdict, Verdict::Incomplete);
        assert!(
            report
                .incomplete_reasons
                .iter()
                .any(|reason| reason.contains("warm repetition 1×5 is below the contract 5×1000")),
            "{:?}",
            report.incomplete_reasons
        );
        assert!(
            report
                .incomplete_reasons
                .iter()
                .any(|reason| reason.contains("1 cold run(s) is below the contract 20")),
            "{:?}",
            report.incomplete_reasons
        );
    }

    #[test]
    fn a_report_is_incomplete_when_a_cell_is_unjudged() {
        let mut collector = Collector::new();
        for capability in Capability::ALL {
            if !capability.driven().is_driven() {
                continue;
            }
            let mut series = Series::new();
            if capability == Capability::Hover {
                // No oracle: the answer is not verified, so the cell is unjudged.
                for _ in 0..5_000 {
                    series.push(Sample::terminal(Terminal::Answered, 1_000));
                }
            } else if capability == Capability::Cancel {
                for _ in 0..5 {
                    series.push(Sample::terminal(Terminal::Cancelled, 1_000));
                }
            } else {
                warm_samples(&mut series, 5_000, 1);
            }
            for sample in series.samples() {
                collector.record(capability, Temperature::Hot, Clock::EditorEndToEnd, *sample);
            }
        }
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        assert_eq!(report.verdict, Verdict::Incomplete);
        assert!(
            report.incomplete_reasons.iter().any(|reason| {
                reason.contains("cell hover/hot/editor_end_to_end is unjudged")
                    && reason.contains("semantic oracle")
            }),
            "{:?}",
            report.incomplete_reasons
        );
        assert!(!report.clean);
    }

    /// A deliberate `not_judged` cell is not missing evidence, but it must not
    /// absorb a real failure: the failure check runs first.
    #[test]
    fn a_failure_in_a_control_cell_is_still_a_miss() {
        let mut series = Series::new();
        for _ in 0..4 {
            series.push(Sample::terminal(Terminal::Cancelled, 1_000));
        }
        series.push(Sample::terminal(Terminal::Failed, 0));
        let stats = series.summarize();
        let judgement = judge_samples(
            Capability::Cancel,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        assert!(
            matches!(judgement, Judgement::Missed { .. }),
            "{judgement:?}"
        );
    }

    #[test]
    fn the_threshold_samples_are_retained_with_their_ordinals() {
        let mut series = Series::new();
        warm_samples(&mut series, 4_999, 1);
        series.push(Sample::answered(200_000, true));
        let stats = series.summarize();
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        // The 1-in-5000 tail is above the 99th percentile, so the cell still
        // meets the envelope — and still retains the sample that a reader would
        // otherwise have to take on trust.
        assert!(judgement.is_met(), "{judgement:?}");
        let retention = retention_for(&series, &judgement).expect("a slow tail is retained");
        assert_eq!(retention.threshold_ms, INTERACTIVE_P95_MS);
        assert_eq!(retention.matched, 1);
        assert_eq!(retention.retained, 1);
        assert!(!retention.truncated);
        assert_eq!(retention.reasons, vec!["at_or_above_80ms"]);
        assert_eq!(retention.samples[0].index, 4_999);
        assert_eq!(retention.samples[0].micros, 200_000);
    }

    #[test]
    fn failed_cancelled_and_oracle_failed_samples_are_retained() {
        let mut series = Series::new();
        series.push(Sample::terminal(Terminal::Failed, 0));
        series.push(Sample::terminal(Terminal::Cancelled, 1_000));
        series.push(Sample::answered(1_000, false));
        let stats = series.summarize();
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        let retention = retention_for(&series, &judgement).expect("dropped answers are retained");
        assert_eq!(retention.matched, 3);
        assert_eq!(
            retention.reasons,
            vec!["cancelled", "failed", "oracle_failed", "verdict_missed"]
        );
        assert_eq!(
            retention
                .samples
                .iter()
                .map(|sample| sample.index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn a_clean_cell_retains_nothing() {
        let mut series = Series::new();
        warm_samples(&mut series, 5_000, 1);
        let stats = series.summarize();
        let judgement = judge_samples(
            Capability::Hover,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            &stats,
            &frozen_identity(),
        );
        assert!(judgement.is_met(), "{judgement:?}");
        assert_eq!(retention_for(&series, &judgement), None);
    }

    #[test]
    fn the_retention_cap_keeps_the_slowest_samples_and_says_it_truncated() {
        let mut series = Series::new();
        for step in 0..1_000u64 {
            // Every sample is over the threshold; later ones are slower.
            series.push(Sample::answered(80_000 + step, true));
        }
        let stats = series.summarize();
        let judgement = Judgement::Missed {
            p95_ms: stats.p95_ms,
            p99_ms: stats.p99_ms,
            reason: "synthetic".to_owned(),
        };
        let retention = retention_for(&series, &judgement).expect("a missed cell is retained");
        assert_eq!(retention.matched, 1_000);
        assert_eq!(retention.retained, MAX_RETAINED_SAMPLES);
        assert!(retention.truncated);
        // The 256 slowest are indices 744..=999, returned in recording order.
        assert_eq!(retention.samples.first().expect("kept").index, 744);
        assert_eq!(retention.samples.last().expect("kept").index, 999);
        assert_eq!(retention.samples.last().expect("kept").micros, 80_999);
    }

    #[test]
    fn a_retained_cell_serializes_its_samples_and_the_verdict_round_trips() {
        let mut collector = Collector::new();
        let mut series = Series::new();
        warm_samples(&mut series, 4_999, 1);
        series.push(Sample::answered(200_000, true));
        collector.series.insert(
            (Capability::Hover, Temperature::Hot, Clock::EditorEndToEnd),
            series,
        );
        let report = collector.finish(frozen_identity(), None, ReportExtras::empty());
        let cell = &report.cells[0];
        let retention = cell.samples.as_ref().expect("the tail is retained");
        assert_eq!(retention.retained, 1);
        let value: serde_json::Value =
            serde_json::from_str(&report.json().expect("serialize")).expect("parse");
        let samples = value["cells"][0]["samples"]["samples"]
            .as_array()
            .expect("the retained samples are in the document");
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0]["index"], serde_json::json!(4_999));
        assert_eq!(samples[0]["micros"], serde_json::json!(200_000));
        assert_eq!(value["verdict"], serde_json::json!("incomplete"));
        assert_eq!(value["clean"], serde_json::json!(false));
        assert!(
            value["incomplete_reasons"]
                .as_array()
                .is_some_and(|reasons| !reasons.is_empty())
        );
        let markdown = report.to_markdown();
        assert!(markdown.contains("Retained audit samples for hover/hot/editor_end_to_end"));
        assert!(markdown.contains("verdict: **incomplete**"), "{markdown}");
    }
    fn scenario_row(name: &str) -> WorkloadCell {
        let mut series = Series::new();
        series.push(Sample::answered(100, true));
        WorkloadCell {
            scenario: name.to_owned(),
            clock: Clock::EditorEndToEnd,
            expected_requests: 1,
            samples: series.samples().to_vec(),
            stats: series.summarize(),
            judgement: Judgement::NotJudged {
                reason: "functional scenario: no frozen latency budget".to_owned(),
            },
            output_hashes: vec![Some("answer".to_owned())],
            cold_oracle_hashes: Vec::new(),
            runtime_snapshots: Vec::new(),
            versions: vec![1],
            input_hashes: vec!["input".to_owned()],
            generations: Vec::new(),
            cleaned_up: true,
            unavailable: vec!["server clocks unavailable".to_owned()],
        }
    }

    #[test]
    fn workload_denominator_attempts_and_unknown_clocks_are_validated() {
        let mut report = full_report(frozen_identity(), 5000);
        report.workloads = WORKLOAD_SCENARIOS.into_iter().map(scenario_row).collect();
        report.functional = Some(summarize_workloads(&report.workloads, 0));
        assert!(report.validate().is_ok());
        let markdown = report.to_markdown();
        let section = markdown
            .split("\n## ")
            .find(|section| section.starts_with("Independent functional workloads"))
            .expect("workload report section");
        assert!(section.contains("Unavailable evidence (unjudged, never a pass)"));
        let table: Vec<usize> = section
            .lines()
            .enumerate()
            .filter(|(_, line)| line.starts_with('|'))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(table.len(), WORKLOAD_SCENARIOS.len() + 2);
        assert!(
            table.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "unavailable evidence must not split the workload table: {section}"
        );
        report.workloads[0].expected_requests = 2;
        assert!(
            !report.is_clean(),
            "undriven planned attempt is missing evidence"
        );
        report.workloads[0].stats.failed = 1;
        assert!(
            report.validate().is_err(),
            "fabricated counters contradict raw attempts"
        );
        report.workloads[0] = scenario_row(WORKLOAD_SCENARIOS[0]);
        report.workloads[0].clock = Clock::ServerCompute;
        assert!(
            report.validate().is_err(),
            "a client clock cannot be relabelled server compute"
        );
        report.workloads.pop();
        assert!(report.validate().is_err());
    }
    #[test]
    fn functional_summary_does_not_require_frozen_slo_budgets_or_reference_identity() {
        let rows: Vec<_> = WORKLOAD_SCENARIOS.into_iter().map(scenario_row).collect();
        let summary = summarize_workloads(&rows, 1_000_000);
        assert!(summary.passed);
        assert_eq!(summary.applicable, 7);
        assert_eq!(summary.skipped, ["ten_million_functional_oracle"]);
        let mut identity = frozen_identity();
        identity.reference_machine = false;
        identity.budgets = Budgets::CONTRACT;
        let report = Collector::new().finish(
            identity,
            None,
            ReportExtras {
                workloads: rows.clone(),
                ..ReportExtras::empty()
            },
        );
        assert!(report.functional.as_ref().unwrap().passed);
        assert!(!report.is_clean());
        let mut fabricated = rows.clone();
        fabricated[0].stats.failed = 1;
        assert!(!summarize_workloads(&fabricated, 10_000_000).passed);
        let mut failed = rows;
        failed[0].cleaned_up = false;
        assert!(!summarize_workloads(&failed, 10_000_000).passed);
    }
}
