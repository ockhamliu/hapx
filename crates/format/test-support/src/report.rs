//! Comparing a backend candidate against the committed `expected` goldens.
//!
//! This is the consumption seam // use: load the corpus, format
//! each case's `input`, and pass the result to [`Corpus::compare`]. The report
//! is grouped by language and names every exception by case id, so a backend
//! gets the same exact/exception ledger the oracle corpus test prints.
//!
//! An `unsupported` case has no target by definition; its outcome is reported
//! separately and never fails a backend. A `safety-divergence` or
//! `version-divergence` case is enforced against `expected`, but a backend may
//! return [`Candidate::Rejected`] for any case whose expected bytes are the
//! unchanged input: that is the fail-closed path, not a mismatch.

use std::fs;

use crate::corpus::{Case, Classification, Corpus, Language};

/// What a backend produced for one case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidate {
    /// The formatter produced candidate text and would write it.
    Text(Vec<u8>),
    /// The formatter refused the input; nothing is written.
    Rejected(String),
}

/// The outcome of one case comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeKind {
    /// The candidate matches the committed expected bytes (or the expected
    /// fail-closed rejection).
    Exact,
    /// The candidate differs from the committed expected bytes.
    Exception,
    /// The case is classified `unsupported`; no target is enforced.
    Unsupported,
}

/// One case result, with a locatable id and a human-readable detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseOutcome {
    /// The corpus case id.
    pub id: String,
    /// The case language.
    pub language: Language,
    /// The manifest classification.
    pub classification: Classification,
    /// The comparison outcome.
    pub kind: OutcomeKind,
    /// A short explanation; empty for a clean exact case.
    pub detail: String,
}

/// Per-language exact/exception/unsupported counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageReport {
    /// The language these counts belong to.
    pub language: Language,
    /// Cases whose candidate matched `expected`.
    pub exact: usize,
    /// Cases whose candidate did not match `expected`.
    pub exceptions: usize,
    /// Cases classified `unsupported` and therefore not enforced.
    pub unsupported: usize,
}

impl LanguageReport {
    /// One human-readable line.
    pub fn render(&self) -> String {
        format!(
            "{}: {} exact, {} exception, {} unsupported",
            self.language.name(),
            self.exact,
            self.exceptions,
            self.unsupported
        )
    }
}

/// The complete candidate-vs-corpus report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    outcomes: Vec<CaseOutcome>,
    languages: Vec<LanguageReport>,
}

impl Report {
    /// Every case outcome, in corpus order.
    pub fn outcomes(&self) -> &[CaseOutcome] {
        &self.outcomes
    }

    /// Per-language counts in [`Language::ALL`](crate::Language::ALL) order.
    pub fn languages(&self) -> &[LanguageReport] {
        &self.languages
    }

    /// Whether every enforced case matched; `unsupported` cases do not fail.
    pub fn is_clean(&self) -> bool {
        self.outcomes
            .iter()
            .all(|outcome| outcome.kind != OutcomeKind::Exception)
    }

    /// The ids of every mismatching case, in corpus order.
    pub fn exception_ids(&self) -> Vec<&str> {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.kind == OutcomeKind::Exception)
            .map(|outcome| outcome.id.as_str())
            .collect()
    }

    /// A stable, greppable multi-line report.
    pub fn render(&self) -> String {
        let mut text = String::new();
        for language in &self.languages {
            text.push_str(&language.render());
            text.push('\n');
        }
        let exceptions = self
            .outcomes
            .iter()
            .filter(|outcome| outcome.kind == OutcomeKind::Exception)
            .collect::<Vec<_>>();
        if exceptions.is_empty() {
            text.push_str("no exceptions\n");
        } else {
            text.push_str("exceptions:\n");
            for outcome in exceptions {
                text.push_str(&format!(
                    "  {} ({}): {}\n",
                    outcome.id,
                    outcome.classification.name(),
                    outcome.detail
                ));
            }
        }
        text
    }
}

impl Corpus {
    /// Compare a backend's candidate output against the committed goldens.
    ///
    /// `candidate` is called once per case in manifest order. The report names
    /// every exception by its case id; callers assert [`Report::is_clean`] and
    /// print [`Report::render`] on failure.
    pub fn compare<F>(&self, mut candidate: F) -> Report
    where
        F: FnMut(&Case) -> Candidate,
    {
        let expected = self
            .cases()
            .iter()
            .map(|case| {
                fs::read(&case.expected).unwrap_or_else(|error| {
                    panic!(
                        "case {} expected file {} could not be read: {error}",
                        case.id,
                        case.expected.display()
                    )
                })
            })
            .collect::<Vec<_>>();
        let input = self
            .cases()
            .iter()
            .map(|case| {
                fs::read(&case.input).unwrap_or_else(|error| {
                    panic!(
                        "case {} input file {} could not be read: {error}",
                        case.id,
                        case.input.display()
                    )
                })
            })
            .collect::<Vec<_>>();
        let mut outcomes = Vec::with_capacity(self.cases().len());
        for ((case, expected), input) in self.cases().iter().zip(expected).zip(input) {
            let outcome = match case.classification {
                Classification::Unsupported => CaseOutcome {
                    id: case.id.clone(),
                    language: case.language,
                    classification: case.classification,
                    kind: OutcomeKind::Unsupported,
                    detail: "no target is enforced".to_owned(),
                },
                _ => match candidate(case) {
                    Candidate::Text(bytes) if bytes == expected => CaseOutcome {
                        id: case.id.clone(),
                        language: case.language,
                        classification: case.classification,
                        kind: OutcomeKind::Exact,
                        detail: String::new(),
                    },
                    Candidate::Text(bytes) => CaseOutcome {
                        id: case.id.clone(),
                        language: case.language,
                        classification: case.classification,
                        kind: OutcomeKind::Exception,
                        detail: describe_difference(&expected, &bytes),
                    },
                    Candidate::Rejected(reason) if expected == input => CaseOutcome {
                        id: case.id.clone(),
                        language: case.language,
                        classification: case.classification,
                        kind: OutcomeKind::Exact,
                        detail: format!("rejected as expected: {reason}"),
                    },
                    Candidate::Rejected(reason) => CaseOutcome {
                        id: case.id.clone(),
                        language: case.language,
                        classification: case.classification,
                        kind: OutcomeKind::Exception,
                        detail: format!(
                            "formatter rejected the input but a candidate is required: {reason}"
                        ),
                    },
                },
            };
            outcomes.push(outcome);
        }
        let languages = Language::ALL
            .into_iter()
            .map(|language| {
                let selected = outcomes
                    .iter()
                    .filter(|outcome| outcome.language == language)
                    .collect::<Vec<_>>();
                LanguageReport {
                    language,
                    exact: selected
                        .iter()
                        .filter(|outcome| outcome.kind == OutcomeKind::Exact)
                        .count(),
                    exceptions: selected
                        .iter()
                        .filter(|outcome| outcome.kind == OutcomeKind::Exception)
                        .count(),
                    unsupported: selected
                        .iter()
                        .filter(|outcome| outcome.kind == OutcomeKind::Unsupported)
                        .count(),
                }
            })
            .collect();
        Report {
            outcomes,
            languages,
        }
    }
}

/// A compact first-difference description: location, lengths and the bytes.
fn describe_difference(expected: &[u8], candidate: &[u8]) -> String {
    let limit = expected.len().min(candidate.len());
    let offset = expected
        .iter()
        .zip(candidate)
        .position(|(left, right)| left != right)
        .unwrap_or(limit);
    let (line, column) = line_column(expected, offset);
    let expected_byte = expected
        .get(offset)
        .map_or_else(|| "<end>".to_owned(), describe_byte);
    let candidate_byte = candidate
        .get(offset)
        .map_or_else(|| "<end>".to_owned(), describe_byte);
    format!(
        "expected {} B, candidate {} B; first difference at byte {offset} (expected line {line}, \
         column {column}): expected {expected_byte}, candidate {candidate_byte}",
        expected.len(),
        candidate.len()
    )
}

fn line_column(bytes: &[u8], offset: usize) -> (usize, usize) {
    let mut line = 1;
    let mut column = 1;
    for byte in &bytes[..offset.min(bytes.len())] {
        if *byte == b'\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn describe_byte(byte: &u8) -> String {
    if byte.is_ascii_graphic() || *byte == b' ' {
        format!("0x{byte:02x} ({:?})", char::from(*byte))
    } else {
        format!("0x{byte:02x}")
    }
}
