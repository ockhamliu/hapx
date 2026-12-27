// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx check`: the in-process native check.
//!
//! `hapx check` answers one question: **does the selected project context get
//! through the self-developed configuration/ArkTS analysis in process, and
//! does that analysis report any diagnostic at or above the failure
//! threshold?** It never runs `ohpm`, Hvigor, `node`, `java` or a compiler,
//! and it never starts an LSP server: the command links the same analysis core
//! the LSP uses and runs it as a library ([`CheckSession`]).
//!
//! # Discovery, plan, execution, render
//!
//! * **discovery** resolves the project ([`Project::discover`]) and the SDK
//!   root; production reads the filesystem and the hapx toolchain store, while
//!   tests inject a recording implementation.
//! * **plan** reuses the shared engineering selection
//!   ([`ProjectSelection::resolve`] over [`SelectionArgs`]): `--product`,
//!   `--modules`, `--build-mode` and working-directory inference are the same
//!   rules `build` and `sync` use. A rejected selection fails before analysis
//!   work, and the plan is immutable and carries no external command.
//! * **execution** runs one [`CheckSession`] over the project and SDK roots.
//!   A session that cannot start, a cancelled run, a truncated/unreadable input
//!   and a missing SDK are **incomplete**: they keep every diagnostic produced
//!   but never become success.
//! * **render** projects the one [`report::CheckResult`] into `human`, `short`,
//!   `json`, `jq` or `sarif`.
//!
//! # What success means
//!
//! Exit `0` means "the run completed within the implemented scope and found no
//! diagnostic at or above `--fail-on`". It is **not** a claim that the project
//! compiles: real compilation, resource compilation, packaging/signing and
//! device execution are outside this command, and the document lists them in
//! `unsupported` ([`report::UNSUPPORTED`]).
//!
//! # SDK state
//!
//! No toolchain executables are required: the selected toolchain is resolved
//! only to locate an installed SDK declaration tree (or `--sdk-root` names one).
//! With no usable SDK, configuration/syntax analysis still runs and reports, but
//! the result is incomplete (`sdk.status = "missing"`, exit `3`). A project with
//! no ArkTS targets makes the SDK inapplicable (`notApplicable`), which does not
//! fail the run; a session that cannot be built reports `unknown` rather than
//! mislabelling the state.
//!
//! A failed input read is a completeness term in the analysis core and is
//! enforced again here: a run that skipped an input it was asked to load is
//! `incomplete` even when its raw report claims otherwise.
//!
//! # Exit codes and streams
//!
//! The codes are documented on [`report`]. Human output streams: a completed
//! file's block is written to stdout as the run proceeds, and the final
//! rendering carries only the diagnostics the stream did not deliver, so each
//! one appears once. Progress, environment notices, the failure reason and the
//! completion status stay on stderr; a machine format's stdout is exactly its
//! document.

mod progress;
mod report;
mod stream;
mod watch;

use std::{
    cell::RefCell,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, bail};
use clap::Args;

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::host::WatchedChange;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::check::observer::CheckObserver;
use arkts_lsp::check::render::{RenderOptions, severity_name};
use arkts_lsp::check::{
    ApiGate, ChangeBatch, CheckSession, CheckWorkspace, CheckWorkspaceConfig, EXIT_INTERNAL,
    EXIT_USAGE, FailOn, Format, Invalidation, api_gate_name, incomplete_warnings, sdk_warnings,
};

use arkts_lsp::project::model::ProjectSeverity;

use crate::{
    cli::JsonArgs,
    context::Context,
    interrupt,
    output::{self, Status},
    prepare::DependencyArgs,
    project::{
        Project,
        selection::{ProjectSelection, SelectionArgs, SelectionSource},
    },
    toolchain::{self, ToolchainStore},
};

use report::{
    BACKEND, CheckResult, ConfigCoverage, CoverageReport, Diagnostic, EffectiveContext,
    FileCoverage, GeneratedSource, Outcome, PerformanceReport, SdkReport, SdkStatus, ToolchainRef,
    UNSUPPORTED, stage_coverage,
};

/// One `hapx check` invocation, before discovery runs.
#[derive(Args, Debug)]
#[command(
    mut_arg("modules", |arg| arg
        .help("Modules to analyse, as module or module@target; includes their local dependency closure")
        .long_help("Modules to analyse, as module or module@target. Repeated flags and comma-separated lists are accepted; at the project root the implicit selection is the product's effective module set, and inside a module that module is selected. The analysis range is the selected modules plus their declared local dependency closure; the native core still diagnoses the project-wide descriptor set, so this selection does not narrow which source files can report a diagnostic."))
)]
pub(crate) struct CheckArgs {
    /// The product, module and build-mode selection, shared with `hapx build`
    #[command(flatten)]
    pub selection: SelectionArgs,

    /// Dependency-preparation flags; `check` parses them only to refuse them
    #[command(flatten)]
    pub dependency: DependencyArgs,

    /// HarmonyOS project root; defaults to the project discovered from the working directory
    #[arg(
        long,
        value_name = "DIR",
        value_hint = clap::ValueHint::DirPath,
        help_heading = "Analysis scope"
    )]
    pub project_path: Option<PathBuf>,

    /// SDK declaration root to analyse against, overriding the selected toolchain's
    /// SDK; reading it needs no Node.js, Java, ohpm or Hvigor executable
    #[arg(
        long,
        value_name = "DIR",
        value_hint = clap::ValueHint::DirPath,
        help_heading = "Analysis scope"
    )]
    pub sdk_root: Option<PathBuf>,

    /// Emit the versioned `hapx-check/3` JSON document instead of the human report
    #[command(flatten)]
    pub json: JsonArgs,

    /// Emit `path:line:column` only; excludes `--json`, `--jq` and `--sarif`
    #[arg(long, conflicts_with_all = ["json", "jq", "sarif"], help_heading = "Output control")]
    pub short: bool,

    /// Emit the SARIF 2.1.0 log a code-scanning platform uploads instead of the
    /// human report; excludes `--json`, `--jq` and `--short`
    #[arg(long, conflicts_with_all = ["json", "jq", "short"], help_heading = "Output control")]
    pub sarif: bool,

    /// The least native diagnostic severity that fails the run
    #[arg(
        long,
        value_enum,
        default_value = "error",
        help_heading = "Output control"
    )]
    pub fail_on: FailOn,

    /// How many targets of one analysis group may run at once (default: the
    /// machine's parallelism, capped); this is a resource bound, not a rule or
    /// completeness knob
    #[arg(long, help_heading = "Output control")]
    pub max_parallel: Option<usize>,

    /// Keep checking after each project or dependency-input change until
    /// Ctrl-C; emits the versioned `hapx-check-watch/2` event stream with
    /// `--json`
    #[arg(long, help_heading = "Output control")]
    pub watch: bool,

    /// Kept for compatibility: human diagnostics stream by default, so this
    /// flag no longer changes the output. It remains a usage error for machine
    /// formats and `--watch`, exactly as before.
    #[arg(long, help_heading = "Output control")]
    pub stream_diagnostics: bool,
}

impl CheckArgs {
    /// The rendering these arguments select.
    fn format(&self) -> Format {
        if self.sarif {
            Format::Sarif
        } else if self.json.json || self.json.jq.is_some() {
            Format::Json
        } else if self.short {
            Format::Short
        } else {
            Format::Human
        }
    }
}

/// One check, as the plan builder sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckRequest {
    /// Explicit `--project-path`, if any.
    pub project_path: Option<PathBuf>,
    /// Explicit `--sdk-root`, if any.
    pub sdk_root: Option<PathBuf>,
    /// Effective working directory; the module-subdirectory rule applies to it.
    pub cwd: PathBuf,
    /// Global `--toolchain` override, if any.
    pub requested_toolchain: Option<String>,
    /// Global `--lang`, the explicit `.ets` grammar for this run.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    /// The shared product/module/build-mode selection.
    pub selection: SelectionArgs,
    pub format: Format,
    /// `--jq` expression applied to the JSON document, if any.
    pub jq: Option<String>,
    pub fail_on: FailOn,
    pub max_parallel: Option<usize>,
    /// Whether this request is a watch round.
    pub watch: bool,
}

/// Where the analysis SDK came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SdkOrigin {
    /// `--sdk-root`: no toolchain was resolved.
    Explicit,
    /// The selected toolchain's installed `sdk/default` directory.
    Toolchain,
}

/// The SDK input of one plan.
///
/// A missing SDK is a **fact of the plan**, not an empty path chosen later: the
/// run must be able to say which root was expected and why it was unusable,
/// and must never treat a placeholder as a real (empty) SDK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SdkPlan {
    /// The caller supplied a root, or a toolchain declared an installed SDK.
    Supplied {
        root: PathBuf,
        origin: SdkOrigin,
        toolchain: Option<ToolchainRef>,
    },
    /// No usable SDK declaration tree could be resolved.
    Missing {
        reason: String,
        toolchain: Option<ToolchainRef>,
    },
}

impl SdkPlan {
    fn root(&self) -> Option<PathBuf> {
        match self {
            Self::Supplied { root, .. } => Some(root.clone()),
            Self::Missing { .. } => None,
        }
    }

    fn toolchain(&self) -> Option<ToolchainRef> {
        match self {
            Self::Supplied { toolchain, .. } | Self::Missing { toolchain, .. } => toolchain.clone(),
        }
    }

    fn missing_reason(&self) -> Option<&str> {
        match self {
            Self::Supplied { .. } => None,
            Self::Missing { reason, .. } => Some(reason),
        }
    }

    /// The path the analysis session should scan.
    ///
    /// For [`SdkPlan::Missing`] there is no SDK, so the analysis is given no
    /// declared root. The empty path is an internal "no root" sentinel, never
    /// rendered: the report records `sdk.status = "missing"` and the reason,
    /// and the CLI-level completeness rule makes the run incomplete. Treating
    /// it as a real root would be the "fake empty SDK" this design forbids.
    fn session_root(&self) -> PathBuf {
        match self {
            Self::Supplied { root, .. } => root.clone(),
            Self::Missing { .. } => PathBuf::new(),
        }
    }

    fn describe(&self) -> Vec<String> {
        match self {
            Self::Supplied {
                root,
                origin,
                toolchain,
            } => {
                let mut lines = Vec::new();
                if let Some(toolchain) = toolchain {
                    lines.push(format!(
                        "toolchain {} ({})",
                        toolchain.name,
                        toolchain.root.display()
                    ));
                }
                lines.push(format!(
                    "sdk {} ({})",
                    root.display(),
                    match origin {
                        SdkOrigin::Explicit => "--sdk-root override; no toolchain resolved",
                        SdkOrigin::Toolchain => "selected toolchain's installed sdk/default",
                    }
                ));
                lines
            }
            Self::Missing { reason, toolchain } => {
                let mut lines = Vec::new();
                if let Some(toolchain) = toolchain {
                    lines.push(format!(
                        "toolchain {} ({})",
                        toolchain.name,
                        toolchain.root.display()
                    ));
                }
                lines.push(format!("sdk (missing: {reason})"));
                lines
            }
        }
    }
}

/// The project and SDK discovery resolved.
#[derive(Debug, Clone)]
pub(crate) struct Discovered {
    pub project: Project,
    pub sdk: SdkPlan,
}

/// The discovery seam between the plan and the host.
pub(crate) trait CheckDiscovery {
    fn resolve(&self, request: &CheckRequest) -> Result<Discovered>;
}

/// The immutable configuration of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckPlan {
    pub project_root: PathBuf,
    /// The analysis input closure a watch subscribes to; absent for one-shot
    /// runs, which have no watcher.
    pub watch: Option<watch::WatchPlan>,
    /// The environment inputs a watch subscribes and the selection documents
    /// its workspace identity hashes. Computed for every plan: discovering them
    /// is a few small reads and the list is also the workspace identity's
    /// selection half.
    pub environment: watch::EnvironmentInputs,
    /// The content digest of [`environment`](Self::environment)'s selection
    /// files, computed once per plan build. A watch round copies it instead of
    /// re-reading the files.
    pub selection_generation: String,
    pub sdk: SdkPlan,
    /// Global `--lang`, the explicit `.ets` grammar for this run.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    pub selection: ProjectSelection,
    /// Selected modules plus their local dependency closure; the analysis
    /// target set and module-level configuration are scoped to this list.
    pub analysis_modules: Vec<String>,
    /// Declared local dependency edges that name no project module. They make
    /// the run incomplete rather than silently shrinking the scope.
    pub unresolved_dependencies: Vec<String>,
    /// Declared/generated source roots and dynamic source-generation facts.
    pub generated_sources: Vec<GeneratedSource>,
    pub format: Format,
    pub jq: Option<String>,
    pub fail_on: FailOn,
    pub max_parallel: Option<usize>,
}

impl CheckPlan {
    /// The context the watch-start event reports before the first round has
    /// observed the SDK. The per-round result carries the observed
    /// [`report::SdkReport`], which is the authoritative one.
    pub(crate) fn effective_context(&self) -> report::EffectiveContext {
        report::EffectiveContext {
            project: self.project_root.clone(),
            product: self.selection.product.clone(),
            build_mode: self.selection.build_mode.clone(),
            modules: self.selection.specs(),
            sdk: report::SdkReport {
                status: report::SdkStatus::Unknown,
                root: self.sdk.root(),
                toolchain: self.sdk.toolchain(),
                reason: Some(
                    "the watch start is emitted before the first round observes the SDK".to_owned(),
                ),
            },
        }
    }
}

/// One in-process analysis, as the result builder sees it.
///
/// It mirrors the checker's own completeness terms. [`execute`] combines them
/// with the plan's SDK state; no renderer re-derives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnalysisReport {
    pub ran: bool,
    /// The raw report claimed a whole-project answer.
    pub complete: bool,
    /// One sentence per completeness term that is false.
    pub incomplete_reasons: Vec<String>,
    pub profile: CheckProfile,
    pub targets: usize,
    pub checked: usize,
    /// Every enumerated target, root-relative.
    pub target_paths: Vec<String>,
    /// The targets this run actually checked, root-relative.
    pub checked_targets: Vec<String>,
    pub unreadable: Vec<String>,
    pub truncated: bool,
    pub input_failures: usize,
    pub api_gate: ApiGate,
    pub cancelled: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub issues: Vec<String>,
    /// Environment/project notices for stderr.
    pub notices: Vec<String>,
    pub sdk_available: bool,
    /// Descriptor documents the configuration pass examined.
    pub config_files: usize,
    /// At least one descriptor role loaded a verified configuration schema.
    pub config_schema: bool,
    /// Why the SDK could not be indexed, when it could not.
    pub sdk_unavailable_reason: Option<String>,
    /// Why the analysis never ran, when it did not.
    pub unavailable_reason: Option<String>,
    /// Observation-only timing; the verdict never reads it.
    pub elapsed_millis: u64,
    pub peak_rss_bytes: u64,
}

impl AnalysisReport {
    /// The analysis a run that has no usable answer leaves behind.
    ///
    /// Two callers: a session that could not be built, and a watch round whose
    /// host was restarted after a publication that did not commit. Both have no
    /// snapshot a document may be projected from, so the report claims no
    /// targets and no per-file facts; the reason is the only completeness term
    /// and the document stays self-consistent (`files.len() == targets`, both
    /// zero) instead of mixing the round's old enumeration with a fresh session.
    fn unavailable(reason: String) -> Self {
        Self {
            ran: false,
            complete: false,
            incomplete_reasons: Vec::new(),
            profile: CheckProfile::Full,
            targets: 0,
            checked: 0,
            target_paths: Vec::new(),
            checked_targets: Vec::new(),
            unreadable: Vec::new(),
            truncated: false,
            input_failures: 0,
            api_gate: ApiGate::NotRequired,
            cancelled: false,
            diagnostics: Vec::new(),
            issues: Vec::new(),
            notices: Vec::new(),
            sdk_available: false,
            config_files: 0,
            config_schema: false,
            sdk_unavailable_reason: None,
            unavailable_reason: Some(reason),
            elapsed_millis: 0,
            peak_rss_bytes: 0,
        }
    }
}

/// The in-process analysis seam.
///
/// Production is [`NativeAnalysis`], which runs [`CheckSession`]. A unit test
/// supplies a fixed [`AnalysisReport`], so the result/exit-code logic is
/// assertable without a filesystem and without a process.
pub(crate) trait AnalysisRunner {
    fn run(&self, plan: &CheckPlan) -> AnalysisReport;

    /// [`run`](Self::run) with a presentation attached.
    ///
    /// The default ignores the observer: a test flow that only cares about the
    /// result model does not have to build one. Production overrides this and
    /// threads the observer into the session; the report path is the same.
    fn run_observed(
        &self,
        plan: &CheckPlan,
        observer: Option<Arc<dyn CheckObserver>>,
    ) -> AnalysisReport {
        let _ = observer;
        self.run(plan)
    }
}

/// Production discovery: the filesystem plus the hapx toolchain store.
pub(crate) struct FilesystemCheckDiscovery {
    store: ToolchainStore,
}

impl FilesystemCheckDiscovery {
    pub(crate) fn open() -> Result<Self> {
        Ok(Self {
            store: ToolchainStore::open()?,
        })
    }
}

/// Read the root `oh-package.json5` when it exists.
///
/// `check` does not consume the package's values, but a present-and-unparseable
/// root package is a declared project input the command cannot interpret:
/// treating it as success would be the same false green the module manifests
/// do not allow. A missing root package is accepted (an unbuilt source tree
/// need not carry one); only a present file must parse. This runs in the plan
/// phase so a rejected input produces exit `2` with a message naming the file,
/// before any analysis work.
fn validate_root_oh_package(root: &Path) -> Result<()> {
    let path = root.join("oh-package.json5");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => bail!("root oh-package.json5 could not be read: {error}"),
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("root oh-package.json5 is not valid UTF-8"))?;
    hapx_project::manifest::parse_oh_package(&text, &path).map_err(|error| {
        let field = error
            .field
            .as_deref()
            .map(|field| format!(" (field `{field}`)"))
            .unwrap_or_default();
        anyhow::anyhow!(
            "root oh-package.json5 could not be parsed: {}{field}",
            error.message
        )
    })?;
    Ok(())
}

impl CheckDiscovery for FilesystemCheckDiscovery {
    fn resolve(&self, request: &CheckRequest) -> Result<Discovered> {
        let project = match &request.project_path {
            Some(path) => {
                if !path.is_dir() {
                    bail!(
                        "project path {} is not an existing directory; pass a HarmonyOS project root",
                        path.display()
                    );
                }
                Project::discover(path)?
            }
            None => Project::discover(&request.cwd)?,
        };
        let sdk = match &request.sdk_root {
            Some(root) => SdkPlan::Supplied {
                root: root.clone(),
                origin: SdkOrigin::Explicit,
                toolchain: None,
            },
            // Declarations need no `ohpm`/`node`/`java`/Hvigor executable:
            // `resolve_available` only selects a registered installation, and a
            // missing one is a missing SDK, not a usage error.
            None => match self
                .store
                .resolve_available(request.requested_toolchain.as_deref(), &project.root)?
            {
                Some(toolchain) => {
                    let reference = ToolchainRef {
                        name: toolchain.name.clone(),
                        root: toolchain.root.clone(),
                    };
                    match toolchain.sdk_root() {
                        Ok(root) => SdkPlan::Supplied {
                            root,
                            origin: SdkOrigin::Toolchain,
                            toolchain: Some(reference),
                        },
                        Err(error) => SdkPlan::Missing {
                            reason: format!("{error:#}"),
                            toolchain: Some(reference),
                        },
                    }
                }
                None => SdkPlan::Missing {
                    reason: "no DevEco Studio or Command Line Tools installation was found; run `hapx toolchain link <path>` or pass --sdk-root".to_owned(),
                    toolchain: None,
                },
            },
        };
        Ok(Discovered { project, sdk })
    }
}

/// The selected modules' declared source roots and the project's dynamic
/// source-generation fact.
///
/// An existing source root is enumerated by the normal scoped loader; an absent
/// one is a required input the static model cannot replace, so the run is
/// incomplete. A dynamic `hvigorfile.ts` is a declared limitation, not a guessed
/// compile outcome.
fn generated_source_coverage(project: &Project, modules: &[String]) -> Vec<GeneratedSource> {
    let mut sources = Vec::new();
    for name in modules {
        let Some(module) = project.modules.iter().find(|module| module.name == *name) else {
            continue;
        };
        // The generated-source fact uses the analysis model's rule — module.json5
        // `srcEntry`, then an existing ets/ts root, else the expected ets root — so
        // no second "ets exists" heuristic can disagree with the loader.
        let manifest_path = module.source_dir.join("src/main/module.json5");
        let manifest = std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|text| {
                hapx_project::manifest::parse_module_json5(&text, &manifest_path).ok()
            });
        let root = hapx_project::facts::resolve_source_root(
            &module.source_dir,
            manifest.as_ref(),
            |path| path.is_dir(),
        );
        let relative = root
            .strip_prefix(&project.root)
            .unwrap_or(&root)
            .to_string_lossy()
            .replace('\\', "/");
        match std::fs::metadata(&root) {
            Ok(metadata) if metadata.is_dir() => {
                if let Err(error) = std::fs::read_dir(&root) {
                    sources.push(GeneratedSource {
                        module: name.clone(),
                        path: relative.clone(),
                        status: "unreadable",
                        reason: Some(format!(
                            "declared source root {relative} cannot be read ({error}); its generated contents are unknown"
                        )),
                    });
                } else {
                    sources.push(GeneratedSource {
                        module: name.clone(),
                        path: relative.clone(),
                        status: "enumerated",
                        reason: None,
                    });
                }
            }
            Ok(_) => sources.push(GeneratedSource {
                module: name.clone(),
                path: relative.clone(),
                status: "unreadable",
                reason: Some(format!(
                    "declared source root {relative} is not a directory; its generated contents cannot be enumerated"
                )),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                sources.push(GeneratedSource {
                    module: name.clone(),
                    path: relative.clone(),
                    status: "missing",
                    reason: Some(format!(
                        "declared source root {relative} is missing; generated contents cannot be statically determined"
                    )),
                });
            }
            Err(error) => sources.push(GeneratedSource {
                module: name.clone(),
                path: relative.clone(),
                status: "unreadable",
                reason: Some(format!(
                    "declared source root {relative} cannot be read ({error}); its generated contents are unknown"
                )),
            }),
        }
        // A module hvigorfile is per-module, not project-wide; oh_modules is not a
        // project module and is never enumerated here.
        if module.source_dir.join("hvigorfile.ts").exists() {
            sources.push(GeneratedSource {
                module: name.clone(),
                path: module
                    .source_dir
                    .join("hvigorfile.ts")
                    .strip_prefix(&project.root)
                    .unwrap_or(&module.source_dir.join("hvigorfile.ts"))
                    .to_string_lossy()
                    .replace('\\', "/"),
                status: "dynamic",
                reason: Some(
                    "hvigorfile.ts may generate source roots or configuration that the static manifests do not declare; those generated inputs are not guessed".to_owned(),
                ),
            });
        }
    }
    if project.root.join("hvigorfile.ts").exists() {
        sources.push(GeneratedSource {
            module: "(project)".to_owned(),
            path: "hvigorfile.ts".to_owned(),
            status: "dynamic",
            reason: Some(
                "hvigorfile.ts may generate source roots or configuration that the static manifests do not declare; those generated inputs are not guessed".to_owned(),
            ),
        });
    }
    sources.sort_by(|left, right| {
        left.module
            .cmp(&right.module)
            .then_with(|| left.path.cmp(&right.path))
    });
    sources
}

/// Build the immutable plan for one check.
///
/// Every rejected input — a path that is not a project, an unknown product,
/// module, target or build mode, an explicit target the product does not build
/// — fails here, before the analysis starts. A missing SDK is **not** a plan
/// error: it is recorded as [`SdkPlan::Missing`] so the run can still produce
/// configuration/syntax diagnostics and report the gap.
pub(crate) fn build_plan(
    request: &CheckRequest,
    discovery: &dyn CheckDiscovery,
) -> Result<CheckPlan> {
    let discovered = discovery.resolve(request)?;
    validate_root_oh_package(&discovered.project.root)?;
    let selection =
        ProjectSelection::resolve(&discovered.project, &request.selection, &request.cwd)?;
    let closure = selection.analysis_closure(&discovered.project);
    let generated_sources = generated_source_coverage(&discovered.project, &closure.modules);
    let watch_modules = closure
        .modules
        .iter()
        .filter_map(|name| {
            discovered
                .project
                .modules
                .iter()
                .find(|module| module.name == *name)
                .map(|module| module.source_dir.clone())
        })
        .collect::<Vec<_>>();
    let mut environment = environment_inputs(&discovered.sdk, &discovered.project.root);
    for file in &mut environment.selection_files {
        *file = arkts_lsp::text::normalize_path_spelling(&*file);
    }
    let selection_generation = arkts_lsp::check::EnvironmentIdentity::selection(
        &arkts_lsp::base_db::FsLoaderIo,
        &environment.selection_files,
    );
    let watch = request.watch.then(|| {
        watch::WatchPlan::discover(&discovered.project.root, &watch_modules)
            .with_environment(environment.clone())
    });
    Ok(CheckPlan {
        project_root: discovered.project.root.clone(),
        watch,
        environment,
        selection_generation,
        sdk: discovered.sdk,
        language_mode: request.language_mode,
        selection,
        analysis_modules: closure.modules,
        unresolved_dependencies: closure.unresolved,
        generated_sources,
        format: request.format,
        jq: request.jq.clone(),
        fail_on: request.fail_on,
        max_parallel: request
            .max_parallel
            .map(arkts_lsp::check::batch::normalize_bound),
    })
}

/// The environment inputs of one plan: the selected SDK declaration trees, the
/// schema adapter's input surface and the toolchain-selection documents.
///
/// The SDK half is derived from the selected root's **declaration root shapes**
/// (the same bounded discovery the analysis performs), not a recursive walk of
/// the whole installation. A missing or not-yet-created SDK root is still named,
/// so its creation wakes the watch; a missing SDK that still names a selected
/// toolchain also subscribes that toolchain's root, so relinking or installing
/// its `sdk` wakes a re-plan. Selection documents are resolved through the
/// owning `toolchain` module, so the watch observes exactly the files the plan
/// reads; `selection_files` is their subset, hashed into the workspace identity.
/// A selection input that cannot be resolved is recorded as a warning rather
/// than silently reducing coverage.
fn environment_inputs(sdk: &SdkPlan, project_root: &Path) -> watch::EnvironmentInputs {
    let mut environment = watch::EnvironmentInputs {
        ..watch::EnvironmentInputs::default()
    };
    match toolchain::selection_watch_inputs(project_root) {
        Ok(selection) => {
            environment
                .selection_files
                .extend(selection.files.iter().cloned());
            environment.files.extend(selection.files);
            environment.dirs.extend(selection.dirs);
        }
        Err(error) => environment.warnings.push(format!(
            "the toolchain-selection inputs could not be resolved ({error:#}); their changes will not wake the watch"
        )),
    }
    let sdk_root = sdk.session_root();
    if !sdk_root.as_os_str().is_empty() {
        let view = arkts_lsp::base_db::SeamView::new(&arkts_lsp::base_db::FsLoaderIo);
        let roots =
            arkts_lsp::resolution::sdk::SdkModel::declaration_roots_in(&view, sdk_root.as_path());
        if roots.is_empty() {
            // The root declares nothing (yet): watch the root itself so its
            // creation/replacement is observed, then re-plan.
            environment.dirs.push(sdk_root.clone());
            environment.files.push(sdk_root.clone());
        } else {
            environment.roots.extend(roots);
        }
        // `sdk-pkg.json` sits beside the declaration trees; subscribing the root
        // non-recursively catches its rewrite/replacement without walking the
        // installation.
        environment.dirs.push(sdk_root);
    }
    if let Some(toolchain) = sdk.toolchain() {
        // A missing SDK still names the selected installation. Watching its root
        // (or the nearest parent when it is gone) observes a relink/install that
        // gives the toolchain an SDK again.
        environment.dirs.push(toolchain.root.clone());
        let schema = arkts_lsp::config_lang::schema::watch_inputs(&toolchain.root);
        environment.roots.extend(schema.roots);
        environment.dirs.extend(schema.dirs);
        environment.files.extend(schema.files);
    }
    for roots in [
        &mut environment.roots,
        &mut environment.dirs,
        &mut environment.files,
    ] {
        roots.sort();
        roots.dedup();
    }
    environment
}

/// The `--verbose` account of a plan.
fn describe_plan(plan: &CheckPlan) -> Vec<String> {
    let mut lines = plan.selection.describe();
    lines.extend(plan.sdk.describe());
    lines.push(format!(
        "backend {BACKEND} (in-process analysis; starts no external process)"
    ));
    lines.push(format!(
        "analysis profile {} (internal stage prefix; not a public option)",
        report::ANALYSIS_PROFILE
    ));
    lines.push(format!("fail-on {}", plan.fail_on.as_str()));
    lines.push(format!(
        "analysis parallelism {}",
        plan.max_parallel
            .map_or_else(|| "auto".to_owned(), |bound| bound.to_string())
    ));
    lines
}

/// Whether the run reaches rules that need SDK declarations.
///
/// The analysis profile is fixed to the broadest prefix, so this is "the
/// profile reaches an API-gated rule and there is at least one ArkTS target".
/// A project with no targets makes the SDK inapplicable rather than missing.
fn sdk_is_required(profile: CheckProfile, targets: usize) -> bool {
    profile.reaches_api_gated_rules() && targets > 0
}

/// What the SDK state of one run is, from the plan's expectation and the
/// session's observation.
fn sdk_report(plan: &CheckPlan, analysis: &AnalysisReport) -> SdkReport {
    let root = plan.sdk.root();
    let toolchain = plan.sdk.toolchain();
    if !analysis.ran {
        // The session never observed the SDK: keep the plan's "no SDK" fact, else
        // report unknown rather than "not applicable" (targets still need one).
        if plan.sdk.missing_reason().is_some() {
            return SdkReport {
                status: SdkStatus::Missing,
                root,
                toolchain,
                reason: plan.sdk.missing_reason().map(str::to_owned),
            };
        }
        return SdkReport {
            status: SdkStatus::Unknown,
            root,
            toolchain,
            reason: Some(format!(
                "the analysis session could not be built, so the SDK state was not observed: {}",
                analysis
                    .unavailable_reason
                    .as_deref()
                    .unwrap_or("unknown analysis error")
            )),
        };
    }
    if analysis.sdk_available {
        return SdkReport {
            status: SdkStatus::Resolved,
            root,
            toolchain,
            reason: None,
        };
    }
    if !sdk_is_required(analysis.profile, analysis.targets) {
        return SdkReport {
            status: SdkStatus::NotApplicable,
            root,
            toolchain,
            reason: Some(analysis.sdk_unavailable_reason.clone().unwrap_or_else(|| {
                "the run has no ArkTS targets, so no SDK-dependent rule applies".to_owned()
            })),
        };
    }
    SdkReport {
        status: SdkStatus::Missing,
        root,
        toolchain,
        reason: Some(
            plan.sdk
                .missing_reason()
                .map(str::to_owned)
                .or_else(|| analysis.sdk_unavailable_reason.clone())
                .unwrap_or_else(|| "the SDK declarations could not be indexed".to_owned()),
        ),
    }
}

/// Turn one plan and one analysis report into the single result model.
fn relative_paths(root: &Path, paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

fn result_from(plan: &CheckPlan, analysis: &AnalysisReport) -> CheckResult {
    let sdk = sdk_report(plan, analysis);
    let sdk_status = sdk.status;
    let mut reasons = Vec::new();
    if let Some(reason) = &analysis.unavailable_reason {
        reasons.push(reason.clone());
    }
    reasons.extend(analysis.incomplete_reasons.iter().cloned());
    if analysis.input_failures > 0
        && !analysis
            .incomplete_reasons
            .iter()
            .any(|reason| reason.contains("input read"))
    {
        reasons.push(format!(
            "{} input read(s) failed during the load; the analysis is missing an input it was \
             asked to load",
            analysis.input_failures
        ));
    }
    if let (SdkStatus::Missing, Some(reason)) = (sdk.status, sdk.reason.as_deref()) {
        reasons.push(format!(
            "the SDK is missing ({reason}); SDK-dependent rules did not run"
        ));
    }

    let mut notices = analysis.notices.clone();
    if let (SdkStatus::Missing, Some(reason)) = (sdk.status, sdk.reason.as_deref()) {
        notices.push(format!("SDK declarations were not indexed: {reason}"));
    }

    let mut result = CheckResult {
        context: EffectiveContext {
            project: plan.project_root.clone(),
            product: plan.selection.product.clone(),
            build_mode: plan.selection.build_mode.clone(),
            modules: plan.selection.specs(),
            sdk,
        },
        coverage: CoverageReport {
            analysis_modules: plan.analysis_modules.clone(),
            files: analysis
                .target_paths
                .iter()
                .map(|path| FileCoverage {
                    path: path.clone(),
                    status: if analysis.checked_targets.contains(path) {
                        "checked"
                    } else if analysis.unreadable.contains(path) {
                        "unreadable"
                    } else {
                        "not-checked"
                    },
                })
                .collect(),
            generated_sources: plan.generated_sources.clone(),
            targets: analysis.targets,
            checked: analysis.checked,
            unreadable: analysis.unreadable.clone(),
            truncated: analysis.truncated,
            input_failures: analysis.input_failures,
            api_gate: api_gate_name(analysis.api_gate),
            stages: stage_coverage(analysis.profile, analysis.api_gate),
            config: ConfigCoverage {
                files: analysis.config_files,
                schema: analysis.config_schema,
            },
        },
        performance: PerformanceReport {
            elapsed_ms: analysis.elapsed_millis,
            peak_rss_bytes: analysis.peak_rss_bytes,
        },
        diagnostics: analysis.diagnostics.clone(),
        issues: analysis.issues.clone(),
        unsupported: UNSUPPORTED.to_vec(),
        fail_on: plan.fail_on,
        outcome: Outcome::Success,
        cancelled: analysis.cancelled,
        notices,
    };
    // Completeness is the intersection of the analysis core's terms, the CLI-level
    // SDK state and the input-read count. `input_failures` repeats a term of
    // `CheckReport::is_complete` on purpose: the CLI's answer must not drift with
    // that helper, and a skipped input is never success.
    let complete = analysis.ran
        && analysis.complete
        && analysis.input_failures == 0
        && !matches!(sdk_status, SdkStatus::Missing | SdkStatus::Unknown);
    result.outcome = if !complete {
        Outcome::Incomplete {
            reason: if reasons.is_empty() {
                "the check did not complete".to_owned()
            } else {
                format!("the check is incomplete: {}", reasons.join("; "))
            },
        }
    } else {
        let count = result.diagnostics_at_or_above(plan.fail_on);
        if count == 0 {
            Outcome::Success
        } else {
            Outcome::Failed {
                reason: format!(
                    "{count} diagnostic(s) at or above --fail-on {} ({} target(s) checked)",
                    plan.fail_on.as_str(),
                    analysis.checked
                ),
            }
        }
    };
    result
}

/// Run one in-process analysis and render the facts into one [`CheckResult`].
///
/// There is deliberately no process-execution seam here: the command has no
/// external tool to invoke, so it links [`CheckSession`] directly. Tests
/// replace [`AnalysisRunner`], never a command executor.
#[cfg(test)]
pub(crate) fn execute(plan: &CheckPlan, analysis: &dyn AnalysisRunner) -> CheckResult {
    execute_observed(plan, analysis, None)
}

/// [`execute`] with a presentation observer.
///
/// The observer reaches only [`AnalysisRunner::run_observed`]; it cannot
/// change the plan, the result model or the exit code. A run cancelled before
/// the analysis starts produces no phase event at all, which is why a caller
/// must treat "no `RunFinished`" as "clear the presentation", not as a fact
/// about the run.
pub(crate) fn execute_observed(
    plan: &CheckPlan,
    analysis: &dyn AnalysisRunner,
    observer: Option<Arc<dyn CheckObserver>>,
) -> CheckResult {
    if interrupt::token().is_cancelled() {
        return cancelled_before_analysis(plan);
    }
    let started = std::time::Instant::now();
    let report = analysis.run_observed(plan, observer);
    finish_result(plan, report, started)
}

/// The result of a run that was cancelled before its analysis started.
///
/// Both the one-shot path and a watch round answer this identically: "stopped
/// before any work" is cancellation, never a clean or an invented report.
fn cancelled_before_analysis(plan: &CheckPlan) -> CheckResult {
    result_from(
        plan,
        &AnalysisReport {
            cancelled: true,
            unavailable_reason: Some(
                "the check was cancelled before the analysis started".to_owned(),
            ),
            ..AnalysisReport::unavailable(String::new())
        },
    )
}

/// Fold the command's own completeness gaps and the observation-only
/// measurements into one finished analysis report, then model the result.
///
/// The gaps are the plan's generated sources, which the analysis cannot speak
/// for; elapsed time and peak RSS are measurements the verdict never reads. Both
/// the one-shot run and a watch round go through here, so their results are the
/// same function of the same facts.
fn finish_result(
    plan: &CheckPlan,
    mut report: AnalysisReport,
    started: std::time::Instant,
) -> CheckResult {
    report.elapsed_millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    report.peak_rss_bytes = peak_rss_bytes();
    let gaps: Vec<String> = plan
        .generated_sources
        .iter()
        .filter(|source| matches!(source.status, "missing" | "unreadable"))
        .filter_map(|source| source.reason.clone())
        .collect();
    if !gaps.is_empty() {
        report.complete = false;
        report.issues.extend(gaps.iter().cloned());
        report.incomplete_reasons.extend(gaps);
    }
    result_from(plan, &report)
}

/// Observation-only peak resident set size, in bytes.
///
/// `ru_maxrss` is bytes on macOS and KiB on Linux; a platform without
/// `getrusage` reports 0 rather than inventing a measurement.
fn peak_rss_bytes() -> u64 {
    #[cfg(unix)]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: `getrusage` initializes the struct on success; the value is
        // read only after a zero return.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0 {
            let usage = unsafe { usage.assume_init() };
            let max = usage.ru_maxrss.max(0) as u64;
            return if cfg!(target_os = "macos") {
                max
            } else {
                max.saturating_mul(1024)
            };
        }
        0
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Production execution: one in-process [`CheckSession`] at the fixed broadest
/// stage prefix.
pub(crate) struct NativeAnalysis;

impl AnalysisRunner for NativeAnalysis {
    fn run(&self, plan: &CheckPlan) -> AnalysisReport {
        self.run_observed(plan, None)
    }

    fn run_observed(
        &self,
        plan: &CheckPlan,
        observer: Option<Arc<dyn CheckObserver>>,
    ) -> AnalysisReport {
        // `new_observed_scoped` announces `Initializing` before discovery and
        // filters the project to the selected modules plus their dependency closure
        // before the host is built; no observer keeps the non-streaming constructor.
        let session = match observer {
            Some(observer) => CheckSession::new_observed_scoped(
                plan.project_root.clone(),
                plan.sdk.session_root(),
                CheckProfile::Full,
                LoadBudget::default(),
                plan.analysis_modules.clone(),
                interrupt::token(),
                observer,
            ),
            None => CheckSession::new_with_cancellation_scoped(
                plan.project_root.clone(),
                plan.sdk.session_root(),
                CheckProfile::Full,
                LoadBudget::default(),
                plan.analysis_modules.clone(),
                interrupt::token(),
            ),
        };
        let mut session = match session {
            Ok(session) => session,
            Err(error) => {
                return AnalysisReport::unavailable(format!(
                    "the analysis session could not be built: {error}"
                ));
            }
        };
        session = session.with_language_mode_override(plan.language_mode);
        if let Some(toolchain) = plan.sdk.toolchain() {
            // The schema adapter reads the selected DevEco installation's verified
            // schemas; an explicit `--sdk-root` has no toolchain to derive it from,
            // so those roles stay NoSchema and the config stage reports `partial`.
            session = session.with_schema_root(Some(toolchain.root));
        }
        if let Some(bound) = plan.max_parallel {
            session = session.with_parallelism(bound);
        }
        // The resolved `--product` (and a single module@target) is the
        // engineering selection the 8xxx applicability report reads. The
        // shared manifest model does not parse `buildModeSet`, so passing
        // `--build-mode` here would mark the context unverifiable; the
        // selection stays explicit about that limitation instead of inventing
        // a build-mode rule.
        let target = {
            let mut targets = plan
                .selection
                .modules
                .iter()
                .filter_map(|module| module.target.clone())
                .collect::<std::collections::BTreeSet<_>>();
            (targets.len() == 1).then(|| targets.pop_first()).flatten()
        };
        session = session.with_selection(applicability_selection(plan, target));
        let report = session.run();
        analysis_of(plan, &session, report)
    }
}

fn applicability_selection(
    plan: &CheckPlan,
    target: Option<String>,
) -> hapx_project::config::SelectionRequest {
    // The shared project model now retains `app.buildModeSet`, so a build mode
    // the caller selected explicitly is a real selection dimension. A
    // *defaulted* mode (`debug` when no flag or IDE value named one) is not a
    // request: passing it would claim a selection the caller never made, and a
    // project with no `buildModeSet` would turn every report silent.
    let build_mode = match plan.selection.build_mode_source {
        SelectionSource::CommandLine | SelectionSource::Ide => {
            Some(plan.selection.build_mode.clone())
        }
        SelectionSource::Default | SelectionSource::Inferred => None,
    };
    hapx_project::config::SelectionRequest {
        product: Some(plan.selection.product.clone()),
        target,
        build_mode,
    }
}

const PROJECT_WARNING_PREFIX: &str = "project issue (warning): ";

fn emit_notices(result: &CheckResult, context: &Context, human: bool) {
    if context.quiet {
        return;
    }
    for notice in result.notices() {
        if human {
            let message = notice
                .strip_prefix(PROJECT_WARNING_PREFIX)
                .unwrap_or(&notice);
            let title = arkts_lsp::check::render::render_diagnostic_title(
                "warning",
                "",
                message,
                output::stderr_colors(),
            );
            anstream::eprintln!("{title}");
        } else {
            output::warning(context, notice);
        }
    }
}

/// Render one session's report into the command's analysis fact model.
///
/// This is the whole of "what the CLI knows about a run": the session's own
/// report plus the configuration pass and the notices the result model carries.
/// A one-shot run and a watch round call it on their session, so the two cannot
/// drift into different accounts of the same report.
fn analysis_of(
    plan: &CheckPlan,
    session: &CheckSession,
    report: arkts_lsp::check::CheckReport,
) -> AnalysisReport {
    let mut notices = if interrupt::token().is_cancelled() || plan.sdk.missing_reason().is_some() {
        Vec::new()
    } else {
        sdk_warnings(session)
    };
    let diagnostics = report
        .diagnostics()
        .iter()
        .map(|diagnostic| Diagnostic {
            path: diagnostic.path.clone(),
            line: diagnostic.line,
            column: diagnostic.column,
            offset: diagnostic.offset,
            severity: severity_name(diagnostic.severity),
            code: Some(diagnostic.code_number()),
            rule: diagnostic.code_number().to_string(),
            message: diagnostic.message.clone(),
            source: "arkts",
            span: diagnostic.span,
            excerpt: diagnostic.excerpt.clone(),
        })
        .collect::<Vec<_>>();
    let config = if report.cancelled() {
        arkts_lsp::check::config::ConfigReport {
            diagnostics: Vec::new(),
            files: 0,
            missing: Vec::new(),
            schema_available: false,
        }
    } else {
        arkts_lsp::check::config::diagnostics(session, report.issues())
    };
    let mut diagnostics = diagnostics;
    diagnostics.extend(config.diagnostics.iter().map(|diagnostic| Diagnostic {
        path: diagnostic.path.clone(),
        line: diagnostic.line,
        column: diagnostic.column,
        offset: diagnostic.offset,
        severity: severity_name(diagnostic.severity),
        code: None,
        rule: format!("config.{}", diagnostic.code),
        message: diagnostic.message.clone(),
        source: diagnostic.source,
        span: diagnostic.span,
        excerpt: diagnostic.excerpt.clone(),
    }));
    diagnostics.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.offset.cmp(&right.offset))
            .then_with(|| left.rule.cmp(&right.rule))
            .then_with(|| left.message.cmp(&right.message))
    });
    diagnostics.dedup();
    notices.extend(
        config
            .missing
            .iter()
            .map(|path| format!("missing optional file {path}")),
    );

    let mut issues = report
        .issues()
        .iter()
        .map(|issue| issue.message.clone())
        .collect::<Vec<_>>();
    issues.extend(plan.unresolved_dependencies.iter().cloned());
    // A Warning issue is informational; an Error issue is a required input the
    // analysis could not read, so it joins the incompleteness reason (printed at
    // error level), not the warning notices. Both keep the file name.
    notices.extend(
        report
            .issues()
            .iter()
            .filter(|issue| issue.severity == ProjectSeverity::Warning)
            .map(|issue| format!("{PROJECT_WARNING_PREFIX}{}", issue.message)),
    );
    let mut incomplete_reasons = if report.is_complete() {
        Vec::new()
    } else {
        incomplete_warnings(&report)
    };
    incomplete_reasons.extend(
        report
            .issues()
            .iter()
            .filter(|issue| issue.severity == ProjectSeverity::Error)
            .map(|issue| issue.message.clone()),
    );
    incomplete_reasons.extend(plan.unresolved_dependencies.iter().cloned());
    let sdk_unavailable_reason = if report.cancelled() || session.sdk_available() {
        None
    } else if session.sdk_root_is_dir() {
        Some(format!(
            "the SDK root {} is a directory but declares no SDK package",
            session.sdk_root().display()
        ))
    } else {
        Some(format!(
            "the SDK root {} is not a directory",
            session.sdk_root().display()
        ))
    };
    AnalysisReport {
        ran: true,
        complete: report.is_complete() && plan.unresolved_dependencies.is_empty(),
        incomplete_reasons,
        profile: report.profile(),
        targets: report.targets(),
        checked: report.checked(),
        target_paths: relative_paths(&plan.project_root, session.targets()),
        checked_targets: relative_paths(&plan.project_root, session.checked_targets()),
        unreadable: report.unreadable().to_vec(),
        truncated: report.truncated(),
        input_failures: report.failures(),
        api_gate: report.api_gate(),
        cancelled: report.cancelled(),
        diagnostics,
        issues,
        notices,
        sdk_available: session.sdk_available(),
        config_files: config.files,
        config_schema: config.schema_available,
        sdk_unavailable_reason,
        unavailable_reason: None,
        elapsed_millis: 0,
        peak_rss_bytes: 0,
    }
}

/// The top-level fields of the `hapx-check/3` document, declared for `--jq`
/// error hints.
const CHECK_JSON_FIELDS: &[output::Field] = &[
    output::field("schema", "string", "Document schema id (`hapx-check/3`)"),
    output::field(
        "backend",
        "string",
        "The in-process analysis backend (`arkts-native`)",
    ),
    output::field(
        "policy",
        "object",
        "The fail-on policy, analysis profile and strategy revision",
    ),
    output::field(
        "context",
        "object",
        "Effective project, product, buildMode, modules and SDK state",
    ),
    output::field(
        "coverage",
        "object",
        "Analysed modules, per-file/generated coverage, targets, unreadable inputs, truncation, the SDK API gate, stages and the configuration descriptor pass",
    ),
    output::field(
        "performance",
        "object",
        "Observation-only elapsedMs and peakRssBytes; never verdict inputs",
    ),
    output::field("diagnostics", "array", "Native diagnostics the run found"),
    output::field("issues", "array", "Soft project issues"),
    output::field(
        "unsupported",
        "array",
        "Capabilities this check does not implement",
    ),
    output::field(
        "completeness",
        "object",
        "Whether the check reached a definitive result, and why not",
    ),
    output::field("outcome", "string", "`success`, `failed` or `incomplete`"),
    output::field(
        "reason",
        "string",
        "Why the run is not a success (absent on success)",
    ),
];

/// One check run; the process status its result earns.
///
/// Discovery and plan failures never leave the stable code space: a rejected
/// input is code `2` with a message on stderr and stdout empty.
pub(crate) fn run(
    args: CheckArgs,
    context: &Context,
    discovery: &dyn CheckDiscovery,
    analysis: &dyn AnalysisRunner,
) -> i32 {
    let format = args.format();
    let watch = args.watch;
    // `--stream-diagnostics` is a compatibility alias: human diagnostics stream
    // by default, and a machine format's stdout has no blocks. The combination
    // stays a usage error so an old script cannot silently lose the document.
    if args.stream_diagnostics && format != Format::Human {
        output::error(
            "--stream-diagnostics previews the human diagnostic blocks; human `check` output \
             streams by default and the flag cannot be combined with --json, --jq, --sarif or \
             --short",
        );
        return EXIT_USAGE;
    }
    if args.stream_diagnostics && watch {
        output::error(
            "--stream-diagnostics is a one-shot compatibility alias; --watch streams its own \
             per-round human diagnostics and its JSON event stream keeps its protocol",
        );
        return EXIT_USAGE;
    }
    if watch && format == Format::Sarif {
        output::error(
            "--watch emits a versioned event stream and cannot produce one complete SARIF log; \
             use --watch --json (or --watch without --sarif) and integrate the per-round results",
        );
        return EXIT_USAGE;
    }
    let request = CheckRequest {
        project_path: args.project_path,
        sdk_root: args.sdk_root,
        cwd: context.cwd.clone(),
        requested_toolchain: context.requested_toolchain.clone(),
        language_mode: context.language_mode,
        selection: args.selection,
        format,
        jq: args.json.jq.clone(),
        fail_on: args.fail_on,
        max_parallel: args.max_parallel,
        watch,
    };
    // `--registry` arrives through the dependency-preparation group but only the
    // commands that install dependencies honour it; rejecting it is preferable to
    // a flag that does nothing. Check flattens the group only to keep that
    // refusal contract; it never installs anything.
    if args.dependency.registry.is_some() {
        output::error(
            "`--registry` is a build/sync/install/run option: those commands install dependencies; \
             hapx check installs nothing and does not accept it",
        );
        return EXIT_USAGE;
    }
    if watch {
        return run_watch(&request, context, discovery);
    }
    // Compile the jq expression (and the field hints) before any analysis
    // work, so a bad request cannot leave a half-executed check.
    let json = if format == Format::Json {
        match output::JsonOutput::new(CHECK_JSON_FIELDS, true, request.jq.clone(), "check") {
            Ok(json) => json,
            Err(error) => {
                output::error(format_args!("{error:#}"));
                return EXIT_USAGE;
            }
        }
    } else {
        None
    };
    let plan = match build_plan(&request, discovery) {
        Ok(plan) => plan,
        Err(error) => {
            output::error(format_args!("{error:#}"));
            return EXIT_USAGE;
        }
    };
    if context.verbose {
        for line in describe_plan(&plan) {
            output::detail(context, line);
        }
    }
    output::status(context, Status::Checking, "project");
    // Presentation only: created after the plan is valid and reaching nothing
    // but `run_observed`. Human output streams a completed file's block to
    // stdout, resolved from that same stream's colour decision; `--quiet` and
    // the machine formats attach no stream and keep the unchanged path.
    let stream = if format == Format::Human && !context.quiet {
        Some(stream::DiagnosticStream::stdout(output::stdout_colors()))
    } else {
        None
    };
    let observer = progress::ProgressObserver::new(context, stream.clone())
        .map(|observer| Arc::new(observer) as Arc<dyn CheckObserver>);
    let result = execute_observed(&plan, analysis, observer);
    // The renderer never probes a terminal: the CLI resolves colour from the
    // actual stdout stream (and the global `--color`) and passes it as data.
    let render_options = RenderOptions {
        color: output::stdout_colors(),
        ..RenderOptions::default()
    };
    emit_notices(&result, context, format == Format::Human);
    if let Some(reason) = result.reason() {
        output::error(reason);
    } else {
        output::status(context, Status::Finished, "check");
    }
    match json {
        Some(json) => match json.format(&result.to_json()) {
            Ok(text) => output::result(text),
            Err(error) => {
                output::error(format_args!("{error:#}"));
                return EXIT_INTERNAL;
            }
        },
        None => match &stream {
            // The stream already delivered the per-target blocks; stdout owes
            // only the diagnostics it could not (configuration descriptors,
            // a batch whose write failed).
            Some(stream) => {
                let tail = result.render_human_excluding(&render_options, |diagnostic| {
                    stream.printed(diagnostic)
                });
                if !tail.is_empty() {
                    // The stream wrote whole blocks without a trailing blank
                    // line; the late facts start a new block.
                    if stream.printed_any() {
                        output::result("\n");
                    }
                    output::result(tail);
                }
            }
            None => output::result(result.render_with_options(format, &render_options)),
        },
    }
    result.exit_code()
}

/// The fields the `hapx-check-watch/2` event lines carry, for `--jq` hints.
const WATCH_JSON_FIELDS: &[output::Field] = &[
    output::field("schema", "string", "Event schema id (`hapx-check-watch/2`)"),
    output::field(
        "event",
        "string",
        "watch-start, round-start, round-complete/failed/incomplete/cancelled/error, watch-cancelled/fatal",
    ),
    output::field(
        "generation",
        "number",
        "Monotonic input generation of the round",
    ),
    output::field("round", "number", "Monotonic round number"),
    output::field(
        "trigger",
        "string",
        "Why the round started (`initial` or `changes`)",
    ),
    output::field(
        "changed",
        "number",
        "Relevant file events the batch absorbed",
    ),
    output::field(
        "overflowed",
        "boolean",
        "The bounded event channel dropped events; the round rescans the project",
    ),
    output::field(
        "watermark",
        "number",
        "The highest watcher event sequence the round's batch accounted for (round-start)",
    ),
    output::field(
        "stale",
        "boolean",
        "A newer relevant event was already waiting when the round finished, so its report is not the latest input (outcome events)",
    ),
    output::field("context", "object", "Effective context of the watch"),
    output::field(
        "result",
        "object",
        "The round's complete hapx-check/3 result (outcome events)",
    ),
    output::field(
        "withdrawn",
        "array",
        "Diagnostics the previous complete round reported and this one no longer does",
    ),
    output::field(
        "phase",
        "string",
        "The stage that failed before a result existed (`plan`)",
    ),
    output::field("reason", "string", "Why the round or the watch stopped"),
];

/// The production planner/executor of watch rounds: the one-shot command's own
/// `build_plan` plus the long-lived analysis workspace.
///
/// The runner owns the two facts a round may reuse — the validated plan and the
/// analysis workspace — and nothing else. Whether a round reuses them is the
/// workspace's classification of the batch ([`CheckWorkspace::classify`]), never
/// a guess made by the watch loop; a round that cannot reuse them rebuilds
/// through the same functions the one-shot command uses.
struct ProductionRounds<'a> {
    discovery: &'a dyn CheckDiscovery,
    /// The last plan and workspace, held across rounds behind a cell because the
    /// round seam takes the runner mutably while the plan stage only reads it.
    state: RefCell<Option<WatchWorkspace>>,
    /// Set while the environment watch cannot observe its roots: the plan stage
    /// stops reusing the held plan and the round must not retain a host whose
    /// environment facts nothing observes.
    degraded: RefCell<Option<String>>,
    /// An environment-level event was classified: the next round must prepare a
    /// new workspace even when the content digests happen to compare equal
    /// (a missing SDK that is still missing, a replaced tree with identical
    /// bytes). Cleared only after the replacement is successfully built, so a
    /// failed preparation is retried instead of silently reusing the old host.
    environment_rebuild: std::cell::Cell<bool>,
    /// Every workspace identity this watch built, in order. Measurement only:
    /// tests assert reuse across ordinary changes and a new content identity
    /// after a same-path SDK replacement.
    #[cfg(test)]
    opens: std::cell::Cell<usize>,
    /// SDK scans this watch performed. Measurement only: the in-place SDK
    /// replacement test asserts that a new environment really re-scanned.
    #[cfg(test)]
    sdk_scans: std::cell::Cell<usize>,
    #[cfg(test)]
    environments: RefCell<Vec<arkts_lsp::check::EnvironmentIdentity>>,
    /// How many targets the last round carried instead of diagnosing. Measurement
    /// only, and visible here for the same reason `opens` is: whether the round
    /// really reused per-target work is otherwise internal to the workspace.
    #[cfg(test)]
    reused: std::cell::Cell<usize>,
    /// Force the next round's projection to the restart-host branch, so the
    /// command-level document invariants are testable without manufacturing a
    /// torn host across the crate boundary. Never set in production.
    #[cfg(test)]
    restart_next_round: std::cell::Cell<bool>,
}

impl<'a> ProductionRounds<'a> {
    fn new(discovery: &'a dyn CheckDiscovery) -> Self {
        ProductionRounds {
            discovery,
            state: RefCell::new(None),
            degraded: RefCell::new(None),
            environment_rebuild: std::cell::Cell::new(false),
            #[cfg(test)]
            opens: std::cell::Cell::new(0),
            #[cfg(test)]
            sdk_scans: std::cell::Cell::new(0),
            #[cfg(test)]
            environments: RefCell::new(Vec::new()),
            #[cfg(test)]
            reused: std::cell::Cell::new(0),
            #[cfg(test)]
            restart_next_round: std::cell::Cell::new(false),
        }
    }
}

/// What a watch keeps between rounds: the plan it validated and the analysis
/// host built from it.
struct WatchWorkspace {
    plan: CheckPlan,
    workspace: CheckWorkspace,
}

impl watch::RoundRunner for ProductionRounds<'_> {
    fn plan(&mut self, request: &CheckRequest, trigger: &watch::Trigger) -> Result<CheckPlan> {
        // A batch the live workspace can publish in place leaves the plan — and
        // therefore project discovery and the toolchain selection — untouched.
        // Every other trigger re-plans: the project model, the selected modules
        // or the environment may have moved, and a stale plan would describe the
        // wrong check.
        //
        // A degraded environment is never reusable: drop the held plan/host so
        // this plan re-resolves the selection and the round rebuilds from the
        // current disk state instead of trusting facts nothing observes.
        if self.degraded.borrow().is_some() {
            *self.state.borrow_mut() = None;
            return build_plan(request, self.discovery);
        }
        if self.environment_rebuild.get() {
            // The previous environment preparation did not replace the host yet
            // (it failed, or no round has run since the environment event). Keep
            // the working host but re-resolve the plan: the retry must use the
            // current selection and SDK roots, not the plan built before the
            // event.
            return build_plan(request, self.discovery);
        }
        let held = {
            let state = self.state.borrow();
            match (state.as_ref(), trigger.batch()) {
                (Some(state), Some(batch)) => Some((
                    state.plan.clone(),
                    state.workspace.classify(&change_batch(batch)),
                    state.workspace.selection_is_current(),
                )),
                _ => None,
            }
        };
        match held {
            Some((plan, level, true)) if level.is_incremental() => Ok(plan),
            Some((_, _, false)) => {
                // The selection documents moved since construction even though
                // this batch is only a source edit: the held host was built from
                // the old toolchain, so the round must re-plan and rebuild.
                self.environment_rebuild.set(true);
                build_plan(request, self.discovery)
            }
            Some((_, level, _)) => {
                if level == Invalidation::RebuildEnvironment {
                    // The classification is a fact independent of the content
                    // digests: the installation below the same path may have been
                    // replaced by identical bytes, or a missing SDK may still be
                    // missing. The round must prepare a new host, not reuse the
                    // old one just because the identity compares equal.
                    self.environment_rebuild.set(true);
                }
                build_plan(request, self.discovery)
            }
            None => build_plan(request, self.discovery),
        }
    }

    fn watch_health(&mut self, degraded: Option<&str>) {
        *self.degraded.borrow_mut() = degraded.map(str::to_owned);
    }

    fn run_round(
        &mut self,
        plan: &CheckPlan,
        trigger: &watch::Trigger,
        context: &Context,
        observer: Option<Arc<dyn CheckObserver>>,
    ) -> CheckResult {
        if interrupt::token().is_cancelled() {
            return cancelled_before_analysis(plan);
        }
        let degraded = self.degraded.borrow().is_some();
        let force_environment_rebuild = self.environment_rebuild.get();
        let config = workspace_config(plan);
        let held = self.state.borrow_mut().take();
        // A rebuilt plan that names a different environment starts a new
        // workspace; the same identity keeps the host — and its SDK scan, project
        // model and caches — across the round. The replacement is **prepared
        // before the old host is dropped**: an environment that cannot be rebuilt
        // keeps the working host and reports the round incomplete, so the next
        // healthy round can recover instead of starting from nothing.
        let (mut state, fresh) = match held {
            Some(state)
                if !degraded && !force_environment_rebuild && state.workspace.accepts(&config) =>
            {
                (state, false)
            }
            held => {
                let previous = held;
                match CheckWorkspace::open(config, interrupt::token()) {
                    Ok(workspace) => {
                        self.environment_rebuild.set(false);
                        #[cfg(test)]
                        {
                            self.opens.set(self.opens.get() + 1);
                            self.sdk_scans
                                .set(self.sdk_scans.get() + workspace.sdk_work().scans);
                            self.environments
                                .borrow_mut()
                                .push(workspace.config().environment.clone());
                        }
                        (
                            WatchWorkspace {
                                plan: plan.clone(),
                                workspace,
                            },
                            true,
                        )
                    }
                    Err(error) => {
                        let kept_previous = previous.is_some();
                        if let Some(previous) = previous {
                            // Keep the working host: only the failed replacement
                            // is discarded.
                            *self.state.borrow_mut() = Some(previous);
                        }
                        let reason = if kept_previous {
                            format!(
                                "the analysis environment could not be rebuilt ({error}); the \
                                 previous workspace was kept for the next round"
                            )
                        } else {
                            format!("the analysis session could not be built: {error}")
                        };
                        return finish_result(
                            plan,
                            AnalysisReport::unavailable(reason),
                            std::time::Instant::now(),
                        );
                    }
                }
            }
        };
        state.plan = plan.clone();
        // Presentation only: the observer reaches the workspace's session and
        // nothing else. It is attached after a rebuilt host is in hand, so a
        // fresh session carries the round's presenter too.
        state.workspace.set_observer(observer);
        if let Some(watch_plan) = state.plan.watch.clone() {
            // The first round is the first time the actual SDK declaration roots
            // exist: add them so the next round's sync subscribes the
            // environment, not just the project.
            let roots = state.workspace.sdk_declaration_roots();
            state.plan.watch = Some(watch_plan.with_environment(watch::EnvironmentInputs {
                roots,
                ..watch::EnvironmentInputs::default()
            }));
        }
        let batch = trigger.batch().map(change_batch);
        let invalidation = batch
            .as_ref()
            .map_or(Invalidation::RebuildProject, |batch| {
                state.workspace.classify(batch)
            });
        let started = std::time::Instant::now();
        let round = match (&batch, fresh) {
            // A workspace that was just built has no earlier generation to
            // preserve and no published input to withdraw: its enumeration reads
            // the disk state the batch describes.
            (_, true) | (None, _) => state.workspace.run(),
            (Some(batch), false) if invalidation.is_incremental() => {
                state.workspace.run_changes(batch)
            }
            (Some(batch), false) => state.workspace.run_project(batch),
        };
        if context.verbose {
            // The round's own account: a classification that had to be escalated
            // (a publication contradicted the enumeration) prints what it really
            // did, not what the batch first looked like.
            output::detail(
                context,
                format!("round analysis {}", round.invalidation.as_str()),
            );
            let reused = state.workspace.session().reused_targets();
            if reused > 0 {
                output::detail(
                    context,
                    format!(
                        "carried {reused} of {} target(s) from the previous round",
                        round.report.targets()
                    ),
                );
            }
        }
        #[cfg(test)]
        self.reused.set(state.workspace.session().reused_targets());
        // A round whose publication did not commit reports over no host at all.
        // Branching on the round's own invalidation matters: `torn_round`
        // reopens the workspace before it returns, so the session here is the
        // **fresh, never-loaded** one while the round's report still counts the
        // old enumeration. Projecting that report through this session would mix
        // two hosts and break `coverage.files.len() == coverage.targets`.
        #[cfg(test)]
        let restart_host = self.restart_next_round.replace(false)
            || round.invalidation == Invalidation::RestartHost;
        #[cfg(not(test))]
        let restart_host = round.invalidation == Invalidation::RestartHost;
        let report = if restart_host {
            let reason = match round.report.internal_failure() {
                Some(failure) => {
                    format!("the analysis host was restarted after a failed publication: {failure}")
                }
                None => "the analysis host was restarted after a failed publication".to_owned(),
            };
            AnalysisReport::unavailable(reason)
        } else {
            analysis_of(plan, state.workspace.session(), round.report)
        };
        let result = finish_result(plan, report, started);
        // A degraded environment must not leave a host behind: the next plan
        // re-resolves and the next round rebuilds from the current disk state.
        if !degraded {
            *self.state.borrow_mut() = Some(state);
        }
        result
    }
}

/// A test round runner: the one-shot `execute` over a scripted analysis seam.
///
/// It exists so the framing tests keep asserting the watch loop's ordering,
/// generations and withdrawals with fixed reports; production never uses it.
#[cfg(test)]
struct ScriptedRounds<'a> {
    discovery: &'a dyn CheckDiscovery,
    analysis: &'a dyn AnalysisRunner,
}

#[cfg(test)]
impl watch::RoundRunner for ScriptedRounds<'_> {
    fn plan(&mut self, request: &CheckRequest, _trigger: &watch::Trigger) -> Result<CheckPlan> {
        build_plan(request, self.discovery)
    }

    fn run_round(
        &mut self,
        plan: &CheckPlan,
        _trigger: &watch::Trigger,
        _context: &Context,
        _observer: Option<Arc<dyn CheckObserver>>,
    ) -> CheckResult {
        execute(plan, self.analysis)
    }
}

/// One watcher batch in the analysis workspace's vocabulary.
fn change_batch(batch: &watch::WatchBatch) -> ChangeBatch {
    ChangeBatch::new(
        batch
            .changes
            .iter()
            .map(|change| WatchedChange::new(change.path.clone(), change.kind))
            .collect(),
        batch.overflowed,
        batch.rescan_required,
    )
}

/// The analysis identity a plan describes.
///
/// Two plans with the same identity share one workspace: the same project, SDK,
/// schema source, module scope, worker bound and read budget. The selection
/// files contribute their content digest — the cheap half of the environment
/// identity — so a plan rebuilt after a selection edit never reuses the host
/// built from the old selection. The SDK/schema content digests are only known
/// after construction; [`CheckWorkspace::accepts`] treats them as wildcards in
/// this candidate and compares them once the workspace has recorded them.
fn workspace_config(plan: &CheckPlan) -> CheckWorkspaceConfig {
    CheckWorkspaceConfig {
        project_root: arkts_lsp::text::normalize_path_spelling(&plan.project_root),
        sdk_root: arkts_lsp::text::normalize_path_spelling(plan.sdk.session_root()),
        schema_root: plan
            .sdk
            .toolchain()
            .map(|toolchain| arkts_lsp::text::normalize_path_spelling(&toolchain.root)),
        analysis_modules: plan.analysis_modules.clone(),
        parallelism: plan.max_parallel,
        budget: LoadBudget::default(),
        selection_files: plan
            .environment
            .selection_files
            .iter()
            .map(arkts_lsp::text::normalize_path_spelling)
            .collect(),
        environment: arkts_lsp::check::EnvironmentIdentity {
            selection: plan.selection_generation.clone(),
            sdk: String::new(),
            schema: String::new(),
        },
        language_mode: plan.language_mode,
    }
}

/// Validate the watch request, start the production watcher and run native
/// rounds.
///
/// The first plan is built here so an invalid selection is still a usage error
/// (`2`) and never a watch that fails every round. A watcher that cannot be
/// installed is a fatal infrastructure failure (`3`) and prints no start event:
/// there is no watch to report.
fn run_watch(request: &CheckRequest, context: &Context, discovery: &dyn CheckDiscovery) -> i32 {
    debug_assert!(
        request.watch,
        "run_watch is only called for a watch request"
    );
    let json = request.format == Format::Json;
    let jq = if json && request.jq.is_some() {
        match output::JsonOutput::new(WATCH_JSON_FIELDS, true, request.jq.clone(), "check --watch")
        {
            Ok(json) => json,
            Err(error) => {
                output::error(format_args!("{error:#}"));
                return EXIT_USAGE;
            }
        }
    } else {
        None
    };
    let plan = match build_plan(request, discovery) {
        Ok(plan) => plan,
        Err(error) => {
            output::error(format_args!("{error:#}"));
            return EXIT_USAGE;
        }
    };
    let watch_plan = plan
        .watch
        .clone()
        .expect("a watch request builds the analysis input plan");
    let mut source = match watch::NotifySource::open(watch_plan) {
        Ok(source) => source,
        Err(error) => {
            output::error(format_args!("cannot watch the analysis inputs: {error:#}"));
            return EXIT_INTERNAL;
        }
    };
    let mut rounds = ProductionRounds::new(discovery);
    let render = watch::WatchRender {
        json,
        jq: jq.as_ref(),
        short: request.format == Format::Short,
        color: output::stdout_colors(),
    };
    let out = watch::SharedWriter::new(std::io::stdout());
    watch::run_watch(
        request,
        plan,
        &mut rounds,
        &mut source,
        context,
        &render,
        out,
    )
}

/// Run `hapx check` and exit with its stable code.
///
/// The command owns the process status: hapx's generic `Ok`/`Err` split would
/// fold `1`, `2` and `3` into one. stdout is flushed before the exit, because
/// `std::process::exit` runs no destructors — which is also why the SIGINT
/// disposition is restored by hand here.
pub(crate) fn handle(args: CheckArgs, context: &Context) -> Result<()> {
    let discovery = match FilesystemCheckDiscovery::open() {
        Ok(discovery) => discovery,
        Err(error) => {
            output::error(format_args!("{error:#}"));
            crate::perf::exit_process(EXIT_INTERNAL);
        }
    };
    // Install the cooperative interrupt before discovery so a Ctrl-C during
    // project/SDK discovery or the analysis stops at a documented checkpoint.
    interrupt::install();
    let code = run(args, context, &discovery, &NativeAnalysis);
    interrupt::restore();
    if std::io::stdout().flush().is_err() {
        output::error(format_args!("cannot write the check report"));
        crate::perf::exit_process(EXIT_INTERNAL);
    }
    crate::perf::exit_process(code);
}

#[cfg(test)]
mod tests {
    use arkts_lsp::analysis::host::WatchedChangeKind;

    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        fs,
        path::Path,
        rc::Rc,
    };

    use super::*;
    use arkts_lsp::check::{EXIT_DIAGNOSTICS, EXIT_OK};

    /// A project with two products, two modules and both build modes.
    struct ProjectFixture {
        directory: tempfile::TempDir,
    }

    impl ProjectFixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            // Unit tests run in-process and in parallel: keep this thread's
            // `paths::discover` inside the fixture instead of the developer's
            // real hapx home (the integration tests isolate the child process
            // through `HAPX_HOME`).
            let home = directory.path().join("hapx-home");
            crate::paths::set_test_paths(crate::paths::AppPaths {
                home: Some(home.clone()),
                config: home.join("config"),
                data: home.join("data"),
                cache: home.join("cache"),
                state: home.join("state"),
                runtime: home.join("runtime"),
            });
            let root = directory.path();
            fs::create_dir_all(root.join("hvigor")).unwrap();
            fs::write(root.join("hvigor/hvigor-config.json5"), "{}").unwrap();
            fs::write(root.join("oh-package.json5"), "{ name: 'fixture' }").unwrap();
            fs::write(
                root.join("build-profile.json5"),
                r#"{
                    app: {
                        products: [
                            {
                                name: 'default',
                                compileSdkVersion: '5.0.0(12)',
                                compatibleSdkVersion: '5.0.0(12)',
                            },
                            { name: 'tablet' },
                        ],
                        buildModeSet: [{ name: 'debug' }, { name: 'release' }],
                    },
                    modules: [
                        {
                            name: 'entry',
                            srcPath: './entry',
                            targets: [
                                { name: 'default', applyToProducts: ['default'] },
                                { name: 'tablet', applyToProducts: ['tablet'] },
                            ],
                        },
                        { name: 'library', srcPath: './library' },
                    ],
                }"#,
            )
            .unwrap();
            for (name, kind) in [("entry", "entry"), ("library", "har")] {
                let main = root.join(name).join("src/main");
                fs::create_dir_all(main.join("ets/pages")).unwrap();
                fs::write(
                    main.join("module.json5"),
                    format!("{{ module: {{ type: '{kind}' }} }}"),
                )
                .unwrap();
                fs::write(
                    main.join("ets/pages/Index.ets"),
                    "struct Index {\n  build() {\n  }\n}\n",
                )
                .unwrap();
            }
            Self { directory }
        }

        fn root(&self) -> PathBuf {
            self.directory.path().canonicalize().unwrap()
        }

        fn project(&self) -> Project {
            Project::load(self.root()).expect("the fixture project loads")
        }

        fn discovery(&self) -> FakeDiscovery {
            FakeDiscovery {
                project: self.project(),
                sdk: SdkPlan::Supplied {
                    root: self.root().join("sdk"),
                    origin: SdkOrigin::Explicit,
                    toolchain: None,
                },
            }
        }

        fn discovery_without_sdk(&self) -> FakeDiscovery {
            FakeDiscovery {
                project: self.project(),
                sdk: SdkPlan::Missing {
                    reason: "no DevEco Studio or Command Line Tools installation was found"
                        .to_owned(),
                    toolchain: None,
                },
            }
        }

        /// One SDK declaration the check's SDK model indexes, plus the metadata
        /// that makes the SDK's API level readable.
        fn write_sdk_declaration(&self, text: &str) -> PathBuf {
            let path = self
                .root()
                .join("sdk/default/openharmony/ets/api/@ohos.ability.d.ts");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            fs::write(
                self.root().join("sdk/default/sdk-pkg.json"),
                r#"{"data":{"apiVersion":"26","platformVersion":"26.0.0"}}"#,
            )
            .unwrap();
            path
        }
    }

    struct FakeDiscovery {
        project: Project,
        sdk: SdkPlan,
    }

    impl CheckDiscovery for FakeDiscovery {
        fn resolve(&self, _request: &CheckRequest) -> Result<Discovered> {
            Ok(Discovered {
                project: self.project.clone(),
                sdk: self.sdk.clone(),
            })
        }
    }

    fn request(project: &Path, product: &str, modules: &[&str], build_mode: &str) -> CheckRequest {
        CheckRequest {
            project_path: None,
            sdk_root: None,
            cwd: project.to_path_buf(),
            requested_toolchain: None,
            language_mode: None,
            selection: SelectionArgs {
                product: Some(product.to_owned()),
                modules: modules.iter().map(|value| (*value).to_owned()).collect(),
                build_mode: Some(build_mode.to_owned()),
            },
            format: Format::Human,
            jq: None,
            fail_on: FailOn::Error,
            max_parallel: None,
            watch: false,
        }
    }

    /// Records how often the analysis ran and answers with a fixed report.
    struct FakeAnalysis {
        report: AnalysisReport,
        calls: Rc<RefCell<usize>>,
    }

    impl FakeAnalysis {
        fn new(report: AnalysisReport) -> Self {
            Self {
                report,
                calls: Rc::new(RefCell::new(0)),
            }
        }

        fn empty() -> Self {
            Self::new(analysis_report(Vec::new()))
        }

        fn calls(&self) -> usize {
            *self.calls.borrow()
        }
    }

    impl AnalysisRunner for FakeAnalysis {
        fn run(&self, _plan: &CheckPlan) -> AnalysisReport {
            *self.calls.borrow_mut() += 1;
            self.report.clone()
        }
    }

    fn analysis_report(diagnostics: Vec<Diagnostic>) -> AnalysisReport {
        AnalysisReport {
            ran: true,
            complete: true,
            incomplete_reasons: Vec::new(),
            profile: CheckProfile::Full,
            targets: 1,
            checked: 1,
            target_paths: vec!["entry/src/main/ets/pages/Index.ets".to_owned()],
            checked_targets: vec!["entry/src/main/ets/pages/Index.ets".to_owned()],
            unreadable: Vec::new(),
            truncated: false,
            input_failures: 0,
            api_gate: ApiGate::Applied,
            cancelled: false,
            diagnostics,
            issues: Vec::new(),
            notices: Vec::new(),
            sdk_available: true,
            config_files: 1,
            config_schema: false,
            sdk_unavailable_reason: None,
            unavailable_reason: None,
            elapsed_millis: 0,
            peak_rss_bytes: 0,
        }
    }

    fn incomplete_report(reasons: &[&str]) -> AnalysisReport {
        AnalysisReport {
            complete: false,
            incomplete_reasons: reasons.iter().map(|reason| (*reason).to_owned()).collect(),
            ..analysis_report(Vec::new())
        }
    }

    fn diagnostic(severity: &'static str) -> Diagnostic {
        Diagnostic {
            path: "entry/src/main/ets/pages/Index.ets".to_owned(),
            line: 1,
            column: 24,
            offset: 23,
            severity,
            code: Some(1109),
            rule: "1109".to_owned(),
            message: "Expression expected.".to_owned(),
            source: "arkts",
            span: None,
            excerpt: None,
        }
    }

    #[test]
    fn the_plan_is_the_shared_selection_and_carries_no_external_command() {
        let fixture = ProjectFixture::new();
        let request = request(&fixture.root(), "tablet", &["entry@tablet"], "release");
        let plan = build_plan(&request, &fixture.discovery()).unwrap();

        assert_eq!(plan.selection.product, "tablet");
        assert_eq!(plan.selection.build_mode, "release");
        assert_eq!(plan.selection.specs(), ["entry@tablet"]);
        assert_eq!(plan.project_root, fixture.root());
        assert!(matches!(
            plan.sdk,
            SdkPlan::Supplied {
                origin: SdkOrigin::Explicit,
                ..
            }
        ));
    }

    #[test]
    fn the_applicability_selection_uses_the_resolved_product_and_target() {
        let fixture = ProjectFixture::new();
        let explicit = request(&fixture.root(), "tablet", &["entry@tablet"], "release");
        let plan = build_plan(&explicit, &fixture.discovery()).unwrap();
        assert_eq!(
            plan.selection.build_mode_source,
            SelectionSource::CommandLine
        );
        let selection = applicability_selection(&plan, Some("tablet".to_owned()));
        assert_eq!(selection.product.as_deref(), Some("tablet"));
        assert_eq!(selection.target.as_deref(), Some("tablet"));
        assert_eq!(
            selection.build_mode.as_deref(),
            Some("release"),
            "an explicitly selected build mode reaches the applicability context"
        );

        // A defaulted build mode is not a caller request: it must not become a
        // context dimension that could silence a project without buildModeSet.
        let mut defaulted = request(&fixture.root(), "tablet", &["entry@tablet"], "release");
        defaulted.selection.build_mode = None;
        let plan = build_plan(&defaulted, &fixture.discovery()).unwrap();
        assert_eq!(plan.selection.build_mode_source, SelectionSource::Default);
        assert_eq!(
            applicability_selection(&plan, None).build_mode,
            None,
            "no explicit selection, no build-mode context"
        );
    }

    #[test]
    fn a_discovery_failure_is_rejected_before_anything_runs() {
        struct FailingDiscovery;
        impl CheckDiscovery for FailingDiscovery {
            fn resolve(&self, _request: &CheckRequest) -> Result<Discovered> {
                anyhow::bail!("no DevEco Studio or Command Line Tools installation found")
            }
        }

        let fixture = ProjectFixture::new();
        let error = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &FailingDiscovery,
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("no DevEco Studio"), "{error}");
    }

    #[test]
    fn the_default_selection_is_every_module_at_the_project_root() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery(),
        )
        .unwrap();

        assert_eq!(plan.selection.specs(), ["entry", "library"]);
    }

    #[test]
    fn a_module_subdirectory_infers_the_module_like_build() {
        let fixture = ProjectFixture::new();
        let nested = fixture.root().join("entry/src/main");
        let mut request = request(&nested, "default", &[], "debug");
        request.cwd = nested;
        let plan = build_plan(&request, &fixture.discovery()).unwrap();

        assert_eq!(plan.selection.specs(), ["entry"]);
    }

    #[test]
    fn an_invalid_selection_is_rejected_before_any_analysis() {
        let fixture = ProjectFixture::new();
        let cases = [
            (
                request(&fixture.root(), "missing", &[], "debug"),
                "product 'missing' was not found",
            ),
            (
                request(&fixture.root(), "default", &[], "missing"),
                "build mode 'missing' is not declared by the project",
            ),
            (
                request(&fixture.root(), "default", &["missing"], "debug"),
                "module 'missing' was not found",
            ),
            (
                request(&fixture.root(), "default", &["entry@tablet"], "debug"),
                "does not apply to product 'default'",
            ),
        ];
        for (request, expected) in cases {
            let error = build_plan(&request, &fixture.discovery())
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "unexpected error: {error}");
        }
    }

    #[test]
    fn a_broken_root_package_fails_the_plan_and_a_missing_one_is_allowed() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        fs::write(root.join("oh-package.json5"), "{ name: ").unwrap();
        let error = build_plan(
            &request(&root, "default", &[], "debug"),
            &fixture.discovery(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("root oh-package.json5"), "{error}");
        assert!(error.contains("could not be parsed"), "{error}");

        fs::remove_file(root.join("oh-package.json5")).unwrap();
        let plan = build_plan(
            &request(&root, "default", &[], "debug"),
            &fixture.discovery(),
        )
        .expect("a missing root package is allowed");
        assert_eq!(plan.selection.product, "default");
    }

    #[test]
    fn a_clean_run_analyses_in_process_and_succeeds() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery(),
        )
        .unwrap();
        let analysis = FakeAnalysis::empty();

        let result = execute(&plan, &analysis);

        assert_eq!(analysis.calls(), 1);
        assert_eq!(result.outcome, Outcome::Success);
        assert_eq!(result.exit_code(), EXIT_OK);
        assert_eq!(result.context.sdk.status, SdkStatus::Resolved);
        assert!(
            result
                .coverage
                .stages
                .iter()
                .any(|stage| stage.name == "arkui")
        );
    }

    #[test]
    fn an_error_diagnostic_fails_under_the_default_error_policy() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery(),
        )
        .unwrap();
        let analysis = FakeAnalysis::new(analysis_report(vec![diagnostic("error")]));

        let result = execute(&plan, &analysis);

        assert!(matches!(result.outcome, Outcome::Failed { .. }));
        assert_eq!(result.exit_code(), EXIT_DIAGNOSTICS);
        assert_eq!(result.diagnostics.len(), 1);
    }

    #[test]
    fn fail_on_none_accepts_a_complete_run_with_an_error_diagnostic() {
        let fixture = ProjectFixture::new();
        let mut request = request(&fixture.root(), "default", &[], "debug");
        request.fail_on = FailOn::None;
        let plan = build_plan(&request, &fixture.discovery()).unwrap();
        let analysis = FakeAnalysis::new(analysis_report(vec![diagnostic("error")]));

        let result = execute(&plan, &analysis);

        assert_eq!(result.outcome, Outcome::Success);
        assert_eq!(result.exit_code(), EXIT_OK);
        assert_eq!(result.diagnostics.len(), 1);
    }

    #[test]
    fn an_incomplete_run_is_exit_three_even_under_fail_on_none_and_keeps_its_diagnostics() {
        let fixture = ProjectFixture::new();
        let mut request = request(&fixture.root(), "default", &[], "debug");
        request.fail_on = FailOn::None;
        let plan = build_plan(&request, &fixture.discovery()).unwrap();
        let analysis = FakeAnalysis::new(AnalysisReport {
            diagnostics: vec![diagnostic("error")],
            ..incomplete_report(&["the project load was truncated by the read budget"])
        });

        let result = execute(&plan, &analysis);

        assert!(matches!(result.outcome, Outcome::Incomplete { .. }));
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
        assert_eq!(result.diagnostics.len(), 1);
        let reason = result.reason().unwrap();
        assert!(reason.contains("truncated"), "{reason}");
    }

    #[test]
    fn a_cancelled_run_is_incomplete_and_exit_three() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery(),
        )
        .unwrap();
        let analysis = FakeAnalysis::new(AnalysisReport {
            cancelled: true,
            ..incomplete_report(&["the run was cancelled before every target was reached"])
        });

        let result = execute(&plan, &analysis);

        assert!(matches!(result.outcome, Outcome::Incomplete { .. }));
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
        assert!(result.reason().unwrap().contains("cancelled"));
    }

    #[test]
    fn a_missing_sdk_is_incomplete_but_keeps_the_diagnostics_it_could_produce() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery_without_sdk(),
        )
        .unwrap();
        let mut report = analysis_report(vec![diagnostic("error")]);
        report.sdk_available = false;
        report.api_gate = ApiGate::Unavailable;
        let analysis = FakeAnalysis::new(report);

        let result = execute(&plan, &analysis);

        assert_eq!(result.context.sdk.status, SdkStatus::Missing);
        assert!(matches!(result.outcome, Outcome::Incomplete { .. }));
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
        assert_eq!(result.diagnostics.len(), 1);
        let reason = result.reason().unwrap();
        assert!(reason.contains("SDK is missing"), "{reason}");
        assert!(
            result
                .notices()
                .iter()
                .any(|notice| notice.contains("SDK declarations were not indexed")),
            "{:?}",
            result.notices()
        );
    }

    #[test]
    fn an_empty_project_makes_the_sdk_not_applicable_instead_of_missing() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery_without_sdk(),
        )
        .unwrap();
        let mut report = analysis_report(Vec::new());
        report.targets = 0;
        report.checked = 0;
        report.sdk_available = false;
        report.api_gate = ApiGate::NotRequired;
        let analysis = FakeAnalysis::new(report);

        let result = execute(&plan, &analysis);

        assert_eq!(result.context.sdk.status, SdkStatus::NotApplicable);
        assert_eq!(result.outcome, Outcome::Success);
        assert_eq!(result.exit_code(), EXIT_OK);
    }

    #[test]
    fn a_session_that_cannot_start_is_incomplete() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery(),
        )
        .unwrap();
        let analysis = FakeAnalysis::new(AnalysisReport::unavailable(
            "the analysis session could not be built: discovery failed".to_owned(),
        ));

        let result = execute(&plan, &analysis);

        assert!(matches!(result.outcome, Outcome::Incomplete { .. }));
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
        assert!(
            result.reason().unwrap().contains("could not be built"),
            "{:?}",
            result.reason()
        );
        assert_eq!(result.context.sdk.status, SdkStatus::Unknown);
        assert!(
            result
                .context
                .sdk
                .reason
                .as_deref()
                .unwrap()
                .contains("SDK state was not observed"),
            "{:?}",
            result.context.sdk
        );
    }

    #[test]
    fn an_input_read_failure_is_incomplete_even_if_the_raw_report_claims_complete() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery(),
        )
        .unwrap();
        let mut report = analysis_report(vec![diagnostic("error")]);
        report.input_failures = 1;
        let analysis = FakeAnalysis::new(report);

        let result = execute(&plan, &analysis);

        assert!(matches!(result.outcome, Outcome::Incomplete { .. }));
        assert_eq!(result.exit_code(), EXIT_INTERNAL);
        assert_eq!(result.diagnostics.len(), 1);
        assert!(result.reason().unwrap().contains("incomplete"));
    }

    #[test]
    fn the_verbose_plan_names_the_in_process_backend_and_the_selection() {
        let fixture = ProjectFixture::new();
        let mut request = request(&fixture.root(), "tablet", &["entry@tablet"], "release");
        request.fail_on = FailOn::Warning;
        request.max_parallel = Some(100_000);
        let plan = build_plan(&request, &fixture.discovery()).unwrap();

        let lines = describe_plan(&plan).join("\n");
        for needle in [
            "product tablet",
            "build mode release",
            "modules entry@tablet",
            "backend arkts-native",
            "starts no external process",
            "fail-on warning",
            "analysis profile full",
            "analysis parallelism 64",
        ] {
            assert!(lines.contains(needle), "missing {needle:?} in:\n{lines}");
        }
        assert!(
            !lines.contains("parallelism 100000"),
            "the verbose account must not quote the unclamped request: {lines}"
        );
        assert!(
            !lines.contains("ohpm") && !lines.contains("hvigor") && !lines.contains("compile"),
            "check must not describe a preparation/compile chain: {lines}"
        );
    }

    fn watch_context(cwd: &Path) -> Context {
        Context {
            verbose: false,
            quiet: false,
            requested_toolchain: None,
            cwd: cwd.to_path_buf(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    fn watch_request(project: &Path) -> CheckRequest {
        let mut request = request(project, "default", &[], "debug");
        request.watch = true;
        request
    }

    fn watch_batch(changed: usize, overflowed: bool) -> watch::BatchOutcome {
        watch::BatchOutcome::Ready(watch::WatchBatch {
            changed,
            overflowed,
            rescan_required: overflowed,
            ..watch::WatchBatch::default()
        })
    }

    struct ScriptedSource {
        batches: VecDeque<watch::BatchOutcome>,
    }

    impl ScriptedSource {
        fn new(batches: Vec<watch::BatchOutcome>) -> Self {
            Self {
                batches: batches.into(),
            }
        }
    }

    impl watch::ChangeSource for ScriptedSource {
        fn next_batch(&mut self) -> watch::BatchOutcome {
            self.batches
                .pop_front()
                .unwrap_or(watch::BatchOutcome::Cancelled)
        }
    }

    /// A source whose queue the test steers: it answers [`pending`] with the
    /// flag the test holds, so "an event arrived during the round" is
    /// deterministic instead of a race with a real watcher.
    ///
    /// [`pending`]: watch::ChangeSource::pending
    struct PendingSource {
        batches: VecDeque<watch::BatchOutcome>,
        pending: Rc<Cell<bool>>,
    }

    impl PendingSource {
        fn new(batches: Vec<watch::BatchOutcome>, pending: Rc<Cell<bool>>) -> Self {
            Self {
                batches: batches.into(),
                pending,
            }
        }
    }

    impl watch::ChangeSource for PendingSource {
        fn next_batch(&mut self) -> watch::BatchOutcome {
            // The look consumes the event, so the round it wakes is current
            // unless the test raises the flag again.
            self.pending.set(false);
            self.batches
                .pop_front()
                .unwrap_or(watch::BatchOutcome::Cancelled)
        }

        fn pending(&self) -> bool {
            self.pending.get()
        }
    }

    /// A source whose environment watch is degraded for the first `failing`
    /// syncs and healthy afterwards, so the loop's incomplete-then-recovery
    /// ordering is scripted instead of racing a real watcher.
    struct DegradedSource {
        batches: VecDeque<watch::BatchOutcome>,
        failing_syncs: usize,
        syncs: Cell<usize>,
    }

    impl DegradedSource {
        fn new(batches: Vec<watch::BatchOutcome>, failing_syncs: usize) -> Self {
            DegradedSource {
                batches: batches.into(),
                failing_syncs,
                syncs: Cell::new(0),
            }
        }
    }

    impl watch::ChangeSource for DegradedSource {
        fn next_batch(&mut self) -> watch::BatchOutcome {
            self.batches
                .pop_front()
                .unwrap_or(watch::BatchOutcome::Cancelled)
        }

        fn sync_roots(&mut self, _plan: &watch::WatchPlan) -> Result<()> {
            self.syncs.set(self.syncs.get() + 1);
            Ok(())
        }

        fn degraded(&self) -> Option<&str> {
            (self.syncs.get() <= self.failing_syncs)
                .then_some("cannot watch the selected SDK declaration root")
        }
    }

    /// A runner that raises the source's pending flag **while** the first round
    /// executes, so "a change arrived during the round" is a scripted fact
    /// instead of a start-of-loop coincidence.
    struct PendingDuringRound<'a> {
        inner: ScriptedRounds<'a>,
        pending: Rc<Cell<bool>>,
        flipped: Cell<bool>,
    }

    impl watch::RoundRunner for PendingDuringRound<'_> {
        fn plan(&mut self, request: &CheckRequest, trigger: &watch::Trigger) -> Result<CheckPlan> {
            self.inner.plan(request, trigger)
        }

        fn run_round(
            &mut self,
            plan: &CheckPlan,
            trigger: &watch::Trigger,
            context: &Context,
            observer: Option<Arc<dyn CheckObserver>>,
        ) -> CheckResult {
            let result = self.inner.run_round(plan, trigger, context, observer);
            if !self.flipped.replace(true) {
                self.pending.set(true);
            }
            result
        }
    }

    struct RecordingSource {
        batches: VecDeque<watch::BatchOutcome>,
        synced: Rc<RefCell<Vec<Vec<std::path::PathBuf>>>>,
    }

    impl watch::ChangeSource for RecordingSource {
        fn next_batch(&mut self) -> watch::BatchOutcome {
            self.batches
                .pop_front()
                .unwrap_or(watch::BatchOutcome::Cancelled)
        }

        fn sync_roots(&mut self, plan: &watch::WatchPlan) -> Result<()> {
            self.synced.borrow_mut().push(
                plan.subscriptions()
                    .into_iter()
                    .map(|subscription| subscription.path)
                    .collect(),
            );
            Ok(())
        }
    }

    #[test]
    fn watch_syncs_the_input_roots_before_every_round() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let synced = Rc::new(RefCell::new(Vec::new()));
        let mut source = RecordingSource {
            batches: VecDeque::from([watch_batch(1, false)]),
            synced: Rc::clone(&synced),
        };
        let (code, _) = watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());
        assert_eq!(code, EXIT_INTERNAL);
        let project = fixture.root().canonicalize().unwrap();
        let synced = synced.borrow();
        assert!(
            synced.len() >= 2,
            "the initial plan and the rebuilt plan both sync roots: {synced:?}"
        );
        for roots in synced.iter() {
            assert!(
                roots.iter().any(|root| root == &project),
                "the project root is always subscribed: {roots:?}"
            );
        }
    }

    struct ScriptedAnalysis {
        reports: RefCell<VecDeque<AnalysisReport>>,
        calls: Rc<RefCell<usize>>,
    }

    impl ScriptedAnalysis {
        fn new(reports: Vec<AnalysisReport>) -> Self {
            Self {
                reports: RefCell::new(reports.into()),
                calls: Rc::new(RefCell::new(0)),
            }
        }

        fn calls(&self) -> usize {
            *self.calls.borrow()
        }
    }

    impl AnalysisRunner for ScriptedAnalysis {
        fn run(&self, _plan: &CheckPlan) -> AnalysisReport {
            *self.calls.borrow_mut() += 1;
            self.reports
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| analysis_report(Vec::new()))
        }
    }

    fn watch_text(
        request: &CheckRequest,
        plan: CheckPlan,
        rounds: &mut dyn watch::RoundRunner,
        source: &mut dyn watch::ChangeSource,
        root: &Path,
    ) -> (i32, String) {
        let render = watch::WatchRender {
            json: false,
            jq: None,
            short: false,
            color: false,
        };
        let out = watch::SharedWriter::new(Vec::new());
        let code = watch::run_watch(
            request,
            plan,
            rounds,
            source,
            &watch_context(root),
            &render,
            out.clone(),
        );
        (
            code,
            out.with(|buffer| String::from_utf8(buffer.clone()).unwrap()),
        )
    }

    fn watch_json(
        request: &CheckRequest,
        plan: CheckPlan,
        rounds: &mut dyn watch::RoundRunner,
        source: &mut dyn watch::ChangeSource,
        root: &Path,
    ) -> (i32, Vec<serde_json::Value>) {
        let render = watch::WatchRender {
            json: true,
            jq: None,
            short: false,
            color: false,
        };
        let out = watch::SharedWriter::new(Vec::new());
        let code = watch::run_watch(
            request,
            plan,
            rounds,
            source,
            &watch_context(root),
            &render,
            out.clone(),
        );
        let events = String::from_utf8(out.with(|buffer| buffer.clone()))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (code, events)
    }

    /// A writer whose sink is closed: every write fails like a full disk or a
    /// closed pipe.
    struct FailingWriter;

    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the output sink is closed",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_output_write_stops_the_watch_with_the_internal_status() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = ScriptedSource::new(vec![watch_batch(1, false)]);
        let render = watch::WatchRender {
            json: false,
            jq: None,
            short: false,
            color: false,
        };
        let out = watch::SharedWriter::new(FailingWriter);

        let code = watch::run_watch(
            &request,
            initial,
            &mut rounds,
            &mut source,
            &watch_context(&fixture.root()),
            &render,
            out,
        );

        assert_eq!(
            code, EXIT_INTERNAL,
            "a broken output is internal, not success"
        );
        assert_eq!(
            analysis.calls(),
            0,
            "no round runs after the framing that announced it failed"
        );
    }

    /// A round runner that emits one target event through the round's own
    /// presenter and records whether the shared output already carries the
    /// block *before* the round returns.
    struct StreamingRounds<'a> {
        discovery: &'a dyn CheckDiscovery,
        analysis: &'a dyn AnalysisRunner,
        out: watch::SharedWriter<Vec<u8>>,
        wrote_before_return: Cell<bool>,
    }

    impl watch::RoundRunner for StreamingRounds<'_> {
        fn plan(&mut self, request: &CheckRequest, _trigger: &watch::Trigger) -> Result<CheckPlan> {
            build_plan(request, self.discovery)
        }

        fn run_round(
            &mut self,
            plan: &CheckPlan,
            _trigger: &watch::Trigger,
            _context: &Context,
            observer: Option<Arc<dyn CheckObserver>>,
        ) -> CheckResult {
            let observer = observer.expect("human text attaches a round presenter");
            let diagnostic = arkts_lsp::check::CheckDiagnostic {
                path: "entry/src/main/ets/pages/Index.ets".to_owned(),
                line: 1,
                column: 24,
                offset: 23,
                severity: arkts_lsp::analysis::diagnostics::Severity::Error,
                code: arkts_lsp::analysis::diagnostics::DiagnosticCode::SyntaxExpressionExpected,
                message: "Expression expected.".to_owned(),
                span: None,
                excerpt: None,
            };
            observer.event(arkts_lsp::check::observer::CheckEvent::TargetFinished {
                path: &diagnostic.path,
                outcome: arkts_lsp::check::observer::TargetOutcome::Checked,
                diagnostics: std::slice::from_ref(&diagnostic),
            });
            self.wrote_before_return.set(
                self.out
                    .with(|buffer| String::from_utf8_lossy(buffer).contains("error[1109]")),
            );
            execute(plan, self.analysis)
        }
    }

    #[test]
    fn a_text_round_writes_the_block_before_the_round_returns() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let out = watch::SharedWriter::new(Vec::new());
        let mut rounds = StreamingRounds {
            discovery: &discovery,
            analysis: &analysis,
            out: out.clone(),
            wrote_before_return: Cell::new(false),
        };
        let mut source = ScriptedSource::new(Vec::new());
        let render = watch::WatchRender {
            json: false,
            jq: None,
            short: false,
            color: false,
        };
        let code = watch::run_watch(
            &request,
            initial,
            &mut rounds,
            &mut source,
            &watch_context(&fixture.root()),
            &render,
            out.clone(),
        );
        assert_eq!(code, EXIT_INTERNAL);
        assert!(
            rounds.wrote_before_return.get(),
            "the block was written while the round was still running"
        );
        let text = out.with(|buffer| String::from_utf8(buffer.clone()).unwrap());
        assert_eq!(text.matches("error[1109]").count(), 1, "{text}");
        assert!(
            text.find("error[1109]").unwrap() < text.find("round 1 complete").unwrap(),
            "the block precedes the round's own label: {text}"
        );
    }

    #[test]
    fn watch_rounds_replan_and_analyse_every_generation() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = ScriptedSource::new(vec![watch_batch(3, false)]);

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL, "a cancelled watch is never 0");
        for needle in [
            "watch started:",
            "round 1 start (generation 1, trigger initial)",
            "round 1 complete: success",
            "round 2 start (generation 2, trigger changes)",
            "round 2 complete: success",
            "watch cancelled",
        ] {
            assert!(output.contains(needle), "missing {needle:?} in:\n{output}");
        }
        assert_eq!(
            analysis.calls(),
            2,
            "each round runs a fresh in-process analysis, not a cached success"
        );
    }

    #[test]
    fn a_fixed_diagnostic_is_withdrawn_on_the_next_complete_round() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = ScriptedAnalysis::new(vec![
            analysis_report(vec![diagnostic("error"), diagnostic("warning")]),
            analysis_report(vec![diagnostic("warning")]),
            analysis_report(Vec::new()),
        ]);
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = ScriptedSource::new(vec![watch_batch(1, false), watch_batch(1, false)]);

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert!(
            output.contains(
                "withdrawn: entry/src/main/ets/pages/Index.ets:1:24: Expression expected. [1109]"
            ),
            "{output}"
        );
        assert_eq!(analysis.calls(), 3);
    }

    struct FailingPlanRounds<'a> {
        inner: ScriptedRounds<'a>,
        calls: Cell<usize>,
    }

    impl watch::RoundRunner for FailingPlanRounds<'_> {
        fn plan(&mut self, request: &CheckRequest, trigger: &watch::Trigger) -> Result<CheckPlan> {
            let call = self.calls.get() + 1;
            self.calls.set(call);
            if call == 1 {
                anyhow::bail!("the project configuration is temporarily invalid");
            }
            self.inner.plan(request, trigger)
        }

        fn run_round(
            &mut self,
            plan: &CheckPlan,
            trigger: &watch::Trigger,
            context: &Context,
            observer: Option<Arc<dyn CheckObserver>>,
        ) -> CheckResult {
            self.inner.run_round(plan, trigger, context, observer)
        }
    }

    #[test]
    fn a_plan_failure_is_a_round_error_and_the_next_round_recovers() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = FailingPlanRounds {
            inner: ScriptedRounds {
                discovery: &discovery,
                analysis: &analysis,
            },
            calls: Cell::new(0),
        };
        let mut source = ScriptedSource::new(vec![watch_batch(1, false), watch_batch(1, false)]);

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert!(output.contains("round 2 error (plan):"), "{output}");
        assert!(output.contains("round 3 complete: success"), "{output}");
        assert!(
            !output.contains("round 2 complete: success"),
            "a plan failure is never a complete round:\n{output}"
        );
    }

    #[test]
    fn overflow_is_reported_and_the_next_round_rescans() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = ScriptedSource::new(vec![watch_batch(8_192, true)]);

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert!(
            output.contains("round 2 start (generation 2, trigger changes, overflowed)"),
            "{output}"
        );
        assert!(output.contains("round 2 complete: success"), "{output}");
    }

    #[test]
    fn an_overflow_without_queued_events_still_wakes_the_next_round() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = ScriptedSource::new(vec![watch::BatchOutcome::Ready(watch::WatchBatch {
            changed: 0,
            overflowed: true,
            rescan_required: true,
            ..watch::WatchBatch::default()
        })]);

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert!(
            output.contains("round 2 start (generation 2, trigger changes, overflowed)"),
            "{output}"
        );
        assert!(output.contains("round 2 complete: success"), "{output}");
    }

    /// A batch whose watermark the test chose, so a round-start can be
    /// attributed to the events it actually applied.
    fn marked_batch(changed: usize, watermark: u64) -> watch::BatchOutcome {
        let watch::BatchOutcome::Ready(batch) = watch_batch(changed, false) else {
            unreachable!("watch_batch always returns a ready batch");
        };
        watch::BatchOutcome::Ready(watch::WatchBatch { watermark, ..batch })
    }

    #[test]
    fn a_round_that_finishes_with_a_newer_event_waiting_is_framed_stale() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = ScriptedAnalysis::new(vec![
            analysis_report(Vec::new()),
            analysis_report(vec![diagnostic("error")]),
        ]);
        let calls = Rc::clone(&analysis.calls);
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        // The second batch is already known while round 1 runs; the source
        // clears the flag when the next look consumes it.
        let pending = Rc::new(Cell::new(true));
        let mut source = PendingSource::new(vec![marked_batch(3, 7)], Rc::clone(&pending));

        let (code, events) =
            watch_json(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        let outcomes = events
            .iter()
            .filter(|event| {
                matches!(
                    event["event"].as_str(),
                    Some("round-complete" | "round-failed")
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes.len(), 2, "both rounds ran: {events:?}");
        assert_eq!(
            outcomes[0]["stale"], true,
            "round 1 must not present itself as the latest input"
        );
        assert_eq!(
            outcomes[1]["stale"], false,
            "the follow-up round applied the waiting event and is current"
        );
        assert_eq!(
            events[1]["watermark"], 0,
            "the initial round applied no event"
        );
        assert_eq!(
            events[3]["watermark"], 7,
            "round 2 is attributed to the batch it applied"
        );
        assert_eq!(
            events[3]["changed"], 3,
            "the waiting event was not lost: round 2 absorbed it"
        );
        assert_eq!(*calls.borrow(), 2, "the follow-up round executed");
    }

    #[test]
    fn a_stale_text_round_says_so_and_the_next_round_clears_it() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let pending = Rc::new(Cell::new(true));
        let mut source = PendingSource::new(vec![marked_batch(2, 5)], Rc::clone(&pending));

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert!(
            output
                .contains("round 1 complete: success (stale: a newer change was already waiting)"),
            "the first round says its report may be superseded:\n{output}"
        );
        let second = output
            .lines()
            .find(|line| line.starts_with("round 2 complete"))
            .expect("the follow-up round reported");
        assert!(
            !second.contains("stale"),
            "the follow-up round applied the waiting change and is current: {second:?}"
        );
    }

    #[test]
    fn a_change_arriving_during_a_round_is_framed_stale() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = ScriptedAnalysis::new(vec![
            analysis_report(Vec::new()),
            analysis_report(Vec::new()),
        ]);
        let calls = Rc::clone(&analysis.calls);
        let pending = Rc::new(Cell::new(false));
        let mut rounds = PendingDuringRound {
            inner: ScriptedRounds {
                discovery: &discovery,
                analysis: &analysis,
            },
            pending: Rc::clone(&pending),
            flipped: Cell::new(false),
        };
        let mut source = PendingSource::new(vec![marked_batch(4, 6)], Rc::clone(&pending));

        let (code, events) =
            watch_json(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        let outcomes = events
            .iter()
            .filter(|event| {
                matches!(
                    event["event"].as_str(),
                    Some("round-complete" | "round-failed")
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes.len(), 2, "both rounds ran: {events:?}");
        assert_eq!(
            outcomes[0]["stale"], true,
            "the event arrived during round 1, so its report is superseded"
        );
        assert_eq!(
            outcomes[1]["stale"], false,
            "round 2 applied the event that arrived during round 1"
        );
        assert_eq!(
            events[3]["watermark"], 6,
            "round 2 is attributed to the batch it applied"
        );
        assert_eq!(*calls.borrow(), 2);
    }

    #[test]
    fn a_watcher_failure_is_fatal_and_nonzero() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = ScriptedSource::new(vec![
            watch_batch(1, false),
            watch::BatchOutcome::Fatal("the watcher stopped".to_owned()),
        ]);

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert!(
            output.contains("watch fatal: the watcher stopped"),
            "{output}"
        );
    }

    struct CancellingRounds<'a> {
        inner: ScriptedRounds<'a>,
    }

    impl watch::RoundRunner for CancellingRounds<'_> {
        fn plan(&mut self, request: &CheckRequest, trigger: &watch::Trigger) -> Result<CheckPlan> {
            self.inner.plan(request, trigger)
        }

        fn run_round(
            &mut self,
            plan: &CheckPlan,
            trigger: &watch::Trigger,
            context: &Context,
            observer: Option<Arc<dyn CheckObserver>>,
        ) -> CheckResult {
            // The production round observes the interrupt token at its
            // checkpoints; this seam returns the cancelled result without touching
            // the process-global flag, so the framing/withdrawal rule is testable.
            let mut result = self.inner.run_round(plan, trigger, context, observer);
            result.outcome = Outcome::Incomplete {
                reason: "the round was cancelled".to_owned(),
            };
            result.cancelled = true;
            result
        }
    }

    #[test]
    fn a_cancelled_round_is_framed_cancelled_and_never_clean() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = CancellingRounds {
            inner: ScriptedRounds {
                discovery: &discovery,
                analysis: &analysis,
            },
        };
        let mut source = ScriptedSource::new(vec![watch::BatchOutcome::Cancelled]);

        let (code, output) =
            watch_text(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert!(output.contains("round 1 cancelled:"), "{output}");
        assert!(
            !output.contains("round 1 complete: success"),
            "a cancelled round is never clean:\n{output}"
        );
        assert!(output.contains("watch cancelled"), "{output}");
    }

    #[test]
    fn json_watch_events_are_versioned_and_carry_each_field() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = ScriptedAnalysis::new(vec![analysis_report(vec![diagnostic("error")])]);
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = ScriptedSource::new(vec![watch_batch(2, false)]);

        let (code, events) =
            watch_json(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert_eq!(
            events
                .iter()
                .map(|event| event["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "watch-start",
                "round-start",
                "round-failed",
                "round-start",
                "round-complete",
                "watch-cancelled",
            ]
        );
        for event in &events {
            assert_eq!(event["schema"], watch::WATCH_SCHEMA);
        }
        assert_eq!(events[0]["context"]["product"], "default");
        assert_eq!(events[0]["context"]["sdk"]["status"], "unknown");
        assert_eq!(events[0]["watch"]["ignoreGenerated"], true);
        assert_eq!(events[1]["generation"], 1);
        assert_eq!(events[1]["round"], 1);
        assert_eq!(events[1]["trigger"], "initial");
        assert_eq!(events[1]["changed"], 0);
        assert_eq!(events[1]["overflowed"], false);
        assert_eq!(
            events[1]["watermark"], 0,
            "no event preceded the initial round"
        );
        assert_eq!(events[2]["generation"], 1);
        assert_eq!(
            events[2]["stale"], false,
            "nothing was enqueued when the round finished"
        );
        assert_eq!(events[2]["result"]["schema"], report::SCHEMA);
        assert_eq!(events[2]["result"]["outcome"], "failed");
        assert_eq!(events[2]["withdrawn"], serde_json::json!([]));
        assert_eq!(events[4]["result"]["outcome"], "success");
        assert!(
            events[4]["withdrawn"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["code"] == 1109),
            "the fixed diagnostic is withdrawn: {}",
            events[4]
        );
        assert_eq!(events[3]["trigger"], "changes");
        assert_eq!(events[3]["changed"], 2);
        assert_eq!(events[5]["generation"], 2);
        assert_eq!(events[5]["event"], "watch-cancelled");
    }

    fn check_args(fixture: &ProjectFixture) -> CheckArgs {
        CheckArgs {
            project_path: Some(fixture.root()),
            selection: SelectionArgs {
                product: Some("default".to_owned()),
                modules: Vec::new(),
                build_mode: Some("debug".to_owned()),
            },
            dependency: DependencyArgs::default(),
            sdk_root: None,
            json: JsonArgs::default(),
            short: false,
            sarif: false,
            fail_on: FailOn::Error,
            max_parallel: None,
            watch: false,
            stream_diagnostics: false,
        }
    }

    #[test]
    fn json_round_cancelled_carries_its_full_fields() {
        let fixture = ProjectFixture::new();
        let request = watch_request(&fixture.root());
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = CancellingRounds {
            inner: ScriptedRounds {
                discovery: &discovery,
                analysis: &analysis,
            },
        };
        let mut source = ScriptedSource::new(vec![watch::BatchOutcome::Cancelled]);

        let (code, events) =
            watch_json(&request, initial, &mut rounds, &mut source, &fixture.root());

        assert_eq!(code, EXIT_INTERNAL);
        assert_eq!(
            events
                .iter()
                .map(|event| event["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "watch-start",
                "round-start",
                "round-cancelled",
                "watch-cancelled"
            ]
        );
        let cancelled = &events[2];
        assert_eq!(cancelled["schema"], watch::WATCH_SCHEMA);
        assert_eq!(cancelled["event"], "round-cancelled");
        assert_eq!(cancelled["generation"], 1);
        assert_eq!(cancelled["round"], 1);
        assert_eq!(cancelled["result"]["schema"], report::SCHEMA);
        assert_eq!(cancelled["result"]["outcome"], "incomplete");
        assert_eq!(cancelled["result"]["completeness"]["complete"], false);
        assert_eq!(cancelled["withdrawn"], serde_json::json!([]));
        assert_eq!(events[3]["event"], "watch-cancelled");
        assert_eq!(events[3]["generation"], 1);
        assert_eq!(events[3]["round"], 1);
        assert_eq!(events[3]["reason"], "interrupted");
    }

    struct PanickingDiscovery;

    impl CheckDiscovery for PanickingDiscovery {
        fn resolve(&self, _request: &CheckRequest) -> Result<Discovered> {
            panic!("discovery must not run for a refused --watch --sarif");
        }
    }

    #[test]
    fn watch_sarif_is_refused_before_discovery() {
        let fixture = ProjectFixture::new();
        let mut args = check_args(&fixture);
        args.watch = true;
        args.sarif = true;
        let analysis = FakeAnalysis::empty();

        let code = run(
            args,
            &watch_context(&fixture.root()),
            &PanickingDiscovery,
            &analysis,
        );

        assert_eq!(code, EXIT_USAGE);
    }

    #[test]
    fn a_missing_sdk_is_described_with_its_reason() {
        let fixture = ProjectFixture::new();
        let plan = build_plan(
            &request(&fixture.root(), "default", &[], "debug"),
            &fixture.discovery_without_sdk(),
        )
        .unwrap();
        let lines = describe_plan(&plan).join("\n");
        assert!(lines.contains("sdk (missing:"), "{lines}");
        assert!(lines.contains("no DevEco Studio"), "{lines}");
    }
    /// A discovery seam that counts how often the watch rebuilt the plan.
    struct CountingDiscovery {
        inner: FakeDiscovery,
        resolves: Cell<usize>,
    }

    impl CountingDiscovery {
        fn new(inner: FakeDiscovery) -> Self {
            CountingDiscovery {
                inner,
                resolves: Cell::new(0),
            }
        }

        fn resolves(&self) -> usize {
            self.resolves.get()
        }
    }

    impl CheckDiscovery for CountingDiscovery {
        fn resolve(&self, request: &CheckRequest) -> Result<Discovered> {
            self.resolves.set(self.resolves.get() + 1);
            self.inner.resolve(request)
        }
    }

    /// A discovery seam whose answers the test changes between rounds: the
    /// environment-recovery cases (missing SDK, re-linked toolchain) are exactly
    /// "the same request now resolves something else".
    struct ScriptedDiscovery {
        answers: RefCell<VecDeque<Discovered>>,
        resolves: Cell<usize>,
    }

    impl ScriptedDiscovery {
        fn new(answers: Vec<Discovered>) -> Self {
            ScriptedDiscovery {
                answers: RefCell::new(answers.into()),
                resolves: Cell::new(0),
            }
        }

        fn resolves(&self) -> usize {
            self.resolves.get()
        }
    }

    impl CheckDiscovery for ScriptedDiscovery {
        fn resolve(&self, _request: &CheckRequest) -> Result<Discovered> {
            self.resolves.set(self.resolves.get() + 1);
            let mut answers = self.answers.borrow_mut();
            if answers.len() > 1 {
                Ok(answers.pop_front().expect("more than one answer is queued"))
            } else {
                answers
                    .front()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("the scripted discovery has no answer"))
            }
        }
    }

    /// A change source that performs one filesystem edit per batch, when the
    /// batch is requested.
    ///
    /// The edit is what makes a round see a real change: a source that returned
    /// a batch without touching the disk would describe an event nothing
    /// produced, and the round's report would still be the previous tree's.
    struct EditingSource {
        batches: VecDeque<watch::BatchOutcome>,
        edits: VecDeque<Box<dyn Fn()>>,
    }

    impl EditingSource {
        fn new(batches: Vec<watch::BatchOutcome>, edits: Vec<Box<dyn Fn()>>) -> Self {
            EditingSource {
                batches: batches.into(),
                edits: edits.into(),
            }
        }
    }

    impl watch::ChangeSource for EditingSource {
        fn next_batch(&mut self) -> watch::BatchOutcome {
            if let Some(edit) = self.edits.pop_front() {
                edit();
            }
            self.batches
                .pop_front()
                .unwrap_or(watch::BatchOutcome::Cancelled)
        }
    }

    /// One bounded batch naming exactly `events`.
    fn file_batch(events: &[(&Path, WatchedChangeKind)]) -> watch::BatchOutcome {
        watch::BatchOutcome::Ready(watch::WatchBatch {
            changed: events.len(),
            changes: events
                .iter()
                .map(|(path, kind)| watch::WatchChange {
                    path: (*path).to_path_buf(),
                    kind: *kind,
                    target: watch::WatchTarget::File,
                })
                .collect(),
            overflowed: false,
            rescan_required: false,
            watermark: 0,
        })
    }

    fn event_results(events: &[serde_json::Value]) -> Vec<&serde_json::Value> {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event["event"].as_str(),
                    Some(
                        "round-complete" | "round-failed" | "round-incomplete" | "round-cancelled"
                    )
                )
            })
            .map(|event| &event["result"])
            .collect()
    }

    /// A plain source edit reuses the plan and the workspace: no second project
    /// discovery, no second SDK scan, and the round still reports the edited
    /// file's state and withdraws nothing it did not re-check.
    #[test]
    fn a_watch_reuses_the_plan_and_workspace_for_plain_source_changes() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();
        let index = root.join("entry/src/main/ets/pages/Index.ets");
        let broken = "struct Index {\n  build() { )\n}\n";

        let mut source = EditingSource::new(
            vec![
                file_batch(&[(&index, WatchedChangeKind::Changed)]),
                file_batch(&[(&index, WatchedChangeKind::Changed)]),
            ],
            vec![
                Box::new({
                    let index = index.clone();
                    let broken = broken.to_owned();
                    move || fs::write(&index, &broken).unwrap()
                }),
                Box::new({
                    let index = index.clone();
                    move || fs::write(&index, "struct Index {\n  build() {\n  }\n}\n").unwrap()
                }),
            ],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let results = event_results(&events);
        assert_eq!(
            results.len(),
            3,
            "the initial round and two change rounds ran"
        );
        assert_eq!(
            discovery.resolves(),
            1,
            "a plain source change does not re-run project discovery"
        );
        assert_eq!(
            rounds.opens.get(),
            1,
            "a plain source change keeps the analysis host"
        );
        let errors = |result: &serde_json::Value| {
            result["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|diagnostic| diagnostic["severity"] == "error")
                .cloned()
                .collect::<Vec<_>>()
        };
        assert!(
            errors(results[1])
                .iter()
                .any(|diagnostic| { diagnostic["path"] == "entry/src/main/ets/pages/Index.ets" }),
            "the incremental round reports the edited file's syntax error: {}",
            results[1]["diagnostics"]
        );
        assert!(
            errors(results[2]).is_empty(),
            "the repaired file leaves no error behind: {}",
            results[2]["diagnostics"]
        );
        assert_eq!(
            results[2]["coverage"]["targets"], 2,
            "the target set is the initial enumeration's"
        );
        assert_eq!(
            rounds.reused.get(),
            1,
            "the other module's target cannot read the edited file, so the round carries it"
        );
    }

    /// A created source re-plans the project (discovery runs again) but keeps the
    /// host: the same workspace re-enumerates, and the new file joins the target
    /// set.
    #[test]
    fn a_created_source_replans_the_project_in_the_same_workspace() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();
        let added = root.join("entry/src/main/ets/pages/Added.ets");

        let mut source = EditingSource::new(
            vec![file_batch(&[(&added, WatchedChangeKind::Created)])],
            vec![Box::new({
                let added = added.clone();
                move || fs::write(&added, "export const added = 1;\n").unwrap()
            })],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let results = event_results(&events);
        assert_eq!(results.len(), 2);
        assert_eq!(
            discovery.resolves(),
            2,
            "a created source re-plans the project"
        );
        assert_eq!(
            rounds.opens.get(),
            1,
            "a project-level round keeps the analysis host"
        );
        assert_eq!(
            results[1]["coverage"]["targets"], 3,
            "the created source joins the target set: {}",
            results[1]["coverage"]
        );
    }

    /// An event below the selected SDK is an environment change: the plan is
    /// rebuilt and the workspace — the SDK scan and its caches — is rebuilt with
    /// it.
    #[test]
    fn an_environment_change_rebuilds_the_plan_and_the_workspace() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();
        let sdk_file = root.join("sdk/default/openharmony/ets/api/@ohos.ability.d.ts");

        let mut source = EditingSource::new(
            vec![file_batch(&[(&sdk_file, WatchedChangeKind::Changed)])],
            vec![Box::new(|| {})],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        assert_eq!(event_results(&events).len(), 2);
        assert_eq!(discovery.resolves(), 2, "an environment change re-plans");
        assert_eq!(
            rounds.opens.get(),
            2,
            "an environment change rebuilds the analysis host"
        );
    }

    /// Replacing a declaration in the selected SDK in place — same path,
    /// different bytes — must replace the host, not publish into the old one:
    /// the environment identity is a content generation.
    #[test]
    fn an_in_place_sdk_replacement_rebuilds_the_environment() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let sdk_file =
            fixture.write_sdk_declaration("export interface Ability { value: number }\n");
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();

        let mut source = EditingSource::new(
            vec![file_batch(&[(&sdk_file, WatchedChangeKind::Changed)])],
            vec![Box::new({
                let sdk_file = sdk_file.clone();
                move || {
                    fs::write(&sdk_file, "export interface Ability { value: string }\n").unwrap()
                }
            })],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        assert_eq!(event_results(&events).len(), 2);
        assert_eq!(discovery.resolves(), 2, "the environment event re-plans");
        assert_eq!(
            rounds.opens.get(),
            2,
            "the old host must not be reused for new content at the same path"
        );
        assert_eq!(
            rounds.sdk_scans.get(),
            2,
            "the replacement host scans the changed SDK again"
        );
        let environments = rounds.environments.borrow();
        assert_eq!(environments.len(), 2);
        assert!(environments[1].sdk.starts_with("sdk-content:"));
        assert_ne!(
            environments[0].sdk, environments[1].sdk,
            "a content replacement at the same path is a different environment"
        );
        assert_eq!(
            rounds.reused.get(),
            0,
            "a rebuilt host cannot carry the previous host's answers"
        );
    }

    /// A toolchain-selection edit is an environment change, even though the file
    /// lives inside the project and the resulting SDK path may be unchanged.
    #[test]
    fn a_selection_file_change_escalates_to_an_environment_rebuild() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let selection = root.join(".hapx/config.toml");
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();

        let mut source = EditingSource::new(
            vec![file_batch(&[(&selection, WatchedChangeKind::Changed)])],
            vec![Box::new({
                let selection = selection.clone();
                move || {
                    fs::create_dir_all(selection.parent().unwrap()).unwrap();
                    fs::write(&selection, "toolchain = 'fixture'\n").unwrap();
                }
            })],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        assert_eq!(event_results(&events).len(), 2);
        assert_eq!(
            discovery.resolves(),
            2,
            "a selection edit re-resolves the toolchain"
        );
        assert_eq!(
            rounds.opens.get(),
            2,
            "the host built from the old selection cannot answer the new one"
        );
        let environments = rounds.environments.borrow();
        assert_ne!(
            environments[0].selection, environments[1].selection,
            "the selection content generation follows the file bytes"
        );
    }

    /// A selection edit the watcher did not deliver is still caught before an
    /// incremental round: the selection stamp is re-read (a few small files) and
    /// the round re-plans instead of publishing into a host built from the old
    /// toolchain.
    #[test]
    fn an_undelivered_selection_change_replans_before_an_incremental_round() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let selection = root.join(".hapx/config.toml");
        let index = root.join("entry/src/main/ets/pages/Index.ets");
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();

        let mut source = EditingSource::new(
            // The batch names only the source edit; the selection change is an
            // out-of-band write the watcher missed.
            vec![file_batch(&[(&index, WatchedChangeKind::Changed)])],
            vec![Box::new({
                let selection = selection.clone();
                move || {
                    fs::create_dir_all(selection.parent().unwrap()).unwrap();
                    fs::write(&selection, "toolchain = 'late'\n").unwrap();
                }
            })],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        assert_eq!(event_results(&events).len(), 2);
        assert_eq!(
            discovery.resolves(),
            2,
            "the lightweight selection stamp catches the missed edit"
        );
        assert_eq!(
            rounds.opens.get(),
            2,
            "the held host was built from the old selection and must be replaced"
        );
        let environments = rounds.environments.borrow();
        assert_ne!(
            environments[0].selection, environments[1].selection,
            "the selection content generation follows the file bytes"
        );
    }

    /// A missing SDK that still names a selected toolchain watches that
    /// installation's root (or its nearest parent), so a relink/install wakes a
    /// re-plan instead of leaving the watch blind to the environment.
    #[test]
    fn a_missing_sdk_that_names_a_toolchain_watches_its_root() {
        let fixture = ProjectFixture::new();
        let toolchain_root = fixture.root().join("toolchain");
        fs::create_dir_all(&toolchain_root).unwrap();
        let sdk = SdkPlan::Missing {
            reason: "the selected toolchain has no installed sdk/default".to_owned(),
            toolchain: Some(ToolchainRef {
                name: "fixture-toolchain".to_owned(),
                root: toolchain_root.clone(),
            }),
        };

        let environment = environment_inputs(&sdk, &fixture.root());
        assert!(
            environment
                .dirs
                .iter()
                .any(|dir| dir == &toolchain_root.canonicalize().unwrap()),
            "the selected toolchain root is an environment input: {environment:?}"
        );
        let plan = watch::WatchPlan::discover(&fixture.root(), &[]).with_environment(environment);
        assert!(
            plan.is_relevant(&toolchain_root.join("sdk")),
            "an SDK appearing under the selected toolchain wakes the watch"
        );
    }

    /// The check fixture must not read the developer's real hapx home; the
    /// environment tests depend on this isolation.
    #[test]
    fn the_check_fixture_isolates_hapx_paths() {
        let fixture = ProjectFixture::new();
        let paths = crate::paths::discover().unwrap();
        assert!(
            paths.config.starts_with(fixture.directory.path()),
            "the test thread resolves its own hapx config: {}",
            paths.config.display()
        );
        assert!(
            paths.data.starts_with(fixture.directory.path()),
            "the test thread resolves its own hapx data: {}",
            paths.data.display()
        );
    }

    /// A missing SDK makes the round incomplete; when the environment appears,
    /// the recovered round must equal a session built fresh against it.
    #[test]
    fn a_missing_sdk_round_is_incomplete_and_recovers_like_a_fresh_session() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        fixture.write_sdk_declaration("export interface Ability { value: number }\n");
        let selection = root.join(".hapx/config.toml");
        let project = fixture.project();
        let missing = Discovered {
            project: project.clone(),
            sdk: SdkPlan::Missing {
                reason: "no DevEco Studio or Command Line Tools installation was found".to_owned(),
                toolchain: None,
            },
        };
        let supplied = Discovered {
            project,
            sdk: SdkPlan::Supplied {
                root: root.join("sdk"),
                origin: SdkOrigin::Explicit,
                toolchain: None,
            },
        };
        let discovery = ScriptedDiscovery::new(vec![missing, supplied.clone()]);
        let request = watch_request(&root);
        let initial = build_plan(&request, &discovery).unwrap();

        let mut source = EditingSource::new(
            vec![file_batch(&[(&selection, WatchedChangeKind::Changed)])],
            vec![Box::new({
                let selection = selection.clone();
                move || {
                    fs::create_dir_all(selection.parent().unwrap()).unwrap();
                    fs::write(&selection, "toolchain = 'linked'\n").unwrap();
                }
            })],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);
        assert_eq!(code, EXIT_INTERNAL);
        assert_eq!(
            discovery.resolves(),
            2,
            "the missing environment round re-resolves discovery"
        );
        let results = event_results(&events);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["outcome"], "incomplete");
        assert!(
            results[0]["completeness"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("SDK is missing")),
            "the missing environment is named: {}",
            results[0]
        );

        // The oracle: the same disk state, a fresh session, no earlier round.
        let oracle_discovery = FakeDiscovery {
            project: supplied.project.clone(),
            sdk: supplied.sdk.clone(),
        };
        let oracle_plan = build_plan(&request, &oracle_discovery).unwrap();
        let mut oracle_rounds = ProductionRounds::new(&oracle_discovery);
        let mut oracle_source = ScriptedSource::new(Vec::new());
        let (_, oracle_events) = watch_json(
            &request,
            oracle_plan,
            &mut oracle_rounds,
            &mut oracle_source,
            &root,
        );
        let oracle = event_results(&oracle_events)[0];
        assert_same_analysis(results[1], oracle);
    }

    /// A toolchain-selection directory whose environment watch is degraded for
    /// one round is reported incomplete, and the next healthy round is clean
    /// again; the watch keeps running throughout.
    #[test]
    fn a_degraded_environment_watch_reports_incomplete_and_recovers() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = FakeAnalysis::empty();
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = DegradedSource::new(vec![watch_batch(1, false)], 2);

        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let names: Vec<_> = events
            .iter()
            .map(|event| event["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "watch-start",
                "round-start",
                "round-incomplete",
                "round-start",
                "round-complete",
                "watch-cancelled",
            ]
        );
        assert!(
            events[2]["result"]["completeness"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("could not be fully watched")),
            "the degraded round names the environment: {}",
            events[2]
        );
        assert_eq!(
            events[2]["withdrawn"],
            serde_json::json!([]),
            "an incomplete round withdraws nothing"
        );
        assert_eq!(events[4]["result"]["outcome"], "success");
    }

    /// A degraded environment must not hide a genuine failure: a round the
    /// diagnostic policy failed stays `round-failed` with its `--fail-on`
    /// reason, while only a successful round is downgraded to incomplete.
    #[test]
    fn a_degraded_environment_does_not_rewrite_a_failed_round() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = fixture.discovery();
        let initial = build_plan(&request, &discovery).unwrap();
        let analysis = ScriptedAnalysis::new(vec![
            analysis_report(vec![diagnostic("error")]),
            analysis_report(Vec::new()),
        ]);
        let mut rounds = ScriptedRounds {
            discovery: &discovery,
            analysis: &analysis,
        };
        let mut source = DegradedSource::new(vec![watch_batch(1, false)], 2);

        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let names: Vec<_> = events
            .iter()
            .map(|event| event["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "watch-start",
                "round-start",
                "round-failed",
                "round-start",
                "round-complete",
                "watch-cancelled",
            ],
            "the degraded round keeps its failing verdict: {events:?}"
        );
        assert_eq!(events[2]["result"]["outcome"], "failed");
        assert!(
            events[2]["result"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("--fail-on")),
            "the fail-on gate still explains the failure: {}",
            events[2]
        );
        assert_eq!(
            events[2]["withdrawn"],
            serde_json::json!([]),
            "a failed round withdraws nothing"
        );
        assert_eq!(events[4]["result"]["outcome"], "success");
    }

    /// While the environment watch is degraded the runner must not keep the
    /// host: every round re-plans discovery and rebuilds from the current disk
    /// state instead of publishing into a host built from unobserved facts.
    #[test]
    fn a_degraded_environment_watch_rebuilds_instead_of_reusing_the_old_host() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();
        let mut rounds = ProductionRounds::new(&discovery);
        let mut source = DegradedSource::new(vec![watch_batch(1, false)], usize::MAX);

        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let results = event_results(&events);
        assert_eq!(results.len(), 2);
        for result in &results {
            assert_eq!(result["outcome"], "incomplete");
            assert!(
                result["completeness"]["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("could not be fully watched")),
                "every degraded round is incomplete: {result}"
            );
        }
        assert!(
            discovery.resolves() >= 2,
            "a degraded round re-resolves discovery instead of reusing the plan: {}",
            discovery.resolves()
        );
        assert!(
            rounds.opens.get() >= 2,
            "no host is retained across degraded rounds: {}",
            rounds.opens.get()
        );
        assert_eq!(rounds.reused.get(), 0);
    }

    /// An event that arrives after an environment rebuild is not lost: the
    /// rebuilt host answers the next round, and that round applies the queued
    /// change.
    #[test]
    fn an_event_after_an_environment_rebuild_is_not_lost() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let sdk_file =
            fixture.write_sdk_declaration("export interface Ability { value: number }\n");
        let index = root.join("entry/src/main/ets/pages/Index.ets");
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();

        let mut source = EditingSource::new(
            vec![
                file_batch(&[(&sdk_file, WatchedChangeKind::Changed)]),
                file_batch(&[(&index, WatchedChangeKind::Changed)]),
            ],
            vec![
                Box::new({
                    let sdk_file = sdk_file.clone();
                    move || {
                        fs::write(&sdk_file, "export interface Ability { value: string }\n")
                            .unwrap()
                    }
                }),
                Box::new({
                    let index = index.clone();
                    move || fs::write(&index, "const broken: number = ;\n").unwrap()
                }),
            ],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let results = event_results(&events);
        assert_eq!(
            results.len(),
            3,
            "initial, environment, and queued source round"
        );
        assert_eq!(rounds.opens.get(), 2);
        assert!(
            results[2]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| {
                    diagnostic["path"] == "entry/src/main/ets/pages/Index.ets"
                        && diagnostic["severity"] == "error"
                }),
            "the queued change is applied after the rebuild: {}",
            results[2]["diagnostics"]
        );
        assert_eq!(
            results[2]["coverage"]["targets"], 2,
            "the rebuilt host's enumeration is the round's target set"
        );
    }

    /// Compare two `hapx-check/3` documents without their observation-only
    /// timings: the recovered and fresh sessions must agree on every fact.
    fn assert_same_analysis(left: &serde_json::Value, right: &serde_json::Value) {
        let mut left = left.clone();
        let mut right = right.clone();
        left.as_object_mut().unwrap().remove("performance");
        right.as_object_mut().unwrap().remove("performance");
        assert_eq!(left, right);
    }

    /// A restart-host round has no host to project a document from: the
    /// workspace already replaced its torn session before the round returned, so
    /// the command must branch on the round's invalidation and emit the
    /// no-snapshot report. The document then keeps `files.len() == targets`
    /// instead of mixing the old enumeration with the fresh session.
    #[test]
    fn a_restart_host_round_documents_no_targets_and_no_per_file_facts() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();
        let mut rounds = ProductionRounds::new(&discovery);
        rounds.restart_next_round.set(true);
        let mut source = ScriptedSource::new(Vec::new());

        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let results = event_results(&events);
        assert_eq!(results.len(), 1, "only the initial round ran: {events:?}");
        let document = results[0];
        assert_eq!(
            document["coverage"]["targets"], 0,
            "no enumeration may be claimed for a restarted host: {document}"
        );
        assert_eq!(document["coverage"]["checked"], 0);
        let files = document["coverage"]["files"].as_array().unwrap();
        assert!(
            files.is_empty(),
            "no per-file facts without a snapshot: {document}"
        );
        assert_eq!(document["coverage"]["config"]["files"], 0);
        assert_eq!(document["outcome"], "incomplete");
        assert_eq!(document["completeness"]["complete"], false);
        assert!(
            document["completeness"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("analysis host was restarted")),
            "the document names the restart: {document}"
        );
    }
    /// The watcher's last-event-wins coalescing turns "create a file, then write
    /// it within the debounce" into a single `Changed` event. The round must
    /// still enumerate the new file: a changed path the last enumeration never
    /// counted is project-level, never an ordinary edit.
    #[test]
    fn a_coalesced_create_and_write_is_checked_as_a_new_target() {
        let fixture = ProjectFixture::new();
        let root = fixture.root();
        let request = watch_request(&root);
        let discovery = CountingDiscovery::new(fixture.discovery());
        let initial = build_plan(&request, &discovery).unwrap();
        let added = root.join("entry/src/main/ets/pages/Added.ets");

        let mut source = EditingSource::new(
            vec![file_batch(&[(&added, WatchedChangeKind::Changed)])],
            vec![Box::new({
                let added = added.clone();
                move || fs::write(&added, "exprot const broken = ;\n").unwrap()
            })],
        );
        let mut rounds = ProductionRounds::new(&discovery);
        let (code, events) = watch_json(&request, initial, &mut rounds, &mut source, &root);

        assert_eq!(code, EXIT_INTERNAL);
        let results = event_results(&events);
        assert_eq!(results.len(), 2);
        assert_eq!(
            discovery.resolves(),
            2,
            "an unseen changed source re-plans the project"
        );
        assert_eq!(rounds.opens.get(), 1, "the analysis host is still reused");
        assert_eq!(
            results[1]["coverage"]["targets"], 3,
            "the coalesced creation joins the target set: {}",
            results[1]["coverage"]
        );
        assert!(
            results[1]["diagnostics"].as_array().unwrap().iter().any(
                |diagnostic| diagnostic["path"] == "entry/src/main/ets/pages/Added.ets"
                    && diagnostic["severity"] == "error"
            ),
            "the new file is diagnosed, not silently skipped: {}",
            results[1]["diagnostics"]
        );
    }
}
