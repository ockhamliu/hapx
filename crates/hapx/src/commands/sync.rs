// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx sync`: prepare a project without building it.
//!
//! The handler is thin by design: discover the project, resolve the toolchain,
//! resolve the shared engineering selection, build the immutable
//! [`PreparationPlan`](crate::prepare::PreparationPlan), run it and report.
//! Nothing here copies the `ohpm`/Hvigor commands, calls `hapx build` as a
//! subprocess or runs `assemble` — the pipeline belongs to [`crate::prepare`],
//! which `hapx build` consumes before its own assembly.
//!
//! Success means the dependencies are installed and Hvigor synchronized the
//! build configuration. It does **not** mean the project compiles, and no
//! message here claims it does: `sync` never assembles, packages or signs.
//! The command writes the tools' own artifacts (and may use the network, run
//! package scripts and update the lockfile, all of which the help text says);
//! it does not delete `oh_modules`, lockfiles, caches, sources, configuration or
//! an external toolchain.

use anyhow::Result;

use crate::{
    context::Context,
    output::{self, Status},
    prepare::{self, DependencyArgs},
    process,
    project::{
        Project,
        selection::{ProjectSelection, SelectionArgs},
    },
    toolchain::Toolchain,
};

pub(crate) fn handle(args: SyncArgs, context: &Context) -> Result<()> {
    let project = Project::discover(&context.cwd)?;
    let toolchain = context.toolchain()?;
    sync_project(
        &project,
        &toolchain,
        &args.selection,
        &args.dependency,
        context,
    )
}

/// The shared engineering selection and dependency preparation, plus the
/// global options every hapx command already accepts.
///
/// Both groups are flattened from their owning modules so `sync` cannot drift
/// from `build` on defaults, accepted spellings, completion or validation.
#[derive(clap::Args, Debug, Clone)]
#[command(mut_arg("modules", |arg| arg
    .help("Modules to select while synchronizing, as module or module@target; installation and synchronization stay project-wide")
    .long_help("Modules to select while synchronizing, as module or module@target. Repeated flags and comma-separated lists are accepted; at the project root the implicit selection is the product's effective module set, and inside a module that module is selected. `ohpm install --all` and Hvigor's `--sync` remain project-wide: this selection narrows only what a later compilation prepares and builds.")))]
pub(crate) struct SyncArgs {
    #[command(flatten)]
    pub selection: SelectionArgs,
    #[command(flatten)]
    pub dependency: DependencyArgs,
}

/// Discovery (`project`, `toolchain`) plus this command's selection, plan,
/// execution and report.
pub(crate) fn sync_project(
    project: &Project,
    toolchain: &Toolchain,
    args: &SelectionArgs,
    dependency: &DependencyArgs,
    context: &Context,
) -> Result<()> {
    let selection = ProjectSelection::resolve(project, args, &context.cwd)?;
    let registry = dependency.resolve(&selection.root)?;
    let plan = prepare::plan(
        project,
        &selection,
        registry.as_deref(),
        toolchain,
        std::env::var_os("PATH").as_deref(),
        &context.proxy,
    )?;
    if context.verbose {
        for line in context.proxy.describe() {
            output::detail(context, line);
        }
        for line in prepare::describe(&plan) {
            output::detail(context, line);
        }
    }
    output::status(context, Status::Syncing, "project");
    let outcome = prepare::execute(context, &plan, &process::SystemCommandExecutor);
    if context.verbose {
        for line in prepare::describe_outcome(&outcome) {
            output::detail(context, line);
        }
    }
    outcome.into_result()?;
    output::status(
        context,
        Status::Synced,
        "dependencies and build configuration (this is not a compilation result)",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn toolchain(root: &std::path::Path) -> Toolchain {
        Toolchain {
            kind: "ide".to_owned(),
            main: "6.1.1.290".to_owned(),
            name: "sync-command-test".to_owned(),
            root: root.to_path_buf(),
            sdk: "6.0.0.47".to_owned(),
            status: "ok".to_owned(),
        }
    }

    fn context(root: &std::path::Path) -> Context {
        Context {
            verbose: false,
            quiet: false,
            requested_toolchain: None,
            cwd: root.to_path_buf(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    fn project(root: &std::path::Path) {
        fs::create_dir_all(root.join("hvigor")).unwrap();
        fs::create_dir_all(root.join("entry/src/main")).unwrap();
        fs::write(
            root.join("build-profile.json5"),
            "{ app: { buildModeSet: [{ name: 'debug' }, { name: 'release' }] }, modules: [{ name: 'entry', targets: [{ name: 'default' }] }] }",
        )
        .unwrap();
        fs::write(root.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        fs::write(root.join("oh-package.json5"), "{ name: 'demo' }").unwrap();
        fs::write(
            root.join("entry/src/main/module.json5"),
            "{ module: { type: 'entry' } }",
        )
        .unwrap();
    }

    fn args(modules: &[&str]) -> SelectionArgs {
        SelectionArgs {
            product: Some("default".to_owned()),
            modules: modules.iter().map(|value| (*value).to_owned()).collect(),
            build_mode: Some("debug".to_owned()),
        }
    }

    /// Records the commands the handler would start.
    struct RecordingExecutor {
        commands: std::rc::Rc<std::cell::RefCell<Vec<process::CommandSpec>>>,
        fail_on: Option<&'static str>,
    }

    impl process::CommandExecutor for RecordingExecutor {
        fn run(&self, _context: &Context, spec: &process::CommandSpec) -> Result<()> {
            self.commands.borrow_mut().push(spec.clone());
            if self.fail_on == spec.failure_name.as_deref() {
                anyhow::bail!("{} failed", spec.failure_name.as_deref().unwrap_or("tool"))
            }
            Ok(())
        }

        fn capture(&self, context: &Context, spec: &process::CommandSpec) -> Result<String> {
            self.run(context, spec).map(|()| String::new())
        }

        fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            Ok(())
        }
    }

    fn executor(fail_on: Option<&'static str>) -> RecordingExecutor {
        RecordingExecutor {
            commands: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            fail_on,
        }
    }

    fn names(executor: &RecordingExecutor) -> Vec<String> {
        executor
            .commands
            .borrow()
            .iter()
            .map(|spec| {
                spec.failure_name
                    .clone()
                    .unwrap_or_else(|| spec.program.display().to_string())
            })
            .collect()
    }

    #[test]
    fn sync_prepares_without_assembling() {
        let directory = tempfile::tempdir().unwrap();
        project(directory.path());
        let project = Project::load(directory.path().to_path_buf()).unwrap();
        let requested = args(&["entry"]);
        let plan = prepare::plan(
            &project,
            &ProjectSelection::resolve(&project, &requested, directory.path()).unwrap(),
            Some("https://registry.example/ohpm/"),
            &toolchain(directory.path()),
            None,
            &Default::default(),
        )
        .unwrap();
        let executor = executor(None);

        let outcome = prepare::execute(&context(directory.path()), &plan, &executor);

        assert!(outcome.failure.is_none());
        assert!(
            executor.commands.borrow()[0]
                .args
                .windows(2)
                .any(|pair| pair == ["--registry", "https://registry.example/ohpm/"])
        );
        assert_eq!(
            names(&executor),
            ["ohpm", "hvigor"],
            "sync runs the installation and the synchronization, and nothing else"
        );
        assert!(
            !executor.commands.borrow().iter().any(|spec| spec
                .args
                .iter()
                .any(|arg| arg.to_string_lossy().starts_with("assemble"))),
            "sync must never assemble or package"
        );
    }

    #[test]
    fn a_failed_sync_reports_the_stage_and_runs_no_second_step() {
        let directory = tempfile::tempdir().unwrap();
        project(directory.path());
        let project = Project::load(directory.path().to_path_buf()).unwrap();
        let plan = prepare::plan(
            &project,
            &ProjectSelection::resolve(&project, &args(&[]), directory.path()).unwrap(),
            None,
            &toolchain(directory.path()),
            None,
            &Default::default(),
        )
        .unwrap();
        let executor = executor(Some("hvigor"));

        let outcome = prepare::execute(&context(directory.path()), &plan, &executor);
        let error = outcome.into_result().unwrap_err().to_string();

        assert!(
            error.contains("preparation failed at the sync stage"),
            "{error}"
        );
        assert_eq!(names(&executor), ["ohpm", "hvigor"]);
    }
}
