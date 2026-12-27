// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Parse, format and validate every planned document before any write.
//!
//! This module is the execution half of `hapx fmt`. It knows the three
//! verified backends, the per-backend corpus defaults and the immutable plan
//! from; it does not know how a range is selected, how an ignore file is
//! matched or how a file is renamed. Formatting runs in parallel because the
//! backends are pure, but the collected result keeps plan order, so reporting
//! and the write sequence are deterministic.
//!
//! A read or format failure anywhere aborts the whole run **before** the first
//! write. Only after every candidate exists does the executor verify and replace
//! each changed file, stopping at the first write failure with the exact
//! written/not-written sets.

use std::{fmt, path::PathBuf};

use hapx_format::{FormatBudget, FormatOptions};
use rayon::prelude::*;

use super::io::{DocumentImage, DocumentSnapshot, FormatIo};
use crate::formatting::{DocumentKind, FormatBackend, FormatDocument, FormatPlan};

/// Whether a run writes or only reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Replace every changed file (the default).
    Write,
    /// Change nothing; `list` also prints the changed project-relative paths.
    Check {
        /// Print changed paths to stdout.
        list: bool,
    },
}

impl Mode {
    fn writes(self) -> bool {
        matches!(self, Self::Write)
    }
}

/// What one execution did, in plan order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// Changed project-relative paths, sorted by the plan's own sort order.
    pub changed: Vec<PathBuf>,
    /// Files actually replaced; always empty in [`Mode::Check`].
    pub written: Vec<PathBuf>,
    /// Number of planned documents, including unchanged ones.
    pub planned: usize,
}

/// One document that differs from its candidate.
struct Prepared {
    relative: PathBuf,
    path: PathBuf,
    text: String,
    snapshot: DocumentSnapshot,
}

/// A read or format failure for one document.
pub(crate) struct Problem {
    relative: PathBuf,
    kind: DocumentKind,
    reason: String,
}

enum PreparedError {
    Cancelled,
    Problem(Problem),
}

/// Why execution did not complete.
pub(crate) enum Error {
    /// The run was cancelled before any write.
    Cancelled,
    /// One or more documents could not be read, parsed or validated.
    Format(Vec<Problem>),
    /// Writing stopped after `written`; `failed` and everything after it were
    /// not written.
    Write {
        written: Vec<PathBuf>,
        failed: PathBuf,
        reason: String,
        not_written: Vec<PathBuf>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => {
                formatter.write_str("formatting was cancelled before any file was written")
            }
            Self::Format(problems) => {
                writeln!(
                    formatter,
                    "cannot format {} file(s); nothing was written:",
                    problems.len()
                )?;
                for problem in problems {
                    writeln!(
                        formatter,
                        "  {} ({}): {}",
                        problem.relative.display(),
                        problem.kind.extension(),
                        problem.reason
                    )?;
                }
                Ok(())
            }
            Self::Write {
                written,
                failed,
                reason,
                not_written,
            } => {
                writeln!(formatter, "failed to write {}: {reason}", failed.display())?;
                write_set(formatter, "wrote", written)?;
                write_set(formatter, "not written", not_written)
            }
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for Error {}

fn write_set(formatter: &mut fmt::Formatter<'_>, label: &str, paths: &[PathBuf]) -> fmt::Result {
    if paths.is_empty() {
        return writeln!(formatter, "{label} no files");
    }
    writeln!(
        formatter,
        "{label} {} file(s): {}",
        paths.len(),
        paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Execute the plan against `io`.
///
/// Formatting is parallel and pure; writes are sequential and stop at the first
/// failure. Cancellation is observed before every read/format task and before
/// every write, so a cancelled run never starts or continues a write after the
/// flag is set.
pub(crate) fn execute(
    plan: &FormatPlan,
    mode: Mode,
    cancelled: &(dyn Fn() -> bool + Sync),
    io: &dyn FormatIo,
) -> Result<Outcome, Error> {
    let results = plan
        .documents()
        .par_iter()
        .map(|document| prepare(document, cancelled, io))
        .collect::<Vec<_>>();

    if cancelled() {
        return Err(Error::Cancelled);
    }
    let mut prepared = Vec::new();
    let mut problems = Vec::new();
    for result in results {
        match result {
            Ok(Some(prepared_document)) => prepared.push(prepared_document),
            Ok(None) => {}
            Err(PreparedError::Cancelled) => return Err(Error::Cancelled),
            Err(PreparedError::Problem(problem)) => problems.push(problem),
        }
    }
    if !problems.is_empty() {
        return Err(Error::Format(problems));
    }

    let changed = prepared
        .iter()
        .map(|document| document.relative.clone())
        .collect::<Vec<_>>();
    let planned = plan.documents().len();
    if !mode.writes() {
        return Ok(Outcome {
            changed,
            written: Vec::new(),
            planned,
        });
    }

    let mut written = Vec::new();
    for (index, document) in prepared.iter().enumerate() {
        if cancelled() {
            return Err(Error::Write {
                written,
                failed: document.relative.clone(),
                reason: "formatting was cancelled".to_owned(),
                not_written: prepared[index..]
                    .iter()
                    .map(|document| document.relative.clone())
                    .collect(),
            });
        }
        match io.replace(&document.path, document.text.as_bytes(), &document.snapshot) {
            Ok(()) => written.push(document.relative.clone()),
            Err(error) => {
                return Err(Error::Write {
                    written,
                    failed: document.relative.clone(),
                    reason: error.to_string(),
                    not_written: prepared[index..]
                        .iter()
                        .map(|document| document.relative.clone())
                        .collect(),
                });
            }
        }
    }

    Ok(Outcome {
        changed,
        written,
        planned,
    })
}

fn prepare(
    document: &FormatDocument,
    cancelled: &(dyn Fn() -> bool + Sync),
    io: &dyn FormatIo,
) -> Result<Option<Prepared>, PreparedError> {
    if cancelled() {
        return Err(PreparedError::Cancelled);
    }
    let image = io
        .read(document.path())
        .map_err(|error| PreparedError::Problem(problem(document, error.to_string())))?;
    let candidate = format_document(document, &image)
        .map_err(|reason| PreparedError::Problem(problem(document, reason)))?;
    if candidate.as_bytes() == image.bytes {
        return Ok(None);
    }
    Ok(Some(Prepared {
        relative: document.relative_path().to_path_buf(),
        path: document.path().to_path_buf(),
        text: candidate,
        snapshot: image.snapshot,
    }))
}

fn problem(document: &FormatDocument, reason: String) -> Problem {
    Problem {
        relative: document.relative_path().to_path_buf(),
        kind: document.kind(),
        reason,
    }
}

/// Format one document with its backend and the options the immutable plan
/// attached to it.
fn format_document(document: &FormatDocument, image: &DocumentImage) -> Result<String, String> {
    let options = document.options();
    match document.kind().backend() {
        FormatBackend::Source => format_source(document.kind(), &image.bytes, &options),
        FormatBackend::Configuration => {
            format_configuration(document.kind(), &image.bytes, &options)
        }
        FormatBackend::Xml => format_xml(&image.bytes, &options),
    }
}

fn format_source(
    kind: DocumentKind,
    bytes: &[u8],
    options: &FormatOptions,
) -> Result<String, String> {
    let source = std::str::from_utf8(bytes)
        .map_err(|error| format!("source is not valid UTF-8 at byte {}", error.valid_up_to()))?;
    let config = match kind {
        DocumentKind::ArkTs => arkts_syntax::ParseConfig::arkts(),
        DocumentKind::EtsStatic => arkts_syntax::ParseConfig::ets_static(),
        DocumentKind::TypeScript => arkts_syntax::ParseConfig::typescript(),
        DocumentKind::JavaScript => arkts_syntax::ParseConfig::javascript(),
        _ => return Err("not a source document".to_owned()),
    };
    let rendered = arkts_format::format(source, config, options, FormatBudget::default())
        .map_err(|error| error.to_string())?;
    Ok(rendered.text)
}

fn format_configuration(
    kind: DocumentKind,
    bytes: &[u8],
    format: &FormatOptions,
) -> Result<String, String> {
    let source = std::str::from_utf8(bytes).map_err(|error| {
        format!(
            "configuration is not valid UTF-8 at byte {}",
            error.valid_up_to()
        )
    })?;
    let dialect = match kind {
        DocumentKind::Json => hapx_config::FormatDialect::Json,
        DocumentKind::Json5 => hapx_config::FormatDialect::Json5,
        DocumentKind::Jsonc => hapx_config::FormatDialect::Jsonc,
        _ => return Err("not a configuration document".to_owned()),
    };
    let options = hapx_config::ConfigFormatOptions {
        format: *format,
        ..hapx_config::ConfigFormatOptions::deveco()
    };
    let output =
        hapx_config::format_config(source, dialect, &options).map_err(|error| error.to_string())?;
    Ok(output.text)
}

fn format_xml(source: &[u8], options: &FormatOptions) -> Result<String, String> {
    let rendered = hapx_format::xml::format(source, options, FormatBudget::default())
        .map_err(|error| error.to_string())?;
    Ok(rendered.text)
}
