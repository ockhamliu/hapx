// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The DevEco broker's adapter over the shared LSP discovery contract.
//!
//! Discovery rules do not live here: `arkts_lsp::project::scope` owns the
//! project-root discriminator, the upward and downward searches, the budgets,
//! the coverage states and the explicit-root validation, and the broker's
//! resolver reads that one answer. This module only turns
//! the shared roots into the CLI's [`Project`] model and applies the broker's
//! own compatibility policy:
//!
//! * an explicit `--project-path` set *replaces* automatic discovery, exactly as
//!   the broker always did — that is [`DiscoveryMode::Explicit`], not a second
//!   discovery rule;
//! * without `--project-path`, the broker runs the delivery defaults (`auto`,
//!   depth 8, 16 automatic projects); the broker does not read
//!   `--discovery`/`--scan-depth`/`--max-projects`, which configure the native
//!   server (`docs/arkts-lsp.md`);
//! * a truncated search is a startup error, because serving a silently chosen
//!   prefix of the workspace is exactly what the broker must not do; a partial
//!   one (an unreadable sibling manifest) is reported on stderr and the readable
//!   projects are served.
//!
//! Root spelling is preserved by the shared discovery so the native server's
//! `LoaderIo` keys stay stable; the broker canonicalizes each root before
//! handing it to `Project::load`, as it always has.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use arkts_lsp::{
    DEFAULT_MAX_PROJECTS, DEFAULT_SCAN_DEPTH, DiscoveryConfig, DiscoveryCoverage, DiscoveryIssue,
    DiscoveryMode, DiscoveryOutcome, EnclosingSearch, TruncationCause, discover_projects,
};

use crate::project::Project;

/// Discover the broker's projects from the initialize workspace roots.
///
/// Calling with explicit projects disables automatic discovery for the extra
/// roots (the broker's long-standing `--project-path` semantics), while sharing
/// the same root validation and project-root discriminator as the native
/// server. The production broker uses [`discover_workspace_projects_report`]
/// so the coverage notice survives; this projects-only wrapper keeps the unit
/// fixtures focused on the roots.
#[cfg(test)]
pub(crate) fn discover_workspace_projects(
    workspace_roots: &[PathBuf],
    explicit_projects: &[PathBuf],
) -> Result<Vec<Project>> {
    let discovery = discover_workspace_projects_report(workspace_roots, explicit_projects)?;
    discovery.print_warnings();
    Ok(discovery.projects)
}

/// What the broker adapter found, including the shared report that decides what
/// was logged.
///
/// The report is kept beside the loaded projects rather than only rendered into
/// stderr, so a test can constrain the exact coverage state and issue list the
/// production logging is built from.
pub(crate) struct BrokerDiscovery {
    /// The loaded project models, in broker (canonical, sorted) order.
    pub projects: Vec<Project>,
    /// The stderr lines the caller must emit (partial-coverage diagnostics).
    ///
    /// The wrapper that serves the broker prints exactly these lines; keeping
    /// them as data lets a test constrain what a partial scan actually reports
    /// instead of only observing that nothing failed.
    pub warnings: Vec<String>,
    /// The client-visible statement for a partial enumeration.
    ///
    /// stderr is the broker's log channel, not the LSP client's: a client that
    /// never reads it still sees `workspaceSymbolProvider` and a merged
    /// `workspace/symbol` answer over the readable projects. This notice is the
    /// protocol-level half, sent as `window/logMessage` after `initialize`
    pub coverage_notice: Option<String>,
}

impl BrokerDiscovery {
    /// Emit the adapter's stderr diagnostics.
    pub(crate) fn print_warnings(&self) {
        for warning in &self.warnings {
            // stderr is the broker's log channel; stdout carries protocol frames
            // only. The readable projects are still served, so a broken sibling
            // manifest cannot cost the user the whole session.
            eprintln!("{warning}");
        }
    }
}

pub(crate) fn discover_workspace_projects_report(
    workspace_roots: &[PathBuf],
    explicit_projects: &[PathBuf],
) -> Result<BrokerDiscovery> {
    let config = broker_discovery_config(explicit_projects)?;
    let outcome = discover_projects(workspace_roots, &config, EnclosingSearch::Enabled)?;

    let (warnings, coverage_notice) = match outcome.coverage {
        DiscoveryCoverage::Complete => (Vec::new(), None),
        // A truncated search must not silently serve a chosen prefix of the
        // workspace. The broker cannot honour `--max-projects` (it reads no
        // exploration values), so the diagnosis offers only what actually
        // recovers this session.
        DiscoveryCoverage::Truncated => bail!("{}", broker_truncation_message(&outcome)),
        DiscoveryCoverage::Partial => (
            outcome
                .issues
                .iter()
                .map(partial_warning)
                .collect::<Vec<_>>(),
            Some(partial_coverage_notice(&outcome)),
        ),
    };

    let mut roots = Vec::with_capacity(outcome.projects.len());
    let mut seen = HashSet::new();
    for project in outcome.projects {
        let root = project.root.canonicalize().with_context(|| {
            format!(
                "failed to canonicalize discovered project root {}",
                project.root.display()
            )
        })?;
        if seen.insert(root.clone()) {
            roots.push(root);
        }
    }
    roots.sort();
    let projects = roots
        .into_iter()
        .map(|root| {
            let display = root.display().to_string();
            Project::load(root).with_context(|| format!("invalid HarmonyOS project at {display}"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(BrokerDiscovery {
        projects,
        warnings,
        coverage_notice,
    })
}

/// The `window/logMessage` text for a partial broker enumeration.
///
/// It repeats the shared reason (which names the unusable candidate and its
/// error) so the client does not have to read stderr, and it names the
/// workspace-wide answers that are bounded: the session serves every readable
/// project, but `workspace/symbol` and the other merged answers can only cover
/// those.
fn partial_coverage_notice(outcome: &DiscoveryOutcome) -> String {
    let reason = outcome
        .coverage_reason
        .as_deref()
        .unwrap_or("a candidate could not be read");
    format!(
        "discovery coverage is partial: {reason}. The session serves the {} readable project(s), \
         so workspace-wide answers (workspace/symbol, workspace diagnostics and references) cover \
         them, not the whole workspace. Fix or remove the unusable candidate, or pass \
         --project-path for the projects this session needs.",
        outcome.discovered()
    )
}

/// The one stderr line a partial broker scan prints per unusable candidate.
fn partial_warning(issue: &DiscoveryIssue) -> String {
    format!("hapx-lsp discovery | coverage=partial | {}", issue.clause())
}

/// The broker's truncation diagnosis.
///
/// The shared reason is written for the native server, which reads
/// `--max-projects`; the broker does not. Reusing it would recommend a flag
/// that cannot change the outcome, so the broker states the recovery it can
/// actually honour. It still names the search entry and
/// the *actual* bound, because the contract requires root, limit and recovery:
/// a fixed project count would be a false bound when the cut was the scan-entry
/// ceiling.
fn broker_truncation_message(outcome: &DiscoveryOutcome) -> String {
    let root = outcome
        .coverage_path()
        .map(|root| root.display().to_string())
        .unwrap_or_else(|| "the workspace".to_string());
    let bound = match outcome.coverage_cause() {
        Some(TruncationCause::MaxProjects { limit }) => {
            format!("its fixed limit of {limit} automatic projects")
        }
        Some(TruncationCause::ScanEntries { limit }) => {
            format!("its fixed scan-entry ceiling of {limit} directories")
        }
        None => format!(
            "its fixed limits (including {DEFAULT_MAX_PROJECTS} automatic projects and the \
             scan-entry ceiling)"
        ),
    };
    format!(
        "automatic discovery at {root} was truncated at {bound} ({} found). The stable broker \
         does not read --max-projects; pass --project-path for the projects this session needs, \
         or narrow the workspace root",
        outcome.discovered()
    )
}

/// The broker's compatibility mapping onto the shared discovery policy.
fn broker_discovery_config(explicit_projects: &[PathBuf]) -> Result<DiscoveryConfig> {
    let mode = if explicit_projects.is_empty() {
        DiscoveryMode::Auto
    } else {
        // The broker has always treated an explicit set as replacing the
        // scan; `explicit` is exactly that rule in the shared contract.
        DiscoveryMode::Explicit
    };
    DiscoveryConfig::new(
        mode,
        DEFAULT_SCAN_DEPTH,
        DEFAULT_MAX_PROJECTS,
        explicit_projects.to_vec(),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use arkts_lsp::MAX_SCAN_ENTRIES;

    use super::*;

    /// Write the minimal manifest that marks `dir` as a HarmonyOS project root.
    ///
    /// No hvigor marker and no `oh-package.json5`: project discovery requires
    /// only the project-level `build-profile.json5`.
    fn project_fixture(dir: &std::path::Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("build-profile.json5"), "{ modules: [] }").unwrap();
    }

    /// A module directory's own profile has no `modules` array.
    fn module_fixture(dir: &std::path::Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("build-profile.json5"),
            "{ targets: [{ name: 'default' }] }",
        )
        .unwrap();
    }

    fn canonical(path: &std::path::Path) -> PathBuf {
        path.canonicalize().unwrap()
    }

    fn roots(projects: &[Project]) -> Vec<PathBuf> {
        projects
            .iter()
            .map(|project| project.root.clone())
            .collect()
    }

    #[test]
    fn workspace_root_that_is_itself_a_project_is_discovered() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(root);

        let projects = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(root)]);
    }

    #[test]
    fn nested_directory_discovers_the_enclosing_project() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(root);
        let nested = root.join("entry/src/main/ets");
        fs::create_dir_all(&nested).unwrap();

        let projects = discover_workspace_projects(&[nested], &[]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(root)]);
    }

    #[test]
    fn parent_workspace_with_one_project_is_scanned() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("app"));

        let projects = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(&root.join("app"))]);
    }

    #[test]
    fn parent_workspace_with_several_projects_is_sorted() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("zeta-app"));
        project_fixture(&root.join("alpha-app"));
        project_fixture(&root.join("sub/mid-app"));

        let projects = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(
            roots(&projects),
            vec![
                canonical(&root.join("alpha-app")),
                canonical(&root.join("sub/mid-app")),
                canonical(&root.join("zeta-app")),
            ]
        );
    }

    #[test]
    fn explicit_projects_replace_scanning_and_need_not_be_in_a_workspace_root() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let ws = root.join("ws");
        project_fixture(&ws.join("picked"));
        project_fixture(&ws.join("decoy"));
        project_fixture(&root.join("external"));

        let projects = discover_workspace_projects(
            std::slice::from_ref(&ws),
            &[ws.join("picked"), root.join("external")],
        )
        .unwrap();

        // The `decoy` project would be found by scanning the workspace root,
        // but explicit projects replace scanning entirely.
        assert_eq!(
            roots(&projects),
            vec![
                canonical(&root.join("external")),
                canonical(&ws.join("picked"))
            ]
        );
    }

    #[test]
    fn explicit_project_that_does_not_exist_errors() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let missing = root.join("missing");

        let error = discover_workspace_projects(&[], std::slice::from_ref(&missing)).unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("--project-path"), "{message}");
        assert!(message.contains("not an existing directory"), "{message}");
        assert!(
            message.contains(&missing.display().to_string()),
            "{message}"
        );
    }

    #[test]
    fn explicit_project_without_a_build_profile_errors() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let bare = root.join("bare");
        fs::create_dir_all(&bare).unwrap();

        let error = discover_workspace_projects(&[], std::slice::from_ref(&bare)).unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains(&bare.display().to_string()), "{message}");
        assert!(message.contains("build-profile.json5"), "{message}");
    }

    #[test]
    fn explicit_module_directory_errors_instead_of_searching() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let project = root.join("app");
        project_fixture(&project);
        let module = project.join("entry");
        module_fixture(&module);

        let error = discover_workspace_projects(&[], std::slice::from_ref(&module)).unwrap_err();
        let message = format!("{error:#}");

        assert!(
            message.contains("is not a HarmonyOS project root"),
            "{message}"
        );
        assert!(message.contains("modules array"), "{message}");
        assert!(message.contains(&module.display().to_string()), "{message}");
    }

    #[test]
    fn explicit_corrupt_manifest_errors_with_its_path() {
        let directory = tempfile::tempdir().unwrap();
        let app = directory.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("build-profile.json5"), "{ not json5").unwrap();

        let error = discover_workspace_projects(&[], std::slice::from_ref(&app)).unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("invalid JSON5"), "{message}");
        assert!(message.contains(&app.display().to_string()), "{message}");
    }

    #[test]
    fn duplicate_roots_with_different_spellings_are_deduplicated() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("app"));
        fs::create_dir_all(root.join("sub")).unwrap();
        let spelled = root.join("sub").join("..").join("app");

        let projects = discover_workspace_projects(&[], &[root.join("app"), spelled]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(&root.join("app"))]);
    }

    #[test]
    fn nested_workspace_roots_are_deduplicated() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("ws/app"));

        let projects =
            discover_workspace_projects(&[root.join("ws/app"), root.join("ws")], &[]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(&root.join("ws/app"))]);
    }

    #[test]
    fn ignored_directories_are_not_traversed() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("node_modules/pkg"));
        project_fixture(&root.join("oh_modules/pkg"));
        project_fixture(&root.join("build/out"));
        project_fixture(&root.join("target/out"));
        project_fixture(&root.join("src/app"));

        let projects = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(&root.join("src/app"))]);
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlinks_are_not_followed() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("real"));
        symlink(root.join("real"), root.join("link")).unwrap();

        let projects = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();

        // Following the symlink would discover the same project a second time.
        assert_eq!(roots(&projects), vec![canonical(&root.join("real"))]);
    }

    /// A malformed manifest in a scanned *child* is a partial-coverage issue,
    /// not a failed session: the broker keeps serving the projects it could
    /// read. A malformed
    /// *explicit* path is still a startup error — see
    /// [`explicit_corrupt_manifest_errors_with_its_path`].
    ///
    /// The assertion is on the report the production warning is built from,
    /// not merely on "no projects": deleting the partial report would fail this
    /// test.
    #[test]
    fn a_malformed_scanned_profile_is_reported_as_partial_not_a_failure() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let good = root.join("good");
        project_fixture(&good);
        let broken = root.join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("build-profile.json5"), "{ not json5").unwrap();

        let report = discover_workspace_projects_report(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(
            roots(&report.projects),
            vec![canonical(&good)],
            "the readable project is still served"
        );
        assert_eq!(report.warnings.len(), 1);
        let warning = &report.warnings[0];
        assert!(warning.contains("coverage=partial"), "{warning}");
        assert!(warning.contains(broken.to_str().unwrap()), "{warning}");
        assert!(warning.contains("invalid JSON5"), "{warning}");

        // stderr is not the client's channel: the same partial fact must exist
        // as a protocol-visible notice that names the unusable candidate and
        // the workspace-wide answers it bounds.
        let notice = report
            .coverage_notice
            .as_deref()
            .expect("a partial scan produces a client-visible notice");
        assert!(notice.contains("coverage is partial"), "{notice}");
        assert!(notice.contains(broken.to_str().unwrap()), "{notice}");
        assert!(notice.contains("invalid JSON5"), "{notice}");
        assert!(notice.contains("workspace/symbol"), "{notice}");
        assert!(notice.contains("1 readable project"), "{notice}");
    }

    /// A complete enumeration needs no notice: a healthy session says nothing.
    #[test]
    fn a_complete_scan_has_no_coverage_notice() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("app"));

        let report = discover_workspace_projects_report(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(report.coverage_notice, None);
    }

    #[test]
    fn module_level_profiles_are_not_projects() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let app = root.join("app");
        project_fixture(&app);
        module_fixture(&app.join("entry"));

        let projects = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(&app)]);
    }

    #[test]
    fn a_partial_scan_serves_the_readable_projects() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("good"));
        let broken = root.join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("build-profile.json5"), "{ broken:").unwrap();

        let projects = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();

        assert_eq!(roots(&projects), vec![canonical(&root.join("good"))]);
    }

    #[test]
    fn too_many_discovered_projects_ask_for_explicit_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for index in 0..=DEFAULT_MAX_PROJECTS {
            project_fixture(&root.join(format!("project-{index:02}")));
        }

        let error = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("--project-path"), "{message}");
        assert!(
            message.contains(root.to_str().unwrap()),
            "the diagnosis names the search entry (root): {message}"
        );
        assert!(
            message.contains(&DEFAULT_MAX_PROJECTS.to_string()),
            "the diagnosis names the effective limit: {message}"
        );
        assert!(
            message.contains("does not read --max-projects"),
            "the broker must not recommend a flag it ignores: {message}"
        );
        assert!(
            !message.contains("raise --max-projects"),
            "the broker cannot honour that recovery: {message}"
        );
    }

    /// A scan-entry-ceiling cut names that ceiling, not the project budget: the
    /// two bounds have different values and the broker must report the one that
    /// actually cut the search.
    #[test]
    fn a_scan_entry_ceiling_cut_names_the_entry_ceiling_not_the_project_budget() {
        let outcome = DiscoveryOutcome {
            projects: Vec::new(),
            coverage: DiscoveryCoverage::Truncated,
            coverage_reason: Some(
                "the automatic scan of /ws reached its 20000-entry ceiling; the project list is a \
                 prefix of the workspace"
                    .to_string(),
            ),
            coverage_path: Some(PathBuf::from("/ws")),
            coverage_cause: Some(TruncationCause::ScanEntries {
                limit: MAX_SCAN_ENTRIES,
            }),
            issues: Vec::new(),
        };

        let message = broker_truncation_message(&outcome);
        assert!(message.contains("/ws"), "{message}");
        assert!(
            message.contains(&format!(
                "scan-entry ceiling of {MAX_SCAN_ENTRIES} directories"
            )),
            "{message}"
        );
        assert!(message.contains("--project-path"), "{message}");
        assert!(
            !message.contains("automatic projects"),
            "the project budget is not the bound that cut this search: {message}"
        );
    }

    /// A project just past the broker's fixed depth is **not found**, not
    /// truncated: the configured depth is a search boundary ( review
    /// R10). The broker must not invent a truncation or a startup error where
    /// the search completed within its scope.
    #[test]
    fn a_project_beyond_the_default_depth_is_not_found_and_not_truncated() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        // Default depth is 8: a project nine directories down is outside it.
        let deep = root.join("a/b/c/d/e/f/g/h/deep-app");
        project_fixture(&deep);

        let report = discover_workspace_projects_report(&[root.to_path_buf()], &[]).unwrap();

        assert!(report.projects.is_empty(), "the depth boundary excluded it");
        assert!(
            report.warnings.is_empty(),
            "a depth boundary reports no truncation or partial warning"
        );
    }

    /// The broker and the native server must find the same roots for the same
    /// fixture. The broker's canonical `Project` roots are
    /// compared with the shared outcome the native server consumes.
    #[test]
    fn broker_and_native_agree_on_the_discovered_roots() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project_fixture(&root.join("app-a"));
        project_fixture(&root.join("apps/app-b"));
        module_fixture(&root.join("app-a/entry"));

        let broker = discover_workspace_projects(&[root.to_path_buf()], &[]).unwrap();
        let native = discover_projects(
            &[root.to_path_buf()],
            &DiscoveryConfig::default(),
            EnclosingSearch::Disabled,
        )
        .unwrap();

        let broker_roots: Vec<PathBuf> = roots(&broker);
        let mut native_roots: Vec<PathBuf> = native
            .projects
            .iter()
            .map(|project| project.root.canonicalize().unwrap())
            .collect();
        native_roots.sort();
        assert_eq!(broker_roots, native_roots);
    }

    /// The documented `--project-path` difference on the same fixture: the
    /// broker's explicit set *replaces* scanning (mapped to `explicit`), while
    /// the native `auto` policy validates the explicit roots and still
    /// supplements them from the workspace (which explicit roots do not count
    /// against). Neither entry point silently drops the explicit root.
    #[test]
    fn broker_replaces_scanning_where_native_auto_supplements() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let picked = root.join("picked");
        project_fixture(&picked);
        project_fixture(&root.join("other"));

        let broker =
            discover_workspace_projects(&[root.to_path_buf()], std::slice::from_ref(&picked))
                .unwrap();
        assert_eq!(
            roots(&broker),
            vec![canonical(&picked)],
            "the broker's explicit set replaces the scan"
        );

        let native = discover_projects(
            &[root.to_path_buf()],
            &DiscoveryConfig::new(
                DiscoveryMode::Auto,
                DEFAULT_SCAN_DEPTH,
                DEFAULT_MAX_PROJECTS,
                vec![picked.clone()],
            )
            .unwrap(),
            EnclosingSearch::Disabled,
        )
        .unwrap();
        let native_roots: Vec<PathBuf> = native.roots().map(|path| path.to_path_buf()).collect();
        assert_eq!(
            native_roots,
            vec![picked, root.join("other")],
            "native auto keeps the explicit root and supplements it"
        );
    }
}
