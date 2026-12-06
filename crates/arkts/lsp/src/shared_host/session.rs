//! One connection's workspace, document versions and overlay.
//!
//! A [`ClientSession`] is the per-connection half of the shared host. It owns
//! what a connection alone can state:
//!
//! * its **workspace** — the roots it advertised and the discovery report they
//!   resolved to;
//! * its **capabilities** — the document-sync and workspace facts the adapter
//!   read from `initialize`;
//! * its **document overlays** — the unsaved text, version, language and open
//!   order of every open document;
//! * the **query snapshots** derived from a shared base plus those overlays.
//!
//! It owns no baseline. The project model, SDK model and disk inputs come from
//! an immutable [`ProjectBase`](super::ProjectBase) shared with every other
//! connection that resolved the same identity. An edit here publishes a new
//! derived snapshot for **this** session only; the base input table is
//! copy-on-write, so another connection's snapshot is untouched.
//!
//! Closing the session drops every overlay and view. The shared base is not
//! mutated, and a base no other connection pins is released by
//! [`BaseStore::retain`](super::BaseStore::retain).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    analysis::snapshot::AnalysisSnapshot,
    config::{DiscoveryConfig, ServerConfig},
    project::scope::{ScopeReport, canonical_identity},
    text::{document::Document, uri_to_path},
};

use super::{
    base::{BaseError, ProjectBase},
    identity::ProjectContextIdentity,
};

/// The connection facts the adapter read from `initialize`.
///
/// They are recorded rather than inferred: an incremental edit a client never
/// advertised must be refused, and a client that advertised no watched-file
/// capability must not be told its save produced a shared observation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionCapabilities {
    /// The client advertised `workspace.workspaceFolders`.
    pub workspace_folders: bool,
    /// The client advertised dynamic watched-file registration support.
    ///
    /// Recorded for status and adapter diagnostics only. A `didSave` always
    /// publishes a shared disk observation regardless: the save itself is the
    /// client's statement that the file changed, so waiting for a watched-file
    /// event the client may never send would leave the base stale.
    pub watched_files: bool,
    /// The client advertised incremental `textDocument/didChange` sync.
    pub incremental_changes: bool,
}

/// One client position for a ranged overlay edit.
///
/// Protocol-neutral on purpose: the adapter converts its wire positions to
/// these, and the one text-edit owner applies them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditPosition {
    pub line: u32,
    pub character: u32,
}

/// One change to an open document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEdit {
    /// Replace the whole document.
    Full(String),
    /// Replace the text in `start..end`.
    Ranged {
        start: EditPosition,
        end: EditPosition,
        text: String,
    },
}

impl SessionEdit {
    /// The protocol event the shared text-edit owner applies.
    fn event(&self) -> lsp_types::TextDocumentContentChangeEvent {
        match self {
            SessionEdit::Full(text) => lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.clone(),
            },
            SessionEdit::Ranged { start, end, text } => lsp_types::TextDocumentContentChangeEvent {
                range: Some(lsp_types::Range {
                    start: lsp_types::Position {
                        line: start.line,
                        character: start.character,
                    },
                    end: lsp_types::Position {
                        line: end.line,
                        character: end.character,
                    },
                }),
                range_length: None,
                text: text.clone(),
            },
        }
    }
}

/// Why an overlay operation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayError {
    /// The document is not open in this session.
    NotOpen { uri: String },
    /// The client's version does not move forward, or the edit cannot be
    /// applied to this text.
    Rejected { uri: String, reason: String },
    /// The requested base is not attached to this session.
    Unattached {
        identity: Box<ProjectContextIdentity>,
    },
    /// The process-wide open-document text budget refused this overlay.
    Budget(super::budget::BudgetRefusal),
}

impl OverlayError {
    pub fn message(&self) -> String {
        match self {
            OverlayError::NotOpen { uri } => {
                format!("the document is not open in this connection: {uri}")
            }
            OverlayError::Rejected { uri, reason } => {
                format!("the edit to {uri} was refused: {reason}")
            }
            OverlayError::Unattached { identity } => format!(
                "the connection has no view of this project base: {}",
                identity.summary()
            ),
            OverlayError::Budget(refusal) => refusal.message(),
        }
    }
}

/// One open document's per-connection state.
#[derive(Debug, Clone)]
pub struct OverlayDocument {
    document: Arc<Document>,
    /// The connection-local file revision this document was published at.
    ///
    /// Never a global identity: two connections opening the same URI at the
    /// same client version both start at revision 1 and carry different
    /// snapshot identities.
    file_revision: u64,
    /// Open order, so `didClose` of one document cannot reorder another's
    /// overlay publication.
    open_order: u64,
    /// The version the client last saved, when it did.
    saved_version: Option<i32>,
}

impl OverlayDocument {
    pub fn document(&self) -> &Arc<Document> {
        &self.document
    }

    pub fn uri(&self) -> &str {
        self.document.uri()
    }

    pub fn version(&self) -> i32 {
        self.document.version()
    }

    pub fn text(&self) -> &str {
        self.document.text()
    }

    pub fn file_revision(&self) -> u64 {
        self.file_revision
    }

    pub fn open_order(&self) -> u64 {
        self.open_order
    }

    pub fn saved_version(&self) -> Option<i32> {
        self.saved_version
    }
}

struct PreparedChange {
    path: PathBuf,
    file_revision: u64,
    document: Document,
    old_bytes: usize,
}

/// Where an open document's volatile state is projected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentScope {
    /// A project base this session holds serves the document.
    Owned(ProjectContextIdentity),
    /// No attached base serves it: the connection is degraded for this
    /// document (its text is still tracked, but no project semantics apply).
    Detached,
}

/// A session view's generation stamp, for the adapter to drop late answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewStamp {
    pub base_generation: u64,
    pub session_revision: u64,
}

struct SessionView {
    base: Arc<ProjectBase>,
    cached: Option<CachedSnapshot>,
    /// Whether the view came from automatic discovery rather than an explicit
    /// project. The host's global automatic-project budget counts these.
    automatic: bool,
}

struct CachedSnapshot {
    session_revision: u64,
    base_generation: u64,
    snapshot: Arc<AnalysisSnapshot>,
}

/// One connection's workspace, capabilities, overlay and derived snapshots.
pub struct ClientSession {
    id: u64,
    config: ServerConfig,
    discovery: DiscoveryConfig,
    capabilities: SessionCapabilities,
    report: Option<ScopeReport>,
    /// Canonical spellings of the connection's effective scope: the resolved
    /// workspace roots plus its explicit project roots. Empty while detached.
    scope_roots: Vec<PathBuf>,
    /// Project roots this connection explicitly unloaded.
    ///
    /// The key is the canonical root; the value is the spelling the unload
    /// named, so a resumed project keeps the discovery source and path shape
    /// the client used. A paused root stays in `scope_roots` but is subtracted
    /// from `owns_path` and skipped by automatic and file-driven attachment:
    /// that is what makes an unload survive a later `didOpen` without evicting
    /// another connection's context.
    paused: BTreeMap<PathBuf, PathBuf>,
    /// The workspace refusals of the last resolution (host-wide budgets and
    /// load failures), kept so status and the adapter can report partial
    /// coverage instead of claiming the workspace is complete.
    refusals: Vec<(PathBuf, BaseError)>,
    documents: BTreeMap<PathBuf, OverlayDocument>,
    next_file_revision: u64,
    next_open_order: u64,
    revision: u64,
    views: BTreeMap<ProjectContextIdentity, SessionView>,
}

impl std::fmt::Debug for ClientSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClientSession")
            .field("id", &self.id)
            .field("revision", &self.revision)
            .field("documents", &self.documents.len())
            .field("bases", &self.views.len())
            .finish_non_exhaustive()
    }
}

impl ClientSession {
    /// A connection that has advertised no workspace yet.
    pub fn new(
        id: u64,
        config: ServerConfig,
        discovery: DiscoveryConfig,
        capabilities: SessionCapabilities,
    ) -> ClientSession {
        ClientSession {
            id,
            config,
            discovery,
            capabilities,
            report: None,
            scope_roots: Vec::new(),
            paused: BTreeMap::new(),
            refusals: Vec::new(),
            documents: BTreeMap::new(),
            next_file_revision: 0,
            next_open_order: 0,
            revision: 0,
            views: BTreeMap::new(),
        }
    }

    /// The host-assigned connection id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The configuration this connection loads project bases with.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// The discovery policy this connection was opened with.
    pub fn discovery(&self) -> &DiscoveryConfig {
        &self.discovery
    }

    pub fn capabilities(&self) -> SessionCapabilities {
        self.capabilities
    }

    /// The discovery report this connection's workspace resolved to.
    pub fn workspace(&self) -> Option<&ScopeReport> {
        self.report.as_ref()
    }

    /// The workspace roots the connection currently serves.
    pub fn roots(&self) -> &[PathBuf] {
        self.report
            .as_ref()
            .map(|report| report.roots.as_slice())
            .unwrap_or(&[])
    }

    /// The connection's own revision: moves on every overlay change.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Record the discovery report a workspace resolution produced.
    ///
    /// The canonical scope roots are derived here, once per workspace
    /// resolution, so a per-document visibility question is a path comparison
    /// rather than a filesystem canonicalization.
    pub(crate) fn set_report(&mut self, report: Option<ScopeReport>) {
        self.scope_roots = match &report {
            Some(report) => report
                .roots
                .iter()
                .chain(self.discovery.explicit_projects().iter())
                .map(|root| canonical_identity(root))
                .collect(),
            None => Vec::new(),
        };
        self.report = report;
    }

    /// Whether `path` lies inside the workspace this connection advertises.
    ///
    /// The effective scope is the resolved `workspaceFolders` roots plus the
    /// connection's explicit project roots; a detached connection owns nothing.
    /// A project base may reach above those roots (discovery attaches the
    /// enclosing project), so every path question — document ownership, base
    /// selection and overlay aggregation — is bounded here, never by the base
    /// alone.
    pub fn owns_path(&self, path: &Path) -> bool {
        if self.scope_roots.is_empty() {
            return false;
        }
        let path = canonical_identity(path);
        // An explicit unload pauses one project inside a workspace that may
        // still be advertised: files under that root are tracked as overlays
        // but must not reattach the base, reload another connection's context
        // on save, or enter this connection's query snapshot.
        if self
            .paused
            .keys()
            .any(|root| path == *root || path.starts_with(root))
        {
            return false;
        }
        self.scope_roots.iter().any(|root| path.starts_with(root))
    }

    /// Record an explicit unload of `root`.
    ///
    /// Returns `false` when the root was already paused. The caller drops the
    /// session's view before this so the lease and the watcher subscription
    /// are released at the same moment.
    pub(crate) fn pause_project(&mut self, root: &Path, spelling: PathBuf) -> bool {
        let canonical = canonical_identity(root);
        let fresh = self.paused.insert(canonical, spelling).is_none();
        if fresh {
            self.bump_overlay_revision();
        }
        fresh
    }

    /// Remove one explicit unload; the caller reattaches the base.
    pub(crate) fn unpause_project(&mut self, root: &Path) -> Option<PathBuf> {
        let canonical = canonical_identity(root);
        let spelling = self.paused.remove(&canonical);
        if spelling.is_some() {
            self.bump_overlay_revision();
        }
        spelling
    }

    /// Whether `root` is exactly one of this connection's paused projects.
    pub fn is_paused(&self, root: &Path) -> bool {
        self.paused.contains_key(&canonical_identity(root))
    }

    /// The spellings of this connection's paused project roots.
    pub fn paused_roots(&self) -> Vec<PathBuf> {
        self.paused.values().cloned().collect()
    }

    /// The canonical paused roots, for scope filtering.
    pub fn paused_keys(&self) -> Vec<PathBuf> {
        self.paused.keys().cloned().collect()
    }

    /// Whether any explicitly unloaded project encloses `path`.
    pub fn is_paused_path(&self, path: &Path) -> bool {
        let path = canonical_identity(path);
        self.paused
            .keys()
            .any(|root| path == *root || path.starts_with(root))
    }

    /// The deepest attached project root that contains `path`.
    ///
    /// This is the owner hint 's `arkts.unloadProject` /
    /// `arkts.reloadProject` accept: a document or workspace folder inside an
    /// attached project resolves to that project, not only an exact root
    /// spelling.
    pub fn attached_root_for_path(&self, path: &Path) -> Option<PathBuf> {
        let path = canonical_identity(path);
        self.views
            .values()
            .map(|view| view.base.root())
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(Path::to_path_buf)
    }

    /// The deepest explicitly unloaded project root that contains `path`.
    pub fn paused_root_for_path(&self, path: &Path) -> Option<PathBuf> {
        let path = canonical_identity(path);
        self.paused
            .keys()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
    }

    /// The view identity whose base root is exactly `root`, when attached.
    pub fn identity_for_root(&self, root: &Path) -> Option<ProjectContextIdentity> {
        let root = canonical_identity(root);
        self.views
            .iter()
            .find(|(_, view)| view.base.root() == root)
            .map(|(identity, _)| identity.clone())
    }

    /// Whether the view of `identity` came from automatic discovery.
    pub fn view_automatic(&self, identity: &ProjectContextIdentity) -> Option<bool> {
        self.views.get(identity).map(|view| view.automatic)
    }

    /// Whether `path` is inside the connection's declared scope, ignoring an
    /// explicit unload of the project that owns it.
    pub fn in_scope(&self, path: &Path) -> bool {
        let path = canonical_identity(path);
        self.scope_roots.iter().any(|root| path.starts_with(root))
    }

    /// The spelling this connection recorded for an unloaded project root.
    pub fn paused_spelling(&self, root: &Path) -> Option<PathBuf> {
        let root = canonical_identity(root);
        self.paused.get(&root).cloned()
    }

    /// The project roots this connection holds through automatic discovery.
    pub fn automatic_roots(&self) -> Vec<PathBuf> {
        self.views
            .values()
            .filter(|view| view.automatic)
            .map(|view| view.base.root().to_path_buf())
            .collect()
    }

    /// Move the connection revision, invalidating every [`ViewStamp`] captured
    /// before an unload or resume.
    pub(crate) fn bump_revision(&mut self) {
        self.bump_overlay_revision();
    }

    /// Record the workspace refusals of the last resolution.
    pub(crate) fn set_refusals(&mut self, refusals: Vec<(PathBuf, BaseError)>) {
        self.refusals = refusals;
    }

    /// The workspace refusals of the last resolution.
    pub fn refusals(&self) -> &[(PathBuf, BaseError)] {
        &self.refusals
    }

    /// Drop one view without touching its overlay.
    pub(crate) fn drop_view(&mut self, identity: &ProjectContextIdentity) {
        self.views.remove(identity);
    }

    /// Attach a base this connection's workspace resolved.
    ///
    /// `automatic` records whether discovery found the project itself (rather
    /// than the client naming it explicitly); the host's global
    /// automatic-project budget counts the automatic ones.
    pub fn attach(&mut self, base: Arc<ProjectBase>, automatic: bool) {
        self.views
            .entry(base.identity().clone())
            .or_insert(SessionView {
                base,
                cached: None,
                automatic,
            });
    }

    /// Move a view to a newer base generation, keeping the overlay.
    ///
    /// `false` when the session holds no view of that identity (a base it never
    /// attached, or one whose identity changed under it).
    pub fn rebase(&mut self, base: Arc<ProjectBase>) -> bool {
        match self.views.get_mut(base.identity()) {
            Some(view) => {
                if base.generation() >= view.base.generation() {
                    view.base = base;
                    view.cached = None;
                }
                true
            }
            None => false,
        }
    }

    /// Drop every view. Used when a workspace replacement retires the old
    /// roots; overlays are kept so a document that re-owns a new base later
    /// still has its unsaved text.
    pub fn clear_views(&mut self) {
        self.views.clear();
    }

    /// The bases this connection currently derives views from.
    pub fn identities(&self) -> Vec<ProjectContextIdentity> {
        self.views.keys().cloned().collect()
    }

    /// The base serving `path`, by the deepest matching root.
    ///
    /// Containment is decided on canonical identities, so a client spelling a
    /// symlinked path still resolves the project the base was loaded from.
    pub fn base_for_path(&self, path: &Path) -> Option<&Arc<ProjectBase>> {
        if !self.owns_path(path) {
            return None;
        }
        let identity = canonical_identity(path);
        self.views
            .values()
            .filter(|view| identity.starts_with(view.base.root()))
            .max_by_key(|view| view.base.root().components().count())
            .map(|view| &view.base)
    }

    /// Whether this connection holds a view of `identity`.
    pub fn has_view(&self, identity: &ProjectContextIdentity) -> bool {
        self.views.contains_key(identity)
    }

    /// The generation of the base this connection currently answers from.
    pub fn base_generation(&self, identity: &ProjectContextIdentity) -> Option<u64> {
        self.views.get(identity).map(|view| view.base.generation())
    }

    /// The open order of every document, sorted, for the adapter's status
    /// report.
    pub fn documents(&self) -> impl Iterator<Item = &OverlayDocument> {
        self.documents.values()
    }

    pub fn document(&self, path: &Path) -> Option<&OverlayDocument> {
        self.documents.get(path)
    }

    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    pub fn overlay_bytes(&self) -> usize {
        self.documents
            .values()
            .map(|document| document.text().len())
            .sum()
    }

    /// Where `path`'s volatile state is projected.
    pub fn scope_of(&self, path: &Path) -> DocumentScope {
        self.base_for_path(path)
            .map(|base| DocumentScope::Owned(base.identity().clone()))
            .unwrap_or(DocumentScope::Detached)
    }

    /// Open (or re-open) a document.
    ///
    /// A re-open replaces the overlay with the client's newest text and moves
    /// the file revision; it is the LSP shape of an editor that reopened a
    /// buffer with state the server did not have.
    pub fn did_open(&mut self, uri: &str, version: i32, text: impl Into<Arc<str>>) {
        let document = Document::new(uri, version, crate::text::FileText::from(text.into()));
        self.did_open_document(document);
    }

    /// [`did_open`](Self::did_open) for an adapter that already built a
    /// [`Document`] (language declaration included).
    pub fn did_open_document(&mut self, document: Document) {
        let Some(path) = uri_to_path(document.uri()) else {
            return;
        };
        self.next_file_revision += 1;
        self.next_open_order += 1;
        self.bump_overlay_revision();
        let file_revision = self.next_file_revision;
        let open_order = self.next_open_order;
        self.documents.insert(
            crate::base_db::path_key(&path),
            OverlayDocument {
                document: Arc::new(document),
                file_revision,
                open_order,
                saved_version: None,
            },
        );
    }

    /// Apply a whole-document or ranged change.
    pub fn did_change(
        &mut self,
        uri: &str,
        version: i32,
        edits: &[SessionEdit],
    ) -> Result<(), OverlayError> {
        let prepared = self.prepare_change(uri, version, edits)?;
        self.commit_change(prepared);
        Ok(())
    }

    pub(crate) fn did_open_budgeted(
        &mut self,
        uri: &str,
        version: i32,
        text: impl Into<Arc<str>>,
        budget: &mut super::budget::OverlayBudget,
    ) -> Result<(), OverlayError> {
        let text = text.into();
        let old = uri_to_path(uri)
            .and_then(|path| self.document(&crate::base_db::path_key(&path)))
            .map_or(0, |document| document.text().len());
        budget
            .replace(old, text.len())
            .map_err(OverlayError::Budget)?;
        self.did_open(uri, version, text);
        Ok(())
    }

    pub(crate) fn did_change_budgeted(
        &mut self,
        uri: &str,
        version: i32,
        edits: &[SessionEdit],
        budget: &mut super::budget::OverlayBudget,
    ) -> Result<(), OverlayError> {
        let prepared = self.prepare_change(uri, version, edits)?;
        budget
            .replace(prepared.old_bytes, prepared.document.text().len())
            .map_err(OverlayError::Budget)?;
        self.commit_change(prepared);
        Ok(())
    }

    fn prepare_change(
        &self,
        uri: &str,
        version: i32,
        edits: &[SessionEdit],
    ) -> Result<PreparedChange, OverlayError> {
        let path = self.path_of(uri).ok_or_else(|| OverlayError::NotOpen {
            uri: uri.to_owned(),
        })?;
        let Some(overlay) = self.documents.get(&path) else {
            return Err(OverlayError::NotOpen {
                uri: uri.to_owned(),
            });
        };
        if !self.capabilities.incremental_changes
            && edits
                .iter()
                .any(|edit| matches!(edit, SessionEdit::Ranged { .. }))
        {
            return Err(OverlayError::Rejected {
                uri: uri.to_owned(),
                reason: "the client did not advertise incremental \
                         `textDocument/didChange` sync"
                    .to_string(),
            });
        }
        let events: Vec<_> = edits.iter().map(SessionEdit::event).collect();
        let mut document = (*overlay.document).clone();
        document
            .apply_changes(version, &events)
            .map_err(|error| OverlayError::Rejected {
                uri: uri.to_owned(),
                reason: error.to_string(),
            })?;
        let next_file_revision = overlay.file_revision + 1;
        Ok(PreparedChange {
            path,
            file_revision: next_file_revision,
            document,
            old_bytes: overlay.text().len(),
        })
    }

    fn commit_change(&mut self, prepared: PreparedChange) {
        let overlay = self
            .documents
            .get_mut(&prepared.path)
            .expect("a prepared change still owns its overlay");
        overlay.document = Arc::new(prepared.document);
        overlay.file_revision = prepared.file_revision;
        self.next_file_revision = self.next_file_revision.max(prepared.file_revision);
        self.bump_overlay_revision();
    }

    /// Close a document: its overlay disappears and the connection answers from
    /// the shared base's current disk generation again.
    pub fn did_close(&mut self, uri: &str) -> Option<Arc<Document>> {
        let path = self.path_of(uri)?;
        let overlay = self.documents.remove(&path)?;
        self.bump_overlay_revision();
        Some(overlay.document)
    }

    /// Record the version the client saved at. The overlay stays: saving does
    /// not close the buffer.
    pub fn did_save(&mut self, uri: &str) -> Option<i32> {
        let path = self.path_of(uri)?;
        let overlay = self.documents.get_mut(&path)?;
        overlay.saved_version = Some(overlay.document.version());
        Some(overlay.document.version())
    }

    /// Drop every overlay, view and scope (connection close).
    pub fn close(&mut self) {
        self.documents.clear();
        self.views.clear();
        self.report = None;
        self.scope_roots.clear();
        self.paused.clear();
        self.refusals.clear();
        self.bump_overlay_revision();
    }

    /// This connection's query snapshot over `identity`'s base.
    ///
    /// The snapshot is the base's frozen facts plus every open document this
    /// connection holds under that base, including documents the request did
    /// not name — a cross-file import from an unsaved buffer resolves exactly
    /// as it does in an editor. The result is cached per (session revision,
    /// base generation); a later edit or a rebased base rebuilds it.
    pub fn snapshot_for(
        &mut self,
        identity: &ProjectContextIdentity,
    ) -> Result<Arc<AnalysisSnapshot>, OverlayError> {
        let (base, generation) = match self.views.get(identity) {
            Some(view) => (Arc::clone(&view.base), view.base.generation()),
            None => {
                return Err(OverlayError::Unattached {
                    identity: Box::new(identity.clone()),
                });
            }
        };
        if let Some(view) = self.views.get(identity)
            && let Some(cached) = &view.cached
            && cached.session_revision == self.revision
            && cached.base_generation == generation
        {
            return Ok(Arc::clone(&cached.snapshot));
        }
        let overlay = self.overlay_for(&base);
        let snapshot = Arc::new(crate::analysis::host::overlay_snapshot(
            base.snapshot(),
            &overlay,
            self.revision,
            self.id,
        ));
        if let Some(view) = self.views.get_mut(identity) {
            view.cached = Some(CachedSnapshot {
                session_revision: self.revision,
                base_generation: generation,
                snapshot: Arc::clone(&snapshot),
            });
        }
        Ok(snapshot)
    }

    /// The stamp a request is answered at, for the adapter to compare with
    /// [`accepts`](Self::accepts) before it sends the answer.
    pub fn view_stamp(&self, identity: &ProjectContextIdentity) -> Option<ViewStamp> {
        self.views.get(identity).map(|view| ViewStamp {
            base_generation: view.base.generation(),
            session_revision: self.revision,
        })
    }

    /// Whether an answer computed at `stamp` still describes this connection.
    ///
    /// A late answer must not overwrite a document the connection edited or a
    /// base generation the host has since replaced.
    pub fn accepts(&self, identity: &ProjectContextIdentity, stamp: ViewStamp) -> bool {
        self.views.get(identity).is_some_and(|view| {
            view.base.generation() == stamp.base_generation
                && self.revision == stamp.session_revision
        })
    }

    /// This session's status record.
    pub fn status(&self) -> SessionStatus {
        SessionStatus {
            id: self.id,
            roots: self.roots().to_vec(),
            documents: self.documents.len(),
            overlay_bytes: self.overlay_bytes(),
            revision: self.revision,
            base_generations: self
                .views
                .values()
                .map(|view| (view.base.identity().clone(), view.base.generation()))
                .collect(),
            degraded: match &self.report {
                Some(report) => report.degrade_message(),
                None => Some(NO_WORKSPACE.to_string()),
            },
            capabilities: self.capabilities,
            automatic_projects: self.automatic_roots().len(),
            paused: self.paused_roots(),
            refusals: self
                .refusals
                .iter()
                .map(|(root, error)| (root.clone(), error.message()))
                .collect(),
        }
    }

    /// The published overlay tuple for every document under `root`.
    ///
    /// Sorted by path so the derived snapshot's input publication is
    /// deterministic, and by open order only within one path (a re-open
    /// replaces the entry).
    fn overlay_for(&self, base: &ProjectBase) -> Vec<(Arc<Document>, u64)> {
        let mut overlay: Vec<_> = self
            .documents
            .iter()
            .filter(|(path, _)| {
                self.owns_path(path) && canonical_identity(path).starts_with(base.root())
            })
            .map(|(_, overlay)| (Arc::clone(&overlay.document), overlay.file_revision))
            .collect();
        overlay.sort_by(|left, right| left.0.uri().cmp(right.0.uri()));
        overlay
    }

    /// Move this connection's overlay revision: the one place it moves.
    ///
    /// This is not `AnalysisHost::revision` — it is the connection's own
    /// overlay counter, and the derived snapshot's identity is
    /// `(session, revision)`.
    fn bump_overlay_revision(&mut self) {
        self.revision += 1;
    }

    fn path_of(&self, uri: &str) -> Option<PathBuf> {
        let path = uri_to_path(uri)?;
        let key = crate::base_db::path_key(&path);
        self.documents.contains_key(&key).then_some(key)
    }
}

/// What a connection with no advertised workspace root is told.
pub const NO_WORKSPACE: &str = "this connection advertised no workspace root; it serves a detached file view and borrows \
     no other connection's project";

/// One connection's status record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub id: u64,
    pub roots: Vec<PathBuf>,
    pub documents: usize,
    /// Open-document text jointly admitted by the host-wide private-input budget.
    pub overlay_bytes: usize,
    pub revision: u64,
    pub base_generations: Vec<(ProjectContextIdentity, u64)>,
    /// The actionable degradation statement when the connection serves no
    /// project, or `None` when it does.
    pub degraded: Option<String>,
    pub capabilities: SessionCapabilities,
    /// Automatic project contexts this connection currently leases.
    pub automatic_projects: usize,
    /// Project roots the connection explicitly unloaded and has not resumed.
    pub paused: Vec<PathBuf>,
    /// Roots the last workspace resolution refused to attach, with the reason.
    pub refusals: Vec<(PathBuf, String)>,
}
