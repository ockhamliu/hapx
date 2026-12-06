//! `hapx metadata`: the offline project description command.
//!
//! The command is only orchestration: validate the output options, discover the
//! project, build the complete document in [`crate::project::Project::metadata`]
//! and write it once. Usage, discovery, configuration and IO failures are
//! [`UsageError`]s (exit 2); a write failure keeps the existing IO mapping
//! (exit 1). The document is rendered in full before the first byte is written,
//! so a failure never leaves partial JSON on stdout.
//!
//! An **incomplete dependency graph** is not an output failure. The default run
//! writes the complete, parseable document and then returns an error so the
//! process exits 1; `--require-complete` fails before the first byte instead.
//! `--no-deps` emits the phase-1 document (`resolve: null`) and never touches a
//! lock or `oh_modules`.
//!
//! JSON is the default and only format, so there is no `--format-version` and no
//! top-level `version`: `--json` is its explicit alias, `--pretty` switches the
//! compact single-line rendering to an indented one, and `--jq` filters the
//! document through [`crate::output`]'s jq implementation. The command needs no
//! toolchain, SDK, device or network: it reads project manifests, local lock
//! documents and installed `oh_modules` only.

use std::io::Write;

use anyhow::{Context as _, Result, anyhow};
use clap::Args;
use clap_complete::ArgValueCompleter;

use crate::{
    context::Context,
    output::{self, Field, UsageError, field},
    project::Project,
};

/// Declared top-level fields, used by the shared `--jq` diagnostic.
const METADATA_FIELDS: &[Field] = &[
    field(
        "workspace_root",
        "string",
        "canonical absolute project root",
    ),
    field(
        "manifest_path",
        "string",
        "absolute build-profile.json5 the document was projected from",
    ),
    field(
        "selected_modules",
        "array",
        "effective module selection (name and explicit target)",
    ),
    field(
        "application",
        "object|null",
        "public bundle/version fields; null when AppScope/app.json5 is absent",
    ),
    field(
        "products",
        "array",
        "declared products and their SDK declarations",
    ),
    field(
        "modules",
        "array",
        "selected modules, targets and source roots",
    ),
    field(
        "packages",
        "array",
        "local workspace packages with declared dependencies",
    ),
    field(
        "workspace_members",
        "array",
        "package IDs of the local workspace packages",
    ),
    field(
        "resolve",
        "object|null",
        "offline local dependency graph; null only under --no-deps",
    ),
    field(
        "diagnostics",
        "array",
        "non-fatal observations about optional files",
    ),
];

#[derive(Args, Debug, Clone, Default)]
pub struct MetadataArgs {
    /// Modules to describe, as module or module@target
    #[arg(long, num_args = 1.., add = ArgValueCompleter::new(crate::project::selection::complete_modules))]
    pub modules: Vec<String>,
    /// Omit the dependency graph: emit the phase-1 document and do not read
    /// lock files or oh_modules
    #[arg(long, conflicts_with = "require_complete")]
    pub no_deps: bool,
    /// Fail before writing stdout when the dependency graph is incomplete
    #[arg(long)]
    pub require_complete: bool,
    /// Output JSON (the default; accepted as the explicit alias)
    #[arg(long, conflicts_with = "jq")]
    pub json: bool,
    /// Pretty-print the JSON document instead of one compact line
    #[arg(long)]
    pub pretty: bool,
    /// Filter the complete result with a jq expression
    #[arg(
        long,
        value_name = "EXPR",
        conflicts_with = "json",
        value_parser = crate::output::validate_jq_expression
    )]
    pub jq: Option<String>,
}

pub fn handle(args: MetadataArgs, context: &Context) -> Result<()> {
    // Structural options are compiled before discovery, and the shared renderer
    // already formats the whole document before returning it.
    let structured = output::JsonOutput::new(METADATA_FIELDS, true, args.jq.clone(), "metadata")?
        .context("metadata output is structured by definition")?;

    let project =
        Project::discover(&context.cwd).map_err(|error| UsageError(format!("{error:#}")))?;
    let metadata = project
        .metadata(&args.modules, &context.cwd, !args.no_deps)
        .map_err(|error| UsageError(format!("{error:#}")))?;

    // `--require-complete` fails before the first stdout byte. A default run
    // still prints the complete JSON document and only then exits 1, so a
    // script can inspect the same graph that explains the failure.
    let incomplete = metadata
        .resolve
        .as_ref()
        .filter(|resolve| !resolve.complete);
    if let (true, Some(resolve)) = (args.require_complete, incomplete) {
        return Err(anyhow!(
            "--require-complete: {}",
            incomplete_message(resolve)
        ));
    }

    let value = serde_json::to_value(&metadata)?;

    let rendered = if args.jq.is_some() {
        structured.format(&value)?
    } else if args.pretty {
        format!("{}\n", serde_json::to_string_pretty(&value)?)
    } else {
        format!("{}\n", serde_json::to_string(&value)?)
    };

    // Verbose reporting is stderr-only; `quiet` never suppresses the result.
    output::detail(
        context,
        format!("workspace root: {}", metadata.workspace_root),
    );
    if let Some(resolve) = &metadata.resolve {
        output::detail(
            context,
            format!(
                "dependency graph: {} nodes, {} roots, {} issues, complete={}",
                resolve.nodes.len(),
                resolve.roots.len(),
                resolve.issues.len(),
                resolve.complete
            ),
        );
    } else {
        output::detail(
            context,
            "phase-1 metadata: dependency graph omitted by --no-deps",
        );
    }
    if args.json {
        output::detail(
            context,
            "--json is the explicit alias of the default JSON output",
        );
    }

    write_stdout(&rendered)?;
    if let Some(resolve) = incomplete {
        return Err(anyhow!("{}", incomplete_message(resolve)));
    }
    Ok(())
}

/// The one stderr explanation both incomplete paths use. It names the first
/// few issues so a caller can act without parsing the JSON, while the document
/// itself remains complete and jq-filterable.
fn incomplete_message(resolve: &crate::metadata::Resolve) -> String {
    let mut parts = Vec::new();
    for issue in resolve
        .issues
        .iter()
        .filter(|issue| issue.severity == crate::metadata::ResolveIssueSeverity::Error)
        .take(3)
    {
        parts.push(format!("{}: {}", issue.code, issue.message));
    }
    format!(
        "metadata dependency graph is incomplete ({} issue(s){}){}",
        resolve.issues.len(),
        if parts.is_empty() {
            String::new()
        } else {
            format!("; {}", parts.join("; "))
        },
        if resolve.issues.len() > parts.len() {
            "; see resolve.issues for the rest"
        } else {
            ""
        }
    )
}

fn write_stdout(rendered: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(rendered.as_bytes())
        .context("failed to write metadata to stdout")?;
    stdout.flush().context("failed to flush metadata output")
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: crate::cli::Command,
    }

    fn parse(args: &[&str]) -> MetadataArgs {
        let cli = TestCli::try_parse_from(std::iter::once("hapx").chain(args.iter().copied()))
            .expect("arguments are valid");
        match cli.command {
            crate::cli::Command::Metadata(args) => args,
            other => panic!("expected metadata, got {other:?}"),
        }
    }

    #[test]
    fn json_is_the_default_and_json_is_its_explicit_alias() {
        let args = parse(&["metadata"]);
        assert!(!args.json);
        assert!(!args.pretty);
        assert!(args.jq.is_none());
        assert!(args.modules.is_empty());

        let args = parse(&["metadata", "--json", "--pretty", "--no-deps"]);
        assert!(args.json);
        assert!(args.pretty);
        assert!(args.no_deps);
    }

    #[test]
    fn modules_accept_repeats_and_module_at_target() {
        let args = parse(&[
            "metadata",
            "--modules",
            "entry,library",
            "--modules",
            "entry@default",
        ]);
        assert_eq!(args.modules, ["entry,library", "entry@default"]);
    }

    #[test]
    fn jq_and_json_are_mutually_exclusive() {
        let error = TestCli::try_parse_from(["hapx", "metadata", "--json", "--jq", ".modules"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        let error = TestCli::try_parse_from(["hapx", "metadata", "--jq", ".modules", "--json"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn a_bad_jq_expression_is_a_usage_error_before_dispatch() {
        let error =
            TestCli::try_parse_from(["hapx", "metadata", "--jq", ".modules =="]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(error.to_string().contains("invalid --jq expression"));
    }

    #[test]
    fn the_declared_fields_are_the_top_level_contract() {
        let names = METADATA_FIELDS
            .iter()
            .map(|field| field.name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "workspace_root",
                "manifest_path",
                "selected_modules",
                "application",
                "products",
                "modules",
                "packages",
                "workspace_members",
                "resolve",
                "diagnostics",
            ]
        );
    }
}
