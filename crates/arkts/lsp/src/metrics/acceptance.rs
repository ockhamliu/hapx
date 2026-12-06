//! The cross-slice acceptance contract.
//!
//! This module is the **frozen** half of the acceptance contract: the unified workload
//! manifest, the product envelope, the layer budgets and the arithmetic that
//! turns a measurement into a verdict. It is pure data plus pure functions — no
//! IO, no session, no clock — so the deterministic default tests can pin every
//! number without running anything, and the opt-in report can be judged by the
//! same code that the tests judge.
//!
//! # Frozen before implementation
//!
//! The product numbers here are the frozen envelope, recorded at
//! [`FROZEN_AT_COMMIT`] on [`FROZEN_ON`] **before** the acceptance harness was
//! written, and they do not move after a result: a run that misses one reports
//! the miss (see [`Verdict::met`]) and the envelope in
//! `docs/verification.md#cross-slice-acceptance` changes only by an explicit,
//! reviewed edit to this module *and* that document, pinned by
//! `the_frozen_envelope_is_the_documented_one`. That is the issue's "不事后移动
//! 目标" rule expressed as code.
//!
//! # What is derived and what is chosen
//!
//! Nothing here copies a production constant by hand:
//!
//! * the queue budgets are the production `PoolBudget`'s own arithmetic, and
//!   `crates/hapx/tests/cross_slice_acceptance.rs` re-derives them from
//!   [`PoolBudget::for_workers`](crate::server::pool::PoolBudget::for_workers)
//!   for every compared worker count, so a production change reddens the pin
//!   instead of silently disagreeing with the manifest;
//! * [`CacheProfile::parse_cache_bytes`] is `None` for the production default,
//!   and the harness resolves it through
//!   [`DEFAULT_PARSE_CACHE_BYTES`](crate::analysis::query::DEFAULT_PARSE_CACHE_BYTES);
//! * the small profile's size is this contract's own choice, named
//!   [`SMALL_CACHE_BYTES`], and is deliberately not a second spelling of the
//!   default.
//!
//! # Availability, never a zero
//!
//! A scenario a run did not exercise, a latency series a build cannot provide
//! (a release build has no per-stage trace recorder) and a metric a platform
//! refuses are all `None`/`Unavailable` with a reason string. A verdict with no
//! measurement is [`Verdict::met`] `None`, never `false` and never `true`.
//!
//! A target whose comparison datum was never frozen is declared in
//! [`unjudgeable_targets`]: it is `unavailable` in **every** run, with the
//! target's own reason, so a run that happens to measure its scenario cannot
//! turn it into a verdict. That is the difference between "this run did not
//! look" and "there is nothing to look at".

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::metrics::overhead::{Environment, Latency};
use crate::metrics::report::workload_hash;

/// The manifest/record shape's version.
pub const ACCEPTANCE_SCHEMA_VERSION: u32 = 1;

/// The report name every record carries.
pub const ACCEPTANCE_REPORT: &str = "cross_slice_acceptance";

/// The file the opt-in harness writes the record to.
pub const ACCEPTANCE_FILE: &str = "acceptance.json";

/// The day the envelope below was frozen, before the harness was written.
pub const FROZEN_ON: &str = "2026-10-18";

/// The commit the envelope was frozen at: this branch's `origin/main` base.
///
/// The numbers come from the proposed envelope, frozen *before* implementation;
/// recording the base commit is what makes "before" checkable rather than
/// asserted.
pub const FROZEN_AT_COMMIT: &str = "afc91494d9a7638dec9fe538894179981c63c845";

/// The `small` cache profile's byte budget: this contract's own choice.
///
/// One MiB is small enough that the shared synthetic corpus cannot hold its
/// whole parse set (so the eviction path runs) and large enough that a session
/// makes progress, which is what makes it a *budget* comparison rather than a
/// cache-off run with extra steps.
pub const SMALL_CACHE_BYTES: u64 = 1024 * 1024;

/// The worker counts whose budgets are compared.
pub const WORKERS_COMPARED: &[usize] = &[1, 2, 4, 8];

/// One product statistic a target judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Statistic {
    /// The 95th percentile of one request's end-to-end wall time.
    P95LatencyMs,
    /// The 99th percentile of one request's end-to-end wall time.
    P99LatencyMs,
    /// The reduction of a peak live-owned-heap reading against a frozen
    /// baseline, in whole percent (higher is better).
    PeakLiveHeapReductionPercent,
    /// Export-catalog builds caused by one request (lower is better; the
    /// completion contract's deterministic work budget).
    CatalogBuilds,
}

impl Statistic {
    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Statistic::P95LatencyMs => "p95_latency_ms",
            Statistic::P99LatencyMs => "p99_latency_ms",
            Statistic::PeakLiveHeapReductionPercent => "peak_live_heap_reduction_percent",
            Statistic::CatalogBuilds => "catalog_builds",
        }
    }

    /// Whether a higher reading is better.
    pub const fn higher_is_better(self) -> bool {
        matches!(self, Statistic::PeakLiveHeapReductionPercent)
    }
}

/// The unit a target's threshold is expressed in.
///
/// Distinct from [`crate::metrics::Unit`](crate::metrics::Unit), which names a
/// metric envelope's unit (`count`/`bytes`): a product target's threshold is a
/// latency or a percentage, never a metric reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetUnit {
    /// Milliseconds.
    Milliseconds,
    /// Whole percent.
    Percent,
    /// A count of operations.
    Count,
}

/// One frozen product target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// The stable id every verdict and every report row quotes.
    pub id: String,
    /// The scenario the target judges.
    pub scenario: Scenario,
    /// The statistic compared against `threshold`.
    pub statistic: Statistic,
    /// The value the statistic must reach (milliseconds, or percent).
    pub threshold: u64,
    /// What the threshold is expressed in.
    pub unit: TargetUnit,
    /// The envelope's own words, so a report can quote the promise.
    pub description: String,
}

impl Target {
    /// A target with an owned description.
    fn new(
        id: &'static str,
        scenario: Scenario,
        statistic: Statistic,
        threshold: u64,
        unit: TargetUnit,
        description: &'static str,
    ) -> Target {
        Target {
            id: id.to_owned(),
            scenario,
            statistic,
            threshold,
            unit,
            description: description.to_owned(),
        }
    }
}

/// The scenario classes the scheduling contract distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioClass {
    /// Anything the cursor waits for.
    Interactive,
    /// Diagnostics, index refreshes and other whole-project work.
    Background,
    /// Cancellation and shutdown control messages.
    Control,
    /// Object creation/release churn and old-snapshot holds.
    Lifecycle,
    /// Cold, warm and corrupt persistent generations.
    Storage,
}

/// One frozen workload scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    /// Definition on an anchor inside the opened file.
    WarmDefinition,
    /// Hover on the same anchor.
    WarmHover,
    /// Definition across a module boundary of the same project.
    WarmCrossFileNavigation,
    /// Definition into an SDK declaration.
    WarmSdkNavigation,
    /// Definition/hover on an ArkUI attribute chain.
    WarmArkUiAttributeNavigation,
    /// Scope/member/keyword completion in an open document.
    WarmCompletion,
    /// Relative-path completion in an import specifier (the issue's
    /// `SamplePage.ets`/`CodePage.ets` case class).
    WarmPathCompletion,
    /// Auto-import completion for a name that resolves through the project.
    WarmAutoImport,
    /// An interactive request while a background scan saturates the pool.
    BackgroundSaturatedInteractive,
    /// A cancel storm: every other interactive request is cancelled as it
    /// arrives, and each still has exactly one terminal state.
    CancelStorm,
    /// Cancellation and shutdown control messages under the same load.
    CancelAndShutdownControl,
    /// Repeated open/edit/close with a held snapshot, then its release.
    LifecycleChurn,
    /// The first request of a session whose generation cache is empty.
    PersistentGenerationCold,
    /// The same request with a warm generation cache.
    PersistentGenerationWarm,
    /// A truncated/corrupted generation: preparation degrades, answers do not
    /// change.
    PersistentGenerationCorrupt,
    /// The first request after `initialize` on a fresh session.
    ColdStartup,
}

impl Scenario {
    /// Every scenario, in report order.
    pub const ALL: &'static [Scenario] = &[
        Scenario::WarmDefinition,
        Scenario::WarmHover,
        Scenario::WarmCrossFileNavigation,
        Scenario::WarmSdkNavigation,
        Scenario::WarmArkUiAttributeNavigation,
        Scenario::WarmCompletion,
        Scenario::WarmPathCompletion,
        Scenario::WarmAutoImport,
        Scenario::BackgroundSaturatedInteractive,
        Scenario::CancelStorm,
        Scenario::CancelAndShutdownControl,
        Scenario::LifecycleChurn,
        Scenario::PersistentGenerationCold,
        Scenario::PersistentGenerationWarm,
        Scenario::PersistentGenerationCorrupt,
        Scenario::ColdStartup,
    ];

    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Scenario::WarmDefinition => "warm_definition",
            Scenario::WarmHover => "warm_hover",
            Scenario::WarmCrossFileNavigation => "warm_cross_file_navigation",
            Scenario::WarmSdkNavigation => "warm_sdk_navigation",
            Scenario::WarmArkUiAttributeNavigation => "warm_arkui_attribute_navigation",
            Scenario::WarmCompletion => "warm_completion",
            Scenario::WarmPathCompletion => "warm_path_completion",
            Scenario::WarmAutoImport => "warm_auto_import",
            Scenario::BackgroundSaturatedInteractive => "background_saturated_interactive",
            Scenario::CancelStorm => "cancel_storm",
            Scenario::CancelAndShutdownControl => "cancel_and_shutdown_control",
            Scenario::LifecycleChurn => "lifecycle_churn",
            Scenario::PersistentGenerationCold => "persistent_generation_cold",
            Scenario::PersistentGenerationWarm => "persistent_generation_warm",
            Scenario::PersistentGenerationCorrupt => "persistent_generation_corrupt",
            Scenario::ColdStartup => "cold_startup",
        }
    }

    /// The class the scenario belongs to.
    pub const fn class(self) -> ScenarioClass {
        match self {
            Scenario::WarmDefinition
            | Scenario::WarmHover
            | Scenario::WarmCrossFileNavigation
            | Scenario::WarmSdkNavigation
            | Scenario::WarmArkUiAttributeNavigation
            | Scenario::WarmCompletion
            | Scenario::WarmPathCompletion
            | Scenario::WarmAutoImport
            | Scenario::BackgroundSaturatedInteractive => ScenarioClass::Interactive,
            Scenario::CancelStorm | Scenario::CancelAndShutdownControl => ScenarioClass::Control,
            Scenario::LifecycleChurn => ScenarioClass::Lifecycle,
            Scenario::PersistentGenerationCold
            | Scenario::PersistentGenerationWarm
            | Scenario::PersistentGenerationCorrupt
            | Scenario::ColdStartup => ScenarioClass::Storage,
        }
    }

    /// Whether the scenario is part of the steady-state timed matrix.
    ///
    /// A cold start and a cold generation cache are timed **separately** and
    /// never mixed into the warm percentiles the envelope judges: the issue's
    /// own rule.
    pub const fn is_warm_timed(self) -> bool {
        !matches!(
            self,
            Scenario::ColdStartup
                | Scenario::PersistentGenerationCold
                | Scenario::PersistentGenerationCorrupt
                | Scenario::LifecycleChurn
        )
    }
}

/// The repetition every timed scenario runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatPolicy {
    /// Measured rounds per (scenario, profile, mode) cell.
    pub rounds: u32,
    /// Requests per measured round; every one of them is timed individually.
    pub requests_per_round: u32,
    /// Requests run and discarded before the first measured round.
    pub warmup_requests: u32,
    /// Whether the cold start is reported on its own instead of inside a warm
    /// series.
    pub cold_start_separate: bool,
}

/// One cache profile the budget comparison covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheProfile {
    /// The stable id (`none`, `small`, `default`).
    pub id: String,
    /// The parse-cache byte budget, or `None` for the production default.
    pub parse_cache_bytes: Option<u64>,
    /// The semantic-cache byte budget, or `None` for the production default.
    pub semantic_cache_bytes: Option<u64>,
    /// Why the profile exists.
    pub description: String,
}

impl CacheProfile {
    /// The three profiles, in comparison order.
    pub fn frozen() -> Vec<CacheProfile> {
        vec![
            CacheProfile {
                id: "none".to_owned(),
                parse_cache_bytes: Some(0),
                semantic_cache_bytes: Some(0),
                description: "every cache answers nothing: the semantic reference the other \
                              profiles must equal"
                    .to_owned(),
            },
            CacheProfile {
                id: "small".to_owned(),
                parse_cache_bytes: Some(SMALL_CACHE_BYTES),
                semantic_cache_bytes: Some(SMALL_CACHE_BYTES),
                description: "small enough that the corpus evicts, so the eviction path runs \
                              while the answers must not move"
                    .to_owned(),
            },
            CacheProfile {
                id: "default".to_owned(),
                parse_cache_bytes: None,
                semantic_cache_bytes: None,
                description: "the production default budgets, resolved by the harness from \
                              DEFAULT_PARSE_CACHE_BYTES"
                    .to_owned(),
            },
        ]
    }
}

/// The layer budgets the structural gate asserts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerBudgets {
    /// The worker counts compared; every one of them is `≤ available
    /// parallelism` by the harness's own refusal.
    pub workers_compared: Vec<usize>,
    /// `(workers, interactive queue slots)` for each compared worker count.
    pub interactive_slots: Vec<SlotBudget>,
    /// `(workers, background queue slots)` for each compared worker count.
    pub background_slots: Vec<SlotBudget>,
    /// Interactive pickups between two background pickups.
    pub background_quota: usize,
    /// The cache profiles the budget comparison covers.
    pub profiles: Vec<CacheProfile>,
}

/// One `(workers, slots)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotBudget {
    /// The worker count.
    pub workers: usize,
    /// The queue slots that worker count earns.
    pub slots: usize,
}

/// The corpus layers the manifest covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusLayer {
    /// The stable id (`1k`, `4k`, `10k`, `50k`).
    pub id: String,
    /// Target file count.
    pub files: usize,
    /// Whether the default `cargo test` covers the layer.
    pub default_covered: bool,
    /// Why the layer is or is not covered by default.
    pub description: String,
}

impl CorpusLayer {
    /// The four layers, in size order.
    pub fn frozen() -> Vec<CorpusLayer> {
        vec![
            CorpusLayer {
                id: "1k".to_owned(),
                files: 1_000,
                default_covered: true,
                description: "hermetic; the smallest layer that exercises the scale corpus path"
                    .to_owned(),
            },
            CorpusLayer {
                id: "4k".to_owned(),
                files: 4_000,
                default_covered: true,
                description: "hermetic; still inside the default per-batch load budget".to_owned(),
            },
            CorpusLayer {
                id: "10k".to_owned(),
                files: 10_000,
                default_covered: true,
                description: "hermetic; the layer the peak-live-heap target is defined on"
                    .to_owned(),
            },
            CorpusLayer {
                id: "50k".to_owned(),
                files: 50_000,
                default_covered: false,
                description: "opt-in only (`HAPX_SCALE_LAYERS=50k`): minutes of load, and the \
                              permissive-skip layer the completion-scale harness already owns"
                    .to_owned(),
            },
        ]
    }
}

/// One scenario's manifest row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioSpec {
    /// The scenario.
    pub scenario: Scenario,
    /// Its class.
    pub class: ScenarioClass,
    /// Whether the steady-state timed matrix covers it.
    pub warm_timed: bool,
    /// The target that judges it, when one does.
    pub target: Option<String>,
    /// What the scenario drives, in the manifest's own words.
    pub description: String,
}

/// The unified workload manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// [`ACCEPTANCE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// [`ACCEPTANCE_REPORT`].
    pub report: String,
    /// [`FROZEN_ON`].
    pub frozen_on: String,
    /// [`FROZEN_AT_COMMIT`].
    pub frozen_at_commit: String,
    /// The repetition every timed scenario runs under.
    pub repeat: RepeatPolicy,
    /// The scenario matrix.
    pub scenarios: Vec<ScenarioSpec>,
    /// The frozen product envelope.
    pub targets: Vec<Target>,
    /// The layer budgets.
    pub layers: LayerBudgets,
    /// The corpus layers.
    pub corpus: Vec<CorpusLayer>,
    /// What the manifest does and does not claim.
    pub notes: Vec<String>,
}

impl Manifest {
    /// The frozen manifest.
    pub fn frozen() -> Manifest {
        let targets = frozen_targets();
        let scenarios = Scenario::ALL
            .iter()
            .map(|&scenario| ScenarioSpec {
                scenario,
                class: scenario.class(),
                warm_timed: scenario.is_warm_timed(),
                target: targets
                    .iter()
                    .find(|target| target.scenario == scenario)
                    .map(|target| target.id.clone()),
                description: scenario_description(scenario).to_owned(),
            })
            .collect();
        Manifest {
            schema_version: ACCEPTANCE_SCHEMA_VERSION,
            report: ACCEPTANCE_REPORT.to_owned(),
            frozen_on: FROZEN_ON.to_owned(),
            frozen_at_commit: FROZEN_AT_COMMIT.to_owned(),
            repeat: RepeatPolicy {
                rounds: 5,
                requests_per_round: 1_000,
                warmup_requests: 100,
                cold_start_separate: true,
            },
            scenarios,
            targets,
            layers: frozen_layers(),
            corpus: CorpusLayer::frozen(),
            notes: vec![
                "The worker counts are compared on one machine; the harness refuses a count \
                 above available_parallelism rather than reporting a configuration the machine \
                 cannot run."
                    .to_owned(),
                "Wall-clock numbers are single-machine observations, never a cross-platform \
                 promise: the envelope is judged on the frozen reference machine and reported \
                 with its fluctuation, sample count and OS/arch/CPU."
                    .to_owned(),
                "RSS is display-only; the memory gate is the counted live heap and the lifecycle \
                 census, so allocator high-water and page-cache effects cannot pass or fail a \
                 run on their own."
                    .to_owned(),
                "Per-stage decomposition needs the debug-build trace recorder; a release run \
                 reports the stages as unavailable with that reason instead of a zero."
                    .to_owned(),
            ],
        }
    }

    /// The manifest as one JSON document.
    pub fn json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// The manifest's canonical hash.
    ///
    /// The same FNV-1a function the time-series and overhead reports use over
    /// their workload descriptors, so the three artifacts never disagree about
    /// which workload a record describes.
    pub fn hash(&self) -> String {
        match serde_json::to_string(self) {
            Ok(document) => workload_hash(&document),
            // A manifest that will not serialize cannot be hashed; the empty
            // hash is not a workload identity, and `validate` refuses the shape
            // that could produce it.
            Err(_) => workload_hash("unserializable"),
        }
    }

    /// Every way the manifest could be internally inconsistent.
    ///
    /// Pure, so the default tests exercise each rejection without a run.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        if self.schema_version != ACCEPTANCE_SCHEMA_VERSION {
            problems.push(format!(
                "schema_version {} is not {ACCEPTANCE_SCHEMA_VERSION}",
                self.schema_version
            ));
        }
        if self.report != ACCEPTANCE_REPORT {
            problems.push(format!(
                "report {:?} is not {ACCEPTANCE_REPORT}",
                self.report
            ));
        }
        if self.repeat.rounds == 0 || self.repeat.requests_per_round == 0 {
            problems
                .push("the repeat policy must run at least one round of one request".to_owned());
        }
        let mut seen_scenarios = Vec::new();
        for spec in &self.scenarios {
            if seen_scenarios.contains(&spec.scenario) {
                problems.push(format!("scenario {} appears twice", spec.scenario.name()));
            }
            seen_scenarios.push(spec.scenario);
            if spec.class != spec.scenario.class() {
                problems.push(format!(
                    "scenario {} is filed under {:?} but is {:?}",
                    spec.scenario.name(),
                    spec.class,
                    spec.scenario.class()
                ));
            }
        }
        for scenario in Scenario::ALL {
            if !seen_scenarios.contains(scenario) {
                problems.push(format!("scenario {} is missing", scenario.name()));
            }
        }
        let mut seen_targets = Vec::new();
        for target in &self.targets {
            if seen_targets.contains(&target.id) {
                problems.push(format!("target {} appears twice", target.id));
            }
            seen_targets.push(target.id.clone());
            // Zero is a threshold only where the statistic's own contract makes
            // it one: a work budget of "no catalog builds" is exactly zero,
            // while a zero-millisecond latency or a zero-percent reduction
            // would be a target nobody wrote on purpose.
            if target.threshold == 0 && target.statistic != Statistic::CatalogBuilds {
                problems.push(format!("target {} has a zero threshold", target.id));
            }
            if !seen_scenarios.contains(&target.scenario) {
                problems.push(format!(
                    "target {} judges the unknown scenario {}",
                    target.id,
                    target.scenario.name()
                ));
            }
        }
        for &(id, reason) in unjudgeable_targets() {
            if !seen_targets.iter().any(|target| target.as_str() == id) {
                problems.push(format!(
                    "the unjudgeable-target list names the unknown target {id}"
                ));
            }
            if reason.is_empty() {
                problems.push(format!("the unjudgeable target {id} carries no reason"));
            }
        }
        for spec in &self.scenarios {
            if let Some(target) = &spec.target
                && !seen_targets.contains(target)
            {
                problems.push(format!(
                    "scenario {} names the unknown target {target}",
                    spec.scenario.name()
                ));
            }
        }
        if self.layers.profiles.is_empty() {
            problems.push("the layer budgets name no cache profile".to_owned());
        }
        let mut seen_profiles = Vec::new();
        for profile in &self.layers.profiles {
            if seen_profiles.contains(&profile.id) {
                problems.push(format!("cache profile {} appears twice", profile.id));
            }
            seen_profiles.push(profile.id.clone());
        }
        if self.layers.workers_compared.is_empty() {
            problems.push("the layer budgets compare no worker count".to_owned());
        }
        if self.layers.workers_compared.len() != self.layers.interactive_slots.len()
            || self.layers.workers_compared.len() != self.layers.background_slots.len()
        {
            problems.push(
                "every compared worker count needs one interactive and one background slot row"
                    .to_owned(),
            );
        }
        if !self.corpus.iter().any(|layer| layer.default_covered) {
            problems.push("no corpus layer is covered by default".to_owned());
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }
}

/// The frozen product envelope.
pub fn frozen_targets() -> Vec<Target> {
    vec![
        Target::new(
            "warm_navigation_p95",
            Scenario::WarmDefinition,
            Statistic::P95LatencyMs,
            50,
            TargetUnit::Milliseconds,
            "ready 后暖 definition/hover 端到端 P95 ≤ 50 ms",
        ),
        Target::new(
            "warm_navigation_p99",
            Scenario::WarmDefinition,
            Statistic::P99LatencyMs,
            100,
            TargetUnit::Milliseconds,
            "ready 后暖 definition/hover 端到端 P99 ≤ 100 ms",
        ),
        Target::new(
            "warm_hover_p95",
            Scenario::WarmHover,
            Statistic::P95LatencyMs,
            50,
            TargetUnit::Milliseconds,
            "hover 与 definition 共用同一条暖导航envelope",
        ),
        Target::new(
            "warm_hover_p99",
            Scenario::WarmHover,
            Statistic::P99LatencyMs,
            100,
            TargetUnit::Milliseconds,
            "hover 的 P99 与 definition 同一上限",
        ),
        Target::new(
            "saturated_interactive_p95",
            Scenario::BackgroundSaturatedInteractive,
            Statistic::P95LatencyMs,
            100,
            TargetUnit::Milliseconds,
            "后台 references/诊断饱和时交互 P95 ≤ 100 ms",
        ),
        Target::new(
            "control_p95",
            Scenario::CancelAndShutdownControl,
            Statistic::P95LatencyMs,
            50,
            TargetUnit::Milliseconds,
            "取消与 shutdown 控制消息处理 P95 ≤ 50 ms",
        ),
        Target::new(
            "path_completion_p95",
            Scenario::WarmPathCompletion,
            Statistic::P95LatencyMs,
            50,
            TargetUnit::Milliseconds,
            "热及 body-only 编辑后路径补全端到端 P95 ≤ 50 ms",
        ),
        Target::new(
            "path_completion_p99",
            Scenario::WarmPathCompletion,
            Statistic::P99LatencyMs,
            100,
            TargetUnit::Milliseconds,
            "热及 body-only 编辑后路径补全端到端 P99 ≤ 100 ms",
        ),
        Target::new(
            "path_completion_catalog_builds",
            Scenario::WarmPathCompletion,
            Statistic::CatalogBuilds,
            0,
            TargetUnit::Count,
            "路径/包入口联想不得构建完整导出 catalog（确定性工作量预算，负对照见 cross_slice_acceptance）",
        ),
        Target::new(
            "peak_live_heap_reduction",
            Scenario::WarmCompletion,
            Statistic::PeakLiveHeapReductionPercent,
            30,
            TargetUnit::Percent,
            "固定 10k corpus 的 peak live owned heap 相对冻结基准下降至少 30%",
        ),
    ]
}

/// The frozen layer budgets.
pub fn frozen_layers() -> LayerBudgets {
    LayerBudgets {
        workers_compared: WORKERS_COMPARED.to_vec(),
        // The production arithmetic, written out rather than imported: the
        // cross-slice test re-derives each row from
        // `PoolBudget::for_workers` and fails when this table and production
        // disagree, which keeps `metrics` free of a `server` dependency while
        // making a hand-copy impossible to keep quiet.
        interactive_slots: WORKERS_COMPARED
            .iter()
            .map(|&workers| SlotBudget {
                workers,
                slots: (workers * 4).max(4),
            })
            .collect(),
        background_slots: WORKERS_COMPARED
            .iter()
            .map(|&workers| SlotBudget {
                workers,
                slots: (workers * 8).max(8),
            })
            .collect(),
        background_quota: 3,
        profiles: CacheProfile::frozen(),
    }
}

/// The frozen targets the contract declares it **cannot judge at all**, with
/// the reason.
///
/// Distinct from "this run did not measure it": a target listed here has no
/// judgement path in *any* run, because the datum it compares against was never
/// frozen. [`judge`] consults this list **before** any cell, so such a target
/// stays `unavailable` with a target-level reason even in a run that measured
/// its scenario: a report can never render it as a pass or as a failure.
///
/// The list is deliberately not part of [`Manifest`]: it is a statement about
/// the contract's own reach, not a frozen product number, so adding or removing
/// an entry does not move the manifest hash.
pub fn unjudgeable_targets() -> &'static [(&'static str, &'static str)] {
    &[(
        "peak_live_heap_reduction",
        "no frozen baseline for the 10k-corpus peak live owned heap was ever recorded, so the \
         \"≥ 30 % reduction against the frozen baseline\" cannot be compared in any run: the \
         record carries this run's peak, not a baseline to subtract. The target stays unmeasured \
         until the reference machine's baseline is captured (see \
         docs/verification.md#cross-slice-acceptance)",
    )]
}

/// What one scenario drives, in the manifest's words.
fn scenario_description(scenario: Scenario) -> &'static str {
    match scenario {
        Scenario::WarmDefinition => {
            "textDocument/definition on an anchor inside the opened file, after `initialize` and \
             one warm-up round"
        }
        Scenario::WarmHover => "textDocument/hover on the same anchor",
        Scenario::WarmCrossFileNavigation => {
            "definition of a symbol imported from another module of the same project"
        }
        Scenario::WarmSdkNavigation => "definition into a declaration the SDK model holds",
        Scenario::WarmArkUiAttributeNavigation => "definition/hover along an ArkUI attribute chain",
        Scenario::WarmCompletion => {
            "scope/member/keyword completion at one caret in the opened document"
        }
        Scenario::WarmPathCompletion => {
            "relative-path completion inside an import specifier at the issue's case class \
             (`../../`, `../../R`, `../../Router`, then the full path)"
        }
        Scenario::WarmAutoImport => {
            "auto-import completion for a name that resolves through the project"
        }
        Scenario::BackgroundSaturatedInteractive => {
            "an interactive request issued while a whole-project references/diagnostics scan \
             saturates the pool"
        }
        Scenario::CancelStorm => {
            "every other interactive request is cancelled as it arrives; each request still has \
             exactly one terminal state"
        }
        Scenario::CancelAndShutdownControl => {
            "cancellation and shutdown control messages under the same load"
        }
        Scenario::LifecycleChurn => {
            "repeated open/edit/close with a held snapshot, then its release"
        }
        Scenario::PersistentGenerationCold => {
            "the first request of a session whose persistent generation cache is empty"
        }
        Scenario::PersistentGenerationWarm => {
            "the same request with a warm persistent generation cache"
        }
        Scenario::PersistentGenerationCorrupt => {
            "a truncated/corrupted generation: preparation degrades, answers do not change"
        }
        Scenario::ColdStartup => "the first request after `initialize` on a fresh session",
    }
}

/// The repetition and worker dimensions one cell **actually** ran with.
///
/// The manifest freezes the policy (5 measured rounds × 1000 requests); this
/// records what the run did. A reduced-policy smoke run therefore says so in
/// the artifact itself, instead of only in the prose around it, and a reader of
/// `acceptance.json` can tell that the frozen policy was not exercised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellDimensions {
    /// Measured rounds.
    pub rounds: u32,
    /// Requests per measured round.
    pub requests_per_round: u32,
    /// Requests run and discarded before the first measured round.
    pub warmup_requests: u32,
    /// The worker count the cell pinned, or `None` for the product default
    /// (`available_parallelism`): the harness exposes no worker-budget flag, so
    /// the frozen 1/2/4/8 comparison is declared and pinned, not measured.
    pub workers: Option<usize>,
    /// Whether each round fired its whole batch before reading any answer.
    ///
    /// A pipelined round puts more requests in flight than the bounded
    /// interactive queue holds, which is what a saturation scenario needs and
    /// what an ordinary timed cell must not do: the product drops the overflow
    /// with a standard protocol terminal state by design.
    #[serde(default)]
    pub pipelined: bool,
}

/// One scenario's measurement in one cell (profile × mode).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measurement {
    /// The scenario.
    pub scenario: Scenario,
    /// The cache profile id.
    pub profile: String,
    /// The session's `--memory-stats` mode.
    pub mode: String,
    /// Requests timed in this cell.
    pub requests: u64,
    /// Their end-to-end latency, when any were timed.
    #[serde(default)]
    pub latency: Option<Latency>,
    /// Export-catalog builds the scenario caused, when the producer can count
    /// them.
    ///
    /// The release report reads the session's `arkts/runtimeStats` document,
    /// whose `analysis.import_catalog_builds` field is the session's own total
    /// one session per cell, so the value read at the end of a
    /// cell is that cell's count. The deterministic in-process gate counts the
    /// same work independently. A cell whose document did not measure the field
    /// reports `None` and names the reason in [`Measurement::unavailable`]; a
    /// cell that did may therefore be judged `met: false` when it built a
    /// catalog.
    #[serde(default)]
    pub catalog_builds: Option<u64>,
    /// Per-stage latency, when the build can decompose one.
    ///
    /// A release build has no trace recorder, so this is empty there and the
    /// stages are named in [`Measurement::unavailable`] instead.
    #[serde(default)]
    pub stages: BTreeMap<String, Latency>,
    /// The wall time of each measured round, in nanoseconds.
    #[serde(default)]
    pub rounds_ns: Vec<u64>,
    /// The last memory document the cell read.
    #[serde(default)]
    pub memory: Option<Box<crate::metrics::RuntimeStats>>,
    /// Why a reading above is missing, keyed by its name.
    #[serde(default)]
    pub unavailable: BTreeMap<String, String>,
    /// The repetition and worker dimensions this cell ran with, when the
    /// producer records them.
    #[serde(default)]
    pub dimensions: Option<CellDimensions>,
}

/// One target's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// The target id.
    pub target: String,
    /// The scenario it judges.
    pub scenario: Scenario,
    /// The statistic compared.
    pub statistic: Statistic,
    /// The frozen threshold.
    pub threshold: u64,
    /// The unit the threshold is in.
    pub unit: TargetUnit,
    /// What was measured, when something was.
    #[serde(default)]
    pub measured: Option<u64>,
    /// Whether the threshold was reached. `None` when nothing was measured —
    /// which is not a pass and not a failure.
    #[serde(default)]
    pub met: Option<bool>,
    /// Why there is no verdict, when there is none.
    #[serde(default)]
    pub reason: Option<String>,
}

impl Verdict {
    /// A verdict with no measurement, and the reason there is none.
    pub fn unavailable(target: &Target, reason: impl Into<String>) -> Verdict {
        Verdict {
            target: target.id.clone(),
            scenario: target.scenario,
            statistic: target.statistic,
            threshold: target.threshold,
            unit: target.unit,
            measured: None,
            met: None,
            reason: Some(reason.into()),
        }
    }

    /// A verdict for a measured statistic.
    pub fn of(target: &Target, measured: u64) -> Verdict {
        let met = if target.statistic.higher_is_better() {
            measured >= target.threshold
        } else {
            measured <= target.threshold
        };
        Verdict {
            target: target.id.clone(),
            scenario: target.scenario,
            statistic: target.statistic,
            threshold: target.threshold,
            unit: target.unit,
            measured: Some(measured),
            met: Some(met),
            reason: None,
        }
    }
}

/// The statistic one measurement offers for `statistic`, or the reason it does
/// not.
fn statistic_of(measurement: &Measurement, statistic: Statistic) -> Result<u64, String> {
    match statistic {
        Statistic::P95LatencyMs => measurement
            .latency
            .map(|latency| nanos_to_millis(latency.p95_ns))
            .ok_or_else(|| "no request was timed in this cell".to_owned()),
        Statistic::P99LatencyMs => measurement
            .latency
            .map(|latency| nanos_to_millis(latency.p99_ns))
            .ok_or_else(|| "no request was timed in this cell".to_owned()),
        Statistic::CatalogBuilds => measurement.catalog_builds.ok_or_else(|| {
            "this cell did not report an export-catalog count: its session runtime document \
             carried no measured `analysis.import_catalog_builds` value (the cell did not run, or \
             the document was read at a level that did not measure it); the in-process work gate \
             counts the same work independently"
                .to_owned()
        }),
        Statistic::PeakLiveHeapReductionPercent => Err(
            "the peak-live-heap reduction is a target-level unavailability declared by \
             `unjudgeable_targets`; no cell carries the frozen baseline it would compare against"
                .to_owned(),
        ),
    }
}

/// Whole milliseconds, rounding up so a sub-millisecond reading is `1` rather
/// than a flattering `0`.
fn nanos_to_millis(nanos: u64) -> u64 {
    nanos.div_ceil(1_000_000)
}

/// Judge every target against the cells a run measured.
///
/// A target [`unjudgeable_targets`] declares is decided *before* any cell is
/// consulted, so it is `unavailable` with the target's own reason whatever the
/// run measured. The first cell whose scenario matches judges every other
/// target; a target whose scenario is absent from `cells` is `unavailable` with
/// a reason, never `false` and never `true`. Pure, so the default tests pin both
/// directions without a run.
pub fn judge(targets: &[Target], cells: &[Measurement]) -> Vec<Verdict> {
    targets
        .iter()
        .map(|target| {
            if let Some((_, reason)) = unjudgeable_targets()
                .iter()
                .find(|entry| entry.0 == target.id.as_str())
            {
                return Verdict::unavailable(target, *reason);
            }
            match cells.iter().find(|cell| cell.scenario == target.scenario) {
                None => Verdict::unavailable(
                    target,
                    format!(
                        "scenario {} was not measured in this run",
                        target.scenario.name()
                    ),
                ),
                Some(cell) => match statistic_of(cell, target.statistic) {
                    Ok(measured) => Verdict::of(target, measured),
                    Err(reason) => Verdict::unavailable(target, reason),
                },
            }
        })
        .collect()
}

/// One acceptance run: the frozen manifest, the machine and the verdicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceRecord {
    /// [`ACCEPTANCE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// [`ACCEPTANCE_REPORT`].
    pub report: String,
    /// [`Manifest::hash`] of the manifest this run was judged by.
    pub manifest_hash: String,
    /// The manifest, verbatim, so a report is self-describing.
    pub manifest: Manifest,
    /// The machine and build.
    pub environment: Environment,
    /// One row per measured cell.
    pub cells: Vec<Measurement>,
    /// One row per frozen target.
    pub verdicts: Vec<Verdict>,
    /// Why a run-level reading is missing, keyed by its name.
    #[serde(default)]
    pub unavailable: BTreeMap<String, String>,
    /// The corpus descriptor this run used.
    pub workload: String,
    /// The corpus workload hash.
    pub workload_hash: String,
    /// When the run started, in milliseconds since the Unix epoch.
    pub started_ms: u64,
}

impl AcceptanceRecord {
    /// The record as one JSON document.
    pub fn json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Whether every frozen target was both measured **and** met.
    ///
    /// A target with no measurement is **not** a pass: the caller reports
    /// [`Self::unmet`] and [`Self::unmeasured`] separately so "we did not look"
    /// and "it was too slow" can never be read as the same thing.
    pub fn is_fully_met(&self) -> bool {
        self.verdicts
            .iter()
            .all(|verdict| verdict.met == Some(true))
    }

    /// The reason the process that wrote this record must fail, when a
    /// **measured** target missed its threshold.
    ///
    /// `Ok(())` means "no judged target was missed". It does **not** mean every
    /// target passed: a target with no measurement is a disclosed gap
    /// ([`Self::unmeasured`]), never a pass. A report generator that ignored
    /// this would exit `0` on a miss — which is exactly what made a recorded
    /// `exit 0` look like an acceptance result when it was only "the test
    /// process returned".
    pub fn failure(&self) -> Result<(), String> {
        let unmet = self.unmet();
        if unmet.is_empty() {
            return Ok(());
        }
        let misses: Vec<String> = unmet
            .iter()
            .map(|verdict| {
                format!(
                    "{} (measured {:?}, threshold {})",
                    verdict.target, verdict.measured, verdict.threshold
                )
            })
            .collect();
        Err(format!(
            "{} frozen target(s) were measured and missed: {}",
            unmet.len(),
            misses.join(", ")
        ))
    }

    /// The targets that were measured and missed.
    pub fn unmet(&self) -> Vec<&Verdict> {
        self.verdicts
            .iter()
            .filter(|verdict| verdict.met == Some(false))
            .collect()
    }

    /// The targets the run did not judge.
    pub fn unmeasured(&self) -> Vec<&Verdict> {
        self.verdicts
            .iter()
            .filter(|verdict| verdict.met.is_none())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frozen_envelope_is_the_documented_one() {
        let targets = frozen_targets();
        let pairs: Vec<(&str, Statistic, u64, TargetUnit)> = targets
            .iter()
            .map(|target| {
                (
                    target.id.as_str(),
                    target.statistic,
                    target.threshold,
                    target.unit,
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                (
                    "warm_navigation_p95",
                    Statistic::P95LatencyMs,
                    50,
                    TargetUnit::Milliseconds
                ),
                (
                    "warm_navigation_p99",
                    Statistic::P99LatencyMs,
                    100,
                    TargetUnit::Milliseconds
                ),
                (
                    "warm_hover_p95",
                    Statistic::P95LatencyMs,
                    50,
                    TargetUnit::Milliseconds
                ),
                (
                    "warm_hover_p99",
                    Statistic::P99LatencyMs,
                    100,
                    TargetUnit::Milliseconds
                ),
                (
                    "saturated_interactive_p95",
                    Statistic::P95LatencyMs,
                    100,
                    TargetUnit::Milliseconds
                ),
                (
                    "control_p95",
                    Statistic::P95LatencyMs,
                    50,
                    TargetUnit::Milliseconds
                ),
                (
                    "path_completion_p95",
                    Statistic::P95LatencyMs,
                    50,
                    TargetUnit::Milliseconds
                ),
                (
                    "path_completion_p99",
                    Statistic::P99LatencyMs,
                    100,
                    TargetUnit::Milliseconds
                ),
                (
                    "path_completion_catalog_builds",
                    Statistic::CatalogBuilds,
                    0,
                    TargetUnit::Count
                ),
                (
                    "peak_live_heap_reduction",
                    Statistic::PeakLiveHeapReductionPercent,
                    30,
                    TargetUnit::Percent
                ),
            ],
            "moving a product target is an explicit edit of this table AND the doc"
        );
        assert_eq!(Manifest::frozen().repeat.rounds, 5);
        assert_eq!(Manifest::frozen().repeat.requests_per_round, 1_000);
        assert_eq!(Manifest::frozen().repeat.warmup_requests, 100);
        assert!(Manifest::frozen().repeat.cold_start_separate);
        assert_eq!(FROZEN_AT_COMMIT, "afc91494d9a7638dec9fe538894179981c63c845");
        assert_eq!(FROZEN_ON, "2026-10-18");
    }

    #[test]
    fn the_frozen_manifest_validates_and_its_hash_is_stable() {
        let manifest = Manifest::frozen();
        assert_eq!(manifest.validate(), Ok(()));
        let json = manifest.json().expect("the manifest serializes");
        let round_tripped: Manifest = serde_json::from_str(&json).expect("and reads back");
        assert_eq!(round_tripped, manifest);
        assert_eq!(round_tripped.hash(), manifest.hash());
        assert_eq!(
            manifest.hash(),
            "07b0fd6231062dc0",
            "the manifest hash is the frozen workload identity; a change here is a contract change"
        );
    }

    #[test]
    fn every_scenario_is_filed_and_described() {
        let manifest = Manifest::frozen();
        assert_eq!(manifest.scenarios.len(), Scenario::ALL.len());
        assert_eq!(manifest.scenarios.len(), 16);
        for spec in &manifest.scenarios {
            assert_eq!(spec.class, spec.scenario.class());
            assert!(!spec.description.is_empty(), "{:?}", spec.scenario);
        }
        assert_eq!(
            manifest
                .scenarios
                .iter()
                .filter(|spec| spec.warm_timed)
                .count(),
            12,
            "the timed matrix excludes the cold start, the cold/corrupt generation and churn"
        );
        assert_eq!(
            manifest
                .scenarios
                .iter()
                .filter(|spec| spec.class == ScenarioClass::Interactive)
                .count(),
            9
        );
        assert_eq!(
            manifest
                .scenarios
                .iter()
                .filter(|spec| spec.target.is_some())
                .count(),
            6,
            "ten targets judge six scenarios: definition, hover and path completion each carry \
             a p95 and a p99, path completion also carries the work-budget target, \
             cancel/shutdown and background saturation carry one each, and the peak-live-heap \
             target shares the completion scenario"
        );
    }

    #[test]
    fn the_layer_table_is_the_production_arithmetic_written_out() {
        let layers = frozen_layers();
        assert_eq!(layers.workers_compared, vec![1, 2, 4, 8]);
        assert_eq!(layers.background_quota, 3);
        let interactive: Vec<(usize, usize)> = layers
            .interactive_slots
            .iter()
            .map(|row| (row.workers, row.slots))
            .collect();
        let background: Vec<(usize, usize)> = layers
            .background_slots
            .iter()
            .map(|row| (row.workers, row.slots))
            .collect();
        assert_eq!(interactive, vec![(1, 4), (2, 8), (4, 16), (8, 32)]);
        assert_eq!(background, vec![(1, 8), (2, 16), (4, 32), (8, 64)]);
        let profiles = CacheProfile::frozen();
        assert_eq!(
            profiles
                .iter()
                .map(|profile| (profile.id.as_str(), profile.parse_cache_bytes))
                .collect::<Vec<_>>(),
            vec![
                ("none", Some(0)),
                ("small", Some(SMALL_CACHE_BYTES)),
                ("default", None)
            ]
        );
    }

    #[test]
    fn a_manifest_drift_is_refused() {
        let mut manifest = Manifest::frozen();
        manifest.schema_version = 99;
        assert!(manifest.validate().is_err());

        let mut manifest = Manifest::frozen();
        manifest.scenarios.pop();
        let problems = manifest
            .validate()
            .expect_err("a missing scenario is refused");
        assert!(problems.iter().any(|problem| problem.contains("missing")));

        let mut manifest = Manifest::frozen();
        manifest.targets[0].threshold = 0;
        let problems = manifest
            .validate()
            .expect_err("a zero threshold is refused");
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("zero threshold"))
        );

        let mut manifest = Manifest::frozen();
        manifest.layers.profiles.clear();
        let problems = manifest.validate().expect_err("no profile is refused");
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("no cache profile"))
        );

        let mut manifest = Manifest::frozen();
        manifest.layers.interactive_slots.pop();
        let problems = manifest
            .validate()
            .expect_err("an unbalanced slot table is refused");
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("one interactive and one background"))
        );
    }

    /// A measured miss is `false`; a missing measurement is `None` with a
    /// reason. Neither is ever the other.
    #[test]
    fn a_verdict_distinguishes_a_miss_from_an_absence() {
        let targets = frozen_targets();
        let definition = targets
            .iter()
            .find(|target| target.id == "warm_navigation_p95")
            .expect("the target exists");

        let measured = Verdict::of(definition, 37);
        assert_eq!(measured.met, Some(true));
        assert_eq!(measured.measured, Some(37));
        let missed = Verdict::of(definition, 51);
        assert_eq!(missed.met, Some(false));
        assert!(missed.reason.is_none());

        let absent = Verdict::unavailable(definition, "no request was timed in this cell");
        assert_eq!(absent.met, None);
        assert_eq!(absent.measured, None);
        assert!(absent.reason.is_some());

        let reduction = targets
            .iter()
            .find(|target| target.statistic == Statistic::PeakLiveHeapReductionPercent)
            .expect("the reduction target exists");
        assert_eq!(Verdict::of(reduction, 30).met, Some(true));
        assert_eq!(Verdict::of(reduction, 29).met, Some(false));
        assert_eq!(
            Verdict::of(definition, 50).met,
            Some(true),
            "the threshold is inclusive"
        );
    }

    #[test]
    fn judging_a_run_without_a_scenario_is_an_absence_not_a_failure() {
        let targets = frozen_targets();
        let cell = Measurement {
            scenario: Scenario::WarmDefinition,
            profile: "default".to_owned(),
            mode: "basic".to_owned(),
            requests: 5_000,
            catalog_builds: None,
            latency: Latency::from_samples(&(1..=100).map(|_| 40_000_000).collect::<Vec<u64>>()),
            stages: BTreeMap::new(),
            rounds_ns: vec![1],
            memory: None,
            unavailable: BTreeMap::new(),
            dimensions: None,
        };
        let verdicts = judge(&targets, &[cell]);
        assert_eq!(verdicts.len(), targets.len());
        let met: Vec<&str> = verdicts
            .iter()
            .filter(|verdict| verdict.met == Some(true))
            .map(|verdict| verdict.target.as_str())
            .collect();
        assert_eq!(met, vec!["warm_navigation_p95", "warm_navigation_p99"]);
        let absent: Vec<&str> = verdicts
            .iter()
            .filter(|verdict| verdict.met.is_none())
            .map(|verdict| verdict.target.as_str())
            .collect();
        assert_eq!(absent.len(), targets.len() - 2);
    }

    /// The work-budget statistic is lower-is-better and its threshold is zero.
    #[test]
    fn the_work_budget_statistic_is_judged_lower_is_better() {
        let target = frozen_targets()
            .into_iter()
            .find(|target| target.statistic == Statistic::CatalogBuilds)
            .expect("the work-budget target exists");
        assert_eq!(target.threshold, 0);
        assert_eq!(target.unit, TargetUnit::Count);
        let clean = Measurement {
            catalog_builds: Some(0),
            ..unmeasured_cell(Scenario::WarmPathCompletion)
        };
        assert_eq!(
            judge(std::slice::from_ref(&target), &[clean])[0].met,
            Some(true)
        );
        let dirty = Measurement {
            catalog_builds: Some(1),
            ..unmeasured_cell(Scenario::WarmPathCompletion)
        };
        let verdict = &judge(&[target], &[dirty])[0];
        assert_eq!(verdict.met, Some(false));
        assert_eq!(verdict.measured, Some(1));
    }

    /// A cell with no latency, no counters and no memory.
    fn unmeasured_cell(scenario: Scenario) -> Measurement {
        Measurement {
            scenario,
            profile: "default".to_owned(),
            mode: "off".to_owned(),
            requests: 0,
            latency: None,
            catalog_builds: None,
            stages: BTreeMap::new(),
            rounds_ns: Vec::new(),
            memory: None,
            unavailable: BTreeMap::new(),
            dimensions: None,
        }
    }

    #[test]
    fn a_sub_millisecond_reading_is_never_rounded_down_to_zero() {
        assert_eq!(nanos_to_millis(0), 0);
        assert_eq!(nanos_to_millis(1), 1);
        assert_eq!(nanos_to_millis(999_999), 1);
        assert_eq!(nanos_to_millis(1_000_000), 1);
        assert_eq!(nanos_to_millis(1_000_001), 2);
    }

    #[test]
    fn a_record_reports_met_unmet_and_unmeasured_separately() {
        let record = record_with(judge(&frozen_targets(), &[]));
        assert!(!record.is_fully_met(), "no measurement is not a pass");
        assert!(record.unmet().is_empty(), "and it is not a failure either");
        assert_eq!(record.unmeasured().len(), frozen_targets().len());
        let json = record.json().expect("the record serializes");
        let round_tripped: AcceptanceRecord = serde_json::from_str(&json).expect("and reads back");
        assert_eq!(round_tripped, record);
    }

    /// A target the contract declares unjudgeable is never a pass, even in a
    /// run that measured its scenario with a full latency series.
    #[test]
    fn a_target_with_no_frozen_baseline_is_declared_unjudgeable() {
        let manifest = Manifest::frozen();
        let declared: Vec<&str> = unjudgeable_targets()
            .iter()
            .map(|(id, _reason)| *id)
            .collect();
        assert_eq!(declared, vec!["peak_live_heap_reduction"]);
        for &(id, reason) in unjudgeable_targets() {
            assert!(
                manifest.targets.iter().any(|target| target.id == id),
                "the unjudgeable list must name a frozen target ({id})"
            );
            assert!(!reason.is_empty(), "{id} needs a reason");
        }

        let mut cell = unmeasured_cell(Scenario::WarmCompletion);
        cell.requests = 1;
        cell.latency = Latency::from_samples(&[1]);
        let verdicts = judge(&manifest.targets, &[cell]);
        let reduction = verdicts
            .iter()
            .find(|verdict| verdict.target == "peak_live_heap_reduction")
            .expect("the target exists");
        assert_eq!(reduction.met, None, "no frozen baseline means no verdict");
        assert_eq!(reduction.measured, None);
        let reason = reduction.reason.as_deref().expect("a reason");
        assert!(reason.contains("baseline"), "{reason}");
        assert!(
            reason.contains("frozen baseline"),
            "the reason is the target's, not the cell's: {reason}"
        );
    }

    /// A measured miss fails the report process; an unmeasured target does not.
    #[test]
    fn a_measured_miss_fails_the_report_and_an_absence_does_not() {
        let gap = record_with(judge(&frozen_targets(), &[]));
        assert!(
            gap.failure().is_ok(),
            "an unmeasured target is a disclosed gap, not a failure: {:?}",
            gap.failure()
        );

        let mut slow = unmeasured_cell(Scenario::WarmDefinition);
        slow.requests = 1;
        slow.latency = Latency::from_samples(&[60_000_000]);
        let missed = record_with(judge(&frozen_targets(), &[slow]));
        assert!(
            missed
                .unmet()
                .iter()
                .any(|verdict| verdict.target == "warm_navigation_p95"),
            "60 ms misses the 50 ms p95"
        );
        let reason = missed
            .failure()
            .expect_err("a measured miss must fail the report process");
        assert!(reason.contains("warm_navigation_p95"), "{reason}");
    }

    /// A record with `verdicts` and no cells.
    fn record_with(verdicts: Vec<Verdict>) -> AcceptanceRecord {
        let manifest = Manifest::frozen();
        let hash = manifest.hash();
        AcceptanceRecord {
            schema_version: ACCEPTANCE_SCHEMA_VERSION,
            report: ACCEPTANCE_REPORT.to_owned(),
            manifest_hash: hash,
            manifest,
            environment: Environment {
                commit: "deadbeef".to_owned(),
                build_profile: "release".to_owned(),
                os: "macos".to_owned(),
                arch: "aarch64".to_owned(),
                cpus: 10,
                memory_bytes: None,
            },
            cells: Vec::new(),
            verdicts,
            unavailable: BTreeMap::new(),
            workload: "corpus:2x4/damaged=1/files=8".to_owned(),
            workload_hash: workload_hash("corpus:2x4/damaged=1/files=8"),
            started_ms: 0,
        }
    }
}
