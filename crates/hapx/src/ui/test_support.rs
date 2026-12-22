//! Shared recording executor for the UI domain tests.
//!
//! The production seam is `process::CommandExecutor`; these tests only observe
//! which channel each plan step used and which injected result the caller sees,
//! so no device, SDK or shell is involved.

use std::{cell::RefCell, collections::VecDeque, path::PathBuf};

use anyhow::Result;

use crate::{context::Context, process};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Invocation {
    Capture(process::CommandSpec),
    Silent(process::CommandSpec),
}

#[derive(Default)]
pub(crate) struct RecordingExecutor {
    pub(crate) invocations: RefCell<Vec<Invocation>>,
    results: RefCell<VecDeque<Result<String>>>,
}

impl RecordingExecutor {
    pub(crate) fn with_results(results: impl IntoIterator<Item = Result<String>>) -> Self {
        Self {
            invocations: RefCell::default(),
            results: RefCell::new(results.into_iter().collect()),
        }
    }

    fn result(&self) -> Result<String> {
        self.results
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Ok(String::new()))
    }
}

impl process::CommandExecutor for RecordingExecutor {
    fn run(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
        unreachable!("UI plans never inherit a step's output")
    }

    fn capture(&self, _context: &Context, spec: &process::CommandSpec) -> Result<String> {
        self.invocations
            .borrow_mut()
            .push(Invocation::Capture(spec.clone()));
        self.result()
    }

    fn run_silently(&self, _context: &Context, spec: &process::CommandSpec) -> Result<()> {
        self.invocations
            .borrow_mut()
            .push(Invocation::Silent(spec.clone()));
        self.result().map(|_| ())
    }

    fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
        unreachable!("UI operations never replace the current process")
    }
}

pub(crate) fn context() -> Context {
    Context {
        verbose: false,
        quiet: true,
        requested_toolchain: None,
        cwd: PathBuf::from("/project"),
        proxy: Default::default(),
        http: Default::default(),
        language_mode: None,
    }
}
