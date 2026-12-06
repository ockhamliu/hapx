//! Property-style evidence that the tolerant JSON/JSON5 tree is **total** and
//! **lossless** under the two edits an editor actually performs: truncation
//! (the caret at every position of a document being typed) and single-character
//! corruption (typing over, or deleting, one character).
//!
//! For a set of realistic HarmonyOS configuration documents this test parses
//! *every* byte prefix and *every* single-character deletion and replacement and
//! checks four invariants on each result:
//!
//! 1. **Lossless and contiguous.** Concatenating the token texts reconstructs
//!    the input exactly, the tokens tile `0..len` with no gap or overlap, and
//!    every token range is on a UTF-8 char boundary.
//! 2. **Nested and ordered.** Every node range is on a char boundary inside its
//!    parent, every token is inside the one node that owns it, and a node's
//!    child-node ranges are in source order and non-overlapping.
//! 3. **Covering.** The root node spans the whole input, so the safety net that
//!    catches unclaimed bytes really catches them.
//! 4. **Well-formed diagnostics.** Every `ConfigDiagnostic.range` is a
//!    non-inverted, in-bounds, char-boundary byte range.
//!
//! The corpus deliberately includes CJK, emoji, CRLF, single quotes, comments,
//! escapes, half-written strings and block comments, `\u` surrogate pairs,
//! `Infinity`/`NaN`, and deep nesting: these are the inputs where a byte- or
//! UTF-16-based implementation goes wrong.
//!
//! Nothing here asserts that a prefix *parses*; by construction most do not.
//! The claim under test is the weaker and more important one: the tree never
//! panics, never loses a byte, and never hands out a range a caller cannot
//! trust.

use arkts_lsp::config_lang::syntax::{Cst, CstElement};

/// Realistic-shaped documents plus the pathological spellings an editor
/// produces mid-keystroke. Each is small enough that visiting every prefix and
/// every one-character edit keeps the test in the hundreds of milliseconds.
const DOCUMENTS: &[&str] = &[
    // A project `build-profile.json5`.
    r#"{
  // hvigor project profile
  "app": {
    "signingConfigs": [],
    "products": [ { "name": 'default', "compatibleSdkVersion": "5.0.0(12)", } ],
  },
  "modules": [ { "name": "entry", "srcPath": "./entry" } ],
}"#,
    // A module `build-profile.json5` with a trailing comma and a bare key.
    r#"{
  apiType: 'stageMode',
  buildOption: { arkOptions: { runtimeOnly: {} }, },
  targets: [ { name: 'default', applyToProducts: ['default'] } ],
}"#,
    // An `oh-package.json5`.
    r#"{
  "name": "entry",
  "version": "1.0.0",
  "description": "Please describe the basic information.",
  "main": "",
  "dependencies": { "@ohos/hypium": "1.0.19", },
  "dynamicDependencies": {},
}"#,
    // A Stage-model `module.json5`.
    r#"{
  "module": {
    "name": "entry",
    "type": "entry",
    "deviceTypes": ["phone", "tablet"],
    "abilities": [
      { "name": "EntryAbility", "srcEntry": "./ets/entryability/EntryAbility.ets" },
    ],
    "requestPermissions": [ { "name": "ohos.permission.INTERNET" } ],
  },
}"#,
    // An `element/string.json` resource document.
    r#"{
  "string": [
    { "name": "app_name", "value": "Hello" },
    { "name": "module_desc", "value": "A module with a \n newline and a \" quote" },
  ],
}"#,
    // CJK keys and values, CRLF line endings.
    "{\r\n  \"键\": \"值\",\r\n  \"嵌套\": { \"列表\": [1, 2, 3] },\r\n}",
    // Emoji, astral characters, and escapes that decode to one character.
    r#"{"emoji":"😀🦀","escaped":"\ud83d\ude00","hex":"\x41","braced":"\u{1F600}"}"#,
    // Single quotes, line and block comments, line continuations.
    "{ // leading comment\n  a: 'it\\'s fine', /* inline */ b: 'line\\\ncontinued',\n}",
    // An unterminated single-quoted string.
    "{ \"a\": 'never closed",
    // An unterminated block comment.
    "{\n  \"a\": 1,\n  /* this comment never ends",
    // Numbers in every JSON5 spelling, including non-finite ones.
    "{ a: .5, b: 5., c: +1, d: -1e-3, e: 0xFF, f: -0X10, g: Infinity, h: -Infinity, i: NaN }",
    // Deep nesting, so the depth budget path is exercised by prefixes too.
    "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[1]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]",
    // A grab bag of corruption bait: stray punctuation, lone signs, a lone dot,
    // a surrogate pair cut apart, and BOM-free trivia.
    "{ ) ( ] } : , + - . ... , , \\u \\ud83d \\ude00 \"\\u12\" 'x",
    // Non-ASCII whitespace-adjacent content and a string ending at EOF.
    "{\"trailing\": \"unterminated at EOF",
];

/// Every invariant the tree must satisfy for `parsed`, whatever its content.
fn check_invariants(parsed: &str) {
    let tree = Cst::parse(parsed);
    let len = parsed.len();

    // 1. The token stream is lossless, contiguous and on char boundaries.
    let mut rebuilt = String::with_capacity(len);
    let mut expected = 0usize;
    for token in tree.tokens() {
        let start = usize::from(token.range.start());
        let end = usize::from(token.range.end());
        assert_eq!(
            start, expected,
            "a gap or overlap for {token:?} in {parsed:?}"
        );
        assert!(
            parsed.is_char_boundary(start) && parsed.is_char_boundary(end),
            "token {token:?} is not on a char boundary in {parsed:?}"
        );
        assert!(start <= end, "inverted token {token:?} in {parsed:?}");
        rebuilt.push_str(&parsed[token.range]);
        expected = end;
    }
    assert_eq!(expected, len, "the token stream does not cover {parsed:?}");
    assert_eq!(rebuilt, parsed, "the token stream is lossy for {parsed:?}");

    // 2. Node ranges nest, lie on char boundaries, and are ordered.
    let mut owner: Vec<Option<usize>> = vec![None; tree.tokens().len()];
    for (index, node) in tree.nodes().iter().enumerate() {
        let start = usize::from(node.range.start());
        let end = usize::from(node.range.end());
        assert!(start <= end, "inverted node {index} in {parsed:?}");
        assert!(end <= len, "node {index} escapes {parsed:?}");
        assert!(
            parsed.is_char_boundary(start) && parsed.is_char_boundary(end),
            "node {index} is not on a char boundary in {parsed:?}"
        );
        if let Some(parent) = node.parent {
            let parent = tree.node(parent).range;
            assert!(
                parent.start() <= node.range.start() && node.range.end() <= parent.end(),
                "node {index} escapes its parent in {parsed:?}"
            );
        }
        let mut child_nodes: Vec<(usize, usize)> = Vec::new();
        for element in node.children.iter() {
            match element {
                CstElement::Token(id) => {
                    let token = tree.tokens()[id.index()];
                    assert!(
                        node.range.start() <= token.range.start()
                            && token.range.end() <= node.range.end(),
                        "token {token:?} escapes its owner in {parsed:?}"
                    );
                    assert!(
                        owner[id.index()].replace(index).is_none(),
                        "token {} is owned twice in {parsed:?}",
                        id.index()
                    );
                }
                CstElement::Node(id) => {
                    let range = tree.node_range(*id);
                    child_nodes.push((usize::from(range.start()), usize::from(range.end())));
                }
            }
        }
        for pair in child_nodes.windows(2) {
            assert!(
                pair[0].1 <= pair[1].0,
                "child nodes of {index} are out of order in {parsed:?}"
            );
        }
    }
    for (index, owner) in owner.iter().enumerate() {
        assert!(
            owner.is_some(),
            "token {index} has no owning node in {parsed:?}"
        );
    }

    // 3. The root covers the input: the losslessness safety net worked.
    let root = tree.node_range(tree.root());
    assert_eq!(
        (usize::from(root.start()), usize::from(root.end())),
        (0, len),
        "the root does not span {parsed:?}"
    );

    // 4. Diagnostics carry usable ranges.
    for diagnostic in tree.errors() {
        let start = usize::from(diagnostic.range.start());
        let end = usize::from(diagnostic.range.end());
        assert!(
            start <= end,
            "inverted diagnostic {} in {parsed:?}",
            diagnostic.code
        );
        assert!(
            end <= len,
            "diagnostic {} is out of bounds in {parsed:?}",
            diagnostic.code
        );
        assert!(
            parsed.is_char_boundary(start) && parsed.is_char_boundary(end),
            "diagnostic {} is not on a char boundary in {parsed:?}",
            diagnostic.code
        );
    }
}

/// Parse every prefix that ends on a char boundary.
fn check_every_prefix(text: &str) {
    for end in 0..=text.len() {
        if !text.is_char_boundary(end) {
            continue;
        }
        check_invariants(&text[..end]);
    }
}

/// Parse every single-character deletion and replacement.
///
/// A "single-byte" edit only has a meaning where the byte is a whole char, so
/// the sound generalization is one *character*: for ASCII that is one byte, and
/// for CJK/emoji it is the whole scalar. Producing invalid UTF-8 is impossible
/// in a `String`, so byte-level corruption of a multi-byte char is not a
/// reachable editor state anyway.
fn check_every_single_character_edit(text: &str) {
    for (index, character) in text.char_indices() {
        let tail = index + character.len_utf8();
        let mut deleted = String::with_capacity(text.len());
        deleted.push_str(&text[..index]);
        deleted.push_str(&text[tail..]);
        check_invariants(&deleted);

        let mut replaced = String::with_capacity(text.len());
        replaced.push_str(&text[..index]);
        replaced.push('x');
        replaced.push_str(&text[tail..]);
        check_invariants(&replaced);
    }
}

#[test]
fn every_prefix_of_a_realistic_document_is_total_and_lossless() {
    for document in DOCUMENTS {
        check_every_prefix(document);
    }
}

#[test]
fn every_single_character_deletion_and_replacement_is_total_and_lossless() {
    for document in DOCUMENTS {
        check_every_single_character_edit(document);
    }
}

#[test]
fn the_corpus_exercises_the_spellings_it_claims_to() {
    // A guard against the corpus silently losing its edge cases: if one of
    // these spellings stops being present, the property above only proves
    // something weaker than it says.
    let all = DOCUMENTS.join("\n");
    for needle in [
        "键", "😀", "\r\n", "//", "/*", "\\u", "Infinity", "NaN", "0xFF", ".5",
    ] {
        assert!(all.contains(needle), "the corpus lost {needle:?}");
    }
    assert!(
        DOCUMENTS.iter().any(|document| document.contains('\'')),
        "the corpus lost a single-quoted string"
    );
}
