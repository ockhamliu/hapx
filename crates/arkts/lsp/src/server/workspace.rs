//! Connection-owned project slots. Activating a slot moves its entire mutable
//! context; pooled snapshots keep the revision guard of their original slot.

use super::*;
use crate::analysis::host::CloseOutcome;
use crate::project::scope::{
    AttachmentSource, DetachedReason, FileProject, FileScopes, canonical_identity as identity,
    resolve_file_project,
};

impl ServerState {
    pub(super) fn for_each_project(&mut self, mut action: impl FnMut(&mut Self)) {
        action(self);
        for index in 0..self.parked_projects.len() {
            std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
            action(self);
            std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
        }
    }

    fn member_candidate_bytes_per_project(&self, project_count: usize) -> usize {
        self.config
            .memory_budget()
            .member_candidates_bytes()
            .checked_div(project_count.max(1))
            .unwrap_or(0)
    }

    fn parse_cache_bytes_per_project(&self, project_count: usize) -> usize {
        self.config
            .memory_budget()
            .parse_cache_bytes()
            .checked_div(project_count.max(1))
            .unwrap_or(0)
    }

    fn module_loads_bytes_per_project(&self, project_count: usize) -> usize {
        self.config
            .memory_budget()
            .module_loads_bytes()
            .checked_div(project_count.max(1))
            .unwrap_or(0)
    }

    /// Project slots that can build a project-owned derived cache. The detached
    /// file service shares the connection but owns no project table, so it must
    /// not take a partition away from the attached project(s).
    fn attached_project_count(&self) -> usize {
        usize::from(self.project.scope.is_attached())
            + self
                .parked_projects
                .iter()
                .filter(|project| project.scope.is_attached())
                .count()
    }

    fn rebalance_member_candidate_budgets(&mut self) {
        let attached_projects = self.attached_project_count();
        let project_count = if attached_projects == 0 {
            self.parked_projects.len().saturating_add(1)
        } else {
            attached_projects
        };
        let member_bytes = self.member_candidate_bytes_per_project(project_count);
        let parse_bytes = self.parse_cache_bytes_per_project(project_count);
        let module_load_bytes = self.module_loads_bytes_per_project(project_count);
        let active = self.project.scope.is_attached() || attached_projects == 0;
        self.project
            .host
            .set_member_candidate_budget(if active { member_bytes } else { 0 });
        self.project
            .host
            .set_parse_cache_budget(if active { parse_bytes } else { 0 });
        self.project
            .host
            .set_module_load_budget(if active { module_load_bytes } else { 0 });
        for project in &mut self.parked_projects {
            let active = project.scope.is_attached() || attached_projects == 0;
            project
                .host
                .set_member_candidate_budget(if active { member_bytes } else { 0 });
            project
                .host
                .set_parse_cache_budget(if active { parse_bytes } else { 0 });
            project
                .host
                .set_module_load_budget(if active { module_load_bytes } else { 0 });
        }
    }

    fn rebind_document(&self, connection: &Connection, document: Document) -> Document {
        let external = connection.sender.client_uri(document.uri());
        let mut message = Message::Notification(lsp_server::Notification::new(
            "textDocument/didOpen".to_owned(),
            serde_json::json!({"textDocument":{"uri":external}}),
        ));
        let roots: Vec<_> = std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .filter(|project| project.scope.is_attached())
            .map(|project| {
                (
                    project.scope.root().to_path_buf(),
                    project.physical_root.clone(),
                )
            })
            .collect();
        let _ = connection.sender.normalize(&mut message, &roots);
        let uri = message_uri(&message).unwrap_or(external);
        document.with_uri(uri)
    }

    pub(super) fn workspace_status(&self) -> serde_json::Value {
        let contexts: Vec<_> = std::iter::once(&self.project).chain(&self.parked_projects).map(|project| {
            let snapshot = project.host.snapshot();
            // Published project inputs, not the provider's read count. These are
            // the logical per-slot sizes: two projects over one content may each
            // charge the same bytes, so the values overlap and must never be
            // summed as a physical total (that is `sharedInputs.unique_text_bytes`
            // / `unique_parse_bytes`).
            let inputs = snapshot.inputs().stats();
            serde_json::json!({
                "root": project.scope.root(),
                "mode": if project.scope.is_attached() { "project" } else { "detached" },
                "source": match &project.scope {
                    ProjectScope::Attached { source, .. } => Some(source.name()),
                    ProjectScope::Detached { .. } => None,
                },
                "sdkRoot": project.config.sdk_root,
                "compilerSettings": {
                    "strictNullChecks": project.host.compiler_settings().strict_null_checks(),
                    "source": project.host.compiler_settings().source(),
                    "issues": project.host.compiler_settings().issues(),
                },
                "revision": snapshot.revision,
                "configurationGeneration": snapshot.dependency_plan().generation().as_str(),
                "state": if project.host.build_in_flight() { "loading" } else if snapshot.project_inputs_complete() { "ready" } else { "partial" },
                "inputFiles": inputs.files,
                "logicalInputBytes": inputs.text_bytes,
            })
        }).collect();
        let paused: Vec<_> = self
            .paused_projects
            .values()
            .map(|root| {
                serde_json::json!({
                    "root": root,
                    // The one command that lifts the pause; spelled from the
                    // shared table so the status cannot advertise an id the
                    // handler does not serve.
                    "resumeCommand": commands::RELOAD_PROJECT,
                })
            })
            .collect();
        serde_json::json!({"mode": self.discovery_policy.mode().name(), "workspaceRoots": self.discovery.roots,
            "maxAutomaticProjects": self.discovery_policy.max_projects(), "coverage": self.discovery.coverage.name(),
            "coverageReason": self.discovery.coverage_reason, "contexts": contexts,
            "pausedProjects": paused,
            "watcher": match self.watcher_registration.state() {
                crate::server::watcher::WatcherRegistrationState::Registered => "registered",
                crate::server::watcher::WatcherRegistrationState::Pending => "pending",
                crate::server::watcher::WatcherRegistrationState::Released => "released",
                crate::server::watcher::WatcherRegistrationState::Unavailable => "unavailable",
                crate::server::watcher::WatcherRegistrationState::NotRequested => "not-requested",
            },
            "issues": self.discovery.issues.iter().map(|issue| issue.clause()).collect::<Vec<_>>(), "sharedInputs": self.shared_inputs.stats(), "sharedSdk": self.shared_sdk.stats(), "privateInputs": self.private_input_budget.stats()})
    }

    pub(super) fn observe_reload(&mut self, connection: &Connection) {
        let paths: std::collections::BTreeSet<_> = std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .flat_map(|project| project.host.snapshot().known_paths())
            .collect();
        // An explicit reload re-reads disk. The observed shared cache and each
        // project's published inputs are refreshed here, but only the reload's
        // own rediscovery/build publishes a client-visible commit: a synthetic
        // watcher batch for every known path would otherwise earn a diagnostic
        // refresh even when no file moved.
        self.shared_inputs.clear();
        // The active slot's own reload build re-reads disk; applying the
        // synthetic batch to it would move its revision before the reload's
        // rediscovery and swallow that commit. Parked slots have no build
        // coming, so their published inputs are refreshed here.
        let mut active = true;
        self.for_each_project(|state| {
            state.flush_watcher(connection, WatchFlushTrigger::Reload);
            if active {
                active = false;
                return;
            }
            let changes: Vec<WatchedChange> = paths
                .iter()
                .map(|path| state.observed_path(path))
                .filter(|path| state.project_watches(path))
                .map(|path| {
                    WatchedChange::new(path, crate::analysis::host::WatchedChangeKind::Changed)
                })
                .collect();
            if changes.is_empty() {
                return;
            }
            for change in &changes {
                if change.kind == crate::analysis::host::WatchedChangeKind::Deleted {
                    state.project.private_inputs.remove(&change.path);
                }
            }
            let report = state.project.host.apply_watched_changes(&changes);
            trace_load_gaps(
                &state.trace,
                "the reload observation",
                state.discovery.scope.root(),
                &report.load,
            );
            state.publish_revision();
        });
    }

    pub(super) fn observed_path(&self, path: &Path) -> PathBuf {
        let physical = identity(path);
        if let Some(logical) = self.project.path_aliases.borrow().logical(&physical) {
            return logical.to_path_buf();
        }
        if let Ok(relative) = physical.strip_prefix(&self.project.physical_sdk_root) {
            return self.project.config.sdk_root.join(relative);
        }
        if let Ok(relative) = physical.strip_prefix(&self.project.physical_root) {
            return self.project.scope.root().join(relative);
        }
        path.to_path_buf()
    }

    pub(super) fn project_watches(&self, path: &Path) -> bool {
        let path = crate::base_db::path_key(path);
        if std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .any(|project| project.host.compiler_settings().is_input(&path))
        {
            return true;
        }
        let snapshot = self.project.host.snapshot();
        if path.starts_with(&self.project.config.sdk_root)
            || snapshot.input_revision(&path).is_some()
            || self
                .project
                .config
                .deveco_root()
                .is_some_and(|root| path.starts_with(root))
        {
            return true;
        }
        let physical = identity(&path);
        let owner = std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .filter(|project| {
                project.scope.is_attached()
                    && (path.starts_with(project.scope.root())
                        || physical.starts_with(&project.physical_root))
            })
            .max_by_key(|project| project.scope.root().components().count());
        owner.is_some_and(|owner| {
            Arc::ptr_eq(&owner.current_revision, &self.project.current_revision)
        })
    }

    pub(super) fn project_deadlines(
        &mut self,
    ) -> (Option<WatchTick>, Option<WatchTick>, Option<WatchTick>) {
        let mut deadlines = (None, None, None);
        self.for_each_project(|state| {
            deadlines.0 = earliest(deadlines.0, state.watcher_deadline());
            deadlines.1 = earliest(deadlines.1, state.build_deadline());
            deadlines.2 = earliest(deadlines.2, state.preparation_deadline());
        });
        deadlines
    }

    pub(super) fn shutdown_projects(&mut self, connection: &Connection) {
        self.shared_inputs.clear();
        self.for_each_project(|state| {
            state.flush_watcher(connection, WatchFlushTrigger::Shutdown);
            state.project.host.abandon_project_build();
            state.project.host.retire_cache_admission();
            state.abandon_pending_reload(connection);
            state.abandon_deferred(connection);
            state.project.private_inputs.retain(&[]);
            if let Ok(mut cache) = state.project.semantic_tokens.lock() {
                cache.invalidate_all();
            }
        });
    }

    pub(super) fn load_workspace_projects(&mut self, connection: &Connection, policy: WatchPolicy) {
        for discovered in self.discovery.projects.clone() {
            if self.has_project(&discovered.root) || self.is_paused(&discovered.root) {
                continue;
            }
            self.add_project(
                connection,
                ProjectScope::Attached {
                    root: discovered.root,
                    source: discovered.source,
                },
                policy,
            );
        }
        if !std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .any(|project| !project.scope.is_attached())
        {
            // The connection keeps one file service beside its project slots:
            // a file outside every project must never be served with a
            // neighbour's semantic context. It starts with the session SDK;
            // once the last project consumer unloads and the slot has no
            // document, the unload replaces it with an SDK-free slot (issue
            // so an idle service does not pin a shared model.
            self.add_project(
                connection,
                ProjectScope::Detached {
                    root: self
                        .discovery
                        .roots
                        .first()
                        .cloned()
                        .unwrap_or_else(|| self.config.project_root.clone()),
                    reason: DetachedReason::NoProjectFound,
                },
                policy,
            );
        }
        self.initializing_workspace = false;
    }

    fn has_project(&self, root: &Path) -> bool {
        std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .any(|project| {
                project.scope.is_attached() && identity(project.scope.root()) == identity(root)
            })
    }

    fn add_project(
        &mut self,
        connection: &Connection,
        scope: ProjectScope,
        policy: WatchPolicy,
    ) -> bool {
        self.add_project_with_sdk(connection, scope, policy, true)
    }

    fn add_project_with_sdk(
        &mut self,
        connection: &Connection,
        scope: ProjectScope,
        policy: WatchPolicy,
        load_sdk: bool,
    ) -> bool {
        // An explicitly unloaded root stays paused until the caller resumes it;
        // automatic discovery and file-driven loading must not silently undo the
        // unload.
        if scope.is_attached() && self.is_paused(scope.root()) {
            return false;
        }
        if scope.is_attached() && !self.initializing_workspace {
            self.observe_reload(connection);
            self.shared_inputs.invalidate(scope.root());
        }
        let attached_projects = self.attached_project_count();
        let project_count = if scope.is_attached() {
            attached_projects.saturating_add(1)
        } else if attached_projects == 0 {
            1
        } else {
            attached_projects
        };
        let owns_cache = scope.is_attached() || attached_projects == 0;
        let member_candidate_bytes = self.member_candidate_bytes_per_project(project_count);
        let parse_cache_bytes = self.parse_cache_bytes_per_project(project_count);
        let module_loads_bytes = self.module_loads_bytes_per_project(project_count);
        let services = ProjectServices {
            inputs: self.shared_inputs.clone(),
            sdk: self.shared_sdk.clone(),
            raw_loader_io: self.raw_loader_io.clone(),
            private_input_budget: self.private_input_budget.clone(),
            semantic_cache: self.semantic_cache.clone(),
            inference_memo: self.inference_memo.clone(),
            parse_cache_bytes: if owns_cache { parse_cache_bytes } else { 0 },
            member_candidate_bytes: if owns_cache {
                member_candidate_bytes
            } else {
                0
            },
            module_loads_bytes: if owns_cache { module_loads_bytes } else { 0 },
        };
        match ProjectState::start(
            &self.config,
            &scope,
            policy,
            scope.is_attached(),
            load_sdk,
            &services,
        ) {
            Ok((project, _)) => {
                if let ProjectScope::Attached { root, source } = &scope {
                    if !self
                        .discovery
                        .projects
                        .iter()
                        .any(|project| identity(&project.root) == identity(root))
                    {
                        self.discovery
                            .projects
                            .push(crate::project::scope::DiscoveredProject {
                                root: root.clone(),
                                source: *source,
                            });
                    }
                    if !self.discovery.scope.is_attached() {
                        self.discovery.scope = scope.clone();
                    }
                    // A project loaded after the shared watcher was released
                    // re-opens the registration; otherwise this is a no-op.
                    self.rearm_watcher(connection);
                }
                self.parked_projects.push(project);
                self.rebalance_member_candidate_budgets();
                true
            }
            Err(error) => {
                trace(
                    &self.trace,
                    format!(
                        "project {} failed to initialize: {error}",
                        scope.root().display()
                    ),
                );
                false
            }
        }
    }

    pub(super) fn route_message(&mut self, connection: &Connection, message: &Message) {
        let Some(uri) = message_uri(message) else {
            if !self.project.scope.is_attached()
                || identity(self.project.scope.root()) != identity(self.discovery.scope.root())
            {
                let primary = self
                    .parked_projects
                    .iter()
                    .position(|project| {
                        project.scope.is_attached()
                            && identity(project.scope.root())
                                == identity(self.discovery.scope.root())
                    })
                    .or_else(|| {
                        self.parked_projects
                            .iter()
                            .position(|project| project.scope.is_attached())
                    });
                if let Some(index) = primary {
                    std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
                }
            }
            return;
        };
        let path = uri_to_path(&uri);
        let boundaries: Vec<_> = self
            .discovery
            .roots
            .iter()
            .map(|workspace| {
                let authorized = path
                    .as_ref()
                    .is_some_and(|path| identity(path).starts_with(identity(workspace)));
                if authorized {
                    self.discovery
                        .projects
                        .iter()
                        .filter(|project| {
                            project.source == AttachmentSource::Upward
                                && identity(workspace).starts_with(identity(&project.root))
                        })
                        .max_by_key(|project| project.root.components().count())
                        .map(|project| project.root.clone())
                        .unwrap_or_else(|| workspace.clone())
                } else {
                    workspace.clone()
                }
            })
            .collect();
        let scopes = FileScopes {
            workspace_roots: &boundaries,
            explicit_projects: self.discovery_policy.explicit_projects(),
        };
        // A declaration under a project's SDK root belongs to that project: it
        // is not a workspace file and must not be served by the detached file
        // service, which has no project table to answer from.
        let sdk_owner = path.as_ref().and_then(|path| {
            let path = identity(path);
            std::iter::once(&self.project)
                .chain(&self.parked_projects)
                .filter(|project| {
                    project.scope.is_attached() && path.starts_with(&project.physical_sdk_root)
                })
                .find(|project| {
                    Arc::ptr_eq(&project.current_revision, &self.project.current_revision)
                })
                .or_else(|| {
                    std::iter::once(&self.project)
                        .chain(&self.parked_projects)
                        .find(|project| {
                            project.scope.is_attached()
                                && path.starts_with(&project.physical_sdk_root)
                        })
                })
                .map(|project| project.scope.root().to_path_buf())
        });
        let resolution = path
            .as_ref()
            .map(|path| resolve_file_project(path, scopes, self.discovery_policy.mode()));
        let root = match (sdk_owner, resolution) {
            (Some(root), _) => Some(root),
            (None, Some(Ok(FileProject::Project { root, source }))) => {
                if !self.has_project(&root) {
                    let automatic = std::iter::once(&self.project).chain(&self.parked_projects)
                        .filter(|project| matches!(project.scope, ProjectScope::Attached { source, .. } if source != AttachmentSource::Explicit)).count();
                    let explicit = self
                        .discovery_policy
                        .explicit_projects()
                        .iter()
                        .any(|explicit| identity(explicit) == identity(&root));
                    if explicit || automatic < self.discovery_policy.max_projects() {
                        self.add_project(
                            connection,
                            ProjectScope::Attached {
                                root: root.clone(),
                                source,
                            },
                            self.watch_policy,
                        );
                    } else {
                        trace(
                            &self.trace,
                            format!(
                                "project {} exceeds automatic context limit {}; restart with --project-path for this root or a larger --max-projects; remove unused workspace folders to release contexts",
                                root.display(),
                                self.discovery_policy.max_projects()
                            ),
                        );
                    }
                }
                Some(root)
            }
            (None, None | Some(Ok(FileProject::Detached { .. }))) => None,
            (None, Some(Err(error))) => {
                trace(
                    &self.trace,
                    format!("project discovery for {} failed: {error}", uri),
                );
                None
            }
        };
        // An unloaded root is served by the detached service: opening a file
        // there must not quietly reload the project the caller paused.
        let root = root.filter(|root| !self.is_paused(root));
        let owns = |project: &ProjectState| match &root {
            Some(root) => {
                project.scope.is_attached() && identity(project.scope.root()) == identity(root)
            }
            None => !project.scope.is_attached(),
        };
        let destination = if owns(&self.project) {
            None
        } else {
            self.parked_projects.iter().position(owns)
        };
        if let Some(index) = destination {
            std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
        } else if !owns(&self.project) {
            // Refused automatic roots remain explicitly detached, never served
            // using a neighbouring project's semantic context.
            if let Some(index) = self
                .parked_projects
                .iter()
                .position(|project| !project.scope.is_attached())
            {
                std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
            }
        }
        // A newly discovered owner inherits the client's exact overlay and
        // version rather than reopening the disk generation.
        let mut transfers = Vec::new();
        let mut transfer_errors = Vec::new();
        for previous in &mut self.parked_projects {
            if let Some(document) =
                previous
                    .host
                    .snapshot()
                    .documents()
                    .into_iter()
                    .find(|document| {
                        document.uri() == uri
                            || uri_to_path(&connection.sender.client_uri(document.uri()))
                                .zip(path.clone())
                                .is_some_and(|(left, right)| identity(&left) == identity(&right))
                    })
            {
                let previous_uri = document.uri().to_owned();
                match previous.host.try_close(&previous_uri) {
                    CloseOutcome::Closed => {}
                    CloseOutcome::NotOpen => {
                        transfer_errors.push(format!(
                            "the overlay for {previous_uri} was not open before migration"
                        ));
                        continue;
                    }
                    CloseOutcome::Refused(error) => {
                        transfer_errors.push(format!(
                            "the overlay for {previous_uri} was not migrated because {error}"
                        ));
                        continue;
                    }
                }
                previous
                    .current_revision
                    .store(previous.host.revision(), Ordering::Release);
                let desynchronised = previous.desynchronised.remove(&previous_uri);
                transfers.push((
                    (*document).clone(),
                    desynchronised,
                    previous.private_inputs.clone(),
                    previous_uri,
                ));
            }
        }
        for error in transfer_errors.drain(..) {
            self.trace.emit_user_error(error);
        }
        for (document, desynchronised, source_inputs, previous_uri) in transfers {
            let original = document.clone();
            let document = self.rebind_document(connection, document);
            if let Err(error) = self.ensure_active_sdk() {
                self.trace.emit_user_error(format!(
                    "the document migration kept the previous generation because {error}"
                ));
                continue;
            }
            if let Err(error) = self.project.private_inputs.transfer(
                &source_inputs,
                &super::private_inputs::uri_key(&previous_uri),
                &super::private_inputs::uri_key(document.uri()),
                document.file_text(),
            ) {
                self.trace.emit_user_error(error.to_string());
                if let Some(previous) = self
                    .parked_projects
                    .iter_mut()
                    .find(|project| Arc::ptr_eq(&project.private_inputs, &source_inputs))
                {
                    if let Err(error) = previous.host.try_open_document(original) {
                        transfer_errors.push(format!(
                            "the previous overlay could not be restored after a transfer failure: \
                             {error}"
                        ));
                    }
                    if desynchronised {
                        previous.desynchronised.insert(previous_uri);
                    }
                }
                continue;
            }
            if desynchronised {
                self.project
                    .desynchronised
                    .insert(document.uri().to_owned());
            }
            if let Err(error) = self.project.host.try_open_document(document) {
                self.project
                    .private_inputs
                    .remove(&super::private_inputs::uri_key(&previous_uri));
                transfer_errors.push(format!(
                    "the document was not migrated because {error}; its private-input transfer \
                     was rolled back"
                ));
                continue;
            }
            self.project
                .current_revision
                .store(self.project.host.revision(), Ordering::Release);
        }
        for error in transfer_errors {
            self.trace.emit_user_error(error);
        }
    }
}

fn earliest(left: Option<WatchTick>, right: Option<WatchTick>) -> Option<WatchTick> {
    left.into_iter().chain(right).min()
}

fn message_uri(message: &Message) -> Option<String> {
    let params = match message {
        Message::Request(request) => &request.params,
        Message::Notification(notification) => &notification.params,
        Message::Response(_) => return None,
    };
    params
        .pointer("/textDocument/uri")
        .or_else(|| params.pointer("/data/uri"))
        .or_else(|| params.pointer("/location/uri"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

impl ServerState {
    pub(super) fn workspace_event(&mut self, connection: &Connection, message: &Message) -> bool {
        let Message::Notification(notification) = message else {
            return false;
        };
        if notification.method == "workspace/didChangeWatchedFiles"
            && let Ok(params) = serde_json::from_value::<lsp_types::DidChangeWatchedFilesParams>(
                notification.params.clone(),
            )
        {
            for path in params
                .changes
                .iter()
                .filter_map(|event| uri_to_path(event.uri.as_str()))
            {
                self.shared_inputs.invalidate(&path);
            }
        }
        let mut changed = Vec::new();
        match notification.method.as_str() {
            "workspace/didChangeWorkspaceFolders" => {
                let Ok(params) = serde_json::from_value::<lsp_types::DidChangeWorkspaceFoldersParams>(
                    notification.params.clone(),
                ) else {
                    trace(
                        &self.trace,
                        "invalid workspace/didChangeWorkspaceFolders parameters".to_owned(),
                    );
                    return true;
                };
                self.observe_reload(connection);
                let removed: Vec<_> = params
                    .event
                    .removed
                    .iter()
                    .filter_map(|folder| uri_to_path(folder.uri.as_str()))
                    .map(|path| identity(&path))
                    .collect();
                self.discovery
                    .roots
                    .retain(|root| !removed.contains(&identity(root)));
                self.discovery.roots.extend(
                    params
                        .event
                        .added
                        .iter()
                        .filter_map(|folder| uri_to_path(folder.uri.as_str())),
                );
                self.discovery.roots = normalize_roots(&self.discovery.roots);
                if params.event.added.is_empty() && params.event.removed.is_empty() {
                    return true;
                }
            }
            "workspace/didChangeWatchedFiles" => {
                let Ok(params) = serde_json::from_value::<lsp_types::DidChangeWatchedFilesParams>(
                    notification.params.clone(),
                ) else {
                    return false;
                };
                changed = params
                    .changes
                    .iter()
                    .filter_map(|event| uri_to_path(event.uri.as_str()))
                    .filter(|path| self.is_project_configuration_input(path))
                    .collect();
                if changed.is_empty() {
                    return false;
                }
            }
            "workspace/didChangeConfiguration" => {
                trace(
                    &self.trace,
                    "client settings acknowledged; discovery and SDK selection are fixed at initialize (restart to change them), while project compiler settings refresh from the watched tsconfig.json chain"
                        .to_owned(),
                );
                return true;
            }
            _ => return false,
        }
        self.replan(connection, &changed);
        notification.method == "workspace/didChangeWorkspaceFolders"
    }

    /// Whether one watched path can move a project's configuration identity.
    ///
    /// Only `build-profile.json5` moves the project/workspace plan at this
    /// layer; a module manifest is still rediscovered by the slot's own watcher
    /// batch. A `tsconfig.json`, one of its inherited bases, or the
    /// `package.json` that redirects a package base is the compiler-settings
    /// vocabulary: a base may have any file name, so the check reads the chain
    /// each project actually resolved instead of guessing from a suffix. A
    /// newly created `tsconfig.json` has no chain yet and is recognized by name
    /// so the next replan can adopt it.
    fn is_project_configuration_input(&self, path: &Path) -> bool {
        if path
            .file_name()
            .is_some_and(|name| name == "build-profile.json5" || name == "tsconfig.json")
        {
            return true;
        }
        std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .any(|project| project.host.compiler_settings().is_input(path))
    }

    /// Configuration files outside every effective workspace root that the
    /// resolved `tsconfig.json` chains referenced.
    ///
    /// The workspace globs are rooted at `self.discovery.roots`, not at each
    /// project root: an explicit project may live outside the client's
    /// workspace, and then its own root `tsconfig.json` and bases are outside
    /// every glob even though they are inside the project. The registration
    /// adds one relative watcher per existing parent directory. A missing
    /// parent directory has nothing to watch yet; its creation is still part of
    /// the config digest and a client-reported event refreshes it.
    pub(super) fn external_config_watch_paths(&self) -> Vec<PathBuf> {
        let workspace_roots = &self.discovery.roots;
        let mut paths: Vec<PathBuf> = std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .flat_map(|project| {
                project
                    .host
                    .compiler_settings()
                    .files()
                    .iter()
                    .filter(|path| {
                        !workspace_roots
                            .iter()
                            .any(|workspace| path.starts_with(workspace))
                    })
                    .cloned()
            })
            .filter(|path| path.parent().is_some_and(Path::is_dir))
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    fn replan(&mut self, connection: &Connection, changed: &[PathBuf]) {
        for path in changed {
            self.shared_inputs.invalidate(path);
        }
        // Retire only contexts whose authorization or own manifest changed.
        // Other contexts keep their revisions, SDK models and in-flight work.
        let invalid = |project: &ProjectState| {
            if !project.scope.is_attached() {
                return false;
            }
            let root = project.scope.root();
            let authorized = self
                .discovery_policy
                .explicit_projects()
                .iter()
                .any(|explicit| identity(explicit) == identity(root))
                || (self.discovery_policy.mode() != crate::config::DiscoveryMode::Explicit
                    && self.discovery.roots.iter().any(|workspace| {
                        identity(root).starts_with(identity(workspace))
                            || identity(workspace).starts_with(identity(root))
                    }));
            let explicit = [root.to_path_buf()];
            let usable = matches!(resolve_file_project(&root.join("__workspace_probe.ets"), FileScopes { workspace_roots: &[], explicit_projects: &explicit }, crate::config::DiscoveryMode::Explicit), Ok(FileProject::Project { root: found, .. }) if identity(&found) == identity(root));
            let settings_changed = changed
                .iter()
                .any(|path| project.host.compiler_settings().is_input(path));
            !authorized
                || !usable
                || settings_changed
                || changed
                    .iter()
                    .any(|path| identity(path).starts_with(identity(root)))
        };
        let mut all = std::mem::take(&mut self.parked_projects);
        let active_invalid = invalid(&self.project);
        let mut retired = Vec::new();
        let mut retained = Vec::new();
        for project in all.drain(..) {
            if invalid(&project) {
                retired.push(project);
            } else {
                retained.push(project);
            }
        }
        self.parked_projects = retained;
        if active_invalid {
            if let Some(index) = self
                .parked_projects
                .iter()
                .position(|project| !project.scope.is_attached())
            {
                std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
                retired.push(self.parked_projects.remove(index));
            } else if self.add_project_with_sdk(
                connection,
                ProjectScope::Detached {
                    root: self.config.project_root.clone(),
                    reason: DetachedReason::NoProjectFound,
                },
                self.watch_policy,
                false,
            ) {
                // A multi-project session normally has no idle detached slot
                // Retiring its last active project still needs a
                // replacement slot to serve the open documents.
                let index = self.parked_projects.len() - 1;
                std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
                retired.push(self.parked_projects.remove(index));
            }
        }
        let mut documents = Vec::new();
        for mut previous in retired {
            previous.current_revision.store(u64::MAX, Ordering::Release);
            previous.sdk_warmup.cancel();
            previous.host.retire_cache_admission();
            let overlay_paths: Vec<_> = previous
                .host
                .snapshot()
                .documents()
                .iter()
                .map(|document| super::private_inputs::uri_key(document.uri()))
                .collect();
            previous.private_inputs.retain(&overlay_paths);
            documents.extend(
                previous
                    .host
                    .snapshot()
                    .documents()
                    .into_iter()
                    .map(|document| {
                        (
                            (*document).clone(),
                            previous.desynchronised.contains(document.uri()),
                            previous.private_inputs.clone(),
                        )
                    }),
            );
            std::mem::swap(&mut self.project, &mut previous);
            self.project.host.abandon_project_build();
            self.abandon_pending_reload(connection);
            self.abandon_deferred(connection);
            for path in self.project.project_targets.iter().flatten() {
                if let Ok(uri) = crate::text::path_to_uri(path).parse::<lsp_types::Uri>() {
                    let params = lsp_types::PublishDiagnosticsParams::new(uri, Vec::new(), None);
                    let _ = connection.sender.send(Message::Notification(
                        lsp_server::Notification::new(
                            "textDocument/publishDiagnostics".to_owned(),
                            params,
                        ),
                    ));
                }
            }
            std::mem::swap(&mut self.project, &mut previous);
        }
        match resolve_workspace_scope(
            &self.discovery.roots,
            self.discovery.source,
            &self.discovery_policy,
        ) {
            Ok((_, report)) => {
                self.discovery = report;
                self.initializing_workspace = true;
                self.load_workspace_projects(connection, self.watch_policy);
            }
            Err(error) => trace(&self.trace, format!("workspace replan failed: {error}")),
        }
        for (document, desynchronised, source_inputs) in documents {
            let message = Message::Notification(lsp_server::Notification::new(
                "textDocument/didOpen".to_owned(),
                serde_json::json!({"textDocument":{"uri":connection.sender.client_uri(document.uri())}}),
            ));
            self.route_message(connection, &message);
            let previous_uri = document.uri().to_owned();
            let document = self.rebind_document(connection, document);
            let document_uri = document.uri().to_owned();
            if let Err(error) = self.ensure_active_sdk() {
                self.trace.emit_user_error(format!(
                    "the opened document kept the previous generation because {error}"
                ));
                continue;
            }
            if let Err(error) = self
                .project
                .host
                .preflight_document_retirement(&document_uri)
            {
                self.trace.emit_user_error(format!(
                    "the opened document kept the previous generation because {error}"
                ));
                continue;
            }
            self.project
                .private_inputs
                .transfer(
                    &source_inputs,
                    &super::private_inputs::uri_key(&previous_uri),
                    &super::private_inputs::uri_key(document.uri()),
                    document.file_text(),
                )
                .expect("migrating an admitted overlay cannot increase its payload charge");
            if let Err(error) = self.project.host.try_open_document(document) {
                self.project
                    .private_inputs
                    .remove(&super::private_inputs::uri_key(&previous_uri));
                self.trace.emit_user_error(format!(
                    "the opened document was not migrated because {error}; its private-input \
                     transfer was rolled back"
                ));
                continue;
            }
            if desynchronised {
                self.project.desynchronised.insert(document_uri);
            }
            self.publish_revision();
        }
        // Re-route retained detached overlays after a manifest appears.
        let documents: Vec<_> = std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .flat_map(|project| project.host.snapshot().documents())
            .collect();
        for document in documents {
            self.route_message(
                connection,
                &Message::Notification(lsp_server::Notification::new(
                    "textDocument/didOpen".to_owned(),
                    serde_json::json!({"textDocument":{"uri":connection.sender.client_uri(document.uri())}}),
                )),
            );
        }
        if !std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .any(|project| project.scope.is_attached())
        {
            self.shared_inputs.clear();
        }
        self.rebalance_member_candidate_budgets();
        report_discovery(&self.trace, &self.discovery);
        if let Some(request) = self.diagnostic_refresh.note_input_commit(
            RefreshSource::ReloadRediscovery,
            true,
            self.now(),
        ) {
            let _ = connection.sender.send(Message::Request(request));
        }
        self.release_watcher_if_idle(connection);
        self.release_idle_detached_sdk();
    }
}

/// The response body of one `arkts.unloadProject` command.
///
/// Counts are the report's evidence, not a performance claim: `released` is the
/// logical slot this command dropped, while the shared counters are measured
/// after the drop. A shared SDK model still listed under `liveModels` is pinned
/// by another slot or by an old snapshot the server no longer owns; it is not a
/// leak and the next look at the counters distinguishes the two cases.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UnloadReport {
    pub root: PathBuf,
    pub already_unloaded: bool,
    pub released_contexts: usize,
    pub migrated_documents: usize,
    pub remaining_contexts: usize,
    pub shared_inputs: crate::analysis::shared_inputs::SharedInputStats,
    pub shared_sdk: crate::analysis::shared_models::SharedSdkStats,
}

impl ServerState {
    /// Whether `root` was explicitly unloaded and not resumed since.
    pub(super) fn is_paused(&self, root: &Path) -> bool {
        self.paused_projects.contains_key(&identity(root))
    }

    fn attached_contexts(&self) -> usize {
        std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .filter(|project| project.scope.is_attached())
            .count()
    }

    /// Re-open the shared watched-file registration after the last project
    /// unloaded it.
    fn rearm_watcher(&mut self, connection: &Connection) {
        if self.watcher_registration.state()
            != crate::server::watcher::WatcherRegistrationState::Released
        {
            return;
        }
        self.watcher_registration.rearm();
        let external_config = self.external_config_watch_paths();
        if let Some(request) = self
            .watcher_registration
            .request_with_external(&external_config)
        {
            let _ = connection.sender.send(Message::Request(request));
        }
    }

    /// Close the shared watched-file registration when the last attached
    /// project left. Detached slots serve loose files, not a project watch, so
    /// they do not keep the registration alive.
    fn release_watcher_if_idle(&mut self, connection: &Connection) {
        if self.attached_contexts() > 0 {
            return;
        }
        if let Some(request) = self.watcher_registration.release() {
            let _ = connection.sender.send(Message::Request(request));
        }
    }

    /// Replace an idle detached service that still pins the session SDK with
    /// an SDK-free one after the last project consumer left.
    ///
    /// A detached slot with documents keeps its SDK: the documents are real
    /// consumers. A slot with none is replaced, so `SharedSdkModels` sees the
    /// last real consumer leave and the weak entry can be collected.
    fn release_idle_detached_sdk(&mut self) {
        if self.attached_contexts() > 0 {
            return;
        }
        if std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .any(|project| project.host.snapshot().document_count() > 0)
        {
            return;
        }
        self.clear_derived_caches_when_idle();
        if self.project.scope.is_attached() || !self.project.host.snapshot().sdk.is_available() {
            return;
        }
        let services = ProjectServices {
            inputs: self.shared_inputs.clone(),
            sdk: self.shared_sdk.clone(),
            raw_loader_io: self.raw_loader_io.clone(),
            private_input_budget: self.private_input_budget.clone(),
            semantic_cache: self.semantic_cache.clone(),
            inference_memo: self.inference_memo.clone(),
            parse_cache_bytes: self
                .parse_cache_bytes_per_project(self.parked_projects.len().saturating_add(1)),
            member_candidate_bytes: self
                .member_candidate_bytes_per_project(self.parked_projects.len().saturating_add(1)),
            module_loads_bytes: self
                .module_loads_bytes_per_project(self.parked_projects.len().saturating_add(1)),
        };
        let scope = self.project.scope.clone();
        if let Ok((replacement, _)) = ProjectState::start(
            &self.config,
            &scope,
            self.watch_policy,
            false,
            false,
            &services,
        ) {
            let old = std::mem::replace(&mut self.project, replacement);
            old.host.retire_cache_admission();
            drop(old);
        }
    }

    fn clear_derived_caches_when_idle(&mut self) {
        self.semantic_cache.clear();
        self.inference_memo.clear();
        self.project.host.set_module_load_budget(0);
        for project in &mut self.parked_projects {
            project.host.set_module_load_budget(0);
        }
    }

    fn has_detached_slot(&self) -> bool {
        std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .any(|project| !project.scope.is_attached())
    }

    /// The project root named by one command's owner hint.
    ///
    /// A loaded slot and a paused root are both resolvable: unload must be
    /// idempotent on a paused root, and reload must resume it. With no hint the
    /// command acts only when the session has exactly one attached project; a
    /// multi-project session gets a refusal naming the missing hint instead of
    /// an arbitrary victim.
    fn command_project_root(&self, uri: Option<&str>) -> Result<PathBuf, String> {
        let Some(uri) = uri else {
            let mut attached = std::iter::once(&self.project)
                .chain(&self.parked_projects)
                .filter(|project| project.scope.is_attached())
                .map(|project| project.scope.root().to_path_buf());
            let Some(root) = attached.next() else {
                return Err("no project is loaded; name one with arguments[0].uri".to_string());
            };
            if attached.next().is_some() {
                return Err(
                    "several projects are loaded; arguments[0].uri must name the project"
                        .to_string(),
                );
            }
            return Ok(root);
        };
        let path = crate::text::uri_to_path(uri)
            .ok_or_else(|| format!("argument `uri` = {uri} is not a file URI"))?;
        let path = identity(&path);
        let mut best: Option<(usize, PathBuf)> = None;
        for root in std::iter::once(&self.project)
            .chain(&self.parked_projects)
            .filter(|project| project.scope.is_attached())
            .map(|project| project.scope.root().to_path_buf())
        {
            if super::uri_is_within_project(uri, &root) {
                let depth = root.components().count();
                if best
                    .as_ref()
                    .is_none_or(|(best_depth, _)| depth > *best_depth)
                {
                    best = Some((depth, root));
                }
            }
        }
        for (key, root) in &self.paused_projects {
            if path.starts_with(key) {
                let depth = root.components().count();
                if best
                    .as_ref()
                    .is_none_or(|(best_depth, _)| depth > *best_depth)
                {
                    best = Some((depth, root.clone()));
                }
            }
        }
        best.map(|(_, root)| root).ok_or_else(|| {
            format!(
                "argument `uri` = {uri} does not name a loaded or paused project in this session"
            )
        })
    }

    /// The root an `arkts.reloadProject` hint names. Unlike unload, a missing
    /// hint keeps the historical single-project behavior: reload the active
    /// project when it is attached, otherwise the only attached project.
    pub(super) fn reload_target_root(&self, uri: Option<&str>) -> Result<PathBuf, String> {
        if uri.is_some() {
            return self.command_project_root(uri);
        }
        if self.project.scope.is_attached() {
            return Ok(self.project.scope.root().to_path_buf());
        }
        self.command_project_root(None)
    }

    /// Make the loaded slot for `root` the active one. Returns `false` when no
    /// slot serves it.
    pub(super) fn activate_project(&mut self, root: &Path) -> bool {
        let key = identity(root);
        if self.project.scope.is_attached() && identity(self.project.scope.root()) == key {
            return true;
        }
        let Some(index) = self.parked_projects.iter().position(|project| {
            project.scope.is_attached() && identity(project.scope.root()) == key
        }) else {
            return false;
        };
        std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
        true
    }

    /// Explicitly unload one project slot.
    ///
    /// The root is paused rather than forgotten: the discovery report still
    /// knows it, but automatic and file-driven loading skip it until
    /// [`resume_project_root`](Self::resume_project_root). Documents move to
    /// the detached service with their exact text, version and desynchronised
    /// mark, and the slot's private work is cancelled before it drops.
    pub(super) fn unload_project(
        &mut self,
        connection: &Connection,
        uri: Option<&str>,
    ) -> Result<UnloadReport, String> {
        let requested = self.command_project_root(uri)?;
        let key = identity(&requested);
        let spelling = self.paused_projects.get(&key).cloned().unwrap_or(requested);
        if self.is_paused(&spelling) && !self.has_project(&spelling) {
            return Ok(self.unload_report(spelling, true, 0, 0));
        }
        let active = self.project.scope.is_attached() && identity(self.project.scope.root()) == key;
        let parked = self.parked_projects.iter().position(|project| {
            project.scope.is_attached() && identity(project.scope.root()) == key
        });
        if !active && parked.is_none() {
            // The owner resolved a root that has no slot: a previous unload
            // already did the work, so the command is idempotent.
            return Ok(self.unload_report(spelling, true, 0, 0));
        }
        if !active {
            let index = parked.expect("a parked owner");
            std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
        }
        // Active is the project being unloaded. Keep one exact copy of each
        // overlay before the slot (and its host) drops.
        let documents = self.project.host.snapshot().documents();
        let transfers: Vec<_> = documents
            .into_iter()
            .map(|document| {
                let uri = document.uri().to_owned();
                (
                    (*document).clone(),
                    self.project.desynchronised.contains(&uri),
                    self.project.private_inputs.clone(),
                    uri,
                )
            })
            .collect();
        let overlay_paths: Vec<_> = transfers
            .iter()
            .map(|(_, _, _, uri)| super::private_inputs::uri_key(uri))
            .collect();
        if !self.has_detached_slot()
            && !self.add_project_with_sdk(
                connection,
                ProjectScope::Detached {
                    root: spelling.clone(),
                    reason: DetachedReason::ProjectUnloaded,
                },
                self.watch_policy,
                !transfers.is_empty(),
            )
        {
            return Err(format!(
                "the detached file service for {} could not be created",
                spelling.display()
            ));
        }
        // Release everything private this slot owns except the overlay text
        // that is being handed to the detached service.
        self.project.private_inputs.retain(&overlay_paths);
        self.project
            .current_revision
            .store(u64::MAX, Ordering::Release);
        self.project.sdk_warmup.cancel();
        self.project.host.abandon_project_build();
        self.abandon_pending_reload_because(
            connection,
            "the project was unloaded before its reload could finish; resume it with \
             `arkts.reloadProject`",
        );
        self.abandon_deferred_because(
            connection,
            "the project was unloaded before the inputs this request needs could be prepared",
        );
        retract_project_diagnostics(connection, &self.project.project_targets);
        let detached = self
            .parked_projects
            .iter()
            .position(|project| !project.scope.is_attached())
            .expect("the detached slot exists");
        std::mem::swap(&mut self.project, &mut self.parked_projects[detached]);
        let released = self.parked_projects.remove(detached);
        released.host.retire_cache_admission();
        drop(released);
        self.rebalance_member_candidate_budgets();
        self.paused_projects.insert(key.clone(), spelling.clone());
        if identity(self.discovery.scope.root()) == key {
            self.discovery.scope = self.project.scope.clone();
        }
        let migrated_documents = self.migrate_documents_to_active(connection, transfers);
        self.publish_revision();
        self.release_watcher_if_idle(connection);
        self.release_idle_detached_sdk();
        Ok(self.unload_report(spelling, false, 1, migrated_documents))
    }

    /// Resume a root a previous `arkts.unloadProject` paused.
    ///
    /// Returns `Ok(false)` when the root was not paused, so the caller can run
    /// the ordinary reload. A resumed project keeps the discovery source it was
    /// found with — the session's exploration mode is not changed by a pause.
    pub(super) fn resume_project_root(
        &mut self,
        connection: &Connection,
        root: &Path,
    ) -> Result<bool, String> {
        let key = identity(root);
        let Some(spelling) = self.paused_projects.remove(&key) else {
            return Ok(false);
        };
        let source = self
            .discovery
            .projects
            .iter()
            .find(|project| identity(&project.root) == key)
            .map(|project| project.source)
            .unwrap_or(AttachmentSource::Explicit);
        if !self.add_project(
            connection,
            ProjectScope::Attached {
                root: spelling.clone(),
                source,
            },
            self.watch_policy,
        ) {
            self.paused_projects.insert(key, spelling.clone());
            return Err(format!(
                "project {} could not be reloaded; its manifest is still unusable",
                spelling.display()
            ));
        }
        let index = self
            .parked_projects
            .iter()
            .position(|project| {
                project.scope.is_attached() && identity(project.scope.root()) == key
            })
            .expect("the resumed project was just pushed");
        std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
        self.migrate_documents_from_detached(connection, &key);
        self.publish_revision();
        Ok(true)
    }

    /// A detached slot starts without a shared SDK model; the first document
    /// routed into it loads one on demand. A project slot always has its model.
    pub(super) fn ensure_active_sdk(
        &mut self,
    ) -> Result<(), crate::analysis::host::GenerationPublishError> {
        if self.project.scope.is_attached() || self.project.host.snapshot().sdk.is_available() {
            return Ok(());
        }
        self.project.host.preflight_sdk_capacity()?;
        let sdk =
            self.shared_sdk
                .load(self.loader_io.as_ref(), &self.project.config.sdk_root, None);
        let project = Arc::clone(&self.project.host.snapshot().project);
        self.project.host.set_project_and_sdk(project, sdk)
    }

    fn migrate_documents_to_active(
        &mut self,
        connection: &Connection,
        transfers: Vec<(Document, bool, Arc<super::private_inputs::Lease>, String)>,
    ) -> usize {
        if !transfers.is_empty()
            && let Err(error) = self.ensure_active_sdk()
        {
            self.trace.emit_user_error(format!(
                "document migration kept the previous generation because {error}"
            ));
            return 0;
        }
        let mut migrated = 0;
        for (document, desynchronised, source_inputs, previous_uri) in transfers {
            let document = self.rebind_document(connection, document);
            let document_uri = document.uri().to_owned();
            if let Err(error) = self
                .project
                .host
                .preflight_document_retirement(&document_uri)
            {
                self.trace.emit_user_error(format!(
                    "the document was not migrated because {error}; private-input ownership and \
                     synchronisation state are unchanged"
                ));
                continue;
            }
            if self
                .project
                .private_inputs
                .transfer(
                    &source_inputs,
                    &super::private_inputs::uri_key(&previous_uri),
                    &super::private_inputs::uri_key(document.uri()),
                    document.file_text(),
                )
                .is_err()
            {
                self.trace.emit_user_error(
                    "the unloaded project's overlay could not be charged to the detached \
                     service; the document is closed instead of being served with lost text"
                        .to_string(),
                );
                continue;
            }
            if desynchronised {
                self.project.desynchronised.insert(document_uri.clone());
            }
            if let Err(error) = self.project.host.try_open_document(document) {
                self.project
                    .private_inputs
                    .remove(&super::private_inputs::uri_key(&previous_uri));
                if desynchronised {
                    self.project.desynchronised.remove(&document_uri);
                }
                self.trace.emit_user_error(format!(
                    "the document was not migrated because {error}; private-input ownership was \
                     rolled back"
                ));
                continue;
            }
            migrated += 1;
        }
        migrated
    }

    /// Move the documents under `key` out of the detached slots and back into
    /// the active resumed project.
    fn migrate_documents_from_detached(&mut self, connection: &Connection, key: &Path) -> usize {
        let mut transfers = Vec::new();
        let mut errors = Vec::new();
        for project in &mut self.parked_projects {
            if project.scope.is_attached() {
                continue;
            }
            let candidates: Vec<_> = project
                .host
                .snapshot()
                .documents()
                .into_iter()
                .filter(|document| {
                    uri_to_path(document.uri()).is_some_and(|path| identity(&path).starts_with(key))
                })
                .map(|document| (*document).clone())
                .collect();
            for document in candidates {
                let uri = document.uri().to_owned();
                match project.host.try_close(&uri) {
                    CloseOutcome::Closed => {}
                    CloseOutcome::NotOpen => {
                        errors.push(format!(
                            "the overlay for {uri} was not open and could not be migrated"
                        ));
                        continue;
                    }
                    CloseOutcome::Refused(error) => {
                        errors.push(format!(
                            "the overlay for {uri} was not migrated because {error}"
                        ));
                        continue;
                    }
                }
                let desynchronised = project.desynchronised.remove(&uri);
                project
                    .current_revision
                    .store(project.host.revision(), Ordering::Release);
                transfers.push((
                    document,
                    desynchronised,
                    project.private_inputs.clone(),
                    uri.clone(),
                ));
            }
            let remaining: Vec<_> = project
                .host
                .snapshot()
                .documents()
                .iter()
                .map(|document| super::private_inputs::uri_key(document.uri()))
                .collect();
            project.private_inputs.retain(&remaining);
        }
        for error in errors {
            self.trace.emit_user_error(error);
        }
        self.migrate_documents_to_active(connection, transfers)
    }

    fn unload_report(
        &self,
        root: PathBuf,
        already_unloaded: bool,
        released_contexts: usize,
        migrated_documents: usize,
    ) -> UnloadReport {
        UnloadReport {
            root,
            already_unloaded,
            released_contexts,
            migrated_documents,
            remaining_contexts: self.attached_contexts(),
            shared_inputs: self.shared_inputs.stats(),
            shared_sdk: self.shared_sdk.stats(),
        }
    }
}

/// Retract the diagnostics a slot last published for its check targets, so an
/// unloaded project does not leave client-side diagnostics behind.
fn retract_project_diagnostics(connection: &Connection, targets: &Option<Vec<PathBuf>>) {
    for path in targets.iter().flatten() {
        if let Ok(uri) = crate::text::path_to_uri(path).parse::<lsp_types::Uri>() {
            let params = lsp_types::PublishDiagnosticsParams::new(uri, Vec::new(), None);
            let _ = connection
                .sender
                .send(Message::Notification(lsp_server::Notification::new(
                    "textDocument/publishDiagnostics".to_owned(),
                    params,
                )));
        }
    }
}

pub(super) fn workspace_response(
    contexts: &[WorkspaceContext],
    cancels: &Cancellation,
    id: RequestId,
    params: &lsp_types::WorkspaceDiagnosticParams,
    sender: &Sender,
    trace_policy: Option<&TracePolicy>,
) -> Response {
    let owned: std::collections::BTreeSet<_> = contexts
        .iter()
        .flat_map(|context| context.snapshot.known_paths())
        .collect();
    let retired: Vec<_> = params
        .previous_result_ids
        .iter()
        .filter(|previous| {
            uri_to_path(previous.uri.as_str()).is_none_or(|path| !owned.contains(&path))
        })
        .collect();
    if let [context] = contexts
        && retired.is_empty()
    {
        return workspace_diagnostic_response(&WorkspacePull {
            snapshot: &context.snapshot,
            current_revision: &context.revision,
            cancels,
            project_targets: &context.targets,
            profile: context.profile,
            id,
            params,
            sender,
            trace: trace_policy,
            publication: &context.publication,
        });
    }
    let mut sink = WorkspaceProgressSink {
        sender: sender.clone(),
        work_done: params.work_done_progress_params.work_done_token.clone(),
        partial: params.partial_result_params.partial_result_token.clone(),
        work_done_ended: false,
    };
    sink.work_done(lsp_types::WorkDoneProgress::Begin(
        lsp_types::WorkDoneProgressBegin {
            title: "ArkTS workspace diagnostics".to_owned(),
            cancellable: Some(true),
            message: Some(format!("{} active contexts", contexts.len())),
            percentage: Some(0),
        },
    ));
    let mut per_project_sink = WorkspaceProgressSink {
        sender: sender.clone(),
        work_done: None,
        partial: sink.partial.clone(),
        work_done_ended: true,
    };
    let mut reports = Vec::new();
    let mut cancelled = false;
    for context in contexts {
        if cancels.is_cancelled(&id) {
            cancelled = true;
            break;
        }
        let outcome = routing::workspace_diagnostic_streaming(
            &context.snapshot,
            &context.targets,
            params,
            context.profile,
            sink.partial.is_some(),
            &mut per_project_sink,
            &|| cancels.is_cancelled(&id),
        );
        reports.extend(outcome.reports);
        cancelled |= outcome.cancelled;
        if cancelled {
            break;
        }
        if context
            .publication
            .lock()
            .expect("workspace publication state")
            .should_publish(
                outcome.completeness,
                context.revision.load(Ordering::Acquire),
            )
            && let Some(policy) = trace_policy
        {
            trace(policy, outcome.completeness.summary());
        }
    }
    if cancels.finish(&id) || cancelled {
        sink.end_work_done("workspace diagnostics: cancelled".to_owned());
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    if contexts
        .iter()
        .any(|context| stale_reason(&context.snapshot, &context.revision).is_some())
    {
        sink.end_work_done("workspace diagnostics: content changed".to_owned());
        return error_response(id, ErrorCode::ContentModified, "workspace context changed");
    }
    reports.extend(retired.into_iter().map(|previous| {
        lsp_types::WorkspaceDocumentDiagnosticReport::Full(
            lsp_types::WorkspaceFullDocumentDiagnosticReport {
                uri: previous.uri.clone(),
                version: None,
                full_document_diagnostic_report: lsp_types::FullDocumentDiagnosticReport {
                    result_id: Some("arkts:retired-context".to_owned()),
                    items: Vec::new(),
                },
            },
        )
    }));
    sink.end_work_done("workspace diagnostics: complete".to_owned());
    response_value(
        id,
        lsp_types::WorkspaceDiagnosticReportResult::Report(lsp_types::WorkspaceDiagnosticReport {
            items: reports,
        }),
    )
}

pub(super) enum WorkspaceParams {
    Diagnostics(lsp_types::WorkspaceDiagnosticParams),
    Symbols(lsp_types::WorkspaceSymbolParams, bool),
}

pub(super) fn workspace_query_response(
    contexts: &[WorkspaceContext],
    cancels: &Cancellation,
    id: RequestId,
    params: &WorkspaceParams,
    sender: &Sender,
    trace_policy: Option<&TracePolicy>,
) -> Response {
    let WorkspaceParams::Symbols(params, resolve) = params else {
        let WorkspaceParams::Diagnostics(params) = params else {
            unreachable!()
        };
        return workspace_response(contexts, cancels, id, params, sender, trace_policy);
    };
    let progress = WorkspaceSymbolProgress {
        sender: sender.clone(),
        work_done: params.work_done_progress_params.work_done_token.clone(),
        partial: params.partial_result_params.partial_result_token.clone(),
    };
    progress.begin();
    let mut symbols = Vec::new();
    // The catalog rows the query matched before the per-project bound, summed
    // over the attached projects. It is what makes a cut visible (
    // S8): the protocol has no isIncomplete flag, so the answer and the
    // work-done summary both say how many rows the bounded list represents.
    let mut matched = 0usize;
    for context in contexts.iter().filter(|context| context.attached) {
        if cancels.is_cancelled(&id) {
            break;
        }
        // The prepared entry: a generation the session's background preparation
        // installed, a build already in flight, or a moved generation the
        // request projects itself. An unready generation is an explicit refusal
        // — never a cold whole-project build on this worker and never a stale
        // list.
        match crate::features::workspace_symbol::workspace_symbol_answer_prepared(
            &context.snapshot,
            &params.query,
            *resolve,
        ) {
            Ok(prepared) => {
                // Counters make every answer attributable without relying on
                // wall time: a prepared hit adds a hit and no build, while a
                // joined or incremental answer also names its generation work.
                if let Some(policy) = trace_policy {
                    let waited_ms = u64::try_from(prepared.waited.as_millis()).unwrap_or(u64::MAX);
                    trace(
                        policy,
                        format!(
                            "workspace symbols answered from a {} catalog generation \
                             (catalog_builds={}, cache_hits={}, files_scanned={}, \
                             resident_bytes={}, files_reused={}, files_built={}, \
                             catalog_entries={}, waited_ms={waited_ms}, \
                             preparation={:?})",
                            match prepared.source {
                                crate::analysis::CatalogSource::Prewarmed => "prewarmed",
                                crate::analysis::CatalogSource::Joined => "joined",
                                crate::analysis::CatalogSource::Incremental => "incremental",
                            },
                            prepared.counters.builds,
                            prepared.counters.cache_hits,
                            prepared.counters.files_scanned,
                            prepared.counters.resident_bytes,
                            prepared.files_reused,
                            prepared.files_built,
                            prepared.catalog_entries,
                            prepared.preparation,
                        ),
                    );
                }
                matched = matched.saturating_add(prepared.answer.matched);
                symbols.extend(prepared.answer.symbols);
            }
            Err(refusal) => {
                if cancels.finish(&id) {
                    progress.end("workspace symbols: cancelled".to_owned());
                    return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
                }
                progress.end(format!("workspace symbols refused: {}", refusal.message));
                return error_response(id, ErrorCode::RequestFailed, &refusal.message);
            }
        }
    }
    if cancels.finish(&id) {
        progress.end("workspace symbols: cancelled".to_owned());
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    if contexts
        .iter()
        .any(|context| stale_reason(&context.snapshot, &context.revision).is_some())
    {
        progress.end("workspace symbols: the context changed".to_owned());
        return error_response(id, ErrorCode::ContentModified, "workspace context changed");
    }
    let limit = crate::analysis::symbol_catalog::DEFAULT_SYMBOL_LIMIT;
    if symbols.len() > limit {
        symbols.truncate(limit);
    }
    let bounded = symbols.len() < matched;
    let summary = if bounded {
        format!(
            "workspace symbols: {} result(s) of {} match(es), cut at the {limit}-result product \
             limit; refine the query to search the remaining declarations",
            symbols.len(),
            matched
        )
    } else {
        format!("workspace symbols: {} result(s)", symbols.len())
    };
    if bounded && let Some(policy) = trace_policy {
        trace(policy, summary.clone());
    }
    if progress.partial.is_some() {
        for chunk in symbols.chunks(WORKSPACE_SYMBOL_CHUNK) {
            progress.chunk(chunk);
        }
        progress.end(summary);
        response_value(id, Option::<lsp_types::WorkspaceSymbolResponse>::None)
    } else {
        progress.end(summary);
        response_value(
            id,
            Some(lsp_types::WorkspaceSymbolResponse::Nested(symbols)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::FsLoaderIo;

    /// The legal partial stream of `workspace/symbol`: chunks are
    /// `$/progress` notifications, and the request's terminal answer is still
    /// exactly one response.
    #[test]
    fn a_partial_token_streams_progress_chunks_not_extra_responses() {
        let (raw, receiver) = crossbeam_channel::unbounded();
        let sender: crate::server::outgoing::Sender = raw.into();
        let token = lsp_types::NumberOrString::String("partial".to_owned());
        let progress = WorkspaceSymbolProgress {
            sender,
            work_done: None,
            partial: Some(token.clone()),
        };
        progress.chunk(&[]);
        let message = receiver.try_recv().expect("one progress notification");
        match message {
            lsp_server::Message::Notification(notification) => {
                assert_eq!(notification.method, PROGRESS_METHOD);
                assert_eq!(notification.params["token"], serde_json::json!(token));
                assert_eq!(notification.params["value"], serde_json::json!([]));
            }
            other => panic!("a partial chunk is a notification, not a response: {other:?}"),
        }
        assert!(
            receiver.try_recv().is_err(),
            "no second response/notification is fabricated"
        );

        // Without the client's partial token the same call emits nothing.
        let (raw, receiver) = crossbeam_channel::unbounded();
        let sender: crate::server::outgoing::Sender = raw.into();
        let progress = WorkspaceSymbolProgress {
            sender,
            work_done: None,
            partial: None,
        };
        progress.chunk(&[]);
        assert!(
            receiver.try_recv().is_err(),
            "no partial stream was requested"
        );
    }

    fn fixture(root: &Path) -> PathBuf {
        let source = root.join("entry/src/main/ets/main.ets");
        std::fs::create_dir_all(source.parent().expect("source parent")).expect("source directory");
        std::fs::write(
            root.join("build-profile.json5"),
            "{ modules: [{ name: 'entry', srcPath: 'entry' }] }",
        )
        .expect("profile");
        std::fs::write(&source, "export const sameName = 1;\n").expect("source");
        source
    }

    fn session(root: &Path) -> (Connection, Connection, ServerState) {
        let config = ServerConfig::new(root.to_path_buf(), root.join("sdk"), root.join("cache"));
        let discovery = resolve_workspace_scope(
            &[root.to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
            &config.discovery(),
        )
        .expect("discovery")
        .1;
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .expect("state");
        state.load_workspace_projects(&server, WatchPolicy::default());
        (server, client, state)
    }

    fn message(path: &Path) -> Message {
        Message::Request(Request::new(
            10.into(),
            "textDocument/hover".to_owned(),
            serde_json::json!({"textDocument":{"uri":crate::text::path_to_uri(path)}}),
        ))
    }

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().expect("workspace fixture")
    }

    #[test]
    fn project_slots_route_by_uri_and_keep_overlay_and_revision_private() {
        let temp = temp();
        let a = fixture(&temp.path().join("a project"));
        let b = fixture(&temp.path().join("b"));
        let (server, _client, mut state) = session(temp.path());
        state.route_message(&server, &message(&a));
        let a_revision = state.project.current_revision.clone();
        let uri = crate::text::path_to_uri(&a);
        state
            .project
            .host
            .open_document(Document::new(&uri, 37, "export const unsaved = 42;"));
        state.publish_revision();
        state.route_message(&server, &message(&b));
        assert!(!Arc::ptr_eq(&a_revision, &state.project.current_revision));
        assert!(state.project.host.document(&uri).is_none());
        state.route_message(
            &server,
            &Message::Request(Request::new(
                11.into(),
                "completionItem/resolve".to_owned(),
                serde_json::json!({"data":{"uri":uri}}),
            )),
        );
        assert!(Arc::ptr_eq(&a_revision, &state.project.current_revision));
        assert_eq!(
            state
                .project
                .host
                .snapshot()
                .document(&uri)
                .expect("overlay")
                .version(),
            37
        );
        state.route_message(&server, &message(&temp.path().join("outside.ets")));
        assert!(!state.project.scope.is_attached());
        state.shutdown_projects(&server);
    }

    #[test]
    fn a_detached_file_service_does_not_halve_project_cache_partitions() {
        let temp = temp();
        let file = fixture(temp.path());
        let (server, _client, mut state) = session(temp.path());
        state.route_message(&server, &message(&file));
        assert!(state.project.scope.is_attached());
        let budget = state.config.memory_budget();
        let snapshot = state.project.host.snapshot();
        assert_eq!(
            snapshot.member_candidate_stats().budget_bytes,
            budget.member_candidates_bytes(),
            "the active project owns the whole member-candidate partition"
        );
        assert_eq!(
            snapshot.parse_cache().budget_bytes(),
            budget.parse_cache_bytes(),
            "the detached service does not divide the active parse partition"
        );
        assert_eq!(
            snapshot.module_load_cache_stats().budget_bytes,
            budget.module_loads_bytes(),
            "the detached service does not divide the active module-load partition"
        );
        state.shutdown_projects(&server);
    }

    #[test]
    fn manifest_creation_and_deletion_migrate_exact_open_text() {
        let temp = temp();
        let (server, _client, mut state) = session(temp.path());
        let file = temp.path().join("deep/project/entry/src/main/ets/main.ets");
        let uri = crate::text::path_to_uri(&file);
        state
            .project
            .host
            .open_document(Document::new(&uri, 9, "export const unsaved = 99;"));
        fixture(&temp.path().join("deep/project"));
        let profile = temp.path().join("deep/project/build-profile.json5");
        state.replan(&server, std::slice::from_ref(&profile));
        state.route_message(&server, &message(&file));
        assert!(state.project.scope.is_attached());
        assert_eq!(
            state
                .project
                .host
                .snapshot()
                .document(&uri)
                .expect("migrated")
                .version(),
            9
        );
        let old_revision = state.project.current_revision.clone();
        std::fs::remove_file(&profile).expect("remove profile");
        state.replan(&server, &[profile]);
        state.route_message(&server, &message(&file));
        assert!(!state.project.scope.is_attached());
        let snapshot = state.project.host.snapshot();
        let document = snapshot.document(&uri).expect("detached overlay");
        assert_eq!(document.version(), 9);
        assert_eq!(document.text(), "export const unsaved = 99;");
        assert_eq!(old_revision.load(Ordering::Acquire), u64::MAX);
        state.shutdown_projects(&server);
    }

    #[test]
    fn nested_project_is_not_enumerated_as_parent_code() {
        let temp = temp();
        let parent_file = fixture(temp.path());
        let child = temp.path().join("entry/src/main/ets/child");
        let child_file = fixture(&child);
        let (server, _client, mut state) = session(temp.path());
        state.route_message(&server, &message(&parent_file));
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(
            !state
                .project
                .host
                .snapshot()
                .known_paths()
                .contains(&child_file)
        );
        state.route_message(&server, &message(&child_file));
        assert_eq!(state.project.scope.root(), child);
        state.shutdown_projects(&server);
    }

    #[test]
    fn on_demand_budget_refuses_extra_automatic_context_but_explicit_roots_do_not_count() {
        let temp = temp();
        let a = fixture(&temp.path().join("a"));
        let b = fixture(&temp.path().join("b"));
        let c = fixture(&temp.path().join("c"));
        let policy = crate::config::DiscoveryConfig::new(
            crate::config::DiscoveryMode::OnDemand,
            0,
            1,
            vec![temp.path().join("a")],
        )
        .expect("policy");
        let config = ServerConfig::new(
            temp.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_discovery(policy.clone());
        let discovery = resolve_workspace_scope(
            &[temp.path().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
            &policy,
        )
        .expect("discovery")
        .1;
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .expect("state");
        state.load_workspace_projects(&server, WatchPolicy::default());
        state.route_message(&server, &message(&a));
        assert!(state.project.scope.is_attached());
        state.route_message(&server, &message(&b));
        assert!(state.project.scope.is_attached());
        state.route_message(&server, &message(&c));
        assert!(!state.project.scope.is_attached());
        assert!(client.receiver.try_iter().any(|message| matches!(message, Message::Notification(notification) if notification.params.to_string().contains("automatic context limit 1"))));
        state.shutdown_projects(&server);
    }

    #[test]
    fn reconfiguring_one_root_preserves_peer_configuration_sdk_and_revision() {
        let temp = temp();
        let a = fixture(&temp.path().join("a"));
        let b = fixture(&temp.path().join("b"));
        let (server, _client, mut state) = session(temp.path());
        state.route_message(&server, &message(&b));
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        let revision = state.project.current_revision.clone();
        let before = state.project.host.snapshot();
        let generation = before.dependency_plan().generation().clone();
        state.route_message(&server, &message(&a));
        let other_sdk = state.project.host.snapshot().sdk.clone();
        // No installed SDK exists here, and a missing root is not cached: each
        // project observes its own empty model rather than a fabricated shared
        // one. The same-root sharing case is covered by
        // `an_sdk_observation_publishes_one_new_model_to_every_project_consumer`.
        assert!(!Arc::ptr_eq(&before.sdk, &other_sdk));
        let profile = temp.path().join("a/build-profile.json5");
        std::fs::write(&profile, "{ app: { products: [{ name: 'changed', compatibleSdkVersion: 12, compileSdkVersion: 14, targetSdkVersion: 13 }] }, modules: [{ name: 'entry', srcPath: 'entry' }] }").expect("changed profile");
        state.replan(&server, &[profile]);
        state.route_message(&server, &message(&b));
        assert!(Arc::ptr_eq(&revision, &state.project.current_revision));
        let after = state.project.host.snapshot();
        assert!(Arc::ptr_eq(&before.sdk, &after.sdk));
        assert_eq!(&generation, after.dependency_plan().generation());
        assert_eq!(before.revision, after.revision);
        state.shutdown_projects(&server);
    }

    #[test]
    fn a_subdirectory_workspace_uses_its_enclosing_project_without_authorizing_siblings() {
        let temp = temp();
        let source = fixture(temp.path());
        let workspace = source.parent().expect("workspace");
        let config = ServerConfig::new(
            workspace.to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let discovery = resolve_workspace_scope(
            &[workspace.to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
            &config.discovery(),
        )
        .expect("enclosing discovery")
        .1;
        assert_eq!(discovery.scope.root(), temp.path());
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .expect("state");
        state.load_workspace_projects(&server, WatchPolicy::default());
        state.route_message(&server, &message(&source));
        assert!(state.project.scope.is_attached());
        state.route_message(&server, &message(&temp.path().join("sibling.ets")));
        assert!(!state.project.scope.is_attached());
        state.shutdown_projects(&server);
    }

    #[derive(Debug)]
    struct CountedFiles(Mutex<Vec<PathBuf>>);
    impl LoaderIo for CountedFiles {
        fn canonical_dir(&self, path: &Path) -> Option<PathBuf> {
            FsLoaderIo.canonical_dir(path)
        }
        fn file_size(&self, path: &Path) -> Option<u64> {
            FsLoaderIo.file_size(path)
        }
        fn read_text(&self, path: &Path) -> Result<Arc<str>, crate::base_db::InputError> {
            self.0.lock().unwrap().push(path.to_path_buf());
            FsLoaderIo.read_text(path)
        }
        fn read_dir_page(
            &self,
            path: &Path,
            limit: usize,
            after: Option<&crate::base_db::DirCursor>,
        ) -> Result<crate::base_db::DirPage, crate::base_db::InputError> {
            FsLoaderIo.read_dir_page(path, limit, after)
        }
    }

    #[derive(Debug)]
    struct CommonSdk(PathBuf);
    impl crate::project::environment::ProjectEnvironmentResolver for CommonSdk {
        fn resolve(
            &self,
            root: &Path,
        ) -> Result<crate::project::environment::ProjectEnvironment, String> {
            Ok(crate::project::environment::ProjectEnvironment {
                sdk_root: self.0.clone(),
                deveco_root: None,
                cache_root: root.join(".cache"),
            })
        }
    }

    fn settle_projects(state: &mut ServerState, connection: &Connection) {
        while std::iter::once(&state.project)
            .chain(&state.parked_projects)
            .any(|project| project.host.build_in_flight())
        {
            state.for_each_project(|state| {
                state.advance_project_build(connection);
            });
        }
    }

    fn labels(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<String> {
        crate::features::completion::completion(snapshot, uri, lsp_types::Position::new(2, 2))
            .into_iter()
            .map(|item| item.filter_text.unwrap_or(item.label))
            .collect()
    }

    #[test]
    fn shared_sdk_observations_update_peers_preserve_pins_and_keep_project_configuration_private() {
        use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SDK_API_REL, SdkFixture};
        const SOURCE: &str =
            "import { Context } from '@ohos.context';\nconst x: Context = new Context();\nx.";
        let temp = temp();
        let a_root = temp.path().join("a");
        let b_root = temp.path().join("b");
        let sdk = temp.path().join("sdk");
        let fixture = SdkFixture::new()
            .project_file(PAGE_REL, SOURCE)
            .declaration(
                "@ohos.context",
                "export class Context { oldMember(): void; }\n",
            );
        fixture.materialize_at(&a_root, &sdk).unwrap();
        fixture.materialize_at(&b_root, &sdk).unwrap();
        // The same installed SDK under a different effective product/config:
        // the raw model may be shared, the filtered configuration may not.
        std::fs::write(
            a_root.join("build-profile.json5"),
            "{ app: { products: [{ name: 'tablet', compileSdkVersion: '14',              compatibleSdkVersion: '12', targetSdkVersion: '13' }] }, modules:              [{ name: 'entry', srcPath: 'entry' }] }",
        )
        .unwrap();
        let unique_b = b_root.join("entry/src/main/ets/only-b.ets");
        std::fs::write(&unique_b, "export const oldB = 1;\n").unwrap();
        let config = ServerConfig::new(
            temp.path().to_path_buf(),
            sdk.clone(),
            temp.path().join("cache"),
        )
        .with_workspace_roots(vec![a_root.clone(), b_root.clone()])
        .with_project_environment_resolver(Arc::new(CommonSdk(sdk.clone())));
        let discovery = resolve_workspace_scope(
            config.workspace_roots(),
            WorkspaceSource::WorkspaceFolders,
            &config.discovery(),
        )
        .unwrap()
        .1;
        let counted = Arc::new(CountedFiles(Mutex::new(Vec::new())));
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            counted.clone(),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .unwrap();
        state.load_workspace_projects(&server, WatchPolicy::default());
        settle_projects(&mut state, &server);
        let a = a_root.join(PAGE_REL);
        let b = b_root.join(PAGE_REL);
        let a_uri = crate::text::path_to_uri(&a);
        let b_uri = crate::text::path_to_uri(&b);
        state.route_message(&server, &message(&a));
        state
            .project
            .host
            .open_document(Document::new(&a_uri, 7, SOURCE));
        let a_before = state.project.host.snapshot();
        state.route_message(&server, &message(&b));
        state
            .project
            .host
            .open_document(Document::new(&b_uri, 8, SOURCE));
        let b_before = state.project.host.snapshot();
        let declaration = sdk.join(SDK_API_REL).join("@ohos.context.d.ts");
        let parsed_a = a_before.parse_file(&declaration).unwrap();
        let parsed_b = b_before.parse_file(&declaration).unwrap();
        assert!(Arc::ptr_eq(&parsed_a.output, &parsed_b.output));
        assert!(!Arc::ptr_eq(&parsed_a, &parsed_b));
        // The raw SDK model is a process fact: the two projects share the same
        // immutable model while their parsed wrappers, overlays and effective
        // configuration stay private.
        assert!(Arc::ptr_eq(&a_before.sdk, &b_before.sdk));
        let shared = state.shared_sdk.stats();
        assert_eq!(shared.loads, 1, "{shared:?}");
        assert_eq!(shared.entries, 1, "{shared:?}");
        assert!(shared.hits >= 1, "{shared:?}");
        assert_eq!(
            counted
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|path| identity(path) == identity(&declaration))
                .count(),
            1
        );
        assert!(labels(&b_before, &b_uri).contains(&"oldMember".to_owned()));
        std::fs::write(
            &declaration,
            "export class Context { freshMember(): void; }\n",
        )
        .unwrap();
        std::fs::write(&unique_b, "export const freshB = 2;\n").unwrap();
        assert!(labels(&b_before, &b_uri).contains(&"oldMember".to_owned()));
        state.route_message(&server, &message(&a));
        state.observe_reload(&server);
        state.reload_project(&server).unwrap();
        settle_projects(&mut state, &server);
        state.route_message(&server, &message(&b));
        let b_after = state.project.host.snapshot();
        assert!(b_after.text_for_path(&unique_b).unwrap().contains("freshB"));
        assert!(b_before.text_for_path(&unique_b).unwrap().contains("oldB"));
        assert!(labels(&b_after, &b_uri).contains(&"freshMember".to_owned()));
        assert!(!labels(&b_after, &b_uri).contains(&"oldMember".to_owned()));
        assert!(labels(&b_before, &b_uri).contains(&"oldMember".to_owned()));
        std::fs::write(
            &declaration,
            "export class Context { watchedMember(): void; }\n",
        )
        .unwrap();
        let event = lsp_server::Notification::new(
            "workspace/didChangeWatchedFiles".to_owned(),
            serde_json::json!({"changes":[{"uri":crate::text::path_to_uri(&identity(&declaration)),"type":2}]}),
        );
        assert!(!state.workspace_event(&server, &Message::Notification(event.clone())));
        state.for_each_project(|state| {
            state.enqueue_watched(&server, &event);
            state.flush_watcher(&server, WatchFlushTrigger::Barrier);
        });
        settle_projects(&mut state, &server);
        let mut watched_models = Vec::new();
        for (path, uri) in [(&a, &a_uri), (&b, &b_uri)] {
            state.route_message(&server, &message(path));
            let current = state.project.host.snapshot();
            assert!(labels(&current, uri).contains(&"watchedMember".to_owned()));
            assert!(!labels(&current, uri).contains(&"freshMember".to_owned()));
            watched_models.push(Arc::clone(&current.sdk));
        }
        assert!(Arc::ptr_eq(&watched_models[0], &watched_models[1]));
        assert!(labels(&b_after, &b_uri).contains(&"freshMember".to_owned()));
        let peer_revision = state.project.current_revision.clone();
        let peer_sdk = state.project.host.snapshot().sdk.clone();
        let peer_generation = b_after.dependency_plan().generation().clone();
        let profile = a_root.join("build-profile.json5");
        for (product, compile, compatible, target) in
            [("phone", 12, 11, 13), ("tablet", 14, 12, 14)]
        {
            std::fs::write(&profile, format!("{{app:{{products:[{{name:'{product}',compileSdkVersion:'{compile}',compatibleSdkVersion:'{compatible}',targetSdkVersion:'{target}'}}]}},modules:[{{name:'entry',srcPath:'entry',targets:[{{name:'default',applyToProducts:['{product}']}}]}}]}}")).unwrap();
            let expected =
                ProjectModel::discover_with_error(&a_root).expect("matrix profile must be usable");
            assert_ne!(expected.config_digest, b_after.project.config_digest);
            state.replan(&server, std::slice::from_ref(&profile));
            settle_projects(&mut state, &server);
            state.route_message(&server, &message(&b));
            let peer = state.project.host.snapshot();
            assert!(Arc::ptr_eq(&peer_revision, &state.project.current_revision));
            assert!(Arc::ptr_eq(&peer_sdk, &peer.sdk));
            assert_eq!(peer_generation, *peer.dependency_plan().generation());
            state.route_message(&server, &message(&a));
            let configured = state.project.host.snapshot();
            assert_eq!(
                identity(&configured.project.root),
                identity(&a_root),
                "{}",
                state.workspace_status()
            );
            assert_ne!(
                configured.project.config_digest,
                peer.project.config_digest,
                "{}",
                state.workspace_status()
            );
            assert_ne!(
                configured.parse_file(&a).unwrap().key.config,
                peer.parse_file(&b).unwrap().key.config
            );
        }
        let c_root = temp.path().join("c");
        fixture.materialize_at(&c_root, &sdk).unwrap();
        std::fs::write(
            &declaration,
            "export class Context { thirdMember(): void; }\n",
        )
        .unwrap();
        state.add_project(
            &server,
            ProjectScope::Attached {
                root: c_root.clone(),
                source: AttachmentSource::Upward,
            },
            WatchPolicy::default(),
        );
        settle_projects(&mut state, &server);
        state.route_message(&server, &message(&b));
        assert!(labels(&state.project.host.snapshot(), &b_uri).contains(&"thirdMember".to_owned()));
        assert!(labels(&b_before, &b_uri).contains(&"oldMember".to_owned()));
        state.shutdown_projects(&server);
        assert_eq!(state.shared_inputs.stats().cache_owned_bytes, 0);
        assert!(state.shared_inputs.stats().externally_retained_text_bytes > 0);
    }

    #[test]
    fn an_sdk_observation_publishes_one_new_model_to_every_project_consumer() {
        let temp = temp();
        let a_root = temp.path().join("a");
        let b_root = temp.path().join("b");
        let a = fixture(&a_root);
        let b = fixture(&b_root);
        for (root, device, product) in [
            (&a_root, "phone", "phoneProduct"),
            (&b_root, "tablet", "tabletProduct"),
        ] {
            std::fs::create_dir_all(root.join("entry/src/main")).unwrap();
            std::fs::write(
                root.join("entry/src/main/module.json5"),
                format!("{{module:{{name:'entry',deviceTypes:['{device}']}}}}"),
            )
            .unwrap();
            std::fs::write(
                root.join("build-profile.json5"),
                format!(
                    "{{app:{{products:[{{name:'{product}',compileSdkVersion:'14',compatibleSdkVersion:'12',targetSdkVersion:'13'}}]}},modules:[{{name:'entry',srcPath:'entry'}}]}}"
                ),
            )
            .unwrap();
        }
        let sdk = temp.path().join("sdk");
        let ambient = sdk.join("default/openharmony/ets/component/ambient.d.ts");
        std::fs::create_dir_all(ambient.parent().expect("SDK component dir")).unwrap();
        std::fs::write(&ambient, "declare const OldAmbient: string;\n").unwrap();
        let (server, _client, mut state) = session(temp.path());
        settle_projects(&mut state, &server);
        let mut old = Vec::new();
        state.for_each_project(|project| {
            if project.project.scope.is_attached() {
                let snapshot = project.project.host.snapshot();
                old.push((
                    Arc::clone(&snapshot.sdk),
                    snapshot.project.effective.modules["entry"]
                        .device_types
                        .clone(),
                    snapshot.project.config_digest.clone(),
                ));
            }
        });
        assert_eq!(old.len(), 2);
        assert!(Arc::ptr_eq(&old[0].0, &old[1].0));
        assert!(old[0].0.ambient_index().get("OldAmbient").is_some());
        assert_ne!(old[0].1, old[1].1);
        assert_ne!(old[0].2, old[1].2);
        assert_eq!(state.shared_sdk.stats().loads, 1);

        std::fs::write(&ambient, "declare const FreshAmbient: string;\n").unwrap();
        let event = lsp_server::Notification::new(
            "workspace/didChangeWatchedFiles".to_owned(),
            serde_json::json!({"changes":[{"uri":crate::text::path_to_uri(&identity(&ambient)),"type":2}]}),
        );
        assert!(!state.workspace_event(&server, &Message::Notification(event.clone())));
        state.for_each_project(|state| {
            state.enqueue_watched(&server, &event);
            state.flush_watcher(&server, WatchFlushTrigger::Barrier);
        });
        settle_projects(&mut state, &server);
        let mut fresh = Vec::new();
        state.for_each_project(|project| {
            if project.project.scope.is_attached() {
                fresh.push(Arc::clone(&project.project.host.snapshot().sdk));
            }
        });
        assert_eq!(fresh.len(), 2);
        assert!(Arc::ptr_eq(&fresh[0], &fresh[1]));
        assert!(!Arc::ptr_eq(&fresh[0], &old[0].0));
        assert!(fresh[0].ambient_index().get("FreshAmbient").is_some());
        assert!(fresh[0].ambient_index().get("OldAmbient").is_none());
        assert!(
            old[0].0.ambient_index().get("OldAmbient").is_some(),
            "the pre-observation snapshot keeps its pinned model"
        );
        assert_eq!(state.shared_sdk.stats().loads, 2);
        state.route_message(&server, &message(&a));
        assert!(Arc::ptr_eq(&state.project.host.snapshot().sdk, &fresh[0]));
        state.route_message(&server, &message(&b));
        assert!(Arc::ptr_eq(&state.project.host.snapshot().sdk, &fresh[0]));
        state.shutdown_projects(&server);
    }

    #[test]
    fn a_corrupt_workspace_root_is_reported_without_replacing_its_healthy_peer() {
        let temp = temp();
        let good = temp.path().join("good");
        let source = fixture(&good);
        let bad = temp.path().join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("build-profile.json5"), "{modules:").unwrap();
        let config = ServerConfig::new(
            temp.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_workspace_roots(vec![bad.clone(), good.clone()]);
        let report = resolve_workspace_scope(
            config.workspace_roots(),
            WorkspaceSource::WorkspaceFolders,
            &config.discovery(),
        )
        .unwrap()
        .1;
        assert_eq!(report.issues.len(), 1);
        assert!(report.issues[0].path.starts_with(&bad));
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            report,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .unwrap();
        state.load_workspace_projects(&server, WatchPolicy::default());
        state.route_message(&server, &message(&source));
        assert_eq!(identity(state.project.scope.root()), identity(&good));
        state.route_message(&server, &message(&bad.join("loose.ets")));
        assert!(!state.project.scope.is_attached());
        state.route_message(&server, &message(&source));
        assert_eq!(identity(state.project.scope.root()), identity(&good));
        state.shutdown_projects(&server);
    }

    fn bounded_result(client: &Connection, id: i32) -> serde_json::Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let message = client
                .receiver
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("bounded protocol response");
            if let Message::Response(response) = message
                && response.id == RequestId::from(id)
            {
                return response
                    .response_result
                    .expect("successful protocol response");
            }
        }
    }

    #[test]
    fn an_alternate_overlay_cannot_reuse_another_winners_negative_member_candidates() {
        let temp = temp();
        let file = fixture(temp.path());
        let (server, _client, mut state) = session(temp.path());
        state.route_message(&server, &message(&file));
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        let first_uri = crate::text::path_to_uri(&file);
        let second_uri = first_uri.replace("main.ets", "%6Dain.ets");
        let first = "class C { first(): void {} }\nconst x = new C();\nx.first();\n";
        let second = "class C { second(): void {} }\nconst x = new C();\nx.second();\n";
        state
            .project
            .host
            .open_document(Document::new(&first_uri, 1, first));
        state
            .project
            .host
            .open_document(Document::new(&second_uri, 2, second));
        let base = state.project.host.snapshot();
        let base_identity = base.member_candidate_overlay_identity();
        let cell = base.member_candidate_cell();
        cell.use_background_preparation();
        assert!(cell.prepare_generation(&base, || true));
        assert!(
            base.member_candidate_paths("second")
                .is_some_and(|paths| paths.is_empty())
        );
        let preferred = base.clone().with_document_uri(Some(&second_uri));
        assert_ne!(base_identity, preferred.member_candidate_overlay_identity());
        assert_eq!(
            base_identity,
            base.clone()
                .with_document_uri(Some(&first_uri))
                .member_candidate_overlay_identity()
        );
        assert!(preferred.member_candidate_paths("second").is_none());
        let position = lsp_types::Position::new(2, 3);
        let optimized =
            crate::features::references::references(&preferred, &second_uri, position, true);
        let oracle = preferred.with_member_candidate_limits(
            crate::analysis::member_candidates::MemberCandidateLimits::new(0),
        );
        let exact = crate::features::references::references(&oracle, &second_uri, position, true);
        assert!(!exact.is_empty(), "alias member references oracle");
        assert_eq!(optimized, exact);
        state.shutdown_projects(&server);
    }

    fn protocol_session(
        root: &Path,
        folders: &[&Path],
    ) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
        use arkts_lsp_test_support::protocol;
        let config = ServerConfig::new(root.to_path_buf(), root.join("sdk"), root.join("cache"));
        let (server, client) = Connection::memory();
        let handle =
            std::thread::spawn(move || crate::server::run_connection(server.into_raw(), config));
        client.sender.send(protocol::request(1, "initialize", serde_json::json!({
            "capabilities": {}, "workspaceFolders": folders.iter().map(|root| serde_json::json!({"uri":crate::text::path_to_uri(root),"name":"test"})).collect::<Vec<_>>()
        }))).expect("initialize");
        let result = bounded_result(&client, 1);
        assert_eq!(
            result["capabilities"]["workspace"]["workspaceFolders"]["supported"],
            true
        );
        assert_eq!(
            result["capabilities"]["workspaceSymbolProvider"]["resolveProvider"], true,
            "both served workspace-symbol requests are advertised"
        );
        client
            .sender
            .send(protocol::initialized())
            .expect("initialized");
        (client, handle)
    }

    #[cfg(unix)]
    #[test]
    fn mixed_symlink_uris_preserve_module_context_locations_edits_and_two_open_versions() {
        use arkts_lsp_test_support::protocol;
        let temp = temp();
        let a_root = temp.path().join("actual-a");
        let b_root = temp.path().join("actual-b");
        let a = fixture(&a_root);
        let b = fixture(&b_root);
        let a_alias = temp.path().join("alias-a");
        let b_alias = temp.path().join("alias-b");
        std::os::unix::fs::symlink(&a_root, &a_alias).expect("alias a");
        std::os::unix::fs::symlink(&b_root, &b_alias).expect("alias b");
        let helper = a.parent().unwrap().join("helper.ets");
        std::fs::write(
            &helper,
            "export function imported(): number { return 1; }\n",
        )
        .expect("helper");
        let source =
            "import { imported } from './helper';\nconst localName = imported();\nlocalName;\n";
        let a_uri = crate::text::path_to_uri(&a);
        let b_uri = crate::text::path_to_uri(&b);
        let (client, handle) = protocol_session(temp.path(), &[&a_alias, &b_alias, &a_root]);
        client
            .sender
            .send(protocol::did_open(&a_uri, 31, source))
            .expect("open canonical a");
        client
            .sender
            .send(protocol::did_open(
                &b_uri,
                32,
                "const localName = 2;\nlocalName;\n",
            ))
            .expect("open canonical b");
        client.sender.send(protocol::request(20, "textDocument/definition", serde_json::json!({"textDocument":{"uri":a_uri},"position":{"line":1,"character":20}}))).expect("definition");
        let definition = bounded_result(&client, 20);
        assert!(
            definition
                .to_string()
                .contains(&crate::text::path_to_uri(&helper)),
            "{definition}"
        );
        client.sender.send(protocol::request(21, "textDocument/rename", serde_json::json!({"textDocument":{"uri":a_uri},"position":{"line":2,"character":3},"newName":"renamed"}))).expect("rename");
        let edit = bounded_result(&client, 21);
        assert!(edit["changes"].get(&a_uri).is_some(), "{edit}");
        assert!(edit["changes"].get(&b_uri).is_none(), "{edit}");
        let second_uri = crate::text::path_to_uri(&a_alias.join("entry/src/main/ets/main.ets"));
        client
            .sender
            .send(protocol::did_open(
                &second_uri,
                47,
                "const aliasOnly = 3;\n",
            ))
            .expect("open second alias");
        client
            .sender
            .send(protocol::request(
                22,
                "textDocument/documentSymbol",
                serde_json::json!({"textDocument":{"uri":a_uri}}),
            ))
            .expect("first outline");
        let first = bounded_result(&client, 22);
        assert!(first.to_string().contains("localName"), "{first}");
        assert!(!first.to_string().contains("aliasOnly"), "{first}");
        client
            .sender
            .send(protocol::request(
                23,
                "textDocument/documentSymbol",
                serde_json::json!({"textDocument":{"uri":second_uri}}),
            ))
            .expect("second outline");
        let second = bounded_result(&client, 23);
        assert!(second.to_string().contains("aliasOnly"), "{second}");
        client
            .sender
            .send(protocol::request(
                24,
                "workspace/diagnostic",
                serde_json::json!({"previousResultIds":[]}),
            ))
            .expect("versions");
        let diagnostics = bounded_result(&client, 24);
        let items = diagnostics["items"].as_array().expect("items");
        assert!(
            items
                .iter()
                .any(|item| item["uri"] == a_uri && item["version"] == 31),
            "{diagnostics}"
        );
        assert!(
            items
                .iter()
                .any(|item| item["uri"] == second_uri && item["version"] == 47),
            "{diagnostics}"
        );
        protocol::shutdown_session(&client);
        handle.join().expect("server").expect("clean shutdown");
    }

    #[test]
    fn a_repaired_manifest_reinstates_the_context_with_its_open_overlay() {
        let temp = temp();
        let root = temp.path().join("repair");
        std::fs::create_dir_all(&root).expect("project dir");
        let profile = root.join("build-profile.json5");
        std::fs::write(&profile, "{modules:").expect("broken manifest");
        let (server, _client, mut state) = session(temp.path());
        assert!(
            !state.project.scope.is_attached(),
            "a corrupt child manifest leaves the session detached"
        );
        let file = root.join("entry/src/main/ets/main.ets");
        std::fs::create_dir_all(file.parent().expect("source parent")).expect("source dir");
        std::fs::write(&file, "export const disk = 1;\n").expect("source");
        let uri = crate::text::path_to_uri(&file);
        state
            .project
            .host
            .open_document(Document::new(&uri, 11, "export const unsaved = 11;\n"));
        std::fs::write(
            &profile,
            "{ modules: [{ name: 'entry', srcPath: 'entry' }] }",
        )
        .expect("repaired manifest");
        state.replan(&server, std::slice::from_ref(&profile));
        state.route_message(&server, &message(&file));
        assert_eq!(identity(state.project.scope.root()), identity(&root));
        let snapshot = state.project.host.snapshot();
        let document = snapshot
            .document(&uri)
            .expect("overlay survived the repair");
        assert_eq!(document.version(), 11);
        assert_eq!(document.text(), "export const unsaved = 11;\n");
        state.shutdown_projects(&server);
    }

    #[test]
    fn effective_device_sets_and_product_build_options_stay_with_their_context() {
        let temp = temp();
        let a_root = temp.path().join("a");
        let b_root = temp.path().join("b");
        for (root, device, strict, option) in [
            (&a_root, "phone", true, "phoneOnly"),
            (&b_root, "tablet", false, "tabletOnly"),
        ] {
            fixture(root);
            std::fs::create_dir_all(root.join("entry/src/main")).expect("module dir");
            std::fs::write(
                root.join("entry/src/main/module.json5"),
                format!("{{module:{{name:'entry',deviceTypes:['{device}']}}}}"),
            )
            .expect("module manifest");
            std::fs::write(
                root.join("build-profile.json5"),
                format!(
                    "{{app:{{products:[{{name:'default',buildOption:{{strictMode:{{caseSensitiveCheck:{strict}}},arkOptions:{{runtimeOnly:{{sources:['{option}']}}}}}}}}]}},modules:[{{name:'entry',srcPath:'entry'}}]}}"
                ),
            )
            .expect("build profile");
        }
        let (server, _client, mut state) = session(temp.path());
        state.route_message(
            &server,
            &message(&a_root.join("entry/src/main/ets/main.ets")),
        );
        let a_snapshot = state.project.host.snapshot();
        let a_project = &a_snapshot.project;
        assert_eq!(
            a_project.effective.modules["entry"].device_types,
            vec!["phone".to_owned()]
        );
        assert_eq!(
            a_project.effective.products["default"].build_option["strictMode"],
            "{\"caseSensitiveCheck\":true}"
        );
        assert_eq!(
            a_project.effective.products["default"].build_option["arkOptions"],
            "{\"runtimeOnly\":{\"sources\":[\"phoneOnly\"]}}"
        );
        let a_digest = a_project.config_digest.clone();

        state.route_message(
            &server,
            &message(&b_root.join("entry/src/main/ets/main.ets")),
        );
        let b_snapshot = state.project.host.snapshot();
        let b_project = &b_snapshot.project;
        assert_eq!(
            b_project.effective.modules["entry"].device_types,
            vec!["tablet".to_owned()]
        );
        assert_eq!(
            b_project.effective.products["default"].build_option["strictMode"],
            "{\"caseSensitiveCheck\":false}"
        );
        assert_ne!(a_digest, b_project.config_digest);

        // Switching back returns the first context unchanged, and the parked
        // one does not borrow the newly active context's facts.
        state.route_message(
            &server,
            &message(&a_root.join("entry/src/main/ets/main.ets")),
        );
        let a_again = state.project.host.snapshot();
        assert_eq!(
            a_again.project.effective.products["default"].build_option["strictMode"],
            "{\"caseSensitiveCheck\":true}"
        );
        assert_eq!(
            a_again.project.effective.modules["entry"].device_types,
            vec!["phone".to_owned()]
        );
        let b_parked = state
            .parked_projects
            .iter()
            .find(|project| identity(project.scope.root()) == identity(&b_root))
            .expect("b stays parked");
        assert_eq!(
            b_parked.host.snapshot().project.effective.modules["entry"].device_types,
            vec!["tablet".to_owned()]
        );
        state.shutdown_projects(&server);

        // Cold cache and the opposite discovery order must reach the same
        // per-context values: nothing is keyed by whichever project loaded
        // first.
        let (server, _client, mut state) = session(temp.path());
        state.route_message(
            &server,
            &message(&b_root.join("entry/src/main/ets/main.ets")),
        );
        assert_eq!(
            state.project.host.snapshot().project.effective.products["default"].build_option["strictMode"],
            "{\"caseSensitiveCheck\":false}"
        );
        state.route_message(
            &server,
            &message(&a_root.join("entry/src/main/ets/main.ets")),
        );
        assert_eq!(
            state.project.host.snapshot().project.effective.modules["entry"].device_types,
            vec!["phone".to_owned()]
        );
        // Removing the peer root leaves the active context's effective facts
        // intact and does not migrate them from the retired slot.
        state.workspace_event(
            &server,
            &Message::Notification(lsp_server::Notification::new(
                "workspace/didChangeWorkspaceFolders".to_owned(),
                serde_json::json!({"event":{"added":[],"removed":[{"uri":crate::text::path_to_uri(&b_root),"name":"b"}]}}),
            )),
        );
        assert_eq!(
            state.project.host.snapshot().project.effective.modules["entry"].device_types,
            vec!["phone".to_owned()]
        );
        assert_eq!(
            state.project.host.snapshot().project.effective.products["default"].build_option["strictMode"],
            "{\"caseSensitiveCheck\":true}"
        );
        state.shutdown_projects(&server);
    }

    #[test]
    fn did_open_loads_a_project_beyond_the_initial_scan_and_reuses_its_context() {
        use arkts_lsp_test_support::protocol;
        let temp = temp();
        let deep_root = temp.path().join("nested").join("deep").join("app");
        let deep = fixture(&deep_root);
        let policy = crate::config::DiscoveryConfig::new(
            crate::config::DiscoveryMode::Auto,
            0,
            16,
            Vec::new(),
        )
        .expect("policy");
        let config = ServerConfig::new(
            temp.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_discovery(policy.clone());
        let report = resolve_workspace_scope(
            &[temp.path().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
            &policy,
        )
        .expect("discovery")
        .1;
        assert!(
            !report.scope.is_attached(),
            "scan-depth 0 cannot see the deep project initially"
        );
        let (server, client) = Connection::memory();
        let handle =
            std::thread::spawn(move || crate::server::run_connection(server.into_raw(), config));
        client
            .sender
            .send(protocol::request(
                1,
                "initialize",
                serde_json::json!({
                    "capabilities": {},
                    "workspaceFolders": [{"uri": crate::text::path_to_uri(temp.path()), "name": "ws"}],
                }),
            ))
            .expect("initialize");
        let _ = bounded_result(&client, 1);
        client
            .sender
            .send(protocol::initialized())
            .expect("initialized");
        let deep_uri = crate::text::path_to_uri(&deep);
        client
            .sender
            .send(protocol::did_open(&deep_uri, 3, "export const deep = 1;\n"))
            .expect("open deep");
        client
            .sender
            .send(protocol::request(
                2,
                "arkts/workspaceStatus",
                serde_json::json!({}),
            ))
            .expect("status");
        let status = bounded_result(&client, 2);
        let contexts = status["contexts"].as_array().expect("contexts");
        assert!(
            contexts.iter().any(|context| {
                context["root"] == deep_root.display().to_string() && context["mode"] == "project"
            }),
            "the file-driven search beyond scan-depth must load the owning project: {status}"
        );
        // A second didOpen below the same root reuses that context instead of
        // starting a duplicate one.
        let second = deep_root.join("entry/src/main/ets/other.ets");
        client
            .sender
            .send(protocol::did_open(
                &crate::text::path_to_uri(&second),
                4,
                "export const other = 2;\n",
            ))
            .expect("open second");
        client
            .sender
            .send(protocol::request(
                3,
                "arkts/workspaceStatus",
                serde_json::json!({}),
            ))
            .expect("status again");
        let status = bounded_result(&client, 3);
        let attached = status["contexts"]
            .as_array()
            .expect("contexts")
            .iter()
            .filter(|context| context["mode"] == "project")
            .count();
        assert_eq!(attached, 1, "the same root keeps one context: {status}");
        protocol::shutdown_session(&client);
        handle
            .join()
            .expect("server thread")
            .expect("clean shutdown");
    }

    #[test]
    fn rename_in_one_project_never_reaches_its_peer() {
        use arkts_lsp_test_support::protocol;
        let temp = temp();
        let a_root = temp.path().join("a");
        let b_root = temp.path().join("b");
        let a = fixture(&a_root);
        let b = fixture(&b_root);
        let (client, handle) = protocol_session(temp.path(), &[&a_root, &b_root]);
        let a_uri = crate::text::path_to_uri(&a);
        let b_uri = crate::text::path_to_uri(&b);
        client
            .sender
            .send(protocol::did_open(
                &a_uri,
                1,
                "export const shared = 1;\nexport function useA(): number { return shared; }\n",
            ))
            .expect("open a");
        client
            .sender
            .send(protocol::did_open(
                &b_uri,
                1,
                "export const shared = 2;\nexport function useB(): number { return shared; }\n",
            ))
            .expect("open b");
        client
            .sender
            .send(protocol::request(
                20,
                "textDocument/rename",
                serde_json::json!({
                    "textDocument": {"uri": a_uri},
                    "position": {"line": 0, "character": 13},
                    "newName": "renamedOnlyA",
                }),
            ))
            .expect("rename");
        let edit = bounded_result(&client, 20);
        let changes = edit["changes"].as_object().expect("workspace edit changes");
        assert_eq!(
            changes.keys().collect::<Vec<_>>(),
            vec![&a_uri],
            "rename edits stay inside the owning project: {edit}"
        );
        assert!(
            changes[&a_uri]
                .as_array()
                .is_some_and(|edits| !edits.is_empty()),
            "the owning project still receives its edits: {edit}"
        );
        protocol::shutdown_session(&client);
        handle
            .join()
            .expect("server thread")
            .expect("clean shutdown");
    }

    #[test]
    fn one_connection_aggregates_symbols_and_diagnostics_and_retracts_removed_root() {
        use arkts_lsp_test_support::protocol;
        let temp = temp();
        let a_root = temp.path().join("a");
        let b_root = temp.path().join("b");
        let a = fixture(&a_root);
        let b = fixture(&b_root);
        let (client, handle) = protocol_session(temp.path(), &[&a_root, &b_root]);
        let a_uri = crate::text::path_to_uri(&a);
        let b_uri = crate::text::path_to_uri(&b);
        client
            .sender
            .send(protocol::did_open(&a_uri, 7, "export const onlyA = 1;\n"))
            .expect("open a");
        client
            .sender
            .send(protocol::did_open(&b_uri, 8, "export const onlyB = 2;\n"))
            .expect("open b");
        client
            .sender
            .send(protocol::request(
                10,
                "workspace/symbol",
                serde_json::json!({"query":"only"}),
            ))
            .expect("symbols");
        let symbols = bounded_result(&client, 10);
        let symbols = symbols.as_array().expect("symbol array");
        assert!(
            symbols
                .iter()
                .any(|symbol| symbol["name"] == "onlyA" && symbol["location"]["uri"] == a_uri)
        );
        assert!(
            symbols
                .iter()
                .any(|symbol| symbol["name"] == "onlyB" && symbol["location"]["uri"] == b_uri)
        );
        client
            .sender
            .send(protocol::request(
                11,
                "workspace/diagnostic",
                serde_json::json!({"previousResultIds":[]}),
            ))
            .expect("diagnostics");
        let diagnostics = bounded_result(&client, 11);
        let items = diagnostics["items"].as_array().expect("diagnostic items");
        assert!(items.iter().any(|item| item["uri"] == a_uri));
        assert!(items.iter().any(|item| item["uri"] == b_uri));
        client
            .sender
            .send(protocol::did_close(&b_uri))
            .expect("close b");
        client.sender.send(protocol::notify("workspace/didChangeWorkspaceFolders", serde_json::json!({"event":{"added":[],"removed":[{"uri":crate::text::path_to_uri(&b_root),"name":"b"}]}}))).expect("remove b");
        client
            .sender
            .send(protocol::request(
                12,
                "workspace/symbol",
                serde_json::json!({"query":"only"}),
            ))
            .expect("symbols after removal");
        let symbols = bounded_result(&client, 12);
        assert!(
            symbols
                .as_array()
                .expect("symbols")
                .iter()
                .all(|symbol| symbol["location"]["uri"] != b_uri)
        );
        client
            .sender
            .send(protocol::request(
                13,
                "workspace/diagnostic",
                serde_json::json!({"previousResultIds":[{"uri":b_uri,"value":"old"}]}),
            ))
            .expect("clear diagnostics");
        let diagnostics = bounded_result(&client, 13);
        assert!(
            diagnostics["items"]
                .as_array()
                .expect("diagnostics")
                .iter()
                .any(|item| item["uri"] == b_uri
                    && item["kind"] == "full"
                    && item["items"].as_array().is_some_and(Vec::is_empty))
        );
        protocol::shutdown_session(&client);
        handle
            .join()
            .expect("server thread")
            .expect("clean shutdown");
    }
    fn shared_ab_session(temp: &Path) -> (Connection, ServerState, PathBuf, PathBuf) {
        use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
        let a_root = temp.join("a");
        let b_root = temp.join("b");
        let sdk = temp.join("sdk");
        let fixture = SdkFixture::new()
            .project_file(PAGE_REL, "export const onDisk = 1;\n")
            .declaration(
                "@ohos.workspace",
                "export declare class WorkspaceContract { member(): void; }\n",
            );
        fixture.materialize_at(&a_root, &sdk).unwrap();
        fixture.materialize_at(&b_root, &sdk).unwrap();
        // The same installed SDK under a different effective product/config:
        // the raw model may be shared, the filtered configuration may not.
        std::fs::write(
            a_root.join("build-profile.json5"),
            "{ app: { products: [{ name: 'tablet', compileSdkVersion: '14',              compatibleSdkVersion: '12', targetSdkVersion: '13' }] }, modules:              [{ name: 'entry', srcPath: 'entry' }] }",
        )
        .unwrap();
        let config = ServerConfig::new(temp.to_path_buf(), sdk.clone(), temp.join("cache"))
            .with_workspace_roots(vec![a_root.clone(), b_root.clone()])
            .with_project_environment_resolver(Arc::new(CommonSdk(sdk)));
        let discovery = resolve_workspace_scope(
            config.workspace_roots(),
            WorkspaceSource::WorkspaceFolders,
            &config.discovery(),
        )
        .unwrap()
        .1;
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .unwrap();
        state.load_workspace_projects(&server, WatchPolicy::default());
        settle_projects(&mut state, &server);
        (server, state, a_root.join(PAGE_REL), b_root.join(PAGE_REL))
    }

    /// The custom read-only request is the session's accounting surface: the
    /// unique payload lives in `sharedInputs`, and each context publishes its
    /// own logical input size. The two are different measurements (unique is
    /// deduplicated; logical overlaps between projects), so both are pinned.
    #[test]
    fn workspace_status_exports_unique_and_logical_input_bytes() {
        let temp = temp();
        let (server, mut state, a, _b) = shared_ab_session(temp.path());
        state.route_message(&server, &message(&a));
        let status = state.workspace_status();
        let context = status["contexts"]
            .as_array()
            .expect("contexts")
            .iter()
            .find(|context| context["mode"] == "project")
            .expect("a loaded project context");
        assert!(
            context["inputFiles"]
                .as_u64()
                .is_some_and(|files| files > 0),
            "the context counts its published input files: {context}"
        );
        assert!(
            context["logicalInputBytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0),
            "the context charges its own logical input bytes: {context}"
        );
        let inputs = &status["sharedInputs"];
        assert!(
            inputs["unique_text_bytes"].as_u64().is_some(),
            "the unique text payload is exported: {inputs}"
        );
        assert!(
            inputs["unique_parse_bytes"].as_u64().is_some(),
            "the unique parse payload is exported: {inputs}"
        );
        state.shutdown_projects(&server);
    }

    #[test]
    fn explicit_unload_keeps_the_shared_model_for_its_peer_and_releases_it_with_the_last_consumer()
    {
        let temp = temp();
        let (server, mut state, a, b) = shared_ab_session(temp.path());
        state.route_message(&server, &message(&a));
        let a_root = state.project.scope.root().to_path_buf();
        let pinned = state.project.host.snapshot();
        let a_revision = state.project.current_revision.clone();
        let a_digest = pinned.project.config_digest.clone();
        let before = state.shared_sdk.stats();
        assert_eq!((before.loads, before.live_models), (1, 1), "{before:?}");

        let report = state
            .unload_project(&server, Some(&crate::text::path_to_uri(&a)))
            .expect("unload A");
        assert!(!report.already_unloaded);
        assert_eq!(report.released_contexts, 1);
        assert_eq!(report.remaining_contexts, 1);
        assert_eq!(report.migrated_documents, 0);
        assert!(
            report.shared_sdk.live_models >= 1,
            "B and the pinned snapshot still hold the model: {report:?}"
        );
        assert!(state.is_paused(&a_root));
        assert!(!state.project.scope.is_attached());
        assert_eq!(a_revision.load(Ordering::Acquire), u64::MAX);
        assert!(
            pinned.known_paths().contains(&a),
            "the old snapshot keeps its answer while the slot is gone"
        );
        assert_eq!(pinned.parse_cache().budget_bytes(), 0);
        assert_eq!(pinned.parse_cache().resident_bytes(), 0);
        assert_eq!(pinned.member_candidate_stats().budget_bytes, 0);
        assert_eq!(pinned.member_candidate_stats().resident_bytes, 0);
        assert_eq!(pinned.member_candidate_stats().spelling_cache_bytes, 0);

        // B keeps answering, and the unloaded root's overlay is detached, not
        // silently reloaded.
        state.route_message(&server, &message(&b));
        assert!(state.project.scope.is_attached());
        let b_snapshot = state.project.host.snapshot();
        assert!(
            b_snapshot.known_paths().contains(&b),
            "B remains served after A unloads"
        );
        assert_ne!(a_digest, b_snapshot.project.config_digest);
        assert!(
            Arc::ptr_eq(&pinned.sdk, &b_snapshot.sdk),
            "the same installed SDK tree still shares its raw model"
        );
        drop(b_snapshot);
        state.route_message(&server, &message(&a));
        assert!(!state.project.scope.is_attached(), "A is paused");
        assert_ne!(
            state.project.current_revision.load(Ordering::Acquire),
            u64::MAX,
            "the detached replacement has its own revision"
        );
        state.ensure_active_sdk().expect("load detached SDK");
        let detached_before_idle_release = state.project.host.snapshot();
        assert!(
            state.project.host.snapshot().sdk.is_available(),
            "routing a document loaded the detached service SDK"
        );
        assert_eq!(
            detached_before_idle_release.parse_cache().budget_bytes(),
            0,
            "the attached peer owns the cache partitions"
        );
        assert_eq!(
            detached_before_idle_release
                .member_candidate_stats()
                .budget_bytes,
            0,
            "the detached service does not compete with an attached project"
        );
        assert_eq!(
            state.project.host.snapshot().document_count(),
            0,
            "no project document was reopened by the route"
        );

        // Unloading B is the last logical consumer; the pinned A snapshot still
        // owns its model until it is dropped, then the weak cache is empty.
        let report = state
            .unload_project(&server, Some(&crate::text::path_to_uri(&b)))
            .expect("unload B");
        assert_eq!(report.remaining_contexts, 0);
        assert!(!report.already_unloaded);
        assert!(
            state.shared_sdk.stats().live_models >= 1,
            "the held snapshot still pins the shared model"
        );
        assert_eq!(detached_before_idle_release.parse_cache().budget_bytes(), 0);
        assert_eq!(
            detached_before_idle_release.parse_cache().resident_bytes(),
            0
        );
        assert_eq!(
            detached_before_idle_release
                .member_candidate_stats()
                .budget_bytes,
            0
        );
        assert_eq!(
            detached_before_idle_release
                .member_candidate_stats()
                .resident_bytes,
            0
        );
        assert_eq!(
            detached_before_idle_release
                .member_candidate_stats()
                .spelling_cache_bytes,
            0
        );
        drop(detached_before_idle_release);
        drop(pinned);
        assert_eq!(state.attached_contexts(), 0);
        assert_eq!(state.semantic_cache.stats().entries, 0);
        assert_eq!(state.inference_memo.stats().entries, 0);
        assert_eq!(state.project.host.module_load_cache_stats().entries, 0);
        assert_eq!(
            state.shared_inputs.stats().externally_retained_text_bytes,
            0
        );
        assert_eq!(
            state.shared_inputs.stats().externally_retained_parse_bytes,
            0
        );
        let after = state.shared_sdk.stats();
        assert_eq!((after.entries, after.live_models), (0, 0), "{after:?}");
        assert_eq!(after.retained_model_bytes, 0);
        state.shared_inputs.clear();
        assert_eq!(state.shared_inputs.stats().cache_owned_bytes, 0);
        let status = state.workspace_status();
        assert_eq!(status["pausedProjects"].as_array().unwrap().len(), 2);

        state.clear_derived_caches_when_idle();
        assert_eq!(state.project.host.module_load_cache_stats().budget_bytes, 0);
        assert!(
            state
                .resume_project_root(&server, &a_root)
                .expect("resume A"),
            "A was paused"
        );
        settle_projects(&mut state, &server);
        let expected_module_budget =
            state.module_loads_bytes_per_project(state.attached_project_count());
        assert!(expected_module_budget > 0);
        let snapshot = state.project.host.snapshot();
        let graph = crate::analysis::ModuleGraph::new(&snapshot);
        graph
            .load_uri(&crate::text::path_to_uri(&a))
            .expect("the resumed project loads its module");
        let module_loads = state.project.host.module_load_cache_stats();
        assert_eq!(module_loads.budget_bytes, expected_module_budget);
        assert!(
            module_loads.entries > 0,
            "the resumed context admits module loads again: {module_loads:?}"
        );
        state.shutdown_projects(&server);
    }

    #[test]
    fn unload_migrates_open_documents_and_keeps_their_exact_text() {
        let temp = temp();
        let (server, mut state, a, _b) = shared_ab_session(temp.path());
        state.route_message(&server, &message(&a));
        let a_uri = crate::text::path_to_uri(&a);
        state
            .project
            .host
            .open_document(Document::new(&a_uri, 7, "export const unsaved = 7;"));
        let report = state
            .unload_project(&server, Some(&crate::text::path_to_uri(&a)))
            .expect("unload A");
        assert_eq!(report.migrated_documents, 1, "{report:?}");
        let detached = state.project.host.snapshot();
        assert_eq!(
            detached
                .document(&a_uri)
                .expect("migrated overlay")
                .version(),
            7
        );
        assert!(
            detached
                .document(&a_uri)
                .expect("migrated overlay")
                .text()
                .contains("unsaved"),
            "the detached service serves the unsaved text, not the disk generation"
        );
        state.shutdown_projects(&server);
    }

    #[test]
    fn an_unloaded_root_is_not_reloaded_by_a_file_request_and_reload_resumes_it() {
        let temp = temp();
        let (server, mut state, a, _b) = shared_ab_session(temp.path());
        state.route_message(&server, &message(&a));
        let root = state.project.scope.root().to_path_buf();
        let report = state
            .unload_project(&server, Some(&crate::text::path_to_uri(&a)))
            .expect("unload");
        assert!(!report.already_unloaded);

        // A file under the paused root is served detached; opening it is not a
        // resume command.
        state.route_message(&server, &message(&a));
        assert!(!state.project.scope.is_attached());
        assert!(state.is_paused(&root));

        assert!(
            state
                .resume_project_root(&server, &root)
                .expect("the manifest is still usable")
        );
        settle_projects(&mut state, &server);
        state.route_message(&server, &message(&a));
        assert!(state.project.scope.is_attached());
        assert_eq!(identity(state.project.scope.root()), identity(&root));

        let again = state
            .unload_project(&server, Some(&crate::text::path_to_uri(&a)))
            .expect("repeat unload");
        assert!(!again.already_unloaded);
        let repeated = state
            .unload_project(&server, Some(&crate::text::path_to_uri(&a)))
            .expect("idempotent unload");
        assert!(repeated.already_unloaded);
        assert_eq!(repeated.released_contexts, 0);
        state.shutdown_projects(&server);
    }

    #[test]
    fn an_unloaded_automatic_slot_is_available_to_the_next_on_demand_project() {
        let temp = temp();
        let a_root = temp.path().join("a");
        let b_root = temp.path().join("b");
        fixture(&a_root);
        fixture(&b_root);
        let policy = crate::config::DiscoveryConfig::new(
            crate::config::DiscoveryMode::OnDemand,
            0,
            1,
            Vec::new(),
        )
        .expect("policy");
        let config = ServerConfig::new(
            temp.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_discovery(policy.clone());
        let discovery = resolve_workspace_scope(
            &[temp.path().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
            &policy,
        )
        .expect("discovery")
        .1;
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .expect("state");
        state.load_workspace_projects(&server, WatchPolicy::default());

        let a = a_root.join("entry/src/main/ets/main.ets");
        let b = b_root.join("entry/src/main/ets/main.ets");
        state.route_message(&server, &message(&a));
        assert!(state.project.scope.is_attached());
        state.route_message(&server, &message(&b));
        assert!(
            !state.project.scope.is_attached(),
            "the budget refuses a second automatic project rather than evicting A"
        );
        state
            .unload_project(&server, Some(&crate::text::path_to_uri(&a)))
            .expect("unload A");
        state.route_message(&server, &message(&b));
        assert!(
            state.project.scope.is_attached(),
            "the released automatic slot serves B"
        );
        assert_eq!(identity(state.project.scope.root()), identity(&b_root));
        state.shutdown_projects(&server);
    }

    #[test]
    fn an_explicit_project_path_can_be_unloaded_and_resumed() {
        let temp = temp();
        let root = temp.path().join("explicit");
        let source = fixture(&root);
        let policy = crate::config::DiscoveryConfig::new(
            crate::config::DiscoveryMode::Explicit,
            0,
            1,
            vec![root.clone()],
        )
        .expect("policy");
        let config = ServerConfig::new(
            temp.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_discovery(policy.clone());
        let discovery = resolve_workspace_scope(
            &[temp.path().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
            &policy,
        )
        .expect("discovery")
        .1;
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .expect("state");
        state.load_workspace_projects(&server, WatchPolicy::default());
        state.route_message(&server, &message(&source));
        assert!(state.project.scope.is_attached());

        let report = state
            .unload_project(&server, Some(&crate::text::path_to_uri(&source)))
            .expect("unload the explicit project");
        assert!(!report.already_unloaded);
        assert!(state.is_paused(&root));
        assert!(
            state.discovery_policy.explicit_projects() == [root.clone()],
            "the startup configuration is untouched"
        );
        assert!(state.resume_project_root(&server, &root).expect("resume"));
        settle_projects(&mut state, &server);
        state.route_message(&server, &message(&source));
        assert!(state.project.scope.is_attached());
        state.shutdown_projects(&server);
    }

    #[test]
    fn the_last_unload_releases_the_shared_watcher_and_a_reload_rearms_it() {
        let temp = temp();
        let (server, mut state, a, b) = shared_ab_session(temp.path());
        let capabilities = lsp_types::ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                did_change_watched_files: Some(
                    lsp_types::DidChangeWatchedFilesClientCapabilities {
                        dynamic_registration: Some(true),
                        relative_pattern_support: None,
                    },
                ),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..lsp_types::ClientCapabilities::default()
        };
        state.watcher_registration = WatcherRegistration::for_client(&capabilities);
        let request = state
            .watcher_registration
            .request()
            .expect("the dynamic gate is open");
        let response = Response::new_ok(request.id, serde_json::Value::Null);
        assert!(state.watcher_registration.observe(&response).is_none());
        assert_eq!(
            state.watcher_registration.state(),
            crate::server::watcher::WatcherRegistrationState::Registered
        );

        state
            .unload_project(&server, Some(&crate::text::path_to_uri(&a)))
            .expect("unload A");
        assert_eq!(
            state.watcher_registration.state(),
            crate::server::watcher::WatcherRegistrationState::Registered,
            "B still needs the shared watcher"
        );
        state
            .unload_project(&server, Some(&crate::text::path_to_uri(&b)))
            .expect("unload B");
        assert_eq!(
            state.watcher_registration.state(),
            crate::server::watcher::WatcherRegistrationState::Released,
            "the last project withdrew the shared registration"
        );

        let root = state
            .paused_projects
            .values()
            .find(|root| root.ends_with("b"))
            .cloned()
            .expect("B is paused");
        assert!(
            state
                .resume_project_root(&server, &root)
                .expect("B resumes")
        );
        assert_eq!(
            state.watcher_registration.state(),
            crate::server::watcher::WatcherRegistrationState::Pending,
            "a loaded project registers again"
        );
        state.shutdown_projects(&server);
    }

    #[test]
    fn unloading_one_of_two_roots_keeps_a_project_the_other_root_still_holds() {
        let temp = temp();
        let project = temp.path().join("parent/project");
        fixture(&project);
        let a = project.join("entry/src/main/ets/main.ets");
        let config = ServerConfig::new(
            temp.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_workspace_roots(vec![temp.path().join("parent"), project.clone()]);
        let discovery = resolve_workspace_scope(
            config.workspace_roots(),
            WorkspaceSource::WorkspaceFolders,
            &config.discovery(),
        )
        .unwrap()
        .1;
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            discovery,
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&Default::default()),
            &Default::default(),
        )
        .unwrap();
        state.load_workspace_projects(&server, WatchPolicy::default());
        state.route_message(&server, &message(&a));
        assert!(state.project.scope.is_attached());
        assert_eq!(identity(state.project.scope.root()), identity(&project));

        // Removing the enclosing search entry leaves the project held by its
        // own workspace root: it must stay loaded.
        let parent = config.workspace_roots()[0].clone();
        let event = Message::Notification(lsp_server::Notification::new(
            "workspace/didChangeWorkspaceFolders".to_owned(),
            serde_json::json!({"event":{"added":[],"removed":[{"uri":crate::text::path_to_uri(&parent),"name":"parent"}]}}),
        ));
        assert!(state.workspace_event(&server, &event));
        state.route_message(&server, &message(&a));
        assert!(
            state.project.scope.is_attached(),
            "the project's own root still holds it: {}",
            state.workspace_status()
        );

        // Removing the last root retires it; this is not an explicit pause, so
        // re-adding the root may discover it again.
        let event = Message::Notification(lsp_server::Notification::new(
            "workspace/didChangeWorkspaceFolders".to_owned(),
            serde_json::json!({"event":{"added":[],"removed":[{"uri":crate::text::path_to_uri(&project),"name":"project"}]}}),
        ));
        assert!(state.workspace_event(&server, &event));
        assert!(
            !std::iter::once(&state.project)
                .chain(&state.parked_projects)
                .any(|slot| slot.scope.is_attached()),
            "no attached slot remains: {}",
            state.workspace_status()
        );
        assert!(!state.is_paused(&project));
        state.shutdown_projects(&server);
    }
}
