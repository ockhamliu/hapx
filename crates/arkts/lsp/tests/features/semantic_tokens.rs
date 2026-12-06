//! Feature-level contract tests for semantic tokens.
//!
//! Almost no protocol and no fixture on disk: an [`AnalysisHost`] over a
//! synthetic project answers the feature function directly, and every assertion
//! is on the decoded token set (`(line, start..end, type, modifiers)`), which is
//! the same data the protocol serialises. The round trip over a real connection
//! lives in `protocol_semantic_tokens.rs`; this file owns the classification
//! matrix. The JSDoc inline-link section is the exception: a
//! link's target only exists once a *second* file declares it, so that section
//! drives a hermetic temporary project and SDK (`SdkFixture`) through the
//! recording provider, exactly as `doc_links.rs` does for the shared model.
//!
//! [`AnalysisHost`]: arkts_lsp::analysis::host::AnalysisHost
//!
//! Coverage: success (a declaration's own token in every required kind; a use
//! resolved to its own space; a member position; an ArkUI `struct`; a resolved
//! JSDoc link target in every kind, in the source and in a loaded SDK
//! declaration), boundary (UTF-16 non-BMP accounting and CRLF, an unbound type
//! reference, a reserved word and a string literal staying uncoloured, a label
//! and the tag name staying uncoloured, tokens ordered and disjoint), failure
//! (malformed source produces a bounded, panic-free, deterministic answer; an
//! unresolved link produces no token), and cleanup (repeated calls are
//! identical, the `resultId` follows the text, and a `didChange`, a `didClose`
//! and an SDK reload never serve the previous target).

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::routing::document_semantic_tokens;
use arkts_lsp::features::semantic_tokens::{legend, semantic_tokens};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of, offset_of_any, position_at};
use arkts_lsp_test_support::sdk_fixture::{Materialized, SdkFixture};
use arkts_lsp_test_support::snapshot::{empty_project, snapshot_for};
use lsp_types::{SemanticTokenModifier, SemanticTokenType, SemanticTokensResult};

const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

/// One decoded token, in the protocol's own coordinate system.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    line: u32,
    start: u32,
    end: u32,
    token_type: SemanticTokenType,
    modifiers: Vec<SemanticTokenModifier>,
}

/// Decode the wire form back into absolute per-token coordinates, through the
/// legend the capability advertises (so a bad index is a panic here, never a
/// silently wrong colour).
fn decode(result: &SemanticTokensResult) -> Vec<Token> {
    let SemanticTokensResult::Tokens(tokens) = result else {
        panic!("the full request answers the Tokens form");
    };
    let legend = legend();
    let mut line = 0u32;
    let mut start = 0u32;
    tokens
        .data
        .iter()
        .map(|token| {
            line += token.delta_line;
            start = if token.delta_line == 0 {
                start + token.delta_start
            } else {
                token.delta_start
            };
            let modifiers = legend
                .token_modifiers
                .iter()
                .enumerate()
                .filter(|(index, _)| token.token_modifiers_bitset & (1 << index) != 0)
                .map(|(_, modifier)| modifier.clone())
                .collect();
            Token {
                line,
                start,
                end: start + token.length,
                token_type: legend.token_types[token.token_type as usize].clone(),
                modifiers,
            }
        })
        .collect()
}

/// The tokens of one inline source, in an in-memory project.
fn tokens_for(source: &str) -> (AnalysisSnapshot, Vec<Token>) {
    let snapshot = snapshot_for(empty_project("semantic-tokens"), URI, source);
    let result = semantic_tokens(&snapshot, URI).expect("the open document answers");
    (snapshot, decode(&result))
}

/// Every token whose span is exactly the `occurrence`-th whole-word `needle`.
fn at<'a>(tokens: &'a [Token], source: &str, needle: &str, occurrence: usize) -> &'a Token {
    let start = offset_of(source, needle, occurrence);
    let position = position_at(source, start);
    let end = position_at(source, start + needle.len());
    tokens
        .iter()
        .find(|token| {
            token.line == position.line
                && token.start == position.character
                && token.end == end.character
        })
        .unwrap_or_else(|| {
            panic!(
                "no token at `{needle}` #{occurrence} ({:?}..{:?}); tokens: {tokens:?}",
                position, end
            )
        })
}

fn kinds(tokens: &[Token]) -> Vec<&SemanticTokenType> {
    tokens.iter().map(|token| &token.token_type).collect()
}

// ---------------------------------------------------------------------------
// Success: every required kind, and the type/value split
// ---------------------------------------------------------------------------

/// A declaration token of each required kind carries its own identity, and a
/// name declared once in each TypeScript space colours by the space the
/// occurrence occupies — the acceptance's "same name as type/value".
#[test]
fn declarations_and_the_type_value_split_colour_by_identity() {
    let source = concat!(
        "namespace Geo { export const at = 1; }\n",
        "interface Shape { w: number }\n",
        "const Shape = 1;\n",
        "class Box { m(height: number): number { return height; } }\n",
        "enum Color { Red, Green = 2 }\n",
        "type Alias = number;\n",
        "function pick<T>(item: T): T { return item; }\n",
        "let typed: Shape;\n",
        "let valued = Shape;\n",
    );
    let (_snapshot, tokens) = tokens_for(source);

    // The namespace, interface, variable, class, method, parameter, enum,
    // enum member, type alias, function and type parameter declarations.
    assert_eq!(
        at(&tokens, source, "Geo", 0).token_type,
        SemanticTokenType::NAMESPACE
    );
    assert_eq!(
        at(&tokens, source, "Shape", 0).token_type,
        SemanticTokenType::INTERFACE
    );
    assert_eq!(
        at(&tokens, source, "Shape", 1).token_type,
        SemanticTokenType::VARIABLE
    );
    assert_eq!(
        at(&tokens, source, "Box", 0).token_type,
        SemanticTokenType::CLASS
    );
    assert_eq!(
        at(&tokens, source, "m", 0).token_type,
        SemanticTokenType::METHOD
    );
    assert_eq!(
        at(&tokens, source, "height", 0).token_type,
        SemanticTokenType::PARAMETER
    );
    assert_eq!(
        at(&tokens, source, "Color", 0).token_type,
        SemanticTokenType::ENUM
    );
    assert_eq!(
        at(&tokens, source, "Red", 0).token_type,
        SemanticTokenType::ENUM_MEMBER
    );
    assert_eq!(
        at(&tokens, source, "Alias", 0).token_type,
        SemanticTokenType::TYPE
    );
    assert_eq!(
        at(&tokens, source, "pick", 0).token_type,
        SemanticTokenType::FUNCTION
    );
    assert_eq!(
        at(&tokens, source, "T", 0).token_type,
        SemanticTokenType::TYPE_PARAMETER
    );
    // Every declaration token carries `declaration`.
    for (needle, occurrence) in [
        ("Geo", 0),
        ("Shape", 0),
        ("Box", 0),
        ("m", 0),
        ("height", 0),
        ("Color", 0),
        ("Red", 0),
        ("Alias", 0),
        ("pick", 0),
        ("T", 0),
    ] {
        assert!(
            at(&tokens, source, needle, occurrence)
                .modifiers
                .contains(&SemanticTokenModifier::DECLARATION),
            "`{needle}` #{occurrence} is a declaration"
        );
    }

    // `let typed: Shape` is a *type* occurrence and resolves the interface;
    // `Shape` in `const Shape = 1`'s initializer is a *value* occurrence and
    // resolves the const. The two uses never share a colour.
    let typed = at(&tokens, source, "Shape", 2);
    assert_eq!(typed.token_type, SemanticTokenType::INTERFACE);
    assert!(
        !typed
            .modifiers
            .contains(&SemanticTokenModifier::DECLARATION),
        "a use is not a declaration"
    );
    assert_eq!(
        at(&tokens, source, "Shape", 3).token_type,
        SemanticTokenType::VARIABLE
    );
}

/// A type body's data member is a property and its callable member a method; a
/// member position (`this.kept`) is a property, while `kept` read bare stays
/// uncoloured (members are not lexical bindings).
#[test]
fn member_declarations_and_member_positions_are_properties() {
    let source = concat!(
        "class Keeper {\n",
        "  kept: number = 0\n",
        "  keep(): number {\n",
        "    return this.kept;\n",
        "  }\n",
        "}\n",
    );
    let (_snapshot, tokens) = tokens_for(source);
    assert_eq!(
        at(&tokens, source, "kept", 0).token_type,
        SemanticTokenType::PROPERTY
    );
    assert_eq!(
        at(&tokens, source, "keep", 0).token_type,
        SemanticTokenType::METHOD
    );
    let this_member = at(&tokens, source, "kept", 1);
    assert_eq!(this_member.token_type, SemanticTokenType::PROPERTY);
    assert!(
        !this_member
            .modifiers
            .contains(&SemanticTokenModifier::DECLARATION)
    );
}

/// An ArkTS `struct` (an ArkUI component declaration) colours as a class, and
/// its `build` member is a method.
#[test]
fn an_arkui_struct_is_a_class_and_its_build_is_a_method() {
    let source = concat!(
        "@Entry\n",
        "@Component\n",
        "struct Index {\n",
        "  @State count: number = 0\n",
        "  build() {\n",
        "    this.count = this.count + 1\n",
        "  }\n",
        "}\n",
    );
    let (_snapshot, tokens) = tokens_for(source);
    assert_eq!(
        at(&tokens, source, "Index", 0).token_type,
        SemanticTokenType::CLASS
    );
    assert_eq!(
        at(&tokens, source, "build", 0).token_type,
        SemanticTokenType::METHOD
    );
    assert_eq!(
        at(&tokens, source, "count", 0).token_type,
        SemanticTokenType::PROPERTY
    );
}

// ---------------------------------------------------------------------------
// Boundary
// ---------------------------------------------------------------------------

/// A non-BMP character before an identifier is one UTF-16 code unit short of a
/// `char` count; the token's `character` and `length` are code units, not
/// scalar values or bytes.
#[test]
fn utf16_columns_and_lengths_are_code_units() {
    let source = "const smiley = '\u{1F600}'; const after = 1;\n";
    let (_snapshot, tokens) = tokens_for(source);
    // `after` follows the astral character, so its column counts the
    // surrogate pair as two units: compute the expected column from the text.
    let start = offset_of(source, "after", 0);
    let expected = position_at(source, start);
    let token = at(&tokens, source, "after", 0);
    assert_eq!(
        (token.line, token.start),
        (expected.line, expected.character),
        "the column is UTF-16, so the astral character counts twice"
    );
    assert_eq!(
        token.end - token.start,
        5,
        "the length is the code-unit count"
    );
}

/// An unbound type reference is still a type; an unbound value reference, a
/// reserved word, and a string literal are uncoloured.
#[test]
fn unproven_value_positions_reserved_words_and_strings_stay_uncoloured() {
    let source = "let known: Missing;\nconst stray = mystery;\nconst word = 'mystery';\n";
    let (_snapshot, tokens) = tokens_for(source);
    assert_eq!(
        at(&tokens, source, "Missing", 0).token_type,
        SemanticTokenType::TYPE,
        "a type position is a type even when nothing declares it"
    );
    for (needle, occurrence) in [("mystery", 0), ("mystery", 1), ("const", 0), ("let", 0)] {
        let position = position_at(source, offset_of(source, needle, occurrence));
        assert!(
            !tokens
                .iter()
                .any(|token| token.line == position.line && token.start == position.character),
            "`{needle}` #{occurrence} must not be coloured"
        );
    }
}

// ---------------------------------------------------------------------------
// Failure and cleanup
// ---------------------------------------------------------------------------

/// Malformed source produces a bounded, panic-free answer, every token inside
/// the document, and repeated calls are identical.
#[test]
fn malformed_source_is_bounded_and_deterministic() {
    let source = concat!(
        "interface Broken { let ;;;\n",
        "class { m( { return this. ;\n",
        "function f<T extends { x: T\n",
        "const = ;\n",
    );
    let snapshot = snapshot_for(empty_project("semantic-tokens"), URI, source);
    let first = semantic_tokens(&snapshot, URI).expect("malformed source still answers");
    let second = semantic_tokens(&snapshot, URI).expect("repeated call answers");
    assert_eq!(first, second, "the answer is deterministic");
    let tokens = decode(&first);
    let lines: Vec<&str> = source.lines().collect();
    for token in &tokens {
        let line = lines
            .get(token.line as usize)
            .unwrap_or_else(|| panic!("token {token:?} is past the document"));
        assert!(
            (token.start as usize) < line.chars().count().max(1)
                && (token.end as usize) <= line.encode_utf16().count(),
            "token {token:?} escapes its line"
        );
    }
    assert!(
        !kinds(&tokens).is_empty(),
        "recovery still colours the declarations it can prove"
    );
}

/// A document the snapshot does not hold answers `None` (the protocol's
/// `null`), never a fabricated empty result.
#[test]
fn an_unknown_document_answers_none() {
    let snapshot = snapshot_for(empty_project("semantic-tokens"), URI, "const a = 1;\n");
    assert!(semantic_tokens(&snapshot, "file:///workspace/project/other.ets").is_none());
}

// ---------------------------------------------------------------------------
// JSDoc inline links
// ---------------------------------------------------------------------------

/// The token that *starts* at byte `offset` of `source`, or `None` when
/// nothing is coloured there.
///
/// A qualified link target (`Keeper.kept`) is one token covering the whole
/// target, so the positive assertions cannot use [`at`], which demands the
/// token's span equal the needle's own.
fn token_at_offset<'a>(tokens: &'a [Token], source: &str, offset: usize) -> Option<&'a Token> {
    let position = position_at(source, offset);
    tokens
        .iter()
        .find(|token| token.line == position.line && token.start == position.character)
}

/// [`token_at_offset`] at the `occurrence`-th whole-word `needle`.
fn starting_at<'a>(
    tokens: &'a [Token],
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<&'a Token> {
    token_at_offset(tokens, source, offset_of(source, needle, occurrence))
}

/// [`starting_at`], failing with the whole token set when nothing is coloured.
fn coloured<'a>(tokens: &'a [Token], source: &str, needle: &str, occurrence: usize) -> &'a Token {
    starting_at(tokens, source, needle, occurrence).unwrap_or_else(|| {
        panic!("no token starts at `{needle}` #{occurrence}; tokens: {tokens:?}")
    })
}

/// Every decoded token is in document order and no two overlap on a line —
/// the protocol's own requirement on the `data` array.
fn assert_ordered_and_disjoint(tokens: &[Token]) {
    let mut previous: Option<&Token> = None;
    for token in tokens {
        if let Some(previous) = previous {
            let ordered = (previous.line, previous.start) < (token.line, token.start);
            assert!(
                ordered,
                "{previous:?} and {token:?} are not in document order"
            );
            if previous.line == token.line {
                assert!(
                    previous.end <= token.start,
                    "{previous:?} overlaps {token:?}"
                );
            }
        }
        previous = Some(token);
    }
}

/// One file whose whole declaration surface is linked from its first doc
/// comment: the kind every link target can take, plus the shapes that must
/// stay uncoloured.
const LINKED: &str = concat!(
    "/**\n",
    " * {@link localName} {@link Geo} {@link Keeper} {@link Keeper.kept}\n",
    " * {@link Keeper.keep} {@link Color} {@link Color.Red} {@link Alias}\n",
    " * {@link Shape} {@link pick} {@link https://example.com/x|docs}\n",
    " * {@link javascript:alert(1)} {@link ./nope:thing} {@link mystery}\n",
    " */\n",
    "namespace Geo { export const at = 1; }\n",
    "class Keeper {\n",
    "  kept: number = 0\n",
    "  keep(): number { return this.kept; }\n",
    "}\n",
    "enum Color { Red }\n",
    "type Alias = number;\n",
    "interface Shape { w: number }\n",
    "function pick(): number { return 1; }\n",
    "const localName = 1;\n",
    "export const page = 1;\n",
);

/// A resolved link target is coloured by the kind of the declaration it names,
/// through the same table the declaration's own token uses; the qualifier of a
/// member target is part of the one span the model anchors on.
#[test]
fn a_resolved_link_target_takes_its_declaration_kind() {
    let (_snapshot, tokens) = tokens_for(LINKED);
    assert_ordered_and_disjoint(&tokens);

    for (target, occurrence, expected, units) in [
        ("localName", 0, SemanticTokenType::VARIABLE, 9),
        ("Geo", 0, SemanticTokenType::NAMESPACE, 3),
        ("Keeper", 0, SemanticTokenType::CLASS, 6),
        ("Keeper.kept", 0, SemanticTokenType::PROPERTY, 11),
        ("Keeper.keep", 0, SemanticTokenType::FUNCTION, 11),
        ("Color", 0, SemanticTokenType::ENUM, 5),
        ("Color.Red", 0, SemanticTokenType::ENUM_MEMBER, 9),
        ("Alias", 0, SemanticTokenType::TYPE, 5),
        ("Shape", 0, SemanticTokenType::INTERFACE, 5),
        ("pick", 0, SemanticTokenType::FUNCTION, 4),
    ] {
        let token = coloured(&tokens, LINKED, target, occurrence);
        let position = position_at(LINKED, offset_of(LINKED, target, occurrence));
        assert_eq!(token.token_type, expected, "`{target}` is {expected:?}");
        assert_eq!(
            (token.start, token.end - token.start),
            (position.character, units),
            "`{target}` is exactly its own target span"
        );
        assert!(
            !token
                .modifiers
                .contains(&SemanticTokenModifier::DECLARATION),
            "a link target is a reference, not the declaration itself: {token:?}"
        );
        assert!(
            !token
                .modifiers
                .contains(&SemanticTokenModifier::DEFAULT_LIBRARY),
            "a project declaration is not an SDK one: {token:?}"
        );
    }

    // The declarations themselves keep their own tokens, `declaration` and all:
    // the link projection adds tokens and never replaces the classifier's.
    for (needle, occurrence, expected) in [
        ("Keeper", 3, SemanticTokenType::CLASS),
        ("Color", 2, SemanticTokenType::ENUM),
        ("page", 0, SemanticTokenType::VARIABLE),
    ] {
        let token = at(&tokens, LINKED, needle, occurrence);
        assert_eq!(token.token_type, expected);
        assert!(
            token
                .modifiers
                .contains(&SemanticTokenModifier::DECLARATION),
            "{needle} #{occurrence} is still a declaration: {token:?}"
        );
    }
}

/// A URL, a refused scheme, an unresolved name and the parts of a resolved tag
/// that name nothing take no colour; the tag name and the display label stay
/// comment text.
#[test]
fn unresolved_links_labels_and_tag_names_stay_uncoloured() {
    let (_snapshot, tokens) = tokens_for(LINKED);
    for (needle, occurrence) in [
        // A URL is a link, but never a symbol target; its label is display
        // text, not a name.
        ("https", 0),
        ("docs", 0),
        // A scheme the model refuses to read as a symbol target.
        ("javascript", 0),
        // A module that resolves nowhere, and a name that declares nothing.
        ("nope", 0),
        ("thing", 0),
        ("mystery", 0),
        // The tag name itself is neither the module nor the symbol part.
        ("link", 0),
    ] {
        assert!(
            starting_at(&tokens, LINKED, needle, occurrence).is_none(),
            "`{needle}` #{occurrence} must not be coloured: {:?}",
            starting_at(&tokens, LINKED, needle, occurrence)
        );
    }
}

/// The three tags and a custom label all colour the target, an ordinary
/// `/* … */` comment and a string that spells a tag contribute nothing, and a
/// damaged tag and an unknown tag name are absent rather than guessed.
#[test]
fn every_tag_kind_colours_the_target_and_damaged_tags_do_not() {
    let source = concat!(
        "const name = 1;\n",
        "/**\n",
        " * {@link name}\n",
        " * {@linkcode name|docs}\n",
        " * {@linkplain name}\n",
        " * {@link} {@link } {@linkname} {@link broken\n",
        " */\n",
        "/* {@link name} */\n",
        "const text = '{@link name}';\n",
    );
    let (_snapshot, tokens) = tokens_for(source);
    assert_ordered_and_disjoint(&tokens);

    // One token per well-formed tag: the tag name, the label and the damaged
    // and unknown forms add nothing.
    let documentation_lines = [2u32, 3, 4];
    let linked: Vec<&Token> = tokens
        .iter()
        .filter(|token| documentation_lines.contains(&token.line))
        .collect();
    assert_eq!(
        linked.len(),
        3,
        "three tags, three target tokens: {linked:?}"
    );
    for (occurrence, tag) in [(1, "link"), (2, "linkcode"), (3, "linkplain")] {
        let token = coloured(&tokens, source, "name", occurrence);
        assert_eq!(
            token.token_type,
            SemanticTokenType::VARIABLE,
            "the `{tag}` tag colours its target"
        );
    }
    // The label of the `linkcode` tag is display text, and the ordinary comment
    // and the string spell the same tag but are not documentation.
    for (needle, occurrence) in [("docs", 0), ("name", 4), ("name", 5)] {
        assert!(
            starting_at(&tokens, source, needle, occurrence).is_none(),
            "`{needle}` #{occurrence} must not be coloured"
        );
    }
}

/// A link target on a later line of a CRLF comment, after a non-BMP prefix and
/// beside an adjacent tag, is emitted with UTF-16 columns and never through the
/// line terminator.
#[test]
fn link_targets_use_utf16_columns_and_never_cross_a_crlf_break() {
    let source = concat!(
        "const 名称 = 1;\r\n",
        "/**\r\n",
        " * 前缀\u{1F600}{@link 名称}{@linkcode 名称|标签}\r\n",
        " * {@linkplain 名称}\r\n",
        " */\r\n",
        "export const after = 1;\r\n",
    );
    let (_snapshot, tokens) = tokens_for(source);
    assert_ordered_and_disjoint(&tokens);

    // The absolute columns are the point: the `前缀😀` prefix is six UTF-16
    // units, so the first target starts at column 14, the adjacent second at
    // column 28, and the third on the next line at column 15.
    for (occurrence, line, start) in [(1u32, 2u32, 14u32), (2, 2, 28), (3, 3, 15)] {
        let token = coloured(&tokens, source, "名称", occurrence as usize);
        assert_eq!(token.token_type, SemanticTokenType::VARIABLE);
        assert_eq!(
            (token.line, token.start, token.end - token.start),
            (line, start, 2),
            "`名称` #{occurrence} is two UTF-16 units at its own column"
        );
    }
    // The label of the second tag is display text.
    assert!(starting_at(&tokens, source, "标签", 0).is_none());
    // No token may include a `\r`: a line's own text excludes its terminator.
    for token in &tokens {
        let line = source.lines().nth(token.line as usize).unwrap_or("");
        assert!(
            (token.end as usize) <= line.encode_utf16().count(),
            "{token:?} reaches past its line's text"
        );
    }
}

/// A configuration document answers the explicit empty set even beside a source
/// document that has link targets. The empty set is the protocol policy owned by
/// `features::routing`; the source classifier itself
/// refuses a configuration document (it has no source parse).
#[test]
fn a_configuration_document_has_no_link_tokens() {
    let snapshot = snapshot_for(
        empty_project("semantic-tokens"),
        URI,
        "/** {@link localName} */\nconst localName = 1;\n",
    );
    let uri = "file:///workspace/project/entry/src/main/module.json5";
    let params = lsp_types::SemanticTokensParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: uri.parse().expect("a document uri"),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let result = document_semantic_tokens(&snapshot, &params)
        .expect("a configuration document answers the explicit empty set");
    let SemanticTokensResult::Tokens(tokens) = result else {
        panic!("the full request answers the Tokens form");
    };
    assert!(tokens.data.is_empty());
    assert_eq!(tokens.result_id, None);
    assert!(
        semantic_tokens(&snapshot, uri).is_none(),
        "the source classifier refuses a configuration document"
    );
}

// ---------------------------------------------------------------------------
// JSDoc inline links across files and over a loaded SDK
// ---------------------------------------------------------------------------

/// The SDK declaration the cross-file links resolve into: the shape every real
/// `@ohos.*` module declaration has — a namespace published through
/// `export default` — with links of its own, so an SDK declaration document is
/// a link-token source too.
const URI_DECL: &str = "\
/**
 * Uniform Resource Identifier.
 * {@link ./@ohos.uri:uri} is this namespace and {@link ./@ohos.uri:URI} its
 * interface.
 */
declare namespace uri {
  /**
   * The parsed URI.
   * {@link URI.toString} is this member.
   */
  interface URI {
    toString(): string;
  }
}
export default uri;
";

const URI_DECL_REL: &str = "openharmony/ets/api/@ohos.uri.d.ts";

/// The page whose comments link into the loaded SDK declaration and into
/// itself.
const LINKED_PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const LINKED_PAGE: &str = "\
/**
 * {@link ./@ohos.uri:uri} is the SDK namespace,
 * {@link ./@ohos.uri:URI} its interface, and {@link localName} this file's own
 * constant.
 */
export const localName = 1;
/**
 * A second comment links the qualified spelling:
 * {@link ./@ohos.uri:uri.URI|the qualified interface}.
 */
export const second = 2;
";

/// The module specifier both documents spell, and how long its module part is.
const MODULE_PART: &str = "./@ohos.uri";

/// One hermetic session: the materialized fixture, the recording provider every
/// read goes through, and the host that owns the published inputs.
struct LinkSession {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
    materialized: Materialized,
}

impl LinkSession {
    fn start() -> LinkSession {
        let fixture = SdkFixture::new()
            .sdk_file(URI_DECL_REL, URI_DECL)
            .project_file(LINKED_PAGE_REL, LINKED_PAGE);
        let materialized = fixture.materialize().expect("the fixture materializes");
        let io = materialized.mem_io();
        let project = Arc::new(
            ProjectModel::discover_with_error(&materialized.project_root)
                .expect("the fixture project discovers"),
        );
        let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the hermetic fixture preloads without failures: {:?}",
            load.report.failures
        );
        // The query under test sees only *published* inputs, so the declaration
        // the comments link into is published the way a request's preparation
        // gate publishes it — by a load, never by the query.
        host.load_reachable(&[materialized.sdk_path(URI_DECL_REL)]);
        LinkSession {
            host,
            io,
            materialized,
        }
    }

    fn page_path(&self) -> PathBuf {
        self.materialized.path(LINKED_PAGE_REL)
    }

    fn uri_decl_path(&self) -> PathBuf {
        self.materialized.sdk_path(URI_DECL_REL)
    }

    /// The decoded tokens of one document of the host's current snapshot.
    fn tokens(&self, uri: &str) -> Vec<Token> {
        let snapshot = self.host.snapshot();
        let result = semantic_tokens(&snapshot, uri).expect("the document answers");
        decode(&result)
    }
}

/// A project comment's links resolve into the loaded SDK declaration: the
/// module part is a namespace, the symbol part takes the SDK declaration's own
/// kind, and both carry `defaultLibrary`; a link to this file's own declaration
/// stays a project token.
#[test]
fn links_into_a_loaded_sdk_declaration_carry_its_kind_and_modifier() {
    let session = LinkSession::start();
    let tokens = session.tokens(&path_to_uri(&session.page_path()));
    assert_ordered_and_disjoint(&tokens);

    let module_start = offset_of_any(LINKED_PAGE, "./@ohos.uri:uri", 0);
    let module_token = token_at_offset(&tokens, LINKED_PAGE, module_start)
        .expect("the module part of a resolved target is coloured");
    assert_eq!(module_token.token_type, SemanticTokenType::NAMESPACE);
    assert_eq!(
        module_token.end - module_token.start,
        MODULE_PART.len() as u32,
        "the module token is the specifier, not the whole target"
    );
    assert!(
        module_token
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY),
        "{module_token:?}"
    );

    let symbol_start = module_start + MODULE_PART.len() + 1;
    let symbol = token_at_offset(&tokens, LINKED_PAGE, symbol_start)
        .expect("the symbol part of a resolved target is coloured");
    assert_eq!(
        symbol.token_type,
        SemanticTokenType::NAMESPACE,
        "`uri` is the SDK namespace declaration"
    );
    assert_eq!(symbol.end - symbol.start, 3);
    assert!(
        symbol
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY),
        "an SDK target is visually distinct: {symbol:?}"
    );

    for (target, expected, units) in [
        ("./@ohos.uri:URI", SemanticTokenType::INTERFACE, 3),
        ("./@ohos.uri:uri.URI", SemanticTokenType::INTERFACE, 7),
    ] {
        let start = offset_of_any(LINKED_PAGE, target, 0) + MODULE_PART.len() + 1;
        let token = token_at_offset(&tokens, LINKED_PAGE, start)
            .unwrap_or_else(|| panic!("no token for {target}; tokens: {tokens:?}"));
        assert_eq!(token.token_type, expected, "{target}");
        assert_eq!(token.end - token.start, units, "{target}");
    }

    // A link to the page's own constant is a project declaration: the SDK
    // modifier must not leak onto it.
    let local = token_at_offset(
        &tokens,
        LINKED_PAGE,
        offset_of_any(LINKED_PAGE, "{@link localName}", 0) + "{@link ".len(),
    )
    .expect("the same-file link is coloured");
    assert_eq!(local.token_type, SemanticTokenType::VARIABLE);
    assert!(
        !local
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY)
    );
}

/// A loaded SDK declaration document colours the links in its own comments: the
/// module and symbol parts, an unqualified member of its own namespace, and its
/// declaration tokens beside them.
#[test]
fn a_loaded_sdk_declaration_colours_its_own_comments() {
    let session = LinkSession::start();
    let tokens = session.tokens(&path_to_uri(&session.uri_decl_path()));
    assert_ordered_and_disjoint(&tokens);

    let namespace_start = offset_of_any(URI_DECL, "./@ohos.uri:uri", 0);
    let module_token = token_at_offset(&tokens, URI_DECL, namespace_start)
        .expect("the module part is coloured in the SDK document");
    assert_eq!(module_token.token_type, SemanticTokenType::NAMESPACE);
    let symbol = token_at_offset(&tokens, URI_DECL, namespace_start + MODULE_PART.len() + 1)
        .expect("the symbol part is coloured in the SDK document");
    assert_eq!(symbol.token_type, SemanticTokenType::NAMESPACE);
    assert!(
        symbol
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY)
    );

    let interface_start = offset_of_any(URI_DECL, "./@ohos.uri:URI", 0);
    let interface = token_at_offset(&tokens, URI_DECL, interface_start + MODULE_PART.len() + 1)
        .expect("the interface target is coloured");
    assert_eq!(interface.token_type, SemanticTokenType::INTERFACE);

    let member = token_at_offset(
        &tokens,
        URI_DECL,
        offset_of_any(URI_DECL, "URI.toString", 0),
    )
    .expect("a local member link is coloured");
    assert_eq!(member.token_type, SemanticTokenType::FUNCTION);
    assert_eq!(member.end - member.start, "URI.toString".len() as u32);
    assert!(
        member
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY)
    );

    // The declaration's own tokens are untouched by the link projection.
    let declared = at(&tokens, URI_DECL, "URI", 3);
    assert_eq!(declared.token_type, SemanticTokenType::INTERFACE);
    assert!(
        declared
            .modifiers
            .contains(&SemanticTokenModifier::DECLARATION)
    );
}

/// A `didChange` that replaces the linking comment never serves the previous
/// target: the answer follows the new text.
#[test]
fn an_edited_page_never_serves_the_previous_link_target() {
    let mut session = LinkSession::start();
    let page = session.page_path();
    let uri = path_to_uri(&page);
    let before = session.tokens(&uri);
    assert!(
        before
            .iter()
            .any(|token| token.token_type == SemanticTokenType::NAMESPACE),
        "the fixture's links are coloured to begin with: {before:?}"
    );

    // The client's own didChange shape: the same overlay re-opened with a text
    // whose comments carry no link.
    session.host.open(Document::from_path(
        uri.clone(),
        &page,
        2,
        "export const page = 1;\n",
    ));
    let after = session.tokens(&uri);
    assert!(
        after
            .iter()
            .all(|token| token.token_type != SemanticTokenType::NAMESPACE),
        "the replaced comment leaves no link token behind: {after:?}"
    );
    assert_ordered_and_disjoint(&after);
}

/// A closed overlay that no published input holds answers `null` — while it is
/// open its links are coloured, and once closed neither they nor a fabricated
/// empty set answer for the document.
#[test]
fn a_closed_overlay_answers_null_and_keeps_no_link_tokens() {
    let mut session = LinkSession::start();
    let scratch = session
        .materialized
        .project_root()
        .join("entry/src/main/ets/pages/Scratch.ets");
    let uri = path_to_uri(&scratch);
    let text = "/** {@link ./@ohos.uri:uri} and {@link scratch} */\nexport const scratch = 1;\n";
    session
        .host
        .open(Document::from_path(uri.clone(), &scratch, 1, text));
    let opened = session.tokens(&uri);
    assert!(
        opened
            .iter()
            .any(|token| token.token_type == SemanticTokenType::NAMESPACE),
        "the open overlay's link is coloured: {opened:?}"
    );

    assert!(session.host.close(&uri), "the overlay closes");
    assert!(
        semantic_tokens(&session.host.snapshot(), &uri).is_none(),
        "a document no input publishes answers null, not stale tokens"
    );
}

/// An SDK reload whose declaration no longer publishes the linked name leaves
/// no target behind: the previous resolution is never served, while a same-file
/// link keeps working.
#[test]
fn a_reloaded_sdk_declaration_never_serves_the_previous_link_target() {
    let mut session = LinkSession::start();
    let uri = path_to_uri(&session.page_path());
    assert!(
        session
            .tokens(&uri)
            .iter()
            .any(|token| token.token_type == SemanticTokenType::NAMESPACE)
    );

    // The reloaded declaration publishes `renamed` instead of `uri`.
    const RELOADED: &str =
        "declare namespace renamed { const still: number; }\nexport default renamed;\n";
    assert!(
        session.io.set_text(session.uri_decl_path(), RELOADED),
        "the SDK declaration is a registered input"
    );
    let project = Arc::new(
        ProjectModel::discover_with_error(&session.materialized.project_root)
            .expect("the fixture project rediscovers"),
    );
    let sdk = Arc::new(SdkModel::load(
        session.io.as_ref(),
        session.materialized.sdk_root.clone(),
    ));
    session
        .host
        .reload_project(project, sdk)
        .expect("the reload publishes");
    session.host.load_reachable(&[session.uri_decl_path()]);

    let after = session.tokens(&uri);
    assert!(
        after
            .iter()
            .all(|token| token.token_type != SemanticTokenType::NAMESPACE),
        "the previous SDK target is never served again: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|token| token.token_type == SemanticTokenType::VARIABLE),
        "a link into this file is unaffected by the SDK reload: {after:?}"
    );
}
