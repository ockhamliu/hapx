// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Streaming human diagnostics.
//!
//! `hapx check` prints a completed file's block the moment that file's check
//! finishes, and the final human rendering contains only the diagnostics the
//! stream did not already print. Two facts make that safe:
//!
//! * The stream renders through the shared block formatter
//!   ([`arkts_lsp::check::render`]); it never grows a second template.
//! * A diagnostic is identified by everything that names it — path, start
//!   position, range, severity, rule and message — not by its message text.
//!   A late config diagnostic that repeats a message is a different diagnostic
//!   and is still printed; a duplicated slot row is the same one and is not.
//!
//! The stream owns its sink as a `'static` closure because the checker's
//! observer seam hands the presentation to a coordinator thread. `hapx check`
//! writes the human report to stdout, so that is the stream's sink; `--watch`
//! shares its round output through [`SharedWriter`](super::watch::SharedWriter)
//! instead. A failed write (a closed pipe, a full disk) stops the stream: the
//! diagnostic was not delivered, so it stays eligible for the final rendering
//! and the run keeps its own exit code.

use std::{
    collections::BTreeSet,
    io,
    sync::{Arc, Mutex},
};

use arkts_lsp::check::CheckDiagnostic;
use arkts_lsp::check::observer::{CheckEvent, CheckObserver};
use arkts_lsp::check::render::{DiagnosticBlock, RenderOptions, render_blocks, severity_name};

use super::report::Diagnostic;
use crate::output;

/// Where a rendered block batch is written. The sink returns the write error
/// so the stream can stop instead of repeating a failing write.
pub(crate) type DiagnosticSink = Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>;

/// The identity of one diagnostic, used to decide whether the final rendering
/// still owes it to the user.
///
/// Every field comes from both fact owners ([`CheckDiagnostic`] and the
/// command's [`Diagnostic`]) without interpretation: the rule spelling is the
/// same string both sides carry, and `span` is the validated byte range when
/// one exists.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DiagnosticKey {
    path: String,
    line: u32,
    column: u32,
    offset: u32,
    severity: String,
    rule: String,
    message: String,
    span: Option<(u32, u32)>,
}

impl DiagnosticKey {
    fn from_check(diagnostic: &CheckDiagnostic) -> DiagnosticKey {
        DiagnosticKey {
            path: diagnostic.path.clone(),
            line: diagnostic.line,
            column: diagnostic.column,
            offset: diagnostic.offset,
            severity: severity_name(diagnostic.severity).to_owned(),
            rule: diagnostic.code_number().to_string(),
            message: diagnostic.message.clone(),
            span: diagnostic
                .span
                .map(|span| (span.start.offset, span.end.offset)),
        }
    }

    fn from_diagnostic(diagnostic: &Diagnostic) -> DiagnosticKey {
        DiagnosticKey {
            path: diagnostic.path.clone(),
            line: diagnostic.line,
            column: diagnostic.column,
            offset: diagnostic.offset,
            severity: diagnostic.severity.to_owned(),
            rule: diagnostic.rule.clone(),
            message: diagnostic.message.clone(),
            span: diagnostic
                .span
                .map(|span| (span.start.offset, span.end.offset)),
        }
    }
}

#[derive(Default)]
struct StreamState {
    /// Diagnostics already written and flushed.
    printed: BTreeSet<DiagnosticKey>,
    /// The sink failed once; stop writing rather than repeat the failure.
    failed: bool,
}

/// The presentation that writes per-file blocks as the check completes.
pub(crate) struct DiagnosticStream {
    sink: DiagnosticSink,
    color: bool,
    state: Mutex<StreamState>,
}

impl DiagnosticStream {
    pub(crate) fn new(sink: DiagnosticSink, color: bool) -> Arc<DiagnosticStream> {
        Arc::new(DiagnosticStream {
            sink,
            color,
            state: Mutex::new(StreamState::default()),
        })
    }

    /// The one-shot command's stream: the human report's stdout.
    pub(crate) fn stdout(color: bool) -> Arc<DiagnosticStream> {
        DiagnosticStream::new(Arc::new(output::write_stdout), color)
    }

    /// Render one completed target's batch, once per distinct diagnostic.
    ///
    /// The batch is ordered with the final report's per-file key (offset,
    /// code, message), so a file's streamed blocks and its blocks in the final
    /// rendering agree. Files themselves appear in completion order.
    pub(crate) fn emit(&self, diagnostics: &[CheckDiagnostic]) {
        if diagnostics.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("diagnostic stream state");
        if state.failed {
            return;
        }
        let mut ordered: Vec<&CheckDiagnostic> = diagnostics.iter().collect();
        ordered.sort_by(|left, right| {
            (left.offset, left.code, &left.message).cmp(&(right.offset, right.code, &right.message))
        });
        let mut fresh = Vec::new();
        let mut seen = BTreeSet::new();
        for diagnostic in ordered {
            let key = DiagnosticKey::from_check(diagnostic);
            if state.printed.contains(&key) || !seen.insert(key.clone()) {
                continue;
            }
            fresh.push((diagnostic, key));
        }
        if fresh.is_empty() {
            return;
        }
        let options = RenderOptions {
            color: self.color,
            ..RenderOptions::default()
        };
        // One blank line separates this file's first block from the previous
        // batch; nothing trails the run, so the last streamed block has the
        // same shape the final rendering would have given it.
        let mut text = if state.printed.is_empty() {
            String::new()
        } else {
            "\n".to_owned()
        };
        text.push_str(&render_blocks(
            fresh
                .iter()
                .map(|(diagnostic, _)| DiagnosticBlock::from_check(diagnostic)),
            &options,
        ));
        match (self.sink)(&text) {
            Ok(()) => {
                for (_, key) in fresh {
                    state.printed.insert(key);
                }
            }
            Err(_) => state.failed = true,
        }
    }

    /// Whether the stream already delivered this final diagnostic.
    pub(crate) fn printed(&self, diagnostic: &Diagnostic) -> bool {
        let state = self.state.lock().expect("diagnostic stream state");
        state
            .printed
            .contains(&DiagnosticKey::from_diagnostic(diagnostic))
    }

    /// Whether anything was written, so a following rendering can separate
    /// itself from the streamed blocks with one blank line.
    pub(crate) fn printed_any(&self) -> bool {
        !self
            .state
            .lock()
            .expect("diagnostic stream state")
            .printed
            .is_empty()
    }
}

/// The observer `--watch` attaches for one round: it forwards each completed
/// target's batch to the round's stream and ignores every other event.
pub(crate) struct StreamingObserver {
    stream: Arc<DiagnosticStream>,
}

impl StreamingObserver {
    pub(crate) fn new(stream: Arc<DiagnosticStream>) -> Self {
        StreamingObserver { stream }
    }
}

impl CheckObserver for StreamingObserver {
    fn event(&self, event: CheckEvent<'_>) {
        if let CheckEvent::TargetFinished { diagnostics, .. } = event {
            self.stream.emit(diagnostics);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arkts_lsp::analysis::diagnostics::{DiagnosticCode, Severity};
    use arkts_lsp::check::excerpt::{DiagnosticSpan, SourceExcerpt, SourcePosition};
    use arkts_lsp::text::LineIndex;

    use super::*;
    use crate::commands::check::report::Diagnostic;

    fn sample(path: &str, offset: u32, message: &str) -> CheckDiagnostic {
        CheckDiagnostic {
            path: path.to_owned(),
            line: 1,
            column: offset + 1,
            offset,
            severity: Severity::Error,
            code: DiagnosticCode::SyntaxExpressionExpected,
            message: message.to_owned(),
            span: None,
            excerpt: None,
        }
    }

    fn buffered() -> (Arc<DiagnosticStream>, Arc<Mutex<String>>) {
        let buffer = Arc::new(Mutex::new(String::new()));
        let sink = {
            let buffer = buffer.clone();
            Arc::new(move |text: &str| {
                buffer.lock().unwrap().push_str(text);
                Ok(())
            })
        };
        (DiagnosticStream::new(sink, false), buffer)
    }

    fn command_diagnostic(offset: u32, message: &str) -> Diagnostic {
        Diagnostic {
            path: "entry/a.ets".to_owned(),
            line: 1,
            column: offset + 1,
            offset,
            severity: "error",
            code: Some(1109),
            rule: "1109".to_owned(),
            message: message.to_owned(),
            source: "arkts",
            span: None,
            excerpt: None,
        }
    }

    #[test]
    fn a_target_batch_renders_one_block_per_finding_in_offset_order() {
        let (stream, buffer) = buffered();
        stream.emit(&[
            sample("entry/a.ets", 10, "second"),
            sample("entry/a.ets", 2, "first"),
        ]);
        let text = buffer.lock().unwrap().clone();
        assert_eq!(text.matches("error[1109]").count(), 2, "{text}");
        assert!(
            text.find("first").unwrap() < text.find("second").unwrap(),
            "offset order: {text}"
        );
        assert!(
            !text.ends_with("\n\n"),
            "the batch has no trailing blank line: {text:?}"
        );
    }

    #[test]
    fn the_same_diagnostic_is_never_streamed_twice() {
        let (stream, buffer) = buffered();
        stream.emit(&[sample("entry/a.ets", 10, "once")]);
        stream.emit(&[sample("entry/a.ets", 10, "once")]);
        assert_eq!(
            buffer.lock().unwrap().matches("error[1109]").count(),
            1,
            "{}",
            buffer.lock().unwrap()
        );
    }

    #[test]
    fn an_empty_batch_writes_nothing_and_a_clean_target_has_no_line() {
        let (stream, buffer) = buffered();
        stream.emit(&[]);
        assert!(buffer.lock().unwrap().is_empty());
    }

    #[test]
    fn an_identical_row_in_one_batch_is_collapsed() {
        let (stream, buffer) = buffered();
        stream.emit(&[
            sample("entry/a.ets", 10, "same"),
            sample("entry/a.ets", 10, "same"),
        ]);
        assert_eq!(buffer.lock().unwrap().matches("error[1109]").count(), 1);
    }

    #[test]
    fn a_late_diagnostic_is_not_considered_printed_by_a_shared_message() {
        let (stream, _) = buffered();
        stream.emit(&[sample("entry/a.ets", 10, "same message")]);
        let mut late = command_diagnostic(10, "same message");
        assert!(
            stream.printed(&late),
            "the same facts in the final model are the same diagnostic"
        );
        late.rule = "config.missing-file".to_owned();
        assert!(
            !stream.printed(&late),
            "a different rule at the same position is a different diagnostic"
        );
        late.rule = "1109".to_owned();
        late.offset = 11;
        late.column = 12;
        assert!(
            !stream.printed(&late),
            "a different start position is a different diagnostic"
        );
    }

    #[test]
    fn a_failed_write_stops_the_stream_without_claiming_delivery() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let sink = {
            let attempts = attempts.clone();
            Arc::new(move |_: &str| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            })
        };
        let stream = DiagnosticStream::new(sink, false);
        stream.emit(&[sample("entry/a.ets", 10, "boom")]);
        stream.emit(&[sample("entry/b.ets", 10, "boom")]);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "the stream does not repeat a failing write"
        );
        assert!(
            !stream.printed(&command_diagnostic(10, "boom")),
            "an undelivered block is still owed by the final rendering"
        );
    }

    #[test]
    fn a_unicode_path_and_message_render_through_the_shared_block() {
        let source = "const 值 = 1;\n";
        let index = LineIndex::new(source);
        // `const ` is six UTF-16 units, so the CJK character starts at column 7.
        let span = DiagnosticSpan {
            start: SourcePosition {
                offset: 6,
                line: 1,
                column: 7,
            },
            end: SourcePosition {
                offset: 9,
                line: 1,
                column: 8,
            },
        };
        let excerpt = SourceExcerpt::build("entry/测试.ets", source, &index, [span]).unwrap();
        let diagnostic = CheckDiagnostic {
            path: "entry/测试.ets".to_owned(),
            line: 1,
            column: 7,
            offset: 6,
            severity: Severity::Error,
            code: DiagnosticCode::SyntaxExpressionExpected,
            message: "意外的符号".to_owned(),
            span: Some(span),
            excerpt: Some(Arc::new(excerpt)),
        };
        let (stream, buffer) = buffered();
        stream.emit(&[diagnostic]);
        let text = buffer.lock().unwrap().clone();
        assert!(text.contains("entry/测试.ets:1:7"), "{text}");
        assert!(text.contains("1 | const 值 = 1;"), "{text}");
        assert!(text.contains('^'), "{text}");
    }

    #[test]
    fn a_long_message_stays_on_one_title_line_and_is_never_truncated() {
        let (stream, buffer) = buffered();
        let message = "x".repeat(400);
        stream.emit(&[sample("entry/a.ets", 1, &message)]);
        let text = buffer.lock().unwrap().clone();
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("error[1109]"))
                .count(),
            1,
            "the title is one line: {text}"
        );
        assert!(
            text.contains(&format!("error[1109]: {message}")),
            "the message is not clipped"
        );
    }

    #[test]
    fn the_stream_observer_forwards_only_completed_targets() {
        let (stream, buffer) = buffered();
        let observer = StreamingObserver::new(stream.clone());
        observer.event(CheckEvent::TargetsDiscovered(2));
        observer.event(CheckEvent::TargetFinished {
            path: "entry/a.ets",
            outcome: arkts_lsp::check::observer::TargetOutcome::Checked,
            diagnostics: &[sample("entry/a.ets", 1, "found")],
        });
        observer.event(CheckEvent::RunFinished(
            arkts_lsp::check::observer::CheckSummary {
                targets: 1,
                checked: 1,
                unreadable: 0,
                cancelled: false,
                internal_failure: false,
            },
        ));
        assert_eq!(buffer.lock().unwrap().matches("error[1109]").count(), 1);
    }
}
