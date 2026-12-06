//! Hermetic contract for the versioned DevEco factory-defaults corpus.
//!
//! This test reads only committed files: no DevEco, no network, no formatter.
//! It proves the corpus is complete enough for //, that every
//! oracle/expected difference is classified, and that the same report seam a
//! backend will use distinguishes exact, exception and unsupported cases.

use std::fs;

use hapx_format_test_support::{Candidate, Classification, Corpus, OutcomeKind};

#[test]
fn the_committed_oracle_corpus_is_complete_and_classified() {
    let corpus = Corpus::load_default().expect("committed corpus must load and validate");
    let summary = corpus.summary();

    println!(
        "corpus {} ({}): {} cases",
        corpus.identity().product_version,
        corpus.identity().build_identity,
        corpus.cases().len()
    );
    for row in &summary {
        println!("{}", row.render());
    }

    for row in &summary {
        assert!(row.cases > 0, "{} has no cases", row.language.name());
        assert!(
            row.success > 0,
            "{} has no success case",
            row.language.name()
        );
        assert!(
            row.boundary > 0,
            "{} has no boundary case",
            row.language.name()
        );
        assert!(
            row.malformed + row.safety_category > 0,
            "{} has no malformed or safety case",
            row.language.name()
        );
    }

    let report = corpus.compare(|case| {
        Candidate::Text(
            fs::read(&case.oracle)
                .unwrap_or_else(|error| panic!("read {}: {error}", case.oracle.display())),
        )
    });
    println!("\n{}", report.render());

    let expected_exceptions = corpus
        .cases()
        .iter()
        .filter(|case| {
            matches!(
                case.classification,
                Classification::SafetyDivergence | Classification::VersionDivergence
            )
        })
        .count();
    assert_eq!(
        report.exception_ids().len(),
        expected_exceptions,
        "the oracle-as-candidate report must expose exactly the classified divergences"
    );
    assert!(
        !report.is_clean(),
        "the corpus contains classified divergences, so oracle-as-candidate cannot be clean"
    );

    for outcome in report.outcomes() {
        match outcome.classification {
            Classification::Exact => assert_eq!(
                outcome.kind,
                OutcomeKind::Exact,
                "exact case {} must have oracle == expected",
                outcome.id
            ),
            Classification::SafetyDivergence | Classification::VersionDivergence => {
                assert_eq!(
                    outcome.kind,
                    OutcomeKind::Exception,
                    "divergent case {} must expose the expected/oracle difference",
                    outcome.id
                );
            }
            Classification::Unsupported => assert_eq!(
                outcome.kind,
                OutcomeKind::Unsupported,
                "unsupported case {} must not be enforced",
                outcome.id
            ),
        }
    }
}

/// The seam // consume: a backend that returns the committed
/// expected bytes is clean, including fail-closed cases where it reports a
/// rejection instead of text.
#[test]
fn a_backend_that_matches_the_expected_bytes_reports_no_exception() {
    let corpus = Corpus::load_default().expect("committed corpus must load and validate");
    let report = corpus.compare(|case| {
        Candidate::Text(
            fs::read(&case.expected)
                .unwrap_or_else(|error| panic!("read {}: {error}", case.expected.display())),
        )
    });
    println!("{}", report.render());
    assert!(
        report.is_clean(),
        "expected-as-candidate must be clean: {}",
        report.render()
    );
    for row in report.languages() {
        assert_eq!(row.exceptions, 0, "{} has exceptions", row.language.name());
        assert_eq!(
            row.unsupported,
            corpus
                .cases()
                .iter()
                .filter(|case| {
                    case.language == row.language
                        && case.classification == Classification::Unsupported
                })
                .count(),
            "{} unsupported count",
            row.language.name()
        );
    }
}
