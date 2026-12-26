//! Project loader (roadmap R1): the discovery → plan → execution boundary that
//! turns impure reads into one atomic input transaction.
//!
//! A load never parses project semantics: it reads text and directory listings
//! through the [`LoaderIo`] seam, resolves import specifiers with the same pure
//! resolver queries use (against the inputs gathered so far), and returns an
//! [`InputTransaction`] the state owner applies in one step. Everything the load
//! read is recorded in one shared [`SeamMemo`], so the transaction contains
//! exactly the inputs the walk touched — nothing more, and nothing less.
//!
//! The walk is bounded ([`LoadBudget`]): a pathological project cannot make one
//! request read without limit. The budget covers *every* read a load performs —
//! the closure walk's rounds, the check-target enumeration, the explicit
//! [`ProjectLoader::load_file`]/[`ProjectLoader::load_dir`] entries (which the
//! file watcher uses to classify its events), the `oh_modules` package scan,
//! and every resolver probe the walk makes — through one accounting
//! (`text_budget_stops`/`dir_budget_stops`: the same counters, one refusal
//! predicate), so no route can perform a provider read past a declared limit
//! without the budget recording a refusal. Both file reads and directory
//! listings are counted as the provider calls they are. When the budget is
//! reached the walk stops at a prefix of the closure and says so
//! ([`LoadReport::truncated`]); queries then fall back to the provider for
//! whatever is missing rather than seeing a wrong answer. A spent directory
//! budget never starves the seeds: their text is still read, and the report
//! says the closure was cut short.
//!
//! # The ambient bootstrap is seeded from the same walk
//!
//! A project file that spells an ambient SDK global (`Text`, `Column`,
//! `Resource`) imports nothing for it, so the import closure alone would never
//! publish its declaration. After a file's import specifiers are resolved, the
//! walk therefore runs the **lexical** ambient-name scan
//! ([`ambient_candidate_names_for_sdk`]) over the same text and adds
//! [`SdkBootstrapPlan::from_names`] to the frontier. The plan is pure and
//! closed by [`SdkModel::ambient_files`] — no area is listed here, no path
//! outside that set is ever read — so the published batch is bounded by the
//! SDK's three ambient areas, not by a recursive whole-SDK scan. The plan's
//! files are ordinary frontier entries: the same [`LoadBudget`], the same memo,
//! the same transaction. With no SDK (or no ambient files) the plan is empty
//! and the load is byte-for-byte the pre-bootstrap walk.
//!
//! Only text **outside** the SDK declaration subroot seeds a plan. An SDK
//! declaration the plan just published must not cascade into the SDK's own
//! references (an SDK file naming `Resource` would otherwise pull in more of
//! `api/global`): the seed is the project's code, the SDK is the answer.
//!
//! What is *not* bootstrapped is deliberate and fail-closed: only a name whose
//! conventionally-spelled `.d.ts` file the model recorded. A component file
//! whose name does not match the lowercased component name, and every `.d.ets`
//! declaration, stay unpublished rather than being guessed.
//!
//! Absence publication is deliberately narrow. Only a *provider answer* counts:
//! a path the provider reported as missing is published as an absent input (so
//! a query answers without probing again), while a read that failed for any
//! other reason — permissions, an invalid encoding, a budget stop — is a
//! failure to report, never evidence of absence. A file the load itself read is
//! never withdrawn by the transaction it feeds.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{Debug, Display};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::doc_links::{DocLinkTarget, doc_comments, parse_links};
use crate::base_db::{
    DEFAULT_DIR_ENTRY_LIMIT, DirAnswer, DirListing, InputError, InputTransaction, InputView,
    Inputs, LayeredView, LoaderIo, SeamMemo, SeamView, SharedLoaderIo, path_key,
};
use crate::project::layout;
use crate::project::manifest;
use crate::project::model::ProjectModel;
use crate::project::product::{ProductLimits, ProductPlan};
use crate::resolution::bootstrap::{
    MAX_AMBIENT_UNMATCHED, SdkBootstrapPlan, ambient_candidate_names_for_sdk,
};
use crate::resolution::imports::{
    ImportContext, ImportResolution, ImportVisibility, is_relative,
    resolve_import_scoped_probed_in, workspace_module_entry,
};
use crate::resolution::packages::PackageSet;
use crate::resolution::sdk::SdkModel;
use crate::resources::{app_scope_resource_root, module_resource_root};
use crate::syntax::{GreenElement, Item, ParseConfig, ParseOutput, SyntaxKind, parse_with_config};
use crate::text::{DocumentKind, LanguageKind, TextRange};

use super::dependency_plan::DependencyPlan;
use super::project_roots::ProjectSourceRoots;

/// Upper bound on the sibling documentation pages one SDK declaration file may
/// add to a load. The real component documentation links a handful of pages
/// (`text.d.ts` links `span`, `image_span`, `symbol_span`, `container_span`,
/// `styled_string`); the bound keeps a pathological comment from publishing an
/// unbounded batch.
const MAX_DOC_LINK_PAGES: usize = 256;

/// Upper bound on the documentation page files one whole load may add, so a
/// documentation graph that links far outside the components the project names
/// still costs a bounded read.
const MAX_DOC_LINK_PAGES_TOTAL: usize = 512;

/// The **total** project budget: the declared supported range of one project
/// load.
///
/// This is the project's completeness ceiling, **not** a batch size. A project
/// larger than one [`BatchBudget`] is loaded as several batches
/// ([`ProjectLoader::step_project`]) and still produces one complete file
/// table; only a project past *these* limits is truncated, and the state owner
/// then refuses to publish it as a ready generation ([`LoadStep::Failed`]).
/// Decoupling the two is what makes "the completion list is short because the
/// project is bigger than one batch" impossible: a batch limit can only
/// suspend, never truncate.
///
/// [`max_files`](Self::max_files) and [`max_dirs`](Self::max_dirs) count
/// distinct provider listing calls across the whole load, successful or not; a
/// memo hit is free. [`max_dir_entries`](Self::max_dir_entries) is the **page
/// size**: a single directory listing retains at most that many entries per
/// provider call, and a directory wider than it is enumerated over as many
/// pages as it takes, never truncated for its width alone.
/// [`max_dir_pages`](Self::max_dir_pages) is the total number of such pages one
/// load may fetch, which is what keeps the anti-DOS property the old
/// single-listing bound used to give: a directory cannot multiply provider work
/// without bound. [`max_rounds`](Self::max_rounds) bounds the import-walk
/// layers.
///
/// [`max_files`]: Self::max_files
/// [`max_dirs`]: Self::max_dirs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadBudget {
    /// Text reads the whole load may perform against the provider, successful
    /// or not. A memo hit is not a read and is never refused. The default
    /// covers the declared supported project range (see
    /// [`LoadBudget::default`]).
    pub max_files: usize,
    /// Directory listings the whole load may perform against the provider,
    /// successful or not, one per **distinct path**; the `oh_modules` package
    /// scan spends from the same budget. A memo hit is not refused.
    pub max_dirs: usize,
    /// Entries one provider **page** of a directory may retain ([`DEFAULT_DIR_ENTRY_LIMIT`]
    /// by default). This is the per-page memory bound: it decides how much of a
    /// single very wide directory the seam materialises per provider call,
    /// while [`max_dir_pages`](Self::max_dir_pages) bounds how many calls the
    /// enumeration of that directory may take and [`max_dirs`](Self::max_dirs)
    /// bounds how many distinct directories the load visits.
    ///
    /// A directory wider than one page is **not** truncated: the loader pages
    /// it ([`SeamMemo::read_dir_page`]) and accumulates the whole listing. Only
    /// a genuine page truncation, a first-page failure, or the exhaustion of
    /// [`max_dir_pages`](Self::max_dir_pages) makes the enumeration
    /// incomplete.
    ///
    /// The name and value are kept for compatibility: it is still
    /// the retention bound, now applied per page rather than per directory.
    ///
    /// [`max_files`]: Self::max_files
    /// [`max_dirs`]: Self::max_dirs
    pub max_dir_entries: usize,
    /// Provider directory **pages** the whole load may fetch, successful or
    /// not. A directory enumerated over `ceil(entries / max_dir_entries)`
    /// pages spends that many; a directory that fits one page spends one. This
    /// is the total work bound the resumable enumeration needs, and the
    /// supported enumerated-entry envelope is derived from it — not from the
    /// file/directory range: see [`LoadBudget::default`].
    pub max_dir_pages: usize,
    /// Import-walk rounds (one round loads the frontier discovered in the
    /// previous round).
    pub max_rounds: usize,
}

impl Default for LoadBudget {
    /// The declared supported project range: 65,536 source files and 16,384
    /// directories in one project, loaded in [`DEFAULT_BATCH_FILES`]-sized
    /// batches. The hermetic 10k layer and the opt-in 50k layer both sit
    /// comfortably inside it, so neither is truncated by a batch boundary.
    ///
    /// [`max_dir_entries`](Self::max_dir_entries) is the page size (4,096 by
    /// default) and [`max_dir_pages`](Self::max_dir_pages) is 65,536 pages, so
    /// the enumeration envelope is 65,536 × 4,096 ≈ 2.68 × 10^8 entries. The
    /// 65,536-file / 16,384-directory range costs at least one page per
    /// directory (16,384) plus the entries those listings return, far inside
    /// the cap, which leaves room for the resolver's repeated probes of the
    /// same directory while still bounding total provider work at 65,536
    /// listing calls. Enumerated entries are **not** bounded by
    /// [`max_files`](Self::max_files) — that bounds *text reads*, and a
    /// listing entry may be a non-source file, a directory or an `other` node
    /// — so the page cap, not a derivation from the file budget, is the
    /// explicit completeness bound for a directory wider than the range
    /// describes.
    fn default() -> LoadBudget {
        LoadBudget {
            max_files: 65_536,
            max_dirs: 16_384,
            max_dir_entries: DEFAULT_DIR_ENTRY_LIMIT,
            max_dir_pages: 65_536,
            max_rounds: 4096,
        }
    }
}

/// How much work **one batch** of a resumable project load may do.
///
/// The three limits are measured as **deltas** of the shared [`SeamMemo`]
/// counters across the batch ([`SeamMemo::text_calls`],
/// [`SeamMemo::dir_pages`], [`SeamMemo::text_bytes`]), never as absolutes: the
/// memo is one observation for the whole load, so an absolute check against it
/// would refuse every batch after the first. A batch suspends as soon as it has
/// performed `files` provider text reads, `dirs` provider directory **pages**,
/// or materialised `bytes` of new text — whichever comes first — and the state
/// owner then runs the next batch. A memo hit, an open document and a listing
/// the memo already holds cost nothing and never end a batch.
///
/// [`dirs`](Self::dirs) counts pages rather than distinct directories on
/// purpose: a directory wider than one page is provider work per
/// page, so a batch that bounded only distinct paths could enumerate one very
/// wide directory without ever suspending.
///
/// A batch limit is a **work governor, not a completeness ceiling**: reaching
/// one suspends the load ([`LoadStep::Suspended`]) and the next batch resumes
/// the same cursor. Only the total [`LoadBudget`] can truncate the final file
/// table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchBudget {
    /// Provider text reads one batch may perform.
    pub files: usize,
    /// Provider directory **pages** one batch may fetch.
    pub dirs: usize,
    /// Newly materialised text bytes one batch may gather.
    pub bytes: u64,
}

/// The per-batch file limit [`BatchBudget::default`] uses.
pub const DEFAULT_BATCH_FILES: usize = 4096;
/// The per-batch directory-listing limit [`BatchBudget::default`] uses.
pub const DEFAULT_BATCH_DIRS: usize = 1024;
/// The per-batch materialised-text limit [`BatchBudget::default`] uses: 16 MiB.
pub const DEFAULT_BATCH_BYTES: u64 = 16 * 1024 * 1024;

impl Default for BatchBudget {
    fn default() -> BatchBudget {
        BatchBudget {
            files: DEFAULT_BATCH_FILES,
            dirs: DEFAULT_BATCH_DIRS,
            bytes: DEFAULT_BATCH_BYTES,
        }
    }
}

/// One batch step of a resumable project load.
///
/// The load publishes nothing until it reaches a terminal step, so a query
/// never observes a half-built file table; the caller accumulates the batches
/// and applies [`ProjectLoader::transaction`] once, atomically, at
/// [`Complete`](Self::Complete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadStep {
    /// The batch budget is spent and more work remains: step again.
    Suspended,
    /// The whole load finished inside the declared [`LoadBudget`].
    Complete(ProjectLoad),
    /// The declared **total** project budget refused a read — the project is
    /// past the supported range, or the directory page budget
    /// ([`LoadBudget::max_dir_pages`]) was exhausted — so the table can never be
    /// the whole one. The partial load is carried so a caller may publish it as
    /// an explicitly incomplete generation, but it must never be published as a
    /// ready one.
    Failed(ProjectLoad),
    /// The cancellation token fired at a deterministic checkpoint. Nothing is
    /// published.
    Cancelled,
}

/// One phase of the resumable project load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectPhase {
    /// [`ProjectLoader::start_project`] has not been called.
    Idle,
    /// Listing source-root directories and collecting check targets.
    Sources,
    /// Reading the import closure of the current [`ClosureStage`].
    Closure,
    /// Reading every module's `oh-package.json5`.
    Manifests,
    /// Listing the configuration path-reference anchors: the project root, every
    /// module root, and every module's `src/main`.
    Anchors,
    /// Listing the resource roots and reading their configuration files.
    Resources,
    /// The whole load finished.
    Done,
}

/// What a closure walk is the closure *of*: it decides the phase that follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosureStage {
    /// The standalone [`ProjectLoader::load_reachable`] walk: nothing follows.
    Standalone,
    /// The closure of the enumerated project targets and open documents.
    Targets,
    /// The closure of the workspace packages' entry files.
    Entries,
}

/// One step's outcome inside a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    /// The phase made progress and has more to do.
    Progress,
    /// The phase finished.
    ///
    /// A total-budget refusal does **not** get its own outcome: the pre-
    /// walk recorded truncation and kept what it had ([`step_sources`] abandons
    /// the remaining stack, [`step_closure`] abandons the round but keeps the
    /// round's already-discovered frontier, [`step_resources`] abandons the
    /// remaining roots), so a step records the refusal itself and then answers
    /// `Done` or `Progress` like any other. The terminal step decides between
    /// [`LoadStep::Complete`] and [`LoadStep::Failed`] from the accumulated
    /// truncation — which is what keeps a partial walk's *answers* unchanged
    /// while making the *generation* explicitly incomplete.
    Done,
}

/// What a load read, and whether it stopped early.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadReport {
    /// File inputs the load gathered: every text read through the provider
    /// *plus* every path an open document answered (the overlay is never read
    /// through the provider). Not a provider-call count — see
    /// [`provider_files`](Self::provider_files).
    pub files: usize,
    /// Directory listings the load gathered. Only *successful* listings are
    /// counted: a directory probe that failed is a call, not a listing, and
    /// appears in [`failures`](Self::failures) instead. A directory enumerated
    /// over several pages is one listing. Not a provider-call count — see
    /// [`provider_dirs`](Self::provider_dirs).
    pub dirs: usize,
    /// Text reads that reached the provider, successful or not. A memo hit and
    /// an open-document answer are not provider reads, so this is the number a
    /// recording provider's log shows.
    pub provider_files: usize,
    /// Directory listings that reached the provider, successful or not, one
    /// per **distinct path** (`>= dirs`, because a failed listing is a call but
    /// not a gathered listing). This is the count
    /// [`LoadBudget::max_dirs`] bounds; for the provider **page** count a wide
    /// directory multiplies it by, see
    /// [`provider_dir_pages`](Self::provider_dir_pages).
    pub provider_dirs: usize,
    /// Directory **pages** that reached the provider, successful or not — one
    /// per
    /// [`LoaderIo::read_dir_page`](crate::base_db::LoaderIo::read_dir_page)
    /// call. A directory enumerated over several pages is one
    /// [`provider_dirs`](Self::provider_dirs) path and several pages, so this
    /// is the count [`LoadBudget::max_dir_pages`] bounds and the number a
    /// recording provider's log shows.
    pub provider_dir_pages: usize,
    /// The number of seed files an import-surface load enumerated (the
    /// declared entries plus the SDK entries; C1.2). Zero for a
    /// closure/resource/whole-project load, which is seeded by its targets.
    pub surface_seeds: usize,
    /// Import-walk rounds that ran.
    pub rounds: usize,
    /// The budget cut the load short — the walk stopped at a prefix of the
    /// closure, or the package scan stopped before the last `oh_modules`
    /// entry — so the closure is incomplete. Never `false` while a read was
    /// refused for budget: a refusal sets it.
    pub truncated: bool,
    /// Paths the walk expected but that do not exist (removed from the inputs).
    pub removed: Vec<PathBuf>,
    /// Paths the walk needed but could not read or list, in discovery order
    /// (directory-listing failures follow, sorted by path). The walk skipped
    /// them and kept going, so one broken file never blocks navigation.
    ///
    /// A failure is not a removal, and the two behave differently on a later
    /// load:
    ///
    /// * an unreadable **file** (permissions, invalid UTF-8) keeps serving its
    ///   **last published input** — the previous load's text stays in the
    ///   store, because this load has nothing newer to publish and a failed
    ///   read is no evidence of absence;
    /// * a file the provider reports as *not found* is the opposite: it lands
    ///   in [`removed`](Self::removed) and its input is withdrawn;
    /// * an unlistable **directory** (permissions, invalid encoding) is a
    ///   failure like the first case: nothing below it is resolved, and no
    ///   candidate under it is published as absent.
    pub failures: Vec<(PathBuf, InputError)>,
    /// The ambient/prelude bootstrap could not publish everything it should.
    ///
    /// `true` when a [`SdkBootstrapPlan`] was cut by [`MAX_BOOTSTRAP_FILES`],
    /// when a project file named more ambient candidates than
    /// [`MAX_AMBIENT_NAMES`] allows the scan to report, or when the SDK's
    /// ambient declaration surface was not completely observed
    /// ([`AmbientDiscovery::is_complete`]). This is the SDK-surface statement,
    /// deliberately **separate** from [`truncated`](Self::truncated), which is
    /// about the project closure walk; a caller that needs "the SDK answer may
    /// be missing a declaration" must read this one.
    pub ambient_incomplete: bool,
    /// A bounded trace of the ambient names no SDK declaration answered, in
    /// discovery order and deduplicated ([`SdkBootstrapPlan::unmatched`],
    /// [`MAX_AMBIENT_UNMATCHED`] entries at most). An entry is *positively not
    /// ambient* only when [`ambient_incomplete`](Self::ambient_incomplete) is
    /// false.
    pub ambient_unmatched: Vec<String>,
    /// The expression-position **dynamic imports** the walk could not
    /// **establish**: a non-literal argument (a template, a
    /// variable, a call), a resolved target the view could not turn into a
    /// published entry, a built-in or a lexically impossible specifier, a
    /// ladder answer below an unlistable directory, or a probe the budget
    /// stopped.
    ///
    /// An **established absence** is deliberately *not* here: the ladder probed
    /// every candidate and found nothing, which is a resolved question — the
    /// same fact a static import's 4002 reports, and what the module graph's
    /// `NotFound` verdict carries. Incompleteness means "could not establish",
    /// never "established that there is nothing".
    ///
    /// This is the dynamic-import surface's own completeness statement, on the
    /// same axis as [`truncated`](Self::truncated) (the project closure) and
    /// [`ambient_incomplete`](Self::ambient_incomplete) (the SDK surface): a
    /// caller that decides something from the dynamic-import edges must fail
    /// closed when it is set, and a *resolved* edge is still an answer. It is
    /// deliberately not folded into either sibling — a project with no
    /// dynamic import at all reports `false` whatever else happened, and a
    /// project whose only unresolved dynamic import is a template reports it
    /// without claiming the import closure was cut.
    pub dynamic_import_incomplete: bool,
}

impl LoadReport {
    /// `files + dirs`: the inputs the load gathered — **not** the reads that
    /// reached the provider (an overlay answer counts as a file, a failed
    /// listing as neither). Use [`provider_reads`](Self::provider_reads) for
    /// the provider-call count.
    pub fn reads(&self) -> usize {
        self.files + self.dirs
    }

    /// Every read that reached the provider, successful or not: the honest
    /// counterpart of a recording provider's operation log. [`files`](Self::files)
    /// and [`dirs`](Self::dirs) are gathered inputs, not calls, and a directory
    /// enumerated over several pages is several calls
    /// ([`provider_dir_pages`](Self::provider_dir_pages)).
    pub fn provider_reads(&self) -> usize {
        self.provider_files + self.provider_dir_pages
    }
}

/// What one project preload enumerated and read (roadmap R1): the check
/// targets under the source-root plan and the closure walk that loaded them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectLoad {
    /// The check targets the enumeration found, normalized and sorted: every
    /// source file below the project's source-root plan, plus the open
    /// documents the caller named.
    pub targets: Vec<PathBuf>,
    /// The closure walk's report. It can be larger than the target list: an
    /// import may leave the source roots.
    pub report: LoadReport,
    /// The explicit terminal state of the publication attempt. A refused load
    /// has empty targets/report and carries the admission error here.
    pub terminal: ProjectLoadTerminal,
}

/// How a `ProjectLoad` ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProjectLoadTerminal {
    #[default]
    Published,
    Cancelled,
    Refused(crate::analysis::host::GenerationPublishError),
}

impl ProjectLoad {
    pub(crate) fn refused(error: crate::analysis::host::GenerationPublishError) -> ProjectLoad {
        ProjectLoad {
            terminal: ProjectLoadTerminal::Refused(error),
            ..ProjectLoad::default()
        }
    }

    pub fn publication_refusal(&self) -> Option<crate::analysis::host::GenerationPublishError> {
        match &self.terminal {
            ProjectLoadTerminal::Refused(error) => Some(*error),
            ProjectLoadTerminal::Published | ProjectLoadTerminal::Cancelled => None,
        }
    }

    pub fn was_cancelled(&self) -> bool {
        self.terminal == ProjectLoadTerminal::Cancelled
    }
}

/// Why an explicit single-file or single-directory load failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    Text { path: PathBuf, error: InputError },
    Dir { path: PathBuf, error: InputError },
}

impl LoadError {
    pub fn path(&self) -> &Path {
        match self {
            LoadError::Text { path, .. } | LoadError::Dir { path, .. } => path,
        }
    }

    pub fn error(&self) -> &InputError {
        match self {
            LoadError::Text { error, .. } | LoadError::Dir { error, .. } => error,
        }
    }
}

impl Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Text { path, error } => {
                write!(f, "cannot read {}: {error}", path.display())
            }
            LoadError::Dir { path, error } => {
                write!(f, "cannot list {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// A borrowed cancellation predicate made shareable.
///
/// `Sync` is required, not incidental: an owned loader must be `Send` so a
/// background build can own one on its own thread, and the shared predicate is
/// part of that loader. The borrow is sound for the same reason a borrowed
/// view's is — the reference lives for the loader's own `'a`, which the loader
/// never outlives.
struct SharedCancellation<'a> {
    cancel: &'a (dyn Fn() -> bool + Sync),
}

impl std::fmt::Debug for SharedCancellation<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SharedCancellation")
    }
}

impl<'a> SharedCancellation<'a> {
    /// Share `cancel`.
    fn new(cancel: &'a (dyn Fn() -> bool + Sync)) -> SharedCancellation<'a> {
        SharedCancellation { cancel }
    }
}

impl SharedCancellation<'_> {
    fn cancelled(&self) -> bool {
        (self.cancel)()
    }
}

/// One model a loader reads from: **borrowed** for the one-call shapes
/// ([`ProjectLoader::new`]) and **owned** for a resumable build that outlives
/// the call that started it.
///
/// The distinction is not cosmetic. `new` is the shape the query path uses
/// (`AnalysisHost::prepare_project_answer` builds a loader per revision), and an
/// eager clone of the project, the SDK model or the input store there would
/// copy every package name, declaration path and published file — the whole
/// thing this type exists to avoid. A borrowed loader pays a reference; an
/// owned one pays a refcount.
enum Model<'a, T> {
    Borrowed(&'a T),
    Owned(Arc<T>),
}

impl<T> std::ops::Deref for Model<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        match self {
            Model::Borrowed(model) => model,
            Model::Owned(model) => model,
        }
    }
}

/// Reads files and directories through one provider and gathers them into an
/// [`InputTransaction`].
///
/// # Two lifetimes, and why
///
/// `'a` covers everything the loader **owns or shares**: the provider
/// ([`io`](Self::new)), the overlay view, the cancellation predicate and the
/// seam. `'m` covers the models it **borrows**: the project, the SDK and the
/// declared-language store. They are split because the owned views make `'a`
/// observable to the destructor (a `dyn` object's drop may read the references
/// it was built from), while a borrowed model is a plain reference whose drop is
/// a no-op. Tying the two together would force `&self.project` to stay borrowed
/// until the loader is dropped, so `host.apply(loader.transaction())` — the
/// shape every one-call caller writes — would stop compiling; keeping them
/// apart keeps a borrowed loader free of the host's `&mut` again.
pub struct ProjectLoader<'a, 'm> {
    /// The provider this load reads through, owned: a resumable build outlives
    /// the call that started it. Production already holds it as an
    /// `Arc`; a borrowed caller pays one refcount.
    io: Arc<dyn LoaderIo + 'a>,
    project: Model<'m, ProjectModel>,
    sdk: Model<'m, SdkModel>,
    registry: crate::base_db::SourceRootRegistry,
    /// The open overlays the load plans from, held by `Arc` rather than
    /// borrowed: a resumable build outlives the call that started it (the host
    /// keeps the cursor across state-owner turns, and a background build owns
    /// its loader on another thread entirely), so the view it reads must
    /// outlive that call and be `Send + Sync`. `None` for a loader whose caller
    /// passes the view to each entry point
    /// ([`ProjectLoader::with_owned_documents`]).
    documents: Option<Arc<dyn InputView + Send + Sync + 'a>>,
    /// The input store whose declared languages the *planning* derivation
    /// consults ([`Inputs::language_of`]). Without it a load derives every
    /// path's language from its extension, which is exactly what a load that
    /// never saw a `didOpen` should do.
    declarations: Option<Model<'m, Inputs>>,
    budget: LoadBudget,
    seam: SeamView<'a>,
    removed: Vec<PathBuf>,
    /// Candidate paths a resolver ladder probed and did not find: they are
    /// accurate "absent file" inputs, so a stale input for a deleted
    /// dependency disappears on the next load.
    absent_candidates: Vec<PathBuf>,
    /// Paths whose imports were planned from an open buffer instead of a
    /// provider read; they are VFS-known files, just not inputs.
    document_files: BTreeSet<PathBuf>,
    failures: Vec<(PathBuf, InputError)>,
    rounds: usize,
    truncated: bool,
    /// Whether the ambient bootstrap could not publish everything it should:
    /// a plan was cut by a bound, a project file named more ambient candidates
    /// than its scan reports, or the SDK's ambient declaration surface was not
    /// completely observed. The walk's own [`truncated`](Self::truncated) is a
    /// project-closure statement; this is the SDK-surface one, and neither
    /// implies the other.
    ambient_incomplete: bool,
    /// A bounded trace of the ambient names no SDK declaration answered, in
    /// discovery order (see [`SdkBootstrapPlan::unmatched`]).
    ambient_unmatched: Vec<String>,
    /// The per-batch work limits the resumable project load obeys.
    batch: BatchBudget,
    /// The cancellation predicate the caller supplied, observed at every
    /// deterministic batch checkpoint (before each provider read). Held by `Arc`
    /// for the same reason the overlays are: a resumable build outlives the call
    /// that started it, and a background build owns one on another thread.
    cancel: Option<Arc<dyn Fn() -> bool + Send + Sync + 'a>>,
    /// The resumable project cursor: which phase is running and exactly which
    /// work is still pending in it. See [`ProjectLoader::step_project`].
    phase: ProjectPhase,
    /// What the current closure walk is the closure of.
    closure_stage: ClosureStage,
    /// The open documents [`ProjectLoader::start_project`] was seeded with.
    open_documents: Vec<PathBuf>,
    /// Whether the project load includes the resource-root phase.
    include_resources: bool,
    /// Whether the cursor stops once the source enumeration finishes.
    ///
    /// [`ProjectLoader::source_targets`] is the standalone enumeration entry
    /// point: it answers the target list and nothing else, so its cursor ends at
    /// [`ProjectPhase::Sources`] instead of running the import walk, the module
    /// manifests and the workspace-package entries a whole-project load would.
    enumeration_only: bool,
    /// The check targets the source enumeration found.
    enumerated: BTreeSet<PathBuf>,
    /// Pending source directories and the ones already listed (a stack walk,
    /// never recursion, and never an unbounded `collect`). Each entry carries
    /// whether it is a **resume**: `false` reads the directory's accumulated
    /// listing (or its first provider page), `true` fetches its next page
    source_stack: Vec<(PathBuf, bool)>,
    source_visited: BTreeSet<PathBuf>,
    /// The pending closure frontier, the next round's discovered targets, the
    /// paths already loaded, and the package index the walk resolves against.
    closure_frontier: Vec<PathBuf>,
    closure_next: BTreeSet<PathBuf>,
    closure_loaded: BTreeSet<PathBuf>,
    /// The per-module package set the walk resolves against: a
    /// file resolves through its **own** module's index, never a project-wide
    /// union.
    closure_packages: Option<PackageSet>,
    /// A package set a caller already built for this closure (the import
    /// surface builds one to enumerate entries; the closure must resolve the
    /// same facts instead of scanning a second time).
    seeded_packages: Option<PackageSet>,
    /// SDK declaration files whose documentation links have already been
    /// planned. A file reached as a documentation page is still scanned: a
    /// page linked by one comment (`{@link text}`) may itself link the pages
    /// (`{@link ./symbol_span}`) the first one never names.
    doc_link_scanned: BTreeSet<PathBuf>,
    /// How many documentation page files this load has added, bounded by
    /// [`MAX_DOC_LINK_PAGES_TOTAL`].
    doc_link_added: usize,
    /// The number of seed entries an import-surface load enumerated (issue
    ///  C1.2): only declared entries plus the SDK, never every installed
    /// entity of every module.
    surface_seeds: usize,
    /// Whether the current closure round has been counted into `rounds`.
    closure_round_started: bool,
    /// Pending module manifests, in deterministic module order.
    manifest_queue: Vec<PathBuf>,
    /// Pending path-reference anchor directories: the directories a
    /// configuration path value's parent is looked up in, so a query can prove
    /// a name absent without reading a directory itself.
    anchor_stack: Vec<PathBuf>,
    /// Pending resource directories, the ones already listed, and the
    /// configuration files their listings named but have not been read yet.
    /// The boolean on each entry has the same resume meaning as
    /// [`source_stack`](Self::source_stack).
    resource_stack: Vec<(PathBuf, bool)>,
    resource_visited: BTreeSet<PathBuf>,
    resource_files: Vec<PathBuf>,
    /// Bounded preview bytes for every previewable image the resource walk
    /// visited. A `None` value is a **visited but not previewable** result
    /// (over the read bound, unreadable, vanished): it is published as an
    /// explicit removal so a hover cannot keep displaying bytes from a
    /// previous generation.
    previews: BTreeMap<PathBuf, Option<Arc<[u8]>>>,
    /// The batch accounting: the memo counters at the batch's start and whether
    /// the batch has done any provider read at all. A batch with no progress
    /// never suspends, so a zero batch limit still makes progress (one unit per
    /// batch) instead of spinning.
    batch_files_base: usize,
    batch_dirs_base: usize,
    batch_bytes_base: usize,
    batch_progress: bool,
    /// The cancellation predicate fired during a step.
    cancelled: bool,
    /// The targets the current project load enumerated, captured when the
    /// target closure is seeded so every terminal [`ProjectLoad`] carries the
    /// same list.
    targets_snapshot: Vec<PathBuf>,
    /// Whether a dynamic import the walk saw could not be established
    /// ([`LoadReport::dynamic_import_incomplete`]).
    dynamic_import_incomplete: bool,
}

impl<'a, 'm> ProjectLoader<'a, 'm> {
    /// A loader for `project`/`sdk` reading through `io`.
    ///
    /// The three are **borrowed**: this is the one-call shape, so no model is
    /// copied ([`owned`](Self::owned) is the shape a resumable build uses, issue
    /// `io` is the owned-view lifetime `'a`; the two models are the
    /// borrowed-model lifetime `'m` (see the type's own documentation).
    pub fn new(
        io: &'a dyn LoaderIo,
        project: &'m ProjectModel,
        sdk: &'m SdkModel,
    ) -> ProjectLoader<'a, 'm> {
        ProjectLoader::assemble(
            Arc::new(SharedLoaderIo::new(io)),
            SeamView::new(io),
            Model::Borrowed(project),
            Model::Borrowed(sdk),
            ProjectSourceRoots::from_project(project).registry(),
        )
    }

    /// A loader that **owns** its provider, project and SDK: the same contract
    /// as [`new`](Self::new), for a caller that keeps the loader alive past the
    /// call that built it — a resumable build the host steps across state-owner
    /// turns.
    pub fn owned(
        io: Arc<dyn LoaderIo + 'a>,
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
    ) -> ProjectLoader<'a, 'static> {
        let registry = ProjectSourceRoots::from_project(&project).registry();
        let seam = SeamView::shared(io.clone());
        ProjectLoader::assemble(io, seam, Model::Owned(project), Model::Owned(sdk), registry)
    }

    fn assemble(
        io: Arc<dyn LoaderIo + 'a>,
        seam: SeamView<'a>,
        project: Model<'m, ProjectModel>,
        sdk: Model<'m, SdkModel>,
        registry: crate::base_db::SourceRootRegistry,
    ) -> ProjectLoader<'a, 'm> {
        ProjectLoader {
            io,
            project,
            sdk,
            registry,
            documents: None,
            declarations: None,
            budget: LoadBudget::default(),
            seam,
            removed: Vec::new(),
            absent_candidates: Vec::new(),
            document_files: BTreeSet::new(),
            failures: Vec::new(),
            rounds: 0,
            truncated: false,
            ambient_incomplete: false,
            ambient_unmatched: Vec::new(),
            batch: BatchBudget::default(),
            cancel: None,
            phase: ProjectPhase::Idle,
            closure_stage: ClosureStage::Standalone,
            open_documents: Vec::new(),
            include_resources: false,
            enumeration_only: false,
            enumerated: BTreeSet::new(),
            source_stack: Vec::new(),
            source_visited: BTreeSet::new(),
            closure_frontier: Vec::new(),
            closure_next: BTreeSet::new(),
            closure_loaded: BTreeSet::new(),
            closure_packages: None,
            seeded_packages: None,
            doc_link_scanned: BTreeSet::new(),
            doc_link_added: 0,
            surface_seeds: 0,
            closure_round_started: false,
            manifest_queue: Vec::new(),
            anchor_stack: Vec::new(),
            resource_stack: Vec::new(),
            resource_visited: BTreeSet::new(),
            resource_files: Vec::new(),
            previews: BTreeMap::new(),
            batch_files_base: 0,
            batch_dirs_base: 0,
            batch_bytes_base: 0,
            batch_progress: false,
            cancelled: false,
            targets_snapshot: Vec::new(),
            dynamic_import_incomplete: false,
        }
    }

    /// Plan against open editor buffers first: an unsaved buffer's imports are
    /// the ones the loader must follow, and its text is not read from disk.
    ///
    /// The view is **owned** (`Arc`) and `Send + Sync`, not borrowed: a load
    /// outlives the call that built its loader — the host steps a resumable
    /// build across state-owner turns, and a background build owns its loader
    /// on another thread — so the view it reads must outlive that call and be
    /// shareable. A caller with a borrowed view captures the text it needs
    /// first; the host's own [`OverlayDocuments`](crate::analysis::host) is
    /// exactly that capture.
    pub fn with_owned_documents(
        mut self,
        documents: Arc<dyn InputView + Send + Sync + 'a>,
    ) -> ProjectLoader<'a, 'm> {
        self.documents = Some(documents);
        self
    }

    /// Plan against the languages clients declared for paths, read from the
    /// input store that holds them (see [`Inputs::language_of`]).
    ///
    /// The declared language is part of a file's `ParseConfig`, and a
    /// `ParseConfig` decides how the parser reads the file's import items: a
    /// load that planned a `.ts` declared `arkts` under the TypeScript grammar
    /// would discover a different closure than the one the snapshot parses —
    /// and could miss an ArkTS-only item, or follow one that is not there. With
    /// the store's derivation the two agree, and the transaction publishes each
    /// file under the language it was planned with, because
    /// [`Inputs::set_file`] re-applies the declaration.
    pub fn with_declarations(mut self, inputs: &'m Inputs) -> ProjectLoader<'a, 'm> {
        self.declarations = Some(Model::Borrowed(inputs));
        self
    }

    /// Declare languages from an **owned** input store: the same contract as
    /// [`with_declarations`](Self::with_declarations), for a caller that keeps
    /// the loader alive past the call that built it.
    pub fn with_owned_declarations(mut self, inputs: Arc<Inputs>) -> ProjectLoader<'a, 'm> {
        self.declarations = Some(Model::Owned(inputs));
        self
    }

    /// Replace the default read budget.
    ///
    /// The budget also carries the directory **page size**
    /// ([`LoadBudget::max_dir_entries`]), so the seam this loader reads
    /// through applies the same policy from here on.
    pub fn with_budget(mut self, budget: LoadBudget) -> ProjectLoader<'a, 'm> {
        self.budget = budget;
        self.seam = self.seam.with_entry_limit(budget.max_dir_entries);
        self
    }

    /// Replace the default per-batch work limits.
    ///
    /// The batch budget governs how much one [`step_project`](Self::step_project)
    /// call reads. It never truncates the final table; that is
    /// [`LoadBudget`]'s job.
    pub fn with_batch(mut self, batch: BatchBudget) -> ProjectLoader<'a, 'm> {
        self.batch = batch;
        self
    }

    /// Replace the load's directory candidate-snapshot budget.
    ///
    /// `0` disables the cache: every directory page takes the provider's
    /// streaming path, which is how the performance harness measures the
    /// pre- algorithm through this same loader and provider. The budget is a
    /// **memory** bound, not a completeness bound: a spent budget falls back to
    /// streaming and answers the same entries, cursor and truncation facts.
    ///
    /// Call it before the first [`step_project`](Self::step_project): it
    /// replaces the load's memo, so a step already taken would be forgotten.
    pub fn with_dir_snapshot_budget(mut self, bytes: usize) -> ProjectLoader<'a, 'm> {
        self.seam = self
            .seam
            .with_shared_memo(Arc::new(SeamMemo::with_dir_snapshot_budget(bytes)));
        self
    }

    /// Observe `cancel` at every deterministic batch checkpoint. A load that
    /// observes it stops at the next checkpoint and answers
    /// [`LoadStep::Cancelled`].
    ///
    /// `Sync` is required so the shared predicate is `Send + Sync` — see the
    /// field's own note.
    pub fn with_cancellation(
        mut self,
        cancel: &'a (dyn Fn() -> bool + Sync),
    ) -> ProjectLoader<'a, 'm> {
        // A borrowed predicate is wrapped the same way: the borrow is `'a`, the
        // loader's own lifetime, so the `Arc` never outlives what it points at.
        let shared = Arc::new(SharedCancellation::new(cancel));
        self.cancel = Some(Arc::new(move || shared.cancelled()));
        self
    }

    /// Observe an **owned** cancellation predicate: the same contract as
    /// [`with_cancellation`](Self::with_cancellation), for a caller that keeps
    /// the loader alive past the call that built it.
    pub fn with_owned_cancellation(
        mut self,
        cancel: Arc<dyn Fn() -> bool + Send + Sync + 'a>,
    ) -> ProjectLoader<'a, 'm> {
        self.cancel = Some(cancel);
        self
    }

    /// Begin a whole-project load of `open_documents` and optionally the
    /// resource roots, resetting the cursor.
    ///
    /// The load is then driven by [`step_project`](Self::step_project) one
    /// batch at a time; nothing is published until it reaches a terminal step.
    pub fn start_project(&mut self, open_documents: &[PathBuf], include_resources: bool) {
        self.begin_project_cursor(open_documents, include_resources);
    }

    /// Run one batch of the project load begun by
    /// [`start_project`](Self::start_project).
    ///
    /// The batch stops when [`BatchBudget`] is spent, and this returns
    /// [`LoadStep::Suspended`]; the next call resumes the exact same cursor. The
    /// batch limits are deltas of the shared memo counters, so a suspended load
    /// never re-reads what an earlier batch already gathered (a memo hit is
    /// free).
    ///
    /// The phase order is the whole-project preload: source-root enumeration →
    /// the targets' import closure → module manifests → the path-reference
    /// anchors (the project root, every module root and every module's
    /// `src/main`) → workspace-package entries and their closure → resource
    /// roots. The module manifests are read **after** the target closure and
    /// their entry probes after that, so the walk's own pages are always
    /// published before an optional manifest read can spend the total budget;
    /// the anchors are one listing each, and a missing one is published as
    /// absence rather than failing the load.
    pub fn step_project(&mut self) -> LoadStep {
        self.reset_batch();
        loop {
            if self.cancel_fired() {
                self.cancelled = true;
                return LoadStep::Cancelled;
            }
            if self.batch_spent() {
                return LoadStep::Suspended;
            }
            let work = match self.phase {
                ProjectPhase::Idle | ProjectPhase::Done => return self.terminal_step(),
                ProjectPhase::Sources => self.step_sources(),
                ProjectPhase::Closure => self.step_closure(),
                ProjectPhase::Manifests => self.step_manifests(),
                ProjectPhase::Anchors => self.step_anchors(),
                ProjectPhase::Resources => self.step_resources(),
            };
            match work {
                Work::Progress => continue,
                Work::Done => self.advance_phase(),
            }
        }
    }

    /// What the load read so far.
    pub fn report(&self) -> LoadReport {
        let memo = self.seam.memo();
        // A directory the provider could not list is a failure even when no
        // caller recorded it: nothing below it could be resolved, and the walk
        // must not look as if it answered.
        let mut failures = self.failures.clone();
        failures.extend(memo.unlistable_dirs());
        // A listing the seam could not fully enumerate is a prefix of the directory,
        // wherever it was read from: the source-root enumeration, the `oh_modules`
        // package scan, or a resolver probe. Since the loader's own
        // walks complete wide directories by paging, so a truncated memo listing
        // is a genuine incompleteness (a first-page failure, a hard provider
        // truncation, or an enumeration the page budget stopped), never merely a
        // directory wider than one page. Folding the memo's own flags in here is
        // what makes "no route can lose a truncation" true rather than a promise
        // each call site has to keep.
        let dirs_truncated = memo.dirs().iter().any(|(_, listing)| listing.truncated());
        LoadReport {
            files: memo.text_count() + self.document_files.len(),
            dirs: memo.dirs().len(),
            provider_files: memo.text_calls(),
            provider_dirs: memo.dir_calls(),
            provider_dir_pages: memo.dir_pages(),
            surface_seeds: self.surface_seeds,
            rounds: self.rounds,
            truncated: self.truncated || dirs_truncated,
            removed: self.removed.clone(),
            failures,
            ambient_incomplete: self.ambient_incomplete,
            ambient_unmatched: self.ambient_unmatched.clone(),
            dynamic_import_incomplete: self.dynamic_import_incomplete,
        }
    }

    /// Read one file into the gather buffer. `Err` carries the reason (missing
    /// paths are [`InputError::NotFound`]); nothing panics.
    ///
    /// # The budget governs this route too
    ///
    /// A read that would reach the provider past [`LoadBudget::max_files`] is
    /// refused exactly like the walk's reads ([`load_reachable`](Self::load_reachable)),
    /// through the same counters: the refusal sets
    /// [`LoadReport::truncated`], spends the memo's accounting of an attempted
    /// read, and answers [`InputError::Unreadable`] — never "missing" — so a
    /// caller that publishes the outcome cannot turn a budget stop into
    /// evidence of absence. A memo hit is free and is never refused.
    ///
    /// This method is **public for the watcher's classification probe** (it is
    /// how an extension-less path is told apart from a directory) and for
    /// explicit single-file loads; both go through the budget, so no route can
    /// perform a provider read the budget did not account for.
    pub fn load_file(&mut self, path: &Path) -> Result<(), LoadError> {
        if text_budget_stops(self.seam.memo(), self.budget, path) {
            self.truncated = true;
            return Err(LoadError::Text {
                path: path.to_path_buf(),
                error: text_budget_stop(path),
            });
        }
        // The generation, not the legacy shared allocation: the load only needs
        // the read to have happened, and materialising an `Arc<str>` for a
        // mapped generation would copy the file for nothing.
        self.seam
            .memo()
            .read_file_text(self.io.as_ref(), path)
            .map(|_| ())
            .map_err(|error| LoadError::Text {
                path: path.to_path_buf(),
                error,
            })
    }

    /// List one directory into the gather buffer.
    ///
    /// Budget-governed like [`load_file`](Self::load_file) and the walk's
    /// listing step: a listing that would reach the provider past
    /// [`LoadBudget::max_dirs`] or [`LoadBudget::max_dir_pages`] is refused as
    /// [`InputError::Unreadable`] and recorded as truncation, so a burst of
    /// watched-file events cannot drive provider listings past every declared
    /// limit. A directory the memo already holds — complete *or* partially
    /// enumerated — is a free memo hit and is never refused.
    pub fn load_dir(&mut self, dir: &Path) -> Result<(), LoadError> {
        if dir_budget_stops(self.seam.memo(), self.budget, dir)
            || dir_page_budget_stops_on_miss(self.seam.memo(), self.budget, dir)
        {
            self.truncated = true;
            return Err(LoadError::Dir {
                path: dir.to_path_buf(),
                error: dir_budget_stop(dir),
            });
        }
        self.seam
            .memo()
            .read_dir(self.io.as_ref(), dir, self.budget.max_dir_entries)
            .map(|_| ())
            .map_err(|error| LoadError::Dir {
                path: dir.to_path_buf(),
                error,
            })
    }

    /// Read the import closure reachable from `seeds` and report what was read.
    ///
    /// One round loads the frontier; the imports of every loaded file are
    /// resolved against the gathered inputs, and the targets form the next
    /// frontier. A target that does not exist is reported as removed (so a
    /// published input for a deleted file is dropped); one that cannot be read
    /// is reported as a failure and does not stop the walk.
    ///
    /// The budget bounds the whole load, package scan included. A refusal is
    /// recorded as truncation and answered as "unavailable" rather than
    /// "missing", so a budget cut never masquerades as probed absence.
    pub fn load_reachable(&mut self, seeds: &[PathBuf]) -> LoadReport {
        self.begin_closure_cursor(seeds);
        self.run_project().report
    }

    /// Publish every SDK package entry and installed `oh_modules` package
    /// entry this project can import from, plus the closure their own
    /// re-exports need.
    ///
    /// This is the load half of the import catalog's read boundary: the catalog
    /// itself reads nothing, so the modules it must index — a kit barrel no
    /// project file imports yet, an `oh_modules` package nobody depends on —
    /// have to be published by a bounded load first. Entry resolution goes
    /// through the same budget-enforcing view as every other read, so the
    /// directory listings the ladders need land in the transaction too, and the
    /// closure walk then follows the entries' own re-exports.
    ///
    /// Returns the walk's report; a budget that cuts it is reported, and the
    /// catalog's coverage ledger then names the packages whose surface is
    /// missing.
    pub fn load_import_surface(&mut self) -> LoadReport {
        let truncated = Cell::new(false);
        let mut entries: BTreeSet<PathBuf> = BTreeSet::new();
        let packages = {
            let view = self.bounded_view(&truncated);
            let packages = PackageSet::of(&self.project, &view);
            // The plan is the one declaration fact: it reads the
            // module/root manifests through this view (metadata) and gives the
            // declared surface no consumer re-derives.
            let plan = DependencyPlan::of_with_packages(&self.project, &view, packages.clone());
            let mut package_dirs = BTreeSet::new();
            for name in self.sdk.packages() {
                let Some(target) = self.sdk.resolve_target(name) else {
                    continue;
                };
                if let Some(entry) = target.resolve_entry(&view) {
                    entries.insert(path_key(&entry));
                }
            }
            entries.extend(
                self.sdk
                    .compiler_declaration_files()
                    .iter()
                    .map(|path| path_key(path)),
            );
            entries.extend(
                self.sdk
                    .standard_library_files()
                    .iter()
                    .map(|path| path_key(path)),
            );
            // One entry per **declared** installed entity:
            // declared-and-installed-but-unused packages are seeded, an
            // installed package nobody declares or imports is not. Two modules'
            // copies of one name are two entries; deduplicating by path keeps a
            // shared project-root install from being read twice.
            // Root-declared packages are importable from every module, so
            // their entries are seeded once (the path dedup below makes the
            // per-module copy free).
            for name in plan.root_declared_names() {
                let Some(dir) = plan.packages().project_index().resolve(name) else {
                    continue;
                };
                package_dirs.insert(dir.clone());
                if let Some(entry) = crate::resolution::target::ModuleTarget::Directory(dir.clone())
                    .resolve_entry(&view)
                {
                    entries.insert(path_key(&entry));
                }
            }
            for module in &self.project.modules {
                let surface = plan.declared_surface(&module.name);
                for name in &surface.names {
                    let dir = plan
                        .packages()
                        .resolve(&module.name, name)
                        .map(|entity| entity.install_dir.clone())
                        .or_else(|| plan.packages().project_index().resolve(name).cloned());
                    let Some(dir) = dir else {
                        // Declared but not installed: never fabricate a symbol
                        // or read a directory for it.
                        continue;
                    };
                    package_dirs.insert(dir.clone());
                    if let Some(entry) =
                        crate::resolution::target::ModuleTarget::Directory(dir).resolve_entry(&view)
                    {
                        entries.insert(path_key(&entry));
                    }
                }
            }
            for dir in package_dirs {
                entries.extend(package_source_declaration_files(&view, &dir, &truncated));
            }
            plan.packages().clone()
        };
        self.truncated |= truncated.get();
        // The closure resolves against the very set this surface enumerated, so
        // a package entry's own relative re-exports are published without a
        // second, possibly differently-bounded scan.
        self.seeded_packages = Some(packages);
        let seeds: Vec<PathBuf> = entries.into_iter().collect();
        self.surface_seeds = seeds.len();
        self.load_reachable(&seeds)
    }

    /// Enumerate the project's check targets: every source file below the
    /// source-root plan, found by a bounded recursive listing.
    ///
    /// The listings this reads are part of the load like any other read: they
    /// go through the same memo and the same budget, [`transaction`]
    /// publishes them, and a directory that could not be listed is reported by
    /// [`report`](Self::report) instead of being silently skipped. A source
    /// root the provider reports as missing is a published negative probe, not
    /// a failure; a directory that failed to read and a walk the directory
    /// budget cut short both set [`LoadReport::truncated`] — through the
    /// budget view or here — so a caller can tell a complete enumeration from
    /// a prefix of one.
    ///
    /// Directories are visited in a deterministic order and each path is
    /// listed at most once, so the result does not depend on the order the
    /// provider returns entries in. A symlink cycle is bounded by the
    /// directory budget like any other pathological tree.
    ///
    /// [`transaction`]: Self::transaction
    pub fn source_targets(&mut self) -> Vec<PathBuf> {
        self.begin_sources_cursor();
        self.run_project().targets
    }

    /// Read the project's resource roots: every directory below
    /// `<module>/src/main/resources`, `<project>/AppScope/resources` and every
    /// declared dependency's resource root, every release-configuration file's
    /// text (`.json`/`.json5`), and the listings that name the binary
    /// media/profile files.
    ///
    /// This is the resource half of the preload. It runs through the same
    /// [`LoaderIo`] seam, the same read memo and the same [`LoadBudget`] as the
    /// source walk, so one load is one bounded observation. Directory listings
    /// are published (they are the existence proof the IO-free index build
    /// reads), and configuration files are read for their text; a binary media
    /// file is deliberately **not** read — the index needs its name, not its
    /// bytes. A directory the budget refused sets `truncated`; the resource
    /// index then reports the resulting gap instead of claiming completeness.
    ///
    /// The dependency roots come from
    /// [`resource_roots`](Self::resource_roots), which derives them from
    /// the project's **declared** dependencies through the same bounded view:
    /// reading the manifests and listing `oh_modules` is a load read like any
    /// other, and a manifest the budget did not reach simply leaves that
    /// dependency's resources unread — which the visibility query then reports.
    pub fn load_resource_targets(&mut self) -> LoadReport {
        self.begin_resources_cursor();
        self.run_project().report
    }

    /// Read one previewable image's bounded preview bytes for a watcher event,
    /// without re-walking the resource tree.
    ///
    /// A media file is not text and is not a source module, so the ordinary
    /// watched-file path (which reads text and its import closure) cannot
    /// refresh it. `true` when the path names a previewable image and the read
    /// was attempted — the bytes (or their absence) are published by the
    /// loader's ordinary [`transaction`](Self::transaction).
    pub fn load_media_preview(&mut self, path: &Path) -> bool {
        if crate::resources::preview::image_mime(path).is_none() {
            return false;
        }
        let file = path_key(path);
        let preview = self
            .io
            .read_bytes(&file, crate::resources::preview::MAX_PREVIEW_BYTES)
            .ok();
        self.seam
            .memo()
            .note_preview_read(preview.as_ref().map_or(0, |bytes| bytes.len()));
        self.previews.insert(file, preview);
        self.batch_progress = true;
        true
    }

    /// This project's resource roots, dependency roots included, read through
    /// this loader's own budget-enforcing view.
    ///
    /// The declared dependencies come from the project's manifests and the
    /// installed-package layout, so deriving them is a **read**: the manifests
    /// the project discovery read are published by
    /// [`step_manifests`](Self::step_manifests) (a load phase that runs before
    /// the resource half) and the `oh_modules` listings are taken
    /// here through the memo. A budget stop leaves the dependency list short,
    /// and the index then reports the missing scopes instead of pretending the
    /// project has none.
    ///
    /// The product/source-set plan is derived through the **same** view, so the
    /// source sets the served product activates are read as part of this load
    /// and published like every other input: a source set the plan could not
    /// prove (its directory is absent, or the budget refused the probe) simply
    /// contributes no root.
    fn resource_roots(&self) -> Vec<PathBuf> {
        let truncated = Cell::new(false);
        let view = self.bounded_view(&truncated);
        let dependencies = crate::resources::ResourceDependencies::of(&self.project, &view);
        let plan = ProductPlan::of(&self.project, &view, &ProductLimits::default());
        resource_root_paths(&self.project, &dependencies, &plan)
    }

    /// Enumerate the project's check targets and read the import closure of
    /// every one of them.
    ///
    /// `open_documents` names the editor buffers the caller wants planned
    /// from: their unsaved text is authoritative for as long as they are open,
    /// so they are seeds too. The returned [`ProjectLoad`] carries the
    /// enumerated targets and the walk's report — the inputs themselves are
    /// the caller's to publish with [`transaction`](Self::transaction), which
    /// is what makes the whole preload one atomic step.
    ///
    /// Every module's own `oh-package.json5` is read **after** the walk
    /// ([`step_manifests`](Self::step_manifests)). It names the
    /// module as a *package* — the specifier a sibling module imports it by
    /// ([`ProjectModel::workspace_package`]) — so it is project input like any
    /// other, and publishing it here is what lets the resolution ladder answer
    /// a workspace-package specifier from the frozen inputs instead of asking
    /// the provider during a query. The manifests are read through the same
    /// seam, memo and budget as every other read in this load, but **last**:
    /// the walk is what publishes the project's own sources, and it must not be
    /// starved by a manifest read that spends the file budget first. Each named
    /// package's entry then joins the load in a second short walk
    /// ([`workspace_package_entries`](Self::workspace_package_entries)) so a
    /// sibling's module-root barrel is published too.
    ///
    /// [`ProjectModel::workspace_package`]: crate::project::model::ProjectModel::workspace_package
    pub fn load_project(&mut self, open_documents: &[PathBuf]) -> ProjectLoad {
        self.start_project(open_documents, false);
        self.run_project()
    }

    /// The entry files the workspace's own packages publish, in deterministic
    /// path order.
    ///
    /// A module is a *package* when its `oh-package.json5` declares a name; the
    /// name is what a sibling imports it by. The manifests were just read (see
    /// [`step_manifests`](Self::step_manifests)), so the declared names are
    /// answerable from the memo without a provider call
    /// ([`SeamMemo::held_text`]); the entry probes that follow go through the
    /// same budget-enforcing view as every other load read.
    ///
    /// This is what makes a workspace sibling's entry a *published input* even
    /// when it sits at the module root, outside every source root — the shape
    /// DevEco's shared-library template ships (`Index.ets` next to `src/`).
    /// Resolution at query time then finds a file the snapshot can load instead
    /// of falling back to the import binding.
    ///
    /// A module without a usable name contributes nothing, and a budget that
    /// refuses an entry probe sets [`truncated`](Self::truncated): the entry is
    /// then unknown, which is exactly what the report must say.
    ///
    /// # An unparsable manifest is a failure, not a skip
    ///
    /// A manifest the loader **read** and could not parse is different from one
    /// that is absent. The name it failed to yield is what decides whether this
    /// module's workspace entry is a published input, so the closure this
    /// function seeds cannot be shown to be the project's — the table may be
    /// short, and nothing else in the load can tell. That is a
    /// [`failures`](Self::failures) entry, which
    /// [`InputCompleteness::failures`](crate::analysis::snapshot::InputCompleteness::failures)
    /// carries into the host's claim and which therefore makes the generation
    /// `Failed` and refuses whole-project answers.
    ///
    /// The module still contributes nothing to the entry list — there is no name
    /// to plan from — but the load says so out loud. A manifest that is simply
    /// missing is *not* this case: `step_manifests` records its absence and a
    /// module that ships no manifest claims no name, which is knowledge.
    fn workspace_package_entries(&mut self) -> Vec<PathBuf> {
        let mut entries = Vec::new();
        let refused = {
            let truncated = Cell::new(false);
            let view = self.bounded_view(&truncated);
            for module in &self.project.modules {
                let manifest_path = path_key(&module.root.join("oh-package.json5"));
                let Some(text) = self.seam.memo().held_text(&manifest_path) else {
                    continue;
                };
                let package = match manifest::parse_oh_package(&text, &manifest_path) {
                    Ok(package) => package,
                    Err(error) => {
                        // Recorded once per manifest: this loop runs once per
                        // `Entries` closure seed, and a seed happens once per
                        // project load.
                        self.failures.push((
                            manifest_path.clone(),
                            InputError::InvalidManifest {
                                path: manifest_path.clone(),
                                reason: error.to_string(),
                            },
                        ));
                        continue;
                    }
                };
                if package.name.trim().is_empty() {
                    continue;
                }
                if let Some(entry) = workspace_module_entry(&view, module) {
                    entries.push(entry);
                }
            }
            truncated.get()
        };
        self.truncated |= refused;
        entries.sort();
        entries.dedup();
        entries
    }

    /// The whole-project preload: [`load_project`](Self::load_project)'s
    /// enumeration and walk, then the resource-root walk
    /// ([`load_resource_targets`](Self::load_resource_targets)), returning the
    /// one **cumulative** report of both.
    ///
    /// The report is re-derived after the second step on purpose. A resource
    /// directory the budget refused sets the same `truncated` flag, the same
    /// failure list and the same provider counters as one the source walk
    /// refused, and the caller's completeness verdict
    /// (`InputCompleteness`) and the resource index's own completeness must see
    /// that. Returning the first step's report would let a truncated resource
    /// walk look like a complete load.
    ///
    /// Both steps are driven as batches by the shared cursor
    /// ([`start_project`](Self::start_project)/[`step_project`](Self::step_project)),
    /// so a project larger than one [`BatchBudget`] still produces one complete
    /// report and one atomic transaction.
    pub fn load_project_with_resources(&mut self, open_documents: &[PathBuf]) -> ProjectLoad {
        self.start_project(open_documents, true);
        self.run_project()
    }

    // ------------------------------------------------ the resumable cursor

    /// Drive the cursor begun by [`start_project`](Self::start_project) to its
    /// terminal step, running as many batches as it takes.
    fn run_project(&mut self) -> ProjectLoad {
        loop {
            match self.step_project() {
                LoadStep::Suspended => continue,
                LoadStep::Complete(load) | LoadStep::Failed(load) => return load,
                // A cancelled walk carries no claim. The caller must not
                // publish it; reporting the partial shape (marked truncated) is
                // the honest description of what was read before the stop.
                LoadStep::Cancelled => {
                    self.truncated = true;
                    return self.project_load();
                }
            }
        }
    }

    /// The load a terminal step carries.
    fn project_load(&self) -> ProjectLoad {
        ProjectLoad {
            targets: self.targets(),
            report: self.report(),
            terminal: ProjectLoadTerminal::Published,
        }
    }

    /// What the load read so far, as a [`ProjectLoad`], for a caller that is
    /// abandoning the cursor (a cancellation).
    ///
    /// The report is the honest partial observation: the cancellation is
    /// recorded as truncation by the caller, so the shape can never be mistaken
    /// for a finished generation.
    pub fn partial_load(&self) -> ProjectLoad {
        self.project_load()
    }

    /// The target list a terminal [`ProjectLoad`] carries: the enumeration plus
    /// the open documents once the target closure was seeded, and the bare
    /// enumeration for a sources-only walk.
    fn targets(&self) -> Vec<PathBuf> {
        if self.targets_snapshot.is_empty() {
            self.enumerated.iter().cloned().collect()
        } else {
            self.targets_snapshot.clone()
        }
    }

    fn terminal_step(&self) -> LoadStep {
        // Truncation is the walk's own "I was stopped" statement. A failure is
        // different and equally disqualifying: the load was not stopped, but a
        // path it needed could not be read, so the table it produced cannot be
        // shown to be the project's. Both make the generation `Failed` (issue
        // — the historical distinction between them is *why*, and the
        // report carries that.
        //
        // The failure arm is deliberately **not** folded into `truncated`:
        // `truncated` means "a bound cut this walk", and a caller that saw it
        // set for an unreadable file would misreport the cause. The host reads
        // both.
        if self.truncated || !self.report().failures.is_empty() {
            LoadStep::Failed(self.project_load())
        } else {
            LoadStep::Complete(self.project_load())
        }
    }

    /// Begin a whole-project load of `open_documents`, optionally including the
    /// resource roots.
    fn begin_project_cursor(&mut self, open_documents: &[PathBuf], include_resources: bool) {
        self.reset_cursor();
        self.open_documents = open_documents.to_vec();
        self.include_resources = include_resources;
        self.begin_sources();
    }

    fn begin_sources(&mut self) {
        self.source_stack = ProjectSourceRoots::from_project(&self.project)
            .root_paths()
            .into_iter()
            .map(|path| (path_key(&path), false))
            .rev()
            .collect();
        self.source_visited.clear();
        self.phase = ProjectPhase::Sources;
    }

    fn begin_resources(&mut self) {
        self.resource_stack = self
            .resource_roots()
            .into_iter()
            .map(|path| (path, false))
            .rev()
            .collect();
        self.resource_visited.clear();
        self.resource_files.clear();
        self.phase = ProjectPhase::Resources;
    }

    fn begin_closure_cursor(&mut self, seeds: &[PathBuf]) {
        self.reset_cursor();
        self.seed_closure(dedup(seeds), ClosureStage::Standalone);
    }

    fn begin_sources_cursor(&mut self) {
        self.reset_cursor();
        self.enumeration_only = true;
        self.begin_sources();
    }

    fn begin_resources_cursor(&mut self) {
        self.reset_cursor();
        self.begin_resources();
    }

    /// Reset the cursor's *position*, never its accumulated report.
    ///
    /// The report (the memo, `failures`, `removed`, `rounds`, `truncated`) is
    /// the observation, and two walks over one loader share it by design: a
    /// host's [`prepare_project_answer`](crate::analysis::host::AnalysisHost::prepare_project_answer)
    /// runs the declaring closure and then the whole-project walk through one
    /// loader and one budget.
    fn reset_cursor(&mut self) {
        self.phase = ProjectPhase::Idle;
        self.closure_stage = ClosureStage::Standalone;
        self.open_documents.clear();
        self.include_resources = false;
        self.enumerated.clear();
        self.source_stack.clear();
        self.source_visited.clear();
        self.closure_frontier.clear();
        self.closure_next.clear();
        self.closure_loaded.clear();
        self.closure_packages = None;
        self.doc_link_scanned.clear();
        self.doc_link_added = 0;
        self.closure_round_started = false;
        self.manifest_queue.clear();
        self.anchor_stack.clear();
        self.resource_stack.clear();
        self.resource_visited.clear();
        self.resource_files.clear();
        self.targets_snapshot.clear();
        self.cancelled = false;
        self.enumeration_only = false;
    }

    fn reset_batch(&mut self) {
        let memo = self.seam.memo();
        self.batch_files_base = memo.text_calls();
        self.batch_dirs_base = memo.dir_pages();
        self.batch_bytes_base = memo.text_bytes();
        self.batch_progress = false;
    }

    /// Whether this batch has done enough work to suspend.
    ///
    /// The limits are **deltas** of the shared memo counters, so an earlier
    /// batch's reads never count against this one. A batch that has made no
    /// provider read never suspends, which is what makes a zero batch limit
    /// progress one unit at a time instead of spinning. The directory delta is
    /// the memo's **page** count: a page is the provider work a
    /// wide directory multiplies, so it is what one batch must bound.
    fn batch_spent(&self) -> bool {
        if !self.batch_progress {
            return false;
        }
        let memo = self.seam.memo();
        memo.text_calls().saturating_sub(self.batch_files_base) >= self.batch.files
            || memo.dir_pages().saturating_sub(self.batch_dirs_base) >= self.batch.dirs
            || memo.text_bytes().saturating_sub(self.batch_bytes_base) as u64 >= self.batch.bytes
    }

    fn cancel_fired(&self) -> bool {
        self.cancel.as_ref().is_some_and(|cancel| cancel())
    }

    fn advance_phase(&mut self) {
        match self.phase {
            ProjectPhase::Idle => self.begin_sources(),
            ProjectPhase::Sources => {
                if self.enumeration_only {
                    self.phase = ProjectPhase::Done;
                } else {
                    self.seed_target_closure();
                }
            }
            ProjectPhase::Closure => match self.closure_stage {
                ClosureStage::Standalone => self.phase = ProjectPhase::Done,
                ClosureStage::Targets => self.begin_manifests(),
                ClosureStage::Entries => {
                    if self.include_resources {
                        self.begin_resources();
                    } else {
                        self.phase = ProjectPhase::Done;
                    }
                }
            },
            ProjectPhase::Manifests => self.begin_anchors(),
            ProjectPhase::Anchors => self.seed_entries_closure(),
            ProjectPhase::Resources => self.phase = ProjectPhase::Done,
            ProjectPhase::Done => {}
        }
    }

    fn begin_manifests(&mut self) {
        // The project's own `build-profile.json5` first, then every module's
        // dependency manifests: the module's own `build-profile.json5` (its
        // `targets[].name`, `buildModeName`, `buildOptionSet[].name` vocabulary),
        // `oh-package.json5` (the workspace-package name), and the module
        // manifest (the HSP `dependencies` edges). Reading all three here is
        // what lets the name index, the resource visibility query, and the
        // path-reference target universe stay pure functions of the frozen
        // inputs.
        let mut manifests: Vec<PathBuf> = vec![
            path_key(&self.project.root.join("build-profile.json5")),
            // The project-root declaration source: the
            // reference offers its `dependencies`/`devDependencies` from every
            // module, and the real corpus declares its test packages here.
            path_key(&self.project.root.join("oh-package.json5")),
            // The application manifest and the two project-level tool
            // configurations are configuration documents like the module
            // manifests: publishing their text is what lets the shared
            // configuration pipeline diagnose them without query-time IO.
            path_key(&self.project.root.join("AppScope/app.json5")),
            path_key(&self.project.root.join("hvigor/hvigor-config.json5")),
            path_key(&self.project.root.join("code-linter.json5")),
        ];
        for module in &self.project.modules {
            manifests.push(path_key(&module.root.join("build-profile.json5")));
            manifests.push(path_key(&module.root.join("oh-package.json5")));
            manifests.push(path_key(&layout::module_manifest_path(&module.root)));
            // The FA legacy module configuration is read for the same reason:
            // its `module.deviceType` is the input the vendor's FA branch
            // validates, so the config query must answer for a closed file
            // without a provider read. A missing file publishes its absence.
            manifests.push(path_key(&module.root.join("src/main/config.json")));
            // The lock is a dependency fact like a declaration: publishing it
            // is what lets the plan report a lock-resolved version without a
            // query-time read. A module without a lock
            // publishes its absence, which is knowledge too.
            manifests.push(path_key(&module.root.join("oh_modules/.ohpm/lock.json5")));
        }
        // Stored reversed so `pop` reads them in the deterministic path order
        // above.
        self.manifest_queue = manifests.into_iter().rev().collect();
        self.phase = ProjectPhase::Manifests;
    }

    /// Seed the path-reference anchor listing.
    ///
    /// The directories a configuration path value is relative to are the
    /// project root (a `modules[].srcPath` or a project-level `file:`
    /// dependency) and each module's root and `src/main` (an `oh-package.json5`
    /// entry, a `srcEntry`). Listing them here is what makes a *query* able to
    /// prove that a name is absent without reading a directory: the published
    /// listing is the evidence.
    ///
    /// # Cost
    ///
    /// The anchor count is `1 + 2 * modules` — the project root plus two per
    /// module — so it grows **linearly with the module count**, not with the
    /// size of any directory tree: nothing below an anchor is walked. A project
    /// past [`LoadBudget::max_dirs`] is cut by the same budget every other walk
    /// read obeys (`truncated` is set and the queue is cleared), which leaves
    /// the missing anchors unenumerated; a target below one of them is then
    /// unprovable instead of absent, so the budget can only make the model
    /// quieter, never report a target missing.
    fn begin_anchors(&mut self) {
        let mut anchors: Vec<PathBuf> = vec![self.project.root.clone()];
        for module in &self.project.modules {
            anchors.push(module.root.clone());
            anchors.push(module.root.join("src/main"));
        }
        anchors.sort();
        anchors.dedup();
        self.anchor_stack = anchors
            .into_iter()
            .rev()
            .map(|path| path_key(&path))
            .collect();
        self.phase = ProjectPhase::Anchors;
    }

    /// List one anchor directory per step.
    ///
    /// A missing anchor is knowledge, not a failure: the read's own not-found
    /// publishes an absent directory (the transaction records the memo's
    /// absences), which is what lets a path model say "nothing is there". An
    /// unreadable one is folded into [`LoadReport::failures`](super::loader::LoadReport)
    /// by the memo, exactly like every other walk refusal.
    ///
    /// An anchor read is a single-shot [`SeamMemo::read_dir`] like
    /// [`load_dir`](Self::load_dir), so it obeys **both** directory budgets on
    /// the same terms: a spent [`LoadBudget::max_dir_pages`] refuses a read
    /// that would reach the provider (a memo hit stays free) instead of
    /// letting this phase buy pages past the hard bound.
    fn step_anchors(&mut self) -> Work {
        let Some(dir) = self.anchor_stack.pop() else {
            return Work::Done;
        };
        if self.batch_spent() {
            self.anchor_stack.push(dir);
            return Work::Progress;
        }
        if dir_budget_stops(self.seam.memo(), self.budget, &dir)
            || dir_page_budget_stops_on_miss(self.seam.memo(), self.budget, &dir)
        {
            self.truncated = true;
            self.anchor_stack.clear();
            return Work::Done;
        }
        if let Ok(listing) =
            self.seam
                .memo()
                .read_dir(self.io.as_ref(), &dir, self.budget.max_dir_entries)
        {
            self.batch_progress = true;
            if listing.truncated() {
                self.truncated = true;
            }
        }
        Work::Progress
    }

    fn seed_target_closure(&mut self) {
        let mut seeds: Vec<PathBuf> = self.enumerated.iter().cloned().collect();
        seeds.extend(self.open_documents.iter().map(|path| path_key(path)));
        seeds.extend(
            self.sdk
                .compiler_declaration_files()
                .iter()
                .map(|path| path_key(path)),
        );
        seeds.sort();
        seeds.dedup();
        self.targets_snapshot = seeds.clone();
        self.seed_closure(seeds, ClosureStage::Targets);
    }

    fn seed_entries_closure(&mut self) {
        let entries = self.workspace_package_entries();
        self.seed_closure(entries, ClosureStage::Entries);
    }

    fn seed_closure(&mut self, seeds: Vec<PathBuf>, stage: ClosureStage) {
        // Stored reversed so `pop` is FIFO: a round processes its frontier in
        // the sorted order the pre- breadth-first walk used, so the order
        // paths are read in — and the order `removed` names them — is
        // unchanged.
        self.closure_frontier = seeds.into_iter().rev().collect();
        self.closure_next.clear();
        self.closure_packages = None;
        self.doc_link_scanned.clear();
        self.doc_link_added = 0;
        self.closure_round_started = false;
        self.closure_stage = stage;
        self.phase = ProjectPhase::Closure;
    }

    /// Enumerate source-root directories, one provider **page** at a time
    ///
    /// A stack walk, never recursion, and never an unbounded `collect`: a
    /// directory whose listing is pending stays on the stack across a batch
    /// boundary, so a tree larger than one batch is enumerated by the next
    /// batch rather than truncated.
    ///
    /// A directory is paged rather than bounded. The **first**
    /// visit reads the memo's accumulated listing (one provider page on a
    /// miss), consumes every entry it holds, and pushes the directory back for
    /// a **resume** when the enumeration is still partial; a resume fetches
    /// exactly one more page after the memo's cursor. That split is what keeps
    /// two separate guarantees true at once: a directory is never re-read from
    /// the provider (`step_project`'s no-relisting invariant), and a *later*
    /// walk over the same loader still enumerates the directory's entries from
    /// the memo instead of finding an exhausted continuation.
    fn step_sources(&mut self) -> Work {
        loop {
            let Some((dir, resumed)) = self.source_stack.pop() else {
                return Work::Done;
            };
            if self.batch_spent() {
                self.source_stack.push((dir, resumed));
                return Work::Progress;
            }
            // A directory is begun at most once; a resume re-enters it by
            // construction, so only a fresh visit consults the visited set.
            if !resumed && !self.source_visited.insert(dir.clone()) {
                continue;
            }
            // Only a read that would reach the provider is refused: a memo hit
            // is free. The pre- enumeration set truncation and abandoned the
            // rest of the tree, and so does this: the enumerated prefix is the
            // honest answer, and the terminal step turns it into a `Failed`
            // generation rather than a ready one. `max_dirs` bounds distinct
            // paths; `max_dir_pages` bounds the pages a wide directory can
            // multiply, so neither bound can be spent by the other's work.
            if dir_budget_stops(self.seam.memo(), self.budget, &dir)
                || dir_page_budget_stops(self.seam.memo(), self.budget, &dir)
            {
                self.truncated = true;
                self.source_stack.clear();
                return Work::Done;
            }
            if resumed {
                // One more provider page after the memo's cursor. A
                // hard-truncation page is the stable smallest prefix of the
                // directory and no cursor can repair it: publish the truth here
                // as well as through `report()` so the enumeration never looks
                // complete on its own. A page boundary is not truncation.
                match self.seam.memo().read_dir_page(
                    self.io.as_ref(),
                    &dir,
                    self.budget.max_dir_entries,
                ) {
                    Ok(page) => {
                        self.batch_progress = true;
                        if page.page.truncated() {
                            self.truncated = true;
                        }
                        self.consume_source_page(page.page);
                        if page.more {
                            self.source_stack.push((dir, true));
                        }
                    }
                    Err(_) => {
                        // A continuation failure leaves the accumulated prefix
                        // a prefix: the walk must not look complete. A
                        // first-page failure cannot reach here.
                        if self.seam.memo().dir_prefix(&dir) {
                            self.truncated = true;
                        }
                    }
                }
                continue;
            }
            // A missing source root is knowledge (the transaction publishes it
            // as an absent directory); an unreadable one is a failure `report()`
            // surfaces. Neither stops the walk.
            if self.seam.memo().holds_dir(&dir) {
                // A directory an earlier read already observed keeps its
                // accumulated listing (a memo hit, no provider call).
                if let Ok(listing) =
                    self.seam
                        .memo()
                        .read_dir(self.io.as_ref(), &dir, self.budget.max_dir_entries)
                {
                    self.batch_progress = true;
                    // The accumulated listing is `truncated` while the
                    // enumeration is partial; that is not yet a truncation of
                    // the load, because a resume page may complete it. Only a
                    // directory the memo can no longer grow is a hard
                    // truncation (a page the provider could not continue, or a
                    // zero page size).
                    let more = self.seam.memo().dir_more(&dir);
                    if listing.truncated() && !more {
                        self.truncated = true;
                    }
                    self.consume_source_page(listing);
                    if more {
                        self.source_stack.push((dir, true));
                    }
                }
            } else {
                // The first page of an unseen directory is the page that builds
                // the candidate list later pages slice; a failure
                // is left to `report()` exactly as the single-shot read was.
                if let Ok(page) = self.seam.memo().read_dir_page(
                    self.io.as_ref(),
                    &dir,
                    self.budget.max_dir_entries,
                ) {
                    self.batch_progress = true;
                    if page.page.truncated() {
                        self.truncated = true;
                    }
                    self.consume_source_page(page.page);
                    if page.more {
                        self.source_stack.push((dir, true));
                    }
                }
            }
        }
    }

    /// Consume one page (or one accumulated listing) of a source directory:
    /// collect its language files and push its child directories for a later
    /// fresh visit.
    fn consume_source_page(&mut self, listing: DirListing) {
        for file in listing.files {
            let file = path_key(&file);
            if LanguageKind::from_path(&file).is_some() {
                self.enumerated.insert(file);
            }
        }
        self.source_stack
            .extend(listing.dirs.iter().map(|child| (path_key(child), false)));
    }

    /// Read the current closure, one file at a time, resuming across batches.
    fn step_closure(&mut self) -> Work {
        if self.closure_packages.is_none() {
            self.closure_packages = Some(match self.seeded_packages.take() {
                Some(packages) => packages,
                None => self.scan_packages(),
            });
        }
        loop {
            if !self.closure_round_started {
                // Promote the round's discovered frontier before deciding the
                // walk is over: the pre- loop's `frontier = next` happened at
                // the bottom, and `break`ing a round still let `next` run.
                if self.closure_frontier.is_empty() {
                    if self.closure_next.is_empty() {
                        return Work::Done;
                    }
                    // Reversed so `pop` yields the round's paths in sorted
                    // order, exactly as `seed_closure` stores them.
                    self.closure_frontier = std::mem::take(&mut self.closure_next)
                        .into_iter()
                        .rev()
                        .collect();
                }
                if self.rounds >= self.budget.max_rounds {
                    // The pre- walk left the round loop on the round cap and
                    // reported `truncated` when work remained. Both frontiers
                    // are dropped: no further round may start.
                    self.truncated = true;
                    self.closure_frontier.clear();
                    self.closure_next.clear();
                    return Work::Done;
                }
                self.rounds += 1;
                self.closure_round_started = true;
            }
            let Some(path) = self.closure_frontier.pop() else {
                self.closure_round_started = false;
                continue;
            };
            if self.batch_spent() {
                self.closure_frontier.push(path);
                return Work::Progress;
            }
            if !self.closure_loaded.insert(path.clone()) {
                continue;
            }
            // An open buffer's unsaved text is what its imports must be planned
            // from; it is not read from the provider and not published as an
            // input (the overlay owns it while it is open, and closing the
            // document must fall back to the disk text). It is free, so the
            // budget never refuses it.
            if let Some(text) = self
                .documents
                .as_ref()
                .and_then(|documents| documents.text(&path))
            {
                self.document_files.insert(path.clone());
                self.collect_targets(&path, &text);
                continue;
            }
            // Only the *file* budget stops a file read, and only a read that
            // would reach the provider: a spent directory budget must not starve
            // the seeds, and a memo hit is free. The refused read abandons the
            // rest of the round — the pre- `break` — but the round's
            // already-discovered frontier still runs as the next round, so a
            // truncation degrades the closure instead of ending it.
            if text_budget_stops(self.seam.memo(), self.budget, &path) {
                self.truncated = true;
                self.closure_frontier.clear();
                self.closure_round_started = false;
                continue;
            }
            match self.seam.memo().read_file_text(self.io.as_ref(), &path) {
                Ok(text) => {
                    self.batch_progress = true;
                    self.collect_targets(&path, &text);
                }
                Err(error) if error.is_not_found() => {
                    self.batch_progress = true;
                    self.removed.push(path);
                }
                Err(error) => {
                    self.batch_progress = true;
                    self.failures.push((path, error));
                }
            }
        }
    }

    /// Resolve one loaded file's imports into the next frontier.
    ///
    /// A resolver probe the **directory** budget refused is truncation, and is
    /// folded into the report here; it does not end the walk, exactly as the
    /// pre- walk recorded it and continued. (The *file* budget is handled by
    /// the caller, which abandons the round.)
    fn collect_targets(&mut self, path: &Path, text: &str) {
        let mut packages = self.closure_packages.take();
        let mut next = std::mem::take(&mut self.closure_next);
        let truncated = Cell::new(false);
        self.collect_import_targets(path, text, &mut packages, &mut next, &truncated);
        self.closure_next = next;
        self.closure_packages = packages;
        self.truncated |= truncated.get();
    }

    /// The `oh_modules` package scan, through the same budget-enforcing view as
    /// every other read: a refusal is truncation and is reported like any other
    /// walk refusal.
    fn scan_packages(&mut self) -> PackageSet {
        let truncated = Cell::new(false);
        let packages = {
            let view = self.bounded_view(&truncated);
            // The set is derived from the published listings per module (issue
            // -C/G): the module's own `oh_modules` and `oh_modules/default`
            // first, then the project's `oh_modules`.
            PackageSet::of(&self.project, &view)
        };
        self.truncated |= truncated.get();
        packages
    }

    /// Read the project's dependency manifests into the memo, in deterministic
    /// path order, resuming across batches.
    ///
    /// One bounded read per manifest — three per module plus the project's one:
    ///
    /// * `oh-package.json5`, the file discovery parsed at
    ///   [`ProjectModel::discover`] time, read here so it becomes a *published
    ///   input* the query path can consult without IO. A module without the
    ///   manifest publishes an absent file (the read's own not-found), which is
    ///   knowledge too: the workspace-package lookup then answers "this module
    ///   claims no name" from the inputs rather than re-probing.
    /// * `src/main/module.json5`, whose `dependencies` are the HSP edges
    ///   [`ProjectModel::module_dependencies`] resolves;
    /// * `build-profile.json5`, whose module entries carry the other HSP edge
    ///   spelling (a project-relative `srcPath`).
    ///
    /// The two dependency manifests are read here for exactly the reason
    /// `oh-package.json5` is: a declared dependency is a *fact about the
    /// project*, and a fact that is only on the disk is a fact a query would
    /// have to read the disk for. Publishing them is what lets the resource
    /// visibility query be a pure function of the frozen inputs.
    ///
    /// # A refusal here is not the load's completeness
    ///
    /// This phase runs after the target closure deliberately (see
    /// [`step_project`](Self::step_project)), which is also why a total-budget
    /// refusal is **not** reported as truncation: by this point the walk has
    /// already reported what it could and could not establish, and a manifest
    /// the budget did not reach leaves the workspace lookup answering `None` —
    /// the pre-existing behavior for a specifier no `oh_modules` root declares.
    /// Marking the load truncated for an input the *walk* never needed would
    /// make a complete file table look partial and refuse whole-project answers
    /// that are in fact earned.
    ///
    /// A read that fails for any reason other than absence is recorded as a
    /// [`failure`](Self::failures) and does not stop the load; an absent
    /// manifest is the absence the transaction publishes. An absent
    /// `build-profile.json5` is **not** an absence a load publishes: it is the
    /// one file discovery requires, so a project that has one has it, and a
    /// read that fails here is an ordinary failure the report surfaces.
    ///
    /// [`ProjectModel::discover`]: crate::project::model::ProjectModel::discover
    /// [`ProjectModel::module_dependencies`]: crate::project::model::ProjectModel::module_dependencies
    fn step_manifests(&mut self) -> Work {
        loop {
            let Some(path) = self.manifest_queue.pop() else {
                return Work::Done;
            };
            if self.batch_spent() {
                self.manifest_queue.push(path);
                return Work::Progress;
            }
            if text_budget_stops(self.seam.memo(), self.budget, &path) {
                return Work::Done;
            }
            match self.seam.memo().read_file_text(self.io.as_ref(), &path) {
                Ok(_) => self.batch_progress = true,
                // A missing manifest is the absence the transaction publishes;
                // it is not a load failure.
                Err(error) if error.is_not_found() => {
                    self.batch_progress = true;
                    self.removed.push(path);
                }
                Err(error) => {
                    self.batch_progress = true;
                    self.failures.push((path, error));
                }
            }
        }
    }

    /// List the resource roots and read their configuration files, resuming
    /// across batches. Directories are paged exactly like
    /// the source walk ([`step_sources`](Self::step_sources)).
    fn step_resources(&mut self) -> Work {
        loop {
            if let Some(file) = self.resource_files.pop() {
                if self.batch_spent() {
                    self.resource_files.push(file);
                    return Work::Progress;
                }
                if text_budget_stops(self.seam.memo(), self.budget, &file) {
                    // The pre- walk answered a refused config read with an
                    // ignored `Err` **inside** its loop: truncation was recorded
                    // and the walk went on to the next file. Preserve that — a
                    // spent file budget must not abort the resource listings.
                    self.truncated = true;
                    // A refused preview read is an explicit "no preview", not
                    // a reason to keep showing the previous generation's bytes.
                    if crate::resources::preview::image_mime(&file).is_some() {
                        self.previews.insert(file, None);
                    }
                    continue;
                }
                // A configuration file's text; a failed read is ignored,
                // exactly as the pre-resource walk ignored it: the listing is
                // the existence proof. A previewable image additionally gets
                // one bounded binary read (its bytes are not UTF-8 text), so
                // a media hover can embed the image without opening a file.
                if crate::resources::preview::image_mime(&file).is_some() {
                    // A previewable image is read as bytes, never as text: its
                    // content is not UTF-8 and the index only needs the bytes
                    // for a hover. The read still spends the loader's file and
                    // byte budgets (see `SeamMemo::note_preview_read`). A
                    // failed read is recorded as an explicit absence so the
                    // published transaction withdraws any previous preview.
                    let preview = self
                        .io
                        .read_bytes(&file, crate::resources::preview::MAX_PREVIEW_BYTES)
                        .ok();
                    self.seam
                        .memo()
                        .note_preview_read(preview.as_ref().map_or(0, |bytes| bytes.len()));
                    self.previews.insert(file, preview);
                    self.batch_progress = true;
                    continue;
                }
                let _ = self.seam.memo().read_file_text(self.io.as_ref(), &file);
                self.batch_progress = true;
                continue;
            }
            let Some((dir, resumed)) = self.resource_stack.pop() else {
                return Work::Done;
            };
            if self.batch_spent() {
                self.resource_stack.push((dir, resumed));
                return Work::Progress;
            }
            if !resumed && !self.resource_visited.insert(dir.clone()) {
                continue;
            }
            if dir_budget_stops(self.seam.memo(), self.budget, &dir)
                || dir_page_budget_stops(self.seam.memo(), self.budget, &dir)
            {
                // The pre- resource walk set truncation and abandoned the
                // remaining roots.
                self.truncated = true;
                self.resource_stack.clear();
                self.resource_files.clear();
                return Work::Done;
            }
            // A missing root is knowledge (the transaction publishes the
            // negative probe); an unreadable one is a failure `report()`
            // surfaces. The first visit takes the accumulated listing; a resume
            // takes the next provider page.
            if resumed {
                match self.seam.memo().read_dir_page(
                    self.io.as_ref(),
                    &dir,
                    self.budget.max_dir_entries,
                ) {
                    Ok(page) => {
                        self.batch_progress = true;
                        if page.page.truncated() {
                            self.truncated = true;
                        }
                        self.consume_resource_page(page.page);
                        if page.more {
                            self.resource_stack.push((dir, true));
                        }
                    }
                    Err(_) => {
                        if self.seam.memo().dir_prefix(&dir) {
                            self.truncated = true;
                        }
                    }
                }
                continue;
            }
            if self.seam.memo().holds_dir(&dir) {
                // An earlier read already observed this directory: its
                // accumulated listing is a memo hit.
                if let Ok(listing) =
                    self.seam
                        .memo()
                        .read_dir(self.io.as_ref(), &dir, self.budget.max_dir_entries)
                {
                    self.batch_progress = true;
                    let more = self.seam.memo().dir_more(&dir);
                    if listing.truncated() && !more {
                        self.truncated = true;
                    }
                    self.consume_resource_page(listing);
                    if more {
                        self.resource_stack.push((dir, true));
                    }
                }
            } else {
                // The first page of an unseen directory builds the candidate
                // list its later pages slice.
                if let Ok(page) = self.seam.memo().read_dir_page(
                    self.io.as_ref(),
                    &dir,
                    self.budget.max_dir_entries,
                ) {
                    self.batch_progress = true;
                    if page.page.truncated() {
                        self.truncated = true;
                    }
                    self.consume_resource_page(page.page);
                    if page.more {
                        self.resource_stack.push((dir, true));
                    }
                }
            }
        }
    }

    /// Consume one page (or one accumulated listing) of a resource directory:
    /// queue its configuration files and push its child directories for a later
    /// fresh visit.
    fn consume_resource_page(&mut self, listing: DirListing) {
        for file in &listing.files {
            let file = path_key(file);
            // Configuration files are read for their text. A previewable image
            // is queued too so its bounded bytes can be read for a hover; every
            // other resource (audio, video, models) stays listing-only.
            if DocumentKind::from_path(&file).is_config()
                || crate::resources::preview::image_mime(&file).is_some()
            {
                self.resource_files.push(file);
            }
        }
        self.resource_stack
            .extend(listing.dirs.iter().map(|child| (path_key(child), false)));
    }

    /// The gathered inputs as one atomic transaction, in deterministic path
    /// order: every file and listing the load read, and one removal per path
    /// the walk expected but did not find.
    pub fn transaction(&self) -> InputTransaction {
        let mut transaction = InputTransaction::new();
        for (path, text) in self.seam.memo().texts() {
            transaction.set_file_text(
                path.clone(),
                text,
                self.registry.root_for_path(&path),
                LanguageKind::from_path(&path),
            );
        }
        for (path, listing) in self.seam.memo().dirs() {
            transaction.set_dir(path, listing);
        }
        for (path, preview) in &self.previews {
            transaction.set_file_preview(path.clone(), preview.clone());
        }
        // Absence is knowledge too: every path the walk probed and did not
        // find, plus the negative probes the resolver's candidate ladders made
        // (they are in the memo), is published so a query answers without
        // asking the provider again.
        //
        // A path this load successfully read (or planned from an open overlay)
        // is never published as absent by the transaction it feeds: an absence
        // inferred anywhere else must not withdraw an input the load holds.
        let present: BTreeSet<PathBuf> = self
            .seam
            .memo()
            .texts()
            .into_iter()
            .map(|(path, _)| path)
            .chain(self.document_files.iter().cloned())
            // A visited preview is an observation of that path too: its
            // successful bytes or explicit absence must not be contradicted
            // by a stale negative probe in the same transaction.
            .chain(self.previews.keys().cloned())
            .collect();
        for path in self.removed.iter().chain(&self.absent_candidates) {
            if present.contains(&path_key(path)) {
                continue;
            }
            transaction.set_absent_file(path.clone());
        }
        for path in self.seam.memo().absent_files() {
            if present.contains(&path) {
                continue;
            }
            transaction.set_absent_file(path);
        }
        for path in self.seam.memo().absent_dirs() {
            transaction.set_absent_dir(path);
        }
        transaction
    }

    /// Plan against the inputs gathered so far, with open documents in front.
    fn planning_view(&self) -> LayeredView<'a> {
        LayeredView::planning(self.documents.clone(), self.seam.clone())
    }

    /// [`planning_view`](Self::planning_view) with the read budget enforced.
    fn bounded_view<'t>(&self, truncated: &'t Cell<bool>) -> BudgetView<'a, 't> {
        BudgetView {
            inner: self.planning_view(),
            memo: self.seam.memo().clone(),
            budget: self.budget,
            truncated,
        }
    }

    /// Resolve the imports of one loaded file and collect the targets.
    ///
    /// Both import shapes go through the **one** extraction the parser outline
    /// publishes: the top-level clauses ([`Item::module_path`]) and the
    /// expression-position dynamic imports
    /// ([`Module::dynamic_imports`](crate::syntax::ast::Module::dynamic_imports)).
    /// They are the same question — "which modules does this file name" — and
    /// both are answered by the same ladder
    /// ([`resolve_import_probed_in`]); what differs is where the answer goes.
    /// A clause that does not resolve feeds the resolution diagnostics, which
    /// anchor on the clause's item range; a dynamic import has no clause to
    /// anchor on, so its failure is recorded on the load's own dynamic-import
    /// completeness axis ([`ProjectLoader::dynamic_import_incomplete`]).
    ///
    /// The clause walk (`analysis::item_tree`) is deliberately **not** involved:
    /// a dynamic import binds no name, so it must not become an import
    /// binding, an auto-import candidate or a rename-context entry.
    ///
    /// [`Item::module_path`]: crate::syntax::ast::Item::module_path
    fn collect_import_targets(
        &mut self,
        path: &Path,
        text: &str,
        packages: &mut Option<PackageSet>,
        next: &mut BTreeSet<PathBuf>,
        truncated: &Cell<bool>,
    ) {
        let config = self.parse_config_for(path);
        let parsed = parse_with_config(text, config);
        // The package scan is lazy: a file whose imports are all relative
        // names no installed package, so the walk must not enumerate
        // `oh_modules` for it. The first bare specifier triggers the one scan
        // of the load, and later files reuse it.
        let mut resolve = |loader: &mut ProjectLoader,
                           specifier: &str,
                           dynamic: bool,
                           next: &mut BTreeSet<PathBuf>| {
            if packages.is_none() && !is_relative(specifier) {
                *packages = Some(loader.scan_packages());
            }
            let empty = PackageSet::default();
            let set = packages.as_ref().unwrap_or(&empty);
            loader.plan_specifier(path, specifier, set, next, truncated, dynamic);
        };
        for specifier in parsed.module.items.iter().filter_map(Item::module_path) {
            resolve(self, specifier, false, next);
        }
        // An `import(...)` type alias may be nested anywhere inside a type
        // annotation, so finding every `ImportType` node means walking the
        // file's whole CST — the one full-tree traversal the preload pays per
        // loaded file, linear in the file's node count.
        let mut nodes = vec![parsed.green.clone()];
        while let Some(node) = nodes.pop() {
            if node.kind() == SyntaxKind::ImportType {
                if let Some((specifier, _)) = super::sdk_surface::import_type_alias(&node.text()) {
                    resolve(self, specifier, false, next);
                }
            } else {
                nodes.extend(node.children().iter().filter_map(|child| match child {
                    GreenElement::Node(child) => Some(child),
                    GreenElement::Token(_) => None,
                }));
            }
        }
        for import in &parsed.module.dynamic_imports {
            match &import.specifier {
                Some(specifier) => {
                    resolve(self, &specifier.text, true, next);
                }
                // A non-literal argument (a template, a variable, a call, a
                // second argument, an empty list) names no module this or any
                // later load could follow: fail closed and record it, never
                // guess a target.
                None => self.dynamic_import_incomplete = true,
            }
        }
        let component_instance = super::arkui::arkui_enabled(config)
            && super::arkui::has_component_instance(&parsed.module.items, None);
        self.collect_ambient_targets(path, text, config, component_instance, &parsed, next);
    }

    /// Resolve one specifier and collect the targets the walk must publish.
    ///
    /// `dynamic` marks the specifier as coming from an expression-position
    /// dynamic import. The ladder is the same either way
    /// ([`resolve_import_probed_in`], the one resolution rule); the flag only
    /// decides where a non-answer goes. A static specifier keeps the historical
    /// handling — an established absence is published so a deleted dependency
    /// stops being a stale input, and the resolution diagnostics report the
    /// failure. A dynamic import has no clause for a diagnostic to anchor on,
    /// so every outcome that does not establish a published target sets
    /// [`ProjectLoader::dynamic_import_incomplete`] instead.
    fn plan_specifier(
        &mut self,
        path: &Path,
        specifier: &str,
        packages: &PackageSet,
        next: &mut BTreeSet<PathBuf>,
        truncated: &Cell<bool>,
        dynamic: bool,
    ) {
        // A budget refusal the probe performs is a read that did not happen:
        // for a dynamic import that is "could not establish", not "absent".
        let budget_before = truncated.get();
        let view = self.bounded_view(truncated);
        // The importer's **own** configuration decides which installed copy a
        // bare specifier names: a module's own index, or — for
        // a file inside an installed package — that package's own nested
        // roots plus the project-root hoisting namespace. A file outside every
        // module and package keeps the empty index (no package is silently
        // borrowed from another module).
        let context = ImportContext {
            case_sensitive_check: None,
            index: packages.resolution_index_for(&self.project, path),
            visibility: ImportVisibility::Unrestricted,
        };
        let probe = resolve_import_scoped_probed_in(
            &view,
            &self.project,
            &self.sdk,
            context,
            specifier,
            path,
            TextRange::empty(0u32.into()),
        );
        let budget_cut = !budget_before && truncated.get();
        match probe.resolution {
            // A typed target resolves its own entry: a declaration or
            // relative candidate is the file itself (resolution already
            // established it, `R1-PROBE-INPUT-TRUTH`), a package directory
            // goes through the manifest/index ladder. The loader never
            // probes a target's kind itself.
            Ok(ImportResolution::Found(targets)) => {
                let mut published = false;
                for target in targets {
                    if let Some(entry) = target.resolve_entry(&view) {
                        next.insert(entry);
                        published = true;
                    }
                }
                // A target the ladder established but the view cannot turn
                // into an entry (a budget-stopped text read, an unpublished
                // package listing) is not an answer: the dynamic import is
                // unresolved rather than resolved to nothing.
                if dynamic && !published {
                    self.dynamic_import_incomplete = true;
                }
            }
            // The ladder probed every candidate and found nothing: those
            // candidates are absent files, which is knowledge worth
            // publishing (a dependency deleted between two loads stops
            // being a stale input).
            //
            // Only when the ladder could actually answer, though: a
            // directory the view could not list (an IO error, a budget
            // stop) makes every candidate below it *unknown*, not absent,
            // and publishing it would withdraw a file the load may have
            // read.
            //
            // An **established** absence is a resolved question, so it is
            // *not* dynamic-import incompleteness: the loader knows the
            // specifier names nothing, which is exactly what the module
            // graph's `NotFound` verdict reports. It is also the route a
            // deleted target's withdrawal travels
            // (`set_absent_file`), so the publication is what makes the
            // cleanup path work.
            Ok(ImportResolution::NotFound(candidates)) => {
                if probe.unlistable.is_empty() {
                    // The exact target the specifier named is the one worth
                    // reporting; every candidate is worth remembering as
                    // absent.
                    if let Some(target) = candidates.first() {
                        self.removed.push(target.clone());
                    }
                    self.absent_candidates.extend(candidates.iter().cloned());
                } else if dynamic {
                    // The ladder *did* answer NotFound, but a directory it
                    // could not list sits below the candidates: the absence
                    // is not established, so the dynamic import is
                    // unresolved.
                    self.dynamic_import_incomplete = true;
                }
            }
            // Built-in specifiers have no file at all, and an error (an
            // absolute or project-escaping specifier) is not a load
            // failure — the diagnostic stage reports it for a clause. A
            // dynamic import reaches neither channel, so it stays
            // unresolved.
            Ok(ImportResolution::Builtin) | Err(_) => {
                if dynamic {
                    self.dynamic_import_incomplete = true;
                }
            }
        }
        if dynamic && budget_cut {
            self.dynamic_import_incomplete = true;
        }
    }

    /// Add the bounded ambient/prelude declarations one file's text names to the
    /// frontier.
    ///
    /// The candidates are derived from the **same** text the import specifiers
    /// came from, with the lexical scan [`ambient_candidate_names_for_sdk`] and the pure
    /// [`SdkBootstrapPlan`]; this method only decides whether `path` may seed a
    /// plan at all. See the module docs ("The ambient bootstrap is seeded from
    /// the same walk") for the closure argument and the fail-closed limits.
    ///
    /// The plan's own completeness — and the candidate scan's — are folded into
    /// [`ambient_incomplete`](Self::ambient_incomplete), so a bound that cut the
    /// batch is visible in the load's report instead of silently shortening it.
    ///
    /// `path` is the file the walk just read or planned from an open buffer;
    /// `config` is its parse config, used by the scan exactly as the import
    /// extraction uses it.
    fn collect_ambient_targets(
        &mut self,
        path: &Path,
        text: &str,
        config: ParseConfig,
        component_instance: bool,
        parsed: &ParseOutput,
        next: &mut BTreeSet<PathBuf>,
    ) {
        // An SDK declaration is the answer, never the question: letting one seed
        // a plan would walk the SDK's own references and turn the bounded batch
        // into the recursive scan it exists to avoid. Ownership is the model's
        // rule, so every declaration root of a multi-root platform is covered
        // without a second path spelling here.
        if self.sdk.owns_declaration_path(path) {
            self.collect_doc_link_pages(path, text, parsed, next);
            return;
        }
        let candidates = ambient_candidate_names_for_sdk(&self.sdk, text, config);
        if candidates.is_empty() && !component_instance {
            return;
        }
        let names = candidates.names();
        let plan = if component_instance
            && self
                .sdk
                .ambient_index()
                .get(super::arkui::COMPONENT_INSTANCE_BASE)
                .is_some()
            && !names
                .iter()
                .any(|name| name == super::arkui::COMPONENT_INSTANCE_BASE)
        {
            let mut names = names.to_vec();
            names.push(super::arkui::COMPONENT_INSTANCE_BASE.to_owned());
            SdkBootstrapPlan::from_names(&self.sdk, &names)
        } else {
            SdkBootstrapPlan::from_names(&self.sdk, names)
        };
        if candidates.is_truncated() || !plan.is_complete() {
            self.ambient_incomplete = true;
            for name in plan.unmatched() {
                if self.ambient_unmatched.len() >= MAX_AMBIENT_UNMATCHED {
                    break;
                }
                if !self.ambient_unmatched.iter().any(|held| held == name) {
                    self.ambient_unmatched.push(name.clone());
                }
            }
        }
        next.extend(plan.files().iter().cloned());
    }

    /// The file stem a documentation target names as a component page, when
    /// the target's shape is a page spelling rather than a member, module or
    /// path.
    ///
    /// `./image_span`, `nav_router` and `gesture` are pages; `CommonMethod#id`
    /// names a member, `@ohos.uri:uri` names a module declaration and
    /// `bundleManager/BundleInfo` names a path, so none of those is a page.
    fn documentation_page(name: &str) -> Option<String> {
        let bare = name.split(['#', '~', '(']).next()?.trim();
        let bare = bare.strip_prefix("./").unwrap_or(bare);
        (!bare.is_empty()
            && bare.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
            }))
        .then(|| bare.to_owned())
    }

    /// `container_span` -> `ContainerSpan`, the component declaration a page
    /// stem publishes.
    fn page_declaration_name(stem: &str) -> String {
        let mut value = String::with_capacity(stem.len());
        for segment in stem.split(['_', '-']).filter(|segment| !segment.is_empty()) {
            let mut characters = segment.chars();
            if let Some(first) = characters.next() {
                value.extend(first.to_uppercase());
                value.push_str(characters.as_str());
            }
        }
        value
    }

    /// Publish the SDK declarations one documentation comment links by page
    /// stem (`{@link ./image_span}`) or module (`{@link @ohos.arkui.ArcList}`).
    ///
    /// The ambient bootstrap is seeded by **code** names, so a declaration the
    /// documentation mentions only inside a comment is not published and its
    /// link cannot resolve. The declaration is a real dependency of the
    /// documentation projection, so the load follows it exactly as it follows
    /// an import: every file is scanned once, the per-file and whole-load
    /// bounds cap a pathological graph, and a page's own comments may reach
    /// the pages the first comment did not name.
    fn collect_doc_link_pages(
        &mut self,
        path: &Path,
        text: &str,
        parsed: &ParseOutput,
        next: &mut BTreeSet<PathBuf>,
    ) {
        if self.doc_link_scanned.contains(path) || !text.contains("{@link") {
            return;
        }
        self.doc_link_scanned.insert(path.to_path_buf());
        let mut wanted: Vec<PathBuf> = Vec::new();
        let mut modules: Vec<String> = Vec::new();
        for comment in doc_comments(parsed, text, parsed.green.text_len()) {
            for link in parse_links(text, comment) {
                match &link.target {
                    DocLinkTarget::Local { name } => {
                        if name.starts_with('@') {
                            modules.push(name.clone());
                        }
                        // A slash spelling is a path beside the documentation
                        // module (`bundleManager/BundleInfo` in `api/`), not a
                        // name in the comment's own file.
                        if name.contains('/') && !name.starts_with("./") && !name.starts_with("../")
                        {
                            for suffix in [".d.ts", ".d.ets"] {
                                let candidate = path
                                    .parent()
                                    .map(|parent| parent.join(format!("{name}{suffix}")))
                                    .filter(|candidate| !wanted.contains(candidate));
                                if let Some(candidate) = candidate {
                                    wanted.push(candidate);
                                }
                            }
                            continue;
                        }
                        let relative = name.starts_with("./");
                        let Some(stem) = Self::documentation_page(name) else {
                            continue;
                        };
                        let before = wanted.len();
                        for candidate in [stem.clone(), Self::page_declaration_name(&stem)] {
                            for (file, _) in self.sdk.ambient_index().declarations_of(&candidate) {
                                if !wanted.contains(file) {
                                    wanted.push(file.clone());
                                }
                            }
                        }
                        // A relative target names the file itself, so every
                        // declaration suffix is a candidate. A bare page name
                        // resolves through the ambient declaration index; the
                        // lower-case page spellings (`gesture`, `common`) have
                        // no ambient declaration of their own and still name
                        // the file, so they probe the one suffix a page uses.
                        let lower_case = stem.chars().all(|character| {
                            character.is_ascii_lowercase() || matches!(character, '_' | '-')
                        });
                        let suffixes: &[&str] = if relative {
                            &[".d.ts", ".d.ets", ".ets", ".ts"]
                        } else if wanted.len() == before && lower_case {
                            &[".d.ts"]
                        } else {
                            &[]
                        };
                        for suffix in suffixes {
                            let candidate = path.with_file_name(format!("{stem}{suffix}"));
                            if !wanted.contains(&candidate) {
                                wanted.push(candidate);
                            }
                        }
                        // An `api/` module documents the application context
                        // classes beside it (`api/application/<Name>.d.ts`) by
                        // bare name; the declaration is published from that
                        // file only when the ambient index has no answer.
                        if !relative
                            && wanted.len() == before
                            && stem.chars().next().is_some_and(char::is_uppercase)
                        {
                            let candidate = path
                                .parent()
                                .map(|parent| {
                                    parent.join("application").join(format!("{stem}.d.ts"))
                                })
                                .filter(|candidate| !wanted.contains(candidate));
                            if let Some(candidate) = candidate {
                                wanted.push(candidate);
                            }
                        }
                    }
                    DocLinkTarget::ModuleSymbol { module, .. } => {
                        let module = module.trim_end_matches(':');
                        modules.push(module.to_owned());
                        if module.contains('/') {
                            for suffix in [".d.ts", ".d.ets"] {
                                let candidate = path
                                    .parent()
                                    .map(|parent| parent.join(format!("{module}{suffix}")))
                                    .filter(|candidate| !wanted.contains(candidate));
                                if let Some(candidate) = candidate {
                                    wanted.push(candidate);
                                }
                            }
                        }
                    }
                    DocLinkTarget::Url { .. } | DocLinkTarget::Scheme { .. } => {}
                }
            }
        }
        wanted.truncate(MAX_DOC_LINK_PAGES);
        let truncated = Cell::new(false);
        let found: Vec<PathBuf> = {
            let view = self.bounded_view(&truncated);
            for module in modules {
                if let Some(target) = self.sdk.resolve_target(&module)
                    && let Some(entry) = target.resolve_entry(&view)
                    && !wanted.contains(&entry)
                {
                    wanted.push(entry);
                }
            }
            wanted
                .into_iter()
                .filter(|path| self.sdk.owns_declaration_path(path) && view.is_file(path))
                .collect()
        };
        self.truncated |= truncated.get();
        for page in found {
            if next.contains(&page) || self.closure_loaded.contains(&page) {
                continue;
            }
            if self.doc_link_added >= MAX_DOC_LINK_PAGES_TOTAL {
                break;
            }
            self.doc_link_added += 1;
            next.insert(page);
        }
    }

    /// The parser inputs the loader plans a path with: the **same derivation**
    /// the snapshot parses it with — the declared language the input store
    /// holds for exactly that path, else the extension — plus the plan's root
    /// config. That shared derivation is what makes the imports the loader
    /// discovers and the parse a query later spells agree.
    fn parse_config_for(&self, path: &Path) -> ParseConfig {
        let language = self
            .declarations
            .as_deref()
            .and_then(|inputs| inputs.language_of(path))
            .or_else(|| LanguageKind::from_path(path))
            .unwrap_or(LanguageKind::ArkTs);
        let root = self
            .registry
            .root_for_path(path)
            .and_then(|root| self.registry.config(root));
        crate::base_db::parse_config_for(language, root)
    }
}

fn package_source_declaration_files(
    view: &dyn InputView,
    package_dir: &Path,
    truncated: &Cell<bool>,
) -> Vec<PathBuf> {
    let manifest = package_dir.join("oh-package.json5");
    let Some(text) = view.text(&manifest) else {
        return Vec::new();
    };
    let Ok(package) = json5::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let source_roots = package
        .get("metadata")
        .and_then(|metadata| metadata.get("sourceRoots"))
        .and_then(serde_json::Value::as_array);
    let entries: Vec<PathBuf> = ["types", "main"]
        .into_iter()
        .filter_map(|field| package.get(field).and_then(serde_json::Value::as_str))
        .map(|entry| package_dir.join(entry))
        .collect();
    let mut pending: VecDeque<PathBuf> = source_roots
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(Path::new)
        .filter(|root| {
            !root.is_absolute()
                && !root
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
        })
        .map(|root| package_dir.join(root))
        .collect();
    let mut visited = BTreeSet::new();
    let mut discovered = BTreeSet::new();
    while let Some(dir) = pending.pop_front() {
        if !visited.insert(dir.clone()) || visited.len() > 4096 {
            if visited.len() > 4096 {
                truncated.set(true);
            }
            break;
        }
        let Some(listing) = view.dir(&dir) else {
            continue;
        };
        if listing.truncated() {
            truncated.set(true);
        }
        discovered.extend(
            listing
                .files
                .iter()
                .filter(|file| {
                    file.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".d.ts") || name.ends_with(".d.ets"))
                })
                .cloned(),
        );
        pending.extend(listing.dirs);
    }
    let mut frontier: VecDeque<PathBuf> = entries.into_iter().collect();
    let mut selected = BTreeSet::new();
    while let Some(path) = frontier.pop_front() {
        if !selected.insert(path.clone()) {
            continue;
        }
        let Some(text) = view.text(&path) else {
            continue;
        };
        let config = LanguageKind::from_path(&path)
            .map(|language| crate::base_db::parse_config_for(language, None))
            .unwrap_or_default();
        let parsed = parse_with_config(&text, config);
        for specifier in parsed.module.items.iter().filter_map(Item::module_path) {
            if !is_relative(specifier) {
                continue;
            }
            let Some(target) = relative_declaration_target(
                path.parent().unwrap_or(package_dir),
                specifier,
                &discovered,
            ) else {
                continue;
            };
            frontier.push_back(target);
        }
    }
    selected.into_iter().collect()
}

fn relative_declaration_target(
    parent: &Path,
    specifier: &str,
    discovered: &BTreeSet<PathBuf>,
) -> Option<PathBuf> {
    let base = normalize_package_path(&parent.join(specifier));
    [
        base.clone(),
        base.with_extension("d.ts"),
        base.with_extension("d.ets"),
        base.join("index.d.ts"),
        base.join("index.d.ets"),
    ]
    .into_iter()
    .find(|candidate| discovered.contains(candidate))
}

fn normalize_package_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

impl Debug for ProjectLoader<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectLoader")
            .field("project", &self.project.root)
            .field("budget", &self.budget)
            .field("report", &self.report())
            .finish()
    }
}

/// The loader's planning view with [`LoadBudget`] enforced on every read.
///
/// The budget counts *provider calls*, not memo hits: [`SeamMemo::text_calls`]
/// and [`SeamMemo::dir_calls`] count the distinct paths read, successes and
/// failures alike, and an answer the memo already holds is served without
/// being refused. A read that would reach the provider past the budget is
/// answered [`DirAnswer::Unavailable`] (never "missing"), so a resolver ladder
/// cannot mistake a stopped read for a probed absence, and the first refusal
/// sets the shared `truncated` flag — which is what keeps
/// [`LoadReport::truncated`] honest.
struct BudgetView<'a, 't> {
    inner: LayeredView<'a>,
    memo: Arc<SeamMemo>,
    budget: LoadBudget,
    truncated: &'t Cell<bool>,
}

impl InputView for BudgetView<'_, '_> {
    fn dir(&self, dir: &Path) -> Option<DirListing> {
        match self.answer_dir(dir) {
            DirAnswer::Listed(listing) => Some(listing),
            // `Unknown` (no layer answered) is not a listing, so `dir` — which
            // answers with a listing or nothing — collapses it like the other
            // two. `answer_dir` keeps the distinction for the import ladder.
            DirAnswer::Missing | DirAnswer::Unavailable(_) | DirAnswer::Unknown => None,
        }
    }

    fn answer_dir(&self, dir: &Path) -> DirAnswer {
        // A memo hit costs nothing and is never refused — complete *or*
        // partially enumerated, because `read_dir` serves the accumulation it
        // already holds; only a read that would reach the provider is stopped
        // at the budget. Both directory bounds apply here: `max_dirs` bounds
        // the distinct paths the whole load may list and `max_dir_pages`
        // bounds the provider pages it may fetch, so a resolver probe or a
        // package-scan step is refused by the page budget exactly as a
        // source-walk page is.
        if dir_budget_stops(&self.memo, self.budget, dir)
            || dir_page_budget_stops_on_miss(&self.memo, self.budget, dir)
        {
            self.truncated.set(true);
            return DirAnswer::Unavailable(dir_budget_stop(dir));
        }
        self.inner.answer_dir(dir)
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        if text_budget_stops(&self.memo, self.budget, file) {
            self.truncated.set(true);
            return None;
        }
        self.inner.text(file)
    }

    /// [`text`](Self::text) under the same budget, answering the generation the
    /// inner view holds: the budget decides whether the read may
    /// reach the provider, never how the bytes are stored.
    fn file_text(&self, file: &Path) -> Option<crate::text::FileText> {
        if text_budget_stops(&self.memo, self.budget, file) {
            self.truncated.set(true);
            return None;
        }
        self.inner.file_text(file)
    }

    fn is_absent_file(&self, path: &Path) -> bool {
        self.inner.is_absent_file(path)
    }

    /// Forwarded without a budget check: the question is already read-free
    /// ([`InputView::held_text`]), so there is no provider call for the budget
    /// to refuse, and refusing the answer would invent a gap the caller does
    /// not have.
    fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        self.inner.held_text(file)
    }

    fn is_absent_dir(&self, path: &Path) -> bool {
        self.inner.is_absent_dir(path)
    }
}

impl Debug for BudgetView<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetView")
            .field("memo", &self.memo)
            .field("budget", &self.budget)
            .field("truncated", &self.truncated.get())
            .finish()
    }
}

/// Whether a text read of `file` would reach the provider past
/// [`LoadBudget::max_files`].
///
/// This is **the** file-budget predicate: every route that can read a file —
/// the closure walk's rounds, the explicit [`ProjectLoader::load_file`], and
/// the resolver probes of the budget view — asks it, so the accounting cannot
/// differ between routes. Two properties are in it, and both matter:
///
/// * a read the memo already holds is not a provider call and is never refused
///   (the refusal must not cost a caller a read that would be free);
/// * the budget counts *attempted* provider reads
///   ([`SeamMemo::text_calls`] counts successes, failures and reads the
///   provider refused from its own size answer), so a refused read is one a
///   caller cannot make "for free" by another spelling.
fn text_budget_stops(memo: &SeamMemo, budget: LoadBudget, file: &Path) -> bool {
    !memo.holds_text(file) && memo.text_calls() >= budget.max_files
}

/// [`text_budget_stops`] for directory listings
/// ([`LoadBudget::max_dirs`], spent by the package scan from the same budget).
fn dir_budget_stops(memo: &SeamMemo, budget: LoadBudget, dir: &Path) -> bool {
    !memo.holds_dir(dir) && memo.dir_calls() >= budget.max_dirs
}

/// [`dir_budget_stops`] for the provider **pages** one directory can multiply
///
/// This is the bound [`max_dirs`](LoadBudget::max_dirs) cannot express once a
/// wide directory is enumerated page by page: without it, one directory could
/// buy unbounded provider work while the distinct-path count stayed at one.
///
/// This is the **walk/resume** predicate: the source and resource walks reach
/// the provider for a directory the memo does not hold and for the next page of
/// one it can still grow ([`SeamMemo::dir_more`]), and both are refused once the
/// budget is spent. A directory whose enumeration is terminal needs no provider
/// call and is never refused here; the single-shot routes use
/// [`dir_page_budget_stops_on_miss`] instead, which also serves a *partial* memo
/// hit for free.
fn dir_page_budget_stops(memo: &SeamMemo, budget: LoadBudget, dir: &Path) -> bool {
    (!memo.holds_dir(dir) || memo.dir_more(dir)) && memo.dir_pages() >= budget.max_dir_pages
}

/// [`dir_page_budget_stops`] for the **single-shot** read
/// ([`SeamMemo::read_dir`]) that [`BudgetView`] and
/// [`ProjectLoader::load_dir`] use.
///
/// A single-shot read fetches a page only on a **miss**, so a directory the
/// memo already holds — complete *or* partially enumerated — is a free memo hit
/// and is never refused, even with the page budget spent; the read answers the
/// accumulated prefix it holds (marked truncated while incomplete). Only a read
/// that would reach the provider is stopped.
fn dir_page_budget_stops_on_miss(memo: &SeamMemo, budget: LoadBudget, dir: &Path) -> bool {
    !memo.holds_dir(dir) && memo.dir_pages() >= budget.max_dir_pages
}

/// The refusal one budget-stopped file read is answered with:
/// [`InputError::Unreadable`], never `NotFound`, so a caller that publishes the
/// outcome cannot turn "the load stopped" into evidence of absence.
fn text_budget_stop(path: &Path) -> InputError {
    InputError::unreadable(
        path,
        "the load budget was exhausted before this file could be read",
    )
}

/// [`text_budget_stop`] for a listing that would reach the provider past the
/// directory budget.
fn dir_budget_stop(path: &Path) -> InputError {
    InputError::unreadable(
        path,
        "the load budget was exhausted before this directory could be listed",
    )
}

/// The resource roots this loader walks: every visible source set's
/// `<source set>/resources`, every module's `<module>/src/main/resources`,
/// `<project>/AppScope/resources`, and the resource root of every **declared**
/// dependency (`HSP` module or installed `HAR`/ohpm package), canonicalized by
/// [`path_key`] and deduplicated.
///
/// The path spelling is [`crate::project::layout`]`'s — this function only
/// chooses the *set*, so the directory a load walked and the root an index was
/// labelled with cannot drift apart.
///
/// The list is sorted only to make the read walk deterministic; it is **not**
/// the declaration-priority order. The index keeps its roots in the priority
/// order the state owner constructs (a module's visible source sets, then its
/// base root, then `AppScope`, see `AnalysisHost`'s resource-root
/// construction), and the merge order of a visibility query is computed from
/// the declared dependency graph rather than from this list.
pub fn resource_root_paths(
    project: &ProjectModel,
    dependencies: &crate::resources::ResourceDependencies,
    plan: &ProductPlan,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for module in &project.modules {
        // A source set the served product activates is read like any other
        // root; the plan already proved each one's directory exists, and a
        // source set it did not prove names no path here.
        roots.extend(
            plan.source_sets_of(&module.name)
                .iter()
                .map(|source_set| path_key(&source_set.resource_root)),
        );
        roots.push(path_key(&module_resource_root(&module.root)));
    }
    roots.push(path_key(&app_scope_resource_root(&project.root)));
    for module in &project.modules {
        for dependency in dependencies.of_module(&module.name) {
            // An unresolved dependency (an HSP module this project does not
            // declare, a package ohpm has not installed) names no directory.
            // The walk skips it and the visibility query reports it missing —
            // the load never invents a path to read.
            if let Some(root) = dependency.resource_root.as_deref() {
                roots.push(path_key(root));
            }
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// Sorted, deduplicated seeds.
fn dedup(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut sorted: Vec<PathBuf> = paths.to_vec();
    sorted.sort();
    sorted.dedup();
    sorted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::{FsLoaderIo, Inputs, MemLoaderIo};
    use crate::project::SdkVersions;
    use crate::project::model::ModuleModel;
    use crate::resolution::sdk::SdkModel;
    use std::collections::BTreeMap;

    fn project(root: &str) -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(root),
            workspace_uri: crate::text::path_to_uri(Path::new(root)),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: PathBuf::from(root),
                source_root: PathBuf::from(root).join("src"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: vec![PathBuf::from(root).join("oh_modules")],
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "loader".to_string(),
        }
    }

    fn fixture() -> MemLoaderIo {
        let io = MemLoaderIo::new();
        io.add_file("/p/src/main.ets", "import { helper } from './lib';\n")
            .add_file(
                "/p/src/lib.ets",
                "export const helper = 1;\nimport './deep';\n",
            )
            .add_file("/p/src/deep.ets", "export const deep = 1;\n")
            .add_file("/p/oh_modules/pkg/index.ets", "export const packed = 1;\n");
        io
    }

    #[test]
    fn explicit_loads_gather_a_file_and_a_listing() {
        let io = fixture();
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        loader
            .load_file(Path::new("/p/src/lib.ets"))
            .expect("file loads");
        loader.load_dir(Path::new("/p/src")).expect("dir lists");

        let report = loader.report();
        assert_eq!(report.files, 1);
        assert_eq!(report.dirs, 1);
        let transaction = loader.transaction();
        let mut inputs = Inputs::new();
        let delta = transaction.apply(&mut inputs);
        assert!(delta.changed_file(Path::new("/p/src/lib.ets")));
        assert!(!delta.changed_dirs.is_empty());
    }

    #[test]
    fn the_walk_reads_the_closure_through_the_seam_exactly_once() {
        let io = fixture();
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        let report = loader.load_reachable(&[PathBuf::from("/p/src/main.ets")]);

        assert_eq!(report.files, 3, "main, lib and deep");
        assert_eq!(report.reads(), report.files + report.dirs);
        assert!(!report.truncated);
        assert!(report.failures.is_empty());
        assert!(report.removed.is_empty());
        let reads = io.text_reads();
        assert_eq!(
            reads,
            vec![
                PathBuf::from("/p/src/main.ets"),
                PathBuf::from("/p/src/lib.ets"),
                PathBuf::from("/p/src/deep.ets"),
            ],
            "each file is read once, in discovery order"
        );

        // The transaction carries the text, root and language of every file.
        let transaction = loader.transaction();
        let mut inputs = Inputs::new();
        let delta = transaction.apply(&mut inputs);
        assert_eq!(delta.changed_files.len(), 3);
        let main = inputs.file(Path::new("/p/src/main.ets")).expect("main");
        assert_eq!(main.language, Some(LanguageKind::ArkTs));
        assert!(main.source_root.is_some());
    }

    #[test]
    fn package_entries_join_the_closure() {
        let io = fixture();
        io.set_text(
            "/p/src/main.ets",
            "import { packed } from 'pkg';\nexport const x = 1;\n",
        );
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        let report = loader.load_reachable(&[PathBuf::from("/p/src/main.ets")]);
        assert_eq!(report.files, 2, "main and the package entry");
        assert!(report.dirs >= 2, "oh_modules and the package directory");
        assert!(
            io.text_reads()
                .contains(&PathBuf::from("/p/oh_modules/pkg/index.ets"))
        );
    }

    #[test]
    fn a_deleted_dependency_is_reported_as_removed_and_never_panics() {
        let io = MemLoaderIo::new();
        io.add_file("/p/src/main.ets", "import './gone';\n");
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        let report = loader.load_reachable(&[
            PathBuf::from("/p/src/main.ets"),
            PathBuf::from("/p/src/missing.ets"),
        ]);
        assert_eq!(report.files, 1);
        assert_eq!(
            report.removed,
            vec![
                PathBuf::from("/p/src/gone"),
                PathBuf::from("/p/src/missing.ets")
            ],
            "the seed and the specifier target it imports are both missing"
        );
        let transaction = loader.transaction();
        let mut inputs = Inputs::new();
        transaction.apply(&mut inputs);
        assert!(inputs.file(Path::new("/p/src/missing.ets")).is_none());
        assert!(inputs.is_absent_file(Path::new("/p/src/gone")));
    }

    #[test]
    fn an_unreadable_dependency_is_reported_and_the_walk_continues() {
        let io = fixture();
        io.fail("/p/src/deep.ets", "permission denied");
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        let report = loader.load_reachable(&[PathBuf::from("/p/src/main.ets")]);
        assert_eq!(report.files, 2, "main and lib");
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].0, PathBuf::from("/p/src/deep.ets"));
        assert!(!report.failures[0].1.is_not_found());
        assert!(
            report.removed.is_empty(),
            "an unreadable file is not removed"
        );
    }

    #[test]
    fn the_budget_bounds_the_walk_and_reports_truncation() {
        let io = fixture();
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
            max_files: 1,
            max_dirs: 1024,
            max_rounds: 4,
            ..LoadBudget::default()
        });
        let report = loader.load_reachable(&[PathBuf::from("/p/src/main.ets")]);
        assert!(report.truncated, "the budget cut the closure");
        assert_eq!(report.files, 1);
    }

    #[test]
    fn a_page_budget_cut_makes_the_load_incomplete() {
        let io = MemLoaderIo::new();
        io.add_file("/p/src/a.ets", "export const a = 1;\n")
            .add_file("/p/src/b.ets", "export const b = 1;\n");
        let project = project("/p");
        let sdk = SdkModel::empty();
        // A one-entry page size with a one-page total budget: the directory is
        // *pageable* but the page budget cuts the enumeration after its first
        // page, which is the genuinely unrecoverable case keeps.
        let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
            max_dir_entries: 1,
            max_dir_pages: 1,
            ..LoadBudget::default()
        });

        let load = loader.load_project(&[]);
        assert!(
            load.report.truncated,
            "a page budget cut is truncation, not a smaller project"
        );
        assert_eq!(
            load.targets,
            vec![PathBuf::from("/p/src/a.ets")],
            "the enumeration is the stable smallest prefix the page budget reached"
        );

        // The published listing keeps the fact, so a later snapshot's
        // completeness reads it without re-reading the provider.
        let mut inputs = Inputs::new();
        loader.transaction().apply(&mut inputs);
        assert!(
            inputs
                .dir(Path::new("/p/src"))
                .expect("the source listing is published")
                .truncated(),
            "the transaction must not publish the prefix as the whole directory"
        );
    }

    /// A directory wider than one page is **not** truncation: the
    /// walk pages it, the page budget is the only bound it can hit, and the
    /// result is a complete generation with every entry.
    #[test]
    fn a_directory_wider_than_one_page_still_enumerates_completely() {
        let io = MemLoaderIo::new();
        for index in 0..5 {
            io.add_file(format!("/p/src/f{index}.ets"), "export const x = 1;\n");
        }
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
            // Five one-entry pages enumerate the directory exactly; the page
            // budget carries extra headroom so the closure's own optional
            // directory probes (the manifest/package scan) are not what the
            // budget cuts.
            max_dir_entries: 1,
            max_dir_pages: 8,
            ..LoadBudget::default()
        });

        let load = loader.load_project(&[]);
        assert!(
            !load.report.truncated,
            "a pageable directory is complete: {:?}",
            load.report
        );
        assert_eq!(
            load.targets,
            (0..5)
                .map(|index| PathBuf::from(format!("/p/src/f{index}.ets")))
                .collect::<Vec<_>>(),
            "every entry of the wide directory is enumerated"
        );
        assert_eq!(
            io.dir_reads()
                .iter()
                .filter(|path| path.as_path() == Path::new("/p/src"))
                .count(),
            5,
            "one provider page per page of the directory: {:?}",
            io.dir_reads()
        );
    }

    /// A **partial** memo hit is free too: once a directory
    /// has a page in the memo, a single-shot `load_dir` serves the accumulation
    /// instead of refusing it for a spent page budget, and reaches no provider.
    /// Only a read that would fetch a page is stopped.
    #[test]
    fn a_partial_memo_hit_is_served_without_a_provider_page() {
        let io = MemLoaderIo::new();
        for index in 0..3 {
            io.add_file(format!("/p/src/f{index}.ets"), "export const x = 1;\n");
        }
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
            // One-entry pages and a one-page total budget: the first page is
            // bought, the second would be refused.
            max_dir_entries: 1,
            max_dir_pages: 1,
            ..LoadBudget::default()
        });

        loader
            .load_dir(Path::new("/p/src"))
            .expect("the first page");
        assert!(
            loader.report().truncated,
            "a partial enumeration under a spent budget is incomplete"
        );
        let pages = io.dir_reads().len();

        loader
            .load_dir(Path::new("/p/src"))
            .expect("a partial memo hit is never refused");
        assert_eq!(
            io.dir_reads().len(),
            pages,
            "the second read served the memo and reached no provider"
        );
    }

    #[test]
    fn explicit_loads_report_missing_paths_without_reading_the_filesystem() {
        let io = MemLoaderIo::new();
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        let missing = loader
            .load_file(Path::new("/p/src/absent.ets"))
            .expect_err("missing file");
        assert_eq!(missing.path(), Path::new("/p/src/absent.ets"));
        assert!(missing.error().is_not_found());
        assert!(matches!(missing, LoadError::Text { .. }));
        // The message is user-facing and names the path.
        assert!(missing.to_string().contains("/p/src/absent.ets"));
    }

    #[test]
    fn a_seed_that_does_not_parse_contributes_no_imports() {
        let io = MemLoaderIo::new();
        io.add_file("/p/src/broken.ets", "import { from './x';\n");
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        let report = loader.load_reachable(&[PathBuf::from("/p/src/broken.ets")]);
        assert_eq!(report.files, 1);
        assert!(report.failures.is_empty(), "a broken file is still read");
        assert_eq!(io.text_reads().len(), 1);
    }

    #[test]
    fn the_filesystem_provider_loads_a_real_fixture() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("src")).expect("dir");
        std::fs::write(
            dir.path().join("src/main.ets"),
            "import { helper } from './lib';\n",
        )
        .expect("write");
        std::fs::write(dir.path().join("src/lib.ets"), "export const helper = 1;\n")
            .expect("write");
        let root = dir.path().to_string_lossy().to_string();
        let project = project(&root);
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&FsLoaderIo, &project, &sdk);
        let report = loader.load_reachable(&[dir.path().join("src/main.ets")]);
        assert_eq!(report.files, 2);
        assert!(!report.truncated);
    }

    /// The module-manifest probe runs **after** the closure walk, so a budget
    /// that exactly covers the walk's pages must still publish every one of
    /// them. Read first, the probe would spend the last unit and starve the
    /// walk — the defect this ordering fixes.
    #[test]
    fn a_budget_spent_by_the_walk_still_publishes_every_walked_page() {
        let io = MemLoaderIo::new();
        io.add_file("/p/src/a.ets", "export const a = 1;\n")
            .add_file("/p/src/b.ets", "export const b = 1;\n");
        let project = project("/p");
        let sdk = SdkModel::empty();
        // Exactly the two pages the source-root plan walks; no room left for
        // the module manifest that follows.
        let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
            max_files: 2,
            ..LoadBudget::default()
        });
        let load = loader.load_project(&[]);

        assert_eq!(
            load.targets,
            vec![PathBuf::from("/p/src/a.ets"), PathBuf::from("/p/src/b.ets")],
            "the source-root plan enumerates both pages"
        );
        assert_eq!(
            load.report.files, 2,
            "both walked pages are published: {:?}",
            load.report
        );
        assert_eq!(
            load.report.provider_files, 2,
            "the manifest probe is refused, so it costs no provider read: {:?}",
            load.report
        );
        assert!(
            !load.report.truncated,
            "the manifest the walk never needed is not walk truncation: {:?}",
            load.report
        );

        let mut inputs = Inputs::new();
        loader.transaction().apply(&mut inputs);
        assert!(inputs.file(Path::new("/p/src/a.ets")).is_some());
        assert!(inputs.file(Path::new("/p/src/b.ets")).is_some());
        assert!(
            inputs.held_text(Path::new("/p/oh-package.json5")).is_none(),
            "a refused manifest is not published at all"
        );
    }

    /// With no manifest to read, the load publishes that **absence**, records no
    /// failure, and the workspace specifier answers exactly what it answered
    /// before the workspace branch existed: `NotFound`, no error, no candidates.
    #[test]
    fn an_absent_module_manifest_is_a_published_absence_not_a_failure() {
        let io = MemLoaderIo::new();
        io.add_file(
            "/p/src/main.ets",
            "import { x } from '@ohos/common';\nexport const y = x;\n",
        );
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk);
        let load = loader.load_project(&[]);

        assert!(!load.report.truncated, "{:?}", load.report);
        assert!(
            load.report.failures.is_empty(),
            "{:?}",
            load.report.failures
        );
        assert!(
            load.report
                .removed
                .contains(&PathBuf::from("/p/oh-package.json5")),
            "the missing manifest is published as absent: {:?}",
            load.report.removed
        );

        let mut inputs = Inputs::new();
        loader.transaction().apply(&mut inputs);
        assert!(inputs.held_text(Path::new("/p/oh-package.json5")).is_none());
        assert!(
            project.workspace_package(&inputs, "@ohos/common").is_none(),
            "no published manifest names a workspace package"
        );

        let packages = crate::resolution::packages::PackageIndex::scan_from(
            &inputs,
            &[PathBuf::from("/p/oh_modules")],
        );
        let probe = crate::resolution::imports::resolve_import_probed_in(
            &inputs,
            &project,
            &sdk,
            &packages,
            "@ohos/common",
            Path::new("/p/src/main.ets"),
            TextRange::empty(0u32.into()),
        );
        assert_eq!(probe.resolution, Ok(ImportResolution::NotFound(Vec::new())));
        assert!(
            probe.unlistable.is_empty(),
            "an absent candidate list is an answer, not an unknown: {:?}",
            probe.unlistable
        );
    }

    // ------------------------------------------------- the resumable cursor

    /// The batch cursor: the per-batch limits are measured as
    /// **deltas** of the shared memo counters, so a batch far smaller than the
    /// corpus suspends and resumes instead of truncating. The final load is the
    /// whole project, and no file is read twice across the batch boundaries.
    #[test]
    fn a_tiny_batch_budget_completes_the_whole_project() {
        let io = fixture();
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk).with_batch(BatchBudget {
            files: 1,
            dirs: 1,
            bytes: 1,
        });
        loader.start_project(&[], false);
        let mut steps = 0usize;
        let load = loop {
            steps += 1;
            assert!(steps < 1_000, "the cursor must make progress every batch");
            match loader.step_project() {
                LoadStep::Suspended => continue,
                LoadStep::Complete(load) => break load,
                other => panic!("a one-read batch may only suspend, got {other:?}"),
            }
        };
        assert!(steps > 1, "a one-read batch must suspend at least once");
        assert!(
            !load.report.truncated,
            "a batch boundary is not a truncation: {:?}",
            load.report
        );
        assert_eq!(load.report.files, 3, "main, lib and deep");
        assert_eq!(
            load.targets,
            vec![
                PathBuf::from("/p/src/deep.ets"),
                PathBuf::from("/p/src/lib.ets"),
                PathBuf::from("/p/src/main.ets"),
            ],
            "the whole source root is enumerated before the walk is cut"
        );
        // The memo is shared across batches, so re-entering the walk at a batch
        // boundary never re-reads a file: the closure is gathered once.
        let reads = io.text_reads();
        let mut unique = reads.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(reads.len(), unique.len(), "no batch may re-read: {reads:?}");
    }

    /// An owned loader must be `Send`: a background build owns one on its own
    /// thread and hands the finished transaction back to the state owner
    /// This is a compile-time property with one runtime-shaped
    /// pin, so a later field that reintroduces a non-`Send` handle (an `Rc`, a
    /// `RefCell`, a raw pointer) fails here rather than at the far-away spawn.
    #[test]
    fn an_owned_loader_can_cross_to_a_thread() {
        fn assert_send<T: Send>() {}
        assert_send::<ProjectLoader<'static, 'static>>();
    }

    /// Cancellation is observed at a deterministic checkpoint and answers
    /// [`LoadStep::Cancelled`]: the partial load is never described as complete,
    /// and the caller publishes nothing.
    #[test]
    fn a_cancelled_project_load_stops_at_a_checkpoint() {
        let io = fixture();
        let project = project("/p");
        let sdk = SdkModel::empty();
        // `AtomicUsize`, not `Cell`: the shared predicate is `Send + Sync`,
        // because an owned loader can cross to a background build thread.
        let polls = std::sync::atomic::AtomicUsize::new(0);
        let cancel = || {
            polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            polls.load(std::sync::atomic::Ordering::SeqCst) > 2
        };
        let mut loader = ProjectLoader::new(&io, &project, &sdk)
            .with_batch(BatchBudget {
                files: 1,
                dirs: 1,
                bytes: 1,
            })
            .with_cancellation(&cancel);
        loader.start_project(&[], false);
        let mut steps = 0usize;
        let step = loop {
            steps += 1;
            assert!(steps < 1_000, "the cancellation token must fire");
            match loader.step_project() {
                LoadStep::Suspended => continue,
                other => break other,
            }
        };
        assert_eq!(step, LoadStep::Cancelled);
        assert!(
            io.text_reads().len() < 3,
            "the walk stopped at the checkpoint, not after the whole closure: {:?}",
            io.text_reads()
        );
    }

    /// The **total** budget is the completeness ceiling: a project past it is
    /// reported [`LoadStep::Failed`] and truncated, never `Complete` over a
    /// prefix of the table.
    #[test]
    fn the_total_budget_fails_the_load_instead_of_completing_it_short() {
        let io = fixture();
        let project = project("/p");
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
            max_files: 1,
            ..LoadBudget::default()
        });
        loader.start_project(&[], false);
        let load = loop {
            match loader.step_project() {
                LoadStep::Suspended => continue,
                LoadStep::Failed(load) => break load,
                other => panic!("a total-budget stop must fail the load, got {other:?}"),
            }
        };
        assert!(load.report.truncated);
        assert_eq!(
            load.report.files, 1,
            "the read past the total budget is refused"
        );
        assert_eq!(
            load.targets.len(),
            3,
            "the enumeration was complete even though the walk was cut"
        );
    }
}
