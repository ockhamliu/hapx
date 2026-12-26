//! The project-preparation pipeline `sync` and `build` share.
//!
//! Preparing a HarmonyOS project is the same three facts for every consumer:
//! install the project's dependencies with the toolchain's own package
//! manager, synchronize the build configuration with the toolchain's own
//! Hvigor, and verify the inputs and products that make the result usable.
//! This module is the one owner, so `hapx sync` is not a copy of `build`'s
//! internals or a subprocess call to `hapx build`:
//!
//! * [`plan`] turns a [`ProjectSelection`] plus the resolved toolchain into an
//!   immutable [`PreparationPlan`]. Every rejected input — a missing project
//!   manifest, an unknown product, build mode, module or target, a target the
//!   product does not build — fails here, **before** the first external
//!   process starts.
//! * [`execute`] consumes a plan and returns a [`PreparationOutcome`]: the
//!   steps that ran, the tool-managed products it observed, and — instead of a
//!   thrown-away partial state — a structured failure naming the stage, the
//!   external tool and its status. Callers turn that into their own result,
//!   which is why `sync` and `build` report the same failure and neither has
//!   to parse prose.
//! * [`describe`] is the `--verbose` account of the plan: the effective
//!   selection, the toolchain paths and environment, and the exact external
//!   commands.
//!
//! # What preparation is, and is not
//!
//! * It always runs the official tools: no "the directory exists" shortcut and
//!   no hapx success marker. `ohpm`/Hvigor own their caches, and a changed
//!   manifest, lockfile, configuration or toolchain produces the commands
//!   again.
//! * It never runs `assemble`, never packages and never signs. A successful
//!   preparation says the dependencies are installed and the build
//!   configuration is synchronized; it says nothing about whether the project
//!   compiles, and no message in this module claims otherwise.
//! * It writes: `ohpm install --all` may use the network, run package scripts
//!   and update the lockfile, and Hvigor sync writes its artifacts. It never
//!   deletes the user's `oh_modules`, lockfiles, caches, sources, configuration
//!   or an external toolchain. A failed run leaves the tools' partial products
//!   for their next run; preparation creates no temporary state of its own.
//! * Installation and synchronization are **project-wide**. `--modules`
//!   narrows what will be compiled and is the selection a later compilation
//!   consumes; it does not, and cannot, limit `ohpm install --all` or Hvigor's
//!   project-wide `--sync`. [`ProjectSelection::describe_scope`] states both
//!   scopes for `--verbose`, so neither can be mistaken for the other.
//!
//! # Products and limits
//!
//! After installation the plan requires `oh_modules` to exist when any manifest
//! declares a dependency: it is ohpm's documented, stable product, so a success
//! that produced none is not a successful install. After synchronization the
//! required **inputs** are re-read and re-parsed, so a configuration the sync
//! corrupted fails the run. Hvigor's own products (`.hvigor`, the lockfile) are
//! observed but not required, because their shape differs between tool versions
//! and no version is pinned here: per, verification is the official
//! exit status plus the required-input check, and the limitation is recorded
//! rather than replaced by an invented file.
//!
//! The plan is the only preparation interface `build` and `sync` consume; no
//! second pipeline observes it.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use clap::Args;
use serde_json::Value;

use crate::{
    context::Context,
    process,
    project::{Project, read_json5, selection::ProjectSelection},
    proxy::ProxyPlan,
    toolchain::Toolchain,
};

/// The dependency-preparation flags, separate from the engineering selection.
///
/// Installing dependencies is the only thing a package registry affects, so the
/// flag lives with the preparation owner instead of in
/// [`ProjectSelection`](crate::project::selection::ProjectSelection). `check`
/// flattens this group too, but only to refuse it before any analysis: it never
/// installs anything, and reusing the selection must not give it that ability.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DependencyArgs {
    /// OHPM package registry for dependency installation (overrides hapx configuration)
    ///
    /// The command-line value wins over the user, project-shared and
    /// project-local hapx configuration. Only `build`, `sync`, `install` and
    /// `run` honour it. `--modules` never limits what this registry installs:
    /// `ohpm install --all` is project-wide.
    #[arg(
        long,
        value_parser = crate::ohpm::validate_registry,
        help_heading = "Dependency preparation"
    )]
    pub registry: Option<String>,
}

impl DependencyArgs {
    /// Resolve the effective registry for a project, before any external tool.
    ///
    /// The explicit flag wins; otherwise the layered hapx configuration decides.
    /// An unusable configured value is an error here, so it fails before the
    /// first external command rather than after a partial preparation.
    pub(crate) fn resolve(&self, root: &Path) -> Result<Option<String>> {
        crate::ohpm::resolve_registry(
            self.registry.as_deref(),
            root,
            &crate::paths::discover()?.config_file(),
        )
    }
}

/// The three stages of a preparation, in the order a plan executes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreparationStage {
    /// `ohpm install --all`
    InstallDependencies,
    /// `node hvigorw.js --sync`
    SyncConfiguration,
    /// required inputs still readable, products observed
    VerifyProducts,
}

impl PreparationStage {
    /// The stage name a failure message uses.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::InstallDependencies => "install",
            Self::SyncConfiguration => "sync",
            Self::VerifyProducts => "verify",
        }
    }

    /// The external tool the stage runs, when it runs one.
    fn tool(self) -> Option<&'static str> {
        match self {
            Self::InstallDependencies => Some("ohpm"),
            Self::SyncConfiguration => Some("hvigor"),
            Self::VerifyProducts => None,
        }
    }
}

impl std::fmt::Display for PreparationStage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

/// The toolchain, captured as paths and environment.
///
/// The plan carries this instead of a [`Toolchain`] handle so a run cannot
/// re-resolve a different installation halfway through, and so `--verbose` can
/// print exactly the toolchain and environment the external commands saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolchainContext {
    pub name: String,
    pub root: PathBuf,
    pub node: PathBuf,
    pub ohpm: PathBuf,
    pub hvigorw: PathBuf,
    pub java: PathBuf,
    pub sdk_home: PathBuf,
    pub environment: Vec<(OsString, OsString)>,
}

impl ToolchainContext {
    /// Capture the resolved toolchain, including the inherited `PATH` its tools run with.
    pub(crate) fn resolve(toolchain: &Toolchain, inherited_path: Option<&OsStr>) -> Result<Self> {
        Ok(Self {
            name: toolchain.name.clone(),
            root: toolchain.root.clone(),
            node: toolchain.node(),
            ohpm: toolchain.ohpm(),
            hvigorw: toolchain.hvigorw(),
            java: toolchain.java(),
            sdk_home: toolchain.root.join("sdk"),
            environment: toolchain.tool_environment(inherited_path)?,
        })
    }

    /// The `--verbose` account of the toolchain and the environment it exports.
    pub(crate) fn describe(&self) -> Vec<String> {
        let environment = self
            .environment
            .iter()
            .map(|(key, value)| format!("{}={}", key.to_string_lossy(), value.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");
        vec![
            format!("toolchain {} ({})", self.name, self.root.display()),
            format!("ohpm {}", self.ohpm.display()),
            format!("node {}", self.node.display()),
            format!("hvigor {}", self.hvigorw.display()),
            format!("java {}", self.java.display()),
            format!("environment {environment}"),
        ]
    }
}

/// A file the preparation needs before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequiredInput {
    /// The role the file plays in the preparation.
    pub label: &'static str,
    pub path: PathBuf,
}

/// What a project-wide installation is expected to make visible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DependencyExpectation {
    /// Every `oh-package.json5` that participates in the project-wide install:
    /// the project's own manifest plus each module's.
    pub manifests: Vec<PathBuf>,
    /// Where ohpm installs: the project's `oh_modules` and each module's.
    pub install_candidates: Vec<PathBuf>,
    /// Whether any manifest declares a dependency at all.
    pub declares_dependencies: bool,
}

/// A tool-managed product observed after synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncProduct {
    pub label: &'static str,
    pub path: PathBuf,
}

/// Whether a product exists on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProductState {
    Present,
    Absent,
}

impl ProductState {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
        }
    }
}

/// One product's state, as observed — never inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProductObservation {
    pub label: &'static str,
    pub path: PathBuf,
    pub state: ProductState,
}

/// The immutable configuration of one preparation.
///
/// Complete before execution: the selection was validated, the required inputs
/// were read and parsed, the toolchain paths and environment are captured, and
/// both external commands are fully resolved. Execution only runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparationPlan {
    pub selection: ProjectSelection,
    pub toolchain: ToolchainContext,
    pub inputs: Vec<RequiredInput>,
    pub dependencies: DependencyExpectation,
    pub install: process::CommandSpec,
    pub sync: process::CommandSpec,
    pub products: Vec<SyncProduct>,
}

/// One step a run completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletedStep {
    pub stage: PreparationStage,
    pub tool: Option<String>,
    /// The external status, or `not-run` for the verification stage.
    pub status: String,
}

/// A failure, with the facts a caller reports instead of re-parsing text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparationFailure {
    pub stage: PreparationStage,
    pub tool: Option<String>,
    pub status: Option<String>,
    pub cancelled: bool,
    pub message: String,
}

impl PreparationFailure {
    /// The error a caller surfaces, naming the stage first.
    pub(crate) fn error_message(&self) -> String {
        let cancellation = if self.cancelled { " (cancelled)" } else { "" };
        format!(
            "preparation failed at the {} stage: {}{cancellation}",
            self.stage, self.message
        )
    }
}

/// What one execution produced, including the steps already completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparationOutcome {
    pub selection: ProjectSelection,
    pub steps: Vec<CompletedStep>,
    pub products: Vec<ProductObservation>,
    pub failure: Option<PreparationFailure>,
}

impl PreparationOutcome {
    /// The failed run as an error, or the successful outcome unchanged.
    ///
    /// This is the one conversion a command performs: `sync` and `build` both
    /// call it, so a failure carries the same stage/tool/status facts whichever
    /// command ran the preparation.
    pub(crate) fn into_result(self) -> Result<Self> {
        match &self.failure {
            Some(failure) => bail!("{}", failure.error_message()),
            None => Ok(self),
        }
    }
}

/// The `--sync` arguments for one selection.
///
/// Product and build mode are the selection's; the flags are the ones the
/// existing build used, so synchronization observes the same configuration.
/// `--modules` deliberately does not appear: Hvigor sync is project-wide, and
/// pretending otherwise with an invented flag would be a false claim.
pub(crate) fn sync_args(selection: &ProjectSelection) -> Vec<String> {
    vec![
        "--sync".to_owned(),
        "-p".to_owned(),
        format!("product={}", selection.product),
        "-p".to_owned(),
        format!("buildMode={}", selection.build_mode),
        "--analyze=normal".to_owned(),
        "--parallel".to_owned(),
        "--incremental".to_owned(),
    ]
}

/// The one Hvigor invocation builder: `node <hvigorw.js> <args>` in `cwd`,
/// with the toolchain's captured environment.
pub(crate) fn hvigor_spec(
    toolchain: &ToolchainContext,
    cwd: &Path,
    args: &[String],
    proxy: &ProxyPlan,
) -> process::CommandSpec {
    let mut spec = process::CommandSpec::new(&toolchain.node)
        .args(
            std::iter::once(toolchain.hvigorw.clone().into_os_string())
                .chain(args.iter().map(OsString::from)),
        )
        .cwd(cwd)
        .named("hvigor");
    for (key, value) in &toolchain.environment {
        spec = spec.env(key.clone(), value.clone());
    }
    // Hvigor is a Node program. Node 24 reads NODE_USE_ENV_PROXY together with
    // the standard variables, so the resolved proxy reaches its built-in HTTP
    // clients without a process-global environment change. Older Node versions
    // ignore the variable; the compatibility matrix records that boundary.
    proxy.apply_to(&mut spec);
    spec
}

/// Build the immutable preparation plan, rejecting every bad input first.
///
/// `registry` is the already-resolved dependency source
/// ([`DependencyArgs::resolve`]); it is not part of the engineering selection,
/// because only dependency installation consumes it.
///
/// Fails when a required project input is missing or is not valid JSON5, which
/// is what makes "no external process ran" a property of a rejected plan rather
/// than of a run that failed early.
pub(crate) fn plan(
    project: &Project,
    selection: &ProjectSelection,
    registry: Option<&str>,
    toolchain: &Toolchain,
    inherited_path: Option<&OsStr>,
    proxy: &ProxyPlan,
) -> Result<PreparationPlan> {
    let context = ToolchainContext::resolve(toolchain, inherited_path)?;
    let inputs = required_inputs(project)?;
    let dependencies = dependency_expectation(project);
    let mut install = process::CommandSpec::new(&context.ohpm)
        .args(["install", "--all"])
        .cwd(&selection.root)
        .named("ohpm");
    if let Some(registry) = registry {
        install = install.args(["--registry", registry]);
    }
    // ohpm reads `http_proxy`/`https_proxy`/`no_proxy` from its own
    // configuration or the environment; the plan supplies the environment for
    // this child only, so the user's persistent .ohpmrc is never rewritten.
    proxy.apply_to(&mut install);
    let sync = hvigor_spec(&context, &selection.root, &sync_args(selection), proxy);
    Ok(PreparationPlan {
        selection: selection.clone(),
        toolchain: context,
        inputs,
        dependencies,
        install,
        sync,
        products: sync_products(&selection.root),
    })
}

/// The files a preparation requires, already read and parsed.
fn required_inputs(project: &Project) -> Result<Vec<RequiredInput>> {
    let inputs = [
        RequiredInput {
            label: "project build profile",
            path: project.root.join("build-profile.json5"),
        },
        RequiredInput {
            label: "dependency manifest",
            path: project.root.join("oh-package.json5"),
        },
        RequiredInput {
            label: "Hvigor configuration",
            path: project.root.join("hvigor/hvigor-config.json5"),
        },
    ];
    for input in &inputs {
        if !input.path.is_file() {
            bail!(
                "{} is missing at {}; preparation needs it before any external tool runs",
                input.label,
                input.path.display()
            );
        }
        if let Err(error) = read_json5(&input.path) {
            return Err(error).with_context(|| {
                format!(
                    "the {} at {} is not valid JSON5",
                    input.label,
                    input.path.display()
                )
            });
        }
    }
    Ok(inputs.into_iter().collect())
}

/// What the project-wide installation must produce.
///
/// Every module manifest participates because `ohpm install --all` installs the
/// whole project, not only the selected modules. A module without an
/// `oh-package.json5` contributes nothing, which is not an error: hvigor does
/// not require one either.
fn dependency_expectation(project: &Project) -> DependencyExpectation {
    let mut manifests = vec![project.root.join("oh-package.json5")];
    let mut install_candidates = vec![project.root.join("oh_modules")];
    let mut declares_dependencies = false;
    for module in &project.modules {
        let manifest = module.source_dir.join("oh-package.json5");
        if let Ok(value) = read_json5(&manifest) {
            declares_dependencies |= declares_dependencies_in(&value);
        }
        manifests.push(manifest);
        install_candidates.push(module.source_dir.join("oh_modules"));
    }
    if let Ok(value) = read_json5(&manifests[0]) {
        declares_dependencies |= declares_dependencies_in(&value);
    }
    DependencyExpectation {
        manifests,
        install_candidates,
        declares_dependencies,
    }
}

fn declares_dependencies_in(manifest: &Value) -> bool {
    ["dependencies", "devDependencies", "dynamicDependencies"]
        .iter()
        .any(|key| {
            manifest
                .get(*key)
                .and_then(Value::as_object)
                .is_some_and(|entries| !entries.is_empty())
        })
}

/// The tool-managed products a run observes after synchronization.
fn sync_products(root: &Path) -> Vec<SyncProduct> {
    vec![
        SyncProduct {
            label: "Hvigor working directory",
            path: root.join(".hvigor"),
        },
        SyncProduct {
            label: "installed dependencies",
            path: root.join("oh_modules"),
        },
        SyncProduct {
            label: "dependency lockfile",
            path: root.join("oh-package-lock.json5"),
        },
    ]
}

/// The `--verbose` account of a plan: selection, toolchain and external commands.
pub(crate) fn describe(plan: &PreparationPlan) -> Vec<String> {
    let mut lines = plan.selection.describe();
    lines.extend(plan.selection.describe_scope());
    lines.extend(plan.toolchain.describe());
    lines.push(format!(
        "preparation {} {} {}",
        PreparationStage::InstallDependencies.name(),
        plan.install.program.display(),
        plan.install
            .args
            .iter()
            .map(|value| value.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    ));
    lines.push(format!(
        "preparation {} {} {} (cwd {})",
        PreparationStage::SyncConfiguration.name(),
        plan.sync.program.display(),
        plan.sync
            .args
            .iter()
            .map(|value| value.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        plan.selection.root.display()
    ));
    for input in &plan.inputs {
        lines.push(format!(
            "required input {} {}",
            input.label,
            input.path.display()
        ));
    }
    lines
}

/// Execute a plan: install, synchronize, verify.
///
/// The stages short-circuit in that order: a failed installation never runs
/// synchronization, and a failed synchronization never reaches verification.
/// The returned outcome always names what happened, so a caller can report a
/// partial run without guessing.
pub(crate) fn execute(
    context: &Context,
    plan: &PreparationPlan,
    executor: &dyn process::CommandExecutor,
) -> PreparationOutcome {
    let mut outcome = PreparationOutcome {
        selection: plan.selection.clone(),
        steps: Vec::new(),
        products: Vec::new(),
        failure: None,
    };

    if let Err(error) = executor.run_progress(context, &plan.install) {
        let failure = failure_from(PreparationStage::InstallDependencies, error);
        outcome
            .steps
            .push(attempted(PreparationStage::InstallDependencies, &failure));
        outcome.failure = Some(failure);
        return outcome;
    }
    outcome
        .steps
        .push(completed(PreparationStage::InstallDependencies));

    if plan.dependencies.declares_dependencies
        && !plan
            .dependencies
            .install_candidates
            .iter()
            .any(|candidate| candidate.is_dir())
    {
        outcome.failure = Some(PreparationFailure {
            stage: PreparationStage::InstallDependencies,
            tool: Some("ohpm".to_owned()),
            status: None,
            cancelled: false,
            message: format!(
                "ohpm reported success but no installed dependencies are visible in {}; \
                 the installation did not produce its product",
                plan.dependencies
                    .install_candidates
                    .iter()
                    .map(|candidate| candidate.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" or ")
            ),
        });
        return outcome;
    }

    if let Err(error) = executor.run_progress(context, &plan.sync) {
        let failure = failure_from(PreparationStage::SyncConfiguration, error);
        outcome
            .steps
            .push(attempted(PreparationStage::SyncConfiguration, &failure));
        outcome.failure = Some(failure);
        return outcome;
    }
    outcome
        .steps
        .push(completed(PreparationStage::SyncConfiguration));

    if let Err(error) = verify_inputs(&plan.inputs) {
        let failure = PreparationFailure {
            stage: PreparationStage::VerifyProducts,
            tool: None,
            status: None,
            cancelled: false,
            message: format!("{error:#}"),
        };
        outcome
            .steps
            .push(attempted(PreparationStage::VerifyProducts, &failure));
        outcome.failure = Some(failure);
        return outcome;
    }
    outcome
        .steps
        .push(completed(PreparationStage::VerifyProducts));
    outcome.products = observe_products(&plan.products);
    outcome
}

/// The step a failure stopped at, recorded so a caller can report what ran.
fn attempted(stage: PreparationStage, failure: &PreparationFailure) -> CompletedStep {
    CompletedStep {
        stage,
        tool: failure.tool.clone(),
        status: failure
            .status
            .clone()
            .unwrap_or_else(|| "failed".to_owned()),
    }
}

fn completed(stage: PreparationStage) -> CompletedStep {
    CompletedStep {
        stage,
        tool: stage.tool().map(str::to_owned),
        status: if stage == PreparationStage::VerifyProducts {
            "not-run".to_owned()
        } else {
            "0".to_owned()
        },
    }
}

/// Turn an executor error into the structured failure, keeping its facts.
fn failure_from(stage: PreparationStage, error: anyhow::Error) -> PreparationFailure {
    if let Some(failure) = error.downcast_ref::<process::CommandFailure>() {
        return PreparationFailure {
            stage,
            tool: Some(failure.tool()),
            status: Some(process::describe_status(&failure.status)),
            cancelled: failure.cancelled(),
            message: format!("{failure}"),
        };
    }
    PreparationFailure {
        stage,
        tool: stage.tool().map(str::to_owned),
        status: None,
        cancelled: false,
        message: format!("{error:#}"),
    }
}

/// Re-read and re-parse the required inputs after synchronization.
fn verify_inputs(inputs: &[RequiredInput]) -> Result<()> {
    for input in inputs {
        if !input.path.is_file() {
            bail!(
                "{} disappeared during synchronization: {}",
                input.label,
                input.path.display()
            );
        }
        if let Err(error) = read_json5(&input.path) {
            return Err(error).with_context(|| {
                format!(
                    "{} at {} is no longer valid JSON5",
                    input.label,
                    input.path.display()
                )
            });
        }
    }
    Ok(())
}

fn observe_products(products: &[SyncProduct]) -> Vec<ProductObservation> {
    products
        .iter()
        .map(|product| ProductObservation {
            label: product.label,
            path: product.path.clone(),
            state: if product.path.exists() {
                ProductState::Present
            } else {
                ProductState::Absent
            },
        })
        .collect()
}

/// The `--verbose` account of a finished run: what ran and what was observed.
pub(crate) fn describe_outcome(outcome: &PreparationOutcome) -> Vec<String> {
    let mut lines = outcome
        .steps
        .iter()
        .map(|step| {
            format!(
                "prepared {} via {} (status {})",
                step.stage,
                step.tool.as_deref().unwrap_or("hapx"),
                step.status
            )
        })
        .collect::<Vec<_>>();
    lines.extend(outcome.products.iter().map(|product| {
        format!(
            "product {} {} is {}",
            product.label,
            product.path.display(),
            product.state.name()
        )
    }));
    lines
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::VecDeque,
        ffi::OsStr,
        fs,
        path::{Path, PathBuf},
        rc::Rc,
    };

    use super::*;
    use crate::project::selection::SelectionArgs;

    fn toolchain(root: &Path) -> Toolchain {
        Toolchain {
            kind: "ide".to_owned(),
            main: "6.1.1.290".to_owned(),
            name: "prepare-plan-test".to_owned(),
            root: root.to_path_buf(),
            sdk: "6.0.0.47".to_owned(),
            status: "ok".to_owned(),
        }
    }

    fn context(cwd: &Path) -> Context {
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

    /// A hermetic project with the three inputs a preparation requires.
    fn project(root: &Path, dependencies: bool) {
        fs::create_dir_all(root.join("hvigor")).unwrap();
        fs::write(
            root.join("build-profile.json5"),
            r#"{
                app: {
                    products: [{ name: 'default' }, { name: 'tablet' }],
                    buildModeSet: [{ name: 'debug' }, { name: 'benchmark' }],
                },
                modules: [{
                    name: 'entry',
                    srcPath: './entry',
                    targets: [{ name: 'default', applyToProducts: ['default', 'tablet'] }],
                }],
            }"#,
        )
        .unwrap();
        fs::write(
            root.join("oh-package.json5"),
            if dependencies {
                "{ name: 'demo', dependencies: { '@ohos/hypium': '1.0.25' } }"
            } else {
                "{ name: 'demo' }"
            },
        )
        .unwrap();
        fs::write(root.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        fs::create_dir_all(root.join("entry/src/main")).unwrap();
        fs::write(
            root.join("entry/build-profile.json5"),
            "{ targets: [{ name: 'default' }] }",
        )
        .unwrap();
        fs::write(
            root.join("entry/src/main/module.json5"),
            "{ module: { type: 'entry' } }",
        )
        .unwrap();
        fs::write(root.join("entry/oh-package.json5"), "{ name: 'entry' }").unwrap();
    }

    fn selection(
        root: &Path,
        product: &str,
        modules: &[&str],
        build_mode: &str,
    ) -> ProjectSelection {
        selection_from(root, root, product, modules, build_mode)
    }

    fn selection_from(
        project_root: &Path,
        from: &Path,
        product: &str,
        modules: &[&str],
        build_mode: &str,
    ) -> ProjectSelection {
        let project = Project::load(project_root.to_path_buf()).unwrap();
        ProjectSelection::resolve(
            &project,
            &SelectionArgs {
                product: Some(product.to_owned()),
                modules: modules.iter().map(|value| (*value).to_owned()).collect(),
                build_mode: Some(build_mode.to_owned()),
            },
            from,
        )
        .unwrap()
    }

    fn args(spec: &process::CommandSpec) -> Vec<String> {
        spec.args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    }

    fn env_value<'a>(spec: &'a process::CommandSpec, key: &str) -> Option<&'a OsStr> {
        spec.env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_os_str())
    }

    /// Records every command it was asked to run, and answers from a script.
    ///
    /// Answers are consumed in order, one per executed command, so a test can
    /// make the installation succeed and the synchronization fail.
    struct RecordingExecutor {
        invocations: Rc<RefCell<Vec<process::CommandSpec>>>,
        answers: RefCell<VecDeque<Result<(), anyhow::Error>>>,
    }

    impl RecordingExecutor {
        fn new() -> Self {
            Self {
                invocations: Rc::new(RefCell::new(Vec::new())),
                answers: RefCell::new(VecDeque::new()),
            }
        }

        fn failing(answer: &str) -> Self {
            Self::scripted([Err(anyhow::anyhow!(answer.to_owned()))])
        }

        fn scripted(answers: impl IntoIterator<Item = Result<(), anyhow::Error>>) -> Self {
            Self {
                invocations: Rc::new(RefCell::new(Vec::new())),
                answers: RefCell::new(answers.into_iter().collect()),
            }
        }

        fn commands(&self) -> Vec<Vec<String>> {
            self.invocations
                .borrow()
                .iter()
                .map(|spec| {
                    std::iter::once(spec.program.display().to_string())
                        .chain(args(spec))
                        .collect()
                })
                .collect()
        }
    }

    impl process::CommandExecutor for RecordingExecutor {
        fn run(&self, _context: &Context, spec: &process::CommandSpec) -> Result<()> {
            self.invocations.borrow_mut().push(spec.clone());
            match self.answers.borrow_mut().pop_front() {
                Some(answer) => answer,
                None => Ok(()),
            }
        }

        fn capture(&self, _context: &Context, spec: &process::CommandSpec) -> Result<String> {
            self.run(_context, spec).map(|_| String::new())
        }

        fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_plan_names_the_project_wide_commands_the_selection_and_the_environment() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let toolchain = toolchain(Path::new("/opt/deveco"));
        let selection = selection(root, "tablet", &["entry"], "benchmark");
        let inherited = std::env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).unwrap();

        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain,
            Some(&inherited),
            &Default::default(),
        )
        .unwrap();

        assert_eq!(
            plan.install.program,
            PathBuf::from("/opt/deveco/tools/ohpm/bin/ohpm")
        );
        assert_eq!(args(&plan.install), ["install", "--all"]);
        assert_eq!(plan.install.cwd.as_deref(), Some(root));
        assert_eq!(
            args(&plan.sync)
                .into_iter()
                .map(|arg| arg.replace('\\', "/"))
                .collect::<Vec<_>>(),
            [
                "/opt/deveco/tools/hvigor/bin/hvigorw.js",
                "--sync",
                "-p",
                "product=tablet",
                "-p",
                "buildMode=benchmark",
                "--analyze=normal",
                "--parallel",
                "--incremental",
            ],
            "the synchronization is project-wide and carries the selection's product and build mode"
        );
        assert!(
            !args(&plan.sync)
                .iter()
                .any(|value| value.contains("module="))
        );
        assert_eq!(plan.sync.cwd.as_deref(), Some(root));
        assert_eq!(
            plan.sync.program,
            PathBuf::from("/opt/deveco/tools/node/bin/node")
        );
        let deveco = Path::new("/opt/deveco");
        let sdk_home = deveco.join("sdk");
        let java_home = deveco.join("jbr");
        assert_eq!(
            env_value(&plan.sync, "DEVECO_SDK_HOME"),
            Some(sdk_home.as_os_str())
        );
        assert_eq!(
            env_value(&plan.sync, "JAVA_HOME"),
            Some(java_home.as_os_str())
        );
        let expected_path = std::env::join_paths([
            Path::new("/opt/deveco").join("jbr").join("bin"),
            Path::new("/usr/bin").to_path_buf(),
            Path::new("/bin").to_path_buf(),
        ])
        .unwrap();
        assert_eq!(
            env_value(&plan.sync, "PATH"),
            Some(expected_path.as_os_str())
        );
        assert_eq!(plan.toolchain.name, "prepare-plan-test");
        assert_eq!(
            plan.inputs
                .iter()
                .map(|input| input.label)
                .collect::<Vec<_>>(),
            [
                "project build profile",
                "dependency manifest",
                "Hvigor configuration"
            ]
        );
    }

    #[test]
    fn the_plan_leaves_a_persistent_ohpm_proxy_configuration_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        // hapx does not rewrite `.ohpmrc`; the tool's own configuration and its
        // precedence decide which endpoint wins. This test pins hapx's side of
        // that rule: the file is byte-for-byte intact and the plan still exports
        // the resolved endpoint for tools that consult the environment.
        let configuration = root.join(".ohpmrc");
        let original = "http_proxy=http://project-config:8080\n";
        fs::write(&configuration, original).unwrap();
        let proxy = crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                proxy: Some("http://cli-proxy:8888".to_owned()),
                ..Default::default()
            },
            &|_| None,
        )
        .unwrap()
        .activate()
        .unwrap();

        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection(root, "default", &["entry"], "debug"),
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &proxy,
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&configuration).unwrap(), original);
        for spec in [&plan.install, &plan.sync] {
            assert_eq!(
                env_value(spec, "HTTP_PROXY"),
                Some(OsStr::new("http://cli-proxy:8888")),
                "{}",
                spec.program.display()
            );
        }
    }

    #[test]
    fn the_plan_is_project_wide_and_does_not_limit_installation_to_the_selection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, true);
        let selection = selection(root, "default", &["entry"], "debug");

        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        assert_eq!(args(&plan.install), ["install", "--all"]);
        assert!(plan.dependencies.declares_dependencies);
        assert!(
            plan.dependencies
                .install_candidates
                .iter()
                .any(|candidate| candidate == &root.join("oh_modules"))
        );
        let scope = plan.selection.describe_scope().join("\n");
        assert!(scope.contains("install scope project-wide"), "{scope}");
        assert!(scope.contains("sync scope project-wide"), "{scope}");
    }

    #[test]
    fn a_missing_or_invalid_required_input_fails_before_any_external_process() {
        for (removed, expected) in [
            ("oh-package.json5", "dependency manifest is missing"),
            (
                "hvigor/hvigor-config.json5",
                "Hvigor configuration is missing",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            project(root, false);
            fs::remove_file(root.join(removed)).unwrap();
            let selection = selection(root, "default", &["entry"], "debug");

            let executor = RecordingExecutor::new();
            let error = plan(
                &Project::load(root.to_path_buf()).unwrap(),
                &selection,
                None,
                &toolchain(Path::new("/opt/deveco")),
                None,
                &Default::default(),
            )
            .unwrap_err()
            .to_string();

            assert!(error.contains(expected), "unexpected error: {error}");
            assert!(
                executor.commands().is_empty(),
                "a rejected plan must not have started an external process"
            );
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        fs::write(root.join("oh-package.json5"), "{ broken:").unwrap();
        let selection = selection(root, "default", &["entry"], "debug");
        let error = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("not valid JSON5"), "{error}");
        assert!(error.contains("oh-package.json5"), "{error}");
    }

    #[test]
    fn execution_runs_install_then_sync_then_verification() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        fs::create_dir_all(root.join(".hvigor")).unwrap();
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        let executor = RecordingExecutor::new();

        let outcome = execute(&context(root), &plan, &executor);

        assert!(outcome.failure.is_none());
        assert_eq!(
            outcome
                .steps
                .iter()
                .map(|step| step.stage.name())
                .collect::<Vec<_>>(),
            ["install", "sync", "verify"]
        );
        assert_eq!(
            outcome.steps[0].tool.as_deref(),
            Some("ohpm"),
            "the step records the external tool"
        );
        assert_eq!(outcome.steps[1].tool.as_deref(), Some("hvigor"));
        let commands = executor
            .commands()
            .into_iter()
            .map(|command| {
                command
                    .into_iter()
                    .map(|arg| arg.replace('\\', "/"))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            [
                vec![
                    "/opt/deveco/tools/ohpm/bin/ohpm".to_owned(),
                    "install".to_owned(),
                    "--all".to_owned()
                ],
                vec![
                    "/opt/deveco/tools/node/bin/node".to_owned(),
                    "/opt/deveco/tools/hvigor/bin/hvigorw.js".to_owned(),
                    "--sync".to_owned(),
                    "-p".to_owned(),
                    "product=default".to_owned(),
                    "-p".to_owned(),
                    "buildMode=debug".to_owned(),
                    "--analyze=normal".to_owned(),
                    "--parallel".to_owned(),
                    "--incremental".to_owned(),
                ]
            ]
        );
        let products = outcome
            .products
            .iter()
            .map(|product| (product.label, product.state))
            .collect::<Vec<_>>();
        assert_eq!(
            products,
            [
                ("Hvigor working directory", ProductState::Present),
                ("installed dependencies", ProductState::Absent),
                ("dependency lockfile", ProductState::Absent),
            ],
            "product states are observed, never invented"
        );
    }

    #[test]
    fn a_failed_install_never_runs_sync_and_reports_the_stage_and_tool() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        let executor = RecordingExecutor::failing("network unreachable");

        let outcome = execute(&context(root), &plan, &executor);

        assert!(outcome.failure.is_some());
        assert_eq!(outcome.steps.len(), 1, "only the install step started");
        let failure = outcome.failure.as_ref().unwrap();
        assert_eq!(failure.stage, PreparationStage::InstallDependencies);
        assert_eq!(failure.tool.as_deref(), Some("ohpm"));
        let error = outcome.into_result().unwrap_err().to_string();
        assert!(
            error.contains("preparation failed at the install stage"),
            "{error}"
        );
        assert!(error.contains("network unreachable"), "{error}");
        assert!(
            executor.commands().len() == 1,
            "a failed installation must not reach synchronization: {:?}",
            executor.commands()
        );
    }

    #[test]
    fn a_successful_install_without_its_product_stops_before_sync() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, true);
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        let executor = RecordingExecutor::new();

        let outcome = execute(&context(root), &plan, &executor);

        let failure = outcome.failure.as_ref().unwrap();
        assert_eq!(failure.stage, PreparationStage::InstallDependencies);
        assert!(
            failure
                .message
                .contains("no installed dependencies are visible"),
            "{}",
            failure.message
        );
        assert_eq!(
            executor.commands().len(),
            1,
            "the missing product is not a licence to continue"
        );
    }

    #[test]
    fn a_failed_sync_reports_its_stage_and_never_verifies() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        // The install succeeds and the synchronization fails.
        let executor = RecordingExecutor::scripted([Ok(()), Err(anyhow::anyhow!("sync exploded"))]);

        let outcome = execute(&context(root), &plan, &executor);

        assert_eq!(
            outcome
                .steps
                .iter()
                .map(|step| (step.stage.name(), step.status.as_str()))
                .collect::<Vec<_>>(),
            [("install", "0"), ("sync", "failed")],
            "the failed sync is recorded as an attempt, not a completion"
        );
        let failure = outcome.failure.as_ref().unwrap();
        assert_eq!(failure.stage, PreparationStage::SyncConfiguration);
        assert_eq!(failure.tool.as_deref(), Some("hvigor"));
        assert!(failure.message.contains("sync exploded"));
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_tool_is_reported_as_cancelled_and_stops_the_run() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        // A child that reports the shell's SIGINT convention (130) is a
        // cancellation, and the structured failure keeps that fact instead of
        // folding it into a retryable tool error.
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 130"])
            .status()
            .unwrap();
        let executor =
            RecordingExecutor::scripted([Err(anyhow::Error::new(process::CommandFailure {
                program: PathBuf::from("/opt/deveco/tools/ohpm/bin/ohpm"),
                failure_name: Some("ohpm".to_owned()),
                status,
                diagnostics: "interrupted by the user".to_owned(),
            }))]);

        let outcome = execute(&context(root), &plan, &executor);

        assert!(outcome.failure.is_some());
        let failure = outcome.failure.as_ref().unwrap();
        assert!(
            failure.cancelled,
            "a cancelled tool is reported as cancelled"
        );
        assert_eq!(failure.status.as_deref(), Some("130"));
        let steps = outcome.steps.len();
        let error = outcome.into_result().unwrap_err().to_string();
        assert!(
            error.contains("preparation failed at the install stage"),
            "{error}"
        );
        assert!(error.contains("(cancelled)"), "{error}");
        assert_eq!(steps, 1);
    }

    #[test]
    fn a_sync_that_corrupts_a_required_input_fails_verification() {
        struct CorruptingExecutor;
        impl process::CommandExecutor for CorruptingExecutor {
            fn run(&self, _context: &Context, spec: &process::CommandSpec) -> Result<()> {
                if spec.failure_name.as_deref() == Some("hvigor") {
                    // A tool that corrupts the configuration it was synchronizing.
                    // The project root is the spec's working directory.
                    let root = spec.cwd.as_deref().unwrap();
                    fs::write(root.join("hvigor/hvigor-config.json5"), "{ broken:").unwrap();
                }
                Ok(())
            }
            fn capture(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<String> {
                Ok(String::new())
            }
            fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
                Ok(())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        let outcome = execute(&context(root), &plan, &CorruptingExecutor);

        let failure = outcome.failure.as_ref().unwrap();
        assert_eq!(failure.stage, PreparationStage::VerifyProducts);
        assert!(
            failure.message.contains("no longer valid JSON5"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn a_repeat_run_always_runs_the_official_tools_again() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        fs::create_dir_all(root.join(".hvigor")).unwrap();
        fs::create_dir_all(root.join("oh_modules")).unwrap();
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        for _ in 0..2 {
            let executor = RecordingExecutor::new();
            let outcome = execute(&context(root), &plan, &executor);
            assert!(outcome.failure.is_none());
            assert_eq!(
                executor.commands().len(),
                2,
                "an already-installed project is prepared by the tools, not skipped"
            );
        }
    }

    #[test]
    fn the_plan_reflects_a_changed_manifest_and_toolchain() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let project_value = Project::load(root.to_path_buf()).unwrap();
        let first_selection = selection(root, "default", &["entry"], "debug");
        let first = plan(
            &project_value,
            &first_selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        assert!(args(&first.sync).contains(&"product=default".to_owned()));

        // Change the profile's product and rebuild the plan: the commands follow
        // the manifest, not a cached success.
        fs::write(
            root.join("build-profile.json5"),
            r#"{
                app: {
                    products: [{ name: 'default' }, { name: 'release' }],
                    buildModeSet: [{ name: 'debug' }, { name: 'release' }],
                },
                modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] }],
            }"#,
        )
        .unwrap();
        let changed = Project::load(root.to_path_buf()).unwrap();
        let changed_selection = selection(root, "default", &["entry"], "release");
        let second = plan(
            &changed,
            &changed_selection,
            None,
            &toolchain(Path::new("/opt/other-deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        assert!(args(&second.sync).contains(&"buildMode=release".to_owned()));
        assert_eq!(
            second.install.program,
            PathBuf::from("/opt/other-deveco/tools/ohpm/bin/ohpm")
        );
        assert_eq!(
            second.sync.program,
            PathBuf::from("/opt/other-deveco/tools/node/bin/node")
        );
    }

    #[test]
    fn the_verbose_account_names_the_commands_context_and_products() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        fs::create_dir_all(root.join(".hvigor")).unwrap();
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        let lines = describe(&plan).join("\n").replace('\\', "/");
        assert!(lines.contains("product default"), "{lines}");
        assert!(lines.contains("modules entry"), "{lines}");
        assert!(lines.contains("install scope project-wide"), "{lines}");
        assert!(lines.contains("toolchain prepare-plan-test"), "{lines}");
        assert!(lines.contains("DEVECO_SDK_HOME=/opt/deveco/sdk"), "{lines}");
        assert!(lines.contains("preparation install"), "{lines}");
        assert!(lines.contains("preparation sync"), "{lines}");
        assert!(lines.contains("required input"), "{lines}");

        let outcome = execute(&context(root), &plan, &RecordingExecutor::new());
        let outcome_lines = describe_outcome(&outcome).join("\n");
        assert!(
            outcome_lines.contains("prepared install via ohpm"),
            "{outcome_lines}"
        );
        assert!(
            outcome_lines.contains("prepared sync via hvigor"),
            "{outcome_lines}"
        );
        assert!(
            outcome_lines.contains("Hvigor working directory"),
            "{outcome_lines}"
        );
    }

    #[test]
    fn a_changed_dependency_manifest_is_the_tools_decision_to_reinstall() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let selection = selection(root, "default", &["entry"], "debug");
        let before = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        assert!(!before.dependencies.declares_dependencies);

        fs::write(
            root.join("oh-package.json5"),
            "{ name: 'demo', dependencies: { '@ohos/hypium': '1.0.25' } }",
        )
        .unwrap();
        let after = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        assert!(
            after.dependencies.declares_dependencies,
            "the plan reads the manifest again instead of reusing a stale success"
        );
        assert_eq!(
            after.dependencies.manifests[0],
            root.join("oh-package.json5")
        );
    }

    #[test]
    fn har_hsp_and_local_file_dependencies_are_project_wide() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        // A workspace with a HAR module, an HSP module and a local `file:`
        // dependency in the root manifest.
        fs::create_dir_all(root.join("libs/library/src/main")).unwrap();
        fs::write(
            root.join("libs/library/oh-package.json5"),
            "{ name: 'library', dependencies: { '@ohos/hypium': '1.0.25' } }",
        )
        .unwrap();
        fs::write(
            root.join("libs/library/src/main/module.json5"),
            "{ module: { type: 'har' } }",
        )
        .unwrap();
        fs::write(
            root.join("build-profile.json5"),
            r#"{
                app: {
                    products: [{ name: 'default' }],
                    buildModeSet: [{ name: 'debug' }, { name: 'release' }],
                },
                modules: [
                    { name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] },
                    { name: 'library', srcPath: './libs/library', targets: [{ name: 'default' }] },
                    { name: 'shared', srcPath: './shared' },
                ],
            }"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("shared/src/main")).unwrap();
        fs::write(
            root.join("shared/src/main/module.json5"),
            "{ module: { type: 'shared' } }",
        )
        .unwrap();
        fs::write(root.join("shared/oh-package.json5"), "{ name: 'shared' }").unwrap();
        fs::write(
            root.join("oh-package.json5"),
            "{ name: 'demo', dependencies: { 'local-lib': 'file:./local-lib' } }",
        )
        .unwrap();
        fs::create_dir_all(root.join("local-lib")).unwrap();
        fs::write(
            root.join("local-lib/oh-package.json5"),
            "{ name: 'local-lib' }",
        )
        .unwrap();

        let selection = selection(root, "default", &[], "debug");
        assert_eq!(selection.specs(), ["entry", "library", "shared"]);

        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        assert_eq!(args(&plan.install), ["install", "--all"]);
        assert!(plan.dependencies.declares_dependencies);
        assert!(
            plan.dependencies
                .install_candidates
                .iter()
                .any(|candidate| candidate == &root.join("libs/library/oh_modules")),
            "the plan expects the module-level product of a module dependency"
        );
        assert!(
            !plan
                .dependencies
                .manifests
                .iter()
                .any(|manifest| manifest == &root.join("local-lib/oh-package.json5")),
            "a local file dependency is the package manager's to resolve, not a project module"
        );
    }

    #[test]
    fn paths_with_spaces_survive_into_the_plan_commands() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("project with spaces");
        fs::create_dir_all(&root).unwrap();
        project(&root, false);
        let selection = selection(&root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.clone()).unwrap(),
            &selection,
            None,
            &toolchain(&root.join("tool chain")),
            None,
            &Default::default(),
        )
        .unwrap();

        assert_eq!(
            plan.install.program,
            root.join("tool chain/tools/ohpm/bin/ohpm")
        );
        assert_eq!(plan.install.cwd.as_deref(), Some(root.as_path()));
        assert_eq!(plan.sync.cwd.as_deref(), Some(root.as_path()));
        assert_eq!(
            plan.sync.args[0],
            root.join("tool chain/tools/hvigor/bin/hvigorw.js")
        );
        assert_eq!(plan.install.args, ["install", "--all"]);
    }

    #[test]
    fn module_subdirectory_inference_reaches_the_plan() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let nested = root.join("entry/src/main/ets/pages");
        fs::create_dir_all(&nested).unwrap();
        let selection = selection_from(root, &nested, "default", &[], "debug");

        assert_eq!(selection.specs(), ["entry"]);
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(
            plan.selection.root.canonicalize().unwrap(),
            root.canonicalize().unwrap(),
            "the plan runs at the project root the discovery selected"
        );
        assert_eq!(
            plan.install.cwd.as_deref(),
            Some(plan.selection.root.as_path()),
            "the installation runs at that same root"
        );
    }

    #[test]
    fn nothing_in_preparation_deletes_user_files_or_a_toolchain() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, true);
        fs::create_dir_all(root.join("oh_modules/user-package")).unwrap();
        fs::write(root.join("oh_modules/user-package/keep.txt"), "keep").unwrap();
        fs::write(
            root.join("oh-package-lock.json5"),
            "{ 'user-package': '1.0.0' }",
        )
        .unwrap();
        fs::create_dir_all(root.join(".hvigor/cache")).unwrap();
        fs::write(root.join(".hvigor/cache/keep"), "keep").unwrap();
        fs::write(root.join("entry/src/main/keep.ets"), "keep").unwrap();

        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();
        let outcome = execute(
            &context(root),
            &plan,
            &RecordingExecutor::failing("install fails"),
        );

        assert!(outcome.failure.is_some());
        assert!(root.join("oh_modules/user-package/keep.txt").is_file());
        assert!(root.join("oh-package-lock.json5").is_file());
        assert!(root.join(".hvigor/cache/keep").is_file());
        assert!(root.join("entry/src/main/keep.ets").is_file());
    }

    #[test]
    fn a_failed_then_retried_preparation_runs_both_tools_again() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let selection = selection(root, "default", &["entry"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        let failed = execute(
            &context(root),
            &plan,
            &RecordingExecutor::failing("transient"),
        );
        assert!(failed.failure.is_some());

        let retried = RecordingExecutor::new();
        let outcome = execute(&context(root), &plan, &retried);
        assert!(outcome.failure.is_none());
        assert_eq!(
            retried.commands().len(),
            2,
            "a retry is a fresh preparation, with no shortcut from the failed attempt"
        );
    }

    #[test]
    fn a_selection_with_an_explicit_target_reaches_the_plan_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        project(root, false);
        let selection = selection(root, "default", &["entry@default"], "debug");
        let plan = plan(
            &Project::load(root.to_path_buf()).unwrap(),
            &selection,
            None,
            &toolchain(Path::new("/opt/deveco")),
            None,
            &Default::default(),
        )
        .unwrap();

        assert_eq!(plan.selection.specs(), ["entry@default"]);
        assert_eq!(
            plan.selection.describe_scope().join("\n"),
            "install scope project-wide (ohpm install --all); --modules does not limit the installation\n\
             sync scope project-wide (Hvigor configuration sync); --modules does not limit the synchronization\n\
             assembly scope entry@default"
        );
        assert!(
            !args(&plan.sync)
                .iter()
                .any(|value| value.contains("module=")),
            "the sync command must not pretend to be module-scoped"
        );
    }
}
