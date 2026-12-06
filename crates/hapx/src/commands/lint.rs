// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx lint`: run the external Code Linter and render its report.
//!
//! This module owns discovery, the command plan and execution. The report
//! normalization and the human block rendering live in [`report`], and the
//! block template itself is the shared checker renderer
//! (`arkts_lsp::check::render`), so `lint` and `check` cannot drift into two
//! ANSI/gutter implementations.
//!
//! # Streams
//!
//! Human findings are written to **stderr** (the historical contract), so the
//! shared block's colour is resolved from stderr and a redirected stdout keeps
//! its meaning: it carries only a requested `--json`/`--jq` document, which is
//! the linter's report unchanged and never contains ANSI. `--output-path`
//! writes the raw report to a file and prints nothing.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use clap::Args;
use clap_complete::ArgValueCompleter;

use crate::project::selection::complete_products;
use crate::{
    cli::JsonArgs,
    context::Context,
    output,
    process::{self, CommandExecutor, CommandSpec},
    project::Project,
};

mod report;

pub fn handle(args: LintArgs, context: &Context) -> Result<()> {
    let tc = context.toolchain()?;
    let project = Project::discover(&context.cwd)?;
    let plan = lint_plan(args, &tc.root, &tc.node(), &project.root)?;
    if plan.warn_fix {
        output::warning(context, "--fix allows Code Linter to modify project source");
    }
    process::SystemCommandExecutor.run_silently(context, &plan.command)?;
    if plan.report.is_file() && plan.print_report {
        render_lint_report(
            &plan.report,
            plan.json,
            plan.limit,
            &plan.root,
            output::stderr_colors(),
        )?;
    }
    Ok(())
}

#[derive(Debug)]
struct LintPlan {
    command: CommandSpec,
    report: PathBuf,
    /// The project root the linter ran in; report-relative paths resolve
    /// against it.
    root: PathBuf,
    print_report: bool,
    json: JsonArgs,
    limit: usize,
    warn_fix: bool,
}

fn lint_plan(
    args: LintArgs,
    toolchain_root: &Path,
    node: &Path,
    project_root: &Path,
) -> Result<LintPlan> {
    let target = args.path.unwrap_or_else(|| project_root.to_owned());
    let config = args
        .config_path
        .unwrap_or_else(|| project_root.join("code-linter.json5"));
    if !config.is_file() {
        bail!("lint configuration does not exist: {}", config.display());
    }
    let entry = [
        toolchain_root.join("plugins/codelinter/run/index.js"),
        toolchain_root.join("plugins/codelinter/index.js"),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .context("code linter entry not found in the selected toolchain")?;
    let print_report = args.output_path.is_none();
    let report = args
        .output_path
        .unwrap_or_else(|| std::env::temp_dir().join("hapx-lint.json"));
    let mut values = vec![
        entry.display().to_string(),
        toolchain_root.join("sdk").display().to_string(),
        "--config".into(),
        config.display().to_string(),
    ];
    if args.fix {
        values.push("--fix".into());
    }
    if args.incremental {
        values.push("--incremental".into());
    }
    values.extend([
        "--product".into(),
        args.product,
        "--format".into(),
        "json".into(),
        "--output".into(),
        report.display().to_string(),
        target.display().to_string(),
    ]);
    Ok(LintPlan {
        command: CommandSpec::new(node).args(values).cwd(project_root),
        report,
        root: project_root.to_owned(),
        print_report,
        json: args.json,
        limit: args.limit,
        warn_fix: args.fix,
    })
}

/// Stable subset of Code Linter report fields surfaced in jq error hints.
/// Reports may carry additional keys; they stay reachable through
/// full output and `--jq` as part of the declared array shape.
const LINT_FIELDS: &[output::Field] = &[
    output::field("file", "string", "Offending file"),
    output::field("line", "number", "Offending line"),
    output::field("column", "number", "Offending column"),
    output::field("ruleName", "string", "Triggered rule"),
    output::field("message", "string", "Rule message"),
];

fn render_lint_report(
    path: &std::path::Path,
    json: JsonArgs,
    limit: usize,
    root: &Path,
    color: bool,
) -> Result<()> {
    let text = fs::read_to_string(path)?;
    let structured = output::JsonOutput::new(LINT_FIELDS, json.json, json.jq, "lint")?;
    let machine_readable = structured.is_some();
    let report = report::format_lint_report(&text, structured, limit, root, color)?;
    if machine_readable {
        output::result(report);
    } else {
        output::stderr(report);
    }
    Ok(())
}

#[derive(Args, Debug)]
pub struct LintArgs {
    /// File or directory to lint; defaults to the project root
    #[arg(value_hint = clap::ValueHint::AnyPath)]
    pub path: Option<PathBuf>,
    /// Apply automatic fixes
    #[arg(long)]
    pub fix: bool,
    /// Check only changed files when supported by Code Linter
    #[arg(long)]
    pub incremental: bool,
    /// Path to the linter configuration
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    pub config_path: Option<PathBuf>,
    /// Product defined in build-profile.json5
    #[arg(long, default_value = "default", add = ArgValueCompleter::new(complete_products))]
    pub product: String,
    #[command(flatten)]
    pub json: JsonArgs,
    /// Write the raw JSON report to this path instead of printing it
    #[arg(
        long,
        value_hint = clap::ValueHint::AnyPath,
        conflicts_with_all = ["json", "jq"]
    )]
    pub output_path: Option<PathBuf>,
    /// Maximum number of findings to print
    #[arg(long, default_value_t = 100)]
    pub limit: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lint_args() -> LintArgs {
        LintArgs {
            path: None,
            fix: false,
            incremental: false,
            config_path: None,
            product: "default".to_owned(),
            json: JsonArgs::default(),
            output_path: None,
            limit: 100,
        }
    }

    fn lint_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let toolchain = directory.path().join("toolchain");
        fs::create_dir_all(toolchain.join("plugins/codelinter/run")).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("code-linter.json5"), "{}").unwrap();
        fs::write(
            toolchain.join("plugins/codelinter/run/index.js"),
            "// fixture",
        )
        .unwrap();
        (directory, project, toolchain)
    }

    #[test]
    fn default_lint_plan_uses_project_config_target_and_temporary_report() {
        let (_directory, project, toolchain) = lint_fixture();
        let node = toolchain.join("node");

        let plan = lint_plan(lint_args(), &toolchain, &node, &project).unwrap();

        assert_eq!(plan.command.program, node);
        assert_eq!(plan.command.cwd.as_deref(), Some(project.as_path()));
        assert_eq!(plan.root, project);
        assert_eq!(
            plan.command.args[0],
            toolchain.join("plugins/codelinter/run/index.js")
        );
        assert!(plan.command.args.contains(&"--config".into()));
        assert!(
            plan.command
                .args
                .contains(&project.join("code-linter.json5").into_os_string())
        );
        assert_eq!(
            plan.command.args.last(),
            Some(&project.clone().into_os_string())
        );
        assert_eq!(
            plan.report.file_name().and_then(|name| name.to_str()),
            Some("hapx-lint.json")
        );
        assert!(plan.print_report);
        assert!(!plan.warn_fix);
    }

    #[test]
    fn configured_lint_plan_preserves_all_optional_arguments() {
        let (directory, project, toolchain) = lint_fixture();
        let target = project.join("entry/src");
        let config = project.join("strict.json5");
        let report = directory.path().join("reports/lint.json");
        fs::write(&config, "{}").unwrap();
        let mut args = lint_args();
        args.path = Some(target.clone());
        args.fix = true;
        args.incremental = true;
        args.config_path = Some(config.clone());
        args.product = "release".to_owned();
        args.json = JsonArgs {
            json: true,
            jq: None,
        };
        args.output_path = Some(report.clone());
        args.limit = 7;

        let plan = lint_plan(args, &toolchain, &toolchain.join("node"), &project).unwrap();
        let arguments = plan
            .command
            .args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(
            arguments
                .windows(2)
                .any(|values| values == ["--config", config.to_string_lossy().as_ref()])
        );
        assert!(arguments.contains(&"--fix".to_owned()));
        assert!(arguments.contains(&"--incremental".to_owned()));
        assert!(
            arguments
                .windows(2)
                .any(|values| values == ["--product", "release"])
        );
        assert!(
            arguments
                .windows(2)
                .any(|values| values == ["--format", "json"])
        );
        assert_eq!(
            arguments.last(),
            Some(&target.to_string_lossy().into_owned())
        );
        assert_eq!(plan.report, report);
        assert!(!plan.print_report);
        assert!(plan.warn_fix);
        assert_eq!(plan.limit, 7);
    }

    #[test]
    fn lint_plan_falls_back_to_legacy_entry_location() {
        let (_directory, project, toolchain) = lint_fixture();
        fs::remove_file(toolchain.join("plugins/codelinter/run/index.js")).unwrap();
        let legacy = toolchain.join("plugins/codelinter/index.js");
        fs::write(&legacy, "// fixture").unwrap();

        let plan = lint_plan(lint_args(), &toolchain, &toolchain.join("node"), &project).unwrap();

        assert_eq!(plan.command.args[0], legacy.into_os_string());
    }

    #[test]
    fn lint_plan_reports_missing_configuration_and_entry() {
        let (_directory, project, toolchain) = lint_fixture();
        fs::remove_file(project.join("code-linter.json5")).unwrap();
        assert!(
            lint_plan(lint_args(), &toolchain, &toolchain.join("node"), &project)
                .unwrap_err()
                .to_string()
                .contains("lint configuration does not exist")
        );

        fs::write(project.join("code-linter.json5"), "{}").unwrap();
        fs::remove_file(toolchain.join("plugins/codelinter/run/index.js")).unwrap();
        assert!(
            lint_plan(lint_args(), &toolchain, &toolchain.join("node"), &project)
                .unwrap_err()
                .to_string()
                .contains("code linter entry not found")
        );
    }

    #[test]
    fn render_lint_report_reads_the_requested_file() {
        let directory = tempfile::tempdir().unwrap();
        let report = directory.path().join("lint.json");
        fs::write(&report, "[]").unwrap();
        let root = directory.path();

        let structured = JsonArgs {
            json: true,
            jq: None,
        };
        render_lint_report(&report, structured, 10, root, false).unwrap();
        assert!(
            render_lint_report(
                &directory.path().join("missing"),
                JsonArgs {
                    json: true,
                    jq: None,
                },
                10,
                root,
                false,
            )
            .is_err()
        );
    }
}
