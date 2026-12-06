//! Object-lifecycle accounting: created, dropped, live, peak.
//!
//! The memory-metrics contract in [`crate::metrics`] reports what the owning
//! modules *hold*: collection lengths, byte totals, hit counters. Those are
//! gauges of a collection, not of an object's life. This module adds the other
//! half: a per-class account of the underlying instances an owner creates and
//! finally releases, so a report can distinguish
//!
//! * the **logical entries** an owner's collection holds (the parse cache's
//!   `entries`, the semantic cache's entries) — the existing gauges;
//! * the **underlying live instances** behind those entries
//!   ([`LifecycleAccount::reading`]'s `live`) — an object shared by two owners
//!   is one instance, not two; and
//! * the **references** to them (`references`), read only on an explicit deep
//!   request because it sums `Arc` strong counts.
//!
//! # One account per construction, shared by every clone
//!
//! A [`LifecycleGuard`] records one construction when it is made and one final
//! release when the **last** of its owners drops. It is deliberately not
//! `Clone`: a tracked value holds `Arc<LifecycleGuard>`, so cloning the value
//! (the derived `Clone`) or cloning the `Arc` a cache holds is a refcount bump
//! on one guard, never a second instance. That is rule stated as
//! a type: `Arc::clone` does not create an underlying object, and `live` falls
//! only on the final release.
//!
//! A guard costs one `Arc` allocation plus three relaxed atomic updates at
//! construction (`created` and `live` increments, and the `peak` maximum), and
//! two more when the last owner drops (`dropped`'s increment and the saturating
//! `live` update of [`LifecycleAccount::release`]). It never locks, never
//! formats and never logs — the cheap, non-blocking half of the rule "an
//! allocator callback must not format, log or lock" applies to every
//! instrumentation point here. Nothing in this module registers a global
//! allocator.
//!
//! # Process scope, and why
//!
//! The accounts are **process-wide statics**, one per [`LifecycleClass`]. A
//! tracked object can outlive the host that made it — a `ParseOutput` pinned by
//! a semantic-cache entry is exactly that case — and two hosts in one
//! process can share a model, so a host-scoped account would silently miss the
//! objects this contract exists to count. The consequence is that a *test*
//! which asserts on these numbers must state its counting scope: the accounts
//! are summed over every thread and every host in the process, so a test
//! serializes the window it measures and asserts on a **delta** taken inside
//! it. `crates/arkts/lsp/tests/performance/object_lifecycle.rs` does exactly that and says
//! so.
//!
//! # No underflow, no fabricated zero
//!
//! `dropped` can never exceed `created`: the release path saturates the live
//! gauge rather than wrapping, so a defect in an owner's pairing shows up as a
//! saturated count over a fixed `created`, never as a huge phantom number. A
//! class whose live population the host cannot census reports `unavailable`
//! through the contract with the reason, never a zero — see
//! [`LifecycleCoverage`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Whether a class's account is a per-instance census or a structural estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleCoverage {
    /// Every instance's construction and final release is recorded, so
    /// `created`, `dropped`, `live` and `peak` are a census of the class.
    Census,
    /// The class has no per-instance account; only the population reachable
    /// from an enumerated owner collection is counted, on an explicit deep
    /// request, and the reading is an estimate of that reachable set — never a
    /// claim about every live instance in the process.
    StructuralEstimate,
}

impl LifecycleCoverage {
    /// The stable spelling used in documents and diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            LifecycleCoverage::Census => "per_instance_census",
            LifecycleCoverage::StructuralEstimate => "reachable_structural_estimate",
        }
    }
}

/// One object class the lifecycle contract accounts for.
///
/// The variants are the classes whose real ownership was inventoried for this
/// batch. The list is a contract: a class added here gets an account and a
/// document entry, and the documentation's inventory table names its owner and
/// its counted unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LifecycleClass {
    /// The lossless parse result a parse produces
    /// ([`crate::syntax::ParseOutput`]). Counted once per parse — whole-file or
    /// incremental — and held by the parse cache and by every semantic-cache
    /// entry that pins it.
    ParseOutput,
    /// A cached parse unit ([`ParsedFile`](crate::analysis::query::ParsedFile)):
    /// the parse plus the text generation it was produced from.
    ParsedFile,
    /// One immutable analysis snapshot
    /// ([`AnalysisSnapshot`](crate::analysis::snapshot::AnalysisSnapshot)),
    /// created per request and handed out by value.
    AnalysisSnapshot,
    /// One file's lowering
    /// ([`LoweredFile`](crate::analysis::query::LoweredFile)): the `ItemTree`
    /// (the module/HIR surface) and the `DefMap` (the symbol tables) lowered
    /// from one parse.
    LoweredFile,
    /// One type arena ([`TyInterner`](crate::analysis::ty::TyInterner)),
    /// built per type request.
    TypeInterner,
    /// One SDK model ([`SdkModel`](crate::resolution::sdk::SdkModel)), built
    /// once per project load and shared with every snapshot through an `Arc`.
    SdkModel,
    /// A green CST node ([`GreenNode`](crate::syntax::green::GreenNode)). Only
    /// the nodes reachable from the parse cache's resident parses are counted,
    /// deduplicated by allocation identity, and only on an explicit deep
    /// request.
    GreenNode,
}

/// The process-wide accounts, one per class.
///
/// The statics exist because the classes span owners that outlive each other
/// (see the module documentation). They are `Sync` (four relaxed atomics) and
/// are never locked.
static PARSE_OUTPUT: LifecycleAccount = LifecycleAccount::new(LifecycleClass::ParseOutput);
static PARSED_FILE: LifecycleAccount = LifecycleAccount::new(LifecycleClass::ParsedFile);
static ANALYSIS_SNAPSHOT: LifecycleAccount =
    LifecycleAccount::new(LifecycleClass::AnalysisSnapshot);
static LOWERED_FILE: LifecycleAccount = LifecycleAccount::new(LifecycleClass::LoweredFile);
static TYPE_INTERNER: LifecycleAccount = LifecycleAccount::new(LifecycleClass::TypeInterner);
static SDK_MODEL: LifecycleAccount = LifecycleAccount::new(LifecycleClass::SdkModel);
static GREEN_NODE: LifecycleAccount = LifecycleAccount::new(LifecycleClass::GreenNode);

impl LifecycleClass {
    /// Every class, in document order.
    pub const ALL: &'static [LifecycleClass] = &[
        LifecycleClass::ParseOutput,
        LifecycleClass::ParsedFile,
        LifecycleClass::AnalysisSnapshot,
        LifecycleClass::LoweredFile,
        LifecycleClass::TypeInterner,
        LifecycleClass::SdkModel,
        LifecycleClass::GreenNode,
    ];

    /// The stable `module::Type` spelling used in documents and diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            LifecycleClass::ParseOutput => "syntax::parser::ParseOutput",
            LifecycleClass::ParsedFile => "analysis::query::ParsedFile",
            LifecycleClass::AnalysisSnapshot => "analysis::snapshot::AnalysisSnapshot",
            LifecycleClass::LoweredFile => "analysis::query::LoweredFile",
            LifecycleClass::TypeInterner => "analysis::ty::TyInterner",
            LifecycleClass::SdkModel => "resolution::sdk::SdkModel",
            LifecycleClass::GreenNode => "syntax::green::GreenNode",
        }
    }

    /// The population a reading of this class describes.
    pub const fn scope(self) -> &'static str {
        match self {
            LifecycleClass::ParseOutput => {
                "parse results: one account per parse, shared by every owner of its Arc (parse-cache entry, semantic-cache entry)"
            }
            LifecycleClass::ParsedFile => {
                "parse cache units: the parse plus the text generation a lookup proves against"
            }
            LifecycleClass::AnalysisSnapshot => {
                "analysis snapshots: one account per AnalysisSnapshot::new, shared by every clone of that snapshot"
            }
            LifecycleClass::LoweredFile => {
                "per-file lowerings: the ItemTree (module/HIR declarations) and DefMap (symbol tables) of one parse"
            }
            LifecycleClass::TypeInterner => {
                "type arenas: one TyInterner per type request, owned by that request's stack"
            }
            LifecycleClass::SdkModel => {
                "SDK models: one per project load, Arc-shared by the host and every snapshot"
            }
            LifecycleClass::GreenNode => {
                "CST green nodes reachable from the parse cache's resident parses, deduplicated by allocation"
            }
        }
    }

    /// How this class's account is kept.
    pub const fn coverage(self) -> LifecycleCoverage {
        match self {
            LifecycleClass::ParseOutput
            | LifecycleClass::ParsedFile
            | LifecycleClass::AnalysisSnapshot
            | LifecycleClass::LoweredFile
            | LifecycleClass::TypeInterner
            | LifecycleClass::SdkModel => LifecycleCoverage::Census,
            LifecycleClass::GreenNode => LifecycleCoverage::StructuralEstimate,
        }
    }

    /// The process-wide account for this class.
    pub fn account(self) -> &'static LifecycleAccount {
        match self {
            LifecycleClass::ParseOutput => &PARSE_OUTPUT,
            LifecycleClass::ParsedFile => &PARSED_FILE,
            LifecycleClass::AnalysisSnapshot => &ANALYSIS_SNAPSHOT,
            LifecycleClass::LoweredFile => &LOWERED_FILE,
            LifecycleClass::TypeInterner => &TYPE_INTERNER,
            LifecycleClass::SdkModel => &SDK_MODEL,
            LifecycleClass::GreenNode => &GREEN_NODE,
        }
    }

    /// Record one construction of this class and return its guard.
    ///
    /// A tracked value stores the guard behind an `Arc`, so cloning the value
    /// shares it; the final release is recorded when the last owner drops. Use
    /// this only where a real construction happens: a clone is not a new
    /// underlying object.
    pub fn track(self) -> Arc<LifecycleGuard> {
        Arc::new(self.account().track())
    }

    /// The account's current reading.
    pub fn reading(self) -> LifecycleReading {
        self.account().reading()
    }
}

/// One class's lifecycle counters.
///
/// `live` is maintained rather than derived from `created - dropped` so the
/// drop path can never underflow into a huge phantom number: a defect in an
/// owner's pairing saturates `live` at zero while `created` and `dropped` keep
/// the evidence.
#[derive(Debug)]
pub struct LifecycleAccount {
    class: LifecycleClass,
    created: AtomicU64,
    dropped: AtomicU64,
    live: AtomicU64,
    peak: AtomicU64,
}

/// One point-in-time reading of a [`LifecycleAccount`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LifecycleReading {
    /// Instances constructed since the process started.
    pub created: u64,
    /// Instances whose last owner has been released.
    pub dropped: u64,
    /// Instances alive now.
    pub live: u64,
    /// The highest `live` ever observed.
    pub peak: u64,
}

impl LifecycleAccount {
    /// A zeroed account for `class`.
    pub const fn new(class: LifecycleClass) -> LifecycleAccount {
        LifecycleAccount {
            class,
            created: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            live: AtomicU64::new(0),
            peak: AtomicU64::new(0),
        }
    }

    /// The class this account counts.
    pub const fn class(&self) -> LifecycleClass {
        self.class
    }

    /// Record one construction.
    ///
    /// Separate from [`LifecycleClass::track`] so a standalone account (a unit
    /// test, or a future host-scoped account) can be driven directly.
    pub fn track(&'static self) -> LifecycleGuard {
        self.created.fetch_add(1, Ordering::Relaxed);
        let live = self.live.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        self.peak.fetch_max(live, Ordering::Relaxed);
        LifecycleGuard { account: self }
    }

    /// The current reading.
    pub fn reading(&self) -> LifecycleReading {
        LifecycleReading {
            created: self.created.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            live: self.live.load(Ordering::Relaxed),
            peak: self.peak.load(Ordering::Relaxed),
        }
    }

    /// Record one final release: `dropped` grows, `live` saturates at zero.
    ///
    /// Saturation, not `fetch_sub`: a pairing defect must not wrap the gauge
    /// into a number that would be read as "billions of live objects".
    fn release(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .live
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |live| {
                Some(live.saturating_sub(1))
            });
    }
}

/// One counted instance's guard.
///
/// Created by [`LifecycleAccount::track`] and held by the tracked value behind
/// an `Arc`. The final release is recorded when the last `Arc<LifecycleGuard>`
/// drops, so:
///
/// * `Arc::clone` of the tracked value is not a new instance;
/// * a derived `Clone` of a tracked value that stores `Arc<LifecycleGuard>`
///   shares the account instead of counting a second one;
/// * the drop of the guard runs exactly once, because `Arc`'s own release
///   decides it.
///
/// It is deliberately **not** `Clone`: the sharing is the `Arc`'s job, and a
/// `Clone` here would be the bug this type exists to prevent.
#[derive(Debug)]
pub struct LifecycleGuard {
    account: &'static LifecycleAccount,
}

impl LifecycleGuard {
    /// The class this guard counts.
    pub const fn class(&self) -> LifecycleClass {
        self.account.class()
    }
}

impl Drop for LifecycleGuard {
    fn drop(&mut self) {
        self.account.release();
    }
}

/// The account is measurement state: it must not participate in a value's
/// equality, or two equal values built separately would compare unequal purely
/// because they are different instances.
impl PartialEq for LifecycleGuard {
    fn eq(&self, _other: &LifecycleGuard) -> bool {
        true
    }
}

impl Eq for LifecycleGuard {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A standalone account per test, so these unit tests measure exactly their
    /// own window and cannot see another test's objects. The process-wide
    /// accounts are exercised by `tests/performance/object_lifecycle.rs`, which owns its
    /// counting scope.
    macro_rules! account {
        () => {{
            static ACCOUNT: LifecycleAccount = LifecycleAccount::new(LifecycleClass::ParsedFile);
            &ACCOUNT
        }};
    }

    #[test]
    fn a_construction_and_its_final_release_are_counted_once() {
        let account = account!();
        let before = account.reading();
        let guard = account.track();
        let after_create = account.reading();
        assert_eq!(after_create.created, before.created + 1);
        assert_eq!(after_create.live, before.live + 1);
        assert!(after_create.peak >= after_create.live);
        drop(guard);
        let after_drop = account.reading();
        assert_eq!(after_drop.dropped, before.dropped + 1);
        assert_eq!(after_drop.live, before.live);
    }

    #[test]
    fn sharing_a_guard_behind_an_arc_is_not_a_new_instance() {
        let account = account!();
        let before = account.reading();
        let guard = Arc::new(account.track());
        let shared: Vec<Arc<LifecycleGuard>> = (0..8).map(|_| Arc::clone(&guard)).collect();
        let reading = account.reading();
        assert_eq!(reading.created, before.created + 1);
        assert_eq!(reading.live, before.live + 1);
        drop(shared);
        // The original handle still owns the instance.
        assert_eq!(account.reading().live, before.live + 1);
        drop(guard);
        assert_eq!(account.reading().live, before.live);
        assert_eq!(account.reading().dropped, before.dropped + 1);
    }

    #[test]
    fn peak_remembers_the_highest_live_count() {
        let account = account!();
        let before = account.reading();
        let guards: Vec<_> = (0..3).map(|_| account.track()).collect();
        assert_eq!(account.reading().live, before.live + 3);
        drop(guards);
        assert_eq!(account.reading().live, before.live);
        assert!(account.reading().peak >= before.peak + 3);
    }

    #[test]
    fn a_release_never_underflows_the_live_gauge() {
        let account = account!();
        let before = account.reading();
        // Drive the release path without a matching construction, which is what
        // an owner's pairing defect would do.
        account.release();
        account.release();
        let reading = account.reading();
        assert_eq!(reading.live, 0, "{reading:?}");
        assert_eq!(reading.dropped, before.dropped + 2);
    }

    #[test]
    fn the_class_table_is_complete_and_unambiguous() {
        let mut names: Vec<&str> = LifecycleClass::ALL
            .iter()
            .map(|class| class.name())
            .collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "every class has a distinct name");
        let mut scopes: Vec<&str> = LifecycleClass::ALL
            .iter()
            .map(|class| class.scope())
            .collect();
        scopes.sort_unstable();
        scopes.dedup();
        assert_eq!(scopes.len(), count, "every class states its own population");
        assert_eq!(
            LifecycleClass::GreenNode.coverage(),
            LifecycleCoverage::StructuralEstimate
        );
        assert_eq!(
            LifecycleClass::ParseOutput.coverage(),
            LifecycleCoverage::Census
        );
    }

    #[test]
    fn the_process_account_for_a_class_is_the_one_it_reports() {
        for class in LifecycleClass::ALL {
            assert_eq!(class.account().class(), *class);
            assert!(std::ptr::eq(class.account(), class.account()));
        }
    }

    #[test]
    fn a_guard_does_not_participate_in_equality() {
        let left = LifecycleClass::ParseOutput.account().track();
        let right = LifecycleClass::ParseOutput.account().track();
        assert_eq!(left, right);
    }
}
