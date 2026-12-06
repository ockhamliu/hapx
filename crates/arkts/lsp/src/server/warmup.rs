//! Startup preparation policy and read-only catalog warming. Loading and
//! publication remain owned by the existing build/host machinery.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::cancel::CancelToken;
use crate::project::model::ProjectModel;
use crate::resolution::sdk::SdkModel;
use hapx_project::config::ConfigGeneration;

use super::pool::{JobClass, TaskPool};
use super::trace_policy::TracePolicy;

struct Identity {
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
    configuration: ConfigGeneration,
}

impl Identity {
    fn matches(&self, snapshot: &AnalysisSnapshot) -> bool {
        Arc::ptr_eq(&self.project, &snapshot.project)
            && Arc::ptr_eq(&self.sdk, &snapshot.sdk)
            && self.configuration == *snapshot.dependency_plan().generation()
    }
}

#[derive(Default)]
pub(super) struct SdkWarmup {
    attempted: Option<Identity>,
    cancellation: CancelToken,
}

impl SdkWarmup {
    pub(super) fn pending(&self, snapshot: &AnalysisSnapshot) -> bool {
        !self.cancellation.is_cancelled()
            && !self
                .attempted
                .as_ref()
                .is_some_and(|key| key.matches(snapshot))
    }

    /// One autonomous attempt per effective project/SDK/configuration. Failure
    /// is not a reason to spin; ordinary requests retain their recovery path.
    pub(super) fn claim(&mut self, snapshot: &AnalysisSnapshot) -> bool {
        if !self.pending(snapshot) {
            return false;
        }
        self.attempted = Some(Identity {
            project: Arc::clone(&snapshot.project),
            sdk: Arc::clone(&snapshot.sdk),
            configuration: snapshot.dependency_plan().generation().clone(),
        });
        true
    }

    pub(super) fn cancellation_token(&self) -> CancelToken {
        self.cancellation.clone()
    }

    pub(super) fn cancel(&self) {
        self.cancellation.cancel();
    }

    /// Declared after the pool in the session, so cancellation precedes the
    /// pool's join even when the message loop returns through an error.
    pub(super) fn shutdown_guard(&self) -> ShutdownGuard {
        ShutdownGuard(self.cancellation.clone())
    }

    pub(super) fn warm_catalog(
        &self,
        pool: &TaskPool,
        snapshot: AnalysisSnapshot,
        current_revision: Arc<AtomicU64>,
        trace: TracePolicy,
        inputs_complete: bool,
    ) {
        let snapshot = snapshot.with_cancellation(self.cancellation.clone());
        let revision = snapshot.revision;
        // LiveSurfaceCell owns single-flight construction and generation
        // validation. A foreground request uses this same cell, not a copy.
        let _ = pool.spawn(
            JobClass::Background,
            move || {
                if snapshot.cancelled() || current_revision.load(Ordering::Acquire) != revision {
                    return;
                }
                let catalog = snapshot.import_catalog();
                if !snapshot.cancelled() && current_revision.load(Ordering::Acquire) == revision {
                    trace.emit(
                        lsp_types::MessageType::INFO,
                        format!(
                            "SDK completion warmup finished (input_complete={inputs_complete}, \
                             catalog_complete={})",
                            catalog.is_complete()
                        ),
                    );
                }
            },
            // A speculative job owes no protocol response. Eviction/shutdown
            // leaves the original foreground query available to build it.
            || {},
        );
    }
}

pub(super) struct ShutdownGuard(CancelToken);

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::text::Document;
    use std::path::PathBuf;

    fn project() -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/warmup"),
            workspace_uri: "file:///warmup".to_owned(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: Default::default(),
            issues: Vec::new(),
            config_digest: "warmup".to_owned(),
        })
    }

    #[test]
    fn one_attempt_survives_edits_but_not_model_or_configuration_replacement() {
        let project = project();
        let sdk = Arc::new(SdkModel::empty());
        let mut host = AnalysisHost::new(Arc::clone(&project), Arc::clone(&sdk));
        let mut warmup = SdkWarmup::default();
        assert!(warmup.claim(&host.snapshot()));
        assert!(!warmup.claim(&host.snapshot()));
        host.open(Document::new("file:///warmup/main.ets", 1, "const x = 1;"));
        assert!(!warmup.claim(&host.snapshot()));
        let replaced = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        assert!(warmup.claim(&replaced.snapshot()));
        warmup.attempted.as_mut().expect("attempt").configuration = ConfigGeneration::of("changed");
        assert!(warmup.claim(&replaced.snapshot()));
        let replacement = AnalysisHost::new(self::project(), sdk);
        assert!(warmup.claim(&replacement.snapshot()));
    }

    #[test]
    fn evicted_catalog_warmup_leaves_foreground_construction_available() {
        use std::time::Duration;
        let host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
        let snapshot = host.snapshot();
        let pool = TaskPool::with_budget(super::super::pool::PoolBudget {
            workers: 1,
            interactive: 1,
            background: 1,
            background_quota: 3,
        });
        let (entered, entry) = crossbeam_channel::bounded(1);
        let (release, gate) = crossbeam_channel::bounded(1);
        pool.spawn(
            JobClass::Background,
            move || {
                entered.send(()).expect("entered");
                gate.recv().expect("release");
            },
            || {},
        )
        .expect("blocking job");
        entry
            .recv_timeout(Duration::from_secs(5))
            .expect("worker running");
        let (sender, receiver) = crossbeam_channel::unbounded();
        SdkWarmup::default().warm_catalog(
            &pool,
            snapshot.clone(),
            Arc::new(AtomicU64::new(snapshot.revision)),
            TracePolicy::new(sender),
            true,
        );
        pool.spawn(JobClass::Background, || {}, || {})
            .expect("evict speculative job");
        release.send(()).expect("release worker");
        drop(pool);
        assert_eq!(snapshot.import_catalog_builds(), 0);
        assert!(
            receiver.try_recv().is_err(),
            "eviction cannot claim readiness"
        );
        let _ = snapshot.import_catalog();
        assert_eq!(snapshot.import_catalog_builds(), 1);
    }

    #[test]
    fn stale_or_cancelled_catalog_jobs_do_not_build_or_announce_readiness() {
        use std::time::Duration;
        for cancelled in [false, true] {
            let host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
            let snapshot = host.snapshot();
            let pool = TaskPool::with_budget(super::super::pool::PoolBudget {
                workers: 1,
                interactive: 1,
                background: 2,
                background_quota: 3,
            });
            let (entered, entry) = crossbeam_channel::bounded(1);
            let (release, gate) = crossbeam_channel::bounded(1);
            pool.spawn(
                JobClass::Background,
                move || {
                    entered.send(()).expect("entered");
                    gate.recv().expect("release");
                },
                || {},
            )
            .expect("blocking job");
            entry
                .recv_timeout(Duration::from_secs(5))
                .expect("worker running");
            let (sender, receiver) = crossbeam_channel::unbounded();
            let revision = Arc::new(AtomicU64::new(snapshot.revision));
            let warmup = SdkWarmup::default();
            warmup.warm_catalog(
                &pool,
                snapshot.clone(),
                Arc::clone(&revision),
                TracePolicy::new(sender),
                true,
            );
            if cancelled {
                warmup.cancel();
            } else {
                revision.fetch_add(1, Ordering::Release);
            }
            let (done, completion) = crossbeam_channel::bounded(1);
            pool.spawn(
                JobClass::Background,
                move || {
                    done.send(()).expect("done");
                },
                || {},
            )
            .expect("sentinel");
            release.send(()).expect("release");
            completion
                .recv_timeout(Duration::from_secs(5))
                .expect("jobs settled");
            assert_eq!(snapshot.import_catalog_builds(), 0);
            assert!(receiver.try_recv().is_err());
        }
    }

    #[test]
    fn shutdown_guard_cancels_before_pool_shutdown_and_prevents_restart() {
        let host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
        let mut warmup = SdkWarmup::default();
        let guard = warmup.shutdown_guard();
        let token = warmup.cancellation.clone();
        drop(guard);
        assert!(token.is_cancelled());
        assert!(!warmup.claim(&host.snapshot()));
    }
}
