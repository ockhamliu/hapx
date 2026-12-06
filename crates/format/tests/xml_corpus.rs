//! Committed DevEco 26.0.0.851 XML corpus contract for the backend.
//!
//! The test is hermetic: it reads only committed fixtures. Every XML case is
//! run through `hapx_format::xml::format` and compared with the committed
//! `expected` bytes through the report seam. The exact/exception ledger is
//! printed so the PR can paste it.

use std::fs;

use hapx_format::FormatBudget;
use hapx_format::xml::{default_options, format};
use hapx_format_test_support::{Candidate, Classification, Corpus, Language, OutcomeKind};

const FAIL_CLOSED_CASES: &[&str] = &[
    "xml/malformed_attribute",
    "xml/malformed_entity",
    "xml/malformed_tag",
    "xml/safety_xxe",
];

const SAFETY_TARGET_CASES: &[&str] = &[
    "xml/safety_mixed_content",
    "xml/success_nested_mixed",
    "xml/success_self_closing",
];

fn candidate(case: &hapx_format_test_support::Case) -> Candidate {
    if case.language != Language::Xml {
        // The report seam compares every case; non-XML cases are outside this
        // backend and are fed their own committed target so the ledger only
        // says something about XML.
        return Candidate::Text(
            fs::read(&case.expected)
                .unwrap_or_else(|error| panic!("read {}: {error}", case.expected.display())),
        );
    }
    let input = fs::read(&case.input)
        .unwrap_or_else(|error| panic!("read {}: {error}", case.input.display()));
    match format(&input, &default_options(), FormatBudget::default()) {
        Ok(rendered) => Candidate::Text(rendered.text.into_bytes()),
        Err(error) => Candidate::Rejected(error.to_string()),
    }
}

#[test]
fn every_committed_xml_case_matches_expected_or_fails_closed() {
    let corpus = Corpus::load_default().expect("committed corpus");
    let summary = corpus
        .summary()
        .into_iter()
        .find(|row| row.language == Language::Xml)
        .expect("the corpus has an XML summary");
    assert_eq!(summary.cases, 23, "XML case count");
    assert_eq!(summary.exact, 16, "XML exact count");
    assert_eq!(summary.safety, 7, "XML safety-divergence count");
    assert_eq!(summary.version, 0, "XML version-divergence count");
    assert_eq!(summary.unsupported, 0, "XML unsupported count");

    let report = corpus.compare(candidate);
    println!("corpus {}:", corpus.identity().product_version);
    println!("{}", report.render());
    assert!(
        report.is_clean(),
        "every XML case must match expected or reject exactly: {}",
        report.render()
    );

    let xml = report
        .languages()
        .iter()
        .find(|row| row.language == Language::Xml)
        .expect("XML language row");
    assert_eq!(xml.exact, 23, "every XML case is exact: {}", xml.render());
    assert_eq!(xml.exceptions, 0);
    assert_eq!(xml.unsupported, 0);

    for outcome in report
        .outcomes()
        .iter()
        .filter(|outcome| outcome.language == Language::Xml)
    {
        assert_eq!(
            outcome.kind,
            OutcomeKind::Exact,
            "{} must be exact ({})",
            outcome.id,
            outcome.detail
        );
    }
}

#[test]
fn the_four_malformed_xml_cases_fail_closed() {
    let corpus = Corpus::load_default().expect("committed corpus");
    for id in FAIL_CLOSED_CASES {
        let case = corpus
            .cases()
            .iter()
            .find(|case| case.id == *id)
            .unwrap_or_else(|| panic!("missing corpus case {id}"));
        let input = fs::read(&case.input).expect("input");
        let expected = fs::read(&case.expected).expect("expected");
        let error = format(&input, &default_options(), FormatBudget::default())
            .expect_err("must fail closed");
        assert!(
            !error.to_string().is_empty(),
            "{id} must expose a locatable rejection"
        );
        assert_eq!(input, expected, "{id} must keep the input bytes");
        assert_eq!(
            case.classification,
            Classification::SafetyDivergence,
            "{id} must be classified as a safety divergence"
        );
    }
}

#[test]
fn the_three_safety_targets_match_the_committed_bytes() {
    let corpus = Corpus::load_default().expect("committed corpus");
    for id in SAFETY_TARGET_CASES {
        let case = corpus
            .cases()
            .iter()
            .find(|case| case.id == *id)
            .unwrap_or_else(|| panic!("missing corpus case {id}"));
        let input = fs::read(&case.input).expect("input");
        let expected = fs::read(&case.expected).expect("expected");
        let oracle = fs::read(&case.oracle).expect("oracle");
        let rendered = format(&input, &default_options(), FormatBudget::default())
            .unwrap_or_else(|error| panic!("{id} must format: {error}"));
        assert_eq!(rendered.text.as_bytes(), expected, "{id}");
        assert_ne!(
            expected, oracle,
            "{id} is the safety target, so it must differ from the oracle"
        );
        assert_eq!(case.classification, Classification::SafetyDivergence);
    }
}

#[test]
fn every_xml_text_result_is_idempotent_and_fingerprint_stable() {
    let corpus = Corpus::load_default().expect("committed corpus");
    for case in corpus
        .cases()
        .iter()
        .filter(|case| case.language == Language::Xml)
    {
        let input = fs::read(&case.input).expect("input");
        let Ok(first) = format(&input, &default_options(), FormatBudget::default()) else {
            continue;
        };
        let second = format(
            first.text.as_bytes(),
            &default_options(),
            FormatBudget::default(),
        )
        .unwrap_or_else(|error| panic!("{}: second format failed: {error}", case.id));
        assert_eq!(first.text, second.text, "{} must be idempotent", case.id);
        assert!(!second.changed, "{} must be stable", case.id);
        let original = hapx_format::xml::XmlDocument::parse(
            std::str::from_utf8(&input).expect("UTF-8 fixture"),
        )
        .expect("input parses");
        let formatted =
            hapx_format::xml::XmlDocument::parse(&first.text).expect("candidate parses");
        assert_eq!(
            original.fingerprint(),
            formatted.fingerprint(),
            "{} fingerprint",
            case.id
        );
    }
}
