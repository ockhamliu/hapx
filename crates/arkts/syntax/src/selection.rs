//! Selection expansion and linked-editing pairs over the lossless CST.
//!
//! Both queries are local structure questions: which CST units hold a byte
//! offset, and which units are *provably* the same textual name. Neither reads a
//! file, a project or a protocol type, and neither ever searches the document
//! for text — the answers are node and token ranges the tree already delimits.
//!
//! # Selection chain
//!
//! [`selection_chain`] answers innermost unit first and the whole document last:
//! the token holding the offset, then every enclosing node's span, then the
//! root. The chain is *deduplicated by range* (the CST wraps a token in nodes
//! that sometimes cover exactly the same bytes, such as `IdentifierExpression`
//! over an identifier), so every answer's parent range strictly contains its
//! child.
//!
//! The trivia policy is fixed here:
//!
//! * a caret **on a token** starts the chain at that token;
//! * a caret in **whitespace, a comment or a shebang** starts at the smallest
//!   node that owns the trivia — trivia is never a selection unit of its own;
//! * the caret at the document's very end belongs to the last token, so
//!   `const a = 1;|` starts at `;` rather than at nothing;
//! * a recovered (`malformed`) tree walks exactly like a clean one: the chain
//!   follows whatever ancestors the parser built, and [`SELECTION_CHAIN_MAX`]
//!   bounds how many of them an answer carries.
//!
//! # Linked editing is not a second resolver
//!
//! The label pairing linked editing answers (a labelled statement and the
//! `break`/`continue` labels resolving to it) is **already** a fact of the
//! language server's label index, which `references` and `documentHighlight`
//! consume. A second implementation here would be free to drift from it — the
//! first draft of this module did exactly that and disagreed about a jump
//! nested in a function — so this crate deliberately owns the selection chain
//! only, and linked editing reads the one label index.
//!
//! The ArkUI DSL has no closing tags either — `Column() { … }` is a call with a
//! trailing block, not a `<Tag>…</Tag>` pair — so there is no tag-name pairing
//! for a selection-side resolver to add.

use super::green::{GreenElement, GreenNode};
use super::kind::SyntaxKind;
use super::tree::children_with_ranges;
use crate::text::{TextPosition, TextRange};

/// The deepest selection chain an answer carries, document included.
///
/// A selection chain is bounded because the parser builds unbounded nesting
/// (a member chain, and every recovered `Error` layer, adds a level); a client
/// has no use for an expansion thousands of levels deep, and the protocol
/// answer would carry all of it. When the real chain is longer, the innermost
/// [`SELECTION_CHAIN_MAX`] - 1 units are kept and the document is appended, so
/// the answer still starts at the caret's own unit and still ends at the whole
/// document.
pub const SELECTION_CHAIN_MAX: usize = 64;

/// The selection chain for byte `offset`: innermost unit first, document last.
///
/// `offset` past the end is clamped to the text end. Every adjacent pair
/// satisfies "parent strictly contains child", and no two entries carry the
/// same range. An empty document answers its single empty document range.
pub fn selection_chain(root: &GreenNode, offset: TextPosition) -> Vec<TextRange> {
    selection_chain_with_limit(root, offset, SELECTION_CHAIN_MAX)
}

/// [`selection_chain`] with the depth bound as a parameter, so the truncation
/// rule is testable without building a chain longer than the published bound.
fn selection_chain_with_limit(
    root: &GreenNode,
    offset: TextPosition,
    limit: usize,
) -> Vec<TextRange> {
    let offset = offset.min(root.text_len());
    let walk = descend(root, offset);
    let mut chain: Vec<TextRange> = Vec::new();
    if let Some((kind, range)) = walk.token
        && !kind.is_trivia()
    {
        chain.push(range);
    }
    // Innermost enclosing node first; the root's range is the document.
    chain.extend(walk.nodes.iter().rev().map(|(_, range)| *range));
    chain = deduplicated(chain);
    truncate_to(chain, limit.max(2))
}

/// Drop a range equal to the one just pushed, so a chain never repeats a span.
///
/// The walk is already ordered outermost-last, so an equal adjacent range is
/// the only duplication that can occur; keeping the first occurrence keeps the
/// innermost unit that owns exactly those bytes.
fn deduplicated(chain: Vec<TextRange>) -> Vec<TextRange> {
    let mut out: Vec<TextRange> = Vec::with_capacity(chain.len());
    for range in chain {
        if out.last() != Some(&range) {
            out.push(range);
        }
    }
    out
}

/// Keep the innermost `limit - 1` units and the document.
fn truncate_to(mut chain: Vec<TextRange>, limit: usize) -> Vec<TextRange> {
    if chain.len() <= limit {
        return chain;
    }
    let document = *chain.last().expect("a chain always ends at the document");
    chain.truncate(limit - 1);
    if chain.last() != Some(&document) {
        chain.push(document);
    }
    chain
}

/// The units a descent through the tree found for one offset.
struct Walk {
    /// Enclosing nodes, root first and the token's parent last.
    nodes: Vec<(GreenNode, TextRange)>,
    /// The token that holds the offset: its kind and absolute range.
    token: Option<(SyntaxKind, TextRange)>,
}

/// Descend from `root` to the deepest element holding `offset`.
///
/// The walk is iterative on a heap stack of path entries: the parser builds
/// chains thousands of nodes deep, and a recursive descent would overflow the
/// worker stack (the hazard `super::tree` documents for every walk).
fn descend(root: &GreenNode, offset: TextPosition) -> Walk {
    let mut nodes: Vec<(GreenNode, TextRange)> = Vec::new();
    let mut token = None;
    let mut current = root.clone();
    let mut current_range = TextRange::new(TextPosition::new(0), root.text_len());
    loop {
        let children = children_with_ranges(&current, current_range.start());
        let Some(index) = pick_child(&children, offset) else {
            nodes.push((current, current_range));
            break;
        };
        let range = children[index].1;
        let child_node = children[index].0.as_node().cloned();
        let child_token = children[index]
            .0
            .as_token()
            .map(|cst_token| cst_token.kind());
        match (child_node, child_token) {
            (Some(node), _) => {
                nodes.push((current, current_range));
                current = node;
                current_range = range;
            }
            (None, Some(kind)) => {
                token = Some((kind, range));
                nodes.push((current, current_range));
                break;
            }
            (None, None) => unreachable!("a green child is a node or a token"),
        }
    }
    Walk { nodes, token }
}

/// The child of one level that holds `offset`.
///
/// A child holds the offset when `start <= offset < end`: a caret exactly at a
/// token's end is at the *next* token's start, which is the boundary rule the
/// caret entry documents (`pick|(2)` names `(`).
///
/// The one exception is the end of the subtree, where no child starts: the
/// caret follows the last **significant** child, so the document's end resolves
/// to its last statement and then to that statement's last token, not to the
/// trailing newline. Trailing trivia is still never a selection unit, which is
/// the same rule the trivia policy applies mid-document.
fn pick_child(children: &[(GreenElement<'_>, TextRange)], offset: TextPosition) -> Option<usize> {
    for (index, (_, range)) in children.iter().enumerate() {
        if range.start() > offset {
            break;
        }
        if offset < range.end() {
            return Some(index);
        }
    }
    children
        .iter()
        .enumerate()
        .rev()
        .find(|(_, (element, range))| {
            range.end() <= offset
                && match element {
                    GreenElement::Node(_) => true,
                    GreenElement::Token(token) => !token.kind().is_trivia(),
                }
        })
        .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ParseConfig, parse_with_config};

    fn tree(source: &str) -> GreenNode {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        parsed.green
    }

    /// The chain as the source text each range covers — the readable form of a
    /// selection answer, and what the protocol projection shows a client.
    fn chain_texts<'a>(source: &'a str, offsets: &[usize]) -> Vec<Vec<&'a str>> {
        let root = tree(source);
        offsets
            .iter()
            .map(|offset| {
                selection_chain(
                    &root,
                    TextPosition::new(u32::try_from(*offset).expect("fits")),
                )
                .into_iter()
                .map(|range| {
                    &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
                })
                .collect()
            })
            .collect()
    }

    fn offset_of(source: &str, needle: &str) -> usize {
        source.find(needle).expect("needle")
    }

    /// Strict nesting is the chain's whole contract: each entry contains the
    /// next, and no two entries are the same span.
    fn assert_chain_properties(source: &str, chain: &[TextRange]) {
        assert!(!chain.is_empty(), "a chain is never empty");
        assert_eq!(
            chain.last(),
            Some(&TextRange::new(
                TextPosition::new(0),
                TextPosition::new(u32::try_from(source.len()).expect("fits"))
            )),
            "the chain ends at the document, whatever the caret's unit was"
        );
        for pair in chain.windows(2) {
            assert!(
                pair[1].start() <= pair[0].start() && pair[0].end() <= pair[1].end(),
                "child {pair:?} must lie inside its parent"
            );
            assert_ne!(pair[0], pair[1], "no duplicate range in the chain");
            assert!(
                pair[1].start() < pair[1].end(),
                "a non-empty parent is a real span: {pair:?}"
            );
        }
    }

    #[test]
    fn a_nested_expression_chain_climbs_token_expression_statement_item_document() {
        let source = "const total = alpha * beta;\n";
        let chains = chain_texts(source, &[offset_of(source, "beta")]);
        assert_eq!(
            chains[0],
            [
                "beta",
                "alpha * beta",
                "total = alpha * beta",
                "const total = alpha * beta;",
                "const total = alpha * beta;\n",
            ],
            "the expression's operands climb through its initializer, the statement and the module"
        );
    }

    #[test]
    fn the_chain_of_a_member_access_keeps_every_member_expression() {
        let source = "const value = first.second.third;\n";
        let root = tree(source);
        let chain = selection_chain(&root, TextPosition::new(offset_of(source, "second") as u32));
        let texts: Vec<&str> = chain
            .iter()
            .map(|range| {
                &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
            })
            .collect();
        assert_eq!(
            texts,
            [
                "second",
                "first.second",
                "first.second.third",
                "value = first.second.third",
                "const value = first.second.third;",
                "const value = first.second.third;\n",
            ]
        );
        assert_chain_properties(source, &chain);
    }

    #[test]
    fn a_type_position_climbs_through_its_annotation() {
        let source = "const names: Array<string> = [];\n";
        let chain = chain_texts(source, &[offset_of(source, "string")]);
        assert_eq!(
            chain[0],
            [
                "string",
                "Array<string>",
                ": Array<string>",
                "names: Array<string> = []",
                "const names: Array<string> = [];",
                "const names: Array<string> = [];\n",
            ],
            "the type argument, its reference, its annotation, the declarator, the declaration and \
             the module"
        );
    }

    #[test]
    fn an_arkui_component_argument_climbs_to_the_component_expression() {
        let source = "struct Page {\n  build() {\n    Column({ space: 8 }) {\n      Text('hi')\n    }\n  }\n}\n";
        let chain = chain_texts(source, &[offset_of(source, "space")]);
        assert_eq!(
            chain[0],
            [
                "space",
                "space: 8",
                "{ space: 8 }",
                "Column({ space: 8 })",
                "Column({ space: 8 }) {\n      Text('hi')\n    }",
                "build() {\n    Column({ space: 8 }) {\n      Text('hi')\n    }\n  }",
                "struct Page {\n  build() {\n    Column({ space: 8 }) {\n      Text('hi')\n    }\n  }\n}",
                "struct Page {\n  build() {\n    Column({ space: 8 }) {\n      Text('hi')\n    }\n  }\n}\n",
            ],
            "the argument, its assignment, the object literal, the call, the component expression \
             with its trailing block, the method body, the struct and the module"
        );
        let chain = chain_texts(source, &[offset_of(source, "Text")]);
        assert_eq!(chain[0][0], "Text");
    }

    #[test]
    fn a_caret_on_a_trivia_starts_at_the_smallest_owning_node() {
        let source = "const a = 1;\n\nconst b = 2;\n";
        // The blank line between the two statements: its owner is the module.
        let chain = chain_texts(source, &[offset_of(source, "\n\n") + 1]);
        assert_eq!(
            chain[0],
            [source],
            "whitespace between items belongs to the document"
        );

        // A comment after a statement is trivia too: it belongs to the node the
        // parser attached it to, never to itself.
        let source = "const a = 1; /* note */\nconst b = 2;\n";
        let comment = offset_of(source, "note");
        let chain = chain_texts(source, &[comment, comment]);
        assert_eq!(chain[0], chain[1], "the same caret has one answer");
        assert!(
            !chain[0].contains(&"* note */"),
            "a comment is never a selection unit: {:?}",
            chain[0]
        );
        assert!(
            chain[0].iter().any(|text| text.contains("/* note */")),
            "the comment's owning node is selected instead: {:?}",
            chain[0]
        );
        let root = tree(source);
        assert_chain_properties(
            source,
            &selection_chain(&root, TextPosition::new(comment as u32)),
        );
    }

    #[test]
    fn the_first_and_last_bytes_have_chains() {
        let source = "const a = 1;\n";
        let last = TextPosition::new(u32::try_from(source.len()).expect("fits"));
        let root = tree(source);
        let at_start = selection_chain(&root, TextPosition::new(0));
        assert_eq!(
            at_start
                .first()
                .map(|range| &source
                    [u32::from(range.start()) as usize..u32::from(range.end()) as usize]),
            Some("const"),
            "the first byte belongs to the first token"
        );
        let at_end = selection_chain(&root, last);
        assert_eq!(
            at_end
                .first()
                .map(|range| &source
                    [u32::from(range.start()) as usize..u32::from(range.end()) as usize]),
            Some(";"),
            "the end of the document follows its last token"
        );
        assert_chain_properties(source, &at_start);
        assert_chain_properties(source, &at_end);
        // Past the end clamps to the end: a client cannot ask for more.
        assert_eq!(selection_chain(&root, last + TextPosition::new(10)), at_end);
    }

    #[test]
    fn an_empty_document_answers_its_empty_document_range() {
        let root = tree("");
        assert_eq!(
            selection_chain(&root, TextPosition::new(0)),
            vec![TextRange::new(TextPosition::new(0), TextPosition::new(0))]
        );
        let root = tree("\n");
        assert_eq!(
            selection_chain(&root, TextPosition::new(0)),
            vec![TextRange::new(TextPosition::new(0), TextPosition::new(1))]
        );
    }

    #[test]
    fn a_malformed_document_still_climbs_through_the_recovered_tree() {
        let source = "const broken = (1 + ;\nfunction after() {}\n";
        let root = tree(source);
        let chain = selection_chain(&root, TextPosition::new(offset_of(source, "1") as u32));
        assert_chain_properties(source, &chain);
        let texts: Vec<&str> = chain
            .iter()
            .map(|range| {
                &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
            })
            .collect();
        // The recovery parser keeps the operand inside an error expression, the
        // unclosed parenthesis, the damaged declaration, its item and the
        // module: the chain never guesses a repaired shape.
        assert_eq!(texts[0], "1");
        assert_eq!(texts[1], "1 + ");
        assert_eq!(texts[2], "(1 + ");
        assert_eq!(texts[3], "broken = (1 + ");
        assert_eq!(texts[4], "const broken = (1 + ;");
        assert_eq!(texts[5], source);
        assert!(
            !texts[..texts.len() - 1]
                .iter()
                .any(|text| text.contains("function after")),
            "a sibling item is not an ancestor of the caret: {texts:?}"
        );
    }

    #[test]
    fn the_depth_bound_keeps_the_caret_unit_and_the_document() {
        let source = "const value = a.b.c.d.e.f.g;\n";
        let root = tree(source);
        let offset = TextPosition::new(offset_of(source, "g") as u32);
        let full = selection_chain_with_limit(&root, offset, 64);
        assert!(full.len() > 4, "the fixture has depth to truncate");
        let short = selection_chain_with_limit(&root, offset, 4);
        assert_eq!(short.len(), 4, "the bound is a hard cap");
        assert_eq!(short[0], full[0], "the caret's own unit stays");
        assert_eq!(
            short.last(),
            full.last(),
            "the document stays the outermost unit"
        );
    }
}
