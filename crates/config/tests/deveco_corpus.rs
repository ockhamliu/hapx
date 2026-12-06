//! The committed DevEco JSON/JSON5 corpus, enforced byte-for-byte.
//!
//! The corpus is the only source of the configuration defaults: two
//! spaces, one member/element per line, inline empty containers, the comma at
//! the end of its item and the comment placement the layout walk documents.
//! This test does not read DevEco and does not invoke it; it reads the
//! committed inputs, expected files and provenance only.
//!
//! Every difference is classified, never batch-accepted:
//!
//! * an `exact` case must equal its `expected` file;
//! * a `safety-divergence`/`version-divergence`/`unsupported` case whose
//!   `expected` equals its `input` is the fail-closed target, so the formatter
//!   must return an error and no candidate (DevEco rewrites those invalid
//!   documents; hapx must not).
//!
//! A filtered [`Corpus`] (JSON/JSON5 only) is compared through the shared
//!  report seam, so a mismatch is reported by case id instead of stopping
//! at the first one.

use std::fs;

use hapx_config::format::ConfigFormatOptions;
use hapx_config::format_config;
use hapx_config::{ConfigFormatError, FormatDialect};
use hapx_format_test_support::{Candidate, Corpus, Language, OutcomeKind};

fn dialect(language: Language) -> Option<FormatDialect> {
    match language {
        Language::Json => Some(FormatDialect::Json),
        Language::Json5 => Some(FormatDialect::Json5),
        _ => None,
    }
}

#[test]
fn the_committed_json_and_json5_corpus_is_reproduced_or_fails_closed() {
    let corpus = Corpus::load_default().expect("committed corpus must load and validate");
    let cases = corpus
        .cases()
        .iter()
        .filter(|case| dialect(case.language).is_some())
        .cloned()
        .collect::<Vec<_>>();
    let filtered = Corpus::from_cases(corpus.root(), corpus.identity().clone(), cases)
        .expect("the JSON/JSON5 slice of the corpus must load");
    let options = ConfigFormatOptions::default();

    let report = filtered.compare(|case| {
        let dialect = dialect(case.language).expect("filtered corpus is JSON/JSON5 only");
        let input = fs::read_to_string(&case.input)
            .unwrap_or_else(|error| panic!("read {}: {error}", case.input.display()));
        match format_config(&input, dialect, &options) {
            Ok(output) => Candidate::Text(output.text.into_bytes()),
            Err(error) => {
                assert!(
                    !matches!(error, ConfigFormatError::Render(_)),
                    "{}: a document rejection must not be a layout failure: {error}",
                    case.id
                );
                Candidate::Rejected(error.to_string())
            }
        }
    });
    println!("{}", report.render());
    assert!(
        report.is_clean(),
        "the configuration backend must reproduce every enforced golden: {}",
        report.render()
    );

    let mut exact_text = 0usize;
    let mut fail_closed = 0usize;
    for outcome in report.outcomes() {
        assert_eq!(outcome.kind, OutcomeKind::Exact, "{}", outcome.id);
        if outcome.detail.starts_with("rejected as expected") {
            fail_closed += 1;
        } else {
            exact_text += 1;
        }
    }
    println!(
        "json/json5 corpus: {exact_text} exact text, {fail_closed} fail-closed rejections, \
         0 exceptions"
    );
    assert_eq!(exact_text, 19, "10 JSON + 9 JSON5 exact text cases");
    assert_eq!(fail_closed, 6, "4 JSON + 2 JSON5 malformed cases");
}
