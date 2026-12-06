//! Versioned JSONC snapshots.
//!
//! JSONC has no committed DevEco case in the corpus, so its layout is
//! pinned here instead: every `*.jsonc` input has a matching `*.expected`
//! golden, and each is required to be idempotent and semantically unchanged.
//! The inputs exercise comments at the document/member/container/line end,
//! a multi-line block comment, trailing commas and empty containers.

use std::fs;
use std::path::PathBuf;

use hapx_config::{ConfigFormatOptions, FormatDialect, format_config};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jsonc")
}

#[test]
fn every_jsonc_snapshot_is_exact_idempotent_and_semantically_unchanged() {
    let root = fixtures();
    let mut inputs = fs::read_dir(&root)
        .expect("fixtures directory")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonc")
        })
        .collect::<Vec<_>>();
    inputs.sort();
    assert_eq!(
        inputs.len(),
        3,
        "every committed JSONC snapshot is exercised"
    );

    for input_path in inputs {
        let expected_path = input_path.with_extension("expected");
        let input = fs::read_to_string(&input_path).expect("read JSONC input");
        let expected = fs::read_to_string(&expected_path).expect("read JSONC expected");
        let output = format_config(
            &input,
            FormatDialect::Jsonc,
            &ConfigFormatOptions::default(),
        )
        .unwrap_or_else(|error| panic!("{} must format: {error}", input_path.display()))
        .text;
        assert_eq!(
            output,
            expected,
            "{} differs from its snapshot",
            input_path.display()
        );
        assert_eq!(
            format_config(
                &output,
                FormatDialect::Jsonc,
                &ConfigFormatOptions::default()
            )
            .expect("idempotent")
            .text,
            output,
            "{} is not idempotent",
            input_path.display()
        );
        assert_eq!(
            FormatDialect::Jsonc
                .semantic_value(&input)
                .expect("input semantics"),
            FormatDialect::Jsonc
                .semantic_value(&output)
                .expect("output semantics"),
            "{} changed meaning",
            input_path.display()
        );
    }
}
