//! Behaviour contract for the standalone syntax crate.
//!
//! These tests run `cargo test -p arkts-syntax` on their own: no language
//! server, no test harness crate, no SDK and no filesystem fixture. They cover
//! the five paths the extraction must keep: success, empty/boundary input,
//! malformed input, the nesting budget, and panic safety — plus lossless
//! reconstruction, which is the property every consumer depends on.

use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arkts_syntax::error::SyntaxErrorKind;
use arkts_syntax::{FileText, ParseConfig, SyntaxKind, parse, parse_file, parse_module};

const ENTRY: &str = r#"@Entry
@Component
struct Index {
  @State message: string = 'hi 😀'

  build() {
    Column() {
      Text(this.message)
        .fontSize(20)
    }
    .width('100%')
  }
}
"#;

fn assert_lossless(source: &str, parsed: &arkts_syntax::ParseOutput) {
    assert_eq!(
        parsed.green.text(),
        source,
        "the lossless CST must reconstruct the input exactly"
    );
    assert_eq!(
        parsed.green.text_len(),
        arkts_syntax::TextPosition::new(source.len() as u32),
        "the root's text length is the input's byte length"
    );
}

#[test]
fn a_representative_arkui_page_parses_cleanly_and_losslessly() {
    let parsed = parse(ENTRY);
    assert!(
        parsed.errors.is_empty(),
        "the representative page must be accepted: {:?}",
        parsed.errors
    );
    assert_lossless(ENTRY, &parsed);
    assert!(
        parsed.green.contains_node(SyntaxKind::StructDeclaration),
        "the CST records the struct declaration"
    );
    assert!(
        parsed.green.contains_node(SyntaxKind::ClassDeclaration)
            || parsed.green.contains_node(SyntaxKind::StructDeclaration),
        "the ArkUI DSL stays inside the declared item"
    );
    assert!(
        !parsed.green.tokens().is_empty(),
        "a parsed file has tokens"
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.kind == arkts_syntax::ItemKind::Struct),
        "the compatibility outline records the struct item"
    );

    // Determinism: two parses of the same bytes produce the same answer.
    let again = parse(ENTRY);
    assert_eq!(parsed.errors, again.errors);
    assert_eq!(parsed.module, again.module);
    assert_eq!(parsed.green, again.green);
}

#[test]
fn an_empty_document_parses_to_an_empty_tree_without_errors() {
    let parsed = parse("");
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(parsed.green.text(), "");
    assert!(parsed.green.tokens().is_empty());
    assert!(parsed.module.items.is_empty());
}

#[test]
fn unicode_crlf_and_a_byte_order_mark_keep_exact_byte_offsets() {
    let mark = "\u{FEFF}";
    let source = format!("{mark}let smile = '😀';\r\nlet tail = 1;\r\n");
    let parsed = parse(&source);
    assert!(
        parsed.errors.is_empty(),
        "BOM-led CRLF text must parse cleanly: {:?}",
        parsed.errors
    );
    assert_lossless(&source, &parsed);
    let tokens =
        arkts_syntax::tree::tokens_with_ranges(&parsed.green, arkts_syntax::TextPosition::new(0));
    assert!(
        tokens.iter().any(|(token, _)| token.text().contains("😀")),
        "the astral literal is one token with its own bytes"
    );
    for (token, range) in tokens {
        let start = usize::from(range.start());
        let end = usize::from(range.end());
        assert!(end <= source.len(), "a token range stays inside the source");
        assert_eq!(
            token.text(),
            &source[start..end],
            "a token's text is the source slice at its byte range"
        );
    }
}

#[test]
fn a_malformed_item_reports_its_range_and_still_reconstructs_the_input() {
    let source = "struct Broken {\n  field: \n";
    let parsed = parse(source);
    assert!(
        !parsed.errors.is_empty(),
        "the truncated member type must be reported"
    );
    for error in &parsed.errors {
        assert!(
            usize::from(error.range.end()) <= source.len(),
            "every diagnostic range stays inside the input: {error:?}"
        );
        assert!(
            error.range.start() <= error.range.end(),
            "a range is never inverted: {error:?}"
        );
    }
    assert_lossless(source, &parsed);
    assert!(
        parsed.green.contains_node(SyntaxKind::Error),
        "recovery records the unparsable region in the CST"
    );
}

#[test]
fn the_recursion_budget_accepts_plausible_depth_and_reports_rather_than_aborts() {
    let block = |depth: usize| format!("{}{}", "{ ".repeat(depth), "} ".repeat(depth));
    let plausible = block(32);
    let clean = parse(&plausible);
    assert!(
        clean.errors.is_empty(),
        "32 nested blocks are far below the budget: {:?}",
        clean.errors
    );
    assert_lossless(&plausible, &clean);

    let far = block(20_000);
    let report = parse(&far);
    let depth_errors: Vec<_> = report
        .errors
        .iter()
        .filter(|error| error.kind == Some(SyntaxErrorKind::NestingTooDeep))
        .collect();
    assert!(
        !depth_errors.is_empty(),
        "past the budget the parser reports NestingTooDeep: {:?}",
        report.errors
    );
    assert!(
        depth_errors.len() <= 3,
        "the refusal must not cascade per level: {} reports",
        depth_errors.len()
    );
    assert_lossless(&far, &report);
}

#[test]
fn adversarial_input_never_panics() {
    let member_chain = "a.".repeat(2_000);
    let additive_chain = "1+".repeat(5_000);
    let inputs = [
        "",
        "{",
        "}",
        "\"unterminated",
        "'unterminated 🚀",
        "`unterminated ${",
        "/* unterminated",
        "//",
        "function",
        "class",
        "@",
        "#",
        "\u{FEFF}",
        "let \u{0} = 1;",
        "const value = '\\u{1F600}';",
        "import { h } from '🚀",
        "struct S { field: ",
        member_chain.as_str(),
        additive_chain.as_str(),
    ];
    for input in inputs {
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            let parsed = parse(input);
            assert_eq!(parsed.green.text(), input);
        }));
        assert!(
            outcome.is_ok(),
            "parsing {input:?} must not panic: {}",
            outcome
                .err()
                .map_or_else(String::new, |_| "panic".to_string())
        );
    }
}

#[test]
fn a_parse_reads_the_caller_generation_and_never_copies_it() {
    let text = FileText::from(ENTRY);
    let parsed = parse_file(&text);
    assert_lossless(ENTRY, &parsed);
    for token in parsed.green.tokens() {
        assert!(
            text.shares_text_with(token.text_generation()),
            "every token reads the caller's generation"
        );
    }
}

#[test]
fn language_modes_and_features_are_explicit_inputs() {
    let typescript = parse_config("interface I { value: number; }", ParseConfig::typescript());
    assert!(
        typescript.errors.is_empty(),
        "a plain interface parses under TypeScript: {:?}",
        typescript.errors
    );
    let arkts = parse_config("struct S { field: number }", ParseConfig::arkts());
    assert!(
        arkts.errors.is_empty(),
        "a struct parses under ArkTS: {:?}",
        arkts.errors
    );
    let without_struct = parse_config(
        "struct S { field: number }",
        ParseConfig::arkts().without_feature(arkts_syntax::SyntaxFeature::StructDeclaration),
    );
    assert!(
        !without_struct.errors.is_empty(),
        "the same struct is not a declaration when the capability is off"
    );
    assert_lossless("struct S { field: number }", &arkts);
}

/// `parse_with_config` through the same entry the language server uses.
fn parse_config(source: &str, config: ParseConfig) -> arkts_syntax::ParseOutput {
    arkts_syntax::parse_with_config(source, config)
}

/// Static ETS is its own explicit grammar input. The default constructor and
/// the ordinary `.ets` path stay on ArkTS 1.1, and the mode is never a spelling
/// parsed out of a path.
#[test]
fn static_ets_is_an_explicit_language_mode() {
    use arkts_syntax::LanguageMode;

    let static_ets = ParseConfig::ets_static();
    assert_eq!(static_ets.language_mode, LanguageMode::EtsStatic);
    assert_eq!(
        static_ets.features,
        arkts_syntax::SyntaxFeatureSet::NONE,
        "static ETS does not inherit the ArkTS 1.1 capability set"
    );
    assert_eq!(static_ets.api_level, None);
    assert_ne!(static_ets, ParseConfig::arkts());
    assert_ne!(static_ets, ParseConfig::typescript());
    assert_ne!(static_ets, ParseConfig::javascript());
    assert_eq!(ParseConfig::default(), ParseConfig::arkts());
    assert_eq!("arkts".parse::<LanguageMode>(), Ok(LanguageMode::ArkTs));
    assert_eq!(
        "ets-static".parse::<LanguageMode>(),
        Ok(LanguageMode::EtsStatic)
    );
    assert!("ets".parse::<LanguageMode>().is_err());
    assert!("static".parse::<LanguageMode>().is_err());
    assert_eq!(LanguageMode::EtsStatic.name(), "ets-static");
    assert_eq!(LanguageMode::ArkTs.name(), "arkts");

    // The selected mode reaches the parser. A struct is an ArkTS 1.1
    // capability (`SyntaxFeature::StructDeclaration`); the static mode asks for
    // no ArkTS 1.1 capability, so the same bytes do not silently parse as 1.1.
    let source = "struct S { field: number }\n";
    let arkts = parse_config(source, ParseConfig::arkts());
    assert!(arkts.errors.is_empty(), "{:?}", arkts.errors);
    let static_ets = parse_config(source, ParseConfig::ets_static());
    assert!(
        !static_ets.errors.is_empty(),
        "static ETS must not inherit ArkTS 1.1's struct capability"
    );
    assert_lossless(source, &static_ets);
    assert_eq!(
        parse_config(source, ParseConfig::ets_static()).green,
        static_ets.green,
        "the same explicit mode parses deterministically"
    );
}

#[test]
fn a_parse_module_entry_answers_the_same_as_parse() {
    let direct = parse(ENTRY);
    let module = parse_module(ENTRY);
    assert_eq!(direct.errors, module.errors);
    assert_eq!(direct.green, module.green);
}

/// The attached owner guard stays alive until the last clone of a parse drops.
#[test]
fn an_attached_owner_guard_lives_as_long_as_the_parse() {
    struct Flag(Arc<AtomicUsize>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let dropped = Arc::new(AtomicUsize::new(0));
    let parsed = parse(ENTRY).attach(Arc::new(Flag(Arc::clone(&dropped))));
    let clone = parsed.clone();
    drop(parsed);
    assert_eq!(
        dropped.load(Ordering::Relaxed),
        0,
        "the owner guard outlives one of two parse clones"
    );
    drop(clone);
    assert_eq!(
        dropped.load(Ordering::Relaxed),
        1,
        "the final clone releases the owner guard exactly once"
    );
}
