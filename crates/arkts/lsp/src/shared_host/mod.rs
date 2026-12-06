//! The shared host's engineering base view and per-connection overlay (issue
//!
//! This module is the protocol-independent half of the user-global `lsp-host`.
//! It splits the state the native workspace host keeps in one
//! connection into the two owners a shared host needs:
//!
//! * [`BaseStore`] — the **project base view**. One immutable, identity-keyed
//!   [`ProjectBase`] per canonical project/configuration: discovery, toolchain
//!   selection, project model, SDK model and the frozen disk-only snapshot a
//!   load published. Every connection whose workspace resolves that identity
//!   shares the same [`Arc`]; overlapping roots and repeated `initialize`s do
//!   not load or parse the project again.
//! * [`ClientSession`] — the **connection overlay**. Workspace roots,
//!   capabilities, document versions, unsaved text and the query snapshots
//!   derived from a shared base plus this connection's documents. An edit
//!   publishes a new snapshot for this connection only.
//!
//! [`SharedWorkspaceHost`] is the one owner of both. It resolves a connection's
//! `workspaceFolders` through the shared discovery contract, attaches the bases
//! they resolve, publishes a shared disk observation on `didSave` and
//! `workspace/didChangeWatchedFiles`, and releases bases no connection pins
//! when a session closes.
//!
//! # The generation rules
//!
//! * A base is immutable and carries the host generation it was published at.
//!   Reloading publishes a new generation; the old [`Arc`] and every snapshot
//!   derived from it stay frozen.
//! * A connection's overlay has its own revision, moved by every open, change
//!   or close. A query snapshot is cached per (session revision, base
//!   generation), so an edit rebuilds only that connection's view.
//! * `didClose` removes the overlay entry: the connection answers from the
//!   base's disk generation again. `didSave` first records the saved version,
//!   then triggers one **shared** disk observation — the file's new text
//!   becomes the base's fact for every connection, while a connection that
//!   still has the buffer open keeps its own text on top.
//!
//! # Non-goals
//!
//! This module does not route LSP requests, order messages or own a
//! per-connection request pool: that dispatch layer is and calls
//! [`SharedWorkspaceHost::snapshot_for`] for its semantic answers. It also does
//! not share parsed semantics across worktrees with different paths — that is
//! A connection that advertises no workspace root, or whose
//! document lies outside every resolved project, stays **detached** and says so
//! instead of borrowing another connection's base.

mod base;
mod budget;
mod identity;
mod session;

pub use base::{
    BaseAttachment, BaseBudget, BaseBudgetKind, BaseChange, BaseError, BaseObservation,
    BaseReplacement, BaseStatus, BaseStore, HostAnalysisCacheStats, ObservationReport, ProjectBase,
};
pub use budget::{
    BudgetRefusal, HostBudget, HostBudgetKind, OverlayBudgetStats, SnapshotLease, SnapshotLedger,
    SnapshotStats,
};
pub use identity::{ProjectContextIdentity, ProjectProbeKey};
pub use session::{
    ClientSession, DocumentScope, EditPosition, NO_WORKSPACE, OverlayDocument, OverlayError,
    SessionCapabilities, SessionEdit, SessionStatus, ViewStamp,
};

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    analysis::host::WatchedChange,
    base_db::{FsLoaderIo, LoaderIo},
    config::{DiscoveryConfig, ServerConfig},
    project::scope::{
        ProjectScope, ScopeError, WorkspaceSource, normalize_roots, resolve_file_project,
        resolve_workspace_scope,
    },
};

/// Why the host refused a session operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// No open session has that id.
    UnknownSession(u64),
    /// Discovery could not resolve the advertised roots.
    Discovery(String),
    /// A project base could not be provided.
    Base(BaseError),
    /// An overlay operation was refused.
    Overlay(OverlayError),
    /// A host-wide budget refused the operation.
    Budget(BudgetRefusal),
    /// An explicit unload/resume named a root this connection never leased.
    UnknownProject(PathBuf),
    /// A resume named a root this connection did not unload.
    NotPaused(PathBuf),
}

impl HostError {
    pub fn message(&self) -> String {
        match self {
            HostError::UnknownSession(id) => format!("no open session {id}"),
            HostError::Discovery(reason) => format!("workspace discovery failed: {reason}"),
            HostError::Base(error) => error.message(),
            HostError::Overlay(error) => error.message(),
            HostError::Budget(refusal) => refusal.message(),
            HostError::UnknownProject(root) => format!(
                "this connection does not lease a project containing {}; pass a project root or \
                 a file/workspace folder inside an attached project",
                root.display()
            ),
            HostError::NotPaused(root) => format!(
                "no unloaded project contains {}; `arkts.reloadProject` only resumes a project \
                 this connection unloaded",
                root.display()
            ),
        }
    }
}

impl From<BaseError> for HostError {
    fn from(error: BaseError) -> HostError {
        HostError::Base(error)
    }
}

impl From<BudgetRefusal> for HostError {
    fn from(refusal: BudgetRefusal) -> HostError {
        HostError::Budget(refusal)
    }
}

impl From<OverlayError> for HostError {
    fn from(error: OverlayError) -> HostError {
        HostError::Overlay(error)
    }
}

/// What one workspace resolution attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceOutcome {
    /// The normalized roots the search ran over.
    pub roots: Vec<PathBuf>,
    /// The bases the connection now holds, in project order.
    pub attached: Vec<ProjectContextIdentity>,
    /// Roots whose project could not be loaded. One failing project does not
    /// withdraw the others.
    pub errors: Vec<(PathBuf, BaseError)>,
    /// The actionable degradation statement when the connection serves no
    /// project.
    pub degraded: Option<String>,
}

impl WorkspaceOutcome {
    pub fn is_detached(&self) -> bool {
        self.attached.is_empty()
    }
}

/// What one `didSave` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveOutcome {
    /// The version the client saved.
    pub version: i32,
    /// The shared disk observation the save triggered.
    pub observation: ObservationReport,
}

/// What closing a session released.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionRelease {
    /// Bases the host dropped because no remaining connection pinned them.
    pub released: Vec<ProjectContextIdentity>,
    /// Context watcher subscriptions that stopped because this session was
    /// the last subscriber.
    pub watchers_released: Vec<ProjectContextIdentity>,
    /// Overlay documents the session closed with.
    pub documents: usize,
}

/// What one explicit project unload released.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnloadOutcome {
    pub root: PathBuf,
    /// Whether this connection had already unloaded the root.
    pub already_unloaded: bool,
    /// The contexts this connection stopped leasing.
    pub released_contexts: Vec<ProjectContextIdentity>,
    /// Watcher subscriptions that stopped because this connection was the
    /// last subscriber.
    pub watchers_released: Vec<ProjectContextIdentity>,
    /// Open documents that stay tracked as detached overlays in this
    /// connection.
    pub detached_documents: usize,
    /// Contexts this connection still leases.
    pub remaining_contexts: usize,
    /// Whether the last subscriber for the root's context is gone, so the
    /// project may still be leased by another connection.
    pub root_still_leased: bool,
}

/// What one explicit project resume attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeOutcome {
    pub root: PathBuf,
    /// The context that now backs the root, when discovery resolved one.
    pub attached: Option<ProjectContextIdentity>,
    /// Contexts this connection leases after the resume.
    pub remaining_contexts: usize,
}

/// What one explicit project reload did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadOutcome {
    pub root: PathBuf,
    /// `true` when the reload also resumed an explicitly unloaded root.
    pub resumed: bool,
    pub observation: ObservationReport,
}

/// One context's watcher subscription state.
///
/// The shared host runs no OS watcher: clients send
/// `workspace/didChangeWatchedFiles`, and this record is the per-context
/// subscription every connection that attaches the context holds. It stops
/// only when the last subscriber releases its view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatcherStatus {
    pub identity: ProjectContextIdentity,
    pub subscribers: usize,
}

/// What a host-wide shutdown released.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostShutdownReport {
    /// Connections the host closed over its life: sessions already released
    /// before the shutdown plus any still open when it began.
    pub sessions: usize,
    /// Bases released over the host's life, including those this shutdown
    /// dropped.
    pub contexts_released: usize,
    /// Context watcher subscriptions stopped with their last subscriber over
    /// the host's life.
    pub watchers_stopped: usize,
    /// Cache-owned payload bytes released by clearing the shared cache.
    pub cache_owned_bytes_released: usize,
    /// Derived snapshots a still-running or abandoned request held.
    pub inflight_snapshots: usize,
    /// Their logical input text bytes (reported separately from cache
    /// ownership; not process RSS).
    pub inflight_snapshot_bytes: usize,
}

/// The whole host's status.
#[derive(Debug, Clone)]
pub struct HostStatus {
    /// The host generation after the last base publication.
    pub generation: u64,
    /// The host-wide budget in force.
    pub host_budget: HostBudget,
    pub budget: BaseBudget,
    /// How many full base loads ran. A shared hit adds none.
    pub loads: u64,
    /// How many observation reloads ran.
    pub reloads: u64,
    /// Probe hits revalidated against fresh SDK/dependency generations.
    pub revalidations: u64,
    /// Revalidations that found the identity stale and reloaded the base.
    pub stale_revalidations: u64,
    /// Project loads refused by the load-concurrency gate.
    pub load_refusals: u64,
    /// Automatic project contexts leased across every connection.
    pub automatic_projects: usize,
    /// Per-context watcher subscriptions.
    pub watchers: Vec<WatcherStatus>,
    /// Derived snapshots a queued or running request currently holds.
    pub inflight_snapshots: usize,
    /// Their logical input text bytes, separate from cache ownership.
    pub inflight_snapshot_bytes: usize,
    /// The host's one disk-input cache counters.
    pub shared_inputs: crate::analysis::shared_inputs::SharedInputStats,
    /// Open-document text across all connections.
    pub private_inputs: OverlayBudgetStats,
    /// The process-owned SDK model holder counters.
    pub shared_sdk: crate::analysis::shared_models::SharedSdkStats,
    /// The process-wide analysis-cache counters.
    pub analysis_caches: HostAnalysisCacheStats,
    /// The one process-wide accounted-cache envelope.
    pub memory_budget: crate::memory_budget::LspMemoryBudget,
    pub bases: Vec<BaseStatus>,
    pub sessions: Vec<SessionStatus>,
}

impl HostStatus {
    /// The session count.
    pub fn sessions(&self) -> usize {
        self.sessions.len()
    }
}

/// The shared host: one base registry and one state per connection.
#[derive(Debug)]
pub struct SharedWorkspaceHost {
    store: BaseStore,
    sessions: BTreeMap<u64, ClientSession>,
    next_session: u64,
    budget: HostBudget,
    snapshots: Arc<SnapshotLedger>,
    private_inputs: budget::OverlayBudget,
    /// Cumulative release evidence: sessions closed, contexts
    /// dropped and per-context watchers stopped since the host was created.
    /// The counters make a shutdown report cover work each connection already
    /// released before the process-wide stop collected what remained.
    sessions_closed: u64,
    contexts_released: u64,
    watcher_stops: u64,
}

impl SharedWorkspaceHost {
    /// A host reading the real filesystem with the default budgets.
    pub fn new() -> SharedWorkspaceHost {
        SharedWorkspaceHost::with_host_budget(HostBudget::default())
    }

    /// A host with an explicit base-registry budget and the default host-wide
    /// budgets.
    pub fn with_budget(budget: BaseBudget) -> SharedWorkspaceHost {
        SharedWorkspaceHost::with_host_budget(HostBudget {
            bases: budget,
            ..HostBudget::default()
        })
    }

    /// A host with an explicit resource envelope.
    pub fn with_host_budget(budget: HostBudget) -> SharedWorkspaceHost {
        SharedWorkspaceHost::with_host_budget_and_loader(budget, Arc::new(FsLoaderIo))
    }

    /// A host with an explicit resource envelope and loader (the
    /// hermetic-test and embedding seam).
    pub fn with_host_budget_and_loader(
        budget: HostBudget,
        loader_io: Arc<dyn LoaderIo>,
    ) -> SharedWorkspaceHost {
        let memory = crate::memory_budget::LspMemoryBudget::balanced(budget.accounted_cache_bytes);
        let store = BaseStore::with_host_budget_and_memory(
            budget.bases,
            budget.cache_bytes,
            budget.accounted_cache_bytes,
            budget.max_concurrent_loads,
            loader_io,
        );
        SharedWorkspaceHost {
            store,
            sessions: BTreeMap::new(),
            next_session: 0,
            budget,
            snapshots: Arc::new(SnapshotLedger::default()),
            private_inputs: budget::OverlayBudget::new(memory.private_inputs_bytes()),
            sessions_closed: 0,
            contexts_released: 0,
            watcher_stops: 0,
        }
    }

    /// A host reading through `loader_io` with a base budget (the pre-
    /// embedding seam).
    pub fn with_loader(budget: BaseBudget, loader_io: Arc<dyn LoaderIo>) -> SharedWorkspaceHost {
        SharedWorkspaceHost::with_host_budget_and_loader(
            HostBudget {
                bases: budget,
                ..HostBudget::default()
            },
            loader_io,
        )
    }

    /// The base registry, for a caller that only reads it.
    pub fn store(&self) -> &BaseStore {
        &self.store
    }

    /// The host-wide resource envelope.
    pub fn budget(&self) -> HostBudget {
        self.budget
    }

    /// The ledger an in-flight request charges its derived snapshot to.
    pub fn snapshot_ledger(&self) -> Arc<SnapshotLedger> {
        Arc::clone(&self.snapshots)
    }

    /// Open a connection.
    ///
    /// The session starts with no workspace; the adapter calls
    /// [`set_workspace`](Self::set_workspace) from `initialize` and
    /// [`attach_file`](Self::attach_file) from a document open.
    ///
    /// A connection past the host's connection budget is refused with the
    /// limit and the recovery; no open connection is evicted to make room.
    pub fn open_session(
        &mut self,
        config: ServerConfig,
        discovery: DiscoveryConfig,
        capabilities: SessionCapabilities,
    ) -> Result<u64, HostError> {
        if self.sessions.len() >= self.budget.max_connections {
            return Err(HostError::Budget(BudgetRefusal::new(
                HostBudgetKind::Connections,
                self.budget.max_connections as u64,
                self.sessions.len() as u64,
                None,
            )));
        }
        let id = self.next_session;
        self.next_session += 1;
        self.sessions
            .insert(id, ClientSession::new(id, config, discovery, capabilities));
        Ok(id)
    }

    /// One open session.
    pub fn session(&self, id: u64) -> Option<&ClientSession> {
        self.sessions.get(&id)
    }

    /// The number of open sessions.
    pub fn sessions(&self) -> usize {
        self.sessions.len()
    }

    /// Resolve `roots` for a connection and attach the bases they discover.
    ///
    /// The roots come from the **client** (`workspaceFolders`, `rootUri`,
    /// `rootPath`, or the explicit project set); the host's own working
    /// directory is never substituted. An empty root list leaves the
    /// connection detached and is reported, not resolved against the host.
    pub fn set_workspace(
        &mut self,
        id: u64,
        roots: &[PathBuf],
        source: WorkspaceSource,
    ) -> Result<WorkspaceOutcome, HostError> {
        let session = self
            .sessions
            .get(&id)
            .ok_or(HostError::UnknownSession(id))?;
        let roots = normalize_roots(roots);
        if roots.is_empty() {
            // An empty workspace is a **detached** connection, not a failed
            // one: the old roots, views and report are retired so the
            // connection cannot keep serving a scope it no longer advertises.
            {
                let session = self.sessions.get_mut(&id).expect("session checked above");
                session.clear_views();
                session.set_report(None);
                session.set_refusals(Vec::new());
            }
            let in_use = self.identities_in_use();
            self.store.retain(&in_use);
            return Ok(WorkspaceOutcome {
                roots: Vec::new(),
                attached: Vec::new(),
                errors: Vec::new(),
                degraded: Some(NO_WORKSPACE.to_string()),
            });
        }
        let discovery = session.discovery().clone();
        let config = session.config().clone();
        let paused = session.paused_keys();
        let (_, report) = resolve_workspace_scope(&roots, source, &discovery)
            .map_err(|error: ScopeError| HostError::Discovery(error.message().to_string()))?;
        // A fresh resolution replaces the old one: a root that left the
        // workspace must not keep its base attached to this connection.
        let session = self.sessions.get_mut(&id).expect("session checked above");
        session.clear_views();
        session.set_report(Some(report.clone()));
        let mut outcome = WorkspaceOutcome {
            roots: roots.clone(),
            attached: Vec::new(),
            errors: Vec::new(),
            degraded: report.degrade_message(),
        };
        // The global automatic-project budget counts distinct contexts, so a
        // second connection on a context already leased here costs no slot.
        // Explicit projects are exempt, exactly as the per-session discovery
        // budget exempts them.
        let mut automatic_in_use: BTreeSet<PathBuf> = self
            .sessions
            .iter()
            .filter(|(session_id, _)| **session_id != id)
            .flat_map(|(_, session)| session.automatic_roots())
            .map(|root| crate::project::scope::canonical_identity(&root))
            .collect();
        for project in &report.projects {
            let canonical = crate::project::scope::canonical_identity(&project.root);
            // An explicit unload is a per-connection suppression: the root is
            // still discovered (so status can name it) but this connection
            // must not attach it again until it resumes.
            if paused
                .iter()
                .any(|root| canonical == *root || canonical.starts_with(root))
            {
                continue;
            }
            let automatic = project.source != crate::project::scope::AttachmentSource::Explicit;
            if automatic && !automatic_in_use.contains(&canonical) {
                if automatic_in_use.len() >= self.budget.max_auto_projects {
                    let refusal = BudgetRefusal::new(
                        HostBudgetKind::AutoProjects,
                        self.budget.max_auto_projects as u64,
                        automatic_in_use.len() as u64,
                        Some(project.root.clone()),
                    );
                    outcome
                        .errors
                        .push((project.root.clone(), BaseError::HostBudget(refusal)));
                    continue;
                }
                automatic_in_use.insert(canonical);
            }
            let scope = ProjectScope::Attached {
                root: project.root.clone(),
                source: project.source,
            };
            match self.store.base_for(&config, &scope) {
                Ok(attachment) => {
                    let identity = attachment.base.identity().clone();
                    if let Some(replacement) = attachment.replaced {
                        self.reconcile(&replacement);
                    }
                    let session = self.sessions.get_mut(&id).expect("session exists");
                    session.attach(attachment.base, automatic);
                    outcome.attached.push(identity);
                }
                Err(error) => outcome.errors.push((project.root.clone(), error)),
            }
        }
        if !outcome.attached.is_empty() {
            outcome.degraded = None;
        } else if !outcome.errors.is_empty() {
            // Every discovered project was refused. The connection serves a
            // detached view, and the actionable per-root reasons are in
            // `errors`; the degradation statement must not imply a complete
            // workspace.
            outcome.degraded = Some(format!(
                "no project in this workspace could be attached ({} refused); \
                 the shared host's log messages name each root, the limit and how to recover",
                outcome.errors.len()
            ));
        }
        let session = self.sessions.get_mut(&id).expect("session exists");
        session.set_refusals(outcome.errors.clone());
        // A replaced workspace releases the bases no connection pins any more
        // (the retired roots' projects). A base an in-flight snapshot still
        // holds is kept by its own `Arc`, not by the registry.
        let in_use = self.identities_in_use();
        self.store.retain(&in_use);
        Ok(outcome)
    }

    /// Enforce the host-wide automatic-project budget for one new context.
    ///
    /// `set_workspace`, file-driven `attach_file` and explicit resume all add
    /// automatic contexts, so all three must apply the same global count. An
    /// already-leased root (a second connection on the same context) costs no
    /// slot; an explicit project is exempt, exactly as the per-session
    /// discovery budget exempts it.
    fn ensure_auto_project_budget(
        &self,
        root: &Path,
        automatic: bool,
    ) -> Result<(), BudgetRefusal> {
        if !automatic {
            return Ok(());
        }
        let canonical = crate::project::scope::canonical_identity(root);
        let in_use: BTreeSet<PathBuf> = self
            .sessions
            .values()
            .flat_map(|session| session.automatic_roots())
            .map(|root| crate::project::scope::canonical_identity(&root))
            .collect();
        if in_use.contains(&canonical) || in_use.len() < self.budget.max_auto_projects {
            return Ok(());
        }
        Err(BudgetRefusal::new(
            HostBudgetKind::AutoProjects,
            self.budget.max_auto_projects as u64,
            in_use.len() as u64,
            Some(root.to_path_buf()),
        ))
    }

    /// Resolve `path` to a project by walking up from it, attaching the base
    /// when discovery finds one inside the connection's own scope (
    /// file-driven rule).
    ///
    /// `Ok(None)` means the path has no project inside this connection's
    /// workspace: the document stays detached instead of borrowing another
    /// connection's base.
    pub fn attach_file(
        &mut self,
        id: u64,
        path: &Path,
    ) -> Result<Option<ProjectContextIdentity>, HostError> {
        let session = self
            .sessions
            .get(&id)
            .ok_or(HostError::UnknownSession(id))?;
        // A document is addressable only inside the workspace this connection
        // advertised (or an explicit project it was opened with). A base may
        // reach above its roots — discovery attaches the enclosing project —
        // but that larger base must not make files outside the client's
        // scope visible to this connection.
        if !session.owns_path(path) {
            return Ok(None);
        }
        if let Some(base) = session.base_for_path(path) {
            return Ok(Some(base.identity().clone()));
        }
        let Some(report) = session.workspace() else {
            return Ok(None);
        };
        let explicit = session.discovery().explicit_projects();
        let found = resolve_file_project(
            path,
            crate::project::scope::FileScopes {
                workspace_roots: &report.roots,
                explicit_projects: explicit,
            },
            session.discovery().mode(),
        )
        .map_err(|error| HostError::Discovery(error.message().to_string()))?;
        let crate::project::scope::FileProject::Project { root, source } = found else {
            return Ok(None);
        };
        let automatic = source != crate::project::scope::AttachmentSource::Explicit;
        self.ensure_auto_project_budget(&root, automatic)
            .map_err(HostError::Budget)?;
        let config = session.config().clone();
        let attachment = self
            .store
            .base_for(&config, &ProjectScope::Attached { root, source })?;
        let identity = attachment.base.identity().clone();
        if let Some(replacement) = attachment.replaced {
            self.reconcile(&replacement);
        }
        let session = self.sessions.get_mut(&id).expect("session exists");
        session.attach(attachment.base, automatic);
        Ok(Some(identity))
    }

    /// Open a document and report where its volatile state is projected.
    pub fn did_open(
        &mut self,
        id: u64,
        uri: &str,
        version: i32,
        text: impl Into<Arc<str>>,
    ) -> Result<DocumentScope, HostError> {
        let Some(path) = crate::text::uri_to_path(uri) else {
            return Ok(DocumentScope::Detached);
        };
        self.attach_file(id, &path)?;
        let session = self
            .sessions
            .get_mut(&id)
            .ok_or(HostError::UnknownSession(id))?;
        session.did_open_budgeted(uri, version, text, &mut self.private_inputs)?;
        Ok(session.scope_of(&path))
    }

    /// Apply a document change to one connection's overlay.
    pub fn did_change(
        &mut self,
        id: u64,
        uri: &str,
        version: i32,
        edits: &[SessionEdit],
    ) -> Result<(), HostError> {
        let session = self
            .sessions
            .get_mut(&id)
            .ok_or(HostError::UnknownSession(id))?;
        session.did_change_budgeted(uri, version, edits, &mut self.private_inputs)?;
        Ok(())
    }

    /// Close one document: the connection answers from the base's current disk
    /// generation again.
    pub fn did_close(&mut self, id: u64, uri: &str) -> Result<bool, HostError> {
        let session = self
            .sessions
            .get_mut(&id)
            .ok_or(HostError::UnknownSession(id))?;
        let Some(path) = crate::text::uri_to_path(uri) else {
            return Ok(false);
        };
        let bytes = session
            .document(&crate::base_db::path_key(&path))
            .map_or(0, |document| document.text().len());
        let closed = session.did_close(uri).is_some();
        if closed {
            self.private_inputs.release(bytes);
        }
        Ok(closed)
    }

    /// Save one document: record the version, then publish one shared disk
    /// observation for the saved path.
    ///
    /// Every connection that resolves the same base sees the new disk
    /// generation; a connection that still has the buffer open keeps its own
    /// overlay, so this write never overwrites another connection's unsaved
    /// text. A save from a **detached** document, or for a path outside this
    /// connection's effective scope, records the version for that connection
    /// but publishes no disk observation: the connection does not own the file
    /// and must not reload another connection's base.
    pub fn did_save(&mut self, id: u64, uri: &str) -> Result<Option<SaveOutcome>, HostError> {
        let Some(path) = crate::text::uri_to_path(uri) else {
            return Ok(None);
        };
        let session = self
            .sessions
            .get_mut(&id)
            .ok_or(HostError::UnknownSession(id))?;
        let owned = session.owns_path(&path);
        let Some(version) = session.did_save(uri) else {
            return Ok(None);
        };
        if !owned {
            return Ok(Some(SaveOutcome {
                version,
                observation: ObservationReport {
                    generation: self.store.generation(),
                    changes: Vec::new(),
                },
            }));
        }
        let observation = self.observe(&[WatchedChange::new(
            path,
            crate::analysis::host::WatchedChangeKind::Changed,
        )]);
        Ok(Some(SaveOutcome {
            version,
            observation,
        }))
    }

    /// Publish one shared disk observation for a watcher batch.
    ///
    /// Reloaded roots move to a new base generation and every connection that
    /// holds the old view is rebased with its overlay intact. A root whose
    /// configuration changed under it gets a new identity; a connection's view
    /// moves with it. A root that can no longer be discovered keeps the frozen
    /// base each connection already holds.
    pub fn did_change_watched_files(&mut self, changes: &[WatchedChange]) -> ObservationReport {
        self.observe(changes)
    }

    /// This connection's query snapshot for `identity`, charged to the
    /// in-flight ledger.
    ///
    /// The session's own cached snapshot is not in flight; the lease is. A
    /// queued or running request holds it until its answer is sent, cancelled
    /// or abandoned with its worker, so the host status reports the logical
    /// bytes in flight separately from cache ownership.
    pub fn snapshot_for(
        &mut self,
        id: u64,
        identity: &ProjectContextIdentity,
    ) -> Result<SnapshotLease, HostError> {
        let ledger = Arc::clone(&self.snapshots);
        let session = self
            .sessions
            .get_mut(&id)
            .ok_or(HostError::UnknownSession(id))?;
        Ok(ledger.lease(session.snapshot_for(identity)?))
    }

    /// Explicitly unload one project from **one** connection.
    ///
    /// The connection drops that view and records the root as paused: its
    /// overlay documents stay tracked but detached, and neither a later
    /// `didOpen` nor a workspace re-resolution silently reattaches the base.
    /// Another connection that still holds the same context keeps it; the
    /// registry only releases a base whose last subscriber is gone. The
    /// connection revision moves, so an answer computed before the unload is
    /// rejected with `ContentModified` instead of re-publishing the context.
    pub fn unload_project(&mut self, id: u64, root: &Path) -> Result<UnloadOutcome, HostError> {
        let (resolved, identity, already_unloaded, spelling, detached_documents) = {
            let session = self
                .sessions
                .get(&id)
                .ok_or(HostError::UnknownSession(id))?;
            let attached = session
                .attached_root_for_path(root)
                .filter(|root| session.identity_for_root(root).is_some());
            let paused = session.paused_root_for_path(root);
            let resolved = attached
                .clone()
                .or_else(|| paused.clone())
                .ok_or_else(|| HostError::UnknownProject(root.to_path_buf()))?;
            let identity = session.identity_for_root(&resolved);
            let already_unloaded = identity.is_none();
            let spelling = session
                .paused_spelling(&resolved)
                .unwrap_or(resolved.clone());
            let canonical_root = crate::project::scope::canonical_identity(&resolved);
            let detached_documents = session
                .documents()
                .filter(|document| {
                    crate::text::uri_to_path(document.uri()).is_some_and(|path| {
                        crate::project::scope::canonical_identity(&path)
                            .starts_with(&canonical_root)
                    })
                })
                .count();
            (
                resolved,
                identity,
                already_unloaded,
                spelling,
                detached_documents,
            )
        };
        let mut released = Vec::new();
        let mut watchers_released = Vec::new();
        if let Some(identity) = identity {
            let other_subscribers = self.subscriber_count(&identity, Some(id));
            if let Some(session) = self.sessions.get_mut(&id) {
                session.drop_view(&identity);
                session.pause_project(&resolved, spelling);
                session.bump_revision();
            }
            released.push(identity.clone());
            if other_subscribers == 0 {
                watchers_released.push(identity);
            }
        }
        let in_use = self.identities_in_use();
        let released_bases = self.store.retain(&in_use);
        self.contexts_released += released_bases.len() as u64;
        self.watcher_stops += watchers_released.len() as u64;
        let remaining_contexts = self
            .sessions
            .get(&id)
            .map(|session| session.identities().len())
            .unwrap_or(0);
        let root_still_leased = self
            .sessions
            .iter()
            .filter(|(session_id, _)| **session_id != id)
            .flat_map(|(_, session)| session.identities())
            .any(|identity| {
                identity.root() == crate::project::scope::canonical_identity(&resolved)
            });
        Ok(UnloadOutcome {
            root: resolved,
            already_unloaded,
            released_contexts: released,
            watchers_released,
            detached_documents,
            remaining_contexts,
            root_still_leased,
        })
    }

    /// Resume one explicitly unloaded project.
    ///
    /// This is the `arkts.reloadProject` path for a paused root: it clears the
    /// suppression, reattaches the base (or loads it again) and moves the
    /// connection revision. A budget refusal leaves the root paused and names
    /// the root, the limit and the recovery.
    pub fn resume_project(&mut self, id: u64, root: &Path) -> Result<ResumeOutcome, HostError> {
        let session = self
            .sessions
            .get(&id)
            .ok_or(HostError::UnknownSession(id))?;
        let resolved = session
            .paused_root_for_path(root)
            .ok_or_else(|| HostError::NotPaused(root.to_path_buf()))?;
        if !session.in_scope(&resolved) {
            return Err(HostError::UnknownProject(root.to_path_buf()));
        }
        let config = session.config().clone();
        let source = session
            .workspace()
            .and_then(|report| {
                report
                    .projects
                    .iter()
                    .find(|project| {
                        crate::project::scope::canonical_identity(&project.root)
                            == crate::project::scope::canonical_identity(&resolved)
                    })
                    .map(|project| project.source)
            })
            .unwrap_or(crate::project::scope::AttachmentSource::Explicit);
        let automatic = source != crate::project::scope::AttachmentSource::Explicit;
        self.ensure_auto_project_budget(&resolved, automatic)
            .map_err(HostError::Budget)?;
        let attachment = self
            .store
            .base_for(
                &config,
                &ProjectScope::Attached {
                    root: resolved.clone(),
                    source,
                },
            )
            .map_err(HostError::Base)?;
        let identity = attachment.base.identity().clone();
        if let Some(replacement) = attachment.replaced {
            self.reconcile(&replacement);
        }
        let session = self.sessions.get_mut(&id).expect("session checked above");
        session.unpause_project(&resolved);
        session.attach(attachment.base, automatic);
        session.bump_revision();
        Ok(ResumeOutcome {
            root: resolved,
            attached: Some(identity),
            remaining_contexts: session.identities().len(),
        })
    }

    /// Reload one project for one connection (`arkts.reloadProject`).
    ///
    /// A paused root is resumed; an attached root publishes one shared disk
    /// observation, so its peers move to the new generation with their
    /// overlays intact. A root this connection does not lease is refused.
    pub fn reload_project(&mut self, id: u64, root: &Path) -> Result<ReloadOutcome, HostError> {
        let session = self
            .sessions
            .get(&id)
            .ok_or(HostError::UnknownSession(id))?;
        if session.paused_root_for_path(root).is_some() {
            let resumed = self.resume_project(id, root)?;
            return Ok(ReloadOutcome {
                root: resumed.root,
                resumed: true,
                observation: ObservationReport {
                    generation: self.store.generation(),
                    changes: Vec::new(),
                },
            });
        }
        let Some(resolved) = session.attached_root_for_path(root) else {
            return Err(HostError::UnknownProject(root.to_path_buf()));
        };
        let observation = self.observe(&[WatchedChange::new(
            &resolved,
            crate::analysis::host::WatchedChangeKind::Changed,
        )]);
        Ok(ReloadOutcome {
            root: resolved,
            resumed: false,
            observation,
        })
    }

    /// Close a connection and release every base no other connection pins.
    pub fn close_session(&mut self, id: u64) -> Result<SessionRelease, HostError> {
        let mut session = self
            .sessions
            .remove(&id)
            .ok_or(HostError::UnknownSession(id))?;
        let identities = session.identities();
        let documents = session.document_count();
        let watchers_released: Vec<ProjectContextIdentity> = identities
            .iter()
            .filter(|identity| self.subscriber_count(identity, None) == 0)
            .cloned()
            .collect();
        let overlay_bytes = session.overlay_bytes();
        session.close();
        drop(session);
        self.private_inputs.release(overlay_bytes);
        let in_use = self.identities_in_use();
        let released = self.store.retain(&in_use);
        self.sessions_closed += 1;
        self.contexts_released += released.len() as u64;
        self.watcher_stops += watchers_released.len() as u64;
        Ok(SessionRelease {
            released,
            watchers_released,
            documents,
        })
    }

    /// Release every connection, context, watcher subscription and cache
    /// entry the host still owns.
    ///
    /// In-flight snapshots keep the immutable objects they already hold; the
    /// report tells the caller how many logical bytes such an abandoned worker
    /// still pins, separately from the cache ownership this call reclaims.
    pub fn shutdown(&mut self) -> HostShutdownReport {
        let sessions = self.sessions.len() as u64 + self.sessions_closed;
        let watchers_stopped = self.watcher_identities().len() as u64 + self.watcher_stops;
        let mut sessions_map = std::mem::take(&mut self.sessions);
        for (_, mut session) in std::mem::take(&mut sessions_map) {
            session.close();
        }
        let contexts_released = self.store.resident() as u64 + self.contexts_released;
        let empty = BTreeSet::new();
        self.store.retain(&empty);
        let cache_owned_bytes_released = self.store.shared_input_stats().cache_owned_bytes;
        self.store.release_all();
        self.private_inputs.reset();
        let snapshots = self.snapshots.stats();
        HostShutdownReport {
            sessions: sessions as usize,
            contexts_released: contexts_released as usize,
            watchers_stopped: watchers_stopped as usize,
            cache_owned_bytes_released,
            inflight_snapshots: snapshots.snapshots,
            inflight_snapshot_bytes: snapshots.logical_bytes,
        }
    }

    /// The host's status record.
    pub fn status(&self) -> HostStatus {
        let watchers = self
            .watcher_identities()
            .into_iter()
            .map(|identity| WatcherStatus {
                subscribers: self.subscriber_count(&identity, None),
                identity,
            })
            .collect();
        let snapshots = self.snapshots.stats();
        HostStatus {
            generation: self.store.generation(),
            host_budget: self.budget,
            budget: self.store.budget(),
            loads: self.store.loads(),
            reloads: self.store.reloads(),
            revalidations: self.store.revalidations(),
            stale_revalidations: self.store.stale_revalidations(),
            load_refusals: self.store.load_refusals(),
            automatic_projects: self
                .sessions
                .values()
                .flat_map(|session| session.automatic_roots())
                .map(|root| crate::project::scope::canonical_identity(&root))
                .collect::<BTreeSet<_>>()
                .len(),
            watchers,
            inflight_snapshots: snapshots.snapshots,
            inflight_snapshot_bytes: snapshots.logical_bytes,
            shared_inputs: self.store.shared_input_stats(),
            private_inputs: self.private_inputs.stats(self.sessions.len()),
            shared_sdk: self.store.shared_sdk_stats(),
            analysis_caches: self.store.analysis_cache_stats(),
            memory_budget: self.store.memory_budget(),
            bases: self.store.status(),
            sessions: self.sessions.values().map(ClientSession::status).collect(),
        }
    }

    /// Every base identity at least one session currently derives a view from.
    fn identities_in_use(&self) -> BTreeSet<ProjectContextIdentity> {
        self.sessions
            .values()
            .flat_map(|session| session.identities())
            .collect()
    }

    /// Every context with a watcher subscription, in identity order.
    fn watcher_identities(&self) -> Vec<ProjectContextIdentity> {
        self.identities_in_use().into_iter().collect()
    }

    /// How many sessions other than `except` hold a view of `identity`.
    fn subscriber_count(&self, identity: &ProjectContextIdentity, except: Option<u64>) -> usize {
        self.sessions
            .iter()
            .filter(|(id, _)| Some(**id) != except)
            .filter(|(_, session)| session.has_view(identity))
            .count()
    }

    /// Move every connection that still holds `previous` to `current`.
    ///
    /// A revalidation can replace an identity while other connections still
    /// derive views from it (`base_for` is per request). Leaving them there
    /// would let two connections on one path/configuration answer from
    /// different SDK or dependency generations with no event to recover, so
    /// the host reconciles all open sessions: the old view is dropped, the new
    /// base attached, and the connection's overlay documents are untouched.
    fn reconcile(&mut self, replacement: &BaseReplacement) {
        let Some(base) = self.store.get(&replacement.current) else {
            return;
        };
        for session in self.sessions.values_mut() {
            if let Some(automatic) = session.view_automatic(&replacement.previous) {
                session.drop_view(&replacement.previous);
                session.attach(Arc::clone(&base), automatic);
            }
        }
    }

    /// Reload affected bases, then move every connection's views to the new
    /// generations.
    fn observe(&mut self, changes: &[WatchedChange]) -> ObservationReport {
        let report = self.store.observe_changes(changes);
        for observation in &report.changes {
            let Some(current) = &observation.current else {
                continue;
            };
            let Some(base) = self.store.get(current) else {
                continue;
            };
            for session in self.sessions.values_mut() {
                if observation.previous == *current {
                    session.rebase(Arc::clone(&base));
                    continue;
                }
                if let Some(automatic) = session.view_automatic(&observation.previous) {
                    session.drop_view(&observation.previous);
                    session.attach(Arc::clone(&base), automatic);
                }
            }
        }
        report
    }
}

impl Default for SharedWorkspaceHost {
    fn default() -> SharedWorkspaceHost {
        SharedWorkspaceHost::new()
    }
}
