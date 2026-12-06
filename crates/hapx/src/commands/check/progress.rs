// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The `hapx check` presentation of [`CheckObserver`] events ( and
//!
//! The checker owns the facts; this module owns what a user sees. It is the only
//! place that formats progress and hands a completed target's diagnostics to the
//! stream, both on stderr/stdout respectively. stdout is written only by the
//! stream (on stdout) and by the command after the run from the unchanged result
//! model, so nothing here can change the deterministic report bytes.
//!
//! # What is shown, and when
//!
//! * **TTY** (`--quiet` absent, stderr a terminal): a live phase line for
//!   `Initializing`, `Loading`, `Planning` and `Finalizing`, and a
//!   `Checking targets N/M` bar once the target total is known. The bar is
//!   driven by the same per-target completions the report folds, so it cannot
//!   pass the total or reach 100% on a cancelled/incomplete run.
//! * **non-TTY `--verbose`**: the same phases as plain `Detail` lines, plus at
//!   most ten progress lines at the 10% boundaries and one final summary. No
//!   carriage return and no ANSI unless colour was explicitly forced.
//! * **`--quiet`**: no observer at all; progress and streaming are suppressed,
//!   while the final report and the failure/exit contract are untouched.
//! * **human output (the default)**: every completed target with diagnostics
//!   prints its batch immediately through the shared [`DiagnosticStream`]. The
//!   command then renders only the diagnostics the stream did not deliver, so
//!   each one appears once. A machine format attaches no stream at all.
//!
//! # Threading
//!
//! The observer is called by the checker's single display coordinator for target
//! events, and by the session thread for the construction/load phases before
//! that coordinator exists. Both are serialized by one mutex; a worker never
//! formats, writes or takes this lock. The live [`Progress`] handle's `Drop`
//! clears the line, so a construction failure, a cancelled run or an early
//! return cannot leave a progress line behind.

use std::sync::{Arc, Mutex};

use arkts_lsp::check::CheckDiagnostic;
use arkts_lsp::check::observer::{
    CheckEvent, CheckObserver, CheckPhase, CheckSummary, TargetOutcome,
};

use super::stream::DiagnosticStream;
use crate::{context::Context, output};

/// The observer the command attaches to a check run, when one is warranted.
///
/// `None` means the unchanged path: no observer, no coordinator thread and no
/// progress/stream writes. That is the default for a non-TTY run without
/// `--verbose` or a human stream, and for every `--quiet` run.
pub(crate) struct ProgressObserver {
    quiet: bool,
    verbose: bool,
    /// Whether a live indicatif line may be drawn (stderr is a terminal).
    dynamic: bool,
    /// The human diagnostic stream, when this run renders human blocks.
    stream: Option<Arc<DiagnosticStream>>,
    state: Mutex<State>,
}

struct State {
    progress: Option<output::Progress>,
    total: Option<usize>,
    /// Targets whose answer was produced (checked + unreadable).
    completed: usize,
    unreadable: usize,
    /// The last 10%-bucket count a verbose progress line reported.
    logged: usize,
}

impl State {
    fn new() -> State {
        State {
            progress: None,
            total: None,
            completed: 0,
            unreadable: 0,
            logged: 0,
        }
    }
}

impl ProgressObserver {
    /// Build the presentation for `context`, or `None` when there is nothing
    /// to present.
    ///
    /// `stream` is the human diagnostic stream the command built for this run
    /// (absent for a machine format or `--quiet`). `--quiet` always wins: it
    /// suppresses progress and streaming, not the report.
    pub(crate) fn new(
        context: &Context,
        stream: Option<Arc<DiagnosticStream>>,
    ) -> Option<ProgressObserver> {
        if context.quiet {
            return None;
        }
        let dynamic = std::io::IsTerminal::is_terminal(&std::io::stderr());
        if !dynamic && !context.verbose && stream.is_none() {
            return None;
        }
        Some(ProgressObserver {
            quiet: context.quiet,
            verbose: context.verbose,
            dynamic,
            stream,
            state: Mutex::new(State::new()),
        })
    }

    /// Print a verbose `Detail` line without letting the live line overwrite
    /// it: the bar is suspended for the write, exactly like the preview.
    fn detail(&self, state: &State, message: impl std::fmt::Display) {
        match state.progress.as_ref() {
            Some(progress) => progress.suspend(|| output::detail_line(message)),
            None => output::detail_line(message),
        }
    }

    /// The live line, created on the first phase if it does not exist yet.
    fn bar<'a>(&self, state: &'a mut State) -> &'a output::Progress {
        if state.progress.is_none() {
            state.progress = Some(output::Progress::phase(self.quiet, "Initializing check"));
        }
        state
            .progress
            .as_ref()
            .expect("a progress line was just set")
    }

    fn on_phase(&self, state: &mut State, phase: CheckPhase) {
        if self.dynamic {
            match phase {
                CheckPhase::Initializing => self.bar(state).set_phase("Initializing check"),
                CheckPhase::Loading => self.bar(state).set_phase("Loading project"),
                CheckPhase::Planning => {
                    let message = match state.total {
                        Some(total) => format!("Planning checks ({total} targets)"),
                        None => "Planning checks".to_owned(),
                    };
                    self.bar(state).set_phase(message);
                }
                CheckPhase::Checking => match state.total {
                    Some(0) => self.bar(state).set_phase("Checking 0 targets"),
                    Some(total) => {
                        let completed = state.completed;
                        self.bar(state).set_progress(
                            output::ProgressStatus::Checking,
                            "targets",
                            completed as u64,
                            total as u64,
                        );
                    }
                    None => self.bar(state).set_phase("Checking"),
                },
                CheckPhase::Finalizing => self.bar(state).set_phase("Finalizing results"),
            }
        }
        if self.verbose {
            let line = match phase {
                CheckPhase::Initializing => "initializing check".to_owned(),
                CheckPhase::Loading => "loading project".to_owned(),
                CheckPhase::Planning => match state.total {
                    Some(total) => format!("planning checks ({total} targets)"),
                    None => "planning checks".to_owned(),
                },
                CheckPhase::Checking => match state.total {
                    Some(total) => format!("checking {total} target(s)"),
                    None => "checking".to_owned(),
                },
                CheckPhase::Finalizing => "finalizing results".to_owned(),
            };
            self.detail(state, line);
        }
    }

    fn on_target(
        &self,
        state: &mut State,
        outcome: TargetOutcome,
        diagnostics: &[CheckDiagnostic],
    ) {
        // `Cancelled` is a target whose pass stopped: it is not a completion
        // and must not advance the count. `Checked`/`Unreadable` are the same
        // two facts the fold counts as finished.
        if matches!(outcome, TargetOutcome::Checked | TargetOutcome::Unreadable) {
            state.completed += 1;
            if matches!(outcome, TargetOutcome::Unreadable) {
                state.unreadable += 1;
            }
        }
        if self.dynamic
            && let Some(total) = state.total
        {
            let completed = state.completed;
            if total == 0 {
                self.bar(state).set_phase("Checking 0 targets");
            } else {
                self.bar(state).set_progress(
                    output::ProgressStatus::Checking,
                    "targets",
                    completed as u64,
                    total as u64,
                );
            }
        }
        if self.verbose {
            self.log_progress(state);
        }
        if let Some(stream) = &self.stream {
            // The batch is rendered and written by the stream; the live bar is
            // suspended for the write so it cannot overwrite a block.
            match state.progress.as_ref() {
                Some(progress) => progress.suspend(|| stream.emit(diagnostics)),
                None => stream.emit(diagnostics),
            }
        }
    }

    /// One bounded verbose progress line per 10% of the target total.
    ///
    /// The bucket is a count, not a clock, so the same run always prints the
    /// same lines. The final 100% line is left to the run summary, which can
    /// say "stopped after ..." instead of implying completion.
    fn log_progress(&self, state: &mut State) {
        let Some(total) = state.total else {
            return;
        };
        if total == 0 || state.completed >= total || state.completed == state.logged {
            return;
        }
        let step = (total / 10).max(1);
        if !state.completed.is_multiple_of(step) {
            return;
        }
        state.logged = state.completed;
        let message = format!(
            "checked {} of {} target(s) ({} unreadable)",
            state.completed, total, state.unreadable
        );
        self.detail(state, message);
    }

    fn on_finished(&self, state: &mut State, summary: CheckSummary) {
        if let Some(progress) = state.progress.take() {
            progress.clear();
        }
        if self.verbose {
            if summary.is_complete() {
                output::detail_line(format_args!(
                    "checked {} of {} target(s) ({} unreadable)",
                    summary.checked, summary.targets, summary.unreadable
                ));
            } else {
                output::detail_line(format_args!(
                    "stopped after {} of {} target(s) ({} unreadable)",
                    summary.finished(),
                    summary.targets,
                    summary.unreadable
                ));
            }
        }
    }
}

impl CheckObserver for ProgressObserver {
    fn event(&self, event: CheckEvent<'_>) {
        let mut state = self.state.lock().expect("check progress state");
        match event {
            CheckEvent::PhaseStarted(phase) => self.on_phase(&mut state, phase),
            CheckEvent::TargetsDiscovered(total) => {
                state.total = Some(total);
                if self.verbose {
                    output::detail_line(format_args!("discovered {total} check target(s)"));
                }
            }
            CheckEvent::TargetFinished {
                outcome,
                diagnostics,
                ..
            } => self.on_target(&mut state, outcome, diagnostics),
            CheckEvent::RunFinished(summary) => self.on_finished(&mut state, summary),
        }
    }
}
