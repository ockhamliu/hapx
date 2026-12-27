//! [`CheckSession`]: one project, one profile, one bounded load, one report.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::analysis::check::CheckProfile;
use crate::analysis::diagnostics::{DiagnosticCode, Severity};
use crate::analysis::host::{AnalysisHost, PublicationState, WatchedChange, WatchedChangeReport};
use crate::analysis::loader::{LoadBudget, LoadReport, ProjectLoad};
use crate::analysis::query::{QueryKind, QueryStat};
use crate::analysis::snapshot::{AnalysisSnapshot, LoadGeneration};
use crate::base_db::{FileId, InputView};
use crate::cancel::CancelToken;
use crate::check::batch::{self, GroupWorkspace};
use crate::check::excerpt::{DiagnosticSpan, SourceExcerpt};
use crate::check::observer::{
    AttachedObserver, CheckEvent, CheckObserver, CheckPhase, CheckSummary, EventSink, RunEvent,
};
use crate::check::schedule::{self, ScheduleGroup};
use crate::project::model::{ProjectModel, ProjectSeverity};
use crate::resolution::sdk::SdkModel;
use crate::syntax::LanguageMode;

/// The incompleteness reason a session gives when its host's last publication
/// step did not commit and it therefore refuses to take a snapshot.
const TORN_PUBLICATION_REASON: &str = concat!(
    "an input publication step did not commit, so the analysis host is discarded ",
    "without reporting its half-written state",
);

/// Why a session could not be built.
///
/// A session is built from a project root and an SDK root. Only the **project
/// root** can fail: the SDK is analysis environment, and a missing or empty
/// SDK root is a valid "environment unknown" state in which the API-gated
/// rules stay silent (`SdkModel::load` is lenient by design).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckError {
    /// The project root does not exist, is unreadable, or is not a directory.
    ProjectRoot { path: PathBuf, detail: String },
    /// Project discovery rejected the tree: a missing or invalid manifest
    /// (`build-profile.json5`, `module.json5`, the module directory itself).
    Discovery { path: PathBuf, message: String },
}

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckError::ProjectRoot { path, detail } => {
                write!(f, "project root {} is unusable: {detail}", path.display())
            }
            CheckError::Discovery { path, message } => write!(
                f,
                "cannot discover a HarmonyOS project at {}: {message}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for CheckError {}

/// One project problem the discovery reported. A missing optional manifest is
/// a warning; a **present but unreadable/unparseable required input** is an
/// error, and an error makes the report incomplete ([`CheckReport::is_complete`]).
/// Carries no file anchor, so it is a report annotation rather than a
/// diagnostic; the message names the project-relative file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckIssue {
    pub severity: ProjectSeverity,
    pub message: String,
}

/// One diagnostic, anchored on a project-relative path and a line/column pair
/// (see the module docs for the unit: 1-based, UTF-16 code units for the
/// column, 0-based bytes for `offset`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckDiagnostic {
    /// Display path: relative to the project root with `/` separators when the
    /// file is below the root, otherwise the path as the loader spelled it.
    pub path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column, counted in UTF-16 code units.
    pub column: u32,
    /// 0-based byte offset of the diagnostic start in the file's text.
    pub offset: u32,
    pub severity: Severity,
    pub code: DiagnosticCode,
    pub message: String,
    /// The validated half-open range in both byte and UTF-16 coordinates.
    ///
    /// `None` means the kernel's range could not be expressed against the
    /// target's text (past its end, reversed, or not on a character boundary).
    /// A renderer then falls back to the start position above instead of
    /// slicing the wrong bytes; the run is still a failure, never a success.
    pub span: Option<DiagnosticSpan>,
    /// The bounded source excerpt around this diagnostic, shared by every
    /// diagnostic of the same target.
    ///
    /// It is captured from the snapshot text and [`crate::text::LineIndex`] the
    /// analysis already held, so a renderer never re-reads the file. `None`
    /// means no source line was available; the block then says
    /// `source unavailable` rather than inventing one.
    pub excerpt: Option<Arc<SourceExcerpt>>,
}

impl CheckDiagnostic {
    /// The stable numeric code (`DiagnosticCode::number`), the value a CI
    /// allowlist or a `--fail-on` policy outside this crate would key on.
    pub fn code_number(&self) -> u32 {
        self.code.number()
    }

    /// The diagnostic in the kernel's own rendering-neutral form: the key the
    /// LSP adapter and the checker must agree on (design §5.2 rule 6).
    pub fn identity(&self) -> (String, u32, DiagnosticCode, Severity, String) {
        (
            self.path.clone(),
            self.offset,
            self.code,
            self.severity,
            self.message.clone(),
        )
    }
}

/// What the report can say about the API-gated rules the active profile
/// reaches: the SDK's contribution to [`CheckReport::is_complete`].
///
/// The checker's API-gated family is the ArkUI `struct-missing-decorator` pair
/// (7011/7014) and 7013's API-level accept list, all inside
/// [`crate::analysis::check::Stage::ArkUi`]. That stage reads the SDK's
/// `compileSdkLevel`, so an SDK whose level is unreadable silences those rules
/// — a run that cannot tell "clean" from "not checked" is not complete
/// ([`CheckReport::is_complete`]). The variant records exactly which of the
/// four situations the run was in, so a caller (the CLI, a CI report) can
/// render the reason instead of guessing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiGate {
    /// An API level was readable and every API-gated rule the profile reaches
    /// ran against it.
    Applied,
    /// The active profile reaches no API-gated rule, so no API level was
    /// needed: nothing the SDK declares can change this report.
    NotRequired,
    /// The profile reaches an API-gated rule but the SDK indexed **no
    /// package at all**: the rules stayed silent. The absent environment is
    /// announced by the caller and is the pre-existing "analysis environment
    /// unknown" state; on its own it does not make the report incomplete.
    Unavailable,
    /// SDK packages were indexed but no API level was readable, while the
    /// profile reaches an API-gated rule: those rules stayed silent, so the
    /// report is **incomplete** and [`CheckReport::is_complete`] is false.
    UnknownLevel,
}

impl ApiGate {
    /// The SDK gate this profile and SDK produce.
    pub fn of(profile: CheckProfile, sdk: &SdkModel) -> ApiGate {
        if !profile.reaches_api_gated_rules() {
            return ApiGate::NotRequired;
        }
        if !sdk.is_available() {
            return ApiGate::Unavailable;
        }
        match sdk.compile_sdk_level() {
            Some(_) => ApiGate::Applied,
            None => ApiGate::UnknownLevel,
        }
    }

    /// Whether this gate state leaves the report a complete claim about the
    /// targets it examined. Only [`ApiGate::UnknownLevel`] does not.
    pub fn is_satisfied(self) -> bool {
        self != ApiGate::UnknownLevel
    }
}

/// What one [`CheckSession::run`] examined and found.
///
/// The report is a claim about the targets it examined, and nothing more:
/// [`is_complete`](Self::is_complete) says whether that claim covers every
/// enumerated target of an untruncated load, diagnosed under every rule the
/// active profile reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    profile: CheckProfile,
    targets: usize,
    checked: usize,
    unreadable: Vec<String>,
    truncated: bool,
    failures: usize,
    api_gate: ApiGate,
    /// The session's host was degraded by the watcher policy when the run
    /// happened: the input table is missing observations the client reported,
    /// so no whole-project claim can be made over it. See
    /// [`InputCompleteness::watcher_degraded`].
    watcher_degraded: bool,
    /// The run's cancellation token was set before every target was reached, so
    /// the run stopped early. See [`CheckReport::cancelled`].
    cancelled: bool,
    /// Why the run could not produce a complete report for a reason that is
    /// neither cancellation nor a read failure: today, a worker thread the OS
    /// refused to start. See [`CheckReport::internal_failure`].
    internal_failure: Option<String>,
    /// The full project load was refused by retired-generation admission.
    /// This is a terminal fact distinct from an empty project and an old load.
    load_refusal: Option<crate::analysis::host::GenerationPublishError>,
    issues: Vec<CheckIssue>,
    diagnostics: Vec<CheckDiagnostic>,
}

impl CheckReport {
    pub fn profile(&self) -> CheckProfile {
        self.profile
    }

    /// Enumerated check targets: project source files only.
    pub fn targets(&self) -> usize {
        self.targets
    }

    /// Targets whose text and parse config the frozen snapshot answered.
    pub fn checked(&self) -> usize {
        self.checked
    }

    /// Enumeration targets this run could not read: no published text, no
    /// parse config. **Not** "clean" — a target in this list was not checked.
    pub fn unreadable(&self) -> &[String] {
        &self.unreadable
    }

    /// The read budget cut the load short, so the closure (and possibly the
    /// target list) is a prefix of the project's.
    ///
    /// A load a cancellation stopped is **not** reported here even though it
    /// is a prefix too: that fact is [`cancelled`](Self::cancelled)'s, and
    /// calling it a budget stop would name the wrong cause (the CLI's warning
    /// for this term says the budget did it). See
    /// [`CheckSession::run`](CheckSession::run).
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Reads the load could not complete (permissions, invalid encoding).
    /// A failure is not a removal and not a diagnostic: it says the input
    /// database is missing something the analysis needed. It is a
    /// completeness term: a run with a failed input read is never a
    /// whole-project claim, whatever it found elsewhere.
    pub fn failures(&self) -> usize {
        self.failures
    }

    /// The project's discovery issues (missing optional manifests,
    /// inconsistent fields, a missing source root, and required inputs that
    /// could not be read or parsed).
    pub fn issues(&self) -> &[CheckIssue] {
        &self.issues
    }

    /// Every diagnostic of every checked target, sorted by path, then byte
    /// offset, then code, then message.
    pub fn diagnostics(&self) -> &[CheckDiagnostic] {
        &self.diagnostics
    }

    /// What the run could say about the API-gated rules its profile reaches;
    /// see [`ApiGate`].
    pub fn api_gate(&self) -> ApiGate {
        self.api_gate
    }

    /// Whether the session's host was degraded by the watcher policy: the
    /// project's file table is missing events the client reported and not yet
    /// recovered by an explicit reload. A degraded run is never complete.
    pub fn watcher_degraded(&self) -> bool {
        self.watcher_degraded
    }

    /// Whether the run was cancelled before it reached every enumerated target
    /// ([`CheckSession::with_cancellation`]).
    ///
    /// A cancelled run is never complete, and its shortfall is deliberately
    /// **not** also reported as [`unreadable`](Self::unreadable): nothing ever
    /// asked the snapshot about the targets it did not reach, so calling them
    /// unreadable would claim a read failure that never happened. The
    /// `checked`-versus-`targets` gap is the measurement, this flag is the
    /// reason, and the exit code is
    /// [`EXIT_INTERNAL`](crate::check::EXIT_INTERNAL).
    pub fn cancelled(&self) -> bool {
        self.cancelled
    }

    /// Why the run could not finish for an internal reason, if it could not.
    ///
    /// Today the one term is a worker thread the process could not start (an
    /// exhausted `RLIMIT_NPROC` or address space): the group's worker set is
    /// smaller than the width the schedule asked for, so the targets its
    /// missing workers would have claimed were never attempted. That is not a
    /// cancellation — the user did not stop the run — and it is not
    /// [`unreadable`](Self::unreadable): nothing asked the snapshot. The report
    /// is therefore incomplete, the exit code is
    /// [`EXIT_INTERNAL`](crate::check::EXIT_INTERNAL), and this string is the
    /// reason the CLI prints on stderr. `None` for every complete report.
    pub fn internal_failure(&self) -> Option<&str> {
        self.internal_failure.as_deref()
    }

    /// The explicit terminal refusal of this run's project load.
    pub fn load_refusal(&self) -> Option<crate::analysis::host::GenerationPublishError> {
        self.load_refusal
    }

    /// Whether this report covers the whole target set of an untruncated load:
    /// every enumerated target was read, every input read the analysis needed
    /// completed, the load was complete, the watcher policy had not degraded,
    /// the run was not cancelled, and every rule the active profile reaches
    /// actually ran.
    ///
    /// The [`ApiGate::UnknownLevel`] clause: a profile that reaches an
    /// API-gated rule, over an SDK that indexed packages but declared no
    /// readable API level, has rules that stayed silent over targets that may
    /// need them — "I checked everything and it is clean" would be false. A
    /// profile that reaches no such rule ([`ApiGate::NotRequired`]), and an
    /// absent SDK ([`ApiGate::Unavailable`]) — which the CLI announces on
    /// stderr — do not make the report incomplete. A cancelled run
    /// ([`cancelled`](Self::cancelled)) is the same kind of term: it did not
    /// examine the targets it stopped before. An internal failure
    /// ([`internal_failure`](Self::internal_failure)) is the third: the run
    /// could not finish for a reason that is neither cancellation nor a read
    /// failure, so nothing it left out may be read as checked. Today that is a
    /// worker thread the process refused to start (the targets its missing
    /// workers would have claimed were never examined) or a publication step
    /// that did not commit (the host may be half-written, so this session
    /// answers [`torn_report`](Self::torn_report) instead of a snapshot).
    /// A failed input read
    /// ([`failures`](Self::failures)) is the fourth: the analysis is missing
    /// an input it was asked to load, so its answer is not a whole-project
    /// claim even though the target enumeration is complete. A
    /// [`ProjectSeverity::Error`] discovery issue is the fifth: a required
    /// project input exists but could not be read or parsed, so the project
    /// model is a partial interpretation rather than a complete one.
    pub fn is_complete(&self) -> bool {
        !self.truncated
            && self.unreadable.is_empty()
            && self.checked == self.targets
            && self.failures == 0
            && self
                .issues
                .iter()
                .all(|issue| issue.severity != ProjectSeverity::Error)
            && self.api_gate.is_satisfied()
            && !self.watcher_degraded
            && !self.cancelled
            && self.internal_failure.is_none()
            && self.load_refusal.is_none()
    }

    /// Whether any diagnostic is at or above `threshold` in severity
    /// ([`Severity`] is ordered `Error < Warning < Information < Hint`, so
    /// "at or above" means "no less severe than"). `None` never fails.
    pub fn at_or_above(&self, threshold: Option<Severity>) -> bool {
        match threshold {
            None => false,
            Some(threshold) => self
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.severity <= threshold),
        }
    }
}

/// What one completed round proved, so the next one may carry a target's
/// answer instead of diagnosing it again.
///
/// A diagnosis is a function of the target's text, of every file reachable
/// from it through the import relation, and of the snapshot-wide facts the
/// pipeline consults ([`CheckReport::is_complete`]'s terms and the
/// project-wide augmentation fact). This struct is the record of those inputs
/// at the round that produced the answers; [`CheckSession::carried_answers`]
/// carries an answer only when every one of them is byte-identical now.
///
/// It holds no snapshot, no group workspace and no report — a path index and
/// the answers, replaced (not accumulated) once per round.
///
/// The move set a round compares against this record is read from the
/// **published input table**, not from the batch that woke the round: the batch
/// is what the watcher reported, and only the table says what the snapshot
/// actually holds. A write of identical bytes changes no revision (so it moves
/// nothing), and a batch that published an input it could not name — a newly
/// imported file — moves the table's shape, which is a denial
/// ([`InputRevisions::moved`]).
#[derive(Debug)]
struct RoundReuse {
    /// The profile the answers were computed under. A session's profile cannot
    /// change after construction; the comparison is a guard, not a feature.
    profile: CheckProfile,
    /// The target set the answers describe, in the enumeration's order.
    targets: Vec<PathBuf>,
    /// One answer per target of a complete round.
    answers: BTreeMap<PathBuf, Arc<Vec<CheckDiagnostic>>>,
    /// The published input table the answers were produced from.
    inputs: InputRevisions,
    /// Published source inputs that can move the project-wide augmentation
    /// fact. A round that changed one of them may not carry any answer: that
    /// fact relates no import edge to the answer, and it is read by the type
    /// stage of every target that accuses a primitive member.
    global_candidates: BTreeSet<PathBuf>,
    /// Importer → imported over the published sources. Reachability over this
    /// relation is "which target can read this file's surface".
    edges: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// The snapshot-wide completeness facts (`project_inputs_complete`,
    /// `sdk_ambient_complete`) the answers were produced under.
    completeness: (bool, bool),
}

/// The published input table at one round, as content revisions.
///
/// A revision moves only when a text, its root or its language changes
/// ([`crate::base_db::Inputs`]), so "the same revision" is "the same input"
/// without holding the text — which is why this is a small index rather than a
/// retained snapshot. Directory listings and established absences are part of
/// the table too: a listing that moved is a creation or a deletion, and no
/// per-target proof absorbs that.
#[derive(Debug, Default, PartialEq, Eq)]
struct InputRevisions {
    files: BTreeMap<PathBuf, u64>,
    dirs: BTreeMap<PathBuf, u64>,
    absent: BTreeSet<PathBuf>,
}

impl InputRevisions {
    /// The table the snapshot reads, captured whole.
    fn capture(snapshot: &AnalysisSnapshot) -> InputRevisions {
        let inputs = snapshot.inputs();
        InputRevisions {
            files: inputs
                .file_paths()
                .filter_map(|path| Some((path.clone(), inputs.revision_of(path)?)))
                .collect(),
            dirs: inputs
                .dir_paths()
                .filter_map(|path| Some((path.clone(), inputs.revision_of(path)?)))
                .collect(),
            absent: inputs
                .absent_file_paths()
                .chain(inputs.absent_dir_paths())
                .cloned()
                .collect(),
        }
    }

    /// The published files whose content moved since this capture.
    ///
    /// `None` when the table's **shape** moved — a file or directory listing
    /// appeared or disappeared, or an established absence changed. That is the
    /// project-level event no per-target proof can absorb, and it is answered
    /// as "unprovable" rather than as an empty move set.
    fn moved(&self, snapshot: &AnalysisSnapshot) -> Option<BTreeSet<PathBuf>> {
        let inputs = snapshot.inputs();
        let mut moved = BTreeSet::new();
        let mut seen = 0usize;
        for path in inputs.file_paths() {
            let revision = inputs.revision_of(path)?;
            match self.files.get(path) {
                Some(previous) if *previous == revision => {}
                Some(_) => {
                    moved.insert(path.clone());
                }
                None => return None,
            }
            seen += 1;
        }
        // A file the capture knew and the table no longer holds moved the
        // shape just as much as one it never saw.
        if seen != self.files.len() || inputs.dir_count() != self.dirs.len() {
            return None;
        }
        for path in inputs.dir_paths() {
            if self.dirs.get(path) != Some(&inputs.revision_of(path)?) {
                return None;
            }
        }
        if inputs.absent_count() != self.absent.len()
            || inputs
                .absent_file_paths()
                .chain(inputs.absent_dir_paths())
                .any(|path| !self.absent.contains(path))
        {
            return None;
        }
        Some(moved)
    }
}

/// One project check: built from a project root, an SDK root, a profile and a
/// read budget; driven by [`run`](Self::run).
///
/// The session owns an [`AnalysisHost`], so it is the state owner of exactly
/// one run at a time. Nothing here is `Sync`-shared or cached across runs.
///
/// # The schedule, the bound and the release (architecture §13)
///
/// [`run`](Self::run) does not walk the targets: it plans a **module-SCC
/// schedule** over them ([`crate::check::schedule`]), then checks one group at
/// a time with the group's targets spread over at most
/// [`parallelism`](Self::parallelism) workers
/// The schedule is deterministic (dependency-first,
/// ties by path) and observable ([`schedule`](Self::schedule)); so are the five
/// numbers that make the bound and the release falsifiable rather than
/// claimed — [`max_in_flight`](Self::max_in_flight),
/// [`worker_threads`](Self::worker_threads),
/// [`joined_workers`](Self::joined_workers),
/// [`released_groups`](Self::released_groups) and
/// [`peak_planning_modules`](Self::peak_planning_modules). What planning itself
/// recomputed is observable the same way, at the planning boundary:
/// [`planning_stat`](Self::planning_stat) per query kind and
/// [`planning_provider_reads`](Self::planning_provider_reads) — so "the
/// planner read each target's imports and lowered nothing" is a measurement,
/// not a claim.
///
/// The bound and the schedule are **measurement and policy, never answers**:
/// changing either changes what the run costs, never what it reports. The same
/// disk state renders byte-identical output under any bound, because the
/// report is assembled in the loader's own target order and sorted on its
/// documented key.
#[derive(Debug)]
pub struct CheckSession {
    host: AnalysisHost,
    root: PathBuf,
    /// The SDK root the session was built with, as the caller spelled it; the
    /// CLI's "why is the model empty" warning names it.
    sdk_root: PathBuf,
    profile: CheckProfile,
    /// The engineering selection (product/target/build mode) the API
    /// applicability stage reads; default for callers that do not expose one.
    selection: hapx_project::config::SelectionRequest,
    budget: LoadBudget,
    targets: Vec<PathBuf>,
    /// Targets the last run actually checked, in loader order.
    checked_targets: Vec<PathBuf>,
    load: Option<LoadReport>,
    /// How many targets of one group may be checked at once.
    parallelism: usize,
    /// The last run's schedule, in dependency-first order.
    schedule: Vec<ScheduleGroup>,
    planning_chunks: usize,
    peak_planning_modules: usize,
    /// Every kind's counter **at the planning boundary** of the last
    /// [`run`](Self::run): taken after [`crate::check::schedule::plan`]
    /// returned and before any group checked a target.
    ///
    /// Measurement only. The snapshot a run plans and checks over is internal
    /// to the run, so this copy is the only way to attribute work to planning
    /// (as opposed to the checking that follows on the same snapshot); no
    /// production decision reads it. See
    /// [`planning_stat`](Self::planning_stat).
    planning_stats: [QueryStat; QueryKind::COUNT],
    /// Provider reads planning performed, from the same boundary.
    planning_provider_reads: usize,
    max_in_flight: usize,
    worker_threads: usize,
    joined_workers: usize,
    released_groups: usize,
    peak_group_targets: usize,
    /// The run's cancellation flag, when the caller supplied one
    /// ([`with_cancellation`](Self::with_cancellation)). `None` is a run that
    /// cannot be cancelled: every checkpoint is a no-op.
    cancel: Option<CancelToken>,
    /// How each group's worker threads are started. Production is
    /// [`batch::WorkerSpawn::Threads`]; only a unit test can replace it, and
    /// nothing in the public API exposes the seam.
    worker_spawn: batch::WorkerSpawn,
    /// The presentation seam for this run, when one is attached.
    /// `None` is the unchanged path: no coordinator thread, no channel and no
    /// per-target event.
    observer: Option<AttachedObserver>,
    /// Absolute paths whose last attempted read failed and that no newer read
    /// has answered since.
    ///
    /// A failed read keeps the path's **last published** text, which is the
    /// right answer for an editor but not for a check round: a fresh session
    /// would find the file unreadable and skip it, so a reused one must report
    /// the target as unreadable instead of diagnosing the stale text. The set
    /// survives rounds exactly as long as the fact does — a full load replaces
    /// it with its own failures, and a batch drops the paths it re-read.
    unreadable_inputs: BTreeSet<PathBuf>,
    /// The last load or batch stopped the closure walk at the budget (or a
    /// package scan) short of the plan. Only a full load can clear it: a batch
    /// that reads fine proves nothing about the walk it did not perform.
    inputs_truncated: bool,
    /// What the last complete round proved, for a watch round that may carry
    /// an unchanged target's answer instead of diagnosing it again.
    ///
    /// `None` after a round that proved nothing — one that was incomplete,
    /// cancelled, failed, truncated or whose import relation could not be
    /// built. The table is only armed by
    /// [`with_answer_carrying`](Self::with_answer_carrying); a session that is
    /// never asked to carry an answer (a one-shot run) never builds it.
    reuse: Option<RoundReuse>,
    /// Whether [`run`](Self::run) and [`run_prepared`](Self::run_prepared)
    /// maintain the reuse proof ([`reuse`](Self::reuse)).
    ///
    /// Off by default: a one-shot run has no next round to carry into, and the
    /// proof costs one import walk over the project.
    carry_answers: bool,
    /// Targets the last round carried rather than diagnosed. Measurement
    /// only: it never feeds a report term, and the carried answers are the
    /// previous round's own, so `checked` counts them exactly as a diagnosis
    /// would.
    reused_targets: usize,
    /// The SDK-gated completeness term of this session's reports.
    ///
    /// Derived once from the SDK model the host was built from, which no
    /// `CheckSession` method replaces. It is held here because a report after a
    /// torn publication must not be taken from the host's snapshot: see
    /// [`torn_report`](Self::torn_report).
    api_gate: ApiGate,
}

impl CheckSession {
    /// Discover `project_root` and build a session that reads through the
    /// production filesystem provider.
    ///
    /// The root check and the project discovery both go through the
    /// [`LoaderIo`] boundary rather than a direct `std::fs` call: the checker
    /// library owns no filesystem entry point of its own (the provider, and
    /// the manifest readers behind [`ProjectModel::discover_with_error`], are
    /// the two that exist and both are registered boundary modules). The SDK
    /// tree is scanned once here through [`SdkModel::load`]. All three are
    /// one-time construction costs; [`run`](Self::run) reads the project's
    /// sources and their import closure through the bounded loader.
    ///
    /// This constructor owns no cancellation source and cannot be interrupted:
    /// a caller that wires Ctrl-C must use
    /// [`new_with_cancellation`](Self::new_with_cancellation), which observes
    /// the same token during discovery and the SDK scan. The signature and the
    /// `Result` failure order here are unchanged.
    ///
    /// [`LoaderIo`]: crate::base_db::LoaderIo
    pub fn new(
        project_root: impl Into<PathBuf>,
        sdk_root: impl Into<PathBuf>,
        profile: CheckProfile,
        budget: LoadBudget,
    ) -> Result<CheckSession, CheckError> {
        Self::build(
            project_root.into(),
            sdk_root.into(),
            profile,
            budget,
            None,
            None,
            None,
        )
    }

    /// [`new`](Self::new) observing a cancellation token through discovery and
    /// the SDK scan.
    ///
    /// `new` is the construction path for a caller with no interruption
    /// source, and its signature and semantics are unchanged. A caller that
    /// owns a SIGINT flag (the `hapx check` command) uses this constructor
    /// instead, so a stop that arrives **before** the run starts is answered by
    /// the construction itself: discovery stops at its next walk or phase
    /// checkpoint, the SDK scan stops at its next root/area/ambient batch, and
    /// the returned session is a cancelled one.
    ///
    /// The session is still a valid value: [`run`](Self::run) begins the load
    /// with the same token, stops it at the loader's first checkpoint, and
    /// returns the ordinary cancelled [`CheckReport`] (`cancelled: true`, zero
    /// targets, exit
    /// [`EXIT_INTERNAL`](crate::check::EXIT_INTERNAL)). A cancelled
    /// construction therefore never fabricates a partial project: the model is
    /// the detached empty one (discovery stopped) or the real project with an
    /// empty SDK (only the SDK scan stopped), and `run` reports the
    /// cancellation rather than that shape.
    ///
    /// The token is the **same** token `with_cancellation` accepts; this
    /// constructor does not install a second decision. The only extra
    /// knowledge it uses is the project root check `new` already performed, so
    /// an unusable root is still a `ProjectRoot` error even when the token is
    /// already set.
    pub fn new_with_cancellation(
        project_root: impl Into<PathBuf>,
        sdk_root: impl Into<PathBuf>,
        profile: CheckProfile,
        budget: LoadBudget,
        cancel: CancelToken,
    ) -> Result<CheckSession, CheckError> {
        Self::build(
            project_root.into(),
            sdk_root.into(),
            profile,
            budget,
            None,
            Some(cancel),
            None,
        )
    }

    /// [`new_with_cancellation`](Self::new_with_cancellation) over an explicit
    /// analysis-module scope: the selected modules plus their dependency
    /// closure.
    ///
    /// The project model is filtered to those modules before the host is
    /// built, so source roots, resource roots and module-level configuration
    /// all derive from the scoped model. An empty scope is an honest empty
    /// analysis, not "every module". The caller computes the closure from the
    /// shared selection/dependency facts; this constructor does not guess it.
    pub fn new_with_cancellation_scoped(
        project_root: impl Into<PathBuf>,
        sdk_root: impl Into<PathBuf>,
        profile: CheckProfile,
        budget: LoadBudget,
        analysis_modules: impl IntoIterator<Item = String>,
        cancel: CancelToken,
    ) -> Result<CheckSession, CheckError> {
        Self::build(
            project_root.into(),
            sdk_root.into(),
            profile,
            budget,
            Some(analysis_modules.into_iter().collect()),
            Some(cancel),
            None,
        )
    }

    /// [`new_with_cancellation`](Self::new_with_cancellation) observed from the
    /// start of construction.
    ///
    /// The observer is notified before the root check (`Initializing`) and
    /// before the project load (`Loading`), so a presentation can show
    /// feedback during the discovery and SDK scan the constructor performs —
    /// the silent window this constructor exists to close. Phase events after
    /// construction are emitted by [`run`](Self::run); this constructor does
    /// not add a second notification path.
    ///
    /// The observer is presentation, not policy: it cannot change discovery,
    /// the load, the schedule or the report. A construction that fails still
    /// notified `Initializing` and emits no `RunFinished`; a caller must
    /// clear its own presentation on the error path.
    pub fn new_observed(
        project_root: impl Into<PathBuf>,
        sdk_root: impl Into<PathBuf>,
        profile: CheckProfile,
        budget: LoadBudget,
        cancel: CancelToken,
        observer: Arc<dyn CheckObserver>,
    ) -> Result<CheckSession, CheckError> {
        Self::build(
            project_root.into(),
            sdk_root.into(),
            profile,
            budget,
            None,
            Some(cancel),
            Some(AttachedObserver::new(observer)),
        )
    }

    /// [`new_observed`](Self::new_observed) over an explicit analysis-module
    /// scope (the selected modules plus their dependency closure).
    ///
    /// Observer events and the scoped project model are independent: the
    /// observer sees progress for the scoped target set, and the scoped model
    /// filters source/resource/config roots before the host exists.
    pub fn new_observed_scoped(
        project_root: impl Into<PathBuf>,
        sdk_root: impl Into<PathBuf>,
        profile: CheckProfile,
        budget: LoadBudget,
        analysis_modules: impl IntoIterator<Item = String>,
        cancel: CancelToken,
        observer: Arc<dyn CheckObserver>,
    ) -> Result<CheckSession, CheckError> {
        Self::build(
            project_root.into(),
            sdk_root.into(),
            profile,
            budget,
            Some(analysis_modules.into_iter().collect()),
            Some(cancel),
            Some(AttachedObserver::new(observer)),
        )
    }

    /// The shared construction path: `cancel` is the token discovery and the
    /// SDK scan observe, `None` for the uncancellable [`new`](Self::new).
    fn build(
        root: PathBuf,
        sdk_root: PathBuf,
        profile: CheckProfile,
        budget: LoadBudget,
        analysis_modules: Option<BTreeSet<String>>,
        cancel: Option<CancelToken>,
        observer: Option<AttachedObserver>,
    ) -> Result<CheckSession, CheckError> {
        let root = crate::text::normalize_path_spelling(root);
        let sdk_root = crate::text::normalize_path_spelling(sdk_root);
        // The first fact of a run: construction has begun. It is emitted
        // before the root check so a presentation has feedback even when the
        // root itself is unusable.
        if let Some(observer) = &observer {
            observer
                .arc()
                .event(CheckEvent::PhaseStarted(CheckPhase::Initializing));
        }
        let io = crate::base_db::FsLoaderIo;
        let view = crate::base_db::SeamView::new(&io);
        if !InputView::is_dir(&view, &root) {
            let detail = if InputView::is_file(&view, &root) {
                "not a directory (it is a file)"
            } else {
                "not a directory (it does not exist or cannot be listed)"
            };
            return Err(CheckError::ProjectRoot {
                path: root,
                detail: detail.to_string(),
            });
        }
        // The predicate is the caller's token, cloned so the two scans below
        // share one flag with the run that follows. It is deliberately the
        // only cancellation decision in this function.
        let probe = cancel.clone();
        let cancelled = move || probe.as_ref().is_some_and(CancelToken::is_cancelled);
        if cancelled() {
            return Ok(CheckSession::stopped(
                Arc::new(ProjectModel::detached(&root)),
                root,
                sdk_root,
                profile,
                budget,
                cancel.expect("a stopped construction has a token"),
                observer,
            ));
        }
        let project = match ProjectModel::discover_with_error_with_cancellation(&root, &cancelled) {
            Ok(Some(project)) => Arc::new(project),
            // Discovery observed the token: there is no project to describe,
            // so the session is the detached one and `run` reports the
            // cancellation instead of a fabricated empty project.
            Ok(None) => {
                return Ok(CheckSession::stopped(
                    Arc::new(ProjectModel::detached(&root)),
                    root,
                    sdk_root,
                    profile,
                    budget,
                    cancel.expect("a stopped discovery has a token"),
                    observer,
                ));
            }
            Err(error) => {
                return Err(CheckError::Discovery {
                    path: root.clone(),
                    message: format!("{error:#}"),
                });
            }
        };
        let project = match &analysis_modules {
            Some(names) => Arc::new(project.as_ref().clone().retain_modules(names)),
            None => project,
        };
        let sdk = SdkModel::load_with_cancellation(&io, sdk_root.clone(), &cancelled);
        let Some(sdk) = sdk else {
            // The project was discovered; only the SDK scan stopped. The
            // empty model is not a decoded SDK, but `run` cancels before any
            // report reads it, so the shape never becomes an answer.
            return Ok(CheckSession::stopped(
                project,
                root,
                sdk_root,
                profile,
                budget,
                cancel.expect("a stopped SDK scan has a token"),
                observer,
            ));
        };
        // The successful path must carry the constructor's token into the
        // session too. `with_model` cannot take it (its public signature is the
        // hermetic constructor and has no cancel argument), so the token is
        // installed here — the same slot `with_cancellation` writes and the
        // only source `run`/`report_for` read. Without this line the token
        // would only reach the three stopped paths above, and a construction
        // that succeeded would run uncancellable.
        let mut session = CheckSession::with_model(project, Arc::new(sdk), profile, budget);
        session.cancel = cancel;
        session.observer = observer;
        Ok(session)
    }

    /// The session a cancelled construction returns.
    ///
    /// Its host is built from `project` (the detached empty model when
    /// discovery stopped, the real one when only the SDK scan did) and an
    /// empty SDK; the caller-spelled SDK root is preserved so the session
    /// reports what it was asked about, and the token is the run's own. The
    /// host's load is still the one `run` starts, and it stops at its first
    /// checkpoint, so the report is produced by the ordinary cancelled path.
    fn stopped(
        project: Arc<ProjectModel>,
        root: PathBuf,
        sdk_root: PathBuf,
        profile: CheckProfile,
        budget: LoadBudget,
        cancel: CancelToken,
        observer: Option<AttachedObserver>,
    ) -> CheckSession {
        let mut session =
            CheckSession::with_model(project, Arc::new(SdkModel::empty()), profile, budget);
        session.root = root;
        session.sdk_root = sdk_root;
        session.cancel = Some(cancel);
        session.observer = observer;
        session
    }

    /// A session over an already discovered project and SDK.
    ///
    /// The loader still reads the project's files from the filesystem through
    /// the production provider; only the *discovery* step is the caller's.
    /// This is the hermetic-test constructor (a caller-built model can name
    /// modules and `oh_modules` roots directly).
    pub fn with_model(
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
        profile: CheckProfile,
        budget: LoadBudget,
    ) -> CheckSession {
        let api_gate = ApiGate::of(profile, &sdk);
        CheckSession {
            root: project.root.clone(),
            sdk_root: sdk.root.clone(),
            host: AnalysisHost::new(project, sdk).with_load_budget(budget),
            profile,
            selection: hapx_project::config::SelectionRequest::default(),
            budget,
            targets: Vec::new(),
            checked_targets: Vec::new(),
            load: None,
            parallelism: batch::default_parallelism(),
            schedule: Vec::new(),
            planning_chunks: 0,
            peak_planning_modules: 0,
            planning_stats: [QueryStat::ZERO; QueryKind::COUNT],
            planning_provider_reads: 0,
            max_in_flight: 0,
            worker_threads: 0,
            joined_workers: 0,
            released_groups: 0,
            peak_group_targets: 0,
            cancel: None,
            worker_spawn: batch::WorkerSpawn::default(),
            observer: None,
            unreadable_inputs: BTreeSet::new(),
            inputs_truncated: false,
            reuse: None,
            carry_answers: false,
            reused_targets: 0,
            api_gate,
        }
    }

    /// Attach a presentation seam to an already built session.
    ///
    /// This is the run-phase attachment: the session did not observe its own
    /// construction, so [`run`](Self::run) announces `Loading` itself. The
    /// command uses [`new_observed`](Self::new_observed) instead, which also
    /// covers construction. The observer can change nothing but what a
    /// presentation sees.
    pub fn with_observer(mut self, observer: Arc<dyn CheckObserver>) -> CheckSession {
        self.observer = Some(AttachedObserver::new(observer));
        self
    }

    /// Attach, replace or clear the presentation seam of an already built
    /// session.
    ///
    /// Unlike [`with_observer`](Self::with_observer) this does not consume the
    /// session, so a long-lived owner (`hapx check --watch`) can present every
    /// round with the round's own observer. The seam stays presentation only:
    /// it cannot change what the run computes.
    pub fn set_observer(&mut self, observer: Option<Arc<dyn CheckObserver>>) {
        self.observer = observer.map(AttachedObserver::new);
    }

    /// The same session with an explicit scheduling bound: at most `bound`
    /// targets of one group are checked at once.
    ///
    /// The bound is a resource policy, not a claim about the answer — the
    /// report is byte-identical under every bound, including `1`, which is the
    /// serial walk this scheduler replaces. `0` is read as `1` and anything
    /// above [`MAX_PARALLELISM`] is read
    /// as the ceiling; the clamped
    /// value is what [`parallelism`](Self::parallelism) reports and what the run
    /// really uses, so a session asked for `100000` reports `64`, not `100000`.
    pub fn with_parallelism(mut self, bound: usize) -> CheckSession {
        self.parallelism = batch::normalize_bound(bound);
        self
    }

    /// Use an explicit engineering selection for the API-applicability stage.
    ///
    /// `hapx check` resolves `--product`/`--build-mode` (and a module target)
    /// before building the session; the LSP keeps the project default. The
    /// selection affects only the 8xxx applicability report — every other stage
    /// reads the project model directly.
    pub fn with_selection(
        mut self,
        selection: hapx_project::config::SelectionRequest,
    ) -> CheckSession {
        self.selection = selection;
        self
    }

    /// Apply an explicit session-wide `.ets` grammar selection.
    ///
    /// `None` keeps the project's own `arkTSVersion` decision. A value is the
    /// operator's explicit CLI override (`arkts` or `ets-static`) and replaces
    /// the source-root configuration the session discovered. Every later
    /// snapshot the session takes derives its `ParseConfig` from that one
    /// source root, so this is also what gives the two modes distinct parse
    /// cache identities for identical text.
    ///
    /// Call this immediately after construction, before the session loads or
    /// queries. Replacing a project on a host that already retired a generation
    /// is refused by the host; this method treats that as an internal invariant
    /// violation and panics rather than silently keeping the old mode.
    pub fn with_language_mode_override(mut self, mode: Option<LanguageMode>) -> CheckSession {
        let Some(mode) = mode else {
            return self;
        };
        let project = Arc::new(
            self.host
                .project()
                .clone()
                .with_language_mode_override(Some(mode)),
        );
        self.host
            .set_project(project)
            .expect("a newly constructed check host has no retired generation to admit");
        self
    }

    /// Configure the DevEco root the configuration schema adapter reads at load
    /// time. `None` (the default) leaves the registry empty: syntax, path,
    /// resource and name diagnostics still run, but no schema rule is claimed.
    pub fn with_schema_root(mut self, root: Option<PathBuf>) -> CheckSession {
        self.host = self.host.with_deveco_root(root);
        self
    }

    /// Replace the schema reader (a hermetic-test seam; production keeps
    /// [`crate::config_lang::FsSchemaReader`]).
    #[cfg(test)]
    pub fn with_schema_reader(
        mut self,
        reader: Arc<dyn crate::config_lang::SchemaReader>,
    ) -> CheckSession {
        self.host = self.host.with_schema_reader(reader);
        self
    }

    /// Drive the schema adapter with an explicit role plan (paired with
    /// [`with_schema_reader`](Self::with_schema_reader) in hermetic tests).
    #[cfg(test)]
    pub fn with_schema_plan(mut self, plan: Vec<crate::config_lang::RolePlan>) -> CheckSession {
        self.host = self.host.with_schema_plan(plan);
        self
    }

    /// The same session whose group workers are started through `spawn`.
    ///
    /// A unit-test seam only: the production API has no way to configure it, so
    /// the public contract cannot gain a "do not start threads" switch. It
    /// exists so the spawn-failure path — an OS that refuses a thread — is
    /// reachable deterministically, without changing `RLIMIT_NPROC` for the
    /// whole test process.
    #[cfg(test)]
    pub(crate) fn with_worker_spawn(mut self, spawn: batch::WorkerSpawn) -> CheckSession {
        self.worker_spawn = spawn;
        self
    }

    /// The same session with its host marked watcher-degraded before the run:
    /// a caller that shares a host with a watcher and knows the policy held
    /// observations must not let this run claim the whole project was checked.
    ///
    /// The flag is sticky across the run's own preload (a load does not apply
    /// the held events), so [`CheckReport::is_complete`] stays `false` and the
    /// report earns [`EXIT_INTERNAL`](crate::check::cli::EXIT_INTERNAL) until
    /// the watcher's own recovery (an explicit project reload) clears it.
    /// `false` is the default and the no-op case.
    pub fn with_watcher_degraded(mut self, degraded: bool) -> CheckSession {
        if degraded {
            self.host.mark_watcher_degraded();
        }
        self
    }

    /// Arm the carry table: every complete round retains what it proved, so a
    /// later [`run_prepared`](Self::run_prepared) can carry an unchanged
    /// target's answer instead of diagnosing it again.
    ///
    /// Only the long-lived watch needs this. A one-shot run has no next round
    /// to carry into and the proof costs one import walk over the project, so a
    /// session that is not armed never builds it.
    pub(crate) fn with_answer_carrying(mut self) -> CheckSession {
        self.carry_answers = true;
        self
    }

    /// The same session with a cancellation flag a caller owns.
    ///
    /// [`run`](Self::run) reads the token at the checkpoints the checker owns —
    /// throughout the project load, before planning, at every planning chunk,
    /// before each schedule group, before each target of a group, and at the
    /// stage boundaries inside one target's diagnosis ([`crate::cancel`]) — so
    /// a CLI can wire Ctrl-C to a run without the analysis library owning an
    /// operating system hook. A run the token stopped before it reached every
    /// target reports itself as cancelled ([`CheckReport::cancelled`]), which
    /// is an incomplete report: the exit code is
    /// [`EXIT_INTERNAL`](crate::check::EXIT_INTERNAL), never `0`.
    ///
    /// This call cannot cancel construction that already happened. A caller
    /// that wants a stop during discovery or the SDK scan to be observed must
    /// pass the token to [`new_with_cancellation`](Self::new_with_cancellation)
    /// instead; a session constructed by [`new`](Self::new) has already walked
    /// the tree and scanned the SDK by the time this method returns.
    ///
    /// Nothing else about the run changes: a token that is never set produces
    /// the same report, byte for byte, as a session built without this call.
    /// A cancellation that arrives during the project load is answered at the
    /// loader's next checkpoint, which is what keeps a large project from being
    /// read to the end after the user asked it to stop — see [`crate::cancel`].
    ///
    /// [`EXIT_INTERNAL`]: crate::check::EXIT_INTERNAL
    pub fn with_cancellation(mut self, cancel: CancelToken) -> CheckSession {
        self.cancel = Some(cancel);
        self
    }

    /// The scheduling bound this session checks with: the configured bound
    /// after the documented normalization (`0` as `1`, above
    /// [`MAX_PARALLELISM`] as the
    /// ceiling). This is the value the run really uses — never the raw number
    /// a caller passed to [`with_parallelism`](Self::with_parallelism).
    pub fn parallelism(&self) -> usize {
        self.parallelism
    }

    /// The profile this session diagnoses with.
    pub fn profile(&self) -> CheckProfile {
        self.profile
    }

    /// The project root every display path is relative to.
    pub fn project_root(&self) -> &Path {
        &self.root
    }

    /// The SDK root the session was built with, exactly as the caller spelled
    /// it (the model preserves it even when it is not a directory).
    pub fn sdk_root(&self) -> &Path {
        &self.sdk_root
    }

    /// The SDK model this session's host was built with.
    pub fn sdk_model(&self) -> &Arc<SdkModel> {
        self.host.sdk_model()
    }

    /// The input provider this session's host reads through.
    pub fn loader_io(&self) -> &Arc<dyn crate::base_db::LoaderIo> {
        self.host.loader_io()
    }

    /// The declaration roots of this session's SDK model, in precedence order.
    ///
    /// A watch uses these to subscribe the actual declaration trees (rather
    /// than the whole installation) once the model exists.
    pub fn sdk_declaration_roots(&self) -> Vec<PathBuf> {
        self.host
            .sdk_model()
            .declaration_roots()
            .into_iter()
            .map(Path::to_path_buf)
            .collect()
    }

    /// A digest of the declaration content this session's SDK model indexed.
    ///
    /// See [`sdk_content_generation`](crate::check::workspace::sdk_content_generation);
    /// this is the environment identity a long-lived workspace records, so a
    /// same-path replacement is visible to the caller that compares workspaces.
    pub fn sdk_content_generation(&self) -> String {
        crate::check::workspace::sdk_content_generation(
            self.host.sdk_model().as_ref(),
            self.host.loader_io().as_ref(),
        )
    }

    /// Whether the SDK model **indexed packages**. `false` means the model
    /// holds no package at all, so the API-gated rules stay silent and every
    /// SDK import is unresolved; [`sdk_root_is_dir`](Self::sdk_root_is_dir)
    /// says whether that is because the root is not a directory or because the
    /// directory declares nothing. The CLI announces the reason; a report
    /// stays complete in both cases (see [`ApiGate::Unavailable`]).
    pub fn sdk_available(&self) -> bool {
        self.host.snapshot().sdk.is_available()
    }

    /// Whether the SDK root was a readable directory when the session was
    /// built; meaningful together with [`sdk_available`](Self::sdk_available).
    pub fn sdk_root_is_dir(&self) -> bool {
        self.host.snapshot().sdk.root_is_dir()
    }

    /// The API level the SDK declared, or `None` when none was readable.
    ///
    /// `Some` with [`sdk_available`](Self::sdk_available) false is impossible:
    /// a level is only read from a tree that declared a package.
    pub fn sdk_compile_level(&self) -> Option<u32> {
        self.host.snapshot().sdk.compile_sdk_level()
    }

    /// The targets the last [`run`](Self::run) enumerated, in loader order
    /// (normalized absolute paths, sorted).
    pub fn targets(&self) -> &[PathBuf] {
        &self.targets
    }

    /// The targets the last run actually checked, in loader order.
    pub fn checked_targets(&self) -> &[PathBuf] {
        &self.checked_targets
    }

    /// The last load's report, or `None` before the first
    /// [`run`](Self::run).
    pub fn load_report(&self) -> Option<&LoadReport> {
        self.load.as_ref()
    }

    /// The read budget this session loads with.
    pub fn budget(&self) -> LoadBudget {
        self.budget
    }

    /// The last [`run`](Self::run)'s schedule: one entry per strongly-connected
    /// component of the module dependency graph restricted to the check
    /// targets, in the documented dependency-first order (ties by the path of
    /// the group's first target). Empty before the first run.
    ///
    /// A group is the unit of parallelism and of release, so the schedule is
    /// also the answer to "which targets may be checked at once, and what may
    /// be released when they are done". See [`crate::check::schedule`] for the
    /// order, and for why a cycle is a legal — indeed the expected — group.
    pub fn schedule(&self) -> Vec<ScheduleGroup> {
        self.schedule.clone()
    }

    /// The high-water mark of targets checked at the same instant, over the
    /// last [`run`](Self::run).
    ///
    /// Never above [`parallelism`](Self::parallelism): a group spawns
    /// `min(bound, group size)` workers and no more, and each worker occupies
    /// one slot for the whole group. It reaches `min(bound, |group|)` for every
    /// group that spawned a worker set, before the group's first target is
    /// claimed: the set rendezvouses at a gate that opens only once every worker
    /// has arrived, so the width is structural rather than a property of how the
    /// machine scheduled the threads. Zero before
    /// the first run.
    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    /// How many workers checked at least one target of the widest group of the
    /// last [`run`](Self::run): the observation that
    /// [`max_in_flight`](Self::max_in_flight) is a width and not a declaration.
    /// Zero before the first run.
    ///
    /// A group at least as wide as its worker set checks every worker at least
    /// once *structurally* — each worker's first target is its own index, not a
    /// draw from the shared queue — so this number is `min(bound, |group|)` on
    /// such a group without depending on scheduling.
    pub fn worker_threads(&self) -> usize {
        self.worker_threads
    }

    /// The largest worker set that **rendezvoused** before its group's first
    /// target was claimed, over the last [`run`](Self::run).
    ///
    /// A worker joins the rendezvous when the gate releases it with the whole
    /// worker set in flight, before any target of the group is claimed (see
    /// [`crate::check::batch`]); this counts the workers of the widest group that
    /// were released. The gate opens only once every worker of the set has
    /// arrived, so this is `min(bound, |group|)` for every group that spawned a
    /// worker set, and `0` when no group needed one — every group was serial —
    /// or when the rendezvous call does not run at all.
    ///
    /// The number is produced by the rendezvous itself, so it cannot report a
    /// width nothing observed: a build whose workers never meet reports `0`, and
    /// one whose gate released the set reports exactly the width the group was
    /// checked at — never more than [`worker_threads`](Self::worker_threads).
    /// Zero before the first run.
    pub fn joined_workers(&self) -> usize {
        self.joined_workers
    }

    /// How many group workspaces the last [`run`](Self::run) released.
    ///
    /// Every group opens exactly one workspace and dropping it is the release:
    /// after a run this equals [`schedule`](Self::schedule)`().len()`. Nothing
    /// analysis-derived — no CST, no body, no inference — crosses that
    /// boundary; see [`crate::check::batch`].
    pub fn released_groups(&self) -> usize {
        self.released_groups
    }

    /// The high-water mark of per-target answers one group workspace held at
    /// once, over the last [`run`](Self::run).
    ///
    /// Bounded by the largest group, so it is strictly below
    /// [`targets`](Self::targets)`().len()` whenever the schedule has more
    /// than one group: a run never holds the whole project's answers at the
    /// same moment. Zero before the first run.
    pub fn peak_group_targets(&self) -> usize {
        self.peak_group_targets
    }

    /// How many planning chunks the last [`run`](Self::run) scheduled in, and
    /// the high-water mark of modules one planning graph held at once.
    ///
    /// The schedule is read through a module graph that memoizes what it reads
    /// per target — the target's import bindings only, since the planner reads
    /// nothing else of a module — so planning walks the targets in chunks of
    /// [`crate::check::schedule::PLANNING_CHUNK_TARGETS`] and drops each
    /// chunk's graph before opening the next. The peak is therefore never above
    /// that constant, and a project larger than it is never resident in full.
    /// Both are zero before the first run, and for a load that published
    /// nothing at all: with nothing to read, no graph is built and the schedule
    /// is the flat path order.
    pub fn planning_chunks(&self) -> usize {
        self.planning_chunks
    }

    /// The high-water mark of modules alive at once while planning the last
    /// [`run`](Self::run)'s schedule; see
    /// [`planning_chunks`](Self::planning_chunks).
    pub fn peak_planning_modules(&self) -> usize {
        self.peak_planning_modules
    }

    /// What planning recomputed for one [`QueryKind`], counted at the planning
    /// boundary of the last [`run`](Self::run): after the schedule was built
    /// and before any group checked a target.
    ///
    /// This is the attribution seam for planning's cost, not an answer. The
    /// snapshot a run plans on is created inside the run, so its counters are
    /// gone by the time `run` returns; this copy is taken at the boundary
    /// instead (the same reason [`peak_planning_modules`](Self::peak_planning_modules)
    /// is captured there). Nothing in the checker reads it, and it is zero for
    /// every kind before the first run.
    ///
    /// A planning pass over a project's published targets reports one
    /// [`ModuleImports`](QueryKind::ModuleImports) execution per planned target
    /// and **zero** [`ItemTree`](QueryKind::ItemTree),
    /// [`DefMap`](QueryKind::DefMap) and
    /// [`ModuleGraphLoad`](QueryKind::ModuleGraphLoad) executions: the planner
    /// reads each target's import bindings through the snapshot's parse entry
    /// point and lowers nothing else.
    pub fn planning_stat(&self, kind: QueryKind) -> QueryStat {
        self.planning_stats[kind.index()]
    }

    /// Every kind's planning stat, in [`QueryKind::ALL`] order; see
    /// [`planning_stat`](Self::planning_stat).
    pub fn planning_stats(&self) -> [QueryStat; QueryKind::COUNT] {
        self.planning_stats
    }

    /// Reads planning performed through the loader provider, counted at the
    /// same boundary as [`planning_stat`](Self::planning_stat).
    ///
    /// What this number's guarantee is about is **what planning resolves**, not
    /// the number being zero: planning reads no target the bounded load left
    /// unpublished (the per-target gate in [`crate::check::schedule::plan`]),
    /// and it resolves only specifiers the load's own extraction reported
    /// ([`planner_specifiers`]), which are the ladders the load probed and
    /// published. Planning runs on [`crate::analysis::ModuleGraph`], whose view
    /// is the snapshot's frozen inputs with **no provider seam**
    /// (`R1-NO-QUERY-IO`), so the planning loop cannot read at all — every
    /// shape, including a load truncated by the directory budget, leaves this
    /// `0`.
    ///
    /// A **package** specifier whose entry probe needs a directory listing the
    /// load's directory budget refused therefore contributes no edge: the
    /// planner has no listing to walk and does not go to the provider for one.
    /// The cut is not silent — it is the load's own
    /// [`LoadReport::truncated`]/[`InputCompleteness`] state, and the targets
    /// the load did publish are still planned;
    /// `tests/checker/planning.rs::a_truncated_package_listing_is_observable_but_planning_reads_nothing`
    /// pins both halves.
    ///
    /// It is deliberately not [`provider_reads`](Self::provider_reads), which
    /// describes the *current* snapshot — a snapshot taken after a run starts
    /// with a fresh read memo, so it can only ever report the reads of the
    /// queries made on it, and answers `0` however much a run read.
    ///
    /// [`planner_specifiers`]: crate::analysis::module_graph::ModuleImports::planner_specifiers
    /// [`LoadReport::truncated`]: crate::analysis::loader::LoadReport::truncated
    /// [`InputCompleteness`]: crate::analysis::snapshot::InputCompleteness
    pub fn planning_provider_reads(&self) -> usize {
        self.planning_provider_reads
    }

    /// Capture the current state. A snapshot taken after
    /// [`run`](Self::run) answers every query from the frozen inputs, so
    /// [`AnalysisSnapshot::provider_reads`] is 0 until a query misses.
    pub fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    /// Reads performed through the provider by the snapshot this session would
    /// hand out now: 0 means every answer comes from frozen inputs.
    pub fn provider_reads(&self) -> usize {
        self.snapshot().provider_reads()
    }

    /// The interned id of a file the session's file table holds, if any.
    pub fn file_id_for_path(&self, path: &Path) -> Option<FileId> {
        self.snapshot().file_id_for_path(path)
    }

    /// Preload the project and diagnose every enumerated target.
    ///
    /// The load is one bounded, atomic input transaction (roadmap R1): the
    /// enumeration and the import closure it reads become visible together, so
    /// every diagnosis below is answered from frozen inputs. The returned
    /// report is the honest self-report of that load — see
    /// [`CheckReport::is_complete`].
    ///
    /// What happens between the load and the report is the schedule: the
    /// targets are planned into module-SCC groups
    /// ([`schedule`](Self::schedule)), the groups run in order with each
    /// group's targets spread over at most [`parallelism`](Self::parallelism)
    /// workers, and each group's workspace is released before the next group
    /// opens. See [`crate::check::schedule`] and [`crate::check::batch`].
    ///
    /// A session given a [`CancelToken`] ([`with_cancellation`], or
    /// [`new_with_cancellation`](Self::new_with_cancellation) for the
    /// construction phase too) reads it at those boundaries: inside discovery
    /// and the SDK scan of the cancelling constructor, before and throughout
    /// the project load, before planning, per planning chunk, before each group,
    /// before each target, and at the stage boundaries of one target's
    /// diagnosis. A cancelled run still returns a report — the diagnostics it
    /// collected, `cancelled: true`, and a shortfall between `checked` and
    /// `targets` — because "I was stopped" is an answer a caller must be able
    /// to render, and because the exit code follows the report. A token set
    /// while the project is loading stops the load at the loader's own
    /// checkpoint: no generation is published, and the target set the report
    /// counts is the enumeration the load reached before the stop (see
    /// [`load_report`](Self::load_report)). A target whose own diagnosis was
    /// stopped is left unclaimed, so it is cancellation and never
    /// [`unreadable`](CheckReport::unreadable).
    ///
    /// [`with_cancellation`]: Self::with_cancellation
    pub fn run(&mut self) -> CheckReport {
        if let Some(report) = self.torn_guard() {
            return report;
        }
        // The load boundary: this is the preload the constructor's
        // `Initializing` phase has not covered yet. A presentation sees
        // `Loading` before the loader reads anything.
        self.announce(CheckPhase::Loading);
        let load = match self.load_project() {
            Ok(load) => load,
            Err(error) => return self.load_refusal_report(error),
        };
        self.adopt_load(&load);
        // An enumeration proves a **new** target set, so it diagnoses every
        // target: carrying an answer across it would claim a proof this round
        // did not make.
        self.report_for(&load, false)
    }

    /// Make one load the session's current input facts.
    ///
    /// A load is the only step that re-reads the whole plan, so it is the only
    /// one that can prove an input readable again or replace the failure set:
    /// its own report is the new truth about what the table can vouch for.
    fn adopt_load(&mut self, load: &ProjectLoad) {
        self.targets = load.targets.clone();
        self.load = Some(load.report.clone());
        self.unreadable_inputs = load
            .report
            .failures
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        self.inputs_truncated = load.report.truncated;
    }

    /// Publish one watcher batch over the inputs this session already holds.
    ///
    /// The reads are the batch's own — the changed paths, the parent listings
    /// the loader re-observes and any import the published text newly names —
    /// and nothing else. The host's transaction publishes them atomically, so a
    /// batch that fails half-way leaves the previous generation answering.
    ///
    /// This is **not** a project load: the target set stays the one the last
    /// enumeration proved. A batch that can move that set (a source creation or
    /// deletion, a manifest, a dependency tree) must reach
    /// [`run`](Self::run) instead, which re-enumerates; the classification is
    /// [`crate::check::workspace`]'s, not this method's.
    pub(crate) fn apply_changes(&mut self, changes: &[WatchedChange]) -> WatchedChangeReport {
        // The batch is this round's read boundary, so a presentation sees
        // `Loading` before the loader touches the disk.
        self.announce(CheckPhase::Loading);
        let report = self.host.apply_watched_changes(changes);
        // The batch re-observed every path it named, so it is the newer word on
        // whether that input is readable: a successful re-read clears the
        // failure, a failed one records it, and a deletion is an established
        // absence rather than an unreadable input.
        let named: BTreeSet<&Path> = changes.iter().map(|change| change.path.as_path()).collect();
        self.unreadable_inputs
            .retain(|path| !named.contains(path.as_path()));
        self.unreadable_inputs
            .extend(report.load.failures.iter().map(|(path, _)| path.clone()));
        // A truncated batch walk is a fact only a full load can clear, exactly
        // like a truncated enumeration.
        self.inputs_truncated |= report.load.truncated;
        report
    }

    /// Whether the host's last publication step did not return.
    ///
    /// A `true` answer means the host may be half-written, so this session must
    /// not snapshot it again: [`run`](Self::run) and
    /// [`run_prepared`](Self::run_prepared) answer
    /// [`torn_report`](Self::torn_report) instead. The workspace discards such
    /// a session and opens a new one; see
    /// [`crate::check::workspace::CheckWorkspace`].
    pub(crate) fn host_is_torn(&self) -> bool {
        self.host.publication_state() == PublicationState::Torn
    }

    /// Arm the host's injected torn publication for the next publication step.
    ///
    /// Test-only, and the seam the host already exposes: it is how the workspace
    /// test drives a genuine torn host rather than a hand-set flag.
    #[cfg(test)]
    pub(crate) fn inject_publication_failure(&mut self) {
        self.host.inject_publication_failure();
    }

    /// The report a torn host can still make honestly.
    ///
    /// It reads no snapshot: the target set is the last enumeration's count, and
    /// nothing is claimed as checked or diagnosed. `internal_failure` carries
    /// `reason`, so the report is incomplete, the exit code is
    /// [`EXIT_INTERNAL`](crate::check::EXIT_INTERNAL), and no caller can read it
    /// as a clean round over the old snapshot.
    pub(crate) fn torn_report(&self, reason: &str) -> CheckReport {
        CheckReport {
            profile: self.profile,
            targets: self.targets.len(),
            checked: 0,
            unreadable: Vec::new(),
            truncated: false,
            failures: 0,
            api_gate: self.api_gate,
            watcher_degraded: false,
            cancelled: self.is_cancelled(),
            internal_failure: Some(reason.to_owned()),
            load_refusal: None,
            issues: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Answer a torn host instead of snapshotting it.
    ///
    /// The host's own contract is the reason: a snapshot taken after a
    /// publication step unwound may publish half-written state, which is worse
    /// than reporting that the round could not answer.
    fn torn_guard(&self) -> Option<CheckReport> {
        self.host_is_torn()
            .then(|| self.torn_report(TORN_PUBLICATION_REASON))
    }

    /// Report over the snapshot the host already published, without a load.
    ///
    /// `batch` is the watcher batch this round applied, when there was one: its
    /// own read facts join the last enumeration's, so a failed or truncated
    /// batch read makes **this** round incomplete instead of inheriting the
    /// previous clean claim. Everything else — targets, checked, unreadable,
    /// schedule, observer, cancellation, work counters — is reset by the same
    /// [`report_for`](Self::report_for) path a one-shot run uses, which is what
    /// keeps an incremental round and a fresh session answering the same
    /// question.
    ///
    /// This is the only entry that may **carry** an answer: the target set is
    /// the one the last enumeration proved, and the previous round's proof is
    /// compared with this round's published inputs target by target
    /// ([`carried_answers`](Self::carried_answers)). A batch whose own read
    /// failed or was truncated carries nothing — the input it names has no
    /// newer text to prove, and a stale answer is exactly what this must not
    /// present as this round's.
    ///
    /// The enumeration's own facts are inherited, so the caller owes the
    /// precondition [`crate::check::workspace::CheckWorkspace::classify`]
    /// enforces: the last load neither failed nor truncated. A stale failure
    /// describes an input this round never read, and inheriting it would keep
    /// the report incomplete after the event that repaired the input; a caller
    /// that cannot prove the enumeration clean must use [`run`](Self::run).
    pub(crate) fn run_prepared(&mut self, batch: Option<&WatchedChangeReport>) -> CheckReport {
        if let Some(report) = self.torn_guard() {
            return report;
        }
        let mut load = ProjectLoad {
            targets: self.targets.clone(),
            report: self.load.clone().unwrap_or_default(),
            terminal: crate::analysis::loader::ProjectLoadTerminal::Published,
        };
        let mut carry = true;
        if let Some(batch) = batch {
            load.report
                .failures
                .extend(batch.load.failures.iter().cloned());
            load.report.provider_files += batch.load.provider_files;
            load.report.provider_dirs += batch.load.provider_dirs;
            load.report.provider_dir_pages += batch.load.provider_dir_pages;
            load.report.truncated |= batch.load.truncated;
            carry = batch.load.failures.is_empty() && !batch.load.truncated;
        }
        self.report_for(&load, carry)
    }

    /// Whether the session's token is already set.
    ///
    /// A workspace reads it before starting a batch it would otherwise read
    /// from disk: a cancelled round must not publish a batch it cannot report.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
    }

    /// Whether the published inputs are proven: every read the last load and
    /// batch attempted succeeded and the walk was not cut by the budget.
    ///
    /// A workspace reads this as the condition for reusing the target set: an
    /// unproven input is a fact only a full load can settle, and a check round
    /// must never answer from a table it knows is missing something.
    pub(crate) fn inputs_proven(&self) -> bool {
        self.unreadable_inputs.is_empty() && !self.inputs_truncated
    }

    /// Targets the last round carried instead of diagnosing.
    ///
    /// Measurement only — the carried answers are diagnosed answers, so the
    /// report counts them exactly as a diagnosis would. `0` for a round that
    /// diagnosed every target, and for a session that has not run.
    pub fn reused_targets(&self) -> usize {
        self.reused_targets
    }

    /// The previous round's answers for every target this round's changes
    /// cannot reach, when the previous round proved enough to carry them.
    ///
    /// The proof is a conjunction, and any missing term answers `None` — which
    /// means "diagnose every target":
    ///
    /// * the previous round was **complete**, so its answers are the ones a
    ///   fresh session over that disk state would have produced;
    /// * the profile, the target set and the snapshot-wide completeness facts
    ///   are unchanged;
    /// * no input is unproven and the run is not already cancelled;
    /// * the published input table's **shape** did not move (a file or a
    ///   directory listing appeared or disappeared, an absence changed);
    /// * no moved input can carry the project-wide augmentation fact, whose
    ///   reach no import edge describes;
    /// * every moved input is a published **source**, not a manifest, resource
    ///   or configuration input.
    ///
    /// What remains is a set of moved sources. A target is diagnosed when it is
    /// one of them or when the import relation lets it read one of them,
    /// transitively; every other target carries its previous answer, which is
    /// current because every input its diagnosis read is byte-identical to the
    /// text that answer was computed from.
    fn carried_answers(
        &self,
        previous: &RoundReuse,
        snapshot: &AnalysisSnapshot,
        targets: &[PathBuf],
        moved: &BTreeSet<PathBuf>,
    ) -> Option<BTreeMap<PathBuf, Arc<Vec<CheckDiagnostic>>>> {
        if previous.profile != self.profile
            || previous.targets != targets
            || previous.answers.len() != targets.len()
            || !self.inputs_proven()
            || self.is_cancelled()
            || (
                snapshot.project_inputs_complete(),
                snapshot.sdk_ambient_complete(),
            ) != previous.completeness
        {
            return None;
        }
        if moved.is_empty() {
            // Nothing's content moved, so every answer is still the current
            // one — the round publishes no new text and diagnoses nothing.
            return Some(
                previous
                    .answers
                    .iter()
                    .map(|(path, answer)| (path.clone(), Arc::clone(answer)))
                    .collect(),
            );
        }
        let inputs = snapshot.inputs();
        let unprovable = moved.iter().any(|path| {
            // A moved input that is not published source text is a manifest, a
            // resource or a configuration input: a project-level fact this
            // relation does not describe.
            inputs
                .file(path)
                .is_none_or(|input| input.language.is_none())
                || previous.global_candidates.contains(path)
                || crate::analysis::BuiltinAugmentations::moves_project_fact(
                    path,
                    snapshot.text_for_path(path).as_deref(),
                )
        });
        if unprovable {
            return None;
        }
        let affected = input_dependents(&previous.edges, moved);
        Some(
            previous
                .answers
                .iter()
                .filter(|(path, _)| !affected.contains(*path))
                .map(|(path, answer)| (path.clone(), Arc::clone(answer)))
                .collect(),
        )
    }

    /// Hand this round's proof to the next one, or drop it when the round did
    /// not prove one.
    ///
    /// Only a complete report is a proof: an incomplete one has a target with
    /// no answer, an unproven input or a cancellation, and none of those may be
    /// carried.
    ///
    /// The proof is **patched** when this round had a usable one and the input
    /// table's shape did not move: only the moved files' own entries can have
    /// changed (an unchanged importer's edges are a function of its own text),
    /// so the three facts of those files are rewritten from the snapshot the
    /// round ended on and everything else is kept. A round with no usable proof
    /// — the first round, a rebuild, a shape change — rebuilds the whole
    /// relation instead. Either way the relation describes the text the next
    /// round will read; a relation the snapshot cannot answer for is not
    /// retained at all.
    fn retain_reuse(
        &mut self,
        snapshot: &AnalysisSnapshot,
        targets: &[PathBuf],
        answers: BTreeMap<PathBuf, Arc<Vec<CheckDiagnostic>>>,
        report: &CheckReport,
        previous: Option<RoundReuse>,
        moved: Option<&BTreeSet<PathBuf>>,
    ) {
        if !self.carry_answers {
            return;
        }
        if !report.is_complete() || answers.len() != targets.len() {
            self.reuse = None;
            return;
        }
        let completeness = (
            snapshot.project_inputs_complete(),
            snapshot.sdk_ambient_complete(),
        );
        // Patch the round's own proof when it had one and the shape held: this
        // is what keeps a carried round's cost proportional to what moved
        // rather than to the project.
        if let (Some(mut previous), Some(moved)) = (previous, moved)
            && previous.profile == self.profile
            && previous.targets == targets
        {
            if !Self::patch_reuse(&mut previous, snapshot, moved) {
                self.reuse = None;
                return;
            }
            previous.answers = answers;
            previous.completeness = completeness;
            self.reuse = Some(previous);
            return;
        }
        let Some(edges) = schedule::input_edges(snapshot, &schedule::published_sources(snapshot))
        else {
            self.reuse = None;
            return;
        };
        let mut by_importer: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
        for (importer, imported) in edges {
            by_importer.entry(importer).or_default().insert(imported);
        }
        self.reuse = Some(RoundReuse {
            profile: self.profile,
            targets: targets.to_vec(),
            answers,
            inputs: InputRevisions::capture(snapshot),
            global_candidates: global_candidates(snapshot),
            edges: by_importer,
            completeness,
        });
    }

    /// Rewrite the proof's entries for the files whose content moved.
    ///
    /// Three facts describe a file: its content revision, whether its text can
    /// move the project-wide augmentation fact, and the files its own clauses
    /// name. Every one of them is a function of that file's text, so only the
    /// moved files' entries can have changed — an unchanged importer's edges
    /// are the edges it had, and a moved file's *incoming* edges live in the
    /// entries of files that did not move.
    ///
    /// `false` when the snapshot cannot answer for a moved file's imports: the
    /// caller then drops the proof instead of retaining a partial relation.
    fn patch_reuse(
        previous: &mut RoundReuse,
        snapshot: &AnalysisSnapshot,
        moved: &BTreeSet<PathBuf>,
    ) -> bool {
        let inputs = snapshot.inputs();
        for path in moved {
            if let Some(revision) = inputs.revision_of(path) {
                previous.inputs.files.insert(path.clone(), revision);
            }
            if crate::analysis::BuiltinAugmentations::moves_project_fact(
                path,
                snapshot.text_for_path(path).as_deref(),
            ) {
                previous.global_candidates.insert(path.clone());
            } else {
                previous.global_candidates.remove(path);
            }
            let Some(edges) = schedule::input_edges(snapshot, std::slice::from_ref(path)) else {
                return false;
            };
            previous.edges.remove(path);
            for (importer, imported) in edges {
                previous.edges.entry(importer).or_default().insert(imported);
            }
        }
        true
    }

    /// Announce one phase to the attached observer, if any.
    ///
    /// Phase events are emitted from the thread that really enters the phase.
    /// The event is a fact, not a decision: `self.observer` is only read.
    fn announce(&self, phase: CheckPhase) {
        if let Some(observer) = &self.observer {
            observer.arc().event(CheckEvent::PhaseStarted(phase));
        }
    }

    /// Load the project inputs for one run, through the host's **cancellable**
    /// build when this session has a token.
    ///
    /// The token reaches the load here and nowhere else: the host's stepped
    /// build owns the loader's checkpoints
    /// ([`AnalysisHost::begin_project_build_with_cancellation`]), and a
    /// cancelled build publishes nothing, so a run stopped during the load
    /// keeps whatever generation the host already served. A session with no
    /// token keeps the one-call synchronous path
    /// ([`AnalysisHost::preload_project`]) — the same build, with no predicate
    /// to consult.
    fn load_project(
        &mut self,
    ) -> Result<ProjectLoad, crate::analysis::host::GenerationPublishError> {
        let Some(token) = self.cancel.clone() else {
            return self.host.try_preload_project();
        };
        self.host
            .begin_project_build_with_cancellation(move || token.is_cancelled());
        self.host.try_run_project_build()
    }

    fn load_refusal_report(
        &self,
        error: crate::analysis::host::GenerationPublishError,
    ) -> CheckReport {
        CheckReport {
            profile: self.profile,
            targets: 0,
            checked: 0,
            unreadable: Vec::new(),
            truncated: false,
            failures: 0,
            api_gate: ApiGate::Unavailable,
            watcher_degraded: false,
            cancelled: self.is_cancelled(),
            internal_failure: Some(format!(
                "the project generation was not published because {error}"
            )),
            load_refusal: Some(error),
            issues: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Whether the load of the run now being folded was stopped by the token.
    ///
    /// The host records a cancelled partial load as `truncated` because the
    /// table it would have published is not the project's. At the report
    /// boundary that fact is already stated, and stated more precisely, by
    /// [`CheckReport::cancelled`], so [`CheckReport::truncated`] keeps its
    /// documented meaning — the **read budget** cut the load short — and the
    /// CLI's budget warning is not printed for a cancellation. The cost is
    /// that a load which was budget-truncated *and then* cancelled reports the
    /// cancellation only; the report is incomplete either way, and `cancelled`
    /// is the fact that decided it.
    fn load_was_cancelled(&self) -> bool {
        self.host.load_generation() == LoadGeneration::Cancelled
    }

    /// Diagnose one load result against the snapshot it produced, group by
    /// group.
    ///
    /// `carry` is true only for a prepared round — one that published a batch
    /// over the target set the last enumeration proved. It lets the round carry
    /// the previous round's answer for a target this round's changes cannot
    /// reach ([`carried_answers`](Self::carried_answers)); an enumeration passes
    /// false and diagnoses every target, because it proves a new target set.
    fn report_for(&mut self, load: &ProjectLoad, carry: bool) -> CheckReport {
        // The run's token travels with the snapshot the schedule and the
        // per-target diagnosis read, exactly as the LSP stamps a request's
        // token onto the snapshot a query answers from. It is the same flag
        // the group checkpoints read — one token, one decision — and it is
        // what lets `analysis::check::diagnostics` stop between its stages
        // instead of running a single file's whole pipeline after a stop.
        // A session with no token stamps nothing, so the no-token path is
        // unchanged byte for byte.
        let snapshot = self.host.snapshot();
        let snapshot = match &self.cancel {
            Some(token) => snapshot.with_cancellation(token.clone()),
            None => snapshot,
        };
        // The observer pipeline for this run: one bounded channel and one
        // coordinator thread over the whole schedule. The capacity is the
        // worker bound plus two, so a worker's single outstanding event always
        // fits while the coordinator drains; see `check::observer`. The sink is
        // closed explicitly after `RunFinished`, before this function returns.
        let sink = self.observer.as_ref().map(|observer| {
            EventSink::start(
                Arc::clone(observer.arc()),
                self.parallelism.saturating_add(2),
            )
        });
        if let Some(sink) = &sink {
            // The load is done: the target count is the one the report counts.
            sink.send(RunEvent::TargetsDiscovered(load.targets.len()));
            sink.send(RunEvent::PhaseStarted(CheckPhase::Planning));
        }
        // The proof the previous round left, and this round's move set against
        // it. Both are absent for an enumeration and for a round whose batch
        // read failed or was truncated (`carry`), because neither may carry an
        // answer: the proof is consumed here so this round's retention is the
        // only thing that can rebuild it.
        let previous = if carry { self.reuse.take() } else { None };
        let moved = previous
            .as_ref()
            .and_then(|previous| previous.inputs.moved(&snapshot));
        // The answers this round may carry, and the targets it therefore does
        // not schedule. A carried answer is the previous round's own, proven
        // current against this round's published inputs
        // ([`carried_answers`](Self::carried_answers)).
        let carried = match (&previous, moved.as_ref()) {
            (Some(previous), Some(moved)) => {
                self.carried_answers(previous, &snapshot, &load.targets, moved)
            }
            _ => None,
        };
        self.reused_targets = carried.as_ref().map_or(0, BTreeMap::len);
        let carried_paths: BTreeSet<&Path> = carried
            .as_ref()
            .map(|answers| answers.keys().map(PathBuf::as_path).collect())
            .unwrap_or_default();
        let scheduled: Vec<PathBuf> = load
            .targets
            .iter()
            .filter(|path| !carried_paths.contains(path.as_path()))
            .cloned()
            .collect();
        let plan = schedule::plan(
            &snapshot,
            &scheduled,
            self.cancel.as_ref().unwrap_or(&NEVER_CANCELLED),
        );
        let schedule = plan.groups;
        // The planning boundary: planning is done and no group has run, so the
        // snapshot's counters describe planning alone. Captured (never read by
        // a decision) for `planning_stat`/`planning_provider_reads`.
        self.planning_stats =
            std::array::from_fn(|index| snapshot.query_stat(QueryKind::ALL[index]));
        self.planning_provider_reads = snapshot.provider_reads();

        // Every answer is written into the slot of the target it belongs to,
        // and the report is assembled from the loader's own (sorted) target
        // order afterwards. The schedule decides *when* a target is checked,
        // never *where* its diagnostic lands in the report: the same disk state
        // produces the same report under every bound and every group order.
        let position: BTreeMap<&Path, usize> = load
            .targets
            .iter()
            .enumerate()
            .map(|(index, path)| (path.as_path(), index))
            .collect();
        // One slot per target, each carrying which fact holds for it. A slot
        // starts `Unclaimed` — what is true until a group claims the target —
        // so a target no group reached stays cancellation rather than becoming
        // an empty answer. A carried answer starts `Checked`: it *is* an answer,
        // and this round's slots are the same table either way.
        let mut slots: Vec<batch::SlotOutcome> = (0..load.targets.len())
            .map(|_| batch::SlotOutcome::Unclaimed)
            .collect();
        let mut carried_slots: Vec<usize> = Vec::new();
        if let Some(answers) = &carried {
            for (index, path) in load.targets.iter().enumerate() {
                if let Some(answer) = answers.get(path) {
                    slots[index] = batch::SlotOutcome::Checked(Arc::clone(answer));
                    carried_slots.push(index);
                }
            }
        }
        let releases = AtomicUsize::new(0);
        let mut max_in_flight = 0usize;
        let mut worker_threads = 0usize;
        let mut joined_workers = 0usize;
        let mut peak_group_targets = 0usize;
        // The token's state before the schedule opened, plus every group that
        // really stopped on it. This is tracked separately from the unclaimed
        // slots because a spawn failure also leaves slots unclaimed; those
        // slots mean "never attempted", not "cancelled".
        let mut cancelled = self.cancel.as_ref().is_some_and(CancelToken::is_cancelled);
        // An internal failure that made the run short of a complete report but
        // is neither cancellation nor a read failure. The spawn failure is the
        // one term here today; it is carried as the worded reason the report
        // and its stderr warning state.
        let mut internal_failure: Option<String> = None;

        if let Some(sink) = &sink {
            sink.send(RunEvent::PhaseStarted(CheckPhase::Checking));
        }
        // Every group borrows this handle; the workers clone nothing but the
        // channel sender, and the handle is dropped before the sink closes so
        // the coordinator can finish draining.
        let target_observer = sink.as_ref().map(EventSink::target_observer);

        for group in &schedule {
            // The group-level checkpoint: a run cancelled between two groups
            // does not open the next group at all, and no target of it is
            // claimed.
            if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                break;
            }
            let workspace = GroupWorkspace::new(
                &snapshot,
                &self.root,
                self.profile,
                group.targets().to_vec(),
                self.cancel.as_ref(),
                &releases,
                self.worker_spawn,
            )
            .with_selection(self.selection.clone())
            .with_observer(target_observer.as_ref());
            let batch::GroupOutcome {
                results,
                peak_in_flight,
                workers,
                joined,
                retained,
                abandoned,
                spawn_failure,
            } = workspace.run(self.parallelism);
            // The group-level partition and the per-slot states are the same
            // fact seen twice; the assertion keeps them from drifting.
            debug_assert_eq!(
                results
                    .iter()
                    .filter(|slot| **slot == batch::SlotOutcome::Unclaimed)
                    .count(),
                abandoned,
                "a group's abandoned count is exactly its unclaimed slots"
            );
            for (offset, slot) in results.into_iter().enumerate() {
                let Some(path) = group.targets().get(offset) else {
                    continue;
                };
                let Some(&index) = position.get(path.as_path()) else {
                    continue;
                };
                if let Some(dest) = slots.get_mut(index) {
                    *dest = slot;
                }
            }
            max_in_flight = max_in_flight.max(peak_in_flight);
            worker_threads = worker_threads.max(workers);
            joined_workers = joined_workers.max(joined);
            peak_group_targets = peak_group_targets.max(retained);
            // A group whose workers never all arrived because the OS refused
            // one was not cancelled: the token had nothing to do with it, and
            // the targets it left unclaimed were never attempted.
            if spawn_failure.is_none() && abandoned > 0 {
                cancelled = true;
            }
            if let Some(reason) = spawn_failure {
                internal_failure = Some(reason);
            }
            // The group is complete: its workspace — the group's targets, the
            // answers its workers collected, the workers themselves — is
            // released here, before the next group opens. `drop` is explicit
            // because it *is* the boundary, and it is what
            // `released_groups` counts.
            drop(workspace);
            // A worker set that could not start will not start for the next
            // group either. The report is already incomplete; opening another
            // group would only repeat the same failure and add noise.
            if internal_failure.is_some() {
                break;
            }
        }

        // No worker can send after this point: the scoped workers are joined
        // and the handle is dropped first, so the coordinator drains before the
        // final summary is queued.
        drop(target_observer);
        if let Some(sink) = &sink {
            sink.send(RunEvent::PhaseStarted(CheckPhase::Finalizing));
        }

        // A round the token stopped did not produce the answers it carried: the
        // previous round did. A cancelled report claims no answer this round did
        // not produce, so those slots return to "never attempted" — the same
        // fact a fresh session stopped at the same point reports — and the
        // table is not a proof for the next round.
        if cancelled {
            for index in &carried_slots {
                slots[*index] = batch::SlotOutcome::Unclaimed;
            }
            self.reused_targets = 0;
        }

        // A target whose text the session knows it could not read is not
        // checked from the text it *used* to have: a fresh session would find no
        // input and skip it, so this round reports the same read failure and
        // spends no diagnosis on a stale file. Slots the token stopped before
        // claiming are left alone — those mean "never attempted this round",
        // and relabelling them would claim a read that did not happen here.
        if !self.unreadable_inputs.is_empty() {
            let unreadable: BTreeSet<&Path> = self
                .unreadable_inputs
                .iter()
                .map(PathBuf::as_path)
                .collect();
            for (index, path) in load.targets.iter().enumerate() {
                if unreadable.contains(path.as_path())
                    && let Some(slot) = slots.get_mut(index)
                    && !matches!(slot, batch::SlotOutcome::Unclaimed)
                {
                    *slot = batch::SlotOutcome::Unreadable;
                }
            }
        }
        // The fold is per target, not per run: each slot carries its own fact,
        // so a claimed-but-unreadable target stays a read failure even when a
        // later target was never claimed because the token was set in between.
        // `internal_failure` tells the fold that the slots a missing worker set
        // left behind are not cancellation.
        self.checked_targets = load
            .targets
            .iter()
            .zip(&slots)
            .filter(|(_, slot)| matches!(slot, batch::SlotOutcome::Checked(_)))
            .map(|(path, _)| path.clone())
            .collect();
        // Every answer this round produced, taken before the fold consumes the
        // slots: the next round may carry the ones no change of this round can
        // reach. Taken unconditionally (an `Arc` clone per target) so the
        // retention decision stays where the report's terms are known.
        let answers: BTreeMap<PathBuf, Arc<Vec<CheckDiagnostic>>> = load
            .targets
            .iter()
            .zip(&slots)
            .filter_map(|(path, slot)| match slot {
                batch::SlotOutcome::Checked(diagnostics) => {
                    Some((path.clone(), Arc::clone(diagnostics)))
                }
                _ => None,
            })
            .collect();
        let summary = fold_slots(
            &self.root,
            &load.targets,
            slots,
            cancelled,
            internal_failure.is_some(),
        );
        let checked = summary.checked;
        let unreadable = summary.unreadable;
        let cancelled = summary.cancelled;
        let mut diagnostics = summary.diagnostics;
        // Stable sort on the documented key: path, then start offset (byte),
        // then code, then message. `sort_by` is stable, so diagnostics that
        // share all four keys keep the kernel's own order (its `finalize`
        // additionally breaks ties on the range end).
        diagnostics.sort_by(|a, b| {
            (&a.path, a.offset, a.code, &a.message).cmp(&(&b.path, b.offset, b.code, &b.message))
        });

        if let Some(sink) = &sink {
            sink.send(RunEvent::RunFinished(CheckSummary {
                targets: load.targets.len(),
                checked,
                unreadable: unreadable.len(),
                cancelled,
                internal_failure: internal_failure.is_some(),
            }));
        }
        if let Some(sink) = sink {
            sink.close();
        }

        self.planning_chunks = plan.planning_chunks;
        self.peak_planning_modules = plan.peak_planning_modules;
        self.schedule = schedule;
        self.max_in_flight = max_in_flight;
        self.worker_threads = worker_threads;
        self.joined_workers = joined_workers;
        self.released_groups = releases.load(Ordering::SeqCst);
        self.peak_group_targets = peak_group_targets;

        let report = CheckReport {
            profile: self.profile,
            targets: load.targets.len(),
            checked,
            unreadable,
            truncated: load.report.truncated && !self.load_was_cancelled(),
            failures: load.report.failures.len(),
            api_gate: self.api_gate,
            watcher_degraded: snapshot.input_completeness().watcher_degraded,
            cancelled,
            internal_failure,
            load_refusal: None,
            issues: snapshot
                .project
                .issues
                .iter()
                .map(|issue| CheckIssue {
                    severity: issue.severity,
                    message: issue.message.clone(),
                })
                .collect(),
            diagnostics,
        };
        // Retain the proof where the report's own terms decide it: a complete
        // report is the only one a later round may carry an answer from.
        self.retain_reuse(
            &snapshot,
            &load.targets,
            answers,
            &report,
            previous,
            moved.as_ref(),
        );
        report
    }
}

/// The report terms one run's per-target slot table folds into.
struct SlotSummary {
    checked: usize,
    unreadable: Vec<String>,
    cancelled: bool,
    diagnostics: Vec<CheckDiagnostic>,
}

/// Every path that can read one of `moved`'s files through `edges`, `moved`
/// itself included.
///
/// `edges` is importer → imported, so the walk follows it **backwards**: a
/// target's diagnosis reads its own text and the surface of everything its
/// import relation reaches, which is exactly the set of paths that reach it
/// along `edges`. The walk is a plain BFS over the reversed relation; a cycle
/// (ArkTS projects have them) terminates because `reached` grows monotonically.
fn input_dependents(
    edges: &BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    moved: &BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    let mut importers: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
    for (importer, imported) in edges {
        for path in imported {
            importers
                .entry(path.as_path())
                .or_default()
                .push(importer.as_path());
        }
    }
    let mut reached: BTreeSet<PathBuf> = moved.clone();
    let mut queue: Vec<&Path> = moved.iter().map(PathBuf::as_path).collect();
    while let Some(path) = queue.pop() {
        for importer in importers.get(path).map(Vec::as_slice).unwrap_or_default() {
            if reached.insert(importer.to_path_buf()) {
                queue.push(importer);
            }
        }
    }
    reached
}

/// The published inputs whose text can move the project-wide augmentation
/// fact ([`crate::analysis::builtin_augmentations`]).
///
/// That fact is the pipeline's one input-derived project-wide fact: it merges
/// the built-in interface members every published `.ets`/`.ts` text declares,
/// and an unreadable input or a candidate's parse error makes it incomplete. A
/// change to one of these texts can therefore move an answer that no import
/// edge relates to it — which is why a round that changed one carries nothing.
fn global_candidates(snapshot: &AnalysisSnapshot) -> BTreeSet<PathBuf> {
    snapshot
        .inputs()
        .file_paths()
        .filter(|path| {
            crate::analysis::BuiltinAugmentations::moves_project_fact(
                path,
                snapshot.text_for_path(path).as_deref(),
            )
        })
        .cloned()
        .collect()
}

/// Fold one run's per-target slot table into the report's counts, target by
/// target.
///
/// Each slot carries its own fact, so this fold never
/// consults a run-global cancellation term to decide what an individual empty
/// slot means. That matters for a group cancelled part-way: an earlier
/// claimed-but-unreadable target stays a read failure in
/// [`CheckReport::unreadable`], while a later target the token stopped before
/// it was claimed is cancellation only — never clean, never unreadable.
/// `cancelled_observed` is the token's state before the schedule opened, plus
/// every group that really stopped on it, the one cancellation that leaves no
/// `Unclaimed` slot behind when the target set is empty and the one a spawn
/// failure must not overwrite. `spawn_failed` says an internal failure already
/// explains the unclaimed slots, so they must not be relabelled as
/// cancellation: a target a worker set never started for was not "stopped by
/// the user", and saying so would name the wrong cause in the report.
fn fold_slots(
    root: &Path,
    targets: &[PathBuf],
    slots: Vec<batch::SlotOutcome>,
    cancelled_observed: bool,
    spawn_failed: bool,
) -> SlotSummary {
    let mut summary = SlotSummary {
        checked: 0,
        unreadable: Vec::new(),
        cancelled: cancelled_observed,
        diagnostics: Vec::new(),
    };
    for (path, slot) in targets.iter().zip(slots) {
        match slot {
            batch::SlotOutcome::Checked(found) => {
                summary.checked += 1;
                // The slot and a pending observation event may still share the
                // batch; without an observer (or once the coordinator dropped
                // it) this is the only owner and no copy happens.
                summary
                    .diagnostics
                    .extend(Arc::try_unwrap(found).unwrap_or_else(|shared| shared.to_vec()));
            }
            // A read failure that really happened: reported even when the run
            // was cancelled later, because this target *was* asked about.
            batch::SlotOutcome::Unreadable => {
                summary.unreadable.push(batch::display_path(root, path));
            }
            // Never asked about: cancellation, unless the internal failure is
            // what kept the worker set from starting.
            batch::SlotOutcome::Unclaimed if !spawn_failed => summary.cancelled = true,
            batch::SlotOutcome::Unclaimed => {}
        }
    }
    summary
}

/// The token a session with no cancellation uses: never cancelled, and shared
/// by every such session, so "no token" needs no branch of its own at the
/// schedule boundary.
static NEVER_CANCELLED: CancelToken = CancelToken::never_cancelled();

impl CancelToken {
    /// A token that is never cancelled, usable in a `static`.
    ///
    /// The flag lives in a `static` and nothing ever stores into it, which is
    /// exactly what [`CancelToken::from_static`] describes.
    const fn never_cancelled() -> CancelToken {
        CancelToken::from_static(&NEVER_CANCELLED_FLAG)
    }
}

/// The flag [`NEVER_CANCELLED`] reads. `static mut` is not needed and not
/// wanted: nothing ever writes to it.
static NEVER_CANCELLED_FLAG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A [`CheckReport`] under construction, for the checker's own unit tests.
///
/// A [`CheckSession`] is the only production path to a [`CheckReport`], and it
/// is deliberately the only one: what a run produces depends on the disk, and a
/// report must not be something a caller can spell. The checker's renderers
/// still have to be exercised against shapes no fixture can reach — an empty
/// run, a run whose only interesting term is the API gate, two codes that share
/// one number — and a renderer test that had to build a filesystem to name those
/// facts would be testing the fixture instead.
///
/// Every term starts at the value a complete, empty `SyntaxOnly` run has, so a
/// test states only what it is about, and [`CheckReport::is_complete`] still
/// computes completeness from the terms set here rather than taking it.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct CheckReportBuilder {
    report: CheckReport,
}

#[cfg(test)]
impl CheckReportBuilder {
    pub(crate) fn new(profile: CheckProfile) -> CheckReportBuilder {
        CheckReportBuilder {
            report: CheckReport {
                profile,
                targets: 0,
                checked: 0,
                unreadable: Vec::new(),
                truncated: false,
                failures: 0,
                api_gate: ApiGate::NotRequired,
                watcher_degraded: false,
                cancelled: false,
                internal_failure: None,
                load_refusal: None,
                issues: Vec::new(),
                diagnostics: Vec::new(),
            },
        }
    }

    pub(crate) fn targets(mut self, targets: usize, checked: usize) -> CheckReportBuilder {
        self.report.targets = targets;
        self.report.checked = checked;
        self
    }

    pub(crate) fn unreadable(mut self, names: &[&str]) -> CheckReportBuilder {
        self.report.unreadable = names.iter().map(|name| (*name).to_string()).collect();
        self
    }

    pub(crate) fn truncated(mut self) -> CheckReportBuilder {
        self.report.truncated = true;
        self
    }

    pub(crate) fn load_failures(mut self, failures: usize) -> CheckReportBuilder {
        self.report.failures = failures;
        self
    }

    pub(crate) fn api_gate(mut self, gate: ApiGate) -> CheckReportBuilder {
        self.report.api_gate = gate;
        self
    }

    pub(crate) fn watcher_degraded(mut self) -> CheckReportBuilder {
        self.report.watcher_degraded = true;
        self
    }

    pub(crate) fn cancelled(mut self) -> CheckReportBuilder {
        self.report.cancelled = true;
        self
    }

    pub(crate) fn issues(mut self, issues: Vec<CheckIssue>) -> CheckReportBuilder {
        self.report.issues = issues;
        self
    }

    /// The run's internal-failure term, for the tests that exercise the report
    /// and the warning it earns without a real exhausted process.
    #[cfg(test)]
    pub(crate) fn internal_failure(mut self, reason: &str) -> CheckReportBuilder {
        self.report.internal_failure = Some(reason.to_string());
        self
    }

    pub(crate) fn diagnostics(mut self, diagnostics: Vec<CheckDiagnostic>) -> CheckReportBuilder {
        self.report.diagnostics = diagnostics;
        self
    }

    pub(crate) fn build(self) -> CheckReport {
        self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::cli::{EXIT_INTERNAL, FailOn, exit_code};

    /// The regression for the review on: once any target of a run was
    /// cancelled, the fold treated every empty slot as cancellation, which
    /// silently deleted the read failures of targets that really *were* asked
    /// about before the token was set.
    ///
    /// The reachable interleave is one claimed-and-unreadable target followed by
    /// one target the token stopped before it was claimed. With the slots
    /// carrying their own fact, the first stays in `unreadable()`, the second
    /// does not join it, and the run is still incomplete — exit 3.
    #[test]
    fn a_claimed_unreadable_target_survives_a_later_cancellation() {
        let targets = vec![
            PathBuf::from("/fixture/project/src/a.ets"),
            PathBuf::from("/fixture/project/src/b.ets"),
        ];
        // `a.ets` was claimed and the snapshot could not answer for it; then the
        // token was set before `b.ets` was claimed.
        let slots = vec![
            batch::SlotOutcome::Unreadable,
            batch::SlotOutcome::Unclaimed,
        ];

        let summary = fold_slots(Path::new("/fixture/project"), &targets, slots, false, false);

        assert_eq!(
            summary.unreadable,
            vec!["src/a.ets".to_string()],
            "a read failure that happened is still reported after a later cancellation"
        );
        assert!(
            !summary.unreadable.contains(&"src/b.ets".to_string()),
            "a target nobody asked about is not an unreadable one"
        );
        assert!(
            summary.cancelled,
            "the never-claimed target is cancellation, not a read failure"
        );
        assert_eq!(summary.checked, 0, "neither target was checked");
        assert!(
            summary.diagnostics.is_empty(),
            "nothing is invented for either target"
        );

        let report = CheckReport {
            profile: CheckProfile::SyntaxOnly,
            targets: 2,
            checked: summary.checked,
            unreadable: summary.unreadable,
            truncated: false,
            failures: 0,
            api_gate: ApiGate::Unavailable,
            watcher_degraded: false,
            cancelled: summary.cancelled,
            internal_failure: None,
            load_refusal: None,
            issues: Vec::new(),
            diagnostics: summary.diagnostics,
        };
        assert!(
            !report.is_complete(),
            "the run did not reach every target, so it is not a complete claim"
        );
        for policy in [FailOn::Error, FailOn::Warning, FailOn::None] {
            assert_eq!(
                exit_code(&report, policy),
                EXIT_INTERNAL,
                "--fail-on {policy:?} cannot make an incomplete run clean"
            );
        }
    }

    // ---------------------------------------------- cancellation in the load

    use crate::analysis::loader::BatchBudget;
    use crate::base_db::{DirCursor, DirPage, InputError, LoaderIo, MemLoaderIo};
    use crate::project::SdkVersions;
    use crate::project::model::ModuleModel;
    use crate::text::{LanguageKind, path_to_uri};

    const LOAD_ROOT: &str = "/cancelled-load/project";
    const LOAD_ETS: &str = "/cancelled-load/project/entry/src/main/ets";
    const LOAD_PAGES: usize = 8;

    /// A synthetic project under [`LOAD_ROOT`]: one `entry` module whose source
    /// root is the `ets` directory, so the load's enumeration is exactly the
    /// pages [`load_fixture`] registers.
    fn load_project_model() -> Arc<ProjectModel> {
        project_model(LOAD_ROOT, LOAD_ETS, "check-cancelled-load")
    }

    /// One `entry` module whose source root is `ets`, under `root`, with
    /// `digest` as its config identity.
    fn project_model(root: &str, ets: &str, digest: &str) -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(root),
            workspace_uri: path_to_uri(Path::new(root)),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: PathBuf::from(root).join("entry"),
                source_root: PathBuf::from(ets),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: digest.to_string(),
        })
    }

    /// The in-memory project every test below loads: `LOAD_PAGES` independent
    /// pages plus the module's workspace manifest.
    fn load_fixture() -> (Arc<ProjectModel>, Arc<SdkModel>, Arc<MemLoaderIo>) {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(
            format!("{LOAD_ROOT}/entry/oh-package.json5"),
            "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
        );
        for page in 0..LOAD_PAGES {
            io.add_file(
                format!("{LOAD_ETS}/page_{page}.ets"),
                "export const page: number = 1;\n",
            );
        }
        (load_project_model(), Arc::new(SdkModel::empty()), io)
    }

    const SPAWN_ROOT: &str = "/spawn-failure/project";
    const SPAWN_ETS: &str = "/spawn-failure/project/entry/src/main/ets";

    /// Two files that import each other: one strongly-connected component, and
    /// therefore one group wide enough to need a worker set. The spawn-failure
    /// test asks for a bound of 4; the group's width is 2, so the refusal is the
    /// only reason the set is short.
    fn spawn_cycle_fixture() -> (Arc<ProjectModel>, Arc<SdkModel>, Arc<MemLoaderIo>) {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(
            format!("{SPAWN_ROOT}/entry/oh-package.json5"),
            "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
        );
        io.add_file(
            format!("{SPAWN_ETS}/A.ets"),
            "import { value as b } from './B';\nexport const value = 1;\nexport const useB = b;\n",
        );
        io.add_file(
            format!("{SPAWN_ETS}/B.ets"),
            "import { value as a } from './A';\nexport const value = 1;\nexport const useA = a;\n",
        );
        (
            project_model(SPAWN_ROOT, SPAWN_ETS, "spawn-failure-fixture"),
            Arc::new(SdkModel::empty()),
            io,
        )
    }

    /// A session over `io`. [`CheckSession::with_model`] builds the production
    /// provider, so the test replaces the host with one constructed over the
    /// provider it needs to gate; every other field stays what the constructor
    /// set.
    fn load_session(
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
        io: Arc<dyn LoaderIo>,
        cancel: CancelToken,
        batch: BatchBudget,
    ) -> CheckSession {
        let mut session = CheckSession::with_model(
            project.clone(),
            sdk.clone(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
        );
        session.host = AnalysisHost::with_loader_io(project, sdk, io)
            .with_load_budget(LoadBudget::default())
            .with_step_budget(batch);
        session.with_cancellation(cancel)
    }

    #[test]
    fn a_refused_preload_is_an_explicit_incomplete_check_terminal() {
        let (project, sdk, io) = load_fixture();
        let mut session =
            load_session(project, sdk, io, CancelToken::new(), BatchBudget::default());
        let release = session.host.saturate_retirement_for_test();

        let report = session.run();
        assert_eq!(
            report.load_refusal(),
            Some(crate::analysis::host::GenerationPublishError::RetirementSaturated)
        );
        assert_eq!(report.targets(), 0);
        assert_eq!(report.checked(), 0);
        assert!(report.internal_failure().is_some());
        assert!(!report.is_complete());
        assert_eq!(
            crate::check::cli::exit_code(&report, crate::check::cli::FailOn::None),
            crate::check::EXIT_INTERNAL
        );

        drop(release);
        assert!(
            session
                .host
                .quiesce_retired_generations(std::time::Duration::from_secs(30))
        );
    }

    /// A provider that cancels the run once it has answered `after` text reads,
    /// and delegates everything else unchanged.
    ///
    /// The gate is the deterministic "the signal landed in the middle of the
    /// load" trigger: no clock, no thread and no sleep — the cancellation is
    /// set by the very read the loader is performing, so it is observed at the
    /// loader's next checkpoint.
    #[derive(Debug)]
    struct GatedIo {
        inner: Arc<MemLoaderIo>,
        cancel: CancelToken,
        after: usize,
        reads: AtomicUsize,
    }

    impl GatedIo {
        fn new(inner: Arc<MemLoaderIo>, cancel: CancelToken, after: usize) -> GatedIo {
            GatedIo {
                inner,
                cancel,
                after,
                reads: AtomicUsize::new(0),
            }
        }
    }

    impl LoaderIo for GatedIo {
        fn file_size(&self, file: &Path) -> Option<u64> {
            self.inner.file_size(file)
        }

        fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
            self.inner.canonical_dir(dir)
        }

        fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
            let text = self.inner.read_text(file)?;
            let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if read >= self.after {
                self.cancel.cancel();
            }
            Ok(text)
        }

        fn read_dir_page(
            &self,
            dir: &Path,
            limit: usize,
            after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            self.inner.read_dir_page(dir, limit, after)
        }
    }

    /// Discovery itself observes the constructor's token: a stop that lands in
    /// the walk wins over the manifest check that would otherwise fail.
    ///
    /// The fixture is a directory with no `build-profile.json5` and more files
    /// than one checkpoint window. Without a token, discovery walks the whole
    /// tree and reports the missing manifest; with a counting token that fires
    /// at the **second** walk checkpoint (the fourth read overall: construction
    /// pre-check, discovery phase check, first walk check, second walk check),
    /// the constructor returns the stopped session instead of that error. That
    /// is the discriminating fact: a cancellation that were only read after
    /// discovery would still produce the missing-manifest error.
    #[test]
    fn a_token_cancelled_during_discovery_stops_before_the_manifest_check() {
        let dir = tempfile::tempdir().expect("temporary project root");
        for index in 0..crate::project::CANCEL_CHECK_ENTRIES * 2 {
            std::fs::write(dir.path().join(format!("file_{index:04}.ets")), "")
                .expect("fixture file");
        }

        assert!(
            CheckSession::new(
                dir.path(),
                dir.path(),
                CheckProfile::SyntaxOnly,
                LoadBudget::default(),
            )
            .is_err(),
            "without a token, a complete walk reaches the missing-manifest error"
        );

        let token = CancelToken::after(4);
        let mut session = CheckSession::new_with_cancellation(
            dir.path(),
            dir.path(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            token.clone(),
        )
        .expect("the walk's stop wins over the manifest check");

        assert!(token.is_cancelled(), "the second walk window was reached");
        let report = session.run();
        assert!(report.cancelled());
        assert!(!report.is_complete());
        assert_eq!(
            report.targets(),
            0,
            "discovery stopped before a model existed"
        );
        assert_eq!(report.checked(), 0);
        assert!(
            report.unreadable().is_empty(),
            "a stopped discovery names no unreadable target: {:?}",
            report.unreadable()
        );
        assert!(!report.truncated());
    }

    /// A real on-disk project, so `CheckSession::new_with_cancellation` can
    /// succeed; the test below replaces the host afterwards with the gated
    /// in-memory fixture, exactly as the other load tests do.
    fn discoverable_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temporary project root");
        let write = |relative: &str, text: &str| {
            let path = dir.path().join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture directory");
            }
            std::fs::write(path, text).expect("fixture file");
        };
        write(
            "build-profile.json5",
            r#"{
  "app": {
    "products": [
      {
        "name": "default",
        "targetSdkVersion": "6.0.2(22)",
        "compatibleSdkVersion": "6.0.2(22)",
        "runtimeOS": "HarmonyOS"
      }
    ]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [{ "name": "default", "applyToProducts": ["default"] }]
    }
  ]
}
"#,
        );
        write(
            "entry/src/main/module.json5",
            r#"{
  "name": "entry",
  "type": "entry",
  "srcEntry": "./ets/entryability/EntryAbility.ets",
  "deviceTypes": ["phone"],
  "deliveryWithInstall": true,
  "installationFree": false
}
"#,
        );
        write(
            "entry/oh-package.json5",
            r#"{ "name": "entry", "version": "1.0.0", "dependencies": {} }
"#,
        );
        write(
            "entry/src/main/ets/pages/Index.ets",
            "export const page: number = 1;\n",
        );
        dir
    }

    /// A token that survives a **successful** construction is the token the
    /// load reads: cancelling it mid-load stops the load at the loader's next
    /// batch checkpoint.
    ///
    /// The first round's bug was exactly the missing success-path carry:
    /// `new_with_cancellation` returned through `with_model`, which fixed
    /// `cancel` to `None`, so this test would see a full, complete run. The
    /// host is replaced with the gated in-memory fixture **after**
    /// construction (the way the other load tests inject their provider), so
    /// the stop is still raised by the constructor's token and not by a second
    /// `with_cancellation` call.
    #[test]
    fn a_token_cancelled_mid_load_after_a_successful_construction_stops_the_load() {
        let project_dir = discoverable_project();
        let sdk_dir = tempfile::tempdir().expect("temporary SDK root");
        let cancel = CancelToken::new();
        let mut session = CheckSession::new_with_cancellation(
            project_dir.path(),
            sdk_dir.path(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            cancel.clone(),
        )
        .expect("the fixture is a discoverable project");

        let (project, sdk, io) = load_fixture();
        let gated = Arc::new(GatedIo::new(io, cancel.clone(), 3));
        let batch = BatchBudget {
            files: 2,
            ..BatchBudget::default()
        };
        session.host = AnalysisHost::with_loader_io(project, sdk, gated)
            .with_load_budget(LoadBudget::default())
            .with_step_budget(batch);

        let report = session.run();
        let stopped = session
            .load_report()
            .cloned()
            .expect("the stopped load still reports what it read");

        assert_eq!(
            (stopped.files, stopped.provider_files),
            (4, 4),
            "the stop lands at the second batch boundary: the first batch read \
             two pages, the second read the page that set the flag, and the \
             checkpoint before the third batch stopped the walk"
        );
        assert_eq!(
            report.targets(),
            LOAD_PAGES,
            "the enumeration completed before the stop, so every page is named"
        );
        assert_eq!(report.checked(), 0, "and none of them was checked");
        assert!(
            report.cancelled(),
            "the constructor's token is the token the run reads"
        );
        assert!(!report.is_complete());
        assert!(
            report.unreadable().is_empty(),
            "an unreached target is cancellation, never a read failure: {:?}",
            report.unreadable()
        );
        assert!(!report.truncated());
        assert_eq!(exit_code(&report, FailOn::Error), EXIT_INTERNAL);
    }

    /// One published page and its workspace manifest: exactly one target, so
    /// the token-read sequence of a run is short and countable.
    fn one_page_fixture() -> (
        Arc<ProjectModel>,
        Arc<SdkModel>,
        Arc<crate::base_db::MemLoaderIo>,
    ) {
        let io = Arc::new(crate::base_db::MemLoaderIo::new());
        io.add_file(
            format!("{LOAD_ROOT}/entry/oh-package.json5"),
            "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
        );
        io.add_file(
            format!("{LOAD_ETS}/broken.ets"),
            "const broken: number = ;\n",
        );
        (load_project_model(), Arc::new(SdkModel::empty()), io)
    }

    /// `report_for` stamps the run's token onto the snapshot, and that stamp is
    /// what lets the **stage checkpoints inside one file** observe a stop.
    ///
    /// The gate is the counting token: the token is read only at checkpoints.
    /// The test measures **construction** reads (10 for this fixture) with an
    /// uncancellable token, then sets the threshold to
    /// `construction_reads + STAMPED_RUN_READ`, where `STAMPED_RUN_READ` is the
    /// hard-coded constant **22**. A run over this one-target fixture makes
    /// **28** token reads when the snapshot is stamped and only **17** when it
    /// is not (the outer boundaries: load, planning chunk, group/target
    /// checkpoints and the post-check). 22 therefore lies strictly between the
    /// two and **inside the target's diagnostic pipeline**, six reads before
    /// the stamped run's end; deleting the stamp removes the pipeline's reads,
    /// the threshold is never reached, and the run completes.
    ///
    /// Do **not** re-measure this threshold from the same run (a baseline, or
    /// "two reads before the end"): the mutation would shrink that baseline
    /// with it, the threshold would adapt to the missing stamp, and the test
    /// would stay green. The constant is the guard.
    ///
    /// No clock and no thread: the stop is placed by the same counting token
    /// the other stage test uses.
    #[test]
    fn report_for_stamps_the_snapshot_so_a_stage_checkpoint_observes_the_run_token() {
        let project_dir = discoverable_project();
        let sdk_dir = tempfile::tempdir().expect("temporary SDK root");

        // Construction reads are not part of the run's read count; measure
        // them with the same fixture and a token that never cancels.
        let probe = CancelToken::after(usize::MAX);
        let probe_session = CheckSession::new_with_cancellation(
            project_dir.path(),
            sdk_dir.path(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            probe.clone(),
        )
        .expect("the fixture is a discoverable project");
        let construction_reads = probe.reads();
        drop(probe_session);

        // A run over this one-target fixture makes **28** token reads with the
        // snapshot stamped and **17** without it. The 17 are the outer
        // boundaries alone (construction is not counted here: load, planning
        // chunk, group/target checkpoints and the post-check); the other 11
        // are the snapshot's own reads inside the target's diagnosis. Placing
        // the threshold at 22 therefore lands inside the target's diagnostic
        // pipeline. Deleting the stamp removes those 11 reads, so the
        // threshold is never reached and the run completes — which is the
        // mutation this test must catch. The number is pinned rather than
        // measured from the same run, because a baseline that re-measured the
        // threshold would adapt to the mutation and stay green.
        const STAMPED_RUN_READ: usize = 22;
        let threshold = construction_reads + STAMPED_RUN_READ;
        let cancel = CancelToken::after(threshold);
        let mut session = CheckSession::new_with_cancellation(
            project_dir.path(),
            sdk_dir.path(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            cancel.clone(),
        )
        .expect("the fixture is a discoverable project");
        let (project, sdk, io) = one_page_fixture();
        session.host =
            AnalysisHost::with_loader_io(project, sdk, io).with_load_budget(LoadBudget::default());

        let report = session.run();
        assert_eq!(report.targets(), 1, "the target was enumerated");
        assert_eq!(
            report.checked(),
            0,
            "the target never produced an answer, because the stage checkpoint \
             stopped it"
        );
        assert!(report.cancelled());
        assert!(!report.is_complete());
        assert!(
            cancel.is_cancelled(),
            "the stamp made the pipeline's read reach the threshold"
        );
        assert!(
            report.unreadable().is_empty(),
            "a stopped target is cancellation, not a read failure: {:?}",
            report.unreadable()
        );
        assert_eq!(exit_code(&report, FailOn::Error), EXIT_INTERNAL);
    }

    /// The late half of the boundary: a token set **while** the load is reading
    /// stops it at the loader's next checkpoint instead of after the whole
    /// project.
    ///
    /// The enumeration has already completed at that point (the loader seeds
    /// the target closure before it walks it), so the report names every page
    /// and checks none of them — and the load's own report shows the reads the
    /// stop allowed, strictly fewer than the whole project.
    #[test]
    fn a_token_cancelled_mid_load_stops_after_the_reads_it_made() {
        let (project, sdk, io) = load_fixture();

        // The baseline: the same fixture, no cancellation, so the load's
        // report says what "the whole project" costs.
        let mut baseline_session = load_session(
            project.clone(),
            sdk.clone(),
            io.clone(),
            CancelToken::new(),
            BatchBudget::default(),
        );
        let baseline = baseline_session.run();
        let full = baseline_session
            .load_report()
            .cloned()
            .expect("the baseline load ran");
        assert!(baseline.is_complete(), "the baseline read every page");
        assert_eq!(baseline.targets(), LOAD_PAGES);

        let cancel = CancelToken::new();
        let gated = Arc::new(GatedIo::new(io, cancel.clone(), 3));
        // The loader's checkpoint is its **batch** boundary, so this test
        // shrinks the batch to two file reads (production uses
        // `DEFAULT_BATCH_FILES`): the stop then lands exactly at the boundary
        // after the read that set the flag, which a small fixture can show.
        let batch = BatchBudget {
            files: 2,
            ..BatchBudget::default()
        };
        let mut session = load_session(project, sdk, gated, cancel, batch);
        let report = session.run();
        let stopped = session
            .load_report()
            .cloned()
            .expect("the stopped load still reports what it read");

        assert_eq!(
            (stopped.files, stopped.provider_files),
            (4, 4),
            "the stop lands at the second batch boundary: the first batch read \
             two pages without the flag, the second read the page that set it \
             and finished the batch, and the checkpoint before the third batch \
             stopped the walk"
        );
        assert!(
            stopped.files < full.files,
            "and it stopped the load inside the project: {} of {} files",
            stopped.files,
            full.files
        );
        assert!(
            stopped.provider_files < full.provider_files,
            "fewer provider reads than the whole project: {} of {}",
            stopped.provider_files,
            full.provider_files
        );
        assert!(
            stopped.truncated,
            "the host records the stopped load as a partial observation"
        );

        assert_eq!(
            report.targets(),
            LOAD_PAGES,
            "the enumeration completed before the stop, so every page is named"
        );
        assert_eq!(report.checked(), 0, "and none of them was checked");
        assert!(report.cancelled());
        assert!(!report.is_complete());
        assert!(
            report.unreadable().is_empty(),
            "an unreached target is cancellation, never a read failure: {:?}",
            report.unreadable()
        );
        assert!(
            !report.truncated(),
            "the report names the cause (cancellation), not the read budget"
        );

        // Nothing was published, and the stopped cursor is gone.
        assert_eq!(session.host.load_generation(), LoadGeneration::Cancelled);
        assert!(!session.host.build_in_flight());
        assert!(
            session
                .snapshot()
                .file_id_for_path(Path::new(&format!("{LOAD_ETS}/page_0.ets")))
                .is_none(),
            "a cancelled load publishes no partial table"
        );

        // Cleanup: the next build over the same host is unobstructed and
        // publishes normally, so the stop left no residue behind.
        session.host.begin_project_build();
        let recovered = session.host.run_project_build();
        assert_eq!(session.host.load_generation(), LoadGeneration::Ready);
        assert!(
            session
                .snapshot()
                .file_id_for_path(Path::new(&format!("{LOAD_ETS}/page_0.ets")))
                .is_some(),
            "a build started after a cancellation publishes its table"
        );
        assert_eq!(
            (recovered.report.files, recovered.report.provider_files),
            (full.files, full.provider_files),
            "and it reads exactly the whole project"
        );
    }

    // -------------------------------------------- worker spawn failure (S3)

    /// A worker thread the process cannot start is a report, not a panic.
    ///
    /// `hapx check --help` documents code 3 as "an internal failure … or a
    /// report that is not complete"; a `panic!` at the spawn site exits 101
    /// instead, which is outside that contract and tells a caller nothing about
    /// which targets were checked. The run must instead return the report it
    /// has: the targets the missing workers would have claimed stay unmeasured,
    /// the report is incomplete, `internal_failure` carries the reason, the
    /// warning and `exit_code` say code 3, and no worker is left behind (the
    /// scope joins the ones that did start).
    ///
    /// The injection is the `WorkerSpawn` seam: a refusal at the **first**
    /// spawn, so the group's whole worker set is missing.
    #[test]
    fn a_refused_worker_spawn_is_an_incomplete_report_and_exit_three() {
        let (project, sdk, io) = spawn_cycle_fixture();
        let mut session =
            load_session(project, sdk, io, CancelToken::new(), BatchBudget::default())
                .with_parallelism(4)
                .with_worker_spawn(batch::WorkerSpawn::RefuseAfter(0));

        let report = session.run();

        assert_eq!(
            report.targets(),
            2,
            "the fixture enumerates both cycle files"
        );
        assert_eq!(
            session.schedule().len(),
            1,
            "two files importing each other are one group, so the bound is used"
        );
        assert_eq!(session.schedule()[0].len(), 2);
        assert_eq!(
            report.checked(),
            0,
            "no worker started, so no target was examined"
        );
        assert!(
            !report.is_complete(),
            "a run short of a worker set is never a whole-project claim"
        );
        assert!(
            !report.cancelled(),
            "a refused thread is an internal failure, not a user cancellation"
        );
        let reason = report
            .internal_failure()
            .expect("the reason is a first-class report term");
        assert!(
            reason.contains("worker thread could not be started"),
            "the term names the failed resource: {reason}"
        );
        assert_eq!(
            exit_code(&report, FailOn::Error),
            EXIT_INTERNAL,
            "the exit code the contract reserves for an incomplete report"
        );
        let warnings = crate::check::cli::warnings(&report);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("worker thread could not be started")),
            "stderr must explain the shortfall: {warnings:?}"
        );
        assert_eq!(
            session.worker_threads(),
            0,
            "no worker means no thread count to report"
        );
        assert_eq!(session.joined_workers(), 0);
        assert_eq!(session.max_in_flight(), 0);
        assert_eq!(
            session.released_groups(),
            1,
            "the group that could not start its workers still releases its workspace"
        );

        // The machine-readable half: the JSON document states the reason next
        // to the shortfall instead of leaving `checked < targets` unexplained.
        let json = crate::check::render::render(&report, crate::check::render::Format::Json);
        assert!(json.contains("\"internalFailure\""), "{json}");
        assert!(
            json.contains("worker thread could not be started"),
            "{json}"
        );

        // Cleanup: the session is reusable after the failed run, so the
        // failure left no half-open build, no poisoned result buffer and no
        // worker behind. The next run needs no injection and completes.
        let mut recovered = session.with_worker_spawn(batch::WorkerSpawn::Threads);
        let recovered_report = recovered.run();
        assert!(
            recovered_report.is_complete(),
            "a run after the failed spawn is not stuck in the failed state"
        );
        assert_eq!(recovered_report.checked(), 2);
        assert!(recovered_report.internal_failure().is_none());
    }

    // ------------------------------------------------ progress observation

    use crate::check::observer::{
        CheckEvent, CheckObserver, CheckPhase, CheckSummary, TargetOutcome,
    };
    use std::sync::Mutex;

    /// One observed fact, kept in the order the observer saw it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Recorded {
        Phase(CheckPhase),
        Targets(usize),
        Target {
            path: String,
            outcome: TargetOutcome,
            diagnostics: usize,
            thread: String,
        },
        Finished(CheckSummary),
    }

    #[derive(Default)]
    struct RecordingObserver {
        events: Mutex<Vec<Recorded>>,
    }

    impl RecordingObserver {
        fn snapshot(&self) -> Vec<Recorded> {
            self.events.lock().unwrap().clone()
        }
    }

    impl CheckObserver for RecordingObserver {
        fn event(&self, event: CheckEvent<'_>) {
            let thread = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned();
            let recorded = match event {
                CheckEvent::PhaseStarted(phase) => Recorded::Phase(phase),
                CheckEvent::TargetsDiscovered(total) => Recorded::Targets(total),
                CheckEvent::TargetFinished {
                    path,
                    outcome,
                    diagnostics,
                } => Recorded::Target {
                    path: path.to_owned(),
                    outcome,
                    diagnostics: diagnostics.len(),
                    thread,
                },
                CheckEvent::RunFinished(summary) => Recorded::Finished(summary),
            };
            self.events.lock().unwrap().push(recorded);
        }
    }

    /// A session over `load_fixture` with the observer attached after
    /// construction, which is the run-phase attachment (`Loading` is announced
    /// by `run`).
    fn observed_load_session(observer: Arc<dyn CheckObserver>) -> CheckSession {
        let (project, sdk, io) = load_fixture();
        load_session(project, sdk, io, CancelToken::new(), BatchBudget::default())
            .with_observer(observer)
    }

    fn phases(events: &[Recorded]) -> Vec<CheckPhase> {
        events
            .iter()
            .filter_map(|event| match event {
                Recorded::Phase(phase) => Some(*phase),
                _ => None,
            })
            .collect()
    }

    fn targets(events: &[Recorded]) -> Vec<&Recorded> {
        events
            .iter()
            .filter(|event| matches!(event, Recorded::Target { .. }))
            .collect()
    }

    /// The observer sees the real phase boundaries, one completion per claimed
    /// target, and the summary the fold computed — not a progress bar's
    /// estimate. The per-target events come from the coordinator thread, not
    /// from a worker and not from after the group returned.
    #[test]
    fn an_observer_sees_each_phase_one_target_event_and_the_folded_summary() {
        let recording = Arc::new(RecordingObserver::default());
        let mut session = observed_load_session(recording.clone());
        let report = session.run();
        let events = recording.snapshot();

        assert_eq!(
            phases(&events),
            vec![
                CheckPhase::Loading,
                CheckPhase::Planning,
                CheckPhase::Checking,
                CheckPhase::Finalizing,
            ],
            "phases are the run's real boundaries, in order: {events:?}"
        );
        let discovered = events
            .iter()
            .find_map(|event| match event {
                Recorded::Targets(total) => Some(*total),
                _ => None,
            })
            .expect("the target total is announced once the load is done");
        assert_eq!(discovered, report.targets());

        let target_events = targets(&events);
        assert_eq!(
            target_events.len(),
            report.checked(),
            "one event per checked target, none fabricated"
        );
        for event in &target_events {
            let Recorded::Target {
                path,
                outcome,
                diagnostics,
                thread,
            } = event
            else {
                unreachable!("filtered above")
            };
            assert_eq!(*outcome, TargetOutcome::Checked);
            assert_eq!(*diagnostics, 0, "the fixture pages are clean: {path}");
            assert_eq!(
                thread, "hapx-check-progress",
                "a completion is delivered by the coordinator, never formatted in a worker"
            );
        }

        let summary = events
            .iter()
            .find_map(|event| match event {
                Recorded::Finished(summary) => Some(*summary),
                _ => None,
            })
            .expect("a completed run announces its summary");
        assert_eq!(
            summary,
            CheckSummary {
                targets: report.targets(),
                checked: report.checked(),
                unreadable: report.unreadable().len(),
                cancelled: report.cancelled(),
                internal_failure: report.internal_failure().is_some(),
            }
        );
        assert!(summary.is_complete());
        assert!(
            matches!(events.last(), Some(Recorded::Finished(_))),
            "RunFinished is the last event: {events:?}"
        );
    }

    /// Construction with an observer announces `Initializing` before the
    /// project/SDK work, then the run phases follow it; that ordering is the
    /// first silent window the feature exists to close.
    #[test]
    fn an_observed_construction_announces_initializing_before_the_run_phases() {
        let project_dir = discoverable_project();
        let sdk_dir = tempfile::tempdir().expect("temporary SDK root");
        let recording = Arc::new(RecordingObserver::default());
        let mut session = CheckSession::new_observed(
            project_dir.path(),
            sdk_dir.path(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            CancelToken::new(),
            recording.clone(),
        )
        .expect("the fixture is a discoverable project");
        let _ = session.run();

        assert_eq!(
            phases(&recording.snapshot()),
            vec![
                CheckPhase::Initializing,
                CheckPhase::Loading,
                CheckPhase::Planning,
                CheckPhase::Checking,
                CheckPhase::Finalizing,
            ],
            "the construction phase precedes the run phases"
        );
    }

    /// A construction that fails still notifies the phase it entered and never
    /// pretends a run finished; the caller's presentation is dropped with the
    /// observer and cannot leave a line behind.
    #[test]
    fn a_failed_observed_construction_does_not_fake_a_finished_run() {
        let recording = Arc::new(RecordingObserver::default());
        let missing = tempfile::tempdir()
            .expect("temporary root")
            .path()
            .join("does-not-exist");
        let sdk_dir = tempfile::tempdir().expect("temporary SDK root");
        let error = CheckSession::new_observed(
            &missing,
            sdk_dir.path(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            CancelToken::new(),
            recording.clone(),
        )
        .expect_err("a missing root is a construction error");
        assert!(matches!(error, CheckError::ProjectRoot { .. }));

        let events = recording.snapshot();
        assert_eq!(events, vec![Recorded::Phase(CheckPhase::Initializing)]);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Recorded::Finished(_))),
            "a failed construction has no run summary: {events:?}"
        );
    }

    /// Observation is read-only: the same fixture produces the same report
    /// with and without an observer, so the final bytes cannot move when the
    /// feature is on.
    #[test]
    fn an_observer_does_not_change_the_report() {
        let plain = {
            let (project, sdk, io) = load_fixture();
            load_session(project, sdk, io, CancelToken::new(), BatchBudget::default()).run()
        };
        let observed = {
            let recording = Arc::new(RecordingObserver::default());
            let mut session = observed_load_session(recording);
            session.run()
        };
        assert_eq!(plain, observed);
    }

    /// A group with more than one target still reports each target at its own
    /// completion: both cycle members send through the coordinator.
    #[test]
    fn a_multi_target_group_reports_each_target_through_the_coordinator() {
        let recording = Arc::new(RecordingObserver::default());
        let (project, sdk, io) = spawn_cycle_fixture();
        let mut session =
            load_session(project, sdk, io, CancelToken::new(), BatchBudget::default())
                .with_parallelism(4)
                .with_observer(recording.clone());
        let report = session.run();

        let events = recording.snapshot();
        let finished: Vec<_> = targets(&events)
            .into_iter()
            .filter_map(|event| match event {
                Recorded::Target {
                    path,
                    outcome,
                    thread,
                    ..
                } => Some((path.clone(), *outcome, thread.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(finished.len(), report.checked());
        assert_eq!(finished.len(), 2, "the fixture has one cycle of two pages");
        for (_, outcome, thread) in &finished {
            assert_eq!(*outcome, TargetOutcome::Checked);
            assert_eq!(thread, "hapx-check-progress");
        }
        let paths: std::collections::BTreeSet<_> =
            finished.iter().map(|(path, ..)| path.as_str()).collect();
        assert_eq!(
            paths.len(),
            2,
            "every target is reported exactly once: {finished:?}"
        );
    }

    /// One file with several findings is one completion carrying the whole
    /// batch; the final report keeps the same diagnostics.
    #[test]
    fn a_target_with_several_diagnostics_sends_one_batch() {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(
            "/multi-diagnostic/project/entry/oh-package.json5",
            "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
        );
        io.add_file(
            "/multi-diagnostic/project/entry/src/main/ets/broken.ets",
            "const first: number = ;\nconst second: number = ;\n",
        );
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/multi-diagnostic/project"),
            workspace_uri: path_to_uri(Path::new("/multi-diagnostic/project")),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: PathBuf::from("/multi-diagnostic/project/entry"),
                source_root: PathBuf::from("/multi-diagnostic/project/entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "multi-diagnostic".to_string(),
        });
        let recording = Arc::new(RecordingObserver::default());
        let mut session = load_session(
            project,
            Arc::new(SdkModel::empty()),
            io,
            CancelToken::new(),
            BatchBudget::default(),
        )
        .with_observer(recording.clone());
        let report = session.run();

        assert!(
            report.diagnostics().len() >= 2,
            "the fixture has at least two diagnostics: {:?}",
            report.diagnostics()
        );
        let events = recording.snapshot();
        let finished: Vec<_> = targets(&events);
        assert_eq!(
            finished.len(),
            1,
            "one event for one target, even with several diagnostics: {events:?}"
        );
        let Recorded::Target {
            outcome,
            diagnostics,
            ..
        } = finished[0]
        else {
            unreachable!("filtered above")
        };
        assert_eq!(*outcome, TargetOutcome::Checked);
        assert_eq!(
            *diagnostics,
            report.diagnostics().len(),
            "the batch is the same set the final report carries"
        );
    }

    /// An empty project has zero targets: the total is stated once and no
    /// completion is invented.
    #[test]
    fn an_empty_project_reports_zero_targets() {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(
            "/empty-observed/project/entry/oh-package.json5",
            "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
        );
        let project = project_model(
            "/empty-observed/project",
            "/empty-observed/project/entry/src/main/ets",
            "empty-observed",
        );
        let recording = Arc::new(RecordingObserver::default());
        let mut session = load_session(
            project,
            Arc::new(SdkModel::empty()),
            io,
            CancelToken::new(),
            BatchBudget::default(),
        )
        .with_observer(recording.clone());
        let report = session.run();

        assert_eq!(report.targets(), 0);
        let events = recording.snapshot();
        assert!(targets(&events).is_empty(), "nothing was checked");
        let summary = events
            .iter()
            .find_map(|event| match event {
                Recorded::Finished(summary) => Some(*summary),
                _ => None,
            })
            .expect("even an empty run announces its actual summary");
        assert_eq!(summary.targets, 0);
        assert_eq!(summary.finished(), 0);
        assert!(summary.is_complete());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Recorded::Targets(0)))
        );
    }

    /// A run cancelled after the load but before any target is checked must
    /// not look finished: the summary says cancelled, no target event is
    /// invented, and the report is incomplete.
    #[test]
    fn a_cancelled_run_reports_a_cancelled_summary_and_no_completion() {
        let project_dir = discoverable_project();
        let sdk_dir = tempfile::tempdir().expect("temporary SDK root");
        let cancel = CancelToken::new();
        let recording = Arc::new(RecordingObserver::default());
        let mut session = CheckSession::new_with_cancellation(
            project_dir.path(),
            sdk_dir.path(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            cancel.clone(),
        )
        .expect("the fixture is a discoverable project")
        .with_observer(recording.clone());
        let (project, sdk, io) = load_fixture();
        let gated = Arc::new(GatedIo::new(io, cancel.clone(), 3));
        let batch = BatchBudget {
            files: 2,
            ..BatchBudget::default()
        };
        session.host = AnalysisHost::with_loader_io(project, sdk, gated)
            .with_load_budget(LoadBudget::default())
            .with_step_budget(batch);

        let report = session.run();
        assert_eq!(report.targets(), LOAD_PAGES);
        assert_eq!(report.checked(), 0);
        assert!(report.cancelled());
        assert!(!report.is_complete());

        let events = recording.snapshot();
        assert!(
            targets(&events).is_empty(),
            "no unclaimed target is a completion: {events:?}"
        );
        let summary = events
            .iter()
            .find_map(|event| match event {
                Recorded::Finished(summary) => Some(*summary),
                _ => None,
            })
            .expect("a cancelled run still announces the actual summary");
        assert!(summary.cancelled);
        assert!(!summary.is_complete());
        assert_eq!(summary.finished(), 0);
        assert_eq!(summary.targets, LOAD_PAGES);
    }

    /// A refused worker set leaves targets unclaimed; the observer must see
    /// the shortfall in the summary and no fabricated completion, and the sink
    /// must close (the run returns, no sender is left waiting).
    #[test]
    fn a_refused_worker_spawn_reports_an_honest_summary_and_tears_down() {
        let (project, sdk, io) = spawn_cycle_fixture();
        let recording = Arc::new(RecordingObserver::default());
        let mut session =
            load_session(project, sdk, io, CancelToken::new(), BatchBudget::default())
                .with_parallelism(4)
                .with_worker_spawn(batch::WorkerSpawn::RefuseAfter(0))
                .with_observer(recording.clone());

        let report = session.run();
        assert!(report.internal_failure().is_some());
        assert_eq!(report.checked(), 0);

        let events = recording.snapshot();
        assert!(
            targets(&events).is_empty(),
            "a target no worker ever asked about is not a completion: {events:?}"
        );
        let summary = events
            .iter()
            .find_map(|event| match event {
                Recorded::Finished(summary) => Some(*summary),
                _ => None,
            })
            .expect("the failed run still announces its actual summary");
        assert!(summary.internal_failure);
        assert!(!summary.cancelled);
        assert!(!summary.is_complete());
        assert_eq!(summary.finished(), 0);

        // Reuse proves the coordinator was joined and the channel closed: the
        // second run's events start a fresh sink rather than feeding a dead one.
        let mut recovered = session.with_worker_spawn(batch::WorkerSpawn::Threads);
        let recovered_report = recovered.run();
        assert!(recovered_report.is_complete());
        let events = recording.snapshot();
        let summaries: Vec<CheckSummary> = events
            .iter()
            .filter_map(|event| match event {
                Recorded::Finished(summary) => Some(*summary),
                _ => None,
            })
            .collect();
        assert_eq!(
            summaries.len(),
            2,
            "each run has its own summary: {events:?}"
        );
        assert!(summaries[1].is_complete());
    }

    /// A presentation panic is contained: the checker still returns the same
    /// report, and the remaining events still reach the observer.
    #[test]
    fn a_panicking_observer_cannot_change_the_report_or_deadlock_the_run() {
        struct PanicOnFirstEvent {
            seen: AtomicUsize,
            events: Mutex<Vec<Recorded>>,
        }
        impl CheckObserver for PanicOnFirstEvent {
            fn event(&self, event: CheckEvent<'_>) {
                // Panic on a *target* event: those are delivered by the
                // coordinator thread, which is the path that must contain a
                // presentation defect. The phase events come from the session
                // thread before the coordinator exists.
                if matches!(event, CheckEvent::TargetFinished { .. })
                    && self.seen.fetch_add(1, Ordering::SeqCst) == 0
                {
                    panic!("presentation defect");
                }
                if let CheckEvent::RunFinished(summary) = event {
                    self.events
                        .lock()
                        .unwrap()
                        .push(Recorded::Finished(summary));
                }
            }
        }
        let observer = Arc::new(PanicOnFirstEvent {
            seen: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
        });
        let observed = {
            let mut session = observed_load_session(observer.clone());
            session.run()
        };
        let plain = {
            let (project, sdk, io) = load_fixture();
            load_session(project, sdk, io, CancelToken::new(), BatchBudget::default()).run()
        };
        assert_eq!(observed, plain);
        assert_eq!(
            observer.events.lock().unwrap().len(),
            1,
            "the coordinator kept draining after the panic and delivered the summary"
        );
    }

    /// The checker's explicit CLI grammar override reaches the published
    /// source-root configuration, so the snapshot the check diagnoses with is
    /// the same `ParseConfig` the language server would use for that selection.
    #[test]
    fn a_session_language_mode_override_reaches_the_snapshot_parse_config() {
        let page = PathBuf::from(format!("{LOAD_ETS}/page.ets"));
        let session = CheckSession::with_model(
            project_model(LOAD_ROOT, LOAD_ETS, "check-language-mode"),
            Arc::new(SdkModel::empty()),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
        );
        assert_eq!(
            session
                .snapshot()
                .parse_config_for_path(&page)
                .expect("the page has a parse config")
                .language_mode,
            LanguageMode::ArkTs,
            "without an override the ordinary ArkTS 1.1 mode remains"
        );
        let forced = session.with_language_mode_override(Some(LanguageMode::EtsStatic));
        assert_eq!(
            forced
                .snapshot()
                .parse_config_for_path(&page)
                .expect("the page has a parse config")
                .language_mode,
            LanguageMode::EtsStatic,
            "the explicit override is the mode the check snapshot derives"
        );
    }
}
