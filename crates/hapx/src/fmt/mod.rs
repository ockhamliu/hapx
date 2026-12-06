// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx fmt`: format a HarmonyOS project's source and configuration.
//!
//! The command is split at the same boundaries the rest of hapx uses:
//!
//! * the CLI argument shape lives in `commands::fmt` and is only translated
//!   into [`FormatSelection`];
//! * [`FormatPlan`] discovery (range, ignore rules, sorting) stays entirely in
//!   `formatting`; this module never re-discovers a project or a module;
//! * [`execute`] reads and formats every document through the verified
//!   source/config/XML backends and validates all candidates before the first
//!   write;
//! * [`io`] owns the single-file atomic replacement: stale detection, same-
//!   directory temporary file, permissions, sync and rename;
//! * this module reports the outcome and decides the process result.
//!
//! Exit `0` means clean/success. A check difference or any read/format/write
//! failure returns an error, which `main_entry` maps to exit `1`; no command
//! calls `std::process::exit`. Ctrl-C is a cooperative cancellation observed by
//! discovery, every format task and every write.

mod execute;
mod io;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use anyhow::{Result, bail};

use crate::{
    context::Context,
    formatting::{self, FormatPlan, FormatSelection, PlanLimits},
    interrupt,
    output::{self, Status},
};

pub(crate) use self::execute::Mode;

use self::{execute::Outcome, io::SystemFormatIo};

/// Run `hapx fmt` for a translated selection and mode.
pub(crate) fn run(selection: &FormatSelection, mode: Mode, context: &Context) -> Result<()> {
    // Install before discovery so a Ctrl-C during a large walk is observed, and
    // restore on every path because this command owns the process disposition
    // only for the duration of the run.
    interrupt::install();
    let result = run_with(selection, mode, context, &SystemFormatIo);
    interrupt::restore();
    result
}

fn run_with(
    selection: &FormatSelection,
    mode: Mode,
    context: &Context,
    io: &dyn io::FormatIo,
) -> Result<()> {
    if context.verbose && !context.quiet {
        output::detail(context, describe_selection(selection));
    }
    let cancelled = || interrupt::token().is_cancelled();
    let plan = formatting::discover_with_limits(
        selection,
        &context.cwd,
        PlanLimits::default(),
        &cancelled,
    )?;
    if context.verbose && !context.quiet {
        output::detail(
            context,
            format_args!(
                "project root {}; {} supported document(s)",
                plan.project_root().display(),
                plan.documents().len()
            ),
        );
    }
    let outcome = execute::execute(&plan, mode, &cancelled, io).map_err(anyhow::Error::new)?;
    report(&plan, mode, &outcome, context)
}

fn report(plan: &FormatPlan, mode: Mode, outcome: &Outcome, context: &Context) -> Result<()> {
    let changed = outcome
        .changed
        .iter()
        .map(|path| path.as_path())
        .collect::<BTreeSet<_>>();
    if context.verbose && !context.quiet {
        for document in plan.documents() {
            let path = document.relative_path();
            if changed.contains(path) {
                match mode {
                    Mode::Write => {
                        output::detail(context, format_args!("updated {}", path.display()));
                    }
                    Mode::Check { .. } => {
                        output::detail(context, format_args!("would reformat {}", path.display()));
                    }
                }
            } else {
                output::detail(context, format_args!("unchanged {}", path.display()));
            }
        }
    }

    match mode {
        Mode::Write => {
            if outcome.changed.is_empty() {
                output::status(context, Status::Finished, "format (no changes)");
            } else {
                output::status(
                    context,
                    Status::Updated,
                    format_args!("{} file(s)", outcome.changed.len()),
                );
            }
            Ok(())
        }
        Mode::Check { list } => {
            if outcome.changed.is_empty() {
                output::status(context, Status::Finished, "format check");
                return Ok(());
            }
            if list {
                for path in &outcome.changed {
                    output::result_line(path.display());
                }
            }
            let hint = if list {
                String::new()
            } else {
                "; pass --list-different to list them".to_owned()
            };
            bail!(
                "{} file(s) are not formatted{}",
                outcome.changed.len(),
                hint
            )
        }
    }
}

fn describe_selection(selection: &FormatSelection) -> String {
    let mut parts = Vec::new();
    if let Some(project) = &selection.project_path {
        parts.push(format!("project path {}", project.display()));
    }
    if selection.all {
        parts.push("whole project (--all)".to_owned());
    }
    if !selection.modules.is_empty() {
        parts.push(format!("modules {}", selection.modules.join(",")));
    }
    if !selection.paths.is_empty() {
        parts.push(format!(
            "paths {}",
            selection
                .paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if parts.is_empty() {
        parts.push("project root or current module (default)".to_owned());
    }
    format!("selection: {}", parts.join("; "))
}
