//! Host-wide resource budgets and reference accounting.
//!
//! A shared host serves several connections from one process, so the limits
//! that protect it are **global**: how many connections may be initialized,
//! how many project loads may run at once, how many automatically discovered
//! project contexts may be leased, and how many bytes the one shared-input
//! cache may retain. They are deliberately separate from the per-session
//! discovery budget ([`crate::config::DiscoveryConfig`]), which bounds one
//! connection's workspace scan and says nothing about another connection.
//!
//! A refusal names the root (when one applies), the limit that was hit and how
//! to recover. It never evicts a context another connection is using: the host
//! refuses the *new* lease and keeps serving what is already attached.
//!
//! The cache-byte budget is an eviction ceiling rather than a refusal: the
//! shared-input cache reclaims its own least-recently-retained entries, and an
//! object larger than the budget is served privately and uncached. In-flight
//! derived snapshots are logical bytes pinned by a queued or running request;
//! they are reported separately from cache ownership so a reader never treats
//! the same text as physical memory twice.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use crate::analysis::snapshot::AnalysisSnapshot;

use super::base::BaseBudget;

/// The resource envelope one shared host process runs under.
///
/// Every field is a process-wide bound. The defaults keep the pre-
/// behaviour for connections, load concurrency and contexts, while one
/// accounted-cache envelope is shared by every base in the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostBudget {
    /// Connections that may be initialized at once. A client past this limit
    /// is refused its `initialize` with a recovery message; it is never
    /// admitted by evicting another connection.
    pub max_connections: usize,
    /// Project loads that may be in flight at once. The host currently
    /// serializes base loading under its state lock, so this is an upper bound
    /// the current single-owner path cannot saturate; it exists so a later
    /// parallel loader cannot exceed it silently.
    pub max_concurrent_loads: usize,
    /// Distinct automatically discovered project contexts leased across all
    /// connections. Explicit projects and a second connection on the same
    /// context do not spend another slot.
    pub max_auto_projects: usize,
    /// Bytes the host's one shared-input cache may retain before it reclaims
    /// its own entries. A cached object larger than this is served privately.
    pub cache_bytes: usize,
    /// The accounted-cache envelope shared by the host. Parse wrappers,
    /// member candidates and overlays divide their partitions across live
    /// owners; semantic and inference retention is process-wide.
    pub accounted_cache_bytes: usize,
    /// The base registry's own count/input budget.
    pub bases: BaseBudget,
}

impl HostBudget {
    /// A budget with every limit. A zero anywhere is refused: a host with no
    /// connections, no load slot, no automatic project or no cache could not
    /// serve the documented contract.
    pub fn new(
        max_connections: usize,
        max_concurrent_loads: usize,
        max_auto_projects: usize,
        cache_bytes: usize,
        bases: BaseBudget,
    ) -> Option<HostBudget> {
        HostBudget::with_accounted_cache(
            max_connections,
            max_concurrent_loads,
            max_auto_projects,
            cache_bytes,
            crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES,
            bases,
        )
    }

    /// A budget that also selects the process-wide accounted-cache envelope.
    ///
    /// Returns `None` when the shared-input cache would exceed its partition of
    /// the envelope. The cache can reclaim entries, but it must never be
    /// configured to retain more than the total memory contract assigns it.
    pub fn with_accounted_cache(
        max_connections: usize,
        max_concurrent_loads: usize,
        max_auto_projects: usize,
        cache_bytes: usize,
        accounted_cache_bytes: usize,
        bases: BaseBudget,
    ) -> Option<HostBudget> {
        let memory = crate::memory_budget::LspMemoryBudget::balanced(accounted_cache_bytes);
        (max_connections > 0
            && max_concurrent_loads > 0
            && max_auto_projects > 0
            && cache_bytes > 0
            && accounted_cache_bytes >= crate::memory_budget::MIN_LSP_MEMORY_BYTES
            && cache_bytes <= memory.shared_inputs_bytes())
        .then_some(HostBudget {
            max_connections,
            max_concurrent_loads,
            max_auto_projects,
            cache_bytes,
            accounted_cache_bytes,
            bases,
        })
    }

    /// Check a caller-constructed budget before it owns a host.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_connections == 0 {
            return Err(
                "the shared host's connection budget must be at least 1; raise `[lsp_host] \
                 max_connections`"
                    .to_string(),
            );
        }
        if self.max_concurrent_loads == 0 {
            return Err(
                "the shared host's load-concurrency budget must be at least 1; raise `[lsp_host] \
                 max_concurrent_loads`"
                    .to_string(),
            );
        }
        if self.max_auto_projects == 0 {
            return Err(
                "the shared host's automatic-project budget must be at least 1; raise `[lsp_host] \
                 max_auto_projects`"
                    .to_string(),
            );
        }
        if self.cache_bytes == 0 {
            return Err(
                "the shared host's cache-byte budget must be at least 1; raise `[lsp_host] \
                 max_cache_bytes` (it is a byte count)"
                    .to_string(),
            );
        }
        if self.accounted_cache_bytes < crate::memory_budget::MIN_LSP_MEMORY_BYTES {
            return Err(format!(
                "the shared host's accounted-cache envelope must be at least {} bytes; raise \
                 `[lsp_host] max_memory_bytes`",
                crate::memory_budget::MIN_LSP_MEMORY_BYTES
            ));
        }
        let memory = crate::memory_budget::LspMemoryBudget::balanced(self.accounted_cache_bytes);
        if self.cache_bytes > memory.shared_inputs_bytes() {
            return Err(format!(
                "the shared host's `[lsp_host] max_cache_bytes` ({}) exceeds the {}-byte \
                 shared-input partition of `max_memory_bytes`; lower the cache or raise the \
                 envelope",
                self.cache_bytes,
                memory.shared_inputs_bytes()
            ));
        }
        Ok(())
    }
}

impl Default for HostBudget {
    fn default() -> HostBudget {
        let memory = crate::memory_budget::LspMemoryBudget::default();
        HostBudget {
            max_connections: 64,
            max_concurrent_loads: 4,
            max_auto_projects: 32,
            cache_bytes: memory.shared_inputs_bytes(),
            accounted_cache_bytes: memory.total_bytes(),
            bases: BaseBudget::default(),
        }
    }
}

/// Which host-wide budget refused an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostBudgetKind {
    /// Initialized connections.
    Connections,
    /// Project loads in flight.
    LoadConcurrency,
    /// Automatically discovered project contexts across connections.
    AutoProjects,
    /// Bytes retained by the shared-input cache.
    CacheBytes,
    /// Bytes retained by open-document overlays across all sessions.
    PrivateInputBytes,
}

impl HostBudgetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HostBudgetKind::Connections => "connection-count",
            HostBudgetKind::LoadConcurrency => "load-concurrency",
            HostBudgetKind::AutoProjects => "auto-project-count",
            HostBudgetKind::CacheBytes => "cache-bytes",
            HostBudgetKind::PrivateInputBytes => "private-input-bytes",
        }
    }

    /// The configuration key a user can raise.
    pub fn config_key(self) -> &'static str {
        match self {
            HostBudgetKind::Connections => "max_connections",
            HostBudgetKind::LoadConcurrency => "max_concurrent_loads",
            HostBudgetKind::AutoProjects => "max_auto_projects",
            HostBudgetKind::CacheBytes => "max_cache_bytes",
            HostBudgetKind::PrivateInputBytes => "max_memory_bytes",
        }
    }
}

/// One budget refusal, as the protocol adapter reports it.
///
/// `root` is the project the refusal is about, or `None` for a host-wide
/// limit such as the connection count. `limit` and `observed` are the numbers
/// the decision compared, so a client can log a precise reason instead of a
/// generic "busy".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetRefusal {
    pub kind: HostBudgetKind,
    pub limit: u64,
    pub observed: u64,
    pub root: Option<PathBuf>,
}

impl BudgetRefusal {
    pub fn new(kind: HostBudgetKind, limit: u64, observed: u64, root: Option<PathBuf>) -> Self {
        Self {
            kind,
            limit,
            observed,
            root,
        }
    }

    /// One line naming the root, the limit and the recovery.
    pub fn message(&self) -> String {
        let recovery = match self.kind {
            HostBudgetKind::Connections => format!(
                "close another client or raise `[lsp_host] {}`",
                self.kind.config_key()
            ),
            HostBudgetKind::LoadConcurrency => format!(
                "retry after a pending load finishes or raise `[lsp_host] {}`",
                self.kind.config_key()
            ),
            HostBudgetKind::AutoProjects => format!(
                "unload a project with `arkts.unloadProject`, remove a workspace root, or raise \
                 `[lsp_host] {}`",
                self.kind.config_key()
            ),
            HostBudgetKind::CacheBytes => format!(
                "raise `[lsp_host] {}`; the cache reclaims entries instead of failing requests",
                self.kind.config_key()
            ),
            HostBudgetKind::PrivateInputBytes => format!(
                "close an open document in any connection or raise `[lsp_host] {}`",
                self.kind.config_key()
            ),
        };
        match &self.root {
            Some(root) => format!(
                "the shared host refused project {}: {} limit {} ({} observed); {recovery}",
                root.display(),
                self.kind.as_str(),
                self.limit,
                self.observed
            ),
            None => format!(
                "the shared host refused the operation: {} limit {} ({} observed) of the global \
                 host budget; {recovery}",
                self.kind.as_str(),
                self.limit,
                self.observed
            ),
        }
    }
}

/// One process-wide admission budget for connection-local open-document text.
#[derive(Debug)]
pub(crate) struct OverlayBudget {
    limit: usize,
    active: usize,
    refusals: usize,
}

impl OverlayBudget {
    pub(crate) fn new(limit: usize) -> OverlayBudget {
        OverlayBudget {
            limit,
            active: 0,
            refusals: 0,
        }
    }

    pub(crate) fn replace(&mut self, old: usize, new: usize) -> Result<(), BudgetRefusal> {
        let next = self.active.saturating_sub(old).saturating_add(new);
        if next > self.limit {
            self.refusals += 1;
            return Err(BudgetRefusal::new(
                HostBudgetKind::PrivateInputBytes,
                self.limit as u64,
                next as u64,
                None,
            ));
        }
        self.active = next;
        Ok(())
    }

    pub(crate) fn release(&mut self, bytes: usize) {
        self.active = self.active.saturating_sub(bytes);
    }

    pub(crate) fn reset(&mut self) {
        self.active = 0;
    }

    pub(crate) fn stats(&self, sessions: usize) -> OverlayBudgetStats {
        OverlayBudgetStats {
            budget_bytes: self.limit,
            active_bytes: self.active,
            refusals: self.refusals,
            sessions,
            fair_share_bytes: self.limit.checked_div(sessions.max(1)).unwrap_or(0),
        }
    }
}

/// Runtime accounting for shared overlay text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayBudgetStats {
    pub budget_bytes: usize,
    pub active_bytes: usize,
    pub refusals: usize,
    pub sessions: usize,
    pub fair_share_bytes: usize,
}

/// A counting gate for project loads in flight.
///
/// The permit is held for the whole load, including the revalidation scan, so
/// a future parallel loader cannot exceed the configured concurrency. In the
/// current host the state lock already serializes loads; the gate documents
/// and enforces that ceiling instead of assuming it.
#[derive(Debug)]
pub(crate) struct LoadGate {
    max: usize,
    active: Mutex<usize>,
    refusals: AtomicU64,
}

impl LoadGate {
    pub(crate) fn new(max: usize) -> LoadGate {
        LoadGate {
            max,
            active: Mutex::new(0),
            refusals: AtomicU64::new(0),
        }
    }

    pub(crate) fn begin(&self, root: &Path) -> Result<LoadPermit<'_>, BudgetRefusal> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if *active >= self.max {
            self.refusals.fetch_add(1, Ordering::Relaxed);
            return Err(BudgetRefusal::new(
                HostBudgetKind::LoadConcurrency,
                self.max as u64,
                *active as u64,
                Some(root.to_path_buf()),
            ));
        }
        *active += 1;
        Ok(LoadPermit { gate: self })
    }

    pub(crate) fn active(&self) -> usize {
        *self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn refusals(&self) -> u64 {
        self.refusals.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub(crate) struct LoadPermit<'a> {
    gate: &'a LoadGate,
}

impl Drop for LoadPermit<'_> {
    fn drop(&mut self) {
        let mut active = self
            .gate
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *active = active.saturating_sub(1);
    }
}

/// What the host's derived snapshots currently pin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotStats {
    /// Derived snapshots a queued or running request still holds.
    pub snapshots: usize,
    /// Their logical input text bytes, summed per lease.
    ///
    /// This is not physical memory: a derived snapshot shares its base's text
    /// and the same text can be counted by more than one in-flight request.
    /// It is reported separately from cache ownership so the two are never
    /// added into one "memory" number.
    pub logical_bytes: usize,
}

/// Counts derived snapshots held by in-flight requests.
///
/// The session's own cached snapshot is not counted: only leases the dispatch
/// layer holds while a request is queued or computed are. Dropping the lease
/// (a finished request, a cancelled worker, a closed session whose worker is
/// abandoned) releases its charge.
#[derive(Debug, Default)]
pub struct SnapshotLedger {
    snapshots: AtomicUsize,
    logical_bytes: AtomicUsize,
}

impl SnapshotLedger {
    /// Charge one derived snapshot to the request that will hold it.
    pub fn lease(
        self: &std::sync::Arc<Self>,
        snapshot: std::sync::Arc<AnalysisSnapshot>,
    ) -> SnapshotLease {
        let bytes = snapshot.inputs().stats().text_bytes;
        self.snapshots.fetch_add(1, Ordering::Relaxed);
        self.logical_bytes.fetch_add(bytes, Ordering::Relaxed);
        SnapshotLease {
            snapshot,
            ledger: std::sync::Arc::clone(self),
            bytes,
        }
    }

    pub fn stats(&self) -> SnapshotStats {
        SnapshotStats {
            snapshots: self.snapshots.load(Ordering::Relaxed),
            logical_bytes: self.logical_bytes.load(Ordering::Relaxed),
        }
    }
}

/// One derived snapshot a request holds.
///
/// It dereferences to the snapshot, so a query entry point sees the usual
/// `&AnalysisSnapshot`. A clone of the snapshot content is ordinary
/// [`AnalysisSnapshot`] cloning; the lease itself is not `Clone` because a
/// second in-flight request must take its own charge.
#[derive(Debug)]
pub struct SnapshotLease {
    snapshot: std::sync::Arc<AnalysisSnapshot>,
    ledger: std::sync::Arc<SnapshotLedger>,
    bytes: usize,
}

impl std::ops::Deref for SnapshotLease {
    type Target = AnalysisSnapshot;

    fn deref(&self) -> &AnalysisSnapshot {
        &self.snapshot
    }
}

impl Drop for SnapshotLease {
    fn drop(&mut self) {
        self.ledger.snapshots.fetch_sub(1, Ordering::Relaxed);
        self.ledger
            .logical_bytes
            .fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_budget_keeps_the_documented_envelope() {
        let budget = HostBudget::default();
        assert_eq!(budget.max_connections, 64);
        assert_eq!(budget.max_concurrent_loads, 4);
        assert_eq!(budget.max_auto_projects, 32);
        assert_eq!(budget.cache_bytes, 64 * 1024 * 1024);
        assert_eq!(
            budget.accounted_cache_bytes,
            crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES
        );
        assert_eq!(budget.validate(), Ok(()));
        assert!(
            HostBudget::with_accounted_cache(
                1,
                1,
                1,
                1,
                crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES,
                BaseBudget::default(),
            )
            .is_some()
        );
    }

    #[test]
    fn a_zero_limit_is_refused_with_its_config_key_and_recovery() {
        assert!(
            HostBudget::with_accounted_cache(
                0,
                1,
                1,
                1,
                crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES,
                BaseBudget::default(),
            )
            .is_none(),
            "no connection budget cannot serve a client"
        );
        let no_cache = HostBudget {
            cache_bytes: 0,
            ..HostBudget::default()
        };
        let error = no_cache.validate().expect_err("zero cache");
        assert!(error.contains("max_cache_bytes"), "{error}");
        let no_loads = HostBudget {
            max_concurrent_loads: 0,
            ..HostBudget::default()
        };
        let error = no_loads.validate().expect_err("zero loads");
        assert!(error.contains("max_concurrent_loads"), "{error}");
    }

    #[test]
    fn a_cache_above_its_shared_input_partition_is_refused_at_construction() {
        let total = crate::memory_budget::MIN_LSP_MEMORY_BYTES;
        let memory = crate::memory_budget::LspMemoryBudget::balanced(total);
        assert!(
            HostBudget::with_accounted_cache(
                1,
                1,
                1,
                memory.shared_inputs_bytes() + 1,
                total,
                BaseBudget::default(),
            )
            .is_none(),
            "the shared-input cache cannot retain more than its memory partition"
        );
        assert_eq!(
            HostBudget::with_accounted_cache(
                1,
                1,
                1,
                memory.shared_inputs_bytes(),
                total,
                BaseBudget::default(),
            )
            .expect("the exact partition fits")
            .cache_bytes,
            memory.shared_inputs_bytes()
        );
    }

    #[test]
    fn every_refusal_names_root_limit_and_recovery() {
        let root = PathBuf::from("/workspace/app");
        let auto = BudgetRefusal::new(HostBudgetKind::AutoProjects, 2, 2, Some(root.clone()));
        let message = auto.message();
        assert!(message.contains("/workspace/app"), "{message}");
        assert!(message.contains("limit 2"), "{message}");
        assert!(message.contains("arkts.unloadProject"), "{message}");
        assert!(message.contains("max_auto_projects"), "{message}");

        let connections = BudgetRefusal::new(HostBudgetKind::Connections, 4, 4, None);
        let message = connections.message();
        assert!(message.contains("connection-count"), "{message}");
        assert!(message.contains("max_connections"), "{message}");

        let loads = BudgetRefusal::new(HostBudgetKind::LoadConcurrency, 1, 1, Some(root.clone()));
        assert!(loads.message().contains("max_concurrent_loads"));
        let cache = BudgetRefusal::new(HostBudgetKind::CacheBytes, 16, 32, Some(root));
        assert!(cache.message().contains("max_cache_bytes"));
    }

    #[test]
    fn the_load_gate_admits_up_to_the_limit_and_refuses_the_next_with_a_permit_release() {
        let gate = LoadGate::new(1);
        let permit = gate.begin(Path::new("/p")).expect("first load");
        assert_eq!(gate.active(), 1);
        let error = gate.begin(Path::new("/q")).expect_err("second load");
        assert_eq!(error.kind, HostBudgetKind::LoadConcurrency);
        assert_eq!(error.root.as_deref(), Some(Path::new("/q")));
        assert_eq!(gate.refusals(), 1);
        drop(permit);
        assert_eq!(gate.active(), 0);
        let _again = gate
            .begin(Path::new("/q"))
            .expect("a released slot admits again");
    }
}
