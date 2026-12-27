// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The long-lived analysis workspace behind `hapx check --watch`.
//!
//! A one-shot check builds a [`CheckSession`] per run: discovery, the SDK
//! scan, the project load and the diagnosis are one lifetime. A watch wants
//! the opposite — the same question asked again about the same project — so
//! this module owns the state that may survive a round: one analysis host, the
//! project/SDK/schema identity it was built for, and the target set the last
//! enumeration proved.
//!
//! # What a round may reuse
//!
//! A batch of filesystem events is classified into the *least* work that is
//! still provably correct ([`Invalidation`]). The classification reads only
//! facts the workspace already holds — the project model, the SDK/schema roots
//! and the batch's own paths and event kinds — so it costs no disk read:
//!
//! * [`Invalidation::ApplyChanges`] — every event is a *change* to an ArkTS
//!   source file the last enumeration counted as a target, no input is left
//!   unproven by an earlier round, and nothing can move the target set. The
//!   batch's own reads are published as one transaction and the report is
//!   regenerated over the same target set
//!   ([`CheckSession::run_prepared`](super::session::CheckSession)): the
//!   project is not re-enumerated, the SDK is not re-scanned and no unchanged
//!   file is re-read. **Within** the round, only the targets this batch can
//!   reach are diagnosed: the changed targets themselves, and every target
//!   whose import relation reaches one of them (a surface change must reach its
//!   callers). Every other target carries the previous round's answer, which is
//!   current because every text its diagnosis read is byte-identical — see
//!   [`CheckSession::reused_targets`](super::session::CheckSession::reused_targets)
//!   for the measurement and the session's reuse proof for the rule.
//! * [`Invalidation::RebuildProject`] — anything that can move *what* the
//!   project contains or *which* targets it has: a creation or deletion, a
//!   manifest, a dependency tree or lock, a resource or configuration file, an
//!   overflowed or underspecified batch, a changed source the enumeration never
//!   saw, or a previous load that failed or was truncated. The batch is
//!   published, then the project is re-enumerated and reloaded through the
//!   existing [`CheckSession::run`](super::session::CheckSession) path.
//!   Discovery and the SDK scan are still reused.
//! * [`Invalidation::RebuildEnvironment`] — an event below the selected SDK or
//!   schema root, or a caller whose plan identity changed. The workspace
//!   refuses the round: only the caller can rebuild the plan, and only a new
//!   workspace can re-scan the SDK.
//!
//! A classification is conservative on purpose. An event this module cannot
//! prove harmless is project-level; uncertainty never becomes a cache hit, and
//! the levels are never chosen by elapsed time or by a guess about the edit.
//!
//! # Honesty of an incremental round
//!
//! The report is the same [`CheckReport`] one-shot runs produce, from the same
//! [`CheckSession::report_for`](super::session) pipeline: targets, checked,
//! unreadable, truncation, cancellation and the schedule are reset per round,
//! and the batch's own failed or truncated reads join the enumeration's facts
//! so a bad batch can never inherit the previous round's clean claim. What the
//! incremental path *does* trust is the previous enumeration: the source set it
//! proved is the target set this round reports. That is exactly why a creation,
//! a deletion and a change to a file the enumeration never counted are never
//! incremental, and why an unproven input — a failed load **or a failed batch
//! read**, remembered by the session until a full load proves it readable —
//! forces a reload: a failure must neither outlive the event that repaired the
//! input nor be forgotten by the next round that did not touch it.
//! If a publication contradicts the enumeration anyway — the host withdraws its
//! completeness — [`CheckWorkspace::run_changes`] reloads for that round
//! instead of reporting an unproven target set.
//!
//! A publication whose **step unwinds** is a different failure: the host reports
//! [`PublicationState::Torn`](crate::analysis::host::PublicationState), and its
//! own contract forbids taking a snapshot from it. The round then reports an
//! internal-failure incomplete report built without a snapshot, drops the host
//! and rebuilds it from the same identity; the next round is a full load over
//! the new host. The pre-batch snapshot is *not* reused: it predates the changes
//! the batch tried to publish, so presenting it would claim newer inputs were
//! checked.
//!
//! # What a round carries, and what denies it
//!
//! Carrying an answer is a **proof**, not a cache hit. A target keeps its
//! previous round's answer only while every input its diagnosis reads is
//! byte-identical: its own text, every file its import relation reaches
//! (`export … from` and literal dynamic imports included), and the
//! snapshot-wide facts the pipeline consults — the report's completeness terms
//! and the project-wide built-in augmentation fact. The session holds that
//! proof ([`RoundReuse`](super::session)); anything it cannot prove denies the
//! whole round:
//!
//! * the published input table's **shape** moved (a file or directory listing
//!   appeared or disappeared, an absence changed);
//! * a moved input is not published source text (a manifest, resource or
//!   configuration file — a project-level fact);
//! * a moved input can carry the augmentation fact (`interface`, plus `declare`
//!   for a source file), which no import edge relates to the answer;
//! * the previous round was not complete, an input is unproven, or the batch's
//!   own read failed or was truncated.
//!
//! A body edit therefore re-diagnoses the edited target and its importers (a
//! dependency's surface may have moved even when the edit looks local), and
//! carries every target the relation does not reach. A round the token stops
//! carries nothing: a cancelled report claims no answer it did not produce.
//!
//! # Lifetime and memory
//!
//! A workspace holds one host and the caches it already bounds (`ParseCache`,
//! `SemanticCache`, `InferenceMemo`, all budgeted). It holds no per-round
//! snapshot, no group workspace and no report: those die with the round. The
//! one thing that does survive is the reuse proof — one answer per target, an
//! input revision index and one edge per import — and it is **replaced**, never
//! accumulated, at the end of every complete round. A caller that rebuilds the
//! environment drops the whole workspace, which drops the host, its caches and
//! that proof together.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::check::CheckProfile;
use crate::analysis::host::{WatchedChange, WatchedChangeKind, WatchedChangeReport};
use crate::analysis::loader::LoadBudget;
use crate::base_db::{InputError, InputView, LoaderIo, SeamView};
use crate::cancel::CancelToken;
use crate::check::observer::CheckObserver;
use crate::check::session::{CheckError, CheckReport, CheckSession};
use crate::config_lang::schema::schema_generation;
use crate::project::discover::is_project_manifest;
use crate::resolution::sdk::SdkModel;
use sha2::{Digest, Sha256};

/// Total bytes [`sdk_content_generation`] reads before it switches to hashing a
/// declaration file's path and length only.
///
/// The digest exists for watch environment identity, so it may cost one read of
/// the indexed declaration surface but not an unbounded one. The pinned
/// declaration trees are far below this bound; a pathological tree still yields
/// a deterministic digest.
const MAX_GENERATION_BYTES: u64 = 64 * 1024 * 1024;
/// Largest single declaration file [`sdk_content_generation`] hashes in full. A
/// file past this bound contributes its path and length instead of forcing a
/// multi-hundred-megabyte read.
const MAX_GENERATION_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// The environment content a workspace was built from, beyond the paths.
///
/// A path-only identity cannot tell a same-path SDK/schema replacement from the
/// installation the host was actually built against. Each field is a content
/// digest; the empty string is "not observed by this caller" and compares as a
/// wildcard in [`CheckWorkspace::accepts`], which is what lets a freshly built
/// plan (whose discovery does not scan the SDK) reuse a healthy host.
///
/// The digests are computed once per workspace construction (and once per plan
/// rebuild for the small selection files); the selection stamp is also re-read
/// before an incremental round, never the SDK/schema generations:
///
/// * `selection` hashes the bytes of the toolchain-selection files the check
///   plan read (project `.hapx` configuration, the user configuration and the
///   default link target; registrations are watched as directory entries);
/// * `sdk` hashes the indexed SDK declaration content
///   ([`sdk_content_generation`]);
/// * `schema` hashes the schema adapter's input surface below the selected
///   toolchain root ([`schema_generation`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvironmentIdentity {
    pub selection: String,
    pub sdk: String,
    pub schema: String,
}

impl EnvironmentIdentity {
    /// Whether no content has been observed: every component compares as a
    /// wildcard.
    pub fn is_unobserved(&self) -> bool {
        self.selection.is_empty() && self.sdk.is_empty() && self.schema.is_empty()
    }

    /// The digest of a set of toolchain-selection inputs.
    ///
    /// Each path contributes its spelling, whether it exists, and either the
    /// file's text or both a symlink's target and the content it resolves to.
    /// The files are small configuration documents and links; reading them
    /// through the loader seam keeps the identity honest under a recording or
    /// hermetic provider, and happens only when the caller computes an identity.
    pub fn selection(io: &dyn crate::base_db::LoaderIo, files: &[PathBuf]) -> String {
        let mut files = files.to_vec();
        files.sort();
        files.dedup();
        let mut hasher = Sha256::new();
        for file in &files {
            let text = file.to_string_lossy();
            hasher.update((text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
            if let Some(target) = io.read_link(file) {
                let target = target.to_string_lossy();
                hasher.update(b"link");
                hasher.update((target.len() as u64).to_le_bytes());
                hasher.update(target.as_bytes());
                // A config behind a symlink is identified by its content too: a
                // retarget is visible through the link, and an edit behind the
                // same link is visible through the bytes.
                match io.read_text(file) {
                    Ok(text) => {
                        let bytes = text.as_bytes();
                        hasher.update(b"link-content");
                        hasher.update((bytes.len() as u64).to_le_bytes());
                        hasher.update(bytes);
                    }
                    Err(_) => {
                        hasher.update(b"link-content-unreadable");
                    }
                }
                continue;
            }
            match io.read_text(file) {
                Ok(text) => {
                    let bytes = text.as_bytes();
                    hasher.update(b"file");
                    hasher.update((bytes.len() as u64).to_le_bytes());
                    hasher.update(bytes);
                }
                Err(crate::base_db::InputError::NotFound { .. }) => {
                    hasher.update(b"missing");
                }
                Err(_) => {
                    hasher.update(b"file-unreadable");
                }
            }
        }
        let digest = hasher.finalize();
        format!("selection-content:{}", hex_digest(&digest))
    }
}

fn hex_digest(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    text
}

/// A digest of the SDK declaration **content** a model indexed.
///
/// [`SdkModel::identity`] names the roots and the package table; this generation
/// additionally covers the bytes a same-path SDK replacement can change without
/// renaming anything: each indexed package declaration, every ambient
/// declaration, the `sdk-pkg.json` metadata a replaced installation rewrites,
/// and the parsed device mapping generation.
///
/// # Cost
///
/// One read of each indexed declaration file through `io`, performed only when a
/// workspace is constructed (never per watch round). The read is bounded: a file
/// past [`MAX_GENERATION_FILE_BYTES`] or content past [`MAX_GENERATION_BYTES`]
/// contributes its path and length, and a path the provider cannot read
/// contributes its size and an error marker. A same-size edit past those bounds
/// can leave the digest equal; that is why the watch treats a delivered
/// environment event as a rebuild regardless of the digest — identity is a
/// second guard, not the only invalidation.
pub(crate) fn sdk_content_generation(sdk: &SdkModel, io: &dyn LoaderIo) -> String {
    let view = SeamView::new(io);
    let mut hasher = Sha256::new();
    absorb_bytes(&mut hasher, sdk.root.to_string_lossy().as_bytes());
    absorb_bytes(&mut hasher, sdk.identity().as_bytes());
    absorb_bytes(
        &mut hasher,
        sdk.device_capabilities().generation().as_bytes(),
    );
    if let Some(level) = sdk.compile_sdk_level() {
        absorb_bytes(&mut hasher, &level.to_le_bytes());
    }
    let (surface_files, directories) = sdk.declaration_surface();
    let mut files: std::collections::BTreeSet<PathBuf> = surface_files.into_iter().collect();
    // The metadata a replaced installation rewrites without touching a
    // declaration file: `<root>/sdk-pkg.json` and the same file in each direct
    // child candidate `compile_sdk_level_of` reads.
    files.insert(sdk.root.join("sdk-pkg.json"));
    if let Some(listing) = view.dir(&sdk.root) {
        for child in &listing.dirs {
            files.insert(child.join("sdk-pkg.json"));
        }
    }
    for directory in &directories {
        absorb_bytes(&mut hasher, directory.to_string_lossy().as_bytes());
        let mut names: Vec<String> = view
            .dir(directory)
            .map(|listing| {
                listing
                    .files
                    .iter()
                    .chain(&listing.dirs)
                    .chain(&listing.other)
                    .filter_map(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .map(std::string::ToString::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        absorb_bytes(&mut hasher, &(names.len() as u64).to_le_bytes());
        for name in names {
            absorb_bytes(&mut hasher, name.as_bytes());
        }
    }
    let mut budget = MAX_GENERATION_BYTES;
    for file in files {
        absorb_bytes(&mut hasher, file.to_string_lossy().as_bytes());
        let size = io.file_size(&file);
        if size.is_some_and(|size| size > MAX_GENERATION_FILE_BYTES || size > budget) {
            // Not read in full: the path and length are still part of the
            // generation, so replacing the file with another size does change
            // it.
            absorb_bytes(&mut hasher, &size.unwrap_or_default().to_le_bytes());
            absorb_bytes(&mut hasher, b"not-read");
            continue;
        }
        match io.read_text(&file) {
            Ok(text) => {
                let bytes = text.as_bytes();
                budget = budget.saturating_sub(bytes.len() as u64);
                absorb_bytes(&mut hasher, &(bytes.len() as u64).to_le_bytes());
                absorb_bytes(&mut hasher, bytes);
            }
            Err(error) => {
                absorb_bytes(&mut hasher, &size.unwrap_or_default().to_le_bytes());
                absorb_bytes(
                    &mut hasher,
                    match error {
                        InputError::NotFound { .. } => b"missing",
                        _ => b"unreadable",
                    },
                );
            }
        }
    }
    let digest = hasher.finalize();
    format!("sdk-content:{}", hex_digest(&digest))
}

/// Length-prefix one field into a generation digest, so two different field
/// sequences cannot hash the same bytes by concatenation.
fn absorb_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Everything a workspace was built from that an analysis round must not
/// silently change.
///
/// The comparison is [`PartialEq`]: a caller that rebuilt its plan compares the
/// new identity with [`CheckWorkspace::config`] and opens a new workspace when
/// they differ. The path fields and the [`EnvironmentIdentity`] content digests
/// are both part of it, so two workspaces built from different content at the
/// same paths never compare equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckWorkspaceConfig {
    /// The project root discovery ran on.
    pub project_root: PathBuf,
    /// The SDK root the analysis reads declarations from.
    pub sdk_root: PathBuf,
    /// The selected toolchain root, when the SDK came from one; the config
    /// schema adapter reads it.
    pub schema_root: Option<PathBuf>,
    /// Selected modules plus their local dependency closure.
    pub analysis_modules: Vec<String>,
    /// The explicit worker bound, when the caller set one.
    pub parallelism: Option<usize>,
    /// The read budget every load of this workspace uses.
    pub budget: LoadBudget,
    /// The toolchain-selection documents whose content decides the environment.
    pub selection_files: Vec<PathBuf>,
    /// Content digest of the SDK, schema and selection inputs.
    pub environment: EnvironmentIdentity,
    /// Explicit `.ets` grammar override for this workspace; `None` lets each
    /// project's `arkTSVersion` declaration decide.
    pub language_mode: Option<crate::syntax::LanguageMode>,
}

/// What one observed batch forces the next round to redo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invalidation {
    /// Publish the batch and report over the same target set.
    ApplyChanges,
    /// Publish the batch, then re-enumerate and reload the project.
    RebuildProject,
    /// The environment itself moved: the caller must rebuild the plan and the
    /// workspace.
    RebuildEnvironment,
    /// A publication step did not commit: the host was discarded and a new one
    /// was opened. The round reports an internal failure instead of a snapshot,
    /// and the next round is a full load over the new host.
    RestartHost,
}

impl Invalidation {
    /// The stable spelling the watch framing and `--verbose` output use.
    pub fn as_str(self) -> &'static str {
        match self {
            Invalidation::ApplyChanges => "apply-changes",
            Invalidation::RebuildProject => "rebuild-project",
            Invalidation::RebuildEnvironment => "rebuild-environment",
            Invalidation::RestartHost => "restart-host",
        }
    }

    /// Whether an incremental round may publish and report without a load.
    pub fn is_incremental(self) -> bool {
        self == Invalidation::ApplyChanges
    }
}

/// One coalesced watcher batch, in the vocabulary a workspace classifies.
///
/// The command's own [`WatchBatch`](crate::check) is a different type: this one
/// carries no debounce, path cap or rendering, only what decides the round.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeBatch {
    /// The paths the batch named, after coalescing, in the host's vocabulary.
    pub changes: Vec<WatchedChange>,
    /// The bounded channel or the path cap dropped events.
    pub overflowed: bool,
    /// At least one event was too coarse to describe a path change (a
    /// directory, a rename with one endpoint, a rescan request).
    pub rescan_required: bool,
}

impl ChangeBatch {
    /// A batch over `changes` with the caller's uncertainty flags.
    pub fn new(changes: Vec<WatchedChange>, overflowed: bool, rescan_required: bool) -> Self {
        ChangeBatch {
            changes,
            overflowed,
            rescan_required,
        }
    }

    /// Whether the batch names no path at all.
    ///
    /// A batch that names nothing proves nothing about the source set — the
    /// events were dropped or filtered — so it is never an incremental round.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// The SDK work one host construction did, as a measurement account.
///
/// Construction is where an SDK is scanned and its ambient declarations are
/// parsed; every later round reuses that model. The counters are therefore
/// per **host build**, not per round: a caller that samples them before and
/// after a round reads `0` for an incremental round and a positive delta for a
/// host restart or an environment rebuild. They never feed a report term.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SdkWork {
    /// SDK scans this workspace performed, one per host construction.
    pub scans: usize,
    /// Package declarations the scanned model indexed.
    pub packages: usize,
    /// Declaration files the model indexes, package and ambient ones alike.
    pub declaration_files: usize,
    /// Ambient declaration files whose text the scan parsed.
    pub ambient_parsed: usize,
    /// Ambient/global names that parse indexed.
    pub ambient_names: usize,
}

impl SdkWork {
    /// The account of the model `session` was just built over.
    fn observe(session: &CheckSession) -> SdkWork {
        let sdk = session.sdk_model();
        let (files, _directories) = sdk.declaration_surface();
        let discovery = sdk.ambient_index().discovery();
        SdkWork {
            scans: 1,
            packages: sdk.packages().len(),
            declaration_files: files.len(),
            ambient_parsed: discovery.scanned,
            ambient_names: sdk.ambient_index().len(),
        }
    }
}

/// One completed round: its report and, for a change round, what the batch
/// published.
#[derive(Debug)]
pub struct WorkspaceRound {
    /// The round's report, from the same pipeline one-shot runs use.
    pub report: CheckReport,
    /// The batch's own publication, absent for a full round and for a round
    /// whose publication step did not commit.
    pub applied: Option<WatchedChangeReport>,
    /// The work this round **actually** did, which can be more than the batch's
    /// classification asked for: a publication that contradicted the
    /// enumeration escalates to a reload. Callers render this, not their own
    /// earlier `classify`, so an observation line never claims a cheap round
    /// that was not cheap.
    pub invalidation: Invalidation,
}

impl WorkspaceRound {
    /// Provider reads the round's own batch performed; 0 when nothing was
    /// published.
    ///
    /// Measurement only: it never feeds a report term.
    pub fn batch_provider_reads(&self) -> usize {
        self.applied
            .as_ref()
            .map_or(0, |applied| applied.load.provider_reads())
    }
}

/// The project, SDK and schema one analysis host was built for.
///
/// Construction is the expensive half of a check (project discovery, the SDK
/// scan, the schema reader), so it happens once per environment: every round
/// after the first either publishes a batch into this host or reloads through
/// it.
#[derive(Debug)]
pub struct CheckWorkspace {
    session: CheckSession,
    config: CheckWorkspaceConfig,
    /// The watch's cancellation token, kept so a host discarded after a torn
    /// publication can be rebuilt on the same token.
    cancel: CancelToken,
    /// A host was discarded or rebuilt and the next round must re-enumerate
    /// instead of publishing into it: a fresh host has no enumeration to
    /// publish over, and the batch's events are already on disk.
    full_reload: bool,
    /// Measurement only: the SDK work the current host's construction did.
    sdk_work: SdkWork,
}

impl CheckWorkspace {
    /// Build the host for `config`: discovery, SDK scan and schema wiring, once.
    ///
    /// `cancel` is the watch's own token: construction observes it in discovery
    /// and in the SDK scan, and every later round observes it at the same
    /// checkpoints a one-shot run does.
    pub fn open(mut config: CheckWorkspaceConfig, cancel: CancelToken) -> Result<Self, CheckError> {
        config.project_root = crate::text::normalize_path_spelling(config.project_root);
        config.sdk_root = crate::text::normalize_path_spelling(config.sdk_root);
        config.schema_root = config.schema_root.map(crate::text::normalize_path_spelling);
        for file in &mut config.selection_files {
            *file = crate::text::normalize_path_spelling(&*file);
        }
        let profile = CheckProfile::Full;
        let mut session = CheckSession::new_with_cancellation_scoped(
            config.project_root.clone(),
            config.sdk_root.clone(),
            profile,
            config.budget,
            config.analysis_modules.clone(),
            cancel.clone(),
        )?
        // A watch is the one caller with a next round to carry into.
        .with_answer_carrying()
        .with_language_mode_override(config.language_mode);
        if let Some(schema_root) = &config.schema_root {
            session = session.with_schema_root(Some(schema_root.clone()));
        }
        if let Some(bound) = config.parallelism {
            session = session.with_parallelism(bound);
        }
        // The plan-side identity cannot hash the SDK (discovery does not scan
        // it), so construction is where the actual content generation is
        // recorded. One read of the indexed declaration surface and the small
        // selection/schema inputs per environment, never per round.
        config.environment = EnvironmentIdentity {
            selection: EnvironmentIdentity::selection(
                session.loader_io().as_ref(),
                &config.selection_files,
            ),
            sdk: session.sdk_content_generation(),
            schema: config
                .schema_root
                .as_deref()
                .map(schema_generation)
                .unwrap_or_default(),
        };
        let sdk_work = SdkWork::observe(&session);
        Ok(CheckWorkspace {
            session,
            config,
            cancel,
            full_reload: false,
            sdk_work,
        })
    }

    /// The identity this workspace was built for.
    pub fn config(&self) -> &CheckWorkspaceConfig {
        &self.config
    }

    /// Measurement only: the SDK scan work the current host's construction did.
    ///
    /// It never feeds a report term; a watch prints or asserts it as the
    /// evidence that an incremental round did not re-scan the SDK. `scans` is
    /// cumulative over the workspace's history (a restarted host adds one);
    /// the surface counters describe the current host. Comparing two readings
    /// therefore yields the work of the rounds in between.
    pub fn sdk_work(&self) -> SdkWork {
        self.sdk_work
    }

    /// Whether this workspace may answer a plan with the candidate identity.
    ///
    /// All path and scope fields must match. An environment component the
    /// candidate did not observe (a freshly built plan has not scanned the SDK)
    /// is a wildcard; a component it did observe — the selection digest is
    /// cheap enough to compute at plan time — must be equal.
    pub fn accepts(&self, candidate: &CheckWorkspaceConfig) -> bool {
        let mut candidate = candidate.clone();
        if candidate.environment.selection.is_empty() {
            candidate.environment.selection = self.config.environment.selection.clone();
        }
        if candidate.environment.sdk.is_empty() {
            candidate.environment.sdk = self.config.environment.sdk.clone();
        }
        if candidate.environment.schema.is_empty() {
            candidate.environment.schema = self.config.environment.schema.clone();
        }
        candidate == self.config
    }

    /// The declaration roots of this workspace's SDK model.
    ///
    /// The watch subscribes these after the first round; they are the trees the
    /// loader actually reads, never the whole installation.
    pub fn sdk_declaration_roots(&self) -> Vec<PathBuf> {
        self.session.sdk_declaration_roots()
    }

    /// Whether the toolchain-selection documents still match the workspace.
    ///
    /// A watch calls this before an incremental round: the selection files are
    /// tiny, and re-reading them catches a selection edit the watcher could not
    /// deliver (a missed registration, an atomic replacement outside the
    /// subscription) before the round publishes into a host built from the old
    /// toolchain. The SDK/schema content generation is **not** re-derived here;
    /// it is recorded once at construction.
    pub fn selection_is_current(&self) -> bool {
        EnvironmentIdentity::selection(
            self.session.loader_io().as_ref(),
            &self.config.selection_files,
        ) == self.config.environment.selection
    }

    /// The session the last round ran on.
    ///
    /// Read-only: it is how a caller renders the analysis report and reads the
    /// measurement counters, never a way to run the session behind the
    /// workspace's own bookkeeping. After a round whose publication did not
    /// commit this is the **rebuilt** session, not the host the round's report
    /// describes: a caller must branch on the round's
    /// [`Invalidation::RestartHost`] and not project that report through this
    /// session (see [`WorkspaceRound::invalidation`]).
    pub fn session(&self) -> &CheckSession {
        &self.session
    }

    /// Attach, replace or clear the presentation seam the next round runs
    /// with.
    ///
    /// Presentation only: the seam reaches the session, never the schedule,
    /// the budget or the report. The watch calls this once per round with that
    /// round's stream, so blocks appear while the round runs.
    pub fn set_observer(&mut self, observer: Option<Arc<dyn CheckObserver>>) {
        self.session.set_observer(observer);
    }

    /// Classify one batch into the least work that is still correct.
    ///
    /// Pure: it reads the held project model, the held enumeration facts and the
    /// configured roots, never the disk.
    ///
    /// Two guards keep an "ordinary edit" from being ordinary when it is not:
    ///
    /// * the enumeration this round would reuse must be **clean**. A load that
    ///   failed or was truncated has facts no batch can refresh, so only a
    ///   reload can speak for the current table — and that is also how a
    ///   recovered unreadable input stops making every later round incomplete.
    /// * a *changed* event must name a **target the enumeration counted**. An
    ///   editor that creates a file and writes it inside the debounce window
    ///   reports one `Changed` event for a file no enumeration has ever seen
    ///   ([`crate::check::workspace`]'s contract with the command's
    ///   last-event-wins coalescing); publishing it would leave the new target
    ///   outside this round's set, which is exactly the silent miss the
    ///   conservative levels exist to prevent.
    pub fn classify(&self, batch: &ChangeBatch) -> Invalidation {
        // The environment is the strongest invalidation and independent of the
        // enumeration: an event below a selected SDK/schema root rebuilds the plan
        // and the host even when the last load was dirty or the batch overflowed.
        if batch
            .changes
            .iter()
            .any(|change| self.is_environment_path(&change.path))
        {
            return Invalidation::RebuildEnvironment;
        }
        if batch.overflowed || batch.rescan_required || batch.is_empty() {
            return Invalidation::RebuildProject;
        }
        if !self.enumeration_is_clean() {
            return Invalidation::RebuildProject;
        }
        let mut level = Invalidation::ApplyChanges;
        for change in &batch.changes {
            if !self.is_incremental_change(change) {
                level = Invalidation::RebuildProject;
            }
        }
        level
    }

    /// Whether the published inputs are proven well enough to reuse the target
    /// set.
    ///
    /// The session keeps the fact, not this method: a **failed batch read** is
    /// as disqualifying as a failed enumeration, because the unreadable input
    /// still has no newer text and only a full load can settle it. `false` for a
    /// workspace that has not run yet — "no enumeration" is not a proven one.
    fn enumeration_is_clean(&self) -> bool {
        self.session.load_report().is_some() && self.session.inputs_proven()
    }

    /// Whether `path` is analysis environment rather than project input.
    ///
    /// An unset root (a missing SDK's empty session root) contains nothing:
    /// `Path::starts_with("")` is true for every path, so an empty root would
    /// turn each project edit into an environment rebuild.
    ///
    /// The toolchain-selection documents are environment even when they live
    /// inside the project (`.hapx/config.toml`): a change to one re-resolves the
    /// selected installation, which no project-level reload can apply to the
    /// held SDK model.
    fn is_environment_path(&self, path: &Path) -> bool {
        let below = |root: &Path| !root.as_os_str().is_empty() && path.starts_with(root);
        below(&self.config.sdk_root)
            || self.config.schema_root.as_deref().is_some_and(below)
            || self.config.selection_files.iter().any(|file| {
                path == file
                    || path.starts_with(file)
                    // A directory on the way to a missing selection document
                    // (`.hapx` being created) is environment too. The project
                    // root is excluded: it is every document's ancestor and a
                    // project-root event is not an environment change.
                    || (file.starts_with(path) && path != self.config.project_root)
            })
    }

    /// Whether one event can be published without moving the target set or the
    /// project model.
    fn is_incremental_change(&self, change: &WatchedChange) -> bool {
        change.kind == WatchedChangeKind::Changed
            && is_arkts_source(&change.path)
            && !is_project_manifest(&change.path)
            && !is_package_path(&change.path)
            && self.is_enumerated_target(&change.path)
    }

    /// Whether the last enumeration counted `path` as one of its targets.
    fn is_enumerated_target(&self, path: &Path) -> bool {
        self.session.targets().iter().any(|target| target == path)
    }

    /// The first round, and every round the project level selects: enumerate,
    /// read the closure, diagnose every target.
    pub fn run(&mut self) -> WorkspaceRound {
        if let Some(round) = self.ensure_host_healthy() {
            return round;
        }
        // The load re-reads the table, so whatever a discarded host left
        // unproven is settled by this round's own enumeration.
        self.full_reload = false;
        WorkspaceRound {
            report: self.session.run(),
            applied: None,
            invalidation: Invalidation::RebuildProject,
        }
    }

    /// Apply one batch and report over the target set the last enumeration
    /// proved.
    ///
    /// The guards are the same facts [`classify`](Self::classify) reads, so a
    /// caller that reaches this entry with a batch the classification did not
    /// approve still cannot outrun the proof:
    ///
    /// * a batch that is not [`Invalidation::ApplyChanges`] takes
    ///   [`run_project`](Self::run_project) instead;
    /// * a batch whose publication **contradicted** the enumeration (the host
    ///   withdrew its completeness because the transaction carried a check
    ///   target the enumeration never saw) is reloaded, because the round must
    ///   not report a clean answer over a target set the publication just
    ///   disproved.
    ///
    /// A batch that is cancelled before it starts is not read at all: the round
    /// reports the cancellation and publishes nothing.
    pub fn run_changes(&mut self, batch: &ChangeBatch) -> WorkspaceRound {
        if let Some(round) = self.ensure_host_healthy() {
            return round;
        }
        // A host that was just rebuilt has no enumeration the batch could be
        // published over; the events are already on disk, so the recovery round
        // is the plain load.
        if self.full_reload {
            return self.run();
        }
        if !self.classify(batch).is_incremental() {
            return self.run_project(batch);
        }
        if self.session.is_cancelled() {
            return WorkspaceRound {
                report: self.session.run_prepared(None),
                applied: None,
                invalidation: Invalidation::ApplyChanges,
            };
        }
        let applied = match self.publish(&batch.changes) {
            Publication::Committed(applied) => applied,
            Publication::Torn(round) => return round,
        };
        if !applied.complete {
            // The publication left the table unproven. Only an enumeration can
            // say what the project now contains, so this round pays for one
            // instead of reporting the previous target set as clean.
            return WorkspaceRound {
                report: self.session.run(),
                applied: Some(applied),
                invalidation: Invalidation::RebuildProject,
            };
        }
        let report = self.session.run_prepared(Some(&applied));
        WorkspaceRound {
            report,
            applied: Some(applied),
            invalidation: Invalidation::ApplyChanges,
        }
    }

    /// Apply one batch, then re-enumerate and reload the project.
    ///
    /// The batch is published first so a deletion withdraws its inputs and a
    /// creation publishes its text before the enumeration decides the target
    /// set; the load that follows is the same one a one-shot run performs, so
    /// the round's completeness terms are the enumeration's.
    pub fn run_project(&mut self, batch: &ChangeBatch) -> WorkspaceRound {
        if let Some(round) = self.ensure_host_healthy() {
            return round;
        }
        if self.full_reload {
            return self.run();
        }
        let applied = if self.session.is_cancelled() || batch.is_empty() {
            None
        } else {
            match self.publish(&batch.changes) {
                Publication::Committed(applied) => Some(applied),
                Publication::Torn(round) => return round,
            }
        };
        WorkspaceRound {
            report: self.session.run(),
            applied,
            invalidation: Invalidation::RebuildProject,
        }
    }

    /// Publish one batch, or answer with the round a torn publication earns.
    ///
    /// The host deliberately leaves itself [`PublicationState::Torn`] when a
    /// publication step unwinds (`analysis::host::AnalysisHost::publishing`),
    /// and a torn host must not be snapshotted. The unwind is caught here, at
    /// the round boundary, because the alternative — letting it escape — would
    /// end the watch instead of reporting the round and recovering.
    fn publish(&mut self, changes: &[WatchedChange]) -> Publication {
        let published = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.session.apply_changes(changes)
        }));
        match published {
            Ok(applied) if !self.session.host_is_torn() => Publication::Committed(applied),
            Ok(_) => Publication::Torn(self.torn_round(
                "the input publication did not commit, so the analysis host was discarded \
                 without reporting its half-written state",
            )),
            Err(payload) => Publication::Torn(self.torn_round(&format!(
                "the input publication did not commit ({})",
                panic_message(payload.as_ref())
            ))),
        }
    }

    /// Report a torn publication honestly, then discard and rebuild the host.
    ///
    /// The report is built from the torn session without a snapshot (target
    /// count only, nothing checked), so it is incomplete and names the internal
    /// failure. Reopening now is what lets the **next** round recover; a rebuild
    /// that fails is not hidden — the round's reason names it and the next entry
    /// retries rather than snapshotting the torn host.
    fn torn_round(&mut self, reason: &str) -> WorkspaceRound {
        let report = self.session.torn_report(reason);
        if let Err(error) = self.reopen_host() {
            // The session is still the torn one (a failed reopen changes
            // nothing), so its report can carry the rebuild failure as well.
            return WorkspaceRound {
                report: self.session.torn_report(&format!(
                    "{reason}; the replacement host could not be built: {error}"
                )),
                applied: None,
                invalidation: Invalidation::RestartHost,
            };
        }
        WorkspaceRound {
            report,
            applied: None,
            invalidation: Invalidation::RestartHost,
        }
    }

    /// Replace a torn host before a round uses it.
    ///
    /// `None` means the session is usable (a healthy one, or one that was just
    /// rebuilt). `Some(round)` is the incomplete round a host that cannot be
    /// rebuilt earns: it is reported, never snapshotted.
    fn ensure_host_healthy(&mut self) -> Option<WorkspaceRound> {
        if !self.session.host_is_torn() {
            return None;
        }
        match self.reopen_host() {
            Ok(()) => None,
            Err(error) => Some(WorkspaceRound {
                report: self.session.torn_report(&format!(
                    "the analysis host did not commit a publication and could not be rebuilt: \
                     {error}"
                )),
                applied: None,
                invalidation: Invalidation::RestartHost,
            }),
        }
    }

    /// Build a fresh host from the same identity and make it the next round's.
    ///
    /// The next round must re-enumerate (`full_reload`): a fresh host has no
    /// target set and no published table to reuse, and the batch's events are
    /// already reflected on disk.
    fn reopen_host(&mut self) -> std::result::Result<(), CheckError> {
        let next = CheckWorkspace::open(self.config.clone(), self.cancel.clone())?;
        self.sdk_work = SdkWork {
            scans: self.sdk_work.scans + next.sdk_work.scans,
            ..next.sdk_work
        };
        self.session = next.session;
        self.full_reload = true;
        Ok(())
    }
}

/// What publishing one batch produced.
enum Publication {
    /// The host committed the batch; the report may be made over it.
    Committed(WatchedChangeReport),
    /// The publication step did not return: the round is an internal failure.
    Torn(WorkspaceRound),
}

/// A panic payload's message, for the incompleteness reason of a torn
/// publication.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without a message".to_owned())
}

/// Whether `path` is a file the checker parses as project/package source.
///
/// Declaration bundles (`.d.ts`, `.d.ets`) are deliberately excluded: their
/// change moves an ambient surface other files resolve against, which is a
/// project-level fact, not a body edit.
fn is_arkts_source(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    if name.ends_with(".d.ts") || name.ends_with(".d.ets") {
        return false;
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension == "ets" || extension == "ts")
}

/// Whether `path` lives in an installed or local package tree, where a change
/// is a dependency-surface change rather than an ordinary source edit.
fn is_package_path(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            std::path::Component::Normal(name)
                if name == "oh_modules" || name == ".ohpm"
        )
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{Arc, Weak};

    use super::*;
    use crate::check::session::CheckReport;
    use arkts_lsp_test_support::check_watch_corpus::{
        BROKEN_BODY, CLEAN_BODY, CheckWatchCorpus, SDK_API_VERSION, SDK_DECLARATION,
    };

    /// The workspace configuration over the committed benchmark corpus.
    fn corpus_config(corpus: &CheckWatchCorpus) -> CheckWorkspaceConfig {
        CheckWorkspaceConfig {
            project_root: corpus.root(),
            sdk_root: corpus.sdk_root(),
            schema_root: None,
            analysis_modules: vec!["entry".to_string()],
            parallelism: None,
            budget: LoadBudget::default(),
            selection_files: Vec::new(),
            environment: EnvironmentIdentity::default(),
            language_mode: None,
        }
    }

    /// One HarmonyOS project on disk: a root package, a `default` product, one
    /// `entry` module and an empty SDK root.
    ///
    /// A real tree matters here: the point of the workspace is which **disk
    /// reads** a round performs, so the fixture is what a recording provider
    /// would see, not an in-memory model.
    struct Fixture {
        directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Fixture {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            fs::create_dir_all(root.join("entry/src/main/ets/pages")).unwrap();
            fs::create_dir_all(root.join("entry/src/main/resources/base/element")).unwrap();
            fs::create_dir_all(root.join("sdk")).unwrap();
            fs::write(root.join("oh-package.json5"), "{ name: 'fixture' }\n").unwrap();
            fs::write(
                root.join("build-profile.json5"),
                r#"{
                    app: {
                        products: [{ name: 'default' }],
                        buildModeSet: [{ name: 'debug' }],
                    },
                    modules: [{ name: 'entry', srcPath: './entry' }],
                }"#,
            )
            .unwrap();
            fs::write(root.join("entry/oh-package.json5"), "{ name: 'entry' }\n").unwrap();
            fs::write(
                root.join("entry/src/main/module.json5"),
                "{ module: { type: 'entry' } }\n",
            )
            .unwrap();
            fs::write(
                root.join("entry/src/main/resources/base/element/string.json"),
                "{ string: [{ name: 'app_name', value: 'fixture' }] }\n",
            )
            .unwrap();
            fs::write(Self::index(root), "export const value: number = 1;\n").unwrap();
            fs::write(
                Self::consumer(root),
                "import { value } from './Index';\nexport const used: number = value;\n",
            )
            .unwrap();
            Fixture { directory }
        }

        fn index(root: &Path) -> PathBuf {
            root.join("entry/src/main/ets/pages/Index.ets")
        }

        fn consumer(root: &Path) -> PathBuf {
            root.join("entry/src/main/ets/pages/Consumer.ets")
        }

        fn root(&self) -> PathBuf {
            self.directory.path().canonicalize().unwrap()
        }

        fn index_path(&self) -> PathBuf {
            Self::index(&self.root())
        }

        fn consumer_path(&self) -> PathBuf {
            Self::consumer(&self.root())
        }

        /// One SDK declaration file the model indexes, so a same-path content
        /// replacement is observable on the real disk.
        fn sdk_declaration_path(&self) -> PathBuf {
            self.root()
                .join("sdk/default/openharmony/ets/api/@ohos.fixture.d.ts")
        }

        fn write_sdk(&self, declaration: &str) {
            let declaration_path = self.sdk_declaration_path();
            fs::create_dir_all(declaration_path.parent().unwrap()).unwrap();
            fs::write(&declaration_path, declaration).unwrap();
            fs::write(
                self.root().join("sdk/default/sdk-pkg.json"),
                r#"{"data":{"apiVersion":"26","platformVersion":"26.0.0"}}"#,
            )
            .unwrap();
        }

        fn config(&self) -> CheckWorkspaceConfig {
            CheckWorkspaceConfig {
                project_root: self.root(),
                sdk_root: self.root().join("sdk"),
                schema_root: None,
                analysis_modules: vec!["entry".to_string()],
                parallelism: None,
                budget: LoadBudget::default(),
                selection_files: Vec::new(),
                environment: EnvironmentIdentity::default(),
                language_mode: None,
            }
        }

        fn workspace(&self) -> CheckWorkspace {
            CheckWorkspace::open(self.config(), CancelToken::new()).expect("the fixture opens")
        }

        fn write_index(&self, text: &str) {
            fs::write(self.index_path(), text).unwrap();
        }

        /// One fresh session over the current disk state: the oracle an
        /// incremental round must equal.
        fn oracle(&self) -> CheckReport {
            let config = self.config();
            let mut session = CheckSession::new_with_cancellation_scoped(
                config.project_root.clone(),
                config.sdk_root.clone(),
                CheckProfile::Full,
                config.budget,
                config.analysis_modules.clone(),
                CancelToken::new(),
            )
            .unwrap()
            .with_language_mode_override(config.language_mode);
            if let Some(root) = &config.schema_root {
                session = session.with_schema_root(Some(root.clone()));
            }
            session.run()
        }

        fn changed(path: &Path) -> WatchedChange {
            WatchedChange::new(path, WatchedChangeKind::Changed)
        }

        fn created(path: &Path) -> WatchedChange {
            WatchedChange::new(path, WatchedChangeKind::Created)
        }

        fn deleted(path: &Path) -> WatchedChange {
            WatchedChange::new(path, WatchedChangeKind::Deleted)
        }
    }

    /// One incremental round equals a fresh session over the same disk state.
    fn assert_matches_oracle(round: &WorkspaceRound, fixture: &Fixture) {
        assert_eq!(
            round.report,
            fixture.oracle(),
            "an incremental round and a fresh session must answer the same question"
        );
    }

    /// Add one target that imports nothing and that nothing imports. It is the
    /// witness a per-target reuse needs: no import relation can reach it, so a
    /// round that edits another target must carry it.
    fn write_independent_target(fixture: &Fixture) {
        fs::write(
            fixture.root().join("entry/src/main/ets/pages/Notes.ets"),
            "export const note: string = 'notes';\n",
        )
        .unwrap();
    }

    /// The three budgeted caches one host owns, held weakly.
    ///
    /// The caches are the host's own (`AnalysisHost::new` builds them once with
    /// the existing defaults), so a live weak handle proves the host was not
    /// re-created per round, and a dead one proves a dropped workspace released
    /// them instead of leaving a history behind.
    struct WeakCaches {
        parse: Weak<crate::analysis::query::ParseCache>,
        semantic: Weak<crate::analysis::semantic_cache::SemanticCache>,
        inference: Weak<crate::analysis::inference_memo::InferenceMemo>,
    }

    impl WeakCaches {
        fn of(session: &CheckSession) -> WeakCaches {
            let snapshot = session.snapshot();
            WeakCaches {
                parse: Arc::downgrade(snapshot.parse_cache()),
                semantic: Arc::downgrade(snapshot.semantic_cache()),
                inference: Arc::downgrade(snapshot.inference_memo()),
            }
        }

        /// The caches are still the same live allocations and inside their
        /// configured byte budgets.
        fn assert_within_budget(&self, session: &CheckSession, round: usize) {
            assert!(
                self.parse.upgrade().is_some(),
                "round {round} rebuilt the parse cache instead of reusing the host's"
            );
            assert!(
                self.semantic.upgrade().is_some(),
                "round {round} rebuilt the semantic cache instead of reusing the host's"
            );
            assert!(
                self.inference.upgrade().is_some(),
                "round {round} rebuilt the inference memo instead of reusing the host's"
            );
            let snapshot = session.snapshot();
            let parse = snapshot.parse_cache().stats();
            assert!(
                parse.accounted_bytes <= parse.budget_bytes,
                "round {round}: parse cache holds {} accounted bytes over its {} budget",
                parse.accounted_bytes,
                parse.budget_bytes
            );
            let semantic = snapshot.semantic_cache().stats();
            assert!(
                semantic.resident_bytes <= semantic.budget_bytes,
                "round {round}: semantic cache holds {} resident bytes over its {} budget",
                semantic.resident_bytes,
                semantic.budget_bytes
            );
            let memo = snapshot.inference_memo();
            let memo_stats = memo.stats();
            assert!(
                memo_stats.retained_bytes <= memo.budget_bytes(),
                "round {round}: inference memo retains {} bytes over its {} budget",
                memo_stats.retained_bytes,
                memo.budget_bytes()
            );
        }

        fn assert_released(&self) {
            assert!(
                self.parse.upgrade().is_none(),
                "the parse cache outlived its workspace"
            );
            assert!(
                self.semantic.upgrade().is_none(),
                "the semantic cache outlived its workspace"
            );
            assert!(
                self.inference.upgrade().is_none(),
                "the inference memo outlived its workspace"
            );
        }
    }

    #[test]
    fn a_body_edit_reports_the_new_state_without_reloading_the_project() {
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        let first = workspace.run();
        assert_eq!(first.report.targets(), 2);
        assert_eq!(first.report.checked(), 2);
        assert!(first.report.is_complete(), "the first round is complete");
        let enumeration_reads = workspace
            .session()
            .load_report()
            .expect("the first round loaded the project")
            .provider_reads();
        assert!(
            enumeration_reads >= 2,
            "the enumeration reads the fixture's inputs"
        );

        fixture.write_index("export const value: number = 1;\nexport const extra = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);

        assert_eq!(
            round.report.targets(),
            2,
            "the target set is the enumeration's"
        );
        assert_eq!(round.report.checked(), 2);
        assert!(
            !round.report.diagnostics().is_empty(),
            "the edited body's syntax error is reported"
        );
        assert!(
            round.batch_provider_reads() < enumeration_reads,
            "the round reads less than the enumeration it reuses: batch {} vs enumeration {}",
            round.batch_provider_reads(),
            enumeration_reads
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn incremental_and_fresh_reports_stay_equal_over_a_hundred_rounds() {
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        let first = workspace.run();
        let enumeration_reads = workspace
            .session()
            .load_report()
            .expect("the first round loaded the project")
            .provider_reads();
        let mut round_reads: Option<usize> = None;
        assert!(first.report.is_complete());
        // The strong handles the caches live behind, kept weak: after the
        // workspace is dropped, nothing analysis-derived may outlive it.
        let caches = WeakCaches::of(workspace.session());

        for round in 0..100usize {
            // Alternate a clean body and one carrying a syntax error, so every
            // round both publishes and withdraws a diagnostic.
            let body = if round % 2 == 0 {
                "export const value: number = 1;\nexport const broken = ;\n"
            } else {
                "export const value: number = 1;\n"
            };
            fixture.write_index(body);
            let changes = vec![Fixture::changed(&fixture.index_path())];
            let batch = ChangeBatch::new(changes, false, false);
            assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
            let outcome = workspace.run_changes(&batch);

            assert_eq!(outcome.report.targets(), 3);
            assert_eq!(outcome.report.checked(), 3);
            assert!(outcome.report.is_complete(), "round {round} is complete");
            assert_eq!(
                outcome.report.diagnostics().is_empty(),
                round % 2 != 0,
                "round {round} reports exactly what the body carries"
            );
            // The independent target is carried every round: it imports
            // nothing and nothing imports it, so neither body's edit can move
            // its answer.
            assert_eq!(
                workspace.session().reused_targets(),
                1,
                "round {round} carries the target no edit reached"
            );
            // One changed file costs the same reads every round: the batch and
            // its parent listings, never the project.
            let reads = outcome.batch_provider_reads();
            assert!(
                reads < enumeration_reads,
                "round {round} reads {reads} against the enumeration's {enumeration_reads}"
            );
            assert_eq!(
                round_reads.unwrap_or(reads),
                reads,
                "round {round} performs the same bounded work as every other round"
            );
            round_reads = Some(reads);
            // The caches are the host's existing budgeted ones, never a
            // per-round copy or a growing history: every round stays inside
            // the configured byte budget.
            caches.assert_within_budget(workspace.session(), round);
            // Every group workspace is dropped at the round's end, and the
            // worker set that was released never exceeded the threads spawned.
            let session = workspace.session();
            assert_eq!(
                session.released_groups(),
                session.schedule().len(),
                "round {round} released every group workspace it opened"
            );
            assert!(
                session.released_groups() > 0,
                "round {round} checked at least one group"
            );
            assert!(
                session.joined_workers() <= session.worker_threads(),
                "round {round} joined {} workers over {} spawned",
                session.joined_workers(),
                session.worker_threads()
            );
            assert!(
                session.worker_threads() <= session.parallelism(),
                "round {round} spawned {} workers over the bound {}",
                session.worker_threads(),
                session.parallelism()
            );
            assert_matches_oracle(&outcome, &fixture);
        }

        // The workspace owns the only strong handles: dropping it releases the
        // host and every cache with it, and a rebuilt host has the same
        // lifetime.
        drop(workspace);
        caches.assert_released();
        let rebuilt = fixture.workspace();
        assert!(rebuilt.session().load_report().is_none(), "a fresh host");
        let rebuilt_caches = WeakCaches::of(rebuilt.session());
        drop(rebuilt);
        rebuilt_caches.assert_released();
    }

    #[test]
    fn a_cross_file_surface_change_reaches_an_unchanged_caller() {
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        let first = workspace.run();
        assert!(
            first.report.diagnostics().is_empty(),
            "the caller resolves the export: {:?}",
            first.report.diagnostics()
        );

        // The edited file stays valid; only the name its caller imports moves.
        fixture.write_index("export const renamed: number = 1;\n");
        let changes = vec![Fixture::changed(&fixture.index_path())];
        let batch = ChangeBatch::new(changes, false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);

        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Consumer.ets")),
            "the unchanged caller reports the moved export: {:?}",
            round.report.diagnostics()
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_source_creation_and_deletion_rebuild_the_project() {
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 2);

        let created = fixture.root().join("entry/src/main/ets/pages/Added.ets");
        fs::write(&created, "export const added = 1;\n").unwrap();
        let batch = ChangeBatch::new(vec![Fixture::created(&created)], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::RebuildProject);
        let round = workspace.run_project(&batch);
        assert_eq!(
            round.report.targets(),
            3,
            "the new source joins the targets"
        );
        assert_eq!(round.report.checked(), 3);
        assert_matches_oracle(&round, &fixture);

        fs::remove_file(&created).unwrap();
        let batch = ChangeBatch::new(vec![Fixture::deleted(&created)], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::RebuildProject);
        let round = workspace.run_project(&batch);
        assert_eq!(
            round.report.targets(),
            2,
            "the deleted source leaves the target set"
        );
        assert_eq!(round.report.checked(), 2);
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn resource_manifest_and_package_changes_rebuild_the_project() {
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        workspace.run();
        let root = fixture.root();
        for path in [
            root.join("entry/src/main/resources/base/element/string.json"),
            root.join("build-profile.json5"),
            root.join("entry/src/main/module.json5"),
            root.join("entry/oh_modules/@ohos/library/index.ets"),
            root.join("entry/src/main/ets/pages/Types.d.ts"),
            root.join("entry/src/main/ets/pages/Type.ets.d.ts"),
        ] {
            let batch = ChangeBatch::new(vec![Fixture::changed(&path)], false, false);
            assert_eq!(
                workspace.classify(&batch),
                Invalidation::RebuildProject,
                "{} cannot be published incrementally",
                path.display()
            );
        }
        let source = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(
            workspace.classify(&source),
            Invalidation::ApplyChanges,
            "an ArkTS body edit is the one incremental shape"
        );
    }

    #[test]
    fn an_sdk_or_schema_change_requires_a_new_workspace() {
        let fixture = Fixture::new();
        let mut config = fixture.config();
        config.schema_root = Some(fixture.root().join("toolchain"));
        let workspace = CheckWorkspace::open(config, CancelToken::new()).unwrap();
        let root = fixture.root();

        for path in [
            root.join("sdk/default/openharmony/ets/api/@ohos.ability.d.ts"),
            root.join("toolchain/schema/role.json"),
        ] {
            let batch = ChangeBatch::new(vec![Fixture::changed(&path)], false, false);
            assert_eq!(
                workspace.classify(&batch),
                Invalidation::RebuildEnvironment,
                "{} belongs to the analysis environment",
                path.display()
            );
        }
    }

    /// Replacing an SDK declaration in place — same path, changed bytes — must
    /// produce a different environment identity, so two hosts built from the two
    /// states can never compare equal even though every path is unchanged.
    #[test]
    fn an_in_place_sdk_content_change_is_a_new_environment_identity() {
        let fixture = Fixture::new();
        fixture.write_sdk("export interface FixtureSdk { value: number }\n");
        let first = CheckWorkspace::open(fixture.config(), CancelToken::new()).unwrap();
        let first_sdk = first.config().environment.sdk.clone();
        assert!(
            first_sdk.starts_with("sdk-content:"),
            "the SDK identity is a content generation, not a path: {first_sdk}"
        );
        let same = CheckWorkspace::open(fixture.config(), CancelToken::new()).unwrap();
        assert_eq!(
            first_sdk,
            same.config().environment.sdk,
            "identical content at the same path is one generation"
        );

        fixture.write_sdk("export interface FixtureSdk { value: string }\n");
        let second = CheckWorkspace::open(fixture.config(), CancelToken::new()).unwrap();

        assert_ne!(
            first_sdk,
            second.config().environment.sdk,
            "the changed declaration must change the content generation"
        );
        assert_ne!(
            first.config().environment,
            second.config().environment,
            "two hosts built from different content at the same paths differ"
        );
        assert!(
            !first.accepts(second.config()),
            "the old workspace cannot answer a plan built from the replacement"
        );
    }

    #[test]
    fn a_selection_file_change_is_an_environment_change() {
        let fixture = Fixture::new();
        let selection = fixture.root().join(".hapx/config.toml");
        fs::create_dir_all(selection.parent().unwrap()).unwrap();
        fs::write(&selection, "toolchain = 'first'\n").unwrap();
        let mut config = fixture.config();
        config.selection_files = vec![selection.clone()];
        let workspace = CheckWorkspace::open(config, CancelToken::new()).unwrap();

        let changed = ChangeBatch::new(vec![Fixture::changed(&selection)], false, false);
        assert_eq!(
            workspace.classify(&changed),
            Invalidation::RebuildEnvironment,
            "a selection edit re-resolves the toolchain; no project reload can apply it"
        );
        let created = ChangeBatch::new(
            vec![Fixture::created(
                &fixture.root().join("entry/src/main/ets/new.ets"),
            )],
            false,
            false,
        );
        assert_eq!(
            workspace.classify(&created),
            Invalidation::RebuildProject,
            "a module-scope change is still a project rebuild"
        );

        fs::write(&selection, "toolchain = 'second'\n").unwrap();
        let mut next = fixture.config();
        next.selection_files = vec![selection.clone()];
        let replacement = CheckWorkspace::open(next, CancelToken::new()).unwrap();
        assert_ne!(
            workspace.config().environment.selection,
            replacement.config().environment.selection,
            "the selection content generation follows the file bytes"
        );
        assert!(
            !workspace.accepts(replacement.config()),
            "a new selection content identity cannot reuse the old host"
        );
    }

    #[test]
    fn a_missing_selection_file_is_still_part_of_the_identity() {
        let fixture = Fixture::new();
        let selection = fixture.root().join(".hapx/config.local.toml");
        let mut config = fixture.config();
        config.selection_files = vec![selection.clone()];
        let absent = CheckWorkspace::open(config.clone(), CancelToken::new()).unwrap();

        fs::create_dir_all(selection.parent().unwrap()).unwrap();
        fs::write(&selection, "toolchain = 'linked'\n").unwrap();
        let present = CheckWorkspace::open(config, CancelToken::new()).unwrap();

        assert_ne!(
            absent.config().environment.selection,
            present.config().environment.selection,
            "creating a selection file is a content change, not the same absence"
        );
        assert!(!absent.accepts(present.config()));
    }

    #[test]
    fn overflow_and_underspecified_batches_rebuild_the_project() {
        let fixture = Fixture::new();
        let workspace = fixture.workspace();
        let index = Fixture::changed(&fixture.index_path());

        assert_eq!(
            workspace.classify(&ChangeBatch::new(vec![index.clone()], true, false)),
            Invalidation::RebuildProject,
            "an overflowed batch proves nothing about the paths it dropped"
        );
        assert_eq!(
            workspace.classify(&ChangeBatch::new(vec![index.clone()], false, true)),
            Invalidation::RebuildProject,
            "a rescan request describes more than the paths it names"
        );
        assert_eq!(
            workspace.classify(&ChangeBatch::new(Vec::new(), false, false)),
            Invalidation::RebuildProject,
            "an empty batch proves nothing about the source set"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_batch_read_makes_the_round_incomplete() {
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        assert!(workspace.run().report.is_complete());

        let index = fixture.index_path();
        let mut permissions = fs::metadata(&index).unwrap().permissions();
        let original = permissions.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o000);
        fs::set_permissions(&index, permissions).unwrap();

        let batch = ChangeBatch::new(vec![Fixture::changed(&index)], false, false);
        let round = workspace.run_changes(&batch);
        fs::set_permissions(&index, original).unwrap();

        assert!(
            round.report.failures() > 0,
            "the batch's failed read is this round's fact"
        );
        assert!(
            !round.report.is_complete(),
            "a round that could not read an input cannot claim completeness"
        );

        // The next event republishes the file: the recovery round is complete
        // and equals a fresh session again.
        let round = workspace.run_changes(&ChangeBatch::new(
            vec![Fixture::changed(&index)],
            false,
            false,
        ));
        assert!(round.report.is_complete());
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_cancelled_batch_is_not_read() {
        let fixture = Fixture::new();
        let cancel = CancelToken::new();
        let mut workspace = CheckWorkspace::open(fixture.config(), cancel.clone()).unwrap();
        workspace.run();
        cancel.cancel();

        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&batch);

        assert!(
            round.applied.is_none(),
            "a cancelled round publishes nothing"
        );
        assert!(
            round.report.cancelled(),
            "the report states the cancellation"
        );
        assert!(!round.report.is_complete());
        assert_eq!(round.batch_provider_reads(), 0);
    }
    #[test]
    fn an_incremental_round_reads_one_file_regardless_of_project_size() {
        let fixture = Fixture::new();
        let pages = fixture.root().join("entry/src/main/ets/pages");
        // A project big enough that a full enumeration is visibly different
        // work from one batch: 200 files, each importing the edited module.
        for index in 0..200 {
            fs::write(
                pages.join(format!("Page{index}.ets")),
                "import { value } from './Index';\nexport const page = value;\n",
            )
            .unwrap();
        }
        let mut workspace = fixture.workspace();
        let first = workspace.run();
        assert_eq!(first.report.targets(), 202);
        assert_eq!(first.report.checked(), 202);
        let enumeration_reads = workspace
            .session()
            .load_report()
            .expect("the first round loaded the project")
            .provider_reads();
        assert!(
            enumeration_reads >= 202,
            "the enumeration reads every source: {enumeration_reads}"
        );

        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&batch);
        assert_eq!(round.report.targets(), 202);
        assert_eq!(round.report.checked(), 202);
        assert!(
            round.batch_provider_reads() < 10,
            "one changed file costs a bounded number of reads ({}) against the \
             enumeration's {enumeration_reads}, whatever the project size",
            round.batch_provider_reads()
        );
        assert_matches_oracle(&round, &fixture);
    }
    #[test]
    fn a_changed_source_the_enumeration_never_saw_rebuilds_the_project() {
        // The coalescing contract: a create followed by a write inside the watch
        // debounce arrives as one `Changed` event. Treating it as an ordinary
        // edit would leave the new target outside the round's set and report a
        // clean answer over a project the enumeration no longer describes.
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 2);

        let added = fixture.root().join("entry/src/main/ets/pages/Added.ets");
        fs::write(&added, "export const broken = ;\n").unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&added)], false, false);
        assert_eq!(
            workspace.classify(&batch),
            Invalidation::RebuildProject,
            "a changed file the enumeration never counted is not an incremental edit"
        );

        let round = workspace.run_changes(&batch);
        assert_eq!(round.report.targets(), 3, "the new target joins the round");
        assert_eq!(round.report.checked(), 3);
        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Added.ets")),
            "the new file's syntax error is reported: {:?}",
            round.report.diagnostics()
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[cfg(unix)]
    #[test]
    fn a_recovered_unreadable_target_is_complete_again() {
        let fixture = Fixture::new();
        let index = fixture.index_path();
        let mut permissions = fs::metadata(&index).unwrap().permissions();
        let original = permissions.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o000);
        fs::set_permissions(&index, permissions).unwrap();

        let mut workspace = fixture.workspace();
        let first = workspace.run();
        assert!(
            first.report.failures() > 0 && !first.report.is_complete(),
            "the enumeration could not read the target"
        );

        fs::set_permissions(&index, original).unwrap();
        fixture.write_index("export const value: number = 1;\nexport const extra = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&index)], false, false);
        assert_eq!(
            workspace.classify(&batch),
            Invalidation::RebuildProject,
            "a failed enumeration cannot lend its facts to an incremental round"
        );
        let round = workspace.run_changes(&batch);

        assert_eq!(round.report.failures(), 0, "the repaired input is readable");
        assert!(
            round.report.is_complete(),
            "a recovered input is complete again, not incomplete for the rest of the watch"
        );
        assert_eq!(round.report.checked(), 2);
        assert_matches_oracle(&round, &fixture);

        // The refreshed enumeration is clean, so the next ordinary edit is
        // incremental again rather than paying for a reload forever.
        fs::write(fixture.index_path(), "export const value: number = 1;\n").unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);
        assert_eq!(round.batch_provider_reads(), 4);
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn an_unset_sdk_root_is_not_an_environment_change() {
        // A missing SDK is reported with an empty session root. `Path::starts_with`
        // treats every path as below the empty prefix, so an empty root must be
        // skipped or the incremental path silently disappears on SDK-less runs.
        let fixture = Fixture::new();
        let mut config = fixture.config();
        config.sdk_root = PathBuf::new();
        let mut workspace = CheckWorkspace::open(config, CancelToken::new()).unwrap();
        workspace.run();

        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);

        let added = fixture.root().join("entry/src/main/ets/pages/Added.ets");
        let batch = ChangeBatch::new(vec![Fixture::created(&added)], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::RebuildProject);
    }

    #[test]
    fn run_changes_refuses_a_batch_the_classification_did_not_approve() {
        // The entry is public API, so it repeats the proof instead of trusting the
        // caller's classification.
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 2);

        let added = fixture.root().join("entry/src/main/ets/pages/Added.ets");
        fs::write(&added, "export const added = 1;\n").unwrap();
        let batch = ChangeBatch::new(vec![Fixture::created(&added)], false, false);
        let round = workspace.run_changes(&batch);

        assert_eq!(
            round.report.targets(),
            3,
            "a creation handed to the incremental entry re-enumerates"
        );
        assert_matches_oracle(&round, &fixture);
    }
    #[cfg(unix)]
    #[test]
    fn a_known_unreadable_input_is_not_forgotten_by_the_next_round() {
        // A failed batch read is a fact about an input, not about one round: until
        // a full load proves the path readable again, an edit to a *different*
        // file cannot turn the project clean.
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 2);

        let index = fixture.index_path();
        let mut permissions = fs::metadata(&index).unwrap().permissions();
        let original = permissions.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o000);
        fs::set_permissions(&index, permissions).unwrap();

        let batch = ChangeBatch::new(vec![Fixture::changed(&index)], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);
        assert_eq!(round.invalidation, Invalidation::ApplyChanges);
        assert_eq!(round.report.failures(), 1);
        assert_eq!(
            round.report.unreadable(),
            ["entry/src/main/ets/pages/Index.ets"],
            "the failed target is unreadable, not checked from its older text"
        );
        assert_eq!(round.report.checked(), 1);
        assert_matches_oracle(&round, &fixture);

        // The failure outlives the round: editing another file must not publish
        // into a table the session knows is missing an input.
        fs::write(
            fixture.consumer_path(),
            "import { value } from './Index';\nexport const used: number = value + 1;\n",
        )
        .unwrap();
        let batch = ChangeBatch::new(
            vec![Fixture::changed(&fixture.consumer_path())],
            false,
            false,
        );
        assert_eq!(
            workspace.classify(&batch),
            Invalidation::RebuildProject,
            "a known unreadable input disqualifies the incremental level"
        );
        let round = workspace.run_changes(&batch);
        assert_eq!(round.invalidation, Invalidation::RebuildProject);
        assert!(
            !round.report.is_complete(),
            "the watch does not forget an unreadable input"
        );
        assert_eq!(round.report.failures(), 1);
        assert_eq!(
            round.report.unreadable(),
            ["entry/src/main/ets/pages/Index.ets"]
        );
        assert_eq!(round.report.checked(), 1);
        assert_matches_oracle(&round, &fixture);

        // The recovery round proves the path readable again; the next ordinary
        // edit is incremental once more.
        fs::set_permissions(&index, original).unwrap();
        fixture.write_index("export const value: number = 1;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&index)], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::RebuildProject);
        let round = workspace.run_changes(&batch);
        assert!(round.report.is_complete());
        assert_eq!(round.report.checked(), 2);
        assert_matches_oracle(&round, &fixture);

        fs::write(fixture.index_path(), "export const value: number = 2;\n").unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        assert_eq!(
            workspace.run_changes(&batch).invalidation,
            Invalidation::ApplyChanges
        );
    }

    #[test]
    fn a_body_edit_carries_the_targets_its_relation_cannot_reach() {
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 3);

        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&batch);

        assert_eq!(workspace.session().reused_targets(), 1);
        assert_eq!(
            round.report.checked(),
            3,
            "a carried answer is still a checked target"
        );
        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Index.ets")),
            "the edited body's error is reported"
        );
        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .all(|diagnostic| !diagnostic.path.ends_with("Notes.ets")),
            "the carried target keeps its own (clean) answer"
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_body_edit_in_a_dependency_recomputes_its_importers() {
        // The proof's unit is the import relation, not the shape of the edit: a
        // dependency's body can move an inferred type its importer reads, so
        // the importer is diagnosed again even when the change looks local.
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        workspace.run();

        fixture.write_index("export const value: number = 2;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&batch);

        assert_eq!(
            workspace.session().reused_targets(),
            1,
            "the independent target is carried; the importer is not"
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_surface_change_recomputes_its_importers_and_carries_the_rest() {
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        assert!(
            workspace.run().report.diagnostics().is_empty(),
            "the fixture is clean before the edit"
        );

        // The edited file stays valid; only the name its caller imports moves.
        fixture.write_index("export const renamed: number = 1;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&batch);

        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Consumer.ets")),
            "the unchanged caller reports the moved export: {:?}",
            round.report.diagnostics()
        );
        assert_eq!(workspace.session().reused_targets(), 1);
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_reexport_chain_reaches_the_carried_importer() {
        // `Consumer` imports `Index`, and `Index` re-exports `Base` — an edge a
        // clause-binding list of *imports* does not show. Editing `Base` must
        // reach `Consumer` through the re-export edge; carrying it would miss
        // the moved export, and the oracle comparison is the witness.
        let fixture = Fixture::new();
        let root = fixture.root();
        let base = root.join("entry/src/main/ets/pages/Base.ets");
        fs::write(&base, "export const base: number = 1;\n").unwrap();
        fs::write(Fixture::index(&root), "export { base } from './Base';\n").unwrap();
        fs::write(
            Fixture::consumer(&root),
            "import { base } from './Index';\nexport const used: number = base;\n",
        )
        .unwrap();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        assert!(
            workspace.run().report.diagnostics().is_empty(),
            "the re-export resolves before the edit: {:?}",
            workspace.run().report.diagnostics()
        );

        fs::write(&base, "export const renamed: number = 1;\n").unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&base)], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);

        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Index.ets")),
            "the re-exporting file reports the moved name: {:?}",
            round.report.diagnostics()
        );
        assert_eq!(
            workspace.session().reused_targets(),
            1,
            "the re-export edge is followed: Base reaches Index, and Index reaches Consumer"
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn an_unchanged_write_carries_every_target() {
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        workspace.run();

        // The same bytes again: the store keeps the input's content revision.
        fixture.write_index("export const value: number = 1;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);

        assert_eq!(
            workspace.session().reused_targets(),
            3,
            "a write that changed nothing carries every answer"
        );
        assert_eq!(round.report.checked(), 3);
        assert!(
            round.batch_provider_reads() > 0,
            "the batch still read the path it was told about"
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_rewired_import_is_a_dependency_for_the_next_round() {
        // The proof is patched, not rebuilt, after a round the shape did not
        // move: the moved rule's own entry has to be rewritten, or the next
        // round carries a target whose import relation this round's edit
        // changed. `Other.ets` and `Base.ets` are both published from the start,
        // so rewiring `Index.ets` stays an `apply-changes` round.
        let fixture = Fixture::new();
        let root = fixture.root();
        let base = root.join("entry/src/main/ets/pages/Base.ets");
        let other = root.join("entry/src/main/ets/pages/Other.ets");
        fs::write(&base, "export const base: number = 1;\n").unwrap();
        fs::write(&other, "export const other: number = 2;\n").unwrap();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        assert!(workspace.run().report.diagnostics().is_empty());

        // Round one moves `Index.ets` from `Base` to `Other`.
        fs::write(
            Fixture::index(&root),
            "import { other } from './Other';\nexport const value: number = other;\n",
        )
        .unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&Fixture::index(&root))], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);
        assert_matches_oracle(&round, &fixture);

        // Round two edits the *new* dependency: `Index.ets` must be
        // re-diagnosed, so the patched relation has to name it.
        fs::write(&other, "export const renamed: number = 2;\n").unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&other)], false, false);
        let round = workspace.run_changes(&batch);
        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Index.ets")),
            "the rewired importer reports the moved export: {:?}",
            round.report.diagnostics()
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_project_wide_declaration_change_carries_nothing() {
        let fixture = Fixture::new();
        let notes = fixture.root().join("entry/src/main/ets/pages/Notes.ets");
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        workspace.run();

        // No import edge reaches `Notes.ets`, but its text joins the
        // project-wide augmentation fact: `declare global` can add a member to a
        // built-in interface, which the type stage of every target that accuses
        // a primitive member reads.
        fs::write(
            &notes,
            "export const note: string = 'notes';\ndeclare global { interface String { tag(): string; } }\n",
        )
        .unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&notes)], false, false);
        let round = workspace.run_changes(&batch);

        assert_eq!(
            workspace.session().reused_targets(),
            0,
            "a moved input of the project-wide fact carries nothing"
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_created_target_carries_nothing_and_the_next_edit_carries_again() {
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 3);

        let added = fixture.root().join("entry/src/main/ets/pages/Added.ets");
        fs::write(&added, "export const added = 1;\n").unwrap();
        let round = workspace.run_project(&ChangeBatch::new(
            vec![Fixture::created(&added)],
            false,
            false,
        ));
        assert_eq!(round.report.targets(), 4);
        assert_eq!(
            workspace.session().reused_targets(),
            0,
            "a rebuild diagnoses every target"
        );
        assert_matches_oracle(&round, &fixture);

        // The rebuild's own answers are the proof the next round carries from.
        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&batch);
        assert_eq!(
            workspace.session().reused_targets(),
            2,
            "Notes and Added cannot read Index"
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_batch_read_carries_nothing() {
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let mut workspace = fixture.workspace();
        assert!(workspace.run().report.is_complete());

        let index = fixture.index_path();
        let mut permissions = fs::metadata(&index).unwrap().permissions();
        let original = permissions.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o000);
        fs::set_permissions(&index, permissions).unwrap();

        let batch = ChangeBatch::new(vec![Fixture::changed(&index)], false, false);
        let round = workspace.run_changes(&batch);
        assert_eq!(
            workspace.session().reused_targets(),
            0,
            "a round that could not read an input carries no answer, not even one from a target the failure did not name"
        );
        assert!(round.report.failures() > 0);
        assert!(!round.report.is_complete());
        // Same disk state, same question: the oracle is taken while the input
        // is still unreadable, so both sessions report the same failure.
        assert_matches_oracle(&round, &fixture);
        fs::set_permissions(&index, original).unwrap();
    }

    #[test]
    fn a_cancelled_round_carries_nothing() {
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let cancel = CancelToken::new();
        let mut workspace = CheckWorkspace::open(fixture.config(), cancel.clone()).unwrap();
        workspace.run();
        cancel.cancel();

        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&batch);

        assert_eq!(
            workspace.session().reused_targets(),
            0,
            "a cancelled round claims no answer it did not produce"
        );
        assert_eq!(round.report.checked(), 0);
        assert!(round.report.cancelled());
        assert!(
            round.applied.is_none(),
            "a cancelled round publishes nothing"
        );
    }

    #[test]
    fn a_cancellation_after_publication_reports_cancelled_and_carries_nothing() {
        // The host's publish step is not cancellable: a token set inside it is
        // observed at the report boundary. The round that applied a batch and
        // then saw the stop must still claim nothing it did not diagnose.
        let fixture = Fixture::new();
        write_independent_target(&fixture);
        let cancel = CancelToken::new();
        let mut workspace = CheckWorkspace::open(fixture.config(), cancel.clone()).unwrap();
        assert!(workspace.run().report.is_complete());

        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let applied = workspace
            .session
            .apply_changes(&[Fixture::changed(&fixture.index_path())]);
        assert!(applied.complete, "the publication itself succeeded");
        cancel.cancel();

        let report = workspace.session.run_prepared(Some(&applied));
        assert!(report.cancelled(), "the stop is answered, not swallowed");
        assert!(!report.is_complete());
        assert_eq!(
            workspace.session.reused_targets(),
            0,
            "a round stopped after publishing carries no answer"
        );
        assert!(
            report.checked() < report.targets(),
            "the targets the stop reached are not claimed as checked"
        );
    }

    #[test]
    fn a_round_carries_every_target_outside_the_changed_files_relation() {
        let fixture = Fixture::new();
        let pages = fixture.root().join("entry/src/main/ets/pages");
        // A project big enough that a full round is visibly different work from
        // one changed file: 200 targets that nothing imports.
        for index in 0..200 {
            fs::write(
                pages.join(format!("Page{index}.ets")),
                format!("export const page{index}: number = {index};\n"),
            )
            .unwrap();
        }
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 202);

        let edited = pages.join("Page7.ets");
        fs::write(
            &edited,
            "export const page7: number = 7;\nexport const broken = ;\n",
        )
        .unwrap();
        let batch = ChangeBatch::new(vec![Fixture::changed(&edited)], false, false);
        let round = workspace.run_changes(&batch);

        assert_eq!(workspace.session().reused_targets(), 201);
        assert_eq!(round.report.targets(), 202);
        assert_eq!(round.report.checked(), 202);
        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .all(|diagnostic| diagnostic.path.ends_with("Page7.ets")),
            "only the edited target reports work"
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn a_torn_publication_reports_incomplete_and_recovers_on_the_next_round() {
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        assert!(workspace.run().report.is_complete());

        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);

        // The host's own injected torn commit: the publication step mutates and
        // then unwinds before its commit is recorded, leaving the host with
        // state it must not publish.
        workspace.session.inject_publication_failure();
        let round = workspace.run_changes(&batch);

        assert_eq!(
            round.invalidation,
            Invalidation::RestartHost,
            "the round reports the host was restarted, not a cheap round"
        );
        assert!(
            round.applied.is_none(),
            "nothing was published that the round can vouch for"
        );
        assert!(
            !round.report.is_complete(),
            "a torn publication is an internal failure, never a clean report"
        );
        assert_eq!(round.report.checked(), 0, "nothing was examined");
        assert!(
            round.report.diagnostics().is_empty(),
            "the previous snapshot's diagnostics are not presented as this round's: {:?}",
            round.report.diagnostics()
        );
        assert!(
            round
                .report
                .internal_failure()
                .is_some_and(|reason| reason.contains("did not commit")),
            "the report names the failed publication: {:?}",
            round.report.internal_failure()
        );
        assert!(
            workspace.session().load_report().is_none(),
            "the discarded host was replaced by a fresh one, so the next round can recover"
        );

        // The next healthy event is a full load over the rebuilt host: it sees
        // the edit the torn round never applied and equals a fresh session.
        let recovery =
            ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        let round = workspace.run_changes(&recovery);
        assert_eq!(round.invalidation, Invalidation::RebuildProject);
        assert!(
            round.report.is_complete(),
            "the recovery round is complete: {:?}",
            round.report.internal_failure()
        );
        assert_eq!(round.report.targets(), 2);
        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Index.ets")),
            "the recovery round reads the disk state the torn round left: {:?}",
            round.report.diagnostics()
        );
        assert_matches_oracle(&round, &fixture);
    }

    #[test]
    fn an_overflowed_batch_recovers_through_a_project_rebuild() {
        let fixture = Fixture::new();
        let mut workspace = fixture.workspace();
        assert_eq!(workspace.run().report.targets(), 2);

        // The batch names only one path: the other edit is known only as
        // "something was dropped", so only a rescan can see it.
        fixture.write_index("export const value: number = 1;\nexport const broken = ;\n");
        let overflowed = ChangeBatch::new(
            vec![Fixture::changed(&fixture.consumer_path())],
            true,
            false,
        );
        assert_eq!(
            workspace.classify(&overflowed),
            Invalidation::RebuildProject
        );
        let round = workspace.run_changes(&overflowed);

        assert_eq!(round.invalidation, Invalidation::RebuildProject);
        assert_eq!(round.report.targets(), 2);
        assert!(
            round
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path.ends_with("Index.ets")),
            "the rescan reports the edit whose event was dropped: {:?}",
            round.report.diagnostics()
        );
        assert_matches_oracle(&round, &fixture);

        // The rebuilt enumeration is clean, so the next ordinary edit is
        // incremental again and still equals a fresh session.
        fixture.write_index("export const value: number = 2;\n");
        let batch = ChangeBatch::new(vec![Fixture::changed(&fixture.index_path())], false, false);
        assert_eq!(workspace.classify(&batch), Invalidation::ApplyChanges);
        let round = workspace.run_changes(&batch);
        assert_eq!(round.invalidation, Invalidation::ApplyChanges);
        assert_matches_oracle(&round, &fixture);
    }

    /// The committed benchmark corpus is not an empty SDK: construction indexes
    /// a versioned package and parses ambient declaration files, so the
    /// benchmark's cold cell measures real SDK work.
    #[test]
    fn the_bench_corpus_carries_an_sdk_that_construction_scans_and_parses() {
        let corpus = CheckWatchCorpus::new();
        let mut workspace = CheckWorkspace::open(corpus_config(&corpus), CancelToken::new())
            .expect("the corpus opens");

        let sdk = workspace.session().sdk_model();
        assert!(
            sdk.is_available(),
            "the corpus SDK indexes at least one package"
        );
        assert!(
            sdk.packages().contains(&"@ohos.fixture"),
            "the imported package is indexed: {:?}",
            sdk.packages()
        );
        assert_eq!(
            sdk.compile_sdk_level(),
            Some(SDK_API_VERSION),
            "sdk-pkg.json supplies the API level"
        );
        assert!(
            !sdk.declaration_roots().is_empty(),
            "the SDK's declaration root was discovered"
        );

        let work = workspace.sdk_work();
        assert_eq!(work.scans, 1, "one host construction is one SDK scan");
        assert!(work.packages > 0, "the scan indexed packages: {work:?}");
        assert!(
            work.declaration_files >= 3,
            "the model indexes the package and both ambient declarations: {work:?}"
        );
        assert!(
            work.ambient_parsed >= 2,
            "the construction parsed the ambient declaration files: {work:?}"
        );
        assert!(
            work.ambient_names >= 2,
            "the ambient parse indexed both names: {work:?}"
        );

        let round = workspace.run();
        assert!(round.report.is_complete(), "the corpus round is complete");
        assert_eq!(round.report.targets(), corpus.targets());
    }

    /// An incremental round publishes into the SDK model the first round built;
    /// it does not scan the SDK again and does not re-parse its declarations.
    #[test]
    fn incremental_rounds_do_not_rescan_or_reparse_the_sdk() {
        let corpus = CheckWatchCorpus::new();
        let mut workspace = CheckWorkspace::open(corpus_config(&corpus), CancelToken::new())
            .expect("the corpus opens");
        assert!(workspace.run().report.is_complete());
        let cold = workspace.sdk_work();

        for round in 0..10 {
            corpus.write_index(if round % 2 == 0 {
                BROKEN_BODY
            } else {
                CLEAN_BODY
            });
            let batch = ChangeBatch::new(
                vec![WatchedChange::new(
                    corpus.index(),
                    WatchedChangeKind::Changed,
                )],
                false,
                false,
            );
            assert_eq!(
                workspace.classify(&batch),
                Invalidation::ApplyChanges,
                "round {round} is an ordinary source edit"
            );
            let before = workspace.sdk_work();
            let outcome = workspace.run_changes(&batch);
            let after = workspace.sdk_work();
            assert_eq!(
                after.scans, before.scans,
                "round {round} must not scan the SDK again: {after:?}"
            );
            assert_eq!(
                after.ambient_parsed, before.ambient_parsed,
                "round {round} must not re-parse the SDK declarations: {after:?}"
            );
            assert_eq!(after.declaration_files, before.declaration_files);
            assert_eq!(after.packages, cold.packages);
            assert_eq!(outcome.report.targets(), corpus.targets());
            assert!(outcome.report.is_complete());
        }
    }

    /// A manifest round rediscovery must keep the workspace's explicit
    /// grammar override; otherwise `hapx check --watch --lang ets-static`
    /// would silently fall back to ArkTS 1.1 after any build-profile edit.
    #[test]
    fn a_manifest_round_keeps_the_workspace_language_mode_override() {
        let corpus = CheckWatchCorpus::new();
        let mut config = corpus_config(&corpus);
        config.language_mode = Some(crate::syntax::LanguageMode::EtsStatic);
        let mut workspace =
            CheckWorkspace::open(config, CancelToken::new()).expect("the corpus opens");
        let page = corpus.index();
        assert_eq!(
            workspace
                .session()
                .snapshot()
                .parse_config_for_path(&page)
                .expect("the edited target has a parse config")
                .language_mode,
            crate::syntax::LanguageMode::EtsStatic,
            "the explicit workspace mode starts selected"
        );

        let profile = corpus.root().join("build-profile.json5");
        fs::write(
            &profile,
            r#"{
                app: {
                    products: [{ name: 'default' }, { name: 'variant' }],
                    buildModeSet: [{ name: 'debug' }],
                },
                modules: [{ name: 'entry', srcPath: './entry' }],
            }"#,
        )
        .expect("rewrite the build profile");
        let batch = ChangeBatch::new(
            vec![WatchedChange::new(profile, WatchedChangeKind::Changed)],
            false,
            false,
        );
        let round = workspace.run_changes(&batch);
        assert!(
            round.report.is_complete(),
            "the manifest round enumerates the corpus: {round:?}"
        );
        assert_eq!(
            workspace
                .session()
                .snapshot()
                .parse_config_for_path(&page)
                .expect("the edited target has a parse config")
                .language_mode,
            crate::syntax::LanguageMode::EtsStatic,
            "a manifest round must not drop the workspace's explicit mode"
        );
    }

    /// A same-path SDK content change is an environment event: the old
    /// workspace refuses the round and the rebuilt workspace scans the new
    /// content; identical bytes are the same identity and need no rebuild.
    #[test]
    fn an_sdk_content_change_escalates_and_only_the_rebuilt_workspace_rescans() {
        let corpus = CheckWatchCorpus::new();
        let mut first = CheckWorkspace::open(corpus_config(&corpus), CancelToken::new())
            .expect("the corpus opens");
        assert!(first.run().report.is_complete());
        let first_work = first.sdk_work();
        let first_generation = first.config().environment.sdk.clone();
        assert!(
            first_generation.starts_with("sdk-content:"),
            "construction records the SDK content generation: {first_generation}"
        );

        // Rewriting identical bytes is not an environment change: the digest is
        // content-based, not mtime- or path-based.
        corpus.write_sdk_declaration(SDK_DECLARATION);
        let unchanged = CheckWorkspace::open(corpus_config(&corpus), CancelToken::new())
            .expect("the corpus reopens");
        assert_eq!(
            unchanged.config().environment.sdk,
            first_generation,
            "the same bytes are the same environment identity"
        );
        assert!(
            first.accepts(unchanged.config()),
            "an unchanged SDK keeps the held workspace acceptable"
        );
        drop(unchanged);

        // A different declaration adds one ambient name, so a rebuilt model can
        // be told from the old one by its parsed content, not only by a counter.
        corpus.write_ambient_component(
            "declare interface FixtureComponent {\n  value: number;\n}\n\
             declare interface FixtureComponentChanged {\n  value: number;\n}\n",
        );
        let batch = ChangeBatch::new(
            vec![WatchedChange::new(
                corpus.ambient_component_file(),
                WatchedChangeKind::Changed,
            )],
            false,
            false,
        );
        assert_eq!(
            first.classify(&batch),
            Invalidation::RebuildEnvironment,
            "an event below the selected SDK root is an environment change"
        );
        assert_eq!(
            first.sdk_work().scans,
            first_work.scans,
            "classification itself must not scan the SDK"
        );
        assert_eq!(
            first.sdk_work().ambient_parsed,
            first_work.ambient_parsed,
            "classification itself must not re-parse declarations"
        );

        let mut rebuilt = CheckWorkspace::open(corpus_config(&corpus), CancelToken::new())
            .expect("the corpus reopens");
        assert_eq!(
            rebuilt.sdk_work().scans,
            1,
            "the replacement workspace performs exactly one new SDK scan"
        );
        assert!(
            rebuilt.sdk_work().ambient_parsed >= 2,
            "the rebuilt host parses the current declaration files: {:?}",
            rebuilt.sdk_work()
        );
        assert!(
            rebuilt.sdk_work().ambient_names > first_work.ambient_names,
            "the rebuilt model indexes the declaration the change added: {:?} vs {:?}",
            rebuilt.sdk_work(),
            first_work
        );
        assert_ne!(
            rebuilt.config().environment.sdk,
            first_generation,
            "different declaration bytes are a different environment identity"
        );
        assert!(
            !rebuilt.accepts(first.config()),
            "the rebuilt workspace must not accept the old identity"
        );
        assert!(rebuilt.accepts(rebuilt.config()));

        let round = rebuilt.run();
        assert!(round.report.is_complete(), "the rebuilt round is complete");
        assert_eq!(round.report.targets(), corpus.targets());
    }
}
