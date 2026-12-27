// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The thin `hapx fmt` command layer.
//!
//! This file owns only the clap argument shape and its translation into
//!  [`FormatSelection`]. Range resolution, ignore rules, parsing,
//! formatting and writing live in their owning modules; a command that copied
//! any of them would let `hapx fmt` drift from the plan the LSP will consume.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, ValueHint};
use clap_complete::ArgValueCompleter;

use crate::{
    context::Context,
    fmt::{self, Mode},
    formatting::FormatSelection,
    project::selection::complete_modules,
};

pub(crate) fn handle(args: FmtArgs, context: &Context) -> Result<()> {
    let mode = if args.check || args.list_different {
        Mode::Check {
            list: args.list_different,
        }
    } else {
        Mode::Write
    };
    let selection = FormatSelection {
        project_path: args.project_path,
        modules: args.modules,
        all: args.all,
        paths: args.paths,
        language_mode: context.language_mode,
    };
    fmt::run(&selection, mode, context)
}

/// Format HarmonyOS source and configuration in one project.
#[derive(Args, Debug, Clone)]
pub(crate) struct FmtArgs {
    /// Files or directories to format, relative to the effective working directory.
    ///
    /// A directory selects every supported file below it. Paths are never a
    /// way around `.gitignore` or the hard-excluded directories.
    #[arg(
        value_name = "PATH",
        value_hint = ValueHint::AnyPath,
        conflicts_with_all = ["modules", "all"]
    )]
    pub paths: Vec<PathBuf>,

    /// The HarmonyOS project root; defaults to upward discovery from the effective cwd.
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub project_path: Option<PathBuf>,

    /// Modules to format, by build-profile.json5 name; repeatable and comma-separated.
    ///
    /// Module targets, products and build modes do not exist for formatting.
    #[arg(
        long,
        value_name = "NAME",
        value_delimiter = ',',
        add = ArgValueCompleter::new(complete_modules),
        conflicts_with = "all"
    )]
    pub modules: Vec<String>,

    /// Format the whole project, not only its modules and root configuration.
    #[arg(long, conflicts_with = "modules")]
    pub all: bool,

    /// Report files that would change instead of writing them; exits 1 when any differ.
    #[arg(long)]
    pub check: bool,

    /// Print the project-relative paths that differ; implies --check and never writes.
    #[arg(long)]
    pub list_different: bool,
}
