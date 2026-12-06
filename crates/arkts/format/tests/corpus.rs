//! The committed DevEco 26.0.0.851 source corpus contract for.
//!
//! The test is hermetic: it reads only committed fixtures. Every ArkTS,
//! TypeScript and JavaScript case is run through `arkts_format::format` and
//! compared with the committed `expected` bytes through the report seam.
//! Malformed cases whose expected bytes are the unchanged input are required to
//! fail closed; `arkts/boundary_deep` is classified `unsupported`, so it is
//! reported but not enforced.

use std::fs;
use std::path::Path;

use arkts_format::{ArktsDocument, FormatBudget, FormatOptions, default_options};
use arkts_syntax::ParseConfig;
use hapx_format_test_support::{Candidate, Case, Classification, Corpus, Language, OutcomeKind};

fn options(indent: usize) -> FormatOptions {
    FormatOptions {
        indent_width: indent,
        ..default_options()
    }
}

fn candidate(case: &Case) -> Candidate {
    let input = match fs::read(&case.input) {
        Ok(input) => input,
        Err(error) => panic!("read {}: {error}", case.input.display()),
    };
    let (config, indent) = match case.language {
        Language::Arkts => (ParseConfig::arkts(), 2),
        Language::TypeScript => (ParseConfig::typescript(), 2),
        Language::JavaScript => (ParseConfig::javascript(), 4),
        // Other languages belong to their own backend tests; feeding the
        // committed target keeps this ledger about ArkTS/TS/JS only.
        Language::Json | Language::Json5 | Language::Xml => {
            return Candidate::Text(
                fs::read(&case.expected)
                    .unwrap_or_else(|error| panic!("read {}: {error}", case.expected.display())),
            );
        }
    };
    let source = match std::str::from_utf8(&input) {
        Ok(source) => source,
        Err(error) => return Candidate::Rejected(format!("not UTF-8: {error}")),
    };
    match arkts_format::format(source, config, &options(indent), FormatBudget::default()) {
        Ok(rendered) => Candidate::Text(rendered.text.into_bytes()),
        Err(error) => Candidate::Rejected(error.to_string()),
    }
}

#[test]
fn every_committed_source_case_matches_or_fails_closed() {
    let corpus = Corpus::load_default().expect("committed corpus");
    let summary = corpus.summary();
    for row in &summary {
        println!("{}", row.render());
    }

    let arkts = summary
        .iter()
        .find(|row| row.language == Language::Arkts)
        .expect("ArkTS summary");
    assert_eq!(arkts.cases, 22);
    assert_eq!(arkts.exact, 19);
    assert_eq!(arkts.safety, 2);
    assert_eq!(arkts.unsupported, 1);
    let typescript = summary
        .iter()
        .find(|row| row.language == Language::TypeScript)
        .expect("TypeScript summary");
    assert_eq!(typescript.cases, 4);
    let javascript = summary
        .iter()
        .find(|row| row.language == Language::JavaScript)
        .expect("JavaScript summary");
    assert_eq!(javascript.cases, 3);

    let report = corpus.compare(candidate);
    println!("corpus {}:", corpus.identity().product_version);
    println!("{}", report.render());
    assert!(
        report.is_clean(),
        "every source case must match expected or reject exactly: {}",
        report.render()
    );

    for outcome in report.outcomes().iter().filter(|outcome| {
        matches!(
            outcome.language,
            Language::Arkts | Language::TypeScript | Language::JavaScript
        )
    }) {
        if outcome.classification == Classification::Unsupported {
            assert_eq!(
                outcome.kind,
                OutcomeKind::Unsupported,
                "{} must stay unenforced",
                outcome.id
            );
        } else {
            assert_eq!(
                outcome.kind,
                OutcomeKind::Exact,
                "{} must be exact ({})",
                outcome.id,
                outcome.detail
            );
        }
    }

    let arkts_report = report
        .languages()
        .iter()
        .find(|row| row.language == Language::Arkts)
        .expect("ArkTS report row");
    assert_eq!(
        arkts_report.exact,
        21,
        "all 19 exact + 2 safety-divergence ArkTS cases must pass: {}",
        arkts_report.render()
    );
    assert_eq!(arkts_report.exceptions, 0);
    assert_eq!(arkts_report.unsupported, 1);
}

#[test]
fn the_four_malformed_source_cases_fail_closed() {
    let corpus = Corpus::load_default().expect("committed corpus");
    let fail_closed = [
        "arkts/malformed_syntax",
        "arkts/malformed_unterminated",
        "typescript/malformed",
        "javascript/malformed",
    ];
    for id in fail_closed {
        let case = corpus
            .cases()
            .iter()
            .find(|case| case.id == id)
            .unwrap_or_else(|| panic!("missing corpus case {id}"));
        assert_eq!(
            case.classification,
            Classification::SafetyDivergence,
            "{id} classification"
        );
        let input = fs::read(&case.input).expect("input");
        let expected = fs::read(&case.expected).expect("expected");
        assert_eq!(input, expected, "{id} must keep the input bytes");
        let source = std::str::from_utf8(&input).expect("UTF-8 fixture");
        let config = match case.language {
            Language::Arkts => ParseConfig::arkts(),
            Language::TypeScript => ParseConfig::typescript(),
            Language::JavaScript => ParseConfig::javascript(),
            _ => unreachable!(),
        };
        let error =
            arkts_format::format(source, config, &default_options(), FormatBudget::default())
                .expect_err("malformed source must not produce a candidate");
        assert!(
            !error.to_string().is_empty(),
            "{id} must expose a locatable rejection"
        );
    }
}

#[test]
fn every_successful_case_is_idempotent_and_fingerprint_stable() {
    let corpus = Corpus::load_default().expect("committed corpus");
    for case in corpus.cases().iter().filter(|case| {
        matches!(
            case.language,
            Language::Arkts | Language::TypeScript | Language::JavaScript
        )
    }) {
        let input = fs::read(&case.input).expect("input");
        let Ok(source) = std::str::from_utf8(&input) else {
            continue;
        };
        let (config, indent) = match case.language {
            Language::Arkts => (ParseConfig::arkts(), 2),
            Language::TypeScript => (ParseConfig::typescript(), 2),
            Language::JavaScript => (ParseConfig::javascript(), 4),
            _ => unreachable!(),
        };
        let options = options(indent);
        let Ok(first) = arkts_format::format(source, config, &options, FormatBudget::default())
        else {
            continue;
        };
        let document = ArktsDocument::parse(source, config).expect("input parses");
        let candidate = ArktsDocument::parse(&first.text, config).expect("candidate parses");
        assert_eq!(
            document.fingerprint(),
            candidate.fingerprint(),
            "{} fingerprint",
            case.id
        );
        assert_eq!(
            first.changed,
            first.text != source,
            "{} changed flag",
            case.id
        );
        let second = arkts_format::format(&first.text, config, &options, FormatBudget::default())
            .unwrap_or_else(|error| panic!("{}: second format failed: {error}", case.id));
        assert_eq!(first.text, second.text, "{} must be idempotent", case.id);
        assert!(!second.changed, "{} must be stable", case.id);
    }
}

#[test]
fn the_user_arkui_index_sample_matches_the_committed_bytes() {
    let corpus = Corpus::load_default().expect("committed corpus");
    let case = corpus
        .cases()
        .iter()
        .find(|case| case.id == "arkts/success_arkui")
        .expect("success_arkui");
    let input = fs::read_to_string(&case.input).expect("input");
    let expected = fs::read(&case.expected).expect("expected");
    let rendered = arkts_format::format(
        &input,
        ParseConfig::arkts(),
        &default_options(),
        FormatBudget::default(),
    )
    .expect("the user @Entry/@Component/struct Index sample must format");
    assert_eq!(rendered.text.as_bytes(), expected);
    assert!(
        rendered.text.contains("Column({ space: 12 }) {"),
        "ArkUI component block"
    );
    assert!(rendered.text.contains(".width('100%')"), "attribute chain");
    assert!(
        rendered.text.contains("Button('Add').onClick(() => {"),
        "chained call with a block body"
    );
}

#[test]
fn the_corpus_path_is_the_committed_version() {
    let corpus = Corpus::load_default().expect("committed corpus");
    assert!(
        corpus
            .cases()
            .iter()
            .all(|case| case.input.exists() && case.expected.exists()),
        "every input/expected fixture exists"
    );
    assert!(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../crates/format/tests/fixtures/deveco")
            .exists(),
        "the corpus lives at the repository path the test names"
    );
}
