//! Property tests for the configuration formatter.
//!
//! The generator builds valid JSON5 source text, not a formatter input model:
//! scalars, arrays, objects, single-quoted strings, JSON5 numbers, trailing
//! commas and comments are all spelled in the generated text. For every case
//! the formatter must be idempotent, preserve the significant-token fingerprint
//! and preserve the `json5` semantic value.

mod support;

use hapx_config::{ConfigFormatOptions, FormatDialect, format_config};
use proptest::prelude::*;
use support::fingerprint;

fn scalar() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("null".to_owned()),
        Just("true".to_owned()),
        Just("false".to_owned()),
        Just("0".to_owned()),
        Just("-1".to_owned()),
        Just("1.5".to_owned()),
        Just("1e3".to_owned()),
        Just("0xFF".to_owned()),
        Just("+1".to_owned()),
        Just(".5".to_owned()),
        Just("Infinity".to_owned()),
        Just("NaN".to_owned()),
        Just("\"a\"".to_owned()),
        Just("'b'".to_owned()),
        Just("\"a\\nb\"".to_owned()),
        Just("\"\\u00e9\"".to_owned()),
    ]
}

fn value(depth: u32) -> BoxedStrategy<String> {
    if depth == 0 {
        return scalar().boxed();
    }
    prop_oneof![
        scalar().boxed(),
        (prop::collection::vec(value(depth - 1), 0..4), any::<bool>())
            .prop_map(|(items, trailing)| {
                let comma = if trailing && !items.is_empty() {
                    ","
                } else {
                    ""
                };
                format!("[{}{comma}]", items.join(", "))
            })
            .boxed(),
        (
            prop::collection::vec(
                (
                    prop_oneof![Just("a"), Just("b"), Just("'c'"), Just("d")],
                    value(depth - 1)
                ),
                0..4
            ),
            any::<bool>()
        )
            .prop_map(|(members, trailing)| {
                let body = members
                    .into_iter()
                    .map(|(key, value)| format!("{key}: {value}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let comma = if trailing && !body.is_empty() {
                    ","
                } else {
                    ""
                };
                format!("{{{body}{comma}}}")
            })
            .boxed(),
    ]
    .boxed()
}

fn source() -> impl Strategy<Value = String> {
    (any::<bool>(), value(3), any::<bool>(), any::<bool>()).prop_map(
        |(header, body, tail, final_newline)| {
            let mut source = String::new();
            if header {
                source.push_str("// header\n");
            }
            source.push_str(&body);
            if tail {
                source.push_str(" // tail");
            }
            if final_newline {
                source.push('\n');
            }
            source
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn generated_json5_is_idempotent_lossless_and_meaning_preserving(source in source()) {
        let options = ConfigFormatOptions::default();
        let first = format_config(&source, FormatDialect::Json5, &options)
            .unwrap_or_else(|error| panic!("generated JSON5 must format: {error}\nin {source:?}"))
            .text;
        let second = format_config(&first, FormatDialect::Json5, &options)
            .expect("the candidate must format again")
            .text;
        prop_assert_eq!(&second, &first, "not idempotent for {:?}", source);
        prop_assert_eq!(
            fingerprint(&source),
            fingerprint(&first),
            "significant tokens changed for {:?}",
            source
        );
        prop_assert_eq!(
            FormatDialect::Json5.semantic_value(&source).expect("input semantics"),
            FormatDialect::Json5.semantic_value(&first).expect("output semantics"),
            "meaning changed for {:?}",
            source
        );
    }
}
