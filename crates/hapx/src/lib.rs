// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! hapx library crate.
//!
//! The binary (`main.rs`) is kept thin; every module lives here so that
//! integration tests can link against the CLI and the multi-project LSP
//! broker. The `lsp` module exposes the broker API used by the in-memory and
//! process-level test suites; `formatting` exposes the range/discovery plan
//! shared by the `fmt` CLI and the formatting rule contract.
//!
//! [`alloc`] is public for the binary's own one-line registration:
//! `main.rs` names [`alloc::CountingAllocator`] as the process's
//! `#[global_allocator]`, which is the only place such a registration may live.

pub mod formatting;
pub mod lsp;

pub mod alloc;

mod assets;
mod cli;
mod code;
mod commands;
mod completion;
mod config_store;
mod context;
mod device;
mod doc;
mod doc_index;
mod fmt;
mod http;
mod interrupt;
mod metadata;
mod ntlm;
mod outline;
mod output;
mod paths;
mod perf;
mod prepare;
mod process;
mod project;
mod project_lock;
mod proxy;
mod settings;
mod signing;
mod skill;
mod storage;
mod templates;
mod toolchain;
mod ui;

use anyhow::Result;
use clap::{CommandFactory, Parser};

use crate::{cli::Cli, context::Context};

/// Destination for `fn main`; exists so the binary stays a one-liner.
///
/// Exit code contract:
/// - `0` — clean success
/// - `1` — the command ran but found a problem (diagnostics, runtime failure)
/// - `2` — usage or discovery error (bad arguments, missing project, unresolvable toolchain)
///
/// Commands that own their own exit-code space (notably `check`) call
/// `std::process::exit` directly and never return here.
pub fn main_entry() {
    clap_complete::CompleteEnv::with_factory(Cli::command).complete();
    if let Err(error) = run() {
        let code = if error.downcast_ref::<output::UsageError>().is_some() {
            output::EXIT_USAGE
        } else {
            output::EXIT_ERROR
        };
        output::error(format_args!("{error:#}"));
        std::process::exit(code);
    }
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    // The capture's default file name and a relative `--perf-output` resolve
    // against the directory the process started in, before `-C` moves it: the
    // report lands where the user typed the command, not where the command
    // happens to run. Resolving it here also means an unusable output path is
    // refused before any work starts.
    let startup_cwd = std::env::current_dir()?;
    let capture = perf::Request::resolve(&cli.global.perf, &startup_cwd)?;
    let context = Context::new(cli.global)?;
    paths::discover()?;
    match capture {
        None => commands::dispatch(cli.command, &context),
        Some(request) => perf::capture(request, || commands::dispatch(cli.command, &context)),
    }
}

mod ohpm;
